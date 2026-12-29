// SPDX-License-Identifier: Apache-2.0
//! The sandbox's self-test with the default policy (nothing shared, no devices): apply
//! it, then try what it must refuse. Arguments add targets (see
//! `transom_view_sandbox::selftest`); `scripts/sandbox-check.py` runs it, or any
//! program with the same mode, against a fake home directory and session bus.
//!
//! ```text
//! cargo run -p transom-view-sandbox --example sandbox-selftest -- [--home DIR] …
//! ```
//!
//! On macOS it runs the test in a copy of itself in a process group of its own, as the
//! app starts the helper: Seatbelt refuses a process the arguments and environment of
//! its parent only when they are in different groups (`sbpl.rs`, `OTHER_PROCESSES`),
//! so from a shell the test would otherwise fail on what the helper never meets.

#[cfg(target_os = "linux")]
fn main() -> std::process::ExitCode {
    selftest()
}

#[cfg(target_os = "macos")]
fn main() -> std::process::ExitCode {
    use std::os::unix::process::CommandExt;
    use std::process::ExitCode;

    /// Set in the copy, which runs the test.
    const IN_OWN_GROUP: &str = "TRANSOM_SANDBOX_SELFTEST_IN_OWN_GROUP";
    if std::env::var_os(IN_OWN_GROUP).is_some() {
        return selftest();
    }
    let status = std::env::current_exe().and_then(|exe| {
        std::process::Command::new(exe)
            .args(std::env::args_os().skip(1))
            .env(IN_OWN_GROUP, "1")
            .process_group(0)
            .status()
    });
    match status {
        Ok(s) => s
            .code()
            .and_then(|c| u8::try_from(c).ok())
            .map_or(ExitCode::FAILURE, ExitCode::from),
        Err(e) => {
            eprintln!("sandbox self-test: couldn't start it in a process group of its own: {e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn selftest() -> std::process::ExitCode {
    transom_view_sandbox::selftest::main(
        &transom_view_sandbox::Policy::default(),
        std::env::args_os().skip(1),
    )
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn main() {
    eprintln!("the sandbox is for Linux and macOS");
}
