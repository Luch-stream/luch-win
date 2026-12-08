//! The receiver's sound between the network and the speakers, the same on every platform (the speakers' own code,
//! win/play.rs, asks it for samples). Packets wait here as they came and are decoded only when their time comes, so
//! a late or reordered one still plays. The same algorithm as luch-recv's playout (luch-linux, docs/audio.md), on a
//! resampler instead of single samples dropped or repeated:
//!
//! - **How long to wait.** Each packet's lag behind its pts (arrival minus pts, on two clocks, so up to a constant)
//!   is measured against the floor, the lag of the fastest packets (it follows them down at once and rises slowly, so
//!   it tracks the drift between the clocks; when no packet has come within 2 ms of it for half a second it goes up
//!   to the least of them). Packets that come at once are one arrival, as late as the latest of them. The network's
//!   share of the delay is the larger of the 95th percentile of that jitter over the last 2 s and, as WebRTC's NetEq
//!   keeps it, the 95th percentile of the latest arrival of each half second over the last 30 s (the 4th latest of
//!   60); never more than 30 ms. It grows at once and falls by at most 1 % of the time passed. Then the codec's delay,
//!   a chunk the speakers take at once, the resampler's look ahead, the splice's and a 2 ms margin.
//! - **One regulator.** A PI controller on the error (played lag minus wanted lag) sets a playback rate within
//!   ±0.1 %: it takes up the sender's and the speakers' clocks drifting apart (±200 ppm is common). The rate is applied
//!   by a windowed-sinc resampler, not by dropping or repeating single samples: one dropped sample is a phase step
//!   (0.13 rad at 1 kHz), a slow rate change none. Later than wanted by a whole period of the sound or more, one
//!   period (10 to 15 ms) is left out, cross-faded, at most every 100 ms (every 30 ms beyond 50 ms late): NetEq's
//!   "accelerate". Beyond 120 ms late it skips at once, cross-faded; too soon by 20 ms, it fades out and waits in
//!   silence.
//! - **A packet not there in time.** With nothing at all here (a stall of the network, or a loss with nothing after
//!   it yet) the sound is stretched a whole period at a time from the sound before it (NetEq's "expand"), the timeline
//!   waiting, and what comes is played, not dropped: what that added is caught up by leaving periods out. With
//!   packets after it here, it is concealed for its own length and skipped, Opus given its last packet again for it
//!   (its output unused: libopus's own concealment fell to near silence on two losses close together). The
//!   concealment repeats the stretch 10 to 15 ms back that best matches the last 5 ms (the newest samples weighted
//!   most, the lag to a twentieth of a sample), at full level for 30 ms, then fading out by 90 ms, when the sound
//!   stops (an underrun) to start again at the target. The sound that goes into a continuation is blended into it
//!   over 2 ms, and the continuation into the next real frame. Just after a start (less than 40 ms or a packet of
//!   real sound) a stall fades out instead: what there is to go on from is the decoder's first milliseconds.
//! - **No step.** The gain moves by 1/240 a sample at most: every start, stop, skip and concealment's fade takes
//!   5 ms or more, every jump is a cross-fade from the sound's continuation.
//! - **Copies.** A frame lost on the way is played from its copy in a later packet (red.rs). While losses come (a
//!   gap in the sequence in the last 30 s), the delay also covers the nearest copy's wait (10 ms with 5 ms frames),
//!   as the other receivers do.
//!
//! Until December 2026 late packets and stalls were held instead: a late packet's lag and a stall's length, for a
//! minute. On a Mac's Wi-Fi that kept the sound 250 to 300 ms behind the picture.
//!
//! Counters (`Stats`) say how often each happened, and how far behind its arrival the sound is heard.

use std::collections::{BTreeMap, VecDeque};

pub const RATE: u32 = 48_000;
/// Samples a channel in 5 ms: the unit of the concealment's lengths and fades.
const MS5: usize = 240;
/// The gain moves at most this many samples from silence to whole: every start, end, jump and concealment's fade
/// takes 5 ms at least. Steps of a sample or a few, as when a fade had only what was left of a packet, were clicks.
const FADE: usize = MS5;
/// The resampler's taps on each side of the point read, and its table's phases between two samples.
const HALF: usize = 16;
const PHASES: usize = 1024;
/// The largest rate change: 0.1 %, below hearing (1.7 cents), 1 ms of delay a second.
const MAX_RATE: f64 = 0.001;
/// The PI controller (per second, per second²), with a dead band for the error's own noise.
const KP: f64 = 0.5;
const KI: f64 = 0.05;
const DEAD_US: f64 = 300.0;
/// The error's smoothing: the speakers' wake-ups jitter by a millisecond or so. A jump of more than `JUMP_US` is
/// taken as it is.
const SMOOTH_US: f64 = 20_000.0;
const JUMP_US: f64 = 20_000.0;
/// How far back arrivals count for the jitter's 95th percentile.
const WINDOW_US: f64 = 2_000_000.0;
/// Packets closer together than this came at once: one arrival.
const TOGETHER_US: f64 = 500.0;
const QUANTILE: f64 = 0.95;
/// The network's lateness over a longer memory, as WebRTC's NetEq keeps it: the latest arrival of each SLOT_US, the
/// last SLOTS of them (30 s), and their 95th percentile. A Wi-Fi link that stalls for 40 to 80 ms every second or so
/// has a stall in most slots, so the delay covers them; one late packet or one long stall a minute is in too few
/// slots, so it is concealed instead of kept as a delay.
const SLOT_US: f64 = 500_000.0;
const SLOTS: usize = 60;
/// How fast the floor may rise, in µs a µs: faster than any clock drift (500 ppm), slow beside the jitter.
const FLOOR_RISE: f64 = 0.0005;
/// The floor goes up when no packet has come within this of it for a slot (µs).
const REBASE_US: f64 = 2_000.0;
/// The network's part of the delay is never more than this (µs): what a longer stall leaves is concealed, then
/// caught up. ITU-R BT.1359 allows sound up to about 100 ms behind the picture before it is noticed; the device's
/// buffer comes on top.
const MAX_WAIT_US: f64 = 30_000.0;
/// How fast the delay wanted falls, a share of the time passed (1 %: 10 ms a second). The playout follows it by
/// leaving out periods of the sound.
const SHRINK: f64 = 0.01;
/// How long the jitter is watched before the sound first starts (µs): a delay from the first few arrivals would be
/// met by half the rest.
const SETTLE_US: f64 = 300_000.0;
/// While stopped, the delay waits this share of the jitter more: the seconds after a start often lie higher. Shed
/// over the next seconds.
const START: f64 = 0.1;
/// Kept on top of the allowance, for the speakers' wake-ups and the regulator: a rise of the delay under a frame is
/// taken up by the rate, over seconds, and meanwhile the sound is up to a millisecond short of it. With 1 ms a packet
/// 0.1 ms past the lag held was concealed then.
const MARGIN_US: f64 = 2_000.0;
/// At most one period left out this often (µs), while the sound is late by less than FAST_US; beyond, every
/// ACCEL_FAST_US (NetEq's "fast accelerate"). Beyond HARD_LATE_US late it skips at once, cross-faded; too soon by
/// HARD_SOON_US it fades out and waits in silence.
const ACCEL_EVERY_US: f64 = 100_000.0;
const ACCEL_FAST_US: f64 = 30_000.0;
const FAST_US: f64 = 50_000.0;
const HARD_LATE_US: f64 = 120_000.0;
const HARD_SOON_US: f64 = 20_000.0;
/// Samples a channel concealed in a row, with nothing waiting, before the sound stops: 90 ms, when the
/// concealment has faded out (`plc_gain`).
const STARVE: usize = 18 * MS5;
/// Real sound needed since a start before a stall is stretched over: less, and the period found is of the decoder's
/// first milliseconds and the fade in (on real runs, a stall just after a start then repeated a step every period,
/// or played the history back and forth). It fades out instead: a soft gap.
const HEARD: usize = 8 * MS5;
/// The samples a continuation's start is overlapped with (2 ms: a quarter of a period of 125 Hz). The FIFO keeps
/// that much decoded beyond what the resampler reads, so that it is not heard yet when a continuation begins.
const SPLICE: usize = 96;
/// Packets held at most (two seconds of 5 ms frames): past that the oldest go.
const MAX_PACKETS: usize = 400;
/// The longest silence waited in at once (samples a channel): one second. Too soon by more, the sound stops and
/// starts again when its packet is due, as after an underrun, instead of a FIFO of silence as long as any pts says.
const MAX_SILENCE: usize = RATE as usize;
/// A packet (or a copy) whose lag is this far off the floor (µs) is no part of the stream: a datagram with a pts of
/// its own is not played, measured or waited for. FAR_RUN of them in a row, within a second of each other, are the
/// sender's clock set anew, and the stream goes on from them.
const FAR_US: f64 = 3_000_000.0;
const FAR_RUN: u32 = 3;
/// After a gap in the sequence, the delay also covers the wait for the nearest copy (red.rs) this long: 30 s, as the
/// other receivers do.
const RED_WAIT_FOR_US: f64 = 30_000_000.0;
/// The concealment's search, in samples: the last 20 ms kept, lags of 10 to 15 ms (so that the frame and its
/// continuation are one stretch of the past, not a short period repeated), matched over the last 5 ms.
const HISTORY: usize = 4 * MS5;
const MIN_LAG: usize = 2 * MS5;
const MAX_LAG: usize = 3 * MS5;
const MATCH: usize = MS5;

