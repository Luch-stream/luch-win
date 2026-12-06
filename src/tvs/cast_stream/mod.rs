//! Screen mirroring to a TV with Google Cast and no Luch app (Chromecast, Google TV, Android TV): Cast Streaming, the
//! way Chrome mirrors a tab. Over CASTV2 we launch the mirroring receiver (app `0F5096E8`; `85CDB22F` for sound only),
//! OFFER the streams we can encode and read the ANSWER (the UDP port, the streams taken, the receiver's limits); the
//! media then goes as RTP over UDP, each frame encrypted, with RTCP both ways (sender.rs).
//!
//! The session looks to `mirror::run` like a Luch receiver's control channel: it takes the `start`, answers `ready`
//! (or refuses the sound), turns the receiver's picture-loss reports into `keyframe` and its numbers into `stats`, and
//! tells `stop` when the TV closes the app. The media leaves through `Media`, which `mirror.rs` gets in place of UDP
//! sockets. To `Tvs` it is a session like a cast video's, so `SetVolume`, `StopCast` and a newer cast reach it.
//!
//! The sound is Opus when the TV takes it, else AAC-LC with ADTS headers (aac.rs), encoded here from PCM.
//!
//! luchd's `tv/cast_stream/`, unchanged but for the socket's binding (the TV's LAN address, `super::local_of`) and
//! the AAC encoder (Media Foundation's).
//!
//! References: Open Screen's `cast/streaming` (Chromium, BSD-3-Clause) for the wire formats and the sender's rules,
//! and castctl (MIT, Peter Rekdal Khan-Sunde) for what real Google TV and Sony receivers took: payload types 96/127,
//! `supportedAppTypes` in the LAUNCH, "Playing" within about a second.

pub mod aac;
pub mod crypto;
pub mod offer;
pub mod rtcp;
pub mod rtp;
pub mod sender;

use std::{
    collections::HashMap,
    net::UdpSocket,
    sync::{
        atomic::{AtomicU16, Ordering},
        Arc,
    },
    time::Duration,
};

use ring::rand::SecureRandom;
use serde_json::{json, Value};
use tokio::{
    sync::{broadcast, mpsc},
    time::timeout,
};

use super::{
    castv2::{self, Channel, Launched, NS_CONNECTION, NS_HEARTBEAT, NS_RECEIVER, PLATFORM},
    Ask, Cmd, Device, Ends, Reply, Session,
};
pub use sender::Stream;

pub const MIRRORING_APP: &str = "0F5096E8";
pub const AUDIO_APP: &str = "85CDB22F";
/// Where a session's playout delay starts: what castctl found Google TV and BRAVIA receivers keep up with.
pub const DEFAULT_DELAY_MS: u16 = 100;
const OPUS: &str = "audio/opus";
const PING_EVERY: Duration = Duration::from_secs(5);
const DEAD_AFTER: Duration = Duration::from_secs(15);

static START_DELAY: AtomicU16 = AtomicU16::new(0);

/// The playout delay a new session starts at (ms): `LUCH_CAST_DELAY_MS`, else the last `set_start_delay`, else
/// DEFAULT_DELAY_MS.
pub fn start_delay() -> u16 {
    std::env::var("LUCH_CAST_DELAY_MS")
        .ok()
        .and_then(|v| v.trim().parse::<u16>().ok())
        .or(Some(START_DELAY.load(Ordering::Relaxed)).filter(|d| *d > 0))
        .unwrap_or(DEFAULT_DELAY_MS)
        .clamp(1, offer::MAX_DELAY_MS)
}

pub fn set_start_delay(ms: u16) {
    START_DELAY.store(ms.min(offer::MAX_DELAY_MS), Ordering::Relaxed);
}

/// What to offer.
pub struct Want {
    /// The picture's codecs we can encode, best first (Luch's MIME names); none for sound only.
    pub codecs: Vec<&'static str>,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub kbps: u32,
    pub audio: bool,
    pub delay_ms: u16,
}

