//! Google Cast (CASTV2) to a Chromecast or a Google TV: TLS on port 8009, each message a 4-byte big-endian length
//! and a protobuf `CastMessage` (cast_channel.proto) carrying JSON in a namespace. A sender opens a virtual
//! connection (`connection` CONNECT) to the platform (`receiver-0`), keeps it alive (`heartbeat` PING/PONG),
//! launches an app (`receiver` LAUNCH: here the mirroring receivers, cast_stream/) and connects to its
//! `transportId`. luchd's `castv2.rs` without playing links (the Default Media Receiver's LOAD).
//!
//! The TV's certificate is not checked against Google's device CA: that needs the `deviceauth` challenge, which only
//! matters against a fake Chromecast on one's own network, and the TV fetches only links made for it anyway.

use std::{io, sync::Arc, time::Duration};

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
        pki_types::{CertificateDer, ServerName, UnixTime},
        DigitallySignedStruct, SignatureScheme,
    },
};

use super::Device;

pub const NS_CONNECTION: &str = "urn:x-cast:com.google.cast.tp.connection";
pub const NS_HEARTBEAT: &str = "urn:x-cast:com.google.cast.tp.heartbeat";
pub const NS_RECEIVER: &str = "urn:x-cast:com.google.cast.receiver";
pub const PLATFORM: &str = "receiver-0";
const SENDER: &str = "sender-luch";
/// The most a message may be (the receiver's own limit).
pub const MAX_MESSAGE: usize = 64 * 1024;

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

/// Accepts the TV's self-signed certificate, but still checks that the handshake is signed with its key.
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
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

type Tls = TlsStream<TcpStream>;

/// TLS to a Cast device from the LAN address it is reached from (`super::local_of`), in its address's family.
pub(super) async fn connect_tls(d: &Device) -> io::Result<Tls> {
    let (address, port) = (d.address, d.port);
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = rustls::ClientConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()
        .map_err(io::Error::other)?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(AnyCertificate(provider)))
        .with_no_client_auth();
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

// ---------- launching ----------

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
}
