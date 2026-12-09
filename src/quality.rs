//! Quality presets and the bitrate, as the Mac app's QualityPreset and its Bitrate menu: a preset names the height of
//! the picture sent (the TV's own aspect, never more than its screen), the bitrate is automatic (it grows with the
//! size, `kbps_for`) or a fixed number. `--size WxH` beats the preset.

use crate::codec::Codec;
use crate::settings::LowLatency;
use luch_proto::msg::{size_of, Message, VideoDecoder, Welcome};
use luch_proto::session::{self, kbps_for, parse_size};
use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Preset {
    /// The TV's own screen (`quality::screen`: `hw.display.current`, or `output` when taken), at most 4K.
    Auto,
    Low,
    Balanced,
    High,
    Max,
}

pub const PRESETS: [Preset; 5] = [
    Preset::Auto,
    Preset::Low,
    Preset::Balanced,
    Preset::High,
    Preset::Max,
];

/// The bitrates offered in the menu, kbit/s; 0 is automatic.
pub const BITRATES: [u32; 6] = [0, 10_000, 20_000, 30_000, 50_000, 80_000];

impl Preset {
    pub fn height(self) -> u32 {
        match self {
            Preset::Auto | Preset::Balanced => 1080,
            Preset::Low => 720,
            Preset::High => 1440,
            Preset::Max => 2160,
        }
    }

    /// The name kept in the settings and taken by `--quality`, as the Mac's.
    pub fn short(self) -> &'static str {
        match self {
            Preset::Auto => "auto",
            Preset::Low => "720p",
            Preset::Balanced => "1080p",
            Preset::High => "2k",
            Preset::Max => "4k",
        }
    }

    /// "low", "balanced", "high", "max", "auto" and the plain resolution names.
    pub fn parse(text: &str) -> Option<Preset> {
        let k = text.trim().to_lowercase();
        Some(match k.as_str() {
            "auto" => Preset::Auto,
            "low" | "720p" | "720" => Preset::Low,
            "balanced" | "1080p" | "1080" => Preset::Balanced,
            "high" | "2k" | "1440p" | "1440" => Preset::High,
            "max" | "4k" | "2160p" | "2160" => Preset::Max,
            _ => return None,
        })
    }

    /// The frame size for a TV from its welcome, for a picture in `codec` (a MIME type) at `fps`: the preset's height
    /// in the aspect of the TV's screen (`screen`, taken landscape as the Mac does; 16:9 when it says none), never
    /// more than that screen nor its decoder's `max`, even sizes for 4:2:0. Auto is the screen itself, at most 4K.
    /// `own`: this PC's screen (the capture's size), which the TV's `output` is never taken beyond.
    pub fn size(
        self,
        welcome: &Value,
        codec: &str,
        fps: u32,
        own: Option<(u32, u32)>,
    ) -> (u32, u32) {
        self.sized(welcome, codec, screen(welcome, codec, fps, own))
    }

    /// `size` for a TV's screen as given (`screen`, or `current` alone).
    fn sized(self, welcome: &Value, codec: &str, screen: Option<(u32, u32)>) -> (u32, u32) {
        let max = decoder_max(welcome, codec);
        let max = max.as_deref();
        let Some((sw, sh)) = screen else {
            return match self {
                Preset::Auto => session::session_size(Some("auto"), max),
                p => {
                    let h = p.height();
                    session::session_size(Some(&format!("{}x{h}", h * 16 / 9)), max)
                }
            };
        };
        let h = match self {
            Preset::Auto => sh.min(2160),
            p => p.height().min(sh),
        };
        let w = ((h as u64 * sw as u64) / sh.max(1) as u64) as u32;
        let (mw, mh) = max.and_then(parse_size).unwrap_or((8192, 8192));
        ((w.min(mw)) & !1, (h.min(mh)) & !1)
    }
}

/// What a show's picture is sized by: the person's `--size`, else the quality preset, at the show's rate; this PC's
/// screen (`own`, the capture's size: the TV's `output` is never taken beyond it); the window's size when one is
/// shown alone.
#[derive(Debug, Clone, Copy)]
pub struct Ask<'a> {
    pub size: Option<&'a str>,
    pub quality: Option<Preset>,
    pub fps: u32,
    pub own: Option<(u32, u32)>,
    pub window: Option<(u32, u32)>,
}