/// The concealment's level after `k` samples a channel concealed in a row: whole for 30 ms, then down to silence by
/// 90 ms. A few pitch periods repeated are not heard as such, a long buzz is (G.711 Appendix I fades after 10 ms,
/// libopus's own concealment keeps a pitch for about 100 ms).
fn plc_gain(k: usize) -> f64 {
    (1.0 - k.saturating_sub(6 * MS5) as f64 / (12 * MS5) as f64).max(0.0)
}

/// The gain a sample on from `g`, heading for `want`: never more than 1/FADE a sample.
fn step_gain(g: f64, want: f64) -> f64 {
    let d = 1.0 / FADE as f64;
    if want > g {
        (g + d).min(want)
    } else {
        (g - d).max(want)
    }
}

/// What turns packets into samples: Opus (opus.rs) or raw PCM (pcm.rs).
pub trait Codec: Send {
    /// The codec-config packet (OpusHead), whenever it comes.
    fn config(&mut self, _head: &[u8]) {}
    /// One packet as interleaved stereo in `out` (replacing what is there). `None`: a packet that never came, which
    /// the playout conceals; the codec only keeps its own state in step, and `out` may be left empty.
    fn decode(&mut self, p: Option<&[u8]>, out: &mut Vec<f32>);
    /// How many samples the last packet decoded starts before its pts: Opus's pre-skip, once the stream's start
    /// (where those samples are dropped) is past.
    fn lead(&self) -> usize {
        0
    }
    /// The lead once the stream's start is past, known before the first packet (Opus: OpusHead's pre-skip). A
    /// packet's sound plays this much before its pts, so it is due this much sooner than its lag says.
    fn delay(&self) -> usize {
        0
    }
}

/// Interleaved samples of `channels` (1 or 2) as stereo in `out`.
pub fn stereo(pcm: &[f32], channels: usize, out: &mut Vec<f32>) {
    out.clear();
    if channels == 1 {
        out.extend(pcm.iter().flat_map(|&v| [v, v]));
    } else {
        out.extend_from_slice(&pcm[..pcm.len() / 2 * 2]);
    }
}

/// What the playout counts since it began, for the `stats` line.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Stats {
    /// Times the sound ran dry and faded out.
    pub underruns: u32,
    /// Packets thrown away for too much delay (a hard skip, a start on a burst, more than the queue holds), those
    /// left out whole by an accelerate, and those with a pts seconds off the stream's.
    pub overflow_dropped: u32,
    /// Frames concealed: lost, or waited for (`stretched`).
    pub plc: u32,
    /// Of `plc`, stretches of the sound while nothing at all was here: the packet awaited was played after them.
    pub stretched: u32,
    /// Packets that came after their time had been concealed.
    pub late: u32,
    /// Samples taken out and put in by the rate (the resampler's equivalent of dropped and repeated frames).
    pub dropped: u32,
    pub repeated: u32,
    /// Jumps (skips and silences, cross-faded) and starts.
    pub resyncs: u32,
    /// Periods of the sound left out to catch up (each 10 to 15 ms, cross-faded).
    pub accelerated: u32,
    /// Frames played from a redundant copy (PROTOCOL.md 4, redundancy): lost on the way, in time from a later packet.
    pub repaired: u32,
    /// The playout's rate now, in ppm (positive: faster, the delay falling).
    pub rate_ppm: f32,
    /// The delay wanted now, and how far behind its arrival the sound is heard (p50, p99 since the last `take`), ms.
    pub target_ms: f32,
    pub audio_ms_p50: f32,
    pub audio_ms_p99: f32,
}

impl Stats {
    pub fn json(&self) -> serde_json::Value {
        let r = |x: f32| ((x * 10.0).round() / 10.0) as f64;
        serde_json::json!({
            "underruns": self.underruns, "overflow_dropped": self.overflow_dropped, "plc": self.plc,
            "stretched": self.stretched, "late": self.late, "dropped": self.dropped, "repeated": self.repeated,
            "resyncs": self.resyncs, "accelerated": self.accelerated, "repaired": self.repaired,
            "rate_ppm": self.rate_ppm.round() as i64, "target_ms": r(self.target_ms),
            "audio_ms_p50": r(self.audio_ms_p50), "audio_ms_p99": r(self.audio_ms_p99),
        })
    }
}

struct Packet {
    /// The pts, unwrapped, in µs.
    pts: f64,
    /// None: a codec-config packet, which takes a sequence number but no time.
    data: Option<Vec<u8>>,
}

/// Where a decoded stretch begins in the FIFO, and what pts it plays.
struct Mark {
    at: u64,
    pts: f64,
    /// Put in (a stretch while waiting, a fade out, silence): it plays no pts of its own, the timeline stands still.
    inserted: bool,
}

/// Recent sequence numbers, by their place in a ring: which frames came (as themselves or as a copy), and which of
/// them came only as a copy.
const RING: usize = 64;

/// What the regulator wants done at the next real packet.
#[derive(Clone, Copy, Debug)]
enum Act {
    /// Leave out this many samples a channel from its start (whole packets, decoded unheard, then part of one),
    /// cross-faded from the sound's continuation.
    Cut(usize),
    /// Fade out, then this many samples of silence (the fade's included) before it.
    Silence(usize),
}

