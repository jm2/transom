// SPDX-License-Identifier: Apache-2.0
//! The helper's sandbox: what a session needs ([`SandboxPolicy`]) as the policy
//! `transom-view-sandbox` applies (ADR 0009, Containment; docs/security.md, "The
//! helper's sandbox").

use std::os::fd::RawFd;
use std::path::{Path, PathBuf};

use crate::policy::SandboxPolicy;

/// The sandbox's policy for a session that needs `session`, keeping the connection's
/// descriptors `keep_fds` open.
///
/// What the session lists but isn't there is left out, and logged: the sandbox opens
/// every path it is given and refuses one that's missing, though FreeRDP couldn't use
/// it either (a shared folder or a serial port that's gone, a socket whose service isn't
/// running, a ticket cache that was never created). FreeRDP's configuration folder is
/// created first ([`create_config_dir`]) so that it is there.
pub fn policy(session: &SandboxPolicy, keep_fds: &[RawFd]) -> transom_view_sandbox::Policy {
    transom_view_sandbox::Policy {
        read_write: present(&session.read_write, "a file or folder the session uses"),
        read_only: present(
            &session
                .read_only
                .iter()
                .cloned()
                .chain(own_files())
                .collect::<Vec<_>>(),
            "a file the session reads",
        ),
        unix_sockets: present(&session.unix_sockets, "a socket the session uses"),
        devices: present(&session.devices, "a device the session uses"),
        list_only: present(&session.list_only, "a folder the session lists"),
        keep_fds: keep_fds.to_vec(),
        kernel_keyring: session.kernel_keyring,
    }
}

/// The paths of `paths` that exist; the others are logged as `what`.
fn present(paths: &[PathBuf], what: &str) -> Vec<PathBuf> {
    paths
        .iter()
        .filter(|p| {
            let there = p.exists();
            if !there {
                tracing::warn!(path = %p.display(), "{what} isn't there: left out of the sandbox");
            }
            there
        })
        .cloned()
        .collect()
}

/// The helper's own libraries and data when it isn't installed in the system's
/// folders, which the sandbox's base covers: the AppImage's, `usr/lib` and `usr/share`
/// of its mount (the helper is `usr/bin/transom-engine` there), whose libraries the
/// helper and FreeRDP's channels load while a session runs.
fn own_files() -> Vec<PathBuf> {
    let Some(prefix) = std::env::current_exe()
        .ok()
        .and_then(|exe| Some(exe.parent()?.parent()?.to_owned()))
    else {
        return Vec::new();
    };
    ["lib", "share"]
        .iter()
        .map(|d| prefix.join(d))
        .filter(|p| p.is_dir())
        .collect()
}

/// Create FreeRDP's configuration folder (mode 0700) if it isn't there: once the
/// sandbox is applied FreeRDP can write in it, but not create it.
pub fn create_config_dir(dir: &Path) {
    use std::os::unix::fs::DirBuilderExt;
    if let Err(e) = std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
    {
        tracing::warn!(dir = %dir.display(), "couldn't create FreeRDP's configuration folder: {e}");
    }
}

/// Apply the sandbox for `session`, for good. `Err`: it couldn't be applied, and the
/// session must not go on.
pub fn apply(session: &SandboxPolicy, keep_fds: &[RawFd]) -> Result<(), String> {
    let report =
        transom_view_sandbox::apply(&policy(session, keep_fds)).map_err(|e| e.to_string())?;
    tracing::info!(%report, "sandbox applied");
    if !report.files_restricted() {
        tracing::warn!(
            "this kernel has no landlock: the engine can read and write every file you can"
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_paths_stay_out_of_the_policy() {
        let dir = std::env::temp_dir();
        let session = SandboxPolicy {
            read_write: vec![dir.clone(), dir.join("transom-engine-test-missing")],
            unix_sockets: vec!["/nonexistent/pcscd.comm".into()],
            devices: vec!["/dev/null".into(), "/dev/ttyTRANSOM-missing".into()],
            kernel_keyring: true,
            ..SandboxPolicy::default()
        };
        let p = policy(&session, &[7, 8]);
        assert_eq!(p.read_write, [dir]);
        assert!(p.unix_sockets.is_empty());
        assert_eq!(p.devices, [PathBuf::from("/dev/null")]);
        assert_eq!(p.keep_fds, [7, 8]);
        assert!(p.kernel_keyring);
        // Only folders of the helper's own prefix, and only those that exist.
        assert!(p.read_only.iter().all(|d| d.is_dir()));
    }

    #[test]
    fn the_config_dir_is_created_private() {
        use std::os::unix::fs::PermissionsExt;
        let base = std::env::temp_dir().join(format!("transom-engine-test-{}", std::process::id()));
        let dir = base.join("FreeRDP");
        create_config_dir(&dir);
        let mode = std::fs::metadata(&dir).unwrap().permissions().mode();
        std::fs::remove_dir_all(&base).unwrap();
        assert_eq!(mode & 0o777, 0o700);
    }
}
