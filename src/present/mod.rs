//! Present (PROTOCOL.md 4g, 4h), as luchd's present.rs and the Mac's LuchPresent: a PDF or photos shown on the TV
//! as slides, and a presenter view on this PC with the current and the next slide, the speaker notes, a timer and
//! the slide counter. Keys, clicks and a clicker turn the slides; the mouse over the slide moves the TV's laser
//! pointer, dragging draws on it, B blacks the TV out. The receiver draws the pointer and the ink itself, sharp at its
//! own resolution, so nothing of it goes through the video.
//!
//! The view is luchd's page (page.html, present.js, the same files), served over plain HTTP on 127.0.0.1 only, under
//! a random token, and only to a Host of this machine (a web page elsewhere cannot reach it through DNS rebinding);
//! it opens in the browser and talks to luch-win over a websocket (ws.rs): page turns, pointer and ink go to the TV
//! at once, the TV's own page turns and blanking come back.

pub mod ws;

use std::io::{self, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};

const PAGE: &str = include_str!("page.html");
const SCRIPT: &str = include_str!("present.js");
const MAX_POINTS: usize = 2000;

fn unit(v: &Value) -> Option<f64> {
    let x = v.as_f64()?;
    x.is_finite()
        .then(|| (x.clamp(0.0, 1.0) * 10_000.0).round() / 10_000.0)
}

fn is_color(s: &str) -> bool {
    (s.len() == 7 || s.len() == 9)
        && s.starts_with('#')
        && s[1..].bytes().all(|b| b.is_ascii_hexdigit())
}

/// A pointer, ink, blank or page message from the page made safe to pass on (PROTOCOL.md 4h): known fields only,
/// coordinates clamped and rounded, sizes limited. None for anything else. (luchd's, as it is.)
pub fn sanitize(v: &Value) -> Option<Value> {
    match v["t"].as_str()? {
        "pointer" if v["show"] == false => Some(json!({"t": "pointer", "show": false})),
        "pointer" => Some(json!({"t": "pointer", "x": unit(&v["x"])?, "y": unit(&v["y"])?})),
        "blank" => Some(json!({"t": "blank", "on": v["on"].as_bool()?})),
        "doc_page" => Some(json!({"t": "doc_page", "page": v["page"].as_u64()?})),
        "ink" => match v["do"].as_str()? {
            d @ ("undo" | "clear") => Some(json!({"t": "ink", "do": d})),
            "stroke" => {
                let raw = v["points"].as_array()?;
                if raw.len() % 2 != 0 || raw.len() > 2 * MAX_POINTS {
                    return None;
                }
                let points: Option<Vec<f64>> = raw.iter().map(unit).collect();
                let mut m =
                    json!({"t": "ink", "do": "stroke", "id": v["id"].as_u64()?, "points": points?});
                if let Some(c) = v["color"].as_str().filter(|c| is_color(c)) {
                    m["color"] = json!(c.to_ascii_lowercase());
                }
                if let Some(w) = v["width"].as_f64().filter(|w| *w > 0.0 && *w <= 0.1) {
                    m["width"] = json!((w * 100_000.0).round() / 100_000.0);
                }
                Some(m)
            }
            _ => None,
        },
        _ => None,
    }
}

/// The speaker notes of a PDF from the `.pdfpc` file beside it (pdfpc, Beamer), in its JSON or its older form; one
/// entry per page, "" where there is none. (luchd notes.rs.)
pub fn pdfpc(text: &str) -> Option<Vec<String>> {
    let mut notes: Vec<String> = Vec::new();
    let mut put = |page: usize, note: &str| {
        if page < 10_000 {
            if notes.len() <= page {
                notes.resize(page + 1, String::new());
            }
            notes[page] = note.trim().to_string();
        }
    };
    if let Ok(v) = serde_json::from_str::<Value>(text) {
        for p in v["pages"].as_array()? {
            if let (Some(i), Some(n)) = (p["idx"].as_u64(), p["note"].as_str()) {
                put(i as usize, n);
            }
        }
        return Some(notes);
    }
    let body = text.split_once("[notes]")?.1;
    let body = body.split("\n[").next().unwrap_or(body);
    for block in body.split("### ").skip(1) {
        let (head, note) = block.split_once('\n').unwrap_or((block, ""));
        if let Ok(n) = head.trim().parse::<usize>() {
            put(n.saturating_sub(1), note);
        }
    }
    Some(notes)
}

