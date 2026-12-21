//! A fake AirPlay receiver for the tests, strict where real ones are: it answers `/info`, pairs the HomeKit way
//! (transient, with a code it "shows" after `/pair-pin-start`, with a password; or refuses as a Mac does for other
//! people's devices, 403), seals RTSP after pairing, takes `SETUP` of a session and of a realtime stream (checking the
//! keys a real one needs), opens the audio with the stream key and the header as AAD, asks the sender's timing port
//! for the time, takes syncs, asks for a lost packet again, sends an event on its events port, and speaks AirPlay 1
//! (ANNOUNCE with a digest password, SETUP with a Transport header). Everything it got is in its `Log`.
//!
//! As a TV (`Config::tv`, an Apple TV on tvOS 26 as tvpipe's spec describes it): screen mirroring (a session with
//! `isScreenMirroringSession`, the sound's SETUP with its ChaCha20 key, the picture's SETUP type 110 answered with a
//! TCP port where each 128-byte header is checked, codec packets read as they are, frames opened with the key from
//! the pairing and the header as AAD, heartbeats counted; `/feedback`; a `forceKeyFrame` event) and the play queue
//! (a remote-control stream type 130, `/command`s opened from `params.data`, the link fetched with a `Range` as a TV
//! does, `playbackState` events and answers to `playbackInfo`).
//!
//! The old way (`Config::old_way`, an Apple TV 3 or a projector's AirPlay receiver, UxPlay's handlers): no HomeKit;
//! the raw pair-setup and pair-verify (`X-Apple-PD: 1` checked), FairPlay's `/fp-setup` (m1 checked, m2 of its own SAP,
//! m3's exchange value checked, m4), the RTSP plain, the session's `SETUP` with `ekey` (its HMAC checked, the key taken
//! out and hashed with the pairing's secret as a receiver does) and `eiv`; the sound opened with AES-CBC, the picture
//! with the stream's AES-CTR, the events plain.

use std::{
    collections::BTreeMap,
    net::SocketAddr,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream, UdpSocket},
};

use super::{
    fairplay,
    hap::{self, device},
    md5,
    plist::{self, Plist},
    rtp, rtsp,
};

#[derive(Clone, Debug, PartialEq)]
pub enum Pairing {
    /// Anyone on the network: transient pairing.
    Transient,
    /// Shows this code after `/pair-pin-start`; refuses a transient pairing with 470.
    Code(String),
    /// Wants this password (statusFlags 0x80) for pair-setup.
    Password(String),
    /// Refuses this sender: 403 to any pairing (a Mac allowing only its own user).
    Refuse,
}

#[derive(Clone, Debug)]
pub struct Config {
    pub raop: bool,
    pub pairing: Pairing,
    /// AirPlay 1: the password of the digest.
    pub raop_password: Option<String>,
    pub busy: bool,
    /// Drop this packet (by its index in the stream) once, and ask for it again.
    pub lose: Option<u64>,
    /// A TV that mirrors and plays links (features 0, 1, 7, 9, 48, 49), else a speaker.
    pub tv: bool,
    /// A TV that takes a mirroring session only with the sound's SETUP (455 to one without streams), and RECORD
    /// only once the streams are set up.
    pub media_first: bool,
    /// An LG TV: answers the sound's SETUP only once its timing request is answered.
    pub clock_first: bool,
    /// The old way: FairPlay, no HomeKit (with `tv`, a projector's AirPlay receiver).
    pub old_way: bool,
    /// Its screen's size in `/info` (1280x720): a small one keeps a test's stills cheap.
    pub screen: (u32, u32),
    /// RAOP's SETUP answered 200 with no Transport, as XGIMI's AirPlay server does (it wants FairPlay).
    pub no_transport: bool,
    /// The old way with the raw pairing (feature 27); without it, the key from `ekey` is used as it is.
    pub raw_pairing: bool,
    /// The mode its m2 picks (0-3).
    pub fp_mode: u8,
    /// Ends this many sessions by closing the connection at their `ends_at`th `/feedback`: at the first, an
    /// Android TV behind its screensaver (XGIMI's "closed the connection at POST").
    pub ends: u32,
    pub ends_at: u32,
    /// The session's SETUP answered 200 with no body (LUCH-48: "SETUP: not a binary property list"): no events port,
    /// no timing port, nothing to say.
    pub empty_setup: bool,
    /// The sound's SETUP in a screen session answered 200 with no body (LUCH-72: "the sound's SETUP: not a binary
    /// property list"): no ports for the sound.
    pub empty_audio_setup: bool,
    /// A TV that locks pair-setup out after a wrong code (HomeKit's backoff): every pair-setup M1 for this many
    /// seconds after it is answered with error 3 and this retry delay.
    pub lock_after_wrong: Option<u8>,
    /// A code TV that says so in its `/info` (status flag 3); without it, as an LG says it: "pair once" (flag 9),
    /// a transient pairing refused with 470, the code shown after `/pair-pin-start`.
    pub pin_in_info: bool,
    /// Locked out like that from its start for this many seconds (wrong codes before), with `lock_after_wrong` or
    /// `throttle`.
    pub locked_at_start: Option<u8>,
    /// The `statusFlags` its `/info` says instead of the pairing's own (an LG: 0x244, "pair once", no PIN bit).
    pub flags: Option<u64>,
    /// A transient pair-setup is checked against its code, not refused with 470: its M3 with the fixed code is a
    /// wrong code, counted (and locking out) as one.
    pub transient_is_a_try: bool,
    /// HomeKit's throttle as an LG keeps it (luchd 0.7.3's field log): each code shown (`/pair-pin-start`) and each
    /// wrong code is a try; after the nth try since the last pairing, pair-setup M1 is answered with a backoff for
    /// 2^(n-1) seconds (1, 2, 4, 8...). A pairing done starts it over.
    pub throttle: bool,
    /// Another maker's TV in its `/info` (an LG): features 26 and 51 too, manufacturer "LG Electronics".
    pub other_maker: bool,
    /// A pairing step it gets wrong (hap::device::Fault): `/pair-pin-start`, M2, M4, M6, pair-verify's M2 or M4.
    pub fault: Option<device::Fault>,
}

