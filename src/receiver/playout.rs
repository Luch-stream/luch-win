//! The receiver's sound between the network and the speakers, the same on every platform (the speakers' own code,
//! win/play.rs, asks it for samples). Packets wait here as they came and are decoded only when their time comes, so
//! a late or reordered one still plays. What it does, after AudioPlayout of the Android app and PROTOCOL.md 4k:
//!
//! - **Delay from arrival.** Each packet's lag behind its pts (arrival minus pts) is measured; the sound plays a
//!   lag behind the pts that covers the p95 of the arrivals of the last ~2 s (packets that come together are one, as
//!   late as the furthest behind), the lag of any packet that came too late (up to `HOLD_MAX_US` past the p95) and
//!   the length of a stall of the network (nothing for a while, then a burst; up to `STALL_MAX_US`), raised at once,
//!   held for `HOLD_US` and then lowered by at most 0.1 % a second. The hold is there because a sender's sound comes
//!   in its card's periods (10 ms on Windows, two 5 ms frames at a time): as its card's clock slides against the
//!   period, the lags slide and jump back by a period, every 25 s at 200 ppm; and a network's worst moments come
//!   again, so the delay they needed is kept rather than let go in time for the next. A Wi-Fi link that stalls does
//!   so every few seconds: the first stall runs the sound dry, the ones after it no longer than it are played
//!   through.
//! - **One regulator.** A PI controller on the error (played lag minus wanted lag) sets a playback rate within
//!   ±0.1 %: it takes up the sender's and the speakers' clocks drifting apart (±200 ppm is common) and lowers the
//!   delay when the allowance falls. The rate is applied by a windowed-sinc resampler, not by dropping or repeating
//!   single samples: one dropped sample is a phase step (0.13 rad at 1 kHz), a slow rate change none.
//! - **Concealment.** A packet missing when its time comes, with later ones here, is concealed in its place from the
//!   sound before it, as luch-recv does: the stretch 10 to 15 ms back that best matches the last 5 ms (the newest
//!   samples weighted most), the lag taken to a fraction of a sample, and its continuation faded into the next real
//!   frame. The same for Opus and PCM. libopus's own concealment fell to near silence on two losses close together,
//!   and the packets after came back quieter; so Opus is given its last packet again instead, its output unused, which
//!   keeps the decoder in step with the encoder. Nothing here at all is a stall: concealed frames are put in and the
//!   timeline waits, so the delay grows by the stall at once rather than cut out, and the burst that ends it plays on
//!   at the stall's length held; after `STALL_PLC` frames it fades to silence, and a long one starts afresh from what
//!   arrives next, as far behind as the stall's hold.
//! - **Copies.** A frame lost on the way is played from its copy in a later packet (red.rs). While losses come (a
//!   gap in the sequence in the last 30 s), the delay also covers the nearest copy's wait (10 ms with 5 ms frames),
//!   as the other receivers do, rather than only after a copy came too late.
//! - **Hard resync.** Far too much delay (more than a stall's hold, the speakers' thread held up) is skipped, with
//!   3 ms fades out and in; far too little (the allowance raised by a late packet) is made up with concealed frames.
//!
//! Counters (`Stats`) say how often each happened, and how far behind its arrival the sound is heard.

use std::collections::{BTreeMap, VecDeque};

