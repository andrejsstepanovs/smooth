//! Speech to text inside Smooth.
//!
//! The small window is what a left click on the microphone opens: it lives only while a
//! recording or transcription is happening, with timer, live input level, pause/stop and the
//! transcription progress bar. The full window (right click) holds past conversations, failures,
//! the timing model and every option. Speech to text only ever uses the clipboard.
use crate::state::*;
use crate::ui::*;
use smooth_core::date::Date;
use smooth_core::i18n::tr;
use smooth_core::{rect, Rect};
use smooth_stt::{DoneStatus, JobStatus, LivePhase, Phase, QueuedStatus};
use std::rc::Rc;

const MINI: (f32, f32) = (430.0, 198.0);
const FULL: (f32, f32) = (880.0, 630.0);
const ROW: f32 = 64.0;

pub fn draw(ui: &mut Ui, v: SpeechView) {
    match v {
        SpeechView::Mini => mini(ui),
        SpeechView::Full => full(ui),
    }
}

fn clock(ms: u64) -> String {
    let s = ms / 1000;
    format!("{}:{:02}", s / 60, s % 60)
}
fn secs(ms: i64) -> String {
    format!("{:.2}s", ms.max(0) as f64 / 1000.0)
}
fn level_color(c: &smooth_core::color::Palette, lv: u8) -> smooth_core::color::Color {
    if lv >= 7 {
        c.bad
    } else if lv >= 4 {
        c.warn
    } else {
        c.good
    }
}

/// Horizontal progress line; value 0–1.
fn progress(ui: &Ui, r: Rect, v: f32, col: smooth_core::color::Color) {
    ui.p.fill(r, r.h / 2.0, ui.c.track);
    let v = v.clamp(0.0, 1.0);
    if v > 0.0 {
        ui.p.fill(rect(r.x, r.y, (r.w * v).max(r.h.min(r.w)), r.h), r.h / 2.0, col);
    }
}

// ---------------------------------------------------------------------------------------------
// The minimized recorder.

fn mini(ui: &mut Ui) {
    let c = ui.c;
    let s = ui.st.stt.clone();
    let mut a = ui.p.area().inset(18.0, 14.0);
    let mut top = a.cut_top(28.0);
    ui.icon_button(top.cut_right(28.0).center(26.0, 26.0), g::CLOSE, tr("Close"), Act::Close);
    top.cut_right(8.0);
    let (icon, col, title) = match s.phase {
        Phase::Starting => (g::MIC, c.warn, tr("Initializing microphone...")),
        Phase::Recording if s.paused => (g::PAUSE, c.warn, tr("Paused")),
        Phase::Recording => (g::MIC, c.bad, tr("Recording")),
        Phase::Stopping => (g::MIC, c.accent, tr("Finalizing...")),
        Phase::Transcribing => (g::MIC, c.accent, tr("Transcribing")),
        Phase::Result if !s.error.is_empty() => (g::MIC, c.bad, tr("Something went wrong")),
        Phase::Result if s.empty => (g::MIC, c.warn, tr("Nothing transcribed")),
        Phase::Result => (g::CHECK, c.good, tr("Copied to clipboard")),
        Phase::Idle => (g::MIC, c.text, tr("Speech to text")),
    };
    ui.p.icon(icon, top.cut_left(22.0).center(20.0, 20.0), 16.0, col);
    top.cut_left(7.0);
    ui.text(title, top, 14.0, 600, col);
    a.cut_top(4.0);

    match s.live.phase {
        LivePhase::Starting => starting(ui, a, &s),
        LivePhase::Recording => recording(ui, a, &s),
        LivePhase::Stopping => stopping(ui, a, &s),
        LivePhase::Idle => match s.phase {
            Phase::Transcribing => transcribing(ui, a, &s),
            Phase::Result => result(ui, a, &s),
            _ => idle(ui, a),
        },
    }
}

fn starting(ui: &mut Ui, mut a: Rect, s: &smooth_stt::Status) {
    let c = ui.c;
    let full = a;
    ui.para(tr("Waiting for the microphone to start capturing. The timer begins when audio arrives."), rect(a.x, a.y, a.w, 36.0), 12.5, c.dim);
    a.cut_top(40.0);
    if !s.device.is_empty() || !s.device_note.is_empty() {
        let d = mic_line(s);
        ui.text(&d, a.cut_top(20.0), 11.5, 400, if s.device_note.is_empty() { c.faint } else { c.warn });
    }
    if let Some(job) = &s.job {
        a.cut_top(4.0);
        background(ui, &mut a, job, &s.queue);
    } else if let Some(done) = &s.last_done {
        a.cut_top(4.0);
        background_done(ui, &mut a, done);
    }
    let btn = rect(full.right() - 96.0, full.bottom() - 34.0, 96.0, 32.0);
    ui.button(btn, None, tr("Cancel"), Kind::Normal, Act::SpeechCancel);
    spinning(ui, rect(full.x, full.bottom() - 30.0, 24.0, 24.0), s.live.elapsed_ms, c.warn);
}

fn stopping(ui: &mut Ui, mut a: Rect, s: &smooth_stt::Status) {
    let c = ui.c;
    ui.text(tr("Closing the audio file..."), rect(a.x, a.y + 24.0, a.w, 22.0), 14.0, 600, c.accent);
    progress(ui, rect(a.x, a.y + 62.0, a.w, 8.0), 0.5, c.accent);
    if let Some(job) = &s.job {
        a.cut_top(92.0);
        background(ui, &mut a, job, &s.queue);
    } else if let Some(done) = &s.last_done {
        a.cut_top(92.0);
        background_done(ui, &mut a, done);
    }
}

fn idle(ui: &mut Ui, a: Rect) {
    let c = ui.c;
    ui.para(tr("Click the microphone on the bar to start recording. Right-click it for history and options."), rect(a.x, a.y + 12.0, a.w, 60.0), 13.0, c.dim);
    let r = rect(a.x, a.bottom() - 34.0, 140.0, 32.0);
    ui.button(r, Some(g::MIC), tr("Record"), Kind::Primary, Act::Mic);
}

