//! Which encoder a show takes, tried "until one works": a ladder of (codec, encoder) rungs. The codec chosen for the
//! receiver first (codec.rs), on every hardware encoder that makes it (the capturing GPU's own first, then another
//! GPU's: a PC may have an NVIDIA card and the processor's AMD or Intel graphics), then the receiver's other codecs
//! the same way (AV1, HEVC, H.264), and only when no hardware encoder could start, Microsoft's software H.264
//! encoder. An encoder that refuses (it does not activate, takes no media type at the real size, no D3D manager, or
//! gives no first picture) is remembered for the rest of the process and not tried again; each refusal is said once,
//! in the log and as an automatic report, with what took over. win/mf.rs walks it; here, out of the Windows code, so
//! that its tests run anywhere.
//!
//! An encoder that worked and then breaks in the middle of a show (an error, no picture out of it for a while, the
//! GPU reset under it) hands over to the next rung the same way: the same codec on another encoder goes on in the
//! same stream from a keyframe, another codec after a new `start` (PROTOCOL.md 4). A rung that broke is not taken
//! again in that session, so the show never goes round in circles; with none left it ends, naming each failure.

use std::sync::Mutex;

use crate::codec::Codec;

/// The name the software encoder goes by, in the log and in reports.
pub const SOFTWARE_H264: &str = "Microsoft H.264 encoder (software)";

/// `LUCH_ENCODER=software`: Microsoft's software H.264 encoder alone, no hardware one tried (testing a PC as one
/// without a graphics driver would be).
pub const ENV: &str = "LUCH_ENCODER";

/// One encoder to try: its codec, its name (the MFT's friendly name) and whether it is the software one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rung {
    pub codec: Codec,
    pub name: String,
    pub software: bool,
}

impl Rung {
    /// "HEVC with NVIDIA HEVC Encoder MFT".
    pub fn label(&self) -> String {
        format!("{} with {}", self.codec.label(), self.name)
    }
}

/// Whether `LUCH_ENCODER`'s value asks for the software encoder alone.
pub fn forced_software(value: Option<&str>) -> bool {
    value.is_some_and(|v| v.trim().eq_ignore_ascii_case("software"))
}

/// Whether `LUCH_ENCODER`'s value asks, for a test, that the encoder `name` fail on the show's first picture
/// (`fail-first:PART`, PART in its name, any case): the refusal mid-show that sends the receiver a new `start` in
/// the next codec, which otherwise needs a driver that does it.
pub fn fails_first(value: Option<&str>, name: &str) -> bool {
    let part = value
        .map(str::trim)
        .and_then(|v| v.strip_prefix("fail-first:"))
        .map(|p| p.trim().to_lowercase())
        .unwrap_or_default();
    !part.is_empty() && name.to_lowercase().contains(&part)
}

/// What a test asks of an encoder mid-show through `LUCH_ENCODER`: to fail, or to give no picture (stall).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Trouble {
    Fail,
    Stall,
}

/// Whether `LUCH_ENCODER`'s value asks, for a test, that the encoder `name` break after N pictures of the show
/// (`fail-after:PART:N`: an error; `stall-after:PART:N`: no picture comes out of it any more), PART in its name, any
/// case: the break mid-show that hands the show over to the next rung, which otherwise needs a GPU reset or a driver
/// that does it.
pub fn trouble(value: Option<&str>, name: &str) -> Option<(Trouble, u64)> {
    let v = value?.trim();
    let (kind, rest) = if let Some(r) = v.strip_prefix("fail-after:") {
        (Trouble::Fail, r)
    } else {
        (Trouble::Stall, v.strip_prefix("stall-after:")?)
    };
    let (part, n) = rest.rsplit_once(':')?;
    let part = part.trim().to_lowercase();
    let n = n.trim().parse().ok()?;
    (!part.is_empty() && name.to_lowercase().contains(&part)).then_some((kind, n))
}

/// The codecs to walk: those the receiver takes from this GPU's own encoders, best first (codec::ranked, H.264
/// last), then any it takes only from another GPU's.
pub fn codecs(own: Vec<Codec>, any: Vec<Codec>) -> Vec<Codec> {
    let mut out = own;
    for c in any {
        if !out.contains(&c) {
            out.push(c);
        }
    }
    out
}

/// An encoder that would not start, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal {
    pub rung: Rung,
    pub why: String,
}

/// The encoders that refused in this process: not tried again (but the software one, the last resort).
#[derive(Debug, Default)]
pub struct Refusals {
    list: Vec<Refusal>,
}

impl Refusals {
    pub fn refused(&self, name: &str, codec: Codec) -> bool {
        self.list
            .iter()
            .any(|r| r.rung.name == name && r.rung.codec == codec)
    }

    /// Kept; true the first time this encoder refused this codec (said in the log and reported then only).
    pub fn add(&mut self, rung: &Rung, why: &str) -> bool {
        if self.refused(&rung.name, rung.codec) {
            return false;
        }
        self.list.push(Refusal {
            rung: rung.clone(),
            why: why.to_string(),
        });
        true
    }

    /// Every refusal, for the error that ends a show none of them started.
    pub fn all(&self) -> String {
        self.list
            .iter()
            .map(|r| format!("{}: {}", r.rung.label(), r.why))
            .collect::<Vec<_>>()
            .join("; ")
    }
}

