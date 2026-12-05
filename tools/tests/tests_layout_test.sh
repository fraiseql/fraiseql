#!/usr/bin/env bash
# Red-capability pin for tools/check-tests-layout.py: each case writes one source file
# into an otherwise clean copy of a crate tree and requires the gate's verdict on it.
#
#   tools/tests/tests_layout_test.sh
#
# TESTS_LAYOUT_GATE overrides the command run as the gate (default: the Python script).
set -uo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
repo="$(cd "$here/../.." && pwd)"
gate="${TESTS_LAYOUT_GATE:-python3 $repo/tools/check-tests-layout.py}"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

failed=0
# case <name> <expected: pass|fail> <file under crates/demo/src> <content>
case_() {
  local name="$1" expect="$2" file="$3" content="$4"
  local root="$work/$RANDOM$RANDOM"
  mkdir -p "$root/crates/demo/src"
  printf 'pub fn production() {}\n' >"$root/crates/demo/src/lib.rs"
  mkdir -p "$(dirname "$root/crates/demo/src/$file")"
  printf '%s\n' "$content" >"$root/crates/demo/src/$file"
  local out rc
  out="$(TESTS_LAYOUT_ROOT="$root" $gate 2>&1)"
  rc=$?
  local got=pass
  [[ $rc -ne 0 ]] && got=fail
  if [[ "$got" == "$expect" ]]; then
    echo "  ok   $name"
  else
    echo "  FAIL $name: expected $expect, got $got (rc=$rc)"
    printf '%s\n' "$out" | sed 's/^/       /'
    failed=1
  fi
}

case_ "an inline \`mod tests {\` fails" fail lib.rs \
'#[cfg(test)]
mod tests {
    #[test]
    fn t() {}
}'
case_ "an inline test module under another name fails" fail auth.rs \
'pub fn guard() {}

#[cfg(test)]
mod xff_tests {
    #[test]
    fn t() {}
}'
case_ "a name with a digit fails" fail dispatch.rs \
'#[cfg(test)]
mod dispatch_632_tests {}'
case_ "a visibility in front of the module fails" fail guard.rs \
'#[cfg(test)]
pub(crate) mod test_override {}'
case_ "an attribute on the same line fails" fail same_line.rs \
'#[cfg(test)] mod corpus {}'
case_ "attributes and doc comments between the cfg and the module fail" fail stacked.rs \
'#[cfg(test)]
#[allow(clippy::unwrap_used)] // Reason: test code
/// Pins the parser.
mod corpus {}'
case_ "cfg(all(test, ...)) fails" fail registry.rs \
'#[cfg(all(test, feature = "auth"))]
mod rps_tests {}'
case_ "a cfg spread over several lines fails" fail multi.rs \
'#[cfg(all(
    test,
    feature = "auth"
))]
mod rps_tests {}'
case_ "a nested inline test module fails" fail nested.rs \
'pub mod outer {
    pub fn f() {}

    #[cfg(test)]
    mod tests {}
}'
case_ "a declared test module passes" pass decl.rs \
'#[cfg(test)]
mod xff_tests;'
case_ "a module that is not test-only passes" pass plain.rs \
'mod helpers {
    pub fn h() {}
}'
case_ "cfg(not(test)) passes" pass not_test.rs \
'#[cfg(not(test))]
mod real {}'
case_ "cfg(any(test, feature)) passes: it is also built outside tests" pass any.rs \
'#[cfg(any(test, feature = "testing"))]
pub mod support {}'
case_ "a cfg(test) item separated from the module by a blank line does not apply to it" pass blank.rs \
'#[cfg(test)]
use std::fmt;

mod real {}'
case_ "an inline module inside tests.rs passes" pass x/tests.rs \
'#[cfg(test)]
mod corpus {}'
case_ "an inline module inside a *_tests.rs file passes" pass x/auth_tests.rs \
'#[cfg(test)]
mod corpus {}'

# A tree with no source files is an error, not a pass.
empty="$work/empty"
mkdir -p "$empty"
TESTS_LAYOUT_ROOT="$empty" $gate >/dev/null 2>&1
rc=$?
if [[ $rc -eq 2 ]]; then
  echo "  ok   a tree with no source files is an error (rc=2)"
else
  echo "  FAIL a tree with no source files: expected rc=2, got rc=$rc"
  failed=1
fi

if [[ $failed -ne 0 ]]; then
  echo "tests_layout_test: FAILED"
  exit 1
fi
echo "tests_layout_test: all cases passed"