fn mic_line(s: &smooth_stt::Status) -> String {
    let mut d = if s.device.is_empty() { tr("microphone not selected").into() } else { format!("{}: {}", tr("mic"), s.device) };
    if !s.device_note.is_empty() {
        d += &format!("  |  {}", s.device_note);
    }
    d
}

fn spinning(ui: &Ui, r: Rect, ms: u64, col: smooth_core::color::Color) {
    let v = ((ms % 1200) as f32 / 1200.0).clamp(0.06, 0.94);
    ui.p.ring(r.cx(), r.cy(), r.w.min(r.h) / 2.0 - 2.0, 2.4, v, col, ui.c.track);
}

fn recording(ui: &mut Ui, mut a: Rect, s: &smooth_stt::Status) {
    let c = ui.c;
    let mut head = a.cut_top(40.0);
    let big = if s.paused { c.warn } else { c.bad };
    ui.text(&clock(s.elapsed_ms), head.cut_left(134.0), 32.0, 600, big);
    head.cut_left(8.0);
    let state = if s.paused { tr("PAUSED") } else { tr("REC") };
    ui.text(state, rect(head.x, head.y + 10.0, 70.0, 20.0), 12.0, 600, big);
    if !s.paused {
        ui.p.circle(head.x + 5.0, head.y + 30.0, 3.0, c.bad);
    }
    a.cut_top(4.0);

    // Live input level: the same logarithmic 0–8 scale the terminal equalizer used.
    let meter = a.cut_top(32.0);
    let bars = s.levels.len().clamp(1, 36);
    let gap = 3.0f32;
    let bw = ((meter.w - gap * (bars as f32 - 1.0)) / bars as f32).max(2.0).min(7.0);
    let total = bw * bars as f32 + gap * (bars as f32 - 1.0);
    let x0 = meter.x + (meter.w - total) / 2.0;
    let arr: Vec<u8> = if s.levels.is_empty() { vec![0; bars] } else { s.levels.clone() };
    for (i, lv) in arr.iter().take(bars).enumerate() {
        let h = 4.0 + (*lv as f32 / 8.0) * (meter.h - 4.0);
        let x = x0 + i as f32 * (bw + gap);
        let r = rect(x, meter.bottom() - h, bw, h);
        ui.p.fill(r, bw / 2.0, if *lv == 0 { c.track } else { level_color(&c, *lv) });
    }
    a.cut_top(2.0);

    let (line, line_c) = if s.mic_warn && !s.paused && !s.audio_detect {
        (tr("No audio detected - check your microphone").to_string(), c.warn)
    } else {
        (mic_line(s), if s.device_note.is_empty() { c.faint } else { c.warn })
    };
    ui.out.marquee = Some((a.cut_top(18.0), line, Ui::style(11.5, 400, line_c, smooth_compose::Align::Left)));
    a.cut_top(4.0);

    let mut buttons = a.cut_bottom(34.0);
    if let Some(job) = &s.job {
        a.cut_top(4.0);
        background(ui, &mut a, job, &s.queue);
    } else if let Some(done) = &s.last_done {
        a.cut_top(4.0);
        background_done(ui, &mut a, done);
    }
    let pause = rect(buttons.x, buttons.y, 118.0, 34.0);
    ui.button(pause, Some(if s.paused { g::PLAY } else { g::PAUSE }), if s.paused { tr("Resume") } else { tr("Pause") }, Kind::Normal, Act::SpeechPause);
    let stop = rect(pause.right() + 10.0, buttons.y, 150.0, 34.0);
    ui.button(stop, Some(g::STOP), tr("Stop & transcribe"), Kind::Primary, Act::SpeechStop);
    buttons.cut_left(20.0);
}

/// Progress percentage and estimated-time detail for one transcription job.
fn job_percent(elapsed_ms: u64, est_ok: bool, est_ms: i64, est_desc: &str) -> (f32, String) {
    let mut detail;
    let pct;
    if est_ok && est_ms > 0 {
        pct = (elapsed_ms as f32 / est_ms as f32).clamp(0.02, 0.99);
        detail = format!("{} {}  |  {}", tr("estimated"), secs(est_ms), est_desc);
        if elapsed_ms > est_ms as u64 + 1500 {
            detail = format!("{}  |  {}", detail, tr("taking longer than estimated"));
        }
    } else {
        pct = 0.08 + ((elapsed_ms % 1600) as f32 / 1600.0) * 0.30;
        detail = tr("estimating from history (none yet)").into();
    }
    (pct, detail)
}

/// Compact strip shown when an earlier transcription completed while the new recording is still
/// running: it pops at the bottom of the recorder without replacing or covering the live controls.
fn background_done(ui: &mut Ui, a: &mut Rect, done: &DoneStatus) {
    let c = ui.c;
    let r = a.cut_top(46.0);
    let (col, title) = if !done.error.is_empty() {
        (c.warn, tr("Previous transcription failed"))
    } else if done.empty {
        (c.warn, tr("Previous: nothing transcribed"))
    } else if done.copied {
        (c.good, tr("Copied to clipboard"))
    } else {
        (c.warn, tr("Transcript ready in history"))
    };
    ui.p.fill(r, 10.0, col.alpha(0.10));
    let icon = if done.error.is_empty() && !done.empty && done.copied { g::CHECK } else { g::MIC };
    ui.p.icon(icon, rect(r.x + 8.0, r.y + 6.0, 16.0, 16.0), 12.0, col);
    ui.text(title, rect(r.x + 30.0, r.y + 5.0, r.w - 36.0, 18.0), 11.5, 600, col);
    let body = if !done.error.is_empty() {
        done.error.replace(['\r', '\n'], " ")
    } else if done.empty {
        String::new()
    } else {
        done.text.replace(['\r', '\n'], " ")
    };
    if !body.is_empty() {
        ui.p.clip(rect(r.x + 30.0, r.y + 24.0, r.w - 36.0, 16.0));
        ui.text(&body, rect(r.x + 30.0, r.y + 24.0, r.w - 36.0, 16.0), 10.5, 400, c.dim);
        ui.p.unclip();
    }
}

