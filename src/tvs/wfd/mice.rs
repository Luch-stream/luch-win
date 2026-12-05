//! Miracast over Infrastructure (MS-MICE): a Miracast sink on the normal network, found as `_display._tcp` over
//! mDNS, told on TCP 7250 that a source is ready (SOURCE_READY: our name, our RTSP port, our id); it then connects to
//! our RTSP port and the session goes on as over Wi-Fi Direct. STOP_PROJECTION ends it, from either side.
//!
//! A sink set to ask for a PIN gets the secure way first (MS-MICE 3.2.5.4): SESSION_REQUEST with both security
//! options, a DTLS handshake carried in SECURITY_HANDSHAKE messages (`dtls`), the PIN the sink shows typed by the
//! person and proved with PIN_CHALLENGE and PIN_RESPONSE, then SOURCE_READY; every message after the handshake has
//! its TLVs sealed as DTLS application data. The spec does not say how its key protects RTP, so the stream itself
//! goes as without a PIN (docs/miracast.md).

use std::{
    collections::HashMap,
    net::{IpAddr, SocketAddr},
    time::Duration,
};

use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{tcp::OwnedReadHalf, tcp::OwnedWriteHalf, TcpStream},
};

use super::super::{BoxFuture, Control, Device, Kind};
use super::dtls;

pub const SERVICE: &str = "_display._tcp";
pub const PORT: u16 = 7250;
const VERSION: u8 = 1;

pub const SOURCE_READY: u8 = 1;
pub const STOP_PROJECTION: u8 = 2;
pub const SECURITY_HANDSHAKE: u8 = 3;
pub const SESSION_REQUEST: u8 = 4;
pub const PIN_CHALLENGE: u8 = 5;
pub const PIN_RESPONSE: u8 = 6;

pub const TLV_FRIENDLY_NAME: u8 = 0;
pub const TLV_RTSP_PORT: u8 = 2;
pub const TLV_SOURCE_ID: u8 = 3;
pub const TLV_SECURITY_TOKEN: u8 = 4;
pub const TLV_SECURITY_OPTIONS: u8 = 5;
pub const TLV_PIN_CHALLENGE: u8 = 6;
pub const TLV_PIN_RESPONSE_REASON: u8 = 7;

/// Security options: DTLS stream encryption, and the sink showing a PIN (which needs the first).
pub const OPT_DTLS: u8 = 1;
pub const OPT_PIN: u8 = 2;

pub const PIN_ACCEPTED: u8 = 0;
pub const PIN_WRONG: u8 = 1;

/// The sink shows a PIN of this many digits (MS-MICE 3.1.5.4).
pub const PIN_DIGITS: usize = 8;

/// How long one DTLS flight may wait for the answer. The spec's 1 s is for a sink's own timer; over a busy Wi-Fi a
/// little more keeps a slow TV in.
const HANDSHAKE_STEP: Duration = Duration::from_secs(3);
/// The sink's messages a handshake may take: a few flights, each sent again a few times at most.
const HANDSHAKE_MESSAGES: usize = 32;

/// What `refused` says: the sink closed the 7250 connection instead of connecting to our RTSP port.
pub const REFUSED: &str = "refused the invitation";

/// What a sink that cannot be reached on its 7250 port is said to be: nobody refused anything, the way is closed.
pub const UNREACHABLE: &str = "cannot be reached over MS-MICE";

/// Whether a MICE session that failed before any picture leaves room for another way to the same TV (Wi-Fi Direct):
/// only when the sink could not be reached. A PIN asked for, or the sink saying no (both close the connection:
/// `REFUSED`), is the TV's answer, and stands.
pub fn worth_another_way(e: &str) -> bool {
    e.contains(UNREACHABLE)
}

/// A friendly name is at most this many UTF-16 units (520 bytes).
const NAME_UNITS: usize = 260;

/// One MICE message: a command and its TLVs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Msg {
    pub command: u8,
    pub tlvs: Vec<(u8, Vec<u8>)>,
}

/// Size (2 bytes, the whole message), version, command, then the payload.
fn frame(command: u8, payload: &[u8]) -> Vec<u8> {
    let mut b = vec![0, 0, VERSION, command];
    b.extend_from_slice(payload);
    let n = b.len() as u16;
    b[..2].copy_from_slice(&n.to_be_bytes());
    b
}

/// A message's command, its payload, and its whole length.
type Frame<'a> = (u8, &'a [u8], usize);

