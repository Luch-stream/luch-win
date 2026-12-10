//! The ask port (PROTOCOL.md 4n, 6d): a TLS port a paired TV connects to, announced as `ask=<port>` in this PC's
//! `_luchsrc._tcp` TXT (win/announce.rs). A TV's `screen_request` (4n) is answered by luch_proto::screen_ask from its
//! pin, the person's setting for that TV (screen-asks.json, as luchd keeps it) and the limits; a question goes to the
//! person through the [`Host`] and waits for them, the TV going or the minute; a yes starts the usual mirror. A TV's
//! `report_started` (6d): its person is making a problem report on the TV, and the person here is offered to add to
//! it (a notification that opens the report form joined to the TV's report id). It is taken only from the receiver
//! whose certificate is pinned under the message's id, once per report id, at most 5 per TV in 10 minutes
//! (luch_proto::report_files::Started); nothing is answered. A host that takes no screen requests has them answered
//! `no`, `unavailable`, and the TXT says `asks=report`. Any other first line is `error` `unknown`.
//!
//! TLS 1.2 or 1.3 with this PC's sender certificate (the one TVs pin when pairing) and the TV's own required. At most
//! 16 connections at once, 4 from one address, each with 5 s for the handshake and its line (64 KiB at most). Nothing
//! a TV that is not pinned says is logged or kept.

use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use luch_proto::msg::{Message, ReportStarted, ScreenRequest};
use luch_proto::report_files::{self as rules, Started};
/// The rule a TV's request is answered by (luch-parity's spec/screen_request.json drives it through here).
pub use luch_proto::screen_ask as rule;
use luch_proto::screen_ask::{Decision, Facts, History, Person, Setting};
use serde_json::{json, Value};

use crate::pair;

/// The port asked for first; any free one when it is taken.
pub const PORT: u16 = 47804;
/// The TLS handshake and the first line must come this fast.
pub const HELLO: Duration = Duration::from_secs(5);
/// The first line at most.
pub const LINE_MAX: usize = 64 * 1024;
/// Connections at once, in all and from one address: what a stranger on the LAN can hold open here.
pub const CONNS: usize = 16;
pub const CONNS_PER_ADDRESS: usize = 4;

/// How long the person is asked.
pub const ASK: Duration = Duration::from_secs(rule::ASK_S);

/// A question up: taken away when the TV goes or nobody answers in time.
#[derive(Default)]
pub struct Question {
    gone: Mutex<bool>,
    cv: Condvar,
}

impl Question {
    pub fn take_away(&self) {
        *self.gone.lock().unwrap_or_else(|e| e.into_inner()) = true;
        self.cv.notify_all();
    }

    pub fn taken(&self) -> bool {
        *self.gone.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Waits up to `d`; true when it was taken away.
    pub fn wait(&self, d: Duration) -> bool {
        let g = self.gone.lock().unwrap_or_else(|e| e.into_inner());
        *self
            .cv
            .wait_timeout_while(g, d, |gone| !*gone)
            .unwrap_or_else(|e| e.into_inner())
            .0
    }
}

/// What the ask port needs from the program: the offer to join a TV's report, and for a TV's request for the screen
/// (when it takes them) whether it shows there, the question to the person and the show itself.
pub trait Host: Send + Sync + 'static {
    /// The TV `tv` (its receiver id, `name` cleaned) is reporting a problem as `report`.
    fn report_started(&self, tv: &str, name: &str, report: &str);
    /// Whether a TV's request for the screen is taken (4n); else it is answered `unavailable`.
    fn takes_screen(&self) -> bool {
        false
    }
    /// This PC already shows its screen on the TV `tv`.
    fn showing(&self, _tv: &str) -> bool {
        false
    }
    /// Asks the person whether `name` may show this screen (`always`: with Allow always). Blocks until they answer, or
    /// returns soon after `q` is taken away (the TV went, or nobody answered in time: what it returns then is unused).
    fn ask(&self, _tv: &str, _name: &str, _always: bool, _q: &Question) -> Person {
        Person::Dismissed
    }
    /// Starts showing this screen on the TV, as Show Screen does, and says so while it shows.
    fn start(&self, _tv: &str, _name: &str) {}
}

/// The TXT of this PC's `_luchsrc._tcp` (PROTOCOL.md 1a): its id and name, and the ask port; `screen`: it takes a
/// TV's request for the screen too (no `asks`: both), else `asks=report` (a TV lists this PC for no request).
pub fn txt(id: &str, name: &str, port: u16, screen: bool) -> Vec<(&'static str, String)> {
    let mut t = vec![
        ("v", "0".into()),
        ("id", id.into()),
        ("name", name.into()),
        ("ask", port.to_string()),
    ];
    if !screen {
        t.push(("asks", "report".into()));
    }
    t
}

