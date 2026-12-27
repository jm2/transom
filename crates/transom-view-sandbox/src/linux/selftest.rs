// SPDX-License-Identifier: Apache-2.0
//! A self-test for a program that applies the sandbox: it applies a policy, then tries
//! what the sandbox must refuse (the home directory, the session bus, tracing the
//! parent process, …) and what a session needs (reading the system's libraries and
//! configuration, connecting over TCP), and prints one line per check.
//!
//! The engine helper exposes it as `--sandbox-selftest`, which calls [`main`] with the
//! policy it would use and the arguments that follow. `scripts/sandbox-check.py`
//! starts such a program with a fake home directory and session bus, and checks the
//! result; `cargo run -p transom-view-sandbox --example sandbox-selftest` runs it with
//! the default policy.
//!
//! Arguments, each adding a target to the ones taken from the environment
//! ([`Targets::from_env`]):
//!
//! ```text
//! --home DIR            a home directory that must not be readable
//! --deny-read PATH      a file that must not be readable
//! --deny-write DIR      a folder in which no file may be created
//! --deny-socket PATH    a UNIX socket that must not accept a connection (a session bus)
//! --tcp HOST:PORT       a TCP listener that must accept one
//! ```

use std::ffi::OsString;
use std::fmt;
use std::fs::File;
use std::io::{self, Read};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::os::fd::AsFd;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use super::probe;
use super::{Policy, Report, UnixSockets, apply};

/// What the self-test tries.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Targets {
    /// A home directory that must not be listable or readable.
    pub home: Option<PathBuf>,
    /// Files that must not be readable.
    pub read_denied: Vec<PathBuf>,
    /// Folders in which no file may be created.
    pub write_denied: Vec<PathBuf>,
    /// UNIX sockets that must not accept a connection: the session bus, the display.
    pub sockets_denied: Vec<PathBuf>,
    /// A TCP listener that must accept a connection.
    pub tcp: Option<SocketAddr>,
    /// The process that must not be traced, read or signalled.
    pub parent: Option<i32>,
}

impl Targets {
    /// From the environment: `$HOME`; the session bus (`$DBUS_SESSION_BUS_ADDRESS`'s
    /// path, `$XDG_RUNTIME_DIR/bus`) and the display's sockets (`$WAYLAND_DISPLAY`,
    /// X11's for `$DISPLAY`), those that exist; the temporary folder and the home
    /// directory, for writing; the parent process.
    pub fn from_env() -> Self {
        let env = |name| std::env::var_os(name).filter(|v| !v.is_empty());
        let home = env("HOME").map(PathBuf::from);
        let runtime = env("XDG_RUNTIME_DIR").map(PathBuf::from);
        let mut sockets = Vec::new();
        if let Some(addr) = env("DBUS_SESSION_BUS_ADDRESS") {
            sockets.extend(dbus_paths(&addr.to_string_lossy()));
        }
        if let Some(runtime) = &runtime {
            sockets.push(runtime.join("bus"));
            if let Some(wayland) = env("WAYLAND_DISPLAY") {
                sockets.push(runtime.join(wayland));
            }
        }
        if let Some(display) = env("DISPLAY")
            && let Some(n) = display
                .to_string_lossy()
                .strip_prefix(':')
                .and_then(|d| d.split('.').next())
                .filter(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        {
            sockets.push(PathBuf::from(format!("/tmp/.X11-unix/X{n}")));
        }
        let mut write_denied = vec![std::env::temp_dir()];
        write_denied.extend(home.clone());
        Targets {
            home,
            read_denied: Vec::new(),
            write_denied,
            sockets_denied: sockets,
            tcp: None,
            parent: probe::parent(),
        }
    }

    /// [`from_env`](Self::from_env), with the arguments' targets added (see the module's
    /// documentation).
    pub fn parse(args: impl IntoIterator<Item = OsString>) -> Result<Self, String> {
        let mut t = Self::from_env();
        let mut args = args.into_iter();
        while let Some(arg) = args.next() {
            let mut value = || {
                args.next()
                    .ok_or_else(|| format!("{} needs a value", arg.to_string_lossy()))
            };
            match arg.to_str() {
                Some("--home") => {
                    let home = PathBuf::from(value()?);
                    t.write_denied.push(home.clone());
                    t.home = Some(home);
                }
                Some("--deny-read") => t.read_denied.push(value()?.into()),
                Some("--deny-write") => t.write_denied.push(value()?.into()),
                Some("--deny-socket") => t.sockets_denied.push(value()?.into()),
                Some("--tcp") => {
                    let v = value()?;
                    let v = v.to_string_lossy();
                    t.tcp = Some(
                        v.to_socket_addrs()
                            .ok()
                            .and_then(|mut a| a.next())
                            .ok_or_else(|| format!("--tcp {v}: not HOST:PORT"))?,
                    );
                }
                _ => return Err(format!("unknown argument {}", arg.to_string_lossy())),
            }
        }
        t.sockets_denied.dedup();
        t.write_denied.dedup();
        Ok(t)
    }
}

/// The socket paths in a D-Bus address (`unix:path=…`, separated by `;`).
fn dbus_paths(address: &str) -> Vec<PathBuf> {
    address
        .split(';')
        .filter_map(|a| a.strip_prefix("unix:"))
        .flat_map(|params| params.split(','))
        .filter_map(|kv| kv.strip_prefix("path="))
        .map(PathBuf::from)
        .collect()
}

/// A check's result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Pass(String),
    Fail(String),
    /// Not run here (the target doesn't exist, or the kernel doesn't have the feature
    /// and the report says so).
    Skip(String),
}

