//! This PC's own speakers in step with a group (PROTOCOL.md 4k), with nothing installed (docs/design.md, section
//! 6a): every app's session on the default output is turned down by ATTENUATION, so far that nothing comes out of
//! the speakers, and each app's sound is taken by process loopback, which is captured after the session's volume,
//! in float, so that multiplying it back by GAIN gives the sound as it was to the last bit. Luch plays that itself,
//! at the group's pts + D, as a receiver would; the TVs get the same sound.
//!
//! The parts here are pure and tested on any system: which blocks were still heard as they played (`live`), the
//! mixer of the apps' captures onto one timeline, the delay line and its cursor (the receivers' rules: a jump beyond
//! 20 ms, else a frame skipped or repeated in a thousand), the calibration's sweeps put into it, and the journal of
//! what was turned down, so that a crash leaves nothing turned down for long (win/speakers.rs).

use std::collections::{HashMap, VecDeque};

pub const RATE: u32 = 48_000;
pub const CHANNELS: usize = 2;

/// How far each app's session is turned down while the PC plays in step: −140 dB, below the last bit of any output
/// (a 16-bit one ends at −96 dB, a 24-bit one's own noise at about −110 dB).
pub const ATTENUATION: f32 = 1e-7;
pub const GAIN: f32 = 1.0 / ATTENUATION;
/// A block of an app turned down that is louder than this played before it was turned down (or the app turned
/// itself up): it was heard on the speakers as it played, and goes to the TVs as it is. A turned-down app's sound is
/// at most ATTENUATION × its full scale; 8× leaves room for a float app's +18 dB.
pub const LIVE_ABOVE: f32 = 8.0 * ATTENUATION;

/// Frames on the timeline: QPC time in 100 ns to the frame at 48 kHz, and back.
pub fn frame_of(t_100ns: u64) -> u64 {
    (t_100ns as u128 * RATE as u128 / 10_000_000) as u64
}

pub fn time_of(frame: u64) -> u64 {
    (frame as u128 * 10_000_000 / RATE as u128) as u64
}

/// Whether a block of one app's capture played as it was (not turned down when it played).
pub fn live(block: &[f32]) -> bool {
    block.iter().any(|x| x.abs() > LIVE_ABOVE)
}

// ---------- the mixer ----------

/// One app's capture as the mixer follows it.
struct Source {
    /// The frame its next packet should start at.
    next: u64,
    /// The newest frame it has delivered up to, and when it last delivered (frame of now).
    seen: u64,
}

/// The apps' captures onto one timeline: what the TVs get (each block as it was heard: turned-down blocks multiplied
/// back, live ones as they are) and what Luch plays here (the turned-down blocks only: the live ones were heard).
/// A time is handed on once every app capturing has delivered past it, or once it is `MAX_WAIT` old.
pub struct Mixer {
    sources: HashMap<u32, Source>,
    /// The first frame not yet handed on.
    out: u64,
    tv: VecDeque<f32>,
    here: VecDeque<f32>,
}

/// A packet within this many frames of where its capture left off continues it (time stamps jitter by a sample).
const SNAP: u64 = 48;
/// A capture silent this long does not hold the others back.
const IDLE: u64 = RATE as u64 * 30 / 1000;
/// Nothing waits longer than this for a capture (the engine's period is 10 ms, a packet arrives within 20).
pub const MAX_WAIT: u64 = RATE as u64 * 40 / 1000;
/// Handed on at most up to this close to now.
const MIN_WAIT: u64 = RATE as u64 * 5 / 1000;

impl Mixer {
    /// Starts handing on from `now` (a frame) less MAX_WAIT.
    pub fn new(now: u64) -> Mixer {
        Mixer {
            sources: HashMap::new(),
            out: now.saturating_sub(MAX_WAIT),
            tv: VecDeque::new(),
            here: VecDeque::new(),
        }
    }

    pub fn remove(&mut self, src: u32) {
        self.sources.remove(&src);
    }

