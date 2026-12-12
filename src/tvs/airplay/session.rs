//! One AirPlay audio session: this computer's sound to one device, until stopped.
//!
//! **AirPlay 2** (a device whose features say it pairs the HomeKit way): `GET /info` for its status flags; a
//! pairing (pair-verify with a kept pairing; the code it shows when its flags say PIN, or "pair once" on another
//! maker's TV; its password; else transient pair-setup, then its code if refused); the
//! RTSP connection sealed from then on; `SETUP` of the session (our timing port, NTP timing); `RECORD`; `SETUP` of a
//! realtime stream (type 96, PCM 44100/16/2, the stream key `shk`, our control port), which answers the device's data
//! and control ports; then packets, syncs and `POST /feedback` every 2 s; `TEARDOWN` at the end. As OwnTone's
//! `airplay.c` does it (its start sequence: `/info`, pair, `SETUP` session, `RECORD`, `SETUP` stream, volume) with
//! pyatv's stream (`airplayv2.py`: `ct` 1, raw PCM, `audioFormat` 0x800).
//!
//! **The old way, keyed by FairPlay** (Apple's older AirPlay: an Apple TV 3, a projector's AirPlay receiver; no
//! HomeKit pairing, FairPlay SAP announced): `GET /info`, the raw pairing where it has one (hap.rs `raw`), FairPlay's
//! `/fp-setup` (fairplay.rs); the RTSP stays plain; `SETUP` of the session with our AES key wrapped in `ekey`, `eiv`
//! and `et` 32 at its root; `RECORD`; `SETUP` of a realtime stream (type 96, verbatim ALAC); packets whose whole
//! 16-byte blocks go under AES-128-CBC (doubletake's sender, UxPlay's receiver). A projector of this kind answered RAOP's
//! `SETUP` with nothing, so a device that mirrors this way gets its sound this way too.
//!
//! **AirPlay 1 (RAOP)**, for devices without it: `ANNOUNCE` of an SDP (L16 44100/2), `SETUP` with a `Transport`
//! header, `RECORD`, plain packets (pyatv `airplayv1.py`, `rtsp.py`); an AirPort's `auth-setup` with OwnTone's
//! public key and the "no encryption" flag; a password as an HTTP digest.
//!
//! Each sound frame is played at the moment it was heard here plus `delay`: the syncs tell the device which RTP time
//! plays at which moment of our clock, and the device keeps its clock to ours with timing requests. In an in-step
//! group (PROTOCOL.md 4k, `group.rs`) each chunk says the moment of its pts on our clock and the delay (the group's D
//! plus the device's offset): a change of it is a `FLUSH` with `RTP-Info` and a marked sync at once, so the device
//! drops what it holds and starts clean at the new time.

use std::{
    collections::VecDeque,
    net::{IpAddr, SocketAddr},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use serde_json::{json, Value};
use tokio::{
    io::AsyncReadExt,
    net::{TcpStream, UdpSocket},
    sync::{mpsc, oneshot},
};

use super::{
    fairplay, hap,
    plist::{self, Plist},
    rtp, rtsp, tlv,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Proto {
    AirPlay2,
    /// Apple's older AirPlay 2-like sessions, keyed by FairPlay (session.rs `legacy_link`).
    FairPlay,
    Raop,
}

impl Proto {
    pub fn as_str(self) -> &'static str {
        match self {
            Proto::AirPlay2 => "airplay2",
            Proto::FairPlay => "fairplay",
            Proto::Raop => "raop",
        }
    }
}

/// Status flags (`/info` statusFlags, TXT `flags`/`sf`), as OwnTone's `airplay_status_flags` lists them.
pub const SF_PIN: u64 = 1 << 3;
pub const SF_PASSWORD: u64 = 1 << 7;
pub const SF_ONE_TIME_PAIRING: u64 = 1 << 9;
pub const SF_BUSY: u64 = 1 << 17;

/// The device to play to and what its announcement said.
#[derive(Clone, Debug)]
pub struct Target {
    pub name: String,
    pub addr: SocketAddr,
    /// Our LAN address on its network (tvs::local_of): every socket of the session goes out from there (never
    /// through a VPN).
    pub local: Option<IpAddr>,
    pub proto: Proto,
    pub flags: u64,
    /// Its feature bits as announced (mod.rs `F_*`): what it plays, and how it pairs.
    pub features: u64,
    /// TXT `acl` 1: the Home app lets only the people of its home use it ("Allow Speaker & TV Access").
    pub home_only: bool,
    /// RAOP: `pw=true`.
    pub password: bool,
    /// RAOP: an AirPort that wants `auth-setup` before `ANNOUNCE`.
    pub auth_setup: bool,
    /// Who we say we are: a MAC-like id and a name.
    pub our_id: String,
    pub our_name: String,
}

/// What lets us in.
#[derive(Clone, Debug)]
pub enum Auth {
    None,
    /// A kept pairing (AirPlay 2): pair-verify.
    Paired(hap::Pairing),
    /// An AirPlay 1 device's password.
    Password(String),
}

#[derive(Clone, Debug)]
pub struct Options {
    /// How long after it was heard here each frame plays.
    pub delay: Duration,
    /// A volume to start at (0-100), else the device keeps its own.
    pub volume: Option<f64>,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            delay: Duration::from_millis(500),
            volume: None,
        }
    }
}

/// The step of HomeKit's pair-setup or pair-verify a pairing failed at, as every sender names it in its words and its
/// log (luch-parity pair_codes.json, its `pair_step` rows): the device's answer that said no, or never came.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    /// `/pair-pin-start`: the request to show a code.
    PinStart,
    /// Pair-setup M1/M2: the start (the TV's salt and key, or its backoff, busy, unavailable).
    M2,
    /// M3/M4: the code (wrong, or the TV's proof of it).
    M4,
    /// M5/M6: the identities (the TV's sealed one).
    M6,
    /// Pair-verify V1/V2: the TV proves it is the one paired with.
    V2,
    /// V3/V4: the TV takes our proof.
    V4,
}

impl Step {
    pub fn as_str(self) -> &'static str {
        match self {
            Step::PinStart => "pin-start",
            Step::M2 => "M2",
            Step::M4 => "M4",
            Step::M6 => "M6",
            Step::V2 => "V2",
            Step::V4 => "V4",
        }
    }
}

impl std::fmt::Display for Step {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Why a session could not start, as a person should hear it.
pub enum Fail {
    /// The device shows a code now; `PendingCode::finish` takes it.
    Code(Box<PendingCode>),
    /// It wants its AirPlay password (`pair` with it).
    Password,
    /// A kept pairing it no longer takes.
    Unpaired(String),
    /// It refuses new tries for this long after wrong codes (HomeKit's backoff): nothing is sent to it meanwhile. The
    /// step that said so, when one did (none for a lockout kept from before).
    Locked(Duration, Option<Step>),
    /// It is busy playing for another device (RTSP 453), at the pairing step named when it said so there. HomeKit's
    /// error 7 (busy pairing with another device) is `Other` in its own words.
    Busy(Option<Step>),
    Refused(String),
    Other(String),
}

impl std::fmt::Display for Fail {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Fail::Code(_) => write!(f, "it shows a code on its screen to type here"),
            Fail::Password => write!(f, "it asks for its AirPlay password"),
            Fail::Unpaired(why) => {
                write!(f, "it no longer knows this computer: {why}; pair again")
            }
            Fail::Locked(d, step) => write!(
                f,
                "it refuses new tries for a while after wrong codes{}: try again in {}",
                step.map(|s| format!(" ({s})")).unwrap_or_default(),
                wait_words(*d)
            ),
            Fail::Busy(None) => write!(f, "it is busy playing for another device"),
            Fail::Busy(Some(s)) => write!(f, "it is busy playing for another device ({s})"),
            Fail::Refused(why) => write!(f, "it refused this computer: {why}"),
            Fail::Other(why) => write!(f, "{why}"),
        }
    }
}

/// A wait as a person hears it: "45 s", "2 min".
pub fn wait_words(d: Duration) -> String {
    let s = d.as_secs().max(1);
    if s < 90 {
        format!("{s} s")
    } else {
        format!("{} min", s.div_ceil(60))
    }
}

/// How long a pair-setup answer says the device refuses new tries after wrong codes (its error 3 or 5, with its retry
/// delay or `hap::LOCKED_FOR`); None when it did not lock out (luch-parity's pair_codes.json `locked_at_m2`).
pub fn lockout_in(body: &[u8]) -> Option<Duration> {
    hap::locked_out(&tlv::read(body).ok()?)
}

