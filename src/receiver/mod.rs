//! This PC as a Luch receiver, the way the Android TV app is one (its ControlServer and MirrorSession): the plain
//! control port for older senders, each connection asked about with Allow; the TLS port, where a sender pairs once
//! with the code this PC shows and is let in by itself afterwards (PROTOCOL.md 3, 3a); `start` answered with the
//! UDP ports and, over TLS, the session's media key (4); one session at a time. What the person sees and hears (the
//! questions, the picture, the sound) is the platform's: `Host`. Everything here is plain sockets, so it is tested
//! against this crate's own sender (control.rs, tx.rs) off Windows too.

pub mod caps;
pub mod gate;
pub mod input;
pub mod media;
pub mod no_picture;
pub mod pcm;
pub mod playout;

use std::io;
use std::net::{IpAddr, SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use luch_proto::msg::{DisplayMessage, Message, Welcome};
use luch_proto::{VERSION, VERSION_TLS};
use serde_json::{json, Value};

use crate::control::{Reader, Stream};
use crate::pair::{self, Failed, Fingerprint, Lines};
use crate::tx::Seal;
use gate::{Gate, Verdict};
pub use media::{AudioOut, Counts, VideoOut};

pub const TLS_PORT: u16 = 47802;
/// What anyone may send before being let in (paired over TLS, or allowed on this PC).
const FREE: [&str; 5] = ["hello", "ping", "pong", "bye", "error"];
/// A hello must come this soon after the connection.
const HELLO_WAIT: Duration = Duration::from_secs(10);
/// Pinged after this long without a line; closed after IDLE.
const PING: Duration = Duration::from_secs(10);
const IDLE: Duration = Duration::from_secs(30);
/// How long a question stays up, and how long the person has to type the code on the sender.
const ASK: Duration = Duration::from_secs(60);
const CODE: Duration = Duration::from_secs(120);

/// Who this receiver is and where it listens.
#[derive(Debug, Clone)]
pub struct Config {
    /// A UUID made once and kept (PROTOCOL.md 1a).
    pub id: String,
    pub name: String,
    pub model: String,
    /// The plain control port (47800); 0 = any.
    pub port: u16,
    /// The TLS port (47802); 0 = any.
    pub tls_port: u16,
    /// The video port; the sound gets the next one. 0 = any free ports. Fixed ports are what a firewall rule can be
    /// written for.
    pub media_port: u16,
    /// Where the certificate and the paired senders are kept.
    pub dir: PathBuf,
}

/// The person's answer to a question on this PC.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Answer {
    Allow,
    Deny,
    /// Closed without an answer (or nobody answered).
    Dismissed,
}

/// A question on the screen: answered at some point; taken down when dropped.
pub trait Prompt: Send {
    fn answer(&self) -> Option<Answer>;
}

/// What happened, for the person (a notification).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    Allowed(String),
    Paired(String),
    Refused(String),
    Showing {
        from: String,
        audio_only: bool,
    },
    Ended(String),
    /// The sender takes this PC's keyboard, mouse and gamepads now (`on`), or no longer.
    Control {
        from: String,
        on: bool,
    },
}

/// What a `start` asks for (PROTOCOL.md 4).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Start {
    pub audio_only: bool,
    /// "video/avc" or "video/hevc"; empty for sound only.
    pub codec: String,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub audio: Option<AudioFormat>,
    /// The sender's name, for the window's title.
    pub from: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioFormat {
    /// Raw 16-bit PCM (`audio/pcm`, pcm.rs), else Opus.
    pub pcm: bool,
    pub rate: u32,
    pub channels: u16,
    /// A packet's length, µs: `frame_ms` (2.5 to 60; 5 when left out).
    pub frame_us: u32,
}

/// The platform's half: what the welcome says this PC can do, the questions, the picture and the sound.
pub trait Host: Send + Sync + 'static {
    /// What the welcome says this PC can do: `decoders`, `max`, `hw`, `limits`, `input` (PROTOCOL.md 5; `caps::of`).
    fn caps(&self) -> Welcome;
    /// "<who> wants to show its screen here (not encrypted)": Allow or Deny.
    fn ask_allow(&self, who: &str) -> Box<dyn Prompt>;
    /// The pairing code, with Deny.
    fn show_code(&self, who: &str, code: &str) -> Box<dyn Prompt>;
    /// The picture of a session, made on the session's video thread (which then uses it).
    fn video(&self, s: &Start) -> Result<Box<dyn VideoOut>, String>;
    /// The sound of a session, made on its audio thread.
    fn audio(&self, s: &Start) -> Result<Box<dyn AudioOut>, String>;
    /// What the sender says plays (PROTOCOL.md 4d).
    fn now_playing(&self, _v: &Value) {}
    fn event(&self, e: Event) {
        eprintln!("[luch-win] {e:?}");
    }
    /// Why no picture came (PROTOCOL.md 4, "When sound comes and no picture"), and who shows: in plain words over
    /// the picture until it comes; None takes the words down. Only the current session says it.
    fn no_picture(&self, _said: Option<(no_picture::Why, &str)>) {}
}

/// What this receiver's last session said, kept in its directory for a problem report (report.rs: about.txt): its
/// start, why no picture came if it did not, its end's line. None before any session.
pub fn last_session(dir: &std::path::Path) -> Option<String> {
    std::fs::read_to_string(dir.join(no_picture::LAST_SESSION))
        .ok()
        .filter(|t| !t.trim().is_empty())
}

/// A sender shows here now, by the last session's file: for another process than the receiver's.
pub fn session_on(dir: &std::path::Path) -> bool {
    last_session(dir).is_some_and(|t| !t.lines().any(|l| l.starts_with("end: ")))
}

