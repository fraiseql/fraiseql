#!/usr/bin/env bash
# principal_producers_test.sh — the red capability of tools/check-principal-producers.sh.
#
# The gate passes over the tree it was written against, so green is equally consistent
# with "it matches nothing". Each rule is proved on a synthetic tree holding the seams the
# gate's non-vacuity checks read and one producer for each allowlist entry: an unresolved
# producer goes RED, a resolving one stays GREEN, a recognised resolver that stops running
# the seam goes RED, and an allowlist entry that starts resolving goes RED.
set -uo pipefail

repo_root="$(cd "$(dirname "$0")/../.." && pwd)"
gate="${repo_root}/tools/check-principal-producers.sh"
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
ws="${tmp}/ws"
srv="crates/fraiseql-server/src"
core="crates/fraiseql-core/src/security"

failures=0
pass() { echo "  ok   $1"; }
fail() { echo "  FAIL $1"; failures=$((failures + 1)); sed 's/^/       /' "${tmp}/out"; }

put() { mkdir -p "$(dirname "${ws}/$1")"; printf '%s\n' "$2" > "${ws}/$1"; }

# A tree every check of the gate passes on.
tree() {
  rm -rf "$ws"
  put "${srv}/identity/mod.rs" 'pub async fn resolve_request_identity() {}'
  put "${srv}/admission/mod.rs" $'pub fn identify() {\n    identify_from();\n}\nfn identify_from() {\n    enrich_identity();\n}\nfn enrich_identity() {\n    resolve_request_identity();\n}'
  put "${srv}/admission/admitter.rs" $'impl Admitter {\n    pub fn identify_call() {\n        super::identify_from();\n    }\n\n    pub fn other() {\n        identify_from();\n    }\n}'
  put "${srv}/routes/graphql/handler/stages.rs" $'pub fn admit() {\n    admission::identify();\n}'
  put "${srv}/routes/api/schema.rs" $'pub(crate) async fn resolved_caller() {\n    admission::identify();\n}'
  for deferred in extractors.rs api_key/mod.rs service_account.rs routes/api/admin_sql.rs \
    routes/api/tenant_admin.rs observers/handlers.rs observers/scope.rs admission/audit.rs; do
    put "${srv}/${deferred}" 'fn f(c: OptionalSecurityContext) {}'
  done
  put "${core}/claims_admission.rs" $'fn admit(u: U) {\n    SecurityContext::from_token_claims(u);\n}'
  put "${core}/mod.rs" $'pub mod audit;\n#[cfg(any(test, feature = "test-utils"))]\npub mod claims_admission;\n#[cfg(any(test, feature = "test-utils"))]\npub use claims_admission::ClaimsAdmission;'
}

expect() {
  local want="$1" needle="$2" name="$3"
  PRINCIPAL_PRODUCERS_ROOT="$ws" bash "$gate" > "${tmp}/out" 2>&1
  local rc=$?
  if [ "$rc" -ne "$want" ]; then
    fail "${name} — rc=${rc} (want ${want})"
  elif ! grep -qF -- "$needle" "${tmp}/out"; then
    fail "${name} — output did not contain '${needle}'"
  else
    pass "$name"
  fi
}

echo "principal producers gate:"

tree
expect 0 "OK: every principal producer resolves" "1. a tree whose producers all resolve passes"

tree; put "${srv}/routes/api/metadata.rs" 'pub async fn h(OptionalSecurityContext(c): OptionalSecurityContext) {}'
expect 1 "${srv}/routes/api/metadata.rs" "2. a producer that never resolves fails, by file"

tree; put "crates/fraiseql-arrow/src/flight_server/handlers.rs" $'fn session(u: U) {\n    let ctx = SecurityContext::from_token_claims(u);\n}'
expect 1 "crates/fraiseql-arrow/src/flight_server/handlers.rs" \
  "2b. a principal Flight builds for itself fails: the server's admission builds it"

tree; put "${srv}/routes/api/metadata.rs" $'pub async fn h(OptionalSecurityContext(c): OptionalSecurityContext) {\n    resolved_caller(c).await;\n}'
expect 0 "OK: every principal producer resolves" "3. a producer resolving through resolved_caller passes"

