//! What the tray says about TVs without Luch, in the languages of the rest of the tray (lang.rs): the
//! steps of a session starting, the code or PIN asked, Windows' own Connect for Miracast over Wi-Fi Direct, and what
//! plays there from a file, and the screen over DLNA, which is seconds late and says so.
//! `{way}`, `{tv}` and `{n}` are filled in by `fill`.

use crate::lang::Lang;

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
    /// The TV refuses tries `{n}` seconds more (HomeKit's backoff) and then checks the code on its screen: the window
    /// counts it down; and what it says to a code typed before then (not sent).
    pub airplay_wait: &'static str,
    pub airplay_early: &'static str,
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
    airplay_wait: "The TV takes the code in {n} s.",
    airplay_early: "{tv} refuses tries for {n} s: then type the code on its screen again.",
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
    airplay_wait: "ТВ примет код через {n} с.",
    airplay_early: "{tv} не принимает попытки ещё {n} с: потом снова введите код с его экрана.",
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

pub const UK: Words = Words {
    connecting: "Підключаюся до {tv}…",
    allow_on_tv: "{tv} може спершу спитати на своєму екрані: натисніть «Дозволити» на ТБ.",
    showing: "Екран показується на {tv} через {way}.",
    sound_over: "Звук цього комп’ютера звучить на {tv} через {way}.",
    code_prompt: "Введіть {n}-значний код, який показує {tv}:",
    code_hint: "Він зараз на екрані ТБ. OK запрацює, коли введете всі цифри ({n}).",
    airplay_prompt: "Введіть код з екрана ТБ (його зараз показує {tv}):",
    airplay_hint: "Він зараз на екрані ТБ, найімовірніше з {n} цифр. OK запрацює, коли код введено.",
    airplay_hint_unknown: "Він зараз на екрані ТБ. OK запрацює, коли код введено.",
    airplay_wait: "ТБ прийме код через {n} с.",
    airplay_early: "{tv} не приймає спроб ще {n} с: потім знову введіть код з його екрана.",
    password_prompt: "Введіть пароль AirPlay пристрою {tv}:",
    pair_title: "Сполучення з {tv}",
    native: "Підключення Windows (Win+K)…",
    native_note: "Miracast-ТБ, якого немає в мережі, доступний лише через Wi-Fi Direct, а це Windows дозволяє тільки \
                  зі своєї панелі «Підключити»: виберіть там {tv}.",
    forget_pairing: "Забути сполучення AirPlay",
    toggle: "Пауза / відтворити",
    stop_playing: "Зупинити відтворення",
    plays: "{tv} відтворює це через {way}.",
    ended: "{tv}: відтворення завершено.",
    show_screen_slow: "Екран (DLNA): затримка кілька секунд",
    showing_slow: "Екран передається на {tv} через DLNA як відеотрансляція: він з’являється із затримкою в кілька \
                   секунд, коли ТБ заповнить буфер. Для слайдів і картинок це годиться, для миші та відео — ні.",
    not_shown: "ТБ не відкрив плеєр. Відкрийте Luch на ТБ: показ відкриється сам (чекає хвилину). Щоб відкривалося \
                без цього: на ТБ Luch → Налаштування → «Відкривати показ самому».",
    nobody_opened: "Ніхто не відкрив показ на ТБ",
};

pub fn get(lang: Lang) -> &'static Words {
    match lang {
        Lang::En => &EN,
        Lang::Ru => &RU,
        Lang::Uk => &UK,
    }
}

/// `text` with `{tv}`, `{way}` and `{n}` put in.
pub fn fill(text: &str, tv: &str, way: &str, n: usize) -> String {
    text.replace("{tv}", tv)
        .replace("{way}", way)
        .replace("{n}", &n.to_string())
}

/// An AirPlay pairing that failed at a step (tvs::airplay::session::Step), from the sender's English words: which
/// kind, matched in order, by what the words say.
const PAIR_STEP_KINDS: [(&str, usize); 7] = [
    ("did not show a code", 0),
    ("busy pairing with another device", 1),
    ("does not pair now", 2),
    ("did not start the pairing", 3),
    ("could not prove it knows the code", 4),
    ("did not confirm itself at the last step", 5),
    ("no longer knows this", 6),
];

