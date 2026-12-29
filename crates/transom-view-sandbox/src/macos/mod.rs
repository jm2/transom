// SPDX-License-Identifier: Apache-2.0
//! macOS: the policy, [`apply`] and its report. The sandbox is Seatbelt's, the one
//! `sandbox-exec`, Chromium's and Firefox's child processes use: a profile the process
//! applies to itself with `sandbox_init`, which needs no signature or entitlement
//! (ADR 0011).

mod paths;
pub mod probe;
pub mod selftest;
mod sys;

use std::fmt;
use std::io;
use std::os::fd::RawFd;
use std::path::{Path, PathBuf};

pub use paths::{system_code, system_read_only};

use crate::sbpl;

/// What a session may use beyond the system's libraries and configuration
/// ([`system_code`], [`system_read_only`]). Everything else on the filesystem, every
/// UNIX socket and every mach service but the DNS resolver's are out of reach once
/// [`apply`] returns.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Policy {
    /// Folders shared as drives, and FreeRDP's own: read and write (create, change,
    /// delete and move files and folders in them).
    pub read_write: Vec<PathBuf>,
    /// Extra files and folders to read (FreeRDP's machine-wide settings).
    pub read_only: Vec<PathBuf>,
    /// Extra folders to read and load libraries from (dlopen): the helper's bundle's
    /// `Frameworks` and `Resources`, where OpenSSL's legacy provider is. The folders of
    /// the libraries already loaded are added without being listed ([`system_code`]).
    pub libraries: Vec<PathBuf>,
    /// UNIX sockets the session's devices need (CUPS), besides mDNSResponder's.
    pub unix_sockets: Vec<PathBuf>,
    /// Device nodes the session opens for reading and writing, with ioctls (serial
    /// ports).
    pub devices: Vec<PathBuf>,
    /// Inherited file descriptors to keep open besides standard input, output and error.
    /// Descriptors the process opened itself with close-on-exec stay open whether listed
    /// or not.
    pub keep_fds: Vec<RawFd>,
    /// Plays sound: Core Audio's services (`coreaudiod`). Through them, a process may
    /// also record from the microphone if the user has let Transom use it.
    pub audio: bool,
}

/// What [`apply`] enforced.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Report {
    /// Inherited descriptors closed (above standard error, not in [`Policy::keep_fds`]).
    pub closed_fds: usize,
    /// The profile's rules (`allow` forms, the refusal of everything else aside).
    pub rules: usize,
}

impl fmt::Display for Report {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "Seatbelt profile (everything refused but {} rules), {} inherited descriptors closed",
            self.rules, self.closed_fds
        )
    }
}

/// Why [`apply`] failed.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// A path the policy lists can't be resolved, or can't be written in a profile.
    #[error("{}: {source}", path.display())]
    Path {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    /// `sandbox_init` refused the profile: its message.
    #[error("sandbox_init refused the profile: {0}")]
    Profile(String),
    /// A system call failed.
    #[error("{step}: {source}")]
    Sys {
        step: &'static str,
        #[source]
        source: io::Error,
    },
}