impl Config {
    /// An LG webOS TV with AirPlay 2 (a 50UK6550PLD, as the field reports show it; luchd's `Config::lg`): a TV that
    /// mirrors, "pair once" in its status flags and no PIN bit, a code shown on `/pair-pin-start`, a transient try
    /// taken as a wrong code, and HomeKit's doubling throttle (`throttle`). `locked`: it refuses tries that long from
    /// the start.
    pub fn lg(code: &str, locked: Option<u8>) -> Config {
        Config {
            pairing: Pairing::Code(code.into()),
            tv: true,
            lose: None,
            clock_first: true,
            pin_in_info: false,
            flags: Some(0x244),
            transient_is_a_try: true,
            throttle: true,
            other_maker: true,
            locked_at_start: locked,
            ..Default::default()
        }
    }
}

/// A try counted by a throttling TV (`Config::throttle`): M1 waits 2^(n-1) s after the nth.
fn throttled(l: &mut Log) {
    l.tries += 1;
    let until = Instant::now() + std::time::Duration::from_secs(1 << (l.tries - 1).min(16));
    l.locked_until = Some(l.locked_until.map_or(until, |u| u.max(until)));
}

impl Default for Config {
    fn default() -> Self {
        Config {
            raop: false,
            pairing: Pairing::Transient,
            raop_password: None,
            busy: false,
            lose: Some(5),
            tv: false,
            media_first: false,
            clock_first: false,
            old_way: false,
            no_transport: false,
            screen: (1280, 720),
            raw_pairing: true,
            fp_mode: 3,
            ends: 0,
            ends_at: 1,
            empty_setup: false,
            empty_audio_setup: false,
            lock_after_wrong: None,
            pin_in_info: true,
            locked_at_start: None,
            flags: None,
            transient_is_a_try: false,
            throttle: false,
            other_maker: false,
            fault: None,
        }
    }
}

#[derive(Default, Debug)]
pub struct Log {
    pub requests: Vec<String>,
    pub pin_shown: bool,
    /// Each `/pair-pin-start` (each a new code on the screen), each pair-setup M1, and each wrong code at M3.
    pub pin_starts: u32,
    pub setup_m1s: u32,
    /// The transient ones of them.
    pub transient_m1s: u32,
    pub wrong_codes: u32,
    /// Tries counted since the last pairing (`Config::throttle`).
    pub tries: u32,
    /// Until when it refuses pair-setup (`Config::lock_after_wrong`).
    pub locked_until: Option<Instant>,
    pub paired: Vec<(Vec<u8>, [u8; 32])>,
    pub setup_session: Option<Plist>,
    pub setup_stream: Option<Plist>,
    pub announce: Option<String>,
    /// Opened audio payloads by RTP sequence number, and their RTP times.
    pub audio: BTreeMap<u16, (u32, Vec<u8>)>,
    pub first_marker: Option<bool>,
    pub syncs: Vec<[u8; 20]>,
    /// `FLUSH`es, by their `RTP-Info`.
    pub flushes: Vec<String>,
    /// Packets with the RTP marker (the first of a stream, the first after a `FLUSH`), by sequence number.
    pub marked: Vec<u16>,
    pub timing_answered: u32,
    /// Each clock exchange: when the request went and the answer came (our clock), and the sender's NTP times in it
    /// (received, sent).
    pub clock: Vec<(Instant, Instant, u64, u64)>,
    pub resent: Vec<u16>,
    pub volumes: Vec<String>,
    pub event_answered: bool,
    pub teardown: bool,
    /// The old way's AirPlay 1 video: the link `POST /play` named.
    pub played: Option<String>,
    pub bad_packets: u32,
    /// The picture's SETUP, and what came on its connection: codec packets (header, payload), frames opened
    /// (header, access unit), heartbeats, headers that were wrong and frames that did not open.
    pub setup_video: Option<Plist>,
    pub codec_packets: Vec<([u8; 128], Vec<u8>)>,
    pub frames: Vec<([u8; 128], Vec<u8>)>,
    pub heartbeats: u32,
    pub bad_frames: Vec<String>,
    /// The play queue's commands, opened, and the link's bytes as the TV fetched them (status, body).
    pub commands: Vec<Plist>,
    pub fetched: Vec<(u16, Vec<u8>)>,
    /// When the first SETUP came.
    pub first_setup: Option<Instant>,
    /// The events connection's, for a test to say something on it.
    pub events: Option<tokio::sync::mpsc::UnboundedSender<Plist>>,
    /// The old way: FairPlay's setups done, the raw pairing done, and the key and IV the media were opened with.
    pub fp_setups: u32,
    pub raw_paired: bool,
    pub fair: Option<([u8; 16], [u8; 16])>,
    /// Sessions it ended (`Config::ends`).
    pub ended: u32,
}

/// How the fake opens the sound.
#[derive(Clone, Copy)]
enum Key {
    Plain,
    Pairing([u8; 32]),
    FairPlay([u8; 16], [u8; 16]),
}

pub struct Fake {
    pub addr: SocketAddr,
    pub log: Arc<Mutex<Log>>,
    /// The device's own pairing identity.
    pub id: Vec<u8>,
}

impl Fake {
    /// Sends `e` on the last events connection, as the device would.
    pub fn event(&self, e: Plist) {
        if let Some(tx) = &self.log.lock().unwrap().events {
            let _ = tx.send(e);
        }
    }

    pub async fn start(cfg: Config) -> Fake {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        let log = Arc::new(Mutex::new(Log::default()));
        if let Some(secs) = cfg.locked_at_start {
            log.lock().unwrap().locked_until =
                Some(Instant::now() + std::time::Duration::from_secs(secs as u64));
        }
        let id = b"AA:BB:CC:00:11:22".to_vec();
        let seed = hap::random::<32>();
        let (log2, id2) = (log.clone(), id.clone());
        tokio::spawn(async move {
            while let Ok((s, _)) = l.accept().await {
                let (cfg, log, id) = (cfg.clone(), log2.clone(), id2.clone());
                tokio::spawn(async move { Conn::new(cfg, log, id, seed).serve(s).await });
            }
        });
        Fake { addr, log, id }
    }
}

