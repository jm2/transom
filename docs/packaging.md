# Platforms and packages

| Platform | Package | Built by | Notes |
|---|---|---|---|
| Linux x86_64, aarch64 | Flatpak (GNOME 51) | `build-aux/flatpak/io.github.jm2.Transom.yml` (`scripts/build-linux.sh --flatpak`) | Builds its own FreeRDP (with RDPEAR); H.264 from codecs-extra. Smart-card (`pcsc`), printer (`cups`) and USB access are not granted by default (`flatpak override`; Transom names the command) |
| Linux x86_64, aarch64 with glibc 2.39+ (Ubuntu 24.04+, Debian 13+, Fedora 42+, Arch, openSUSE Tumbleweed) | AppImage | `build-aux/appimage/build-freerdp.sh`, then `build-aux/appimage/build-appimage.sh` (`scripts/build-linux.sh --appimage`, on Debian 13) | Builds FreeRDP from the Flatpak's pinned source (its tarball, SHA-256, patches and CMake options, read from the manifest; Debian's hardened compiler flags) and Transom against it; bundles that FreeRDP and Debian 13's GTK and FFmpeg, leaving the host libraries on `build-aux/appimage/excludelist` (glibc, the graphics stack, …) to the system; the pinned AppImage type2 runtime. Like the Flatpak's, this FreeRDP has RDPEAR and no software H.264 decoder (`-DWITH_VIDEO_FFMPEG=OFF`): H.264 is negotiated only when VA-API decoding works |
| Fedora 44+ | RPM | `build-aux/rpm/transom.spec` (offline, `scripts/dist.sh` tarballs); Packit → COPR (`.packit.yaml`) | Requires FreeRDP ≥ 3.33.1 (`freerdp-libs >= 2:3.33.1`: Fedora's FreeRDP has epoch 2). Release workflow also builds an RPM with `cargo generate-rpm` (`scripts/build-linux.sh --rpm`) |
| Debian 13 with trixie-backports | .deb | `cargo deb -p transom` (`scripts/build-linux.sh --deb`), against trixie-backports' FreeRDP | Requires FreeRDP ≥ 3.33.1 (`libfreerdp3-3`, `libfreerdp-client3-3`, `libwinpr3-3`): Debian 13's own 3.15 has known security problems, and every Ubuntu release so far is too old (25.10: 3.16, 26.04: 3.32.2) |
| Arch Linux | pkg.tar.zst | `build-aux/arch/PKGBUILD` (committed HEAD, `scripts/build-linux.sh --arch-pkg`); `build-aux/arch/PKGBUILD.aur` (AUR, release tarball) | Requires `freerdp>=2:3.33.1` (Arch's FreeRDP has epoch 2) |
| macOS 13+ (Apple silicon) | .app / .dmg | `scripts/build-macos.sh --dmg` (Homebrew) | Ad-hoc signed; not notarised yet. Brings Mozilla's CA certificates, an empty OpenSSL configuration and OpenSSL's legacy provider; the launcher points OpenSSL and GIO at them, not at Homebrew's prefix (`scripts/check-macos-bundle.sh --hide-homebrew` checks, in CI) |
| Windows 10/11 x64, arm64 | portable .zip, Inno Setup installer | `scripts/build-windows.ps1 [-InnoSetup]` (MSYS2 CLANG64/CLANGARM64) | Unsigned. The installer registers `.rdp` and `rdp://` (optional task, off by default). Brings Mozilla's CA certificates (`etc\ssl\cert.pem`) and OpenSSL's legacy provider (`lib\ossl-modules\`), where MSYS2's relocatable OpenSSL looks |
| Android 12+ (API 31), arm64 and x86_64 | .apk | `scripts/build-android.sh [aarch64] [x86_64]` (Meson, the Android SDK and NDK; no Gradle) | One package for both architectures, with their libraries compressed: Android unpacks the device's when it installs it. Builds GTK, libadwaita and what they need from the releases and commits pinned in `build-aux/android/subprojects/`, OpenSSL, and the Flatpak's FreeRDP with Android's options (no Kerberos, USB, printers or smart cards; sound through AAudio, H.264 through MediaCodec). GTK's Android runtime loads Transom as a library and calls its `main`. Signed with the project's key ([below](#android-signing)); not on Google Play |

The three desktop `scripts/build-*` helpers take the same modes as Tributary's and Balun's
(`--help` / `-Help` lists them) and check every build dependency before building, naming
the packages to install for anything missing; the AppImage, macOS and Windows bundlers
also fail if FreeRDP, WinPR or FFmpeg links a library `scripts/bundled-versions.py`
neither watches nor lists as deliberately unwatched (`--closure`).
`.github/workflows/release.yml` builds all of these. Run with no tag, it packages the
selected branch as a dry run. Run on a release tag (the tag as the workflow's ref, and
as its `tag` input), it checks that the tag is annotated and its commit is on `main`,
builds every package from that commit, writes `SHA256SUMS.txt` over the exact asset
list, attests build provenance, verifies each asset's attestation names the tag and its
commit, and creates a **draft** release from exactly those assets, checked against
`SHA256SUMS.txt`, with the tag's changelog section. Run again on the tag, it replaces
the draft's assets; it refuses a published release, and a draft holding any other
file (delete that file from the draft first). Anyone can check an asset's provenance:

```sh
# The tag's commit; stop if it can't be looked up (an empty digest isn't checked).
commit="$(gh api repos/jm2/transom/commits/vX.Y.Z --jq .sha)" && [ -n "$commit" ] &&
gh attestation verify <file> --repo jm2/transom \
    --signer-workflow jm2/transom/.github/workflows/release.yml \
    --source-ref refs/tags/vX.Y.Z --source-digest "$commit" \
    --deny-self-hosted-runners
```

(v0.1.3 and earlier ran on `main`, and their provenance records `main`'s commit at the
time, not the tag's: for those, `--source-ref refs/heads/main` without
`--source-digest`.)

The release's and CI's build containers are pinned by digest, each with the tag it was
taken from and the date; the daily Bundled libraries workflow opens an issue when a
pinned tag moves (`scripts/container-pins.py --check`; `--update` re-pins). The
Flatpak's (and the AppImage's and Android's) FreeRDP, the Flatpak's pcsc-lite and
Android's OpenSSL tarballs are pinned by SHA-256: take a new pin from `scripts/verify-upstream.sh URL`, which first checks the tarball's
OpenPGP signature against the project's key, committed in `build-aux/upstream-keys/`
with its fingerprint pinned in the script; CI runs it over the current pins whenever
one of them, a key or the script changes (`upstream-signatures.yml`).

### Cutting a release

1. Open a pull request "release: prepare vX.Y.Z" that sets the version everywhere:
   `[workspace.package]` and the `transom-*` path dependencies in `Cargo.toml` (then
   `cargo update -w` for `Cargo.lock`),
   `pkgver` in both `build-aux/arch/PKGBUILD*`, `upstream_version` and `Version` in
   `build-aux/rpm/transom.spec` (a prerelease `0.2.0-rc.1` is `Version: 0.2.0~rc.1`), a
   `## [X.Y.Z] — date` section and its link in `CHANGELOG.md`, and a `<release>` in the
   metainfo. `python3 scripts/release_check.py --tag vX.Y.Z` must pass. Record the
   bundled libraries' versions too (`scripts/bundled-versions.py --write`, which needs
   podman or docker for Debian's): the daily Bundled libraries workflow compares
   against them. Merge it.
2. Tag the merge commit on `main` with an annotated tag and push it:
   `git tag -a vX.Y.Z -m "Transom vX.Y.Z" && git push origin vX.Y.Z`.
3. Run the workflow on the tag: `gh workflow run release.yml --ref vX.Y.Z -f tag=vX.Y.Z`.
   (Run from a branch with a tag, it stops: the provenance would name the branch.)
4. Check the draft release (assets, notes), then publish it. Publishing starts Packit's
   COPR builds (`.packit.yaml`); release tags can't be moved or deleted afterwards.

### Android signing

Android installs an update only if it is signed with the installed app's key, so every
release needs the same one: losing it means every user must uninstall Transom, and so
lose its connections and passwords, to get the next release. Make it once, and keep it
and its password somewhere safe outside GitHub too:

```sh
keytool -genkeypair -keystore transom-android.p12 -storetype PKCS12 -alias transom \
    -keyalg RSA -keysize 4096 -validity 36500 -dname "CN=Transom"   # asks for a password
base64 -w0 transom-android.p12 |
    gh secret set ANDROID_KEYSTORE --env android-release --repo jm2/transom
gh secret set ANDROID_KEYSTORE_PASSWORD --env android-release --repo jm2/transom  # asks for it
keytool -exportcert -keystore transom-android.p12 -alias transom | sha256sum | cut -d' ' -f1 |
    gh variable set ANDROID_CERTIFICATE_SHA256 --repo jm2/transom
```

The secrets belong to the `android-release` environment, which only `v*` tags may deploy
to (Settings → Environments; or `gh api -X PUT repos/jm2/transom/environments/android-release`
with a custom deployment policy, then a `v*` tag policy). Repository secrets would be
readable by a workflow run from any branch of this repository: `gh secret list --repo
jm2/transom` should show no Android ones.

The release workflow's `android` job builds the package with a throwaway key.
`android-sign`, which checks out and runs nothing of the project's, signs it again with
this one, and stops the release unless the certificate is the one
`ANDROID_CERTIFICATE_SHA256` names. Without the secrets and the variable a release stops
there. Only a tagged release uses the environment and gets the key: a dry run's
package, and CI's, keep the throwaway one. A dry run still reads its package's
certificate, so it shows when the runner's `apksigner` has changed what it writes.

The version code Android compares is made from the version (0.1.4 is 104), so a
prerelease has the same one as its release, and minor and patch numbers stop at 99.

### Updating the Android libraries

`build-aux/android/subprojects/` has one Meson wrap for each library. Most come from
Meson's WrapDB: update those with `meson wrap update NAME` in `build-aux/android` (freetype2,
fribidi, gdk-pixbuf, libpng, libtiff, libxml2, pixman, proxy-libintl). WrapDB is
behind for the rest, so edit their wraps by hand: GNOME's releases (GLib, GTK,
libadwaita, Pango) with the SHA-256 that download.gnome.org lists, cairo, HarfBuzz,
fontconfig and PCRE2 from their own release pages, and graphene, libepoxy, gvdb and ministream at
the commits that GTK's, GLib's and libadwaita's own wraps name. `meson wrap update` on those would go back
to WrapDB's older release, and on glib.wrap drop its patch. Where a security fix comes
before WrapDB has it, point the wrap at the new release's commit and keep WrapDB's build
files, as `libffi.wrap` and `libjpeg-turbo.wrap` do, and update their `# Release` line,
which the daily check reads. `scripts/check-android.sh APK` then checks that the package
runs on a connected device or emulator; CI does that on Android 12, with the package's
x86_64 libraries.

## Licence notices

Every package carries Transom's licence (`COPYING`) and
`RUST-CRATE-LICENSES.txt`: the licence texts and copyright notices of the Rust crates
compiled into the binary, the transom-view libraries' Apache-2.0 among them.
`scripts/gen-licenses.sh` writes it to `build-aux/packaging/` with
[cargo-about](https://github.com/EmbarkStudios/cargo-about) (`about.toml`, template
`build-aux/packaging/about.hbs`), over the union of the shipped targets. The file is
committed, so the offline builds (Flatpak, RPM spec, Arch) need no extra tool: rerun the
script after changing `Cargo.lock`. A crate whose archive has no licence file would get the
licence's standard text with a placeholder copyright line; the script puts its upstream
notice there from `build-aux/packaging/crate-notices.toml`, and fails for a crate that
has none listed. `scripts/verify.sh` fails while the file is stale
(CI installs cargo-about 0.9.3; locally,
`cargo install --locked cargo-about --version 0.9.3 --features cli`).

| Package | Licence files |
|---|---|
| Windows .zip / installer | top of the folder (the install folder): `COPYING.txt`, `THIRD-PARTY-NOTICES.txt`, `RUST-CRATE-LICENSES.txt`, `BUNDLED-PACKAGES.txt`, `licenses\` |
| macOS .app | `Transom.app/Contents/Resources/`: `COPYING`, `THIRD-PARTY-NOTICES.txt`, `RUST-CRATE-LICENSES.txt`, `BUNDLED-PACKAGES.txt`, `licenses/` |
| .deb | `/usr/share/doc/transom/`: `copyright` (COPYING), `RUST-CRATE-LICENSES.txt` |
| .rpm (`cargo generate-rpm`) | `/usr/share/licenses/transom/`: `COPYING`, `RUST-CRATE-LICENSES.txt` |
| RPM spec, Arch | `/usr/share/licenses/transom/`: `COPYING`, `LICENSE-APACHE`, `RUST-CRATE-LICENSES.txt` |
| Flatpak | `/app/share/licenses/io.github.jm2.Transom/transom/`: the same three; flatpak-builder puts FreeRDP's and pcsc-lite's beside it |
| AppImage | `usr/share/doc/transom/` in the image (`--appimage-extract` unpacks it): `COPYING`, `THIRD-PARTY-NOTICES.txt`, `RUST-CRATE-LICENSES.txt`, `BUNDLED-PACKAGES.txt`, `licenses/`, `patches/` (the patches applied to FreeRDP) |
| Android .apk | `assets/share/licenses/` in the package: `transom/` (`COPYING`, `THIRD-PARTY-NOTICES.txt`, `RUST-CRATE-LICENSES.txt`) and a folder for each library |

`THIRD-PARTY-NOTICES.txt` covers the native libraries (GTK, FreeRDP, FFmpeg, …) that only
the Windows, macOS, AppImage and Android packages bundle; the other Linux packages use the
system's. It carries the written source offer and, except for Android, whose sources are all
pinned in this repository, points to `BUNDLED-PACKAGES.txt`, which the bundlers write at build time: every MSYS2 package (from pacman's local database), Homebrew
formula (from the Cellar keg each file resolves into) or Debian package (from dpkg's
database) the bundle took files from, with its exact version, licence (or, for Debian, its
copyright file) and source location. The licence files those packages ship go to
`licenses/`. A bundled DLL, program, dylib or shared library that no package owns fails the
build, since its source could not be named. The AppImage's FreeRDP is the one exception, as
Transom builds it: its entry names the upstream release tarball and its SHA-256, the patches
(shipped in `patches/`), the CMake options and compiler flags, and its licence and notice
files (in `licenses/freerdp/`); the build fails if the FreeRDP libraries it bundles aren't
that build's.

## Feature availability by platform

| Feature | Linux | macOS | Windows | Android |
|---|---|---|---|---|
| Remembered passwords | Secret Service / portal | Keychain | Credential Manager | encrypted with a Keystore key |
| Zero-copy H.264 (ADR 0006) | VA-API + Vulkan renderer | software decode | software decode | no; decoded by MediaCodec |
| Kerberos SSO, Remote Credential Guard | FreeRDP build with RDPEAR (Flatpak, AppImage) | Homebrew FreeRDP (no RDPEAR) | MSYS2 FreeRDP (no RDPEAR) | no |
| USB redirection | libusb (udev permission, `docs/usb.md`) | not yet: no device list (FreeRDP could; only devices without a kernel driver) | not yet: no device list (devices would need WinUSB) | no |
| Drives, printers, smart cards, serial ports | yes | yes | yes | no |
| Clipboard | text, HTML, images, files | the same | the same | no files |
| `rdp://` links, `.rdp` files | desktop file (`x-scheme-handler/rdp`) | Info.plist; links via an Apple Event handler (`transom-macos`) | installer registry entries | manifest (`OpenActivity`) |
| System shortcuts to the remote | in fullscreen | no | no | Android 17+ |
| Sessions with the window hidden | yes | yes | yes | yes, with a notification; the microphone stops |
| Several monitors for one session | yes | yes | yes | no |
| Screen readers | AT-SPI | through GTK | through GTK | no: GTK's Android backend has no accessibility |

Verified in the Windows 11 test VM (2026-11-22): `build-windows.ps1 -InnoSetup` builds
the installer (Inno Setup 6.7); a silent install with `/TASKS=rdpfiles` registers `rdp:`
and the `Transom.rdp` ProgID; an `rdp://` link opened through the shell and an `.rdp`
file opened through the ProgID both start a connection in the installed app; the
uninstaller removes every registration and leaves mstsc's `.rdp` default alone
(`tests/servers/windows/installer-*.ps1`).

Regenerate the raster icons after changing the SVG with `scripts/gen-icons.sh`.
