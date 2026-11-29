//! The browser's way (`via: browser`, luch-linux browser-extension/README.md, "The host's messages"): links the
//! browser fetches itself, so its proxy or VPN extension, its cookies and its certificates apply. The relay (relay.rs)
//! serves the TV as for any link passed on through this PC, but its `Fetch` is this: each request becomes a `fetch`
//! message to the extension over the browser's pipe, and the extension's `head`, `body` and `end` its answer. Here the
//! host is the sender itself, so no gateway is needed as on macOS and Linux.
//!
//! The extension sends at most two windows of body ahead, and one more for each window passed on (`more`); a body
//! dropped before its end (the TV let go) tells it to stop (`cancel`).

use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine;
use serde_json::{json, Value};

use crate::relay::{Fetch, Response};

/// How much the extension may send ahead: it starts with two of these and gets one more for each passed on.
pub const WINDOW: usize = 4 * 1024 * 1024;
/// The answer's headers taken from the browser, as the relay passes them to the TV.
const PASSED: [&str; 6] = [
    "content-type",
    "content-length",
    "content-range",
    "accept-ranges",
    "last-modified",
    "etag",
];

enum Event {
    Head {
        status: u16,
        url: Option<String>,
        headers: Vec<(String, String)>,
    },
    Body(String),
    End,
    Fail,
}

struct Shared {
    say: Box<dyn Fn(Value) + Send + Sync>,
    fetches: Mutex<HashMap<u64, mpsc::Sender<Event>>>,
    next: AtomicU64,
    closed: AtomicBool,
    head_timeout: Duration,
}

/// Fetches through the browser whose host this process is.
#[derive(Clone)]
pub struct BrowserWay {
    s: Arc<Shared>,
}

impl BrowserWay {
    /// `say` sends one message to the extension (a native messaging frame).
    pub fn new(say: impl Fn(Value) + Send + Sync + 'static) -> BrowserWay {
        Self::with_timeout(say, Duration::from_secs(30))
    }

    fn with_timeout(
        say: impl Fn(Value) + Send + Sync + 'static,
        head_timeout: Duration,
    ) -> BrowserWay {
        BrowserWay {
            s: Arc::new(Shared {
                say: Box::new(say),
                fetches: Mutex::default(),
                next: AtomicU64::new(1),
                closed: AtomicBool::new(false),
                head_timeout,
            }),
        }
    }

    /// One message of the extension's about a fetch: `head`, `body`, `end` or `fail`.
    pub fn take(&self, m: &Value) {
        let Some(id) = m["id"].as_u64() else { return };
        let ev = match m["t"].as_str().unwrap_or("") {
            "head" => Event::Head {
                status: m["status"].as_u64().unwrap_or(502) as u16,
                url: m["url"].as_str().map(String::from),
                headers: m["headers"]
                    .as_object()
                    .into_iter()
                    .flatten()
                    .filter(|(k, _)| PASSED.contains(&k.to_ascii_lowercase().as_str()))
                    .filter_map(|(k, v)| Some((k.to_ascii_lowercase(), v.as_str()?.to_string())))
                    .collect(),
            },
            "body" => Event::Body(m["data"].as_str().unwrap_or("").to_string()),
            "end" => Event::End,
            "fail" => Event::Fail,
            _ => return,
        };
        if let Some(tx) = self.s.fetches.lock().unwrap().get(&id) {
            let _ = tx.send(ev);
        }
    }

    /// The extension went (the browser closed its pipe): every fetch fails, and so does every one after.
    pub fn close(&self) {
        self.s.closed.store(true, Ordering::SeqCst);
        for (_, tx) in self.s.fetches.lock().unwrap().drain() {
            let _ = tx.send(Event::Fail);
        }
    }

    #[cfg(test)]
    fn pending(&self) -> usize {
        self.s.fetches.lock().unwrap().len()
    }
}

