#!/usr/bin/env bash
# serialized_maps_test.sh — the red capability of tools/check-serialized-maps.py.
#
# Each case is a small tree: `crates/fraiseql-core/src/schema/artifact.rs` holds the root
# type the walk starts from, and the case adds what it tests. Check 1 (maps): a hashed field
# in a derived type, inside wrappers or behind an alias, a field `skip_serializing` only
# exempts, a hand-written `impl Serialize` that iterates one, a hashed type imported under
# another name and one from another crate, each RED by name; a `#[serde(skip)]` field, and
# the word in a comment or a string, GREEN. Check 2 (fence): a
# type reached outside the scanned and fenced files, an unknown external type, and the
# `crate::types` re-export of `fraiseql_db::types`, inside and outside the fence.
set -uo pipefail

repo_root="$(cd "$(dirname "$0")/../.." && pwd)"
gate="${repo_root}/tools/check-serialized-maps.py"
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT

failures=0
pass() { echo "  ok   $1"; }
fail() { echo "  FAIL $1"; failures=$((failures + 1)); sed 's/^/       /' "${tmp}/out"; }

mk() { mkdir -p "$(dirname "$1")"; printf '%s\n' "$2" > "$1"; }

ROOT='use serde::Serialize;

#[derive(Serialize)]
pub struct CompiledArtifact {
    pub schema: Schema,
}'

# new_case <n> <the root file`s Schema type and anything beside it>
new_case() {
  root="${tmp}/case$1"
  mk "${root}/crates/fraiseql-core/src/schema/artifact.rs" "${ROOT}

$2"
}

run_gate() {
  (cd "$root" && SERIALIZED_MAPS_SCANNED=crates/fraiseql-core/src/schema \
    SERIALIZED_MAPS_FENCE="${FENCE:-crates/fraiseql-db/src/types}" \
    python3 "$gate") > "${tmp}/out" 2>&1
  echo "$?" > "${tmp}/rc"
}

expect_green() {
  if [ "$(cat "${tmp}/rc")" = 0 ]; then pass "$1"; else fail "$1"; fi
}

# expect_red <label> <text the fault must contain>
expect_red() {
  if [ "$(cat "${tmp}/rc")" = 1 ] && grep -qF -- "$2" "${tmp}/out"; then
    pass "$1"
  else
    fail "$1 (wanted exit 1 naming: $2)"
  fi
}

echo "check-serialized-maps: maps"

new_case 1 '#[derive(Serialize)]
pub struct Schema {
    pub weights: std::collections::BTreeMap<String, u64>,
}'
run_gate; expect_green "a BTreeMap field is green"

new_case 2 '#[derive(Serialize)]
pub struct Schema {
    pub weights: HashMap<String, u64>,
}'
run_gate; expect_red "a HashMap field is red" "Schema.weights: HashMap<String, u64>"

new_case 3 '#[derive(Debug, Clone, Serialize)]
pub struct Schema {
    pub tags: Option<Vec<std::collections::HashSet<String>>>,
}'
run_gate; expect_red "a HashSet inside Option and Vec is red" "Schema.tags:"

new_case 4 'pub type Weights = std::collections::HashMap<String, u64>;

#[derive(Serialize)]
pub struct Schema {
    pub weights: Option<Weights>,
}'
run_gate; expect_red "a field typed by an alias of a HashMap is red" "Schema.weights: Option<Weights>"

new_case 5 '#[derive(Serialize)]
pub enum Schema {
    Weighted { weights: HashMap<String, u64> },
    Plain,
}'
run_gate; expect_red "a HashMap in an enum variant is red" "Schema.Weighted.weights"

new_case 6 '#[derive(Serialize)]
pub struct Schema {
    #[serde(skip)]
    pub index: HashMap<String, usize>,
}'
run_gate; expect_green "a #[serde(skip)] HashMap field is green"

new_case 7 '#[derive(Serialize)]
pub struct Schema {
    #[serde(skip_serializing)]
    pub index: HashMap<String, usize>,
}'
run_gate; expect_red "only #[serde(skip)] exempts: skip_serializing is red" "Schema.index"

new_case 8 '/// Was a `HashMap` before; see "HashMap" below.
#[derive(Serialize)]
pub struct Schema {
    // not a HashMap any more
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub weights: std::collections::BTreeMap<String, u64>,
    pub note: &'"'"'static str,
}

