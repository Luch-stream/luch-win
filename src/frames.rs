//! The captured sound cut into the frames that are sent (5 ms), each stamped with the capture time of its first
//! sample. The times follow the capture's own: each buffer from the device carries the QPC time of its first sample,
//! and the frames are anchored to it again buffer by buffer, so that their pts stay on the picture's clock however
//! far the sound card's crystal is from it. What does not follow on is mended here, never sent as a jump in the
//! wave:
//!
//! - **A gap** (the device said it lost samples, or the next buffer starts later than the last ended, as when real
//!   sound comes after the silence filled in while the device was idle): what came fades out, silence fills the gap,
//!   what comes fades in; the stream goes on with no hole in its times. A gap longer than `MAX_FILL_US` (the PC
//!   asleep) starts the times afresh instead.
//! - **An overlap** (a buffer that starts before the last ended, as when the silence filler ran on into real sound):
//!   what was already sent is not sent again; the rest fades in.
//!
//! So the frames' pts never overlap or run backwards, and each frame follows the last by its own length unless the
//! sound stopped for longer than `MAX_FILL_US`.

/// 48 kHz, as everything here.
const RATE: f64 = 48_000.0;
/// 3 ms fades.
const FADE: usize = 144;
/// How far a buffer's time may stray from where the last one ended and still follow on (the QPC's own jitter is a
/// few µs).
const TOLERANCE_US: f64 = 1_000.0;
/// A gap up to this long is filled with silence; a longer one starts the times afresh.
const MAX_FILL_US: f64 = 200_000.0;

/// What the framer mended, for the log.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Mended {
    /// Gaps filled with silence, and longer ones the times started afresh after.
    pub gaps: u32,
    pub restarts: u32,
    /// Buffers that began before the last one ended.
    pub overlaps: u32,
    /// Buffers the device marked as following lost samples.
    pub discontinuities: u32,
}

pub struct Framer {
    channels: usize,
    /// Samples per channel in a frame.
    step: usize,
    pending: Vec<f32>,
    /// The capture time of `pending`'s first sample, µs; None before the first buffer.
    start: Option<f64>,
    /// Samples per channel still to fade in.
    fade_in: usize,
    pub mended: Mended,
}

impl Framer {
    pub fn new(channels: usize, frame_ms: u32) -> Self {
        Framer {
            channels,
            step: (RATE as usize) * frame_ms as usize / 1000,
            pending: Vec::new(),
            start: None,
            fade_in: 0,
            mended: Mended::default(),
        }
    }

    /// One buffer from the device: interleaved samples, the capture time of the first (µs), and whether the device
    /// marked it as following lost samples (AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY). `emit` gets every whole frame
    /// with its pts.
    pub fn push(
        &mut self,
        pcm: &[f32],
        at_us: u64,
        discontinuity: bool,
        emit: &mut dyn FnMut(&[f32], u64),
    ) {
        let ch = self.channels;
        let at = at_us as f64;
        let mut pcm = pcm;
        match self.start {
            None => self.start = Some(at),
            Some(start) => {
                let end = start + (self.pending.len() / ch) as f64 * 1e6 / RATE;
                let d = at - end;
                if discontinuity {
                    self.mended.discontinuities += 1;
                }
                if d > MAX_FILL_US {
                    // Too long to fill: what came ends faded out, and the times start again here.
                    self.mended.restarts += 1;
                    self.fade_out();
                    if !self.pending.is_empty() {
                        self.pending.resize(self.step * ch, 0.0);
                        self.flush(emit);
                    }
                    self.pending.clear();
                    self.start = Some(at);
                    self.fade_in = FADE;
                } else if d > TOLERANCE_US || discontinuity {
                    // Samples missing: faded out, silence for them, faded in.
                    self.mended.gaps += u32::from(d > TOLERANCE_US);
                    self.fade_out();
                    let missing = (d.max(0.0) * RATE / 1e6).round() as usize;
                    self.pending.resize(self.pending.len() + missing * ch, 0.0);
                    self.fade_in = FADE;
                } else if d < -TOLERANCE_US {
                    // Already sent up to `end`: only what is new goes on, faded in.
                    self.mended.overlaps += 1;
                    let covered = ((-d) * RATE / 1e6).round() as usize;
                    if covered * ch >= pcm.len() {
                        return;
                    }
                    pcm = &pcm[covered * ch..];
                    self.fade_in = FADE;
                } else {
                    // Follows on: anchored to this buffer's time, the card's clock against the QPC's.
                    self.start = Some(start + d);
                }
            }
        }
        let from = self.pending.len();
        self.pending.extend_from_slice(pcm);
        while self.fade_in > 0 && self.pending.len() > from {
            let i = FADE - self.fade_in;
            let at = from + i * ch;
            if at >= self.pending.len() {
                break;
            }
            let g = 0.5 - 0.5 * (std::f32::consts::PI * i as f32 / FADE as f32).cos();
            self.pending[at..at + ch].iter_mut().for_each(|s| *s *= g);
            self.fade_in -= 1;
        }
        self.flush(emit);
    }

    /// Every whole frame out.
    fn flush(&mut self, emit: &mut dyn FnMut(&[f32], u64)) {
        let n = self.step * self.channels;
        let mut start = self.start.unwrap_or(0.0);
        let mut done = 0;
        while self.pending.len() - done >= n {
            emit(&self.pending[done..done + n], start.round().max(0.0) as u64);
            done += n;
            start += self.step as f64 * 1e6 / RATE;
        }
        self.pending.drain(..done);
        self.start = Some(start);
    }

