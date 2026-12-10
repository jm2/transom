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
//! and again before each attempt and redirection, which read them again. Missing
//! folders and files are fine.
//!
//! WinPR also reads `KeyboardMapping.json` from a data folder compiled in (MSYS2's:
//! `\clang64\share\WinPR`, on the current drive), but only through
//! `freerdp_keyboard_init`, which FreeRDP's own clients call and Transom doesn't; its
//! time zone tables, from the same folder, only outside Windows and only when built to.
//! Nothing there is checked.

use std::collections::BTreeSet;
use std::ffi::{CStr, OsString, c_char};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Once;

use crate::ffi;

const TRUE: ffi::BOOL = 1;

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

/// How FreeRDP uses a path, which decides what others may do to it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Role {
    /// A configuration folder, or something in one: nobody else may change it.
    Config,
    /// A folder above one: nobody else may replace what is in it.
    Ancestor,
}

/// One existing path, as the platform's check sees it.
#[derive(Debug)]
struct Inspected {
    /// A symbolic link or other reparse point (what it points to is checked separately).
    link: bool,
    problem: Option<Problem>,
}

/// The platform's check of one path: `Ok(None)` if it doesn't exist.
type Inspect<'a> = &'a dyn Fn(&Path, Role) -> io::Result<Option<Inspected>>;

