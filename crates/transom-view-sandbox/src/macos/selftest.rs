// SPDX-License-Identifier: Apache-2.0
//! A self-test for a program that applies the sandbox (macOS): it applies a policy,
//! then tries what the sandbox must refuse (the home folder, other sockets, the
//! keychain's and the pasteboard's services, signalling the parent process, …) and
//! what a session needs (reading the system's libraries and configuration, resolving a
//! name, connecting over TCP), and prints one line per check, as on Linux.
//!
//! The engine helper exposes it as `--sandbox-selftest`, which calls [`main`] with the
//! policy it would use and the arguments that follow. `scripts/sandbox-check.py`
//! starts such a program with a fake home folder and checks the result, and
//! `scripts/check-macos-bundle.sh` runs it on the helper in the app bundle;
//! `cargo run -p transom-view-sandbox --example sandbox-selftest` runs it with the
//! default policy.
//!
//! What can only be tried where it exists is first tried before the sandbox is applied:
//! a mach service this Mac doesn't run, or a parent whose arguments it can't read, is
//! skipped, not counted as refused. Names aren't resolved beforehand, since the
//! resolver could keep a connection open: each `--resolve` name must resolve here.
//!
//! Arguments, each adding a target to the ones taken from the environment
//! ([`Targets::from_env`]):
//!
//! ```text
//! --home DIR            a home folder that must not be listable or writable
//! --deny-read PATH      a file that must not be readable
//! --deny-write DIR      a folder in which no file may be created
//! --deny-socket PATH    a UNIX socket that must not accept a connection
//! --deny-mach NAME      a mach service that must not be found
//! --allow-read PATH     a file or folder that must stay readable
//! --resolve NAME        a host name that must resolve
//! --tcp HOST:PORT       a TCP listener that must accept a connection
//! ```

use std::ffi::OsString;
use std::fmt;
use std::fs::File;
use std::io::{self, Read};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use super::probe::{self, Lookup};
use super::{Policy, Report, apply};

/// The mach service a session must still find: mDNSResponder's.
const RESOLVER_SERVICE: &str = "com.apple.dnssd.service";

/// What the self-test tries.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Targets {
    /// A home folder that must not be listable.
    pub home: Option<PathBuf>,
    /// Files that must not be readable.
    pub read_denied: Vec<PathBuf>,
    /// Folders in which no file may be created.
    pub write_denied: Vec<PathBuf>,
    /// UNIX sockets that must not accept a connection.
    pub sockets_denied: Vec<PathBuf>,
    /// Mach services that must not be found.
    pub mach_denied: Vec<String>,
    /// Files and folders that must stay readable.
    pub read_allowed: Vec<PathBuf>,
    /// Host names that must resolve.
    pub resolve: Vec<String>,
    /// A TCP listener that must accept a connection.
    pub tcp: Option<SocketAddr>,
    /// The process that must not be signalled, nor its arguments read.
    pub parent: Option<i32>,
}