/// HomeKit's backoff a TV says at M2: error 3 with its retry delay (0, said in its last moment, taken as 1 s). None
/// for any other refusal, also error 5 (too many tries) or a backoff without a delay: those are the lockout.
fn backoff_in(body: &[u8]) -> Option<Duration> {
    let items = tlv::read(body).ok()?;
    if tlv::get(&items, tlv::ERROR)?.first() != Some(&tlv::ERR_BACKOFF) {
        return None;
    }
    let v = tlv::get(&items, tlv::RETRY_DELAY).filter(|v| !v.is_empty() && v.len() <= 8)?;
    let secs = v.iter().rev().fold(0u64, |n, b| n << 8 | *b as u64);
    Some(Duration::from_secs(secs.max(1)))
}

/// Past a TV's retry delay before M1 goes again: a TV that says its delay in whole seconds rounded down is not met
/// a moment early.
const RETRY_MARGIN: Duration = Duration::from_millis(500);

/// A pair-setup answer the device refused: its lockout (`Fail::Locked`), else its words; Ok when it did not refuse.
fn refused_in(body: &[u8]) -> Result<(), Fail> {
    if let Some(d) = lockout_in(body) {
        return Err(Fail::Locked(d, None));
    }
    let items = tlv::read(body).map_err(Fail::Other)?;
    match hap::device_error(&items) {
        Some(e) => Err(Fail::Other(e)),
        None => Ok(()),
    }
}

impl Fail {
    /// The same failure with the pairing step it happened at in its words ("... (M6)"); one that names a step already,
    /// and the questions (a code, a password), stay as they are.
    pub fn at(self, step: Step) -> Fail {
        let named = |w: String| {
            if step_in(&w).is_some() {
                w
            } else {
                format!("{w} ({step})")
            }
        };
        match self {
            Fail::Other(w) => Fail::Other(named(w)),
            Fail::Refused(w) => Fail::Refused(named(w)),
            Fail::Unpaired(w) => Fail::Unpaired(named(w)),
            Fail::Locked(d, None) => Fail::Locked(d, Some(step)),
            Fail::Busy(None) => Fail::Busy(Some(step)),
            e => e,
        }
    }
}

/// The pairing step a failure's words name ("(M6)", "(pin-start)"), as front-ends read it.
pub fn step_in(words: &str) -> Option<Step> {
    [
        Step::PinStart,
        Step::M2,
        Step::M4,
        Step::M6,
        Step::V2,
        Step::V4,
    ]
    .into_iter()
    .filter_map(|s| words.rfind(&format!("({s})")).map(|at| (at, s)))
    .max_by_key(|(at, _)| *at)
    .map(|(_, s)| s)
}

impl std::fmt::Debug for Fail {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(self, f)
    }
}

impl From<String> for Fail {
    fn from(s: String) -> Fail {
        Fail::Other(s)
    }
}

/// What a refusal means on a device that pairs the HomeKit way.
pub const REFUSED_WORDS: &str = "on a Mac, set System Settings > General > AirDrop & Handoff > AirPlay Receiver > \
\"Allow AirPlay for\" to \"Anyone on the Same Network\" or \"Everyone\"; on a TV or speaker, allow AirPlay from \
everyone in its AirPlay settings (or in the Home app)";

/// A device whose Home allows only the people of the home (TXT `acl` 1): it answers 403 to everything else.
pub const HOME_ONLY_WORDS: &str =
    "it lets only the people of its Apple Home use it: allow everyone on the same network (in the Home app, its \
\"Allow Speaker & TV Access\" set to \"Everyone\" or \"Anyone on the Same Network\"; on a TV, its AirPlay \
settings)";

fn code_fail(code: u16, what: &str) -> Fail {
    match code {
        453 => Fail::Busy(None),
        401 => Fail::Password,
        403 => Fail::Refused(REFUSED_WORDS.into()),
        _ => Fail::Other(format!("it answered {what} with {code}")),
    }
}

async fn connect(t: &Target) -> Result<rtsp::Client, Fail> {
    let sock = match t.addr {
        SocketAddr::V4(_) => tokio::net::TcpSocket::new_v4(),
        SocketAddr::V6(_) => tokio::net::TcpSocket::new_v6(),
    }
    .map_err(|e| Fail::Other(e.to_string()))?;
    if let Some(l) = t.local.filter(|l| l.is_ipv4() == t.addr.is_ipv4()) {
        sock.bind(SocketAddr::new(l, 0))
            .map_err(|e| Fail::Other(format!("cannot use {l}: {e}")))?;
    }
    let s = tokio::time::timeout(Duration::from_secs(5), sock.connect(t.addr))
        .await
        .map_err(|_| Fail::Other("it does not answer (switched off, or another network)".into()))?
        .map_err(|e| Fail::Other(format!("it does not answer: {e}")))?;
    let _ = s.set_nodelay(true);
    rtsp::Client::new(s).map_err(|e| Fail::Other(e.to_string()))
}

const HKP: &str = "X-Apple-HKP";

async fn post_tlv(
    c: &mut rtsp::Client,
    path: &str,
    body: &[u8],
    hkp: &str,
) -> Result<rtsp::Message, Fail> {
    let r = c
        .request(
            "POST",
            Some(path),
            &[(HKP, hkp.to_string())],
            Some("application/octet-stream"),
            body,
        )
        .await?;
    match r.code() {
        200 => Ok(r),
        470 => Err(Fail::Refused("it asks for a code first".into())),
        c => Err(code_fail(c, path)),
    }
}

/// The longest HomeKit backoff a code on the TV's screen is kept through (`PendingCode::wait_left`): the person types
/// it again after the wait, and pair-setup goes on the same connection. A longer one is the lockout (`Fail::Locked`).
pub const KEEP_CODE_FOR: Duration = Duration::from_secs(120);

/// The longest backoff `PendingCode::finish` waits out by itself before M1 again; a longer one gives the code back
/// (`Fail::Code` with its `wait_left`). A code typed while more than this is left is not sent (tvs::show).
pub const FINISH_WAITS: Duration = Duration::from_secs(15);

/// A pairing with the code a device shows, waiting for the code. Only `/pair-pin-start` has been sent: pair-setup
/// (M1 to M6) goes when the code is typed, all at once, as Apple's senders and pyatv (`start_pairing`,
/// `finish_pairing`) do. An LG counts each code it shows as a try and throttles M1 after it (HomeKit's backoff: 1 s,
/// then 2, 4, 8... until a pairing succeeds); M1 sent at once after `/pair-pin-start` met that backoff every time and
/// the code was thrown away while still on the screen (luchd 0.7.3's field log: 1, 2, 4, 8, 16, 32, 64 s, 3 min).
pub struct PendingCode {
    rtsp_: Option<rtsp::Client>,
    /// When a TV that answered M1 with HomeKit's backoff takes M1 again (its retry delay): pair-setup starts again
    /// on the same connection then, without a new `/pair-pin-start`, so the code on its screen stays the one to type.
    retry_at: Option<Instant>,
    /// The device's name, for the log of each step.
    name: String,
}

impl PendingCode {
    /// Asks the device to show a code (`/pair-pin-start`), keeping the connection for pair-setup once it is typed.
    pub async fn start(t: &Target) -> Result<PendingCode, Fail> {
        let mut c = connect(t).await?;
        eprintln!(
            "[luch-win] {}: AirPlay pairing: asking it to show a code",
            t.name
        );
        let shown = match c
            .request(
                "POST",
                Some("/pair-pin-start"),
                &[(HKP, "3".into())],
                None,
                &[],
            )
            .await
        {
            Ok(r) if r.code() == 200 => Ok(()),
            Ok(r) => Err(code_fail(r.code(), "the request to show a code")),
            Err(e) => Err(Fail::Other(e)),
        };
        if let Err(e) = shown {
            let e = match e {
                Fail::Other(w) => Fail::Other(format!("the TV did not show a code: {w}")),
                e => e,
            }
            .at(Step::PinStart);
            eprintln!("[luch-win] {}: AirPlay pairing: {e}", t.name);
            return Err(e);
        }
        eprintln!(
            "[luch-win] {}: AirPlay pairing: it shows a code, waiting for it to be typed (pair-setup then)",
            t.name
        );
        Ok(PendingCode {
            rtsp_: Some(c),
            retry_at: None,
            name: t.name.clone(),
        })
    }

    /// How long the TV still refuses tries before the code on its screen can be checked; None when it takes it now.
    pub fn wait_left(&self) -> Option<Duration> {
        self.retry_at
            .map(|at| at.saturating_duration_since(Instant::now()))
            .filter(|d| !d.is_zero())
    }

    /// Whether the device closed pair-setup's connection: its code is no longer on its screen.
    pub fn closed(&self) -> bool {
        self.rtsp_.as_ref().is_none_or(rtsp::Client::closed)
    }