/// The process's refusals.
pub fn refusals() -> &'static Mutex<Refusals> {
    static R: Mutex<Refusals> = Mutex::new(Refusals { list: Vec::new() });
    &R
}

/// The rungs in order. `codecs`: what the receiver takes, best first (H.264 among them). `hardware(c)`: the names
/// of the hardware encoders of `c`, the capturing GPU's own first. `software`: whether Microsoft's software H.264
/// encoder is registered. Hardware encoders that refused before are left out, and every rung that broke in this
/// session (`broken`, the software one too); with `force_software` only the software one is there.
pub fn plan(
    codecs: &[Codec],
    hardware: impl Fn(Codec) -> Vec<String>,
    software: bool,
    refused: &Refusals,
    force_software: bool,
    broken: &[Rung],
) -> Vec<Rung> {
    let mut out = Vec::new();
    if !force_software {
        for &c in codecs {
            for name in hardware(c) {
                let rung = Rung {
                    codec: c,
                    name,
                    software: false,
                };
                if !refused.refused(&rung.name, c) && !out.contains(&rung) {
                    out.push(rung);
                }
            }
        }
    }
    if software && (codecs.contains(&Codec::Avc) || force_software) {
        out.push(Rung {
            codec: Codec::Avc,
            name: SOFTWARE_H264.to_string(),
            software: true,
        });
    }
    out.retain(|r| !broken.contains(r));
    out
}

/// What a walk gave: the first rung that started, with its encoder, or why none did; and the refusals new in this
/// process, to be said and reported (with what took over).
pub struct Walked<E> {
    pub started: Result<(E, Rung), String>,
    pub new: Vec<Refusal>,
}

/// Tries the rungs in order until one starts (`start`), each refusal kept in `refused`. None started: an error
/// naming every refusal of the process (those of this walk and those skipped since an earlier one).
pub fn walk<E>(
    rungs: Vec<Rung>,
    refused: &mut Refusals,
    mut start: impl FnMut(&Rung) -> Result<E, String>,
) -> Walked<E> {
    let mut new = Vec::new();
    let mut tried = Vec::new();
    for rung in rungs {
        match start(&rung) {
            Ok(e) => {
                return Walked {
                    started: Ok((e, rung)),
                    new,
                }
            }
            Err(why) => {
                tried.push(format!("{}: {why}", rung.label()));
                // A GPU that went away refuses every encoder on it: no refusal of this one kept for the process.
                if !device_lost(&why) && refused.add(&rung, &why) {
                    new.push(Refusal { rung, why });
                }
            }
        }
    }
    // This walk's own failures (the software encoder's among them, which is not kept), then earlier ones.
    let earlier: Vec<String> = refused
        .all()
        .split("; ")
        .filter(|s| !s.is_empty() && !tried.iter().any(|t| t == s))
        .map(str::to_string)
        .collect();
    tried.extend(earlier);
    let why = if tried.is_empty() {
        "no encoder at all".to_string()
    } else {
        tried.join("; ")
    };
    Walked {
        started: Err(format!("no encoder started: {why}")),
        new,
    }
}

/// A refusal in the log and in its report: which encoder, the codec, the GPU the screen comes from (`gpu`, the
/// maker's name: an encoder may be another maker's), the failure (its HRESULT is in it), and what took over.
pub fn told(r: &Refusal, gpu: &str, took_over: Option<&Rung>) -> String {
    format!(
        "{} would not start (the screen from the {gpu} GPU): {}; {}",
        r.rung.label(),
        r.why,
        match took_over {
            Some(t) => format!("{} took over", t.label()),
            None => "nothing took over".to_string(),
        }
    )
}

/// Whether a failure of an encoder that has given no picture of the show yet is its refusal: the encoder's own
/// steps, not the conversion of the captured picture before it (which every encoder would meet).
pub fn first_picture_refusal(error: &str) -> bool {
    !error
        .strip_prefix(CONVERT)
        .is_some_and(|rest| rest.starts_with(": "))
}

/// The step that draws the encoder's picture (mf.rs: the GPU's video processor, or the processor): its failures
/// start with this and ": ".
pub const CONVERT: &str = "convert";

/// Whether a failure says that the GPU went away: removed, hung, reset or its driver failed (DXGI_ERROR_*). Nothing
/// made on that device works again; the next rung starts on a new one.
pub fn device_lost(error: &str) -> bool {
    ["0x887A0005", "0x887A0006", "0x887A0007", "0x887A0020"]
        .iter()
        .any(|hr| error.contains(hr))
}

/// An encoder that gives no first picture of the show (parameter sets alone do not count) this long after it began,
/// with the screen on and what is shown on it, is nudged: a keyframe asked for and, while no picture was captured
/// yet, the capture opened again (which gives the screen's picture at once). Again after each `PROBE_MS` with nothing;
/// after `NUDGES` unanswered it has broken, and the next rung goes on (PROTOCOL.md 4, "When sound comes and no
/// picture": a TV got the sound and never a picture, LUCH-3).
pub const FIRST_MS: u64 = 3000;
pub const PROBE_MS: u64 = 2000;
pub const NUDGES: u32 = 3;

/// The words of an encoder that gave no first picture: `failed` takes them as the encoder's.
pub const NO_FIRST: &str = "no first picture";

