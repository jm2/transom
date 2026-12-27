// SPDX-License-Identifier: Apache-2.0
//! The seccomp filter: system calls a session never makes and an exploit would want.
//!
//! It is a deny list: everything else stays allowed, since FreeRDP, FFmpeg, OpenSSL,
//! glibc and the audio and smart card libraries make a wide and changing set of calls.
//! A refused call fails with `EPERM`, which libraries that probe for a feature take as
//! "not available" (`clone3` gets `ENOSYS`, so that glibc creates threads with `clone`).
//! System calls from another architecture's table (x86's `int 0x80`, x32 on x86_64)
//! kill the process: nothing in the engine makes them, and the deny list is written
//! for the native table.

use std::collections::BTreeMap;

use libc::c_long;
use seccompiler::{
    BpfProgram, SeccompAction, SeccompCmpArgLen, SeccompCmpOp, SeccompCondition, SeccompFilter,
    SeccompRule, TargetArch, sock_filter,
};

use super::{Error, Policy};

/// Always refused.
const DENIED: &[(c_long, &str)] = &[
    // Reaching into other processes: tracing them, reading or writing their memory,
    // taking their descriptors.
    (libc::SYS_ptrace, "ptrace"),
    (libc::SYS_process_vm_readv, "process_vm_readv"),
    (libc::SYS_process_vm_writev, "process_vm_writev"),
    (libc::SYS_pidfd_getfd, "pidfd_getfd"),
    // Kernel interfaces with a record of privilege escalations, which a session doesn't
    // use. io_uring also performs file and socket operations without system calls a
    // filter could see.
    (libc::SYS_bpf, "bpf"),
    (libc::SYS_perf_event_open, "perf_event_open"),
    (libc::SYS_userfaultfd, "userfaultfd"),
    (libc::SYS_io_uring_setup, "io_uring_setup"),
    (libc::SYS_io_uring_enter, "io_uring_enter"),
    (libc::SYS_io_uring_register, "io_uring_register"),
    // Namespaces: a new user namespace would make the process root in it, with the
    // kernel's namespaced interfaces to attack.
    (libc::SYS_unshare, "unshare"),
    (libc::SYS_setns, "setns"),
    // Mounts (possible only in a new user namespace, refused above anyway).
    (libc::SYS_mount, "mount"),
    (libc::SYS_umount2, "umount2"),
    (libc::SYS_pivot_root, "pivot_root"),
    (libc::SYS_chroot, "chroot"),
    (libc::SYS_open_tree, "open_tree"),
    (libc::SYS_move_mount, "move_mount"),
    (libc::SYS_fsopen, "fsopen"),
    (libc::SYS_fsconfig, "fsconfig"),
    (libc::SYS_fsmount, "fsmount"),
    (libc::SYS_fspick, "fspick"),
    (libc::SYS_mount_setattr, "mount_setattr"),
    // Replacing the kernel or loading modules (privileged anyway).
    (libc::SYS_kexec_load, "kexec_load"),
    (libc::SYS_kexec_file_load, "kexec_file_load"),
    (libc::SYS_init_module, "init_module"),
    (libc::SYS_finit_module, "finit_module"),
    (libc::SYS_delete_module, "delete_module"),
    // System V IPC and POSIX message queues: other programs' shared memory segments,
    // semaphores and queues that aren't restricted to their owner, which no file
    // permission or landlock rule covers. FreeRDP uses none.
    (libc::SYS_shmget, "shmget"),
    (libc::SYS_shmat, "shmat"),
    (libc::SYS_shmctl, "shmctl"),
    (libc::SYS_msgget, "msgget"),
    (libc::SYS_msgsnd, "msgsnd"),
    (libc::SYS_msgrcv, "msgrcv"),
    (libc::SYS_msgctl, "msgctl"),
    (libc::SYS_semget, "semget"),
    (libc::SYS_semop, "semop"),
    (libc::SYS_semtimedop, "semtimedop"),
    (libc::SYS_semctl, "semctl"),
    (libc::SYS_mq_open, "mq_open"),
    (libc::SYS_mq_unlink, "mq_unlink"),
    // Accepting connections: a client never does. Landlock's TCP rule (ABI 4) refuses
    // binding a port, but listening on an unbound socket binds one the kernel picks,
    // on every interface, without asking it.
    (libc::SYS_listen, "listen"),
];

