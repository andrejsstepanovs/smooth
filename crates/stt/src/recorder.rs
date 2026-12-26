//! Microphone capture with FFmpeg's DirectShow input, device resolution and WAV inspection.
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use windows::Win32::Devices::Properties::DEVPKEY_Device_FriendlyName;
use windows::Win32::Foundation::{CloseHandle, PROPERTYKEY, HANDLE};
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::*;
use windows::Win32::System::Threading::{OpenProcess, PROCESS_SUSPEND_RESUME};

pub const READY_BYTES: u64 = 1024;
pub const AUDIO_PEAK_THRESHOLD: i32 = 16;
pub const MIC_WARN: Duration = Duration::from_millis(2500);
pub const MIC_FAIL: Duration = Duration::from_secs(10);
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[link(name = "ntdll")]
extern "system" {
    fn NtSuspendProcess(process: HANDLE) -> i32;
    fn NtResumeProcess(process: HANDLE) -> i32;
}

/// Lowercase, collapse spaces, and drop the "2- " duplicate prefix Windows adds inside brackets.
pub fn normalize_device_name(s: &str) -> String {
    let s = s.trim().to_lowercase().split_whitespace().collect::<Vec<_>>().join(" ");
    let Some(open) = s.find('(') else { return s };
    let rest = &s[open + 1..];
    let n = rest.bytes().take_while(u8::is_ascii_digit).count();
    if n > 0 && rest[n..].starts_with("- ") {
        format!("{}{}", &s[..=open], &rest[n + 2..])
    } else {
        s
    }
}

fn find_device(requested: &str, devices: &[String]) -> Option<usize> {
    let r = normalize_device_name(requested);
    if r.is_empty() {
        return None;
    }
    if let Some(i) = devices.iter().position(|d| normalize_device_name(d) == r) {
        return Some(i);
    }
    devices.iter().position(|d| {
        let n = normalize_device_name(d);
        n.contains(&r) || r.contains(&n)
    })
}

/// Whether two microphone names refer to the same capture device.
pub fn same_device(a: &str, b: &str) -> bool {
    find_device(a, &[b.to_string()]).is_some()
}

/// Friendly name of the microphone Windows itself currently has selected as its default recording
/// device (console first, then communications, then multimedia). This follows Settings > Sound >
/// Input and Bluetooth/USB hot-plugging, so no microphone name has to be kept in config.
pub fn windows_default_device() -> Option<String> {
    unsafe {
        // The engine actor and UI thread may not have initialized COM yet. A wrong-mode error just
        // means COM is already up on this thread, which is fine for this call.
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let e: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).ok()?;
        for role in [eConsole, eCommunications, eMultimedia] {
            let Ok(d) = e.GetDefaultAudioEndpoint(eCapture, role) else { continue };
            let Ok(p) = d.OpenPropertyStore(STGM_READ) else { continue };
            let key = PROPERTYKEY { fmtid: DEVPKEY_Device_FriendlyName.fmtid, pid: DEVPKEY_Device_FriendlyName.pid };
            let Ok(v) = p.GetValue(&key) else { continue };
            let name = v.to_string();
            if !name.trim().is_empty() {
                return Some(name);
            }
        }
        None
    }
}

/// Match the Windows default endpoint against DirectShow's device list. Exact (normalized) and
/// containment matches win; otherwise compare meaningful words because the two APIs occasionally
/// spell the same endpoint slightly differently.
fn find_windows_default(default: &str, devices: &[String]) -> Option<usize> {
    if let Some(i) = find_device(default, devices) {
        return Some(i);
    }
    let words = |s: &str| -> Vec<String> {
        s.to_lowercase()
            .split(|c: char| !c.is_alphanumeric())
            .filter(|w| w.len() >= 4 && !matches!(*w, "microphone" | "headset" | "audio" | "device" | "stereo" | "hands"))
            .map(str::to_string)
            .collect()
    };
    let want = words(default);
    if want.is_empty() {
        return None;
    }
    devices.iter().position(|d| {
        let have = words(d);
        let shared = want.iter().filter(|w| have.contains(w)).count();
        shared > 0 && shared * 2 >= want.len()
    })
}

