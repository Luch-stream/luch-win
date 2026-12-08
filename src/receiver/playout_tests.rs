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
    /// Lost (`loss`) only from this many µs in: a network that starts losing while the sound plays.
    loss_from_us: f64,
    /// netem's `delay 5ms 10ms distribution pareto`: Pareto (α 3) scaled to this mean and deviation, clipped at 0
    /// and at `cap_us`.
    pareto: Option<(f64, f64, f64)>,
    loss: f64,
    /// Every `.0` µs until `.2`, nothing gets through for `.1` µs; what was sent meanwhile comes at once after.
    stalls: Option<(f64, f64, f64)>,
    /// From `.0` µs for `.1` µs nothing gets through; with `.2` what was sent comes at once after, else it is lost
    /// (a sender that stopped sending).
    outage: Option<(f64, f64, bool)>,
    /// Frame `.0` this many µs (`.1`) longer on the way.
    late: Option<(usize, f64)>,
    /// Up to this much more on the way, uniform (µs).
    jitter_us: f64,
    /// A Mac's Wi-Fi as real runs showed it, for `.0` s (seeded with `.1`): nothing through for 40 to 80 ms every
    /// 0.3 to 1.2 s, for 150 to 250 ms every 10 to 20 s, what was held back coming at the stall's end in a burst, 50 µs
    /// apart (`wifi`). The same stalls as luch-recv's tests for the same seed.
    wifi: Option<(f64, u64)>,
}

/// luch-recv's test generator (xorshift), for the same Wi-Fi stalls as its tests.
struct Xorshift(u64);

impl Xorshift {
    fn next(&mut self) -> f64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 11) as f64 / (1u64 << 53) as f64
    }
}

/// `Net::wifi`'s stalls: (from, to), µs from the start.
fn wifi((secs, seed): (f64, u64)) -> Vec<(f64, f64)> {
    let mut v = Vec::new();
    let mut rng = Xorshift(seed);
    let (mut t, mut long) = (0.0, 10e6 * rng.next());
    while t < secs * 1e6 {
        let len = if t >= long {
            long = t + 10e6 + 10e6 * rng.next();
            150e3 + 100e3 * rng.next()
        } else {
            40e3 + 40e3 * rng.next()
        };
        v.push((t, t + len));
        t += len + 300e3 + 900e3 * rng.next();
    }
    v.retain(|s| s.0 > 0.0);
    v
}

const CLEAN: Net = Net {
    base_us: 2_000.0,
    loss_from_us: 0.0,
    pareto: None,
    loss: 0.0,
    stalls: None,
    outage: None,
    late: None,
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
    /// Opus decoded by `Knowing`: for a packet that never came the decoder is given that very packet, so that what is
    /// heard after a loss is the playout's alone, not libopus coming back from it.
    knowing: bool,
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
    /// The lag allowed over the floor (the network's share of the delay), ms, every 10 ms: (s, ms).
    allowance: Vec<(f64, f64)>,
    /// How far behind its arrival the sound was heard (the playout's `audio_ms`), each time the card asked, ms.
    heard: Vec<f32>,
}

struct Codecs;

/// Opus whose decoder is never without a packet: for one that never came it is given that very packet (its output
/// unused), as no real receiver can be. What is left after a loss is then the playout's own concealment and splices;
/// a real decoder given the last packet again comes back off in phase for 5 to 30 ms on its own (`opus_alone`).
struct Knowing {
    dec: crate::opus::Decoder,
    /// Every packet sent, in order, and where each one's bytes are in it.
    sent: Vec<Vec<u8>>,
    at: std::collections::HashMap<Vec<u8>, Vec<usize>>,
    last: Option<usize>,
    spare: Vec<f32>,
}

impl Knowing {
    fn new(sent: Vec<Vec<u8>>) -> Self {
        let mut at: std::collections::HashMap<Vec<u8>, Vec<usize>> = Default::default();
        for (i, p) in sent.iter().enumerate() {
            at.entry(p.clone()).or_default().push(i);
        }
        Knowing {
            dec: crate::opus::Decoder::new(2).unwrap(),
            sent,
            at,
            last: None,
            spare: Vec::new(),
        }
    }
}