pub const RATE: u32 = 48_000;
/// 3 ms fades, as the sync rules' (PROTOCOL.md 4k).
const FADE: usize = 144;
/// The resampler's taps on each side of the point read, and its table's phases between two samples.
const HALF: usize = 16;
const PHASES: usize = 1024;
/// The largest rate change: 0.1 %, below hearing (1.7 cents), 1 ms of delay a second.
const MAX_RATE: f64 = 0.001;
/// The PI controller (per second, per second²), with a dead band for the error's own noise.
const KP: f64 = 0.5;
const KI: f64 = 0.05;
const DEAD_US: f64 = 300.0;
/// The error's smoothing: the speakers' wake-ups jitter by a millisecond or so.
const SMOOTH_US: f64 = 20_000.0;
/// How far back arrivals count for the p95, and how long a lag to cover is held.
const WINDOW_US: f64 = 2_000_000.0;
const HOLD_US: f64 = 60_000_000.0;
/// Packets closer together than this came at once: one arrival.
const TOGETHER_US: f64 = 500.0;
/// A late packet's lag is held at most this far past the p95: the far end of a long tail is the concealment's, not a
/// delay kept for a minute. 20 ms still holds what netem's `delay 5ms 10ms distribution pareto` needs (a handful of
/// packets late in two minutes rather than 3; with 5 ms, as on the Mac, about 300).
const HOLD_MAX_US: f64 = 20_000.0;
/// A stall of the network (nothing for a while, then all of it at once) is held whole, up to this. Over 15 minutes of
/// a Mac's Wi-Fi, stalls were 40 to 80 ms most of the time, one in ten 150 ms or more, one in a hundred 250 ms or more
/// (up to 420): those are rare enough to run dry for, rather than to wait that long for a minute.
const STALL_MAX_US: f64 = 250_000.0;
/// Kept on top of the allowance, for the speakers' wake-ups and the regulator: a rise of the delay under a frame is
/// taken up by the rate, over seconds, and meanwhile the sound is up to a millisecond short of it. With 1 ms a packet
/// 0.1 ms past the lag held was concealed then.
const MARGIN_US: f64 = 2_000.0;
/// Allowed over the best lag while the first `HOLD_US` have not shown the lags' whole cycle: a sender's card period.
const FIRST_SPREAD_US: f64 = 10_000.0;
/// The most allowed over the best lag: a network worse than this is not one to play in step with. Room for the
/// longest stall held and a late packet's hold past it.
const MAX_SPREAD_US: f64 = STALL_MAX_US + 50_000.0;
/// More delay than wanted by this much is skipped at once, with fades.
const HARD_LATE_US: f64 = 40_000.0;
/// A stall is concealed for this many frames, then fades to silence.
const STALL_PLC: u32 = 4;
/// A stall this long is a pause: the next packet starts the sound afresh.
const RESTART_US: f64 = 200_000.0;
/// Packets held at most (two seconds of 5 ms frames): past that the oldest go.
const MAX_PACKETS: usize = 400;
/// After a gap in the sequence, the delay also covers the wait for the nearest copy (red.rs) this long: 30 s, as the
/// other receivers do.
const RED_WAIT_FOR_US: f64 = 30_000_000.0;
/// The concealment's search, in samples: the last 20 ms kept, lags of 10 to 15 ms (so that the frame and its
/// continuation are one stretch of the past, not a short period repeated), matched over the last 5 ms.
const HISTORY: usize = 960;
const MIN_LAG: usize = 480;
const MAX_LAG: usize = 720;
const MATCH: usize = 240;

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
    /// Stalls: nothing to play when the next frame was due.
    pub underruns: u32,
    /// Packets thrown away for too much delay (a hard resync, a start on a burst, more than the queue holds).
    pub overflow_dropped: u32,
    /// Frames concealed: lost, stalled or put in.
    pub plc: u32,
    /// Packets that came after their time had been concealed.
    pub late: u32,
    /// Samples taken out and put in by the rate (the resampler's equivalent of dropped and repeated frames).
    pub dropped: u32,
    pub repeated: u32,
    /// Hard resyncs (skips with fades) and fresh starts.
    pub resyncs: u32,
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
            "late": self.late, "dropped": self.dropped, "repeated": self.repeated, "resyncs": self.resyncs,
            "repaired": self.repaired,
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
    /// Put in while waiting (a stall, a delay made up): it plays no pts of its own, the timeline stands still.
    inserted: bool,
}

/// Recent sequence numbers, by their place in a ring: which frames came (as themselves or as a copy), and which of
/// them came only as a copy.
const RING: usize = 64;

/// Packets that came at once (copies aside).
#[derive(Clone, Copy)]
struct Arrival {
    /// When the last of them came, how many, and how much sound they brought (µs).
    at: f64,
    packets: u32,
    sound: f64,
    /// How long nothing came before them, and how much of that the arrival before brought sound for (µs).
    quiet: f64,
    covered: f64,
    /// The best lag as of the last of them, and as of the arrival before (a long stall clears the window: then the
    /// best lag is the burst's own until a window has passed).
    best: f64,
    best_before: f64,
}

/// A fade out under way, then what to do.
#[derive(Clone, Copy)]
struct FadeOut {
    left: usize,
    /// Samples to skip once silent.
    skip: f64,
}

