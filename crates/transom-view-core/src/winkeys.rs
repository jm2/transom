// SPDX-License-Identifier: Apache-2.0
//! Windows: the physical key behind each GDK key event.
//!
//! GDK on Windows reports a key's virtual-key code as the hardware keycode. Virtual-key
//! codes follow the keyboard layout (on AZERTY the A key is `VK_Q`), and RDP wants the
//! physical key, which Windows puts in each key message's `lParam` and GDK drops. So a
//! display message filter (GDK runs it just before translating each message) records
//! the key messages in order, and the widget takes each one back when the matching
//! GDK key event reaches it.
//!
//! GDK translates every pending message before it emits the first event, so a few
//! messages can be waiting at once. An event takes the first message for its key with
//! its own timestamp (GDK stamps the event with the message's, unless messages came
//! out of order: then the latest one sent before it). Key events that never reach the
//! widget (another widget had focus, a shortcut took them, GDK ignored the message)
//! leave entries behind; they're dropped once a later one matches, or once they're too
//! old.
//!
//! Every key sent as pressed is remembered under its keycode until its release, so a
//! release whose message went missing still releases what was pressed. A press with no
//! message, or none with a scancode (injected input), is sent as its virtual-key code's
//! key, which may be the wrong one of two that share a keycode (Enter and keypad Enter;
//! with NumLock off, Home and keypad 7). So a release releases its own key and any
//! guessed one on its keycode, and a release with no message releases every key on its
//! keycode. A key released early while still held goes back down with its next repeat;
//! one left down on the remote would stay down (and repeat there). What's remembered is
//! forgotten when the view gains focus ([`WindowsKeyLog::forget_held`]): it released
//! every key on the remote when it lost focus, and a release that happened elsewhere
//! never reached it.
//!
//! With a layout that has AltGr, Windows sends a left Ctrl press ahead of the right
//! Alt press, with the same timestamp and nothing else to tell it apart (seen on
//! Windows 11 24H2: both `lParam`s are those of the real keys). The remote makes its
//! own Ctrl from AltGr when its layout has one; sent along, it would turn AltGr+Q into
//! Ctrl+AltGr+Q (no `@` in a Linux session). So that press is dropped. A real left
//! Ctrl pressed within the same clock tick (about 16 ms) before right Alt is dropped
//! too: that chord loses its Ctrl. Releases are never dropped: the remote releases what
//! it was told was pressed, so nothing can stay stuck.
//!
//! Plain logic, compiled everywhere so it's tested on every platform.

use std::collections::{HashMap, VecDeque};

use crate::keymap::{self, PAUSE, Scancode};

const WM_KEYDOWN: u32 = 0x0100;
const WM_KEYUP: u32 = 0x0101;
const WM_SYSKEYDOWN: u32 = 0x0104;
const WM_SYSKEYUP: u32 = 0x0105;

const VK_SHIFT: u16 = 0x10;
const VK_CONTROL: u16 = 0x11;
const VK_MENU: u16 = 0x12;
const VK_PAUSE: u16 = 0x13;
const VK_NUMLOCK: u16 = 0x90;
const VK_PROCESSKEY: u16 = 0xE5;

/// The most messages kept waiting.
const CAPACITY: usize = 64;
/// Messages older than this (by their own timestamps) aren't the event's.
const MAX_AGE_MS: u32 = 1000;

/// What a key message says about the key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowsKey {
    Key(Scancode),
    /// Not a key the user pressed: send nothing.
    Ignore,
    /// No scancode (input injected as a virtual-key code or a character), or no
    /// message recorded.
    Unknown,
}

