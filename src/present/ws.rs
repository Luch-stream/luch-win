//! The little of RFC 6455 the presenter view and the web receiver need: the handshake's accept key, text frames both
//! ways, binary frames out (the web receiver's media), ping and close. Messages from the browser are small JSON
//! lines; a fragmented message is joined, anything over 1 MiB ends the connection.

use std::io::{self, Read, Write};

const GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";
const MAX: u64 = 1 << 20;

/// `Sec-WebSocket-Accept` for a client's `Sec-WebSocket-Key`.
pub fn accept_key(key: &str) -> String {
    use base64::Engine;
    let d = ring::digest::digest(
        &ring::digest::SHA1_FOR_LEGACY_USE_ONLY,
        format!("{}{GUID}", key.trim()).as_bytes(),
    );
    base64::engine::general_purpose::STANDARD.encode(d.as_ref())
}

fn frame(opcode: u8, payload: &[u8], mask: Option<[u8; 4]>) -> Vec<u8> {
    let mut f = vec![0x80 | opcode];
    let m = if mask.is_some() { 0x80 } else { 0 };
    match payload.len() {
        n if n < 126 => f.push(m | n as u8),
        n if n < 65_536 => {
            f.push(m | 126);
            f.extend_from_slice(&(n as u16).to_be_bytes());
        }
        n => {
            f.push(m | 127);
            f.extend_from_slice(&(n as u64).to_be_bytes());
        }
    }
    match mask {
        Some(k) => {
            f.extend_from_slice(&k);
            f.extend(payload.iter().enumerate().map(|(i, b)| b ^ k[i % 4]));
        }
        None => f.extend_from_slice(payload),
    }
    f
}

/// A text message from the server (unmasked).
pub fn write_text(w: &mut impl Write, text: &str) -> io::Result<()> {
    w.write_all(&frame(1, text.as_bytes(), None))
}

/// A binary message from the server (unmasked): a media frame of the web receiver.
pub fn write_binary(w: &mut impl Write, data: &[u8]) -> io::Result<()> {
    w.write_all(&frame(2, data, None))
}

/// The server's close frame.
pub fn write_close(w: &mut impl Write) -> io::Result<()> {
    w.write_all(&frame(0x8, &[], None))
}

/// The server's frame, made (a text or binary one), for a writer that sends it later.
pub fn server_frame(binary: bool, payload: &[u8]) -> Vec<u8> {
    frame(if binary { 2 } else { 1 }, payload, None)
}

/// One frame: fin, opcode, payload (unmasked).
fn read_frame(r: &mut impl Read) -> io::Result<(bool, u8, Vec<u8>)> {
    let mut h = [0u8; 2];
    r.read_exact(&mut h)?;
    let (fin, opcode, masked) = (h[0] & 0x80 != 0, h[0] & 0x0F, h[1] & 0x80 != 0);
    let len = match h[1] & 0x7F {
        126 => {
            let mut b = [0u8; 2];
            r.read_exact(&mut b)?;
            u16::from_be_bytes(b) as u64
        }
        127 => {
            let mut b = [0u8; 8];
            r.read_exact(&mut b)?;
            u64::from_be_bytes(b)
        }
        n => n as u64,
    };
    if len > MAX {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "frame too big"));
    }
    let mut key = [0u8; 4];
    if masked {
        r.read_exact(&mut key)?;
    }
    let mut data = vec![0u8; len as usize];
    r.read_exact(&mut data)?;
    if masked {
        for (i, b) in data.iter_mut().enumerate() {
            *b ^= key[i % 4];
        }
    }
    Ok((fin, opcode, data))
}

/// The next text message from the browser; pings answered, None at a close or the end of the connection.
pub fn read_text<S: Read + Write>(s: &mut S) -> io::Result<Option<String>> {
    let mut message = Vec::new();
    loop {
        let (fin, opcode, data) = match read_frame(s) {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
            Err(e) => return Err(e),
        };
        match opcode {
            0x8 => {
                let _ = s.write_all(&frame(0x8, &[], None));
                return Ok(None);
            }
            0x9 => s.write_all(&frame(0xA, &data, None))?,
            0xA => {}
            _ => {
                message.extend_from_slice(&data);
                if message.len() as u64 > MAX {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "message too big",
                    ));
                }
                if fin {
                    return Ok(Some(String::from_utf8_lossy(&message).into_owned()));
                }
            }
        }
    }
}

/// The browser's side, for tests: a masked text frame.
pub fn write_client_text(w: &mut impl Write, text: &str) -> io::Result<()> {
    w.write_all(&frame(1, text.as_bytes(), Some([0x12, 0x34, 0x56, 0x78])))
}

/// The browser's side, for tests: the next frame from the server, its opcode and payload.
pub fn read_server_frame(r: &mut impl Read) -> io::Result<(u8, Vec<u8>)> {
    let (_, op, data) = read_frame(r)?;
    Ok((op, data))
}

/// The browser's side, for tests: the next text frame from the server.
pub fn read_server_text(r: &mut impl Read) -> io::Result<String> {
    let (_, _, data) = read_frame(r)?;
    Ok(String::from_utf8_lossy(&data).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_rfcs_example_key() {
        assert_eq!(
            accept_key("dGhlIHNhbXBsZSBub25jZQ=="),
            "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
        );
    }

    #[test]
    fn frames_of_every_length_round_trip() {
        for n in [0usize, 125, 126, 70_000] {
            let text = "x".repeat(n);
            let mut buf = Vec::new();
            write_client_text(&mut buf, &text).unwrap();
            let mut s = io::Cursor::new(buf);
            // A cursor is not a stream to answer pings on: read the frame directly.
            let (fin, op, data) = read_frame(&mut s).unwrap();
            assert!(fin && op == 1 && data.len() == n);
            let mut out = Vec::new();
            write_text(&mut out, &text).unwrap();
            assert_eq!(read_server_text(&mut io::Cursor::new(out)).unwrap(), text);
        }
    }
}
