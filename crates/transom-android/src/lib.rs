// SPDX-License-Identifier: GPL-3.0-or-later
//! Android glue for the Transom app.
//!
//! GTK's Android backend covers windows, drawing and most input. The rest is Java, in
//! `build-aux/android/java`, and this crate is the way there and back:
//!
//! - a foreground service while sessions are connected: without one Android cuts the
//!   network soon after the window is hidden, and kills the process when it's closed;
//! - the scan code of a key event: GDK passes on Android's key code, which follows the
//!   keyboard's layout, where RDP needs the key's position;
//! - a window that really fills the screen, and the launcher key and Alt+Tab in it;
//! - `rdp://` links and `.rdp` files from other apps;
//! - saved passwords, encrypted with a key that stays in Android's Keystore.
//!
//! On other systems this crate is empty.
#![cfg_attr(target_os = "android", allow(unsafe_code))] // JNI

#[cfg(target_os = "android")]
mod jni;
#[cfg(target_os = "android")]
mod platform;

#[cfg(target_os = "android")]
pub use platform::*;
