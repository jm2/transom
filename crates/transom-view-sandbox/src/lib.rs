// SPDX-License-Identifier: Apache-2.0
//! The sandbox Transom's RDP engine helper applies to itself before it connects
//! ([#18](https://github.com/jm2/transom/issues/18)): what an exploited FreeRDP, FFmpeg
//! or OpenSSL in the helper can still reach. On Linux it is landlock and seccomp
//! (below); on macOS, a Seatbelt profile ([macOS](#macos)).
//!
//! [`apply`] takes a [`Policy`], the folders a connection shares and the sockets its
//! devices use, and changes the calling process for good. On Linux:
//!
//! 1. **Privileges.** `no_new_privs` (no program it runs gains privileges), not
//!    dumpable (processes of the same user can't trace it or read its memory, as that
//!    needs `CAP_SYS_PTRACE`), and no capabilities.
//! 2. **Inherited descriptors.** Every descriptor above standard error that it
//!    inherited and the policy doesn't keep is closed: a file or a session bus
//!    connection of the process that started it stays out of reach.
//! 3. **Landlock** (Linux 5.13 and later). It may read the system's libraries and the
//!    configuration FreeRDP and its libraries read ([`system_read_only`]: name
//!    resolution, OpenSSL and the CA certificates, Kerberos, time zones and locales,
//!    `/etc/Transom/FreeRDP`, its own `/proc/self`), read and write the shared folders,
//!    and use the listed devices. Nothing else: not the home directory, not
//!    `$XDG_RUNTIME_DIR`, not `/tmp`, no program to run. With newer kernels it also
//!    can't bind a TCP port (ABI 4, Linux 6.7), connect to an abstract UNIX socket or
//!    signal a process outside the sandbox (ABI 6, Linux 6.12), or connect to a
//!    path-named UNIX socket that isn't listed (ABI 9, kernels after 6.18).
//! 4. **Seccomp** (x86_64 and aarch64). System calls a session never makes and an
//!    exploit would want fail with `EPERM` ([`denied_system_calls`]): `ptrace`, reading
//!    or writing other processes' memory or descriptors, `bpf`, `perf_event_open`,
//!    `userfaultfd`, io_uring, namespaces and mounts, the kernel keyring, module and
//!    kernel loading, System V IPC, `listen`; also typing into a terminal (`TIOCSTI`),
//!    changing the personality, and creating a UNIX socket (or a pair of datagram ones,
//!    either of which could reach other sockets) when no device needs one. Calls from
//!    another architecture's table kill the process.
//!
//! An older kernel gets what it supports, and the [`Report`] says what that was.
//!
//! # The session bus and the display
//!
//! The helper's environment has no `DBUS_SESSION_BUS_ADDRESS`, `DISPLAY` or
//! `WAYLAND_DISPLAY`, but an exploit doesn't need them: the sockets are at known paths.
//! What keeps them out of reach:
//!
//! - abstract sockets (D-Bus on some systems, X11): landlock's scope, ABI 6;
//! - path-named sockets (`$XDG_RUNTIME_DIR/bus`, `wayland-0`, `/tmp/.X11-unix/X0`):
//!   landlock's filesystem rules don't cover connecting to a socket before ABI 9, so
//!   until then seccomp refuses creating UNIX sockets at all, which works only while
//!   no device needs one.
//!
//! So a connection that uses pcscd, CUPS or PulseAudio, on a kernel before ABI 9,
//! leaves every socket the user can connect to reachable: the session bus, the
//! systemd user instance and the display among them, and through the first two,
//! starting programs outside the sandbox. [`Report::unix_sockets`] says which case
//! applies.
//!
//! # What else stays reachable
//!
//! - **The network**, any host and port over TCP and UDP: the session needs the
//!   server, an RD Gateway, DNS and a Kerberos KDC.
//! - **What the policy lists**: the shared folders, the device sockets (with a
//!   PulseAudio socket, the microphone at any time), the devices, and the kernel
//!   keyring if allowed.
//! - **What the session has**: its credentials and the server's data, and the IPC
//!   socket to the process that started it, which must treat what arrives on it as
//!   untrusted.
//! - **Reading the system**: world-readable files under the paths in
//!   [`system_read_only`], `/etc/passwd` among them.
//! - **The kernel's other system calls**: a deny list leaves the rest of the kernel's
//!   interface, and its bugs, as they are.
//!
//! # Threads
//!
//! Landlock (before ABI 8), the seccomp filters as installed here, `no_new_privs` and
//! capabilities belong to the calling thread and the threads it starts later. A thread
//! started before would stay outside, and could write anywhere in the process's memory,
//! so [`apply`] fails unless the process has a single thread.
//!
//! # Testing a program that applies it
//!
//! [`selftest::main`] applies a policy and then tries what must be refused; a program
//! that applies the sandbox can expose it (the engine helper's `--sandbox-selftest`),
//! and `scripts/sandbox-check.py` runs it against a fake home directory and session bus.
//!
//! # macOS
//!
//! [`apply`] closes the descriptors the process inherited, then applies a Seatbelt
//! profile with `sandbox_init` (ADR 0011), which needs no signature or entitlement:
//! everything is refused but what the policy and the system's libraries need. Reading
//! the system's libraries, frameworks and configuration; reading and writing the
//! shared folders; any host over TCP and UDP, and the DNS resolver (mDNSResponder);
//! the UNIX sockets and devices the policy lists; and, for sound, Core Audio's
//! services. Not the home folder, the temporary folders, running a program,
//! listening, other processes (their arguments and environment, signals), or the
//! system's other services: the keychain, the pasteboard, the display, preferences,
//! launching apps. The profile itself is `profile`, and the self-test is
//! [`selftest::main`], as on Linux.
//!
//! On other systems the crate is empty.

#[cfg(target_os = "linux")]
mod linux;

#[cfg(target_os = "linux")]
pub use linux::*;

#[cfg(target_os = "macos")]
mod macos;

#[cfg(target_os = "macos")]
pub use macos::*;

// Tested on Unix systems: its paths are Unix paths, which aren't absolute on Windows.
#[cfg(any(target_os = "macos", all(test, unix)))]
mod sbpl;
