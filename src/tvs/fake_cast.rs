//! A fake Chromecast for the tests: TLS with a self-signed certificate (as a real one has), length-prefixed
//! CastMessages, virtual connections that must be opened before anything goes through them, a heartbeat that drops
//! a silent sender, the platform's `receiver` namespace (LAUNCH, STOP, GET_STATUS, SET_VOLUME) and the Default Media
//! Receiver's `media` namespace (LOAD, PLAY, PAUSE, SEEK, SET_PLAYBACK_RATE, EDIT_TRACKS_INFO, GET_STATUS) with
//! mediaSessionId checks. It fetches what it is given like the receiver's page does: the video as a <video> would,
//! text tracks with an Origin, refused without CORS.
//!
//! It also runs the mirroring receiver (apps `0F5096E8` and `85CDB22F`) as Open Screen's receiver does: it answers an
//! OFFER on the webrtc namespace with the streams it takes, then reads RTP on its UDP port, puts frames together,
//! decrypts them with the offered key, answers Sender Reports with Receiver Reports, and sends Cast feedback (the
//! checkpoint, NACKs of missing packets and whole frames, ACKs of later frames, its playout delay). A test may lose
//! chosen packets once, hold back all feedback, or report a lost picture.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    net::UdpSocket,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use serde_json::{json, Value};
use tokio::{io::AsyncWriteExt, net::TcpListener, sync::mpsc};
use tokio_rustls::{
    rustls::{
        self,
        pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer},
    },
    TlsAcceptor,
};

use super::{
    cast_stream::{crypto::FrameCipher, offer::NS_WEBRTC, rtcp, rtp, AUDIO_APP, MIRRORING_APP},
    castv2::{
        read_frame, write_frame, Message, DEFAULT_MEDIA_RECEIVER, NS_CONNECTION, NS_HEARTBEAT,
        NS_MEDIA, NS_RECEIVER, PLATFORM,
    },
};

#[derive(Debug, Default)]
pub struct Tv {
    pub app: Option<String>,
    /// The app running: the Default Media Receiver or a mirroring one.
    pub app_id: String,
    /// The last LAUNCH as it came.
    pub launched: Value,
    /// Apps this TV does not have (LAUNCH_ERROR NOT_FOUND), as some Google TVs lack the audio mirroring one.
    pub lacks: Vec<&'static str>,
    /// What the mirroring receiver takes (Cast codec names) and the limits its ANSWER gives.
    pub takes: Vec<&'static str>,
    pub constraints: Value,
    /// The last OFFER, and what came of it.
    pub offer: Value,
    pub mirror: Option<Arc<Mutex<Mirrored>>>,
    /// The address it listens on (its UDP too); where each sender connected from.
    pub at: Option<std::net::IpAddr>,
    pub peers: Vec<std::net::SocketAddr>,
    pub volume: f64,
    pub muted: bool,
    pub media_session: u64,
    pub content: String,
    pub state: &'static str,
    pub idle_reason: Option<&'static str>,
    pos: f64,
    since: Option<Instant>,
    pub rate: f64,
    pub dur: f64,
    pub active_tracks: Vec<u64>,
    /// Text tracks fetched: (content type, had CORS).
    pub tracks: Vec<(String, bool)>,
    /// What came in: "namespace type".
    pub log: Vec<String>,
    pub pings_from_sender: u32,
    /// Every LOAD's contentId, in order.
    pub loads: Vec<String>,
    /// Every LOAD as it came, and the start of what a live one (streamType LIVE) gave when fetched.
    pub loaded: Vec<Value>,
    /// How long a LOAD takes to answer (a receiver buffering a live stream that has stopped).
    pub load_takes: Duration,
    /// Set: a LOAD is answered as already over, IDLE with this reason (a receiver that cannot play it).
    pub load_ends: Option<&'static str>,
    pub live_fetches: Vec<super::fake_dlna::Fetch>,
    /// What is loaded is a picture (streamType NONE): it stays on the screen, no time passes.
    still: bool,
    /// A status to push to the sender now (the TV's remote, the end of the video).
    push: Option<Value>,
}

