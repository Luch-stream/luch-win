//! The playout against a simulated sender, network and sound card, and the old way (decode on arrival, a queue
//! drained from 40 to 20 ms, the card given whatever there is) for comparison. A 997 Hz tone goes through the whole
//! path; what comes out of the card is checked block by block for clicks: a phase step over 0.05 rad or a dip over
//! 1 dB in any 1 ms (research/audio-crackle-2026-12.md), and for THD+N. `steps_and_gaps` also tells clicks as
//! luch-latency's tone detector does (a sample the tone's own course does not lead to, -30 dB of it or more) and gaps
//! (the tone 20 dB or more down), soft when no click is at their edges: a fade to silence is a gap, not a click.

use super::*;
use crate::receiver::pcm::PcmIn;

const TONE: f64 = 997.0;
const LEVEL: f32 = 0.5;
const FRAME: usize = 240;
const BLOCK: usize = 48;

// ---------- the measurements ----------

/// Amplitude and phase of the tone in each 1 ms block of one channel, fitted by least squares at `f`.
fn blocks(x: &[f32], f: f64) -> Vec<(f64, f64)> {
    let w = 2.0 * std::f64::consts::PI * f / RATE as f64;
    x.as_chunks::<BLOCK>()
        .0
        .iter()
        .enumerate()
        .map(|(b, xs)| {
            let (mut cc, mut ss, mut cs, mut xc, mut xsn) = (0.0, 0.0, 0.0, 0.0, 0.0);
            for (i, &v) in xs.iter().enumerate() {
                let n = (b * BLOCK + i) as f64;
                let (s, c) = (w * n).sin_cos();
                cc += c * c;
                ss += s * s;
                cs += c * s;
                xc += v as f64 * c;
                xsn += v as f64 * s;
            }
            let det = cc * ss - cs * cs;
            let a = (xc * ss - xsn * cs) / det;
            let b = (xsn * cc - xc * cs) / det;
            (a.hypot(b), (-b).atan2(a))
        })
        .collect()
}

fn wrap(a: f64) -> f64 {
    let p = std::f64::consts::PI;
    (a + p).rem_euclid(2.0 * p) - p
}

/// The clicks in one channel of a steady tone: blocks whose phase steps by more than 0.05 rad against the blocks
/// before, or whose level dips more than 1 dB; neighbouring blocks are one click. Before the tone first reaches its
/// level nothing counts (the start).
fn clicks(x: &[f32]) -> Vec<usize> {
    let b = blocks(x, TONE);
    let full = LEVEL as f64 * 10f64.powf(-1.0 / 20.0);
    let Some(first) = b.iter().position(|p| p.0 > full) else {
        return vec![usize::MAX];
    };
    let mut at = Vec::new();
    for k in first + 5..b.len() {
        let step = wrap(wrap(b[k].1 - b[k - 1].1) - wrap(b[k - 1].1 - b[k - 2].1));
        let bad = step.abs() > 0.05 || b[k].0 < full;
        if bad && at.last().is_none_or(|&l: &usize| k > l + 3) {
            at.push(k);
        } else if bad {
            *at.last_mut().unwrap() = k;
        }
    }
    at
}

/// The largest phase step of the tone between neighbouring 1 ms blocks, against the step before (rad), past the
/// first second: how far a regulated rate moves the phase at once.
fn largest_step(x: &[f32]) -> f64 {
    let b = blocks(x, TONE);
    (1002..b.len())
        .map(|k| wrap(wrap(b[k].1 - b[k - 1].1) - wrap(b[k - 1].1 - b[k - 2].1)).abs())
        .fold(0.0, f64::max)
}

/// A click (a step off the tone's course) or a gap (the tone 20 dB or more down, from `at_s` for `ms`, soft when no
/// click is at its edges), as luch-latency's tone detector (luch-linux, luch-latency/src/tone.rs) tells them.
#[derive(Debug, Clone)]
struct Gap {
    at_s: f64,
    ms: f64,
    soft: bool,
}

/// The clicks (where, s, and how big a step, dB of the tone) and gaps of one channel, from a second after the tone
/// first sounds to 20 ms before it last does. Each sample is checked against the two before it: a sine of the tone's
/// frequency, whatever its level or phase, has x[n+1] = 2 cos ω x[n] − x[n−1]; what is left is the step, a click
/// above -30 dB of the tone (those within 10 ms of each other one). A fade of 5 ms leaves -59 dB, a phase jumping
/// 0.05 rad at once up to -26 dB.
fn steps_and_gaps(x: &[f32]) -> (Vec<(f64, f64)>, Vec<Gap>) {
    let s = |n: usize| n as f64 / RATE as f64;
    let peak = x.iter().fold(0f32, |m, v| m.max(v.abs()));
    let (mut clicks, mut gaps) = (Vec::new(), Vec::new());
    if peak == 0.0 {
        return (clicks, gaps);
    }
    let first = x.iter().position(|v| v.abs() > peak * 0.1).unwrap_or(0);
    let last = x.iter().rposition(|v| v.abs() > peak * 0.1).unwrap_or(0);
    let start = first + RATE as usize;
    let end = last.saturating_sub(RATE as usize / 50);
    if end <= start + 4 * BLOCK {
        return (clicks, gaps);
    }
    let mut amp: Vec<f64> = blocks(&x[start..end], TONE).iter().map(|b| b.0).collect();
    let level = pct(&mut amp, 0.5);
    let c = 2.0 * (2.0 * std::f64::consts::PI * TONE / RATE as f64).cos();
    let mut last_click: Option<usize> = None;
    for n in start..end - 1 {
        let e = (x[n + 1] as f64 - c * x[n] as f64 + x[n - 1] as f64).abs() / level;
        if e > 0.03 {
            let db = 20.0 * e.log10();
            match clicks.last_mut() {
                Some((_, d)) if last_click.is_some_and(|l| n - l < RATE as usize / 100) => {
                    *d = f64::max(*d, db)
                }
                _ => clicks.push((s(n), db)),
            }
            last_click = Some(n);
        }
    }
    let quiet = level / 2f64.sqrt() * 0.1;
    let mut from: Option<usize> = None;
    let mut b = start;
    while b + BLOCK <= end {
        let rms = (x[b..b + BLOCK]
            .iter()
            .map(|&v| v as f64 * v as f64)
            .sum::<f64>()
            / BLOCK as f64)
            .sqrt();
        match (rms < quiet, from) {
            (true, None) => from = Some(b),
            (false, Some(f)) => {
                gaps.push(Gap {
                    at_s: s(f),
                    ms: (b - f) as f64 * 1000.0 / RATE as f64,
                    soft: true,
                });
                from = None;
            }
            _ => {}
        }
        b += BLOCK;
    }
    for g in &mut gaps {
        let end_s = g.at_s + g.ms / 1000.0;
        g.soft = !clicks
            .iter()
            .any(|k| (k.0 - g.at_s).abs() < 0.005 || (k.0 - end_s).abs() < 0.005);
    }
    (clicks, gaps)
}

/// THD+N in dB of one channel: in 100 ms windows clear of clicks, the tone fitted at its own frequency (from the
/// blocks' phase slope), the rest against it; the median window.
fn thd_n(x: &[f32], clicks: &[usize]) -> f64 {
    let win = 4800;
    let mut out = Vec::new();
    for (wi, xs) in x.chunks_exact(win).enumerate() {
        let b0 = wi * win / BLOCK;
        if wi < 2
            || clicks
                .iter()
                .any(|&c| c + 3 >= b0 && c <= b0 + win / BLOCK + 3)
        {
            continue;
        }
        // The frequency: the phase's slope across the window's blocks.
        let ph = blocks(xs, TONE);
        let mut unwrapped = vec![ph[0].1];
        for k in 1..ph.len() {
            let d = wrap(ph[k].1 - ph[k - 1].1);
            unwrapped.push(unwrapped[k - 1] + d);
        }
        let n = unwrapped.len() as f64;
        let mx = (n - 1.0) / 2.0;
        let my = unwrapped.iter().sum::<f64>() / n;
        let (mut sxy, mut sxx) = (0.0, 0.0);
        for (k, y) in unwrapped.iter().enumerate() {
            sxy += (k as f64 - mx) * (y - my);
            sxx += (k as f64 - mx).powi(2);
        }
        let f = TONE + sxy / sxx / (2.0 * std::f64::consts::PI) * RATE as f64 / BLOCK as f64;
        // Least squares of cos, sin and a constant at f over the window.
        let w = 2.0 * std::f64::consts::PI * f / RATE as f64;
        let mut m = [[0.0f64; 4]; 3];
        for (i, &v) in xs.iter().enumerate() {
            let (s, c) = (w * i as f64).sin_cos();
            let r = [c, s, 1.0];
            for a in 0..3 {
                for bb in 0..3 {
                    m[a][bb] += r[a] * r[bb];
                }
                m[a][3] += r[a] * v as f64;
            }
        }
        let sol = solve3(m);
        let (mut sig, mut res) = (0.0, 0.0);
        for (i, &v) in xs.iter().enumerate() {
            let (s, c) = (w * i as f64).sin_cos();
            let fit = sol[0] * c + sol[1] * s;
            sig += fit * fit;
            res += (v as f64 - fit - sol[2]).powi(2);
        }
        out.push(10.0 * (res / sig).log10());
    }
    out.sort_by(f64::total_cmp);
    out.get(out.len() / 2).copied().unwrap_or(f64::NAN)
}