/// The first whole message of `b`: its command, payload and length; None until one is in.
fn split_frame(b: &[u8]) -> Result<Option<Frame<'_>>, String> {
    if b.len() < 4 {
        return Ok(None);
    }
    let size = u16::from_be_bytes([b[0], b[1]]) as usize;
    if size < 4 {
        return Err(format!("a MICE message of {size} bytes"));
    }
    if b.len() < size {
        return Ok(None);
    }
    if b[2] != VERSION {
        return Err(format!("MICE version {}", b[2]));
    }
    Ok(Some((b[3], &b[4..size], size)))
}

/// Each TLV: type, length (2 bytes), value; all big-endian (MS-MICE 2.2).
fn parse_tlvs(p: &[u8]) -> Result<Vec<(u8, Vec<u8>)>, String> {
    let mut tlvs = Vec::new();
    let mut at = 0;
    while at < p.len() {
        if at + 3 > p.len() {
            return Err("a MICE TLV cut short".into());
        }
        let len = u16::from_be_bytes([p[at + 1], p[at + 2]]) as usize;
        if at + 3 + len > p.len() {
            return Err("a MICE TLV longer than its message".into());
        }
        tlvs.push((p[at], p[at + 3..at + 3 + len].to_vec()));
        at += 3 + len;
    }
    Ok(tlvs)
}

impl Msg {
    pub fn tlv_bytes(&self) -> Vec<u8> {
        let mut b = Vec::new();
        for (t, v) in &self.tlvs {
            b.push(*t);
            b.extend_from_slice(&(v.len() as u16).to_be_bytes());
            b.extend_from_slice(v);
        }
        b
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        frame(self.command, &self.tlv_bytes())
    }

    /// The first whole message of `b` and its length; None until one is in, an error for a broken one.
    #[cfg(test)]
    pub fn parse(b: &[u8]) -> Result<Option<(Msg, usize)>, String> {
        Ok(match split_frame(b)? {
            None => None,
            Some((command, p, used)) => Some((
                Msg {
                    command,
                    tlvs: parse_tlvs(p)?,
                },
                used,
            )),
        })
    }

    pub fn tlv(&self, t: u8) -> Option<&[u8]> {
        self.tlvs
            .iter()
            .find(|(k, _)| *k == t)
            .map(|(_, v)| v.as_slice())
    }
}

/// A name in UTF-16, little-endian as in the spec's example, cut to what the TLV holds.
pub fn utf16(name: &str) -> Vec<u8> {
    name.encode_utf16()
        .take(NAME_UNITS)
        .flat_map(u16::to_le_bytes)
        .collect()
}

#[cfg(test)]
pub fn from_utf16(b: &[u8]) -> String {
    let units: Vec<u16> = b
        .as_chunks::<2>()
        .0
        .iter()
        .map(|c| u16::from_le_bytes(*c))
        .filter(|u| *u != 0xfeff)
        .collect();
    String::from_utf16_lossy(&units)
}

pub fn source_ready(name: &str, rtsp_port: u16, id: [u8; 16]) -> Msg {
    Msg {
        command: SOURCE_READY,
        tlvs: vec![
            (TLV_FRIENDLY_NAME, utf16(name)),
            (TLV_RTSP_PORT, rtsp_port.to_be_bytes().to_vec()),
            (TLV_SOURCE_ID, id.to_vec()),
        ],
    }
}

pub fn stop_projection(name: &str, id: [u8; 16]) -> Msg {
    Msg {
        command: STOP_PROJECTION,
        tlvs: vec![
            (TLV_FRIENDLY_NAME, utf16(name)),
            (TLV_SOURCE_ID, id.to_vec()),
        ],
    }
}

pub fn session_request(name: &str, id: [u8; 16], options: u8) -> Msg {
    Msg {
        command: SESSION_REQUEST,
        tlvs: vec![
            (TLV_SECURITY_OPTIONS, vec![options]),
            (TLV_FRIENDLY_NAME, utf16(name)),
            (TLV_SOURCE_ID, id.to_vec()),
        ],
    }
}

pub fn security_handshake(token: &[u8], id: [u8; 16]) -> Msg {
    Msg {
        command: SECURITY_HANDSHAKE,
        tlvs: vec![
            (TLV_SECURITY_TOKEN, token.to_vec()),
            (TLV_SOURCE_ID, id.to_vec()),
        ],
    }
}

