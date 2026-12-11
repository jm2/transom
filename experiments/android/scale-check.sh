#!/bin/bash
# Run transom-probe at several display densities and check, from a screenshot, that
# its synthetic framebuffer reaches the screen 1:1 (check-pattern.py).
#   scale-check.sh SERIAL DENSITY...      e.g. scale-check.sh emulator-5554 160 240 280 320
# Restores the device's density afterwards.
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
serial=$1; shift
E="adb -s $serial"
P=io.github.jm2.transom.explore.probe
out="${ANDROID_EXPLORE:?}/scale-check"
mkdir -p "$out"
for d in "$@"; do
	$E shell wm density "$d"
	$E shell am force-stop $P
	$E logcat -c
	$E shell am start -n $P/org.gtk.android.ToplevelActivity >/dev/null
	timeout 60 bash -c "until $E logcat -d | grep -q 'view: first frame'; do sleep 0.5; done"
	sleep 4 # let the resize to the final layout land
	$E exec-out screencap -p > "$out/density-$d.png"
	echo "== density $d ($(echo "scale=4; $d/160" | bc))"
	$E logcat -d | grep -E 'probe: (surface |engine: (connect|layout))' | sed 's/.*probe: /  /' | tail -4
	python3 -I "$here/check-pattern.py" "$out/density-$d.png" | sed 's/^/  /' || true
done
$E shell wm density reset
