//! The colour of a mirror's picture (PROTOCOL.md 4, `start.video.color`): SDR BT.709, or HDR (PQ or HLG in BT.2020,
//! 10 bits) only when the screen here is HDR, the codec is HEVC or AV1, the TV's decoder and this PC's encoder do the
//! codec in 10 bits and the TV's screen shows the transfer. Otherwise SDR, and when the screen here is HDR the sender
//! captures the system's SDR rendering of it (`tone_map`), never an HDR signal labelled SDR (a washed-out picture).
//! The same rule as luchd (luch_proto::color) and the Mac (StreamColor), held to luch-parity's spec/hdr.json.

use serde_json::{json, Value};

/// What this sender can do: `hdr` the transfers its screen is captured in, best first ("pq", "hlg"; empty for an SDR
/// screen, HDR off or not done here), `ten_bit` the codecs (MIME) its encoder does in 10 bits.
#[derive(Clone, Copy, Debug, Default)]
pub struct Sender<'a> {
    pub hdr: &'a [&'a str],
    pub ten_bit: &'a [&'a str],
}

impl Sender<'static> {
    /// An SDR screen: what Windows captures today (8-bit desktop formats only, dda.rs and wgc.rs).
    pub const SDR: Sender<'static> = Sender {
        hdr: &[],
        ten_bit: &[],
    };
}

/// The picture's colour as `start.video.color` and the bitstream's VUI say it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Color {
    pub primaries: &'static str,
    pub transfer: &'static str,
    pub matrix: &'static str,
    pub range: &'static str,
    pub bits: u8,
}

impl Color {
    pub const SDR: Color = Color {
        primaries: "bt709",
        transfer: "bt709",
        matrix: "bt709",
        range: "limited",
        bits: 8,
    };
    pub const PQ: Color = Color {
        primaries: "bt2020",
        transfer: "pq",
        matrix: "bt2020nc",
        range: "limited",
        bits: 10,
    };
    pub const HLG: Color = Color {
        transfer: "hlg",
        ..Color::PQ
    };

    /// The `color` block of `start.video`.
    pub fn json(&self) -> Value {
        json!({"primaries": self.primaries, "transfer": self.transfer, "matrix": self.matrix,
               "range": self.range, "bits": self.bits})
    }

    pub fn hdr(&self) -> bool {
        self.transfer != "bt709"
    }
}

/// The rule's answer: the colour, whether an HDR screen goes as its SDR rendering, and why (for the log).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Choice {
    pub color: Color,
    pub tone_map: bool,
    pub why: &'static str,
}

/// The HDR types the TV's screen shows (`hw.display.hdr`): a list of names; an older receiver's `true` is HDR10,
/// `false` or anything else none.
fn screen_types(welcome: &Value) -> Vec<&str> {
    match &welcome["hw"]["display"]["hdr"] {
        Value::Array(a) => a.iter().filter_map(Value::as_str).collect(),
        Value::Bool(true) => vec!["hdr10"],
        _ => Vec::new(),
    }
}

/// The TV's screen shows `transfer`: PQ with HDR10 or HDR10+ (whose base layer is HDR10), HLG with HLG. Dolby Vision
/// alone is not taken for PQ: a stream without its metadata is not one it promises to show.
fn shows(types: &[&str], transfer: &str) -> bool {
    match transfer {
        "pq" => types.iter().any(|t| *t == "hdr10" || *t == "hdr10plus"),
        "hlg" => types.contains(&"hlg"),
        _ => false,
    }
}

