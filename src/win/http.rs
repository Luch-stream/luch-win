//! Fetching a link for the relay (relay.rs) with WinHTTP: the system's proxy settings and certificate store, as the
//! browser on this PC has them, redirects followed. Each `get` is a connection and a request of its own; the body is
//! read as the TV takes it.

use std::ffi::c_void;
use std::io::{self, Read};

use windows::core::{w, HSTRING, PCWSTR};
use windows::Win32::Networking::WinHttp::*;

use crate::relay::{split_url, Fetch, Response};

const QUERY_STATUS_CODE: u32 = 19;
const QUERY_FLAG_NUMBER: u32 = 0x2000_0000;
const QUERY_RAW_HEADERS_CRLF: u32 = 22;
const OPTION_URL: u32 = 34;

/// A WinHTTP handle, closed when dropped.
struct Handle(*mut c_void);

// SAFETY: WinHTTP's handles may be used from any thread (one call at a time here).
unsafe impl Send for Handle {}
unsafe impl Sync for Handle {}

impl Drop for Handle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: a handle WinHTTP gave and nobody closed.
            let _ = unsafe { WinHttpCloseHandle(self.0) };
        }
    }
}

fn handle(h: *mut c_void, what: &str) -> io::Result<Handle> {
    if h.is_null() {
        Err(io::Error::other(format!(
            "{what}: {}",
            io::Error::last_os_error()
        )))
    } else {
        Ok(Handle(h))
    }
}

pub struct WinHttp {
    session: Handle,
}

impl WinHttp {
    pub fn new() -> Result<WinHttp, String> {
        // SAFETY: plain strings; the session is closed when dropped.
        let h = unsafe {
            WinHttpOpen(
                w!("Luch"),
                WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
                PCWSTR::null(),
                PCWSTR::null(),
                0,
            )
        };
        let session = handle(h, "WinHttpOpen").map_err(|e| e.to_string())?;
        // Resolve, connect, send: 15 s each; a stream may pause longer between reads (live, paused on the TV).
        // SAFETY: a valid session.
        let _ = unsafe { WinHttpSetTimeouts(session.0, 15_000, 15_000, 15_000, 120_000) };
        Ok(WinHttp { session })
    }
}

/// The body as the TV reads it; the request and its connection go with it.
struct Body {
    request: Handle,
    _connect: Handle,
}

impl Read for Body {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let mut n = 0u32;
        // SAFETY: `buf` is writable for its length; WinHTTP says how much it wrote.
        unsafe {
            WinHttpReadData(
                self.request.0,
                buf.as_mut_ptr() as *mut c_void,
                buf.len().min(u32::MAX as usize) as u32,
                &mut n,
            )
        }
        .map_err(io::Error::other)?;
        Ok(n as usize)
    }
}

/// A wide string the length WinHTTP said, without its end.
fn query_wide(request: &Handle, level: Option<u32>, option: Option<u32>) -> Option<String> {
    let mut len = 0u32;
    // SAFETY: first the size (the call fails with ERROR_INSUFFICIENT_BUFFER and says it), then the text into a
    // buffer of that many bytes.
    unsafe {
        match (level, option) {
            (Some(l), _) => {
                let _ = WinHttpQueryHeaders(
                    request.0,
                    l,
                    PCWSTR::null(),
                    None,
                    &mut len,
                    std::ptr::null_mut(),
                );
            }
            (_, Some(o)) => {
                let _ = WinHttpQueryOption(request.0, o, None, &mut len);
            }
            _ => return None,
        }
        if len == 0 {
            return None;
        }
        let mut buf = vec![0u16; (len as usize).div_ceil(2) + 1];
        let p = Some(buf.as_mut_ptr() as *mut c_void);
        let ok = match (level, option) {
            (Some(l), _) => WinHttpQueryHeaders(
                request.0,
                l,
                PCWSTR::null(),
                p,
                &mut len,
                std::ptr::null_mut(),
            ),
            (_, Some(o)) => WinHttpQueryOption(request.0, o, p, &mut len),
            _ => return None,
        };
        ok.ok()?;
        let text = &buf[..(len as usize / 2).min(buf.len())];
        Some(
            String::from_utf16_lossy(text)
                .trim_end_matches('\0')
                .to_string(),
        )
    }
}

