//! Why the monitor a show asked for (`--output`, 0 the first) was not found (win/dda.rs). Here, out of the Windows
//! code, so that its tests run anywhere.
//!
//! A Windows session that is not on the screen (disconnected: another user signed in at the console with fast user
//! switching, or a Remote Desktop session closed without signing out) has no monitor attached to its desktop at all:
//! DXGI lists the graphics cards and their outputs, none with AttachedToDesktop. That is the person's situation, not
//! Luch's failure, and not a wrong monitor number.

use crate::lang::Lang;

/// Said when this session has no monitor at all.
pub const NOT_SHOWN: &str =
    "this PC's screen is not shown in this session: it is locked or another user is signed in";

/// Said when monitors are there but not this many.
pub const NO_SUCH_MONITOR: &str = "no such monitor";

/// Why monitor `index` is not there, with `attached` monitors attached to this session's desktop.
pub fn missing(index: u32, attached: u32) -> &'static str {
    if attached == 0 {
        NOT_SHOWN
    } else {
        debug_assert!(index >= attached);
        NO_SUCH_MONITOR
    }
}

/// Whether the capture could not be opened because the screen is out of this session's reach for now, not for good:
/// the secure desktop of a UAC prompt or the lock screen, which only SYSTEM duplicates ("DuplicateOutput: Access is
/// denied (0x80070005)", LUCH-75), a mode change still going (0x887A0025, LUCH-9U), the output not available yet
/// (0x887A0022), the session disconnected (0x887A0028) or with no monitor of its own (`NOT_SHOWN`). A show that was
/// already going waits for it (pipeline::pump); one that starts so is refused as before.
pub fn away(error: &str) -> bool {
    [
        "0x80070005",
        "0x887A0025",
        "0x887A0022",
        "0x887A0028",
        NOT_SHOWN,
    ]
    .iter()
    .any(|c| error.contains(c))
}

/// Whether to wake the monitor's display now: the capture has had no picture at all yet (DDA gives none while the
/// display is asleep, and setting ES_DISPLAY_REQUIRED does not wake one already off), and it was not woken already.
pub fn wake_display(has_picture: bool, woken: bool) -> bool {
    !has_picture && !woken
}

/// What the sender's capture shows now, for `sender_stats`' `capture` (PROTOCOL.md 4, "When sound comes and no
/// picture"): the screen, the one shared window off the screen (minimized), or the screen off (its display asleep,
/// the session locked or another user's).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Capture {
    Screen,
    AppHidden,
    ScreenOff,
}

impl Capture {
    pub fn wire(self) -> &'static str {
        match self {
            Capture::Screen => "screen",
            Capture::AppHidden => "app_hidden",
            Capture::ScreenOff => "screen_off",
        }
    }

    /// From what Windows says: the shared window minimized, the display off, the input desktop not this session's
    /// (locked, a UAC prompt, another user at the console). A hidden window first, as on Android.
    pub fn of(window_hidden: bool, display_off: bool, locked: bool) -> Capture {
        if window_hidden {
            Capture::AppHidden
        } else if display_off || locked {
            Capture::ScreenOff
        } else {
            Capture::Screen
        }
    }
}

/// When the person is told that the shared window went off the screen (the TV gets the sound alone): once it has
/// been hidden this long, so a moment's switching is not said.
pub const HIDDEN_SAID_AFTER_MS: u64 = 1000;

/// Whether to tell the person now: hidden since `since` (ms), not told yet in this hiding.
pub fn tell_hidden(since: Option<u64>, now: u64, told: bool) -> bool {
    !told && since.is_some_and(|s| now.saturating_sub(s) >= HIDDEN_SAID_AFTER_MS)
}

