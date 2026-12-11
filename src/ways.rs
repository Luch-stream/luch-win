//! The ways a TV is reached (Luch, Google Cast, Miracast, AirPlay, a TV's browser, DLNA...) as the menu shows them:
//! an icon, a name and one line on what it is and why to pick it, the same words and pictures as the GNOME extension,
//! the Mac and the phone (luch-linux `assets/transports/`, copied to `assets/ways/`).
//!
//! This PC reaches Luch receivers, browsers on the web receiver, and TVs over Google Cast, AirPlay and Miracast on the
//! network (tvs/); DLNA is here so that a row of any kind reads the same.

use std::sync::OnceLock;

use serde_json::Value;

use crate::lang::Lang;

/// Every way, best first, as `ways.json` names them.
pub const ALL: [&str; 7] = [
    "luch", "cast", "miracast", "mice", "airplay", "browser", "dlna",
];

/// The badges a row can carry, in the order they are shown.
pub const BADGES: [&str; 6] = ["fast", "mirror", "slow", "media", "audio", "speaker"];

/// A way whose screen shows within this (ms, `screen_ms` at worst) earns the "low delay" badge: Luch only, not a
/// browser on the web receiver.
const FAST_MS: u64 = 50;
/// A way whose screen shows this late (ms, `screen_ms` at best) or later is marked slow: DLNA's live stream.
const SLOW_MS: u64 = 1000;

fn table() -> &'static Value {
    static T: OnceLock<Value> = OnceLock::new();
    T.get_or_init(|| {
        serde_json::from_str(include_str!("../assets/ways/ways.json"))
            .expect("assets/ways/ways.json")
    })
}

fn text(v: &Value, lang: Lang) -> String {
    v[lang.code()]
        .as_str()
        .or_else(|| v["en"].as_str())
        .unwrap_or("")
        .to_string()
}

/// The way of a row from its kind and id: a browser on the web receiver has a `web-` id, Miracast over the network
/// (MS-MICE) a `mice:` one; None for a kind this build does not know.
pub fn way_of(kind: &str, id: &str) -> Option<&'static str> {
    if id.starts_with("web-") {
        return Some("browser");
    }
    if kind == "miracast" && id.starts_with("mice:") {
        return Some("mice");
    }
    ALL.into_iter().find(|w| *w == kind)
}

/// The way's name: "Google Cast", "Миракаст по сети"...
pub fn name(way: &str, lang: Lang) -> String {
    text(&table()["ways"][way]["name"], lang)
}

/// What the way can do when nothing more precise is known (a Luch receiver found here).
pub fn can(way: &str) -> Vec<String> {
    table()["ways"][way]["can"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|c| c.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default()
}

/// One line on what the way is and why to pick it; the line without the screen when this way here cannot show it.
pub fn line(way: &str, can: &[String], lang: Lang) -> String {
    let w = &table()["ways"][way];
    if !can.iter().any(|c| c == "mirror") && w["line_no_mirror"].is_object() {
        return text(&w["line_no_mirror"], lang);
    }
    text(&w["line"], lang)
}

/// The badges of a row: low delay, shows the screen, seconds late, plays videos, sound only, a speaker (`screen`
/// false).
pub fn badges(way: &str, can: &[String], screen: Option<bool>) -> Vec<&'static str> {
    let ms = &table()["ways"][way]["screen_ms"];
    let fast = ms[1].as_u64().is_some_and(|ms| ms <= FAST_MS);
    let slow = ms[0].as_u64().is_some_and(|ms| ms >= SLOW_MS);
    let has = |c: &str| can.iter().any(|x| x == c);
    let media = has("media") || has("photo");
    BADGES
        .into_iter()
        .filter(|b| match *b {
            "fast" => fast,
            "mirror" => has("mirror"),
            "slow" => slow && has("mirror"),
            "media" => media,
            "audio" => has("audio") && !has("mirror") && !media,
            "speaker" => screen == Some(false),
            _ => false,
        })
        .collect()
}

/// A badge's name: "Low delay", "Plays videos"...
pub fn badge(b: &str, lang: Lang) -> String {
    text(&table()["badges"][b]["name"], lang)
}

/// One of the shared words: "auto", "other_ways", "ways", "auto_hint".
pub fn word(key: &str, lang: Lang) -> String {
    text(&table()["words"][key], lang)
}

/// The text after a TV's name in its row, in the menu's right-hand column: its badges, " · " between them.
pub fn row_note(way: &str, can: &[String], screen: Option<bool>, lang: Lang) -> String {
    badges(way, can, screen)
        .into_iter()
        .map(|b| badge(b, lang))
        .collect::<Vec<_>>()
        .join(" · ")
}

/// An item of "Other ways…": the way's name, "(automatic)" on the one Luch picks, then its line.
pub fn choice(way: &str, can: &[String], automatic: bool, lang: Lang) -> String {
    let mut s = name(way, lang);
    if automatic {
        s.push_str(&format!(" ({})", word("auto", lang)));
    }
    format!("{s} — {}", line(way, can, lang))
}

