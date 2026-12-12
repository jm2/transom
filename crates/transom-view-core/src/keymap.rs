// SPDX-License-Identifier: Apache-2.0
//! Hardware keycode → RDP (PC/XT set 1) scancode tables.
//!
//! RDP keyboard input is positional: we send the scancode of the physical key and the
//! server applies its own layout. GDK reports a platform-specific hardware keycode:
//!
//! | GDK backend | `hardware_keycode` | Table |
//! |---|---|---|
//! | Wayland, X11 | evdev code + 8 (XKB) | [`from_xkb`] |
//! | macOS | `kVK_*` virtual keycode | [`from_macos`] |
//! | Android | key code (follows the layout) | the key event's Linux scan code ([`from_evdev`]); [`from_android`] for an on-screen keyboard's |
//! | Windows | virtual-key code (follows the layout) | the key message's own scancode ([`crate::winkeys`]); [`from_windows_vk`] for layout-independent keys |
//!
//! Keys without a mapping fall back to Unicode input in the widget.

/// An RDP scancode: set-1 code plus the E0 ("extended") prefix flag.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Scancode {
    pub code: u8,
    pub extended: bool,
}

const fn s(code: u8) -> Option<Scancode> {
    Some(Scancode {
        code,
        extended: false,
    })
}

const fn e(code: u8) -> Option<Scancode> {
    Some(Scancode {
        code,
        extended: true,
    })
}

/// The Pause/Break key. FreeRDP sends this scancode as is (E0 46, which is Break), so
/// the widget sends Pause as [`crate::engine::InputEvent::Pause`] instead, unless Ctrl
/// is held: see [`crate::keys::HeldKeys`].
pub const PAUSE: Scancode = Scancode {
    code: 0x46,
    extended: true,
};

/// Caps Lock.
pub const CAPS_LOCK: Scancode = Scancode {
    code: 0x3A,
    extended: false,
};

pub const ENTER: Scancode = Scancode {
    code: 0x1C,
    extended: false,
};

/// The host platform's keycode convention, picked at compile time. On macOS this
/// assumes an ANSI keyboard (see [`from_macos`]); on Windows and Android it covers only
/// the keys whose code doesn't depend on the layout.
pub fn from_hardware_keycode(keycode: u32) -> Option<Scancode> {
    #[cfg(target_os = "macos")]
    {
        from_macos(keycode, false)
    }
    #[cfg(target_os = "windows")]
    {
        from_windows_vk(keycode)
    }
    #[cfg(target_os = "android")]
    {
        from_android(keycode)
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "android")))]
    {
        from_xkb(keycode)
    }
}

/// Left/Right Win (Super, ⌘ on a Mac) become Left/Right Ctrl; other keys pass through.
pub fn command_as_ctrl(sc: Scancode) -> Scancode {
    match (sc.code, sc.extended) {
        (0x5B, true) => Scancode {
            code: 0x1D,
            extended: false,
        },
        (0x5C, true) => Scancode {
            code: 0x1D,
            extended: true,
        },
        _ => sc,
    }
}

/// XKB keycode (evdev + 8), as reported by GDK on Wayland and X11.
pub fn from_xkb(keycode: u32) -> Option<Scancode> {
    keycode.checked_sub(8).and_then(from_evdev)
}