/// Gauss-Jordan on a 3×3 system with its right-hand side as the fourth column.
#[allow(clippy::needless_range_loop)]
fn solve3(mut m: [[f64; 4]; 3]) -> [f64; 3] {
    for i in 0..3 {
        let p = m[i][i];
        for j in i..4 {
            m[i][j] /= p;
        }
        for k in 0..3 {
            if k != i {
                let f = m[k][i];
                for j in i..4 {
                    m[k][j] -= f * m[i][j];
                }
            }
        }
    }
    [m[0][3], m[1][3], m[2][3]]
}

fn left(x: &[f32]) -> Vec<f32> {
    x.as_chunks::<2>().0.iter().map(|s| s[0]).collect()
}

fn pct(v: &mut [f64], q: f64) -> f64 {
    v.sort_by(f64::total_cmp);
    v[((v.len() - 1) as f64 * q).round() as usize]
}

// ---------- the simulation ----------

/// xorshift64*: the same numbers every run.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> f64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        (self.0.wrapping_mul(0x2545F4914F6CDD1D) >> 11) as f64 / (1u64 << 53) as f64
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Opus,
    Pcm,
    /// Float samples as they are, the right channel carrying each sample's capture time: the delay heard, measured
    /// from outside the playout.
    Clock,
}

#[derive(Clone, Copy)]
struct Net {
    base_us: f64,
    /// netem's `delay 5ms 10ms distribution pareto`: Pareto (α 3) scaled to this mean and deviation, clipped at 0
    /// and at `cap_us`.
    pareto: Option<(f64, f64, f64)>,
    loss: f64,
    /// Every `.0` µs until `.2`, nothing gets through for `.1` µs; what was sent meanwhile comes at once after.
    stalls: Option<(f64, f64, f64)>,
    /// From `.0` µs for `.1` µs nothing gets through; with `.2` what was sent comes at once after, else it is lost
    /// (a sender that stopped sending).
    outage: Option<(f64, f64, bool)>,
    /// Up to this much more on the way, uniform (µs).
    jitter_us: f64,
    /// A Wi-Fi link that stalls, as a Mac's did: until `.0` µs, every 5 to 20 s nothing gets through for 80 to 250 ms
    /// (seeded with `.1`), and what was held back comes at the stall's end, in order, 50 µs apart (`wifi_stalls`).
    wifi: Option<(f64, u64)>,
}

/// `Net::wifi`'s stalls: (from, to), µs from the start.
fn wifi_stalls((until, seed): (f64, u64)) -> Vec<(f64, f64)> {
    let mut v = Vec::new();
    let mut rng = Rng(seed | 1);
    let mut t = 0.0;
    loop {
        t += 5e6 + 15e6 * rng.next();
        if t >= until {
            return v;
        }
        v.push((t, t + 80e3 + 170e3 * rng.next()));
    }
}

const CLEAN: Net = Net {
    base_us: 2_000.0,
    pareto: None,
    loss: 0.0,
    stalls: None,
    outage: None,
    jitter_us: 0.0,
    wifi: None,
};

#[derive(Clone, Copy)]
struct Run {
    secs: f64,
    kind: Kind,
    /// The sender's sound card and this PC's, against true time.
    sender_ppm: f64,
    card_ppm: f64,
    /// The card's period in frames: 480 (10 ms, IAudioClient) or 128 (IAudioClient3's usual least).
    period: usize,
    net: Net,
    old: bool,
    /// Each packet carries copies of frames n−2 and n−4 (red.rs), played in place of lost ones.
    red: bool,
    /// From `.0` µs the card asks for nothing for `.1` µs (the speakers' thread held up).
    card_pause: Option<(f64, f64)>,
    /// How the sender hands out its frames: every `.0` µs what its card captured meanwhile, each time up to `.1` µs
    /// late (uniform; its timer). WASAPI loopback: every 10 ms, on time.
    sends: (f64, f64),
    /// A packet's samples: 240 (5 ms, luchd and this PC's sender), 960 for a Mac's 20 ms Opus.
    frame: usize,
}

struct Outcome {
    clicks: Vec<usize>,
    /// The largest phase step between blocks (`largest_step`).
    max_step: f64,
    thd_n: f64,
    stats: Stats,
    /// Times the card found nothing to play.
    card_underruns: u32,
    /// Capture to ear, ms (Kind::Clock only).
    delay_p50: f64,
    delay_p99: f64,
    delay_max: f64,
    /// The median over the last 10 s.
    delay_end: f64,
    /// The playout's rate over the last 30 s, ppm, from the samples it took out and put in.
    rate_end: f64,
    /// When the playout stalled, s.
    stalled_at: Vec<f64>,
    /// What the card played, interleaved stereo.
    out: Vec<f32>,
    /// When the playout ran dry (an underrun) or started or skipped (a resync), s.
    dry_at: Vec<f64>,
    resync_at: Vec<f64>,
    /// The lag allowed over the best (the network's share of the delay), ms, every 10 ms: (s, ms).
    allowance: Vec<(f64, f64)>,
}

struct Codecs;

impl Codecs {
    fn decoder(kind: Kind) -> Box<dyn Codec> {
        match kind {
            Kind::Opus => Box::new(crate::opus::Decoder::new(2).unwrap()),
            Kind::Pcm => Box::new(PcmIn::new(2)),
            Kind::Clock => Box::new(Floats),
        }
    }
}

/// Float samples as they are; a lost one is silence.
struct Floats;

impl Codec for Floats {
    fn decode(&mut self, p: Option<&[u8]>, out: &mut Vec<f32>) {
        out.clear();
        match p {
            Some(p) => out.extend(p.as_chunks::<4>().0.iter().map(|&b| f32::from_le_bytes(b))),
            None => out.resize(FRAME * 2, 0.0),
        }
    }
}

/// The old receiver (win/play.rs and media.rs before): decode as each packet comes, a gap of up to 4 concealed, a
/// packet not later than the last dropped; the queue cut from 40 to 20 ms past 40, no fade; the card (a 20 ms
/// buffer) given what there is.
struct Old {
    codec: Box<dyn Codec>,
    last: Option<u32>,
    q: VecDeque<f32>,
    pcm: Vec<f32>,
    skip: usize,
}

impl Old {
    fn packet(&mut self, seq: u32, data: &[u8]) {
        if self.last.is_some_and(|l| (seq.wrapping_sub(l) as i32) <= 0) {
            return;
        }
        let gap = self.last.map_or(0, |l| seq.wrapping_sub(l).wrapping_sub(1));
        self.last = Some(seq);
        if gap > 0 && gap <= 4 {
            // The codecs no longer conceal (the playout does): a frame of silence stands in for the old way's.
            for _ in 0..gap {
                self.codec.decode(None, &mut self.pcm);
                self.q.extend(std::iter::repeat_n(0.0, FRAME * 2));
            }
        }
        self.codec.decode(Some(data), &mut self.pcm);
        let skip = self.skip.min(self.pcm.len() / 2);
        self.skip -= skip;
        self.q.extend(&self.pcm[skip * 2..]);
        let frames = self.q.len() / 2;
        if frames * 1000 / RATE as usize > 40 {
            self.q.drain(..(frames - 20 * RATE as usize / 1000) * 2);
        }
    }
}