/// The way's icon at `size` px (16, 20, 24 or 32: the nearest larger is taken), as PNG bytes.
pub fn icon_png(way: &str, size: u32) -> Option<&'static [u8]> {
    macro_rules! sizes {
        ($w:literal) => {
            match size {
                0..=16 => &include_bytes!(concat!("../assets/ways/way-", $w, "-16.png"))[..],
                17..=20 => &include_bytes!(concat!("../assets/ways/way-", $w, "-20.png"))[..],
                21..=24 => &include_bytes!(concat!("../assets/ways/way-", $w, "-24.png"))[..],
                _ => &include_bytes!(concat!("../assets/ways/way-", $w, "-32.png"))[..],
            }
        };
    }
    Some(match way {
        "luch" => sizes!("luch"),
        "cast" => sizes!("cast"),
        "miracast" => sizes!("miracast"),
        "mice" => sizes!("mice"),
        "airplay" => sizes!("airplay"),
        "browser" => sizes!("browser"),
        "dlna" => sizes!("dlna"),
        _ => return None,
    })
}

/// A way's icon as premultiplied BGRA pixels, top row first, for a 32-bit DIB: (width, height, pixels).
pub fn icon_bgra(way: &str, size: u32) -> Option<(u32, u32, Vec<u32>)> {
    png_bgra(icon_png(way, size)?)
}

/// One of our PNGs as premultiplied BGRA pixels, top row first, for a 32-bit DIB: (width, height, pixels).
pub fn png_bgra(data: &[u8]) -> Option<(u32, u32, Vec<u32>)> {
    let (w, h, rgba) = decode_png(data)?;
    let px = rgba
        .as_chunks::<4>()
        .0
        .iter()
        .map(|p| {
            let a = p[3] as u32;
            let pm = |v: u8| v as u32 * a / 255;
            (a << 24) | (pm(p[0]) << 16) | (pm(p[1]) << 8) | pm(p[2])
        })
        .collect();
    Some((w, h, px))
}