pub struct Playout {
    codec: Box<dyn Codec>,
    /// Samples per channel in a packet, as `start` says, and in the last one decoded: how long a packet that never
    /// came is.
    frame: usize,
    packet: usize,
    packets: BTreeMap<i64, Packet>,
    /// The last sequence number and pts seen, raw and unwrapped.
    seq: Option<(u32, i64)>,
    pts: Option<(u32, f64)>,
    /// The packet to decode next; None before the start, and once the sound has stopped (an underrun).
    next: Option<i64>,
    /// Packets far off the floor in a row (FAR_US): the last one's lag, and how many.
    far: Option<(f64, u32)>,
    /// The floor of the lags (µs), and when it was last moved; since when no packet has come within REBASE_US of it,
    /// and the least late of them.
    floor: Option<(f64, f64)>,
    rebase: Option<(f64, f64)>,
    /// (arrival, lag over the floor) over the last WINDOW_US, packets that came at once as one, and its 95th
    /// percentile.
    window: VecDeque<(f64, f64)>,
    jitter: f64,
    /// The latest arrival of each of the last SLOTS slots: (when the slot began, µs over the floor).
    slots: VecDeque<(f64, f64)>,
    /// The network's share of the delay as the arrivals want it (capped), and as allowed now (falling by `shrink`).
    net: f64,
    allow: Option<f64>,
    last_now: Option<f64>,
    /// Decoded stereo samples, the gain applied; `base` is the absolute frame number of the first.
    fifo: VecDeque<f32>,
    base: u64,
    marks: VecDeque<Mark>,
    /// The absolute position read next, in frames.
    pos: f64,
    /// The pts just after what was decoded last.
    end_pts: f64,
    playing: bool,
    /// Stopped (`next` None), the fade out ends at this position: then silence, and a start.
    ending: Option<u64>,
    act: Option<Act>,
    /// When a period was last left out.
    last_accel: Option<f64>,
    /// The rate (positive: faster), its integral term, the smoothed error (µs).
    s: f64,
    integral: f64,
    e: Option<f64>,
    /// Samples the rate took out (+) or put in (−), to count whole ones.
    slip: f64,
    stats: Stats,
    /// The frames had lately (as themselves or a copy), and those played from a copy (red.rs).
    had: [i64; RING],
    copied: [i64; RING],
    /// How far behind its packet the nearest copy comes (µs; 0 before any copy), and when the sequence last had a gap.
    red_wait: f64,
    last_gap: Option<f64>,
    /// The sound as decoded or concealed lately (interleaved stereo, HISTORY samples, before any gain), and a
    /// concealment's continuation to fade into the next real frame.
    hist: VecDeque<f32>,
    tail: Vec<f32>,
    /// The gain the samples go into the FIFO with: it heads for 1, for the concealment's level while concealing, for
    /// 0 before a silence, by 1/FADE a sample at most.
    gain: f64,
    /// Samples a channel concealed in a row, real ones since the start, and those to leave out of the next packet.
    concealed: usize,
    sounded: usize,
    trim: usize,
    heard: Vec<f32>,
    scratch: Vec<f32>,
    spare: Vec<f32>,
    table: Vec<f32>,
    /// The most the network's share may be (µs), how fast it falls (µs a µs), and beyond what lateness the playout
    /// skips at once (µs).
    max_wait: f64,
    shrink: f64,
    hard_us: f64,
}

impl Playout {
    /// `frame_us`: the length of a packet, from `start`'s `frame_ms` (2.5 ms is 120 samples, not 96 or 240).
    pub fn new(codec: Box<dyn Codec>, frame_us: u32) -> Self {
        let frame = (RATE as u64 * frame_us.clamp(2_500, 60_000) as u64 / 1_000_000) as usize;
        Playout {
            codec,
            frame,
            packet: frame,
            packets: BTreeMap::new(),
            seq: None,
            pts: None,
            next: None,
            far: None,
            floor: None,
            rebase: None,
            window: VecDeque::new(),
            jitter: 0.0,
            slots: VecDeque::new(),
            net: 0.0,
            allow: None,
            last_now: None,
            fifo: VecDeque::new(),
            base: 0,
            marks: VecDeque::new(),
            pos: 0.0,
            end_pts: 0.0,
            playing: false,
            ending: None,
            act: None,
            last_accel: None,
            s: 0.0,
            integral: 0.0,
            e: None,
            slip: 0.0,
            stats: Stats::default(),
            had: [i64::MIN; RING],
            copied: [i64::MIN; RING],
            red_wait: 0.0,
            last_gap: None,
            hist: VecDeque::new(),
            tail: Vec::new(),
            gain: 0.0,
            concealed: 0,
            sounded: 0,
            trim: 0,
            heard: Vec::new(),
            scratch: Vec::new(),
            spare: Vec::new(),
            table: sinc_table(),
            max_wait: MAX_WAIT_US,
            shrink: SHRINK,
            hard_us: HARD_LATE_US,
        }
    }

    /// The most the network's share of the delay may be (ms), how fast it falls (a share of the time passed), and
    /// the skip's threshold (ms): for the tests.
    #[cfg(test)]
    fn with_tuning(mut self, max_wait_ms: f64, shrink: f64, hard_ms: f64) -> Self {
        (self.max_wait, self.shrink, self.hard_us) =
            (max_wait_ms * 1000.0, shrink, hard_ms * 1000.0);
        self
    }

    pub fn config(&mut self, head: &[u8]) {
        self.codec.config(head);
    }

    /// A codec-config packet's sequence number: it takes one, and is no loss.
    pub fn config_seq(&mut self, seq: u32) {
        if let Some(k) = self.unwrap_seq(seq) {
            self.packets.insert(
                k,
                Packet {
                    pts: 0.0,
                    data: None,
                },
            );
        }
    }

    /// A packet as it came, at `now_us` on this PC's clock.
    pub fn push(&mut self, seq: u32, pts: u32, data: &[u8], now_us: u64) {
        let now = now_us as f64;
        if self.far(now, self.peek_pts(pts)) {
            self.stats.overflow_dropped += 1;
            return;
        }
        let Some(k) = self.unwrap_seq(seq) else {
            return;
        };
        let pts = self.unwrap_pts(pts);
        self.arrived(now, now - pts);
        let slot = k.rem_euclid(RING as i64) as usize;
        if self.copied[slot] == k {
            // Its copy came first and took its place: it was not lost after all, and is not played twice.
            self.copied[slot] = i64::MIN;
            self.stats.repaired -= 1;
            return;
        }
        self.had[slot] = k;
        if self.next.is_some_and(|n| k < n) {
            // Its time went by as concealment: it is of no use now. (Measured all the same: it is the jitter.)
            self.stats.late += 1;
            return;
        }
        self.packets.insert(
            k,
            Packet {
                pts,
                data: Some(data.to_vec()),
            },
        );
        while self.packets.len() > MAX_PACKETS {
            self.packets.pop_first();
            self.stats.overflow_dropped += 1;
        }
    }

