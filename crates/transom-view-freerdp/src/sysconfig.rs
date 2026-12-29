// SPDX-License-Identifier: Apache-2.0
//! FreeRDP's and WinPR's system configuration folders.
//!
//! FreeRDP and WinPR read machine-wide settings from a system configuration folder,
//! without checking who wrote them: JSON files (`certificates.json` can accept every
//! server certificate before Transom's own check runs, `settings-defaults-client.json`
//! can set any FreeRDP setting, `freerdp-client-aad.json` names a program to run),
//! WinPR's `SAM` (password hashes) and, outside Windows, its registry (`HKLM.reg`).
//! That folder isn't always one only administrators can write to. On Windows it is
//! under `C:\ProgramData`, where every account can create folders, and files in the
//! folders an administrator makes there (they inherit ProgramData's permissions). On
//! macOS it is inside Homebrew's prefix, which belongs to whoever installed Homebrew.
//!
//! So Transom gives FreeRDP folders of its own, `<system config>/Transom/FreeRDP` and
//! its `WinPR` subfolder (another FreeRDP client's machine settings don't apply to
//! Transom, and the Windows installer can lock the folder down), and refuses to
//! connect while another account could have written to them: before each connection,
//! and again as each attempt starts (redirections included, and with FreeRDP 3.27 or
//! later, FreeRDP's own retries), since each reads them again.
//!
//! Each folder is walked as the system resolves its path, from the top: every folder
//! on the way, every link, and the way to what that points to, then each entry in the
//! folder the same way. A missing folder is fine once what exists of the way to it is,
//! and the folder it would be in lets no other account create things: otherwise
//! another account could create it just after the check. The system configuration
//! folder itself (`/etc`, `C:\ProgramData`) and those above it count only if the
//! folder exists: whether other accounts may create folders there, as every account
//! may in `C:\ProgramData`, is the platform's (docs/security.md).
//!
//! WinPR also reads `KeyboardMapping.json` from a data folder compiled in (MSYS2's:
//! `\clang64\share\WinPR`, on the current drive), but only through
//! `freerdp_keyboard_init`, which FreeRDP's own clients call and Transom doesn't; its
//! time zone tables, from the same folder, only outside Windows and only when built to.
//! Nothing there is checked.

use std::collections::BTreeSet;
use std::ffi::{CStr, OsString, c_char};
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::Once;

use crate::ffi;

const TRUE: ffi::BOOL = 1;
/// `KNOWN_PATH_SYSTEM_CONFIG_HOME` (`winpr/path.h`), which older headers lack.
const SYSTEM_CONFIG_HOME: ffi::eKnownPathTypes = 7;
/// The most links one walk follows (Linux's own limit), so that a loop ends.
const MAX_LINKS: u32 = 40;

/// The files FreeRDP 3.34 and WinPR read from these folders. Everything in a folder is
/// checked; these are also checked by name, in case the folder can't be listed.
const KNOWN_FILES: &[&str] = &[
    // FreeRDP
    "aad-clouds.json",
    "certificates.json",
    "credssp.json",
    "ffmpeg.json",
    "freerdp-client-aad.json",
    "remotefx.json",
    "settings-defaults-client.json",
    // WinPR
    "HKLM.reg",
    "SAM",
    "negotiate.json",
    "ntlm.json",
];

/// What is wrong with a path.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Problem {
    /// It belongs to an account other than an administrator's or the current user's.
    Owner(String),
    /// Another account can change it (for a folder: what is in it).
    Writable(String),
    /// Its owner or permissions couldn't be read.
    Unreadable(String),
}

/// A path and what is wrong with it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Finding {
    path: PathBuf,
    problem: Problem,
}

/// How a path is used, which decides what others may do to it.
#[cfg_attr(not(windows), allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Role {
    /// A configuration folder, something in one, or a link: nobody else may change it.
    Config,
    /// A folder on the way to one: nobody else may replace what is in it.
    Ancestor,
}

/// One existing path, as the platform's check sees it.
#[derive(Debug, Clone, Default)]
struct Inspected {
    /// What a symbolic link or junction points to, as it says it.
    link: Option<PathBuf>,
    /// What is wrong with it as configuration, a link or where a walk ends
    /// ([`Role::Config`]).
    problem: Option<Problem>,
    /// What is wrong with it as a folder on the way ([`Role::Ancestor`]).
    above: Option<Problem>,
}

/// The platform's check of one path: `Ok(None)` if it doesn't exist.
type Inspect<'a> = &'a dyn Fn(&Path) -> io::Result<Option<Inspected>>;

/// Check FreeRDP's and WinPR's system configuration folders. The error says which
/// path is wrong, what is wrong with it, and how to fix it.
pub(crate) fn check() -> Result<(), String> {
    let (base, dirs) = folders()?;
    let me = platform::Me::current();
    #[cfg(windows)]
    let contained = platform::in_app_container();
    #[cfg(not(windows))]
    let contained = false;
    let inspect = |path: &Path| match platform::inspect(path, &me) {
        // An AppContainer (the engine's helper on Windows, ADR 0010) may not read the
        // permissions of the system's own folders the configuration folder is in
        // (`C:\`, `C:\ProgramData`): taken as plain folders. The app checks them before
        // it starts the helper (`crate::check_system_config`).
        Err(e)
            if contained
                && e.kind() == io::ErrorKind::PermissionDenied
                && base.as_deref().is_some_and(|b| b.starts_with(path)) =>
        {
            Ok(Some(Inspected::default()))
        }
        r => r,
    };
    for dir in &dirs {
        check_folder(dir, base.as_deref(), &inspect)
            .map_err(|f| message(dir, base.as_deref(), &f))?;
    }
    tracing::debug!(?dirs, "FreeRDP system configuration checked");
    Ok(())
}

/// Point FreeRDP and WinPR at Transom's own folders: `<system config>/Transom/FreeRDP`
/// and `…/Transom/FreeRDP/WinPR` (and the same under the user's configuration folder,
/// which Transom doesn't use: it sets `FreeRDP_ConfigPath` itself). Once per process,
/// before FreeRDP creates any settings: the first `connect` calls this before it
/// starts its engine thread.
fn use_own_folders() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        #[cfg(transom_app_details)]
        {
            // SAFETY: NUL-terminated strings, which FreeRDP copies. FreeRDP keeps the
            // details in globals without a lock; this runs once, before any engine
            // thread exists (the first `connect`, ahead of its thread), so nothing
            // reads them meanwhile.
            let ok = unsafe {
                ffi::freerdp_setApplicationDetails(c"Transom".as_ptr(), c"FreeRDP".as_ptr(), -1)
            } != 0;
            if !ok {
                tracing::warn!("FreeRDP refused Transom's folders; using its shared ones");
            }
        }
        #[cfg(not(transom_app_details))]
        tracing::warn!("FreeRDP is older than 3.23: using its shared configuration folders");
    });
}

/// The folders FreeRDP and WinPR read machine-wide settings from, once they are
/// Transom's (`use_own_folders`), whether or not they exist; empty if WinPR doesn't
/// say. For a sandbox that must let the engine read them: on macOS they are in
/// Homebrew's prefix (WinPR's compiled-in `etc`), which no sandbox rule covers.
pub fn system_folders() -> Vec<PathBuf> {
    folders().map(|(_, dirs)| dirs).unwrap_or_default()
}

/// The system configuration folder (`/etc`, `C:\ProgramData`), if WinPR knows it.
fn system_base() -> Option<PathBuf> {
    // SAFETY: GetKnownPath takes a path ID and returns a NUL-terminated string allocated
    // with malloc, or null, which `owned_path` frees. It doesn't read the application
    // details `use_own_folders` sets.
    unsafe { owned_path(ffi::GetKnownPath(SYSTEM_CONFIG_HOME)) }
}

/// The system configuration folder ([`system_base`]) and the folders FreeRDP and WinPR
/// read, as they report them, once they are Transom's ([`use_own_folders`]).
fn folders() -> Result<(Option<PathBuf>, Vec<PathBuf>), String> {
    use_own_folders();
    let base = system_base();
    // SAFETY: both take a NUL-terminated file name ("": the folder itself) and return a
    // NUL-terminated string allocated with malloc, or null, which `owned_path` frees.
    // They read the application details, which `use_own_folders` has set by now.
    let found = unsafe {
        [
            (
                "FreeRDP",
                owned_path(ffi::freerdp_GetConfigFilePath(TRUE, c"".as_ptr())),
            ),
            (
                "WinPR",
                owned_path(ffi::winpr_GetConfigFilePath(TRUE, c"".as_ptr())),
            ),
        ]
    };
    if base.is_none() {
        tracing::warn!("WinPR doesn't know the system configuration folder: checking above it");
    }
    let mut dirs = Vec::new();
    for (library, dir) in found {
        let dir = dir.ok_or_else(|| {
            format!(
                "{library} didn't say where its system configuration is, so Transom can't check it"
            )
        })?;
        if !dirs.contains(&dir) {
            dirs.push(dir);
        }
    }
    Ok((base, dirs))
}

