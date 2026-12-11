//! Luch's symbolic icons as this PC draws them: the tray's mark in each state, a device's kind, a row's state. The
//! drawings are luch-linux `assets/transports/` (icons.json), copied into `assets/icons/` by its `sync.py` and
//! checked by `check-icons.py` (`icons.copies`); which id goes with what is luch-parity's spec/icons.json, the same
//! on every platform (its cases run below from `tests/fixtures/icons_cases.json`).

/// What is going on, for the tray's mark.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Now {
    /// This PC shows on a TV.
    pub showing: bool,
    /// This PC shows another's screen (the receiver).
    pub receiving: bool,
    /// A show is starting.
    pub busy: bool,
    /// The show is paused.
    pub paused: bool,
    /// Something wants the person: a pairing code, a TV waiting for its person.
    pub attention: bool,
}

/// The tray's mark: the first of attention, busy, paused, showing, receiving; idle when none.
pub fn tray(now: Now) -> &'static str {
    [
        (now.attention, "tray-attention"),
        (now.busy, "tray-busy"),
        (now.paused, "tray-paused"),
        (now.showing, "tray-showing"),
        (now.receiving, "tray-receiving"),
    ]
    .into_iter()
    .find(|(on, _)| *on)
    .map_or("tray-idle", |(_, id)| id)
}

/// How many things want the person now (the TV's Allow, a pairing code, a TV waiting for its person to open the
/// show): each is held by a `Wanted`, which gives itself back when dropped, so one flow's end cannot clear another's.
#[derive(Debug, Default)]
pub struct Attention(std::sync::atomic::AtomicUsize);

impl Attention {
    pub const fn new() -> Self {
        Attention(std::sync::atomic::AtomicUsize::new(0))
    }

    /// Something wants the person: the tray's `attention`.
    pub fn on(&self) -> bool {
        self.0.load(std::sync::atomic::Ordering::Relaxed) > 0
    }

    pub fn hold(&self) -> Wanted<'_> {
        self.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Wanted(self)
    }
}

/// One thing wanting the person, until dropped.
#[derive(Debug)]
pub struct Wanted<'a>(&'a Attention);

impl Drop for Wanted<'_> {
    fn drop(&mut self) {
        self.0 .0.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
    }
}

/// What one flow (a show, a cast, a command to a TV) asks of the person: the TV's Allow until it is answered, the
/// TV waiting for its person until the show opens there. All of it is given back when the flow ends, however.
#[derive(Debug)]
pub struct Asking<'a> {
    of: &'a Attention,
    allow: Option<Wanted<'a>>,
    waiting: Option<Wanted<'a>>,
}

impl<'a> Asking<'a> {
    pub fn new(of: &'a Attention) -> Self {
        Asking {
            of,
            allow: None,
            waiting: None,
        }
    }

    /// The TV asks its person to allow this PC.
    pub fn asking_on_tv(&mut self) {
        self.allow.get_or_insert_with(|| self.of.hold());
    }

    /// The TV's person answered (the show starts, or it was refused).
    pub fn answered(&mut self) {
        self.allow = None;
    }

    /// The TV waits for its person to open the show.
    pub fn not_shown(&mut self) {
        self.allow = None;
        self.waiting.get_or_insert_with(|| self.of.hold());
    }

    /// The show opened there late, or nobody opened it: the wait is over.
    pub fn shown(&mut self) {
        self.waiting = None;
    }
}

/// Who a device is to this PC: kinds fall back to a TV for a receiver, a computer for a sender.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    Receiver,
    Sender,
}

/// A device's kind from its row: no screen a speaker, a group a group, then by its name or model.
pub fn kind(
    name: &str,
    model: &str,
    screen: Option<bool>,
    group: bool,
    role: Role,
) -> &'static str {
    if screen == Some(false) {
        return "kind-speaker";
    }
    if group {
        return "kind-group";
    }
    // Lower case without a locale; tokens are runs of 0-9, a-z, _ and the Cyrillic letters, anything else
    // separates ("my_pc" is no PC, "home-pc" is, "macé" is a Mac).
    let text = format!("{name} {model}").to_lowercase();
    let tokens: Vec<&str> = text.split(|c: char| !token_char(c)).collect();
    let has = |words: &[&str]| {
        words.iter().any(|w| {
            if WHOLE.contains(w) {
                tokens.contains(w)
            } else {
                text.contains(w)
            }
        })
    };
    for (id, words) in WORDS {
        if has(words) {
            return id;
        }
    }
    match role {
        Role::Receiver => "kind-tv",
        Role::Sender => "kind-computer",
    }
}

fn token_char(c: char) -> bool {
    matches!(c, '0'..='9' | 'a'..='z' | '_' | 'а'..='я' | 'ё' | 'і' | 'ї' | 'є' | 'ґ')
}

