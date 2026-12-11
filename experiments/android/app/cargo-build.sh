#!/bin/bash
# Called by meson (see meson.build): build a Rust *binary* crate for Android as a
# shared object that exports `main`, for GTK's Android runtime to dlopen.
#
#   cargo-build.sh TRIPLE MANIFEST PACKAGE BIN MESON_BUILD_ROOT NATIVE_PREFIX OUTPUT
#
# The binary is linked with -shared: clang then drops -pie and links crtbegin_so.o,
# and the `main` that rustc generates for every binary (it runs Rust's start-up and
# then the crate's own fn main) is exported like any other default-visibility
# symbol. So an unmodified GTK application binary becomes the APK's app library.
#
# android-startup.c is linked in: a constructor that sends stdout and stderr to
# logcat (tag "rust-stdio") and sets HOME and XDG_CACHE_HOME, which GTK's runtime
# leaves unset (fontconfig then can't keep a cache and rescans every launch).
set -euo pipefail
triple=$1 manifest=$2 package=$3 bin=$4 build_root=$5 native_prefix=$6 output=$7
here="$(cd "$(dirname "$0")" && pwd)"
: "${ANDROID_NDK_HOME:?}" "${ANDROID_EXPLORE:?}"
api=31
tc="$ANDROID_NDK_HOME/toolchains/llvm/prebuilt/linux-x86_64"
cc="$tc/bin/${triple}${api}-clang"
abi=$(case $triple in aarch64-*) echo arm64-v8a ;; x86_64-*) echo x86_64 ;; esac)
TRIPLE_ENV=$(echo "$triple" | tr 'a-z-' 'A-Z_')
triple_env=$(echo "$triple" | tr '-' '_')

obj="$build_root/android-startup.o"
"$cc" -c -O2 -fPIC -Wall -o "$obj" "$here/android-startup.c"

export "CARGO_TARGET_${TRIPLE_ENV}_LINKER=$cc"
export "CC_${triple_env}=$cc" "AR_${triple_env}=$tc/bin/llvm-ar"
export PKG_CONFIG_ALLOW_CROSS=1
pc="$build_root/meson-uninstalled"
if [ -n "$native_prefix" ]; then
	pc="$pc:$native_prefix/$abi/lib/pkgconfig"
	# libclang loaded by bindgen doesn't find its built-in headers (stddef.h) by itself.
	resource_dir=$(echo "$tc"/lib/clang/*)
	export "BINDGEN_EXTRA_CLANG_ARGS_${triple_env}=--sysroot=$tc/sysroot --target=${triple}${api} -resource-dir $resource_dir -I$native_prefix/$abi/include"
fi
export PKG_CONFIG_LIBDIR="$pc" PKG_CONFIG_PATH=
# bindgen (transom-view-freerdp): the NDK's own libclang, whose headers match its clang.
export LIBCLANG_PATH="$tc/lib"
export CARGO_TARGET_DIR="$ANDROID_EXPLORE/cargo-target"
export "CARGO_TARGET_${TRIPLE_ENV}_RUSTFLAGS=-C link-arg=-shared -C link-arg=-Wl,-soname,$(basename "$output") -C link-arg=$obj -C link-arg=-llog"

cargo build --release --locked --manifest-path "$manifest" --target "$triple" \
	-p "$package" --bin "$bin"
cp "$CARGO_TARGET_DIR/$triple/release/$bin" "$output"
