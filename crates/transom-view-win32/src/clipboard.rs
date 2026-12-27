// SPDX-License-Identifier: Apache-2.0
//! The system clipboard as it is now. GDK reads the clipboard on a thread of its own and
//! learns of a change only when its main loop handles `WM_CLIPBOARDUPDATE`; these ask
//! Windows directly, and neither opens the clipboard (so neither can fail because
//! another program has it open, or keep GDK's thread from opening it).

use windows_sys::Win32::System::DataExchange::{
    GetClipboardSequenceNumber, IsClipboardFormatAvailable, RegisterClipboardFormatW,
};

/// The clipboard's sequence number. Windows changes it with every change a program
/// makes to the clipboard: each `EmptyClipboard`, each `SetClipboardData` (even of
/// the same data, or of none yet, for delayed rendering), and the formats it adds
/// itself when the clipboard is closed, so one copy usually moves it by more than one.
/// Data that a program renders on request, for delayed rendering, doesn't change it.
/// 0 if this process can't use the clipboard (another window station).
pub fn sequence_number() -> u32 {
    // SAFETY: takes nothing and only reads the window station's counter.
    unsafe { GetClipboardSequenceNumber() }
}

/// Whether the clipboard holds data in the registered clipboard format `name`, such
/// as `ExcludeClipboardContentFromMonitorProcessing` (format names are compared
/// without regard to case). Registers the name if no program has yet, as reading it
/// would.
pub fn has_format(name: &str) -> bool {
    if name.is_empty() || name.contains('\0') {
        return false;
    }
    let wide: Vec<u16> = name.encode_utf16().chain([0]).collect();
    // SAFETY: `wide` is a NUL-terminated UTF-16 string that outlives the call, which
    // only reads it.
    let format = unsafe { RegisterClipboardFormatW(wide.as_ptr()) };
    // SAFETY: takes a format number and only checks the clipboard's list of formats.
    format != 0 && unsafe { IsClipboardFormatAvailable(format) } != 0
}
