//! Google Cast (CASTV2) to a Chromecast or a Google TV: TLS on port 8009, each message a 4-byte big-endian length
//! and a protobuf `CastMessage` (cast_channel.proto) carrying JSON in a namespace. A sender opens a virtual
//! connection (`connection` CONNECT) to the platform (`receiver-0`), keeps it alive (`heartbeat` PING/PONG),
//! launches the Default Media Receiver (`receiver` LAUNCH CC1AD845), connects to the app's `transportId` and drives
//! it over `media` (LOAD, PLAY, PAUSE, SEEK, MEDIA_STATUS).
//!
//! The TV's certificate is not checked against Google's device CA: that needs the `deviceauth` challenge, which only
//! matters against a fake Chromecast on one's own network, and the TV fetches only links made for it anyway.

use std::{collections::HashMap, io, sync::Arc, time::Duration};

use serde_json::{json, Value};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, WriteHalf},
    net::TcpStream,
    sync::mpsc,
    time::{timeout, Instant},
};
use tokio_rustls::{
    client::TlsStream,
    rustls::{
        self,
        client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
        pki_types::{CertificateDer, ServerName, SubjectPublicKeyInfoDer, UnixTime},
        CertificateError, DigitallySignedStruct, OtherError, SignatureScheme,
    },
};

use super::{
    album::{Album, Turn},
    session, Ask, Device, Ends, Media, Reply, Session,
};
use crate::cast;

pub const NS_CONNECTION: &str = "urn:x-cast:com.google.cast.tp.connection";
pub const NS_HEARTBEAT: &str = "urn:x-cast:com.google.cast.tp.heartbeat";
pub const NS_RECEIVER: &str = "urn:x-cast:com.google.cast.receiver";
pub const NS_MEDIA: &str = "urn:x-cast:com.google.cast.media";
pub const PLATFORM: &str = "receiver-0";
pub const DEFAULT_MEDIA_RECEIVER: &str = "CC1AD845";
const SENDER: &str = "sender-luch";
/// The most a message may be (the receiver's own limit).
pub const MAX_MESSAGE: usize = 64 * 1024;
const PING_EVERY: Duration = Duration::from_secs(5);
/// Silence for this long means the TV is gone (a receiver closes after about the same).
const DEAD_AFTER: Duration = Duration::from_secs(15);

// ---------- the wire ----------

#[derive(Clone, Debug, PartialEq)]
pub enum Payload {
    Text(String),
    Binary(Vec<u8>),
}

/// `CastMessage`: protocol_version = 1 (CASTV2_1_0 = 0), source_id = 2, destination_id = 3, namespace = 4,
/// payload_type = 5 (STRING = 0, BINARY = 1), payload_utf8 = 6, payload_binary = 7.
#[derive(Clone, Debug, PartialEq)]
pub struct Message {
    pub source: String,
    pub destination: String,
    pub namespace: String,
    pub payload: Payload,
}

fn varint(out: &mut Vec<u8>, mut v: u64) {
    loop {
        let b = (v & 0x7f) as u8;
        v >>= 7;
        if v == 0 {
            out.push(b);
            return;
        }
        out.push(b | 0x80);
    }
}

fn bytes_field(out: &mut Vec<u8>, field: u64, b: &[u8]) {
    varint(out, field << 3 | 2);
    varint(out, b.len() as u64);
    out.extend_from_slice(b);
}

impl Message {
    pub fn json(source: &str, destination: &str, namespace: &str, v: &Value) -> Message {
        Message {
            source: source.into(),
            destination: destination.into(),
            namespace: namespace.into(),
            payload: Payload::Text(v.to_string()),
        }
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(64);
        // proto2 `required` fields are always written, even when 0.
        varint(&mut out, 1 << 3);
        varint(&mut out, 0);
        bytes_field(&mut out, 2, self.source.as_bytes());
        bytes_field(&mut out, 3, self.destination.as_bytes());
        bytes_field(&mut out, 4, self.namespace.as_bytes());
        match &self.payload {
            Payload::Text(t) => {
                varint(&mut out, 5 << 3);
                varint(&mut out, 0);
                bytes_field(&mut out, 6, t.as_bytes());
            }
            Payload::Binary(b) => {
                varint(&mut out, 5 << 3);
                varint(&mut out, 1);
                bytes_field(&mut out, 7, b);
            }
        }
        out
    }

    pub fn decode(mut b: &[u8]) -> io::Result<Message> {
        let bad = |w: &str| io::Error::new(io::ErrorKind::InvalidData, format!("CastMessage: {w}"));
        fn read_varint(b: &mut &[u8]) -> Option<u64> {
            let mut v = 0u64;
            for shift in (0..64).step_by(7) {
                let (&x, rest) = b.split_first()?;
                *b = rest;
                v |= u64::from(x & 0x7f) << shift;
                if x & 0x80 == 0 {
                    return Some(v);
                }
            }
            None
        }
        let mut m = Message {
            source: String::new(),
            destination: String::new(),
            namespace: String::new(),
            payload: Payload::Text(String::new()),
        };
        let mut binary = false;
        let (mut text, mut bin) = (None, None);
        while !b.is_empty() {
            let key = read_varint(&mut b).ok_or_else(|| bad("truncated key"))?;
            let (field, wire) = (key >> 3, key & 7);
            match wire {
                0 => {
                    let v = read_varint(&mut b).ok_or_else(|| bad("truncated varint"))?;
                    if field == 5 {
                        binary = v == 1;
                    }
                }
                2 => {
                    let n = read_varint(&mut b).ok_or_else(|| bad("truncated length"))? as usize;
                    if n > b.len() {
                        return Err(bad("field past the end"));
                    }
                    let (v, rest) = b.split_at(n);
                    b = rest;
                    let s = || String::from_utf8(v.to_vec()).map_err(|_| bad("not UTF-8"));
                    match field {
                        2 => m.source = s()?,
                        3 => m.destination = s()?,
                        4 => m.namespace = s()?,
                        6 => text = Some(s()?),
                        7 => bin = Some(v.to_vec()),
                        _ => {}
                    }
                }
                1 => b = b.get(8..).ok_or_else(|| bad("truncated fixed64"))?,
                5 => b = b.get(4..).ok_or_else(|| bad("truncated fixed32"))?,
                _ => return Err(bad("unknown wire type")),
            }
        }
        m.payload = if binary {
            Payload::Binary(bin.unwrap_or_default())
        } else {
            Payload::Text(text.unwrap_or_default())
        };
        Ok(m)
    }

