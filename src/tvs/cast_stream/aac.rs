//! AAC-LC for a TV with Cast that takes no Opus: the capture's PCM (5 ms frames, 48 kHz stereo, 16-bit) goes through
//! the system's AAC encoder (Media Foundation's here; luchd uses FFmpeg's) in frames of 1024 samples, each with an
//! ADTS header. Raw AAC crashed real receivers (castctl); ADTS carries the profile, rate and channels in every frame.
//!
//! AAC costs latency Opus does not: a frame is 21.3 ms of sound, and the encoder looks one frame ahead, so a
//! frame leaves about 43 ms after its first sample was captured. Its timing is still its capture's, so the TV plays
//! it in step with the picture; with a playout delay under about 50 ms the sound may come too late to play.

use std::{
    collections::VecDeque,
    sync::OnceLock,
    time::{Duration, Instant},
};

/// An AAC-LC encoder of 48 kHz stereo 16-bit PCM: Media Foundation's on Windows (win/aac.rs), where luchd links
/// FFmpeg's. It takes whole frames of `frame()` samples and gives the raw frames (no ADTS) it has made, each with
/// the number of its first sample, which may lie before the first one given (the encoder's priming).
pub trait Codec: Send {
    fn frame(&self) -> usize;
    /// One frame of interleaved samples, `sample` the number of its first.
    fn send(&mut self, pcm: &[i16], sample: i64) -> Result<(), String>;
    /// The next frame out, if one is ready.
    fn receive(&mut self) -> Option<(Vec<u8>, i64)>;
}

/// How an encoder is made on this system; none: no AAC is offered (`available`).
pub type Make = fn() -> Result<Box<dyn Codec>, String>;

static MAKE: OnceLock<Make> = OnceLock::new();

/// Sets the AAC encoder (once; Windows at start).
pub fn set_codec(make: Make) {
    let _ = MAKE.set(make);
}

pub const MIME: &str = "audio/aac";
pub const RATE: u32 = 48_000;
pub const CHANNELS: u32 = 2;
pub const BPS: u32 = 128_000;
/// ADTS's sampling frequency index of 48 kHz.
const RATE_INDEX: u8 = 3;

/// Whether this system has an AAC encoder to offer AAC with (Windows: Media Foundation's, set at start).
pub fn available() -> bool {
    // The tests offer AAC with the fake codec, as luchd's tests have FFmpeg's.
    #[cfg(test)]
    let _ = MAKE.set(|| Ok(Box::new(Fake::default())));
    MAKE.get().is_some()
}

/// The 7-byte ADTS header (MPEG-4, no CRC, AAC-LC, 48 kHz, stereo) of a raw frame of `len` bytes.
pub fn adts(len: usize) -> [u8; 7] {
    let full = (len + 7) as u32;
    let profile = 1u8; // object type 2 (LC) minus 1
    [
        0xff,
        0xf1, // sync, MPEG-4, layer 0, no CRC
        profile << 6 | RATE_INDEX << 2 | (CHANNELS as u8 >> 2),
        ((CHANNELS as u8 & 3) << 6) | (full >> 11) as u8,
        (full >> 3) as u8,
        ((full & 7) << 5) as u8 | 0x1f, // buffer fullness 0x7ff: variable rate
        0xfc,                           // ... and one raw data block
    ]
}

/// A frame of PCM waiting for its turn: where it starts in samples, its pts and capture time.
struct Chunk {
    sample: i64,
    pts_us: u64,
    captured: Instant,
}

pub struct Encoder {
    codec: Box<dyn Codec>,
    frame: usize,
    pcm: Vec<i16>,
    /// Samples handed to the encoder so far, and the timing of the frames among them still in it.
    samples: i64,
    chunks: VecDeque<Chunk>,
    /// A sample's number with its pts and capture time: the timing of those after it.
    anchor: Option<(i64, u64, Instant)>,
}

impl Encoder {
    pub fn new() -> Result<Self, String> {
        let make = MAKE.get().ok_or("no AAC encoder here")?;
        Ok(Self::with(make()?))
    }

    pub fn with(codec: Box<dyn Codec>) -> Self {
        Encoder {
            frame: codec.frame(),
            codec,
            pcm: Vec::new(),
            samples: 0,
            chunks: VecDeque::new(),
            anchor: None,
        }
    }

    /// PCM (16-bit little-endian, interleaved stereo) with the pts and capture time of its first sample; the ADTS
    /// frames that came out, each with the pts and capture time of its own first sample.
    pub fn push(
        &mut self,
        pcm: &[u8],
        pts_us: u64,
        captured: Instant,
    ) -> Vec<(Vec<u8>, u64, Instant)> {
        if self.pcm.is_empty() || self.anchor.is_none() {
            // Timed from here on by the sample count, so frames are exactly 1024 samples apart.
            self.anchor = Some((self.samples, pts_us, captured));
        }
        self.pcm.extend(
            pcm.as_chunks::<2>()
                .0
                .iter()
                .map(|b| i16::from_le_bytes(*b)),
        );
        let mut out = Vec::new();
        let per = self.frame * CHANNELS as usize;
        while self.pcm.len() >= per {
            let (first, pts, at) = self.anchor.unwrap();
            let since =
                Duration::from_micros(((self.samples - first) as u64 * 1_000_000) / RATE as u64);
            let sent = self.codec.send(&self.pcm[..per], self.samples);
            if sent.is_ok() {
                self.chunks.push_back(Chunk {
                    sample: self.samples,
                    pts_us: pts + since.as_micros() as u64,
                    captured: at + since,
                });
            }
            self.samples += self.frame as i64;
            self.pcm.drain(..per);
            self.receive(&mut out);
        }
        out
    }