/// A line of the last session's file: `fresh` begins it anew (a start).
fn note_session(dir: &std::path::Path, line: &str, fresh: bool) {
    use std::io::Write;
    let f = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .append(!fresh)
        .truncate(fresh)
        .open(dir.join(no_picture::LAST_SESSION));
    if let Ok(mut f) = f {
        let _ = writeln!(f, "{line}");
    }
}

/// A session's judge of a missing picture and the sender's latest stats, for its log line.
struct Judged {
    judge: no_picture::NoPicture,
    stats: Option<Value>,
}

/// `start` as this receiver takes it; `decoders` are the MIME types it decodes.
pub fn parse_start(v: &Value, decoders: &[String], from: &str) -> Result<Start, String> {
    let audio = v
        .get("audio")
        .filter(|a| a.is_object())
        .map(|a| AudioFormat {
            pcm: a["codec"] == crate::sound_format::PCM,
            rate: a["rate"].as_u64().unwrap_or(48_000) as u32,
            channels: a["channels"].as_u64().unwrap_or(2) as u16,
            frame_us: (a["frame_ms"].as_f64().unwrap_or(5.0) * 1000.0).round() as u32,
        });
    if let Some(a) = audio {
        let codec = v["audio"]["codec"]
            .as_str()
            .unwrap_or(crate::sound_format::OPUS);
        if ![crate::sound_format::OPUS, crate::sound_format::PCM].contains(&codec) {
            // The format alone: a sender that has another one tries again with it, or shows without sound.
            return Err(codec.to_string());
        }
        if a.rate != 48_000 || !(1..=2).contains(&a.channels) {
            return Err(format!(
                "sound at {} Hz, {} channels: only 48 kHz, mono or stereo",
                a.rate, a.channels
            ));
        }
    }
    match v["mode"].as_str().unwrap_or("mirror") {
        "audio" => {
            if audio.is_none() {
                return Err("mode audio needs an audio block".into());
            }
            Ok(Start {
                audio_only: true,
                codec: String::new(),
                width: 0,
                height: 0,
                fps: 0,
                audio,
                from: from.into(),
            })
        }
        "mirror" => {
            let video = &v["video"];
            let codec = video["codec"].as_str().unwrap_or("video/avc").to_string();
            if !decoders.contains(&codec) {
                return Err(format!("no decoder for {codec} here"));
            }
            let dim = |k: &str, d: u64| video[k].as_u64().unwrap_or(d).clamp(16, 8192) as u32;
            Ok(Start {
                audio_only: false,
                codec,
                width: dim("width", 1920),
                height: dim("height", 1080),
                fps: video["fps"].as_u64().unwrap_or(60).clamp(1, 240) as u32,
                audio,
                from: from.into(),
            })
        }
        m => Err(format!("mode {m} not supported")),
    }
}

/// The log's line of a later `start` of a session (PROTOCOL.md 4): the sender's encoder refused or broke, or its
/// size changed, and the picture goes on from the new start with a new decoder.
pub fn start_again_line(old: &Start, new: &Start) -> String {
    let what = |s: &Start| {
        if s.audio_only {
            "sound only".to_string()
        } else {
            format!("{} {}x{}", s.codec, s.width, s.height)
        }
    };
    format!(
        "start again in this session: {} -> {}; decoder reopened",
        what(old),
        what(new)
    )
}

/// A session running: its threads stop on `stop`.
struct Running {
    conn: u64,
    /// What its `start` asked for: a later one on the same connection is said in the log against it.
    start: Start,
    sender: String,
    ctl: Stream,
    stop: Arc<AtomicBool>,
    /// This PC's input to the sender, when the sender takes input (PROTOCOL.md 4i).
    input: Option<Arc<Mutex<input::Outgoing>>>,
    threads: Vec<JoinHandle<()>>,
    /// The media port the session does not use, held so that nothing else takes it meanwhile.
    _spare: Vec<UdpSocket>,
    /// Whether its picture came, and why not (no_picture.rs): the sender's stats go in here.
    judged: Arc<Mutex<Judged>>,
}

impl Running {
    /// Stops the session's threads; whether it was still going (not ended by the person already).
    fn end(self) -> bool {
        let going = !self.stop.swap(true, Ordering::Relaxed);
        for t in self.threads {
            let _ = t.join();
        }
        going
    }
}

struct Server {
    cfg: Config,
    host: Arc<dyn Host>,
    tls: Option<(Arc<rustls::ServerConfig>, Fingerprint)>,
    port: u16,
    tls_port: u16,
    stop: AtomicBool,
    session: Mutex<Option<Running>>,
    gate: Mutex<Gate>,
    conns: Mutex<Vec<(u64, Stream)>>,
    next: AtomicU64,
    listens: crate::addr::Listens,
}

/// The receiver while it runs; `stop` ends it (the session, every connection, the ports).
pub struct Receiver {
    srv: Arc<Server>,
    threads: Vec<JoinHandle<()>>,
}

