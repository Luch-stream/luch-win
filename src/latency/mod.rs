//! The latency lab's sender side (PROTOCOL.md 4j, luch-linux docs/latency-lab.md), as luchd's and the Mac app's: a
//! page for this PC's screen that counts its refreshes in Gray code beside a QR code of how the stream is set up,
//! served on the loopback interface only. A browser page, as on Linux and the Mac: every browser paints on vsync and
//! says when (`requestAnimationFrame`) and goes full screen on a click; the page only draws, the layout and the QR
//! code come from here (`pattern`, the analyser's own code), so the two can never disagree.

pub mod pattern;

use std::io::{self, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use pattern::{Meta, Qr, Role};
use serde_json::{json, Value};

const PAGE: &str = include_str!("page.html");

/// The session's numbers in luchd's shape (`sender`: rtt_ms, host_ms, mbps, encoder, res; `est_ms`) and how its
/// screen is shown ("mirror", "window"); read for every QR code the page asks for.
pub type Now = Arc<dyn Fn() -> (Value, String) + Send + Sync>;

/// A running lab: its page's address; the server stops when this is dropped.
pub struct Lab {
    pub url: String,
    stop: Arc<AtomicBool>,
}

impl Drop for Lab {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

impl Lab {
    /// Serves the page on a free port of 127.0.0.1.
    pub fn open(now: Now) -> io::Result<Lab> {
        let listener = TcpListener::bind(("127.0.0.1", 0))?;
        listener.set_nonblocking(true)?;
        let url = format!("http://127.0.0.1:{}/", listener.local_addr()?.port());
        let stop = Arc::new(AtomicBool::new(false));
        let s = stop.clone();
        std::thread::spawn(move || {
            while !s.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((c, _)) => {
                        let now = now.clone();
                        std::thread::spawn(move || {
                            let _ = answer(c, &now);
                        });
                    }
                    Err(_) => std::thread::sleep(Duration::from_millis(50)),
                }
            }
        });
        Ok(Lab { url, stop })
    }
}