/// The kernel keyring: the user's keys (Kerberos tickets in a `KEYRING:` cache, disk
/// encryption and NFS keys), unless the policy allows it.
const KEYRING: &[(c_long, &str)] = &[
    (libc::SYS_keyctl, "keyctl"),
    (libc::SYS_add_key, "add_key"),
    (libc::SYS_request_key, "request_key"),
];

/// clone() flags that create namespaces (refused, as unshare is).
const NAMESPACE_FLAGS: &[libc::c_int] = &[
    libc::CLONE_NEWNS,
    libc::CLONE_NEWCGROUP,
    libc::CLONE_NEWUTS,
    libc::CLONE_NEWIPC,
    libc::CLONE_NEWUSER,
    libc::CLONE_NEWPID,
    libc::CLONE_NEWNET,
];

/// ioctls that type into a terminal (`TIOCSTI`) or drive the Linux console
/// (`TIOCLINUX`, which can also copy and paste): on standard error, when Transom was
/// started from a terminal, the first would run commands as the user.
const TIOCSTI: u64 = 0x5412;
const TIOCLINUX: u64 = 0x541c;

/// personality(): reading it (0xffffffff) and the default (PER_LINUX). Others turn off
/// address randomisation or make data executable for the programs a process runs.
const PERSONALITY_QUERY: u64 = 0xffff_ffff;
const PER_LINUX: u64 = 0;

/// The bits of socket()'s and socketpair()'s type argument that hold the type (the
/// kernel's SOCK_TYPE_MASK); SOCK_NONBLOCK and SOCK_CLOEXEC are above them.
const SOCK_TYPE_MASK: u64 = 0xf;

const AUDIT_ARCH_X86_64: u32 = 0xc000_003e;
const X32_SYSCALL_BIT: u32 = 0x4000_0000;

fn eq(arg: u8, len: SeccompCmpArgLen, value: u64) -> SeccompCondition {
    SeccompCondition::new(arg, len, SeccompCmpOp::Eq, value).expect("argument index is 0..6")
}

fn rule(conditions: Vec<SeccompCondition>) -> SeccompRule {
    SeccompRule::new(conditions).expect("a rule has conditions")
}