/// Android key code (`AKEYCODE_*` in the NDK's `android/keycodes.h`), for the keys that
/// aren't characters. On-screen keyboards send these without a scan code.
pub fn from_android(keycode: u32) -> Option<Scancode> {
    match keycode {
        19 => e(0x48),                        // DPAD_UP
        20 => e(0x50),                        // DPAD_DOWN
        21 => e(0x4B),                        // DPAD_LEFT
        22 => e(0x4D),                        // DPAD_RIGHT
        57 => s(0x38),                        // ALT_LEFT
        58 => e(0x38),                        // ALT_RIGHT
        59 => s(0x2A),                        // SHIFT_LEFT
        60 => s(0x36),                        // SHIFT_RIGHT
        61 => s(0x0F),                        // TAB
        66 => s(0x1C),                        // ENTER
        67 => s(0x0E),                        // DEL (Backspace)
        92 => e(0x49),                        // PAGE_UP
        93 => e(0x51),                        // PAGE_DOWN
        111 => s(0x01),                       // ESCAPE
        112 => e(0x53),                       // FORWARD_DEL
        113 => s(0x1D),                       // CTRL_LEFT
        114 => e(0x1D),                       // CTRL_RIGHT
        115 => s(0x3A),                       // CAPS_LOCK
        117 => e(0x5B),                       // META_LEFT
        118 => e(0x5C),                       // META_RIGHT
        122 => e(0x47),                       // MOVE_HOME
        123 => e(0x4F),                       // MOVE_END
        124 => e(0x52),                       // INSERT
        131..=140 => s((keycode - 72) as u8), // F1..F10
        141 => s(0x57),                       // F11
        142 => s(0x58),                       // F12
        160 => e(0x1C),                       // NUMPAD_ENTER
        _ => None,
    }
}

/// Linux evdev key code (`KEY_*` in `linux/input-event-codes.h`).
pub fn from_evdev(code: u32) -> Option<Scancode> {
    match code {
        // KEY_ESC (1) .. KEY_KPDOT (83): the set-1 code equals the evdev code.
        1..=83 => s(code as u8),
        85 => s(0x76),      // KEY_ZENKAKUHANKAKU
        86 => s(0x56),      // KEY_102ND
        87 => s(0x57),      // KEY_F11
        88 => s(0x58),      // KEY_F12
        89 => s(0x73),      // KEY_RO
        90 => s(0x78),      // KEY_KATAKANA
        91 => s(0x77),      // KEY_HIRAGANA
        92 => s(0x79),      // KEY_HENKAN
        93 => s(0x70),      // KEY_KATAKANAHIRAGANA
        94 => s(0x7B),      // KEY_MUHENKAN
        95 => s(0x5C),      // KEY_KPJPCOMMA
        96 => e(0x1C),      // KEY_KPENTER
        97 => e(0x1D),      // KEY_RIGHTCTRL
        98 => e(0x35),      // KEY_KPSLASH
        99 => e(0x37),      // KEY_SYSRQ (Print Screen)
        100 => e(0x38),     // KEY_RIGHTALT (AltGr)
        102 => e(0x47),     // KEY_HOME
        103 => e(0x48),     // KEY_UP
        104 => e(0x49),     // KEY_PAGEUP
        105 => e(0x4B),     // KEY_LEFT
        106 => e(0x4D),     // KEY_RIGHT
        107 => e(0x4F),     // KEY_END
        108 => e(0x50),     // KEY_DOWN
        109 => e(0x51),     // KEY_PAGEDOWN
        110 => e(0x52),     // KEY_INSERT
        111 => e(0x53),     // KEY_DELETE
        113 => e(0x20),     // KEY_MUTE
        114 => e(0x2E),     // KEY_VOLUMEDOWN
        115 => e(0x30),     // KEY_VOLUMEUP
        116 => e(0x5E),     // KEY_POWER
        117 => s(0x59),     // KEY_KPEQUAL
        119 => Some(PAUSE), // KEY_PAUSE
        128 => e(0x68),     // KEY_STOP (browser)
        121 => s(0x7E),     // KEY_KPCOMMA
        122 => s(0x72),     // KEY_HANGEUL
        123 => s(0x71),     // KEY_HANJA
        124 => s(0x7D),     // KEY_YEN
        125 => e(0x5B),     // KEY_LEFTMETA
        126 => e(0x5C),     // KEY_RIGHTMETA
        127 => e(0x5D),     // KEY_COMPOSE (Menu)
        140 => e(0x21),     // KEY_CALC
        142 => e(0x5F),     // KEY_SLEEP
        143 => e(0x63),     // KEY_WAKEUP
        155 => e(0x6C),     // KEY_MAIL
        156 => e(0x66),     // KEY_BOOKMARKS
        157 => e(0x6B),     // KEY_COMPUTER
        158 => e(0x6A),     // KEY_BACK
        159 => e(0x69),     // KEY_FORWARD
        163 => e(0x19),     // KEY_NEXTSONG
        164 => e(0x22),     // KEY_PLAYPAUSE
        165 => e(0x10),     // KEY_PREVIOUSSONG
        166 => e(0x24),     // KEY_STOPCD
        172 => e(0x32),     // KEY_HOMEPAGE
        173 => e(0x67),     // KEY_REFRESH
        183 => s(0x64),     // KEY_F13
        184 => s(0x65),     // KEY_F14
        185 => s(0x66),     // KEY_F15
        186 => s(0x67),     // KEY_F16
        187 => s(0x68),     // KEY_F17
        188 => s(0x69),     // KEY_F18
        189 => s(0x6A),     // KEY_F19
        190 => s(0x6B),     // KEY_F20
        191 => s(0x6C),     // KEY_F21
        192 => s(0x6D),     // KEY_F22
        193 => s(0x6E),     // KEY_F23
        194 => s(0x76),     // KEY_F24
        217 => e(0x65),     // KEY_SEARCH
        226 => e(0x6D),     // KEY_MEDIA
        _ => None,
    }
}