/// The session's streams, for the encoders to send through.
#[derive(Clone)]
pub struct Media {
    pub video: Option<Arc<Stream>>,
    pub audio: Option<Arc<Stream>>,
    /// The sound's codec: "audio/opus" (it takes Opus frames) or "audio/aac" (it takes PCM and encodes it).
    pub sound: Option<&'static str>,
}

impl Media {
    fn all(&self) -> impl Iterator<Item = &Arc<Stream>> {
        self.video.iter().chain(&self.audio)
    }

    /// Plays every stream `ms` after capture from its next frame on.
    pub fn set_delay(&self, ms: u16) {
        self.all()
            .for_each(|s| s.set_delay(ms.clamp(1, offer::MAX_DELAY_MS)));
    }

    pub fn delay_ms(&self) -> u16 {
        self.all().next().map(|s| s.delay_ms()).unwrap_or(0)
    }

    /// The receiver's side of `Stats` for this way.
    pub fn stats(&self) -> Value {
        let mut v = json!({"t": "stats", "way": "cast-stream", "delay_ms": self.delay_ms()});
        if let Some(s) = &self.video {
            v["video"] = s.stats();
        }
        if let Some(s) = &self.audio {
            v["audio"] = s.stats();
        }
        // The picture's numbers at the top, where `luchctl stats` reads them.
        let main = if self.video.is_some() {
            &v["video"]
        } else {
            &v["audio"]
        }
        .clone();
        for k in [
            "rtt_ms",
            "receiver_delay_ms",
            "retransmits",
            "ack_lag_ms",
            "dropped",
        ] {
            v[k] = main[k].clone();
        }
        v
    }
}

/// A mirroring session on a TV, set up.
pub struct Started {
    /// The picture's codec the TV took; None for sound only.
    pub codec: Option<&'static str>,
    pub width: u32,
    pub height: u32,
    pub kbps: u32,
    pub media: Media,
    /// The control channel for `mirror::run`.
    pub cmd: mpsc::Sender<Cmd>,
    pub events: broadcast::Receiver<Value>,
    /// For `Tvs`: volume, stop, and leaving the TV to a newer cast.
    pub session: Session,
}

fn random<const N: usize>() -> Result<[u8; N], String> {
    let mut b = [0u8; N];
    ring::rand::SystemRandom::new()
        .fill(&mut b)
        .map_err(|_| "no randomness for the stream keys".to_string())?;
    Ok(b)
}

/// The biggest even size inside `max` with the shape of `w`x`h`.
fn fit(w: u32, h: u32, max: Option<(u32, u32)>) -> (u32, u32) {
    match max {
        Some((mw, mh)) if mw > 0 && mh > 0 && (w > mw || h > mh) => {
            let s = (mw as f64 / w as f64).min(mh as f64 / h as f64);
            let even = |x: f64| ((x as u32) & !1).max(2);
            (even(w as f64 * s), even(h as f64 * s))
        }
        _ => (w, h),
    }
}

/// Launches the mirroring receiver on `d`, offers `want` and opens the streams the TV takes.
pub async fn start(d: &Device, want: Want) -> Result<Started, String> {
    let sound_only = want.codecs.is_empty();
    let mut app = if sound_only { AUDIO_APP } else { MIRRORING_APP };
    let web = || json!({"supportedAppTypes": ["WEB"]});
    let launched = match castv2::launch(d, app, web()).await {
        // Some Google TVs (an XGIMI's mediashell) lack the audio receiver: the mirroring one takes sound alone too.
        Err(e) if app == AUDIO_APP && e.contains("NOT_FOUND") => {
            eprintln!(
                "[luch-win] {}: no Cast audio receiver ({e}); sound through the mirroring one",
                d.name
            );
            app = MIRRORING_APP;
            castv2::launch(d, app, web()).await
        }
        r => r,
    };
    let Launched {
        mut ch,
        app_session,
        transport,
        volume,
    } = launched?;
    match negotiate(&mut ch, &transport, d, &want).await {
        Ok((media, chosen, events)) => {
            let (cmd, cmd_rx) = mpsc::channel(16);
            let (session, ends, _) = super::session();
            let bridge = Bridge {
                ch,
                app: app.to_string(),
                app_session,
                transport,
                volume,
                media: media.clone(),
                events: events.clone(),
                pending: HashMap::new(),
            };
            let rx = events.subscribe();
            tokio::spawn(bridge.run(cmd_rx, ends));
            Ok(Started {
                codec: chosen.0,
                width: chosen.1 .0,
                height: chosen.1 .1,
                kbps: chosen.2,
                media,
                cmd,
                events: rx,
                session,
            })
        }
        Err(e) => {
            ch.close_app(&app_session, &transport).await;
            Err(e)
        }
    }
}

