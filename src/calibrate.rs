//! A group's acoustic calibration (PROTOCOL.md 4k, Calibration), as the Mac's Calibration.swift and AcousticProbe.swift
//! do it: each member that plays sound plays short log sweeps at times on the group's pts clock, one member at a time;
//! this PC's microphone records them, and each member's correction is set so that all are heard together. It measures
//! what no receiver can see of itself: a soundbar's or a projector's processing after its DAC.
//!
//! The detector is a port of the receiver's Probe.java and Fft.java (by way of the Mac's port): per sweep, the
//! recording around the time its member says it played is correlated with the sweep in 1.5–7 kHz as the envelope of
//! the analytic correlation; the direct path is the earliest strong peak, trusted 12 dB over everything before it, and
//! a member is measured when all its sweeps are trusted and agree within 0.5 ms. The arithmetic of the corrections is
//! luchd's (`sync::offsets_from_heard`). Pure code: tested on rooms synthesised in memory; the microphone and the
//! members' channels are the caller's.

use std::collections::HashMap;
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

pub const F0: f64 = 2000.0;
pub const F1: f64 = 6000.0;
const BAND_LO: f64 = 1500.0;
const BAND_HI: f64 = 7000.0;
pub const MIN_PSR_DB: f64 = 12.0;
pub const AGREE_MS: f64 = 0.5;
const QUIET_PSR_DB: f64 = 6.0;
const QUIET_AGREE_MS: f64 = 0.2;
/// The direct path: the earliest peak of at least this share of the largest, at most this long before it.
const DIRECT_SHARE: f64 = 1.0 / 3.0;
const DIRECT_BEFORE_MS: f64 = 50.0;
/// What counts as "before the direct sound": from the window's start to this long before it.
const GUARD_MS: f64 = 1.0;
const MIN_LEAD_MS: f64 = 20.0;
/// Each sweep is looked for from this long before to this long after its member says it reached the DAC: sound only
/// comes later, and a projector's own processing held it back 179 ms (the next sweep starts 700 ms on).
pub const BEFORE_MS: f64 = 50.0;
pub const AFTER_MS: f64 = 400.0;
/// A member whose sweeps the detector refused is asked once more, louder (a receiver plays at most 0.5).
pub const RETRY_GAIN: f64 = 0.5;
/// A receiver answers once it played its last sweep; this long after its turn it counts as not answering.
const ANSWER: Duration = Duration::from_secs(3);
/// After the last sweep the recording runs on this long: the window, the sweep and its reverberation.
const TAIL_US: i64 = 800_000;

// ---------- the signal ----------

/// What each member plays: `n` sweeps of `ms`, `gap_ms` apart, at `gain` of full scale.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Signal {
    pub n: usize,
    pub ms: u32,
    pub gap_ms: u32,
    pub gain: f64,
}

pub const STANDARD: Signal = Signal {
    n: 4,
    ms: 200,
    gap_ms: 500,
    gain: 0.3,
};

impl Signal {
    /// One member's turn: its sweeps, then half a second of quiet before the next one sounds.
    pub fn slot_us(&self) -> i64 {
        (self.n as i64) * (self.ms + self.gap_ms) as i64 * 1000 + 500_000
    }

    /// When each of a member's sweeps is due to start, from its `at`.
    pub fn sweep_starts(&self, at: i64) -> Vec<i64> {
        (0..self.n)
            .map(|i| at + (i as i64) * (self.ms + self.gap_ms) as i64 * 1000)
            .collect()
    }

    /// The `probe` message for one member.
    pub fn message(&self, id: &str, at: i64, gain: f64) -> Value {
        json!({"t": "probe", "id": id, "at": at, "signal": "sweep", "f0": F0 as u32, "f1": F1 as u32,
               "ms": self.ms, "n": self.n, "gap_ms": self.gap_ms, "gain": gain})
    }
}

/// The first member's start, a pts of the audio stream: past D (a receiver has written the group's sound up to about
/// now + D, and a sweep at a pts already written is `late`) and a second more for the message to arrive.
pub fn first_at(now_us: i64, d_ms: f64) -> i64 {
    now_us + ((d_ms.max(0.0) + 1000.0) * 1000.0).round() as i64
}

