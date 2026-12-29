//! The control channel from the sender's side (PROTOCOL.md sections 3 and 4), blocking and small: connect from the
//! LAN interface, hello and welcome, start and ready, then a thread that turns the receiver's lines into `Signals`.

use std::io::{self, Read, Write};
use std::net::{IpAddr, SocketAddr, TcpStream};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use luch_proto::{control, MAX_LINE, VERSION_TLS};
use serde_json::{json, Value};

use crate::pair::{self, Failed, Lines};
use crate::pipeline::Signals;

const ANSWER: Duration = Duration::from_secs(5);
/// A person reading a code off the TV and typing it: the receiver itself gives up after 2 minutes.
const PERSON: Duration = Duration::from_secs(150);

/// How long `start` waits for a person to press Allow on the TV.
pub const ALLOW_WAIT: Duration = Duration::from_secs(60);

/// TLS over a TCP socket, from either side: this PC as a sender (a client) or as a receiver (a server, receiver/).
pub trait TlsIo: Read + Write + Send {
    fn sock(&self) -> &TcpStream;
    /// Plaintext rustls already holds, without touching the socket: WouldBlock when there is none.
    fn buffered(&mut self, buf: &mut [u8]) -> io::Result<usize>;
}

impl TlsIo for rustls::StreamOwned<rustls::ClientConnection, TcpStream> {
    fn sock(&self) -> &TcpStream {
        &self.sock
    }
    fn buffered(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.conn.reader().read(buf)
    }
}

impl TlsIo for rustls::StreamOwned<rustls::ServerConnection, TcpStream> {
    fn sock(&self) -> &TcpStream {
        &self.sock
    }
    fn buffered(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.conn.reader().read(buf)
    }
}

/// A control connection: plain TCP (an older receiver, or one not paired with, which asks Allow), or TLS to the `tls`
/// port (paired). Cheap to clone: one thread reads while others write.
#[derive(Clone)]
pub enum Stream {
    Plain(Arc<TcpStream>),
    /// TLS cannot be read and written from two threads at once. The reader waits for bytes on a second handle of the
    /// socket (`peek`) without the lock, and takes it only to read what has come: a writer (keyframe requests, stats)
    /// never waits behind a reader that waits for the other side. A lock taken again at once by the thread that just
    /// let it go is not fair on every system: holding it while waiting starved the writers.
    Tls(Arc<Mutex<Box<dyn TlsIo>>>, Arc<TcpStream>),
}

impl Stream {
    pub fn tls(io: Box<dyn TlsIo>) -> io::Result<Stream> {
        let peek = io.sock().try_clone()?;
        Ok(Stream::Tls(Arc::new(Mutex::new(io)), Arc::new(peek)))
    }

    pub fn write_line(&self, v: &Value) -> io::Result<()> {
        let line = control::line(v);
        match self {
            Stream::Plain(s) => (&**s).write_all(line.as_bytes()),
            Stream::Tls(t, _) => {
                let mut t = t.lock().unwrap();
                t.write_all(line.as_bytes())?;
                t.flush()
            }
        }
    }

    /// Bytes as they are (the web receiver's websocket frames), in one piece: no other writer comes between.
    pub fn write_raw(&self, b: &[u8]) -> io::Result<()> {
        match self {
            Stream::Plain(s) => (&**s).write_all(b),
            Stream::Tls(t, _) => {
                let mut t = t.lock().unwrap();
                t.write_all(b)?;
                t.flush()
            }
        }
    }

    /// What has come within `slice`: WouldBlock or TimedOut when nothing has, 0 at the end of the connection.
    pub(crate) fn read_some(&self, buf: &mut [u8], slice: Duration) -> io::Result<usize> {
        match self {
            Stream::Plain(s) => {
                // macOS refuses the timeout (EINVAL) on a socket its peer has already closed: that is its end.
                if s.set_read_timeout(Some(slice)).is_err() {
                    return Ok(0);
                }
                (&**s).read(buf)
            }
            Stream::Tls(t, peek) => {
                match t.lock().unwrap().buffered(buf) {
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                    r => return r,
                }
                // The timeout is the socket's, shared by both handles: the locked read below has data waiting.
                if peek.set_read_timeout(Some(slice)).is_err() {
                    return Ok(0);
                }
                peek.peek(&mut [0u8; 1])?;
                t.lock().unwrap().read(buf)
            }
        }
    }

    pub fn local_addr(&self) -> io::Result<std::net::SocketAddr> {
        match self {
            Stream::Plain(s) => s.local_addr(),
            Stream::Tls(_, peek) => peek.local_addr(),
        }
    }

    /// Whether the other side sent something or closed within `slice`, nothing of it taken (another reader gets it).
    pub(crate) fn heard(&self, slice: Duration) -> bool {
        let s: &TcpStream = match self {
            Stream::Plain(s) => s,
            Stream::Tls(_, peek) => peek,
        };
        if s.set_read_timeout(Some(slice)).is_err() {
            return true;
        }
        match s.peek(&mut [0u8; 1]) {
            Ok(_) => true,
            Err(e) => !matches!(
                e.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
            ),
        }
    }

    /// Ends the connection for both directions: a reader blocked on it returns.
    pub fn shutdown(&self) {
        let _ = match self {
            Stream::Plain(s) => s.shutdown(std::net::Shutdown::Both),
            Stream::Tls(_, peek) => peek.shutdown(std::net::Shutdown::Both),
        };
    }

    pub fn is_tls(&self) -> bool {
        matches!(self, Stream::Tls(..))
    }

    /// The same connection.
    pub fn same(&self, other: &Stream) -> bool {
        match (self, other) {
            (Stream::Plain(a), Stream::Plain(b)) => Arc::ptr_eq(a, b),
            (Stream::Tls(a, _), Stream::Tls(b, _)) => Arc::ptr_eq(a, b),
            _ => false,
        }
    }
}

/// Lines from a `Stream`, at most MAX_LINE bytes each.
pub struct Reader {
    s: Stream,
    buf: Vec<u8>,
}

impl Reader {
    pub fn new(s: Stream) -> Self {
        Reader { s, buf: Vec::new() }
    }

    /// The next line within `wait` (forever with None): Ok(None) at the end of the connection, a TimedOut error when
    /// the wait is over.
    pub fn next(&mut self, wait: Option<Duration>) -> io::Result<Option<Value>> {
        let until = wait.map(|w| Instant::now() + w);
        let mut chunk = [0u8; 4096];
        loop {
            if let Some(i) = self.buf.iter().position(|&b| b == b'\n') {
                let line: Vec<u8> = self.buf.drain(..=i).collect();
                return control::parse_line(&line)
                    .map(Some)
                    .map_err(|e| bad(e.to_string()));
            }
            if self.buf.len() > MAX_LINE {
                return Err(bad("line too long".into()));
            }
            let left = match until {
                Some(u) => u
                    .checked_duration_since(Instant::now())
                    .ok_or_else(timed_out)?,
                None => Duration::from_secs(1),
            };
            match self
                .s
                .read_some(&mut chunk, left.max(Duration::from_millis(1)))
            {
                Ok(0) => return Ok(None),
                Ok(n) => self.buf.extend_from_slice(&chunk[..n]),
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) => {}
                Err(e) => return Err(e),
            }
        }
    }
}

fn timed_out() -> io::Error {
    io::Error::new(io::ErrorKind::TimedOut, "no answer from the receiver")
}

