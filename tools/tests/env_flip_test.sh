#!/usr/bin/env bash
# env_flip_test.sh — the verdicts of tools/run-env-flip.py.
#
# A sweep that reported nothing would pass the real tree too. Each verdict is proved on
# a synthetic tree whose test binaries are scripts standing in for libtest: they print
# what a test run would, from the environment and the arguments they are given.
set -uo pipefail

repo_root="$(cd "$(dirname "$0")/../.." && pwd)"
runner="${repo_root}/tools/run-env-flip.py"
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
ws="${tmp}/ws"
bin="${tmp}/bin"

failures=0
pass() { echo "  ok   $1"; }
fail() { echo "  FAIL $1"; failures=$((failures + 1)); sed 's/^/       /' "${tmp}/out"; }

# The runner reads these from the environment it is started in.
unset DATABASE_URL TEST_DATABASE_URL REDIS_URL NATS_URL FRAISEQL_ENV
export DATABASE_URL=postgresql://fixture@127.0.0.1:9/fixture

# A crate whose lib tests set FLIPFIX_MODE and whose `racy_pg` tests set FLIPFIX_DEPTH,
# run by two legs: the lib by `Test`, `racy_pg` single-threaded by `integrationPostgres`.
tree() {
  rm -rf "$ws" "$bin"
  mkdir -p "${ws}/crates/flipfix/src" "${ws}/crates/flipfix/tests/common" "${ws}/.dagger" "$bin"
  cat > "${ws}/crates/flipfix/Cargo.toml" <<'TOML'
[package]
name = "flipfix"
version = "0.0.0"
edition = "2021"
TOML
  cat > "${ws}/crates/flipfix/src/lib.rs" <<'RS'
#[test]
fn sets_mode() { temp_env::with_var("FLIPFIX_MODE", Some("on"), || {}); }
RS
  cat > "${ws}/crates/flipfix/tests/racy_pg.rs" <<'RS'
mod common;
#[test]
fn sets_depth() { temp_env::with_var("FLIPFIX_DEPTH", Some("deep"), || {}); }
RS
  cat > "${ws}/crates/flipfix/tests/common/mod.rs" <<'RS'
pub fn shared() { std::env::set_var("FLIPFIX_SHARED", "1"); }
RS
  cat > "${ws}/.dagger/main.go" <<'GO'
package main

func (m *FraiseqlCi) Test(ctx context.Context) (string, error) {
	script := strings.Join([]string{
		"cargo test -p flipfix --lib",
	}, "\n")
	return script, nil
}

func (m *FraiseqlCi) integrationPostgres(ctx context.Context) (string, error) {
	script := strings.Join([]string{
		"cargo test -p flipfix --test racy_pg -- --test-threads=1",
	}, "\n")
	return m.base().
		WithEnvVariable("DATABASE_URL", dbURL).
		WithExec([]string{"bash", "-c", script}).
		Stdout(ctx)
}

func (m *FraiseqlCi) integrationObserversContainer(source *dagger.Directory) *dagger.Container {
	return m.base().
		WithEnvVariable("FRAISEQL_ENV", "development").
		WithEnvVariable("AWS_ACCESS_KEY_ID", "test")
}
GO
  cat > "${ws}/.dagger/env_flip.go" <<'GO'
package main

func (m *FraiseqlCi) envFlipContainer(leg string) (*dagger.Container, error) {
	switch leg {
	case "Test":
		return nil, nil
	case "integrationPostgres":
		return nil, nil
	}
	return nil, nil
}
GO
  # The lib's `reads_mode` reads FLIPFIX_MODE bare: the race.
  lib_script 'st=ok; [ -n "${FLIPFIX_MODE:-}" ] && st=FAILED'
  # `racy_pg`'s `reads_depth` fails under FLIPFIX_DEPTH only when run multi-threaded.
  cat > "${bin}/racy_pg" <<'SH'
#!/usr/bin/env bash
single=no
for arg in "$@"; do [ "$arg" = "--test-threads=1" ] && single=yes; done
st=ok
[ -n "${FLIPFIX_DEPTH:-}" ] && [ "$single" = no ] && st=FAILED
echo "running 2 tests"
echo "test reads_depth ... $st"
echo "test sets_depth ... ok"
echo "test result: done"
SH
  chmod +x "${bin}/racy_pg"
  printf 'flipfix::lib %s\nflipfix::test::racy_pg %s\n' "${bin}/lib" "${bin}/racy_pg" > "${tmp}/exes"
  mkdir -p "${ws}/tools"
  printf '%s\n' '# budgets' 'flipfix::lib 600 fixture' 'flipfix::test::racy_pg 600 fixture' \
    > "${ws}/tools/env-flip-budgets.txt"
}