    /// The JSON in a text payload (Null when there is none or it is not JSON).
    pub fn body(&self) -> Value {
        match &self.payload {
            Payload::Text(t) => serde_json::from_str(t).unwrap_or(Value::Null),
            Payload::Binary(_) => Value::Null,
        }
    }
}

pub async fn write_frame<W: AsyncWrite + Unpin>(w: &mut W, m: &Message) -> io::Result<()> {
    let b = m.encode();
    if b.len() > MAX_MESSAGE {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "message too long",
        ));
    }
    let mut frame = (b.len() as u32).to_be_bytes().to_vec();
    frame.extend_from_slice(&b);
    w.write_all(&frame).await?;
    w.flush().await
}

/// The next message; Ok(None) at the end of the stream.
pub async fn read_frame<R: AsyncRead + Unpin>(r: &mut R) -> io::Result<Option<Message>> {
    let mut len = [0u8; 4];
    match r.read_exact(&mut len).await {
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let n = u32::from_be_bytes(len) as usize;
    if n > MAX_MESSAGE {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "message too long",
        ));
    }
    let mut b = vec![0u8; n];
    r.read_exact(&mut b).await?;
    Message::decode(&b).map(Some)
}

// ---------- TLS ----------

/// Accepts the TV's self-signed certificate, but still checks that the handshake is signed with its key. An X.509
/// v1 certificate (an LG TV's Cast receiver) is one webpki does not read: its key is taken out by hand.
#[derive(Debug)]
struct AnyCertificate(Arc<rustls::crypto::CryptoProvider>);

impl ServerCertVerifier for AnyCertificate {
    fn verify_server_cert(
        &self,
        _: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        let algs = &self.0.signature_verification_algorithms;
        match rustls::crypto::verify_tls12_signature(message, cert, dss, algs) {
            Err(e) if old_certificate(&e) => {
                let spki = public_key_info(cert).ok_or(e)?;
                let key = webpki::RawPublicKeyEntity::try_from(&spki).map_err(bad_key)?;
                let mut last = None;
                let candidates = algs.mapping.iter().filter(|m| m.0 == dss.scheme);
                for alg in candidates.flat_map(|m| m.1) {
                    match key.verify_signature(*alg, message, dss.signature()) {
                        Ok(()) => return Ok(HandshakeSignatureValid::assertion()),
                        Err(e) => last = Some(e),
                    }
                }
                Err(bad_key(last.unwrap_or(webpki::Error::BadDer)))
            }
            r => r,
        }
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        let algs = &self.0.signature_verification_algorithms;
        match rustls::crypto::verify_tls13_signature(message, cert, dss, algs) {
            Err(e) if old_certificate(&e) => {
                let spki = public_key_info(cert).ok_or(e)?;
                rustls::crypto::verify_tls13_signature_with_raw_key(message, &spki, dss, algs)
            }
            r => r,
        }
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

/// webpki's refusal of a certificate that is not X.509 v3.
fn old_certificate(e: &rustls::Error) -> bool {
    matches!(e, rustls::Error::InvalidCertificate(CertificateError::Other(o))
        if matches!(o.0.downcast_ref(), Some(webpki::Error::UnsupportedCertVersion)))
}

fn bad_key(e: webpki::Error) -> rustls::Error {
    rustls::Error::InvalidCertificate(CertificateError::Other(OtherError(Arc::new(e))))
}

/// The SubjectPublicKeyInfo of a DER certificate, any version: `Certificate` is a SEQUENCE whose first element, the
/// `TBSCertificate`, holds an optional `[0]` version, then the serial, signature algorithm, issuer, validity and
/// subject, then the key.
fn public_key_info<'a>(cert: &'a CertificateDer<'_>) -> Option<SubjectPublicKeyInfoDer<'a>> {
    let (tag, outer, _) = der(cert.as_ref())?;
    let (tbs_tag, mut tbs, _) = der(outer).filter(|_| tag == 0x30)?;
    if tbs_tag != 0x30 {
        return None;
    }
    if tbs.first() == Some(&0xa0) {
        tbs = der(tbs)?.2;
    }
    for _ in 0..5 {
        tbs = der(tbs)?.2;
    }
    let (tag, body, rest) = der(tbs)?;
    let whole = &tbs[..tbs.len() - rest.len()];
    (tag == 0x30 && !body.is_empty()).then(|| SubjectPublicKeyInfoDer::from(whole))
}

/// One DER element: its tag, its contents and what follows it.
fn der(b: &[u8]) -> Option<(u8, &[u8], &[u8])> {
    let (&tag, b) = b.split_first()?;
    let (&first, b) = b.split_first()?;
    let (len, b) = match first {
        0..=0x7f => (first as usize, b),
        0x81..=0x84 => {
            let n = (first & 0x7f) as usize;
            let len = b.get(..n)?.iter().fold(0usize, |a, &x| a << 8 | x as usize);
            (len, &b[n..])
        }
        _ => return None,
    };
    (len <= b.len()).then(|| (tag, &b[..len], &b[len..]))
}

type Tls = TlsStream<TcpStream>;

/// TLS 1.2 or 1.3, any certificate the TV has.
fn tls_config() -> io::Result<rustls::ClientConfig> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    Ok(
        rustls::ClientConfig::builder_with_provider(provider.clone())
            .with_safe_default_protocol_versions()
            .map_err(io::Error::other)?
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(AnyCertificate(provider)))
            .with_no_client_auth(),
    )
}

