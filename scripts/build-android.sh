#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Transom — Android package helper. `scripts/build-android.sh --help` explains it.
set -euo pipefail
cd "$(dirname "$0")/.."
. scripts/lib/build.sh

NDK=30.0.16248370 BUILD_TOOLS=36.0.0 PLATFORM=android-36 MIN_SDK=31
OPENSSL_URL=https://github.com/openssl/openssl/releases/download/openssl-4.1.1/openssl-4.1.1.tar.gz
OPENSSL_SHA256=cb6a1080edd2f71fd0cf785d57df479fe67998aa166151f407cb50e50db8fc62
ICONS_URL=https://download.gnome.org/sources/adwaita-icon-theme/51/adwaita-icon-theme-51.0.tar.xz
ICONS_SHA256=ba561cf3c96305a47179fa5605856ad695c9238ea07f7093aebd9ba80c4e323b

usage() {
    cat <<EOF
Transom — Android package helper, on x86_64 Linux.

Usage:
  scripts/build-android.sh [aarch64] [x86_64] [--clippy]

Writes dist/transom-android.apk, for Android 12 and later: phones, tablets,
Chromebooks and Googlebooks. It has Transom for each architecture named, or for both:
aarch64 (arm64), and x86_64 for Intel and AMD Chromebooks and the emulator. Android
installs the device's own. For each, it builds in target/android/ARCH/:
  - GTK, libadwaita and what they need, with Meson (build-aux/android/);
  - OpenSSL, and the FreeRDP release the Flatpak manifest names;
  - Transom, with Cargo's locked dependency graph;
and packages them with the Android SDK's own tools. The libraries are kept until
something they are built from changes. Every source is pinned by its SHA-256 or commit.

--clippy also runs Clippy, which scripts/verify.sh can't do for the Android-only code.

The package is signed with a key made for the purpose in target/android/. The release
workflow signs it again with the project's key. Android only updates an installed app
from a package with the same key.

ANDROID_HOME names the Android SDK. To install what is needed there:
  yes | sdkmanager --licenses
  scripts/build-android.sh --sdk-packages | xargs -d '\\n' sdkmanager --install

The helper installs nothing: a missing tool stops it before any build work.
EOF
}

arches=() clippy=
for a in "$@"; do
    case $a in
        aarch64 | x86_64) [[ " ${arches[*]} " == *" $a "* ]] || arches+=("$a") ;;
        --clippy) clippy=1 ;;
        -h | --help) usage; exit 0 ;;
        --sdk-packages) printf '%s\n' "platforms;$PLATFORM" "build-tools;$BUILD_TOOLS" "ndk;$NDK"; exit 0 ;;
        *) usage >&2; exit 2 ;;
    esac
