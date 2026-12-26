//! Which picture of a game is taken straight from it (win/game/): Luch's DLL in the game hands over each frame as the
//! game's GPU finishes it, so a game that loads the graphics card does not hold the show up. This is the part without
//! Windows in it: what counts as a game, which games are left alone for their anti-cheat, how the way is called.
//!
//! A DLL in another program is a thing anti-cheats look for, and some ban for it. So it goes only into a program known
//! as a game, never into one with an anti-cheat we know the marks of, and every doubt means the ordinary capture of
//! the screen.

/// `LUCH_GAME`: `off` takes no game's picture directly; a program's file name takes that one's too, for a test.
pub const ENV: &str = "LUCH_GAME";

/// How a show takes its picture now, as the tray says it next to the TV's name.
pub fn label(api: u32, hdr: bool) -> String {
    let api = match api {
        11 => "DX11",
        12 => "DX12",
        _ => "Vulkan",
    };
    if hdr {
        format!("{api} Direct · HDR")
    } else {
        format!("{api} Direct")
    }
}

/// Programs that fill the screen and draw with DirectX, and are listed by Windows among the games sometimes (a real
/// PC's list had chrome.exe and Discord.exe), yet are none.
const NOT_GAMES: &[&str] = &[
    "chrome.exe",
    "msedge.exe",
    "msedgewebview2.exe",
    "firefox.exe",
    "opera.exe",
    "browser.exe",
    "vivaldi.exe",
    "brave.exe",
    "discord.exe",
    "telegram.exe",
    "teams.exe",
    "ms-teams.exe",
    "slack.exe",
    "zoom.exe",
    "obs64.exe",
    "obs32.exe",
    "vlc.exe",
    "mpc-hc64.exe",
    "mpc-be64.exe",
    "mpv.exe",
    "potplayermini64.exe",
    "steam.exe",
    "steamwebhelper.exe",
    "epicgameslauncher.exe",
    "battle.net.exe",
    "galaxyclient.exe",
    "explorer.exe",
    "applicationframehost.exe",
    "dwm.exe",
    "code.exe",
    "powerpnt.exe",
    "luch-win.exe",
];

/// Folders game stores install into, as parts of a path in small letters.
const LIBRARIES: &[&str] = &[
    r"\steamapps\common\",
    r"\epic games\",
    r"\gog galaxy\games\",
    r"\gog games\",
    r"\xboxgames\",
    r"\ubisoft game launcher\games\",
    r"\ea games\",
    r"\origin games\",
];

fn file(path: &str) -> String {
    path.rsplit(['\\', '/'])
        .next()
        .unwrap_or("")
        .to_ascii_lowercase()
}

/// Whether the program at `path` is a game: a store installed it, or Windows has it among the games it knows
/// (`listed`: GameConfigStore's paths). `extra` is a program named by `LUCH_GAME`.
pub fn is_game(path: &str, listed: &[String], extra: Option<&str>) -> bool {
    let name = file(path);
    if extra.is_some_and(|e| e.eq_ignore_ascii_case(&name)) {
        return true;
    }
    if name.is_empty() || NOT_GAMES.contains(&name.as_str()) {
        return false;
    }
    let low = path.to_lowercase().replace('/', "\\");
    LIBRARIES.iter().any(|l| low.contains(l)) || listed.iter().any(|g| g.to_lowercase() == low)
}