fn simulate(r: Run) -> Outcome {
    let mut rng = Rng(0x9E3779B97F4A7C15);
    let snd_rate = RATE as f64 * (1.0 + r.sender_ppm * 1e-6);
    let card_rate = RATE as f64 * (1.0 + r.card_ppm * 1e-6);
    let frames = (r.secs * snd_rate) as usize / r.frame;
    // The sender: the tone captured at its card's rate, 5 ms frames handed out by WASAPI loopback every 10 ms,
    // stamped with the time of their first sample (as win/sound.rs does).
    let mut enc = (r.kind == Kind::Opus).then(|| crate::opus::Encoder::new(2, 128_000).unwrap());
    let start_us = 1_000_000.0;
    let mut packets: Vec<(f64, u32, u32, Vec<u8>)> = Vec::new();
    // Every frame sent, and which of them each packet carries a copy of.
    let mut sent_frames: Vec<(u32, u32, Vec<u8>)> = Vec::new();
    let mut carries: Vec<Vec<usize>> = Vec::new();
    let mut pcm = vec![0f32; r.frame * 2];
    let mut buf = [0u8; 1500];
    let mut raw = Vec::new();
    let wifi = r.net.wifi.map(wifi_stalls).unwrap_or_default();
    let mut held_in: Option<(f64, u32)> = None;
    for k in 0..frames {
        for i in 0..r.frame {
            let t = (k * r.frame + i) as f64 / snd_rate;
            let v = LEVEL * (2.0 * std::f64::consts::PI * TONE * t).sin() as f32;
            pcm[2 * i] = v;
            pcm[2 * i + 1] = match r.kind {
                Kind::Clock => ((t % 8.0) / 8.0) as f32,
                _ => v,
            };
        }
        let data = match (r.kind, &mut enc) {
            (Kind::Opus, Some(e)) => {
                let n = e.encode(&pcm, &mut buf).unwrap();
                buf[..n].to_vec()
            }
            (Kind::Pcm, _) => {
                crate::sound_format::to_s16le(&pcm, &mut raw);
                raw.clone()
            }
            _ => pcm.iter().flat_map(|v| v.to_le_bytes()).collect(),
        };
        let pts = start_us + (k * r.frame) as f64 * 1e6 / snd_rate;
        let done = start_us + ((k + 1) * r.frame) as f64 * 1e6 / snd_rate;
        let (every, late) = r.sends;
        let slot = (done / every).ceil();
        // Each send as late as its timer woke (the same draw for all of its frames, from a stream of its own).
        let woke = if late > 0.0 {
            let mut g = Rng(slot as u64 * 0x9E37_79B9 + 1);
            g.next();
            g.next() * late
        } else {
            0.0
        };
        let sent = slot * every + 300.0 + woke;
        sent_frames.push((k as u32 + 1, pts as u64 as u32, data.clone()));
        if rng.next() < r.net.loss {
            continue;
        }
        let mut at = sent + r.net.base_us;
        if let Some((mean, sd, cap)) = r.net.pareto {
            let x = 1.0 / (1.0 - rng.next()).powf(1.0 / 3.0);
            let z = (x - 1.5) / 0.75f64.sqrt();
            at += (mean + sd * z).clamp(0.0, cap);
        }
        if let Some((every, len, until)) = r.net.stalls {
            let into = (at - start_us) % every;
            if (at - start_us) > every && at - start_us < until && into < len {
                at += len - into;
            }
        }
        if r.net.jitter_us > 0.0 {
            at += rng.next() * r.net.jitter_us;
        }
        if let Some(&(from, to)) = wifi
            .iter()
            .find(|&&(from, to)| at - start_us > from && at - start_us < to)
        {
            // Held back: out at the stall's end, behind those before it.
            held_in = match held_in {
                Some((f, n)) if f == from => Some((f, n + 1)),
                _ => Some((from, 0)),
            };
            at = start_us + to + 50.0 * held_in.unwrap().1 as f64;
        }
        if let Some((from, len, delivered)) = r.net.outage {
            let t = at - start_us;
            if t >= from && t < from + len {
                if !delivered {
                    continue;
                }
                at = start_us + from + len;
            }
        }
        packets.push((at, k as u32 + 1, pts as u64 as u32, data));
        let back = if r.red {
            crate::red::distances((r.frame * 1000 / RATE as usize) as u32)
        } else {
            &[]
        };
        carries.push(
            back.iter()
                .filter_map(|&d| k.checked_sub(d as usize))
                .collect(),
        );
    }
    let mut order: Vec<usize> = (0..packets.len()).collect();
    order.sort_by(|&a, &b| packets[a].0.total_cmp(&packets[b].0));
    let packets: Vec<_> = order
        .iter()
        .map(|&i| (packets[i].clone(), std::mem::take(&mut carries[i])))
        .map(|((at, seq, pts, data), c)| (at, seq, pts, data, c))
        .collect();
    let head = enc.as_ref().map(|e| e.head());

    let mut play = Playout::new(
        Codecs::decoder(r.kind),
        (r.frame as u64 * 1_000_000 / RATE as u64) as u32,
    );
    let mut old = Old {
        codec: Codecs::decoder(r.kind),
        last: None,
        q: VecDeque::new(),
        pcm: Vec::new(),
        skip: 0,
    };
    if let Some(h) = head {
        play.config(&h);
        play.config_seq(0);
        old.codec.config(&h);
        old.last = Some(0);
    }
    let p = r.period;
    let mut card: VecDeque<f32> = VecDeque::new();
    let mut out = Vec::new();
    let mut card_underruns = 0;
    let mut heard_any = false;
    let mut next = 0;
    let end = start_us + r.secs * 1e6;
    let mut delays = Vec::new();
    let mut prev_r = 0.0f32;
    // The latest capture time heard: a concealment repeats the ramp from 10 to 15 ms back, which is no delay.
    let mut newest = f64::MIN;
    let mut late_delays = Vec::new();
    let (mut stalled_at, mut slip_from, mut rate_end) = (Vec::new(), None, 0.0);
    let mut tick = start_us;
    let mut stats = Stats::default();
    let mut w = vec![0f32; 4 * p + 288];
    let mut last_stats = tick;
    let (mut dry_at, mut resync_at, mut allowance) = (Vec::new(), Vec::new(), Vec::new());
    let (mut runs, mut resyncs) = (0, 0);
    while tick < end {
        while next < packets.len() && packets[next].0 <= tick {
            let (at, seq, pts, ref data, ref copies) = packets[next];
            if r.old {
                old.packet(seq, data);
            } else {
                play.push(seq, pts, data, at as u64);
                for &c in copies {
                    let (cs, cp, ref cd) = sent_frames[c];
                    play.repair(cs, cp, cd, at as u64);
                }
            }
            next += 1;
        }
        if r.card_pause
            .is_some_and(|(at, len)| tick - start_us >= at && tick - start_us < at + len)
        {
            tick += p as f64 * 1e6 / card_rate;
            continue;
        }
        // The card plays a period, then asks for more.
        let have = card.len() / 2;
        for i in 0..p {
            let s = if i < have {
                [card.pop_front().unwrap(), card.pop_front().unwrap()]
            } else {
                [0.0, 0.0]
            };
            if i == have && heard_any {
                card_underruns += 1;
            }
            heard_any |= s[0] != 0.0;
            // The capture time, where the right channel runs on as a ramp (not faded, concealed or wrapping).
            let ramp = (s[1] - prev_r).abs() < 1e-4 && s[1] > 0.01 && s[1] < 0.99;
            prev_r = s[1];
            let captured = (s[1] as f64 * 8.0) * 1e6 + start_us;
            let repeated = captured < newest - 1_000.0 && captured > newest - 4e6;
            if ramp && !repeated {
                newest = captured;
            }
            if r.kind == Kind::Clock && tick > start_us + 2e6 && ramp && !repeated {
                let heard = tick + i as f64 * 1e6 / card_rate;
                let mut d = (heard - captured).rem_euclid(8e6);
                if d > 4e6 {
                    d -= 8e6;
                }
                delays.push(d / 1000.0);
                if tick > end - 10e6 {
                    late_delays.push(d / 1000.0);
                }
            }
            out.extend_from_slice(&s);
        }
        let queued = card.len() / 2;
        if r.old {
            let n = (960usize.max(2 * p) - queued).min(old.q.len() / 2);
            card.extend(old.q.drain(..n * 2));
        } else {
            // As win/play.rs: a period ahead and half a period (at least 3 ms) more.
            let n = (p + (p / 2).max(144)).saturating_sub(queued);
            play.render(
                &mut w[..n * 2],
                tick as u64,
                (queued as f64 * 1e6 / card_rate) as u64,
            );
            card.extend(&w[..n * 2]);
            let t = (tick - start_us) / 1e6;
            if play.stats.underruns > runs {
                runs = play.stats.underruns;
                dry_at.push(t);
            }
            if play.stats.resyncs > resyncs {
                resyncs = play.stats.resyncs;
                resync_at.push(t);
            }
            if allowance.last().is_none_or(|&(l, _)| t - l >= 0.01) {
                allowance.push((t, (play.lag - play.best()) / 1000.0));
            }
        }
        if tick - last_stats >= 1e6 {
            last_stats = tick;
            if play.stats.underruns as usize > stalled_at.len() {
                stalled_at.push((tick - start_us) / 1e6);
            }
            let slip = play.stats.dropped as f64 - play.stats.repeated as f64 + play.slip;
            if tick > end - 30e6 && slip_from.is_none() {
                slip_from = Some((tick, slip));
            }
            if let Some((t0, s0)) = slip_from {
                rate_end = (slip - s0) / ((tick - t0) / 1e6 * RATE as f64) * 1e6;
            }
            let s = play.take_stats();
            stats.audio_ms_p99 = stats.audio_ms_p99.max(s.audio_ms_p99);
            stats = Stats {
                audio_ms_p99: stats.audio_ms_p99,
                ..s
            };
        }
        tick += p as f64 * 1e6 / card_rate;
    }
    let l = left(&out);
    let clicks = clicks(&l);
    let thd_n = thd_n(&l, &clicks);
    let (p50, p99, max) = if delays.is_empty() {
        (0.0, 0.0, 0.0)
    } else {
        let max = delays.iter().cloned().fold(f64::MIN, f64::max);
        (pct(&mut delays, 0.5), pct(&mut delays, 0.99), max)
    };
    Outcome {
        max_step: largest_step(&l),
        clicks,
        thd_n,
        stats,
        card_underruns,
        delay_p50: p50,
        delay_p99: p99,
        delay_max: max,
        delay_end: if late_delays.is_empty() {
            0.0
        } else {
            pct(&mut late_delays, 0.5)
        },
        rate_end,
        stalled_at,
        out,
        dry_at,
        resync_at,
        allowance,
    }
}

