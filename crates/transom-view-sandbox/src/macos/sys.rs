// SPDX-License-Identifier: Apache-2.0
//! The C functions neither std nor the libc crate wraps safely: `sandbox_init`, listing
//! and closing inherited descriptors, the libraries dyld has loaded, and the self-test's
//! probes. Every `unsafe` block of the macOS sandbox is here; the other modules are
//! safe code.
#![allow(unsafe_code)]

use std::ffi::{CStr, CString, c_char, c_int};
use std::io;
use std::os::fd::RawFd;
use std::path::PathBuf;

use libc::{kern_return_t, mach_port_t};

// SAFETY: the declarations match the SDK's prototypes, and libSystem exports each:
// - <sandbox.h>: `int sandbox_init(const char *profile, uint64_t flags, char **errorbuf)`
//   and `void sandbox_free_error(char *errorbuf)` (deprecated since macOS 10.8, and
//   still the public way to apply a profile);
// - <mach-o/dyld.h>: `uint32_t _dyld_image_count(void)` and
//   `const char *_dyld_get_image_name(uint32_t)`;
// - <servers/bootstrap.h>: `extern mach_port_t bootstrap_port` and
//   `kern_return_t bootstrap_look_up(mach_port_t, const name_t, mach_port_t *)`, where
//   `name_t` is `char[128]` and so passed as a pointer;
// - <mach/mach_init.h> and <mach/mach_port.h>: `extern mach_port_t mach_task_self_` and
//   `kern_return_t mach_port_deallocate(ipc_space_t, mach_port_name_t)`, both
//   `mach_port_t`-sized.
unsafe extern "C" {
    fn sandbox_init(profile: *const c_char, flags: u64, errorbuf: *mut *mut c_char) -> c_int;
    fn sandbox_free_error(errorbuf: *mut c_char);
    fn _dyld_image_count() -> u32;
    fn _dyld_get_image_name(image_index: u32) -> *const c_char;
    static bootstrap_port: mach_port_t;
    static mach_task_self_: mach_port_t;
    fn bootstrap_look_up(
        bp: mach_port_t,
        name: *const c_char,
        sp: *mut mach_port_t,
    ) -> kern_return_t;
    fn mach_port_deallocate(task: mach_port_t, name: mach_port_t) -> kern_return_t;
}

/// The longest service name `bootstrap_look_up` takes (`BOOTSTRAP_MAX_NAME_LEN`, with
/// its NUL).
const MAX_SERVICE_NAME: usize = 128;

/// Apply the SBPL profile `profile` to the process (flags 0: the text of a profile, not
/// the name of a built-in one). `Err`: the reason `sandbox_init` gave.
pub(super) fn apply_profile(profile: &str) -> Result<(), String> {
    let profile = CString::new(profile).map_err(|_| "the profile has a NUL byte".to_string())?;
    let mut error: *mut c_char = std::ptr::null_mut();
    // SAFETY: `profile` is NUL-terminated and outlives the call, which copies it;
    // `error` is a valid place for the pointer to the message sandbox_init allocates on
    // failure.
    let ret = unsafe { sandbox_init(profile.as_ptr(), 0, &mut error) };
    if ret == 0 {
        return Ok(());
    }
    if error.is_null() {
        return Err(format!(
            "sandbox_init failed ({ret}): {}",
            io::Error::last_os_error()
        ));
    }
    // SAFETY: on failure, `error` is a NUL-terminated message sandbox_init allocated,
    // which is read once, then freed with sandbox_free_error and not used again.
    let message = unsafe {
        let m = CStr::from_ptr(error).to_string_lossy().into_owned();
        sandbox_free_error(error);
        m
    };
    Err(message)
}