/// Compact strip shown under a live recording while an earlier transcription is still running.
fn background(ui: &mut Ui, a: &mut Rect, job: &JobStatus, queue: &[QueuedStatus]) {
    let c = ui.c;
    let r = a.cut_top(46.0);
    let (pct, detail) = job_percent(job.elapsed_ms, job.est_ok, job.est_ms, &job.est_desc);
    ui.text(&format!("{} {:.0}%", tr("Transcribing previous"), pct * 100.0), rect(r.x, r.y, r.w - 96.0, 16.0), 11.5, 600, c.accent);
    if !queue.is_empty() {
        ui.right(&format!("{} {}", queue.len(), tr("queued")), rect(r.right() - 96.0, r.y, 96.0, 16.0), 11.5, 600, c.warn);
    }
    progress(ui, rect(r.x, r.y + 20.0, r.w, 6.0), pct, c.accent);
    let line = format!("{} {}  |  {}", tr("audio"), secs(job.audio_ms), detail);
    ui.p.clip(rect(r.x, r.y + 30.0, r.w, 14.0));
    ui.text(&line, rect(r.x, r.y + 30.0, r.w, 14.0), 10.5, 400, c.faint);
    ui.p.unclip();
}

fn transcribing(ui: &mut Ui, mut a: Rect, s: &smooth_stt::Status) {
    let c = ui.c;
    let buttons = a.cut_bottom(34.0);
    a.cut_bottom(4.0);
    let (elapsed_ms, audio_ms, est_ok, est_ms, est_desc) = match &s.job {
        Some(j) => (j.elapsed_ms, j.audio_ms, j.est_ok, j.est_ms, j.est_desc.clone()),
        None => (s.elapsed_ms, s.audio_ms, s.est_ok, s.est_ms, s.est_desc.clone()),
    };
    let mut head = a.cut_top(44.0);
    ui.text(&clock(elapsed_ms), head.cut_left(134.0), 34.0, 600, c.accent);
    head.cut_left(8.0);
    ui.text(tr("Please wait..."), rect(head.x, head.y + 12.0, 160.0, 20.0), 12.0, 400, c.dim);
    a.cut_top(6.0);

    // The progress bar is driven by the learned timing model. Without history it still moves,
    // but says honestly that there is no estimate yet.
    let (pct, detail) = job_percent(elapsed_ms, est_ok, est_ms, &est_desc);
    progress(ui, rect(a.x, a.y, a.w, 10.0), pct, c.accent);
    a.cut_top(16.0);
    let line = format!("{:.0}%  |  {}", pct * 100.0, detail);
    ui.out.marquee = Some((a.cut_top(20.0), line, Ui::style(11.5, 400, c.dim, smooth_compose::Align::Left)));
    a.cut_top(2.0);
    let mut status = format!("{} {}", tr("audio"), secs(audio_ms));
    if !s.queue.is_empty() {
        status += &format!("  |  {} {}", s.queue.len(), tr("queued"));
    }
    ui.text(&status, a.cut_top(18.0), 11.5, 400, if s.queue.is_empty() { c.faint } else { c.warn });
    ui.button(rect(buttons.x, buttons.y, 170.0, 34.0), Some(g::MIC), tr("New recording"), Kind::Primary, Act::Mic);
}

fn result(ui: &mut Ui, mut a: Rect, s: &smooth_stt::Status) {
    let c = ui.c;
    if !s.error.is_empty() {
        let err = s.error.clone();
        ui.para(&err, rect(a.x, a.y, a.w, 40.0), 12.5, c.bad);
        a.cut_top(46.0);
        let mut row = a.cut_bottom(34.0);
        if s.retryable {
            ui.button(rect(row.x, row.y, 104.0, 34.0), Some(g::RESTART), tr("Retry"), Kind::Primary, Act::SpeechRetry(s.rec_id));
            row.cut_left(114.0);
        }
        ui.button(rect(row.x, row.y, 140.0, 34.0), Some(g::MIC), tr("New recording"), Kind::Normal, Act::Mic);
        return;
    }
    if s.empty {
        ui.para(tr("Nothing was transcribed. The audio is kept so you can retry."), rect(a.x, a.y, a.w, 40.0), 12.5, c.warn);
        a.cut_top(46.0);
        let mut row = a.cut_bottom(34.0);
        ui.button(rect(row.x, row.y, 104.0, 34.0), Some(g::RESTART), tr("Retry"), Kind::Primary, Act::SpeechRetry(s.rec_id));
        row.cut_left(114.0);
        ui.button(rect(row.x, row.y, 140.0, 34.0), Some(g::MIC), tr("New recording"), Kind::Normal, Act::Mic);
        return;
    }
    let badge = if s.copied { tr("Copied to clipboard") } else { tr("Copy failed - copy it from history") };
    ui.p.fill(rect(a.x, a.y, 190.0, 24.0), 12.0, if s.copied { c.good } else { c.warn }.alpha(0.16));
    ui.text(badge, rect(a.x + 10.0, a.y + 2.0, 180.0, 20.0), 11.5, 600, if s.copied { c.good } else { c.warn });
    a.cut_top(32.0);
    let excerpt = s.text.replace('\n', " ");
    let h = ui.p.height(&excerpt, 13.0, 400, a.w).min(40.0);
    ui.p.clip(rect(a.x, a.y, a.w, 40.0));
    ui.para(&excerpt, rect(a.x, a.y, a.w, 40.0), 13.0, c.text);
    ui.p.unclip();
    a.cut_top(h.max(20.0) + 6.0);
    let mut row = a.cut_bottom(34.0);
    ui.button(rect(row.x, row.y, 150.0, 34.0), None, tr("New recording"), Kind::Normal, Act::Mic);
    row.cut_left(160.0);
    ui.button(rect(row.x, row.y, 150.0, 34.0), None, tr("Open history"), Kind::Normal, Act::SpeechOpenFull);
    row.cut_left(160.0);
    ui.text(&format!("{} {}", tr("took"), secs(s.actual_ms)), rect(row.x, row.y + 8.0, 100.0, 20.0), 11.5, 400, c.faint);
}