/// Member k's start, time-divided so that only one sounds at a time.
pub fn member_starts(at: i64, count: usize, s: &Signal) -> Vec<i64> {
    (0..count).map(|k| at + k as i64 * s.slot_us()).collect()
}

/// A logarithmic sweep f0 → f1 of `ms`, peak `gain`, with 5 ms raised-cosine fades so that it starts and ends without
/// a click.
pub fn sweep(rate: u32, f0: f64, f1: f64, ms: f64, gain: f64) -> Vec<f32> {
    let n = (rate as f64 * ms / 1000.0).round() as usize;
    let (t1, k) = (ms / 1000.0, (f1 / f0).ln());
    let fade = (rate * 5 / 1000) as usize;
    (0..n)
        .map(|i| {
            let t = i as f64 / rate as f64;
            let phase = 2.0 * std::f64::consts::PI * f0 * t1 / k * ((t / t1 * k).exp() - 1.0);
            let mut g = gain;
            if i < fade {
                g *= 0.5 - 0.5 * (std::f64::consts::PI * i as f64 / fade as f64).cos();
            } else if i >= n - fade {
                g *= 0.5 - 0.5 * (std::f64::consts::PI * (n - 1 - i) as f64 / fade as f64).cos();
            }
            (g * phase.sin()) as f32
        })
        .collect()
}

// ---------- the transform ----------

/// An in-place radix-2 FFT of a power-of-two size, on separate real and imaginary arrays (Fft.java).
pub struct Fft {
    size: usize,
    cos: Vec<f64>,
    sin: Vec<f64>,
    rev: Vec<usize>,
}

impl Fft {
    pub fn new(n: usize) -> Fft {
        assert!(n > 1 && n.is_power_of_two(), "not a power of two: {n}");
        let bits = n.trailing_zeros();
        Fft {
            size: n,
            cos: (0..n / 2)
                .map(|i| (2.0 * std::f64::consts::PI * i as f64 / n as f64).cos())
                .collect(),
            sin: (0..n / 2)
                .map(|i| (2.0 * std::f64::consts::PI * i as f64 / n as f64).sin())
                .collect(),
            rev: (0..n)
                .map(|i| (0..bits).fold(0, |r, b| (r << 1) | ((i >> b) & 1)))
                .collect(),
        }
    }

    /// Forward or inverse transform; the inverse divides by n.
    pub fn transform(&self, re: &mut [f64], im: &mut [f64], inverse: bool) {
        let n = self.size;
        let sign = if inverse { 1.0 } else { -1.0 };
        for (i, &j) in self.rev.iter().enumerate() {
            if j > i {
                re.swap(i, j);
                im.swap(i, j);
            }
        }
        let mut len = 2;
        while len <= n {
            let (half, step) = (len >> 1, n / len);
            let mut i = 0;
            while i < n {
                for k in 0..half {
                    let (wr, wi) = (self.cos[k * step], sign * self.sin[k * step]);
                    let (a, b) = (i + k, i + k + half);
                    let xr = re[b] * wr - im[b] * wi;
                    let xi = re[b] * wi + im[b] * wr;
                    re[b] = re[a] - xr;
                    im[b] = im[a] - xi;
                    re[a] += xr;
                    im[a] += xi;
                }
                i += len;
            }
            len <<= 1;
        }
        if inverse {
            let d = n as f64;
            for i in 0..n {
                re[i] /= d;
                im[i] /= d;
            }
        }
    }
}

// ---------- the detector ----------

/// One sweep's arrival: where its first sample was heard (fractional sample), and how sure the detector is.
#[derive(Debug, Clone)]
pub struct Arrival {
    pub at: f64,
    pub psr_db: f64,
    pub trusted: bool,
    pub why: String,
}

/// A member's measurement: the median of (heard − scheduled), in samples, when it passed. `arrivals` stops at the
/// first sweep not trusted.
#[derive(Debug, Clone)]
pub struct Measured {
    pub accepted: bool,
    pub delay_samples: f64,
    pub arrivals: Vec<Arrival>,
    pub why: String,
}

