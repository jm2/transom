// SPDX-License-Identifier: Apache-2.0
//! Windows: the helper in an AppContainer (ADR 0010).
//!
//! Transom starts it in an AppContainer of its own, in a job, with the handles of two
//! pipes (`--ipc READ WRITE`, their values in hexadecimal) and nothing else: standard
//! input is the null device, and standard output and error are the app's. It refuses a
//! session when it finds itself outside an AppContainer.
//!
//! `--sandbox-check` runs the sandbox's self-test on this program, as Transom would
//! start it (scripts/build-windows.ps1 runs it on the bundle); `--sandbox-selftest`
//! is the self-test's other half, in the AppContainer.

use std::ffi::{OsStr, OsString};
use std::process::ExitCode;

use transom_view_core::engine::EngineError;
use transom_view_freerdp::FreeRdpEngine;
use transom_view_ipc::helper::Connection;
use transom_view_ipc::pipe::Stream;
use transom_view_win32::{sandbox, selftest};

/// The AppContainer `--sandbox-check` creates for its test, and deletes after it.
const CHECK_CONTAINER: &str = "io.github.jm2.Transom.Engine.Check";

pub(crate) fn main() -> ExitCode {
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    match args.first().and_then(|a| a.to_str()) {
        Some("--sandbox-check") => return check(),
        Some("--sandbox-selftest") => return selftest::probe(&args[1..]),
        Some("--ipc") if args.len() == 3 => {}
        _ => {
            eprintln!(
                "transom-engine runs RDP sessions for Transom; it isn't meant to be started by hand."
            );
            return ExitCode::from(2);
        }
    }
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| {
                "transom_engine=info,transom_view_ipc=info,transom_view_freerdp=info".into()
            }),
        )
        .with_writer(std::io::stderr)
        .init();
    let span = tracing::info_span!("engine", pid = std::process::id());
    let _span = span.enter();
    match run(&args[1], &args[2]) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            tracing::error!("{e}");
            ExitCode::FAILURE
        }
    }
}

fn handle(value: &OsStr) -> Result<usize, String> {
    value
        .to_str()
        .and_then(|v| usize::from_str_radix(v, 16).ok())
        .ok_or_else(|| format!("{value:?} isn't a handle"))
}

fn run(read: &OsStr, write: &OsStr) -> Result<(), Box<dyn std::error::Error>> {
    // The job already keeps Windows Error Reporting away (it forces
    // SEM_NOGPFAULTERRORBOX); this leaves the heap out of any report that still happens.
    if let Err(e) = transom_view_win32::disable_error_reporting() {
        tracing::warn!("couldn't turn off Windows Error Reporting: {e}");
    }
    // Duplicates: the inherited handles themselves stay open until the process exits.
    let read = sandbox::inherited_pipe(handle(read)?)?;
    let write = sandbox::inherited_pipe(handle(write)?)?;
    let mut conn = Connection::new(Stream::from_pipes(read, write))?;
    let start = conn.read_start()?;

    // A helper outside an AppContainer would run the session with all of the user's
    // rights: refuse, as the Linux helper does when its sandbox fails.
    match sandbox::is_app_container() {
        Ok(true) => {}
        Ok(false) => {
            return Ok(conn.refuse(EngineError::Init(
                "the engine helper isn't in an AppContainer".into(),
            ))?);
        }
        Err(e) => {
            return Ok(conn.refuse(EngineError::Init(format!(
                "can't tell whether the engine helper is in an AppContainer: {e}"
            )))?);
        }
    }

    let engine = FreeRdpEngine::new(start.config_dir);
    if !conn.run(&engine, start.config)? {
        // The engine thread didn't stop; exiting takes it down.
        return Err("the engine didn't stop".into());
    }
    Ok(())
}

/// Run the sandbox's self-test on this program.
fn check() -> ExitCode {
    let exe = match std::env::current_exe() {
        Ok(exe) => exe,
        Err(e) => {
            println!("can't find this program: {e}");
            return ExitCode::FAILURE;
        }
    };
    match selftest::check(&exe, &["--sandbox-selftest".as_ref()], CHECK_CONTAINER) {
        Ok(true) => {
            println!("the engine helper's sandbox refused what it must");
            ExitCode::SUCCESS
        }
        Ok(false) => {
            println!(
                "the engine helper's sandbox let through what it must refuse, or refused what it must allow (above)"
            );
            ExitCode::FAILURE
        }
        Err(e) => {
            println!("the sandbox check didn't run: {e}");
            ExitCode::FAILURE
        }
    }
}
