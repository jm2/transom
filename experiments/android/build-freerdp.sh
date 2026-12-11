#!/bin/bash
# Cross-compile OpenSSL and FreeRDP 3 for Android into $ANDROID_EXPLORE/native/<abi>
# (shared libraries with unversioned names: an APK carries only lib*.so files).
# Run inside the container:  build-freerdp.sh [arm64-v8a] [x86_64]
#
# FreeRDP is the release Transom ships (the Flatpak manifest's tarball and checksum)
# with the Flatpak's options, less what Android lacks: CUPS, PC/SC (FreeRDP turns it
# off on Android anyway), PulseAudio (OpenSL ES/AAudio instead), FFmpeg (FreeRDP's
# MediaCodec H.264 decoder instead, which upstream calls experimental), Kerberos
# (and with it RDPEAR), and USB redirection (libusb). WinPR's own Unicode conversion
# replaces its Android one, which calls Java through a JavaVM pointer that only
# JNI_OnLoad sets: GTK's runtime loads the app library with dlopen (GModule), so
# JNI_OnLoad never runs for its dependencies and the first conversion aborts.
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
repo="$(cd "$here/../.." && pwd)"
source "$here/env.sh"
api=31
tc="$ANDROID_NDK_HOME/toolchains/llvm/prebuilt/linux-x86_64"
src="$ANDROID_EXPLORE/src"
mkdir -p "$src"

OPENSSL_VERSION=4.1.1
OPENSSL_SHA256=cb6a1080edd2f71fd0cf785d57df479fe67998aa166151f407cb50e50db8fc62
manifest="$repo/build-aux/flatpak/io.github.jm2.Transom.yml"
FREERDP_URL=$(awk '/^  - name: freerdp$/{f=1} f && /url:/{print $2; exit}' "$manifest")
FREERDP_SHA256=$(awk '/^  - name: freerdp$/{f=1} f && /sha256:/{print $2; exit}' "$manifest")
FREERDP_VERSION=$(basename "$FREERDP_URL" .tar.gz | sed 's/^freerdp-//')

fetch() { # url sha256 file
	[ -f "$src/$3" ] || curl -sSfL -o "$src/$3" "$1"
	echo "$2  $src/$3" | sha256sum -c --quiet
}
fetch "https://github.com/openssl/openssl/releases/download/openssl-$OPENSSL_VERSION/openssl-$OPENSSL_VERSION.tar.gz" \
	"$OPENSSL_SHA256" "openssl-$OPENSSL_VERSION.tar.gz"
fetch "$FREERDP_URL" "$FREERDP_SHA256" "freerdp-$FREERDP_VERSION.tar.gz"

for abi in "${@:-arm64-v8a x86_64}"; do
	for abi in $abi; do
	case $abi in
		arm64-v8a) ossl_target=android-arm64 ;;
		x86_64) ossl_target=android-x86_64 ;;
		*) echo "unknown ABI $abi" >&2; exit 1 ;;
	esac
	prefix="$ANDROID_EXPLORE/native/$abi"
	build="$ANDROID_EXPLORE/build-native/$abi"
	rm -rf "$build" && mkdir -p "$build" "$prefix"

	echo "==> OpenSSL $OPENSSL_VERSION for $abi"
	tar xzf "$src/openssl-$OPENSSL_VERSION.tar.gz" -C "$build"
	(
		cd "$build/openssl-$OPENSSL_VERSION"
		export ANDROID_NDK_ROOT="$ANDROID_NDK_HOME" PATH="$tc/bin:$PATH"
		# no-module: the legacy provider (MD4 for NTLM, RC4) is built into libcrypto.
		# As a module it would need a file path to dlopen, and the APK's libraries
		# are mapped straight from the APK, not extracted.
		./Configure "$ossl_target" -D__ANDROID_API__=$api shared no-module no-tests no-docs \
			--prefix="$prefix" --libdir=lib --openssldir=/system/etc/security >/dev/null
		make -j"$(nproc)" build_libs >/dev/null
		make install_dev >/dev/null
	)

	echo "==> FreeRDP $FREERDP_VERSION for $abi"
	tar xzf "$src/freerdp-$FREERDP_VERSION.tar.gz" -C "$build"
	cmake -S "$build/freerdp-$FREERDP_VERSION" -B "$build/freerdp-build" -G Ninja \
		-DCMAKE_TOOLCHAIN_FILE="$ANDROID_NDK_HOME/build/cmake/android.toolchain.cmake" \
		-DANDROID_ABI="$abi" -DANDROID_PLATFORM=android-$api \
		-DCMAKE_BUILD_TYPE=Release \
		-DCMAKE_INSTALL_PREFIX="$prefix" -DCMAKE_INSTALL_LIBDIR=lib \
		-DCMAKE_FIND_ROOT_PATH="$prefix" -DOPENSSL_ROOT_DIR="$prefix" \
		-DWITH_LIBRARY_VERSIONING=ON -DWITH_LIBRARY_SOVERSIONING=OFF \
		-DWITH_ABSOLUTE_PLUGIN_LOAD_PATHS=OFF -DWITH_JSON_DISABLED=ON -DWITH_UNICODE_BUILTIN=ON \
		-DBUILD_TESTING=OFF -DWITH_SAMPLE=OFF -DWITH_MANPAGES=OFF \
		-DWITH_CLIENT=ON -DWITH_CLIENT_COMMON=ON -DWITH_CLIENT_SDL=OFF \
		-DWITH_X11=OFF -DWITH_WAYLAND=OFF -DWITH_SERVER=OFF -DWITH_SHADOW=OFF \
		-DWITH_PROXY=OFF -DWITH_PLATFORM_SERVER=OFF -DWITH_WINPR_TOOLS=OFF \
		-DWITH_CUPS=OFF -DWITH_PCSC=OFF -DWITH_SMARTCARD_EMULATE=OFF -DWITH_FUSE=OFF \
		-DWITH_FFMPEG=OFF -DWITH_SWSCALE=OFF -DWITH_DSP_FFMPEG=OFF -DWITH_VIDEO_FFMPEG=OFF \
		-DWITH_MEDIACODEC=ON -DWITH_OPENSLES=ON \
		-DWITH_GFX_AV1=OFF -DWITH_GFX_AV2=OFF -DWITH_GFX_AZURE=OFF -DWITH_OPENH264=OFF \
		-DWITH_PULSE=OFF -DWITH_ALSA=OFF -DWITH_OSS=OFF -DWITH_FDK_AAC=OFF -DWITH_LAME=OFF \
		-DWITH_FAAD2=OFF -DWITH_FAAC=OFF -DWITH_SOXR=OFF -DWITH_GSM=OFF \
		-DWITH_URIPARSER=OFF -DWITH_CAIRO=OFF -DWITH_AAD=OFF -DWITH_SSO_MIB=OFF \
		-DWITH_KRB5=OFF -DCHANNEL_RDPEAR=OFF -DCHANNEL_URBDRC=OFF \
		-DCHANNEL_RDPECAM_CLIENT=OFF > "$build/cmake.log"
	cmake --build "$build/freerdp-build" -j"$(nproc)" > "$build/build.log"
	cmake --install "$build/freerdp-build" > /dev/null
	grep -E 'FreeRDP .*Version|WITH_MEDIACODEC|OPENSLES|AAUDIO|OpenSSL' "$build/cmake.log" | head -12 || true
	ls "$prefix/lib"/*.so
	done
done
