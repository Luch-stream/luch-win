//! A Miracast sink for the tests, as strict as the TVs: an MS-MICE listener that waits for SOURCE_READY (or, over
//! Wi-Fi Direct, nothing: it connects once its group is up), the RTSP client side of M1-M16 that refuses what a real sink refuses (a request out of order, a missing header, an M4
//! that is not one of the modes it offered), and an RTP receiver whose transport stream is taken apart and checked
//! (`Ts`): PIDs, PSI version and CRC, continuity counters, PCR and PAT/PMT spacing, one PES per access unit, LPCM
//! framing.

use std::{
    collections::HashMap,
    net::{SocketAddr, UdpSocket},
    sync::{Arc, Mutex},
    time::Duration,
};

use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::mpsc,
};

use super::dtls;
use super::mice;
use super::proto::{self, Message, Params};
use super::ts;

/// What the fake sink is like.
#[derive(Clone)]
pub struct Profile {
    pub agent: &'static str,
    /// Its M3 answers, by parameter.
    pub caps: Vec<(&'static str, &'static str)>,
    /// An R1 sink that answers 451 to a GET_PARAMETER naming an R2 or Microsoft parameter it does not know.
    pub refuses_unknown: bool,
    /// Sends `wfd_sec_view_mode: multi` after PLAY, as a Samsung does.
    pub samsung: bool,
    /// Refuses our M16 keep-alive (an LG does).
    pub refuses_keepalive: bool,
    /// Set to ask for a PIN: this one is "on its screen" (MS-MICE's secure way).
    pub pin: Option<&'static str>,
    /// Its DTLS asks for our certificate too.
    pub ask_cert: bool,
    /// Its person presses Deny: STOP_PROJECTION right after SOURCE_READY, and the connection closed.
    pub denies: bool,
}

/// What the sink saw, in order, for the test to look at.
#[derive(Clone, Debug, PartialEq)]
pub enum Seen {
    /// A plain SOURCE_READY to a sink that asks for a PIN: its connection closed.
    RefusedPlain,
    SecureHandshake,
    PinChecked {
        ok: bool,
    },
    SourceReady {
        name: String,
        port: u16,
    },
    M3Asked(Vec<String>),
    M4(Params),
    Playing,
    KeepAlive {
        session: String,
    },
    Set(Params),
    TeardownTrigger,
    StopProjection,
    Closed,
}

/// What the test asks the sink to do.
pub enum Do {
    IdrRequest,
    Teardown,
    StopProjection,
    Pause,
    Play,
}

pub struct FakeSink {
    /// The MICE port, for the source to send SOURCE_READY to (port 0 over Wi-Fi Direct).
    pub mice: SocketAddr,
    /// The RTP port it gives in M3.
    pub rtp: UdpSocket,
    pub seen: mpsc::UnboundedReceiver<Seen>,
    pub todo: mpsc::UnboundedSender<Do>,
}

/// One message from the stream, or a panic naming what was wanted.
async fn read(s: &mut TcpStream, d: &mut proto::Decoder, what: &str) -> Message {
    loop {
        if let Some(m) = d.next().expect("RTSP from the source") {
            return m;
        }
        let mut b = [0u8; 4096];
        let n = tokio::time::timeout(Duration::from_secs(10), s.read(&mut b))
            .await
            .unwrap_or_else(|_| panic!("the source sent no {what}"))
            .unwrap();
        assert!(n > 0, "the source closed before {what}");
        d.feed(&b[..n]);
    }
}

async fn write(s: &mut TcpStream, m: Message) {
    s.write_all(&m.to_bytes()).await.unwrap();
}

fn ok(req: &Message) -> Message {
    Message::response(200, "OK").header("CSeq", req.get("CSeq").expect("a CSeq"))
}