impl Tv {
    fn advance(&mut self) {
        if self.state == "PLAYING" && !self.still {
            if let Some(s) = self.since {
                self.pos += s.elapsed().as_secs_f64() * self.rate;
                self.since = Some(Instant::now());
            }
            if self.pos >= self.dur {
                self.pos = self.dur;
                self.state = "IDLE";
                self.idle_reason = Some("FINISHED");
                self.since = None;
                self.push = Some(self.media_status(0));
            }
        }
    }

    fn receiver_status(&self, request: u64) -> Value {
        let apps: Vec<Value> = self
            .app
            .iter()
            .map(|s| {
                let ns = if self.app_id == DEFAULT_MEDIA_RECEIVER { NS_MEDIA } else { NS_WEBRTC };
                json!({"appId": self.app_id, "displayName": "Receiver", "sessionId": s,
                       "transportId": s, "statusText": "Ready To Cast", "isIdleScreen": false,
                       "namespaces": [{"name": ns}, {"name": "urn:x-cast:com.google.cast.debugoverlay"}]})
            })
            .collect();
        json!({"type": "RECEIVER_STATUS", "requestId": request,
               "status": {"applications": apps, "isActiveInput": true, "isStandBy": false,
                          "volume": {"controlType": "attenuation", "level": self.volume, "muted": self.muted, "stepInterval": 0.05}}})
    }

    fn media_status(&self, request: u64) -> Value {
        if self.media_session == 0 {
            return json!({"type": "MEDIA_STATUS", "requestId": request, "status": []});
        }
        let mut s = json!({"mediaSessionId": self.media_session, "playbackRate": self.rate, "playerState": self.state,
                           "currentTime": self.pos, "supportedMediaCommands": 274447, "activeTrackIds": self.active_tracks,
                           "volume": {"level": 1, "muted": false},
                           "media": {"contentId": self.content, "streamType": "BUFFERED", "duration": self.dur}});
        if let Some(r) = self.idle_reason {
            s["idleReason"] = json!(r);
        }
        json!({"type": "MEDIA_STATUS", "requestId": request, "status": [s]})
    }
}

pub struct FakeCast {
    pub port: u16,
    pub tv: Arc<Mutex<Tv>>,
}

impl FakeCast {
    /// Starts one on loopback; a video it is given lasts `dur` seconds.
    pub async fn start(dur: f64) -> FakeCast {
        Self::start_on(std::net::Ipv4Addr::LOCALHOST.into(), dur).await
    }