fn report(name: &str, o: &Outcome) {
    eprintln!(
        "{name}: {} clicks (at {:?} ms), THD+N {:.1} dB, card underruns {}, delay p50 {:.1} p99 {:.1} max {:.1} end {:.1} ms, rate {:.0} ppm, \
         stalled at {:?} s, {:?}",
        o.clicks.len(),
        &o.clicks[..o.clicks.len().min(8)],
        o.thd_n,
        o.card_underruns,
        o.delay_p50,
        o.delay_p99,
        o.delay_max,
        o.delay_end,
        o.rate_end,
        o.stalled_at,
        o.stats
    );
}

const NETEM: Net = Net {
    base_us: 2_000.0,
    pareto: Some((5_000.0, 10_000.0, 45_000.0)),
    loss: 0.01,
    stalls: None,
    outage: None,
    jitter_us: 0.0,
    wifi: None,
};

fn run(kind: Kind, secs: f64) -> Run {
    Run {
        secs,
        kind,
        sender_ppm: 0.0,
        card_ppm: 0.0,
        period: 480,
        net: CLEAN,
        old: false,
        red: false,
        card_pause: None,
        sends: (10_000.0, 0.0),
        frame: FRAME,
    }
}

// ---------- the detector itself ----------

#[test]
fn the_detector_finds_a_dropped_sample_a_dip_and_nothing_in_a_clean_tone() {
    let tone = |n: usize| {
        LEVEL * (2.0 * std::f64::consts::PI * TONE * n as f64 / RATE as f64).sin() as f32
    };
    let clean: Vec<f32> = (0..48_000).map(tone).collect();
    assert!(clicks(&clean).is_empty());
    assert!(thd_n(&clean, &[]) < -120.0, "{}", thd_n(&clean, &[]));
    // One sample left out: a phase step of 2π·997/48000 = 0.13 rad.
    let dropped: Vec<f32> = (0..48_000)
        .map(|n| tone(if n < 20_000 { n } else { n + 1 }))
        .collect();
    assert_eq!(clicks(&dropped).len(), 1);
    // 2 ms at −1.5 dB.
    let dip: Vec<f32> = clean
        .iter()
        .enumerate()
        .map(|(n, v)| {
            if (30_000..30_096).contains(&n) {
                v * 0.84
            } else {
                *v
            }
        })
        .collect();
    assert_eq!(clicks(&dip).len(), 1);
}

/// The step detector (`steps_and_gaps`, as luch-latency's): silence cut in at once is a gap with clicks at its edges;
/// the same faded out and in over 5 ms is a soft gap with none, and over 1 ms none either. A phase jump of 0.3 rad at
/// once is a click, the same jump over a cross-fade of 5 ms is not.
#[test]
fn a_cut_is_a_click_and_a_fade_is_a_soft_gap() {
    let w = 2.0 * std::f64::consts::PI * TONE / RATE as f64;
    let sine = |d: &dyn Fn(usize) -> f64, n: usize| -> Vec<f32> {
        (0..n)
            .map(|i| LEVEL * (w * i as f64 + d(i)).sin() as f32)
            .collect()
    };
    let mut x = sine(&|_| 0.0, RATE as usize * 4);
    x[96_010..96_970].fill(0.0);
    let (c, g) = steps_and_gaps(&x);
    assert_eq!(
        (c.len(), g.len(), g.iter().filter(|g| g.soft).count()),
        (2, 1, 0)
    );
    for fade in [240usize, 48] {
        let mut x = sine(&|_| 0.0, RATE as usize * 4);
        let (a, b) = (96_010, 96_010 + 2 * fade + 480);
        for (i, v) in x[a..b].iter_mut().enumerate() {
            let g = if i < fade {
                1.0 - i as f32 / fade as f32
            } else if i >= b - a - fade {
                (i - (b - a - fade)) as f32 / fade as f32
            } else {
                0.0
            };
            *v *= g;
        }
        let (c, g) = steps_and_gaps(&x);
        assert_eq!((c.len(), g.len(), g[0].soft), (0, 1, true), "{fade}");
    }
    let jump = sine(&|i| if i < 96_013 { 0.0 } else { 0.3 }, RATE as usize * 3);
    assert_eq!(steps_and_gaps(&jump).0.len(), 1);
    let blend: Vec<f32> = (0..RATE as usize * 3)
        .map(|i| {
            let g = ((i as f64 - 96_013.0) / 240.0).clamp(0.0, 1.0);
            ((1.0 - g) * (w * i as f64).sin() + g * (w * i as f64 + 0.3).sin()) as f32 * LEVEL
        })
        .collect();
    let (c, g) = steps_and_gaps(&blend);
    assert!(c.is_empty() && g.is_empty(), "{c:?} {g:?}");
}

// ---------- the playout ----------

/// Nothing lost, nothing late: no click, and the sound close behind. Capture to ear is the sender's 5 ms frame and
/// up to 10 ms waiting for its card's period, the network's 2 ms, the lags' spread (two frames a period: 5 ms, 10
/// for the first minute), a card period decoded at once, the margin, and a period and a half in the card: 39 ms on
/// IAudioClient's 10 ms period, 23 on IAudioClient3's 128 frames (the old way: 30, clicking at any jitter).
#[test]
fn a_clean_network_plays_a_clean_tone_close_behind() {
    for (period, most) in [(480, 40.0), (128, 24.0)] {
        let mut r = run(Kind::Clock, 90.0);
        r.period = period;
        let o = simulate(r);
        report(&format!("clean, period {period}"), &o);
        assert!(o.clicks.is_empty(), "{:?}", o.clicks);
        assert_eq!(
            (o.stats.underruns, o.stats.plc, o.card_underruns),
            (0, 0, 0)
        );
        assert!(
            o.delay_p99 - o.delay_p50 < 6.0,
            "{} {}",
            o.delay_p50,
            o.delay_p99
        );
        assert!(o.delay_end < most, "{} >= {most}", o.delay_end);
    }
}

