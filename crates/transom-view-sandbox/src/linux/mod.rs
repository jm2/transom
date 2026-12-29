// SPDX-License-Identifier: Apache-2.0
//! Linux: the policy, [`apply`] and its report.

mod landlock;
mod paths;
pub mod probe;
mod seccomp;
pub mod selftest;
mod sys;

use std::fmt;
use std::io;
use std::os::fd::RawFd;
use std::path::PathBuf;

pub use paths::system_read_only;
pub use seccomp::denied_system_calls;

/// What a session may use beyond the system's libraries and configuration
/// ([`system_read_only`]). Everything else on the filesystem is out of reach once
/// [`apply`] returns.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Policy {
    /// Folders shared as drives: read and write (create, change, delete and move files
    /// and folders in them).
    pub read_write: Vec<PathBuf>,
    /// Extra read-only paths beyond the defaults (e.g. a smart-card library).
    pub read_only: Vec<PathBuf>,
    /// Unix sockets the session's devices need (pcscd, CUPS, PulseAudio/PipeWire-pulse).
    ///
    /// With any listed, the process may create UNIX sockets, and before landlock ABI 9
    /// (kernels after 6.18, whose ABI is 7) it can then connect to every path-named
    /// socket the user can: the session bus, the display, the systemd user instance.
    /// Only ABI 9 restricts connecting to the listed ones ([`Report::unix_sockets`]).
    pub unix_sockets: Vec<PathBuf>,
    /// Device nodes the session opens for reading and writing, with ioctls: a serial
    /// port, a GPU's render node for VA-API decoding, a USB device's usbfs node. What
    /// the libraries read about a device (its folder in sysfs) goes in
    /// [`read_only`](Self::read_only).
    pub devices: Vec<PathBuf>,
    /// Folders whose entries the session may list, here and in the folders beneath,
    /// without reading their files: where libdrm and libudev look for devices
    /// (`/dev/dri`, `/sys/bus`, `/sys/class`). Names only; what a device's files say
    /// needs [`read_only`](Self::read_only).
    pub list_only: Vec<PathBuf>,
    /// Inherited file descriptors to keep open besides standard input, output and error
    /// (which stay open: the helper's IPC socket can be its standard input). Descriptors
    /// the process opened itself with close-on-exec stay open whether listed or not.
    pub keep_fds: Vec<RawFd>,
    /// Allow the kernel keyring (keyctl): a Kerberos ticket cache of type `KEYRING:`
    /// needs it. It gives access to every key in the user's keyrings, not just the
    /// tickets.
    pub kernel_keyring: bool,
}

/// What [`apply`] enforced.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Report {
    /// Inherited descriptors closed (above standard error, not in [`Policy::keep_fds`]).
    pub closed_fds: usize,
    /// The process had capabilities (it runs as root, or was given some) and dropped
    /// them.
    pub capabilities_dropped: bool,
    pub landlock: Landlock,
    pub seccomp: Seccomp,
    /// Which path-named UNIX sockets the process can connect to.
    pub unix_sockets: UnixSockets,
}

/// The landlock ruleset.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Landlock {
    /// Enforced, with what the kernel's ABI version has (see [`Report::landlock_abi`]).
    Enforced { abi: u32 },
    /// The kernel has no landlock (`ENOSYS`), it is turned off (`EOPNOTSUPP`), or a
    /// seccomp filter around the process refuses it (a container's). Nothing on the
    /// filesystem is restricted.
    Unavailable { errno: i32 },
}

/// The seccomp filter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Seccomp {
    /// Installed, for this architecture.
    Enforced { arch: &'static str },
    /// This crate has no filter for the architecture (it has x86_64's and aarch64's).
    UnsupportedArch { arch: &'static str },
}

/// Path-named UNIX sockets the sandboxed process can connect to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnixSockets {
    /// None: it can't create a UNIX socket (seccomp), as no device needs one.
    None,
    /// Only those in [`Policy::unix_sockets`] (landlock ABI 9 or later).
    OnlyListed,
    /// Any the user can connect to, the session bus among them: the policy lists some
    /// and the kernel's landlock can't restrict connecting (before ABI 9), or there is
    /// no seccomp filter for this architecture.
    Any,
}

