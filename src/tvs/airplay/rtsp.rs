//! The RTSP of AirPlay: HTTP-like requests on one TCP connection (port 7000 on most devices), `RTSP/1.0` for the
//! session's methods and `/info`, `/pair-*`, `/feedback` on the same connection. After an AirPlay 2 pairing every byte
//! both ways goes through the sealed channel (hap.rs).

use std::{net::SocketAddr, time::Duration};

use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
};

use super::{hap, md5};

/// A request or a response, as read off the wire.
#[derive(Debug, Default)]
pub struct Message {
    /// "RTSP/1.0 200 OK", or "SETUP rtsp://... RTSP/1.0".
    pub start: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Message {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    /// A response's status code (0 for a request).
    pub fn code(&self) -> u16 {
        self.start
            .split_whitespace()
            .nth(1)
            .and_then(|c| c.parse().ok())
            .unwrap_or(0)
    }

    /// A request's method and target.
    #[cfg(test)]
    pub fn method(&self) -> (&str, &str) {
        let mut w = self.start.split_whitespace();
        (w.next().unwrap_or(""), w.next().unwrap_or(""))
    }
}

/// One whole message at the start of `buf`, and how many bytes it took; None while it is not all there.
pub fn parse(buf: &[u8]) -> Result<Option<(Message, usize)>, String> {
    let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") else {
        if buf.len() > 64 * 1024 {
            return Err("a message head longer than 64 KB".into());
        }
        return Ok(None);
    };
    let head = String::from_utf8_lossy(&buf[..end]);
    let mut lines = head.split("\r\n");
    let start = lines.next().unwrap_or("").to_string();
    let headers: Vec<(String, String)> = lines
        .filter_map(|l| {
            let (k, v) = l.split_once(':')?;
            Some((k.trim().to_string(), v.trim().to_string()))
        })
        .collect();
    let mut m = Message {
        start,
        headers,
        body: Vec::new(),
    };
    let len: usize = m
        .header("Content-Length")
        .and_then(|l| l.parse().ok())
        .unwrap_or(0);
    if len > 16 << 20 {
        return Err("a message body over 16 MB".into());
    }
    let total = end + 4 + len;
    if buf.len() < total {
        return Ok(None);
    }
    m.body = buf[end + 4..total].to_vec();
    Ok(Some((m, total)))
}

pub fn write(start: &str, headers: &[(String, String)], body: &[u8]) -> Vec<u8> {
    let mut out = format!("{start}\r\n");
    for (k, v) in headers {
        out.push_str(&format!("{k}: {v}\r\n"));
    }
    out.push_str(&format!("Content-Length: {}\r\n", body.len()));
    out.push_str("\r\n");
    let mut b = out.into_bytes();
    b.extend_from_slice(body);
    b
}

/// The sender's end of the connection.
pub struct Client {
    stream: TcpStream,
    chan: Option<hap::Channel>,
    plain: Vec<u8>,
    cseq: u32,
    /// `rtsp://<our address>/<session id>`: the target of the session's methods.
    pub uri: String,
    pub session_id: u32,
    /// DACP-ID and Active-Remote: who we are to the device, the same on every request.
    dacp_id: String,
    active_remote: u32,
    /// The password and the device's last digest challenge (realm, nonce), for an AirPlay 1 device with a password.
    digest: Option<(String, String, String)>,
    pub local: SocketAddr,
    pub peer: SocketAddr,
}

/// How long one answer may take.
pub const ANSWER_IN: Duration = Duration::from_secs(8);
/// The start of the error when the device closed the connection (it ended it, rather than went silent).
pub const CLOSED: &str = "the device closed the connection at";

