//! Redundant sound (PROTOCOL.md 4, audio), as the Android app's AudioRed: each sound packet also carries earlier
//! frames again, exactly as they went out (their own header, their sealed payload), so a frame lost on the way is
//! still played from a later packet. With flags bit5 set, after the frame's `frame length` bytes come a u8 count, then
//! per copy its 24-byte header and its payload (that header's `frame length`). Copies are of frames n−2 and n−4 with
//! 5 ms frames, so that two lost in a row are repaired too, n−1 and n−2 with 10 ms ones, n−1 with longer ones: each
//! repair comes 10 to 20 ms after the frame. A copy that does not fit the datagram is left out (raw PCM never fits,
//! so it is sent without). Only to receivers whose welcome has `hw.audio_red`; older ones read the frame and never
//! look past it.
//!
//! Sealed copies are the bytes that went the first time: the same nonce over the same plaintext, nothing new for
//! anyone to learn.

use luch_proto::wire::{HEADER, KIND_AUDIO, SHARD};
use serde_json::Value;

pub const FLAG: u8 = 0x20;
/// The most of a datagram a packet with copies may take: the header and one shard.
pub const MAX_DATAGRAM: usize = HEADER + SHARD;
/// Frames further back than this are never copies.
pub const MAX_BACK: u32 = 8;

/// Which frames back are copied for frames of `frame_ms`.
pub fn distances(frame_ms: u32) -> &'static [u32] {
    match frame_ms {
        0..=5 => &[2, 4],
        6..=10 => &[1, 2],
        _ => &[1],
    }
}

/// Whether a receiver reads the copies: its welcome's `hw.audio_red`.
pub fn reads(welcome: &Value) -> bool {
    welcome["hw"]["audio_red"] == true
}

/// The sender's side: the last frames as they went out, to put into the packets after them.
pub struct Red {
    back: &'static [u32],
    sent: [(u32, Vec<u8>); MAX_BACK as usize + 1],
}

impl Red {
    pub fn new(frame_ms: u32) -> Self {
        Red {
            back: distances(frame_ms),
            sent: std::array::from_fn(|_| (0, Vec::new())),
        }
    }

    /// Appends the copies to `packet`, which is frame `seq` as it goes out (its header already has `FLAG`), and keeps
    /// the frame for later packets.
    pub fn append(&mut self, packet: &mut Vec<u8>, seq: u32) {
        let frame = packet.len();
        packet.push(0);
        let mut count = 0;
        for &d in self.back {
            let Some(c) = self.copy(seq, d) else { continue };
            if packet.len() + c.len() > MAX_DATAGRAM {
                continue;
            }
            packet.extend_from_slice(c);
            count += 1;
        }
        packet[frame] = count;
        let slot = &mut self.sent[seq as usize % self.sent.len()];
        slot.0 = seq;
        slot.1.clear();
        slot.1.extend_from_slice(&packet[..frame]);
    }

    fn copy(&self, seq: u32, back: u32) -> Option<&[u8]> {
        let want = seq.wrapping_sub(back);
        let (s, c) = &self.sent[want as usize % self.sent.len()];
        (*s == want && !c.is_empty()).then_some(&c[..])
    }
}

/// One copy found in a packet: its header, and its payload as sent (sealed, if the stream is).
pub struct Copy<'a> {
    pub header: &'a [u8; HEADER],
    pub payload: &'a [u8],
}

/// The copies in the datagram `d` whose own frame ends at `frame_end`. A trailer that does not add up is read up to
/// where it stops making sense.
pub fn copies(d: &[u8], frame_end: usize) -> impl Iterator<Item = Copy<'_>> {
    let count = d.get(frame_end).copied().unwrap_or(0);
    let mut at = frame_end + 1;
    let mut left = count;
    std::iter::from_fn(move || {
        if left == 0 || at + HEADER > d.len() {
            return None;
        }
        left -= 1;
        let header: &[u8; HEADER] = d[at..at + HEADER].try_into().unwrap();
        let len = u32::from_be_bytes(header[16..20].try_into().unwrap()) as usize;
        if header[0] != KIND_AUDIO || len == 0 || len > d.len() - at - HEADER {
            left = 0;
            return None;
        }
        let payload = &d[at + HEADER..at + HEADER + len];
        at += HEADER + len;
        Some(Copy { header, payload })
    })
}