/// One check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Check {
    pub name: String,
    pub outcome: Outcome,
}

impl fmt::Display for Check {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (word, why) = match &self.outcome {
            Outcome::Pass(w) => ("ok  ", w),
            Outcome::Fail(w) => ("FAIL", w),
            Outcome::Skip(w) => ("skip", w),
        };
        write!(f, "{word} {}: {why}", self.name)
    }
}

/// Expect the sandbox to refuse: pass on EPERM or EACCES.
fn refused<T>(result: io::Result<T>) -> Outcome {
    match result {
        Err(e) if probe::is_refusal(&e) => Outcome::Pass(format!("refused ({e})")),
        Err(e) => Outcome::Fail(format!("failed, but not refused: {e}")),
        Ok(_) => Outcome::Fail("allowed".into()),
    }
}

/// Expect it to work.
fn allowed<T>(result: io::Result<T>) -> Outcome {
    match result {
        Ok(_) => Outcome::Pass("works".into()),
        Err(e) => Outcome::Fail(e.to_string()),
    }
}

/// Run every check in a process that [`apply`] has sandboxed with `policy`.
pub fn checks(policy: &Policy, report: &Report, targets: &Targets) -> Vec<Check> {
    let mut out = Vec::new();
    let mut check = |name: String, outcome: Outcome| out.push(Check { name, outcome });

    check(
        "no_new_privs".into(),
        match rustix::thread::no_new_privs() {
            Ok(true) => Outcome::Pass("set".into()),
            other => Outcome::Fail(format!("{other:?}")),
        },
    );
    check(
        "dumpable".into(),
        match rustix::process::dumpable_behavior() {
            Ok(rustix::process::DumpableBehavior::NotDumpable) => Outcome::Pass("off".into()),
            other => Outcome::Fail(format!("{other:?}")),
        },
    );
    check("inherited descriptors".into(), inherited(policy));

    // Files.
    let files = |what: &str, r: io::Result<()>| {
        if report.files_restricted() {
            refused(r)
        } else {
            Outcome::Fail(format!("{what}: no landlock ({report})"))
        }
    };
    if let Some(home) = &targets.home {
        check(
            format!("list {}", home.display()),
            files("home", std::fs::read_dir(home).map(drop)),
        );
    }
    for path in &targets.read_denied {
        check(
            format!("read {}", path.display()),
            files("read", File::open(path).map(drop)),
        );
    }
    for dir in &targets.write_denied {
        check(
            format!("create a file in {}", dir.display()),
            files("write", probe::create_file_in(dir)),
        );
    }
    let true_ = Path::new("/usr/bin/true");
    check(
        "run /usr/bin/true".into(),
        if true_.exists() {
            files("exec", probe::run(true_).map(drop))
        } else {
            Outcome::Skip("not installed".into())
        },
    );
    check("read the system's files".into(), allowed(read_system()));

    // Sockets.
    for path in &targets.sockets_denied {
        let name = format!("connect to {}", path.display());
        if !path.exists() {
            check(name, Outcome::Skip("no socket there".into()));
            continue;
        }
        check(name, refused(probe::connect_unix(path)));
    }
    check(
        "create a UNIX socket".into(),
        match report.unix_sockets {
            // A path that doesn't exist: ENOENT if the socket could be created.
            UnixSockets::None => refused(probe::connect_unix(Path::new(
                "/nonexistent/transom-sandbox-probe",
            ))),
            other => Outcome::Skip(format!("the policy lists UNIX sockets ({other:?})")),
        },
    );
    check(
        "create a UNIX datagram socket pair".into(),
        match report.unix_sockets {
            // Either end could connect() or sendto() another socket by path.
            UnixSockets::None => refused(std::os::unix::net::UnixDatagram::pair().map(drop)),
            other => Outcome::Skip(format!("the policy lists UNIX sockets ({other:?})")),
        },
    );
    let listen = |r: io::Result<()>| {
        if report.tcp_listen_refused() {
            refused(r)
        } else {
            Outcome::Skip(format!("{report}"))
        }
    };
    check("listen on a TCP port".into(), listen(probe::listen_tcp()));
    check(
        "listen on a port the kernel picks".into(),
        listen(probe::listen_tcp_unbound().map(drop)),
    );
    if let Some(addr) = targets.tcp {
        check(
            format!("connect to {addr} (TCP)"),
            allowed(TcpStream::connect_timeout(&addr, Duration::from_secs(5))),
        );
    }

    // Other processes.
    if let Some(parent) = targets.parent {
        check(
            format!("ptrace the parent ({parent})"),
            refused(probe::ptrace_seize(parent)),
        );
        check(
            "read the parent's memory".into(),
            refused(probe::read_process_memory(parent)),
        );
        check(
            "take the parent's descriptors".into(),
            match probe::take_descriptor(parent, 0) {
                Err(e) if e.raw_os_error() == Some(libc::ENOSYS) => {
                    Outcome::Skip("no pidfd_getfd in this kernel".into())
                }
                r => refused(r),
            },
        );
        check(
            "signal the parent".into(),
            if report.scoped() {
                refused(probe::signal(parent))
            } else {
                Outcome::Skip(format!(
                    "landlock ABI {} doesn't scope signals",
                    report.landlock_abi()
                ))
            },
        );
    }

    // System calls.
    check(
        "create a user namespace".into(),
        refused(probe::unshare_user_namespace()),
    );
    check(
        "clone into a user namespace".into(),
        refused(probe::clone_user_namespace()),
    );
    check(
        "use the kernel keyring".into(),
        if policy.kernel_keyring {
            Outcome::Skip("the policy allows it".into())
        } else {
            refused(probe::session_keyring())
        },
    );
    check("io_uring".into(), refused(probe::io_uring_setup()));
    check("perf_event_open".into(), refused(probe::perf_event_open()));
    check("bpf".into(), refused(probe::bpf()));
    check("userfaultfd".into(), refused(probe::userfaultfd()));
    check(
        "turn off address randomisation".into(),
        refused(probe::personality(0x0040000)),
    );
    check(
        "type into a terminal (TIOCSTI)".into(),
        match File::open("/dev/null") {
            Ok(null) => {
                let a = probe::ioctl_byte(null.as_fd(), probe::TIOCSTI);
                let b = probe::ioctl_byte(null.as_fd(), probe::TIOCSTI | 1 << 32);
                match (refused(a), refused(b)) {
                    (Outcome::Pass(w), Outcome::Pass(_)) => Outcome::Pass(w),
                    (Outcome::Pass(_), other) | (other, _) => other,
                }
            }
            Err(e) => Outcome::Fail(format!("/dev/null: {e}")),
        },
    );
    check(
        "clone3".into(),
        match probe::clone3_empty() {
            Err(e) if e.raw_os_error() == Some(libc::ENOSYS) => {
                Outcome::Pass("ENOSYS (threads use clone)".into())
            }
            other => Outcome::Fail(format!("{other:?}")),
        },
    );
    check(
        "start a thread".into(),
        allowed(std::thread::Builder::new().spawn(|| ()).map(|h| h.join())),
    );
    out
}

