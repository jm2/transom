# 0009 — The engine in a helper process (Linux)

- Status: accepted (step 1 of #18: the process split and its sandbox, opt-in)
- Date: 2026-12-27

## Context

FreeRDP (the protocol, its codecs and every channel), FFmpeg's H.264 decoder and VA-API
run on a thread inside Transom's process, next to the keyring, the certificate trust
store and the devices a profile shares. A memory-safety bug a server can trigger in any
of them runs with the user's privileges (docs/security.md, "Where the RDP engine runs").

The engine API is already message-shaped: `EngineCommand`s go in and `EngineEvent`s
come out (`transom-view-core/src/engine.rs`). Most of a protocol between two processes
is there. A few things can't cross as they are: the shared framebuffer, dmabufs, the
reply channels inside prompts, the waker, and passwords.

## Decision

### The boundary

- **One helper process per session**, `transom-engine` (crate `crates/transom-engine`,
  Apache-2.0). It runs `transom-view-freerdp` and nothing else: no GTK, no keyring, no
  trust store, no saved connections.
- **The UI process keeps everything else.** It decides about certificates (the helper
  only asks), stores passwords, renders, and owns the local clipboard and the files
  copied through it.
- **`HelperEngine` implements `RdpEngine`** (crate `transom-view-ipc`), so
  `TransomView` and the app don't change: `view.connect_session(&engine, config)` works
  the same with either engine.
- **Spawning needs no `unsafe`.** The UI makes a socketpair and gives one end to the
  child as its stdin (`Stdio::from(OwnedFd)`). The helper moves it off fd 0 and puts
  `/dev/null` there, so nothing that reads stdin can take protocol bytes.
- **The helper's environment is cleared** to a short list: logging (`RUST_LOG`,
  `WLOG_LEVEL`, …), locale and time zone, `HOME`, `USER`, `TMPDIR`, a CA bundle the
  user chose, OpenSSL's configuration and providers (the AppImage points
  `OPENSSL_MODULES` at the legacy provider NTLM needs), `KRB5_CONFIG`, `FLATPAK_ID`;
  and only for a profile that uses them, the Kerberos ticket cache (`KRB5CCNAME`) and
  the pcscd, CUPS and PulseAudio variables (`XDG_RUNTIME_DIR`, `PULSE_SERVER`). Notably
  not `DBUS_SESSION_BUS_ADDRESS`, `DISPLAY`, `WAYLAND_DISPLAY` or `PATH`. The
  environment is not containment (a library can still find the session bus by its
  default path); the sandbox is. The helper's standard output (FreeRDP logs there) goes
  to the app's standard error.
- **Where the helper is:** next to the running executable (`/app/bin` in the Flatpak,
  `usr/bin` in the AppImage, `/usr/bin` in the packages), and nowhere else for the
  app: the environment can't name another, since the helper gets the session's
  passwords. Tests and the examples name theirs (`HelperEngine::with_helper`; the
  examples take `TRANSOM_ENGINE_HELPER=/path`).
- **During the transition, in-process stays the default.** `TRANSOM_ENGINE=helper`
  makes the app use the helper; the examples take `--helper`. Connections that share
  USB devices stay in-process (see Deferred). Linux, and since ADR 0011 macOS, where
  the helper applies a Seatbelt profile instead.

### The protocol

`transom-view-ipc` holds both sides of it. It has no `unsafe` (the workspace denies it)
and brings no new crate into the tree (it uses `zeroize`, which came with `secrecy`).

- **Framing:** a `u32` length, a `u8` message type, then the body. Every type has a hard
  size cap, checked before its body is read: 64 bytes for most, 64 KiB for text, 4 MiB
  for a band of pixels, 64 MiB for clipboard data (`MAX_CLIP_BYTES`).
