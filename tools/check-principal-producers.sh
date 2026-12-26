#!/usr/bin/env bash
# check-principal-producers.sh — pin the set of production sites that turn a credential
# into a principal, so a new transport cannot dispatch one it never resolved (#1336).
#
# WHY THIS GATE EXISTS
# --------------------
# `[identity.enrichment]` documents "when enrichment is enabled, *every* authenticated
# request resolves and fail-closes". For three releases that was true of `/graphql`
# alone. REST, MCP and gRPC each built a `SecurityContext` and dispatched it without
# resolving, so an enriched read failed for 100% of callers over those transports while
# an unknown subject was served the rows `/graphql` answers 403 to.
#
# Nothing caught it, and nothing could have: a transport that skips the resolve answers
# every request that reads no enriched field exactly as a transport that runs it does.
# The defect is invisible from the outside and invisible to the transport's own tests.
# What makes it findable is the shape — a principal produced somewhere that does not
# also resolve — and that is what this gate matches.
#
# It was not a one-off. #858 is the same file list one rule earlier: the shared context
# builder was introduced because MCP called `SecurityContext::from_user` directly and
# lost `tenant_id` and every JWT claim — and gRPC was still calling it directly when
# #1336 was written, three releases later. Both defects were "a transport produced its
# own principal". This gate is about that sentence, not about either rule.
#
# The engine's backstop (`enforce_enrichment_resolved`) refuses an unresolved principal
# at execution, so a missed transport fails closed rather than serving. This gate is the
# other half: it turns that runtime refusal into a build-time one, and it reaches the
# gRPC read arms, which never enter the engine at all (#1348).
#
# Mirrors tools/check-mutation-dispatch-sites.sh (#1327), including its staleness check.
set -euo pipefail
# PRINCIPAL_PRODUCERS_ROOT sets the tree to check instead (for
# tools/tests/principal_producers_test.sh).
cd "${PRINCIPAL_PRODUCERS_ROOT:-$(git rev-parse --show-toplevel)}"

# A credential becoming a principal. `from_user` is the core constructor, the server's
# `build_security_context` wraps it and is what a transport should call, and
# `service_account` mints one from a static secret — all three take something a caller
# presented and return an identity to dispatch with.
#
# `system_job` is deliberately absent: it mints the server acting as *itself*, from no
# credential at all, and marks its own principal Exempt at the construction site. Adding
# it would force an allowlist entry for every scheduled source, which is how an
# allowlist stops being read.
#
# `OptionalSecurityContext` is in the list because the first version of this gate was
# NOT, and the proof run showed why: REST does not *construct* a principal, it takes one
# from the shared axum extractor — so deleting REST's resolve call left the gate green.
# That is the exact defect #1336 fixed. Obtaining a principal counts as producing one.
# Matched as a bare word rather than a call: a handler takes it by type
# (`ctx: OptionalSecurityContext`), destructures it, or borrows it, and requiring a
# following `(` saw only the destructuring form.
PRODUCER='(SecurityContext::(from_user|from_token_claims|service_account)|build_security_context)\s*\(|OptionalSecurityContext'

# The seams that resolve a produced principal and fail-close.
#   resolve_request_identity  the seam itself, which admission and gRPC call
#   admission::identify       admission's first step (#1643): every transport moved onto
#                             admission enters it. It runs the seam when the transport's
#                             policy enriches, and is accepted only while its body still
#                             reaches the seam (checked below).
#   .identify_call            the same step, entered through the `Admitter` a transport
#                             mounted beside the server is lent (gRPC). Matched as a
#                             method call. It shares `admission::identify`'s body, and is
#                             accepted only while it still enters that body (checked
#                             below).
#   stages::admit            the GraphQL admission stage `/graphql` and SSE both enter.
#                             It calls `admission::identify`, and is accepted only while it
#                             does (checked below). Matched qualified, because a bare
#                             `admit(` is a word any future module could reuse.
#   resolved_caller           the schema read surfaces' helper (exports, metadata, REST
#                             introspection): it identifies the caller through
#                             `admission::identify` and maps its refusals to the read
#                             API's 403 / 503. Accepted only while its body still calls
#                             it (checked below).
#
# ⚠ A staleness check that cannot see the fix it is waiting for is the failure mode this
# gate exists to prevent: it once matched function names while a fix used a name it had
# never heard of. The non-vacuity checks at the bottom assert each name here is a real
# seam, so a name here cannot become a second implementation of the rule.
RESOLVER='(resolve_request_identity|admission::identify|\.identify_call|stages::admit|resolved_caller)\s*\('