// ---------- the person's setting per TV ----------

/// screen-asks.json: receiver id -> {"setting": "first"|"ask"|"never", "always": bool, "fp": the pin Allow always was
/// given under}, as luchd keeps it.
fn settings(dir: &Path) -> HashMap<String, Value> {
    std::fs::read(dir.join("screen-asks.json"))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

/// Written whole under another name and renamed: a crash in between leaves the old settings, never none.
fn save(dir: &Path, all: &HashMap<String, Value>) -> io::Result<()> {
    let tmp = dir.join("screen-asks.json.new");
    std::fs::write(&tmp, serde_json::to_vec_pretty(all)?)?;
    std::fs::rename(tmp, dir.join("screen-asks.json"))
}

fn pin_of(dir: &Path, tv: &str) -> String {
    pair::pinned_fp(dir, tv)
        .map(|f| pair::hex(&f))
        .unwrap_or_default()
}

/// The setting for a TV and whether Allow always holds: chosen under the certificate it is paired with now.
pub fn setting(dir: &Path, tv: &str) -> (Setting, bool) {
    let all = settings(dir);
    let Some(v) = all.get(tv) else {
        return (Setting::First, false);
    };
    let pin = pin_of(dir, tv);
    (
        v["setting"]
            .as_str()
            .and_then(Setting::parse)
            .unwrap_or_default(),
        v["always"].as_bool().unwrap_or(false) && !pin.is_empty() && v["fp"] == pin.as_str(),
    )
}

/// One writer at a time: the tray's menu and a TV's connection may write together.
static WRITING: Mutex<()> = Mutex::new(());

pub fn set(dir: &Path, tv: &str, setting: Setting, always: bool) -> io::Result<()> {
    let _w = WRITING.lock().unwrap_or_else(|e| e.into_inner());
    let mut all = settings(dir);
    all.insert(
        tv.to_string(),
        json!({"setting": setting.as_str(), "always": always, "fp": pin_of(dir, tv)}),
    );
    save(dir, &all)
}

/// The person chose a setting in the menu: another one than before also forgets Allow always.
pub fn choose(dir: &Path, tv: &str, new: Setting) -> io::Result<()> {
    let _w = WRITING.lock().unwrap_or_else(|e| e.into_inner());
    let (old, always) = setting(dir, tv);
    let mut all = settings(dir);
    all.insert(
        tv.to_string(),
        json!({"setting": new.as_str(), "always": always && old == new, "fp": pin_of(dir, tv)}),
    );
    save(dir, &all)
}

/// Forgetting a TV's pairing forgets its setting.
pub fn forget(dir: &Path, tv: &str) -> io::Result<()> {
    let _w = WRITING.lock().unwrap_or_else(|e| e.into_inner());
    let mut all = settings(dir);
    if all.remove(tv).is_some() {
        save(dir, &all)?;
    }
    Ok(())
}

/// Whether a character is kept in a name shown: no control characters, no bidi controls that would turn the line
/// around.
fn shown(c: char) -> bool {
    !c.is_control()
        && !matches!(c, '\u{061C}' | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}')
}

/// A TV's name as it may be shown: one line, at most 200 characters, no control or bidi characters.
pub fn clean_name(name: &str) -> String {
    let one: String = name
        .chars()
        .map(|c| if c.is_whitespace() { ' ' } else { c })
        .filter(|c| shown(*c))
        .collect();
    let one: String = one
        .split(' ')
        .filter(|w| !w.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(200)
        .collect();
    if one.is_empty() {
        "A TV".into()
    } else {
        one
    }
}

/// Whether a TV's `report_started` is shown (spec/report_started.json): luch-proto's rule.
pub fn started(paired: bool, seen: bool, earlier: &[u64]) -> bool {
    rules::started(paired, seen, earlier)
}

/// The port's state, shared by all connections.
pub struct Asks {
    /// Where the pins are (paired.json).
    dir: PathBuf,
    config: Arc<rustls::ServerConfig>,
    host: Arc<dyn Host>,
    started: Mutex<Started>,
    /// Open connections by address (addr::peer_key: a global IPv6 TV by its /64).
    open: Mutex<HashMap<String, usize>>,
    hello: Duration,
    /// This PC's name, in the words a TV shows with a refusal.
    me: String,
    /// Every TV's questions and Denies, and whether a question is up (one at a time for all TVs).
    limits: Mutex<(History, bool)>,
    /// How long the person is asked.
    ask_for: Duration,
}

/// Lets the one question go when its connection ends, however it ends.
struct Asking<'a>(&'a Mutex<(History, bool)>);

impl Drop for Asking<'_> {
    fn drop(&mut self) {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).1 = false;
    }
}