/// The profile [`apply`] applies for `policy`, as SBPL text: every path resolved (links
/// followed, `/private/etc` for `/etc`), since Seatbelt matches the path of the file
/// opened, not the name it was opened by.
///
/// `Err` for a path the policy lists that doesn't exist, or that a profile can't hold
/// (one with a control character, or not UTF-8). The system's paths that don't exist on
/// this Mac are left out.
pub fn profile(policy: &Policy) -> Result<String, Error> {
    let resolve = |paths: &[PathBuf]| -> Result<Vec<PathBuf>, Error> {
        paths
            .iter()
            .map(|p| {
                std::fs::canonicalize(p).map_err(|source| Error::Path {
                    path: p.clone(),
                    source,
                })
            })
            .collect()
    };
    let mut code = existing(&system_code());
    code.extend(resolve(&policy.libraries)?);
    let mut read_only = existing(&system_read_only());
    read_only.extend(resolve(&policy.read_only)?);
    let mut devices = existing(&[PathBuf::from("/dev/null")]);
    devices.extend(resolve(&policy.devices)?);
    let read_write = dedup(resolve(&policy.read_write)?);
    let folders = read_write.iter().filter(|p| p.is_dir()).cloned().collect();
    let rules = sbpl::Rules {
        code: dedup(code),
        read_only: dedup(read_only),
        read_write,
        folders,
        devices: dedup(devices),
        read_files: existing(&paths::system_files()),
        unix_sockets: dedup(resolve(&policy.unix_sockets)?),
        audio: policy.audio,
    };
    sbpl::write(&rules).map_err(|(path, why)| Error::Path {
        path,
        source: io::Error::new(io::ErrorKind::InvalidInput, why),
    })
}

/// Those of `paths` that exist, resolved.
fn existing(paths: &[PathBuf]) -> Vec<PathBuf> {
    paths
        .iter()
        .filter_map(|p| std::fs::canonicalize(p).ok())
        .collect()
}

/// `paths` without repeats, in their order.
fn dedup(paths: Vec<PathBuf>) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::with_capacity(paths.len());
    for p in paths {
        if !out.contains(&p) {
            out.push(p);
        }
    }
    out
}

/// Sandbox the calling process, irreversibly:
///
/// 1. Close every descriptor above standard error that the process inherited (one
///    without close-on-exec: a file, a socket, a pipe or shared memory of the process
///    that started it) and that [`Policy::keep_fds`] doesn't list. Seatbelt checks a
///    file when it is opened: one already open would stay usable.
/// 2. `sandbox_init` with the [`profile`] for `policy`: everything is refused but
///    reading [`system_code`], [`system_read_only`] and [`Policy::read_only`], loading
///    libraries from [`system_code`] and [`Policy::libraries`], reading and writing
///    [`Policy::read_write`] and [`Policy::devices`], connecting to any host over TCP
///    and UDP, to the DNS resolver and to [`Policy::unix_sockets`], and looking up the
///    resolver's mach services (and Core Audio's with [`Policy::audio`]). Not running a
///    program, listening, reading other processes' arguments or signalling them, or
///    reaching the keychain, the pasteboard, the display or launching apps.
///
/// Unlike Linux's, the sandbox covers every thread of the process, those already
/// running included. What the process opened before the call stays open after it.
///
/// When a path the policy lists can't be resolved or written, `apply` fails before it
/// changes anything; if `sandbox_init` refuses the profile, inherited descriptors are
/// already closed, and the process should exit.
pub fn apply(policy: &Policy) -> Result<Report, Error> {
    let profile = profile(policy)?;
    let rules = profile.matches("\n(allow ").count();
    let closed_fds = sys::close_inherited(&policy.keep_fds).map_err(|source| Error::Sys {
        step: "closing inherited descriptors",
        source,
    })?;
    sys::apply_profile(&profile).map_err(Error::Profile)?;
    Ok(Report { closed_fds, rules })
}

/// The folders of the libraries the process has loaded, other than the system's (in
/// the shared cache) and its own executable: where a library loads its plugins from
/// (OpenSSL's providers, beneath its own folder).
pub fn loaded_library_folders() -> Vec<PathBuf> {
    let exe = std::env::current_exe()
        .ok()
        .and_then(|e| std::fs::canonicalize(e).ok());
    let mut folders = Vec::new();
    for image in sys::loaded_images() {
        let Ok(image) = std::fs::canonicalize(&image) else {
            continue;
        };
        if Some(&image) == exe.as_ref() || paths::is_system(&image) {
            continue;
        }
        if let Some(dir) = image.parent().map(Path::to_path_buf)
            && !folders.contains(&dir)
        {
            folders.push(dir);
        }
    }
    folders
}