impl FakeSink {
    pub async fn start(p: Profile) -> FakeSink {
        let mice_l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let rtp = UdpSocket::bind("127.0.0.1:0").unwrap();
        rtp.set_read_timeout(Some(Duration::from_millis(500)))
            .unwrap();
        let rtp_port = rtp.local_addr().unwrap().port();
        let (seen_tx, seen) = mpsc::unbounded_channel();
        let (todo, todo_rx) = mpsc::unbounded_channel();
        let mice = mice_l.local_addr().unwrap();
        tokio::spawn(run(p, mice_l, rtp_port, seen_tx, todo_rx));
        FakeSink {
            mice,
            rtp,
            seen,
            todo,
        }
    }

    /// The next thing seen, within 10 s.
    pub async fn next(&mut self) -> Seen {
        tokio::time::timeout(Duration::from_secs(10), self.seen.recv())
            .await
            .expect("the sink saw nothing more")
            .expect("the sink ended")
    }

    /// Waits for something seen that `want` takes, skipping the rest.
    pub async fn until(&mut self, want: impl Fn(&Seen) -> bool) -> Seen {
        loop {
            let s = self.next().await;
            if want(&s) {
                return s;
            }
        }
    }
}

async fn run(
    p: Profile,
    mice_l: TcpListener,
    rtp_port: u16,
    seen: mpsc::UnboundedSender<Seen>,
    todo: mpsc::UnboundedReceiver<Do>,
) {
    // MS-MICE: SOURCE_READY on the 7250 connection names our RTSP port; a sink set to ask for a PIN wants the
    // secure way first and closes a plain SOURCE_READY's connection.
    let (link, ready) = loop {
        let (mc, peer) = mice_l.accept().await.unwrap();
        let local = mc.local_addr().unwrap().ip();
        let mut link = mice::Link::new(mc);
        let first = link
            .recv()
            .await
            .expect("a MICE message")
            .expect("a first MICE message");
        match (first.command, p.pin) {
            (mice::SOURCE_READY, None) => break (link, first),
            (mice::SOURCE_READY, Some(_)) => {
                let _ = seen.send(Seen::RefusedPlain);
                link.close().await;
            }
            (mice::SESSION_REQUEST, Some(pin)) => {
                assert_eq!(
                    first.tlv(mice::TLV_SECURITY_OPTIONS),
                    Some(&[mice::OPT_DTLS | mice::OPT_PIN][..])
                );
                assert_eq!(first.tlv(mice::TLV_SOURCE_ID).map(<[u8]>::len), Some(16));
                let mut server = dtls::Server::new(p.ask_cert);
                loop {
                    let m = link.recv().await.unwrap().expect("a DTLS flight");
                    assert_eq!(m.command, mice::SECURITY_HANDSHAKE);
                    let token = m.tlv(mice::TLV_SECURITY_TOKEN).expect("a security token");
                    let (out, done) = server.handle(token).expect("a good DTLS flight");
                    for d in out {
                        link.send(&mice::security_handshake(&d, [1; 16]))
                            .await
                            .unwrap();
                    }
                    if let Some(session) = done {
                        link.dtls = Some(session);
                        break;
                    }
                }
                let _ = seen.send(Seen::SecureHandshake);
                // Sealed from here on: a plain message would not open.
                let ch = link
                    .recv()
                    .await
                    .expect("a sealed PIN_CHALLENGE")
                    .expect("a PIN_CHALLENGE");
                assert_eq!(ch.command, mice::PIN_CHALLENGE);
                let ok =
                    ch.tlv(mice::TLV_PIN_CHALLENGE) == Some(&mice::pin_hash(pin, peer.ip())[..]);
                let _ = seen.send(Seen::PinChecked { ok });
                let mut r = mice::Msg {
                    command: mice::PIN_RESPONSE,
                    tlvs: vec![(mice::TLV_SOURCE_ID, vec![1; 16])],
                };
                if ok {
                    r.tlvs
                        .push((mice::TLV_PIN_CHALLENGE, mice::pin_hash(pin, local).to_vec()));
                    r.tlvs
                        .push((mice::TLV_PIN_RESPONSE_REASON, vec![mice::PIN_ACCEPTED]));
                } else {
                    r.tlvs
                        .push((mice::TLV_PIN_RESPONSE_REASON, vec![mice::PIN_WRONG]));
                }
                link.send(&r).await.unwrap();
                if !ok {
                    continue;
                }
                let ready = link
                    .recv()
                    .await
                    .expect("a sealed SOURCE_READY")
                    .expect("SOURCE_READY");
                break (link, ready);
            }
            (c, pin) => panic!(
                "MICE {c} first, the sink asking for a PIN: {}",
                pin.is_some()
            ),
        }
    };
    assert_eq!(ready.command, mice::SOURCE_READY);
    let name = mice::from_utf16(ready.tlv(mice::TLV_FRIENDLY_NAME).expect("a friendly name"));
    let port = u16::from_be_bytes(
        ready
            .tlv(mice::TLV_RTSP_PORT)
            .expect("an RTSP port")
            .try_into()
            .unwrap(),
    );
    assert_eq!(ready.tlv(mice::TLV_SOURCE_ID).map(<[u8]>::len), Some(16));
    let _ = seen.send(Seen::SourceReady { name, port });
    if p.denies {
        let mut link = link;
        let _ = link
            .send(&mice::stop_projection("Living room TV", [1; 16]))
            .await;
        link.close().await;
        let _ = seen.send(Seen::Closed);
        return;
    }
    // The 7250 connection on its own task: what comes in is reported, what the test sends goes out.
    let (mice_out, mut mice_rx) = mpsc::unbounded_channel::<mice::Msg>();
    {
        let seen = seen.clone();
        let mut link = link;
        tokio::spawn(async move {
            // It outlives the RTSP side: the source's STOP_PROJECTION comes after its TEARDOWN.
            let mut sending = true;
            loop {
                tokio::select! {
                    m = link.recv() => match m {
                        Ok(Some(m)) if m.command == mice::STOP_PROJECTION => {
                            let _ = seen.send(Seen::StopProjection);
                        }
                        Ok(Some(_)) => {}
                        _ => break,
                    },
                    o = mice_rx.recv(), if sending => match o {
                        Some(m) => link.send(&m).await.unwrap(),
                        None => sending = false,
                    },
                }
            }
        });
    }

    let s = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    rtsp(p, s, rtp_port, seen, todo, Some(mice_out)).await
}

