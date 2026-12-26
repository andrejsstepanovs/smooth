//! The speech-to-text worker. All blocking work—FFmpeg, SQLite, WinHTTP, clipboard—happens here
//! or on short worker threads; the interface only reads a snapshot and sends commands.
use crate::client;
use crate::model::Fit;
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

/// Everything the panel needs to draw. No secrets.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Status {
    pub phase: Phase,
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
    Chart { model: String, points: Vec<(i64, i64)>, fit: Fit },
    Notice(String),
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
        if let Ok(mut s) = self.status.lock() {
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
            s.audio_detect = false;
            s.mic_warn = false;
            s.model = model.to_string();
            s.device.clear();
            s.device_note.clear();
        }
        self.send(Cmd::Record { model: model.into(), device: device.into() })
    }
    pub fn stop(&self) { self.send(Cmd::Stop) }
    pub fn cancel(&self) { self.send(Cmd::Cancel) }
    pub fn pause(&self) { self.send(Cmd::Pause) }
    pub fn retry(&self, id: i64) {
        if let Ok(mut s) = self.status.lock() {
            s.phase = Phase::Transcribing;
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
        }
        self.send(Cmd::Retry(id))
    }
    pub fn history(&self, failed: bool) { self.send(Cmd::History(failed)) }
    pub fn devices(&self) { self.send(Cmd::Devices) }
    pub fn edit(&self, id: i64, text: String) { self.send(Cmd::Edit(id, text)) }
    pub fn delete(&self, id: i64) { self.send(Cmd::Delete(id)) }
    pub fn clear_failed(&self) { self.send(Cmd::ClearFailed) }
    pub fn chart(&self, model: &str) { self.send(Cmd::Chart(model.into())) }
    pub fn configure(&self, s: Stt) { self.send(Cmd::Configure(s)) }
    pub fn check_health(&self) { self.send(Cmd::CheckHealth) }
}
impl Drop for Engine {
    fn drop(&mut self) {
        let _ = self.tx.send(Work::Close);
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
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
    /// The requested microphone, kept so a fallback never sticks to the next recording.
    device_req: String,
    model: String,
    wav: String,
    started: Instant,
    transcribe_started: Option<Instant>,
    paused_at: Option<Instant>,
    paused_total: Duration,
    audio_detect: bool,
    fallback_tried: bool,
    levels: VecDeque<u8>,
    fit: Fit,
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
            device_req: String::new(),
            model: String::new(),
            wav: String::new(),
            started: Instant::now(),
            transcribe_started: None,
            paused_at: None,
            paused_total: Duration::ZERO,
            audio_detect: false,
            fallback_tried: false,
            levels: VecDeque::new(),
            fit: Fit::default(),
        };
        a.open_store();
        a.st.model = a.settings.model.clone();
        a.st.db_path = a.settings.database().to_string_lossy().into_owned();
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

    fn publish(&mut self) {
        match self.st.phase {
            Phase::Starting | Phase::Recording => {
                self.st.elapsed_ms = self.rec_elapsed().as_millis() as u64;
                self.st.levels = self.levels.iter().copied().collect();
                self.st.mic_warn = self.st.phase == Phase::Recording && !self.audio_detect && self.rec_elapsed() > recorder::MIC_WARN;
            }
            Phase::Transcribing => {
                self.st.elapsed_ms = self.transcribe_started.map_or(0, |t| t.elapsed().as_millis() as u64);
                self.st.levels.clear();
            }
            _ => {}
        }
        if let Ok(mut s) = self.shared.lock() {
            *s = self.st.clone();
        }
    }

    fn rec_elapsed(&self) -> Duration {
        let mut d = self.started.elapsed().saturating_sub(self.paused_total);
        if let Some(at) = self.paused_at {
            d = d.saturating_sub(at.elapsed());
        }
        d
    }

    fn reset_cycle(&mut self) {
        self.levels.clear();
        self.fit = Fit::default();
        self.audio_detect = false;
        self.paused_at = None;
        self.paused_total = Duration::ZERO;
        self.transcribe_started = None;
        self.st = Status {
            health_ok: self.st.health_ok,
            health_checked: self.st.health_checked,
            health_detail: self.st.health_detail.clone(),
            db_path: self.st.db_path.clone(),
            db_ok: self.st.db_ok,
            model: self.model.clone(),
            device: String::new(),
            device_note: String::new(),
            ..Default::default()
        };
    }

