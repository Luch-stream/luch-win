//! The words of a paired TV asking for this PC's screen (win/screen_ask.rs), in lang/*.ftl (`screen-ask-*`), in the
//! language Windows speaks (lang.rs).

use std::sync::LazyLock;

use crate::i18n;
use crate::lang::Lang;

#[derive(Debug)]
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

/// The words in `lang`, from lang/*.ftl.
fn of(lang: Lang) -> Words {
    Words {
        question: i18n::word_with(lang, "screen-ask-question", &[("tv", "{tv}")]),
        question_always: i18n::word_with(lang, "screen-ask-question-always", &[("tv", "{tv}")]),
        allow: i18n::word(lang, "screen-ask-allow"),
        allow_always: i18n::word(lang, "screen-ask-allow-always"),
        deny: i18n::word(lang, "screen-ask-deny"),
        menu: i18n::word(lang, "screen-ask-menu"),
        first: i18n::word(lang, "screen-ask-first"),
        first_allowed: i18n::word(lang, "screen-ask-first-allowed"),
        every: i18n::word(lang, "screen-ask-every"),
        never: i18n::word(lang, "screen-ask-never"),
        showing: i18n::word_with(lang, "screen-ask-showing", &[("tv", "{tv}")]),
    }
}

pub fn get(lang: Lang) -> &'static Words {
    static ALL: LazyLock<[Words; 3]> = LazyLock::new(|| Lang::ALL.map(of));
    &ALL[lang as usize]
}