/// The picture's size for one rung of the encoder ladder (ladder.rs), for the TVs that show it (`welcomes`: one, or
/// a group's): each TV's size for the rung's `codec` (its own decoder's max and flags), the smallest of them. A rung
/// of another codec than the first is sized again for that codec. Microsoft's software H.264 encoder (`software`)
/// gets no raise to the TV's `output` and never more than 1080p (`software_cap`): 4K at 60 frames is beyond a
/// processor.
pub fn picture(welcomes: &[&Value], ask: &Ask, codec: Codec, software: bool) -> (u32, u32) {
    let mime = codec.mime();
    let one = |wel: &Value| match (ask.size, ask.quality) {
        (None, Some(q)) if software => q.sized(wel, mime, current(wel)),
        (None, Some(q)) => q.size(wel, mime, ask.fps, ask.own),
        (size, _) => session::session_size(size, decoder_max(wel, mime).as_deref()),
    };
    let size = welcomes
        .iter()
        .map(|w| one(w))
        .min_by_key(|(w, h)| u64::from(*w) * u64::from(*h))
        .unwrap_or((1920, 1080));
    let size = if software { software_cap(size) } else { size };
    match ask.window {
        Some(window) => fit_window(window, size),
        None => size,
    }
}

/// The most the processor's H.264 encoder is asked for: the size within 1920x1080 (either way round), its shape
/// kept, even sides.
pub fn software_cap(size: (u32, u32)) -> (u32, u32) {
    let fitted = fit_box(long_first(size), (1920, 1080));
    if size.0 >= size.1 {
        fitted
    } else {
        (fitted.1, fitted.0)
    }
}

/// The settings a show of one size (a group's, a web page's, another make of TV's: `s`, what it started with) gives a
/// rung of its ladder: in the rung's `codec`, and for Microsoft's software H.264 encoder (`software`) never more than
/// 1080p (`software_cap`), as a mirror's rung gets (`picture`), at the start and when it takes over mid-show; an
/// automatic rate (the size's own, `kbps`) follows the smaller picture, one chosen stays.
pub fn rung_settings(s: &LowLatency, codec: Codec, software: bool) -> LowLatency {
    let (width, height) = if software {
        software_cap((s.width, s.height))
    } else {
        (s.width, s.height)
    };
    let kbps = if (width, height) != (s.width, s.height) && s.kbps == kbps_for(s.width, s.height) {
        kbps_for(width, height)
    } else {
        s.kbps
    };
    LowLatency {
        width,
        height,
        kbps,
        codec,
        ..*s
    }
}

/// The TV's screen as its welcome says it, the long side first: `hw.display.current`, or the mode its panel really
/// shows (`hw.display.output`, PROTOCOL.md 5) when the rule below takes it (a TV that draws its menus at 1920x1080 on
/// a 3840x2160 panel shows a video plane in 4K). None without `current`: `output` alone is not taken.
///
/// The rule, the same in luchd (display::screen_size) and the Mac (ReceiverCaps.screenSize): sides compared long
/// side first; `output` of the same shape as `current` within a percent; fitted (its shape kept) into 3840x2160, the
/// size `2160p60` and `2160p30` vouch for, and into this PC's own screen (`own`, never more pixels than it has);
/// then bigger than `current` on both sides; at most 60 frames; and the decoder for `codec` says it takes that size
/// at `fps` (`decodes`). Otherwise `current`.
pub fn screen(
    welcome: &Value,
    codec: &str,
    fps: u32,
    own: Option<(u32, u32)>,
) -> Option<(u32, u32)> {
    let w = Welcome::read(welcome);
    let current = current_of(&w)?;
    let (cl, cs) = current;
    let output = w
        .display()
        .output
        .as_deref()
        .and_then(size_of)
        .map(long_first)
        // The same shape within a percent: a mode of another shape would put bars into the picture.
        .filter(|&(ol, os)| {
            let (a, b) = (u64::from(ol) * u64::from(cs), u64::from(os) * u64::from(cl));
            a.abs_diff(b) * 100 <= a
        })
        .map(|o| {
            let (bl, bs) = own.map(long_first).unwrap_or(UHD);
            fit_box(o, (bl.min(UHD.0), bs.min(UHD.1)))
        })
        .filter(|&(tl, ts)| tl > cl && ts > cs)
        .filter(|_| fps <= 60)
        .filter(|&t| decodes(w.video_decoder(codec), t, fps));
    Some(output.unwrap_or(current))
}

