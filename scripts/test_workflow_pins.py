#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Offline tests of the workflows' supply-chain rules: every action is pinned by commit
SHA, every checkout drops its token, and every container is pinned by digest
(scripts/container-pins.py, whose --check and --update are tested here too)."""

import contextlib
import datetime
import importlib.util
import io
import re
import shutil
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

sys.dont_write_bytecode = True  # no scripts/__pycache__ left behind
spec = importlib.util.spec_from_file_location(
    "container_pins", Path(__file__).resolve().parent / "container-pins.py")
cp = importlib.util.module_from_spec(spec)
spec.loader.exec_module(cp)


def steps(text, action):
    """The text of every step that uses ACTION: its line and the more-indented ones."""
    lines = text.splitlines()
    out = []
    for i, line in enumerate(lines):
        m = re.match(r"^(\s*)- uses: " + re.escape(action) + "@", line)
        if not m:
            continue
        indent = len(m.group(1))
        block = [line]
        for nxt in lines[i + 1:]:
            if nxt.strip() and len(nxt) - len(nxt.lstrip()) <= indent:
                break
            block.append(nxt)
        out.append("\n".join(block))
    return out


class WorkflowRulesTest(unittest.TestCase):
    def test_every_action_is_pinned_by_commit_sha(self):
        for path in cp.workflow_files():
            for n, line in enumerate(path.read_text().splitlines(), 1):
                m = re.match(r"^\s*(?:-\s+)?uses:\s+(\S+)", line)
                if m and not m.group(1).startswith("./"):
                    self.assertRegex(m.group(1), r"^[\w.-]+/[\w./-]+@[0-9a-f]{40}$", f"{path.name}:{n}")

    def test_every_checkout_drops_the_token(self):
        found = 0
        for path in cp.workflow_files():
            for step in steps(path.read_text(), "actions/checkout"):
                found += 1
                self.assertRegex(step, r"\n\s+persist-credentials: false\b", f"{path.name}:\n{step}")
        self.assertGreater(found, 0)

    def test_every_container_is_pinned_by_digest(self):
        pins = cp.read_pins()  # raises PinError for an unpinned or malformed one
        self.assertGreater(len(pins), 0)
        cp.grouped(pins)  # raises PinError if a tag is pinned to two digests


class ContainerPinsTest(unittest.TestCase):
    D1, D2 = "1" * 64, "2" * 64

    def setUp(self):
        self.dir = Path(tempfile.mkdtemp(prefix="transom-pins-test."))
        self.addCleanup(shutil.rmtree, self.dir)
        (self.dir / "a.yml").write_text(
            "jobs:\n  x:\n    container: debian:trixie@sha256:" + self.D1 + " # trixie, 2026-01-01\n"
            "  y:\n    container:\n      image: ghcr.io/o/i:t-1@sha256:" + self.D1 + " # t-1, 2026-01-05\n"
            "      options: --privileged\n")
        (self.dir / "b.yml").write_text(
            "jobs:\n  z:\n    container: debian:trixie@sha256:" + self.D1 + " # trixie, 2026-01-03\n")
        patcher = mock.patch.object(cp, "WORKFLOWS", self.dir)
        patcher.start()
        self.addCleanup(patcher.stop)

    def run_main(self, mode, now, today):
        out, err = io.StringIO(), io.StringIO()
        with mock.patch.object(cp, "current_digest", lambda n, t: now[(n, t)]), \
                mock.patch.object(cp.datetime, "date", wraps=datetime.date) as date, \
                mock.patch.object(sys, "argv", ["container-pins.py", mode]), \
                contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
            date.today.return_value = today
            status = cp.main()
        return status, out.getvalue(), err.getvalue()

    def test_reads_inline_and_mapping_pins(self):
        names = sorted((m.group("name"), m.group("tag")) for _, _, m in cp.read_pins())
        self.assertEqual(names, [("debian", "trixie"), ("debian", "trixie"), ("ghcr.io/o/i", "t-1")])

    def test_unpinned_image_is_refused(self):
        (self.dir / "c.yml").write_text("jobs:\n  x:\n    container: fedora:latest\n")
        with self.assertRaises(cp.PinError):
            cp.read_pins()

    def test_comment_must_name_the_tag(self):
        (self.dir / "c.yml").write_text(
            "jobs:\n  x:\n    container: fedora:45@sha256:" + self.D1 + " # 44, 2026-01-01\n")
        with self.assertRaises(cp.PinError):
            cp.read_pins()

    def test_one_tag_pinned_to_two_digests_is_refused(self):
        (self.dir / "c.yml").write_text(
            "jobs:\n  x:\n    container: debian:trixie@sha256:" + self.D2 + " # trixie, 2026-01-01\n")
        with self.assertRaises(cp.PinError):
            cp.grouped(cp.read_pins())

    def test_no_change(self):
        now = {("debian", "trixie"): "sha256:" + self.D1, ("ghcr.io/o/i", "t-1"): "sha256:" + self.D1}
        status, out, _ = self.run_main("--check", now, datetime.date(2026, 2, 1))
        self.assertEqual(status, 0)
        self.assertIn("No pinned container tag has moved", out)

    def test_a_moved_tag_is_reported_once_the_pin_is_old_enough(self):
        now = {("debian", "trixie"): "sha256:" + self.D2, ("ghcr.io/o/i", "t-1"): "sha256:" + self.D1}
        pinned = datetime.date(2026, 1, 1)  # the older of debian:trixie's two pin dates
        old_enough = pinned + datetime.timedelta(days=cp.MIN_AGE_DAYS)
        status, out, _ = self.run_main("--check", now, old_enough)
        self.assertEqual(status, 3)
        self.assertIn("| `debian:trixie` | `sha256:111111111111…` | 2026-01-01 |", out)
        self.assertIn("sha256:" + self.D2, out)
        # Within MIN_AGE_DAYS of the (oldest) pin date: noted, not reported.
        status, out, _ = self.run_main("--check", now, old_enough - datetime.timedelta(days=1))
        self.assertEqual(status, 0)
        self.assertIn("`debian:trixie`", out)

    def test_update_repins_every_reference_of_a_moved_tag(self):
        now = {("debian", "trixie"): "sha256:" + self.D2, ("ghcr.io/o/i", "t-1"): "sha256:" + self.D1}
        status, out, _ = self.run_main("--update", now, datetime.date(2026, 2, 1))
        self.assertEqual(status, 0)
        self.assertIn("re-pinned 2", out)
        a = (self.dir / "a.yml").read_text()
        self.assertIn("container: debian:trixie@sha256:" + self.D2 + " # trixie, 2026-02-01\n", a)
        self.assertIn("image: ghcr.io/o/i:t-1@sha256:" + self.D1 + " # t-1, 2026-01-05\n", a)
        self.assertIn("      options: --privileged\n", a)
        self.assertIn(self.D2, (self.dir / "b.yml").read_text())

    def test_registry_names(self):
        self.assertEqual(cp.split_name("debian"), ("registry-1.docker.io", "library/debian"))
        self.assertEqual(cp.split_name("o/i"), ("registry-1.docker.io", "o/i"))
        self.assertEqual(cp.split_name("registry.fedoraproject.org/fedora"),
                         ("registry.fedoraproject.org", "fedora"))
        self.assertEqual(cp.split_name("ghcr.io/flathub-infra/flatpak-github-actions"),
                         ("ghcr.io", "flathub-infra/flatpak-github-actions"))


if __name__ == "__main__":
    unittest.main()
