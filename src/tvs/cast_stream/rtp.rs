//! Cast Streaming's RTP: an encrypted frame is cut into packets, each with the RTP header (version 2, the marker on
//! the last packet, payload type, sequence number, timestamp, SSRC) and Cast's own header: key frame and "reference
//! frame id follows" bits, the extension count, the frame id's low 8 bits, the packet id, the last packet id and the
//! referenced frame's low 8 bits. The first packet of a frame may carry the adaptive-latency extension, the new
//! playout delay in ms. Layout as in Open Screen's `rtp_defines.h` and `RtpPacketizer`.

/// The most an RTP packet may be: Ethernet's 1500 minus the IPv4 and UDP headers (Open Screen's choice too).
pub const MAX_PACKET: usize = 1500 - 20 - 8;
/// RTP header (12) and Cast header with the reference frame id (7).
const BASE_HEADER: usize = 12 + 7;
/// The adaptive-latency extension: its type and size (2 bytes), then the delay.
const LATENCY_EXTENSION: usize = 4;
/// Payload bytes per packet. Every packet but the last is this full, whether the first carries the extension or not,
/// so packet `n` always holds the bytes from `n * MAX_PAYLOAD` on.
pub const MAX_PAYLOAD: usize = MAX_PACKET - BASE_HEADER - LATENCY_EXTENSION;

const VERSION_2: u8 = 0x80;
const MARKER: u8 = 0x80;
const KEY_FRAME: u8 = 0x80;
const HAS_REFERENCE: u8 = 0x40;
#[cfg(test)]
const EXTENSION_COUNT: u8 = 0x3f;
const ADAPTIVE_LATENCY: u16 = 1;
/// The extension's 16 bits: 6 of type, 10 of size.
const SIZE_BITS: u16 = 10;
/// The most packets a frame may have (0xffff means "all of them" in a NACK).
pub const MAX_PACKETS: usize = 0xfffe;

/// A frame as it goes out: encrypted, with its ids.
pub struct Frame {
    pub id: u32,
    /// The frame it is decoded from; a key frame names itself.
    pub referenced: u32,
    pub key: bool,
    pub rtp_timestamp: u32,
    /// A new playout delay for the receiver from this frame on, in ms; 0 for none.
    pub new_delay_ms: u16,
    pub data: Vec<u8>,
}

impl Frame {
    /// How many packets it takes: at least one, even for no bytes at all.
    pub fn packets(&self) -> usize {
        self.data.len().div_ceil(MAX_PAYLOAD).max(1)
    }

    /// Packet `packet_id` of the frame with sequence number `seq`.
    pub fn packet(&self, packet_id: u16, payload_type: u8, ssrc: u32, seq: u16) -> Vec<u8> {
        let last = (self.packets() - 1) as u16;
        let latency = packet_id == 0 && self.new_delay_ms > 0;
        let start = (packet_id as usize * MAX_PAYLOAD).min(self.data.len());
        let chunk = &self.data[start..(start + MAX_PAYLOAD).min(self.data.len())];
        let mut p = Vec::with_capacity(BASE_HEADER + LATENCY_EXTENSION + chunk.len());
        p.push(VERSION_2);
        p.push(if packet_id == last { MARKER } else { 0 } | payload_type & 0x7f);
        p.extend_from_slice(&seq.to_be_bytes());
        p.extend_from_slice(&self.rtp_timestamp.to_be_bytes());
        p.extend_from_slice(&ssrc.to_be_bytes());
        p.push(if self.key { KEY_FRAME } else { 0 } | HAS_REFERENCE | latency as u8);
        p.push(self.id as u8);
        p.extend_from_slice(&packet_id.to_be_bytes());
        p.extend_from_slice(&last.to_be_bytes());
        p.push(self.referenced as u8);
        if latency {
            p.extend_from_slice(&(ADAPTIVE_LATENCY << SIZE_BITS | 2).to_be_bytes());
            p.extend_from_slice(&self.new_delay_ms.to_be_bytes());
        }
        p.extend_from_slice(chunk);
        p
    }
}

/// One packet as a receiver reads it (the fake receiver's).
#[cfg(test)]
#[derive(Debug, PartialEq)]
pub struct Packet<'a> {
    pub payload_type: u8,
    pub seq: u16,
    pub rtp_timestamp: u32,
    pub ssrc: u32,
    pub key: bool,
    /// Low 8 bits of the frame id and of the referenced frame's (the frame before when the packet does not say).
    pub frame: u8,
    pub referenced: u8,
    pub packet_id: u16,
    pub last_packet_id: u16,
    /// From the adaptive-latency extension; 0 when there is none.
    pub new_delay_ms: u16,
    pub payload: &'a [u8],
}

