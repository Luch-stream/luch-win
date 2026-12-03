//! The WFD source's RTSP session (WFD Technical Specification v2.1, section 6.4): we are the RTSP server the sink
//! connects to, yet we speak first. M1 (our OPTIONS), M2 (theirs), M3 (what the sink takes), M4 (what we chose), M5
//! (trigger SETUP), M6 SETUP and M7 PLAY from the sink; then M16 keep-alives from us, and from the sink: keyframe
//! requests (M13), its own keep-alives, PAUSE and TEARDOWN. Our end is an M5 trigger of TEARDOWN.
//!
//! A sink's request may come at any moment, even while we wait for the answer to ours (its M2 often comes before
//! the answer to our M1): every read answers the sink's requests as they come and keeps what they mean for later.

use std::{
    net::{IpAddr, SocketAddr},
    time::{Duration, Instant},
};

use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
};

use super::proto::{self, Message, Params};
use super::quirks::{self, Quirks};

/// What we tell the sink our methods are (M2).
pub const PUBLIC: &str =
    "org.wfa.wfd1.0, GET_PARAMETER, SET_PARAMETER, SETUP, PLAY, PAUSE, TEARDOWN";
/// The keep-alive timeout we announce in M6 (s); M16 goes out well within it.
pub const TIMEOUT: u32 = 30;
pub const KEEPALIVE: Duration = Duration::from_secs(20);
/// How long a sink has for each answer, and for SETUP and PLAY after M5.
pub const ANSWER: Duration = Duration::from_secs(5);
pub const SETUP_PLAY: Duration = Duration::from_secs(10);
const URI: &str = "rtsp://localhost/wfd1.0";

/// M3: what every sink must answer (section 6.4.3), and what R2 and Microsoft's sinks add. A sink that refuses the
/// longer list (an R1 sink may answer 451 to a name it does not know) is asked the short one again.
pub const M3_R1: [&str; 6] = [
    "wfd_video_formats",
    "wfd_audio_codecs",
    "wfd_client_rtp_ports",
    "wfd_content_protection",
    "wfd_uibc_capability",
    "wfd_display_edid",
];
pub const M3_MORE: [&str; 3] = [
    "wfd2_video_formats",
    "wfd2_audio_codecs",
    "microsoft_latency_management_capability",
];

/// What a sink's request meant, kept for the session to act on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Heard {
    Setup {
        client_port: Option<u16>,
    },
    Play,
    Pause,
    Teardown,
    /// M13: a keyframe, at once.
    Idr,
    /// A parameter the sink set (a Samsung's `wfd_sec_view_mode`, say), for the log.
    Set(Params),
}

/// One RTSP connection with a sink: framing, our CSeq, and the session's answers to the sink's requests.
pub struct Conn {
    stream: TcpStream,
    dec: proto::Decoder,
    cseq: u32,
    /// The sink's User-Agent, from its first request.
    pub agent: String,
    pub peer: SocketAddr,
    /// The session id from M6 on.
    pub session: String,
    /// Our RTP port, said in the answer to SETUP.
    pub server_port: u16,
    setup: bool,
    playing: bool,
    /// What the sink's requests meant, oldest first.
    pub heard: Vec<Heard>,
    /// The sink sent a `wfd_sec_*` parameter: it speaks Samsung's extensions.
    pub sec_seen: bool,
    /// The sink's OPTIONS (M2) came.
    options_seen: bool,
    /// Answers to our requests read by `readable`.
    answers: Vec<Message>,
}

impl Conn {
    pub fn new(stream: TcpStream) -> std::io::Result<Conn> {
        let peer = stream.peer_addr()?;
        stream.set_nodelay(true)?;
        Ok(Conn {
            stream,
            dec: proto::Decoder::default(),
            cseq: 0,
            agent: String::new(),
            peer,
            session: format!("{:08X}", uuid::Uuid::new_v4().as_u128() as u32),
            server_port: 0,
            setup: false,
            playing: false,
            heard: Vec::new(),
            sec_seen: false,
            options_seen: false,
            answers: Vec::new(),
        })
    }

    /// Our RTSP port, as the sink connected to it.
    #[cfg(test)]
    pub fn local_port(&self) -> u16 {
        self.stream.local_addr().map_or(0, |a| a.port())
    }

