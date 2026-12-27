//! This PC's sound when its capture breaks off or does not open: tried again until it works, with silence on the
//! TV meanwhile, so that a show with a picture goes on without sound. A changed or unplugged output is back within
//! the first tries and nobody is told; a capture that keeps failing is told once.
//!
//! An antivirus that guards sound recording (Kaspersky's, for one) refuses it as E_INVALIDARG from
//! `IAudioClient::Initialize`, whatever the device and format; the same call without loopback works
//! (github.com/raphaelm22/Witnix/issues/5, github.com/fxsound2/fxsound-app/issues/723).

use std::time::Duration;

/// Failures in a row before the person is told.
const TELL_AT: u32 = 3;
/// A capture that ran this long worked: its end begins a new row.
const WORKED: Duration = Duration::from_secs(5);

#[derive(Default)]
pub struct Tries {
    row: u32,
    told: bool,
}

/// After a failure: how long to wait before the next try, and whether to tell the person now.
#[derive(Debug, PartialEq, Eq)]
pub struct Next {
    pub wait: Duration,
    pub tell: bool,
}

impl Tries {
    /// The capture failed after it ran for `ran`.
    pub fn failed(&mut self, ran: Duration) -> Next {
        if ran >= WORKED {
            *self = Tries::default();
        }
        self.row += 1;
        let tell = self.row >= TELL_AT && !self.told;
        self.told |= tell;
        Next {
            wait: Duration::from_millis(if self.row < TELL_AT { 300 } else { 3000 }),
            tell,
        }
    }
}

/// What a sound that broke off ends a show without a picture with.
pub const STOPPED: &str = "Sound capture stopped: ";

/// Whether this is the refusal an antivirus gives (the HRESULT is in the error's words in every language).
pub fn blocked(e: &str) -> bool {
    e.to_ascii_lowercase().contains("0x80070057")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_capture_that_never_opens_is_told_once_and_tried_on() {
        let mut t = Tries::default();
        let told: Vec<bool> = (0..6).map(|_| t.failed(Duration::ZERO).tell).collect();
        assert_eq!(told, [false, false, true, false, false, false]);
        assert_eq!(t.failed(Duration::ZERO).wait, Duration::from_secs(3));
    }

    #[test]
    fn an_output_changed_now_and_then_is_never_told() {
        let mut t = Tries::default();
        for _ in 0..10 {
            let n = t.failed(Duration::from_secs(60));
            assert_eq!((n.tell, n.wait), (false, Duration::from_millis(300)));
        }
    }

    #[test]
    fn the_antivirus_refusal_is_known_in_any_language() {
        assert!(blocked("Параметр задан неверно. (0x80070057)"));
        assert!(!blocked("The device was removed. (0x88890004)"));
    }

    /// A notification holds 255 UTF-16 units (szInfo), its title 63.
    #[test]
    fn the_words_fit_a_notification() {
        use crate::lang::Lang;
        for l in [Lang::En, Lang::Ru, Lang::Uk] {
            let len = |k| crate::i18n::word(l, k).encode_utf16().count();
            assert!(len("tray-sound-lost") < 64, "{l:?}");
            assert!(len("tray-sound-lost-text") < 200, "{l:?}");
            // With "<TV>: " before it for a sound-only show.
            assert!(
                len("tray-sound-blocked") < 225,
                "{l:?}: {}",
                len("tray-sound-blocked")
            );
        }
    }
}