/// TLS to a Cast device from the LAN address it is reached from (`super::local_of`), in its address's family.
pub(super) async fn connect_tls(d: &Device) -> io::Result<Tls> {
    let (address, port) = (d.address, d.port);
    let config = tls_config()?;
    let sock = if address.is_ipv4() {
        tokio::net::TcpSocket::new_v4()?
    } else {
        tokio::net::TcpSocket::new_v6()?
    };
    if let Some(l) = super::local_of(d).filter(|l| l.is_ipv4() == address.is_ipv4()) {
        sock.bind((l, 0).into())?;
    }
    let tcp = timeout(Duration::from_secs(5), sock.connect((address, port).into()))
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "no answer on the Cast port"))??;
    tcp.set_nodelay(true)?;
    tokio_rustls::TlsConnector::from(Arc::new(config))
        .connect(ServerName::IpAddress(address.into()), tcp)
        .await
}

// ---------- the channel ----------

/// One TLS connection to a Cast device: messages out, messages in (a reader task, as reads are not cancel-safe).
pub(super) struct Channel {
    wr: WriteHalf<Tls>,
    inbox: mpsc::Receiver<io::Result<Message>>,
    next_id: u64,
    pub(super) last_in: Instant,
}

impl Channel {
    async fn open(d: &Device) -> io::Result<Channel> {
        let tls = connect_tls(d).await?;
        let (mut rd, wr) = tokio::io::split(tls);
        let (tx, inbox) = mpsc::channel(32);
        tokio::spawn(async move {
            loop {
                let m = read_frame(&mut rd).await;
                let end = !matches!(m, Ok(Some(_)));
                let item = match m {
                    Ok(Some(m)) => Ok(m),
                    Ok(None) => Err(io::Error::new(io::ErrorKind::UnexpectedEof, "closed")),
                    Err(e) => Err(e),
                };
                if tx.send(item).await.is_err() || end {
                    return;
                }
            }
        });
        Ok(Channel {
            wr,
            inbox,
            next_id: 0,
            last_in: Instant::now(),
        })
    }

    pub(super) async fn send(&mut self, to: &str, ns: &str, v: &Value) -> io::Result<()> {
        write_frame(&mut self.wr, &Message::json(SENDER, to, ns, v)).await
    }

    /// Sends `v` with a new requestId; returns that id.
    pub(super) async fn request(&mut self, to: &str, ns: &str, mut v: Value) -> io::Result<u64> {
        self.next_id += 1;
        v["requestId"] = json!(self.next_id);
        self.send(to, ns, &v).await?;
        Ok(self.next_id)
    }

    /// The next message that is not a heartbeat (PINGs are answered here).
    pub(super) async fn next(&mut self) -> io::Result<Message> {
        loop {
            let m =
                self.inbox.recv().await.unwrap_or_else(|| {
                    Err(io::Error::new(io::ErrorKind::UnexpectedEof, "closed"))
                })?;
            self.last_in = Instant::now();
            if m.namespace == NS_HEARTBEAT {
                if m.body()["type"] == "PING" {
                    let to = m.source.clone();
                    self.send(&to, NS_HEARTBEAT, &json!({"type": "PONG"}))
                        .await?;
                }
                continue;
            }
            return Ok(m);
        }
    }

    /// Waits up to `t` for the answer to request `id`.
    pub(super) async fn answer(&mut self, id: u64, t: Duration) -> Result<Value, String> {
        timeout(t, async {
            loop {
                let v = self.next().await.map_err(|e| e.to_string())?.body();
                if v["requestId"].as_u64() == Some(id) {
                    return Ok(v);
                }
            }
        })
        .await
        .map_err(|_| "the Chromecast did not answer".to_string())?
    }

    /// Closes app session `app` on the TV (it goes back to its home screen) and our connections.
    pub(super) async fn close_app(&mut self, app: &str, transport: &str) {
        let stop = json!({"type": "STOP", "sessionId": app});
        if let Ok(id) = self.request(PLATFORM, NS_RECEIVER, stop).await {
            let _ = self.answer(id, Duration::from_secs(3)).await;
        }
        let _ = self
            .send(transport, NS_CONNECTION, &json!({"type": "CLOSE"}))
            .await;
        let _ = self
            .send(PLATFORM, NS_CONNECTION, &json!({"type": "CLOSE"}))
            .await;
        let _ = self.wr.shutdown().await;
    }
}

// ---------- playing ----------

/// What `prepare` must do first for a Chromecast: its page reads only WebVTT, so SubRip files are served as such,
/// and subtitles it cannot read are left out.
pub fn prepare(srv: &cast::FileServer, m: &mut Media) {
    m.subs.retain_mut(|s| {
        if s.mime.contains("vtt") {
            return true;
        }
        if srv.as_vtt(&s.url) {
            s.mime = "text/vtt".into();
            return true;
        }
        false
    });
}

/// The LOAD for `m` in app session `session`.
pub fn load(m: &Media, session: &str) -> Value {
    let mime = if m.mime.is_empty() {
        if m.photo {
            "image/jpeg"
        } else {
            "video/mp4"
        }
    } else {
        &m.mime
    };
    let mut metadata = json!({"metadataType": if m.photo { 4 } else { 0 }, "title": m.title});
    if let Some(p) = &m.poster {
        metadata["images"] = json!([{"url": p}]);
    }
    let tracks: Vec<Value> = m
        .subs
        .iter()
        .enumerate()
        .map(|(n, s)| {
            json!({"trackId": n + 1, "type": "TEXT", "subtype": "SUBTITLES", "trackContentId": s.url,
                   "trackContentType": "text/vtt", "language": s.lang,
                   "name": if s.lang.is_empty() { format!("Subtitles {}", n + 1) } else { s.lang.clone() }})
        })
        .collect();
    // A playlist of ours converted (PROTOCOL.md 4b) goes by its master playlist, whose CODECS the receiver picks its
    // decoder by.
    let url = match m.url.strip_suffix("/index.m3u8") {
        Some(base) if m.fmp4 => format!("{base}/master.m3u8"),
        _ => m.url.clone(),
    };
    let mut media = json!({"contentId": url, "contentUrl": url, "contentType": mime,
                           "streamType": if m.photo { "NONE" } else { "BUFFERED" }, "metadata": metadata});
    if !tracks.is_empty() {
        media["tracks"] = json!(tracks);
    }
    // A playlist of ours converted (PROTOCOL.md 4b) is in fMP4 pieces: the default receiver takes TS unless told.
    if m.fmp4 {
        media["hlsSegmentFormat"] = json!("fmp4");
        media["hlsVideoSegmentFormat"] = json!("fmp4");
    }
    let mut v = json!({"type": "LOAD", "sessionId": session, "media": media, "autoplay": !m.paused,
                       "currentTime": m.start});
    if !m.subs.is_empty() {
        v["activeTrackIds"] = json!([1]);
    }
    v
}