    fn run(mut self, rx: Receiver<Work>) {
        loop {
            let active = self.st.phase.busy();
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
            if self.st.phase.busy() {
                self.check_recorder();
            }
            self.publish();
        }
        // Leaving: never leave FFmpeg or its temporary WAV behind.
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
                if self.st.phase == Phase::Idle || self.st.phase == Phase::Result {
                    self.st.model = self.settings.model.clone();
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
        if self.st.phase.busy() {
            return;
        }
        self.reset_cycle();
        let model = if model.trim().is_empty() { self.settings.model.trim().to_string() } else { model.trim().to_string() };
        let explicit = !device.trim().is_empty();
        let requested = if explicit {
            device.trim().to_string()
        } else if self.settings.use_windows_default {
            String::new()
        } else {
            self.settings.device.trim().to_string()
        };
        self.model = model;
        self.device_req = requested.clone();
        self.st.model = self.model.clone();
        self.st.device_note.clear();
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
            return self.fail_cycle(why, false);
        }
        match Recorder::start(&self.settings.ffmpeg, &used) {
            Ok(r) => {
                self.recorder = Some(r);
                self.wav = self.recorder.as_ref().unwrap().path.to_string_lossy().into_owned();
                self.started = Instant::now();
                self.transcribe_started = None;
                self.paused_at = None;
                self.paused_total = Duration::ZERO;
                self.audio_detect = false;
                self.fallback_tried = false;
                self.st.phase = Phase::Starting;
                self.st.device = used;
                self.st.device_note = note;
                self.st.rec_id = 0;
            }
            Err(e) => self.fail_cycle(e, false),
        }
    }

    fn fail_cycle(&mut self, why: String, retryable: bool) {
        self.st.phase = Phase::Result;
        self.st.paused = false;
        self.st.error = why;
        self.st.text.clear();
        self.st.empty = false;
        self.st.copied = false;
        self.st.actual_ms = 0;
        self.st.retryable = retryable;
        self.st.levels.clear();
        self.st.mic_warn = false;
        self.st.paused = false;
    }

    fn fail_start(&mut self, cause: String) {
        if self.st.phase != Phase::Starting && self.st.phase != Phase::Recording {
            return;
        }
        let failed = self.st.device.clone();
        if self.st.phase == Phase::Starting && !self.fallback_tried {
            let devices = self.available_devices();
            if let Some(alt) = recorder::fallback_device(&failed, &devices, &self.settings.fallback_devices) {
                self.fallback_tried = true;
                if let Some(r) = &mut self.recorder {
                    r.cancel();
                }
                self.recorder = None;
                match Recorder::start(&self.settings.ffmpeg, &alt) {
                    Ok(r) => {
                        self.wav = r.path.to_string_lossy().into_owned();
                        self.recorder = Some(r);
                        self.started = Instant::now();
                        self.paused_at = None;
                        self.paused_total = Duration::ZERO;
                        self.st.phase = Phase::Starting;
                        self.st.device = alt.clone();
                        self.st.device_note = format!("\"{failed}\" failed ({}); using \"{alt}\"", cause.lines().next().unwrap_or(""));
                        self.st.error.clear();
                        return;
                    }
                    Err(e) => {
                        self.wav.clear();
                        return self.fail_cycle(format!("{e} (after \"{failed}\" failed: {cause})"), false);
                    }
                }
            }
        }
        // Mid-recording death can still yield a usable partial WAV.
        let keep = if self.st.phase == Phase::Recording && !self.wav.is_empty() && std::fs::metadata(&self.wav).is_ok_and(|m| m.len() >= 1000) {
            if let Some(r) = &mut self.recorder {
                r.stop();
            }
            true
        } else {
            if let Some(r) = &mut self.recorder {
                r.cancel();
            }
            self.wav.clear();
            false
        };
        self.recorder = None;
        self.fail_cycle(cause, keep);
    }