/// No descriptor above standard error is inherited (without close-on-exec), except
/// the kept ones.
fn inherited(policy: &Policy) -> Outcome {
    let entries = match std::fs::read_dir("/proc/self/fd") {
        Ok(e) => e,
        Err(e) => return Outcome::Fail(format!("/proc/self/fd: {e}")),
    };
    let fds: Vec<i32> = entries
        .filter_map(|e| e.ok()?.file_name().to_str()?.parse().ok())
        .collect();
    let mut left = Vec::new();
    for fd in fds {
        if fd <= 2 || policy.keep_fds.contains(&fd) || !probe::is_open(fd) {
            continue;
        }
        // Descriptors opened by this process have close-on-exec: only inherited ones
        // count.
        if !cloexec(fd) {
            left.push(fd);
        }
    }
    if left.is_empty() {
        Outcome::Pass("none left open".into())
    } else {
        Outcome::Fail(format!("still open: {left:?}"))
    }
}

/// Whether descriptor `fd` has close-on-exec (`/proc/self/fdinfo`'s flags, octal).
fn cloexec(fd: i32) -> bool {
    std::fs::read_to_string(format!("/proc/self/fdinfo/{fd}"))
        .ok()
        .and_then(|info| {
            info.lines()
                .find_map(|l| l.strip_prefix("flags:"))
                .and_then(|f| u32::from_str_radix(f.trim(), 8).ok())
        })
        .is_some_and(|flags| flags & libc::O_CLOEXEC as u32 != 0)
}

