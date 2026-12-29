# 0009 — The engine in a helper process (Linux)

- Status: accepted (step 1 of #18: the process split and its sandbox, opt-in; hardware
  video and USB devices in the helper since)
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
  makes the app use the helper; the examples take `--helper`. Linux, and since ADR 0011
  macOS, where the helper applies a Seatbelt profile instead.

### The protocol

`transom-view-ipc` holds both sides of it. It has no `unsafe` (the workspace denies it)
and brings no new crate into the tree (it uses `zeroize`, which came with `secrecy`,
and on Linux `rustix`, which the helper already used).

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
| `VideoUpdate` (dmabuf fds and a keepalive) | Each layer in `FrameUpdate`, its frame's dmabufs as file descriptors with the message; the UI's keepalive sends `VideoRelease` back when the view drops the frame (below) |
| `AuthRequest`, `CertPrompt`, `GatewayMessage` (a `SyncSender` inside) | The request with an id; the UI makes its own reply channel and sends the answer back (`AuthReply`, `CertReply`, `GatewayReply`). Dropping the request answers "cancel", "reject" or "decline", as in-process |
| `Waker::wake` | Nothing: commands go straight to the socket |
| `Waker::abort` | `Disconnect` crosses as a command, and the helper aborts FreeRDP itself. The UI also starts a deadline (5 s): a helper still running then is killed |
| `Finished` | Set when the helper process has exited and been reaped |

The only file descriptors that cross are video frames' dmabufs, from the helper to the
UI, with rustix's `sendmsg`/`recvmsg` and `SCM_RIGHTS`, which are safe functions. USB
devices don't cross: the helper opens them itself (Containment).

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

