//! Miracast (Wi-Fi Display) source: luchd mirrors to a TV or adapter that has no Luch, over the sink's own protocol
//! (docs/miracast.md). The picture and sound are luchd's own capture and encoder (mirror.rs), as for a Luch receiver;
//! only their way out differs: an RTSP session (`rtsp`), MPEG-TS over RTP (`ts`, `send`), and what real sinks need
//! beyond the spec (`quirks`).
//!
//! How the sink is reached is a `Reach`: over the normal network with MS-MICE (`mice`), or over a Wi-Fi Direct group
//! (luchd's p2p/session.rs; not here: Windows keeps its Wi-Fi Direct radio to itself, see docs/other-tvs.md). Either
//! way the sink ends up connecting to our RTSP port, and the rest is the same.
//!
//! luchd's `tv/wfd/`, unchanged but for the frames' way in (`Opened::sink`, tvs::show).

pub mod dtls;
pub mod mice;
pub mod proto;
pub mod quirks;
pub mod rtsp;
pub mod send;
pub mod ts;

#[cfg(test)]
pub(crate) mod fake_sink;
#[cfg(test)]
pub(crate) mod tests;

use std::{
    net::{IpAddr, SocketAddr},
    sync::Arc,
    time::{Duration, Instant},
};

use serde_json::{json, Value};
use tokio::{
    net::TcpListener,
    sync::{broadcast, mpsc},
};

use super::{BoxFuture, Cmd};
use proto::{Codec, Message};

/// The RTSP port a Wi-Fi Direct sink connects to (the source's WFD device information says it).
pub const RTSP_PORT: u16 = 7236;
/// How long a sink has to connect to our RTSP port once invited (MS-MICE's session establishment timer).
pub const CONNECT_WAIT: Duration = Duration::from_secs(30);

/// Why a session ended, when it ended as people end it: from here (StopMirror), or from the TV.
pub const STOPPED: &str = "stopped";
pub const SINK_ENDED: &str = "the sink ended the session";
pub const SINK_STOPPED: &str = "the sink stopped the projection";

/// Whether `serve`'s answer is an ordinary end; any other (the link lost, the RTSP connection broken) is a failure
/// the person is told of.
pub fn ordinary_end(why: &str) -> bool {
    [STOPPED, SINK_ENDED, SINK_STOPPED].contains(&why)
}

/// A sink that can be brought to connect to our RTSP port: what a Wi-Fi Direct group (once it is up) or an MS-MICE
/// sink on the LAN offers the session. For a formed group (p2p/session.rs): `sink` is the peer's address in the
/// group, `local` ours on the group's interface, `listener` our 7236 there, bound as soon as the group was up,
/// `invite` has nothing left to do (the sink connects to 7236, as our WFD IE said), `gone` resolves when the group is
/// removed, and `end` removes it.
pub trait Reach: Send {
    /// The sink's address: RTSP is accepted from it alone, and RTP goes there.
    fn sink(&self) -> IpAddr;
    /// Our address on the sink's link: the RTSP listener and RTP socket are bound to it.
    fn local(&self) -> IpAddr;
    /// The port the sink connects to: 7236 over Wi-Fi Direct; 0 (any, said to the sink) for MS-MICE.
    fn rtsp_port(&self) -> u16 {
        RTSP_PORT
    }
    /// The RTSP listener, when it is bound already (a sink that connects by itself may do so before `open` runs);
    /// None: `open` binds `local()` and `rtsp_port()`.
    fn listener(&mut self) -> Option<TcpListener> {
        None
    }
    /// Tells the sink to connect to `rtsp` (MS-MICE's SOURCE_READY); returns once it was told.
    fn invite(&mut self, rtsp: SocketAddr) -> BoxFuture<'_, Result<(), String>>;
    /// Resolves, with why, when the sink turned the invitation down before connecting; never otherwise.
    fn refused(&mut self) -> BoxFuture<'_, String> {
        Box::pin(std::future::pending())
    }
    /// Resolves, with why, when the link ends or the sink ends the projection outside RTSP; never otherwise.
    fn gone(&mut self) -> BoxFuture<'_, String>;
    /// Ends the projection on the link (MS-MICE's STOP_PROJECTION, the P2P group's removal).
    fn end(&mut self) -> BoxFuture<'_, ()>;
}