pub fn pin_challenge(hash: [u8; 32], id: [u8; 16]) -> Msg {
    Msg {
        command: PIN_CHALLENGE,
        tlvs: vec![
            (TLV_PIN_CHALLENGE, hash.to_vec()),
            (TLV_SOURCE_ID, id.to_vec()),
        ],
    }
}

/// The PIN as ASCII, then the sender's address in binary, through SHA-256 (MS-MICE 3.1.5.6.1). Each side proves
/// the PIN with its own address, so neither hash can be sent back as the other.
pub fn pin_hash(pin: &str, sender: IpAddr) -> [u8; 32] {
    let mut b = pin.as_bytes().to_vec();
    match sender {
        IpAddr::V4(a) => b.extend_from_slice(&a.octets()),
        IpAddr::V6(a) => b.extend_from_slice(&a.octets()),
    }
    ring::digest::digest(&ring::digest::SHA256, &b)
        .as_ref()
        .try_into()
        .unwrap()
}

/// The 8 digits of a typed PIN (spaces and dashes allowed), or why not.
pub fn clean_pin(typed: &str) -> Result<String, String> {
    let pin: String = typed.chars().filter(|c| !matches!(c, ' ' | '-')).collect();
    if pin.len() != PIN_DIGITS || !pin.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!(
            "the PIN is {PIN_DIGITS} digits, as shown on the TV"
        ));
    }
    Ok(pin)
}

/// A sink from its mDNS record: the instance name is its friendly name, `container_id` its stable id (MS-MICE
/// 3.1.3). One without a container id is known by its name and address.
pub fn device(
    name: &str,
    address: &str,
    port: u16,
    txt: &HashMap<String, String>,
) -> Option<Device> {
    let address: IpAddr = address.parse().ok()?;
    let key = match txt.get("container_id").filter(|c| !c.is_empty()) {
        Some(c) => c
            .trim_matches(|c| c == '{' || c == '}')
            .to_ascii_lowercase(),
        None => format!("{name}@{address}"),
    };
    Some(Device {
        id: format!("miracast:{key}"),
        kind: Kind::Miracast,
        name: name.to_string(),
        model: "Miracast".into(),
        address,
        port: if port == 0 { PORT } else { port },
        // Our address on its network: tvs::mdns fills it in.
        local: None,
        control: Control::Mice,
    })
}

/// The 7250 connection: whole messages each way, their TLVs sealed once a DTLS session is agreed.
pub struct Link {
    read: OwnedReadHalf,
    write: OwnedWriteHalf,
    buf: Vec<u8>,
    pub dtls: Option<dtls::Session>,
}

impl Link {
    pub fn new(s: TcpStream) -> Link {
        let (read, write) = s.into_split();
        Link {
            read,
            write,
            buf: Vec::new(),
            dtls: None,
        }
    }

    pub async fn send(&mut self, m: &Msg) -> Result<(), String> {
        let bytes = match &mut self.dtls {
            Some(d) if m.command != SECURITY_HANDSHAKE => frame(m.command, &d.seal(&m.tlv_bytes())),
            _ => m.to_bytes(),
        };
        self.write
            .write_all(&bytes)
            .await
            .map_err(|e| format!("MICE: {e}"))
    }

    /// The next message; None when the other side closed. Cancel-safe: what was read stays in `buf`.
    pub async fn recv(&mut self) -> Result<Option<Msg>, String> {
        loop {
            if let Some((command, p, used)) = split_frame(&self.buf)? {
                let p = match &mut self.dtls {
                    Some(d) if command != SECURITY_HANDSHAKE => d.open(p)?,
                    _ => p.to_vec(),
                };
                self.buf.drain(..used);
                return Ok(Some(Msg {
                    command,
                    tlvs: parse_tlvs(&p)?,
                }));
            }
            let mut chunk = [0u8; 4096];
            match self.read.read(&mut chunk).await {
                Ok(0) | Err(_) => return Ok(None),
                Ok(n) => self.buf.extend_from_slice(&chunk[..n]),
            }
        }
    }

    /// The next message within `wait`, which must be one of `want`.
    async fn expect(&mut self, want: u8, wait: Duration) -> Result<Msg, String> {
        match tokio::time::timeout(wait, self.recv()).await {
            Err(_) => Err(format!("the sink did not answer in time (MICE {want})")),
            Ok(Ok(Some(m))) if m.command == want => Ok(m),
            Ok(Ok(Some(m))) => Err(format!(
                "the sink sent MICE {} instead of {want}",
                m.command
            )),
            Ok(Ok(None)) => Err("the sink closed the Miracast connection".into()),
            Ok(Err(e)) => Err(e),
        }
    }