# Producers that legitimately do not resolve, each for a stated structural reason.
# This is not a severity ladder — an entry here is a claim that the resolve happens
# somewhere else on the same request, and it is wrong the moment that stops being true.
#
#   extractors.rs         the shared builder and the extractor itself. Its consumers
#                         resolve: REST inside `RestSecurityContext`, GraphQL in the
#                         handler's stage.
#   api_key/mod.rs        mints a principal the GraphQL handler's `authenticate` stage
#   service_account.rs    returns — and that stage resolves before dispatch.
#   admin_sql.rs          the operator SQL console builds an impersonation context whose
#                         whole subject is the operator's chosen identity (#962).
#   tenant_admin.rs       the tenant admin API reads the principal to *name* the actor in
#   observers/handlers.rs an audit record. Admin-token gated, no user data operation.
#   observers/scope.rs    the observer admin API reads the principal's tenant to choose
#                         which organisation's observers it acts on (#1625). Admin-token
#                         gated, no user data operation.
#   admission/audit.rs    names the principal a validated bearer token names, for the
#                         record of a session that is refused. The context it builds is
#                         read for the record and serves nothing.
#
# `security_context.rs` is NOT here, and the staleness check below is why: it only
# *defines* these constructors, so listing it would have been an allowlist entry that
# excused a file with nothing to excuse — and would have hidden a real producer added
# there later.
DEFERRED='crates/fraiseql-server/src/extractors.rs|crates/fraiseql-server/src/api_key/mod.rs|crates/fraiseql-server/src/service_account.rs|crates/fraiseql-server/src/routes/api/admin_sql.rs|crates/fraiseql-server/src/routes/api/tenant_admin.rs|crates/fraiseql-server/src/observers/handlers.rs|crates/fraiseql-server/src/observers/scope.rs|crates/fraiseql-server/src/admission/audit.rs'

# Producers that do NOT resolve and are tracked as defects. Each needs an issue.
# Empty: Flight builds no principal of its own. The server's admission builds a session's
# from its user and resolves it (`admission/flight.rs`), so every transport in the tree
# runs the same resolve. An entry here is a named defect with
# an issue, never a resting place.
KNOWN=''

# Test rigs in a crate's `src`: built only with `test-utils` (or the crate's own tests),
# which no shipped build turns on (tools/check-default-build-minimums.sh). Each entry is a
# file whose module its parent `mod.rs` declares under that gate alone, checked below, so
# the exemption ends when the gate does.
#   fraiseql-core security/claims_admission.rs  `ClaimsAdmission`, the stand-in for the
#                         server's admission that a Flight test rig installs.
TEST_ONLY='crates/fraiseql-core/src/security/claims_admission.rs'
TEST_GATE='#[cfg(any(test, feature = "test-utils"))]'

