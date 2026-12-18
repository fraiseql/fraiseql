#!/usr/bin/env bash
# ci_target_cap_test.sh — tools/ci-target-cap.sh and its call from tools/ci-stamp-sources.sh.
#
# An integration leg's target volume is capped: once per leg, before its first build, a
# volume over the cap is cleared and one under it is left alone. Each case builds its own
# tree in a temp dir, with caps in bytes small enough for a few files to cross them.
#
#   guard:
#     * a target over the cap is emptied, the directory itself kept                → exit 0
#     * a target under the cap is left alone, byte for byte                         → exit 0
#     * a symlink in the target is removed, never followed: what it names outside
#       the target survives, and does not count towards the target's size
#     * a target that is itself a symlink is neither measured nor cleared
#     * every run says how long the measure took
#   hook:
#     * a leg's first exec clears an over-cap target; a later exec of the same leg
#       (same FRAISEQL_LEG_NONCE) does not; the next leg checks again
#     * without FRAISEQL_TARGET_CAP_BYTES (every leg but the integration ones) nothing
#       is measured or cleared
#   .dagger:
#     * the cap is a named constant, and integrationBaseOn is the only place that sets
#       FRAISEQL_TARGET_CAP_BYTES
set -uo pipefail

repo_root="$(cd "$(dirname "$0")/../.." && pwd)"
guard="${repo_root}/tools/ci-target-cap.sh"
hook="${repo_root}/tools/ci-stamp-sources.sh"
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT

failures=0
pass() { echo "  ok   $1"; }
fail() { echo "  FAIL $1"; failures=$((failures + 1)); [[ -f "${tmp}/out" ]] && sed 's/^/       /' "${tmp}/out"; }

# target <dir> <KiB>: a target holding one file of that many KiB, written (not sparse).
target() {
    mkdir -p "$1/debug/deps"
    head -c "$(($2 * 1024))" /dev/zero > "$1/debug/deps/libbig.rlib"
}
listing() { (cd "$1" && find . -printf '%p %s %T@\n' | sort); }

echo "== ci-target-cap.sh"

t="${tmp}/over/target"; target "${t}" 512
if bash "${guard}" "${t}" 100000 >"${tmp}/out" 2>&1 \
    && [[ -d "${t}" && -z "$(ls -A "${t}")" ]] && grep -q "cleared" "${tmp}/out"; then
    pass "a target over the cap is emptied, the directory kept"
else
    fail "a target over the cap was not emptied"
fi

t="${tmp}/under/target"; target "${t}" 64
before="$(listing "${t}")"
if bash "${guard}" "${t}" 100000000 >"${tmp}/out" 2>&1 \
    && [[ "$(listing "${t}")" == "${before}" ]] && grep -q "left alone" "${tmp}/out"; then
    pass "a target under the cap is left alone, byte for byte"
else
    fail "a target under the cap was changed"
fi

if grep -Eq "measured in [0-9]+(\.[0-9]+)?s" "${tmp}/out"; then
    pass "the run says how long the measure took"
else
    fail "the run does not say how long the measure took"
fi

outside="${tmp}/outside"; mkdir -p "${outside}/keep"; target "${outside}/keep" 512
t="${tmp}/link-over/target"; target "${t}" 512
ln -s "${outside}/keep" "${t}/to-outside"
ln -s "${outside}/keep/debug/deps/libbig.rlib" "${t}/debug/to-outside-file"
if bash "${guard}" "${t}" 100000 >"${tmp}/out" 2>&1 \
    && [[ -z "$(ls -A "${t}")" && -s "${outside}/keep/debug/deps/libbig.rlib" ]]; then
    pass "clearing removes a symlink in the target and leaves what it names outside"
else
    fail "clearing followed a symlink out of the target"
fi

t="${tmp}/link-under/target"; target "${t}" 64
ln -s "${outside}/keep" "${t}/to-outside"
if bash "${guard}" "${t}" 300000 >"${tmp}/out" 2>&1 && [[ -L "${t}/to-outside" ]] \
    && grep -q "left alone" "${tmp}/out"; then
    pass "what a symlink names outside the target does not count towards its size"
