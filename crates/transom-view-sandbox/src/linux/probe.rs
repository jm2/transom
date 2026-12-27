// SPDX-License-Identifier: Apache-2.0
//! The self-test's probes: each tries one thing the sandbox is meant to refuse, and
//! returns the kernel's answer. Where the thing is allowed, the probe's arguments make
//! it harmless (see each one). The tests use them, and so does [`selftest`]
//! (super::selftest).

use std::fs::OpenOptions;
use std::io;
use std::os::fd::OwnedFd;
use std::os::linux::net::SocketAddrExt;
use std::os::unix::net::{SocketAddr, UnixStream};
use std::path::Path;

#[cfg(target_arch = "x86_64")]
pub use super::sys::x32_getpid;
pub use super::sys::{
    bpf, clone_user_namespace, clone3_empty, io_uring_setup, ioctl_byte, is_open,
    listen_tcp_unbound, perf_event_open, personality, ptrace_cont, ptrace_seize,
    read_process_memory, session_keyring, unshare_user_namespace, userfaultfd,
};

/// TIOCSTI, the ioctl that types into a terminal.
pub const TIOCSTI: u64 = 0x5412;

fn pid(pid: i32) -> io::Result<rustix::process::Pid> {
    rustix::process::Pid::from_raw(pid).ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))
}

/// Take a copy of descriptor `fd` of process `pid` (pidfd_open, then pidfd_getfd).
pub fn take_descriptor(target: i32, fd: i32) -> io::Result<OwnedFd> {
    let pidfd = rustix::process::pidfd_open(pid(target)?, rustix::process::PidfdFlags::empty())?;
    Ok(rustix::process::pidfd_getfd(
        pidfd,
        fd,
        rustix::process::PidfdGetfdFlags::empty(),
    )?)
}

/// Whether a signal could be sent to `pid` (kill with signal 0, which sends nothing).
pub fn signal(target: i32) -> io::Result<()> {
    Ok(rustix::process::test_kill_process(pid(target)?)?)
}

/// The parent process's ID.
pub fn parent() -> Option<i32> {
    rustix::process::getppid().map(|p| p.as_raw_nonzero().get())
}

/// Connect to the UNIX socket at `path`.
pub fn connect_unix(path: &Path) -> io::Result<UnixStream> {
    UnixStream::connect(path)
}

/// Connect to the abstract UNIX socket `name` (without the leading NUL).
pub fn connect_abstract(name: &[u8]) -> io::Result<UnixStream> {
    UnixStream::connect_addr(&SocketAddr::from_abstract_name(name)?)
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

/// The error a refused system call gives: EPERM (seccomp, ptrace and signal checks) or
/// EACCES (landlock's filesystem rules).
pub fn is_refusal(e: &io::Error) -> bool {
    matches!(e.raw_os_error(), Some(libc::EPERM | libc::EACCES))
}
