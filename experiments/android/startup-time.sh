#!/bin/bash
# Time from `am start` to a pixel turning Adwaita blue, which for Transom is its
# "Add Connection" button (1280,900 in device px on a 2560x1600 screen at scale 2).
# Polls `screencap`, so the resolution is about 0.1-0.3 s.
#   startup-time.sh SERIAL PACKAGE X Y cold|warm [RUNS]
# cold runs `pm clear` first: no fontconfig cache, and GTK copies its assets again.
E="adb -s $1"; P=$2; X=$3; Y=$4; mode=$5; runs=${6:-5}
for i in $(seq "$runs"); do
	$E shell am force-stop "$P"
	[ "$mode" = cold ] && $E shell pm clear "$P" >/dev/null
	sleep 2
	t0=$(date +%s.%N)
	$E shell am start -n "$P/org.gtk.android.ToplevelActivity" >/dev/null
	while :; do
		px=$($E exec-out screencap | python3 -I -c "
import sys; d=sys.stdin.buffer.read(); w=int.from_bytes(d[0:4],'little'); o=16+($Y*w+$X)*4; print(*d[o:o+3])")
		set -- $px
		if [ "$1" -lt 90 ] && [ "$2" -gt 100 ] && [ "$3" -gt 200 ]; then break; fi
		[ "$(echo "$(date +%s.%N) - $t0 > 60" | bc)" = 1 ] && { echo timeout; break; }
	done
	echo "$(echo "$(date +%s.%N) - $t0" | bc | cut -c1-5)"
done
