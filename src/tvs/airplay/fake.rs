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
        }
    }
}

#[derive(Default, Debug)]
pub struct Log {
    pub requests: Vec<String>,
    pub pin_shown: bool,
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
}

impl Conn {
    fn new(cfg: Config, log: Arc<Mutex<Log>>, id: Vec<u8>, seed: [u8; 32]) -> Conn {
        let code = match &cfg.pairing {
            Pairing::Code(c) | Pairing::Password(c) => c.as_bytes().to_vec(),
            _ => b"0000".to_vec(),
        };
        Conn {
            setup: device::SetupServer::new(&code, &id, seed),
            verify: device::VerifyServer::new(&id, seed),
            cfg,
            log,
            chan: None,
            secret: None,
            nonce: "5f2a9c".into(),
            authorized: false,
            events: None,
        }
    }

    async fn serve(mut self, mut s: TcpStream) {
        let mut plain = Vec::new();
        let mut buf = vec![0u8; 65536];
        let mut sender_ports: (u16, u16) = (0, 0); // timing, control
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
            ("GET", "/info") => {
                let mut flags = 0u64;
                match &self.cfg.pairing {
                    Pairing::Code(_) => flags |= 1 << 3,
                    Pairing::Password(_) => flags |= 1 << 7,
                    Pairing::Refuse => flags |= 1 << 9,
                    Pairing::Transient => {}
                }
                if self.cfg.busy {
                    flags |= 1 << 17;
                }
                if self.cfg.tv {
                    let f: u64 = 1 | 1 << 1 | 1 << 7 | 1 << 9 | 1 << 48 | 1 << 49;
                    return ok(plist::encode(&Plist::dict([
                        ("statusFlags", flags.into()),
                        ("name", "Living room TV".into()),
                        ("model", "AppleTV14,1".into()),
                        ("manufacturer", "Apple Inc.".into()),
                        ("deviceID", "AA:BB:CC:00:11:22".into()),
                        ("features", Plist::Int(f as i128)),
                        ("initialVolume", Plist::Real(-15.0)),
                        (
                            "displays",
                            Plist::Array(vec![Plist::dict([
                                ("widthPixels", 1280u64.into()),
                                ("heightPixels", 720u64.into()),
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
            ("POST", "/pair-pin-start") => match self.cfg.pairing {
                Pairing::Code(_) => {
                    self.log.lock().unwrap().pin_shown = true;
                    ok(Vec::new())
                }
                _ => (403, Vec::new(), Vec::new(), None),
            },
            ("POST", "/pair-setup") => {
                if self.cfg.pairing == Pairing::Refuse {
                    return (403, Vec::new(), Vec::new(), None);
                }
                let items = super::tlv::read(&m.body).unwrap();
                let transient = super::tlv::get(&items, super::tlv::FLAGS) == Some(&[0x10][..]);
                if transient && self.cfg.pairing != Pairing::Transient {
                    return (470, Vec::new(), Vec::new(), None);
                }
                let (out, controller) = self.setup.step(&m.body);
                let items = super::tlv::read(&out).unwrap();
                let state = super::tlv::get(&items, super::tlv::STATE).map(|s| s[0]);
                let failed = super::tlv::get(&items, super::tlv::ERROR).is_some();
                if let Some(c) = controller {
                    self.log.lock().unwrap().paired.push(c);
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
            ("SETUP", _) if self.cfg.raop => {
                let tr = m.header("Transport").unwrap_or("");
                *ports = (
                    rtsp::transport_option(tr, "timing_port").unwrap(),
                    rtsp::transport_option(tr, "control_port").unwrap(),
                );
                let (data, control, timing) = self.media(peer, *ports, None).await;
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
                    self.chan.is_some(),
                    "SETUP before pairing sealed the connection"
                );
                let p = plist::decode(&m.body).expect("SETUP with a binary plist");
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
                    for k in [
                        "type",
                        "ct",
                        "shk",
                        "spf",
                        "sr",
                        "controlPort",
                        "audioFormat",
                    ] {
                        assert!(st.get(k).is_some(), "a stream without {k}");
                    }
                    assert_eq!(st.get("type").and_then(Plist::as_u64), Some(96));
                    let shk: [u8; 32] = match st.get("shk") {
                        Some(Plist::Data(d)) => d.as_slice().try_into().unwrap(),
                        _ => panic!("shk is no data"),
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
                    let (data, control, _) = self.media(peer, *ports, Some(shk)).await;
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

    /// The events port: once the sender connects, one event to answer (a TV asks for a keyframe with it), then
    /// those of `self.events`.
    async fn events(&mut self) -> u16 {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        let (secret, log) = (self.secret.clone().unwrap(), self.log.clone());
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
            let mut ch = hap::Channel::events(&secret, true);
            let ev = rtsp::write(
                "POST /command RTSP/1.0",
                &[("CSeq".into(), "1".into())],
                &first,
            );
            let _ = s.write_all(&ch.seal(&ev)).await;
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
                        plain.extend(ch.open(&buf[..n]).unwrap());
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
                        if s.write_all(&ch.seal(&m)).await.is_err() {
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
        for k in ["shk", "shiv"] {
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
        let key = super::screen::picture_key(self.secret.as_ref().unwrap(), id);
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
                        match hap::open(&key, n.to_le_bytes(), &h, &body) {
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
        key: Option<[u8; 32]>,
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
                take_audio(&log, p, key.as_ref());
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
                        take_audio(&log, inner, key.as_ref());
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

fn take_audio(log: &Mutex<Log>, p: &[u8], key: Option<&[u8; 32]>) {
    let seq = u16::from_be_bytes([p[2], p[3]]);
    let time = u32::from_be_bytes([p[4], p[5], p[6], p[7]]);
    let pcm = match key {
        Some(k) => rtp::open_audio(p, k),
        None => Ok(p[12..].to_vec()),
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
