# fraiseql

FraiseQL v2 - Compiled GraphQL execution engine for relational databases.

## Installation

```toml
[dependencies]
fraiseql = { version = "2.3", features = ["server"] }
```

## Quick Start

```rust,no_run
use fraiseql::server::{Artifact, ServerConfig, anyhow, build_server};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // The configuration names the database and the compiled schema.
    let config = ServerConfig::from_file("fraiseql.toml").map_err(anyhow::Error::msg)?;
    let artifact = Artifact::from_file(&config.schema_path)?;

    // Connects to PostgreSQL and builds every subsystem the configuration enables.
    let server = build_server(config, artifact).await?;
    server.serve().await?;
    Ok(())
}
```

## Feature Flags

- `postgres` (default) - PostgreSQL support
- `server` - HTTP server
- `observers` - Reactive business logic
- `arrow` - Apache Arrow Flight
- `wire` - Streaming queries (PostgreSQL wire protocol)
- `federation` - Apollo Federation v2 directives
- `cli` - `fraiseql-cli` (compile, lint, validate, generate)
- `full` - All features

## Documentation

See [docs.fraiseql.dev](https://docs.fraiseql.dev) for full documentation.

## Migration from Individual Crates

Before:

```rust,ignore
use fraiseql_core::{CompiledSchema, runtime::Executor};
use fraiseql_server::build_server;
```

After:

```rust,ignore
use fraiseql::prelude::*;
use fraiseql::server::build_server;
```

Individual crates remain available for advanced use cases.
