#!/usr/bin/env bash
# Unit tests for tools/lib/release_helpers.sh.
#
# Run directly:  bash tools/tests/release_helpers_test.sh
# Exits non-zero if any assertion fails, so it can be wired into a gate.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/../.." && pwd)"

# shellcheck source=tools/lib/release_helpers.sh
source "$REPO_ROOT/tools/lib/release_helpers.sh"

TESTS_RUN=0
TESTS_FAILED=0

check() { # <name> <actual> <expected>
    TESTS_RUN=$((TESTS_RUN + 1))
    if [[ "$2" == "$3" ]]; then
        echo "  ok: $1"
    else
        echo "  FAIL: $1 — expected [$3], got [$2]" >&2
        TESTS_FAILED=$((TESTS_FAILED + 1))
    fi
}

WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT

# ── extract_changelog_notes ────────────────────────────────────────────────────

cat > "$WORK/CHANGELOG_short.md" <<'EOF'
# Changelog

## [Unreleased]

## [2.5.0] - 2026-06-05
### Added
- Feature A
- Feature B

## [2.4.0] - 2026-06-05
### Added
- Old feature
EOF

notes="$(extract_changelog_notes 2.5.0 "$WORK/CHANGELOG_short.md")"
check "notes/short: includes the version body"        "$(printf '%s\n' "$notes" | grep -c 'Feature A')"        "1"
check "notes/short: stops at the next version"         "$(printf '%s\n' "$notes" | grep -c 'Old feature')"      "0"
check "notes/short: strips the version header line"    "$(printf '%s\n' "$notes" | grep -c '## \[2.5.0\]')"     "0"

# A section longer than the 50-line cap must NOT abort under `set -o pipefail`
# (the SIGPIPE-from-head bug that forced manual tagging on every v2.4.0 attempt).
{
    echo "# Changelog"; echo; echo "## [Unreleased]"; echo
    echo "## [2.5.0] - 2026-06-05"
    for i in $(seq 1 80); do echo "- entry line $i"; done
    echo; echo "## [2.4.0] - 2026-06-05"; echo "- old"
} > "$WORK/CHANGELOG_long.md"

set +e
notes_long="$(extract_changelog_notes 2.5.0 "$WORK/CHANGELOG_long.md")"
rc=$?
set -e
check "notes/long: extraction exits 0 (no SIGPIPE abort)" "$rc" "0"
check "notes/long: truncated to the 50-line cap"          "$(printf '%s\n' "$notes_long" | wc -l | tr -d ' ')" "50"

# ── bump_internal_dep_floors ───────────────────────────────────────────────────

cat > "$WORK/Cargo.toml" <<'EOF'
[workspace.package]
version = "2.4.0"

[workspace.dependencies]
axum = {version = "0.8"}
fraiseql-cli = {path = "crates/fraiseql-cli", version = "2.3.0"}
fraiseql-core = {path = "crates/fraiseql-core", version = "2.4.0", default-features = false}
fraiseql-db = {path = "crates/fraiseql-db", version = "2.4.0", default-features = false}
serde = {version = "1.0", features = ["derive"]}

[some.other.table]
version = "2.4.0"
EOF

bump_internal_dep_floors 2.5.0 "$WORK/Cargo.toml"

check "bump: fraiseql-core floor → 2.5.0" \
    "$(grep -c 'fraiseql-core = {path = "crates/fraiseql-core", version = "2.5.0", default-features = false}' "$WORK/Cargo.toml")" "1"
check "bump: fraiseql-db floor → 2.5.0" \
    "$(grep -c 'fraiseql-db = {path = "crates/fraiseql-db", version = "2.5.0", default-features = false}' "$WORK/Cargo.toml")" "1"
check "bump: fraiseql-cli floor stays loose at 2.3.0" \
    "$(grep -c 'fraiseql-cli = {path = "crates/fraiseql-cli", version = "2.3.0"}' "$WORK/Cargo.toml")" "1"
check "bump: external deps (axum) untouched" \
    "$(grep -c 'axum = {version = "0.8"}' "$WORK/Cargo.toml")" "1"
check "bump: version lines outside [workspace.dependencies] untouched" \
    "$(grep -c '^version = "2.4.0"' "$WORK/Cargo.toml")" "2"

# Idempotent: a second run on the already-bumped file is a no-op.
before="$(cat "$WORK/Cargo.toml")"
bump_internal_dep_floors 2.5.0 "$WORK/Cargo.toml"
after="$(cat "$WORK/Cargo.toml")"
check "bump: idempotent on a second run" "$after" "$before"

# ── index_url_for ───────────────────────────────────────────────────────────────

check "index_url: >=4 chars -> first2/next2"  "$(index_url_for fraiseql-wire)" "https://index.crates.io/fr/ai/fraiseql-wire"
check "index_url: root crate fraiseql"        "$(index_url_for fraiseql)"      "https://index.crates.io/fr/ai/fraiseql"
check "index_url: 1-char name"                "$(index_url_for a)"             "https://index.crates.io/1/a"
check "index_url: 2-char name"                "$(index_url_for ab)"            "https://index.crates.io/2/ab"
check "index_url: 3-char name"                "$(index_url_for abc)"           "https://index.crates.io/3/a/abc"
check "index_url: lowercases the name"        "$(index_url_for Fraiseql-CLI)"  "https://index.crates.io/fr/ai/fraiseql-cli"

# ── index_body_has_version ──────────────────────────────────────────────────────

