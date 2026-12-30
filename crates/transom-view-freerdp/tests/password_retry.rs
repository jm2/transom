// SPDX-License-Identifier: Apache-2.0
//! The saved password goes to a server without asking only over NLA (or without it
//! when the profile chose exactly that). FreeRDP keeps the password it was given for
//! NLA, and connects again by itself when a connection is lost while connecting, or
//! when a server redirects. A server, or a network attacker answering for one, that
//! drops the first connection once NLA has started and offers only TLS on the retry
//! must get a prompt, not the password. And each security setting asks the server for
//! what it allows: TLS Only for TLS alone, NLA Only for NLA, ending the connection when
//! the server picks TLS.
//!
//! Needs `python3` and `openssl` (the fake server and its throwaway certificate), so
//! Linux only: the engine code it covers is the same everywhere.
#![cfg(target_os = "linux")]

use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use transom_view_core::config::{
    AudioMode, CertPolicy, ClipboardMode, SecurityMode, SessionConfig,
};
use transom_view_core::engine::{AuthKind, CertDecision, EngineEvent, RdpEngine};
use transom_view_core::geometry::{FitMode, LogicalSize, ScaleMode, desktop_request};
use transom_view_core::secrecy::SecretString;
use transom_view_freerdp::FreeRdpEngine;

/// What happened when the engine connected to the fake server.
struct Run {
    /// The credential prompts the engine raised: (kind, unprotected). Each was refused.
    prompts: Vec<(AuthKind, bool)>,
    /// What the fake server saw, one line per connection.
    said: Vec<String>,
}

/// Connects to `tests/fake_rdp_server.py`, which lets the first connection start NLA
/// and drops it, then offers `retry` ("tls" or "nla") when FreeRDP connects again.
fn run(name: &str, retry: &str, password: Option<&str>, kerberos: bool) -> Run {
    let run = connect(name, retry, SecurityMode::Negotiate, password, kerberos);
    // The scenario happened: FreeRDP started NLA, then connected again.
    assert!(
        run.said.iter().any(|l| l == "first: nla"),
        "fake server: {:?}",
        run.said
    );
    assert!(
        !run.said.iter().any(|l| l == "second: none"),
        "FreeRDP didn't retry: {:?}",
        run.said
    );
    run
}

/// Connects with `security` to the fake server started with `mode` (its last argument).
fn connect(
    name: &str,
    mode: &str,
    security: SecurityMode,
    password: Option<&str>,
    kerberos: bool,
) -> Run {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(name);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let (cert, key) = (dir.join("cert.pem"), dir.join("key.pem"));
    let made = Command::new("openssl")
        .args([
            "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "1",
        ])
        .args(["-subj", "/CN=fake-rdp-server", "-keyout"])
        .arg(&key)
        .arg("-out")
        .arg(&cert)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .expect("this test needs the openssl command");
    assert!(made.success(), "openssl couldn't make a test certificate");

    let script = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fake_rdp_server.py");
    let mut server = Command::new("python3")
        .arg("-I")
        .arg(&script)
        .arg(&cert)
        .arg(&key)
        .arg(mode)
        .stdout(Stdio::piped())
        .spawn()
        .expect("this test needs python3");
    let mut lines = BufReader::new(server.stdout.take().unwrap()).lines();
    let first = lines.next().unwrap().unwrap();
    let port: u16 = first
        .strip_prefix("port ")
        .and_then(|p| p.parse().ok())
        .unwrap_or_else(|| panic!("fake server said {first:?}"));

    let config = SessionConfig {
        host: "127.0.0.1".into(),
        port,
        username: Some("alice".into()),
        domain: None,
        password: password.map(|p| SecretString::from(p.to_string())),
        security,
        cert_policy: CertPolicy::Verify,
        scale_mode: ScaleMode::MatchLocal,
        fit_mode: FitMode::Fit,
        clipboard: ClipboardMode::Off,
        audio: AudioMode::Off,
        microphone: false,
        kerberos,
        initial: desktop_request(ScaleMode::MatchLocal, LogicalSize::new(800.0, 600.0), 1.0),
        monitors: Vec::new(),
        gateway: None,
        video_decode: Default::default(),
        redirections: Default::default(),
    };
    let (tx, rx) = mpsc::channel();
    let engine = FreeRdpEngine::new(dir.join("freerdp"));
    let handle = engine
        .connect(config, Box::new(move |e| drop(tx.send(e))))
        .expect("connect");

    let mut prompts = Vec::new();
    let start = Instant::now();
    loop {
        assert!(
            start.elapsed() < Duration::from_secs(60),
            "the connection didn't end"
        );
        match rx.recv_timeout(Duration::from_millis(100)) {
            // The fake server's certificate: accept it for this connection only.
            Ok(EngineEvent::CertificatePrompt(p)) => {
                let _ = p.reply.send(CertDecision::AcceptOnce);
            }
            // Record the prompt and answer no (dropping the request cancels it).
            Ok(EngineEvent::AuthRequired(r)) => prompts.push((r.kind, r.unprotected)),
            Ok(EngineEvent::Connected { .. }) => panic!("the fake server can't connect"),
            Ok(EngineEvent::Disconnected(_)) => break,
            _ => {}
        }
    }
    drop(handle);

    let said: Vec<String> = lines.map_while(Result::ok).collect();
    let _ = server.wait();
    Run { prompts, said }
}

