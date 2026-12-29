#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Check that the macOS bundle uses its own OpenSSL configuration, CA certificates and
# legacy provider, and its own GIO modules, never what Homebrew's prefix holds (the
# paths are compiled into Homebrew's libraries; the launcher redirects them), that it
# loads no library from outside the bundle, and that its engine helper confines itself.
# CI runs it after scripts/build-macos.sh.
#
#   scripts/check-macos-bundle.sh [--hide-homebrew] [APP]   (default dist/Transom.app)
#
# It builds build-aux/macos/bundle-check.c, runs it in a copy of the bundle in place of
# transom-bin, through the bundle's launcher, then runs the real app's --help. Last, in
# the copy, the launcher runs the helper's sandbox self-test (scripts/sandbox-check.py),
# with the environment the app would give it: the bundle's libraries and OpenSSL files
# must stay readable, Homebrew's OpenSSL configuration and the rest of the disk not.
# --hide-homebrew (CI; asks for sudo): first moves /opt/homebrew aside, and puts decoys
# where Homebrew's libraries look (an OpenSSL configuration that makes loading it fail,
# a GIO module that can't load), so that using any of them fails the check; puts
# Homebrew back afterwards. Without it, Homebrew stays in place: the checks still run,
# but a file found there instead of in the bundle may go unnoticed.
set -euo pipefail
cd "$(dirname "$0")/.."

fail() { echo "check-macos-bundle: $*" >&2; exit 1; }
hide=0
if [[ ${1:-} == --hide-homebrew ]]; then hide=1; shift; fi
APP=${1:-dist/Transom.app}
[[ $(uname -s) == Darwin ]] || fail "macOS only"
[[ -x $APP/Contents/MacOS/Transom ]] || fail "no $APP: run scripts/build-macos.sh first"
[[ -x $APP/Contents/MacOS/transom-engine ]] \
    || fail "no engine helper in $APP (Contents/MacOS/transom-engine): scripts/build-macos.sh bundles it"
F=$APP/Contents/Frameworks
# The helper, like the app, links only the bundle's libraries and the system's.
if otool -L "$APP/Contents/MacOS/transom-engine" | tail -n +2 | awk '{ print $1 }' |
    grep -vE '^(@executable_path/\.\./Frameworks/|/usr/lib/|/System/Library/)'; then
    fail "the engine helper links a library from outside the bundle (above)"
fi
one() { # GLOB → the one file in Frameworks matching it
    local m=("$F"/$1)
    [[ ${#m[@]} == 1 && -f ${m[0]} ]] || fail "expected one $1 in $F"
    basename "${m[0]}"
}
crypto=$(one 'libcrypto.*.dylib')
winpr=$(one 'libwinpr3.*.dylib')
gio=$(one 'libgio-2.0.*.dylib')
openssldir=$(strings -a "$F/$crypto" | sed -n 's/^OPENSSLDIR: "\(.*\)"$/\1/p')
[[ -n $openssldir && $openssldir != *$'\n'* ]] || fail "no single OPENSSLDIR in $crypto"

work=$(mktemp -d "${TMPDIR:-/var/tmp}/transom-bundle-check.XXXXXX")
BREW=/opt/homebrew
hidden=0
restore() {
    if (( hidden )); then
        sudo rm -rf "$BREW"   # the decoys
        sudo mv "$BREW.hidden" "$BREW"
        echo "check-macos-bundle: Homebrew is back in $BREW"
    fi
    rm -rf "$work"
}
trap restore EXIT

/usr/bin/clang -O1 -Wall -Werror -o "$work/bundle-check" build-aux/macos/bundle-check.c
ditto "$APP" "$work/Transom.app"
cp "$work/bundle-check" "$work/Transom.app/Contents/MacOS/transom-bin"

if (( hide )); then
    [[ $openssldir == "$BREW"/* ]] || fail "OPENSSLDIR $openssldir isn't in $BREW"
    [[ -d $BREW && ! -e $BREW.hidden ]] || fail "need $BREW, and no $BREW.hidden"
    sudo mv "$BREW" "$BREW.hidden"
    hidden=1
    echo "check-macos-bundle: moved $BREW aside; decoys in its place"
    sudo mkdir -p "$openssldir" "$BREW/lib/gio/modules"
    # Loaded, this fails OpenSSL's initialisation (config_diagnostics makes errors fatal).
    sudo tee "$openssldir/openssl.cnf" > /dev/null <<'CNF'
config_diagnostics = 1
openssl_conf = decoy
[decoy]
providers = decoy_providers
[decoy_providers]
decoy = decoy_provider
[decoy_provider]
module = /nonexistent/transom-decoy-provider.dylib
activate = 1
CNF
    echo 'not a library' | sudo tee "$BREW/lib/gio/modules/libtransomdecoy.so" > /dev/null
fi

# A HOME of its own: the launcher writes its GDK-Pixbuf loader cache under it, so the
# check sees only a cache this run's gdk-pixbuf-query-loaders wrote (and leaves yours).
mkdir -m 700 "$work/home"
cache=$work/home/Library/Caches/io.github.jm2.Transom/loaders.cache

echo "check-macos-bundle: OpenSSL, WinPR and GIO in the bundle's environment"
status=0
HOME=$work/home "$work/Transom.app/Contents/MacOS/Transom" "$crypto" "$winpr" "$gio" > "$work/out" 2>&1 || status=$?
cat "$work/out"
if grep -q transomdecoy "$work/out"; then fail "GIO tried a module in Homebrew's prefix"; fi
(( status == 0 )) || fail "the bundle's checks failed (exit $status)"
grep -q 'loaders/libpixbufloader' "$cache" 2>/dev/null \
    || fail "the launcher's gdk-pixbuf-query-loaders wrote no loader cache"

echo "check-macos-bundle: Transom --help"
status=0
HOME=$work/home "$APP/Contents/MacOS/Transom" --help > "$work/out" 2>&1 || status=$?
cat "$work/out"
(( status == 0 )) && grep -q -- '--password-file' "$work/out" || fail "Transom --help failed (exit $status)"

# The helper's sandbox, through the launcher: in the copy, transom-bin becomes a script
# that runs the helper, which then has the environment the app passes on (OPENSSL_CONF,
# OPENSSL_MODULES, SSL_CERT_FILE…; the app keeps those) and finds its libraries in the
# copy. The system's Python: Homebrew's may be hidden.
echo "check-macos-bundle: the engine helper's sandbox"
W=$work/Transom.app/Contents
cat > "$W/MacOS/transom-bin" <<'SH'
#!/bin/sh
exec "$(dirname "$0")/transom-engine" "$@"
SH
chmod +x "$W/MacOS/transom-bin"
targets=(--allow-read "$W/Resources/etc/ssl/cert.pem" --allow-read "$W/Resources/etc/ssl/openssl.cnf"
    --allow-read "$W/Resources/lib/ossl-modules/legacy.dylib" --allow-read "$W/Frameworks/$crypto"
    --allow-read "$W/Frameworks/$winpr")
# Homebrew's OpenSSL configuration (or the decoy in its place) must stay unreadable.
[[ -f $openssldir/openssl.cnf ]] && targets+=(--deny-read "$openssldir/openssl.cnf")
/usr/bin/python3 -I scripts/sandbox-check.py "$W/MacOS/Transom" --sandbox-selftest "${targets[@]}" \
    || fail "the engine helper's sandbox self-test failed (above)"
echo "check-macos-bundle: ok"
