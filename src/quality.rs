//! Quality presets and the bitrate, as the Mac app's QualityPreset and its Bitrate menu: a preset names the height of
//! the picture sent (the TV's own aspect, never more than its screen), the bitrate is automatic (it grows with the
//! size, `kbps_for`) or a fixed number. `--size WxH` beats the preset.

use luch_proto::session::{self, kbps_for, parse_size};
use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Preset {
    /// The TV's own screen (`hw.display.current` in its welcome), at most 4K.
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
    pub fn size(self, welcome: &Value, codec: &str, fps: u32) -> (u32, u32) {
        let max = decoder_max(welcome, codec);
        let Some((sw, sh)) = screen(welcome, codec, fps) else {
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

/// The TV's screen as its welcome says it, the long side first: the mode its panel really shows (`hw.display.output`,
/// PROTOCOL.md 5) when that is bigger than `current` on both sides in the same shape (within a percent) and its
/// decoder for `codec` says it takes that size at `fps` (a TV that draws its menus at 1920x1080 on a 3840x2160 panel
/// shows a video plane in 4K); otherwise `hw.display.current` ("WxH@Hz"), as for a TV that does not send `output`.
pub fn screen(welcome: &Value, codec: &str, fps: u32) -> Option<(u32, u32)> {
    let display = &welcome["hw"]["display"];
    let current = long_first(display["current"].as_str()?)?;
    let output = display["output"]
        .as_str()
        .and_then(long_first)
        .filter(|o| o.0 > current.0 && o.1 > current.1)
        // The same shape within a percent: a mode of another shape would put bars into the picture.
        .filter(|o| {
            let (a, b) = (
                u64::from(o.0) * u64::from(current.1),
                u64::from(o.1) * u64::from(current.0),
            );
            a.abs_diff(b) * 100 <= a
        })
        .filter(|o| decodes(&welcome["hw"]["video"][codec], *o, fps));
    Some(output.unwrap_or(current))
}

/// Whether a TV's hardware decoder (`hw.video[codec]`) says it takes `size` (long side first) at `fps`: within its
/// `max` either way round, and above 1080p its `2160p60` (or `2160p30` up to 30 frames) is true. A decoder that does
/// not say is not taken to.
fn decodes(decoder: &Value, (long, short): (u32, u32), fps: u32) -> bool {
    let fits = decoder["max"]
        .as_str()
        .and_then(parse_size)
        .is_some_and(|(w, h)| w.max(h) >= long && w.min(h) >= short);
    let rate = match (u64::from(long) * u64::from(short) > 1920 * 1088, fps > 30) {
        (true, true) => "2160p60",
        (true, false) => "2160p30",
        (false, true) => "1080p60",
        (false, false) => return fits,
    };
    fits && decoder[rate] == true
}

/// The biggest picture the TV's decoder for `codec` takes: its own `hw.video[codec].max`, else the welcome's `max`,
/// which is the H.264 decoder's (PROTOCOL.md 3) and says nothing of HEVC's or AV1's.
pub fn decoder_max<'a>(welcome: &'a Value, codec: &str) -> Option<&'a str> {
    welcome["hw"]["video"][codec]["max"]
        .as_str()
        .or_else(|| welcome["max"].as_str())
}

/// "WxH@Hz" (or "WxH") as a size, the long side first.
fn long_first(mode: &str) -> Option<(u32, u32)> {
    let (w, h) = parse_size(mode.split('@').next()?)?;
    Some((w.max(h), w.min(h)))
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
        assert_eq!(Preset::Low.size(&uhd, AVC, 60), (1280, 720));
        assert_eq!(Preset::Balanced.size(&uhd, AVC, 60), (1920, 1080));
        assert_eq!(Preset::High.size(&uhd, AVC, 60), (2560, 1440));
        assert_eq!(Preset::Max.size(&uhd, AVC, 60), (3840, 2160));
        assert_eq!(Preset::Auto.size(&uhd, AVC, 60), (3840, 2160));
        // a 1080p projector gets no more than its screen
        assert_eq!(
            Preset::Max.size(&tv("1920x1080@60", "4096x2160"), AVC, 60),
            (1920, 1080)
        );
        assert_eq!(
            Preset::Auto.size(&tv("1920x1080@60", "4096x2160"), AVC, 60),
            (1920, 1080)
        );
        // a phone (its decoder's max is square and huge): its screen's aspect, held either way
        let phone = tv("1080x2404@120", "7680x7680");
        assert_eq!(Preset::Low.size(&phone, AVC, 60), (1602, 720));
        assert_eq!(Preset::Auto.size(&phone, AVC, 60), (2404, 1080));
        // the decoder's max holds
        assert_eq!(
            Preset::Max.size(&tv("3840x2160@60", "1920x1088"), AVC, 60),
            (1920, 1088)
        );
        // a TV that says nothing of its screen: 16:9 within its max, and Auto its max as `--size auto`
        let old = serde_json::json!({"max": "3840x2160"});
        assert_eq!(Preset::High.size(&old, AVC, 60), (2560, 1440));
        assert_eq!(Preset::Auto.size(&old, AVC, 60), (3840, 2160));
        assert_eq!(Preset::Balanced.size(&Value::Null, AVC, 60), (1920, 1080));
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
        assert_eq!(screen(&both, HEVC, 60), Some((3840, 2160)));
        assert_eq!(Preset::Auto.size(&both, HEVC, 60), (3840, 2160));
        assert_eq!(Preset::Max.size(&both, HEVC, 60), (3840, 2160));
        assert_eq!(Preset::Balanced.size(&both, HEVC, 60), (1920, 1080));
        // 4K only at 30: the picture keeps its 60 frames at the menus' size.
        let slow =
            horizon(serde_json::json!({"max": "4096x2304", "2160p30": true, "2160p60": false}));
        assert_eq!(Preset::Auto.size(&slow, HEVC, 60), (1920, 1080));
        assert_eq!(Preset::Auto.size(&slow, HEVC, 30), (3840, 2160));
        // No hardware decoder known for the codec, or one that stops at 1080p: nothing says 4K plays.
        assert_eq!(Preset::Auto.size(&both, AVC, 60), (1920, 1080));
        let small =
            horizon(serde_json::json!({"max": "1920x1080", "1080p60": true, "2160p60": true}));
        assert_eq!(Preset::Auto.size(&small, HEVC, 60), (1920, 1080));
        // An older receiver: no output, its current as before.
        let old = serde_json::json!({"hw": {"display": {"current": "1920x1080@60"},
            "video": {"video/hevc": {"max": "4096x2304", "2160p60": true}}}});
        assert_eq!(screen(&old, HEVC, 60), Some((1920, 1080)));
        // Another shape than current: current.
        let odd = serde_json::json!({"hw": {"display": {"current": "1920x1080@60", "output": "4096x2160@60"},
            "video": {"video/hevc": {"max": "4096x2304", "2160p60": true}}}});
        assert_eq!(screen(&odd, HEVC, 60), Some((1920, 1080)));
        // A phone held upright that draws below its panel: the panel, long side first.
        let phone = serde_json::json!({"hw": {"display": {"type": "phone", "current": "1008x2244@120",
            "output": "1344x2992@120"}, "video": {"video/hevc": {"max": "4096x4096", "2160p60": true}}}});
        assert_eq!(screen(&phone, HEVC, 60), Some((2992, 1344)));
        // The welcome's `max` is the H.264 decoder's: a TV whose H.264 stops at 1080p while HEVC takes 4K still gets
        // 4K in HEVC, and its H.264 picture stays within H.264's own limit.
        let mut avc_small = horizon(
            serde_json::json!({"max": "4096x2304", "1080p60": true, "2160p30": true, "2160p60": true}),
        );
        avc_small["max"] = serde_json::json!("1920x1088");
        avc_small["hw"]["video"][AVC] = serde_json::json!({"max": "1920x1088", "1080p60": true});
        assert_eq!(Preset::Auto.size(&avc_small, HEVC, 60), (3840, 2160));
        assert_eq!(Preset::Max.size(&avc_small, AVC, 60), (1920, 1080));
        assert_eq!(decoder_max(&avc_small, HEVC), Some("4096x2304"));
        assert_eq!(decoder_max(&avc_small, "video/av01"), Some("1920x1088"));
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
