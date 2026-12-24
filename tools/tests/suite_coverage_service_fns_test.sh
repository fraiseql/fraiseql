#!/usr/bin/env bash
# Unit tests for the service-reading-test side of tools/check-suite-coverage.py.
#
# Run directly:  bash tools/tests/suite_coverage_service_fns_test.sh
# Exits non-zero if any assertion fails.
#
# An ungated lib test module compiles with every lib run, so every lib run was credited
# with it, including one in a leg that binds no database. A test there that reads one
# returns before it asserts anything: green in the leg that runs it, and run in no leg
# that could make it assert. Each such test is now a target of its own, covered only by
# an invocation that selects it in a leg binding its service.
#
# Two refinements keep it from asking for a service a test does not use:
#
#   * a helper call resolves by scope, innermost inline mod first, so a test calling an
#     in-memory `rig()` is not charged with a database `rig()` in a sibling mod;
#   * a variable a test sets itself before reading it is no read of a service. Only that
#     variable: setting another one changes nothing.
#
# No Rust toolchain and no cargo: the gate reads source as text.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/../.." && pwd)"
GATE="$REPO_ROOT/tools/check-suite-coverage.py"

TESTS_RUN=0
TESTS_FAILED=0
WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT

# make_fixture <dir> <crate-features-toml> <tests.rs body> <dagger cargo line>
#              [<env binding>] [<attributes on the `mod tests;` declaration>]
# A minimal repo: one crate with a lib, an UNGATED `mod tests`, and one Dagger
# invocation. Everything the assertion turns on is in the tests.rs body and the
# invocation, so a verdict is attributable to those two alone. The sixth argument
# replaces the declaration's `#[cfg(test)]`, for the cases that gate the module itself.
make_fixture() {
    local dir="$1" features="$2" body="$3" invocation="$4" env_binding="${5:-}"
    local mod_attrs="${6:-#[cfg(test)]}"
    mkdir -p "$dir/tools" "$dir/.dagger" "$dir/crates/demo/src" "$dir/.github/workflows"
    cp "$GATE" "$dir/tools/check-suite-coverage.py"

    # #1289: the gate now also asks whether a covering leg can fail a merge, so a
    # fixture has to say how its Dagger leg reaches CI. One workflow calling
    # `dagger call test`, and a mirror declaring that job's context required —
    # which keeps every verdict below attributable to the feature gates under test
    # rather than to a missing merge gate.
    cat >"$dir/.github/workflows/gates.yml" <<'YML'
name: Gates
on:
  push:
jobs:
  gates:
    runs-on: ubuntu-latest
    steps:
      - run: dagger call test --source=.
YML

    cat >"$dir/tools/required-checks.toml" <<'TOML'
required = ["gates"]
TOML

    cat >"$dir/Cargo.toml" <<'TOML'
[workspace]
members = ["crates/demo"]
TOML

    cat >"$dir/crates/demo/Cargo.toml" <<TOML
[package]
name = "demo"
version = "0.0.0"
edition = "2021"

[features]
$features
TOML

    # `mod tests` is UNGATED unless a case passes its own attributes: the point of
    # most cases is that the module-chain scan sees nothing here and the inner scan must.
    printf 'pub fn thing() -> u8 { 1 }\n\n%s\nmod tests;\n' "$mod_attrs" \
        >"$dir/crates/demo/src/lib.rs"

    printf '%s\n' "$body" >"$dir/crates/demo/src/tests.rs"

    # The optional fifth argument binds a service to the leg. `inv.env` is read
    # out of the `WithEnvVariable(...)` calls inside the Go function, exactly as
    # `.dagger/main.go` writes them, so a fixture leg can be made to bind a
    # service or deliberately not to (#1297).
    local binding=""
    if [ -n "$env_binding" ]; then
        binding="	_ = ctr.WithEnvVariable(\"$env_binding\", \"stub\")"
    fi
    cat >"$dir/.dagger/main.go" <<GO
package main

func (m *FraiseqlCi) Test() string {
$binding
	script := []string{
		"$invocation",
	}
	return script[0]
}
GO
}

# expect <label> <expected-exit> <fixture-dir> [<substring-that-must-appear>]
expect() {
    local label="$1" want="$2" dir="$3" needle="${4:-}"
    TESTS_RUN=$((TESTS_RUN + 1))
    local out rc
    set +e
    out="$(cd "$dir" && python3 tools/check-suite-coverage.py 2>&1)"
    rc=$?
    set -e
    if [ "$rc" -ne "$want" ]; then
        echo "FAIL  $label: exit $rc, wanted $want"
        printf '%s\n' "$out" | sed 's/^/        /'
        TESTS_FAILED=$((TESTS_FAILED + 1))
        return
    fi
    if [ -n "$needle" ] && ! printf '%s' "$out" | grep -cF -- "$needle" >/dev/null; then
        echo "FAIL  $label: output did not mention '$needle'"
        printf '%s\n' "$out" | sed 's/^/        /'
        TESTS_FAILED=$((TESTS_FAILED + 1))
        return
    fi
    echo "PASS  $label"
}