impl Codec for Knowing {
    fn config(&mut self, head: &[u8]) {
        self.dec.config(head);
    }
    fn decode(&mut self, p: Option<&[u8]>, out: &mut Vec<f32>) {
        // The packets are decoded in order: the first sent with these bytes after the last decoded (a steady tone
        // may encode alike now and then).
        let after = |i: usize| self.last.is_none_or(|l| i > l);
        match p {
            Some(p) => {
                self.last = self.at[p].iter().copied().find(|&i| after(i));
                self.dec.decode(Some(p), out);
            }
            None => {
                let next = self.last.map_or(0, |l| l + 1);
                self.last = Some(next);
                if let Some(q) = self.sent.get(next) {
                    self.dec.decode(Some(q), &mut self.spare);
                }
                out.clear();
            }
        }
    }
    fn lead(&self) -> usize {
        self.dec.lead()
    }
    fn delay(&self) -> usize {
        self.dec.delay()
    }
}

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
    let wifi = r.net.wifi.map(wifi).unwrap_or_default();
    let mut burst = 0u32;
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
        if rng.next() < r.net.loss && pts - start_us >= r.net.loss_from_us {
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
        // Held back by a stall that the packet's way crosses: out at its end, behind those before it (as luch-recv's
        // tests hold them).
        if let Some(&(_, to)) = wifi
            .iter()
            .find(|&&(from, to)| at - start_us > from && sent - start_us < to)
        {
            if at - start_us < to {
                burst += 1;
            }
            at = at.max(start_us + to + r.net.base_us + 50.0 * burst as f64);
        } else {
            burst = 0;
        }
        if r.net.late.is_some_and(|l| l.0 == k) {
            at += r.net.late.unwrap().1;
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

    let tuning = TUNING.with(|c| c.get());
    let codec: Box<dyn Codec> = if r.knowing && r.kind == Kind::Opus {
        Box::new(Knowing::new(
            sent_frames.iter().map(|f| f.2.clone()).collect(),
        ))
    } else {
        Codecs::decoder(r.kind)
    };
    let mut play = Playout::new(codec, (r.frame as u64 * 1_000_000 / RATE as u64) as u32)
        .with_tuning(tuning.0, tuning.1, tuning.2);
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
    let mut allowance = Vec::new();
    let mut heard = Vec::new();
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
            if allowance.last().is_none_or(|&(l, _)| t - l >= 0.01) {
                allowance.push((t, play.allow.unwrap_or(0.0) / 1000.0));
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
            heard.extend_from_slice(&play.heard);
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
        allowance,
        heard,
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
    loss_from_us: 0.0,
    pareto: Some((5_000.0, 10_000.0, 45_000.0)),
    loss: 0.01,
    stalls: None,
    outage: None,
    late: None,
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
        knowing: false,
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
/// up to 10 ms waiting for its card's period, the network's 2 ms, the lags' spread (two frames a period: 5 ms), a
/// card period decoded at once, the splice's 2 ms look ahead, the margin, and a period and a half in the card: 42 ms
/// on IAudioClient's 10 ms period, 26 on IAudioClient3's 128 frames (the old way: 30, clicking at any jitter).
#[test]
fn a_clean_network_plays_a_clean_tone_close_behind() {
    for (period, most) in [(480, 43.0), (128, 27.0)] {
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
        // The rate follows the difference (positive: played faster): the samples taken out over the run are that
        // much, give or take the delay's own change and what stretches put in. The delay follows the floor, which the
        // sender's 10 ms sends move: as its clock slides against them, the lags drift by up to 5 ms and jump back,
        // every 25 s at 200 ppm. Jumping down, the floor follows at once and the rate takes up the 5 ms; up (the
        // sender slow), a pair comes 5 ms later than the floor says, waited for with a stretch, and half a second
        // later the floor goes up. (The lags' hold took that up before December 2026: the rate over the last 30 s
        // was the difference to 20 ppm, and the delay never more than 60 ms.)
        let want = snd - card;
        let slipped = o.stats.dropped as f64 - o.stats.repeated as f64;
        let want = want * 1e-6 * RATE as f64 * 120.0;
        let stretched = o.stats.stretched as f64 * MAX_LAG as f64;
        assert!(
            slipped > want - 300.0 && slipped < want + 300.0 + stretched,
            "{slipped} vs {want}"
        );
        assert!(o.delay_max < 75.0, "{}", o.delay_max);
    }
}

/// Following a drift moves the phase by a slow rate change, never a step: the Linux playout's single dropped or
/// repeated sample was a 0.13 rad step (0.026 rad a ms once spread over 5 ms, 0.007 over 20 ms); the resampler at
/// most 0.1 % fast or slow moves a 997 Hz tone 0.006 rad a ms, and that only as the rate changes: up to 0.0125 when it
/// swings across its range, as when the floor falls back by the sender's 5 ms (0.0073 seen; 0.007 was the bound
/// while the lags were held).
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
        assert!(o.max_step < 0.01, "{snd}/{card} ppm: {} rad", o.max_step);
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
/// to near silence there and the packets after came back quieter. The playout's concealment (the past repeated at the
/// lag that matches it) leaves no click, past the start: with PCM, and with Opus whose decoder misses nothing
/// (`Knowing`), on the 1 ms blocks' 0.05 rad.
///
/// With the real decoder, given its last packet again for a lost one, libopus itself comes back off in phase for 5 to
/// 30 ms after two losses close together (up to 0.15 rad a block with the gap concealed perfectly: `opus_alone`), and
/// netem's tail past the 30 ms cap makes some of those pairs (a loss and a late packet). There, as luch-recv's own
/// Opus losses are checked (luch-linux, `opus_of_any_frame_length_conceals_or_repairs_losses`): no click and no gap
/// as luch-latency's tone detector tells them, and no block's phase step of 0.1 rad.
#[test]
fn losses_close_together_are_concealed_without_a_click() {
    for (kind, knowing) in [(Kind::Opus, true), (Kind::Pcm, false), (Kind::Opus, false)] {
        let mut r = run(kind, 60.0);
        r.net = Net {
            loss: 0.05,
            ..NETEM
        };
        r.knowing = knowing;
        let o = simulate(r);
        let name = match (kind, knowing) {
            (Kind::Pcm, _) => "close losses pcm",
            (_, true) => "close losses opus, its decoder missing nothing",
            _ => "close losses opus",
        };
        report(name, &o);
        assert!(o.stats.plc > 500, "{name}: {:?}", o.stats);
        if kind == Kind::Pcm || knowing {
            assert!(o.clicks.iter().all(|&c| c < 1000), "{name}: {:?}", o.clicks);
        } else {
            let (clicks, gaps) = steps_and_gaps(&left(&o.out));
            assert!(
                clicks.is_empty() && gaps.is_empty() && o.max_step < 0.1,
                "{name}: clicks {clicks:?} gaps {gaps:?} phase step {} rad",
                o.max_step
            );
        }
    }
}

/// Heavy loss, with and without jitter: a lost packet with nothing after it here yet (the last of the sender's 10 ms
/// pair) is waited for, the sound stretched, and concealed when the packets after it come. Never a stall, never a
/// step off the tone's course, never a gap; with copies, as senders send them while losses come, not even a move of
/// the tone's phase past the start. (Before December 2026 such a loss was concealed in its place at once.)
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
                let (clicks, gaps) = steps_and_gaps(&left(&o.out));
                assert_eq!(
                    (o.stats.underruns, o.card_underruns),
                    (0, 0),
                    "{name}: {:?}",
                    o.stats
                );
                // No step off the tone's course, no gap. A wait for a packet that was lost (a stretch, then the loss
                // concealed after all) moves the tone's phase, over the splice's 2 ms: by up to 0.12 rad, which the
                // 1 ms blocks' 0.05 rad takes for a click, and which is no step.
                assert!(
                    clicks.is_empty() && gaps.is_empty() && o.max_step < 0.15,
                    "{name}: {clicks:?} {gaps:?} {}",
                    o.max_step
                );
                if red {
                    assert!(o.clicks.iter().all(|&c| c < 1000), "{name}: {:?}", o.clicks);
                }
            }
        }
    }
}