/// The physical key in a key message: bits 16–23 of `lParam` hold its set-1 scancode,
/// bit 24 the E0 prefix. `vk` is the message's virtual-key code.
pub fn decode(vk: u16, lparam: isize) -> WindowsKey {
    let code = ((lparam >> 16) & 0xFF) as u8;
    let extended = lparam & (1 << 24) != 0;
    match (vk, code, extended) {
        (_, 0, _) => WindowsKey::Unknown,
        // Windows reports Pause as NumLock's scancode (the tail of E1 1D 45)…
        (VK_PAUSE, ..) => WindowsKey::Key(PAUSE),
        // …and NumLock as an extended key, which RDP's NumLock isn't.
        (VK_NUMLOCK, ..) => WindowsKey::Key(Scancode {
            code: 0x45,
            extended: false,
        }),
        // Right Shift is sometimes reported extended (FreeRDP's Windows client fixes it
        // up the same way).
        (_, 0x36, true) => WindowsKey::Key(Scancode {
            code: 0x36,
            extended: false,
        }),
        // E0 2A is the keyboard's fake Shift, should it come through, never the left
        // Shift key. (The Shift releases and presses Windows itself puts around keypad
        // keys with NumLock on and Shift held carry the plain 0x2A: they go through.)
        (_, 0x2A, true) => WindowsKey::Ignore,
        _ => WindowsKey::Key(Scancode { code, extended }),
    }
}

/// GDK reports the left/right modifier virtual-key codes (`VK_RCONTROL`…); the
/// messages carry the generic ones.
fn generic(vk: u16) -> u16 {
    match vk {
        0xA0 | 0xA1 => VK_SHIFT,
        0xA2 | 0xA3 => VK_CONTROL,
        0xA4 | 0xA5 => VK_MENU,
        _ => vk,
    }
}

#[derive(Debug, Clone, Copy)]
struct Message {
    vk: u16,
    down: bool,
    time: u32,
    key: WindowsKey,
}

/// The keys behind a GDK key event ([`WindowsKeyLog::take`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Taken {
    /// Press or release these: usually one key; none for a key the user didn't press
    /// ([`WindowsKey::Ignore`]); more for a release that may be any of several held
    /// keys (module docs).
    Keys(Vec<Scancode>),
    /// No scancode, and none to guess from the virtual-key code (a character key).
    Unknown,
}

/// A key sent as pressed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Held {
    key: Scancode,
    /// Its press's message said so; otherwise it's the virtual-key code's guess.
    known: bool,
}

/// Key messages waiting for their GDK events. See the module docs.
#[derive(Debug, Default)]
pub struct WindowsKeyLog {
    pending: VecDeque<Message>,
    /// GDK keycode of each held key → the keys its presses were sent as, oldest first.
    pressed: HashMap<u32, Vec<Held>>,
}

impl WindowsKeyLog {
    /// Record a window message (any kind: only key messages are kept). `time` is the
    /// message's timestamp (`MSG::time`).
    pub fn message(&mut self, message: u32, wparam: usize, lparam: isize, time: u32) {
        let down = match message {
            WM_KEYDOWN | WM_SYSKEYDOWN => true,
            WM_KEYUP | WM_SYSKEYUP => false,
            _ => return,
        };
        let vk = generic(wparam as u16);
        // GDK makes no event for keys meant for the IME, nor for repeats of Shift, Ctrl
        // and Alt (on WM_KEYDOWN only; bit 30 is "was already down").
        let repeat = lparam & (1 << 30) != 0;
        if vk == VK_PROCESSKEY
            || (message == WM_KEYDOWN && repeat && matches!(vk, VK_SHIFT | VK_CONTROL | VK_MENU))
        {
            return;
        }
        if self.pending.len() == CAPACITY {
            self.pending.pop_front();
        }
        self.pending.push_back(Message {
            vk,
            down,
            time,
            key: decode(vk, lparam),
        });
    }

    /// Forget the keys remembered as pressed. For when the view gains focus: the remote
    /// has nothing held then, and keys released while it was elsewhere left entries
    /// that would hide a guessed press from its release.
    pub fn forget_held(&mut self) {
        self.pressed.clear();
    }