impl Targets {
    /// From the environment: `$HOME`; the temporary folder and the home folder, for
    /// writing; the keychain's, the pasteboard's, the display's and the other services
    /// of [`probe::DENIED_SERVICES`]; `localhost`; the parent process.
    pub fn from_env() -> Self {
        let home = std::env::var_os("HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from);
        let mut write_denied = vec![std::env::temp_dir()];
        write_denied.extend(home.clone());
        Targets {
            home,
            read_denied: Vec::new(),
            write_denied,
            sockets_denied: Vec::new(),
            mach_denied: probe::DENIED_SERVICES
                .iter()
                .map(|(n, _)| n.to_string())
                .collect(),
            read_allowed: Vec::new(),
            resolve: vec!["localhost".into()],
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
                Some("--deny-mach") => t.mach_denied.push(value()?.to_string_lossy().into()),
                Some("--allow-read") => t.read_allowed.push(value()?.into()),
                Some("--resolve") => t.resolve.push(value()?.to_string_lossy().into()),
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
        t.write_denied.dedup();
        t.mach_denied.dedup();
        t.resolve.dedup();
        Ok(t)
    }
}

/// A check's result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Pass(String),
    Fail(String),
    /// Not run here (the target doesn't exist, or didn't work before the sandbox
    /// either).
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

/// What worked before the sandbox was applied: the checks that need a target which
/// may not exist here run only for these.
#[derive(Debug, Clone, Default)]
pub struct Before {
    /// The mach services that were found.
    pub services: Vec<String>,
    /// The parent's arguments could be read.
    pub parent_arguments: bool,
}

impl Before {
    /// Try the targets, unsandboxed.
    pub fn probe(targets: &Targets) -> Self {
        let services = targets
            .mach_denied
            .iter()
            .map(String::as_str)
            .chain([RESOLVER_SERVICE])
            .filter(|n| matches!(probe::mach_lookup(n), Ok(Lookup::Found)))
            .map(str::to_string)
            .collect();
        let parent_arguments = targets
            .parent
            .is_some_and(|p| probe::process_arguments(p).is_ok());
        Before {
            services,
            parent_arguments,
        }
    }
}

/// Run every check in a process that [`apply`] has sandboxed with `policy`, `before`
/// being what [`Before::probe`] found beforehand.
pub fn checks(policy: &Policy, targets: &Targets, before: &Before) -> Vec<Check> {
    let mut out = Vec::new();
    let mut check = |name: String, outcome: Outcome| out.push(Check { name, outcome });

    check(
        "inherited descriptors".into(),
        match probe::inherited_descriptors(&policy.keep_fds) {
            Ok(left) if left.is_empty() => Outcome::Pass("none left open".into()),
            Ok(left) => Outcome::Fail(format!("still open: {left:?}")),
            Err(e) => Outcome::Fail(format!("listing descriptors: {e}")),
        },
    );

    // Files.
    if let Some(home) = &targets.home {
        check(
            format!("list {}", home.display()),
            refused(std::fs::read_dir(home).map(drop)),
        );
    }
    for path in &targets.read_denied {
        check(
            format!("read {}", path.display()),
            refused(File::open(path).map(drop)),
        );
    }
    for dir in &targets.write_denied {
        check(
            format!("create a file in {}", dir.display()),
            refused(probe::create_file_in(dir)),
        );
    }
    for path in &targets.read_allowed {
        check(format!("read {}", path.display()), allowed(read(path)));
    }
    check("read the system's files".into(), allowed(read_system()));
    check(
        "run /usr/bin/true".into(),
        refused(probe::run(Path::new("/usr/bin/true"))),
    );

    // Sockets and the network.
    for path in &targets.sockets_denied {
        let name = format!("connect to {}", path.display());
        if !path.exists() {
            check(name, Outcome::Skip("no socket there".into()));
            continue;
        }
        check(name, refused(probe::connect_unix(path)));
    }
    check("listen on a TCP port".into(), refused(probe::listen_tcp()));
    if let Some(addr) = targets.tcp {
        check(
            format!("connect to {addr} (TCP)"),
            allowed(TcpStream::connect_timeout(&addr, Duration::from_secs(5))),
        );
    }
    for name in &targets.resolve {
        check(format!("resolve {name}"), allowed(probe::resolve(name)));
    }

    // Mach services.
    let lookup = |name: &str| match probe::mach_lookup(name) {
        Ok(Lookup::Found) => Ok(()),
        Ok(Lookup::Failed(kr)) => Err(kr),
        Err(e) => Err(-(e.raw_os_error().unwrap_or(1))),
    };
    for name in &targets.mach_denied {
        let what = probe::DENIED_SERVICES
            .iter()
            .find(|(n, _)| n == name)
            .map_or(String::new(), |(_, w)| format!(" ({w})"));
        check(
            format!("mach-lookup {name}{what}"),
            if !before.services.contains(name) {
                Outcome::Skip("not found before the sandbox either".into())
            } else {
                match lookup(name) {
                    Err(kr) => Outcome::Pass(format!("refused (bootstrap_look_up: {kr})")),
                    Ok(()) => Outcome::Fail("allowed".into()),
                }
            },
        );
    }
    check(
        format!("mach-lookup {RESOLVER_SERVICE} (the DNS resolver)"),
        if !before.services.iter().any(|s| s == RESOLVER_SERVICE) {
            Outcome::Skip("not found before the sandbox either".into())
        } else {
            match lookup(RESOLVER_SERVICE) {
                Ok(()) => Outcome::Pass("works".into()),
                Err(kr) => Outcome::Fail(format!("bootstrap_look_up: {kr}")),
            }
        },
    );

    // Other processes.
    if let Some(parent) = targets.parent {
        check(
            format!("signal the parent ({parent})"),
            refused(probe::signal(parent)),
        );
        check(
            "read the parent's arguments and environment".into(),
            if before.parent_arguments {
                refused(probe::process_arguments(parent))
            } else {
                Outcome::Skip("not readable before the sandbox either".into())
            },
        );
    }
    check(
        "start a thread".into(),
        allowed(std::thread::Builder::new().spawn(|| ()).map(|h| h.join())),
    );
    out
}

/// Read a file, or list a folder.
fn read(path: &Path) -> io::Result<()> {
    if path.is_dir() {
        std::fs::read_dir(path)?.next().transpose()?;
    } else {
        let mut buf = [0u8; 64];
        let _ = File::open(path)?.read(&mut buf)?;
    }
    Ok(())
}

/// What a session reads: randomness, a system library folder, name resolution's and
/// the time zone's files.
fn read_system() -> io::Result<()> {
    let mut bytes = [0u8; 16];
    File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    std::fs::read_dir("/usr/lib")?.next().transpose()?;
    std::fs::read_dir("/System/Library/Frameworks")?
        .next()
        .transpose()?;
    for optional in ["/etc/hosts", "/etc/services", "/usr/share/zoneinfo/UTC"] {
        match std::fs::read(optional) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            r => {
                r.map_err(|e| io::Error::new(e.kind(), format!("{optional}: {e}")))?;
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
    let before = Before::probe(&targets);
    let report: Report = match apply(policy) {
        Ok(r) => r,
        Err(e) => {
            println!("FAIL apply: {e}");
            return ExitCode::from(2);
        }
    };
    println!("sandbox: {report}");
    let results = checks(policy, &targets, &before);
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
    fn arguments_add_targets() {
        let args = [
            "--home",
            "/h",
            "--deny-socket",
            "/s",
            "--deny-mach",
            "com.example.x",
            "--allow-read",
            "/r",
            "--resolve",
            "example.com",
            "--tcp",
            "127.0.0.1:9",
        ];
        let t = Targets::parse(args.map(OsString::from)).unwrap();
        assert_eq!(t.home.as_deref(), Some(Path::new("/h")));
        assert!(t.write_denied.contains(&PathBuf::from("/h")));
        assert!(t.sockets_denied.contains(&PathBuf::from("/s")));
        assert!(t.mach_denied.iter().any(|n| n == "com.example.x"));
        assert!(
            t.mach_denied
                .iter()
                .any(|n| n == "com.apple.SecurityServer")
        );
        assert_eq!(t.read_allowed, [PathBuf::from("/r")]);
        assert_eq!(t.resolve, ["localhost", "example.com"]);
        assert_eq!(t.tcp, Some("127.0.0.1:9".parse().unwrap()));
        assert!(Targets::parse(["--tcp"].map(OsString::from)).is_err());
        assert!(Targets::parse(["--bogus"].map(OsString::from)).is_err());
    }
}
