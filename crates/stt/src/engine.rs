//! The speech-to-text worker. All blocking work—FFmpeg, SQLite, WinHTTP, clipboard—happens here
//! or on short worker threads; the interface only reads a snapshot and sends commands.
//!
//! Recording and transcription are decoupled: one live recorder may run while one transcription
//! is in flight and a FIFO of finished recordings waits its turn. A finished job copies its text to
//! the clipboard before the next queued job is started, so transcripts never overlap on the
//! clipboard or swap out of order.
use crate::client;
use crate::recorder::{self, Recorder};
use crate::store::{Entry, Store};
use smooth_core::config::Stt;
use smooth_platform::clipboard::{self, Clip};
use smooth_platform::Post;
use std::collections::VecDeque;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

const METER_BARS: usize = 36;
const HISTORY_LIMIT: i64 = 200;

/// The aggregate state shown in the bar and the small panel.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Phase {
    #[default]
    Idle,
    Starting,
    Recording,
    Stopping,
    Transcribing,
    Result,
}
impl Phase {
    pub fn busy(self) -> bool {
        matches!(self, Phase::Starting | Phase::Recording | Phase::Stopping | Phase::Transcribing)
    }
}

/// State of the live microphone capture, independent of any transcription in progress.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LivePhase {
    #[default]
    Idle,
    Starting,
    Recording,
    Stopping,
}
impl LivePhase {
    pub fn active(self) -> bool {
        !matches!(self, LivePhase::Idle)
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct LiveStatus {
    pub phase: LivePhase,
    pub paused: bool,
    pub elapsed_ms: u64,
    pub peak: i32,
    pub levels: Vec<u8>,
    pub audio_detect: bool,
    pub mic_warn: bool,
    pub device: String,
    pub device_note: String,
    pub model: String,
}

/// The transcription currently talking to LiteLLM.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct JobStatus {
    pub rec_id: i64,
    pub model: String,
    pub audio_ms: i64,
    pub elapsed_ms: u64,
    pub est_ms: i64,
    pub est_ok: bool,
    pub est_desc: String,
}

/// A stopped recording waiting for its turn to be transcribed.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct QueuedStatus {
    pub rec_id: i64,
    pub audio_ms: i64,
    pub model: String,
}

/// The most recent completed transcription, exposed separately while another capture is live so
/// its completion can be shown as a small strip instead of replacing the recorder view.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct DoneStatus {
    pub copied: bool,
    pub empty: bool,
    pub error: String,
    pub text: String,
}

/// Everything the panel needs to draw. No secrets.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Status {
    /// Aggregate phase: live capture wins, then the active transcription, then the last result.
    pub phase: Phase,
    /// Live microphone capture snapshot; exists even while a transcription is running.
    pub live: LiveStatus,
    /// Current transcription job, if any.
    pub job: Option<JobStatus>,
    /// Stopped recordings waiting behind the active job, oldest first.
    pub queue: Vec<QueuedStatus>,
    /// Most recent completed transcription; while a capture is live the panel shows this as a
    /// compact bottom strip instead of opening a full result screen over the recorder.
    pub last_done: Option<DoneStatus>,
    /// Increments whenever a transcription job finishes (success, empty or failure).
    pub finished: u64,

    // Aggregate fields kept for the bar and the plain result view. When a live recording is
    // running they belong to that recording; otherwise to the active job or the last result.
    pub paused: bool,
    pub elapsed_ms: u64,
    pub peak: i32,
    pub levels: Vec<u8>,
    pub audio_detect: bool,
    pub mic_warn: bool,
    pub device: String,
    pub device_note: String,
    pub model: String,
    pub text: String,
    pub error: String,
    pub empty: bool,
    pub copied: bool,
    pub retryable: bool,
    pub audio_ms: i64,
    pub actual_ms: i64,
    pub rec_id: i64,
    pub est_ms: i64,
    pub est_ok: bool,
    pub est_desc: String,
    pub health_ok: bool,
    pub health_checked: bool,
    pub health_detail: String,
    pub db_path: String,
    pub db_ok: bool,
}

#[derive(Clone, Debug)]
pub enum Event {
    History { failed: bool, entries: Vec<Entry> },
    Devices { devices: Vec<String>, error: String },
    Chart { model: String, points: Vec<(i64, i64)>, fit: crate::model::Fit },
    Notice(String),
    /// A transcription finished. The app uses this for the pill notification.
    Done { copied: bool, empty: bool, error: String, text: String, queued: usize },
}

pub enum Cmd {
    Record { model: String, device: String },
    Stop,
    Cancel,
    Pause,
    Retry(i64),
    History(bool),
    Devices,
    Edit(i64, String),
    Delete(i64),
    ClearFailed,
    Chart(String),
    Configure(Stt),
    CheckHealth,
}

enum Work {
    Cmd(Cmd),
    Close,
    Health(bool, String),
    Devices(Result<Vec<String>, String>),
    Transcribed { rec_id: i64, wav: String, text: String, error: Option<String>, ms: i64 },
}