pub struct Probe {
    pub rate: u32,
    sweep: Vec<f32>,
    fft: Option<Fft>,
    sweep_re: Vec<f64>,
    sweep_im: Vec<f64>,
}

impl Probe {
    pub fn new(rate: u32) -> Probe {
        Probe {
            rate,
            sweep: sweep(rate, F0, F1, STANDARD.ms as f64, 1.0),
            fft: None,
            sweep_re: Vec::new(),
            sweep_im: Vec::new(),
        }
    }

    fn samples(&self, ms: f64) -> f64 {
        self.rate as f64 * ms / 1000.0
    }

    /// Measures one member: its sweeps were scheduled to start at `scheduled` (samples of the recording); each is
    /// looked for from `before_ms` before to `after_ms` after.
    pub fn measure(
        &mut self,
        rec: &[f32],
        scheduled: &[f64],
        before_ms: f64,
        after_ms: f64,
    ) -> Measured {
        let wb = self.samples(before_ms).round() as i64;
        let wa = self.samples(after_ms).round() as i64;
        let mut a = Vec::new();
        let mut d = Vec::new();
        for &s in scheduled {
            let one = self.find(rec, s.floor() as i64 - wb, s.ceil() as i64 + wa);
            d.push(one.at - s);
            a.push(one);
        }
        let none = |a, why: String| Measured {
            accepted: false,
            delay_samples: f64::NAN,
            arrivals: a,
            why,
        };
        if d.is_empty() {
            return none(a, "no sweeps".into());
        }
        let rate = self.rate as f64;
        let spread_of = |d: &[f64]| {
            let (lo, hi) = d
                .iter()
                .fold((f64::MAX, f64::MIN), |(l, h), &x| (l.min(x), h.max(x)));
            (hi - lo) * 1000.0 / rate
        };
        if let Some(i) = a.iter().position(|x| !x.trusted) {
            // Every sweep found at one delay but too quiet to trust: not taken, but said, with what to do.
            if a.iter().all(|x| !x.at.is_nan() && x.psr_db >= QUIET_PSR_DB)
                && spread_of(&d) <= QUIET_AGREE_MS
            {
                let mut s = d.clone();
                s.sort_by(f64::total_cmp);
                let ms = s[s.len() / 2] * 1000.0 / rate;
                let db = a.iter().map(|x| x.psr_db).fold(f64::MAX, f64::min);
                return none(
                    a,
                    format!(
                        "too quiet: heard {ms:.0} ms after it played but only {db:.0} dB over the noise \
                         ({MIN_PSR_DB:.0} needed); turn it up and calibrate again"
                    ),
                );
            }
            let why = format!("sweep {i}: {}", a[i].why);
            a.truncate(i + 1);
            return none(a, why);
        }
        let spread = spread_of(&d);
        if spread > AGREE_MS {
            return none(a, format!("the sweeps disagree by {spread:.2} ms"));
        }
        let mut s = d;
        s.sort_by(f64::total_cmp);
        let n = s.len();
        let median = if n % 2 == 1 {
            s[n / 2]
        } else {
            (s[n / 2 - 1] + s[n / 2]) / 2.0
        };
        Measured {
            accepted: true,
            delay_samples: median,
            arrivals: a,
            why: "ok".into(),
        }
    }

    fn prepare(&mut self, size: usize) {
        if self.fft.as_ref().is_some_and(|f| f.size == size) {
            return;
        }
        let f = Fft::new(size);
        self.sweep_re = vec![0.0; size];
        self.sweep_im = vec![0.0; size];
        for (i, v) in self.sweep.iter().enumerate() {
            self.sweep_re[i] = *v as f64;
        }
        f.transform(&mut self.sweep_re, &mut self.sweep_im, false);
        self.fft = Some(f);
    }

