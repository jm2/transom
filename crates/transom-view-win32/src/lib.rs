// SPDX-License-Identifier: Apache-2.0
//! Win32 calls for transom-view and the Transom app, behind a safe API. All of this
//! crate's `unsafe` is FFI into kernel32, user32 and ntdll:
//!
//! - [`clipboard`]: what the system clipboard holds right now, which GDK learns only
//!   once its main loop handles the change: the clipboard's sequence number, and
//!   whether a registered format (a password manager's marker) is there.
//! - [`fs`]: files by handle, for the files a copy offers to the remote computer: what
//!   a path or a folder's entry is without following a link to it, which file it is
//!   (volume serial number and file ID), and a folder's names and entries read through
//!   the folder's own handle, so that a folder or file swapped for a link meanwhile
//!   isn't followed.
//! - [`disable_error_reporting`]: no Windows Error Reporting crash dumps, which would
//!   hold the session's password.
//!
//! On other systems this crate is empty.
#![cfg_attr(windows, allow(unsafe_code))] // Win32 FFI
#![cfg_attr(windows, deny(unsafe_op_in_unsafe_fn))]
#![cfg_attr(windows, warn(clippy::undocumented_unsafe_blocks))]

#[cfg(windows)]
pub mod clipboard;
#[cfg(any(windows, test))]
mod dirinfo;
#[cfg(windows)]
pub mod fs;
#[cfg(windows)]
mod wer;

#[cfg(windows)]
pub use wer::disable_error_reporting;