# The lib's stand-in: `$1` sets `st`, the outcome of `reads_mode`.
lib_script() {
  {
    echo '#!/usr/bin/env bash'
    echo "$1"
    echo 'echo "running 2 tests"'
    echo 'echo "test reads_mode ... $st"'
    echo 'echo "test sets_mode ... ok"'
    echo 'echo "test result: done"'
  } > "${bin}/lib"
  chmod +x "${bin}/lib"
}

sweep() {
  ENV_FLIP_ROOT="$ws" python3 "$runner" --exes "${tmp}/exes" "$@" > "${tmp}/out" 2>&1
}
# Both legs, each as `dagger call env-flip` runs it; the outputs one after another.
sweep_both() {
  local rc_test rc_pg
  ENV_FLIP_ROOT="$ws" python3 "$runner" --exes "${tmp}/exes" --leg Test > "${tmp}/out" 2>&1
  rc_test=$?
  ENV_FLIP_ROOT="$ws" python3 "$runner" --exes "${tmp}/exes" --leg integrationPostgres >> "${tmp}/out" 2>&1
  rc_pg=$?
  echo "rc_test=${rc_test} rc_pg=${rc_pg}" >> "${tmp}/out"
}

has() { grep -F -- "$1" "${tmp}/out" > /dev/null; }
count() { grep -c -F -- "$1" "${tmp}/out"; }

echo "env-flip: the sweep's verdicts"

# 1. The race: a test reading what a sibling sets, outside the lock, flips under the
#    sibling's set, from both baselines; each flip reproduces and fails the run.
tree
sweep --leg Test; rc=$?
if [ "$rc" -eq 1 ] \
  && has 'flipfix::lib::reads_mode=FAIL from=ok to=FAILED baseline=clean run=(no arguments) env={"FLIPFIX_MODE":"on"} repro=3/3' \
  && has 'flipfix::lib::reads_mode=FAIL from=ok to=FAILED baseline=legs run=(no arguments) env={"FLIPFIX_MODE":"on"} repro=3/3' \
  && has 'flipfix::lib::reads_mode=FAIL from=ok to=FAILED baseline=clean run=(no arguments) env={"FLIPFIX_MODE":"on","FRAISEQL_ENV":"development"} repro=3/3' \
  && [ "$(count 'flipfix::lib::reads_mode=FAIL')" -eq 3 ] \
  && ! has 'reads_depth=FAIL' && ! has '"AWS_ACCESS_KEY_ID"'; then
  pass "a test outside the lock flips under its sibling's set, once per baseline and set (rc=1)"
else
  fail "the race is not reported line by line (rc=$rc)"
fi

# 2. The binary runs as its leg runs it: `racy_pg` gets `--test-threads=1` from the
#    integrationPostgres line, so it does not flip. Off that line, it does.
sweep --list
if has 'select flipfix::test::racy_pg run=--test-threads=1 leg=integrationPostgres sets=1' \
  && has 'select flipfix::lib run=(no arguments) leg=Test sets=1'; then
  pass "a binary is selected with its leg's arguments"
else
  fail "racy_pg is not selected with integrationPostgres's arguments"
fi
tree
lib_script 'st=ok'
sed -i 's/ -- --test-threads=1//' "${ws}/.dagger/main.go"
sweep --leg integrationPostgres; rc=$?
if [ "$rc" -eq 1 ] && has 'flipfix::test::racy_pg::reads_depth=FAIL from=ok to=FAILED baseline=clean run=(no arguments)'; then
  pass "without the leg's --test-threads=1, the same binary flips (rc=1)"
else
  fail "the leg's arguments are not what the run used (rc=$rc)"
fi

# 3. The lock held: nothing flips, the run is green and says how much it ran.
tree
lib_script 'st=ok'
sweep_both
if has 'rc_test=0 rc_pg=0' && has 'env-flip lane 1/1 leg Test: 1 binaries, 0 failure line(s)' \
  && has 'env-flip lane 1/1 leg integrationPostgres: 1 binaries, 0 failure line(s)'; then
  pass "a tree where every test holds the lock is green (rc=0)"
else
  fail "a green tree is not green"
fi

# 4. A shared module's sets name no test binary, and say so.
if has 'note flipfix::test::common: the tree has no such test target; its sets are read by none'; then
  pass "a shared module's sets are listed as read by no binary"
