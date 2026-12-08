//! The video codecs, by the protocol's MIME types (PROTOCOL.md 4, 5): which one a session takes, from what the receiver
//! decodes in hardware (`hw.video`), its measured decode times (`bench`), and the encoders this PC has; and what this
//! PC's receiver says it decodes. Windows-free, so it is tested everywhere.

use luch_proto::msg::VideoDecoder;
use serde_json::Value;
use std::collections::BTreeMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Codec {
    Avc,
    Hevc,
    Av1,
}

/// Best first when both ends do them in hardware at the same latency: AV1 compresses best, then HEVC.
pub const BEST_FIRST: [Codec; 3] = [Codec::Av1, Codec::Hevc, Codec::Avc];

/// Two decode times this close are the same (luch-proto's choose_codec uses the same 1 ms between HEVC and H.264).
const TIED_MS: f64 = 1.0;

impl Codec {
    pub fn mime(self) -> &'static str {
        match self {
            Codec::Avc => "video/avc",
            Codec::Hevc => "video/hevc",
            // Android's name for it (MediaFormat.MIMETYPE_VIDEO_AV1), which every Luch end uses.
            Codec::Av1 => "video/av01",
        }
    }

    pub fn from_mime(m: &str) -> Option<Codec> {
        BEST_FIRST.into_iter().find(|c| c.mime() == m)
    }

    /// The short name of `--codec` and the tray's menu.
    pub fn name(self) -> &'static str {
        match self {
            Codec::Avc => "avc",
            Codec::Hevc => "hevc",
            Codec::Av1 => "av1",
        }
    }

    pub fn from_name(n: &str) -> Option<Codec> {
        BEST_FIRST.into_iter().find(|c| c.name() == n)
    }

    /// How people call it.
    pub fn label(self) -> &'static str {
        match self {
            Codec::Avc => "H.264",
            Codec::Hevc => "HEVC",
            Codec::Av1 => "AV1",
        }
    }
}

fn listed(welcome: &Value, key: &str, c: Codec) -> bool {
    welcome[key]
        .as_array()
        .is_some_and(|d| d.iter().any(|m| m.as_str() == Some(c.mime())))
}

/// The codecs a session with this receiver may take, best first; H.264 is always last, the one every receiver
/// decodes. `chosen` is the person's choice ("" for automatic), `encoders` what this PC encodes in hardware.
///
/// Automatic: only what the receiver decodes in hardware (`hw.video`) and this PC encodes; of those, the fastest to
/// decode by the receiver's bench, decode times within 1 ms counting as the same, and then AV1, HEVC, H.264. A
/// receiver that says nothing of its hardware (older ones) gets its bench's `prefer`, else H.264, as luch-proto's
/// choose_codec does.
pub fn ranked(welcome: &Value, chosen: &str, encoders: &[Codec]) -> Vec<Codec> {
    let decodes = |c: Codec| c == Codec::Avc || listed(welcome, "decoders", c);
    let mut out = Vec::new();
    if let Some(c) = Codec::from_name(chosen) {
        if decodes(c) && (encoders.contains(&c) || c == Codec::Avc) {
            out.push(c);
        }
    }
    let hw = welcome["hw"]["video"].as_object();
    let bench = |c: Codec| -> Option<f64> {
        let b = &welcome["bench"][c.mime()];
        if b.get("error").is_some() {
            return Some(f64::INFINITY);
        }
        b["ms"].as_f64()
    };
    let mut auto: Vec<Codec> = match hw {
        Some(hw) => BEST_FIRST
            .into_iter()
            .filter(|c| hw.contains_key(c.mime()) && decodes(*c) && encoders.contains(c))
            .filter(|c| bench(*c) != Some(f64::INFINITY))
            .collect(),
        None => {
            let prefer = welcome["bench"]["prefer"]
                .as_str()
                .and_then(Codec::from_mime)
                .filter(|c| decodes(*c) && encoders.contains(c));
            prefer.into_iter().collect()
        }
    };
    // The bench, where it measured every candidate: the slow ones go after the fast ones, the order kept among
    // those tied.
    if let Some(fastest) = auto
        .iter()
        .map(|c| bench(*c))
        .collect::<Option<Vec<f64>>>()
        .and_then(|ms| ms.into_iter().reduce(f64::min))
    {
        auto.sort_by_key(|c| bench(*c).is_some_and(|ms| ms > fastest + TIED_MS));
    }
    for c in auto.into_iter().chain([Codec::Avc]) {
        if !out.contains(&c) {
            out.push(c);
        }
    }
    out
}

/// The codec for one receiver.
pub fn choose(welcome: &Value, chosen: &str, encoders: &[Codec]) -> Codec {
    ranked(welcome, chosen, encoders)[0]
}

/// One codec for several receivers (a group's one picture): the best of the first one's that every other takes.
pub fn choose_common(welcomes: &[&Value], chosen: &str, encoders: &[Codec]) -> Codec {
    common_ranked(welcomes, chosen, encoders)[0]
}