/// App `app` in a RECEIVER_STATUS: its (sessionId, transportId).
pub(super) fn app_in(status: &Value, app: &str) -> Option<(String, String)> {
    status["status"]["applications"]
        .as_array()?
        .iter()
        .find(|a| a["appId"] == app)
        .and_then(|a| {
            Some((
                a["sessionId"].as_str()?.to_string(),
                a["transportId"].as_str()?.to_string(),
            ))
        })
}

/// An app running on the TV for us, its virtual connection open.
pub(super) struct Launched {
    pub ch: Channel,
    pub app_session: String,
    pub transport: String,
    /// The TV's volume as its status said.
    pub volume: Value,
}

/// Opens a channel to `d`, launches app `app` (`launch` is the rest of the LAUNCH request) and connects to it.
pub(super) async fn launch(d: &Device, app: &str, launch: Value) -> Result<Launched, String> {
    let mut ch = Channel::open(d)
        .await
        .map_err(|e| format!("{} ({}:{}): {e}", d.name, d.address, d.port))?;
    let io = |e: io::Error| e.to_string();
    ch.send(PLATFORM, NS_CONNECTION, &json!({"type": "CONNECT"}))
        .await
        .map_err(io)?;
    let mut ask = json!({"type": "LAUNCH", "appId": app});
    if let (Some(a), Value::Object(more)) = (ask.as_object_mut(), launch) {
        a.extend(more);
    }
    let id = ch.request(PLATFORM, NS_RECEIVER, ask).await.map_err(io)?;
    // The app may take a few seconds to come up; a status without it is not yet the answer.
    let (app_session, transport, volume) = timeout(Duration::from_secs(20), async {
        loop {
            let v = ch.next().await.map_err(io)?.body();
            match v["type"].as_str() {
                Some("LAUNCH_ERROR") if v["requestId"].as_u64() == Some(id) => {
                    return Err(format!(
                        "the Chromecast could not start its player: {}",
                        v["reason"].as_str().unwrap_or("?")
                    ))
                }
                Some("RECEIVER_STATUS") => {
                    if let Some((s, t)) = app_in(&v, app) {
                        return Ok((s, t, v["status"]["volume"].clone()));
                    }
                }
                _ => {}
            }
        }
    })
    .await
    .map_err(|_| "the Chromecast did not start its player".to_string())??;
    ch.send(&transport, NS_CONNECTION, &json!({"type": "CONNECT"}))
        .await
        .map_err(io)?;
    Ok(Launched {
        ch,
        app_session,
        transport,
        volume,
    })
}

/// The TV's volume from a `GET_STATUS` on a short connection of its own (PROTOCOL.md 4e, the levels next to its
/// name): nothing is launched, nothing shows on the TV.
pub async fn levels(d: &Device, within: Duration) -> Result<crate::levels::Levels, String> {
    timeout(within, async {
        let mut ch = Channel::open(d).await.map_err(|e| e.to_string())?;
        ch.send(PLATFORM, NS_CONNECTION, &json!({"type": "CONNECT"}))
            .await
            .map_err(|e| e.to_string())?;
        let id = ch
            .request(PLATFORM, NS_RECEIVER, json!({"type": "GET_STATUS"}))
            .await
            .map_err(|e| e.to_string())?;
        let v = ch.answer(id, within).await?;
        let _ = ch
            .send(PLATFORM, NS_CONNECTION, &json!({"type": "CLOSE"}))
            .await;
        let mut l = crate::levels::Levels::default();
        l.apply_cast(&v["status"]);
        Ok(l)
    })
    .await
    .map_err(|_| "the Chromecast did not answer".to_string())?
}

/// Wakes the TV: the Default Media Receiver launched and stopped again, so nothing of it stays on the screen. An
/// Android TV's screensaver goes with the launch (and ends AirPlay pictures at once while it shows: screen.rs
/// `run_waking`).
pub async fn wake(d: &Device) -> Result<(), String> {
    let mut l = launch(d, DEFAULT_MEDIA_RECEIVER, json!({})).await?;
    l.ch.close_app(&l.app_session, &l.transport).await;
    // An XGIMI takes the next AirPlay picture into no window while the Cast app is still closing.
    tokio::time::sleep(Duration::from_secs(2)).await;
    Ok(())
}

/// Closes the Default Media Receiver on `d` if it runs there, on a connection of its own: what a session that was
/// let go of, or that failed, left launched.
pub async fn close_receiver(d: &Device) -> Result<(), String> {
    timeout(Duration::from_secs(5), async {
        let mut ch = Channel::open(d).await.map_err(|e| e.to_string())?;
        ch.send(PLATFORM, NS_CONNECTION, &json!({"type": "CONNECT"}))
            .await
            .map_err(|e| e.to_string())?;
        let id = ch
            .request(PLATFORM, NS_RECEIVER, json!({"type": "GET_STATUS"}))
            .await
            .map_err(|e| e.to_string())?;
        let v = ch.answer(id, Duration::from_secs(3)).await?;
        match app_in(&v, DEFAULT_MEDIA_RECEIVER) {
            Some((app, transport)) => ch.close_app(&app, &transport).await,
            None => {
                let _ = ch
                    .send(PLATFORM, NS_CONNECTION, &json!({"type": "CLOSE"}))
                    .await;
            }
        }
        Ok(())
    })
    .await
    .map_err(|_| "the Chromecast did not answer".to_string())?
}