/// # Safety
/// `p` must be null or a NUL-terminated string allocated with `malloc`, which this
/// frees.
unsafe fn owned_path(p: *mut c_char) -> Option<PathBuf> {
    if p.is_null() {
        return None;
    }
    // SAFETY: per the contract.
    let bytes = unsafe { CStr::from_ptr(p) }.to_bytes().to_vec();
    // SAFETY: per the contract; nothing else holds `p`.
    unsafe { libc::free(p.cast()) };
    (!bytes.is_empty()).then(|| path_from_bytes(bytes))
}

#[cfg(unix)]
fn path_from_bytes(bytes: Vec<u8>) -> PathBuf {
    use std::os::unix::ffi::OsStringExt;
    OsString::from_vec(bytes).into()
}

/// WinPR's paths are UTF-8 on Windows (converted from the system's UTF-16).
#[cfg(windows)]
fn path_from_bytes(bytes: Vec<u8>) -> PathBuf {
    String::from_utf8_lossy(&bytes).into_owned().into()
}

/// Check configuration folder `dir`, in system configuration folder `base` (see the
/// module's documentation).
fn check_folder(dir: &Path, base: Option<&Path>, inspect: Inspect) -> Result<(), Finding> {
    if !dir.is_absolute() {
        return Err(Finding {
            path: dir.to_owned(),
            problem: Problem::Unreadable("not a full path".into()),
        });
    }
    let lenient = base
        .filter(|base| dir.starts_with(base))
        .map_or(0, |base| base.components().count());
    let Some(real) = walk(Path::new(""), dir, lenient, inspect)? else {
        return Ok(());
    };
    let mut names: BTreeSet<OsString> = KNOWN_FILES.iter().map(OsString::from).collect();
    match std::fs::read_dir(&real) {
        Ok(entries) => {
            for entry in entries {
                names.insert(entry.map_err(|e| unreadable(&real, &e))?.file_name());
            }
        }
        // Transom can't list it, and neither can FreeRDP, which runs as the same
        // account: it opens the files it knows, by name.
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {}
        // Not a folder: FreeRDP finds nothing in it.
        Err(e) if missing(&e) => return Ok(()),
        Err(e) => return Err(unreadable(&real, &e)),
    }
    for name in names {
        walk(&real, Path::new(&name), 0, inspect)?;
    }
    Ok(())
}

/// One step of a walk.
#[derive(Debug)]
enum Step {
    /// Start again from the top (`/`, `C:\`).
    Top(PathBuf),
    Name(OsString),
    /// `..`
    Up,
}

/// Walk `path` as the system resolves it, from `at` (a folder already checked as where
/// a walk ends, or nothing when `path` starts at the top), checking each part: each
/// folder on the way, each link and from there what it points to, and where the path
/// ends. Returns where it ends, or `None` if a part doesn't exist and no other account
/// could create it (those before it were checked). A problem with one of the first
/// `lenient` parts of `path`, or on the way through a link among them, only counts if
/// all of the path exists; nor does it matter who may create things in them.
fn walk(
    at: &Path,
    path: &Path,
    lenient: usize,
    inspect: Inspect,
) -> Result<Option<PathBuf>, Finding> {
    let mut at = at.to_owned();
    let mut todo = steps(path, &|i| i < lenient).ok_or_else(|| cant_follow(path))?;
    let mut later = None;
    let mut links = 0;
    // Whether `at` was checked as where the walk ends rather than as a folder on it.
    let mut end_checked = false;
    // What is wrong with `at` as configuration, if known (a folder to create in), and
    // whether it is lenient.
    let mut at_problem = (!at.as_os_str().is_empty()).then_some(None);
    let mut at_lenient = false;
    while let Some((step, lenient)) = todo.pop() {
        let part = match step {
            Step::Up => {
                at.pop();
                at_problem = None;
                at_lenient = lenient;
                end_checked = false;
                continue;
            }
            Step::Top(top) => {
                // Nothing holds the top, so nothing to create it in.
                at = PathBuf::new();
                at_problem = None;
                top
            }
            Step::Name(name) => at.join(name),
        };
        let found = match inspect(&part) {
            Ok(Some(found)) => found,
            Ok(None) => return missing_in(&at, at_problem, at_lenient, inspect),
            Err(e) if missing(&e) => return missing_in(&at, at_problem, at_lenient, inspect),
            // Taken as a plain folder: if all of the path exists, this is refused.
            Err(e) if lenient => {
                later.get_or_insert(unreadable(&part, &e));
                Inspected::default()
            }
            Err(e) => return Err(unreadable(&part, &e)),
        };
        let end = todo.is_empty();
        let problem = if end || found.link.is_some() {
            found.problem.clone()
        } else {
            found.above
        };
        if let Some(problem) = problem {
            let finding = Finding {
                path: part.clone(),
                problem,
            };
            if !lenient {
                return Err(finding);
            }
            later.get_or_insert(finding);
        }
        match found.link {
            Some(target) => {
                links += 1;
                if links > MAX_LINKS {
                    return Err(Finding {
                        path: part,
                        problem: Problem::Unreadable("too many links".into()),
                    });
                }
                // A relative target goes on from the link's folder, `at`.
                todo.extend(steps(&target, &|_| lenient).ok_or_else(|| cant_follow(&part))?);
                end_checked = false;
            }
            None => {
                at = part;
                at_problem = Some(found.problem);
                at_lenient = lenient;
                end_checked = end;
            }
        }
    }
    if !end_checked {
        // Reached through `..` or a link to `.`: so far checked as a folder on the way.
        if let Some(problem) = look(&at, inspect)?.and_then(|found| found.problem) {
            return Err(Finding { path: at, problem });
        }
    }
    later.map_or(Ok(Some(at)), Err)
}

/// A part doesn't exist in folder `at`: fine, unless another account could create it
/// there (`problem`: what is wrong with `at` as configuration, if known). A lenient
/// folder is let off, as the system configuration folder is: every account may create
/// folders in `C:\ProgramData`.
fn missing_in(
    at: &Path,
    problem: Option<Option<Problem>>,
    lenient: bool,
    inspect: Inspect,
) -> Result<Option<PathBuf>, Finding> {
    if lenient || at.as_os_str().is_empty() {
        return Ok(None);
    }
    let problem = match problem {
        Some(problem) => problem,
        None => look(at, inspect)?.and_then(|found| found.problem),
    };
    match problem {
        Some(problem) => Err(Finding {
            path: at.to_owned(),
            problem,
        }),
        None => Ok(None),
    }
}

/// `path` as the steps of a walk, the last first (a stack), each with `lenient(i)` for
/// the index of its part. `None` for a Windows path relative to a drive (`C:x`, `\x`),
/// which isn't followed.
fn steps(path: &Path, lenient: &dyn Fn(usize) -> bool) -> Option<Vec<(Step, bool)>> {
    let mut top = PathBuf::new();
    let mut top_end = 0;
    let mut out = Vec::new();
    for (i, part) in path.components().enumerate() {
        match part {
            Component::Prefix(_) | Component::RootDir => {
                top.push(part);
                top_end = i;
            }
            Component::CurDir => {}
            Component::ParentDir => out.push((Step::Up, lenient(i))),
            Component::Normal(name) => out.push((Step::Name(name.to_owned()), lenient(i))),
        }
    }
    if !top.as_os_str().is_empty() {
        if !top.is_absolute() {
            return None;
        }
        out.insert(0, (Step::Top(top), lenient(top_end)));
    }
    out.reverse();
    Some(out)
}

/// One path: `Ok(None)` if it doesn't exist, an error if it can't be checked.
fn look(path: &Path, inspect: Inspect) -> Result<Option<Inspected>, Finding> {
    match inspect(path) {
        Ok(found) => Ok(found),
        Err(e) if missing(&e) => Ok(None),
        Err(e) => Err(unreadable(path, &e)),
    }
}