impl Client {
    /// Whether the device closed the connection (or it broke), looked at without waiting or taking anything from it.
    pub fn closed(&self) -> bool {
        let mut b = [0u8; 1];
        let mut buf = tokio::io::ReadBuf::new(&mut b);
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        match self.stream.poll_peek(&mut cx, &mut buf) {
            std::task::Poll::Ready(Ok(n)) => n == 0,
            std::task::Poll::Ready(Err(_)) => true,
            std::task::Poll::Pending => false,
        }
    }

    pub fn new(stream: TcpStream) -> std::io::Result<Client> {
        let local = stream.local_addr()?;
        let peer = stream.peer_addr()?;
        let session_id = u32::from_be_bytes(hap::random::<4>());
        Ok(Client {
            stream,
            chan: None,
            plain: Vec::new(),
            cseq: 0,
            uri: format!("rtsp://{}/{session_id}", local.ip()),
            session_id,
            dacp_id: hap::random::<8>()
                .iter()
                .map(|b| format!("{b:02X}"))
                .collect(),
            active_remote: u32::from_be_bytes(hap::random::<4>()),
            digest: None,
            local,
            peer,
        })
    }

    /// From now on, everything both ways is sealed with keys from `secret`.
    pub fn seal(&mut self, secret: &[u8]) {
        self.chan = Some(hap::Channel::new(secret, false));
    }

    pub fn set_password(&mut self, password: &str) {
        self.digest = Some((password.to_string(), String::new(), String::new()));
    }

    /// Sends one request and reads its answer. `uri` None: the session's URI. Status codes are the caller's to judge.
    pub async fn request(
        &mut self,
        method: &str,
        uri: Option<&str>,
        extra: &[(&str, String)],
        content_type: Option<&str>,
        body: &[u8],
    ) -> Result<Message, String> {
        let first = self.once(method, uri, extra, content_type, body).await?;
        if first.code() != 401 {
            return Ok(first);
        }
        // An AirPlay 1 device with a password: once more with the digest of its challenge.
        let challenge = first.header("WWW-Authenticate").unwrap_or("").to_string();
        match (&mut self.digest, digest_challenge(&challenge)) {
            (Some(d), Some((realm, nonce))) if d.1.is_empty() => {
                d.1 = realm;
                d.2 = nonce;
                self.once(method, uri, extra, content_type, body).await
            }
            _ => Ok(first),
        }
    }

    async fn once(
        &mut self,
        method: &str,
        uri: Option<&str>,
        extra: &[(&str, String)],
        content_type: Option<&str>,
        body: &[u8],
    ) -> Result<Message, String> {
        self.cseq += 1;
        let target = uri.unwrap_or(&self.uri).to_string();
        let proto = if http_path(&target) {
            "HTTP/1.1"
        } else {
            "RTSP/1.0"
        };
        let mut h: Vec<(String, String)> = vec![
            ("CSeq".into(), self.cseq.to_string()),
            ("User-Agent".into(), "AirPlay/550.10".into()),
            ("DACP-ID".into(), self.dacp_id.clone()),
            ("Active-Remote".into(), self.active_remote.to_string()),
            ("Client-Instance".into(), self.dacp_id.clone()),
        ];
        if let Some((pw, realm, nonce)) = self.digest.as_ref().filter(|d| !d.1.is_empty()) {
            h.push((
                "Authorization".into(),
                md5::digest_header(method, &target, "luch", realm, pw, nonce),
            ));
        }
        for (k, v) in extra {
            h.push((k.to_string(), v.clone()));
        }
        if let Some(ct) = content_type {
            h.push(("Content-Type".into(), ct.into()));
        }
        let out = write(&format!("{method} {target} {proto}"), &h, body);
        let wire = match &mut self.chan {
            Some(c) => c.seal(&out),
            None => out,
        };
        tokio::time::timeout(ANSWER_IN, self.stream.write_all(&wire))
            .await
            .map_err(|_| "the device stopped taking data".to_string())?
            .map_err(|e| format!("the connection broke: {e}"))?;
        loop {
            if let Some((m, used)) = parse(&self.plain)? {
                self.plain.drain(..used);
                return Ok(m);
            }
            let mut buf = vec![0u8; 16 * 1024];
            let n = tokio::time::timeout(ANSWER_IN, self.stream.read(&mut buf))
                .await
                .map_err(|_| format!("the device did not answer {method}"))?
                .map_err(|e| format!("the connection broke: {e}"))?;
            if n == 0 {
                return Err(format!("{CLOSED} {method}"));
            }
            match &mut self.chan {
                Some(c) => {
                    let opened = c.open(&buf[..n])?;
                    self.plain.extend_from_slice(&opened);
                }
                None => self.plain.extend_from_slice(&buf[..n]),
            }
        }
    }
}