/// Launches the Default Media Receiver on `d` and loads `m`; returns once it plays or buffers.
pub async fn play(
    d: &Device,
    m: Media,
) -> Result<(Session, mpsc::UnboundedReceiver<Value>), String> {
    play_with(d, m, false).await
}

/// The LOAD of this PC's sound as a live stream (live_sound.rs): a LIVE stream of music, with no duration.
pub fn load_live(m: &Media, session: &str) -> Value {
    let mut v = load(m, session);
    v["media"]["streamType"] = json!("LIVE");
    v["media"]["metadata"]["metadataType"] = json!(3);
    v
}

/// Launches the Default Media Receiver on `d` (a speaker group, a speaker) and plays this PC's sound from the live
/// stream `m` links to; returns once it plays or buffers.
pub async fn play_live(
    d: &Device,
    m: Media,
) -> Result<(Session, mpsc::UnboundedReceiver<Value>), String> {
    play_with(d, m, true).await
}

async fn play_with(
    d: &Device,
    m: Media,
    live: bool,
) -> Result<(Session, mpsc::UnboundedReceiver<Value>), String> {
    let Launched {
        mut ch,
        app_session,
        transport,
        volume,
    } = launch(d, DEFAULT_MEDIA_RECEIVER, json!({})).await?;
    let io = |e: io::Error| e.to_string();
    let id = ch
        .request(
            &transport,
            NS_MEDIA,
            if live {
                load_live(&m, &app_session)
            } else {
                load(&m, &app_session)
            },
        )
        .await
        .map_err(io);
    let first = match id {
        Ok(id) => ch.answer(id, Duration::from_secs(30)).await,
        Err(e) => Err(e),
    };
    let why = match &first {
        Ok(v) if v["type"] == "MEDIA_STATUS" => None,
        Ok(v) => Some(format!(
            "the Chromecast could not play it: {}",
            v["reason"].as_str().or(v["type"].as_str()).unwrap_or("?")
        )),
        Err(e) => Some(e.clone()),
    };
    // A load that failed leaves nothing launched behind it; not one another sender's LOAD cancelled (the app plays
    // theirs now).
    if let Some(why) = why {
        let taken = first.as_ref().is_ok_and(|v| v["type"] == "LOAD_CANCELLED");
        if !taken {
            ch.close_app(&app_session, &transport).await;
        }
        return Err(why);
    }
    let first = first.unwrap_or_default();
    let (s, mut ends, states) = session();
    let mut p = Player {
        ch,
        transport,
        app_session,
        media_session: None,
        dur: None,
        rate: 1.0,
        last: (String::new(), 0.0, Instant::now()),
        volume,
        pending: HashMap::new(),
        album: None,
        turning: HashMap::new(),
    };
    match p.status(&first, &mut ends.tell) {
        // Over before it began (a picture shown and done, an error): the session ends with this.
        Ending::Yes(why) => {
            // A live stream the receiver could not play: its app is closed, as for a refused LOAD; not when another
            // sender's LOAD took it ("replaced"), whose media the app now plays.
            if live && why != "replaced" {
                p.ch.close_app(&p.app_session, &p.transport).await;
            }
            ends.tell.stopped(why)
        }
        Ending::No => {
            tokio::spawn(p.run(ends));
        }
    }
    Ok((s, states))
}

/// Launches the Default Media Receiver on `d` and shows the album's pictures there, one LOAD each (album.rs); returns
/// once the first is shown. The receiver fetches each picture as it comes: a turn takes a LOAD and a fetch.
pub async fn show_photos(
    d: &Device,
    a: Album,
) -> Result<(Session, mpsc::UnboundedReceiver<Value>), String> {
    let first = Turn::To(a.index);
    a.ready(first).await?;
    let Launched {
        mut ch,
        app_session,
        transport,
        volume,
    } = launch(d, DEFAULT_MEDIA_RECEIVER, json!({})).await?;
    let id = ch
        .request(&transport, NS_MEDIA, load(a.shows(first), &app_session))
        .await
        .map_err(|e| e.to_string())?;
    let answer = ch.answer(id, Duration::from_secs(30)).await?;
    if answer["type"] != "MEDIA_STATUS" {
        ch.close_app(&app_session, &transport).await;
        return Err(format!(
            "the Chromecast could not show it: {}",
            answer["reason"]
                .as_str()
                .or(answer["type"].as_str())
                .unwrap_or("?")
        ));
    }
    let (s, mut ends, states) = session();
    a.tell(&mut ends.tell);
    ends.tell.asked();
    let mut p = Player {
        ch,
        transport,
        app_session,
        media_session: None,
        dur: None,
        rate: 0.0,
        last: (String::new(), 0.0, Instant::now()),
        volume,
        pending: HashMap::new(),
        album: Some(a),
        turning: HashMap::new(),
    };
    match p.status(&answer, &mut ends.tell) {
        Ending::Yes(why) => ends.tell.stopped(why),
        Ending::No => {
            tokio::spawn(p.run(ends));
        }
    }
    Ok((s, states))
}

struct Player {
    ch: Channel,
    transport: String,
    app_session: String,
    media_session: Option<u64>,
    dur: Option<f64>,
    rate: f64,
    /// The last state, position and when.
    last: (String, f64, Instant),
    volume: Value,
    pending: HashMap<u64, Reply>,
    /// Pictures shown one at a time (album.rs): each turn is a LOAD of its own.
    album: Option<Album>,
    /// The turn each LOAD in flight makes, by its request id.
    turning: HashMap<u64, Turn>,
}

