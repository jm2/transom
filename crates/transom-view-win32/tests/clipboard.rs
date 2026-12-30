// SPDX-License-Identifier: Apache-2.0
//! The clipboard calls against Windows' own clipboard (#21): a copy moves the sequence
//! number, and a password manager's marker is seen on the clipboard itself, before GDK
//! has heard of the copy. transom-view's tests cover what it does with these, with a
//! stand-in for them.
//!
//! A test program of its own, as it first moves its process to a window station of its
//! own: each window station has its own clipboard, so the test never takes over the
//! clipboard of whoever runs it.
#![cfg_attr(windows, allow(unsafe_code))] // Win32 FFI
#![cfg_attr(windows, deny(unsafe_op_in_unsafe_fn))]
#![cfg_attr(windows, warn(clippy::undocumented_unsafe_blocks))]

#[cfg(windows)]
mod windows {
    use std::io;
    use std::ptr::{null, null_mut};

    use transom_view_win32::clipboard::{has_format, sequence_number};
    use windows_sys::Win32::Foundation::{GlobalFree, HWND};
    use windows_sys::Win32::System::DataExchange::{
        CloseClipboard, EmptyClipboard, OpenClipboard, RegisterClipboardFormatW, SetClipboardData,
    };
    use windows_sys::Win32::System::Memory::{GMEM_MOVEABLE, GMEM_ZEROINIT, GlobalAlloc};
    use windows_sys::Win32::System::StationsAndDesktops::{
        CreateDesktopW, CreateWindowStationW, DESKTOP_CREATEWINDOW, DESKTOP_READOBJECTS,
        SetProcessWindowStation, SetThreadDesktop,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CWF_CREATE_ONLY, CreateWindowExW, DestroyWindow, HWND_MESSAGE, WINSTA_ALL_ACCESS,
    };