fn answer(mut c: TcpStream, now: &Now) -> io::Result<()> {
    c.set_nonblocking(false)?;
    c.set_read_timeout(Some(Duration::from_secs(5)))?;
    let mut head = Vec::with_capacity(512);
    let mut b = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        if head.len() >= 8192 || c.read(&mut b)? == 0 {
            return Ok(());
        }
        head.push(b[0]);
    }
    let head = String::from_utf8_lossy(&head);
    let target = head.split_whitespace().nth(1).unwrap_or("/");
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let (status, kind, body) = match path {
        "/" => ("200 OK", "text/html; charset=utf-8", PAGE.to_string()),
        "/meta" => {
            let q: Vec<(&str, &str)> = query
                .split('&')
                .filter_map(|kv| kv.split_once('='))
                .collect();
            let get = |k: &str| q.iter().find(|(n, _)| *n == k).map(|(_, v)| *v);
            let (stats, mode) = now();
            let hz = get("hz").and_then(|v| v.parse().ok());
            let missed = get("miss").and_then(|v| v.parse().ok());
            (
                "200 OK",
                "application/json",
                page_data(&sender_meta(&stats, &mode, hz, missed)).to_string(),
            )
        }
        _ => ("404 Not Found", "text/plain", "not here\n".to_string()),
    };
    write!(
        c,
        "HTTP/1.1 {status}\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

/// What the sender's QR code says. Short keys keep the code small, and so its modules big for the camera; the
/// analyser's report spells them out.
pub fn sender_meta(stats: &Value, mode: &str, hz: Option<f64>, missed: Option<u64>) -> Meta {
    let s = &stats["sender"];
    let num = |v: &Value| v.as_f64().map(|x| format!("{x:.1}")).unwrap_or_default();
    let codec = match s["encoder"].as_str() {
        Some(e) if e.starts_with("hevc") => "hevc",
        Some(e) if e.starts_with("h264") => "h264",
        _ => "",
    };
    Meta::new(Role::Sender)
        .with("v", concat!("luch-win/", env!("CARGO_PKG_VERSION")))
        .with("m", mode)
        .with("c", codec)
        .with("b", num(&s["mbps"]))
        .with("r", s["res"].as_str().unwrap_or(""))
        .with("p", num(&s["rtt_ms"]))
        .with("h", num(&s["host_ms"]))
        .with("e", num(&stats["est_ms"]))
        .with("hz", hz.map(|h| format!("{h:.2}")).unwrap_or_default())
        .with("x", missed.map(|m| m.to_string()).unwrap_or_default())
}

/// Everything the page draws from: the layout, the QR code's modules and its text.
pub fn page_data(meta: &Meta) -> Value {
    let text = meta.to_text();
    json!({"layout": pattern::layout_json(), "qr": Qr::encode(&text).rows(), "text": text})
}

/// The message that turns the receiver's own pattern on or off (PROTOCOL.md 4j).
pub fn message(on: bool) -> Value {
    json!({"t": "latency", "on": on})
}

/// Whether a receiver's welcome lists the lab.
pub fn offered(welcome: &Value) -> bool {
    welcome["modes"]
        .as_array()
        .is_some_and(|m| m.iter().any(|x| x == "latency"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_qr_code_says_how_the_stream_is_set_up() {
        let stats = json!({"sender": {"rtt_ms": 3.7, "host_ms": 5.62, "mbps": 21.4, "encoder": "hevc_mf",
                                      "res": "1920x1080"}, "est_ms": 13.5});
        let m = sender_meta(&stats, "mirror", Some(59.94), Some(2));
        assert_eq!(
            m.to_text(),
            format!(
                "LUCH1;S;v=luch-win/{};m=mirror;c=hevc;b=21.4;r=1920x1080;p=3.7;h=5.6;e=13.5;hz=59.94;x=2",
                env!("CARGO_PKG_VERSION")
            )
        );
        // Not mirroring yet: what is known, nothing made up.
        let idle = sender_meta(&Value::Null, "", None, None);
        assert_eq!(
            idle.to_text(),
            format!("LUCH1;S;v=luch-win/{}", env!("CARGO_PKG_VERSION"))
        );
        let page = page_data(&m);
        assert_eq!(
            page["qr"].as_array().unwrap().len(),
            Qr::encode(&m.to_text()).size
        );
        assert_eq!(page["layout"]["bits"], 12);
        assert!(offered(&json!({"modes": ["mirror", "latency"]})));
        assert!(!offered(&json!({"modes": ["mirror"]})));
        assert_eq!(message(true), json!({"t": "latency", "on": true}));
    }

    #[test]
    fn serves_the_page_and_its_data_on_loopback_only() {
        let lab = Lab::open(Arc::new(|| (Value::Null, "mirror".to_string()))).unwrap();
        assert!(lab.url.starts_with("http://127.0.0.1:"));
        let get = |path: &str| {
            let addr = lab.url.trim_start_matches("http://").trim_end_matches('/');
            let mut s = TcpStream::connect(addr).unwrap();
            write!(s, "GET {path} HTTP/1.1\r\nHost: x\r\n\r\n").unwrap();
            let mut out = String::new();
            s.read_to_string(&mut out).unwrap();
            out
        };
        let page = get("/");
        assert!(page.starts_with("HTTP/1.1 200") && page.contains("requestAnimationFrame"));
        let meta = get("/meta?hz=60.00&miss=0");
        let body: Value = serde_json::from_str(meta.split("\r\n\r\n").nth(1).unwrap()).unwrap();
        assert!(
            body["text"]
                .as_str()
                .unwrap()
                .ends_with(";m=mirror;hz=60.00;x=0"),
            "{body}"
        );
        assert!(get("/etc/passwd").starts_with("HTTP/1.1 404"));
    }
}