/// How a MEDIA_STATUS ends a session, if it does.
enum Ending {
    No,
    Yes(&'static str),
}

impl Player {
    /// Tells a MEDIA_STATUS as a media_state.
    fn status(&mut self, v: &Value, tell: &mut super::Teller) -> Ending {
        if self.album.is_some() {
            return self.picture_status(v, tell);
        }
        let Some(s) = v["status"].as_array().and_then(|a| a.first()) else {
            // Nothing loaded any more: stopped on the TV (or by another phone).
            return if self.media_session.is_some() {
                Ending::Yes("receiver")
            } else {
                Ending::No
            };
        };
        if let Some(id) = s["mediaSessionId"].as_u64() {
            self.media_session = Some(id);
        }
        if let Some(d) = s["media"]["duration"].as_f64() {
            self.dur = Some(d).filter(|d| d.is_finite() && *d > 0.0);
        }
        if s["media"]["streamType"] == "LIVE" {
            self.dur = None;
        }
        if let Some(r) = s["playbackRate"].as_f64() {
            self.rate = r;
        }
        let pos = s["currentTime"].as_f64().unwrap_or(self.last.1);
        let state = match s["playerState"].as_str().unwrap_or("") {
            "PLAYING" => "playing",
            "PAUSED" => "paused",
            "BUFFERING" | "LOADING" => "loading",
            "IDLE" => match s["idleReason"].as_str() {
                Some("FINISHED") => {
                    tell.tell("ended", self.dur.unwrap_or(pos), self.dur, self.rate);
                    return Ending::Yes("ended");
                }
                Some("ERROR") => {
                    tell.error("the Chromecast could not play it");
                    return Ending::Yes("receiver");
                }
                Some("INTERRUPTED") => return Ending::Yes("replaced"),
                Some(_) => return Ending::Yes("receiver"),
                None => "loading",
            },
            _ => return Ending::No,
        };
        self.last = (state.to_string(), pos, Instant::now());
        tell.tell(state, pos, self.dur, self.rate);
        Ending::No
    }

    /// A MEDIA_STATUS while pictures are shown: the receiver goes IDLE between them (INTERRUPTED by the next LOAD,
    /// FINISHED or nothing loaded for a moment), which ends nothing; only a stop on the TV (CANCELLED) does, or the
    /// app gone (RECEIVER_STATUS).
    fn picture_status(&mut self, v: &Value, tell: &mut super::Teller) -> Ending {
        if let Some(s) = v["status"].as_array().and_then(|a| a.first()) {
            if s["playerState"] == "IDLE" && s["idleReason"] == "CANCELLED" {
                return Ending::Yes("receiver");
            }
            // The picture before, interrupted by this one's LOAD, keeps its own id.
            if let Some(id) = s["mediaSessionId"]
                .as_u64()
                .filter(|_| s["playerState"] != "IDLE")
            {
                self.media_session = Some(id);
            }
        }
        tell.tell("playing", 0.0, None, 0.0);
        Ending::No
    }

    /// A turn of the album: its LOAD sent, or why not.
    async fn turn(&mut self, t: Turn) -> Result<Option<u64>, String> {
        let a = self.album.as_ref().ok_or("no pictures here")?;
        if a.same(t) {
            return Ok(None);
        }
        a.ready(t).await?;
        let req = load(a.shows(t), &self.app_session);
        let id = self
            .ch
            .request(&self.transport, NS_MEDIA, req)
            .await
            .map_err(|_| "the Chromecast went away".to_string())?;
        self.turning.insert(id, t);
        Ok(Some(id))
    }

    fn pos_now(&self) -> f64 {
        let (state, pos, at) = &self.last;
        if state == "playing" {
            pos + at.elapsed().as_secs_f64() * self.rate
        } else {
            *pos
        }
    }

    /// A media_cmd as the media namespace's request; Err when Cast has no such thing.
    fn media_request(&self, c: &Value) -> Result<Value, String> {
        let id = self.media_session.ok_or("nothing loaded yet")?;
        let mut v = match c["do"].as_str().unwrap_or("") {
            "play" => json!({"type": "PLAY"}),
            "pause" => json!({"type": "PAUSE"}),
            "toggle" if self.last.0 == "playing" => json!({"type": "PAUSE"}),
            "toggle" => json!({"type": "PLAY"}),
            "seek" => {
                json!({"type": "SEEK", "currentTime": c["pos"].as_f64().ok_or("seek needs pos")?.max(0.0)})
            }
            "skip" => json!({"type": "SEEK",
                             "currentTime": (self.pos_now() + c["by"].as_f64().ok_or("skip needs by")?).max(0.0)}),
            "rate" => {
                json!({"type": "SET_PLAYBACK_RATE", "playbackRate": c["rate"].as_f64().ok_or("rate needs rate")?})
            }
            "sub" => {
                let ids: Vec<u64> = c["id"]
                    .as_str()
                    .and_then(|s| s.strip_prefix('s'))
                    .and_then(|n| n.parse::<u64>().ok())
                    .map(|n| vec![n + 1])
                    .unwrap_or_default();
                json!({"type": "EDIT_TRACKS_INFO", "activeTrackIds": ids})
            }
            "audio" => return Err("choose sound tracks with the TV's remote".into()),
            "state" => json!({"type": "GET_STATUS"}),
            d => return Err(format!("unknown media command {d}")),
        };
        v["mediaSessionId"] = json!(id);
        Ok(v)
    }

