// SPDX-License-Identifier: Apache-2.0
//! Keys held on the remote computer, and how one local key event becomes RDP key
//! events.
//!
//! Every key the remote has seen go down is remembered until it goes up again, so a
//! key that is released elsewhere (focus moved away) can be released on the remote
//! too, and a release whose press the remote never saw isn't sent. Keys are held by
//! physical key, with what was sent for each: they differ when ⌘ is sent as Ctrl
//! ([`crate::keymap::command_as_ctrl`]), so ⌃ and ⌘ can both hold one Ctrl, which goes
//! up when the last of them does. Two keys need more than that:
//!
//! - **Pause** is the same key as Break. FreeRDP sends its scancode as is (E0 46, which
//!   is Break), so Pause goes out as FreeRDP's Pause sequence instead; with Ctrl held,
//!   the key is Break and goes out as a key.
//! - **Modifiers on macOS**: GDK derives press or release from the modifier flags, not
//!   from the key. Caps Lock reports a press when it turns on and a release when it
//!   turns off, so each event is one physical press. And releasing one of a pair (left
//!   Shift while right Shift is held) leaves the flag set, so it's reported as a second
//!   press.

use std::collections::{HashMap, HashSet};

use crate::keymap::{self, CAPS_LOCK, PAUSE, Scancode};

/// One keyboard event for the remote.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyOut {
    Key {
        scancode: Scancode,
        down: bool,
    },
    /// The Pause key ([`crate::engine::InputEvent::Pause`]).
    Pause,
}

/// How the platform reports modifier keys.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModifierEvents {
    /// One press and one release per physical press, like any other key (Wayland,
    /// X11, Windows).
    Keys,
    /// Derived from the modifier flags (GDK on macOS): see the module docs.
    Flags,
}

impl ModifierEvents {
    /// This platform's.
    pub const NATIVE: Self = if cfg!(target_os = "macos") {
        Self::Flags
    } else {
        Self::Keys
    };
}

const fn sc(code: u8, extended: bool) -> Scancode {
    Scancode { code, extended }
}

const LEFT_CTRL: Scancode = sc(0x1D, false);
const RIGHT_CTRL: Scancode = sc(0x1D, true);

/// Keys that have a left and a right hand (or are otherwise reported through
/// modifier flags on macOS): Shift, Ctrl, Alt, Windows (Command).
/// Shift first.
const MODIFIERS: [Scancode; 8] = [
    sc(0x2A, false),
    sc(0x36, false),
    LEFT_CTRL,
    RIGHT_CTRL,
    sc(0x38, false),
    sc(0x38, true),
    sc(0x5B, true),
    sc(0x5C, true),
];

/// The keys held on the remote computer.
#[derive(Debug, Default)]
pub struct HeldKeys {
    /// Physical key → the key sent for it.
    held: HashMap<Scancode, Scancode>,
}

impl HeldKeys {
    /// The events that tell the remote about one local key event: `key` is the
    /// physical key; `command_as_ctrl` sends the Windows (⌘) keys as Ctrl.
    pub fn key(
        &mut self,
        key: Scancode,
        down: bool,
        mode: ModifierEvents,
        command_as_ctrl: bool,
    ) -> Vec<KeyOut> {
        let mut down = down;
        if mode == ModifierEvents::Flags {
            if key == CAPS_LOCK {
                return vec![
                    KeyOut::Key {
                        scancode: key,
                        down: true,
                    },
                    KeyOut::Key {
                        scancode: key,
                        down: false,
                    },
                ];
            }
            // A second press of a held modifier: it was released while its pair stays
            // held (modifiers don't repeat on macOS).
            if down && MODIFIERS.contains(&key) && self.held.contains_key(&key) {
                down = false;
            }
        }
        if down {
            if key == PAUSE && !self.ctrl_held() {
                return vec![KeyOut::Pause];
            }
            let sent = if command_as_ctrl {
                keymap::command_as_ctrl(key)
            } else {
                key
            };
            self.held.insert(key, sent);
            return vec![KeyOut::Key {
                scancode: sent,
                down: true,
            }];
        }
        let Some(sent) = self.held.remove(&key) else {
            return Vec::new();
        };
        // Another physical key still holds the same remote key (⌃ and ⌘ as Ctrl).
        if self.held.values().any(|&v| v == sent) {
            return Vec::new();
        }
        vec![KeyOut::Key {
            scancode: sent,
            down: false,
        }]
    }