    /// Starts one listening on `at` (`::1` for IPv6).
    pub async fn start_on(at: std::net::IpAddr, dur: f64) -> FakeCast {
        let key = rcgen::KeyPair::generate().unwrap();
        let cert = rcgen::CertificateParams::new(vec!["Chromecast".into()])
            .unwrap()
            .self_signed(&key)
            .unwrap();
        let config = rustls::ServerConfig::builder_with_provider(
            rustls::crypto::ring::default_provider().into(),
        )
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![CertificateDer::from(cert.der().to_vec())],
            PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.serialize_der())),
        )
        .unwrap();
        let acceptor = TlsAcceptor::from(Arc::new(config));
        let l = TcpListener::bind((at, 0)).await.unwrap();
        let port = l.local_addr().unwrap().port();
        let tv = Arc::new(Mutex::new(Tv {
            volume: 0.3,
            takes: vec!["h264", "opus"],
            at: Some(at),
            rate: 1.0,
            dur,
            state: "IDLE",
            ..Default::default()
        }));
        let t = tv.clone();
        tokio::spawn(async move {
            loop {
                let (s, peer) = l.accept().await.unwrap();
                t.lock().unwrap().peers.push(peer);
                let (acceptor, t) = (acceptor.clone(), t.clone());
                tokio::spawn(async move {
                    if let Ok(tls) = acceptor.accept(s).await {
                        connection(tls, t).await;
                    }
                });
            }
        });
        FakeCast { port, tv }
    }

    /// The TV's remote: pause.
    pub fn press_pause(&self) {
        let mut t = self.tv.lock().unwrap();
        t.advance();
        t.state = "PAUSED";
        t.since = None;
        t.push = Some(t.media_status(0));
    }

    /// What the mirroring receiver got so far.
    pub fn mirrored(&self) -> Option<Arc<Mutex<Mirrored>>> {
        self.tv.lock().unwrap().mirror.clone()
    }

    /// Another phone starts its own app: ours is gone.
    pub fn take_over(&self) {
        let mut t = self.tv.lock().unwrap();
        t.app = None;
        t.mirror = None;
        t.media_session = 0;
        let mut s = t.receiver_status(0);
        s["status"]["applications"] = json!([{"appId": "233637DE", "displayName": "YouTube", "sessionId": "other",
                                                "transportId": "other", "namespaces": []}]);
        t.push = Some(s);
    }
}

async fn connection(
    tls: tokio_rustls::server::TlsStream<tokio::net::TcpStream>,
    tv: Arc<Mutex<Tv>>,
) {
    let (mut rd, mut wr) = tokio::io::split(tls);
    let (tx, mut inbox) = mpsc::channel::<Message>(16);
    tokio::spawn(async move {
        while let Ok(Some(m)) = read_frame(&mut rd).await {
            if tx.send(m).await.is_err() {
                return;
            }
        }
    });
    let mut open: HashSet<(String, String)> = HashSet::new();
    let mut last_in = Instant::now();
    let mut sender = String::new();
    let mut tick = tokio::time::interval(Duration::from_millis(100));
    let mut pinged = Instant::now();
    loop {
        let out: Vec<Message> = tokio::select! {
            m = inbox.recv() => {
                let Some(m) = m else { return };
                last_in = Instant::now();
                sender = m.source.clone();
                handle(m, &mut open, &tv).await
            }
            _ = tick.tick() => {
                // A real receiver drops a sender it has not heard from for a while.
                if last_in.elapsed() > Duration::from_secs(10) {
                    let _ = wr.shutdown().await;
                    return;
                }
                let mut out = Vec::new();
                if pinged.elapsed() > Duration::from_secs(1) && !sender.is_empty() {
                    pinged = Instant::now();
                    out.push(Message::json(PLATFORM, &sender, NS_HEARTBEAT, &json!({"type": "PING"})));
                }
                let push = {
                    let mut t = tv.lock().unwrap();
                    t.advance();
                    t.push.take().map(|v| (v, t.app.clone()))
                };
                if let Some((v, app)) = push {
                    let from = if v["type"] == "MEDIA_STATUS" { app.unwrap_or_default() } else { PLATFORM.to_string() };
                    out.push(Message::json(&from, &sender, if v["type"] == "MEDIA_STATUS" { NS_MEDIA } else { NS_RECEIVER }, &v));
                }
                out
            }
        };
        for m in out {
            if write_frame(&mut wr, &m).await.is_err() {
                return;
            }
        }
    }
}