/// The RTSP client side, from M1 to the end; `mice_out` is the 7250 connection when there is one.
async fn rtsp(
    p: Profile,
    mut s: TcpStream,
    rtp_port: u16,
    seen: mpsc::UnboundedSender<Seen>,
    mut todo: mpsc::UnboundedReceiver<Do>,
    mice_out: Option<mpsc::UnboundedSender<mice::Msg>>,
) {
    let mut d = proto::Decoder::default();
    let mut cseq = 0u32;
    let caps: HashMap<&str, &str> = p.caps.iter().copied().collect();

    // M1: the source's OPTIONS, with the WFD Require.
    let m1 = read(&mut s, &mut d, "M1").await;
    assert_eq!(m1.method(), Some("OPTIONS"));
    assert_eq!(m1.get("Require"), Some("org.wfa.wfd1.0"));
    write(
        &mut s,
        ok(&m1).header("Public", "org.wfa.wfd1.0, GET_PARAMETER, SET_PARAMETER"),
    )
    .await;
    // M2: ours; the source must offer what a source has.
    cseq += 1;
    write(
        &mut s,
        Message::request("OPTIONS", "*")
            .header("CSeq", cseq.to_string())
            .header("User-Agent", p.agent)
            .header("Require", "org.wfa.wfd1.0"),
    )
    .await;
    let m2 = read(&mut s, &mut d, "M2's answer").await;
    assert_eq!((m2.code(), m2.cseq()), (Some(200), Some(cseq)));
    let public = m2.get("Public").expect("Public in M2");
    for m in [
        "org.wfa.wfd1.0",
        "SETUP",
        "PLAY",
        "TEARDOWN",
        "GET_PARAMETER",
        "SET_PARAMETER",
    ] {
        assert!(public.contains(m), "{m} missing from {public}");
    }
    // M3, then M4: what it asks and what it chooses.
    let m4 = loop {
        let m = read(&mut s, &mut d, "M3").await;
        if !m.body.is_empty() {
            assert_eq!(m.get("Content-Type"), Some("text/parameters"));
        }
        match m.method() {
            Some("GET_PARAMETER") => {
                let asked: Vec<String> = Params::parse(&m.body).names().map(String::from).collect();
                for must in [
                    "wfd_video_formats",
                    "wfd_audio_codecs",
                    "wfd_client_rtp_ports",
                ] {
                    assert!(asked.iter().any(|a| a == must), "M3 without {must}");
                }
                let _ = seen.send(Seen::M3Asked(asked.clone()));
                // An R1 sink knows the R1 names (it answers "none" to those it lacks) and refuses the rest.
                let unknown = |a: &String| {
                    !caps.contains_key(a.as_str())
                        && (a.starts_with("wfd2_") || a.starts_with("microsoft_"))
                };
                if p.refuses_unknown && asked.iter().any(unknown) {
                    write(
                        &mut s,
                        Message::response(451, "Parameter Not Understood")
                            .header("CSeq", m.get("CSeq").unwrap()),
                    )
                    .await;
                    continue;
                }
                let mut body = String::new();
                for a in &asked {
                    let v = match a.as_str() {
                        "wfd_client_rtp_ports" => {
                            format!("RTP/AVP/UDP;unicast {rtp_port} 0 mode=play")
                        }
                        a => caps.get(a).copied().unwrap_or("none").to_string(),
                    };
                    body += &format!("{a}: {v}\r\n");
                }
                write(&mut s, ok(&m).body(body)).await;
            }
            Some("SET_PARAMETER") => break m,
            other => panic!("{other:?} instead of M3/M4"),
        }
    };
    let chosen = Params::parse(&m4.body);
    check_m4(&chosen, &caps, rtp_port);
    let _ = seen.send(Seen::M4(chosen));
    write(&mut s, ok(&m4)).await;
    // M5: the trigger, then our SETUP and PLAY.
    let m5 = read(&mut s, &mut d, "M5").await;
    assert_eq!(
        Params::parse(&m5.body).get("wfd_trigger_method"),
        Some("SETUP")
    );
    write(&mut s, ok(&m5)).await;
    cseq += 1;
    write(
        &mut s,
        Message::request("SETUP", "rtsp://127.0.0.1/wfd1.0/streamid=0")
            .header("CSeq", cseq.to_string())
            .header(
                "Transport",
                format!("RTP/AVP/UDP;unicast;client_port={rtp_port}"),
            ),
    )
    .await;
    let m6 = read(&mut s, &mut d, "M6's answer").await;
    assert_eq!((m6.code(), m6.cseq()), (Some(200), Some(cseq)));
    let session = m6.session().expect("a Session in M6").to_string();
    assert!(
        m6.get("Session").unwrap().contains("timeout="),
        "M6's Session without timeout"
    );
    assert!(m6.get("Transport").unwrap().contains("server_port="));
    cseq += 1;
    write(
        &mut s,
        Message::request("PLAY", "rtsp://127.0.0.1/wfd1.0/streamid=0")
            .header("CSeq", cseq.to_string())
            .header("Session", session.clone()),
    )
    .await;
    let m7 = read(&mut s, &mut d, "M7's answer").await;
    assert_eq!(
        (m7.code(), m7.session()),
        (Some(200), Some(session.as_str()))
    );
    let _ = seen.send(Seen::Playing);
    if p.samsung {
        cseq += 1;
        write(
            &mut s,
            Message::request("SET_PARAMETER", "rtsp://localhost/wfd1.0")
                .header("CSeq", cseq.to_string())
                .header("Session", session.clone())
                .body("wfd_sec_view_mode: multi\r\nwfd_sec_dmr_support: disable\r\n"),
        )
        .await;
    }

    // Playing: the source's requests, ours from the test.
    loop {
        tokio::select! {
            m = read_or_closed(&mut s, &mut d) => {
                let Some(m) = m else {
                    let _ = seen.send(Seen::Closed);
                    return;
                };
                if m.code().is_some() {
                    continue; // the answers to our requests
                }
                match m.method() {
                    Some("GET_PARAMETER") if m.body.is_empty() => {
                        let sess = m.get("Session").unwrap_or("").to_string();
                        // A Samsung answers 454 to a keep-alive whose Session lacks the timeout.
                        if m.session() != Some(session.as_str()) || !sess.contains("timeout=") {
                            write(&mut s, Message::response(454, "Session Not Found").header("CSeq", m.get("CSeq").unwrap())).await;
                        } else if p.refuses_keepalive {
                            write(&mut s, Message::response(406, "Not Acceptable").header("CSeq", m.get("CSeq").unwrap())).await;
                        } else {
                            write(&mut s, ok(&m)).await;
                        }
                        let _ = seen.send(Seen::KeepAlive { session: sess });
                    }
                    Some("SET_PARAMETER") => {
                        let params = Params::parse(&m.body);
                        write(&mut s, ok(&m)).await;
                        if params.get("wfd_trigger_method") == Some("TEARDOWN") {
                            let _ = seen.send(Seen::TeardownTrigger);
                            cseq += 1;
                            write(&mut s, Message::request("TEARDOWN", "rtsp://127.0.0.1/wfd1.0/streamid=0")
                                .header("CSeq", cseq.to_string()).header("Session", session.clone())).await;
                        } else {
                            let _ = seen.send(Seen::Set(params));
                        }
                    }
                    other => panic!("the source sent {other:?} while playing"),
                }
            }
            t = todo.recv() => match t {
                Some(Do::IdrRequest) => {
                    cseq += 1;
                    write(&mut s, Message::request("SET_PARAMETER", "rtsp://localhost/wfd1.0")
                        .header("CSeq", cseq.to_string()).header("Session", session.clone())
                        .body("wfd_idr_request\r\n")).await;
                }
                Some(Do::Teardown) => {
                    cseq += 1;
                    write(&mut s, Message::request("TEARDOWN", "rtsp://127.0.0.1/wfd1.0/streamid=0")
                        .header("CSeq", cseq.to_string()).header("Session", session.clone())).await;
                }
                Some(Do::StopProjection) => {
                    let m = mice_out.as_ref().expect("STOP_PROJECTION goes over MICE");
                    let _ = m.send(mice::stop_projection("Living room TV", [1; 16]));
                }
                Some(Do::Pause) => {
                    cseq += 1;
                    write(&mut s, Message::request("PAUSE", "rtsp://127.0.0.1/wfd1.0/streamid=0")
                        .header("CSeq", cseq.to_string()).header("Session", session.clone())).await;
                }
                Some(Do::Play) => {
                    cseq += 1;
                    write(&mut s, Message::request("PLAY", "rtsp://127.0.0.1/wfd1.0/streamid=0")
                        .header("CSeq", cseq.to_string()).header("Session", session.clone())).await;
                }
                None => return,
            }
        }
    }
}