/// The biggest picture `2160p60` and `2160p30` say a decoder takes (Android asks areSizeAndRateSupported for it).
const UHD: (u32, u32) = (3840, 2160);

/// The TV's `hw.display.current`, the long side first.
fn current(welcome: &Value) -> Option<(u32, u32)> {
    current_of(&Welcome::read(welcome))
}

fn current_of(w: &Welcome) -> Option<(u32, u32)> {
    w.display()
        .current
        .as_deref()
        .and_then(size_of)
        .map(long_first)
}

/// Whether a TV's hardware decoder (`hw.video[codec]`) says it takes `size` (long side first) at `fps`: within its
/// `max` either way round, and above 1080p its `2160p60` (or `2160p30` up to 30 frames) is true, up to it its
/// `1080p60` above 30 frames. A decoder that does not say (no `max`) is not taken to.
fn decodes(decoder: Option<&VideoDecoder>, (long, short): (u32, u32), fps: u32) -> bool {
    let Some(decoder) = decoder else {
        return false;
    };
    let fits = decoder
        .max
        .as_deref()
        .and_then(size_of)
        .map(long_first)
        .is_some_and(|(ml, ms)| ml >= long && ms >= short);
    let rate = match (u64::from(long) * u64::from(short) > 1920 * 1088, fps > 30) {
        (true, true) => decoder.p2160_60,
        (true, false) => decoder.p2160_30,
        (false, true) => decoder.p1080_60,
        (false, false) => return fits,
    };
    fits && rate == Some(true)
}

/// The biggest picture the TV's decoder for `codec` takes: its own `hw.video[codec].max`, else the welcome's `max`,
/// which is the H.264 decoder's (PROTOCOL.md 3) and says nothing of HEVC's or AV1's.
pub fn decoder_max(welcome: &Value, codec: &str) -> Option<String> {
    let w = Welcome::read(welcome);
    w.video_decoder(codec).and_then(|d| d.max.clone()).or(w.max)
}

/// The long side first.
fn long_first((w, h): (u32, u32)) -> (u32, u32) {
    (w.max(h), w.min(h))
}

/// `size` (long side first) within `bound` (long side first), its shape kept, never made bigger; even sides.
fn fit_box((l, s): (u32, u32), (bl, bs): (u32, u32)) -> (u32, u32) {
    let (l64, s64, bl64, bs64) = (u64::from(l), u64::from(s), u64::from(bl), u64::from(bs));
    let (l, s) = if l <= bl && s <= bs {
        (l, s)
    } else if l64 * bs64 >= s64 * bl64 {
        (bl, (s64 * bl64 / l64) as u32)
    } else {
        ((l64 * bs64 / s64) as u32, bs)
    };
    (l & !1, s & !1)
}

/// `--bitrate`: kbit/s, or with an M (`20M`, `20Mbps`) Mbit/s; `auto` or 0 for the size's own.
pub fn parse_bitrate(text: &str) -> Option<u32> {
    let t = text.trim().to_lowercase();
    if t == "auto" {
        return Some(0);
    }
    let (num, mega) = match t.trim_end_matches("bps").trim_end_matches("bit/s") {
        n if n.ends_with('m') => (n.trim_end_matches('m').to_string(), true),
        n if n.ends_with('k') => (n.trim_end_matches('k').to_string(), false),
        n => (n.to_string(), false),
    };
    let n: f64 = num.trim().parse().ok().filter(|n: &f64| *n >= 0.0)?;
    let kbps = if mega { n * 1000.0 } else { n } as u32;
    // 0 is automatic; otherwise what encoders and Wi-Fi make sense of.
    (kbps == 0 || (1_000..=200_000).contains(&kbps)).then_some(kbps)
}

/// The bitrate of a session: the one chosen, else the size's own.
pub fn kbps(chosen: u32, size: (u32, u32)) -> u32 {
    if chosen > 0 {
        chosen
    } else {
        kbps_for(size.0, size.1)
    }
}

