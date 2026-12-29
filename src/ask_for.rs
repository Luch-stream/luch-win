//! This PC asking another device for its screen (PROTOCOL.md 4n): TLS to the device's ask port with this PC's
//! receiver certificate, the device's checked against the pin of its pairing as a sender, then `screen_request` and
//! its answers. The device decides; on yes it starts its usual mirror, which comes to the receiver as any other.

use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use luch_proto::msg::{Message, ScreenAnswer, ScreenRequest};
use serde_json::Value;

use crate::i18n;
use crate::lang::Lang;
use crate::mdns::Found;
use crate::{addr, control, pair};

const CONNECT: Duration = Duration::from_secs(4);
const HANDSHAKE: Duration = Duration::from_secs(8);
/// The question waits 60 s there; a little more here.
const ANSWER: Duration = Duration::from_secs(70);
/// After a yes the mirror comes within this.
const START: Duration = Duration::from_secs(20);

/// Where a request stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum State {
    Connecting,
    /// The device's person is asked.
    Asking,
    /// It said yes; its mirror is waited for.
    Yes,
    No {
        reason: String,
        retry_s: Option<u64>,
        detail: String,
    },
    /// No answer: the connection failed or broke.
    Failed(String),
    /// Its screen is here.
    Shown,
    /// It said yes, and no mirror came.
    NotStarted,
}

impl State {
    fn no(reason: &str) -> State {
        State::No {
            reason: reason.into(),
            retry_s: None,
            detail: String::new(),
        }
    }

    /// Nothing more comes after it.
    pub fn last(&self) -> bool {
        !matches!(self, State::Connecting | State::Asking | State::Yes)
    }

    /// The state in words, of the device `name`. A reason not known here is said by the device's own detail.
    pub fn words(&self, name: &str, lang: Lang) -> String {
        let n = [("name", name)];
        let (reason, retry_s, detail) = match self {
            State::Connecting => return i18n::tf(lang, "ask-for-connecting", &n),
            State::Asking => return i18n::tf(lang, "ask-for-waiting", &n),
            State::Yes => return i18n::tf(lang, "ask-for-starting", &n),
            State::Shown => return i18n::tf(lang, "ask-for-shown", &n),
            State::NotStarted => return i18n::tf(lang, "ask-for-not-started", &n),
            State::Failed(_) => return i18n::tf(lang, "ask-for-failed", &n),
            State::No {
                reason,
                retry_s,
                detail,
            } => (reason.as_str(), retry_s.filter(|s| *s > 0), detail),
        };
        let wait = retry_s.map(|s| {
            if s < 60 {
                i18n::tf(lang, "ask-for-seconds", &[("n", &s.to_string())])
            } else {
                i18n::tf(
                    lang,
                    "ask-for-minutes",
                    &[("n", &s.div_ceil(60).to_string())],
                )
            }
        });
        match (reason, wait) {
            ("denied", Some(w)) => i18n::tf(
                lang,
                "ask-for-denied-retry",
                &[("name", name), ("wait", &w)],
            ),
            ("denied", None) => i18n::tf(lang, "ask-for-denied", &n),
            ("busy", Some(w)) => {
                i18n::tf(lang, "ask-for-busy-retry", &[("name", name), ("wait", &w)])
            }
            ("busy", None) => i18n::tf(lang, "ask-for-busy", &n),
            ("never", _) => i18n::tf(lang, "ask-for-never", &n),
            ("not_paired", _) => i18n::tf(lang, "ask-for-not-paired", &n),
            ("timeout", _) => i18n::tf(lang, "ask-for-timeout", &n),
            ("dismissed", _) => i18n::tf(lang, "ask-for-dismissed", &n),
            (r, _) if r != "unavailable" && !detail.trim().is_empty() => {
                crate::ask::clean_name(detail)
            }
            _ => i18n::tf(lang, "ask-for-unavailable", &n),
        }
    }
}

/// A line of the device as a state; None for one that is no answer. An `error` (an older sender) is `unavailable`.
fn read(v: &Value) -> Option<State> {
    if v["t"] == "error" {
        return Some(State::no("unavailable"));
    }
    if v["t"] != ScreenAnswer::T {
        return None;
    }
    let a = ScreenAnswer::read(v);
    Some(match a.answer.as_str() {
        "asking" => State::Asking,
        "yes" => State::Yes,
        _ => State::No {
            reason: a.reason.unwrap_or_else(|| "unavailable".into()),
            retry_s: a.retry_s,
            detail: a.detail.unwrap_or_default(),
        },
    })
}