/// One message in, the answers out.
async fn handle(m: Message, open: &mut HashSet<(String, String)>, tv: &Mutex<Tv>) -> Vec<Message> {
    let v = m.body();
    let ty = v["type"].as_str().unwrap_or("").to_string();
    let id = v["requestId"].as_u64().unwrap_or(0);
    let (from, to) = (m.source.clone(), m.destination.clone());
    let reply = |ns: &str, v: Value| vec![Message::json(&to, &from, ns, &v)];
    tv.lock().unwrap().log.push(format!(
        "{} {ty}",
        m.namespace.rsplit('.').next().unwrap_or("")
    ));
    match m.namespace.as_str() {
        NS_CONNECTION => {
            match ty.as_str() {
                "CONNECT" => {
                    open.insert((from.clone(), to.clone()));
                }
                "CLOSE" => {
                    open.remove(&(from.clone(), to.clone()));
                }
                _ => {}
            }
            return vec![];
        }
        NS_HEARTBEAT => {
            if ty == "PING" {
                tv.lock().unwrap().pings_from_sender += 1;
                return reply(NS_HEARTBEAT, json!({"type": "PONG"}));
            }
            return vec![];
        }
        _ => {}
    }
    // Nothing goes through a virtual connection that was not opened.
    if !open.contains(&(from.clone(), to.clone())) {
        return vec![];
    }
    let app = tv.lock().unwrap().app.clone();
    match (m.namespace.as_str(), to.as_str()) {
        (NS_RECEIVER, PLATFORM) => {
            let mut t = tv.lock().unwrap();
            match ty.as_str() {
                "GET_STATUS" => {}
                "LAUNCH"
                    if [DEFAULT_MEDIA_RECEIVER, MIRRORING_APP, AUDIO_APP]
                        .contains(&v["appId"].as_str().unwrap_or(""))
                        && !t.lacks.contains(&v["appId"].as_str().unwrap_or("")) =>
                {
                    t.app = Some(uuid::Uuid::new_v4().to_string());
                    t.app_id = v["appId"].as_str().unwrap_or("").to_string();
                    t.launched = v.clone();
                    t.media_session = 0;
                    t.mirror = None;
                }
                "LAUNCH" => {
                    return reply(
                        NS_RECEIVER,
                        json!({"type": "LAUNCH_ERROR", "requestId": id, "reason": "NOT_FOUND"}),
                    )
                }
                "STOP" => {
                    if v["sessionId"].as_str() != t.app.as_deref() {
                        return reply(
                            NS_RECEIVER,
                            json!({"type": "INVALID_REQUEST", "requestId": id, "reason": "INVALID_SESSION_ID"}),
                        );
                    }
                    t.app = None;
                    t.media_session = 0;
                    t.mirror = None;
                }
                "SET_VOLUME" => {
                    if let Some(l) = v["volume"]["level"].as_f64() {
                        t.volume = l.clamp(0.0, 1.0);
                    }
                    if let Some(mu) = v["volume"]["muted"].as_bool() {
                        t.muted = mu;
                    }
                }
                _ => {
                    return reply(
                        NS_RECEIVER,
                        json!({"type": "INVALID_REQUEST", "requestId": id, "reason": "INVALID_COMMAND"}),
                    )
                }
            }
            reply(NS_RECEIVER, t.receiver_status(id))
        }
        (NS_WEBRTC, dest) if Some(dest) == app.as_deref() && ty == "OFFER" => {
            reply(NS_WEBRTC, answer_offer(&v, &mut tv.lock().unwrap()))
        }
        (NS_MEDIA, dest) if Some(dest) == app.as_deref() => match media(&ty, id, &v, tv).await {
            Some(v) => reply(NS_MEDIA, v),
            None => vec![],
        },
        _ => vec![],
    }
}

