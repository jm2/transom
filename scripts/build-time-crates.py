#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Fail when a proc-macro crate that isn't allow-listed enters the build.

Proc-macros run on the build machine, with the builder's privileges, like build
scripts. cargo-deny allow-lists build scripts (deny.toml, [bans.build]
allow-build-scripts) but not proc-macros, so this lists those: scripts/verify.sh runs
it. A dependency update that adds a proc-macro fails until it is reviewed and added
to PROC_MACROS, one line, in alphabetical order, without a version.

  scripts/build-time-crates.py   # exit 1 if an unlisted proc-macro is in the graph

The graph is cargo tree's over every target and feature (as cargo-deny's [graph]
all-features), normal, build and dev dependencies alike.
"""
import re
import subprocess
import sys

PROC_MACROS = {
    "futures-macro",
    "glib-macros",
    "gtk4-macros",
    "serde_derive",
    "thiserror-impl",
}

TREE = ["cargo", "tree", "--workspace", "--all-features", "--target", "all", "--prefix", "none",
        "--edges", "normal,build,dev", "--locked"]


def proc_macros(tree_output):
    """The names of the crates cargo tree marks "(proc-macro)"."""
    found = set()
    for line in tree_output.splitlines():
        m = re.match(r"^(\S+) v\S+ .*\(proc-macro\)", line + " ")
        if m:
            found.add(m.group(1))
    return found


def main():
    out = subprocess.run(TREE, capture_output=True, text=True, check=False)
    if out.returncode:
        print(f"build-time-crates: cargo tree failed: {out.stderr.strip()[:500]}", file=sys.stderr)
        return 2
    found = proc_macros(out.stdout)
    unlisted = sorted(found - PROC_MACROS)
    for name in sorted(PROC_MACROS - found):
        print(f"build-time-crates: warning: {name} is no longer in the graph; remove it from "
              "PROC_MACROS", file=sys.stderr)
    if unlisted:
        print("build-time-crates: proc-macro crates not reviewed (they run at build time): "
              + ", ".join(unlisted)
              + ". Read their source, then add them to PROC_MACROS in scripts/build-time-crates.py.",
              file=sys.stderr)
        return 1
    print(f"proc-macros: {len(found)}, all listed")
    return 0


if __name__ == "__main__":
    sys.exit(main())