/// The kinds' words by language, `{step}` the step's name: the request to show a code, the TV busy, not pairing now,
/// not starting, not confirming the code, not confirming itself at M6, no longer knowing this PC at pair-verify, and
/// any other step's failure of an AirPlay pairing (`pair_step`'s `airplay_pairing`).
const PAIR_STEP_WORDS: [[&str; 8]; 3] = [
    [
        "The TV did not show a code ({step}). Try again.",
        "The TV is connecting another device now ({step}). Wait a moment and try again.",
        "The TV does not take new connections now ({step}). Try again later.",
        "The TV did not start connecting ({step}). Try again.",
        "The TV did not confirm the code ({step}). Try again: it will show a new code.",
        "The TV did not confirm itself at the last step ({step}). Try again: it will show a new code.",
        "The TV no longer recognises this computer ({step}). Connect again: it will show a new code.",
        "The TV ended the connection at step {step}. Try again: it will show a new code.",
    ],
    [
        "ТВ не показал код ({step}). Попробуйте снова.",
        "ТВ сейчас подключает другое устройство ({step}). Подождите немного и попробуйте снова.",
        "ТВ сейчас не принимает новые подключения ({step}). Попробуйте позже.",
        "ТВ не начал подключение ({step}). Попробуйте снова.",
        "ТВ не подтвердил код ({step}). Попробуйте снова: он покажет новый код.",
        "ТВ не подтвердил себя на последнем шаге ({step}). Попробуйте снова: он покажет новый код.",
        "ТВ больше не узнаёт этот компьютер ({step}). Подключитесь снова: он покажет новый код.",
        "ТВ прервал подключение на шаге {step}. Попробуйте снова: он покажет новый код.",
    ],
    [
        "ТБ не показав код ({step}). Спробуйте знову.",
        "ТБ зараз підключає інший пристрій ({step}). Зачекайте трохи й спробуйте знову.",
        "ТБ зараз не приймає нових підключень ({step}). Спробуйте пізніше.",
        "ТБ не почав підключення ({step}). Спробуйте знову.",
        "ТБ не підтвердив код ({step}). Спробуйте знову: він покаже новий код.",
        "ТБ не підтвердив себе на останньому кроці ({step}). Спробуйте знову: він покаже новий код.",
        "ТБ більше не впізнає цей комп’ютер ({step}). Підключіться знову: він покаже новий код.",
        "ТБ перервав підключення на кроці {step}. Спробуйте знову: він покаже новий код.",
    ],
];

