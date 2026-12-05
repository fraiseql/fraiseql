#!/usr/bin/env bash
# Clippy in the release profile, where `debug_assertions` is off.
#
# Every other clippy pass is a debug build, so code under `cfg(not(debug_assertions))`
# is never linted there, and neither is a lint whose verdict depends on the profile.
# This runs:
#
#   1. every crate's libraries and binaries, the code a release build ships;
#   2. every target, tests included, of each crate whose sources hold
#      `not(debug_assertions)`: its release-only code may be a test, as fraiseql-wire's
#      refusal of `danger_accept_invalid_certs` is.
#
# The crate list is read from the sources each run, so a crate that adds release-only
# code is covered without editing this file.
#
# Usage:  tools/clippy-release.sh [--dry-run]
#   --dry-run prints the clippy commands instead of running them.
# CLIPPY_RELEASE_ROOT overrides the repository root, for testing.
#
# Exit: 0 clean, 1 a clippy run failed, 2 no crates/ to read.
set -uo pipefail

root="${CLIPPY_RELEASE_ROOT:-$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)}"
cd "$root" || exit 2
dry=0
[ "${1:-}" = "--dry-run" ] && dry=1

if [ ! -d crates ]; then
    echo "✗ no crates/ under $root: nothing to lint" >&2
    exit 2
fi

status=0
run() {
    if [ "$dry" -eq 1 ]; then
        echo "$*"
    else
        bash tools/clippy-config-paths-gate.sh "$@" || status=1
    fi
}

run cargo clippy --release --workspace --all-features --lib --bins -- -D warnings

# The package name of each crate directory holding release-only code.
while IFS= read -r dir; do
    # The `name` of the [package] table: a [[bench]] or [[test]] before it has one too.
    name="$(awk '/^\[/ { in_pkg = ($0 == "[package]") }
                 in_pkg && /^name *= *"/ { sub(/^name *= *"/, ""); sub(/".*/, ""); print; exit }' \
        "crates/$dir/Cargo.toml")"
    if [ -z "$name" ]; then
        echo "✗ crates/$dir holds release-only code but its Cargo.toml names no package" >&2
        status=1
        continue
    fi
    run cargo clippy --release -p "$name" --all-features --all-targets -- -D warnings
done < <(grep -rl --include='*.rs' 'not(debug_assertions)' crates | cut -d/ -f2 | sort -u)

exit "$status"