/// Games whose anti-cheat leaves no mark beside them or in them: Valve's (VAC), Riot's Vanguard, Blizzard's Warden,
/// Activision's Ricochet and the like.
const GUARDED: &[(&str, &str)] = &[
    ("cs2.exe", "VAC"),
    ("csgo.exe", "VAC"),
    ("dota2.exe", "VAC"),
    ("tf_win64.exe", "VAC"),
    ("hl2.exe", "VAC"),
    ("left4dead2.exe", "VAC"),
    ("deadlock.exe", "VAC"),
    ("project8.exe", "VAC"),
    ("rustclient.exe", "Easy Anti-Cheat"),
    ("valorant-win64-shipping.exe", "Vanguard"),
    ("league of legends.exe", "Vanguard"),
    ("overwatch.exe", "Warden"),
    ("wow.exe", "Warden"),
    ("wow-64.exe", "Warden"),
    ("wowclassic.exe", "Warden"),
    ("diablo iv.exe", "Warden"),
    ("diablo iii64.exe", "Warden"),
    ("sc2_x64.exe", "Warden"),
    ("cod.exe", "Ricochet"),
    ("modernwarfare.exe", "Ricochet"),
    ("gta5.exe", "BattlEye"),
    ("gta5_enhanced.exe", "BattlEye"),
    ("rdr2.exe", "Rockstar"),
    ("genshinimpact.exe", "HoYoverse"),
    ("starrail.exe", "HoYoverse"),
    ("zenlesszonezero.exe", "HoYoverse"),
    ("robloxplayerbeta.exe", "Hyperion"),
    ("fifa23.exe", "EA AntiCheat"),
    ("quakechampions.exe", "VAC"),
];

/// Files, folders and loaded modules anti-cheats leave: the start of a name in small letters.
const MARKS: &[(&str, &str)] = &[
    ("easyanticheat", "Easy Anti-Cheat"),
    ("start_protected_game", "Easy Anti-Cheat"),
    ("eossdk-anticheat", "Easy Anti-Cheat"),
    ("battleye", "BattlEye"),
    ("beclient", "BattlEye"),
    ("beservice", "BattlEye"),
    ("eaanticheat", "EA AntiCheat"),
    ("vgk", "Vanguard"),
    ("vgc.exe", "Vanguard"),
    ("equ8", "EQU8"),
    ("faceit", "FACEIT"),
    ("gameguard", "nProtect GameGuard"),
    ("npggnt", "nProtect GameGuard"),
    ("nprotect", "nProtect GameGuard"),
    ("xigncode", "XIGNCODE3"),
    ("x3.xem", "XIGNCODE3"),
    ("anticheatexpert", "Anti-Cheat Expert"),
    ("ace-base", "Anti-Cheat Expert"),
    ("tprt", "Anti-Cheat Expert"),
    ("mhypbase", "HoYoverse"),
    ("mhyprot", "HoYoverse"),
    ("pbsvc", "PunkBuster"),
    ("punkbuster", "PunkBuster"),
    ("denuvoanticheat", "Denuvo Anti-Cheat"),
];

/// The anti-cheat of the game at `path`, by its name or by what is beside it and loaded into it (`names`: the files
/// and folders of its folders up to the store's, and its modules).
pub fn guarded<'a>(path: &str, names: impl IntoIterator<Item = &'a str>) -> Option<&'static str> {
    let name = file(path);
    if let Some(g) = GUARDED.iter().find(|g| g.0 == name) {
        return Some(g.1);
    }
    names.into_iter().find_map(|n| {
        let n = file(n);
        MARKS.iter().find(|m| n.starts_with(m.0)).map(|m| m.1)
    })
}

/// The folders whose names `guarded` looks at: the program's own and those above it, up to the game's folder in its
/// store's library, four at most and never a disk's root.
pub fn folders(path: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut at = path;
    while let Some((dir, _)) = at.rsplit_once('\\') {
        let low = format!("{}\\", dir.to_lowercase());
        if dir.len() <= 2 || out.len() == 4 || LIBRARIES.iter().any(|l| low.ends_with(l)) {
            break;
        }
        out.push(dir.to_string());
        at = dir;
    }
    out
}

/// Where a picture of `(w, h)` goes in the stream's `(ow, oh)`, its aspect kept: x, y, width, height, in whole pairs of
/// pixels for the chroma. A difference of a pixel or two is not a bar. hook.cpp's `fit` is the same.
pub fn fit((gw, gh): (u32, u32), (ow, oh): (u32, u32)) -> (u32, u32, u32, u32) {
    let (gw, gh) = (gw.max(1) as u64, gh.max(1) as u64);
    let (mut w, mut h) = (ow, oh);
    if gw * oh as u64 > gh * ow as u64 {
        h = (ow as u64 * gh / gw) as u32;
    } else {
        w = (oh as u64 * gw / gh) as u32;
    }
    if ow - w < 4 {
        w = ow;
    }
    if oh - h < 4 {
        h = oh;
    }
    let (w, h) = (w & !1, h & !1);
    (((ow - w) / 2) & !1, ((oh - h) / 2) & !1, w, h)
}

