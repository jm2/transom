// SPDX-License-Identifier: Apache-2.0
//! Programs in an AppContainer, for the engine's helper process (ADR 0010).
//!
//! An AppContainer process runs with a token that holds, besides the user's own
//! groups, a package SID of its own and the capabilities it was given. Every access
//! check needs both: the user's rights and a grant to the package SID, to one of its
//! capabilities, or to ALL APPLICATION PACKAGES (S-1-15-2-1). So it can't open the
//! user's files and folders, other processes, or named objects of the session, even
//! though it runs as the user; it can read Windows' own folders and Program Files,
//! which grant ALL APPLICATION PACKAGES read access, and write its own folder
//! ([`AppContainer::folder`]).
//!
//! [`Command`] starts a program in one, with only the handles it is given (a handle
//! list), in a job of its own that it can't leave and that holds no other process, and
//! with mitigation policies that it can't turn off.

use std::ffi::{OsStr, OsString, c_void};
use std::io;
use std::marker::PhantomData;
use std::mem::size_of;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle, RawHandle};
use std::os::windows::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::ExitStatus;
use std::ptr;

use windows_sys::Win32::Foundation::{
    DUPLICATE_SAME_ACCESS, DuplicateHandle, ERROR_ALREADY_EXISTS, ERROR_NOT_FOUND, FALSE, HANDLE,
    HANDLE_FLAG_INHERIT, LocalFree, SetHandleInformation, TRUE, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows_sys::Win32::Security::Authorization::ConvertSidToStringSidW;
use windows_sys::Win32::Security::Isolation::{
    CreateAppContainerProfile, DeleteAppContainerProfile,
    DeriveAppContainerSidFromAppContainerName, GetAppContainerFolderPath,
};
use windows_sys::Win32::Security::{
    CopySid, CreateWellKnownSid, FreeSid, GetTokenInformation, PSID, SECURITY_CAPABILITIES,
    SECURITY_MAX_SID_SIZE, SID_AND_ATTRIBUTES, TOKEN_QUERY, TokenIsAppContainer,
    WELL_KNOWN_SID_TYPE, WinCapabilityInternetClientSid,
    WinCapabilityPrivateNetworkClientServerSid,
};
use windows_sys::Win32::Storage::FileSystem::{FILE_TYPE_PIPE, GetFileType};
use windows_sys::Win32::System::Com::CoTaskMemFree;
use windows_sys::Win32::System::IO::CancelSynchronousIo;
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_ACTIVE_PROCESS,
    JOB_OBJECT_LIMIT_DIE_ON_UNHANDLED_EXCEPTION, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOB_OBJECT_UILIMIT_DESKTOP, JOB_OBJECT_UILIMIT_DISPLAYSETTINGS, JOB_OBJECT_UILIMIT_EXITWINDOWS,
    JOB_OBJECT_UILIMIT_HANDLES, JOB_OBJECT_UILIMIT_READCLIPBOARD,
    JOB_OBJECT_UILIMIT_SYSTEMPARAMETERS, JOB_OBJECT_UILIMIT_WRITECLIPBOARD,
    JOBOBJECT_BASIC_UI_RESTRICTIONS, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JobObjectBasicUIRestrictions, JobObjectExtendedLimitInformation, SetInformationJobObject,
    TerminateJobObject,
};
use windows_sys::Win32::System::Pipes::CreatePipe;
use windows_sys::Win32::System::Threading::{
    CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT, CreateProcessW, DETACHED_PROCESS,
    DeleteProcThreadAttributeList, EXTENDED_STARTUPINFO_PRESENT, GetCurrentProcess,
    GetCurrentThread, GetExitCodeProcess, INFINITE, InitializeProcThreadAttributeList, OpenProcess,
    OpenProcessToken, PROC_THREAD_ATTRIBUTE_CHILD_PROCESS_POLICY,
    PROC_THREAD_ATTRIBUTE_HANDLE_LIST, PROC_THREAD_ATTRIBUTE_MITIGATION_POLICY,
    PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES, PROCESS_INFORMATION, PROCESS_VM_READ,
    ResumeThread, STARTF_USESTDHANDLES, STARTUPINFOEXW, THREAD_TERMINATE, TerminateProcess,
    UpdateProcThreadAttribute, WaitForSingleObject,
};

use crate::cmdline;