/// Choose the microphone when following Windows: the Windows default capture endpoint matched to
/// DirectShow's list, then fallback name fragments, then the first captured device. Never silently
/// pretends the Windows default is in use when it is not.
pub fn resolve_windows_default(windows_default: Option<&str>, devices: &[String], fallbacks: &[String]) -> (String, String) {
    let wd = windows_default.map(str::trim).filter(|s| !s.is_empty());
    if devices.is_empty() {
        return (wd.unwrap_or("").to_string(), String::new());
    }
    if let Some(d) = wd {
        if let Some(i) = find_windows_default(d, devices) {
            return (devices[i].clone(), String::new());
        }
    }
    if let Some(alt) = find_pattern(fallbacks, devices) {
        let note = match wd {
            Some(d) => format!("Windows default \"{d}\" is not available; using \"{alt}\""),
            None => format!("Windows did not report a default microphone; using \"{alt}\""),
        };
        return (alt, note);
    }
    let first = devices[0].clone();
    let note = match wd {
        Some(d) => format!("Windows default \"{d}\" is not available; using \"{first}\""),
        None => format!("Windows did not report a default microphone; using \"{first}\""),
    };
    (first, note)
}

fn find_pattern(patterns: &[String], devices: &[String]) -> Option<String> {
    for p in patterns {
        let p = p.trim().to_lowercase();
        if p.is_empty() {
            continue;
        }
        for d in devices {
            if d.to_lowercase().contains(&p) {
                return Some(d.clone());
            }
        }
    }
    None
}

/// Preferred microphone when present, otherwise the first available fallback; never invents a device.
pub fn resolve_device(requested: &str, devices: &[String], fallbacks: &[String]) -> (String, String) {
    if devices.is_empty() {
        return (requested.to_string(), String::new());
    }
    if !requested.is_empty() {
        if let Some(i) = find_device(requested, devices) {
            return (devices[i].clone(), String::new());
        }
        if let Some(alt) = find_pattern(fallbacks, devices) {
            return (alt.clone(), format!("\"{requested}\" is not connected; using \"{alt}\""));
        }
        return (requested.to_string(), format!("\"{requested}\" is not connected"));
    }
    if let Some(alt) = find_pattern(fallbacks, devices) {
        return (alt, String::new());
    }
    (String::new(), String::new())
}

/// An available device different from the one that just failed, preferring fallback patterns.
pub fn fallback_device(primary: &str, devices: &[String], fallbacks: &[String]) -> Option<String> {
    let p = normalize_device_name(primary);
    if let Some(alt) = find_pattern(fallbacks, devices) {
        if normalize_device_name(&alt) != p {
            return Some(alt);
        }
    }
    devices.iter().find(|d| normalize_device_name(d) != p).cloned()
}

/// Enumerate DirectShow capture devices by reading FFmpeg's listing from stderr.
pub fn list_devices(ffmpeg: &str) -> Result<Vec<String>, String> {
    let out = Command::new(ffmpeg)
        .args(["-hide_banner", "-list_devices", "true", "-f", "dshow", "-i", "dummy"])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|e| format!("{ffmpeg}: {e}"))?;
    let text = String::from_utf8_lossy(&out.stderr);
    let mut devs = vec![];
    let (mut in_audio, mut sectioned) = (false, false);
    for line in text.lines() {
        let line = line.trim();
        if line.contains("DirectShow audio devices") {
            in_audio = true;
            sectioned = true;
            continue;
        }
        if line.contains("DirectShow video devices") {
            in_audio = false;
            sectioned = true;
            continue;
        }
        let Some(q) = line.find('"') else { continue };
        let rest = &line[q + 1..];
        let Some(end) = rest.find('"') else { continue };
        let name = &rest[..end];
        if name == "dummy" {
            continue;
        }
        let tail = rest[end + 1..].trim();
        if sectioned {
            if in_audio {
                devs.push(name.to_string());
            }
        } else if tail.starts_with("(audio)") {
            devs.push(name.to_string());
        }
    }
    if devs.is_empty() {
        let hint = text.lines().rev().find(|l| !l.trim().is_empty()).map(|l| short_line(l)).unwrap_or_default();
        return Err(if hint.is_empty() { "no microphones found".into() } else { hint });
    }
    Ok(devs)
}