/// netem's `delay 5ms 10ms distribution pareto loss 1%` with the sender 200 ppm fast: packets reordered, late and
/// lost. A lost packet is concealed (a click on a pure tone, more often than not), a late one too, once; nothing
/// else clicks, the card never runs dry, and the delay stays within the network's 30 ms cap and the rest. Past the
/// cap is Pareto's tail: 1 to 2.5 % of the packets come later (as luch-recv's tests find), concealed. While late
/// packets were held for a minute (until December 2026), a few dozen in 24 000 were.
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
        assert!(o.stats.late + o.stats.underruns <= 720, "{:?}", o.stats);
        if kind == Kind::Clock {
            assert!(o.delay_max < 120.0, "{}", o.delay_max);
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
    assert!(o.stats.late + o.stats.underruns <= 720, "{:?}", o.stats);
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
/// without loss: the late packets past the 30 ms cap concealed (under 3 %), the card never dry; a concealment of 20 ms or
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
        // No more noise than Opus itself puts in at this length (-43 dB at 5 ms, -39.9 at 10 ms, -44.9 at 20 and
        // 40: `opus_alone`).
        let alone = opus_alone_thd_n(r.frame, r.sender_ppm);
        assert!(
            clean.thd_n < alone + 0.5,
            "{ms} ms: {} (Opus alone {alone})",
            clean.thd_n
        );

        r.net = Net { loss: 0.0, ..NETEM };
        let jitter = simulate(r);
        report(&format!("{ms} ms opus, netem without loss"), &jitter);
        assert_eq!(jitter.card_underruns, 0, "{ms} ms");
        // (Pareto's tail past the 30 ms cap: under 3 % of the packets.)
        let sent = 60_000.0 / ms as f64;
        assert!(
            (jitter.stats.plc as f64) < sent * 0.03,
            "{ms} ms: {:?}",
            jitter.stats
        );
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
/// n−4 in 5 ms frames), and only then: on one steady stream, a frame lost raises the delay by that at once. The first
/// loss itself is waited for, stretched (`copy_to_come`), and played from its copy two packets later; before December
/// 2026 it was concealed at once, its copy coming after its time (late).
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
    assert_eq!(
        (
            p.stats.repaired,
            p.stats.late,
            p.stats.plc,
            p.stats.underruns
        ),
        (1, 0, 1, 0),
        "{:?}",
        p.stats
    );
    assert_eq!(p.stats.stretched, 1, "the wait for the copy: {:?}", p.stats);
    assert!(
        (p.stats.target_ms - before - 10.0).abs() < 0.1,
        "{} after the gap, {before} before",
        p.stats.target_ms
    );
}

/// A network that starts losing while the sound plays, with 4 to 5 ms of jitter (luch-recv's
/// `a_copy_on_its_way_is_waited_for_when_losses_begin`): the frames right behind a lost one are here before its turn,
/// its copy (two packets later) a few ms after. The delay grows by the copy's wait at once, the sound follows it
/// slowly; meanwhile the copy is waited for (stretched), not given up for a concealment and then thrown away as late.
/// Sent every 5 ms (as luchd sends) to a 128-frame card with 4 ms of jitter, none of the 12 losses was played from its
/// copy before (each copy late), against all 12 with 2 or 8 ms; now all 12, the wait (p99) 18 → 30 ms.
#[test]
fn a_copy_on_its_way_is_waited_for_when_losses_begin() {
    for (jitter_us, period) in [(4_000.0, 128), (5_000.0, 128), (4_000.0, 480)] {
        let take = |red| {
            let mut r = run(Kind::Opus, 8.0);
            r.sends = (5_000.0, 0.0);
            r.period = period;
            r.red = red;
            r.net = Net {
                loss: 0.03,
                loss_from_us: 5e6,
                jitter_us,
                ..CLEAN
            };
            simulate(r)
        };
        let (without, with) = (take(false), take(true));
        let lost = without.stats.plc - without.stats.stretched;
        let s = &with.stats;
        let name = format!(
            "{period}-frame card, jitter up to {} ms: {lost} lost, repaired {}, plc {}, stretched {}, late {}, \
             audio_ms p99 {:.1}",
            jitter_us / 1000.0,
            s.repaired,
            s.plc,
            s.stretched,
            s.late,
            s.audio_ms_p99
        );
        report(&name, &with);
        assert!(lost > 10, "{name}");
        assert_eq!(s.repaired, lost, "{name}");
        assert_eq!((s.underruns, with.card_underruns), (0, 0), "{name}");
        assert!(with.clicks.is_empty(), "{name}: {:?}", with.clicks);
        // luch-recv's bound, 30 ms of wait, and the card's cycle and a half and 2 ms on top (as the Mac's test).
        let card = 1.5 * period as f32 * 1000.0 / RATE as f32 + 2.0;
        assert!(s.audio_ms_p99 < 30.0 + card, "{name}");
    }
}

