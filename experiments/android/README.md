# Transom on GTK's Android backend: experiment code

Everything needed to rerun the exploration written up in
[`docs/android-gtk-exploration.md`](../../docs/android-gtk-exploration.md). None of
it is part of Transom's build or CI. It builds the unmodified `transom`,
`transom-view` and `transom-view-freerdp` crates for Android with
[Pixiewood](https://github.com/sp1ritCS/gtk-android-builder), plus two small test
apps.

## What's here

| Path | What it is |
|---|---|
| `Containerfile`, `run-in-container.sh`, `env.sh` | A Fedora 45 build container (Pixiewood's Perl modules, JDK 25, meson, Rust via rustup). Every build step runs in it, with `$ANDROID_EXPLORE` and this checkout mounted at their host paths. |
| `setup-sdk.sh` | Installs the SDK pieces, NDK 30.0.16248370, the emulator and an API 36 system image, Rust with the two Android targets, and Pixiewood (pinned) into `$ANDROID_EXPLORE`. |
| `emulator.sh` | Creates and starts the headless emulator (on the host, needs KVM). |
| `build-gtk-demo.sh` | Baseline: GTK's own gtk4-demo APK, the way GTK's CI builds it. |
| `build-freerdp.sh` | OpenSSL 4.1.1 and FreeRDP 3.34.2 (the Flatpak's pinned source) for arm64-v8a and x86_64, into `$ANDROID_EXPLORE/native/<abi>`. |
| `app/` | The meson project Pixiewood builds for each app. Its `custom_target` runs `cargo-build.sh`, which links the Rust binary crate as a shared library (see below). `android-startup.c` is linked into every app. |
| `apps/*.xml`, `apps/*.metainfo.xml` | Pixiewood manifests and AppStream metadata for the three apps: `probe`, `view-demo` and `transom`. |
| `build-app.sh <app>` | Builds one app's APKs (`FRESH=1` starts over; `EXTRA_PERMISSIONS="RECORD_AUDIO"` adds manifest permissions Pixiewood can't express). |
| `rust/probe` | `transom-probe`: a TransomView fed by a synthetic engine that paints a pattern in which every pixel encodes its own coordinates. Buttons for busy repaint, a second window, fullscreen, inhibit shortcuts, and copying and pasting text and files. It logs to logcat (`rust-stdio` tag). `PROBE_BUSY=10` starts the 10% load without a tap; it also builds and runs on Linux with plain `cargo run`. |
| `rust/view-demo` | `transom-view-demo`: `crates/transom-view/examples/transom-view-demo.rs`, copied at build time with its argument parsing and audio settings swapped for Android-friendly ones (see its `build.rs`). |
| `patches/gtk-upload-image-leak.patch` | Fixes GTK main's texture leak. `build-app.sh` applies it unless `GTK_LEAK_FIX=0`. |
| `patches/gtk-upload-leak.c` | Shows that leak in plain GTK on Linux. The build line is at the top of the file. |
| `gles-texture-test/main.c` | Creates, draws and deletes textures in plain GLES, without GTK, and prints the Adreno memory mapped into the process. Build: `$NDK/toolchains/llvm/prebuilt/linux-x86_64/bin/aarch64-linux-android37-clang -O2 -o gltest main.c -lEGL -lGLESv3`. Push it to `/data/local/tmp` and run `gltest MODE [FRAMES] [bgra\|rgba\|r8]` in `adb shell`, where MODE is `info`, `reuse`, `finish`, `now`, or how many frames later to delete (1–15). |
| `check-pattern.py` | Finds the probe's pattern in a screenshot and counts the pixels that are exactly right. Exits 0 when every one is. |
| `scale-check.sh` | Runs the probe at several display densities and checks each with `check-pattern.py`. |
| `startup-time.sh` | Times a launch to the first visible main window by polling `screencap`. |

### Linking a Rust binary as an Android app

GTK's Android runtime `dlopen`s the library named by the manifest's
`gtk.android.lib_name` (Pixiewood sets it to the meson target) and calls its
`main(argc, argv, envp)`. `cargo-build.sh` links the unchanged binary crate with
`-C link-arg=-shared`: clang drops `-pie`, the output is a shared object, and the
`main` that rustc generates is exported, so Rust's normal start-up runs. The cost is
about 23,000 exported symbols, which a version script could trim.

`android-startup.c` runs as a constructor before `main`:

- it sends stdout and stderr to logcat under the `rust-stdio` tag;
- it sets `HOME` and `XDG_CACHE_HOME` to the app's private data directory, so
  fontconfig can keep its cache; without that, the first frame waits on a full font
  scan every launch;
- it reads `KEY=VALUE` lines from `$HOME/startup.env`, which is the only way to give
  an app environment variables (`RUST_LOG`, `WLOG_LEVEL`, `GSK_RENDERER`,
  `DEMO_AUDIO`, ...) from adb.

## Rerunning

```sh
export ANDROID_EXPLORE=$(mktemp -d -p "${TMPDIR:-/var/tmp}" android-explore.XXXX)
R=experiments/android/run-in-container.sh
$R experiments/android/setup-sdk.sh
$R experiments/android/build-freerdp.sh            # arm64-v8a x86_64 by default
$R experiments/android/build-app.sh probe
$R experiments/android/build-app.sh view-demo
$R experiments/android/build-app.sh transom
experiments/android/emulator.sh                    # prints emulator-5554
```

The APKs land in
`$ANDROID_EXPLORE/work/<app>/src/.pixiewood/android/app/build/outputs/apk/debug/`,
one per ABI plus a universal one. Package names are
`io.github.jm2.transom.explore.{probe,viewdemo,transom}`, and the activity is
`org.gtk.android.ToplevelActivity`:

```sh
adb install -r app-x86_64-debug.apk
adb shell am start -n io.github.jm2.transom.explore.probe/org.gtk.android.ToplevelActivity
adb logcat -s rust-stdio
```

### Pixel check

```sh
experiments/android/scale-check.sh emulator-5554 160 240 280 320 360 400
```

### The FreeRDP demo against the lab servers

Start the test servers (`scripts/test-servers.sh up`). From the emulator the host's
loopback is `10.0.2.2`; on a real device, use `adb reverse tcp:13389 tcp:13389` and
`localhost`. GTK's runtime passes no command line, so the demo reads its arguments,
one per line, from `transom-view-demo.args` in the app's config directory
(`/sdcard/Android/data/<package>/files/etc/`). The password goes in a file in the
app's private storage, written with `run-as` so it never appears on a command line:

```sh
P=io.github.jm2.transom.explore.viewdemo
source scripts/lib/state.sh
adb shell run-as $P sh -c "'umask 077 && cat > grd.pw'" < "$STATE/grd.pw"
printf '%s\n' 10.0.2.2:13389 "$(sed -n 1p "$STATE/grd.creds")" --password-file grd.pw \
	--trust "$(podman logs transom-grd 2>&1 | sed -n 's/^TLS fingerprint: //p' | tail -1)" \
	--check --check-after-ms 6000 > args.txt
adb push args.txt /sdcard/Android/data/$P/files/etc/transom-view-demo.args
printf 'RUST_LOG=info\nWLOG_LEVEL=WARN\n' | adb shell run-as $P sh -c "'cat > startup.env'"
adb shell am start -n $P/org.gtk.android.ToplevelActivity
```

`adb install -r` keeps the app's data. Don't keep anything in the app's `files/`
directory: GTK's runtime empties it whenever the APK's assets change, which is every
build.

## Cleaning up

`adb -s emulator-5554 emu kill`, then remove `$ANDROID_EXPLORE` (about 35 GB with
the SDK, the NDK, two FreeRDP builds and three Pixiewood trees).
