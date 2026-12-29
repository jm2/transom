# 0008 — IronRDP as a second engine: what step 1 showed, and deciding step 2

- Status: proposed
- Date: 2026-12-27

## Context

Issue #20 proposes [IronRDP](https://github.com/Devolutions/IronRDP), an RDP implementation
in Rust, as a second engine behind `RdpEngine`. Step 1 is a spike with pass criteria. Step 2
makes it the engine for connections opened from `.rdp` files and `rdp://` links. Step 3 is
parity, mostly upstream. The spike is `crates/transom-view-ironrdp` on the branch
`spike/ironrdp-engine`, draft PR #48.

This ADR records what step 1 showed, what it still lacks and what the engine costs. It ends
with options and a recommendation. **The go or no-go for step 2 is the maintainer's
decision. This ADR doesn't make it.**

## What the spike built

- An engine crate with `#![forbid(unsafe_code)]`. TCP, X.224, TLS and CredSSP run on one
  engine thread, in a current-thread tokio runtime.
- TLS through rustls on ring. Transom's certificate flow (system CAs, then the trust store
  and the prompt) finishes before CredSSP sends anything. It doesn't use `ironrdp-tls`,
  which writes the TLS keys to `SSLKEYLOGFILE`.
- The graphics pipeline with RemoteFX Progressive, ClearCodec, planar and uncompressed, but
  no H.264. Also legacy bitmaps and pointers.
- Display Control with scale factors, and fast-path input.
- Clipboard text, HTML, images and files. The PDUs are `ironrdp-cliprdr`'s; the processor is
  Transom's own.
- Server redirection, RDSTLS included, at most five per connection. Sign-in is decided again
  for each server, with the FreeRDP engine's policy.
- Disconnecting asks the server to end the session and waits up to 2 s. The UI's abort cuts
  every other wait short. A panic on the engine thread ends the session like any other
  error.
- Limits on what a server sends, which IronRDP doesn't enforce itself:
  - fast-path updates up to 8 MiB;
  - pointers up to 384×384;
  - static-channel messages up to 1 MiB, and never compressed;
  - dynamic-channel messages up to 257 MiB.
- The example programs and check scripts choose it with `--engine ironrdp` and
  `ENGINE=ironrdp`. The app can't use it.

## What step 1 showed

**gnome-remote-desktop 51:**
- `view-check`: pixel-exact at 100, 125, 150, 166.7 and 200%, through a resize and a scale
  change.
- `input-check`: passed 4 of 5 runs.
- `login-check`: passed, with three connections, two redirections and RDSTLS.
- Clipboard:
  - text both ways, and images remote → local, pass;
  - the focus rules passed 3 of 4 runs;
  - images and files local → remote fail with both engines. That's a server bug,
    FreeRDP/FreeRDP#14538 in FreeRDP 3.34.2, so it says nothing about IronRDP.
- `RUST_LOG=trace` shows no password.

**Windows 11:**
- NTLM sign-in works.
- `view-check` is pixel-exact at 100 and 200% once the screen settles, but it settles later
  than with FreeRDP.
- `input-check` passes, and so do all eight clipboard checks.

**xrdp, from the PR:**
- TLS Only connects, and sends the password without asking, as that setting says.
- Negotiate asks first.
- "invalid pdu_type" came up once in 4 runs, during a reactivation.