    /// One packet of app capture `src` (interleaved stereo), its first frame at `at`.
    pub fn push(&mut self, src: u32, at: u64, pcm: &[f32], now: u64) {
        let frames = (pcm.len() / CHANNELS) as u64;
        let s = self.sources.entry(src).or_insert(Source {
            next: at,
            seen: now,
        });
        let at = if at.abs_diff(s.next) <= SNAP {
            s.next
        } else {
            at
        };
        s.next = at + frames;
        s.seen = now;
        let gain = if live(pcm) { 1.0 } else { GAIN };
        let here = gain != 1.0;
        // Only what is not handed on yet; the queues grow to hold it.
        let skip = self.out.saturating_sub(at).min(frames);
        let start = (at + skip - self.out) as usize * CHANNELS;
        let end = start + (frames - skip) as usize * CHANNELS;
        if self.tv.len() < end {
            self.tv.resize(end, 0.0);
            self.here.resize(end, 0.0);
        }
        for (i, x) in pcm[skip as usize * CHANNELS..].iter().enumerate() {
            self.tv[start + i] += x * gain;
            if here {
                self.here[start + i] += x * gain;
            }
        }
    }

    /// Up to where the captures allow at `now`: (first frame, for the TVs, for here), each clamped to full scale.
    /// Silence where no app played.
    pub fn pull(&mut self, now: u64) -> Option<(u64, Vec<f32>, Vec<f32>)> {
        let waiting = self
            .sources
            .values()
            .filter(|s| now.saturating_sub(s.seen) < IDLE)
            .map(|s| s.next)
            .min();
        let until = waiting
            .unwrap_or(now.saturating_sub(MIN_WAIT))
            .clamp(now.saturating_sub(MAX_WAIT), now.saturating_sub(MIN_WAIT));
        if until <= self.out {
            return None;
        }
        let n = (until - self.out) as usize * CHANNELS;
        if self.tv.len() < n {
            self.tv.resize(n, 0.0);
            self.here.resize(n, 0.0);
        }
        let clamp = |x: f32| x.clamp(-1.0, 1.0);
        let tv = self.tv.drain(..n).map(clamp).collect();
        let here = self.here.drain(..n).map(clamp).collect();
        let at = self.out;
        self.out = until;
        Some((at, tv, here))
    }
}

// ---------- the delay line ----------

/// What Luch plays here, by frame of capture time, kept for D and a little more.
pub struct DelayLine {
    first: u64,
    frames: VecDeque<[f32; 2]>,
    cap: usize,
}

impl DelayLine {
    /// Holds at most `seconds`.
    pub fn new(seconds: u32) -> DelayLine {
        DelayLine {
            first: 0,
            frames: VecDeque::new(),
            cap: (RATE * seconds) as usize,
        }
    }

    /// The frame after the newest held.
    pub fn end(&self) -> u64 {
        self.first + self.frames.len() as u64
    }

    /// Frames from `at` on (interleaved stereo); a gap is silence, a gap of more than a second starts afresh.
    pub fn push(&mut self, at: u64, pcm: &[f32]) {
        if self.frames.is_empty()
            || at > self.end() + RATE as u64
            || at + RATE as u64 * 10 < self.first
        {
            self.frames.clear();
            self.first = at;
        }
        while self.end() < at {
            self.frames.push_back([0.0; 2]);
        }
        for i in 0..pcm.len() / 2 {
            let (k, f) = (at + i as u64, [pcm[2 * i], pcm[2 * i + 1]]);
            if k < self.first {
                continue;
            }
            let j = (k - self.first) as usize;
            if j < self.frames.len() {
                self.frames[j] = f;
            } else {
                self.frames.push_back(f);
            }
        }
        while self.frames.len() > self.cap {
            self.frames.pop_front();
            self.first += 1;
        }
    }

