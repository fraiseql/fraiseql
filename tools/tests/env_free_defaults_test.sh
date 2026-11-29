#!/usr/bin/env bash
# env_free_defaults_test.sh — the findings of tools/check-env-free-defaults.py.
#
# A check that read no default, or missed one of the shapes below, would pass the real
# tree too. Each case is a synthetic crate.
set -uo pipefail

repo_root="$(cd "$(dirname "$0")/../.." && pwd)"
check="${repo_root}/tools/check-env-free-defaults.py"
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT

failures=0
pass() { echo "  ok   $1"; }
fail() { echo "  FAIL $1"; failures=$((failures + 1)); sed 's/^/       /' "${tmp}/out"; }

# One config type: a serde default, a `Default` impl and the environment step. `$1` is the
# serde default's body, `$2` the `Default` impl's body.
write() {
  rm -rf "${tmp}/tree"
  mkdir -p "${tmp}/tree/crates/thing/src"
  cat > "${tmp}/tree/crates/thing/src/config.rs" <<RS
use std::env;

use serde::Deserialize;

/// A configuration.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ThingConfig {
    /// The URL.
    #[serde(default = "default_url")]
    pub url: String,
}

fn default_url() -> String {
${1}
}

/// A helper that reads a variable.
fn from_shell() -> String {
    env::var("THING_URL").unwrap_or_default()
}

impl Default for ThingConfig {
    fn default() -> Self {
${2}
    }
}

impl ThingConfig {
    /// The environment step reads variables, and is not a default.
    #[must_use]
    pub fn with_env_overrides(mut self) -> Self {
        if let Ok(url) = env::var("THING_URL") {
            self.url = url;
        }
        self
    }
}
RS
}

FIXED='    "http://localhost".to_string()'
DEFAULT_OK='        Self { url: default_url() }'

run() { ENV_FREE_DEFAULTS_ROOT="${tmp}/tree" python3 "$check" > "${tmp}/out" 2>&1; }
has() { grep -F -- "$1" "${tmp}/out" > /dev/null; }

echo "env-free-defaults: the check's findings"

write "$FIXED" "$DEFAULT_OK"
run; rc=$?
if [ "$rc" -eq 0 ] && has 'OK — 2 configuration defaults'; then
  pass "fixed defaults pass; the environment step may read variables (rc=0)"
else
  fail "fixed defaults are refused (rc=$rc)"
fi

write '    env::var("THING_URL").unwrap_or_else(|_| "http://localhost".to_string())' "$DEFAULT_OK"
run; rc=$?
if [ "$rc" -eq 1 ] && has 'config.rs:10: `serde(default = "default_url")` reads the environment (default_url → env::var)' \
  && has '`impl Default for ThingConfig` reads the environment (default_url → env::var)'; then
  pass "a serde default reading a variable is a finding, and so is the Default that calls it (rc=1)"
else
  fail "a serde default reading a variable passes (rc=$rc)"
fi

write '    std::env::var_os("THING_URL").map(|v| v.to_string_lossy().into_owned()).unwrap_or_default()' "$DEFAULT_OK"
run; rc=$?
if [ "$rc" -eq 1 ] && has '`serde(default = "default_url")` reads the environment'; then
  pass "std::env::var_os is a read too (rc=1)"
else
  fail "std::env::var_os passes (rc=$rc)"
fi

write '    from_shell()' "$DEFAULT_OK"
run; rc=$?
if [ "$rc" -eq 1 ] && has '(default_url → from_shell → env::var)'; then
  pass "a read through a helper is a finding, with its chain (rc=1)"
else
  fail "a read through a helper passes (rc=$rc)"
fi

write "$FIXED" '        Self { url: env::var("THING_URL").unwrap_or_default() }'
run; rc=$?
if [ "$rc" -eq 1 ] && has '`impl Default for ThingConfig` reads the environment (env::var)'; then
  pass "a Default of a deserialized type reading a variable is a finding (rc=1)"
else
  fail "a Default reading a variable passes (rc=$rc)"
fi

write '    // env::var("THING_URL") was the old default.
    "env::var(\"THING_URL\")".to_string()' "$DEFAULT_OK"
run; rc=$?
if [ "$rc" -eq 0 ]; then
  pass "a read in a comment or a string literal is not code (rc=0)"
else
  fail "a read in a comment or a string is a finding (rc=$rc)"
fi

write "$FIXED" "$DEFAULT_OK"
cat >> "${tmp}/tree/crates/thing/src/config.rs" <<'RS'

/// Not deserialized: its default may read what it likes.
pub struct Runtime {
    url: String,
}

impl Default for Runtime {
    fn default() -> Self {
        Self { url: env::var("THING_URL").unwrap_or_default() }
    }
}
RS
cat > "${tmp}/tree/crates/thing/src/tests.rs" <<'RS'
#[derive(serde::Deserialize)]
struct Fixture {
    #[serde(default = "fixture_url")]
    url: String,
}

fn fixture_url() -> String {
    std::env::var("THING_URL").unwrap_or_default()
}
RS
run; rc=$?
if [ "$rc" -eq 0 ]; then
  pass "a Default of a type nothing deserializes, and a test file, are not read (rc=0)"
else
  fail "a non-config Default or a test file is a finding (rc=$rc)"
fi

rm -rf "${tmp}/tree"
mkdir -p "${tmp}/tree/crates/thing/src"
echo 'pub fn f() {}' > "${tmp}/tree/crates/thing/src/lib.rs"
run; rc=$?
if [ "$rc" -eq 2 ] && has 'FATAL'; then
  pass "a tree with no default read is refused, not passed (rc=2)"
else
  fail "a reader that read nothing passes (rc=$rc)"
fi

if [ "$failures" -ne 0 ]; then
  echo "env-free-defaults: ${failures} case(s) failed"
  exit 1
fi
echo "env-free-defaults: all cases pass"
