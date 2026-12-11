#!/bin/bash
# Create (once) and start the headless emulator used for the exploration: Android 16
# (API 36) google_apis x86_64, 2560x1600 at 320 dpi (scale 2), 8 cores, 6 GB, a
# hardware keyboard. Runs on the host (needs /dev/kvm), not in the container.
#   ANDROID_EXPLORE=/var/tmp/android-explore.XXXX experiments/android/emulator.sh [PORT]
# Prints the adb serial (emulator-PORT) once it has booted. Stop it with
#   adb -s emulator-PORT emu kill
set -euo pipefail
source "$(dirname "$0")/env.sh"
port=${1:-5554}
export ANDROID_AVD_HOME="$ANDROID_EXPLORE/avd"
avd=gtk36
if [ ! -f "$ANDROID_AVD_HOME/$avd.ini" ]; then
	mkdir -p "$ANDROID_AVD_HOME/$avd.avd"
	printf 'avd.ini.encoding=UTF-8\npath=%s\ntarget=android-36\n' \
		"$ANDROID_AVD_HOME/$avd.avd" > "$ANDROID_AVD_HOME/$avd.ini"
	cat > "$ANDROID_AVD_HOME/$avd.avd/config.ini" <<-EOF
	abi.type=x86_64
	disk.dataPartition.size=16G
	hw.cpu.arch=x86_64
	hw.cpu.ncore=8
	hw.gpu.enabled=yes
	hw.gpu.mode=host
	hw.keyboard=yes
	hw.lcd.density=320
	hw.lcd.height=1600
	hw.lcd.width=2560
	hw.ramSize=6144
	image.sysdir.1=system-images/android-36/google_apis/x86_64/
	tag.id=google_apis
	EOF
fi
# -gpu host fails without a display ("Could not start renderer"); swangle_indirect
# (SwiftShader behind ANGLE) works headless. GTK then falls back to Cairo, because
# that EGL lacks EGL_KHR_surfaceless_context.
log="$ANDROID_EXPLORE/emulator-$port.log"
setsid "$ANDROID_HOME/emulator/emulator" -avd "$avd" -port "$port" -no-window -no-audio \
	-no-boot-anim -no-snapshot -gpu swangle_indirect > "$log" 2>&1 < /dev/null &
serial="emulator-$port"
adb -s "$serial" wait-for-device
until [ "$(adb -s "$serial" shell getprop sys.boot_completed 2>/dev/null | tr -d '\r')" = 1 ]; do
	sleep 2
done
echo "$serial"