/// The words of a kind, in the order they are tried (spec/icons.json `words`, its `order`).
const WORDS: [(&str, &[&str]); 4] = [
    ("kind-console", &["steam deck", "steamdeck", "deck"]),
    (
        "kind-projector",
        &["projector", "проектор", "проєктор", "xgimi", "mogo"],
    ),
    (
        "kind-computer",
        &[
            "laptop",
            "macbook",
            "imac",
            "mac mini",
            "macmini",
            "mac studio",
            "macstudio",
            "chromebook",
            "pixelbook",
            "galaxy book",
            "desktop",
            "linux",
            "windows",
            "thinkpad",
            "ноутбук",
            "компьютер",
            "комп’ютер",
            "комп'ютер",
            "pc",
            "mac",
        ],
    ),
    (
        "kind-phone",
        &[
            "phone",
            "smartphone",
            "телефон",
            "pixel",
            "iphone",
            "ipad",
            "galaxy",
            "tablet",
            "планшет",
        ],
    ),
];
/// Short words matched as whole tokens only ("upc" is no PC, "machine" no Mac, "headphones" no phone).
const WHOLE: [&str; 4] = ["pc", "mac", "deck", "phone"];

/// A row of the device list, for the icon at its start.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Row<'a> {
    /// The way the row would use (ways.json's name); empty in a list that shows no way.
    pub way: &'a str,
    /// For a row without a way: its kind is drawn (`kind`, as a receiver).
    pub name: &'a str,
    pub model: &'a str,
    pub screen: Option<bool>,
    pub showing: bool,
    pub paused: bool,
    pub asleep: bool,
    pub group: bool,
}

/// The icon at the start of a row: its state, a group, else its way's icon.
pub fn row(r: Row) -> String {
    if r.showing && r.paused {
        "state-paused".into()
    } else if r.showing {
        "state-showing".into()
    } else if r.asleep {
        "state-asleep".into()
    } else if r.group {
        "kind-group".into()
    } else if !r.way.is_empty() {
        format!("way-{}", r.way)
    } else {
        kind(r.name, r.model, r.screen, false, Role::Receiver).into()
    }
}

/// Every tray id, as icons.json names them.
pub const TRAY: [&str; 6] = [
    "tray-idle",
    "tray-showing",
    "tray-receiving",
    "tray-busy",
    "tray-attention",
    "tray-paused",
];

/// The tray's mark as a .ico of 16, 20, 24, 32 and 48 px: `dark` for a dark taskbar (a white mark), else black.
pub fn tray_ico(id: &str, dark: bool) -> Option<&'static [u8]> {
    macro_rules! ico {
        ($t:literal) => {
            if dark {
                &include_bytes!(concat!("../assets/icons/tray-", $t, "-dark.ico"))[..]
            } else {
                &include_bytes!(concat!("../assets/icons/tray-", $t, "-light.ico"))[..]
            }
        };
    }
    Some(match id {
        "tray-idle" => ico!("idle"),
        "tray-showing" => ico!("showing"),
        "tray-receiving" => ico!("receiving"),
        "tray-busy" => ico!("busy"),
        "tray-attention" => ico!("attention"),
        "tray-paused" => ico!("paused"),
        _ => return None,
    })
}

/// The image of a .ico (ours: PNG entries) to draw at `size` px: the smallest at least that big, else the biggest.
pub fn ico_image(ico: &[u8], size: u32) -> Option<&[u8]> {
    let n = u16::from_le_bytes([*ico.get(4)?, *ico.get(5)?]) as usize;
    let mut entries = Vec::with_capacity(n);
    for k in 0..n {
        let e = ico.get(6 + 16 * k..6 + 16 * (k + 1))?;
        let side = if e[0] == 0 { 256 } else { e[0] as u32 };
        let len = u32::from_le_bytes(e[8..12].try_into().ok()?) as usize;
        let at = u32::from_le_bytes(e[12..16].try_into().ok()?) as usize;
        entries.push((side, ico.get(at..at.checked_add(len)?)?));
    }
    entries.sort_by_key(|e| e.0);
    entries
        .iter()
        .find(|e| e.0 >= size)
        .or(entries.last())
        .map(|e| e.1)
}

/// Every kind and state id this PC draws in its menu.
pub const MENU: [&str; 10] = [
    "kind-tv",
    "kind-projector",
    "kind-speaker",
    "kind-group",
    "kind-computer",
    "kind-phone",
    "kind-console",
    "state-showing",
    "state-paused",
    "state-asleep",
];