else
  fail "the tests/common sets are not listed"
fi

# 4b. A pair pushed onto the vector a test hands `with_vars` is a set too.
tree
cat >> "${ws}/crates/flipfix/src/lib.rs" <<'RS'
#[test]
fn pushes_one() {
    let mut vars = vec![("FLIPFIX_MODE", None::<&str>)];
    vars.push(("FLIPFIX_PUSHED", Some("pushed")));
    temp_env::with_vars(vars, || {});
}
RS
lib_script 'st=ok; [ -n "${FLIPFIX_PUSHED:-}" ] && st=FAILED'
sweep --leg Test; rc=$?
if [ "$rc" -eq 1 ] \
  && has 'flipfix::lib::reads_mode=FAIL from=ok to=FAILED baseline=clean run=(no arguments) env={"FLIPFIX_PUSHED":"pushed"} repro=3/3'; then
  pass "a pair pushed onto a with_vars vector is a set, and its flip is found (rc=1)"
else
  fail "a pushed pair is not read as a set (rc=$rc)"
fi

# 5. A test that differs between the two clean runs is FLAKY and fails the run.
tree
lib_script 'n=$(cat "$0.n" 2>/dev/null || echo 0); echo $((n + 1)) > "$0.n"; st=ok; [ $((n % 2)) -eq 1 ] && st=FAILED'
sweep --leg Test; rc=$?
if [ "$rc" -eq 1 ] && has 'flipfix::lib::reads_mode=FLAKY baseline=clean run=(no arguments) first=ok second=FAILED' \
  && ! has '=FAIL (state)'; then
  pass "a test that changes between two clean runs is FLAKY, and not FAIL (state) as well (rc=1)"
else
  fail "a flaky test is not reported (rc=$rc)"
fi

# 6. A run that prints no `test result:` line is a failure, not an empty pass.
tree
cat > "${bin}/lib" <<'SH'
#!/usr/bin/env bash
echo "running 2 tests"
exit 101
SH
sweep --leg Test; rc=$?
if [ "$rc" -eq 1 ] && has 'flipfix::lib=FAIL (no result) baseline=clean run=(no arguments) env={} rc=101'; then
  pass "a run with no result line is FAIL (no result) (rc=1)"
else
  fail "a run with no result is not reported (rc=$rc)"
fi

# 7. A binary with sets that was not built is a failure.
tree
printf 'flipfix::lib %s\n' "${bin}/lib" > "${tmp}/exes"
sweep --leg integrationPostgres; rc=$?
if [ "$rc" -eq 1 ] && has 'flipfix::test::racy_pg=FAIL (not built)'; then
  pass "a binary with sets that was not built is FAIL (not built) (rc=1)"
else
  fail "an unbuilt binary is not reported (rc=$rc)"
fi

# 8. An unknown value is tried as each stand-in value.
tree
sed -i 's/Some("on")/Some(value)/' "${ws}/crates/flipfix/src/lib.rs"
sweep --leg Test; rc=$?
if [ "$rc" -eq 1 ] && [ "$(count 'flipfix::lib::reads_mode=FAIL')" -eq 12 ] \
  && has 'env={"FLIPFIX_MODE":"production"}'; then
  pass "an unknown value is tried as each of the four stand-ins (rc=1)"
else
  fail "an unknown value is not filled (rc=$rc, $(count 'flipfix::lib::reads_mode=FAIL') lines)"
fi

# 8b. A test that fails once the runs have left something behind fails under the
#     baseline too, run again after the sets: one FAIL (state) line, not a flip per set.
tree
lib_script 'c='"${tmp}"'/runs; n=$(( $(cat "$c" 2>/dev/null || echo 0) + 1 )); echo "$n" > "$c"; st=ok; [ "$n" -gt 2 ] && st=FAILED'
rm -f "${tmp}/runs"
sweep --leg Test; rc=$?
if [ "$rc" -eq 1 ] \
  && has 'flipfix::lib::reads_mode=FAIL (state) baseline=clean run=(no arguments) before=ok after=FAILED flips=2' \
  && ! has 'flipfix::lib::reads_mode=FAIL from='; then
  pass "a test the runs' leftovers fail is FAIL (state), counting its flips, and no set is blamed (rc=1)"
else
  fail "a leftover-state failure is blamed on the sets (rc=$rc)"
fi

