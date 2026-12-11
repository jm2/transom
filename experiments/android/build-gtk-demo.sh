#!/bin/bash
# Baseline: build GTK's own gtk4-demo APK with Pixiewood, the way GTK's CI does
# (build-aux/android/org.gtk.Demo4.xml), but as a debug build so the APK is signed
# with the debug key and installs directly. Run inside the container.
#   GTK_REV=<commit> to pin GTK; default is the tip of main at clone time.
set -euo pipefail
source "$(dirname "$0")/env.sh"
src="$ANDROID_EXPLORE/gtk-src"
if [ ! -d "$src" ]; then
	git clone -q https://gitlab.gnome.org/GNOME/gtk.git "$src"
fi
if [ -n "${GTK_REV:-}" ]; then
	git -C "$src" fetch -q --depth 1 origin "$GTK_REV" && git -C "$src" checkout -q "$GTK_REV"
fi
if [ ! -d "$ANDROID_EXPLORE/mini-studio" ]; then
	git clone -q --depth 1 https://github.com/sp1ritCS/mini-studio.git "$ANDROID_EXPLORE/mini-studio"
fi
cd "$src"
echo "GTK $(git log -1 --format='%H %ad' --date=short)"
"$PIXIEWOOD" prepare -s "$ANDROID_HOME" -a "$ANDROID_EXPLORE/mini-studio" build-aux/android/org.gtk.Demo4.xml
"$PIXIEWOOD" generate
"$PIXIEWOOD" build
ls -l .pixiewood/android/app/build/outputs/apk/debug/