fn short_line(s: &str) -> String {
    let s = s.lines().next().unwrap_or(s).trim();
    if s.chars().count() > 120 { s.chars().take(119).collect::<String>() + "." } else { s.to_string() }
}

#[derive(Clone, Debug, Default)]
pub struct WavInfo {
    pub data_offset: u64,
    pub data_len: u64,
    pub channels: u16,
    pub rate: u32,
    pub bits: u16,
}
impl WavInfo {
    pub fn duration_ms(&self) -> i64 {
        let bytes_per_sec = self.rate as f64 * self.channels as f64 * (self.bits.max(8) as f64 / 8.0);
        if bytes_per_sec <= 0.0 {
            0
        } else {
            (self.data_len as f64 * 1000.0 / bytes_per_sec) as i64
        }
    }
}

/// Read only the header of a WAV, including while FFmpeg is still appending to it.
pub fn wav_info(path: &Path) -> Option<WavInfo> {
    let mut f = File::open(path).ok()?;
    let total = f.metadata().ok()?.len();
    if total < 44 {
        return None;
    }
    let mut head = [0u8; 12];
    f.read_exact(&mut head).ok()?;
    if &head[0..4] != b"RIFF" || &head[8..12] != b"WAVE" {
        return None;
    }
    let mut at = 12u64;
    let (mut channels, mut rate, mut bits, mut block_align) = (1u16, 44100u32, 16u16, 2u16);
    while at + 8 <= total {
        f.seek(SeekFrom::Start(at)).ok()?;
        let mut ch = [0u8; 8];
        f.read_exact(&mut ch).ok()?;
        let size = u32::from_le_bytes([ch[4], ch[5], ch[6], ch[7]]) as u64;
        let kind = &ch[0..4];
        if kind == b"fmt " && size >= 16 && at + 24 <= total {
            let mut fmt = [0u8; 16];
            f.read_exact(&mut fmt).ok()?;
            channels = u16::from_le_bytes([fmt[2], fmt[3]]).max(1);
            rate = u32::from_le_bytes([fmt[4], fmt[5], fmt[6], fmt[7]]).max(1);
            block_align = u16::from_le_bytes([fmt[12], fmt[13]]).max(1);
            bits = u16::from_le_bytes([fmt[14], fmt[15]]);
        } else if kind == b"data" {
            let offset = at + 8;
            let avail = total.saturating_sub(offset);
            let len = if size == 0 || size == 0xFFFF_FFFF || size > avail { avail } else { size };
            return Some(WavInfo { data_offset: offset, data_len: len, channels, rate, bits });
        }
        at = at.checked_add(8)?.checked_add(size + (size & 1))?;
    }
    // FFmpeg can leave the header incomplete for a moment; the default layout is 44 bytes.
    let _ = block_align;
    (total > 44).then_some(WavInfo { data_offset: 44, data_len: total - 44, channels, rate, bits })
}

/// Largest absolute 16-bit sample near the end of the data chunk. Good enough for a live meter.
pub fn sample_peak(path: &Path, info: &WavInfo) -> i32 {
    let Ok(mut f) = File::open(path) else { return 0 };
    let total = f.metadata().map_or(0, |m| m.len());
    if total <= info.data_offset + 64 {
        return 0;
    }
    let want = 32 * 1024u64;
    let mut start = (total - want).max(info.data_offset);
    if info.bits == 16 && (start - info.data_offset) % 2 != 0 {
        start += 1;
    }
    if f.seek(SeekFrom::Start(start)).is_err() {
        return 0;
    }
    let mut buf = vec![];
    if f.read_to_end(&mut buf).is_err() || buf.len() < 2 {
        return 0;
    }
    let mut peak = 0i32;
    if info.bits == 16 {
        for ch in buf.chunks_exact(2) {
            peak = peak.max((i16::from_le_bytes([ch[0], ch[1]]) as i32).abs());
        }
    } else if info.bits == 32 {
        for ch in buf.chunks_exact(4) {
            let v = i32::from_le_bytes([ch[0], ch[1], ch[2], ch[3]]) / 65536;
            peak = peak.max(v.abs());
        }
    }
    peak
}

