# 0007 — Android, through GTK's own backend

- Status: accepted
- Date: 2026-12-11

## Context

Phones, tablets and Chromebooks, and now Googlebooks with desktop windows, run Android.
GTK has had an Android backend since 4.18. It is experimental, but it runs the whole of
Transom: libadwaita's adaptive layout, the session view, FreeRDP.

## Decision

1. **The same app** (ADR 0002): no separate Android frontend, no web view. Differences
   are small `cfg(target_os = "android")` branches. What suits a small or touched screen
   (the narrow layout, touch input) applies on every platform.
2. **Android 12 (API 31) and later, arm64 and x86_64, in one package.** Android installs
   the libraries for the device's architecture, so nobody has to know which to download.
   They are compressed in the package, which Android allows when it unpacks them at
   install: 38 MB to download rather than 93, and 81 MB installed.
3. **No Gradle, no container, no Pixiewood.** `scripts/build-android.sh` runs Meson for
   GTK, then OpenSSL's, FreeRDP's and Cargo's builds, then `aapt2`, `javac`, `d8` and
   `apksigner` from the SDK. Every source is pinned in the repository. FreeRDP is the
   Flatpak's release, read from its manifest.
4. **No new crates.** `transom-android` calls Java through `bindgen`'s bindings to the
   NDK's `jni.h`. The `jni` and keyring crates would have added about 28 packages, and
   syn 2 beside syn 3.
5. **Java only for what GTK doesn't offer** (`build-aux/android/java`): links and files
   from other apps, saved passwords (the Keystore), the notification that keeps sessions
   connected, desktop fullscreen, the keys' positions, the CA certificates as a file.
6. **Signed with the project's own key, and published on GitHub's releases page** only
   (`docs/packaging.md`).

## Consequences

- Transom builds GTK and its libraries itself here, so their security fixes need a
  Transom release. The daily Bundled libraries workflow watches them.
- Three patches are kept in `build-aux/android/subprojects/packagefiles/`: touchpad and
  mouse wheel scrolling and the save dialog's file name in GTK, and the user's
  directories in GLib. Drop each once a
  release has it.
- No devices and no files on the clipboard: Android gives apps no paths or drivers for
  them that FreeRDP could use. No screen reader either, until GTK's Android backend has
  accessibility.
- CI builds and lints both architectures, and starts the package on Android 12, with its
  x86_64 libraries. GitHub's arm64 runners lack the virtualisation the emulator needs, so
  the arm64 libraries can only be tested by hand, on a device. The exploration before
  this decision ran its arm64 builds on a OnePlus 15 (Android 17) and a Googlebook; the
  package as merged hadn't been tried on an arm64 device yet.