/// What `FirstPicture::quiet` says to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    Fine,
    Nudge,
    Broken,
}

/// The first-picture deadline of one encoder at work (`pump`): times in ms on the caller's clock. Time with the
/// screen off or the shared window hidden counts for nothing: nothing new is drawn then, whoever encodes it.
#[derive(Debug)]
pub struct FirstPicture {
    seen: bool,
    from: u64,
    nudged_at: Option<u64>,
    nudged: u32,
}

impl FirstPicture {
    /// A new encoder at work: its first picture is waited for from `now`.
    pub fn new(now: u64) -> Self {
        FirstPicture {
            seen: false,
            from: now,
            nudged_at: None,
            nudged: 0,
        }
    }

    /// A picture came out of it.
    pub fn picture(&mut self) {
        self.seen = true;
    }

    /// Whether one came yet.
    pub fn seen(&self) -> bool {
        self.seen
    }

    /// No picture this time round; `shown`: the screen is on and what is shared is on it.
    pub fn quiet(&mut self, now: u64, shown: bool) -> Verdict {
        if self.seen {
            return Verdict::Fine;
        }
        if !shown {
            *self = FirstPicture::new(now);
            return Verdict::Fine;
        }
        match self.nudged_at {
            None if now.saturating_sub(self.from) <= FIRST_MS => Verdict::Fine,
            Some(t) if now.saturating_sub(t) <= PROBE_MS => Verdict::Fine,
            Some(_) if self.nudged >= NUDGES => Verdict::Broken,
            _ => {
                self.nudged += 1;
                self.nudged_at = Some(now);
                Verdict::Nudge
            }
        }
    }
}

/// Why an encoder broke that gave no first picture.
pub fn no_first_picture() -> String {
    format!(
        "{NO_FIRST} in {} s with the screen on, {NUDGES} keyframes asked for brought none",
        (FIRST_MS + NUDGES as u64 * PROBE_MS) / 1000
    )
}

/// Whether an access unit of `codec` holds a picture: a slice (H.264, HEVC) or a frame (AV1), not parameter sets or
/// headers alone.
pub fn has_picture(codec: Codec, au: &[u8]) -> bool {
    match codec {
        Codec::Av1 => {
            // Low-overhead OBUs, each with its size: a frame, a frame header or a tile group is a picture.
            let mut i = 0;
            while i < au.len() {
                let h = au[i];
                let kind = (h >> 3) & 0x0F;
                if matches!(kind, 3 | 4 | 6) {
                    return true;
                }
                i += 1 + usize::from(h & 0x04 != 0);
                if h & 0x02 == 0 {
                    return false; // no size: the rest is this OBU
                }
                let (mut size, mut shift) = (0usize, 0);
                loop {
                    let Some(&b) = au.get(i) else { return false };
                    i += 1;
                    size |= usize::from(b & 0x7F) << shift;
                    shift += 7;
                    if b & 0x80 == 0 || shift > 56 {
                        break;
                    }
                }
                i = i.saturating_add(size);
            }
            false
        }
        _ => {
            let mut i = 0;
            while i + 3 < au.len() {
                if au[i..i + 3] == [0, 0, 1] {
                    let b = au[i + 3];
                    let vcl = match codec {
                        Codec::Hevc => (b >> 1) & 0x3F < 32,
                        _ => matches!(b & 0x1F, 1..=5),
                    };
                    if vcl {
                        return true;
                    }
                    i += 3;
                } else {
                    i += 1;
                }
            }
            false
        }
    }
}

/// What ended a show's loop, for its ladder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Failed {
    /// The encoder refused before its first picture of the show: the next rung, the refusal kept for the process.
    AtStart(String),
    /// An encoder that worked broke: the next rung, the broken one left out for the rest of the session.
    MidShow(String),
}

/// How the show's loop ended in `error`: by its encoder (`own`, the encoder's last failure, when the error is that)
/// before or after its first picture of the show (`started`), or by anything else (None: the show ends as before).
/// The conversion before the encoder is no encoder's failure, unless the GPU itself went away: that is a break
/// whoever saw it first, the capture or the encoder, and whenever, before the first picture too (LUCH-43: the
/// capture opened again on a device just removed, "DuplicateOutput: … (0x887A0005)"): the next rung goes on a new
/// device (pipeline::renew_lost), and nothing is kept against the encoder for the process.
pub fn failed(error: &str, own: Option<&str>, started: bool) -> Option<Failed> {
    if device_lost(error) {
        return Some(Failed::MidShow(error.to_string()));
    }
    // An encoder whose first picture never came (pump's FirstPicture) is broken by the pump, not by its own call.
    let encoders =
        (own == Some(error) || error.starts_with(NO_FIRST)) && first_picture_refusal(error);
    match (started, encoders) {
        (false, true) => Some(Failed::AtStart(error.to_string())),
        (true, true) => Some(Failed::MidShow(error.to_string())),
        _ => None,
    }
}

/// The rungs that broke mid-show in this session: none of them is taken again in it.
#[derive(Debug, Default)]
pub struct Broken {
    list: Vec<Refusal>,
}

impl Broken {
    pub fn rungs(&self) -> Vec<Rung> {
        self.list.iter().map(|r| r.rung.clone()).collect()
    }