/// The notes of `pdf`: its `.pdfpc` when there is one.
pub fn notes_of(pdf: &std::path::Path) -> Vec<String> {
    std::fs::read_to_string(pdf.with_extension("pdfpc"))
        .ok()
        .and_then(|t| pdfpc(&t))
        .unwrap_or_default()
}

/// A slide's picture for the page: its bytes and type, at about `width` pixels wide.
pub type Slide = Box<dyn Fn(u64, u32) -> Option<(Vec<u8>, &'static str)> + Send + Sync>;
/// Where a message for the TV goes (the session's control channel).
pub type ToTv = Box<dyn Fn(&Value) + Send + Sync>;

/// What is shown and how it stands: the page's `hello` and `state`, and the way to the TV.
pub struct Show {
    pub name: String,
    pub receiver: String,
    pub pages: u64,
    pub notes: Vec<String>,
    /// The receiver draws pointer and ink (`"ink"` in its modes).
    pub ink: bool,
    /// Photos rather than a document: a turn is `photo_index`, not `doc_page`.
    pub photos: bool,
    state: Mutex<(u64, bool, bool)>,
    clients: Mutex<Vec<TcpStream>>,
    to_tv: ToTv,
    slide: Slide,
    /// Who stopped it from another device (PROTOCOL.md 4o: a `stop` of `stopped_elsewhere`), one plain line, empty
    /// when the TV named nobody; None while nobody did.
    stopped_by: Mutex<Option<String>>,
}

impl Show {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        name: String,
        receiver: String,
        pages: u64,
        notes: Vec<String>,
        ink: bool,
        photos: bool,
        to_tv: ToTv,
        slide: Slide,
    ) -> Show {
        Show {
            name,
            receiver,
            pages,
            notes,
            ink,
            photos,
            state: Mutex::new((0, false, false)),
            clients: Mutex::new(Vec::new()),
            to_tv,
            slide,
            stopped_by: Mutex::new(None),
        }
    }

    fn hello(&self) -> Value {
        let (page, blank, _) = *self.state.lock().unwrap();
        json!({"t": "hello", "name": self.name, "receiver": self.receiver, "page": page, "pages": self.pages,
               "blank": blank, "notes": self.notes, "ink": self.ink})
    }

    fn state_msg(&self) -> Value {
        let (page, blank, _) = *self.state.lock().unwrap();
        json!({"t": "state", "page": page, "pages": self.pages, "blank": blank})
    }

    fn broadcast(&self, v: &Value) {
        let text = v.to_string();
        self.clients
            .lock()
            .unwrap()
            .retain_mut(|c| ws::write_text(c, &text).is_ok());
    }

    /// What the TV said: its own page turns and blanking go to the page; its end ends the view. Whether the show
    /// goes on.
    pub fn heard(&self, v: &Value) -> bool {
        let page = match v["t"].as_str() {
            Some("doc_page") => v["page"].as_u64(),
            Some("photo_index") => v["index"].as_u64(),
            _ => None,
        };
        match (v["t"].as_str(), page) {
            (_, Some(p)) => {
                // Turning the page ends a black screen (PROTOCOL.md 4h).
                *self.state.lock().unwrap() = (p.min(self.pages.saturating_sub(1)), false, false);
                self.broadcast(&self.state_msg());
            }
            (Some("blank"), _) => {
                self.state.lock().unwrap().1 = v["on"] == true;
                self.broadcast(&self.state_msg());
            }
            (Some("stop") | Some("bye"), _) => {
                if v["reason"] == "stopped_elsewhere" {
                    *self.stopped_by.lock().unwrap() = Some(crate::show::who_stopped(v));
                }
                self.end();
                return false;
            }
            _ => {}
        }
        true
    }

    /// The show is over: the page says so.
    pub fn end(&self) {
        self.state.lock().unwrap().2 = true;
        self.broadcast(&json!({"t": "ended"}));
    }

    pub fn ended(&self) -> bool {
        self.state.lock().unwrap().2
    }

    /// How the presentation ended, as a cast's end is told: Err when another device stopped it (PROTOCOL.md 4o),
    /// `cast::STOPPED_ELSEWHERE` and who, which the tray tells as "<who> stopped the show"; else Ok.
    pub fn result(&self) -> Result<(), String> {
        match &*self.stopped_by.lock().unwrap() {
            Some(who) => Err(format!("{}: {who}", crate::cast::STOPPED_ELSEWHERE)),
            None => Ok(()),
        }
    }

    /// A message from the page, cleaned, to the TV: a page turn of photos goes as `photo_index`.
    fn page_said(&self, v: &Value) {
        let Some(m) = sanitize(v) else { return };
        if m["t"] == "doc_page" {
            let p = m["page"]
                .as_u64()
                .unwrap_or(0)
                .min(self.pages.saturating_sub(1));
            *self.state.lock().unwrap() = (p, false, false);
            if self.photos {
                (self.to_tv)(&json!({"t": "photo_index", "index": p}));
                return;
            }
            (self.to_tv)(&json!({"t": "doc_page", "page": p}));
            return;
        }
        if m["t"] == "blank" {
            self.state.lock().unwrap().1 = m["on"] == true;
        }
        if (m["t"] == "pointer" || m["t"] == "ink") && !self.ink {
            return;
        }
        (self.to_tv)(&m);
    }
}