    /// The key behind a GDK key event: `keycode` as GDK reports it, `time` the event's
    /// timestamp (GDK's is the message's, or a little later if messages came out of
    /// order).
    pub fn take(&mut self, keycode: u32, down: bool, time: u32) -> Taken {
        let vk = generic(keycode as u16);
        // How long before `time` a message was sent; negative: after.
        let age = |m: &Message| time.wrapping_sub(m.time) as i32;
        while self
            .pending
            .front()
            .is_some_and(|m| age(m) > MAX_AGE_MS as i32)
        {
            self.pending.pop_front();
        }
        let ours = |m: &Message| m.vk == vk && m.down == down;
        let found = self
            .pending
            .iter()
            .position(|m| ours(m) && m.time == time)
            .or_else(|| self.pending.iter().rposition(|m| ours(m) && age(m) >= 0));
        let key = match found {
            Some(i) => {
                let fake_ctrl = self
                    .pending
                    .get(i + 1)
                    .is_some_and(|next| is_altgr_ctrl(&self.pending[i], next));
                // Anything before it was a message whose event went elsewhere.
                let m = self.pending.drain(..=i).next_back();
                match m {
                    Some(_) if fake_ctrl => WindowsKey::Ignore,
                    Some(m) => m.key,
                    None => WindowsKey::Unknown,
                }
            }
            None => WindowsKey::Unknown,
        };
        // Not a key the user pressed or released (a fake Shift): held keys stay held.
        if key == WindowsKey::Ignore {
            return Taken::Keys(Vec::new());
        }
        // The message's key, or else the virtual-key code's guess.
        let (own, known) = match key {
            WindowsKey::Key(sc) => (Some(sc), true),
            _ => (keymap::from_windows_vk(keycode), false),
        };
        if down {
            let Some(sc) = own else {
                return Taken::Unknown;
            };
            let held = self.pressed.entry(keycode).or_default();
            match held.iter_mut().find(|h| h.key == sc) {
                Some(h) => h.known |= known,
                None => held.push(Held { key: sc, known }),
            }
            return Taken::Keys(vec![sc]);
        }
        // A release whose message names its key releases that one, and any guessed
        // one on its keycode (it may have been this key); one with no message, every
        // key on its keycode.
        let held = self.pressed.remove(&keycode).unwrap_or_default();
        let (released, kept): (Vec<Held>, Vec<Held>) = held
            .into_iter()
            .partition(|h| !known || !h.known || Some(h.key) == own);
        if !kept.is_empty() {
            self.pressed.insert(keycode, kept);
        }
        let mut keys = Vec::new();
        if known {
            keys.extend(own);
        }
        for h in released {
            if !keys.contains(&h.key) {
                keys.push(h.key);
            }
        }
        // Nothing held: the guess (HeldKeys drops it if its press was never sent).
        if keys.is_empty() {
            keys.extend(own);
        }
        if keys.is_empty() {
            return Taken::Unknown;
        }
        Taken::Keys(keys)
    }
}