/// The deny list for `policy`, by system call number.
fn rules(policy: &Policy) -> BTreeMap<i64, Vec<SeccompRule>> {
    let mut rules = BTreeMap::new();
    let mut deny = |list: &[(c_long, &str)]| {
        for (nr, _) in list {
            // No conditions: always matches.
            rules.insert(*nr, Vec::new());
        }
    };
    deny(DENIED);
    if !policy.kernel_keyring {
        deny(KEYRING);
    }
    // Any namespace flag: one rule per flag (the rules of a system call are alternatives).
    rules.insert(
        libc::SYS_clone,
        NAMESPACE_FLAGS
            .iter()
            .map(|&flag| {
                let flag = flag as u64;
                rule(vec![
                    SeccompCondition::new(
                        0,
                        SeccompCmpArgLen::Qword,
                        SeccompCmpOp::MaskedEq(flag),
                        flag,
                    )
                    .expect("argument index is 0..6"),
                ])
            })
            .collect(),
    );
    // The command is an unsigned int: compare its low 32 bits only, as the kernel uses
    // them (a full-width compare is what let TIOCSTI | 1 << 32 through Flatpak's filter,
    // CVE-2019-10063).
    rules.insert(
        libc::SYS_ioctl,
        [TIOCSTI, TIOCLINUX]
            .iter()
            .map(|&cmd| rule(vec![eq(1, SeccompCmpArgLen::Dword, cmd)]))
            .collect(),
    );
    rules.insert(
        libc::SYS_personality,
        vec![rule(vec![
            SeccompCondition::new(0, SeccompCmpArgLen::Dword, SeccompCmpOp::Ne, PER_LINUX)
                .expect("argument index is 0..6"),
            SeccompCondition::new(
                0,
                SeccompCmpArgLen::Dword,
                SeccompCmpOp::Ne,
                PERSONALITY_QUERY,
            )
            .expect("argument index is 0..6"),
        ])],
    );
    // No device needs a UNIX socket: refuse creating one, which is what keeps the session
    // bus, the display and every other socket in $XDG_RUNTIME_DIR out of reach on
    // kernels whose landlock can't restrict connecting to them (before ABI 9). A
    // socketpair() of stream or seqpacket sockets stays allowed: those are connected to
    // each other for good. A datagram pair is refused too: either end can connect() to
    // another socket, or sendto() one by path (journald's, syslog's).
    if policy.unix_sockets.is_empty() {
        rules.insert(
            libc::SYS_socket,
            vec![rule(vec![eq(
                0,
                SeccompCmpArgLen::Dword,
                libc::AF_UNIX as u64,
            )])],
        );
        rules.insert(
            libc::SYS_socketpair,
            vec![rule(vec![
                eq(0, SeccompCmpArgLen::Dword, libc::AF_UNIX as u64),
                // The type without SOCK_NONBLOCK and SOCK_CLOEXEC, which share its word.
                SeccompCondition::new(
                    1,
                    SeccompCmpArgLen::Dword,
                    SeccompCmpOp::MaskedEq(SOCK_TYPE_MASK),
                    libc::SOCK_DGRAM as u64,
                )
                .expect("argument index is 0..6"),
            ])],
        );
    }
    rules
}

/// The architecture this crate has a filter for, if it is the one it runs on.
pub(super) fn arch() -> Option<TargetArch> {
    match std::env::consts::ARCH {
        "x86_64" => Some(TargetArch::x86_64),
        "aarch64" => Some(TargetArch::aarch64),
        _ => None,
    }
}

/// The programs to install, in order: the deny list (`EPERM`), then `clone3` (`ENOSYS`).
/// Seccomp runs every filter a process has and keeps the strictest answer.
pub(super) fn programs(policy: &Policy, arch: TargetArch) -> Result<Vec<BpfProgram>, Error> {
    let compile = |rules, errno: i32| -> Result<BpfProgram, Error> {
        let filter = SeccompFilter::new(
            rules,
            SeccompAction::Allow,
            SeccompAction::Errno(errno as u32),
            arch,
        )
        .map_err(|e| Error::Seccomp(e.to_string()))?;
        BpfProgram::try_from(filter).map_err(|e| Error::Seccomp(e.to_string()))
    };
    let mut deny = compile(rules(policy), libc::EPERM)?;
    if arch == TargetArch::x86_64 {
        deny.splice(0..0, x32_guard());
    }
    let clone3 = compile(
        BTreeMap::from([(libc::SYS_clone3, Vec::new())]),
        libc::ENOSYS,
    )?;
    Ok(vec![deny, clone3])
}

/// Kills the process for an x32 system call (x86_64's second table, numbered from
/// 0x40000000 under the same architecture as native calls). Placed in front of
/// seccompiler's program, it falls through to that program's own architecture check
/// for everything else, which kills the process for x86 (32-bit) calls.
fn x32_guard() -> Vec<sock_filter> {
    const LD_W_ABS: u16 = (libc::BPF_LD | libc::BPF_W | libc::BPF_ABS) as u16;
    const JEQ_K: u16 = (libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K) as u16;
    const JGE_K: u16 = (libc::BPF_JMP | libc::BPF_JGE | libc::BPF_K) as u16;
    const RET_K: u16 = (libc::BPF_RET | libc::BPF_K) as u16;
    let ins = |code, jt, jf, k| sock_filter { code, jt, jf, k };
    vec![
        // seccomp_data.arch
        ins(LD_W_ABS, 0, 0, 4),
        // Not x86_64: on to seccompiler's check (instruction 5).
        ins(JEQ_K, 0, 3, AUDIT_ARCH_X86_64),
        // seccomp_data.nr
        ins(LD_W_ABS, 0, 0, 0),
        ins(JGE_K, 0, 1, X32_SYSCALL_BIT),
        ins(RET_K, 0, 0, libc::SECCOMP_RET_KILL_PROCESS),
    ]
}