    /// A copy of an earlier frame from a later packet (red.rs), at `now_us`: it takes the place of a frame not had,
    /// if its time has not gone by. It is not measured: it was meant to come late.
    pub fn repair(&mut self, seq: u32, pts: u32, data: &[u8], now_us: u64) {
        let Some((raw, last)) = self.seq else { return };
        let k = last + seq.wrapping_sub(raw) as i32 as i64;
        if k >= last || last - k > crate::red::MAX_BACK as i64 {
            return;
        }
        let back = (last - k) as f64 * self.frame as f64 * 1e6 / RATE as f64;
        self.red_wait = if self.red_wait > 0.0 {
            self.red_wait.min(back)
        } else {
            back
        };
        let slot = k.rem_euclid(RING as i64) as usize;
        if self.had[slot] == k || self.packets.contains_key(&k) {
            return;
        }
        // The copy came before its frame: that one was lost (or comes later than its copy), and copies are worth
        // waiting for in the delay. A gap in the sequence alone is not a loss: packets reordered on the way fill it.
        self.last_gap = Some(now_us as f64);
        self.had[slot] = k;
        let pts = match self.pts {
            Some((raw, t)) => t + pts.wrapping_sub(raw) as i32 as f64,
            None => return,
        };
        let now = now_us as f64;
        if self.floor.is_some() && (now - pts - self.best(now)).abs() > FAR_US {
            return; // not of this stream's time
        }
        if self.next.is_some_and(|n| k < n) {
            // Concealed already.
            self.stats.late += 1;
            return;
        }
        self.copied[slot] = k;
        self.stats.repaired += 1;
        self.packets.insert(
            k,
            Packet {
                pts,
                data: Some(data.to_vec()),
            },
        );
    }

    /// Fills `out` (interleaved stereo) with what is heard next, at `now_us`; `queued_us` is what the speakers hold
    /// already, ahead of it (for the counters only).
    pub fn render(&mut self, out: &mut [f32], now_us: u64, queued_us: u64) {
        let now = now_us as f64;
        let n = out.len() / 2;
        let dt = self
            .last_now
            .map_or(0.0, |t| (now - t).clamp(0.0, 100_000.0));
        self.last_now = Some(now);
        // The network's share: what the arrivals want now, while losses come the wait for a lost frame's nearest copy
        // (10 ms with 5 ms frames), while stopped a tenth of the jitter more. It rises at once and, while the sound
        // plays, falls by `shrink` of the time passed; until it plays there is nothing to keep steady.
        let losing = self.last_gap.is_some_and(|g| now - g < RED_WAIT_FOR_US);
        let red = if losing { self.red_wait } else { 0.0 };
        let starting = if self.next.is_none() {
            START * self.jitter
        } else {
            0.0
        };
        let want = self.net + red + starting;
        self.allow = Some(match self.allow {
            Some(a) if self.next.is_some() => want.max(a - self.shrink * dt),
            _ => want,
        });
        let chunk = n as f64 * 1e6 / RATE as f64;
        let target = self.target(now, chunk);
        self.stats.target_ms = ((target - self.best(now)) / 1000.0) as f32;
        if self
            .ending
            .is_some_and(|end| self.pos.floor() as u64 >= end)
        {
            // The fade out has played: silent until a start.
            self.ending = None;
            self.playing = false;
        }
        if !self.playing && !self.start(now, target) {
            out.fill(0.0);
            return;
        }
        let real = self.mark_at(self.pos).is_some_and(|m| !m.inserted);
        let e = now - self.pts_at(self.pos) - target;
        self.regulate(e, dt, now, real);
        // How far behind its arrival the sound is heard (only while the sound heard is the stream's own).
        if self.heard.len() >= 4096 {
            self.heard.drain(..2048);
        }
        if real && self.ending.is_none() {
            let heard = (now - self.pts_at(self.pos) - self.best(now) + queued_us as f64) / 1000.0;
            self.heard
                .push((heard + HALF as f64 * 1000.0 / RATE as f64) as f32);
        }
        let step = 1.0 + self.s;
        for o in out.as_chunks_mut::<2>().0 {
            while self.fifo_end() < self.pos.floor() as u64 + (HALF + 1 + SPLICE) as u64 {
                self.next_chunk();
            }
            let (l, r) = self.read(self.pos);
            o[0] = l;
            o[1] = r;
            self.pos += step;
            self.slip += self.s;
        }
        while self.slip >= 1.0 {
            self.slip -= 1.0;
            self.stats.dropped += 1;
        }
        while self.slip <= -1.0 {
            self.slip += 1.0;
            self.stats.repeated += 1;
        }
        self.trim();
    }

    /// The counters, with the delay heard since the last call.
    pub fn take_stats(&mut self) -> Stats {
        let mut s = self.stats;
        s.rate_ppm = (self.s * 1e6) as f32;
        if !self.heard.is_empty() {
            self.heard.sort_by(f32::total_cmp);
            let at = |q: f64| self.heard[((self.heard.len() - 1) as f64 * q).round() as usize];
            s.audio_ms_p50 = at(0.5);
            s.audio_ms_p99 = at(0.99);
            self.heard.clear();
        }
        s
    }

    /// How far behind its pts a sample is wanted at the speakers' door: the floor and the network's share, the
    /// codec's delay (Opus's sound of a packet starts 2.5 ms before its pts, so the packet is due that much sooner),
    /// then a chunk's time (all of it is decoded at once), the resampler's and the splice's look ahead, the margin.
    fn target(&self, now: f64, chunk: f64) -> f64 {
        self.best(now)
            + self.allow.unwrap_or(0.0)
            + (self.codec.delay() + HALF + SPLICE) as f64 * 1e6 / RATE as f64
            + chunk
            + MARGIN_US
    }

    fn unwrap_seq(&mut self, seq: u32) -> Option<i64> {
        let k = match self.seq {
            None => seq as i64,
            Some((raw, last)) => {
                let k = last + seq.wrapping_sub(raw) as i32 as i64;
                if (k - last).abs() > MAX_PACKETS as i64 {
                    // Far from the stream: a sender that started again. So does the playout, what it was playing
                    // faded out.
                    self.packets.clear();
                    self.pts = None;
                    self.stop();
                    self.floor = None;
                    self.rebase = None;
                    self.window.clear();
                    self.slots.clear();
                    self.allow = None;
                    // Whether the new stream has copies, and loses, is its own.
                    self.red_wait = 0.0;
                    self.last_gap = None;
                    self.seq = Some((seq, last + MAX_PACKETS as i64 * 2));
                    return self.seq.map(|s| s.1);
                }
                k
            }
        };
        if self.seq.is_none_or(|(_, last)| k > last) {
            self.seq = Some((seq, k));
        }
        Some(k)
    }

    fn unwrap_pts(&mut self, pts: u32) -> f64 {
        let t = self.peek_pts(pts);
        self.pts = Some((pts, t));
        t
    }

    fn peek_pts(&self, pts: u32) -> f64 {
        match self.pts {
            None => pts as f64,
            Some((raw, t)) => t + pts.wrapping_sub(raw) as i32 as f64,
        }
    }

    /// Whether a packet of pts `pts` arriving now is to be left out: its lag FAR_US off the floor, and not yet the
    /// FAR_RUN-th such in a row.
    fn far(&mut self, now: f64, pts: f64) -> bool {
        if self.floor.is_none() {
            return false;
        }
        let lag = now - pts;
        if (lag - self.best(now)).abs() <= FAR_US {
            self.far = None;
            return false;
        }
        let n = match self.far {
            Some((l, n)) if (lag - l).abs() < 1e6 => n + 1,
            _ => 1,
        };
        self.far = (n < FAR_RUN).then_some((lag, n));
        n < FAR_RUN
    }

