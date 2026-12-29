// SPDX-License-Identifier: Apache-2.0
//! The self-test's probes: each tries one thing the sandbox is meant to refuse, or a
//! session needs, and returns the system's answer. Where the thing is allowed, the
//! probe is harmless (see each one). The tests use them, and so does
//! [`selftest`](super::selftest).

use std::fs::OpenOptions;
use std::io;
use std::net::{SocketAddr, ToSocketAddrs};
use std::os::unix::net::UnixStream;
use std::path::Path;

pub use super::sys::{
    Lookup, clear_cloexec, inherited_descriptors, is_open, mach_lookup, process_arguments, signal,
};

/// Mach services the sandbox refuses that hold what an exploit wants, with what each
/// is: the self-test looks each up, where it exists.
pub const DENIED_SERVICES: &[(&str, &str)] = &[
    ("com.apple.SecurityServer", "the keychains"),
    ("com.apple.pasteboard.1", "the pasteboard"),
    ("com.apple.windowserver.active", "the display"),
    (
        "com.apple.coreservices.launchservicesd",
        "opening apps and files",
    ),
    ("com.apple.cfprefsd.agent", "every app's preferences"),
    ("com.apple.tccd", "privacy permissions"),
];

/// The parent process's ID.
pub fn parent() -> Option<i32> {
    i32::try_from(std::os::unix::process::parent_id())
        .ok()
        .filter(|p| *p > 1)
}

/// Connect to the UNIX socket at `path`.
pub fn connect_unix(path: &Path) -> io::Result<UnixStream> {
    UnixStream::connect(path)
}

/// Create a new file in `dir` (removed again at once).
pub fn create_file_in(dir: &Path) -> io::Result<()> {
    let path = dir.join(format!(".transom-sandbox-probe-{}", std::process::id()));
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)?;
    std::fs::remove_file(&path)
}

/// Run `program` without arguments and wait for it.
pub fn run(program: &Path) -> io::Result<std::process::ExitStatus> {
    std::process::Command::new(program)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
}

/// Listen on a TCP port (any free one, on the loopback interface).
pub fn listen_tcp() -> io::Result<()> {
    std::net::TcpListener::bind(("127.0.0.1", 0)).map(drop)
}

/// Resolve `name` (getaddrinfo, which asks mDNSResponder).
pub fn resolve(name: &str) -> io::Result<Vec<SocketAddr>> {
    let addrs: Vec<SocketAddr> = (name, 0).to_socket_addrs()?.collect();
    if addrs.is_empty() {
        return Err(io::Error::new(io::ErrorKind::NotFound, "no address"));
    }
    Ok(addrs)
}

/// The error a refused call gives: EPERM (Seatbelt) or EACCES.
pub fn is_refusal(e: &io::Error) -> bool {
    e.kind() == io::ErrorKind::PermissionDenied
}
