# FraiseQL Core Benchmarks

Criterion benchmarks for `fraiseql-core`. None of them needs a database: each one runs
against in-memory adapters, fixtures in `fixtures/`, or the code under test alone.

| Bench | What it measures | Features |
|-------|------------------|----------|
| `graphql_parse` | Parsing GraphQL documents | — |
| `cache` | Single-threaded result-cache latency | — |
| `cache_concurrent_bench` | Result-cache throughput under concurrent access | — |
| `executor_instructions` | Instruction counts of `Executor::execute` over an in-memory adapter | — |
| `project_entity` | Time the selection-driven projector takes per row | — |
| `sql_projection_benchmark` | Projection SQL generation | — |
| `design_analysis` | Schema design-quality analysis | `schema-lint` |
| `federation_bench` | Federation operations | `federation` |
| `memory_profile` | Allocations, with dhat | `dhat-heap` |

## Running

```bash
cargo bench -p fraiseql-core --bench graphql_parse
cargo bench -p fraiseql-core --bench design_analysis --features schema-lint
```

Compare two runs with saved baselines:

```bash
cargo bench -p fraiseql-core -- --save-baseline before
# make the change
cargo bench -p fraiseql-core -- --save-baseline after
critcmp before after
```

See [docs/contributing/benchmarks.md](../../../docs/contributing/benchmarks.md) for the
benchmark suites of the other crates and the load tests.