/// With copies sent, a lost frame whose copy's packet has not come is waited for (`copy_to_come`); but when that
/// packet never comes either and nothing more does (the network gone quiet, one packet behind the lost frame here),
/// the wait ends: concealed, the packet behind played, and the sound stops as any starved one does. Without the bound
/// it was stretched on without end, the packet behind it never played.
#[test]
fn a_copy_waited_for_is_given_up_when_nothing_more_comes() {
    let mut p = Playout::new(Box::new(Floats), 5_000);
    let frame: Vec<u8> = (0..FRAME * 2).flat_map(|_| 0.1f32.to_le_bytes()).collect();
    let mut out = vec![0f32; 2 * FRAME];
    let t = |k: u32| 1_000_000 + k as u64 * 5000;
    // 2 s steady with copies; frame 200 lost, then 300 lost and only 301 after it, then nothing.
    for k in 0..=301u32 {
        if k != 200 && k != 300 {
            p.push(k, k * 5000, &frame, t(k));
            for c in [2, 4].iter().filter_map(|&b| k.checked_sub(b)) {
                p.repair(c, c * 5000, &frame, t(k));
            }
        }
        p.render(&mut out, t(k), 0);
    }
    let before = p.stats;
    for k in 302..502u32 {
        p.render(&mut out, t(k), 0);
    }
    let s = &p.stats;
    let name = format!("{before:?}\n{s:?}");
    // Stretched by periods of 10 to 15 ms: up to 40 ms for the copy (red_wait and the 30 ms cap), then up to the 90 ms
    // a starved sound is concealed for, with nothing at all here.
    assert!(s.stretched - before.stretched <= 13, "{name}");
    assert!(p.packets.is_empty(), "301 played: {name}");
    assert_eq!(s.underruns - before.underruns, 1, "{name}");
    assert!(p.next.is_none(), "{name}");
}

/// What a copy does to the playout, frame by frame: it fills a frame not had, counted once; the frame itself coming
/// after it is neither played twice nor counted as repaired; a copy of a frame already here does nothing; one whose
/// time has gone by is late.
#[test]
fn a_copy_takes_the_place_of_a_lost_frame_and_only_then() {
    let mut p = Playout::new(Box::new(Floats), 5_000);
    let frame = |v: f32| -> Vec<u8> { (0..FRAME * 2).flat_map(|_| v.to_le_bytes()).collect() };
    let mut out = vec![0f32; 2 * FRAME];
    // Half a second of a steady stream first: the sound has started (it waits for 300 ms of arrivals).
    const B: u32 = 100;
    let t0 = 1_000_000u64;
    for k in 0..B {
        let t = t0 + k as u64 * 5000;
        p.push(k, k * 5000, &frame(0.1), t);
        p.render(&mut out, t, 0);
    }
    assert!(p.next.is_some(), "playing");
    let t0 = t0 + B as u64 * 5000;
    let (k, pts) = (|k: u32| B + k, |k: u32| (B + k) * 5000);
    for i in 0..4u32 {
        p.push(k(i), pts(i), &frame(0.1), t0 + i as u64 * 5000);
    }
    // 4 lost, 5 came: 4 from a copy, then its own (reordered) packet: nothing more.
    p.push(k(5), pts(5), &frame(0.1), t0 + 25_000);
    p.repair(k(4), pts(4), &frame(0.4), t0 + 25_000);
    p.repair(k(4), pts(4), &frame(0.9), t0 + 30_000);
    assert_eq!(p.stats.repaired, 1);
    // (The stream began at 0: its sequence numbers are the playout's own.)
    let at = |i: u32| k(i) as i64;
    assert_eq!(
        p.packets[&at(4)].data.as_deref(),
        Some(&frame(0.4)[..]),
        "the first copy"
    );
    p.repair(k(3), pts(3), &frame(0.9), t0 + 25_000);
    assert_eq!(
        p.packets[&at(3)].data.as_deref(),
        Some(&frame(0.1)[..]),
        "had: untouched"
    );
    // 7 lost and its copy came, then 7 itself after all: not repaired.
    p.push(k(8), pts(8), &frame(0.1), t0 + 40_000);
    p.repair(k(7), pts(7), &frame(0.1), t0 + 40_000);
    assert_eq!(p.stats.repaired, 2);
    p.push(k(7), pts(7), &frame(0.1), t0 + 41_000);
    assert_eq!(p.stats.repaired, 1);
    // Too far back, or ahead of everything: no copy.
    p.repair(k(8) - 9, pts(8) - 45_000, &frame(0.1), t0 + 41_000);
    p.repair(k(9), pts(9), &frame(0.1), t0 + 41_000);
    assert!(!p.packets.contains_key(&at(9)));
    // Play it all (and no longer: 90 ms of nothing more, and the sound stops); then a copy of 6, which was concealed,
    // is late.
    for i in 0..20 {
        p.render(&mut out, t0 + 41_000 + i * 5000, 0);
    }
    let plc = p.stats.plc;
    assert!(p.next.is_some_and(|n| n > at(6)), "{:?}", p.next);
    let late = p.stats.late;
    p.repair(k(6), pts(6), &frame(0.1), t0 + 200_000);
    assert_eq!(
        (p.stats.late, p.stats.plc, p.stats.repaired),
        (late + 1, plc, 1)
    );
    assert_eq!(p.take_stats().json()["repaired"], 1);
}