/// Install the filters on the calling thread (`no_new_privs` must be set).
pub(super) fn install(programs: &[BpfProgram]) -> Result<(), Error> {
    for program in programs {
        seccompiler::apply_filter(program).map_err(|e| Error::Seccomp(e.to_string()))?;
    }
    Ok(())
}

/// The names of what the filter refuses, for documentation and the self-test.
pub fn denied_system_calls(policy: &Policy) -> Vec<&'static str> {
    let mut names: Vec<_> = DENIED.iter().map(|(_, n)| *n).collect();
    if !policy.kernel_keyring {
        names.extend(KEYRING.iter().map(|(_, n)| *n));
    }
    names
}

#[cfg(test)]
mod tests {
    //! The filters, run on a small BPF interpreter: what the kernel would answer for
    //! each call, without installing anything.
    use super::*;

    const RET_ALLOW: u32 = libc::SECCOMP_RET_ALLOW;
    const EPERM: u32 = libc::SECCOMP_RET_ERRNO | libc::EPERM as u32;
    const ENOSYS: u32 = libc::SECCOMP_RET_ERRNO | libc::ENOSYS as u32;
    const KILL: u32 = libc::SECCOMP_RET_KILL_PROCESS;
    const AUDIT_ARCH_AARCH64: u32 = 0xc000_00b7;
    const AUDIT_ARCH_I386: u32 = 0x4000_0003;
    const AUDIT_ARCH_ARM: u32 = 0x4000_0028;

    /// struct seccomp_data, laid out as the kernel passes it (little-endian).
    fn data(arch: u32, nr: u32, args: [u64; 6]) -> Vec<u8> {
        let mut d = Vec::with_capacity(64);
        d.extend(nr.to_le_bytes());
        d.extend(arch.to_le_bytes());
        d.extend(0u64.to_le_bytes()); // instruction pointer
        for a in args {
            d.extend(a.to_le_bytes());
        }
        d
    }

    /// Classic BPF as seccomp runs it: the instructions seccompiler and x32_guard emit.
    fn run(prog: &[sock_filter], data: &[u8]) -> u32 {
        let (mut a, mut pc) = (0u32, 0usize);
        loop {
            let i = &prog[pc];
            pc += 1;
            let jump = |cond: bool, pc: &mut usize| *pc += if cond { i.jt } else { i.jf } as usize;
            match i.code {
                0x20 => {
                    let k = i.k as usize;
                    a = u32::from_le_bytes(data[k..k + 4].try_into().unwrap());
                }
                0x54 => a &= i.k,                    // ALU AND K
                0x05 => pc += i.k as usize,          // JA
                0x15 => jump(a == i.k, &mut pc),     // JEQ K
                0x25 => jump(a > i.k, &mut pc),      // JGT K
                0x35 => jump(a >= i.k, &mut pc),     // JGE K
                0x45 => jump(a & i.k != 0, &mut pc), // JSET K
                0x06 => return i.k,                  // RET K
                code => panic!("instruction {code:#x} not interpreted"),
            }
        }
    }

    /// What the kernel answers: the strictest of the filters' answers.
    fn verdict(programs: &[BpfProgram], arch: u32, nr: c_long, args: [u64; 6]) -> u32 {
        let d = data(arch, nr as u32, args);
        let answers: Vec<u32> = programs.iter().map(|p| run(p, &d)).collect();
        // Precedence: KILL_PROCESS > ... > ERRNO > ... > ALLOW; between two ERRNOs the
        // more recent filter's wins, which never matters here (they don't overlap).
        *answers
            .iter()
            .find(|&&r| r == KILL)
            .or_else(|| {
                answers
                    .iter()
                    .find(|&&r| r & 0xffff_0000 == libc::SECCOMP_RET_ERRNO)
            })
            .unwrap_or(&RET_ALLOW)
    }