async fn read_or_closed(s: &mut TcpStream, d: &mut proto::Decoder) -> Option<Message> {
    loop {
        if let Some(m) = d.next().expect("RTSP from the source") {
            return Some(m);
        }
        let mut b = [0u8; 4096];
        match s.read(&mut b).await {
            Ok(0) | Err(_) => return None,
            Ok(n) => d.feed(&b[..n]),
        }
    }
}

/// An M4 a strict sink takes: one format it offered, one mode bit, our port back, and what Samsung needs.
fn check_m4(m4: &Params, caps: &HashMap<&str, &str>, rtp_port: u16) {
    let (r1, r2) = (m4.get("wfd_video_formats"), m4.get("wfd2_video_formats"));
    assert!(
        r1.is_some() != r2.is_some(),
        "M4 names exactly one of R1 and R2 video formats: {m4:?}"
    );
    let f = match r1 {
        Some(v) => proto::video_formats(v).expect("M4's wfd_video_formats parse"),
        None => proto::wfd2_video_formats(r2.unwrap()).expect("M4's wfd2_video_formats parse"),
    };
    assert_eq!(f.formats.len(), 1, "one tuple in M4");
    let t = &f.formats[0];
    assert_eq!(
        (t.cea | t.vesa | t.hh).count_ones(),
        1,
        "one mode bit in M4"
    );
    assert_eq!(t.profiles.count_ones(), 1, "one profile bit in M4");
    assert_eq!(t.level.count_ones(), 1, "one level bit in M4");
    let offered = match r1 {
        Some(_) => proto::video_formats(caps["wfd_video_formats"]).unwrap(),
        None => proto::wfd2_video_formats(caps["wfd2_video_formats"]).unwrap(),
    };
    assert!(
        offered.formats.iter().any(|o| o.codec == t.codec
            && o.profiles & t.profiles != 0
            && o.level >= t.level
            && o.cea & t.cea == t.cea
            && o.vesa & t.vesa == t.vesa
            && o.hh & t.hh == t.hh),
        "M4 chose what the sink did not offer: {m4:?}"
    );
    assert!(m4
        .get(if r1.is_some() {
            "wfd_audio_codecs"
        } else {
            "wfd2_audio_codecs"
        })
        .is_some());
    assert_eq!(m4.get("wfd_content_protection"), Some("none"));
    assert!(m4
        .get("wfd_presentation_URL")
        .unwrap()
        .starts_with("rtsp://"));
    assert_eq!(
        proto::rtp_port(m4.get("wfd_client_rtp_ports").unwrap()),
        Some(rtp_port)
    );
}