    fn check_recorder(&mut self) {
        match self.st.phase {
            Phase::Starting => {
                let Some(r) = &mut self.recorder else { return self.fail_cycle("microphone did not start".into(), false) };
                if r.exited() {
                    // Some devices deliver a short burst and exit; only a real amount of audio counts.
                    if r.bytes() > recorder::READY_BYTES {
                        self.st.phase = Phase::Recording;
                        self.started = Instant::now();
                    } else {
                        let why = format!("microphone error: {}", r.stderr_text());
                        self.fail_start(why);
                    }
                } else if r.bytes() > recorder::READY_BYTES {
                    self.st.phase = Phase::Recording;
                    self.started = Instant::now();
                    self.paused_at = None;
                    self.paused_total = Duration::ZERO;
                    self.audio_detect = false;
                    self.st.mic_warn = false;
                } else if self.started.elapsed() >= recorder::MIC_FAIL {
                    self.fail_start("microphone did not start (no audio captured within 10s)".into());
                }
            }
            Phase::Recording => {
                let (exited, paused) = match &mut self.recorder {
                    Some(r) => (r.exited(), r.paused),
                    None => return self.fail_cycle("recorder stopped unexpectedly".into(), false),
                };
                let elapsed = self.rec_elapsed();
                let mut peak = 0;
                if !paused && !exited {
                    if let Some(info) = recorder::wav_info(std::path::Path::new(&self.wav)) {
                        peak = recorder::sample_peak(std::path::Path::new(&self.wav), &info);
                    }
                }
                self.st.peak = peak;
                self.levels.push_back(level_from_peak(peak));
                while self.levels.len() > METER_BARS {
                    self.levels.pop_front();
                }
                if peak > recorder::AUDIO_PEAK_THRESHOLD {
                    self.audio_detect = true;
                }
                self.st.audio_detect = self.audio_detect;
                if exited {
                    self.st.peak = 0;
                    return self.fail_start("recorder stopped unexpectedly - is another app using the microphone?".into());
                }
                if !self.audio_detect && elapsed >= recorder::MIC_FAIL {
                    let why = "no audio captured in the first 10s - check your microphone and try again".to_string();
                    if let Some(r) = &mut self.recorder {
                        r.cancel();
                    }
                    self.recorder = None;
                    self.wav.clear();
                    self.levels.clear();
                    return self.fail_cycle(why, false);
                }
            }
            _ => {}
        }
    }

    fn pause(&mut self) {
        if self.st.phase != Phase::Recording {
            return;
        }
        let Some(r) = &mut self.recorder else { return };
        if self.st.paused {
            if r.resume() {
                if let Some(at) = self.paused_at.take() {
                    self.paused_total += at.elapsed();
                }
                self.st.paused = false;
            }
        } else if r.pause() {
            self.paused_at = Some(Instant::now());
            self.st.paused = true;
            self.st.peak = 0;
            self.levels.push_back(0);
            while self.levels.len() > METER_BARS {
                self.levels.pop_front();
            }
        }
    }

    fn stop(&mut self) {
        if self.st.phase == Phase::Starting {
            // No audio has arrived yet: stopping cancels cleanly instead of producing an empty file.
            self.cancel();
            return;
        }
        if self.st.phase != Phase::Recording {
            return;
        }
        let elapsed_ms = self.rec_elapsed().as_millis() as i64;
        self.st.phase = Phase::Stopping;
        self.st.paused = false;
        self.st.peak = 0;
        self.publish();
        let wav = self.wav.clone();
        if let Some(r) = &mut self.recorder {
            r.stop();
        }
        self.recorder = None;
        let ok = std::fs::metadata(&wav).is_ok_and(|m| m.len() >= 1000);
        if !ok {
            let _ = std::fs::remove_file(&wav);
            self.wav.clear();
            return self.fail_cycle("no audio captured (is the mic busy?)".into(), false);
        }
        let info = recorder::wav_info(std::path::Path::new(&wav));
        let mut audio_ms = info.as_ref().map_or(0, |i| i.duration_ms());
        if audio_ms <= 0 {
            audio_ms = elapsed_ms.max(1);
        }
        let audio = match std::fs::read(&wav) {
            Ok(a) => a,
            Err(e) => {
                self.wav.clear();
                return self.fail_cycle(format!("could not read recording: {e}"), false);
            }
        };
        let rec_id = self.store.as_ref().map(|s| s.create_recording(audio_ms, &self.model, &wav, &audio)).unwrap_or(0);
        self.st.audio_ms = audio_ms;
        self.st.rec_id = rec_id;
        self.st.text.clear();
        self.st.error.clear();
        self.st.empty = false;
        self.st.copied = false;
        self.st.actual_ms = 0;
        self.st.phase = Phase::Transcribing;
        self.transcribe_started = Some(Instant::now());
        self.started = Instant::now();
        self.paused_at = None;
        self.paused_total = Duration::ZERO;
        self.levels.clear();
        if let Some(s) = &self.store {
            let (est, fit) = s.predict(audio_ms, &self.model);
            self.st.est_ms = est;
            self.st.est_ok = fit.ok && est > 0;
            self.st.est_desc = fit.describe();
            self.fit = fit;
        }
        self.spawn_transcribe(wav, self.model.clone(), audio_ms, rec_id);
    }