/// A connection taken at `to` but no welcome within ANSWER (a receiver answers within 2 s, PROTOCOL.md 3): what
/// took it is not Luch, or not on the LAN (a VPN or a proxy that takes every connection, a device that has the TV's
/// old address now).
fn no_welcome(e: io::Error, to: SocketAddr) -> io::Error {
    if e.kind() != io::ErrorKind::TimedOut {
        return e;
    }
    io::Error::new(
        io::ErrorKind::TimedOut,
        format!(
            "{to} took the connection but did not answer as Luch does: is a VPN or proxy taking connections to the \
             local network?"
        ),
    )
}

pub struct Channel {
    rd: Reader,
    wr: Stream,
    pub welcome: Value,
    /// Marks the TV as connected while the channel lasts: the levels' short query leaves it alone (PROTOCOL.md 4e).
    busy: crate::levels::Busy,
    /// The TV's key on the levels' board (levels::key): what it says of its levels and its show goes there, as the
    /// short query leaves it alone meanwhile.
    key: String,
    /// When the TV last said anything, its pings too.
    heard: std::time::Instant,
    /// The TV's control address as reached: a link-local IPv6 one with the scope it answered on.
    peer: SocketAddr,
}

impl Channel {
    /// A channel to the TV at `to` with its first answer `welcome`: its levels and its show on the board.
    fn new(rd: Reader, wr: Stream, welcome: Value, to: SocketAddr) -> Channel {
        let key = crate::levels::key(&to);
        crate::levels::board().welcome(&key, &welcome);
        Channel {
            rd,
            wr,
            welcome,
            busy: crate::levels::Busy::new(to.ip()),
            key,
            heard: std::time::Instant::now(),
            peer: to,
        }
    }
}

fn bad(what: String) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, what)
}

/// What the person is asked while pairing: the TV asks Allow first when something plays on it, then shows a code that
/// is typed here.
pub trait PairUi {
    /// The TV is asking its person: Allow (while it shows something), or for this PC's connection without pairing.
    fn asking_on_tv(&mut self, tv: &str);
    /// The TV's person answered what `asking_on_tv` said (the show goes on, or it was refused).
    fn answered(&mut self, _tv: &str) {}
    /// The code the TV shows, as typed here; None when the person gave up, or once `gone()` says the TV stopped
    /// waiting for it (it refused, timed out, or closed the connection): a window asking for it then closes.
    fn code(&mut self, tv: &str, gone: &dyn Fn() -> bool) -> Option<String>;
    fn paired(&mut self, _tv: &str) {}
    /// The TV could not bring its screen up for a show and waits a minute for its person to open Luch there
    /// (`screen_not_shown`, PROTOCOL.md 4): the person here is told so (`tvs::words` `not_shown`).
    fn not_shown(&mut self, _tv: &str) {}
    /// The TV opened the show late (its person opened Luch there): what `not_shown` said is over.
    fn shown_late(&mut self, _tv: &str) {}
    /// Nobody opened the show on the TV within its minute: the end, told in words, not as a failure.
    fn nobody_opened(&mut self, _tv: &str) {}
}

/// Nobody to ask: for `Unpaired::Leave`, which never pairs.
pub struct Nobody;

impl PairUi for Nobody {
    fn asking_on_tv(&mut self, _: &str) {}
    fn code(&mut self, _: &str, _: &dyn Fn() -> bool) -> Option<String> {
        None
    }
}

/// Pairing from a console: what the TV asks, and the code typed there.
pub struct ConsoleUi;

impl PairUi for ConsoleUi {
    fn asking_on_tv(&mut self, tv: &str) {
        eprintln!("[luch-win] {tv} asks its person: allow this PC on the TV");
    }
    fn code(&mut self, tv: &str, _: &dyn Fn() -> bool) -> Option<String> {
        eprint!(
            "[luch-win] {tv} shows a code of {} digits: type it here and press Enter: ",
            pair::DIGITS
        );
        let mut line = String::new();
        std::io::stdin()
            .read_line(&mut line)
            .ok()
            .filter(|n| *n > 0)?;
        Some(line)
    }
    fn paired(&mut self, tv: &str) {
        eprintln!("[luch-win] paired with {tv}: from now on it lets this PC in by itself");
    }
}

/// A receiver to reach: its plain control address, and its TLS port and id when discovery said them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    pub to: SocketAddr,
    pub tls_port: u16,
    pub id: String,
    pub name: String,
}

/// What `Channel::connect` does with a receiver that offers TLS and has not been paired
/// with this PC yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unpaired {
    /// Pairs with it: the code the TV shows is asked for through the `PairUi`. Whatever the person starts here:
    /// mirroring, a cast, a presentation, a command.
    Pair,
    /// Sends it nothing and fails at once (`not_paired`): an errand nobody started at the TV (its problem reports or
    /// log, waking another TV through it) must not put a code on its screen. An older receiver without TLS has
    /// nothing to pair: it gets the plain connection as with `Pair` (the callers keep to paired ones anyway).
    Leave,
}

/// The error of `Unpaired::Leave` for a receiver not paired with.
pub fn not_paired(tv: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        format!("{tv} is not paired with this PC: show the screen on it once to pair"),
    )
}

/// How many times a code that is not six digits is asked for again before pairing gives up.
const CODE_TRIES: usize = 3;

/// The code the TV shows, as the person typed it: asked again when it is not six digits (a window that checks it
/// lets only six through; a console may not). Meanwhile a thread watches the connection without reading it: once
/// the TV says something (its refusal) or goes, the question is taken down, and what the TV said is the answer.
fn typed_code(ui: &mut dyn PairUi, tv: &str, wr: &Stream, rd: &mut Reader) -> io::Result<Vec<u8>> {
    use std::sync::atomic::AtomicBool;
    let (gone, stop) = (
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicBool::new(false)),
    );
    let watch = {
        let (gone, stop, wr) = (gone.clone(), stop.clone(), wr.clone());
        std::thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                if wr.heard(Duration::from_millis(200)) {
                    gone.store(true, Ordering::Relaxed);
                    return;
                }
            }
        })
    };
    let is_gone = || gone.load(Ordering::Relaxed);
    let mut typed = None;
    let mut why = String::new();
    for _ in 0..CODE_TRIES {
        match ui.code(tv, &is_gone) {
            None => {
                // Cancel: whatever was mistyped before does not matter any more.
                why.clear();
                break;
            }
            Some(t) => match pair::clean_code(&t) {
                Ok(code) => {
                    typed = Some(code);
                    break;
                }
                Err(e) => why = e,
            },
        }
        if is_gone() {
            break;
        }
    }
    stop.store(true, Ordering::Relaxed);
    let _ = watch.join();
    if is_gone() {
        // The TV's own word on it: a refusal (nobody answered in time, Deny) or the end of the connection.
        return Err(match rd.next(Some(ANSWER)) {
            Ok(Some(v)) if v["t"] == "pair_refused" => bad(pair::explain(&pair::refused(&v), tv)),
            _ => bad(format!("{tv} stopped waiting for the code")),
        });
    }
    match typed {
        Some(code) => Ok(code),
        None if why.is_empty() => Err(bad(pair::explain(&Failed::NoCode, tv))),
        None => Err(bad(why)),
    }
}

/// The local address to connect from when the caller names none (PROTOCOL.md 2): set once by the platform, which
/// knows its interfaces (Windows: the LAN address on the receiver's subnet). Without it the system picks, by its
/// routes: a VPN or a proxy in TUN mode may then take the connection instead of the LAN.
static LOCAL_FOR: std::sync::OnceLock<fn(IpAddr) -> Option<IpAddr>> = std::sync::OnceLock::new();

/// Sets how the local address to a receiver is found when a caller names none (once; later calls do nothing).
pub fn set_local_for(f: fn(IpAddr) -> Option<IpAddr>) {
    let _ = LOCAL_FOR.set(f);
}

