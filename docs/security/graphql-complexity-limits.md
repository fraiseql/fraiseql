# GraphQL Complexity Limits

Audit of all GraphQL query complexity and abuse protections in FraiseQL.

## Implemented Protections

| Limit | Default | Configurable | Location |
|-------|---------|-------------|----------|
| **Alias amplification** | 30 aliases | No (hardcoded) | `crates/fraiseql-server/src/validation.rs:459` |
| **Query depth** | 10 levels | Yes (`max_query_depth` in `fraiseql.toml`) | `crates/fraiseql-server/src/validation.rs:457` |
| **Query complexity** | 100 000 | Yes (`max_query_complexity` in `[validation]`) | `crates/fraiseql-core/src/graphql/complexity.rs`, `graphql/list_shapes.rs` |
| **Page size** | 1000 rows | Yes (`max_page_size` in `[validation]`, `FRAISEQL_MAX_PAGE_SIZE` env) | `crates/fraiseql-core/src/runtime/executor/runners/query_params.rs` (`enforce_max_page_size`, `NestedPages`) |
| **Offset depth** | none | Yes (`max_offset` in `[validation]`, `FRAISEQL_MAX_OFFSET` env) | `crates/fraiseql-core/src/runtime/executor/runners/query_params.rs` (`enforce_max_offset`); see [pagination](../features/pagination.md#deep-offset) |
| **Federation batch** | 1000 representations | No (hardcoded) | `crates/fraiseql-server/src/federation/` |
| **Fragment cycles** | refused | No | `crates/fraiseql-core/src/graphql/fragment_resolver.rs` (`FragmentError::CircularFragmentReference`); the validator scores a spread cycle over its limits (`graphql/complexity.rs`) |

### Alias Amplification (Hardcoded at 30)

```text
Location: crates/fraiseql-server/src/validation.rs
  Line 459: max_aliases_per_query: 30 (default in RequestValidator)
  Line 179: if alias_count > self.max_aliases_per_query → 429 TooManyRequests
```

A query with 31+ aliases on the same field is rejected. This prevents a client from
forcing the server to resolve the same field 1000+ times via aliasing.

### Query Depth (Default 11, Configurable)

```text
Default: fraiseql_core::schema::DEFAULT_MAX_QUERY_DEPTH = 11

fraiseql.toml override:
  [validation]
  max_query_depth = 15
```

A query exceeding the depth limit is rejected with a `QueryTooDeep` error before reaching
the database. The same bound decides how deep the selection resolver and the projectors
follow a document, so every level a query may reach is projected through its selection.
11 is the depth GraphQL queries were held to before there was a default; past about 49 a
declared value cannot bind on GraphQL, whose parser refuses a document nested past 50
brackets.

A REST leaf `?select=` of an object field (`members?select=id,team`) means the whole
object: every field its type declares, each gated as a read of that type. That expansion
follows the schema, not a selection, so it is bounded on its own: it goes at most **4 object
levels** down. A type that reaches itself (`Folder.parent`), or any object nested deeper,
answers **400** rather than being truncated or served as stored. To read deeper, name the
fields you want through GraphQL, whose sub-selections are bounded by `max_query_depth`.

### Page Size (Default 1000, Configurable)

The `first`/`last`/`limit` argument on a **root** query is capped before it reaches SQL
(#421). This is the one pagination knob that sizes the database scan, the materialized
JSONB, and the response buffer — an arbitrarily large value is an unbounded-pagination
denial-of-service lever.

The same value is the **default page size**. A GraphQL list read written without a page
argument reads `max_page_size` rows, in the relation's own order, and a nested list
without one reads its first `max_page_size` elements. A page the client writes (`limit` or
`offset`) reads in the order the query declares for paging. A nested `limit` and
`offset` are honoured, and held to the same bounds as at the root: a negative value, or a
`limit` over `max_page_size`, is refused. An embedder that sets
`RuntimeConfig::max_page_size` to `None` opts out of the ceiling and the default page
together.

```text
Location: crates/fraiseql-core/src/runtime/executor/runners/query_params.rs (enforce_max_page_size)
  Enforced in the regular runner (query_regular.rs) and the relay runner (query_relay.rs).

Precedence (highest first):
  FRAISEQL_MAX_PAGE_SIZE env  (a positive integer; anything else refuses boot)
  [validation] max_page_size  (fraiseql.toml → compiled schema)
  RuntimeConfig::max_page_size default (1000)
```

A request exceeding the ceiling is rejected with a `Validation` error
(`` `first` 5000000 exceeds the maximum page size of 1000 ``) before any SQL is issued.

### Complexity Error Rate Limiting

Not implemented. A query refused for its depth, complexity or alias count is not
rate-limited as such: no limiter counts complexity refusals, and there is no key
to configure one. The request-level rate limiter (`[rate_limiting]` in the server
config) still counts the request like any other.

---

## Cost Budgets (#379)

The estimated operation cost (the complexity score, with root-operation
`[cost_weights]` overriding their subtree walk) is enforced at three
levels:

| Level | Config | Rejection | Scope |
|-------|--------|-----------|-------|
| Schema-wide per-request ceiling | `[security.cost_budget] per_request_max` | `OPERATION_COST_EXCEEDED` (200 + `errors[]`, not retryable); `BAD_REQUEST` 400 over REST; `RESOURCE_EXHAUSTED` over gRPC | **Inside the executor** — every transport that executes a GraphQL document (`/graphql` POST/GET/QUERY, MCP, the functions bridge, direct embedders), **and** every direct read that never had a document (the REST read surface, both gRPC read arms); **and** every REST write, bulk write, export and exact count, and every gRPC mutation, scored as below |
| Per-tenant per-request budget | tenant-quota admin API `cost_budget` | `OPERATION_COST_EXCEEDED`; `BAD_REQUEST` 400 over REST; `RESOURCE_EXHAUSTED` over gRPC | `/graphql` at the shared tenant-dispatch seam; REST reads, writes, exports and counts with the request's budget; gRPC reads, streams and mutations when the embedder lends the tenant registry (see [gRPC](#grpc)); a dispatched function's `fraiseql_query`, under the `SystemJob` actor class; the reads a `before:mutation` hook makes, with the request whose write it gates; the reads a function-backed query's function makes, with the request that ran it |
| Per-tenant rolling minute window | tenant-quota admin API `cost_budget_per_minute`, defaulted by `[security.cost_budget] per_tenant_per_minute_default` | `COST_BUDGET_EXHAUSTED` (429 + `Retry-After`, over REST too); `RESOURCE_EXHAUSTED` + `retry-after-ms` over gRPC | the same paths as the per-tenant per-request budget |

A dispatched function's query that one of these budgets refuses fails inside the function.
When the run fails with a minute window's refusal, a durable dispatch retries it once the
window's wait has passed, within the function's retry policy and the dispatch ledger's
lease; a `re_runnable` function still makes one attempt. A per-request refusal is not
retried. See [Functions](../architecture/functions.md#durable-after-mutation-dispatch).

A `before:mutation` hook's reads, and a function-backed query's, are charged to the
request that ran the hook or the function, on every transport that can: the tenant's
per-request budget bounds the document the request was admitted for and those reads
together. A hook that lets a refused read fail it refuses the write with that refusal, and
a function that does fails the field with it: 429 with `Retry-After` for a spent window;
for a ceiling, the operation's cost refusal, which is not retried (`OPERATION_COST_EXCEEDED`
in `errors` on `/graphql`, 400 over REST).

It is a ceiling on **one request**, not on one read. A GraphQL document states
its whole shape and is scored whole. A REST `?select=` embed is scored whole too:
its embedded levels are composed into the parent's SQL statement (one correlated
`LATERAL` subquery per level, each with its own page), and the statement is
scored as the tree it is — every level's fields multiplied by every page above
it — before it is sent. An embedded `rel.count` is part of that statement and
adds one per parent row.

The score is a **bound**: each level is charged its full page, whatever rows
exist. An embedded level's page is `?rel.limit=` when the client names one
(`?orders.items.limit=` for a nested level; refused above `[rest] max_page_size`),
and `[rest] default_embed_page_size` (50) otherwise.
`users?select=id,orders(id,total)` with the default parent page of 100 is charged
`1 + 100 × (1 + 1 + 2 × 50)` = 10 201 on a table of two users. Pass `?limit=` and
`?orders.limit=` to be charged for the pages you read.

### REST writes, exports and counts

A REST request that is not a plain read is scored before the database is asked, in the
same units, and charged to the same budgets: `per_request_max` first, then the tenant's
per-request budget and minute window when the request names a tenant with one. A
refused write writes nothing; an export refused before its first row sends no byte. A
long export is charged again per batch as it is delivered (see
[Long deliveries](#long-deliveries)).

| Request | Score |
|---------|-------|
| `POST`, `PUT`, `PATCH`, `DELETE` of one row | As the GraphQL mutation selecting every field the write returns: its `[cost_weights]` weight when it has one, else `1 +` the scalars it returns. `createOrder { id total }` is 3. |
| Bulk insert of N items | N × the write's score |
| Bulk update or delete by filter | The write's score × the rows it may touch: `[rest] max_bulk_affected`, or a lower `Prefer: max-affected` |
| NDJSON, CSV or XLSX export | As the read of its rows over a page of its total (`?limit=` or `?first=`): `1 + fields × page`, the page clamped to 100 |
| Export with no total | At the page ceiling: `1 + fields × 100` |
| `Prefer: count=exact` | 1, beside the read it counts |

**An export with no total is a deliberate difference.** A read with no page argument
scores the default page it returns: REST's `?limit=` default, and for a GraphQL list
`max_page_size` (clamped to 100, as a written page is). A field that reads one object
scores ×1. An export is not held to `max_page_size` and reads the whole table, so it
scores the ceiling. A tool that reads no schema (`fraiseql cost`, `fraiseql explain`,
`fraiseql validate-documents` without `--schema`) cannot tell a list from one object, and
scores a field written without a page as ×1.
Which fields read a list is the schema of the executor the request runs on: a tenant's
own, or the default as the last hot reload left it. The tenant is resolved first, so a
request refused both for its tenant and for its document gets the tenant refusal.

**`per_request_max` now applies to these requests without tenancy too.** A deployment
that sets it refuses a REST write, bulk write or export whose score exceeds it, with 400.
An export with no total of a type with 20 scalars scores 2001, over a ceiling of 1000:
pass `?limit=` or raise the ceiling.

### gRPC

A gRPC call is charged before the database is asked: a unary read and a server stream
as the read they make, and a mutation as a REST write of one row. A server stream longer
than one `stream_batch_size` batch is charged again per batch as it is delivered (see
[Long deliveries](#long-deliveries)). `per_request_max` applies to every call. A refused
mutation writes nothing; a stream refused before its first message sends no row.

The tenant budgets apply when the embedder lends a tenant registry with
`GrpcServiceBuilder::cost_budgets(..)`, holding the tenants it charges and their own
budgets. The tenant charged is the `tenant_id` claim of the call's authenticated
principal; a call with no claim, anonymous or not, is held to `per_request_max` alone, and
a tenant named in request metadata (`x-tenant-id`) is never charged. A schema that sets
`per_tenant_per_minute_default` refuses to build a service without the registry. The
registry is one the embedder builds for the service: the gRPC service is not built for a
deployment that runs the tenancy runtime (see
[gRPC](../architecture/grpc.md#mounting-it-as-an-embedder)), so the registry a server's
`[tenancy.runtime]` dispatches tenants through refuses it.

### Long deliveries

A read delivered in batches is charged before each batch after the first is delivered,
to the same budgets as its admission: the tenant's minute window, and one per-request
total, so `per_request_max` and the tenant's per-request budget bound the delivery
whole, admission and every batch. The first batch is covered by admission. Each later
batch is charged as the read of a page of the batch size, `1 + fields × batch`, counted
in delivered rows; a final partial batch is charged in full.

| Delivery | Batch size | A refused batch |
|----------|------------|-----------------|
| GraphQL `@stream` (SSE or `multipart/mixed`) | `graphql_incremental_batch_size` | An `errors` payload with the refusal's `code` and, for a window, `retry_after_secs` in `extensions`; resumable from the first row not delivered |
| REST NDJSON export | `[rest] ndjson_batch_size` | The terminal line `{"error", "code", "retry_after"}`, `retry_after` only for a window |
| REST CSV export | `[rest] ndjson_batch_size` | The `# error:` line, its text naming the wait |
| REST XLSX export | `[rest] ndjson_batch_size` | The refusal's own status: 429 with `Retry-After`, or 400; no workbook |
| gRPC server stream | `stream_batch_size` | `RESOURCE_EXHAUSTED`, with `retry-after-ms` for a window |

XLSX refuses before any byte is sent; the streaming formats end with a terminal record.
Rows already sent stay delivered. A `@defer` delivery and a nested `@stream` are
answered by one execution and charged once, at admission; an Arrow Flight GraphQL
ticket is executed whole before it streams, and charged once too.

Declared `[validation]` depth/complexity limits likewise bind **inside the
executor** (derived at construction), so a bound declared in the compiled
schema holds on every transport, not only at the HTTP stage. Transports that
never execute client-authored documents are bounded structurally: MCP builds
its documents from the schema (constant cost per tool, which a tenant's budgets are
charged), subscriptions honor only the root field name,
and the Flight service refuses ad-hoc GraphQL outright (no executor attached).

Observability: every `/graphql` request logs its estimated cost with tenant
and operation on the `fraiseql::cost_audit` tracing target, and the running
sum is exported as `fraiseql_graphql_queries_cost_total` — size budgets from
observed traffic before enforcing them. Registered persisted documents can be
costed ahead of deployment with
`fraiseql validate-documents manifest.json --max-cost N [--schema schema.compiled.json]`.

---

## Not Implemented

| Attack | Status | Notes |
|--------|--------|-------|
| **Per-field cost weights** | ⚠️ Partial (#379) | Cost budgets, root-operation `@cost` weights, per-tenant windows and the schema-wide ceiling are enforced (see above). Fine-grained *per-field* cost scoring is not present — non-weighted roots score the type-agnostic complexity count. |
| **Introspection disable** | ❓ Unverified | No `disable_introspection` flag found in `validation.rs`. Check `routes/graphql/handler.rs`. |
| **Batch query amplification** | ❓ Unverified | HTTP batching (array of operations) not confirmed present or absent. |
| **Field count explosion** | ❌ Not implemented | No `max_fields_per_query` limit. |

---

## Configuration

```toml
# fraiseql.toml
[validation]
# Max query nesting depth (default: 11)
max_query_depth = 11
# Max query complexity score (default: 100000). A list read without a page argument
# scores as its default page: a two-level read without pages is admitted, a
# three-level one asks for a page at some level.
max_query_complexity = 100000
# Max rows a top-level first/last/limit may request (default: 1000). #421
# Overridable at runtime with FRAISEQL_MAX_PAGE_SIZE (a positive integer).
max_page_size = 1000
# Deepest offset a client may page to (default: none). #1306
# Overridable at runtime with FRAISEQL_MAX_OFFSET (a positive integer).
# max_offset = 10000
# Most bytes one read may deliver (default: none). Charged on the rows that come back,
# inside the executor, so it binds on every transport that returns rows. Refused as
# 413 PAYLOAD_TOO_LARGE (GraphQL, SSE, MCP, async operations, REST) and
# RESOURCE_EXHAUSTED (gRPC, both arms). #1351, #1543
# The server's runtime config may override it under its own [validation]; that value
# holds across a hot reload (SIGUSR1) and binds every registered tenant. #1534
# max_response_bytes = 10485760

[security.cost_budget]
# Hard per-operation cost ceiling, enforced inside the executor for every
# transport (#379). Omit for no ceiling.
per_request_max = 10000
# Default rolling per-minute budget for registered tenants without their own
# cost_budget_per_minute. Omit for no default.
per_tenant_per_minute_default = 100000
# Per-operation @cost weights are declared under [cost_weights];
# per-tenant cost budgets are configured via the tenant-quota admin API
# (cost_budget, cost_budget_per_minute). (#379)
```

---

## Recommended Gaps to Address

1. **Introspection control** — add `allow_introspection: bool` flag to `RequestValidator`
2. **Per-field cost scoring** — extend the type-agnostic complexity score with per-field weights (per-tenant `cost_budget` and root-operation `@cost` weights already shipped in #379)
3. **Field count limit** — add `max_fields_per_selection_set: usize` to `RequestValidator`
