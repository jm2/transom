#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Channel probe (#27; the start of PLAN Phase 4b's capability reporting): connect with
# each kind of profile and record which channels FreeRDP loads and which the server
# opens. For each profile:
#   asks     the static channels the client asks the server for, each with the ID the
#            server gave it (0: not allocated; -: that attempt didn't get that far)
#   addins   the channel add-ins FreeRDP loaded, static and dynamic, with their
#            arguments (rdpsnd:sys:fake is the sound channel with no sound device)
#   devices  the devices rdpdr announces to the server, by type
#   drives   the folders FreeRDP shares: only the profile's (a volume is mounted at
#            /media/transom-probe in the container, which no profile shares; FreeRDP
#            would share it if asked for drives in its own way)
#   features the related settings FreeRDP connects with: sound played here
#            (playback), microphone (capture), network auto-detection, heartbeats,
#            multitransport and its UDP transport
#   opened   the dynamic channels the server opened
#   refused  dynamic channels the server asked for that the client doesn't have
#   session  whether the remote's picture arrived
# The client runs in a container with its own devices (tests/servers/devices, as in
# devices-check.sh: a throwaway CUPS printer and a virtual smart card), so nothing on
# this computer is used: no sound card, microphone, printer or card.
#   scripts/channels-check.sh [PROFILE...]   # default: all; names below
#   TARGET=xrdp (default, scripts/test-servers.sh up) | grd | win11 | server
#   IMAGE=...      another client image with FreeRDP and the spike's libraries
#   NETWORK=host   for rootful podman, which has no pasta (the client then shares this
#                  computer's network)
#   NO_BUILD=1     use the spike already in target/debug/examples
# Reports go to $STATE/channels-PROFILE.log and $STATE/channels.txt.
set -euo pipefail
cd "$(dirname "$0")/.."
TARGET=${TARGET:-xrdp}
if [[ $TARGET == xrdp ]]; then
    source scripts/lib/state.sh
    [[ -f $STATE/xrdp.pw ]] || { echo "run scripts/test-servers.sh up first" >&2; exit 2; }
    T_KIND=xrdp T_ADDR=localhost:13390 T_USER=rdp
    T_FP=$(podman logs transom-xrdp 2>&1 | sed -n 's/^TLS fingerprint: //p' | tail -1)
    install -m 600 "$STATE/xrdp.pw" "$STATE/target.pw"
else
    source scripts/lib/target.sh
fi
IMAGE=${IMAGE:-transom-test-devices}
if [[ -z ${NO_BUILD:-} ]]; then
    cargo build -q -p transom-view-freerdp --example spike
    [[ $IMAGE != transom-test-devices ]] || podman build -q -t transom-test-devices tests/servers/devices >/dev/null
fi
# xrdp has no NLA: the password goes over TLS, which the spike allows only when asked.
security=()
[[ $T_KIND == xrdp ]] && security=(--security tls)

# name|spike flags. Audio is off and the clipboard on unless a profile says otherwise.
PROFILES=(
    "default|"
    "audio-local|--audio"
    "audio-remote|--remote-audio"
    "mic|--mic"
    "audio-local-mic|--audio --mic"
    "no-clipboard|--no-clipboard"
    "drive|--drive transom=/share"
    "devices|--drive transom=/share --printers --smartcards"
    "kerberos|--kerberos"
)
want=("$@")
# A name that isn't a profile would match nothing and pass.
for w in "${want[@]}"; do
    known=0
    for p in "${PROFILES[@]}"; do [[ ${p%%|*} == "$w" ]] && known=1; done
    (( known )) || { echo "no profile named $w (profiles: ${PROFILES[*]%%|*})" >&2; exit 2; }