# 9. FATAL, exit 2: no set read, no opt-in read from the leg, a bound service unset.
tree
: > "${ws}/crates/flipfix/src/lib.rs"
: > "${ws}/crates/flipfix/tests/racy_pg.rs"
: > "${ws}/crates/flipfix/tests/common/mod.rs"
sweep --leg Test; rc=$?
if [ "$rc" -eq 2 ] && has 'FATAL: tools/env-flip-sets.py read no set'; then
  pass "no set read is FATAL (rc=2)"
else
  fail "a blind reader is not FATAL (rc=$rc)"
fi
tree
sed -i '/FRAISEQL_ENV/d' "${ws}/.dagger/main.go"
sweep --leg Test; rc=$?
if [ "$rc" -eq 2 ] && has 'FATAL: read no literal FRAISEQL_* WithEnvVariable pair out of `integrationObserversContainer`'; then
  pass "a legs baseline read from nothing is FATAL (rc=2)"
else
  fail "an empty legs baseline is not FATAL (rc=$rc)"
fi
tree
DATABASE_URL= sweep --leg integrationPostgres; rc=$?
if [ "$rc" -eq 2 ] && has '`integrationPostgres` binds DATABASE_URL, which is not set here'; then
  pass "a service the leg binds, unset here, is FATAL: not the leg's container (rc=2)"
else
  fail "a missing service is not FATAL (rc=$rc)"
fi
tree
sed -i '/case "integrationPostgres":/,+1d' "${ws}/.dagger/env_flip.go"
sweep --list-legs; rc=$?
if [ "$rc" -eq 2 ] && has 'is run by `integrationPostgres`, and .dagger/env_flip.go has no container for it'; then
  pass "a leg env_flip.go builds no container for is FATAL (rc=2)"
else
  fail "a leg with no container is not FATAL (rc=$rc)"
fi
tree
sweep --list-legs; rc=$?
if [ "$rc" -eq 0 ] && has 'leg Test' && has 'leg integrationPostgres'; then
  pass "--list-legs names each leg the lane needs (rc=0)"
else
  fail "--list-legs does not name the legs (rc=$rc)"
fi
tree
sweep --leg integrationVault; rc=$?
if [ "$rc" -eq 2 ] && has 'FATAL: lane 1/1 makes no run of `integrationVault`'; then
  pass "a leg the lane makes no run of is FATAL (rc=2)"
else
  fail "a leg with no run is not FATAL (rc=$rc)"
fi
tree
sed -i 's/"cargo test -p flipfix --lib",/"echo no lib line",/' "${ws}/.dagger/main.go"
sweep --list-legs; rc=$?
if [ "$rc" -eq 2 ] && has 'FATAL: flipfix::lib has variable sets and no Dagger line runs it'; then
  pass "a binary with sets that no leg runs is FATAL (rc=2)"
else
  fail "a binary no leg runs is not FATAL (rc=$rc)"
fi

tree
sweep --leg Test --lane 1/2; rc=$?
if [ "$rc" -eq 2 ] && has "FATAL: --lane 1/2: one lane only: the legs' services are not isolated by lane"; then
  pass "more than one lane is FATAL, and says why (rc=2)"
else
  fail "a second lane is not refused (rc=$rc)"
fi

# 9b. Budgets: a binary that spends its budget fails and its remaining runs are skipped;
# a swept binary with no budget, a budget for none, and no budget file are FATAL.
tree
# Its first run is quick and every later one slow, so the budget runs out inside a run.
lib_script 'n=$(cat "'"${tmp}"'/lib-runs" 2>/dev/null | wc -l); echo run >> "'"${tmp}"'/lib-runs"; [ "$n" -ge 1 ] && sleep 2; st=ok'
rm -f "${tmp}/lib-runs"
sed -i 's/^flipfix::lib 600 fixture$/flipfix::lib 1 fixture/' "${ws}/tools/env-flip-budgets.txt"
sweep --leg Test; rc=$?
runs=$(wc -l < "${tmp}/lib-runs" 2>/dev/null || echo 0)
if [ "$rc" -eq 1 ] && has 'flipfix::lib=FAIL (timeout) budget=1s leg=Test' && [ "$runs" -eq 2 ] \
  && ! has 'flipfix::lib=FAIL (no result)'; then
  pass "a binary that spends its budget inside a run fails as timeout, and its remaining runs are skipped (rc=1, 2 runs)"
else
  fail "a spent budget is not reported, or runs went on (rc=$rc, runs=$runs)"