INDEX_BODY='{"name":"fraiseql-wire","vers":"2.4.0","yanked":false}
{"name":"fraiseql-wire","vers":"2.5.0","yanked":false}'

if index_body_has_version "$INDEX_BODY" "2.5.0"; then r=yes; else r=no; fi
check "index_has_version: present version -> yes" "$r" "yes"

if index_body_has_version "$INDEX_BODY" "2.6.0"; then r=yes; else r=no; fi
check "index_has_version: absent version -> no" "$r" "no"

# A shorter version must NOT match as a substring of a longer one — the exact
# `"vers":"X.Y.Z"` token (closing quote included) is what prevents that.
SUBSTR_BODY='{"name":"x","vers":"12.5.0","yanked":false}
{"name":"x","vers":"2.5.01","yanked":false}'
if index_body_has_version "$SUBSTR_BODY" "2.5.0"; then r=yes; else r=no; fi
check "index_has_version: no false substring match (12.5.0 / 2.5.01)" "$r" "no"

# A yanked record still counts as present (cargo only needs the version to exist).
YANKED_BODY='{"name":"fraiseql","vers":"2.5.0","yanked":true}'
if index_body_has_version "$YANKED_BODY" "2.5.0"; then r=yes; else r=no; fi
check "index_has_version: yanked record still present -> yes" "$r" "yes"

# ── assert_sdk_version_matches (H30 honesty gate) ──────────────────────────────

set +e
assert_sdk_version_matches "2.8.0" "2.8.0" "Python SDK" >/dev/null 2>&1
rc=$?
set -e
check "sdk-version-match: equal versions pass (rc 0)" "$rc" "0"

# The exact frozen state: the manifest stuck at 2.1.6 while a v2.8.0 tag is cut.
# This is the gate that was missing for four releases (H30).
set +e
assert_sdk_version_matches "2.1.6" "2.8.0" "Python SDK" >/dev/null 2>&1
rc=$?
set -e
check "sdk-version-match: frozen manifest fails the publish (rc 1)" "$rc" "1"

# ── bump_python_sdk_version ────────────────────────────────────────────────────

cat > "$WORK/pyproject.toml" <<'EOF'
[project]
name = "fraiseql"
version = "2.1.6"
dependencies = ["httpx>=0.27"]

[tool.uv]
dev-dependencies = ["pytest>=8.0"]
EOF
cat > "$WORK/__init__.py" <<'EOF'
"""FraiseQL."""
__version__ = "2.1.6"
EOF

bump_python_sdk_version 2.8.0 "$WORK/pyproject.toml" "$WORK/__init__.py"
check "bump-py: pyproject [project] version → 2.8.0" \
    "$(grep -c '^version = "2.8.0"' "$WORK/pyproject.toml")" "1"
check "bump-py: __version__ → 2.8.0" \
    "$(grep -c '^__version__ = "2.8.0"' "$WORK/__init__.py")" "1"
check "bump-py: dependency pins untouched" \
    "$(grep -c 'httpx>=0.27' "$WORK/pyproject.toml")" "1"

# ── bump_ts_sdk_version ─────────────────────────────────────────────────────────

cat > "$WORK/package.json" <<'EOF'
{
  "name": "fraiseql",
  "version": "2.1.6",
  "dependencies": {
    "zod": "^3.22.0"
  }
}
EOF
cat > "$WORK/package-lock.json" <<'EOF'
{
  "name": "fraiseql",
  "version": "2.1.6",
  "lockfileVersion": 3,
  "requires": true,
  "packages": {
    "": {
      "name": "fraiseql",
      "version": "2.1.6",
      "license": "MIT"
    },
    "node_modules/zod": {
      "version": "3.22.0"
    }
  }
}
EOF
cat > "$WORK/index.ts" <<'EOF'
export const version = "2.0.0-alpha.1";
EOF

bump_ts_sdk_version 2.8.0 "$WORK/package.json" "$WORK/package-lock.json" "$WORK/index.ts"
check "bump-ts: package.json version → 2.8.0" \
    "$(grep -c '"version": "2.8.0"' "$WORK/package.json")" "1"
check "bump-ts: lockfile bumps both package-own versions" \
    "$(grep -c '"version": "2.8.0"' "$WORK/package-lock.json")" "2"
check "bump-ts: lockfile dependency version (zod 3.22.0) untouched" \
    "$(grep -c '"version": "3.22.0"' "$WORK/package-lock.json")" "1"
check "bump-ts: index.ts version constant → 2.8.0 (L-ts-version)" \
    "$(grep -c '^export const version = "2.8.0"' "$WORK/index.ts")" "1"

# ── bump_lockfile_package_version ──────────────────────────────────────────────
#
# The 2.15.0 and 2.16.0 cuts both bumped the Python and Rust SDK manifests and left
# their lockfiles recording the old version (#1225). The fixture carries a package
# that depends on the bumped one and a namesake prefix, neither of which may move.

cat > "$WORK/uv.lock" <<'EOF'
version = 1

[[package]]
name = "fraiseql"
version = "2.1.6"
source = { editable = "." }
dependencies = [
    { name = "fraiseql-extra" },
]

[[package]]
name = "fraiseql-extra"
version = "2.1.6"
dependencies = [
    { name = "fraiseql" },
]
EOF

bump_lockfile_package_version 2.8.0 "$WORK/uv.lock" fraiseql
check "bump-lock: the package's own record → 2.8.0" \
    "$(grep -A1 '^name = "fraiseql"$' "$WORK/uv.lock" | grep -c '^version = "2.8.0"')" "1"
