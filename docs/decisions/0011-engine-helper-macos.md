# 0011 — The engine helper on macOS: a Seatbelt profile

- Status: accepted (the macOS step of #18: the helper and its sandbox, opt-in)
- Date: 2026-12-29

## Context

ADR 0009 moved the engine into `transom-engine`, one process per session, on Linux, and
deferred macOS: "an XPC service under App Sandbox, which needs signing". Transom.app is
signed ad hoc (`codesign --sign -`, scripts/build-macos.sh): there is no Developer ID
certificate and no notarisation yet. A Mac can run it once the user allows it in System
Settings; it can't carry anything that needs a Team ID.

Everything else from ADR 0009 carries over to macOS unchanged: `HelperEngine` spawns the
helper with one end of a socketpair as its stdin, clears its environment, sends the
session in the first message, and kills the helper if it doesn't stop. Only the sandbox
is missing.

macOS offers three ways to confine the helper. All three end in the same kernel
mechanism, Seatbelt (the `Sandbox` kernel extension), which checks each file, network,
IPC and mach operation against a profile written in SBPL, a Scheme-like language. They
differ in who writes the profile, when it applies, and what signing they need.

## Options

### (a) Seatbelt, applied by the helper itself

The helper builds a profile and calls `sandbox_init(profile, 0, &error)`
(`<sandbox.h>`, libsystem_sandbox) after it has read the session and before FreeRDP
starts, as it applies landlock and seccomp on Linux.

- **No signature or entitlement.** `sandbox_init` doesn't look at the code signature.
  The ad hoc signed bundle, a development build (which on Apple silicon only has the
  linker's ad hoc signature) and CI's test binaries get the same sandbox. Developer ID
  would change nothing here.
- **Per session, deny by default.** The profile is computed from the session's
  `SandboxPolicy`, like the landlock rules: a session that shares no folder gets no
  writable folder. It starts with `(deny default)` and allows only what the helper
  needs (below), so it is far narrower than App Sandbox's base profile.
- **Same process model as Linux.** One code path in `HelperEngine`, the same protocol,
  the same kill on timeout. The sandbox covers every thread of the process, so unlike
  landlock and seccomp it doesn't need the process to have one thread.
- **Paths are written into the profile.** The public `sandbox_init` takes no
  parameters (`sandbox_init_with_parameters` is private), so the policy's paths are
  SBPL string literals, with `\` and `"` escaped. A path with a control character is
  refused rather than written. Every path is resolved first: Seatbelt matches the path
  the kernel resolved, `/private/etc/hosts` and not `/etc/hosts`.
- **Unsupported by Apple.** `sandbox_init` has been deprecated since macOS 10.8, and
  SBPL was never documented for third parties: Apple's developer support says it
  doesn't support custom sandboxes, and points to App Sandbox. Chromium's renderers
  still use the same mechanism, through the private
  `sandbox_init_with_parameters`. With the macOS 27 SDK, the `sandbox_init(3)` manual
  page (as quoted in OpenSSH's and other projects' reports; not read here) says the
  *named* profiles (`kSBXProfileNoInternet`, `kSBXProfilePureComputation`, …) must
  not be used, and a process that uses one while linked against that SDK is killed.
  The same reports say a profile passed as a string, as here, still works on macOS
  27.2 when linked against SDK 27.2; nothing here could confirm that. If
  Apple stops accepting profile strings too, this option ends, and (b) or (c) is
  what's left. The failure is closed either way: if `sandbox_init` fails, the
  session fails with its message, and never runs unconfined. CI's macOS job applies
  the profile on every push.
- **Operation names are unverified here.** Some of the names the profile uses
  (`file-map-executable`, `sysctl-name-prefix`, `(remote ip)`, `require-not`) come from
  published profiles (Chromium's, WebKit's), not from Apple's documentation, and there
  is no Mac here to try them. A wrong name makes `sandbox_init` refuse the profile
  with a message naming it; CI's tests fail with that message. CI's first run accepted
  the profile, and every check but one passed.
- **Other processes' arguments and environment.** That one: under `deny default`, and
  with `sysctl-read` allowed only outside `kern.procargs*`, the helper still read its
  parent's `kern.procargs2`. Others report the same, and that Seatbelt refuses it only
  with `(deny process-info* (target others))` and a `kern.procargs` deny written out,
  and only for a process in another process group. So the profile ends with both
  denies, and the app starts the helper in a process group of its own (as do the tests
  and `sandbox-check.py`). The self-test checks it on every CI run. The same reports
  say a target in the reader's own group stays readable on every macOS they tried; the
  helper's group holds only itself.

### (b) App Sandbox for the helper

`transom-engine` is signed with the entitlement `com.apple.security.app-sandbox`, and
others for what sessions use (`com.apple.security.network.client`,
`…device.serial`, `…print`, `…device.audio-input`, `…smartcard`). When it starts,
libsystem_secinit asks secinitd for its container (`~/Library/Containers/<identifier>`)
and applies Apple's App Sandbox profile before `main`.

- **Ad hoc signing.** As far as I could find (Apple's developer forums; nothing tried
  here), the App Sandbox entitlement doesn't need a Team ID, so an ad hoc signature can
  carry it: Apple's own example of a sandboxed helper tool signs it with
  `codesign -s - -i <identifier> --entitlements …`, and "Sign to Run Locally", Xcode's
  ad hoc signing, is how sandboxed apps are tested. What doesn't work ad hoc is anything
  tied to a Team ID: app groups, keychain access groups, library validation against the
  team. The drawback is identity: an ad hoc signature has no stable designated
  requirement, only the hash of this build. The container is tied to the signature, so
  after an update the system may see a different app (since macOS 14 it guards
  containers against other apps and may ask the user), and permissions given in
  Privacy & Security (the microphone) don't carry over either. Whether it prompts, and
  when, is unverified.
- **Fixed when signed.** Entitlements are the union of what any session could need,
  not what this session needs: every session would get serial ports, printing, the
  microphone and smart cards. Apple's base profile also allows much more than (a):
  reading most of the system and many system services.
- **Shared folders don't fit.** A sandboxed process reaches its container and what the
  user picked in an open panel in that process (or a security-scoped bookmark made
  from such a pick). The UI, which isn't sandboxed, knows a shared folder by its path;
  giving it to the helper needs private calls (sandbox extensions) or temporary
  exception entitlements that name absolute paths, fixed at signing time. FreeRDP's
  drive channel works with paths.
- **`HOME` becomes the container**, so FreeRDP's configuration folder would move.
- **With Developer ID** this works the same, plus the hardened runtime and
  notarisation, which Gatekeeper needs for downloads. The hardened runtime adds library
  validation: every dylib in the bundle and OpenSSL's legacy provider must be signed
  with the same team, which build-macos.sh's inside-out signing already does.

### (c) An XPC service

The helper becomes `Contents/XPCServices/TransomEngine.xpc`, which launchd starts when
the app opens a connection to it (`xpc_connection_create`, or `NSXPCConnection`),
sandboxed by its own entitlements: (b)'s sandbox, with (b)'s limits.

- **One process, not one per session.** launchd runs one instance of an app's XPC
  service, which every connection shares. One process per connection needs private
  interfaces (WebKit uses `xpc_connection_set_oneshot_instance` and the
  `_MultipleInstances` key). A crash in one session would end them all, the opposite
  of #18.
- **launchd owns the process.** The UI can't kill a helper that doesn't stop (ADR
  0009's 5 s deadline) or wait for it to exit; it learns of a crash through XPC's
  interruption handler.
- **More `unsafe`.** libxpc is a C API with blocks: new FFI and the `block2` crate, or
  Objective-C through `objc2` in transom-macos. The protocol would either ride on a
  socket passed with `xpc_fd_create`, or be rewritten as XPC messages.
- **What it would give:** a launch that works even if the app itself is sandboxed (the
  Mac App Store), and the peer's audit token to check who connected.
- **Signing:** the service bundle is signed like the app, ad hoc locally; as far as I
  could find nothing about XPC itself needs a Team ID. For distribution it needs
  Developer ID like the rest.

## Decision

**(a), now.** It needs no signature, fits the policy that already exists, and keeps one
process per session on the same code path as Linux. (b) and (c) are what Developer ID
signing would make practical; if Apple stops accepting profile strings, (b) is the
fallback, with its fixed entitlements and its trouble with shared folders.

### The profile

`crates/transom-view-sandbox/src/sbpl.rs` writes it (plain Rust, unit-tested on Linux);
`src/macos/` resolves the paths, closes inherited descriptors, and calls `sandbox_init`
(`src/macos/sys.rs`, the only `unsafe`). It allows, and nothing else:

- its own process information and signals to itself; reading sysctls except
  `kern.procargs*`, which would give other processes' arguments and environment (and
  it ends with explicit denies of both for other processes, above);
- any file's metadata (`stat`, `readlink`), as landlock doesn't restrict it on Linux:
  not listing a folder, not reading a file (FreeRDP's check of its machine-wide
  folders walks every folder on the way);
- reading and mapping as code: the system's libraries and frameworks (`/System/Library`,
  `/usr/lib`, `/Library/Apple/System/Library`, the OS cryptex), `OPENSSL_MODULES`, the
  folders of every library already loaded (the bundle's Frameworks, or Homebrew's in a
  development build), and in a bundle `Contents/Frameworks` and `Contents/Resources`
  (OpenSSL's legacy provider is loaded from there while a session starts);
- reading: `/usr/share`, time zones, `/private/etc/{hosts,resolv.conf,services,
  protocols,passwd,group,krb5.conf,ssl,cups}`, what `SSL_CERT_FILE`, `SSL_CERT_DIR`,
  `OPENSSL_CONF`, `KRB5_CONFIG` and `TZDIR` name, `/dev/random`, `/dev/urandom` and
  `/dev/zero`, and FreeRDP's machine-wide folders when they exist (in Homebrew's
  prefix on macOS);
- reading: FreeRDP's configuration folder; reading and writing: its licence cache
  (and its printers' settings when printers are shared), the shared folders, and a
  Kerberos ticket cache in a file. Not the folders where FreeRDP keeps the
  certificates it trusts without asking (ADR 0009, Containment). The folders it writes
  in can't themselves be removed, renamed or replaced: Seatbelt's rule for a folder
  covers the folder's own name, where landlock's doesn't, so the profile ends by
  refusing `file-write*` on each of them (`literal`);
- devices: `/dev/null` and the shared serial ports;
- the network: connecting to any host over IP, the resolver's socket
  (`/private/var/run/mDNSResponder`) and the UNIX sockets the session's devices use
  (CUPS: `/private/var/run/cupsd`). Not listening, not other sockets;
- mach services: only those name resolution and the C library need
  (`com.apple.dnssd.service`, `com.apple.mDNSResponder`,
  `com.apple.SystemConfiguration.DNSConfiguration`, opendirectoryd's `libinfo`, the
  notification center and its shared memory); for a session that plays sound, also Core
  Audio's (`com.apple.audio.audiohald`, `…coreaudiod`, `…AudioComponentRegistrar`) and
  its shared memory.

So not the home folder, the temporary folders, running a program, listening on a port,
other processes, the keychain (securityd), the pasteboard, the window server, Launch
Services, preferences (cfprefsd) or privacy permissions (tccd). OpenSSL needs no
securityd or trustd: it reads the bundle's `cert.pem`, and the certificate prompt runs
in the UI.

### What stays in process on macOS

`HelperEngine::in_process_reason` keeps three kinds of session in the app's process even
with `TRANSOM_ENGINE=helper`: those that share USB devices (the Linux helper takes the
devices attached when it starts, ADR 0009; the macOS one hasn't been tried with them),
and those that record from the microphone or share smart cards. Recording
goes through Core Audio and the microphone's privacy permission (tccd), and smart
cards through CryptoTokenKit's services; allowing those would give the helper what the
sandbox is for keeping from it, and an ad hoc signature can't hold the permission
across updates anyway. The app logs why.

### Signing

build-macos.sh signs the helper ad hoc with the rest of the bundle, inside out, with no
entitlements: Seatbelt doesn't need them. Its dylibs go through the same closure as the
app's, and check-macos-bundle.sh checks it links only the bundle's and the system's
libraries.

## What a compromised helper still holds

As on Linux (ADR 0009): the session, its passwords, a Kerberos ticket cache, the
network. Beyond Linux: the metadata of any file (names along a known path and sizes,
not contents or folder listings: landlock allows the same), the system's sysctls
(other than other processes' arguments), user and group names through opendirectoryd,
and in a session with sound, Core Audio.

## Verification

Done here, with no Mac: the profile's unit tests (on Linux), clippy with warnings denied
for `aarch64-apple-darwin` on the sandbox crate, the helper and the app (FreeRDP's
bindings generated from Linux's headers, enough to type-check), and Linux's tests, which
are unchanged.

CI's macOS job runs the rest on every push:

- `crates/transom-view-sandbox/tests/containment.rs`: for each scenario a control
  child, unsandboxed, shows the thing works, and a sandboxed one shows it is refused:
  the home folder, writing outside the shared folders, other sockets, listening, running
  a program, the keychain's and other mach services, signalling the parent and reading
  its arguments; while shared folders, system libraries, TCP, name resolution, the
  listed socket, threads, and (for a sound policy) Core Audio still work;
- `crates/transom-engine/tests/sandbox_selftest.rs`: the helper's own
  `--sandbox-selftest`, with the policy of a session that shares nothing;
- `scripts/check-macos-bundle.sh`: the bundled helper's self-test through the bundle's
  launcher, with Homebrew moved aside: the bundle's libraries and OpenSSL files must
  stay readable, Homebrew's OpenSSL configuration (the decoy) must not.

**Not verified:** a session through the sandboxed helper on macOS (CI has no RDP server
on macOS), sound, printing, serial ports, shared folders and Kerberos ticket caches
under the profile, and the app on screen with `TRANSOM_ENGINE=helper`.

## Deferred

- **App Sandbox or an XPC service**, once there is a Developer ID: (b) or (c) above, if
  Apple stops accepting profile strings, or for the Mac App Store.
- **The microphone and smart cards in the helper.**
- **Making the helper the default**, as on Linux (ADR 0009).