    /// The jitter of a packet arriving now, `lag` behind its pts, and the network's share of the delay from it.
    fn arrived(&mut self, now: f64, lag: f64) {
        let floor = match self.floor {
            Some((f, at)) => (f + FLOOR_RISE * (now - at)).min(lag),
            None => lag,
        };
        if (lag - floor).abs() > 1e6 && self.floor.is_some() {
            // A second off the floor: the sender's clock was set anew, not a network. Measured from here.
            self.floor = Some((lag, now));
            self.window.clear();
            self.slots.clear();
            return;
        }
        // A network slower for good (a longer way, a sender that paused and went on with its pts): no packet has come
        // within REBASE_US of the floor for a slot. The floor goes up to the least of them; else, with the wait
        // capped, every packet would be too late for it.
        let floor = match self.rebase {
            Some((since, least)) if lag - floor > REBASE_US => {
                let least = least.min(lag - floor);
                if now - since >= SLOT_US {
                    self.rebase = None;
                    for j in self.window.iter_mut().chain(self.slots.iter_mut()) {
                        j.1 = (j.1 - least).max(0.0);
                    }
                    floor + least
                } else {
                    self.rebase = Some((since, least));
                    floor
                }
            }
            _ if lag - floor > REBASE_US => {
                self.rebase = Some((now, lag - floor));
                floor
            }
            _ => {
                self.rebase = None;
                floor
            }
        };
        self.floor = Some((floor, now));
        // Packets that come together (a burst after a stall, a sender that cuts a 20 ms buffer into four frames and
        // sends them at once) are one arrival, with the largest lag of them: the first frame's, which the sound
        // waits for. Counted one by one, a 150 ms stall's 30 took the p95 up with them, and the firsts of four were a
        // quarter of the lags, the p95 covering only their 80th percentile.
        let late = lag - floor;
        match self.window.back_mut() {
            Some(w) if now - w.0 < TOGETHER_US => *w = (now, w.1.max(late)),
            _ => self.window.push_back((now, late)),
        }
        while self.window.front().is_some_and(|w| w.0 < now - WINDOW_US) {
            self.window.pop_front();
        }
        let mut j: Vec<f64> = self.window.iter().map(|w| w.1).collect();
        j.sort_by(f64::total_cmp);
        self.jitter = j[((j.len() - 1) as f64 * QUANTILE).round() as usize];
        // The slots: each one's latest, the last 30 s of them, and their 95th percentile. The jitter of the last 2 s
        // still counts at once (within a slot, the slot's own latest does too).
        match self.slots.back_mut() {
            Some(w) if now - w.0 < SLOT_US => w.1 = w.1.max(late),
            _ => self.slots.push_back((now, late)),
        }
        while self.slots.len() > SLOTS {
            self.slots.pop_front();
        }
        // The 95th percentile of 60: the fourth latest slot (none while there are fewer than four).
        let mut w: Vec<f64> = self.slots.iter().map(|w| w.1).collect();
        w.sort_by(|a, b| b.total_cmp(a));
        let slow = w
            .get(SLOTS - 1 - ((SLOTS - 1) as f64 * QUANTILE).round() as usize)
            .copied()
            .unwrap_or(0.0);
        self.net = self.jitter.max(slow).min(self.max_wait);
    }

    /// The floor at `now`, µs: the lag of the fastest packets.
    fn best(&self, now: f64) -> f64 {
        self.floor
            .map_or(0.0, |(f, at)| f + FLOOR_RISE * (now - at).max(0.0))
    }

    /// Starts (or starts again) once the first packet has waited the delay wanted: at the pts that is due now,
    /// dropping older ones (a burst), what the first waited beyond left out of its start, the gain rising from 0.
    fn start(&mut self, now: f64, target: f64) -> bool {
        if self.window.front().is_none_or(|w| now - w.0 < SETTLE_US) {
            return false;
        }
        let due = now - target;
        let dur = self.frame as f64 * 1e6 / RATE as f64;
        loop {
            let Some((&k, p)) = self.packets.first_key_value() else {
                return false;
            };
            if p.data.is_none() {
                self.packets.pop_first();
                continue;
            }
            if p.pts > due {
                return false;
            }
            if p.pts + dur <= due && self.packets.len() > 1 {
                // Gone by: a burst after a stall (the very first start only lines up). Decoded all the same, so
                // that the decoder starts on what came before (Opus predicts each frame from the last).
                let p = self.packets.pop_first().unwrap().1;
                self.codec.decode(p.data.as_deref(), &mut self.scratch);
                if self.stats.resyncs > 0 {
                    self.stats.overflow_dropped += 1;
                }
                continue;
            }
            let p = self.packets.pop_first().unwrap().1;
            self.next = Some(k + 1);
            self.codec.decode(p.data.as_deref(), &mut self.scratch);
            let pts = p.pts - self.codec.lead() as f64 * 1e6 / RATE as f64;
            if self.scratch.is_empty() {
                self.scratch.resize(self.frame * 2, 0.0);
            }
            let n = self.scratch.len() / 2;
            self.packet = n;
            let into = (((due - pts) * RATE as f64 / 1e6).max(0.0) as usize).min(n - 1);
            // From silence: the history before it is no sound to go on from.
            self.hist.clear();
            self.tail.clear();
            self.act = None;
            self.ending = None;
            self.trim = 0;
            self.concealed = 0;
            self.sounded = n;
            // Silence before it, for the resampler's taps.
            self.fifo.clear();
            self.fifo.resize(HALF * 2, 0.0);
            self.marks.clear();
            self.base = 0;
            let at = into * 2;
            self.hist.extend(&self.scratch[at..]);
            self.cap_hist();
            self.marks.push_back(Mark {
                at: HALF as u64,
                pts: pts + into as f64 * 1e6 / RATE as f64,
                inserted: false,
            });
            let frame = std::mem::take(&mut self.scratch);
            self.put(&frame[at..], None);
            self.scratch = frame;
            self.pos = HALF as f64;
            self.end_pts = pts + n as f64 * 1e6 / RATE as f64;
            self.playing = true;
            self.integral = 0.0;
            self.e = None;
            self.stats.resyncs += 1;
            return true;
        }
    }

    /// Stops what plays: it fades out (the sound going on as it fades), then silence until a start.
    fn stop(&mut self) {
        self.next = None;
        self.act = None;
        if self.playing && self.ending.is_none() {
            self.fade_out();
            self.ending = Some(self.fifo_end());
        }
    }

