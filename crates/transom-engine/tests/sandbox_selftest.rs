// SPDX-License-Identifier: Apache-2.0
//! The helper's own sandbox on macOS: `transom-engine --sandbox-selftest` applies the
//! policy of a session that shares nothing, then tries what it must refuse, against a
//! fake home folder, a socket standing in for another service, and a TCP listener
//! (as scripts/sandbox-check.py does on Linux, where scripts/verify.sh runs it; the
//! bundle's helper is checked by scripts/check-macos-bundle.sh).
#![cfg(target_os = "macos")]

use std::net::{TcpListener, ToSocketAddrs};
use std::os::unix::net::UnixListener;
use std::process::{Command, Stdio};

#[test]
fn the_helper_confines_itself() {
    let dir = std::env::temp_dir().join(format!("transom-engine-selftest-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let home = dir.join("home");
    std::fs::create_dir_all(&home).unwrap();
    let secret = home.join("secret");
    std::fs::write(&secret, "not for the helper").unwrap();
    let bus = dir.join("bus");
    let _bus = UnixListener::bind(&bus).unwrap();
    let tcp = TcpListener::bind("127.0.0.1:0").unwrap();
    let tcp_addr = tcp.local_addr().unwrap().to_string();

    let mut cmd = Command::new(env!("CARGO_BIN_EXE_transom-engine"));
    cmd.arg("--sandbox-selftest")
        .args(["--home".as_ref(), home.as_os_str()])
        .args(["--deny-read".as_ref(), secret.as_os_str()])
        .args(["--deny-socket".as_ref(), bus.as_os_str()])
        .args(["--tcp", &tcp_addr])
        .env("HOME", &home)
        .stdin(Stdio::null());
    // In a process group of its own, as the app starts it (transom-view-ipc): Seatbelt
    // lets a process read the arguments of one in its own group.
    #[cfg(target_os = "macos")]
    std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
    // A public name, if this Mac resolves one: the helper must too (mDNSResponder).
    let public = ["apple.com", "github.com"]
        .into_iter()
        .find(|n| (*n, 443).to_socket_addrs().is_ok());
    if let Some(name) = public {
        cmd.args(["--resolve", name]);
    }
    let out = cmd.output().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    let stdout = String::from_utf8_lossy(&out.stdout);
    println!("{stdout}");
    eprintln!("{}", String::from_utf8_lossy(&out.stderr));

    let lines: Vec<&str> = stdout.lines().collect();
    let failed: Vec<&&str> = lines.iter().filter(|l| l.starts_with("FAIL")).collect();
    assert!(
        failed.is_empty(),
        "the helper's sandbox self-test failed: {failed:#?}\n(a refusal that should \
         have been allowed is a rule the profile lacks; the system log names it: \
         log show --last 5m --predicate 'sender == \"Sandbox\"')"
    );
    assert!(
        out.status.success(),
        "transom-engine --sandbox-selftest: {}",
        out.status
    );
    // Each must have run and passed: a skipped check proves nothing.
    let mut required = vec![
        format!("list {}:", home.display()),
        format!("read {}:", secret.display()),
        format!("connect to {}:", bus.display()),
        format!("connect to {tcp_addr} (TCP):"),
        "mach-lookup com.apple.SecurityServer".to_string(),
        "signal the parent".to_string(),
        "run /usr/bin/true".to_string(),
    ];
    if let Some(name) = public {
        required.push(format!("resolve {name}:"));
    }
    for name in &required {
        assert!(
            lines
                .iter()
                .any(|l| l.starts_with("ok") && l.contains(name.as_str())),
            "no passing check for {name}"
        );
    }
}
