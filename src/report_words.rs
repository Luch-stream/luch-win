//! The words of "Report a Problem…" (win/report_form.rs) in every language the app speaks (lang.rs): kept apart
//! from the window so that the tests check them against luch-parity's spec/report_send.json on any system.
//! The texts are in lang/*.ftl (`report-*`).

use std::sync::LazyLock;

use crate::i18n;
use crate::lang::Lang;
use crate::report::Sent;

/// The form's words.
#[derive(Debug)]
pub struct Words {
    pub menu: &'static str,
    pub title: &'static str,
    pub what: &'static str,
    pub tv: &'static str,
    pub attach: &'static str,
    pub send: &'static str,
    pub save: &'static str,
    pub cancel: &'static str,
    pub no_files: &'static str,
    pub sending: &'static str,
    pub failed: &'static str,
    /// Once the report is in.
    pub thanks: &'static str,
    /// Under the thanks; `{number}`: LUCH-….
    pub thanks_number: &'static str,
    /// A build that sends nothing (LUCH_REPORT_DSN empty): what Save gives instead.
    pub cannot_send: &'static str,
    /// Before the files that did not go with it.
    pub files_not_sent: &'static str,
    /// Under the thanks when the report waits to go by itself (report/queue.rs): no number yet.
    pub thanks_later: &'static str,
    /// The end window's one button.
    pub close: &'static str,
    /// A notification once a waiting report is in; `{number}`: LUCH-….
    pub delivered: &'static str,
    /// A notification for a waiting report given up; `{number}`, `{why}`.
    pub given_up: &'static str,
    /// The report was refused (not to be tried later): where its zip is kept, `{why}`.
    pub refused: &'static str,
}

/// The words in `lang`, from lang/*.ftl.
fn of(lang: Lang) -> Words {
    Words {
        menu: i18n::word(lang, "report-menu"),
        title: i18n::word(lang, "report-title"),
        what: i18n::word(lang, "report-what"),
        tv: i18n::word_with(lang, "report-tv", &[("tv", "{tv}")]),
        attach: i18n::word(lang, "report-attach"),
        send: i18n::word(lang, "report-send"),
        save: i18n::word(lang, "report-save"),
        cancel: i18n::word(lang, "report-cancel"),
        no_files: i18n::word(lang, "report-no-files"),
        sending: i18n::word(lang, "report-sending"),
        failed: i18n::word(lang, "report-failed"),
        thanks: i18n::word(lang, "report-thanks"),
        thanks_number: i18n::word_with(lang, "report-thanks-number", &[("number", "{number}")]),
        cannot_send: i18n::word(lang, "report-cannot-send"),
        files_not_sent: i18n::word(lang, "report-files-not-sent"),
        thanks_later: i18n::word(lang, "report-thanks-later"),
        close: i18n::word(lang, "report-close"),
        delivered: i18n::word_with(lang, "report-delivered", &[("number", "{number}")]),
        given_up: i18n::word_with(
            lang,
            "report-given-up",
            &[("number", "{number}"), ("why", "{why}")],
        ),
        refused: i18n::word_with(lang, "report-refused", &[("why", "{why}")]),
    }
}

pub fn words(lang: Lang) -> &'static Words {
    static ALL: LazyLock<[Words; 3]> = LazyLock::new(|| Lang::ALL.map(of));
    &ALL[lang as usize]
}

impl Words {
    /// Under the thanks: the report's number, then the files that did not go and why.
    pub fn sent(&self, s: &Sent) -> String {
        let mut t = self.thanks_number.replace("{number}", &s.number);
        let not = s.not_sent();
        if !not.is_empty() {
            t.push_str(&format!("\n\n{}", self.files_not_sent));
            for (name, why) in not {
                t.push_str(&format!("\n{name}: {why}"));
            }
        }
        t
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    #[test]
    fn the_words_are_luch_parity_s_in_every_language() {
        let spec: Value = serde_json::from_str(include_str!("report_send_cases.json")).unwrap();
        for lang in Lang::ALL {
            let w = words(lang);
            let code = lang.code();
            for (key, ours) in [
                ("send", w.send),
                ("thanks", w.thanks),
                ("thanks_number", w.thanks_number),
                ("cannot_send", w.cannot_send),
                ("thanks_later", w.thanks_later),
                ("close", w.close),
            ] {
                assert_eq!(ours, spec["strings"][key][code], "{key} in {code}");
            }
        }
    }

    #[test]
    fn the_thanks_says_the_number_and_what_did_not_go() {
        let mut s = Sent {
            number: "LUCH-7F3C0A1B".into(),
            report: String::new(),
            event_id: String::new(),
            files: Vec::new(),
        };
        assert_eq!(words(Lang::Ru).sent(&s), "Номер отчёта: LUCH-7F3C0A1B");
        s.files.push(crate::report::FileSent {
            name: "video.mp4".into(),
            title: "video.mp4".into(),
            way: luch_proto::report_files::Way::Upload,
            bytes: None,
            sent: false,
            error: Some("too big".into()),
        });
        assert_eq!(
            words(Lang::En).sent(&s),
            "Report number: LUCH-7F3C0A1B\n\nThese files did not go with it:\nvideo.mp4: too big"
        );
    }
}
