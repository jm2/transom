// SPDX-License-Identifier: Apache-2.0
//! The landlock ruleset: which files and folders the sandboxed process may use, and how.
//!
//! The rights are the kernel's (`include/uapi/linux/landlock.h`). Each kernel handles
//! the rights of its ABI version and older ones; the ruleset handles all of those, so
//! anything a rule doesn't grant is refused, and asks for nothing newer (best effort:
//! an older kernel enforces less, and the [`Report`](super::Report) says what).

use std::io;
use std::os::fd::{AsFd, OwnedFd};
use std::path::{Path, PathBuf};

use rustix::fs::{FileType, Mode, OFlags};

use super::sys::{self, RulesetAttr};
use super::{Error, Landlock, Policy};

// Filesystem rights, with the ABI version that added each.
pub(super) const EXECUTE: u64 = 1 << 0;
pub(super) const WRITE_FILE: u64 = 1 << 1;
pub(super) const READ_FILE: u64 = 1 << 2;
pub(super) const READ_DIR: u64 = 1 << 3;
pub(super) const REMOVE_DIR: u64 = 1 << 4;
pub(super) const REMOVE_FILE: u64 = 1 << 5;
pub(super) const MAKE_CHAR: u64 = 1 << 6;
pub(super) const MAKE_DIR: u64 = 1 << 7;
pub(super) const MAKE_REG: u64 = 1 << 8;
pub(super) const MAKE_SOCK: u64 = 1 << 9;
pub(super) const MAKE_FIFO: u64 = 1 << 10;
pub(super) const MAKE_BLOCK: u64 = 1 << 11;
pub(super) const MAKE_SYM: u64 = 1 << 12;
/// ABI 2: link or rename into another folder.
pub(super) const REFER: u64 = 1 << 13;
/// ABI 3.
pub(super) const TRUNCATE: u64 = 1 << 14;
/// ABI 5: ioctl on a device file.
pub(super) const IOCTL_DEV: u64 = 1 << 15;
/// ABI 9: connect to a path-named UNIX socket.
pub(super) const RESOLVE_UNIX: u64 = 1 << 16;

/// ABI 4: bind a TCP socket (listen).
const NET_BIND_TCP: u64 = 1 << 0;
/// ABI 6.
const SCOPE_ABSTRACT_UNIX_SOCKET: u64 = 1 << 0;
const SCOPE_SIGNAL: u64 = 1 << 1;

/// The rights a rule on something that isn't a folder may grant.
const FILE_RIGHTS: u64 = EXECUTE | WRITE_FILE | READ_FILE | TRUNCATE | IOCTL_DEV | RESOLVE_UNIX;

/// Read a file or a folder's files.
pub(super) const READ: u64 = READ_FILE | READ_DIR;
/// A shared folder: read, change, create and delete files and folders in it, and move
/// them within it. Not links (RDP has none), sockets, pipes or device files.
pub(super) const READ_WRITE: u64 =
    READ | WRITE_FILE | TRUNCATE | MAKE_REG | MAKE_DIR | REMOVE_FILE | REMOVE_DIR | REFER;
/// A device node: open it for reading and writing, and ioctl.
pub(super) const DEVICE: u64 = READ | WRITE_FILE | IOCTL_DEV;

/// The filesystem rights the kernel of ABI version `abi` knows.
pub(super) fn fs_rights(abi: u32) -> u64 {
    let mut rights = EXECUTE
        | WRITE_FILE
        | READ_FILE
        | READ_DIR
        | REMOVE_DIR
        | REMOVE_FILE
        | MAKE_CHAR
        | MAKE_DIR
        | MAKE_REG
        | MAKE_SOCK
        | MAKE_FIFO
        | MAKE_BLOCK
        | MAKE_SYM;
    if abi >= 2 {
        rights |= REFER;
    }
    if abi >= 3 {
        rights |= TRUNCATE;
    }
    if abi >= 5 {
        rights |= IOCTL_DEV;
    }
    if abi >= 9 {
        rights |= RESOLVE_UNIX;
    }
    rights
}