    /// The host's architecture: the filter uses libc's system call numbers, which are
    /// the target's, so each architecture is checked on its own CI machine.
    fn host() -> (TargetArch, u32) {
        let target = arch().expect("x86_64 or aarch64");
        let audit = if target == TargetArch::x86_64 {
            AUDIT_ARCH_X86_64
        } else {
            AUDIT_ARCH_AARCH64
        };
        (target, audit)
    }

    fn nr(name: &str) -> c_long {
        match name {
            "read" => libc::SYS_read,
            "openat" => libc::SYS_openat,
            "socket" => libc::SYS_socket,
            "socketpair" => libc::SYS_socketpair,
            "ioctl" => libc::SYS_ioctl,
            "clone" => libc::SYS_clone,
            "clone3" => libc::SYS_clone3,
            "personality" => libc::SYS_personality,
            "seccomp" => libc::SYS_seccomp,
            "prctl" => libc::SYS_prctl,
            _ => DENIED
                .iter()
                .chain(KEYRING)
                .find(|(_, n)| *n == name)
                .map(|(nr, _)| *nr)
                .unwrap_or_else(|| panic!("{name}")),
        }
    }

    fn check(policy: &Policy, f: impl Fn(&dyn Fn(&str, [u64; 6]) -> u32)) {
        let (target, audit) = host();
        let programs = programs(policy, target).unwrap();
        f(&|name: &str, args| verdict(&programs, audit, nr(name), args));
    }

    const NONE: [u64; 6] = [0; 6];

    #[test]
    fn the_deny_list_is_refused_with_eperm() {
        check(&Policy::default(), |v| {
            for name in [
                "ptrace",
                "process_vm_readv",
                "process_vm_writev",
                "pidfd_getfd",
                "bpf",
                "perf_event_open",
                "userfaultfd",
                "io_uring_setup",
                "unshare",
                "setns",
                "mount",
                "keyctl",
                "add_key",
                "request_key",
                "shmat",
                "init_module",
                "kexec_file_load",
                "listen",
            ] {
                assert_eq!(v(name, NONE), EPERM, "{name}");
            }
        });
    }

    #[test]
    fn ordinary_calls_are_allowed() {
        check(&Policy::default(), |v| {
            for name in ["read", "openat", "socketpair", "seccomp", "prctl"] {
                assert_eq!(v(name, NONE), RET_ALLOW, "{name}");
            }
            assert_eq!(
                v("socket", [libc::AF_INET as u64, 1, 0, 0, 0, 0]),
                RET_ALLOW
            );
            assert_eq!(
                v("socket", [libc::AF_INET6 as u64, 2, 0, 0, 0, 0]),
                RET_ALLOW
            );
            assert_eq!(
                v("socket", [libc::AF_NETLINK as u64, 3, 0, 0, 0, 0]),
                RET_ALLOW
            );
            const FIONBIO: u64 = 0x5421;
            assert_eq!(v("ioctl", [0, FIONBIO, 0, 0, 0, 0]), RET_ALLOW);
        });
    }

    #[test]
    fn threads_but_not_namespaces() {
        let thread = (libc::CLONE_VM
            | libc::CLONE_FS
            | libc::CLONE_FILES
            | libc::CLONE_SIGHAND
            | libc::CLONE_THREAD
            | libc::CLONE_SYSVSEM
            | libc::CLONE_SETTLS
            | libc::CLONE_PARENT_SETTID
            | libc::CLONE_CHILD_CLEARTID) as u64;
        let fork = libc::SIGCHLD as u64;
        check(&Policy::default(), |v| {
            assert_eq!(v("clone", [thread, 0, 0, 0, 0, 0]), RET_ALLOW);
            assert_eq!(v("clone", [fork, 0, 0, 0, 0, 0]), RET_ALLOW);
            for flag in NAMESPACE_FLAGS {
                let flags = fork | *flag as u64;
                assert_eq!(v("clone", [flags, 0, 0, 0, 0, 0]), EPERM, "{flag:#x}");
            }
            // glibc falls back to clone() on ENOSYS.
            assert_eq!(v("clone3", NONE), ENOSYS);
        });
    }