    /// The code typed: pair-setup M1 to M6, and the pairing to keep. A backoff at M2 (HomeKit's, with its retry
    /// delay) up to `FINISH_WAITS` is waited out and M1 goes again on the same connection; up to `KEEP_CODE_FOR`
    /// the code is given back (`Fail::Code`, its `wait_left` set) for the person to type it after the wait; longer,
    /// or the connection gone, it is the lockout (`Fail::Locked`).
    pub async fn finish(mut self, code: &str) -> Result<hap::Pairing, Fail> {
        let mut c = self
            .rtsp_
            .take()
            .ok_or_else(|| Fail::Other("no pairing going on".into()))?;
        let name = self.name.clone();
        let say = |what: &str| eprintln!("[luch-win] {name}: AirPlay pairing: {what}");
        let mut waited = false;
        loop {
            // A wait already given (the code let through with some of it left) is the one waited out here.
            if let Some(at) = self.retry_at.take() {
                waited = true;
                tokio::time::sleep_until(at.into()).await;
            }
            say("pair-setup M1 for the code typed");
            let m2 = match post_tlv(&mut c, "/pair-setup", &hap::setup_m1(false), "3").await {
                Ok(r) => r.body,
                // Closed in the wait: the code went with the connection.
                Err(Fail::Other(e)) if waited => {
                    let e = Fail::Other(format!(
                        "it ended the pairing while it refused tries ({e}) (M2): start showing on it again for a \
                         new code"
                    ));
                    say(&e.to_string());
                    return Err(e);
                }
                Err(e) => {
                    let e = e.at(Step::M2);
                    say(&e.to_string());
                    return Err(e);
                }
            };
            let backoff = backoff_in(&m2);
            match refused_in(&m2) {
                Ok(()) => return finish_setup(&mut c, &m2, code.as_bytes(), &self.name).await,
                Err(Fail::Locked(d, _))
                    if !waited && backoff.is_some() && d <= FINISH_WAITS && !c.closed() =>
                {
                    say(&format!(
                        "M2: it refuses tries for {}: M1 again after that, same code",
                        wait_words(d)
                    ));
                    waited = true;
                    self.retry_at = Some(Instant::now() + d + RETRY_MARGIN);
                }
                Err(Fail::Locked(d, _))
                    if backoff.is_some() && d <= KEEP_CODE_FOR && !c.closed() =>
                {
                    say(&format!(
                        "M2: it refuses tries for {}: the code is kept for then",
                        wait_words(d)
                    ));
                    self.retry_at = Some(Instant::now() + d + RETRY_MARGIN);
                    self.rtsp_ = Some(c);
                    return Err(Fail::Code(Box::new(self)));
                }
                Err(e) => {
                    let e = e.at(Step::M2);
                    say(&format!("it refused pair-setup: {e}"));
                    return Err(e);
                }
            }
        }
    }
}

/// M3-M6 with the code typed; each step logged (never the code: only how many characters it has), each failure with
/// its step. A signature in M6 that does not match the TV's key is a warning, the pairing kept (hap::Setup::m6).
async fn finish_setup(
    c: &mut rtsp::Client,
    m2: &[u8],
    code: &[u8],
    name: &str,
) -> Result<hap::Pairing, Fail> {
    let say = |what: &str| eprintln!("[luch-win] {name}: AirPlay pairing: {what}");
    let failed = |e: Fail, step: Step| {
        let e = e.at(step);
        say(&e.to_string());
        e
    };
    refused_in(m2).map_err(|e| failed(e, Step::M2))?;
    let (setup, m3) = hap::Setup::m3(m2, code).map_err(|e| failed(Fail::Other(e), Step::M2))?;
    say(&format!(
        "code typed ({} characters), sending M3",
        code.len()
    ));
    let m4 = post_tlv(c, "/pair-setup", &m3, "3")
        .await
        .map_err(|e| failed(e, Step::M4))?
        .body;
    refused_in(&m4)
        .and_then(|_| setup.m4(&m4).map_err(Fail::Other))
        .map_err(|e| failed(e, Step::M4))?;
    say("M4: the code is right, sending our identity (M5)");
    let (our_id, seed) = hap::new_identity();
    let m6 = post_tlv(c, "/pair-setup", &setup.m5(&our_id, &seed), "3")
        .await
        .map_err(|e| failed(e, Step::M6))?
        .body;
    refused_in(&m6).map_err(|e| failed(e, Step::M6))?;
    let (p, warning) = setup
        .m6(&m6, &our_id, &seed)
        .map_err(|e| failed(Fail::Other(e), Step::M6))?;
    match warning {
        Some(w) => say(&format!(
            "M6: warning: {w}; paired all the same, as pyatv pairs with LG's AirPlay SDK (pair-verify checks the TV \
             with this key next time)"
        )),
        None => say("M6: paired"),
    }
    Ok(p)
}

/// Pairs with a device's AirPlay password (no code shown): the pairing to keep.
pub async fn pair_with_password(t: &Target, password: &str) -> Result<hap::Pairing, Fail> {
    let mut c = connect(t).await?;
    eprintln!(
        "[luch-win] {}: AirPlay pairing with its password (pair-setup M1)",
        t.name
    );
    let m2 = match post_tlv(&mut c, "/pair-setup", &hap::setup_m1(false), "3").await {
        Ok(r) => r.body,
        Err(e) => {
            let e = e.at(Step::M2);
            eprintln!("[luch-win] {}: AirPlay pairing: {e}", t.name);
            return Err(e);
        }
    };
    finish_setup(&mut c, &m2, password.as_bytes(), &t.name).await
}

/// Transient pair-setup: the session's secret. `X-Apple-HKP` 4 as Apple's senders use with Apple devices; a TV of
/// another maker (feature 26 or 51) takes only 3 (tvpipe's spec, appendix A).
async fn transient(c: &mut rtsp::Client, t: &Target) -> Result<Vec<u8>, Fail> {
    let hkp = if super::third_party(t.features) {
        "3"
    } else {
        "4"
    };
    let failed = |e: Fail, step: Step| {
        let e = e.at(step);
        eprintln!(
            "[luch-win] {}: AirPlay pairing (for this session): {e}",
            t.name
        );
        e
    };
    let m2 = post_tlv(c, "/pair-setup", &hap::setup_m1(true), hkp)
        .await
        .map_err(|e| failed(e, Step::M2))?
        .body;
    if let Err(Fail::Locked(d, _)) = refused_in(&m2) {
        return Err(failed(Fail::Locked(d, None), Step::M2));
    }
    let (setup, m3) =
        hap::Setup::m3(&m2, hap::TRANSIENT_CODE).map_err(|e| failed(classify(e), Step::M2))?;
    let m4 = post_tlv(c, "/pair-setup", &m3, hkp)
        .await
        .map_err(|e| failed(e, Step::M4))?
        .body;
    if let Err(Fail::Locked(d, _)) = refused_in(&m4) {
        return Err(failed(Fail::Locked(d, None), Step::M4));
    }
    setup.m4(&m4).map_err(|e| failed(classify(e), Step::M4))
}

/// Pair-verify with a kept pairing: V1 to V4, a failure with its step (strict: pyatv's `verify1` checks the TV's
/// signature too).
async fn verify(c: &mut rtsp::Client, p: &hap::Pairing, name: &str) -> Result<Vec<u8>, Fail> {
    let failed = |e: Fail, step: Step| {
        let e = e.at(step);
        eprintln!("[luch-win] {name}: AirPlay pairing: pair-verify: {e}");
        e
    };
    let v = hap::Verify::start();
    let m2 = post_tlv(c, "/pair-verify", &v.m1.clone(), "3")
        .await
        .map_err(|e| failed(e, Step::V2))?
        .body;
    let (m3, shared) = v
        .m3(&m2, p)
        .map_err(|e| failed(Fail::Unpaired(e), Step::V2))?;
    let m4 = post_tlv(c, "/pair-verify", &m3, "3")
        .await
        .map_err(|e| failed(e, Step::V4))?
        .body;
    hap::Verify::m4(&m4).map_err(|e| failed(Fail::Unpaired(e), Step::V4))?;
    Ok(shared)
}

fn classify(e: String) -> Fail {
    if e.contains("code or password is wrong") {
        Fail::Refused("it does not take the fixed code of a pairing for one session".into())
    } else {
        Fail::Other(e)
    }
}

/// A running session's numbers.
pub type Stats = Arc<Mutex<Value>>;

pub enum Ask {
    /// A Luch `volume` message: `level`, `step`, `muted`.
    Volume(Value),
    Stop,
}

pub type Asks = mpsc::Receiver<(Ask, oneshot::Sender<Result<Value, String>>)>;

/// Captured sound: 16-bit big-endian stereo at 44.1 kHz, and when its first frame arrived here.
pub struct Chunk {
    pub pcm: Vec<u8>,
    pub at: Instant,
    /// In a group: `at` is the moment of the chunk's pts on our clock (exact, not an arrival), and its first frame
    /// plays this long after it (the group's D plus the device's offset). A change is a clean jump (`FLUSH`).
    pub delay: Option<Duration>,
}