check "bump-lock: a namesake-prefixed package is untouched" \
    "$(grep -A1 '^name = "fraiseql-extra"$' "$WORK/uv.lock" | grep -c '^version = "2.1.6"')" "1"
check "bump-lock: the lockfile format version is untouched" \
    "$(grep -c '^version = 1$' "$WORK/uv.lock")" "1"

if bump_lockfile_package_version 2.8.0 "$WORK/uv.lock" fraiseql-missing 2>/dev/null; then
    check "bump-lock: a lockfile without the package fails loudly" "rc=0" "rc≠0"
else
    check "bump-lock: a lockfile without the package fails loudly" "rc≠0" "rc≠0"
fi

# ── bump_lockfile_path_packages ────────────────────────────────────────────────
#
# The 2.16.0 cut bumped every fuzz manifest and left the fuzz workspaces' lockfiles
# recording their path packages at 2.15.0; fraiseql-client's sat at 2.3.0.
# tools/check-cargo-lock-path-versions.py is the gate. The fixture's path packages sit
# both before and after a registry one, and the registry record carries its `source`
# AFTER `version`, as cargo writes it — so a helper deciding line by line would already
# have rewritten that version by the time it learned the package was not a path one.

cat > "$WORK/fuzz.lock" <<'EOF'
# This file is automatically @generated by Cargo.
version = 4

[[package]]
name = "fraiseql-core"
version = "2.1.6"
dependencies = [
 "serde",
]

[[package]]
name = "serde"
version = "1.0.228"
source = "registry+https://github.com/rust-lang/crates.io-index"
checksum = "abc"

[[package]]
name = "fraiseql-core-fuzz"
version = "2.1.6"
dependencies = [
 "fraiseql-core",
]
EOF

bump_lockfile_path_packages 2.8.0 "$WORK/fuzz.lock"
check "bump-path-lock: a path package → 2.8.0" \
    "$(grep -A1 '^name = "fraiseql-core"$' "$WORK/fuzz.lock" | grep -c '^version = "2.8.0"')" "1"
check "bump-path-lock: the path package after a registry one → 2.8.0" \
    "$(grep -A1 '^name = "fraiseql-core-fuzz"$' "$WORK/fuzz.lock" | grep -c '^version = "2.8.0"')" "1"
check "bump-path-lock: a registry package is untouched" \
    "$(grep -A1 '^name = "serde"$' "$WORK/fuzz.lock" | grep -c '^version = "1.0.228"')" "1"
check "bump-path-lock: the lockfile format version is untouched" \
    "$(grep -c '^version = 4$' "$WORK/fuzz.lock")" "1"
check "bump-path-lock: nothing else changes (line count)" \
    "$(wc -l < "$WORK/fuzz.lock")" "22"

cat > "$WORK/registry-only.lock" <<'EOF'
version = 4

[[package]]
name = "serde"
version = "1.0.228"
source = "registry+https://github.com/rust-lang/crates.io-index"
EOF

if bump_lockfile_path_packages 2.8.0 "$WORK/registry-only.lock" 2>/dev/null; then
    check "bump-path-lock: a lockfile with no path package fails loudly" "rc=0" "rc≠0"
else
    check "bump-path-lock: a lockfile with no path package fails loudly" "rc≠0" "rc≠0"
fi

# ── bump_deploy_artifacts (#1129) ──────────────────────────────────────────────
#
# The fixtures carry the neighbouring version-shaped strings that a blanket rewrite
# would eat: the Dockerfile's `FROM rust:1.94.1-slim` toolchain pin (#1107's subject,
# not this helper's), the chart's `appVersion` sitting next to `version`, and a
# resource limit in values.yaml that looks nothing like a tag but shares the file.

cat > "$WORK/Dockerfile" <<'EOF'
FROM --platform=$BUILDPLATFORM rust:1.94.1-slim AS builder

FROM debian:bookworm-slim AS runtime

LABEL org.opencontainers.image.version="2.1.1" \
      org.opencontainers.image.vendor="FraiseQL"
EOF

cat > "$WORK/Chart.yaml" <<'EOF'
apiVersion: v2
name: fraiseql
type: application
version: 2.1.1
appVersion: "2.1.0"
EOF

cat > "$WORK/values.yaml" <<'EOF'
image:
  repository: ghcr.io/fraiseql/server
  pullPolicy: IfNotPresent
  tag: "2.8.0"

resources:
  limits:
    memory: 2.0.0Gi
EOF

# Image pins beyond the chart: the Compose stack (gated by check-deploy-versions since
# 2026-08-28, but never bumped: the first release after it would have reddened its own
# preflight) and the runbooks, which sat at 2.14.1 through 2.15.0. Neighbours that a
# blanket rewrite would eat: another service's image, the `$IMAGE_TAG` reference, prose.
cat > "$WORK/docker-compose.yml" <<'EOF'
services:
  fraiseql:
    image: fraiseql/server:2.14.1
  postgres:
    image: postgres:18-alpine
EOF

cat > "$WORK/runbook.md" <<'EOF'
IMAGE_TAG=2.14.1
docker pull ghcr.io/fraiseql/server:$IMAGE_TAG
     ghcr.io/fraiseql/server:2.14.1 --config /etc/fraiseql/server.toml
  ghcr.io/fraiseql/server-full:2.13.0 --config /etc/fraiseql/server.toml
Upgrading from 2.14.1 is covered in the changelog.
EOF

bump_deploy_artifacts 2.15.0 "$WORK/Dockerfile" "$WORK/Chart.yaml" "$WORK/values.yaml" \
    "$WORK/docker-compose.yml" "$WORK/runbook.md"