/// A window shown alone (`--window`): sent at its own size, or scaled down to fit `limit` (the TV's size for the
/// quality chosen) with its aspect kept; even sides for 4:2:0, at least 64 each for the encoders. The receiver fits
/// the picture onto its screen, so a small window is not blown up here.
pub fn fit_window(window: (u32, u32), limit: (u32, u32)) -> (u32, u32) {
    let (ww, wh) = (window.0.max(1) as f64, window.1.max(1) as f64);
    let k = (limit.0 as f64 / ww).min(limit.1 as f64 / wh).min(1.0);
    let even = |v: f64| ((v.round() as u32) & !1).max(64);
    (even(ww * k), even(wh * k))
}

/// Where a picture of size `input` goes inside `output` with its aspect kept, centred: left, top, width, height.
pub fn fit_rect(input: (u32, u32), output: (u32, u32)) -> (u32, u32, u32, u32) {
    let (iw, ih) = (input.0.max(1) as u64, input.1.max(1) as u64);
    let (ow, oh) = (output.0 as u64, output.1 as u64);
    // The side that limits fills the frame; the other is scaled the same.
    let (w, h) = if ow * ih <= oh * iw {
        (ow, (ow * ih / iw).min(oh))
    } else {
        ((oh * iw / ih).min(ow), oh)
    };
    (
        ((ow - w) / 2) as u32,
        ((oh - h) / 2) as u32,
        w as u32,
        h as u32,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_window_keeps_its_size_and_aspect() {
        // small enough: its own size, made even
        assert_eq!(fit_window((801, 601), (1920, 1080)), (800, 600));
        // too big: scaled down to the limit, the aspect kept
        assert_eq!(fit_window((2560, 1400), (1920, 1080)), (1920, 1050));
        assert_eq!(fit_window((1000, 3000), (1920, 1080)), (360, 1080));
        // never below what encoders take
        assert_eq!(fit_window((20, 10), (1920, 1080)), (64, 64));
    }

    #[test]
    fn a_resized_window_is_fitted_into_the_frame() {
        assert_eq!(fit_rect((800, 600), (800, 600)), (0, 0, 800, 600));
        // wider now: bars above and below
        assert_eq!(fit_rect((1600, 600), (800, 600)), (0, 150, 800, 300));
        // taller now: bars left and right
        assert_eq!(fit_rect((400, 600), (800, 600)), (200, 0, 400, 600));
        // smaller with the same aspect: scaled up to fill it
        assert_eq!(fit_rect((400, 300), (800, 600)), (0, 0, 800, 600));
    }

    #[test]
    fn presets_by_name() {
        for p in PRESETS {
            assert_eq!(Preset::parse(p.short()), Some(p));
        }
        assert_eq!(Preset::parse("Balanced"), Some(Preset::Balanced));
        assert_eq!(Preset::parse("1440p"), Some(Preset::High));
        assert_eq!(Preset::parse("2160p"), Some(Preset::Max));
        assert_eq!(Preset::parse("8k"), None);
    }

    const AVC: &str = "video/avc";

    fn tv(current: &str, max: &str) -> Value {
        serde_json::json!({"max": max, "hw": {"display": {"current": current}}})
    }

    #[test]
    fn the_size_follows_the_tv() {
        let uhd = tv("3840x2160@60", "4096x2304");
        assert_eq!(Preset::Low.size(&uhd, AVC, 60, None), (1280, 720));
        assert_eq!(Preset::Balanced.size(&uhd, AVC, 60, None), (1920, 1080));
        assert_eq!(Preset::High.size(&uhd, AVC, 60, None), (2560, 1440));
        assert_eq!(Preset::Max.size(&uhd, AVC, 60, None), (3840, 2160));
        assert_eq!(Preset::Auto.size(&uhd, AVC, 60, None), (3840, 2160));
        // a 1080p projector gets no more than its screen
        assert_eq!(
            Preset::Max.size(&tv("1920x1080@60", "4096x2160"), AVC, 60, None),
            (1920, 1080)
        );
        assert_eq!(
            Preset::Auto.size(&tv("1920x1080@60", "4096x2160"), AVC, 60, None),
            (1920, 1080)
        );
        // a phone (its decoder's max is square and huge): its screen's aspect, held either way
        let phone = tv("1080x2404@120", "7680x7680");
        assert_eq!(Preset::Low.size(&phone, AVC, 60, None), (1602, 720));
        assert_eq!(Preset::Auto.size(&phone, AVC, 60, None), (2404, 1080));
        // the decoder's max holds
        assert_eq!(
            Preset::Max.size(&tv("3840x2160@60", "1920x1088"), AVC, 60, None),
            (1920, 1088)
        );
        // a TV that says nothing of its screen: 16:9 within its max, and Auto its max as `--size auto`
        let old = serde_json::json!({"max": "3840x2160"});
        assert_eq!(Preset::High.size(&old, AVC, 60, None), (2560, 1440));
        assert_eq!(Preset::Auto.size(&old, AVC, 60, None), (3840, 2160));
        assert_eq!(
            Preset::Balanced.size(&Value::Null, AVC, 60, None),
            (1920, 1080)
        );
    }

    /// A Horizon 20 Pro: menus at 1920x1080 on a 3840x2160 panel (PROTOCOL.md 5, `output`).
    fn horizon(hevc: Value) -> Value {
        serde_json::json!({"max": "3840x2160", "hw": {"display": {"type": "tv", "current": "1920x1080@60",
            "output": "3840x2160@60", "modes": ["3840x2160@60"]}, "video": {"video/hevc": hevc}}})
    }

    #[test]
    fn a_tv_showing_4k_gets_4k_when_its_decoder_takes_it() {
        const HEVC: &str = "video/hevc";
        let both = horizon(
            serde_json::json!({"max": "4096x2304", "1080p60": true, "2160p30": true, "2160p60": true}),
        );
        assert_eq!(screen(&both, HEVC, 60, None), Some((3840, 2160)));
        assert_eq!(Preset::Auto.size(&both, HEVC, 60, None), (3840, 2160));
        assert_eq!(Preset::Max.size(&both, HEVC, 60, None), (3840, 2160));
        assert_eq!(Preset::Balanced.size(&both, HEVC, 60, None), (1920, 1080));
        // 4K only at 30: the picture keeps its 60 frames at the menus' size.
        let slow =
            horizon(serde_json::json!({"max": "4096x2304", "2160p30": true, "2160p60": false}));
        assert_eq!(Preset::Auto.size(&slow, HEVC, 60, None), (1920, 1080));
        assert_eq!(Preset::Auto.size(&slow, HEVC, 30, None), (3840, 2160));
        // No hardware decoder known for the codec, or one that stops at 1080p: nothing says 4K plays.
        assert_eq!(Preset::Auto.size(&both, AVC, 60, None), (1920, 1080));
        let small =
            horizon(serde_json::json!({"max": "1920x1080", "1080p60": true, "2160p60": true}));
        assert_eq!(Preset::Auto.size(&small, HEVC, 60, None), (1920, 1080));
        // An older receiver: no output, its current as before.
        let old = serde_json::json!({"hw": {"display": {"current": "1920x1080@60"},
            "video": {"video/hevc": {"max": "4096x2304", "2160p60": true}}}});
        assert_eq!(screen(&old, HEVC, 60, None), Some((1920, 1080)));
        // Another shape than current: current.
        let odd = serde_json::json!({"hw": {"display": {"current": "1920x1080@60", "output": "4096x2160@60"},
            "video": {"video/hevc": {"max": "4096x2304", "2160p60": true}}}});
        assert_eq!(screen(&odd, HEVC, 60, None), Some((1920, 1080)));
        // A phone held upright that draws below its panel: the panel, long side first.
        let phone = serde_json::json!({"hw": {"display": {"type": "phone", "current": "1008x2244@120",
            "output": "1344x2992@120"}, "video": {"video/hevc": {"max": "4096x4096", "2160p60": true}}}});
        assert_eq!(screen(&phone, HEVC, 60, None), Some((2992, 1344)));
        // The welcome's `max` is the H.264 decoder's: a TV whose H.264 stops at 1080p while HEVC takes 4K still gets
        // 4K in HEVC, and its H.264 picture stays within H.264's own limit.
        let mut avc_small = horizon(
            serde_json::json!({"max": "4096x2304", "1080p60": true, "2160p30": true, "2160p60": true}),
        );
        avc_small["max"] = serde_json::json!("1920x1088");
        avc_small["hw"]["video"][AVC] = serde_json::json!({"max": "1920x1088", "1080p60": true});
        assert_eq!(Preset::Auto.size(&avc_small, HEVC, 60, None), (3840, 2160));
        assert_eq!(Preset::Max.size(&avc_small, AVC, 60, None), (1920, 1080));
        assert_eq!(decoder_max(&avc_small, HEVC).as_deref(), Some("4096x2304"));
        assert_eq!(
            decoder_max(&avc_small, "video/av01").as_deref(),
            Some("1920x1088")
        );
    }

    /// A welcome with `current`, `output` (when given) and one decoder for `codec`.
    fn shown(current: &str, output: Option<&str>, codec: &str, decoder: Value) -> Value {
        let mut w = serde_json::json!({"hw": {"display": {"type": "tv", "current": current},
            "video": {codec: decoder}}});
        if let Some(o) = output {
            w["hw"]["display"]["output"] = serde_json::json!(o);
        }
        w
    }

    const HEVC: &str = "video/hevc";

    fn uhd_decoder() -> Value {
        serde_json::json!({"max": "4096x2304", "1080p60": true, "2160p30": true, "2160p60": true})
    }

    #[test]
    fn output_is_taken_by_one_rule() {
        let at = |current: &str, output: &str, decoder: Value, fps: u32| {
            screen(
                &shown(current, Some(output), HEVC, decoder),
                HEVC,
                fps,
                None,
            )
        };
        // Up to 1080p the rate's flag is 1080p60 (more than 30 frames); at 30 or less the max alone.
        let hd = serde_json::json!({"max": "1920x1080", "1080p60": true});
        assert_eq!(
            at("1280x720@60", "1920x1080@60", hd.clone(), 60),
            Some((1920, 1080))
        );
        let no60 = serde_json::json!({"max": "1920x1080", "1080p60": false});
        assert_eq!(
            at("1280x720@60", "1920x1080@60", no60.clone(), 60),
            Some((1280, 720))
        );
        assert_eq!(
            at("1280x720@60", "1920x1080@60", no60.clone(), 30),
            Some((1920, 1080))
        );
        assert_eq!(
            at("1280x720@60", "1920x1080@60", no60, 31),
            Some((1280, 720))
        );
        // 30 frames is 2160p30's, 31 is 2160p60's.
        let only30 = serde_json::json!({"max": "3840x2160", "2160p30": true});
        assert_eq!(
            at("1920x1080@60", "3840x2160@60", only30.clone(), 30),
            Some((3840, 2160))
        );
        assert_eq!(
            at("1920x1080@60", "3840x2160@60", only30, 31),
            Some((1920, 1080))
        );
        // More than 60 frames: no flag says so.
        assert_eq!(
            at("1920x1080@60", "3840x2160@60", uhd_decoder(), 60),
            Some((3840, 2160))
        );
        assert_eq!(
            at("1920x1080@60", "3840x2160@60", uhd_decoder(), 61),
            Some((1920, 1080))
        );
        // A decoder's max is for either way round.
        let upright = serde_json::json!({"max": "2160x4096", "2160p60": true});
        assert_eq!(
            at("1920x1080@60", "3840x2160@60", upright, 60),
            Some((3840, 2160))
        );
        // Flags without a max: the decoder did not say it takes the size.
        let no_max = serde_json::json!({"1080p60": true, "2160p30": true, "2160p60": true});
        assert_eq!(
            at("1920x1080@60", "3840x2160@60", no_max, 60),
            Some((1920, 1080))
        );
        // The same shape within a percent: 3803x2160 is 0.97% off 16:9 (and made even), 3801x2160 1.03%.
        assert_eq!(
            at("1920x1080@60", "3803x2160@60", uhd_decoder(), 60),
            Some((3802, 2160))
        );
        assert_eq!(
            at("1920x1080@60", "3801x2160@60", uhd_decoder(), 60),
            Some((1920, 1080))
        );
        // Bigger on one side only, or smaller than current: current.
        assert_eq!(
            at("1920x1080@60", "3840x1080@60", uhd_decoder(), 60),
            Some((1920, 1080))
        );
        assert_eq!(
            at("1920x1080@60", "1280x720@60", uhd_decoder(), 60),
            Some((1920, 1080))
        );
        // Beyond UHD (2160p60 vouches for 3840x2160 only): UHD in the panel's shape.
        assert_eq!(
            at(
                "1920x1080@60",
                "7680x4320@60",
                serde_json::json!({"max": "8192x8192", "2160p60": true}),
                60
            ),
            Some((3840, 2160))
        );
        assert_eq!(
            at(
                "2560x1440@60",
                "5120x2880@60",
                serde_json::json!({"max": "8192x8192", "2160p60": true}),
                60
            ),
            Some((3840, 2160))
        );
        // A cinema panel is wider: 4096x2160 is fitted to 3840 wide, in the shape of a 2048x1080 current.
        assert_eq!(
            at("2048x1080@60", "4096x2160@60", uhd_decoder(), 60),
            Some((3840, 2024))
        );
        // `X`, no rate: the same mode.
        assert_eq!(
            at("1920X1080", "3840X2160", uhd_decoder(), 60),
            Some((3840, 2160))
        );
        // No current: nothing to compare with, output is not taken.
        let no_current = serde_json::json!({"hw": {"display": {"output": "3840x2160@60"},
            "video": {HEVC: uhd_decoder()}}});
        assert_eq!(screen(&no_current, HEVC, 60, None), None);
        // Never more pixels than this PC's own screen: a 2560x1440 monitor sends 1440p; a 1080p one nothing more.
        let horizon = shown("1920x1080@60", Some("3840x2160@60"), HEVC, uhd_decoder());
        assert_eq!(
            screen(&horizon, HEVC, 60, Some((2560, 1440))),
            Some((2560, 1440))
        );
        assert_eq!(
            screen(&horizon, HEVC, 60, Some((1440, 2560))),
            Some((2560, 1440))
        );
        assert_eq!(
            screen(&horizon, HEVC, 60, Some((1920, 1200))),
            Some((1920, 1080))
        );
        assert_eq!(
            Preset::Auto.size(&horizon, HEVC, 60, Some((2560, 1440))),
            (2560, 1440)
        );
    }

    #[test]
    fn each_rung_of_the_ladder_is_sized_for_its_own_codec() {
        // H.264 stops at 1080p, HEVC takes 4K: the HEVC rung is 4K, the H.264 rungs (when HEVC's encoder refuses)
        // within H.264's decoder.
        let mut w = horizon(uhd_decoder());
        w["max"] = serde_json::json!("1920x1088");
        w["hw"]["video"][AVC] = serde_json::json!({"max": "1920x1088", "1080p60": true});
        let ask = Ask {
            size: None,
            quality: Some(Preset::Auto),
            fps: 60,
            own: Some((3840, 2160)),
            window: None,
        };
        assert_eq!(picture(&[&w], &ask, Codec::Hevc, false), (3840, 2160));
        assert_eq!(picture(&[&w], &ask, Codec::Avc, false), (1920, 1080));
        // H.264 that takes 4K too: the GPU's H.264 is raised, the processor's never is, nor above 1080p.
        w["hw"]["video"][AVC] = uhd_decoder();
        w["max"] = serde_json::json!("4096x2304");
        assert_eq!(picture(&[&w], &ask, Codec::Avc, false), (3840, 2160));
        assert_eq!(picture(&[&w], &ask, Codec::Avc, true), (1920, 1080));
        // A TV drawing at 4K itself: the processor's H.264 at 1080p, not 4K60.
        let native = shown("3840x2160@60", None, AVC, uhd_decoder());
        assert_eq!(picture(&[&native], &ask, Codec::Avc, true), (1920, 1080));
        // Below 1080p: its current, not the raise.
        let small = shown("1280x720@60", Some("1920x1080@60"), AVC, uhd_decoder());
        assert_eq!(picture(&[&small], &ask, Codec::Avc, false), (1920, 1080));
        assert_eq!(picture(&[&small], &ask, Codec::Avc, true), (1280, 720));
        // `--size` too: the processor's never above 1080p.
        let sized = Ask {
            size: Some("3840x2160"),
            ..ask
        };
        assert_eq!(picture(&[&native], &sized, Codec::Avc, false), (3840, 2160));
        assert_eq!(picture(&[&native], &sized, Codec::Avc, true), (1920, 1080));
        // A window shown alone: its own size within that.
        let window = Ask {
            window: Some((1000, 800)),
            ..ask
        };
        assert_eq!(picture(&[&native], &window, Codec::Avc, false), (1000, 800));
    }

    #[test]
    fn a_group_is_sized_for_the_smallest_of_its_tvs() {
        let horizon4k = horizon(uhd_decoder());
        let hd = shown(
            "1920x1080@60",
            Some("3840x2160@60"),
            HEVC,
            serde_json::json!({"max": "1920x1080",
            "1080p60": true}),
        );
        let ask = Ask {
            size: None,
            quality: Some(Preset::Auto),
            fps: 60,
            own: None,
            window: None,
        };
        assert_eq!(
            picture(&[&horizon4k], &ask, Codec::Hevc, false),
            (3840, 2160)
        );
        assert_eq!(
            picture(&[&horizon4k, &hd], &ask, Codec::Hevc, false),
            (1920, 1080)
        );
    }

    #[test]
    fn the_processors_encoder_gets_at_most_1080p() {
        assert_eq!(software_cap((3840, 2160)), (1920, 1080));
        assert_eq!(software_cap((2160, 3840)), (1080, 1920));
        assert_eq!(software_cap((2992, 1344)), (1920, 862));
        assert_eq!(software_cap((1280, 720)), (1280, 720));
    }

    /// A show of one size (a group's, a web page's, another make of TV's) gives each rung of its ladder the show's
    /// settings in the rung's codec, but the processor's encoder no more than 1080p, as a mirror does (`picture`): at
    /// the start and when it takes over mid-show. An automatic rate follows the smaller picture; one chosen stays.
    #[test]
    fn a_show_of_one_size_gives_the_processors_encoder_at_most_1080p_too() {
        let uhd = LowLatency::new(3840, 2160, 60, Codec::Avc);
        let hw = rung_settings(&uhd, Codec::Hevc, false);
        assert_eq!(
            (hw.width, hw.height, hw.codec, hw.kbps),
            (3840, 2160, Codec::Hevc, uhd.kbps)
        );
        let sw = rung_settings(&uhd, Codec::Avc, true);
        assert_eq!(
            (sw.width, sw.height, sw.fps, sw.codec),
            (1920, 1080, 60, Codec::Avc)
        );
        assert_eq!(
            sw.kbps,
            kbps_for(1920, 1080),
            "the automatic rate of the smaller picture"
        );
        let chosen = LowLatency {
            kbps: 50_000,
            ..uhd
        };
        assert_eq!(
            rung_settings(&chosen, Codec::Avc, true).kbps,
            50_000,
            "a rate chosen stays"
        );
        let portrait = rung_settings(
            &LowLatency::new(2160, 3840, 60, Codec::Avc),
            Codec::Avc,
            true,
        );
        assert_eq!((portrait.width, portrait.height), (1080, 1920));
        let baseline = LowLatency {
            baseline: true,
            ..LowLatency::new(1280, 720, 30, Codec::Avc)
        };
        assert_eq!(
            rung_settings(&baseline, Codec::Avc, true),
            baseline,
            "within 1080p: as it was"
        );
    }

    #[test]
    fn bitrates() {
        assert_eq!(parse_bitrate("20000"), Some(20_000));
        assert_eq!(parse_bitrate("20M"), Some(20_000));
        assert_eq!(parse_bitrate("12.5Mbps"), Some(12_500));
        assert_eq!(parse_bitrate("8000k"), Some(8_000));
        assert_eq!(parse_bitrate("auto"), Some(0));
        assert_eq!(parse_bitrate("0"), Some(0));
        assert_eq!(parse_bitrate("5"), None, "5 kbit/s is a mistake");
        assert_eq!(parse_bitrate("fast"), None);
        assert_eq!(kbps(0, (1920, 1080)), 20_000);
        assert_eq!(kbps(0, (3840, 2160)), 40_000);
        assert_eq!(kbps(30_000, (1920, 1080)), 30_000);
    }
}