    /// The marker a password manager puts on the clipboard with a password.
    const MARKER: &str = "ExcludeClipboardContentFromMonitorProcessing";

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain([0]).collect()
    }

    fn check(ok: bool, what: &str) {
        assert!(ok, "{what}: {}", io::Error::last_os_error());
    }

    /// Moves this process to a new window station, and this thread to a desktop there.
    /// Both stay until the process ends: a desktop can't be closed while a thread uses
    /// it.
    fn own_window_station() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let name = wide(&format!(
            "transom-clipboard-test-{}-{nanos:x}",
            std::process::id()
        ));
        // SAFETY: `name` is a NUL-terminated UTF-16 string that outlives the call, which
        // only reads it; no security attributes (the default: this account's).
        let station = unsafe {
            CreateWindowStationW(
                name.as_ptr(),
                CWF_CREATE_ONLY,
                WINSTA_ALL_ACCESS as u32,
                null(),
            )
        };
        check(!station.is_null(), "CreateWindowStationW");
        // SAFETY: `station` is the window station just created, with all access; the
        // process's earlier one stays open (this process got it at its start).
        let moved = unsafe { SetProcessWindowStation(station) };
        check(moved != 0, "SetProcessWindowStation");
        let desktop_name = wide("transom-clipboard-test");
        // SAFETY: `desktop_name` is NUL-terminated and outlives the call; no device and
        // no display mode (both must be null), no security attributes. The desktop is
        // made in the process's window station, the new one.
        let desktop = unsafe {
            CreateDesktopW(
                desktop_name.as_ptr(),
                null(),
                null(),
                0,
                DESKTOP_CREATEWINDOW | DESKTOP_READOBJECTS,
                null(),
            )
        };
        check(!desktop.is_null(), "CreateDesktopW");
        // SAFETY: `desktop` is a desktop of the process's window station, and this
        // thread (the test's own) has no windows or hooks yet, as SetThreadDesktop
        // requires.
        let moved = unsafe { SetThreadDesktop(desktop) };
        check(moved != 0, "SetThreadDesktop");
    }

    /// A message-only window, to own the clipboard: with no owner, `EmptyClipboard`
    /// leaves the clipboard ownerless and `SetClipboardData` fails. Destroyed on drop.
    struct Owner(HWND);

    impl Owner {
        fn new() -> Self {
            let class = wide("STATIC");
            // SAFETY: `class` names a system window class and is NUL-terminated; no
            // title, menu, module or creation data (all may be null); HWND_MESSAGE
            // makes the window message-only, so it is never shown.
            let hwnd = unsafe {
                CreateWindowExW(
                    0,
                    class.as_ptr(),
                    null(),
                    0,
                    0,
                    0,
                    0,
                    0,
                    HWND_MESSAGE,
                    null_mut(),
                    null_mut(),
                    null(),
                )
            };
            check(!hwnd.is_null(), "CreateWindowExW");
            Self(hwnd)
        }

        /// Empties the clipboard and, given a format, puts four zero bytes on it in that
        /// format.
        fn copy(&self, format: Option<u32>) {
            // SAFETY: `self.0` is this thread's window, alive until drop.
            check(unsafe { OpenClipboard(self.0) } != 0, "OpenClipboard");
            // SAFETY: this thread has the clipboard open (just above).
            check(unsafe { EmptyClipboard() } != 0, "EmptyClipboard");
            if let Some(format) = format {
                // SAFETY: allocates memory the clipboard can take; nothing is passed.
                let data = unsafe { GlobalAlloc(GMEM_MOVEABLE | GMEM_ZEROINIT, 4) };
                check(!data.is_null(), "GlobalAlloc");
                // SAFETY: the clipboard is open and owned by this thread's window, and
                // `data` is a moveable block from GlobalAlloc. On success the system
                // owns `data`; otherwise it is still ours, and freed below.
                let set = unsafe { SetClipboardData(format, data) };
                if set.is_null() {
                    let err = io::Error::last_os_error();
                    // SAFETY: `data` is ours (SetClipboardData failed) and not used
                    // again.
                    unsafe { GlobalFree(data) };
                    // SAFETY: this thread has the clipboard open.
                    unsafe { CloseClipboard() };
                    panic!("SetClipboardData: {err}");
                }
            }
            // SAFETY: this thread has the clipboard open.
            check(unsafe { CloseClipboard() } != 0, "CloseClipboard");
        }
    }

    impl Drop for Owner {
        fn drop(&mut self) {
            // SAFETY: `self.0` is this thread's window and isn't used after this.
            unsafe { DestroyWindow(self.0) };
        }
    }

    #[test]
    fn a_copy_moves_the_count_and_its_marker_is_seen() {
        own_window_station();
        // A new window station's clipboard is empty.
        assert!(!has_format(MARKER), "the marker on a new clipboard");

        let marker = wide(MARKER);
        // SAFETY: `marker` is NUL-terminated and outlives the call, which only reads it.
        let format = unsafe { RegisterClipboardFormatW(marker.as_ptr()) };
        check(format != 0, "RegisterClipboardFormatW");

        let owner = Owner::new();
        let before = sequence_number();
        owner.copy(Some(format));
        let copied = sequence_number();
        assert_ne!(copied, 0, "no sequence number after a copy");
        assert_ne!(copied, before, "a copy didn't move the sequence number");
        assert!(
            has_format(MARKER),
            "the marker on the clipboard wasn't seen"
        );
        assert!(
            !has_format("transom-clipboard-test-format-never-copied"),
            "a format that isn't on the clipboard was seen"
        );
        // Format names are compared without regard to case.
        assert!(has_format(&MARKER.to_ascii_lowercase()));

        owner.copy(None);
        assert_ne!(
            sequence_number(),
            copied,
            "emptying the clipboard didn't move the sequence number"
        );
        assert!(
            !has_format(MARKER),
            "the marker outlived the clipboard's emptying"
        );
    }
}