check "bump-deploy: compose server image → 2.15.0" \
    "$(grep -c 'image: fraiseql/server:2.15.0$' "$WORK/docker-compose.yml")" "1"
check "bump-deploy: compose postgres image untouched" \
    "$(grep -c 'image: postgres:18-alpine$' "$WORK/docker-compose.yml")" "1"
check "bump-deploy: runbook IMAGE_TAG → 2.15.0" \
    "$(grep -c '^IMAGE_TAG=2.15.0$' "$WORK/runbook.md")" "1"
check "bump-deploy: runbook \$IMAGE_TAG reference untouched" \
    "$(grep -c 'server:\$IMAGE_TAG$' "$WORK/runbook.md")" "1"
check "bump-deploy: runbook server image → 2.15.0" \
    "$(grep -c 'ghcr.io/fraiseql/server:2.15.0 --config' "$WORK/runbook.md")" "1"
check "bump-deploy: runbook server-full image → 2.15.0" \
    "$(grep -c 'ghcr.io/fraiseql/server-full:2.15.0 --config' "$WORK/runbook.md")" "1"
check "bump-deploy: a version in prose untouched" \
    "$(grep -c '^Upgrading from 2.14.1 is' "$WORK/runbook.md")" "1"

check "bump-deploy: OCI version label → 2.15.0" \
    "$(grep -c 'org.opencontainers.image.version="2.15.0"' "$WORK/Dockerfile")" "1"
# The one that matters: a version-shaped sed over the Dockerfile silently moves the
# toolchain floor, and nothing downstream would say so until a build broke.
check "bump-deploy: FROM rust:1.94.1-slim toolchain pin untouched" \
    "$(grep -c 'rust:1.94.1-slim' "$WORK/Dockerfile")" "1"
check "bump-deploy: chart version → 2.15.0" \
    "$(grep -c '^version: 2.15.0$' "$WORK/Chart.yaml")" "1"
check "bump-deploy: chart appVersion → \"2.15.0\" (quotes kept)" \
    "$(grep -c '^appVersion: "2.15.0"$' "$WORK/Chart.yaml")" "1"
# `version` and `appVersion` must remain two distinct lines. A substitution that
# collapsed them (or matched one twice) would leave a count other than 1 each.
check "bump-deploy: chart still has exactly one version: line" \
    "$(grep -c '^version: ' "$WORK/Chart.yaml")" "1"
check "bump-deploy: chart still has exactly one appVersion: line" \
    "$(grep -c '^appVersion: ' "$WORK/Chart.yaml")" "1"
check "bump-deploy: values image.tag → 2.15.0" \
    "$(grep -c 'tag: "2.15.0"' "$WORK/values.yaml")" "1"
check "bump-deploy: values repository untouched" \
    "$(grep -c 'repository: ghcr.io/fraiseql/server' "$WORK/values.yaml")" "1"
check "bump-deploy: unrelated version-shaped value untouched" \
    "$(grep -c 'memory: 2.0.0Gi' "$WORK/values.yaml")" "1"

# ── bump_doc_status_lines (#1134) ──────────────────────────────────────────────
#
# The fixture carries BOTH shapes check-docs-version.sh greps for and, crucially, a
# HISTORICAL reference on the same page. That gate's own header says historical mentions
# ("removed in vX.Y.Z") are legitimate; a helper that rewrote them would silently falsify
# the record of when something was removed — and nothing downstream would ever say so.

cat > "$WORK/value-proposition.md" <<'EOF'
# Value proposition

**Status**: v2.14.1 released

MySQL support was removed in v2.15.0 and will not return.

**FraiseQL** (v2.14.1 released) ships a production-ready core:
EOF

bump_doc_status_lines 2.16.0 "$WORK/value-proposition.md"

check "bump-docs: **Status** line rewritten" \
    "$(grep -c '^\*\*Status\*\*: v2.16.0 released$' "$WORK/value-proposition.md")" "1"
check "bump-docs: parenthesised status form rewritten" \
    "$(grep -c '(v2.16.0 released)' "$WORK/value-proposition.md")" "1"
# The one that matters: a historical mention is not a status claim.
check "bump-docs: historical 'removed in v2.15.0' untouched" \
    "$(grep -c 'removed in v2.15.0' "$WORK/value-proposition.md")" "1"
check "bump-docs: no stale released-version claim remains" \
    "$(grep -c 'v2.14.1 released' "$WORK/value-proposition.md")" "0"

# A file that does not exist is skipped, not a hard error: RELEASE_FILES and the helper's
# argument list are maintained by hand and a rename should not abort a release mid-bump.
bump_doc_status_lines 2.16.0 "$WORK/does-not-exist.md"
check "bump-docs: a missing file is skipped, not fatal" "$?" "0"

# ── bump_compiled_schema_stamps (#1304) ────────────────────────────────────────
#
# The fixture carries a SECOND version-shaped string on the next line. A helper anchored
# on a bare version shape rather than on the key would rewrite `api_version` too — a
# compiled-schema field with an unrelated meaning, and one nothing downstream checks.

cat > "$WORK/schema.compiled.json" <<'EOF'
{
  "fraiseql_version": "2.15.0",
  "api_version": "1.0.0",
  "types": [],
  "queries": []
}
EOF

bump_compiled_schema_stamps 2.16.0 "$WORK/schema.compiled.json"

check "bump-stamp: the producing build is rewritten" \
    "$(grep -c '"fraiseql_version": "2.16.0"' "$WORK/schema.compiled.json")" "1"