/// What an AppContainer may do besides what every one may: the capabilities the
/// helper's containers get.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Capability {
    /// Connect to the internet (outbound only).
    InternetClient,
    /// Connect to and accept connections from the home or work networks, and the
    /// domain's: where most RDP servers are.
    PrivateNetworkClientServer,
}

/// The engine's network: an RDP server or RD Gateway on the internet or the local
/// network. Not the loopback address: no capability grants that (only an exemption an
/// administrator sets for one container, `CheckNetIsolation LoopbackExempt`).
pub const NETWORK: &[Capability] = &[
    Capability::InternetClient,
    Capability::PrivateNetworkClientServer,
];

impl Capability {
    fn sid_type(self) -> WELL_KNOWN_SID_TYPE {
        match self {
            Self::InternetClient => WinCapabilityInternetClientSid,
            Self::PrivateNetworkClientServer => WinCapabilityPrivateNetworkClientServerSid,
        }
    }
}

/// `SE_GROUP_ENABLED` (winnt.h): a capability the process has.
const SE_GROUP_ENABLED: u32 = 0x4;
/// `PROCESS_CREATION_CHILD_PROCESS_RESTRICTED` (winnt.h): the process can't create
/// processes, directly or through another one (a service, WMI, COM).
const CHILD_PROCESS_RESTRICTED: u32 = 0x1;
/// The helper's mitigation policies, all `PROCESS_CREATION_MITIGATION_POLICY_*_ALWAYS_ON`
/// (winnt.h; windows-sys doesn't have them), set when the process is created so that it
/// can't turn them off:
const MITIGATIONS: u64 = {
    // A corrupted heap ends the process, rather than letting it go on.
    const HEAP_TERMINATE: u64 = 1 << 12;
    // Address space layout randomization for every allocation, with 64-bit entropy.
    const BOTTOM_UP_ASLR: u64 = 1 << 16;
    const HIGH_ENTROPY_ASLR: u64 = 1 << 20;
    // No legacy extension DLLs (AppInit_DLLs, Winsock layered service providers, IMEs,
    // window hooks) are loaded into it.
    const EXTENSION_POINT_DISABLE: u64 = 1 << 32;
    // GDI loads only the system's fonts: no font file can reach its parser.
    const FONT_DISABLE: u64 = 1 << 48;
    // No DLL from a network share, and none labelled low integrity: none that the
    // process wrote itself (an AppContainer's files are labelled low).
    const IMAGE_LOAD_NO_REMOTE: u64 = 1 << 52;
    const IMAGE_LOAD_NO_LOW_LABEL: u64 = 1 << 56;
    HEAP_TERMINATE
        | BOTTOM_UP_ASLR
        | HIGH_ENTROPY_ASLR
        | EXTENSION_POINT_DISABLE
        | FONT_DISABLE
        | IMAGE_LOAD_NO_REMOTE
        | IMAGE_LOAD_NO_LOW_LABEL
};
/// How long dropping a [`Child`] waits for the process it killed to be gone.
const KILL_WAIT_MS: u32 = 5000;

/// An HRESULT as an `io::Error`: the Win32 error inside one that holds one.
fn hresult(hr: i32) -> io::Error {
    // `HRESULT_FROM_WIN32`: severity 1, facility 7 (FACILITY_WIN32).
    let bits = hr as u32;
    if bits & 0xFFFF_0000 == 0x8007_0000 {
        io::Error::from_raw_os_error((bits & 0xFFFF) as i32)
    } else {
        io::Error::other(format!("HRESULT {bits:#010x}"))
    }
}

fn wide(s: &OsStr) -> Vec<u16> {
    s.encode_wide().chain([0]).collect()
}

/// A NUL-terminated UTF-16 string that Windows allocated, as an `OsString`.
///
/// # Safety
/// `s` must point at a NUL-terminated string.
unsafe fn from_wide_z(s: *const u16) -> OsString {
    let mut len = 0;
    // SAFETY: `s` is NUL-terminated (the contract), so the scan stops inside it.
    while unsafe { *s.add(len) } != 0 {
        len += 1;
    }
    // SAFETY: `len` UTF-16 units precede the terminator.
    OsString::from_wide(unsafe { std::slice::from_raw_parts(s, len) })
}

/// A SID, copied into memory of our own.
#[derive(Clone)]
struct Sid {
    /// u32s: a SID's sub-authorities are DWORDs.
    buf: Box<[u32; SECURITY_MAX_SID_SIZE as usize / 4]>,
}

