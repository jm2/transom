// SPDX-License-Identifier: Apache-2.0
//! A helper that dies ends its session with an error (its own test binary, so the
//! only helper this process starts is this one).
// The helper runs only on Unix for now (HelperEngine is Unix-only).
#![cfg(unix)]

mod common;

use std::net::TcpListener;
use std::process::Command;

use common::*;
use transom_view_core::engine::{DisconnectReason, RdpEngine};

#[test]
fn killing_the_helper_ends_the_session_with_an_error() {
    let dir = Dir::new("kill");
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = server.local_addr().unwrap().port();
    let (sink, rx) = sink();
    let handle = helper(&dir)
        .connect(config(port), sink)
        .expect("the helper started");
    let (_conn, _) = server.accept().unwrap(); // the engine is connecting
    let pids = helper_pids();
    assert_eq!(pids.len(), 1, "{pids:?}");
    let killed = Command::new("kill")
        .args(["-KILL", &pids[0].to_string()])
        .status()
        .unwrap();
    assert!(killed.success());
    match disconnected(&rx) {
        DisconnectReason::Protocol(m) => {
            assert!(
                m.contains("stopped unexpectedly") && m.contains("SIGKILL"),
                "{m}"
            )
        }
        other => panic!("not an error: {other:?}"),
    }
    assert!(handle.finished().wait(WAIT));
    assert!(handle.is_finished());
    assert!(helper_pids().is_empty(), "the helper was reaped");
}