// ---------- the transport stream, taken apart ----------

/// One PES as the sink gets it.
#[derive(Clone, Debug, Default)]
pub struct Pes {
    pub stream_id: u8,
    pub pts: u64,
    pub declared_len: usize,
    pub payload: Vec<u8>,
    /// The PCR (27 MHz) last seen before the PES started.
    pub pcr: Option<u64>,
}

impl Pes {
    /// NAL unit types of a video PES (H.264).
    pub fn nals(&self) -> Vec<u8> {
        let p = &self.payload;
        (0..p.len().saturating_sub(3))
            .filter(|i| p[*i..*i + 3] == [0, 0, 1])
            .map(|i| p[i + 3] & 0x1f)
            .collect()
    }
}

/// Everything the checks found, and every violation.
#[derive(Default, Debug)]
pub struct Ts {
    pub errors: Vec<String>,
    pub pmt: Option<Vec<(u8, u16, Vec<u8>)>>,
    pub psi_versions: Vec<u8>,
    pub pcr_pid: Option<u16>,
    pub pcrs: Vec<u64>,
    /// The PCR when each PAT came.
    pub pats: Vec<u64>,
    pub video: Vec<Pes>,
    pub audio: Vec<Pes>,
    pub nulls: usize,
    pub rtp_seqs: Vec<u16>,
    pub ssrcs: Vec<u32>,
    /// The RTP payload taken in, in bytes (the sender's `counters.bytes` once all came).
    pub bytes: u64,
    cc: HashMap<u16, u8>,
    open: HashMap<u16, Pes>,
}

