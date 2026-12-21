//! A browser as the receiver (luchd's web receiver, the Mac's LuchWeb): `https://<this PC>:47801/` serves luchd's
//! page (page.html, the same file), which is a receiver over one websocket: the control lines as text messages, each
//! media frame whole as a binary message (the 24-byte header, then the frame), decoded with WebCodecs. The page needs
//! a secure context, so it is HTTPS with a certificate of this PC's own (tls.rs); plain HTTP on the same port is sent
//! there. A browser not seen before shows a code and this PC asks its person with the same code (auth.rs); allowed,
//! it gets a cookie and comes straight in afterwards.
//!
//! The session itself (win/web.rs) is a mirror like any other, its control and media through the `Browser` here: a
//! writer thread per browser sends the control lines first, then sound, then the picture, from bounded queues; a
//! browser that lags loses pictures up to the next keyframe, which is asked for, never the connection.

pub mod auth;
pub mod tls;
pub mod words;

use std::collections::VecDeque;
use std::io::{self, Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use luch_proto::wire::{F_IDR, KIND_VIDEO};
use serde_json::{json, Value};

use crate::control::Stream;
use crate::pipeline::Signals;
use crate::present::ws;

/// The whole receiver in one file, served at any path.
pub fn page() -> &'static str {
    static PAGE: std::sync::LazyLock<String> =
        std::sync::LazyLock::new(|| words::with_words(include_str!("page.html")));
    &PAGE
}

/// Pictures queued for a browser at most: one that cannot keep up skips to the next keyframe rather than fall behind.
pub const VIDEO_QUEUE: usize = 4;
/// Sound frames queued at most (5 ms each, small).
pub const AUDIO_QUEUE: usize = 8;
const HANDSHAKE: Duration = Duration::from_secs(10);
const PING_EVERY: Duration = Duration::from_secs(5);
const DEAD_AFTER: Duration = Duration::from_secs(30);
/// How long `start` waits for the page's `ready`.
const READY_WAIT: Duration = Duration::from_secs(10);

/// What the web receiver needs of the program around it.
pub trait Host: Send + Sync + 'static {
    /// Asks this PC's person whether the browser `name` at `address`, which shows `code`, may watch this screen; at
    /// most `auth::ASK`. None: nobody answered.
    fn ask(&self, name: &str, address: &str, code: &str) -> Option<bool>;
    /// A browser is in, waiting for a session (its `mode` says whether to start one at once).
    fn arrived(&self, b: Arc<Browser>);
    /// A browser went away (closed, or silent too long).
    fn gone(&self, b: &Browser);
}

pub struct Config {
    /// Where the certificate and the allowed browsers are kept (%APPDATA%\Luch).
    pub dir: PathBuf,
    /// `0.0.0.0` or `::`: every address of both families (addr::listen_any).
    pub bind: IpAddr,
    pub port: u16,
    /// This PC as a sender: its id and name in the welcome.
    pub id: String,
    pub name: String,
}

/// The page's address on `ip`: an IPv6 one in brackets, without a zone (addr::url_host).
pub fn url(ip: IpAddr, port: u16) -> String {
    let host = crate::addr::url_host(ip);
    if port == 443 {
        format!("https://{host}/")
    } else {
        format!("https://{host}:{port}/")
    }
}

/// The source address of the default route (a UDP connect only picks it, nothing is sent).
pub fn lan_ip() -> Option<Ipv4Addr> {
    let s = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    s.connect("8.8.8.8:53").ok()?;
    match s.local_addr().ok()?.ip() {
        IpAddr::V4(ip) if !ip.is_loopback() && !ip.is_unspecified() => Some(ip),
        _ => None,
    }
}

// ---------- the queues to a browser ----------

#[derive(Default)]
struct Queues {
    text: VecDeque<String>,
    audio: VecDeque<Vec<u8>>,
    video: VecDeque<Vec<u8>>,
    closed: bool,
}

#[derive(Default)]
struct Outbox {
    q: Mutex<Queues>,
    cv: Condvar,
}

impl Outbox {
    fn text(&self, v: &Value) {
        let mut q = self.q.lock().unwrap();
        if !q.closed {
            q.text.push_back(v.to_string());
            self.cv.notify_one();
        }
    }

