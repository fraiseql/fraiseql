#!/usr/bin/env bash
# FraiseQL release preparation script.
#
# Usage:
#   bash tools/release.sh <version>
#   make release VERSION=x.y.z
#
# Performs:
#   1. Validates VERSION as a semver string.
#   2. Bumps version in workspace Cargo.toml and all crate Cargo.toml files.
#   3. Updates CHANGELOG.md — promotes [Unreleased] to a versioned section, or, on a
#      re-cut of an untagged version, folds it into that section and re-dates it.
#   4. Pins README.md's install snippet to the version being released.
#   5. Commits all changes.
#   6. Creates an annotated git tag with the CHANGELOG notes as the message.
#
# The script is idempotent: re-running after a partial failure is safe because
# each step checks whether it is already done (grep / git status) before acting.
set -euo pipefail

# ── Helpers ─────────────────────────────────────────────────────────────────────

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=tools/lib/release_helpers.sh
source "$SCRIPT_DIR/lib/release_helpers.sh"

# ── Arguments ──────────────────────────────────────────────────────────────────

VERSION="${1:?Usage: $0 <version>    Example: $0 2.2.0}"

# ── Semver validation ──────────────────────────────────────────────────────────

if ! [[ "$VERSION" =~ ^[0-9]+\.[0-9]+\.[0-9]+(-[a-zA-Z0-9.]+)?(\+[a-zA-Z0-9.]+)?$ ]]; then
    echo "ERROR: '$VERSION' is not a valid semver string." >&2
    echo "       Expected format: MAJOR.MINOR.PATCH[-prerelease][+build]" >&2
    exit 1
fi

# ── Guard: must be run from repository root ────────────────────────────────────

REPO_ROOT="$(git rev-parse --show-toplevel 2>/dev/null || true)"
if [[ -z "$REPO_ROOT" ]]; then
    echo "ERROR: not inside a git repository." >&2
    exit 1
fi
cd "$REPO_ROOT"

echo "==> Preparing release v${VERSION}"
echo ""

# ── Step 1: Bump version in Cargo.toml files ──────────────────────────────────

echo "[1/7] Bumping version in Cargo.toml files..."

# Only update the workspace.package.version line in the root Cargo.toml
# to avoid accidental updates to dependency version pins.
if grep -q "^version = \"${VERSION}\"" Cargo.toml; then
    echo "      Already at version ${VERSION} in root Cargo.toml — skipping."
else
    # Update workspace.package.version
    sed -i "s/^version = \"[0-9][^\"]*\"/version = \"${VERSION}\"/" Cargo.toml
    echo "      Updated root Cargo.toml"
fi

# Bump the internal [workspace.dependencies] floors so a release that uses a
# brand-new cross-crate API doesn't resolve an older *published* sibling at
# `cargo publish --dry-run` time (the v2.4.0 cut compile-failed on exactly this).
# fraiseql-cli is left loose on purpose — see lib/release_helpers.sh.
bump_internal_dep_floors "$VERSION" Cargo.toml
echo "      Bumped internal dependency floors."

# Update [package] version in every standalone-versioned manifest (not
# [dependencies] lines). Members of the main workspace inherit the version via
# `version.workspace = true` and are bumped by the root edit above, so the awk
# below is a no-op for them. It only rewrites manifests that carry a literal
# `[package].version`: the 8 fuzz crates (their own workspaces) and the Rust
# SDK manifests under sdks/official/fraiseql-rust/ (also their own workspace).
while IFS= read -r crate_toml; do
    if grep -q "^version = \"${VERSION}\"" "$crate_toml"; then
        continue
    fi
    # Replace version = "x.y.z" only in the [package] section (first occurrence)
    # Using awk to limit replacement to the block before the first [dependencies]
    awk -v ver="$VERSION" '
        /^\[/ { in_package=0 }
        /^\[package\]/ { in_package=1 }
        in_package && /^version = / { sub(/"[^"]*"/, "\"" ver "\""); in_package=0 }
        { print }
    ' "$crate_toml" > "${crate_toml}.tmp" && mv "${crate_toml}.tmp" "$crate_toml"
done < <(find crates sdks/official/fraiseql-rust -name "Cargo.toml" -not -path "*/target/*")