pub struct Session {
    rtsp: rtsp::Client,
    pub proto: Proto,
    name: String,
    key: Option<[u8; 32]>,
    /// The old way: the AES key and IV of the packets (whole blocks under CBC, ALAC inside).
    aes: Option<([u8; 16], [u8; 16])>,
    data: UdpSocket,
    control: UdpSocket,
    timing: Arc<UdpSocket>,
    their_control: SocketAddr,
    events: Option<Events>,
    clock: rtp::Clock,
    ssrc: u32,
    seq0: u16,
    rtp0: u32,
    delay: Duration,
    /// Frames the device adds to a sync's time by itself (flags 0x0007 on RAOP, as shairport-sync does).
    extra: Duration,
    rtsp_session: Option<String>,
    feedback: bool,
    level: f64,
    muted: bool,
    pub how: &'static str,
}

/// A UDP socket on our address of the RTSP connection: the TV's network.
fn udp_near(local: IpAddr) -> std::io::Result<UdpSocket> {
    use socket2::{Domain, Protocol, Socket, Type};
    let s = Socket::new(
        if local.is_ipv4() {
            Domain::IPV4
        } else {
            Domain::IPV6
        },
        Type::DGRAM,
        Some(Protocol::UDP),
    )?;
    s.bind(&SocketAddr::new(local, 0).into())?;
    s.set_nonblocking(true)?;
    // CS6, as luchd's own sound: the voice queue of Wi-Fi.
    let _ = if local.is_ipv4() {
        s.set_tos_v4(48 << 2)
    } else {
        Ok(())
    };
    UdpSocket::from_std(s.into())
}

/// What the session's SETUP (not a stream's) answered: everything in it is optional (eventPort, timingPort,
/// skipRecord, the screen's info), so a receiver answering 200 with no body or not a binary property list has said
/// nothing that is needed, and the session goes on (LUCH-48: "SETUP: not a binary property list").
pub(crate) fn session_answer(body: &[u8], what: &str) -> Plist {
    plist::decode(body).unwrap_or_else(|e| {
        if !body.is_empty() {
            eprintln!(
                "[luch-win] {what}: {e} ({} bytes, starting {:?}): taken as saying nothing",
                body.len(),
                String::from_utf8_lossy(&body[..body.len().min(16)])
            );
        }
        Plist::Dict(Vec::new())
    })
}

/// The session's SETUP answer (`session_answer`), or the device's refusal.
fn session_setup(r: &rtsp::Message, what: &str) -> Result<Plist, Fail> {
    if r.code() != 200 {
        return Err(code_fail(r.code(), what));
    }
    Ok(session_answer(&r.body, what))
}

/// The device's answer as a property list.
fn answer_plist(r: &rtsp::Message, what: &str) -> Result<Plist, Fail> {
    if r.code() != 200 {
        return Err(code_fail(r.code(), what));
    }
    plist::decode(&r.body).map_err(|e| Fail::Other(format!("{what}: {e}")))
}

/// An AirPlay 2 connection ready for a session: paired (or verified), sealed from now on, with what the device said
/// of itself in `GET /info` before.
pub struct Link {
    pub rtsp: rtsp::Client,
    /// The shared secret of the pairing: the keys of everything after it come from it.
    pub secret: Vec<u8>,
    /// The device's `/info`, asked before pairing (an empty dictionary when it had none).
    pub info: Plist,
    /// "paired", "transient", or the old way's "fairplay" (with its raw pairing, "fairplay+pairing").
    pub how: &'static str,
    /// The old way's keys: the RTSP is not sealed then, and the media are keyed by these.
    pub fair: Option<Fair>,
}

/// What FairPlay's setup gave a session of the old way: `ekey` and `eiv` for the session's `SETUP`, and the key the
/// device decrypts with (ours, or hashed with the raw pairing's secret).
#[derive(Clone)]
pub struct Fair {
    pub ekey: [u8; 72],
    pub eiv: [u8; 16],
    pub key: [u8; 16],
}

impl Fair {
    /// The session root's keys of the old way.
    pub fn root(&self) -> [(String, Plist); 3] {
        [
            ("ekey".into(), Plist::Data(self.ekey.to_vec())),
            ("eiv".into(), Plist::Data(self.eiv.to_vec())),
            ("et".into(), 32u64.into()),
        ]
    }
}

impl Link {
    /// The device's feature bits: its `/info`, else what it announced.
    pub fn features(&self, t: &Target) -> u64 {
        self.info
            .get("features")
            .and_then(Plist::as_bits)
            .unwrap_or(t.features)
    }
}

/// A plain connection to an old way's `_airplay._tcp` `port` (AirPlay 1's web server: `/play`, `/photo`), unpaired:
/// XGIMI's takes its videos there, not on its RAOP port.
pub async fn web_link(t: &Target, port: u16) -> Result<Link, Fail> {
    let mut web = t.clone();
    web.addr.set_port(port);
    Ok(Link {
        rtsp: connect(&web).await?,
        secret: Vec::new(),
        info: Plist::Dict(Vec::new()),
        how: "plain",
        fair: None,
    })
}

/// Connects to an AirPlay 2 device and pairs as it asks: a kept pairing (pair-verify); its code when its flags say
/// PIN, or "pair once" on another maker's TV (`Fail::Code`), its password (`Fail::Password`); else transient pairing.
pub async fn link(t: &Target, auth: &Auth) -> Result<Link, Fail> {
    if t.proto == Proto::FairPlay {
        return legacy_link(t).await;
    }
    let mut c = connect(t).await?;
    let r = c.request("GET", Some("/info"), &[], None, &[]).await?;
    let info = plist::decode(&r.body).unwrap_or(Plist::Dict(Vec::new()));
    // SF_PIN from the caller too: a TV that showed a code before is asked for one again (luchd's `airplay_pin`).
    let flags = info
        .get("statusFlags")
        .and_then(Plist::as_u64)
        .unwrap_or(t.flags)
        | (t.flags & SF_PIN);
    if flags & SF_BUSY != 0 {
        return Err(Fail::Busy(None));
    }
    // Another maker's TV (feature 26 or 51, from its /info, else as announced): its "pair once" means its code.
    let features = info.get("features").and_then(Plist::as_bits).unwrap_or(0) | t.features;
    let (secret, how) = match auth {
        Auth::Paired(p) => (verify(&mut c, p, &t.name).await?, "paired"),
        _ if t.home_only => return Err(Fail::Refused(HOME_ONLY_WORDS.into())),
        _ if flags & SF_PASSWORD != 0 => return Err(Fail::Password),
        _ if flags & SF_PIN != 0 => return Err(Fail::Code(Box::new(PendingCode::start(t).await?))),
        // "Pair once" on another maker's TV (an LG): pairing is needed, as OwnTone and pyatv read the flag, so its
        // code straight away. A transient try first is checked against the code by such a TV and counted as a wrong
        // one: HomeKit's backoff then refused the code it showed next (luchd 0.7.3's LG report).
        _ if flags & SF_ONE_TIME_PAIRING != 0 && super::third_party(features) => {
            return Err(one_time_code(t, false).await)
        }
        _ => match transient(&mut c, t).await {
            Ok(s) => (s, "transient"),
            // An Apple device saying "pair once" (a Mac's 0x204) takes transient when it allows anyone; refused, it
            // may show a code.
            Err(Fail::Refused(_)) if flags & SF_ONE_TIME_PAIRING != 0 => {
                return Err(one_time_code(t, true).await)
            }
            Err(e) => return Err(e),
        },
    };
    c.seal(&secret);
    Ok(Link {
        rtsp: c,
        secret,
        info,
        how,
        fair: None,
    })
}

/// A device that wants to be paired once: its code shown (`Fail::Code`); a refusal of the request for it (a Mac
/// allowing only its own user answers 403) in the words of what to allow. `apple`: an Apple device that refused a
/// transient pairing, whose any failure there is that setting; another maker's TV keeps its own words.
async fn one_time_code(t: &Target, apple: bool) -> Fail {
    match PendingCode::start(t).await {
        Ok(p) => Fail::Code(Box::new(p)),
        Err(Fail::Refused(_)) => Fail::Refused(REFUSED_WORDS.into()).at(Step::PinStart),
        Err(Fail::Other(_)) if apple => Fail::Refused(REFUSED_WORDS.into()).at(Step::PinStart),
        Err(e) => e,
    }
}