    pub fn get(&self, k: u64) -> [f32; 2] {
        if k < self.first {
            return [0.0; 2];
        }
        self.frames
            .get((k - self.first) as usize)
            .copied()
            .unwrap_or([0.0; 2])
    }
}

/// Beyond this error the cursor jumps (with a 3 ms fade in); within it, below 1 ms, nothing; else one frame in a
/// thousand is skipped or repeated: the receivers' rules (PROTOCOL.md 4k). For the first half second it jumps beyond
/// 1 ms: the output's position only starts to move once the device plays, so the first reckonings are off by its
/// buffer, and a 0.1 % slew would take seconds to work that off.
pub const JUMP: i64 = RATE as i64 * 20 / 1000;
const SETTLE: u64 = RATE as u64 / 2;
const NUDGE: i64 = RATE as i64 / 1000;
const NUDGE_EVERY: u32 = 1000;
const FADE: u32 = RATE * 3 / 1000;

/// Where the player reads the delay line.
#[derive(Default)]
pub struct Cursor {
    pub pos: u64,
    started: bool,
    since: u32,
    fade: u32,
    pub jumps: u32,
    /// Frames read so far.
    read: u64,
}

impl Cursor {
    /// `n` frames into `out` (interleaved stereo), the first meant to be the line's frame `want`; `each(k, source)`
    /// sees which source frame output frame k took (the calibration's sweeps go in there).
    pub fn read(
        &mut self,
        line: &DelayLine,
        want: u64,
        n: usize,
        out: &mut [f32],
        mut each: impl FnMut(usize, u64, &mut [f32; 2]),
    ) {
        let err = self.pos as i64 - want as i64;
        let jump = if self.read < SETTLE { NUDGE } else { JUMP };
        if !self.started || err.abs() > jump {
            if self.started {
                self.jumps += 1;
            }
            self.started = true;
            self.pos = want;
            self.fade = FADE;
            self.since = 0;
        }
        for k in 0..n {
            let err = self.pos as i64 - (want + k as u64) as i64;
            self.since += 1;
            if err.abs() > NUDGE && self.since >= NUDGE_EVERY {
                self.since = 0;
                if err < 0 {
                    self.pos += 1;
                } else {
                    self.pos -= 1;
                }
            }
            let mut f = line.get(self.pos);
            each(k, self.pos, &mut f);
            if self.fade > 0 {
                let g = 1.0 - self.fade as f32 / FADE as f32;
                f = [f[0] * g, f[1] * g];
                self.fade -= 1;
            }
            out[2 * k] = f[0];
            out[2 * k + 1] = f[1];
            self.pos += 1;
        }
        self.read += n as u64;
    }
}

// ---------- the calibration's sweeps, played here ----------

/// A `probe` (PROTOCOL.md 4k) as Luch plays it here: each sweep replaces the sound at its frame of capture time,
/// crossfaded over the sweep's own fades, and is heard as that sound would be.
pub struct Sweeps {
    pub id: String,
    /// Each sweep's first frame, on the line's timeline.
    pub starts: Vec<u64>,
    sweep: Vec<f32>,
    env: Vec<f32>,
    /// When each sweep's first frame is played (µs on the caller's clock), once written.
    pub played: Vec<Option<i64>>,
}

impl Sweeps {
    pub fn new(id: &str, starts: Vec<u64>, f0: f64, f1: f64, ms: f64, gain: f64) -> Sweeps {
        let sweep = crate::calibrate::sweep(RATE, f0, f1, ms, gain);
        let n = sweep.len();
        let fade = (RATE * 5 / 1000) as usize;
        let env = (0..n)
            .map(|i| {
                let pi = std::f32::consts::PI;
                if i < fade {
                    0.5 - 0.5 * (pi * i as f32 / fade as f32).cos()
                } else if i >= n - fade {
                    0.5 - 0.5 * (pi * (n - 1 - i) as f32 / fade as f32).cos()
                } else {
                    1.0
                }
            })
            .collect();
        Sweeps {
            id: id.to_string(),
            played: vec![None; starts.len()],
            starts,
            sweep,
            env,
        }
    }

