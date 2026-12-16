# FraiseQL Documentation

## Where to start

| If you want to… | Go to… |
|-----------------|--------|
| Understand the system at a glance | [`architecture.md`](../architecture.md) — framework map (crates, modules, data flow) |
| Read the conceptual architecture | [`docs/architecture/overview.md`](architecture/overview.md) |
| Read why design decisions were made | [`docs/adr/`](adr/) — 14 Architecture Decision Records |
| Set up a development environment | [`.claude/CLAUDE.md`](../.claude/CLAUDE.md) |
| Understand the branching / release model | [`docs/contributing/branching-model.md`](contributing/branching-model.md) — trunk-based development |
| Run the server in production | [`docs/runbooks/`](runbooks/) — 15 incident response runbooks |
| Run a federated subgraph behind a gateway (what the supergraph shows, contracts) | [`docs/guides/federation-gateway-deployment.md`](guides/federation-gateway-deployment.md) |
| Deploy on FreeBSD (Jails + ZFS + Caddy) | [`docs/guides/freebsd-deployment.md`](guides/freebsd-deployment.md) |
| Understand the cache system | [`docs/modules/cache.md`](modules/cache.md) |
| Serve text in several languages (localized fields, request locale) | [`docs/guides/localization.md`](guides/localization.md) |
| Hold an input field's values to rules (email, pattern, length, range, …) | [`docs/features/input-rules.md`](features/input-rules.md) |
| Understand what a missing non-null value returns | [`docs/features/non-null-completion.md`](features/non-null-completion.md) |
| Refuse a request from SQL with an identifier the client maps (`forbidden:<identifier>`) | [`docs/features/sql-refusals.md`](features/sql-refusals.md) |
| Write a `DateTime`, `LocalDateTime`, `Date` or `Time` value | [`docs/features/temporal-values.md`](features/temporal-values.md) |
| Give SQL per-request values (claims, headers, literals) | [`docs/features/session-variables.md`](features/session-variables.md) |
| Understand how paginated reads are ordered | [`docs/features/pagination.md`](features/pagination.md) |
| Know exactly what a `where` operator matches (nulls, case, `LIKE`, arrays) | [`docs/filter-operator-semantics.md`](filter-operator-semantics.md) |
| Filter strings accent-insensitively (`aicontains`, …) | [`docs/features/accent-insensitive-filters.md`](features/accent-insensitive-filters.md) |
| Understand window functions | [`docs/modules/window-functions.md`](modules/window-functions.md) |
| Understand analytics fact tables | [`docs/modules/fact-table.md`](modules/fact-table.md) |
| See the PostgreSQL 18 feature measurements (uuidv7, SQL/JSON, RETURNING) | [`docs/benchmarks/pg18-evaluations.md`](benchmarks/pg18-evaluations.md) |
| Check database feature compatibility | [`docs/database-compatibility.md`](database-compatibility.md) |
| Review the threat model | [`docs/security/`](security/) |
| Understand the test strategy | [`docs/testing.md`](testing.md) |
| Why FraiseQL exists | [`docs/value-proposition.md`](value-proposition.md) |

## Directory Map

```text
docs/
├── README.md                    ← this file
├── adr/                         ← Architecture Decision Records (14 ADRs)
│   ├── 0001-three-layer-architecture.md
│   ├── 0002-database-driver-choices.md
│   ├── 0003-feature-flag-strategy.md
│   ├── 0004-server-crate-decomposition.md
│   ├── 0005-sdk-tier-strategy.md
│   ├── 0006-wire-protocol-justification.md
│   ├── 0007-crypto-algorithm-choices.md
│   ├── 0008-clippy-pedantic-strategy.md
│   ├── 0009-database-feature-parity.md
│   ├── 0010-async-mutation-handlers.md
│   ├── 0012-async-trait-retention.md
│   ├── 0013-mutation-response-v2-schema.md
│   └── 0014-federation-entity-backing-source.md
├── architecture/                ← Conceptual architecture docs
│   ├── README.md                ← Navigation guide
│   ├── overview.md              ← 3-layer model, security, error handling
├── auth/                        ← Authentication provider guides
├── modules/                     ← Module orientation guides
│   ├── cache.md                 ← Cache sharding, TTL, cascade invalidation
│   ├── window-functions.md      ← 3-stage pipeline, dialect table
│   └── fact-table.md            ← tf_* pattern, introspection flow
├── features/                    ← Feature guides (pagination, audit logging, CDC, …)
├── operations/                  ← Schema lifecycle, observer idempotency
├── runbooks/                    ← 15 incident response runbooks
├── security/                    ← Threat model, complexity limits
├── database-compatibility.md    ← Feature matrix by database backend
├── filter-operator-semantics.md ← What each `where` operator matches (the SQL oracle's contract)
├── fuzzing.md                   ← Fuzzing setup and targets
├── linting.md                   ← Lint policy and rationale
├── testing.md                   ← Testing strategy overview
└── value-proposition.md         ← Why FraiseQL exists
```