fn missing(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
    )
}

fn unreadable(path: &Path, e: &io::Error) -> Finding {
    Finding {
        path: path.to_owned(),
        problem: Problem::Unreadable(e.to_string()),
    }
}

fn cant_follow(link: &Path) -> Finding {
    Finding {
        path: link.to_owned(),
        problem: Problem::Unreadable("it points relative to a drive".into()),
    }
}

/// The error for a finding in configuration folder `dir`, in system configuration
/// folder `base`.
fn message(dir: &Path, base: Option<&Path>, f: &Finding) -> String {
    let (folder, path) = (shown(dir), shown(&f.path));
    let (what, fix) = match &f.problem {
        Problem::Owner(who) => (format!("{path} belongs to {who}"), platform::FIX),
        Problem::Writable(who) => (format!("{path} can be changed by {who}"), platform::FIX),
        Problem::Unreadable(e) => (
            format!("{path} couldn't be checked ({e})"),
            "make sure Transom can check it",
        ),
    };
    // A folder on the way to `dir`: never suggest deleting a system one (`C:\`, `/etc`).
    let above = f.path != dir && dir.starts_with(&f.path);
    let advice = if above && base.is_none_or(|base| base.starts_with(&f.path)) {
        format!("{} ({path}).", capitalized(fix))
    } else {
        let delete = if above { &path } else { &folder };
        format!("Delete {delete} if nothing should be configured there; otherwise {fix} ({path}).")
    };
    format!(
        "Another account on this computer could change FreeRDP's system configuration in \
         {folder}: {what}. Such a change could make FreeRDP accept any server's \
         certificate, for one. {advice}"
    )
}

fn capitalized(s: &str) -> String {
    let mut chars = s.chars();
    chars
        .next()
        .map_or_else(String::new, |c| c.to_uppercase().chain(chars).collect())
}

/// A path as people write it: without the `\\?\` prefix of Windows' resolved paths.
fn shown(path: &Path) -> String {
    let s = path.display().to_string();
    if cfg!(windows) {
        if let Some(unc) = s.strip_prefix(r"\\?\UNC\") {
            return format!(r"\\{unc}");
        }
        if let Some(local) = s.strip_prefix(r"\\?\") {
            return local.to_owned();
        }
    }
    s
}

/// Unix: the owner must be root or the current user, and neither its group nor others
/// may write to it. A sticky folder such as `/tmp` doesn't count as safe: anyone can
/// create what FreeRDP would read in it.
#[cfg_attr(not(unix), allow(dead_code))]
fn unix_problem(uid: u32, mode: u32, link: bool, euid: u32) -> Option<Problem> {
    if uid != 0 && uid != euid {
        return Some(Problem::Owner(format!("user ID {uid}")));
    }
    if link {
        return None; // a symbolic link's own mode means nothing
    }
    match (mode & 0o020 != 0, mode & 0o002 != 0) {
        (false, false) => None,
        (true, false) => Some(Problem::Writable("its group".into())),
        (false, true) => Some(Problem::Writable("every user".into())),
        (true, true) => Some(Problem::Writable("its group and every user".into())),
    }
}

/// One entry of a Windows DACL, as [`windows_problem`] needs it.
#[cfg_attr(not(windows), allow(dead_code))]
#[derive(Debug, Clone, PartialEq, Eq)]
struct Ace {
    allow: bool,
    /// It applies only to what is created inside, not to the object itself.
    inherit_only: bool,
    mask: u32,
    /// As a string (`S-1-5-32-545`); `None` for an entry type that isn't read.
    sid: Option<String>,
}

/// Administrators, SYSTEM and TrustedInstaller.
#[cfg_attr(not(windows), allow(dead_code))]
const WINDOWS_ADMINS: &[&str] = &[
    "S-1-5-32-544",
    "S-1-5-18",
    "S-1-5-80-956008885-3418522649-1831038044-1853292631-2271478464",
];

/// Access rights that change a file or what a folder holds: write data or add a file
/// (`FILE_WRITE_DATA`), append or add a folder (`FILE_APPEND_DATA`), change its
/// attributes (`FILE_WRITE_ATTRIBUTES`, which may be enough to point a link elsewhere),
/// delete what is in it, delete it, change its permissions or owner, and the generic
/// write and all.
#[cfg_attr(not(windows), allow(dead_code))]
const WRITE_RIGHTS: u32 = 0x2 | 0x4 | 0x100 | REPLACE_RIGHTS | 0x4000_0000;
/// Access rights that let an account replace what is in a folder: delete what is in it
/// (`FILE_DELETE_CHILD`), delete or rename it (`DELETE`), change its permissions or
/// owner (`WRITE_DAC`, `WRITE_OWNER`), and the generic all. Creating folders is not
/// among them: every account may create folders in `C:\` and `C:\ProgramData`.
#[cfg_attr(not(windows), allow(dead_code))]
const REPLACE_RIGHTS: u32 = 0x40 | 0x1_0000 | 0x4_0000 | 0x8_0000 | 0x1000_0000;

/// Windows: the owner must be Administrators, SYSTEM, TrustedInstaller or the current
/// user, and no other account may have rights in the DACL that change the path
/// ([`WRITE_RIGHTS`]), or for a folder above one, replace what is in it
/// ([`REPLACE_RIGHTS`]). Deny entries are ignored, which can only refuse more.
#[cfg_attr(not(windows), allow(dead_code))]
fn windows_problem(
    owner: &str,
    dacl: Option<&[Ace]>,
    role: Role,
    me: Option<&str>,
) -> Option<Problem> {
    let trusted = |sid: &str| WINDOWS_ADMINS.contains(&sid) || me == Some(sid);
    if !trusted(owner) {
        return Some(Problem::Owner(windows_name(owner)));
    }
    let Some(aces) = dacl else {
        return Some(Problem::Writable(
            "everyone (it has no access control list)".into(),
        ));
    };
    let rights = match role {
        Role::Config => WRITE_RIGHTS,
        Role::Ancestor => REPLACE_RIGHTS,
    };
    for ace in aces {
        if !ace.allow || ace.inherit_only || ace.mask & rights == 0 {
            continue;
        }
        match ace.sid.as_deref() {
            // OWNER RIGHTS is the owner, checked above; CREATOR OWNER and CREATOR
            // GROUP stand for someone only once inherited.
            Some(sid) if trusted(sid) || matches!(sid, "S-1-3-4" | "S-1-3-0" | "S-1-3-1") => {}
            Some(sid) => return Some(Problem::Writable(windows_name(sid))),
            None => {
                return Some(Problem::Writable(
                    "an access control entry Transom can't read".into(),
                ));
            }
        }
    }
    None
}

#[cfg_attr(not(windows), allow(dead_code))]
fn windows_name(sid: &str) -> String {
    match sid {
        "S-1-1-0" => "Everyone".into(),
        "S-1-5-11" => "Authenticated Users".into(),
        "S-1-5-32-545" => "Users".into(),
        "S-1-5-32-546" => "Guests".into(),
        "S-1-5-4" => "INTERACTIVE (everyone signed in at the computer)".into(),
        _ => format!("the account or group {sid}"),
    }
}

#[cfg(unix)]
mod platform {
    use std::io;
    use std::os::unix::fs::MetadataExt;
    use std::path::Path;

    use super::{Inspected, missing, unix_problem};

    pub(super) const FIX: &str = "make it belong to root and writable only by its owner";

    /// The effective user ID.
    pub(super) struct Me(u32);

    impl Me {
        pub(super) fn current() -> Self {
            // SAFETY: geteuid has no preconditions and can't fail.
            Self(unsafe { libc::geteuid() })
        }
    }

    pub(super) fn inspect(path: &Path, me: &Me) -> io::Result<Option<Inspected>> {
        let meta = match std::fs::symlink_metadata(path) {
            Ok(meta) => meta,
            Err(e) if missing(&e) => return Ok(None),
            Err(e) => return Err(e),
        };
        let link = if meta.file_type().is_symlink() {
            Some(std::fs::read_link(path)?)
        } else {
            None
        };
        // Whoever may change a folder may also replace what is in it.
        let problem = unix_problem(meta.uid(), meta.mode(), link.is_some(), me.0);
        Ok(Some(Inspected {
            link,
            above: problem.clone(),
            problem,
        }))
    }
}

#[cfg(windows)]
mod platform {
    use std::ffi::c_void;
    use std::io;
    use std::os::windows::ffi::OsStrExt;
    use std::path::Path;
    use std::ptr;

