#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Server redirection check (#27): a fake server (tests/servers/redirector) redirects
# every connection back to itself, and the spike must follow MAX_REDIRECTIONS (5) of
# them and end the session at the next, rather than connect forever.
#   scripts/redirect-check.sh   (needs a C compiler, openssl and FreeRDP's server
#                                library: libfreerdp-server3 and its headers)
set -euo pipefail
cd "$(dirname "$0")/.."
source scripts/lib/state.sh
PORT=${PORT:-13489}
dir=$(mktemp -d "$STATE/redirect.XXXXXX")
trap 'kill "$server" 2>/dev/null || true; rm -rf "$dir"' EXIT
server=
cc -O1 -o "$dir/redirector" tests/servers/redirector/redirector.c \
    $(pkg-config --cflags --libs freerdp-server3 freerdp3 winpr3) 2>"$dir/cc.log" ||
    { cat "$dir/cc.log" >&2; exit 2; }
openssl req -x509 -newkey rsa:2048 -nodes -days 1 -subj /CN=transom-redirector \
    -keyout "$dir/key.pem" -out "$dir/cert.pem" 2>/dev/null
fp=$(openssl x509 -in "$dir/cert.pem" -noout -fingerprint -sha256 | sed 's/.*=//')
printf 'throwaway\n' > "$dir/pw"
cargo build -q -p transom-view-freerdp --example spike
"$dir/redirector" "$PORT" "$dir/cert.pem" "$dir/key.pem" 127.0.0.1 > "$dir/server.log" 2>&1 &
server=$!
for _ in $(seq 50); do grep -q '^listening' "$dir/server.log" && break; sleep 0.1; done
WLOG_LEVEL=FATAL timeout 120 target/debug/examples/spike "127.0.0.1:$PORT" redirected --password-file "$dir/pw" \
    --trust "$fp" --security tls --out "$dir/frame.png" 2>&1 |
    grep -E '^(redirecting|disconnected|timed out)' | tee "$STATE/redirect.out" || true
cp "$dir/server.log" "$STATE/redirect-server.log"
connections=$(grep -c '^connection' "$dir/server.log" || true)
echo "server saw $connections connections"
if grep -q '^disconnected: .*redirected the connection more than 5 times' "$STATE/redirect.out" &&
    [[ $(grep -c '^redirecting' "$STATE/redirect.out") == 5 && $connections == 6 ]]; then
    echo "REDIRECT OK"
else
    echo "REDIRECT FAILED"; exit 1
fi
