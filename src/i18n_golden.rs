//! A one-off check (luch-linux #31): every text in every language, as the code says it, written to $GOLDEN_OUT, to
//! compare the words before and after they moved into Fluent files.

use crate::lang::Lang;

fn dump() -> String {
    let mut out = String::new();
    let mut put = |k: String, v: &dyn std::fmt::Debug| out.push_str(&format!("{k} = {v:#?}\n"));
    for lang in Lang::ALL {
        let l = format!("{lang:?}");
        put(format!("{l} tray"), crate::words::tray::get(lang));
        put(format!("{l} web"), crate::words::web::get(lang));
        put(format!("{l} receive"), crate::words::receive::get(lang));
        put(
            format!("{l} screen_ask"),
            crate::words::screen_ask::get(lang),
        );
        put(format!("{l} code"), crate::words::code::get(lang));
        put(format!("{l} tvs"), crate::tvs::words::get(lang));
        put(format!("{l} report"), crate::report_words::words(lang));
        let mut s = crate::report::Sent {
            number: "LUCH-1".into(),
            report: String::new(),
            event_id: String::new(),
            files: Vec::new(),
        };
        put(
            format!("{l} report sent"),
            &crate::report_words::words(lang).sent(&s),
        );
        s.files.push(crate::report::FileSent {
            name: "a.mp4".into(),
            title: "a.mp4".into(),
            way: luch_proto::report_files::Way::Upload,
            bytes: None,
            sent: false,
            error: Some("too big".into()),
        });
        put(
            format!("{l} report sent files"),
            &crate::report_words::words(lang).sent(&s),
        );
        // tvs::words::pair_step, every kind at a few steps.
        for (error, ap) in [
            ("X: the TV did not show a code: 500 (pin-start)", false),
            ("X: it is busy pairing with another device (M2)", false),
            ("X: it does not pair now (M2)", false),
            ("X: the TV did not start the pairing: no salt (M2)", false),
            ("X: the TV could not prove it knows the code (M4)", false),
            (
                "X: the TV did not confirm itself at the last step: none (M6)",
                false,
            ),
            ("X no longer knows this PC: not the one (V2)", false),
            ("X: the TV answered out of turn (M6)", true),
            ("X: the TV answered out of turn (M6)", false),
            ("X: the code or password is wrong (M4)", true),
        ] {
            put(
                format!("{l} pair_step {error} {ap}"),
                &crate::tvs::words::pair_step(error, lang, ap),
            );
        }
        // handover.
        put(format!("{l} move_to"), &crate::handover::move_to(lang));
        put(
            format!("{l} moving_already"),
            &crate::handover::moving_already(lang),
        );
        for r in [
            crate::handover::NO_VIDEO,
            crate::handover::NO_SCREEN,
            crate::handover::NO_SOUND,
            "other",
        ] {
            let item = crate::handover::Item {
                id: "x".into(),
                label: format!("Hall — {r}"),
                enabled: false,
                reason: Some(if r == "other" { "other" } else { r }),
            };
            put(
                format!("{l} item_label {r}"),
                &crate::handover::item_label(&item, lang),
            );
        }
        let item = crate::handover::Item {
            id: "x".into(),
            label: "Hall".into(),
            enabled: true,
            reason: None,
        };
        put(
            format!("{l} item_label none"),
            &crate::handover::item_label(&item, lang),
        );
        for why in [
            "it did not start",
            "it did not start within 30 s",
            "it was not allowed on the TV",
            "the TV is busy",
            "the TV could not start it",
            "the TV cannot play this picture",
            "the TV refused it",
            "nobody answered on the TV",
            "the TV does not answer",
            "no code was entered",
            "the TV cannot show this screen",
            "something else",
        ] {
            for s in [
                format!("Could not move to Den: {why}. Still on Hall."),
                format!("Could not move to Den: {why}."),
            ] {
                put(format!("{l} said {s}"), &crate::handover::said(&s, lang));
            }
        }
        for s in ["Moved to Den", "Something else", "Could not move to Den"] {
            put(format!("{l} said {s}"), &crate::handover::said(s, lang));
        }
        // show.
        for who in ["Phone", ""] {
            put(
                format!("{l} stopped_text {who}"),
                &crate::show::stopped_text(who, lang),
            );
        }
        for label in [
            "Previous",
            "Play",
            "Pause",
            "Back 10 s",
            "Forward 10 s",
            "Next",
            "Stop the show",
            "Other",
        ] {
            let b = luch_proto::show::Button {
                do_: "x",
                by: None,
                label,
            };
            put(
                format!("{l} show label {label}"),
                &crate::show::label(&b, lang),
            );
        }
        // cast.
        for e in [crate::cast::NOBODY_OPENED, "other"] {
            put(format!("{l} cast said {e}"), &crate::cast::said(e, lang));
        }
        for reason in [
            Some("screen_not_shown"),
            Some("stopped_elsewhere"),
            Some("back"),
            None,
        ] {
            for by in [Some("Phone"), None] {
                put(
                    format!("{l} ended_text {reason:?} {by:?}"),
                    &crate::cast::ended_text(reason, by, lang),
                );
            }
            put(
                format!("{l} ended_words {reason:?}"),
                &crate::cast::ended_words(reason, lang),
            );
        }
        // monitor, input.
        put(
            format!("{l} hidden_words"),
            &crate::monitor::hidden_words("Den", lang),
        );
        for c in [
            crate::input::Cannot::Elevated(None),
            crate::input::Cannot::Elevated(Some("regedit.exe".into())),
            crate::input::Cannot::SecureDesktop,
        ] {
            put(format!("{l} cannot {c:?}"), &c.words("Den", lang));
        }
    }
    use crate::receiver::no_picture::{words, Why};
    for lang in ["en", "ru", "uk", "it", "de", ""] {
        for why in [
            Why::AppHidden,
            Why::ScreenOff,
            Why::NotMade,
            Why::NotArriving,
            Why::Unknown,
        ] {
            put(
                format!("{lang} no_picture {why:?}"),
                &words(why, "Pixel", lang),
            );
        }
    }
    out
}

#[test]
fn golden() {
    if let Some(path) = std::env::var_os("GOLDEN_OUT") {
        std::fs::write(path, dump()).unwrap();
    }
}