impl Ts {
    /// An RTP packet: PT 33, whole TS packets.
    pub fn rtp(&mut self, p: &[u8]) {
        if p.len() < 12 || p[0] >> 6 != 2 || p[1] & 0x7f != ts::PT_MP2T {
            self.errors
                .push(format!("not RTP/MP2T: {:02x?}", &p[..p.len().min(4)]));
            return;
        }
        self.bytes += p.len() as u64 - 12;
        self.rtp_seqs.push(u16::from_be_bytes([p[2], p[3]]));
        let ssrc = u32::from_be_bytes([p[8], p[9], p[10], p[11]]);
        if !self.ssrcs.contains(&ssrc) {
            self.ssrcs.push(ssrc);
        }
        let body = &p[12..];
        if !body.len().is_multiple_of(ts::TS) || body.len() > ts::TS * ts::TS_PER_RTP {
            self.errors
                .push(format!("RTP payload of {} bytes", body.len()));
        }
        for t in body.as_chunks::<{ ts::TS }>().0 {
            self.packet(t);
        }
    }

    fn packet(&mut self, p: &[u8]) {
        if p[0] != 0x47 {
            return self.errors.push("lost TS sync".into());
        }
        let pid = ((p[1] as u16 & 0x1f) << 8) | p[2] as u16;
        let pusi = p[1] & 0x40 != 0;
        let afc = (p[3] >> 4) & 3;
        let cc = p[3] & 0x0f;
        if pid == ts::NULL_PID {
            self.nulls += 1;
            return;
        }
        let has_payload = afc & 1 != 0;
        match self.cc.get(&pid) {
            Some(&last) if has_payload && cc != (last + 1) & 0x0f => self
                .errors
                .push(format!("PID {pid:#x}: continuity {last} -> {cc}")),
            Some(&last) if !has_payload && cc != last => self
                .errors
                .push(format!("PID {pid:#x}: CC moved without payload")),
            _ => {}
        }
        self.cc.insert(pid, cc);
        let mut at = 4;
        if afc & 2 != 0 {
            let len = p[4] as usize;
            if len > 0 && p[5] & 0x10 != 0 {
                let b = &p[6..12];
                let base = (b[0] as u64) << 25
                    | (b[1] as u64) << 17
                    | (b[2] as u64) << 9
                    | (b[3] as u64) << 1
                    | (b[4] >> 7) as u64;
                let ext = ((b[4] & 1) as u64) << 8 | b[5] as u64;
                if Some(pid) != self.pcr_pid && self.pmt.is_some() {
                    self.errors.push(format!("a PCR on PID {pid:#x}"));
                }
                self.pcrs.push(base * 300 + ext);
            }
            at = 5 + len;
        }
        if !has_payload || at >= ts::TS {
            return;
        }
        let payload = &p[at..];
        match pid {
            ts::PAT_PID | ts::PMT_PID => self.psi(pid, payload),
            _ => {
                if pusi {
                    if let Some(done) = self.open.remove(&pid) {
                        self.pes_done(pid, done);
                    }
                    let pcr = self.pcrs.last().copied();
                    self.open.insert(
                        pid,
                        Pes {
                            pcr,
                            ..Default::default()
                        },
                    );
                }
                match self.open.get_mut(&pid) {
                    Some(pes) => pes.payload.extend_from_slice(payload),
                    None => self
                        .errors
                        .push(format!("PID {pid:#x}: payload before a PES start")),
                }
            }
        }
    }

