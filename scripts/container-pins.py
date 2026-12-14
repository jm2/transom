#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Keep the workflows' build containers pinned by digest, and say when a tag moves.

CI and the release run jobs in containers (Debian, Fedora, Arch, Flathub's Flatpak
builder). A tag such as debian:trixie can be repointed at any time, so every
workflow names its image by digest, with the tag it was taken from and the date:

    container: debian:trixie@sha256:<digest> # trixie, 2026-12-10

(The registry ignores the tag when a digest is given; it stays for this script and
for readers.) Pinning mustn't mean going stale, so the daily Bundled libraries
workflow runs --check, which asks each registry where the tag points now and keeps
an issue open listing the pins whose tag has moved:

  scripts/container-pins.py --check    # Markdown report; exit 3 if a tag moved
  scripts/container-pins.py --update   # re-pin every moved tag (review, then commit)

A pin is reported once it is MIN_AGE_DAYS old: Fedora rebuilds its images about
daily, and a weekly bump is enough, as the jobs install their packages fresh anyway.
Exit status 2: a registry couldn't be queried; 1: a pin is malformed or two pins of
the same tag disagree.
"""
import argparse
import datetime
import hashlib
import json
import re
import sys
import urllib.error
import urllib.parse
import urllib.request
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
WORKFLOWS = ROOT / ".github/workflows"
MIN_AGE_DAYS = 7

# `container: REF # TAG, DATE` or `image: REF # TAG, DATE`, REF = NAME:TAG@sha256:DIGEST.
PIN = re.compile(
    r"^(?P<lead>\s*(?:-\s+)?(?:container|image):\s+)"
    r"(?P<name>[a-z0-9][a-z0-9._/-]*):(?P<tag>[A-Za-z0-9_][A-Za-z0-9_.-]*)"
    r"@sha256:(?P<digest>[0-9a-f]{64})"
    r"\s+#\s+(?P<ctag>[A-Za-z0-9_][A-Za-z0-9_.-]*),\s+(?P<date>\d{4}-\d{2}-\d{2})\s*$")
# Any container or image reference given inline (a mapping value starts on the next line).
REFERENCE = re.compile(r"^\s*(?:-\s+)?(?:container|image):\s+(?P<value>[^\s#][^#]*?)\s*(?:#.*)?$")

ACCEPT = ", ".join([
    "application/vnd.oci.image.index.v1+json",
    "application/vnd.docker.distribution.manifest.list.v2+json",
    "application/vnd.oci.image.manifest.v1+json",
    "application/vnd.docker.distribution.manifest.v2+json",
])


class QueryError(Exception):
    pass


class PinError(Exception):
    pass


def workflow_files():
    return sorted(WORKFLOWS.glob("*.yml"))


def read_pins(files=None):
    """[(path, line number, match)] for every inline container or image reference.

    Raises PinError for a reference that isn't a well-formed pin."""
    pins, bad = [], []
    for path in files or workflow_files():
        for n, line in enumerate(path.read_text().splitlines(), 1):
            ref = REFERENCE.match(line)
            if not ref:
                continue
            if ref.group("value").startswith("${{"):
                bad.append(f"{path.name}:{n}: an expression, not a pinned image")
                continue
            m = PIN.match(line)
            if not m:
                bad.append(f"{path.name}:{n}: not NAME:TAG@sha256:DIGEST # TAG, YYYY-MM-DD")
            elif m.group("ctag") != m.group("tag"):
                bad.append(f"{path.name}:{n}: the comment names {m.group('ctag')}, the image {m.group('tag')}")
            else:
                pins.append((path, n, m))
    if bad:
        raise PinError("\n".join(bad))
    return pins


def grouped(pins):
    """{(name, tag): (digest, oldest date)}; PinError if one tag has two digests."""
    groups, bad = {}, []
    for path, n, m in pins:
        key = (m.group("name"), m.group("tag"))
        digest, date = m.group("digest"), m.group("date")
        if key in groups and groups[key][0] != digest:
            bad.append(f"{path.name}:{n}: {key[0]}:{key[1]} is pinned to two digests")
            continue
        old = groups.get(key, (digest, date))[1]
        groups[key] = (digest, min(old, date))
    if bad:
        raise PinError("\n".join(bad))
    return groups


def split_name(name):
    """Registry host and repository path of an image name (Docker Hub by default)."""
    first, _, rest = name.partition("/")
    if rest and ("." in first or ":" in first or first == "localhost"):
        return first, rest
    if not rest:
        return "registry-1.docker.io", f"library/{name}"
    return "registry-1.docker.io", name


