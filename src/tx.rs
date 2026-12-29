//! Sending frames as Luch datagrams (PROTOCOL.md section 4), the way luchd does: every shard of a frame at once,
//! in bursts of 16 with a short gap so a large IDR does not overflow the Wi-Fi queue.

use std::io;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
use std::time::Duration;

use luch_proto::wire::{self, HEADER, SHARD};

/// Where datagrams go: a UDP socket, or a list in tests.
pub trait Datagram {
    fn send(&self, b: &[u8]) -> io::Result<usize>;
    /// One message per frame, the header and the whole frame (the web receiver's websocket, luchd's `Out::Ws`):
    /// no shards, since the connection keeps order and loses nothing.
    fn whole(&self) -> bool {
        false
    }
}

impl Datagram for UdpSocket {
    fn send(&self, b: &[u8]) -> io::Result<usize> {
        UdpSocket::send(self, b)
    }
}

const BURST: usize = 16;
const BURST_GAP: Duration = Duration::from_micros(250);

/// A UDP socket to the receiver from the address of the LAN interface the receiver was found on (PROTOCOL.md
/// section 2). Windows has no SO_BINDTODEVICE; binding to the interface's address picks it, so a full-tunnel VPN's
/// default route never decides where the stream goes. DSCP needs qWAVE on Windows (`win::sys::Qos`): the IP_TOS
/// option is ignored there unless a group policy allows it. Either family: `local` should be the control
/// connection's own address (PROTOCOL.md 4: the receiver takes media only from it; left to the system, an IPv6
/// socket would go from a temporary address that rotates), a link-local IPv6 one with `to`'s scope.
pub fn open_udp(local: Option<impl crate::addr::Local>, to: SocketAddr) -> io::Result<UdpSocket> {
    use crate::addr::Local;
    let to = crate::addr::with_scope(crate::addr::canonical_sock(to));
    let local: SocketAddr = local
        .map(|l| l.at())
        .or_else(|| crate::control::local_for_sock(to, None).map(|ip| ip.at()))
        .filter(|l| l.is_ipv4() == to.is_ipv4())
        .unwrap_or(if to.is_ipv4() {
            SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0))
        } else {
            SocketAddr::from((Ipv6Addr::UNSPECIFIED, 0))
        });
    // A link-local receiver without a zone is on the link of a link-local local address.
    let to = match (to, local) {
        (SocketAddr::V6(mut t), SocketAddr::V6(l))
            if t.scope_id() == 0 && crate::addr::is_link_local_v6(t.ip()) =>
        {
            t.set_scope_id(l.scope_id());
            SocketAddr::V6(t)
        }
        _ => to,
    };
    let s = socket2::Socket::from(crate::addr::udp_from(local, Some(&to))?);
    s.set_send_buffer_size(1 << 20)?;
    s.connect(&to.into())?;
    Ok(s.into())
}

/// The media of a paired session (PROTOCOL.md 4): AES-128-GCM over each whole frame, the key from `ready` over TLS,
/// as luchd seals it. One seal per frame, not per datagram.
pub struct Seal(ring::aead::LessSafeKey);

/// The GCM tag after each sealed frame.
pub const TAG: usize = 16;

impl Seal {
    pub fn new(key: &[u8]) -> Option<Self> {
        ring::aead::UnboundKey::new(&ring::aead::AES_128_GCM, key)
            .ok()
            .map(|k| Seal(ring::aead::LessSafeKey::new(k)))
    }

    /// The frame as it goes on the wire, ciphertext and tag; `header` is the frame's header (any shard index), whose
    /// fields but the index and the parity bit are authenticated, with `len` already counting the tag.
    pub fn seal(&self, header: &[u8; HEADER], data: &[u8]) -> Vec<u8> {
        let (nonce, aad) = nonce_aad(header);
        let mut buf = Vec::with_capacity(data.len() + TAG);
        buf.extend_from_slice(data);
        self.0
            .seal_in_place_append_tag(
                ring::aead::Nonce::assume_unique_for_key(nonce),
                ring::aead::Aad::from(aad),
                &mut buf,
            )
            .expect("a frame is far below GCM's limit");
        buf
    }