struct Conn {
    cfg: Config,
    log: Arc<Mutex<Log>>,
    setup: device::SetupServer,
    verify: device::VerifyServer,
    chan: Option<hap::Channel>,
    secret: Option<Vec<u8>>,
    nonce: String,
    authorized: bool,
    /// Events to send on the events connection.
    events: Option<tokio::sync::mpsc::UnboundedSender<Plist>>,
    /// The old way: its raw pairing, its FairPlay SAP, the media's key and IV once `ekey` came.
    raw: hap::raw::Server,
    fp: fairplay::device::Sap,
    fair: Option<([u8; 16], [u8; 16])>,
}

impl Conn {
    fn new(cfg: Config, log: Arc<Mutex<Log>>, id: Vec<u8>, seed: [u8; 32]) -> Conn {
        let code = match &cfg.pairing {
            Pairing::Code(c) | Pairing::Password(c) => c.as_bytes().to_vec(),
            _ => b"0000".to_vec(),
        };
        let fp_mode = cfg.fp_mode;
        let mut setup = device::SetupServer::new(&code, &id, seed);
        setup.fault = cfg.fault;
        let mut verify = device::VerifyServer::new(&id, seed);
        verify.fault = cfg.fault;
        Conn {
            setup,
            verify,
            cfg,
            log,
            chan: None,
            secret: None,
            nonce: "5f2a9c".into(),
            authorized: false,
            events: None,
            raw: hap::raw::Server::new(seed),
            fp: fairplay::device::Sap::new(fp_mode),
            fair: None,
        }
    }

    async fn serve(mut self, mut s: TcpStream) {
        let mut plain = Vec::new();
        let mut buf = vec![0u8; 65536];
        let mut sender_ports: (u16, u16) = (0, 0); // timing, control
        let mut feedbacks = 0u32;
        loop {
            let n = match s.read(&mut buf).await {
                Ok(0) | Err(_) => return,
                Ok(n) => n,
            };
            match &mut self.chan {
                Some(c) => plain.extend(c.open(&buf[..n]).expect("a sealed request that opens")),
                None => plain.extend_from_slice(&buf[..n]),
            }
            while let Some((m, used)) = rtsp::parse(&plain).unwrap() {
                plain.drain(..used);
                let (method, target) = m.method();
                let (method, target) = (method.to_string(), target.to_string());
                self.log
                    .lock()
                    .unwrap()
                    .requests
                    .push(format!("{method} {target}"));
                if (method.as_str(), target.as_str()) == ("POST", "/feedback") {
                    feedbacks += 1;
                    let mut l = self.log.lock().unwrap();
                    if feedbacks == self.cfg.ends_at && l.ended < self.cfg.ends {
                        l.ended += 1;
                        return;
                    }
                }
                let cseq = m.header("CSeq").unwrap_or("0").to_string();
                let (code, headers, body, seal_after) = self
                    .answer(&m, &method, &target, &s, &mut sender_ports)
                    .await;
                let mut h = vec![
                    ("CSeq".to_string(), cseq),
                    ("Server".into(), "AirTunes/fake".into()),
                ];
                h.extend(headers);
                let reason = match code {
                    200 => "OK",
                    401 => "Unauthorized",
                    403 => "Forbidden",
                    453 => "Not Enough Bandwidth",
                    470 => "Connection Authorization Required",
                    _ => "Error",
                };
                let out = rtsp::write(&format!("RTSP/1.0 {code} {reason}"), &h, &body);
                let wire = match &mut self.chan {
                    Some(c) => c.seal(&out),
                    None => out,
                };
                if s.write_all(&wire).await.is_err() {
                    return;
                }
                if let Some(secret) = seal_after {
                    self.chan = Some(hap::Channel::new(&secret, true));
                    self.secret = Some(secret);
                }
                if method == "TEARDOWN" {
                    self.log.lock().unwrap().teardown = true;
                }
            }
        }
    }

