# AuthoringIR Format Reference

This document is a **practical guide for code generator authors** building tools
that emit `schema.json` (the AuthoringIR format). For the complete field
reference, see [architecture/intermediate-schema.md](architecture/intermediate-schema.md).

## Overview

The AuthoringIR is a JSON file (`schema.json`) that describes your GraphQL API.
Language SDKs (Python, TypeScript, Go, etc.) emit this file from decorator-based
definitions. The FraiseQL compiler reads it and produces `schema.compiled.json`
for the runtime server.

```text
Your code  →  SDK  →  schema.json  →  fraiseql-cli compile  →  schema.compiled.json
```

---

## Type Format Rules

### Supported type names

| Type name    | GraphQL type   | Notes                          |
|--------------|----------------|--------------------------------|
| `"String"`   | `String`       |                                |
| `"Int"`      | `Int`          | 32-bit signed integer          |
| `"BigInt"`   | `BigInt`       | 64-bit signed integer, served as a string of its digits (`"9007199254740993"`); an argument value may be that string or an integer |
| `"Float"`    | `Float`        | Double precision               |
| `"Boolean"`  | `Boolean`      |                                |
| `"ID"`       | `ID`           | An argument value may be a string or an integer |
| `"DateTime"` | `DateTime`     | An instant: `T`, then `Z` or `±HH:MM`, required ([formats](features/temporal-values.md)) |
| `"LocalDateTime"` | `LocalDateTime` | A date and time of day in no zone: `T`, no offset (a `timestamp` column) |
| `"Date"`     | `Date`         | `YYYY-MM-DD`                   |
| `"Time"`     | `Time`         | `HH:MM:SS`, optional fraction, no offset |
| `"Json"`     | `JSON`         |                                |
| `"UUID"`     | `UUID`         |                                |
| `"Decimal"`  | `Decimal`      | Arbitrary-precision numeric    |
| `"Vector"`   | `[Float!]!`    | pgvector embedding — requires `vector_config` |
| `"BitVector"`| `String`       | pgvector binary vector — requires `vector_config` |
| `"HalfVector"` | `[Float!]!`  | pgvector `halfvec` — requires `vector_config` |
| `"SparseVector"` | `String`   | pgvector `sparsevec` — requires `vector_config` |