/// The person's words for an AirPlay pairing that failed at a step, from the sender's English `error` (its last step
/// marker, "(M6)", is the step); None for anything else, and for a wrong code and the lockout with its countdown,
/// which stay said as they were (with their step). A failure no kind names gets the generic words only when it is
/// surely an AirPlay pairing's (`airplay_pairing`: tvs::show::is_pairing_failure; a Miracast failure says "(M6)" too).
pub fn pair_step(error: &str, lang: Lang, airplay_pairing: bool) -> Option<String> {
    use super::airplay::session::Step;
    let step = super::airplay::session::step_in(error)?;
    // Said as they were, with their step: a wrong code, the lockout's countdown, what to allow on the TV (a 403), a TV
    // busy playing for another device (a 453), a code asked for first (470 at M2), the fixed code of a transient
    // pairing refused (M4), a TV that cannot take more paired devices (error 4).
    if error.contains("code or password is wrong")
        || error.contains("refuses new tries")
        || error.contains(super::airplay::session::REFUSED_WORDS)
        || error.contains(super::airplay::session::HOME_ONLY_WORDS)
        || error.contains("busy playing for another device")
        || error.contains("asks for a code first")
        || error.contains("does not take the fixed code")
        || error.contains("cannot take more paired devices")
    {
        return None;
    }
    let kind = PAIR_STEP_KINDS
        .iter()
        .find(|(w, _)| error.contains(w))
        .map(|(_, k)| *k)
        // A code not shown only at pin-start; pair-verify's words only with pair-verify's steps.
        .filter(|k| match k {
            0 => step == Step::PinStart,
            6 => matches!(step, Step::V2 | Step::V4),
            _ => true,
        })
        .or(airplay_pairing.then_some(7))?;
    let i = match lang {
        Lang::En => 0,
        Lang::Ru => 1,
        Lang::Uk => 2,
    };
    Some(PAIR_STEP_WORDS[i][kind].replace("{step}", step.as_str()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn all(w: &Words) -> [&'static str; 24] {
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
            w.airplay_wait,
            w.airplay_early,
            w.password_prompt,
            w.pair_title,
            w.native,
            w.native_note,
            w.forget_pairing,
            w.toggle,
            w.stop_playing,
            w.plays,
            w.ended,
            w.not_shown,
            w.nobody_opened,
        ]
    }

    /// Each text says the same in every language: the same blanks, nothing left empty.
    #[test]
    fn every_language_has_every_text_with_the_same_blanks() {
        for lang in Lang::ALL {
            for (en, other) in all(&EN).into_iter().zip(all(get(lang))) {
                assert!(!en.is_empty() && !other.is_empty(), "{lang:?}");
                for blank in ["{tv}", "{way}", "{n}"] {
                    assert_eq!(
                        en.contains(blank),
                        other.contains(blank),
                        "{blank}: {en} / {other}"
                    );
                }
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
        assert_eq!(UK.show_screen_slow, "Екран (DLNA): затримка кілька секунд");
        assert!(fill(UK.showing_slow, "Den", "", 0).contains("кілька секунд"));
        assert_eq!(
            fill(RU.code_prompt, "Living room TV", "", 8),
            "Введите 8-значный код, который показывает Living room TV:"
        );
        assert_eq!(
            fill(UK.code_prompt, "Living room TV", "", 4),
            "Введіть 4-значний код, який показує Living room TV:"
        );
        // An AirPlay TV's code: "the code on the TV", no number of digits but in the hint where it is known.
        for w in [&EN, &RU, &UK] {
            assert!(!w.airplay_prompt.contains("{n}") && !w.airplay_hint_unknown.contains("{n}"));
            assert!(!w.airplay_prompt.chars().any(|c| c.is_ascii_digit()));
        }
        assert_eq!(
            fill(EN.airplay_prompt, "LG TV", "", 0),
            "Type the code on the TV (LG TV shows it now):"
        );
        assert!(fill(EN.airplay_hint, "LG TV", "", 4).contains("likely 4 digits"));
        // A TV in HomeKit's backoff: the wait counted down, a code typed early refused with it.
        assert_eq!(
            fill(EN.airplay_wait, "LG TV", "", 28),
            "The TV takes the code in 28 s."
        );
        assert_eq!(
            fill(EN.airplay_early, "LG TV", "", 28),
            "LG TV refuses tries for 28 s: then type the code on its screen again."
        );
    }

    /// Each pairing step's failure in the person's words, its step kept; a wrong code and the lockout stay as they
    /// were.
    #[test]
    fn a_pairing_step_failure_is_said_in_words_with_its_step() {
        let cases = [
            (
                "Living room TV: the TV did not show a code: it answered the request to show a code with 500 (pin-start)",
                "The TV did not show a code (pin-start). Try again.",
            ),
            (
                "Living room TV: it is busy pairing with another device (M2)",
                "The TV is connecting another device now (M2). Wait a moment and try again.",
            ),
            (
                "Living room TV: it does not pair now (M2)",
                "The TV does not take new connections now (M2). Try again later.",
            ),
            (
                "Living room TV: the TV did not start the pairing: it sent no salt (M2)",
                "The TV did not start connecting (M2). Try again.",
            ),
            (
                "Living room TV: the TV could not prove it knows the code (M4)",
                "The TV did not confirm the code (M4). Try again: it will show a new code.",
            ),
            (
                "Living room TV: the TV did not confirm itself at the last step: it sent no identifier (M6)",
                "The TV did not confirm itself at the last step (M6). Try again: it will show a new code.",
            ),
            (
                "Living room TV no longer knows this PC: the TV is not the one paired with (V2)",
                "The TV no longer recognises this computer (V2). Connect again: it will show a new code.",
            ),
        ];
        for (error, en) in cases {
            assert_eq!(
                pair_step(error, Lang::En, false).as_deref(),
                Some(en),
                "{error}"
            );
        }
        assert_eq!(
            pair_step(cases[5].0, Lang::Ru, false).as_deref(),
            Some("ТВ не подтвердил себя на последнем шаге (M6). Попробуйте снова: он покажет новый код.")
        );
        assert_eq!(
            pair_step(cases[6].0, Lang::Uk, false).as_deref(),
            Some("ТБ більше не впізнає цей комп’ютер (V2). Підключіться знову: він покаже новий код.")
        );
        for lang in Lang::ALL {
            for (error, _) in cases {
                assert!(pair_step(error, lang, false).unwrap().contains(&format!(
                    "({})",
                    super::super::airplay::session::step_in(error).unwrap()
                )));
            }
        }
        // As they were: a wrong code, the lockout's countdown, words without a step.
        for error in [
            "Living room TV: the code or password is wrong (M4)",
            "Living room TV: it refuses new tries for a while after wrong codes (M2): try again in 4 min",
            "Living room TV: it did not show a code",
        ] {
            assert_eq!(pair_step(error, Lang::Ru, true), None, "{error}");
        }
        // A 403 or a 453 at pin-start keeps its own words (no pinStart, no generic words); a TV's name holds no step; another step's failure of an
        // AirPlay pairing gets the generic words, and only an AirPlay pairing's (Miracast says "(M6)" too).
        let refused = format!(
            "Den: it refused this computer: {} (pin-start)",
            super::super::airplay::session::REFUSED_WORDS
        );
        assert_eq!(pair_step(&refused, Lang::En, true), None);
        assert_eq!(
            pair_step(
                "Den: it is busy playing for another device (pin-start)",
                Lang::En,
                true
            ),
            None
        );
        assert_eq!(
            pair_step("Den (M4): it does not pair now (M2)", Lang::En, false).as_deref(),
            Some("The TV does not take new connections now (M2). Try again later.")
        );
        let other = "Den: the TV answered out of turn (not M6) (M6)";
        assert_eq!(
            pair_step(other, Lang::Ru, true).as_deref(),
            Some("ТВ прервал подключение на шаге M6. Попробуйте снова: он покажет новый код.")
        );
        assert_eq!(
            pair_step("Miracast: the sink refused (M6)", Lang::Ru, false),
            None
        );
        for error in [
            "Den: it refused this computer: it asks for a code first (M2)",
            "Den: it refused this computer: it does not take the fixed code of a pairing for one session (M4)",
            "Den: it cannot take more paired devices (M2)",
        ] {
            assert_eq!(pair_step(error, Lang::Ru, true), None, "{error}");
        }
    }
}