/// Cheap handle kept by the interface.
pub struct Engine {
    tx: Sender<Work>,
    status: Arc<Mutex<Status>>,
    join: Option<JoinHandle<()>>,
}
impl Engine {
    pub fn start(settings: Stt, owner: isize, post: Post<Event>) -> Engine {
        let (tx, rx) = channel();
        let status = Arc::new(Mutex::new(Status::default()));
        let (actor_tx, actor_status) = (tx.clone(), status.clone());
        let join = std::thread::Builder::new()
            .name("speech".into())
            .spawn(move || Actor::new(settings, owner, post, actor_tx, actor_status).run(rx))
            .ok();
        Engine { tx, status, join }
    }
    pub fn status(&self) -> Status {
        self.status.lock().map(|s| s.clone()).unwrap_or_default()
    }
    fn send(&self, c: Cmd) {
        let _ = self.tx.send(Work::Cmd(c));
    }
    pub fn record(&self, model: &str, device: &str) {
        // Make the request visible to the UI immediately. The worker publishes the real state
        // a moment later; without this first poll could still see Idle and stop polling.
        // A transcription job and the queue are left alone: recording can run alongside them.
        if let Ok(mut s) = self.status.lock() {
            if s.live.phase != LivePhase::Idle && s.live.phase != LivePhase::Stopping {
                return;
            }
            s.live.phase = LivePhase::Starting;
            s.phase = Phase::Starting;
            s.paused = false;
            s.elapsed_ms = 0;
            s.peak = 0;
            s.levels.clear();
            s.error.clear();
            s.text.clear();
            s.empty = false;
            s.copied = false;
            s.retryable = false;
            s.actual_ms = 0;
            s.audio_detect = false;
            s.mic_warn = false;
            s.audio_ms = 0;
            s.rec_id = 0;
            s.est_ms = 0;
            s.est_ok = false;
            s.est_desc.clear();
            s.model = model.to_string();
            s.device.clear();
            s.device_note.clear();
        }
        self.send(Cmd::Record { model: model.into(), device: device.into() })
    }
    pub fn stop(&self) {
        self.send(Cmd::Stop)
    }
    pub fn cancel(&self) {
        self.send(Cmd::Cancel)
    }
    pub fn pause(&self) {
        self.send(Cmd::Pause)
    }
    pub fn retry(&self, id: i64) {
        // Optimistic only when this retry starts immediately; if a job or recording is busy it
        // joins the queue and must not hide the live panel.
        if let Ok(mut s) = self.status.lock() {
            if s.live.phase == LivePhase::Idle && s.job.is_none() {
                s.phase = Phase::Transcribing;
                s.job = Some(JobStatus { rec_id: id, ..Default::default() });
                s.paused = false;
                s.elapsed_ms = 0;
                s.peak = 0;
                s.levels.clear();
                s.error.clear();
                s.text.clear();
                s.empty = false;
                s.copied = false;
                s.retryable = false;
                s.rec_id = id;
                s.actual_ms = 0;
                s.audio_ms = 0;
                s.est_ms = 0;
                s.est_ok = false;
                s.est_desc.clear();
            }
        }
        self.send(Cmd::Retry(id))
    }
    pub fn history(&self, failed: bool) {
        self.send(Cmd::History(failed))
    }
    pub fn devices(&self) {
        self.send(Cmd::Devices)
    }
    pub fn edit(&self, id: i64, text: String) {
        self.send(Cmd::Edit(id, text))
    }
    pub fn delete(&self, id: i64) {
        self.send(Cmd::Delete(id))
    }
    pub fn clear_failed(&self) {
        self.send(Cmd::ClearFailed)
    }
    pub fn chart(&self, model: &str) {
        self.send(Cmd::Chart(model.into()))
    }
    pub fn configure(&self, s: Stt) {
        self.send(Cmd::Configure(s))
    }
    pub fn check_health(&self) {
        self.send(Cmd::CheckHealth)
    }
}
impl Drop for Engine {
    fn drop(&mut self) {
        let _ = self.tx.send(Work::Close);
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

struct Live {
    phase: LivePhase,
    model: String,
    device_req: String,
    wav: String,
    started: Instant,
    paused: bool,
    paused_at: Option<Instant>,
    paused_total: Duration,
    audio_detect: bool,
    fallback_tried: bool,
    levels: VecDeque<u8>,
    peak: i32,
    device: String,
    device_note: String,
}
impl Default for Live {
    fn default() -> Self {
        Self {
            phase: LivePhase::Idle,
            model: String::new(),
            device_req: String::new(),
            wav: String::new(),
            started: Instant::now(),
            paused: false,
            paused_at: None,
            paused_total: Duration::ZERO,
            audio_detect: false,
            fallback_tried: false,
            levels: VecDeque::new(),
            peak: 0,
            device: String::new(),
            device_note: String::new(),
        }
    }
}

struct Job {
    rec_id: i64,
    wav: String,
    model: String,
    audio_ms: i64,
    started: Instant,
    est_ms: i64,
    est_ok: bool,
    est_desc: String,
}

struct Queued {
    rec_id: i64,
    wav: String,
    model: String,
    audio_ms: i64,
}

struct Done {
    rec_id: i64,
    audio_ms: i64,
    text: String,
    error: String,
    empty: bool,
    copied: bool,
    retryable: bool,
    actual_ms: i64,
    model: String,
}

struct Actor {
    settings: Stt,
    owner: isize,
    post: Post<Event>,
    tx: Sender<Work>,
    shared: Arc<Mutex<Status>>,
    st: Status,
    store: Option<Store>,
    recorder: Option<Recorder>,
    live: Live,
    job: Option<Job>,
    queue: VecDeque<Queued>,
    last: Option<Done>,
    finished: u64,
}

impl Actor {
    fn new(settings: Stt, owner: isize, post: Post<Event>, tx: Sender<Work>, shared: Arc<Mutex<Status>>) -> Actor {
        let mut a = Actor {
            settings,
            owner,
            post,
            tx,
            shared,
            st: Status::default(),
            store: None,
            recorder: None,
            live: Live::default(),
            job: None,
            queue: VecDeque::new(),
            last: None,
            finished: 0,
        };
        a.open_store();
        a.publish();
        if !a.settings.api_key.is_empty() || !a.settings.proxy_url.is_empty() {
            a.spawn_health();
        }
        a
    }

    fn open_store(&mut self) {
        let path = self.settings.database();
        self.st.db_path = path.to_string_lossy().into_owned();
        match Store::open(&path) {
            Ok(s) => {
                self.store = Some(s);
                self.st.db_ok = true;
            }
            Err(_) => {
                self.store = None;
                self.st.db_ok = false;
            }
        }
    }

    /// Build the public snapshot from the separate live, job, queue and result states.
    fn sync(&mut self) {
        let live_elapsed = if matches!(self.live.phase, LivePhase::Starting | LivePhase::Recording) { self.live_elapsed().as_millis() as u64 } else { 0 };
        let mic_warn = self.live.phase == LivePhase::Recording && !self.live.audio_detect && self.live_elapsed() > recorder::MIC_WARN;
        self.st.live = LiveStatus {
            phase: self.live.phase,
            paused: self.live.phase == LivePhase::Recording && self.live.paused,
            elapsed_ms: live_elapsed,
            peak: self.live.peak,
            levels: self.live.levels.iter().copied().collect(),
            audio_detect: self.live.audio_detect,
            mic_warn,
            device: self.live.device.clone(),
            device_note: self.live.device_note.clone(),
            model: self.live.model.clone(),
        };
        self.st.job = self.job.as_ref().map(|j| JobStatus {
            rec_id: j.rec_id,
            model: j.model.clone(),
            audio_ms: j.audio_ms,
            elapsed_ms: j.started.elapsed().as_millis() as u64,
            est_ms: j.est_ms,
            est_ok: j.est_ok,
            est_desc: j.est_desc.clone(),
        });
        self.st.queue = self.queue.iter().map(|q| QueuedStatus { rec_id: q.rec_id, audio_ms: q.audio_ms, model: q.model.clone() }).collect();
        self.st.last_done = self.last.as_ref().map(|d| DoneStatus { copied: d.copied, empty: d.empty, error: d.error.clone(), text: d.text.clone() });
        self.st.finished = self.finished;

        let live_on = self.live.phase.active();
        let job_on = self.st.job.is_some();
        self.st.phase = match self.live.phase {
            LivePhase::Starting => Phase::Starting,
            LivePhase::Recording => Phase::Recording,
            LivePhase::Stopping => Phase::Stopping,
            LivePhase::Idle if job_on => Phase::Transcribing,
            LivePhase::Idle if self.last.is_some() => Phase::Result,
            LivePhase::Idle => Phase::Idle,
        };

        if live_on {
            let l = self.st.live.clone();
            self.st.paused = l.paused;
            self.st.elapsed_ms = l.elapsed_ms;
            self.st.peak = l.peak;
            self.st.levels = l.levels;
            self.st.audio_detect = l.audio_detect;
            self.st.mic_warn = l.mic_warn;
            self.st.device = l.device;
            self.st.device_note = l.device_note;
            self.st.model = if l.model.is_empty() { self.settings.model.clone() } else { l.model };
            // Result-specific fields only describe a finished job when no capture is running.
            self.st.text.clear();
            self.st.error.clear();
            self.st.empty = false;
            self.st.copied = false;
            self.st.retryable = false;
            self.st.actual_ms = 0;
            self.st.audio_ms = 0;
            self.st.rec_id = 0;
            self.st.est_ms = 0;
            self.st.est_ok = false;
            self.st.est_desc.clear();
        } else {
            self.st.paused = false;
            self.st.peak = 0;
            self.st.levels.clear();
            self.st.audio_detect = false;
            self.st.mic_warn = false;
            self.st.device.clear();
            self.st.device_note.clear();
            if let Some(j) = self.st.job.clone() {
                self.st.elapsed_ms = j.elapsed_ms;
                self.st.audio_ms = j.audio_ms;
                self.st.rec_id = j.rec_id;
                self.st.est_ms = j.est_ms;
                self.st.est_ok = j.est_ok;
                self.st.est_desc = j.est_desc;
                self.st.model = j.model;
                self.st.text.clear();
                self.st.error.clear();
                self.st.empty = false;
                self.st.copied = false;
                self.st.retryable = false;
                self.st.actual_ms = 0;
            } else if let Some(d) = self.last.as_ref() {
                self.st.elapsed_ms = 0;
                self.st.audio_ms = d.audio_ms;
                self.st.rec_id = d.rec_id;
                self.st.est_ms = 0;
                self.st.est_ok = false;
                self.st.est_desc.clear();
                self.st.text = d.text.clone();
                self.st.error = d.error.clone();
                self.st.empty = d.empty;
                self.st.copied = d.copied;
                self.st.retryable = d.retryable;
                self.st.actual_ms = d.actual_ms;
                self.st.model = if d.model.is_empty() { self.settings.model.clone() } else { d.model.clone() };
            } else {
                self.st.elapsed_ms = 0;
                self.st.audio_ms = 0;
                self.st.rec_id = 0;
                self.st.est_ms = 0;
                self.st.est_ok = false;
                self.st.est_desc.clear();
                self.st.text.clear();
                self.st.error.clear();
                self.st.empty = false;
                self.st.copied = false;
                self.st.retryable = false;
                self.st.actual_ms = 0;
                self.st.model = self.settings.model.clone();
            }
        }
    }

    fn publish(&mut self) {
        self.sync();
        if let Ok(mut s) = self.shared.lock() {
            *s = self.st.clone();
        }
    }

    fn live_elapsed(&self) -> Duration {
        let mut d = self.live.started.elapsed().saturating_sub(self.live.paused_total);
        if let Some(at) = self.live.paused_at {
            d = d.saturating_sub(at.elapsed());
        }
        d
    }

    fn run(mut self, rx: Receiver<Work>) {
        loop {
            let active = self.live.phase.active() || self.job.is_some() || !self.queue.is_empty();
            let msg = if active {
                match rx.recv_timeout(Duration::from_millis(40)) {
                    Ok(w) => Some(w),
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => None,
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                }
            } else {
                match rx.recv() {
                    Ok(w) => Some(w),
                    Err(_) => break,
                }
            };
            match msg {
                Some(Work::Close) => break,
                Some(w) => {
                    self.handle(w);
                    // Pick up anything else that is already waiting before the periodic check.
                    while let Ok(w) = rx.try_recv() {
                        if matches!(w, Work::Close) {
                            self.publish();
                            if let Some(mut r) = self.recorder.take() {
                                r.cancel();
                            }
                            return;
                        }
                        self.handle(w);
                    }
                }
                None => {}
            }
            if matches!(self.live.phase, LivePhase::Starting | LivePhase::Recording) {
                self.check_recorder();
            }
            self.publish();
        }
        // Leaving: never leave the live recording running or its temporary WAV behind.
        if let Some(mut r) = self.recorder.take() {
            r.cancel();
        }
    }

    fn handle(&mut self, w: Work) {
        match w {
            Work::Close => {}
            Work::Cmd(c) => self.command(c),
            Work::Health(ok, detail) => {
                self.st.health_checked = true;
                self.st.health_ok = ok;
                self.st.health_detail = detail;
            }
            Work::Devices(r) => match r {
                Ok(devices) => self.post(Event::Devices { devices, error: String::new() }),
                Err(e) => self.post(Event::Devices { devices: vec![], error: e }),
            },
            Work::Transcribed { rec_id, wav, text, error, ms } => self.transcribed(rec_id, wav, text, error, ms),
        }
    }

    fn command(&mut self, c: Cmd) {
        match c {
            Cmd::Record { model, device } => self.record(model, device),
            Cmd::Stop => self.stop(),
            Cmd::Cancel => self.cancel(),
            Cmd::Pause => self.pause(),
            Cmd::Retry(id) => self.retry(id),
            Cmd::History(failed) => {
                let entries = self.store.as_ref().map(|s| if failed { s.failed(HISTORY_LIMIT) } else { s.recent(HISTORY_LIMIT) }).unwrap_or_default();
                self.post(Event::History { failed, entries });
            }
            Cmd::Devices => {
                let ff = self.settings.ffmpeg.clone();
                let tx = self.tx.clone();
                let _ = std::thread::Builder::new().name("speech-devices".into()).spawn(move || {
                    let _ = tx.send(Work::Devices(recorder::list_devices(&ff)));
                });
            }
            Cmd::Edit(id, text) => {
                if let Some(s) = &self.store {
                    let text = text.trim().to_string();
                    s.update_text(id, &text);
                    // Editing a transcript always puts the saved result on the clipboard.
                    let _ = clipboard::write(self.owner, &Clip::Text(text));
                }
            }
            Cmd::Delete(id) => {
                self.queue.retain(|q| q.rec_id != id);
                if let Some(s) = &self.store {
                    if let Some(e) = s.get(id) {
                        if !self.owns_wav(&e.path) {
                            let _ = std::fs::remove_file(&e.path);
                        }
                    }
                    s.delete(id);
                }
            }
            Cmd::ClearFailed => {
                if let Some(s) = &self.store {
                    for e in s.failed(100_000) {
                        if !self.owns_wav(&e.path) {
                            let _ = std::fs::remove_file(&e.path);
                        }
                    }
                    s.delete_failed();
                }
            }
            Cmd::Chart(model) => {
                let model = if model.trim().is_empty() { self.settings.model.trim().to_string() } else { model };
                let pts = self.store.as_ref().map(|s| s.points(&model)).unwrap_or_default();
                let fit = crate::model::fit_points(&pts);
                let points = pts.iter().map(|p| (p.x as i64, p.y as i64)).collect();
                self.post(Event::Chart { model, points, fit });
            }
            Cmd::Configure(s) => {
                let old_db = self.settings.database();
                let new_db = s.database();
                let health_changed = s.proxy_url != self.settings.proxy_url || s.api_key != self.settings.api_key || s.model != self.settings.model;
                self.settings = s;
                if old_db != new_db {
                    self.open_store();
                }
                if health_changed {
                    self.st.health_checked = false;
                    self.st.health_ok = false;
                    self.spawn_health();
                }
            }
            Cmd::CheckHealth => self.spawn_health(),
        }
    }

    fn spawn_health(&self) {
        let s = self.settings.clone();
        let tx = self.tx.clone();
        let _ = std::thread::Builder::new().name("speech-health".into()).spawn(move || {
            let (ok, detail) = client::health(&s);
            let _ = tx.send(Work::Health(ok, detail));
        });
    }

    fn post(&self, e: Event) {
        (self.post)(e);
    }

    fn available_devices(&self) -> Vec<String> {
        recorder::list_devices(&self.settings.ffmpeg).unwrap_or_default()
    }

    fn record(&mut self, model: String, device: String) {
        if self.live.phase != LivePhase::Idle {
            return;
        }
        let model = if model.trim().is_empty() { self.settings.model.trim().to_string() } else { model.trim().to_string() };
        let explicit = !device.trim().is_empty();
        let requested = if explicit {
            device.trim().to_string()
        } else if self.settings.use_windows_default {
            String::new()
        } else {
            self.settings.device.trim().to_string()
        };
        self.live = Live::default();
        self.live.model = model.clone();
        self.live.device_req = requested.clone();
        // A new recording starts a new visible cycle; the previous result screen goes away. Any
        // active transcription and queue stay untouched.
        self.last = None;
        let devices = self.available_devices();
        let (used, note) = if !explicit && self.settings.use_windows_default {
            // Ask Windows for its default capture endpoint every time recording starts, so a
            // different microphone picked in Windows Settings or a newly connected headset is used.
            let wd = recorder::windows_default_device();
            recorder::resolve_windows_default(wd.as_deref(), &devices, &self.settings.fallback_devices)
        } else {
            recorder::resolve_device(&requested, &devices, &self.settings.fallback_devices)
        };
        if used.is_empty() {
            let why = if recorder::list_devices(&self.settings.ffmpeg).is_err() {
                format!("FFmpeg could not list microphones ({}). Check the FFmpeg path in Speech options.", self.settings.ffmpeg)
            } else {
                "No microphone selected. Choose one in Speech options.".into()
            };
            return self.fail_live(why, false);
        }
        match Recorder::start(&self.settings.ffmpeg, &used) {
            Ok(r) => {
                self.live.wav = r.path.to_string_lossy().into_owned();
                self.recorder = Some(r);
                self.live.started = Instant::now();
                self.live.phase = LivePhase::Starting;
                self.live.device = used;
                self.live.device_note = note;
            }
            Err(e) => self.fail_live(e, false),
        }
    }

    /// The live recorder failed or was rejected. If a transcription is still running in the
    /// background, keep it going and use the notification channel instead of replacing its view.
    fn fail_live(&mut self, why: String, retryable: bool) {
        self.recorder = None;
        let model = self.live.model.clone();
        self.live = Live::default();
        if self.job.is_none() && self.queue.is_empty() {
            self.last = Some(Done {
                rec_id: 0,
                audio_ms: 0,
                text: String::new(),
                error: why,
                empty: false,
                copied: false,
                retryable,
                actual_ms: 0,
                model,
            });
        } else {
            self.post(Event::Done { copied: false, empty: false, error: why, text: String::new(), queued: self.queue.len() });
        }
    }

    fn fail_start(&mut self, cause: String) {
        if self.live.phase != LivePhase::Starting && self.live.phase != LivePhase::Recording {
            return;
        }
        let failed = self.live.device.clone();
        if self.live.phase == LivePhase::Starting && !self.live.fallback_tried {
            let devices = self.available_devices();
            if let Some(alt) = recorder::fallback_device(&failed, &devices, &self.settings.fallback_devices) {
                self.live.fallback_tried = true;
                if let Some(r) = &mut self.recorder {
                    r.cancel();
                }
                self.recorder = None;
                match Recorder::start(&self.settings.ffmpeg, &alt) {
                    Ok(r) => {
                        self.live.wav = r.path.to_string_lossy().into_owned();
                        self.recorder = Some(r);
                        self.live.started = Instant::now();
                        self.live.paused_at = None;
                        self.live.paused_total = Duration::ZERO;
                        self.live.phase = LivePhase::Starting;
                        self.live.device = alt.clone();
                        self.live.device_note = format!("\"{failed}\" failed ({}); using \"{alt}\"", cause.lines().next().unwrap_or(""));
                        self.live.audio_detect = false;
                        return;
                    }
                    Err(e) => {
                        self.live.wav.clear();
                        return self.fail_live(format!("{e} (after \"{failed}\" failed: {cause})"), false);
                    }
                }
            }
        }
        // Mid-recording death can still yield a usable partial WAV.
        let keep = if self.live.phase == LivePhase::Recording && !self.live.wav.is_empty() && std::fs::metadata(&self.live.wav).is_ok_and(|m| m.len() >= 1000) {
            if let Some(r) = &mut self.recorder {
                r.stop();
            }
            true
        } else {
            if let Some(r) = &mut self.recorder {
                r.cancel();
            }
            self.live.wav.clear();
            false
        };
        self.recorder = None;
        self.fail_live(cause, keep);
    }

    fn check_recorder(&mut self) {
        match self.live.phase {
            LivePhase::Starting => {
                let Some(r) = &mut self.recorder else { return self.fail_live("microphone did not start".into(), false) };
                if r.exited() {
                    // Some devices deliver a short burst and exit; only a real amount of audio counts.
                    if r.bytes() > recorder::READY_BYTES {
                        self.live.phase = LivePhase::Recording;
                        self.live.started = Instant::now();
                    } else {
                        let why = format!("microphone error: {}", r.stderr_text());
                        self.fail_start(why);
                    }
                } else if r.bytes() > recorder::READY_BYTES {
                    self.live.phase = LivePhase::Recording;
                    self.live.started = Instant::now();
                    self.live.paused_at = None;
                    self.live.paused_total = Duration::ZERO;
                    self.live.audio_detect = false;
                } else if self.live.started.elapsed() >= recorder::MIC_FAIL {
                    self.fail_start("microphone did not start (no audio captured within 10s)".into());
                }
            }
            LivePhase::Recording => {
                let (exited, paused) = match &mut self.recorder {
                    Some(r) => (r.exited(), r.paused),
                    None => return self.fail_live("recorder stopped unexpectedly".into(), false),
                };
                let elapsed = self.live_elapsed();
                let mut peak = 0;
                if !paused && !exited {
                    if let Some(info) = recorder::wav_info(std::path::Path::new(&self.live.wav)) {
                        peak = recorder::sample_peak(std::path::Path::new(&self.live.wav), &info);
                    }
                }
                self.live.peak = peak;
                self.live.levels.push_back(level_from_peak(peak));
                while self.live.levels.len() > METER_BARS {
                    self.live.levels.pop_front();
                }
                if peak > recorder::AUDIO_PEAK_THRESHOLD {
                    self.live.audio_detect = true;
                }
                if exited {
                    self.live.peak = 0;
                    return self.fail_start("recorder stopped unexpectedly - is another app using the microphone?".into());
                }
                if !self.live.audio_detect && elapsed >= recorder::MIC_FAIL {
                    let why = "no audio captured in the first 10s - check your microphone and try again".to_string();
                    if let Some(r) = &mut self.recorder {
                        r.cancel();
                    }
                    self.recorder = None;
                    self.live.wav.clear();
                    self.live.levels.clear();
                    return self.fail_live(why, false);
                }
            }
            _ => {}
        }
    }

    fn pause(&mut self) {
        if self.live.phase != LivePhase::Recording {
            return;
        }
        let Some(r) = &mut self.recorder else { return };
        if self.live.paused {
            if r.resume() {
                if let Some(at) = self.live.paused_at.take() {
                    self.live.paused_total += at.elapsed();
                }
                self.live.paused = false;
            }
        } else if r.pause() {
            self.live.paused_at = Some(Instant::now());
            self.live.paused = true;
            self.live.peak = 0;
            self.live.levels.push_back(0);
            while self.live.levels.len() > METER_BARS {
                self.live.levels.pop_front();
            }
        }
    }

    fn stop(&mut self) {
        if self.live.phase == LivePhase::Starting {
            // No audio has arrived yet: stopping cancels cleanly instead of producing an empty file.
            self.cancel();
            return;
        }
        if self.live.phase != LivePhase::Recording {
            return;
        }
        let elapsed_ms = self.live_elapsed().as_millis() as i64;
        self.live.phase = LivePhase::Stopping;
        self.live.paused = false;
        self.live.peak = 0;
        self.publish();
        let wav = self.live.wav.clone();
        let model = self.live.model.clone();
        if let Some(r) = &mut self.recorder {
            r.stop();
        }
        self.recorder = None;
        let ok = std::fs::metadata(&wav).is_ok_and(|m| m.len() >= 1000);
        if !ok {
            let _ = std::fs::remove_file(&wav);
            self.live = Live::default();
            return self.fail_live("no audio captured (is the mic busy?)".into(), false);
        }
        let info = recorder::wav_info(std::path::Path::new(&wav));
        let mut audio_ms = info.as_ref().map_or(0, |i| i.duration_ms());
        if audio_ms <= 0 {
            audio_ms = elapsed_ms.max(1);
        }
        let audio = match std::fs::read(&wav) {
            Ok(a) => a,
            Err(e) => {
                self.live = Live::default();
                return self.fail_live(format!("could not read recording: {e}"), false);
            }
        };
        let rec_id = self.store.as_ref().map(|s| s.create_recording(audio_ms, &model, &wav, &audio)).unwrap_or(0);
        self.live = Live::default();
        // The saved recording waits behind any job already being transcribed. If the line is
        // empty it starts immediately.
        self.queue.push_back(Queued { rec_id, wav, model, audio_ms });
        if self.job.is_none() {
            self.start_next_job();
        }
    }

    /// Pop the oldest queued recording and send it to LiteLLM. Only called when no other
    /// transcription job is active, which keeps clipboard writes strictly in submission order.
    fn start_next_job(&mut self) {
        if self.job.is_some() {
            return;
        }
        let Some(q) = self.queue.pop_front() else { return };
        let (est_ms, est_ok, est_desc) = match &self.store {
            Some(s) => {
                let (est, fit) = s.predict(q.audio_ms, &q.model);
                (est, fit.ok && est > 0, fit.describe())
            }
            None => (0, false, String::new()),
        };
        self.job = Some(Job {
            rec_id: q.rec_id,
            wav: q.wav.clone(),
            model: q.model.clone(),
            audio_ms: q.audio_ms,
            started: Instant::now(),
            est_ms,
            est_ok,
            est_desc,
        });
        self.spawn_transcribe(q.wav, q.model, q.rec_id);
    }

    fn spawn_transcribe(&self, wav: String, model: String, rec_id: i64) {
        let settings = self.settings.clone();
        let tx = self.tx.clone();
        let _ = std::thread::Builder::new().name("speech-http".into()).spawn(move || {
            let start = Instant::now();
            let r = client::transcribe(&settings, &model, std::path::Path::new(&wav));
            let ms = start.elapsed().as_millis() as i64;
            let (text, error) = match r {
                Ok(t) => (t, None),
                Err(e) => (String::new(), Some(e)),
            };
            let _ = tx.send(Work::Transcribed { rec_id, wav, text, error, ms });
        });
    }

    fn transcribed(&mut self, rec_id: i64, wav: String, text: String, error: Option<String>, ms: i64) {
        let Some(job) = self.job.take() else { return };
        let empty = error.is_none() && text.is_empty();
        if let Some(s) = &self.store {
            match &error {
                Some(e) => s.mark_failed(rec_id, ms, e),
                None if empty => s.mark_empty(rec_id, ms),
                None => s.mark_success(rec_id, ms, &text),
            }
        }
        let mut copied = false;
        if error.is_none() && !empty {
            if self.settings.auto_copy {
                copied = clipboard::write(self.owner, &Clip::Text(text.clone()));
            }
            let _ = std::fs::remove_file(&wav);
        }
        let retryable = (error.is_some() || empty) && std::fs::metadata(&wav).is_ok_and(|m| m.len() >= 1000);
        self.last = Some(Done {
            rec_id,
            audio_ms: job.audio_ms,
            text: text.clone(),
            error: error.clone().unwrap_or_default(),
            empty,
            copied,
            retryable,
            actual_ms: ms,
            model: job.model.clone(),
        });
        self.finished = self.finished.wrapping_add(1);
        // The clipboard write above is complete before any queued transcription is started.
        self.post(Event::Done { copied, empty, error: error.unwrap_or_default(), text, queued: self.queue.len() });
        if !self.queue.is_empty() {
            self.start_next_job();
        }
    }

    fn retry(&mut self, id: i64) {
        let Some(store) = &self.store else {
            return self.retry_failed(id, "History is unavailable");
        };
        let Some(e) = store.get(id) else {
            return self.retry_failed(id, "That recording is no longer in history");
        };
        let mut path = e.path.clone();
        let available = |p: &str| std::fs::metadata(p).is_ok_and(|m| m.len() >= 1000 && m.is_file());
        if !available(&path) {
            let blob = store.audio(id);
            if !blob.is_empty() {
                let tmp = std::env::temp_dir().join(format!("smooth-stt-retry-{id}-{}.wav", std::process::id()));
                if std::fs::write(&tmp, &blob).is_ok() {
                    path = tmp.to_string_lossy().into_owned();
                }
            }
        }
        if !available(&path) {
            return self.retry_failed(id, "Audio unavailable for this recording");
        }
        let model = if e.model.trim().is_empty() { self.settings.model.trim().to_string() } else { e.model.trim().to_string() };
        let busy = self.job.is_some() || self.live.phase.active();
        self.queue.push_back(Queued { rec_id: id, wav: path, model, audio_ms: e.audio_ms });
        if busy && self.job.is_some() {
            self.post(Event::Notice("Retry queued".into()));
        }
        if self.job.is_none() {
            self.start_next_job();
        }
    }

    /// A retry could not even start (no entry, no audio). Show the reason in the small panel
    /// instead of leaving it looking as if it were still transcribing. If a recording or another
    /// transcription is active, leave that running and report the reason as a notification.
    fn retry_failed(&mut self, id: i64, why: &str) {
        if self.job.is_some() || self.live.phase.active() {
            self.post(Event::Notice(why.into()));
            self.post(Event::Done { copied: false, empty: false, error: why.into(), text: String::new(), queued: self.queue.len() });
        } else {
            self.last = Some(Done {
                rec_id: id,
                audio_ms: 0,
                text: String::new(),
                error: why.into(),
                empty: false,
                copied: false,
                retryable: false,
                actual_ms: 0,
                model: self.settings.model.clone(),
            });
            self.post(Event::Notice(why.into()));
        }
    }

    fn cancel(&mut self) {
        if self.live.phase != LivePhase::Starting && self.live.phase != LivePhase::Recording {
            return;
        }
        if let Some(r) = &mut self.recorder {
            r.cancel();
        }
        self.recorder = None;
        self.live = Live::default();
        self.last = None;
    }

    fn owns_wav(&self, path: &str) -> bool {
        !path.is_empty() && (path == self.live.wav || self.job.as_ref().is_some_and(|j| j.wav == path) || self.queue.iter().any(|q| q.wav == path))
    }
}

/// Log scale 0–8 used by the small level meter.
pub fn level_from_peak(peak: i32) -> u8 {
    let p = peak.max(0) as f64;
    let lo = 16.0f64;
    let hi = 32767.0f64;
    if p <= lo {
        return 0;
    }
    let x = (p.log10() - lo.log10()) / (hi.log10() - lo.log10());
    (1.0 + x * 7.0).floor().clamp(1.0, 8.0) as u8
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queued_jobs_start_one_at_a_time_in_order() {
        let db = std::env::temp_dir().join(format!("smooth-stt-order-test-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&db);
        let mut settings = Stt::default();
        settings.model = "parakeet-tdt".into();
        settings.db_path = db.to_string_lossy().into_owned();
        settings.auto_copy = false;
        let (tx, _rx) = channel();
        let status = Arc::new(Mutex::new(Status::default()));
        let mut a = Actor::new(settings, 0, Arc::new(|_| {}), tx, status);
        let wav = |n: &str| std::env::temp_dir().join(format!("smooth-stt-order-{}-{n}.wav", std::process::id()));
        let mut ids = vec![];
        let mut paths = vec![];
        for n in 0..3 {
            let p = wav(&format!("{n}"));
            std::fs::write(&p, vec![0u8; 2048]).unwrap();
            let path = p.to_string_lossy().into_owned();
            let id = a.store.as_ref().unwrap().create_recording(1000, "parakeet-tdt", &path, &[0u8; 2048]);
            ids.push(id);
            paths.push(path);
        }
        let job = |id: i64, path: &str| Job {
            rec_id: id,
            wav: path.to_string(),
            model: "parakeet-tdt".into(),
            audio_ms: 1000,
            started: Instant::now(),
            est_ms: 0,
            est_ok: false,
            est_desc: String::new(),
        };
        a.job = Some(job(ids[0], &paths[0]));
        a.queue.push_back(Queued { rec_id: ids[1], wav: paths[1].clone(), model: "parakeet-tdt".into(), audio_ms: 1000 });
        a.queue.push_back(Queued { rec_id: ids[2], wav: paths[2].clone(), model: "parakeet-tdt".into(), audio_ms: 1000 });

        // While a capture is live the aggregate phase stays on the recorder and the job/queue
        // remain visible separately.
        a.live.phase = LivePhase::Recording;
        a.sync();
        assert_eq!(a.st.phase, Phase::Recording);
        assert_eq!(a.st.live.phase, LivePhase::Recording);
        assert_eq!(a.st.job.as_ref().unwrap().rec_id, ids[0]);
        assert_eq!(a.st.queue.len(), 2);

        // The first completion happens while a capture is still live: the recorder stays on top,
        // the next job starts, and the finished text is exposed as a compact last_done strip
        // instead of a result screen that could replace the recording view.
        a.transcribed(ids[0], paths[0].clone(), "one".into(), None, 10);
        let first = a.last.as_ref().unwrap();
        assert_eq!((first.text.as_str(), first.copied), ("one", false));
        assert_eq!(a.job.as_ref().unwrap().rec_id, ids[1]);
        assert_eq!(a.queue.len(), 1);
        assert_eq!(a.finished, 1);
        a.sync();
        assert_eq!(a.st.phase, Phase::Recording);
        assert_eq!(a.st.live.phase, LivePhase::Recording);
        assert_eq!(a.st.job.as_ref().unwrap().rec_id, ids[1]);
        assert_eq!(a.st.last_done.as_ref().unwrap().text, "one");
        assert_eq!(a.st.text, "");

        a.live.phase = LivePhase::Idle;
        a.sync();
        assert_eq!(a.st.phase, Phase::Transcribing);
        assert_eq!(a.st.last_done.as_ref().unwrap().text, "one");
        assert_eq!((a.st.text.as_str(), a.st.model.as_str()), ("", "parakeet-tdt"));

        a.transcribed(ids[1], paths[1].clone(), "two".into(), None, 10);
        assert_eq!(a.last.as_ref().unwrap().text, "two");
        assert_eq!(a.job.as_ref().unwrap().rec_id, ids[2]);
        assert_eq!(a.queue.len(), 0);
        assert_eq!(a.finished, 2);

        a.transcribed(ids[2], paths[2].clone(), "three".into(), None, 10);
        assert_eq!(a.last.as_ref().unwrap().text, "three");
        assert!(a.job.is_none());
        assert!(a.queue.is_empty());
        assert_eq!(a.finished, 3);
        a.sync();
        assert_eq!(a.st.phase, Phase::Result);
        assert_eq!(a.st.text, "three");
        assert_eq!(a.st.last_done.as_ref().unwrap().text, "three");
        let _ = std::fs::remove_file(&db);
    }
}
