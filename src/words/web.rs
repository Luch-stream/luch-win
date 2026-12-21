//! The web receiver's words (win/web.rs): its menu, the question about a new browser, in lang/*.ftl (`web-*`), in the
//! language Windows speaks (lang.rs).

use std::sync::LazyLock;

use crate::i18n;
use crate::lang::Lang;

#[derive(Debug)]
pub struct Words {
    pub title: &'static str,
    pub on: &'static str,
    pub open_on_tv: &'static str,
    pub no_network: &'static str,
    pub copy: &'static str,
    pub qr: &'static str,
    pub show_on: &'static str,
    pub allowed: &'static str,
    pub forget: &'static str,
    pub ask_title: &'static str,
    pub ask_text: &'static str,
    pub allow: &'static str,
    pub deny: &'static str,
    pub failed: &'static str,
    pub came: &'static str,
}

/// The words in `lang`, from lang/*.ftl.
fn of(lang: Lang) -> Words {
    Words {
        title: i18n::word(lang, "web-title"),
        on: i18n::word(lang, "web-on"),
        open_on_tv: i18n::word(lang, "web-open-on-tv"),
        no_network: i18n::word(lang, "web-no-network"),
        copy: i18n::word(lang, "web-copy"),
        qr: i18n::word(lang, "web-qr"),
        show_on: i18n::word(lang, "web-show-on"),
        allowed: i18n::word(lang, "web-allowed"),
        forget: i18n::word(lang, "web-forget"),
        ask_title: i18n::word(lang, "web-ask-title"),
        ask_text: i18n::word(lang, "web-ask-text"),
        allow: i18n::word(lang, "web-allow"),
        deny: i18n::word(lang, "web-deny"),
        failed: i18n::word(lang, "web-failed"),
        came: i18n::word(lang, "web-came"),
    }
}

pub fn get(lang: Lang) -> &'static Words {
    static ALL: LazyLock<[Words; 3]> = LazyLock::new(|| Lang::ALL.map(of));
    &ALL[lang as usize]
}
