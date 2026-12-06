#!/usr/bin/env bash
# check-schema-less-scoring.sh — hold the validators built without a schema to the sites
# that have none to give them.
#
# WHY THIS GATE EXISTS
# --------------------
# The complexity score reads which fields return a list from the schema (`ListShapes`): a
# list written without a page scores the default page it reads, a field that reads one
# object scores 1. A validator built without a schema cannot tell the two apart, so it
# scores every field written without a page as 1: a list of a thousand rows as one row.
# That is the right answer for a tool that holds no schema (`fraiseql cost`, `fraiseql
# explain`, `fraiseql validate-documents` without `--schema`) and for tests, and the
# under-scoring direction anywhere a schema exists. A server or an executor that built
# one by accident would admit what its own limit is there to refuse, and every document
# it reads would still answer correctly, so nothing downstream would notice.
#
# So the schema-less constructors carry the words `without_schema`
# (`RequestValidator::without_schema`, `QueryValidator::without_schema`,
# `estimate_query_cost_without_schema`), and this gate holds every use of those words
# outside a test position to the sites listed below, by count, so a second call in an
# allowed file fails as a call in a new file does.
#
# Test positions are files under `tests/`, `benches/` or `fuzz/`, and files named
# `tests.rs`, `*_tests.rs` or `*_test.rs`. An inline `#[cfg(test)]` module in any other
# file is not one: a call there fails the gate, and belongs in the module's test file.
# Comment lines are not read.
#
# Files are found with `find`, not `git ls-files`: the Dagger ShellGates leg copies the
# source without `.git` and runs `git init` on it, so the index is empty there, and every
# listed site would read as stale. `find` sees the same tree in both places.
set -euo pipefail
# SCHEMA_LESS_SCORING_ROOT sets the tree to check instead (for
# tools/tests/schema_less_scoring_test.sh).
cd "${SCHEMA_LESS_SCORING_ROOT:-$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)}"

# Each production file that may name a schema-less constructor, and how many times.
ALLOWED=(
  # The definitions.
  "crates/fraiseql-core/src/graphql/complexity.rs 2"
  # The re-export.
  "crates/fraiseql-core/src/graphql/mod.rs 1"
  # The definition, and the arm that serves a validator built without one.
  "crates/fraiseql-core/src/security/query_validator.rs 2"
  # The tools that read no schema.
  "crates/fraiseql-cli/src/commands/cost.rs 1"
  "crates/fraiseql-cli/src/commands/explain.rs 1"
  # `validate-documents` without `--schema`; with it, the schema's shapes.
  "crates/fraiseql-cli/src/commands/validate_documents.rs 1"
)

is_test_position() {
  case "$1" in
    */tests/* | tests/* | */benches/* | */fuzz/*) return 0 ;;
    */tests.rs | tests.rs | *_tests.rs | *_test.rs) return 0 ;;
  esac
  return 1
}

# Every non-comment use, as `path count`.
declare -A found=()
while IFS= read -r path; do
  is_test_position "$path" && continue
  n=$(grep -vE '^\s*//' "$path" | grep -cE 'without_schema' || true)
  [ "$n" -gt 0 ] && found["$path"]=$n
done < <(find . \( -name target -o -name .git -o -name node_modules \) -prune \
  -o -name '*.rs' -type f -print | sed 's|^\./||')

fail=0
declare -A allowed=()
for entry in "${ALLOWED[@]}"; do
  allowed["${entry% *}"]=${entry##* }
done

for path in "${!found[@]}"; do
  want=${allowed[$path]:-0}
  if [ "${found[$path]}" -ne "$want" ]; then
    echo "FAIL: $path names a schema-less constructor ${found[$path]} time(s), allowed $want." >&2
    echo "      A server or executor scores against its schema: RequestValidator::new(shapes)," >&2
    echo "      QueryValidator::from_config(config, shapes), estimate_query_cost(.., shapes)." >&2
    fail=1
  fi
done

# Staleness: a listed site that no longer names one is pruned here, so the list cannot keep
# a slot open for a call to come back to.
for path in "${!allowed[@]}"; do
  if [ -z "${found[$path]:-}" ]; then
    echo "FAIL: $path is listed but names no schema-less constructor: remove it from ALLOWED." >&2
    fail=1
  fi
done

# Non-vacuity: the definitions are where the list says, so a rename cannot empty the gate.
grep -qE 'pub fn without_schema\(\)' crates/fraiseql-core/src/graphql/complexity.rs || {
  echo "FAIL: RequestValidator::without_schema is not defined where this gate looks." >&2
  fail=1
}

[ "$fail" -eq 0 ] && echo "schema-less scoring: ${#found[@]} production file(s), each as listed"
exit "$fail"
