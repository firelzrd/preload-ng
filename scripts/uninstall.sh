#!/bin/sh
# Thin wrapper: `cargo xtask uninstall`.
#
# The removal list, the `disable --now` call, and the `--purge` confirmation are
# implemented in crates/xtask/src/uninstall.rs and tested in
# crates/xtask/tests/uninstall_paths.rs. This file adds no policy of its own,
# and in particular contains no `rm`, no `rm -rf`, and no deletion of
# /var/lib/preload-ng: the learned database is only ever deleted by `--purge`,
# after the word `purge` is typed. See docs/packaging.md.
set -eu

if ! command -v cargo >/dev/null 2>&1; then
    echo "uninstall.sh: cargo not found." >&2
    exit 1
fi

cd "$(dirname "$0")/.."

exec cargo run --release -p xtask -- uninstall "$@"