# refuse <label> <fixture-dir> <substring-that-must-not-appear>
refuse() {
    local label="$1" dir="$2" needle="$3"
    TESTS_RUN=$((TESTS_RUN + 1))
    local out
    out="$(cd "$dir" && python3 tools/check-suite-coverage.py 2>&1 || true)"
    if printf '%s' "$out" | grep -cF -- "$needle" >/dev/null; then
        echo "FAIL  $label: output mentions '$needle'"
        printf '%s\n' "$out" | sed 's/^/        /'
        TESTS_FAILED=$((TESTS_FAILED + 1))
        return
    fi
    echo "PASS  $label"
}

DB_BODY='#[test]
fn needs_no_service() {}

#[test]
fn reads_the_database() {
    let Some(_url) = fraiseql_test_support::try_database_url() else {
        return;
    };
}'

TWO_RIGS='fn shared() -> Option<String> {
    fraiseql_test_support::try_database_url()
}

mod on_disk {
    fn rig() -> Option<String> {
        fraiseql_test_support::try_database_url()
    }

    #[test]
    fn uses_the_database_rig() {
        let _ = rig();
    }

    mod nested {
        #[test]
        fn uses_the_shared_helper() {
            let _ = super::super::shared();
            let _ = shared();
        }
    }
}

mod in_memory {
    fn rig() -> u8 {
        1
    }

    #[test]
    fn uses_the_memory_rig() {
        let _ = rig();
    }
}'

SETS_BODY='#[test]
fn sets_the_variable_it_reads() {
    temp_env::with_var("REDIS_URL", Some("redis://localhost:1"), || {
        let _ = std::env::var("REDIS_URL");
    });
}

#[test]
fn reads_the_variable_before_setting_it() {
    let _ = std::env::var("REDIS_URL");
    temp_env::with_var("REDIS_URL", Some("redis://localhost:1"), || {});
}

#[test]
fn sets_another_variable() {
    temp_env::with_var("OTHER_URL", Some("redis://localhost:1"), || {
        let _ = std::env::var("REDIS_URL");
    });
}'

IGNORED_BODY='#[test]
#[ignore = "run by a sibling in a child process"]
fn a_child_case() {
    let _ = fraiseql_test_support::try_database_url();
}'

echo "suite-coverage tests that read a service"
echo

echo "── a database test in an ungated module needs a leg that binds a database ──"
make_fixture "$WORK/db_none" "" "$DB_BODY" "cargo test -p demo --lib"
expect "a lib run in a leg binding no database does not cover it" 1 "$WORK/db_none" \
    "ORPHAN demo::lib::tests::reads_the_database: needs=['postgres']"
refuse "...and a test reading no service is no target" "$WORK/db_none" "needs_no_service"

make_fixture "$WORK/db_bound" "" "$DB_BODY" "cargo test -p demo --lib" DATABASE_URL
expect "...a lib run in a leg binding one does" 0 "$WORK/db_bound"

make_fixture "$WORK/db_other" "" "$DB_BODY" "cargo test -p demo --lib -- tests::needs_no_service" DATABASE_URL
expect "...a filter selecting another test does not" 1 "$WORK/db_other" \
    "ORPHAN demo::lib::tests::reads_the_database"

make_fixture "$WORK/db_named" "" "$DB_BODY" "cargo test -p demo --lib -- tests::reads_the_database" DATABASE_URL
expect "...a filter selecting it does" 0 "$WORK/db_named"

echo
echo "── a helper resolves by scope: innermost mod, then the mods around it ──"
make_fixture "$WORK/rigs" "" "$TWO_RIGS" "cargo test -p demo --lib"
expect "a test calling the database rig of its mod is a target" 1 "$WORK/rigs" \
    "ORPHAN demo::lib::tests::on_disk::uses_the_database_rig"
expect "...and one calling a helper of an enclosing mod" 1 "$WORK/rigs" \
    "ORPHAN demo::lib::tests::on_disk::nested::uses_the_shared_helper"
refuse "...a test calling the memory rig of a sibling mod is not" "$WORK/rigs" "uses_the_memory_rig"

echo
echo "── a variable the test sets itself is no read of a service ──"
make_fixture "$WORK/sets" "" "$SETS_BODY" "cargo test -p demo --lib"
refuse "a test setting the variable it reads is no target" "$WORK/sets" "sets_the_variable_it_reads"
expect "...a test setting another variable still reads the service" 1 "$WORK/sets" \
    "ORPHAN demo::lib::tests::sets_another_variable: needs=['redis']"
expect "...and so does one reading it before it sets it" 1 "$WORK/sets" \
    "ORPHAN demo::lib::tests::reads_the_variable_before_setting_it: needs=['redis']"

echo
echo "── an #[ignore]d test is covered only by an --ignored run ──"
make_fixture "$WORK/ign" "" "$IGNORED_BODY" "cargo test -p demo --lib" DATABASE_URL
expect "a plain run in a leg binding a database does not cover it" 1 "$WORK/ign" \
    "no invocation in a leg binding it runs it with \`--ignored\`"

make_fixture "$WORK/ign_run" "" "$IGNORED_BODY" "cargo test -p demo --lib -- --ignored" DATABASE_URL
expect "...an --ignored run there does" 0 "$WORK/ign_run"

echo
echo "$TESTS_RUN assertions, $TESTS_FAILED failed"
[ "$TESTS_FAILED" -eq 0 ]