/// The link of the old way: `/info`, the raw pairing where the device has it (feature 27), FairPlay's setup and our
/// key wrapped for it. The connection stays plain.
async fn legacy_link(t: &Target) -> Result<Link, Fail> {
    let mut c = connect(t).await?;
    let r = c.request("GET", Some("/info"), &[], None, &[]).await?;
    let info = plist::decode(&r.body).ok();
    if info.is_none() && r.header("CSeq").is_none() {
        // XGIMI's port 7000 (its `_airplay._tcp` one) is AirPlay 1's HTTP server: a bare 200 to everything.
        return Err(Fail::Other(format!(
            "its port {} answers as AirPlay 1's web server, not as AirPlay's RTSP; its _raop._tcp announcement \
             (with the right port) has not been heard yet: try again in a moment",
            t.addr.port()
        )));
    }
    let info = info.unwrap_or(Plist::Dict(Vec::new()));
    let flags = info
        .get("statusFlags")
        .and_then(Plist::as_u64)
        .unwrap_or(t.flags);
    if flags & SF_BUSY != 0 {
        return Err(Fail::Busy(None));
    }
    if flags & (SF_PASSWORD | SF_PIN) != 0 || t.password {
        return Err(Fail::Refused(
            "it asks for a code or a password, which Luch does not send the old (FairPlay) way yet: turn it off \
             in its AirPlay settings"
                .into(),
        ));
    }
    let features = info.get("features").and_then(Plist::as_bits).unwrap_or(0) | t.features;
    let mut how = "fairplay";
    let mut secret = Vec::new();
    if super::has(features, super::F_LEGACY_PAIRING) {
        if let Some(s) = raw_pair(&mut c).await? {
            secret = s;
            how = "fairplay+pairing";
        }
    }
    let mut sap = fairplay::Sap::new();
    let et = [("X-Apple-ET", "32".to_string())];
    let octets = Some("application/octet-stream");
    let fp = |e: String| Fail::Other(format!("FairPlay: {e}"));
    let r = c
        .request("POST", Some("/fp-setup"), &et, octets, &sap.m1())
        .await?;
    if r.code() != 200 {
        return Err(code_fail(r.code(), "FairPlay's setup"));
    }
    let m3 = sap.m3(&r.body).map_err(fp)?;
    let r = c
        .request("POST", Some("/fp-setup"), &et, octets, &m3)
        .await?;
    if r.code() != 200 {
        return Err(code_fail(r.code(), "FairPlay's setup"));
    }
    sap.m4(&r.body).map_err(fp)?;
    let raw = hap::random::<16>();
    let fair = Fair {
        ekey: sap.wrap(&raw).map_err(fp)?,
        eiv: hap::random::<16>(),
        key: fairplay::stream_key(&raw, Some(&secret)),
    };
    Ok(Link {
        rtsp: c,
        secret,
        info,
        how,
        fair: Some(fair),
    })
}

/// The raw pairing (hap.rs `raw`) with a key of this session: the X25519 secret, or None when the device takes no
/// pair-setup (its key is then used as it is).
async fn raw_pair(c: &mut rtsp::Client) -> Result<Option<Vec<u8>>, Fail> {
    let seed = hap::random::<32>();
    let octets = Some("application/octet-stream");
    let r = c
        .request(
            "POST",
            Some("/pair-setup"),
            &[],
            octets,
            &hap::seed_public(&seed),
        )
        .await?;
    let Ok(theirs) = <[u8; 32]>::try_from(r.body.as_slice()) else {
        return Ok(None);
    };
    if r.code() != 200 {
        return Ok(None);
    }
    // Apple's senders ask for the key's mixture with X-Apple-PD: 1 (doubletake), which the device then does.
    let h = [
        ("X-Apple-PD", "1".to_string()),
        ("X-Apple-ProtocolVersion", "1".to_string()),
    ];
    let v = hap::raw::Verify::start(seed);
    let r = c
        .request("POST", Some("/pair-verify"), &h, octets, &v.m1())
        .await?;
    if r.code() != 200 {
        return Err(code_fail(r.code(), "the raw pair-verify"));
    }
    let (m3, shared) = v.m3(&r.body, &theirs).map_err(Fail::Other)?;
    let r = c
        .request("POST", Some("/pair-verify"), &h, octets, &m3)
        .await?;
    if r.code() != 200 {
        return Err(code_fail(r.code(), "the raw pair-verify"));
    }
    Ok(Some(shared))
}

/// Answers the device's timing requests while a session is set up (an LG TV answers no `SETUP` until its clock is
/// answered); stops when dropped, before the session's own loop reads them.
pub(super) struct AnswerTiming(tokio::task::JoinHandle<()>);

impl AnswerTiming {
    pub(super) fn start(timing: Arc<UdpSocket>, clock: rtp::Clock) -> AnswerTiming {
        AnswerTiming(tokio::spawn(async move {
            let mut buf = [0u8; 64];
            while let Ok((len, from)) = timing.recv_from(&mut buf).await {
                if let Some(reply) = rtp::timing_reply(&buf[..len], clock.now(), clock.now()) {
                    let _ = timing.send_to(&reply, from).await;
                }
            }
        }))
    }
}

