// SPDX-License-Identifier: Apache-2.0
//! The sandbox's self-test with the default policy (nothing shared, no devices): apply
//! it, then try what it must refuse. Arguments add targets (see
//! `transom_view_sandbox::selftest`); `scripts/sandbox-check.py` runs it, or any
//! program with the same mode, against a fake home directory and session bus.
//!
//! ```text
//! cargo run -p transom-view-sandbox --example sandbox-selftest -- [--home DIR] …
//! ```

#[cfg(target_os = "linux")]
fn main() -> std::process::ExitCode {
    transom_view_sandbox::selftest::main(
        &transom_view_sandbox::Policy::default(),
        std::env::args_os().skip(1),
    )
}

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("the sandbox is Linux-only");
}
