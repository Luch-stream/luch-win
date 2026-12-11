//! What the tray says about TVs without Luch, in English and Russian as the rest of the tray (win/tray.rs): the
//! steps of a session starting, the code or PIN asked, Windows' own Connect for Miracast over Wi-Fi Direct, and what
//! plays there from a file, and the screen over DLNA, which is seconds late and says so.
//! `{way}`, `{tv}` and `{n}` are filled in by `fill`.

pub struct Words {
    pub connecting: &'static str,
    pub allow_on_tv: &'static str,
    pub showing: &'static str,
    pub sound_over: &'static str,
    pub code_prompt: &'static str,
    pub code_hint: &'static str,
    /// An AirPlay TV's code: as long as the TV makes it, so no number in the prompt; `{n}` digits in the hint where
    /// its length is known (an Apple TV's or an LG's 4).
    pub airplay_prompt: &'static str,
    pub airplay_hint: &'static str,
    pub airplay_hint_unknown: &'static str,
    pub password_prompt: &'static str,
    pub pair_title: &'static str,
    pub native: &'static str,
    pub native_note: &'static str,
    pub forget_pairing: &'static str,
    /// What plays there (a file, photos, a link): its items and what is said.
    pub toggle: &'static str,
    pub stop_playing: &'static str,
    pub plays: &'static str,
    pub ended: &'static str,
    /// The screen over DLNA (a live video, the last resort): its menu item and what is said when it shows.
    pub show_screen_slow: &'static str,
    pub showing_slow: &'static str,
    /// A Luch TV that could not bring its screen up for a show (`screen_not_shown`, PROTOCOL.md 4): the show waits
    /// there a minute for its person to open Luch; and the end, when nobody did.
    pub not_shown: &'static str,
    pub nobody_opened: &'static str,
}

pub const EN: Words = Words {
    connecting: "Connecting to {tv}…",
    allow_on_tv: "{tv} may ask its person first: press Allow on the TV.",
    showing: "The screen is on {tv} over {way}.",
    sound_over: "This PC's sound plays on {tv} over {way}.",
    code_prompt: "Type the {n}-digit code {tv} shows:",
    code_hint: "It is on the TV's screen now. OK lights up once all {n} digits are in.",
    airplay_prompt: "Type the code on the TV ({tv} shows it now):",
    airplay_hint: "It is on the TV's screen now, likely {n} digits. OK lights up once the code is in.",
    airplay_hint_unknown: "It is on the TV's screen now. OK lights up once the code is in.",
    password_prompt: "Type the AirPlay password of {tv}:",
    pair_title: "Pair with {tv}",
    native: "Windows' Connect (Win+K)…",
    native_note: "A Miracast TV that is not on the network is reached over Wi-Fi Direct, which Windows keeps to its own \
                  Connect panel: pick {tv} there.",
    forget_pairing: "Forget AirPlay Pairing",
    toggle: "Pause / Play",
    stop_playing: "Stop Playing",
    plays: "{tv} plays it over {way}.",
    ended: "{tv} is done playing.",
    show_screen_slow: "Screen (DLNA): several seconds late",
    showing_slow: "The screen goes to {tv} over DLNA as a live video: it shows several seconds late, after the TV \
                   has filled its buffer. Slides and pictures are fine; a mouse or a video is not.",
    not_shown: "The TV did not open the player. Open Luch on the TV and the show opens (it waits a minute). To have \
                it open by itself: Luch's settings on the TV, \"Open shows by itself\".",
    nobody_opened: "Nobody opened the show on the TV",
};