impl Drop for AnswerTiming {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Receivers of the AirServer kind and the old way want the sender to start the clock exchange: three requests to
/// their timing port.
pub async fn ask_clock(timing: &UdpSocket, to: SocketAddr, clock: &rtp::Clock) {
    for seq in 1..=3u16 {
        let mut req = [0u8; 32];
        req[0] = 0x80;
        req[1] = 0xd2;
        req[2..4].copy_from_slice(&seq.to_be_bytes());
        req[24..32].copy_from_slice(&clock.now().to_be_bytes());
        let _ = timing.send_to(&req, to).await;
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

impl Session {
    pub async fn start(t: &Target, auth: &Auth, o: &Options) -> Result<Session, Fail> {
        let (c, secret, fair) = match t.proto {
            Proto::AirPlay2 | Proto::FairPlay => {
                let l = link(t, auth).await?;
                (l.rtsp, Some((l.secret, l.how)), l.fair)
            }
            Proto::Raop => (connect(t).await?, None, None),
        };
        let local = c.local.ip();
        let udp = || udp_near(local).map_err(|e| Fail::Other(e.to_string()));
        let (control, timing, data) = (udp()?, Arc::new(udp()?), udp()?);
        let ports = |s: &UdpSocket| s.local_addr().map(|a| a.port()).unwrap_or(0);
        let (control_port, timing_port) = (ports(&control), ports(&timing));
        let clock = rtp::Clock::new();
        let _answering = AnswerTiming::start(timing.clone(), clock);
        let mut s = Session {
            proto: t.proto,
            name: t.name.clone(),
            key: None,
            aes: None,
            data,
            control,
            timing,
            their_control: t.addr,
            events: None,
            clock,
            ssrc: c.session_id,
            seq0: u16::from_be_bytes(hap::random::<2>()),
            rtp0: u32::from_be_bytes(hap::random::<4>()),
            delay: o.delay,
            extra: Duration::ZERO,
            rtsp_session: None,
            feedback: false,
            level: 50.0,
            muted: false,
            how: "",
            rtsp: c,
        };
        match (secret, fair) {
            (Some((_, how)), Some(fair)) => {
                s.how = how;
                s.start_legacy(t, &fair, control_port, timing_port).await?
            }
            (Some((secret, how)), None) => {
                s.how = how;
                s.start_ap2(t, &secret, control_port, timing_port).await?
            }
            (None, _) => s.start_raop(t, auth, control_port, timing_port).await?,
        }
        if let Some(v) = o.volume {
            s.level = v.clamp(0.0, 100.0);
            s.send_volume().await?;
        }
        Ok(s)
    }

    async fn start_ap2(
        &mut self,
        t: &Target,
        secret: &[u8],
        control_port: u16,
        timing_port: u16,
    ) -> Result<(), Fail> {
        // The audio's key: our own, for this session (the device learns it inside the sealed SETUP).
        let shk = hap::random::<32>();
        self.key = Some(shk);
        let session_uuid = uuid_like();
        let body = Plist::dict([
            ("deviceID", t.our_id.as_str().into()),
            ("macAddress", t.our_id.as_str().into()),
            ("sessionUUID", session_uuid.as_str().into()),
            ("timingPort", (timing_port as u64).into()),
            ("timingProtocol", "NTP".into()),
            ("name", t.our_name.as_str().into()),
            ("model", "Luch".into()),
            ("osName", "Linux".into()),
            ("sourceVersion", "550.10".into()),
            ("isMultiSelectAirPlay", true.into()),
            ("groupContainsGroupLeader", false.into()),
            ("senderSupportsRelay", false.into()),
            ("statsCollectionEnabled", false.into()),
        ]);
        let r = self
            .rtsp
            .request(
                "SETUP",
                None,
                &[],
                Some("application/x-apple-binary-plist"),
                &plist::encode(&body),
            )
            .await?;
        let p = session_setup(&r, "SETUP")?;
        if let Some(port) = p
            .get("eventPort")
            .and_then(Plist::as_u64)
            .filter(|p| *p > 0)
        {
            self.events = Events::connect(&self.rtsp, port as u16, Some(secret), t).await;
        }
        let r = self.rtsp.request("RECORD", None, &[], None, &[]).await?;
        if r.code() != 200 {
            return Err(code_fail(r.code(), "RECORD"));
        }
        let stream = Plist::dict([(
            "streams",
            Plist::Array(vec![Plist::dict([
                ("audioFormat", 0x800u64.into()),
                ("audioMode", "default".into()),
                ("controlPort", (control_port as u64).into()),
                ("ct", 1u64.into()),
                ("isMedia", true.into()),
                ("latencyMax", 88200u64.into()),
                ("latencyMin", 11025u64.into()),
                ("shk", Plist::Data(shk.to_vec())),
                ("spf", (rtp::FRAMES as u64).into()),
                ("sr", (rtp::RATE as u64).into()),
                ("type", 96u64.into()),
                ("supportsDynamicStreamID", false.into()),
                ("streamConnectionID", (self.rtsp.session_id as u64).into()),
            ])]),
        )]);
        let r = self
            .rtsp
            .request(
                "SETUP",
                None,
                &[],
                Some("application/x-apple-binary-plist"),
                &plist::encode(&stream),
            )
            .await?;
        let p = answer_plist(&r, "SETUP of the stream")?;
        let s = p
            .get("streams")
            .and_then(Plist::as_array)
            .and_then(|a| a.first())
            .ok_or_else(|| Fail::Other("SETUP of the stream: no stream in the answer".into()))?;
        let data = s.get("dataPort").and_then(Plist::as_u64).unwrap_or(0) as u16;
        let ctl = s.get("controlPort").and_then(Plist::as_u64).unwrap_or(0) as u16;
        if data == 0 {
            return Err(Fail::Other("SETUP of the stream: no data port".into()));
        }
        self.data
            .connect(SocketAddr::new(t.addr.ip(), data))
            .await
            .map_err(|e| Fail::Other(e.to_string()))?;
        self.their_control = SocketAddr::new(t.addr.ip(), ctl);
        self.feedback = true;
        Ok(())
    }

    /// The old way: the session's SETUP with our key wrapped by FairPlay at its root, RECORD, the stream's SETUP
    /// (verbatim ALAC, no key of its own: the packets are keyed by the session's).
    async fn start_legacy(
        &mut self,
        t: &Target,
        fair: &Fair,
        control_port: u16,
        timing_port: u16,
    ) -> Result<(), Fail> {
        let session_uuid = uuid_like();
        let mut root = vec![
            ("deviceID".to_string(), Plist::from(t.our_id.as_str())),
            ("macAddress".into(), t.our_id.as_str().into()),
            ("sessionUUID".into(), session_uuid.as_str().into()),
            ("timingPort".into(), (timing_port as u64).into()),
            ("timingProtocol".into(), "NTP".into()),
            ("name".into(), t.our_name.as_str().into()),
            ("model".into(), "Luch".into()),
            ("osName".into(), "Linux".into()),
            ("sourceVersion".into(), "550.10".into()),
        ];
        root.extend(fair.root());
        let bplist = Some("application/x-apple-binary-plist");
        let r = self
            .rtsp
            .request(
                "SETUP",
                None,
                &[],
                bplist,
                &plist::encode(&Plist::Dict(root)),
            )
            .await?;
        let p = session_setup(&r, "SETUP")?;
        let port = |k: &str| {
            p.get(k)
                .and_then(Plist::as_u64)
                .filter(|p| *p > 0)
                .map(|p| p as u16)
        };
        if let Some(port) = port("eventPort") {
            self.events = Events::connect(&self.rtsp, port, None, t).await;
        }
        if let Some(port) = port("timingPort") {
            ask_clock(
                &self.timing,
                SocketAddr::new(t.addr.ip(), port),
                &self.clock,
            )
            .await;
        }
        let r = self.rtsp.request("RECORD", None, &[], None, &[]).await?;
        if r.code() != 200 {
            return Err(code_fail(r.code(), "RECORD"));
        }
        let stream = Plist::dict([(
            "streams",
            Plist::Array(vec![Plist::dict([
                ("audioFormat", 0x40000u64.into()),
                ("audioMode", "default".into()),
                ("controlPort", (control_port as u64).into()),
                ("ct", 2u64.into()),
                ("isMedia", true.into()),
                ("latencyMax", 88200u64.into()),
                ("latencyMin", 11025u64.into()),
                ("spf", (rtp::FRAMES as u64).into()),
                ("sr", (rtp::RATE as u64).into()),
                ("type", 96u64.into()),
                ("supportsDynamicStreamID", false.into()),
                ("streamConnectionID", (self.rtsp.session_id as u64).into()),
            ])]),
        )]);
        let r = self
            .rtsp
            .request("SETUP", None, &[], bplist, &plist::encode(&stream))
            .await?;
        let p = answer_plist(&r, "SETUP of the stream")?;
        let s = p
            .get("streams")
            .and_then(Plist::as_array)
            .and_then(|a| a.first())
            .ok_or_else(|| Fail::Other("SETUP of the stream: no stream in the answer".into()))?;
        let data = s.get("dataPort").and_then(Plist::as_u64).unwrap_or(0) as u16;
        let ctl = s.get("controlPort").and_then(Plist::as_u64).unwrap_or(0) as u16;
        if data == 0 {
            return Err(Fail::Other("SETUP of the stream: no data port".into()));
        }
        self.data
            .connect(SocketAddr::new(t.addr.ip(), data))
            .await
            .map_err(|e| Fail::Other(e.to_string()))?;
        self.their_control = SocketAddr::new(t.addr.ip(), ctl);
        self.aes = Some((fair.key, fair.eiv));
        self.feedback = true;
        Ok(())
    }

    async fn start_raop(
        &mut self,
        t: &Target,
        auth: &Auth,
        control_port: u16,
        timing_port: u16,
    ) -> Result<(), Fail> {
        self.how = "raop";
        if t.password && matches!(auth, Auth::None) {
            return Err(Fail::Password);
        }
        self.extra = Duration::from_secs_f64(11025.0 / rtp::RATE as f64);
        if let Auth::Password(pw) = auth {
            self.rtsp.set_password(pw);
        }
        if t.auth_setup {
            // OwnTone's raop.c and pyatv: "no encryption" (0x01) and a fixed Curve25519 key; the answer is not used.
            let mut body = vec![0x01];
            body.extend_from_slice(&AUTH_SETUP_KEY);
            let _ = self
                .rtsp
                .request(
                    "POST",
                    Some("/auth-setup"),
                    &[],
                    Some("application/octet-stream"),
                    &body,
                )
                .await?;
        }
        let sdp = format!(
            "v=0\r\no=iTunes {sid} 0 IN IP4 {me}\r\ns=iTunes\r\nc=IN IP4 {them}\r\nt=0 0\r\n\
             m=audio 0 RTP/AVP 96\r\na=rtpmap:96 L16/44100/2\r\n\
             a=fmtp:96 {frames} 0 16 40 10 14 2 255 0 0 44100\r\n",
            sid = self.rtsp.session_id,
            me = self.rtsp.local.ip(),
            them = t.addr.ip(),
            frames = rtp::FRAMES,
        );
        let r = self
            .rtsp
            .request(
                "ANNOUNCE",
                None,
                &[],
                Some("application/sdp"),
                sdp.as_bytes(),
            )
            .await?;
        match r.code() {
            200 => {}
            401 if matches!(auth, Auth::Password(_)) => {
                return Err(Fail::Refused("the password is wrong".into()))
            }
            code => return Err(code_fail(code, "ANNOUNCE")),
        }
        let r = self
            .rtsp
            .request(
                "SETUP",
                None,
                &[(
                    "Transport",
                    format!(
                        "RTP/AVP/UDP;unicast;interleaved=0-1;mode=record;control_port={control_port};\
                         timing_port={timing_port}"
                    ),
                )],
                None,
                &[],
            )
            .await?;
        if r.code() != 200 {
            return Err(code_fail(r.code(), "SETUP"));
        }
        let tr = r.header("Transport").unwrap_or("").to_string();
        if tr.is_empty() {
            // XGIMI's AirPlay server (AirTunes/220.68, "AppleTV3,2") answers an AirPlay 1 SETUP with 200 and nothing:
            // it wants the plist SETUP with an AES key wrapped in FairPlay (ekey, eiv), the old way (Proto::FairPlay),
            // which its screen-mirroring announcement leads to.
            return Err(Fail::Refused(
                "it takes AirPlay sound only keyed by FairPlay, and it has not said (in its _airplay._tcp \
                 announcement) that it mirrors that way: try again in a moment"
                    .into(),
            ));
        }
        let data = rtsp::transport_option(&tr, "server_port")
            .ok_or_else(|| Fail::Other(format!("SETUP: no server port in Transport \"{tr}\"")))?;
        let ctl = rtsp::transport_option(&tr, "control_port").unwrap_or(0);
        self.rtsp_session = r
            .header("Session")
            .map(|s| s.split(';').next().unwrap_or(s).to_string());
        self.data
            .connect(SocketAddr::new(t.addr.ip(), data))
            .await
            .map_err(|e| Fail::Other(e.to_string()))?;
        self.their_control = SocketAddr::new(t.addr.ip(), ctl);
        let h = self.with_session(vec![
            ("Range", "npt=0-".into()),
            (
                "RTP-Info",
                format!("seq={};rtptime={}", self.seq0, self.rtp0),
            ),
        ]);
        let r = self.rtsp.request("RECORD", None, &h, None, &[]).await?;
        if r.code() != 200 {
            return Err(code_fail(r.code(), "RECORD"));
        }
        // Keep-alive where the device knows /feedback (AirPlay 1 devices without it just play).
        self.feedback = self
            .rtsp
            .request("POST", Some("/feedback"), &[], None, &[])
            .await
            .is_ok_and(|r| r.code() == 200);
        Ok(())
    }

    fn with_session(&self, mut h: Vec<(&'static str, String)>) -> Vec<(&'static str, String)> {
        if let Some(s) = &self.rtsp_session {
            h.push(("Session", s.clone()));
        }
        h
    }

    /// AirPlay's volume: dB from -30 (quietest) to 0, -144 for silence; 0-100 here as OwnTone maps it.
    fn db(&self) -> f64 {
        if self.muted || self.level <= 0.0 {
            -144.0
        } else {
            -30.0 + 30.0 * self.level / 100.0
        }
    }

    async fn send_volume(&mut self) -> Result<(), Fail> {
        let body = format!("volume: {:.6}\r\n", self.db());
        let h = self.with_session(Vec::new());
        let r = self
            .rtsp
            .request(
                "SET_PARAMETER",
                None,
                &h,
                Some("text/parameters"),
                body.as_bytes(),
            )
            .await?;
        if r.code() != 200 {
            return Err(code_fail(r.code(), "the volume"));
        }
        Ok(())
    }

    fn volume_json(&self) -> Value {
        json!({"level": self.level.round() as u64, "muted": self.muted})
    }

    /// Plays `pcm` until stopped, the sound ends, or the device goes; returns why it ended.
    pub async fn run(
        mut self,
        mut pcm: mpsc::Receiver<Chunk>,
        mut asks: Asks,
        stats: Stats,
    ) -> String {
        let mut media = Media::new(&self);
        let mut sync_tick = tokio::time::interval(Duration::from_secs(1));
        let mut feedback_tick = tokio::time::interval(Duration::from_secs(2));
        feedback_tick.tick().await;
        let mut stats_tick = tokio::time::interval(Duration::from_secs(1));
        let mut tbuf = [0u8; 128];
        let mut cbuf = [0u8; 128];
        let mut events = self.events.take();
        let why = loop {
            tokio::select! {
                c = pcm.recv() => match c {
                    Some(c) => {
                        if let Some(d) = c.delay.filter(|d| *d != self.delay) {
                            self.retime(d, &mut media).await;
                        }
                        media.take(c, &self)
                    }
                    None => {
                        self.teardown().await;
                        break "the sound capture ended".to_string();
                    }
                },
                r = self.timing.recv_from(&mut tbuf) => if let Ok((n, from)) = r {
                    let got = self.clock.now();
                    if let Some(reply) = rtp::timing_reply(&tbuf[..n], got, self.clock.now()) {
                        let _ = self.timing.send_to(&reply, from).await;
                        media.timing_asks += 1;
                    }
                },
                r = self.control.recv_from(&mut cbuf) => if let Ok((n, from)) = r {
                    if let Some((first, count)) = rtp::resend_asked(&cbuf[..n]) {
                        for seq in (0..count.min(64)).map(|i| first.wrapping_add(i)) {
                            if let Some(p) = media.sent(seq) {
                                let _ = self.control.send_to(&rtp::resent(p), from).await;
                                media.resent += 1;
                            }
                        }
                    }
                },
                _ = sync_tick.tick() => media.sync(&self),
                _ = feedback_tick.tick(), if self.feedback => {
                    match self.rtsp.request("POST", Some("/feedback"), &[], None, &[]).await {
                        Ok(r) if r.code() == 200 => {}
                        Ok(r) => break format!("the device ended the session ({})", r.code()),
                        Err(e) => break format!("the device went away: {e}"),
                    }
                },
                Some(m) = next_event(&mut events) => {
                    eprintln!("[luch-win] {}: AirPlay event {}", self.name, m.start);
                },
                a = asks.recv() => match a {
                    Some((Ask::Stop, reply)) => {
                        self.teardown().await;
                        let _ = reply.send(Ok(json!({})));
                        break "stopped".to_string();
                    }
                    Some((Ask::Volume(v), reply)) => {
                        if let Some(l) = v["level"].as_f64() {
                            self.level = l.clamp(0.0, 100.0);
                            self.muted = false;
                        }
                        if let Some(s) = v["step"].as_f64() {
                            self.level = (self.level + 5.0 * s).clamp(0.0, 100.0);
                            self.muted = false;
                        }
                        if let Some(m) = v["muted"].as_bool() {
                            self.muted = m;
                        }
                        let r = self.send_volume().await.map(|_| self.volume_json()).map_err(|e| e.to_string());
                        let _ = reply.send(r);
                    }
                    None => {
                        self.teardown().await;
                        break "stopped".to_string();
                    }
                },
                _ = stats_tick.tick() => {
                    *stats.lock().unwrap() = media.stats(&self);
                },
            }
        };
        *stats.lock().unwrap() = media.stats(&self);
        why
    }

    /// A new delay (a group's D or the device's offset changed): from the next packet on. Once packets went, a `FLUSH`
    /// naming the next one (`RTP-Info`, as OwnTone's `airplay.c` and pyatv flush) makes the device drop what it holds
    /// rather than play it over the new time, and a marked sync tells it the new time at once.
    async fn retime(&mut self, d: Duration, media: &mut Media) {
        let was = self.delay;
        self.delay = d;
        if media.packets == 0 {
            return;
        }
        let seq = self.seq0.wrapping_add(media.packets as u16);
        let rtptime = media.rtp_of(self, media.sent_frames);
        let h = self.with_session(vec![("RTP-Info", format!("seq={seq};rtptime={rtptime}"))]);
        match self.rtsp.request("FLUSH", None, &h, None, &[]).await {
            Ok(r) if r.code() == 200 => {}
            Ok(r) => eprintln!("[luch-win] {}: FLUSH answered {}", self.name, r.code()),
            Err(e) => eprintln!("[luch-win] {}: FLUSH: {e}", self.name),
        }
        eprintln!(
            "[luch-win] {}: AirPlay delay {} -> {} ms",
            self.name,
            was.as_millis(),
            d.as_millis()
        );
        media.flushes += 1;
        media.mark = true;
        media.send_sync(self, true);
    }

    async fn teardown(&mut self) {
        let h = self.with_session(Vec::new());
        let _ = tokio::time::timeout(
            Duration::from_secs(2),
            self.rtsp.request("TEARDOWN", None, &h, None, &[]),
        )
        .await;
    }
}

/// The events connection: the device's own requests to us (`POST /command` with a property list), sealed with the
/// "Events" keys. Every request is answered 200 at once, as Apple's senders do; what it said is the caller's.
pub struct Events {
    s: TcpStream,
    /// None the old way: the events come plain.
    ch: Option<hap::Channel>,
    plain: Vec<u8>,
    buf: Vec<u8>,
}

impl Events {
    /// Connects to the device's `eventPort` (a few tries: it may open it a moment after answering), sealed with the
    /// pairing's `secret`, or plain without one (the old way).
    pub async fn connect(
        c: &rtsp::Client,
        port: u16,
        secret: Option<&[u8]>,
        t: &Target,
    ) -> Option<Events> {
        let addr = SocketAddr::new(c.peer.ip(), port);
        for _ in 0..3 {
            let sock = match addr {
                SocketAddr::V4(_) => tokio::net::TcpSocket::new_v4(),
                SocketAddr::V6(_) => tokio::net::TcpSocket::new_v6(),
            }
            .ok()?;
            if let Some(l) = t.local.filter(|l| l.is_ipv4() == addr.is_ipv4()) {
                sock.bind(SocketAddr::new(l, 0)).ok()?;
            }
            if let Ok(Ok(s)) =
                tokio::time::timeout(Duration::from_secs(2), sock.connect(addr)).await
            {
                return Some(Events {
                    s,
                    ch: secret.map(|s| hap::Channel::events(s, false)),
                    plain: Vec::new(),
                    buf: vec![0u8; 16 * 1024],
                });
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        None
    }

    /// The device's next request, answered; None once it closed the connection or sent what does not open. Safe to
    /// drop while waiting (in a `select!`): what was read stays for the next call.
    pub async fn next(&mut self) -> Option<rtsp::Message> {
        loop {
            match rtsp::parse(&self.plain) {
                Ok(Some((m, used))) => {
                    self.plain.drain(..used);
                    let cseq = m.header("CSeq").unwrap_or("0").to_string();
                    let ok = rtsp::write("RTSP/1.0 200 OK", &[("CSeq".into(), cseq)], &[]);
                    let ok = match &mut self.ch {
                        Some(ch) => ch.seal(&ok),
                        None => ok,
                    };
                    // A few dozen bytes on an idle socket: written whole without waiting (nothing to cancel halfway).
                    if self.s.try_write(&ok).ok() != Some(ok.len()) {
                        return None;
                    }
                    return Some(m);
                }
                Ok(None) => {}
                Err(_) => return None,
            }
            let n = match self.s.read(&mut self.buf).await {
                Ok(0) | Err(_) => return None,
                Ok(n) => n,
            };
            match &mut self.ch {
                Some(ch) => {
                    let opened = ch.open(&self.buf[..n]).ok()?;
                    self.plain.extend_from_slice(&opened);
                }
                None => self.plain.extend_from_slice(&self.buf[..n]),
            }
        }
    }
}

/// The next request on `e` (pending forever without one); None once it closed, and `e` is then dropped.
pub async fn next_event(e: &mut Option<Events>) -> Option<rtsp::Message> {
    let Some(ev) = e.as_mut() else {
        return std::future::pending().await;
    };
    let m = ev.next().await;
    if m.is_none() {
        *e = None;
    }
    m
}

/// What a `POST /command` on the events connection says: its property list, and inside `params.data` the command of
/// a media stream (pyatv `decode_video_command`), else the list itself (`{type, value}` of a mirroring session).
pub fn event_body(m: &rtsp::Message) -> Option<Plist> {
    let outer = plist::decode(&m.body).ok()?;
    match outer
        .get("params")
        .and_then(|p| p.get("data"))
        .and_then(Plist::as_data)
    {
        Some(inner) => plist::decode(inner).ok(),
        None => Some(outer),
    }
}

fn uuid_like() -> String {
    hap::new_identity().0
}

/// The fixed Curve25519 key OwnTone's raop.c and pyatv send in `auth-setup`.
const AUTH_SETUP_KEY: [u8; 32] = [
    0x59, 0x02, 0xed, 0xe9, 0x0d, 0x4e, 0xf2, 0xbd, 0x4c, 0xb6, 0x8a, 0x63, 0x30, 0x03, 0x82, 0x07,
    0xa9, 0x4d, 0xbd, 0x50, 0xd8, 0xaa, 0x46, 0x5b, 0x5d, 0x8c, 0x01, 0x2a, 0x0c, 0x7e, 0x1d, 0x4e,
];

/// The packets of a session: what was captured, cut into packets as it comes, the last ones kept for resending.
struct Media {
    pending: Vec<u8>,
    /// Frames captured so far, and packetized.
    captured: u64,
    sent_frames: u64,
    heard: rtp::Heard,
    backlog: VecDeque<(u16, Vec<u8>)>,
    synced: bool,
    /// The next packet starts a stream (the first, or the first after a `FLUSH`): the RTP marker.
    mark: bool,
    flushes: u64,
    packets: u64,
    resent: u64,
    timing_asks: u64,
    late_ms: f64,
    /// Packets at the last stats, and when: the rate since.
    counted: (Instant, u64),
}

const BACKLOG: usize = 512;

impl Media {
    fn new(_s: &Session) -> Media {
        Media {
            pending: Vec::new(),
            captured: 0,
            sent_frames: 0,
            heard: rtp::Heard::default(),
            backlog: VecDeque::new(),
            synced: false,
            mark: true,
            flushes: 0,
            packets: 0,
            resent: 0,
            timing_asks: 0,
            late_ms: 0.0,
            counted: (Instant::now(), 0),
        }
    }

    fn rtp_of(&self, s: &Session, frame: u64) -> u32 {
        s.rtp0.wrapping_add(frame as u32)
    }

    fn take(&mut self, c: Chunk, s: &Session) {
        if c.delay.is_some() {
            self.heard.exact = true;
        }
        self.heard.arrived(self.captured, c.at);
        self.captured += (c.pcm.len() / rtp::FRAME_BYTES) as u64;
        self.pending.extend_from_slice(&c.pcm);
        while self.pending.len() >= rtp::PAYLOAD {
            let payload: Vec<u8> = self.pending.drain(..rtp::PAYLOAD).collect();
            if !self.synced {
                self.send_sync(s, true);
            }
            let seq = s.seq0.wrapping_add(self.packets as u16);
            let h = rtp::header(
                std::mem::take(&mut self.mark),
                seq,
                self.rtp_of(s, self.sent_frames),
                s.ssrc,
            );
            let p = match &s.aes {
                Some((key, iv)) => {
                    let mut alac = super::screen::alac_verbatim(&payload);
                    fairplay::cbc_encrypt(key, iv, &mut alac);
                    [&h[..], &alac].concat()
                }
                None => rtp::audio(&h, &payload, s.key.as_ref(), self.packets),
            };
            let _ = s.data.try_send(&p);
            self.backlog.push_back((seq, p));
            if self.backlog.len() > BACKLOG {
                self.backlog.pop_front();
            }
            self.packets += 1;
            self.sent_frames += rtp::FRAMES as u64;
        }
        // How late the newest frame is told to play, against now: the margin the device has.
        if let Some(t) = self.heard.when(self.sent_frames) {
            let play = t + s.delay;
            self.late_ms = play.saturating_duration_since(Instant::now()).as_secs_f64() * 1000.0;
        }
    }

    fn sent(&self, seq: u16) -> Option<&[u8]> {
        self.backlog
            .iter()
            .find(|(s, _)| *s == seq)
            .map(|(_, p)| p.as_slice())
    }

    fn send_sync(&mut self, s: &Session, first: bool) {
        let frame = self.sent_frames;
        let Some(heard) = self.heard.when(frame) else {
            return;
        };
        let play = heard + s.delay;
        let ntp = s.clock.at(play.checked_sub(s.extra).unwrap_or(play));
        let p = rtp::sync(
            first,
            self.rtp_of(s, frame),
            ntp,
            self.rtp_of(s, frame)
                .wrapping_add((s.delay.as_secs_f64() * rtp::RATE as f64) as u32),
        );
        let _ = s.control.try_send_to(&p, s.their_control);
        self.synced = true;
    }

    fn sync(&mut self, s: &Session) {
        if self.synced {
            self.send_sync(s, false);
        }
    }

    /// As a show's `Stats`: `sender` with the packets a second (`fps`, as luchctl waits for a show's first
    /// frames) and the bitrate, and `airplay`: the way, the delay, how early the newest packet went out, what was
    /// sent again, the device's clock requests, the volume.
    fn stats(&mut self, s: &Session) -> Value {
        let secs = self.counted.0.elapsed().as_secs_f64().max(0.001);
        let fps = (self.packets - self.counted.1) as f64 / secs;
        self.counted = (Instant::now(), self.packets);
        let packet_bits = 8.0 * (12 + rtp::PAYLOAD + if s.key.is_some() { 24 } else { 0 }) as f64;
        json!({
            "sender": {"fps": fps.round() as u64, "mbps": (fps * packet_bits / 1e5).round() / 10.0,
                       "encoder": if s.aes.is_some() { "alac" } else { "pcm" }},
            "airplay": {
                "proto": s.proto.as_str(),
                "pairing": s.how,
                "delay_ms": s.delay.as_millis() as u64,
                "timed": if self.heard.exact { "pts" } else { "arrival" },
                "flushes": self.flushes,
                "margin_ms": (self.late_ms * 10.0).round() / 10.0,
                "packets": self.packets,
                "resent": self.resent,
                "timing_asks": self.timing_asks,
                "volume": s.volume_json(),
            },
        })
    }
}

#[cfg(test)]
mod backoff_tests {
    use super::*;

    /// Only HomeKit's backoff with its delay keeps a code through it; too many tries, or no delay, is the lockout.
    #[test]
    fn only_a_backoff_with_its_delay_keeps_the_code() {
        let m2 = |items: &[(u8, &[u8])]| tlv::write(items);
        let (st, e, d) = (tlv::STATE, tlv::ERROR, tlv::RETRY_DELAY);
        assert_eq!(
            backoff_in(&m2(&[(st, &[2]), (e, &[3]), (d, &[30])])),
            Some(Duration::from_secs(30))
        );
        assert_eq!(
            backoff_in(&m2(&[(st, &[2]), (e, &[3]), (d, &[0])])),
            Some(Duration::from_secs(1))
        );
        assert_eq!(backoff_in(&m2(&[(st, &[2]), (e, &[3])])), None);
        assert_eq!(backoff_in(&m2(&[(st, &[2]), (e, &[5]), (d, &[30])])), None);
        assert_eq!(backoff_in(&m2(&[(st, &[2]), (e, &[7])])), None);
    }
}
