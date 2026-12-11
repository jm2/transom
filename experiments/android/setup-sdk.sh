#!/bin/bash
# Install the Android SDK pieces, the NDK, a Rust toolchain with the Android targets,
# and Pixiewood into $ANDROID_EXPLORE. Safe to rerun. Run inside the container.
set -euo pipefail
source "$(dirname "$0")/env.sh"
mkdir -p "$ANDROID_EXPLORE/home" "$ANDROID_HOME"

if [ ! -x "$ANDROID_HOME/cmdline-tools/latest/bin/sdkmanager" ]; then
	tmp=$(mktemp -d -p "$ANDROID_EXPLORE")
	curl -sSfL -o "$tmp/clt.zip" https://dl.google.com/android/repository/commandlinetools-linux-17093898_latest.zip
	unzip -q "$tmp/clt.zip" -d "$tmp"
	mkdir -p "$ANDROID_HOME/cmdline-tools"
	mv "$tmp/cmdline-tools" "$ANDROID_HOME/cmdline-tools/latest"
	rm -rf "$tmp"
fi
# sdkmanager is deprecated in cmdline-tools 24 and --licenses is gone; the "android"
# CLI replaces it. --no-metrics turns off its usage reporting.
android --no-metrics --sdk="$ANDROID_HOME" sdk install "platform-tools" "platforms;android-36" \
	"build-tools;36.0.0" "ndk;$NDK_VERSION" "emulator" "system-images;android-36;google_apis;x86_64"

if [ ! -x "$CARGO_HOME/bin/rustup" ]; then
	rustup-init -y --no-modify-path --profile minimal --default-toolchain stable >/dev/null
fi
rustup target add aarch64-linux-android x86_64-linux-android >/dev/null

# The revision the exploration used; PIXIEWOOD_REV=master for the latest. Pixiewood's
# wraps follow the main branches of GLib, GTK, libadwaita, cairo and the rest, so
# those are whatever is current when `pixiewood prepare` runs.
PIXIEWOOD_REV=${PIXIEWOOD_REV:-afb1dd8c1b6194bdc3eb5d52175b97769249d46a}
if [ ! -d "$ANDROID_EXPLORE/pixiewood" ]; then
	git clone -q https://github.com/sp1ritCS/gtk-android-builder.git "$ANDROID_EXPLORE/pixiewood"
fi
git -C "$ANDROID_EXPLORE/pixiewood" fetch -q origin
git -C "$ANDROID_EXPLORE/pixiewood" checkout -q "$PIXIEWOOD_REV"
echo "NDK: $(grep Pkg.Revision "$ANDROID_NDK_HOME/source.properties")"
echo "Rust: $(rustc --version)"
echo "Pixiewood: $(git -C "$ANDROID_EXPLORE/pixiewood" log -1 --format='%h %ad' --date=short)"
