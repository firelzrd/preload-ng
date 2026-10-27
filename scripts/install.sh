#!/bin/sh
# Thin wrapper: `cargo xtask install`.
#
# Everything (systemd detection, the downgrade guard, the unit audit, the
# state-path warning, the config policy) is implemented in Rust in
# crates/xtask/src/install.rs and is covered by
# crates/xtask/tests/{unit_audit,version_guard,uninstall_paths}.rs. This file
# exists so that a human who types `scripts/install.sh` lands on the same code
# path as `cargo xtask install`, with no second implementation to keep in sync.
#
# Nothing here enables or starts the daemon. See docs/packaging.md.
set -eu

if ! command -v cargo >/dev/null 2>&1; then
    echo "install.sh: cargo not found; install Rust first (docs/packaging.md)." >&2
    exit 1
fi

# xtask builds itself from the repository, so run from the repository root.
cd "$(dirname "$0")/.."

if [ ! -x target/release/cli ]; then
    echo "install.sh: no built daemon. Run: cargo build --release -p cli" >&2
    echo "  (cargo xtask install refuses to install an unbuilt daemon on purpose.)" >&2
    exit 1
fi

exec cargo run --release -p xtask -- install "$@"
