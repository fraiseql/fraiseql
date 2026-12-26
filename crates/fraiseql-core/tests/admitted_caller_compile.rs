//! The executor takes the principal admission produced, not one any caller can build.
//!
//! Each case under `admitted_caller_compile/` fails to compile, and its checked `.stderr`
//! names why: a bare `SecurityContext` is not an `AdmittedCaller`; an `AdmittedCaller`
//! cannot be written out of its field, scoped to another tenant, or turned into a
//! `DeclaredCaller`. A case that failed for another reason, or one that compiled, fails
//! this test.
//!
//! The diagnostics are rustc's, so they are checked under the toolchain the repository
//! pins, the one the Postgres integration leg builds with: run under another, the test
//! refuses rather than compare text another compiler wrote. No case's diagnostic points
//! into the standard library, whose sources a build image may not hold.

#![allow(clippy::panic)] // Reason: test code, a panic is the failure report

use std::{path::Path, process::Command};

/// The channel `rust-toolchain.toml` pins.
fn pinned_channel() -> String {
    let file = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../rust-toolchain.toml");
    let text =
        std::fs::read_to_string(&file).unwrap_or_else(|e| panic!("read {}: {e}", file.display()));
    text.lines()
        .find_map(|line| {
            let value = line.trim().strip_prefix("channel")?.trim().strip_prefix('=')?;
            Some(value.trim().trim_matches('"').to_string())
        })
        .unwrap_or_else(|| panic!("{} names no channel", file.display()))
}

/// The version of the `rustc` cargo builds the cases with.
fn rustc_version() -> String {
    let rustc = std::env::var("RUSTC").unwrap_or_else(|_| "rustc".to_string());
    let out = Command::new(&rustc)
        .arg("--version")
        .output()
        .unwrap_or_else(|e| panic!("run {rustc} --version: {e}"));
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// The control for `a_bare_context_is_not_admitted`: the call it makes with a bare
/// context compiles with the caller admission produced, so the case is refused for the
/// type it passes, not for a method that is gone. Compiled with this file, never run.
#[allow(dead_code)] // Reason: compiling it is the control; it is never called
async fn the_executor_takes_an_admitted_caller(
    executor: &fraiseql_core::runtime::Executor,
    caller: &fraiseql_core::security::AdmittedCaller,
) {
    let _ = executor.execute_with_security("{ a }", None, caller).await;
}

#[test]
fn the_executor_refuses_a_principal_admission_did_not_produce() {
    let pinned = pinned_channel();
    let rustc = rustc_version();
    assert!(
        rustc.starts_with(&format!("rustc {pinned} ")),
        "the checked diagnostics are rustc {pinned}'s; this build uses `{rustc}`. \
         They are checked on the pinned toolchain, in the Postgres integration leg"
    );
    let cases = trybuild::TestCases::new();
    cases.compile_fail("tests/admitted_caller_compile/*.rs");
}