    fn ctrl_held(&self) -> bool {
        self.held
            .values()
            .any(|&v| v == LEFT_CTRL || v == RIGHT_CTRL)
    }

    /// Whether a modifier other than Shift is held: the next key is a shortcut, not text.
    pub fn shortcut_held(&self) -> bool {
        self.held.values().any(|v| MODIFIERS[2..].contains(v))
    }

    /// The events for a key of an on-screen keyboard on Android. Those report some keys
    /// as presses with no release, so only a modifier stays down.
    pub fn virtual_key(&mut self, key: Scancode, down: bool) -> Vec<KeyOut> {
        let mut out = self.key(key, down, ModifierEvents::Keys, false);
        if down && !MODIFIERS.contains(&key) {
            out.extend(self.key(key, false, ModifierEvents::Keys, false));
        }
        out
    }

    /// A key for a character of an on-screen keyboard while a shortcut is held, with
    /// Shift around it if the character needs Shift and none is held.
    pub fn virtual_shortcut(&mut self, key: Scancode, shift: bool) -> Vec<KeyOut> {
        let shift = shift && !self.held.values().any(|v| MODIFIERS[..2].contains(v));
        let mut out = Vec::new();
        if shift {
            out.extend(self.virtual_key(MODIFIERS[0], true));
        }
        out.extend(self.virtual_key(key, true));
        if shift {
            out.extend(self.virtual_key(MODIFIERS[0], false));
        }
        out
    }

    /// Forget every held key, returning the remote keys to release.
    pub fn release_all(&mut self) -> Vec<Scancode> {
        let keys: HashSet<Scancode> = self.held.drain().map(|(_, sent)| sent).collect();
        keys.into_iter().collect()
    }