/// macOS virtual keycode (`kVK_*` in `HIToolbox/Events.h`), as reported by GDK on macOS.
///
/// `iso`: the keyboard is an ISO one (Mac keyboards sold in most of Europe). Apple's
/// keycodes for two keys depend on the keyboard type: on ISO keyboards the key left of
/// 1 reports `kVK_ISO_Section` and the key right of left Shift `kVK_ANSI_Grave`, the
/// other way round from where those names put them (SDL swaps them the same way).
pub fn from_macos(vk: u32, iso: bool) -> Option<Scancode> {
    let vk = match (iso, vk) {
        (true, 0x0A) => 0x32,
        (true, 0x32) => 0x0A,
        _ => vk,
    };
    match vk {
        0x00 => s(0x1E), // A
        0x01 => s(0x1F), // S
        0x02 => s(0x20), // D
        0x03 => s(0x21), // F
        0x04 => s(0x23), // H
        0x05 => s(0x22), // G
        0x06 => s(0x2C), // Z
        0x07 => s(0x2D), // X
        0x08 => s(0x2E), // C
        0x09 => s(0x2F), // V
        0x0A => s(0x56), // kVK_ISO_Section on ANSI and JIS: the 102nd key
        0x0B => s(0x30), // B
        0x0C => s(0x10), // Q
        0x0D => s(0x11), // W
        0x0E => s(0x12), // E
        0x0F => s(0x13), // R
        0x10 => s(0x15), // Y
        0x11 => s(0x14), // T
        0x12 => s(0x02), // 1
        0x13 => s(0x03), // 2
        0x14 => s(0x04), // 3
        0x15 => s(0x05), // 4
        0x16 => s(0x07), // 6
        0x17 => s(0x06), // 5
        0x18 => s(0x0D), // =
        0x19 => s(0x0A), // 9
        0x1A => s(0x08), // 7
        0x1B => s(0x0C), // -
        0x1C => s(0x09), // 8
        0x1D => s(0x0B), // 0
        0x1E => s(0x1B), // ]
        0x1F => s(0x18), // O
        0x20 => s(0x16), // U
        0x21 => s(0x1A), // [
        0x22 => s(0x17), // I
        0x23 => s(0x19), // P
        0x24 => s(0x1C), // Return
        0x25 => s(0x26), // L
        0x26 => s(0x24), // J
        0x27 => s(0x28), // '
        0x28 => s(0x25), // K
        0x29 => s(0x27), // ;
        0x2A => s(0x2B), // \
        0x2B => s(0x33), // ,
        0x2C => s(0x35), // /
        0x2D => s(0x31), // N
        0x2E => s(0x32), // M
        0x2F => s(0x34), // .
        0x30 => s(0x0F), // Tab
        0x31 => s(0x39), // Space
        0x32 => s(0x29), // ` (kVK_ANSI_Grave, left of 1 on ANSI)
        0x33 => s(0x0E), // Delete (Backspace)
        0x35 => s(0x01), // Escape
        0x36 => e(0x5C), // Right Command -> Right Win
        0x37 => e(0x5B), // Command -> Left Win
        0x38 => s(0x2A), // Shift
        0x39 => s(0x3A), // Caps Lock
        0x3A => s(0x38), // Option -> Alt
        0x3B => s(0x1D), // Control
        0x3C => s(0x36), // Right Shift
        0x3D => e(0x38), // Right Option -> AltGr
        0x3E => e(0x1D), // Right Control
        0x40 => s(0x68), // F17
        0x41 => s(0x53), // Keypad .
        0x43 => s(0x37), // Keypad *
        0x45 => s(0x4E), // Keypad +
        0x47 => s(0x45), // Keypad Clear -> Num Lock
        0x48 => e(0x30), // Volume Up
        0x49 => e(0x2E), // Volume Down
        0x4A => e(0x20), // Mute
        0x4B => e(0x35), // Keypad /
        0x4C => e(0x1C), // Keypad Enter
        0x4E => s(0x4A), // Keypad -
        0x4F => s(0x69), // F18
        0x50 => s(0x6A), // F19
        0x51 => s(0x59), // Keypad =
        0x52 => s(0x52), // Keypad 0
        0x53 => s(0x4F), // Keypad 1
        0x54 => s(0x50), // Keypad 2
        0x55 => s(0x51), // Keypad 3
        0x56 => s(0x4B), // Keypad 4
        0x57 => s(0x4C), // Keypad 5
        0x58 => s(0x4D), // Keypad 6
        0x59 => s(0x47), // Keypad 7
        0x5A => s(0x6B), // F20
        0x5B => s(0x48), // Keypad 8
        0x5C => s(0x49), // Keypad 9
        0x5D => s(0x7D), // JIS Yen
        0x5E => s(0x73), // JIS Underscore (Ro)
        0x5F => s(0x7E), // JIS Keypad comma
        0x60 => s(0x3F), // F5
        0x61 => s(0x40), // F6
        0x62 => s(0x41), // F7
        0x63 => s(0x3D), // F3
        0x64 => s(0x42), // F8
        0x65 => s(0x43), // F9
        0x66 => s(0x7B), // JIS Eisu -> Muhenkan
        0x67 => s(0x57), // F11
        0x68 => s(0x79), // JIS Kana -> Henkan
        0x69 => s(0x64), // F13
        0x6A => s(0x67), // F16
        0x6B => s(0x65), // F14
        0x6D => s(0x44), // F10
        0x6E => e(0x5D), // Context menu
        0x6F => s(0x58), // F12
        0x71 => s(0x66), // F15
        0x72 => e(0x52), // Help -> Insert
        0x73 => e(0x47), // Home
        0x74 => e(0x49), // Page Up
        0x75 => e(0x53), // Forward Delete
        0x76 => s(0x3E), // F4
        0x77 => e(0x4F), // End
        0x78 => s(0x3C), // F2
        0x79 => e(0x51), // Page Down
        0x7A => s(0x3B), // F1
        0x7B => e(0x4B), // Left
        0x7C => e(0x4D), // Right
        0x7D => e(0x50), // Down
        0x7E => e(0x48), // Up
        _ => None,
    }
}