/// Reads a Cast RTP packet; None for anything else or a broken one (RTCP, a packet id past the last).
#[cfg(test)]
pub fn parse(b: &[u8]) -> Option<Packet<'_>> {
    if b.len() < BASE_HEADER - 1 || b[0] != VERSION_2 || (200..=207).contains(&b[1]) {
        return None;
    }
    let be16 = |i: usize| u16::from_be_bytes([b[i], b[i + 1]]);
    let be32 = |i: usize| u32::from_be_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]]);
    let flags = b[12];
    let frame = b[13];
    let (packet_id, last_packet_id) = (be16(14), be16(16));
    if packet_id > last_packet_id || last_packet_id as usize >= MAX_PACKETS {
        return None;
    }
    let mut at = 18;
    let referenced = if flags & HAS_REFERENCE != 0 {
        at += 1;
        *b.get(18)?
    } else if flags & KEY_FRAME != 0 {
        frame
    } else {
        frame.wrapping_sub(1)
    };
    let mut new_delay_ms = 0;
    for _ in 0..flags & EXTENSION_COUNT {
        let head = u16::from_be_bytes([*b.get(at)?, *b.get(at + 1)?]);
        let size = (head & ((1 << SIZE_BITS) - 1)) as usize;
        let data = b.get(at + 2..at + 2 + size)?;
        if head >> SIZE_BITS == ADAPTIVE_LATENCY && size == 2 {
            new_delay_ms = u16::from_be_bytes([data[0], data[1]]);
        }
        at += 2 + size;
    }
    Some(Packet {
        payload_type: b[1] & 0x7f,
        seq: be16(2),
        rtp_timestamp: be32(4),
        ssrc: be32(8),
        key: flags & KEY_FRAME != 0,
        frame,
        referenced,
        packet_id,
        last_packet_id,
        new_delay_ms,
        payload: b.get(at..)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Open Screen's `rtp_packet_parser_unittest.cc`, "ParsesPacketWithAdaptiveLatencyExtension": a key frame with
    /// its reference and a new playout delay of 270 ms. Our packetizer makes these very bytes, and reads them back.
    #[test]
    fn a_packet_is_laid_out_as_open_screen_tests_it() {
        #[rustfmt::skip]
        let want: [u8; 38] = [
            0b1000_0000, 96, 0xde, 0xad,
            2, 4, 6, 8,
            0, 0, 1, 1,
            0b1100_0001, 64, 0x0, 0x0, 0x0, 0xc, 64,
            4, 2, 1, 14,
            1, 3, 5, 7, 9, 11, 13, 15, 17, 19, 21, 23, 25, 27, 29,
        ];
        let p = parse(&want).unwrap();
        assert_eq!(
            (p.payload_type, p.seq, p.rtp_timestamp, p.ssrc),
            (96, 0xdead, 0x0204_0608, 0x101)
        );
        assert!(p.key);
        assert_eq!(
            (p.frame, p.referenced, p.packet_id, p.last_packet_id),
            (64, 64, 0, 12)
        );
        assert_eq!(p.new_delay_ms, 270);
        assert_eq!(p.payload, &want[23..]);
        let f = Frame {
            id: 0x140,
            referenced: 0x140,
            key: true,
            rtp_timestamp: 0x0204_0608,
            new_delay_ms: 270,
            data: want[23..].to_vec(),
        };
        // Open Screen's packet is the first of 13; ours is a frame of one: its last, with the marker.
        let mut got = f.packet(0, 96, 0x101, 0xdead);
        assert_eq!((got[1], &got[16..18]), (0x80 | 96, &[0, 0][..]));
        got[1] = 96;
        got[16..18].copy_from_slice(&[0, 0x0c]);
        assert_eq!(got[..], want[..]);
    }

    /// "ParsesPacketForNonKeyFrameWithoutReferenceFrameId": without the bit, the frame before is implied.
    #[test]
    fn a_packet_without_a_reference_means_the_frame_before() {
        #[rustfmt::skip]
        let b: [u8; 21] = [
            0b1000_0000, 96, 0xde, 0xad, 2, 4, 6, 8, 0, 0, 1, 1,
            0, 42, 0x0, 0xb, 0x0, 0xc, 1, 3, 5,
        ];
        let p = parse(&b).unwrap();
        assert!(!p.key);
        assert_eq!(
            (p.frame, p.referenced, p.packet_id, p.last_packet_id),
            (42, 41, 11, 12)
        );
        assert_eq!(p.payload, &[1, 3, 5]);
        let mut bad = b;
        bad[15] = 13; // packet 13 of a frame whose last is 12
        assert!(parse(&bad).is_none());
    }

    #[test]
    fn a_frame_is_cut_at_the_same_places_with_or_without_a_new_delay() {
        let data: Vec<u8> = (0..MAX_PAYLOAD * 2 + 10).map(|i| i as u8).collect();
        let f = Frame {
            id: 7,
            referenced: 6,
            key: false,
            rtp_timestamp: 1,
            new_delay_ms: 60,
            data: data.clone(),
        };
        assert_eq!(f.packets(), 3);
        let mut joined = Vec::new();
        for i in 0..3u16 {
            let raw = f.packet(i, 96, 9, 100 + i);
            assert!(raw.len() <= MAX_PACKET);
            let p = parse(&raw).unwrap();
            assert_eq!(p.new_delay_ms, if i == 0 { 60 } else { 0 });
            assert_eq!(
                raw[1] & 0x80 != 0,
                i == 2,
                "the marker is on the last packet"
            );
            joined.extend_from_slice(p.payload);
        }
        assert_eq!(joined, data);
        let empty = Frame { data: vec![], ..f };
        assert_eq!(empty.packets(), 1);
        assert_eq!(
            parse(&empty.packet(0, 96, 9, 1)).unwrap().payload,
            &[] as &[u8]
        );
    }
}
