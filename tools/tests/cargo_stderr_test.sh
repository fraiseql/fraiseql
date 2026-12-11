#!/usr/bin/env bash
# Red-capability pin: a gate that runs cargo shows cargo's own error when cargo fails.
#
# check-crypto-providers.sh and check-advisory-paths.sh ask cargo for the dependency
# graph. When cargo itself fails (a registry, lock or toolchain error), the gate must
# fail with cargo's error text in its output, so the log says why; a gate that discards
# that text leaves a red leg with nothing to read. When cargo succeeds, its warnings on
# stderr stay out of the gate's output.
#
# Each case puts a stand-in `cargo` first on PATH. It answers the arguments a gate
# passes, as FAKE_CARGO_MODE says, and fails with a diagnostic only this test writes. No
# Rust toolchain is needed, so this runs in the ShellGates container.
#
#   tools/tests/cargo_stderr_test.sh
set -uo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
repo="$(cd "$here/../.." && pwd)"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

DIAG="FAKE-CARGO-DIAG: failed to read the lock file"
NOISE="warning: FAKE-CARGO-NOISE"

mkdir -p "$work/bin" "$work/registry/fake-1.0.0"
printf '[package]\nname = "fake"\nversion = "1.0.0"\n\n[features]\nflawed = []\n' \
  >"$work/registry/fake-1.0.0/Cargo.toml"
cat >"$work/bin/cargo" <<EOF
#!/usr/bin/env bash
# The stand-in cargo: \$1 is the subcommand.
mode="\${FAKE_CARGO_MODE:?}"
fail() { echo "error: $DIAG" >&2; exit 101; }
case "\$1:\$mode" in
  tree:crypto-fails) fail ;;
  tree:crypto-warns)
    echo "$NOISE" >&2
    printf 'ring v0.17.8\nrustls v0.23.1\n' ;;
  metadata:metadata-fails) fail ;;
  metadata:*)
    printf '{"packages":[{"manifest_path":"%s"}]}\n' "$work/registry/fake-1.0.0/Cargo.toml" ;;
  tree:feature-tree-fails)
    case " \$* " in
      *" -f "*) fail ;;
      *) echo "fake v1.0.0" ;;
    esac ;;
  tree:*) echo "fake v1.0.0" ;;
  *) echo "the stand-in cargo was not asked for \$*" >&2; exit 2 ;;
esac
EOF
chmod +x "$work/bin/cargo"

# A policy document with one accepted row whose claim is `feature-off`: the gate
# resolves the crate, reads its manifest through `cargo metadata`, then reads its enabled
# features through `cargo tree -f`.
policy="$work/policy.md"
cat >"$policy" <<'EOF'
| Id | Crate | Path | Claim | Mitigation | Deadline |
|---|---|---|---|---|---|
| RUSTSEC-2099-0001 | `fake@1.0.0` | test | feature-off:flawed | none | 2099-01-01 |
EOF

failed=0
# case_ <name> <expect: pass|fail> <must show: text or -> <must not show: text or -> <mode> <gate…>
case_() {
  local name="$1" expect="$2" shows="$3" hides="$4" mode="$5"
  shift 5
  local out rc got=pass
  out="$(cd "$repo" && PATH="$work/bin:$PATH" FAKE_CARGO_MODE="$mode" \
    ADVISORY_PATHS_DOC="$policy" "$@" 2>&1)"
  rc=$?
  [[ $rc -ne 0 ]] && got=fail
  local why=""
  [[ "$got" != "$expect" ]] && why="expected $expect, got $got (rc=$rc)"
  [[ -z "$why" && "$shows" != "-" ]] && ! grep -qF -- "$shows" <<<"$out" \
    && why="the output does not show '$shows'"
  [[ -z "$why" && "$hides" != "-" ]] && grep -qF -- "$hides" <<<"$out" \
    && why="the output shows '$hides'"
  if [[ -z "$why" ]]; then
    echo "  ok   $name"
  else
    echo "  FAIL $name: $why"
    printf '%s\n' "$out" | sed 's/^/       /'
    failed=1
  fi
}

case_ "crypto providers: a failing cargo tree fails with cargo's error" \
  fail "$DIAG" - crypto-fails bash tools/check-crypto-providers.sh
case_ "crypto providers: cargo's warnings on a good run stay out of the output" \
  pass - "$NOISE" crypto-warns bash tools/check-crypto-providers.sh
case_ "policy-table gate: a failing cargo metadata fails with cargo's error" \
  fail "$DIAG" - metadata-fails bash tools/check-advisory-paths.sh
case_ "policy-table gate: a failing cargo tree of the features fails with cargo's error" \
  fail "$DIAG" - feature-tree-fails bash tools/check-advisory-paths.sh
case_ "policy-table gate: the feature no package enables passes" \
  pass - - feature-off bash tools/check-advisory-paths.sh

if [[ $failed -ne 0 ]]; then
  echo "cargo_stderr_test: FAILED"
  exit 1
fi
echo "cargo_stderr_test: all cases passed"