/// The descriptors the process has open, with their kind (`PROX_FDTYPE_*`).
fn open_descriptors() -> io::Result<Vec<libc::proc_fdinfo>> {
    let pid = std::process::id() as c_int;
    let entry = std::mem::size_of::<libc::proc_fdinfo>();
    // Ask for the size, then for a few more than that: the list can grow between calls.
    let null = std::ptr::null_mut();
    clear_errno();
    // SAFETY: with a null buffer and size 0, proc_pidinfo writes nothing and returns
    // the size of the list.
    let size = unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDLISTFDS, 0, null, 0) };
    if let Some(e) = pidinfo_failed(size) {
        return Err(e);
    }
    let mut fds = vec![
        libc::proc_fdinfo {
            proc_fd: 0,
            proc_fdtype: 0,
        };
        usize::try_from(size).unwrap_or(0) / entry + 16
    ];
    let bytes = c_int::try_from(fds.len() * entry).map_err(io::Error::other)?;
    clear_errno();
    // SAFETY: `fds` is an initialised array of `bytes` bytes of proc_fdinfo, the type
    // PROC_PIDLISTFDS writes, and outlives the call.
    let written = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDLISTFDS,
            0,
            fds.as_mut_ptr().cast(),
            bytes,
        )
    };
    if let Some(e) = pidinfo_failed(written) {
        return Err(e);
    }
    fds.truncate(usize::try_from(written).unwrap_or(0) / entry);
    Ok(fds)
}

/// Whether a `proc_pidinfo` call that returned `returned` failed, and why. It returns 0
/// on failure (libproc turns the system call's -1 into 0) and sets errno, but 0 is also
/// an empty answer: errno, cleared before the call ([`clear_errno`]), tells them apart.
fn pidinfo_failed(returned: c_int) -> Option<io::Error> {
    if returned > 0 {
        return None;
    }
    let e = io::Error::last_os_error();
    match e.raw_os_error() {
        Some(0) | None if returned == 0 => None,
        Some(0) | None => Some(io::Error::other(format!(
            "proc_pidinfo returned {returned}"
        ))),
        Some(_) => Some(e),
    }
}

/// Set this thread's errno to 0.
fn clear_errno() {
    // SAFETY: __error returns the address of the calling thread's errno, which is valid
    // and only this thread's for as long as the thread runs.
    unsafe { *libc::__error() = 0 };
}

/// Whether descriptor `fd` is open with close-on-exec, `None` if it isn't open.
fn cloexec(fd: RawFd) -> Option<bool> {
    // SAFETY: F_GETFD only reads the descriptor's flags; an unused number fails with
    // EBADF.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    (flags != -1).then_some(flags & libc::FD_CLOEXEC != 0)
}

/// Whether `info` is a descriptor above standard error, other than `keep`, that the
/// process inherited: a file, socket, pipe or POSIX shared memory or semaphore without
/// close-on-exec. Rust's std and the C library open everything with close-on-exec, so
/// no object in this process owns one of those. Other kinds (kqueues, which libdispatch
/// keeps and the kernel never passes on, and the kernel's own channels) aren't
/// inherited.
fn inherited(info: &libc::proc_fdinfo, keep: &[RawFd]) -> bool {
    let fd = info.proc_fd;
    let kind = matches!(
        info.proc_fdtype as c_int,
        libc::PROX_FDTYPE_VNODE
            | libc::PROX_FDTYPE_SOCKET
            | libc::PROX_FDTYPE_PIPE
            | libc::PROX_FDTYPE_PSHM
            | libc::PROX_FDTYPE_PSEM
    );
    fd > 2 && kind && !keep.contains(&fd) && cloexec(fd) == Some(false)
}

/// Close every descriptor the process inherited ([`inherited`]) except `keep`.
/// Returns how many it closed.
pub(super) fn close_inherited(keep: &[RawFd]) -> io::Result<usize> {
    let mut closed = 0;
    for info in open_descriptors()?.iter().filter(|i| inherited(i, keep)) {
        // SAFETY: an inherited descriptor, which nothing in the process owns (above).
        // close() fails only with EBADF (it is open) or EINTR, after which macOS has
        // closed it anyway.
        unsafe { libc::close(info.proc_fd) };
        closed += 1;
    }
    Ok(closed)
}

/// Whether `fd` is an open descriptor.
pub fn is_open(fd: RawFd) -> bool {
    cloexec(fd).is_some()
}

/// The descriptors the process inherited, other than `keep`: what [`close_inherited`]
/// would close.
pub fn inherited_descriptors(keep: &[RawFd]) -> io::Result<Vec<RawFd>> {
    Ok(open_descriptors()?
        .iter()
        .filter(|i| inherited(i, keep))
        .map(|i| i.proc_fd)
        .collect())
}