static NEXT_WAV: AtomicU64 = AtomicU64::new(0);

fn temp_wav() -> PathBuf {
    let n = NEXT_WAV.fetch_add(1, Ordering::Relaxed);
    let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
    std::env::temp_dir().join(format!("smooth-stt-{}-{}-{}.wav", std::process::id(), stamp, n))
}

/// One FFmpeg recorder writing a PCM WAV. The process is suspended for pause and asked to quit
/// with `q`, so the WAV header is finalized instead of being cut off.
pub struct Recorder {
    child: Child,
    pub path: PathBuf,
    stdin: Option<ChildStdin>,
    stderr: Arc<Mutex<String>>,
    err_thread: Option<JoinHandle<()>>,
    pump_thread: Option<JoinHandle<()>>,
    pub paused: bool,
}

impl Recorder {
    pub fn start(ffmpeg: &str, device: &str) -> Result<Recorder, String> {
        let path = temp_wav();
        // A file output would sit in FFmpeg's 256 KiB stdio buffer, making the live meter and
        // "initializing" state lag by seconds. The WAV therefore goes through stdout in small
        // flushed chunks, exactly like the stt CLI, and we tee it to disk ourselves.
        let mut cmd = Command::new(ffmpeg);
        cmd.args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-flush_packets",
            "1",
            "-f",
            "dshow",
            "-i",
            &format!("audio={device}"),
            "-ac",
            "1",
            "-ar",
            "44100",
            "-c:a",
            "pcm_s16le",
            "-f",
            "wav",
            "-",
        ])
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
        File::create(&path).map_err(|e| format!("cannot create recording file: {e}"))?;
        let mut child = cmd.spawn().map_err(|e| format!("cannot start {ffmpeg}: {e}"))?;
        let stdin = child.stdin.take();
        let pump_thread = child.stdout.take().map(|mut out| {
            let sink = path.clone();
            std::thread::spawn(move || {
                let mut file = match File::create(&sink) {
                    Ok(f) => f,
                    Err(_) => return,
                };
                let mut buf = [0u8; 8192];
                loop {
                    match out.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            if file.write_all(&buf[..n]).is_err() {
                                break;
                            }
                            // Make the newest bytes visible to wav_info/sample_peak immediately.
                            let _ = file.flush();
                        }
                    }
                }
            })
        });
        let stderr = Arc::new(Mutex::new(String::new()));
        let err_thread = child.stderr.take().map(|mut pipe| {
            let sink = stderr.clone();
            std::thread::spawn(move || {
                let mut buf = [0u8; 1024];
                while let Ok(n) = pipe.read(&mut buf) {
                    if n == 0 {
                        break;
                    }
                    let mut s = sink.lock().unwrap();
                    if s.len() < 8192 {
                        s.push_str(&String::from_utf8_lossy(&buf[..n]));
                    }
                }
            })
        });
        Ok(Recorder { child, path, stdin, stderr, err_thread, pump_thread, paused: false })
    }

    pub fn bytes(&self) -> u64 {
        std::fs::metadata(&self.path).map_or(0, |m| m.len())
    }
    pub fn stderr_text(&self) -> String {
        let s = self.stderr.lock().unwrap().clone();
        short_line(if s.trim().is_empty() { "recorder stopped" } else { s.trim() })
    }
    /// The process exited by itself.
    pub fn exited(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(Some(_)))
    }
    fn set_suspended(&self, suspend: bool) -> bool {
        unsafe {
            let Ok(h) = OpenProcess(PROCESS_SUSPEND_RESUME, false, self.child.id()) else { return false };
            let ok = if suspend { NtSuspendProcess(h) } else { NtResumeProcess(h) } >= 0;
            let _ = CloseHandle(h);
            ok
        }
    }
    pub fn pause(&mut self) -> bool {
        if self.paused {
            return true;
        }
        self.paused = self.set_suspended(true);
        self.paused
    }
    pub fn resume(&mut self) -> bool {
        if !self.paused {
            return true;
        }
        let ok = self.set_suspended(false);
        if ok {
            self.paused = false;
        }
        ok
    }
    /// Finish the WAV cleanly. Always resumes a paused process first so `q` is seen.
    pub fn stop(&mut self) {
        if self.paused {
            self.resume();
        }
        if let Some(mut stdin) = self.stdin.take() {
            let _ = stdin.write_all(b"q\n");
            let _ = stdin.flush();
        }
        let deadline = Instant::now() + Duration::from_millis(1800);
        loop {
            match self.child.try_wait() {
                Ok(Some(_)) => break,
                _ if Instant::now() >= deadline => {
                    let _ = self.child.kill();
                    break;
                }
                _ => std::thread::sleep(Duration::from_millis(20)),
            }
        }
        let _ = self.child.wait();
        if let Some(t) = self.pump_thread.take() {
            let _ = t.join();
        }
        if let Some(t) = self.err_thread.take() {
            let _ = t.join();
        }
    }
    /// Stop and throw the temporary WAV away.
    pub fn cancel(&mut self) {
        self.stop();
        let _ = std::fs::remove_file(&self.path);
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        if self.child.try_wait().ok().flatten().is_none() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn duplicate_prefix_is_ignored() {
        assert_eq!(normalize_device_name("Microphone (2- Samson Q2U)"), normalize_device_name("Microphone (Samson Q2U)"));
        assert_eq!(normalize_device_name("Headset  ( EarPods )"), "headset ( earpods )");
    }
    #[test]
    fn falls_back_in_preference_order() {
        let devs = vec!["Microphone (USB)".to_string(), "Headset (EarPods)".to_string(), "AirPods Hands-Free".to_string()];
        let fb = vec!["airpods".to_string(), "earpods".to_string(), "headset".to_string()];
        assert_eq!(resolve_device("Microphone (Built-in)", &devs, &fb).0, "AirPods Hands-Free");
        assert_eq!(resolve_device("Microphone (USB)", &devs, &fb), ("Microphone (USB)".into(), String::new()));
        assert_eq!(fallback_device("Microphone (USB)", &devs, &fb).as_deref(), Some("AirPods Hands-Free"));
        assert_eq!(resolve_device("Gone", &[], &fb), ("Gone".into(), String::new()));
    }
    #[test]
    fn windows_default_is_followed() {
        let devs = vec!["Microphone (USB)".to_string(), "Headset (EarPods)".to_string(), "Microphone (2- Samson Q2U Microphone)".to_string()];
        let fb = vec!["airpods".to_string(), "earpods".to_string()];
        // Exact, including the "2- " duplicate prefix Windows sometimes adds.
        assert_eq!(resolve_windows_default(Some("Microphone (Samson Q2U Microphone)"), &devs, &fb), ("Microphone (2- Samson Q2U Microphone)".into(), String::new()));
        assert_eq!(resolve_windows_default(Some("Headset (EarPods)"), &devs, &fb), ("Headset (EarPods)".into(), String::new()));
        assert!(same_device("Headset (EarPods)", "Headset (2- EarPods)"));
        // A default that DirectShow does not list falls back by preference, then to the first device.
        let no_ep = vec!["Microphone (USB)".to_string(), "AirPods Hands-Free".to_string()];
        assert_eq!(resolve_windows_default(Some("Gone"), &no_ep, &fb).0, "AirPods Hands-Free");
        assert!(resolve_windows_default(Some("Gone"), &devs, &fb).1.contains("Gone"));
        assert!(resolve_windows_default(None, &devs, &fb).1.contains("did not report"));
    }
}
