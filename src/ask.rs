//! The ask port (PROTOCOL.md 4n, 6d): a TLS port a paired TV connects to, announced as `ask=<port>` with
//! `asks=report` in this PC's `_luchsrc._tcp` TXT (win/announce.rs). This PC takes only a TV's `report_started` there
//! (6d): its person is making a problem report on the TV, and the person here is offered to add to it (a
//! notification that opens the report form joined to the TV's report id). It is taken only from the receiver whose
//! certificate is pinned under the message's id, once per report id, at most 5 per TV in 10 minutes
//! (luch_proto::report_files::Started); nothing is answered. A `screen_request` is answered `no`, `unavailable` (this
//! PC does not show its screen on a TV's request), any other first line `error` `unknown`.
//!
//! TLS 1.2 or 1.3 with this PC's sender certificate (the one TVs pin when pairing) and the TV's own required. At most
//! 16 connections at once, 4 from one address, each with 5 s for the handshake and its line (64 KiB at most). Nothing
//! a TV that is not pinned says is logged or kept.

use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use luch_proto::msg::{Message, ReportStarted, ScreenRequest};
use luch_proto::report_files::{self as rules, Started};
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

/// What the ask port needs from the program: the offer to join a TV's report.
pub trait Host: Send + Sync + 'static {
    /// The TV `tv` (its receiver id, `name` cleaned) is reporting a problem as `report`.
    fn report_started(&self, tv: &str, name: &str, report: &str);
}

/// The TXT of this PC's `_luchsrc._tcp` (PROTOCOL.md 1a): its id and name, and the ask port, which takes reports only.
pub fn txt(id: &str, name: &str, port: u16) -> Vec<(&'static str, String)> {
    vec![
        ("v", "0".into()),
        ("id", id.into()),
        ("name", name.into()),
        ("ask", port.to_string()),
        ("asks", "report".into()),
    ]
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
    /// Open connections by address.
    open: Mutex<HashMap<IpAddr, usize>>,
    hello: Duration,
}

/// One connection counted while it lasts.
struct Open<'a>(&'a Mutex<HashMap<IpAddr, usize>>, IpAddr);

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

impl Asks {
    /// The port with this PC's sender identity (`ident`) and the pins in `dir`.
    pub fn new(dir: PathBuf, ident: &pair::Identity, host: Arc<dyn Host>) -> io::Result<Arc<Self>> {
        Ok(Arc::new(Asks {
            dir,
            config: ident.server_config()?,
            host,
            started: Mutex::default(),
            open: Mutex::default(),
            hello: HELLO,
        }))
    }

    /// [`PORT`] on every IPv4 interface, else any free one.
    pub fn bind() -> io::Result<TcpListener> {
        TcpListener::bind((Ipv4Addr::UNSPECIFIED, PORT))
            .or_else(|_| TcpListener::bind((Ipv4Addr::UNSPECIFIED, 0)))
    }

    /// Takes TVs' connections on `listener` for as long as the program runs, each on a thread of its own.
    pub fn serve(self: Arc<Self>, listener: TcpListener) {
        for s in listener.incoming() {
            let Ok(s) = s else {
                std::thread::sleep(Duration::from_millis(100));
                continue;
            };
            let Ok(from) = s.peer_addr() else { continue };
            {
                let mut m = self.open.lock().unwrap_or_else(|e| e.into_inner());
                let all: usize = m.values().sum();
                let here = m.entry(from.ip()).or_default();
                if all >= CONNS || *here >= CONNS_PER_ADDRESS {
                    if *here == 0 {
                        m.remove(&from.ip());
                    }
                    continue; // dropped: closed at once
                }
                *here += 1;
            }
            let me = self.clone();
            std::thread::spawn(move || {
                let _open = Open(&me.open, from.ip());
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
            // As 4n says: not_paired unless the certificate is the one pinned under the request's id, which then
            // learns that this PC takes no requests for its screen.
            let req = ScreenRequest::read(&first);
            if pair::pinned_fp(&self.dir, &req.id).as_ref() == Some(&fp) {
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
            tls.sock.set_write_timeout(Some(Duration::from_secs(5)))?;
            tls.write_all(format!("{a}\n").as_bytes())?;
            tls.flush()?;
        }
        tls.conn.send_close_notify();
        let _ = tls.conn.complete_io(&mut tls.sock);
        Ok(())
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
