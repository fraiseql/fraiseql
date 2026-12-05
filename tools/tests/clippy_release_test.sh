#!/usr/bin/env bash
# Red-capability pin for tools/clippy-release.sh: each case builds a scratch tree and
# requires the commands its dry run plans.
#
#   tools/tests/clippy_release_test.sh
#
# CLIPPY_RELEASE_SCRIPT overrides the script under test.
set -uo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
script="${CLIPPY_RELEASE_SCRIPT:-$here/../clippy-release.sh}"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

WS="cargo clippy --release --workspace --all-features --lib --bins -- -D warnings"
per() { echo "cargo clippy --release -p $1 --all-features --all-targets -- -D warnings"; }

failed=0
# crate <root> <dir> <package name> <file>=<content>...
crate() {
  local root="$1" dir="$2" name="$3"
  shift 3
  mkdir -p "$root/crates/$dir/src"
  printf '[package]\nname = "%s"\nversion = "0.1.0"\n' "$name" >"$root/crates/$dir/Cargo.toml"
  printf 'pub fn f() {}\n' >"$root/crates/$dir/src/lib.rs"
  local spec
  for spec in "$@"; do
    mkdir -p "$(dirname "$root/crates/$dir/${spec%%=*}")"
    printf '%s\n' "${spec#*=}" >"$root/crates/$dir/${spec%%=*}"
  done
}
# expect <name> <root> <expected rc> <expected stdout>
expect() {
  local name="$1" root="$2" want_rc="$3" want="$4" out rc
  out="$(CLIPPY_RELEASE_ROOT="$root" bash "$script" --dry-run 2>/dev/null)"
  rc=$?
  if [[ $rc -eq $want_rc && "$out" == "$want" ]]; then
    echo "  ok   $name"
  else
    echo "  FAIL $name: rc=$rc (want $want_rc)"
    diff <(printf '%s\n' "$want") <(printf '%s\n' "$out") | sed 's/^/       /'
    failed=1
  fi
}

r="$work/plain"
crate "$r" core fraiseql-core
expect "no release-only code: libraries and binaries only" "$r" 0 "$WS"

r="$work/one"
crate "$r" core fraiseql-core
crate "$r" wire-dir fraiseql-wire "src/tls.rs=#[cfg(not(debug_assertions))]
fn refuse() {}"
expect "a crate with release-only code gets all its targets, by package name" "$r" 0 "$WS
$(per fraiseql-wire)"

r="$work/test-only"
crate "$r" net fraiseql-net "tests/release.rs=#[cfg(not(debug_assertions))]
#[test]
fn only_in_release() {}"
expect "release-only code in a test file counts" "$r" 0 "$WS
$(per fraiseql-net)"

r="$work/two-files"
crate "$r" wire fraiseql-wire "src/a.rs=#[cfg(not(debug_assertions))] fn a() {}" "src/b.rs=#[cfg(not(debug_assertions))] fn b() {}"
expect "two files in one crate plan one run" "$r" 0 "$WS
$(per fraiseql-wire)"

r="$work/debug-only"
crate "$r" core fraiseql-core "src/d.rs=#[cfg(debug_assertions)] fn d() {}"
expect "debug-only code is not release-only" "$r" 0 "$WS"

r="$work/bench-first"
crate "$r" wire fraiseql-wire "src/tls.rs=#[cfg(not(debug_assertions))] fn t() {}"
printf '[[bench]]\nharness = false\nname = "micro_benchmarks"\n\n[package]\nname = "fraiseql-wire"\nversion = "0.1.0"\n' >"$r/crates/wire/Cargo.toml"
expect "the package name comes from [package], not an earlier [[bench]]" "$r" 0 "$WS
$(per fraiseql-wire)"

r="$work/nameless"
crate "$r" odd fraiseql-odd "src/r.rs=#[cfg(not(debug_assertions))] fn r() {}"
printf '[package]\nversion = "0.1.0"\n' >"$r/crates/odd/Cargo.toml"
expect "a crate with release-only code and no package name fails" "$r" 1 "$WS"

r="$work/empty"
mkdir -p "$r"
expect "a tree with no crates/ is an error" "$r" 2 ""

if [[ $failed -ne 0 ]]; then
  echo "clippy_release_test: FAILED"
  exit 1
fi
echo "clippy_release_test: all cases passed"