    /// One sweep's frames.
    pub fn frames(&self) -> u64 {
        self.sweep.len() as u64
    }

    /// Source frame `k`, about to be played at `at_us`: a sweep's sample instead of the sound, when one is due.
    pub fn apply(&mut self, k: u64, at_us: i64, f: &mut [f32; 2]) {
        for (i, &s) in self.starts.iter().enumerate() {
            if k < s || k >= s + self.frames() {
                continue;
            }
            let j = (k - s) as usize;
            if self.played[i].is_none() {
                self.played[i] = Some(at_us - (j as f64 * 1e6 / RATE as f64).round() as i64);
            }
            let (e, v) = (self.env[j], self.sweep[j]);
            *f = [f[0] * (1.0 - e) + v, f[1] * (1.0 - e) + v];
        }
    }

    /// Every sweep written.
    pub fn done(&self) -> bool {
        self.played.iter().all(Option::is_some)
    }
}

// ---------- the journal ----------

/// One app session turned down: its session identifier (Windows keeps each app's volume under it, across its runs),
/// the volume it had, and the one Luch set.
#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    pub id: String,
    pub original: f32,
    pub set: f32,
}

/// Written before each session is turned down and rewritten as each is put back: what is in it after a crash is put
/// back by the next start (or the guard, win/speakers.rs). A line per session: original, a tab, set, a tab, id.
pub fn journal_text(entries: &[Entry]) -> String {
    entries
        .iter()
        .map(|e| format!("{:e}\t{:e}\t{}\n", e.original, e.set, e.id))
        .collect()
}

pub fn parse_journal(text: &str) -> Vec<Entry> {
    text.lines()
        .filter_map(|l| {
            let mut p = l.splitn(3, '\t');
            let original: f32 = p.next()?.parse().ok()?;
            let set: f32 = p.next()?.parse().ok()?;
            let id = p.next()?.to_string();
            (!id.is_empty() && (0.0..=1.0).contains(&original)).then_some(Entry {
                id,
                original,
                set,
            })
        })
        .collect()
}

/// Whether a session's volume is still the one Luch set (else the person or the app moved it since: left alone).
pub fn still_ours(current: f32, set: f32) -> bool {
    (current - set).abs() <= set.abs() * 0.01 + 1e-12
}

/// The volume Luch sets for a session at `volume`.
pub fn turned_down(volume: f32) -> f32 {
    volume * ATTENUATION
}