/// One connection counted while it lasts.
struct Open<'a>(&'a Mutex<HashMap<String, usize>>, String);

impl Drop for Open<'_> {
    fn drop(&mut self) {
        let mut m = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(n) = m.get_mut(&self.1) {
            *n -= 1;
            if *n == 0 {
                m.remove(&self.1);
            }
        }
    }
}

/// Wall-clock seconds: the pace's window goes on while the PC sleeps.
fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

type Tls = rustls::StreamOwned<rustls::ServerConnection, TcpStream>;

/// One line to the TV.
fn send(tls: &mut Tls, v: &Value) -> io::Result<()> {
    tls.sock.set_write_timeout(Some(Duration::from_secs(5)))?;
    tls.write_all(format!("{v}\n").as_bytes())?;
    tls.flush()
}

fn close(mut tls: Tls) {
    tls.conn.send_close_notify();
    let _ = tls.conn.complete_io(&mut tls.sock);
}

impl Asks {
    /// The port with this PC's sender identity (`ident`) and the pins in `dir`; `me`: this PC's name.
    pub fn new(
        dir: PathBuf,
        ident: &pair::Identity,
        host: Arc<dyn Host>,
        me: String,
    ) -> io::Result<Arc<Self>> {
        Ok(Arc::new(Asks {
            dir,
            config: ident.server_config()?,
            host,
            started: Mutex::default(),
            open: Mutex::default(),
            hello: HELLO,
            me,
            limits: Mutex::new((History::default(), false)),
            ask_for: ASK,
        }))
    }

    /// [`PORT`] on every interface, IPv4 and IPv6 (PROTOCOL.md 4n: one dual-stack socket), else any free one.
    pub fn bind() -> io::Result<TcpListener> {
        crate::addr::listen_any(PORT).or_else(|_| crate::addr::listen_any(0))
    }

    /// Takes TVs' connections on `listener` for as long as the program runs, each on a thread of its own.
    pub fn serve(self: Arc<Self>, listener: TcpListener) {
        for s in listener.incoming() {
            let Ok(s) = s else {
                std::thread::sleep(Duration::from_millis(100));
                continue;
            };
            let Ok(from) = s.peer_addr() else { continue };
            let from = crate::addr::canonical_sock(from);
            // A global IPv6 TV counts by its /64 (PROTOCOL.md 2, 4n): it changes addresses within it.
            let key = crate::addr::peer_key(from.ip());
            {
                let mut m = self.open.lock().unwrap_or_else(|e| e.into_inner());
                let all: usize = m.values().sum();
                let here = m.entry(key.clone()).or_default();
                if all >= CONNS || *here >= CONNS_PER_ADDRESS {
                    if *here == 0 {
                        m.remove(&key);
                    }
                    continue; // dropped: closed at once
                }
                *here += 1;
            }
            let me = self.clone();
            std::thread::spawn(move || {
                let _open = Open(&me.open, key);
                let _ = me.one(s, from);
            });
        }
    }

