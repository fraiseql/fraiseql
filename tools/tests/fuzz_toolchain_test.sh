#!/usr/bin/env bash
# Unit tests for tools/check-fuzz-toolchain.py.
#
# Run directly:  bash tools/tests/fuzz_toolchain_test.sh
# Exits non-zero if any assertion fails.
#
# Each case writes a workflow pinning FUZZ_NIGHTLY and a Cargo.toml declaring the
# workspace's rust-version, and checks the gate's verdict.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
GATE="$SCRIPT_DIR/../check-fuzz-toolchain.py"
WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT

TESTS_RUN=0
TESTS_FAILED=0

# tree <dir> <rust-version> <FUZZ_NIGHTLY line...>
tree() {
    local dir="$1" msrv="$2"
    shift 2
    mkdir -p "$dir/.github/workflows"
    printf '[workspace]\nmembers = []\n\n[workspace.package]\nrust-version = "%s"\n' "$msrv" >"$dir/Cargo.toml"
    {
        printf 'env:\n'
        local pin
        for pin in "$@"; do printf '  FUZZ_NIGHTLY: %s\n' "$pin"; done
        printf 'jobs: {}\n'
    } >"$dir/.github/workflows/fuzz.yml"
}

# expect <name> <rc> <needle> <rust-version> <pins...>
expect() {
    local name="$1" want="$2" needle="$3"
    shift 3
    TESTS_RUN=$((TESTS_RUN + 1))
    local dir="$WORK/$TESTS_RUN" out rc=0
    tree "$dir" "$@"
    out="$(FUZZ_TOOLCHAIN_ROOT="$dir" python3 "$GATE" 2>&1)" || rc=$?
    if [[ "$rc" -ne "$want" ]] || ! grep -qF -- "$needle" <<<"$out"; then
        echo "FAIL: $name: rc=$rc (want $want), output:"
        printf '    %s\n' "${out//$'\n'/$'\n'    }"
        TESTS_FAILED=$((TESTS_FAILED + 1))
    else
        echo "ok:   $name"
    fi
}

# The nightly of 2026-07-01 is rustc 1.98: below a workspace at 1.100.
expect "a nightly older than the workspace's rust-version is refused" 1 \
    "is rustc 1.98 at least, and the workspace needs rust-version 1.100.0" \
    1.100.0 nightly-2026-07-01
expect "a nightly past the workspace's rust-version passes" 0 \
    "is rustc 1.102 at least" 1.100.0 nightly-2026-12-01
# 1.98 shipped 2026-08-20; two weeks on, the nightly is 1.100.
expect "the first day the floor reaches the rust-version passes" 0 \
    "is rustc 1.100 at least" 1.100.0 nightly-2026-09-03
expect "the day before it is refused, and the refusal names that first day" 1 \
    "Pin a nightly dated 2026-09-03 or later" 1.100.0 nightly-2026-09-02
expect "a rust-version without a patch number is read" 1 \
    "the workspace needs rust-version 1.100" 1.100 nightly-2026-07-01
expect "a floating nightly is refused" 1 "not a dated nightly-YYYY-MM-DD" \
    1.100.0 nightly
expect "two pins are refused" 1 "sets FUZZ_NIGHTLY 2 times" \
    1.100.0 nightly-2026-12-01 nightly-2026-07-01
expect "no pin is refused" 1 "sets FUZZ_NIGHTLY 0 times" 1.100.0
expect "a rust-version that is not 1.N is refused" 1 "not 1.N[.P]" \
    2 nightly-2026-12-01

echo
echo "$TESTS_RUN case(s), $TESTS_FAILED failed"
[[ "$TESTS_FAILED" -eq 0 ]]
