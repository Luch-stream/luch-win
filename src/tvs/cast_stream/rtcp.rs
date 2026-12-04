//! Cast Streaming's RTCP (Open Screen's `rtp_defines.h`, `compound_rtcp_parser.cc`). The sender sends Sender Reports,
//! which tie RTP timestamps to its clock (the receiver plays a frame at that time plus the playout delay); the receiver
//! answers with compound packets: a Receiver Report whose block says which of our reports it saw last and how long it
//! held it (the round trip), Cast feedback (the checkpoint: every frame up to it is complete; NACKs of packets or whole
//! frames still missing; CST2 ACKs of later frames; its playout delay) and Picture Loss Indications.
//!
//! Frame ids travel as their low 8 bits; `expand` brings them back next to the ids the sender knows.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

const VERSION_2: u8 = 0x80;
const SENDER_REPORT: u8 = 200;
const RECEIVER_REPORT: u8 = 201;
const PAYLOAD_SPECIFIC: u8 = 206;
const PICTURE_LOSS: u8 = 1;
const FEEDBACK: u8 = 15;
const CAST: &[u8; 4] = b"CAST";
const CST2: &[u8; 4] = b"CST2";
/// A NACK's packet id for "every packet of this frame".
pub const ALL_PACKETS: u16 = 0xffff;
const NTP_UNIX_OFFSET: u64 = 2_208_988_800;

/// A wall-clock time as a 64-bit NTP timestamp.
pub fn ntp(t: SystemTime) -> u64 {
    let d = t.duration_since(UNIX_EPOCH).unwrap_or_default();
    ((d.as_secs() + NTP_UNIX_OFFSET) << 32) | ((u64::from(d.subsec_nanos()) << 32) / 1_000_000_000)
}

/// The middle 32 bits of an NTP timestamp: how a Receiver Report names the Sender Report it saw last.
pub fn report_id(ntp: u64) -> u32 {
    (ntp >> 16) as u32
}

/// A Sender Report without report blocks.
pub fn sender_report(
    ssrc: u32,
    ntp: u64,
    rtp_timestamp: u32,
    packets: u32,
    octets: u32,
) -> [u8; 28] {
    let mut b = [0u8; 28];
    b[0] = VERSION_2;
    b[1] = SENDER_REPORT;
    b[2..4].copy_from_slice(&6u16.to_be_bytes()); // length in words, minus one
    b[4..8].copy_from_slice(&ssrc.to_be_bytes());
    b[8..16].copy_from_slice(&ntp.to_be_bytes());
    b[16..20].copy_from_slice(&rtp_timestamp.to_be_bytes());
    b[20..24].copy_from_slice(&packets.to_be_bytes());
    b[24..28].copy_from_slice(&octets.to_be_bytes());
    b
}

/// A NACK: packet `packet` of frame `frame` (low 8 bits) is missing, and so is `packet + 1 + n` for each bit `n` of
/// `more`; `packet` ALL_PACKETS means the whole frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Nack {
    pub frame: u8,
    pub packet: u16,
    pub more: u8,
}