tree; put "${srv}/routes/api/schema.rs" $'pub(crate) async fn resolved_caller() {\n    Ok(caller)\n}'
expect 1 "resolved_caller in ${srv}/routes/api/schema.rs no longer calls admission::identify" \
  "4. resolved_caller that stops entering admission fails"

tree; put "${srv}/routes/api/tenant_admin.rs" $'fn f(c: OptionalSecurityContext) {\n    resolved_caller(c);\n}'
expect 1 "allowlist entry ${srv}/routes/api/tenant_admin.rs now resolves its principal" \
  "5. a DEFERRED entry that starts resolving fails"

tree; put "${srv}/routes/api/tenant_admin.rs" $'fn f(c: OptionalSecurityContext) {}\n#[cfg(test)]\nmod tests {\n    fn t() { resolved_caller(c); }\n}'
expect 0 "OK: every principal producer resolves" "6. a resolver call in an entry's test module does not count"

tree; rm "${ws}/${srv}/observers/scope.rs"
expect 1 "allowlist entry ${srv}/observers/scope.rs does not exist" "7. a missing allowlist entry fails"

tree; put "${srv}/routes/grpc/mod.rs" $'fn p(u: U) {\n    let ctx = SecurityContext::from_token_claims(u);\n    admitter\n        .identify_call(ctx)\n        .await;\n}'
expect 0 "OK: every principal producer resolves" "8. a producer resolving through the admitter's identify_call passes"

tree; put "${srv}/admission/admitter.rs" $'impl Admitter {\n    pub fn identify_call() {\n        Ok(identified)\n    }\n\n    pub fn other() {\n        identify_from();\n    }\n}'
expect 1 "Admitter::identify_call in ${srv}/admission/admitter.rs no longer calls identify_from" \
  "9. identify_call that stops entering identify_from fails, though a later method still does"

tree; put "${srv}/admission/mod.rs" $'pub fn identify() {\n    identify_from();\n}\nfn identify_from() {\n    Ok(identified)\n}\nfn enrich_identity() {\n    resolve_request_identity();\n}'
expect 1 "identify_from in ${srv}/admission/mod.rs no longer calls enrich_identity" \
  "10. identify_from that stops running the seam fails"

tree; put "${srv}/admission/mod.rs" $'pub fn identify() {\n    Ok(identified)\n}\nfn identify_from() {\n    enrich_identity();\n}\nfn enrich_identity() {\n    resolve_request_identity();\n}'
expect 1 "admission::identify in ${srv}/admission/mod.rs no longer calls identify_from" \
  "11. admission::identify that stops entering identify_from fails"

tree; put "${core}/mod.rs" $'pub mod audit;\npub mod claims_admission;\n#[cfg(any(test, feature = "test-utils"))]\npub use claims_admission::ClaimsAdmission;'
expect 1 "test-only entry ${core}/claims_admission.rs is not declared once" \
  "12. a test rig whose module is declared without the test-only gate fails"

tree; put "${core}/mod.rs" $'#[cfg(any(test, feature = "test-utils"))]\npub mod audit;\npub mod claims_admission;'
expect 1 "test-only entry ${core}/claims_admission.rs is not declared once" \
  "13. a test-only gate on the line before another module does not cover the rig"

tree; put "${core}/mod.rs" $'#[cfg(any(test, feature = "test-utils"))]\npub mod claims_admission;\n#[cfg(feature = "audit-syslog")]\npub(crate) mod claims_admission;'
expect 1 "test-only entry ${core}/claims_admission.rs is not declared once" \
  "14. a second declaration of the rig, under another gate, fails"

tree; put "${core}/claims_admission.rs" 'fn admit() {}'
expect 1 "test-only entry ${core}/claims_admission.rs no longer produces a principal" \
  "15. a test-only entry that stopped producing fails"

if [ "$failures" -ne 0 ]; then
  echo "principal producers gate: ${failures} case(s) FAILED"
  exit 1
fi
echo "principal producers gate: all cases pass"