    #[test]
    fn unix_sockets_only_when_a_device_needs_them() {
        let unix = [libc::AF_UNIX as u64, 1, 0, 0, 0, 0];
        let pair = |ty: i32| [libc::AF_UNIX as u64, ty as u64, 0, 0, 0, 0];
        let flags = libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK;
        check(&Policy::default(), |v| {
            assert_eq!(v("socket", unix), EPERM);
            // A datagram pair can reach other sockets; stream and seqpacket pairs can't.
            assert_eq!(v("socketpair", pair(libc::SOCK_DGRAM)), EPERM);
            assert_eq!(v("socketpair", pair(libc::SOCK_DGRAM | flags)), EPERM);
            assert_eq!(v("socketpair", pair(libc::SOCK_STREAM)), RET_ALLOW);
            assert_eq!(v("socketpair", pair(libc::SOCK_STREAM | flags)), RET_ALLOW);
            assert_eq!(v("socketpair", pair(libc::SOCK_SEQPACKET)), RET_ALLOW);
        });
        let audio = Policy {
            unix_sockets: vec!["/run/user/1000/pulse/native".into()],
            ..Policy::default()
        };
        check(&audio, |v| {
            assert_eq!(v("socket", unix), RET_ALLOW);
            assert_eq!(v("socketpair", pair(libc::SOCK_DGRAM)), RET_ALLOW);
        });
    }

    #[test]
    fn the_kernel_keyring_only_when_allowed() {
        let kerberos = Policy {
            kernel_keyring: true,
            ..Policy::default()
        };
        check(&kerberos, |v| {
            assert_eq!(v("keyctl", NONE), RET_ALLOW);
            assert_eq!(v("ptrace", NONE), EPERM);
        });
    }

    #[test]
    fn no_typing_into_a_terminal_whatever_the_upper_bits() {
        check(&Policy::default(), |v| {
            assert_eq!(v("ioctl", [2, TIOCSTI, 0, 0, 0, 0]), EPERM);
            assert_eq!(v("ioctl", [2, TIOCSTI | 1 << 32, 0, 0, 0, 0]), EPERM);
            assert_eq!(v("ioctl", [2, TIOCLINUX, 0, 0, 0, 0]), EPERM);
        });
    }

    #[test]
    fn personality_can_be_read_not_changed() {
        check(&Policy::default(), |v| {
            assert_eq!(
                v("personality", [PERSONALITY_QUERY, 0, 0, 0, 0, 0]),
                RET_ALLOW
            );
            assert_eq!(v("personality", [PER_LINUX, 0, 0, 0, 0, 0]), RET_ALLOW);
            let no_aslr = libc::ADDR_NO_RANDOMIZE as u64;
            assert_eq!(v("personality", [no_aslr, 0, 0, 0, 0, 0]), EPERM);
        });
    }

    #[test]
    fn other_tables_kill_the_process() {
        let (target, audit) = host();
        let programs = programs(&Policy::default(), target).unwrap();
        // A 32-bit call (x86's int 0x80, Arm's compat table): another arch value.
        let other = if target == TargetArch::x86_64 {
            AUDIT_ARCH_I386
        } else {
            AUDIT_ARCH_ARM
        };
        assert_eq!(verdict(&programs, other, 20, NONE), KILL);
        if target == TargetArch::x86_64 {
            // x32: getpid (39) and ptrace (521 in x32's table).
            for nr in [39, 521] {
                let nr = (X32_SYSCALL_BIT | nr) as c_long;
                assert_eq!(verdict(&programs, audit, nr, NONE), KILL);
            }
        }
    }
}