# The one that matters: a different version-shaped field is not a build stamp.
check "bump-stamp: api_version untouched" \
    "$(grep -c '"api_version": "1.0.0"' "$WORK/schema.compiled.json")" "1"
check "bump-stamp: no stale stamp remains" \
    "$(grep -c '"fraiseql_version": "2.15.0"' "$WORK/schema.compiled.json")" "0"

# An artifact carrying no stamp at all is left alone rather than half-edited: the gate
# reports it, and a release script inventing a key is how a malformed artifact ships.
printf '{\n  "types": []\n}\n' > "$WORK/unstamped.compiled.json"
bump_compiled_schema_stamps 2.16.0 "$WORK/unstamped.compiled.json"
check "bump-stamp: an unstamped artifact is not invented into" \
    "$(grep -c 'fraiseql_version' "$WORK/unstamped.compiled.json")" "0"

bump_compiled_schema_stamps 2.16.0 "$WORK/no-such-schema.compiled.json"
check "bump-stamp: a missing file is skipped, not fatal" "$?" "0"

# ── bump_readme_install_snippet ────────────────────────────────────────────────
#
# The step this replaces was either a no-op or a corruption of the release record, and
# which one you got was decided by prose elsewhere in the file (#1146). Both halves are
# asserted here, against a README carrying the exact two lines that produced the defect.

cat >"$WORK/README.md" <<'FIXTURE'
# FraiseQL

Non-PostgreSQL adapters were removed in v2.15.0 — they had never been exercised
against a real database and failed on the primary query shape.

```toml
[dependencies]
fraiseql = { version = "2.8", features = ["server"] }
```
FIXTURE

bump_readme_install_snippet 2.16.0 "$WORK/README.md"

check "bump-readme: install snippet pinned to the release version" \
    "$(grep -c 'fraiseql = { version = "2.16.0", features = \["server"\] }' "$WORK/README.md")" "1"
check "bump-readme: the stale 2.8 pin is gone" \
    "$(grep -c 'version = "2.8"' "$WORK/README.md")" "0"
# THE one that matters. The old step's blanket `s/vX.Y.Z/v${VERSION}/g` rewrote this
# sentence about a PAST removal — corrupting the release record — whenever its guard
# happened not to fire.
check "bump-readme: the historical 'removed in v2.15.0' sentence is untouched" \
    "$(grep -c 'removed in v2.15.0' "$WORK/README.md")" "1"

# And the other half: the old guard was `grep -qF "v${VERSION}"`, which that same
# historical sentence satisfies — so cutting 2.15.0 printed "already at v2.15.0 —
# skipping" and did nothing. The anchored helper has no guard to be fooled.
cat >"$WORK/README-guard.md" <<'FIXTURE'
Non-PostgreSQL adapters were removed in v2.15.0 — a past change.
fraiseql = { version = "2.8", features = ["server"] }
FIXTURE
bump_readme_install_snippet 2.15.0 "$WORK/README-guard.md"
check "bump-readme: a historical mention of the SAME version does not skip the bump" \
    "$(grep -c 'version = "2.15.0"' "$WORK/README-guard.md")" "1"

bump_readme_install_snippet 2.16.0 "$WORK/no-such-readme.md"
check "bump-readme: a missing file is skipped, not fatal" "$?" "0"

# ── bump_config_schema_urls ────────────────────────────────────────────────────
#
# Each configuration schema's `$id` and every documented URL move to the tag; a
# version-shaped string that is not such a URL (a past release, another file's path) does
# not.

cat >"$WORK/schema.json" <<'FIXTURE'
{
  "$id": "https://raw.githubusercontent.com/fraiseql/fraiseql/v2.19.1/docs/schemas/fraiseql.toml.schema.json",
  "description": "Shipped in v2.19.1."
}
FIXTURE
cat >"$WORK/page.md" <<'FIXTURE'
#:schema https://raw.githubusercontent.com/fraiseql/fraiseql/v2.19.1/docs/schemas/fraiseql.toml.schema.json
See https://raw.githubusercontent.com/fraiseql/fraiseql/v2.19.1/docs/other.json, from v2.19.1.
#:schema https://raw.githubusercontent.com/fraiseql/fraiseql/v2.19.1/docs/schemas/fraiseql-server.schema.json
FIXTURE
cat >"$WORK/server-schema.json" <<'FIXTURE'
{
  "$id": "https://raw.githubusercontent.com/fraiseql/fraiseql/v2.19.1/docs/schemas/fraiseql-server.schema.json"
}
FIXTURE
cat >"$WORK/authoring-schema.json" <<'FIXTURE'
{
  "$id": "https://raw.githubusercontent.com/fraiseql/fraiseql/v2.19.1/docs/schemas/fraiseql-authoring.schema.json"
}
FIXTURE
cat >"$WORK/authoring-page.md" <<'FIXTURE'
"$schema": "https://raw.githubusercontent.com/fraiseql/fraiseql/v2.19.1/docs/schemas/fraiseql-authoring.schema.json"
FIXTURE

bump_config_schema_urls 2.20.0 "$WORK/schema.json" "$WORK/server-schema.json" "$WORK/page.md" \
    "$WORK/authoring-schema.json" "$WORK/authoring-page.md" "$WORK/no-such-page.md"
check "bump-toml-schema: a missing file is skipped, not fatal" "$?" "0"
check "bump-toml-schema: the \$id names the release" \
    "$(grep -c 'fraiseql/v2.20.0/docs/schemas/fraiseql.toml.schema.json' "$WORK/schema.json")" "1"
