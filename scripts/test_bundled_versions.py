#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Offline tests for scripts/bundled-versions.py: the tracked lists, the recorded
baseline and the Flatpak manifest agree, --check reports what moved, and --closure
reads ELF, PE and Mach-O dependencies and fails for a linked library nobody listed."""

import contextlib
import importlib.util
import io
import shutil
import struct
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

sys.dont_write_bytecode = True  # no scripts/__pycache__ left behind
spec = importlib.util.spec_from_file_location(
    "bundled_versions", Path(__file__).resolve().parent / "bundled-versions.py")
bv = importlib.util.module_from_spec(spec)
spec.loader.exec_module(bv)


def tracked():
    """What the baseline records: not the pinned sources."""
    return ({("debian", p) for p in bv.DEBIAN} | {("msys2", p) for p in bv.MSYS2}
            | {("homebrew", p) for p in bv.HOMEBREW})


def everything_now():
    """The baseline, and the pins as they are."""
    return {**bv.read_baseline(), **{("flatpak", p): v for p, v in bv.flatpak_pins().items()},
            **{("android", p): v for p, v in bv.android_pins().items()}}


def elf(needed):
    """A minimal 64-bit little-endian ELF shared object needing NEEDED."""
    strtab = b"\0" + b"".join(n.encode() + b"\0" for n in needed)
    offsets, o = [], 1
    for n in needed:
        offsets.append(o)
        o += len(n) + 1
    dyn_off = 64 + 2 * 56
    dynamic = b"".join(struct.pack("<qQ", 1, off) for off in offsets)
    str_off = dyn_off + len(dynamic) + 2 * 16
    dynamic += struct.pack("<qQ", 5, str_off) + struct.pack("<qQ", 0, 0)
    size = str_off + len(strtab)
    header = (b"\x7fELF\x02\x01\x01" + b"\0" * 9
              + struct.pack("<HHIQQQIHHHHHH", 3, 62, 1, 0, 64, 0, 0, 64, 56, 2, 64, 0, 0))
    phdrs = (struct.pack("<IIQQQQQQ", 1, 4, 0, 0, 0, size, size, 0x1000)
             + struct.pack("<IIQQQQQQ", 2, 4, dyn_off, dyn_off, dyn_off, len(dynamic), len(dynamic), 8))
    return header + phdrs + dynamic + strtab


def pe(dlls, delayed=()):
    """A minimal PE32+ file importing DLLS (and delay-loading DELAYED)."""
    va, raw = 0x1000, 0x200
    imports = (len(dlls) + 1) * 20
    delays = (len(delayed) + 1) * 32 if delayed else 0
    names, name_rvas = b"", []
    for d in [*dlls, *delayed]:
        name_rvas.append(va + imports + delays + len(names))
        names += d.encode() + b"\0"
    section = b"".join(struct.pack("<IIIII", 0, 0, 0, r, 0) for r in name_rvas[:len(dlls)]) + b"\0" * 20
    if delayed:
        section += b"".join(struct.pack("<IIIIIIII", 1, r, 0, 0, 0, 0, 0, 0)
                            for r in name_rvas[len(dlls):]) + b"\0" * 32
    section += names
    dirs = [(0, 0)] * 16
    dirs[1] = (va, imports)
    if delayed:
        dirs[13] = (va + imports, delays)
    opt = struct.pack("<H", 0x20B) + b"\0" * 106 + struct.pack("<I", 16) + b"".join(
        struct.pack("<II", *d) for d in dirs)
    head = b"MZ" + b"\0" * 58 + struct.pack("<I", 0x40) + b"PE\0\0" + struct.pack(
        "<HHIIIHH", 0x8664, 1, 0, 0, 0, len(opt), 0x2022) + opt
    head += b".idata\0\0" + struct.pack("<IIIIIIHHI", len(section), va, len(section), raw, 0, 0, 0, 0, 0)
    return head.ljust(raw, b"\0") + section


def macho(dylibs, own="@rpath/libself.dylib"):
    """A minimal 64-bit Mach-O dylib (its own LC_ID_DYLIB first) loading DYLIBS."""
    def cmd(code, name):
        body = name.encode() + b"\0"
        size = (24 + len(body) + 7) // 8 * 8
        return struct.pack("<IIIIII", code, size, 24, 0, 0, 0) + body.ljust(size - 24, b"\0")
    cmds = cmd(0xD, own) + b"".join(cmd(0xC, d) for d in dylibs)
    return struct.pack("<IiiIIIII", 0xFEEDFACF, 0x0100000C, 0, 6, len(dylibs) + 1, len(cmds), 0, 0) + cmds


def run_check(now, upstream, android=None):
    """main(--check) with the sources replaced: (exit status, stdout, stderr)."""
    out, err = io.StringIO(), io.StringIO()
    with mock.patch.object(bv, "current", return_value=now), \
            mock.patch.object(bv, "flatpak_upstream", return_value=upstream), \
            mock.patch.object(bv, "android_upstream", return_value=android or bv.android_pins()), \
            mock.patch.object(sys, "argv", ["bundled-versions.py", "--check"]), \
            contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
        status = bv.main()
    return status, out.getvalue(), err.getvalue()


class BaselineTest(unittest.TestCase):
    def test_baseline_records_exactly_the_tracked_packages(self):
        self.assertEqual(set(bv.read_baseline()), tracked())

    def test_every_android_release_is_tracked(self):
        # But not a git commit without one, and not the stub that stands in for gettext.
        wraps = {w.stem for w in bv.ANDROID_WRAPS.glob("*.wrap")
                 if "source_hash" in w.read_text() or "# Release" in w.read_text()}
        self.assertEqual(wraps - {"proxy-libintl"}, bv.ANDROID.keys() - {"openssl"})

    def test_appimage_freerdp_is_the_flatpak_pin(self):
        # The AppImage builds the Flatpak's FreeRDP: Debian's isn't tracked any more.
        self.assertIn("freerdp", bv.FLATPAK)
        self.assertFalse([p for p in bv.DEBIAN if "freerdp" in p or "winpr" in p])


class CheckTest(unittest.TestCase):
    def setUp(self):
        self.now = everything_now()
        self.upstream = bv.flatpak_pins()

    def test_no_changes(self):
        status, out, _ = run_check(self.now, self.upstream)
        self.assertEqual(status, 0)
        self.assertIn("No changes", out)

    def test_a_moved_package_is_reported(self):
        self.now[("debian", "libva2")] = "2.99.0-1"
        status, out, _ = run_check(self.now, self.upstream)
        self.assertEqual(status, 3)
        self.assertIn("| `libva2` | Debian 13 (AppImage) |", out)
        self.assertIn("2.99.0-1", out)

    def test_a_newer_upstream_freerdp_names_both_pinned_packages(self):
        self.upstream["freerdp"] = "99.0.0"
        status, out, _ = run_check(self.now, self.upstream)
        self.assertEqual(status, 3)
        self.assertIn("| `freerdp` | Flatpak, AppImage and Android (pinned in the Flatpak manifest) |", out)

    def test_a_newer_library_for_android_is_reported(self):
        status, out, _ = run_check(self.now, self.upstream, {**bv.android_pins(), "openssl": "99.0.0"})
        self.assertEqual(status, 3)
        self.assertIn("| `openssl` | Android", out)
        self.assertEqual(out.count("| `"), 1)

    def test_a_package_a_source_no_longer_lists_stops_the_check(self):
        del self.now[("homebrew", "openssl@4")]
        status, out, err = run_check(self.now, self.upstream)
        self.assertEqual(status, 2)
        self.assertEqual(out, "")
        self.assertIn("openssl@4 (Homebrew (macOS))", err)


class ClosureTest(unittest.TestCase):
    def test_elf_needed(self):
        self.assertEqual(bv.elf_needed(elf(["libopus.so.0", "libc.so.6"])), ["libopus.so.0", "libc.so.6"])

    def test_elf_needed_of_this_python(self):
        data = Path(sys.executable).resolve().read_bytes()
        if data[:4] != b"\x7fELF":
            self.skipTest("not an ELF system")
        self.assertTrue(any(n.startswith("libc.so") for n in bv.elf_needed(data)))

    def test_pe_imports_and_delay_imports(self):
        self.assertEqual(bv.pe_imports(pe(["libz-1.dll", "KERNEL32.dll"], ["libcjson-1.dll"])),
                         ["libz-1.dll", "KERNEL32.dll", "libcjson-1.dll"])

    def test_macho_dylibs_skip_the_own_install_name(self):
        self.assertEqual(bv.macho_dylibs(macho(["@executable_path/../Frameworks/libopus.0.dylib",
                                                "/usr/lib/libSystem.B.dylib"])),
                         ["@executable_path/../Frameworks/libopus.0.dylib", "/usr/lib/libSystem.B.dylib"])

    def bundle(self, needed, listing):
        top = Path(tempfile.mkdtemp(prefix="transom-closure-test."))
        self.addCleanup(shutil.rmtree, top)
        (top / "usr/lib").mkdir(parents=True)
        (top / "usr/lib/libwinpr3.so.3").write_bytes(elf(needed))
        for so in ("libopus.so.0", "libnew.so.1", "libk5crypto.so.3"):
            (top / "usr/lib" / so).write_bytes(elf([]))
        (top / "usr/share/doc/transom").mkdir(parents=True)
        (top / "usr/share/doc/transom/BUNDLED-PACKAGES.txt").write_text(listing)
        return top

    LISTING = """Transom 0.1.3 AppImage (x86_64): bundled libraries
