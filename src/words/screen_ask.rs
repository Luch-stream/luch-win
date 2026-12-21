//! The words of a paired TV asking for this PC's screen (win/screen_ask.rs). The language is the one
//! Windows speaks (lang.rs).

use crate::lang::Lang;

pub struct Words {
    /// `{tv}`: the TV's name.
    pub question: &'static str,
    pub question_always: &'static str,
    pub allow: &'static str,
    pub allow_always: &'static str,
    pub deny: &'static str,
    /// The tray's submenu of the paired TVs' settings.
    pub menu: &'static str,
    pub first: &'static str,
    /// The default setting once Allow always was chosen.
    pub first_allowed: &'static str,
    pub every: &'static str,
    pub never: &'static str,
    /// The menu's first line and the notification while a TV that asked shows this screen.
    pub showing: &'static str,
}

const EN: Words = Words {
    question: "{tv} asks to show this computer's screen.",
    question_always:
        "{tv} asks to show this computer's screen. Allow always lets it in from now on without asking.",
    allow: "Allow",
    allow_always: "Allow always",
    deny: "Deny",
    menu: "When a TV Asks for This Screen",
    first: "Ask, then allow always",
    first_allowed: "Allow (allowed always)",
    every: "Ask every time",
    never: "Never",
    showing: "{tv} is showing this screen (it asked)",
};

const RU: Words = Words {
    question: "{tv} просит показать экран этого компьютера.",
    question_always:
        "{tv} просит показать экран этого компьютера. «Всегда» пускает его впредь без вопроса.",
    allow: "Разрешить",
    allow_always: "Всегда",
    deny: "Отказать",
    menu: "Когда ТВ просит этот экран",
    first: "Спросить, потом всегда",
    first_allowed: "Разрешать (разрешено всегда)",
    every: "Спрашивать каждый раз",
    never: "Никогда",
    showing: "{tv} показывает этот экран (по его просьбе)",
};

const UK: Words = Words {
    question: "{tv} просить показати екран цього комп’ютера.",
    question_always:
        "{tv} просить показати екран цього комп’ютера. «Завжди» пускатиме його надалі без запитання.",
    allow: "Дозволити",
    allow_always: "Завжди",
    deny: "Не дозволяти",
    menu: "Коли ТБ просить цей екран",
    first: "Запитати, потім завжди",
    first_allowed: "Дозволяти (дозволено завжди)",
    every: "Запитувати щоразу",
    never: "Ніколи",
    showing: "{tv} показує цей екран (на його прохання)",
};

pub fn get(lang: Lang) -> &'static Words {
    match lang {
        Lang::En => &EN,
        Lang::Ru => &RU,
        Lang::Uk => &UK,
    }
}