check "bump-toml-schema: a page's URL names the release" \
    "$(grep -c 'fraiseql/v2.20.0/docs/schemas/fraiseql.toml.schema.json' "$WORK/page.md")" "1"
check "bump-toml-schema: prose naming a past version is untouched" \
    "$(grep -c 'v2.19.1\.' "$WORK/schema.json")" "1"
check "bump-toml-schema: another file's URL at that tag is untouched" \
    "$(grep -c 'v2.19.1/docs/other.json' "$WORK/page.md")" "1"
check "bump-server-schema: the server schema's \$id names the release" \
    "$(grep -c 'fraiseql/v2.20.0/docs/schemas/fraiseql-server.schema.json' "$WORK/server-schema.json")" "1"
check "bump-server-schema: a page's server schema URL names the release" \
    "$(grep -c 'fraiseql/v2.20.0/docs/schemas/fraiseql-server.schema.json' "$WORK/page.md")" "1"
check "bump-authoring-schema: the schema document schema's \$id names the release" \
    "$(grep -c 'fraiseql/v2.20.0/docs/schemas/fraiseql-authoring.schema.json' "$WORK/authoring-schema.json")" "1"
check "bump-authoring-schema: a page's schema document URL names the release" \
    "$(grep -c 'fraiseql/v2.20.0/docs/schemas/fraiseql-authoring.schema.json' "$WORK/authoring-page.md")" "1"

# ── rotate_changelog_links ─────────────────────────────────────────────────────
#
# Without the link definitions every `## [x.y.z]` heading is a dead link on GitHub and
# on the release page (#1131). Writing the block once is not enough — it goes stale one
# release later, which is how #1129, #1134 and #1146 all happened. So the rotation is
# part of the cut, and it is asserted here.

REPO_URL="https://example.invalid/o/r"
cat >"$WORK/CHANGELOG.md" <<FIXTURE
## [Unreleased]

## [2.14.1] - 2026-07-24

[Unreleased]: ${REPO_URL}/compare/v2.14.1...HEAD
[2.14.1]: ${REPO_URL}/compare/v2.14.0...v2.14.1
FIXTURE

rotate_changelog_links 2.15.0 "$WORK/CHANGELOG.md" "$REPO_URL"

check "rotate-links: the cut version gets a compare definition" \
    "$(grep -c "^\[2.15.0\]: ${REPO_URL}/compare/v2.14.1...v2.15.0$" "$WORK/CHANGELOG.md")" "1"
check "rotate-links: [Unreleased] now compares from the version just cut" \
    "$(grep -c "^\[Unreleased\]: ${REPO_URL}/compare/v2.15.0...HEAD$" "$WORK/CHANGELOG.md")" "1"
check "rotate-links: the previous release's definition is left alone" \
    "$(grep -c "^\[2.14.1\]: ${REPO_URL}/compare/v2.14.0...v2.14.1$" "$WORK/CHANGELOG.md")" "1"
check "rotate-links: exactly one [Unreleased] definition remains" \
    "$(grep -c '^\[Unreleased\]: ' "$WORK/CHANGELOG.md")" "1"

# Idempotent: tools/release.sh is re-run after a partial failure, and every other step
# here checks whether it is already done before acting.
rotate_changelog_links 2.15.0 "$WORK/CHANGELOG.md" "$REPO_URL"
check "rotate-links: re-running does not duplicate the version definition" \
    "$(grep -c '^\[2.15.0\]: ' "$WORK/CHANGELOG.md")" "1"
check "rotate-links: re-running leaves [Unreleased] where it is" \
    "$(grep -c "^\[Unreleased\]: ${REPO_URL}/compare/v2.15.0...HEAD$" "$WORK/CHANGELOG.md")" "1"

# A missing block is a hard error, not a silent skip: cutting without it ships every
# heading as a dead link again, which is the state #1131 was filed for.
printf '## [Unreleased]\n\n## [2.14.1] - 2026-07-24\n' >"$WORK/CHANGELOG-noblock.md"
set +e
rotate_changelog_links 2.15.0 "$WORK/CHANGELOG-noblock.md" "$REPO_URL" >/dev/null 2>&1
rc=$?
set -e
check "rotate-links: a missing link block fails loudly" "$rc" "1"

# ── fold_unreleased_into_version ───────────────────────────────────────────────
# Versions come from the tree's own CHANGELOG, never a literal: a literal is how a
# self-test stops matching at the next bump and passes vacuously.

CUR="$(sed -nE 's/^## \[([0-9]+\.[0-9]+\.[0-9]+)\] - .*/\1/p' "$REPO_ROOT/CHANGELOG.md" | sed -n 1p)"
PREV="$(sed -nE 's/^## \[([0-9]+\.[0-9]+\.[0-9]+)\] - .*/\1/p' "$REPO_ROOT/CHANGELOG.md" | sed -n 2p)"
check "fold: the tree names two versions to test with" "$([[ -n "$CUR" && -n "$PREV" && "$CUR" != "$PREV" ]] && echo yes)" "yes"
TODAY="$(date +%Y-%m-%d)"

write_unfolded() {
    cat > "$WORK/CHANGELOG-fold.md" <<EOF
# Changelog

## [Unreleased]

### Fixed

- new fix

### Added

- new feature

## [${CUR}] - 2000-01-02

### Breaking

- old break

### Fixed

- old fix

## [${PREV}] - 2000-01-01

### Fixed

- released fix
EOF
}

