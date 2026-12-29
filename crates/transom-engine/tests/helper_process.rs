// SPDX-License-Identifier: Apache-2.0
//! The real helper process, with servers that aren't RDP servers (the xrdp comparison
//! is scripts/helper-check.sh).
// The helper runs only on Unix for now (HelperEngine is Unix-only).
#![cfg(unix)]

mod common;

use std::io::{self, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::time::{Duration, Instant};

use common::*;
use transom_view_core::engine::{DisconnectReason, EngineError, RdpEngine};

#[test]
fn a_session_runs_in_the_helper_and_ends_with_the_engines_reason() {
    let dir = Dir::new("refused");
    // A port nothing listens on.
    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let (sink, rx) = sink();
    let handle = helper(&dir)
        .connect(config(port), sink)
        .expect("the helper started");
    match disconnected(&rx) {
        DisconnectReason::Network(_) => {}
        other => panic!("not a network error: {other:?}"),
    }
    assert!(handle.finished().wait(WAIT), "the helper exited");
}

#[test]
fn a_session_that_shares_usb_devices_runs_in_the_helper() {
    let dir = Dir::new("usb");
    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let mut c = config(port);
    // A device that isn't attached: the sandbox opens no node, FreeRDP no channel.
    c.redirections
        .usb
        .push(transom_view_core::devices::UsbSelector::VidPid {
            vid: 0xfff0,
            pid: 0xfff0,
        });
    let (sink, rx) = sink();
    let handle = helper(&dir).connect(c, sink).expect("the helper started");
    match disconnected(&rx) {
        DisconnectReason::Network(_) => {}
        other => panic!("not a network error: {other:?}"),
    }
    assert!(handle.finished().wait(WAIT), "the helper exited");
}

#[test]
fn closing_the_session_stops_the_helper() {
    let dir = Dir::new("close");
    // A server that accepts and never answers: the engine waits in the connection.
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = server.local_addr().unwrap().port();
    let (sink, rx) = sink();
    let handle = helper(&dir)
        .connect(config(port), sink)
        .expect("the helper started");
    let _conn = accept(&server);
    assert!(handle.shutdown(WAIT), "the helper stopped");
    assert_eq!(disconnected(&rx), DisconnectReason::Local);
}

/// The first connection to `server`, within [`WAIT`]: a helper that can't connect fails
/// the test rather than hanging it.
fn accept(server: &TcpListener) -> TcpStream {
    server.set_nonblocking(true).unwrap();
    let deadline = Instant::now() + WAIT;
    loop {
        match server.accept() {
            Ok((conn, _)) => return conn,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock && Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(e) => panic!(
                "the helper didn't connect to the test's server within {WAIT:?} ({e}). If its \
                 sandbox refused the connection, the system log says so: on macOS, \
                 log show --last 5m --predicate 'sender == \"Sandbox\"'"
            ),
        }
    }
}

/// A "helper" that is a shell script, given what it does.
fn script(dir: &Dir, body: &str) -> std::path::PathBuf {
    let path = dir.0.join("helper.sh");
    let mut f = std::fs::File::create(&path).unwrap();
    writeln!(f, "#!/bin/sh\n{body}").unwrap();
    drop(f);
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
    path
}

fn connect_with(path: std::path::PathBuf, dir: &Dir) -> Result<(), EngineError> {
    let (sink, _rx) = sink();
    transom_view_ipc::HelperEngine::new(&dir.0)
        .with_helper(path)
        .connect(config(1), sink)
        .map(drop)
}

#[test]
fn garbage_instead_of_the_handshake_is_an_error() {
    let dir = Dir::new("garbage");
    // A frame header naming a message type that doesn't exist, then junk.
    let path = script(
        &dir,
        r"printf '\020\000\000\000\376junkjunkjunkjun' >&0; sleep 5",
    );
    match connect_with(path, &dir) {
        Err(EngineError::Init(m)) => assert!(m.contains("didn't start"), "{m}"),
        other => panic!("unexpected {other:?}"),
    }
}

#[test]
fn a_helper_that_exits_at_once_is_an_error() {
    let dir = Dir::new("exits");
    match connect_with(script(&dir, "exit 3"), &dir) {
        Err(EngineError::Init(m)) => assert!(m.contains("exited"), "{m}"),
        other => panic!("unexpected {other:?}"),
    }
}

#[test]
fn a_missing_helper_is_an_error() {
    let dir = Dir::new("missing");
    match connect_with(dir.0.join("no-such-helper"), &dir) {
        Err(EngineError::Init(m)) => assert!(m.contains("no-such-helper"), "{m}"),
        other => panic!("unexpected {other:?}"),
    }
}

#[test]
fn the_helper_gets_no_display_or_session_bus() {
    let dir = Dir::new("env");
    let out = dir.0.join("env.txt");
    let path = script(&dir, &format!("env > '{}'", out.display()));
    let _ = connect_with(path, &dir);
    let env = std::fs::read_to_string(&out).unwrap();
    for name in [
        "DISPLAY=",
        "WAYLAND_DISPLAY=",
        "DBUS_SESSION_BUS_ADDRESS=",
        "PATH=",
    ] {
        assert!(
            !env.lines().any(|l| l.starts_with(name)),
            "{name} reached the helper:\n{env}"
        );
    }
}