    fn close(&self) {
        self.q.lock().unwrap().closed = true;
        self.cv.notify_one();
    }

    /// The next message to write, control first; None once closed and the control lines are out.
    fn next(&self) -> Option<Vec<u8>> {
        let mut q = self.q.lock().unwrap();
        loop {
            if let Some(t) = q.text.pop_front() {
                return Some(ws::server_frame(false, t.as_bytes()));
            }
            if q.closed {
                return None;
            }
            if let Some(a) = q.audio.pop_front() {
                return Some(ws::server_frame(true, &a));
            }
            if let Some(v) = q.video.pop_front() {
                return Some(ws::server_frame(true, &v));
            }
            q = self.cv.wait(q).unwrap();
        }
    }
}

/// A session's media to a browser, one message per frame (tx.rs `whole`).
pub struct Media {
    out: Arc<Outbox>,
    kind: u8,
    signals: Arc<Signals>,
    /// A picture was refused: the deltas after it cannot be decoded, so none goes until the next keyframe.
    skipping: AtomicBool,
}

impl crate::tx::Datagram for Media {
    fn send(&self, b: &[u8]) -> io::Result<usize> {
        let mut q = self.out.q.lock().unwrap();
        if q.closed {
            return Err(io::Error::from(io::ErrorKind::BrokenPipe));
        }
        if self.kind != KIND_VIDEO {
            if q.audio.len() >= AUDIO_QUEUE {
                return Ok(0);
            }
            q.audio.push_back(b.to_vec());
            self.out.cv.notify_one();
            return Ok(b.len());
        }
        let idr = b.get(1).is_some_and(|f| f & F_IDR != 0);
        if idr {
            // Older pictures are worth nothing once a keyframe is there.
            q.video.clear();
            self.skipping.store(false, Ordering::Relaxed);
        } else if self.skipping.load(Ordering::Relaxed) {
            return Ok(0);
        } else if q.video.len() >= VIDEO_QUEUE {
            self.skipping.store(true, Ordering::Relaxed);
            self.signals.want_idr.store(true, Ordering::Relaxed);
            return Ok(0);
        }
        q.video.push_back(b.to_vec());
        self.out.cv.notify_one();
        Ok(b.len())
    }

    fn whole(&self) -> bool {
        true
    }
}

// ---------- a browser ----------

/// A browser let in: what its hello said, and the way to it.
pub struct Browser {
    pub id: String,
    /// What the page calls itself ("Web") and its browser ("Chrome/131.0.0.0").
    pub name: String,
    pub model: String,
    pub address: IpAddr,
    /// "fast" (start at once, the default) or "none" (wait to be chosen).
    pub mode: String,
    /// Its screen in device pixels, if it said.
    pub display: Option<(u32, u32)>,
    out: Arc<Outbox>,
    conn: Stream,
    session: Mutex<Option<Arc<Signals>>>,
    ready: Mutex<Option<mpsc::Sender<Value>>>,
    gone: AtomicBool,
    /// Milliseconds since `born` of the last message from the page.
    heard: AtomicU64,
    born: Instant,
}

impl Browser {
    /// What it says as a TV would in its welcome, for the session's size (quality.rs) and codec: H.264 only, since
    /// WebCodecs' HEVC is not everywhere.
    pub fn welcome(&self) -> Value {
        let mut w = json!({"t": "welcome", "name": self.label(), "model": self.model,
                           "decoders": ["video/avc"], "bench": {"prefer": "video/avc"}});
        if let Some((dw, dh)) = self.display {
            w["hw"] = json!({"display": {"current": format!("{dw}x{dh}")}});
        }
        w
    }

    /// How the menu names it: its browser and address.
    pub fn label(&self) -> String {
        let model = if self.model.is_empty() {
            &self.name
        } else {
            &self.model
        };
        format!("{model} ({})", self.address)
    }

