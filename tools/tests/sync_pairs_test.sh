#!/usr/bin/env bash
# sync_pairs_test.sh — the red capability of tools/check-sync-pairs.py.
#
# Each case copies the Makefile and .dagger/*.go into a scratch tree, changes one thing,
# and runs the gate there. One mutation per pair, on either side: a build profile, a
# feature, a binary. For the command pair, a changed value on either side and either side
# back to its own copy. Then a SYNC: line no pair covers, and a pair whose Makefile target
# runs no build. The unchanged copy must pass, so a RED is the mutation's.
set -uo pipefail

repo_root="$(cd "$(dirname "$0")/../.." && pwd)"
gate="${repo_root}/tools/check-sync-pairs.py"
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT

failures=0
cases=0
pass() { echo "  ok   $1"; }
fail() { echo "  FAIL $1"; failures=$((failures + 1)); sed 's/^/       /' "${tmp}/out"; }

new_case() {
  root="${tmp}/$1"
  mkdir -p "${root}/.dagger"
  cp "${repo_root}/Makefile" "${root}/Makefile"
  cp "${repo_root}"/.dagger/*.go "${root}/.dagger/"
}

# mutate <file> <python expression over s>: the file is rewritten, and must change.
mutate() {
  python3 - "${root}/$1" "$2" <<'PY' || { echo "  FAIL mutation did not apply: $1"; exit 1; }
import sys
p, expr = sys.argv[1], sys.argv[2]
s = open(p).read()
t = eval(expr, {"s": s})
assert t != s, "unchanged"
open(p, "w").write(t)
PY
}

# expect <rc> <substring> <description>
expect() {
  cases=$((cases + 1))
  SYNC_PAIRS_ROOT="$root" python3 "$gate" > "${tmp}/out" 2>&1
  local rc=$?
  if [[ "$rc" -eq "$1" ]] && grep -qF -- "$2" "${tmp}/out"; then pass "$3"; else fail "$3 (rc=$rc, want $1, '$2')"; fi
}

echo "check-sync-pairs.py:"

new_case clean
expect 0 "OK: every SYNC pair builds the same" "the tree as it is passes"

new_case gj-release
mutate Makefile 's.replace("oracle-graphql-js-bins:\n\t@cargo build -p fraiseql-cli", "oracle-graphql-js-bins:\n\t@cargo build --release -p fraiseql-cli", 1)'
expect 1 "graphql-js oracle: .dagger/main.go smokeBinaries and Makefile oracle-graphql-js-bins build different things" "graphql-js: a release build in the Makefile"

new_case gj-bin
mutate .dagger/main.go 's.replace("\"cargo build -p fraiseql-server --bin fraiseql-server\",", "\"cargo build -p fraiseql-server --bin fraiseql-server-other\",", 1)'
expect 1 "graphql-js oracle: .dagger/main.go smokeBinaries" "graphql-js: another binary in the Dagger leg"

new_case tr-feature
mutate .dagger/oracle.go 's.replace("const transportsOracleFeatures = \"cli,rest,grpc,mcp,arrow,observers\"", "const transportsOracleFeatures = \"cli,rest,grpc,mcp,observers\"", 1)'
expect 1 "transports oracle: .dagger/oracle.go transportsOracleBinaries and Makefile oracle-transports-server build different things" "transports: a feature dropped from the Dagger constant"

new_case tr-release
mutate Makefile 's.replace("oracle-transports-server:\n\t@cargo build -p fraiseql-cli", "oracle-transports-server:\n\t@cargo build --release -p fraiseql-cli", 1)'
expect 1 "transports oracle: .dagger/oracle.go transportsOracleBinaries" "transports: a release build in the Makefile"

new_case cc-feature
mutate Makefile 's.replace("ORACLE_CONCURRENCY_FEATURES := cli,observers", "ORACLE_CONCURRENCY_FEATURES := cli,observers,rest", 1)'
expect 1 "concurrency oracle: .dagger/oracle_concurrency.go concurrencyOracleBinaries and Makefile oracle-concurrency-server build different things" "concurrency: a feature added to the Makefile variable"

new_case cc-nobuild
mutate Makefile 's.replace("oracle-concurrency-server:\n\t@cargo build -p fraiseql-cli --bin fraiseql-cli\n\t@cargo build -p fraiseql-server --bin fraiseql-server --features $(ORACLE_CONCURRENCY_FEATURES)\n", "oracle-concurrency-server:\n", 1)'
expect 1 "concurrency oracle: no cargo build in the Makefile target" "concurrency: a Makefile target that builds nothing"

new_case st-go-const
mutate .dagger/oracle.go 's.replace("const collectFieldsCheck = \"npm ci --no-audit --no-fund --ignore-scripts", "const collectFieldsCheck = \"npm ci --no-audit --no-fund", 1)'
expect 1 "selection-tree oracle: .dagger/oracle.go collectFieldsCheck and Makefile COLLECT_FIELDS_CHECK hold different commands" "selection tree: the Dagger constant drops a flag"

new_case st-make-var
mutate Makefile 's.replace("COLLECT_FIELDS_CHECK := npm ci", "COLLECT_FIELDS_CHECK := npm install", 1)'
expect 1 "selection-tree oracle: .dagger/oracle.go collectFieldsCheck and Makefile COLLECT_FIELDS_CHECK hold different commands" "selection tree: the Makefile variable runs another command"

new_case st-make-inline
mutate Makefile 's.replace("\t@cd tools/oracle/collect-fields && $(COLLECT_FIELDS_CHECK)\n", "\t@cd tools/oracle/collect-fields && node generate.mjs --check\n", 1)'
expect 1 "selection-tree oracle: Makefile oracle-collect-fields-check does not run \$(COLLECT_FIELDS_CHECK)" "selection tree: the Makefile target goes back to its own copy"

new_case st-go-inline
mutate .dagger/oracle.go 's.replace("node --version && \" + collectFieldsCheck + \")\",", "node --version && node generate.mjs --check)\",", 1)'
expect 1 "selection-tree oracle: .dagger/oracle.go GraphqlJsOracle does not run collectFieldsCheck" "selection tree: the Dagger step goes back to its own copy"

new_case uncovered
mutate Makefile 's + "\n# SYNC: somethingElse in .dagger/main.go.\n"'
expect 1 "a SYNC: line no pair in check-sync-pairs.py covers" "a SYNC: line no pair covers"

echo
if [[ "$failures" -ne 0 ]]; then
  echo "❌ ${failures} of ${cases} cases failed"
  exit 1
fi
echo "✅ all ${cases} cases passed"