/// `m` is the left Ctrl press Windows sends ahead of AltGr's: `next` is a right Alt
/// press with the same timestamp. See the module docs.
fn is_altgr_ctrl(m: &Message, next: &Message) -> bool {
    const LEFT_CTRL: WindowsKey = WindowsKey::Key(Scancode {
        code: 0x1D,
        extended: false,
    });
    const RIGHT_ALT: WindowsKey = WindowsKey::Key(Scancode {
        code: 0x38,
        extended: true,
    });
    m.down && m.key == LEFT_CTRL && next.down && next.key == RIGHT_ALT && next.time == m.time
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lparam(code: u8, extended: bool, repeat: bool) -> isize {
        1 | (code as isize) << 16 | (extended as isize) << 24 | (repeat as isize) << 30
    }

    fn key(code: u8, extended: bool) -> WindowsKey {
        WindowsKey::Key(Scancode { code, extended })
    }

    /// `take`'s result for one key.
    fn one(code: u8, extended: bool) -> Taken {
        Taken::Keys(vec![Scancode { code, extended }])
    }

    const NONE: Taken = Taken::Keys(Vec::new());

    #[test]
    fn decodes_the_scancode_not_the_virtual_key() {
        // AZERTY: the key that types A is VK_A on QWERTY but sits where Q is.
        assert_eq!(decode(0x41, lparam(0x10, false, false)), key(0x10, false));
        assert_eq!(decode(0x25, lparam(0x4B, true, false)), key(0x4B, true)); // Left
        assert_eq!(decode(0x0D, lparam(0x1C, true, false)), key(0x1C, true)); // KP Enter
        assert_eq!(decode(0x11, lparam(0x1D, true, false)), key(0x1D, true)); // Right Ctrl
    }

    #[test]
    fn decodes_windows_quirks() {
        assert_eq!(
            decode(VK_PAUSE, lparam(0x45, false, false)),
            WindowsKey::Key(PAUSE)
        );
        assert_eq!(
            decode(VK_NUMLOCK, lparam(0x45, true, false)),
            key(0x45, false)
        );
        assert_eq!(
            decode(VK_SHIFT, lparam(0x36, true, false)),
            key(0x36, false)
        );
        assert_eq!(
            decode(VK_SHIFT, lparam(0x2A, true, false)),
            WindowsKey::Ignore
        );
        assert_eq!(
            decode(VK_SHIFT, lparam(0x2A, false, false)),
            key(0x2A, false)
        );
        // Ctrl+Break.
        assert_eq!(decode(0x03, lparam(0x46, true, false)), key(0x46, true));
        // Injected without a scancode (VK_PACKET carries a character).
        assert_eq!(decode(0xE7, lparam(0, false, false)), WindowsKey::Unknown);
    }

    #[test]
    fn events_take_their_own_messages_in_order() {
        let mut log = WindowsKeyLog::default();
        // Two presses of the same virtual key from different keys (Enter, keypad
        // Enter) translated before either event is emitted.
        log.message(WM_KEYDOWN, 0x0D, lparam(0x1C, false, false), 100);
        log.message(WM_KEYDOWN, 0x0D, lparam(0x1C, true, false), 100);
        log.message(WM_KEYUP, 0x0D, lparam(0x1C, false, false), 110);
        assert_eq!(log.take(0x0D, true, 100), one(0x1C, false));
        assert_eq!(log.take(0x0D, true, 100), one(0x1C, true));
        assert_eq!(log.take(0x0D, false, 110), one(0x1C, false));
        // No message for this release: keypad Enter, still held, is released.
        assert_eq!(log.take(0x0D, false, 110), one(0x1C, true));
        // Nothing held: VK_RETURN's key.
        assert_eq!(log.take(0x0D, false, 110), one(0x1C, false));
    }

    #[test]
    fn left_and_right_modifiers_match_gdks_keycodes() {
        let mut log = WindowsKeyLog::default();
        log.message(WM_KEYDOWN, 0x11, lparam(0x1D, true, false), 5);
        log.message(WM_SYSKEYDOWN, 0x12, lparam(0x38, false, false), 6);
        assert_eq!(log.take(0xA3, true, 5), one(0x1D, true)); // VK_RCONTROL
        assert_eq!(log.take(0xA4, true, 6), one(0x38, false)); // VK_LMENU (or VK_MENU)
    }

    #[test]
    fn messages_gdk_drops_are_not_kept() {
        let mut log = WindowsKeyLog::default();
        log.message(WM_KEYDOWN, 0x11, lparam(0x1D, false, false), 1);
        log.message(WM_KEYDOWN, 0x11, lparam(0x1D, false, true), 2); // repeat: dropped
        log.message(
            WM_KEYDOWN,
            VK_PROCESSKEY as usize,
            lparam(0x1E, false, false),
            3,
        );
        log.message(0x0102, 0x61, 0, 3); // WM_CHAR
        assert_eq!(log.pending.len(), 1);
        // Other keys do repeat.
        log.message(WM_KEYDOWN, 0x41, lparam(0x1E, false, true), 4);
        assert_eq!(log.pending.len(), 2);
    }

    #[test]
    fn messages_whose_events_went_elsewhere_are_dropped() {
        let mut log = WindowsKeyLog::default();
        // Typed into another widget: never taken.
        log.message(WM_KEYDOWN, 0x41, lparam(0x1E, false, false), 10);
        log.message(WM_KEYUP, 0x41, lparam(0x1E, false, false), 20);
        log.message(WM_KEYDOWN, 0x42, lparam(0x30, false, false), 30);
        assert_eq!(log.take(0x42, true, 30), one(0x30, false));
        assert!(log.pending.is_empty());
        // Too old to be this event's, though it would match.
        log.message(WM_KEYDOWN, 0x41, lparam(0x1E, false, false), 1_000);
        assert_eq!(log.take(0x41, true, 5_000), Taken::Unknown);
        assert!(log.pending.is_empty());
        // Sent after the event: not its message.
        log.message(WM_KEYDOWN, 0x41, lparam(0x1E, false, false), 6_000);
        assert_eq!(log.take(0x41, true, 5_990), Taken::Unknown);
        assert_eq!(log.pending.len(), 1);
        // Timestamps wrap around.
        let mut log = WindowsKeyLog::default();
        log.message(WM_KEYDOWN, 0x41, lparam(0x1E, false, false), u32::MAX - 5);
        assert_eq!(log.take(0x41, true, 3), one(0x1E, false));
    }

    /// Recorded on Windows 11 24H2 with a German layout (Y, AltGr+Q, then left Ctrl and
    /// right Alt 47 ms apart): only the left Ctrl press that shares AltGr's timestamp
    /// is dropped.
    #[test]
    fn altgrs_left_ctrl_is_dropped() {
        let mut log = WindowsKeyLog::default();
        for (msg, vk, lp, t) in [
            (WM_KEYDOWN, 0x5A, 0x0015_0001, 555_703), // Y key: VK_Z on German
            (WM_KEYDOWN, 0x11, 0x001D_0001, 556_093), // AltGr's left Ctrl
            (WM_KEYDOWN, 0x12, 0x2138_0001, 556_093), // right Alt
            (WM_KEYDOWN, 0x51, 0x2010_0001, 556_125),
            (WM_KEYUP, 0x51, 0xE010_0001_u32 as i32 as isize, 556_171),
            (WM_SYSKEYUP, 0x11, 0xE01D_0001_u32 as i32 as isize, 556_218),
            (WM_KEYUP, 0x12, 0xC138_0001_u32 as i32 as isize, 556_218),
            (WM_KEYDOWN, 0x11, 0x001D_0001, 556_546), // a real chord
            (WM_KEYDOWN, 0x12, 0x2138_0001, 556_593),
        ] {
            log.message(msg, vk, lp, t);
        }
        assert_eq!(log.take(0x5A, true, 555_703), one(0x15, false));
        assert_eq!(log.take(0x11, true, 556_093), NONE);
        assert_eq!(log.take(0xA5, true, 556_093), one(0x38, true)); // VK_RMENU
        assert_eq!(log.take(0x51, true, 556_125), one(0x10, false));
        assert_eq!(log.take(0x51, false, 556_171), one(0x10, false));
        // The release goes through (HeldKeys drops it: its press was never sent).
        assert_eq!(log.take(0x11, false, 556_218), one(0x1D, false));
        assert_eq!(log.take(0xA5, false, 556_218), one(0x38, true));
        assert_eq!(log.take(0x11, true, 556_546), one(0x1D, false));
        assert_eq!(log.take(0xA5, true, 556_593), one(0x38, true));
    }

    #[test]
    fn an_older_message_for_the_same_key_isnt_taken() {
        let mut log = WindowsKeyLog::default();
        // Enter typed into another widget (its events never reach the view), then
        // keypad Enter in the session.
        log.message(WM_KEYDOWN, 0x0D, lparam(0x1C, false, false), 100);
        log.message(WM_KEYUP, 0x0D, lparam(0x1C, false, false), 110);
        log.message(WM_KEYDOWN, 0x0D, lparam(0x1C, true, false), 200);
        log.message(WM_KEYUP, 0x0D, lparam(0x1C, true, false), 210);
        assert_eq!(log.take(0x0D, true, 200), one(0x1C, true));
        assert_eq!(log.take(0x0D, false, 210), one(0x1C, true));
        assert!(log.pending.is_empty());
        // Messages out of order (the event's timestamp is later): the oldest one sent
        // before it.
        log.message(WM_KEYDOWN, 0x41, lparam(0x1E, false, false), 300);
        assert_eq!(log.take(0x41, true, 305), one(0x1E, false));
    }

    #[test]
    fn a_release_without_its_message_releases_what_was_pressed() {
        let mut log = WindowsKeyLog::default();
        log.message(WM_KEYDOWN, 0x41, lparam(0x10, false, false), 1);
        assert_eq!(log.take(0x41, true, 1), one(0x10, false)); // AZERTY A
        // Its release message was lost (evicted, or never recorded).
        assert_eq!(log.take(0x41, false, 50), one(0x10, false));
        // Only once.
        assert_eq!(log.take(0x41, false, 60), Taken::Unknown);
    }

    #[test]
    fn a_restamped_event_takes_the_latest_message_before_it() {
        let mut log = WindowsKeyLog::default();
        // Enter at 100 went to another widget; keypad Enter's message is at 200 but
        // GDK restamped its event to 201.
        log.message(WM_KEYDOWN, 0x0D, lparam(0x1C, false, false), 100);
        log.message(WM_KEYDOWN, 0x0D, lparam(0x1C, true, false), 200);
        assert_eq!(log.take(0x0D, true, 201), one(0x1C, true));
        assert!(log.pending.is_empty());
    }

    #[test]
    fn two_held_keys_with_one_keycode_are_both_released() {
        const ENTER: Scancode = Scancode {
            code: 0x1C,
            extended: false,
        };
        const KP_ENTER: Scancode = Scancode {
            code: 0x1C,
            extended: true,
        };
        // Enter, then keypad Enter (both VK_RETURN), held together.
        let hold_both = |log: &mut WindowsKeyLog| {
            log.message(WM_KEYDOWN, 0x0D, lparam(0x1C, false, false), 10);
            log.message(WM_KEYDOWN, 0x0D, lparam(0x1C, true, false), 20);
            assert_eq!(log.take(0x0D, true, 10), one(0x1C, false));
            assert_eq!(log.take(0x0D, true, 20), one(0x1C, true));
        };
        // Enter's release has its message; keypad Enter's went missing.
        let mut log = WindowsKeyLog::default();
        hold_both(&mut log);
        log.message(WM_KEYUP, 0x0D, lparam(0x1C, false, false), 30);
        assert_eq!(log.take(0x0D, false, 30), one(0x1C, false));
        assert_eq!(log.take(0x0D, false, 40), one(0x1C, true));
        assert!(log.pressed.is_empty());
        // Enter's went missing: either could be the one, so both are released, and
        // keypad Enter's own release changes nothing (HeldKeys drops it).
        let mut log = WindowsKeyLog::default();
        hold_both(&mut log);
        assert_eq!(
            log.take(0x0D, false, 30),
            Taken::Keys(vec![ENTER, KP_ENTER])
        );
        log.message(WM_KEYUP, 0x0D, lparam(0x1C, true, false), 40);
        assert_eq!(log.take(0x0D, false, 40), one(0x1C, true));
        assert!(log.pressed.is_empty());
    }

    #[test]
    fn a_guessed_press_is_released_with_its_keycode() {
        const ENTER: Scancode = Scancode {
            code: 0x1C,
            extended: false,
        };
        const KP_ENTER: Scancode = Scancode {
            code: 0x1C,
            extended: true,
        };
        // Keypad Enter, then a repeat whose message is missing: VK_RETURN's guess is
        // Enter. Keypad Enter's release releases the guess too.
        let mut log = WindowsKeyLog::default();
        log.message(WM_KEYDOWN, 0x0D, lparam(0x1C, true, false), 10);
        assert_eq!(log.take(0x0D, true, 10), one(0x1C, true));
        assert_eq!(log.take(0x0D, true, 40), one(0x1C, false));
        log.message(WM_KEYUP, 0x0D, lparam(0x1C, true, false), 50);
        assert_eq!(
            log.take(0x0D, false, 50),
            Taken::Keys(vec![KP_ENTER, ENTER])
        );
        assert!(log.pressed.is_empty());
        // A guess its own key's message confirms stays held.
        log.message(WM_KEYDOWN, 0x0D, lparam(0x1C, false, true), 70);
        log.message(WM_KEYDOWN, 0x0D, lparam(0x1C, true, false), 80);
        log.message(WM_KEYUP, 0x0D, lparam(0x1C, true, false), 90);
        log.message(WM_KEYUP, 0x0D, lparam(0x1C, false, false), 100);
        assert_eq!(log.take(0x0D, true, 60), one(0x1C, false)); // no message: guess
        assert_eq!(log.take(0x0D, true, 70), one(0x1C, false)); // repeat: confirmed
        assert_eq!(log.take(0x0D, true, 80), one(0x1C, true));
        assert_eq!(log.take(0x0D, false, 90), one(0x1C, true));
        assert_eq!(log.take(0x0D, false, 100), one(0x1C, false));
        assert!(log.pressed.is_empty());
        // No guess for a character key: the view sends the character.
        assert_eq!(log.take(0x41, true, 200), Taken::Unknown);
        assert!(log.pressed.is_empty());
    }

    #[test]
    fn presses_from_an_earlier_focus_are_forgotten() {
        const ENTER: Scancode = Scancode {
            code: 0x1C,
            extended: false,
        };
        const KP_ENTER: Scancode = Scancode {
            code: 0x1C,
            extended: true,
        };
        let mut log = WindowsKeyLog::default();
        // Enter pressed in the session, released after focus moved elsewhere.
        log.message(WM_KEYDOWN, 0x0D, lparam(0x1C, false, false), 10);
        assert_eq!(log.take(0x0D, true, 10), one(0x1C, false));
        log.forget_held();
        assert!(log.pressed.is_empty());
        // Back in the session: keypad Enter, a repeat with no message (guessed as
        // Enter), keypad Enter's release. The guess goes with it.
        log.message(WM_KEYDOWN, 0x0D, lparam(0x1C, true, false), 100);
        assert_eq!(log.take(0x0D, true, 100), one(0x1C, true));
        assert_eq!(log.take(0x0D, true, 130), one(0x1C, false));
        log.message(WM_KEYUP, 0x0D, lparam(0x1C, true, false), 140);
        assert_eq!(
            log.take(0x0D, false, 140),
            Taken::Keys(vec![KP_ENTER, ENTER])
        );
        assert!(log.pressed.is_empty());
    }

    /// Shift+Left on a PS/2 keyboard with NumLock off: the keyboard wraps the gray key
    /// in a fake Shift release and press (E0 AA, E0 2A), which GDK reports as left
    /// Shift.
    #[test]
    fn a_fake_shift_release_leaves_shift_held() {
        let mut log = WindowsKeyLog::default();
        for (msg, vk, lp, t) in [
            (WM_KEYDOWN, 0x10, lparam(0x2A, false, false), 10),
            (WM_KEYUP, 0x10, lparam(0x2A, true, false), 20),
            (WM_KEYDOWN, 0x25, lparam(0x4B, true, false), 20),
            (WM_KEYUP, 0x25, lparam(0x4B, true, false), 30),
            (WM_KEYDOWN, 0x10, lparam(0x2A, true, false), 30),
            (WM_KEYUP, 0x10, lparam(0x2A, false, false), 40),
        ] {
            log.message(msg, vk, lp, t);
        }
        assert_eq!(log.take(0x10, true, 10), one(0x2A, false));
        assert_eq!(log.take(0x10, false, 20), NONE);
        assert_eq!(log.take(0x25, true, 20), one(0x4B, true));
        assert_eq!(log.take(0x25, false, 30), one(0x4B, true));
        assert_eq!(log.take(0x10, true, 30), NONE);
        assert_eq!(log.take(0x10, false, 40), one(0x2A, false));
        assert!(log.pressed.is_empty());
    }

    #[test]
    fn the_log_is_bounded() {
        let mut log = WindowsKeyLog::default();
        for i in 0..1000 {
            log.message(WM_KEYDOWN, 0x41, lparam(0x1E, false, false), i);
        }
        assert_eq!(log.pending.len(), CAPACITY);
    }
}