    /// The `Session` header: the id with its timeout, in every message after SETUP. Samsung answers 454 to an M16
    /// whose Session has no timeout (fluxcast #179).
    fn session_header(&self) -> String {
        format!("{};timeout={TIMEOUT}", self.session)
    }

    async fn write(&mut self, m: &Message) -> Result<(), String> {
        self.stream
            .write_all(&m.to_bytes())
            .await
            .map_err(|e| format!("RTSP write: {e}"))
    }

    /// Sends a request of ours; its CSeq, to match the answer by.
    pub async fn send(&mut self, mut m: Message) -> Result<u32, String> {
        self.cseq += 1;
        let cseq = self.cseq;
        m.headers.insert(0, ("CSeq".into(), cseq.to_string()));
        if self.setup {
            m = m.header("Session", self.session_header());
        }
        self.write(&m).await?;
        Ok(cseq)
    }

    /// The next message, a request of the sink's already answered; None once `until` passed or the sink tore the
    /// session down. An error when the sink closed the connection or sent no RTSP.
    pub async fn next(&mut self, until: Instant) -> Result<Option<Message>, String> {
        loop {
            if let Some(m) = self.dec.next()? {
                if m.code().is_none() {
                    self.answer(m.clone()).await?;
                    if self.heard.last() == Some(&Heard::Teardown) {
                        return Ok(None);
                    }
                }
                return Ok(Some(m));
            }
            let mut buf = [0u8; 4096];
            let left = until.saturating_duration_since(Instant::now());
            let n = match tokio::time::timeout(left, self.stream.read(&mut buf)).await {
                Err(_) => return Ok(None),
                Ok(r) => r.map_err(|e| format!("RTSP read: {e}"))?,
            };
            if n == 0 {
                return Err("the sink closed the connection".into());
            }
            self.dec.feed(&buf[..n]);
        }
    }

    /// Our request and its answer (the sink's requests meanwhile answered too).
    pub async fn request(&mut self, m: Message) -> Result<Message, String> {
        let what = m.method().unwrap_or("?").to_string();
        let cseq = self.send(m).await?;
        let until = Instant::now() + ANSWER;
        loop {
            match self.next(until).await? {
                Some(r) if r.code().is_some() && r.cseq() == Some(cseq) => return Ok(r),
                Some(_) => {} // the sink's request, or a late answer to an earlier one of ours
                None if self.heard.last() == Some(&Heard::Teardown) => {
                    return Err("the sink ended the session".into())
                }
                None => return Err(format!("the sink did not answer {what}")),
            }
        }
    }

    /// Answers a request of the sink as the spec says, strict on the order (SETUP before PLAY), and notes what it
    /// meant.
    async fn answer(&mut self, req: Message) -> Result<(), String> {
        if self.agent.is_empty() {
            if let Some(a) = req.get("User-Agent").or(req.get("Server")) {
                self.agent = a.to_string();
            }
        }
        let cseq = req.get("CSeq").unwrap_or("0").to_string();
        let method = req.method().unwrap_or("").to_string();
        let ok = || Message::response(200, "OK").header("CSeq", cseq.clone());
        let in_session = |m: Message, s: &Self| {
            if s.setup {
                m.header("Session", s.session_header())
            } else {
                m
            }
        };
        let reply = match method.as_str() {
            "OPTIONS" => {
                self.options_seen = true;
                ok().header("Public", PUBLIC)
            }
            "SETUP" => {
                let tr = req.get("Transport").unwrap_or("").to_string();
                if !tr.to_ascii_uppercase().contains("RTP/AVP")
                    || tr.to_ascii_uppercase().contains("TCP")
                {
                    Message::response(461, "Unsupported Transport").header("CSeq", cseq.clone())
                } else {
                    let client_port = tr
                        .split(';')
                        .find_map(|p| p.trim().strip_prefix("client_port="))
                        .and_then(|p| p.split('-').next()?.parse().ok());
                    self.setup = true;
                    self.heard.push(Heard::Setup { client_port });
                    ok().header("Session", self.session_header()).header(
                        "Transport",
                        format!(
                            "{tr};server_port={}-{}",
                            self.server_port,
                            self.server_port + 1
                        ),
                    )
                }
            }
            "PLAY" if !self.setup => Message::response(455, "Method Not Valid in This State")
                .header("CSeq", cseq.clone()),
            "PLAY" => {
                self.playing = true;
                self.heard.push(Heard::Play);
                in_session(ok(), self).header("Range", "npt=now-")
            }
            "PAUSE" => {
                self.playing = false;
                self.heard.push(Heard::Pause);
                in_session(ok(), self)
            }
            "TEARDOWN" => {
                self.playing = false;
                self.heard.push(Heard::Teardown);
                in_session(ok(), self).header("Connection", "close")
            }
            "GET_PARAMETER" | "SET_PARAMETER" => {
                let p = Params::parse(&req.body);
                if p.names().any(|n| n.starts_with("wfd_sec_")) {
                    self.sec_seen = true;
                }
                if p.has("wfd_idr_request") {
                    self.heard.push(Heard::Idr);
                } else if !p.0.is_empty() {
                    self.heard.push(Heard::Set(p));
                }
                // An empty GET_PARAMETER is the sink's own keep-alive.
                in_session(ok(), self)
            }
            _ => Message::response(501, "Not Implemented").header("CSeq", cseq.clone()),
        };
        self.write(&reply).await
    }

