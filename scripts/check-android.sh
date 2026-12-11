#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Check that a built package runs: install it on a running emulator or device (replacing
# an installed copy), open an rdp:// link, and see that Transom shows its window and is
# still there some seconds later. A library that doesn't load, a permission that is
# missing or a crash in GTK's start ends it before that.
#
#   scripts/check-android.sh dist/transom-android-x86_64.apk
#
# adb picks the device, or ANDROID_SERIAL names it.
set -euo pipefail

apk=${1:?usage: scripts/check-android.sh APK}
app=io.github.jm2.transom
fail() {
    adb logcat -d | grep -E "$app|AndroidRuntime|DEBUG|Transom|Gtk|Gdk|Toplevel" | tail -80 >&2 || true
    echo "check-android: $*" >&2
    exit 1
}
# GTK's window is in front, and nothing of Transom's has crashed.
shown() { grep -q "ResumedActivity: .*$app/org.gtk" <<< "$(adb shell dumpsys activity activities)"; }
crashed() { grep -q "$app" <<< "$(adb logcat -d -b crash)"; }
# GTK made a second window for the link, and left the first one empty.
empty() { grep -q "did not spawn a new window" <<< "$(adb logcat -d)"; }

adb install -r "$apk"
adb shell am force-stop "$app"
adb logcat -b all -c
adb shell "am start -W -a android.intent.action.VIEW -d 'rdp://full%20address=s:192.0.2.1' $app"
for _ in {1..60}; do
    crashed && fail "Transom crashed"
    shown && break
    sleep 1
done
shown || fail "Transom shows no window"
sleep 10
crashed && fail "Transom crashed"
shown || fail "Transom's window is gone"
empty && fail "a window of Transom's is empty"
[[ $(adb shell dumpsys activity activities | grep -o "ActivityRecord{[0-9a-f]* u[0-9]* $app/org.gtk" | sort -u | wc -l) == 1 ]] ||
    fail "Transom has more than one window"
echo "check-android: Transom runs on Android $(adb shell getprop ro.build.version.release)"
