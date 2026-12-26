//! Which scheduling class this process asks of the GPU while it shows a picture. On NVIDIA the realtime one: the copy
//! and the conversion then go before a game's work instead of between it. Measured beside The Witcher 3 (RTX 4070 Ti at
//! 98 %): 4.0 ms (p95 14) as an ordinary process or in the high class, 0.34 ms (p95 0.5) in the realtime one, which an
//! ordinary user may ask for. AMD finishes the game's whole frame first in every class, so it is left as it is.
//!
//! NVIDIA's driver is known to freeze its encoder in this class at times, more so with the GPU's memory nearly full
//! (Sunshine's notes in display_base.cpp; it uses the class all the same). An encoder that stalls, a call into it that does
//! not come back (hang.rs) or a GPU that goes away therefore puts the class back for as long as Luch runs, and is
//! reported with the class, the driver and the GPU's memory (`trouble`). The calls to Windows are in win/sys.rs.

use crate::settings::Vendor;

/// The environment variable for a measurement: `normal` leaves the class alone on every GPU, `realtime` raises it on
/// every one.
pub const ENV: &str = "LUCH_GPU_CLASS";

/// Whether a picture made on `vendor`'s GPU wants the realtime class.
pub fn wants(vendor: Vendor, env: Option<&str>) -> bool {
    match env {
        Some("normal") => false,
        Some("realtime") => true,
        _ => vendor == Vendor::Nvidia,
    }
}

/// The pictures that hold the class up (two while a show moves to another TV), whether it is up, and whether the GPU
/// gave trouble while it was.
#[derive(Debug, Default)]
pub struct Class {
    holders: u32,
    raised: bool,
    gave_up: bool,
}

impl Class {
    pub const fn new() -> Self {
        Class {
            holders: 0,
            raised: false,
            gave_up: false,
        }
    }

    /// One more picture; true: raise the class now (`raised` says whether Windows did).
    pub fn hold(&mut self) -> bool {
        self.holders += 1;
        !self.raised && !self.gave_up
    }

    pub fn raised(&mut self) {
        self.raised = true;
    }

    /// One picture less; true: put the class back now.
    pub fn release(&mut self) -> bool {
        self.holders = self.holders.saturating_sub(1);
        self.holders == 0 && std::mem::take(&mut self.raised)
    }

    /// The encoder stalled or the GPU went away; true: put the class back now, for good.
    pub fn trouble(&mut self) -> bool {
        let raised = std::mem::take(&mut self.raised);
        self.gave_up |= raised;
        raised
    }

    /// For a report: what the class was when the trouble came.
    pub fn words(&self) -> &'static str {
        match (self.raised, self.gave_up) {
            (true, _) => "realtime",
            (_, true) => "normal after trouble in realtime",
            _ => "normal",
        }
    }
}

/// The encoder stalled or the GPU went away: what a report says of the GPU (class, scheduling, driver, memory), taken
/// before the class goes back to normal for good, in case it was the reason.
pub fn trouble() -> String {
    #[cfg(windows)]
    return crate::win::sys::GpuClass::trouble();
    #[cfg(not(windows))]
    String::from("no GPU here")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_nvidia_is_raised_unless_asked() {
        assert!(wants(Vendor::Nvidia, None));
        assert!(!wants(Vendor::Amd, None));
        assert!(!wants(Vendor::Intel, None));
        assert!(!wants(Vendor::Nvidia, Some("normal")));
        assert!(wants(Vendor::Amd, Some("realtime")));
    }

    #[test]
    fn a_show_that_moves_keeps_the_class_until_its_last_picture_ends() {
        let mut c = Class::new();
        assert!(c.hold());
        c.raised();
        assert!(!c.hold());
        assert!(!c.release());
        assert!(c.release());
        assert!(c.hold(), "the next show raises it again");
    }

    #[test]
    fn trouble_puts_the_class_back_for_good() {
        let mut c = Class::new();
        assert!(!c.trouble(), "nothing was raised: the class is not why");
        assert!(c.hold());
        c.raised();
        assert_eq!(c.words(), "realtime");
        assert!(c.trouble());
        assert_eq!(c.words(), "normal after trouble in realtime");
        assert!(!c.trouble(), "put back once");
        assert!(!c.release());
        assert!(!c.hold(), "not raised again");
    }

    #[test]
    fn a_class_windows_refused_is_not_put_back() {
        let mut c = Class::new();
        assert!(c.hold());
        assert!(!c.release());
        assert_eq!(c.words(), "normal");
    }
}