    /// The error (played lag minus wanted lag, µs) at `now`: a jump at the next real packet, or the rate. `real`:
    /// the sound heard now is the stream's own (not a stretch or a fade, while which the timeline waits).
    fn regulate(&mut self, e: f64, dt: f64, now: f64, real: bool) {
        let a = if dt > 0.0 {
            1.0 - (-dt / SMOOTH_US).exp()
        } else {
            1.0
        };
        let smooth = match self.e {
            Some(prev) if (e - prev).abs() < JUMP_US => prev + a * (e - prev),
            _ => e,
        };
        self.e = Some(smooth);
        if self.act.is_some() || self.next.is_none() {
            return; // a jump under way, or stopped
        }
        // (Not while nothing is here: then the sound is stretched, waiting for it.)
        let ahead = self.next.is_some_and(|k| self.packets.contains_key(&k));
        let jump = |p: &mut Playout| {
            p.integral = 0.0;
            p.s = 0.0;
            p.e = None;
        };
        if ahead && e > self.hard_us {
            // Far too late: what is in excess is left out at once, cross-faded.
            self.act = Some(Act::Cut((e * RATE as f64 / 1e6) as usize));
            self.stats.resyncs += 1;
            jump(self);
            return;
        }
        if e < -(MAX_SILENCE as f64) * 1e6 / RATE as f64 {
            // Seconds too soon (a sender's clock set anew): stopped, and started again when its packet is due.
            self.stop();
            return;
        }
        if e < -HARD_SOON_US {
            // Far too soon (the delay wanted rose): faded out, and silence until the next packet is due.
            self.act = Some(Act::Silence((-e * RATE as f64 / 1e6) as usize));
            self.stats.resyncs += 1;
            jump(self);
            return;
        }
        // Too late by a whole period of the sound or more: one period is left out, the sound before going on
        // (extrapolated) into the sound a period later, which for any steady pitch is the same. As NetEq's
        // "accelerate", at most one every ACCEL_EVERY_US (10 to 15 % faster; 30 to 50 % beyond FAST_US): what a stall
        // left behind is played and caught up within a second, where the regulator's 0.1 % took a minute.
        let every = if e > FAST_US {
            ACCEL_FAST_US
        } else {
            ACCEL_EVERY_US
        };
        if ahead
            && e > MIN_LAG as f64 * 1e6 / RATE as f64 + MARGIN_US / 2.0
            && self.last_accel.is_none_or(|t| now - t >= every)
        {
            if let Some(lag) = self
                .lag()
                .map(|l| l.round())
                .filter(|&l| e > l * 1e6 / RATE as f64 + MARGIN_US / 2.0)
            {
                self.act = Some(Act::Cut(lag as usize));
                self.last_accel = Some(now);
                self.stats.accelerated += 1;
                jump(self);
                return;
            }
        }
        if !real {
            return; // the timeline waits: nothing to regulate
        }
        let es = smooth / 1e6;
        let dts = dt / 1e6;
        self.integral = (self.integral + es * dts).clamp(-MAX_RATE / KI, MAX_RATE / KI);
        let p = if smooth.abs() < DEAD_US { 0.0 } else { KP * es };
        self.s = (p + KI * self.integral).clamp(-MAX_RATE, MAX_RATE);
    }

    /// Decodes the next stretch onto the FIFO: the packet due (after a jump the regulator asked for), a
    /// concealment of a lost one, a stretch while waiting for it, or silence once stopped.
    fn next_chunk(&mut self) {
        let Some(mut seq) = self.next else {
            self.silence(self.frame);
            return;
        };
        while self
            .packets
            .first_key_value()
            .is_some_and(|(&k, _)| k < seq)
        {
            self.packets.pop_first();
        }
        // A codec-config packet takes a sequence number but no time.
        while self.packets.get(&seq).is_some_and(|p| p.data.is_none()) {
            self.packets.remove(&seq);
            seq += 1;
            self.next = Some(seq);
        }
        let ahead = self.packets.range(seq..).next().is_some();
        // Concealed: how many samples were before this frame (its gain follows the concealment's).
        let mut plc = None;
        let mut stretch = false;
        let mut pts = self.end_pts;
        if let Some(mut p) = self.packets.remove(&seq) {
            self.next = Some(seq + 1);
            let mut decoded = false;
            match self.act.take() {
                Some(Act::Cut(n)) => {
                    // A cross-fade: the sound before goes on (extrapolated) into what is played next, which takes
                    // over from it.
                    self.tail = self.continuation(self.tail_len());
                    let mut cut = self.trim + n;
                    loop {
                        self.codec.decode(p.data.as_deref(), &mut self.scratch);
                        let len = self.scratch.len() / 2;
                        let k = self.next.unwrap_or(seq + 1);
                        if len > 0
                            && cut >= len
                            && self.packets.get(&k).is_some_and(|q| q.data.is_some())
                        {
                            // Left out whole: decoded all the same, unheard, so that the decoder's state goes on as the
                            // encoder's did and the packet played next decodes as if nothing was left out.
                            cut -= len;
                            self.stats.overflow_dropped += 1;
                            p = self.packets.remove(&k).unwrap();
                            self.next = Some(k + 1);
                            continue;
                        }
                        break;
                    }
                    self.trim = cut;
                    decoded = true;
                }
                Some(Act::Silence(n)) => {
                    // Faded out (the sound before goes on as it fades), the rest silent, the gain rising again with
                    // the packet.
                    let m = self.fade_out();
                    self.hist.clear();
                    self.silence(n.saturating_sub(m));
                }
                None => {}
            }
            if !decoded {
                self.codec.decode(p.data.as_deref(), &mut self.scratch);
            }
            if self.scratch.is_empty() {
                plc = Some(self.concealed);
                self.stats.plc += 1;
                let (n, _) = self.conceal(false);
                self.concealed += n;
            } else {
                self.packet = self.scratch.len() / 2;
                self.concealed = 0;
                pts = p.pts - self.codec.lead() as f64 * 1e6 / RATE as f64;
            }
        } else if !ahead
            && (self.concealed >= STARVE.max(2 * self.packet)
                || self.sounded < HEARD.min(self.packet))
        {
            // Nothing for 90 ms (two packets, if longer), or nothing here this soon after a start: the sound fades out
            // the rest of the way, over 5 ms at most, and starts again at the target when packets come. One long
            // packet lost is no underrun: the next is due as the concealment ends.
            self.stats.underruns += 1;
            self.stop();
            return;
        } else {
            self.stats.plc += 1;
            // Nothing at all is here: the packet is late (a stall), or lost with nothing after it yet. It is waited
            // for, the sound stretched by a whole period at a time (NetEq's "expand"), so that whatever comes is
            // played, not thrown away as late; what that adds is caught up after by leaving periods out. With packets
            // after it here, it was lost (or comes later than they): concealed for its length, and skipped; unless
            // losses come and its copy is still on the way (`copy_to_come`): that is waited for the same way.
            plc = Some(self.concealed);
            let (n, st) = self.conceal(!ahead || self.copy_to_come(seq));
            self.concealed += n;
            if st {
                stretch = true;
                self.stats.stretched += 1;
            } else {
                // The codec keeps in step for the packet that never came (none for a stretch: the packet it misses is
                // still to come); the sound is the playout's.
                let mut spare = std::mem::take(&mut self.spare);
                self.codec.decode(None, &mut spare);
                self.spare = spare;
                self.next = Some(seq + 1);
            }
        }
        let len = self.scratch.len() / 2;
        // What a start or a skip leaves out is of the packet's own sound: a concealment goes on from the sound before
        // it, and a part of it left out would be a jump.
        let trim = std::mem::take(&mut self.trim);
        let from = if plc.is_some() {
            0
        } else {
            trim.min(len.saturating_sub(1))
        };
        if plc.is_none() {
            // The sound before (a concealment's, or a skip's) goes on into the first that is heard.
            self.mend(from);
            self.sounded += len;
        }
        // The history is the sound as decoded or concealed, before any gain: what it goes on from has no fade in it.
        self.hist.extend(&self.scratch[from * 2..]);
        self.cap_hist();
        let pts = pts + from as f64 * 1e6 / RATE as f64;
        self.marks.push_back(Mark {
            at: self.fifo_end(),
            pts,
            inserted: stretch,
        });
        let frame = std::mem::take(&mut self.scratch);
        self.put(&frame[from * 2..], plc);
        self.scratch = frame;
        if !stretch {
            self.end_pts = pts + (len - from) as f64 * 1e6 / RATE as f64;
        }
    }

    fn cap_hist(&mut self) {
        let extra = self.hist.len().saturating_sub(HISTORY * 2);
        self.hist.drain(..extra);
    }

    /// `n` samples a channel of silence onto the FIFO, the timeline waiting.
    fn silence(&mut self, n: usize) {
        let n = n.min(MAX_SILENCE);
        if n == 0 {
            return;
        }
        self.marks.push_back(Mark {
            at: self.fifo_end(),
            pts: self.end_pts,
            inserted: true,
        });
        self.fifo.extend(std::iter::repeat_n(0.0, n * 2));
    }