    /// Takes what the sink's requests meant since the last call.
    pub fn take_heard(&mut self) -> Vec<Heard> {
        std::mem::take(&mut self.heard)
    }

    /// Reads (and answers) whatever the sink sends; for the session's loop, where a read may be cancelled.
    pub async fn readable(&mut self) -> Result<(), String> {
        let mut buf = [0u8; 4096];
        let n = self
            .stream
            .read(&mut buf)
            .await
            .map_err(|e| format!("RTSP read: {e}"))?;
        if n == 0 {
            return Err("the sink closed the connection".into());
        }
        self.dec.feed(&buf[..n]);
        while let Some(m) = self.dec.next()? {
            if m.code().is_none() {
                self.answer(m).await?;
            } else {
                self.answers.push(m);
            }
        }
        Ok(())
    }
}

impl Conn {
    /// The answers to our requests that `readable` read.
    pub fn take_answers(&mut self) -> Vec<Message> {
        std::mem::take(&mut self.answers)
    }
}

/// What both sides agreed on, up to PLAY.
#[derive(Clone, Debug)]
pub struct Negotiated {
    pub video: proto::Choice,
    /// LPCM 48 kHz stereo goes to the sink (it plays it).
    pub audio: bool,
    /// Where the RTP goes.
    pub rtp: SocketAddr,
    pub quirks: Quirks,
    /// The quirk rules that matched.
    pub rules: Vec<&'static str>,
    pub agent: String,
    pub caps: Params,
}