type Chosen = (Option<&'static str>, (u32, u32), u32);

/// The OFFER and its ANSWER; the streams the TV took, opened.
async fn negotiate(
    ch: &mut Channel,
    transport: &str,
    d: &Device,
    want: &Want,
) -> Result<(Media, Chosen, broadcast::Sender<Value>), String> {
    let mut streams = Vec::new();
    for mime in want
        .codecs
        .iter()
        .copied()
        .filter(|m| offer::codec_name(m).is_some())
        // Opus first; AAC for a TV without it, when this system has the encoder.
        .chain(sound_offer(
            want.audio,
            aac::available(),
            std::env::var("LUCH_CAST_SOUND").ok().as_deref(),
        ))
    {
        streams.push(offer::Stream {
            index: streams.len() as u32,
            mime,
            // 31 bits, as Chrome's: some receivers read SSRCs as signed.
            ssrc: u32::from_be_bytes(random()?) >> 1,
            key: random()?,
            mask: random()?,
        });
    }
    let picture = offer::Picture {
        width: want.width,
        height: want.height,
        fps: want.fps,
        kbps: want.kbps,
    };
    let seq = u64::from(u32::from_be_bytes(random()?) >> 1);
    let io = |e: std::io::Error| e.to_string();
    ch.send(
        transport,
        offer::NS_WEBRTC,
        &offer::offer(seq, &streams, &picture, want.delay_ms),
    )
    .await
    .map_err(io)?;
    let answer = timeout(Duration::from_secs(10), async {
        loop {
            let m = ch.next().await.map_err(io)?;
            if let Some(a) = offer::answer(&m.body(), seq) {
                return a;
            }
        }
    })
    .await
    .map_err(|_| "the TV did not answer the stream offer".to_string())??;
    // Of what it took, ours in the order offered: the best first.
    let taken = |video: bool| {
        streams
            .iter()
            .find(|s| s.video() == video && answer.taken.iter().any(|(i, _)| *i == s.index))
            .cloned()
    };
    let (video, audio) = (taken(true), taken(false));
    if !sound_only(want) && video.is_none() {
        return Err(format!(
            "the TV took none of the pictures offered ({})",
            want.codecs.join(", ")
        ));
    }
    if sound_only(want) && audio.is_none() {
        return Err("the TV did not take the sound (Opus or AAC)".into());
    }
    let size = fit(want.width, want.height, answer.max_size);
    let kbps = answer
        .max_bps
        .map(|b| (b / 1000) as u32)
        .map_or(want.kbps, |cap| want.kbps.min(cap));
    let delay = answer
        .max_delay_ms
        .map_or(want.delay_ms, |m| want.delay_ms.min(m));

    let sock = Arc::new(udp_to(d, answer.udp_port).map_err(io)?);
    let (events, _) = broadcast::channel(64);
    let open = |s: offer::Stream| -> Result<Arc<Stream>, String> {
        // Weak: the channel must close with the session (the bridge), not live on in the streams.
        let tx = events.downgrade();
        Ok(Arc::new(Stream::new(
            sender::Config {
                ssrc: s.ssrc,
                payload_type: s.payload_type(),
                clock: s.clock(),
                video: s.video(),
                key: s.key,
                mask: s.mask,
                delay_ms: delay,
            },
            sock.clone(),
            u32::from_be_bytes(random()?),
            Box::new(move || {
                if let Some(tx) = tx.upgrade() {
                    let _ = tx.send(json!({"t": "keyframe"}));
                }
            }),
        )))
    };
    let codec = video.as_ref().map(|s| s.mime);
    let sound = audio.as_ref().map(|s| s.mime);
    let audio = match audio.map(open).transpose()? {
        Some(a) if sound == Some(aac::MIME) => match aac::Encoder::new() {
            Ok(e) => Some(Arc::new(Arc::into_inner(a).unwrap().with_aac(e))),
            Err(e) => {
                eprintln!("[luch-win] {}: no sound: {e}", d.name);
                None
            }
        },
        a => a,
    };
    let media = Media {
        video: video.map(open).transpose()?,
        sound: sound.filter(|_| audio.is_some()),
        audio,
    };
    sender::spawn_reader(sock, media.all().map(Arc::downgrade).collect());
    eprintln!(
        "[luch-win] {}: Cast Streaming to UDP {}: {} {}x{} at {} kbit/s{}, playout delay {delay} ms",
        d.name,
        answer.udp_port,
        codec.unwrap_or("no picture"),
        size.0,
        size.1,
        kbps,
        match media.sound {
            Some(aac::MIME) => ", AAC",
            Some(_) => ", Opus",
            None => ", no sound",
        },
    );
    Ok((media, (codec, size, kbps), events))
}

/// A UDP socket to the TV's `port`, bound to the LAN address the TV is reached from (`super::local_of`) in its
/// address's family, marked CS5 (Wi-Fi's video queue, as the Luch streams are; Windows keeps the mark only where a
/// policy lets it), with room for a key frame's burst.
fn udp_to(d: &Device, port: u16) -> std::io::Result<UdpSocket> {
    use socket2::{Domain, Protocol, Socket, Type};
    let to = std::net::SocketAddr::new(d.address, port);
    let s = Socket::new(Domain::for_address(to), Type::DGRAM, Some(Protocol::UDP))?;
    super::bind_near(&s, super::local_of(d), d.address)?;
    if d.address.is_ipv4() {
        let _ = s.set_tos_v4(40 << 2);
    } else {
        // Windows has no IPV6_TCLASS to set: the class goes with qWAVE there, not set here.
        #[cfg(not(windows))]
        let _ = s.set_tclass_v6(40 << 2);
    }
    let _ = s.set_send_buffer_size(1 << 20);
    s.connect(&to.into())?;
    Ok(s.into())
}

fn sound_only(want: &Want) -> bool {
    want.codecs.is_empty()
}

/// The CASTV2 side of a running session.
struct Bridge {
    ch: Channel,
    app: String,
    app_session: String,
    transport: String,
    volume: Value,
    media: Media,
    events: broadcast::Sender<Value>,
    pending: HashMap<u64, Reply>,
}

impl Bridge {
    async fn run(mut self, mut cmd: mpsc::Receiver<Cmd>, mut ends: Ends) {
        let mut ping = tokio::time::interval(PING_EVERY);
        let mut second = tokio::time::interval(Duration::from_secs(1));
        let why = loop {
            tokio::select! {
                c = cmd.recv() => match c {
                    Some(Cmd::Send(v)) if v["t"] == "start" => {
                        // The sound the TV did not take is refused as a Luch receiver refuses it: the picture goes on.
                        let reply = if v.get("audio").is_some() && self.media.audio.is_none() {
                            json!({"t": "error", "code": "codec", "detail": OPUS, "for": "start"})
                        } else {
                            json!({"t": "ready", "way": "cast-stream"})
                        };
                        let _ = self.events.send(reply);
                    }
                    Some(Cmd::Send(v)) if v["t"] != "stop" => {}
                    Some(_) | None => {
                        self.ch.close_app(&self.app_session, &self.transport).await;
                        break "sender";
                    }
                },
                Some((a, reply)) = ends.asks.recv() => match a {
                    Ask::Volume(v) => {
                        let r = castv2::volume_request(&self.volume, &v);
                        match self.ch.request(PLATFORM, NS_RECEIVER, r).await {
                            Ok(id) => { self.pending.insert(id, reply); }
                            Err(_) => { let _ = reply.send(Err("the TV went away".into())); break "gone"; }
                        }
                    }
                    Ask::Stop => {
                        self.ch.close_app(&self.app_session, &self.transport).await;
                        let _ = reply.send(Ok(json!({})));
                        break "sender";
                    }
                    // Something newer plays there for us: its own app has taken the TV.
                    Ask::Leave => {
                        let _ = reply.send(Ok(json!({})));
                        let _ = self.events.send(json!({"t": "stop", "by": "receiver", "reason": "replaced"}));
                        break "replaced";
                    }
                    Ask::Cmd(_) => {
                        let _ = reply.send(Err("the TV shows this screen: there is nothing to pause or seek".into()));
                    }
                },
                _ = ping.tick() => {
                    if self.ch.last_in.elapsed() > DEAD_AFTER { break "gone"; }
                    if self.ch.send(PLATFORM, NS_HEARTBEAT, &json!({"type": "PING"})).await.is_err() { break "gone"; }
                }
                _ = second.tick() => {
                    let stats = self.media.stats();
                    if let Some(rtt) = stats["rtt_ms"].as_f64() {
                        let _ = self.events.send(json!({"t": "_rtt", "ms": rtt}));
                    }
                    let _ = self.events.send(stats);
                }
                m = self.ch.next() => {
                    let Ok(m) = m else { break "gone" };
                    let v = m.body();
                    let answer = v["requestId"].as_u64().filter(|id| *id != 0).and_then(|id| self.pending.remove(&id));
                    match v["type"].as_str().unwrap_or("") {
                        "RECEIVER_STATUS" => {
                            if v["status"]["volume"].is_object() { self.volume = v["status"]["volume"].clone(); }
                            if let Some(r) = answer { let _ = r.send(Ok(castv2::volume_now(&self.volume))); }
                            // Closed on the TV (Home, Back), or another app or phone took it.
                            if castv2::app_in(&v, &self.app).is_none_or(|(s, _)| s != self.app_session) {
                                let _ = self.events.send(json!({"t": "stop", "by": "receiver", "reason": "screen_closed"}));
                                break "receiver";
                            }
                        }
                        "CLOSE" if m.namespace == NS_CONNECTION => {
                            let _ = self.events.send(json!({"t": "stop", "by": "receiver", "reason": "screen_closed"}));
                            break "receiver";
                        }
                        ty => if let Some(r) = answer {
                            let _ = r.send(Err(v["reason"].as_str().unwrap_or(ty).to_string()));
                        },
                    }
                }
            }
        };
        for (_, r) in self.pending.drain() {
            let _ = r.send(Err("the TV no longer mirrors".into()));
        }
        ends.tell.stopped(why);
    }
}

/// The sound's codecs offered, best first: Opus, then AAC where this build can encode it. `LUCH_CAST_SOUND` (`aac`
/// or `opus`) offers one alone, to try the other on a TV that takes both.
fn sound_offer(audio: bool, aac_ok: bool, only: Option<&str>) -> Vec<&'static str> {
    match (audio, only) {
        (false, _) => vec![],
        (true, Some("aac")) if aac_ok => vec![aac::MIME],
        (true, Some("opus")) => vec![OPUS],
        (true, _) if aac_ok => vec![OPUS, aac::MIME],
        (true, _) => vec![OPUS],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_sound_offered_is_opus_then_aac_or_one_alone_when_asked() {
        let (o, a) = (OPUS, aac::MIME);
        assert_eq!(sound_offer(true, true, None), vec![o, a]);
        assert_eq!(sound_offer(true, false, None), vec![o]);
        assert_eq!(sound_offer(true, true, Some("aac")), vec![a]);
        assert_eq!(
            sound_offer(true, false, Some("aac")),
            vec![o],
            "no encoder: Opus all the same"
        );
        assert_eq!(sound_offer(true, true, Some("opus")), vec![o]);
        assert!(sound_offer(false, true, Some("aac")).is_empty());
    }

    #[test]
    fn a_picture_is_fitted_to_what_the_tv_takes() {
        assert_eq!(fit(1920, 1080, None), (1920, 1080));
        assert_eq!(fit(1920, 1080, Some((1280, 720))), (1280, 720));
        assert_eq!(fit(1728, 1080, Some((1280, 720))), (1152, 720));
        assert_eq!(fit(1280, 720, Some((1920, 1080))), (1280, 720));
    }
}