    /// The receiver's side (receiver/): a whole frame as it came, ciphertext and tag, opened in place; None when it
    /// does not authenticate (a forged or damaged frame, counted as lost). `header` is any shard's of the frame.
    pub fn open(&self, header: &[u8; HEADER], mut data: Vec<u8>) -> Option<Vec<u8>> {
        let (nonce, aad) = nonce_aad(header);
        let n = self
            .0
            .open_in_place(
                ring::aead::Nonce::assume_unique_for_key(nonce),
                ring::aead::Aad::from(aad),
                &mut data,
            )
            .ok()?
            .len();
        data.truncate(n);
        Some(data)
    }
}

/// kind | 0 0 0 | seq | 0 0 0 0 (never the same twice under one session's key), and the header as authenticated:
/// the shard index zeroed and the parity bit cleared, the same for every shard of a frame.
fn nonce_aad(header: &[u8; HEADER]) -> ([u8; 12], [u8; HEADER]) {
    let mut aad = *header;
    aad[1] &= !wire::F_PARITY;
    aad[2] = 0;
    aad[3] = 0;
    let mut nonce = [0u8; 12];
    nonce[0] = header[0];
    nonce[4..8].copy_from_slice(&header[8..12]);
    (nonce, aad)
}

pub struct Tx<D> {
    out: D,
    seal: Option<Seal>,
    kind: u8,
    seq: u32,
    warned: bool,
    /// The playout delay D in 0.1 ms (PROTOCOL.md 4k), shared by every receiver of a group's kind; 0 alone.
    delay: Option<std::sync::Arc<std::sync::atomic::AtomicU16>>,
    /// A group's stream: its first frame says its pts start anew (flags bit3).
    timeline: bool,
    /// Tried (`LUCH_TRY=fec`): parity shards with every picture (PROTOCOL.md 4).
    fec: bool,
    /// Tried (`LUCH_TRY=burst`): no pause between the first 64 datagrams of a frame.
    burst: bool,
    /// Copies of earlier sound frames in each packet (red.rs), to a receiver that reads them.
    red: Option<crate::red::Red>,
    pub bytes: u64,
    pub frames: u64,
}

impl<D: Datagram> Tx<D> {
    pub fn new(out: D, kind: u8) -> Self {
        Tx {
            out,
            seal: None,
            kind,
            seq: 0,
            warned: false,
            delay: None,
            timeline: false,
            fec: kind == wire::KIND_VIDEO && luch_proto::trying::on("fec"),
            burst: luch_proto::trying::on("burst"),
            red: None,
            bytes: 0,
            frames: 0,
        }
    }

    /// A receiver of a group: every frame carries D from `delay` (read once per frame, so a change hits the same
    /// frame on every receiver) and the first one the new-timeline flag.
    pub fn in_group(mut self, delay: std::sync::Arc<std::sync::atomic::AtomicU16>) -> Self {
        self.delay = Some(delay);
        self.timeline = true;
        self
    }

    /// Every frame from here on sealed with `key` (a paired session's).
    pub fn sealed(mut self, key: Option<&[u8]>) -> Self {
        self.seal = key.and_then(Seal::new);
        self
    }

    /// Sound frames of `frame_ms` carry copies of earlier ones (PROTOCOL.md 4, redundancy) when `on`: a receiver
    /// whose welcome has `hw.audio_red`, or a group whose every member's has.
    pub fn redundant(mut self, on: bool, frame_ms: u32) -> Self {
        self.red = on.then(|| crate::red::Red::new(frame_ms));
        self
    }