/// Every codec all the receivers take, in the first one's order (ladder.rs walks it); H.264 at least.
pub fn common_ranked(welcomes: &[&Value], chosen: &str, encoders: &[Codec]) -> Vec<Codec> {
    let lists: Vec<Vec<Codec>> = welcomes
        .iter()
        .map(|w| ranked(w, chosen, encoders))
        .collect();
    let common: Vec<Codec> = lists
        .first()
        .map(|first| {
            first
                .iter()
                .copied()
                .filter(|c| lists.iter().all(|l| l.contains(c)))
                .collect()
        })
        .unwrap_or_default();
    if common.is_empty() {
        vec![Codec::Avc]
    } else {
        common
    }
}

/// A hardware decoder this PC's receiver found (the graphics card's D3D11 video decoder profiles).
#[derive(Debug, Clone, PartialEq)]
pub struct HwDecoder {
    pub codec: Codec,
    /// The card's name.
    pub decoder: String,
    /// The largest picture it decodes (of 1920x1080, 3840x2160, 4096x2304, 7680x4320).
    pub max: (u32, u32),
    pub ten_bit: bool,
}

/// The receiver's `decoders` and `hw.video` (PROTOCOL.md 5): every codec it decodes, on the card or on the processor,
/// and, under `hw.video`, only those the card decodes.
pub fn receiver_caps(
    hardware: &[HwDecoder],
    software: &[Codec],
) -> (Vec<&'static str>, BTreeMap<String, VideoDecoder>) {
    let mut video = BTreeMap::new();
    for d in hardware {
        let (w, h) = d.max;
        let fits = |fw: u32, fh: u32| Some(w >= fw && h >= fh);
        video.insert(
            d.codec.mime().to_string(),
            VideoDecoder {
                decoder: Some(d.decoder.clone()),
                max: Some(format!("{w}x{h}")),
                p1080_60: fits(1920, 1080),
                p1080_120: fits(1920, 1080),
                p2160_30: fits(3840, 2160),
                p2160_60: fits(3840, 2160),
                ten_bit: Some(d.ten_bit),
                low_latency: Some(true),
                ..Default::default()
            },
        );
    }
    let decoders = BEST_FIRST
        .into_iter()
        .rev()
        .filter(|c| hardware.iter().any(|d| d.codec == *c) || software.contains(c))
        .map(Codec::mime)
        .collect();
    (decoders, video)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Map};

    const ALL: [Codec; 3] = [Codec::Avc, Codec::Hevc, Codec::Av1];

    fn tv(hw: &[&str], bench: Value) -> Value {
        let video: Map<String, Value> = hw.iter().map(|m| (m.to_string(), json!({}))).collect();
        json!({"decoders": ["video/avc", "video/hevc", "video/av01"], "hw": {"video": video}, "bench": bench})
    }

    #[test]
    fn names_and_mime_types() {
        assert_eq!(Codec::Av1.mime(), "video/av01");
        assert_eq!(Codec::from_mime("video/av01"), Some(Codec::Av1));
        assert_eq!(Codec::from_mime("video/av1"), None);
        for c in ALL {
            assert_eq!(Codec::from_name(c.name()), Some(c));
            assert_eq!(Codec::from_mime(c.mime()), Some(c));
        }
    }

    #[test]
    fn hardware_on_both_ends_takes_the_best_codec() {
        let w = tv(&["video/avc", "video/hevc", "video/av01"], Value::Null);
        assert_eq!(choose(&w, "", &ALL), Codec::Av1);
        // No AV1 encoder here (an RTX 30, a Radeon RX 6000): HEVC.
        assert_eq!(choose(&w, "", &[Codec::Avc, Codec::Hevc]), Codec::Hevc);
        // The receiver decodes AV1 only on its processor: not chosen by itself.
        let w = tv(&["video/avc", "video/hevc"], Value::Null);
        assert_eq!(choose(&w, "", &ALL), Codec::Hevc);
        assert_eq!(
            choose(&w, "av1", &ALL),
            Codec::Av1,
            "asked for, and decoded"
        );
    }

    #[test]
    fn the_bench_puts_a_slow_decoder_last() {
        // The MStar projector: AV1 15 ms, HEVC 9.3, H.264 12.5.
        let w = tv(
            &["video/avc", "video/hevc", "video/av01"],
            json!({"prefer": "video/hevc", "video/avc": {"ms": 12.5}, "video/hevc": {"ms": 9.3},
                "video/av01": {"ms": 15.0}}),
        );
        assert_eq!(
            ranked(&w, "", &ALL),
            vec![Codec::Hevc, Codec::Av1, Codec::Avc]
        );
        // Within a millisecond: the better codec.
        let w = tv(
            &["video/avc", "video/hevc", "video/av01"],
            json!({"video/avc": {"ms": 4.0}, "video/hevc": {"ms": 4.5}, "video/av01": {"ms": 4.9}}),
        );
        assert_eq!(choose(&w, "", &ALL), Codec::Av1);
        // A decoder that failed its bench is not taken.
        let w = tv(
            &["video/avc", "video/av01"],
            json!({"video/avc": {"ms": 4.0}, "video/av01": {"error": "no frames"}}),
        );
        assert_eq!(choose(&w, "", &ALL), Codec::Avc);
    }

    #[test]
    fn a_receiver_without_hardware_caps_gets_its_prefer() {
        let old =
            json!({"decoders": ["video/avc", "video/hevc"], "bench": {"prefer": "video/hevc"}});
        assert_eq!(choose(&old, "", &ALL), Codec::Hevc);
        assert_eq!(choose(&old, "", &[Codec::Avc]), Codec::Avc);
        assert_eq!(choose(&old, "av1", &ALL), Codec::Hevc, "not decoded there");
        assert_eq!(choose(&Value::Null, "", &ALL), Codec::Avc);
        assert_eq!(choose(&Value::Null, "hevc", &ALL), Codec::Avc);
    }

    #[test]
    fn a_choice_the_receiver_cannot_take_is_left() {
        let w = json!({"decoders": ["video/avc"], "hw": {"video": {"video/avc": {}}}});
        assert_eq!(choose(&w, "hevc", &ALL), Codec::Avc);
        assert_eq!(choose(&w, "avc", &ALL), Codec::Avc);
        let w = tv(&["video/avc", "video/hevc", "video/av01"], Value::Null);
        assert_eq!(choose(&w, "avc", &ALL), Codec::Avc);
        assert_eq!(
            choose(&w, "av1", &[Codec::Avc, Codec::Hevc]),
            Codec::Hevc,
            "no encoder"
        );
    }

    #[test]
    fn a_group_takes_what_every_receiver_takes() {
        let new = tv(&["video/avc", "video/hevc", "video/av01"], Value::Null);
        let no_av1 = tv(&["video/avc", "video/hevc"], Value::Null);
        let old = json!({"decoders": ["video/avc"]});
        assert_eq!(choose_common(&[&new, &new], "", &ALL), Codec::Av1);
        assert_eq!(choose_common(&[&new, &no_av1], "", &ALL), Codec::Hevc);
        assert_eq!(choose_common(&[&no_av1, &new], "", &ALL), Codec::Hevc);
        assert_eq!(choose_common(&[&new, &old], "", &ALL), Codec::Avc);
        assert_eq!(choose_common(&[], "", &ALL), Codec::Avc);
    }

    /// The ladder of a group's picture (ladder.rs): the codecs every TV takes, best first, H.264 last.
    #[test]
    fn a_group_ladders_down_what_every_receiver_takes() {
        let new = tv(&["video/avc", "video/hevc", "video/av01"], Value::Null);
        let no_av1 = tv(&["video/avc", "video/hevc"], Value::Null);
        let old = json!({"decoders": ["video/avc"]});
        assert_eq!(
            common_ranked(&[&new, &new], "", &ALL),
            [Codec::Av1, Codec::Hevc, Codec::Avc]
        );
        assert_eq!(
            common_ranked(&[&new, &no_av1], "", &ALL),
            [Codec::Hevc, Codec::Avc]
        );
        assert_eq!(common_ranked(&[&new, &old], "", &ALL), [Codec::Avc]);
        assert_eq!(common_ranked(&[], "", &ALL), [Codec::Avc]);
    }

    #[test]
    fn the_receiver_lists_hardware_apart() {
        let hw = [
            HwDecoder {
                codec: Codec::Av1,
                decoder: "D3D11VA NVIDIA GeForce RTX 4070 Ti".into(),
                max: (7680, 4320),
                ten_bit: true,
            },
            HwDecoder {
                codec: Codec::Avc,
                decoder: "D3D11VA NVIDIA GeForce RTX 4070 Ti".into(),
                max: (4096, 2304),
                ten_bit: false,
            },
        ];
        let (decoders, video) = receiver_caps(&hw, &[Codec::Avc, Codec::Hevc]);
        assert_eq!(decoders, ["video/avc", "video/hevc", "video/av01"]);
        assert_eq!(
            video.keys().collect::<Vec<_>>(),
            ["video/av01", "video/avc"]
        );
        assert_eq!(video["video/av01"].max.as_deref(), Some("7680x4320"));
        assert_eq!(video["video/av01"].p2160_60, Some(true));
        assert_eq!(video["video/av01"].ten_bit, Some(true));
        assert_eq!(video["video/avc"].low_latency, Some(true));
        let (decoders, video) = receiver_caps(&[], &[Codec::Avc]);
        assert_eq!(decoders, ["video/avc"]);
        assert!(video.is_empty());
    }
}