impl Receiver {
    /// Listens on the configured ports (any free one if a port is taken, as the TV does) and serves senders on
    /// threads of its own. Without a certificate (it could not be made) only the plain port works.
    pub fn start(cfg: Config, host: Arc<dyn Host>) -> io::Result<Receiver> {
        let tls = match pair::Identity::load_receiver(&cfg.dir)
            .and_then(|id| Ok((id.server_config()?, id.fp)))
        {
            Ok(t) => Some(t),
            Err(e) => {
                eprintln!("[luch-win] no TLS port, older senders only: {e}");
                None
            }
        };
        // A last session from before this receiver started is not one of its own: a report would carry it as current.
        let _ = std::fs::remove_file(cfg.dir.join(no_picture::LAST_SESSION));
        let plain = listen(cfg.port)?;
        let secure = match &tls {
            Some(_) => listen(cfg.tls_port)?,
            None => Vec::new(),
        };
        // What its ports take, for what it announces (addr::announce: an address of a family it does not listen on
        // would be refused).
        let bound: Vec<std::net::SocketAddr> = plain
            .iter()
            .chain(&secure)
            .filter_map(|l| l.local_addr().ok())
            .collect();
        let listens = crate::addr::Listens::of(&bound);
        let srv = Arc::new(Server {
            listens,
            port: plain[0].local_addr()?.port(),
            tls_port: match secure.first() {
                Some(l) => l.local_addr()?.port(),
                None => 0,
            },
            cfg,
            host,
            tls,
            stop: AtomicBool::new(false),
            session: Mutex::new(None),
            gate: Mutex::new(Gate::default()),
            conns: Mutex::new(Vec::new()),
            next: AtomicU64::new(1),
        });
        let mut threads = Vec::new();
        let all = plain
            .into_iter()
            .map(|l| (l, false))
            .chain(secure.into_iter().map(|l| (l, true)));
        for (l, secure) in all {
            let srv = srv.clone();
            threads.push(std::thread::spawn(move || accept(srv, l, secure)));
        }
        Ok(Receiver { srv, threads })
    }

    pub fn port(&self) -> u16 {
        self.srv.port
    }

    /// The families its ports take: both on one dual-stack socket, IPv4 alone where this PC has no IPv6.
    pub fn listens(&self) -> crate::addr::Listens {
        self.srv.listens
    }

    /// A sender is showing something here now.
    /// A sender shows here now: a session whose picture the person has not closed (its slot stays until the
    /// sender's connection goes, its `stop` set).
    pub fn busy(&self) -> bool {
        self.busy_check()()
    }

    /// `busy` for a caller that must not wait on the handle (the tray's mark, drawn on its window's thread while
    /// the receiver may be starting or stopping): asks the server itself, a moment's lock.
    pub fn busy_check(&self) -> Arc<dyn Fn() -> bool + Send + Sync> {
        let srv = self.srv.clone();
        Arc::new(move || {
            srv.session
                .lock()
                .unwrap()
                .as_ref()
                .is_some_and(|r| !r.stop.load(Ordering::Relaxed))
        })
    }

    /// The sender with this id shows its screen here now.
    pub fn shows(&self, sender: &str) -> bool {
        self.srv.session.lock().unwrap().as_ref().is_some_and(|r| {
            r.sender == sender && !r.start.audio_only && !r.stop.load(Ordering::Relaxed)
        })
    }

    pub fn tls_port(&self) -> u16 {
        self.srv.tls_port
    }

    /// Ends the session (the sender is told), closes every connection and both ports.
    pub fn stop(self) {
        self.srv.stop.store(true, Ordering::Relaxed);
        if let Some(r) = self.srv.session.lock().unwrap().take() {
            let _ = r
                .ctl
                .write_line(&json!({"t": "stop", "by": "receiver", "reason": "screen_closed"}));
            let _ = r.end();
        }
        for (_, c) in self.srv.conns.lock().unwrap().iter() {
            let _ = c.write_line(&json!({"t": "bye"}));
            c.shutdown();
        }
        for t in self.threads {
            let _ = t.join();
        }
    }
}

/// On every address of both families (PROTOCOL.md 2: one dual-stack socket, IPV6_V6ONLY off, addr::listen_any; IPv4
/// alone where this PC has no IPv6), any free port when `port` is taken; in this crate's tests on loopback alone,
/// which no firewall asks about: 127.0.0.1 and ::1 on the same port, two sockets.
fn listen(port: u16) -> io::Result<Vec<TcpListener>> {
    let ls = if cfg!(test) {
        let v4 = TcpListener::bind(("127.0.0.1", port))
            .or_else(|_| TcpListener::bind(("127.0.0.1", 0)))?;
        let p = v4.local_addr()?.port();
        let mut ls = vec![v4];
        if let Ok(v6) = TcpListener::bind(("::1", p)) {
            ls.push(v6);
        }
        ls
    } else {
        vec![crate::addr::listen_any(port).or_else(|_| crate::addr::listen_any(0))?]
    };
    // Polled, so `stop` ends the loop without a connection to wake it.
    for l in &ls {
        l.set_nonblocking(true)?;
    }
    Ok(ls)
}

fn accept(srv: Arc<Server>, l: TcpListener, secure: bool) {
    while !srv.stop.load(Ordering::Relaxed) {
        match l.accept() {
            Ok((s, _)) => {
                let srv = srv.clone();
                std::thread::spawn(move || {
                    let _ = s.set_nonblocking(false);
                    if let Err(e) = serve(&srv, s, secure) {
                        eprintln!("[luch-win] connection: {e}");
                    }
                });
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(100));
            }
            Err(e) => {
                eprintln!("[luch-win] accept: {e}");
                std::thread::sleep(Duration::from_millis(500));
            }
        }
    }
}

fn bad(what: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, what.into())
}

/// One connection's state.
struct Conn {
    id: u64,
    stream: Stream,
    /// IPv4-mapped read as IPv4 (a dual-stack socket says an IPv4 sender so).
    peer: IpAddr,
    /// The address the sender came to, its scope kept (a link-local IPv6 one): the session's media sockets go there.
    local: SocketAddr,
    /// The sender's certificate (TLS only).
    fp: Option<Fingerprint>,
    sender_id: String,
    name: String,
    /// Let in: paired over TLS, or allowed on this PC for this connection. Set from the question's thread.
    allowed: Arc<AtomicBool>,
    /// The connection is going: the question's thread takes its question down.
    gone: Arc<AtomicBool>,
    /// The sender's hello said `"input"` in its `want`: it can be driven from here (PROTOCOL.md 4i).
    wants_input: bool,
}