/// What the ruleset handles on a kernel of ABI version `abi`.
pub(super) fn ruleset_attr(abi: u32) -> RulesetAttr {
    RulesetAttr {
        handled_access_fs: fs_rights(abi),
        // Connecting stays allowed (the session needs it); listening doesn't.
        handled_access_net: if abi >= 4 { NET_BIND_TCP } else { 0 },
        scoped: if abi >= 6 {
            SCOPE_ABSTRACT_UNIX_SOCKET | SCOPE_SIGNAL
        } else {
            0
        },
    }
}

/// One rule: `rights` beneath `path` (a file, a folder, a socket or a device node).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Rule {
    pub path: PathBuf,
    pub rights: u64,
    /// The policy listed it, so it must exist (the system paths are optional).
    pub required: bool,
}

/// The rules for `policy`: the system's paths first, then the policy's.
pub(super) fn rules(policy: &Policy) -> Vec<Rule> {
    let mut rules: Vec<Rule> = super::paths::system_read_only()
        .into_iter()
        .map(|path| Rule {
            path,
            rights: READ,
            required: false,
        })
        .collect();
    rules.extend(
        super::paths::system_devices()
            .into_iter()
            .map(|(path, rights)| Rule {
                path: path.into(),
                rights,
                required: false,
            }),
    );
    let listed = [
        (&policy.read_only, READ),
        (&policy.read_write, READ_WRITE),
        (&policy.devices, DEVICE),
        (&policy.list_only, READ_DIR),
        (&policy.unix_sockets, RESOLVE_UNIX),
    ];
    for (paths, rights) in listed {
        rules.extend(paths.iter().map(|path| Rule {
            path: path.clone(),
            rights,
            required: true,
        }));
    }
    rules
}

/// The rules' paths, opened: done before the process changes at all, so that a path
/// the policy lists and that doesn't exist fails [`apply`](super::apply) without
/// effect. The descriptors have close-on-exec, which keeps them from the closing of
/// inherited descriptors.
#[derive(Debug)]
pub(super) struct Prepared(Vec<(Rule, OwnedFd)>);

pub(super) fn prepare(policy: &Policy) -> Result<Prepared, Error> {
    let mut opened = Vec::new();
    for rule in rules(policy) {
        match open_path(&rule.path) {
            Ok(fd) => opened.push((rule, fd)),
            // A system path this system doesn't have, or can't reach (a folder on the way
            // it may not search): the libraries can't read it either.
            Err(_) if !rule.required => {}
            Err(source) => {
                return Err(Error::Path {
                    path: rule.path,
                    source,
                });
            }
        }
    }
    Ok(Prepared(opened))
}

/// Build and enforce the ruleset.
pub(super) fn restrict(prepared: Prepared) -> Result<Landlock, Error> {
    let abi = match sys::landlock_abi() {
        Ok(abi) => abi,
        Err(e) => {
            return Ok(Landlock::Unavailable {
                errno: e.raw_os_error().unwrap_or(0),
            });
        }
    };
    let attr = ruleset_attr(abi);
    let ruleset = sys::landlock_create_ruleset(&attr).map_err(|source| Error::Sys {
        step: "landlock_create_ruleset",
        source,
    })?;
    for (rule, fd) in &prepared.0 {
        let is_dir = rustix::fs::fstat(fd)
            .map(|st| FileType::from_raw_mode(st.st_mode) == FileType::Directory)
            .map_err(|e| Error::Path {
                path: rule.path.clone(),
                source: e.into(),
            })?;
        let mut rights = rule.rights & attr.handled_access_fs;
        if !is_dir {
            rights &= FILE_RIGHTS;
        }
        if rights == 0 {
            // A right this kernel doesn't have (a socket before ABI 9).
            continue;
        }
        sys::landlock_add_path_rule(ruleset.as_fd(), fd.as_fd(), rights).map_err(|source| {
            Error::Path {
                path: rule.path.clone(),
                source,
            }
        })?;
    }
    drop(prepared);
    sys::landlock_restrict_self(ruleset.as_fd()).map_err(|source| Error::Sys {
        step: "landlock_restrict_self",
        source,
    })?;
    Ok(Landlock::Enforced { abi })
}