    /// Where the sweep starts in `rec`, looked for at starts `from..=to` (samples).
    pub fn find(&mut self, rec: &[f32], from: i64, to: i64) -> Arrival {
        let m = self.sweep.len() as i64;
        let span = to - from;
        let nothing = |why: &str| Arrival {
            at: f64::NAN,
            psr_db: 0.0,
            trusted: false,
            why: why.into(),
        };
        if from < 0 || to + m > rec.len() as i64 || span <= 0 {
            return nothing("outside the recording");
        }
        let (from, span) = (from as usize, span as usize);
        let len = span + m as usize;
        let size = len.next_power_of_two();
        self.prepare(size);
        let mut re = vec![0.0; size];
        let mut im = vec![0.0; size];
        for i in 0..len {
            re[i] = rec[from + i] as f64;
        }
        let fft = self.fft.as_ref().expect("prepared");
        fft.transform(&mut re, &mut im, false);
        // The analytic correlation in the band: X · conj(S) on positive frequencies only, doubled.
        let rate = self.rate as f64;
        let lo = (BAND_LO * size as f64 / rate).ceil() as usize;
        let hi = (BAND_HI * size as f64 / rate).floor() as usize;
        for k in 0..size {
            if k < lo || k > hi {
                re[k] = 0.0;
                im[k] = 0.0;
                continue;
            }
            let (xr, xi, sr, si) = (re[k], im[k], self.sweep_re[k], -self.sweep_im[k]);
            re[k] = 2.0 * (xr * sr - xi * si);
            im[k] = 2.0 * (xr * si + xi * sr);
        }
        fft.transform(&mut re, &mut im, true);
        let env: Vec<f64> = (0..=span).map(|k| re[k].hypot(im[k])).collect();
        let peak = (0..=span).fold(0, |p, k| if env[k] > env[p] { k } else { p });
        if env[peak] <= 0.0 {
            return nothing("silence");
        }
        // The direct path: the earliest local maximum of at least a third of the largest within 50 ms before it.
        let before = self.samples(DIRECT_BEFORE_MS) as usize;
        let first = peak.saturating_sub(before).max(1);
        let direct = (first..peak)
            .find(|&k| {
                env[k] >= DIRECT_SHARE * env[peak] && env[k] >= env[k - 1] && env[k] >= env[k + 1]
            })
            .unwrap_or(peak);
        // Only noise comes before the direct sound: the sweep must stand 12 dB over all of it.
        let guard = self.samples(GUARD_MS).ceil() as usize;
        let lead = self.samples(MIN_LEAD_MS) as usize;
        if direct < guard + lead {
            return Arrival {
                at: (from + direct) as f64,
                psr_db: 0.0,
                trusted: false,
                why: "too close to the window's start: too early to tell".into(),
            };
        }
        let side = env[..direct - guard].iter().copied().fold(0.0, f64::max);
        let psr = 20.0 * (env[direct] / side.max(1e-30)).log10();
        let at = (from + direct) as f64 + parabola(&env, direct);
        let ok = psr >= MIN_PSR_DB;
        Arrival {
            at,
            psr_db: psr,
            trusted: ok,
            why: if ok {
                "ok".into()
            } else {
                format!("peak only {psr:.1} dB over noise")
            },
        }
    }
}

/// The vertex of the parabola through a peak and its neighbours, as an offset from the peak (−0.5..0.5).
fn parabola(v: &[f64], i: usize) -> f64 {
    if i == 0 || i >= v.len() - 1 {
        return 0.0;
    }
    let (a, b, c) = (v[i - 1], v[i], v[i + 1]);
    let den = a - 2.0 * b + c;
    if den == 0.0 {
        0.0
    } else {
        (0.5 * (a - c) / den).clamp(-0.5, 0.5)
    }
}

// ---------- the microphone's recording ----------

/// A microphone's recording: mono, and the time (µs on the group's pts clock) of the first sample of each buffer it
/// came in.
#[derive(Debug, Clone, Default)]
pub struct Recording {
    pub samples: Vec<f32>,
    pub rate: f64,
    pub anchors: Vec<(usize, f64)>,
}

impl Recording {
    /// sample = a + slope · (t − t0), fitted over all buffers: one buffer's time jitters, and the microphone's crystal
    /// is not the PC's. A fit far from the nominal rate is not trusted.
    fn line(&self) -> Option<(f64, f64, f64)> {
        let t0 = self.anchors.first()?.1;
        let n = self.anchors.len() as f64;
        let mx = self.anchors.iter().map(|a| (a.1 - t0) / 1e6).sum::<f64>() / n;
        let my = self.anchors.iter().map(|a| a.0 as f64).sum::<f64>() / n;
        let (mut sxx, mut sxy) = (0.0, 0.0);
        for (s, t) in &self.anchors {
            let dx = (t - t0) / 1e6 - mx;
            sxx += dx * dx;
            sxy += dx * (*s as f64 - my);
        }
        let mut slope = if sxx > 0.0 { sxy / sxx } else { self.rate };
        if (slope / self.rate - 1.0).abs() > 0.005 {
            slope = self.rate;
        }
        Some((t0, my - slope * mx, slope))
    }