fn serve(srv: &Arc<Server>, sock: TcpStream, secure: bool) -> io::Result<()> {
    sock.set_nodelay(true)?;
    let peer = crate::addr::canonical(sock.peer_addr()?.ip());
    let local = crate::addr::canonical_sock(sock.local_addr()?);
    let (stream, fp) = if secure {
        let (config, _) = srv.tls.as_ref().ok_or_else(|| bad("no TLS"))?;
        // A client that never finishes the handshake does not keep a thread.
        sock.set_read_timeout(Some(Duration::from_secs(5)))?;
        let conn = rustls::ServerConnection::new(config.clone()).map_err(io::Error::other)?;
        let mut tls = rustls::StreamOwned::new(conn, sock);
        while tls.conn.is_handshaking() {
            tls.conn.complete_io(&mut tls.sock)?;
        }
        let fp = tls
            .conn
            .peer_certificates()
            .and_then(|c| c.first())
            .map(|c| pair::fingerprint(c))
            .ok_or_else(|| bad("the sender showed no certificate"))?;
        (Stream::tls(Box::new(tls))?, Some(fp))
    } else {
        (Stream::Plain(Arc::new(sock)), None)
    };
    let id = srv.next.fetch_add(1, Ordering::Relaxed);
    srv.conns.lock().unwrap().push((id, stream.clone()));
    let mut c = Conn {
        id,
        stream,
        peer,
        local,
        fp,
        sender_id: String::new(),
        name: String::new(),
        allowed: Arc::new(AtomicBool::new(false)),
        gone: Arc::new(AtomicBool::new(false)),
        wants_input: false,
    };
    let mut rd = Reader::new(c.stream.clone());
    let r = lines(srv, &mut c, &mut rd);
    c.gone.store(true, Ordering::Relaxed);
    srv.conns.lock().unwrap().retain(|(i, _)| *i != id);
    // The sender went: its session goes with it.
    let mine = {
        let mut s = srv.session.lock().unwrap();
        if s.as_ref().is_some_and(|r| r.conn == id) {
            s.take()
        } else {
            None
        }
    };
    if let Some(r) = mine {
        if r.end() {
            srv.host.event(Event::Ended(c.name.clone()));
        }
    }
    c.stream.shutdown();
    match r {
        // A sender that just goes away is how a connection ends.
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::ConnectionReset
                    | io::ErrorKind::ConnectionAborted
                    | io::ErrorKind::BrokenPipe
            ) =>
        {
            Ok(())
        }
        r => r,
    }
}

/// The connection's lines until it ends.
fn lines(srv: &Arc<Server>, c: &mut Conn, rd: &mut Reader) -> io::Result<()> {
    let mut heard = Instant::now();
    let mut said_hello = false;
    let mut pings = 0u64;
    loop {
        if srv.stop.load(Ordering::Relaxed) {
            return Ok(());
        }
        let v = match rd.next(Some(if said_hello { PING } else { HELLO_WAIT })) {
            Ok(Some(v)) => v,
            Ok(None) => return Ok(()),
            Err(e) if e.kind() == io::ErrorKind::TimedOut => {
                if !said_hello || heard.elapsed() > IDLE {
                    return Ok(());
                }
                pings += 1;
                c.stream.write_line(&json!({"t": "ping", "n": pings}))?;
                continue;
            }
            Err(e) if e.kind() == io::ErrorKind::InvalidData && e.to_string().contains("json") => {
                c.stream
                    .write_line(&json!({"t": "error", "code": "bad_json"}))?;
                continue;
            }
            Err(e) => return Err(e),
        };
        heard = Instant::now();
        let t = v["t"].as_str().unwrap_or("").to_string();
        if !FREE.contains(&t.as_str()) && !c.allowed.load(Ordering::Relaxed) {
            c.stream
                .write_line(&json!({"t": "error", "code": "not_allowed", "for": t,
                "detail": "allow it on this PC first"}))?;
            continue;
        }
        match t.as_str() {
            "hello" => {
                if said_hello {
                    continue; // one hello per connection
                }
                if v["probe"] == true {
                    // Discovery asking who is here (PROTOCOL.md 1b): answered, nothing shown, nothing kept.
                    let mut w = welcome(srv, c.fp.is_some());
                    w["probe"] = json!(true);
                    c.stream.write_line(&w)?;
                    continue;
                }
                said_hello = true;
                c.wants_input = v["want"]
                    .as_array()
                    .is_some_and(|w| w.iter().any(|x| x == "input"));
                c.sender_id = v["id"].as_str().unwrap_or("").to_string();
                c.name = v["name"]
                    .as_str()
                    .filter(|n| !n.trim().is_empty())
                    .map(|n| n.chars().take(64).collect())
                    .unwrap_or_else(|| c.peer.to_string());
                if c.sender_id.is_empty() {
                    c.sender_id = c.peer.to_string();
                }
                match c.fp {
                    Some(fp) => {
                        // "pair": the sender has lost its pin of this PC (PROTOCOL.md 3a): asked about and shown a
                        // code as a new one, its pairing kept until the right code renews it.
                        let wants_pair = v["pair"] == true;
                        if (wants_pair || !pair::sender_paired(&srv.cfg.dir, &fp))
                            && !admit(srv, c, rd, &fp)?
                        {
                            return Ok(());
                        }
                        c.allowed.store(true, Ordering::Relaxed);
                        c.stream.write_line(&welcome(srv, true))?;
                    }
                    None => {
                        c.stream.write_line(&welcome(srv, false))?;
                        ask_allow(srv, c);
                    }
                }
            }
            "ping" => c.stream.write_line(&json!({"t": "pong", "n": v["n"]}))?,
            "pong" | "error" | "stats" => {}
            // The sender's figures: what its capture shows and how many frames it made, for the judge of a missing
            // picture of its own session.
            "sender_stats" => {
                let judged = srv
                    .session
                    .lock()
                    .unwrap()
                    .as_ref()
                    .filter(|r| r.conn == c.id)
                    .map(|r| r.judged.clone());
                if let Some(j) = judged {
                    let mut j = j.lock().unwrap();
                    j.judge
                        .sender_stats(v["fps"].as_f64(), v["capture"].as_str());
                    j.stats = Some(v.clone());
                }
            }
            "bye" => return Ok(()),
            "start" => start(srv, c, &v)?,
            "stop" => {
                let mine = {
                    let mut s = srv.session.lock().unwrap();
                    if s.as_ref().is_some_and(|r| r.conn == c.id) {
                        s.take()
                    } else {
                        None
                    }
                };
                if let Some(r) = mine {
                    if r.end() {
                        srv.host.event(Event::Ended(c.name.clone()));
                    }
                }
            }
            // Neither is this PC's to change from afar: its volume is its person's, and it does not go to sleep.
            "volume" => c
                .stream
                .write_line(&json!({"t": "error", "code": "no_volume", "for": "volume"}))?,
            "sleep" => c.stream.write_line(
                &json!({"t": "error", "code": "sleep_unavailable", "for": "sleep", "sleep": "no"}),
            )?,
            // The sender's answer about this PC's input (PROTOCOL.md 4i): for its own session only.
            "input" => {
                let input = srv
                    .session
                    .lock()
                    .unwrap()
                    .as_ref()
                    .filter(|r| r.conn == c.id)
                    .and_then(|r| r.input.clone());
                if let Some(input) = input {
                    let was = input.lock().unwrap().granted();
                    input.lock().unwrap().answer(&v);
                    let now = input.lock().unwrap().granted();
                    if was != now {
                        srv.host.event(Event::Control {
                            from: c.name.clone(),
                            on: now,
                        });
                    }
                }
            }
            "now_playing" => {
                if srv
                    .session
                    .lock()
                    .unwrap()
                    .as_ref()
                    .is_some_and(|r| r.conn == c.id)
                {
                    srv.host.now_playing(&v);
                }
            }
            _ => c
                .stream
                .write_line(&json!({"t": "error", "code": "unknown", "for": t}))?,
        }
    }
}