write_unfolded
fold_unreleased_into_version "$CUR" "$TODAY" "$WORK/CHANGELOG-fold.md"
F="$WORK/CHANGELOG-fold.md"
check "fold: the section is re-dated"                    "$(grep -c "^## \[${CUR}\] - ${TODAY}$" "$F")" "1"
check "fold: one section for the version, not two"       "$(grep -c "^## \[${CUR}\]" "$F")" "1"
check "fold: [Unreleased] is left empty" \
    "$(awk '/^## \[Unreleased\]/{f=1;next} /^## \[/{f=0} f && NF' "$F" | wc -l | tr -d ' ')" "0"
section="$(awk -v h="## [${CUR}]" 'index($0,h)==1{f=1;next} /^## \[/{f=0} f' "$F")"
check "fold: one ### Fixed in the section"               "$(grep -c '^### Fixed$' <<<"$section")" "1"
check "fold: the unreleased fix comes first"             "$(grep -E '^- (new|old) fix$' <<<"$section" | head -1)" "- new fix"
check "fold: both fixes kept"                            "$(grep -cE '^- (new|old) fix$' <<<"$section")" "2"
check "fold: headings in Keep a Changelog order" \
    "$(grep '^### ' <<<"$section" | tr '\n' ',')" "### Breaking,### Added,### Fixed,"
check "fold: the released section is untouched" \
    "$(awk -v h="## [${PREV}]" 'index($0,h)==1{f=1;next} f' "$F" | grep -c '^- released fix$')" "1"
check "fold: the released section keeps its date"        "$(grep -c "^## \[${PREV}\] - 2000-01-01$" "$F")" "1"

before="$(sed "s/^## \[${CUR}\] - .*/X/" "$F")"
fold_unreleased_into_version "$CUR" "$TODAY" "$F"
check "fold: idempotent with nothing unreleased"         "$(sed "s/^## \[${CUR}\] - .*/X/" "$F")" "$before"

# Folding into a released section (one that is not directly below [Unreleased]) is refused.
write_unfolded
set +e
fold_unreleased_into_version "$PREV" "$TODAY" "$WORK/CHANGELOG-fold.md" >/dev/null 2>&1
rc=$?
set -e
check "fold: a section below the untagged one is refused" "$rc" "1"
check "fold: and the file is left as it was"             "$(grep -c '^- new fix$' "$WORK/CHANGELOG-fold.md")" "1"

set +e
fold_unreleased_into_version "${CUR}9" "$TODAY" "$WORK/CHANGELOG-fold.md" >/dev/null 2>&1
rc=$?
set -e
check "fold: a version with no section is refused"       "$rc" "1"

# ── stage_release_files ────────────────────────────────────────────────────────

# A release file list is globs over the tree, and a local build can leave a file the
# globs match that git ignores (a fuzz crate's own Cargo.lock): `git add` refuses it, which
# aborted the 2.17.0 prepare commit. Only tracked paths are staged; the rest are skipped.
STAGE="$WORK/stage"
git init -q "$STAGE"
(
    cd "$STAGE"
    git config user.email t@t && git config user.name t
    echo "Cargo.lock" > .gitignore
    echo 1 > tracked.toml
    git add .gitignore tracked.toml && git commit -qm init
    echo 2 > tracked.toml
    echo local > Cargo.lock
    set +e
    stage_release_files tracked.toml Cargo.lock absent.json >/dev/null 2>&1
    echo $? > rc
    set -e
)
check "stage: succeeds beside an ignored file"      "$(cat "$STAGE/rc")" "0"
check "stage: the tracked file is staged"           "$(git -C "$STAGE" diff --cached --name-only)" "tracked.toml"
check "stage: the ignored file is left untracked"   "$(git -C "$STAGE" ls-files Cargo.lock)" ""

# ── guard_mutant_sweep_gate ────────────────────────────────────────────────────
# A tag needs a green guard-mutants sweep of its tree: a run of the workflow on the commit
# itself, or on one that differs from it only in files the release commit writes. `gh` is
# a stub that prints GH_OUT and exits GH_RC. Every way the answer can be unknown refuses.

SWEEP="$WORK/sweep"
git init -q "$SWEEP"
(
    cd "$SWEEP"
    git config user.email t@t && git config user.name t
    mkdir -p src && echo 1 > Cargo.toml && echo 1 > src/guard.rs && echo 1 > CHANGELOG.md
    git add . && git commit -qm swept
    echo 2 > Cargo.toml && echo 2 > CHANGELOG.md && git commit -qam bump
    git checkout -q -b weakened HEAD~1
    echo 2 > src/guard.rs && git commit -qam weakened
    git checkout -q -
)
SWEPT="$(git -C "$SWEEP" rev-parse HEAD~1)"
BUMP="$(git -C "$SWEEP" rev-parse HEAD)"
WEAK="$(git -C "$SWEEP" rev-parse weakened)"
mkdir -p "$WORK/bin"
cat > "$WORK/bin/gh" <<'EOF'
#!/usr/bin/env bash
[[ -n "${GH_ARGS:-}" ]] && printf '%s\n' "$*" > "$GH_ARGS"
printf '%s' "${GH_OUT:-}"
exit "${GH_RC:-0}"
EOF
chmod +x "$WORK/bin/gh"