/// The colour a mirror in `codec` goes in to the receiver of `welcome` (spec/hdr.json).
pub fn choose(welcome: &Value, codec: &str, sender: &Sender) -> Choice {
    let sdr = |why| Choice {
        color: Color::SDR,
        tone_map: !sender.hdr.is_empty(),
        why,
    };
    if sender.hdr.is_empty() {
        return sdr("this screen is SDR");
    }
    if codec != "video/hevc" && codec != "video/av01" {
        return sdr("HDR goes in HEVC or AV1 only");
    }
    if welcome["hw"]["video"][codec]["10bit"] != Value::Bool(true) {
        return sdr("the TV's decoder does not say it decodes 10 bits of the codec");
    }
    if !sender.ten_bit.contains(&codec) {
        return sdr("this encoder does not do 10 bits of the codec");
    }
    let types = screen_types(welcome);
    match sender.hdr.iter().find(|t| shows(&types, t)) {
        Some(&"pq") => Choice {
            color: Color::PQ,
            tone_map: false,
            why: "HDR10 (PQ)",
        },
        Some(_) => Choice {
            color: Color::HLG,
            tone_map: false,
            why: "HLG",
        },
        None => sdr("the TV's screen shows none of this screen's HDR"),
    }
}

/// Puts the colour into a mirror's `start` (one with `video`), of a picture captured in SDR.
pub fn stamp(start: &mut Value, welcome: &Value) {
    stamp_as(start, welcome, &Sender::SDR)
}

/// `stamp` for what this sender does now (win/hdr.rs).
pub fn stamp_as(start: &mut Value, welcome: &Value, sender: &Sender) {
    let Some(codec) = start["video"]["codec"].as_str().map(String::from) else {
        return;
    };
    start["video"]["color"] = choose(welcome, &codec, sender).color.json();
}

/// A mirror's `start` (PROTOCOL.md 4) as every way here sends one, the first, one again in another codec, a
/// browser's: the streams, the colour for the receiver of `welcome` (`sender`), the heat badge when asked for
/// (`watch_device`). `video` None: sound only, no colour.
pub fn mirror_start(
    video: Option<&luch_proto::control::Video>,
    audio: Option<&Value>,
    welcome: &Value,
    watch_device: bool,
    sender: &Sender,
) -> Value {
    let mut start = luch_proto::control::start(video, audio);
    stamp_as(&mut start, welcome, sender);
    luch_proto::control::watch_device(&mut start, watch_device);
    start
}

#[cfg(test)]
mod tests {
    use super::*;

    const H: &str = "video/hevc";
    const A: &str = "video/av01";
    const V: &str = "video/avc";

    /// A welcome as spec/hdr.json builds them: `hdr` None leaves the key out, `ten` None leaves `10bit` out.
    fn w(hdr: Option<Value>, codec: &str, ten: Option<Value>) -> Value {
        let mut d = json!({"type": "tv", "current": "1920x1080@60"});
        if let Some(h) = hdr {
            d["hdr"] = h;
        }
        let mut v = json!({"max": "4096x2304", "1080p60": true, "2160p60": true});
        if let Some(t) = ten {
            v["10bit"] = t;
        }
        json!({"hw": {"display": d, "video": {codec: v}}})
    }

    fn l(types: &[&str]) -> Option<Value> {
        Some(json!(types))
    }

    const T: Option<Value> = Some(Value::Bool(true));