#[test]
fn a_retry_without_nla_asks_before_sending_the_saved_password() {
    let Run { prompts, said } = run("password-retry-tls", "tls", Some("saved-password"), false);
    // On the retry, which offered only TLS, Transom was asked (and said no) before
    // anything went on: the password never left.
    assert_eq!(prompts, [(AuthKind::Server, true)], "fake server: {said:?}");
    assert!(
        said.iter().any(|l| l == "second: closed"),
        "fake server: {said:?}"
    );
}

#[test]
fn a_retry_keeps_using_the_kerberos_ticket() {
    // Kerberos single sign-on hands FreeRDP an empty password ("use the ticket
    // cache"). Clearing the password between attempts must keep that, or the retry
    // would ask for a password the ticket covers. A FreeRDP with MS-RDPEAR (the
    // Flatpak's and the AppImage's) first asks for Remote Credential Guard, which the
    // fake server doesn't offer: the engine connects again without it, and that
    // attempt must keep the ticket too.
    let Run { prompts, said } = run("password-retry-kerberos", "nla", None, true);
    assert_eq!(prompts, [], "fake server: {said:?}");
    assert!(
        said.iter().any(|l| l == "second: nla"),
        "fake server: {said:?}"
    );
}

#[test]
fn tls_only_asks_for_tls_alone() {
    // Not NLA's extended form as well (FreeRDP's ExtSecurity), which would have the
    // server sign in with NLA wherever it has it.
    let Run { prompts, said } = connect("tls-only", "single-tls", SecurityMode::Tls, None, false);
    assert!(
        said.iter().any(|l| l == "requested: 0x1"),
        "fake server: {said:?}"
    );
    // With no password, TLS Only asks for one (and was told no).
    assert_eq!(prompts, [(AuthKind::Server, true)], "fake server: {said:?}");
}

#[test]
fn nla_only_ends_when_the_server_picks_tls() {
    // A server, or someone answering for it, can pick TLS whatever the client asked
    // for (FreeRDP asks for TLS along with NLA). NLA Only, and so every connection from
    // a file or link, ends there without asking for the password: FreeRDP takes only
    // a protocol that's enabled.
    let Run { prompts, said } = connect(
        "nla-only",
        "single-tls",
        SecurityMode::Nla,
        Some("saved-password"),
        false,
    );
    assert_eq!(prompts, [], "fake server: {said:?}");
    assert!(
        said.iter().any(|l| l == "single: closed"),
        "fake server: {said:?}"
    );
}