# sweep_gate <release-sha> <gh-output> [gh-rc] [skip]: the exit status of GATE, run with
# its skip variable SKIP_VAR set to [skip], then its output.
sweep_gate() {
    local out rc
    set +e
    out="$(cd "$SWEEP" && export "${SKIP_VAR}=${4:-}" && PATH="$WORK/bin:$PATH" \
        GH_OUT="$2" GH_RC="${3:-0}" "$GATE" 9.9.9 "$1" Cargo.toml CHANGELOG.md 2>&1)"
    rc=$?
    set -e
    printf '%s\n%s' "$rc" "$out"
}
rc_of() { head -1 <<<"$1"; }
says() { tail -n +2 <<<"$1" | grep -c -- "$2" || true; }

# gate_checks <gate> <name> <skip-var> <workflow>: every verdict of one sweep gate.
gate_checks() {
    GATE="$1" SKIP_VAR="$3"
    local name="$2" workflow="$4" r
    r="$(sweep_gate "$BUMP" "$SWEPT completed success")"
    check "$name: a green sweep of a tree that differs only in release files passes" "$(rc_of "$r")" "0"
    r="$(sweep_gate "$WEAK" "$WEAK completed success")"
    check "$name: a green sweep of the commit itself passes" "$(rc_of "$r")" "0"
    r="$(sweep_gate "$BUMP" "$BUMP in_progress
$SWEPT completed success")"
    check "$name: a sweep still running is passed over for a finished one" "$(rc_of "$r")" "0"

    r="$(sweep_gate "$BUMP" "none")"
    check "$name: no sweep at all refuses"              "$(rc_of "$r")" "1"
    check "$name: ... and says none ran"                "$(says "$r" "no $name sweep has run")" "1"
    r="$(sweep_gate "$BUMP" "$SWEPT completed failure")"
    check "$name: a red sweep of the tree refuses"      "$(rc_of "$r")" "1"
    check "$name: ... and names its conclusion"         "$(says "$r" "concluded failure")" "1"
    r="$(sweep_gate "$BUMP" "$BUMP completed failure
$SWEPT completed success")"
    check "$name: a newer red sweep outweighs an older green one" "$(rc_of "$r")" "1"
    r="$(sweep_gate "$WEAK" "$SWEPT completed success")"
    check "$name: a green sweep of a tree that differs in other files refuses" "$(rc_of "$r")" "1"
    check "$name: ... and names a differing file"       "$(says "$r" "src/guard.rs")" "1"
    r="$(sweep_gate "$BUMP" "$SWEPT completed success" 1)"
    check "$name: gh failing refuses"                   "$(rc_of "$r")" "1"
    check "$name: ... and says it could not read the runs" "$(says "$r" "could not read")" "1"
    r="$(sweep_gate "$BUMP" "")"
    check "$name: gh printing nothing refuses"          "$(rc_of "$r")" "1"
    r="$(sweep_gate "$BUMP" "0000000000000000000000000000000000000000 completed success")"
    check "$name: a run of a commit this clone lacks refuses" "$(rc_of "$r")" "1"
    r="$(sweep_gate "$BUMP" "none" 0 1)"
    check "$name: $SKIP_VAR passes"                     "$(rc_of "$r")" "0"
    check "$name: ... and says the sweep was not checked" "$(says "$r" "$SKIP_VAR set")" "1"
    r="$(SKIP_GUARD_MUTANTS=1 SKIP_ENV_FLIP=1 sweep_gate "$BUMP" "none")"
    check "$name: only its own skip variable skips it"  "$(rc_of "$r")" "1"
    r="$(GH_ARGS="$WORK/gh-args" sweep_gate "$BUMP" "none")"
    check "$name: it reads the runs of $workflow"       "$(grep -c -- "--workflow $workflow " "$WORK/gh-args")" "1"
    check "$name: a refusal prints the remedy"          "$(says "$r" "gh workflow run $workflow")" "1"
}
gate_checks guard_mutant_sweep_gate guard-mutants SKIP_GUARD_MUTANTS dagger-guard-mutants.yml
gate_checks env_flip_sweep_gate env-flip SKIP_ENV_FLIP dagger-env-flip.yml

# release.sh asks before it tags: a call of the gate that stops the script on a refusal
# comes before `git tag -a`. Anchored on the call, so a comment naming the gate is no match.
gate_line="$(grep -nE '^guard_mutant_sweep_gate .*\|\| exit 1$' "$REPO_ROOT/tools/release.sh" | head -1 | cut -d: -f1 || true)"
tag_line="$(grep -n 'git tag -a' "$REPO_ROOT/tools/release.sh" | head -1 | cut -d: -f1 || true)"
check "sweep: release.sh runs the gate before it tags" \
    "$([[ -n "$gate_line" && -n "$tag_line" && "$gate_line" -lt "$tag_line" ]] && echo yes || echo no)" "yes"
# The env-flip gate is the call right after it, stopping the script the same way.
env_line="$(grep -nE '^env_flip_sweep_gate .*\|\| exit 1$' "$REPO_ROOT/tools/release.sh" | head -1 | cut -d: -f1 || true)"
next_call="$(awk -v from="${gate_line:-0}" 'NR > from && /^[a-z_]+_gate / { print NR; exit }' "$REPO_ROOT/tools/release.sh")"
check "sweep: release.sh runs the env-flip gate right after it, before it tags" \
    "$([[ -n "$env_line" && "$env_line" == "$next_call" && "$env_line" -lt "$tag_line" ]] && echo yes || echo no)" "yes"

# ── Summary ────────────────────────────────────────────────────────────────────

echo ""
if [[ "$TESTS_FAILED" -eq 0 ]]; then
    echo "release_helpers_test: all ${TESTS_RUN} checks passed."
else
    echo "release_helpers_test: ${TESTS_FAILED}/${TESTS_RUN} checks FAILED." >&2
    exit 1
fi