/// A kind's or state's icon at `size` px (16, 20, 24 or 32: the nearest larger is taken), as PNG bytes: white for a
/// dark menu, black for a light one.
pub fn menu_png(id: &str, white: bool, size: u32) -> Option<&'static [u8]> {
    macro_rules! png {
        ($i:literal) => {
            match (white, size) {
                (false, 0..=16) => {
                    &include_bytes!(concat!("../assets/icons/", $i, "-template-16.png"))[..]
                }
                (false, 17..=20) => {
                    &include_bytes!(concat!("../assets/icons/", $i, "-template-20.png"))[..]
                }
                (false, 21..=24) => {
                    &include_bytes!(concat!("../assets/icons/", $i, "-template-24.png"))[..]
                }
                (false, _) => {
                    &include_bytes!(concat!("../assets/icons/", $i, "-template-32.png"))[..]
                }
                (true, 0..=16) => {
                    &include_bytes!(concat!("../assets/icons/", $i, "-white-16.png"))[..]
                }
                (true, 17..=20) => {
                    &include_bytes!(concat!("../assets/icons/", $i, "-white-20.png"))[..]
                }
                (true, 21..=24) => {
                    &include_bytes!(concat!("../assets/icons/", $i, "-white-24.png"))[..]
                }
                (true, _) => &include_bytes!(concat!("../assets/icons/", $i, "-white-32.png"))[..],
            }
        };
    }
    Some(match id {
        "kind-tv" => png!("kind-tv"),
        "kind-projector" => png!("kind-projector"),
        "kind-speaker" => png!("kind-speaker"),
        "kind-group" => png!("kind-group"),
        "kind-computer" => png!("kind-computer"),
        "kind-phone" => png!("kind-phone"),
        "kind-console" => png!("kind-console"),
        "state-showing" => png!("state-showing"),
        "state-paused" => png!("state-paused"),
        "state-asleep" => png!("state-asleep"),
        _ => return None,
    })
}