**Hardware video: the decoded frames cross as dmabufs.** The helper decodes H.264 on the
GPU as the in-process engine does (the session's `VideoDecode` setting holds in both),
and VA-API's surfaces go to the UI without a copy:

- **A frame update carries its video layers**: each one's surface, origin and region
  (at most 256 disjoint rectangles), and, unless the layer is removed, its frame: an id,
  its size, format, modifier, and each plane's offset and stride. At most 16 layers go
  in one message (more go as several, with the damage on the last).
- **The planes' dmabufs go with the message**, one descriptor per plane, attached to its
  first byte. The UI reads exactly one message's bytes at a time, so the descriptors
  that arrive while it reads a message are that message's; it receives them with
  close-on-exec set, and at most 64 per message (truncated control data ends the
  session). A message that brings more or fewer descriptors than its frames have planes
  ends the session.
- **The helper keeps each frame it sent**, and with it the VA-API surface, until the UI
  sends `VideoRelease` with its id. The UI's keepalive for the frame is a guard that
  sends the release when the view drops it (from a thread of its own, so dropping never
  waits on the socket). While the socket is busy, frame updates merge in the helper's
  `EventQueue` as before: a frame replaced before it was sent was never the UI's, and
  is released at once. When the session ends, the helper exits and the kernel frees
  whatever was still held.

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
- at most 4 prompts wait for the user at once;
- a video frame must pass `remote_desktop_size_ok`, be NV12 with two planes (what the
  engine exports), and come with a dmabuf for each plane (checked with `fstatfs`: a
  memfd, a socket or a file isn't one); each plane, at its offset and stride, must fit
  in the buffer's size (`lseek` to its end), with a stride no narrower than a row; a
  layer's region must be disjoint rectangles within the coordinates the view allows;
- the UI holds at most 32 of a helper's video frames at once (`MAX_HELD_FRAMES`). The
  view keeps one per layer and the engine has at most four decoders, so an honest
  helper stays far below; one that goes past it is flooding the UI with descriptors and
  GPU memory, and the session ends. Releasing the oldest instead would let the helper
  reuse a surface the view may still show, for no gain.

A dmabuf stays shared with the helper after the checks: it can change the pixels while
the UI shows them, which changes only the picture. Its layout is what the GPU driver
trusts when the UI imports it, and that is what is checked.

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
shared as drives (read-write), FreeRDP's own configuration folder (read; written only in
its licence cache, and its printers' settings when printers are shared), serial ports and USB
devices, the GPU for hardware decoding, the pcscd, CUPS and PulseAudio sockets when the
profile uses them, and the Kerberos ticket cache. `run()` in
`crates/transom-engine/src/main.rs` applies it with `transom-view-sandbox` (landlock,
seccomp, no new privileges, no capabilities, no inherited descriptors but the
connection's) after the session is read and before the engine connects, while the
process still has one thread; failing to apply it fails the session.
`crates/transom-engine/src/sandbox.rs` maps the one onto the other:

- FreeRDP's configuration folder and the folders it writes in are created first (mode
  0700): once sandboxed, FreeRDP may write in those but create nothing. The folder
  itself is only read. FreeRDP trusts, without asking, a server certificate stored in
  its `server` folder and CA certificates in its `certs` folder. Transom never has it
  store one (its trust store decides, ADR 0001), so one there would have been put there
  by a compromised helper, for a later session (in a helper or in the app) to trust.
  The sandbox resolves links, so a link in a writable folder's place (to `server`, say)
  would grant what it points to. No helper can put one there: landlock's rule for a
  folder covers what is beneath it, not the folder itself, and on macOS, where
  Seatbelt's covers its name too, the profile refuses writing the folders it writes in
  themselves. As well, a link or a file found in one's place is replaced by a folder,
  and the session fails if one isn't a folder of FreeRDP's folder when its sandbox is
  built. Windows
  gives each helper a FreeRDP folder of its own instead, and removes `server` and
  `certs` from it (ADR 0010).
- A path the session lists that isn't there (a shared folder or serial port that's gone,
  a socket whose service isn't running, a ticket cache never created) is left out and
  logged, rather than failing the session: FreeRDP couldn't use it either.
- The helper's own `lib` and `share` folders (the parent of its `bin`) are readable as
  well: the AppImage's libraries are in its mount, outside the sandbox's system paths.
- **Hardware video decoding** (any `VideoDecode` but `Software`): the render node FFmpeg
  opens (the first of `/dev/dri/renderD128` to `renderD135` there is) for reading,
  writing and device ioctls (landlock ABI 5; before it, ioctls on a device aren't
  restricted); `/dev/dri` to list, where libdrm finds the GPU's nodes; the GPU's own
  folder in sysfs (`/sys/class/drm/renderD…/device`, resolved), read-only, where libdrm
  reads what the device is; and `/etc/libva.conf` and `/etc/drirc` where they exist.
  The drivers are under `/usr` or `LIBVA_DRIVERS_PATH` (the Flatpak's GL extensions),
  which the sandbox reads. Without a render node there's no grant, and the engine goes
  without hardware decoding, as it would in-process. NVIDIA's VA-API driver, which
  opens `/dev/nvidia*`, isn't covered, nor is Mesa's shader cache in the home folder;
  what else a driver reads hasn't been seen, with no GPU here (Verification).
- **USB devices**: the helper lists the attached devices before it confines itself, as
  the in-process engine does (input devices, hubs and devices the user can't write to
  stay local), and the sandbox grants each shared one's node in `/dev/bus/usb` for
  reading, writing and ioctls; its folder in sysfs (from `/sys/dev/char/189:N`) and
  udev's record of it (`/run/udev/data/c189:N`), read-only; and `/sys/bus`,
  `/sys/class` and `/dev/bus/usb` to list, where libudev and libusb look for devices.
  libusb under the sandbox finds the shared devices and no other: the rest have no
  readable folder. The seccomp filter already allows the uevent netlink socket libusb
  watches for hotplug. The helper hands FreeRDP the devices by bus address, not by
  vendor and product ID, so it opens exactly those: a matching device plugged in during
  the session isn't covered, and FreeRDP 3 crashes on a device it can't open
  (`udev_free` on `udev_init`'s failure path). For the same reason a device whose sysfs
  folder can't be found is left out. One unplugged and plugged in again gets a new
  address, and stays local until the session is reconnected.
- **Listing a folder** (devices, above) is landlock's `READ_DIR` alone: the names in it
  and in the folders beneath, not the files' contents. Device nodes no longer open
  `/sys/devices` and `/sys/dev/char` along with them.

`transom-engine --sandbox-selftest` applies the policy of a session that shares nothing
and then tries what it must refuse; `scripts/verify.sh` runs it through
`scripts/sandbox-check.py`, against a fake home folder and session bus.

### What a compromised helper still holds

Even sandboxed, the helper has what the session needs:

- the session itself: the remote desktop, the input sent to it, and the clipboard and
  folders the profile shares;
- the session's passwords (server and RD Gateway);
- with Kerberos, the ticket cache: tickets for other services, too;
- the USB devices the session shares, which it can send anything, as the server can;
- with hardware decoding, the GPU's render node: no display or mode setting, but the
  GPU driver's ioctls, which are kernel code;
- the network;
- FreeRDP's licence cache, which later sessions read: a licence it writes there is
  parsed by the FreeRDP of a later session to the same server.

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

- **Video frames** (no GPU here, so with stand-ins): memfds take the place of dmabufs
  in the tests, which accept tmpfs for that. A frame crosses the socket with its
  descriptors, the UI sees the helper's bytes through them, and dropping the frame
  sends its release; descriptors stay with their message when it is read in parts; a
  frame replaced while the socket is busy is released without being sent. Scripted
  helpers that send too few or too many descriptors, another format, an oversized
  frame, a plane outside its buffer, a socket as the buffer, an overlapping region, or
  more frames than the UI holds all end the session. The property tests and the fuzz
  target cover video layers, and check that no message claims more than 64
  descriptors.
- **The sandbox's grants:** policy tests against fake `/dev`, `/sys`, `/run` and `/etc`
  folders (the first render node, the GPU's PCI folder, the configuration files; the
  shared USB devices and only those); a containment test that a folder listed only can
  be listed, with its subfolders, and its files not read.
- **libusb under the sandbox** (libusb 1.0.29 built with udev, the build container, the
  helper's policy code applied by a scratch program): in a privileged container with a
  fake sysfs on tmpfs, a udev record and a node per device, for a session that shares
  one of two devices, libusb listed exactly that one and opened it. With the nodes as
  character devices with no driver behind them (the kernel here has no USB), opening
  the shared one got `ENXIO` from the kernel, past landlock, and the other `EACCES`.
  Without a udev record it worked the same; without `/dev/bus/usb`, and in the plain
  container with no USB at all, libusb started and found nothing, under the sandbox as
  without it.
- **FreeRDP's URBDRC in the sandboxed helper**, with the same fake device (its node a
  regular file) and a throwaway xrdp: the real helper gave FreeRDP `addr:1:2`, and
  URBDRC, loaded once the session was up, found the device through libusb and
  registered it; the session ran 15 s and closed normally, as in-process. xrdp never
  opens the channel, so nothing was transferred. When libusb couldn't find the device
  (libudev refusing the fake sysfs, which isn't one), FreeRDP crashed in both: the
  in-process test program died of `SIGSEGV`, while in the helper the session ended
  with "the engine process stopped unexpectedly (signal: 11 (SIGSEGV))". A session
  whose USB selector matches no attached device runs in the helper without the
  channel (`a_session_that_shares_usb_devices_runs_in_the_helper`).

**Not verified here:** hardware video decoding itself (no GPU: VA-API in the sandboxed
helper and the UI's import of its dmabufs haven't run, nor has
`scripts/hwdec-check.sh` in helper mode); a real USB device, URBDRC under the sandbox
past registering a device, and `scripts/usb-check.sh` in helper mode (no USB here, and
neither xrdp nor GNOME Remote Desktop offers the channel); macOS and Windows (ADRs 0011
and 0010 say what was checked there); the
packages' builds (Flatpak, AppImage, .deb, .rpm, Arch); and the app itself with
`TRANSOM_ENGINE=helper` on screen.

## Deferred

- **Other systems.** macOS is ADR 0011: a Seatbelt profile the helper applies itself,
  which needs no signing; App Sandbox and an XPC service wait for a Developer ID.
  Windows is [ADR 0010](0010-engine-helper-windows.md): an AppContainer per running
  helper, over two pipes; brokering devices for it is still to do.
- **USB devices plugged in during a session**, in helper mode. The sandbox can only
  grant devices that are there when it is applied. Taking new ones needs the UI to open
  them and pass the descriptors, and FreeRDP's URBDRC to take a descriptor
  (`libusb_wrap_sys_device`), which is an upstream patch. Until then, a device plugged
  in (or back in) during a session is shared from the next connection on.
- **USB devices in the macOS helper**: sessions that share USB devices stay in-process
  there (ADR 0011).
- **VA-API drivers that need more than a render node** (NVIDIA's), if they matter.
- **A shared-memory transfer** for large updates, if the copies show in profiles.
- **Making the helper the default**, once the sandbox is applied and every check
  script passes through it.