**xrdp 0.10 (Ubuntu's build), rechecked on 2026-12-27.** These runs used both engines, after
`main` (0.2.1) was merged into the spike, in a debug build on one machine:
- Both engines connected 10 times out of 10 at 1280×800, and frames arrived (graphics
  pipeline, RemoteFX Progressive). IronRDP reported the connection after about 100 ms,
  FreeRDP after about 32 ms. The difference wasn't investigated.
- The two engines' frames of xrdp's login screen differ in 2 of 1,024,000 pixels. They are
  the same two pixels in every run, and each engine's frames match its own other runs.
  Which engine is right isn't known: xrdp confirmed different graphics capabilities to each,
  so it may have encoded differently.
- Without an H.264 decoder, `ironrdp-egfx` advertises only graphics pipeline version 8.0. It
  leaves out every capability set that implies AVC. xrdp confirmed 8.0 to IronRDP and 10.7
  to FreeRDP. Advertising the 10.x sets with AVC turned off would be the engine's job; it
  wasn't tried.
- With Negotiate, both engines asked for credentials before sending the password. With TLS
  Only, neither asked.
- `RUST_LOG=trace` showed no password from either engine. That was TLS Only, so CredSSP and
  sspi didn't run.
- Disconnecting found a bug, now fixed on the spike branch. The engine sent the Shutdown
  Request. The server's Shutdown Request Denied must be answered with a Disconnect Provider
  Ultimatum (MS-RDPBCGR 1.3.1.4.1), but the UI's abort, which had asked for the disconnect,
  also cut that write short. xrdp now logs the same ending for both engines.
- Resizing wasn't checked. With both engines, xrdp's login window ignored the new layout:
  that server starts no desktop session.

**Found and fixed during the spike:**
- Debug builds fell seconds behind the server. ironrdp-graphics, ironrdp-session and
  ironrdp-egfx are now optimised in the dev profile.
- IronRDP answers bandwidth probes with a measurement only when it's given the time each
  frame arrived. Without one, Windows reads 0 kbps. The engine now passes it, from
  `Framed::last_read_at()`.
- RUSTSEC-2023-0071 (Marvin, in rsa 0.10.0-rc) needed an ignore. sspi 0.24 uses rsa 0.10.0,
  and the ignore is gone.

## What step 1 still lacks

- **Windows Server 2025:** NTLM, view, input and clipboard. Not run yet.
- **RD Gateway:** the engine refuses gateway profiles. IronRDP has a gateway client
  (`ironrdp-mstsgu`). Either the engine uses it and passes against a gateway, or the gateway
  is recorded as a gap. Step 2 has to decide what a file or link with gateway settings does
  ([below](#files-and-links-with-rd-gateway-settings) proposes an answer).
- **Windows 11 on the current versions:** those checks ran on connector 0.12 and session
  0.13. Rerun them on connector 0.13, session 0.14 and sspi 0.24.
- **The unexplained failures:** `input-check` failed once in 5 runs, and the clipboard focus
  check once in 4. Run each 20 times with each engine, to tell an engine bug from a
  test-setup bug. The "invalid pdu_type" during xrdp's reactivation (1 in 4) is open too.

## What the engine costs

**Supply chain.** These apply while the crate is in the workspace, though the app doesn't
use the engine: CI compiles it, and the Flatpak build downloads its crates.
- `Cargo.lock` grows from 177 packages to 421.
- The Flatpak's `cargo-sources.json` lists 413 crates instead of 170. That's 73 MB of
  downloads instead of 20 MB. It includes aws-lc-sys (9.8 MB): it is in the lockfile,
  though no build compiles it.
- 18 more crates with build scripts and 15 more proc-macros, each reviewed and
  allow-listed.
- On Windows x86_64, ring links 12 object files its maintainers assembled. ring also brings
  windows-targets 0.52's 3 import libraries. `deny.toml` pins all 15 by checksum.
  cargo-deny doesn't recognise bare COFF objects, so every ring update needs a re-pin by
  hand.
- ironrdp-connector always turns on sspi's `scard` feature (Devolutions/IronRDP#1422).
  That compiles in code the engine never runs:
  - zlib through libz-sys, which is C;
  - PKCS#11 module loading (cryptoki, libloading);
  - RSA private-key code;
  - heapless 0.7, with nine "unsound" advisories (RUSTSEC-2026-0574 to -0582, noted on
    Devolutions/IronRDP#2220).

  cargo-deny passes heapless only because, by default, it doesn't fail on unsound advisories
  for transitive dependencies. With `unsound = "all"`, all nine fail.
- picky, sspi's certificate and Kerberos library, is still a release candidate (7.0.0-rc).
- rustls deprecated its ring provider in 0.23.48. The spike stays on ring because the
  alternative, aws-lc-rs, is C and needs cmake.
- What still isn't safe Rust:
  - C and assembly: ring and zlib;
  - `unsafe` Rust: the `yuv` crate's SIMD, a few sites in sspi and picky, PKCS#11 loading
    and, on macOS, `async-dnssd`.
- IronRDP has had a breaking release every 1–3 months. The move to connector 0.13 changed
  the engine's code too.

**Secrets.**
- sspi logs the encoded TSCredentials, with the plain-text password, at trace level
  (`#[instrument(ret)]` on `write_ts_credentials`). Every subscriber in Transom caps the
  `sspi` target at `info` (`transom_view_core::logging`). Any other program that embeds the
  engine must do the same. The fix belongs upstream.
- IronRDP copies the password into `String`s and buffers that it doesn't zero. The engine
  keeps it in a `SecretString` until it hands it over, and zeroes its own copies of
  redirection cookies.

**Upstream work.** The limits on what a server sends belong in IronRDP's reassembly. Until
they're there, the engine checks every frame before IronRDP sees it, and must follow
IronRDP's framing as it changes.

**What it can't do yet.** Step 2 would meet these:
- Kerberos single sign-on from the ticket cache: the engine refuses those profiles, and
  sspi falls back to NTLM.
- Smart cards over PC/SC on Linux and macOS: none.
- RD Gateway, as above.
- H.264: none, so graphics pipeline 8.0 only. Hardware decoding would need Transom's VA-API
  decoder behind IronRDP's `H264Decoder` trait.
- Audio and devices were outside step 1.

## Options

1. **Go now.** Merge the crate and start step 2 (burndown M5). Every build pays the costs
   above from now on. Step 2 would start with the gateway undecided, and with Windows
   results from older IronRDP versions.
2. **Decide after the remaining step-1 checks (recommended).** Run the checks under "What
   step 1 still lacks" first. Until then the crate stays on its branch, with `main` merged
   in from time to time. Engine-neutral fixes from the spike merge on their own.
3. **No-go.** Stop after step 1 and keep the branch as a reference. Revisit when IronRDP
   gains Kerberos single sign-on and PC/SC, and the `scard` feature can be turned off.
4. **Merge the crate, but leave it out of the app.** This only saves merging `main` into
   the branch. The supply-chain costs apply from now on, and no user gains anything.

## Files and links with RD Gateway settings

Step 2 has to decide this before files and links switch engines, because company `.rdp`
files often name a gateway.

A file or link carries only a few settings (`Profile::from_rdp`):
- the address, the user and the domain;
- the clipboard, audio and the microphone;
- multiple monitors;
- an RD Gateway.

Saved passwords, the authentication level, drives and devices aren't imported. Of what is
imported, the gateway is the only setting the engine refuses. Audio and multiple monitors
weren't part of step 1: they're step-2 work, not a fallback question.

The choices:

1. **Fall back to FreeRDP.** It's simple, and nothing that works today stops working. But
   the file then decides which engine parses the server's bytes. A hostile file adds
   `gatewayhostname` and gets FreeRDP back, along with FreeRDP's gateway client talking
   to a gateway the file also chose. Step 2's guarantee, that files and links never
   reach the C engine, would no longer hold. Saying so in the confirmation dialog
   ("RD Gateway: opens with the FreeRDP engine") makes this visible, not safer, since the
   dialog already asks the user to trust the file.
2. **Refuse, and offer to import it.** A file or link with a gateway doesn't connect from
   the confirmation dialog. The dialog says that connections through an RD Gateway must
   be saved first, and offers the existing *Import .rdp File…* path, which saves the
   file's settings as a connection the user can review. A saved connection runs with
   FreeRDP, like every other saved one. The user can still choose FreeRDP, with two more
   steps, but the file can't choose it for them. The only thing lost is connecting from
   a gateway file in one click.
3. **Use IronRDP's gateway client.** `ironrdp-mstsgu` covers WebSocket and legacy HTTP;
   its RPC-over-HTTP support was tested against one gateway, and it has no reconnection
   or UDP. The engine would need it wired in, and it would have to pass
   `scripts/gateway-check.sh` against the Windows Server test gateway. Until then it's
   unverified code facing a server the file chose.
4. **Ignore the gateway and connect directly.** This isn't really an option. The direct
   route usually doesn't exist, which is why there's a gateway, and when it does exist,
   it skips whatever policy the gateway enforces.

**Proposed: 2 for step 2, then 3 once it passes.** Refusing keeps step 2's guarantee whole,
at the cost of a few clicks for people who use gateways, and it's reversible: when
IronRDP's gateway client passes `gateway-check.sh`, gateway files open with it and the
refusal goes. Option 1 becomes reasonable once FreeRDP runs in the #18 helper by default.
The fallback then lands in the same sandbox every saved connection has, and what's left
of the case for 2 is the narrower principle that a file shouldn't pick the C engine at
all. Like the go or no-go, this is the maintainer's choice.

## Recommendation

Option 2. Decide go or no-go for step 2 only after the remaining step-1 checks:
- Windows Server 2025;
- the Windows 11 rerun on the current versions;
- 20 runs each of the two flaky checks, with both engines;
- a decision on RD Gateway ([proposed above](#files-and-links-with-rd-gateway-settings)).

The results so far are good enough to keep going. They aren't yet the evidence #20 asked
for.

Keep the crate on its branch until then. Merging it now grows the lockfile, the Flatpak's
sources and `deny.toml`'s exceptions for every build, for an engine the app doesn't use.

If it goes ahead, run IronRDP inside the #18 helper process (burndown M4, then M5). The
helper contains what remains in C and `unsafe` Rust under IronRDP. A saved connection
that IronRDP can't serve could then fall back to FreeRDP in the same sandbox. A file or link
shouldn't choose that fallback itself ([RD Gateway settings](#files-and-links-with-rd-gateway-settings)).

## Consequences

- Until the decision, the IronRDP crate stays on `spike/ironrdp-engine`, and the app keeps
  one engine.
- The spike's engine-neutral change doesn't wait for the decision: the view ends the session
  when the engine thread stops without a `Disconnected` event. The rest stays on the
  branch: the sspi log cap, the `--engine` and `ENGINE=` switches, the `deny.toml` and
  build-time allow-list entries for IronRDP's crates, and restricting cargo-deny to the
  targets Transom is built for (a policy choice for the maintainer; `main` doesn't need it).