#[test]
fn clocks_200_ppm_apart_either_way_are_followed_without_a_click() {
    for (snd, card) in [
        (200.0, 0.0),
        (-200.0, 0.0),
        (100.0, -100.0),
        (0.0, 200.0),
        (50.0, 0.0),
    ] {
        let mut r = run(Kind::Clock, 120.0);
        r.sender_ppm = snd;
        r.card_ppm = card;
        let o = simulate(r);
        report(&format!("drift {snd}/{card} ppm"), &o);
        assert!(o.clicks.is_empty(), "{:?}", o.clicks);
        assert_eq!(
            (
                o.stats.underruns,
                o.stats.overflow_dropped,
                o.card_underruns
            ),
            (0, 0, 0)
        );
        // The rate settles on the difference (positive: played faster), and the samples taken out over the run
        // are that much, give or take the delay's own change (its first minute's spread let go: 5 ms).
        let want = snd - card;
        assert!((o.rate_end - want).abs() < 20.0, "{} vs {want}", o.rate_end);
        let slipped = o.stats.dropped as f64 - o.stats.repeated as f64;
        let want = want * 1e-6 * RATE as f64 * 120.0;
        assert!((slipped - want).abs() < 300.0, "{slipped} vs {want}");
        assert!(o.delay_max < 60.0, "{}", o.delay_max);
    }
}

/// Following a drift moves the phase by a slow rate change, never a step: the Linux playout's single dropped or
/// repeated sample was a 0.13 rad step (0.026 rad a ms once spread over 5 ms, 0.007 over 20 ms); the resampler at
/// most 0.1 % fast or slow moves a 997 Hz tone 0.006 rad a ms, and that only as the rate changes.
#[test]
fn a_drift_is_followed_without_a_phase_step() {
    for (snd, card) in [(200.0, 0.0), (-200.0, 0.0), (0.0, 200.0)] {
        let mut r = run(Kind::Pcm, 60.0);
        r.sender_ppm = snd;
        r.card_ppm = card;
        let o = simulate(r);
        eprintln!(
            "drift {snd}/{card} ppm: largest phase step {:.4} rad",
            o.max_step
        );
        assert!(o.max_step < 0.007, "{snd}/{card} ppm: {} rad", o.max_step);
        assert!(o.stats.dropped + o.stats.repeated > 400, "{:?}", o.stats);
    }
}

/// Opus, the playout and its resampler: no click, and no more noise than Opus itself puts in (−44 dB on a pure
/// tone at 128 kbit/s in 5 ms frames, `opus_alone`).
#[test]
fn the_tone_through_opus_and_the_resampler_stays_clean() {
    let mut r = run(Kind::Opus, 30.0);
    r.sender_ppm = 200.0;
    let o = simulate(r);
    report("opus, drift 200 ppm", &o);
    assert!(o.clicks.is_empty(), "{:?}", o.clicks);
    assert!(o.thd_n < -42.0, "{}", o.thd_n);
    let mut r = run(Kind::Pcm, 30.0);
    r.sender_ppm = 200.0;
    let o = simulate(r);
    report("pcm, drift 200 ppm", &o);
    assert!(o.clicks.is_empty(), "{:?}", o.clicks);
    assert!(o.thd_n < -80.0, "{}", o.thd_n);
}

/// One packet in twenty lost, so that two often go within a few packets of each other: libopus's own concealment fell
/// to near silence there and the packets after came back quieter. The playout's (the past repeated at the lag that
/// matches it) and Opus given its last packet again leave no click, for Opus and PCM alike, past the start.
#[test]
fn losses_close_together_are_concealed_without_a_click() {
    for kind in [Kind::Opus, Kind::Pcm] {
        let mut r = run(kind, 60.0);
        r.net = Net {
            loss: 0.05,
            ..NETEM
        };
        let o = simulate(r);
        report(
            &format!("close losses {}", ["opus", "pcm"][kind as usize]),
            &o,
        );
        assert!(o.stats.plc > 500, "{:?}", o.stats);
        assert!(o.clicks.iter().all(|&c| c < 1000), "{:?}", o.clicks);
    }
}

/// Heavy loss, with and without jitter: a lost packet with nothing after it here yet (the last of the sender's 10 ms
/// pair) is a loss, not a stall. Never a stall; with copies, as senders send them while losses come, never a click
/// past the start either. (Opus without copies clicks a few times a minute here: after two or three losses close
/// together the decoder comes back off from the encoder; PCM does not.)
#[test]
fn heavy_loss_never_stalls() {
    for kind in [Kind::Opus, Kind::Pcm] {
        for loss in [0.05, 0.1] {
            for (jitter, red) in [None, NETEM.pareto]
                .into_iter()
                .flat_map(|j| [(j, false), (j, true)])
            {
                if red && kind == Kind::Pcm {
                    continue; // PCM never carries copies: they don't fit a datagram.
                }
                let mut r = run(kind, 60.0);
                r.sender_ppm = 200.0;
                r.red = red;
                r.net = Net {
                    loss,
                    pareto: jitter,
                    ..NETEM
                };
                let o = simulate(r);
                let name = format!(
                    "{} loss {loss} jitter {} copies {red}",
                    ["opus", "pcm"][kind as usize],
                    jitter.is_some()
                );
                report(&name, &o);
                assert_eq!(
                    (o.stats.underruns, o.card_underruns),
                    (0, 0),
                    "{name}: {:?}",
                    o.stats
                );
                if red || kind == Kind::Pcm {
                    assert!(o.clicks.iter().all(|&c| c < 1000), "{name}: {:?}", o.clicks);
                }
            }
        }
    }
}

/// netem's `delay 5ms 10ms distribution pareto loss 1%` with the sender 200 ppm fast: packets reordered, late and
/// lost. A lost packet is concealed (a click on a pure tone, more often than not), a late one too, once; nothing
/// else clicks, the card never runs dry, and the delay stays within the worst lag and the rest.
#[test]
fn netem_jitter_loss_and_reordering() {
    for kind in [Kind::Opus, Kind::Pcm, Kind::Clock] {
        let mut r = run(kind, 120.0);
        r.sender_ppm = 200.0;
        r.net = NETEM;
        let o = simulate(r);
        report(
            &format!("netem {}", ["opus", "pcm", "clock"][kind as usize]),
            &o,
        );
        assert_eq!(o.card_underruns, 0);
        assert!(
            o.clicks.len() as u32 <= o.stats.plc,
            "{} > {}",
            o.clicks.len(),
            o.stats.plc
        );
        // Late or stalled: one packet in 500 at most (24 000 sent).
        assert!(o.stats.late + o.stats.underruns <= 48, "{:?}", o.stats);
        if kind == Kind::Clock {
            assert!(o.delay_max < 105.0, "{}", o.delay_max);
        }
    }
    // Without the loss, nothing but the few late ones (and what makes up for them) is concealed.
    let mut r = run(Kind::Clock, 120.0);
    r.sender_ppm = 200.0;
    r.net = Net { loss: 0.0, ..NETEM };
    let o = simulate(r);
    report("netem without loss", &o);
    assert!(
        o.clicks.len() as u32 <= o.stats.plc,
        "{} > {}",
        o.clicks.len(),
        o.stats.plc
    );
    assert!(o.stats.late + o.stats.underruns <= 48, "{:?}", o.stats);
}

/// The same network with copies of n−2 and n−4 in each packet: nearly every lost frame is played from a copy, so
/// far fewer are concealed and far fewer click. While losses come the delay also covers the nearest copy's 10 ms
/// wait, so what is still concealed is what the same network without loss conceals: packets later than the delay.
#[test]
fn netem_with_copies_repairs_the_lost_frames() {
    let mut r = run(Kind::Opus, 120.0);
    r.sender_ppm = 200.0;
    r.net = NETEM;
    let without = simulate(r);
    r.red = true;
    let with = simulate(r);
    r.red = false;
    r.net = Net { loss: 0.0, ..NETEM };
    let clean = simulate(r);
    report("netem opus", &without);
    report("netem opus, copies", &with);
    report("netem opus, no loss", &clean);
    assert!(
        with.stats.plc <= clean.stats.plc + 3,
        "{} vs {} with nothing lost",
        with.stats.plc,
        clean.stats.plc
    );
    // (The copies' wait itself: `a_gap_raises_the_delay_by_the_copies_wait`. Against other runs the delay at the end
    // is no measure of it: each holds the lags of its own late packets for a minute.)
    assert_eq!(with.card_underruns, 0);
    // About 240 of 24 000 are lost on the way.
    assert!(with.stats.repaired >= 200, "{:?}", with.stats);
    assert!(
        with.stats.plc * 4 <= without.stats.plc,
        "{} vs {}",
        with.stats.plc,
        without.stats.plc
    );
    assert!(
        with.clicks.len() * 4 <= without.clicks.len().max(4),
        "{} vs {}",
        with.clicks.len(),
        without.clicks.len()
    );
}

