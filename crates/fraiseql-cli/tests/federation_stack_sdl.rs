//! The federation stack's subgraph SDLs are what its `fraiseql.toml` files compile to.
//!
//! fraiseql-core's `tests/federation/docker_*.rs` query a router over three FraiseQL
//! subgraphs (users, orders, products). Each is authored as
//! `crates/fraiseql-core/tests/federation/fixtures/stack/<name>/fraiseql.toml`; the
//! integration leg compiles it and serves it. The router is given the supergraph those
//! subgraphs compose into, `stack/supergraph.graphql`, which
//! `tools/federation/run-compose-check.sh` composes from the committed `schema.graphql`
//! beside each `fraiseql.toml` and requires to be current.
//!
//! This test closes the chain on the other side: each committed `schema.graphql` is the
//! `_service` SDL its `fraiseql.toml` compiles to. After a change to a fixture or to SDL
//! rendering, re-bless with `BLESS_FEDERATION_SDL=1`, then run
//! `make federation-compose-check` to recompose the supergraph.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)] // Reason: test code

use std::path::{Path, PathBuf};

const SUBGRAPHS: [&str; 3] = ["users", "orders", "products"];

fn stack_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../fraiseql-core/tests/federation/fixtures/stack")
}

/// The `_service` SDL the subgraph's `fraiseql.toml` compiles to.
async fn rendered_sdl(subgraph: &str) -> String {
    let scratch = tempfile::tempdir().unwrap();
    let input = scratch.path().join("fraiseql.toml");
    std::fs::copy(stack_dir().join(subgraph).join("fraiseql.toml"), &input).unwrap();
    let output = scratch.path().join("schema.compiled.json");
    fraiseql_cli::commands::compile::run(
        &input.to_string_lossy(),
        None,
        None,
        Vec::new(),
        Vec::new(),
        Vec::new(),
        &output.to_string_lossy(),
        false,
        None,
        None,
        false,
        true,
        false,
        None,
    )
    .await
    .unwrap_or_else(|e| panic!("{subgraph}/fraiseql.toml does not compile: {e:#}"));
    let compiled = std::fs::read_to_string(&output).unwrap();
    let schema = fraiseql_core::schema::CompiledSchema::from_json(&compiled, false).unwrap();
    let sdl = schema.federation_service_sdl().expect("the subgraph enables federation");
    format!("{}\n", sdl.trim_end())
}

#[tokio::test]
async fn committed_stack_sdl_is_what_each_subgraph_compiles_to() {
    let bless = std::env::var_os("BLESS_FEDERATION_SDL").is_some();
    for subgraph in SUBGRAPHS {
        let rendered = rendered_sdl(subgraph).await;
        let path = stack_dir().join(subgraph).join("schema.graphql");
        if bless {
            std::fs::write(&path, &rendered).unwrap();
            continue;
        }
        let committed = std::fs::read_to_string(&path).unwrap_or_else(|e| {
            panic!("{}: {e}; bless it with BLESS_FEDERATION_SDL=1", path.display())
        });
        assert_eq!(
            committed,
            rendered,
            "{} is not what {subgraph}/fraiseql.toml compiles to; re-bless with \
             BLESS_FEDERATION_SDL=1, then run `make federation-compose-check`",
            path.display()
        );
    }
}