    /// Sends `start` and waits for the page's `ready`; from then on its `keyframe` and `stop` go to `signals`.
    pub fn start(&self, start: &Value, signals: Arc<Signals>) -> Result<(), String> {
        if self.is_gone() {
            return Err("the browser has gone".into());
        }
        let (tx, rx) = mpsc::channel();
        *self.ready.lock().unwrap() = Some(tx);
        *self.session.lock().unwrap() = Some(signals);
        self.out.text(start);
        let answer = rx.recv_timeout(READY_WAIT);
        *self.ready.lock().unwrap() = None;
        match answer {
            Ok(v) if v["t"] == "ready" => Ok(()),
            Ok(v) => {
                self.session.lock().unwrap().take();
                Err(format!(
                    "the browser: {}",
                    v["msg"]
                        .as_str()
                        .or(v["code"].as_str())
                        .unwrap_or("refused")
                ))
            }
            Err(_) => {
                self.session.lock().unwrap().take();
                Err("the browser did not answer".into())
            }
        }
    }

    /// A control line to the page (`sender_stats`, `stop`).
    pub fn send(&self, v: &Value) {
        self.out.text(v);
    }

    /// A session's stream of `kind` to this browser.
    pub fn media(&self, kind: u8, signals: Arc<Signals>) -> Media {
        Media {
            out: self.out.clone(),
            kind,
            signals,
            skipping: AtomicBool::new(false),
        }
    }

    /// The session ends from this side: the page is told, and waits for another.
    pub fn end(&self) {
        self.session.lock().unwrap().take();
        let mut q = self.out.q.lock().unwrap();
        q.audio.clear();
        q.video.clear();
        drop(q);
        self.out.text(&json!({"t": "stop"}));
    }

    pub fn is_gone(&self) -> bool {
        self.gone.load(Ordering::Relaxed)
    }

    /// Says bye and closes the connection.
    pub fn close(&self) {
        self.out.text(&json!({"t": "bye"}));
        self.out.close();
    }

    fn heard_now(&self) {
        self.heard
            .store(self.born.elapsed().as_millis() as u64, Ordering::Relaxed);
    }

    fn silent_for(&self) -> Duration {
        self.born
            .elapsed()
            .saturating_sub(Duration::from_millis(self.heard.load(Ordering::Relaxed)))
    }

    /// What the page said, once it is in.
    fn heard(&self, v: &Value) {
        self.heard_now();
        let signals = self.session.lock().unwrap().clone();
        match v["t"].as_str().unwrap_or("") {
            "ping" => self.out.text(&json!({"t": "pong", "n": v["n"]})),
            "ready" | "error" => {
                if let Some(tx) = self.ready.lock().unwrap().as_ref() {
                    let _ = tx.send(v.clone());
                } else if let (Some(s), "error") = (&signals, v["t"].as_str().unwrap_or("")) {
                    eprintln!("[luch-win] web {}: {v}", self.label());
                    s.stop.store(true, Ordering::Relaxed);
                }
            }
            "keyframe" => {
                if let Some(s) = signals {
                    s.want_idr.store(true, Ordering::Relaxed);
                }
            }
            "stop" | "bye" => {
                if let Some(s) = self.session.lock().unwrap().take() {
                    s.stop.store(true, Ordering::Relaxed);
                }
            }
            _ => {}
        }
    }

    /// Gone: whatever plays to it stops.
    fn lost(&self) {
        self.gone.store(true, Ordering::Relaxed);
        self.out.close();
        self.conn.shutdown();
        if let Some(s) = self.session.lock().unwrap().take() {
            s.stop.store(true, Ordering::Relaxed);
        }
    }
}

/// Both directions of a connection as `Read` and `Write`, for ws.rs: TLS from a browser (the reader waits without
/// holding the writers up, control.rs).
struct Duplex(Stream);

impl Read for Duplex {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            match self.0.read_some(buf, Duration::from_secs(1)) {
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) => {}
                r => return r,
            }
        }
    }
}