    pub async fn close(&mut self) {
        let _ = self.write.shutdown().await;
    }
}

/// The way to a MICE sink: its 7250 connection, opened by `invite` (or first by `secure`).
pub struct Mice {
    sink: SocketAddr,
    local: IpAddr,
    /// Our name as the sink shows it.
    name: String,
    id: [u8; 16],
    link: Option<Link>,
}

impl Mice {
    pub fn new(sink: SocketAddr, name: &str) -> Result<Mice, String> {
        Ok(Mice {
            sink,
            // Our LAN address on the sink's network, else the routes' choice.
            local: match super::super::local_near(sink.ip()) {
                Some(l) => l,
                None => super::super::local_for(sink.ip())
                    .map_err(|e| format!("{sink} {UNREACHABLE} (no route: {e})"))?,
            },
            name: name.to_string(),
            id: *uuid::Uuid::new_v4().as_bytes(),
            link: None,
        })
    }

    async fn connect(&mut self) -> Result<&mut Link, String> {
        if self.link.is_none() {
            let sock = match self.sink {
                SocketAddr::V4(_) => tokio::net::TcpSocket::new_v4(),
                SocketAddr::V6(_) => tokio::net::TcpSocket::new_v6(),
            }
            .map_err(|e| e.to_string())?;
            // From the LAN the sink is on (a VPN's default route must not take it).
            if self.local.is_ipv4() == self.sink.is_ipv4() && !self.local.is_unspecified() {
                let _ = sock.bind(SocketAddr::new(self.local, 0));
            }
            let s = tokio::time::timeout(Duration::from_secs(5), sock.connect(self.sink))
                .await
                .map_err(|_| format!("{} {UNREACHABLE} (no answer in 5 s)", self.sink))?
                .map_err(|e| format!("{} {UNREACHABLE} ({e})", self.sink))?;
            // The PIN is proved with the address this connection really comes from.
            if let Ok(a) = s.local_addr() {
                self.local = a.ip();
            }
            self.link = Some(Link::new(s));
        }
        Ok(self.link.as_mut().unwrap())
    }

    /// Whether the 7250 connection is sealed (the secure way was taken).
    #[cfg(test)]
    pub fn secured(&self) -> bool {
        self.link.as_ref().is_some_and(|l| l.dtls.is_some())
    }

    /// The secure way's first half: SESSION_REQUEST asking for a PIN (the sink shows it now), then the DTLS
    /// handshake. `pin` comes next, once the person typed it.
    pub async fn secure(&mut self) -> Result<(), String> {
        let (name, id) = (self.name.clone(), self.id);
        let link = self.connect().await?;
        link.send(&session_request(&name, id, OPT_DTLS | OPT_PIN))
            .await?;
        let (mut client, hello) = dtls::Client::start(&name);
        link.send(&security_handshake(&hello, id)).await?;
        for _ in 0..HANDSHAKE_MESSAGES {
            let m = link.expect(SECURITY_HANDSHAKE, HANDSHAKE_STEP).await?;
            let token = m
                .tlv(TLV_SECURITY_TOKEN)
                .ok_or("a SECURITY_HANDSHAKE without its token")?;
            let (out, done) = client.handle(token)?;
            for d in out {
                link.send(&security_handshake(&d, id)).await?;
            }
            if let Some(session) = done {
                link.dtls = Some(session);
                return Ok(());
            }
        }
        Err(format!(
            "the DTLS handshake did not end in {HANDSHAKE_MESSAGES} messages"
        ))
    }

    /// The PIN typed by the person, proved to the sink, and the sink's proof checked. A wrong one ends this
    /// connection: the sink shows a new PIN on the next `secure`.
    pub async fn pin(&mut self, pin: &str) -> Result<(), String> {
        let (local, sink, id) = (self.local, self.sink.ip(), self.id);
        let link = self
            .link
            .as_mut()
            .filter(|l| l.dtls.is_some())
            .ok_or("no secure connection to the sink")?;
        link.send(&pin_challenge(pin_hash(pin, local), id)).await?;
        let r = link.expect(PIN_RESPONSE, HANDSHAKE_STEP).await;
        let fail = |why: String| why;
        let r = match r {
            Ok(r) => r,
            Err(e) => {
                link.close().await;
                self.link = None;
                return Err(fail(e));
            }
        };
        let reason = r
            .tlv(TLV_PIN_RESPONSE_REASON)
            .and_then(|v| v.first().copied());
        let theirs = r.tlv(TLV_PIN_CHALLENGE);
        let result = match reason {
            Some(PIN_ACCEPTED) if theirs == Some(&pin_hash(pin, sink)[..]) => return Ok(()),
            Some(PIN_ACCEPTED) => {
                Err("the sink took the PIN but could not prove it knew it: not trusted".into())
            }
            Some(PIN_WRONG) => Err("wrong PIN: start again for a new one".into()),
            other => Err(format!("the sink refused the PIN ({other:?})")),
        };
        link.close().await;
        self.link = None;
        result
    }
}