/// Our own PNGs: 8-bit RGBA, not interlaced (what rsvg-convert writes). Anything else is None.
pub fn decode_png(data: &[u8]) -> Option<(u32, u32, Vec<u8>)> {
    use std::io::Read;
    if data.get(..8)? != b"\x89PNG\r\n\x1a\n" {
        return None;
    }
    let (mut at, mut w, mut h, mut idat) = (8, 0u32, 0u32, Vec::new());
    while at + 8 <= data.len() {
        let len = u32::from_be_bytes(data[at..at + 4].try_into().ok()?) as usize;
        let kind = &data[at + 4..at + 8];
        let body = data.get(at + 8..at + 8 + len)?;
        match kind {
            b"IHDR" => {
                w = u32::from_be_bytes(body[0..4].try_into().ok()?);
                h = u32::from_be_bytes(body[4..8].try_into().ok()?);
                // bit depth 8, colour type 6 (RGBA), no interlace
                if body[8] != 8 || body[9] != 6 || body[12] != 0 {
                    return None;
                }
            }
            b"IDAT" => idat.extend_from_slice(body),
            b"IEND" => break,
            _ => {}
        }
        at += 12 + len;
    }
    let mut raw = Vec::new();
    flate2::read::ZlibDecoder::new(&idat[..])
        .read_to_end(&mut raw)
        .ok()?;
    let stride = w as usize * 4;
    if w == 0 || raw.len() != (stride + 1) * h as usize {
        return None;
    }
    let mut out = vec![0u8; stride * h as usize];
    for y in 0..h as usize {
        let filter = raw[y * (stride + 1)];
        let line = &raw[y * (stride + 1) + 1..(y + 1) * (stride + 1)];
        for x in 0..stride {
            let a = if x >= 4 { out[y * stride + x - 4] } else { 0 };
            let b = if y > 0 { out[(y - 1) * stride + x] } else { 0 };
            let c = if x >= 4 && y > 0 {
                out[(y - 1) * stride + x - 4]
            } else {
                0
            };
            let add = match filter {
                0 => 0,
                1 => a,
                2 => b,
                3 => ((a as u16 + b as u16) / 2) as u8,
                4 => {
                    let p = a as i16 + b as i16 - c as i16;
                    let (pa, pb, pc) = (
                        (p - a as i16).abs(),
                        (p - b as i16).abs(),
                        (p - c as i16).abs(),
                    );
                    if pa <= pb && pa <= pc {
                        a
                    } else if pb <= pc {
                        b
                    } else {
                        c
                    }
                }
                _ => return None,
            };
            out[y * stride + x] = line[x].wrapping_add(add);
        }
    }
    Some((w, h, out))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(c: &[&str]) -> Vec<String> {
        c.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn every_way_has_words_and_icons_at_every_size() {
        for w in ALL {
            for lang in Lang::ALL {
                assert!(!name(w, lang).is_empty(), "{w} {lang:?}");
                assert!(!line(w, &can(w), lang).is_empty(), "{w} {lang:?}");
            }
            for size in [16, 20, 24, 32] {
                let (pw, ph, px) = icon_bgra(w, size).unwrap_or_else(|| panic!("{w} {size}"));
                assert_eq!((pw, ph), (size, size), "{w}");
                assert!(
                    px.iter().any(|p| p >> 24 > 200),
                    "{w} {size}: nothing drawn"
                );
                assert!(
                    px.iter().any(|p| p >> 24 == 0),
                    "{w} {size}: no transparent edge"
                );
            }
        }
        for b in BADGES {
            for lang in Lang::ALL {
                assert!(!badge(b, lang).is_empty(), "{b} {lang:?}");
            }
        }
        // The file lists exactly these ways, so a way added there is added here too.
        let listed: Vec<&str> = table()["ways"]
            .as_object()
            .unwrap()
            .keys()
            .map(|k| k.as_str())
            .collect();
        let mut sorted = ALL.to_vec();
        sorted.sort();
        let mut l = listed.clone();
        l.sort();
        assert_eq!(l, sorted);
    }

    /// Every text of the file is there in every language (`text` would quietly show the English one), with the same
    /// `{way}` in each.
    #[test]
    fn every_text_is_in_every_language() {
        fn walk(v: &Value, at: &str, seen: &mut usize) {
            let Some(o) = v.as_object() else { return };
            if o.contains_key("en") {
                *seen += 1;
                for lang in Lang::ALL {
                    let s = o.get(lang.code()).and_then(Value::as_str).unwrap_or("");
                    assert!(!s.is_empty(), "{at}: no {lang:?}");
                    assert_eq!(
                        s.contains("{way}"),
                        o["en"].as_str().unwrap().contains("{way}"),
                        "{at} {lang:?}"
                    );
                }
                return;
            }
            for (k, x) in o {
                walk(x, &format!("{at}.{k}"), seen);
            }
        }
        let mut seen = 0;
        walk(table(), "ways.json", &mut seen);
        assert!(seen > 30, "{seen}");
    }

    #[test]
    fn a_row_is_told_its_way_from_its_kind_and_id() {
        assert_eq!(
            way_of("luch", "3f0c2a8e-9d1b-4c7e-8a55-0b6f2d9e1c47"),
            Some("luch")
        );
        assert_eq!(way_of("luch", "web-5d2e"), Some("browser"));
        assert_eq!(way_of("cast", "cast:1c4f"), Some("cast"));
        assert_eq!(way_of("miracast", "mice:a1"), Some("mice"));
        assert_eq!(way_of("miracast", "miracast:a1"), Some("miracast"));
        assert_eq!(way_of("roku", "roku:1"), None);
    }

    #[test]
    fn badges_say_what_a_way_can() {
        assert_eq!(
            badges("luch", &can("luch"), None),
            ["fast", "mirror", "media"]
        );
        // A browser answers as fast, but its picture is not: no flash. luchd's web receiver plays no files.
        assert_eq!(badges("browser", &can("browser"), None), ["mirror"]);
        // DLNA shows the screen too, seconds late, and says so.
        assert_eq!(
            badges("dlna", &can("dlna"), None),
            ["mirror", "slow", "media"]
        );
        assert_eq!(badges("dlna", &v(&["media", "photo"]), None), ["media"]);
        assert_eq!(
            row_note("dlna", &can("dlna"), None, Lang::Ru),
            "Показ экрана · Задержка — секунды · Видео и фото"
        );
        assert_eq!(
            row_note("dlna", &can("dlna"), None, Lang::Uk),
            "Показ екрана · Затримка — секунди · Відео та фото"
        );
        assert!(line("dlna", &can("dlna"), Lang::En).contains("seconds late"));
        assert_eq!(
            badges("airplay", &v(&["audio", "volume"]), Some(false)),
            ["audio", "speaker"]
        );
        assert_eq!(badges("miracast", &v(&["mirror"]), None), ["mirror"]);
        assert_eq!(
            row_note("luch", &can("luch"), None, Lang::En),
            "Low delay · Shows the screen · Plays videos"
        );
        assert_eq!(
            row_note("luch", &can("luch"), None, Lang::Ru),
            "Малая задержка · Показ экрана · Видео и фото"
        );
        assert_eq!(
            row_note("luch", &can("luch"), None, Lang::Uk),
            "Мала затримка · Показ екрана · Відео та фото"
        );
    }

    #[test]
    fn a_way_that_cannot_show_the_screen_says_so_in_its_line() {
        // A Cast row without mirroring: videos only, the line does not promise the screen.
        let media_only = line("cast", &v(&["media", "photo", "volume"]), Lang::En);
        assert!(!media_only.contains("screen"), "{media_only}");
        assert!(line("cast", &v(&["mirror", "media"]), Lang::En).contains("screen ~150 ms"));
        assert_eq!(
            choice("luch", &can("luch"), true, Lang::En),
            "Luch (automatic) — Luch on the TV: the lowest delay (~20–40 ms), everything works"
        );
        assert!(choice("luch", &can("luch"), true, Lang::Ru).starts_with("Луч (автоматически) — "));
        assert!(choice("luch", &can("luch"), true, Lang::Uk).starts_with("Luch (автоматично) — "));
    }

    #[test]
    fn a_png_that_is_not_ours_is_refused() {
        assert!(decode_png(b"not a png").is_none());
        assert!(decode_png(&[]).is_none());
    }
}