# Bump the Python and TypeScript SDK manifests in lockstep with the crates.
# Without this the manifests stay frozen, the publish jobs build the stale
# version, and twine --skip-existing / npm "already published" silently no-op
# every release — the audit found v2.3.0–v2.6.0 SDKs never actually shipped (H30).
bump_python_sdk_version "$VERSION" \
    sdks/official/fraiseql-python/pyproject.toml \
    sdks/official/fraiseql-python/src/fraiseql/__init__.py
bump_ts_sdk_version "$VERSION" \
    sdks/official/fraiseql-typescript/package.json \
    sdks/official/fraiseql-typescript/package-lock.json \
    sdks/official/fraiseql-typescript/src/index.ts
echo "      Bumped Python + TypeScript SDK manifests."

# The Python and Rust SDK lockfiles record the SDK's own version. Left behind, the
# SDK suites' `--locked` installs and tools/check-sdk-lockfile-freshness.py (the
# REQUIRED preflight check) refuse the release commit, as they did the 2.16.0 cut
# (#1225). package-lock.json is bumped with its manifest above.
bump_lockfile_package_version "$VERSION" sdks/official/fraiseql-python/uv.lock fraiseql
bump_lockfile_package_version "$VERSION" sdks/official/fraiseql-rust/Cargo.lock fraiseql-rust
echo "      Bumped the Python and Rust SDK lockfiles."