/// The view's server: its address (with the token); it stops when this is dropped.
pub struct Server {
    pub url: String,
    stop: Arc<AtomicBool>,
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// Serves the view of `show` on a free port of 127.0.0.1.
pub fn serve(show: Arc<Show>) -> io::Result<Server> {
    let listener = TcpListener::bind(("127.0.0.1", 0))?;
    listener.set_nonblocking(true)?;
    let port = listener.local_addr()?.port();
    let token = crate::cast::token();
    let url = format!("http://127.0.0.1:{port}/{token}/");
    let stop = Arc::new(AtomicBool::new(false));
    let s = stop.clone();
    std::thread::spawn(move || {
        while !s.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((c, _)) => {
                    let (show, token) = (show.clone(), token.clone());
                    std::thread::spawn(move || {
                        let _ = connection(c, &show, &token, port);
                    });
                }
                Err(_) => std::thread::sleep(Duration::from_millis(50)),
            }
        }
    });
    Ok(Server { url, stop })
}

/// Only this machine's names: a page elsewhere that points a name of its own at 127.0.0.1 is refused.
pub fn local_host(host: &str, port: u16) -> bool {
    [format!("127.0.0.1:{port}"), format!("localhost:{port}")]
        .iter()
        .any(|h| h.eq_ignore_ascii_case(host.trim()))
}

fn header<'a>(head: &'a str, name: &str) -> Option<&'a str> {
    head.lines().find_map(|l| {
        let (k, v) = l.split_once(':')?;
        k.trim().eq_ignore_ascii_case(name).then(|| v.trim())
    })
}

fn reply(c: &mut TcpStream, code: &str, kind: &str, body: &[u8]) -> io::Result<()> {
    write!(
        c,
        "HTTP/1.1 {code}\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
        body.len()
    )?;
    c.write_all(body)
}

