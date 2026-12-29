#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Check that a program's sandbox keeps it out of the home folder and off the session
bus, and stops it tracing (on macOS, signalling) its parent.

The RDP engine's helper process applies transom-view-sandbox to itself before it
connects (docs/security.md, "The helper's sandbox"). In its self-test mode a program
applies the same policy, then tries what the sandbox must refuse and prints one line
per check (crates/transom-view-sandbox/src/linux/selftest.rs, and macos/selftest.rs).
This script starts the program with:
- HOME set to a new folder holding a file, which must stay unreadable;
- XDG_RUNTIME_DIR set to a new folder with a socket named "bus" listening, and
  DBUS_SESSION_BUS_ADDRESS pointing at it: connecting must fail;
- a TCP listener on 127.0.0.1, which must accept a connection;
and fails unless the program exits 0, prints no FAIL line, and ran those checks. On
macOS it also requires the keychain's mach service (com.apple.SecurityServer) to have
been refused.

  scripts/sandbox-check.py                             # the crate's example program
  scripts/sandbox-check.py PROGRAM [ARG...]            # e.g. the helper, --sandbox-selftest

Without PROGRAM it runs target/debug/examples/sandbox-selftest, built with
`cargo build -p transom-view-sandbox --example sandbox-selftest`. Linux and macOS; on
Linux the check fails on a kernel without landlock, since nothing else keeps a file
closed.
"""
import os
import socket
import subprocess
import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
EXAMPLE = ROOT / "target" / "debug" / "examples" / "sandbox-selftest"


def run(command):
    with tempfile.TemporaryDirectory(prefix="transom-sandbox-check-") as tmp:
        tmp = Path(tmp)
        home = tmp / "home"
        runtime = tmp / "runtime"
        home.mkdir()
        runtime.mkdir(mode=0o700)
        secret = home / "secret"
        secret.write_text("not for the helper\n")
        bus_path = runtime / "bus"

        with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as bus, \
                socket.socket(socket.AF_INET, socket.SOCK_STREAM) as tcp:
            bus.bind(str(bus_path))
            bus.listen()
            tcp.bind(("127.0.0.1", 0))
            tcp.listen()
            tcp_addr = "127.0.0.1:%d" % tcp.getsockname()[1]

            env = dict(os.environ)
            env.update(HOME=str(home), XDG_RUNTIME_DIR=str(runtime),
                       DBUS_SESSION_BUS_ADDRESS=f"unix:path={bus_path}")
            args = command + ["--home", str(home), "--deny-read", str(secret),
                              "--deny-socket", str(bus_path), "--tcp", tcp_addr]
            # On macOS in a session (and process group) of its own, as the app starts
            # the helper: Seatbelt lets a process read the arguments of one in its own
            # group.
            result = subprocess.run(args, env=env, stdin=subprocess.DEVNULL,
                                    stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
                                    text=True, timeout=60, check=False,
                                    start_new_session=sys.platform == "darwin")
        print(result.stdout, end="")

        lines = result.stdout.splitlines()
        problems = [line for line in lines if line.startswith("FAIL")]
        # Each must have run and passed: a check that was skipped proves nothing.
        required = [f"list {home}:", f"read {secret}:", f"connect to {bus_path}:",
                    f"connect to {tcp_addr} (TCP):"]
        if sys.platform == "darwin":
            required += ["signal the parent", "mach-lookup com.apple.SecurityServer"]
        else:
            required += ["ptrace the parent"]
        for name in required:
            if not any(line.startswith("ok") and name in line for line in lines):
                problems.append(f"no passing check for {name.rstrip(':')}")
        if result.returncode != 0:
            problems.append(f"{command[0]} exited with {result.returncode}")
        return problems


def main():
    command = sys.argv[1:] or [str(EXAMPLE)]
    if not (sys.platform.startswith("linux") or sys.platform == "darwin"):
        print("sandbox-check: the sandbox is for Linux and macOS", file=sys.stderr)
        return 2
    if not Path(command[0]).exists():
        print(f"sandbox-check: {command[0]} not found (cargo build -p transom-view-sandbox "
              "--example sandbox-selftest)", file=sys.stderr)
        return 2
    problems = run(command)
    for p in problems:
        print(f"sandbox-check: {p}", file=sys.stderr)
    if problems:
        return 1
    print("sandbox-check: ok")
    return 0


if __name__ == "__main__":
    sys.exit(main())
