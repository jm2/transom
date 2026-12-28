// SPDX-License-Identifier: Apache-2.0
//! No Windows Error Reporting dumps of this process.

use std::io;

use windows_sys::Win32::System::Diagnostics::Debug::{
    GetErrorMode, SEM_NOGPFAULTERRORBOX, SetErrorMode,
};
use windows_sys::Win32::System::ErrorReporting::{WER_FAULT_REPORTING_FLAG_NOHEAP, WerSetFlags};

/// Keep Windows Error Reporting from writing a dump of this process, which would hold
/// the session's password (and whatever else was in memory) in a file that outlives
/// the session: in the report queue, or wherever an administrator's `LocalDumps`
/// setting puts it.
///
/// The process's error mode gets `SEM_NOGPFAULTERRORBOX`, with which Windows doesn't
/// start Windows Error Reporting for a crash at all (the crash dialog and the report are
/// one step): no report, no dump. That covers fail-fast exits too (`__fastfail`, which
/// Rust's `abort` uses), which skip any exception filter a crash handler could install:
/// Crashpad's fail-fast tests got no report when started with this error mode. It lasts
/// only as long as the process, unlike `WerAddExcludedApplication`, which writes a
/// registry entry that stays behind and excludes every program with the same file
/// name; and it covers what `WerRegisterExcludedMemoryBlock` can't: every copy of the
/// password in memory. Programs Transom starts inherit the error mode and can change
/// it, as they can raise the core size limit on Unix.
///
/// Windows reports a program that stops responding from outside the process (when you
/// close it), not as a crash. For that, and for any report the error mode doesn't stop,
/// the heap is left out (`WER_FAULT_REPORTING_FLAG_NOHEAP`), and with it the
/// password's copies there.
pub fn disable_error_reporting() -> io::Result<()> {
    // SAFETY: takes nothing and returns the process's error mode.
    let mode = unsafe { GetErrorMode() };
    // SAFETY: sets the process's error mode flags, nothing else; the flags it had are
    // kept (SetErrorMode replaces them all).
    unsafe { SetErrorMode(mode | SEM_NOGPFAULTERRORBOX) };
    // SAFETY: as above.
    if unsafe { GetErrorMode() } & SEM_NOGPFAULTERRORBOX == 0 {
        return Err(io::Error::other("the error mode didn't change"));
    }
    // SAFETY: sets this process's error reporting flags, nothing else.
    let hr = unsafe { WerSetFlags(WER_FAULT_REPORTING_FLAG_NOHEAP) };
    if hr < 0 {
        return Err(io::Error::other(format!("WerSetFlags failed ({hr:#x})")));
    }
    Ok(())
}