done
((${#arches[@]})) || arches=(aarch64 x86_64)
sdk=${ANDROID_HOME:-/nonexistent}
ndk=$sdk/ndk/$NDK
toolchain=$ndk/toolchains/llvm/prebuilt/linux-x86_64
tools=$sdk/build-tools/$BUILD_TOOLS
android_jar=$sdk/platforms/$PLATFORM/android.jar

for a in "${arches[@]}"; do
    check_rust "$a-linux-android"
done
for path in "$toolchain" "$tools" "$android_jar"; do
    [[ -e $path ]] || problem "$path (is ANDROID_HOME set?)"
done
check_cmd meson "Meson 1.9 or newer: pip install meson"
check_cmd ninja ninja-build
check_cmd cmake cmake
check_cmd glib-compile-schemas "GLib's tools (libglib2.0-bin, glib2-devel)"
check_cmd glib-compile-resources "GLib's tools (libglib2.0-dev-bin, glib2-devel)"
check_cmd pkg-config "pkg-config (pkgconf)"
for c in curl git gperf patch perl make tar xz zip; do check_cmd "$c" "$c"; done
check_cmd javac "a Java development kit, 17 or newer"
report_problems "scripts/build-android.sh --help lists the Android SDK's parts."

aux=$PWD/build-aux/android
manifest=build-aux/flatpak/io.github.jm2.Transom.yml
work=$PWD/target/android
downloads=$work/downloads

# for_arch ARCH: point what follows at ARCH's build, in target/android/ARCH/.
for_arch() {
    arch=$1 triple=$1-linux-android out=$work/$1
    case $arch in
        aarch64) abi=arm64-v8a openssl=android-arm64 simd=(-Dpixman:a64-neon=enabled) ;;
        x86_64) abi=x86_64 openssl=android-x86_64 simd=(-Dpixman:sse2=enabled -Dpixman:ssse3=enabled) ;;
    esac
    root=$out/root lib=$out/root/lib/$abi
}

# unpack URL SHA256 DIR: the release tarball, checked, into the new directory DIR.
unpack() {
    local file=$downloads/${1##*/}
    if [[ ! -f $file ]]; then
        curl -fsSL --retry 3 --proto '=https' -o "$file.part" "$1"
        echo "$2  $file.part" | sha256sum -c --quiet -
        mv "$file.part" "$file"
    fi
    echo "$2  $file" | sha256sum -c --quiet -
    mkdir "$3"
    tar -xf "$file" -C "$3" --strip-components=1 --no-same-owner
}

# quietly LOG COMMAND...: show the command's output only when it fails.
quietly() {
    local log=$out/$1.log
    shift
    "$@" > "$log" 2>&1 || { tail -40 "$log" >&2; echo "failed: $log" >&2; exit 1; }
}

# What the NDK's CMake toolchain adds, and plain clang doesn't.
hardening=(-fstack-protector-strong -D_FORTIFY_SOURCE=2)

# ---- the libraries ----
build_gtk() {
    info "GTK and libadwaita ($arch)"
    # Meson unpacks the sources beside the project file, so give it a copy.
    cp -r "$aux"/{meson.build,subprojects} "$out/src/"
    printf "[constants]\ntoolchain = '%s'\narch = '%s'\nabi = '%s'\napi = '%s'\nhardening = [%s]\n" \
        "$toolchain" "$arch" "$abi" "$MIN_SDK" "$(printf "'%s', " "${hardening[@]}")" > "$out/constants.cross"
    # GTK compiles its shaders with glslc, which the NDK has.
    local -x PATH=$ndk/shader-tools/linux-x86_64:$PATH MESON_PACKAGE_CACHE_DIR=$downloads
    # Given here, because a subproject's own defaults override meson.build's.
    quietly gtk-setup meson setup --cross-file "$out/constants.cross" \
        --cross-file "$aux/android.cross" "${simd[@]}" --buildtype=release -Db_ndebug=true \
        -Dglib:glib_debug=disabled -Dlibxml2:threads=enabled \
        -Dgdk-pixbuf:builtin_loaders=png -Dgdk-pixbuf:jpeg=disabled -Dgdk-pixbuf:gif=disabled \
        "$out/build/gtk" "$out/src"
    quietly gtk-build meson compile -C "$out/build/gtk"
    quietly gtk-install meson install -C "$out/build/gtk" --destdir "$root" --no-rebuild
    cp -r "$out"/src/subprojects/gtk-4*/gdk/android/glue/java "$root/java"
}

build_openssl() {
    info "OpenSSL ($arch)"
    unpack "$OPENSSL_URL" "$OPENSSL_SHA256" "$out/src/openssl"
    # no-module: the legacy provider (NTLM's MD4) goes into libcrypto, because OpenSSL
    # would look for modules in a folder of its build's, which an app doesn't have.
    (
        cd "$out/src/openssl"
        export ANDROID_NDK_ROOT=$ndk PATH=$toolchain/bin:$PATH
        quietly openssl-setup ./Configure "$openssl" "-D__ANDROID_API__=$MIN_SDK" "${hardening[@]}" \
            shared no-module no-tests no-docs no-apps --prefix=/ --libdir="lib/$abi" \
            --openssldir=/system/etc/security
        quietly openssl-build make -j"$(nproc)" build_libs
        quietly openssl-install make install_dev DESTDIR="$root"
    )
}

# FreeRDP: the Flatpak's release and options; its patch is for USB, which isn't built here.
read -r freerdp_url freerdp_sha256 < <(awk '/^  - name:/ { f = $3 == "freerdp" }
    f && /^        (url|sha256):/ { printf "%s ", $2 } END { print "" }' "$manifest")
mapfile -t freerdp_options < <(awk '/^  - name:/ { f = $3 == "freerdp" }
    f && /^      - -D/ { print $2 }' "$manifest")

build_freerdp() {
    info "FreeRDP ($arch)"
    local options=("${freerdp_options[@]}")
    # Then Android's own. Not there: CUPS, PC/SC, PulseAudio, FFmpeg, Kerberos and
    # libusb; for sound and H.264 Android has AAudio and MediaCodec. Unicode is
    # converted by WinPR itself, not by calling Java for each string.
    options+=(
        -DWITH_CUPS=OFF -DWITH_PCSC=OFF -DWITH_PULSE=OFF -DWITH_FFMPEG=OFF -DWITH_SWSCALE=OFF
        -DWITH_KRB5=OFF -DCHANNEL_RDPEAR=OFF -DCHANNEL_RDPEAR_CLIENT=OFF -DCHANNEL_URBDRC=OFF
        -DWITH_OPENSLES=OFF -DWITH_MEDIACODEC=ON -DWITH_UNICODE_BUILTIN=ON
        -DWITH_ABSOLUTE_PLUGIN_LOAD_PATHS=OFF -DWITH_JSON_DISABLED=ON
        -DWITH_LIBRARY_SOVERSIONING=OFF
        -DCMAKE_TOOLCHAIN_FILE="$ndk/build/cmake/android.toolchain.cmake"
        -DANDROID_ABI="$abi" -DANDROID_PLATFORM="android-$MIN_SDK"
        -DCMAKE_INSTALL_PREFIX=/usr -DCMAKE_INSTALL_LIBDIR="lib/$abi"
        -DOPENSSL_INCLUDE_DIR="$root/include"
        -DOPENSSL_SSL_LIBRARY="$lib/libssl.so" -DOPENSSL_CRYPTO_LIBRARY="$lib/libcrypto.so"
    )
    unpack "$freerdp_url" "$freerdp_sha256" "$out/src/freerdp"
    quietly freerdp-setup cmake -S "$out/src/freerdp" -B "$out/build/freerdp" -G Ninja "${options[@]}"
    quietly freerdp-build cmake --build "$out/build/freerdp"
    ln -s . "$root/usr" # CMake has no prefix "/"
    DESTDIR=$root quietly freerdp-install cmake --install "$out/build/freerdp"
}

# Each library's licence texts, which go into the package with it.
collect_licences() {
    local dir to
    for dir in "$out"/src/subprojects/*/ "$out"/src/{openssl,freerdp}/ "$root/icons/"; do
        to=$root/licenses/$(basename "$dir")
        [[ $dir == */packagefiles/ ]] && continue
        mkdir -p "$to"
        find -L "$dir" "$dir/docs/FTL.TXT" -maxdepth 1 -type f \( -iname 'copying*' -o -iname 'licen[cs]e*' \
            -o -iname 'copyright*' -o -iname 'notice*' -o -name FTL.TXT \) -exec cp -t "$to" {} + 2>/dev/null || true
        [[ -n $(ls "$to") ]] || { echo "no licence found in $dir" >&2; exit 1; }
    done
    # Code inside the libraries under a licence of its own.
    local src=$out/src
    (cd "$src" && cp --parents -t "$root/licenses" freerdp/winpr/libwinpr/sysinfo/cpufeatures/NOTICE)
    (cd "$src/subprojects" && cp --parents -t "$root/licenses" gtk-4*/gtk/{roaring,timsort}/COPYING \
        harfbuzz-*/src/ms-use/COPYING pcre2-*/deps/sljit/LICENSE)
    sed -n '1,/\*\//p' "$src/freerdp/winpr/libwinpr/sysinfo/cpufeatures/cpu-features.c" \
        > "$root/licenses/freerdp/winpr/libwinpr/sysinfo/cpufeatures/cpu-features.c"
}

mkdir -p "$downloads"
# Their inputs: this script up to here, FreeRDP's lines of the manifest, and the files it reads.
inputs=$({ sed '/^inputs=/q' scripts/build-android.sh; echo "$freerdp_url $freerdp_sha256 ${freerdp_options[*]}"
    find "$aux"/{android.cross,meson.build,subprojects} -type f -print0 | sort -z | xargs -0 cat; } | sha256sum)
build_libraries() {
    [[ $(cat "$root/inputs" 2>/dev/null) != "$inputs" ]] || return 0
    rm -rf "${out:?}"/{src,build,root}
    mkdir -p "$out"/{src,build}
    build_gtk
    build_openssl
    build_freerdp
    unpack "$ICONS_URL" "$ICONS_SHA256" "$root/icons"
    collect_licences
    echo "$inputs" > "$root/inputs"
}

# ---- Transom ----
# GTK's Android runtime opens libtransom.so and calls its main(). Cargo builds a program:
# linked with -shared it becomes that library, with the main() Rust gives every program.
# -u keeps the functions that only Java calls, and they and main() are all it exports.
build_transom() {
    info "Transom ($arch)"
    local env=${triple//-/_} clang=$toolchain/bin/$triple$MIN_SDK-clang flags f
    echo '{ global: main; Java_io_github_jm2_transom_*; local: *; };' > "$out/exports.map"
    flags="-Clink-arg=-shared -Clink-arg=-Wl,-soname,libtransom.so -Clink-arg=-Wl,--version-script=$out/exports.map"
    for f in init event; do
        flags+=" -Clink-arg=-Wl,-u,Java_io_github_jm2_transom_Platform_$f"
    done
    (
        # Either would replace the flags above.
        unset RUSTFLAGS CARGO_ENCODED_RUSTFLAGS
        export "CARGO_TARGET_${env^^}_LINKER=$clang" "CARGO_TARGET_${env^^}_RUSTFLAGS=$flags"
        export "CC_$env=$clang" "AR_$env=$toolchain/bin/llvm-ar"
        export PKG_CONFIG_ALLOW_CROSS=1 PKG_CONFIG_PATH='' PKG_CONFIG_LIBDIR="$lib/pkgconfig"
        export PKG_CONFIG_SYSROOT_DIR="$root"
        # bindgen: the NDK's own libclang, which doesn't find its headers by itself.
        export LIBCLANG_PATH="$toolchain/lib"
        export "BINDGEN_EXTRA_CLANG_ARGS_$env=--sysroot=$toolchain/sysroot --target=$triple$MIN_SDK -resource-dir $(echo "$toolchain"/lib/clang/*)"
        if [[ -n $clippy ]]; then
            # The allowed lint doesn't recognise what thread_local! expands to for Android.
            cargo clippy --release --locked -p transom -p transom-android --target "$triple" \
                --target-dir "$out/cargo" -- -D warnings -A clippy::missing_const_for_thread_local
        fi
        cargo build --release --locked -p transom --target "$triple" --target-dir "$out/cargo"
    )
}

# libtransom.so, the libraries it needs and those they need, not the others built with them.
package_libraries() {
    local strip=$toolchain/bin/llvm-strip to=$apk/lib/$abi needed=(libtransom.so) i so
    mkdir -p "$to"
    "$strip" --strip-unneeded -o "$to/libtransom.so" "$out/cargo/$triple/release/transom"
    for ((i = 0; i < ${#needed[@]}; i++)); do
        for so in $("$toolchain/bin/llvm-readelf" -d "$to/${needed[i]}" | sed -n 's/.*(NEEDED).*\[\(.*\)\]/\1/p'); do
            [[ -f $lib/$so && ! -f $to/$so ]] || continue
            "$strip" --strip-unneeded -o "$to/$so" "$lib/$so"
            needed+=("$so")
        done
    done
}

apk=$work/apk
rm -rf "${apk:?}"
for a in "${arches[@]}"; do
    for_arch "$a"
    build_libraries
    build_transom
    package_libraries
done

# ---- the package ----
info "The package"
share=$apk/assets/share
mkdir -p "$apk"/{classes,stubs,res/mipmap-xxxhdpi} "$share"/{glib-2.0/schemas,icons/Adwaita,licenses/transom}

# The same for every architecture; these are the last one's.
# GTK unpacks assets/etc and assets/share, where fontconfig, GLib and GTK then look.
cp -r "$root/etc" "$apk/assets/"
cp -r "$root"/share/{fontconfig,gtk-4.0,xml} "$share/"
glib-compile-schemas --targetdir "$share/glib-2.0/schemas" "$root/share/glib-2.0/schemas"
cp "$root/icons/index.theme" "$share/icons/Adwaita/"
for name in $(grep -rhoE '[a-z0-9-]+-symbolic' crates/transom{,-view}/src | sort -u); do
    (cd "$root/icons/Adwaita" && cp --parents symbolic/*/"$name.svg" "$share/icons/Adwaita/")
done
cp -r data/icons/hicolor "$share/icons/"
cp COPYING build-aux/packaging/{THIRD-PARTY-NOTICES,RUST-CRATE-LICENSES}.txt "$share/licenses/transom/"
cp -r "$root"/licenses/* "$share/licenses/"
# GTK unpacks the assets again when this fingerprint, 128 bytes, changes.
(cd "$apk/assets" && find . -type f -print0 | sort -z | xargs -0 sha512sum | sha512sum | head -c 128) > "$apk/afpr"
mv "$apk/afpr" "$apk/assets/"

version=$(sed -n '0,/^version = /s/^version = "\(.*\)"/\1/p' Cargo.toml)
IFS=.-+ read -r major minor patch _ <<< "$version"
# Android's version code is major*10000 + minor*100 + patch.
((minor < 100 && patch < 100)) || { echo "version $version: minor and patch must stay below 100" >&2; exit 1; }
cp -r "$aux"/res/* "$apk/res/"
cp data/icons/hicolor/512x512/apps/io.github.jm2.Transom.png "$apk/res/mipmap-xxxhdpi/ic_launcher_foreground.png"
"$tools/aapt2" compile --dir "$apk/res" -o "$apk/res.zip"
"$tools/aapt2" link -o "$apk/transom.apk" -I "$android_jar" --manifest "$aux/AndroidManifest.xml" \
    --java "$apk/stubs" --min-sdk-version "$MIN_SDK" --target-sdk-version "${PLATFORM#android-}" \
    --version-name "$version" --version-code $((major * 10000 + minor * 100 + patch)) \
    -A "$apk/assets" "$apk/res.zip"
# GTK's Java uses these annotations of AndroidX's, which do nothing when it runs.
for name in Keep NonNull Nullable UiThread; do
    echo "package androidx.annotation; public @interface $name {}" > "$apk/stubs/$name.java"
done
find "$apk/stubs" "$root/java" "$aux/java" -name '*.java' -print0 |
    xargs -0 javac -nowarn -Xlint:none --release 17 -cp "$android_jar" -d "$apk/classes"
find "$apk/classes" -name '*.class' -print0 |
    xargs -0 "$tools/d8" --release --min-api "$MIN_SDK" --lib "$android_jar" --output "$apk"
# Compressed, which makes the package less than half the size: Android unpacks the
# libraries for the device's architecture when it installs it.
(cd "$apk" && zip -q -X transom.apk classes.dex && zip -q -X -9 -r transom.apk lib)
"$tools/zipalign" -P 16 4 "$apk/transom.apk" "$apk/aligned.apk"

key=$work/debug.keystore
[[ -f $key ]] || quietly keytool keytool -genkeypair -keystore "$key" -storepass android -alias debug \
    -keyalg RSA -keysize 2048 -validity 10000 -dname "CN=Transom debug build"
mkdir -p dist
"$tools/apksigner" sign --ks "$key" --ks-pass pass:android --v1-signing-enabled false --v4-signing-enabled false \
    --out dist/transom-android.apk "$apk/aligned.apk"
ls -l dist/transom-android.apk