/// Windows virtual-key code → scancode, for the keys whose virtual-key code doesn't
/// depend on the keyboard layout (modifiers, navigation, function and keypad keys).
/// Letters, digits and punctuation move with the layout (on AZERTY the A key is
/// `VK_Q`): those come from the key message ([`crate::winkeys`]), or not at all.
pub fn from_windows_vk(vk: u32) -> Option<Scancode> {
    match vk {
        0x03 => Some(PAUSE), // VK_CANCEL (Ctrl+Break)
        0x08 => s(0x0E),     // VK_BACK
        0x09 => s(0x0F),     // VK_TAB
        0x0D => s(0x1C),     // VK_RETURN
        0x10 => s(0x2A),     // VK_SHIFT
        0x11 => s(0x1D),     // VK_CONTROL
        0x12 => s(0x38),     // VK_MENU
        0x13 => Some(PAUSE), // VK_PAUSE
        0x14 => Some(CAPS_LOCK),
        0x1B => s(0x01), // VK_ESCAPE
        0x20 => s(0x39), // VK_SPACE
        0x21 => e(0x49), // VK_PRIOR
        0x22 => e(0x51), // VK_NEXT
        0x23 => e(0x4F), // VK_END
        0x24 => e(0x47), // VK_HOME
        0x25 => e(0x4B), // VK_LEFT
        0x26 => e(0x48), // VK_UP
        0x27 => e(0x4D), // VK_RIGHT
        0x28 => e(0x50), // VK_DOWN
        0x2C => e(0x37), // VK_SNAPSHOT
        0x2D => e(0x52), // VK_INSERT
        0x2E => e(0x53), // VK_DELETE
        0x5B => e(0x5B), // VK_LWIN
        0x5C => e(0x5C), // VK_RWIN
        0x5D => e(0x5D), // VK_APPS
        0x5F => e(0x5F), // VK_SLEEP
        // VK_NUMPAD0..9
        0x60 => s(0x52),
        0x61 => s(0x4F),
        0x62 => s(0x50),
        0x63 => s(0x51),
        0x64 => s(0x4B),
        0x65 => s(0x4C),
        0x66 => s(0x4D),
        0x67 => s(0x47),
        0x68 => s(0x48),
        0x69 => s(0x49),
        0x6A => s(0x37), // VK_MULTIPLY
        0x6B => s(0x4E), // VK_ADD
        0x6D => s(0x4A), // VK_SUBTRACT
        0x6E => s(0x53), // VK_DECIMAL
        0x6F => e(0x35), // VK_DIVIDE
        // VK_F1..F10, F11, F12
        0x70..=0x79 => s(0x3B + (vk - 0x70) as u8),
        0x7A => s(0x57),
        0x7B => s(0x58),
        // VK_F13..F23, F24
        0x7C..=0x86 => s(0x64 + (vk - 0x7C) as u8),
        0x87 => s(0x76),
        0x90 => s(0x45), // VK_NUMLOCK
        0x91 => s(0x46), // VK_SCROLL
        0xA0 => s(0x2A), // VK_LSHIFT
        0xA1 => s(0x36), // VK_RSHIFT
        0xA2 => s(0x1D), // VK_LCONTROL
        0xA3 => e(0x1D), // VK_RCONTROL
        0xA4 => s(0x38), // VK_LMENU
        0xA5 => e(0x38), // VK_RMENU
        0xA6 => e(0x6A), // VK_BROWSER_BACK
        0xA7 => e(0x69), // VK_BROWSER_FORWARD
        0xA8 => e(0x67), // VK_BROWSER_REFRESH
        0xA9 => e(0x68), // VK_BROWSER_STOP
        0xAA => e(0x65), // VK_BROWSER_SEARCH
        0xAB => e(0x66), // VK_BROWSER_FAVORITES
        0xAC => e(0x32), // VK_BROWSER_HOME
        0xAD => e(0x20), // VK_VOLUME_MUTE
        0xAE => e(0x2E), // VK_VOLUME_DOWN
        0xAF => e(0x30), // VK_VOLUME_UP
        0xB0 => e(0x19), // VK_MEDIA_NEXT_TRACK
        0xB1 => e(0x10), // VK_MEDIA_PREV_TRACK
        0xB2 => e(0x24), // VK_MEDIA_STOP
        0xB3 => e(0x22), // VK_MEDIA_PLAY_PAUSE
        0xB4 => e(0x6C), // VK_LAUNCH_MAIL
        0xB5 => e(0x6D), // VK_LAUNCH_MEDIA_SELECT
        0xB6 => e(0x6B), // VK_LAUNCH_APP1
        0xB7 => e(0x21), // VK_LAUNCH_APP2
        _ => None,
    }
}