    /// Each break, for the words that end a show none is left for.
    pub fn all(&self) -> String {
        self.list
            .iter()
            .map(|r| format!("{}: {}", r.rung.label(), r.why))
            .collect::<Vec<_>>()
            .join("; ")
    }
}

/// What a show goes on with after its encoder broke.
pub enum Next<E> {
    /// Another encoder of the same codec: the same stream, from a keyframe; the receiver is told nothing.
    Same(E),
    /// Another codec, or a picture of another size: a new `start` first, as for a refusal at the start.
    NewStart(E),
    /// No rung left: the show ends with these words, naming each break.
    End(String),
}

/// A step down after a break: what comes next, and the lines for the log.
pub struct Stepped<E> {
    pub next: Next<E>,
    pub said: Vec<String>,
}

/// The encoder on `rung` broke mid-show (`why`): kept as broken for the session, and the next rung started by `next`
/// (given every rung broken so far, to leave out; it gives the encoder and its rung, or why none started).
/// `same_stream`: whether that rung goes on in the stream as it is (its codec and its size), with no new start.
pub fn broke<E>(
    broken: &mut Broken,
    rung: &Rung,
    why: &str,
    same_stream: impl Fn(&Rung) -> bool,
    next: impl FnOnce(&[Rung]) -> Result<(E, Rung), String>,
) -> Stepped<E> {
    broken.list.push(Refusal {
        rung: rung.clone(),
        why: why.to_string(),
    });
    let line = |then: String| {
        format!(
            "encoder {} {} broke mid-show: {why}; {then}",
            rung.codec.mime(),
            rung.name
        )
    };
    match next(&broken.rungs()) {
        Ok((e, n)) if same_stream(&n) => Stepped {
            said: vec![
                line(format!("next {} {}", n.codec.mime(), n.name)),
                format!(
                    "{} goes on with {}: no new start, a keyframe first",
                    n.codec.mime(),
                    n.name
                ),
            ],
            next: Next::Same(e),
        },
        Ok((e, n)) => Stepped {
            said: vec![line(format!("next {} {}", n.codec.mime(), n.name))],
            next: Next::NewStart(e),
        },
        Err(none) => Stepped {
            said: vec![line("no other encoder".into())],
            next: Next::End(format!(
                "the encoder broke mid-show and no other took over: {}; {none}",
                broken.all()
            )),
        },
    }
}

/// The log's line of a refusal at the start: `encoder video/av01 NVIDIA AV1 refused at start: …; next video/avc …`.
pub fn refused_line(r: &Refusal, next: Option<&Rung>) -> String {
    format!(
        "encoder {} {} refused at start: {}; {}",
        r.rung.codec.mime(),
        r.rung.name,
        r.why,
        match next {
            Some(n) => format!("next {} {}", n.codec.mime(), n.name),
            None => "no other encoder".to_string(),
        }
    )
}

/// Why a `start` goes again in a session: the encoder on `rung` refused at the start, or broke mid-show.
pub fn cause(rung: &Rung, mid_show: bool) -> String {
    format!(
        "{} {}",
        rung.name,
        if mid_show {
            "broke mid-show"
        } else {
            "refused at start"
        }
    )
}