/// D, the offset and the player's own latency: the frame of capture time the player should take next when the frame
/// it writes next is played at `play_100ns`. D = 0 (no group yet, or as soon as possible) is the newest held less
/// `margin` frames.
pub fn wanted(play_100ns: u64, d_ms: f64, offset_ms: f64, newest: u64, margin: u64) -> u64 {
    if d_ms <= 0.0 {
        return newest.saturating_sub(margin);
    }
    let back = ((d_ms + offset_ms).max(0.0) * 10_000.0) as u64;
    frame_of(play_100ns.saturating_sub(back))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tone(n: usize, amp: f32) -> Vec<f32> {
        (0..n)
            .flat_map(|i| {
                let v = amp * (i as f32 * 0.13).sin();
                [v, v]
            })
            .collect()
    }

    #[test]
    fn a_turned_down_block_is_multiplied_back_and_a_live_one_kept() {
        let mut m = Mixer::new(10_000);
        let quiet = tone(480, 0.5 * ATTENUATION);
        let loud = tone(480, 0.5);
        m.push(1, 9_520, &quiet, 10_000);
        m.push(2, 9_520, &loud, 10_000);
        let (at, tv, here) = m.pull(10_480).unwrap();
        assert_eq!(at, 10_000 - MAX_WAIT);
        // The first 480 frames are before both packets: silence.
        assert!(tv[..2 * 480].iter().all(|x| *x == 0.0));
        let i = 2 * (9_520 - at as usize) + 20;
        let (q, l) = (quiet[20] * GAIN, loud[20]);
        assert!((tv[i] - (q + l)).abs() < 1e-5, "{} vs {}", tv[i], q + l);
        assert!((here[i] - q).abs() < 1e-5, "here only the turned-down app");
    }

    #[test]
    fn the_mixer_waits_for_every_capture_but_not_for_a_silent_one() {
        let mut m = Mixer::new(48_000);
        let start = 48_000 - MAX_WAIT;
        m.push(1, start, &tone(960, 1e-8), 48_000);
        m.push(2, start, &tone(480, 1e-8), 48_000);
        let (_, tv, _) = m.pull(48_100).unwrap();
        // Up to where capture 2 got: 480 frames.
        assert_eq!(tv.len(), 2 * 480);
        // Capture 1 goes on, capture 2 says nothing for longer than IDLE: it holds nothing back any more.
        let now = 48_000 + IDLE + 10;
        m.push(1, start + 960, &tone(2400, 1e-8), now);
        let (at, tv, _) = m.pull(now).unwrap();
        assert_eq!(at, start + 480);
        assert_eq!(at + (tv.len() / 2) as u64, now - MIN_WAIT);
        // Nobody at all: the rest of capture 1, then silence, up to now less MIN_WAIT.
        let (at, tv, _) = m.pull(now + 3 * IDLE).unwrap();
        assert_eq!(at + (tv.len() / 2) as u64, now + 3 * IDLE - MIN_WAIT);
        let rest = 2 * (start + 960 + 2400 - at) as usize;
        assert!(tv[..rest].iter().any(|x| *x != 0.0) && tv[rest..].iter().all(|x| *x == 0.0));
    }

    #[test]
    fn packets_snap_to_where_their_capture_left_off() {
        let mut m = Mixer::new(10_000);
        m.push(1, 10_000, &tone(480, 1e-8), 10_000);
        // Its time stamp is a few frames off: it still follows on.
        m.push(1, 10_483, &tone(480, 1e-8), 10_480);
        assert_eq!(m.sources[&1].next, 10_960);
        // Far off: a new start.
        m.push(1, 20_000, &tone(480, 1e-8), 20_000);
        assert_eq!(m.sources[&1].next, 20_480);
    }

    #[test]
    fn blocks_louder_than_a_turned_down_app_can_be_are_live() {
        assert!(!live(&tone(480, 1.0 * ATTENUATION)));
        assert!(!live(&tone(480, 7.0 * ATTENUATION)));
        assert!(live(&tone(480, 1e-5)));
        // The end of a fade as Windows turns an app down: live while any of it is louder.
        let mut ramp = tone(480, ATTENUATION);
        ramp[3] = 0.01;
        assert!(live(&ramp));
    }

    #[test]
    fn the_line_keeps_its_frames_by_time_and_fills_gaps() {
        let mut l = DelayLine::new(2);
        l.push(1000, &[1.0, 1.0, 2.0, 2.0]);
        l.push(1004, &[4.0, 4.0]);
        assert_eq!(l.get(1001), [2.0, 2.0]);
        assert_eq!(l.get(1002), [0.0, 0.0], "a gap is silence");
        assert_eq!(l.get(1004), [4.0, 4.0]);
        assert_eq!(l.end(), 1005);
        // More than its capacity: the oldest go.
        l.push(1005, &vec![0.5; 2 * 2 * RATE as usize]);
        assert_eq!(l.get(1000), [0.0, 0.0]);
        assert_eq!(l.end(), 1005 + 2 * RATE as u64);
        // A second's gap and more: afresh.
        l.push(l.end() + 2 * RATE as u64, &[9.0, 9.0]);
        assert_eq!(l.end() - 1, l.first);
    }

    #[test]
    fn the_cursor_jumps_far_errors_and_nudges_small_ones() {
        let mut l = DelayLine::new(5);
        let ramp: Vec<f32> = (0..4 * RATE).flat_map(|i| [i as f32, i as f32]).collect();
        l.push(0, &ramp);
        let mut c = Cursor::default();
        let mut out = vec![0.0; 2 * 480];
        c.read(&l, 1000, 480, &mut out, |_, _, _| {});
        assert_eq!(c.pos, 1480);
        assert!(out[0] == 0.0, "faded in from silence");
        assert_eq!(out[2 * 479], 1479.0);
        // While it settles, 5 ms off is a jump.
        c.read(&l, 1480 + 240, 480, &mut out, |_, _, _| {});
        assert_eq!((c.pos, c.jumps), (1720 + 480, 1));
        let mut want = c.pos;
        while c.read < SETTLE {
            c.read(&l, want, 480, &mut out, |_, _, _| {});
            want += 480;
        }
        // Settled: 5 ms behind is within JUMP, so one frame in a thousand catches up.
        want += 240;
        c.since = 0;
        for _ in 0..10 {
            c.read(&l, want, 480, &mut out, |_, _, _| {});
            want += 480;
        }
        assert_eq!(c.jumps, 1);
        assert_eq!(
            want as i64 - c.pos as i64,
            240 - 4,
            "a frame caught up in each thousand"
        );
        // 30 ms off: a jump.
        c.read(&l, c.pos + 1440, 480, &mut out, |_, _, _| {});
        assert_eq!(c.jumps, 2);
    }

    #[test]
    fn a_sweep_replaces_the_sound_at_its_frame_and_says_when_it_played() {
        let mut s = Sweeps::new("p1", vec![1000, 3000], 2000.0, 6000.0, 20.0, 0.3);
        assert_eq!(s.frames(), 960);
        let mut f = [0.5, 0.5];
        s.apply(999, 0, &mut f);
        assert_eq!(f, [0.5, 0.5]);
        // Half way through the first: only the sweep (the program sound faded out).
        let mut f = [0.5, 0.5];
        s.apply(1240, 77_000, &mut f);
        assert!((f[0] - s.sweep[240]).abs() < 1e-6);
        // Its first frame is when it was at 1240 less 240 frames (5 ms).
        assert_eq!(s.played[0], Some(72_000));
        assert!(!s.done());
        s.apply(3000, 100_000, &mut [0.0, 0.0]);
        assert!(s.done());
        assert_eq!(s.played[1], Some(100_000));
    }

    #[test]
    fn the_journal_round_trips_and_refuses_nonsense() {
        let e = vec![
            Entry {
                id: "{0.0.0.00000000}.{x}|\\Device\\HarddiskVolume4\\app.exe%b{00000000}".into(),
                original: 0.75,
                set: turned_down(0.75),
            },
            Entry {
                id: "b".into(),
                original: 0.0,
                set: 0.0,
            },
        ];
        assert_eq!(parse_journal(&journal_text(&e)), e);
        assert!(parse_journal("x\ty\tz\n2\t1\tid\n").is_empty());
    }

    #[test]
    fn only_a_volume_luch_set_is_put_back() {
        let set = turned_down(0.5);
        assert!(still_ours(set, set));
        assert!(still_ours(set * 1.001, set));
        // The person moved the app's slider up (or the app itself did): it stays where they put it.
        assert!(!still_ours(0.3, set));
        assert!(still_ours(0.0, 0.0));
    }

    #[test]
    fn the_frame_wanted_is_d_and_the_offset_back_from_when_it_plays() {
        // Played at 10 s; D 150 ms, offset +20: the frame captured at 9.83 s.
        assert_eq!(wanted(100_000_000, 150.0, 20.0, 0, 0), frame_of(98_300_000));
        // D 0: as soon as possible, the newest less a margin.
        assert_eq!(wanted(100_000_000, 0.0, 0.0, 50_000, 480), 49_520);
        assert_eq!(frame_of(time_of(123_456)), 123_456);
    }
}