    /// Where a sound that reached the microphone at `us` lies (fractional sample).
    pub fn position(&self, us: f64) -> Option<f64> {
        self.line().map(|(t0, a, s)| a + s * (us - t0) / 1e6)
    }

    /// When the sound at a (fractional) sample reached the microphone, µs.
    pub fn time(&self, position: f64) -> Option<f64> {
        self.line().map(|(t0, a, s)| t0 + (position - a) / s * 1e6)
    }

    /// The loudest sample: a muted or forbidden microphone records digital silence.
    pub fn peak(&self) -> f32 {
        self.samples.iter().fold(0.0, |m, s| m.max(s.abs()))
    }
}

/// The microphone as the calibration uses it: Windows' default input (win/audio.rs), or a synthesised room in tests.
pub trait Mic {
    /// Opens the microphone and records until `stop`.
    fn start(&mut self) -> Result<(), String>;
    /// Everything recorded so far.
    fn recording(&self) -> Recording;
    fn stop(&mut self);
}

// ---------- the members ----------

/// A member that plays sound, as the calibration reaches it.
pub struct Member {
    pub id: String,
    pub name: String,
    /// Sends a control line to it.
    pub send: Box<dyn Fn(&Value) -> bool + Send + Sync>,
}

/// The members' answers to a probe, as they come on their control channels (the group's readers put them here).
#[derive(Default)]
pub struct Inbox {
    got: Mutex<HashMap<String, Vec<Value>>>,
    cv: Condvar,
}

impl Inbox {
    pub fn put(&self, id: &str, msg: &Value) {
        let t = msg["t"].as_str().unwrap_or("");
        if t != "probe_done" && !(t == "error" && msg["for"] == "probe") {
            return;
        }
        self.got
            .lock()
            .unwrap()
            .entry(id.to_string())
            .or_default()
            .push(msg.clone());
        self.cv.notify_all();
    }

    /// The first answer kept for `id`, taken out (for a caller that waits in its own way).
    pub fn take(&self, id: &str) -> Option<Value> {
        let mut got = self.got.lock().unwrap();
        let list = got.get_mut(id)?;
        (!list.is_empty()).then(|| list.remove(0))
    }

