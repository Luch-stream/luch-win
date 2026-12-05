//! The UDP side of an AirPlay audio session, as RAOP has it and AirPlay 2's "realtime" stream (type 96) kept it
//! (pyatv `raop/packets.py`, `stream_client.py`; OwnTone `rtp_common.c`, `airplay.c`; shairport-sync `rtp.c`):
//!
//! - **audio** to the device's data port: RTP, payload type 0x60 (0xe0 on the first: marker), a sequence number, the
//!   RTP time (one tick per sample), the SSRC, then 352 frames of 16-bit big-endian stereo PCM at 44.1 kHz. AirPlay 2
//!   seals the payload: ChaCha20-Poly1305 with the stream key `shk` sent in SETUP, bytes 4..12 of the header (time and
//!   SSRC) as the AAD, the nonce's last 8 bytes appended after the tag: a 64-bit count of the session's packets in
//!   little endian (the 16-bit sequence number would come back after 65536 packets, under nine minutes, and a nonce
//!   must never repeat under one key; the receiver reads it from the tail, and a resent packet is the same bytes).
//! - **sync** (0xd4) from our control port to the device's, once a second (0x90 on the first): "the frame with RTP
//!   time `a` plays at NTP time `t`", and the newest RTP time. That is what puts the sound at a moment of our choosing.
//! - **timing** (0xd2 asked by the device, 0xd3 answered): NTP-style exchanges on our timing port, from which the
//!   device learns our clock.
//! - **resend** (0xd5 asked on our control port, 0xd6 answered with the old packet inside).

use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use super::hap;

pub const RATE: u32 = 44_100;
pub const FRAMES: usize = 352;
pub const FRAME_BYTES: usize = 4;
pub const PAYLOAD: usize = FRAMES * FRAME_BYTES;

/// NTP seconds from 1900 to 1970.
const NTP_UNIX: u64 = 0x83aa_7e80;

/// Our clock as the devices see it: NTP time, moving with the monotonic clock from where the wall clock was at
/// start (a wall clock step later does not jump it).
#[derive(Clone, Copy, Debug)]
pub struct Clock {
    start: Instant,
    start_ntp: u64,
}

impl Default for Clock {
    fn default() -> Self {
        Clock::new()
    }
}

impl Clock {
    pub fn new() -> Clock {
        let since = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        Clock {
            start: Instant::now(),
            start_ntp: ntp_of(since.as_secs() + NTP_UNIX, since.subsec_nanos()),
        }
    }

    /// The NTP time of `t` (64 bits: seconds, then a fraction of 2^32).
    pub fn at(&self, t: Instant) -> u64 {
        let d = t.saturating_duration_since(self.start);
        let back = self.start.saturating_duration_since(t);
        self.start_ntp
            .wrapping_add(dur_ntp(d))
            .wrapping_sub(dur_ntp(back))
    }

    pub fn now(&self) -> u64 {
        self.at(Instant::now())
    }
}

fn ntp_of(secs: u64, nanos: u32) -> u64 {
    (secs << 32) | (((nanos as u64) << 32) / 1_000_000_000)
}

fn dur_ntp(d: Duration) -> u64 {
    ntp_of(d.as_secs(), d.subsec_nanos())
}

/// The 12-byte RTP header of an audio packet.
pub fn header(first: bool, seq: u16, rtptime: u32, ssrc: u32) -> [u8; 12] {
    let mut h = [0u8; 12];
    h[0] = 0x80;
    h[1] = if first { 0xe0 } else { 0x60 };
    h[2..4].copy_from_slice(&seq.to_be_bytes());
    h[4..8].copy_from_slice(&rtptime.to_be_bytes());
    h[8..12].copy_from_slice(&ssrc.to_be_bytes());
    h
}

/// An audio packet: the header, then the payload, sealed with `key` (AirPlay 2) or not (RAOP). `n` is the packet's
/// number in the session, the nonce: never the same twice under one key.
pub fn audio(header: &[u8; 12], pcm: &[u8], key: Option<&[u8; 32]>, n: u64) -> Vec<u8> {
    let mut p = header.to_vec();
    match key {
        Some(k) => {
            let nonce = n.to_le_bytes();
            p.extend_from_slice(&hap::seal(k, nonce, &header[4..12], pcm));
            p.extend_from_slice(&nonce);
        }
        None => p.extend_from_slice(pcm),
    }
    p
}