    pub fn send_frame(&mut self, data: &[u8], flags: u8, pts_us: u64, host: u16) {
        let seq = self.seq;
        self.seq = self.seq.wrapping_add(1);
        let mut flags = if seq == 0 && self.timeline {
            flags | crate::sync::F_TIMELINE
        } else {
            flags
        };
        // Copies go with sound in one datagram, never with the codec config; the flag is set before sealing (it is
        // authenticated). A websocket loses nothing and needs none.
        let tag = if self.seal.is_some() { TAG } else { 0 };
        let red = self.red.is_some()
            && flags & wire::F_CONFIG == 0
            && !self.out.whole()
            && HEADER + data.len() + tag <= crate::red::MAX_DATAGRAM;
        if red {
            flags |= crate::red::FLAG;
        }
        // D is in the header the receiver authenticates: it is written before sealing, and into every shard.
        let delay = self
            .delay
            .as_ref()
            .map_or(0, |d| d.load(std::sync::atomic::Ordering::Relaxed))
            .to_be_bytes();
        self.bytes += data.len() as u64;
        self.frames += 1;
        let tagged = data.len() + tag;
        // A receiver without FEC drops a parity shard by its flag. A websocket loses nothing.
        let spare = match self.fec && !self.out.whole() {
            true => wire::parity_count(tagged.div_ceil(SHARD)),
            false => 0,
        };
        let sealed;
        let data = match &self.seal {
            Some(seal) => {
                let len = data.len() + TAG;
                let mut h = wire::header(
                    self.kind,
                    flags,
                    0,
                    len.div_ceil(SHARD).max(1) as u16,
                    seq,
                    pts_us as u32,
                    len as u32,
                    host,
                );
                h[6..8].copy_from_slice(&(spare as u16).to_be_bytes());
                h[22..24].copy_from_slice(&delay);
                sealed = seal.seal(&h, data);
                &sealed[..]
            }
            None => data,
        };
        if self.out.whole() {
            let mut msg = Vec::with_capacity(HEADER + data.len());
            msg.extend_from_slice(&wire::header(
                self.kind,
                flags,
                0,
                1,
                seq,
                pts_us as u32,
                data.len() as u32,
                host,
            ));
            msg[22..24].copy_from_slice(&delay);
            msg.extend_from_slice(data);
            let _ = self.out.send(&msg);
            return;
        }
        let mut pkt = Vec::with_capacity(HEADER + SHARD);
        if let Some(r) = self.red.as_mut().filter(|_| red) {
            pkt.extend_from_slice(&wire::header(
                self.kind,
                flags,
                0,
                1,
                seq,
                pts_us as u32,
                data.len() as u32,
                host,
            ));
            pkt[22..24].copy_from_slice(&delay);
            pkt.extend_from_slice(data);
            r.append(&mut pkt, seq);
            self.send_one(&pkt);
            return;
        }
        let extra = wire::parity(data, spare);
        let mut parts: Vec<([u8; HEADER], &[u8])> =
            wire::shards(self.kind, flags, seq, pts_us as u32, host, data).collect();
        let first = parts[0].0;
        parts.extend(extra.iter().enumerate().map(|(j, shard)| {
            let mut h = first;
            h[1] |= wire::F_PARITY;
            h[2..4].copy_from_slice(&(j as u16).to_be_bytes());
            (h, &shard[..])
        }));
        let free = if self.burst { 64 } else { 1 };
        for (i, (h, chunk)) in parts.into_iter().enumerate() {
            if i >= free && i % BURST == 0 {
                std::thread::sleep(BURST_GAP);
            }
            pkt.clear();
            pkt.extend_from_slice(&h);
            pkt[6..8].copy_from_slice(&(spare as u16).to_be_bytes());
            pkt[22..24].copy_from_slice(&delay);
            pkt.extend_from_slice(chunk);
            self.send_one(&pkt);
        }
    }

