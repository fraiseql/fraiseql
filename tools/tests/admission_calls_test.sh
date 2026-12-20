#!/usr/bin/env bash
# admission_calls_test.sh — the red capability of tools/check-admission-calls.py.
#
# Run directly:  bash tools/tests/admission_calls_test.sh
#
# The fixture under tools/tests/admission_calls/ holds each shape the gate must report and
# the twin beside it that it must not: a comment or a string naming a site, a write of the
# header, another header, a `use` line, a test file, a test item, a test-support crate. The
# gate must report exactly the sites in expected.txt. The server's
# `admission_calls_guard_tests` checks its `syn` reading against the same file.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/../.." && pwd)"
GATE="$REPO_ROOT/tools/check-admission-calls.py"
FIXTURE="$SCRIPT_DIR/admission_calls"

failures=0
WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT

run() {
    local rc=0
    out="$(ADMISSION_CALLS_ROOT="$1" python3 "$GATE" 2>&1)" || rc=$?
    return "$rc"
}

# The gate's report as `file | function | site` rows, and `stale | ...` for a stale row.
reported() {
    sed -nE \
        -e 's/^  ([^:]+):[0-9]+: `([^`]+)` reads `([^`]+)`.*/\1 | \2 | \3/p' \
        -e 's/^  admission-calls\.allow:[0-9]+: `([^`]+)` in (.+) no longer reads `([^`]+)`.*/stale | \2 | \1 | \3/p' \
        <<<"$1" | sort
}

expect() {
    local name="$1" want="$2" got="$3"
    if [ "$got" = "$want" ]; then
        echo "  ok   $name"
    else
        echo "  FAIL $name: want $want, got $got"
        sed 's/^/       /' <<<"$out"
        failures=$((failures + 1))
    fi
}

echo "check-admission-calls.py:"

rc=0
run "$FIXTURE" || rc=$?
expect "the fixture fails" 1 "$rc"
if diff <(sort "$FIXTURE/expected.txt") <(reported "$out") >"$WORK/diff"; then
    expect "it reports exactly the sites expected.txt names" same same
else
    expect "it reports exactly the sites expected.txt names" same "$(cat "$WORK/diff")"
fi

# Listing every reported site, and dropping the stale row, turns the fixture green.
cp -r "$FIXTURE" "$WORK/listed"
grep -v '| gone |' "$FIXTURE/admission-calls.allow" >"$WORK/listed/admission-calls.allow"
grep -v '^stale' "$FIXTURE/expected.txt" |
    sed -E 's/^(.*) \| (.*) \| (.*)$/site | \1 | \2 | \3 | listed by the test, with a reason long enough/' \
        >>"$WORK/listed/admission-calls.allow"
rc=0
run "$WORK/listed" || rc=$?
expect "every site listed, none stale: green" 0 "$rc"

# A row without a reason fails.
sed -E 's/\| presence only, listed with why it may$/| short/' "$WORK/listed/admission-calls.allow" \
    >"$WORK/listed/allow.tmp"
mv "$WORK/listed/allow.tmp" "$WORK/listed/admission-calls.allow"
rc=0
run "$WORK/listed" || rc=$?
expect "a row without a reason fails" 1 "$rc"

if [ "$failures" -ne 0 ]; then
    echo "FAIL: ${failures} check-admission-calls.py assertion(s) failed"
    exit 1
fi
echo "OK: check-admission-calls.py reports each site expected.txt names, and none of their twins."