    /// Each member's answer to `probe`, once all are in or at `until`.
    fn wait(&self, probe: &str, ids: &[String], until: Instant) -> HashMap<String, Value> {
        let mut got = self.got.lock().unwrap();
        loop {
            let found: HashMap<String, Value> =
                ids.iter()
                    .filter_map(|id| {
                        let m = got.get(id)?.iter().find(|m| {
                            m["id"] == probe || (m["t"] == "error" && m["id"].is_null())
                        })?;
                        Some((id.clone(), m.clone()))
                    })
                    .collect();
            let left = until.saturating_duration_since(Instant::now());
            if found.len() == ids.len() || left.is_zero() {
                for id in found.keys() {
                    got.remove(id);
                }
                return found;
            }
            got = self.cv.wait_timeout(got, left).unwrap().0;
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
enum Answer {
    Played(Vec<i64>, Option<String>),
    Refused(String),
}

fn answer(msg: &Value) -> Answer {
    if msg["t"] == "probe_done" {
        if msg["dry_run"] == true {
            return Answer::Refused("it only answered a dry run: update the receiver".into());
        }
        let played: Vec<i64> = msg["played"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_i64)
            .collect();
        if played.is_empty() {
            return Answer::Refused("it played nothing".into());
        }
        return Answer::Played(played, msg["src"].as_str().map(String::from));
    }
    Answer::Refused(
        match msg["code"].as_str().unwrap_or("") {
            "probe_off" => "it plays no sound here, or calibration is off in its settings",
            "not_playing" => "it is not playing this group's sound",
            "not_synced" => "its clock is not in step yet: try again in a few seconds",
            "late" => "the probe came too late for its sound: try again",
            code => {
                msg["detail"]
                    .as_str()
                    .unwrap_or(if code.is_empty() { "refused" } else { code })
            }
        }
        .to_string(),
    )
}

/// One member's outcome.
#[derive(Debug, Clone)]
pub struct Outcome {
    pub id: String,
    pub name: String,
    /// The new correction, ms, when measured (sent to it with `offset`).
    pub offset_ms: Option<f64>,
    /// heard − played (the median), ms: what it adds after its DAC, plus the air and the microphone's own latency.
    pub delay_ms: Option<f64>,
    /// The weakest sweep's peak over the noise before it.
    pub psr_db: Option<f64>,
    pub retried: bool,
    /// "ok", or why it was not measured.
    pub why: String,
}

impl Outcome {
    /// One line for the person.
    pub fn line(&self) -> String {
        match (self.offset_ms, self.delay_ms) {
            (Some(o), Some(d)) => format!(
                "{}: heard {d:.1} ms after it played, now {o:+.1} ms",
                self.name
            ),
            _ => format!("{}: not measured ({})", self.name, self.why),
        }
    }
}

/// What the calibration needs of the group while it plays.
pub struct Group<'a> {
    pub members: &'a [Member],
    pub inbox: &'a Inbox,
    /// The pts clock now, µs.
    pub now_us: &'a (dyn Fn() -> i64 + Sync),
    /// The sound's D now, ms.
    pub d_ms: &'a (dyn Fn() -> f64 + Sync),
    /// Waits this many µs of the pts clock (a real sleep; a test's clock jumps).
    pub sleep_us: &'a (dyn Fn(i64) + Sync),
}

struct Detected {
    m: Measured,
    heard: Vec<Option<i64>>,
}

/// Runs one calibration of a playing group: the probes, the recording, the detector, the corrections (sent to each
/// member measured). Fails when it cannot start at all.
pub fn run(g: &Group, mic: &mut dyn Mic, s: &Signal) -> Result<Vec<Outcome>, String> {
    if g.members.len() < 2 {
        return Err("calibration needs two or more receivers playing sound in the group".into());
    }
    mic.start()?;
    let result = (|| {
        let all: Vec<&Member> = g.members.iter().collect();
        let mut answers = pass(g, &all, s, s.gain);
        let mut measured = detect(&mic.recording(), &answers);
        if mic.recording().peak() == 0.0 {
            return Err(
                "the microphone hears nothing: is it muted, or not allowed (Settings, Privacy, Microphone)?"
                    .to_string(),
            );
        }
        // Who played but was not heard well enough is asked once more, louder; who refused is not.
        let again: Vec<&Member> = g
            .members
            .iter()
            .filter(|m| measured.get(&m.id).is_some_and(|d| !d.m.accepted))
            .collect();
        if !again.is_empty() {
            let retry = pass(g, &again, s, RETRY_GAIN);
            let second = detect(&mic.recording(), &retry);
            answers.extend(retry);
            measured.extend(second);
        }
        let retried: Vec<String> = again.iter().map(|m| m.id.clone()).collect();
        Ok(finish(g, &answers, &measured, &retried))
    })();
    mic.stop();
    result
}

/// Sends each member its probe, its turn after the one before, waits for every answer (or its time), then for the
/// last sweep to be heard.
fn pass(g: &Group, members: &[&Member], s: &Signal, gain: f64) -> HashMap<String, Answer> {
    let probe = crate::cast::token();
    let now = (g.now_us)();
    let d = (g.d_ms)();
    let starts = member_starts(first_at(now, d), members.len(), s);
    let mut answers = HashMap::new();
    let mut waiting = Vec::new();
    for (m, at) in members.iter().zip(&starts) {
        if (m.send)(&s.message(&probe, *at, gain)) {
            waiting.push(m.id.clone());
        } else {
            answers.insert(m.id.clone(), Answer::Refused("not connected".into()));
        }
    }
    let end = starts.last().copied().unwrap_or(now) + s.slot_us() + (d * 1000.0) as i64;
    let until = Instant::now() + Duration::from_micros((end - now).max(0) as u64) + ANSWER;
    let got = g.inbox.wait(&probe, &waiting, until);
    for id in waiting {
        let a = got
            .get(&id)
            .map(answer)
            .unwrap_or(Answer::Refused("no answer to the probe".into()));
        answers.insert(id, a);
    }
    // The recording must reach past the last sweep heard, wherever its member says it played.
    let last = answers
        .values()
        .filter_map(|a| match a {
            Answer::Played(p, _) => p.iter().max().copied(),
            _ => None,
        })
        .max()
        .unwrap_or(end);
    let wait = last + TAIL_US - (g.now_us)();
    if wait > 0 {
        (g.sleep_us)(wait);
    }
    answers
}

/// The detector over the recording so far, for every member that played.
fn detect(rec: &Recording, answers: &HashMap<String, Answer>) -> HashMap<String, Detected> {
    let mut probe = Probe::new(rec.rate.round() as u32);
    let mut out = HashMap::new();
    for (id, a) in answers {
        let Answer::Played(played, _) = a else {
            continue;
        };
        let positions: Vec<f64> = played
            .iter()
            .filter_map(|p| rec.position(*p as f64))
            .collect();
        if positions.len() != played.len() {
            let m = Measured {
                accepted: false,
                delay_samples: f64::NAN,
                arrivals: Vec::new(),
                why: "the microphone gave no timestamps".into(),
            };
            out.insert(
                id.clone(),
                Detected {
                    m,
                    heard: vec![None; played.len()],
                },
            );
            continue;
        }
        let m = probe.measure(&rec.samples, &positions, BEFORE_MS, AFTER_MS);
        let heard = (0..played.len())
            .map(|i| {
                let a = m.arrivals.get(i)?;
                if !(m.accepted || a.trusted) {
                    return None;
                }
                rec.time(a.at).map(|t| t.round() as i64)
            })
            .collect();
        out.insert(id.clone(), Detected { m, heard });
    }
    out
}

fn finish(
    g: &Group,
    answers: &HashMap<String, Answer>,
    measured: &HashMap<String, Detected>,
    retried: &[String],
) -> Vec<Outcome> {
    let heard: Vec<crate::sync::Heard> = g
        .members
        .iter()
        .filter_map(|m| match (answers.get(&m.id), measured.get(&m.id)) {
            (Some(Answer::Played(p, _)), Some(d)) => Some(crate::sync::Heard {
                id: m.id.clone(),
                played: p.clone(),
                heard: d.heard.clone(),
            }),
            _ => None,
        })
        .collect();
    let offsets: HashMap<String, Option<f64>> = crate::sync::offsets_from_heard(&heard)
        .into_iter()
        .collect();
    g.members
        .iter()
        .map(|m| {
            let d = measured.get(&m.id);
            let psr_db = d.and_then(|d| d.m.arrivals.iter().map(|a| a.psr_db).reduce(f64::min));
            let delay_ms = heard.iter().find(|h| h.id == m.id).and_then(|h| {
                let mut x: Vec<f64> = h
                    .played
                    .iter()
                    .zip(&h.heard)
                    .map(|(p, a)| a.map(|a| (a - p) as f64 / 1000.0))
                    .collect::<Option<_>>()?;
                x.sort_by(f64::total_cmp);
                Some(x[x.len() / 2])
            });
            let offset_ms = offsets.get(&m.id).copied().flatten();
            if let Some(ms) = offset_ms {
                (m.send)(&json!({"t": "offset", "ms": ms}));
            }
            let why = match (offset_ms, answers.get(&m.id)) {
                (Some(_), _) => "ok".to_string(),
                (None, Some(Answer::Refused(t))) => t.clone(),
                (None, _) => d.map_or("not heard".into(), |d| {
                    if d.m.accepted {
                        "the sweeps disagree".into()
                    } else {
                        d.m.why.clone()
                    }
                }),
            };
            Outcome {
                id: m.id.clone(),
                name: m.name.clone(),
                offset_ms,
                delay_ms: offset_ms.and(delay_ms),
                psr_db,
                retried: retried.contains(&m.id),
                why,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests;
