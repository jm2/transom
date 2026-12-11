#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Verify an upstream source tarball against its project's OpenPGP signature before its
# SHA-256 is pinned (the Flatpak manifest's FreeRDP and pcsc-lite; the AppImage and the
# Android packages build the same FreeRDP; and the Android packages' OpenSSL).
#
#   scripts/verify-upstream.sh URL [SHA256]  # fetch URL and URL.asc; print the SHA-256
#                                            # to pin (and compare with SHA256 if given)
#   scripts/verify-upstream.sh               # every one of these pins
#
# The projects sign each release tarball with a detached, armored signature next to
# it (URL.asc), always with the same key. The keys are committed in
# build-aux/upstream-keys/ and their primary fingerprints pinned below; the signature
# must be good AND made by that key (gpgv's VALIDSIG names the primary key), so a
# different key in the file, or on the download site, is refused.
#   FreeRDP:   7703 B333 420E 0AEF 995E  B4B3 A494 54A3 FC90 9FD5, akallabeth
#              <akallabeth@posteo.net> (Armin Novak, who publishes the releases), from
#              https://pub.freerdp.com/releases/akallabeth.asc; FreeRDP's
#              scripts/create_release_tarball.sh signs with it. (Not the key posteo.net's
#              WKD serves for that address, which is another one.)
#   pcsc-lite: F5E1 1B9F FE91 1146 F41D  953D 78A1 B4DF E8F9 C57E, Ludovic Rousseau,
#              from https://ludovic-rousseau.pages-perso.free.fr/gpg_key_E8F9C57E.txt
#              (fingerprint: .../gpg_fingerprint_E8F9C57E.txt, and
#              https://blog.apdu.fr/posts/2015/08/how-to-get-my-gpg-public-key/).
#   OpenSSL:   B146 647E 45A7 B339 47AB  226B 2A2C 87D1 6169 2D40, OpenSSL
#              <openssl@openssl.org>, from https://openssl-library.org/source/pubkeys.asc
#              (fingerprint: doc/fingerprints.txt in its source).
# Should a project change keys, check the new one against what it publishes, replace
# the file and the fingerprint together, and say so in the pull request.
#
# Bumping a pin: put the new URL in build-aux/flatpak/io.github.jm2.Transom.yml (or
# OpenSSL's in scripts/build-android.sh), run this with that URL, and pin the SHA-256 it
# prints. CI runs it with no argument.
set -euo pipefail
cd "$(dirname "$0")/.."
MANIFEST=build-aux/flatpak/io.github.jm2.Transom.yml

fail() { echo "verify-upstream: $*" >&2; exit 1; }
for t in curl gpg gpgv sha256sum; do
    command -v "$t" >/dev/null || fail "$t not found (gnupg, curl, coreutils)"
done

# project URL → "NAME FINGERPRINT" of the key that must have signed it
project() {
    case $1 in
        https://github.com/FreeRDP/FreeRDP/releases/download/*/freerdp-*.tar.*|\
        https://pub.freerdp.com/releases/freerdp-*.tar.*)
            echo "freerdp 7703B333420E0AEF995EB4B3A49454A3FC909FD5" ;;
        https://pcsclite.apdu.fr/files/pcsc-lite-*.tar.*)
            echo "pcsc-lite F5E11B9FFE911146F41D953D78A1B4DFE8F9C57E" ;;
        https://github.com/openssl/openssl/releases/download/*/openssl-*.tar.*)
            echo "openssl B146647E45A7B33947AB226B2A2C87D161692D40" ;;
        *) return 1 ;;
    esac
}

work=$(mktemp -d -p "${TMPDIR:-/var/tmp}" transom-verify-upstream.XXXXXX)
trap 'rm -rf "$work"' EXIT
export GNUPGHOME=$work/gnupg   # nothing from the user's keyrings
mkdir -m 700 "$GNUPGHOME"

# verify URL [SHA256]
verify() {
    local url=$1 want=${2:-} name fpr ring status sha
    read -r name fpr < <(project "$url") || fail "no pinned signing key for $url"
    ring=$work/$name.gpg
    # The committed key file must hold exactly the pinned primary key.
    gpg --batch --quiet --dearmor < "build-aux/upstream-keys/$name.asc" > "$ring"
    [[ $(gpg --batch --with-colons --show-keys "$ring" 2>/dev/null | awk -F: '$1 == "pub" { p = 1; next } p && $1 == "fpr" { print $10; p = 0 }') == "$fpr" ]] \
        || fail "build-aux/upstream-keys/$name.asc isn't (only) the key $fpr"
    rm -f "$work/src" "$work/src.asc"
    curl -fsSL --proto '=https' --proto-redir '=https' --retry 3 -o "$work/src" "$url" \
        || fail "couldn't download $url"
    curl -fsSL --proto '=https' --proto-redir '=https' --retry 3 -o "$work/src.asc" "$url.asc" \
        || fail "couldn't download $url.asc (does $name still sign its releases?)"
    status=$work/status
    if ! gpgv --keyring "$ring" --status-fd 3 "$work/src.asc" "$work/src" 3> "$status" 2> "$work/gpgv.log"; then
        cat "$work/gpgv.log" >&2
        fail "$url: BAD or unverifiable signature"
    fi
    # VALIDSIG <signing key> ... <primary key>: the primary key must be the pinned one.
    awk -v fpr="$fpr" '$1 == "[GNUPG:]" && $2 == "VALIDSIG" && $NF == fpr { ok = 1 } END { exit !ok }' "$status" \
        || fail "$url: the signature isn't by $name's key $fpr"
    sha=$(sha256sum "$work/src" | cut -d ' ' -f 1)
    if [[ -n $want && $sha != "$want" ]]; then
        fail "$url: signature good, but its SHA-256 is $sha, not the pinned $want"
    fi
    echo "$url"
    echo "  good signature by $name's key $fpr"
    echo "  sha256: $sha${want:+ (matches the pin)}"
}

if (( $# )); then
    verify "$@"
    exit 0
fi
# Every archive in the manifest: a url: line, then its sha256: line. Then OpenSSL.
n=0
while read -r url sha; do
    verify "$url" "$sha"
    n=$((n + 1))
done < <(awk '/^ *url: /{ u = $2; next } u && /^ *sha256: /{ print u, $2; u = "" }' "$MANIFEST"
    awk -F= '/^OPENSSL_URL=/{ u = $2 } /^OPENSSL_SHA256=/{ print u, $2 }' scripts/build-android.sh)
(( n == 3 )) || fail "expected the FreeRDP, pcsc-lite and OpenSSL pins, verified $n"