/// `local`, or the address `set_local_for` picks for `to` (either family; an IPv6 link-local one through the
/// interface of its scope).
pub fn local_for(to: IpAddr, local: Option<IpAddr>) -> Option<IpAddr> {
    local.or_else(|| LOCAL_FOR.get().and_then(|f| f(to)))
}

/// `local_for` for a socket address: a link-local IPv6 one is asked with its scope (the interface it is on).
pub fn local_for_sock(to: SocketAddr, local: Option<IpAddr>) -> Option<IpAddr> {
    local
        .or_else(|| LOCAL_FOR_SCOPED.get().and_then(|f| f(to)))
        .or_else(|| local_for(to.ip(), None))
}

/// The same as `LOCAL_FOR` with the scope of a link-local IPv6 address (set by the platform too).
static LOCAL_FOR_SCOPED: std::sync::OnceLock<fn(SocketAddr) -> Option<IpAddr>> =
    std::sync::OnceLock::new();

/// Sets `local_for_sock`'s way (once).
pub fn set_local_for_scoped(f: fn(SocketAddr) -> Option<IpAddr>) {
    let _ = LOCAL_FOR_SCOPED.set(f);
}

fn tcp(to: SocketAddr, local: Option<IpAddr>) -> io::Result<TcpStream> {
    tcp_within(to, local, ANSWER)
}

/// `tcp`, the connection given `within`: from the LAN address on the receiver's network (PROTOCOL.md 2), in either
/// family, an IPv6 one bound to its interface; a receiver mDNS found at several addresses raced over them all
/// (addr::connect_raced: where it went is `addr::reached`).
fn tcp_within(to: SocketAddr, local: Option<IpAddr>, within: Duration) -> io::Result<TcpStream> {
    let s =
        crate::addr::connect_raced(to, local_for_sock(to, local), within).map_err(not_answering)?;
    s.set_nodelay(true)?;
    Ok(s)
}

/// `tcp` to `to` alone, not raced: the address a probe's connection was kept on (PROTOCOL.md 2: TLS and the hello go
/// over it).
fn tcp_pinned(to: SocketAddr, local: Option<IpAddr>) -> io::Result<TcpStream> {
    let s = crate::addr::connect(to, local_for_sock(to, local), ANSWER).map_err(not_answering)?;
    s.set_nodelay(true)?;
    Ok(s)
}

/// A connection the TV did not take, worded as the TV not answering (pair::NOT_ANSWERING), the system's text kept:
/// refused (nothing listens on its port), timed out or no way to it (it is off, or gone from the network).
fn not_answering(e: io::Error) -> io::Error {
    use io::ErrorKind::*;
    let kind = matches!(
        e.kind(),
        ConnectionRefused | TimedOut | HostUnreachable | NetworkUnreachable
    );
    // Windows' WSAETIMEDOUT, WSAEHOSTUNREACH, WSAENETUNREACH and WSAECONNREFUSED, whatever kind they map to.
    let code = matches!(e.raw_os_error(), Some(10060 | 10065 | 10051 | 10061));
    if kind || code {
        io::Error::new(e.kind(), format!("{} ({e})", pair::NOT_ANSWERING))
    } else {
        e
    }
}

struct Pairing<'a> {
    rd: &'a mut Reader,
    wr: &'a Stream,
}

impl Lines for Pairing<'_> {
    fn send(&mut self, v: &Value) -> io::Result<()> {
        self.wr.write_line(v)
    }
    fn next(&mut self) -> io::Result<Option<Value>> {
        self.rd.next(Some(PERSON))
    }
}

impl Channel {
    /// Connects from `local` (the address of the interface the receiver was found on, PROTOCOL.md section 2) and
    /// says hello, wanting `want` ("mirror", or "media" and "photo" for a cast). Plain TCP: the TV asks its person to
    /// Allow this connection (guest use, or an older receiver).
    pub fn open(
        to: SocketAddr,
        local: Option<IpAddr>,
        id: &str,
        name: &str,
        want: &[&str],
    ) -> io::Result<Channel> {
        Channel::open_on(to, local, id, name, want, false)
    }

    /// `open`; `pinned`: to `to` alone, not raced over the receiver's other addresses.
    fn open_on(
        to: SocketAddr,
        local: Option<IpAddr>,
        id: &str,
        name: &str,
        want: &[&str],
        pinned: bool,
    ) -> io::Result<Channel> {
        let s = if pinned {
            tcp_pinned(to, local)?
        } else {
            tcp(to, local)?
        };
        let to = crate::addr::reached(to, &s);
        let wr = Stream::Plain(Arc::new(s));
        let mut rd = Reader::new(wr.clone());
        wr.write_line(&control::hello(id, name, &with_show(want)))?;
        let welcome = rd
            .next(Some(ANSWER))
            .map_err(|e| no_welcome(e, to))?
            .ok_or_else(|| bad("closed before welcome".into()))?;
        if welcome["t"] != "welcome" {
            return Err(bad(format!("expected welcome, got {welcome}")));
        }
        Ok(Channel::new(rd, wr, welcome, to))
    }

    /// The receiver as a probe hello sees it on its plain port: its id, name and TLS port (0 on an older one).
    pub fn ask(to: SocketAddr, local: Option<IpAddr>, id: &str, name: &str) -> io::Result<Target> {
        Channel::probe(to, local, id, name, None).map(|(t, _)| t)
    }

    /// `ask`, with the welcome itself, and the QR code's token in the hello (PROTOCOL.md 1e: a probe does not use it
    /// up; the welcome says whether it is this TV's).
    pub fn probe(
        to: SocketAddr,
        local: Option<IpAddr>,
        id: &str,
        name: &str,
        token: Option<&str>,
    ) -> io::Result<(Target, Value)> {
        let s = tcp(to, local)?;
        let to = crate::addr::reached(to, &s);
        let wr = Stream::Plain(Arc::new(s));
        let mut rd = Reader::new(wr.clone());
        let mut hello = control::hello(id, name, &[]);
        hello["probe"] = json!(true);
        if let Some(t) = token {
            hello["token"] = json!(t);
        }
        wr.write_line(&hello)?;
        let w = rd
            .next(Some(ANSWER))
            .map_err(|e| no_welcome(e, to))?
            .ok_or_else(|| bad("closed before welcome".into()))?;
        let _ = wr.write_line(&json!({"t": "bye"}));
        if w["t"] != "welcome" {
            return Err(bad(format!("expected welcome, got {w}")));
        }
        let t = Target {
            to,
            tls_port: w["tls_port"].as_u64().unwrap_or(0) as u16,
            id: w["id"].as_str().unwrap_or("").into(),
            name: w["name"].as_str().unwrap_or("TV").into(),
        };
        Ok((t, w))
    }

