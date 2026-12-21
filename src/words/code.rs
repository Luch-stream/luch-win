//! The words of the code window (win/code.rs), in lang/*.ftl (`code-*`), in the language Windows speaks (lang.rs).

use std::sync::LazyLock;

use crate::i18n;
use crate::lang::Lang;

#[derive(Debug)]
pub struct Words {
    pub allow_first: &'static str,
    pub allow_only: &'static str,
    pub the_tv: &'static str,
    pub title: &'static str,
    pub prompt: &'static str,
    pub hint: &'static str,
    pub cancel: &'static str,
}

/// The words in `lang`, from lang/*.ftl.
fn of(lang: Lang) -> Words {
    Words {
        allow_first: i18n::word(lang, "code-allow-first"),
        allow_only: i18n::word(lang, "code-allow-only"),
        the_tv: i18n::word(lang, "code-the-tv"),
        title: i18n::word(lang, "code-title"),
        prompt: i18n::word(lang, "code-prompt"),
        hint: i18n::word(lang, "code-hint"),
        cancel: i18n::word(lang, "code-cancel"),
    }
}

pub fn get(lang: Lang) -> &'static Words {
    static ALL: LazyLock<[Words; 3]> = LazyLock::new(|| Lang::ALL.map(of));
    &ALL[lang as usize]
}