/// Clear close-on-exec on `fd`, as on a descriptor a process inherits (for tests).
pub fn clear_cloexec(fd: RawFd) -> io::Result<()> {
    // SAFETY: F_SETFD only changes the descriptor's flags; an unused number fails with
    // EBADF.
    if unsafe { libc::fcntl(fd, libc::F_SETFD, 0) } == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// The paths of the images dyld has loaded: the executable, then its libraries.
pub(super) fn loaded_images() -> Vec<PathBuf> {
    use std::os::unix::ffi::OsStringExt;
    // SAFETY: _dyld_image_count has no preconditions.
    let count = unsafe { _dyld_image_count() };
    let mut images = Vec::with_capacity(count as usize);
    for i in 0..count {
        // SAFETY: `i` is below the count; the name is a NUL-terminated string dyld owns,
        // or null if the image was unloaded since, and is copied at once. Nothing here
        // unloads libraries, and the sandbox is applied before FreeRDP's threads exist.
        let name = unsafe {
            let p = _dyld_get_image_name(i);
            (!p.is_null()).then(|| CStr::from_ptr(p).to_bytes().to_vec())
        };
        if let Some(name) = name {
            images.push(std::ffi::OsString::from_vec(name).into());
        }
    }
    images
}

// ---- the self-test's probes ----
//
// Each asks for one thing the sandbox refuses, and is harmless where it is allowed.

/// The answer to a mach-lookup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lookup {
    /// The service was found (and the right to it given back at once).
    Found,
    /// It wasn't: the error `bootstrap_look_up` returned (`BOOTSTRAP_NOT_PRIVILEGED`,
    /// 1100, when the sandbox refuses; `BOOTSTRAP_UNKNOWN_SERVICE`, 1102, when there is
    /// no such service).
    Failed(kern_return_t),
}

/// Look up the mach service `name` with launchd, as a library does before it talks to
/// a daemon (the keychain's, the pasteboard's, the window server's).
pub fn mach_lookup(name: &str) -> io::Result<Lookup> {
    let name = CString::new(name).map_err(io::Error::other)?;
    if name.as_bytes_with_nul().len() > MAX_SERVICE_NAME {
        return Err(io::Error::from(io::ErrorKind::InvalidInput));
    }
    let mut port: mach_port_t = 0;
    // SAFETY: bootstrap_port is the task's bootstrap port, which libSystem sets before
    // main; `name` is NUL-terminated and no longer than name_t; `port` is a valid place
    // for the send right.
    let kr = unsafe { bootstrap_look_up(bootstrap_port, name.as_ptr(), &mut port) };
    if kr != libc::KERN_SUCCESS {
        return Ok(Lookup::Failed(kr));
    }
    // SAFETY: `port` is the send right the lookup gave this task, released once here.
    unsafe { mach_port_deallocate(mach_task_self_, port) };
    Ok(Lookup::Found)
}

/// Whether a signal could be sent to `pid` (kill with signal 0, which sends nothing).
pub fn signal(pid: i32) -> io::Result<()> {
    // SAFETY: signal 0 checks permission and sends nothing.
    if unsafe { libc::kill(pid, 0) } == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Reads process `pid`'s arguments and environment (`kern.procargs2`), which a process
/// of the same user may read (what `ps -E` shows), and returns how many bytes it got.
/// It reads them, not only their size: the sandbox may not count a query for the size
/// alone (no buffer) as a read.
pub fn process_arguments(pid: i32) -> io::Result<usize> {
    let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
    let mut size: libc::size_t = 0;
    // SAFETY: with a null old buffer, sysctl only writes the size it would need into
    // `size`; `mib` holds the three numbers passed, and nothing is set (null, 0).
    let ret = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            mib.len() as libc::c_uint,
            std::ptr::null_mut(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if ret == -1 {
        return Err(io::Error::last_os_error());
    }
    let mut buf = vec![0u8; size];
    let mut got = buf.len();
    // SAFETY: `buf` is `got` writable bytes, and sysctl writes at most `got` bytes into
    // it, then the number it wrote into `got`; `mib` as above, and nothing is set.
    let ret = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            mib.len() as libc::c_uint,
            buf.as_mut_ptr().cast(),
            &mut got,
            std::ptr::null_mut(),
            0,
        )
    };
    if ret == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(got)
}