    /// One TV's connection: the handshake and the first line within the deadline, then what it says is done.
    fn one(&self, mut s: TcpStream, _from: SocketAddr) -> io::Result<()> {
        let until = Instant::now() + self.hello;
        let left = || {
            let l = until.saturating_duration_since(Instant::now());
            if l.is_zero() {
                Err(io::Error::new(io::ErrorKind::TimedOut, "too slow"))
            } else {
                Ok(l)
            }
        };
        let _ = s.set_nodelay(true);
        // The handshake and the line within one deadline however slowly their bytes come (each read's timeout alone
        // lets a TV sending a byte at a time hold its place): a watchdog shuts the socket at the deadline unless the
        // line is in by then.
        let (in_time, deadline) = std::sync::mpsc::channel::<()>();
        let dog = s.try_clone()?;
        let hello = self.hello;
        std::thread::spawn(move || {
            if let Err(std::sync::mpsc::RecvTimeoutError::Timeout) = deadline.recv_timeout(hello) {
                let _ = dog.shutdown(std::net::Shutdown::Both);
            }
        });
        let mut conn =
            rustls::ServerConnection::new(self.config.clone()).map_err(io::Error::other)?;
        while conn.is_handshaking() {
            s.set_read_timeout(Some(left()?))?;
            s.set_write_timeout(Some(left()?))?;
            conn.complete_io(&mut s)?;
        }
        let fp = conn
            .peer_certificates()
            .and_then(|c| c.first())
            .map(|c| pair::fingerprint(c))
            .ok_or_else(|| io::Error::new(io::ErrorKind::PermissionDenied, "no certificate"))?;
        let mut tls = rustls::StreamOwned::new(conn, s);
        let mut line = Vec::new();
        let mut buf = [0u8; 4096];
        loop {
            if let Some(i) = line.iter().position(|&b| b == b'\n') {
                line.truncate(i);
                break;
            }
            if line.len() > LINE_MAX {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "a line too long",
                ));
            }
            tls.sock.set_read_timeout(Some(left()?))?;
            match tls.read(&mut buf)? {
                0 => return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "closed")),
                n => line.extend(&buf[..n]),
            }
        }
        if line.len() > LINE_MAX {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "a line too long",
            ));
        }
        drop(in_time);
        let first: Value = serde_json::from_slice(&line).unwrap_or(Value::Null);
        let answer = if first["t"] == ReportStarted::T {
            self.report_started(&fp, &ReportStarted::read(&first));
            // Nothing is answered: the TV is told nothing of what this PC does with it.
            None
        } else if first["t"] == ScreenRequest::T {
            let req = ScreenRequest::read(&first);
            let paired = pair::pinned_fp(&self.dir, &req.id).as_ref() == Some(&fp);
            if self.host.takes_screen() {
                return self.screen_request(tls, &fp, paired, &req);
            }
            // As 4n says: not_paired unless the certificate is the one pinned under the request's id, which then
            // learns that this PC takes no requests for its screen.
            if paired {
                Some(
                    json!({"t": "screen_answer", "answer": "no", "reason": "unavailable",
                            "detail": "This computer does not show its screen when a TV asks"}),
                )
            } else {
                Some(
                    json!({"t": "screen_answer", "answer": "no", "reason": "not_paired",
                            "detail": "Not paired with this computer: show something on the TV from it once"}),
                )
            }
        } else {
            let mut e = json!({"t": "error", "code": "unknown"});
            // The schema's form only: anything else a stranger sent is not echoed.
            if let Some(t) = first["t"].as_str().filter(|t| {
                !t.is_empty()
                    && t.len() <= 64
                    && t.bytes().all(|b| b.is_ascii_lowercase() || b == b'_')
            }) {
                e["for"] = json!(t);
            }
            Some(e)
        };
        if let Some(a) = answer {
            send(&mut tls, &a)?;
        }
        close(tls);
        Ok(())
    }

    /// A TV's screen_request (4n), the line in; `paired`: its certificate is the one pinned under the request's id.
    fn screen_request(
        &self,
        mut tls: Tls,
        fp: &pair::Fingerprint,
        paired: bool,
        req: &ScreenRequest,
    ) -> io::Result<()> {
        // A TV that is not paired: not_paired, nobody asked, nothing kept.
        if !paired {
            let d = Decision::No {
                reason: "not_paired",
                retry_s: None,
            };
            send(
                &mut tls,
                &rule::answer_line(&d, self.detail(&d, "This TV").as_deref()),
            )?;
            close(tls);
            return Ok(());
        }
        let name = pair::pinned(&self.dir)
            .get(&req.id)
            .and_then(|v| v["name"].as_str().map(str::to_string))
            .filter(|n| !n.trim().is_empty())
            .unwrap_or_else(|| req.name.clone());
        let name = clean_name(&name);
        let (setting, always) = setting(&self.dir, &req.id);
        let showing = self.host.showing(&req.id);
        let key = pair::hex(fp);
        let decision = {
            let mut l = self.limits.lock().unwrap_or_else(|e| e.into_inner());
            let (asked, denied) = l.0.ages(&key, now());
            let d = rule::decide(&Facts {
                paired,
                setting,
                always,
                showing,
                asking_other: l.1,
                asked: &asked,
                denied: &denied,
            });
            if let Decision::Ask { .. } = d {
                l.1 = true;
                l.0.asked(&key, now());
            }
            d
        };
        crate::crash::private(&name);
        eprintln!(
            "[luch] {name} asks for this screen: {}",
            match &decision {
                Decision::Yes { .. } => "yes".to_string(),
                Decision::No { reason, .. } => format!("no ({reason})"),
                Decision::Ask { .. } => "asking".to_string(),
            }
        );
        let Decision::Ask { always: offer } = decision else {
            send(
                &mut tls,
                &rule::answer_line(&decision, self.detail(&decision, &name).as_deref()),
            )?;
            close(tls);
            if decision == (Decision::Yes { remembered: true }) {
                self.host.start(&req.id, &name);
            }
            return Ok(());
        };
        let _asking = Asking(&self.limits);
        send(&mut tls, &rule::answer_line(&decision, None))?;
        // The person on a thread of their own; here the TV is watched (anything more from it, or it going, withdraws
        // the request) and the minute.
        let q = Arc::new(Question::default());
        // However the wait ends (an error included), the question goes; after an answer it is gone already.
        struct TakeAway(Arc<Question>);
        impl Drop for TakeAway {
            fn drop(&mut self) {
                self.0.take_away();
            }
        }
        let _gone = TakeAway(q.clone());
        let (tx, rx) = std::sync::mpsc::channel();
        {
            let (host, q, tv, name) = (self.host.clone(), q.clone(), req.id.clone(), name.clone());
            std::thread::spawn(move || {
                let _ = tx.send(host.ask(&tv, &name, offer, &q));
            });
        }
        let until = Instant::now() + self.ask_for;
        let person = loop {
            if let Ok(p) = rx.try_recv() {
                break p;
            }
            if Instant::now() >= until {
                q.take_away();
                break Person::Timeout;
            }
            tls.sock
                .set_read_timeout(Some(Duration::from_millis(100)))?;
            let mut b = [0u8; 1];
            match tls.sock.peek(&mut b) {
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) => {}
                _ => {
                    q.take_away();
                    eprintln!("[luch] {name} withdrew its request");
                    return Ok(());
                }
            }
        };
        // Paired again with another key, or forgotten, while the question was up: the answer was for a pairing that
        // is gone; nothing is kept or shown.
        if pair::pinned_fp(&self.dir, &req.id).as_ref() != Some(fp) {
            drop(_asking);
            let d = Decision::No {
                reason: "not_paired",
                retry_s: None,
            };
            send(&mut tls, &rule::answer_line(&d, None))?;
            close(tls);
            return Ok(());
        }
        let after = rule::answered(setting, always, person);
        if after.always != always || after.setting != setting {
            let _ = set(&self.dir, &req.id, after.setting, after.always);
        }
        if after.strike {
            self.limits
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .0
                .denied(&key, now());
        }
        drop(_asking);
        send(
            &mut tls,
            &rule::answer_line(
                &after.decision,
                self.detail(&after.decision, &name).as_deref(),
            ),
        )?;
        close(tls);
        if let Decision::Yes { .. } = after.decision {
            self.host.start(&req.id, &name);
        }
        Ok(())
    }

    /// Words for the TV's person with a refusal.
    fn detail(&self, d: &Decision, tv: &str) -> Option<String> {
        let me = &self.me;
        let Decision::No { reason, .. } = d else {
            return None;
        };
        Some(match *reason {
            "not_paired" => format!(
                "{tv} is not paired with {me}: show something on it from {me} once, then ask again"
            ),
            "never" => format!("{me} is set to never show its screen on {tv}"),
            "denied" => format!("Denied on {me}"),
            "busy" => format!("{me} is answering another request"),
            "timeout" => format!("Nobody answered on {me}"),
            "dismissed" => format!("The question was closed on {me}"),
            _ => return None,
        })
    }

    /// A TV's report_started: shown only from the TV whose certificate is pinned under its id, once per report id and
    /// at most 5 per TV in 10 minutes; anything else leaves nothing behind and is not logged.
    fn report_started(&self, fp: &pair::Fingerprint, m: &ReportStarted) {
        let paired = rules::is_report_id(&m.report)
            && pair::pinned_fp(&self.dir, &m.id).as_ref() == Some(fp);
        let take = self.started.lock().unwrap_or_else(|e| e.into_inner()).take(
            &pair::hex(fp),
            &m.report,
            now(),
            paired,
        );
        if !take {
            return;
        }
        let name = pair::pinned(&self.dir)
            .get(&m.id)
            .and_then(|v| v["name"].as_str().map(str::to_string))
            .filter(|n| !n.trim().is_empty())
            .unwrap_or_else(|| m.name.clone());
        let name = clean_name(&name);
        eprintln!(
            "[luch] {name} is reporting a problem ({})",
            rules::number(&m.report)
        );
        self.host.report_started(&m.id, &name, &m.report);
    }
}

#[cfg(test)]
mod tests;