# The fuzz workspaces and the Rust SDK's nested fraiseql-client are workspaces of their
# own, so `cargo check --workspace` below never rewrites their lockfiles, and none of
# their builds runs `--locked`. The 2.16.0 cut left the fuzz locks recording 2.15.0 and
# fraiseql-client's 2.3.0. tools/check-cargo-lock-path-versions.py (ShellGates → the
# REQUIRED preflight check) fails the release commit if this loop is ever removed.
for lock in crates/*/fuzz/Cargo.lock sdks/official/fraiseql-rust/fraiseql-client/Cargo.lock; do
    bump_lockfile_path_packages "$VERSION" "$lock"
done
echo "      Bumped the fuzz and fraiseql-client lockfiles."

# Bump the shipped deployment artifacts too. Until #1129 nothing here touched them,
# so the Dockerfile's OCI label sat at 2.1.1 and the Helm chart at 2.1.1/2.1.0 while
# the product shipped 2.14.1. tools/check-deploy-versions.sh (ShellGates) fails the
# moment they drift again — including immediately after this script runs, if this
# call is ever removed.
#
# The Compose stack and the runbooks pin the server image too. Compose has been gated
# since 2026-08-28 and was never bumped here, so the first release after it would have
# failed its own preflight; the runbooks sat at 2.14.1 through 2.15.0.
bump_deploy_artifacts "$VERSION" \
    Dockerfile \
    deploy/kubernetes/helm/fraiseql/Chart.yaml \
    deploy/kubernetes/helm/fraiseql/values.yaml \
    docker-compose.yml \
    docs/runbooks/*.md
echo "      Bumped Dockerfile label + Helm chart/values + Compose and runbook image pins."

# Restamp the compiled schemas CI boots. Since #1304 the server refuses an artifact
# produced by another build, so a release commit that leaves these naming the previous
# version ships a smoke test that cannot start the server it is smoke-testing.
# tools/check-compiled-schema-stamp.sh (ShellGates → the REQUIRED preflight check) fails
# on the release branch if this call is ever removed, and it now discovers all four.
#
# The federation pair is booted by `integration (federation)`, not by a workflow: the
# Dagger leg mounts them and starts a subgraph server on each. They were unstamped when
# #1304 landed and took that leg down; a bump that skipped them would do it again.
#
# One list for the restamp and for the release commit (step 5): the 2.16.0 and 2.17.0 cuts
# restamped these and left them out of the commit.
STAMPED_SCHEMAS=(
    docker/e2e/schema.compiled.json
    docker/e2e/schema.with-source.compiled.json
    crates/fraiseql-server/tests/fixtures/federation/schema_users.json
    crates/fraiseql-server/tests/fixtures/federation/schema_reviews.json
)
bump_compiled_schema_stamps "$VERSION" "${STAMPED_SCHEMAS[@]}"
echo "      Restamped the CI-booted compiled schemas."

# Rewrite the docs' `vX.Y.Z released` status lines. tools/check-docs-version.sh enforces
# them and runs in ShellGates → the REQUIRED preflight check, so without this the release
# commit turns that gate red and the release branch cannot pass CI (#1134).
bump_doc_status_lines "$VERSION" \
    docs/value-proposition.md \
    docs/architecture/overview.md
echo "      Bumped docs status lines."

echo "      Done."

# ── Step 2: Update CHANGELOG.md ───────────────────────────────────────────────

echo "[2/7] Updating CHANGELOG.md..."

CHANGELOG="CHANGELOG.md"
DATE=$(date +%Y-%m-%d)
VERSIONED_HEADER="## [${VERSION}] - ${DATE}"

if grep -qE "^## \[${VERSION//./\\.}\] - " "$CHANGELOG"; then
    # A section for this version exists: a re-cut of a version prepared but never
    # tagged. Fold what landed since into it and re-date it, rather than adding a
    # second section (the old check compared against today's date, so a re-cut on
    # another day did exactly that). A tagged version's section is history.
    if git rev-parse -q --verify "refs/tags/v${VERSION}" >/dev/null; then
        echo "ERROR: v${VERSION} is already tagged; its CHANGELOG section is closed." >&2
        exit 1
    fi
    fold_unreleased_into_version "$VERSION" "$DATE" "$CHANGELOG"
    echo "      Folded [Unreleased] into the existing [${VERSION}] section, dated ${DATE}."
else
    # Insert versioned section after the [Unreleased] line
    # Produces:  ## [Unreleased]
    #            (blank line)
    #            ## [x.y.z] - YYYY-MM-DD
    sed -i "s/^## \[Unreleased\]/## [Unreleased]\n\n${VERSIONED_HEADER}/" "$CHANGELOG"
    echo "      Added ${VERSIONED_HEADER} to CHANGELOG.md"
fi

# Rotate the Keep a Changelog link definitions so the new heading is not a dead
# link and [Unreleased] stops comparing from the previous release (#1131).
# Idempotent, like every other step here.
rotate_changelog_links "$VERSION" "$CHANGELOG"
echo "      Rotated CHANGELOG link definitions."

# ── Step 3: Pin README.md's install snippet ───────────────────────────────────

echo "[3/7] Pinning README.md install snippet..."

README="README.md"
# The README has no version badge — the only version-tracking text on the page is the
# Rust install snippet. This step used to guard on `grep -qF "v${VERSION}"`, which a
# HISTORICAL sentence about a past removal satisfied, so it printed "already at
# v${VERSION} — skipping" and did nothing; and its blanket `sed` would have rewritten
# that same historical sentence had the guard ever missed. Anchored now, on what the
# line means (#1146).
bump_readme_install_snippet "$VERSION" "$README"
echo "      README install snippet pinned to ${VERSION}."

# The configuration JSON Schema URLs (fraiseql.toml's and the server's file's) are the
# committed schemas at this tag: each one's `$id`, and every page that gives one.
CONFIG_SCHEMAS=(docs/schemas/fraiseql.toml.schema.json docs/schemas/fraiseql-server.schema.json
    docs/schemas/fraiseql-authoring.schema.json)
CONFIG_SCHEMA_URL_FILES=("${CONFIG_SCHEMAS[@]}")
while IFS= read -r page; do
    CONFIG_SCHEMA_URL_FILES+=("$page")
done < <(grep -rlF --include='*.md' "${CONFIG_SCHEMAS[@]/#/-e}" docs README.md || true)
bump_config_schema_urls "$VERSION" "${CONFIG_SCHEMA_URL_FILES[@]}"
echo "      configuration JSON Schema URLs pinned to v${VERSION}."

# ── Step 4: cargo check to validate version bump didn't break anything ─────────

echo "[4/7] Running cargo check..."
cargo check --workspace --quiet
echo "      cargo check passed."

# ── Step 5: Git commit ────────────────────────────────────────────────────────

echo "[5/7] Committing..."
COMMIT_MSG="chore(release): prepare v${VERSION}"

# Stage every manifest the bump step can touch: the root, all workspace
# members, the 8 fuzz crates, and the Rust SDK manifests — plus Cargo.lock,
# CHANGELOG, and README. The fuzz/SDK globs were previously omitted, which left
# their bumped versions unstaged and forced a manual `git add` each release.
RELEASE_FILES=(
    Cargo.toml
    crates/*/Cargo.toml
    crates/*/fuzz/Cargo.toml
    crates/*/fuzz/Cargo.lock
    sdks/official/fraiseql-rust/Cargo.toml
    sdks/official/fraiseql-rust/fraiseql-client/Cargo.lock
    sdks/official/fraiseql-rust/*/Cargo.toml
    sdks/official/fraiseql-rust/Cargo.lock
    sdks/official/fraiseql-python/pyproject.toml
    sdks/official/fraiseql-python/uv.lock
    sdks/official/fraiseql-python/src/fraiseql/__init__.py
    sdks/official/fraiseql-typescript/package.json
    sdks/official/fraiseql-typescript/package-lock.json
    sdks/official/fraiseql-typescript/src/index.ts
    Dockerfile
    deploy/kubernetes/helm/fraiseql/Chart.yaml
    deploy/kubernetes/helm/fraiseql/values.yaml
    docker-compose.yml
    docs/runbooks/*.md
    docs/value-proposition.md
    docs/architecture/overview.md
    "${STAMPED_SCHEMAS[@]}"
    "${CONFIG_SCHEMA_URL_FILES[@]}"
    "$CHANGELOG"
    "$README"
)

if git diff --cached --quiet && git diff --quiet -- "${RELEASE_FILES[@]}"; then
    echo "      Nothing to commit — release files already up to date."
else
    stage_release_files Cargo.lock "${RELEASE_FILES[@]}"
    git commit -m "$COMMIT_MSG"
    echo "      Committed: ${COMMIT_MSG}"
fi

# ── Step 6: Pre-tag release validation (Dagger; read-only, never publishes) ────

echo "[6/7] Pre-tag release validation..."

# A tree no green guard-mutants sweep has covered is not tagged: a guard no test holds
# would ship unnoticed. The sweep runs weekly and on dispatch; see guard_mutant_sweep_gate.
echo "      Checking for a green guard-mutants sweep of this tree..."
guard_mutant_sweep_gate "$VERSION" "$(git rev-parse HEAD)" Cargo.lock "${RELEASE_FILES[@]}" || exit 1

# Nor a tree no green env-flip sweep has covered: a test whose outcome depends on a variable
# a sibling sets would pass or fail by scheduling. Weekly and on dispatch; see
# env_flip_sweep_gate.
echo "      Checking for a green env-flip sweep of this tree..."
env_flip_sweep_gate "$VERSION" "$(git rev-parse HEAD)" Cargo.lock "${RELEASE_FILES[@]}" || exit 1

if [[ -n "${SKIP_RELEASE_VALIDATE:-}" ]]; then
    echo "      SKIP_RELEASE_VALIDATE set — skipping."
    echo "      Run 'make release-validate VERSION=${VERSION}' before pushing the tag."
elif ! command -v dagger >/dev/null 2>&1; then
    echo "      WARNING: 'dagger' not on PATH — cannot run the pre-tag validation gate."
    echo "      WARNING: Run 'make release-validate VERSION=${VERSION}' on a machine with"
    echo "      WARNING: Dagger BEFORE pushing the v${VERSION} tag. It catches the packaging,"
    echo "      WARNING: unpublished-sibling, and dry-run-compile failures that have repeatedly"
    echo "      WARNING: broken releases only after the tag was already pushed."
else
    echo "      Running 'make release-validate VERSION=${VERSION}' (package and verify every crate)..."
    if make release-validate VERSION="${VERSION}"; then
        echo "      Pre-tag validation passed."
    else
        echo "ERROR: pre-tag release validation FAILED — not creating the tag." >&2
        echo "       Fix the issues reported above, then re-run this script." >&2
        exit 1
    fi
fi

# ── Step 7: Annotated git tag ─────────────────────────────────────────────────

echo "[7/7] Creating annotated tag v${VERSION}..."

if git rev-parse "v${VERSION}" >/dev/null 2>&1; then
    echo "      Tag v${VERSION} already exists — skipping."
else
    # Extract the changelog notes for this version (the lines after the version
    # header, up to the next ## section) as the tag message.
    NOTES=$(extract_changelog_notes "$VERSION" "$CHANGELOG")
    TAG_MSG="Release v${VERSION}

${NOTES}"
    git tag -a "v${VERSION}" -m "$TAG_MSG"
    echo "      Created tag v${VERSION}"
fi

# ── Done ──────────────────────────────────────────────────────────────────────

echo ""
echo "Release v${VERSION} prepared."
echo ""
echo "Next steps:"
echo "  git push origin $(git branch --show-current)"
echo "  git push origin v${VERSION}"