impl Nack {
    /// The packet ids it names, in a frame whose last packet id is `last`.
    pub fn packets(self, last: u16) -> Vec<u16> {
        if self.packet == ALL_PACKETS {
            return (0..=last).collect();
        }
        std::iter::once(self.packet)
            .chain(
                (0..8u16)
                    .filter(|n| self.more & (1 << n) != 0)
                    .map(|n| self.packet + 1 + n),
            )
            .filter(|p| *p <= last)
            .collect()
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Item {
    /// A Receiver Report's block about stream `to`: our report it saw last and how long ago (1/65536 s).
    Report {
        to: u32,
        last_report: u32,
        since: u32,
    },
    PictureLoss {
        sender: u32,
    },
    Feedback {
        sender: u32,
        checkpoint: u8,
        delay_ms: u16,
        nacks: Vec<Nack>,
        /// Frames after the checkpoint already complete, as offsets from it (2 and up).
        acks: Vec<u32>,
    },
}

impl Item {
    /// Whether it is about our stream `ssrc`.
    pub fn for_stream(&self, ssrc: u32) -> bool {
        match self {
            Item::Report { to, .. } => *to == ssrc,
            Item::PictureLoss { sender } | Item::Feedback { sender, .. } => *sender == ssrc,
        }
    }
}

/// What a compound packet says; parts we do not use (extended reports, receiver logs) and broken ones are skipped.
pub fn parse(mut b: &[u8]) -> Vec<Item> {
    let mut out = Vec::new();
    while b.len() >= 4 && b[0] & 0xc0 == VERSION_2 {
        let size = (u16::from_be_bytes([b[2], b[3]]) as usize + 1) * 4;
        let Some(p) = b.get(..size) else { break };
        b = &b[size..];
        let be32 = |i: usize| {
            p.get(i..i + 4)
                .map(|x| u32::from_be_bytes([x[0], x[1], x[2], x[3]]))
        };
        match (p[1], p[0] & 0x1f) {
            (RECEIVER_REPORT, n) if n >= 1 => {
                if let (Some(to), Some(last_report), Some(since)) = (be32(8), be32(24), be32(28)) {
                    out.push(Item::Report {
                        to,
                        last_report,
                        since,
                    });
                }
            }
            (PAYLOAD_SPECIFIC, PICTURE_LOSS) => {
                if let Some(sender) = be32(8) {
                    out.push(Item::PictureLoss { sender });
                }
            }
            (PAYLOAD_SPECIFIC, FEEDBACK) if p.get(12..16) == Some(CAST) && p.len() >= 20 => {
                let count = p[17] as usize;
                let mut at = 20;
                let mut nacks = Vec::new();
                for _ in 0..count {
                    let Some(f) = p.get(at..at + 4) else { break };
                    nacks.push(Nack {
                        frame: f[0],
                        packet: u16::from_be_bytes([f[1], f[2]]),
                        more: f[3],
                    });
                    at += 4;
                }
                let mut acks = Vec::new();
                if p.get(at..at + 4) == Some(CST2) {
                    let n = p.get(at + 5).copied().unwrap_or(0) as usize;
                    for (i, byte) in p.get(at + 6..at + 6 + n).unwrap_or(&[]).iter().enumerate() {
                        acks.extend(
                            (0..8)
                                .filter(|bit| byte & (1 << bit) != 0)
                                .map(|bit| 2 + (i * 8 + bit) as u32),
                        );
                    }
                }
                out.push(Item::Feedback {
                    sender: be32(8).unwrap_or(0),
                    checkpoint: p[16],
                    delay_ms: u16::from_be_bytes([p[18], p[19]]),
                    nacks,
                    acks,
                });
            }
            _ => {}
        }
    }
    out
}

/// The full frame id with low bits `low` that is `newest` or the closest before it.
pub fn expand(low: u8, newest: i64) -> i64 {
    newest - i64::from((newest as u8).wrapping_sub(low))
}

/// The full frame id with low bits `low` that comes after `checkpoint` (a NACK's or an ACK's frame), within 255.
pub fn after(low: u8, checkpoint: i64) -> Option<i64> {
    match low.wrapping_sub(checkpoint as u8) {
        0 => None,
        n => Some(checkpoint + i64::from(n)),
    }
}

/// The round trip from a report sent at `sent` that the receiver held `since` (1/65536 s) before answering at `now`.
pub fn round_trip(sent: std::time::Instant, now: std::time::Instant, since: u32) -> Duration {
    let held = Duration::from_micros(u64::from(since) * 1_000_000 / 65_536);
    now.saturating_duration_since(sent)
        .saturating_sub(held)
        .max(Duration::from_micros(75))
}

// ---------- the receiver's side, for the fake receiver ----------

/// Cast feedback from `receiver` to stream `sender`, with ACKs of frames `checkpoint + 2 + n` for each `n` in `acks`.
#[cfg(test)]
pub fn feedback(
    receiver: u32,
    sender: u32,
    checkpoint: u8,
    delay_ms: u16,
    nacks: &[Nack],
    acks: &[u32],
) -> Vec<u8> {
    let mut b = vec![VERSION_2 | FEEDBACK, PAYLOAD_SPECIFIC, 0, 0];
    b.extend_from_slice(&receiver.to_be_bytes());
    b.extend_from_slice(&sender.to_be_bytes());
    b.extend_from_slice(CAST);
    b.push(checkpoint);
    b.push(nacks.len() as u8);
    b.extend_from_slice(&delay_ms.to_be_bytes());
    for n in nacks {
        b.push(n.frame);
        b.extend_from_slice(&n.packet.to_be_bytes());
        b.push(n.more);
    }
    if let Some(max) = acks.iter().max() {
        // Bit n is frame checkpoint + 2 + n.
        let mut bits = vec![0u8; ((*max as usize - 2) / 8 + 1).max(2)];
        // 2 bytes, then 4 at a time: the packet stays a whole number of words.
        while bits.len() > 2 && !(bits.len() - 2).is_multiple_of(4) {
            bits.push(0);
        }
        for n in acks.iter().map(|a| *a as usize - 2) {
            bits[n / 8] |= 1 << (n % 8);
        }
        b.extend_from_slice(CST2);
        b.push(0);
        b.push(bits.len() as u8);
        b.extend_from_slice(&bits);
    }
    let words = (b.len() / 4 - 1) as u16;
    b[2..4].copy_from_slice(&words.to_be_bytes());
    b
}

#[cfg(test)]
pub fn picture_loss(receiver: u32, sender: u32) -> Vec<u8> {
    let mut b = vec![VERSION_2 | PICTURE_LOSS, PAYLOAD_SPECIFIC, 0, 2];
    b.extend_from_slice(&receiver.to_be_bytes());
    b.extend_from_slice(&sender.to_be_bytes());
    b
}

/// A Receiver Report with one block: `last_report` seen `since` (1/65536 s) ago.
#[cfg(test)]
pub fn receiver_report(receiver: u32, to: u32, last_report: u32, since: u32) -> Vec<u8> {
    let mut b = vec![VERSION_2 | 1, RECEIVER_REPORT, 0, 7];
    b.extend_from_slice(&receiver.to_be_bytes());
    b.extend_from_slice(&to.to_be_bytes());
    b.extend_from_slice(&[0; 12]); // loss, highest sequence, jitter
    b.extend_from_slice(&last_report.to_be_bytes());
    b.extend_from_slice(&since.to_be_bytes());
    b
}

/// A Sender Report's SSRC, NTP time and RTP timestamp, for the fake receiver.
#[cfg(test)]
pub fn parse_sender_report(b: &[u8]) -> Option<(u32, u64, u32)> {
    if b.len() < 28 || b[0] & 0xc0 != VERSION_2 || b[1] != SENDER_REPORT {
        return None;
    }
    Some((
        u32::from_be_bytes(b[4..8].try_into().ok()?),
        u64::from_be_bytes(b[8..16].try_into().ok()?),
        u32::from_be_bytes(b[16..20].try_into().ok()?),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Open Screen's `compound_rtcp_parser_unittest.cc`, "ParsesFeedbackWithNacks" (receiver SSRC 2, sender 1).
    #[test]
    fn feedback_with_nacks_reads_as_open_screen_reads_it() {
        #[rustfmt::skip]
        let b: [u8; 48] = [
            0b1000_0000 | 15, 206, 0x00, 0x0b,
            0, 0, 0, 2, 0, 0, 0, 1,
            b'C', b'A', b'S', b'T', 0x0a, 0x07, 0x02, 0x28,
            0x0b, 0x00, 0x03, 0b0000_0000,
            0x0b, 0x00, 0x07, 0b1000_1101,
            0x0d, 0xff, 0xff, 0b0000_0000,
            0x0b, 0x00, 0x0b, 0b0000_0000,
            0x0c, 0xff, 0xff, 0b0000_0000,
            0x0d, 0x00, 0x01, 0b0000_0000,
            0x0e, 0x00, 0x00, 0b0100_0010,
        ];
        let items = parse(&b);
        assert_eq!(items.len(), 1);
        let Item::Feedback {
            sender,
            checkpoint,
            delay_ms,
            nacks,
            acks,
        } = &items[0]
        else {
            panic!()
        };
        assert_eq!((*sender, *checkpoint, *delay_ms), (1, 10, 552));
        assert!(acks.is_empty());
        assert!(items[0].for_stream(1) && !items[0].for_stream(2));
        assert_eq!(nacks.len(), 7);
        assert_eq!(nacks[1].packets(100), vec![7, 8, 10, 11, 15]);
        assert_eq!(nacks[2].packets(3), vec![0, 1, 2, 3]);
        assert_eq!(nacks[6].packets(100), vec![0, 2, 7]);
        assert_eq!(
            nacks[6].packets(2),
            vec![0, 2],
            "only packets the frame has"
        );
    }

    /// "ParsesFeedbackWithAcks": the CST2 bit vector, its first bit the checkpoint plus two.
    #[test]
    fn acks_read_as_open_screen_reads_them() {
        #[rustfmt::skip]
        let b: [u8; 36] = [
            0b1000_0000 | 15, 206, 0x00, 0x08,
            0, 0, 0, 2, 0, 0, 0, 1,
            b'C', b'A', b'S', b'T', 0x0a, 0x00, 0x01, 0x26,
            b'C', b'S', b'T', b'2', 0x99, 0x0a,
            0xff, 0xff, 0, 1, 0, 0, 0, 0, 0, 0x80,
        ];
        let Item::Feedback { acks, delay_ms, .. } = &parse(&b)[0] else {
            panic!()
        };
        assert_eq!(*delay_ms, 294);
        let frames: Vec<u32> = acks.iter().map(|a| 10 + a).collect();
        let mut want: Vec<u32> = (12..=27).collect();
        want.extend([36, 91]);
        assert_eq!(frames, want);
        // What the fake receiver builds reads back the same.
        let built = feedback(2, 1, 10, 294, &[], acks);
        assert_eq!(built.len() % 4, 0);
        let Item::Feedback { acks: again, .. } = &parse(&built)[0] else {
            panic!()
        };
        assert_eq!(again, acks);
    }

    /// "ParsesPictureLossIndicatorMessage", and a Receiver Report's block.
    #[test]
    fn picture_loss_and_reports() {
        let pli = [0b1000_0001, 206, 0, 2, 0, 0, 0, 2, 0, 0, 0, 1];
        assert_eq!(parse(&pli), vec![Item::PictureLoss { sender: 1 }]);
        assert_eq!(picture_loss(2, 1), pli);
        let mut both = receiver_report(2, 1, 0x1234_5678, 65_536);
        both.extend_from_slice(&pli);
        assert_eq!(
            parse(&both),
            vec![
                Item::Report {
                    to: 1,
                    last_report: 0x1234_5678,
                    since: 65_536
                },
                Item::PictureLoss { sender: 1 }
            ]
        );
        let sr = sender_report(7, 0x0102_0304_0506_0708, 99, 3, 4);
        assert_eq!(
            parse_sender_report(&sr),
            Some((7, 0x0102_0304_0506_0708, 99))
        );
        assert_eq!(report_id(0x0102_0304_0506_0708), 0x0304_0506);
        assert!(parse(&[0xde, 0xad]).is_empty());
    }

    #[test]
    fn frame_ids_come_back_from_their_low_bits() {
        assert_eq!(expand(10, 42), 10);
        assert_eq!(expand(0x0a, 0x22a), 0x20a);
        assert_eq!(expand(0xff, 0x100), 0xff);
        assert_eq!(expand(0x00, 0x100), 0x100);
        assert_eq!(after(0x0b, 0x20a), Some(0x20b));
        assert_eq!(after(0x01, 0x2ff), Some(0x301));
        assert_eq!(after(0x0a, 0x20a), None);
    }
}