#[cfg(test)]
mod tests {
    //! The vectors of the Android app's AudioRedTest, byte for byte.
    use super::*;

    fn frame(seq: u32, len: usize) -> Vec<u8> {
        let mut b = Vec::with_capacity(HEADER + len);
        b.extend_from_slice(&[KIND_AUDIO, FLAG, 0, 0, 0, 1, 0, 0]);
        b.extend_from_slice(&seq.to_be_bytes());
        b.extend_from_slice(&(seq.wrapping_mul(5000)).to_be_bytes());
        b.extend_from_slice(&(len as u32).to_be_bytes());
        b.extend_from_slice(&[0, 0, 0, 0]);
        b.extend((0..len).map(|i| (seq as usize + i) as u8));
        b
    }

    #[test]
    fn five_millisecond_frames_carry_the_two_and_four_before() {
        let mut red = Red::new(5);
        let mut last = Vec::new();
        for seq in 0..=10 {
            last = frame(seq, 96);
            red.append(&mut last, seq);
        }
        let mut seqs = Vec::new();
        for c in copies(&last, HEADER + 96) {
            let s = u32::from_be_bytes(c.header[8..12].try_into().unwrap());
            seqs.push(s);
            assert_eq!(c.payload.len(), 96);
            assert_eq!(c.header[..], frame(s, 96)[..HEADER]);
            assert_eq!(c.payload, &frame(s, 96)[HEADER..]);
        }
        assert_eq!(seqs, [8, 6]);
        assert_eq!(last.len(), HEADER + 96 + 1 + 2 * (HEADER + 96));
        // The whole datagram, as the Android sender makes it.
        let mut want = frame(10, 96);
        want.push(2);
        want.extend_from_slice(&frame(8, 96));
        want.extend_from_slice(&frame(6, 96));
        assert_eq!(last, want);
    }

    #[test]
    fn copies_that_do_not_fit_are_left_out_and_long_frames_carry_the_one_before() {
        assert_eq!(distances(20), [1]);
        assert_eq!(distances(10), [1, 2]);
        let mut red = Red::new(5);
        let mut last = Vec::new();
        for seq in 0..=4 {
            last = frame(seq, 960); // raw PCM: no room for a copy
            red.append(&mut last, seq);
        }
        assert_eq!(last.len(), HEADER + 960 + 1);
        assert_eq!(last[HEADER + 960], 0);
    }

    #[test]
    fn a_trailer_that_does_not_add_up_is_ignored() {
        let mut p = frame(9, 10);
        p.push(3); // three copies said, none there
        p.extend_from_slice(&[0; 5]);
        assert_eq!(copies(&p, HEADER + 10).count(), 0);
        // One that claims more than is there stops the reading; what came before it stands.
        let mut p = frame(9, 10);
        p.push(2);
        p.extend_from_slice(&frame(7, 10));
        let mut bad = frame(5, 10);
        bad[16..20].copy_from_slice(&100u32.to_be_bytes());
        p.extend_from_slice(&bad);
        assert_eq!(copies(&p, HEADER + 10).count(), 1);
    }

    #[test]
    fn the_first_frames_carry_what_there_is() {
        let mut red = Red::new(5);
        let mut p = frame(0, 50);
        red.append(&mut p, 0);
        assert_eq!(p[HEADER + 50], 0, "nothing before the first");
        let mut p = frame(1, 50);
        red.append(&mut p, 1);
        let mut p = frame(2, 50);
        red.append(&mut p, 2);
        assert_eq!(copies(&p, HEADER + 50).count(), 1, "only n−2 yet");
    }

    #[test]
    fn a_receiver_reads_copies_only_when_its_welcome_says_so() {
        assert!(reads(&serde_json::json!({"hw": {"audio_red": true}})));
        assert!(!reads(
            &serde_json::json!({"hw": {"audio": ["audio/opus"]}})
        ));
    }
}