// ---------------------------------------------------------------------------------------------
// The full window: history, failures, timing and options.

pub fn size(st: &State, view: SpeechView) -> (f32, f32) {
    match view {
        SpeechView::Mini => {
            let s = &st.stt;
            // Extra height only while a second job is visible together with the recorder or the
            // transcribing screen gains the "New recording" button.
            let extra = match s.live.phase {
                LivePhase::Starting | LivePhase::Recording | LivePhase::Stopping if s.job.is_some() || s.last_done.is_some() => 52.0,
                LivePhase::Idle if s.job.is_some() => 46.0,
                _ => 0.0,
            };
            (MINI.0, MINI.1 + extra)
        }
        SpeechView::Full => FULL,
    }
}

fn section(ui: &mut Ui, a: &mut Rect, title: &str) {
    a.cut_top(10.0);
    let r = a.cut_top(28.0);
    ui.text(title, r.inset(4.0, 0.0), 12.5, 600, ui.c.dim);
}

fn note(ui: &mut Ui, a: &mut Rect, s: &str) {
    let w = a.w - 8.0;
    let h = ui.p.height(s, 12.5, 400, w);
    let r = a.cut_top(h + 12.0);
    ui.para(s, rect(r.x + 4.0, r.y + 4.0, w, h), 12.5, ui.c.dim);
}

fn stamp(ms: i64) -> String {
    let local = smooth_platform::util::to_local(ms / 1000);
    let day = Date::of(local);
    let secs = local.rem_euclid(86400);
    format!("{}-{:02}-{:02} {:02}:{:02}", day.y, day.m, day.d, secs / 3600, (secs % 3600) / 60)
}

fn full(ui: &mut Ui) {
    let c = ui.c;
    let st = ui.st;
    let s = st.stt.clone();
    let mut a = ui.p.area().inset(18.0, 14.0);
    let mut top = a.cut_top(42.0);
    ui.icon_button(top.cut_right(32.0).center(30.0, 30.0), g::CLOSE, tr("Close"), Act::Close);
    top.cut_right(10.0);

    let tabs = [
        (tr("History").to_string(), st.stt_tab == SttTab::History, Act::SpeechTab(SttTab::History)),
        (format!("{} ({})", tr("Failed"), st.stt_failed.len()), st.stt_tab == SttTab::Failed, Act::SpeechTab(SttTab::Failed)),
        (tr("Timing").to_string(), st.stt_tab == SttTab::Timing, Act::SpeechTab(SttTab::Timing)),
        (tr("Options").to_string(), st.stt_tab == SttTab::Options, Act::SpeechTab(SttTab::Options)),
    ];
    let tw: f32 = tabs.iter().map(|t| ui.p.measure(&t.0, 12.5, 600) + 26.0).fold(0.0, f32::max) * tabs.len() as f32;
    ui.segments(top.cut_right(tw.min(top.w * 0.68)), &tabs);
    top.cut_right(14.0);
    ui.p.icon(g::MIC, top.cut_left(20.0).center(18.0, 18.0), 15.0, c.accent);
    top.cut_left(8.0);
    ui.text(tr("Speech to text"), top, 18.0, 600, c.text);
    a.cut_top(6.0);

    if !st.stt_notice.is_empty() {
        let n = st.stt_notice.clone();
        ui.p.fill(a.cut_top(28.0), 9.0, c.warn.alpha(0.15));
        ui.text(&n, rect(a.x + 10.0, a.y - 26.0, a.w - 20.0, 22.0), 12.0, 400, c.warn);
    }

    let foot = a.cut_bottom(22.0);
    a.cut_bottom(6.0);
    // Footer: health and where transcripts go. Clipboard only, never simulated typing.
    let (dot, htxt) = if !s.health_checked {
        (c.faint, tr("Checking LiteLLM...").to_string())
    } else if s.health_ok {
        (c.good, format!("LiteLLM {}  |  {}", tr("ready"), if s.model.is_empty() { tr("no model") } else { &s.model }))
    } else {
        (c.bad, format!("LiteLLM {}: {}", tr("not ready"), s.health_detail))
    };
    ui.p.circle(foot.x + 5.0, foot.cy(), 4.0, dot);
    ui.text(&htxt, rect(foot.x + 16.0, foot.y, foot.w * 0.55, foot.h), 11.5, 400, c.dim);
    ui.right(tr("Successful transcripts are copied to the clipboard"), rect(foot.right() - foot.w * 0.42, foot.y, foot.w * 0.42, foot.h), 11.5, 400, c.faint);

    if st.stt_editor.is_some() {
        editor(ui, a);
        return;
    }
    // The body is painted by `body` inside the scrolling viewport.
    ui.out.body = Some((a, body_height(ui.st, a.w)));
}

fn body_height(st: &State, w: f32) -> f32 {
    match st.stt_tab {
        SttTab::Options => 1082.0 + st.stt_devices.len() as f32 * 44.0 + if st.stt_devices_error.is_empty() { 0.0 } else { 38.0 },
        SttTab::Timing => 470.0,
        SttTab::History | SttTab::Failed => {
            if st.stt_editor.is_some() {
                return 1.0;
            }
            if let Some(e) = selected(st) {
                if !e.error.is_empty() {
                    return 230.0;
                }
                // Wrapped transcript plus controls. 14 px text is about 16 px high per line.
                let lines = e.text.split('\n').map(|l| (l.chars().count() as f32 * 7.2 / (w - 40.0)).ceil().max(1.0)).sum::<f32>();
                let note = if e.status == "empty" { 46.0 } else { 0.0 };
                return 200.0 + lines * 17.0 + note;
            }
            let list = if st.stt_tab == SttTab::Failed { &st.stt_failed } else { &st.stt_history };
            let extra = if st.stt_tab == SttTab::Failed { 48.0 } else { 0.0 };
            list.len() as f32 * ROW + extra + 30.0
        }
    }
}

