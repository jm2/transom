// SPDX-License-Identifier: Apache-2.0
//! `transom-engine`: one RDP session in its own process (ADR 0009).
//!
//! Transom starts it with one end of a socketpair as standard input, sends the
//! session (credentials included) as the first message, and talks the
//! `transom-view-ipc` protocol over it. The helper exits when the session ends or
//! the socket closes. It isn't meant to be run by hand.

#[cfg(unix)]
mod policy;

#[cfg(unix)]
fn main() -> std::process::ExitCode {
    use std::io::IsTerminal;
    use std::process::ExitCode;

    if std::io::stdin().is_terminal() {
        eprintln!(
            "transom-engine runs RDP sessions for Transom; it isn't meant to be started by hand."
        );
        return ExitCode::from(2);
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
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            tracing::error!("{e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(unix)]
fn run() -> Result<(), Box<dyn std::error::Error>> {
    use std::os::fd::AsFd;
    use std::os::unix::net::UnixStream;

    use transom_view_core::engine::EngineError;
    use transom_view_freerdp::FreeRdpEngine;
    use transom_view_ipc::helper::Connection;

    // The socket comes in on fd 0. Move it off, and put /dev/null there: nothing
    // FreeRDP reads from standard input should be the protocol.
    let sock = std::io::stdin().as_fd().try_clone_to_owned()?;
    rustix::stdio::dup2_stdin(std::fs::File::open("/dev/null")?)?;
    let mut conn = Connection::new(UnixStream::from(sock))?;

    let start = conn.read_start()?;
    let policy = policy::SandboxPolicy::for_session(
        &start.config,
        &start.config_dir,
        &policy::Env::from_process(),
    );

    // ---- THE SANDBOX GOES HERE ---------------------------------------------------
    // Once the session is known and before the engine connects (ADR 0009,
    // Containment): FreeRDP must never parse a server's bytes unconfined. Failing
    // to apply it fails the session.
    if let Err(e) = apply_sandbox(&policy) {
        return Ok(conn.refuse(EngineError::Init(format!(
            "couldn't confine the engine: {e}"
        )))?);
    }
    // -------------------------------------------------------------------------------

    let engine = FreeRdpEngine::new(start.config_dir);
    if !conn.run(&engine, start.config)? {
        // The engine thread didn't stop; exiting takes it down.
        return Err("the engine didn't stop".into());
    }
    Ok(())
}

/// Not yet: the sandbox (landlock, seccomp, no_new_privs) is a separate piece of
/// work. Until it is applied here the engine runs with the user's full rights.
#[cfg(unix)]
fn apply_sandbox(policy: &policy::SandboxPolicy) -> Result<(), String> {
    tracing::warn!(
        ?policy,
        "no sandbox applied yet: the engine runs with the user's full rights"
    );
    Ok(())
}

#[cfg(not(unix))]
fn main() -> std::process::ExitCode {
    eprintln!("transom-engine runs only on Linux for now.");
    std::process::ExitCode::FAILURE
}
