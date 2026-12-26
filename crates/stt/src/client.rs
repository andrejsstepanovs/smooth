//! Talking to LiteLLM: the health probe and streaming multipart transcription.
use smooth_core::config::Stt;
use smooth_platform::web::{self, Part, Timeouts};
use std::time::{SystemTime, UNIX_EPOCH};

fn clean_header(v: &str) -> String {
    v.chars().filter(|c| *c != '\r' && *c != '\n').collect()
}
fn base(settings: &Stt) -> String {
    settings.proxy_url.trim().trim_end_matches('/').to_string()
}
fn missing(settings: &Stt) -> Option<&'static str> {
    if settings.proxy_url.trim().is_empty() {
        Some("proxy URL is not set")
    } else if settings.api_key.trim().is_empty() {
        Some("API key is not set")
    } else {
        None
    }
}
fn first_line(s: &str) -> String {
    let s = s.trim().lines().next().unwrap_or("").trim();
    if s.chars().count() > 160 { s.chars().take(159).collect::<String>() + "." } else { s.to_string() }
}
fn body_cut(body: &[u8]) -> String {
    first_line(&String::from_utf8_lossy(body))
}

/// `/health`, including whether the configured model is listed as unhealthy.
pub fn health(settings: &Stt) -> (bool, String) {
    if let Some(why) = missing(settings) {
        return (false, why.into());
    }
    let url = format!("{}/health", base(settings));
    let headers = format!("Authorization: Bearer {}\r\n", clean_header(settings.api_key.trim()));
    let time = Timeouts { resolve: 3000, connect: 4000, send: 6000, receive: 6000 };
    match web::send("GET", &url, &headers, &[], time, 1 << 20) {
        Err(e) => (false, short_err(&e)),
        Ok((code, body)) => {
            if code != 200 {
                let tail = body_cut(&body);
                return (false, if tail.is_empty() { format!("HTTP {code}") } else { format!("HTTP {code} - {tail}") });
            }
            let text = String::from_utf8_lossy(&body);
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) {
                if let Some(list) = v.get("unhealthy_endpoints").and_then(|x| x.as_array()) {
                    let model = settings.model.trim();
                    for item in list {
                        if let Some(m) = item.get("model").and_then(|x| x.as_str()) {
                            if model.is_empty() || m.contains(model) {
                                return (false, format!("model \"{model}\" is unhealthy"));
                            }
                        }
                    }
                }
            }
            (true, "ready".into())
        }
    }
}

fn short_err(e: &windows::core::Error) -> String {
    let s = e.message().to_string();
    if s.trim().is_empty() { format!("network error {:?}", e.code()) } else { format!("{} ({})", first_line(&s), e.code().0) }
}

/// POST a WAV and one model field to `/v1/audio/transcriptions`.
pub fn transcribe(settings: &Stt, model: &str, wav: &std::path::Path) -> Result<String, String> {
    if let Some(why) = missing(settings) {
        return Err(why.into());
    }
    let model = model.trim();
    if model.is_empty() {
        return Err("transcription model is not set".into());
    }
    let stamp = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos());
    let boundary = format!("SmoothStt{:x}", stamp);
    let file_head = format!("--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"audio.wav\"\r\nContent-Type: audio/wav\r\n\r\n");
    let tail = format!("\r\n--{boundary}\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\n{}\r\n--{boundary}--\r\n", clean_header(model));
    let mut head = Vec::with_capacity(file_head.len() + 2);
    head.extend_from_slice(file_head.as_bytes());
    let mut end = Vec::with_capacity(tail.len() + 2);
    end.extend_from_slice(tail.as_bytes());
    end.extend_from_slice(b"\r\n");
    // The first line is the multipart head; the second is the CRLF before the model field.
    let parts = [Part::Bytes(&head), Part::File(wav), Part::Bytes(&end)];
    let url = format!("{}/v1/audio/transcriptions", base(settings));
    let headers = format!(
        "Authorization: Bearer {}\r\nContent-Type: multipart/form-data; boundary={boundary}\r\n",
        clean_header(settings.api_key.trim())
    );
    let secs = settings.timeout_seconds.clamp(5, 900) as i32 * 1000;
    let time = Timeouts { resolve: 5000, connect: 8000, send: secs, receive: secs };
    let (code, body) = web::send("POST", &url, &headers, &parts, time, 8 << 20).map_err(|e| short_err(&e))?;
    if code != 200 {
        let tail = body_cut(&body);
        return Err(if tail.is_empty() { format!("transcription failed: HTTP {code}") } else { format!("transcription failed: HTTP {code}: {tail}") });
    }
    let text = String::from_utf8_lossy(&body);
    let v: serde_json::Value = serde_json::from_str(&text).map_err(|e| format!("parse response: {e}"))?;
    Ok(v.get("text").and_then(|x| x.as_str()).unwrap_or("").trim().to_string())
}