    async fn run(mut self, mut ends: Ends) {
        let mut ping = tokio::time::interval(PING_EVERY);
        let why = loop {
            tokio::select! {
                a = ends.asks.recv() => {
                    let Some((a, reply)) = a else { break "replaced" };
                    let req = match &a {
                        Ask::Leave => {
                            let _ = reply.send(Ok(json!({})));
                            break "replaced";
                        }
                        Ask::Stop => {
                            self.ch.close_app(&self.app_session, &self.transport).await;
                            let _ = reply.send(Ok(json!({})));
                            break "sender";
                        }
                        Ask::Cmd(c) => {
                            ends.tell.asked();
                            match self.album.as_ref().and_then(|a| a.turn(c)) {
                                Some(Err(e)) => {
                                    let _ = reply.send(Err(e));
                                    continue;
                                }
                                Some(Ok(t)) => {
                                    match self.turn(t).await {
                                        Ok(Some(id)) => { self.pending.insert(id, reply); }
                                        Ok(None) => {
                                            if let Some(a) = &self.album { a.tell(&mut ends.tell); }
                                            ends.tell.tell("playing", 0.0, None, 0.0);
                                            let _ = reply.send(Ok(json!({})));
                                        }
                                        Err(e) => {
                                            let gone = e.contains("went away");
                                            let _ = reply.send(Err(e));
                                            if gone { break "gone"; }
                                        }
                                    }
                                    continue;
                                }
                                None if self.album.is_some() && c["do"] != "state" => {
                                    Err("pictures turn with next, prev and photo_index".to_string())
                                }
                                None => self.media_request(c).map(|r| (self.transport.clone(), NS_MEDIA, r)),
                            }
                        }
                        Ask::Volume(v) => Ok((PLATFORM.to_string(), NS_RECEIVER, volume_request(&self.volume, v))),
                    };
                    match req {
                        Err(e) => { let _ = reply.send(Err(e)); }
                        Ok((to, ns, r)) => match self.ch.request(&to, ns, r).await {
                            Ok(id) => { self.pending.insert(id, reply); }
                            Err(_) => { let _ = reply.send(Err("the Chromecast went away".into())); break "gone"; }
                        },
                    }
                }
                _ = ping.tick() => {
                    if self.ch.last_in.elapsed() > DEAD_AFTER { break "gone"; }
                    if self.ch.send(PLATFORM, NS_HEARTBEAT, &json!({"type": "PING"})).await.is_err() { break "gone"; }
                    // A Chromecast tells MEDIA_STATUS only when something changes: while it plays, where it is now
                    // is told from the last status (the Teller sends it every 5 s), or the sender sees the start.
                    if self.last.0 == "playing" {
                        ends.tell.tell("playing", self.pos_now(), self.dur, self.rate);
                    }
                }
                m = self.ch.next() => {
                    let Ok(m) = m else { break "gone" };
                    let v = m.body();
                    let answer = v["requestId"].as_u64().filter(|id| *id != 0).and_then(|id| self.pending.remove(&id));
                    let ty = v["type"].as_str().unwrap_or("");
                    match ty {
                        "MEDIA_STATUS" => {
                            let turned = v["requestId"].as_u64().and_then(|id| self.turning.remove(&id));
                            if let (Some(t), Some(a)) = (turned, self.album.as_mut()) {
                                a.turned(t);
                                a.tell(&mut ends.tell);
                            }
                            if let Some(r) = answer { let _ = r.send(Ok(json!({}))); }
                            if let Ending::Yes(why) = self.status(&v, &mut ends.tell) { break why; }
                        }
                        "RECEIVER_STATUS" => {
                            if v["status"]["volume"].is_object() { self.volume = v["status"]["volume"].clone(); }
                            if let Some(r) = answer { let _ = r.send(Ok(volume_now(&self.volume))); }
                            // Another app took the TV, or ours was closed there.
                            if app_in(&v, DEFAULT_MEDIA_RECEIVER).is_none_or(|(s, _)| s != self.app_session) { break "replaced"; }
                        }
                        "CLOSE" if m.namespace == NS_CONNECTION => break "receiver",
                        _ => {
                            if let Some(id) = v["requestId"].as_u64() { self.turning.remove(&id); }
                            if let Some(r) = answer {
                                let _ = r.send(Err(v["reason"].as_str().unwrap_or(ty).to_string()));
                            }
                        }
                    }
                }
            }
        };
        for (_, r) in self.pending.drain() {
            let _ = r.send(Err("the Chromecast is no longer playing".into()));
        }
        ends.tell.stopped(why);
    }
}

/// A Luch volume message as SET_VOLUME (level 0..1 on Cast, 0..100 for us), from the TV's `volume` now.
pub(super) fn volume_request(volume: &Value, v: &Value) -> Value {
    let level = volume["level"].as_f64().unwrap_or(0.5);
    let step = volume["stepInterval"]
        .as_f64()
        .filter(|s| *s > 0.0)
        .unwrap_or(0.05);
    let vol = if let Some(l) = v["level"].as_f64() {
        json!({"level": (l / 100.0).clamp(0.0, 1.0)})
    } else if let Some(s) = v["step"].as_f64() {
        json!({"level": (level + s.signum() * step).clamp(0.0, 1.0)})
    } else {
        json!({"muted": v["muted"].as_bool().unwrap_or(false)})
    };
    json!({"type": "SET_VOLUME", "volume": vol})
}

/// The TV's `volume` as Luch tells it.
pub(super) fn volume_now(volume: &Value) -> Value {
    json!({"level": (volume["level"].as_f64().unwrap_or(0.0) * 100.0).round() as i64,
           "muted": volume["muted"].as_bool().unwrap_or(false)})
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A DER element: tag, length, contents.
    fn tlv(tag: u8, body: &[u8]) -> Vec<u8> {
        let mut v = vec![tag];
        match body.len() {
            n @ 0..=0x7f => v.push(n as u8),
            n @ 0x80..=0xff => v.extend([0x81, n as u8]),
            n => v.extend([0x82, (n >> 8) as u8, n as u8]),
        }
        v.extend_from_slice(body);
        v
    }

    /// The certificate as an X.509 v1 one: no `[0]` version, no `[3]` extensions (its signature no longer matches,
    /// which nothing here checks, as on the TV's self-signed one).
    fn as_v1(cert: &[u8]) -> Vec<u8> {
        let (_, outer, _) = der(cert).unwrap();
        let (_, mut tbs, after) = der(outer).unwrap();
        let mut kept = Vec::new();
        while !tbs.is_empty() {
            let (tag, _, rest) = der(tbs).unwrap();
            if tag != 0xa0 && tag != 0xa3 {
                kept.extend_from_slice(&tbs[..tbs.len() - rest.len()]);
            }
            tbs = rest;
        }
        let mut body = tlv(0x30, &kept);
        body.extend_from_slice(after);
        tlv(0x30, &body)
    }

    #[derive(Debug)]
    struct One(Arc<rustls::sign::CertifiedKey>);

    impl rustls::server::ResolvesServerCert for One {
        fn resolve(
            &self,
            _: rustls::server::ClientHello<'_>,
        ) -> Option<Arc<rustls::sign::CertifiedKey>> {
            Some(self.0.clone())
        }
    }

    /// An LG TV's Cast receiver shows an X.509 v1 certificate, which webpki refuses: the key in it still signs the
    /// handshake, in TLS 1.2 and 1.3; and a handshake signed with another key is still refused.
    #[tokio::test]
    async fn a_cast_receiver_with_an_x509_v1_certificate_is_connected_to() {
        use tokio_rustls::rustls::version::{TLS12, TLS13};
        let real = rcgen::KeyPair::generate().unwrap();
        let other = rcgen::KeyPair::generate().unwrap();
        let cert = rcgen::CertificateParams::new(vec!["cast".into()])
            .unwrap()
            .self_signed(&real)
            .unwrap();
        let v1 = CertificateDer::from(as_v1(cert.der()));
        assert_eq!(
            public_key_info(&v1).unwrap().as_ref(),
            real.public_key_der(),
            "the key read out of the v1 certificate"
        );
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        for (version, signer, works) in [
            (&TLS12, &real, true),
            (&TLS13, &real, true),
            (&TLS12, &other, false),
            (&TLS13, &other, false),
        ] {
            let key = rustls::pki_types::PrivateKeyDer::try_from(signer.serialize_der()).unwrap();
            let signing = provider.key_provider.load_private_key(key).unwrap();
            let ck = rustls::sign::CertifiedKey::new(vec![v1.clone()], signing);
            let server = rustls::ServerConfig::builder_with_provider(provider.clone())
                .with_protocol_versions(&[version])
                .unwrap()
                .with_no_client_auth()
                .with_cert_resolver(Arc::new(One(Arc::new(ck))));
            let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let at = l.local_addr().unwrap();
            let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(server));
            let serving = tokio::spawn(async move {
                let (tcp, _) = l.accept().await.unwrap();
                let _ = acceptor.accept(tcp).await;
            });
            let tcp = TcpStream::connect(at).await.unwrap();
            let r = tokio_rustls::TlsConnector::from(Arc::new(tls_config().unwrap()))
                .connect(ServerName::IpAddress(at.ip().into()), tcp)
                .await;
            assert_eq!(
                r.is_ok(),
                works,
                "{version:?}, the right key: {works}: {r:?}"
            );
            serving.abort();
        }
    }

