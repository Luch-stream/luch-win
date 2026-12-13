//! The words of "Report a Problem…" (win/report_form.rs) in every language the app speaks (lang.rs): kept apart
//! from the window so that the tests check them against luch-parity's spec/report_send.json on any system.

use crate::lang::Lang;
use crate::report::Sent;

/// The form's words.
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

const EN: Words = Words {
    menu: "Report a Problem…",
    title: "Report a problem",
    what: "What went wrong?",
    tv: "The TV {tv} is reporting a problem: describe it here",
    attach: "Attach Files…",
    send: "Send",
    save: "Save",
    cancel: "Cancel",
    no_files: "No files attached. The TVs' logs go with it.",
    sending: "Sending the report…",
    failed: "The report was not sent",
    thanks: "Thanks for the feedback!",
    thanks_number: "Report number: {number}",
    cannot_send: "This build can't send reports. Save the file and send it to us yourself.",
    files_not_sent: "These files did not go with it:",
    thanks_later: "It will be sent by itself as soon as the server can be reached.",
    close: "Close",
    delivered: "Report {number} delivered",
    given_up: "Report {number} could not be delivered: {why}",
    refused: "Not sent: {why}. The report is saved in this folder: send the file to us yourself.",
};

const RU: Words = Words {
    menu: "Сообщить о проблеме…",
    title: "Сообщить о проблеме",
    what: "Что пошло не так?",
    tv: "ТВ {tv} сообщает о проблеме: опишите её здесь",
    attach: "Приложить файлы…",
    send: "Отправить",
    save: "Сохранить",
    cancel: "Отмена",
    no_files: "Файлов нет. Журналы ТВ уйдут вместе с отчётом.",
    sending: "Отчёт отправляется…",
    failed: "Отчёт не отправлен",
    thanks: "Спасибо за отзыв!",
    thanks_number: "Номер отчёта: {number}",
    cannot_send: "Эта сборка не умеет отправлять отчёты. Сохраните файл и пришлите его нам сами.",
    files_not_sent: "Эти файлы не ушли с ним:",
    thanks_later: "Он отправится сам, как только сервер станет доступен.",
    close: "Закрыть",
    delivered: "Отчёт {number} доставлен",
    given_up: "Отчёт {number} не удалось доставить: {why}",
    refused: "Не отправлено: {why}. Отчёт сохранён в этой папке: пришлите файл нам сами.",
};

const UK: Words = Words {
    menu: "Повідомити про проблему…",
    title: "Повідомити про проблему",
    what: "Що пішло не так?",
    tv: "ТБ {tv} повідомляє про проблему: опишіть її тут",
    attach: "Додати файли…",
    send: "Надіслати",
    save: "Зберегти",
    cancel: "Скасувати",
    no_files: "Файли не додано. Журнали ТБ буде надіслано разом зі звітом.",
    sending: "Надсилаю звіт…",
    failed: "Звіт не надіслано",
    thanks: "Дякуємо за відгук!",
    thanks_number: "Номер звіту: {number}",
    cannot_send: "Ця збірка не вміє надсилати звіти. Збережіть файл і надішліть його нам самі.",
    files_not_sent: "Ці файли не пішли з ним:",
    thanks_later: "Він надішлеться сам, щойно сервер стане доступним.",
    close: "Закрити",
    delivered: "Звіт {number} доставлено",
    given_up: "Звіт {number} не вдалося доставити: {why}",
    refused: "Не надіслано: {why}. Звіт збережено в цій теці: надішліть файл нам самі.",
};

pub fn words(lang: Lang) -> &'static Words {
    match lang {
        Lang::En => &EN,
        Lang::Ru => &RU,
        Lang::Uk => &UK,
    }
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
