// SPDX-License-Identifier: Apache-2.0
//! The system calls that neither std nor rustix wraps: landlock's three, closing
//! descriptors nothing owns, and the self-test's probes. Every `unsafe` block of the
//! crate is here; the other modules are safe code.
#![allow(unsafe_code)]

use std::io;
use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};

use libc::{c_long, pid_t};

/// A raw system call's result: `Err` with `errno` when it returned -1.
fn check(ret: c_long) -> io::Result<c_long> {
    if ret < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(ret)
    }
}

// ---- landlock (include/uapi/linux/landlock.h) ----

const LANDLOCK_CREATE_RULESET_VERSION: c_long = 1 << 0;
const LANDLOCK_RULE_PATH_BENEATH: c_long = 1;

/// `struct landlock_ruleset_attr` as of ABI 6. Older kernels accept it as long as the
/// fields they don't know are zero (the kernel's `copy_struct_from_user`).
#[repr(C)]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(super) struct RulesetAttr {
    pub handled_access_fs: u64,
    /// ABI 4.
    pub handled_access_net: u64,
    /// ABI 6.
    pub scoped: u64,
}

/// `struct landlock_path_beneath_attr`, which the kernel declares packed.
#[repr(C, packed)]
struct PathBeneathAttr {
    allowed_access: u64,
    parent_fd: i32,
}

/// The kernel's landlock ABI version. `Err` when landlock isn't built in (`ENOSYS`), is
/// turned off at boot (`EOPNOTSUPP`), or a seccomp filter around this process refuses
/// the call (a container's, often `EPERM`).
pub(super) fn landlock_abi() -> io::Result<u32> {
    // SAFETY: with a null attribute, size 0 and LANDLOCK_CREATE_RULESET_VERSION, the
    // kernel reads nothing and only returns its ABI version.
    let ret = unsafe {
        libc::syscall(
            libc::SYS_landlock_create_ruleset,
            std::ptr::null::<RulesetAttr>(),
            0 as libc::size_t,
            LANDLOCK_CREATE_RULESET_VERSION,
        )
    };
    check(ret).map(|v| v as u32)
}

