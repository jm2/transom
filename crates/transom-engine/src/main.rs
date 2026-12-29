// SPDX-License-Identifier: Apache-2.0
//! `transom-engine`: one RDP session in its own process (ADR 0009).
//!
//! Transom starts it with one end of a socketpair as standard input, sends the
//! session (credentials included) as the first message, and talks the
//! `transom-view-ipc` protocol over it. The helper exits when the session ends or
//! the socket closes. It isn't meant to be run by hand. On Windows, it runs in an
//! AppContainer and talks over two pipes (ADR 0010, `windows`).

#[cfg(unix)]
mod krb5_conf;
#[cfg(unix)]
mod policy;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod sandbox;
#[cfg(windows)]
mod windows;

#[cfg(unix)]
fn main() -> std::process::ExitCode {
    use std::io::IsTerminal;
    use std::process::ExitCode;

    // `transom-engine --sandbox-selftest [TARGETS…]`: apply the sandbox a session that
    // shares nothing gets, then try what it must refuse (scripts/sandbox-check.py, which
    // scripts/verify.sh runs on the helper, and scripts/check-macos-bundle.sh on the
    // app bundle's).
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        let mut args = std::env::args_os().skip(1);
        if args.next().is_some_and(|a| a == "--sandbox-selftest") {
            return transom_view_sandbox::selftest::main(
                &sandbox::policy(&policy::SandboxPolicy::default(), &[]),
                args,
            );
        }
    }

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
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    sandbox::create_config_dir(&start.config_dir);
    let policy = policy::SandboxPolicy::for_session(
        &start.config,
        &start.config_dir,
        &policy::Env::from_process(),
    );

    // The sandbox, once the session is known and before the engine connects (ADR 0009,
    // Containment): FreeRDP never parses a server's bytes unconfined. No thread has
    // started yet (the connection's sender starts in `run`), as the sandbox requires.
    // Failing to apply it fails the session.
    if let Err(e) = apply_sandbox(&policy, &conn.socket_fds()) {
        return Ok(conn.refuse(EngineError::Init(format!(
            "couldn't confine the engine: {e}"
        )))?);
    }

    let engine = FreeRdpEngine::new(start.config_dir);
    // FreeRDP opens the USB devices the sandbox lets it open, and no other.
    #[cfg(target_os = "linux")]
    let engine = engine.with_usb_addresses(policy.usb.iter().map(|d| (d.bus, d.address)));
    if !conn.run(&engine, start.config)? {
        // The engine thread didn't stop; exiting takes it down.
        return Err("the engine didn't stop".into());
    }
    Ok(())
}

/// Confine the process to what `policy` needs, keeping the connection's descriptors
/// `keep_fds` ([`sandbox::apply`]).
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn apply_sandbox(
    policy: &policy::SandboxPolicy,
    keep_fds: &[std::os::fd::RawFd],
) -> Result<(), String> {
    sandbox::apply(policy, keep_fds)
}

/// There is no sandbox for other systems yet, nor a helper in their packages: the
/// engine runs with the user's full rights.
#[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
fn apply_sandbox(
    policy: &policy::SandboxPolicy,
    _keep_fds: &[std::os::fd::RawFd],
) -> Result<(), String> {
    tracing::warn!(
        ?policy,
        "no sandbox on this system: the engine runs with the user's full rights"
    );
    Ok(())
}

#[cfg(windows)]
fn main() -> std::process::ExitCode {
    windows::main()
}

#[cfg(not(any(unix, windows)))]
fn main() -> std::process::ExitCode {
    eprintln!("transom-engine runs only on Linux, macOS and Windows for now.");
    std::process::ExitCode::FAILURE
}
