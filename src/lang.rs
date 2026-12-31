//! The language Luch speaks to its person: Windows' display language when it is Simplified Chinese, Russian or
//! Ukrainian, else English.

/// A language the tray, the windows and the notifications have their words in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Lang {
    En,
    Zh,
    Ru,
    Uk,
}

impl Lang {
    pub const ALL: [Lang; 4] = [Lang::En, Lang::Zh, Lang::Ru, Lang::Uk];

    /// The language for a Windows LANGID, by its primary language (the low 10 bits): LANG_CHINESE 0x04,
    /// LANG_RUSSIAN 0x19, LANG_UKRAINIAN 0x22. Only Simplified Chinese (sublang 0x02 zh-CN, 0x04 zh-SG)
    /// has its own words; Traditional Chinese falls back to English.
    pub fn of_windows(id: u16) -> Lang {
        match id & 0x3FF {
            0x04 if matches!(id >> 10, 0x02 | 0x04) => Lang::Zh,
            0x19 => Lang::Ru,
            0x22 => Lang::Uk,
            _ => Lang::En,
        }
    }

    /// Its key in ways.json.
    pub fn code(self) -> &'static str {
        match self {
            Lang::En => "en",
            Lang::Zh => "zh",
            Lang::Ru => "ru",
            Lang::Uk => "uk",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_windows_language_is_told_by_its_primary_language() {
        assert_eq!(Lang::of_windows(0x0409), Lang::En); // en-US
        assert_eq!(Lang::of_windows(0x0804), Lang::Zh); // zh-CN
        assert_eq!(Lang::of_windows(0x1004), Lang::Zh); // zh-SG
        assert_eq!(Lang::of_windows(0x0404), Lang::En); // zh-TW: no words of its own
        assert_eq!(Lang::of_windows(0x0419), Lang::Ru); // ru-RU
        assert_eq!(Lang::of_windows(0x0819), Lang::Ru); // ru-MD
        assert_eq!(Lang::of_windows(0x0422), Lang::Uk); // uk-UA
        assert_eq!(Lang::of_windows(0x0423), Lang::En); // be-BY: no words of its own
        assert_eq!(Lang::ALL.map(Lang::code), ["en", "zh", "ru", "uk"]);
    }
}