    /// The way to a receiver: TLS whenever it offers it, pairing with the code on the TV the first time (`ui`),
    /// nothing asked afterwards. Only a receiver without TLS (an older Luch) gets the plain connection (Allow each
    /// time), and not one that had TLS when paired: that is refused, as another device under its name would be.
    /// `unpaired` says what to do with a receiver that offers TLS and is not paired yet.
    pub fn connect(
        target: &Target,
        local: Option<IpAddr>,
        id: &str,
        name: &str,
        want: &[&str],
        unpaired: Unpaired,
        ui: &mut dyn PairUi,
    ) -> io::Result<Channel> {
        // Not known from discovery (an address typed, Explorer's list): asked on the plain port first.
        let mut t = target.clone();
        let mut local = local;
        // Asked first: TLS and the plain hello go over the address that answered (PROTOCOL.md 2).
        let asked = t.id.is_empty();
        if asked {
            t = Channel::ask(t.to, local, id, name)?;
            if !crate::addr::same_host(t.to.ip(), target.to.ip()) {
                // Another of its addresses answered: the local address given was for the one that did not.
                local = None;
            }
        }
        let dir = pair::config_dir()?;
        let expected = pair::pinned_fp(&dir, &t.id);
        if t.tls_port == 0 {
            if expected.is_some() {
                return Err(bad(format!(
                    "{} was paired with encryption and now offers none: another device may be using its name",
                    t.name
                )));
            }
            if asked {
                return Channel::open_on(t.to, local, id, name, want, true);
            }
            return Channel::open(t.to, local, id, name, want);
        }
        if expected.is_none() && unpaired == Unpaired::Leave {
            // It would show a code: a question on its screen nobody there asked for.
            return Err(not_paired(&t.name));
        }
        let me = pair::Identity::load(&dir)?;
        let (config, pin) = me.config(expected)?;
        // The same address, its scope kept (a link-local IPv6 one).
        let mut tls_to = t.to;
        tls_to.set_port(t.tls_port);
        let sock = if asked {
            tcp_pinned(tls_to, local)?
        } else {
            tcp(tls_to, local)?
        };
        // A link-local address without a zone: the scope it answered on, for the media and the rest.
        tls_to = crate::addr::reached(tls_to, &sock);
        let port = t.to.port();
        t.to = tls_to;
        t.to.set_port(port);
        sock.set_read_timeout(Some(ANSWER))?;
        let server = rustls::pki_types::ServerName::try_from("luch-receiver")
            .map_err(io::Error::other)?
            .to_owned();
        let conn = rustls::ClientConnection::new(config, server).map_err(io::Error::other)?;
        let mut tls = rustls::StreamOwned::new(conn, sock);
        while tls.conn.is_handshaking() {
            tls.conn.complete_io(&mut tls.sock).map_err(|e| {
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) {
                    no_welcome(io::Error::new(io::ErrorKind::TimedOut, e), tls_to)
                } else if e.to_string().contains(pair::PIN_MISMATCH) {
                    bad(format!(
                        "{}: {}; forget the pairing to pair again",
                        t.name,
                        pair::PIN_MISMATCH
                    ))
                } else {
                    e
                }
            })?;
        }
        let theirs = pin
            .seen
            .lock()
            .unwrap()
            .ok_or_else(|| bad("no receiver certificate".into()))?;
        let wr = Stream::tls(Box::new(tls))?;
        let mut rd = Reader::new(wr.clone());
        let mut hello = control::hello(id, name, &with_show(want));
        hello["v"] = json!(VERSION_TLS);
        if expected.is_none() {
            hello["pair"] = json!(true);
        }
        wr.write_line(&hello)?;
        let mut paired_now = false;
        // The first answer comes at once (PROTOCOL.md 3); once the TV asks its person, as long as a person takes.
        let mut wait = ANSWER;
        loop {
            let v = rd
                .next(Some(wait))
                .map_err(|e| no_welcome(e, tls_to))?
                .ok_or_else(|| bad(format!("{} closed the connection", t.name)))?;
            wait = PERSON;
            match v["t"].as_str().unwrap_or("") {
                "welcome" if expected.is_none() && !paired_now => {
                    // Nothing checked the certificate it showed: pinning it would trust whoever answered.
                    let _ = wr.write_line(&json!({"t": "bye"}));
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        format!(
                            "{} let this PC in without pairing: not trusted, nothing sent (update Luch on it, or \
                             forget this PC there, and try again)",
                            t.name
                        ),
                    ));
                }
                "welcome" => {
                    ui.answered(&t.name);
                    return Ok(Channel::new(rd, wr, v, t.to));
                }
                "pair" if unpaired == Unpaired::Leave => {
                    // Paired here, forgotten there: it asks again, and an errand does not answer that.
                    let _ = wr.write_line(&json!({"t": "bye"}));
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        format!(
                            "{} no longer knows this PC: show the screen on it to pair again",
                            t.name
                        ),
                    ));
                }
                "pair" if v["step"] == "allow" => ui.asking_on_tv(&t.name),
                "pair" if v["step"] == "code" => {
                    let code = typed_code(ui, &t.name, &wr, &mut rd)?;
                    pair::code_check(
                        &mut Pairing {
                            rd: &mut rd,
                            wr: &wr,
                        },
                        &code,
                        &me.fp,
                        &theirs,
                    )
                    .map_err(|f| bad(pair::explain(&f, &t.name)))?;
                    pair::pin(&dir, &t.id, &theirs, &t.name)?;
                    paired_now = true;
                    ui.paired(&t.name);
                }
                "pair_refused" => {
                    ui.answered(&t.name);
                    return Err(bad(pair::explain(&pair::refused(&v), &t.name)));
                }
                "ping" => wr.write_line(&json!({"t": "pong", "n": v["n"]}))?,
                _ => {}
            }
        }
    }

    pub fn send(&mut self, v: &Value) -> io::Result<()> {
        self.wr.write_line(v)
    }

    pub fn is_tls(&self) -> bool {
        self.wr.is_tls()
    }

    /// A writer of this channel, for a thread of its own (it stays usable after `follow`).
    pub fn writer(&self) -> Stream {
        self.wr.clone()
    }

    /// The next line within `wait`, pings answered on the way; Ok(None) at the end of the connection.
    pub fn recv(&mut self, wait: Duration) -> io::Result<Option<Value>> {
        loop {
            let Some(v) = self.rd.next(Some(wait))? else {
                return Ok(None);
            };
            self.heard = std::time::Instant::now();
            if v["t"] == "ping" {
                self.send(&json!({"t": "pong", "n": v["n"]}))?;
                continue;
            }
            // Its levels and what it shows, for the tray's row (a cast's `show_state`, PROTOCOL.md 4o).
            crate::show::session_heard(&self.key, &v);
            return Ok(Some(v));
        }
    }

    /// How long ago the TV last said anything (a ping too).
    pub fn quiet(&self) -> Duration {
        self.heard.elapsed()
    }

    /// This computer's address as the receiver sees it: where it fetches cast files from.
    /// IPv4-mapped read as IPv4; an IPv6 one in a URL goes in brackets (addr::url_host).
    pub fn local_ip(&self) -> io::Result<IpAddr> {
        Ok(crate::addr::canonical(self.wr.local_addr()?.ip()))
    }

    /// The control connection's own socket address (its scope kept): what the media socket is bound to (PROTOCOL.md
    /// 4: the receiver takes media only from the control connection's address).
    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.wr.local_addr().map(crate::addr::canonical_sock)
    }

    /// The TV's control address as this channel reached it: a link-local IPv6 address without a zone (a QR link's)
    /// with the scope it answered on, what the media and every port of the TV are reached at.
    pub fn peer(&self) -> SocketAddr {
        self.peer
    }

    /// Sends `start` and waits for `ready`, answering pings on the way. Returns the video and audio ports.
    /// `watch_device`: ask for the receiver's heat badge (PROTOCOL.md 5).
    /// A receiver that has not been allowed this PC yet answers `not_allowed` while it asks its person: `start` goes
    /// again every 1.5 s for a minute, as the Mac app does; `waiting` is called once, when that begins.
    pub fn start(
        &mut self,
        video: Option<&control::Video>,
        audio: Option<&Value>,
        watch_device: bool,
        waiting: &mut dyn FnMut(),
    ) -> io::Result<Ready> {
        // The picture's colour, said rather than left to the TV to guess (PROTOCOL.md 4): SDR BT.709 from here.
        let start = crate::color::mirror_start(video, audio, &self.welcome, watch_device);
        self.start_with(&start, waiting)
    }

    /// `start` with a message made by the caller (a group's member: its role's streams and its `group` block).
    /// A receiver that refuses the sound's format (`{"t":"error","code":"codec","detail":"audio/…"}`) gets the same
    /// start again without sound, as luchd does: the picture goes on, silent, and `audio_port` is 0.
    pub fn start_with(&mut self, start: &Value, waiting: &mut dyn FnMut()) -> io::Result<Ready> {
        let until = std::time::Instant::now() + ALLOW_WAIT;
        let mut told = false;
        let mut start = std::borrow::Cow::Borrowed(start);
        let mut silent = false;
        loop {
            self.send(&start)?;
            let answer = loop {
                let v = self
                    .rd
                    .next(Some(ANSWER))?
                    .ok_or_else(|| bad("closed before ready".into()))?;
                match v["t"].as_str() {
                    Some("ready") | Some("stop") => break v,
                    // Not a refusal of another request on this connection (a `media_cmd`, PROTOCOL.md 4o).
                    Some("error") if refuses(&v, "start") => break v,
                    Some("ping") => self.send(&json!({"t": "pong", "n": v["n"]}))?,
                    _ => {}
                }
            };
            if answer["t"] == "ready" {
                let (video_port, audio_port) = control::ready_ports(&answer)
                    .ok_or_else(|| bad(format!("bad ready: {answer}")))?;
                return Ok(Ready {
                    video_port,
                    audio_port: if silent { 0 } else { audio_port },
                    key: media_key(&answer).map_err(bad)?,
                });
            }
            if sound_refused(&answer) && start.get("video").is_some() && !silent {
                eprintln!(
                    "[luch-win] the receiver does not play the sound format {}: showing without sound",
                    answer["detail"].as_str().unwrap_or("?")
                );
                start.to_mut().as_object_mut().map(|o| o.remove("audio"));
                silent = true;
                continue;
            }
            let detail = answer["detail"].as_str().unwrap_or("");
            if answer["code"] != "not_allowed" || detail.contains("refused") {
                return Err(bad(format!("receiver: {answer}")));
            }
            if std::time::Instant::now() > until {
                return Err(bad(pair::NOBODY_ALLOWED.into()));
            }
            if !told {
                told = true;
                waiting();
            }
            std::thread::sleep(Duration::from_millis(1500));
        }
    }

    /// From here on a thread reads the channel: `keyframe` asks the pipeline for an IDR, `stop`, `bye` or the end
    /// of the connection stop it, anything else goes to `other` (the remote's `media_key`). The returned stream
    /// writes (stats, `now_playing`, `stop` from our side).
    pub fn follow(
        self,
        signals: Arc<Signals>,
        mut other: impl FnMut(&Value) + Send + 'static,
    ) -> io::Result<Stream> {
        let Channel {
            mut rd,
            wr,
            busy,
            key,
            ..
        } = self;
        let pong = wr.clone();
        std::thread::spawn(move || {
            let _busy = busy;
            while let Ok(Some(v)) = rd.next(None) {
                match v["t"].as_str() {
                    Some("keyframe") => signals.want_idr.store(true, Ordering::Relaxed),
                    Some("stop") | Some("bye") => {
                        if let Some(r) = v["reason"].as_str() {
                            *signals.stop_reason.lock().unwrap() = Some(r.to_string());
                        }
                        // Who stopped it from another device (PROTOCOL.md 4o), for the end to name them.
                        if v["reason"] == "stopped_elsewhere" {
                            *signals.stopped_by.lock().unwrap() =
                                Some(crate::show::who_stopped(&v));
                        }
                        break;
                    }
                    Some("ping") => {
                        let _ = pong.write_line(&json!({"t": "pong", "n": v["n"]}));
                    }
                    _ => {
                        crate::show::session_heard(&key, &v);
                        other(&v)
                    }
                }
            }
            signals.stop.store(true, Ordering::Relaxed);
        });
        Ok(wr)
    }
}