    /// The rows of luch-parity spec/hdr.json: id, codec, sender.hdr, sender.ten_bit, welcome, want, tone_map.
    #[allow(clippy::type_complexity)]
    fn rows() -> Vec<(
        &'static str,
        &'static str,
        Vec<&'static str>,
        Vec<&'static str>,
        Value,
        Color,
        bool,
    )> {
        let (sdr, pq, hlg) = (Color::SDR, Color::PQ, Color::HLG);
        vec![
            (
                "sdr-screen-hdr-tv",
                H,
                vec![],
                vec![H],
                w(l(&["hdr10", "hlg"]), H, T),
                sdr,
                false,
            ),
            (
                "sdr-screen-sdr-tv",
                H,
                vec![],
                vec![H],
                w(l(&[]), H, T),
                sdr,
                false,
            ),
            (
                "pq-screen-hdr10-tv",
                H,
                vec!["pq"],
                vec![H],
                w(l(&["hdr10"]), H, T),
                pq,
                false,
            ),
            (
                "horizon-20-pro-like",
                H,
                vec!["pq"],
                vec![H],
                w(l(&["hdr10", "hlg", "hdr10plus", "dolby_vision"]), H, T),
                pq,
                false,
            ),
            (
                "pq-screen-tv-without-hdr",
                H,
                vec!["pq"],
                vec![H],
                w(l(&[]), H, T),
                sdr,
                true,
            ),
            (
                "pq-screen-hlg-only-tv",
                H,
                vec!["pq"],
                vec![H],
                w(l(&["hlg"]), H, T),
                sdr,
                true,
            ),
            (
                "pq-and-hlg-screen-hlg-tv",
                H,
                vec!["pq", "hlg"],
                vec![H],
                w(l(&["hlg"]), H, T),
                hlg,
                false,
            ),
            (
                "sender-order-wins-pq",
                H,
                vec!["pq", "hlg"],
                vec![H],
                w(l(&["hlg", "hdr10"]), H, T),
                pq,
                false,
            ),
            (
                "sender-order-wins-hlg",
                H,
                vec!["hlg", "pq"],
                vec![H],
                w(l(&["hdr10", "hlg"]), H, T),
                hlg,
                false,
            ),
            (
                "hdr10plus-alone-takes-pq",
                H,
                vec!["pq"],
                vec![H],
                w(l(&["hdr10plus"]), H, T),
                pq,
                false,
            ),
            (
                "dolby-vision-alone-no-pq",
                H,
                vec!["pq"],
                vec![H],
                w(l(&["dolby_vision"]), H, T),
                sdr,
                true,
            ),
            (
                "android-number-only",
                H,
                vec!["pq"],
                vec![H],
                w(l(&["5"]), H, T),
                sdr,
                true,
            ),
            (
                "old-receiver-true-is-hdr10",
                H,
                vec!["pq"],
                vec![H],
                w(Some(json!(true)), H, T),
                pq,
                false,
            ),
            (
                "old-receiver-false",
                H,
                vec!["pq"],
                vec![H],
                w(Some(json!(false)), H, T),
                sdr,
                true,
            ),
            (
                "no-hdr-key",
                H,
                vec!["pq"],
                vec![H],
                w(None, H, T),
                sdr,
                true,
            ),
            (
                "hdr-not-a-list",
                H,
                vec!["pq"],
                vec![H],
                w(Some(json!("hdr10")), H, T),
                sdr,
                true,
            ),
            (
                "decoder-not-10bit",
                H,
                vec!["pq"],
                vec![H],
                w(l(&["hdr10"]), H, Some(json!(false))),
                sdr,
                true,
            ),
            (
                "decoder-says-nothing-of-10bit",
                H,
                vec!["pq"],
                vec![H],
                w(l(&["hdr10"]), H, None),
                sdr,
                true,
            ),
            (
                "decoder-10bit-as-a-string",
                H,
                vec!["pq"],
                vec![H],
                w(l(&["hdr10"]), H, Some(json!("true"))),
                sdr,
                true,
            ),
            (
                "no-decoder-for-the-codec",
                A,
                vec!["pq"],
                vec![H, A],
                w(l(&["hdr10"]), H, T),
                sdr,
                true,
            ),
            (
                "avc-stays-sdr",
                V,
                vec!["pq"],
                vec![H, V],
                w(l(&["hdr10"]), V, T),
                sdr,
                true,
            ),
            (
                "encoder-without-10bit",
                H,
                vec!["pq"],
                vec![],
                w(l(&["hdr10"]), H, T),
                sdr,
                true,
            ),
            (
                "encoder-10bit-other-codec",
                H,
                vec!["pq"],
                vec![A],
                w(l(&["hdr10"]), H, T),
                sdr,
                true,
            ),
            (
                "av1-10bit-pq",
                A,
                vec!["pq"],
                vec![A],
                w(l(&["hdr10"]), A, T),
                pq,
                false,
            ),
            ("no-hw-at-all", H, vec!["pq"], vec![H], json!({}), sdr, true),
            (
                "mixed-list-keeps-the-strings",
                H,
                vec!["pq"],
                vec![H],
                w(Some(json!(["hdr10", 5])), H, T),
                pq,
                false,
            ),
            (
                "hlg-via-av1",
                A,
                vec!["hlg"],
                vec![A],
                w(l(&["hlg"]), A, T),
                hlg,
                false,
            ),
        ]
    }