fn selected(st: &State) -> Option<&smooth_stt::Entry> {
    let id = st.stt_selected?;
    let list = if st.stt_selected_failed || st.stt_tab == SttTab::Failed { &st.stt_failed } else { &st.stt_history };
    list.iter().find(|e| e.id == id)
}

pub fn body(ui: &mut Ui) {
    match ui.st.stt_tab {
        SttTab::History | SttTab::Failed => history_body(ui),
        SttTab::Timing => timing(ui),
        SttTab::Options => options(ui),
    }
}

fn history_body(ui: &mut Ui) {
    let c = ui.c;
    let st = ui.st;
    let failed = st.stt_tab == SttTab::Failed;
    if let Some(e) = selected(st).cloned() {
        return detail(ui, &e, failed);
    }
    let mut a = ui.p.area();
    if !st.stt_notice.is_empty() {
        // Notice is also fixed in the header; nothing to repeat here.
    }
    let list: Vec<smooth_stt::Entry> = if failed { st.stt_failed.clone() } else { st.stt_history.clone() };
    if failed {
        let mut bar = a.cut_top(44.0);
        let n = list.len();
        ui.text(&format!("{} {}", n, if n == 1 { tr("failed or empty recording") } else { tr("failed or empty recordings") }), bar.cut_left(300.0), 12.5, 400, c.dim);
        if n > 0 {
            let w = 152.0;
            ui.button(rect(bar.right() - w, bar.y + 5.0, w, 32.0), Some(g::DELETE), tr("Delete all"), Kind::Normal, Act::SpeechClearFailed);
        }
    }
    if list.is_empty() {
        return ui.empty(a, g::MIC, if failed { tr("No failed recordings") } else { tr("No conversations yet") }, if failed { tr("Failures stay here with their audio, ready to retry") } else { tr("Click the microphone on the bar to record") });
    }
    for e in &list {
        let r = a.cut_top(ROW).inset(0.0, 2.0);
        let q = rect(r.x, r.y, r.w, r.h - 4.0);
        let s = ui.spot(q, &format!("{}, {}", stamp(e.created), if e.text.is_empty() { &e.error } else { &e.text }), 13.0, Act::SpeechSelect(Some(e.id), failed));
        s.role = Role::Radio(st.stt_selected == Some(e.id));
        if !ui.p.sees(q) {
            continue;
        }
        ui.p.fill(q, 12.0, c.card);
        let mut inner = q.inset(12.0, 4.0);
        let right = inner.cut_right(96.0);
        let badge = if e.status == "success" { tr("copied") } else if e.status == "empty" { tr("empty") } else if e.status == "pending" { tr("pending") } else { tr("failed") };
        let bc = if e.status == "success" { c.dim } else { c.warn };
        ui.right(badge, rect(right.x, right.y + 6.0, right.w, 18.0), 11.0, 600, bc);
        ui.right(&secs(e.audio_ms), rect(right.x, right.y + 26.0, right.w, 18.0), 11.0, 400, c.faint);
        let line1 = if !e.text.is_empty() { e.text.replace('\n', " ") } else if !e.error.is_empty() { e.error.replace('\n', " ") } else { tr("(no text)").into() };
        ui.p.clip(rect(inner.x, inner.y + 6.0, inner.w, 22.0));
        ui.text(&line1, rect(inner.x, inner.y + 6.0, inner.w + 600.0, 22.0), 13.0, 400, if e.text.is_empty() { c.dim } else { c.text });
        ui.p.unclip();
        let sub = format!("{}  |  {}", stamp(e.created), if e.model.is_empty() { tr("no model") } else { &e.model });
        ui.text(&sub, rect(inner.x, inner.y + 29.0, inner.w, 18.0), 11.5, 400, c.faint);
    }
}

