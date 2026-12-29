#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Run before every commit (PLAN.md §9): fmt, clippy -D warnings, tests, cargo-deny
# (with deny.toml's allow-list of crates whose build scripts run), the allow-list of
# proc-macro crates, and that the generated Rust crate licence file matches Cargo.lock.
#
#   scripts/verify.sh          # whole workspace (needs FreeRDP 3 + GTK 4 dev files)
#   scripts/verify.sh --core   # only transom-view-core (no system deps; used on macOS/Windows CI)
set -euo pipefail
cd "$(dirname "$0")/.."

if [[ "${1:-}" == "--core" ]]; then
    pkgs=(-p transom-view-core)
else
    pkgs=(--workspace)
fi

step() { printf '\n==> %s\n' "$*"; }

step "rustfmt"
cargo fmt --all -- --check

step "clippy"
cargo clippy "${pkgs[@]}" --all-targets --locked -- -D warnings

step "tests"
cargo test "${pkgs[@]}" --locked

if command -v cargo-deny >/dev/null 2>&1; then
    step "cargo-deny"
    cargo deny --locked check
else
    echo "warning: cargo-deny not installed (cargo install --locked cargo-deny); skipping" >&2
fi

step "proc-macro crates (scripts/build-time-crates.py)"
python3 -I scripts/build-time-crates.py

if command -v cargo-about >/dev/null 2>&1; then
    step "Rust crate licences (build-aux/packaging/RUST-CRATE-LICENSES.txt)"
    scripts/gen-licenses.sh --check
else
    echo "warning: cargo-about not installed (cargo install --locked cargo-about --version 0.9.3 --features cli); skipping the crate licence check" >&2
fi

step "script tests"
python3 -I scripts/test_release_check.py
python3 -I scripts/test_unsafe_inventory.py
python3 -I scripts/test_bundled_versions.py
python3 -I scripts/test_workflow_pins.py

step "unsafe sites justified (docs/unsafe-review.md)"
summary=$(python3 -I scripts/unsafe-inventory.py crates/transom-view-freerdp crates/transom-android crates/transom-view-sandbox crates/transom-view-win32 | tail -1)
echo "$summary"
[[ $summary == *"; 0 without"* ]] || {
    echo "every unsafe site needs its own SAFETY note: run scripts/unsafe-inventory.py for the ones marked !" >&2
    exit 1
}

if [[ "${1:-}" != "--core" ]]; then
    # The helper applies its sandbox, then tries what it must refuse, against a fake
    # home folder and session bus (Linux and macOS). On Linux it fails on a kernel
    # without landlock.
    step "the engine helper's sandbox (scripts/sandbox-check.py)"
    cargo build -p transom-engine --locked
    python3 -I scripts/sandbox-check.py target/debug/transom-engine --sandbox-selftest

    step "flatpak cargo sources"
    python3 -I build-aux/flatpak/cargo-sources.py Cargo.lock \
        | diff -q build-aux/flatpak/cargo-sources.json - >/dev/null \
        || { echo "build-aux/flatpak/cargo-sources.json is stale: run build-aux/flatpak/cargo-sources.py Cargo.lock > build-aux/flatpak/cargo-sources.json" >&2; exit 1; }
fi

step "ok"