    #[test]
    fn every_row_of_the_parity_table() {
        let rows = rows();
        assert_eq!(rows.len(), 27, "as many rows as spec/hdr.json");
        for (id, codec, hdr, ten, welcome, want, tone_map) in rows {
            let c = choose(
                &welcome,
                codec,
                &Sender {
                    hdr: &hdr,
                    ten_bit: &ten,
                },
            );
            assert_eq!(c.color, want, "{id}: colour ({})", c.why);
            assert_eq!(c.tone_map, tone_map, "{id}: tone_map ({})", c.why);
        }
    }

    #[test]
    fn the_blocks_are_the_spec_s() {
        assert_eq!(
            Color::SDR.json(),
            json!({"primaries": "bt709", "transfer": "bt709", "matrix": "bt709", "range": "limited", "bits": 8})
        );
        assert_eq!(
            Color::PQ.json(),
            json!({"primaries": "bt2020", "transfer": "pq", "matrix": "bt2020nc", "range": "limited", "bits": 10})
        );
        assert_eq!(
            Color::HLG.json(),
            json!({"primaries": "bt2020", "transfer": "hlg", "matrix": "bt2020nc", "range": "limited", "bits": 10})
        );
    }

    #[test]
    fn a_mirror_start_gets_sdr_and_a_sound_only_start_nothing() {
        let welcome = w(l(&["hdr10"]), H, T);
        let mut start =
            json!({"t": "start", "mode": "mirror", "video": {"codec": H, "width": 1920}});
        stamp(&mut start, &welcome);
        assert_eq!(start["video"]["color"], Color::SDR.json());
        let mut sound = json!({"t": "start", "mode": "audio"});
        stamp(&mut sound, &welcome);
        assert!(sound.get("video").is_none());
    }

    /// Every mirror start (the first, one again in another codec, a browser's) is made here: the colour is in it,
    /// the heat badge only when asked for; a sound-only start has neither colour nor video.
    #[test]
    fn a_mirror_start_made_for_any_way_carries_the_colour() {
        let welcome = w(l(&["hdr10"]), H, T);
        let video = luch_proto::control::Video {
            codec: H,
            width: 3840,
            height: 2160,
            fps: 60,
        };
        let audio = json!({"codec": "audio/opus"});
        let s = mirror_start(Some(&video), Some(&audio), &welcome, true, &Sender::SDR);
        assert_eq!(s["t"], "start");
        assert_eq!(s["video"]["codec"], H);
        assert_eq!(s["video"]["color"], Color::SDR.json());
        assert_eq!(s["audio"], audio);
        assert_eq!(s["watch_device"], true);
        // What protocol/schema/start.json takes, the colour included (luch-proto's copy).
        luch_proto::schema::assert_valid("start", &s);
        let plain = mirror_start(Some(&video), None, &Value::Null, false, &Sender::SDR);
        assert_eq!(
            plain["video"]["color"],
            Color::SDR.json(),
            "a browser's welcome says nothing of HDR"
        );
        assert!(plain.get("watch_device").is_none());
        let sound = mirror_start(None, Some(&audio), &welcome, false, &Sender::SDR);
        assert!(sound.get("video").is_none());
    }

    /// A group member's start (sync::member_start) stamped as group.rs stamps it validates, colour and group alike.
    #[test]
    fn a_stamped_member_start_validates() {
        let video = luch_proto::control::Video {
            codec: H,
            width: 1920,
            height: 1080,
            fps: 60,
        };
        let mut s = crate::sync::member_start(
            Some(&video),
            None,
            crate::sync::Role::Video,
            ("g", 1, crate::sync::Mode::Interactive),
            false,
        );
        stamp(&mut s, &w(l(&["hdr10"]), H, T));
        assert_eq!(s["video"]["color"], Color::SDR.json());
        luch_proto::schema::assert_valid("start", &s);
    }
}
