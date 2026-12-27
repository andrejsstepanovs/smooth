//! Fetching documents, and new versions of the program.
use std::ffi::c_void;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use windows::core::*;
use windows::Win32::Foundation::E_INVALIDARG;
use windows::Win32::Networking::WinHttp::*;

struct Handle(*mut c_void);
impl Handle {
    fn new(p: *mut c_void) -> Result<Handle> {
        if p.is_null() {
            Err(Error::from_thread())
        } else {
            Ok(Handle(p))
        }
    }
}
impl Drop for Handle {
    fn drop(&mut self) {
        unsafe {
            let _ = WinHttpCloseHandle(self.0);
        }
    }
}

const LIMIT: usize = 8 << 20;

pub fn get(url: &str) -> Result<String> {
    fetch(url, LIMIT, |_| {}).map(|b| String::from_utf8_lossy(&b).into_owned())
}
/// The server has answered that there is no such thing.
pub fn missing(e: &Error) -> bool {
    e.code() == status(404)
}
fn status(code: u32) -> HRESULT {
    HRESULT(0x8019_0000u32 as i32 | code as i32)
}

/// Not more than about `limit` bytes. `so_far` hears how many there are.
pub fn fetch(url: &str, limit: usize, mut so_far: impl FnMut(usize)) -> Result<Vec<u8>> {
    unsafe {
        let wide: Vec<u16> = url.encode_utf16().collect();
        // A length of 0 tells WinHTTP to look for a terminating NUL, which wide does not have.
        if wide.is_empty() {
            return Err(E_INVALIDARG.into());
        }
        let mut u = URL_COMPONENTS { dwStructSize: size_of::<URL_COMPONENTS>() as u32, dwHostNameLength: u32::MAX, dwUrlPathLength: u32::MAX, ..Default::default() };
        WinHttpCrackUrl(&wide, 0, &mut u)?;
        // Nothing the shell fetches has a reason to travel unencrypted.
        if u.nScheme != WINHTTP_INTERNET_SCHEME_HTTPS {
            return Err(E_INVALIDARG.into());
        }
        let host = HSTRING::from_wide(std::slice::from_raw_parts(u.lpszHostName.0, u.dwHostNameLength as usize));
        // SAFETY: the host pointer lies inside wide, which outlives this block.
        let after = u.lpszHostName.0.offset_from(wide.as_ptr()) as usize + u.dwHostNameLength as usize;
        let path = HSTRING::from_wide(&request_path(&wide[after..]));
        let agent = HSTRING::from(concat!("Smooth/", env!("CARGO_PKG_VERSION")));
        let s = Handle::new(WinHttpOpen(&agent, WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, None, None, 0))?;
        WinHttpSetTimeouts(s.0, 5000, 5000, 5000, 10000)?;
        // No compression: with it, reading fails on some machines, and the documents are small.
        let c = Handle::new(WinHttpConnect(s.0, &host, u.nPort, 0))?;
        let r = Handle::new(WinHttpOpenRequest(c.0, w!("GET"), &path, None, None, std::ptr::null(), WINHTTP_FLAG_SECURE))?;
        WinHttpSendRequest(r.0, None, None, 0, 0, 0)?;
        WinHttpReceiveResponse(r.0, std::ptr::null_mut())?;
        let (mut code, mut n) = (0u32, 4u32);
        WinHttpQueryHeaders(r.0, WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER, None, Some(&mut code as *mut _ as _), &mut n, std::ptr::null_mut())?;
        if code != 200 {
            return Err(Error::new(status(code), format!("HTTP {code}")));
        }
        let mut out = vec![];
        let mut b = [0u8; 16384];
        loop {
            let mut n = 0;
            WinHttpReadData(r.0, b.as_mut_ptr() as _, b.len() as u32, &mut n)?;
            if n == 0 || out.len() > limit {
                break;
            }
            out.extend_from_slice(&b[..n as usize]);
            so_far(out.len());
        }
        Ok(out)
    }
}