/// One command to a TV outside a session (PROTOCOL.md 4c, 4e: `volume`, `sleep`): connected as for mirroring (paired,
/// TLS), the message sent, the first answer of a type in `answers` (or an `error`) returned, then bye.
pub fn command(
    target: &Target,
    local: Option<IpAddr>,
    id: &str,
    name: &str,
    msg: &Value,
    answers: &[&str],
    ui: &mut dyn PairUi,
) -> io::Result<Value> {
    let mut ch = Channel::connect(target, local, id, name, &[], Unpaired::Pair, ui)?;
    ch.send(msg)?;
    let until = Instant::now() + ANSWER;
    loop {
        let left = until
            .checked_duration_since(Instant::now())
            .ok_or_else(timed_out)?;
        let v = ch
            .recv(left)?
            .ok_or_else(|| bad("the receiver closed the connection".into()))?;
        let t = v["t"].as_str().unwrap_or("");
        if t == "error" && v["for"] == msg["t"] {
            let _ = ch.send(&json!({"t": "bye"}));
            return Err(bad(v["detail"]
                .as_str()
                .or(v["code"].as_str())
                .unwrap_or("refused")
                .to_string()));
        }
        if answers.contains(&t) {
            let _ = ch.send(&json!({"t": "bye"}));
            return Ok(v);
        }
    }
}

/// Whether `v` is an error that refuses `request` (`start`, `media`…): one for it, or for nothing named (older
/// receivers). One for another request on the same connection (a `media_cmd` of PROTOCOL.md 4o, a `volume`) is not
/// its answer.
pub fn refuses(v: &Value, request: &str) -> bool {
    v["t"] == "error" && (v["for"].is_null() || v["for"] == request)
}

/// A session's `want` with `show` added when it shows something (a screen, sound, media, photos, a document): the TV
/// then pushes `show_state` on it (PROTOCOL.md 4o), which keeps the tray's line of what it shows current. An errand's
/// (reports, a log, a command) stays as it is: it is let in quietly.
pub fn with_show<'a>(want: &[&'a str]) -> Vec<&'a str> {
    let mut w = want.to_vec();
    let shows = want
        .iter()
        .any(|x| matches!(*x, "mirror" | "audio" | "media" | "photo" | "doc"));
    if shows && !w.contains(&"show") {
        w.push("show");
    }
    w
}

/// `hello` on the plain port at `to`, and its first answer, all within `within`: what `open_pinned` does, without TLS,
/// for luch-parity's fake receiver (which has none). A TimedOut error when the time ran out.
pub fn open_plain(
    to: SocketAddr,
    local: Option<IpAddr>,
    hello: &Value,
    within: Duration,
) -> io::Result<(Stream, Reader, Value)> {
    let until = Instant::now() + within;
    let s = tcp_within(to, local, within)?;
    let wr = Stream::Plain(Arc::new(s));
    let mut rd = Reader::new(wr.clone());
    wr.write_line(hello)?;
    let left = until
        .checked_duration_since(Instant::now())
        .filter(|d| !d.is_zero())
        .ok_or_else(timed_out)?;
    let first = rd
        .next(Some(left))?
        .ok_or_else(|| bad("the receiver closed the connection".into()))?;
    Ok((wr, rd, first))
}

