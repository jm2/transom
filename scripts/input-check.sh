#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# End-to-end input test: the inputtest example sends a fixed keyboard/mouse script
# through the FreeRDP engine to a test server; a probe inside the remote session logs
# what arrived; this script compares the two. Then the same through the widget (GTK
# keycodes -> TransomView keymap -> RDP), and shortcut keys through the app with two
# tabs open (grd only).
#
#   scripts/input-check.sh                 # grd (scripts/test-servers.sh up)
#   TARGET=win11 scripts/input-check.sh    # or server (scripts/winvm.sh)
#   ENGINE=ironrdp scripts/input-check.sh  # the IronRDP engine (#20; grd, no app pass)
set -euo pipefail
cd "$(dirname "$0")/.."
source scripts/lib/target.sh
ENGINE=${ENGINE:-freerdp}
if [[ $T_KIND == windows ]]; then
    source tests/servers/windows/input-check.sh
    exit
fi
cargo build -q -p transom-view-freerdp --example inputtest
fp=$(podman logs transom-grd 2>&1 | sed -n 's/^TLS fingerprint: //p' | tail -1)
podman exec transom-grd rm -f /tmp/input-probe.log
target/debug/examples/inputtest localhost:13389 transom \
    --password-file "$STATE/grd.pw" --trust "$fp" --wait-ms 6000 --engine "$ENGINE" &
client=$!
sleep 2.5
# Start the probe inside the remote session (same Wayland display and session bus
# as gnome-shell).
podman exec -d transom-grd bash -c '
    pid=$(pgrep -f "gnome-shell --headless" | head -1)
    export $(tr "\0" "\n" < /proc/$pid/environ | grep -E "^(DBUS_SESSION_BUS_ADDRESS|XDG_RUNTIME_DIR|WAYLAND_DISPLAY)=")
    export WAYLAND_DISPLAY=${WAYLAND_DISPLAY:-wayland-0} GDK_BACKEND=wayland
    exec input-probe /tmp/input-probe.log'
wait "$client"
sleep 0.5
podman exec transom-grd pkill -f input-probe || true
podman exec transom-grd cat /tmp/input-probe.log > "$STATE/input-probe.log" || true
python3 -I tests/servers/grd-headless/probe/check-input.py "$STATE/input-probe.log" || exit 1

# --- Second pass: through the widget. Keys are injected into a headless mutter as
# evdev codes, go through GTK and the TransomView scancode table, then RDP.
echo "--- widget path (GTK keycodes -> TransomView keymap -> RDP)"
cargo build -q -p transom-view --example transom-view-demo
podman exec transom-grd rm -f /tmp/input-probe.log
podman run --rm --network host --userns=keep-id \
    -e SCALE=1 -e MONITOR=1600x1000 -e BIN=/demo/examples/transom-view-demo \
    -e INJECT=/inject-keys.py -e INJECT_AFTER=8 \
    -v "$PWD/target/debug:/demo:ro,Z" \
    -v "$PWD/tests/servers/view-check/inner.sh:/inner.sh:ro,Z" \
    -v "$PWD/tests/servers/view-check/inject-keys.py:/inject-keys.py:ro,Z" \
    -v "$STATE:/state:Z" \
    --entrypoint /inner.sh transom-test-grd \
    localhost:13389 transom --password-file /state/grd.pw --trust "$fp" \
    --size 1200x800 --quit-after-ms 12000 --engine "$ENGINE" >"$STATE/widget-input.log" 2>&1 &
demo=$!
sleep 5
podman exec -d transom-grd bash -c '
    pid=$(pgrep -f "gnome-shell --headless" | head -1)
    export $(tr "\0" "\n" < /proc/$pid/environ | grep -E "^(DBUS_SESSION_BUS_ADDRESS|XDG_RUNTIME_DIR|WAYLAND_DISPLAY)=")
    export WAYLAND_DISPLAY=${WAYLAND_DISPLAY:-wayland-0} GDK_BACKEND=wayland
    exec input-probe /tmp/input-probe.log'
wait "$demo" || true
podman exec transom-grd pkill -f input-probe || true
podman exec transom-grd cat /tmp/input-probe.log > "$STATE/input-probe-widget.log" || true
grep -q "injected" "$STATE/widget-input.log" || { echo "injection failed:"; tail -20 "$STATE/widget-input.log"; exit 1; }
python3 -I tests/servers/grd-headless/probe/check-input.py --widget "$STATE/input-probe-widget.log"

if [[ $ENGINE != freerdp ]]; then
    echo "--- app path skipped: the app can't choose the $ENGINE engine yet"
    exit 0
fi
# --- Third pass: through the app, with two tabs open. Keys the app or its widgets have
# shortcuts for (tab switching, F10) must still reach the focused session.
echo "--- app path (shortcut keys with two tabs open)"
cargo build -q -p transom
cfg="$STATE/app-config-input"
rm -rf "$cfg"; mkdir -p "$cfg/transom"
printf '[hosts]\n"localhost:13389" = "%s"\n' "$fp" > "$cfg/transom/known-hosts.toml"
podman exec transom-grd rm -f /tmp/input-probe.log
# The second link (nothing listens on port 1) is confirmed by the debug action and its
# tab fails at once; the first is confirmed by the injected Alt+O and gets the password.
podman run --rm --network host --userns=keep-id \
    -e SCALE=1 -e MONITOR=1600x1000 -e BIN=/demo/transom \
    -e INJECT=/inject-app-keys.py -e INJECT_AFTER=6 \
    -e TRANSOM_DEBUG_ACTIONS=win.confirm-connection@4 \
    -e TRANSOM_DEBUG_SCREENSHOT=/state/app-input.png:24 \
    -e XDG_CONFIG_HOME=/state/app-config-input -e XDG_CACHE_HOME=/tmp/cache \
    -v "$PWD/target/debug:/demo:ro,Z" \
    -v "$PWD/tests/servers/view-check/inner.sh:/inner.sh:ro,Z" \
    -v "$PWD/tests/servers/view-check/inject-app-keys.py:/inject-app-keys.py:ro,Z" \
    -v "$STATE:/state:Z" \
    --entrypoint /inner.sh transom-test-grd \
    --password-file /state/grd.pw rdp://transom@localhost:13389 rdp://localhost:1 \
    >"$STATE/app-input.log" 2>&1 &
app=$!
sleep 12
podman exec -d transom-grd bash -c '
    pid=$(pgrep -f "gnome-shell --headless" | head -1)
    export $(tr "\0" "\n" < /proc/$pid/environ | grep -E "^(DBUS_SESSION_BUS_ADDRESS|XDG_RUNTIME_DIR|WAYLAND_DISPLAY)=")
    export WAYLAND_DISPLAY=${WAYLAND_DISPLAY:-wayland-0} GDK_BACKEND=wayland
    exec input-probe /tmp/input-probe.log'
wait "$app" || true
podman exec transom-grd pkill -f input-probe || true
podman exec transom-grd cat /tmp/input-probe.log > "$STATE/input-probe-app.log" || true
grep -q "injected" "$STATE/app-input.log" || { echo "injection failed:"; tail -20 "$STATE/app-input.log"; exit 1; }
python3 -I tests/servers/grd-headless/probe/check-input.py --app "$STATE/input-probe-app.log"