def bearer_token(challenge, repo):
    """An anonymous pull token for a `Bearer realm=...,service=...` challenge."""
    params = dict(re.findall(r'(\w+)="([^"]*)"', challenge or ""))
    if not challenge or not challenge.lower().startswith("bearer") or "realm" not in params:
        raise QueryError(f"unexpected authentication challenge: {challenge!r}")
    query = {"scope": params.get("scope", f"repository:{repo}:pull")}
    if "service" in params:
        query["service"] = params["service"]
    url = params["realm"] + "?" + urllib.parse.urlencode(query)
    try:
        with urllib.request.urlopen(urllib.request.Request(
                url, headers={"User-Agent": "transom-container-pins"}), timeout=60) as r:
            data = json.load(r)
    except (OSError, ValueError) as e:
        raise QueryError(f"{url}: {e}") from e
    token = data.get("token") or data.get("access_token")
    if not token:
        raise QueryError(f"{url}: no token in the answer")
    return token


def current_digest(name, tag):
    """The digest the registry serves for NAME:TAG now (the index, for multi-arch)."""
    host, repo = split_name(name)
    url = f"https://{host}/v2/{repo}/manifests/{urllib.parse.quote(tag)}"
    headers = {"Accept": ACCEPT, "User-Agent": "transom-container-pins"}
    for method in ("HEAD", "GET"):
        for _ in range(2):
            try:
                req = urllib.request.Request(url, method=method, headers=headers)
                with urllib.request.urlopen(req, timeout=60) as r:
                    digest = r.headers.get("Docker-Content-Digest")
                    body = r.read() if method == "GET" else b""
            except urllib.error.HTTPError as e:
                if e.code == 401 and "Authorization" not in headers:
                    headers["Authorization"] = "Bearer " + bearer_token(
                        e.headers.get("WWW-Authenticate"), repo)
                    continue
                raise QueryError(f"{name}:{tag}: {url}: HTTP {e.code}") from e
            except OSError as e:
                raise QueryError(f"{name}:{tag}: {url}: {e}") from e
            if method == "GET" and body:
                # The digest is the manifest's own hash; check the header against it.
                computed = "sha256:" + hashlib.sha256(body).hexdigest()
                if digest and digest != computed:
                    raise QueryError(f"{name}:{tag}: the registry's digest {digest} isn't its manifest's ({computed})")
                return computed
            if digest and re.fullmatch(r"sha256:[0-9a-f]{64}", digest):
                return digest
            break  # no digest header on HEAD: GET the manifest and hash it
    raise QueryError(f"{name}:{tag}: no digest from {url}")


def moved(groups, now, today):
    """[(name, tag, pinned digest, date, current digest, reportable)] for moved tags."""
    out = []
    for (name, tag), (digest, date) in sorted(groups.items()):
        cur = now[(name, tag)]
        if cur != f"sha256:{digest}":
            age = (today - datetime.date.fromisoformat(date)).days
            out.append((name, tag, digest, date, cur, age >= MIN_AGE_DAYS))
    return out


def update(pins, now, today):
    """Rewrite every pin whose tag moved; returns the number of lines changed."""
    changed = 0
    by_path = {}
    for path, n, m in pins:
        cur = now[(m.group("name"), m.group("tag"))]
        if cur != f"sha256:{m.group('digest')}":
            by_path.setdefault(path, {})[n] = (m, cur)
    for path, lines in by_path.items():
        text = path.read_text().splitlines(keepends=True)
        for n, (m, cur) in lines.items():
            end = "\n" if text[n - 1].endswith("\n") else ""
            text[n - 1] = (f"{m.group('lead')}{m.group('name')}:{m.group('tag')}@{cur}"
                           f" # {m.group('tag')}, {today.isoformat()}{end}")
            changed += 1
        path.write_text("".join(text))
    return changed


def main():
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    mode = ap.add_mutually_exclusive_group(required=True)
    mode.add_argument("--check", action="store_true")
    mode.add_argument("--update", action="store_true")
    args = ap.parse_args()
    today = datetime.date.today()
    try:
        pins = read_pins()
        groups = grouped(pins)
    except PinError as e:
        print(f"container-pins: {e}", file=sys.stderr)
        return 1
    try:
        now = {key: current_digest(*key) for key in groups}
    except QueryError as e:
        print(f"container-pins: {e}", file=sys.stderr)
        return 2

    if args.update:
        changed = update(pins, now, today)
        print(f"re-pinned {changed} reference(s)" if changed else "every pin is current")
        return 0

    changes = moved(groups, now, today)
    report = [c for c in changes if c[5]]
    recent = [c for c in changes if not c[5]]
    if not report:
        print("No pinned container tag has moved"
              + (f" (or only within {MIN_AGE_DAYS} days of being pinned: "
                 + ", ".join(f"`{n}:{t}`" for n, t, *_ in recent) + ")" if recent else "")
              + ".")
        return 0
    print("| Image | Pinned digest | Pinned on |")
    print("|---|---|---|")
    for name, tag, digest, date, _, _ in report:
        print(f"| `{name}:{tag}` | `sha256:{digest[:12]}…` | {date} |")
    print()
    print("Where the tags point now:")
    print()
    for name, tag, _, _, cur, _ in report:
        print(f"- `{name}:{tag}`: `{cur}`")
    # Not 1: that is what Python exits with when the script itself fails.
    return 3


if __name__ == "__main__":
    sys.exit(main())
