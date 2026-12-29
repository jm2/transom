# 0010 — The engine in a helper process (Windows)

- Status: accepted (step 1 of #18 on Windows: the process split and its sandbox, opt-in)
- Date: 2026-12-29

## Context

[ADR 0009](0009-engine-helper.md) moved each session's engine into a `transom-engine`
process on Linux, behind `HelperEngine` (crate `transom-view-ipc`), sandboxed with
landlock and seccomp; [ADR 0011](0011-engine-helper-macos.md) did the same on macOS,
with a Seatbelt profile. On Windows the engine still ran inside Transom's process, with
everything the user can reach: their files, their other processes, the Credential
Manager entries Transom saved. #18 asks for the same split on Windows, "an AppContainer
or low-integrity process, with device access brokered by the app".

The protocol, the codecs, the checks the UI makes on what the helper sends and the
failure handling are ADR 0009's and don't change. What differs is everything around
them: how the process is started and contained, how the two processes talk, and where
FreeRDP keeps its files.

## Decision

### An AppContainer, not low integrity

- **The helper runs in an AppContainer.** An AppContainer process holds, besides the
  user's groups, a package SID of its own and the capabilities it was given, and every
  access check needs both the user's rights and a grant to the package SID, one of its
  capabilities or ALL APPLICATION PACKAGES (S-1-15-2-1). Without a grant it can't open
  the user's files and folders, other processes, or the session's named objects. It
  can read Windows' own folders and Program Files, which grant ALL APPLICATION PACKAGES
  read access, and write its own folder (`%LOCALAPPDATA%\Packages\<name>\AC`).
- **Not low integrity.** A low-integrity process can't write most of the user's files,
  but it can read all of them (the integrity check is "no write up"; reads aren't
  checked by default): the saved `.rdp` files, SSH keys, browser profiles. That is
  most of what the helper must not have. Low integrity was rejected for that alone;
  there is no fallback to it.
- **Its capabilities are the network's:** `internetClient` and
  `privateNetworkClientServer` (`transom_view_win32::sandbox::NETWORK`), so it reaches
  RDP servers and gateways on the internet and on home, work and domain networks. Not
  `enterpriseAuthentication` (below), and none for devices. The loopback address is out
  of reach: no capability grants it, only an exemption an administrator sets for one
  container (`CheckNetIsolation LoopbackExempt`).

### Starting it

`transom_view_win32::sandbox::Command` (in the crate that already holds Transom's Win32
calls) starts the helper with `CreateProcessW`, without a console, and an attribute
list:

- **`PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES`:** the AppContainer and its two
  capabilities.
- **`PROC_THREAD_ATTRIBUTE_HANDLE_LIST`:** it inherits exactly its two pipe ends and its
  standard handles, nothing else Transom has open. The handles are made inheritable
  just before the call and closed in Transom right after it. (Between the two, a
  program another of Transom's threads starts with every inheritable handle, as
  `std::process::Command` does, would inherit them too. That program runs as the user,
  outside any sandbox, so it isn't a way out of this one; it is why the window is kept
  to the one call.)
- **`PROC_THREAD_ATTRIBUTE_CHILD_PROCESS_POLICY` = restricted:** it can't start a
  process, directly or through a service, WMI or COM.
- **`PROC_THREAD_ATTRIBUTE_MITIGATION_POLICY`**, set at creation so it can't turn them
  off: heap corruption ends the process; bottom-up and high-entropy ASLR; no legacy
  extension points (AppInit DLLs, Winsock layered providers, IMEs, window hooks); GDI
  loads only the system's fonts; no DLL from a network share, and none labelled low
  integrity (none it wrote itself: an AppContainer's files are labelled low).
- **A job of its own**, assigned while the process is still suspended: one active
  process (it can't start another even through a service that would put it in the
  job), killed when the last handle to the job closes (when Transom exits, however it
  does), killed on an unhandled exception rather than showing a dialog or starting
  Windows Error Reporting, and kept away from other processes' windows and USER
  handles, the clipboard, the desktop, the display settings and the system's
  parameters, and from logging off or shutting down (the `JOB_OBJECT_UILIMIT_*` limits).
- **An environment of a short list** (`client/windows.rs`, `KEEP_ENV`): logging,
  `SystemRoot`, `SystemDrive` and `windir` (Windows' own DLLs look for them),
  `LOCALAPPDATA` (`CreateProcessW` fails with `ERROR_ENVVAR_NOT_FOUND` without it when
  it starts an AppContainer process, and points it at the profile's folder; Chromium's
  sandbox keeps it for the same reason),
  `USERPROFILE` (FreeRDP won't create its settings without a home folder, though the
  helper can't open it), the locale and time zone, and a CA bundle and OpenSSL
  configuration the user chose. `TEMP` and `TMP` point into its own folder. Not `PATH`:
  its DLLs are next to it, where the loader looks first.
- **Its standard input is the null device; its standard output and error are
  Transom's** (FreeRDP logs to standard output), or the null device when Transom has
  none.

The helper checks, before it connects, that it is in an AppContainer
(`TokenIsAppContainer`), and refuses the session otherwise, as the Linux helper refuses
when its sandbox fails. It also turns off Windows Error Reporting's heap dumps, as the
app does.

### One AppContainer per running helper

Two processes in the same AppContainer can open each other (the default DACL of an
AppContainer's processes grants its package SID full access), and two sessions'
helpers hold different passwords. So each running helper gets an AppContainer to
itself: one of 32 profiles, `io.github.jm2.Transom.Engine.0` to `.31`, created on first
use and kept. A profile is taken by opening its lock file,
`%LOCALAPPDATA%\Transom\engine-slots\<n>.lock`, with no sharing, held until the helper
has been killed and waited for; the user's other Transom processes, in this Windows
session or another, see it taken, and the holder's exit releases it, however it exits.
An AppContainer can't open that folder. A 33rd session at once fails with an error that
says so.

The profile's folder holds the helper's FreeRDP folder (`AC\FreeRDP`, FreeRDP's
`ConfigPath`) and its temporary files (`AC\Temp`), in place of the app's FreeRDP folder,
which the helper can't open. What a helper leaves there is input to the next session in
that profile, so before each session the app, while no process runs in the container:

- checks that the folder is a folder, and makes `FreeRDP` and `Temp` folders of their
  own, removing a link (a junction or symbolic link, which an AppContainer can make) or
  a file in their place, never what a link points to;
- removes `Temp` and what is in it;
- removes `FreeRDP\server` and `FreeRDP\certs`. FreeRDP accepts a server certificate
  stored in `server` without asking, and trusts CA certificates in `certs`; Transom
  never has FreeRDP store one (its own trust store decides, and its certificate
  callback answers "accept for this session", never "accept and store"), so whatever is
  there was put there by a helper, for a later session to trust. FreeRDP's licence
  store (`licenses`) is kept.

### The transport: two anonymous pipes

Windows has no socketpair (and Rust's standard library no UNIX sockets there). The UI
creates two anonymous pipes (256 KiB each), one per
direction, and gives the helper one end of each; their handle values go on its command
line (`--ipc READ WRITE`, in hexadecimal), which is all argv holds. Passwords cross in
the first message, as on Linux, never on argv or in the environment. Nothing is named,
so no other process can open the pipes; a named pipe would have needed a name, an ACL
for the package SID, and a check of who connected.

`transom_view_ipc::pipe::Stream` puts the two ends behind the socket's interface the
protocol code uses (`Read`, `Write`, `try_clone`, `shutdown`), so `client.rs` and
`helper.rs` are the same on both but for the file descriptors that cross only on Unix
(video frames' dmabufs, on Linux): nothing but bytes crosses the pipes. Shutting a
pipe stream down has to wake a thread blocked in `ReadFile` or `WriteFile` on it, which
closing the handle doesn't do; `Stream` records which threads are in a call, cancels
their I/O (`CancelSynchronousIo`) until they leave, then closes the handle. A read after shutdown returns end-of-file, a write
`BrokenPipe`, as a socket's do. The helper duplicates the handles it inherited rather
than adopting them, so a wrong value can't make it close something else; the inherited
originals stay open until it exits, so the UI sees end-of-file when the helper exits or
is killed, not before.

### What stays in Transom's process

`HelperEngine::in_process_reason` says why a session can't run in the helper, and the
app then runs its engine in-process and logs why. On Windows, until Transom brokers what
it needs:

| The session | Why |
|---|---|
| shares USB devices | FreeRDP opens them itself, through libusb: the Linux helper's sandbox lets it (ADR 0009), an AppContainer can't |
| shares folders as drives | the helper can't open the user's folders; brokering means FreeRDP's drive channel taking handles from the app |
| uses smart cards, shares printers or serial ports | devices and the print spooler, which the AppContainer is given no capability for |
| uses the microphone | the microphone capability, and the consent Windows ties to it |
| signs in with Kerberos (the user's Windows tickets) | an AppContainer needs `enterpriseAuthentication` for them, which lets it sign in to any service on the network as the user: the very thing a compromised helper shouldn't hold |
| connects to `localhost`, `*.localhost` or a loopback address, or through a gateway on one | the AppContainer can't reach the loopback address |

A host name that merely resolves to a loopback address isn't caught: its session fails
to connect in the helper. Remote audio playback stays in the helper; whether it plays
from an AppContainer is not yet verified.

No video frames cross the pipes: hardware-decoded frames as dmabufs, with their
descriptors, are Linux's (ADR 0009). FreeRDP decodes in the helper as it would
in-process and sends pixels; whether its H.264 decoder works from an AppContainer is not
yet verified either.

### FreeRDP's machine-wide settings

Transom refuses to connect while another account could have changed FreeRDP's system
configuration folders (docs/security.md, "FreeRDP's machine-wide settings"). From an
AppContainer, the permissions of `C:\` and `C:\ProgramData` can't be read, so the check
the engine makes before each connection would always fail there. In an AppContainer,
those two (the folders above Windows' configuration base) are taken as plain folders,
and the app runs the full check itself, before it starts the helper
(`transom_view_freerdp::check_system_config`). The folders themselves are checked in
both: the installer, for all users, now lets ALL APPLICATION PACKAGES read them (as it
lets Users), so the helper sees the settings in-process sessions see. An install for all
users from before this change needs setup run again (an upgrade does it) for helper
sessions to start while those folders exist.

### Where the helper is, and its files

`transom-engine.exe` is next to `transom.exe` (`bin\`), built and bundled by
`scripts/build-windows.ps1`. An AppContainer reads only folders that grant ALL
APPLICATION PACKAGES read access: Program Files does; the installer grants it on
Transom's own folders (`bin`, `lib`, `share`) for a per-user install (in the user's
profile, which grants it nothing), not on the install folder, which may hold other
files that would inherit it; and on the locked folder of an all-users install outside
Program Files. The zip keeps no permissions and has no folder of its own around its
files: unpacked elsewhere, into a new folder (as Extract All does), the folder needs
`icacls "<folder>" /grant "*S-1-15-2-1:(OI)(CI)RX" /T` (quoted for PowerShell),
or helper sessions fail at once with
an error that says a library can't be read from an AppContainer. The DLLs come from the
same folder: the `IMAGE_LOAD_NO_REMOTE` mitigation means an install on a network share
can't run the helper. A development build in `target\`, with MSYS2's DLLs on `PATH`, has
neither: `TRANSOM_ENGINE=helper` needs the bundle.

## Verification

Checked here (Linux, cross-compiling; no Windows machine):

- **Builds and lints:** `cargo clippy -D warnings` for `x86_64-pc-windows-gnu` and
  `aarch64-pc-windows-gnullvm` (all targets of `transom`, `transom-engine`,
  `transom-view-ipc`, `transom-view-win32` and `transom-view-freerdp`), and on Linux.
  The Linux tests of `transom-view-ipc`, `transom-view-win32` and `transom-engine`
  pass, the Windows modules' platform-independent parts with them.
- **Command lines and environment blocks** (`transom-view-win32/src/cmdline.rs`):
  quoting is checked against a reference parser of the MSVCRT rules, round trip.
- **The self-test's DLL closure** (`pe.rs`, which reads PE import tables): matches
  `llvm-readobj` on real gnullvm builds.
- **Which sessions stay in-process, the environment list, and the cleaning of the
  profile's folder**, links to elsewhere included (unit tests).
- **Every `unsafe` block has its `SAFETY` note** (`scripts/unsafe-inventory.py`).

Only Windows can verify, and the tests are written to; CI's Windows jobs run them with
the rest (`cargo test --workspace`), and none has run yet:

- `cargo test -p transom-view-win32 --test appcontainer` (`harness = false`): copies
  itself and its DLLs to a temporary folder that ALL APPLICATION PACKAGES may read and
  starts that in an AppContainer, as the helper is started, which must be refused
  reading, changing and creating files of the user's, listing the home folder, using an
  inheritable handle it wasn't given, opening Transom's process to read its memory and
  starting a program, and must be allowed to read its own program and write its own
  folder (it also reports, without judging, whether the loopback address is reachable).
  `transom-engine --sandbox-check` runs the same test on the real helper, and
  `scripts/build-windows.ps1` runs it on the staged bundle and fails the build when it
  fails. Each probe prints what it tried and what happened.
- `cargo test -p transom-view-ipc --test windows_helper` (`harness = false`): a test
  helper in an AppContainer over the real pipes: a session's events and frames cross,
  a refusal is `connect`'s error, garbage and a helper that exits end the session with
  the right errors, and two sessions at once each get a profile.
- `transom-view-ipc`'s `pipe` unit tests: a shutdown wakes a thread blocked in a read
  or a write.

Not verified anywhere yet: a real session in the helper against a server (NLA with
NTLM through WinPR, which uses Windows' own SSPI, from an AppContainer; TLS; RD Gateway;
H.264 in software), audio playback, the firewall's treatment of a new AppContainer on
each profile, the installer's permissions, and whether GitHub's Windows runners allow
AppContainers (they should: they are ordinary Windows Server VMs).

## Deferred

- **Brokering devices and folders** (the issue's "device access brokered by the app"):
  shared folders, smart cards, printers, serial ports, the microphone and USB devices
  still keep a session in-process. Each needs the app to open what the session may use
  and hand the helper a handle, with FreeRDP's channels changed to take it.
- **Kerberos SSO** in the helper, which needs a design that doesn't give it the
  user's network identity (forwarding only the service ticket the session needs).
- **More of the sandbox:** win32k lockdown (`DISALLOW_WIN32K_SYSTEM_CALLS`; GDI and
  user32 in FreeRDP's and GLib's start-up would need checking first), arbitrary code
  guard and code integrity guard (dynamic code and Microsoft-signed DLLs only: the
  bundle's DLLs aren't), strict handle checks, CFG export suppression, and a
  less-privileged AppContainer (LPAC), which reads only what grants "ALL RESTRICTED
  APPLICATION PACKAGES".
- **Making the helper the default**, on Windows as on Linux, once a real session has
  run in it and the checks run in CI.
