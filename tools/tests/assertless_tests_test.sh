#!/usr/bin/env bash
# Red-capability pin for tools/check-assertless-tests.py: each case builds a scratch tree
# and baseline and requires the gate's verdict.
#
#   tools/tests/assertless_tests_test.sh
#
# ASSERTLESS_GATE overrides the command run as the gate (default: the Python script).
set -uo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
repo="$(cd "$here/../.." && pwd)"
gate="${ASSERTLESS_GATE:-python3 $repo/tools/check-assertless-tests.py}"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

failed=0
# case_ <name> <expected rc> <baseline lines> <file>=<content> ...
case_() {
  local name="$1" expect="$2" baseline="$3"
  shift 3
  local root="$work/$RANDOM$RANDOM"
  mkdir -p "$root/crates/demo/src"
  printf 'pub fn production() {}\n' >"$root/crates/demo/src/lib.rs"
  local spec file
  for spec in "$@"; do
    file="${spec%%=*}"
    mkdir -p "$(dirname "$root/$file")"
    printf '%s\n' "${spec#*=}" >"$root/$file"
  done
  printf '%s\n' "$baseline" >"$root/baseline.txt"
  local out rc
  out="$(ASSERTLESS_ROOT="$root" ASSERTLESS_BASELINE="$root/baseline.txt" $gate 2>&1)"
  rc=$?
  if [[ $rc -eq $expect ]]; then
    echo "  ok   $name"
  else
    echo "  FAIL $name: expected rc=$expect, got rc=$rc"
    printf '%s\n' "$out" | sed 's/^/       /'
    failed=1
  fi
}

T=crates/demo/tests/t.rs

case_ "an added test that asserts nothing fails" 1 "" \
  "$T=#[test]
fn builds_a_layer() {
    let _layer = make();
}"
case_ "a test with assert_eq! passes" 0 "" \
  "$T=#[test]
fn adds() {
    assert_eq!(1 + 1, 2);
}"
case_ "a test ending in .unwrap() passes" 0 "" \
  "$T=#[test]
fn parses() {
    \"1\".parse::<u8>().unwrap();
}"
case_ "a test using ? passes" 0 "" \
  "$T=#[test]
fn parses() -> Result<(), std::num::ParseIntError> {
    let _n: u8 = \"1\".parse()?;
    Ok(())
}"
case_ "an assert inside a comment or a string does not count" 1 "" \
  "$T=#[tokio::test]
async fn looks_checked() {
    // assert_eq!(a, b);
    let _s = \"assert!(true)\";
}"
case_ "a test calling an asserting helper in the same file passes" 0 "" \
  "$T=fn check(x: u8) { assert!(x > 0); }
#[test]
fn via_helper() {
    check(1);
}"
case_ "a test calling a helper that asserts nothing fails" 1 "" \
  "$T=fn build() -> u8 { 1 }
#[test]
fn via_helper() {
    let _ = build();
}"
case_ "a helper asserting through another helper counts" 0 "" \
  "$T=fn inner(x: u8) { assert!(x > 0); }
fn outer(x: u8) { inner(x); }
#[test]
fn via_two_helpers() {
    outer(1);
}"
case_ "an asserting helper in shared test code counts" 0 "" \
  "crates/demo/tests/common/mod.rs=pub fn check_shape(x: u8) { assert_eq!(x, 1); }" \
  "$T=#[test]
fn via_shared() {
    common::check_shape(1);
}"
case_ "should_panic asserts by its attribute" 0 "" \
  "$T=#[test]
#[should_panic(expected = \"boom\")]
fn panics() {
    explode();
}"
case_ "a *_constructs test passes: building is the test" 0 "" \
  "$T=#[tokio::test]
async fn admin_router_constructs() {
    let _router = admin_routes();
}"
case_ "todo!() is not an assertion" 1 "" \
  "$T=#[test]
#[ignore = \"stub\"]
fn later() {
    todo!(\"write me\")
}"
case_ "a listed assertion-free test passes" 0 "$T::builds_a_layer" \
  "$T=#[test]
fn builds_a_layer() {
    let _layer = make();
}"
case_ "the listing is positional: the same test in another file fails" 1 "crates/demo/tests/other.rs::builds_a_layer" \
  "$T=#[test]
fn builds_a_layer() {
    let _layer = make();
}"
case_ "a listed test that now asserts is a stale line, and fails" 1 "$T::builds_a_layer" \
  "$T=#[test]
fn builds_a_layer() {
    assert!(make().is_ok());
}"
case_ "a listed test that is gone is a stale line, and fails" 1 "$T::removed_test" \
  "$T=#[test]
fn adds() {
    assert_eq!(1 + 1, 2);
}"

empty="$work/empty"
mkdir -p "$empty"
ASSERTLESS_ROOT="$empty" ASSERTLESS_BASELINE=/dev/null $gate >/dev/null 2>&1
rc=$?
if [[ $rc -eq 2 ]]; then
  echo "  ok   a tree with no source files is an error (rc=2)"
else
  echo "  FAIL a tree with no source files: expected rc=2, got rc=$rc"
  failed=1
fi

if [[ $failed -ne 0 ]]; then
  echo "assertless_tests_test: FAILED"
  exit 1
fi
echo "assertless_tests_test: all cases passed"
