// SPDX-License-Identifier: Apache-2.0
//! The RDP engine in a helper process (ADR 0009).
//!
//! [`wire`] is the protocol between the UI and the helper: the messages and their
//! encoding, with a size cap per message type and a bound on every length and count.
//! [`io`] reads and writes its frames.
//!
//! The helper is untrusted: everything it sends is bounded by the decoder, and checked
//! against the session's state before the UI acts on it.

pub mod io;
pub mod wire;