/// Asks `device` for its screen as the receiver `me` (its id and name), whose certificate and paired senders are in
/// `dir`; every state goes to `said`, until the last one. `came`: whether the device's screen is here. `stop`
/// withdraws the request: the connection closes, nothing more is said.
pub fn ask(
    dir: &Path,
    device: &Found,
    me: (&str, &str),
    came: &dyn Fn() -> bool,
    stop: &AtomicBool,
    said: &mut dyn FnMut(State),
) {
    ask_within(START, dir, device, me, came, stop, said)
}

fn ask_within(
    start: Duration,
    dir: &Path,
    device: &Found,
    me: (&str, &str),
    came: &dyn Fn() -> bool,
    stop: &AtomicBool,
    said: &mut dyn FnMut(State),
) {
    let answer = request(dir, device, me, stop, said).unwrap_or_else(|e| {
        if e.to_string().contains(pair::PIN_MISMATCH) {
            State::no("not_paired")
        } else {
            State::Failed(e.to_string())
        }
    });
    if stop.load(Ordering::Relaxed) {
        return;
    }
    let yes = answer == State::Yes;
    said(answer);
    if !yes {
        return;
    }
    let until = Instant::now() + start;
    while !came() {
        if stop.load(Ordering::Relaxed) {
            return;
        }
        if Instant::now() >= until {
            return said(State::NotStarted);
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    said(State::Shown);
}

/// The request up to its answer, a yes or a no.
fn request(
    dir: &Path,
    device: &Found,
    me: (&str, &str),
    stop: &AtomicBool,
    said: &mut dyn FnMut(State),
) -> io::Result<State> {
    let Some(pin) = pair::sender_fp(dir, &device.id) else {
        return Ok(State::no("not_paired"));
    };
    said(State::Connecting);
    let ident = pair::Identity::load_receiver(dir)?;
    // From the LAN address on the network the device was found on (PROTOCOL.md 2).
    let local = control::local_for_sock(device.to, None);
    let sock = addr::connect_ways(&device.ways, local, CONNECT)?;
    let (wr, mut rd) = control::tls_pinned(sock, &ident, pin, HANDSHAKE)?;
    let stopped = || io::Error::new(io::ErrorKind::Interrupted, "withdrawn");
    if stop.load(Ordering::Relaxed) {
        return Err(stopped());
    }
    let name: String = me.1.chars().take(200).collect();
    wr.write_line(
        &ScreenRequest {
            id: me.0.into(),
            name,
            app: Some(concat!("luch-win/", env!("CARGO_PKG_VERSION")).into()),
        }
        .to_value(),
    )?;
    let until = Instant::now() + ANSWER;
    loop {
        if stop.load(Ordering::Relaxed) {
            wr.shutdown();
            return Err(stopped());
        }
        match rd.next(Some(Duration::from_millis(200))) {
            Ok(Some(v)) => match read(&v) {
                Some(State::Asking) => said(State::Asking),
                Some(s) => return Ok(s),
                None => {}
            },
            Ok(None) => return Err(io::Error::other("closed without an answer")),
            Err(e) if e.kind() == io::ErrorKind::TimedOut && Instant::now() < until => {}
            Err(e) => return Err(e),
        }
    }
}

/// The device `who` names: its id or its name, else the only one with `who` in its name.
pub fn pick<'a>(list: &'a [Found], who: &str) -> Result<&'a Found, String> {
    let w = who.to_lowercase();
    if let Some(f) = list
        .iter()
        .find(|f| f.id == who || f.name.to_lowercase() == w)
    {
        return Ok(f);
    }
    let some: Vec<&Found> = list
        .iter()
        .filter(|f| f.name.to_lowercase().contains(&w))
        .collect();
    match some[..] {
        [one] => Ok(one),
        [] => Err(format!(
            "no device to ask named {who} (`luch-win ask` lists them)"
        )),
        _ => Err(format!(
            "{who} is several devices: {}",
            some.iter()
                .map(|f| f.name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        )),
    }
}

#[cfg(test)]
mod tests;