- **Encoding: a small hand-written codec**, little-endian, with `u32`-prefixed strings,
  byte strings and lists. Every length and count is checked against its own limit as it
  is read, before anything is allocated. It needs no dependency. postcard with serde
  would have needed wire copies of most core types (they don't derive serde), and its
  limits would be checks after decoding. The format is private to two binaries built
  from the same source, so it needs no compatibility story: the helper must answer with
  the same protocol version and build, or the session doesn't start.
- **`decode(&[u8])` is a pure function**, for property tests and the fuzz target in
  `fuzz/`.

What crosses, and how:

| In process | Over the socket |
|---|---|
| `EngineCommand` | One message per variant, as it is |
| `EngineEvent` (most) | One message per variant, as it is |
| `SessionConfig`, with `SecretString` passwords | Once, in the first message (`Start`); never on argv or in the environment. The buffers that held it are zeroed. |
| `connect`'s `Result` | `Started`, the helper's first message: `connect` waits for it (10 s at most), so an invalid host or an outdated FreeRDP is still an error from `connect`, as in-process |
| `SharedFrame` (`Arc<Mutex<FrameData>>`) | The UI keeps its own `SharedFrame`; the helper sends the damaged pixels (`Pixels`, then `FrameUpdate`; below) |
| `VideoUpdate` (dmabuf fds and a keepalive) | Nothing: the helper decodes H.264 in software (below) |
| `AuthRequest`, `CertPrompt`, `GatewayMessage` (a `SyncSender` inside) | The request with an id; the UI makes its own reply channel and sends the answer back (`AuthReply`, `CertReply`, `GatewayReply`). Dropping the request answers "cancel", "reject" or "decline", as in-process |
| `Waker::wake` | Nothing: commands go straight to the socket |
| `Waker::abort` | `Disconnect` crosses as a command, and the helper aborts FreeRDP itself. The UI also starts a deadline (5 s): a helper still running then is killed |
| `Finished` | Set when the helper process has exited and been reaped |

No file descriptors cross in this version. When they do (dmabufs, USB devices), they go
with rustix's `sendmsg`/`recvmsg` and `SCM_RIGHTS`, which are safe functions.

### Frames

The helper sends damage inline over the socket. For each frame update it locks its
framebuffer, copies the damaged rectangles out (clipped to the frame), unlocks it, and
sends them as `Pixels { frame size, rectangle, rows }` messages of at most 4 MiB (a large
rectangle goes as bands of rows), then `FrameUpdate { damage }`. The UI copies each band
into its own frame and passes `FrameUpdate` on to the view.

- **Flow control is the socket.** One thread in the helper sends, and the socket's
  buffer is the only queue. While a write waits for the UI, frame updates merge in an
  `EventQueue` in the helper, the same merging the in-process queue does for a busy UI.
  Pixels are read from the framebuffer when they're sent, not when they were damaged, so
  a slow UI gets the latest picture, not a backlog. No acknowledgement is needed.
- **Neither side holds a frame lock while waiting for the other.** The helper copies
  out under FreeRDP's frame lock and writes without it; the UI reads a whole message
  before it locks its frame.
- **An idle session costs nothing**: every thread on both sides sleeps in a blocking
  read or wait.

Measured in the build container (Ubuntu 26.04, 4 shared cores), CPU time per update for
three ways to move pixels between processes, against the in-process copy:

| Update | Bytes | In-process copy | Inline over the socket | memfd, pwrite/pread per row | memfd as a packed buffer, pwritev/preadv, ack |
|---|---|---|---|---|---|
| Full 3840×2160 frame | 33.2 MB | 3.2–5.0 ms | 17–36 ms | 16–18 ms | 14 ms |
| A 1600×1000 window | 6.4 MB | 0.5 ms | 1.9–3.9 ms | 2.0–2.6 ms | 1.3 ms |
| 64 glyphs, 16×32 each | 0.13 MB | 0.01 ms | 0.04–0.08 ms | 0.8–1.0 ms | 0.64 ms |
| One line, 1600×32 | 0.2 MB | 0.005 ms | 0.06–0.10 ms | 0.07–0.17 ms | 0.04 ms |

(Ranges are over runs; other builds shared the machine.)

- **Inline is cheapest for the common case**, small updates (typing, a terminal, a
  cursor), and simplest. It costs about four copies of a large update: out of the
  framebuffer, into and out of the kernel, into the UI's frame.
- **A memfd framebuffer mapped by both processes** (the issue's first idea) would need
  `mmap`, which is `unsafe`. Without it, a memfd means `pread`/`pwrite`, a system call
  per row of each rectangle, which loses badly on many small rectangles. As a packed
  transfer buffer with vectored I/O it saves about a fifth on full frames, but needs an
  acknowledgement per update and a buffer the size of the desktop.
- **For full-screen video at 4K this is a real cost** (around 0.5 core at 30 frames a
  second, on top of decoding). If it shows in profiles, the next step is the packed
  memfd for large updates only, keeping small ones inline.

**Hardware video: software decoding in the helper, for now.** In helper mode the UI asks
for `VideoDecode::Software`, and the helper drops any video layers. Passing VA-API's
dmabufs back needs `SCM_RIGHTS`, a release message in place of the `keepalive`, and the
GPU's render node in the helper's sandbox. Nothing here has a GPU to test that on, so it
is deferred. Builds without FFmpeg's software H.264 (the Flatpak and the AppImage today)
get RemoteFX and progressive in helper mode, not H.264.

### The helper is untrusted

Once the engine runs in its own process, a compromised helper is the attacker the UI
defends against. Every message from it is bounded before the UI acts on it:

- a message larger than its type's cap, an unknown type, a string that isn't UTF-8 or
  is longer than 64 KiB, a list longer than its limit, or bytes left over: the session
  ends;
- a desktop size must pass `remote_desktop_size_ok`, the same limit the engine puts on
  a server;
- a `Pixels` rectangle must lie inside the frame size it names, and carry exactly its
  area in bytes; `FrameUpdate` damage is at most `MAX_DAMAGE_RECTS` rectangles, each
  clipped to the UI's own frame;
- a pointer image is at most 512×512, with exactly its size in bytes;
- at most 4 prompts wait for the user at once.

Anything else ends the session with an error and kills the helper. The decoder is
property-tested with random input, and has a fuzz target.

### Failures

- **The helper exits, crashes or is killed:** the UI reads end-of-file, reaps it, and
  ends the session with an error that says so ("the engine process stopped
  unexpectedly (signal: 11 (SIGSEGV))"), unless the helper said why first, or was
  asked to disconnect (then it is the disconnect that was asked for). A helper that
  has closed its socket gets 5 s to exit before it is killed.
- **The helper sends garbage:** the session ends with a protocol error, and the helper
  is killed.
- **The UI goes away:** the helper reads end-of-file, disconnects and exits.
- **Nothing hangs.** The UI's threads wait only on the socket, the user's answer to a
  prompt, or the deadline; the view never waits on the helper. `EngineHandle::shutdown`
  and `Finished` behave as in-process.

### Containment

The helper computes a `SandboxPolicy` for the session before it connects: the folders
shared as drives (read-write), FreeRDP's own configuration folder, serial ports, the
pcscd, CUPS and PulseAudio sockets when the profile uses them, and the Kerberos ticket
cache. `run()` in `crates/transom-engine/src/main.rs` applies it with
`transom-view-sandbox` (landlock, seccomp, no new privileges, no capabilities, no
inherited descriptors but the connection's) after the session is read and before the
engine connects, while the process still has one thread; failing to apply it fails the
session. `crates/transom-engine/src/sandbox.rs` maps the one onto the other:

- FreeRDP's configuration folder is created first (mode 0700): once sandboxed, FreeRDP
  may write in it but not create it.
- A path the session lists that isn't there (a shared folder or serial port that's gone,
  a socket whose service isn't running, a ticket cache never created) is left out and
  logged, rather than failing the session: FreeRDP couldn't use it either.
- The helper's own `lib` and `share` folders (the parent of its `bin`) are readable as
  well: the AppImage's libraries are in its mount, outside the sandbox's system paths.

`transom-engine --sandbox-selftest` applies the policy of a session that shares nothing
and then tries what it must refuse; `scripts/verify.sh` runs it through
`scripts/sandbox-check.py`, against a fake home folder and session bus.

### What a compromised helper still holds

Even sandboxed, the helper has what the session needs:

- the session itself: the remote desktop, the input sent to it, and the clipboard and
  folders the profile shares;
- the session's passwords (server and RD Gateway);
- with Kerberos, the ticket cache: tickets for other services, too;
- the network.

It doesn't have the saved passwords of other connections, the trust store, the user's
files beyond the shared folders, or the display. Two of those depend on the kernel, as
[docs/security.md](../security.md#the-helpers-sandbox) describes: without landlock
(before Linux 5.13, or a kernel without it enabled) the helper logs a warning and its
files aren't restricted; and a connection that needs a UNIX socket (a smart card, a
printer, sound, a KCM ticket cache), or any connection on an architecture without its
seccomp filter (other than x86_64 and aarch64), can, before landlock ABI 9, connect to
any socket with a path that the user can, the session bus among them, and through it
reach the display (abstract sockets outside the sandbox stay out of reach from ABI 6).

## Verification

- **The protocol:** unit and property tests (round trips of every message, random
  bytes, mutated frames: rejected or bounded, never a panic), and a cargo-fuzz target
  (`fuzz/`). Five minutes of fuzzing found one bug, an overflow in the pixel length
  check, since fixed; 289 million runs after the fix found nothing.
- **Both sides in one process:** a fake engine over a real socketpair (prompts and
  their answers, input, frames, the server ending the session, a local disconnect), and
  scripted helpers that send garbage, pixels outside the frame, an oversized desktop,
  too many prompts, or go away.
- **The real helper:** a session ends with the engine's own reason; closing it stops the
  helper; `SIGKILL` ends the session with an error and the helper is reaped; garbage in
  place of the handshake, a helper that exits at once and a missing helper are errors
  from `connect`; the helper's environment has no display, session bus or `PATH`.
- **Against xrdp** (`scripts/helper-check.sh`, the build container, loopback, 4 shared
  cores; 1280×800, 10 s each, 40 keys; ranges over eight runs). On a desktop that was
  already running, the helper's first settled frame was identical to the in-process
  one, pixel for pixel, in five runs; in one, a single pixel on the top edge differed,
  one xrdp also changes between in-process sessions. On a freshly started xrdp, two
  in-process sessions themselves disagreed on 3% and 17% of pixels (its RemoteFX is
  lossy), and the helper's frame matched wherever they agreed; the check compares only
  there.

| | In-process | Helper (UI + helper) |
|---|---|---|
| Idle, CPU of one core | 0.1–0.5% | 0.0–0.2% |
| Dragging a terminal window, ~25 updates/s | 9.1–10.8% | 10.3–12.9% (1.0–1.4% + 9.3–11.5%) |
| Key to frame, median | 5.5–6.6 ms | 5.6–6.9 ms |
| Key to frame, 95th percentile | 6.5–9.5 ms | 6.2–8.4 ms |

The UI side here renders nothing: these are the engine and the transport. Run for run,
the helper added 0.6 to 3.1 points of a core while the screen changed, and at most
0.4 ms to the median key-to-frame time.

**Not verified here:** hardware video decoding (no GPU; it is off in helper mode), macOS
and Windows (no helper there), the packages' builds (Flatpak, AppImage, .deb, .rpm,
Arch), and the app itself with `TRANSOM_ENGINE=helper` on screen.

## Deferred

- **Windows** (an AppContainer or low-integrity process, with devices brokered by the
  app). macOS is ADR 0011: a Seatbelt profile the helper applies itself, which needs no
  signing; App Sandbox and an XPC service wait for a Developer ID.
- **Zero-copy video** in helper mode: dmabufs over `SCM_RIGHTS` with a release message.
- **USB devices.** FreeRDP's URBDRC opens devices itself through libusb. To run in a
  sandbox, it must accept file descriptors the UI opened (`libusb_wrap_sys_device`),
  which is an upstream patch. Until then, connections that share USB devices run
  in-process even when the helper is chosen.
- **A shared-memory transfer** for large updates, if the copies show in profiles.
- **Making the helper the default**, once the sandbox is applied and every check
  script passes through it.