/// A new ruleset handling the given accesses.
pub(super) fn landlock_create_ruleset(attr: &RulesetAttr) -> io::Result<OwnedFd> {
    // SAFETY: `attr` points to an initialised RulesetAttr of the size passed, which the
    // kernel copies before returning.
    let ret = unsafe {
        libc::syscall(
            libc::SYS_landlock_create_ruleset,
            attr as *const RulesetAttr,
            std::mem::size_of::<RulesetAttr>() as libc::size_t,
            0 as c_long,
        )
    };
    let fd = check(ret)? as RawFd;
    // SAFETY: on success the kernel returned a new descriptor, which nothing else owns.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// Allow `allowed` beneath the file or folder `parent` (an `O_PATH` descriptor).
pub(super) fn landlock_add_path_rule(
    ruleset: BorrowedFd<'_>,
    parent: BorrowedFd<'_>,
    allowed: u64,
) -> io::Result<()> {
    let attr = PathBeneathAttr {
        allowed_access: allowed,
        parent_fd: parent.as_raw_fd(),
    };
    // SAFETY: `attr` lives until the call returns (the kernel copies it), and both
    // descriptors are open for that long (they are borrowed).
    let ret = unsafe {
        libc::syscall(
            libc::SYS_landlock_add_rule,
            ruleset.as_raw_fd() as c_long,
            LANDLOCK_RULE_PATH_BENEATH,
            &attr as *const PathBeneathAttr,
            0 as c_long,
        )
    };
    check(ret).map(drop)
}

/// Enforce the ruleset on the calling thread (and the threads it starts later).
pub(super) fn landlock_restrict_self(ruleset: BorrowedFd<'_>) -> io::Result<()> {
    // SAFETY: the descriptor is open (borrowed); the call only changes the calling
    // thread's credentials and touches no memory.
    let ret = unsafe {
        libc::syscall(
            libc::SYS_landlock_restrict_self,
            ruleset.as_raw_fd() as c_long,
            0 as c_long,
        )
    };
    check(ret).map(drop)
}

// ---- descriptors ----

/// Close every descriptor above standard error that this process inherited (it has no
/// close-on-exec flag) and that isn't in `keep`, and return how many were closed.
///
/// A descriptor without the flag was inherited across `execve` (which closes the ones
/// with it), and Rust's std opens every descriptor with the flag, so no object in the
/// process owns one of these unless the program cleared the flag itself: [`apply`]
/// (super::apply) asks its caller to list such descriptors in `keep_fds`.
pub(super) fn close_inherited(keep: &[RawFd]) -> io::Result<usize> {
    // Read the whole list before closing anything: the listing's own descriptor is in
    // it (with close-on-exec), closed when the iterator ends.
    let mut open = Vec::new();
    for entry in std::fs::read_dir("/proc/self/fd")? {
        if let Some(fd) = entry?
            .file_name()
            .to_str()
            .and_then(|n| n.parse::<RawFd>().ok())
        {
            open.push(fd);
        }
    }
    let mut closed = 0;
    for fd in open {
        if fd <= 2 || keep.contains(&fd) {
            continue;
        }
        // SAFETY: F_GETFD only reads the descriptor's flags; a number that is no longer
        // open (the listing's) fails with EBADF.
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
        if flags == -1 || flags & libc::FD_CLOEXEC != 0 {
            continue;
        }
        // SAFETY: an inherited descriptor, which nothing in the process owns (above).
        // close() fails only with EBADF (it is open) or EINTR/EIO, after which Linux has
        // closed it anyway.
        unsafe { libc::close(fd) };
        closed += 1;
    }
    Ok(closed)
}

/// Whether `fd` is an open descriptor.
pub fn is_open(fd: RawFd) -> bool {
    // SAFETY: F_GETFD only reads the descriptor's flags; an unused number fails with
    // EBADF.
    unsafe { libc::fcntl(fd, libc::F_GETFD) != -1 }
}

// ---- the self-test's probes ----
//
// Each makes one system call the sandbox refuses, with arguments that make it harmless
// where it is allowed: no pointer into this process's memory that the kernel would
// write through, nothing created that outlives the call.

const PTRACE_CONT: c_long = 7;
const PTRACE_SEIZE: c_long = 0x4206;

/// `ptrace(PTRACE_SEIZE, pid)`: attach to `pid` without stopping it. Where it is
/// allowed, the target stays attached until this process exits.
pub fn ptrace_seize(pid: pid_t) -> io::Result<()> {
    // SAFETY: SEIZE with addr and data 0 reads and writes no memory.
    check(unsafe { libc::syscall(libc::SYS_ptrace, PTRACE_SEIZE, pid as c_long, 0, 0) }).map(drop)
}

/// `ptrace(PTRACE_CONT, pid)` on a process this one doesn't trace: `ESRCH` where
/// ptrace is allowed at all, `EPERM` where seccomp refuses it.
pub fn ptrace_cont(pid: pid_t) -> io::Result<()> {
    // SAFETY: CONT with signal 0 reads and writes no memory, and fails (ESRCH) on a
    // process that isn't this one's tracee.
    check(unsafe { libc::syscall(libc::SYS_ptrace, PTRACE_CONT, pid as c_long, 0, 0) }).map(drop)
}

/// `process_vm_readv` of eight bytes at address 0 of `pid`: `EFAULT` where the kernel
/// allows reading that process's memory, `EPERM` where it doesn't.
pub fn read_process_memory(pid: pid_t) -> io::Result<()> {
    let mut buf = [0u8; 8];
    let local = libc::iovec {
        iov_base: buf.as_mut_ptr().cast(),
        iov_len: buf.len(),
    };
    let remote = libc::iovec {
        iov_base: std::ptr::null_mut(),
        iov_len: buf.len(),
    };
    // SAFETY: `local` describes `buf`, which outlives the call; `remote` is an address
    // in the other process, which the kernel checks.
    check(unsafe {
        libc::syscall(
            libc::SYS_process_vm_readv,
            pid as c_long,
            &local as *const libc::iovec,
            1 as c_long,
            &remote as *const libc::iovec,
            1 as c_long,
            0 as c_long,
        )
    })
    .map(drop)
}

/// `unshare(CLONE_NEWUSER)`. Where it is allowed, this process moves to a new user
/// namespace.
pub fn unshare_user_namespace() -> io::Result<()> {
    // SAFETY: unshare changes the calling thread's namespaces and credentials; it
    // touches no memory.
    check(unsafe { libc::syscall(libc::SYS_unshare, libc::CLONE_NEWUSER as c_long) }).map(drop)
}

/// `clone(CLONE_NEWUSER | CLONE_FS)`, a combination the kernel refuses (`EINVAL`)
/// after seccomp has let it through: `EPERM` means seccomp stopped it.
pub fn clone_user_namespace() -> io::Result<()> {
    let flags = (libc::CLONE_NEWUSER | libc::CLONE_FS | libc::SIGCHLD) as c_long;
    // SAFETY: the kernel rejects CLONE_NEWUSER with CLONE_FS before creating anything
    // (kernel/fork.c, copy_process), so no second process or thread comes back from
    // this call; the other arguments are null.
    check(unsafe { libc::syscall(libc::SYS_clone, flags, 0, 0, 0, 0) }).map(drop)
}

/// `clone3` with no arguments: `EINVAL` from the kernel, `ENOSYS` from the sandbox's
/// filter (which glibc takes as "use clone").
pub fn clone3_empty() -> io::Result<()> {
    // SAFETY: with size 0 the kernel refuses the call (EINVAL) before reading anything
    // or creating a process.
    check(unsafe { libc::syscall(libc::SYS_clone3, std::ptr::null::<u8>(), 0 as c_long) }).map(drop)
}

/// `keyctl(KEYCTL_GET_KEYRING_ID, KEY_SPEC_SESSION_KEYRING, 0)`: the session keyring's
/// ID, without creating one.
pub fn session_keyring() -> io::Result<()> {
    const KEYCTL_GET_KEYRING_ID: c_long = 0;
    const KEY_SPEC_SESSION_KEYRING: c_long = -3;
    // SAFETY: this keyctl operation returns a number and touches no memory.
    check(unsafe {
        libc::syscall(
            libc::SYS_keyctl,
            KEYCTL_GET_KEYRING_ID,
            KEY_SPEC_SESSION_KEYRING,
            0,
        )
    })
    .map(drop)
}

/// `io_uring_setup(1, NULL)`: `EFAULT` where io_uring is allowed.
pub fn io_uring_setup() -> io::Result<()> {
    // SAFETY: with a null parameter pointer the kernel fails the copy (EFAULT) and
    // creates nothing.
    check(unsafe { libc::syscall(libc::SYS_io_uring_setup, 1 as c_long, 0 as c_long) }).map(drop)
}

/// `perf_event_open(NULL, …)`: `EFAULT` where it is allowed.
pub fn perf_event_open() -> io::Result<()> {
    // SAFETY: with a null attribute pointer the kernel fails the copy (EFAULT) and
    // creates nothing.
    check(unsafe { libc::syscall(libc::SYS_perf_event_open, 0 as c_long, 0, -1, -1, 0) }).map(drop)
}

/// `bpf(BPF_PROG_LOAD, NULL, 0)`: `EPERM` or `EFAULT`/`EINVAL` where it is allowed,
/// depending on `kernel.unprivileged_bpf_disabled`.
pub fn bpf() -> io::Result<()> {
    const BPF_PROG_LOAD: c_long = 5;
    // SAFETY: with a null attribute and size 0 the kernel loads nothing.
    check(unsafe { libc::syscall(libc::SYS_bpf, BPF_PROG_LOAD, 0 as c_long, 0 as c_long) })
        .map(drop)
}

/// `userfaultfd(O_CLOEXEC | UFFD_USER_MODE_ONLY)`. Where it is allowed, the descriptor
/// it returns is closed again.
pub fn userfaultfd() -> io::Result<()> {
    const UFFD_USER_MODE_ONLY: c_long = 1;
    // SAFETY: creates a descriptor and touches no memory.
    let fd = check(unsafe {
        libc::syscall(
            libc::SYS_userfaultfd,
            libc::O_CLOEXEC as c_long | UFFD_USER_MODE_ONLY,
        )
    })?;
    // SAFETY: the kernel returned a new descriptor, which nothing else owns.
    drop(unsafe { OwnedFd::from_raw_fd(fd as RawFd) });
    Ok(())
}

/// `personality(persona)`: 0xffffffff only reads it.
pub fn personality(persona: u32) -> io::Result<u32> {
    // SAFETY: personality changes how programs this process executes later are laid
    // out; it touches no memory.
    check(unsafe { libc::syscall(libc::SYS_personality, persona as c_long) }).map(|p| p as u32)
}

/// `ioctl(fd, TIOCSTI, &byte)`: the byte a terminal would receive as typed. `cmd` is
/// `TIOCSTI` with any upper 32 bits, as a program bypassing the filter would pass it
/// (the kernel uses the low 32); any other command is refused with `EINVAL` before the
/// call, since another could read or write more than the one byte. On a descriptor
/// that isn't a terminal, `ENOTTY`.
pub fn ioctl_byte(fd: BorrowedFd<'_>, cmd: u64) -> io::Result<()> {
    if cmd & 0xffff_ffff != super::probe::TIOCSTI {
        return Err(io::Error::from_raw_os_error(libc::EINVAL));
    }
    let byte: u8 = b' ';
    // SAFETY: `cmd` is TIOCSTI (checked above), for which the kernel reads one byte
    // through the pointer, from `byte`, which outlives the call. `cmd` goes in a full
    // register; the kernel uses its low 32 bits.
    check(unsafe {
        libc::syscall(
            libc::SYS_ioctl,
            fd.as_raw_fd() as c_long,
            cmd as c_long,
            &byte as *const u8,
        )
    })
    .map(drop)
}

/// Listen on a TCP socket without binding it first, so that the kernel picks the port
/// (autobind), and return the listener.
pub fn listen_tcp_unbound() -> io::Result<std::net::TcpListener> {
    let flags = libc::SOCK_STREAM | libc::SOCK_CLOEXEC;
    // SAFETY: socket() takes no pointers.
    let fd = check(unsafe { libc::socket(libc::AF_INET, flags, 0) } as c_long)?;
    // SAFETY: `fd` is the socket just created, which nothing else owns.
    let fd = unsafe { OwnedFd::from_raw_fd(fd as RawFd) };
    // SAFETY: listen() takes no pointers; `fd` is open.
    check(unsafe { libc::listen(fd.as_raw_fd(), 1) } as c_long)?;
    Ok(std::net::TcpListener::from(fd))
}

/// `getpid` through the x32 system call table (on x86_64): only an exploit would use
/// it, and the sandbox kills the process for it.
#[cfg(target_arch = "x86_64")]
pub fn x32_getpid() -> io::Result<()> {
    const X32_SYSCALL_BIT: c_long = 0x4000_0000;
    // SAFETY: getpid touches no memory, whichever table it goes through; without x32
    // support the kernel answers ENOSYS.
    check(unsafe { libc::syscall(X32_SYSCALL_BIT | libc::SYS_getpid) }).map(drop)
}

#[cfg(test)]
mod tests {
    use std::os::fd::AsFd;

    use super::*;

    #[test]
    fn ioctl_byte_runs_only_tiocsti() {
        let null = std::fs::File::open("/dev/null").unwrap();
        const FIONREAD: u64 = 0x541b; // writes an int through its pointer
        let e = ioctl_byte(null.as_fd(), FIONREAD).unwrap_err();
        assert_eq!(e.raw_os_error(), Some(libc::EINVAL));
        // TIOCSTI itself reaches the kernel: /dev/null isn't a terminal.
        for cmd in [
            super::super::probe::TIOCSTI,
            super::super::probe::TIOCSTI | 1 << 32,
        ] {
            let e = ioctl_byte(null.as_fd(), cmd).unwrap_err();
            assert_eq!(e.raw_os_error(), Some(libc::ENOTTY), "{cmd:#x}");
        }
    }
}