    use windows_sys::Win32::Foundation::{
        CloseHandle, ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND, HANDLE, INVALID_HANDLE_VALUE,
        LocalFree,
    };
    use windows_sys::Win32::Security::Authorization::{
        ConvertSidToStringSidW, GetSecurityInfo, SE_FILE_OBJECT,
    };
    use windows_sys::Win32::Security::{
        ACCESS_ALLOWED_ACE, ACE_HEADER, ACL, DACL_SECURITY_INFORMATION, GetAce,
        GetTokenInformation, INHERIT_ONLY_ACE, OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR,
        PSID, TOKEN_QUERY, TOKEN_USER, TokenIsAppContainer, TokenUser,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_ATTRIBUTE_REPARSE_POINT, FILE_ATTRIBUTE_TAG_INFO,
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_DELETE,
        FILE_SHARE_READ, FILE_SHARE_WRITE, FileAttributeTagInfo, GetFileInformationByHandleEx,
        OPEN_EXISTING, READ_CONTROL,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    use super::{Ace, Inspected, Role, windows_problem};

    pub(super) const FIX: &str =
        "have an administrator take ownership of it and let only administrators change it";

    // ACE types (winnt.h).
    const ACCESS_ALLOWED_ACE_TYPE: u8 = 0x0;
    const ACCESS_DENIED_ACE_TYPE: u8 = 0x1;
    const ACCESS_DENIED_OBJECT_ACE_TYPE: u8 = 0x6;
    const ACCESS_ALLOWED_CALLBACK_ACE_TYPE: u8 = 0x9;
    const ACCESS_DENIED_CALLBACK_ACE_TYPE: u8 = 0xA;
    const ACCESS_DENIED_CALLBACK_OBJECT_ACE_TYPE: u8 = 0xC;
    /// The reparse tags of links (symbolic links, junctions): `IsReparseTagNameSurrogate`.
    const NAME_SURROGATE: u32 = 0x2000_0000;

    /// The current user's SID, if it could be read (if not, only administrators count
    /// as safe owners).
    pub(super) struct Me(pub(super) Option<String>);

    impl Me {
        pub(super) fn current() -> Self {
            match current_user() {
                Ok(sid) => Self(Some(sid)),
                Err(e) => {
                    tracing::warn!(%e, "couldn't read the current account's SID");
                    Self(None)
                }
            }
        }
    }

    /// A handle this owns.
    struct Handle(HANDLE);

    impl Drop for Handle {
        fn drop(&mut self) {
            // SAFETY: an open handle that nothing else closes.
            unsafe { CloseHandle(self.0) };
        }
    }

    /// Memory the system allocated for this with `LocalAlloc`.
    struct Local(*mut c_void);

    impl Drop for Local {
        fn drop(&mut self) {
            // SAFETY: allocated by GetSecurityInfo or ConvertSidToStringSidW, which
            // document LocalFree, and freed only here.
            unsafe { LocalFree(self.0) };
        }
    }

    pub(super) fn inspect(path: &Path, me: &Me) -> io::Result<Option<Inspected>> {
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
        // SAFETY: `wide` is a NUL-terminated path that outlives the call, with no
        // security attributes or template. READ_CONTROL reads the owner and the DACL,
        // nothing else; FILE_FLAG_BACKUP_SEMANTICS opens folders too, and
        // FILE_FLAG_OPEN_REPARSE_POINT a link itself rather than what it points to.
        let handle = unsafe {
            CreateFileW(
                wide.as_ptr(),
                READ_CONTROL,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
                ptr::null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            let e = io::Error::last_os_error();
            return match e.raw_os_error().map(|code| code as u32) {
                Some(ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND) => Ok(None),
                _ => Err(e),
            };
        }
        let handle = Handle(handle);
        let mut info = FILE_ATTRIBUTE_TAG_INFO::default();
        // SAFETY: an open handle, and a buffer of the size given, of the type
        // FileAttributeTagInfo fills.
        let ok = unsafe {
            GetFileInformationByHandleEx(
                handle.0,
                FileAttributeTagInfo,
                (&raw mut info).cast(),
                size_of::<FILE_ATTRIBUTE_TAG_INFO>() as u32,
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        // A link leads elsewhere; other reparse points (a OneDrive placeholder, say)
        // are opened as themselves. std reads symbolic links and junctions, and fails
        // on any other kind of link, which is then refused as unreadable.
        let link = if info.FileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
            && info.ReparseTag & NAME_SURROGATE != 0
        {
            Some(std::fs::read_link(path)?)
        } else {
            None
        };
        let mut owner: PSID = ptr::null_mut();
        let mut dacl: *mut ACL = ptr::null_mut();
        let mut sd: PSECURITY_DESCRIPTOR = ptr::null_mut();
        // SAFETY: a handle opened with READ_CONTROL, and valid out-pointers for the
        // owner, the DACL and the descriptor (none for the group and SACL). On success
        // `owner` and `dacl` point into `sd`, which `Local` frees.
        let err = unsafe {
            GetSecurityInfo(
                handle.0,
                SE_FILE_OBJECT,
                OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
                &mut owner,
                ptr::null_mut(),
                &mut dacl,
                ptr::null_mut(),
                &mut sd,
            )
        };
        if err != 0 {
            return Err(io::Error::from_raw_os_error(err as i32));
        }
        let _sd = Local(sd);
        // SAFETY: `owner` is the descriptor's owner SID and `dacl` its DACL (null when
        // it has none), both inside `_sd`, which lives until the end of the function.
        let (owner, aces) = unsafe {
            let aces = if dacl.is_null() {
                None
            } else {
                Some(read_aces(dacl)?)
            };
            (sid_string(owner)?, aces)
        };
        let me = me.0.as_deref();
        Ok(Some(Inspected {
            link,
            problem: windows_problem(&owner, aces.as_deref(), Role::Config, me),
            above: windows_problem(&owner, aces.as_deref(), Role::Ancestor, me),
        }))
    }

    /// # Safety
    /// `dacl` must point at a valid ACL.
    unsafe fn read_aces(dacl: *const ACL) -> io::Result<Vec<Ace>> {
        // SAFETY: per the contract.
        let count = unsafe { (*dacl).AceCount };
        let mut aces = Vec::with_capacity(count.into());
        for i in 0..u32::from(count) {
            let mut ace: *mut c_void = ptr::null_mut();
            // SAFETY: a valid ACL (the contract) and an index below its ACE count.
            if unsafe { GetAce(dacl, i, &mut ace) } == 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: GetAce points `ace` at an ACE inside the ACL, which starts with
            // its header.
            let header = unsafe { ace.cast::<ACE_HEADER>().read_unaligned() };
            if header.AceSize < 8 {
                // Too short to hold an access mask: refuse rather than guess.
                aces.push(Ace {
                    allow: true,
                    inherit_only: false,
                    mask: u32::MAX,
                    sid: None,
                });
                continue;
            }
            // SAFETY: every ACE type has its access mask right after the 4-byte header,
            // and this one is at least 8 bytes long.
            let mask = unsafe { ace.cast::<u8>().add(4).cast::<u32>().read_unaligned() };
            let allow = !matches!(
                header.AceType,
                ACCESS_DENIED_ACE_TYPE
                    | ACCESS_DENIED_OBJECT_ACE_TYPE
                    | ACCESS_DENIED_CALLBACK_ACE_TYPE
                    | ACCESS_DENIED_CALLBACK_OBJECT_ACE_TYPE
            );
            let sid = match header.AceType {
                ACCESS_ALLOWED_ACE_TYPE | ACCESS_ALLOWED_CALLBACK_ACE_TYPE => {
                    let offset = std::mem::offset_of!(ACCESS_ALLOWED_ACE, SidStart);
                    // SAFETY: these two types are laid out as ACCESS_ALLOWED_ACE: the
                    // header, the mask, then the SID, which the system validated.
                    Some(unsafe { sid_string(ace.cast::<u8>().add(offset).cast())? })
                }
                // Object entries (their SID follows GUIDs) and anything newer: not read,
                // so an allow entry of these kinds counts as another account's.
                _ => None,
            };
            aces.push(Ace {
                allow,
                inherit_only: u32::from(header.AceFlags) & INHERIT_ONLY_ACE != 0,
                mask,
                sid,
            });
        }
        Ok(aces)
    }

    /// # Safety
    /// `sid` must point at a valid SID.
    unsafe fn sid_string(sid: PSID) -> io::Result<String> {
        let mut s: *mut u16 = ptr::null_mut();
        // SAFETY: a valid SID (the contract) and out-pointer; on success `s` is a
        // NUL-terminated string to free with LocalFree.
        if unsafe { ConvertSidToStringSidW(sid, &mut s) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let _free = Local(s.cast());
        let mut len = 0;
        // SAFETY: `s` is NUL-terminated, so the scan stops inside it.
        while unsafe { *s.add(len) } != 0 {
            len += 1;
        }
        // SAFETY: `len` UTF-16 units precede the terminator.
        let units = unsafe { std::slice::from_raw_parts(s, len) };
        Ok(String::from_utf16_lossy(units))
    }

    /// Whether this process runs in an AppContainer (the engine's helper, ADR 0010).
    /// If that can't be read, no: then nothing is let off.
    pub(super) fn in_app_container() -> bool {
        static CONTAINED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *CONTAINED.get_or_init(|| {
            let mut token: HANDLE = ptr::null_mut();
            // SAFETY: GetCurrentProcess returns a pseudo-handle that needs no closing;
            // `token` is a valid out-pointer.
            if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
                return false;
            }
            let token = Handle(token);
            let (mut value, mut len) = (0u32, 0u32);
            // SAFETY: TokenIsAppContainer is a DWORD, and `value` has room for one.
            let ok = unsafe {
                GetTokenInformation(
                    token.0,
                    TokenIsAppContainer,
                    (&raw mut value).cast(),
                    size_of::<u32>() as u32,
                    &mut len,
                )
            };
            ok != 0 && value != 0
        })
    }

    fn current_user() -> io::Result<String> {
        let mut token: HANDLE = ptr::null_mut();
        // SAFETY: GetCurrentProcess returns a pseudo-handle that needs no closing;
        // `token` is a valid out-pointer.
        if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let token = Handle(token);
        let mut len = 0u32;
        // SAFETY: asks only for the size: no buffer, length 0.
        unsafe { GetTokenInformation(token.0, TokenUser, ptr::null_mut(), 0, &mut len) };
        if len == 0 {
            return Err(io::Error::last_os_error());
        }
        // u64s, because TOKEN_USER holds a pointer.
        let mut buf = vec![0u64; (len as usize).div_ceil(8)];
        // SAFETY: `buf` has room for `len` bytes and pointer alignment.
        let ok = unsafe {
            GetTokenInformation(token.0, TokenUser, buf.as_mut_ptr().cast(), len, &mut len)
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `buf` now starts with a TOKEN_USER whose SID points into `buf`.
        unsafe { sid_string(buf.as_ptr().cast::<TOKEN_USER>().read().User.Sid) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ace(sid: &str, mask: u32) -> Ace {
        Ace {
            allow: true,
            inherit_only: false,
            mask,
            sid: Some(sid.into()),
        }
    }

    const ME: &str = "S-1-5-21-1-2-3-1001";
    const SYSTEM: &str = "S-1-5-18";
    const ADMINS: &str = "S-1-5-32-544";
    const USERS: &str = "S-1-5-32-545";
    const FULL: u32 = 0x1F_01FF;
    const READ_EXECUTE: u32 = 0x12_00A9;
    /// FILE_ADD_FILE | FILE_ADD_SUBDIRECTORY | FILE_WRITE_EA | FILE_WRITE_ATTRIBUTES:
    /// what ProgramData lets Users do in it and in the folders made there.
    const CREATE: u32 = 0x2 | 0x4 | 0x10 | 0x100;

    #[test]
    fn unix_owner_must_be_root_or_me() {
        assert_eq!(unix_problem(0, 0o40755, false, 1000), None);
        assert_eq!(unix_problem(1000, 0o40700, false, 1000), None);
        assert_eq!(unix_problem(0, 0o100644, false, 1000), None);
        assert_eq!(
            unix_problem(1001, 0o100644, false, 1000),
            Some(Problem::Owner("user ID 1001".into()))
        );
        // A link can only be replaced by whoever can write to its folder, but one
        // another account owns is still refused.
        assert_eq!(unix_problem(0, 0o120777, true, 1000), None);
        assert_eq!(
            unix_problem(1001, 0o120777, true, 1000),
            Some(Problem::Owner("user ID 1001".into()))
        );
    }

    #[test]
    fn unix_nobody_else_may_write() {
        assert_eq!(
            unix_problem(0, 0o40775, false, 1000),
            Some(Problem::Writable("its group".into()))
        );
        assert_eq!(
            unix_problem(1000, 0o100646, false, 1000),
            Some(Problem::Writable("every user".into()))
        );
        // The sticky bit (/tmp) doesn't make a folder safe.
        assert_eq!(
            unix_problem(0, 0o41777, false, 1000),
            Some(Problem::Writable("its group and every user".into()))
        );
    }

    #[test]
    fn windows_locked_folder_is_fine() {
        // What the installer sets: Administrators own it, and only they and SYSTEM
        // may change it.
        let locked = [
            ace(SYSTEM, FULL),
            ace(ADMINS, FULL),
            ace(USERS, READ_EXECUTE),
        ];
        for owner in [ADMINS, SYSTEM, ME] {
            assert_eq!(
                windows_problem(owner, Some(&locked), Role::Config, Some(ME)),
                None
            );
        }
        // The current user may have full control, as in their own profile.
        let mine = [ace(ME, FULL), ace(SYSTEM, FULL)];
        assert_eq!(
            windows_problem(ME, Some(&mine), Role::Config, Some(ME)),
            None
        );
    }

    #[test]
    fn windows_owner_must_be_an_administrator_or_me() {
        let locked = [ace(SYSTEM, FULL), ace(ADMINS, FULL)];
        assert_eq!(
            windows_problem("S-1-5-21-1-2-3-1002", Some(&locked), Role::Config, Some(ME)),
            Some(Problem::Owner(
                "the account or group S-1-5-21-1-2-3-1002".into()
            ))
        );
        // Without the current user's SID, only administrators count.
        assert!(windows_problem(ME, Some(&locked), Role::Config, None).is_some());
        // Users owning a folder above is as bad.
        assert!(windows_problem(USERS, Some(&locked), Role::Ancestor, Some(ME)).is_some());
    }

    #[test]
    fn windows_folder_made_in_programdata_is_refused() {
        // A folder an administrator makes in ProgramData inherits this.
        let inherited = [
            ace(SYSTEM, FULL),
            ace(ADMINS, FULL),
            Ace {
                inherit_only: true,
                ..ace("S-1-3-0", FULL)
            },
            ace(USERS, READ_EXECUTE),
            ace(USERS, CREATE),
        ];
        assert_eq!(
            windows_problem(ADMINS, Some(&inherited), Role::Config, Some(ME)),
            Some(Problem::Writable("Users".into()))
        );
        // ProgramData itself, above the configuration folder: creating folders in it
        // doesn't replace one.
        assert_eq!(
            windows_problem(SYSTEM, Some(&inherited), Role::Ancestor, Some(ME)),
            None
        );
    }

    #[test]
    fn windows_rights_that_replace_a_folder_are_refused_above_one() {
        for mask in [0x40, 0x1_0000, 0x4_0000, 0x8_0000, 0x1000_0000] {
            let dacl = [ace(ADMINS, FULL), ace("S-1-1-0", mask)];
            assert_eq!(
                windows_problem(ADMINS, Some(&dacl), Role::Ancestor, Some(ME)),
                Some(Problem::Writable("Everyone".into())),
                "{mask:#x}"
            );
        }
        let generic_write = [ace("S-1-5-11", 0x4000_0000)];
        assert_eq!(
            windows_problem(ADMINS, Some(&generic_write), Role::Ancestor, Some(ME)),
            None
        );
        assert_eq!(
            windows_problem(ADMINS, Some(&generic_write), Role::Config, Some(ME)),
            Some(Problem::Writable("Authenticated Users".into()))
        );
    }

    #[test]
    fn windows_entries_that_do_not_apply_are_ignored() {
        let dacl = [
            // Applies only to what is created inside.
            Ace {
                inherit_only: true,
                ..ace(USERS, FULL)
            },
            // Denies, and can only take rights away.
            Ace {
                allow: false,
                ..ace(USERS, FULL)
            },
            // OWNER RIGHTS (the owner), and CREATOR OWNER outside inheritance.
            ace("S-1-3-4", FULL),
            ace("S-1-3-0", FULL),
            // Reading.
            ace("S-1-1-0", READ_EXECUTE),
        ];
        assert_eq!(
            windows_problem(ADMINS, Some(&dacl), Role::Config, Some(ME)),
            None
        );
    }

    #[test]
    fn windows_unknown_or_missing_entries_are_refused() {
        // No DACL at all grants everyone everything.
        assert!(windows_problem(ADMINS, None, Role::Config, Some(ME)).is_some());
        assert!(windows_problem(ADMINS, None, Role::Ancestor, Some(ME)).is_some());
        let unread = [Ace {
            sid: None,
            ..ace(USERS, 0x2)
        }];
        assert_eq!(
            windows_problem(ADMINS, Some(&unread), Role::Config, Some(ME)),
            Some(Problem::Writable(
                "an access control entry Transom can't read".into()
            ))
        );
    }

    #[test]
    fn message_names_the_path_the_problem_and_the_fix() {
        let base = Path::new("/etc");
        let dir = Path::new("/etc/Transom/FreeRDP");
        let message = |path: &Path| {
            let f = Finding {
                path: path.to_owned(),
                problem: Problem::Owner("user ID 1001".into()),
            };
            message(dir, Some(base), &f)
        };
        let file = dir.join("certificates.json");
        let m = message(&file);
        assert!(m.contains(&format!("{} belongs to user ID 1001", file.display())));
        assert!(m.contains("Delete /etc/Transom/FreeRDP if nothing should be configured"));
        assert!(m.contains(platform::FIX));
        // Transom's folder above it: that is what to delete.
        assert!(message(Path::new("/etc/Transom")).contains("Delete /etc/Transom if"));
        // A system folder: never deleted.
        let m = message(base);
        assert!(!m.contains("Delete"), "{m}");
        assert!(m.contains(&format!("{} (/etc).", capitalized(platform::FIX))));
    }

    #[cfg(windows)]
    #[test]
    fn paths_are_shown_without_the_verbatim_prefix() {
        let shown = |p: &str| shown(Path::new(p));
        assert_eq!(
            shown(r"\\?\C:\ProgramData\Transom"),
            r"C:\ProgramData\Transom"
        );
        assert_eq!(shown(r"\\?\UNC\server\share\x"), r"\\server\share\x");
        assert_eq!(shown(r"C:\ProgramData"), r"C:\ProgramData");
    }

    #[test]
    fn freerdp_and_winpr_use_transoms_folders() {
        let (base, dirs) = folders().unwrap();
        let base = base.expect("the system configuration folder");
        #[cfg(transom_app_details)]
        {
            assert_eq!(
                dirs,
                [
                    base.join("Transom").join("FreeRDP"),
                    base.join("Transom").join("FreeRDP").join("WinPR")
                ]
            );
        }
        #[cfg(not(transom_app_details))]
        assert!(dirs.iter().all(|dir| dir.starts_with(&base)), "{dirs:?}");
    }

    /// The folders above the configuration folders (`/etc`, `C:\ProgramData` and up)
    /// must pass on a stock system, or Transom would refuse to connect there once the
    /// folders exist. Not on macOS: Homebrew lets every administrator change what is in
    /// its Cellar folder (docs/security.md).
    #[cfg(not(target_os = "macos"))]
    #[test]
    fn the_system_folders_here_pass() {
        // Not through `folders`, which sets FreeRDP's application details.
        let base = system_base().expect("the system configuration folder");
        let me = platform::Me::current();
        for part in base.ancestors().filter(|p| !p.as_os_str().is_empty()) {
            let found = platform::inspect(part, &me).unwrap();
            if let Some(found) = found {
                assert_eq!(found.above, None, "{}", part.display());
            }
        }
    }

    /// A made-up file system for walks: what exists (folders, unless they are links)
    /// and what is wrong with each, as configuration and as a folder on the way.
    struct Fake {
        top: PathBuf,
        parts: Vec<(PathBuf, Inspected)>,
        seen: std::cell::RefCell<Vec<PathBuf>>,
    }

    impl Fake {
        fn new() -> Self {
            let top = std::env::temp_dir().ancestors().last().unwrap().to_owned();
            Self {
                parts: vec![(top.clone(), Inspected::default())],
                top,
                seen: Default::default(),
            }
        }

        fn path(&self, rel: &str) -> PathBuf {
            rel.split('/')
                .fold(self.top.clone(), |p, name| p.join(name))
        }

        /// How many parts `rel` has, from the top: `lenient` for a system folder there.
        fn depth(&self, rel: &str) -> usize {
            self.path(rel).components().count()
        }

        fn with(mut self, rel: &str, found: Inspected) -> Self {
            self.parts.push((self.path(rel), found));
            self
        }

        fn folder(self, rel: &str) -> Self {
            self.with(rel, Inspected::default())
        }

        /// Wrong both as configuration and as a folder on the way.
        fn open(self, rel: &str) -> Self {
            let wrong = Some(Problem::Writable("every user".into()));
            self.with(
                rel,
                Inspected {
                    problem: wrong.clone(),
                    above: wrong,
                    ..Inspected::default()
                },
            )
        }

        /// Wrong only as configuration, as `C:\ProgramData` is.
        fn creatable(self, rel: &str) -> Self {
            let problem = Some(Problem::Writable("Users".into()));
            self.with(
                rel,
                Inspected {
                    problem,
                    ..Inspected::default()
                },
            )
        }

        fn link(self, rel: &str, to: &str, problem: Option<Problem>) -> Self {
            let link = Some(PathBuf::from(to));
            self.with(
                rel,
                Inspected {
                    link,
                    problem,
                    above: None,
                },
            )
        }

        fn inspect(&self, path: &Path) -> io::Result<Option<Inspected>> {
            self.seen.borrow_mut().push(path.to_owned());
            Ok(self
                .parts
                .iter()
                .find(|(p, _)| p == path)
                .map(|(_, found)| found.clone()))
        }

        fn walk(&self, rel: &str, lenient: usize) -> Result<Option<PathBuf>, Finding> {
            walk(Path::new(""), &self.path(rel), lenient, &|p| {
                self.inspect(p)
            })
        }

        fn refused_at(&self, rel: &str, lenient: usize) -> PathBuf {
            self.walk(rel, lenient).unwrap_err().path
        }
    }

    #[test]
    fn walks_from_the_top_and_stops_at_what_is_missing() {
        let fs = Fake::new().folder("a").folder("a/b");
        assert_eq!(fs.walk("a/b", 0), Ok(Some(fs.path("a/b"))));
        assert_eq!(fs.walk("a/b/c/d", 0), Ok(None));
        let seen = fs.seen.into_inner();
        assert_eq!(seen.first(), Some(&fs.top));
        assert_eq!(seen.last(), Some(&fs.top.join("a").join("b").join("c")));
    }

    #[test]
    fn a_missing_folder_is_refused_where_another_account_could_create_it() {
        let fs = Fake::new().folder("etc").open("etc/Transom");
        assert_eq!(
            fs.refused_at("etc/Transom/FreeRDP", 0),
            fs.path("etc/Transom")
        );
        // Above Transom's folders, that only counts once the folder exists.
        let fs = Fake::new().open("etc").folder("etc/Transom");
        assert_eq!(fs.walk("etc/Transom/FreeRDP", fs.depth("etc")), Ok(None));
        let fs = fs.folder("etc/Transom/FreeRDP");
        assert_eq!(
            fs.refused_at("etc/Transom/FreeRDP", fs.depth("etc")),
            fs.path("etc")
        );
        // As in C:\ProgramData: creating a folder in a folder on the way is fine once
        // what is in it exists.
        let fs = Fake::new()
            .creatable("ProgramData")
            .folder("ProgramData/Transom");
        assert_eq!(fs.walk("ProgramData/Transom/FreeRDP", 0), Ok(None));
        assert_eq!(fs.refused_at("ProgramData", 0), fs.path("ProgramData"));
        // Where something is missing, only in the system configuration folder.
        let base = fs.depth("ProgramData");
        let fs = Fake::new().creatable("ProgramData");
        assert_eq!(fs.walk("ProgramData/Transom/FreeRDP", base), Ok(None));
        assert_eq!(
            fs.refused_at("ProgramData/Transom/FreeRDP", 0),
            fs.path("ProgramData")
        );
        // Nor where a link points to a drive that doesn't exist.
        #[cfg(windows)]
        {
            let fs = Fake::new()
                .creatable("etc")
                .link("etc/Transom", r"Z:\Transom", None);
            assert_eq!(fs.walk("etc/Transom/FreeRDP", 0), Ok(None));
        }
        // A Transom folder an administrator made there, which lets every account add.
        let fs = fs.creatable("ProgramData/Transom");
        assert_eq!(
            fs.refused_at("ProgramData/Transom/FreeRDP", base),
            fs.path("ProgramData/Transom")
        );
        let fs = fs.folder("ProgramData/Transom/FreeRDP");
        assert_eq!(
            fs.walk("ProgramData/Transom/FreeRDP", base),
            Ok(Some(fs.path("ProgramData/Transom/FreeRDP")))
        );
    }

    #[test]
    fn each_link_and_the_way_to_what_it_points_to_is_checked() {
        let top = Fake::new().top;
        let at = |rel: &str| rel.split('/').fold(top.clone(), |p, n| p.join(n));
        let to = |rel: &str| at(rel).display().to_string();
        // A link to a safe file through a second link in a folder anyone can write to.
        let fs = Fake::new()
            .folder("etc")
            .folder("etc/FreeRDP")
            .open("open")
            .folder("safe")
            .folder("safe/passwd")
            .link("etc/FreeRDP/certificates.json", &to("open/hop"), None)
            .link("open/hop", &to("safe/passwd"), None);
        assert_eq!(
            fs.refused_at("etc/FreeRDP/certificates.json", 0),
            at("open")
        );
        // A link someone else can point elsewhere, even as a folder on the way.
        let fs = Fake::new().folder("safe").link(
            "etc",
            &to("safe"),
            Some(Problem::Writable("Users".into())),
        );
        assert_eq!(fs.refused_at("etc/FreeRDP", 0), at("etc"));
        // A dangling link: the way to where it points must be safe too.
        let fs = Fake::new()
            .folder("etc")
            .open("open")
            .folder("safe")
            .link("etc/ntlm.json", &to("open/nothing"), None)
            .link("etc/SAM", &to("safe/nothing"), None);
        assert_eq!(fs.refused_at("etc/ntlm.json", 0), at("open"));
        assert_eq!(fs.walk("etc/SAM", 0), Ok(None));
        // Relative links, from the link's folder.
        let fs = Fake::new()
            .folder("etc")
            .folder("etc/real")
            .link("etc/FreeRDP", "real", None)
            .link("etc/up", "../etc/real", None);
        assert_eq!(fs.walk("etc/FreeRDP", 0), Ok(Some(at("etc/real"))));
        assert_eq!(fs.walk("etc/up", 0), Ok(Some(at("etc/real"))));
    }

    #[test]
    fn where_a_walk_ends_is_checked_as_configuration() {
        let fs = Fake::new()
            .creatable("ProgramData")
            .link("ProgramData/Transom", "..", None)
            .link("ProgramData/here", ".", None);
        assert_eq!(fs.refused_at("ProgramData/here", 0), fs.path("ProgramData"));
        assert_eq!(fs.walk("ProgramData/Transom", 0), Ok(Some(fs.top.clone())));
    }

    #[test]
    fn links_that_loop_are_refused() {
        let top = Fake::new().top;
        let to = |rel: &str| top.join(rel).display().to_string();
        let fs = Fake::new()
            .link("a", &to("b"), None)
            .link("b", &to("a"), None);
        assert_eq!(
            fs.walk("a", 0).unwrap_err().problem,
            Problem::Unreadable("too many links".into())
        );
    }

    #[test]
    fn a_problem_found_through_a_lenient_link_waits_too() {
        // /etc a link into a folder anyone can write to, as a sandbox might have it:
        // fine while Transom's folder doesn't exist.
        let top = Fake::new().top;
        let to = |rel: &str| top.join(rel).display().to_string();
        let fs = Fake::new().open("open").link("etc", &to("open"), None);
        assert_eq!(fs.walk("etc/Transom", fs.depth("etc")), Ok(None));
        let fs = fs.folder("open/Transom");
        assert_eq!(
            fs.refused_at("etc/Transom", fs.depth("etc")),
            fs.path("open")
        );
    }

    /// Unix, on real files: a private folder under /var/tmp, removed afterwards.
    #[cfg(unix)]
    mod unix_files {
        use std::os::unix::fs::{PermissionsExt, symlink};
        use std::sync::atomic::{AtomicU32, Ordering};

        use super::*;

        struct Scratch(PathBuf);

        impl Scratch {
            fn new() -> Self {
                static N: AtomicU32 = AtomicU32::new(0);
                let n = N.fetch_add(1, Ordering::SeqCst);
                let path = Path::new("/var/tmp")
                    .join(format!("transom-sysconfig-{}-{n}", std::process::id()));
                std::fs::create_dir(&path).unwrap();
                chmod(&path, 0o700);
                // Resolved (on macOS /var is a link), so that `below` knows its parents.
                Self(std::fs::canonicalize(&path).unwrap())
            }
        }

        impl Drop for Scratch {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }

        fn chmod(path: &Path, mode: u32) {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
        }

        fn mkdir(path: &Path, mode: u32) {
            std::fs::create_dir(path).unwrap();
            chmod(path, mode);
        }

        fn file(path: &Path, mode: u32) {
            std::fs::write(path, "{}").unwrap();
            chmod(path, mode);
        }

        /// The real check, except for the folders above `base` (/var/tmp is writable by
        /// every user, as the last test shows).
        fn below(base: &Path) -> impl Fn(&Path) -> io::Result<Option<Inspected>> + '_ {
            let me = platform::Me::current();
            move |path| {
                if base.starts_with(path) && path != base {
                    Ok(Some(Inspected::default()))
                } else {
                    platform::inspect(path, &me)
                }
            }
        }

        fn check(dir: &Path, s: &Scratch) -> Result<(), Finding> {
            check_folder(dir, None, &below(&s.0))
        }

        fn problem_at(result: Result<(), Finding>) -> (PathBuf, Problem) {
            let f = result.unwrap_err();
            (f.path, f.problem)
        }

        #[test]
        fn missing_folder_is_fine() {
            let s = Scratch::new();
            assert_eq!(check(&s.0.join("FreeRDP"), &s), Ok(()));
        }

        #[test]
        fn private_folder_and_files_are_fine() {
            let s = Scratch::new();
            let dir = s.0.join("FreeRDP");
            mkdir(&dir, 0o755);
            file(&dir.join("certificates.json"), 0o644);
            file(&dir.join("unrelated"), 0o600);
            mkdir(&dir.join("WinPR"), 0o755);
            file(&dir.join("WinPR").join("SAM"), 0o640);
            assert_eq!(check(&dir, &s), Ok(()));
            assert_eq!(check(&dir.join("WinPR"), &s), Ok(()));
        }

        #[test]
        fn writable_folder_is_refused() {
            let s = Scratch::new();
            let dir = s.0.join("FreeRDP");
            mkdir(&dir, 0o775);
            assert_eq!(
                problem_at(check(&dir, &s)),
                (dir.clone(), Problem::Writable("its group".into()))
            );
            // Above the folder too, even before the folder exists.
            let inner = dir.join("WinPR");
            assert_eq!(problem_at(check(&inner, &s)).0, dir);
            mkdir(&inner, 0o755);
            assert_eq!(problem_at(check(&inner, &s)).0, dir);
        }

        #[test]
        fn writable_file_is_refused() {
            let s = Scratch::new();
            let dir = s.0.join("FreeRDP");
            mkdir(&dir, 0o755);
            file(&dir.join("certificates.json"), 0o644);
            file(&dir.join("settings-defaults-client.json"), 0o666);
            assert_eq!(
                problem_at(check(&dir, &s)),
                (
                    dir.join("settings-defaults-client.json"),
                    Problem::Writable("its group and every user".into())
                )
            );
            // So is a subfolder another account can add to.
            std::fs::remove_file(dir.join("settings-defaults-client.json")).unwrap();
            mkdir(&dir.join("WinPR"), 0o777);
            assert_eq!(problem_at(check(&dir, &s)).0, dir.join("WinPR"));
        }

        #[test]
        fn files_freerdp_reads_are_checked_in_a_folder_that_cannot_be_listed() {
            let s = Scratch::new();
            let dir = s.0.join("FreeRDP");
            mkdir(&dir, 0o755);
            file(&dir.join("certificates.json"), 0o646);
            chmod(&dir, 0o311);
            let result = check(&dir, &s);
            chmod(&dir, 0o755);
            assert_eq!(problem_at(result).0, dir.join("certificates.json"));
        }

        #[test]
        fn links_are_followed() {
            let s = Scratch::new();
            let open = s.0.join("open");
            mkdir(&open, 0o777);
            file(&open.join("certificates.json"), 0o644);
            // A file that is a link into a folder anyone can write to.
            let dir = s.0.join("FreeRDP");
            mkdir(&dir, 0o755);
            symlink(
                open.join("certificates.json"),
                dir.join("certificates.json"),
            )
            .unwrap();
            assert_eq!(problem_at(check(&dir, &s)).0, open);
            // The folder itself a link to one.
            let link = s.0.join("link");
            symlink(&open, &link).unwrap();
            assert_eq!(problem_at(check(&link, &s)).0, open);
            // A link to a file root owns, in folders only root can write to.
            std::fs::remove_file(dir.join("certificates.json")).unwrap();
            symlink("/etc/passwd", dir.join("certificates.json")).unwrap();
            assert_eq!(check(&dir, &s), Ok(()));
            // ... but through a second link in a folder anyone can write to.
            symlink("/etc/passwd", open.join("hop")).unwrap();
            symlink(open.join("hop"), dir.join("ntlm.json")).unwrap();
            assert_eq!(problem_at(check(&dir, &s)).0, open);
            std::fs::remove_file(dir.join("ntlm.json")).unwrap();
            // A dangling link reads as nothing, if no one else can create its target.
            symlink(s.0.join("nothing"), dir.join("ntlm.json")).unwrap();
            assert_eq!(check(&dir, &s), Ok(()));
            symlink(open.join("nothing"), dir.join("SAM")).unwrap();
            assert_eq!(problem_at(check(&dir, &s)).0, open);
        }

        #[test]
        fn a_folder_in_tmp_is_refused() {
            let tmp = std::fs::canonicalize("/var/tmp").unwrap();
            let mode = std::fs::metadata(&tmp).unwrap().permissions().mode();
            if mode & 0o002 == 0 {
                return; // /var/tmp isn't writable by everyone here
            }
            let s = Scratch::new();
            let dir = s.0.join("FreeRDP");
            let me = platform::Me::current();
            let inspect = |path: &Path| platform::inspect(path, &me);
            let refused_at_tmp = |result| {
                let (path, problem) = problem_at(result);
                path == tmp && matches!(problem, Problem::Writable(_))
            };
            // Before it exists too: anyone could create it.
            assert!(refused_at_tmp(check_folder(&dir, None, &inspect)));
            mkdir(&dir, 0o755);
            assert!(refused_at_tmp(check_folder(&dir, None, &inspect)));
        }
    }

    /// Windows, on real files: a folder in the temporary folder, locked down like the
    /// installer's (with `icacls`, as the installer does). Only what is below it is
    /// checked: the folders above belong to whatever machine runs the tests (on GitHub's
    /// runners, `D:\` belongs to NETWORK SERVICE).
    #[cfg(windows)]
    mod windows_files {
        use std::process::Command;
        use std::sync::atomic::{AtomicU32, Ordering};

        use super::*;

        struct Scratch(PathBuf);

        impl Scratch {
            fn new() -> Self {
                static N: AtomicU32 = AtomicU32::new(0);
                let n = N.fetch_add(1, Ordering::SeqCst);
                let path = std::env::temp_dir()
                    .join(format!("transom-sysconfig-{}-{n}", std::process::id()));
                std::fs::create_dir(&path).unwrap();
                let me = format!("*{}:(OI)(CI)F", sid());
                icacls(
                    &path,
                    &[
                        "/inheritance:r",
                        "/grant:r",
                        &me,
                        "*S-1-5-18:(OI)(CI)F",
                        "*S-1-5-32-544:(OI)(CI)F",
                    ],
                );
                // Resolved (no short names or links), so that `check` knows the folders
                // above it, and in the form links give (`C:\`, not `\\?\C:\`).
                Self(shown(&std::fs::canonicalize(&path).unwrap()).into())
            }
        }

        impl Drop for Scratch {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }

        fn sid() -> String {
            platform::Me::current().0.expect("the current user's SID")
        }

        fn icacls(path: &Path, args: &[&str]) {
            let status = Command::new("icacls")
                .arg(path)
                .args(args)
                .arg("/Q")
                .status()
                .unwrap();
            assert!(status.success(), "icacls {} {args:?}", path.display());
        }

        fn check(dir: &Path, s: &Scratch) -> Result<(), Finding> {
            let me = platform::Me::current();
            check_folder(dir, None, &|path: &Path| {
                if s.0.starts_with(path) && path != s.0 {
                    Ok(Some(Inspected::default()))
                } else {
                    platform::inspect(path, &me)
                }
            })
        }

        fn problem_at(result: Result<(), Finding>) -> (PathBuf, Problem) {
            let f = result.unwrap_err();
            (f.path, f.problem)
        }

        #[test]
        fn locked_folder_is_fine() {
            let s = Scratch::new();
            assert_eq!(check(&s.0.join("missing"), &s), Ok(()));
            let dir = s.0.join("FreeRDP");
            std::fs::create_dir(&dir).unwrap();
            std::fs::write(dir.join("certificates.json"), "{}").unwrap();
            std::fs::create_dir(dir.join("WinPR")).unwrap();
            assert_eq!(check(&dir, &s), Ok(()));
            assert_eq!(check(&dir.join("WinPR"), &s), Ok(()));
        }

        #[test]
        fn folder_users_can_change_is_refused() {
            let s = Scratch::new();
            let dir = s.0.join("FreeRDP");
            std::fs::create_dir(&dir).unwrap();
            icacls(&dir, &["/grant", "*S-1-5-32-545:(OI)(CI)(WD,AD)"]);
            assert_eq!(
                problem_at(check(&dir, &s)),
                (dir, Problem::Writable("Users".into()))
            );
        }

        #[test]
        fn file_everyone_can_change_is_refused() {
            let s = Scratch::new();
            let dir = s.0.join("FreeRDP");
            std::fs::create_dir(&dir).unwrap();
            let file = dir.join("certificates.json");
            std::fs::write(&file, "{}").unwrap();
            icacls(&file, &["/grant", "*S-1-1-0:(M)"]);
            assert_eq!(
                problem_at(check(&dir, &s)),
                (file, Problem::Writable("Everyone".into()))
            );
        }

        #[test]
        fn folder_above_users_can_empty_is_refused() {
            let s = Scratch::new();
            let open = s.0.join("open");
            std::fs::create_dir(&open).unwrap();
            // Delete what is in it: replace the folder below, before it exists too.
            icacls(&open, &["/grant", "*S-1-5-32-545:(DC)"]);
            let dir = open.join("FreeRDP");
            let refused = (open.clone(), Problem::Writable("Users".into()));
            assert_eq!(problem_at(check(&dir, &s)), refused);
            std::fs::create_dir(&dir).unwrap();
            assert_eq!(problem_at(check(&dir, &s)), refused);
        }

        #[test]
        fn folder_users_can_add_to_is_refused_until_what_is_in_it_exists() {
            let s = Scratch::new();
            let transom = s.0.join("Transom");
            std::fs::create_dir(&transom).unwrap();
            // Create folders in it, as an administrator's folder in ProgramData lets
            // every account (not inherited: the folder made in it is locked).
            icacls(&transom, &["/grant", "*S-1-5-32-545:(AD)"]);
            let dir = transom.join("FreeRDP");
            assert_eq!(
                problem_at(check(&dir, &s)),
                (transom.clone(), Problem::Writable("Users".into()))
            );
            std::fs::create_dir(&dir).unwrap();
            assert_eq!(check(&dir, &s), Ok(()));
        }

        #[test]
        fn junction_into_a_folder_users_can_change_is_refused() {
            let s = Scratch::new();
            let open = s.0.join("open");
            std::fs::create_dir(&open).unwrap();
            icacls(&open, &["/grant", "*S-1-5-32-545:(OI)(CI)(WD,AD)"]);
            let dir = s.0.join("FreeRDP");
            let status = Command::new("cmd")
                .args(["/c", "mklink", "/J"])
                .arg(&dir)
                .arg(&open)
                .status()
                .unwrap();
            assert!(status.success());
            assert_eq!(
                problem_at(check(&dir, &s)),
                (open, Problem::Writable("Users".into()))
            );
        }
    }
}
