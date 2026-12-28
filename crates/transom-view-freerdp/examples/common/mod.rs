// SPDX-License-Identifier: Apache-2.0
//! What the example tools share.

use std::io;
use std::path::{Path, PathBuf};

/// A new directory only this user can use, for FreeRDP's configuration, removed when
/// dropped.
///
/// Not a fixed name in the shared temporary directory: another user could create it
/// first (or a link by that name), and see or change what FreeRDP keeps there. The
/// name is random and the directory is created here, with mode 0700, failing rather
/// than reusing anything that's already there (`mkdtemp`).
pub struct PrivateDir(PathBuf);

impl PrivateDir {
    pub fn new(prefix: &str) -> io::Result<Self> {
        use std::hash::{BuildHasher, RandomState};
        let base = std::env::temp_dir();
        let random = RandomState::new();
        for attempt in 0u32..100 {
            let n = random.hash_one((std::process::id(), std::time::SystemTime::now(), attempt));
            let path = base.join(format!("{prefix}-{n:016x}"));
            // Not recursive: an existing directory or link is an error, never reused.
            // (On Windows the temporary directory is the user's own.)
            #[cfg(unix)]
            let builder = {
                use std::os::unix::fs::DirBuilderExt;
                let mut b = std::fs::DirBuilder::new();
                b.mode(0o700);
                b
            };
            #[cfg(not(unix))]
            let builder = std::fs::DirBuilder::new();
            match builder.create(&path) {
                Ok(()) => return Ok(Self(path)),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        }
        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "no free name for a temporary directory",
        ))
    }

    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for PrivateDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// The engine in a helper process (`--helper`, ADR 0009): the one `TRANSOM_ENGINE_HELPER`
/// names, else `transom-engine` in this target directory (`cargo build -p
/// transom-engine`).
#[cfg(unix)]
#[allow(dead_code)] // not every example takes --helper
pub fn helper_engine(config_dir: &Path) -> transom_view_ipc::HelperEngine {
    let engine = transom_view_ipc::HelperEngine::new(config_dir);
    if let Some(helper) = std::env::var_os("TRANSOM_ENGINE_HELPER").filter(|p| !p.is_empty()) {
        return engine.with_helper(helper);
    }
    // target/<profile>/examples/<example> → target/<profile>/transom-engine
    let exe = std::env::current_exe().ok();
    match exe.as_deref().and_then(Path::parent).and_then(Path::parent) {
        Some(dir) => engine.with_helper(dir.join(transom_view_ipc::HELPER_NAME)),
        None => engine,
    }
}