fi
tree
sed -i '/^flipfix::test::racy_pg /d' "${ws}/tools/env-flip-budgets.txt"
sweep --list-legs; rc=$?
if [ "$rc" -eq 2 ] && has 'FATAL: flipfix::test::racy_pg is swept and has no budget in tools/env-flip-budgets.txt'; then
  pass "a swept binary with no budget is FATAL (rc=2)"
else
  fail "a swept binary with no budget runs (rc=$rc)"
fi
tree
echo 'flipfix::test::phantom 30 fixture' >> "${ws}/tools/env-flip-budgets.txt"
sweep --list-legs; rc=$?
if [ "$rc" -eq 2 ] && has 'FATAL: tools/env-flip-budgets.txt has a budget for flipfix::test::phantom, which the sweep does not select'; then
  pass "a budget for a binary the sweep does not select is FATAL (rc=2)"
else
  fail "a budget for no binary passes (rc=$rc)"
fi
tree
echo 'flipfix::test::racy_pg soon fixture' >> "${ws}/tools/env-flip-budgets.txt"
sweep --list-legs; rc=$?
if [ "$rc" -eq 2 ] && has 'FATAL: tools/env-flip-budgets.txt:4: not `<binary> <seconds> <note>`'; then
  pass "a budget that is not a number of seconds is FATAL (rc=2)"
else
  fail "a malformed budget passes (rc=$rc)"
fi
tree
rm "${ws}/tools/env-flip-budgets.txt"
sweep --list-legs; rc=$?
if [ "$rc" -eq 2 ] && has 'FATAL: no tools/env-flip-budgets.txt'; then
  pass "no budget file is FATAL (rc=2)"
else
  fail "a sweep with no budget file runs (rc=$rc)"
fi

# 10. The reader (tools/env-flip-sets.py) on its own.
reader="${repo_root}/tools/env-flip-sets.py"
read_sets() { ENV_FLIP_ROOT="$ws" python3 "$reader" > "${tmp}/out" 2>&1; }
# `$1`'s sets, one `NAME=VALUE` per line.
sets_of() {
  python3 -c 'import json,sys; d=json.load(open(sys.argv[1])); [print(f"{n}={v}") for s in d.get(sys.argv[2], []) for n, v in s]' \
    "${tmp}/json" "$1"
}
read_json() { ENV_FLIP_ROOT="$ws" python3 "$reader" > "${tmp}/json" 2> "${tmp}/out"; }
# Two files declare AUTH_URL_ENV with values of their own, each setting it.
two_consts() {
  tree
  cat > "${ws}/crates/flipfix/src/a.rs" <<'RS'
pub const AUTH_URL_ENV: &str = "FLIPFIX_A_URL";
#[test]
fn sets_a() { unsafe { std::env::set_var(AUTH_URL_ENV, "a") }; }
RS
  cat >> "${ws}/crates/flipfix/tests/racy_pg.rs" <<'RS'
const AUTH_URL_ENV: &str = "FLIPFIX_B_URL";
#[test]
fn sets_b() { unsafe { std::env::set_var(AUTH_URL_ENV, "b") }; }
RS
}

two_consts
read_json; rc=$?
if [ "$rc" -eq 0 ] && sets_of flipfix::lib | grep -cx 'FLIPFIX_A_URL=a' >/dev/null \
  && sets_of flipfix::test::racy_pg | grep -cx 'FLIPFIX_B_URL=b' >/dev/null \
  && ! sets_of flipfix::lib | grep -c FLIPFIX_B_URL >/dev/null; then
  pass "a const several files declare resolves to the using file's own value"
else
  fail "a const resolved to another file's value: lib=$(sets_of flipfix::lib | tr '\n' ' ') racy_pg=$(sets_of flipfix::test::racy_pg | tr '\n' ' ') (rc=$rc)"
fi

tree
cat > "${ws}/crates/flipfix/src/r.rs" <<'RS'
#[test]
fn sets_ref() { let url = String::new(); unsafe { std::env::set_var("FLIPFIX_REF", &url) }; }
RS
read_json; rc=$?
if [ "$rc" -eq 0 ] && sets_of flipfix::lib | grep -cx 'FLIPFIX_REF=?' >/dev/null; then
  pass "a set_var value that is neither a literal nor a name is read as unknown"
else
  fail "set_var(X, &url) gave no X=? set (rc=$rc)"
fi