else
    fail "a symlink's outside target was counted towards the target's size"
fi

real="${tmp}/real-target"; target "${real}" 512
ln -s "${real}" "${tmp}/linked-target"
if bash "${guard}" "${tmp}/linked-target" 100000 >"${tmp}/out" 2>&1 \
    && [[ -s "${real}/debug/deps/libbig.rlib" ]] && grep -q "symlink" "${tmp}/out"; then
    pass "a target that is itself a symlink is neither measured nor cleared"
else
    fail "a target that is itself a symlink was cleared"
fi

echo "== ci-stamp-sources.sh calls it once per leg"

root="${tmp}/leg"; mkdir -p "${root}/crates/a/src"; echo 'fn main() {}' > "${root}/crates/a/src/lib.rs"
target "${root}/target" 512
exec_in_leg() { # exec_in_leg <nonce> [cap]: one top-level exec of a leg's container
    env -u FRAISEQL_SOURCE_TOUCHED_AT -u RUSTC_WRAPPER -u SCCACHE_ERROR_LOG \
        -u FRAISEQL_TARGET_CAP_BYTES FRAISEQL_STAMP_ROOT="${root}" BASH_ENV="${hook}" \
        FRAISEQL_LEG_NONCE="$1" ${2:+FRAISEQL_TARGET_CAP_BYTES="$2"} bash -c 'true'
}
big() { [[ -s "${root}/target/debug/deps/libbig.rlib" ]]; }

exec_in_leg n1 100000 >"${tmp}/out" 2>&1
if ! big; then pass "the leg's first exec clears an over-cap target"; else fail "the first exec left an over-cap target"; fi

target "${root}/target" 512
exec_in_leg n1 100000 >"${tmp}/out" 2>&1
if big; then pass "a later exec of the same leg does not check again"; else fail "a later exec of the same leg cleared the target"; fi

exec_in_leg n2 100000 >"${tmp}/out" 2>&1
if ! big; then pass "the next leg checks again"; else fail "the next leg did not check the target"; fi

target "${root}/target" 512
exec_in_leg n3 >"${tmp}/out" 2>&1
if big && ! grep -q "ci-target-cap" "${tmp}/out"; then
    pass "without FRAISEQL_TARGET_CAP_BYTES nothing is measured or cleared"
else
    fail "a leg with no cap measured or cleared its target"
fi

echo "== .dagger"

# cap_sites <main.go>: the functions that set FRAISEQL_TARGET_CAP_BYTES, one per line.
cap_sites() {
    awk '/^func /{fn=$0} /"FRAISEQL_TARGET_CAP_BYTES"/{print fn}' "$1" | sort -u
}
main="${repo_root}/.dagger/main.go"
sites="$(cap_sites "${main}")"
if [[ "$(wc -l <<<"${sites}")" -eq 1 && "${sites}" == "func (m *FraiseqlCi) integrationBaseOn("* ]] \
    && ! grep -n '"FRAISEQL_TARGET_CAP_BYTES"' "${repo_root}"/.dagger/*.go | grep -v "^${main}:" \
    && grep -Eq '^(const )?[[:space:]]*integrationTargetCapGB[[:space:]]*=[[:space:]]*70$' "${main}"; then
    pass "integrationBaseOn alone sets the cap, from the named constant"
else
    echo "${sites}" > "${tmp}/out"
    fail "the cap is set outside integrationBaseOn, or not from integrationTargetCapGB"
fi

# The same check sees a cap set in rustSource, which every Rust leg goes through.
sed 's|WithEnvVariable("BASH_ENV", "/src/tools/ci-stamp-sources.sh")|&.WithEnvVariable("FRAISEQL_TARGET_CAP_BYTES", "1")|' \
    "${main}" > "${tmp}/main.go"
if [[ "$(cap_sites "${tmp}/main.go" | grep -c '^func rustSource(')" -eq 1 ]]; then
    pass "a cap set in rustSource is seen"
else
    fail "a cap set in rustSource is not seen"
fi

echo
if [[ "${failures}" -ne 0 ]]; then
    echo "ci_target_cap_test: ${failures} failure(s)"
    exit 1
fi
echo "ci_target_cap_test: all passed"