pub struct Playout {
    codec: Box<dyn Codec>,
    /// Samples per channel in a packet, as `start` says.
    frame: usize,
    packets: BTreeMap<i64, Packet>,
    /// The last sequence number and pts seen, raw and unwrapped.
    seq: Option<(u32, i64)>,
    pts: Option<(u32, f64)>,
    /// The packet to decode next; None before the start.
    next: Option<i64>,
    /// Arrivals of the last `WINDOW_US`: (arrival, the largest lag of its packets), and each packet's lag kept
    /// rising for the best lag.
    window: VecDeque<(f64, f64)>,
    mins: VecDeque<(f64, f64)>,
    /// The window's p95 lags, the late packets' lags and the stalls' of the last `HOLD_US`, kept falling for the
    /// highest.
    held: VecDeque<(f64, f64)>,
    /// The packets that came last, at once.
    arrival: Option<Arrival>,
    /// The p95 of the window, as last worked out.
    p95: f64,
    /// After a pause: until when the spread from before it stands (infinite until the sound starts again), and it.
    after_pause: Option<(f64, f64)>,
    /// When the first packet came, and how many have.
    first: Option<f64>,
    arrivals: u64,
    /// The lag played, µs: the highest of the above, lowered by at most 0.1 % a second.
    lag: f64,
    last_now: Option<f64>,
    /// Decoded stereo samples; `base` is the absolute frame number of the first.
    fifo: VecDeque<f32>,
    base: u64,
    marks: VecDeque<Mark>,
    /// The absolute position read next, in frames.
    pos: f64,
    /// The pts just after what was decoded last.
    end_pts: f64,
    playing: bool,
    /// Frames put in for a stall in a row, frames concealed in a row (lost or stalled), and samples still to put in
    /// to make up delay.
    stall: u32,
    quiet: u32,
    insert: u32,
    fade_out: Option<FadeOut>,
    /// Output samples still to fade in, after a skip.
    fade_in: usize,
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
    /// The sound put out lately (interleaved stereo, HISTORY samples), and a concealment's continuation to fade into
    /// the next real frame.
    hist: VecDeque<f32>,
    tail: Vec<f32>,
    heard: Vec<f32>,
    scratch: Vec<f32>,
    table: Vec<f32>,
}

