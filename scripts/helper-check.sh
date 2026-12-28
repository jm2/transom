#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# The engine in a helper process (ADR 0009) against the xrdp test server, next to the
# engine in-process: the first settled frame must be the same, pixel for pixel. Then,
# for both, CPU while idle and while dragging the terminal around (Alt+drag; it ends
# where it started), and key-to-frame latency typing into it (a letter, then
# Backspace). The comparison renders nothing: its UI-side CPU is the transport only.
#   scripts/helper-check.sh [--idle-s N] [--move-s N] [--keys N]
# Needs scripts/test-servers.sh up. Another xrdp: XRDP_PORT, XRDP_FP, XRDP_PW.
set -euo pipefail
cd "$(dirname "$0")/.."
source scripts/lib/state.sh
port=${XRDP_PORT:-13390}
pw=${XRDP_PW:-$STATE/xrdp.pw}
[[ -f $pw ]] || { echo "run scripts/test-servers.sh up first" >&2; exit 2; }
fp=${XRDP_FP:-$(podman logs transom-xrdp 2>&1 | sed -n 's/^TLS fingerprint: //p' | tail -1)}
# compare finds the helper next to its own folder, so build it first; cargo run then
# starts compare from wherever the target folder is (CARGO_TARGET_DIR, build.target-dir).
cargo build -q --release -p transom-engine --bin transom-engine
RUST_LOG=${RUST_LOG:-warn} WLOG_LEVEL=${WLOG_LEVEL:-FATAL} \
    cargo run -q --release -p transom-engine --example compare -- \
    "localhost:$port" rdp --password-file "$pw" --trust "$fp" --security tls "$@"