/// The welcome (PROTOCOL.md 3, 5): who this receiver is, what it can do; `v` 1 over TLS.
fn welcome(srv: &Server, secure: bool) -> Value {
    welcome_of(srv.host.caps(), &srv.cfg, srv.tls_port, secure)
}

/// The welcome of a receiver configured as `cfg` whose host says `caps`, its TLS port `tls_port`.
fn welcome_of(caps: Welcome, cfg: &Config, tls_port: u16, secure: bool) -> Value {
    Welcome {
        v: if secure { VERSION_TLS } else { VERSION },
        tls_port: Some(tls_port),
        id: cfg.id.clone(),
        name: cfg.name.clone(),
        model: Some(cfg.model.clone()),
        decoders: caps.decoders.clone().or(Some(Vec::new())),
        max: caps.max.clone().or(Some("1920x1080".into())),
        modes: caps
            .modes
            .clone()
            .or(Some(vec!["mirror".into(), "audio".into()])),
        // No way to put this PC to sleep for a sender; no bench: senders take it as not measured yet.
        sleep: caps.sleep.clone().or(Some("no".into())),
        ..caps
    }
    .to_value()
}

/// The `display` message for a screen that stands as `current` and runs at `output` ("WxH@Hz") and never turns.
fn display_message(current: String, output: Option<String>) -> Value {
    DisplayMessage {
        current,
        output,
        rotation: Some(0),
    }
    .to_value()
}