    fn psi(&mut self, pid: u16, payload: &[u8]) {
        let s = &payload[1 + payload[0] as usize..];
        let len = (((s[1] & 0x0f) as usize) << 8 | s[2] as usize) + 3;
        let sec = &s[..len];
        if ts::crc32(sec) != 0 {
            self.errors.push(format!("PSI on {pid:#x}: bad CRC"));
        }
        self.psi_versions.push((sec[5] >> 1) & 0x1f);
        if pid == ts::PAT_PID {
            self.pats.push(self.pcrs.last().copied().unwrap_or(0));
            let pmt = ((sec[10] as u16 & 0x1f) << 8) | sec[11] as u16;
            if pmt != ts::PMT_PID {
                self.errors.push(format!("PMT on {pmt:#x}"));
            }
            return;
        }
        self.pcr_pid = Some(((sec[8] as u16 & 0x1f) << 8) | sec[9] as u16);
        let info = ((sec[10] as usize & 0x0f) << 8) | sec[11] as usize;
        let mut at = 12 + info;
        let mut streams = Vec::new();
        while at + 5 <= len - 4 {
            let st = sec[at];
            let epid = ((sec[at + 1] as u16 & 0x1f) << 8) | sec[at + 2] as u16;
            let es = ((sec[at + 3] as usize & 0x0f) << 8) | sec[at + 4] as usize;
            streams.push((st, epid, sec[at + 5..at + 5 + es].to_vec()));
            at += 5 + es;
        }
        self.pmt = Some(streams);
    }