    /// Forget every held key (the session ended).
    pub fn clear(&mut self) {
        self.held.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: Scancode = sc(0x1E, false);
    const LSHIFT: Scancode = sc(0x2A, false);
    const RSHIFT: Scancode = sc(0x36, false);

    fn key(scancode: Scancode, down: bool) -> KeyOut {
        KeyOut::Key { scancode, down }
    }

    #[test]
    fn press_and_release() {
        let mut h = HeldKeys::default();
        assert_eq!(h.key(A, true, ModifierEvents::Keys, false), [key(A, true)]);
        // Key repeat: sent again.
        assert_eq!(h.key(A, true, ModifierEvents::Keys, false), [key(A, true)]);
        assert_eq!(
            h.key(A, false, ModifierEvents::Keys, false),
            [key(A, false)]
        );
        // A release whose press the remote never saw.
        assert_eq!(h.key(A, false, ModifierEvents::Keys, false), []);
    }

    #[test]
    fn virtual_keys_come_up_by_themselves() {
        let mut h = HeldKeys::default();
        assert_eq!(h.virtual_key(A, true), [key(A, true), key(A, false)]);
        assert_eq!(h.virtual_key(A, false), []);
        assert_eq!(h.virtual_key(LSHIFT, true), [key(LSHIFT, true)]);
        assert!(!h.shortcut_held());
        assert_eq!(h.virtual_key(LEFT_CTRL, true), [key(LEFT_CTRL, true)]);
        assert!(h.shortcut_held());
        assert_eq!(h.virtual_key(LEFT_CTRL, false), [key(LEFT_CTRL, false)]);
        assert!(!h.shortcut_held());
    }

    #[test]
    fn a_shortcut_symbol_gets_its_shift() {
        let mut h = HeldKeys::default();
        let (slash, shift) = keymap::us_ascii('?').unwrap();
        assert!(shift);
        h.virtual_key(LEFT_CTRL, true);
        assert_eq!(
            h.virtual_shortcut(slash, true),
            [
                key(LSHIFT, true),
                key(slash, true),
                key(slash, false),
                key(LSHIFT, false)
            ]
        );
        // Not twice, and the user's own Shift stays down.
        h.virtual_key(LSHIFT, true);
        assert_eq!(
            h.virtual_shortcut(slash, true),
            [key(slash, true), key(slash, false)]
        );
        assert!(h.held.contains_key(&LSHIFT));
        assert_eq!(h.virtual_shortcut(A, false), [key(A, true), key(A, false)]);
    }

    #[test]
    fn release_all_releases_what_is_held() {
        let mut h = HeldKeys::default();
        h.key(LSHIFT, true, ModifierEvents::Keys, false);
        h.key(A, true, ModifierEvents::Keys, false);
        h.key(A, false, ModifierEvents::Keys, false);
        assert_eq!(h.release_all(), [LSHIFT]);
        assert_eq!(h.release_all(), []);
        assert_eq!(h.key(LSHIFT, false, ModifierEvents::Keys, false), []);
    }

    #[test]
    fn pause_is_sent_as_pause_and_break_with_ctrl() {
        for mode in [ModifierEvents::Keys, ModifierEvents::Flags] {
            let mut h = HeldKeys::default();
            assert_eq!(h.key(PAUSE, true, mode, false), [KeyOut::Pause]);
            assert_eq!(h.key(PAUSE, false, mode, false), []);
            for ctrl in [LEFT_CTRL, RIGHT_CTRL] {
                h.key(ctrl, true, mode, false);
                assert_eq!(h.key(PAUSE, true, mode, false), [key(PAUSE, true)]);
                // Released after Ctrl: still Break's release.
                h.key(ctrl, false, mode, false);
                assert_eq!(h.key(PAUSE, false, mode, false), [key(PAUSE, false)]);
            }
        }
    }

    #[test]
    fn caps_lock_from_flags_is_a_tap_per_event() {
        let mut h = HeldKeys::default();
        let tap = [key(CAPS_LOCK, true), key(CAPS_LOCK, false)];
        // On (reported as a press), then off (reported as a release).
        assert_eq!(h.key(CAPS_LOCK, true, ModifierEvents::Flags, false), tap);
        assert_eq!(h.key(CAPS_LOCK, false, ModifierEvents::Flags, false), tap);
        assert_eq!(h.release_all(), []);
        // Elsewhere Caps Lock is an ordinary key.
        assert_eq!(
            h.key(CAPS_LOCK, true, ModifierEvents::Keys, false),
            [key(CAPS_LOCK, true)]
        );
        assert_eq!(
            h.key(CAPS_LOCK, false, ModifierEvents::Keys, false),
            [key(CAPS_LOCK, false)]
        );
    }

    #[test]
    fn command_as_ctrl_shares_one_ctrl_with_ctrl() {
        const CMD: Scancode = sc(0x5B, true);
        for mode in [ModifierEvents::Keys, ModifierEvents::Flags] {
            let mut h = HeldKeys::default();
            assert_eq!(h.key(CMD, true, mode, true), [key(LEFT_CTRL, true)]);
            assert_eq!(h.key(LEFT_CTRL, true, mode, true), [key(LEFT_CTRL, true)]);
            // ⌘ up while ⌃ is held: Ctrl stays down; ⌃ up releases it.
            assert_eq!(h.key(CMD, false, mode, true), []);
            assert_eq!(h.key(LEFT_CTRL, false, mode, true), [key(LEFT_CTRL, false)]);
            // release_all sends each remote key once.
            h.key(CMD, true, mode, true);
            h.key(LEFT_CTRL, true, mode, true);
            assert_eq!(h.release_all(), [LEFT_CTRL]);
        }
        // Without the mapping ⌘ is the Windows key.
        let mut h = HeldKeys::default();
        assert_eq!(
            h.key(CMD, true, ModifierEvents::Keys, false),
            [key(CMD, true)]
        );
    }

    #[test]
    fn a_modifier_released_while_its_pair_is_held_is_released() {
        let mut h = HeldKeys::default();
        let f = ModifierEvents::Flags;
        // Left Shift, right Shift; left released (the flag stays set: GDK says press).
        assert_eq!(h.key(LSHIFT, true, f, false), [key(LSHIFT, true)]);
        assert_eq!(h.key(RSHIFT, true, f, false), [key(RSHIFT, true)]);
        assert_eq!(h.key(LSHIFT, true, f, false), [key(LSHIFT, false)]);
        assert_eq!(h.key(RSHIFT, false, f, false), [key(RSHIFT, false)]);
        assert_eq!(h.release_all(), []);
        // Ordinary keys repeat as usual.
        assert_eq!(h.key(A, true, f, false), [key(A, true)]);
        assert_eq!(h.key(A, true, f, false), [key(A, true)]);
        // Elsewhere a second press is a repeat.
        let mut h = HeldKeys::default();
        h.key(LSHIFT, true, ModifierEvents::Keys, false);
        assert_eq!(
            h.key(LSHIFT, true, ModifierEvents::Keys, false),
            [key(LSHIFT, true)]
        );
    }
}
