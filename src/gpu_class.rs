//! Which scheduling class this process asks of the GPU while it shows a picture. On NVIDIA the realtime one: the copy
//! and the conversion then go before a game's work instead of between it. Measured beside The Witcher 3 (RTX 4070 Ti at
//! 98 %): 4.0 ms (p95 14) as an ordinary process or in the high class, 0.34 ms (p95 0.5) in the realtime one, which an
//! ordinary user may ask for. AMD finishes the game's whole frame first in every class, so it is left as it is.
//!
//! NVIDIA's driver is known to freeze its encoder in this class at times, more so with the GPU's memory nearly full
//! (Sunshine's notes in display_base.cpp; it uses the class all the same). An encoder that stalls therefore puts the
//! class back for as long as Luch runs. The calls to Windows are in win/sys.rs.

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

/// The pictures that hold the class up (two while a show moves to another TV), and whether an encoder stalled in it.
#[derive(Debug, Default)]
pub struct Class {
    holders: u32,
    gave_up: bool,
}

impl Class {
    pub const fn new() -> Self {
        Class {
            holders: 0,
            gave_up: false,
        }
    }

    /// One more picture; true: raise the class now.
    pub fn hold(&mut self) -> bool {
        self.holders += 1;
        self.holders == 1 && !self.gave_up
    }

    /// One picture less; true: put the class back now.
    pub fn release(&mut self) -> bool {
        self.holders = self.holders.saturating_sub(1);
        self.holders == 0 && !self.gave_up
    }

    /// An encoder gave nothing back; true: put the class back now, it was raised.
    pub fn stalled(&mut self) -> bool {
        let raised = self.holders > 0 && !self.gave_up;
        self.gave_up |= raised;
        raised
    }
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
        assert!(!c.hold());
        assert!(!c.release());
        assert!(c.release());
        assert!(c.hold(), "the next show raises it again");
    }

    #[test]
    fn a_stalled_encoder_puts_the_class_back_for_good() {
        let mut c = Class::new();
        assert!(
            !c.stalled(),
            "nothing was raised: the stall is not the class's"
        );
        assert!(c.hold());
        assert!(c.stalled());
        assert!(!c.stalled(), "put back once");
        assert!(!c.release());
        assert!(!c.hold(), "not raised again");
    }
}