impl super::Reach for Mice {
    fn sink(&self) -> IpAddr {
        self.sink.ip()
    }

    fn local(&self) -> IpAddr {
        self.local
    }

    /// Any free port: SOURCE_READY tells the sink which.
    fn rtsp_port(&self) -> u16 {
        0
    }

    fn invite(&mut self, rtsp: SocketAddr) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(async move {
            let (name, id) = (self.name.clone(), self.id);
            self.connect()
                .await?
                .send(&source_ready(&name, rtsp.port(), id))
                .await
        })
    }

    /// The sink closed the 7250 connection (or ended the projection) before it connected to us: what a sink set to
    /// ask for a PIN does with a plain SOURCE_READY.
    fn refused(&mut self) -> BoxFuture<'_, String> {
        Box::pin(async move {
            let Some(link) = self.link.as_mut() else {
                return std::future::pending().await;
            };
            loop {
                match link.recv().await {
                    Ok(Some(m)) if m.command != STOP_PROJECTION => continue,
                    _ => return REFUSED.to_string(),
                }
            }
        })
    }

    /// Ends when the sink sends STOP_PROJECTION. Its closing the 7250 connection alone ends nothing: the RTSP
    /// connection is what tells a sink that is gone.
    fn gone(&mut self) -> BoxFuture<'_, String> {
        Box::pin(async move {
            let Some(link) = self.link.as_mut() else {
                return std::future::pending().await;
            };
            loop {
                match link.recv().await {
                    Ok(Some(m)) if m.command == STOP_PROJECTION => {
                        return super::SINK_STOPPED.to_string()
                    }
                    Ok(Some(_)) => {}
                    Ok(None) | Err(_) => return std::future::pending().await,
                }
            }
        })
    }

    fn end(&mut self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            if let Some(mut link) = self.link.take() {
                let _ = link.send(&stop_projection(&self.name, self.id)).await;
                link.close().await;
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// MS-MICE 4.2 and 4.3, byte for byte.
    #[test]
    fn source_ready_and_stop_projection_are_the_specs_examples() {
        let id = [
            0x91, 0xF4, 0xAB, 0xE9, 0xEF, 0xF5, 0x46, 0x4A, 0xAE, 0xE2, 0x69, 0x72, 0x2A, 0xED,
            0x11, 0xB5,
        ];
        let name: Vec<u8> = [
            0x44, 0x00, 0x75, 0x00, 0x6D, 0x00, 0x6D, 0x00, 0x79, 0x00, 0x31, 0x00, 0x2D, 0x00,
            0x4B, 0x00, 0x61, 0x00, 0x62, 0x00, 0x79, 0x00, 0x6C, 0x00, 0x61, 0x00, 0x6B, 0x00,
            0x65, 0x00,
        ]
        .to_vec();
        let mut ready = vec![0x00, 0x3D, 0x01, 0x01, 0x00, 0x00, 0x1E];
        ready.extend_from_slice(&name);
        ready.extend_from_slice(&[0x02, 0x00, 0x02, 0x1C, 0x44, 0x03, 0x00, 0x10]);
        ready.extend_from_slice(&id);
        assert_eq!(source_ready("Dummy1-Kabylake", 7236, id).to_bytes(), ready);

        let mut stop = vec![0x00, 0x38, 0x01, 0x02, 0x00, 0x00, 0x1E];
        stop.extend_from_slice(&name);
        stop.extend_from_slice(&[0x03, 0x00, 0x10]);
        stop.extend_from_slice(&id);
        assert_eq!(stop_projection("Dummy1-Kabylake", id).to_bytes(), stop);

        let (m, used) = Msg::parse(&ready).unwrap().unwrap();
        assert_eq!(used, ready.len());
        assert_eq!(
            from_utf16(m.tlv(TLV_FRIENDLY_NAME).unwrap()),
            "Dummy1-Kabylake"
        );
        assert_eq!(m.tlv(TLV_RTSP_PORT).unwrap(), &[0x1C, 0x44]);
    }

    #[test]
    fn a_broken_message_is_refused_and_a_partial_one_waits() {
        let b = source_ready("Linux Laptop", 7236, [7; 16]).to_bytes();
        assert_eq!(Msg::parse(&b[..b.len() - 1]).unwrap(), None);
        let mut long_tlv = b.clone();
        long_tlv[5] = 0xff; // the name's length beyond the message
        assert!(Msg::parse(&long_tlv).is_err());
        let mut v2 = b;
        v2[2] = 2;
        assert!(Msg::parse(&v2).is_err());
    }

    #[test]
    fn a_long_name_is_cut_to_what_the_tlv_holds() {
        assert_eq!(utf16(&"ж".repeat(400)).len(), 520);
    }

    #[test]
    fn a_sink_is_known_by_its_container_id() {
        let txt =
            crate::tvs::txt_map(&[b"container_id={5F1C2E3D-0000-1000-8000-0123456789AB}".to_vec()]);
        let d = device("Living room TV", "192.168.1.40", 7250, &txt).unwrap();
        assert_eq!(d.id, "miracast:5f1c2e3d-0000-1000-8000-0123456789ab");
        assert_eq!((d.kind, d.port), (Kind::Miracast, 7250));
        let d = device("Office PC", "192.168.1.41", 7250, &HashMap::new()).unwrap();
        assert_eq!(d.id, "miracast:Office PC@192.168.1.41");
    }

    /// MS-MICE 3.1.5.6.1's two examples and 4.6's PIN_CHALLENGE, byte for byte.
    #[test]
    fn the_pin_is_hashed_with_the_senders_address_as_the_spec_shows() {
        assert_eq!(
            pin_hash("12345678", "192.0.2.100".parse().unwrap()),
            [
                0x60, 0x54, 0x09, 0xf8, 0x32, 0x30, 0x8a, 0xd0, 0xb8, 0x93, 0xa7, 0xf9, 0x1b, 0xe4,
                0x2b, 0x26, 0x4c, 0x73, 0x72, 0xb3, 0x6e, 0x90, 0x77, 0x50, 0x6e, 0x1b, 0x4c, 0xc1,
                0x83, 0xde, 0x79, 0xda
            ]
        );
        assert_eq!(
            pin_hash("98765432", "2001:db8:1f::4242".parse().unwrap()),
            [
                0xb3, 0x45, 0x2b, 0x2c, 0x46, 0xc8, 0x3d, 0x28, 0xd8, 0xd4, 0x64, 0xb6, 0x69, 0x7a,
                0x81, 0xd1, 0xaf, 0x3f, 0x35, 0x61, 0x07, 0xe1, 0xd0, 0x73, 0x1e, 0xa9, 0xbb, 0x18,
                0x38, 0x03, 0xf9, 0xc7
            ]
        );
        let id = [
            0x91, 0xF4, 0xAB, 0xE9, 0xEF, 0xF5, 0x46, 0x4A, 0xAE, 0xE2, 0x69, 0x72, 0x2A, 0xED,
            0x11, 0xB5,
        ];
        let b = pin_challenge(pin_hash("12345678", "192.0.2.100".parse().unwrap()), id).to_bytes();
        assert_eq!(&b[..7], &[0x00, 0x3A, 0x01, 0x05, 0x06, 0x00, 0x20]);
        assert_eq!(&b[39..42], &[0x03, 0x00, 0x10]);
        assert_eq!(b.len(), 58);
        // 4.5: SESSION_REQUEST with both options. Its size says 58, but its own fields add up to 60.
        let r = session_request("Dummy1-Kabylake", id, OPT_DTLS | OPT_PIN).to_bytes();
        assert_eq!(&r[..7], &[0x00, 0x3C, 0x01, 0x04, 0x05, 0x00, 0x01]);
        assert_eq!(r[7], 0x03);
    }

    #[test]
    fn a_typed_pin_is_eight_digits() {
        assert_eq!(clean_pin("1234 5678").unwrap(), "12345678");
        assert_eq!(clean_pin("1234-5678").unwrap(), "12345678");
        assert!(clean_pin("123456").is_err());
        assert!(clean_pin("1234567a").is_err());
    }
}