/// Check FreeRDP's and WinPR's system configuration folders. The error says which
/// path is wrong, what is wrong with it, and how to fix it.
pub(crate) fn check() -> Result<(), String> {
    use_own_folders();
    let me = platform::Me::current();
    let inspect = |path: &Path, role| platform::inspect(path, role, &me);
    let dirs = folders();
    for dir in &dirs {
        check_folder(dir, &inspect).map_err(|f| message(dir, &f))?;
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

/// The system configuration folders FreeRDP and WinPR read, as they report them.
fn folders() -> Vec<PathBuf> {
    // SAFETY: both take a NUL-terminated file name ("": the folder itself) and return
    // a NUL-terminated string allocated with malloc, or null, which `owned_path` frees.
    let found = unsafe {
        [
            owned_path(ffi::freerdp_GetConfigFilePath(TRUE, c"".as_ptr())),
            owned_path(ffi::winpr_GetConfigFilePath(TRUE, c"".as_ptr())),
        ]
    };
    let mut dirs = Vec::new();
    for dir in found.into_iter().flatten() {
        if !dirs.contains(&dir) {
            dirs.push(dir);
        }
    }
    dirs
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

/// Check one configuration folder: each part of its path, as written and with links
/// resolved, then everything in it.
fn check_folder(dir: &Path, inspect: Inspect) -> Result<(), Finding> {
    let real = match std::fs::canonicalize(dir) {
        Ok(real) => real,
        Err(e) if missing(&e) => return Ok(()),
        Err(e) => return Err(unreadable(dir, &e)),
    };
    check_path(dir, inspect)?;
    if real != dir {
        check_path(&real, inspect)?;
    }
    let mut names: BTreeSet<OsString> = KNOWN_FILES.iter().map(OsString::from).collect();
    if let Ok(entries) = std::fs::read_dir(&real) {
        names.extend(entries.flatten().map(|e| e.file_name()));
    }
    for name in names {
        // Named as FreeRDP names it (the folder's links were checked above).
        let path = dir.join(&name);
        let Some(entry) = look(&path, Role::Config, inspect)? else {
            continue;
        };
        if entry.link {
            // What it points to, and each folder above that.
            match std::fs::canonicalize(&path) {
                Ok(target) => check_path(&target, inspect)?,
                Err(e) if missing(&e) => {}
                Err(e) => return Err(unreadable(&path, &e)),
            }
        }
    }
    Ok(())
}

/// Check `path` and each folder above it, from the top.
fn check_path(path: &Path, inspect: Inspect) -> Result<(), Finding> {
    let parts: Vec<&Path> = path.ancestors().collect();
    for part in parts.into_iter().rev() {
        if part.as_os_str().is_empty() {
            continue;
        }
        let role = if part == path {
            Role::Config
        } else {
            Role::Ancestor
        };
        if look(part, role, inspect)?.is_none() {
            break; // nothing below it exists either
        }
    }
    Ok(())
}

/// One path: `Ok(None)` if it doesn't exist, an error if something is wrong with it.
fn look(path: &Path, role: Role, inspect: Inspect) -> Result<Option<Inspected>, Finding> {
    match inspect(path, role) {
        Ok(Some(Inspected {
            problem: Some(problem),
            ..
        })) => Err(Finding {
            path: path.to_owned(),
            problem,
        }),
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

/// The error for a finding in configuration folder `dir`.
fn message(dir: &Path, f: &Finding) -> String {
    let (dir, path) = (shown(dir), shown(&f.path));
    let (what, fix) = match &f.problem {
        Problem::Owner(who) => (format!("{path} belongs to {who}"), platform::FIX),
        Problem::Writable(who) => (format!("{path} can be changed by {who}"), platform::FIX),
        Problem::Unreadable(e) => (
            format!("{path} couldn't be checked ({e})"),
            "make it readable",
        ),
    };
    format!(
        "FreeRDP's system configuration in {dir} may have been changed by another \
         account on this computer: {what}. Such a change could make FreeRDP accept any \
         server's certificate, for one. Delete {dir} if nothing should be configured \
         there; otherwise {fix} ({path})."
    )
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
/// (`FILE_WRITE_DATA`), append or add a folder (`FILE_APPEND_DATA`), delete what is in
/// it, delete it, change its permissions or owner, and the generic write and all.
#[cfg_attr(not(windows), allow(dead_code))]
const WRITE_RIGHTS: u32 = 0x2 | 0x4 | REPLACE_RIGHTS | 0x4000_0000;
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

    use super::{Inspected, Role, missing, unix_problem};

    pub(super) const FIX: &str = "make it belong to root and writable only by its owner";

    /// The effective user ID.
    pub(super) struct Me(u32);

    impl Me {
        pub(super) fn current() -> Self {
            // SAFETY: geteuid has no preconditions and can't fail.
            Self(unsafe { libc::geteuid() })
        }
    }

    pub(super) fn inspect(path: &Path, _role: Role, me: &Me) -> io::Result<Option<Inspected>> {
        let meta = match std::fs::symlink_metadata(path) {
            Ok(meta) => meta,
            Err(e) if missing(&e) => return Ok(None),
            Err(e) => return Err(e),
        };
        let link = meta.file_type().is_symlink();
        Ok(Some(Inspected {
            link,
            problem: unix_problem(meta.uid(), meta.mode(), link, me.0),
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
        PSID, TOKEN_QUERY, TOKEN_USER, TokenUser,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, CreateFileW, FILE_ATTRIBUTE_REPARSE_POINT,
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_DELETE,
        FILE_SHARE_READ, FILE_SHARE_WRITE, GetFileInformationByHandle, OPEN_EXISTING, READ_CONTROL,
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

    pub(super) fn inspect(path: &Path, role: Role, me: &Me) -> io::Result<Option<Inspected>> {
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
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        // SAFETY: an open handle, and a struct of the type the function fills.
        if unsafe { GetFileInformationByHandle(handle.0, &mut info) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let link = info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0;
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
        Ok(Some(Inspected {
            link,
            problem: windows_problem(&owner, aces.as_deref(), role, me.0.as_deref()),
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
        let dir = Path::new("/etc/Transom/FreeRDP");
        let f = Finding {
            path: dir.join("certificates.json"),
            problem: Problem::Owner("user ID 1001".into()),
        };
        let m = message(dir, &f);
        let file = dir.join("certificates.json");
        assert!(m.contains(&format!("{} belongs to user ID 1001", file.display())));
        assert!(m.contains("Delete /etc/Transom/FreeRDP if nothing should be configured"));
        assert!(m.contains(platform::FIX));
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
        use_own_folders();
        let dirs = folders();
        #[cfg(transom_app_details)]
        {
            assert_eq!(dirs.len(), 2, "{dirs:?}");
            assert!(
                dirs[0].ends_with(Path::new("Transom").join("FreeRDP")),
                "{dirs:?}"
            );
            assert_eq!(dirs[1], dirs[0].join("WinPR"));
        }
        #[cfg(not(transom_app_details))]
        assert!(!dirs.is_empty());
    }

    #[test]
    fn walks_from_the_top_and_stops_at_what_is_missing() {
        let seen = std::cell::RefCell::new(Vec::new());
        let inspect = |p: &Path, role: Role| -> io::Result<Option<Inspected>> {
            seen.borrow_mut().push((p.to_owned(), role));
            Ok((p.components().count() <= 3).then_some(Inspected {
                link: false,
                problem: None,
            }))
        };
        let root = std::env::temp_dir();
        let root = root.ancestors().last().unwrap();
        let path = root.join("a").join("b").join("c").join("d");
        assert_eq!(check_path(&path, &inspect), Ok(()));
        let seen = seen.into_inner();
        assert_eq!(seen.first().map(|s| s.0.as_path()), Some(root));
        assert!(seen.iter().all(|(_, role)| *role == Role::Ancestor));
        // a/b/c doesn't exist (more than 3 components), so neither does d.
        assert!(seen.iter().all(|(p, _)| p.components().count() <= 4));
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
        fn below(base: &Path) -> impl Fn(&Path, Role) -> io::Result<Option<Inspected>> + '_ {
            let me = platform::Me::current();
            move |path, role| {
                if base.starts_with(path) && path != base {
                    Ok(Some(Inspected {
                        link: false,
                        problem: None,
                    }))
                } else {
                    platform::inspect(path, role, &me)
                }
            }
        }

        fn problem_at(result: Result<(), Finding>) -> (PathBuf, Problem) {
            let f = result.unwrap_err();
            (f.path, f.problem)
        }

        #[test]
        fn missing_folder_is_fine() {
            let s = Scratch::new();
            assert_eq!(check_folder(&s.0.join("FreeRDP"), &below(&s.0)), Ok(()));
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
            assert_eq!(check_folder(&dir, &below(&s.0)), Ok(()));
            assert_eq!(check_folder(&dir.join("WinPR"), &below(&s.0)), Ok(()));
        }

        #[test]
        fn writable_folder_is_refused() {
            let s = Scratch::new();
            let dir = s.0.join("FreeRDP");
            mkdir(&dir, 0o775);
            assert_eq!(
                problem_at(check_folder(&dir, &below(&s.0))),
                (dir.clone(), Problem::Writable("its group".into()))
            );
            // Above the folder too.
            let inner = dir.join("WinPR");
            mkdir(&inner, 0o755);
            assert_eq!(problem_at(check_folder(&inner, &below(&s.0))).0, dir);
        }

        #[test]
        fn writable_file_is_refused() {
            let s = Scratch::new();
            let dir = s.0.join("FreeRDP");
            mkdir(&dir, 0o755);
            file(&dir.join("certificates.json"), 0o644);
            file(&dir.join("settings-defaults-client.json"), 0o666);
            assert_eq!(
                problem_at(check_folder(&dir, &below(&s.0))),
                (
                    dir.join("settings-defaults-client.json"),
                    Problem::Writable("its group and every user".into())
                )
            );
            // So is a subfolder another account can add to.
            std::fs::remove_file(dir.join("settings-defaults-client.json")).unwrap();
            mkdir(&dir.join("WinPR"), 0o777);
            assert_eq!(
                problem_at(check_folder(&dir, &below(&s.0))).0,
                dir.join("WinPR")
            );
        }

        #[test]
        fn files_freerdp_reads_are_checked_in_a_folder_that_cannot_be_listed() {
            let s = Scratch::new();
            let dir = s.0.join("FreeRDP");
            mkdir(&dir, 0o755);
            file(&dir.join("certificates.json"), 0o646);
            chmod(&dir, 0o311);
            let result = check_folder(&dir, &below(&s.0));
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
            assert_eq!(problem_at(check_folder(&dir, &below(&s.0))).0, open);
            // The folder itself a link to one.
            let link = s.0.join("link");
            symlink(&open, &link).unwrap();
            assert_eq!(problem_at(check_folder(&link, &below(&s.0))).0, open);
            // A link to a file root owns, in folders only root can write to.
            std::fs::remove_file(dir.join("certificates.json")).unwrap();
            symlink("/etc/passwd", dir.join("certificates.json")).unwrap();
            assert_eq!(check_folder(&dir, &below(&s.0)), Ok(()));
            // A dangling link reads as nothing.
            symlink(s.0.join("nothing"), dir.join("ntlm.json")).unwrap();
            assert_eq!(check_folder(&dir, &below(&s.0)), Ok(()));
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
            mkdir(&dir, 0o755);
            let me = platform::Me::current();
            let inspect = |path: &Path, role| platform::inspect(path, role, &me);
            assert_eq!(
                problem_at(check_folder(&dir, &inspect)),
                (tmp, Problem::Writable("its group and every user".into()))
            );
        }
    }

    /// Windows, on real files: a folder in the temporary folder, locked down like the
    /// installer's (with `icacls`, as the installer does).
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
                Self(path)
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

        fn check(dir: &Path) -> Result<(), Finding> {
            let me = platform::Me::current();
            check_folder(dir, &|path: &Path, role| platform::inspect(path, role, &me))
        }

        #[test]
        fn locked_folder_is_fine() {
            let s = Scratch::new();
            assert_eq!(check(&s.0.join("missing")), Ok(()));
            let dir = s.0.join("FreeRDP");
            std::fs::create_dir(&dir).unwrap();
            std::fs::write(dir.join("certificates.json"), "{}").unwrap();
            std::fs::create_dir(dir.join("WinPR")).unwrap();
            assert_eq!(check(&dir), Ok(()));
            assert_eq!(check(&dir.join("WinPR")), Ok(()));
        }

        #[test]
        fn folder_users_can_change_is_refused() {
            let s = Scratch::new();
            let dir = s.0.join("FreeRDP");
            std::fs::create_dir(&dir).unwrap();
            icacls(&dir, &["/grant", "*S-1-5-32-545:(OI)(CI)(WD,AD)"]);
            let f = check(&dir).unwrap_err();
            assert_eq!(
                (f.path, f.problem),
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
            let f = check(&dir).unwrap_err();
            assert_eq!(
                (f.path, f.problem),
                (file, Problem::Writable("Everyone".into()))
            );
        }
    }
}