impl Fetch for BrowserWay {
    fn get(&self, url: &str, headers: &[(String, String)]) -> io::Result<Response> {
        let gone = || io::Error::new(io::ErrorKind::BrokenPipe, "the browser went away");
        let (tx, rx) = mpsc::channel();
        let id = self.s.next.fetch_add(1, Ordering::SeqCst);
        {
            let mut all = self.s.fetches.lock().unwrap();
            if self.s.closed.load(Ordering::SeqCst) {
                return Err(gone());
            }
            all.insert(id, tx);
        }
        // The TV's Range and the page's Referer; the browser has its own cookies and agent.
        let mut ask = json!({"t": "fetch", "id": id, "url": url, "method": "GET"});
        for (k, v) in headers {
            if k.eq_ignore_ascii_case("range") {
                ask["range"] = json!(v);
            } else if k.eq_ignore_ascii_case("referer") && v.starts_with("http") {
                ask["referer"] = json!(v);
            }
        }
        (self.s.say)(ask);
        let mut body = Body {
            s: self.s.clone(),
            id,
            rx,
            held: Vec::new(),
            at: 0,
            passed: 0,
            done: false,
        };
        match body.rx.recv_timeout(self.s.head_timeout) {
            Ok(Event::Head {
                status,
                url: last,
                headers,
            }) => Ok(Response {
                status,
                url: last.unwrap_or_else(|| url.to_string()),
                headers,
                body: Box::new(body),
            }),
            Err(mpsc::RecvTimeoutError::Timeout) => Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "the browser did not answer",
            )),
            _ => {
                body.done = true;
                Err(gone())
            }
        }
    }
}

/// A body as the browser sends it, read as it comes.
struct Body {
    s: Arc<Shared>,
    id: u64,
    rx: mpsc::Receiver<Event>,
    held: Vec<u8>,
    at: usize,
    passed: usize,
    done: bool,
}

impl Read for Body {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        while self.at >= self.held.len() {
            if self.done {
                return Ok(0);
            }
            match self.rx.recv_timeout(Duration::from_secs(120)) {
                Ok(Event::Body(b64)) => {
                    self.held = base64::engine::general_purpose::STANDARD
                        .decode(b64)
                        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
                    self.at = 0;
                }
                Ok(Event::End) => {
                    self.done = true;
                    return Ok(0);
                }
                // A body cut short: the TV sees it end before its length.
                _ => {
                    self.done = true;
                    return Err(io::Error::new(
                        io::ErrorKind::ConnectionAborted,
                        "the browser could not fetch the rest",
                    ));
                }
            }
        }
        let n = buf.len().min(self.held.len() - self.at);
        buf[..n].copy_from_slice(&self.held[self.at..self.at + n]);
        self.at += n;
        // Bytes read are bytes passed on to the TV: the browser may send another window.
        let before = self.passed / WINDOW;
        self.passed += n;
        for _ in before..self.passed / WINDOW {
            (self.s.say)(json!({"t": "more", "id": self.id}));
        }
        Ok(n)
    }
}

impl Drop for Body {
    fn drop(&mut self) {
        self.s.fetches.lock().unwrap().remove(&self.id);
        if !self.done {
            (self.s.say)(json!({"t": "cancel", "id": self.id}));
        }
    }
}

