//! Raw PCM sound in (PROTOCOL.md 4: `audio/pcm`, 16-bit little-endian, interleaved), as float samples for the
//! speakers. PCM has no concealment of its own: a frame that never came would cut the wave to silence and back, two
//! clicks. So the last sample heard fades out over a few milliseconds in its place, and the next frame fades in.

/// The fades' length: 3 ms at 48 kHz, as the sync rules' (PROTOCOL.md 4k).
const FADE: usize = 144;

pub struct PcmIn {
    channels: usize,
    /// Samples per channel in a frame, the length of a frame that never came.
    frame: usize,
    /// The last sample of each channel, where a fade out starts.
    last: [f32; 2],
    /// Silent now (a frame lost, or nothing yet): the next frame fades in.
    quiet: bool,
    buf: Vec<f32>,
}

impl PcmIn {
    pub fn new(channels: u16, frame_ms: u32) -> Self {
        PcmIn {
            channels: channels.clamp(1, 2) as usize,
            frame: (48 * frame_ms.clamp(1, 60)) as usize,
            last: [0.0; 2],
            quiet: true,
            buf: Vec::new(),
        }
    }

    /// One frame as interleaved float samples, in `out`; None: one that never came, a fade to silence in its place.
    pub fn frame(&mut self, p: Option<&[u8]>, out: &mut Vec<f32>) {
        out.clear();
        let ch = self.channels;
        match p {
            Some(p) => {
                out.extend(
                    p.chunks_exact(2 * ch)
                        .flat_map(|s| s.chunks_exact(2))
                        .map(|b| i16::from_le_bytes([b[0], b[1]]) as f32 / 32768.0),
                );
                let n = out.len() / ch;
                if self.quiet {
                    for i in 0..n.min(FADE) {
                        let g = 0.5 - 0.5 * (std::f32::consts::PI * i as f32 / FADE as f32).cos();
                        out[i * ch..(i + 1) * ch].iter_mut().for_each(|s| *s *= g);
                    }
                }
                if n > 0 {
                    self.last[..ch].copy_from_slice(&out[(n - 1) * ch..n * ch]);
                    self.quiet = false;
                }
            }
            None => {
                out.resize(self.frame * ch, 0.0);
                if !self.quiet {
                    for i in 0..self.frame.min(FADE) {
                        let t = (i + 1) as f32 / FADE as f32;
                        let g = 0.5 + 0.5 * (std::f32::consts::PI * t).cos();
                        for c in 0..ch {
                            out[i * ch + c] = self.last[c] * g;
                        }
                    }
                }
                self.last = [0.0; 2];
                self.quiet = true;
            }
        }
    }
}

impl super::playout::Codec for PcmIn {
    fn decode(&mut self, p: Option<&[u8]>, out: &mut Vec<f32>) {
        let mut buf = std::mem::take(&mut self.buf);
        self.frame(p, &mut buf);
        super::playout::stereo(&buf, self.channels, out);
        self.buf = buf;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame_of(v: i16, samples: usize) -> Vec<u8> {
        (0..samples).flat_map(|_| v.to_le_bytes()).collect()
    }

    /// The largest step between neighbouring samples of one channel: a click is a large one.
    fn largest_step(a: &[f32], ch: usize) -> f32 {
        (ch..a.len())
            .map(|i| (a[i] - a[i - ch]).abs())
            .fold(0.0, f32::max)
    }

    #[test]
    fn frames_are_read_as_s16le() {
        let mut p = PcmIn::new(2, 5);
        let mut out = Vec::new();
        p.frame(Some(&frame_of(0, 480)), &mut out);
        assert_eq!(out.len(), 480, "960 bytes: 240 stereo samples");
        let mut out = Vec::new();
        p.frame(Some(&frame_of(16384, 480)), &mut out);
        assert_eq!(out[0], 0.5, "no fade once playing");
        assert_eq!(out[479], 0.5);
        p.frame(Some(&[0x00, 0x80, 0xff, 0x7f, 0x01]), &mut out);
        assert_eq!(out, [-1.0, 32767.0 / 32768.0], "a stray byte is left out");
    }

    #[test]
    fn a_lost_frame_fades_out_and_the_next_fades_in() {
        let mut p = PcmIn::new(2, 5);
        let (mut a, mut b, mut c) = (Vec::new(), Vec::new(), Vec::new());
        p.frame(Some(&frame_of(24000, 480)), &mut a);
        p.frame(None, &mut b);
        p.frame(Some(&frame_of(24000, 480)), &mut c);
        assert_eq!(
            b.len(),
            480,
            "the lost frame's own length: the timing stays"
        );
        let all: Vec<f32> = a.iter().chain(&b).chain(&c).copied().collect();
        let level = 24000.0 / 32768.0;
        // A cut to silence would step by the whole level; the fades step by about level·π/(2·144).
        assert!(
            largest_step(&all, 2) < level * 0.02,
            "{}",
            largest_step(&all, 2)
        );
        assert!(b[0] > level * 0.99 && b[2 * FADE - 1] == 0.0 && *b.last().unwrap() == 0.0);
        assert_eq!(c[0], 0.0);
        assert!((c[2 * FADE] - level).abs() < 1e-6);
    }

    #[test]
    fn several_lost_frames_are_silence_after_one_fade() {
        let mut p = PcmIn::new(2, 5);
        let mut out = Vec::new();
        p.frame(Some(&frame_of(8000, 480)), &mut out);
        p.frame(None, &mut out);
        p.frame(None, &mut out);
        assert!(out.iter().all(|s| *s == 0.0));
        assert_eq!(out.len(), 480);
    }

    #[test]
    fn mono_is_read_as_one_channel() {
        let mut p = PcmIn::new(1, 5);
        let mut out = Vec::new();
        p.frame(None, &mut out);
        assert_eq!(out.len(), 240);
        p.frame(Some(&frame_of(16384, 240)), &mut out);
        assert_eq!((out.len(), out[0], out[239]), (240, 0.0, 0.5));
    }
}