impl Report {
    /// The kernel's landlock ABI version, 0 without landlock.
    pub fn landlock_abi(&self) -> u32 {
        match self.landlock {
            Landlock::Enforced { abi } => abi,
            Landlock::Unavailable { .. } => 0,
        }
    }

    /// The home directory, $XDG_RUNTIME_DIR and every other file the policy doesn't list
    /// are out of reach.
    pub fn files_restricted(&self) -> bool {
        self.landlock_abi() >= 1
    }

    /// Accepting TCP connections is refused: by the seccomp filter (`listen`), and
    /// binding a port by landlock (ABI 4).
    pub fn tcp_listen_refused(&self) -> bool {
        matches!(self.seccomp, Seccomp::Enforced { .. }) || self.landlock_abi() >= 4
    }

    /// Connecting to an abstract UNIX socket created outside the sandbox, and signalling
    /// a process outside it, are refused (ABI 6).
    pub fn scoped(&self) -> bool {
        self.landlock_abi() >= 6
    }

    /// Everything this crate asks of the kernel is enforced: the seccomp filter, and
    /// landlock with scoping (ABI 6), or ABI 9 if the policy lists UNIX sockets.
    pub fn fully_enforced(&self) -> bool {
        matches!(self.seccomp, Seccomp::Enforced { .. })
            && self.scoped()
            && self.unix_sockets != UnixSockets::Any
    }
}

impl fmt::Display for Report {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.landlock {
            Landlock::Enforced { abi } => write!(f, "landlock ABI {abi}")?,
            Landlock::Unavailable { errno } => {
                write!(f, "no landlock ({})", io::Error::from_raw_os_error(errno))?
            }
        }
        match self.seccomp {
            Seccomp::Enforced { arch } => write!(f, ", seccomp ({arch})")?,
            Seccomp::UnsupportedArch { arch } => write!(f, ", no seccomp filter for {arch}")?,
        }
        let sockets = match self.unix_sockets {
            UnixSockets::None => "none",
            UnixSockets::OnlyListed => "only the listed ones",
            UnixSockets::Any => "any (the kernel can't restrict them)",
        };
        write!(
            f,
            ", UNIX sockets: {sockets}, {} inherited descriptors closed",
            self.closed_fds
        )?;
        if self.capabilities_dropped {
            write!(f, ", capabilities dropped")?;
        }
        if !self.fully_enforced() {
            write!(f, " (partly enforced)")?;
        }
        Ok(())
    }
}

/// Why [`apply`] failed.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// The process has other threads, which the sandbox wouldn't cover.
    #[error(
        "the process has {0} threads: apply the sandbox before starting any (landlock and seccomp cover only the calling thread and those it starts later)"
    )]
    Threads(usize),
    /// A system call failed.
    #[error("{step}: {source}")]
    Sys {
        step: &'static str,
        #[source]
        source: io::Error,
    },
    /// A path the policy lists can't be opened, or the kernel refused a rule for it.
    #[error("{}: {source}", path.display())]
    Path {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    /// The seccomp filter couldn't be compiled or installed.
    #[error("seccomp: {0}")]
    Seccomp(String),
}

/// The kernel's landlock ABI version, `Err` without landlock (see [`Landlock`]).
pub fn landlock_abi() -> io::Result<u32> {
    sys::landlock_abi()
}