/// 60 ms with nothing through every 5 s for the first 30 s: each is stretched over (shorter than the 90 ms a
/// concealment lasts), the timeline waiting, and what it left behind is caught up by leaving out periods: no underrun,
/// no click, no gap; a minute after the last the delay is a clean network's. Before (December 2026) the first stall
/// ran the sound dry and its length was held for a minute, the four after it played through on a delay 60 ms longer.
#[test]
fn stalls_are_stretched_over_and_caught_up() {
    let mut r = run(Kind::Clock, 100.0);
    r.net.stalls = Some((5e6, 60_000.0, 30e6));
    let o = simulate(r);
    report("stalls", &o);
    let clean = simulate(run(Kind::Clock, 100.0));
    let (clicks, gaps) = steps_and_gaps(&left(&o.out));
    assert_eq!(
        (o.stats.underruns, o.card_underruns),
        (0, 0),
        "{:?}",
        o.stats
    );
    assert!(
        o.stats.stretched > 0 && o.stats.accelerated > 0,
        "{:?}",
        o.stats
    );
    assert!(clicks.is_empty() && gaps.is_empty(), "{clicks:?} {gaps:?}");
    assert!(
        (o.delay_end - clean.delay_end).abs() < 2.0,
        "{} vs {}",
        o.delay_end,
        clean.delay_end
    );
}

/// One stall of 60 to 150 ms (shorter than a pause), then all of it at once: stretched over, concealed, and the sound
/// comes back. 60 ms is shorter than a concealment lasts (90 ms): no underrun; a longer one fades out softly and
/// starts again. The lag of the packet that ended it once raised the delay past a frame, to be made up while the
/// sound was already silent; that waited for good, and the sound never came back.
#[test]
fn after_a_single_stall_the_sound_comes_back() {
    for len in [60_000.0, 100_000.0, 150_000.0] {
        let mut r = run(Kind::Clock, 40.0);
        r.net.outage = Some((10e6, len, true));
        let o = simulate(r);
        report(&format!("one stall of {} ms", len / 1000.0), &o);
        let (clicks, gaps) = steps_and_gaps(&left(&o.out));
        assert_eq!(o.card_underruns, 0);
        assert!(
            o.stats.underruns == (len > 100_000.0) as u32,
            "{len}: {:?}",
            o.stats
        );
        assert!(o.stats.overflow_dropped < 40, "{:?}", o.stats);
        assert!(o.delay_end > 0.0, "nothing heard in the last 10 s");
        assert!(clicks.is_empty(), "{clicks:?}");
        assert!(gaps.iter().all(|g| g.soft), "{gaps:?}");
    }
}

/// One packet 100 ms late in a steady stream: concealed in its place (the one after it is here) and late when it
/// comes, and it raises the delay for no more than the 2 s it is in the jitter's window: one late slot of the 60 is
/// not in their 95th percentile. Before (December 2026) its lag was held for a minute (20 ms of it past the p95).
#[test]
fn one_late_packet_is_concealed_and_not_kept_as_a_delay() {
    let clean = simulate(run(Kind::Pcm, 30.0));
    let mut r = run(Kind::Pcm, 30.0);
    r.net.late = Some((1_000, 100_000.0));
    let o = simulate(r);
    report("one packet 100 ms late", &o);
    let (clicks, gaps) = steps_and_gaps(&left(&o.out));
    assert_eq!(
        (o.stats.late, o.stats.underruns, o.stats.resyncs),
        (1, 0, 1),
        "{:?}",
        o.stats
    );
    assert!(
        o.stats.plc >= 1 && o.stats.plc - o.stats.stretched <= 1,
        "{:?}",
        o.stats
    );
    let (now, was) = (
        o.allowance.last().unwrap().1,
        clean.allowance.last().unwrap().1,
    );
    assert!((now - was).abs() < 0.5, "{now} vs {was}");
    assert!(clicks.is_empty() && gaps.is_empty(), "{clicks:?} {gaps:?}");
}

/// One stall of 150 ms, then all of it at once: it runs the sound dry (softly), and is not kept as a delay: the burst
/// is one arrival, and one late slot of the 60 is not in their 95th percentile. 20 to 30 s later the allowance is a
/// clean network's, and so is the delay. Before (December 2026) its length was held for a minute: an allowance of 150
/// ms, the sound that much further behind.
#[test]
fn one_stall_is_not_kept_as_a_delay() {
    let clean = simulate(run(Kind::Clock, 40.0));
    let mut r = run(Kind::Clock, 40.0);
    r.net.outage = Some((10e6, 150_000.0, true));
    let o = simulate(r);
    report("one stall of 150 ms", &o);
    let (now, was) = (
        o.allowance.last().unwrap().1,
        clean.allowance.last().unwrap().1,
    );
    assert!((now - was).abs() < 0.5, "{now} vs {was}");
    assert!(
        (o.delay_end - clean.delay_end).abs() < 2.0,
        "{} vs {}",
        o.delay_end,
        clean.delay_end
    );
}

thread_local! {
    /// What the simulations' playouts get: the most the network's share of the delay may be (ms), how fast it falls,
    /// the skip's threshold (ms).
    static TUNING: std::cell::Cell<(f64, f64, f64)> =
        const { std::cell::Cell::new((MAX_WAIT_US / 1000.0, SHRINK, HARD_LATE_US / 1000.0)) };
}

/// What a take through `Net::wifi` came to.
struct Take {
    p50: f64,
    p99: f64,
    clicks: Vec<(f64, f64)>,
    gaps: Vec<Gap>,
    o: Outcome,
}

impl Take {
    fn soft(&self) -> usize {
        self.gaps.iter().filter(|g| g.soft).count()
    }

    fn line(&self) -> String {
        let s = &self.o.stats;
        format!(
            "delay p50 {:5.1} p99 {:5.1} ms | clicks {:3} | gaps {:3} ({:3} soft, {:5.0} ms) | underruns {} plc {} \
             stretched {} late {} accel {} skipped {} resyncs {} repaired {} target {:.1} ms",
            self.p50,
            self.p99,
            self.clicks.len(),
            self.gaps.len(),
            self.soft(),
            self.gaps.iter().map(|g| g.ms).sum::<f64>(),
            s.underruns,
            s.plc,
            s.stretched,
            s.late,
            s.accelerated,
            s.overflow_dropped,
            s.resyncs,
            s.repaired,
            s.target_ms,
        )
    }
}