#[cfg(test)]
/// What a device does with a sealed packet: its PCM, if the key and the header are right.
pub fn open_audio(packet: &[u8], key: &[u8; 32]) -> Result<Vec<u8>, String> {
    if packet.len() < 12 + 16 + 8 {
        return Err("a packet too short".into());
    }
    let (rest, nonce) = packet.split_at(packet.len() - 8);
    hap::open(key, nonce.try_into().unwrap(), &packet[4..12], &rest[12..])
}

/// A sync packet: frame `rtp_at` plays at NTP time `ntp`; `rtp_head` is the newest frame sent.
pub fn sync(first: bool, rtp_at: u32, ntp: u64, rtp_head: u32) -> [u8; 20] {
    let mut p = [0u8; 20];
    p[0] = if first { 0x90 } else { 0x80 };
    p[1] = 0xd4;
    // 0x0007 as iTunes sends it (shairport-sync: the receiver adds 11025 frames for it), OwnTone too.
    p[2..4].copy_from_slice(&7u16.to_be_bytes());
    p[4..8].copy_from_slice(&rtp_at.to_be_bytes());
    p[8..16].copy_from_slice(&ntp.to_be_bytes());
    p[16..20].copy_from_slice(&rtp_head.to_be_bytes());
    p
}

/// The answer to a device's timing request: its send time back, our receive and send times.
pub fn timing_reply(req: &[u8], received: u64, now: u64) -> Option<[u8; 32]> {
    if req.len() != 32 || req[0] != 0x80 || req[1] & 0x7f != 0x52 {
        return None;
    }
    let mut r = [0u8; 32];
    r[0] = 0x80;
    r[1] = 0xd3;
    r[2..4].copy_from_slice(&req[2..4]);
    r[8..16].copy_from_slice(&req[24..32]);
    r[16..24].copy_from_slice(&received.to_be_bytes());
    r[24..32].copy_from_slice(&now.to_be_bytes());
    Some(r)
}

/// A resend request: the first lost sequence number and how many.
pub fn resend_asked(p: &[u8]) -> Option<(u16, u16)> {
    (p.len() >= 8 && p[1] & 0x7f == 0x55).then(|| {
        (
            u16::from_be_bytes([p[4], p[5]]),
            u16::from_be_bytes([p[6], p[7]]),
        )
    })
}

/// The answer to it: the old packet behind its own small header.
pub fn resent(original: &[u8]) -> Vec<u8> {
    let mut p = vec![0x80, 0xd6, original[2], original[3]];
    p.extend_from_slice(original);
    p
}

/// When each captured frame was heard, from the times chunks arrive: the earliest arrival seen lately less the frames
/// before it. A chunk arrives a little after its sound was captured, more or less late each time; the earliest is the
/// truest, and following it over a few seconds lets the sound card's clock drift from ours without the times
/// drifting with it.
pub struct Heard {
    window: std::collections::VecDeque<(Instant, f64)>,
    keep: Duration,
    /// The times given are exact (a group's pts on our clock), not arrivals: the newest is the one to follow, and a
    /// jump in them (a gap in the capture) is followed at once.
    pub exact: bool,
}

impl Default for Heard {
    fn default() -> Self {
        Heard {
            window: std::collections::VecDeque::new(),
            keep: Duration::from_secs(3),
            exact: false,
        }
    }
}

impl Heard {
    /// A chunk whose first frame is frame `n` of the stream arrived at `at`.
    pub fn arrived(&mut self, n: u64, at: Instant) {
        let start = n as f64 / RATE as f64;
        if self.exact {
            self.window.clear();
        }
        self.window.push_back((at, start));
        while self
            .window
            .front()
            .is_some_and(|(t, _)| at.saturating_duration_since(*t) > self.keep)
        {
            self.window.pop_front();
        }
    }