impl Write for Duplex {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.write_raw(buf).map(|_| buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

// ---------- the server ----------

struct State {
    cfg: Config,
    host: Arc<dyn Host>,
    identity: Mutex<tls::Identity>,
    limits: Mutex<auth::Limits>,
    browsers: Mutex<Vec<Arc<Browser>>>,
    stop: AtomicBool,
}

/// The web receiver while it runs; dropped (or `stop`), it lets every browser go.
pub struct Server {
    pub port: u16,
    state: Arc<State>,
}

impl Server {
    pub fn browsers(&self) -> Vec<Arc<Browser>> {
        self.state.browsers.lock().unwrap().clone()
    }

    pub fn stop(&self) {
        self.state.stop.store(true, Ordering::Relaxed);
        for b in self.state.browsers.lock().unwrap().drain(..) {
            b.close();
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Listens on `cfg.bind:cfg.port` (0: a free port) until the server is dropped.
pub fn serve(cfg: Config, host: Arc<dyn Host>) -> io::Result<Server> {
    let identity = tls::Identity::load(&cfg.dir, lan_ip().map(IpAddr::V4))?;
    let listener = if cfg.bind.is_unspecified() {
        crate::addr::listen_any(cfg.port)?
    } else {
        TcpListener::bind((cfg.bind, cfg.port))?
    };
    listener.set_nonblocking(true)?;
    let port = listener.local_addr()?.port();
    let state = Arc::new(State {
        cfg,
        host,
        identity: Mutex::new(identity),
        limits: Mutex::new(auth::Limits::default()),
        browsers: Mutex::new(Vec::new()),
        stop: AtomicBool::new(false),
    });
    let st = state.clone();
    std::thread::spawn(move || {
        while !st.stop.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((c, peer)) => {
                    let peer = crate::addr::canonical_sock(peer);
                    let st = st.clone();
                    std::thread::spawn(move || {
                        if let Err(e) = connection(c, peer, &st) {
                            if e.kind() != io::ErrorKind::UnexpectedEof {
                                eprintln!("[luch-win] web {peer}: {e}");
                            }
                        }
                    });
                }
                Err(_) => std::thread::sleep(Duration::from_millis(50)),
            }
        }
    });
    Ok(Server { port, state })
}

fn read_head(r: &mut impl Read) -> io::Result<String> {
    let mut head = Vec::with_capacity(512);
    let mut b = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        if head.len() >= 8192 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "HTTP header too large",
            ));
        }
        if r.read(&mut b)? == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        head.push(b[0]);
    }
    Ok(String::from_utf8_lossy(&head).into_owned())
}

fn header<'a>(head: &'a str, name: &str) -> Option<&'a str> {
    head.split("\r\n").skip(1).find_map(|l| {
        let (k, v) = l.split_once(':')?;
        k.trim().eq_ignore_ascii_case(name).then(|| v.trim())
    })
}