async fn media(ty: &str, id: u64, v: &Value, tv: &Mutex<Tv>) -> Option<Value> {
    if ty == "LOAD" {
        let url = v["media"]["contentId"].as_str()?.to_string();
        let ok_stream =
            ["BUFFERED", "LIVE", "NONE"].contains(&v["media"]["streamType"].as_str().unwrap_or(""));
        let wait = {
            let mut t = tv.lock().unwrap();
            t.loaded.push(v.clone());
            t.load_takes
        };
        tokio::time::sleep(wait).await;
        let fetched = if v["media"]["streamType"] == "LIVE" {
            // A live stream has no end: the page's <audio> plays what comes; the start of it is kept.
            let f = super::fake_dlna::peek(&url).await;
            let ok = f.as_ref().is_ok_and(|f| f.status == 200);
            if let Ok(f) = f {
                tv.lock().unwrap().live_fetches.push(f);
            }
            ok
        } else {
            // The page's <video> asks for the start of the file.
            let video = super::http::request(
                "GET",
                &url,
                &[("Range", "bytes=0-")],
                &[],
                None,
                Duration::from_secs(5),
                64 << 20,
            )
            .await;
            video.as_ref().is_ok_and(|r| r.ok())
        };
        if !ok_stream || !fetched || v["media"]["contentType"].as_str().is_none() {
            return Some(json!({"type": "LOAD_FAILED", "requestId": id}));
        }
        let mut tracks = Vec::new();
        for t in v["media"]["tracks"].as_array().into_iter().flatten() {
            let r = super::http::request(
                "GET",
                t["trackContentId"].as_str().unwrap_or(""),
                &[("Origin", "https://www.gstatic.com")],
                &[],
                None,
                Duration::from_secs(5),
                1 << 20,
            )
            .await
            .ok();
            let cors = r
                .as_ref()
                .is_some_and(|r| r.header("access-control-allow-origin").is_some());
            let ctype = r
                .as_ref()
                .and_then(|r| r.header("content-type").map(String::from))
                .unwrap_or_default();
            let body = r.map(|r| r.text()).unwrap_or_default();
            // The page parses WebVTT only; a track without CORS is refused by the browser.
            tracks.push((
                if body.starts_with("WEBVTT") {
                    ctype
                } else {
                    "not WebVTT".into()
                },
                cors,
            ));
        }
        let mut t = tv.lock().unwrap();
        // As the receiver does: what was loaded before is told as interrupted first.
        if t.media_session != 0 && t.state != "IDLE" {
            let mut was = t.media_status(0);
            was["status"][0]["playerState"] = json!("IDLE");
            was["status"][0]["idleReason"] = json!("INTERRUPTED");
            t.push = Some(was);
        }
        t.loads.push(url.clone());
        t.still = v["media"]["streamType"] == "NONE";
        t.tracks = tracks;
        t.media_session += 1;
        t.content = url;
        t.pos = v["currentTime"].as_f64().unwrap_or(0.0);
        t.rate = 1.0;
        t.idle_reason = None;
        t.active_tracks = v["activeTrackIds"]
            .as_array()
            .map(|a| a.iter().filter_map(Value::as_u64).collect())
            .unwrap_or_default();
        if let Some(r) = t.load_ends {
            t.state = "IDLE";
            t.idle_reason = Some(r);
            t.since = None;
        } else if v["autoplay"].as_bool().unwrap_or(true) {
            t.state = "PLAYING";
            t.since = Some(Instant::now());
        } else {
            t.state = "PAUSED";
            t.since = None;
        }
        return Some(t.media_status(id));
    }
    let mut t = tv.lock().unwrap();
    t.advance();
    if ty == "GET_STATUS" {
        return Some(t.media_status(id));
    }
    if v["mediaSessionId"].as_u64() != Some(t.media_session) || t.media_session == 0 {
        return Some(
            json!({"type": "INVALID_REQUEST", "requestId": id, "reason": "INVALID_MEDIA_SESSION_ID"}),
        );
    }
    match ty {
        "PLAY" => {
            t.state = "PLAYING";
            t.since = Some(Instant::now());
        }
        "PAUSE" => {
            t.state = "PAUSED";
            t.since = None;
        }
        "SEEK" => {
            t.pos = v["currentTime"].as_f64()?.clamp(0.0, t.dur);
            if t.state == "PLAYING" {
                t.since = Some(Instant::now());
            }
        }
        "SET_PLAYBACK_RATE" => t.rate = v["playbackRate"].as_f64()?,
        "EDIT_TRACKS_INFO" => {
            t.active_tracks = v["activeTrackIds"]
                .as_array()?
                .iter()
                .filter_map(Value::as_u64)
                .collect();
        }
        "STOP" => {
            t.state = "IDLE";
            t.idle_reason = Some("CANCELLED");
        }
        _ => {
            return Some(
                json!({"type": "INVALID_REQUEST", "requestId": id, "reason": "INVALID_COMMAND"}),
            )
        }
    }
    Some(t.media_status(id))
}

