// SPDX-License-Identifier: Apache-2.0
//! IronRDP backend for transom-view (spike, issue #20): an RDP engine in Rust, from
//! the network to the pixels, behind the same [`RdpEngine`] trait as FreeRDP.
//!
//! [`RdpEngine`]: transom_view_core::engine::RdpEngine
#![forbid(unsafe_code)]

mod cliprdr;
mod engine;
mod input;
mod limits;
mod signin;
mod tls;

pub use engine::IronRdpEngine;