    /// With copies sent (`red_wait`: the nearest one's distance), whether frame `seq` may still come as a copy: the
    /// packet that carries its nearest copy has not come, nor any after it. The delay covers that wait only while
    /// losses come, and once the regulator has followed it (0.1 % at most): until then, with a few ms of jitter, the
    /// packets right behind the lost one are here before its turn, and it was concealed, its copy coming a few ms
    /// later as late (5 ms sends, a 128-frame card, 4 ms of jitter: none of 12 losses played from its copy). The first
    /// loss of a stream is waited for too. Waited for no longer than the copy's distance and the most the network's
    /// part of the delay may be: a carrier lost as well, or a network gone quiet with a packet behind the lost one
    /// here, ends in a concealment, not an endless stretch. (luch-recv's and the Mac receiver's playout do the same.)
    fn copy_to_come(&self, seq: i64) -> bool {
        let waited_us = self.concealed as f64 * 1e6 / RATE as f64;
        if self.red_wait <= 0.0 || waited_us >= self.red_wait + self.max_wait {
            return false;
        }
        let len_us = self.frame as f64 * 1e6 / RATE as f64;
        let carrier = seq + (self.red_wait / len_us).round().max(1.0) as i64;
        self.seq.is_some_and(|(_, last)| last < carrier)
    }

    /// Samples into the FIFO, the gain heading for the concealment's level (`plc`: samples concealed before these) or
    /// for 1, by 1/FADE a sample at most.
    fn put(&mut self, frame: &[f32], plc: Option<usize>) {
        for (i, f) in frame.as_chunks::<2>().0.iter().enumerate() {
            let want = plc.map_or(1.0, |k| plc_gain(k + i));
            self.gain = step_gain(self.gain, want);
            let g = self.gain as f32;
            self.fifo.extend([f[0] * g, f[1] * g]);
        }
    }

    /// The sound goes on (extrapolated) as the gain falls to 0, by 1/FADE a sample, the timeline waiting: the samples
    /// it took (FADE at most).
    fn fade_out(&mut self) -> usize {
        let n = (self.gain * FADE as f64).ceil() as usize;
        if n > 0 {
            let more = self.continuation(n);
            self.marks.push_back(Mark {
                at: self.fifo_end(),
                pts: self.end_pts,
                inserted: true,
            });
            for f in more.as_chunks::<2>().0 {
                self.gain = step_gain(self.gain, 0.0);
                let g = self.gain as f32;
                self.fifo.extend([f[0] * g, f[1] * g]);
            }
        }
        self.gain = 0.0;
        self.tail.clear();
        n
    }

    /// How much of the sound before a real frame fades into it: 5 ms, 10 ms before packets of 20 ms or more, whose
    /// decoder takes longer to come back after a gap.
    fn tail_len(&self) -> usize {
        (self.packet / 2).clamp(MS5, 2 * MS5)
    }

    /// The first half of a real frame (from `from` in `scratch`) after a concealment or a cut holds the sound's
    /// continuation, the second fades from it into the frame: no step where the two meet. An Opus decoder that
    /// missed a packet blends the sound before the gap into the first 2.5 ms it decodes after it; that half is not
    /// heard.
    fn mend(&mut self, from: usize) {
        let frame = &mut self.scratch[from * 2..];
        let n = (self.tail.len() / 2).min(frame.len() / 2);
        let hold = n / 2;
        for i in 0..n {
            let g = (i + 1).saturating_sub(hold) as f32 / (n - hold + 1) as f32;
            for c in 0..2 {
                let at = i * 2 + c;
                frame[at] = self.tail[at] * (1.0 - g) + frame[at] * g;
            }
        }
        self.tail.clear();
    }

    /// A frame for a packet that never came (as long as the last packet), into `scratch`, from the sound before it:
    /// the stretch one lag back, the lag whose past best matches the last 5 ms. Its level is the gain's (`plc_gain`),
    /// not the frame's. Its continuation is kept in `tail` to fade into the next real frame. `stretch`: nothing is
    /// here, so the stretch is a whole lag (a whole number of the sound's periods) in place of a frame, the sound
    /// after it in step with it, and true is returned with its length. A frame put in alone (5 ms: 4.99 periods of
    /// 997 Hz) leaves the sound after it out of phase.
    fn conceal(&mut self, stretch: bool) -> (usize, bool) {
        let lag = self.lag();
        let (n, stretch) = match lag {
            Some(l) if stretch => (l.round() as usize, true),
            _ => (self.packet, false),
        };
        self.splice(lag);
        let ext = self.extrapolate(lag, n + self.tail_len());
        self.scratch.clear();
        self.scratch.extend_from_slice(&ext[..n * 2]);
        self.tail.clear();
        self.tail.extend_from_slice(&ext[n * 2..]);
        (n, stretch)
    }

    /// The lag (10 to 15 ms) whose past best matches the last 5 ms of the history, to a twentieth of a sample; None
    /// while the history is shorter.
    fn lag(&self) -> Option<f64> {
        let len = self.hist.len() / 2;
        if len < MAX_LAG + MATCH {
            return None;
        }
        let mono = |i: usize| self.hist[2 * i] as f64 + self.hist[2 * i + 1] as f64;
        let score = |l: usize| {
            let (mut xy, mut yy) = (0.0, 0.0);
            for i in len - MATCH..len {
                // The latest samples count most: the continuation starts from them.
                let w = ((i + MATCH + 1 - len) as f64 / MATCH as f64).powi(2);
                let y = mono(i - l);
                xy += w * mono(i) * y;
                yy += w * y * y;
            }
            if yy > 0.0 {
                xy / yy.sqrt()
            } else {
                0.0
            }
        };
        let last = MAX_LAG.min(len - MATCH);
        let scores: Vec<f64> = (MIN_LAG..=last).map(score).collect();
        let k = (0..scores.len())
            .max_by(|&a, &b| scores[a].total_cmp(&scores[b]))
            .unwrap_or(0);
        // The lag to a fraction of a sample, from the peak's neighbours: a whole number of samples misses a tone's
        // period by up to half a sample, a step at the splice.
        let frac = if k > 0 && k + 1 < scores.len() {
            let (a, b, c) = (scores[k - 1], scores[k], scores[k + 1]);
            let d = a - 2.0 * b + c;
            if d < 0.0 {
                (0.5 * (a - c) / d).clamp(-0.5, 0.5)
            } else {
                0.0
            }
        } else {
            0.0
        };
        // Then to a twentieth of a sample, the history read between its samples: the parabola alone missed by up to a
        // third of a sample, a step of 0.04 rad at the splice that a stretch of several periods repeats each period
        // (a click every 10 ms in a tone).
        let at = |x: f64| {
            let j = x.floor() as usize;
            let t = x - j as f64;
            let (p0, p1, p2, p3) = (
                mono(j - 1),
                mono(j),
                mono(j + 1),
                mono((j + 2).min(len - 1)),
            );
            catmull(p0, p1, p2, p3, t)
        };
        let fine = |l: f64| {
            let (mut xy, mut yy) = (0.0, 0.0);
            for i in len - MATCH..len {
                let w = ((i + MATCH + 1 - len) as f64 / MATCH as f64).powi(2);
                let y = at(i as f64 - l);
                xy += w * mono(i) * y;
                yy += w * y * y;
            }
            if yy > 0.0 {
                xy / yy.sqrt()
            } else {
                0.0
            }
        };
        let rough = (MIN_LAG + k) as f64 + frac;
        let best = (-10..=10)
            .map(|d| (rough + d as f64 * 0.05).clamp(MIN_LAG as f64, last as f64 - 2.0))
            .max_by(|&a, &b| fine(a).total_cmp(&fine(b)))
            .unwrap_or(rough);
        Some(best)
    }