impl Playout {
    /// `frame_us`: the length of a packet, from `start`'s `frame_ms` (2.5 ms is 120 samples, not 96 or 240).
    pub fn new(codec: Box<dyn Codec>, frame_us: u32) -> Self {
        Playout {
            codec,
            frame: (RATE as u64 * frame_us.clamp(2_500, 60_000) as u64 / 1_000_000) as usize,
            packets: BTreeMap::new(),
            seq: None,
            pts: None,
            next: None,
            window: VecDeque::new(),
            mins: VecDeque::new(),
            held: VecDeque::new(),
            arrival: None,
            p95: 0.0,
            after_pause: None,
            first: None,
            arrivals: 0,
            lag: f64::MIN,
            last_now: None,
            fifo: VecDeque::new(),
            base: 0,
            marks: VecDeque::new(),
            pos: 0.0,
            end_pts: 0.0,
            playing: false,
            stall: 0,
            quiet: 0,
            insert: 0,
            fade_out: None,
            fade_in: 0,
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
            heard: Vec::new(),
            scratch: Vec::new(),
            table: sinc_table(),
        }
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
        let before = self.seq.map(|s| s.1);
        let Some(k) = self.unwrap_seq(seq) else {
            return;
        };
        if before.is_some_and(|l| k > l + 1) {
            self.last_gap = Some(now);
        }
        let pts = self.unwrap_pts(pts);
        let lag = now - pts;
        self.arrived(now, lag);
        self.stalled(now);
        let slot = k.rem_euclid(RING as i64) as usize;
        if self.copied[slot] == k {
            // Its copy came first and took its place: it was not lost after all, and is not played twice.
            self.copied[slot] = i64::MIN;
            self.stats.repaired -= 1;
            return;
        }
        self.had[slot] = k;
        if self.next.is_some_and(|n| k < n) {
            // Its time went by as concealment: it is of no use now, but says the lag played is short.
            self.stats.late += 1;
            self.hold_late(now, lag);
            return;
        }
        if self.stall > 0 && self.next == Some(k) {
            self.hold_late(now, lag);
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
    /// if its time has not gone by. One that comes too late says the delay should cover the copies' wait.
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
        self.had[slot] = k;
        let pts = match self.pts {
            Some((raw, t)) => t + pts.wrapping_sub(raw) as i32 as f64,
            None => return,
        };
        if self.next.is_some_and(|n| k < n) {
            // Concealed already: the delay grows to wait for copies while losses come.
            self.stats.late += 1;
            self.hold_late(now_us as f64, now_us as f64 - pts);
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
        // What the arrivals need rises at once and falls by at most 0.1 % of the time passed.
        if self.after_pause.is_some_and(|(until, _)| now >= until) {
            self.after_pause = None;
        }
        if let Some(best) = self.mins.front().map(|m| m.1) {
            if let Some((_, spread)) = self.after_pause {
                // Starting again after a pause: the spread from before, over the best lag of what comes now.
                self.lag = best + spread;
            } else {
                let mut held = self.held.front().map_or(best, |h| h.1);
                if self.first.is_some_and(|f| now - f < HOLD_US) {
                    held = held.max(best + FIRST_SPREAD_US);
                }
                // While losses come, a lost frame's nearest copy is waited for too (10 ms with 5 ms frames).
                let losing = self.last_gap.is_some_and(|g| now - g < RED_WAIT_FOR_US);
                let red = if losing { self.red_wait } else { 0.0 };
                let need = (held + red).min(best + MAX_SPREAD_US);
                self.lag = need.max(self.lag - MAX_RATE * dt);
            }
        }
        let chunk = n as f64 * 1e6 / RATE as f64;
        let target = self.target(chunk);
        self.stats.target_ms = ((target - self.best()) / 1000.0) as f32;
        if !self.playing && !self.start(now, target) {
            out.fill(0.0);
            return;
        }
        let e = now - self.pts_at(self.pos) - target;
        self.regulate(e, dt);
        // How far behind its arrival the sound is heard (not while stalled: then nothing is).
        let heard = (now - self.pts_at(self.pos) - self.best() + queued_us as f64) / 1000.0;
        if self.heard.len() >= 4096 {
            self.heard.drain(..2048);
        }
        if self.stall == 0 {
            self.heard
                .push((heard + HALF as f64 * 1000.0 / RATE as f64) as f32);
        }
        let step = 1.0 + self.s;
        for o in out.as_chunks_mut::<2>().0 {
            while self.fifo_end() < self.pos.floor() as u64 + HALF as u64 + 1 {
                self.next_chunk();
            }
            let (l, r) = self.read(self.pos);
            let g = match &mut self.fade_out {
                Some(f) => {
                    f.left -= 1;
                    let g = fade(f.left, FADE);
                    if f.left == 0 {
                        let skip = f.skip;
                        self.fade_out = None;
                        self.skip(skip);
                        self.fade_in = FADE;
                    }
                    g
                }
                None if self.fade_in > 0 => {
                    self.fade_in -= 1;
                    fade(FADE - self.fade_in, FADE)
                }
                None => 1.0,
            };
            o[0] = l * g;
            o[1] = r * g;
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
        if self.stall as f64 * self.frame as f64 * 1e6 / RATE as f64 >= RESTART_US {
            self.restart();
        }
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

    /// How far behind its pts a sample is wanted at the speakers' door: the lag that covers the arrivals, the
    /// codec's delay (Opus's sound of a packet starts 2.5 ms before its pts, so the packet is due that much sooner),
    /// then a chunk's time (all of it is decoded at once), the margin and the resampler's look ahead.
    fn target(&self, chunk: f64) -> f64 {
        self.lag + (self.codec.delay() + HALF) as f64 * 1e6 / RATE as f64 + chunk + MARGIN_US
    }

    fn unwrap_seq(&mut self, seq: u32) -> Option<i64> {
        let k = match self.seq {
            None => seq as i64,
            Some((raw, last)) => {
                let k = last + seq.wrapping_sub(raw) as i32 as i64;
                if (k - last).abs() > MAX_PACKETS as i64 {
                    // Far from the stream: a sender that started again. So does the playout.
                    self.packets.clear();
                    self.pts = None;
                    self.restart();
                    self.held.clear();
                    self.arrival = None;
                    self.first = None;
                    self.lag = f64::MIN;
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
        let t = match self.pts {
            None => pts as f64,
            Some((raw, t)) => t + pts.wrapping_sub(raw) as i32 as f64,
        };
        self.pts = Some((pts, t));
        t
    }

    fn arrived(&mut self, now: f64, lag: f64) {
        self.first.get_or_insert(now);
        while self.window.front().is_some_and(|w| w.0 < now - WINDOW_US) {
            self.window.pop_front();
        }
        while self.mins.front().is_some_and(|w| w.0 < now - WINDOW_US) {
            self.mins.pop_front();
        }
        while self.mins.back().is_some_and(|w| w.1 >= lag) {
            self.mins.pop_back();
        }
        self.mins.push_back((now, lag));
        // Packets that come together (a burst after a stall, a sender that cuts a 20 ms buffer into four frames and
        // sends them at once) are one arrival, with the largest lag of them: the first frame's, which the sound
        // waits for. Counted one by one, a 150 ms stall's 30 took the p95 up with them, and the firsts of four were a
        // quarter of the lags, the p95 covering only their 80th percentile.
        if let Some(w) = self.window.back_mut().filter(|w| now - w.0 < TOGETHER_US) {
            *w = (now, w.1.max(lag));
            return;
        }
        self.window.push_back((now, lag));
        self.arrivals += 1;
        // Until a window has passed after a pause, the lags are those of the burst that ended it.
        let settled = self.after_pause.is_none();
        if settled && (self.arrivals.is_multiple_of(8) || self.window.len() < 8) {
            let mut j: Vec<f64> = self.window.iter().map(|w| w.1).collect();
            j.sort_by(f64::total_cmp);
            let p95 = j[((j.len() - 1) as f64 * 0.95).round() as usize];
            self.p95 = p95;
            self.hold(now, p95);
        }
    }

    /// A stall: a Wi-Fi link that stops sending for a while, then sends all it kept at once. The sound has run dry by
    /// then, and of the burst only the first few are late (concealed as lost before the stall was one), held no more
    /// than `HOLD_MAX_US` past the p95; but a stall comes again, as long or less, and each ran dry again and had its
    /// burst skipped or started afresh. So its length is held as a late packet's lag is, and the stalls after it are
    /// played through. It lasted no longer than the quiet before the burst, nor than the burst's lag over the best
    /// and a packet (the first held up may have been sent up to a packet after it began); that much is held, up to
    /// `STALL_MAX_US`. It is a stall when several packets come at once after nothing came for longer than the sound
    /// the arrival before brought, a late packet's hold and a packet: a shorter one is a late packet's, whose hold
    /// covers it (20 ms past the p95 is beyond netem's 45 ms tail over its p95, so its jitter is never one).
    fn stalled(&mut self, now: f64) {
        let len = self.frame as f64 * 1e6 / RATE as f64;
        let best = self.best();
        self.arrival = Some(match self.arrival {
            Some(a) if now - a.at < TOGETHER_US => Arrival {
                at: now,
                packets: a.packets + 1,
                sound: a.sound + len,
                best,
                ..a
            },
            a => Arrival {
                at: now,
                packets: 1,
                sound: len,
                quiet: a.map_or(0.0, |a| now - a.at),
                covered: a.map_or(0.0, |a| a.sound),
                best,
                best_before: a.map_or(best, |a| a.best),
            },
        });
        let Some(a) = self.arrival else { return };
        let best = a.best.min(a.best_before);
        let q = (self.p95 - best).max(0.0);
        if a.packets > 1 && a.quiet - a.covered > q + HOLD_MAX_US + len {
            let burst = self.window.back().map_or(best, |w| w.1) - best;
            let held = (burst + len).min(a.quiet).min(STALL_MAX_US);
            self.hold(now, best + held);
            // A stall long enough to start afresh (`restart`): the sound starts again at the lag held for it, over
            // the best lag from before it (the burst's own are late), rather than at the spread from before and a
            // window later jumping to the hold.
            if let Some(p) = self.after_pause.as_mut().filter(|p| p.1 < held) {
                p.1 = held;
                while self.mins.back().is_some_and(|m| m.1 >= best) {
                    self.mins.pop_back();
                }
                self.mins.push_back((now, best));
            }
        }
    }

    /// The lag of a packet that came too late (or ended a stall), to be covered from now on: no more than
    /// `HOLD_MAX_US` past the p95, a long tail being the concealment's. A stall is held by its length (`stalled`).
    fn hold_late(&mut self, now: f64, lag: f64) {
        self.hold(now, lag.min(self.p95 + HOLD_MAX_US));
    }

    /// A lag to be covered from now on, for `HOLD_US`.
    fn hold(&mut self, now: f64, lag: f64) {
        while self.held.front().is_some_and(|h| h.0 < now - HOLD_US) {
            self.held.pop_front();
        }
        while self.held.back().is_some_and(|h| h.1 <= lag) {
            self.held.pop_back();
        }
        self.held.push_back((now, lag));
    }

    /// The best lag of the window, µs.
    fn best(&self) -> f64 {
        self.mins.front().map_or(0.0, |w| w.1)
    }

    /// Starts (or starts again) once the first packet has waited the delay wanted: at the pts that is due now,
    /// dropping older ones (a burst), fading in.
    fn start(&mut self, now: f64, target: f64) -> bool {
        if self.window.is_empty() {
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
            let n = self.scratch.len() / 2;
            let into = (((due - pts) * RATE as f64 / 1e6) as usize).min(n.saturating_sub(1));
            fade_in(&mut self.scratch[into * 2..]);
            self.hist.clear();
            self.tail.clear();
            self.remember();
            // Silence before it, for the resampler's taps.
            self.fifo.clear();
            self.fifo.resize(HALF * 2, 0.0);
            self.marks.clear();
            self.base = 0;
            self.fifo.extend(&self.scratch);
            self.marks.push_back(Mark {
                at: HALF as u64,
                pts,
                inserted: false,
            });
            self.pos = (HALF + into) as f64;
            self.end_pts = pts + n as f64 * 1e6 / RATE as f64;
            self.playing = true;
            if let Some(p) = &mut self.after_pause {
                p.0 = now + WINDOW_US;
            }
            self.stall = 0;
            self.quiet = 0;
            self.fade_in = 0;
            self.integral = 0.0;
            self.e = None;
            self.stats.resyncs += 1;
            return true;
        }
    }

    /// After a long stall: silent until the next packet starts the sound again, its arrivals measured afresh.
    fn restart(&mut self) {
        // What the network needed over the best lag before the pause, kept for the new start: the burst that may
        // end the pause is no measure of it.
        if let Some(best) = self.mins.front().map(|m| m.1) {
            self.after_pause = Some((f64::INFINITY, (self.lag - best).max(0.0)));
        }
        self.playing = false;
        self.next = None;
        self.stall = 0;
        self.insert = 0;
        self.fade_out = None;
        self.window.clear();
        self.mins.clear();
        self.fifo.clear();
        self.marks.clear();
    }

    fn regulate(&mut self, e: f64, dt: f64) {
        let a = if dt > 0.0 {
            1.0 - (-dt / SMOOTH_US).exp()
        } else {
            1.0
        };
        let e = match self.e {
            Some(prev) if (e - prev).abs() < HARD_LATE_US => prev + a * (e - prev),
            _ => e,
        };
        self.e = Some(e);
        if self.insert > 0 || self.fade_out.is_some() {
            return; // a step under way: the rate waits for it
        }
        let dur = self.frame as f64 * 1e6 / RATE as f64;
        // (Not while stalled: the delay grows then because nothing is here to skip to.)
        let ahead = self.next.is_some_and(|k| self.packets.contains_key(&k));
        if e > HARD_LATE_US && self.stall == 0 && ahead {
            // Far too late: skip what is in excess down to the wanted delay, faded out and in.
            self.fade_out = Some(FadeOut {
                left: FADE,
                skip: (e - FADE as f64 * 1e6 / RATE as f64) * RATE as f64 / 1e6,
            });
            self.stats.resyncs += 1;
            self.integral = 0.0;
            self.e = None;
            return;
        }
        if e < -dur {
            // Too early by a frame or more (the allowance was raised): concealment makes it up at once, in whole
            // matched stretches (next_chunk), the rest left to the rate.
            self.insert = (-e * RATE as f64 / 1e6) as u32;
            self.integral = 0.0;
            self.e = None;
            return;
        }
        let es = e / 1e6;
        let dts = dt / 1e6;
        self.integral = (self.integral + es * dts).clamp(-MAX_RATE / KI, MAX_RATE / KI);
        let p = if e.abs() < DEAD_US { 0.0 } else { KP * es };
        self.s = (p + KI * self.integral).clamp(-MAX_RATE, MAX_RATE);
    }

    /// Skips `n` frames ahead: what is decoded first, then whole packets, then into the next one.
    fn skip(&mut self, n: f64) {
        let mut n = n.max(0.0);
        let left = self.fifo_end() as f64 - self.pos - HALF as f64;
        let here = n.min(left.max(0.0));
        self.pos += here;
        n -= here;
        while n >= self.frame as f64 {
            let Some(k) = self.next else { break };
            if !self.packets.contains_key(&k) {
                break;
            }
            let p = self.packets.remove(&k).unwrap();
            self.next = Some(k + 1);
            if p.data.is_some() {
                self.end_pts = p.pts + self.frame as f64 * 1e6 / RATE as f64;
                n -= self.frame as f64;
                self.stats.overflow_dropped += 1;
            }
        }
    }

    /// Decodes the next stretch onto the FIFO: the packet due, a concealment of a lost one, or of a stall.
    fn next_chunk(&mut self) {
        let mut inserted = false;
        // Put in to make up delay, with the packets here: the sound goes on, it is not running dry.
        let mut made_up = false;
        let mut pts = self.end_pts;
        let mut concealed = true;
        loop {
            let k = self.next.unwrap_or(0);
            if self.insert > 0 {
                inserted = true;
                made_up = true;
                break;
            }
            if let Some(p) = self.packets.remove(&k) {
                self.next = Some(k + 1);
                let Some(data) = p.data else { continue };
                self.codec.decode(Some(&data), &mut self.scratch);
                concealed = false;
                pts = p.pts - self.codec.lead() as f64 * 1e6 / RATE as f64;
                break;
            }
            if self.packets.range(k..).next().is_some() {
                // Lost (or so late that later ones are here): concealed in its place.
                self.next = Some(k + 1);
                break;
            }
            // Nothing here. While the sound plays on time and has not been concealed for long, it is taken for lost
            // and concealed in its place, the timeline going on: a sender hands out two frames each 10 ms, and the
            // second one lost leaves nothing here until the next pair. Taken for a stall, each such loss grew the
            // delay by its wait and the regulator ran at its limit to take it back.
            let dur = self.frame as f64 * 1e6 / RATE as f64;
            if self.stall == 0 && self.quiet < STALL_PLC && self.e.is_none_or(|e| e > -dur / 2.0) {
                self.next = Some(k + 1);
                break;
            }
            // Otherwise a stall: concealed, then silence; the timeline waits for what comes.
            if self.stall == 0 {
                self.stats.underruns += 1;
            }
            self.stall += 1;
            inserted = true;
            break;
        }
        if concealed {
            // Only a loss or a stall leads to the fade out: frames made up for a raised delay are the stretch of the
            // past repeated, the next packet already here (a late one raised the delay by 15 ms: a fade there was a
            // click).
            if !made_up {
                self.quiet += 1;
            }
            if self.quiet <= STALL_PLC {
                if made_up {
                    // Whole stretches of the past (a whole number of the sound's periods): the packet after them
                    // goes on in step with them. One more only while more than half of one is wanted.
                    let n = self.conceal(true);
                    self.insert = self.insert.saturating_sub(n as u32);
                    if (self.insert as usize) < n / 2 {
                        self.insert = 0;
                    }
                } else {
                    // The codec keeps in step for the packet that never came; the sound is the playout's.
                    self.codec.decode(None, &mut self.scratch);
                    self.conceal(false);
                }
                self.stats.plc += 1;
                if self.quiet == STALL_PLC {
                    fade_out(&mut self.scratch);
                    self.tail.clear();
                }
            } else {
                // Silent already (a stall faded out): delay made up is silence too. Left waiting, it stopped the
                // sound for good: nothing played the packets here, and the rate never got to skip them.
                self.scratch.clear();
                if made_up {
                    self.insert = self.insert.saturating_sub(self.frame as u32);
                }
            }
        } else {
            if self.quiet > STALL_PLC {
                fade_in(&mut self.scratch); // back from silence
            }
            self.mend();
            self.quiet = 0;
            self.stall = 0;
        }
        if self.scratch.is_empty() {
            self.scratch.resize(self.frame * 2, 0.0);
        }
        self.remember();
        let n = self.scratch.len() / 2;
        self.marks.push_back(Mark {
            at: self.fifo_end(),
            pts,
            inserted,
        });
        self.fifo.extend(&self.scratch);
        if !inserted {
            self.end_pts = pts + n as f64 * 1e6 / RATE as f64;
        }
    }

    /// What was just made (`scratch`) into the history the concealment searches.
    fn remember(&mut self) {
        self.hist.extend(&self.scratch);
        let extra = self.hist.len().saturating_sub(HISTORY * 2);
        self.hist.drain(..extra);
    }

    /// The first half of a real frame after a concealment holds the concealment's continuation, the second fades
    /// from it into the frame: no step where the two meet.
    fn mend(&mut self) {
        let n = (self.tail.len() / 2).min(self.scratch.len() / 2);
        let hold = n / 2;
        for i in 0..n {
            let g = (i + 1).saturating_sub(hold) as f32 / (n - hold + 1) as f32;
            for c in 0..2 {
                let at = i * 2 + c;
                self.scratch[at] = self.tail[at] * (1.0 - g) + self.scratch[at] * g;
            }
        }
        self.tail.clear();
    }

    /// A frame for a packet that never came, into `scratch`, from the sound before it: the stretch one lag back,
    /// the lag whose past best matches the last 5 ms. Its continuation is kept in `tail`. `whole`: the stretch is
    /// one lag long instead of a frame, to put in without moving the sound after it out of step. Its length.
    fn conceal(&mut self, whole: bool) -> usize {
        self.scratch.clear();
        self.tail.clear();
        let h: Vec<f64> = self.hist.iter().map(|&v| v as f64).collect();
        let len = h.len() / 2;
        if len < MAX_LAG + MATCH {
            self.scratch.resize(self.frame * 2, 0.0);
            return self.frame;
        }
        let mono = |i: usize| h[2 * i] + h[2 * i + 1];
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
        let scores: Vec<f64> = (MIN_LAG..=MAX_LAG.min(len - MATCH)).map(score).collect();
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
        let lag = (MIN_LAG + k) as f64 + frac;
        let frame = if whole {
            lag.round() as usize
        } else {
            self.frame
        };
        // The history and its continuation as one signal, each new sample the one `lag` before it (Catmull-Rom
        // between the samples around that point).
        let mut sig = h;
        for i in 0..2 * frame {
            let x = (len + i) as f64 - lag;
            let j = x.floor() as usize;
            let t = x - j as f64;
            for c in 0..2 {
                let at = |n: usize| sig[n.min(len + i - 1) * 2 + c];
                let (p0, p1, p2, p3) = (at(j - 1), at(j), at(j + 1), at(j + 2));
                let v = p1
                    + 0.5
                        * t
                        * (p2 - p0
                            + t * (2.0 * p0 - 5.0 * p1 + 4.0 * p2 - p3
                                + t * (3.0 * (p1 - p2) + p3 - p0)));
                sig.push(v);
            }
        }
        let ext = &sig[len * 2..];
        self.scratch
            .extend(ext[..frame * 2].iter().map(|&v| v as f32));
        self.tail.extend(ext[frame * 2..].iter().map(|&v| v as f32));
        frame
    }

    fn fifo_end(&self) -> u64 {
        self.base + (self.fifo.len() / 2) as u64
    }

    /// The pts heard at absolute position `pos`.
    fn pts_at(&self, pos: f64) -> f64 {
        let at = pos.floor() as u64;
        match self.marks.iter().rev().find(|m| m.at <= at) {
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

/// The gain `i` samples before the end of a raised-cosine fade out of `n`.
fn fade(i: usize, n: usize) -> f32 {
    0.5 - 0.5 * (std::f32::consts::PI * i as f32 / n as f32).cos()
}

fn fade_in(pcm: &mut [f32]) {
    for (i, s) in pcm.as_chunks_mut::<2>().0.iter_mut().take(FADE).enumerate() {
        let g = fade(i, FADE);
        s[0] *= g;
        s[1] *= g;
    }
}

fn fade_out(pcm: &mut [f32]) {
    for (i, s) in pcm.as_chunks_mut::<2>().0.iter_mut().enumerate() {
        let g = if i < FADE { fade(FADE - i, FADE) } else { 0.0 };
        s[0] *= g;
        s[1] *= g;
    }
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
