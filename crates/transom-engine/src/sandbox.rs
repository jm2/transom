// SPDX-License-Identifier: Apache-2.0
//! The helper's sandbox: what a session needs ([`SandboxPolicy`]) as the policy
//! `transom-view-sandbox` applies (ADR 0009, Containment; on macOS, ADR 0011;
//! docs/security.md, "The helper's sandbox").

use std::os::fd::RawFd;
use std::path::{Path, PathBuf};

use crate::policy::{SandboxPolicy, WRITABLE_CONFIG_FOLDERS};

/// The sandbox's policy for a session that needs `session`, keeping the connection's
/// descriptors `keep_fds` open.
///
/// What the session lists but isn't there is left out, and logged: the sandbox opens
/// (on macOS, resolves) every path it is given and refuses one that's missing, though
/// FreeRDP couldn't use it either (a shared folder or a serial port that's gone, a
/// socket whose service isn't running, a ticket cache that was never created).
/// FreeRDP's configuration folder and the folders it writes in are created first
/// ([`create_config_dir`]) so that they are there; the folder itself is only read.
#[cfg(target_os = "linux")]
pub fn policy(session: &SandboxPolicy, keep_fds: &[RawFd]) -> transom_view_sandbox::Policy {
    transom_view_sandbox::Policy {
        read_write: present(&session.read_write, "a file or folder the session uses"),
        read_only: present(
            &session
                .config_dir
                .iter()
                .chain(&session.read_only)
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

/// The sandbox's policy for a session that needs `session` (see the Linux version): on
/// macOS also FreeRDP's machine-wide folders, which are in Homebrew's prefix, and the
/// app bundle's libraries. The kernel keyring doesn't exist there; sound is Core
/// Audio's services rather than a socket.
#[cfg(target_os = "macos")]
pub fn policy(session: &SandboxPolicy, keep_fds: &[RawFd]) -> transom_view_sandbox::Policy {
    // Usually not there: no warning for these.
    let machine_wide: Vec<PathBuf> = transom_view_freerdp::system_config_folders()
        .into_iter()
        .filter(|p| p.exists())
        .collect();
    let read_only: Vec<PathBuf> = session
        .config_dir
        .iter()
        .chain(&session.read_only)
        .cloned()
        .collect();
    transom_view_sandbox::Policy {
        read_write: present(&session.read_write, "a file or folder the session uses"),
        read_only: present(&read_only, "a file the session reads")
            .into_iter()
            .chain(machine_wide)
            .collect(),
        libraries: own_files(),
        unix_sockets: present(&session.unix_sockets, "a socket the session uses"),
        devices: present(&session.devices, "a device the session uses"),
        keep_fds: keep_fds.to_vec(),
        audio: session.audio,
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
#[cfg(target_os = "linux")]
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

/// The app bundle's libraries and resources, when the helper is in one
/// (`Transom.app/Contents/MacOS/transom-engine`): `Contents/Frameworks`, the dylibs
/// (already loaded, but the sandbox adds those by itself), and `Contents/Resources`,
/// where OpenSSL's legacy provider (loaded while a session starts), configuration and
/// CA certificates are.
#[cfg(target_os = "macos")]
fn own_files() -> Vec<PathBuf> {
    let Some(contents) = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.canonicalize().ok())
        .and_then(|exe| bundle_contents(&exe))
    else {
        return Vec::new();
    };
    ["Frameworks", "Resources"]
        .iter()
        .map(|d| contents.join(d))
        .filter(|p| p.is_dir())
        .collect()
}

/// `X.app/Contents` for an executable in `X.app/Contents/MacOS`.
#[cfg(any(target_os = "macos", test))]
fn bundle_contents(exe: &Path) -> Option<PathBuf> {
    let macos = exe.parent()?;
    let contents = macos.parent()?;
    let in_bundle = macos.file_name()? == "MacOS"
        && contents.file_name()? == "Contents"
        && contents.parent()?.extension()? == "app";
    in_bundle.then(|| contents.to_owned())
}

/// Create FreeRDP's configuration folder and the folders it writes in
/// ([`WRITABLE_CONFIG_FOLDERS`]), mode 0700, where they aren't there: once the sandbox
/// is applied FreeRDP can write in those, but create nothing.
///
/// A link or a file in one's place is replaced by a folder: the sandbox resolves links,
/// and a link to the `server` folder would let the session write where FreeRDP keeps
/// the certificates it trusts. No sandboxed helper can put one there (on macOS its
/// profile refuses writing these folders themselves); [`check_config_folders`] checks
/// again when the sandbox is built.
pub fn create_config_dir(dir: &Path) {
    use std::os::unix::fs::DirBuilderExt;
    for folder in WRITABLE_CONFIG_FOLDERS {
        let path = dir.join(folder);
        if path.symlink_metadata().is_ok_and(|m| !m.is_dir())
            && let Err(e) = std::fs::remove_file(&path)
        {
            tracing::warn!(path = %path.display(), "couldn't remove what's in a FreeRDP folder's place: {e}");
        }
        if let Err(e) = std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&path)
        {
            tracing::warn!(dir = %dir.display(), "couldn't create FreeRDP's configuration folder: {e}");
        }
    }
}

/// `Err` if a folder of FreeRDP's folder that the session writes in isn't a folder of
/// its own there: a link (to `server`, say) put in its place since
/// [`create_config_dir`] looked, by another session's helper, which the sandbox would
/// follow. On Linux no helper can replace one; on macOS its profile refuses that too
/// (`transom-view-sandbox`'s `sbpl.rs`), so this is a second check.
fn check_config_folders(session: &SandboxPolicy) -> Result<(), String> {
    let Some(dir) = &session.config_dir else {
        return Ok(());
    };
    // Not there: left out of the sandbox, which writes nothing in it.
    let Ok(real_dir) = std::fs::canonicalize(dir) else {
        return Ok(());
    };
    for folder in WRITABLE_CONFIG_FOLDERS {
        let path = dir.join(folder);
        if !session.read_write.contains(&path) {
            continue;
        }
        let Ok(meta) = path.symlink_metadata() else {
            continue;
        };
        let real = std::fs::canonicalize(&path).ok();
        if !meta.is_dir() || real != Some(real_dir.join(folder)) {
            return Err(format!(
                "FreeRDP's {folder} folder ({}) isn't a folder of its own: the sandbox would \
                 let the session write elsewhere",
                path.display()
            ));
        }
    }
    Ok(())
}

/// Apply the sandbox for `session`, for good. `Err`: it couldn't be applied, and the
/// session must not go on.
pub fn apply(session: &SandboxPolicy, keep_fds: &[RawFd]) -> Result<(), String> {
    check_config_folders(session)?;
    let policy = policy(session, keep_fds);
    #[cfg(target_os = "macos")]
    match transom_view_sandbox::profile(&policy) {
        Ok(profile) => tracing::debug!("the sandbox's profile:\n{profile}"),
        Err(e) => return Err(e.to_string()),
    }
    let report = transom_view_sandbox::apply(&policy).map_err(|e| e.to_string())?;
    tracing::info!(%report, "sandbox applied");
    #[cfg(target_os = "linux")]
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
        assert_eq!(p.read_write, std::slice::from_ref(&dir));
        // FreeRDP's folder is only read.
        let config = SandboxPolicy {
            config_dir: Some(dir.clone()),
            ..SandboxPolicy::default()
        };
        let c = policy(&config, &[]);
        assert!(c.read_write.is_empty());
        assert_eq!(c.read_only[0], dir);
        assert!(p.unix_sockets.is_empty());
        assert_eq!(p.devices, [PathBuf::from("/dev/null")]);
        assert_eq!(p.keep_fds, [7, 8]);
        #[cfg(target_os = "linux")]
        assert!(p.kernel_keyring);
        // Only folders of the helper's own, and only those that exist.
        assert!(p.read_only.iter().all(|d| d.exists()));
        #[cfg(target_os = "macos")]
        assert!(p.libraries.iter().all(|d| d.is_dir()));
    }

    #[test]
    fn the_bundle_is_found_from_the_helper() {
        assert_eq!(
            bundle_contents(Path::new(
                "/Applications/Transom.app/Contents/MacOS/transom-engine"
            )),
            Some(PathBuf::from("/Applications/Transom.app/Contents"))
        );
        for not in [
            "/opt/homebrew/bin/transom-engine",
            "/x/Contents/MacOS/transom-engine",
            "/x.app/MacOS/transom-engine",
            "/transom-engine",
        ] {
            assert_eq!(bundle_contents(Path::new(not)), None, "{not}");
        }
    }

    #[test]
    fn the_config_dir_is_created_private() {
        use std::os::unix::fs::PermissionsExt;
        let base = std::env::temp_dir().join(format!("transom-engine-test-{}", std::process::id()));
        let dir = base.join("FreeRDP");
        create_config_dir(&dir);
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        let modes: Vec<u32> = std::iter::once(dir.clone())
            .chain(WRITABLE_CONFIG_FOLDERS.map(|f| dir.join(f)))
            .map(|p| mode(&p))
            .collect();
        std::fs::remove_dir_all(&base).unwrap();
        assert_eq!(modes, [0o700; 3]);
    }

    #[test]
    fn a_link_in_a_writable_folders_place_fails_the_session() {
        let base =
            std::env::temp_dir().join(format!("transom-engine-check-{}", std::process::id()));
        let dir = base.join("FreeRDP");
        create_config_dir(&dir);
        std::fs::create_dir(dir.join("server")).unwrap();
        let session = SandboxPolicy {
            config_dir: Some(dir.clone()),
            read_write: vec![dir.join("licenses")],
            ..SandboxPolicy::default()
        };
        let real = check_config_folders(&session);
        std::fs::remove_dir(dir.join("licenses")).unwrap();
        std::os::unix::fs::symlink(dir.join("server"), dir.join("licenses")).unwrap();
        let link = check_config_folders(&session);
        std::fs::remove_dir_all(&base).unwrap();
        assert_eq!(real, Ok(()));
        assert!(link.is_err_and(|e| e.contains("licenses")));
    }

    #[test]
    fn a_link_in_a_writable_folders_place_becomes_a_folder() {
        let base = std::env::temp_dir().join(format!("transom-engine-link-{}", std::process::id()));
        let dir = base.join("FreeRDP");
        std::fs::create_dir_all(dir.join("server")).unwrap();
        std::fs::write(dir.join("server/known.pem"), "a certificate").unwrap();
        std::os::unix::fs::symlink(dir.join("server"), dir.join("licenses")).unwrap();
        std::fs::write(dir.join("printers"), "a file").unwrap();
        create_config_dir(&dir);
        let real = |f: &str| {
            std::fs::symlink_metadata(dir.join(f))
                .unwrap()
                .file_type()
                .is_dir()
        };
        let (licences, printers) = (real("licenses"), real("printers"));
        let kept = dir.join("server/known.pem").exists();
        std::fs::remove_dir_all(&base).unwrap();
        assert!(licences && printers && kept);
    }
}