impl Reach for Box<dyn Reach> {
    fn sink(&self) -> IpAddr {
        (**self).sink()
    }
    fn local(&self) -> IpAddr {
        (**self).local()
    }
    fn rtsp_port(&self) -> u16 {
        (**self).rtsp_port()
    }
    fn listener(&mut self) -> Option<TcpListener> {
        (**self).listener()
    }
    fn invite(&mut self, rtsp: SocketAddr) -> BoxFuture<'_, Result<(), String>> {
        (**self).invite(rtsp)
    }
    fn refused(&mut self) -> BoxFuture<'_, String> {
        (**self).refused()
    }
    fn gone(&mut self) -> BoxFuture<'_, String> {
        (**self).gone()
    }
    fn end(&mut self) -> BoxFuture<'_, ()> {
        (**self).end()
    }
}

/// A session agreed on up to PLAY: the sink waits for the stream.
pub struct Opened {
    pub conn: rtsp::Conn,
    pub neg: rtsp::Negotiated,
    pub reach: Box<dyn Reach>,
    pub sender: Arc<send::Sender>,
    /// The sink's name, for the log and the stats.
    pub name: String,
    /// How often M16 goes out (`rtsp::KEEPALIVE`; shorter in the tests).
    pub keepalive: Duration,
}

impl Opened {
    /// The session's picture codec as mirror.rs names it.
    pub fn codec(&self) -> &'static str {
        match self.neg.video.codec {
            Codec::H264 => crate::tvs::mime::AVC,
            Codec::H265 => crate::tvs::mime::HEVC,
        }
    }

    /// The H.264 profile promised in M4, by FFmpeg's name.
    pub fn profile(&self) -> Option<&'static str> {
        match (self.neg.video.codec, self.neg.video.profile) {
            (Codec::H264, proto::CBP) => Some("constrained_baseline"),
            (Codec::H264, _) => Some("high"),
            (Codec::H265, _) => None,
        }
    }

    /// Where the frames go.
    pub fn sink(&self) -> Arc<dyn super::MediaSink> {
        self.sender.clone()
    }
}

/// Invites the sink, takes its RTSP connection, and agrees on the stream up to PLAY. However it fails, the link is
/// ended (`Reach::end`): no group or projection is left behind.
pub async fn open(
    mut reach: Box<dyn Reach>,
    ours: &proto::Ours,
    name: &str,
) -> Result<Opened, String> {
    match agree(&mut reach, ours, name).await {
        Ok((conn, neg, sender)) => Ok(Opened {
            conn,
            neg,
            reach,
            sender,
            name: name.to_string(),
            keepalive: rtsp::KEEPALIVE,
        }),
        Err(e) => {
            reach.end().await;
            Err(e)
        }
    }
}

