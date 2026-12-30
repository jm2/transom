# Open-issue burndown plan

As of 2026-12-27: `main` at `7e32f01`, v0.2.1 released 2026-12-24. Open issues: #69, #27,
#21, #20 (with draft PR #48) and #18. Each issue's checklist was checked against the code,
so this plan says what is actually left, not only what the boxes say.

Sizes: **S** under a day, **M** 1–3 days, **L** 1–2 weeks, **XL** several weeks.

## 0. Progress (2026-12-30)

M0 to M4 are merged ([#72](https://github.com/jm2/transom/pull/72)); #18's and #27's
boxes are ticked to match. The fuzz targets followed in
[#76](https://github.com/jm2/transom/pull/76), and the helper's video, USB devices, Flatpak
check, macOS and Windows versions (the M6 rows) in
[#77](https://github.com/jm2/transom/pull/77); #18's boxes are ticked to match, except
Windows' device brokering. Since then: FreeRDP 3.35.1 for the Flatpak, AppImage and
Android (#69's security advisory), and a test of #21's clipboard calls against Windows'
own clipboard, in a window station of its own. #27's notes say what is left of it,
including the Flatpak SDK-update failure, which came back. The rest of this plan is kept
as it was written; the code references in it are to `7e32f01`.

| Milestone | Done | Not checked here (no Windows, macOS, GPU, RD Gateway or Windows servers) |
|---|---|---|
| M0 | #27's done boxes ticked; #71 opened (Windows FreeRDP from source); `main` merged into `spike/ironrdp-engine` (#48) with a disconnect fix | #69's triage: MSYS2's and Homebrew's sites and repositories were out of reach |
| M1 | Hardware H.264 off for the session at its first failure; at most 5 redirections; the redirected computer named in the tab; FreeRDP's server and gateway passwords cleared once signed in; libsecret's binary calls. Windows: `transom-view-win32`, the clipboard race and concealed formats (#21), the folder walk by handle and file identity, no WER dumps, the installer folder's ACL | All of the Windows part (built and linted for Windows only); VA-API; the gateway's passwords; the tab title in the app |
| M2 | RD Gateway messages (a dialog); **sharing a folder no longer shares every mounted volume** (a bug since 2026-11-23); the same channels on every attempt; no heartbeats or UDP transport; why the Flatpak and AppImage have no software H.264 | A gateway; Windows servers (auto-detect without rdpdr) |
| M3 | ADR 0008 (proposed); the view ends a session whose engine thread stops silently | Windows, Server 2025, gnome-remote-desktop reruns with the merged spike |
| M4 | ADR 0009; `transom-engine`, a helper process per connection with `TRANSOM_ENGINE=helper` (opt-in), sandboxed with `transom-view-sandbox` (landlock, seccomp); `verify.sh` runs its self-test, and each Flatpak build runs it in Flatpak's sandbox. Since then: hardware-decoded video crosses as dmabufs, and USB devices run in the helper | Shared folders, devices and Kerberos under the sandbox; VA-API and a real USB device through the helper; the AppImage and distribution packages with the helper; the app on screen in helper mode |
| M6, macOS helper | ADR 0011; the helper on macOS with `TRANSOM_ENGINE=helper`, sandboxed with a Seatbelt profile that needs no signing; in Transom.app; its self-test in `cargo test` and `check-macos-bundle.sh`. Microphone and smart-card sessions stay in process there | Everything on macOS (linted for macOS only; CI runs the tests): a session through the helper, sound, printers, serial ports and shared folders under the profile |
| M6, Windows helper | ADR 0010; the helper on Windows with `TRANSOM_ENGINE=helper`, in an AppContainer of its own per running helper (a job, a handle list, mitigation policies, no child processes), over two pipes; in the bundle and the installer, which let AppContainers read the install and configuration folders; its self-test (`transom-engine --sandbox-check`) in `build-windows.ps1`, and two Windows-only tests. Sessions that share devices or folders, use the microphone or Kerberos sign-in, or connect to this computer stay in process | Everything on Windows (built and linted for Windows only; CI runs the tests): the AppContainer itself, a session through the helper (NTLM through Windows' SSPI, TLS, a gateway, H.264, sound), the pipes' shutdown, the installer's permissions, GitHub's runners with AppContainers |

**Still needs the maintainer:**

- `.github/workflows/release.yml` must build the helper for the `.deb` and `.rpm`, whose
  packages now include it (this session couldn't push workflow changes):

  ```diff
  @@ jobs: (Build .deb)
  -          cargo build --release --locked -p transom
  +          cargo build --release --locked -p transom -p transom-engine
  @@ jobs: (Build .rpm)
  -          cargo build --release --locked -p transom
  +          cargo build --release --locked -p transom -p transom-engine
  ```

- Optionally, `.github/workflows/ci.yml` can build the helper with the app for the macOS
  bundle (`build-macos.sh --no-build` builds it itself when an earlier step didn't):

  ```diff
  @@ jobs: build-macos (Clippy, build and test)
  -          cargo build --release --locked --target aarch64-apple-darwin -p transom
  +          cargo build --release --locked --target aarch64-apple-darwin -p transom -p transom-engine
  ```

- `.github/workflows/ci.yml` should build the Windows helper with the app, so that the
  zip it bundles has the helper and `build-windows.ps1` checks its sandbox (without it,
  the script warns that the bundle has none). The release workflow builds it already,
  through the script:

  ```diff
  @@ jobs: build-windows (Clippy, build and test (whole workspace))
  -          cargo build --release --locked --target ${{ matrix.rust_target }} -p transom
  +          cargo build --release --locked --target ${{ matrix.rust_target }} -p transom -p transom-engine
  ```

- ADR 0008's go or no-go; an advisory or point release for the drive-sharing bug; v0.2.2;
  the signing accounts (M6).

**Found while doing it, and fixed after #72:** "TLS Only" asked for HYBRID_EX too, and
signed in with NLA where the server had it; two of FreeRDP's command-line callbacks
(`ChooseSmartcard`, `GetAccessToken`) read from a terminal, and the other two Transom
inherited (`LogonErrorInfo`, `RetryDialog`) wrote to FreeRDP's log; `TRANSOM_ENGINE_HELPER`
picked the helper program from the environment, as `LD_PRELOAD` could.

## 1. Where each issue stands

| Issue | Subject | Actual state | Left | Milestone |
|---|---|---|---|---|
| [#69](https://github.com/jm2/transom/issues/69) | Bundled libraries changed (MSYS2 ×5, Homebrew dav1d) | Not triaged yet. None of the changes is confirmed as a security fix | S triage, M release | M1 |
| [#27](https://github.com/jm2/transom/issues/27) | Security hardening follow-ups | 6 boxes ticked. **4 more are done but not ticked**, 1 is mitigated, 2 are partly done, 6 are open, plus Windows Error Reporting, left over from a ticked box | 6×S, 2×M, 1 decision, 1 needs accounts | M0, M1, M2, M6 |
| [#21](https://github.com/jm2/transom/issues/21) | Windows clipboard: read race, concealed formats, folder walk, file identity | Open. The macOS seam the first two need already exists | M (+ a decision) | M1 |
| [#20](https://github.com/jm2/transom/issues/20) / [#48](https://github.com/jm2/transom/pull/48) | IronRDP as a second engine | Step 1 spike is about 80% done. The PR has merge conflicts and is 8 commits behind `main` | M to finish step 1; XL for steps 2–3 | M3, M5 |
| [#18](https://github.com/jm2/transom/issues/18) | Run the engine in a sandboxed helper process | Nothing under "Work required" has started | XL | M4, M6 |

## 2. M0: housekeeping (about an hour, no code)

**#27: boxes to tick, with the evidence:**
- *Pin the release containers by digest.* Every `container:` in `release.yml` and `ci.yml` is
  pinned `@sha256:`, and `scripts/container-pins.py` runs a daily check that opens an issue
  when a tag moves (v0.1.4).
- *Dispatch releases with `--ref vX.Y.Z`.* `release.yml` refuses a run whose ref isn't the tag
  (lines 2–3 and 68) and refuses a tag that isn't annotated (line 89).
- *Add a tag-creation rule.* The "Release tags: only admins create" ruleset (id 29224646) has a
  `creation` rule on `refs/tags/v*`.
- *macOS bundle's OpenSSL, modules and GIO modules.* Handled by `scripts/build-macos.sh:396-400`
  and `build-aux/macos/bundle-check.c`, and CI runs the app with Homebrew moved aside (v0.1.4).
  Nothing in the build mentions **fontconfig**: confirm with
  `scripts/check-macos-bundle.sh --hide-homebrew` before ticking this one.

**#27: mitigated (close it, or add a retry):**
- *Flatpak "Invalid cross-device link".* `release.yml:160-162` moved the x86_64 job to
  `ubuntu-26.04`, and CI's `ubuntu-latest` is 26.04. If it comes back, add one retry around
  the SDK install.

**#27: partly done (reword these boxes):**
- *VA-API decode leak.* A hardware decode error already switches that surface to software and
  drops its decoder (`gfxvideo.rs:748`, `fall_back_to_software` at `:574`). What's left is the
  session-wide limit in M1.
- *Redirection cap.* The IronRDP spike has one (five per connection). The FreeRDP engine still
  has none (M1).

**#48:** merge `main` in (GitHub reports `mergeable_state: dirty`) and rerun the macOS job,
which was cancelled.

## 3. What sets the order

- **The engine protocol should settle before #18 fixes an IPC format.** #27's gateway messages
  add a new engine event and reply, and #20 adds an engine choice to `SessionConfig`. Land
  those first, so the helper's protocol carries the final set of messages.
- **The helper on macOS needs signing.** An XPC service under App Sandbox (#18, phase 2) needs
  real signing with entitlements (#27, packaging).
- **One probe serves two items.** #27's "turn off unused channels" and PLAN.md Phase 4b's
  "capability reporting" both need a record of which FreeRDP channels load and open for which
  settings. Build that probe once.
- **#21 decides where Windows `unsafe` code lives.** That crate is also the home for #27's
  Windows Error Reporting item and, later, #18's AppContainer work on Windows.
- **#69 closes only with a release.** The bot closes the issue once a release records the new
  versions (`scripts/bundled-versions.py --write`). Ship it with M1's fixes.

## 4. Milestones

### M1: v0.2.2, Windows clipboard fixes and small hardening (1–2 weeks)

A security release that also carries #69's rebuilds.

**1. Triage #69 (S).** The rule (docs/packaging.md, SECURITY.md) is to rebuild when a change
fixes a security problem. How reachable each library is from what a server sends:

| Package | What uses it in Transom | Priority |
|---|---|---|
| `ffmpeg` 9.1-3 → 9.1-4 (MSYS2) | Windows decodes the server's H.264 in software | **High.** Check the MSYS2 PKGBUILD diff for new patches |
| `glib2` 2.90.3-1 → 2.90.3-2 (MSYS2) | Everything | Check the diff |
| `gdk-pixbuf2` 2.44.8-1 → -2 (MSYS2) | Image loading | Check the diff |
| `libtiff` 4.7.2-2 → -3 (MSYS2) | TIFF images copied locally (`LOCAL_IMAGE_TYPES`, `clipboard.rs:1546`). Not reached by server data | Low to medium |
| `dav1d` 1.5.5 → 1.6.0 (Homebrew) | Linked by FFmpeg, but Transom only opens the H.264 decoder | Low |
| `zvbi` 0.2.46 → 0.2.47 (MSYS2) | FFmpeg's teletext decoder. Not reached | Low |

A `-N` revision bump with no new patch is just a rebuild, which isn't a reason to release on
its own. Either way, the v0.2.2 rebuild picks them all up.

*A structural gap this turns up:* Windows still bundles FreeRDP 3.34.2 because MSYS2 hasn't
packaged 3.35.0. Every other package has 3.35.0 (CHANGELOG, 0.2.1). Building Windows' FreeRDP
from the Flatpak's pinned source, as the AppImage and Android builds do, would end that lag.
This would be a new issue (L).

**2. Fix #21, the Windows clipboard limits (M).** First decide where the Win32 calls live.
**Recommended:** a small FFI crate, `transom-view-win32` (Apache-2.0, on `windows-sys`, which
`transom-view-freerdp/Cargo.toml:21` already uses). Add it to the `unsafe` allow-list in
PLAN.md §9 and to `scripts/unsafe-inventory.py`, and make `transom-view` depend on it under
`cfg(windows)`. Two of the four fixes are in the widget (`clipboard.rs`), not the app, so an
app-side crate like `transom-macos` can't hold them, and C API users get the fixes too. The
alternative is maintained crates (`clipboard-win`, `same-file`), with no `unsafe` in-tree.
But `same-file` compares the 64-bit file index, not the 128-bit `FILE_ID_INFO` that ReFS needs.

- **a. The read race.** Install a default Windows probe in `transom-view` through the existing
  `PlatformClipboard` seam (`clipboard.rs:64`; macOS installs its probe at `session.rs:83`),
  with `change_count = GetClipboardSequenceNumber()`. Then, in `data_requested`, record the
  count when the request arrives and compare it again after the read. Today `changed_unseen()`
  runs only before the read (`clipboard.rs:485`), and the check after the read (`:563`) looks
  only at the epoch. **Risk:** `accept_own_write` (`:309`) expects exactly one increment per
  write of our own. Measure what GDK-win32's delayed rendering does to the counter in the
  Windows 11 VM before relying on it.
- **b. Concealed entries.** Check first whether GDK already lists
  `ExcludeClipboardContentFromMonitorProcessing` among the clipboard's formats. If it does,
  adding it to `CONCEALED_TYPES` needs no Win32 code. `CanIncludeInClipboardHistory` and
  `CanUploadToCloudClipboard` mark a secret only when their value is 0, so those need a read of
  their data, not just a presence check.
- **c. The folder walk.** Win32 has no `openat`. Open each directory with
  `FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT` and without `FILE_SHARE_DELETE`,
  so nothing can rename or replace it while the walk holds it. Reject reparse points through
  the handle, and enumerate with `GetFileInformationByHandleEx(FileIdBothDirectoryInfo)`. Or
  use `NtCreateFile` relative to the directory handle, which is a real `openat`.
- **d. File identity.** Record (volume serial number, `FILE_ID_128`) from the handle when a file
  is offered, and compare in `open_offered` (`clipboard.rs:1044`).
- **Tests:** unit tests with a fake probe; `tests/servers/windows/clipboard-check.sh` in the
  VM; a junction-swap test for c and d on Windows CI (creating a junction needs no admin
  rights). Then update the Windows limits in docs/security.md.

**3. #27's small items (S each):**
- **VA-API, session-wide.** On the first hardware decode error in a session, call
  `request_disable()` (`gfxvideo.rs:133`) so that surfaces created later start in software too.
  Today a server can create, break and delete surfaces over and over, getting a new hardware
  decoder each time. FFmpeg 9.1 fixes the CVE in the packages that bundle FFmpeg. The AppImage
  uses Debian's 7.1.x and the distro packages use the system's FFmpeg, so this limit matters
  there.
- **Redirection cap and title, FreeRDP engine.** Count redirections per connection in
  `redirect()` (`engine.rs:963`) and refuse after 5, the IronRDP engine's limit. Show the
  target in the tab's title or subtitle: `EngineEvent::Redirecting` already reaches the view
  (`view.rs:803`), but the app uses it only in the credential prompt (`session.rs:208`).
- **Clear FreeRDP's passwords once signed in.** Call `forget_server_password`
  (`engine.rs:1105`) on `CONNECTION_STATE_ACTIVE` as well as on NEGO, and clear the gateway
  password once the tunnel is up. Auto-reconnect uses its cookie. A full re-authentication goes
  back through `authenticate_ex`, which asks the user or reads the keyring.
- **libsecret.** `password_lookup_future` returns a `GString`, which is freed without being
  zeroed (`secrets.rs:30`). Use the binary lookup (`SecretValue`, in non-pageable memory and
  zeroed when freed) if the `libsecret` crate binds it. Otherwise, document the limit.
- **Windows Error Reporting.** Exclude Transom from WER dumps (`WerAddExcludedApplication`, or
  `WerSetFlags` with `SetErrorMode`), to match `disable_core_dumps` on Unix (`main.rs:58`).
  Needs the crate from item 2.
- **Installer ACL for a custom folder.** The `Icacls` and `LockFolder` helpers already exist
  (`build-aux/inno/transom.iss:175-185`) for the ProgramData folders. Apply them to `{app}` on
  per-machine installs outside `{autopf}`. Otherwise a folder like `C:\Transom` inherits
  Authenticated Users' Modify right from `C:\`, and any account can put a DLL next to
  `transom.exe`.

**Release:** follow docs/packaging.md, then `scripts/bundled-versions.py --write`. #69 closes
itself after that.

### M2: engine protocol items (1–2 weeks)

- **RD Gateway messages in the UI (#27, M).** Set `PresentGatewayMessage` in the FreeRDP
  engine. Add `EngineEvent::GatewayMessage { kind, consent_required, text }` with a reply, the
  way `CertificatePrompt` works, and an Adw dialog: Accept or Decline for consent, OK for a
  service message. The IronRDP engine refuses gateway profiles for now. Test:
  `scripts/gateway-check.sh` with a consent message configured on the Server 2025 gateway.
- **Turn off unused channels (#27, M).** Build the probe first: connect with each kind of
  profile and record which channels load and open, in a container as
  `scripts/devices-check.sh` does. It doubles as Phase 4b's capability reporting. Then turn
  off heartbeat and multitransport, don't load rdpdr when there are no devices, and avoid
  rdpsnd's fake mode unless the microphone (audin) needs it. **Measure before touching
  network auto-detect:** Windows uses it to judge bandwidth, and the IronRDP spike found that
  unanswered probes read as 0 kbps. `view-check`, `latency-check` and `audio-check` must not
  change.
- **Software H.264 in the Flatpak and AppImage (#27).** A decision (§5).

### M3: finish IronRDP step 1 (#20, #48; about a week)

- Merge `main` in and rerun the macOS job.
- The step-1 checks still open:
  - rerun the Windows 11 checks on connector 0.13, session 0.14 and sspi 0.24;
  - Windows Server 2025: NTLM, view, input, clipboard;
  - RD Gateway: implement it, or record it as a gap;
  - the failing first runs (input-check failed once in 5, the clipboard focus check once in
    4): run each 20 times on both engines, to tell an engine bug from a test-setup bug.
- **Write ADR 0008, go or no-go for step 2,** from the spike's findings: sspi logs credentials
  in plain text at trace level; ironrdp-connector forces sspi's `scard` feature, which brings
  heapless's advisories with it; rustls deprecates ring; picky is still a release candidate;
  there's no Kerberos single sign-on and no PC/SC; the gateway status; reassembly caps are
  upstream work.
- **Merge policy (recommended):** merge the engine-neutral commits now (for example
  `7a97eba`, which ends the session when an engine thread stops without saying so, and the
  scripts' `ENGINE=` switch). Keep the IronRDP crate on its branch until the ADR says go,
  because it grows `Cargo.lock`, `cargo-sources.json` and the `deny.toml` exceptions for every
  build, even while the app doesn't use it.

### M4: #18, the Linux helper process (several weeks; the largest item)

1. **ADR 0009: where the process boundary is, and the protocol.** The engine API is already
   message-shaped: `EngineCommand` goes in and `EngineEvent` comes out
   (`transom-view-core/src/engine.rs:367-575`). That covers most of the protocol. What can't
   cross as it is:
   - `SharedFrame`, an `Arc<Mutex<FrameData>>` (`engine.rs:225`), becomes a memfd framebuffer
     mapped by both processes, plus messages for damage and generation. A resize sends a new
     memfd.
   - `VideoUpdate` dmabufs (`OwnedFd` plus `keepalive`, `video.rs:163-233`) go over
     `SCM_RIGHTS`, with a release message back. The `keepalive` turns into protocol: the helper
     has to know when the UI is done with a frame.
   - Replies to `AuthRequired` and `CertificatePrompt`, and the waker, abort and finished
     signals, need request IDs and replies.
   - `SessionConfig` carries passwords (`SecretString`). It goes once over the socket, never in
     argv or the environment.
   - Clipboard file streams already go in chunks.

   Encoding: length-prefixed postcard over a socketpair. Pass file descriptors with rustix's
   `sendmsg` and `recvmsg` (safe code, and rustix is already a dependency), so the protocol
   crate needs no `unsafe`.
2. **Crates.** `transom-view-ipc` holds the protocol for both sides and gets fuzzed. A proxy
   `RdpEngine` goes in `transom-view`. The helper binary, `transom-engine`, runs
   `transom-view-freerdp`. During the transition, a setting chooses in-process or helper, so
   every check script can run both ways.
3. **Containment**, set up in the helper before it connects:
   - `PR_SET_NO_NEW_PRIVS`, and dumpable off;
   - close every other file descriptor;
   - landlock: read system libraries and the DNS, Kerberos and OpenSSL configuration; write
     nothing; reach only the folders shared as drives;
   - seccomp: deny `ptrace`, `process_vm_*`, `bpf`, mount, `unshare`/`setns`, `keyctl` and the
     like;
   - no session bus, no display.
4. **Devices.** The pcscd, CUPS and PulseAudio sockets are passed or allowed per connection.
   USB: done another way, without an upstream patch. Before applying its sandbox, the
   helper grants the device nodes (and their sysfs and udev records) of the devices the
   connection shares, and names them to FreeRDP by address. Taking a device plugged in
   during a session would still need URBDRC to accept file descriptors
   (`libusb_wrap_sys_device`); until then it is shared from the next connection on
   (docs/usb.md).
5. **Kerberos and Remote Credential Guard** need the ticket cache in the helper. Document that
   residual risk.
6. **Tests.** `scripts/verify.sh` checks that the helper can't open `$HOME`, reach D-Bus or
   `ptrace` the UI. Every `*-check.sh` passes through the helper. view-check stays
   pixel-exact, and the extra copy stays within PLAN.md §4's budget (an idle desktop under 5% of
   a core) and latency-check's current 26–31 ms.
7. **The Flatpak** runs the helper too, as defence in depth.
8. **Once the helper exists, the UI must treat its messages as untrusted.** A compromised
   helper is the new attacker. Bound every size and rectangle in the IPC decoder, and fuzz it.

Then update docs/security.md and the README's rows.

### M5: IronRDP step 2 (only if ADR 0008 says go)

Run IronRDP inside M4's helper. A connection's engine is chosen in `SessionConfig` and the
profile. `.rdp` files and `rdp://` links default to IronRDP, the UI shows which engine a
session uses, and every check script runs against both engines. Review IronRDP's `unsafe` and
dependencies the way Transom's own are reviewed. Decide what a file with gateway settings
does: ADR 0008 proposes refusing it from the confirmation dialog and offering to import it,
until IronRDP's gateway client passes `gateway-check.sh`.

### M6: signing on macOS and Windows, then the helper there

- **Signing (#27).** Apple Developer ID, with notarisation and the hardened runtime. Windows
  Authenticode, through a signing service (SignPath's free plan for open-source projects, or
  Azure's) or a certificate. Both need accounts, and Apple's costs money (§5).
- **#18, phase 2.** On macOS, done without signing: the helper applies a Seatbelt profile
  to itself (ADR 0011), opt-in as on Linux. App Sandbox or an XPC service, which ADR 0011
  compares, can follow once there is a Developer ID. On Windows, done as an AppContainer
  per running helper (ADR 0010; low integrity was rejected: it still reads every file),
  opt-in as elsewhere, not yet run on Windows. Left: brokering devices and folders to
  it (sessions that share them stay in process), Kerberos sign-in, and win32k lockdown.

### Ongoing

- Bundled-library issues like #69: triage within a few days, and release when a change is
  security-relevant.
- #18, phase 3: a human review of the engine's roughly 250 `unsafe` sites
  (docs/unsafe-review.md), tier 1 first. Fuzz targets for clipboard formats and file lists,
  GFX region handling, pointer images, and the IPC protocol once M4 adds it.
- #20, step 3: parity work, mostly upstream (Kerberos single sign-on from the ticket cache,
  PC/SC smart cards, VA-API through IronRDP's public `H264Decoder` trait).

## 5. Decisions for the maintainer

1. **Where Windows `unsafe` code lives (#21).** Recommended: a new `transom-view-win32` crate.
   The alternative is third-party crates.
2. **Software H.264 in the Flatpak and AppImage (#27).** Today they use H.264 only with VA-API.
   Note that VA-API decoding still runs FFmpeg's H.264 parsing (SPS, PPS, slice headers,
   reference lists) inside Transom's process. Turning on software decoding adds FFmpeg's
   macroblock decoding, not the whole decoder. **Recommended:** keep it off until #18 contains
   FFmpeg, then turn it on inside the helper.
3. **Signing.** Who holds the Apple Developer and Windows signing accounts, and the cost.
4. **IronRDP.** Go or no-go after M3, and whether the crate merges before step 2 begins.
5. **Order.** The helper (#18) before IronRDP's step 2, as #18 itself says, or the other way
   round. **Recommended: the helper first.** It contains FFmpeg and every connection. Step 2
   covers only files and links, and still needs gateway work.
6. **Windows FreeRDP from source** (found while triaging #69): build it from the pinned source
   rather than wait for MSYS2.

## 6. Risks

- **Frame transfer cost.** One frame of a 4K desktop at 200% is 33 MB. The helper must use
  shared memory and send only damage, never copy whole frames.
- **Windows' clipboard counter** may not move by exactly one per write (M1, 2a).
- **IronRDP's pace of change.** It has had a breaking release every 1–3 months: pin it, and
  budget time for upgrades.
- **Test machines.** M1, M2 and M3 all need the Windows 11 and Server 2025 VMs. Schedule that
  VM work together.