    fn receive(&mut self, out: &mut Vec<(Vec<u8>, u64, Instant)>) {
        while let Some((raw, pts)) = self.codec.receive() {
            while self.chunks.len() > 1 && self.chunks[1].sample <= pts {
                self.chunks.pop_front();
            }
            let Some(c) = self.chunks.front() else {
                continue;
            };
            // The encoder's first frame starts before the first sample (its priming): timed back from it.
            let off = (pts - c.sample) * 1_000_000 / RATE as i64;
            let shift = Duration::from_micros(off.unsigned_abs());
            let (pts_us, captured) = if off >= 0 {
                (c.pts_us + off as u64, c.captured + shift)
            } else {
                (
                    c.pts_us.saturating_sub(shift.as_micros() as u64),
                    c.captured.checked_sub(shift).unwrap_or(c.captured),
                )
            };
            let mut f = adts(raw.len()).to_vec();
            f.extend_from_slice(&raw);
            out.push((f, pts_us, captured));
        }
    }
}

/// A stand-in for an AAC encoder in the tests: as Media Foundation's and FFmpeg's, frames of 1024 samples, the first
/// primed 1024 samples before the first one given, and one frame held back (its look-ahead). Each frame's bytes are
/// its number and a sum of its samples, so a frame cut wrong shows.
#[cfg(test)]
#[derive(Default)]
pub struct Fake {
    held: VecDeque<(Vec<u8>, i64)>,
    sum: i64,
}

#[cfg(test)]
impl Codec for Fake {
    fn frame(&self) -> usize {
        1024
    }
    fn send(&mut self, pcm: &[i16], sample: i64) -> Result<(), String> {
        if self.held.is_empty() && sample == 0 {
            self.held.push_back((vec![0xaa; 8], -1024));
        }
        self.sum = pcm.iter().map(|s| *s as i64).sum();
        let mut b = (sample / 1024).to_le_bytes().to_vec();
        b.extend_from_slice(&self.sum.to_le_bytes());
        b.resize(200, 0x5a);
        self.held.push_back((b, sample));
        Ok(())
    }
    fn receive(&mut self) -> Option<(Vec<u8>, i64)> {
        (self.held.len() > 1)
            .then(|| self.held.pop_front())
            .flatten()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The header as ISO/IEC 14496-3 lays it out, read back field by field.
    #[test]
    fn an_adts_header_says_lc_48_khz_stereo_and_the_length() {
        let h = adts(371);
        let bits = u64::from_be_bytes([0, h[0], h[1], h[2], h[3], h[4], h[5], h[6]]);
        let field = |from: u32, n: u32| (bits >> (56 - from - n)) & ((1 << n) - 1);
        assert_eq!(field(0, 12), 0xfff, "sync");
        assert_eq!(field(12, 1), 0, "MPEG-4");
        assert_eq!(field(15, 1), 1, "no CRC");
        assert_eq!(field(16, 2), 1, "AAC-LC");
        assert_eq!(field(18, 4), 3, "48 kHz");
        assert_eq!(field(23, 3), 2, "stereo");
        assert_eq!(field(30, 13), 378, "the frame's length with its header");
        assert_eq!(field(43, 11), 0x7ff);
        assert_eq!(field(54, 2), 0, "one raw data block");
    }

    /// 5 ms PCM frames come out as ADTS frames of 1024 samples, timed from the capture.
    #[test]
    fn pcm_in_5_ms_frames_comes_out_as_adts_frames() {
        let mut e = Encoder::with(Box::new(Fake::default()));
        let t0 = Instant::now();
        let mut got = Vec::new();
        for i in 0..200u64 {
            // A 440 Hz tone, so the encoder has something to say.
            let pcm: Vec<u8> = (0..240)
                .flat_map(|n| {
                    let s = ((((i * 240 + n) as f64) * 440.0 * std::f64::consts::TAU / 48_000.0)
                        .sin()
                        * 8000.0) as i16;
                    [s.to_le_bytes(), s.to_le_bytes()].concat()
                })
                .collect();
            got.extend(e.push(
                &pcm,
                1_000_000 + i * 5000,
                t0 + Duration::from_millis(i * 5),
            ));
        }
        // 1 s of sound is 46.9 frames; the encoder keeps one or two.
        assert!((44..=47).contains(&got.len()), "{}", got.len());
        for (f, _, _) in &got {
            assert_eq!(&f[..2], &[0xff, 0xf1]);
            let len = ((f[3] as usize & 3) << 11) | (f[4] as usize) << 3 | (f[5] as usize >> 5);
            assert_eq!(len, f.len());
        }
        // Each frame 1024 samples (21.333 ms) after the one before; the first one primed before the first sample.
        for w in got.windows(2) {
            let d = w[1].1 - w[0].1;
            assert!((21_333..=21_334).contains(&d), "{d}");
        }
        assert!(
            got[1].1 >= 1_000_000 && got[0].1 < 1_000_000,
            "{} {}",
            got[0].1,
            got[1].1
        );
    }
}
