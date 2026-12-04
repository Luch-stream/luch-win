//! What the tray says about TVs without Luch, in English and Russian as the rest of the tray (win/tray.rs): the
//! steps of a session starting, the code or PIN asked, and Windows' own Connect for Miracast over Wi-Fi Direct.
//! `{way}`, `{tv}` and `{n}` are filled in by `fill`.

pub struct Words {
    pub connecting: &'static str,
    pub allow_on_tv: &'static str,
    pub showing: &'static str,
    pub sound_over: &'static str,
    pub code_prompt: &'static str,
    pub code_hint: &'static str,
    pub password_prompt: &'static str,
    pub pair_title: &'static str,
    pub native: &'static str,
    pub native_note: &'static str,
    pub forget_pairing: &'static str,
}

pub const EN: Words = Words {
    connecting: "Connecting to {tv}…",
    allow_on_tv: "{tv} may ask its person first: press Allow on the TV.",
    showing: "The screen is on {tv} over {way}.",
    sound_over: "This PC's sound plays on {tv} over {way}.",
    code_prompt: "Type the {n}-digit code {tv} shows:",
    code_hint: "It is on the TV's screen now. OK lights up once all {n} digits are in.",
    password_prompt: "Type the AirPlay password of {tv}:",
    pair_title: "Pair with {tv}",
    native: "Windows' Connect (Win+K)…",
    native_note: "A Miracast TV that is not on the network is reached over Wi-Fi Direct, which Windows keeps to its own \
                  Connect panel: pick {tv} there.",
    forget_pairing: "Forget AirPlay Pairing",
};

pub const RU: Words = Words {
    connecting: "Подключение к {tv}…",
    allow_on_tv: "{tv} может сначала спросить на своём экране: нажмите «Разрешить» на ТВ.",
    showing: "Экран показывается на {tv} через {way}.",
    sound_over: "Звук этого ПК идёт на {tv} через {way}.",
    code_prompt: "Введите {n}-значный код, который показывает {tv}:",
    code_hint: "Он сейчас на экране ТВ. OK загорится, когда введены все {n} цифр.",
    password_prompt: "Введите пароль AirPlay устройства {tv}:",
    pair_title: "Сопряжение с {tv}",
    native: "Подключение Windows (Win+K)…",
    native_note: "Миракаст-ТВ не в сети доступен только по Wi-Fi Direct, а им Windows управляет сама в панели \
                  «Подключить»: выберите там {tv}.",
    forget_pairing: "Забыть сопряжение AirPlay",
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

    fn all(w: &Words) -> [&'static str; 11] {
        [
            w.connecting,
            w.allow_on_tv,
            w.showing,
            w.sound_over,
            w.code_prompt,
            w.code_hint,
            w.password_prompt,
            w.pair_title,
            w.native,
            w.native_note,
            w.forget_pairing,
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
        assert_eq!(
            fill(RU.code_prompt, "Living room TV", "", 4),
            "Введите 4-значный код, который показывает Living room TV:"
        );
    }
}