// ---------- the mirroring receiver ----------

/// A frame as the mirroring receiver put it together and decrypted it.
#[derive(Clone, Debug)]
pub struct Got {
    pub ssrc: u32,
    pub id: i64,
    pub key: bool,
    pub referenced: u8,
    pub rtp_timestamp: u32,
    pub new_delay_ms: u16,
    pub data: Vec<u8>,
}

/// What the mirroring receiver saw, and the test's hands on it.
#[derive(Debug, Default)]
pub struct Mirrored {
    /// Where the sender's packets came from.
    pub from: Option<std::net::SocketAddr>,
    /// The SSRCs of the picture and the sound it took (0: none).
    pub video: u32,
    pub audio: u32,
    pub frames: Vec<Got>,
    /// Packets lost on purpose (frame id, packet id), and those of them that came again.
    pub lost: Vec<(i64, u16)>,
    pub came_again: Vec<(i64, u16)>,
    /// Sender Reports (SSRC, RTP timestamp) and kickstarts (packets of frames already complete).
    pub reports: Vec<(u32, u32)>,
    pub duplicates: u32,
    /// Packets to lose the first time they come.
    pub lose: Vec<(i64, u16)>,
    /// No feedback at all while set: the sender hears nothing back.
    pub mute: bool,
    /// Send a PLI for the picture on the next turn.
    pub picture_lost: bool,
}

impl Mirrored {
    pub fn of(&self, ssrc: u32) -> Vec<Got> {
        self.frames
            .iter()
            .filter(|f| f.ssrc == ssrc)
            .cloned()
            .collect()
    }
}

#[derive(Default)]
struct Partial {
    last: u16,
    have: HashMap<u16, Vec<u8>>,
    new_delay_ms: u16,
}

/// One stream the receiver took.
struct Taken {
    ssrc: u32,
    receiver_ssrc: u32,
    video: bool,
    cipher: FrameCipher,
    delay_ms: u16,
    /// Frames still coming: their packets so far, the last packet id, and the new delay packet 0 said.
    partial: BTreeMap<i64, Partial>,
    complete: HashSet<i64>,
    checkpoint: i64,
    newest: i64,
}

fn unhex(s: &str) -> Option<[u8; 16]> {
    let mut out = [0u8; 16];
    for (i, b) in out.iter_mut().enumerate() {
        *b = u8::from_str_radix(s.get(i * 2..i * 2 + 2)?, 16).ok()?;
    }
    (s.len() == 32).then_some(out)
}

