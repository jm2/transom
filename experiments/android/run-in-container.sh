#!/bin/bash
# Run a command in the build container with $ANDROID_EXPLORE and this checkout
# mounted at their host paths.
#   ANDROID_EXPLORE=/var/tmp/android-explore.XXXX experiments/android/run-in-container.sh <cmd...>
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
repo="$(cd "$here/../.." && pwd)"
: "${ANDROID_EXPLORE:?set ANDROID_EXPLORE}"
image=transom-android-build
if ! podman image exists "$image"; then
	podman build -t "$image" -f "$here/Containerfile" "$here"
fi
exec podman run --rm -i --userns=keep-id \
	-v "$ANDROID_EXPLORE:$ANDROID_EXPLORE:z" -v "$repo:$repo:z" \
	-e ANDROID_EXPLORE="$ANDROID_EXPLORE" -e HOME="$ANDROID_EXPLORE/home" \
	-w "$repo" "$image" bash -c 'source experiments/android/env.sh && exec "$@"' bash "$@"
