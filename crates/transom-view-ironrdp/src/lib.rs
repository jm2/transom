// SPDX-License-Identifier: Apache-2.0
//! IronRDP backend for transom-view (spike, issue #20): an RDP engine without FreeRDP
//! or FFmpeg, behind the same [`RdpEngine`] trait as the FreeRDP engine. The protocol,
//! CredSSP/NTLM and the codecs are Rust; this crate has no `unsafe` code, nor do the
//! IronRDP crates. Not everything under it is safe Rust, though:
//!
//! - **C and assembly:** ring (rustls's cryptography: TLS, certificate checks), and
//!   zlib, built through libz-sys for sspi's smart-card support (winscard), which
//!   ironrdp-connector always enables; this engine never calls it.
//! - **`unsafe` Rust:** the `yuv` crate's SIMD colour conversion, which several codecs
//!   use, a few sites in sspi and picky, PKCS#11 loading through
//!   `cryptoki`/`libloading` (smart cards only, never used), and on macOS the system
//!   DNS-SD library through `async-dnssd` (sspi's Kerberos lookups, not used).
//! - **Pre-release cryptography:** picky 7.0.0-rc, rsa 0.10.0-rc and pkcs1 0.8.0-rc,
//!   through sspi.
//!
//! See docs/security.md.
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