two_consts
cat > "${ws}/crates/flipfix/src/c.rs" <<'RS'
#[test]
fn sets_c() { unsafe { std::env::set_var(AUTH_URL_ENV, "c") }; }
RS
read_sets; rc=$?
if [ "$rc" -eq 2 ] && has 'FATAL: ambiguous const AUTH_URL_ENV for crates/flipfix/src/c.rs; defined in crates/flipfix/src/a.rs, crates/flipfix/tests/racy_pg.rs'; then
  pass "a name that falls back to several declarations is FATAL, naming them (rc=2)"
else
  fail "an ambiguous const is resolved silently (rc=$rc)"
fi

two_consts
cat > "${ws}/crates/flipfix/src/c.rs" <<'RS'
use flipfix::a::AUTH_URL_ENV;
#[test]
fn sets_c() { unsafe { std::env::set_var(AUTH_URL_ENV, "c") }; }
RS
read_json; rc=$?
if [ "$rc" -eq 0 ] && sets_of flipfix::lib | grep -cx 'FLIPFIX_A_URL=c' >/dev/null; then
  pass "a name a file imports resolves to the module its \`use\` names (rc=0)"
else
  fail "an imported const is not resolved through its use (rc=$rc)"
fi

two_consts
cat > "${ws}/crates/flipfix/src/c.rs" <<'RS'
#[test]
fn sets_c() { unsafe { std::env::set_var(AUTH_URL_ENV, "c") }; }
RS
sweep --leg Test; rc=$?
if [ "$rc" -eq 2 ] && has 'FATAL: ambiguous const AUTH_URL_ENV for crates/flipfix/src/c.rs'; then
  pass "the sweep refuses an ambiguous const too (rc=2)"
else
  fail "the sweep runs with an ambiguous const (rc=$rc)"
fi

quiet() {
  tree
  cat > "${ws}/crates/flipfix/tests/quiet.rs" <<'RS'
fn set(name: &str) { unsafe { std::env::set_var(name, "v") }; }
RS
  mkdir -p "${ws}/tools"
}
quiet
read_sets; rc=$?
if [ "$rc" -eq 2 ] && has 'FATAL: flipfix::test::quiet calls a setter and no set is read from it'; then
  pass "a binary with a setter call and no set read is FATAL (rc=2)"
else
  fail "a binary whose sets the reader cannot see passes (rc=$rc)"
fi
quiet
echo 'flipfix::test::quiet its one setter takes the name from its caller' > "${ws}/tools/env-flip-no-sets.txt"
read_sets; rc=$?
if [ "$rc" -eq 0 ]; then
  pass "such a binary named with its reason in tools/env-flip-no-sets.txt passes (rc=0)"
else
  fail "a listed binary is refused (rc=$rc)"
fi
quiet
echo 'flipfix::test::quiet' > "${ws}/tools/env-flip-no-sets.txt"
read_sets; rc=$?
if [ "$rc" -eq 2 ] && has 'FATAL: flipfix::test::quiet is in tools/env-flip-no-sets.txt with no reason'; then
  pass "an entry with no reason is FATAL (rc=2)"
else
  fail "an entry with no reason passes (rc=$rc)"
fi
quiet
printf '%s\n' 'flipfix::test::quiet its one setter takes the name from its caller' \
  'flipfix::lib it once set nothing it could read' > "${ws}/tools/env-flip-no-sets.txt"
read_sets; rc=$?
if [ "$rc" -eq 2 ] && has 'FATAL: flipfix::lib is in tools/env-flip-no-sets.txt and has sets now'; then
  pass "an entry for a binary with sets is FATAL (rc=2)"
else
  fail "a stale entry for a binary with sets passes (rc=$rc)"
fi
quiet
printf '%s\n' 'flipfix::test::quiet its one setter takes the name from its caller' \
  'flipfix::test::gone it was deleted' > "${ws}/tools/env-flip-no-sets.txt"
read_sets; rc=$?
if [ "$rc" -eq 2 ] && has 'FATAL: flipfix::test::gone is in tools/env-flip-no-sets.txt and calls no setter'; then
  pass "an entry for a binary with no setter is FATAL (rc=2)"
else
  fail "a stale entry for a binary with no setter passes (rc=$rc)"
fi
quiet
sweep --leg Test; rc=$?
if [ "$rc" -eq 2 ] && has 'FATAL: flipfix::test::quiet calls a setter and no set is read from it'; then
  pass "the sweep refuses that binary too (rc=2)"
else
  fail "the sweep runs with a binary whose sets it cannot see (rc=$rc)"
fi

if [ "$failures" -gt 0 ]; then
  echo "env-flip: ${failures} case(s) FAILED"
  exit 1
fi
echo "env-flip: OK"