fn connection(mut c: TcpStream, show: &Show, token: &str, port: u16) -> io::Result<()> {
    c.set_nonblocking(false)?;
    c.set_read_timeout(Some(Duration::from_secs(10)))?;
    let mut head = Vec::with_capacity(1024);
    let mut b = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        if head.len() >= 16_384 || c.read(&mut b)? == 0 {
            return Ok(());
        }
        head.push(b[0]);
    }
    let head = String::from_utf8_lossy(&head).into_owned();
    if !header(&head, "Host").is_some_and(|h| local_host(h, port)) {
        return reply(&mut c, "403 Forbidden", "text/plain", b"not here\n");
    }
    let target = head.split_whitespace().nth(1).unwrap_or("/");
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let Some(rest) = path.strip_prefix(&format!("/{token}/")) else {
        return reply(&mut c, "404 Not Found", "text/plain", b"not here\n");
    };
    match rest {
        "" => reply(
            &mut c,
            "200 OK",
            "text/html; charset=utf-8",
            PAGE.as_bytes(),
        ),
        "present.js" => reply(
            &mut c,
            "200 OK",
            "text/javascript; charset=utf-8",
            crate::web::words::with_words(SCRIPT).as_bytes(),
        ),
        "ws" => {
            let key = header(&head, "Sec-WebSocket-Key").unwrap_or("").to_string();
            write!(
                c,
                "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {}\r\n\r\n",
                ws::accept_key(&key)
            )?;
            c.set_read_timeout(None)?;
            ws::write_text(&mut c, &show.hello().to_string())?;
            if show.ended() {
                ws::write_text(&mut c, &json!({"t": "ended"}).to_string())?;
            }
            show.clients.lock().unwrap().push(c.try_clone()?);
            while let Some(text) = ws::read_text(&mut c)? {
                if let Ok(v) = serde_json::from_str::<Value>(&text) {
                    show.page_said(&v);
                }
            }
            Ok(())
        }
        slide => {
            let n = slide
                .strip_prefix("slide/")
                .and_then(|s| s.strip_suffix(".png"))
                .and_then(|s| s.parse::<u64>().ok())
                .filter(|n| *n < show.pages);
            let width = query
                .split('&')
                .find_map(|kv| kv.strip_prefix("w="))
                .and_then(|w| w.parse::<u32>().ok())
                .unwrap_or(1280)
                .clamp(64, 3840);
            match n.and_then(|n| (show.slide)(n, width)) {
                Some((bytes, kind)) => reply(&mut c, "200 OK", kind, &bytes),
                None => reply(&mut c, "404 Not Found", "text/plain", b"no such slide\n"),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lang::Lang;

    #[test]
    fn messages_are_cleaned_before_the_receiver_sees_them() {
        assert_eq!(
            sanitize(&json!({"t": "pointer", "x": 0.123456, "y": 1.7, "evil": 1})),
            Some(json!({"t": "pointer", "x": 0.1235, "y": 1.0}))
        );
        assert_eq!(
            sanitize(
                &json!({"t": "ink", "do": "stroke", "id": 3, "color": "#E53935", "width": 0.004,
                             "points": [0.1, 0.2, -1, 2]})
            ),
            Some(
                json!({"t": "ink", "do": "stroke", "id": 3, "points": [0.1, 0.2, 0.0, 1.0],
                        "color": "#e53935", "width": 0.004})
            )
        );
        assert_eq!(
            sanitize(&json!({"t": "ink", "do": "stroke", "id": 1, "points": [0.1]})),
            None
        );
        assert_eq!(
            sanitize(&json!({"t": "ink", "do": "undo", "id": 9})),
            Some(json!({"t": "ink", "do": "undo"}))
        );
        assert_eq!(sanitize(&json!({"t": "stop"})), None);
    }

    #[test]
    fn pdfpc_files_in_both_forms() {
        let json = r#"{"pdfpcFormat":2,"pages":[{"idx":0,"label":"1","note":"Hi"},{"idx":2,"label":"2","note":" Demo "}]}"#;
        assert_eq!(pdfpc(json).unwrap(), vec!["Hi", "", "Demo"]);
        let old = "[file]\ntalk.pdf\n[notes]\n### 1\nfirst\nmore\n### 3\nthird\n[end]\n";
        assert_eq!(pdfpc(old).unwrap(), vec!["first\nmore", "", "third"]);
    }

    #[test]
    fn only_this_machine_may_ask() {
        assert!(local_host("127.0.0.1:5000", 5000));
        assert!(local_host("LOCALHOST:5000", 5000));
        assert!(!local_host("evil.example:5000", 5000));
        assert!(!local_host("127.0.0.1:5001", 5000));
    }

    fn show(photos: bool, sent: Arc<Mutex<Vec<Value>>>) -> Arc<Show> {
        Arc::new(Show::new(
            "talk.pdf".into(),
            "Den".into(),
            3,
            vec!["first".into()],
            true,
            photos,
            Box::new(move |v| sent.lock().unwrap().push(v.clone())),
            Box::new(|n, w| Some((format!("{n}@{w}").into_bytes(), "image/png"))),
        ))
    }

    fn get(url: &str, path: &str, host: &str) -> (String, Vec<u8>) {
        let addr = url.trim_start_matches("http://").split('/').next().unwrap();
        let mut s = TcpStream::connect(addr).unwrap();
        write!(s, "GET {path} HTTP/1.1\r\nHost: {host}\r\n\r\n").unwrap();
        let mut out = Vec::new();
        s.read_to_end(&mut out).unwrap();
        let at = out.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
        (
            String::from_utf8_lossy(&out[..at]).into_owned(),
            out[at + 4..].to_vec(),
        )
    }

    #[test]
    fn the_page_drives_the_receiver_and_follows_it() {
        let sent = Arc::new(Mutex::new(Vec::new()));
        let sh = show(false, sent.clone());
        let server = serve(sh.clone()).unwrap();
        let host = server
            .url
            .trim_start_matches("http://")
            .split('/')
            .next()
            .unwrap()
            .to_string();
        let base = server
            .url
            .trim_start_matches(&format!("http://{host}"))
            .to_string();
        let (h, body) = get(&server.url, &base, &host);
        assert!(
            h.starts_with("HTTP/1.1 200") && String::from_utf8_lossy(&body).contains("present.js")
        );
        let (h, body) = get(&server.url, &format!("{base}present.js"), &host);
        let script = String::from_utf8_lossy(&body);
        assert!(h.starts_with("HTTP/1.1 200"));
        assert!(
            script.contains(crate::web::words::words())
                && !script.contains(crate::web::words::MARK),
            "the script is served with its words"
        );
        let (h, body) = get(&server.url, &format!("{base}slide/2.png?w=800"), &host);
        assert!(h.starts_with("HTTP/1.1 200"));
        assert_eq!(body, b"2@800");
        assert!(get(&server.url, &format!("{base}slide/3.png"), &host)
            .0
            .contains("404"));
        assert!(get(&server.url, "/wrong/", &host).0.contains("404"));
        assert!(get(&server.url, &base, "evil.example").0.contains("403"));

        // The websocket: hello, the page's messages to the TV, the TV's turns back.
        let mut s = TcpStream::connect(&host).unwrap();
        write!(
            s,
            "GET {base}ws HTTP/1.1\r\nHost: {host}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n"
        )
        .unwrap();
        let mut head = Vec::new();
        let mut b = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") {
            s.read_exact(&mut b).unwrap();
            head.push(b[0]);
        }
        let head = String::from_utf8(head).unwrap();
        assert!(
            head.contains("101") && head.contains("s3pPLMBiTxaQ9kYGzzhZRbK+xOo="),
            "{head}"
        );
        let hello: Value = serde_json::from_str(&ws::read_server_text(&mut s).unwrap()).unwrap();
        assert_eq!(
            (hello["t"].as_str(), hello["pages"].as_u64()),
            (Some("hello"), Some(3))
        );
        ws::write_client_text(&mut s, &json!({"t": "doc_page", "page": 1}).to_string()).unwrap();
        ws::write_client_text(
            &mut s,
            &json!({"t": "pointer", "x": 0.5, "y": 2}).to_string(),
        )
        .unwrap();
        ws::write_client_text(&mut s, &json!({"t": "stop"}).to_string()).unwrap();
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(
            *sent.lock().unwrap(),
            vec![
                json!({"t": "doc_page", "page": 1}),
                json!({"t": "pointer", "x": 0.5, "y": 1.0})
            ]
        );
        assert!(sh.heard(&json!({"t": "blank", "on": true})));
        let state: Value = serde_json::from_str(&ws::read_server_text(&mut s).unwrap()).unwrap();
        assert_eq!(
            state,
            json!({"t": "state", "page": 1, "pages": 3, "blank": true})
        );
        assert!(!sh.heard(&json!({"t": "stop", "by": "receiver", "reason": "back"})));
        let end: Value = serde_json::from_str(&ws::read_server_text(&mut s).unwrap()).unwrap();
        assert_eq!(end, json!({"t": "ended"}));
    }

    /// Another device stopped the presentation (PROTOCOL.md 4o): its end names who, cleaned as the mirror's and the
    /// cast's are, and the person is told "<who> stopped the show"; the TV's own Back ends it quietly.
    #[test]
    fn a_presentation_stopped_elsewhere_says_who() {
        let sh = show(false, Arc::new(Mutex::new(Vec::new())));
        assert_eq!(sh.result(), Ok(()));
        assert!(!sh.heard(
            &json!({"t": "stop", "by": "receiver", "reason": "stopped_elsewhere",
            "who": "  Anna's\nPhone  "})
        ));
        let e = sh.result().unwrap_err();
        let who = crate::cast::stopped_elsewhere(&e).unwrap();
        assert_eq!(
            crate::show::stopped_text(who, Lang::En),
            "Anna's Phone stopped the show"
        );
        let nameless = show(false, Arc::new(Mutex::new(Vec::new())));
        nameless.heard(&json!({"t": "stop", "by": "receiver", "reason": "stopped_elsewhere"}));
        let e = nameless.result().unwrap_err();
        assert_eq!(
            crate::show::stopped_text(crate::cast::stopped_elsewhere(&e).unwrap(), Lang::En),
            "Another device stopped the show"
        );
        let back = show(false, Arc::new(Mutex::new(Vec::new())));
        back.heard(&json!({"t": "stop", "by": "receiver", "reason": "back"}));
        assert_eq!(back.result(), Ok(()));
    }

    #[test]
    fn photos_turn_with_photo_index() {
        let sent = Arc::new(Mutex::new(Vec::new()));
        let sh = show(true, sent.clone());
        sh.page_said(&json!({"t": "doc_page", "page": 9}));
        assert_eq!(
            *sent.lock().unwrap(),
            vec![json!({"t": "photo_index", "index": 2})]
        );
        assert!(sh.heard(&json!({"t": "photo_index", "index": 1})));
        assert_eq!(sh.state.lock().unwrap().0, 1);
    }
}