/// The ANSWER to an OFFER: the first stream of each kind in a codec this receiver takes, a UDP port to send to.
fn answer_offer(v: &Value, t: &mut Tv) -> Value {
    t.offer = v.clone();
    let seq = v["seqNum"].clone();
    let mut chosen: Vec<&Value> = Vec::new();
    for s in v["offer"]["supportedStreams"]
        .as_array()
        .into_iter()
        .flatten()
    {
        let kind = s["type"].as_str().unwrap_or("");
        let ok = t.takes.contains(&s["codecName"].as_str().unwrap_or(""))
            && unhex(s["aesKey"].as_str().unwrap_or("")).is_some()
            && unhex(s["aesIvMask"].as_str().unwrap_or("")).is_some()
            && s["targetDelay"].as_u64().is_some_and(|d| d <= 5000);
        if ok && !chosen.iter().any(|c| c["type"] == kind) {
            chosen.push(s);
        }
    }
    if chosen.is_empty() {
        return json!({"type": "ANSWER", "seqNum": seq, "result": "error",
                      "error": {"code": 2, "description": "no supported streams"}});
    }
    let sock = UdpSocket::bind((t.at.unwrap(), 0)).unwrap();
    let port = sock.local_addr().unwrap().port();
    let taken: Vec<Taken> = chosen
        .iter()
        .map(|s| Taken {
            ssrc: s["ssrc"].as_u64().unwrap() as u32,
            receiver_ssrc: s["ssrc"].as_u64().unwrap() as u32 + 1,
            video: s["type"] == "video_source",
            cipher: FrameCipher::new(
                unhex(s["aesKey"].as_str().unwrap()).unwrap(),
                unhex(s["aesIvMask"].as_str().unwrap()).unwrap(),
            ),
            delay_ms: s["targetDelay"].as_u64().unwrap_or(400) as u16,
            partial: BTreeMap::new(),
            complete: HashSet::new(),
            checkpoint: -1,
            newest: -1,
        })
        .collect();
    let answer = json!({"type": "ANSWER", "seqNum": seq, "result": "ok", "answer": {
        "castMode": "mirroring", "udpPort": port,
        "sendIndexes": chosen.iter().map(|s| s["index"].clone()).collect::<Vec<_>>(),
        "ssrcs": taken.iter().map(|s| s.receiver_ssrc).collect::<Vec<_>>(),
        "constraints": t.constraints.clone(), "receiverRtcpEventLog": [], "rtpExtensions": [["adaptive_playout_delay"]]}});
    let ssrc_of = |video: bool| {
        taken
            .iter()
            .find(|s| s.video == video)
            .map_or(0, |s| s.ssrc)
    };
    let m = Arc::new(Mutex::new(Mirrored {
        video: ssrc_of(true),
        audio: ssrc_of(false),
        ..Default::default()
    }));
    t.mirror = Some(m.clone());
    std::thread::spawn(move || receive(sock, taken, m));
    answer
}

/// The receiver's UDP side, until the session is dropped from the TV (`Mirrored` has no other owner).
fn receive(sock: UdpSocket, mut streams: Vec<Taken>, m: Arc<Mutex<Mirrored>>) {
    sock.set_read_timeout(Some(Duration::from_millis(5)))
        .unwrap();
    let mut buf = [0u8; 2048];
    let mut last_feedback = Instant::now();
    while Arc::strong_count(&m) > 1 {
        let mut changed = false;
        // Whatever has come is read before the feedback is made: a packet waiting in this socket is not missing (a
        // busy test machine can leave many here, and they would be NACKed and sent again).
        let mut got = sock.recv_from(&mut buf).ok();
        while let Some((n, from)) = got {
            let _ = sock.connect(from);
            m.lock().unwrap().from = Some(from);
            let b = &buf[..n];
            if let Some((ssrc, ntp, ts)) = rtcp::parse_sender_report(b) {
                m.lock().unwrap().reports.push((ssrc, ts));
                if let Some(s) = streams.iter().find(|s| s.ssrc == ssrc) {
                    let rr = rtcp::receiver_report(s.receiver_ssrc, ssrc, rtcp::report_id(ntp), 0);
                    if !m.lock().unwrap().mute {
                        let _ = sock.send(&rr);
                    }
                }
            } else if let Some(p) = rtp::parse(b) {
                if let Some(s) = streams.iter_mut().find(|s| s.ssrc == p.ssrc) {
                    changed |= take_packet(s, &p, &m);
                }
            }
            let _ = sock.set_nonblocking(true);
            got = sock.recv_from(&mut buf).ok();
            let _ = sock.set_nonblocking(false);
        }
        let mut mm = m.lock().unwrap();
        if std::mem::take(&mut mm.picture_lost) {
            if let Some(v) = streams.iter().find(|s| s.video) {
                let _ = sock.send(&rtcp::picture_loss(v.receiver_ssrc, v.ssrc));
            }
        }
        if mm.mute || !(changed || last_feedback.elapsed() > Duration::from_millis(30)) {
            continue;
        }
        drop(mm);
        last_feedback = Instant::now();
        for s in &streams {
            if s.newest >= 0 {
                let _ = sock.send(&feedback(s));
            }
        }
    }
}