/// Sends a message to the extension through `out` (the browser's pipe), as the host's other messages go.
pub fn sayer<W: Write + Send + 'static>(
    out: Arc<Mutex<W>>,
) -> impl Fn(Value) + Send + Sync + 'static {
    move |m| {
        let _ = crate::browser::write_frame(&mut *out.lock().unwrap(), &m);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::relay::Relay;
    use std::net::{Ipv4Addr, TcpStream};

    /// The extension's side, as background.js answers: each fetch from `files` (link → status, body), in 256 KB pieces
    /// within the credit. What the host sent is kept.
    struct FakeExtension {
        heard: Arc<Mutex<Vec<Value>>>,
    }

    impl FakeExtension {
        fn heard(&self, t: &str) -> Vec<Value> {
            self.heard
                .lock()
                .unwrap()
                .iter()
                .filter(|m| m["t"] == t)
                .cloned()
                .collect()
        }
    }

    fn way(
        files: HashMap<String, (u16, Vec<u8>)>,
        silent: bool,
        timeout: Duration,
    ) -> (BrowserWay, FakeExtension) {
        let heard = Arc::new(Mutex::new(Vec::new()));
        let (tx, rx) = mpsc::channel::<Value>();
        let h = heard.clone();
        let w = BrowserWay::with_timeout(
            move |m| {
                h.lock().unwrap().push(m.clone());
                let _ = tx.send(m);
            },
            timeout,
        );
        let back = w.clone();
        let credit: Arc<Mutex<HashMap<u64, i64>>> = Arc::default();
        let cancelled: Arc<Mutex<std::collections::HashSet<u64>>> = Arc::default();
        let files = Arc::new(files);
        std::thread::spawn(move || {
            for m in rx {
                let id = m["id"].as_u64().unwrap();
                match m["t"].as_str().unwrap() {
                    "more" => *credit.lock().unwrap().entry(id).or_default() += WINDOW as i64,
                    "cancel" => {
                        cancelled.lock().unwrap().insert(id);
                    }
                    "fetch" if !silent => {
                        let (w, files, credit, cancelled) = (
                            back.clone(),
                            files.clone(),
                            credit.clone(),
                            cancelled.clone(),
                        );
                        std::thread::spawn(move || {
                            let url = m["url"].as_str().unwrap();
                            let Some((status, body)) = files.get(url).cloned() else {
                                w.take(&json!({"t": "head", "id": id, "status": 404, "url": url, "headers": {}}));
                                w.take(&json!({"t": "end", "id": id}));
                                return;
                            };
                            let (status, body, mut headers) = match m["range"].as_str() {
                                // a refusal stays one, whatever range was asked
                                Some(r) if status == 200 => {
                                    let (a, b) = r[6..].split_once('-').unwrap();
                                    let a: usize = a.parse().unwrap();
                                    let b: usize = b.parse().unwrap_or(body.len() - 1);
                                    let cr = format!("bytes {a}-{b}/{}", body.len());
                                    (206, body[a..=b].to_vec(), json!({"content-range": cr}))
                                }
                                _ => (status, body, json!({})),
                            };
                            headers["content-length"] = json!(body.len().to_string());
                            let ctype = if body.starts_with(b"#EXTM3U") {
                                "application/vnd.apple.mpegurl"
                            } else {
                                "video/mp4"
                            };
                            headers["content-type"] = json!(ctype);
                            headers["set-cookie"] = json!("s=1");
                            w.take(&json!({"t": "head", "id": id, "status": status, "url": url, "headers": headers}));
                            credit.lock().unwrap().insert(id, 2 * WINDOW as i64);
                            for piece in body.chunks(256 * 1024) {
                                loop {
                                    if cancelled.lock().unwrap().contains(&id) {
                                        return;
                                    }
                                    if credit.lock().unwrap()[&id] >= piece.len() as i64 {
                                        break;
                                    }
                                    std::thread::sleep(Duration::from_millis(2));
                                }
                                *credit.lock().unwrap().get_mut(&id).unwrap() -= piece.len() as i64;
                                let data = base64::engine::general_purpose::STANDARD.encode(piece);
                                w.take(&json!({"t": "body", "id": id, "data": data}));
                            }
                            w.take(&json!({"t": "end", "id": id}));
                        });
                    }
                    _ => {}
                }
            }
        });
        (w, FakeExtension { heard })
    }

    fn film(n: usize) -> Vec<u8> {
        (0..n).map(|i| (i * 31 % 251) as u8).collect()
    }

    fn get(url: &str, range: Option<&str>) -> (u16, String, Vec<u8>) {
        let (_, host, port, path) = crate::relay::split_url(url).unwrap();
        let mut s = TcpStream::connect((host.as_str(), port)).unwrap();
        let range = range.map(|r| format!("Range: {r}\r\n")).unwrap_or_default();
        write!(s, "GET {path} HTTP/1.1\r\nHost: x\r\n{range}\r\n").unwrap();
        let mut all = Vec::new();
        s.read_to_end(&mut all).unwrap();
        let at = all.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
        let head = String::from_utf8_lossy(&all[..at]).to_ascii_lowercase();
        let code = head.split_whitespace().nth(1).unwrap().parse().unwrap();
        (code, head, all[at + 4..].to_vec())
    }

    #[test]
    fn a_body_comes_whole_with_its_range_and_the_credit_it_needs() {
        let body = film(11 * 1024 * 1024 + 5);
        let files = HashMap::from([(
            "https://office.test/v/film.mp4".to_string(),
            (200, body.clone()),
        )]);
        let (w, ext) = way(files, false, Duration::from_secs(5));
        let headers = [
            (
                "Referer".to_string(),
                "https://office.test/watch".to_string(),
            ),
            ("Cookie".to_string(), "s=1".to_string()),
        ];
        let mut r = w.get("https://office.test/v/film.mp4", &headers).unwrap();
        assert_eq!(r.status, 200);
        assert_eq!(r.header("content-type"), Some("video/mp4"));
        assert_eq!(r.header("set-cookie"), None, "only what goes on to the TV");
        let mut got = Vec::new();
        r.body.read_to_end(&mut got).unwrap();
        assert!(got == body, "the whole film, in order");
        let ask = &ext.heard("fetch")[0];
        assert_eq!(ask["referer"], "https://office.test/watch");
        assert!(ask.get("cookie").is_none(), "the browser has its own");
        assert_eq!(ext.heard("more").len(), 2);
        let range = [("Range".to_string(), "bytes=100-199".to_string())];
        let mut r = w.get("https://office.test/v/film.mp4", &range).unwrap();
        assert_eq!(r.status, 206);
        let mut part = Vec::new();
        r.body.read_to_end(&mut part).unwrap();
        assert_eq!(part, body[100..200]);
        assert_eq!(ext.heard("fetch")[1]["range"], "bytes=100-199");
    }

    #[test]
    fn a_body_let_go_early_stops_the_browser() {
        let files = HashMap::from([(
            "https://office.test/big.mp4".to_string(),
            (200, film(40 << 20)),
        )]);
        let (w, ext) = way(files, false, Duration::from_secs(5));
        let mut r = w.get("https://office.test/big.mp4", &[]).unwrap();
        let mut buf = vec![0u8; 1 << 20];
        r.body.read_exact(&mut buf).unwrap();
        drop(r);
        assert_eq!(ext.heard("cancel").len(), 1);
        assert_eq!(w.pending(), 0);
        assert!(
            ext.heard("more").is_empty(),
            "a window was not even passed on"
        );
    }

    #[test]
    fn the_browser_going_fails_what_waits_and_all_that_follows() {
        let (w, ext) = way(HashMap::new(), true, Duration::from_secs(5));
        let w2 = w.clone();
        let waiting = std::thread::spawn(move || {
            w2.get("https://office.test/a.mp4", &[])
                .err()
                .map(|e| e.kind())
        });
        while ext.heard("fetch").is_empty() {
            std::thread::sleep(Duration::from_millis(5));
        }
        w.close();
        assert_eq!(waiting.join().unwrap(), Some(io::ErrorKind::BrokenPipe));
        assert!(w.get("https://office.test/a.mp4", &[]).is_err());
        let (slow, _) = way(HashMap::new(), true, Duration::from_millis(200));
        assert_eq!(
            slow.get("https://office.test/a.mp4", &[])
                .err()
                .map(|e| e.kind()),
            Some(io::ErrorKind::TimedOut)
        );
    }

    /// The relay with the browser's way: the TV gets this PC's links, every piece of a playlist is asked of the browser
    /// resolved against where it ended up, and an origin's refusal reaches the TV as it is.
    #[test]
    fn a_relay_through_the_browser_asks_it_for_every_piece() {
        let master = b"#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1\nlow/index.m3u8?t=1\n".to_vec();
        let media = b"#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=\"/keys/k.bin\"\n#EXTINF:4,\nseg0.ts\n#EXTINF:4,\nhttps://cdn.office.test/s/seg1.ts\n".to_vec();
        let files = HashMap::from([
            (
                "https://office.test/v/master.m3u8".to_string(),
                (200, master),
            ),
            (
                "https://office.test/v/low/index.m3u8?t=1".to_string(),
                (200, media),
            ),
            (
                "https://office.test/keys/k.bin".to_string(),
                (200, b"key".to_vec()),
            ),
            (
                "https://office.test/v/low/seg0.ts".to_string(),
                (200, b"zero".to_vec()),
            ),
            (
                "https://cdn.office.test/s/seg1.ts".to_string(),
                (200, b"one".to_vec()),
            ),
            (
                "https://cdn.example/gone.mp4".to_string(),
                (410, b"Gone".to_vec()),
            ),
        ]);
        let (w, ext) = way(files, false, Duration::from_secs(5));
        let relay = Relay::start(Ipv4Addr::LOCALHOST, Ipv4Addr::LOCALHOST, Arc::new(w)).unwrap();
        let top = relay.share("https://office.test/v/master.m3u8", &[]);
        let (code, _, body) = get(&top, None);
        assert_eq!(code, 200);
        let text = String::from_utf8(body).unwrap();
        let variant = text
            .lines()
            .find(|l| !l.starts_with('#'))
            .unwrap()
            .to_string();
        let list = String::from_utf8(get(&variant, None).2).unwrap();
        let key = list
            .split("URI=\"")
            .nth(1)
            .unwrap()
            .split('"')
            .next()
            .unwrap()
            .to_string();
        let links: Vec<String> = list
            .lines()
            .filter(|l| !l.starts_with('#'))
            .map(String::from)
            .collect();
        assert_eq!(get(&key, None).2, b"key");
        assert_eq!(get(&links[0], None).2, b"zero");
        assert_eq!(get(&links[1], None).2, b"one");
        let asked: Vec<String> = ext
            .heard("fetch")
            .iter()
            .map(|m| m["url"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(
            asked,
            [
                "https://office.test/v/master.m3u8",
                "https://office.test/v/low/index.m3u8?t=1",
                "https://office.test/keys/k.bin",
                "https://office.test/v/low/seg0.ts",
                "https://cdn.office.test/s/seg1.ts",
            ]
        );
        let gone = relay.share("https://cdn.example/gone.mp4", &[]);
        assert_eq!(get(&gone, Some("bytes=0-")).0, 410);
    }
}