/// The words the person reads when the one shared window goes off the screen (Android's cast_app_hidden).
pub fn hidden_words(tv: &str, lang: Lang) -> String {
    match lang {
        Lang::Ru => format!(
            "На «{tv}» показывается одно окно, а сейчас оно свёрнуто: ТВ получает только звук. Разверните это окно \
             или в следующий раз выберите весь экран."
        ),
        Lang::Uk => format!(
            "На «{tv}» показується одне вікно, а зараз воно згорнуте: ТБ отримує лише звук. Розгорніть це вікно або \
             наступного разу виберіть увесь екран."
        ),
        Lang::En => format!(
            "Only one window is shown on \u{201c}{tv}\u{201d}, and it is minimized now: the TV gets its sound alone. \
             Open that window again, or share the whole screen next time."
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// sender_stats' capture, as the schema names it.
    #[test]
    fn the_capture_is_named_as_the_protocol_says() {
        assert_eq!(Capture::of(false, false, false).wire(), "screen");
        assert_eq!(Capture::of(true, false, false).wire(), "app_hidden");
        assert_eq!(
            Capture::of(true, true, true),
            Capture::AppHidden,
            "the window first"
        );
        assert_eq!(Capture::of(false, true, false).wire(), "screen_off");
        assert_eq!(Capture::of(false, false, true).wire(), "screen_off");
    }

    #[test]
    fn the_hidden_window_is_told_with_the_tvs_name() {
        assert!(hidden_words("Living room", Lang::En).contains("\u{201c}Living room\u{201d}"));
        assert!(hidden_words("Гостиная", Lang::Ru).contains("«Гостиная»"));
        assert!(hidden_words("Вітальня", Lang::Uk).contains("«Вітальня»"));
    }

    /// A window hidden for a moment is not said; one still hidden a second later is, once.
    #[test]
    fn a_hidden_window_is_said_after_a_second_once() {
        assert!(!tell_hidden(None, 5000, false));
        assert!(!tell_hidden(Some(5000), 5999, false));
        assert!(tell_hidden(Some(5000), 6000, false));
        assert!(!tell_hidden(Some(5000), 9000, true));
    }

    /// LUCH-?: "monitor 0: no such monitor (0x887A0026)" from a session another user's took the screen from.
    #[test]
    fn a_session_without_monitors_is_not_shown_not_a_wrong_number() {
        assert_eq!(missing(0, 0), NOT_SHOWN);
        assert_eq!(missing(1, 0), NOT_SHOWN);
        let said = format!("monitor 0: {} (0x887A0026)", missing(0, 0));
        assert!(crate::pair::persons_answer(&said), "{said}");
    }

    /// Seen on the test PC: its monitor asleep, "DuplicateOutput1: ok, but no picture (0x887A0027)" and a show to the
    /// TV stayed black, as nothing on the desktop changed.
    #[test]
    fn a_display_asleep_at_the_start_is_woken_once() {
        assert!(wake_display(false, false));
        assert!(!wake_display(false, true), "once");
        assert!(
            !wake_display(true, false),
            "a still screen that gave its picture is left alone"
        );
    }

    /// LUCH-75, LUCH-9U: the errors of a UAC prompt, the lock screen and a mode change are waited out; a GPU gone
    /// or a monitor unplugged is not.
    #[test]
    fn a_screen_out_of_reach_for_now_is_told_from_one_gone() {
        assert!(away("DuplicateOutput: Отказано в доступе. (0x80070005)"));
        assert!(away("DuplicateOutput: Access is denied. (0x80070005)"));
        assert!(away("DuplicateOutput: … (0x887A0025)"));
        assert!(away(&format!("monitor 0: {NOT_SHOWN} (0x887A0026)")));
        assert!(
            !away("DuplicateOutput: … (0x887A0005)"),
            "the GPU went away"
        );
        assert!(!away(&format!("monitor 1: {NO_SUCH_MONITOR} (0x887A0026)")));
        assert!(!away("CreateTexture2D: E_OUTOFMEMORY (0x8007000E)"));
    }

    #[test]
    fn a_number_past_the_monitors_is_no_such_monitor() {
        assert_eq!(missing(2, 2), NO_SUCH_MONITOR);
        assert_eq!(missing(5, 1), NO_SUCH_MONITOR);
        // That one is reported: a number the program picked wrong.
        assert!(!crate::pair::persons_answer(&format!(
            "monitor 2: {NO_SUCH_MONITOR} (0x887A0026)"
        )));
    }
}