/// One RTP packet in; true when it completed a frame.
fn take_packet(s: &mut Taken, p: &rtp::Packet, m: &Mutex<Mirrored>) -> bool {
    let id = if s.newest < 0 {
        p.frame as i64
    } else {
        rtcp::expand(p.frame, s.newest + 127)
    };
    if id <= s.checkpoint || s.complete.contains(&id) {
        m.lock().unwrap().duplicates += 1;
        return false;
    }
    {
        let mut mm = m.lock().unwrap();
        if let Some(i) = mm.lose.iter().position(|l| *l == (id, p.packet_id)) {
            mm.lose.remove(i);
            mm.lost.push((id, p.packet_id));
            return false;
        }
        if mm.lost.contains(&(id, p.packet_id)) {
            mm.came_again.push((id, p.packet_id));
        }
    }
    s.newest = s.newest.max(id);
    if p.packet_id == 0 && p.new_delay_ms > 0 {
        s.delay_ms = p.new_delay_ms;
    }
    let f = s.partial.entry(id).or_default();
    f.last = p.last_packet_id;
    f.have.insert(p.packet_id, p.payload.to_vec());
    if p.packet_id == 0 {
        f.new_delay_ms = p.new_delay_ms;
    }
    if f.have.len() != f.last as usize + 1 {
        return false;
    }
    let f = s.partial.remove(&id).unwrap();
    let mut data: Vec<u8> = (0..=f.last).flat_map(|i| f.have[&i].clone()).collect();
    s.cipher.apply(id as u32, &mut data);
    m.lock().unwrap().frames.push(Got {
        ssrc: s.ssrc,
        id,
        key: p.key,
        referenced: p.referenced,
        rtp_timestamp: p.rtp_timestamp,
        new_delay_ms: f.new_delay_ms,
        data,
    });
    s.complete.insert(id);
    while s.complete.remove(&(s.checkpoint + 1)) {
        s.checkpoint += 1;
    }
    true
}

/// Cast feedback for a stream: the checkpoint, every missing packet (a whole frame when none of it came), later
/// frames complete.
fn feedback(s: &Taken) -> Vec<u8> {
    let mut nacks = Vec::new();
    for id in s.checkpoint + 1..=s.newest {
        if s.complete.contains(&id) {
            continue;
        }
        match s.partial.get(&id) {
            None => nacks.push(rtcp::Nack {
                frame: id as u8,
                packet: rtcp::ALL_PACKETS,
                more: 0,
            }),
            Some(f) => {
                // The newest frame's packets after the last one that came may be on their way still (the sender sends
                // a frame's packets in order, a frame after the last): only those before it are missing.
                let upto = if id == s.newest {
                    f.have.keys().max().copied().unwrap_or(0)
                } else {
                    f.last
                };
                nacks.extend(
                    (0..=upto)
                        .filter(|p| !f.have.contains_key(p))
                        .map(|p| rtcp::Nack {
                            frame: id as u8,
                            packet: p,
                            more: 0,
                        }),
                )
            }
        }
    }
    nacks.truncate(255);
    let acks: Vec<u32> = s
        .complete
        .iter()
        .map(|id| (id - s.checkpoint) as u32)
        .filter(|a| *a >= 2)
        .collect();
    rtcp::feedback(
        s.receiver_ssrc,
        s.ssrc,
        s.checkpoint as u8,
        s.delay_ms,
        &nacks,
        &acks,
    )
}