/// The scancode (and whether Shift is needed) that types `c` on a **US** layout.
/// For scripted input (tests, "type text" actions); returns `None` for characters
/// a US keyboard can't type directly.
pub fn us_ascii(c: char) -> Option<(Scancode, bool)> {
    const ROWS: [(&str, &str, u8); 4] = [
        ("`1234567890-=", "~!@#$%^&*()_+", 0x29),
        ("qwertyuiop[]\\", "QWERTYUIOP{}|", 0x10),
        ("asdfghjkl;'", "ASDFGHJKL:\"", 0x1E),
        ("zxcvbnm,./", "ZXCVBNM<>?", 0x2C),
    ];
    match c {
        ' ' => return Some((s(0x39)?, false)),
        '\n' => return Some((s(0x1C)?, false)),
        '\t' => return Some((s(0x0F)?, false)),
        _ => {}
    }
    for (lower, upper, first) in ROWS {
        for (shift, set) in [(false, lower), (true, upper)] {
            if let Some(i) = set.chars().position(|x| x == c) {
                // The top row starts with ` (0x29) then 1..= (0x02..0x0D).
                let code = if first == 0x29 {
                    if i == 0 { 0x29 } else { 0x01 + i as u8 }
                } else if first == 0x10 && i == 12 {
                    0x2B // backslash
                } else {
                    first + i as u8
                };
                return Some((s(code)?, shift));
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn evdev_basics() {
        assert_eq!(from_xkb(9), s(0x01)); // Escape
        assert_eq!(from_xkb(38), s(0x1E)); // A (evdev 30)
        assert_eq!(from_xkb(105), e(0x1D)); // Right Ctrl (evdev 97)
        assert_eq!(from_xkb(119), e(0x53)); // Delete (evdev 111)
        assert_eq!(from_xkb(133), e(0x5B)); // Super_L (evdev 125)
        assert_eq!(from_xkb(0), None);
        assert_eq!(from_xkb(7), None);
    }

    #[test]
    fn android_keys_agree_with_evdev() {
        for (android, evdev) in [
            (19, 103),  // up
            (61, 15),   // Tab
            (66, 28),   // Enter
            (67, 14),   // Backspace
            (111, 1),   // Esc
            (113, 29),  // left Ctrl
            (118, 126), // right Meta
            (131, 59),  // F1
            (140, 68),  // F10
            (142, 88),  // F12
            (160, 96),  // keypad Enter
        ] {
            assert_eq!(from_android(android), from_evdev(evdev), "{android}");
        }
        // Letters depend on the layout: they go as characters.
        assert_eq!(from_android(29), None);
    }

    #[test]
    fn us_ascii_typing() {
        let sc = |c| us_ascii(c).map(|(s, sh)| (s.code, sh));
        assert_eq!(sc('a'), Some((0x1E, false)));
        assert_eq!(sc('A'), Some((0x1E, true)));
        assert_eq!(sc('1'), Some((0x02, false)));
        assert_eq!(sc('!'), Some((0x02, true)));
        assert_eq!(sc('0'), Some((0x0B, false)));
        assert_eq!(sc('`'), Some((0x29, false)));
        assert_eq!(sc('\\'), Some((0x2B, false)));
        assert_eq!(sc('|'), Some((0x2B, true)));
        assert_eq!(sc('/'), Some((0x35, false)));
        assert_eq!(sc('"'), Some((0x28, true)));
        assert_eq!(sc(' '), Some((0x39, false)));
        assert_eq!(sc('é'), None);
        // Every printable ASCII character is typeable, and agrees with evdev.
        for c in (0x20u8..0x7F).map(char::from) {
            assert!(us_ascii(c).is_some(), "{c:?}");
        }
        assert_eq!(us_ascii('q').unwrap().0, from_evdev(16).unwrap());
        assert_eq!(us_ascii('m').unwrap().0, from_evdev(50).unwrap());
    }

    #[test]
    fn command_as_ctrl_maps_only_win_keys() {
        assert_eq!(command_as_ctrl(e(0x5B).unwrap()), s(0x1D).unwrap()); // ⌘ -> LCtrl
        assert_eq!(command_as_ctrl(e(0x5C).unwrap()), e(0x1D).unwrap()); // right ⌘ -> RCtrl
        assert_eq!(command_as_ctrl(s(0x1E).unwrap()), s(0x1E).unwrap()); // A unchanged
        assert_eq!(command_as_ctrl(s(0x5B).unwrap()), s(0x5B).unwrap()); // not extended
    }

    #[test]
    fn macos_basics() {
        assert_eq!(from_macos(0x00, false), s(0x1E)); // A
        assert_eq!(from_macos(0x0C, false), s(0x10)); // Q
        assert_eq!(from_macos(0x7E, false), e(0x48)); // Up
        assert_eq!(from_macos(0x34, false), None);
    }

    #[test]
    fn macos_iso_keyboards_swap_section_and_grave() {
        // ANSI: kVK_ANSI_Grave is the key left of 1.
        assert_eq!(from_macos(0x32, false), s(0x29));
        assert_eq!(from_macos(0x0A, false), s(0x56));
        // ISO: the key left of 1 reports kVK_ISO_Section, the one by left Shift
        // kVK_ANSI_Grave.
        assert_eq!(from_macos(0x0A, true), s(0x29));
        assert_eq!(from_macos(0x32, true), s(0x56));
        // Nothing else moves.
        for vk in (0..128).filter(|&vk| vk != 0x0A && vk != 0x32) {
            assert_eq!(from_macos(vk, true), from_macos(vk, false), "kVK {vk:#x}");
        }
    }

    #[test]
    fn windows_layout_independent_keys() {
        assert_eq!(from_windows_vk(0x11), s(0x1D)); // VK_CONTROL
        assert_eq!(from_windows_vk(0xA3), e(0x1D)); // VK_RCONTROL
        assert_eq!(from_windows_vk(0x25), e(0x4B)); // VK_LEFT
        assert_eq!(from_windows_vk(0x28), e(0x50)); // VK_DOWN
        assert_eq!(from_windows_vk(0x70), s(0x3B)); // VK_F1
        assert_eq!(from_windows_vk(0x79), s(0x44)); // VK_F10
        assert_eq!(from_windows_vk(0x7B), s(0x58)); // VK_F12
        assert_eq!(from_windows_vk(0x86), s(0x6E)); // VK_F23
        assert_eq!(from_windows_vk(0x13), Some(PAUSE));
        // Letters, digits and punctuation follow the layout: not in the table.
        for vk in (0x30..=0x39).chain(0x41..=0x5A).chain(0xBA..=0xE2) {
            assert_eq!(from_windows_vk(vk), None, "VK {vk:#x}");
        }
        // Every mapped key agrees with evdev, apart from the generic modifiers
        // (left-hand scancodes) and Pause / Ctrl+Break, which share one key.
        let evdev: HashMap<Scancode, u32> = (0..256)
            .filter_map(|k| from_evdev(k).map(|sc| (sc, k)))
            .collect();
        for vk in 0..256 {
            if let Some(sc) = from_windows_vk(vk) {
                assert!(
                    evdev.contains_key(&sc),
                    "VK {vk:#x} -> {sc:?} has no evdev key"
                );
            }
        }
    }

    /// No two physical keys may produce the same scancode, or the server could
    /// never tell them apart (and key-up tracking would break).
    #[test]
    fn tables_are_injective() {
        // F24 and Zenkaku/Hankaku share 0x76 on real PC keyboards; that's accepted.
        let allowed: &[Scancode] = &[s(0x76).unwrap()];
        for (name, f, range) in [
            (
                "evdev",
                from_evdev as fn(u32) -> Option<Scancode>,
                0..256u32,
            ),
            ("macos", |k| from_macos(k, false), 0..128),
            ("macos-iso", |k| from_macos(k, true), 0..128),
        ] {
            let mut seen: HashMap<Scancode, u32> = HashMap::new();
            for k in range {
                if let Some(sc) = f(k)
                    && let Some(prev) = seen.insert(sc, k)
                {
                    assert!(
                        allowed.contains(&sc),
                        "{name}: {prev} and {k} both map to {sc:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn macos_and_evdev_agree_on_letters_and_digits() {
        // kVK -> evdev for a few positional keys; both must yield the same scancode.
        let pairs = [(0x00, 30), (0x0C, 16), (0x12, 2), (0x31, 57), (0x24, 28)];
        for (mac, ev) in pairs {
            assert_eq!(
                from_macos(mac, false),
                from_evdev(ev),
                "kVK {mac:#x} vs evdev {ev}"
            );
        }
    }
}