/// TLS over `sock` with this PC's certificate (`me`) to a device whose certificate must be `pin`, within `within`:
/// another one fails the handshake with `pair::PIN_MISMATCH`, before anything is said.
pub fn tls_pinned(
    sock: TcpStream,
    me: &pair::Identity,
    pin: pair::Fingerprint,
    within: Duration,
) -> io::Result<(Stream, Reader)> {
    let until = Instant::now() + within;
    let left = || {
        until
            .checked_duration_since(Instant::now())
            .filter(|d| !d.is_zero())
            .ok_or_else(timed_out)
    };
    let (config, _) = me.config(Some(pin))?;
    let server = rustls::pki_types::ServerName::try_from("luch-receiver")
        .map_err(io::Error::other)?
        .to_owned();
    let conn = rustls::ClientConnection::new(config, server).map_err(io::Error::other)?;
    let mut tls = rustls::StreamOwned::new(conn, sock);
    while tls.conn.is_handshaking() {
        tls.sock.set_read_timeout(Some(left()?))?;
        tls.sock.set_write_timeout(Some(left()?))?;
        tls.conn.complete_io(&mut tls.sock).map_err(|e| {
            if matches!(
                e.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
            ) {
                timed_out()
            } else {
                e
            }
        })?;
    }
    tls.sock.set_write_timeout(Some(left()?))?;
    let wr = Stream::tls(Box::new(tls))?;
    let rd = Reader::new(wr.clone());
    Ok((wr, rd))
}

/// A connection over TLS to a receiver paired with this PC (`me`, and its pin `pin`) at its TLS address `tls_to`,
/// `hello` said (as version 1), and its first answer, all within `within`: the short query of a paired TV
/// (PROTOCOL.md 4e, 4o) and a show's control. Nothing is paired here: another certificate fails the handshake with
/// `pair::PIN_MISMATCH`, and a TV that asks to pair answers `pair`. A TimedOut error when the time ran out.
pub fn open_pinned(
    tls_to: SocketAddr,
    local: Option<IpAddr>,
    me: &pair::Identity,
    pin: pair::Fingerprint,
    hello: &Value,
    within: Duration,
) -> io::Result<(Stream, Reader, Value)> {
    let until = Instant::now() + within;
    let left = || {
        until
            .checked_duration_since(Instant::now())
            .filter(|d| !d.is_zero())
            .ok_or_else(timed_out)
    };
    let sock = tcp_within(tls_to, local, within)?;
    let (wr, mut rd) = tls_pinned(sock, me, pin, left()?)?;
    let mut hello = hello.clone();
    hello["v"] = json!(VERSION_TLS);
    wr.write_line(&hello)?;
    let first = rd
        .next(Some(left()?))?
        .ok_or_else(|| bad("the receiver closed the connection".into()))?;
    Ok((wr, rd, first))
}

/// `{"t":"error","code":"codec","detail":"audio/…"}`: the receiver refuses the sound, not the show.
fn sound_refused(v: &Value) -> bool {
    v["t"] == "error"
        && v["code"] == "codec"
        && v["detail"]
            .as_str()
            .is_some_and(|d| d.starts_with("audio/"))
}

/// What `start` got: the ports, and the session's media key over TLS (every frame is sealed with it).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ready {
    pub video_port: u16,
    pub audio_port: u16,
    pub key: Option<Vec<u8>>,
}