/// Opus of 5, 10, 20 and 40 ms (a Mac sends 20 ms; luch-recv and the web receiver once took every packet for 5 ms):
/// each packet plays whole, at its own length. A clean network: not a click, nothing concealed. Netem's jitter
/// without loss: a few late packets concealed (fewer than with 5 ms), the card never dry; a concealment of 20 ms or
/// more of Opus is heard (libopus takes that long to come back after a gap). With 1 % lost, copies (n−1 and n−2 for
/// 10 ms, n−1 for longer) take the place of most of what would be concealed.
#[test]
fn opus_of_longer_frames_plays_each_packet_whole() {
    for ms in [5usize, 10, 20, 40] {
        let mut r = run(Kind::Opus, 60.0);
        r.frame = RATE as usize * ms / 1000;
        r.sender_ppm = 100.0;
        r.sends = ((ms * 1000) as f64, 0.0);
        let clean = simulate(r);
        report(&format!("{ms} ms opus, clean"), &clean);
        assert!(clean.clicks.is_empty(), "{ms} ms: {:?}", clean.clicks);
        assert_eq!(
            (clean.stats.underruns, clean.stats.plc, clean.card_underruns),
            (0, 0, 0),
            "{ms} ms"
        );
        // The encoder itself: -43 dB at 5 ms (`the_tone_through_opus_and_the_resampler_stays_clean`).
        assert!(clean.thd_n < -40.0, "{ms} ms: {}", clean.thd_n);

        r.net = Net { loss: 0.0, ..NETEM };
        let jitter = simulate(r);
        report(&format!("{ms} ms opus, netem without loss"), &jitter);
        assert_eq!(jitter.card_underruns, 0, "{ms} ms");
        assert!(jitter.stats.plc <= 25, "{ms} ms: {:?}", jitter.stats);
        assert!(jitter.clicks.len() as u32 <= jitter.stats.plc, "{ms} ms");

        r.net = NETEM;
        let without = simulate(r);
        r.red = true;
        let with = simulate(r);
        report(&format!("{ms} ms opus, netem"), &without);
        report(&format!("{ms} ms opus, netem, copies"), &with);
        assert_eq!(with.card_underruns, 0, "{ms} ms");
        assert!(with.clicks.len() <= 1, "{ms} ms: {:?}", with.clicks);
        assert!(without.stats.plc > 0, "{ms} ms");
        assert!(with.stats.repaired > 0, "{ms} ms");
        assert!(
            with.stats.plc * 3 <= without.stats.plc + jitter.stats.plc,
            "{ms} ms: {} vs {}",
            with.stats.plc,
            without.stats.plc
        );
    }
}

/// While losses come the delay also covers the wait for a lost frame's nearest copy (10 ms with copies of n−2 and
/// n−4 in 5 ms frames), and only then: on one steady stream, a frame lost raises the delay by that at once.
#[test]
fn a_gap_raises_the_delay_by_the_copies_wait() {
    let mut p = Playout::new(Box::new(Floats), 5_000);
    let frame: Vec<u8> = (0..FRAME * 2).flat_map(|_| 0.1f32.to_le_bytes()).collect();
    let mut out = vec![0f32; 2 * FRAME];
    let mut before = 0.0;
    for k in 0..800u32 {
        let now = 1_000_000 + k as u64 * 5000;
        // Frame 600 is lost, and the copies it carried with it.
        if k != 600 {
            p.push(k, k * 5000, &frame, now);
            for c in [2, 4].iter().filter_map(|&b| k.checked_sub(b)) {
                p.repair(c, c * 5000, &frame, now);
            }
        }
        p.render(&mut out, now, 0);
        if k == 599 {
            before = p.stats.target_ms;
        }
    }
    assert_eq!((p.stats.repaired, p.stats.underruns), (1, 0));
    assert!(
        (p.stats.target_ms - before - 10.0).abs() < 0.1,
        "{} after the gap, {before} before",
        p.stats.target_ms
    );
}

/// What a copy does to the playout, frame by frame: it fills a frame not had, counted once; the frame itself coming
/// after it is neither played twice nor counted as repaired; a copy of a frame already here does nothing; one whose
/// time has gone by is late.
#[test]
fn a_copy_takes_the_place_of_a_lost_frame_and_only_then() {
    let mut p = Playout::new(Box::new(Floats), 5_000);
    let frame = |v: f32| -> Vec<u8> { (0..FRAME * 2).flat_map(|_| v.to_le_bytes()).collect() };
    let t0 = 1_000_000u64;
    for k in 0..4u32 {
        p.push(k, k * 5000, &frame(0.1), t0 + k as u64 * 5000);
    }
    // 4 lost, 5 came: 4 from a copy, then its own (reordered) packet: nothing more.
    p.push(5, 25_000, &frame(0.1), t0 + 25_000);
    p.repair(4, 20_000, &frame(0.4), t0 + 25_000);
    p.repair(4, 20_000, &frame(0.9), t0 + 30_000);
    assert_eq!(p.stats.repaired, 1);
    assert_eq!(
        p.packets[&4].data.as_deref(),
        Some(&frame(0.4)[..]),
        "the first copy"
    );
    p.repair(3, 15_000, &frame(0.9), t0 + 25_000);
    assert_eq!(
        p.packets[&3].data.as_deref(),
        Some(&frame(0.1)[..]),
        "had: untouched"
    );
    // 7 lost and its copy came, then 7 itself after all: not repaired.
    p.push(8, 40_000, &frame(0.1), t0 + 40_000);
    p.repair(7, 35_000, &frame(0.1), t0 + 40_000);
    assert_eq!(p.stats.repaired, 2);
    p.push(7, 35_000, &frame(0.1), t0 + 41_000);
    assert_eq!(p.stats.repaired, 1);
    // Too far back, or ahead of everything: no copy.
    p.repair(u32::MAX, 0, &frame(0.1), t0 + 41_000); // nine back from 8
    p.repair(9, 45_000, &frame(0.1), t0 + 41_000);
    assert!(!p.packets.contains_key(&9));
    // Play it all; then a copy of 6, which was concealed, is late.
    let mut out = vec![0f32; 2 * FRAME];
    for i in 0..40 {
        p.render(&mut out, t0 + i * 5000, 0);
    }
    let plc = p.stats.plc;
    assert!(p.next.is_some_and(|n| n > 6), "{:?}", p.next);
    let late = p.stats.late;
    p.repair(6, 30_000, &frame(0.1), t0 + 200_000);
    assert_eq!(
        (p.stats.late, p.stats.plc, p.stats.repaired),
        (late + 1, plc, 1)
    );
    assert_eq!(p.take_stats().json()["repaired"], 1);
}

/// 60 ms with nothing through every 5 s for the first 30 s: the first stall is concealed, the delay rising at once by
/// its length, held for a minute, so the four after it are played through; a minute after the last it comes back
/// down by 1 ms a second. (With a stall held only 20 ms past the p95, each of the five ran dry.)
#[test]
fn stalls_raise_the_delay_at_once_and_it_comes_back_down() {
    let mut r = run(Kind::Clock, 200.0);
    r.net.stalls = Some((5e6, 60_000.0, 30e6));
    let o = simulate(r);
    report("stalls", &o);
    let clean = simulate(run(Kind::Clock, 200.0));
    assert_eq!(o.stats.underruns, 1);
    assert!(o.clicks.len() <= 2, "{:?}", o.clicks);
    assert!(o.delay_max < 120.0, "{}", o.delay_max);
    assert!(
        o.delay_end < clean.delay_end + 2.0,
        "{} vs {}",
        o.delay_end,
        clean.delay_end
    );
}

/// One stall of 60 to 150 ms (shorter than a pause), then all of it at once: concealed, silent, and the sound comes
/// back. The lag of the packet that ended it raised the delay past a frame, to be made up while the sound was already
/// silent; that waited for good, and the sound never came back (the packets piled up and were thrown away).
#[test]
fn after_a_single_stall_the_sound_comes_back() {
    for len in [60_000.0, 100_000.0, 150_000.0] {
        let mut r = run(Kind::Clock, 40.0);
        r.net.outage = Some((10e6, len, true));
        let o = simulate(r);
        report(&format!("one stall of {} ms", len / 1000.0), &o);
        assert_eq!((o.stats.underruns, o.card_underruns), (1, 0));
        assert!(o.stats.overflow_dropped < 40, "{:?}", o.stats);
        assert!(o.delay_end > 0.0, "nothing heard in the last 10 s");
        assert!(o.clicks.len() <= 2, "{:?}", o.clicks);
    }
}