/// `secs` of the tone in `ms` packets of `kind` (with copies if `red`), each sent as it is made, over a Mac's Wi-Fi
/// (`Net::wifi`, seed `seed`; 4 ms on the way otherwise), the sender 50 ppm fast, on IAudioClient's 10 ms period:
/// arrival to ear's p50 and p99 over the whole take (the card's buffer in it), its clicks and gaps.
fn wifi_take(kind: Kind, ms: usize, red: bool, secs: f64, seed: u64) -> Take {
    let mut r = run(kind, secs);
    r.frame = RATE as usize * ms / 1000;
    r.sends = ((ms * 1000) as f64, 0.0);
    r.sender_ppm = 50.0;
    r.red = red;
    r.net = Net {
        base_us: 4_000.0,
        jitter_us: 500.0,
        wifi: Some((secs, seed)),
        ..CLEAN
    };
    let o = simulate(r);
    let (clicks, gaps) = steps_and_gaps(&left(&o.out));
    let mut h: Vec<f64> = o.heard.iter().map(|&v| v as f64).collect();
    Take {
        p50: pct(&mut h, 0.5),
        p99: pct(&mut h, 0.99),
        clicks,
        gaps,
        o,
    }
}

/// The cases the Wi-Fi takes run: PCM, and Opus of 5, 10 and 20 ms with copies and without.
fn wifi_cases() -> Vec<(Kind, usize, bool)> {
    let mut cases = vec![(Kind::Pcm, 5, false)];
    for ms in [5, 10, 20] {
        cases.extend([(Kind::Opus, ms, false), (Kind::Opus, ms, true)]);
    }
    cases
}

fn case_name(kind: Kind, ms: usize, red: bool) -> String {
    format!(
        "{} {ms}{}",
        ["opus", "pcm"][kind as usize],
        if red { " red" } else { "" }
    )
}

