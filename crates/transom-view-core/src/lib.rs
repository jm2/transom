// SPDX-License-Identifier: Apache-2.0
//! Toolkit-independent core of transom-view.
//!
//! No GTK, no FFI, no platform-specific code: this crate builds and tests on Linux,
//! macOS and Windows, and builds for Android.

pub mod clipboard;
pub mod config;
pub mod devices;
pub mod engine;
pub mod fsutil;
pub mod geometry;
pub mod keymap;
pub mod keys;
#[cfg(any(feature = "logging", test))]
pub mod logging;
pub mod monitors;
pub mod profile;
pub mod rdpfile;
pub mod text;
pub mod tiles;
pub mod touch;
pub mod trust;
pub mod video;
pub mod winkeys;

pub use secrecy;