/// One stall of 150 ms, then all of it at once: its length is held for a minute (the next one as long is played
/// through, `a_stall_is_played_through_once_its_length_is_held`), and no more: the burst is one arrival, which leaves
/// the p95 where it was (with its 30 packets counted one by one, their lags were the window's p95). 20 to 30 s later
/// the allowance is the stall, give or take a packet, and the sound that much further behind than the allowance of a
/// clean network (the first minute's 10 ms) leaves it.
#[test]
fn a_stall_is_held_as_long_as_it_was() {
    let clean = simulate(run(Kind::Clock, 40.0));
    let mut r = run(Kind::Clock, 40.0);
    r.net.outage = Some((10e6, 150_000.0, true));
    let o = simulate(r);
    report("one stall of 150 ms, held", &o);
    let (held, was) = (
        o.allowance.last().unwrap().1,
        clean.allowance.last().unwrap().1,
    );
    assert!(held > 150.0 && held < 160.0, "{held}");
    assert!(
        (o.delay_end - clean.delay_end - (held - was)).abs() < 3.0,
        "{} vs {}",
        o.delay_end,
        clean.delay_end
    );
}

/// Wi-Fi that stalls, as a Mac's did on real runs (nothing through for 40 to 420 ms every few seconds, then all of it
/// at once; 4 ms on the way otherwise): here 80 to 250 ms every 5 to 20 s for 90 s, then 150 s without one. Opus of
/// 5, 10 and 20 ms with copies and without, and PCM, each packet sent as it is made.
///
/// The first stall runs the sound dry: nothing was there to play. Its length is then held for a minute as a late
/// packet's lag is, so the stalls after it that are no longer are played through: no underrun, no skip, no click.
/// The allowance is no more than the longest stall of the last minute needs; a minute after the last one it falls.
///
/// Before, a stall's lag was held only 20 ms past the p95: every stall ran it dry, and its burst was skipped or
/// started afresh, with clicks each time.
#[test]
fn a_stall_is_played_through_once_its_length_is_held() {
    const WIFI: (f64, u64) = (90e6, 23);
    const SECS: f64 = 240.0;
    let st = wifi_stalls(WIFI);
    let hold = HOLD_US;
    // The stalls longer than any of the minute before: only these may run the sound dry.
    let longest = |i: usize| {
        st[..i]
            .iter()
            .filter(|p| st[i].1 - p.1 < hold)
            .map(|p| p.1 - p.0)
            .fold(0.0, f64::max)
    };
    let records: Vec<usize> = (0..st.len())
        .filter(|&i| st[i].1 - st[i].0 > longest(i))
        .collect();
    // The longest of the last minute's stalls, held after the last.
    let last = *st.last().unwrap();
    let held = *st
        .iter()
        .filter(|p| last.1 - p.1 < hold)
        .max_by(|a, b| (a.1 - a.0).total_cmp(&(b.1 - b.0)))
        .unwrap();
    let held_ms = (held.1 - held.0) / 1000.0;
    let mut cases = vec![(Kind::Pcm, 5usize, false)];
    for ms in [5, 10, 20] {
        cases.extend([(Kind::Opus, ms, false), (Kind::Opus, ms, true)]);
    }
    let mut bad = Vec::new();
    for (kind, ms, red) in cases {
        let mut r = run(kind, SECS);
        r.frame = RATE as usize * ms / 1000;
        r.sends = ((ms * 1000) as f64, 0.0);
        r.sender_ppm = 50.0;
        r.red = red;
        r.net = Net {
            base_us: 4_000.0,
            jitter_us: 500.0,
            wifi: Some(WIFI),
            ..CLEAN
        };
        let o = simulate(r);
        let name = format!(
            "{} {ms} ms{}",
            ["opus", "pcm"][kind as usize],
            if red { " with copies" } else { "" }
        );
        report(&name, &o);
        // Within a stall that was the longest of its minute, or just after it (s).
        let in_record = |t: f64| {
            records
                .iter()
                .any(|&i| t * 1e6 > st[i].0 && t * 1e6 < st[i].1 + 300e3)
        };
        let stray_dry: Vec<f64> = o
            .dry_at
            .iter()
            .cloned()
            .filter(|&t| !in_record(t))
            .collect();
        // (The first resync is the start.)
        let stray_resyncs: Vec<f64> = o.resync_at[1..]
            .iter()
            .cloned()
            .filter(|&t| !in_record(t))
            .collect();
        let stray_clicks: Vec<f64> = o
            .clicks
            .iter()
            .map(|&k| k as f64 / 1000.0)
            .filter(|&t| t > 1.0 && !in_record(t))
            .collect();
        let at = |s: f64| {
            o.allowance
                .iter()
                .find(|a| a.0 >= s)
                .map_or(f64::NAN, |a| a.1)
        };
        // Every second from just after the first stall: the allowance covers the longest stall of the minute before
        // (give or take the sender's clock drifting against the lags held: 3 ms a minute at 50 ppm), and is no more
        // than what any stall needed: it, a packet (the stall may have begun as one was sent), 15 ms (the jitter,
        // a packet's hold), with copies the wait for one; less 1 ms a second once its minute is over.
        let extra = ms as f64 + 15.0 + if red { 20.0 } else { 0.0 };
        let mut off = Vec::new();
        let mut t = st[0].1 + 1e6;
        while t < SECS * 1e6 {
            let lo = st
                .iter()
                .filter(|p| p.1 < t - 0.5e6 && t - p.1 < hold)
                .map(|p| (p.1 - p.0) / 1000.0)
                .fold(0.0, f64::max);
            let hi = st
                .iter()
                .filter(|p| p.1 < t)
                .map(|p| {
                    (p.1 - p.0) / 1000.0 + extra
                        - ((t - p.1 - hold) / 1000.0 - 500.0).max(0.0) / 1000.0
                })
                .fold(extra, f64::max);
            let a = at(t / 1e6);
            if a < lo - 3.0 || a > hi {
                off.push((t / 1e6, a, lo, hi));
            }
            t += 1e6;
        }
        // The longest of the last minute's, held until its minute is over, then let go.
        let ending = at((held.1 + hold) / 1e6 - 1.0);
        let end = o.allowance.last().unwrap().1;
        let line = format!(
            "{name}: {} stalls, {} longest of their minute, underruns at {:?}, resyncs at {:?}, {} clicks, stray: \
             {stray_dry:?} dry, {stray_resyncs:?} resyncs, {stray_clicks:?} clicks; allowance {:.1} ms after the \
             last stall (the longest of its minute {held_ms:.1}), {ending:.1} as its hold ends, {end:.1} at the end; \
             off its bounds at (s, ms, lo, hi) {:?}",
            st.len(),
            records.len(),
            o.dry_at,
            o.resync_at,
            o.clicks.len(),
            at(last.1 / 1e6 + 1.0),
            &off[..off.len().min(5)],
        );
        let ok = stray_dry.is_empty()
            && stray_resyncs.is_empty()
            && stray_clicks.is_empty()
            && o.card_underruns as usize <= records.len()
            && off.is_empty()
            && ending > held_ms
            && end < ending - 50.0;
        if ok {
            eprintln!("{line}");
        } else {
            eprintln!("FAILED {line}");
            bad.push(line);
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

/// 300 ms with nothing through, then all of it at once; and a sender silent for a second. Each is concealed, then
/// silent, and the sound starts again from what is due. After the burst, a stall: its length is held, up to 250 ms,
/// and the sound starts again that far behind (what of the burst is older is dropped), not 300 ms behind, nor at the
/// delay from before to jump to the hold a window later. After the silent sender, with the delay it had before: what
/// comes after a silence is no later than ever.
#[test]
fn after_an_outage_the_sound_starts_again_where_it_should() {
    let clean = simulate(run(Kind::Clock, 40.0));
    for (name, delivered, len, held) in [
        ("burst", true, 300_000.0, STALL_MAX_US / 1000.0),
        ("silent sender", false, 1e6, 0.0),
    ] {
        let mut r = run(Kind::Clock, 40.0);
        r.net.outage = Some((10e6, len, delivered));
        let o = simulate(r);
        report(name, &o);
        assert_eq!((o.stats.underruns, o.stats.resyncs), (1, 2));
        // The 50 ms of the burst past the hold: 10 packets, give or take the concealment's frames.
        assert!(
            !delivered || (5..=15).contains(&o.stats.overflow_dropped),
            "{:?}",
            o.stats
        );
        assert!(o.clicks.len() <= 2, "{:?}", o.clicks);
        // The allowance: the stall's hold, or a clean network's (the first minute's 10 ms); the sound that much
        // behind.
        let (now, was) = (
            o.allowance.last().unwrap().1,
            clean.allowance.last().unwrap().1,
        );
        assert!((now - held.max(was)).abs() < 1.0, "{name}: {now} vs {was}");
        assert!(
            (o.delay_end - clean.delay_end - (now - was)).abs() < 3.0,
            "{name}: {} vs {}",
            o.delay_end,
            clean.delay_end
        );
    }
}

/// The speakers' thread held up for 100 ms: the sound behind by that much is skipped at once, with fades, rather
/// than slowly.
#[test]
fn far_too_much_delay_is_skipped_with_fades() {
    let clean = simulate(run(Kind::Clock, 40.0));
    let mut r = run(Kind::Clock, 40.0);
    r.card_pause = Some((10e6, 100_000.0));
    let o = simulate(r);
    report("card held up", &o);
    assert_eq!((o.stats.resyncs, o.stats.underruns), (2, 0));
    assert!(o.stats.overflow_dropped >= 10, "{:?}", o.stats);
    // The card's own gap is a click or two; the skip after it is faded.
    assert!(o.clicks.len() <= 3, "{:?}", o.clicks);
    assert!(
        (o.delay_end - clean.delay_end).abs() < 3.0,
        "{} vs {}",
        o.delay_end,
        clean.delay_end
    );
}

/// Opus's sound of a packet starts its pre-skip (2.5 ms) before the packet's pts, so the packet is due that much
/// sooner than its lag says. Over the same arrivals (the sender's timer up to 9 ms late on each send) Opus is concealed
/// no more than PCM: never. (With the delay not covering the pre-skip: 143 times in 30 s on a 128-frame period, every
/// packet a little later than the lag held.)
#[test]
fn opus_is_due_its_pre_skip_sooner() {
    for period in [480, 128] {
        for kind in [Kind::Opus, Kind::Pcm] {
            let mut r = run(kind, 30.0);
            r.period = period;
            r.sends = (10_000.0, 9_000.0);
            r.net.base_us = 300.0;
            let o = simulate(r);
            let name = format!(
                "timer 0-9 ms, {}, period {period}",
                ["opus", "pcm"][kind as usize]
            );
            report(&name, &o);
            assert_eq!(
                (
                    o.stats.plc,
                    o.stats.late,
                    o.stats.underruns,
                    o.card_underruns
                ),
                (0, 0, 0, 0),
                "{name}: {:?}",
                o.stats
            );
        }
    }
}

/// Copies on a network that loses nothing change nothing: the same arrivals (the sender's timer up to 9 ms late on
/// each send) with and without copies play the same samples, with the same counters. No copy is played, the copies'
/// wait is never added (no gap in the sequence), and a copy is neither measured nor taken for a frame.
#[test]
fn copies_on_a_lossless_network_change_nothing() {
    for period in [480, 128] {
        let mut r = run(Kind::Opus, 30.0);
        r.period = period;
        r.sends = (10_000.0, 9_000.0);
        r.net.base_us = 300.0;
        let plain = simulate(r);
        r.red = true;
        let with = simulate(r);
        report(&format!("timer 0-9 ms, period {period}"), &plain);
        report(&format!("timer 0-9 ms, period {period}, copies"), &with);
        assert_eq!(with.stats.repaired, 0);
        assert_eq!(with.stats, plain.stats);
        assert!(with.out == plain.out, "period {period}: the sound differs");
    }
}

/// A capture source that cuts 20 ms buffers into 5 ms PCM frames and sends the four at once, each send up to 9 ms
/// late: the first of each four comes 15 ms behind its pts more than the last. Nothing is concealed, nothing stalls,
/// and the sound is no further behind than the four's spread needs. (With a margin of 1 ms, one packet 0.1 ms past
/// the lag held was concealed on a 128-frame period: the delay had just risen, and the sound was 1 ms short of it.)
#[test]
fn four_frames_at_once_every_20_ms_are_never_concealed() {
    for (period, most) in [(480, 50.0), (128, 36.0)] {
        let mut r = run(Kind::Pcm, 30.0);
        r.period = period;
        r.sends = (20_000.0, 9_000.0);
        r.net.base_us = 300.0;
        let o = simulate(r);
        report(&format!("pcm four at once, period {period}"), &o);
        assert_eq!(
            (
                o.stats.plc,
                o.stats.underruns,
                o.stats.late,
                o.card_underruns
            ),
            (0, 0, 0, 0),
            "period {period}: {:?}",
            o.stats
        );
        assert!(o.clicks.is_empty(), "{:?}", o.clicks);
        assert!(
            (o.stats.audio_ms_p99 as f64) < most,
            "period {period}: {} >= {most} ms",
            o.stats.audio_ms_p99
        );
    }
}

/// The old way, on the same streams: the numbers the playout is measured against.
#[test]
fn the_old_way_for_comparison() {
    for (name, net, snd) in [
        ("clean", CLEAN, 0.0),
        ("drift +200", CLEAN, 200.0),
        ("drift -200", CLEAN, -200.0),
        ("netem", NETEM, 200.0),
        ("netem without loss", Net { loss: 0.0, ..NETEM }, 200.0),
    ] {
        let mut r = run(Kind::Clock, 120.0);
        r.net = net;
        r.sender_ppm = snd;
        r.old = true;
        let o = simulate(r);
        report(&format!("old {name}"), &o);
    }
    let mut r = run(Kind::Opus, 120.0);
    r.net = NETEM;
    r.sender_ppm = 200.0;
    r.old = true;
    report("old netem opus", &simulate(r));
}

#[test]
fn opus_alone() {
    let mut e = crate::opus::Encoder::new(2, 128_000).unwrap();
    let mut d = crate::opus::Decoder::new(2).unwrap();
    d.config(&e.head());
    let (mut out, mut buf, mut tmp) = (Vec::new(), [0u8; 1500], Vec::new());
    for k in 0..400 {
        let pcm: Vec<f32> = (0..FRAME)
            .flat_map(|i| {
                let t = (k * FRAME + i) as f64 / RATE as f64;
                let v = LEVEL * (2.0 * std::f64::consts::PI * TONE * t).sin() as f32;
                [v, v]
            })
            .collect();
        let n = e.encode(&pcm, &mut buf).unwrap();
        d.decode(Some(&buf[..n]), &mut tmp);
        out.extend_from_slice(&tmp);
    }
    let l = left(&out);
    let c = clicks(&l);
    eprintln!(
        "opus alone: {} clicks, THD+N {:.1} dB",
        c.len(),
        thd_n(&l, &c)
    );
    assert!(c.is_empty());
}

/// The research's measure (research/audio-crackle-2026-12.md): ten minutes of netem's `delay 5ms 10ms distribution
/// pareto loss 1%` with the sender 200 ppm fast, Opus, the playout against the old way, on IAudioClient's 10 ms and
/// IAudioClient3's 128-frame periods, with and without copies (red.rs). Numbers only: `cargo test --release ten_minutes -- --ignored --nocapture`.
#[test]
#[ignore]
fn ten_minutes_of_netem() {
    for (name, old, period, loss, red) in [
        ("playout, 480", false, 480, 0.01, false),
        ("playout, 480, copies", false, 480, 0.01, true),
        ("playout, 128", false, 128, 0.01, false),
        ("playout, 128, copies", false, 128, 0.01, true),
        ("old, 480", true, 480, 0.01, false),
        ("playout, 480, no loss", false, 480, 0.0, false),
        ("old, 480, no loss", true, 480, 0.0, false),
    ] {
        for kind in [Kind::Opus, Kind::Clock] {
            let mut r = run(kind, 600.0);
            r.sender_ppm = 200.0;
            r.net = Net { loss, ..NETEM };
            r.period = period;
            r.old = old;
            r.red = red;
            report(
                &format!("10 min {name} {}", ["opus", "pcm", "clock"][kind as usize]),
                &simulate(r),
            );
        }
    }
    for (name, snd) in [("old drift +200", 200.0), ("old drift -200", -200.0)] {
        let mut r = run(Kind::Clock, 600.0);
        r.sender_ppm = snd;
        r.old = true;
        report(&format!("10 min {name}"), &simulate(r));
    }
}