==================================================

Every library ... from one of the Debian 13 packages after it.

freerdp 3.34.2 (built from source)
  Bundled: usr/lib/libwinpr3.so.3

libopus0 1.5.2-2
  Copyright: licenses/libopus0/copyright
  Bundled: usr/lib/libopus.so.0

libnew1:amd64 1.0-1
  Bundled: usr/lib/libnew.so.1, usr/share/icons/x/ (data files)

libk5crypto3 1.21.3-5
  Bundled: usr/lib/libk5crypto.so.3
"""

    def closure(self, needed):
        out, err = io.StringIO(), io.StringIO()
        with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
            status = bv.check_closure("debian", self.bundle(needed, self.LISTING))
        return status, out.getvalue(), err.getvalue()

    def test_bundled_packages_maps_files(self):
        owner = bv.bundled_packages(self.LISTING, "debian")
        self.assertEqual(owner["usr/lib/libnew.so.1"], "libnew1")
        self.assertEqual(owner["usr/lib/libwinpr3.so.3"], "freerdp")
        self.assertNotIn("usr/share/icons/x/ (data files)", owner)
        win = bv.bundled_packages("mingw-w64-clang-aarch64-cjson 1.7.19-1\n  Bundled: bin/libcjson-1.dll\n", "msys2")
        self.assertEqual(win, {"bin/libcjson-1.dll": "cjson"})

    def test_tracked_and_untracked_links_pass(self):
        status, out, _ = self.closure(["libopus.so.0", "libk5crypto.so.3", "libc.so.6"])
        self.assertEqual(status, 0)
        self.assertIn("libopus0 (tracked)", out)
        self.assertIn("libk5crypto3 (untracked: built from krb5", out)
        self.assertNotIn("libc", out.replace("libcrypto", ""))  # a host library: not bundled

    def test_a_linked_library_nobody_listed_fails(self):
        status, out, err = self.closure(["libopus.so.0", "libnew.so.1"])
        self.assertEqual(status, 1)
        self.assertIn("libnew1 (NOT LISTED)", out)
        self.assertIn("link libnew1, which", err)

    def test_every_untracked_package_says_why_and_isnt_tracked_too(self):
        for source, lst in (("debian", bv.DEBIAN), ("msys2", bv.MSYS2), ("homebrew", bv.HOMEBREW)):
            for pkg, reason in bv.UNTRACKED[source].items():
                self.assertNotIn(pkg, lst, f"{source} {pkg}")
                self.assertTrue(reason.strip(), f"{source} {pkg}")


if __name__ == "__main__":
    unittest.main()
