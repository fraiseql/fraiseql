//! `fraiseql_server::build_server` is part of every build, not only the one with the
//! `cli` feature: it is the one way a program builds a server, and an embedder that
//! turns the default features off still needs it.
//!
//! The assertion is the compile. This binary has no `required-features`, so the
//! `server-arrow-no-cli` feature combination (`--no-default-features --features arrow
//! --all-targets`) builds it without `cli`, and a re-export gated behind that feature
//! fails there, by name.
//!
//! **Execution engine:** none · **Infrastructure:** none · **Parallelism:** safe

#[test]
fn the_server_builder_is_exported_without_the_cli_feature() {
    let builder = std::any::type_name_of_val(&fraiseql_server::build_server);
    assert!(builder.ends_with("build_server"), "{builder}");
}