    /// `n` samples a channel that go on from the history: the best lag's, or with no lag (the history short, as just
    /// after a start) the history backwards from its end, which has no step either. Silence would.
    fn continuation(&mut self, n: usize) -> Vec<f32> {
        let lag = self.lag();
        self.splice(lag);
        self.extrapolate(lag, n)
    }

    /// Readies the sound waiting for a continuation one `lag` back: its last SPLICE samples (decoded ahead, not heard
    /// yet) blend into the sound one lag before them, which the continuation goes on from, as G.711 Appendix I
    /// overlaps the last quarter period. Where the history is not quite periodic (just after a cross-fade, or in
    /// music) the continuation starts off its course by a step, and a stretch of several periods repeats it each
    /// period: a click every 10 ms.
    fn splice(&mut self, lag: Option<f64>) {
        let Some(lag) = lag else {
            return;
        };
        let len = self.hist.len() / 2;
        let unheard =
            self.fifo_end()
                .saturating_sub(self.pos.floor() as u64 + HALF as u64 + 1) as usize;
        let flen = self.fifo.len() / 2;
        let k = SPLICE
            .min(unheard)
            .min(flen)
            .min(len.saturating_sub(lag as usize + 3));
        let g = self.gain as f32;
        for i in 0..k {
            let w = ((i + 1) as f64 / (k + 1) as f64) as f32;
            let x = (len - k + i) as f64 - lag;
            let j = x.floor() as usize;
            let t = x - j as f64;
            for c in 0..2 {
                let at = |n: usize| self.hist[n * 2 + c] as f64;
                let v = catmull(at(j - 1), at(j), at(j + 1), at(j + 2), t) as f32;
                let h = (len - k + i) * 2 + c;
                self.hist[h] = self.hist[h] * (1.0 - w) + v * w;
                let f = (flen - k + i) * 2 + c;
                self.fifo[f] = self.fifo[f] * (1.0 - w) + v * g * w;
            }
        }
    }

    /// `n` samples a channel on from the history, each the one `lag` before it (Catmull-Rom between the samples
    /// around that point); with no lag, the history back and forth from its end.
    fn extrapolate(&self, lag: Option<f64>, n: usize) -> Vec<f32> {
        let len = self.hist.len() / 2;
        let Some(lag) = lag else {
            let mut v = Vec::with_capacity(n * 2);
            for i in 0..n {
                for c in 0..2 {
                    v.push(if len == 0 {
                        0.0
                    } else {
                        // Back and forth over the history: len-1, len-2, ... 0, 0, 1, ...
                        let k = i % (2 * len);
                        let at = if k < len { len - 1 - k } else { k - len };
                        self.hist[at * 2 + c]
                    });
                }
            }
            return v;
        };
        let mut sig: Vec<f64> = self.hist.iter().map(|&v| v as f64).collect();
        for i in 0..n {
            let x = (len + i) as f64 - lag;
            let j = x.floor() as usize;
            let t = x - j as f64;
            for c in 0..2 {
                let at = |n: usize| sig[n.min(len + i - 1) * 2 + c];
                let v = catmull(at(j - 1), at(j), at(j + 1), at(j + 2), t);
                sig.push(v);
            }
        }
        sig[len * 2..].iter().map(|&v| v as f32).collect()
    }

    fn fifo_end(&self) -> u64 {
        self.base + (self.fifo.len() / 2) as u64
    }

    /// The mark of the stretch heard at absolute position `pos`.
    fn mark_at(&self, pos: f64) -> Option<&Mark> {
        let at = pos.floor() as u64;
        self.marks.iter().rev().find(|m| m.at <= at)
    }

    /// The pts heard at absolute position `pos`.
    fn pts_at(&self, pos: f64) -> f64 {
        match self.mark_at(pos) {
            Some(m) if m.inserted => m.pts,
            Some(m) => m.pts + (pos - m.at as f64) * 1e6 / RATE as f64,
            None => self.end_pts,
        }
    }

    /// Both channels at a fractional position: a Kaiser-windowed sinc over `2·HALF` samples.
    fn read(&self, pos: f64) -> (f32, f32) {
        let i = pos.floor();
        let f = (pos - i) * PHASES as f64;
        let ph = f.floor() as usize;
        let w = (f - ph as f64) as f32;
        let taps = 2 * HALF;
        let (a, b) = (
            &self.table[ph * taps..(ph + 1) * taps],
            &self.table[(ph + 1) * taps..(ph + 2) * taps],
        );
        let first = (i as u64 + 1 - HALF as u64 - self.base) as usize;
        let (mut l, mut r) = (0.0f32, 0.0f32);
        for t in 0..taps {
            let h = a[t] + (b[t] - a[t]) * w;
            let s = (first + t) * 2;
            l += h * self.fifo[s];
            r += h * self.fifo[s + 1];
        }
        (l, r)
    }

    /// Lets go of samples the resampler no longer reaches, and of marks before them.
    fn trim(&mut self) {
        let keep = (self.pos.floor() as u64).saturating_sub(HALF as u64);
        if keep > self.base {
            let n = ((keep - self.base) as usize).min(self.fifo.len() / 2);
            self.fifo.drain(..n * 2);
            self.base += n as u64;
        }
        while self.marks.len() > 1 && self.marks[1].at <= keep {
            self.marks.pop_front();
        }
    }
}

/// Catmull-Rom between `p1` and `p2` at `t`, with their neighbours `p0` and `p3`.
fn catmull(p0: f64, p1: f64, p2: f64, p3: f64, t: f64) -> f64 {
    p1 + 0.5
        * t
        * (p2 - p0 + t * (2.0 * p0 - 5.0 * p1 + 4.0 * p2 - p3 + t * (3.0 * (p1 - p2) + p3 - p0)))
}

/// The resampler's taps for `PHASES + 1` fractional positions: sinc(k − f) under a Kaiser window (β 8), each row
/// summing to 1 so that a steady level passes as it is.
fn sinc_table() -> Vec<f32> {
    let taps = 2 * HALF;
    let beta = 8.0;
    let i0 = |x: f64| {
        let (mut sum, mut term) = (1.0, 1.0);
        for k in 1..50 {
            term *= (x / 2.0) * (x / 2.0) / (k * k) as f64;
            sum += term;
        }
        sum
    };
    let mut t = Vec::with_capacity((PHASES + 1) * taps);
    for p in 0..=PHASES {
        let f = p as f64 / PHASES as f64;
        let row: Vec<f64> = (0..taps)
            .map(|k| {
                let x = k as f64 - (HALF as f64 - 1.0) - f;
                let sinc = if x.abs() < 1e-12 {
                    1.0
                } else {
                    (std::f64::consts::PI * x).sin() / (std::f64::consts::PI * x)
                };
                let r = x / HALF as f64;
                let w = if r.abs() >= 1.0 {
                    0.0
                } else {
                    i0(beta * (1.0 - r * r).sqrt()) / i0(beta)
                };
                sinc * w
            })
            .collect();
        let sum: f64 = row.iter().sum();
        t.extend(row.iter().map(|v| (v / sum) as f32));
    }
    t
}

#[cfg(test)]
#[path = "playout_tests.rs"]
mod tests;
