// SPDX-License-Identifier: Apache-2.0
//! The RDP engine in a helper process (ADR 0009).
//!
//! - [`wire`] is the protocol between the UI and the helper: the messages and their
//!   encoding, with a size cap per message type and a bound on every length and count.
//!   [`io`] reads and writes its frames.
//! - [`HelperEngine`] is the UI's side: an `RdpEngine` that starts a `transom-engine`
//!   process per session and talks to it over a socketpair (on Windows, two pipes in an
//!   AppContainer: ADR 0010).
//! - [`helper::Connection`] is the helper's side: it runs an engine (FreeRDP, in
//!   `transom-engine`) for the UI at the other end of the socket.
//!
//! The helper is untrusted: everything it sends is bounded by the decoder, and checked
//! against the session's state before the UI acts on it.

#[cfg(any(unix, windows))]
mod client;
#[cfg(any(unix, windows))]
pub mod helper;
pub mod io;
#[cfg(windows)]
pub mod pipe;
pub mod wire;

#[cfg(any(unix, windows))]
pub use client::{HELPER_NAME, HelperEngine, MAX_PROMPTS};
