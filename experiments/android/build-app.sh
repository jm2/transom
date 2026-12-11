#!/bin/bash
# Build one experimental app (experiments/android/apps/<app>.xml) into an APK with
# Pixiewood. Run inside the container (run-in-container.sh). The work tree is
# $ANDROID_EXPLORE/work/<app>; Pixiewood is prepared there once, then generate and
# build run every time. FRESH=1 starts the work tree over.
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
repo="$(cd "$here/../.." && pwd)"
source "$here/env.sh"
app=$1
work="$ANDROID_EXPLORE/work/$app"
[ "${FRESH:-0}" = 1 ] && rm -rf "$work"
mkdir -p "$work/src"
cp "$here"/app/{meson.build,meson.options,anchor.c,cargo-build.sh,android-startup.c} "$work/src/"
cp "$here/apps/$app.metainfo.xml" "$work/src/"
cp "$repo/data/icons/hicolor/scalable/apps/io.github.jm2.Transom.svg" "$work/src/icon.svg"
sed -e "s|@RUST_MANIFEST@|$here/rust/Cargo.toml|" \
	-e "s|@NATIVE_PREFIX@|$ANDROID_EXPLORE/native|" \
	-e "s|@REPO_MANIFEST@|$repo/Cargo.toml|" \
	"$here/apps/$app.xml" > "$work/src/$app.xml"
if [ ! -d "$ANDROID_EXPLORE/mini-studio" ]; then
	git clone -q --depth 1 https://github.com/sp1ritCS/mini-studio.git "$ANDROID_EXPLORE/mini-studio"
fi
cd "$work/src"
if [ ! -f .pixiewood/pixiewood.ini ]; then
	"$PIXIEWOOD" prepare -s "$ANDROID_HOME" -a "$ANDROID_EXPLORE/mini-studio" "$app.xml"
fi
"$PIXIEWOOD" generate
# GTK main leaks every uploaded texture since 5873a71c63. Once upstream fixes it the patch
# stops applying and is skipped. GTK_LEAK_FIX=0 leaves an unpatched tree alone.
fix="$here/patches/gtk-upload-image-leak.patch"
if [ "${GTK_LEAK_FIX:-1}" = 1 ] && git -C subprojects/gtk apply --check "$fix" 2>/dev/null; then
	git -C subprojects/gtk apply "$fix"
	echo "applied $(basename "$fix")"
fi
# Pixiewood derives only INTERNET from the metainfo (<requires><internet>); other
# permissions have no mapping. EXTRA_PERMISSIONS="RECORD_AUDIO ..." adds them to the
# generated manifest between generate and build.
for perm in ${EXTRA_PERMISSIONS:-}; do
	m=.pixiewood/android/app/src/main/AndroidManifest.xml
	grep -q "android.permission.$perm\"" "$m" ||
		sed -i "0,/<uses-permission /s||<uses-permission android:name=\"android.permission.$perm\"/>\n  <uses-permission |" "$m"
done
"$PIXIEWOOD" build
ls -l .pixiewood/android/app/build/outputs/apk/debug/