fn connection(c: TcpStream, peer: SocketAddr, st: &State) -> io::Result<()> {
    c.set_nonblocking(false)?;
    c.set_nodelay(true)?;
    c.set_read_timeout(Some(HANDSHAKE))?;
    let local = c.local_addr()?;
    let mut first = [0u8; 1];
    if c.peek(&mut first)? == 0 {
        return Ok(());
    }
    // Not a TLS handshake record: an http:// link, sent to the same address over HTTPS.
    if first[0] != 22 {
        let mut c = c;
        let head = read_head(&mut c)?;
        let path = head
            .split_whitespace()
            .nth(1)
            .filter(|p| p.starts_with('/'))
            .unwrap_or("/");
        let host = header(&head, "Host")
            .filter(|h| h.bytes().all(|b| b.is_ascii_graphic()))
            .map(String::from)
            .unwrap_or_else(|| local.to_string());
        return write!(
            c,
            "HTTP/1.1 302 Found\r\nLocation: https://{host}{path}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        );
    }
    let config = st
        .identity
        .lock()
        .unwrap()
        .for_ip(crate::addr::canonical(local.ip()))?;
    let conn = rustls::ServerConnection::new(config).map_err(io::Error::other)?;
    let mut tls = rustls::StreamOwned::new(conn, c);
    while tls.conn.is_handshaking() {
        tls.conn.complete_io(&mut tls.sock)?;
    }
    let head = read_head(&mut tls)?;
    let first = head.split("\r\n").next().unwrap_or_default().to_string();
    let path = first.split(' ').nth(1).unwrap_or_default().to_string();
    let dir = &st.cfg.dir;
    // A browser allowed before carries its cookie; any other is asked about here first.
    let allowed = auth::cookie(&head).is_some_and(|t| auth::known(dir, t));
    if first.starts_with("POST /auth ") {
        return set_cookie(&mut tls, &head, dir);
    }
    let upgrade = header(&head, "Upgrade").is_some_and(|u| u.eq_ignore_ascii_case("websocket"));
    if upgrade && path.split('?').next() == Some("/ws") {
        let key = header(&head, "Sec-WebSocket-Key").unwrap_or("").to_string();
        write!(
            tls,
            "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {}\r\n\r\n",
            ws::accept_key(&key)
        )?;
        tls.flush()?;
        let stream = Stream::tls(Box::new(tls))?;
        return receiver(stream, peer, allowed, st);
    }
    // Any GET (not only /) is the page: TV browsers add to paths or mangle them.
    let (code, body, kind) = if first.starts_with("GET ") {
        ("200 OK", page(), "text/html; charset=utf-8")
    } else {
        ("404 Not Found", "not found", "text/plain")
    };
    write!(
        tls,
        "HTTP/1.1 {code}\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
        body.len()
    )?;
    tls.write_all(body.as_bytes())?;
    tls.flush()?;
    tls.conn.send_close_notify();
    let _ = tls.conn.complete_io(&mut tls.sock);
    Ok(())
}

/// `POST /auth` with the token the page was given over its websocket: answered with it as an HttpOnly cookie, which
/// the page's scripts cannot read and the browser sends on every later visit.
fn set_cookie(s: &mut (impl Read + Write), head: &str, dir: &std::path::Path) -> io::Result<()> {
    let len = header(head, "Content-Length")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(0);
    let mut body = vec![0u8; len.min(256)];
    s.read_exact(&mut body)?;
    let token = String::from_utf8_lossy(&body).trim().to_string();
    let resp = if token.bytes().all(|b| b.is_ascii_hexdigit()) && auth::known(dir, &token) {
        format!("HTTP/1.1 204 No Content\r\nSet-Cookie: {}={token}; Max-Age=31536000; Path=/; Secure; HttpOnly; SameSite=Strict\r\nConnection: close\r\n\r\n", auth::COOKIE)
    } else {
        "HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string()
    };
    s.write_all(resp.as_bytes())?;
    s.flush()
}

/// Before a browser that is not allowed yet becomes a receiver: the code on its page and in a question here. Ok
/// with the browser let in (and given its token), Err with what its page says otherwise.
fn approve(io: &mut Duplex, st: &State, name: &str, address: &str) -> Result<(), String> {
    let now = auth::now();
    // Limits and bans count a global IPv6 browser by its /64 (PROTOCOL.md 2): it changes addresses within it.
    let key = address
        .parse()
        .map(crate::addr::peer_key)
        .unwrap_or_else(|_| address.to_string());
    let verdict = st.limits.lock().unwrap().check(&key, now);
    match verdict {
        auth::Verdict::Banned(s) => {
            return Err(format!(
                "refused on the computer; try again in {} min",
                s.div_ceil(60)
            ))
        }
        auth::Verdict::Busy => {
            return Err("another browser is waiting to be allowed; try again in a minute".into())
        }
        auth::Verdict::Ask => {}
    }
    let code = auth::code();
    let _ = ws::write_text(io, &json!({"t": "confirm", "code": code}).to_string());
    eprintln!("[luch-win] web receiver: asking about {name} ({address}), code {code}");
    let answer = st.host.ask(name, address, &code);
    {
        let mut l = st.limits.lock().unwrap();
        l.done();
        if answer == Some(false) {
            l.strike(&key, now);
        }
    }
    match answer {
        Some(true) => {
            let token = auth::allow(&st.cfg.dir, name, address).map_err(|e| e.to_string())?;
            let _ = ws::write_text(io, &json!({"t": "authorized", "token": token}).to_string());
            Ok(())
        }
        Some(false) => Err("refused on the computer".into()),
        None => Err("nobody answered on the computer".into()),
    }
}

fn display(hello: &Value) -> Option<(u32, u32)> {
    let w = hello["display"]["width"].as_u64()?;
    let h = hello["display"]["height"].as_u64()?;
    (w >= 64 && h >= 64 && w <= 16384 && h <= 16384).then_some((w as u32, h as u32))
}

/// A websocket from the page: its hello, the person's answer if it is new, then a receiver until it goes.
fn receiver(stream: Stream, peer: SocketAddr, allowed: bool, st: &State) -> io::Result<()> {
    let mut io = Duplex(stream.clone());
    let Some(text) = ws::read_text(&mut io)? else {
        return Ok(());
    };
    let hello: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
    if hello["t"] != "hello" {
        return Ok(());
    }
    let model: String = hello["model"]
        .as_str()
        .unwrap_or("")
        .chars()
        .filter(|c| !c.is_control())
        .take(60)
        .collect();
    let address = peer.ip().to_string();
    if !allowed {
        let who = if model.is_empty() {
            "a browser"
        } else {
            &model
        };
        if let Err(why) = approve(&mut io, st, who, &address) {
            eprintln!("[luch-win] web {peer}: not let in ({why})");
            let _ = ws::write_text(&mut io, &json!({"t": "denied", "reason": why}).to_string());
            let _ = ws::write_close(&mut io);
            stream.shutdown();
            return Ok(());
        }
    }
    let name: String = hello["name"]
        .as_str()
        .unwrap_or("Web")
        .chars()
        .filter(|c| !c.is_control())
        .take(40)
        .collect();
    let b = Arc::new(Browser {
        id: format!("web-{}", crate::cast::token()),
        name,
        model,
        address: peer.ip(),
        mode: hello["mode"].as_str().unwrap_or("fast").to_string(),
        display: display(&hello),
        out: Arc::new(Outbox::default()),
        conn: stream.clone(),
        session: Mutex::new(None),
        ready: Mutex::new(None),
        gone: AtomicBool::new(false),
        heard: AtomicU64::new(0),
        born: Instant::now(),
    });
    // The welcome completes the hello, as any receiver's would.
    b.out.text(
        &json!({"t": "welcome", "v": luch_proto::VERSION, "id": st.cfg.id, "name": st.cfg.name,
                       "app": concat!("luch-win/", env!("CARGO_PKG_VERSION")),
                       "bench": {"prefer": "video/avc"}, "hw": {"display": hello["display"]}}),
    );
    let writer = {
        let (b, mut io) = (b.clone(), Duplex(stream.clone()));
        std::thread::spawn(move || {
            while let Some(m) = b.out.next() {
                if io.write_all(&m).is_err() {
                    break;
                }
            }
            let _ = ws::write_close(&mut io);
            b.lost();
        })
    };
    let pinger = {
        let b = b.clone();
        std::thread::spawn(move || {
            let mut n = 0u64;
            while !b.is_gone() {
                std::thread::sleep(Duration::from_millis(250));
                if b.born.elapsed().as_millis() as u64 / PING_EVERY.as_millis() as u64 > n {
                    n += 1;
                    if b.silent_for() > DEAD_AFTER {
                        eprintln!("[luch-win] web {}: silent for 30 s", b.label());
                        b.lost();
                        break;
                    }
                    b.out.text(&json!({"t": "ping", "n": n}));
                }
            }
        })
    };
    eprintln!("[luch-win] web receiver: {} in", b.label());
    b.heard_now();
    st.browsers.lock().unwrap().push(b.clone());
    st.host.arrived(b.clone());
    while let Ok(Some(text)) = ws::read_text(&mut io) {
        if let Ok(v) = serde_json::from_str::<Value>(&text) {
            b.heard(&v);
            if v["t"] == "bye" {
                break;
            }
        } else {
            b.heard_now();
        }
    }
    b.lost();
    let _ = writer.join();
    let _ = pinger.join();
    st.browsers.lock().unwrap().retain(|x| !Arc::ptr_eq(x, &b));
    eprintln!("[luch-win] web receiver: {} gone", b.label());
    st.host.gone(&b);
    Ok(())
}

#[cfg(test)]
mod tests;
