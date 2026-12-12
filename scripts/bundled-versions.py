#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Track the security-relevant libraries inside Transom's self-contained packages.

The AppImage (Debian 13 packages), macOS (Homebrew) and Windows (MSYS2) packages
bundle FFmpeg, OpenSSL and the libraries that parse what a server sends (images,
XML, Kerberos, ...), and the macOS and Windows packages FreeRDP too; the Flatpak
builds FreeRDP and pcsc-lite from pinned sources, and the AppImage builds the same
FreeRDP (build-aux/appimage/build-freerdp.sh reads the Flatpak manifest's pin). The
Android packages build that FreeRDP too, and everything else from pinned sources. None
of them gets a distribution's security updates: a fix reaches users only when
Transom is rebuilt and released (SECURITY.md). This script compares what those
sources offer now with build-aux/packaging/bundled-versions.txt, the versions
recorded at the last release:

  scripts/bundled-versions.py --check   # print the changes (Markdown); exit 3 if any
  scripts/bundled-versions.py --write   # record the current versions (at a release)
  scripts/bundled-versions.py --closure debian|msys2|homebrew BUNDLE
                                        # every library FreeRDP, WinPR and FFmpeg link
                                        # in BUNDLE is tracked; exit 1 if not

--closure reads a built bundle (the AppImage's AppDir, Transom.app/Contents, the
Windows folder): the direct dependencies of its FreeRDP, WinPR and FFmpeg libraries
(ELF NEEDED, PE imports, Mach-O load commands), mapped to the packages that provided
them by the bundle's BUNDLED-PACKAGES.txt. Each package must be tracked here or listed
in UNTRACKED with the reason, so a library they start linking can't go unwatched: the
build scripts run it on every bundle they make.

Exit status 2: a source couldn't be queried, or didn't list every package (no report
is better than a wrong one, and the baseline is left as it was). Debian's versions
come from apt-cache with trixie-security, after a fresh apt-get update: natively on
Debian 13 when run as root, else in a debian:trixie container (podman or docker); MSYS2's from
packages.msys2.org; Homebrew's from formulae.brew.sh; the Flatpak's pins are
checked against the latest upstream releases (GitHub; GITHUB_TOKEN is used if set),
and Android's against Homebrew's versions, which follow the same projects' releases.
"""
import argparse
import json
import os
import re
import shutil
import struct
import subprocess
import sys
import urllib.parse
import urllib.request
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
BASELINE = ROOT / "build-aux/packaging/bundled-versions.txt"
MANIFEST = ROOT / "build-aux/flatpak/io.github.jm2.Transom.yml"
ANDROID_WRAPS = ROOT / "build-aux/android/subprojects"
ANDROID_SCRIPT = ROOT / "scripts/build-android.sh"

# Code a hostile server's data reaches, or that secures the connection: FreeRDP, FFmpeg
# and every library they link directly (--closure checks that against each bundle),
# and the image, XML and GUI libraries that a server's data can reach through GTK; and
# the CA certificates the macOS and Windows packages bundle for FreeRDP's certificate
# check (the AppImage uses the host's).
# (The AppImage's FreeRDP isn't Debian's: it is the Flatpak's pin, below.)
DEBIAN = [
    "libavcodec61", "libavutil59", "libswscale8", "libswresample5",
    "libssl3t64", "libgnutls30t64", "libkrb5-3", "libicu76", "libsystemd0",
    "libcups2t64", "libpulse0", "libopus0",
    # FFmpeg's decoders, resampler and hardware decoding
    "libdav1d7", "libaom3", "libvpx9", "libjxl0.11", "libopenjp2-7", "libcodec2-1.2",
    "libgsm1", "libspeex1", "libvorbis0a", "libzvbi0t64", "libsnappy1v5",
    "liblzma5", "libsoxr0", "libva2", "libva-drm2", "libvdpau1", "libvpl2",
    "ocl-icd-libopencl1",
    "libxml2", "libpng16-16t64", "libjpeg62-turbo", "libtiff6", "libwebp7",
    "libgdk-pixbuf-2.0-0", "librsvg2-2", "libcairo2", "libglib2.0-0t64", "libgtk-4-1",
    "libzstd1",
]
MSYS2 = [  # base names; the CLANG64 and CLANGARM64 builds share versions (no krb5:
    # FreeRDP uses Windows' own Kerberos, SSPI)
    "freerdp", "ffmpeg", "openssl", "ca-certificates", "zlib", "libusb", "uriparser", "cjson",
    # FFmpeg's decoders, resampler and hardware decoding
    "dav1d", "aom", "libvpx", "libjxl", "openjpeg2", "opencore-amr", "liblc3", "gsm",
    "speex", "opus", "libvorbis", "zvbi", "xz", "libiconv", "libsoxr",
    "libva", "libvpl",
    "libxml2", "libpng", "libjpeg-turbo", "libtiff", "libwebp",
    "gdk-pixbuf2", "librsvg", "cairo", "glib2", "gtk4", "zstd",
]
HOMEBREW = [  # openssl@4: what freerdp and ffmpeg link (nothing bundled uses openssl@3);
    # Homebrew's FreeRDP is built without Kerberos, and nothing bundled links GnuTLS
    "freerdp", "ffmpeg", "openssl@4", "ca-certificates", "libusb", "uriparser", "jansson", "libcbor",
    "libfido2", "libx11", "libxext",
    # FFmpeg's decoders
    "dav1d", "libvpx", "opus", "xz",
    "libpng", "jpeg-turbo", "libtiff", "webp",
    "gdk-pixbuf", "librsvg", "glib", "gtk4", "zstd",
]
# Libraries that FreeRDP, WinPR or FFmpeg link directly, bundled but deliberately not
# tracked, with the reason. --closure fails for a package in neither list: decide,
# then add it to one. (FFmpeg picks a decoder by codec ID, and lists its own decoders
# before an external library's, so a library that is only an encoder is never handed a
# server's data.)
ENCODER = "FFmpeg uses it only to encode; Transom and FreeRDP only decode"
UNTRACKED = {
    "debian": {
        "libk5crypto3": "built from krb5, as libkrb5-3, which is tracked",
        "libva-x11-2": "built from libva, as libva2, which is tracked",
        "libwebpmux3": "built from libwebp, as libwebp7, which is tracked",
        "libvorbisenc2": "built from libvorbis, as libvorbis0a, which is tracked",
        # FFmpeg's libtheora is an encoder (it decodes Theora itself), and needs both.
        "libtheoraenc1": ENCODER, "libtheoradec1": ENCODER,
        "libmp3lame0": ENCODER, "librav1e0.7": ENCODER, "libshine3": ENCODER,
        "libsvtav1enc2": ENCODER, "libtwolame0": ENCODER, "libx264-164": ENCODER,
        "libx265-215": ENCODER, "libxvidcore4": ENCODER,
    },
    "msys2": {
        "lame": ENCODER, "rav1e": ENCODER, "svt-av1": ENCODER, "libx264": ENCODER,
        "x265": ENCODER, "xvidcore": ENCODER, "libtheora": ENCODER,
    },
    "homebrew": {
        "lame": ENCODER, "svt-av1": ENCODER, "x264": ENCODER, "x265": ENCODER,
        "libvmaf": "a video quality metric for libavfilter's vmaf filter, which nothing runs",
    },
}
# The Flatpak's pinned sources: manifest URL pattern, and where upstream releases.
# FreeRDP's pin is the AppImage's too.
FLATPAK = {
    "freerdp": (r"freerdp-(\d[\d.]*)\.tar", "FreeRDP/FreeRDP", "releases"),
    "pcsc-lite": (r"pcsc-lite-(\d[\d.]*)\.tar", "LudovicRousseau/PCSC", "tags"),
}
# The Android packages' pinned sources (their FreeRDP is the Flatpak's pin), and the
# Homebrew formula with the same project's current release. Not tracked: graphene,
# libepoxy, gvdb and ministream, which no data from a server reaches.
ANDROID = {
    "openssl": "openssl@4", "gtk": "gtk4", "libadwaita": "libadwaita", "glib": "glib",
    "pango": "pango", "cairo": "cairo", "pixman": "pixman", "harfbuzz": "harfbuzz",
    "freetype2": "freetype", "fontconfig": "fontconfig", "fribidi": "fribidi",
    "gdk-pixbuf": "gdk-pixbuf", "libpng": "libpng", "libjpeg-turbo": "jpeg-turbo",
    "libtiff": "libtiff", "libxml2": "libxml2", "pcre2": "pcre2", "libffi": "libffi",
}


# Sources built from pins: the check compares the pins with the projects' releases, and
# the baseline doesn't record them.
PINNED = ("flatpak", "android")


class QueryError(Exception):
    pass


# ---- --closure: the direct dependencies of FreeRDP, WinPR and FFmpeg in a bundle ----

# FreeRDP's and FFmpeg's libraries, by file name on Linux, Windows and macOS
# (libfreerdp3.so.3, libwinpr3.dll, avcodec-63.dll, libavcodec.63.dylib, ...).
ROOTS = re.compile(r"^(?:lib)?(?:freerdp3|freerdp-client3|winpr3|avcodec|avutil|avformat|"
                   r"avfilter|avdevice|swscale|swresample|postproc)(?:[.-]|$)", re.I)
MSYS2_PREFIX = re.compile(r"^mingw-w64-(?:clang-x86_64|clang-aarch64|x86_64|ucrt-x86_64)-")


def _u(fmt, data, off):
    return struct.unpack_from(fmt, data, off)


def _cstr(data, off):
    end = data.find(b"\0", off)
    return data[off:end if end >= 0 else len(data)].decode("utf-8", "replace")


def elf_needed(data):
    """DT_NEEDED entries of an ELF shared object."""
    is64, end = data[4] == 2, "<" if data[5] == 1 else ">"
    if is64:
        phoff, phentsize, phnum = _u(end + "Q", data, 32)[0], *_u(end + "HH", data, 54)
    else:
        phoff, phentsize, phnum = _u(end + "I", data, 28)[0], *_u(end + "HH", data, 42)
    loads, dynamic = [], None
    for i in range(phnum):
        o = phoff + i * phentsize
        if is64:
            ptype, _, offset, vaddr, _, filesz = _u(end + "IIQQQQ", data, o)
        else:
            ptype, offset, vaddr, _, filesz = _u(end + "IIIII", data, o)
        if ptype == 1:
            loads.append((vaddr, offset, filesz))
        elif ptype == 2:
            dynamic = (offset, filesz)
    if dynamic is None:
        return []

    def file_offset(addr):
        for vaddr, offset, filesz in loads:
            if vaddr <= addr < vaddr + filesz:
                return addr - vaddr + offset
        raise ValueError(f"address {addr:#x} outside the loaded segments")

    fmt, size = (end + "qQ", 16) if is64 else (end + "iI", 8)
    needed, strtab = [], None
    for o in range(dynamic[0], dynamic[0] + dynamic[1], size):
        tag, val = _u(fmt, data, o)
        if tag == 0:
            break
        if tag == 1:
            needed.append(val)
        elif tag == 5:
            strtab = val
    if strtab is None:
        return []
    base = file_offset(strtab)
    return [_cstr(data, base + n) for n in needed]


def pe_imports(data):
    """The DLLs a PE file imports, delay-loaded ones included."""
    pe = _u("<I", data, 0x3C)[0]
    if data[pe:pe + 4] != b"PE\0\0":
        raise ValueError("not a PE file")
    nsections, optsize = _u("<H", data, pe + 6)[0], _u("<H", data, pe + 20)[0]
    opt = pe + 24
    dirs = opt + (112 if _u("<H", data, opt)[0] == 0x20B else 96)
    sections = [_u("<IIII", data, opt + optsize + i * 40 + 8) for i in range(nsections)]

    def file_offset(rva):
        for vsize, va, rawsize, raw in sections:
            if va <= rva < va + max(vsize, rawsize):
                return rva - va + raw
        raise ValueError(f"RVA {rva:#x} outside the sections")

    names = []
    for index, size, name_at in ((1, 20, 12), (13, 32, 4)):  # imports, delay imports
        rva = _u("<I", data, dirs + index * 8)[0]
        if not rva:
            continue
        o = file_offset(rva)
        while any(data[o:o + size]):
            names.append(_cstr(data, file_offset(_u("<I", data, o + name_at)[0])))
            o += size
    return names


MACHO_DYLIB_COMMANDS = {0xC, 0x80000018, 0x8000001F, 0x20, 0x80000023}


def macho_dylibs(data):
    """The dylibs a Mach-O file loads (the first architecture of a universal one)."""
    if data[:4] in (b"\xca\xfe\xba\xbe", b"\xca\xfe\xba\xbf"):
        wide = data[3] == 0xBF
        off = _u(">Q", data, 16)[0] if wide else _u(">I", data, 16)[0]
        return macho_dylibs(data[off:])
    magic = _u("<I", data, 0)[0]
    if magic not in (0xFEEDFACE, 0xFEEDFACF):
        raise ValueError("not a Mach-O file")
    ncmds = _u("<I", data, 16)[0]
    o = 32 if magic == 0xFEEDFACF else 28
    out = []
    for _ in range(ncmds):
        cmd, size = _u("<II", data, o)
        if cmd in MACHO_DYLIB_COMMANDS:
            out.append(_cstr(data, o + _u("<I", data, o + 8)[0]))
        o += size
    return out


def dependencies(path):
    """The libraries PATH needs, by name, whatever its format."""
    data = path.read_bytes()
    if data[:4] == b"\x7fELF":
        return elf_needed(data)
    if data[:2] == b"MZ":
        return pe_imports(data)
    return macho_dylibs(data)


def bundled_packages(text, source):
    """{bundled file path: package} from a bundle's BUNDLED-PACKAGES.txt."""
    owner, pkg = {}, None
    for line in text.splitlines():
        if line and not line[0].isspace():
            pkg = line.split()[0]
            if source == "msys2":
                pkg = MSYS2_PREFIX.sub("", pkg)
            elif source == "debian":
                pkg = pkg.split(":")[0]
        elif pkg and line.strip().startswith("Bundled:"):
            for item in line.split(":", 1)[1].split(","):
                item = item.strip()
                if item and "data file" not in item:  # "N data file(s)", "dir/ (data files)"
                    owner[item] = pkg
    return owner


def closure(source, bundle):
    """{package: sorted [(root, dependency)]} for the bundled libraries the roots link."""
    found = sorted(bundle.rglob("BUNDLED-PACKAGES.txt"))
    if len(found) != 1:
        raise QueryError(f"{bundle}: expected one BUNDLED-PACKAGES.txt, found {len(found)}")
    listing = found[0]
    owner = bundled_packages(listing.read_text(encoding="utf-8"), source)
    # Bundled paths are relative to the bundle's top (the AppDir, the Windows folder)
    # or to Contents/ (macOS): find which, from the first that exists.
    top = next((d for d in [bundle, *listing.parents] if any((d / f).is_file() for f in owner)), None)
    if top is None:
        raise QueryError(f"{listing}: none of the files it lists is in {bundle}")
    by_name = {}
    for rel, pkg in owner.items():
        by_name[Path(rel).name.lower()] = (rel, pkg)
    roots = sorted(rel for rel in owner if ROOTS.match(Path(rel).name) and (top / rel).is_file())
    if not [r for r in roots if "winpr3" in r.lower()]:
        raise QueryError(f"{bundle}: no WinPR library among the bundled files")
    links = {}
    for rel in roots:
        for dep in dependencies(top / rel):
            hit = by_name.get(Path(dep).name.lower())
            if hit and hit[1] != owner[rel]:
                links.setdefault(hit[1], set()).add((Path(rel).name, Path(hit[0]).name))
    return {pkg: sorted(v) for pkg, v in links.items()}


def check_closure(source, bundle):
    tracked = set({"debian": DEBIAN, "msys2": MSYS2, "homebrew": HOMEBREW}[source])
    if source == "debian":
        tracked |= set(FLATPAK)  # the AppImage's FreeRDP is the Flatpak's pin
    links = closure(source, bundle)
    listing = next(bundle.rglob("BUNDLED-PACKAGES.txt")).read_text(encoding="utf-8")
    present = set(bundled_packages(listing, source).values())
    for pkg in sorted(set({"debian": DEBIAN, "msys2": MSYS2, "homebrew": HOMEBREW}[source]) - present):
        print(f"bundled-versions: warning: {pkg} is tracked but not in this bundle", file=sys.stderr)
    print(f"Libraries that FreeRDP, WinPR and FFmpeg link in {bundle} ({SOURCE_NAMES[source]}):")
    for pkg, pairs in sorted(links.items()):
        state = ("tracked" if pkg in tracked else
                 f"untracked: {UNTRACKED[source][pkg]}" if pkg in UNTRACKED[source] else "NOT LISTED")
        users = ", ".join(sorted({root for root, _ in pairs}))
        print(f"  {pkg} ({state}): {', '.join(sorted({d for _, d in pairs}))} <- {users}")
    unlisted = sorted(set(links) - tracked - set(UNTRACKED[source]))
    if unlisted:
        print(f"bundled-versions: FreeRDP, WinPR or FFmpeg link {', '.join(unlisted)}, which "
              f"scripts/bundled-versions.py neither tracks nor lists in UNTRACKED[{source!r}]: "
              "add each to one (tracking also needs a baseline row: bundled-versions.txt)",
              file=sys.stderr)
        return 1
    return 0


def fetch_json(url):
    headers = {"User-Agent": "transom-bundled-versions", "Accept": "application/json"}
    if url.startswith("https://api.github.com/") and os.environ.get("GITHUB_TOKEN"):
        headers["Authorization"] = f"Bearer {os.environ['GITHUB_TOKEN']}"
    try:
        with urllib.request.urlopen(urllib.request.Request(url, headers=headers), timeout=60) as r:
            return json.load(r)
    except (OSError, ValueError) as e:
        raise QueryError(f"{url}: {e}") from e


def debian_versions():
    script = (
        "apt-get update -qq >/dev/null 2>&1 || exit 3; "
        "apt-cache policy " + " ".join(DEBIAN) + " 2>/dev/null"
    )
    os_release = Path("/etc/os-release").read_text() if Path("/etc/os-release").exists() else ""
    # Natively only as root: the package lists must be refreshed first (a stale
    # list would hide a security update), and apt-get update needs root.
    if shutil.which("apt-cache") and "VERSION_CODENAME=trixie" in os_release and os.geteuid() == 0:
        cmd = ["sh", "-c", script]
    elif engine := shutil.which("podman") or shutil.which("docker"):
        cmd = [engine, "run", "--rm", "debian:trixie", "sh", "-c", script]
    else:
        raise QueryError("Debian: needs Debian 13 as root (apt-get update), or podman or docker for a debian:trixie container")
    out = subprocess.run(cmd, capture_output=True, text=True, check=False)
    if out.returncode:
        raise QueryError(f"Debian: {' '.join(cmd[:3])}… failed ({out.returncode}): {out.stderr.strip()[:300]}")
    versions, pkg = {}, None
    for line in out.stdout.splitlines():
        if re.match(r"^\S+:$", line):
            pkg = line[:-1]
        elif pkg and (m := re.match(r"^\s+Candidate:\s+(\S+)", line)) and m.group(1) != "(none)":
            versions[pkg] = m.group(1)
    return versions


def msys2_versions():
    versions = {}
    for name in MSYS2:
        # By the mingw-w64- base name: a plain name can match an MSYS package first.
        q = urllib.parse.urlencode({"query": f"mingw-w64-{name}", "qtype": "pkg"})
        exact = (fetch_json(f"https://packages.msys2.org/api/search?{q}").get("results") or {}).get("exact")
        if exact and exact.get("name") == f"mingw-w64-{name}" and "clang64" in exact.get("repos", []):
            versions[name] = exact["version"]
    return versions


def homebrew_formula(name):
    return fetch_json(f"https://formulae.brew.sh/api/formula/{urllib.parse.quote(name)}.json")


def homebrew_versions():
    versions = {}
    for name in HOMEBREW:
        d = homebrew_formula(name)
        v = d["versions"]["stable"]
        versions[name] = f"{v}_{d['revision']}" if d.get("revision") else v
    return versions


def version_key(v):
    return [int(x) for x in re.findall(r"\d+", v)]


def flatpak_pins():
    text = MANIFEST.read_text()
    pins = {}
    for name, (pattern, _, _) in FLATPAK.items():
        m = re.search(pattern, text)
        if not m:
            raise QueryError(f"Flatpak: no {name} source in {MANIFEST.name}")
        pins[name] = m.group(1)
    return pins


def flatpak_upstream():
    latest = {}
    for name, (_, repo, kind) in FLATPAK.items():
        if kind == "releases":
            tag = fetch_json(f"https://api.github.com/repos/{repo}/releases/latest")["tag_name"]
        else:
            tags = [t["name"] for t in fetch_json(f"https://api.github.com/repos/{repo}/tags?per_page=100")]
            tags = [t for t in tags if re.fullmatch(r"\d+(\.\d+)+", t)]
            if not tags:
                raise QueryError(f"Flatpak: no release tags for {repo}")
            tag = max(tags, key=version_key)
        latest[name] = tag.lstrip("v")
    return latest


def android_pins():
    pins = {}
    for name in ANDROID:
        source = ANDROID_SCRIPT if name == "openssl" else ANDROID_WRAPS / f"{name}.wrap"
        m = re.search(r"^(?:# Release |(?:source_url|OPENSSL_URL) ?= ?\S*[-/v])(\d+(?:\.\d+)+)",
                      source.read_text(), re.M)
        if not m:
            raise QueryError(f"Android: no {name} release in {source.name}")
        pins[name] = m.group(1)
    return pins


def android_upstream():
    return {name: homebrew_formula(f)["versions"]["stable"] for name, f in ANDROID.items()}


def current():
    """{(source, package): version} for every source."""
    found = {}
    for source, query in (("debian", debian_versions), ("msys2", msys2_versions),
                          ("homebrew", homebrew_versions), ("flatpak", flatpak_pins),
                          ("android", android_pins)):
        for pkg, ver in query().items():
            found[(source, pkg)] = ver
    return found


def read_baseline():
    rows = {}
    for line in BASELINE.read_text().splitlines():
        if line.strip() and not line.startswith("#"):
            source, pkg, ver = line.split("\t")
            rows[(source, pkg)] = ver
    return rows


SOURCE_NAMES = {
    "debian": "Debian 13 (AppImage)",
    "msys2": "MSYS2 (Windows)",
    "homebrew": "Homebrew (macOS)",
    "flatpak": "Flatpak, AppImage and Android (pinned in the Flatpak manifest)",
    "android": "Android (pinned in build-aux/android and scripts/build-android.sh)",
}


def main():
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    mode = ap.add_mutually_exclusive_group(required=True)
    mode.add_argument("--check", action="store_true")
    mode.add_argument("--write", action="store_true")
    mode.add_argument("--closure", nargs=2, metavar=("SOURCE", "BUNDLE"))
    args = ap.parse_args()
    if args.closure:
        source, bundle = args.closure
        if source not in ("debian", "msys2", "homebrew"):
            ap.error("--closure SOURCE is debian, msys2 or homebrew")
        try:
            return check_closure(source, Path(bundle))
        except (QueryError, OSError, ValueError, struct.error) as e:
            print(f"bundled-versions: {e}", file=sys.stderr)
            return 2
    try:
        now = current()
        # What each pinned source's project offers now.
        upstream = {"flatpak": flatpak_upstream(), "android": android_upstream()} if args.check else {}
    except QueryError as e:
        print(f"bundled-versions: {e}", file=sys.stderr)
        return 2
    expected = {("debian", p) for p in DEBIAN} | {("msys2", p) for p in MSYS2} \
        | {("homebrew", p) for p in HOMEBREW} | {("flatpak", p) for p in FLATPAK} \
        | {("android", p) for p in ANDROID}
    missing = sorted(expected - now.keys())
    if missing:
        # A package a source didn't list can't be compared, and writing the baseline
        # without it would stop tracking it: neither mode goes on.
        print("bundled-versions: not found (renamed or removed? update the lists in "
              "scripts/bundled-versions.py): "
              + ", ".join(f"{p} ({SOURCE_NAMES[s]})" for s, p in missing), file=sys.stderr)
        return 2

    if args.write:
        # Not the pinned sources: the check compares those with upstream's releases.
        lines = [
            "# The security-relevant libraries in Transom's self-contained packages, as",
            "# their sources offered them at the last release: scripts/bundled-versions.py",
            "# --write records them, and the daily Bundled libraries workflow (--check)",
            "# opens an issue when they move. Source<TAB>package<TAB>version. Not here: what",
            "# the Flatpak and Android packages build from pins, which it compares with releases.",
        ]
        rows = [f"{s}\t{p}\t{v}" for (s, p), v in sorted(now.items()) if s not in PINNED]
        BASELINE.write_text("\n".join(lines + rows) + "\n")
        print(f"wrote {BASELINE.relative_to(ROOT)} ({len(rows)} packages)")
        return 0

    base = read_baseline()
    changes = [(s, p, base.get((s, p), "(not recorded)"), v)
               for (s, p), v in sorted(now.items())
               if s not in upstream and base.get((s, p)) != v]
    for source, offered in upstream.items():
        for name, latest in offered.items():
            pin = now[(source, name)]
            if version_key(latest) > version_key(pin):
                changes.append((source, name, pin, f"{latest} (upstream release)"))
    if not changes:
        print("No changes since the last release.")
        return 0
    print("| Package | Source | At the last release | Now |")
    print("|---|---|---|---|")
    for s, p, was, ver in changes:
        print(f"| `{p}` | {SOURCE_NAMES[s]} | {was} | {ver} |")
    # Not 1: that is what Python exits with when the script itself fails.
    return 3


if __name__ == "__main__":
    sys.exit(main())