    #[allow(clippy::type_complexity)]
    async fn answer(
        &mut self,
        m: &rtsp::Message,
        method: &str,
        target: &str,
        s: &TcpStream,
        ports: &mut (u16, u16),
    ) -> (u16, Vec<(String, String)>, Vec<u8>, Option<Vec<u8>>) {
        let ok = |body: Vec<u8>| (200, Vec::new(), body, None);
        let peer = s.peer_addr().unwrap();
        match (method, target) {
            // XGIMI's AirPlay 1 video (APS, 2026-12-06): `/play` with a binary plist, plays; `/playback-info` says
            // only `readyToPlay` 0 throughout, as an XML plist.
            ("POST", "/play") if self.cfg.old_way => {
                let p = plist::decode(&m.body).ok();
                self.log.lock().unwrap().played = p
                    .as_ref()
                    .and_then(|p| p.get("Content-Location"))
                    .and_then(Plist::as_str)
                    .map(String::from);
                ok(Vec::new())
            }
            ("GET", "/playback-info") if self.cfg.old_way => {
                ok(b"<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
<plist version=\"1.0\">\n<dict>\n<key>readyToPlay</key>\n<integer>0</integer>\n<key>uuid</key>\n\
<string>(null)</string>\n</dict>\n</plist>\n"
                    .to_vec())
            }
            ("POST", t)
                if self.cfg.old_way
                    && (t.starts_with("/rate") || t.starts_with("/scrub") || t == "/stop") =>
            {
                ok(Vec::new())
            }
            ("GET", "/info") => {
                let mut flags = 0u64;
                match &self.cfg.pairing {
                    Pairing::Code(_) if self.cfg.pin_in_info => flags |= 1 << 3,
                    Pairing::Code(_) => flags |= 1 << 9,
                    Pairing::Password(_) => flags |= 1 << 7,
                    Pairing::Refuse => flags |= 1 << 9,
                    Pairing::Transient => {}
                }
                if let Some(f) = self.cfg.flags {
                    flags = f;
                }
                if self.cfg.busy {
                    flags |= 1 << 17;
                }
                if self.cfg.old_way {
                    // XGIMI's: AirTunes/220.68, an "AppleTV3,2" (features 0x527FFFF7,0x1E; 27 in its RAOP `ft`).
                    let mut f: u64 = 0x1E_527F_FFF7;
                    if self.cfg.raw_pairing {
                        f |= 1 << 27;
                    }
                    return ok(plist::encode(&Plist::dict([
                        ("statusFlags", flags.into()),
                        ("name", "Projector".into()),
                        ("model", "AppleTV3,2".into()),
                        ("deviceID", "AA:BB:CC:00:11:22".into()),
                        ("features", Plist::Int(f as i128)),
                        ("sourceVersion", "220.68".into()),
                    ])));
                }
                if self.cfg.tv {
                    let mut f: u64 = 1 | 1 << 1 | 1 << 7 | 1 << 9 | 1 << 48 | 1 << 49;
                    let (model, maker) = if self.cfg.other_maker {
                        f |= 1 << 26 | 1 << 51;
                        ("50UK6550PLD", "LG Electronics")
                    } else {
                        ("AppleTV14,1", "Apple Inc.")
                    };
                    return ok(plist::encode(&Plist::dict([
                        ("statusFlags", flags.into()),
                        ("name", "Living room TV".into()),
                        ("model", model.into()),
                        ("manufacturer", maker.into()),
                        ("deviceID", "AA:BB:CC:00:11:22".into()),
                        ("features", Plist::Int(f as i128)),
                        ("initialVolume", Plist::Real(-15.0)),
                        (
                            "displays",
                            Plist::Array(vec![Plist::dict([
                                ("widthPixels", (self.cfg.screen.0 as u64).into()),
                                ("heightPixels", (self.cfg.screen.1 as u64).into()),
                                ("widthPixelsMax", 3840u64.into()),
                                ("heightPixelsMax", 2160u64.into()),
                                ("maxFPS", 60u64.into()),
                            ])]),
                        ),
                    ])));
                }
                ok(plist::encode(&Plist::dict([
                    ("statusFlags", flags.into()),
                    ("name", "Fake speaker".into()),
                    ("model", "AudioAccessory5,1".into()),
                ])))
            }
            ("POST", "/pair-pin-start") if self.cfg.fault == Some(device::Fault::PinStart) => {
                (500, Vec::new(), Vec::new(), None)
            }
            ("POST", "/pair-pin-start") => match self.cfg.pairing {
                Pairing::Code(_) => {
                    let mut l = self.log.lock().unwrap();
                    l.pin_shown = true;
                    l.pin_starts += 1;
                    if self.cfg.throttle {
                        throttled(&mut l);
                    }
                    ok(Vec::new())
                }
                _ => (403, Vec::new(), Vec::new(), None),
            },
            ("POST", "/pair-setup") if self.cfg.old_way => {
                if !self.cfg.raw_pairing {
                    return (404, Vec::new(), Vec::new(), None);
                }
                match self.raw.setup(&m.body) {
                    Ok(b) => ok(b),
                    Err(e) => panic!("{e}"),
                }
            }
            ("POST", "/pair-verify") if self.cfg.old_way => {
                assert_eq!(
                    m.header("X-Apple-PD"),
                    Some("1"),
                    "a raw pair-verify without X-Apple-PD"
                );
                match self.raw.verify(&m.body) {
                    Ok(b) => {
                        if self.raw.secret.is_some() {
                            self.log.lock().unwrap().raw_paired = true;
                        }
                        ok(b)
                    }
                    Err(e) => panic!("{e}"),
                }
            }
            ("POST", "/fp-setup") if self.cfg.old_way => {
                assert_eq!(
                    m.header("X-Apple-ET"),
                    Some("32"),
                    "fp-setup without X-Apple-ET: 32"
                );
                let r = match m.body.len() {
                    16 => self.fp.m2(&m.body),
                    164 => self.fp.m4(&m.body),
                    n => Err(format!("an fp-setup of {n} bytes")),
                };
                self.log.lock().unwrap().fp_setups += 1;
                ok(r.unwrap_or_else(|e| panic!("{e}")))
            }
            ("POST", "/pair-setup") => {
                if self.cfg.pairing == Pairing::Refuse {
                    return (403, Vec::new(), Vec::new(), None);
                }
                let items = super::tlv::read(&m.body).unwrap();
                let transient = super::tlv::get(&items, super::tlv::FLAGS) == Some(&[0x10][..]);
                let m1 = super::tlv::get(&items, super::tlv::STATE) == Some(&[1][..]);
                if m1 {
                    let mut l = self.log.lock().unwrap();
                    l.setup_m1s += 1;
                    l.transient_m1s += transient as u32;
                    if let Some(until) = l.locked_until {
                        let now = Instant::now();
                        if now < until {
                            // Its retry delay: what is left of the lockout, in whole seconds.
                            let left = (until - now).as_millis().div_ceil(1000).clamp(1, 255) as u8;
                            let out = super::tlv::write(&[
                                (super::tlv::STATE, &[2]),
                                (super::tlv::ERROR, &[super::tlv::ERR_BACKOFF]),
                                (super::tlv::RETRY_DELAY, &[left]),
                            ]);
                            return (200, Vec::new(), out, None);
                        }
                    }
                }
                if transient
                    && self.cfg.pairing != Pairing::Transient
                    && !self.cfg.transient_is_a_try
                {
                    return (470, Vec::new(), Vec::new(), None);
                }
                // A TV that takes a transient try as one with its code: the flag is not heard, the code is its own.
                let body = if transient && self.cfg.transient_is_a_try {
                    let rest: Vec<(u8, &[u8])> = items
                        .iter()
                        .filter(|(t, _)| *t != super::tlv::FLAGS)
                        .map(|(t, v)| (*t, v.as_slice()))
                        .collect();
                    super::tlv::write(&rest)
                } else {
                    m.body.clone()
                };
                let (out, controller) = self.setup.step(&body);
                let items = super::tlv::read(&out).unwrap();
                let state = super::tlv::get(&items, super::tlv::STATE).map(|s| s[0]);
                let failed = super::tlv::get(&items, super::tlv::ERROR).is_some();
                if failed && state == Some(4) {
                    let mut l = self.log.lock().unwrap();
                    l.wrong_codes += 1;
                    if self.cfg.throttle {
                        throttled(&mut l);
                    }
                    if let Some(secs) = self.cfg.lock_after_wrong {
                        l.locked_until =
                            Some(Instant::now() + std::time::Duration::from_secs(secs as u64));
                    }
                }
                if let Some(c) = controller {
                    let mut l = self.log.lock().unwrap();
                    l.paired.push(c);
                    l.tries = 0;
                }
                let seal = (state == Some(4) && !failed && self.setup.transient)
                    .then(|| self.setup.key.clone().unwrap());
                (200, Vec::new(), out, seal)
            }
            ("POST", "/pair-verify") => {
                let known = self.log.lock().unwrap().paired.clone();
                let out = self.verify.step(&m.body, &known);
                let secret = self.verify.secret.take();
                (200, Vec::new(), out, secret)
            }
            ("SETUP", _) if self.cfg.raop && self.cfg.no_transport => {
                (200, Vec::new(), Vec::new(), None)
            }
            ("SETUP", _) if self.cfg.raop => {
                let tr = m.header("Transport").unwrap_or("");
                *ports = (
                    rtsp::transport_option(tr, "timing_port").unwrap(),
                    rtsp::transport_option(tr, "control_port").unwrap(),
                );
                let (data, control, timing) = self.media(peer, *ports, Key::Plain).await;
                (
                    200,
                    vec![
                        (
                            "Transport".into(),
                            format!(
                                "RTP/AVP/UDP;unicast;mode=record;server_port={data};control_port={control};\
                                 timing_port={timing}"
                            ),
                        ),
                        ("Session".into(), "1".into()),
                    ],
                    Vec::new(),
                    None,
                )
            }
            ("SETUP", _) => {
                assert!(
                    self.chan.is_some() != self.cfg.old_way,
                    "SETUP on a sealed connection the old way, or before pairing sealed it"
                );
                let p = plist::decode(&m.body).expect("SETUP with a binary plist");
                if self.cfg.old_way {
                    self.fair_keys(&p);
                }
                self.log
                    .lock()
                    .unwrap()
                    .first_setup
                    .get_or_insert_with(Instant::now);
                let kind = p
                    .get("streams")
                    .and_then(Plist::as_array)
                    .and_then(|a| a.first())
                    .and_then(|s| s.get("type"))
                    .and_then(Plist::as_u64);
                if kind == Some(110) {
                    return ok(self.video(&p).await);
                }
                if kind == Some(130) {
                    let st = &p.get("streams").and_then(Plist::as_array).unwrap()[0];
                    assert_eq!(st.get("controlType").and_then(Plist::as_u64), Some(1));
                    assert_eq!(
                        st.get("channelID").and_then(Plist::as_str),
                        Some("AA:BB:CC:00:11:22-RCS-2")
                    );
                    assert!(st.get("clientUUID").is_some() && st.get("clientTypeUUID").is_some());
                    return ok(plist::encode(&Plist::dict([(
                        "streams",
                        Plist::Array(vec![Plist::dict([
                            ("type", 130u64.into()),
                            ("streamID", 7u64.into()),
                        ])]),
                    )])));
                }
                if let Some(streams) = p.get("streams") {
                    let st = &streams.as_array().unwrap()[0];
                    for k in ["type", "ct", "spf", "sr", "controlPort", "audioFormat"] {
                        assert!(st.get(k).is_some(), "a stream without {k}");
                    }
                    assert_eq!(st.get("type").and_then(Plist::as_u64), Some(96));
                    let key = match (st.get("shk"), self.fair) {
                        (Some(Plist::Data(d)), None) => {
                            Key::Pairing(d.as_slice().try_into().unwrap())
                        }
                        (None, Some((k, iv))) => {
                            // The old way: ALAC, keyed by the session's key.
                            assert_eq!(st.get("ct").and_then(Plist::as_u64), Some(2));
                            assert_eq!(
                                st.get("audioFormat").and_then(Plist::as_u64),
                                Some(0x40000)
                            );
                            Key::FairPlay(k, iv)
                        }
                        (Some(_), Some(_)) => panic!("shk on a plain connection, the old way"),
                        _ => panic!("a stream without a key"),
                    };
                    ports.1 = st.get("controlPort").and_then(Plist::as_u64).unwrap() as u16;
                    if self.cfg.clock_first {
                        let sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
                        let mut ask = [0u8; 32];
                        ask[..2].copy_from_slice(&[0x80, 0xd2]);
                        sock.send_to(&ask, ("127.0.0.1", ports.0)).await.unwrap();
                        let mut reply = [0u8; 64];
                        let wait = std::time::Duration::from_secs(2);
                        if tokio::time::timeout(wait, sock.recv_from(&mut reply))
                            .await
                            .is_err()
                        {
                            return (500, Vec::new(), Vec::new(), None);
                        }
                    }
                    self.log.lock().unwrap().setup_stream = Some(p.clone());
                    if self.cfg.empty_audio_setup {
                        return (200, Vec::new(), Vec::new(), None);
                    }
                    // Media first: the session's keys come with the sound's SETUP.
                    let mut answer = Vec::new();
                    if let Some(tp) = p.get("timingPort").and_then(Plist::as_u64) {
                        for k in [
                            "deviceID",
                            "sessionUUID",
                            "timingProtocol",
                            "isScreenMirroringSession",
                        ] {
                            assert!(p.get(k).is_some(), "a media-first SETUP without {k}");
                        }
                        ports.0 = tp as u16;
                        self.log.lock().unwrap().setup_session = Some(p.clone());
                        let ev = self.events().await;
                        answer.push(("eventPort".to_string(), Plist::from(ev as u64)));
                    }
                    let (data, control, _) = self.media(peer, *ports, key).await;
                    answer.push((
                        "streams".into(),
                        Plist::Array(vec![Plist::dict([
                            ("type", 96u64.into()),
                            ("dataPort", (data as u64).into()),
                            ("controlPort", (control as u64).into()),
                        ])]),
                    ));
                    ok(plist::encode(&Plist::Dict(answer)))
                } else {
                    for k in ["deviceID", "sessionUUID", "timingPort", "timingProtocol"] {
                        assert!(p.get(k).is_some(), "a session SETUP without {k}");
                    }
                    if self.cfg.old_way {
                        assert!(
                            self.fair.is_some(),
                            "the old way's session SETUP without ekey and eiv"
                        );
                    }
                    if p.get("isScreenMirroringSession").and_then(Plist::as_bool) == Some(true) {
                        if self.cfg.media_first {
                            return (455, Vec::new(), Vec::new(), None);
                        }
                        for k in ["sourceVersion", "macAddress", "osBuildVersion", "name"] {
                            assert!(p.get(k).is_some(), "a mirroring SETUP without {k}");
                        }
                    }
                    assert_eq!(p.get("timingProtocol").and_then(Plist::as_str), Some("NTP"));
                    ports.0 = p.get("timingPort").and_then(Plist::as_u64).unwrap() as u16;
                    self.log.lock().unwrap().setup_session = Some(p);
                    if self.cfg.empty_setup {
                        return (200, Vec::new(), Vec::new(), None);
                    }
                    let ev = self.events().await;
                    ok(plist::encode(&Plist::dict([
                        ("eventPort", (ev as u64).into()),
                        ("timingPort", 0u64.into()),
                    ])))
                }
            }
            ("ANNOUNCE", _) => {
                if let Some(pw) = &self.cfg.raop_password {
                    let want =
                        md5::digest_header("ANNOUNCE", target, "luch", "raop", pw, &self.nonce);
                    let got = m.header("Authorization").unwrap_or("");
                    // The response field is what proves the password; the user name may be anything.
                    let resp = |h: &str| h.split("response=\"").nth(1).map(str::to_string);
                    if got.is_empty() || resp(got) != resp(&want) {
                        return (
                            401,
                            vec![(
                                "WWW-Authenticate".into(),
                                format!(r#"Digest realm="raop", nonce="{}""#, self.nonce),
                            )],
                            Vec::new(),
                            None,
                        );
                    }
                }
                self.authorized = true;
                self.log.lock().unwrap().announce = Some(String::from_utf8_lossy(&m.body).into());
                ok(Vec::new())
            }
            ("RECORD", _) if self.cfg.busy => (453, Vec::new(), Vec::new(), None),
            ("RECORD", _)
                if self.cfg.media_first && self.log.lock().unwrap().setup_video.is_none() =>
            {
                (455, Vec::new(), Vec::new(), None)
            }
            ("RECORD", _) => ok(Vec::new()),
            ("SET_PARAMETER", _) => {
                self.log
                    .lock()
                    .unwrap()
                    .volumes
                    .push(String::from_utf8_lossy(&m.body).trim().to_string());
                ok(Vec::new())
            }
            ("FLUSH", _) => {
                let info = m.header("RTP-Info").unwrap_or("").to_string();
                self.log.lock().unwrap().flushes.push(info);
                ok(Vec::new())
            }
            ("POST", "/command") => {
                assert_eq!(
                    m.header("X-Apple-StreamID"),
                    Some("7"),
                    "a command off the remote-control stream"
                );
                let outer = plist::decode(&m.body).expect("a command as a plist");
                let inner = outer
                    .get("params")
                    .and_then(|p| p.get("data"))
                    .and_then(Plist::as_data)
                    .expect("a command in params.data");
                let c = plist::decode(inner).expect("the command itself a plist");
                self.command(&c);
                self.log.lock().unwrap().commands.push(c);
                ok(Vec::new())
            }
            ("POST", "/feedback") | ("TEARDOWN", _) => ok(Vec::new()),
            ("POST", "/auth-setup") => ok(vec![0; 32]),
            _ => (404, Vec::new(), Vec::new(), None),
        }
    }

    /// The old way's keys at the root of the SETUP that makes the session: the key out of `ekey` (its HMAC checked),
    /// hashed with the raw pairing's secret if there was one, as UxPlay's receiver does.
    fn fair_keys(&mut self, p: &Plist) {
        let (Some(ekey), Some(eiv)) = (
            p.get("ekey").and_then(Plist::as_data),
            p.get("eiv").and_then(Plist::as_data),
        ) else {
            return;
        };
        assert_eq!(
            p.get("et").and_then(Plist::as_u64),
            Some(32),
            "ekey without et 32"
        );
        let raw = self.fp.unwrap(ekey).unwrap_or_else(|e| panic!("{e}"));
        let key = fairplay::stream_key(&raw, self.raw.secret.as_deref());
        let fair = (key, eiv.try_into().expect("eiv of 16 bytes"));
        self.fair = Some(fair);
        self.log.lock().unwrap().fair = Some(fair);
    }

    /// The events port: once the sender connects, one event to answer (a TV asks for a keyframe with it), then
    /// those of `self.events`.
    async fn events(&mut self) -> u16 {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        let (secret, log) = (self.secret.clone(), self.log.clone());
        assert!(
            secret.is_some() != self.cfg.old_way,
            "events sealed the old way, or plain after a pairing"
        );
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Plist>();
        self.log.lock().unwrap().events = Some(tx.clone());
        self.events = Some(tx);
        let first = if self.cfg.tv {
            plist::encode(&Plist::dict([("type", "forceKeyFrame".into())]))
        } else {
            Vec::new()
        };
        tokio::spawn(async move {
            let Ok((mut s, _)) = l.accept().await else {
                return;
            };
            let mut ch = secret.map(|s| hap::Channel::events(&s, true));
            let seal = |b: &[u8], ch: &mut Option<hap::Channel>| match ch {
                Some(c) => c.seal(b),
                None => b.to_vec(),
            };
            let ev = rtsp::write(
                "POST /command RTSP/1.0",
                &[("CSeq".into(), "1".into())],
                &first,
            );
            let _ = s.write_all(&seal(&ev, &mut ch)).await;
            let mut buf = vec![0u8; 4096];
            let mut plain = Vec::new();
            let mut cseq = 1;
            loop {
                tokio::select! {
                    n = s.read(&mut buf) => {
                        let Ok(n) = n else { break };
                        if n == 0 {
                            break;
                        }
                        match &mut ch {
                            Some(c) => plain.extend(c.open(&buf[..n]).unwrap()),
                            None => plain.extend_from_slice(&buf[..n]),
                        }
                        while let Ok(Some((m, used))) = rtsp::parse(&plain) {
                            plain.drain(..used);
                            if m.code() == 200 {
                                log.lock().unwrap().event_answered = true;
                            }
                        }
                    }
                    e = rx.recv() => {
                        let Some(e) = e else { break };
                        cseq += 1;
                        let body = plist::encode(&Plist::dict([("params", Plist::dict([("data", Plist::Data(plist::encode(&e)))]))]));
                        let m = rtsp::write(
                            "POST /command RTSP/1.0",
                            &[("CSeq".into(), cseq.to_string()), ("Content-Type".into(), "application/x-apple-binary-plist".into())],
                            &body,
                        );
                        if s.write_all(&seal(&m, &mut ch)).await.is_err() {
                            break;
                        }
                    }
                }
            }
        });
        port
    }

    fn tell(&self, e: Plist) {
        if let Some(tx) = &self.events {
            let _ = tx.send(e);
        }
    }

    /// What the play queue does with a command: the link fetched (its first bytes, as a TV probes it) and played;
    /// the rate, a seek, a stop and `playbackInfo` told back as events.
    fn command(&self, c: &Plist) {
        let state = |name: &str, pos: f64| {
            Plist::dict([
                ("type", "playbackState".into()),
                ("name", name.into()),
                (
                    "params",
                    Plist::dict([
                        ("position", pos.into()),
                        ("duration", 10.0.into()),
                        ("rate", 1.0.into()),
                    ]),
                ),
            ])
        };
        match c.get("type").and_then(Plist::as_str) {
            Some("insertPlayQueueItem") => {
                let item = c.get("item").expect("an item");
                for k in ["uuid", "Content-Location", "mediaType", "clientBundleID"] {
                    assert!(item.get(k).is_some(), "an item without {k}");
                }
                let url = item
                    .get("Content-Location")
                    .and_then(Plist::as_str)
                    .unwrap()
                    .to_string();
                let (log, events) = (self.log.clone(), self.events.clone());
                tokio::spawn(async move {
                    let r = crate::tvs::http::request(
                        "GET",
                        &url,
                        &[("Range", "bytes=0-1")],
                        &[],
                        None,
                        Duration::from_secs(5),
                        1 << 20,
                    )
                    .await
                    .unwrap();
                    log.lock().unwrap().fetched.push((r.status, r.body));
                    if let Some(tx) = events {
                        let _ = tx.send(Plist::dict([
                            ("type", "playbackState".into()),
                            ("name", "loading".into()),
                        ]));
                    }
                });
            }
            Some("setRate") => {
                let rate = c.get("rate").and_then(Plist::as_f64).unwrap();
                self.tell(state(if rate > 0.0 { "playing" } else { "paused" }, 1.0));
            }
            Some("seek") => {
                let t = c.get("time").expect("a time");
                assert_eq!(
                    t.get("timescale").and_then(Plist::as_u64),
                    Some(1_000_000_000)
                );
            }
            Some("stop") => self.tell(state("stopped", 0.0)),
            Some("playbackInfo") => {
                let id = c.get("messageID").cloned().unwrap();
                self.tell(Plist::dict([
                    ("kind", "response".into()),
                    ("messageID", id),
                    (
                        "info",
                        Plist::dict([
                            ("playbackState", "playing".into()),
                            ("position", 4.0.into()),
                            ("duration", 10.0.into()),
                            ("rate", 1.0.into()),
                        ]),
                    ),
                ]));
            }
            _ => {}
        }
    }

    /// The picture's SETUP (type 110): checked as a TV checks it, and a TCP port for the picture, read and checked.
    async fn video(&self, p: &Plist) -> Vec<u8> {
        let st = &p.get("streams").and_then(Plist::as_array).unwrap()[0];
        for k in ["streamConnectionID", "latencyMs", "timestampInfo"] {
            assert!(st.get(k).is_some(), "a picture SETUP without {k}");
        }
        let keys: &[&str] = if self.fair.is_some() {
            &["shiv"]
        } else {
            &["shk", "shiv"]
        };
        for k in keys {
            assert_eq!(
                st.get(k).and_then(Plist::as_data).map(<[u8]>::len),
                Some(16),
                "{k} is 16 bytes"
            );
        }
        let id = st
            .get("streamConnectionID")
            .and_then(Plist::as_bits)
            .unwrap();
        self.log.lock().unwrap().setup_video = Some(p.clone());
        // The old way: no shk on the plain connection, eiv as shiv, one AES-CTR keystream of the session's key.
        let mut ctr = self.fair.map(|(k, iv)| {
            assert!(st.get("shk").is_none(), "shk on a plain connection");
            assert_eq!(st.get("shiv").and_then(Plist::as_data), Some(&iv[..]));
            let (key, iv) = fairplay::video_keys(&k, id);
            fairplay::Ctr::new(&key, &iv)
        });
        let key = match &self.secret {
            Some(s) if ctr.is_none() => super::screen::picture_key(s, id),
            _ => [0; 32],
        };
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        let log = self.log.clone();
        tokio::spawn(async move {
            let Ok((mut s, _)) = l.accept().await else {
                return;
            };
            let mut n = 0u64;
            loop {
                let mut h = [0u8; 128];
                if s.read_exact(&mut h).await.is_err() {
                    break;
                }
                let len = u32::from_le_bytes(h[..4].try_into().unwrap()) as usize;
                let mut body = vec![0u8; len];
                if s.read_exact(&mut body).await.is_err() {
                    break;
                }
                let mut l = log.lock().unwrap();
                match h[4] {
                    0 => {
                        if h[6] != 0 || h[7] != 0 || h[40..48] != [0; 8] {
                            l.bad_frames
                                .push(format!("a frame header {:02x?}", &h[..16]));
                        }
                        let opened = match &mut ctr {
                            Some(c) => {
                                c.apply(&mut body);
                                Ok(body)
                            }
                            None => hap::open(&key, n.to_le_bytes(), &h, &body),
                        };
                        match opened {
                            Ok(au) => l.frames.push((h, au)),
                            Err(e) => l.bad_frames.push(format!("frame {n}: {e}")),
                        }
                        n += 1;
                    }
                    1 => {
                        if !matches!(h[6], 0x16 | 0x1e) || h[7] != 1 {
                            l.bad_frames
                                .push(format!("a codec header {:02x?}", &h[..16]));
                        }
                        l.codec_packets.push((h, body));
                    }
                    2 if len == 0 && h[6] == 0x1e => l.heartbeats += 1,
                    t => l.bad_frames.push(format!("a packet of type {t}")),
                }
            }
        });
        plist::encode(&Plist::dict([(
            "streams",
            Plist::Array(vec![Plist::dict([
                ("type", 110u64.into()),
                ("dataPort", (port as u64).into()),
            ])]),
        )]))
    }

    /// Data, control and timing sockets; what comes in is checked and logged.
    async fn media(
        &self,
        peer: SocketAddr,
        (their_timing, their_control): (u16, u16),
        key: Key,
    ) -> (u16, u16, u16) {
        let data = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let control = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let timing = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let ports = (
            data.local_addr().unwrap().port(),
            control.local_addr().unwrap().port(),
            timing.local_addr().unwrap().port(),
        );
        let (log, lose) = (self.log.clone(), self.cfg.lose);
        let ctl = control.clone();
        let their_control = SocketAddr::new(peer.ip(), their_control);
        tokio::spawn(async move {
            let mut buf = vec![0u8; 4096];
            let mut first_seq: Option<u16> = None;
            let mut lost_once = false;
            while let Ok(n) = data.recv(&mut buf).await {
                let p = &buf[..n];
                let seq = u16::from_be_bytes([p[2], p[3]]);
                let first = *first_seq.get_or_insert(seq);
                let index = seq.wrapping_sub(first) as u64;
                if Some(index) == lose && !lost_once {
                    lost_once = true;
                    // Ask for it again from the control port, as a real one does.
                    let mut req = vec![0x80, 0xd5, 0, 1];
                    req.extend_from_slice(&seq.to_be_bytes());
                    req.extend_from_slice(&1u16.to_be_bytes());
                    let _ = ctl.send_to(&req, their_control).await;
                    continue;
                }
                take_audio(&log, p, key);
            }
        });
        let log = self.log.clone();
        tokio::spawn(async move {
            let mut buf = vec![0u8; 4096];
            while let Ok((n, _)) = control.recv_from(&mut buf).await {
                let p = &buf[..n];
                match p[1] & 0x7f {
                    0x54 => {
                        log.lock().unwrap().syncs.push(p.try_into().unwrap());
                    }
                    0x56 => {
                        let inner = &p[4..];
                        log.lock()
                            .unwrap()
                            .resent
                            .push(u16::from_be_bytes([inner[2], inner[3]]));
                        take_audio(&log, inner, key);
                    }
                    _ => {}
                }
            }
        });
        let log = self.log.clone();
        let to = SocketAddr::new(peer.ip(), their_timing);
        tokio::spawn(async move {
            // Ask the sender's clock a few times, as a device does to follow it.
            for i in 0..10u16 {
                let mut req = [0u8; 32];
                req[0] = 0x80;
                req[1] = 0xd2;
                req[2..4].copy_from_slice(&(i + 7).to_be_bytes());
                req[24..32].copy_from_slice(&[i as u8; 8]);
                let sent = Instant::now();
                let _ = timing.send_to(&req, to).await;
                let mut buf = [0u8; 64];
                if let Ok(Ok((n, _))) =
                    tokio::time::timeout(Duration::from_secs(2), timing.recv_from(&mut buf)).await
                {
                    let back = Instant::now();
                    if n == 32 && buf[1] == 0xd3 && buf[8..16] == [i as u8; 8] {
                        let mut l = log.lock().unwrap();
                        l.timing_answered += 1;
                        let at = |o: usize| u64::from_be_bytes(buf[o..o + 8].try_into().unwrap());
                        l.clock.push((sent, back, at(16), at(24)));
                    }
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        });
        ports
    }
}

impl Log {
    /// The moment of the sender's NTP time `ntp` on our clock, from the clock exchange with the shortest round trip
    /// (its middle is when the sender read its clock): what a device does to follow the sender.
    pub fn instant_of(&self, ntp: u64) -> Instant {
        let (sent, back, t2, t3) = *self
            .clock
            .iter()
            .min_by_key(|(s, b, ..)| b.duration_since(*s))
            .expect("no clock exchange");
        let mid = sent + back.duration_since(sent) / 2;
        let their_mid = (t2 as i128 + t3 as i128) / 2;
        let secs = (ntp as i128 - their_mid) as f64 / (1u64 << 32) as f64;
        if secs >= 0.0 {
            mid + Duration::from_secs_f64(secs)
        } else {
            mid - Duration::from_secs_f64(-secs)
        }
    }

    /// The PCM of the packets opened, in order from the first (the one with no packet before it: the sequence
    /// numbers start anywhere and may wrap), and the RTP time of the first.
    pub fn pcm(&self) -> (u32, Vec<u8>) {
        let Some((&first, (rtp, _))) = self
            .audio
            .iter()
            .find(|(s, _)| !self.audio.contains_key(&s.wrapping_sub(1)))
        else {
            return (0, Vec::new());
        };
        let mut out = Vec::new();
        let mut seq = first;
        while let Some((_, p)) = self.audio.get(&seq) {
            out.extend_from_slice(p);
            seq = seq.wrapping_add(1);
        }
        (*rtp, out)
    }
}

fn take_audio(log: &Mutex<Log>, p: &[u8], key: Key) {
    let seq = u16::from_be_bytes([p[2], p[3]]);
    let time = u32::from_be_bytes([p[4], p[5], p[6], p[7]]);
    let pcm = match key {
        Key::Pairing(k) => rtp::open_audio(p, &k),
        Key::Plain => Ok(p[12..].to_vec()),
        Key::FairPlay(k, iv) => {
            let mut b = p[12..].to_vec();
            fairplay::cbc_decrypt(&k, &iv, &mut b);
            Ok(b)
        }
    };
    let mut l = log.lock().unwrap();
    if l.first_marker.is_none() {
        l.first_marker = Some(p[1] == 0xe0);
    }
    if p[1] == 0xe0 {
        l.marked.push(seq);
    }
    match pcm {
        Ok(pcm) => {
            l.audio.insert(seq, (time, pcm));
        }
        Err(_) => l.bad_packets += 1,
    }
}
