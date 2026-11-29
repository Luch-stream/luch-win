//! Linux evdev key codes (what the receiver sends, PROTOCOL.md 4i) to what Windows' SendInput takes: the PS/2 set-1
//! scan code of the same physical key, so the PC's own keyboard layout applies, as for a keyboard plugged in. The
//! codes 1..88 are the set-1 scan codes themselves (the kernel took its numbering from them); the keys of the
//! extended set get the E0 flag. Media and volume keys, which have no scan code SendInput takes reliably, go as
//! virtual keys.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WinKey {
    /// A scan code, and whether it is of the E0 set (KEYEVENTF_EXTENDEDKEY).
    Scan(u16, bool),
    /// A virtual-key code.
    Vk(u16),
}

pub fn key(code: u16) -> Option<WinKey> {
    use WinKey::*;
    Some(match code {
        // Esc, the digits, the letters, Ctrl, Shift, Alt, the F keys to F10, the number pad, F11, F12, the key
        // between left Shift and Z
        1..=88 => Scan(code, false),
        96 => Scan(0x1c, true),                        // KEY_KPENTER
        97 => Scan(0x1d, true),                        // KEY_RIGHTCTRL
        98 => Scan(0x35, true),                        // KEY_KPSLASH
        99 => Scan(0x37, true),                        // KEY_SYSRQ (Print Screen)
        100 => Scan(0x38, true),                       // KEY_RIGHTALT
        102 => Scan(0x47, true),                       // KEY_HOME
        103 => Scan(0x48, true),                       // KEY_UP
        104 => Scan(0x49, true),                       // KEY_PAGEUP
        105 => Scan(0x4b, true),                       // KEY_LEFT
        106 => Scan(0x4d, true),                       // KEY_RIGHT
        107 => Scan(0x4f, true),                       // KEY_END
        108 => Scan(0x50, true),                       // KEY_DOWN
        109 => Scan(0x51, true),                       // KEY_PAGEDOWN
        110 => Scan(0x52, true),                       // KEY_INSERT
        111 => Scan(0x53, true),                       // KEY_DELETE
        117 => Scan(0x59, false),                      // KEY_KPEQUAL
        121 => Scan(0x7e, false),                      // KEY_KPCOMMA
        125 => Scan(0x5b, true),                       // KEY_LEFTMETA (Windows)
        126 => Scan(0x5c, true),                       // KEY_RIGHTMETA
        127 => Scan(0x5d, true),                       // KEY_COMPOSE (the menu key)
        183..=190 => Scan(0x64 + (code - 183), false), // KEY_F13..KEY_F20
        191..=193 => Scan(0x6c + (code - 191), false), // KEY_F21..KEY_F23
        194 => Scan(0x76, false),                      // KEY_F24
        119 => Vk(0x13), // KEY_PAUSE: VK_PAUSE (its scan code is a sequence)
        113 => Vk(0xad), // KEY_MUTE: VK_VOLUME_MUTE
        114 => Vk(0xae), // KEY_VOLUMEDOWN
        115 => Vk(0xaf), // KEY_VOLUMEUP
        163 => Vk(0xb0), // KEY_NEXTSONG: VK_MEDIA_NEXT_TRACK
        164 => Vk(0xb3), // KEY_PLAYPAUSE: VK_MEDIA_PLAY_PAUSE
        165 => Vk(0xb1), // KEY_PREVIOUSSONG
        166 => Vk(0xb2), // KEY_STOPCD: VK_MEDIA_STOP
        200 => Vk(0xb3), // KEY_PLAYCD
        201 => Vk(0xb3), // KEY_PAUSECD
        158 => Vk(0xa6), // KEY_BACK: VK_BROWSER_BACK
        159 => Vk(0xa7), // KEY_FORWARD: VK_BROWSER_FORWARD
        172 => Vk(0xac), // KEY_HOMEPAGE: VK_BROWSER_HOME
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use WinKey::*;

    #[test]
    fn keys_are_their_scan_codes() {
        assert_eq!(key(1), Some(Scan(0x01, false)), "Esc");
        assert_eq!(key(30), Some(Scan(0x1e, false)), "A");
        assert_eq!(key(28), Some(Scan(0x1c, false)), "Enter");
        assert_eq!(key(96), Some(Scan(0x1c, true)), "the number pad's Enter");
        assert_eq!(key(42), Some(Scan(0x2a, false)), "left Shift");
        assert_eq!(key(103), Some(Scan(0x48, true)), "Up");
        assert_eq!(key(125), Some(Scan(0x5b, true)), "Windows");
        assert_eq!(key(88), Some(Scan(0x58, false)), "F12");
        assert_eq!(key(183), Some(Scan(0x64, false)), "F13");
        assert_eq!(key(194), Some(Scan(0x76, false)), "F24");
        assert_eq!(key(115), Some(Vk(0xaf)), "volume up");
        assert_eq!(key(0x110), None, "a mouse button is not a key");
        assert_eq!(key(0), None);
    }
}