/// M1 to M5: the sink's capabilities and our choice; then waits for SETUP (M6). `name` is the sink's name (for the
/// quirks), `local` our address on its link (the presentation URL), `server_port` our RTP port.
pub async fn negotiate(
    c: &mut Conn,
    ours: &proto::Ours,
    name: &str,
    local: IpAddr,
) -> Result<Negotiated, String> {
    // M1, then the sink's M2 (answered by `next`).
    let m1 = c
        .request(Message::request("OPTIONS", "*").header("Require", "org.wfa.wfd1.0"))
        .await?;
    if m1.code() != Some(200) {
        return Err(format!("the sink refused OPTIONS (M1): {:?}", m1.start));
    }
    let until = Instant::now() + ANSWER;
    while !c.saw_options() {
        if c.next(until).await?.is_none() {
            return Err("the sink sent no OPTIONS (M2)".into());
        }
    }
    // M3: the long list first, the short one if the sink refuses it.
    let ask =
        |names: &[&str]| Message::request("GET_PARAMETER", URI).body(proto::names_body(names));
    let all: Vec<&str> = M3_R1.iter().chain(M3_MORE.iter()).copied().collect();
    let mut m3 = c.request(ask(&all)).await?;
    if m3.code() != Some(200) {
        m3 = c.request(ask(&M3_R1)).await?;
    }
    if m3.code() != Some(200) {
        return Err(format!(
            "the sink refused GET_PARAMETER (M3): {:?}",
            m3.start
        ));
    }
    let caps = Params::parse(&m3.body);
    let sink = quirks::Sink {
        agent: c.agent.clone(),
        name: name.to_string(),
        caps: caps.clone(),
    };
    let (q, rules) = quirks::of(&sink);
    let r1 = caps.get("wfd_video_formats").and_then(proto::video_formats);
    let r2 = caps
        .get("wfd2_video_formats")
        .and_then(proto::wfd2_video_formats);
    let ours = proto::Ours {
        baseline_only: ours.baseline_only || q.baseline_only,
        ..ours.clone()
    };
    let video = proto::choose(r1.as_ref(), r2.as_ref(), &ours).ok_or_else(|| {
        format!(
            "no picture both sides have (the sink: {})",
            caps.get("wfd_video_formats").unwrap_or("none")
        )
    })?;
    let rtp_ports = caps
        .get("wfd_client_rtp_ports")
        .ok_or("the sink gave no RTP port (wfd_client_rtp_ports)")?
        .to_string();
    let rtp_port = proto::rtp_port(&rtp_ports)
        .ok_or_else(|| format!("no UDP port for RTP in {rtp_ports:?}"))?;
    // The sink's sound list in the format that answered: R2's when we speak R2 to it.
    let sound_list = if video.r2 {
        caps.get("wfd2_audio_codecs")
            .or(caps.get("wfd_audio_codecs"))
    } else {
        caps.get("wfd_audio_codecs")
    };
    let audio = sound_list.is_some_and(|s| proto::plays_lpcm(&proto::audio_codecs(s)));

    // M4: one choice of each. A Samsung ends the session after SETUP without wfd_content_protection and a sound codec.
    let mut m4 = Params::default();
    let sound = if audio {
        proto::LPCM_48K
    } else {
        proto::NO_SOUND
    };
    if video.r2 {
        m4 = m4
            .set("wfd2_video_formats", video.m4())
            .set("wfd2_audio_codecs", sound);
    } else {
        m4 = m4
            .set("wfd_video_formats", video.m4())
            .set("wfd_audio_codecs", sound);
    }
    m4 = m4
        .set(
            "wfd_presentation_URL",
            format!("rtsp://{local}/wfd1.0/streamid=0 none"),
        )
        .set("wfd_client_rtp_ports", rtp_ports.clone())
        .set("wfd_content_protection", "none");
    if q.ms_low_latency && caps.has("microsoft_latency_management_capability") {
        m4 = m4.set("microsoft_latency_management_capability", "low");
    }
    let r = c
        .request(Message::request("SET_PARAMETER", URI).body(m4.body()))
        .await?;
    if r.code() != Some(200) {
        return Err(format!(
            "the sink refused our choice (M4: {}): {:?}",
            video.mode, r.start
        ));
    }
    // M5: the sink is to send SETUP now.
    let r = c
        .request(Message::request("SET_PARAMETER", URI).body("wfd_trigger_method: SETUP\r\n"))
        .await?;
    if r.code() != Some(200) {
        return Err(format!(
            "the sink refused the SETUP trigger (M5): {:?}",
            r.start
        ));
    }
    Ok(Negotiated {
        video,
        audio,
        rtp: SocketAddr::new(c.peer.ip(), rtp_port),
        quirks: q,
        rules,
        agent: c.agent.clone(),
        caps,
    })
}

impl Conn {
    fn saw_options(&self) -> bool {
        self.options_seen
    }

    /// Waits for the sink's SETUP (M6); its client port, when it names one, is where RTP goes.
    pub async fn await_setup(&mut self) -> Result<Option<u16>, String> {
        let until = Instant::now() + SETUP_PLAY;
        loop {
            if let Some(Heard::Setup { client_port }) = self
                .heard
                .iter()
                .find(|h| matches!(h, Heard::Setup { .. }))
                .cloned()
            {
                self.heard.retain(|h| !matches!(h, Heard::Setup { .. }));
                return Ok(client_port);
            }
            if self.next(until).await?.is_none() && !self.setup {
                return Err("the sink sent no SETUP (M6)".into());
            }
        }
    }

    /// Waits for the sink's PLAY (M7).
    pub async fn await_play(&mut self) -> Result<(), String> {
        let until = Instant::now() + SETUP_PLAY;
        while !self.playing {
            if self.heard.contains(&Heard::Teardown) {
                return Err("the sink ended the session".into());
            }
            if self.next(until).await?.is_none() && !self.playing {
                return Err("the sink sent no PLAY (M7)".into());
            }
        }
        self.heard.retain(|h| *h != Heard::Play);
        Ok(())
    }
}