    fn pes_done(&mut self, pid: u16, mut pes: Pes) {
        let p = &pes.payload;
        if p.len() < 9 || p[..3] != [0, 0, 1] {
            return self.errors.push(format!("PID {pid:#x}: no PES start code"));
        }
        pes.stream_id = p[3];
        pes.declared_len = u16::from_be_bytes([p[4], p[5]]) as usize;
        if p[7] & 0x80 == 0 {
            return self.errors.push(format!("PID {pid:#x}: a PES without PTS"));
        }
        let t = &p[9..14];
        pes.pts = ((t[0] as u64 >> 1) & 7) << 30
            | (t[1] as u64) << 22
            | (t[2] as u64 >> 1) << 15
            | (t[3] as u64) << 7
            | t[4] as u64 >> 1;
        let head = 9 + p[8] as usize;
        if pes.declared_len != 0 && pes.declared_len + 6 != p.len() {
            self.errors.push(format!(
                "PID {pid:#x}: PES length {} for {} bytes",
                pes.declared_len,
                p.len() - 6
            ));
        }
        pes.payload = p[head..].to_vec();
        match pid {
            ts::VIDEO_PID => self.video.push(pes),
            ts::AUDIO_PID => self.audio.push(pes),
            other => self.errors.push(format!("a PES on PID {other:#x}")),
        }
    }

    /// The PES still open at the end of a capture, closed.
    pub fn finish(&mut self) {
        for (pid, pes) in std::mem::take(&mut self.open) {
            self.pes_done(pid, pes);
        }
    }

    /// The largest gap between two PCRs, in ms.
    pub fn max_pcr_gap_ms(&self) -> f64 {
        self.pcrs
            .windows(2)
            .map(|w| w[1].saturating_sub(w[0]) as f64 / 27_000.0)
            .fold(0.0, f64::max)
    }

    pub fn max_pat_gap_ms(&self) -> f64 {
        self.pats
            .windows(2)
            .map(|w| w[1].saturating_sub(w[0]) as f64 / 27_000.0)
            .fold(0.0, f64::max)
    }
}

/// Reads RTP from `sock` until `stop` says so or nothing came for half a second; the stream taken apart.
pub fn capture(sock: &UdpSocket, until: impl Fn(&Ts) -> bool) -> Ts {
    let mut t = Ts::default();
    let mut b = [0u8; 2048];
    while let Ok(n) = sock.recv(&mut b) {
        t.rtp(&b[..n]);
        if until(&t) {
            break;
        }
    }
    t.finish();
    t
}

/// A shared capture running on a thread, for tests that drive the source meanwhile.
pub fn capture_in_background(sock: UdpSocket) -> Arc<Mutex<Ts>> {
    let ts = Arc::new(Mutex::new(Ts::default()));
    let t = ts.clone();
    sock.set_read_timeout(Some(Duration::from_millis(100)))
        .unwrap();
    std::thread::spawn(move || {
        let mut b = [0u8; 2048];
        loop {
            match sock.recv(&mut b) {
                Ok(n) => t.lock().unwrap().rtp(&b[..n]),
                Err(_) if Arc::strong_count(&t) == 1 => return,
                Err(_) => {}
            }
        }
    });
    ts
}
