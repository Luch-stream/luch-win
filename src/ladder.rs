//! Which encoder a show takes, tried "until one works": a ladder of (codec, encoder) rungs. The codec chosen for the
//! receiver first (codec.rs), on every hardware encoder that makes it (the capturing GPU's own first, then another
//! GPU's: a PC may have an NVIDIA card and the processor's AMD or Intel graphics), then the receiver's other codecs
//! the same way (AV1, HEVC, H.264), and only when no hardware encoder could start, Microsoft's software H.264
//! encoder. An encoder that refuses (it does not activate, takes no media type at the real size, no D3D manager, or
//! gives no first picture) is remembered for the rest of the process and not tried again; each refusal is said once,
//! in the log and as an automatic report, with what took over. win/mf.rs walks it; here, out of the Windows code, so
//! that its tests run anywhere.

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
/// encoder is registered. Hardware encoders that refused before are left out; with `force_software` only the
/// software one is there.
pub fn plan(
    codecs: &[Codec],
    hardware: impl Fn(Codec) -> Vec<String>,
    software: bool,
    refused: &Refusals,
    force_software: bool,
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
                if refused.add(&rung, &why) {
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
    !error.starts_with("VideoProcessorBlt")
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
        let p = plan(&[Codec::Avc], two_gpus, true, &Refusals::default(), false);
        assert_eq!(
            p.iter().map(|r| r.codec).collect::<Vec<_>>(),
            [Codec::Avc; 3]
        );
        // Not registered (Windows N without its media pack): no software rung.
        let p = plan(&[Codec::Avc], two_gpus, false, &Refusals::default(), false);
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
        let p = plan(&[Codec::Hevc, Codec::Avc], two_gpus, true, &r, false);
        assert_eq!(p[0], rung(Codec::Hevc, "AMD HEVC"));
        // The software encoder, the last resort, is tried whatever it did before.
        let mut r = Refusals::default();
        r.add(&rung(Codec::Avc, SOFTWARE_H264), "E_FAIL");
        let p = plan(&[Codec::Avc], |_| Vec::new(), true, &r, false);
        assert_eq!(p, vec![rung(Codec::Avc, SOFTWARE_H264)]);
    }

    #[test]
    fn the_walk_goes_down_until_one_starts() {
        let mut r = Refusals::default();
        let rungs = plan(&[Codec::Hevc, Codec::Avc], two_gpus, true, &r, false);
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
        let rungs = plan(&[Codec::Hevc, Codec::Avc], two_gpus, true, &r, false);
        assert_eq!(rungs[0], rung(Codec::Avc, "NVIDIA H.264"));
        let w = walk(rungs, &mut r, |g| Ok::<_, String>(g.name.clone()));
        assert!(w.new.is_empty());
    }

    #[test]
    fn software_only_when_every_hardware_encoder_failed() {
        let mut r = Refusals::default();
        let rungs = plan(&[Codec::Hevc, Codec::Avc], two_gpus, true, &r, false);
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
        let rungs = plan(&[Codec::Avc], two_gpus, true, &r, false);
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
        let rungs = plan(&[Codec::Avc], two_gpus, true, &r, false);
        let w = walk(rungs, &mut r, |g| Err::<(), _>(format!("{} no", g.name)));
        let e = w.started.unwrap_err();
        assert!(
            e.contains("NVIDIA H.264 no") && e.contains("AMD H.264 no"),
            "{e}"
        );
        assert!(w.new.is_empty());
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
        assert!(!first_picture_refusal("VideoProcessorBlt: (0x80070057)"));
    }
}
