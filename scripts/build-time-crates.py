#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Fail when a proc-macro crate that isn't allow-listed enters the build.

Proc-macros run on the build machine, with the builder's privileges, like build
scripts. cargo-deny allow-lists build scripts (deny.toml, [bans.build]
allow-build-scripts) but not proc-macros, so this lists those: scripts/verify.sh runs
it. A dependency update that adds a proc-macro fails until it is reviewed and added
to PROC_MACROS, one line, in alphabetical order, without a version.

  scripts/build-time-crates.py   # exit 1 if an unlisted proc-macro is in the graph

The graph is cargo tree's over every feature and the targets deny.toml's [graph] lists
(as cargo-deny sees it), normal, build and dev dependencies alike.
"""
import pathlib
import re
import subprocess
import sys
import tomllib

PROC_MACROS = {
    "asn1-rs-derive",
    "asn1-rs-impl",
    "async-recursion",
    "curve25519-dalek-derive",
    "der_derive",
    "displaydoc",
    "futures-macro",
    "glib-macros",
    "gtk4-macros",
    "num-derive",
    "serde_derive",
    "thiserror-impl",
    "tokio-macros",
    "tracing-attributes",
    "windows-implement",
    "windows-interface",
    "yoke-derive",
    "zerofrom-derive",
    "zeroize_derive",
    "zerovec-derive",
}

ROOT = pathlib.Path(__file__).resolve().parent.parent


def tree_command():
    """cargo tree over the targets deny.toml checks, so both see the same graph."""
    with open(ROOT / "deny.toml", "rb") as f:
        targets = tomllib.load(f)["graph"]["targets"]
    cmd = ["cargo", "tree", "--workspace", "--all-features", "--prefix", "none",
           "--edges", "normal,build,dev", "--locked"]
    for t in targets:
        cmd += ["--target", t]
    return cmd


def proc_macros(tree_output):
    """The names of the crates cargo tree marks "(proc-macro)"."""
    found = set()
    for line in tree_output.splitlines():
        m = re.match(r"^(\S+) v\S+ .*\(proc-macro\)", line + " ")
        if m:
            found.add(m.group(1))
    return found


def main():
    out = subprocess.run(tree_command(), capture_output=True, text=True, check=False,
                         cwd=ROOT)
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