fn detail(ui: &mut Ui, e: &smooth_stt::Entry, failed: bool) {
    let c = ui.c;
    let mut a = ui.p.area();
    let top = a.cut_top(42.0);
    let mut buttons: Vec<(Rect, &'static str, char, Kind, Act)> = vec![];
    let back = rect(top.x, top.y + 4.0, 86.0, 32.0);
    buttons.push((back, tr("Back"), g::BACK, Kind::Normal, Act::SpeechSelect(None, failed)));
    let mut x = back.right() + 8.0;
    let text = if e.text.is_empty() { e.error.clone() } else { e.text.clone() };
    let copyw = 92.0;
    buttons.push((rect(x, top.y + 4.0, copyw, 32.0), tr("Copy"), g::COPY, Kind::Normal, Act::SpeechCopy(text.clone())));
    x += copyw + 8.0;
    if e.status == "success" || !e.text.is_empty() {
        buttons.push((rect(x, top.y + 4.0, 86.0, 32.0), tr("Edit"), g::EDIT, Kind::Normal, Act::SpeechEdit(e.id)));
        x += 94.0;
    }
    if e.status != "success" {
        buttons.push((rect(x, top.y + 4.0, 92.0, 32.0), tr("Retry"), g::RESTART, Kind::Primary, Act::SpeechRetry(e.id)));
        x += 100.0;
    }
    buttons.push((rect(x, top.y + 4.0, 96.0, 32.0), tr("Delete"), g::DELETE, Kind::Normal, Act::SpeechDelete(e.id)));
    for (r, label, icon, kind, act) in buttons {
        ui.button(r, Some(icon), label, kind, act);
    }
    a.cut_top(6.0);
    let meta = format!("{}  |  {}  |  {} {}  |  {} {}", stamp(e.created), if e.model.is_empty() { tr("no model") } else { &e.model }, tr("audio"), secs(e.audio_ms), tr("transcribed in"), secs(e.transcribe_ms));
    let mr = a.cut_top(20.0);
    ui.p.clip(rect(mr.x, mr.y, mr.w, mr.h));
    ui.text(&meta, rect(mr.x, mr.y, mr.w + 600.0, mr.h), 11.5, 400, c.faint);
    ui.p.unclip();
    a.cut_top(8.0);
    if !e.error.is_empty() {
        let err_h = ui.p.height(&e.error, 12.5, 400, a.w).min(70.0);
        ui.para(&e.error, rect(a.x, a.y, a.w, err_h + 2.0), 12.5, c.bad);
        a.cut_top(err_h + 6.0);
        if !e.path.is_empty() {
            let saved = format!("{}: {}", tr("audio saved at"), e.path);
            let h = ui.p.height(&saved, 11.5, 400, a.w).min(40.0);
            ui.para(&saved, rect(a.x, a.y, a.w, h + 2.0), 11.5, c.faint);
            a.cut_top(h + 8.0);
        }
    } else if e.status == "empty" {
        let msg = tr("Nothing was transcribed. The audio is kept so you can retry from here or from the small recorder.");
        let h = ui.p.height(msg, 12.5, 400, a.w).min(46.0);
        ui.para(msg, rect(a.x, a.y, a.w, h + 2.0), 12.5, c.warn);
        a.cut_top(h + 8.0);
        if !e.path.is_empty() {
            let saved = format!("{}: {}", tr("audio saved at"), e.path);
            let h = ui.p.height(&saved, 11.5, 400, a.w).min(40.0);
            ui.para(&saved, rect(a.x, a.y, a.w, h + 2.0), 11.5, c.faint);
            a.cut_top(h + 8.0);
        }
    } else if e.status == "pending" {
        ui.para(tr("This transcription was interrupted before it finished. Retry uses the saved audio."), rect(a.x, a.y, a.w, 36.0), 12.5, c.warn);
        a.cut_top(42.0);
    }
    if !e.text.is_empty() {
        let h = ui.p.height(&e.text, 14.0, 400, a.w);
        ui.para(&e.text, rect(a.x, a.y, a.w, h + 2.0), 14.0, c.text);
    }
    let _ = top;
}

fn editor(ui: &mut Ui, mut a: Rect) {
    let c = ui.c;
    let Some(ta) = ui.st.stt_editor.clone() else { return };
    let bar = a.cut_top(38.0);
    ui.button(rect(bar.x, bar.y, 98.0, 32.0), Some(g::CHECK), tr("Save"), Kind::Primary, Act::SpeechSaveEdit);
    ui.button(rect(bar.x + 106.0, bar.y, 96.0, 32.0), None, tr("Cancel"), Kind::Normal, Act::SpeechCancelEdit);
    ui.text(tr("Enter saves · Shift+Enter adds a line · Esc cancels"), rect(bar.x + 214.0, bar.y + 6.0, bar.w - 214.0, 22.0), 11.5, 400, c.faint);
    a.cut_top(8.0);
    ui.p.fill(a, 14.0, c.well);
    let inner = a.inset(14.0, 10.0);
    let line_h = 21.0;
    let size = 14.0;
    let lines: Vec<&str> = ta.text.split('\n').collect();
    let caret_line = ta.line_of(ta.caret);
    let vis = ((inner.h / line_h).floor() as usize).max(1);
    let first = caret_line.saturating_sub(vis.saturating_sub(2)).min(lines.len().saturating_sub(1));
    let last = (first + vis).min(lines.len());
    let prefix: usize = lines.iter().take(caret_line).map(|l| l.chars().count() + 1).sum();
    let col = ta.caret.saturating_sub(prefix);
    let mut caret_rect = None;
    for (i, line) in lines.iter().enumerate().take(last).skip(first) {
        let y = inner.y + (i - first) as f32 * line_h;
        ui.text(line, rect(inner.x, y, inner.w, line_h), size, 400, c.text);
        if i == caret_line {
            let x = inner.x + ui.p.measure(&line.chars().take(col).collect::<String>(), size, 400);
            caret_rect = Some(rect(x, y + 2.0, 1.6, line_h - 3.0));
        }
    }
    if let Some(r) = caret_rect {
        ui.p.fill(r, 0.5, c.accent);
    }
    // A quiet scrollbar hint.
    if lines.len() > vis {
        let track = rect(a.right() - 5.0, a.y + 8.0, 2.0, a.h - 16.0);
        ui.p.fill(track, 1.0, c.track);
        let frac = first as f32 / (lines.len() - vis) as f32;
        let th = (vis as f32 / lines.len() as f32) * track.h;
        ui.p.fill(rect(track.x, track.y + frac * (track.h - th), track.w, th), 1.0, c.dim);
    }
}

fn timing(ui: &mut Ui) {
    let c = ui.c;
    let mut a = ui.p.area();
    let Some((model, points, fit)) = ui.st.stt_chart.clone() else {
        return ui.empty(a, g::CLOCK, tr("Timing model"), tr("Open this tab to load the learned timings"));
    };
    ui.text(&format!("{}: {}", tr("model"), if model.is_empty() { tr("no model") } else { &model }), a.cut_top(24.0), 13.0, 600, c.text);
    if points.is_empty() {
        return ui.empty(a, g::CLOCK, tr("No successful transcriptions yet"), tr("The progress bar learns after a few finished recordings"));
    }
    let chart = rect(a.x, a.y + 8.0, a.w, 300.0);
    ui.p.fill(chart, 14.0, c.card);
    // Leave room below the plot for the horizontal label and the model summary line.
    let plot = rect(chart.x + 54.0, chart.y + 22.0, chart.w - 74.0, chart.h - 22.0 - 62.0);
    let (mut max_x, mut max_y) = (1.0f64, 1.0f64);
    for (x, y) in &points {
        max_x = max_x.max(*x as f64);
        max_y = max_y.max(*y as f64);
    }
    if fit.ok {
        let y = fit.slope * max_x + fit.intercept;
        max_y = max_y.max(y.max(0.0));
    }
    max_x *= 1.05;
    max_y *= 1.12;
    // Axes.
    ui.p.fill(rect(plot.x, plot.bottom(), plot.w, 1.0), 0.0, c.line);
    ui.p.fill(rect(plot.x, plot.y, 1.0, plot.h), 0.0, c.line);
    let px = |x: f64| plot.x + (x / max_x) as f32 * plot.w;
    let py = |y: f64| plot.bottom() - (y / max_y).clamp(0.0, 1.0) as f32 * plot.h;
    if fit.ok {
        let y0 = fit.intercept.max(0.0);
        let y1 = (fit.slope * max_x + fit.intercept).max(0.0);
        let (a0, b0, a1, b1) = (px(0.0), py(y0), px(max_x), py(y1));
        if a0 != a1 {
            let m = (b1 - b0) / (a1 - a0);
            let mut last = (a0, b0);
            let steps = 90;
            for i in 1..=steps {
                let x = a0 + (a1 - a0) * i as f32 / steps as f32;
                let y = b0 + (x - a0) * m;
                ui.p.fill(rect(last.0.min(x), last.1.min(y), (x - last.0).abs().max(1.8), (y - last.1).abs().max(1.8)), 1.0, c.accent);
                last = (x, y);
            }
        }
    }
    for (x, y) in &points {
        ui.p.circle(px(*x as f64), py(*y as f64), 3.2, c.good);
    }
    ui.text(&format!("{} {}", tr("audio"), secs(max_x as i64).replace("s", "")), rect(plot.x, plot.bottom() + 4.0, 200.0, 18.0), 11.0, 400, c.faint);
    ui.right(&format!("{} {}", tr("time"), secs(max_y as i64)), rect(plot.x, plot.y - 6.0, plot.w, 18.0), 11.0, 400, c.faint);
    ui.text(&format!("{}: {}", tr("model"), fit.describe()), rect(chart.x + 20.0, chart.bottom() - 30.0, chart.w - 40.0, 20.0), 12.5, 600, c.text);
    a.cut_top(318.0);
    note(ui, &mut a, tr("Each green dot is a successful transcription. The line is the least-squares fit used by the progress bar; outliers beyond 2.5 sigma are left out. Only this model's recordings teach it."));
}

fn field_row(ui: &mut Ui, a: &mut Rect, title: &str, sub: &str, f: Field, hint: &str, w: f32) {
    let r = a.cut_top(if sub.is_empty() { 54.0 } else { 66.0 }).inset(0.0, 3.0);
    let c = ui.c;
    ui.p.fill(r, 14.0, c.card);
    let q = r.inset(16.0, 0.0);
    let fw = w.min(q.w * 0.52);
    let tw = q.w - fw - 14.0;
    if sub.is_empty() {
        ui.text(title, rect(q.x, q.y, tw, q.h), 13.5, 400, c.text);
    } else {
        ui.text(title, rect(q.x, q.y + 10.0, tw, 20.0), 13.5, 400, c.text);
        ui.text(sub, rect(q.x, q.y + 31.0, tw, 18.0), 11.5, 400, c.faint);
    }
    ui.field(rect(q.right() - fw, q.cy() - 17.0, fw, 34.0), f, hint, None, 13.0);
    if let Some(s) = ui.out.spots.last_mut() {
        s.detail = title.into();
    }
}

fn options(ui: &mut Ui) {
    let c = ui.c;
    let mut a = ui.p.area();
    let cfg = ui.st.cfg.stt.clone();
    let s = ui.st.stt.clone();
    let devices = ui.st.stt_devices.clone();
    let dev_err = ui.st.stt_devices_error.clone();

    section(ui, &mut a, tr("Connection"));
    field_row(ui, &mut a, tr("LiteLLM proxy URL"), tr("Base address only, for example https://llm.example.com or http://localhost:4000"), Field::SttProxy, "https://...", 310.0);
    field_row(ui, &mut a, tr("API key"), tr("Stored in local Smooth config.toml; masked here and never written to logs"), Field::SttKey, "sk-...", 310.0);
    field_row(ui, &mut a, tr("Transcription model"), tr("For example parakeet-tdt or whisper-1"), Field::SttModel, "model name", 230.0);
    let r = a.cut_top(54.0).inset(0.0, 3.0);
    ui.p.fill(r, 14.0, c.card);
    let mut q = r.inset(16.0, 0.0);
    ui.button(rect(q.right() - 142.0, q.cy() - 16.0, 142.0, 32.0), None, tr("Check now"), Kind::Normal, Act::SpeechHealth);
    let htxt = if !s.health_checked {
        tr("Not checked yet").to_string()
    } else if s.health_ok {
        format!("{} - {}", tr("LiteLLM ready"), s.health_detail)
    } else {
        format!("{}: {}", tr("LiteLLM not ready"), s.health_detail)
    };
    q.cut_right(154.0);
    ui.text(tr("Connection test"), rect(q.x, q.y + 8.0, q.w, 20.0), 13.5, 400, c.text);
    ui.text(&htxt, rect(q.x, q.y + 29.0, q.w, 18.0), 11.5, 400, if s.health_checked && s.health_ok { c.good } else if s.health_checked { c.bad } else { c.faint });
    ui.out.marquee = Some((rect(r.x + 16.0, r.y + 29.0, r.w - 190.0, 18.0), htxt, Ui::style(11.5, 400, if s.health_checked && s.health_ok { c.good } else if s.health_checked { c.bad } else { c.faint }, smooth_compose::Align::Left)));

    section(ui, &mut a, tr("Microphone"));
    let win_default = ui.st.stt_windows_default.clone();
    let wr = a.cut_top(62.0).inset(0.0, 3.0);
    ui.p.fill(wr, 14.0, c.card);
    ui.toggle(wr, 16.0, 14.0, cfg.use_windows_default, tr("Use the Windows default microphone"), Act::Set(Rc::new(|c: &mut smooth_core::config::Config| c.stt.use_windows_default ^= true)));
    ui.text(tr("Use the Windows default microphone"), rect(wr.x + 16.0, wr.y + 10.0, wr.w - 112.0, 22.0), 13.5, 400, c.text);
    let wsub = if win_default.is_empty() { tr("Windows did not report a default microphone").to_string() } else { format!("{}: {}", tr("Windows default"), win_default) };
    ui.text(&wsub, rect(wr.x + 16.0, wr.y + 32.0, wr.w - 112.0, 18.0), 11.5, 400, if win_default.is_empty() { c.warn } else { c.faint });
    field_row(ui, &mut a, tr("Preferred microphone"), tr("Manual override, used when the Windows default toggle is off"), Field::SttDevice, "Microphone (...)", 360.0);
    field_row(ui, &mut a, tr("Fallback preference"), tr("Comma-separated fragments, in priority order"), Field::SttFallback, "airpods, earpods, headset", 310.0);
    field_row(ui, &mut a, tr("FFmpeg executable"), tr("Name on PATH or a full path to ffmpeg.exe"), Field::SttFfmpeg, "ffmpeg", 310.0);

    let r = a.cut_top(46.0).inset(0.0, 3.0);
    ui.p.fill(r, 14.0, c.card);
    let mut q = r.inset(16.0, 0.0);
    ui.button(rect(q.right() - 106.0, q.cy() - 16.0, 106.0, 32.0), Some(g::RESTART), tr("Refresh"), Kind::Normal, Act::SpeechDevices);
    q.cut_right(120.0);
    ui.text(tr("Detected microphones"), rect(q.x, q.y + 2.0, q.w, 20.0), 13.5, 400, c.text);
    ui.text(
        if devices.is_empty() {
            tr("None listed yet; refresh after checking the FFmpeg path")
        } else if cfg.use_windows_default {
            tr("Windows default is highlighted; click another device to override it manually")
        } else {
            tr("Click a device to make it the preferred microphone")
        },
        rect(q.x, q.y + 22.0, q.w, 18.0),
        11.5,
        400,
        c.faint,
    );
    if !dev_err.is_empty() {
        let e = dev_err.clone();
        ui.para(&e, rect(a.x + 8.0, a.y + 4.0, a.w - 16.0, 32.0), 11.5, c.warn);
        a.cut_top(38.0);
    }
    for d in &devices {
        let row = a.cut_top(44.0).inset(0.0, 2.0);
        if !ui.p.sees(row) {
            continue;
        }
        ui.p.fill(row, 11.0, c.well);
        let is_cur = if cfg.use_windows_default && !win_default.is_empty() {
            smooth_stt::recorder::same_device(&win_default, d)
        } else {
            d == &cfg.device
        };
        ui.p.icon(if is_cur { g::CHECK } else { g::MIC }, rect(row.x + 10.0, row.y, 20.0, row.h), 13.0, if is_cur { c.good } else { c.dim });
        ui.text(d, rect(row.x + 38.0, row.y, row.w - 170.0, row.h), 12.5, 400, if is_cur { c.good } else { c.text });
        if is_cur {
            ui.right(tr("in use"), rect(row.right() - 86.0, row.y, 76.0, row.h), 11.5, 600, c.good);
        } else {
            let b = rect(row.right() - 84.0, row.cy() - 15.0, 74.0, 30.0);
            ui.button(b, None, tr("Use"), Kind::Normal, Act::SpeechPickDevice(d.clone()));
        }
    }

    section(ui, &mut a, tr("History and behaviour"));
    field_row(ui, &mut a, tr("History database"), tr("Empty uses the stt CLI's database (%USERPROFILE%\\.local\\share\\stt\\stt.db)"), Field::SttDb, "C:\\...\\stt.db", 350.0);
    // Effective path and database status.
    let db = format!("{}: {}  ({})", tr("database"), s.db_path, if s.db_ok { tr("open") } else { tr("unavailable") });
    ui.out.marquee = Some((a.cut_top(22.0), db, Ui::style(11.5, 400, if s.db_ok { c.faint } else { c.warn }, smooth_compose::Align::Left)));
    let r = a.cut_top(54.0).inset(0.0, 3.0);
    let auto = cfg.auto_copy;
    ui.p.fill(r, 14.0, c.card);
    ui.toggle(r, 16.0, 14.0, auto, tr("Copy successful transcripts to the clipboard"), Act::Set(Rc::new(|c: &mut smooth_core::config::Config| c.stt.auto_copy ^= true)));
    ui.text(tr("Copy successful transcripts to the clipboard"), rect(r.x + 16.0, r.y + 15.0, r.w - 120.0, 24.0), 13.5, 400, c.text);
    let r = a.cut_top(54.0).inset(0.0, 3.0);
    ui.p.fill(r, 14.0, c.card);
    let q = r.inset(16.0, 0.0);
    ui.button(rect(q.right() - 126.0, q.cy() - 16.0, 126.0, 32.0), Some(g::CHECK), tr("Apply"), Kind::Primary, Act::SpeechSaveOptions);
    ui.text(tr("Request timeout (seconds)"), rect(q.x, q.y + 10.0, 250.0, 20.0), 13.5, 400, c.text);
    ui.text(&format!("{} s  -  edit timeout_seconds under [stt] in config.toml for a different value", cfg.timeout_seconds), rect(q.x, q.y + 30.0, q.w - 136.0, 18.0), 11.5, 400, c.faint);
    a.cut_top(10.0);
    note(ui, &mut a, tr("Fields save when you press Enter or leave them. Configuration lives in %LOCALAPPDATA%\\Smooth\\config.toml under [stt]; nothing about the service is hard-coded."));
}