done
D=$STATE/channels
rm -rf "$D"; mkdir -p "$D/share" "$D/volume"
: > "$STATE/channels.txt"
port=${T_ADDR##*:}
# As in devices-check.sh: only the server's port, forwarded in.
NETWORK=${NETWORK:-pasta:-4,-T,$port,--map-guest-addr,none}
ok=1
for p in "${PROFILES[@]}"; do
    name=${p%%|*}; read -ra flags <<<"${p#*|}"
    (( ${#want[@]} == 0 )) || [[ " ${want[*]} " == *" $name "* ]] || continue
    log=$STATE/channels-$name.log
    # The channel events come from the engine's log; refused channels and the drives
    # from FreeRDP's.
    podman run --rm --network "$NETWORK" -e SMARTCARD=1 \
        -e NO_COLOR=1 -e RUST_LOG=transom_view_freerdp::engine=debug \
        -e WLOG_FILTER=com.freerdp.channels.drdynvc.client:DEBUG,com.freerdp.channels.rdpdr.client:INFO \
        -v "$PWD/target/debug/examples/spike:/x/spike:ro,Z" -v "$STATE/target.pw:/state/target.pw:ro,Z" \
        -v "$D/share:/share:Z" -v "$D/volume:/media/transom-probe:ro,Z" "$IMAGE" \
        /x/spike "$T_ADDR" "$T_USER" --password-file /state/target.pw --trust "$T_FP" \
        "${security[@]}" --settle-ms 3000 --out /tmp/channels.png "${flags[@]}" > "$log" 2>&1 || true
    python3 -I - "$name" "${p#*|}" "$log" <<'PY' | tee -a "$STATE/channels.txt" || ok=0
import re, sys
name, flags, path = sys.argv[1:4]
text = re.sub(r"\x1b\[[0-9;]*m", "", open(path, errors="replace").read())
# One part per connection attempt: from FreeRDP loading its channels to the next time.
parts = re.split(r"^.*channels loaded ", text, flags=re.M)[1:]
dedup = lambda xs: list(dict.fromkeys(xs))
print(f"--- {name} ({flags or 'audio off, clipboard on, no devices'})")
for n, part in enumerate(parts, 1):
    m = re.match(r"static_channels=(.*?) addins=(.*?) devices=(.*?) features=(.*)", part)
    asks, addins, devices, features = (g.strip() for g in m.groups()) if m else ("",) * 4
    ids = dict(re.findall(r'channel connected channel=(\S+) kind="static" id=(\d+)', part))
    attempt = f" (attempt {n})" if len(parts) > 1 else ""
    print(f"asks{attempt}:     " + " ".join(f"{c}:{ids.get(c, '-')}" for c in asks.split()))
    print(f"addins{attempt}:   {addins}")
    print(f"devices{attempt}:  {devices or '(none)'}")
    print(f"features{attempt}: {features or '(none)'}")
if not parts:
    print("asks:     (FreeRDP loaded no channels: the connection failed before)")
opened = re.findall(r'channel connected channel=(\S+) kind="dynamic"', text)
refused = re.findall(r"no listener for '([^']*)'", text)
drives = re.findall(r"Loading device service drive \[([^]]*)\]", text)
print("opened:   " + (" ".join(dedup(opened)) or "(none)"))
print("refused:  " + (" ".join(dedup(refused)) or "(none)"))
print("drives:   " + (" ".join(dedup(drives)) or "(none)"))
unchosen = [d for d in drives if d != "transom"]
frames = re.search(r"^wrote ", text, re.M)
why = re.findall(r"^disconnected: (.*)$", text, re.M)
print("session:  " + ("the picture arrived" if frames else "NO PICTURE" + (f" ({why[-1]})" if why else "")))
if unchosen:
    print("FAILED: FreeRDP shares folders the profile doesn't: " + " ".join(dedup(unchosen)))
sys.exit(0 if frames and not unchosen else 1)
PY
done
echo "logs: $STATE/channels-*.log; report: $STATE/channels.txt"
[[ $ok == 1 ]] && echo "CHANNELS PROBED" || { echo "CHANNELS: FAILED (above)"; exit 1; }