/// A plain connection is asked about on this PC (on a thread of its own, so pings go on); until Allow, everything
/// but FREE is refused. Deny or no answer ends the connection.
fn ask_allow(srv: &Arc<Server>, c: &Conn) {
    // A global IPv6 sender by its /64: it changes addresses within it (PROTOCOL.md 2).
    let key = crate::addr::peer_key(c.peer);
    let verdict = srv.gate.lock().unwrap().check(&[&key], Instant::now());
    let stream = c.stream.clone();
    let refuse = move |why: &str| {
        let _ = stream.write_line(&json!({"t": "error", "code": "not_allowed", "detail": why}));
        stream.shutdown();
    };
    match verdict {
        Verdict::Prompt => {}
        Verdict::Banned(d) => {
            return refuse(&format!(
                "refused on this PC; try again in {} min",
                d.as_secs().div_ceil(60)
            ))
        }
        Verdict::Busy(d) => {
            return refuse(&format!(
                "this PC is asking about someone else; try again in {} s",
                d.as_secs().max(1)
            ))
        }
    }
    let (srv, name, allowed, gone) = (
        srv.clone(),
        c.name.clone(),
        c.allowed.clone(),
        c.gone.clone(),
    );
    std::thread::spawn(move || {
        let prompt = srv.host.ask_allow(&name);
        let until = Instant::now() + ASK;
        let answer = loop {
            if gone.load(Ordering::Relaxed) || srv.stop.load(Ordering::Relaxed) {
                break None;
            }
            if let Some(a) = prompt.answer() {
                break Some(a);
            }
            if Instant::now() > until {
                break Some(Answer::Dismissed);
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        drop(prompt);
        srv.gate.lock().unwrap().ended();
        match answer {
            Some(Answer::Allow) => {
                allowed.store(true, Ordering::Relaxed);
                srv.host.event(Event::Allowed(name));
            }
            Some(Answer::Deny) => {
                srv.gate.lock().unwrap().strike(&[&key], Instant::now());
                srv.host.event(Event::Refused(name));
                refuse("refused on this PC");
            }
            Some(Answer::Dismissed) => refuse("not allowed on this PC"),
            None => {}
        }
    });
}

/// The pairing's lines: the sender's, with pings answered; the person's Deny on the code ends it.
struct PairLines<'a> {
    rd: &'a mut Reader,
    stream: &'a Stream,
    prompt: &'a dyn Prompt,
    /// The first commitment comes once the person has typed the code; the rest follow at once.
    until: Instant,
    first: bool,
}

impl Lines for PairLines<'_> {
    fn send(&mut self, v: &Value) -> io::Result<()> {
        self.stream.write_line(v)
    }

    fn next(&mut self) -> io::Result<Option<Value>> {
        if !std::mem::replace(&mut self.first, false) {
            self.until = Instant::now() + Duration::from_secs(5);
        }
        loop {
            match self.prompt.answer() {
                Some(Answer::Deny) => return Err(io::Error::other("denied")),
                Some(_) => return Err(io::Error::other("dismissed")),
                None => {}
            }
            match self.rd.next(Some(Duration::from_millis(200))) {
                Ok(Some(v)) if v["t"] == "ping" => {
                    self.stream.write_line(&json!({"t": "pong", "n": v["n"]}))?
                }
                Ok(v) => return Ok(v),
                Err(e) if e.kind() == io::ErrorKind::TimedOut => {
                    if Instant::now() > self.until {
                        return Err(io::Error::new(io::ErrorKind::TimedOut, "timeout"));
                    }
                }
                Err(e) => return Err(e),
            }
        }
    }
}

/// A TLS sender not paired yet: the code on this PC, the code check, the sender pinned. False: refused (and told
/// why); the caller closes the connection.
fn admit(srv: &Arc<Server>, c: &Conn, rd: &mut Reader, fp: &Fingerprint) -> io::Result<bool> {
    let (addr, key) = (crate::addr::peer_key(c.peer), pair::hex(fp));
    let keys = [addr.as_str(), key.as_str()];
    let refuse = |reason: &str, retry: Option<Duration>| {
        let mut m = json!({"t": "pair_refused", "reason": reason});
        if let Some(d) = retry {
            m["retry_s"] = json!(d.as_secs().max(1));
        }
        c.stream.write_line(&m)
    };
    match srv.gate.lock().unwrap().check(&keys, Instant::now()) {
        Verdict::Prompt => {}
        Verdict::Banned(d) => return refuse("banned", Some(d)).map(|_| false),
        Verdict::Busy(d) => return refuse("busy", Some(d)).map(|_| false),
    }
    let code = pair::new_code();
    let prompt = srv
        .host
        .show_code(&c.name, std::str::from_utf8(&code).unwrap_or(""));
    let r = c
        .stream
        .write_line(&json!({"t": "pair", "step": "code", "digits": pair::DIGITS}))
        .map_err(|e| Failed::Io(e.to_string()))
        .and_then(|_| {
            let (_, me) = srv
                .tls
                .as_ref()
                .expect("a TLS connection has the TLS config");
            pair::receiver_check(
                &mut PairLines {
                    rd,
                    stream: &c.stream,
                    prompt: &*prompt,
                    until: Instant::now() + CODE,
                    first: true,
                },
                &code,
                fp,
                me,
            )
        });
    drop(prompt);
    srv.gate.lock().unwrap().ended();
    let strike = || srv.gate.lock().unwrap().strike(&keys, Instant::now());
    match r {
        Ok(()) => {
            pair::pin_sender(&srv.cfg.dir, fp, &c.sender_id, &c.name)?;
            c.stream.write_line(&json!({"t": "paired"}))?;
            srv.host.event(Event::Paired(c.name.clone()));
            Ok(true)
        }
        Err(Failed::BadSender) => {
            strike();
            srv.host.event(Event::Refused(c.name.clone()));
            refuse("wrong_code", None).map(|_| false)
        }
        Err(Failed::Io(e)) if e == "denied" => {
            strike();
            srv.host.event(Event::Refused(c.name.clone()));
            refuse("denied", None).map(|_| false)
        }
        Err(Failed::Io(e)) if e == "dismissed" => refuse("dismissed", None).map(|_| false),
        Err(Failed::Io(e)) if e == "timeout" => refuse("timeout", None).map(|_| false),
        Err(_) => Ok(false),
    }
}

/// A media socket on the address the sender came to (`local`, a link-local IPv6 one with its scope), on `port`.
fn udp(local: SocketAddr, port: u16) -> io::Result<UdpSocket> {
    use socket2::{Domain, Protocol, Socket, Type};
    let mut at = local;
    at.set_port(port);
    let s = Socket::new(Domain::for_address(at), Type::DGRAM, Some(Protocol::UDP))?;
    // A 4K IDR is a few hundred datagrams at once.
    let _ = s.set_recv_buffer_size(4 << 20);
    s.bind(&at.into())?;
    Ok(s.into())
}