    /// The bytes cast_channel.proto gives for a CONNECT, worked out by hand from the field numbers.
    #[test]
    fn a_message_is_the_bytes_the_proto_gives() {
        let m = Message::json(
            "sender-0",
            "receiver-0",
            NS_CONNECTION,
            &json!({"type": "CONNECT"}),
        );
        let b = m.encode();
        let mut want = vec![0x08, 0x00, 0x12, 8];
        want.extend_from_slice(b"sender-0");
        want.extend_from_slice(&[0x1a, 10]);
        want.extend_from_slice(b"receiver-0");
        want.extend_from_slice(&[0x22, NS_CONNECTION.len() as u8]);
        want.extend_from_slice(NS_CONNECTION.as_bytes());
        want.extend_from_slice(&[0x28, 0x00, 0x32, 18]);
        want.extend_from_slice(br#"{"type":"CONNECT"}"#);
        assert_eq!(b, want);
        assert_eq!(Message::decode(&b).unwrap(), m);
        let bin = Message {
            payload: Payload::Binary(vec![0; 300]),
            ..m.clone()
        };
        assert_eq!(Message::decode(&bin.encode()).unwrap(), bin);
        assert!(Message::decode(&[0x12, 50, b'x']).is_err());
    }

    #[test]
    fn a_load_names_the_media_and_its_subtitles() {
        let m = Media {
            url: "http://192.168.1.20:47810/t/a.mp4".into(),
            mime: "video/mp4".into(),
            title: "Holiday".into(),
            start: 12.0,
            subs: vec![super::super::Sub {
                url: "http://192.168.1.20:47810/u/a.en.srt".into(),
                mime: "text/vtt".into(),
                lang: "en".into(),
            }],
            ..Default::default()
        };
        let l = load(&m, "s-1");
        assert_eq!(l["type"], "LOAD");
        assert_eq!(l["sessionId"], "s-1");
        assert_eq!(l["media"]["contentId"], m.url);
        assert_eq!(l["media"]["streamType"], "BUFFERED");
        assert_eq!(l["media"]["tracks"][0]["trackContentType"], "text/vtt");
        assert_eq!(l["activeTrackIds"], json!([1]));
        assert_eq!(l["currentTime"], 12.0);
        assert_eq!(l["autoplay"], true);
    }

    /// A converted playlist of ours (PROTOCOL.md 4b) is loaded as fMP4 pieces; any other as the receiver takes it.
    #[test]
    fn a_converted_playlist_is_loaded_as_fmp4() {
        let m = Media {
            url: "http://192.168.1.20:47810/t/index.m3u8".into(),
            mime: "application/vnd.apple.mpegurl".into(),
            fmp4: true,
            ..Default::default()
        };
        let l = load(&m, "s-1");
        assert_eq!(l["media"]["hlsSegmentFormat"], "fmp4");
        assert_eq!(l["media"]["hlsVideoSegmentFormat"], "fmp4");
        assert_eq!(
            l["media"]["contentId"], "http://192.168.1.20:47810/t/master.m3u8",
            "by its master playlist, with its codecs"
        );
        let l = load(&Media { fmp4: false, ..m }, "s-1");
        assert!(l["media"].get("hlsSegmentFormat").is_none());
    }
}
