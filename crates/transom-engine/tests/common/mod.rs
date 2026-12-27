// SPDX-License-Identifier: Apache-2.0
//! What the helper process tests share.

#![allow(dead_code)] // each test file uses part of it

use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver};
use std::time::Duration;

use transom_view_core::config::{CertPolicy, SecurityMode, SessionConfig};
use transom_view_core::engine::{DisconnectReason, EngineEvent};
use transom_view_core::geometry::{DesktopRequest, ScaleFactors, Size};
use transom_view_core::secrecy::SecretString;
use transom_view_ipc::HelperEngine;

pub const WAIT: Duration = Duration::from_secs(30);

/// A folder for FreeRDP's configuration, removed afterwards.
pub struct Dir(pub PathBuf);

impl Dir {
    pub fn new(name: &str) -> Self {
        let p =
            std::env::temp_dir().join(format!("transom-engine-test-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir(&p).unwrap();
        Self(p)
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// The helper built with these tests.
pub fn helper(dir: &Dir) -> HelperEngine {
    HelperEngine::new(&dir.0).with_helper(env!("CARGO_BIN_EXE_transom-engine"))
}

pub fn config(port: u16) -> SessionConfig {
    SessionConfig {
        host: "127.0.0.1".into(),
        port,
        username: Some("nobody".into()),
        domain: None,
        password: Some(SecretString::from("not a real password".to_string())),
        security: SecurityMode::Tls,
        cert_policy: CertPolicy::Verify,
        scale_mode: Default::default(),
        fit_mode: Default::default(),
        clipboard: Default::default(),
        audio: Default::default(),
        microphone: false,
        kerberos: false,
        initial: DesktopRequest {
            size: Size::new(800, 600),
            scale: ScaleFactors::UNSCALED,
        },
        monitors: Vec::new(),
        gateway: None,
        video_decode: Default::default(),
        redirections: Default::default(),
    }
}

pub fn sink() -> (transom_view_core::engine::EventSink, Receiver<EngineEvent>) {
    let (tx, rx) = mpsc::channel();
    (Box::new(move |ev| drop(tx.send(ev))), rx)
}

/// Events until `Disconnected`, which is returned.
pub fn disconnected(rx: &Receiver<EngineEvent>) -> DisconnectReason {
    loop {
        match rx.recv_timeout(WAIT).expect("Disconnected") {
            EngineEvent::Disconnected(r) => return r,
            EngineEvent::AuthRequired(r) => drop(r),
            EngineEvent::CertificatePrompt(p) => drop(p),
            _ => {}
        }
    }
}

/// The pids of this process's `transom-engine` children.
#[cfg(target_os = "linux")]
pub fn helper_pids() -> Vec<u32> {
    let me = std::process::id();
    let mut pids = Vec::new();
    for entry in std::fs::read_dir("/proc").unwrap().flatten() {
        let Ok(stat) = std::fs::read_to_string(entry.path().join("stat")) else {
            continue;
        };
        // pid (comm) state ppid …; comm may hold spaces and parentheses.
        let (Some(open), Some(close)) = (stat.find('('), stat.rfind(')')) else {
            continue;
        };
        let comm = &stat[open + 1..close];
        let ppid = stat[close + 1..].split_whitespace().nth(1);
        if comm == "transom-engine" && ppid == Some(&me.to_string()) {
            pids.push(stat[..open].trim().parse().unwrap());
        }
    }
    pids
}

/// The pids of this process's `transom-engine` children, from `pgrep` (no `/proc` on
/// macOS and the BSDs).
#[cfg(not(target_os = "linux"))]
pub fn helper_pids() -> Vec<u32> {
    let out = std::process::Command::new("pgrep")
        .args([
            "-P",
            &std::process::id().to_string(),
            "-x",
            "transom-engine",
        ])
        .output()
        .expect("pgrep");
    // pgrep exits 1 when nothing matches.
    assert!(out.status.code().is_some_and(|c| c <= 1), "pgrep: {out:?}");
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(|l| l.trim().parse().unwrap())
        .collect()
}
