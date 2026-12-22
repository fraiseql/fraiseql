#!/usr/bin/env bash
# tracker_ids_test.sh — the red capability of tools/check-tracker-ids.py.
#
# Run directly:  bash tools/tests/tracker_ids_test.sh
#
# The fixture under tools/tests/tracker_ids/ holds each shape the gate must report (a
# comment, a string, a doc page, a tool, a line after a test item) and the twin beside it
# that it must not (a test file, an integration test, a test-support crate, a Python
# test, a `#[cfg(test)]` item, a near miss). The gate must report exactly the lines in
# expected.txt, fail on them, and pass once they are gone.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/../.." && pwd)"
GATE="$REPO_ROOT/tools/check-tracker-ids.py"
FIXTURE="$SCRIPT_DIR/tracker_ids"

failures=0
WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT

# Runs the gate on $1; sets `out` and `rc`.
run() {
    rc=0
    out="$(TRACKER_IDS_ROOT="$1" python3 "$GATE" 2>&1)" || rc=$?
}

reported() {
    sed -nE 's/^  ([^ ]+:[0-9]+): carries .*/\1/p' <<<"$1" | sort
}

expect() {
    local name="$1" want="$2" got="$3"
    if [ "$got" = "$want" ]; then
        echo "  ok   $name"
    else
        echo "  FAIL $name"
        diff <(echo "$want") <(echo "$got") | sed 's/^/       /' || true
        failures=$((failures + 1))
    fi
}

echo "tracker identifiers gate:"

run "$FIXTURE"
expect "the fixture fails" "1" "$rc"
expect "it reports exactly expected.txt" "$(sort "$FIXTURE/expected.txt")" "$(reported "$out")"

# The `#[cfg(test)]` item is skipped by position: the same item without the attribute is
# reported.
cp -r "$FIXTURE" "$WORK/untested"
sed -i 's/#\[cfg(test)\]/#[cfg(feature = "demo")]/' "$WORK/untested/crates/demo/src/lib.rs"
run "$WORK/untested"
expect "an item that is not a test is reported" \
    "$(printf '%s\n' "$(cat "$FIXTURE/expected.txt")" "crates/demo/src/lib.rs:11" | sort)" \
    "$(reported "$out")"

# With every reported line rewritten, the gate passes.
cp -r "$FIXTURE" "$WORK/clean"
while IFS=: read -r file line; do
    sed -i "${line}s|.*|// rewritten|" "$WORK/clean/$file"
done <"$FIXTURE/expected.txt"
run "$WORK/clean"
expect "the rewritten fixture passes" "0" "$rc"
expect "and says how many files it read" "tracker identifiers: ok (3 files)" "$out"

if [ "$failures" -ne 0 ]; then
    echo "tracker identifiers gate: $failures check(s) FAILED"
    exit 1
fi
echo "tracker identifiers gate: all checks passed"