    /// What is waiting fades out to its end (only that much can be: the frames before it are sent).
    fn fade_out(&mut self) {
        let ch = self.channels;
        let n = (self.pending.len() / ch).min(FADE);
        let first = self.pending.len() / ch - n;
        for i in 0..n {
            let g = 0.5 + 0.5 * (std::f32::consts::PI * (i + 1) as f32 / n as f32).cos();
            let at = (first + i) * ch;
            self.pending[at..at + ch].iter_mut().for_each(|s| *s *= g);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Frames out of a series of buffers: (pts, samples).
    fn run(buffers: &[(Vec<f32>, u64, bool)]) -> (Vec<(u64, Vec<f32>)>, Mended) {
        let mut f = Framer::new(2, 5);
        let mut out = Vec::new();
        for (pcm, at, d) in buffers {
            f.push(pcm, *at, *d, &mut |fr, pts| out.push((pts, fr.to_vec())));
        }
        (out, f.mended)
    }

    fn level(v: f32, frames: usize) -> Vec<f32> {
        vec![v; frames * 2]
    }

    fn steps(frames: &[(u64, Vec<f32>)]) -> Vec<i64> {
        frames
            .windows(2)
            .map(|w| w[1].0 as i64 - w[0].0 as i64)
            .collect()
    }

    /// 10 ms buffers from a card 200 ppm slow against the QPC: 5 ms frames whose pts are the QPC times of their
    /// first samples, not a count of samples (which would be 20 ms off after 100 s).
    #[test]
    fn the_pts_follow_the_capture_clock_not_the_sample_count() {
        let card = 48_000.0 * (1.0 - 200e-6);
        let buffers: Vec<_> = (0..10_000u64)
            .map(|k| {
                let at = 1_000_000.0 + (k * 480) as f64 * 1e6 / card;
                // A few µs of jitter on the QPC readings.
                (level(0.1, 480), at as u64 + k % 7, false)
            })
            .collect();
        let (frames, mended) = run(&buffers);
        assert_eq!(mended, Mended::default());
        assert_eq!(frames.len(), 20_000);
        let last = frames.last().unwrap().0 as f64;
        let truth = 1_000_000.0 + (19_999 * 240) as f64 * 1e6 / card;
        assert!((last - truth).abs() < 20.0, "{last} vs {truth}");
        assert!(
            steps(&frames).iter().all(|s| (s - 5001).abs() <= 8),
            "{:?}",
            &steps(&frames)[..8]
        );
    }

    /// A buffer marked after lost samples, 7 ms later than the last ended: faded out, silence for the 7 ms, faded
    /// in; the times go on without a hole.
    #[test]
    fn a_discontinuity_is_filled_with_silence_between_fades() {
        let (frames, mended) = run(&[
            (level(0.5, 600), 1_000_000, false),
            (level(0.5, 480), 1_000_000 + 12_500 + 7_000, true),
        ]);
        assert_eq!((mended.gaps, mended.discontinuities), (1, 1));
        assert_eq!(steps(&frames), vec![5000; frames.len() - 1]);
        let all: Vec<f32> = frames
            .iter()
            .flat_map(|f| f.1.iter().step_by(2).copied())
            .collect();
        // 600 + 336 silent + 480 samples: no step anywhere larger than a fade's.
        let big = all
            .windows(2)
            .map(|w| (w[1] - w[0]).abs())
            .fold(0.0, f32::max);
        assert!(big < 0.5 * 0.03, "{big}");
        assert_eq!(all[600 + 100], 0.0, "the gap is silent");
        assert_eq!(
            all.len(),
            1200,
            "five whole frames: 1416 samples, the rest waits"
        );
    }

    /// Silence filled in by the clock ran 3 ms into the real sound: those 3 ms are not sent twice.
    #[test]
    fn an_overlap_is_not_sent_twice() {
        let (frames, mended) = run(&[
            (level(0.0, 480), 1_000_000, false),
            (level(0.3, 480), 1_000_000 + 10_000 - 3_000, false),
        ]);
        assert_eq!(mended.overlaps, 1);
        assert_eq!(steps(&frames), vec![5000; frames.len() - 1]);
        let all: Vec<f32> = frames
            .iter()
            .flat_map(|f| f.1.iter().step_by(2).copied())
            .collect();
        assert_eq!(
            all.len(),
            480 + 240,
            "480 + (480 − 144) samples: three whole frames"
        );
        assert_eq!(all[479], 0.0);
        assert!(
            all[480] < 0.01 && (all[480 + 200] - 0.3).abs() < 1e-6,
            "faded in"
        );
    }

    /// Asleep for a second: the times start again after it, the sound before ends faded out.
    #[test]
    fn a_long_gap_starts_the_times_afresh() {
        let (frames, mended) = run(&[
            (level(0.5, 360), 1_000_000, false),
            (level(0.5, 480), 2_000_000, false),
        ]);
        assert_eq!(mended.restarts, 1);
        let pts: Vec<u64> = frames.iter().map(|f| f.0).collect();
        assert_eq!(pts, vec![1_000_000, 1_005_000, 2_000_000, 2_005_000]);
        assert_eq!(
            *frames[1].1.last().unwrap(),
            0.0,
            "padded with silence after its fade"
        );
        assert!(frames[2].1[0] < 0.01);
    }
}
