#![allow(clippy::unwrap_used, clippy::panic)] // Reason: test code, panics are acceptable
//! Every checked-in `schema.compiled.json` that a test or an example reads is what
//! `fraiseql compile` writes for its source schema, byte for byte but for the producer
//! stamp: the `fraiseql_version` line and the `_content_hash` line that covers it. Those two
//! change with every release, which is not a change to what the schema compiles to. The
//! checked-in file also ends with a newline, as every text file in the repository does.
//!
//! A compiled schema written by hand can hold a shape the compiler never produces, and a
//! reader tested against it is tested against nothing the compiler gives it. Each artifact
//! here is compiled from its source and compared with the file. To rewrite the artifacts
//! after an intentional change to a source or to the compiler:
//!
//! ```sh
//! FRAISEQL_BLESS=1 cargo test -p fraiseql-cli --test compiled_fixtures_are_current_test
//! ```
//!
//! **Execution engine:** in-memory (no database required)
//! **Infrastructure:** none
//! **Parallelism:** one test; each compile writes to its own temp dir.

use std::path::{Path, PathBuf};

use fraiseql_cli::commands::compile;

/// Each source schema and the compiled schemas checked in from it, from the workspace root.
/// The codegen fixture is the example's schema, from the one source, so the two cannot
/// drift apart.
const ARTIFACTS: [(&str, &str); 2] = [
    (
        "examples/typescript-client/schema.json",
        "examples/typescript-client/schema.compiled.json",
    ),
    (
        "examples/typescript-client/schema.json",
        "crates/fraiseql-codegen/tests/fixtures/tutorial.schema.compiled.json",
    ),
];

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// What `fraiseql compile <source> -o <out>` writes for `source`.
async fn compiled(source: &Path) -> Vec<u8> {
    let dir = tempfile::TempDir::new().unwrap();
    let out = dir.path().join("schema.compiled.json");
    compile::run(
        source.to_str().unwrap(),
        None,
        None,
        Vec::new(),
        Vec::new(),
        Vec::new(),
        out.to_str().unwrap(),
        false,
        None,
        None,
        false,
        false,
        false,
        None,
    )
    .await
    .unwrap_or_else(|e| panic!("{} compiles: {e:#}", source.display()));
    std::fs::read(&out).unwrap()
}

/// `artifact` with its producer stamp masked: the top-level `fraiseql_version` and
/// `_content_hash` lines, which a version bump changes and nothing else does.
fn unstamped(artifact: &[u8]) -> String {
    String::from_utf8_lossy(artifact)
        .lines()
        .map(|line| {
            if line.starts_with("  \"fraiseql_version\": ") {
                "  \"fraiseql_version\": <version>"
            } else if line.starts_with("  \"_content_hash\": ") {
                "  \"_content_hash\": <hash>"
            } else {
                line
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[tokio::test]
async fn every_checked_in_compiled_schema_is_what_its_source_compiles_to() {
    let root = workspace_root();
    let bless = std::env::var_os("FRAISEQL_BLESS").is_some();
    let mut stale = Vec::new();
    for (source, artifact) in ARTIFACTS {
        let written = compiled(&root.join(source)).await;
        let path = root.join(artifact);
        if bless {
            std::fs::write(&path, [written.as_slice(), b"\n"].concat()).unwrap();
        } else if std::fs::read(&path).ok().map(|f| unstamped(&f)) != Some(unstamped(&written)) {
            stale.push(format!("  {artifact} is not what {source} compiles to"));
        }
    }
    assert!(
        stale.is_empty(),
        "stale compiled schemas:\n{}\nRewrite them with:\n  FRAISEQL_BLESS=1 cargo test -p \
         fraiseql-cli --test compiled_fixtures_are_current_test",
        stale.join("\n")
    );
}
