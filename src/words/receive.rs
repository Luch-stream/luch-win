//! The words of this PC as a receiver (win/receive.rs): its questions and notifications, in lang/*.ftl (`receive-*`),
//! in the language Windows speaks (lang.rs).

use std::sync::LazyLock;

use crate::i18n;
use crate::lang::Lang;

/// The words the person reads, in the language Windows speaks (lang.rs).
#[derive(Debug)]
pub struct Words {
    pub allow: &'static str,
    pub deny: &'static str,
    pub wants_show: &'static str,
    pub wants_pair: &'static str,
    pub allowed: &'static str,
    pub paired: &'static str,
    pub refused: &'static str,
    pub showing: &'static str,
    pub playing: &'static str,
    pub ended: &'static str,
    pub control_on: &'static str,
    pub control_off: &'static str,
    pub title_control: &'static str,
    pub title_paused: &'static str,
}

/// The words in `lang`, from lang/*.ftl.
fn of(lang: Lang) -> Words {
    Words {
        allow: i18n::word(lang, "receive-allow"),
        deny: i18n::word(lang, "receive-deny"),
        wants_show: i18n::word(lang, "receive-wants-show"),
        wants_pair: i18n::word(lang, "receive-wants-pair"),
        allowed: i18n::word(lang, "receive-allowed"),
        paired: i18n::word(lang, "receive-paired"),
        refused: i18n::word(lang, "receive-refused"),
        showing: i18n::word(lang, "receive-showing"),
        playing: i18n::word(lang, "receive-playing"),
        ended: i18n::word(lang, "receive-ended"),
        control_on: i18n::word(lang, "receive-control-on"),
        control_off: i18n::word(lang, "receive-control-off"),
        title_control: i18n::word(lang, "receive-title-control"),
        title_paused: i18n::word(lang, "receive-title-paused"),
    }
}

pub fn get(lang: Lang) -> &'static Words {
    static ALL: LazyLock<[Words; 3]> = LazyLock::new(|| Lang::ALL.map(of));
    &ALL[lang as usize]
}
