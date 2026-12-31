//! The words of the pages luch-win serves (the web receiver, web/page.html; the presenter view, present/present.js)
//! in JSON files under lang/pages/, one per language, bundled in: each file has a section per page, the same
//! sections and texts as luchd's lang/pages (luch-linux; a test compares them when a checkout is found). A page holds
//! `/*luch:words*/{}` where its words go; every language's file is put there as the page is served,
//! `{"en": {..}, "ru": {..}}`, and the page takes its section in the browser's language, English filling the gaps, as
//! luchd's pages.rs does. Another language is one more file and line here.

use std::sync::LazyLock;

/// The languages bundled in: code and file, English first.
pub const LANGUAGES: &[(&str, &str)] = &[
    ("en", include_str!("../../lang/pages/en.json")),
    ("zh", include_str!("../../lang/pages/zh.json")),
    ("ru", include_str!("../../lang/pages/ru.json")),
    ("uk", include_str!("../../lang/pages/uk.json")),
];

/// Where a page's words go: an empty object until they are put in.
pub const MARK: &str = "/*luch:words*/{}";

/// Every language's words as one script object, `{"en": <en.json>, "ru": <ru.json>, ..}`.
pub fn words() -> &'static str {
    static WORDS: LazyLock<String> = LazyLock::new(|| {
        let parts: Vec<String> = LANGUAGES
            .iter()
            .map(|(code, file)| format!("\"{code}\": {}", file.trim_end()))
            .collect();
        format!("{{{}}}", parts.join(", "))
    });
    &WORDS
}

/// The page `src` with the words in its one mark.
pub fn with_words(src: &str) -> String {
    debug_assert_eq!(src.matches(MARK).count(), 1, "a page has one mark");
    src.replacen(MARK, words(), 1)
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};
    use std::path::PathBuf;

    use serde_json::Value;

    use super::*;

    const PAGES: &[(&str, &str)] = &[
        ("web", include_str!("page.html")),
        ("present", include_str!("../present/present.js")),
    ];

    type Keys = BTreeMap<String, BTreeSet<String>>;

    fn parse(file: &str) -> BTreeMap<String, BTreeMap<String, Value>> {
        serde_json::from_str(file).expect("a language file is JSON of sections of texts")
    }

    fn keys(file: &str) -> Keys {
        parse(file)
            .into_iter()
            .map(|(page, texts)| (page, texts.into_keys().collect()))
            .collect()
    }

    #[test]
    fn every_language_has_every_text_of_every_page() {
        let english = keys(LANGUAGES[0].1);
        for (code, file) in LANGUAGES {
            assert_eq!(keys(file), english, "{code}.json");
            for (page, texts) in parse(file) {
                for (key, text) in texts {
                    let text = text
                        .as_str()
                        .unwrap_or_else(|| panic!("{code} {page}.{key} is text"));
                    // Put into a <script> as it is: no "</script>" can end it early.
                    assert!(!text.contains('<'), "{code} {page}.{key} has a <");
                }
            }
        }
    }

    /// Each page has its mark once, and the texts it reads (`T.key`) are English's of its section.
    #[test]
    fn the_pages_read_the_texts_english_has() {
        let english = parse(LANGUAGES[0].1);
        for (page, src) in PAGES {
            assert_eq!(src.matches(MARK).count(), 1, "{page}");
            let used: BTreeSet<String> = src
                .match_indices("T.")
                .filter(|(at, _)| {
                    let before = src[..*at].chars().next_back();
                    !before.is_some_and(|c| c.is_alphanumeric() || "_$.".contains(c))
                })
                .map(|(at, _)| {
                    src[at + 2..]
                        .chars()
                        .take_while(|c| c.is_ascii_alphanumeric())
                        .collect()
                })
                .filter(|k: &String| !k.is_empty())
                .collect();
            let known: BTreeSet<String> = english[*page].keys().cloned().collect();
            assert!(
                used.is_subset(&known),
                "{page} reads {:?}",
                used.difference(&known)
            );
            assert!(!used.is_empty(), "{page}");
        }
    }

    #[test]
    fn the_web_receiver_is_served_with_its_words() {
        assert!(super::super::page().contains(words()) && !super::super::page().contains(MARK));
    }

    #[test]
    fn the_words_go_in_as_the_files_say() {
        let page = with_words("const TEXTS = /*luch:words*/{};");
        let words: Value =
            serde_json::from_str(&page["const TEXTS = ".len()..page.len() - 1]).unwrap();
        for (code, file) in LANGUAGES {
            assert_eq!(words[code], serde_json::from_str::<Value>(file).unwrap());
        }
        assert_eq!(words.as_object().unwrap().len(), LANGUAGES.len());
    }

    /// The luch-linux checkout: LUCH_LINUX, or luch-linux next to this repository.
    fn luch_linux() -> Option<PathBuf> {
        let next = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../luch-linux");
        std::env::var_os("LUCH_LINUX")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .into_iter()
            .chain([next])
            .find(|p| p.join("luchd/src").is_dir())
    }

    /// The same languages, pages and texts as luchd's lang/pages (the words may differ: luch-win says "Luch", not
    /// "luchd", and draws the slides itself).
    #[test]
    fn the_texts_are_luchds() {
        let Some(linux) = luch_linux() else {
            eprintln!("no luch-linux checkout (set LUCH_LINUX): not compared");
            return;
        };
        let dir = linux.join("luchd/lang/pages");
        if !dir.is_dir() {
            eprintln!("this luch-linux has no luchd/lang/pages: not compared");
            return;
        }
        let mut codes: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| {
                let name = e.unwrap().file_name().into_string().unwrap();
                name.strip_suffix(".json").map(str::to_string)
            })
            .collect();
        codes.sort_by_key(|c| (c != "en", c.clone()));
        let ours: Vec<&str> = LANGUAGES.iter().map(|l| l.0).collect();
        assert_eq!(ours, codes, "the languages of luchd/lang/pages");
        for (code, file) in LANGUAGES {
            let theirs = std::fs::read_to_string(dir.join(format!("{code}.json"))).unwrap();
            assert_eq!(keys(file), keys(&theirs), "{code}.json and luchd's");
        }
    }
}