/// A kind's or state's icon as premultiplied BGRA pixels, top row first, for a 32-bit DIB: (width, height, pixels).
pub fn menu_bgra(id: &str, white: bool, size: u32) -> Option<(u32, u32, Vec<u32>)> {
    crate::ways::png_bgra(menu_png(id, white, size)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    fn spec() -> Value {
        serde_json::from_str(include_str!("../tests/fixtures/icons_cases.json")).unwrap()
    }

    fn flag(v: &Value, k: &str) -> bool {
        v[k].as_bool().unwrap_or(false)
    }

    #[test]
    fn every_tray_state_has_a_light_and_a_dark_ico_at_every_size() {
        for id in TRAY {
            for dark in [false, true] {
                let ico = tray_ico(id, dark).unwrap_or_else(|| panic!("{id}"));
                assert_eq!(&ico[..4], &[0, 0, 1, 0], "{id}: an icon directory");
                let n = u16::from_le_bytes([ico[4], ico[5]]) as usize;
                let sizes: Vec<u8> = (0..n).map(|k| ico[6 + 16 * k]).collect();
                assert_eq!(sizes, [16, 20, 24, 32, 48], "{id} dark {dark}");
            }
            // The light taskbar's mark is black, the dark one's white: told apart by the 16 px image's colour.
            let colour = |dark| {
                let ico = tray_ico(id, dark).unwrap();
                let (len, at) = (
                    u32::from_le_bytes(ico[14..18].try_into().unwrap()) as usize,
                    u32::from_le_bytes(ico[18..22].try_into().unwrap()) as usize,
                );
                let (_, _, px) = crate::ways::png_bgra(&ico[at..at + len]).unwrap();
                px.into_iter()
                    .filter(|p| p >> 24 == 255)
                    .map(|p| p & 0xFF)
                    .max()
                    .unwrap()
            };
            assert_eq!((colour(false), colour(true)), (0, 255), "{id}");
        }
    }

    #[test]
    fn a_tray_size_takes_the_nearest_image_at_least_as_big() {
        let ico = tray_ico("tray-showing", true).unwrap();
        let side = |size| {
            crate::ways::png_bgra(ico_image(ico, size).unwrap())
                .unwrap()
                .0
        };
        assert_eq!(
            [16, 18, 20, 24, 30, 32, 40, 48, 64].map(side),
            [16, 20, 20, 24, 32, 32, 48, 48, 48]
        );
        assert_eq!(ico_image(&ico[..20], 16), None, "a cut file");
    }

    #[test]
    fn every_menu_icon_is_drawn_at_every_size_in_both_inks() {
        for id in MENU {
            for white in [false, true] {
                for size in [16, 20, 24, 32] {
                    let (w, h, px) =
                        menu_bgra(id, white, size).unwrap_or_else(|| panic!("{id} {size}"));
                    assert_eq!((w, h), (size, size), "{id}");
                    assert!(
                        px.iter().any(|p| p >> 24 > 200),
                        "{id} {size}: nothing drawn"
                    );
                }
            }
        }
    }

    #[test]
    fn the_words_are_the_specs() {
        let spec = spec();
        let w = &spec["words"];
        let strs = |v: &Value| -> Vec<String> {
            v.as_array()
                .unwrap()
                .iter()
                .map(|x| x.as_str().unwrap().to_string())
                .collect()
        };
        let order: Vec<String> = strs(&w["order"])
            .iter()
            .map(|k| format!("kind-{k}"))
            .collect();
        assert_eq!(WORDS.map(|(id, _)| id.to_string()).to_vec(), order);
        for (id, words) in WORDS {
            assert_eq!(
                words.to_vec(),
                strs(&w[id.trim_start_matches("kind-")]),
                "{id}"
            );
        }
        assert_eq!(WHOLE.to_vec(), strs(&w["whole_words"]));
        assert_eq!(TRAY.to_vec(), strs(&spec["ids"]["tray"]));
        assert_eq!(
            MENU.to_vec(),
            [strs(&spec["ids"]["kind"]), strs(&spec["ids"]["state"])].concat()
        );
    }

    /// The mark over a show's life: asked on the TV, allowed and showing; asked, failed and nothing; two flows at
    /// once, one ending while the other still asks.
    #[test]
    fn attention_lasts_while_a_flow_asks_and_never_past_its_end() {
        let wants = Attention::new();
        let state = |showing| {
            tray(Now {
                showing,
                attention: wants.on(),
                ..Default::default()
            })
        };
        // ask -> allow -> showing
        let mut show = Asking::new(&wants);
        assert_eq!(state(false), "tray-idle");
        show.asking_on_tv();
        show.asking_on_tv();
        assert_eq!(state(false), "tray-attention");
        show.answered();
        assert_eq!(state(true), "tray-showing");
        // the TV waits for its person, then opens late
        show.not_shown();
        assert_eq!(state(true), "tray-attention");
        show.shown();
        assert_eq!(state(true), "tray-showing");
        drop(show);
        // ask -> fail (the flow returns with an error, nothing answered) -> idle
        let mut failed = Asking::new(&wants);
        failed.asking_on_tv();
        assert_eq!(state(false), "tray-attention");
        drop(failed);
        assert_eq!(state(false), "tray-idle");
        // two flows: the one that ends gives back its own ask only
        let mut a = Asking::new(&wants);
        let mut b = Asking::new(&wants);
        a.asking_on_tv();
        b.asking_on_tv();
        drop(a);
        assert!(wants.on(), "b still asks");
        b.answered();
        assert!(!wants.on());
        // a code typed here: held while its window is up
        let code = wants.hold();
        assert!(wants.on());
        drop(code);
        assert!(!wants.on());
    }

    /// What the spec says Windows never shows: the tray here has no starting or paused state to give (win/tray.rs
    /// tray_state sets neither busy nor paused).
    #[test]
    fn windows_lacks_what_the_spec_says_it_lacks() {
        let spec = spec();
        let ids: Vec<&str> = spec["not_here"]["windows"]["ids"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        assert_eq!(ids, ["tray-busy", "tray-paused", "state-paused"]);
    }

    #[test]
    fn the_parity_table_of_the_tray() {
        for c in spec()["tray"].as_array().unwrap() {
            let n = &c["now"];
            let now = Now {
                showing: flag(n, "showing"),
                receiving: flag(n, "receiving"),
                busy: flag(n, "busy"),
                paused: flag(n, "paused"),
                attention: flag(n, "attention"),
            };
            assert_eq!(tray(now), c["want"], "{}", c["id"]);
        }
    }

    #[test]
    fn the_parity_table_of_kinds() {
        for c in spec()["kind"].as_array().unwrap() {
            let r = &c["row"];
            let role = if c["role"] == "sender" {
                Role::Sender
            } else {
                Role::Receiver
            };
            let got = kind(
                r["name"].as_str().unwrap_or(""),
                r["model"].as_str().unwrap_or(""),
                r["screen"].as_bool(),
                flag(r, "group"),
                role,
            );
            assert_eq!(got, c["want"], "{}", c["id"]);
        }
    }

    #[test]
    fn the_parity_table_of_rows() {
        for c in spec()["row"].as_array().unwrap() {
            let r = &c["row"];
            let got = row(Row {
                way: r["way"].as_str().unwrap_or(""),
                name: r["name"].as_str().unwrap_or(""),
                model: r["model"].as_str().unwrap_or(""),
                screen: r["screen"].as_bool(),
                showing: flag(r, "showing"),
                paused: flag(r, "paused"),
                asleep: flag(r, "asleep"),
                group: flag(r, "group"),
            });
            assert_eq!(got, c["want"], "{}", c["id"]);
        }
    }
}