/// `start`: the session's sockets on the address the sender came to, its threads, `ready`.
fn start(srv: &Arc<Server>, c: &Conn, v: &Value) -> io::Result<()> {
    let caps = srv.host.caps();
    let decoders: Vec<String> = caps.decoders.clone().unwrap_or_default();
    let failed = |detail: String| {
        c.stream.write_line(
            &json!({"t": "error", "code": "start_failed", "for": "start", "detail": detail}),
        )
    };
    let s = match parse_start(v, &decoders, &c.name) {
        Ok(s) => s,
        // A sound format not played here: `codec`, as the iOS app says it, so the sender may go without sound.
        Err(e) if e.starts_with("audio/") => {
            return c
                .stream
                .write_line(&json!({"t": "error", "code": "codec", "for": "start", "detail": e}))
        }
        Err(e) => return failed(e),
    };
    // Who may take the screen (PROTOCOL.md 4): the computer whose show it is replaces it; another one waits.
    let old = {
        let mut slot = srv.session.lock().unwrap();
        match slot.as_ref() {
            Some(r) if r.stop.load(Ordering::Relaxed) => slot.take(), // ended by itself
            Some(r) if r.sender == c.sender_id => slot.take(),
            Some(_) => None,
            None => None,
        }
    };
    if let Some(r) = old {
        if r.conn == c.id {
            eprintln!("[luch-win] {}", start_again_line(&r.start, &s));
        } else {
            let _ = r
                .ctl
                .write_line(&json!({"t": "stop", "by": "receiver", "reason": "replaced"}));
        }
        let _ = r.end();
    }
    if srv.session.lock().unwrap().is_some() {
        return c
            .stream
            .write_line(&json!({"t": "error", "code": "busy", "for": "start"}));
    }
    // Both ports always: senders take a `ready` only with both (the one not used is kept open, unused).
    let base = srv.cfg.media_port;
    let vsock = match udp(c.local, base) {
        Ok(x) => x,
        Err(e) => return failed(format!("video port: {e}")),
    };
    let asock = match udp(c.local, if base > 0 { base + 1 } else { 0 }) {
        Ok(x) => x,
        Err(e) => return failed(format!("audio port: {e}")),
    };
    let port = |s: &UdpSocket| s.local_addr().map(|a| a.port()).unwrap_or(0);
    let (vport, aport) = (port(&vsock), port(&asock));
    let mut spare = Vec::new();
    let (vsock, asock) = match (s.audio_only, s.audio.is_some()) {
        (true, _) => {
            spare.push(vsock);
            (None, Some(asock))
        }
        (false, true) => (Some(vsock), Some(asock)),
        (false, false) => {
            spare.push(asock);
            (Some(vsock), None)
        }
    };
    // Over TLS the media is sealed with a key of this session, given only in the ready.
    let key = c.fp.map(|_| {
        use ring::rand::SecureRandom;
        let mut k = [0u8; 16];
        let _ = ring::rand::SystemRandom::new().fill(&mut k);
        k
    });
    let stop = Arc::new(AtomicBool::new(false));
    let counts = Arc::new(Counts::default());
    // What an earlier session said of its picture is not this one's.
    srv.host.no_picture(None);
    let began = Instant::now();
    let judged = Arc::new(Mutex::new(Judged {
        judge: no_picture::NoPicture::new(0),
        stats: None,
    }));
    // The sender's name is not written: a problem report carries this file, and its names are not all known there.
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    note_session(
        &srv.cfg.dir,
        &format!(
            "{}: start from a sender: {}",
            crate::crash::utc(secs),
            if s.audio_only {
                "sound only".to_string()
            } else {
                format!("{} {}x{}", s.codec, s.width, s.height)
            }
        ),
        true,
    );
    // This PC drives the sender when the sender can be driven and the platform captures input (its welcome says
    // `input`); the picture's window feeds it, sealed with the session's key when the sender asks.
    let input = (c.wants_input && !s.audio_only && caps.input.is_some()).then(|| {
        Arc::new(Mutex::new(input::Outgoing::new(
            key.as_ref().map(|k| &k[..]),
            Instant::now(),
        )))
    });
    let media = |seal: Option<Seal>| media::Media {
        stop: stop.clone(),
        peer: c.peer,
        seal,
        ctl: c.stream.clone(),
        counts: counts.clone(),
        input: input.clone(),
    };
    let mut threads = Vec::new();
    let mut go_video = None;
    // The picture is made on its own thread before `ready`: a sender that gets ready can send at once.
    if let Some(sock) = vsock {
        let (tx, rx) = std::sync::mpsc::channel();
        let (go, wait) = std::sync::mpsc::channel::<()>();
        go_video = Some(go);
        let (host, start, m, name) = (
            srv.host.clone(),
            s.clone(),
            media(key.and_then(|k| Seal::new(&k))),
            c.name.clone(),
        );
        threads.push(std::thread::spawn(move || {
            let mut out = match host.video(&start) {
                Ok(o) => {
                    let _ = tx.send(Ok(()));
                    o
                }
                Err(e) => {
                    let _ = tx.send(Err(e));
                    return;
                }
            };
            // Its first keyframe request goes after `ready`, which a sender waits for before anything else.
            if wait.recv().is_err() {
                return;
            }
            if let Some(reason) = media::video(&sock, &m, &mut *out) {
                // The person closed the picture: the session ends here, and the sender is told.
                m.stop.store(true, Ordering::Relaxed);
                let _ = m
                    .ctl
                    .write_line(&json!({"t": "stop", "by": "receiver", "reason": reason}));
                host.event(Event::Ended(name));
            }
        }));
        match rx.recv() {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                stop.store(true, Ordering::Relaxed);
                return failed(e);
            }
            Err(_) => {
                stop.store(true, Ordering::Relaxed);
                return failed("the picture could not be opened".into());
            }
        }
    }
    if let Some(sock) = asock {
        let (host, start, m) = (
            srv.host.clone(),
            s.clone(),
            media(key.and_then(|k| Seal::new(&k))),
        );
        threads.push(std::thread::spawn(move || match host.audio(&start) {
            Ok(mut out) => {
                media::audio_backlog(&sock, &m, &mut *out);
                media::audio(&sock, &m, &mut *out)
            }
            Err(e) => eprintln!("[luch-win] no sound: {e}"),
        }));
    }
    {
        let (stop, counts, ctl) = (stop.clone(), counts.clone(), c.stream.clone());
        let (srv, judged, name, audio_only) =
            (srv.clone(), judged.clone(), c.name.clone(), s.audio_only);
        threads.push(std::thread::spawn(move || {
            let mut before = (0, 0, 0, 0);
            let mut t = Instant::now();
            let mut watch = Watch::default();
            while !stop.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(100));
                if !audio_only {
                    watch.heard(&judged, &counts, began);
                    // Each tick: a slot busy for a moment delays what is said by a tick, not a second.
                    watch.say(&srv, &stop, &judged, &counts, began, &name);
                }
                if t.elapsed() >= Duration::from_secs(1) {
                    t = Instant::now();
                    let _ = ctl.write_line(&media::stats(&counts, &mut before));
                }
            }
            let end = format!(
                "{} datagrams={} sound={}",
                media::summary(&counts, began.elapsed()),
                counts.datagrams.load(Ordering::Relaxed),
                counts.sound.load(Ordering::Relaxed)
            );
            eprintln!("[luch-win] {end}");
            note_session(&srv.cfg.dir, &format!("end: {end}"), false);
            watch.ended(&srv, &stop);
        }));
    }
    let mut ready = json!({"t": "ready", "video_port": vport, "audio_port": aport});
    if let Some(k) = key {
        use base64::Engine;
        ready["crypt"] = json!("aes-128-gcm");
        ready["key"] = json!(base64::engine::general_purpose::STANDARD.encode(k));
    }
    *srv.session.lock().unwrap() = Some(Running {
        conn: c.id,
        start: s.clone(),
        sender: c.sender_id.clone(),
        ctl: c.stream.clone(),
        stop,
        input,
        threads,
        _spare: spare,
        judged,
    });
    c.stream.write_line(&ready)?;
    if let Some(go) = go_video {
        let _ = go.send(());
    }
    // How this PC's screen stands (PROTOCOL.md 4, Turning): as the welcome said, and it never turns.
    let display = caps.display();
    if let Some(current) = display.current {
        c.stream
            .write_line(&display_message(current, display.output))?;
    }
    srv.host.event(Event::Showing {
        from: c.name.clone(),
        audio_only: s.audio_only,
    });
    Ok(())
}

