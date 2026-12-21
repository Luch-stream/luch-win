//! A paired TV asking for this PC's screen (PROTOCOL.md 4n), the tray's half: the question (a window on top with the
//! TV's name: Allow, Allow always, Deny; closing it is `dismissed`), the words of the line that says which TV shows
//! this screen because it asked, and of each paired TV's setting in the menu. The rule and the port are ask.rs's.

use std::time::Duration;

use luch_proto::screen_ask::{Person, Setting};

pub use crate::words::screen_ask::Words;

pub fn words() -> &'static Words {
    crate::words::screen_ask::get(super::sys::ui_lang())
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