impl std::fmt::Debug for Sid {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.string() {
            Ok(s) => f.write_str(&s),
            Err(_) => f.write_str("<SID>"),
        }
    }
}

impl Sid {
    /// # Safety
    /// `sid` must point at a valid SID.
    unsafe fn copy_of(sid: PSID) -> io::Result<Self> {
        let mut buf = Box::new([0u32; SECURITY_MAX_SID_SIZE as usize / 4]);
        // SAFETY: `sid` is valid (the contract) and `buf` has room for the largest SID.
        let ok = unsafe { CopySid(SECURITY_MAX_SID_SIZE, buf.as_mut_ptr().cast(), sid) };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self { buf })
    }

    fn well_known(kind: WELL_KNOWN_SID_TYPE) -> io::Result<Self> {
        let mut buf = Box::new([0u32; SECURITY_MAX_SID_SIZE as usize / 4]);
        let mut size = SECURITY_MAX_SID_SIZE;
        // SAFETY: no domain (none of these SIDs needs one); `buf` has room for `size`
        // bytes, which is the largest SID.
        let ok = unsafe {
            CreateWellKnownSid(kind, ptr::null_mut(), buf.as_mut_ptr().cast(), &mut size)
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self { buf })
    }

    /// For the calls that take a SID to read: none of them writes to it.
    fn as_psid(&self) -> PSID {
        self.buf.as_ptr().cast_mut().cast()
    }

    /// `S-1-15-2-…`.
    fn string(&self) -> io::Result<String> {
        let mut s: *mut u16 = ptr::null_mut();
        // SAFETY: a valid SID and out-pointer; on success `s` is a NUL-terminated
        // string to free with LocalFree.
        if unsafe { ConvertSidToStringSidW(self.as_psid(), &mut s) } == 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: as above.
        let string = unsafe { from_wide_z(s) };
        // SAFETY: `s` came from ConvertSidToStringSidW and is freed once.
        unsafe { LocalFree(s.cast()) };
        Ok(string.to_string_lossy().into_owned())
    }
}

/// A SID that the userenv functions allocated, freed with `FreeSid`.
struct AllocatedSid(PSID);

impl Drop for AllocatedSid {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: allocated by CreateAppContainerProfile or
            // DeriveAppContainerSidFromAppContainerName, which say to free it so; once.
            unsafe { FreeSid(self.0) };
        }
    }
}

/// An AppContainer profile of this user: a name, the package SID derived from it, a
/// folder of its own, and the capabilities its processes get.
#[derive(Debug)]
pub struct AppContainer {
    name: String,
    sid: Sid,
    capabilities: Vec<Sid>,
}

impl AppContainer {
    /// The profile `name` (at most 64 characters: letters, digits, `.` and `-`),
    /// created if it doesn't exist yet. A profile that exists keeps the capabilities it
    /// was created with in the firewall's rules; its processes get `capabilities`.
    pub fn create(name: &str, display_name: &str, capabilities: &[Capability]) -> io::Result<Self> {
        let caps = capabilities
            .iter()
            .map(|c| Sid::well_known(c.sid_type()))
            .collect::<io::Result<Vec<_>>>()?;
        let attrs: Vec<SID_AND_ATTRIBUTES> = caps
            .iter()
            .map(|s| SID_AND_ATTRIBUTES {
                Sid: s.as_psid(),
                Attributes: SE_GROUP_ENABLED,
            })
            .collect();
        let wname = wide(OsStr::new(name));
        let wdisplay = wide(OsStr::new(display_name));
        let mut sid = AllocatedSid(ptr::null_mut());
        // SAFETY: NUL-terminated strings, `attrs.len()` capabilities whose SIDs live in
        // `caps`, and an out-pointer for the SID (freed by AllocatedSid).
        let hr = unsafe {
            CreateAppContainerProfile(
                wname.as_ptr(),
                wdisplay.as_ptr(),
                wdisplay.as_ptr(),
                attrs.as_ptr(),
                u32::try_from(attrs.len()).map_err(io::Error::other)?,
                &mut sid.0,
            )
        };
        if hr < 0 {
            let err = hresult(hr);
            if err.raw_os_error() != Some(ERROR_ALREADY_EXISTS as i32) {
                return Err(err);
            }
            let out = &raw mut sid.0;
            // SAFETY: a NUL-terminated name and an out-pointer for the SID.
            let hr = unsafe { DeriveAppContainerSidFromAppContainerName(wname.as_ptr(), out) };
            if hr < 0 {
                return Err(hresult(hr));
            }
        }
        if sid.0.is_null() {
            return Err(io::Error::other("no SID for the AppContainer"));
        }
        Ok(Self {
            name: name.to_owned(),
            // SAFETY: the call succeeded, so `sid.0` is a valid SID.
            sid: unsafe { Sid::copy_of(sid.0)? },
            capabilities: caps,
        })
    }