/// AirPlay 1's HTTP endpoints, asked as HTTP/1.1 on the same connection: an AirPort's `auth-setup` and the video ones
/// (`/play`, `/rate`, `/scrub`, `/stop`, `/playback-info`, `/photo`).
fn http_path(target: &str) -> bool {
    let path = target.split('?').next().unwrap_or(target);
    matches!(
        path,
        "/auth-setup" | "/play" | "/rate" | "/scrub" | "/stop" | "/playback-info" | "/photo"
    )
}

/// realm and nonce of `Digest realm="raop", nonce="..."`.
pub fn digest_challenge(h: &str) -> Option<(String, String)> {
    let field = |name: &str| {
        let at = h.find(&format!("{name}=\""))? + name.len() + 2;
        let end = h[at..].find('"')? + at;
        Some(h[at..end].to_string())
    };
    Some((field("realm")?, field("nonce")?))
}

/// The options of a `Transport` header: `server_port=6000;control_port=6001;...`. A range (`6000-6001`, as some
/// AirPlay 1 clones answer) gives its first port.
pub fn transport_option(t: &str, key: &str) -> Option<u16> {
    t.split(';').find_map(|o| {
        let (k, v) = o.split_once('=')?;
        let v = v.trim();
        let first = v.split_once('-').map_or(v, |(a, _)| a);
        k.trim()
            .eq_ignore_ascii_case(key)
            .then(|| first.trim().parse().ok())?
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages_are_read_whole_and_in_pieces() {
        let raw = b"RTSP/1.0 200 OK\r\nCSeq: 3\r\nContent-Length: 4\r\nServer: AirTunes/980.77.5\r\n\r\nbodyRTSP/1.0 401";
        let (m, used) = parse(raw).unwrap().unwrap();
        assert_eq!(m.code(), 200);
        assert_eq!(m.header("cseq"), Some("3"));
        assert_eq!(m.body, b"body");
        assert_eq!(used, raw.len() - "RTSP/1.0 401".len());
        assert!(parse(&raw[..20]).unwrap().is_none());
        assert!(parse(&raw[..used - 1]).unwrap().is_none());
        let req = write(
            "SETUP rtsp://192.0.2.5/7 RTSP/1.0",
            &[("CSeq".into(), "1".into())],
            b"xy",
        );
        let (r, _) = parse(&req).unwrap().unwrap();
        assert_eq!(r.method(), ("SETUP", "rtsp://192.0.2.5/7"));
        assert_eq!(r.body, b"xy");
    }

    #[test]
    fn transport_and_digest_headers() {
        let t =
            "RTP/AVP/UDP;unicast;mode=record;server_port=6000;control_port=6001;timing_port=6002";
        assert_eq!(transport_option(t, "server_port"), Some(6000));
        assert_eq!(transport_option(t, "timing_port"), Some(6002));
        assert_eq!(transport_option(t, "interleaved"), None);
        assert_eq!(
            transport_option("RTP/AVP/UDP;unicast;Server_Port=6000-6001", "server_port"),
            Some(6000)
        );
        assert_eq!(
            digest_challenge(r#"Digest realm="raop", nonce="9b4a3e""#),
            Some(("raop".into(), "9b4a3e".into()))
        );
    }
}
