#!/usr/bin/env bash
# leg_containers_test.sh — the findings of tools/check-leg-containers.py.
#
# A check that read no leg, or skipped the shapes below, would pass the real file too.
# Each case is a synthetic main.go.
set -uo pipefail

repo_root="$(cd "$(dirname "$0")/../.." && pwd)"
check="${repo_root}/tools/check-leg-containers.py"
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT

failures=0
pass() { echo "  ok   $1"; }
fail() { echo "  FAIL $1"; failures=$((failures + 1)); sed 's/^/       /' "${tmp}/out"; }

# A leg and its container, as the rule wants them; `$1` replaces the leg's return.
write() {
  cat > "${tmp}/main.go" <<GO
package main

// integrationThing runs the thing's suite.
func (m *FraiseqlCi) integrationThing(ctx context.Context, source *dagger.Directory, lane int) (string, error) {
	script := strings.Join([]string{
		"cargo test -p thing -- --test-threads=1",
		"echo 'm.pgService( WithEnvVariable( are words in a string'",
	}, "\n")
	// m.redisService() and WithServiceBinding( in a comment are not calls.
${1}
}

// integrationThingContainer is integrationThing's container.
func (m *FraiseqlCi) integrationThingContainer(source *dagger.Directory, lane int, targetVol string) *dagger.Container {
	return m.integrationBaseOn(source, rustMsrv, lane, targetVol).
		WithServiceBinding(pgBindHost, m.pgService(source)).
		WithEnvVariable("DATABASE_URL", dbURL)
}

func (m *FraiseqlCi) helper() *dagger.Container { return nil }
GO
}

GOOD='	return m.integrationThingContainer(source, lane, "").
		WithExec([]string{"bash", "-c", script}).
		Stdout(ctx)'

run() { LEG_CONTAINERS_MAIN="${tmp}/main.go" python3 "$check" > "${tmp}/out" 2>&1; }
has() { grep -F -- "$1" "${tmp}/out" > /dev/null; }

echo "leg-containers: the check's findings"

write "$GOOD"
run; rc=$?
if [ "$rc" -eq 0 ] && has 'OK — each of 1 legs'; then
  pass "a leg that only runs its script in its container passes; strings and comments are not code (rc=0)"
else
  fail "a compliant leg is refused (rc=$rc)"
fi

write '	return m.integrationThingContainer(source, lane, "").
		WithEnvVariable("FRAISEQL_ENV", "development").
		WithExec([]string{"bash", "-c", script}).
		Stdout(ctx)'
run; rc=$?
if [ "$rc" -eq 1 ] && has 'main.go:11: leg `integrationThing` builds its container itself (`WithEnvVariable(`)'; then
  pass "an env var set in the leg is a finding at its line (rc=1)"
else
  fail "an env var set in the leg passes (rc=$rc)"
fi

write '	return m.integrationThingContainer(source, lane, "").
		WithServiceBinding(redisBindHost, m.redisService()).
		WithExec([]string{"bash", "-c", script}).
		Stdout(ctx)'
run; rc=$?
if [ "$rc" -eq 1 ] && has '(`WithServiceBinding(`)' && has 'calls `m.redisService(`'; then
  pass "a service bound in the leg is a finding, and so is the helper it calls (rc=1)"
else
  fail "a service bound in the leg passes (rc=$rc)"
fi

write '	return m.integrationBase(source, rustMsrv, lane).
		WithExec([]string{"bash", "-c", script}).
		Stdout(ctx)'
run; rc=$?
if [ "$rc" -eq 1 ] && has 'calls `m.integrationBase(`' && has 'calls `integrationThingContainer` 0 times, not once'; then
  pass "a leg that builds on a base instead of its container is a finding (rc=1)"
else
  fail "a leg that skips its container passes (rc=$rc)"
fi

write "$GOOD"
sed -i 's/integrationThingContainer(source \*dagger/integrationThingBase(source *dagger/' "${tmp}/main.go"
run; rc=$?
if [ "$rc" -eq 1 ] && has 'leg `integrationThing` has no `integrationThingContainer` function'; then
  pass "a leg with no container function is a finding (rc=1)"
else
  fail "a missing container function passes (rc=$rc)"
fi

write "$GOOD"
sed -i 's/"cargo test -p thing/"make thing/' "${tmp}/main.go"
run; rc=$?
if [ "$rc" -eq 2 ] && has 'FATAL: no leg'; then
  pass "a file with no leg is FATAL (rc=2)"
else
  fail "reading no leg is not FATAL (rc=$rc)"
fi

if [ "$failures" -gt 0 ]; then
  echo "leg-containers: ${failures} case(s) FAILED"
  exit 1
fi
echo "leg-containers: OK"
