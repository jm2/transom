// SPDX-License-Identifier: Apache-2.0
//! Transom's input events as RDP fast-path input events.

use ironrdp_pdu::input::fast_path::{FastPathInputEvent, KeyboardFlags, SynchronizeFlags};
use ironrdp_pdu::input::mouse::PointerFlags;
use ironrdp_pdu::input::mouse_x::PointerXFlags;
use ironrdp_pdu::input::{MousePdu, MouseXPdu};
use transom_view_core::engine::{InputEvent, MouseButton};

/// Set-1 scancodes used below.
const SC_CTRL: u8 = 0x1D;
const SC_ALT: u8 = 0x38;
const SC_DELETE: u8 = 0x53; // with E0
const SC_NUMLOCK: u8 = 0x45;

fn coord(v: u32) -> u16 {
    u16::try_from(v).unwrap_or(u16::MAX)
}

fn key(scancode: u8, extended: bool, down: bool) -> FastPathInputEvent {
    let mut flags = KeyboardFlags::empty();
    flags.set(KeyboardFlags::RELEASE, !down);
    flags.set(KeyboardFlags::EXTENDED, extended);
    FastPathInputEvent::KeyboardEvent(flags, scancode)
}

fn mouse(flags: PointerFlags, wheel: i16, x: u32, y: u32) -> FastPathInputEvent {
    FastPathInputEvent::MouseEvent(MousePdu {
        flags,
        number_of_wheel_rotation_units: wheel,
        x_position: coord(x),
        y_position: coord(y),
    })
}

/// The fast-path events for one input event (several for Pause).
pub fn to_fastpath(ev: InputEvent) -> Vec<FastPathInputEvent> {
    match ev {
        InputEvent::Key {
            scancode,
            extended,
            down,
        } => vec![key(scancode, extended, down)],
        // As mstsc sends it: E1 1D 45, then the releases (MS-RDPBCGR 2.2.8.1.2.2.1).
        InputEvent::Pause => vec![
            FastPathInputEvent::KeyboardEvent(KeyboardFlags::EXTENDED1, SC_CTRL),
            FastPathInputEvent::KeyboardEvent(KeyboardFlags::empty(), SC_NUMLOCK),
            FastPathInputEvent::KeyboardEvent(
                KeyboardFlags::EXTENDED1 | KeyboardFlags::RELEASE,
                SC_CTRL,
            ),
            FastPathInputEvent::KeyboardEvent(KeyboardFlags::RELEASE, SC_NUMLOCK),
        ],
        InputEvent::Unicode { code_unit, down } => {
            let flags = if down {
                KeyboardFlags::empty()
            } else {
                KeyboardFlags::RELEASE
            };
            vec![FastPathInputEvent::UnicodeKeyboardEvent(flags, code_unit)]
        }
        InputEvent::MouseMove { x, y } => vec![mouse(PointerFlags::MOVE, 0, x, y)],
        InputEvent::MouseButton { button, down, x, y } => {
            let basic = match button {
                MouseButton::Left => Some(PointerFlags::LEFT_BUTTON),
                MouseButton::Right => Some(PointerFlags::RIGHT_BUTTON),
                MouseButton::Middle => Some(PointerFlags::MIDDLE_BUTTON_OR_WHEEL),
                MouseButton::Back | MouseButton::Forward => None,
            };
            match basic {
                Some(mut flags) => {
                    flags.set(PointerFlags::DOWN, down);
                    vec![mouse(flags, 0, x, y)]
                }
                None => {
                    let mut flags = if button == MouseButton::Back {
                        PointerXFlags::BUTTON1
                    } else {
                        PointerXFlags::BUTTON2
                    };
                    flags.set(PointerXFlags::DOWN, down);
                    vec![FastPathInputEvent::MouseEventEx(MouseXPdu {
                        flags,
                        x_position: coord(x),
                        y_position: coord(y),
                    })]
                }
            }
        }
        // 9-bit two's complement rotation; the encoder sets WHEEL_NEGATIVE.
        InputEvent::Wheel { delta, x, y } if delta != 0 => {
            vec![mouse(
                PointerFlags::VERTICAL_WHEEL,
                delta.clamp(-255, 255),
                x,
                y,
            )]
        }
        InputEvent::HWheel { delta, x, y } if delta != 0 => {
            vec![mouse(
                PointerFlags::HORIZONTAL_WHEEL,
                delta.clamp(-255, 255),
                x,
                y,
            )]
        }
        InputEvent::Wheel { .. } | InputEvent::HWheel { .. } => Vec::new(),
        InputEvent::SyncLocks {
            caps,
            num,
            scroll,
            kana,
        } => {
            let mut flags = SynchronizeFlags::empty();
            flags.set(SynchronizeFlags::CAPS_LOCK, caps);
            flags.set(SynchronizeFlags::NUM_LOCK, num);
            flags.set(SynchronizeFlags::SCROLL_LOCK, scroll);
            flags.set(SynchronizeFlags::KANA_LOCK, kana);
            vec![FastPathInputEvent::SyncEvent(flags)]
        }
    }
}

/// The secure attention sequence: Ctrl+Alt+Delete down, then up.
pub fn ctrl_alt_del() -> Vec<FastPathInputEvent> {
    vec![
        key(SC_CTRL, false, true),
        key(SC_ALT, false, true),
        key(SC_DELETE, true, true),
        key(SC_DELETE, true, false),
        key(SC_ALT, false, false),
        key(SC_CTRL, false, false),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_flags() {
        let ev = to_fastpath(InputEvent::Key {
            scancode: 0x48,
            extended: true,
            down: false,
        });
        assert_eq!(
            ev,
            [FastPathInputEvent::KeyboardEvent(
                KeyboardFlags::EXTENDED | KeyboardFlags::RELEASE,
                0x48
            )]
        );
    }

    #[test]
    fn pause_is_four_events() {
        assert_eq!(to_fastpath(InputEvent::Pause).len(), 4);
    }

    #[test]
    fn wheel_clamps_and_keeps_its_sign() {
        let ev = to_fastpath(InputEvent::Wheel {
            delta: -1000,
            x: 1,
            y: 2,
        });
        let [FastPathInputEvent::MouseEvent(m)] = ev.as_slice() else {
            panic!("{ev:?}");
        };
        assert_eq!(m.number_of_wheel_rotation_units, -255);
        assert!(m.flags.contains(PointerFlags::VERTICAL_WHEEL));
        assert!(
            to_fastpath(InputEvent::HWheel {
                delta: 0,
                x: 0,
                y: 0
            })
            .is_empty()
        );
    }

    #[test]
    fn back_and_forward_are_x_buttons() {
        let ev = to_fastpath(InputEvent::MouseButton {
            button: MouseButton::Forward,
            down: true,
            x: 70_000,
            y: 5,
        });
        let [FastPathInputEvent::MouseEventEx(m)] = ev.as_slice() else {
            panic!("{ev:?}");
        };
        assert_eq!(m.flags, PointerXFlags::BUTTON2 | PointerXFlags::DOWN);
        assert_eq!(m.x_position, u16::MAX);
    }
}
