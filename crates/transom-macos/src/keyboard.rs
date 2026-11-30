// SPDX-License-Identifier: GPL-3.0-or-later
//! The physical keyboard's type, which GDK doesn't report: Apple's keycodes for two
//! keys depend on whether the keyboard is an ISO one (see
//! `transom_view::PlatformKeyboard`).

// SAFETY: the declarations match the SDK's prototypes: `UInt8 LMGetKbdType(void)` and
// `PhysicalKeyboardLayoutType KBGetLayoutType(SInt16)`, an OSType (UInt32).
#[link(name = "Carbon", kind = "framework")]
unsafe extern "C" {
    /// The type of the keyboard last typed on (CarbonCore `LowMem.h`).
    fn LMGetKbdType() -> u8;
    /// The physical layout (ANSI, ISO, JIS) of a keyboard type (HIToolbox
    /// `Keyboards.h`).
    fn KBGetLayoutType(keyboard_type: i16) -> u32;
}

/// `kKeyboardISO`, the four-character code `'ISO '`.
const KEYBOARD_ISO: u32 = u32::from_be_bytes(*b"ISO ");

/// Whether the keyboard last typed on is an ISO one. Call it on the main thread.
pub fn keyboard_is_iso() -> bool {
    // SAFETY: both functions take and return plain integers, have no other
    // preconditions, and are declared with the C types of the SDK headers
    // (UInt8 LMGetKbdType(void); OSType KBGetLayoutType(SInt16)).
    unsafe { KBGetLayoutType(i16::from(LMGetKbdType())) == KEYBOARD_ISO }
}