async fn agree(
    reach: &mut Box<dyn Reach>,
    ours: &proto::Ours,
    name: &str,
) -> Result<(rtsp::Conn, rtsp::Negotiated, Arc<send::Sender>), String> {
    let local = reach.local();
    let listener = match reach.listener() {
        Some(l) => l,
        None => TcpListener::bind((local, reach.rtsp_port()))
            .await
            .map_err(|e| format!("RTSP port {}: {e}", reach.rtsp_port()))?,
    };
    let at = listener.local_addr().map_err(|e| e.to_string())?;
    reach.invite(at).await?;
    let until = Instant::now() + CONNECT_WAIT;
    let stream = loop {
        let left = until.saturating_duration_since(Instant::now());
        let accepted = tokio::select! {
            a = tokio::time::timeout(left, listener.accept()) => a,
            why = reach.refused() => return Err(format!("{name} {why}")),
        };
        match accepted {
            Err(_) => {
                return Err(format!(
                    "{name} did not connect (allowed on the TV? the TV asks once for a new source)"
                ))
            }
            Ok(Err(e)) => return Err(format!("RTSP accept: {e}")),
            Ok(Ok((s, from))) if from.ip() == reach.sink() => break s,
            Ok(Ok((_, from))) => {
                eprintln!("[luch-win] miracast: a connection from {from} is not {name}'s")
            }
        }
    };
    let rtp_sock = send::Sender::socket(local).map_err(|e| format!("RTP socket: {e}"))?;
    let mut conn = rtsp::Conn::new(stream).map_err(|e| e.to_string())?;
    conn.server_port = rtp_sock.local_addr().map_err(|e| e.to_string())?.port();
    let mut neg = rtsp::negotiate(&mut conn, ours, name, local).await?;
    if let Some(port) = conn.await_setup().await? {
        neg.rtp.set_port(port);
    }
    conn.await_play().await?;
    let knobs = send::Knobs {
        video: ts::VideoInfo {
            codec: neg.video.codec,
            profile: neg.video.profile,
            level: neg.video.level,
        },
        audio: neg.audio,
        aac: false,
        lead_us: neg.quirks.lead_ms as u64 * 1000,
        floor_kbps: neg.quirks.floor_kbps,
    };
    let sender =
        Arc::new(send::Sender::open(rtp_sock, neg.rtp, knobs).map_err(|e| format!("RTP: {e}"))?);
    eprintln!(
        "[luch-win] miracast {name} ({}): {} {:?} level {}, sound {}, quirks {:?}",
        neg.agent,
        neg.video.mode,
        neg.video.codec,
        neg.video.level,
        if neg.audio { "LPCM" } else { "none" },
        neg.rules
    );
    // The sink's whole M3 answer: what a new golden test or quirk is made from.
    eprintln!("[luch-win] miracast {name}: M3 {:?}", neg.caps.0);
    Ok((conn, neg, sender))
}

/// How the session asks the sink for lower latency, for the stats.
fn latency_mode(o: &Opened, sec_on: bool) -> &'static str {
    if sec_on {
        "wfd_sec_low_latency_mode on"
    } else if o.neg.quirks.ms_low_latency
        && o.neg.caps.has("microsoft_latency_management_capability")
    {
        "microsoft low"
    } else {
        "default"
    }
}

