//! luch-win's words in Fluent files under lang/, one per language, bundled in (luch-i18n, shared with luch-linux's
//! luchd, luch-gui and luch-recv). English is complete and fills the gaps of the others. The language is lang.rs's:
//! Windows' display language. Another language is one more file and line here, and in `Lang`.
//!
//! The tables of words (words/, tvs/words.rs, report_words.rs) are made once per language and live as long as the
//! program. Their texts with blanks keep the blanks the code fills (`{tv}`, `{}`...): the files name them as Fluent
//! arguments (`{ $tv }`), and a table puts the blank back in their place.
//!
//! The receiver's own screen (receiver/no_picture.rs) has a catalog of its own, lang/screen/: it speaks one more
//! language, Italian, as luch-recv's does.

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};

use luch_i18n::{Catalog, Languages};

use crate::lang::Lang;

/// The languages of the tray, the windows and the notifications: code and file, English first.
pub const LANGUAGES: Languages = &[
    ("en", include_str!("../lang/en.ftl")),
    ("zh", include_str!("../lang/zh.ftl")),
    ("ru", include_str!("../lang/ru.ftl")),
    ("uk", include_str!("../lang/uk.ftl")),
];

/// The languages of the receiver's screen, the sender's person's (receive.rs `lang`): code and file, English first.
pub const SCREEN_LANGUAGES: Languages = &[
    ("en", include_str!("../lang/screen/en.ftl")),
    ("zh", include_str!("../lang/screen/zh.ftl")),
    ("ru", include_str!("../lang/screen/ru.ftl")),
    ("uk", include_str!("../lang/screen/uk.ftl")),
    ("it", include_str!("../lang/screen/it.ftl")),
];

fn catalog() -> &'static Catalog {
    static CATALOG: LazyLock<Catalog> = LazyLock::new(|| Catalog::new(LANGUAGES));
    &CATALOG
}

/// The text `id` in `lang`.
pub fn t(lang: Lang, id: &str) -> String {
    catalog().text(lang.code(), id, &[])
}

/// The text `id` in `lang`, its `{ $arguments }` filled from `args`.
pub fn tf(lang: Lang, id: &str, args: &[(&str, &str)]) -> String {
    catalog().text(lang.code(), id, args)
}

/// The text `id` in `lang`, made once and kept for as long as the program runs: for the tables of words.
pub fn word(lang: Lang, id: &'static str) -> &'static str {
    word_with(lang, id, &[])
}

/// As `word`, its arguments filled from `args`: the same for every call with this id (the blanks a table keeps).
pub fn word_with(lang: Lang, id: &'static str, args: &[(&str, &str)]) -> &'static str {
    static MADE: LazyLock<Mutex<HashMap<(Lang, &'static str), &'static str>>> =
        LazyLock::new(Default::default);
    let mut made = MADE.lock().unwrap_or_else(|e| e.into_inner());
    made.entry((lang, id))
        .or_insert_with(|| Box::leak(tf(lang, id, args).into_boxed_str()))
}

/// The text `id` on the receiver's screen in the language `code` ("it"; one not bundled reads English), its
/// arguments filled from `args`.
pub fn screen(code: &str, id: &str, args: &[(&str, &str)]) -> String {
    static CATALOG: LazyLock<Catalog> = LazyLock::new(|| Catalog::new(SCREEN_LANGUAGES));
    CATALOG.text(code, id, args)
}

#[cfg(test)]
mod tests {
    use luch_i18n::check;

    use super::*;

    /// As `check::complete`, but for its rule against the long dash: some Russian and Ukrainian texts here have one,
    /// as they had before they moved into the files.
    fn complete(languages: Languages) {
        let english = check::messages(languages[0].1);
        for (code, source) in languages {
            assert_eq!(check::messages(source), english, "{code} and en differ");
        }
    }

    #[test]
    fn every_language_has_every_text_with_the_same_arguments() {
        complete(LANGUAGES);
        complete(SCREEN_LANGUAGES);
        // Every language of the tray has its file.
        let codes: Vec<&str> = LANGUAGES.iter().map(|l| l.0).collect();
        assert_eq!(codes, Lang::ALL.map(Lang::code));
    }

    /// The tests read the sources: on the Windows test machine they are not there (the tests are built on Linux).
    #[cfg(not(windows))]
    #[test]
    fn the_code_and_english_name_the_same_texts() {
        let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let calls = ["i18n::t(", "i18n::tf(", "i18n::word(", "i18n::word_with("];
        assert_eq!(
            check::ids_in_code(&src, &calls),
            check::english_ids(LANGUAGES)
        );
        assert_eq!(
            check::ids_in_code(&src, &["i18n::screen("]),
            check::english_ids(SCREEN_LANGUAGES)
        );
    }

    #[test]
    fn a_text_is_made_once_and_its_blanks_stay() {
        let a = word_with(Lang::Ru, "tray-update-to", &[("version", "{v}")]);
        assert_eq!(a, "Обновить до {v}");
        assert!(std::ptr::eq(a, word(Lang::Ru, "tray-update-to")));
        assert_eq!(
            tf(Lang::Uk, "show-stopped-by", &[("who", "{ $x }")]),
            "{ $x } зупинив(-ла) показ"
        );
        assert_eq!(
            screen("de", "no-picture-screen-off", &[("who", "X")]),
            screen("en", "no-picture-screen-off", &[("who", "X")])
        );
    }
}