    fn send_one(&mut self, pkt: &[u8]) {
        // A lost datagram is repaired by the receiver's keyframe request; report only the first failure.
        if let Err(e) = self.out.send(pkt) {
            if !std::mem::replace(&mut self.warned, true) {
                eprintln!("[luch-win] udp send (kind {}): {e}", self.kind);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use luch_proto::wire::{Assembler, Header, F_IDR, KIND_VIDEO};

    /// Parity shards over a sealed frame: three datagrams lost, the frame opens.
    #[test]
    fn a_sealed_frame_with_parity_opens_after_losses() {
        let rx = UdpSocket::bind("127.0.0.1:0").unwrap();
        let to = rx.local_addr().unwrap();
        let key = [9u8; 16];
        let mut tx = Tx::new(open_udp(Some(Ipv4Addr::LOCALHOST), to).unwrap(), KIND_VIDEO)
            .sealed(Some(&key));
        tx.fec = true;
        let frame: Vec<u8> = (0..SHARD * 25).map(|i| (i / 7) as u8).collect();
        tx.send_frame(&frame, F_IDR, 99, 42);
        let seal = Seal::new(&key).unwrap();
        let mut a = Assembler::sealed(Box::new(move |h: &Header, f: &mut Vec<u8>| {
            seal.open(&h.to_bytes(), std::mem::take(f))
                .map(|plain| *f = plain)
                .is_some()
        }));
        let (mut buf, mut got) = ([0u8; 2000], None);
        for i in 0..26 + 3 {
            let n = rx.recv(&mut buf).unwrap();
            if ![4, 5, 24].contains(&i) {
                let (h, data) = Header::parse(&buf[..n]).unwrap();
                got = a.push(&h, data).frame.or(got);
            }
        }
        assert_eq!(got.unwrap().data, frame);
        assert_eq!(a.repaired, 3);
    }

    #[test]
    fn a_frame_over_udp_reassembles_on_the_receiver() {
        let rx = UdpSocket::bind("127.0.0.1:0").unwrap();
        let to = rx.local_addr().unwrap();
        let mut tx = Tx::new(open_udp(Some(Ipv4Addr::LOCALHOST), to).unwrap(), KIND_VIDEO);
        // Bigger than one burst, so the pause between bursts is on the way too.
        let frame: Vec<u8> = (0..SHARD * 20 + 7).map(|i| (i * 7) as u8).collect();
        tx.send_frame(&frame, F_IDR, 99, 42);
        let mut a = Assembler::new();
        let mut buf = [0u8; 2000];
        let got = loop {
            let n = rx.recv(&mut buf).unwrap();
            let (h, data) = Header::parse(&buf[..n]).unwrap();
            if let Some(f) = a.push(&h, data).frame {
                break f;
            }
        };
        assert_eq!((got.seq, got.pts_us, got.idr, got.host), (0, 99, true, 42));
        assert_eq!(got.data, frame);
        assert_eq!((tx.frames, tx.bytes), (1, frame.len() as u64));
    }

    /// Over IPv6 the media goes from the address given (the control connection's), to the receiver's.
    #[test]
    fn media_over_ipv6_goes_from_the_control_connections_address() {
        let rx = UdpSocket::bind("[::1]:0").unwrap();
        let s = open_udp(
            Some("::1".parse::<std::net::Ipv6Addr>().unwrap()),
            rx.local_addr().unwrap(),
        )
        .unwrap();
        s.send(b"x").unwrap();
        let mut buf = [0u8; 8];
        let (_, from) = rx.recv_from(&mut buf).unwrap();
        assert_eq!(from.ip(), "::1".parse::<std::net::IpAddr>().unwrap());
        assert_eq!(from, s.local_addr().unwrap());
        // An IPv4 local address is no way to an IPv6 receiver: the system's choice then, in its family.
        assert!(open_udp(Some(Ipv4Addr::LOCALHOST), rx.local_addr().unwrap()).is_ok());
    }

    /// A sealed frame opens on the receiver with the session's key, as its MediaCrypt does (and luchd's test).
    #[test]
    fn a_sealed_frame_opens_with_the_key_and_not_without() {
        let key = [7u8; 16];
        let rx = UdpSocket::bind("127.0.0.1:0").unwrap();
        let to = rx.local_addr().unwrap();
        let mut tx = Tx::new(open_udp(Some(Ipv4Addr::LOCALHOST), to).unwrap(), KIND_VIDEO)
            .sealed(Some(&key));
        let frame: Vec<u8> = (0..SHARD * 2 + 11).map(|i| (i * 3) as u8).collect();
        tx.send_frame(&frame, F_IDR, 5, 1);
        let mut a = Assembler::new();
        let mut buf = [0u8; 2000];
        let (got, h) = loop {
            let n = rx.recv(&mut buf).unwrap();
            let (h, data) = Header::parse(&buf[..n]).unwrap();
            let hb = buf[..HEADER].try_into().unwrap();
            if let Some(f) = a.push(&h, data).frame {
                break (f, hb);
            }
        };
        assert_ne!(got.data, frame, "not in the clear");
        let mut aad: [u8; HEADER] = h;
        aad[1] &= !wire::F_PARITY;
        aad[2] = 0;
        aad[3] = 0;
        let mut nonce = [0u8; 12];
        nonce[0] = aad[0];
        nonce[4..8].copy_from_slice(&aad[8..12]);
        let open = ring::aead::LessSafeKey::new(
            ring::aead::UnboundKey::new(&ring::aead::AES_128_GCM, &key).unwrap(),
        );
        let mut data = got.data.clone();
        let plain = open
            .open_in_place(
                ring::aead::Nonce::assume_unique_for_key(nonce),
                ring::aead::Aad::from(aad),
                &mut data,
            )
            .unwrap();
        assert_eq!(plain, &frame[..]);
        let seal = Seal::new(&key).unwrap();
        assert_eq!(
            seal.open(&h, got.data.clone()).unwrap(),
            frame,
            "the receiver's own open"
        );
        let mut forged = got.data.clone();
        forged[3] ^= 1;
        assert!(seal.open(&h, forged).is_none());
        assert!(
            Seal::new(&[8u8; 16]).unwrap().open(&h, got.data).is_none(),
            "another session's key"
        );
    }

    /// In a group every shard carries D, sealed under it, and the first frame the new-timeline flag.
    #[test]
    fn a_group_frame_carries_its_delay_and_the_new_timeline() {
        let key = [9u8; 16];
        let rx = UdpSocket::bind("127.0.0.1:0").unwrap();
        let to = rx.local_addr().unwrap();
        let d = std::sync::Arc::new(std::sync::atomic::AtomicU16::new(1505));
        let mut tx = Tx::new(open_udp(Some(Ipv4Addr::LOCALHOST), to).unwrap(), KIND_VIDEO)
            .sealed(Some(&key))
            .in_group(d.clone());
        let frame = vec![5u8; SHARD + 3];
        tx.send_frame(&frame, F_IDR, 5, 1);
        d.store(2000, std::sync::atomic::Ordering::Relaxed);
        tx.send_frame(&frame, 0, 6, 1);
        let mut buf = [0u8; 2000];
        let mut seen = Vec::new();
        let mut a = Assembler::new();
        let seal = Seal::new(&key).unwrap();
        while seen.len() < 2 {
            let n = rx.recv(&mut buf).unwrap();
            let delay = u16::from_be_bytes([buf[22], buf[23]]);
            let (h, data) = Header::parse(&buf[..n]).unwrap();
            let hb: [u8; HEADER] = buf[..HEADER].try_into().unwrap();
            if let Some(f) = a.push(&h, data).frame {
                assert_eq!(seal.open(&hb, f.data).unwrap(), frame, "D is authenticated");
                seen.push((h.flags, delay));
            }
        }
        assert_eq!(seen[0], (F_IDR | crate::sync::F_TIMELINE, 1505));
        assert_eq!(seen[1], (0, 2000));
    }

    struct Whole(std::cell::RefCell<Vec<Vec<u8>>>);
    impl Datagram for Whole {
        fn send(&self, b: &[u8]) -> io::Result<usize> {
            self.0.borrow_mut().push(b.to_vec());
            Ok(b.len())
        }
        fn whole(&self) -> bool {
            true
        }
    }

    /// The web receiver's page reads one message per frame: the header, then `len` bytes of it.
    #[test]
    fn a_whole_frame_is_one_message() {
        let mut tx = Tx::new(Whole(Default::default()), KIND_VIDEO);
        let frame: Vec<u8> = (0..SHARD * 3 + 5).map(|i| i as u8).collect();
        tx.send_frame(&frame, F_IDR, 1234, 7);
        tx.send_frame(b"delta", 0, 1250, 7);
        let got = tx.out.0.borrow();
        assert_eq!(got.len(), 2);
        let (h, data) = Header::parse(&got[0]).unwrap();
        assert_eq!(
            (h.kind, h.flags, h.seq, h.pts_us),
            (KIND_VIDEO, F_IDR, 0, 1234)
        );
        assert_eq!(
            u32::from_be_bytes(got[0][16..20].try_into().unwrap()) as usize,
            frame.len()
        );
        assert_eq!(data, &frame[..]);
        assert_eq!(&got[1][HEADER..], b"delta");
        assert_eq!(Header::parse(&got[1]).unwrap().0.seq, 1);
    }

    struct List(std::cell::RefCell<Vec<Vec<u8>>>);
    impl Datagram for List {
        fn send(&self, b: &[u8]) -> io::Result<usize> {
            self.0.borrow_mut().push(b.to_vec());
            Ok(b.len())
        }
    }

    /// With copies, each sealed sound packet carries n−2 and n−4 as they went (header and sealed payload), flags
    /// bit5 authenticated with the frame; the codec config carries none, and each copy opens under its own header.
    #[test]
    fn sound_packets_carry_sealed_copies_of_earlier_frames() {
        use crate::red::{copies, FLAG};
        let key = [4u8; 16];
        let mut tx = Tx::new(List(Default::default()), wire::KIND_AUDIO)
            .sealed(Some(&key))
            .redundant(true, 5);
        tx.send_frame(&wire::opus_head(), wire::F_CONFIG, 0, 0);
        for k in 1..=6u8 {
            tx.send_frame(&[k; 80], 0, k as u64 * 5000, 50);
        }
        let got = tx.out.0.borrow();
        let seal = Seal::new(&key).unwrap();
        assert_eq!(got[0][1], wire::F_CONFIG, "no copies with the OpusHead");
        assert_eq!(got[0].len(), HEADER + 19 + TAG);
        let last = &got[6];
        let (h, _) = Header::parse(last).unwrap();
        assert_eq!((h.flags, h.seq, h.len as usize), (FLAG, 6, 80 + TAG));
        let hb: [u8; HEADER] = last[..HEADER].try_into().unwrap();
        let end = HEADER + h.len as usize;
        assert_eq!(seal.open(&hb, last[HEADER..end].to_vec()).unwrap(), [6; 80]);
        let found: Vec<_> = copies(last, end).collect();
        assert_eq!(found.len(), 2);
        for (c, seq) in found.iter().zip([4u32, 2]) {
            assert_eq!(
                [&c.header[..], c.payload].concat(),
                got[seq as usize][..HEADER + 80 + TAG],
                "the bytes sent the first time"
            );
            assert_eq!(
                seal.open(c.header, c.payload.to_vec()).unwrap(),
                [seq as u8; 80]
            );
        }
        assert_eq!(last.len(), end + 1 + 2 * (HEADER + 80 + TAG));
    }

    /// Raw PCM's 960 bytes leave no room for a copy (as in the Android app's vectors: the count is 0).
    #[test]
    fn frames_too_large_for_copies_carry_none() {
        let mut tx = Tx::new(List(Default::default()), wire::KIND_AUDIO).redundant(true, 5);
        for _ in 0..6 {
            tx.send_frame(&[1; 960], 0, 0, 0);
        }
        let got = tx.out.0.borrow();
        assert!(got
            .iter()
            .all(|p| p.len() == HEADER + 961 && p[1] == crate::red::FLAG && p[HEADER + 960] == 0));
    }

    struct Failing(std::cell::Cell<usize>);
    impl Datagram for Failing {
        fn send(&self, _: &[u8]) -> io::Result<usize> {
            self.0.set(self.0.get() + 1);
            Err(io::Error::other("no route"))
        }
    }

    #[test]
    fn a_failing_socket_does_not_stop_the_frame_and_sequence_moves_on() {
        let mut tx = Tx::new(Failing(Default::default()), KIND_VIDEO);
        tx.send_frame(&[0; SHARD * 3], 0, 0, 0);
        tx.send_frame(&[0; 10], 0, 0, 0);
        assert_eq!(tx.out.0.get(), 4, "every shard was tried");
        assert_eq!(tx.seq, 2);
        assert!(tx.warned);
    }
}