impl Fetch for WinHttp {
    fn get(&self, url: &str, headers: &[(String, String)]) -> io::Result<Response> {
        let (https, host, port, path) = split_url(url)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "not a link"))?;
        // SAFETY: WinHTTP calls on the session and the handles made here, each closed when dropped; the strings live
        // through each call.
        unsafe {
            let connect = handle(
                WinHttpConnect(self.session.0, &HSTRING::from(host), port, 0),
                "WinHttpConnect",
            )?;
            let flags = if https {
                WINHTTP_FLAG_SECURE
            } else {
                WINHTTP_OPEN_REQUEST_FLAGS(0)
            };
            let request = handle(
                WinHttpOpenRequest(
                    connect.0,
                    w!("GET"),
                    &HSTRING::from(path),
                    PCWSTR::null(),
                    PCWSTR::null(),
                    std::ptr::null(),
                    flags | WINHTTP_FLAG_ESCAPE_DISABLE,
                ),
                "WinHttpOpenRequest",
            )?;
            // Bytes as they are: a length the TV is told must be the length it gets.
            let mut all = String::from("Accept-Encoding: identity\r\n");
            for (k, v) in headers {
                if !k.contains(['\r', '\n', ':']) && !v.contains(['\r', '\n']) {
                    all.push_str(&format!("{k}: {v}\r\n"));
                }
            }
            let wide: Vec<u16> = all.encode_utf16().collect();
            WinHttpAddRequestHeaders(
                request.0,
                &wide,
                WINHTTP_ADDREQ_FLAG_ADD | WINHTTP_ADDREQ_FLAG_REPLACE,
            )
            .map_err(io::Error::other)?;
            WinHttpSendRequest(request.0, None, None, 0, 0, 0).map_err(io::Error::other)?;
            WinHttpReceiveResponse(request.0, std::ptr::null_mut()).map_err(io::Error::other)?;
            let mut status = 0u32;
            let mut len = 4u32;
            WinHttpQueryHeaders(
                request.0,
                QUERY_STATUS_CODE | QUERY_FLAG_NUMBER,
                PCWSTR::null(),
                Some(&mut status as *mut u32 as *mut c_void),
                &mut len,
                std::ptr::null_mut(),
            )
            .map_err(io::Error::other)?;
            let raw = query_wide(&request, Some(QUERY_RAW_HEADERS_CRLF), None).unwrap_or_default();
            let headers = raw
                .split("\r\n")
                .skip(1)
                .filter_map(|l| l.split_once(':'))
                .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string()))
                .collect();
            let url =
                query_wide(&request, None, Some(OPTION_URL)).unwrap_or_else(|| url.to_string());
            Ok(Response {
                status: status as u16,
                url,
                headers,
                body: Box::new(Body {
                    request,
                    _connect: connect,
                }),
            })
        }
    }
}

/// POSTs `body` to `url` (a crash report's envelope, crash.rs) with the system's proxy and certificates; the status.
/// Each step waits `timeout` at most.
pub fn post(
    url: &str,
    auth: &str,
    body: &[u8],
    timeout: std::time::Duration,
) -> Result<u16, String> {
    let (https, host, port, path) = split_url(url).ok_or("not a link")?;
    let ms = timeout.as_millis().min(i32::MAX as u128) as i32;
    let len = u32::try_from(body.len()).map_err(|_| "too big")?;
    // SAFETY: WinHTTP calls on handles made here, each closed when dropped; the strings and the body live through
    // each call.
    unsafe {
        let session = handle(
            WinHttpOpen(
                w!("Luch"),
                WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
                PCWSTR::null(),
                PCWSTR::null(),
                0,
            ),
            "WinHttpOpen",
        )
        .map_err(|e| e.to_string())?;
        let _ = WinHttpSetTimeouts(session.0, ms, ms, ms, ms);
        let connect = handle(
            WinHttpConnect(session.0, &HSTRING::from(host), port, 0),
            "WinHttpConnect",
        )
        .map_err(|e| e.to_string())?;
        let flags = if https {
            WINHTTP_FLAG_SECURE
        } else {
            WINHTTP_OPEN_REQUEST_FLAGS(0)
        };
        let request = handle(
            WinHttpOpenRequest(
                connect.0,
                w!("POST"),
                &HSTRING::from(path),
                PCWSTR::null(),
                PCWSTR::null(),
                std::ptr::null(),
                flags,
            ),
            "WinHttpOpenRequest",
        )
        .map_err(|e| e.to_string())?;
        let headers = format!(
            "X-Sentry-Auth: {}\r\nContent-Type: application/x-sentry-envelope\r\n",
            auth.replace(['\r', '\n'], "")
        );
        let wide: Vec<u16> = headers.encode_utf16().collect();
        WinHttpAddRequestHeaders(
            request.0,
            &wide,
            WINHTTP_ADDREQ_FLAG_ADD | WINHTTP_ADDREQ_FLAG_REPLACE,
        )
        .map_err(|e| e.to_string())?;
        WinHttpSendRequest(
            request.0,
            None,
            Some(body.as_ptr() as *const c_void),
            len,
            len,
            0,
        )
        .map_err(|e| e.to_string())?;
        WinHttpReceiveResponse(request.0, std::ptr::null_mut()).map_err(|e| e.to_string())?;
        let mut status = 0u32;
        let mut size = 4u32;
        WinHttpQueryHeaders(
            request.0,
            QUERY_STATUS_CODE | QUERY_FLAG_NUMBER,
            PCWSTR::null(),
            Some(&mut status as *mut u32 as *mut c_void),
            &mut size,
            std::ptr::null_mut(),
        )
        .map_err(|e| e.to_string())?;
        Ok(status as u16)
    }
}

