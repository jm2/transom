# Transom on GTK's Android backend: findings

- Date: 2026-12-10
- Branch: `explore/android-gtk`. Code: [`experiments/android/`](../experiments/android/README.md).
- Status: exploration, not a plan. Nothing here changes Transom's Linux, macOS or
  Windows builds or CI.

## In short

The unmodified Transom client (v0.1.4, `e98a58b`) builds for Android with
Pixiewood. Its main window, connection flow, certificate and login dialogs, and
TransomView with FreeRDP 3.34.2 all work on an Android 16 emulator and on a OnePlus
15 (Android 17), including real sessions against gnome-remote-desktop and Windows 11:

- **Rendering is pixel-exact with the Cairo renderer**, and within one or two colour
  steps on the phone's GPU. Checked from screenshots at six densities, from 100%
  to 250% including 150%, 175% and 225%, and with in-process checks on real
  sessions. At some fractional scales, though, the last one or two pixel rows or
  columns fall off the screen, because GTK rounds the window size up.
- **H.264 works**, through FreeRDP's experimental MediaCodec decoder. On the phone that
  is the hardware decoder.
- **The phone's GPU is fast enough:** it keeps about 60 frames/s with a third of the
  view repainted every frame.

What stops it being usable:

- **Memory:** with GTK's GL renderer on the phone, graphics memory grows whenever the
  picture changes and isn't given back. Under a heavy load Android killed the app
  ([details](#the-gl-renderer-leaks-graphics-memory)). This is a five-day-old bug in GTK's
  main branch, not in any release, with a one-line fix that works on Linux and on the
  phone.
- **Keyboard:** TransomView reads Android key codes as XKB key codes, so the remote
  gets the wrong keys.
- **Background:** Android cuts an RDP session's network about 6 s after the app
  goes to the background.
- **Clipboard:** files can't be copied out of the app, and files from other apps
  can't be pasted into it.
- **Passwords:** there's no keyring.
- **Missing pieces:** the backend has no shortcut inhibiting, no runtime permission
  requests, no vsync source on its thread, and every exit ends in a crash.

The Mica (the Googlebook) never appeared in `adb devices`. Everything below was measured
on the emulator, except the [OnePlus 15](#oneplus-15) section, which comes from about half an
hour on a real phone. Real keyboards, the launcher key and desktop windowing are still
open; [Still open](#still-open) lists them with how to run each.

![Transom's main window on the emulator](android-gtk-exploration/transom-main.png)

## Setup and versions

| | |
|---|---|
| Build host | antec: Fedora 45 x86_64, kernel 7.3.8, 32 threads; builds run in a Fedora 45 container (`experiments/android/Containerfile`) |
| Toolchain | meson 1.12.1, ninja 1.13.2, OpenJDK 25.0.5.1, Rust 1.100.1 (rustup stable), Gradle 9.6.0 and AGP 9.4.1 (from Pixiewood's template) |
| Android SDK | cmdline-tools 24.0, platform 36, build-tools 36.0.0, NDK **30.0.16248370**, platform-tools 37.0.3, emulator 37.3.10 |
| Pixiewood | `afb1dd8c1b6194bdc3eb5d52175b97769249d46a` (master, 2026-12-08); mini-studio `8c29019` |
| GTK | `98775b29819c967307feb346c32369ee69d0783b` (main, 2026-12-10) |
| Other wraps | GLib `94f25ac` (2026-12-09, with Pixiewood's `hack` patch), libadwaita `50e4639` (main, 1.11.alpha, 2026-12-05), cairo `2b02ee8`, fontconfig `82715a1`, pango `f6fbb7c`, harfbuzz `36cb489` |
| Rust bindings | gtk4 0.11.5, glib 0.22.11, libadwaita 0.9.2 (Transom's `Cargo.lock`) |
| FreeRDP | 3.34.2, the Flatpak's source (sha256 `190007b45a08cccc9a46cd1f792e7e67680a2c545398a3a9a3e99b142e64ba94`) |
| OpenSSL | 4.1.1 (sha256 `cb6a1080edd2f71fd0cf785d57df479fe67998aa166151f407cb50e50db8fc62`) |
| Device | Emulator: `google/sdk_gphone64_x86_64/emu64xa:16/BE2A.250530.026.F3/13894323:userdebug/dev-keys` (system image android-36 google_apis x86_64 r7). 2560×1600 at 320 dpi (scale 2), 8 vCPUs, 6 GB, hardware keyboard, `-gpu swangle_indirect -no-audio` |
| Phone | OnePlus 15, CPH2749 (SM8850), LineageOS 24.0-20261202-NIGHTLY (Android 17, API 37), arm64-v8a only; Adreno 840, GLES driver 0842.53; 1272×2772 at 560 dpi (scale 3.5) |
| Servers | gnome-remote-desktop 51.0 (Fedora 45 lab container, `scripts/test-servers.sh`); Windows 11 evaluation VM (`scripts/winvm.sh`) |
| Apps | minSdk 31, targetSdk 36, arm64-v8a and x86_64. Debug builds: GTK and its stack are compiled **`-O0`** (Pixiewood's default), so the CPU and start-up figures here are worse than an optimised build's |

Pixiewood's wraps follow the main branches of GLib, GTK, libadwaita and the rest, so
a rerun builds whatever is current. The revisions above are the ones these results
came from.

## What was tried, in order

1. **Devices.** The only device on adb was a Pixel 2-class Android 10 box,
   armeabi-v7a, at 192.168.1.90. The apps need API 31 (Android 12, Pixiewood's
   `minSdk`), and Pixiewood's output here was arm64-v8a and x86_64 only, so that
   box was out. The Mica wasn't paired at
   any point. Everything ran on an x86_64 emulator.
2. **SDK.** `sdkmanager --licenses` is gone in cmdline-tools 24 (dead end). The new
   `android` CLI replaces sdkmanager: `android --no-metrics sdk install`. It still
   spools usage metrics under `~/.android/cli/analytics` even with `--no-metrics`;
   those were deleted.
3. **Emulator.** Headless `-gpu host` fails with "Could not start renderer" (dead
   end). `-gpu swangle_indirect` (SwiftShader behind ANGLE) works, but its EGL lacks
   `EGL_KHR_surfaceless_context`, so GDK's GL setup fails and GTK renders with
   **GskCairoRenderer**. Every frame number below is Cairo on a software GPU.
4. **Baseline: GTK's gtk4-demo**, built as GTK's CI builds it
   (`build-gtk-demo.sh`). It ran. Two warnings showed up there and in every app
   since: `AChoreographer: No looper prepared for thread` and
   `GdkAndroidChoreographerSource: AChoreographer_getInstance() failed`.
5. **Rust under Pixiewood.** Pixiewood builds a meson project and `dlopen`s the
   library its manifest names, then calls `main`. A small meson project
   (`experiments/android/app/`) wraps `cargo build` in a `custom_target`. The binary
   crate is linked with `-C link-arg=-shared`, which yields a shared object that
   exports rustc's `main`, so **no application code changes**. gtk4-rs's sys
   crates find the GTK subproject through meson's `meson-uninstalled` pkg-config
   files. bindgen (transom-view-freerdp) needs the NDK's libclang plus `--sysroot`,
   `--target=<triple>31` and `-resource-dir` (otherwise `stddef.h` isn't found).
6. **The probe** (`rust/probe`): a TransomView fed by a synthetic engine whose
   frame encodes each pixel's coordinates. The first screenshot check passed at
   100%. The pattern wrapped at 2048 px and was widened to 4096.
7. **Start-up: about 12.5 s to the first frame.** GTK's runtime sets the XDG
   directories through GLib but not `HOME` or `XDG_CACHE_HOME`, so fontconfig had
   nowhere to keep its cache and rescanned every font on each launch.
   `android-startup.c` sets both, which brought the probe to 6.8 s cold and 2.6 s
   warm. Both include the probe's 0.8 s connect delay.
8. **FreeRDP for Android** (`build-freerdp.sh`), four problems in turn:
   - With `WITH_LIBRARY_VERSIONING=OFF` the libraries are named `libfreerdp.so`
     while the `.pc` files still say `-lfreerdp3`. Using `VERSIONING=ON` with
     `SOVERSIONING=OFF` gives `libfreerdp3.so` with an unversioned SONAME, which is
     what an APK needs.
   - The demo aborted in `winpr_int_assert((jniVm))` from
     `ConvertUtf8NToWChar` → `freerdp_setApplicationDetails`. WinPR's Android
     Unicode code calls Java through a `JavaVM*` set only in libwinpr's own
     `JNI_OnLoad`. That never runs when the library is a `DT_NEEDED` dependency of a
     library GTK loads with `dlopen`. Fixed with `-DWITH_UNICODE_BUILTIN=ON`; WinPR's
     timezone code already falls back to `getprop` without the JavaVM.
   - The password file was gone after a reinstall. GTK's runtime **empties the
     app's `files/` directory whenever the APK's assets change**
     (`SystemFilesystem.java` compares an asset fingerprint), and every Pixiewood
     build changes them. `HOME` moved to the data directory root.
   - NLA failed: "OpenSSL LEGACY provider failed to load, no md4/rc4 support",
     then `SEC_E_NO_CREDENTIALS`. The legacy provider is a loadable module, and
     nothing can load it from an APK. OpenSSL's `no-module` option builds it into
     libcrypto.
9. **Real session (grd):** `transom-view-demo --check` passed, pixel-exact.
10. **The full Transom client.** Pixiewood's `no-appstream` patch for libadwaita
    no longer applies to libadwaita main (dead end), and it isn't needed: libadwaita
    main doesn't link libappstream any more. With the patch dropped, the client
    built from scratch in 266 s with no source changes.
11. **Behaviour:** the density sweep, clipboard, keyboard, windows, lifecycle, IME,
    audio and microphone, then H.264 against Windows 11, then sizes and timings.
    The sections below cover each.

## What works and what breaks

### Building

- The three crates build for `aarch64-linux-android` and `x86_64-linux-android`
  unchanged. The only warning is clang's "argument unused: -pie", from the
  shared-object trick.
- Transom's `cfg`s fall through sensibly on `target_os = "android"`: `unix` code
  (core dumps off) is compiled in, and `secrets.rs` takes its fallback,
  `AVAILABLE = false`.
- The bin-as-`.so` trick exports about 23,000 symbols. A version script exporting
  only `main` (and `JNI_OnLoad`, if one is ever needed) would trim that.
- Package names are lowercased from the AppStream ID
  (`io.github.jm2.transom.explore.viewdemo`).
- Pixiewood derives only `INTERNET` from the metainfo
  (`<requires><internet>always`). Other permissions have no mapping;
  `build-app.sh` patches `RECORD_AUDIO` into the generated manifest.
- Incremental Gradle runs take 10–14 s. A clean Transom build, including GLib, GTK,
  libadwaita and the rest, takes 266 s.

### Rendering, scale and density

GTK reports the activity window as both the surface and the only "monitor". The
monitor has no connector, manufacturer or model, and a refresh rate of 0 mHz:

```
display GdkAndroidDisplay | renderer GskCairoRenderer
surface 1280x744 logical, scale 2 (scale-factor 2) = 2560.0x1488.0 device px
monitor None None None: 1280x744 at 0,0 logical, scale 2 (factor 2), 0 mHz
toplevel state ToplevelState(MAXIMIZED | FOCUSED)
```

**Fractional scale is reported exactly** (`gdk_surface_get_scale` 1.5, 1.75, 2.25,
2.5, 3.5, with the integer scale-factor rounded up), and TransomView's tiles land 1:1.
`scale-check.sh` checks the probe's pattern in `screencap` output, which is the real
composited screen:

| density | GTK scale | TransomView request | visible on screen | exact pixels |
|---|---|---|---|---|
| 160 | 1 | 2560×1427, desktop 100%, device 100% | all | 3,653,120 / 3,653,120 |
| 240 | 1.5 | 2560×1340, 150%, 140% | all | 3,430,400 / 3,430,400 |
| 280 | 1.75 | 2560×1298, 175%, 180% | **1297 rows** | 3,320,320 / 3,320,320 |
| 320 | 2 | 2560×1254, 200%, 180% | all | 3,210,240 / 3,210,240 |
| 360 | 2.25 | 2560×1212, 225%, 180% | **1210 rows** | 3,097,600 / 3,097,600 |
| 400 | 2.5 | 2560×1167, 250%, 180% | all | 2,987,520 / 2,987,520 |
| 560 (1272×2772 screen) | 3.5 | 1274×2194, 350%, 180% | **1272 columns** | 2,605,056 / 2,605,056 (the first 2048 rows; the pattern repeats after that) |

**The edge is cut off at some scales.** `gdkandroidsurface.c` computes the logical
size with `ceilf (width / scale)`. At 3.5, a 1272 px window becomes 364 logical
pixels, which is 1274 device pixels, so the view asks the server for a desktop two
columns wider than the screen. What is visible is exact, but the last one or two rows
or columns of the remote desktop can't be seen.

The framebuffer stays exact after Activity recreation. Fullscreen wasn't verified on the
emulator, because Android's one-time hint was dimming the screen when the screenshot was
taken. On the OnePlus 15 it was exact.

![The probe's coordinate pattern](android-gtk-exploration/probe-pattern.jpg)

Real sessions use the demo's in-process `--check`, which renders the widget and
compares it with the framebuffer, so it isn't a screenshot:

```
grd 51:    check: scale 2, surface offset (0,0), window 2560x1488 device px, frame 2560x1488 at offset (0,0);
           3809280/3809280 pixels identical (100.0000%), 100.00% of frame visible -> PIXEL-EXACT
Windows 11 (AVC444v2 through MediaCodec): same line, 3809280/3809280 -> PIXEL-EXACT
```

The emulator says nothing about **GskGLRenderer or the MemoryTexture tile path's
upload cost on a real GPU**, because GL never initialised there. The probe's
busy-repaint numbers on Cairo with SwiftShader:

| busy | engine | painted | app CPU |
|---|---|---|---|
| 0% | — | 0 frames/s | 0% |
| 10% | 60.5 updates/s, 19 Mpx/s | 11–13 frames/s | 171–187% |
| 33% | 60.6 updates/s, 64 Mpx/s | 13.5–14 frames/s | 197–200% |
| 100% | 56–57 updates/s, 180 Mpx/s | 12–13 frames/s | 185–190% |

The rate stays flat from 10% to 100% damage, so the cost is per frame, not per
damaged pixel. That fits Cairo redrawing the whole widget each frame; GTK's Android
Cairo context does pass the damage bounds to `ANativeWindow_lock`. The host was
shared with other jobs (load average 6–8 on 32 threads).

**No dmabuf path, and no Vulkan.** The Android display sets
`vk_context_type = G_TYPE_NONE`, and nothing in `gdk/android` imports buffers. The
Android analogue of Transom's VA-API → dmabuf path (ADR 0006) would be MediaCodec →
`AHardwareBuffer` → EGLImage → GL texture. GDK has no texture type for that today.

### Video: H.264

- FreeRDP's `WITH_MEDIACODEC` decoder (flagged **experimental** at connect) worked
  against Windows 11: 314 `RDPGFX_CODECID_AVC444v2` updates decoded by
  `c2.goldfish.h264.decoder`, with a correct picture and a pixel-exact check.
- Decoded frames go through system memory into MemoryTexture tiles, as software
  decoding does on Linux.
- grd 51 in the lab container sent RemoteFX Progressive only. FreeRDP still
  initialised MediaCodec eight times while connecting.
- The first two Windows logons from Android were logged off by the server about 32 s
  after connecting ("initiated by the user logging off"). A Linux run of
  `scripts/view-check.sh` against the same VM then passed (reconnecting to an
  existing session), and so did the next Android run. That points at the first
  logon after the VM booted rather than at Android, but it wasn't isolated.

### Keyboard

- **The scancodes are wrong.** GDK's Android backend passes
  `AKeyEvent_getKeyCode` (Android's `AKEYCODE_*`) as `hardware_keycode` and
  translates it with a fixed table. `transom_view_core::keymap::from_hardware_keycode`
  takes the XKB branch on every target that isn't macOS or Windows:

  ```
  gtk key press keyval "a" keycode 29       ->  engine: Key { scancode: 21 }               (Y, should be 0x1E)
  gtk key press keyval "Escape" keycode 111 ->  engine: Key { scancode: 72, extended: true } (Up, should be 0x01)
  gtk key press keyval "F1" keycode 131     ->  engine: Key { scancode: 113 }              (should be 0x3B)
  ```

  An `AKEYCODE_*` table would fix the obvious keys. Android sets `AKEYCODE` from the
  key layout files, and a keyboard layout can remap codes. RDP wants the position,
  and `AKeyEvent_getScanCode` (the Linux evdev code on real keyboards) is the true
  position. GDK doesn't expose it.
- **System shortcuts.** Keys were injected with `input keyevent`/`keycombination`,
  which pass through the same window-manager policy as a keyboard:

  | keys | result |
  |---|---|
  | Ctrl+Alt+Del, Alt+F4, Alt+Esc, Ctrl+Space, Ctrl+C, F11, SysRq, Search | reach the app |
  | Alt+Tab | Alt reaches the app, then Android switches to the previous app |
  | Meta (alone) | opens the taskbar; the app never sees Meta |
  | Meta+Tab | goes to the launcher |
  | Meta+L | swallowed: nothing reaches the app, and the app keeps focus |

- `gdk_toplevel_inhibit_system_shortcuts` does nothing: the Android toplevel's
  `shortcuts-inhibited` property is hard-coded to `FALSE`. The Windows key can't
  reach the remote at all.
- **IME.** GTK has an Android input method context (`GtkIMContextAndroid`,
  `ImContext.java`). Gboard opens for Transom's GtkEntry fields and typing works,
  and the window resizes around the keyboard (`adjustResize`).
- TransomView has no input method context, which is deliberate: it sends scancodes.
  So on a device without a keyboard there's no way to type into a session, and IME
  composition never reaches the remote.

![Gboard typing into Transom's address bar](android-gtk-exploration/transom-gboard.png)

### Clipboard

Tested between the probe and Chrome on the emulator:

| direction | what | result |
|---|---|---|
| app → Android | text | works (Chrome pastes it) |
| Android → app | text | works, 17 bytes from Chrome |
| Android → app | image (Chrome's async clipboard) | works: `image/png` from a content URI, 12,445 bytes, and TransomView offers it as `[Png, Dib]` |
| app → Android | files (`GdkFileList`) | **fails**: `E Gdk: Failed to set clipboard: file:///data/user/0/…/cache/probe-clip.txt exposed beyond app through ClipData.Item.getUri()` (`FileUriExposedException`, targetSdk ≥ 24). The system clipboard keeps the previous text, and pasting inside the app still works. |
| Android → app | files | **not offered.** GTK advertises the `ClipDescription`'s MIME types; it doesn't build a `GdkFileList` or `text/uri-list`. Transom's `read_local_files` also requires `GFile::path()`, which content files lack. |

- GTK serialises every format of the local provider as soon as the clipboard is
  claimed: text, HTML and URI list, in `gdk_android_clipboard_send_to_remote` →
  `gdk_android_clipboard_clipdata_from_provider_async`, and the error above came
  67 ms after the claim. Transom's lazy `RemoteFiles`
  provider, which downloads only when something pastes, would therefore download at
  copy time.
- Getting remote files out needs a `FileProvider` and `content://` URIs.
  `gdkandroidcontentfile.c` already wraps content URIs as GFiles for reading.

### Phone size

The emulator was set to the OnePlus 15's 1272×2772 at 560 dpi, which is about 364
logical pixels wide. Transom has no narrow-window breakpoints, and mostly doesn't need
them: the main window, certificate and login dialogs, connection editor and landscape
all fit. With a session open the header is tight, and the "Connections" label is cut
off ("Connecti…"), because the view switcher always uses its wide form. A session at
this size wasn't tried: on a phone the remote desktop would be 1274×2194 at 350%.

![Login dialog and connection editor at phone size](android-gtk-exploration/transom-phone.png)

### Windows, tabs and fullscreen

- **No window decorations or client-side moves.** The toplevel is undecorated, its
  capabilities are maximize, fullscreen and minimize, and
  `begin_move`/`begin_resize` are empty.
- **Window size is fixed.** On this tablet-style emulator every window takes the
  whole screen, and a requested default size (500×300) is ignored.
- **A second window is a second task.** GTK starts another `ToplevelActivity` with
  `NEW_TASK | MULTIPLE_TASK` and Android shows it full screen. Back closes it
  (`close-request`). Detached tabs would take the same path; tab dragging wasn't
  tried.
- **Closed windows stay in Recents.** A closed window's task stays in Recents.
  Opening it makes GTK claim the unbound activity
  (`Gdk: Claiming unbound activity`), and the app's activate handler builds a new
  main window.
- **Fullscreen works.** The bounds become 1280×800 and the state includes
  `FULLSCREEN`. Android shows its one-time "Viewing full screen" hint.
- **Desktop windowing isn't covered.** A Googlebook uses freeform windows, and none
  of the above was tried with them. The `sdk_gpc` desktop emulator image would be
  the next step.

![Transom's certificate dialog](android-gtk-exploration/transom-trust-dialog.png)

### Lifecycle

- **Background: the session drops about 6 s after Home.** `dumpsys netpolicy` shows
  `UID=10222 … blocked_state={blocked=APP_BACKGROUND…}` with a firewall rule change
  at 02:13:25.380, and FreeRDP logged "The connection transport layer failed" at
  02:13:25.387. This Android 16 image blocks network access for apps in the
  background a few seconds after they leave the foreground. Keeping a session alive means a foreground service, with its
  notification and `FOREGROUND_SERVICE_*` permission, which is Java that neither
  GTK nor Pixiewood provides. The other option is reconnecting when the app comes
  back.
- **Activity recreation works.** Changing the font scale (`fontScale` isn't in the
  activity's `configChanges`) recreated the activity. The same `GdkSurface` detached
  and rebound to the new Activity, the process survived, and the framebuffer stayed
  exact. Rotation, size and density are in `configChanges`, so they only resize.
  `keyboard` and `keyboardHidden` aren't, so attaching or detaching a keyboard
  should recreate the activity in the same way (not tried).
- **Process death means a fresh start.** After `am kill` in the background, the
  next launch is a new process and a new `main()`, and session state is lost.
- **Back keeps the process.** Back closes Transom's window, the process stays up,
  and the next launch shows a new main window in the same process.
- **Every exit crashes.** Whenever `main()` returns, the process dies with
  `FORTIFY: pthread_mutex_lock called on a destroyed mutex` and SIGABRT in a
  `hwuiTask` thread. GTK's runtime closes its exit fd so that the main thread calls
  `exit()` (`gdkandroidruntime.c`). Presumably static destructors then run while
  Android's HWUI threads are still running. Seen in every demo run; a parallel
  exploration of another GTK app on this backend (Balun) sees the same.
- **No vsync source.** `GdkAndroidChoreographerSource` fails because the GTK thread
  has no `ALooper` when the display opens, so the frame clock isn't paced by the
  display.

### Audio and microphone

- **Playback works.** rdpsnd loads FreeRDP's AAudio backend, and while grd played a
  tone, AAudio opened and started a 44.1 kHz stereo output stream (`AAUDIO_OK`). The
  emulator ran with `-no-audio`, so the sound itself wasn't heard or recorded.
- **The microphone works once granted.** It needs `RECORD_AUDIO` in the manifest,
  which Pixiewood can't express, plus a runtime grant. GTK has no API for Android's
  runtime permission requests, so the grant came from
  `adb shell pm grant`.
  - With the grant, audin opened an AAudio input stream (`dir = INPUT`,
    `AAUDIO_OK`). The emulator's silent input reached grd as RMS 0.
  - Without it, audin loaded its backend, and the logs showed no input stream and no
    error.

### Storage and secrets

- **Config sits on app-specific external storage.** GLib's user config directory is
  `/storage/emulated/0/Android/data/<package>/files/etc`, and the data directory is
  alongside it. Transom's profiles and certificate trust store would live there.
  Other apps can't read it on Android 11+, but `adb shell` can, without `run-as`.
  It's removed on uninstall.
- **Don't keep anything in `files/`:** GTK's runtime empties it on every APK update
  that changes assets.
- **No keyring.** Transom compiles its fallback (`saving passwords isn't supported
  on this platform`), and the login dialog shows no "remember" option. Android's
  equivalent is the Keystore, through JNI.
- **Missing icons.** Three of Transom's icons aren't bundled by GTK or libadwaita:
  `computer-symbolic`, `document-edit-symbolic` and `network-offline-symbolic`. On
  Linux they come from the Adwaita icon theme, and Android has none. The Sessions
  tab, part of the header bar and the Disconnected page show the missing-image
  placeholder.

![Transom's login dialog, with no remember option](android-gtk-exploration/transom-login-dialog.png)

### Size, start-up, memory, CPU

| | |
|---|---|
| APK (debug, per ABI) | Transom 202 MB arm64-v8a, 196 MB x86_64; demo 234/227 MB; probe 168/161 MB |
| Why so big | Gradle's `stripDebugDebugSymbols` reports "Unable to strip the following libraries, packaging them as they are". The arm64 libraries are 199 MB unstripped and **68 MB** after `llvm-strip --strip-unneeded` (21 MB zipped). Largest stripped: libgtk-4 15 MB, libtransom 11 MB, libharfbuzz-subset 5.1 MB, libcrypto 5.1 MB. 40 libraries in all. |
| Start-up, Transom | From `am start` to the main window on screen (`startup-time.sh`, pixel poll, ±0.3 s): **warm 2.1–2.3 s** (n=5), **cold 7.4–8.0 s** after `pm clear` (n=3). Cold includes GTK's asset copy and the fontconfig cache. Android's own `TotalTime` is 1.07 s, its first frame, before GTK draws. |
| Start-up, demo | 1.5 s from launch to the first picture from grd (local server) |
| Memory (PSS) | Transom idle **72 MB** (RSS 196 MB); probe 90 MB; demo with a connected 2560×1488 grd session **220 MB** (native heap 166 MB, RSS 347 MB) |
| CPU | 0% idle with a session open; busy repaint above |

Release builds and R8 weren't tried; debug APKs are what Pixiewood's `build` makes.

## OnePlus 15

The arm64 APKs from `build-app.sh`, unchanged, over Wi-Fi adb. Sessions went through
`adb reverse`, so network figures mean nothing here.

| What | Result |
|---|---|
| Renderer | GskGLRenderer |
| Probe pattern, from screenshots | 2,580,888 / 2,580,888 exact; in fullscreen 2,605,056 / 2,605,056 (the first 2048 rows) |
| gnome-remote-desktop session, in-process check | 302–316 of 3,107,286 pixels differ, all by 1 |
| Windows 11 session, in-process check | 2,993 of 3,107,286 pixels differ: 2,991 by 1, two by 2–3 |
| H.264 from Windows 11 | `c2.qti.avc.decoder`, the hardware decoder, at 1274×2439 |
| Audio out | AAudio stream open and started at 44.1 kHz. The phone's media volume was zero, so nobody heard it |
| Transom start, `am start -W` | 4.6 s the first time, then 243, 251 and 267 ms |
| Demo, process start to first picture | 2.0 s |
| Transom idle | PSS 119 MB |
| Demo connected, remote idle | PSS 259–264 MB, steady, 0% CPU |

![Transom, and a live session with moving video, on the OnePlus 15](android-gtk-exploration/op15-transom-session.png)

**Not strictly exact on this GPU.** The differing pixels in the gnome-remote-desktop
session are on high-contrast text edges (a 0 becomes a 1, a 255 becomes a 254). A
screenshot shows the same kind of difference, so it isn't only the check's readback. It
can't be seen. It would fit the GPU's linear texture filter sampling slightly off-centre,
which the probe's smooth gradients wouldn't show. That is a guess: nearest-neighbour
filtering wasn't tried.

**The clipped edge is real.** At scale 3.5 the last two columns are off screen, as on the
emulator. With GL, the two rows that don't fit are lost at the top, under the status bar.

**Repaint speed**, from the probe (its view is 1274×2029 here):

| busy | painted | app CPU |
|---|---|---|
| 0% | 0 frames/s | 0% |
| 10% | 60 frames/s | 44–45% |
| 33% | 57–58 frames/s | 61–67% |
| 100% | no figure: Android killed the app within 15 s (58 frames/s, 84% CPU with the [fix](#the-gl-renderer-leaks-graphics-memory)) | — |

### The GL renderer leaks graphics memory

Memory in the probe at the 10% load (four 256×256 textures a frame), from
`dumpsys meminfo`:

| | start | after about 30 s | 20 s after the load stopped |
|---|---|---|---|
| GskGLRenderer, PSS | 138 MB | 838 MB | 863 MB |
| of which "Gfx dev" | 14 MB | 587 MB | 600 MB |
| `GSK_RENDERER=cairo`, PSS | 106 MB | 112 MB | 113 MB |

At 100% Android killed the probe: `reason=3 (LOW_MEMORY)`, RSS 1.4 GB. A real session does
it too, more slowly: a small moving ball took PSS from 270 to 314 MB in 36 s, and it was
330 MB 25 s after the video ended.

**The cause is a reference leak in GTK main**, and it isn't specific to Android. Commit
`5873a71c63` (2026-12-05, "uploadop: Store the layout in the op") made
`gsk_gpu_upload_op_setup()` take its own reference to the image, but
`gsk_gpu_upload_texture_op_try()` still returns `g_object_ref (image)`. One reference is
left over, so the GPU copy of every uploaded texture leaks. The fix is `return image;`:
[`gtk-upload-image-leak.patch`](../experiments/android/patches/gtk-upload-image-leak.patch).

The probe at the 10% load on Linux (headless mutter, GskGLRenderer, amdgpu), GPU memory
from the DRM `fdinfo` counters, two runs each:

| GTK | after 9 s | after 18 s | after 27 s |
|---|---|---|---|
| `b8a5c277ec`, the commit before | 80, 86 MB | 80, 80 MB | 66, 72 MB |
| `5873a71c63` | 512, 1140 MB | 1728, 2348 MB | 2920, 3556 MB |
| `98775b2981` (the phone's) with the fix | 80, 84 MB | 80, 78 MB | 66, 70 MB |

A small GTK program without Transom,
[`gtk-upload-leak.c`](../experiments/android/patches/gtk-upload-leak.c), shows the same, and
shows that the Vulkan renderer leaks too. `98775b2981` without the fix grew at the same rate. With it, the 100% load stays flat too.
As of 2026-12-10 no GTK release contains the commit and GTK main has no fix.

**On the OnePlus 15 the fix holds.** The probe, built from the same GTK with the patch
(2026-12-11):

| load, GskGLRenderer | "Gfx dev" | PSS | painted | app CPU |
|---|---|---|---|---|
| idle | 13 MB | 150 MB | — | — |
| 10% for 30 s | 12 MB (587 MB without the fix) | 161 MB | 61 frames/s | 43% |
| 33% for 15 s | 21 MB | 175 MB | 60 frames/s | 59% |
| 100% for 40 s | 23 MB (killed within 15 s without the fix) | 203 MB | 58 frames/s | 84% |

The Balun exploration ran its app with the patch on the same phone: 60 s of live 1080i
video, "Gfx dev" between 1.0 and 2.7 MB.

`GSK_RENDERER=cairo` on the phone painted 62, 59 and 47 frames/s at 10%, 33% and 100%, but
with 343–365% CPU. It works as a fallback, at four to eight times the CPU cost.

Dead ends on the way there:

- GTK's own cache looked innocent: `GSK_DEBUG=cache` reports a steady 50 textures. It had
  dropped its reference; the leftover one isn't the cache's.
- `GSK_CACHE_TIMEOUT=0` made it about four times faster on the phone, which suggested the
  driver mishandled textures deleted while in use. It doesn't:
  `experiments/android/gles-texture-test` does the same without GTK and stays at 1–4 MB on
  that phone, with RGBA, BGRA and single-channel textures.
- The first Linux comparison used GTK 4.24.2, which is flat, and so pointed at Android. It
  was the wrong comparison; the same revision on Linux leaks.
- The Balun exploration saw flat resident memory while playing video on the same phone and
  GTK revision. Its frames go through the same function, so they probably leaked as well.
  Resident memory may miss large textures; that wasn't checked.

### Exits

Started without its argument file, the demo exits at once. The first exit was the SIGABRT
seen on the emulator. Android then restarted the app several times within half a second,
and those exits were SIGSEGVs in ART's JIT thread.

## Gaps between what Transom needs and what the backend provides

| Transom needs | Android backend today | Where the work would be |
|---|---|---|
| Positional scancodes | Android keycodes as `hardware_keycode`, no scancode | TransomView: an Android table; GDK: exposing `getScanCode` (upstream question) |
| System shortcuts in fullscreen | `inhibit_system_shortcuts` does nothing; Meta and Alt+Tab go to the system | GDK/Android; whether any app-level API exists for desktop-mode Android is unverified |
| Sessions that survive the background | Network blocked about 6 s after Home | App: a foreground service (Java), or reconnecting |
| Remote → local file copy | `file://` URIs rejected by `ClipData` | GDK: a FileProvider or content URIs; Transom: a staging directory it can share |
| Local → remote file paste | No `GdkFileList` from content URIs; Transom needs `GFile::path()` | GDK and Transom (read through GFile streams, not paths) |
| Lazy clipboard providers | Every format serialised at claim time | GDK (Android's `ClipData` is eager by design) |
| Password storage | None | Transom: Keystore through JNI |
| Microphone | No manifest mapping, no runtime request API | Pixiewood, GTK (a portal-like permission request) |
| Zero-copy video | No dmabuf, Vulkan or AHardwareBuffer texture | GDK |
| A surface size that fits the screen | Rounded up: up to 2 px cut off at fractional scales | GDK |
| Icons from the system theme | No icon theme | Transom: bundle the icons it uses |
| Windows that move and resize | Only on desktop windowing, untested | — |
| Steady memory in a long session | GTK main since 2026-12-05 leaks every uploaded texture | GTK: a one-line fix |
| A clean exit | SIGABRT at exit | GTK runtime |
| A vsync-paced frame clock | No Choreographer on the GTK thread | GDK/Android |

## Possible upstream reports (none filed)

- **GTK (gsk/gpu):** every uploaded texture leaks since `5873a71c63`. The cause, the fix and
  a comparison are above. GTK's contribution policy requires disclosing AI use and a person
  who understands the change and stands behind it.
- **GTK (gdk/android):**
  - The logical surface size is rounded up, so content can extend past the window's
    edge at fractional scales.
  - `exit()` after `main()` returns aborts in `hwuiTask` (FORTIFY destroyed mutex).
  - The Choreographer source fails for lack of a looper on the GTK thread.
  - `shortcuts-inhibited` is hard-coded.
  - Clipboard `file://` URIs throw `FileUriExposedException`.
  - Clipboard formats are serialised eagerly.
  - No scancode is exposed on key events.
  - `SystemFilesystem` wipes `files/` on every asset change; at least document it.
  - HOME and `XDG_CACHE_HOME` aren't set, which costs a fontconfig rescan on every
    launch.
- **Pixiewood:**
  - The `no-appstream` libadwaita patch fails against libadwaita main and appears
    unnecessary now.
  - No way to declare permissions beyond internet.
  - Gradle can't strip the libraries it packages.
  - The README could mention the bin-as-shared-object route for Rust apps.
- **FreeRDP:**
  - With `WITH_LIBRARY_VERSIONING=OFF`, the `.pc` files name libraries that don't
    exist.
  - WinPR's Android Unicode and JNI helpers assume `JNI_OnLoad` ran, and assert
    when it didn't. Reproduce by loading libwinpr as a dependency of a
    `dlopen`ed library.
- **OpenSSL / FreeRDP packaging:** the legacy provider needs `no-module` on Android.
  Worth a line in FreeRDP's Android build docs.

## How far from usable

On a Googlebook with a keyboard, a usable build needs at least the following. The
first two are small and in Transom's hands. The others need new Java and JNI glue,
or changes in GTK:

- **An Android scancode path.**
- **Bundled icons.**
- **A foreground service** (or reconnecting), so sessions survive the background.
- **Keystore-backed passwords.**
- **A clipboard file story.**

System shortcut capture and zero-copy video depend on GTK. So does the graphics memory
leak: until GTK main is fixed, a build needs the patch above or an older GTK revision.

The launcher key and freeform windows are unknowns until the Mica is on adb.

Decisions that seem to be the maintainer's, noted and not acted on:

- whether Android is a target at all;
- whether Transom should own Java code (a foreground service, a FileProvider,
  Keystore);
- whether to bundle icons rather than rely on a theme;
- whether a phone or tablet without a keyboard needs an on-screen keyboard path into
  sessions;
- how to distribute, given that nothing goes to Google Play.

## Still open

On the Mica, with the APKs from `build-app.sh`:

- **The device itself:** `adb shell getprop ro.product.cpu.abilist`,
  `ro.build.fingerprint`, `wm size` and `wm density`.
- **Pixel check:** `scale-check.sh <serial> <densities…>`, which also shows whether
  GL comes up (look for `renderer Gsk…` in the probe's info line).
- **The keyboard:** compare `getScanCode` with the keycodes from the probe's key
  log, and see what the Googlebook's launcher key and the Meta shortcuts do.
- **Freeform windows:** second windows and resizing.

On either device: audio someone can hear, the microphone, battery and long sessions.

Ideas not tried:

- an optimised GTK build. Balun's exploration found that `-O2` halves fontconfig's first
  scan, and that calling `FcInit()` in `main()` before GTK starts keeps that scan from
  blocking the UI thread, which on a first launch can bring up "isn't responding". With
  that call, Balun had no such dialog in 17 cold launches on the OnePlus 15;
- a version script for the exported symbols, and stripping in `cargo-build.sh`;
- the desktop emulator image (`sdk_gpc_x86_64`) for freeform windows;
- an `AKEYCODE` → scancode table in `transom-view-core` (cheap);
- a minimal foreground service in the generated Java project;
- importing MediaCodec output as an EGLImage through `GdkGLTextureBuilder` instead
  of system memory;
- building GTK with `-Dvulkan` for Android, if that's possible.

## Where the code and evidence are

- **The code:** [`experiments/android/`](../experiments/android/README.md) holds the
  build container, SDK setup, FreeRDP build, Pixiewood manifests, the probe and the
  demo wrapper, the pixel checker and the emulator script.
- **Screenshots:** downscaled ones in
  [`docs/android-gtk-exploration/`](android-gtk-exploration/).
- **Full-size evidence (scratch, not in git):** full-size screenshots, logs and the
  emulator are in `/var/tmp/android-explore.t1Hs/`. That includes
  `scale-check/density-*.png`, `log-*.txt` (build logs), `linux-win11-check.txt` and
  `shot-*.png`.
