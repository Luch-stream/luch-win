//! A paired TV asking for this PC's screen (PROTOCOL.md 4n), the tray's half: the question (a window on top with the
//! TV's name: Allow, Allow always, Deny; closing it is `dismissed`), the words of the line that says which TV shows
//! this screen because it asked, and of each paired TV's setting in the menu. The rule and the port are ask.rs's.

use std::time::Duration;

use luch_proto::screen_ask::{Person, Setting};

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

pub fn words() -> &'static Words {
    match super::sys::ui_lang() {
        Lang::En => &EN,
        Lang::Ru => &RU,
        Lang::Uk => &UK,
    }
}

/// The settings in the menu's order, with their words (`always`: Allow always was chosen for that TV).
pub fn choices(always: bool) -> [(Setting, &'static str); 3] {
    let w = words();
    [
        (
            Setting::First,
            if always { w.first_allowed } else { w.first },
        ),
        (Setting::Ask, w.every),
        (Setting::Never, w.never),
    ]
}

/// Asks the person; returns their answer, or soon after the question is taken away (the window then goes).
pub fn ask(name: &str, always: bool, q: &crate::ask::Question) -> Person {
    let w = words();
    let mut labels = vec![w.allow.to_string()];
    if always {
        labels.push(w.allow_always.to_string());
    }
    labels.push(w.deny.to_string());
    // Two lines fit: a long name is cut so the question itself stays in view.
    let name: String = if name.chars().count() > 40 {
        name.chars().take(39).chain(['…']).collect()
    } else {
        name.to_string()
    };
    let text = if always {
        w.question_always
    } else {
        w.question
    }
    .replace("{tv}", &name);
    let p = super::prompt::pick("Luch", &text, labels);
    loop {
        if let Some(pick) = p.picked() {
            use super::prompt::Pick;
            return match pick {
                Pick::Button(0) => Person::Allow,
                Pick::Button(1) if always => Person::AllowAlways,
                Pick::Button(_) => Person::Deny,
                Pick::Dismissed => Person::Dismissed,
            };
        }
        if q.wait(Duration::from_millis(100)) {
            return Person::Dismissed;
        }
    }
}
