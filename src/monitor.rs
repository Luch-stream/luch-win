//! Why the monitor a show asked for (`--output`, 0 the first) was not found (win/dda.rs). Here, out of the Windows
//! code, so that its tests run anywhere.
//!
//! A Windows session that is not on the screen (disconnected: another user signed in at the console with fast user
//! switching, or a Remote Desktop session closed without signing out) has no monitor attached to its desktop at all:
//! DXGI lists the graphics cards and their outputs, none with AttachedToDesktop. That is the person's situation, not
//! Luch's failure, and not a wrong monitor number.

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

/// Whether to wake the monitor's display now: the capture has had no picture at all yet (DDA gives none while the
/// display is asleep, and setting ES_DISPLAY_REQUIRED does not wake one already off), and it was not woken already.
pub fn wake_display(has_picture: bool, woken: bool) -> bool {
    !has_picture && !woken
}

#[cfg(test)]
mod tests {
    use super::*;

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