pub const RU: Words = Words {
    connecting: "Подключение к {tv}…",
    allow_on_tv: "{tv} может сначала спросить на своём экране: нажмите «Разрешить» на ТВ.",
    showing: "Экран показывается на {tv} через {way}.",
    sound_over: "Звук этого ПК идёт на {tv} через {way}.",
    code_prompt: "Введите {n}-значный код, который показывает {tv}:",
    code_hint: "Он сейчас на экране ТВ. OK загорится, когда введены все {n} цифр.",
    airplay_prompt: "Введите код с экрана ТВ (его сейчас показывает {tv}):",
    airplay_hint: "Он сейчас на экране ТВ, скорее всего из {n} цифр. OK загорится, когда код введён.",
    airplay_hint_unknown: "Он сейчас на экране ТВ. OK загорится, когда код введён.",
    password_prompt: "Введите пароль AirPlay устройства {tv}:",
    pair_title: "Сопряжение с {tv}",
    native: "Подключение Windows (Win+K)…",
    native_note: "Миракаст-ТВ не в сети доступен только по Wi-Fi Direct, а им Windows управляет сама в панели \
                  «Подключить»: выберите там {tv}.",
    forget_pairing: "Забыть сопряжение AirPlay",
    toggle: "Пауза / продолжить",
    stop_playing: "Остановить воспроизведение",
    plays: "{tv} воспроизводит через {way}.",
    ended: "{tv} закончил воспроизведение.",
    show_screen_slow: "Экран (DLNA): задержка несколько секунд",
    showing_slow: "Экран идёт на {tv} по DLNA как видеотрансляция: он появится с задержкой в несколько секунд, \
                   когда ТВ наполнит буфер. Для слайдов и картинок годится, для мыши и видео — нет.",
    not_shown: "ТВ не открыл плеер. Откройте Луч на ТВ: показ откроется сам (ждёт минуту). Чтобы открывалось без \
                этого: на ТВ Луч → Настройки → «Открывать показ самому».",
    nobody_opened: "Никто не открыл показ на ТВ",
};

pub fn get(ru: bool) -> &'static Words {
    if ru {
        &RU
    } else {
        &EN
    }
}

/// `text` with `{tv}`, `{way}` and `{n}` put in.
pub fn fill(text: &str, tv: &str, way: &str, n: usize) -> String {
    text.replace("{tv}", tv)
        .replace("{way}", way)
        .replace("{n}", &n.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn all(w: &Words) -> [&'static str; 20] {
        [
            w.show_screen_slow,
            w.showing_slow,
            w.connecting,
            w.allow_on_tv,
            w.showing,
            w.sound_over,
            w.code_prompt,
            w.code_hint,
            w.airplay_prompt,
            w.airplay_hint,
            w.airplay_hint_unknown,
            w.password_prompt,
            w.pair_title,
            w.native,
            w.native_note,
            w.forget_pairing,
            w.toggle,
            w.stop_playing,
            w.plays,
            w.ended,
        ]
    }

    /// Each text says the same in both languages: the same blanks, nothing left empty.
    #[test]
    fn both_languages_have_every_text_with_the_same_blanks() {
        for (en, ru) in all(&EN).into_iter().zip(all(&RU)) {
            assert!(!en.is_empty() && !ru.is_empty());
            for blank in ["{tv}", "{way}", "{n}"] {
                assert_eq!(
                    en.contains(blank),
                    ru.contains(blank),
                    "{blank}: {en} / {ru}"
                );
            }
        }
        assert_eq!(
            fill(EN.showing, "Living room TV", "Google Cast", 0),
            "The screen is on Living room TV over Google Cast."
        );
        assert_eq!(fill(EN.plays, "Den", "DLNA", 0), "Den plays it over DLNA.");
        // The screen over DLNA is offered as what it is: seconds late.
        assert_eq!(
            RU.show_screen_slow,
            "Экран (DLNA): задержка несколько секунд"
        );
        assert_eq!(EN.show_screen_slow, "Screen (DLNA): several seconds late");
        assert!(fill(RU.showing_slow, "Den", "", 0).contains("несколько секунд"));
        assert_eq!(
            fill(RU.code_prompt, "Living room TV", "", 8),
            "Введите 8-значный код, который показывает Living room TV:"
        );
        // An AirPlay TV's code: "the code on the TV", no number of digits but in the hint where it is known.
        for w in [&EN, &RU] {
            assert!(!w.airplay_prompt.contains("{n}") && !w.airplay_hint_unknown.contains("{n}"));
            assert!(!w.airplay_prompt.chars().any(|c| c.is_ascii_digit()));
        }
        assert_eq!(
            fill(EN.airplay_prompt, "LG TV", "", 0),
            "Type the code on the TV (LG TV shows it now):"
        );
        assert!(fill(EN.airplay_hint, "LG TV", "", 4).contains("likely 4 digits"));
    }
}