# Production code only: a test mints principals freely, and must. Excluding test FILES
# is not enough — `fraiseql-arrow`'s Flight service carries three `#[cfg(test)]` modules
# inline, and counting those as transports made this gate's first run a false positive.
# So inline test modules are stripped too, by brace depth: the same load-bearing `awk`
# pass check-route-syntax.sh needs for multi-line `.route(...)` calls.
strip_inline_tests() {
  awk '
    /^[[:space:]]*#\[cfg\(test\)\]/            { pending = 1; next }
    pending && /^[[:space:]]*(#\[|$)/            { next }
    pending && /mod[[:space:]]+[A-Za-z0-9_]+[[:space:]]*\{/ {
      pending = 0; skip = 1; depth = 0
      depth += gsub(/\{/, "{") - gsub(/\}/, "}")
      if (depth <= 0) skip = 0
      next
    }
    pending                                      { pending = 0 }
    skip {
      depth += gsub(/\{/, "{") - gsub(/\}/, "}")
      if (depth <= 0) skip = 0
      next
    }
    # Comment lines produce nothing. A gate that counted prose would go red on a doc
    # comment naming the function it pins — how lint-async-trait once did.
    /^[[:space:]]*(\/\/|\/\/\/|\/\/!)/       { next }
    { print }
  ' "$1"
}

producer_files=$(
  grep -rlE "$PRODUCER" crates/*/src --include='*.rs' \
    | grep -vE '/(tests|[a-z_]+_tests)\.rs$' \
    | grep -vE '^[^:]*/tests/' \
    | grep -vE '/test_support\.rs$' \
    | sort -u
)

violations=''
for file in $producer_files; do
  # NOT `| grep -q`: under `pipefail`, grep -q closes the pipe on its first match and
  # awk dies of SIGPIPE, so the pipeline reports failure *because it matched*. That
  # inversion made this gate's main loop skip every file — vacuous, and green.
  hits=$(strip_inline_tests "$file" | grep -cE "$PRODUCER" || true)
  if [ "${hits:-0}" -eq 0 ]; then
    continue
  fi
  if echo "$file" | grep -cE "^($DEFERRED|$KNOWN|$TEST_ONLY)$" >/dev/null; then
    continue
  fi
  if grep -qE "$RESOLVER" "$file"; then
    continue
  fi
  violations="${violations}${file}"$'\n'
done

if [ -n "$violations" ]; then
  echo "ERROR: a transport produces a principal and never resolves its identity (#1336):"
  echo "$violations"
  echo "When [identity.enrichment] is enabled, EVERY authenticated request resolves and"
  echo "fail-closes. A transport that skips it serves an unknown subject the rows"
  echo "/graphql refuses, and fails every enriched read for every caller — and it looks"
  echo "identical to a working transport on any request that reads no enriched field."
  echo
  echo "Call the seam after building the context:"
  echo "  crate::identity::resolve_request_identity(resolver, ctx.as_mut()).await"
  echo "  Denied => 403 / PERMISSION_DENIED, Unavailable => 503 / UNAVAILABLE,"
  echo "  using EnrichmentOutcome::DENIED_MESSAGE and ::UNAVAILABLE_MESSAGE so the"
  echo "  outward body cannot differ by transport."
  echo
  echo "If the site genuinely cannot reach a resolver, add it to KNOWN in"
  echo "tools/check-principal-producers.sh with the issue that tracks the gap."
  exit 1
fi

# The allowlists are only safe while they are exact. A DEFERRED or KNOWN entry that
# stopped producing must not stay listed: it would excuse a file that no longer needs it
# and hide a NEW unresolved producer added to that same file.
# `${KNOWN}` is empty as of #1349, so iterate the two lists separately rather than
# joining them on `|`: an empty half would otherwise contribute a bare `` entry.
for entry in $(echo "${DEFERRED}" | tr '|' ' ') $(echo "${KNOWN}" | tr '|' ' '); do
  if [ ! -f "$entry" ]; then
    echo "ERROR: allowlist entry $entry does not exist — remove it from this gate."
    exit 1
  fi
  hits=$(strip_inline_tests "$entry" | grep -cE "$PRODUCER" || true)
  if [ "${hits:-0}" -eq 0 ]; then
    echo "ERROR: allowlist entry $entry no longer produces a principal."
    echo "Remove it so the file is gated again."
    exit 1
  fi
done

# A TEST_ONLY entry is exempt only while no shipped build compiles it: it must exist,
# still produce, and be declared by its parent `mod.rs` once, on the line after the
# test-only gate. Declared without the gate, it would ship as a way to admit anyone.
for entry in $(echo "${TEST_ONLY}" | tr '|' ' '); do
  if [ ! -f "$entry" ]; then
    echo "ERROR: test-only entry $entry does not exist — remove it from this gate."
    exit 1
  fi
  hits=$(strip_inline_tests "$entry" | grep -cE "$PRODUCER" || true)
  if [ "${hits:-0}" -eq 0 ]; then
    echo "ERROR: test-only entry $entry no longer produces a principal."
    echo "Remove it so the file is gated again."
    exit 1
  fi
  parent="$(dirname "$entry")/mod.rs"
  module="$(basename "$entry" .rs)"
  declared=$(grep -cE "^[[:space:]]*(pub(\([a-z]+\))? )?mod ${module};" "$parent" 2>/dev/null || true)
  gated=$(awk -v gate="$TEST_GATE" -v module="$module" '
    { line = $0; sub(/^[[:space:]]+/, "", line) }
    line ~ ("^(pub(\\([a-z]+\\))? )?mod " module ";") && previous == gate { n++ }
    { previous = line }
    END { print n + 0 }' "$parent" 2>/dev/null)
  if [ "${declared:-0}" -ne 1 ] || [ "${gated:-0}" -ne 1 ]; then
    echo "ERROR: test-only entry $entry is not declared once, under $TEST_GATE, in $parent."
    echo "A shipped build would compile it: gate its module, or remove it from TEST_ONLY."
    exit 1
  fi
done

# An entry that started resolving no longer needs its exemption. For KNOWN it is a fixed
# gap; for DEFERRED its stated reason ("resolves elsewhere", "no identity to scope by")
# has become false. Either way, leaving it listed would let the next unresolved producer
# into the same file unnoticed. DEFERRED was once checked only for still producing, and a
# file that started resolving stayed listed under prose it had outgrown.
for entry in $(echo "${DEFERRED}" | tr '|' ' ') $(echo "${KNOWN}" | tr '|' ' '); do
  if strip_inline_tests "$entry" | grep -cE "$RESOLVER" >/dev/null; then
    echo "ERROR: allowlist entry $entry now resolves its principal."
    echo "Its exemption no longer applies: remove it (and its reason) so the file is gated again."
    exit 1
  fi
done

# Non-vacuity: if the seam itself vanished, every file would "fail to resolve" and the
# loop above would have reported it — but a RENAMED seam would silently match nothing
# here while the DEFERRED list kept the gate quiet. Check the seam exists.
if ! grep -rqE "fn resolve_request_identity" crates/fraiseql-server/src; then
  echo "ERROR: the enrichment seam resolve_request_identity no longer exists."
  echo "Either it was renamed (update RESOLVER) or this gate is now vacuous."
  exit 1
fi

# `admission::identify` and the admitter's `identify_call` are accepted above as names for
# "resolves", which is only true while each still enters `identify_from`, that body still
# runs the seam through `enrich_identity`, and `enrich_identity` still calls
# `resolve_request_identity`. If any link stopped, admission would be a second
# implementation of the rule, and this gate would be blessing the drift it exists to
# prevent. Checked on the function bodies, not the file, because the file defines them all
# and a file-wide grep would be satisfied forever.
admission='crates/fraiseql-server/src/admission/mod.rs'
admitter='crates/fraiseql-server/src/admission/admitter.rs'
# A function's body: from its `fn` line to the closing brace at that line's indentation,
# so a method ends at its own brace rather than its impl's.
body_of() {
  awk -v name="$1" '
    !inside && $0 ~ ("fn " name "\\(") { inside = 1; match($0, /^[[:space:]]*/); end = substr($0, 1, RLENGTH) "}" }
    inside { print }
    inside && $0 == end { exit }
  ' "$2"
}
if ! body_of identify "$admission" | grep -cE "identify_from\s*\(" >/dev/null; then
  echo "ERROR: admission::identify in $admission no longer calls identify_from."
  echo "RESOLVER accepts admission::identify only because it runs the enrichment seam."
  exit 1
fi
if ! body_of identify_call "$admitter" | grep -cE "identify_from\s*\(" >/dev/null; then
  echo "ERROR: Admitter::identify_call in $admitter no longer calls identify_from."
  echo "RESOLVER accepts identify_call only because it runs admission's identification."
  exit 1
fi
if ! body_of identify_from "$admission" | grep -cE "enrich_identity\s*\(" >/dev/null; then
  echo "ERROR: identify_from in $admission no longer calls enrich_identity."
  echo "RESOLVER accepts admission::identify and identify_call only because it runs the seam."
  exit 1
fi
if ! body_of enrich_identity "$admission" | grep -cE "resolve_request_identity\s*\(" >/dev/null; then
  echo "ERROR: enrich_identity in $admission no longer calls resolve_request_identity."
  echo "A second implementation of the rule is what #1336 was."
  exit 1
fi

# `resolved_caller` is accepted on the same condition: its body must still enter admission.
schema='crates/fraiseql-server/src/routes/api/schema.rs'
if ! body_of resolved_caller "$schema" | grep -cE "admission::identify\s*\(" >/dev/null; then
  echo "ERROR: resolved_caller in $schema no longer calls admission::identify."
  echo "RESOLVER accepts resolved_caller only because it runs admission's identification."
  exit 1
fi

# `stages::admit` is accepted on the same condition: its body must still enter admission.
stage='crates/fraiseql-server/src/routes/graphql/handler/stages.rs'
if ! body_of admit "$stage" | grep -cE "admission::identify\s*\(" >/dev/null; then
  echo "ERROR: stages::admit in $stage no longer calls admission::identify."
  echo "RESOLVER accepts stages::admit only because admission resolves the identity."
  exit 1
fi

if [ -n "$KNOWN" ]; then
  echo "OK: every principal producer resolves its identity (known gaps: $KNOWN)"
else
  echo "OK: every principal producer resolves its identity (no known gaps)"
fi