/// The log's line of a `start` sent again in a session (PROTOCOL.md 4): `start again with video/avc 1920x1080: …`.
pub fn again_line(next: &Rung, (w, h): (u32, u32), cause: &str) -> String {
    format!("start again with {} {w}x{h}: {cause}", next.codec.mime())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rung(codec: Codec, name: &str) -> Rung {
        Rung {
            codec,
            name: name.into(),
            software: name == SOFTWARE_H264,
        }
    }

    /// A PC with an NVIDIA card (H.264, HEVC, AV1) and the processor's AMD graphics (H.264, HEVC).
    fn two_gpus(c: Codec) -> Vec<String> {
        match c {
            Codec::Av1 => vec!["NVIDIA AV1".into()],
            Codec::Hevc => vec!["NVIDIA HEVC".into(), "AMD HEVC".into()],
            Codec::Avc => vec!["NVIDIA H.264".into(), "AMD H.264".into()],
        }
    }

    /// LUCH-3: an encoder that gives no first picture with the screen on is nudged after FIRST_MS, again after each
    /// PROBE_MS, and broken after NUDGES unanswered; the time the screen is off or the window hidden counts for
    /// nothing; a picture ends it all.
    #[test]
    fn no_first_picture_is_nudged_then_broken() {
        let mut f = FirstPicture::new(0);
        assert_eq!(f.quiet(3000, true), Verdict::Fine);
        assert_eq!(f.quiet(3001, true), Verdict::Nudge);
        assert_eq!(f.quiet(5000, true), Verdict::Fine);
        assert_eq!(f.quiet(5002, true), Verdict::Nudge);
        assert_eq!(f.quiet(7003, true), Verdict::Nudge);
        assert_eq!(f.quiet(9003, true), Verdict::Fine);
        assert_eq!(f.quiet(9004, true), Verdict::Broken);
        assert!(no_first_picture().starts_with("no first picture in 9 s"));

        let mut f = FirstPicture::new(0);
        assert_eq!(f.quiet(2000, true), Verdict::Fine);
        assert_eq!(
            f.quiet(60_000, false),
            Verdict::Fine,
            "hidden: nothing drawn"
        );
        assert_eq!(
            f.quiet(62_000, true),
            Verdict::Fine,
            "counted from the screen on"
        );
        assert_eq!(f.quiet(63_001, true), Verdict::Nudge);
        f.picture();
        assert_eq!(f.quiet(100_000, true), Verdict::Fine);
        assert!(f.seen());
    }

    /// The pump's break is the encoder's, before its first picture a refusal at the start.
    #[test]
    fn no_first_picture_is_the_encoders_failure() {
        let e = no_first_picture();
        assert_eq!(failed(&e, None, false), Some(Failed::AtStart(e.clone())));
        assert_eq!(
            failed(&e, Some("other"), true),
            Some(Failed::MidShow(e.clone()))
        );
    }

    /// Parameter sets are no picture; a slice or a frame is.
    #[test]
    fn parameter_sets_alone_are_no_picture() {
        let sps_pps = [0, 0, 0, 1, 0x67, 1, 2, 0, 0, 0, 1, 0x68, 3];
        assert!(!has_picture(Codec::Avc, &sps_pps));
        let idr = [&sps_pps[..], &[0, 0, 1, 0x65, 0x88]].concat();
        assert!(has_picture(Codec::Avc, &idr));
        assert!(has_picture(Codec::Avc, &[0, 0, 0, 1, 0x41, 0x9a]));
        // HEVC: VPS 32, SPS 33, PPS 34; IDR_W_RADL 19.
        let ps = [0, 0, 0, 1, 0x40, 1, 0, 0, 1, 0x42, 1, 0, 0, 1, 0x44, 1];
        assert!(!has_picture(Codec::Hevc, &ps));
        assert!(has_picture(
            Codec::Hevc,
            &[&ps[..], &[0, 0, 1, 0x26, 1, 0xaf]].concat()
        ));
        // AV1: a temporal delimiter (2) and a sequence header (1), sized; then a frame (6).
        let headers = [0x12, 0x00, 0x0A, 0x02, 0xAA, 0xBB];
        assert!(!has_picture(Codec::Av1, &headers));
        assert!(has_picture(
            Codec::Av1,
            &[&headers[..], &[0x32, 0x01, 0x10]].concat()
        ));
        assert!(!has_picture(Codec::Avc, &[]));
    }

    #[test]
    fn a_test_can_make_an_encoder_fail_on_the_first_picture() {
        assert!(fails_first(
            Some("fail-first:AV1"),
            "NVIDIA AV1 Encoder MFT"
        ));
        assert!(fails_first(
            Some(" fail-first:nvidia av1 "),
            "NVIDIA AV1 Encoder MFT"
        ));
        assert!(!fails_first(
            Some("fail-first:AV1"),
            "NVIDIA HEVC Encoder MFT"
        ));
        assert!(
            !fails_first(Some("fail-first:"), "NVIDIA AV1 Encoder MFT"),
            "a part is needed"
        );
        assert!(!fails_first(Some("software"), "NVIDIA AV1 Encoder MFT"));
        assert!(!fails_first(None, "NVIDIA AV1 Encoder MFT"));
        assert!(!forced_software(Some("fail-first:AV1")));
    }

    #[test]
    fn the_chosen_codec_first_then_the_others_then_software() {
        let p = plan(
            &[Codec::Hevc, Codec::Av1, Codec::Avc],
            two_gpus,
            true,
            &Refusals::default(),
            false,
            &[],
        );
        assert_eq!(
            p,
            vec![
                rung(Codec::Hevc, "NVIDIA HEVC"),
                rung(Codec::Hevc, "AMD HEVC"),
                rung(Codec::Av1, "NVIDIA AV1"),
                rung(Codec::Avc, "NVIDIA H.264"),
                rung(Codec::Avc, "AMD H.264"),
                rung(Codec::Avc, SOFTWARE_H264),
            ]
        );
    }

    #[test]
    fn only_what_the_receiver_takes() {
        // A receiver of H.264 alone: no HEVC or AV1 rung.
        let p = plan(
            &[Codec::Avc],
            two_gpus,
            true,
            &Refusals::default(),
            false,
            &[],
        );
        assert_eq!(
            p.iter().map(|r| r.codec).collect::<Vec<_>>(),
            [Codec::Avc; 3]
        );
        // Not registered (Windows N without its media pack): no software rung.
        let p = plan(
            &[Codec::Avc],
            two_gpus,
            false,
            &Refusals::default(),
            false,
            &[],
        );
        assert!(p.iter().all(|r| !r.software));
    }

    #[test]
    fn with_no_hardware_encoder_software_h264() {
        // LUCH-2D: a virtual machine, a PC without its graphics driver.
        let p = plan(
            &[Codec::Hevc, Codec::Avc],
            |_| Vec::new(),
            true,
            &Refusals::default(),
            false,
            &[],
        );
        assert_eq!(p, vec![rung(Codec::Avc, SOFTWARE_H264)]);
    }

    #[test]
    fn forced_software_is_the_only_rung() {
        assert!(forced_software(Some("software")));
        assert!(forced_software(Some(" Software\n")));
        assert!(!forced_software(Some("hardware")));
        assert!(!forced_software(Some("")));
        assert!(!forced_software(None));
        let p = plan(
            &[Codec::Av1, Codec::Hevc, Codec::Avc],
            two_gpus,
            true,
            &Refusals::default(),
            true,
            &[],
        );
        assert_eq!(p, vec![rung(Codec::Avc, SOFTWARE_H264)]);
    }

    #[test]
    fn a_refused_hardware_encoder_is_not_tried_again() {
        let mut r = Refusals::default();
        assert!(r.add(
            &rung(Codec::Hevc, "NVIDIA HEVC"),
            "SetOutputType: (0xC00D36B4)"
        ));
        // Said once: the same refusal again is not new.
        assert!(!r.add(&rung(Codec::Hevc, "NVIDIA HEVC"), "again"));
        // The same encoder for another codec is another rung.
        assert!(!r.refused("NVIDIA HEVC", Codec::Avc));
        let p = plan(&[Codec::Hevc, Codec::Avc], two_gpus, true, &r, false, &[]);
        assert_eq!(p[0], rung(Codec::Hevc, "AMD HEVC"));
        // The software encoder, the last resort, is tried whatever it did before.
        let mut r = Refusals::default();
        r.add(&rung(Codec::Avc, SOFTWARE_H264), "E_FAIL");
        let p = plan(&[Codec::Avc], |_| Vec::new(), true, &r, false, &[]);
        assert_eq!(p, vec![rung(Codec::Avc, SOFTWARE_H264)]);
    }

    #[test]
    fn the_walk_goes_down_until_one_starts() {
        let mut r = Refusals::default();
        let rungs = plan(&[Codec::Hevc, Codec::Avc], two_gpus, true, &r, false, &[]);
        let mut tried = Vec::new();
        let w = walk(rungs, &mut r, |g| {
            tried.push(g.name.clone());
            match g.name.as_str() {
                "NVIDIA HEVC" => Err("ProcessOutput: E_FAIL (0x80004005)".into()),
                "AMD HEVC" => Err("MFT_MESSAGE_SET_D3D_MANAGER: (0x80070057)".into()),
                _ => Ok(g.name.clone()),
            }
        });
        let (enc, won) = w.started.unwrap();
        assert_eq!(enc, "NVIDIA H.264");
        assert_eq!(won, rung(Codec::Avc, "NVIDIA H.264"));
        assert_eq!(tried, ["NVIDIA HEVC", "AMD HEVC", "NVIDIA H.264"]);
        assert_eq!(w.new.len(), 2);
        let said = told(&w.new[0], "Nvidia", Some(&won));
        assert_eq!(
            said,
            "HEVC with NVIDIA HEVC would not start (the screen from the Nvidia GPU): ProcessOutput: E_FAIL \
             (0x80004005); H.264 with NVIDIA H.264 took over"
        );
        // Another maker's encoder is not said to be on the GPU the screen comes from (seen live: "HEVC with
        // AMDh265Encoder on Nvidia GPU").
        let said = told(&w.new[1], "Nvidia", Some(&won));
        assert!(
            said.starts_with(
                "HEVC with AMD HEVC would not start (the screen from the Nvidia GPU): "
            ),
            "{said}"
        );
        // The next show of the process starts on the one that worked, nothing new to say.
        let rungs = plan(&[Codec::Hevc, Codec::Avc], two_gpus, true, &r, false, &[]);
        assert_eq!(rungs[0], rung(Codec::Avc, "NVIDIA H.264"));
        let w = walk(rungs, &mut r, |g| Ok::<_, String>(g.name.clone()));
        assert!(w.new.is_empty());
    }

    /// LUCH-43: an encoder that would not start because the GPU went away is not refused for the process: the next
    /// show tries it again on the new device.
    #[test]
    fn a_lost_gpu_is_no_refusal_kept() {
        let mut r = Refusals::default();
        let rungs = plan(&[Codec::Hevc, Codec::Avc], two_gpus, true, &r, false, &[]);
        let w = walk(rungs, &mut r, |g| match g.name.as_str() {
            "NVIDIA HEVC" => Err("MFT_MESSAGE_SET_D3D_MANAGER: (0x887A0005)".into()),
            _ => Ok(g.name.clone()),
        });
        assert!(w.started.is_ok());
        assert!(w.new.is_empty(), "a lost device is said as a refusal");
        assert!(!r.refused("NVIDIA HEVC", Codec::Hevc));
    }

    #[test]
    fn software_only_when_every_hardware_encoder_failed() {
        let mut r = Refusals::default();
        let rungs = plan(&[Codec::Hevc, Codec::Avc], two_gpus, true, &r, false, &[]);
        let w = walk(rungs, &mut r, |g| {
            if g.software {
                Ok(())
            } else {
                Err(format!("{} failed", g.name))
            }
        });
        assert!(w.started.unwrap().1.software);
        assert_eq!(w.new.len(), 4);
    }

    #[test]
    fn when_none_starts_the_error_names_every_refusal() {
        let mut r = Refusals::default();
        let rungs = plan(&[Codec::Avc], two_gpus, true, &r, false, &[]);
        let w = walk(rungs, &mut r, |g| Err::<(), _>(format!("{} no", g.name)));
        let e = w.started.unwrap_err();
        for name in ["NVIDIA H.264", "AMD H.264", SOFTWARE_H264] {
            assert!(e.contains(&format!("{name} no")), "{e}");
        }
        assert_eq!(
            told(&w.new[0], "Nvidia", None).rsplit("; ").next(),
            Some("nothing took over")
        );
        // Later in the process the hardware ones are skipped, and still named.
        let rungs = plan(&[Codec::Avc], two_gpus, true, &r, false, &[]);
        let w = walk(rungs, &mut r, |g| Err::<(), _>(format!("{} no", g.name)));
        let e = w.started.unwrap_err();
        assert!(
            e.contains("NVIDIA H.264 no") && e.contains("AMD H.264 no"),
            "{e}"
        );
        assert!(w.new.is_empty());
    }

    #[test]
    fn a_test_can_make_an_encoder_break_or_stall_after_some_pictures() {
        let nv = "NVIDIA AV1 Encoder MFT";
        assert_eq!(
            trouble(Some("fail-after:AV1:30"), nv),
            Some((Trouble::Fail, 30))
        );
        assert_eq!(
            trouble(Some(" stall-after:nvidia av1:5 "), nv),
            Some((Trouble::Stall, 5))
        );
        assert_eq!(trouble(Some("fail-after:HEVC:30"), nv), None);
        assert_eq!(
            trouble(Some("fail-after:AV1"), nv),
            None,
            "a count is needed"
        );
        assert_eq!(
            trouble(Some("fail-after::30"), nv),
            None,
            "a part is needed"
        );
        assert_eq!(trouble(Some("fail-first:AV1"), nv), None);
        assert_eq!(trouble(None, nv), None);
        assert!(!fails_first(Some("fail-after:AV1:30"), nv));
    }

    #[test]
    fn a_lost_device_is_told_by_its_hresult() {
        for lost in [
            "GetEvent: The GPU device instance has been suspended. (0x887A0005)",
            "ProcessInput: (0x887A0006)",
            &format!("{CONVERT}: (0x887A0007)"),
            "AcquireNextFrame: (0x887A0020)",
        ] {
            assert!(device_lost(lost), "{lost}");
        }
        assert!(!device_lost("ProcessOutput: E_FAIL (0x80004005)"));
    }

    #[test]
    fn a_failure_after_the_first_picture_is_a_break_mid_show() {
        let e = "ProcessOutput: E_FAIL (0x80004005)";
        // The encoder's own failure: before its first picture a refusal, after it a break.
        assert_eq!(failed(e, Some(e), false), Some(Failed::AtStart(e.into())));
        assert_eq!(failed(e, Some(e), true), Some(Failed::MidShow(e.into())));
        // The conversion before the encoder: no encoder's fault, the show ends as before.
        let blt = format!("{CONVERT}: (0x80070057)");
        let blt = blt.as_str();
        assert_eq!(failed(blt, Some(blt), true), None);
        assert_eq!(failed(blt, Some(blt), false), None);
        // The capture's failure: the show ends as before, unless the GPU itself went away mid-show.
        assert_eq!(failed("AcquireNextFrame: (0x887A0026)", None, true), None);
        let gone = "D3D11CreateDevice: (0x887A0005)";
        assert_eq!(failed(gone, None, true), Some(Failed::MidShow(gone.into())));
        // Before the first picture as well (LUCH-43): the capture reopened on a device just removed.
        assert_eq!(
            failed(gone, None, false),
            Some(Failed::MidShow(gone.into()))
        );
        let dup = "DuplicateOutput: The GPU device instance has been suspended. (0x887A0005)";
        assert_eq!(failed(dup, None, false), Some(Failed::MidShow(dup.into())));
        // The encoder's own lost device is no refusal kept for the process: a break, its device made again.
        let enc_lost = "ProcessInput: (0x887A0005)";
        assert_eq!(
            failed(enc_lost, Some(enc_lost), false),
            Some(Failed::MidShow(enc_lost.into()))
        );
        // A lost device in a conversion mid-show is a break all the same.
        let lost_blt = format!("{CONVERT}: (0x887A0005)");
        let lost_blt = lost_blt.as_str();
        assert_eq!(
            failed(lost_blt, Some(lost_blt), true),
            Some(Failed::MidShow(lost_blt.into()))
        );
    }

    /// The next rung of the same codec at another size (the software encoder's smaller picture) needs a new start:
    /// the log does not say it goes on without one.
    #[test]
    fn the_same_codec_at_another_size_is_a_new_start() {
        let mut broken = Broken::default();
        let (hw, sw) = (
            Rung {
                codec: Codec::Avc,
                name: "NVIDIA H.264".into(),
                software: false,
            },
            Rung {
                codec: Codec::Avc,
                name: SOFTWARE_H264.into(),
                software: true,
            },
        );
        let s = broke(
            &mut broken,
            &hw,
            "E_FAIL",
            |n| !n.software,
            |_| Ok((sw.name.clone(), sw.clone())),
        );
        assert!(matches!(&s.next, Next::NewStart(_)));
        assert_eq!(
            s.said,
            [format!(
                "encoder video/avc NVIDIA H.264 broke mid-show: E_FAIL; next video/avc {SOFTWARE_H264}"
            )]
        );
    }

    #[test]
    fn an_encoder_that_broke_mid_show_hands_over_to_the_next_rung() {
        let mut broken = Broken::default();
        let rungs = plan(
            &[Codec::Hevc, Codec::Avc],
            two_gpus,
            true,
            &Refusals::default(),
            false,
            &[],
        );
        // The rungs a walk would start on, without those broken in this session.
        let walk_from = |skip: &[Rung]| {
            rungs
                .iter()
                .find(|r| !skip.contains(r))
                .map(|r| (r.name.clone(), r.clone()))
                .ok_or_else(|| "no encoder started: none left".to_string())
        };
        let same_codec = |r: &Rung| {
            let codec = r.codec;
            move |n: &Rung| n.codec == codec
        };
        // HEVC on the NVIDIA card breaks: AMD's HEVC goes on, no new start.
        let s = broke(
            &mut broken,
            &rungs[0],
            "ProcessInput: (0x8000FFFF)",
            same_codec(&rungs[0]),
            walk_from,
        );
        assert!(
            matches!(&s.next, Next::Same(e) if e == "AMD HEVC"),
            "{:?}",
            s.said
        );
        assert_eq!(
            s.said,
            [
                "encoder video/hevc NVIDIA HEVC broke mid-show: ProcessInput: (0x8000FFFF); next video/hevc AMD HEVC",
                "video/hevc goes on with AMD HEVC: no new start, a keyframe first",
            ]
        );
        // Then AMD's breaks too: H.264, a new codec, so a new start.
        let s = broke(
            &mut broken,
            &rungs[1],
            "GetEvent: no picture for 3 s",
            same_codec(&rungs[1]),
            walk_from,
        );
        assert!(matches!(&s.next, Next::NewStart(e) if e == "NVIDIA H.264"));
        assert_eq!(
            s.said,
            ["encoder video/hevc AMD HEVC broke mid-show: GetEvent: no picture for 3 s; next video/avc NVIDIA H.264"]
        );
        assert_eq!(
            broken.rungs(),
            rungs[..2].to_vec(),
            "neither is taken again"
        );
        // Every rung broke: the show ends, naming each.
        for r in &rungs[2..rungs.len() - 1] {
            broke(&mut broken, r, "E_FAIL", same_codec(r), walk_from);
        }
        let last = rungs.last().unwrap();
        let s = broke(&mut broken, last, "E_FAIL", same_codec(last), walk_from);
        let Next::End(words) = s.next else {
            panic!("nothing left")
        };
        assert_eq!(
            s.said,
            [format!(
                "encoder video/avc {SOFTWARE_H264} broke mid-show: E_FAIL; no other encoder"
            )]
        );
        for said in [
            "HEVC with NVIDIA HEVC: ProcessInput: (0x8000FFFF)",
            "HEVC with AMD HEVC: GetEvent",
            "none left",
        ] {
            assert!(words.contains(said), "{words}");
        }
    }

    #[test]
    fn a_rung_broken_mid_show_is_not_planned_again_in_the_session_not_even_software() {
        let sw = rung(Codec::Avc, SOFTWARE_H264);
        let nv = rung(Codec::Avc, "NVIDIA H.264");
        let p = plan(
            &[Codec::Avc],
            two_gpus,
            true,
            &Refusals::default(),
            false,
            &[nv.clone(), sw],
        );
        assert_eq!(p, vec![rung(Codec::Avc, "AMD H.264")]);
    }

    #[test]
    fn the_log_says_what_refused_or_broke_and_what_a_new_start_is_for() {
        let r = Refusal {
            rung: rung(Codec::Av1, "NVIDIA AV1"),
            why: "LUCH_ENCODER=fail-first: NVIDIA AV1 refused the first picture, for a test".into(),
        };
        let next = rung(Codec::Avc, "NVIDIA H.264");
        assert_eq!(
            refused_line(&r, Some(&next)),
            "encoder video/av01 NVIDIA AV1 refused at start: LUCH_ENCODER=fail-first: NVIDIA AV1 refused the \
             first picture, for a test; next video/avc NVIDIA H.264"
        );
        assert_eq!(
            refused_line(&r, None).rsplit("; ").next(),
            Some("no other encoder")
        );
        assert_eq!(
            again_line(&next, (1920, 1080), &cause(&r.rung, false)),
            "start again with video/avc 1920x1080: NVIDIA AV1 refused at start"
        );
        assert_eq!(
            again_line(&next, (1280, 720), &cause(&r.rung, true)),
            "start again with video/avc 1280x720: NVIDIA AV1 broke mid-show"
        );
    }

    #[test]
    fn the_codecs_of_another_gpu_come_after_the_own() {
        assert_eq!(
            codecs(
                vec![Codec::Hevc, Codec::Avc],
                vec![Codec::Av1, Codec::Hevc, Codec::Avc]
            ),
            [Codec::Hevc, Codec::Avc, Codec::Av1]
        );
    }

    #[test]
    fn a_conversion_failure_is_no_encoders_refusal() {
        assert!(first_picture_refusal("ProcessOutput: E_FAIL (0x80004005)"));
        assert!(first_picture_refusal("GetEvent: (0x8000FFFF)"));
        assert!(!first_picture_refusal(&format!("{CONVERT}: (0x80070057)")));
        // Only that step: an encoder's own word that merely starts so is its own.
        assert!(first_picture_refusal("converter: (0x80004005)"));
    }
}
