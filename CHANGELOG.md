# Changelog

All notable changes to Transom are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

- **Linux:** the RDP engine can run in a process of its own, one per connection: start
  Transom with `TRANSOM_ENGINE=helper` in its environment. A crash in the engine then
  ends that connection with an error instead of closing Transom. It is a first step
  ([#18](https://github.com/jm2/transom/issues/18)), and not yet the default. Before it
  connects, the helper sandboxes itself (landlock and seccomp): an exploited engine can't
  read your home folder, reach the session bus or the display, run programs or trace
  other processes. It keeps the network and what the connection shares; on a kernel
  without landlock (before Linux 5.13) the rules for files don't apply, and it logs a
  warning (docs/security.md, "The helper's sandbox"). H.264 is decoded on the GPU in
  this mode too, where VA-API works, and the frames reach Transom without a copy; the
  helper's sandbox opens the GPU's render node for it. Connections that share USB
  devices run in the helper as well, with the devices attached when they connect: one
  plugged in, or plugged back in, during the session is shared from the next connection
  on (docs/usb.md). With Kerberos, the helper gets the ticket cache `KRB5CCNAME` names,
  or else the one krb5.conf names. Every Linux package installs the helper,
  `transom-engine`, next to `transom`, the only place Transom runs it from.
- **Windows:** `TRANSOM_ENGINE=helper` runs each connection's engine in
  `transom-engine.exe`, in an AppContainer of its own: an exploited engine can't open
  your files, Transom's process or other programs, start programs, or reach the
  clipboard or other windows; it keeps the network and its connection. Not yet the
  default, and not yet tried on Windows itself. Connections that share devices or
  folders, record from the microphone, sign in with your Kerberos tickets, or connect
  to this computer keep their engine in Transom's process (docs/security.md, "The
  helper's sandbox on Windows"). The installer and the zip include the helper; the
  installer lets AppContainers read Transom's folders in the install folder and
  FreeRDP's machine-wide configuration folders. A zip unpacked outside Program Files,
  into a new folder of its own (as Extract All does), needs
  `icacls "<folder>" /grant "*S-1-15-2-1:(OI)(CI)RX" /T` for the helper to start
  (the quotes keep PowerShell from reading the parentheses).
- RD Gateway messages: terms a gateway asks you to accept before connecting are shown
  in a dialog, to accept or decline (declining ends the connection), and the notices
  it sends during a session in another. FreeRDP printed them to a terminal and read
  the answer from it, so without one a gateway with terms ended the connection.

### Changed

- Transom no longer asks servers for heartbeats, which FreeRDP received and did nothing
  with, and declines a server's offer of the UDP transport even when the system's
  FreeRDP was built with its experimental UDP support. Network auto-detection stays on.
- **macOS:** ⌘↩ also toggles fullscreen, as Ctrl+Alt+Enter does elsewhere (⌃⌘F still
  works). With Send ⌘ as Ctrl on, ⌘↩ no longer reaches the remote computer as
  Ctrl+Enter: press ⌃↩ for that.

### Fixed

- If the RDP engine stops on an internal error (a panic on its thread), the session ends
  with an error saying so. The picture used to stay, frozen, with no sign that the
  session was gone.
- A second attempt to connect (after a server refused Remote Credential Guard, or
  after a redirection or a reconnection) kept the Remote Credential Guard channel
  loaded without Remote Credential Guard and, with sound off or left on the remote
  computer, asked the server for the sound. Each attempt now loads the channels the
  first one does.
- **TLS Only** connects with TLS. FreeRDP also asked the server for NLA's extended form
  (HYBRID_EX), and a server that has it, as Windows does, signed in with NLA: a
  computer whose NLA doesn't work for you couldn't be reached that way, and Windows's
  own sign-in screen didn't appear.
- Nothing waits on a terminal for an answer from FreeRDP. Microsoft Entra ID sign-in,
  Azure Virtual Desktop's ARM transport and smartcard sign-in, which Transom has no
  way to ask about and FreeRDP's own answers read from a terminal, stay off even when
  FreeRDP's machine defaults turn them on; a request to choose a smartcard is
  declined, one to retry is refused, and Windows's sign-in notices go to Transom's log.

### Security

- The Flatpak, AppImage and Android packages build FreeRDP 3.35.1, which fixes a
  security advisory (GHSA-j42h-58pj-5pfj).
- No new hardware H.264 decoder (VA-API) is created for the rest of the session the
  first time one fails: when it can't decode what the server sent, or can't be
  created. That surface and those not yet decoding go to software; a surface already
  decoding in hardware keeps its decoder, since a software decoder started mid-stream
  would show nothing until the server's next IDR frame. Before, a server could create,
  break and delete surfaces over and over, getting a new hardware decoder each time and
  repeating FFmpeg's leak on VA-API decode errors (CVE-2026-125252, fixed in FFmpeg
  9.1). That matters where Transom runs with an older FFmpeg: the AppImage bundles
  Debian 13's, and the distribution packages use the system's.
- A connection follows at most five server redirections, and ends at the sixth with a
  message that says so. FreeRDP follows any number, so two servers, or one that
  redirects to itself, could keep Transom connecting forever (over a thousand times in
  25 seconds against a test server). `scripts/redirect-check.sh` checks it against a
  fake server that does that.
- A session a server redirected to another computer says so in its tab, which names
  that computer and the connection it came from, so you can tell which computer you
  are typing into. Before, only a password prompt named it. The view has a new
  `redirected` signal for this.
- FreeRDP no longer holds the session's passwords once it is done with them: the RD
  Gateway's from when the tunnel is open, and the server's from when the server has
  signed you in. Before, both stayed in FreeRDP's settings, and in the copy it starts a
  redirection from, until the session ended. When FreeRDP needs one again (a
  redirection, a reconnection, RPC over HTTP signing in to the gateway again), Transom
  gives it the session's own copy or asks, as for the first sign-in.
  `scripts/redirect-check.sh` checks the server's against a fake server, which also
  sees each redirected connection sign in with it; the gateway's is untested here.
- On Linux, a saved password is read from the keyring with libsecret's binary lookup,
  and saved with its binary store, so it no longer passes through strings that are
  freed without being zeroed: one when reading, two when saving (one remains when
  saving). Building needs libsecret 0.19 or later (2019).
- A connection that shares a folder shared every mounted volume too. FreeRDP added a
  drive of its own for the disks, USB sticks and network shares mounted under `/media`,
  `/mnt`, `/run/media` or GVFS (on macOS, everything in `/Volumes`; on Windows, every
  drive letter), and for each one plugged in during the session. Only the folders the
  connection lists are shared now. The Flatpak's sandbox has no other volumes to share,
  unless it was given access to them.
- Clipboard on Windows: a copy made while the remote computer is reading the clipboard
  is no longer sent to it, and entries that password managers mark as hidden from
  clipboard monitors, or as kept out of the clipboard history or the cloud clipboard,
  are recognised: they're neither offered nor sent to the remote computer
  ([#21](https://github.com/jm2/transom/issues/21)).
- Clipboard files on Windows: copied folders are walked through folder handles, so a
  folder swapped for a junction or link during the walk isn't followed, and a file
  replaced after the copy isn't read, whether by a link or by another file.
- Windows: Transom turns off Windows Error Reporting for its own crashes, so no crash
  dump holds the session's password. Set `TRANSOM_CORE_DUMPS=1` to keep them when
  debugging a crash.
- Windows installer: an install for all users in a folder outside Program Files is
  made changeable only by administrators. Before, a folder such as `C:\Transom` let
  every account replace the DLLs Transom loads. Setup stops if the folder, or one above
  it, is a link, so those permissions can't go to the folder a link leads to.

## [0.2.1] — 2026-12-24

Adds Android as a first-class platform, touchscreen input and narrow layouts on every
platform, and updated bundled libraries with security fixes. Version 0.2.0 was tagged
but not released, because a check in its release run failed; 0.2.1 is the same Transom
with that check corrected.

### Added

- **Android:** a package for Android 12 and later, on arm64 and x86_64 alike: phones,
  tablets, Chromebooks and Googlebooks. It is the same app, through GTK's Android
  backend, with what Android needs: `rdp://` links and `.rdp` files from other apps,
  passwords encrypted with a key from Android's Keystore, the on-screen keyboard, a
  notification that keeps sessions connected while the window is hidden, and fullscreen
  on desktop Android. Devices (folders, printers, smart cards, USB), files on the
  clipboard and screen readers aren't available there. The package is on the releases
  page, not on Google Play.
- Touch screens, on every platform: tap to click, drag, long press for a right click,
  two fingers to scroll.
- Narrow windows, down to 320 pixels wide: the connection page and the tabs fit.

### Fixed

- The login dialog puts the keyboard focus on the first empty field. It was on Log In.
- An exported `.rdp` file is written whole or not at all, as screenshots already were: a
  full disk could leave half of one.

### Security

- The Android, macOS and Windows packages bundle GLib 2.90.3 (fixing CVE-2026-86469 and
  CVE-2026-140063) and libjpeg-turbo 3.2.2 (with zlib 1.4 security fixes).
- The Android package bundles PCRE2 10.50, incorporating twelve security advisories.
- The Flatpak, AppImage, Android and macOS packages bundle FreeRDP 3.35.0 (WinPR
  hardening, multi-chunk clipboard fix, and the USB open-failure crash fix upstream);
  the Windows packages stay on FreeRDP 3.34.2 until MSYS2 updates.
- The macOS and Windows packages bundle librsvg 2.63.5 (`RUSTSEC-2026-0592`), and the
  macOS package bundles libcbor 0.15.2 (`GHSA-jjp4-73pq-ppx9`).

## [0.1.4] — 2026-12-10

A security release, from the security review of the whole codebase.

### Security

- A saved password could go to a server without NLA, and without the prompt that
  says the server declined it, when FreeRDP connected again by itself during a
  session: after a connection lost while connecting, or a server redirection. A
  network attacker could drop the first connection once NLA had started and answer
  the retry with TLS only (a certificate prompt was the only warning). Transom now
  takes the password out of FreeRDP before every attempt, so each one asks again when
  it would go without NLA (unless the connection's security is set to TLS Only or
  Allow Legacy RDP Security, which send it as before).
- The security notes now say what NLA doesn't protect with NTLM (an NTLMv2 response
  goes to whoever completes the TLS handshake), and what Remote Credential Guard lets
  the server do during a Kerberos session.
- Windows: the `.rdp` file and `rdp://` link handlers the installer registers pass the
  file or link after `--`, so a link with quotes in it can't add command-line options.
  Before, such a link could add `--password-file`, and the first line of that file
  would have been used as the password for the link's server (after the confirmation
  dialog). Installing the next release with the file and link association selected
  (the installer keeps your earlier choice) updates the handlers.
- Windows: only the first argument after `--` is opened. A launcher that passes a link
  with quotes in it unescaped splits it into several arguments, and each was opened as
  a file: a link could add a file on another computer's share, and reading it would
  have sent that computer your Windows sign-in response (NTLM) before any dialog. The
  rest are now refused, and Transom says so.
- The dialog before connecting from a file or link no longer shows control, format
  (bidi among them) and other invisible characters in the names it shows, nor line and
  paragraph separators, which could make a file name, user name or domain read as
  something else, or add a line of their own (a fake "RD Gateway" line, say). Lines of
  an `.rdp` file or link that contain such characters are ignored, and the certificate
  prompt leaves them out of the names it shows too.
- Computer and RD Gateway names, from a file, a link, a server's redirection or the
  connection editor, must be ASCII names or IP addresses in the usual form. Shorthands
  the system resolver also reads as an address, such as `2130706433` or `0x7f.1` for
  127.0.0.1 and `10.1` for 10.0.0.1, are refused, so the dialog can't show one address
  while Transom connects to another; so are raw Unicode names, which can mix lookalike
  letters from different scripts (type an international name in its `xn--` form). A
  saved connection with an address written that way no longer connects, with a
  message saying why, and the connection editor marks the address to correct.
- Clipboard: a server can no longer make Transom hold gigabytes of memory by asking
  for many pieces of a copied file at once (it gets at most four reads at a time), nor
  fill your disk with a paste of its files, whose sizes it declares itself: a paste
  that wouldn't leave 1 GiB free when it starts, or is over 64 GiB, is refused (free
  space is checked once, so other programs writing meanwhile can still use it up; if
  the system can't tell how much is free, only the 64 GiB limit applies). When the
  server lists every file's size, that happens before anything is written; a file
  listed without one is checked when the server gives its size, before that file is
  written, and if the paste is refused then, Transom deletes the files already written
  for it (and logs a warning if it can't). Text,
  HTML and images copied on this computer are read only up to 64 MiB,
  and an image's size is checked from its header before it is decoded for the remote
  computer, so a small image that declares a huge size can't exhaust memory. Images
  are read as PNG, JPEG, TIFF or BMP files (Windows offers screenshots as BMP, read
  in the 24- and 32-bit forms Windows produces; many macOS applications offer TIFF),
  and are still decoded and encoded again before they're
  sent, so the file's metadata, such as comments or where a photo was taken, stays
  on this computer. An image copied only in another format (GIF, WebP, …) is no
  longer offered to the remote computer.
- Clipboard: files from the remote computer named after a Windows device with a
  superscript digit (`COM¹`, `LPT³`) or after the console (`CONIN$`, `CONOUT$`), or
  whose name ends in a dot or a space, which Windows ignores, are no longer pasted.
- The prompt for a certificate Transom can't verify now defaults to Cancel. It can
  appear in the middle of a session, after a redirection or through an RD Gateway, and
  pressing Enter while typing trusted the certificate for good; remembering it now
  takes a click.
- A list of trusted certificates (`known-hosts.toml`) that can't be used is no longer
  silently replaced with an empty one, after which an attacker's certificate would get
  the mild first-visit prompt instead of the "Server Identity Changed" warning.
  Transom now tells you at startup: a damaged file is moved aside without overwriting
  an earlier copy, and one it can't read is left alone and nothing is remembered until
  it's readable again. Entries it can't read are kept and count as a changed
  certificate, and two Transom processes no longer drop each other's certificates.
- `.rdp` files are read without blocking the window and only up to the 1 MiB an `.rdp`
  file may be, so opening a FIFO, a device or a huge file can't hang Transom or fill its
  memory.
- Transom no longer builds against FreeRDP older than 3.33.1 (it used to only warn),
  and refuses to connect when the FreeRDP library it runs with is older, with a message
  that says so. Older releases have known security problems a server can exploit,
  among them, in 3.15 to 3.32, a use-after-free when the server resizes the desktop
  while the screen is being painted. The packages already required 3.33.1; this covers
  builds from source and a library replaced after installation.
- A server can no longer make Transom commit about 2 GiB of memory as it connects by
  choosing a huge desktop: the largest accepted is now 134 million pixels (512 MiB per
  copy of the screen), which still covers a 3×3 wall of 4K monitors or three 8K ones
  side by side, and Transom's own copy takes memory only as it's drawn.
- Connections require TLS 1.2 or later and OpenSSL security level 2, set explicitly
  rather than left to FreeRDP's defaults.
- Linux and macOS: Transom turns off core dumps, which would hold the session's
  password. Set `TRANSOM_CORE_DUMPS=1` to keep them when debugging a crash.
- FreeRDP reads settings for every account on the computer from a system configuration
  folder, without checking who wrote them, and on Windows (`C:\ProgramData`) and macOS
  (Homebrew's prefix) another account could create or change it: to make FreeRDP accept
  any server's certificate, for one. Transom now gives FreeRDP a folder of its own
  (`Transom/FreeRDP` there: `C:\ProgramData\Transom\FreeRDP` on Windows,
  `/etc/Transom/FreeRDP` on Linux) and refuses to connect while another account could
  have changed it, saying which path is wrong and how to fix it. Installing for all
  users on Windows creates the folder so that only administrators can change it.
  Machine-wide settings in FreeRDP's own folder (`/etc/FreeRDP`) no longer apply to
  Transom.
- macOS: the app no longer reads OpenSSL's configuration, CA certificates or modules, or
  GIO's modules, from Homebrew's prefix, where its libraries were built to look (an
  OpenSSL configuration can load any library). It brings Mozilla's CA certificates and
  OpenSSL's legacy provider, which NTLM logins need, so both now work on a Mac without
  Homebrew; CI checks the app with Homebrew moved aside. A library's leftover search
  path into Homebrew is removed too.
- Windows: the packages bring Mozilla's CA certificates, so a server certificate from a
  public CA verifies (before, none did, and every one went to the trust prompt), and
  OpenSSL's legacy provider (RC4, for RDP licensing).
- Releases: the release workflow runs on the release tag and refuses a tag that isn't
  annotated or whose commit isn't on `main`, so each package's build provenance names
  the tag and its commit (verify with `gh attestation verify … --source-ref
  refs/tags/vX.Y.Z --source-digest <commit>`; SECURITY.md); it verifies every
  attestation before publishing, and publishes exactly the expected files, checked
  against `SHA256SUMS.txt`. Run again on the tag, it replaces the draft's files, and
  refuses a release that's published or a draft holding any other file.
- Build containers for CI and releases are pinned by digest, and a daily check opens
  an issue when a pinned tag moves. Upstream FreeRDP and pcsc-lite tarballs are checked
  against their projects' OpenPGP keys before a pin moves (`scripts/verify-upstream.sh`).
- The daily Rust advisory check also covers the latest release's `Cargo.lock`, not only
  `main`'s. Crates that run code at build time (build scripts, proc-macros) must be on
  an allow-list, and packaged builds fail if FreeRDP, WinPR or FFmpeg links a bundled
  library that the daily bundled-library check doesn't watch (48 more are watched now;
  encoder-only libraries are listed as deliberately not watched).
- Packages aren't signed yet: SECURITY.md says how to verify a download, and that the
  Flatpak bundle isn't updated by `flatpak update`. docs/security.md says what the
  Flatpak sandbox doesn't contain: other X11 windows in an X11 session, and the
  microphone.

### Added

- Forget Saved Password in the connection editor, so a saved password can be removed
  without connecting.

## [0.1.3] — 2026-12-07

A security release for the self-contained packages (Flatpak, AppImage, macOS, Windows).

### Security

- The AppImage bundles Debian's FFmpeg 7.1.6
  ([DSA-6684-1](https://lists.debian.org/debian-security-announce/2026/msg00606.html)),
  which fixes many vulnerabilities, including possible code execution from malformed
  video; Transom uses FFmpeg to decode the video a server sends. It also bundles OpenSSL
  3.5.10.
- The Windows packages bundle FreeRDP 3.34.2, up from 3.33.1, and so get the security
  fixes in 3.34.0 that the other self-contained packages got in v0.1.2; FreeRDP has since
  published [the advisories](https://github.com/FreeRDP/FreeRDP/security/advisories).
- The macOS and Windows packages bundle OpenSSL 4.1.1, which fixes security problems, the
  most severe rated moderate.
- The Flatpak bundles pcsc-lite 2.5.5, which fixes a use-after-free in the smart card
  library.

### Changed

- The Flatpak, the AppImage and the macOS package bundle FreeRDP 3.34.2, up from 3.34.0:
  bug fixes.

## [0.1.2] — 2026-12-01

A security release for the self-contained packages (Flatpak, AppImage, macOS, Windows),
with keyboard fixes for every platform.

### Security

- The Flatpak, the AppImage and the macOS package bundle FreeRDP 3.34.0, which fixes
  problems found by a security scanner; FreeRDP will publish the advisories later. The
  Windows packages keep FreeRDP 3.33.1 until MSYS2 updates it. The .deb, .rpm and Arch
  packages still require 3.33.1 or later: install your distribution's 3.34.0 when it
  ships.
- The Windows and macOS packages bundle GLib 2.90.2, which fixes CVE-2026-102038
  (argument injection when GLib starts a program on Windows), a stack buffer overflow
  in GRegex and memory-safety bugs in GDBus.
- The Windows packages bundle GTK 4.24.2, which fixes a use-after-free and other
  memory-safety bugs in its CSS parser, and zstd 1.6.0, which fixes CVE-2026-124851
  (uninitialised memory exposed when decompressing malformed data) and other
  memory-safety bugs.

### Changed

- macOS: Transom's shortcuts use ⌘ instead of Ctrl (⌘Q, ⌘N, ⇧⌘N, ⌘O, ⌘F) and keep
  working while a session has focus. ⌘ is sent to the remote computer as Ctrl, so ⌘C
  and ⌘V copy and paste there; turn off Send ⌘ as Ctrl in the session menu to send it
  as the Windows key. ⌃⌘F toggles fullscreen, ⌥⌘⌫ sends Ctrl+Alt+Del and ⌘Esc gives
  the keyboard back to Transom; the ⌃⌥ chords still work.

### Fixed

- Windows: keys go to the remote as the keys they are, so Ctrl, Alt, Shift, the arrow,
  navigation and function keys work, and so do Ctrl+C and every other shortcut. Before,
  only typed characters were sent.
- Pause was sent as Break (Ctrl+Break on a Windows server); it's now sent the way mstsc
  sends it. Ctrl+Pause is still Break.
- While a session has keyboard focus, Ctrl+Tab, Ctrl+Page Up/Down, Ctrl+Home/End and
  Alt+1…0 go to the remote instead of switching Transom's tabs (with two tabs or more),
  and F10 instead of opening Transom's menu. A notice's Copy Command button no longer
  takes Alt+C.
- macOS: Caps Lock no longer gets stuck on the remote. Releasing one of two held
  modifiers (both Shift keys) releases it on the remote. On ISO keyboards, the § and `
  keys are no longer swapped.
- Windows with an AltGr layout: AltGr no longer also sends Ctrl, which turned AltGr+Q
  into Ctrl+AltGr+Q on Linux servers (no `@`).
- Windows: Ctrl+Alt+Break toggles fullscreen, as Ctrl+Alt+Pause does elsewhere.
- Multi-monitor: Ctrl+Alt+Home (⌘Esc on macOS) in another monitor's window gives the
  keyboard back to Transom's main window; before, that window kept it.
- macOS: the About dialog shows Transom's icon.

## [0.1.1] — 2026-11-25

A security release: update from 0.1.0, the AppImage above all.

### Security

- The AppImage bundles FreeRDP 3.33.1, built from the same pinned source, patches and
  options as the Flatpak, instead of Debian 13's FreeRDP 3.15, which has many known
  vulnerabilities a malicious server or RD Gateway can exploit. Like the Flatpak, it
  decodes H.264 only on the GPU, and it gains Remote Credential Guard. The .deb, .rpm
  and Arch packages require FreeRDP 3.33.1 or later: on Debian 13 the .deb needs
  FreeRDP from trixie-backports (see the README); on Ubuntu, use the AppImage or the
  Flatpak.
- Passwords are sent only with Network Level Authentication, unless a connection's
  security is set to TLS Only or Allow Legacy RDP Security. When a server declines
  NLA, Transom asks first and explains the risk, instead of sending the saved
  password. Connections from files and links, and links pasted into Quick Connect,
  require NLA and ask before connecting.
- Clipboard: the remote computer can read your clipboard only while the session (in
  multi-monitor mode, any of its windows) has focus. On GNOME (Wayland) and macOS,
  0.1.0 could let a server read what you copied in other apps after you had once
  pasted into the session. What a server sends after you've switched away no longer
  replaces your clipboard; it's applied when you come back.
- Clipboard on macOS: entries that password managers mark as concealed or transient
  are recognised, and are neither offered nor sent to the remote computer.
- Clipboard files: symbolic links and special files in a copied folder aren't offered,
  a file replaced after the copy isn't read, and reads stop at the size that was
  offered. Offered files stop being readable once you copy something else, and files
  copied from a server can't be fetched after reconnecting. Data from a server is
  size-checked before it's copied, and its own clipboard content is never offered back
  to it.
- Server redirections no longer bypass certificate checks, and credential prompts name
  the computer that is actually asking.
- Importing an `.rdp` file no longer keeps passwords or access tokens in the profile or
  in exported files, and profiles saved by 0.1.0 are cleaned. Settings that would
  change where mstsc connects or what it runs there aren't exported either.
- Computer and gateway names must be host names or IP addresses (FreeRDP reads some
  other strings as local sockets or open files).
- Graphics: video layers are dropped whenever the graphics channel closes or the
  server redirects, so they can't pile up, and they're clipped to the remote desktop.
  A desktop larger than Transom supports ends the session instead of exhausting memory.
  Region and damage bookkeeping is bounded, and screen updates waiting for a busy UI
  are merged.
- Logging in with Remember Password off forgets a saved password.
- On Windows, DLLs load only from Transom's folder and the system's.
- The README no longer suggests a plain `--appimage-extract-and-run`, which unpacks
  into a shared temporary directory.
- Dependabot no longer merges GitHub Actions updates by itself.

### Changed

- The connection editor warns while Allow Legacy RDP Security or TLS Only is chosen.

## [0.1.0] — 2026-11-24

The first release.

### Added

- Pixel-exact remote desktops at 100%, 125%, 150%, 166.7% and 200%, through window
  resizes and display scale changes; the remote desktop follows the window size.
- Windows 10/11, Windows Server and gnome-remote-desktop (including remote login)
  servers.
- Saved connections, quick connect and search; `.rdp` files (import, export, open) and
  `rdp://` links on Linux, macOS and Windows.
- Certificate trust: system CAs, then trust on first use; a changed certificate is
  refused unless you explicitly accept it after a warning.
- Passwords in the system keyring (Secret Service, Keychain, Credential Manager).
- Tabs (detachable), fullscreen with keyboard shortcuts sent to the remote, multiple
  monitors.
- Clipboard with text, HTML, images and files; remote audio and microphone.
- RD Gateway (HTTP, RPC over HTTP, WebSocket); Kerberos single sign-on and Remote
  Credential Guard.
- Folders as drives, printers, smart cards and (on Linux) USB devices.
- H.264 graphics, with zero-copy hardware decoding on Linux (VA-API and GTK's Vulkan
  renderer).
- Screen reader labels and keyboard navigation.
- The transom-view GTK 4 widget, with a C API, GObject Introspection and Vala bindings.
- Packages: Flatpak, AppImage (glibc 2.39 and later, so Ubuntu 24.04 too), .deb, .rpm,
  Arch, macOS .dmg, Windows installer and .zip, each with the licence notices of
  everything it contains.

### Security

- Connections from `.rdp` files and `rdp://` links ask first, and share neither the
  clipboard nor the microphone unless you turn them on. An imported file can't turn
  off network-level authentication, and an RD Gateway gets your password only when
  the file asks for one.
- Copies are offered to the remote computer only while the session has focus, and
  entries a password manager marks as concealed are neither offered nor sent to it (on
  Linux and macOS).
- Limits on the decoding work, file transfers and images a server can ask for.
- When Remote Credential Guard can't be used and Transom connects without it, it
  tells you which session that was.
- Passwords are saved only when you ask (Remember Password is off by default).
- The Windows installer registers `.rdp` files and `rdp://` links only if you choose to.
- The Flatpak can't reach the host's smart-card (pcscd) or printer (CUPS) services until
  you grant them; a connection that shares those devices names the `flatpak override`
  command. Devices a connection can't share (a missing folder, a missing permission) are
  reported when it connects.
- The AppImage, macOS and Windows packages bundle FreeRDP, FFmpeg and OpenSSL; they are
  rebuilt and released when those publish security fixes ([SECURITY.md](https://github.com/jm2/transom/blob/main/SECURITY.md)).
- Known limitation: the RDP engine (FreeRDP, FFmpeg) runs inside Transom's process, and
  only the Flatpak sandbox contains it; a sandboxed helper process is planned
  ([docs/security.md](https://github.com/jm2/transom/blob/main/docs/security.md),
  [#18](https://github.com/jm2/transom/issues/18)).

[Unreleased]: https://github.com/jm2/transom/compare/v0.2.1...HEAD
[0.2.1]: https://github.com/jm2/transom/compare/v0.1.4...v0.2.1
[0.1.4]: https://github.com/jm2/transom/compare/v0.1.3...v0.1.4
[0.1.3]: https://github.com/jm2/transom/compare/v0.1.2...v0.1.3
[0.1.2]: https://github.com/jm2/transom/compare/v0.1.1...v0.1.2
[0.1.1]: https://github.com/jm2/transom/compare/v0.1.0...v0.1.1
[0.1.0]: https://github.com/jm2/transom/releases/tag/v0.1.0