    /// When frame `n` was heard, by this computer's clock.
    pub fn when(&self, n: u64) -> Option<Instant> {
        // The base (the moment of frame 0) each arrival implies; the earliest is the one to trust.
        let base = self.window.iter().map(|(t, s)| (*t, *s)).min_by(|a, b| {
            let ka = a.0.checked_sub(Duration::from_secs_f64(a.1));
            let kb = b.0.checked_sub(Duration::from_secs_f64(b.1));
            ka.cmp(&kb)
        })?;
        let frame = n as f64 / RATE as f64;
        Some(if frame >= base.1 {
            base.0 + Duration::from_secs_f64(frame - base.1)
        } else {
            base.0 - Duration::from_secs_f64(base.1 - frame)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ntp_times_move_with_the_monotonic_clock() {
        let c = Clock::new();
        let t = Instant::now();
        let a = c.at(t);
        let b = c.at(t + Duration::from_millis(1500));
        assert!((b - a).abs_diff((3u64 << 32) / 2) <= 1);
        // 1970 + more than 56 years: the seconds count from 1900.
        assert!(a >> 32 > NTP_UNIX + 56 * 365 * 86400);
        assert!((c.at(t) - c.at(t - Duration::from_secs(2))).abs_diff(2u64 << 32) <= 1);
    }

    /// The bytes of pyatv's `AudioPacketHeader.encode(0x80, 0xE0, seq, rtptime, ssrc)` and `SyncPacket.encode(0x90,
    /// 0xD4, 0x0007, ...)`.
    #[test]
    fn packets_have_the_references_layout() {
        assert_eq!(
            header(true, 0x1234, 0xdeadbeef, 7),
            [0x80, 0xe0, 0x12, 0x34, 0xde, 0xad, 0xbe, 0xef, 0, 0, 0, 7]
        );
        assert_eq!(header(false, 1, 2, 3)[1], 0x60);
        let s = sync(true, 1000, 0x0102030405060708, 23050);
        assert_eq!(
            s,
            [0x90, 0xd4, 0, 7, 0, 0, 0x03, 0xe8, 1, 2, 3, 4, 5, 6, 7, 8, 0, 0, 0x5a, 0x0a]
        );
    }

    #[test]
    fn a_sealed_packet_opens_with_the_key_only_with_its_header() {
        let key = [5u8; 32];
        let h = header(false, 513, 44100, 99);
        let pcm = vec![0x11; PAYLOAD];
        let p = audio(&h, &pcm, Some(&key), 513);
        assert_eq!(p.len(), 12 + PAYLOAD + 16 + 8);
        assert_eq!(&p[p.len() - 8..], &[1, 2, 0, 0, 0, 0, 0, 0]); // 513, little endian
        assert_eq!(open_audio(&p, &key).unwrap(), pcm);
        let mut moved = p.clone();
        moved[7] ^= 1; // another time: the AAD no longer matches
        assert!(open_audio(&moved, &key).is_err());
        assert_eq!(audio(&h, &pcm, None, 513)[12..], pcm[..]);
    }

    #[test]
    fn the_nonce_does_not_come_back_when_the_sequence_number_wraps() {
        let key = [5u8; 32];
        let pcm = vec![0x11; PAYLOAD];
        // Packet 5 and packet 65541 of one session carry the same 16-bit sequence number.
        let a = audio(&header(false, 5, 0, 99), &pcm, Some(&key), 5);
        let b = audio(&header(false, 5, 0, 99), &pcm, Some(&key), 5 + 65_536);
        assert_ne!(a[a.len() - 8..], b[b.len() - 8..]);
        assert_eq!(&b[b.len() - 8..], &(5u64 + 65_536).to_le_bytes());
        assert_ne!(a, b);
        assert_eq!(open_audio(&b, &key).unwrap(), pcm);
    }

    #[test]
    fn timing_and_resend() {
        let mut req = [0u8; 32];
        req[0] = 0x80;
        req[1] = 0xd2;
        req[2..4].copy_from_slice(&[0, 7]);
        req[24..32].copy_from_slice(&[9; 8]);
        let r = timing_reply(&req, 0x10, 0x20).unwrap();
        assert_eq!(&r[..4], &[0x80, 0xd3, 0, 7]);
        assert_eq!(&r[8..16], &[9; 8]);
        assert_eq!(&r[16..24], &0x10u64.to_be_bytes());
        assert_eq!(&r[24..32], &0x20u64.to_be_bytes());
        assert!(timing_reply(&req[..31], 0, 0).is_none());
        assert_eq!(
            resend_asked(&[0x80, 0xd5, 0, 1, 0x01, 0x00, 0, 3]),
            Some((256, 3))
        );
        let orig = audio(&header(false, 300, 1, 2), &[0; 8], None, 0);
        assert_eq!(&resent(&orig)[..4], &[0x80, 0xd6, 0x01, 0x2c]);
    }

    #[test]
    fn heard_follows_the_earliest_arrivals() {
        let t0 = Instant::now();
        let mut h = Heard::default();
        // Chunks of 352 frames arriving 0-4 ms late, the first exactly on time.
        for (i, late_us) in [0u64, 3000, 1000, 4000, 2000].iter().enumerate() {
            let n = i as u64 * 352;
            let at = t0
                + Duration::from_secs_f64(n as f64 / RATE as f64)
                + Duration::from_micros(*late_us);
            h.arrived(n, at);
        }
        let w = h.when(44100).unwrap();
        let d = w.duration_since(t0).as_secs_f64();
        assert!((d - 1.0).abs() < 1e-6, "{d}");
    }
}