/// Runs the session until either side ends it: answers the mirroring session's `start` with a `ready`, turns the
/// sink's keyframe requests into `keyframe` events and its end into a `stop`, sends keep-alives, and the sink's
/// numbers each second as the receiver's `stats`. Returns why it ended.
pub async fn serve(
    mut o: Opened,
    mut cmd: mpsc::Receiver<Cmd>,
    events: broadcast::Sender<Value>,
) -> String {
    let mut keepalive =
        tokio::time::interval_at(tokio::time::Instant::now() + o.keepalive, o.keepalive);
    let mut second = tokio::time::interval(Duration::from_secs(1));
    let mut keepalive_on = o.neg.quirks.keepalive;
    let mut pending: Vec<(u32, &'static str)> = Vec::new();
    let (mut idr_requests, mut sec_on, mut full_asks) = (0u64, false, 0u32);
    let mut last_bytes = 0u64;
    let uri = "rtsp://localhost/wfd1.0";
    let mut by_sink = true;
    let why = loop {
        tokio::select! {
            r = o.conn.readable() => {
                if let Err(e) = r {
                    break e;
                }
                let mut ended = None;
                for h in o.conn.take_heard() {
                    match h {
                        rtsp::Heard::Idr => {
                            idr_requests += 1;
                            let _ = events.send(json!({"t": "keyframe"}));
                        }
                        rtsp::Heard::Teardown => ended = Some(SINK_ENDED.to_string()),
                        rtsp::Heard::Set(p) => {
                            eprintln!("[luch-win] miracast {}: the sink set {:?}", o.name, p.0);
                            // A Samsung in Multi View shows us in a corner until asked for the whole screen.
                            if o.neg.quirks.sec_full_view && p.get("wfd_sec_view_mode") == Some("multi") && full_asks < 2 {
                                full_asks += 1;
                                let m = Message::request("SET_PARAMETER", uri).body("wfd_sec_view_mode: full\r\n");
                                if let Ok(c) = o.conn.send(m).await {
                                    pending.push((c, "full view"));
                                }
                            }
                        }
                        rtsp::Heard::Pause => {
                            eprintln!("[luch-win] miracast {}: paused by the sink", o.name);
                            o.sender.pause();
                        }
                        // PLAY after a PAUSE: on again, from a keyframe with its SPS/PPS.
                        rtsp::Heard::Play if o.sender.paused() => {
                            eprintln!("[luch-win] miracast {}: playing again", o.name);
                            o.sender.resume();
                            let _ = events.send(json!({"t": "keyframe"}));
                        }
                        rtsp::Heard::Play | rtsp::Heard::Setup { .. } => {}
                    }
                }
                if let Some(e) = ended {
                    break e;
                }
                for a in o.conn.take_answers() {
                    let what = pending.iter().position(|(c, _)| Some(*c) == a.cseq()).map(|i| pending.remove(i).1);
                    if a.code() != Some(200) {
                        eprintln!("[luch-win] miracast {}: {} answered {:?}", o.name, what.unwrap_or("?"), a.start);
                        // A sink that refuses our keep-alive keeps the session without it (LG, fluxcast).
                        if what == Some("M16") {
                            keepalive_on = false;
                        }
                    }
                }
                // Samsung's low latency mode, once the TV has shown it speaks its extensions.
                if o.neg.quirks.sec_low_latency && o.conn.sec_seen && !sec_on {
                    sec_on = true;
                    let m = Message::request("SET_PARAMETER", uri).body("wfd_sec_low_latency_mode: on\r\n");
                    if let Ok(c) = o.conn.send(m).await {
                        pending.push((c, "low latency"));
                    }
                }
            }
            _ = keepalive.tick(), if keepalive_on => {
                match o.conn.send(Message::request("GET_PARAMETER", uri)).await {
                    Ok(c) => pending.push((c, "M16")),
                    Err(e) => break e,
                }
            }
            c = cmd.recv() => match c {
                Some(Cmd::Send(v)) if v["t"] == "start" => {
                    let _ = events.send(json!({"t": "ready"}));
                }
                Some(Cmd::Send(v)) if v["t"] == "stop" => { by_sink = false; break STOPPED.to_string() }
                Some(Cmd::Send(_)) => {}
                Some(Cmd::Bye) | None => { by_sink = false; break STOPPED.to_string() }
            },
            why = o.reach.gone() => break why,
            _ = second.tick() => {
                let stream = o.sender.stats();
                let bytes = stream["bytes"].as_u64().unwrap_or(0);
                let mbps = (bytes - last_bytes) as f64 * 8.0 / 1e6;
                last_bytes = bytes;
                let v = &o.neg.video;
                let _ = events.send(json!({
                    "t": "stats", "way": "miracast", "sink": o.name, "agent": o.neg.agent,
                    "mode": v.mode.to_string(),
                    "codec": format!("{:?} {} level {}.{}", v.codec, if v.profile == proto::CBP { "CBP" } else { "CHP" },
                                     v.level / 10, v.level % 10),
                    "sound": if o.neg.audio { "lpcm" } else { "none" },
                    "latency_mode": latency_mode(&o, sec_on), "idr_requests": idr_requests,
                    "paused": o.sender.paused(),
                    "mbps": (mbps * 10.0).round() / 10.0, "quirks": o.neg.rules, "stream": stream,
                    // What the sink offers that we do not do yet (docs/miracast.md): shown so a missing remote or
                    // a refused stream can be told apart.
                    "hdcp_offered": o.neg.caps.get("wfd_content_protection").is_some_and(proto::has_hdcp),
                    "uibc_offered": o.neg.caps.get("wfd_uibc_capability").map(proto::uibc_categories).unwrap_or_default(),
                }));
            }
        }
    };
    // Our end: the TEARDOWN trigger, then the sink's TEARDOWN (a moment at most), then the link.
    if !by_sink {
        let m = Message::request("SET_PARAMETER", uri).body("wfd_trigger_method: TEARDOWN\r\n");
        if o.conn.send(m).await.is_ok() {
            let until = Instant::now() + Duration::from_secs(2);
            while !o.conn.heard.contains(&rtsp::Heard::Teardown) {
                if !matches!(o.conn.next(until).await, Ok(Some(_))) {
                    break;
                }
            }
        }
    } else {
        let _ = events.send(json!({"t": "stop", "by": "receiver", "reason": "teardown"}));
    }
    o.reach.end().await;
    eprintln!("[luch-win] miracast {}: {why}", o.name);
    why
}