const NOTE: &str = "HashMap";'
run_gate; expect_green "the word in a comment, a doc comment or a string is green"

new_case 8b '#[derive(Serialize)]
pub struct Schema {
    pub weights: std::collections::BTreeMap<String, u64> // was a HashMap
}

pub struct Named(String);

impl Serialize for Named {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        // not a HashMap: one string
        s.serialize_str(if self.0.is_empty() { "HashMap" } else { &self.0 })
    }
}'
run_gate; expect_green "the word after a field's type or in a hand-written body's comment or string is green"

new_case 9 'pub struct Schema {
    pub weights: Vec<(String, u64)>,
}

impl serde::Serialize for Schema {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let by_name: std::collections::HashMap<&str, u64> =
            self.weights.iter().map(|(k, v)| (k.as_str(), *v)).collect();
        s.collect_map(by_name.iter())
    }
}'
run_gate; expect_red "a hand-written Serialize that iterates a HashMap is red" \
  "the hand-written \`impl Serialize for Schema\` names \`HashMap\`"

new_case 10 'pub struct Schema {
    weights: HashMap<String, u64>,
}

impl Serialize for Schema {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_map(self.weights.iter())
    }
}'
run_gate; expect_red "a HashMap field of a type with a hand-written Serialize is red" \
  "Schema.weights: HashMap<String, u64> (Schema is written by a hand-written Serialize"

new_case 10b 'use std::collections::HashMap as Lookup;

#[derive(Serialize)]
pub struct Schema {
    pub weights: Lookup<String, u64>,
}'
run_gate; expect_red "a hashed type imported under another name is red" \
  "\`HashMap as Lookup\`: a hashed type under another name"

new_case 10c '#[derive(Serialize)]
pub struct Schema {
    pub weights: rustc_hash::FxHashMap<String, u64>,
}'
run_gate; expect_red "a hashed map from another crate is red" "Schema.weights: rustc_hash::FxHashMap"

echo "check-serialized-maps: fence"

new_case 11 'use fraiseql_other::Elsewhere;

#[derive(Serialize)]
pub struct Schema {
    pub elsewhere: Elsewhere,
}'
mk "${root}/crates/fraiseql-other/src/lib.rs" '#[derive(serde::Serialize)]
pub struct Elsewhere {
    pub weights: std::collections::HashMap<String, u64>,
}'
run_gate; expect_red "a type reached outside the scanned and fenced files is red" \
  "Elsewhere, reached by CompiledArtifact.schema.elsewhere, is outside the scanned and fenced files"

new_case 12 '#[derive(Serialize)]
pub struct Schema {
    pub when: chrono::NaiveDate,
    pub mystery: some_crate::Mystery,
}'
run_gate; expect_red "an unknown external type is red" "Schema.mystery names \`some_crate::Mystery\`"

new_case 13 'use crate::types::Routing;

#[derive(Serialize)]
pub struct Schema {
    pub routing: Routing,
}'
mk "${root}/crates/fraiseql-db/src/types/routing.rs" '#[derive(serde::Serialize)]
pub struct Routing {
    pub replicas: std::collections::HashMap<String, u32>,
}'
run_gate; expect_red "a crate::types type in the fence is checked, and red" "Routing.replicas"
FENCE=crates/nothing run_gate
expect_red "the same type with fraiseql-db outside the fence is red" \
  "Routing, reached by CompiledArtifact.schema.routing, is outside the scanned and fenced files"

new_case 14 'use crate::types::Routing;

#[derive(Serialize)]
pub struct Schema {
    pub routing: Routing,
}'
mk "${root}/crates/fraiseql-db/src/types/routing.rs" '#[derive(serde::Serialize)]
pub struct Routing {
    pub replicas: std::collections::BTreeMap<String, u32>,
}
#[derive(serde::Serialize)]
pub struct RuntimeOnly {
    pub cache: std::collections::HashMap<String, u32>,
}'
run_gate; expect_green "a fenced file's types the artifact does not reach are not checked"

root="${tmp}/case15"
mk "${root}/crates/fraiseql-core/src/schema/other.rs" 'pub struct Unrelated;'
run_gate; expect_red "a tree without the root type is red" "root type CompiledArtifact is defined nowhere"

if [ "$failures" -gt 0 ]; then
  echo "serialized_maps_test: ${failures} case(s) failed"
  exit 1
fi
echo "serialized_maps_test: all cases passed"