    /// Delete the profile `name`: its folder, its registry key and its firewall rules.
    pub fn delete(name: &str) -> io::Result<()> {
        let wname = wide(OsStr::new(name));
        // SAFETY: a NUL-terminated name.
        let hr = unsafe { DeleteAppContainerProfile(wname.as_ptr()) };
        if hr < 0 {
            return Err(hresult(hr));
        }
        Ok(())
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    /// The package SID, `S-1-15-2-…`.
    pub fn sid(&self) -> io::Result<String> {
        self.sid.string()
    }

    /// The profile's folder, which its processes may write (and nothing else of the
    /// user's): `%LOCALAPPDATA%\Packages\<name>\AC`.
    pub fn folder(&self) -> io::Result<PathBuf> {
        let sid = wide(OsStr::new(&self.sid()?));
        let mut path: *mut u16 = ptr::null_mut();
        // SAFETY: a NUL-terminated SID string and an out-pointer; on success `path` is
        // a NUL-terminated string to free with CoTaskMemFree.
        let hr = unsafe { GetAppContainerFolderPath(sid.as_ptr(), &mut path) };
        if hr < 0 {
            return Err(hresult(hr));
        }
        // SAFETY: as above.
        let folder = unsafe { from_wide_z(path) };
        // SAFETY: `path` came from GetAppContainerFolderPath and is freed once.
        unsafe { CoTaskMemFree(path.cast()) };
        Ok(PathBuf::from(folder))
    }
}

/// A pipe, both ends of which this process holds and neither of which is inheritable:
/// `(read, write)`. `buffer` is a hint for the pipe's buffer, in bytes.
pub fn pipe(buffer: u32) -> io::Result<(OwnedHandle, OwnedHandle)> {
    let (mut r, mut w): (HANDLE, HANDLE) = (ptr::null_mut(), ptr::null_mut());
    // SAFETY: two out-pointers, and no security attributes (not inheritable).
    if unsafe { CreatePipe(&mut r, &mut w, ptr::null(), buffer) } == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: CreatePipe returned two handles, ours to close.
    Ok(unsafe {
        (
            OwnedHandle::from_raw_handle(r),
            OwnedHandle::from_raw_handle(w),
        )
    })
}

/// A handle's value, as a program it is given finds it (an inherited handle keeps its
/// value).
pub fn handle_value(h: &impl AsRawHandle) -> usize {
    h.as_raw_handle() as usize
}

/// Whether `h` is inherited by programs started with handle inheritance and no list of
/// handles (the self-test's handle that the helper must not get).
pub fn set_inheritable(h: &impl AsRawHandle, inherit: bool) -> io::Result<()> {
    let flags = if inherit { HANDLE_FLAG_INHERIT } else { 0 };
    // SAFETY: `h` is an open handle (borrowed from its owner); only its flag changes.
    if unsafe { SetHandleInformation(h.as_raw_handle(), HANDLE_FLAG_INHERIT, flags) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// A second handle to what the handle `value` of this process is, if it is one. For a
/// value that came from outside (the command line): it is never closed or changed here,
/// so it may be anything, a handle owned by other code or none.
pub fn duplicate(value: usize) -> io::Result<OwnedHandle> {
    let mut dup: HANDLE = ptr::null_mut();
    // SAFETY: DuplicateHandle only reads the handle table entry for `value`: one that
    // isn't open fails (ERROR_INVALID_HANDLE), one that is gets a second handle, `dup`,
    // and is itself left as it was (no DUPLICATE_CLOSE_SOURCE).
    let ok = unsafe {
        DuplicateHandle(
            GetCurrentProcess(),
            ptr::without_provenance_mut::<c_void>(value),
            GetCurrentProcess(),
            &mut dup,
            0,
            FALSE,
            DUPLICATE_SAME_ACCESS,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a new handle, ours alone.
    Ok(unsafe { OwnedHandle::from_raw_handle(dup) })
}

/// The pipe the handle `value` is, which this process inherited: a [`duplicate`] of it,
/// not inheritable. The inherited handle itself stays open until the process exits.
pub fn inherited_pipe(value: usize) -> io::Result<OwnedHandle> {
    let h = duplicate(value)?;
    // SAFETY: an open handle of ours.
    if unsafe { GetFileType(h.as_raw_handle()) } != FILE_TYPE_PIPE {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("handle {value:#x} isn't a pipe"),
        ));
    }
    Ok(h)
}

/// Whether this process runs in an AppContainer.
pub fn is_app_container() -> io::Result<bool> {
    let mut token: HANDLE = ptr::null_mut();
    // SAFETY: GetCurrentProcess returns a pseudo-handle that needs no closing; `token`
    // is a valid out-pointer.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: OpenProcessToken returned a handle, ours to close.
    let token = unsafe { OwnedHandle::from_raw_handle(token) };
    let mut value = 0u32;
    let mut len = 0u32;
    // SAFETY: TokenIsAppContainer is a DWORD, and `value` has room for one.
    let ok = unsafe {
        GetTokenInformation(
            token.as_raw_handle(),
            TokenIsAppContainer,
            (&raw mut value).cast(),
            size_of::<u32>() as u32,
            &mut len,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(value != 0)
}

/// Open process `pid` to read its memory, and close it again (the self-test's probe).
pub fn open_process_memory(pid: u32) -> io::Result<()> {
    // SAFETY: no handle inheritance; the handle, if any, is closed below.
    let h = unsafe { OpenProcess(PROCESS_VM_READ, FALSE, pid) };
    if h.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: OpenProcess returned a handle, ours to close.
    drop(unsafe { OwnedHandle::from_raw_handle(h) });
    Ok(())
}

/// A thread, to cancel the synchronous I/O it is waiting in: closing a handle doesn't
/// end a read or write that another thread is blocked in on it, as shutting down a
/// socket does.
#[derive(Debug)]
pub struct IoThread(OwnedHandle);

impl IoThread {
    /// The calling thread.
    pub fn current() -> io::Result<Self> {
        let mut h: HANDLE = ptr::null_mut();
        // SAFETY: GetCurrentProcess and GetCurrentThread return pseudo-handles that need
        // no closing; `h` is a valid out-pointer for a real handle to the thread, with
        // the one right CancelSynchronousIo needs.
        let ok = unsafe {
            DuplicateHandle(
                GetCurrentProcess(),
                GetCurrentThread(),
                GetCurrentProcess(),
                &mut h,
                THREAD_TERMINATE,
                FALSE,
                0,
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: a new handle, ours alone.
        Ok(Self(unsafe { OwnedHandle::from_raw_handle(h) }))
    }

    /// Cancel the synchronous read or write the thread is waiting in, if any (it then
    /// fails with `ERROR_OPERATION_ABORTED`): `true` if there was one. Any one: the
    /// caller must know that the thread is in its own I/O, and stays there until it has
    /// noticed (see `transom_view_ipc`'s Windows pipes).
    pub fn cancel_io(&self) -> io::Result<bool> {
        // SAFETY: a handle to a thread with THREAD_TERMINATE access.
        if unsafe { CancelSynchronousIo(self.0.as_raw_handle()) } != 0 {
            return Ok(true);
        }
        let err = io::Error::last_os_error();
        if err.raw_os_error() == Some(ERROR_NOT_FOUND as i32) {
            Ok(false)
        } else {
            Err(err)
        }
    }
}

/// `PROC_THREAD_ATTRIBUTE_LIST`, whose entries point at values that must outlive it
/// (`'a`) and the `CreateProcessW` it is passed to.
struct AttributeList<'a> {
    /// u64s, for the list's pointer alignment.
    buf: Vec<u64>,
    values: PhantomData<&'a ()>,
}

impl<'a> AttributeList<'a> {
    fn new(count: u32) -> io::Result<Self> {
        let mut size = 0usize;
        // SAFETY: a null list asks for the size only.
        unsafe { InitializeProcThreadAttributeList(ptr::null_mut(), count, 0, &mut size) };
        if size == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut buf = vec![0u64; size.div_ceil(8)];
        // SAFETY: `buf` has room for `size` bytes, pointer-aligned.
        let ok = unsafe {
            InitializeProcThreadAttributeList(buf.as_mut_ptr().cast(), count, 0, &mut size)
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            buf,
            values: PhantomData,
        })
    }

    fn set<T: ?Sized>(&mut self, attribute: usize, value: &'a T) -> io::Result<()> {
        // SAFETY: an initialized list with room for this attribute (`new`'s count), and
        // a value of `size_of_val` bytes that outlives the list (`'a`).
        let ok = unsafe {
            UpdateProcThreadAttribute(
                self.buf.as_mut_ptr().cast(),
                0,
                attribute,
                ptr::from_ref(value).cast(),
                size_of_val(value),
                ptr::null_mut(),
                ptr::null(),
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    fn as_ptr(&mut self) -> *mut c_void {
        self.buf.as_mut_ptr().cast()
    }
}

impl Drop for AttributeList<'_> {
    fn drop(&mut self) {
        // SAFETY: a list that InitializeProcThreadAttributeList initialized, deleted
        // once.
        unsafe { DeleteProcThreadAttributeList(self.buf.as_mut_ptr().cast()) };
    }
}

/// A job that its process can't leave, that holds no other process (so it can't start
/// one, even through a service that would put it in the job), that kills it when the
/// last handle to the job closes (when the app exits, however it does), that never
/// shows the crash dialog or starts Windows Error Reporting for it, and that keeps it
/// away from other processes' windows, the clipboard and the system's settings.
fn job() -> io::Result<OwnedHandle> {
    // SAFETY: no security attributes and no name: a new job, ours.
    let h = unsafe { CreateJobObjectW(ptr::null(), ptr::null()) };
    if h.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: CreateJobObjectW returned a handle, ours to close.
    let job = unsafe { OwnedHandle::from_raw_handle(h) };
    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
        | JOB_OBJECT_LIMIT_ACTIVE_PROCESS
        | JOB_OBJECT_LIMIT_DIE_ON_UNHANDLED_EXCEPTION;
    limits.BasicLimitInformation.ActiveProcessLimit = 1;
    // SAFETY: the information class's own struct, and its size.
    let ok = unsafe {
        SetInformationJobObject(
            job.as_raw_handle(),
            JobObjectExtendedLimitInformation,
            (&raw const limits).cast(),
            size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    let ui = JOBOBJECT_BASIC_UI_RESTRICTIONS {
        UIRestrictionsClass: JOB_OBJECT_UILIMIT_DESKTOP
            | JOB_OBJECT_UILIMIT_DISPLAYSETTINGS
            | JOB_OBJECT_UILIMIT_EXITWINDOWS
            | JOB_OBJECT_UILIMIT_HANDLES
            | JOB_OBJECT_UILIMIT_READCLIPBOARD
            | JOB_OBJECT_UILIMIT_SYSTEMPARAMETERS
            | JOB_OBJECT_UILIMIT_WRITECLIPBOARD,
    };
    // SAFETY: as above.
    let ok = unsafe {
        SetInformationJobObject(
            job.as_raw_handle(),
            JobObjectBasicUIRestrictions,
            (&raw const ui).cast(),
            size_of::<JOBOBJECT_BASIC_UI_RESTRICTIONS>() as u32,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(job)
}

/// A program to start in an AppContainer, with the helper's sandbox: only the handles
/// it is given, an environment of only what is set here, its own job, and the
/// [`MITIGATIONS`] and child-process policy.
#[derive(Debug)]
pub struct Command<'a> {
    program: PathBuf,
    args: Vec<OsString>,
    env: Vec<(OsString, OsString)>,
    current_dir: Option<PathBuf>,
    container: &'a AppContainer,
    given: Vec<OwnedHandle>,
    stdio: [Option<OwnedHandle>; 3],
}

impl<'a> Command<'a> {
    /// `program`: its full path.
    pub fn new(program: impl Into<PathBuf>, container: &'a AppContainer) -> Self {
        Self {
            program: program.into(),
            args: Vec::new(),
            env: Vec::new(),
            current_dir: None,
            container,
            given: Vec::new(),
            stdio: [None, None, None],
        }
    }

    pub fn arg(&mut self, arg: impl AsRef<OsStr>) -> &mut Self {
        self.args.push(arg.as_ref().to_owned());
        self
    }

    /// Set a variable: the program gets no others.
    pub fn env(&mut self, name: impl AsRef<OsStr>, value: impl AsRef<OsStr>) -> &mut Self {
        self.env
            .push((name.as_ref().to_owned(), value.as_ref().to_owned()));
        self
    }

    pub fn current_dir(&mut self, dir: impl AsRef<Path>) -> &mut Self {
        self.current_dir = Some(dir.as_ref().to_owned());
        self
    }

    /// Give the program `handle`: it inherits it, under the same value
    /// ([`handle_value`]), and this process's copy is closed once it has started.
    pub fn give(&mut self, handle: OwnedHandle) -> &mut Self {
        self.given.push(handle);
        self
    }

    /// The program's standard input, output and error, given as [`give`](Self::give)
    /// gives a handle. Without one, it has none.
    pub fn stdin(&mut self, h: OwnedHandle) -> &mut Self {
        self.stdio[0] = Some(h);
        self
    }

    pub fn stdout(&mut self, h: OwnedHandle) -> &mut Self {
        self.stdio[1] = Some(h);
        self
    }

    pub fn stderr(&mut self, h: OwnedHandle) -> &mut Self {
        self.stdio[2] = Some(h);
        self
    }

    /// Start the program. The handles given are closed here, whether it started or not.
    pub fn spawn(&mut self) -> io::Result<Child> {
        let given = std::mem::take(&mut self.given);
        let stdio = std::mem::take(&mut self.stdio);
        let invalid =
            |e: cmdline::Invalid| io::Error::new(io::ErrorKind::InvalidInput, e.to_string());

        let program: Vec<u16> = self.program.as_os_str().encode_wide().collect();
        let args: Vec<Vec<u16>> = self
            .args
            .iter()
            .map(|a| a.encode_wide().collect())
            .collect();
        let args: Vec<&[u16]> = args.iter().map(Vec::as_slice).collect();
        let mut line = cmdline::command_line(&program, &args).map_err(invalid)?;
        let env: Vec<(Vec<u16>, Vec<u16>)> = self
            .env
            .iter()
            .map(|(k, v)| (k.encode_wide().collect(), v.encode_wide().collect()))
            .collect();
        let env: Vec<(&[u16], &[u16])> = env
            .iter()
            .map(|(k, v)| (k.as_slice(), v.as_slice()))
            .collect();
        let env = cmdline::environment_block(&env).map_err(invalid)?;
        let program = wide(self.program.as_os_str());
        let cwd = self.current_dir.as_deref().map(|d| wide(d.as_os_str()));

        // Everything the program gets, inheritable now (it is ours: closed below).
        let raw =
            |h: &Option<OwnedHandle>| h.as_ref().map_or(ptr::null_mut(), |h| h.as_raw_handle());
        let mut inherit: Vec<RawHandle> = given
            .iter()
            .map(AsRawHandle::as_raw_handle)
            .chain(
                stdio
                    .iter()
                    .filter_map(|h| h.as_ref().map(AsRawHandle::as_raw_handle)),
            )
            .collect();
        inherit.sort_unstable();
        inherit.dedup();
        for h in &inherit {
            // SAFETY: one of the handles in `given` or `stdio`, ours and open.
            if unsafe { SetHandleInformation(*h, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT) } == 0 {
                return Err(io::Error::last_os_error());
            }
        }

        let caps: Vec<SID_AND_ATTRIBUTES> = self
            .container
            .capabilities
            .iter()
            .map(|s| SID_AND_ATTRIBUTES {
                Sid: s.as_psid(),
                Attributes: SE_GROUP_ENABLED,
            })
            .collect();
        let security = SECURITY_CAPABILITIES {
            AppContainerSid: self.container.sid.as_psid(),
            Capabilities: caps.as_ptr().cast_mut(),
            CapabilityCount: u32::try_from(caps.len()).map_err(io::Error::other)?,
            Reserved: 0,
        };
        let mut attrs = AttributeList::new(4)?;
        attrs.set(
            PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES as usize,
            &security,
        )?;
        attrs.set(
            PROC_THREAD_ATTRIBUTE_MITIGATION_POLICY as usize,
            &MITIGATIONS,
        )?;
        attrs.set(
            PROC_THREAD_ATTRIBUTE_CHILD_PROCESS_POLICY as usize,
            &CHILD_PROCESS_RESTRICTED,
        )?;
        // Without a list, it would inherit every inheritable handle of this process.
        if !inherit.is_empty() {
            attrs.set(
                PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
                inherit.as_slice(),
            )?;
        }

        let job = job()?;
        let mut si = STARTUPINFOEXW::default();
        si.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
        si.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
        si.StartupInfo.hStdInput = raw(&stdio[0]);
        si.StartupInfo.hStdOutput = raw(&stdio[1]);
        si.StartupInfo.hStdError = raw(&stdio[2]);
        si.lpAttributeList = attrs.as_ptr();
        let mut pi = PROCESS_INFORMATION::default();
        // SAFETY: NUL-terminated program path and command line (writable, as
        // CreateProcessW wants it); a Unicode environment block ending in two NULs; a
        // NUL-terminated folder or none; a STARTUPINFOEXW whose attribute list and
        // standard handles are alive until the call returns; and an out-pointer. The
        // handles to inherit are all in the list, and inheritable.
        let ok = unsafe {
            CreateProcessW(
                program.as_ptr(),
                line.as_mut_ptr(),
                ptr::null(),
                ptr::null(),
                if inherit.is_empty() { FALSE } else { TRUE },
                EXTENDED_STARTUPINFO_PRESENT
                    | CREATE_UNICODE_ENVIRONMENT
                    | CREATE_SUSPENDED
                    | DETACHED_PROCESS,
                env.as_ptr().cast(),
                cwd.as_ref().map_or(ptr::null(), |c| c.as_ptr()),
                &si.StartupInfo,
                &mut pi,
            )
        };
        let err = io::Error::last_os_error();
        drop(attrs);
        // This process's copies of what was given.
        drop(given);
        drop(stdio);
        if ok == 0 {
            return Err(err);
        }
        // SAFETY: CreateProcessW returned these handles, ours to close.
        let (process, thread) = unsafe {
            (
                OwnedHandle::from_raw_handle(pi.hProcess),
                OwnedHandle::from_raw_handle(pi.hThread),
            )
        };
        // SAFETY: a job and a process of ours.
        if unsafe { AssignProcessToJobObject(job.as_raw_handle(), process.as_raw_handle()) } == 0 {
            let err = io::Error::last_os_error();
            // SAFETY: as above; it is suspended and in no job of ours, so it must go now.
            unsafe { TerminateProcess(process.as_raw_handle(), 1) };
            return Err(err);
        }
        let child = Child {
            process,
            job,
            id: pi.dwProcessId,
            status: None,
        };
        // SAFETY: the process's first thread, ours, suspended once (CREATE_SUSPENDED).
        if unsafe { ResumeThread(thread.as_raw_handle()) } == u32::MAX {
            // Dropping `child` kills it.
            return Err(io::Error::last_os_error());
        }
        Ok(child)
    }
}

/// A program started by [`Command`], with the job that holds it. Dropping it kills the
/// program (if it hasn't exited) and waits a little for it to be gone; so does the
/// app's exit, however it happens.
#[derive(Debug)]
pub struct Child {
    process: OwnedHandle,
    job: OwnedHandle,
    id: u32,
    status: Option<ExitStatus>,
}

impl Child {
    pub fn id(&self) -> u32 {
        self.id
    }

    /// Kill it. Nothing to do if it has exited.
    pub fn kill(&mut self) -> io::Result<()> {
        if self.status.is_some() {
            return Ok(());
        }
        // SAFETY: a job of ours.
        if unsafe { TerminateJobObject(self.job.as_raw_handle(), 1) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    fn wait_ms(&mut self, ms: u32) -> io::Result<Option<ExitStatus>> {
        if let Some(s) = self.status {
            return Ok(Some(s));
        }
        // SAFETY: a process handle of ours.
        match unsafe { WaitForSingleObject(self.process.as_raw_handle(), ms) } {
            WAIT_OBJECT_0 => {}
            WAIT_TIMEOUT => return Ok(None),
            _ => return Err(io::Error::last_os_error()),
        }
        let mut code = 0u32;
        // SAFETY: as above, and an out-pointer.
        if unsafe { GetExitCodeProcess(self.process.as_raw_handle(), &mut code) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let status = ExitStatus::from_raw(code);
        self.status = Some(status);
        Ok(Some(status))
    }

    /// Its exit status, if it has exited.
    pub fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        self.wait_ms(0)
    }

    pub fn wait(&mut self) -> io::Result<ExitStatus> {
        self.wait_ms(INFINITE)?
            .ok_or_else(|| io::Error::other("waiting for the process timed out"))
    }
}

impl Drop for Child {
    fn drop(&mut self) {
        if self.status.is_none() {
            let _ = self.kill();
            let _ = self.wait_ms(KILL_WAIT_MS);
        }
        // Closing the job kills whatever is left (JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE).
    }
}