/// Timeouts of one request, in milliseconds.
#[derive(Clone, Copy)]
pub struct Timeouts {
    pub resolve: i32,
    pub connect: i32,
    pub send: i32,
    pub receive: i32,
}
/// A part of a request body. Files are streamed, not loaded into memory.
pub enum Part<'a> {
    Bytes(&'a [u8]),
    File(&'a Path),
}

/// Send one HTTP or HTTPS request and return the status and a bounded response body.
/// Used for LiteLLM health checks and streaming multipart audio uploads.
pub fn send(method: &str, url: &str, headers: &str, parts: &[Part], time: Timeouts, limit: usize) -> Result<(u32, Vec<u8>)> {
    unsafe {
        let wide: Vec<u16> = url.encode_utf16().collect();
        let mut u = URL_COMPONENTS { dwStructSize: size_of::<URL_COMPONENTS>() as u32, dwHostNameLength: u32::MAX, dwUrlPathLength: u32::MAX, ..Default::default() };
        WinHttpCrackUrl(&wide, 0, &mut u)?;
        let secure = u.nScheme == WINHTTP_INTERNET_SCHEME_HTTPS;
        if !secure && u.nScheme != WINHTTP_INTERNET_SCHEME_HTTP {
            return Err(E_INVALIDARG.into());
        }
        let host = HSTRING::from_wide(std::slice::from_raw_parts(u.lpszHostName.0, u.dwHostNameLength as usize));
        let path = HSTRING::from_wide(std::slice::from_raw_parts(u.lpszUrlPath.0, wide.as_ptr_range().end.offset_from(u.lpszUrlPath.0) as usize));
        let agent = HSTRING::from(concat!("Smooth/", env!("CARGO_PKG_VERSION")));
        let s = Handle::new(WinHttpOpen(&agent, WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, None, None, 0))?;
        WinHttpSetTimeouts(s.0, time.resolve, time.connect, time.send, time.receive)?;
        let c = Handle::new(WinHttpConnect(s.0, &host, u.nPort, 0))?;
        let flags = if secure { WINHTTP_FLAG_SECURE } else { WINHTTP_OPEN_REQUEST_FLAGS(0) };
        let verb = HSTRING::from(method);
        let r = Handle::new(WinHttpOpenRequest(c.0, &verb, &path, None, None, std::ptr::null(), flags))?;
        let mut total: u64 = 0;
        for p in parts {
            total += match p {
                Part::Bytes(b) => b.len() as u64,
                Part::File(f) => std::fs::metadata(f).map_err(|e| Error::new(E_INVALIDARG, e.to_string()))?.len(),
            };
        }
        let total = u32::try_from(total).map_err(|_| Error::new(E_INVALIDARG, "request body is too large"))?;
        let hwide: Vec<u16> = headers.encode_utf16().collect();
        let hptr = (!hwide.is_empty()).then_some(hwide.as_slice());
        // With a total length the headers go first and the body follows in chunks.
        if parts.is_empty() {
            WinHttpSendRequest(r.0, hptr, None, 0, 0, 0)?;
        } else {
            WinHttpSendRequest(r.0, hptr, None, 0, total, 0)?;
            let mut buf = vec![0u8; 64 * 1024];
            for p in parts {
                match p {
                    Part::Bytes(b) => {
                        let written = write_all(r.0, b)?;
                        if written != b.len() {
                            return Err(Error::new(E_INVALIDARG, "upload stopped early"));
                        }
                    }
                    Part::File(f) => {
                        let mut file = File::open(f).map_err(|e| Error::new(E_INVALIDARG, e.to_string()))?;
                        file.seek(SeekFrom::Start(0)).map_err(|e| Error::new(E_INVALIDARG, e.to_string()))?;
                        loop {
                            let n = file.read(&mut buf).map_err(|e| Error::new(E_INVALIDARG, e.to_string()))?;
                            if n == 0 {
                                break;
                            }
                            let written = write_all(r.0, &buf[..n])?;
                            if written != n {
                                return Err(Error::new(E_INVALIDARG, "upload stopped early"));
                            }
                        }
                    }
                }
            }
        }
        WinHttpReceiveResponse(r.0, std::ptr::null_mut())?;
        let (mut code, mut n) = (0u32, 4u32);
        WinHttpQueryHeaders(r.0, WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER, None, Some(&mut code as *mut _ as _), &mut n, std::ptr::null_mut())?;
        let mut out = vec![];
        let mut b = [0u8; 16384];
        loop {
            let mut got = 0u32;
            WinHttpReadData(r.0, b.as_mut_ptr() as _, b.len() as u32, &mut got)?;
            if got == 0 {
                break;
            }
            out.extend_from_slice(&b[..got as usize]);
            if out.len() >= limit {
                out.truncate(limit);
                break;
            }
        }
        Ok((code, out))
    }
}

unsafe fn write_all(h: *mut c_void, mut data: &[u8]) -> Result<usize> {
    let mut total = 0;
    while !data.is_empty() {
        let mut n = 0u32;
        WinHttpWriteData(h, Some(data.as_ptr() as _), data.len() as u32, &mut n)?;
        if n == 0 {
            break;
        }
        total += n as usize;
        data = &data[n as usize..];
    }
    Ok(total)
}

/// What follows the host in a URL, as the path of a request: `:port` is dropped, a missing path
/// becomes `/` (also before a query), and the `#fragment` is never sent.
fn request_path(rest: &[u16]) -> Vec<u16> {
    let rest = rest.strip_prefix(&[b':' as u16]).map_or(rest, |r| {
        let n = r.iter().take_while(|c| (b'0' as u16..=b'9' as u16).contains(c)).count();
        &r[n..]
    });
    let rest = &rest[..rest.iter().position(|c| *c == b'#' as u16).unwrap_or(rest.len())];
    let mut out = vec![];
    if rest.first() != Some(&(b'/' as u16)) {
        out.push(b'/' as u16);
    }
    out.extend_from_slice(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    fn path(s: &str) -> String {
        String::from_utf16(&request_path(&s.encode_utf16().collect::<Vec<_>>())).unwrap()
    }
    #[test]
    fn a_missing_path_is_the_root() {
        assert_eq!(path(""), "/");
        assert_eq!(path("?ics=1"), "/?ics=1");
        assert_eq!(path(":8443"), "/");
        assert_eq!(path(":8443?x=1#f"), "/?x=1");
    }
    #[test]
    fn paths_stay_and_fragments_go() {
        assert_eq!(path("/a/b?x=1#frag"), "/a/b?x=1");
        assert_eq!(path(":443/cal.ics#top"), "/cal.ics");
    }
    #[test]
    fn only_https_is_fetched() {
        assert!(fetch("http://example.com/a", 10, |_| {}).is_err());
        assert!(fetch("", 10, |_| {}).is_err());
    }
}