/// The media key of a `ready` (PROTOCOL.md 4): AES-128-GCM, 16 bytes in base64; none on a plain connection.
pub fn media_key(ready: &Value) -> Result<Option<Vec<u8>>, String> {
    use base64::Engine;
    match (ready["crypt"].as_str(), ready["key"].as_str()) {
        (None, _) => Ok(None),
        (Some("aes-128-gcm"), Some(k)) => base64::engine::general_purpose::STANDARD
            .decode(k)
            .ok()
            .filter(|k| k.len() == 16)
            .map(Some)
            .ok_or_else(|| format!("bad media key in {ready}")),
        (Some(other), _) => Err(format!(
            "the receiver wants media sealed with {other}, unknown here"
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};
    use std::net::TcpListener;

    /// LUCH-G: nothing listens on the TV's port (Luch not open on it). The person is told the TV does not answer,
    /// and it is no error report.
    #[test]
    fn a_refused_connection_is_the_tv_not_answering() {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let to = l.local_addr().unwrap();
        drop(l);
        let e = match Channel::open(to, None, "id", "PC", &["mirror"]) {
            Err(e) => e,
            Ok(_) => panic!("connected to a closed port"),
        };
        assert_eq!(e.kind(), io::ErrorKind::ConnectionRefused);
        let said = format!("control channel: {e}");
        assert!(said.contains("does not answer"), "{said}");
        assert!(crate::pair::persons_answer(&said), "{said}");
    }

    /// LUCH-?: a TV that is off or gone answers nothing: the connection times out, or the network says the host or
    /// the network cannot be reached. Worded as the TV not answering, and no error report; Windows says these in the
    /// PC's language, so its codes count too (WSAETIMEDOUT, WSAEHOSTUNREACH, WSAENETUNREACH).
    #[test]
    fn a_connection_that_times_out_or_finds_no_way_is_the_tv_not_answering() {
        for kind in [
            io::ErrorKind::TimedOut,
            io::ErrorKind::HostUnreachable,
            io::ErrorKind::NetworkUnreachable,
            io::ErrorKind::ConnectionRefused,
        ] {
            let said = format!("control channel: {}", not_answering(io::Error::from(kind)));
            assert!(said.contains(pair::NOT_ANSWERING), "{kind:?}: {said}");
            assert!(crate::pair::persons_answer(&said), "{said}");
        }
        for code in [10060, 10065, 10051, 10061] {
            let e = not_answering(io::Error::from_raw_os_error(code));
            assert!(e.to_string().contains(pair::NOT_ANSWERING), "{code}: {e}");
            // Worded elsewhere (another connection than control.rs's): known by its code.
            let raw = format!("cast: {}", io::Error::from_raw_os_error(code));
            if cfg!(windows) {
                assert!(crate::pair::persons_answer(&raw), "{raw}");
            }
            assert!(
                crate::pair::persons_answer(&format!("x: Ошибка (os error {code})")),
                "{code}"
            );
        }
        // Anything else is left as it is, and reported.
        let e = not_answering(io::Error::from(io::ErrorKind::PermissionDenied));
        assert!(!e.to_string().contains(pair::NOT_ANSWERING));
        assert!(!crate::pair::persons_answer(&format!(
            "control channel: {e}"
        )));
    }

    /// A receiver that speaks just enough of the protocol: `on_start` is what it says to `start`.
    fn receiver(on_start: Vec<Value>) -> (SocketAddr, std::thread::JoinHandle<Vec<Value>>) {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        let h = std::thread::spawn(move || {
            let (s, _) = l.accept().unwrap();
            let mut rd = BufReader::new(s.try_clone().unwrap());
            let mut wr = s;
            let mut got = Vec::new();
            let mut say = |v: Value| wr.write_all(control::line(&v).as_bytes()).unwrap();
            let mut line = String::new();
            while rd.read_line(&mut line).unwrap_or(0) > 0 {
                let v: Value = serde_json::from_str(&line).unwrap();
                line.clear();
                match v["t"].as_str() {
                    Some("hello") => say(json!({"t": "welcome", "v": 0, "decoders": ["video/avc"],
                        "bench": {"prefer": "video/avc"}})),
                    Some("start") => on_start.iter().cloned().for_each(&mut say),
                    _ => {}
                }
                got.push(v);
                if got.len() == 4 {
                    break;
                }
            }
            got
        });
        (addr, h)
    }

    fn video() -> control::Video {
        control::Video {
            codec: "video/avc",
            width: 1920,
            height: 1080,
            fps: 60,
        }
    }

    #[test]
    fn hello_start_ready_then_keyframe_and_stop() {
        let (addr, rx) = receiver(vec![
            json!({"t": "ping", "n": 1}),
            json!({"t": "ready", "video_port": 47802, "audio_port": 47803}),
            json!({"t": "keyframe"}),
            json!({"t": "ping", "n": 2}),
            json!({"t": "stop", "by": "receiver", "reason": "back"}),
        ]);
        let mut ch = Channel::open(
            addr,
            Some(std::net::Ipv4Addr::LOCALHOST.into()),
            "id-1",
            "Linux Laptop",
            &["mirror"],
        )
        .unwrap();
        assert_eq!(
            luch_proto::session::choose_codec(&ch.welcome, ""),
            "video/avc"
        );
        assert_eq!(
            ch.start(Some(&video()), None, false, &mut || {}).unwrap(),
            Ready {
                video_port: 47802,
                audio_port: 47803,
                key: None
            }
        );
        let signals = Arc::new(Signals::default());
        let _wr = ch.follow(signals.clone(), |_| {}).unwrap();
        let got = rx.join().unwrap();
        for _ in 0..200 {
            if signals.stop.load(Ordering::Relaxed) {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(signals.want_idr.load(Ordering::Relaxed));
        assert!(signals.stop.load(Ordering::Relaxed));
        // The TV's reason stays for the end to be told in (screen_not_shown: nobody opened the show).
        assert_eq!(signals.stop_reason.lock().unwrap().as_deref(), Some("back"));
        let kinds: Vec<_> = got.iter().map(|v| v["t"].as_str().unwrap()).collect();
        assert_eq!(kinds, ["hello", "start", "pong", "pong"]);
        assert_eq!(got[0]["name"], "Linux Laptop");
        assert_eq!(got[1]["video"]["fps"], 60);
        assert_eq!(
            got[1]["video"]["color"],
            json!({"primaries": "bt709", "transfer": "bt709", "matrix": "bt709", "range": "limited", "bits": 8}),
            "the picture's colour said: SDR BT.709, limited range"
        );
        assert!(
            got[1].get("watch_device").is_none(),
            "off: as an older sender"
        );
        assert_eq!(got[3]["n"], 2, "the follower answers pings too");
    }

    /// A session's hello wants `show` too (PROTOCOL.md 4o): the TV pushes what it shows on it. Its start is answered
    /// by its ready, not by another request's refusal on the same connection (a `media_cmd`), nor a show_state; and
    /// another device's stop of the show leaves who it was for the end to say.
    #[test]
    fn a_session_hears_the_show_and_its_start_is_not_answered_by_another_refusal() {
        let (addr, rx) = receiver(vec![
            json!({"t": "show_state", "show": {"kind": "mirror"}}),
            json!({"t": "error", "code": "cannot", "for": "media_cmd"}),
            json!({"t": "ping", "n": 1}),
            json!({"t": "ready", "video_port": 47802, "audio_port": 47803}),
            json!({"t": "ping", "n": 2}),
            json!({"t": "stop", "by": "receiver", "reason": "stopped_elsewhere", "who": "Tom's\nPhone"}),
        ]);
        let mut ch =
            Channel::open(addr, None, "id-1", "Windows PC", &["mirror", "reports"]).unwrap();
        assert_eq!(
            ch.start(Some(&video()), None, false, &mut || {})
                .unwrap()
                .video_port,
            47802
        );
        let signals = Arc::new(Signals::default());
        let _wr = ch.follow(signals.clone(), |_| {}).unwrap();
        let got = rx.join().unwrap();
        for _ in 0..200 {
            if signals.stop.load(Ordering::Relaxed) {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(got[0]["want"], json!(["mirror", "reports", "show"]));
        assert_eq!(
            signals.stop_reason.lock().unwrap().as_deref(),
            Some("stopped_elsewhere")
        );
        assert_eq!(
            signals.stopped_by.lock().unwrap().as_deref(),
            Some("Tom's Phone")
        );
    }

    #[test]
    fn only_a_show_wants_show_and_only_its_own_error_answers_a_request() {
        assert_eq!(with_show(&["media", "photo"]), ["media", "photo", "show"]);
        assert_eq!(with_show(&["audio"]), ["audio", "show"]);
        assert_eq!(with_show(&["reports"]), ["reports"]);
        assert_eq!(with_show(&[]), Vec::<&str>::new());
        assert!(refuses(&json!({"t": "error", "code": "busy"}), "start"));
        assert!(refuses(&json!({"t": "error", "for": "start"}), "start"));
        assert!(!refuses(
            &json!({"t": "error", "for": "media_cmd"}),
            "start"
        ));
        assert!(!refuses(&json!({"t": "ready"}), "start"));
    }

    /// Not allowed yet: `start` goes again until the person presses Allow, and says once that it waits.
    #[test]
    fn start_waits_for_allow_on_the_tv() {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        let tv = std::thread::spawn(move || {
            let (s, _) = l.accept().unwrap();
            let mut rd = BufReader::new(s.try_clone().unwrap());
            let mut wr = s;
            let (mut line, mut starts) = (String::new(), 0);
            while rd.read_line(&mut line).unwrap_or(0) > 0 {
                let v: Value = serde_json::from_str(&line).unwrap();
                line.clear();
                let answer = match v["t"].as_str() {
                    Some("hello") => json!({"t": "welcome", "v": 0, "decoders": ["video/avc"]}),
                    Some("start") if starts < 2 => {
                        starts += 1;
                        json!({"t": "error", "code": "not_allowed", "detail": "allow it on the TV first"})
                    }
                    Some("start") => {
                        json!({"t": "ready", "video_port": 47802, "audio_port": 47803})
                    }
                    _ => continue,
                };
                wr.write_all(control::line(&answer).as_bytes()).unwrap();
            }
            starts
        });
        let mut ch = Channel::open(addr, None, "id-1", "Windows PC", &["mirror"]).unwrap();
        let mut told = 0;
        assert_eq!(
            ch.start(Some(&video()), None, false, &mut || told += 1)
                .unwrap(),
            Ready {
                video_port: 47802,
                audio_port: 47803,
                key: None
            }
        );
        assert_eq!(told, 1);
        drop(ch);
        assert_eq!(tv.join().unwrap(), 2);
    }

    /// A receiver that does not play the sound's format: the start goes again without sound and the picture goes
    /// on; a sound-only start has nothing left to show, so its refusal stands.
    #[test]
    fn a_refused_sound_format_starts_the_picture_without_sound() {
        let refusal = json!({"t": "error", "code": "codec", "for": "start", "detail": "audio/pcm"});
        let (addr, rx) = receiver(vec![refusal.clone()]);
        let mut ch = Channel::open(addr, None, "id-1", "Windows PC", &["mirror"]).unwrap();
        let sound = json!({"codec": "audio/pcm", "rate": 48000, "channels": 2, "frame_ms": 5});
        // This receiver refuses every start: the one without sound too, and that refusal stands.
        let r = ch.start(Some(&video()), Some(&sound), false, &mut || {});
        assert!(r.is_err());
        drop(ch);
        let got = rx.join().unwrap();
        let starts: Vec<_> = got.iter().filter(|v| v["t"] == "start").collect();
        assert_eq!(starts.len(), 2);
        assert_eq!(starts[0]["audio"]["codec"], "audio/pcm");
        assert!(starts[1].get("audio").is_none() && starts[1]["video"]["fps"] == 60);

        let (addr, rx) = receiver(vec![refusal]);
        let mut ch = Channel::open(addr, None, "id-1", "Windows PC", &["mirror"]).unwrap();
        assert!(ch.start(None, Some(&sound), false, &mut || {}).is_err());
        drop(ch);
        let starts = rx
            .join()
            .unwrap()
            .iter()
            .filter(|v| v["t"] == "start")
            .count();
        assert_eq!(starts, 1, "sound only: nothing to show without it");
    }

    /// Refused with sound, ready without: the picture's port, and no sound port even if the receiver gave one.
    #[test]
    fn the_retry_without_sound_gets_ready() {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        let tv = std::thread::spawn(move || {
            let (s, _) = l.accept().unwrap();
            let mut rd = BufReader::new(s.try_clone().unwrap());
            let mut wr = s;
            let mut line = String::new();
            while rd.read_line(&mut line).unwrap_or(0) > 0 {
                let v: Value = serde_json::from_str(&line).unwrap();
                line.clear();
                let answer = match v["t"].as_str() {
                    Some("hello") => json!({"t": "welcome", "v": 0, "decoders": ["video/avc"]}),
                    Some("start") if v.get("audio").is_some() => {
                        json!({"t": "error", "code": "codec", "for": "start", "detail": "audio/opus"})
                    }
                    Some("start") => {
                        json!({"t": "ready", "video_port": 47802, "audio_port": 47803})
                    }
                    _ => continue,
                };
                wr.write_all(control::line(&answer).as_bytes()).unwrap();
            }
        });
        let mut ch = Channel::open(addr, None, "id-1", "Windows PC", &["mirror"]).unwrap();
        let sound = json!({"codec": "audio/opus", "rate": 48000, "channels": 2, "frame_ms": 5});
        assert_eq!(
            ch.start(Some(&video()), Some(&sound), false, &mut || {})
                .unwrap(),
            Ready {
                video_port: 47802,
                audio_port: 0,
                key: None
            }
        );
        drop(ch);
        tv.join().unwrap();
    }

    struct Nobody;
    impl PairUi for Nobody {
        fn asking_on_tv(&mut self, _: &str) {}
        fn code(&mut self, _: &str, _: &dyn Fn() -> bool) -> Option<String> {
            None
        }
    }

    /// Typed one after another.
    struct Types(Vec<&'static str>);
    impl PairUi for Types {
        fn asking_on_tv(&mut self, _: &str) {}
        fn code(&mut self, _: &str, _: &dyn Fn() -> bool) -> Option<String> {
            (!self.0.is_empty()).then(|| self.0.remove(0).to_string())
        }
    }

    /// A connection to a TV that says nothing (its end kept), as the code window sees it.
    fn quiet_tv() -> (Stream, Reader, TcpStream) {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let me = TcpStream::connect(l.local_addr().unwrap()).unwrap();
        let (tv, _) = l.accept().unwrap();
        let s = Stream::Plain(Arc::new(me));
        (s.clone(), Reader::new(s), tv)
    }

    #[test]
    fn a_code_of_the_wrong_length_is_asked_for_again() {
        let (wr, mut rd, _tv) = quiet_tv();
        let mut ui = Types(vec!["12345", "123 456"]);
        assert_eq!(typed_code(&mut ui, "TV", &wr, &mut rd).unwrap(), b"123456");
        let mut ui = Types(vec!["1", "12", "123", "123456"]);
        let e = typed_code(&mut ui, "TV", &wr, &mut rd).unwrap_err();
        assert!(e.to_string().contains("6 digits"), "{e}");
        let e = typed_code(&mut Types(vec!["12"]), "TV", &wr, &mut rd).unwrap_err();
        assert!(e.to_string().contains("no code was typed"), "{e}");
    }

    /// Waits, as a window would, until the TV stops waiting.
    struct Waits(bool);
    impl PairUi for Waits {
        fn asking_on_tv(&mut self, _: &str) {}
        fn code(&mut self, _: &str, gone: &dyn Fn() -> bool) -> Option<String> {
            for _ in 0..300 {
                if gone() {
                    self.0 = true;
                    return None;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Some("000000".into())
        }
    }

    /// The TV gives up while the code is asked for: the question goes by itself, and the TV's reason is the error.
    #[test]
    fn the_code_window_goes_when_the_tv_gives_up() {
        let (wr, mut rd, mut tv) = quiet_tv();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            let refused = json!({"t": "pair_refused", "reason": "timeout"});
            tv.write_all(control::line(&refused).as_bytes()).unwrap();
            std::thread::sleep(Duration::from_secs(1));
        });
        let mut ui = Waits(false);
        let e = typed_code(&mut ui, "Living Room", &wr, &mut rd).unwrap_err();
        assert!(ui.0, "the window was told");
        assert_eq!(e.to_string(), "nobody answered on Living Room in time");
        // A TV that just goes is said so too.
        let (wr, mut rd, tv) = quiet_tv();
        drop(tv);
        let e = typed_code(&mut Waits(false), "TV", &wr, &mut rd).unwrap_err();
        assert!(e.to_string().contains("stopped waiting"), "{e}");
    }

    /// A TV that answers one command: volume with its new level, sleep with sleeping or an error.
    fn command_tv(answer: Value) -> (SocketAddr, std::thread::JoinHandle<Vec<Value>>) {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        let h = std::thread::spawn(move || {
            let (s, _) = l.accept().unwrap();
            let mut rd = BufReader::new(s.try_clone().unwrap());
            let mut wr = s;
            let mut got = Vec::new();
            let mut line = String::new();
            while rd.read_line(&mut line).unwrap_or(0) > 0 {
                let v: Value = serde_json::from_str(&line).unwrap();
                line.clear();
                let reply = match v["t"].as_str() {
                    Some("hello") => {
                        Some(json!({"t": "welcome", "v": 0, "id": "tv", "name": "TV"}))
                    }
                    Some("bye") => {
                        got.push(v);
                        break;
                    }
                    _ => Some(answer.clone()),
                };
                got.push(v);
                if let Some(r) = reply {
                    wr.write_all(control::line(&r).as_bytes()).unwrap();
                }
            }
            got
        });
        (addr, h)
    }

    fn plain(to: SocketAddr) -> Target {
        Target {
            to,
            tls_port: 0,
            id: "tv".into(),
            name: "TV".into(),
        }
    }

    #[test]
    fn a_command_gets_its_answer_and_says_bye() {
        let (addr, tv) = command_tv(json!({"t": "volume", "level": 35, "muted": false}));
        let v = command(
            &plain(addr),
            None,
            "pc",
            "PC",
            &json!({"t": "volume", "step": 1}),
            &["volume"],
            &mut Nobody,
        )
        .unwrap();
        assert_eq!(v["level"], 35);
        let got = tv.join().unwrap();
        let kinds: Vec<&str> = got.iter().map(|v| v["t"].as_str().unwrap()).collect();
        assert_eq!(kinds, ["hello", "volume", "bye"]);
        assert_eq!(got[1]["step"], 1);
    }

    #[test]
    fn a_refused_command_says_why() {
        let (addr, tv) = command_tv(
            json!({"t": "error", "code": "sleep_unavailable", "for": "sleep", "sleep": "off"}),
        );
        let e = command(
            &plain(addr),
            None,
            "pc",
            "PC",
            &json!({"t": "sleep"}),
            &["sleeping"],
            &mut Nobody,
        )
        .unwrap_err();
        assert!(e.to_string().contains("sleep_unavailable"), "{e}");
        tv.join().unwrap();
    }

    #[test]
    fn a_refused_start_is_an_error() {
        let (addr, rx) = receiver(vec![json!({"t": "error", "code": "start_failed"})]);
        let mut ch = Channel::open(addr, None, "id-1", "Linux Laptop", &["mirror"]).unwrap();
        let e = ch
            .start(Some(&video()), None, true, &mut || {})
            .unwrap_err();
        assert!(e.to_string().contains("start_failed"), "{e}");
        drop(ch);
        let got = rx.join().unwrap();
        assert_eq!(got.len(), 2);
        assert_eq!(got[1]["watch_device"], true);
    }
}