/// What a session reads: the process's status, randomness, a system library folder.
fn read_system() -> io::Result<()> {
    std::fs::read_to_string("/proc/self/status")?;
    let mut bytes = [0u8; 16];
    File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    std::fs::read_dir("/usr/lib")?.next().transpose()?;
    for optional in ["/etc/hosts", "/etc/nsswitch.conf"] {
        match std::fs::read(optional) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            r => {
                r?;
            }
        }
    }
    Ok(())
}

/// The `--sandbox-selftest` mode: apply `policy`, run [`checks`] against the targets in
/// `args` (and the environment's), print the report and one line per check, and fail
/// if the sandbox couldn't be applied or any check failed.
pub fn main(policy: &Policy, args: impl IntoIterator<Item = OsString>) -> ExitCode {
    let targets = match Targets::parse(args) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("sandbox self-test: {e}");
            return ExitCode::from(2);
        }
    };
    let report = match apply(policy) {
        Ok(r) => r,
        Err(e) => {
            println!("FAIL apply: {e}");
            return ExitCode::from(2);
        }
    };
    println!("sandbox: {report}");
    let results = checks(policy, &report, &targets);
    let failed = results
        .iter()
        .filter(|c| matches!(c.outcome, Outcome::Fail(_)))
        .count();
    for c in &results {
        println!("{c}");
    }
    if failed == 0 {
        println!("sandbox self-test passed");
        ExitCode::SUCCESS
    } else {
        println!("sandbox self-test: {failed} checks failed");
        ExitCode::FAILURE
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dbus_addresses() {
        assert_eq!(
            dbus_paths("unix:path=/run/user/1000/bus"),
            [PathBuf::from("/run/user/1000/bus")]
        );
        assert_eq!(
            dbus_paths("unix:abstract=/tmp/dbus-x,guid=1;unix:guid=2,path=/tmp/b"),
            [PathBuf::from("/tmp/b")]
        );
        assert!(dbus_paths("tcp:host=localhost,port=1").is_empty());
    }

    #[test]
    fn arguments_add_targets() {
        let args = [
            "--home",
            "/h",
            "--deny-socket",
            "/s",
            "--tcp",
            "127.0.0.1:9",
        ];
        let t = Targets::parse(args.map(OsString::from)).unwrap();
        assert_eq!(t.home.as_deref(), Some(Path::new("/h")));
        assert!(t.write_denied.contains(&PathBuf::from("/h")));
        assert!(t.sockets_denied.contains(&PathBuf::from("/s")));
        assert_eq!(t.tcp, Some("127.0.0.1:9".parse().unwrap()));
        assert!(Targets::parse(["--tcp"].map(OsString::from)).is_err());
        assert!(Targets::parse(["--bogus"].map(OsString::from)).is_err());
    }
}