/// Sandbox the calling process, irreversibly, in this order:
///
/// 1. `PR_SET_NO_NEW_PRIVS` (no program it runs can gain privileges), then
///    `PR_SET_DUMPABLE` 0 (processes of the same user can't trace it or read its
///    memory), then drop any capabilities.
/// 2. Close every descriptor above standard error that the process inherited (one
///    without close-on-exec: a file, a socket or the session bus connection of the
///    process that started it) and that [`Policy::keep_fds`] doesn't list.
/// 3. Landlock: read [`system_read_only`] and [`Policy::read_only`], read and write
///    [`Policy::read_write`], use [`Policy::devices`], list [`Policy::list_only`];
///    nothing else on the filesystem, no program to run, no TCP port to bind (ABI 4),
///    no abstract UNIX socket or signal outside the sandbox (ABI 6), no path-named
///    UNIX socket but the listed ones (ABI 9). Best effort: an older kernel enforces
///    what its ABI has, and one without landlock nothing; the report says which.
/// 4. Seccomp: refuse the system calls in [`denied_system_calls`] (`listen` among
///    them), namespaces, typing into a terminal, changing the personality, and
///    creating UNIX sockets unless a device needs them.
///
/// Call it while the process has a single thread (it fails otherwise). A descriptor the
/// program opened itself and then cleared close-on-exec on must be in `keep_fds`, or
/// step 2 closes it under its owner (Rust's std never clears it). In the engine helper
/// the call goes right after the helper reads its session's configuration and before
/// it creates the FreeRDP instance: what FreeRDP and its libraries open before the
/// sandbox stays open after it.
///
/// When a path the policy lists can't be opened, or the process has other threads,
/// `apply` fails before it changes anything; after any other error the process is
/// partly sandboxed, and should exit.
pub fn apply(policy: &Policy) -> Result<Report, Error> {
    let threads = std::fs::read_dir("/proc/self/task")
        .map_err(|source| Error::Sys {
            step: "/proc/self/task",
            source,
        })?
        .count();
    if threads != 1 {
        return Err(Error::Threads(threads));
    }
    // What can fail on the policy's account fails before the process changes: a path
    // it lists that doesn't exist, a filter that doesn't compile.
    let prepared = landlock::prepare(policy)?;
    let programs = seccomp::arch()
        .map(|arch| seccomp::programs(policy, arch))
        .transpose()?;

    // 1.
    let sys = |step| {
        move |source: rustix::io::Errno| Error::Sys {
            step,
            source: source.into(),
        }
    };
    rustix::thread::set_no_new_privs(true).map_err(sys("PR_SET_NO_NEW_PRIVS"))?;
    rustix::process::set_dumpable_behavior(rustix::process::DumpableBehavior::NotDumpable)
        .map_err(sys("PR_SET_DUMPABLE"))?;
    let capabilities_dropped = drop_capabilities().map_err(sys("capset"))?;

    // 2.
    let closed_fds = sys::close_inherited(&policy.keep_fds).map_err(|source| Error::Sys {
        step: "/proc/self/fd",
        source,
    })?;

    // 3.
    let landlock = landlock::restrict(prepared)?;

    // 4.
    let seccomp = match &programs {
        Some(programs) => {
            seccomp::install(programs)?;
            Seccomp::Enforced {
                arch: std::env::consts::ARCH,
            }
        }
        None => Seccomp::UnsupportedArch {
            arch: std::env::consts::ARCH,
        },
    };

    let abi = match landlock {
        Landlock::Enforced { abi } => abi,
        Landlock::Unavailable { .. } => 0,
    };
    let unix_sockets = match seccomp {
        Seccomp::Enforced { .. } if policy.unix_sockets.is_empty() => UnixSockets::None,
        _ if abi >= 9 => UnixSockets::OnlyListed,
        _ => UnixSockets::Any,
    };
    Ok(Report {
        closed_fds,
        capabilities_dropped,
        landlock,
        seccomp,
        unix_sockets,
    })
}

/// Clear the calling thread's capability sets, if it has any.
fn drop_capabilities() -> rustix::io::Result<bool> {
    use rustix::thread::{CapabilitySet, CapabilitySets, capabilities, set_capabilities};
    let now = capabilities(None)?;
    if now.effective.is_empty() && now.permitted.is_empty() && now.inheritable.is_empty() {
        return Ok(false);
    }
    set_capabilities(
        None,
        CapabilitySets {
            effective: CapabilitySet::empty(),
            permitted: CapabilitySet::empty(),
            inheritable: CapabilitySet::empty(),
        },
    )?;
    Ok(true)
}
