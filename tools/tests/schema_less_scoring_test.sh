#!/usr/bin/env bash
# schema_less_scoring_test.sh — the red capability of tools/check-schema-less-scoring.sh.
#
# The gate passes over the tree it was written against, so green is equally consistent
# with "it matches nothing". Each rule is proved on a synthetic tree holding every listed
# site: a production call goes RED, the same call in a test position stays GREEN, a second
# call in an allowed file goes RED, a commented mention stays GREEN, a listed site that
# stops naming one goes RED, and a renamed definition goes RED.
#
# Each case runs on two shapes of the tree: one with no `.git` at all (a `git archive`
# extract), and one with a `.git` whose index is empty (what the Dagger ShellGates leg
# runs on: it copies the source without `.git`, then runs `git init`). A gate that reads
# the files through git sees nothing in either, so case 1 goes RED there.
set -uo pipefail

repo_root="$(cd "$(dirname "$0")/../.." && pwd)"
gate="${repo_root}/tools/check-schema-less-scoring.sh"
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
ws="${tmp}/ws"
core="crates/fraiseql-core/src"
cli="crates/fraiseql-cli/src/commands"

failures=0
pass() { echo "  ok   $1"; }
fail() { echo "  FAIL $1"; failures=$((failures + 1)); sed 's/^/       /' "${tmp}/out"; }

put() { mkdir -p "$(dirname "${ws}/$1")"; printf '%s\n' "$2" > "${ws}/$1"; }

# A tree every check of the gate passes on: each listed site, at its listed count.
tree() {
  rm -rf "$ws"
  put "${core}/graphql/complexity.rs" \
    $'pub fn without_schema() -> Self {}\npub fn estimate_query_cost_without_schema() {}'
  put "${core}/graphql/mod.rs" 'pub use complexity::estimate_query_cost_without_schema;'
  put "${core}/security/query_validator.rs" \
    $'pub const fn without_schema(c: C) -> Self {}\nNone => RequestValidator::without_schema(),'
  put "${cli}/cost.rs" 'let v = RequestValidator::without_schema();'
  put "${cli}/explain.rs" 'let v = RequestValidator::without_schema();'
  put "${cli}/validate_documents.rs" 'None => estimate_query_cost_without_schema(&d, &w, None),'
}

expect() {
  local want="$1" needle="$2" name="$3" shape rc
  for shape in "no .git" "empty index"; do
    rm -rf "${ws}/.git"
    [ "$shape" = "empty index" ] && git -C "$ws" init -q
    SCHEMA_LESS_SCORING_ROOT="$ws" bash "$gate" > "${tmp}/out" 2>&1
    rc=$?
    if [ "$rc" -ne "$want" ]; then
      fail "${name} [${shape}] — rc=${rc} (want ${want})"
    elif ! grep -qF -- "$needle" "${tmp}/out"; then
      fail "${name} [${shape}] — output did not contain '${needle}'"
    else
      pass "${name} [${shape}]"
    fi
  done
}

echo "schema-less scoring gate:"

tree
expect 0 "each as listed" "1. every listed site at its count passes"

tree; put "crates/fraiseql-server/src/server/routing/state.rs" \
  'let v = crate::validation::RequestValidator::without_schema();'
expect 1 "crates/fraiseql-server/src/server/routing/state.rs" "2. a production call fails, by file"

tree; put "crates/fraiseql-server/src/server/routing/state_tests.rs" \
  'let v = crate::validation::RequestValidator::without_schema();'
put "crates/fraiseql-server/tests/validation_test.rs" 'let v = RequestValidator::without_schema();'
expect 0 "each as listed" "3. the same call in a test position passes"

tree; put "${cli}/cost.rs" \
  $'let v = RequestValidator::without_schema();\nlet w = RequestValidator::without_schema();'
expect 1 "${cli}/cost.rs names a schema-less constructor 2 time(s), allowed 1" \
  "4. a second call in an allowed file fails"

tree; put "crates/fraiseql-server/src/server/routing/state.rs" \
  '// never RequestValidator::without_schema() here'
expect 0 "each as listed" "5. a commented mention passes"

tree; put "${cli}/explain.rs" 'let v = RequestValidator::new(shapes);'
expect 1 "${cli}/explain.rs is listed but names no schema-less constructor" \
  "6. a listed site that stops naming one fails"

tree; put "${core}/graphql/complexity.rs" \
  $'pub fn unshaped() -> Self {}\npub fn estimate_query_cost_without_schema() {}\n// without_schema'
expect 1 "is not defined where this gate looks" "7. a renamed definition fails"

if [ "$failures" -gt 0 ]; then
  echo "schema-less scoring gate: ${failures} case(s) failed"
  exit 1
fi
echo "schema-less scoring gate: all cases passed"