/// A problem report's requests (report.rs: the event, luch-files' OPTIONS and PUT) with the system's proxy and
/// certificates; a file's body is written as it is read. No progress for report::STALL is a network error.
pub struct Client;

impl crate::report::Http for Client {
    fn request(
        &self,
        method: &str,
        url: &str,
        headers: &[(&str, String)],
        body: crate::report::Body<'_>,
    ) -> Result<crate::report::Answer, String> {
        use crate::report::Body as Out;
        let (https, host, port, path) = split_url(url).ok_or("not a link")?;
        let ms = crate::report::STALL.as_millis().min(i32::MAX as u128) as i32;
        let total = match &body {
            Out::None => 0,
            Out::Bytes(b) => u32::try_from(b.len()).map_err(|_| "too big")?,
            Out::Stream(_, n) => u32::try_from(*n).map_err(|_| "too big")?,
        };
        // SAFETY: WinHTTP calls on handles made here, each closed when dropped; the strings and the buffers live
        // through each call.
        unsafe {
            let session = handle(
                WinHttpOpen(
                    w!("Luch"),
                    WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
                    PCWSTR::null(),
                    PCWSTR::null(),
                    0,
                ),
                "WinHttpOpen",
            )
            .map_err(|e| e.to_string())?;
            let _ = WinHttpSetTimeouts(session.0, ms, ms, ms, ms);
            let connect = handle(
                WinHttpConnect(session.0, &HSTRING::from(host), port, 0),
                "WinHttpConnect",
            )
            .map_err(|e| e.to_string())?;
            let flags = if https {
                WINHTTP_FLAG_SECURE
            } else {
                WINHTTP_OPEN_REQUEST_FLAGS(0)
            };
            let request = handle(
                WinHttpOpenRequest(
                    connect.0,
                    &HSTRING::from(method),
                    &HSTRING::from(path),
                    PCWSTR::null(),
                    PCWSTR::null(),
                    std::ptr::null(),
                    flags | WINHTTP_FLAG_ESCAPE_DISABLE,
                ),
                "WinHttpOpenRequest",
            )
            .map_err(|e| e.to_string())?;
            // A redirect is the answer: followed, a POST or PUT would become a GET whose 200 counts as taken, and the
            // event's key would go to wherever it pointed.
            WinHttpSetOption(
                Some(request.0 as *const c_void),
                WINHTTP_OPTION_DISABLE_FEATURE,
                Some(&WINHTTP_DISABLE_REDIRECTS.to_ne_bytes()),
            )
            .map_err(|e| e.to_string())?;
            let mut all = String::new();
            for (k, v) in headers {
                all.push_str(&format!("{k}: {}\r\n", v.replace(['\r', '\n'], "")));
            }
            if !all.is_empty() {
                let wide: Vec<u16> = all.encode_utf16().collect();
                WinHttpAddRequestHeaders(
                    request.0,
                    &wide,
                    WINHTTP_ADDREQ_FLAG_ADD | WINHTTP_ADDREQ_FLAG_REPLACE,
                )
                .map_err(|e| e.to_string())?;
            }
            match body {
                Out::Bytes(b) => WinHttpSendRequest(
                    request.0,
                    None,
                    Some(b.as_ptr() as *const c_void),
                    total,
                    total,
                    0,
                )
                .map_err(|e| e.to_string())?,
                Out::None => {
                    WinHttpSendRequest(request.0, None, None, 0, 0, 0).map_err(|e| e.to_string())?
                }
                Out::Stream(r, n) => {
                    WinHttpSendRequest(request.0, None, None, 0, total, 0)
                        .map_err(|e| e.to_string())?;
                    let mut left = n;
                    let mut buf = vec![0u8; 1 << 16];
                    while left > 0 {
                        let want = (left as usize).min(buf.len());
                        let got = r.read(&mut buf[..want]).map_err(|e| e.to_string())?;
                        if got == 0 {
                            return Err("the file ended early".into());
                        }
                        let mut done = 0;
                        while done < got {
                            let mut wrote = 0u32;
                            WinHttpWriteData(
                                request.0,
                                Some(buf[done..got].as_ptr() as *const c_void),
                                (got - done) as u32,
                                &mut wrote,
                            )
                            .map_err(|e| e.to_string())?;
                            if wrote == 0 {
                                return Err("the connection took nothing".into());
                            }
                            done += wrote as usize;
                        }
                        left -= got as u64;
                    }
                }
            }
            WinHttpReceiveResponse(request.0, std::ptr::null_mut()).map_err(|e| e.to_string())?;
            let mut status = 0u32;
            let mut size = 4u32;
            WinHttpQueryHeaders(
                request.0,
                QUERY_STATUS_CODE | QUERY_FLAG_NUMBER,
                PCWSTR::null(),
                Some(&mut status as *mut u32 as *mut c_void),
                &mut size,
                std::ptr::null_mut(),
            )
            .map_err(|e| e.to_string())?;
            let retry_after = query_wide(&request, Some(WINHTTP_QUERY_RETRY_AFTER), None);
            let mut text = Vec::new();
            let mut reader = Body {
                request,
                _connect: connect,
            };
            let _ = (&mut reader).take(64 * 1024).read_to_end(&mut text);
            Ok(crate::report::Answer {
                status: status as u16,
                retry_after,
                body: String::from_utf8_lossy(&text).into_owned(),
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    /// On Windows only (run with --ignored on the PC): a page fetched through WinHTTP, its range and its redirect.
    #[test]
    #[ignore]
    fn winhttp_fetches_a_range_through_a_redirect() {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", l.local_addr().unwrap());
        std::thread::spawn(move || {
            for mut c in l.incoming().flatten() {
                let mut buf = [0u8; 4096];
                let n = c.read(&mut buf).unwrap_or(0);
                let head = String::from_utf8_lossy(&buf[..n]).to_string();
                if head.starts_with("GET /moved ") {
                    let _ = c.write_all(
                        b"HTTP/1.1 302 Found\r\nLocation: /v.ts\r\nContent-Length: 0\r\n\r\n",
                    );
                } else if head.contains("Range: bytes=2-5") && head.contains("Cookie: s=1") {
                    let _ = c.write_all(b"HTTP/1.1 206 Partial Content\r\nContent-Type: video/mp2t\r\nContent-Range: bytes 2-5/10\r\nContent-Length: 4\r\n\r\n2345");
                } else {
                    let _ = c.write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\n\r\n");
                }
            }
        });
        let f = WinHttp::new().unwrap();
        let mut r = f
            .get(
                &format!("{base}/moved"),
                &[
                    ("Range".into(), "bytes=2-5".into()),
                    ("Cookie".into(), "s=1".into()),
                ],
            )
            .unwrap();
        assert_eq!(r.status, 206);
        assert!(r.url.ends_with("/v.ts"), "{}", r.url);
        assert_eq!(r.header("content-range"), Some("bytes 2-5/10"));
        let mut body = Vec::new();
        r.body.read_to_end(&mut body).unwrap();
        assert_eq!(body, b"2345");
    }

    /// On Windows only, with the internet: HTTPS with the system's certificates.
    #[test]
    #[ignore]
    fn winhttp_fetches_https() {
        let f = WinHttp::new().unwrap();
        let mut r = f.get("https://example.com/", &[]).unwrap();
        assert_eq!(r.status, 200);
        let mut body = String::new();
        r.body.read_to_string(&mut body).unwrap();
        assert!(body.contains("<html"), "{body}");
    }
}