/// A Mac's Wi-Fi as real runs showed it (`Net::wifi`: 40 to 80 ms with nothing through every 0.3 to 1.2 s, 150 to
/// 250 ms every 10 to 20 s, a burst after each), 60 s of PCM and of Opus in 5, 10 and 20 ms packets, with copies and
/// without. The short stalls are waited out within the cap (30 ms) and stretched past it, what they leave behind
/// caught up by leaving out periods; only the long ones run dry, faded. No click anywhere, every gap soft, and the
/// sound no further behind than the cap, the copies' wait and the card's buffer. Before (December 2026), each stall's
/// length was held for a minute: 250 to 300 ms of delay; before that, every stall ran the sound dry and its burst
/// was skipped or started afresh, with clicks each time.
#[test]
fn a_wifi_that_stalls_plays_without_a_click_at_a_low_wait() {
    let long = wifi((60.0, 5)).iter().filter(|s| s.1 - s.0 > 100e3).count() as u32;
    let mut bad = Vec::new();
    for (kind, ms, red) in wifi_cases() {
        let t = wifi_take(kind, ms, red, 60.0, 5);
        let s = &t.o.stats;
        let line = format!("{}: {}", case_name(kind, ms, red), t.line());
        // (Each start is a resync: the first, and one after each underrun; nothing else jumped.)
        let ok = t.clicks.is_empty()
            && t.soft() == t.gaps.len()
            && t.p50 < 70.0
            && s.underruns <= long + 1
            && s.resyncs == 1 + s.underruns
            && t.o.card_underruns == 0;
        eprintln!("{}{line}", if ok { "" } else { "FAILED " });
        if !ok {
            bad.push(line);
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

/// The Wi-Fi takes, printed: `cargo test --release --lib wifi_table -- --ignored --nocapture`. TUNING="max wait
/// ms,shrink,hard ms;..." to try others, SEEDS="5,6", ONLY="opus 20 red".
#[test]
#[ignore]
fn wifi_table() {
    let tunings: Vec<(f64, f64, f64)> = std::env::var("TUNING")
        .map(|t| {
            t.split(';')
                .map(|c| {
                    let v: Vec<f64> = c.split(',').map(|x| x.parse().unwrap()).collect();
                    (v[0], v[1], v[2])
                })
                .collect()
        })
        .unwrap_or(vec![TUNING.with(|c| c.get())]);
    let seeds: Vec<u64> = std::env::var("SEEDS")
        .unwrap_or("5,6".into())
        .split(',')
        .map(|s| s.parse().unwrap())
        .collect();
    for tuning in tunings {
        TUNING.with(|c| c.set(tuning));
        for &seed in &seeds {
            for (kind, ms, red) in wifi_cases() {
                let name = case_name(kind, ms, red);
                if std::env::var("ONLY").is_ok_and(|o| o != name) {
                    continue;
                }
                let t = wifi_take(kind, ms, red, 150.0, seed);
                eprintln!("{tuning:?} seed {seed} {name:12} {}", t.line());
            }
        }
    }
}

/// 300 ms with nothing through, then all of it at once; and a sender silent for a second. Each is stretched over,
/// faded out, and the sound starts again from what is due, at the delay from before: what of the burst is older is
/// dropped (300 ms of it, less the delay wanted), and what comes after a silence is no later than ever. Before
/// (December 2026) the burst's stall was held (up to 250 ms), and the sound started again that far behind.
#[test]
fn after_an_outage_the_sound_starts_again_where_it_should() {
    let clean = simulate(run(Kind::Clock, 40.0));
    for (name, delivered, len) in [("burst", true, 300_000.0), ("silent sender", false, 1e6)] {
        let mut r = run(Kind::Clock, 40.0);
        r.net.outage = Some((10e6, len, delivered));
        let o = simulate(r);
        report(name, &o);
        assert_eq!((o.stats.underruns, o.stats.resyncs), (1, 2));
        // The burst's 60 packets but the 3 or 4 the delay wanted covers.
        assert!(
            !delivered || (50..=58).contains(&o.stats.overflow_dropped),
            "{:?}",
            o.stats
        );
        assert!(o.clicks.len() <= 2, "{:?}", o.clicks);
        // The allowance and the delay: a clean network's.
        let (now, was) = (
            o.allowance.last().unwrap().1,
            clean.allowance.last().unwrap().1,
        );
        assert!((now - was).abs() < 0.5, "{name}: {now} vs {was}");
        assert!(
            (o.delay_end - clean.delay_end).abs() < 2.0,
            "{name}: {} vs {}",
            o.delay_end,
            clean.delay_end
        );
    }
}

/// The speakers' thread held up for 100 ms: the sound behind by that much is caught up by leaving out periods
/// (cross-faded, one every 30 ms while more than 50 ms late), within a second; held up for 200 ms (past 120), it is
/// skipped at once, cross-faded. Before (December 2026) both were skipped with 3 ms fades.
#[test]
fn far_too_much_delay_is_left_out() {
    let clean = simulate(run(Kind::Clock, 40.0));
    for (pause, skips) in [(100_000.0, 0), (200_000.0, 1)] {
        let mut r = run(Kind::Clock, 40.0);
        r.card_pause = Some((10e6, pause));
        let o = simulate(r);
        report(&format!("card held up {} ms", pause / 1000.0), &o);
        assert_eq!((o.stats.resyncs, o.stats.underruns), (1 + skips, 0));
        assert!(skips > 0 || o.stats.accelerated >= 5, "{:?}", o.stats);
        assert!(o.stats.overflow_dropped >= 10, "{:?}", o.stats);
        // The card's own gap is a click or two; what leaves out the sound after it is cross-faded.
        assert!(o.clicks.len() <= 3, "{:?}", o.clicks);
        assert!(
            (o.delay_end - clean.delay_end).abs() < 3.0,
            "{} vs {}",
            o.delay_end,
            clean.delay_end
        );
    }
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

/// THD+N of the tone through Opus alone (encoded and decoded, 60 s), in packets of `frame` samples, the sender's
/// clock `ppm` off.
fn opus_alone_thd_n(frame: usize, ppm: f64) -> f64 {
    let mut e = crate::opus::Encoder::new(2, 128_000).unwrap();
    let mut d = crate::opus::Decoder::new(2).unwrap();
    d.config(&e.head());
    let rate = RATE as f64 * (1.0 + ppm * 1e-6);
    let (mut out, mut buf, mut tmp) = (Vec::new(), [0u8; 4000], Vec::new());
    for k in 0..60 * RATE as usize / frame {
        let pcm: Vec<f32> = (0..frame)
            .flat_map(|i| {
                let t = (k * frame + i) as f64 / rate;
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
    assert!(c.is_empty(), "{c:?}");
    thd_n(&l, &c)
}

/// What libopus does after a loss on its own, the lost frames' sound put back exactly (a perfect concealment): given
/// its last packet again for each, it comes back off in phase, for 5 ms or for 30 ms and more, more so after two
/// losses than one. The playout cannot mend what is decoded tens of ms after the gap; this is why Opus without copies
/// is checked as luch-recv checks it (`losses_close_together_are_concealed_without_a_click`).
#[test]
fn opus_alone_after_a_loss_comes_back_off_in_phase() {
    let mut e = crate::opus::Encoder::new(2, 128_000).unwrap();
    let head = e.head();
    let n = 3000;
    let mut buf = [0u8; 1500];
    let packets: Vec<Vec<u8>> = (0..n)
        .map(|k| {
            let pcm: Vec<f32> = (0..FRAME)
                .flat_map(|i| {
                    let t = (k * FRAME + i) as f64 / RATE as f64;
                    let v = LEVEL * (2.0 * std::f64::consts::PI * TONE * t).sin() as f32;
                    [v, v]
                })
                .collect();
            let m = e.encode(&pcm, &mut buf).unwrap();
            buf[..m].to_vec()
        })
        .collect();
    let decode = |lost: &dyn Fn(usize) -> bool| {
        let mut d = crate::opus::Decoder::new(2).unwrap();
        d.config(&head);
        let mut tmp = Vec::new();
        packets
            .iter()
            .enumerate()
            .map(|(k, p)| {
                d.decode((!lost(k)).then_some(&p[..]), &mut tmp);
                tmp.clone()
            })
            .collect::<Vec<_>>()
    };
    let clean = decode(&|_| false);
    let mut worst = [0f64; 2];
    for (run, w) in [1usize, 2].into_iter().zip(&mut worst) {
        for l in (200..n - 100).step_by(37) {
            let lossy = decode(&|k| k >= l && k < l + run);
            let x: Vec<f32> = (0..n)
                .flat_map(|k| {
                    if lossy[k].is_empty() {
                        &clean[k]
                    } else {
                        &lossy[k]
                    }
                    .clone()
                })
                .collect();
            let b = blocks(&left(&x), TONE);
            let at = l * FRAME / BLOCK;
            for k in at..at + 40 {
                *w = w.max(wrap(wrap(b[k].1 - b[k - 1].1) - wrap(b[k - 1].1 - b[k - 2].1)).abs());
            }
        }
    }
    eprintln!(
        "opus alone after a loss: the largest block phase step {:.3} rad after one, {:.3} after two",
        worst[0], worst[1]
    );
    assert!(worst[1] > 0.05, "{worst:?}");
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

/// Frames `ks` of a steady 5 ms stream into `p`, the k-th's pts `shift` µs off its time (wrapping as a u32 does),
/// each rendered as it comes; the largest FIFO meanwhile (samples a channel), and how many renders gave sound.
fn steady(p: &mut Playout, ks: std::ops::Range<u32>, shift: i64) -> (usize, usize) {
    let frame: Vec<u8> = (0..FRAME * 2).flat_map(|_| 0.1f32.to_le_bytes()).collect();
    let mut out = vec![0f32; 2 * FRAME];
    let (mut most, mut sounding) = (0, 0);
    for k in ks {
        let now = 1_000_000 + k as u64 * 5000;
        p.push(k, (k as i64 * 5000 + shift) as u32, &frame, now);
        p.render(&mut out, now, 0);
        most = most.max(p.fifo.len() / 2);
        sounding += out.iter().any(|v| *v != 0.0) as usize;
    }
    (most, sounding)
}

/// A datagram whose pts is an hour off the stream's (spoofed, or from another sender) is neither played nor waited
/// for: the sound goes on, with no jump. Before (December 2026) one ahead of the stream asked for its distance in
/// silence, an hour of it in the FIFO (some 1.4 GB).
#[test]
fn a_packet_with_a_pts_far_off_is_left_out() {
    for off in [3_600_000_000i64, -3_600_000_000, 10_000_000] {
        let mut p = Playout::new(Box::new(Floats), 5_000);
        steady(&mut p, 0..200, 0);
        let resyncs = p.stats.resyncs;
        // The next frame's number, its pts far off; a copy of a frame before it, as far off.
        let frame: Vec<u8> = (0..FRAME * 2).flat_map(|_| 0.9f32.to_le_bytes()).collect();
        p.push(
            200,
            (200i64 * 5000 + off) as u32,
            &frame,
            1_000_000 + 200 * 5000,
        );
        p.repair(
            198,
            (198i64 * 5000 + off) as u32,
            &frame,
            1_000_000 + 200 * 5000,
        );
        assert!(!p
            .packets
            .values()
            .any(|q| q.data.as_deref() == Some(&frame[..])));
        let (most, sounding) = steady(&mut p, 200..600, 0);
        assert!(most < RATE as usize / 10, "{off}: a FIFO of {most}");
        assert_eq!(sounding, 400, "{off}: {:?}", p.stats);
        assert_eq!(
            (p.stats.resyncs, p.stats.underruns),
            (resyncs, 0),
            "{:?}",
            p.stats
        );
    }
}

/// The sender's clock set anew, its pts seconds behind or ahead from one packet on: after the first few the stream
/// goes on from them, the sound stopped and started again where needed, never a silence of the clock's jump in the
/// FIFO (half a minute of it, 11 MB, before December 2026).
#[test]
fn a_sender_clock_set_anew_plays_on_without_its_jump_in_silence() {
    for shift in [-30_000_000i64, 30_000_000, 3_600_000_000] {
        let mut p = Playout::new(Box::new(Floats), 5_000);
        steady(&mut p, 0..200, 0);
        let (most, _) = steady(&mut p, 200..400, shift);
        assert!(
            most <= MAX_SILENCE + RATE as usize / 10,
            "{shift}: a FIFO of {most}"
        );
        let (most, sounding) = steady(&mut p, 400..800, shift);
        assert!(most < RATE as usize / 10, "{shift}: a FIFO of {most}");
        assert_eq!(sounding, 400, "{shift}: the sound is back, {:?}", p.stats);
    }
}

/// The regulator's silence is a second at most, however far too soon the sound is.
#[test]
fn a_silence_is_a_second_at_most() {
    let mut p = Playout::new(Box::new(Floats), 5_000);
    p.silence(usize::MAX / 4);
    assert_eq!(p.fifo.len(), 2 * MAX_SILENCE);
}

/// A packet that comes after the one behind it (reordered on the way) is no loss: its copy does not come before it,
/// and the delay does not grow by the copies' wait. Before December 2026 any gap in the sequence counted as a loss.
/// A sender that starts again starts a stream of its own: whether it has copies, and loses, is not carried over.
#[test]
fn reordering_is_no_loss_and_a_new_stream_forgets_the_copies() {
    let mut p = Playout::new(Box::new(Floats), 5_000);
    let frame: Vec<u8> = (0..FRAME * 2).flat_map(|_| 0.1f32.to_le_bytes()).collect();
    let mut out = vec![0f32; 2 * FRAME];
    let send = |p: &mut Playout, k: u32, now: u64| {
        p.push(k, k * 5000, &frame, now);
        for c in [2, 4].iter().filter_map(|&b| k.checked_sub(b)) {
            p.repair(c, c * 5000, &frame, now);
        }
    };
    let mut before = 0.0;
    for k in 0..800u32 {
        let now = 1_000_000 + k as u64 * 5000;
        // 601 comes before 600, 1 ms apart.
        match k {
            600 => send(&mut p, 601, now),
            601 => send(&mut p, 600, now - 4000),
            _ => send(&mut p, k, now),
        }
        p.render(&mut out, now, 0);
        if k == 599 {
            before = p.stats.target_ms;
        }
    }
    assert_eq!(
        (p.stats.repaired, p.stats.late, p.stats.plc),
        (0, 0, 0),
        "{:?}",
        p.stats
    );
    assert!(p.last_gap.is_none(), "{:?}", p.stats);
    assert!(
        (p.stats.target_ms - before).abs() < 1.0,
        "{} after, {before} before",
        p.stats.target_ms
    );
    assert!(p.red_wait > 0.0);
    // A loss, then the sender starts again far away in the sequence.
    send(&mut p, 802, 1_000_000 + 802 * 5000);
    assert!(p.last_gap.is_some());
    p.push(100_000, 803 * 5000, &frame, 1_000_000 + 803 * 5000);
    assert_eq!((p.red_wait, p.last_gap), (0.0, None));
}