Any other type name is resolved against what the schema declares, in this order:
a declared object type, enum, interface or union keeps its kind; a declared custom
scalar, or one of the engine's built-in rich scalars (`Email`, `Hostname`, …), is a
scalar. A name declared nowhere (a typo such as `"Strng"`) is a compile error naming
the field (`crates/fraiseql-cli/src/schema/converter/mod.rs`,
`schema/validator/schema_validator.rs`, #923, #1530).

### Vector fields (#386)

A `"Vector"` field **must** carry a `vector_config` object (and `vector_config`
on any other type is a compile error):

```json
{
  "name": "embedding",
  "type": "Vector",
  "nullable": false,
  "vector_config": {
    "dimensions": 1536,
    "index_type": "hnsw",
    "distance_metric": "cosine"
  }
}
```

`dimensions` is required (≥ 1); `index_type` (`"hnsw"` | `"ivf_flat"` | `"none"`,
default `"hnsw"`) and `distance_metric` (`"cosine"` | `"l2"` | `"inner_product"`,
default `"cosine"`) drive the emitted index DDL and the default metric of the
`nearest` query argument. The backing view must expose the vector as a native
`vector(N)` column named after the field (snake_case) — the JSONB `data` payload
does not carry embeddings.

### Distance fields (#959)

A `Float` field may declare `vector_distance`, naming the vector field whose
search distance it carries:

```json
{ "name": "similarity", "type": "Float", "nullable": false,
  "vector_distance": "embedding" }
```

It is projected from the `nearest` search's own distance expression, and is
refused on a query that did not run that search. See
[vector search](operations/vector-search.md).

### Scoped embeddings (#1737)

A field whose type is a **scoped type** (one whose own relation-reading query carries
`inject_params`), in the document of a type the server reads directly, must declare
`scoped_like_parent`:

```json
{ "name": "lines", "type": "[OrderLine]", "nullable": false,
  "scoped_like_parent": true }
```

Without the key the schema is refused. With it, every relation-reading query that returns
the holding type must carry each of the embedded type's `inject_params` columns from the
same source. The key is refused on a field that embeds no scoped type, and on an input
field. See [Embedding a scoped type](authoring.md#embedding-a-scoped-type). Python
(`fraiseql.field(scoped_like_parent=True)`), TypeScript (`scopedLikeParent: true`) and a
TOML schema (`scoped_like_parent = true`) author it; in the other SDKs it is a declared
conformance gap.

### Binary vector fields (#959)

A `"BitVector"` field carries the same `vector_config`, where `dimensions`
counts **bits** and `distance_metric` is `"hamming"` or `"jaccard"` — the two
metrics pgvector defines over `bit` values:

```json
{
  "name": "fingerprint",
  "type": "BitVector",
  "nullable": false,
  "vector_config": {
    "dimensions": 768,
    "index_type": "hnsw",
    "distance_metric": "hamming"
  }
}
```

A metric of the wrong kind for the field type is a compile error in both
directions, as is `"ivf_flat"` with `"jaccard"` (pgvector ships
`bit_jaccard_ops` for `hnsw` only). The backing view exposes the field as a
native `bit(N)` column; in GraphQL it is a `String` of `0`/`1` characters. See
[vector search](operations/vector-search.md).

### Half-precision and sparse vector fields (#959)

`HalfVector` and `SparseVector` carry the same `vector_config` and the same
float metrics as `Vector`; what differs is the column behind them and, for
sparse vectors, how a value is written:

```json
{ "name": "compact", "type": "HalfVector", "nullable": true,
  "vector_config": { "dimensions": 1536, "index_type": "hnsw", "distance_metric": "l2" } },
{ "name": "terms", "type": "SparseVector", "nullable": true,
  "vector_config": { "dimensions": 30000, "index_type": "none", "distance_metric": "cosine" } }
```

`HalfVector` is a `halfvec(N)` column with the same `[Float!]!` GraphQL surface
as `Vector`. `SparseVector` is a `sparsevec(N)` column and a GraphQL `String`,
in pgvector's own `{1:0.5,7:0.25}/1000` text form — index/value pairs and the
dimension count. `index_type = "ivf_flat"` on a sparse vector is a compile
error: pgvector ships no `sparsevec_*` operator class for it. See
[vector search](operations/vector-search.md).

### SDK support

All eleven official SDKs author `vector_config` and `vector_distance`, and the
cross-SDK conformance suite's `vector_fields` construct holds them to it. Each
SDK writes `index_type` and `distance_metric` into the emitted document even
when the author leaves them at their default, so the IR states which index and
which metric the column will get. Which *combinations* pgvector defines is the
compiler's to know, not an SDK's.

### Nullability is separate from the type

Nullability is **always** controlled by the `nullable` field, **not** by
appending `!` to the type name:

```json
{
  "name": "id",
  "type": "ID",
  "nullable": false
}
```

**Do not use `"ID!"`**. The compiler accepts it and strips the trailing `!` without a
warning; the field's nullability still comes from `nullable` alone. The canonical format
omits the marker.

A list field or argument is written as an SDL list string: `"[String!]"` is a list
whose items are never `null`, `"[String]"` one whose items may be. Lists nest
(`"[[Int!]]"`). The outermost `!`, if present, is stripped as above (#434, #1586).

### Common mistakes

| Wrong                          | Correct                       | Why                                  |
|-------------------------------|-------------------------------|--------------------------------------|
| `"type": "ID!"`               | `"type": "ID"`                | `!` is redundant; use `nullable`     |
| `"type": "String!"`           | `"type": "String"`            | Same                                 |
| `"type": "[String!]!"`        | `"type": "[String!]"` + `"nullable": false` | The list wrapper belongs in the type string; the outer `!` is redundant |
| `"field_type": "String"`      | `"type": "String"`            | JSON key is `"type"`, not `"field_type"` |
| `"arg_type": "Int"`           | `"type": "Int"`               | JSON key is `"type"`, not `"arg_type"` |
| `"default_value": 42`         | `"default": 42`               | JSON key is `"default"`, not `"default_value"` |

### Rich scalars

The engine knows these rich scalars by name (`RICH_SCALARS` in
`fraiseql-core/src/schema/scalar_types.rs`), matched exactly as written:

`Email`, `PhoneNumber`, `URL`, `DomainName`, `Hostname`, `PostalCode`, `Latitude`, `Longitude`, `Coordinates`, `Timezone`, `LocaleCode`, `LanguageCode`, `CountryCode`, `IBAN`, `CUSIP`, `ISIN`, `SEDOL`, `LEI`, `MIC`, `CurrencyCode`, `Money`, `ExchangeCode`, `ExchangeRate`, `StockSymbol`, `Slug`, `SemanticVersion`, `HashSHA256`, `APIKey`, `LicensePlate`, `VIN`, `TrackingNumber`, `ContainerNumber`, `IPAddress`, `IPv4`, `IPv6`, `MACAddress`, `CIDR`, `Port`, `AirportCode`, `PortCode`, `FlightNumber`, `Markdown`, `HTML`, `MimeType`, `Color`, `Image`, `File`, `LTree`, `DateRange`, `Duration`, `Percentage`.

A field typed with one of them compiles as that scalar, is reported `SCALAR` by
introspection and is served as its value, with no declaration (#1530). A type the schema
declares under one of these names (an object type called `Money`, say) keeps its own
meaning: the declaration wins.

A field type that is none of these, not a built-in scalar and not declared (as a type,
enum, interface, union or `custom_scalars` entry) **fails the compile**, naming the field
and the type, with the declared names closest to it (`did you mean: User?`). The compile
reports every such error in one run, not only the first, so three typos take one cycle. A
server also refuses, at load, an artifact whose field names an object, interface or union
that is not declared.

Rich scalars do **not** carry type-specific filter operators: the
`<RichType>WhereInput` surface was removed in v2.15 because the runtime WHERE
parser never served it (#869) — filtering uses the standard operator set.

---

## Key JSON Serialization Rules

Several fields use `#[serde(rename = ...)]` — the **JSON key differs from the
Rust field name**:

| Rust field                    | JSON key   | Context                        |
|-------------------------------|------------|--------------------------------|
| `field_type`                  | `"type"`   | `IntermediateField`, `IntermediateInputField` |
| `arg_type`                    | `"type"`   | `IntermediateArgument`         |
| `type_condition`              | `"on"`     | `IntermediateFragment`         |
| `where_clause`                | `"where"`  | `IntermediateAutoParams`       |

---

## Minimal Valid `schema.json`

The smallest schema that compiles successfully:

```json
{
  "version": "2.0.0",
  "types": [
    {
      "name": "User",
      "fields": [
        { "name": "id",    "type": "ID",     "nullable": false },
        { "name": "email", "type": "String",  "nullable": false }
      ]
    }
  ],
  "queries": [
    {
      "name": "users",
      "return_type": "User",
      "returns_list": true,
      "sql_source": "v_users"
    }
  ]
}
```

## Query with Arguments

```json
{
  "name": "user",
  "return_type": "User",
  "returns_list": false,
  "nullable": true,
  "sql_source": "v_users",
  "arguments": [
    {
      "name": "id",
      "type": "ID",
      "nullable": false
    }
  ]
}
```

## List Query with a Total Count

A bare `[T]` list has nowhere to hang a total, so an offset-paginated client cannot compute
a page count. `"count": true` emits a sibling query — `<name>Count(where): Int!` — that
answers it (#938):

```json
{
  "name": "users",
  "return_type": "User",
  "returns_list": true,
  "sql_source": "v_users",
  "count": true
}
```

compiles to both `users(where, orderBy, limit, offset): [User!]!` and
`usersCount(where): Int!`.

The count reflects the **whole filtered set**, independent of `limit`/`offset` — that is
the point of it — so the sibling takes `where` and no pagination arguments. It is otherwise
derived from the list definition, inheriting the same `sql_source`, `inject`,
`requires_role` and declared arguments: a count answers "how many rows match?" without
returning a row, so one that dropped the tenant filter would disclose another tenant's row
total while appearing to leak nothing.

Opt-in per query, because the extra `SELECT COUNT(*)` scans the full filtered set and is
wasted on any list not rendered with page numbers. Refused at compile time when
`returns_list` is false, when `sql_source` is absent, and when `relay` is true — a Relay
connection already exposes `totalCount` over the same rows.

## Query Read From a Function

Some reads are computed per request, not stored: the lines a pricing rule produces for one
asset, or the check of an identifier the client typed. `"sql_source_kind": "function"` says the
query's `sql_source` names a `STABLE` set-returning function, called with the query's arguments,
rather than a view (#1690):

```json
{
  "name": "lineItems",
  "return_type": "LineItem",
  "returns_list": true,
  "sql_source": "billing.fn_line_items",
  "sql_source_kind": "function",
  "arguments": [{"name": "assetId", "type": "ID", "nullable": false}],
  "inject_params": {"tenant_id": "jwt:tenant_id"}
}
```

```sql
CREATE FUNCTION billing.fn_line_items(p_asset_id uuid, p_tenant_id text)
RETURNS TABLE(data jsonb) LANGUAGE sql STABLE AS $$ … $$;
```

The server reads it as `SELECT data FROM billing.fn_line_items($1, $2)`, binding by position:
the declared arguments in order, auto-params (`where`, `orderBy`, `limit`, `offset`, …) left out,
then one parameter per `inject_params` entry in order. An argument the request omits is bound
as its default, else `NULL`. The function's rows are then read like a view's: `where`,
`orderBy`, `limit` and `offset` apply to them, the type's row policy applies, and the result is
cached when the query declares `cache_ttl_seconds`, keyed by the bound arguments. A function
root is not cached without a TTL, because nothing evicts it: no write names the rows a call
computes. List `additional_views` to evict it when a view it reads changes.

An `inject_params` entry is a parameter of the call here, not a `WHERE` condition, so a
tenant-bound function must filter on it itself. An anonymous read of a query with inject params
is refused, as for a view.

The compiler derives no page order for a function root: the entity identity it falls back to
(`pk_<type>`, else `id`) is a column a function returning `data` has not got. A page without
`orderBy` comes in the order the function returns rows. Declare `pagination_order` to name a
unique column the function returns; `[query_defaults] pagination_order = "refuse"` requires it.

`"count": true` emits a `<name>Count` sibling that counts the rows of the same call, bound to
the same arguments and inject params, after the same `where` and row policy:
`SELECT count(*) FROM billing.fn_line_items($1, $2) WHERE …`.

Refused at compile time beside `relay`, `rest_stream` and a `rest` block, and when `sql_source`
is absent. Each of those reads the relation's rows with a statement of its own, and a function
root's rows exist only as the result of one call. The server refuses a Relay connection, a
streamed export and a composed or row-shaped read of one, and the node lookup never picks a
function root as "the query that reads" a type. `compile --database` and `validate --against-db` check the function against the
catalog ([database contract](guides/database-contract-validation.md#the-function-a-query-reads-1690)).

### A Parameter Filled From `where`

A read computed over a range needs the range itself: to recompute the periods the range cuts,
and to bound its scan by an indexed column. An argument declared with `"from_where":
"<field>.<op>"` is a parameter of the function filled from that operand of the request's
`where` (#1744). `field` is a top-level scalar or enum field of the return type, and `op` is one
of `eq`, `gt`, `gte`, `lt` and `lte`:

```json
{
  "name": "events",
  "return_type": "Event",
  "returns_list": true,
  "sql_source": "fn_events",
  "sql_source_kind": "function",
  "arguments": [
    {"name": "grain", "type": "Grain", "nullable": true},
    {"name": "dateFrom", "type": "Date", "nullable": true, "from_where": "date.gte"},
    {"name": "dateTo", "type": "Date", "nullable": true, "from_where": "date.lte"}
  ],
  "auto_params": {"where": true, "order_by": true, "limit": true, "offset": true},
  "inject_params": {"tenant_id": "jwt:tenant_id"}
}
```

```sql
CREATE FUNCTION fn_events(p_grain text, p_date_from date, p_date_to date, p_tenant_id uuid)
RETURNS TABLE(data jsonb) LANGUAGE sql STABLE AS $$ … $$;
```

- **It is not a GraphQL argument.** `events` takes `grain`, `where`, `orderBy`, `limit` and
  `offset`. A client sets the window only through `where: { date: { gte: …, lte: … } }`, and
  introspection, the SDL, generated clients and MCP tools do not show `dateFrom` or `dateTo`.
- **It is bound at its place** among the arguments, like an argument: here `$2` and `$3`. It
  binds the operand's value, else its default, else `NULL`. A non-nullable one with no default
  refuses a request without the operand.
- **The `where` still filters the rows the function returns.** Every row a client receives
  matches its filter. So a function that recomputes a period cut by the window dates that row
  inside the window: a month read from 15 January dates its January row `2026-01-15`, not
  `2026-01-01`, which `date >= 2026-01-15` would drop.
- **The operand is read at the top level of `where`, once.** A request that also gives it
  inside `_and`, `_or` or `_not` is refused, since there it does not name one value for the
  function to read. Other operands may appear anywhere.
- A function that filters its partition key or an indexed column on the parameters lets
  PostgreSQL read only the partitions in the window, which the `where` on the returned
  documents cannot do.

Refused at compile time: on a query that reads a relation (its `where` already reaches the
relation's columns), on a query without `where`, on a field the return type has not got, on a
parameter of another type than its field, on two parameters reading one operand, on an
auto-param, and on a mutation's argument. A `<name>Count` sibling binds the same parameters.

## Mutation with Cache Invalidation

```json
{
  "name": "createUser",
  "return_type": "User",
  "operation": "create",
  "sql_source": "fn_create_user",
  "arguments": [
    { "name": "email", "type": "String", "nullable": false },
    { "name": "name",  "type": "String", "nullable": true  }
  ],
  "invalidates_views": ["v_users"]
}
```

## Enum Type

```json
{
  "name": "OrderStatus",
  "values": [
    { "name": "PENDING" },
    { "name": "SHIPPED", "description": "Package dispatched" },
    { "name": "CANCELLED", "deprecated": { "reason": "Use REFUNDED" } }
  ]
}
```

## Subscription policy (#1657)

A type may scope its subscription deliveries to the rows a subscriber owns. The key is
threaded verbatim onto `TypeDefinition.subscription_policy`:

```json
{
  "name": "Order",
  "sql_source": "v_order",
  "fields": [{ "name": "fkUser", "type": "ID", "nullable": false }],
  "subscription_policy": {
    "owner_path": "$.fk_user",
    "identity_field": "user_id",
    "bypass_roles": ["admin"]
  }
}
```

`owner_path` is a single-level `$.<key>` naming the key the stored row carries: the
field's snake_case spelling under the `camelCase` convention, as for `foreign_key` below.
The compiler refuses a path that names no field of the type, or a nested one.
`bypass_roles` is optional.

## Relationships (#1266)

A type may declare relationships the REST transport embeds — `?select=orders(id,total)`,
`?select=orders.count`, `?orders.status=paid`. They are also advertised per type in the
served OpenAPI document and emitted by the client generator as `relationships.{ts,rs,go,py}`.

```json
{
  "name": "User",
  "sql_source": "v_user",
  "fields": [{ "name": "id", "type": "ID", "nullable": false }],
  "relationships": [
    {
      "name": "orders",
      "target_type": "Order",
      "cardinality": "OneToMany",
      "foreign_key": "fk_user",
      "referenced_key": "id"
    }
  ]
}
```

`foreign_key` and `referenced_key` are SQL **column** names, not the declared field names.
Under the default `camelCase` naming convention the column `fk_user` is published as the
field `fkUser`, and the compiler resolves one to the other — so a generator that emits the
declared name here produces a schema no embed can follow.

Which side each key is read from swaps with the cardinality:

| `cardinality` | read off the **declaring** type's row | filtered on the **target** row |
|---|---|---|
| `OneToMany` | `referenced_key` | `foreign_key` |
| `ManyToOne` | `foreign_key` | `referenced_key` |
| `OneToOne` | `foreign_key` | `referenced_key` |

`fraiseql compile` **refuses** a relationship no embed could follow, rather than emitting
one that resolves to `[]` or `null` under a 200: an undeclared `target_type`, a join column
naming no field of the side it is read from, a `target_type` returned by no **list** query,
an empty key, or one name declared twice on a type. The compiled schema is checked again at
load, so a hand-edited artifact cannot carry one either.

## Periods

A type may declare a period: the fields its start date, end date and time zone are read
from. The compiler adds three `Boolean!` fields, `isCurrent`, `isPast` and `isFuture`
(renamed with `flags`), and the server computes them when a row is read, with today the
date of the read's `now()` in the row's zone, inclusive at both ends:

```json
{
  "name": "Booking",
  "sql_source": "v_booking",
  "fields": [
    { "name": "id", "type": "ID", "nullable": false },
    { "name": "startDate", "type": "Date", "nullable": false },
    { "name": "endDate", "type": "Date", "nullable": true },
    { "name": "timeZone", "type": "String", "nullable": true },
    { "name": "cancelled", "type": "Boolean", "nullable": true }
  ],
  "periods": [
    {
      "name": "stay",
      "start": "startDate",
      "end": "endDate",
      "zone": "timeZone",
      "exclude_when": "cancelled",
      "flags": { "current": "isActive" }
    }
  ]
}
```

Each key names a field of the type, as declared: `start` and `end` a `Date`, `zone` a
`String`, `exclude_when` a `Boolean`. Only `name` and `start` are required; without an
`end` the period never ends. `exclude_when` affects the current flag only. A row with no
zone is read in the project's default zone, which `fraiseql.toml` declares:

```toml
# fraiseql.toml
[periods]
default_zone = "Europe/Paris"
```

`fraiseql compile` refuses a period in a project without one, a zone the time-zone
database does not know, a flag named like a field of the type or like another period's
flag, and two periods of one name.

Every read computes the flags by these rules. A read the server projects in SQL computes
them there, from `now()`. A read that takes each document whole (a relay connection, a
REST read or export, a mutation's entity, a subscription event, a function's answer)
computes them in the server, against the database's `now()`, read once for that read. The
database converts a zone with its own time-zone database and the server with the one it
ships, so the two agree while both are current; a zone either does not know is a read
error naming the period and its zone key.

A read with period flags is never cached. The row cache skips it, its responses are sent
`Cache-Control: no-store`, and `fraiseql compile` refuses `cache_ttl_seconds` on a query
whose documents carry a flag, at any depth.

A `where` compares a flag as computed, by the same rules and against the same `now()`,
at the root, under `_and`, `_or` and `_not`, and through an embedded object, whose own
keys the flag is computed from. No index serves that comparison: today is each row's own
date, and a stored date's cast to `date` is not immutable, so PostgreSQL indexes neither
the flag nor the cast. A filter on a flag reads every row of its source, and
`fraiseql compile` says so for each period, naming the stored dates, whose own filters an
index can serve. A flag is computed, not stored, so it is no `orderBy` key. The gRPC transport, federation `_entities` and the wire backend's `where` read
stored keys only: each refuses a read selecting or filtering on a flag, by name.

## Server-Injected Parameters

Use `inject_params` to pass server-side context (e.g. JWT claims) as SQL parameters
without exposing them as GraphQL arguments:

```json
{
  "name": "myOrders",
  "return_type": "Order",
  "returns_list": true,
  "sql_source": "v_orders",
  "inject_params": {
    "org_id": "jwt:org_id"
  }
}
```

The value may also be given in the expanded form the SDKs emit, which is what
`fraiseql compile` writes back out:

```json
"inject_params": {
  "org_id": { "source": "jwt", "claim": "org_id" }
}
```

This key is the **same name the compiled schema uses**. It was previously `inject`
here and `inject_params` there, and three SDKs copied the compiled name into their
intermediate output — where it bound to an empty map, compiling queries with no
tenant predicate and reporting success. The compiler now refuses a schema that uses
the old `inject` key rather than silently ignoring it.

## Subscription

```json
{
  "name": "onUserCreated",
  "return_type": "User",
  "topic": "user.created"
}
```

---

## Python SDK Output Format

The Python SDK decorators emit `schema.json` automatically. Here's how
decorator code maps to JSON:

```python
@fraiseql.type
class User:
    """A platform user."""
    id: int           # → { "name": "id",   "type": "Int",    "nullable": false }
    email: str        # → { "name": "email", "type": "String", "nullable": false }
    name: str | None  # → { "name": "name",  "type": "String", "nullable": true  }

@fraiseql.query(sql_source="v_users")
def users() -> list[User]:
    ...

@fraiseql.query(sql_source="v_users")
def user(id: int) -> User | None:
    ...

@fraiseql.mutation(sql_source="fn_create_user", invalidates=["v_users"])
def create_user(email: str, name: str | None = None) -> User:
    ...
```

---

## Editor Support

`schema.json` has a JSON Schema, generated from the format the compiler reads:

```text
https://raw.githubusercontent.com/fraiseql/fraiseql/v2.19.1/docs/schemas/fraiseql-authoring.schema.json
```

The URL is the schema committed at the release's tag, so a document pointing at it is
checked against the format of the compiler it was written for. It returns 404 until that
release is tagged; a build from an unreleased checkout has its schema at
`docs/schemas/fraiseql-authoring.schema.json` in that checkout.

A document names it under a top-level `$schema` string, which the compiler takes and
ignores:

```json
{
  "$schema": "https://raw.githubusercontent.com/fraiseql/fraiseql/v2.19.1/docs/schemas/fraiseql-authoring.schema.json",
  "types": []
}
```

An editor then flags what the compiler refuses: a key no object takes, a key the compiler
refuses by name (shown as deprecated, with the reason as its description), and a value of
the wrong type. A key whose setting a `fraiseql.toml` table owns says which table in its
description.

The compiler reads the document's keys against the same schema before anything else, and
refuses every key no object takes in one run, each as `E-CONFIG-UNKNOWN-KEY` at its path
(`types[0].fields[1].nulable`), with the spelling meant when one is near. Some objects still
take a key they do not read, and the schema leaves those open too: the analytics and
fragment objects, `sources`, field validation rules, and the `rest_config`, `debug_config`,
`subscriptions_config` and `hierarchies_config` blocks.

## Validation & Error Messages

The compiler validates the schema and produces clear error messages. Common errors:

| Error message | Cause | Fix |
|---------------|-------|-----|
| ``the schema document takes no `nulable` in `types[0].fields[1]`; did you mean `nullable`?`` | A key no object takes (`E-CONFIG-UNKNOWN-KEY`) | Write the key suggested, or remove it |
| `unknown type 'ID!'` | `!` in type string (before v2.2) | Remove `!`, use `"nullable": false` |
| `Query 'X' references unknown type 'Y'` | `return_type` doesn't match any `types[].name` | Check spelling, add the type definition |
| `Failed to convert type 'X'` | Invalid field in type definition | Check field types are valid |

---

## See Also

- [architecture/intermediate-schema.md](architecture/intermediate-schema.md) — complete field reference
- [architecture/overview.md](architecture/overview.md) — end-to-end architecture