/// An `O_PATH` descriptor for a rule, following links (the rule applies to what a
/// path names, as the libraries open it).
fn open_path(path: &Path) -> io::Result<OwnedFd> {
    Ok(rustix::fs::open(
        path,
        OFlags::PATH | OFlags::CLOEXEC,
        Mode::empty(),
    )?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_abi_handles_what_it_knows_and_nothing_newer() {
        assert_eq!(fs_rights(1), 0x1fff);
        assert_eq!(fs_rights(2), 0x3fff);
        assert_eq!(fs_rights(3), 0x7fff);
        assert_eq!(fs_rights(4), 0x7fff);
        assert_eq!(fs_rights(5), 0xffff);
        assert_eq!(fs_rights(8), 0xffff);
        assert_eq!(fs_rights(9), 0x1ffff);
        assert_eq!(fs_rights(12), 0x1ffff);
        assert_eq!(ruleset_attr(3).handled_access_net, 0);
        assert_eq!(ruleset_attr(4).handled_access_net, NET_BIND_TCP);
        assert_eq!(ruleset_attr(5).scoped, 0);
        assert_eq!(ruleset_attr(6).scoped, 3);
    }

    #[test]
    fn nothing_grants_execution_links_or_special_files() {
        for rights in [READ, READ_WRITE, DEVICE, READ_DIR, RESOLVE_UNIX] {
            assert_eq!(
                rights & (EXECUTE | MAKE_SYM | MAKE_SOCK | MAKE_FIFO | MAKE_CHAR | MAKE_BLOCK),
                0
            );
        }
        // Only devices get ioctl, only sockets get connect.
        assert_eq!(READ_WRITE & (IOCTL_DEV | RESOLVE_UNIX), 0);
    }

    #[test]
    fn the_policy_comes_after_the_system_and_must_exist() {
        let policy = Policy {
            read_write: vec!["/srv/share".into()],
            unix_sockets: vec!["/run/pcscd/pcscd.comm".into()],
            ..Policy::default()
        };
        let rules = rules(&policy);
        let share = rules
            .iter()
            .find(|r| r.path == Path::new("/srv/share"))
            .unwrap();
        assert!(share.required);
        assert_eq!(share.rights, READ_WRITE);
        let sock = rules
            .iter()
            .find(|r| r.path == Path::new("/run/pcscd/pcscd.comm"))
            .unwrap();
        assert_eq!(sock.rights, RESOLVE_UNIX);
        assert!(
            rules
                .iter()
                .filter(|r| !r.required)
                .all(|r| r.rights & WRITE_FILE == 0 || r.path == Path::new("/dev/null"))
        );
        // No sysfs device tree, with devices or without: the policy lists what of it
        // a device needs.
        assert!(!rules.iter().any(|r| r.path == Path::new("/sys/devices")));
        let gpu = Policy {
            devices: vec!["/dev/dri/renderD128".into()],
            list_only: vec!["/dev/dri".into()],
            read_only: vec!["/sys/devices/pci0000:00/0000:00:02.0".into()],
            ..Policy::default()
        };
        let gpu_rules = super::rules(&gpu);
        let rights = |p: &str| {
            let r: Vec<_> = gpu_rules
                .iter()
                .filter(|r| r.path == Path::new(p))
                .collect();
            assert_eq!(r.len(), 1, "{p}");
            assert!(r[0].required, "{p}");
            r[0].rights
        };
        assert_eq!(rights("/dev/dri/renderD128"), DEVICE);
        assert_eq!(rights("/dev/dri"), READ_DIR);
        assert_eq!(rights("/sys/devices/pci0000:00/0000:00:02.0"), READ);
        assert!(
            !gpu_rules
                .iter()
                .any(|r| r.path.starts_with("/sys/dev/char"))
        );
    }
}