/// The pointer's picture from two drawings of it, over black and over white (32-bit BGRA, the alpha unused): what
/// differs between them is transparent. Premultiplied, as the shader takes it. A pointer that inverts what is under
/// it (the text one) comes out white over black and black over white: drawn solid, white.
pub fn pointer(black: &[u32], white: &[u32]) -> Vec<u32> {
    let ch = |p: u32, i: u32| (p >> (8 * i) & 255) as i32;
    black
        .iter()
        .zip(white)
        .map(|(&b, &w)| {
            let a = (0..3)
                .map(|i| 255 - (ch(w, i) - ch(b, i)))
                .max()
                .unwrap_or(0)
                .clamp(0, 255) as u32;
            (a << 24) | (b & 0xff_ffff)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const WITCHER: &str = r"D:\SteamLibrary\steamapps\common\The Witcher 3\bin\x64\witcher3.exe";

    #[test]
    fn a_game_is_one_from_a_store_or_windows_list_and_a_browser_never() {
        assert!(is_game(WITCHER, &[], None));
        let list = vec![
            r"C:\Games\Old\GAME.exe".to_string(),
            r"C:\Program Files (x86)\Google\Chrome\Application\chrome.exe".to_string(),
        ];
        assert!(is_game(r"c:\games\old\game.exe", &list, None));
        assert!(!is_game(&list[1], &list, None));
        assert!(!is_game(r"C:\Windows\System32\notepad.exe", &list, None));
        assert!(!is_game("", &list, None));
        assert!(is_game(r"C:\t\game.exe", &[], Some("Game.exe")));
    }

    #[test]
    fn a_picture_keeps_its_aspect() {
        assert_eq!(fit((2560, 1440), (1920, 1080)), (0, 0, 1920, 1080));
        assert_eq!(fit((1024, 768), (1920, 1080)), (240, 0, 1440, 1080));
        assert_eq!(fit((3440, 1440), (1920, 1080)), (0, 138, 1920, 802));
        assert_eq!(fit((1366, 768), (1920, 1080)), (0, 0, 1920, 1080));
        assert_eq!(fit((0, 0), (1920, 1080)), (420, 0, 1080, 1080));
    }

    #[test]
    fn an_anti_cheat_is_seen_by_the_name_the_files_and_the_modules() {
        assert_eq!(guarded(WITCHER, ["witcher3.exe", "steam_api64.dll"]), None);
        assert_eq!(guarded(r"D:\x\cs2.exe", []), Some("VAC"));
        assert_eq!(
            guarded(r"D:\x\a.exe", ["data", "EasyAntiCheat_EOS"]),
            Some("Easy Anti-Cheat")
        );
        assert_eq!(
            guarded(r"D:\x\a.exe", [r"D:\x\BattlEye\BEClient_x64.dll"]),
            Some("BattlEye")
        );
    }

    #[test]
    fn the_folders_looked_at_end_at_the_games_own() {
        assert_eq!(
            folders(WITCHER),
            [
                r"D:\SteamLibrary\steamapps\common\The Witcher 3\bin\x64",
                r"D:\SteamLibrary\steamapps\common\The Witcher 3\bin",
                r"D:\SteamLibrary\steamapps\common\The Witcher 3",
            ]
        );
        assert_eq!(folders(r"C:\g\a.exe"), [r"C:\g"]);
        assert!(folders("a.exe").is_empty());
    }

    #[test]
    fn a_pointer_is_what_two_drawings_agree_on() {
        // Transparent; solid red; half black; inverting.
        let black = [0x000000, 0xff0000, 0x000000, 0xffffff];
        let white = [0xffffff, 0xff0000, 0x7f7f7f, 0x000000];
        assert_eq!(
            pointer(&black, &white),
            [0, 0xffff0000, 0x80000000, 0xffffffff]
        );
    }

    #[test]
    fn the_way_is_called_by_its_api() {
        assert_eq!(label(12, false), "DX12 Direct");
        assert_eq!(label(11, true), "DX11 Direct · HDR");
        assert_eq!(label(1, false), "Vulkan Direct");
    }
}