    fn spawn_transcribe(&self, wav: String, model: String, _audio_ms: i64, rec_id: i64) {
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
            if self.wav == wav {
                self.wav.clear();
            }
        }
        self.st.phase = Phase::Result;
        self.st.paused = false;
        self.st.peak = 0;
        self.st.levels.clear();
        self.st.text = text;
        self.st.error = error.unwrap_or_default();
        self.st.empty = empty;
        self.st.copied = copied;
        self.st.actual_ms = ms;
        self.st.rec_id = rec_id;
        self.st.retryable = !self.st.error.is_empty() || self.st.empty;
        self.st.retryable &= !self.wav.is_empty() && std::fs::metadata(&self.wav).is_ok_and(|m| m.len() >= 1000);
    }

    fn retry(&mut self, id: i64) {
        if self.st.phase.busy() {
            self.post(Event::Notice("A recording is already in progress".into()));
            return;
        }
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
        self.levels.clear();
        self.recorder = None;
        self.wav = path.clone();
        self.model = if e.model.trim().is_empty() { self.settings.model.trim().to_string() } else { e.model.trim().to_string() };
        self.st.phase = Phase::Transcribing;
        self.st.text.clear();
        self.st.error.clear();
        self.st.empty = false;
        self.st.copied = false;
        self.st.actual_ms = 0;
        self.st.audio_ms = e.audio_ms;
        self.st.rec_id = id;
        self.st.model = self.model.clone();
        self.st.device.clear();
        self.st.device_note.clear();
        self.st.paused = false;
        self.st.peak = 0;
        self.transcribe_started = Some(Instant::now());
        self.started = Instant::now();
        let (est, fit) = store.predict(e.audio_ms, &self.model);
        self.st.est_ms = est;
        self.st.est_ok = fit.ok && est > 0;
        self.st.est_desc = fit.describe();
        self.fit = fit;
        // A fresh estimate on the next poll.
        self.publish();
        self.spawn_transcribe(path, self.model.clone(), e.audio_ms, id);
    }

    /// A retry could not even start (no entry, no audio). Show the reason in the small panel
    /// instead of leaving it looking as if it were still transcribing.
    fn retry_failed(&mut self, id: i64, why: &str) {
        self.recorder = None;
        self.wav.clear();
        self.st.phase = Phase::Result;
        self.st.paused = false;
        self.st.peak = 0;
        self.st.levels.clear();
        self.st.text.clear();
        self.st.error = why.into();
        self.st.empty = false;
        self.st.copied = false;
        self.st.retryable = false;
        self.st.actual_ms = 0;
        self.st.rec_id = id;
        self.post(Event::Notice(why.into()));
    }

    fn cancel(&mut self) {
        if self.st.phase != Phase::Starting && self.st.phase != Phase::Recording {
            return;
        }
        if let Some(r) = &mut self.recorder {
            r.cancel();
        }
        self.recorder = None;
        self.wav.clear();
        self.reset_cycle();
        self.st.phase = Phase::Idle;
    }

    fn owns_wav(&self, path: &str) -> bool {
        !path.is_empty() && path == self.wav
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