/// A session's judge at work on its stats thread: what reached the media threads goes in, and once a second what it
/// says is said, while the session is the current one.
#[derive(Default)]
struct Watch {
    heard: bool,
    video: bool,
    /// Words of this session are on the screen.
    up: bool,
}

impl Watch {
    /// The first sound packet and the first video datagram, into the judge; the latter in the log.
    fn heard(&mut self, judged: &Mutex<Judged>, counts: &Counts, began: Instant) {
        let ms = |at: Instant| at.saturating_duration_since(began).as_millis() as u64;
        if !self.heard && counts.sound.load(Ordering::Relaxed) > 0 {
            self.heard = true;
            judged.lock().unwrap().judge.audio(ms(Instant::now()));
        }
        if self.video {
            return;
        }
        let first = *counts.first_video.lock().unwrap();
        if let Some((at, from)) = first {
            self.video = true;
            let late = judged.lock().unwrap().judge.video(ms(at));
            eprintln!(
                "[luch-win] {}",
                no_picture::video_line(from, ms(at), late.is_some())
            );
        }
    }

    /// What is new to say, or the words taken down when the picture came: on the screen only while this session is
    /// the current one (a session that ended in the second before must not put its words over the next one's).
    fn say(
        &mut self,
        srv: &Server,
        stop: &Arc<AtomicBool>,
        judged: &Mutex<Judged>,
        counts: &Counts,
        began: Instant,
        name: &str,
    ) {
        // The slot is held while a session ends (Receiver::stop): nothing to say then.
        let Ok(slot) = srv.session.try_lock() else {
            return;
        };
        let current = slot.as_ref().is_some_and(|r| Arc::ptr_eq(&r.stop, stop))
            && !stop.load(Ordering::Relaxed);
        if !current {
            return;
        }
        let now = began.elapsed().as_millis() as u64;
        let mut j = judged.lock().unwrap();
        // A datagram counted and not yet in the judge (heard() takes it at the next tick): nothing is judged on it,
        // so no line ever says "no picture" with video datagrams in it.
        let datagrams = counts.datagrams.load(Ordering::Relaxed);
        if datagrams > 0 && !j.judge.got_video() {
            return;
        }
        if j.judge.cleared() {
            self.up = false;
            srv.host.no_picture(None);
        }
        let Some(why) = j.judge.changed(now) else {
            return;
        };
        let line = no_picture::said_line(
            now,
            why,
            counts.sound.load(Ordering::Relaxed),
            datagrams,
            j.stats.as_ref(),
        );
        drop(j);
        eprintln!("[luch-win] {line}");
        note_session(&srv.cfg.dir, &line, false);
        self.up = true;
        srv.host.no_picture(Some((why, name)));
    }

    /// The session ended: its words go, unless a newer session is the current one by now.
    fn ended(&self, srv: &Server, stop: &Arc<AtomicBool>) {
        if !self.up {
            return;
        }
        let newer = srv.session.try_lock().is_ok_and(|slot| {
            slot.as_ref()
                .is_some_and(|r| !Arc::ptr_eq(&r.stop, stop) && !r.stop.load(Ordering::Relaxed))
        });
        if !newer {
            srv.host.no_picture(None);
        }
    }
}

#[cfg(test)]
mod tests;
