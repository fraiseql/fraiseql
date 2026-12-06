# `app.mutation_response`

Contributor reference for the typed PostgreSQL composite that every FraiseQL
mutation function emits.

Historical design record: [ADR-0013](../adr/0013-mutation-response-v2-schema.md)
(describes the original motivation for moving from string-status to typed columns).

---

## Design principles

1. **Orthogonal columns for orthogonal concerns.** Operation outcome, state
   change, error class, and error detail do not share a column.
2. **Typed classification, not string parsing.** `error_class` is a first-class
   PG enum. The Rust runtime reads it, never parses a prefix.
3. **Builder-enforced invariants.** The `succeeded × state_changed × error_class`
   truth table is checked inside `core.build_mutation_response`. Do not
   bypass the builder.
4. **Native enum classification.** `error_class` is a native PostgreSQL enum,
   so an out-of-set value is rejected by the database itself, not by
   application-level parsing.

---

## DDL

```sql
CREATE TYPE app.mutation_error_class AS ENUM (
    'validation',
    'conflict',
    'not_found',
    'unauthorized',
    'forbidden',
    'internal',
    'transaction_failed',
    'timeout',
    'rate_limited',
    'service_unavailable'
);

CREATE TYPE app.mutation_response AS (
    succeeded       BOOLEAN,                     -- terminal outcome
    state_changed   BOOLEAN,                     -- did DB state actually change
    error_class     app.mutation_error_class,    -- NULL iff succeeded
    status_detail   TEXT,                        -- human-readable subtype
    http_status     SMALLINT,                    -- 100..=599
    message         TEXT,
    entity_id       UUID,
    entity_type     TEXT,
    entity          JSONB,                       -- always populated, incl. noops
    updated_fields  TEXT[],
    cascade         JSONB,
    error_detail    JSONB,                       -- structured error payload
    metadata        JSONB                        -- observability only
);
```

PG composite types do not support `CHECK` directly. The invariant below is
enforced by the shipped builders `fraiseql.mutation_ok` / `fraiseql.mutation_err`
(installed by `fraiseql setup`):

```sql
-- Enforced in the builder, not in DDL
(succeeded AND error_class IS NULL)
OR (NOT succeeded AND error_class IS NOT NULL AND NOT state_changed)
```

For non-PG adapters the same rule lives in a `CHECK` on the table/view that
emits the row.

---

## Column-by-column semantics

| Column           | Type                        | Meaning |
|------------------|-----------------------------|---------|

| `succeeded`      | `BOOLEAN`                   | Terminal outcome. `true` = operation completed (including noop). |
| `state_changed`  | `BOOLEAN`                   | `true` iff the database actually changed. Independent of `succeeded`. |
| `error_class`    | `app.mutation_error_class`  | `NULL` iff `succeeded`. Drives cascade code 1:1. |
| `status_detail`  | `TEXT`                      | Free-text subtype (e.g. `"duplicate_email"`, `"stale_revision"`). Not parsed. |
| `http_status`    | `SMALLINT`                  | 100..=599. First-class, not derived. Validated on ingest. |
| `message`        | `TEXT`                      | Human-readable summary. Safe to show to end users. |
| `entity_id`      | `UUID`                      | Primary key of the affected entity. Present for updates/deletes. |
| `entity_type`    | `TEXT`                      | The GraphQL type the outcome is served as — on success the entity's type (e.g. `"User"`, also used by cache invalidation), on failure the declared error type (e.g. `"DuplicateEmailError"`). See *The type an outcome is served as*. |
| `entity`         | `JSONB`                     | Full entity payload. Populated even for noops (current row). |
| `updated_fields` | `TEXT[]`                    | GraphQL field names that changed. Empty on noop. |
| `cascade`        | `JSONB`                     | Cascade operations (see `graphql-cascade` spec). |
| `error_detail`   | `JSONB`                     | Structured error payload only (field, constraint, severity). |
| `metadata`       | `JSONB`                     | Observability only (trace IDs, timings, audit extras). |

`error_detail` and `metadata` are never merged. Consumers probe one or the
other. `entity` is never used as an error payload carrier.

---

## Semantics table

| `succeeded` | `state_changed` | `error_class` | meaning                                   |
|-------------|-----------------|---------------|-------------------------------------------|
| `true`      | `true`          | `NULL`        | create / update / delete applied          |
| `true`      | `false`         | `NULL`        | noop (idempotent call, state unchanged)   |
| `false`     | `false`         | non-null      | error — `error_class` drives cascade code |
| `false`     | `true`          | non-null      | **illegal** — rejected by the builder     |

Partial success is a separate pattern from "failed with state change." Per the
cascade spec, partial success is `succeeded=true + state_changed=true` with
non-critical entries in `error_detail`. A row with `succeeded=false` must not
have changed state — if it did, the mutation function has a transaction-
boundary bug that the response shape is not the right place to paper over.

### The type an outcome is served as

`entity_type` must name a type the outcome can be, derived from the mutation's return type:

* **Success**: a non-error member of the returned union, an implementor of the returned
  interface, or the returned type itself.
* **Failure**: an error (`is_error`) member of the returned union, an error implementor of
  the returned interface, or — when the mutation returns a plain object type — any error
  type the schema declares.

A stamp outside that set is a contract error, and the mutation's write is rolled back. A
`NULL` stamp is accepted where only one type is possible: `fraiseql.mutation_ok(entity)`
for a single success type, `fraiseql.mutation_err('conflict')` for a union with a single
error member (every `auto_error_union` result). Where there are several, the function must
say which one it produced:

```sql
RETURN QUERY SELECT * FROM fraiseql.mutation_err(
    'conflict', 'Email already registered', p_entity_type => 'DuplicateEmailError');
```

An unstamped failure of a mutation returning a plain object type has no member to choose
between; it is served untyped (`__typename` of the return type, plus `status`).

### A constraint the function violates

When the function raises an integrity-constraint violation (SQLSTATE class 23) instead of
returning a row, the write rolls back with its transaction. If the mutation returns a union
or interface with exactly one error member (every `auto_error_union` result), the violation
is served as that member, as an unstamped `mutation_err` would be, so a constraint does not
need a pre-check in the function to reach the typed error:

| SQLSTATE | `status` / `errorClass` | `httpStatus` | `message` |
|---|---|---|---|
| `23502` not-null, `23514` check | `validation` | 422 | `The request contains an invalid value` |
| any other `23xxx` (unique, exclusion, foreign key, …) | `conflict` | 409 | `The request conflicts with the current state of the data` |

The message is always that generic text; the server log records the database's error. The
member names the constraint in one `errors[]` entry, the shape a function's own
`mutation_err_entries` gives (#1531), so a client can act on it without the function
pre-checking:

```json
{ "__typename": "MutationError", "status": "conflict", "httpStatus": 409,
  "errors": [{ "code": 409, "identifier": "tb_user_email_live_key",
               "message": "The request conflicts with the current state of the data",
               "details": { "sqlstate": "23505" } }] }
```

`identifier` is the constraint name the error carries: a unique **index**'s name for a
partial unique index (it has no `pg_constraint` row), and for a not-null violation, which
names only its column, the not-null constraint PostgreSQL 18 catalogues for that column
(`<table>_<column>_not_null` unless named). A violation the function raises itself
(`RAISE unique_violation USING CONSTRAINT = …`) carries whatever name it gave, which nothing
checks against the catalogue. Name constraints in `snake_case` and the identifier is a translation key too.
The server key `mutation_constraint_metadata` sets how much is said:

| Value | Entry |
|---|---|
| `"identifier"` (default) | `identifier`, `code`, `message`, `details.sqlstate` |
| `"full"` | also `details.table` and `details.columns` (the constraint's key columns, from `pg_constraint` or `pg_index`; omitted for an expression index rather than guessed) |
| `"none"` | no entry (`errors` is `null`); `status`, `httpStatus` and `message` only |

Every field the client selects on the member is in the response, in the order it was
selected; one the server has no value for (`errors` under `"none"`, a declared `metadata`)
is `null` (#1618). A `status` the selection does not name is served after the selected
fields, since the generated clients read it on every error type.

Never the database's `DETAIL` and never a value, at any setting: they carry the row. A
foreign-key violation (`23503`) is `conflict` / 409 in both directions: PostgreSQL 18 names the
**referencing** table and no column whether the parent is missing or still referenced, so the
direction is not recoverable from anything structured (its localized message is the only
difference, and `lc_messages` is superuser-only).

The member must declare a field to carry the entry: the synthesized `MutationError` has
`errors` (JSON). A declared error type adds `errors` the same way. MCP serves it: a tool for a
union-returning mutation selects `__typename` and each member's fields (#1546). REST does not
reach this path (it mounts no route for a union-returning mutation), and gRPC's
`MutationResponse` carries `success`, `id` and `error` only.

A mutation with no error member, or with several, keeps the top-level
`CONSTRAINT_VIOLATION` error, since nothing says which member a violation is.

A literal stamp outside the set is caught before it ships: `fraiseql compile --database`,
`fraiseql validate --against-db` and `fraiseql doctor --against-db` read the function body
and fail on it ([database contract validation](../guides/database-contract-validation.md)).
At runtime every contract error is logged at `warn` with the mutation and its function, and
counted in `fraiseql_mutation_contract_errors_total`.

### Noop

Idempotent calls are `succeeded=true, state_changed=false, entity={row}`.
Idempotent deletes with no matching row are `succeeded=true, state_changed=false`.
Callers that only want "did anything happen" read `state_changed`; callers
that want current state read `entity`.

### Error entries: `error_detail.errors[]`

A failure that a client must explain to a person carries its reasons as a list of entries
under `error_detail.errors`. Each entry has this shape:

| Key          | Type       | Meaning |
|--------------|------------|---------|
| `code`       | `SMALLINT` | A numeric code for the reason (an HTTP-like status, or the application's own). |
| `identifier` | `TEXT`     | The key a client translates, e.g. `t('errors.' + identifier)`. Matches `^[a-z][a-z0-9_]*$`. |
| `message`    | `TEXT`     | A fallback text for when no translation exists. |
| `details`    | `JSONB`    | Optional: the values the translation interpolates (a field, a limit, an id). |

Build entries with `fraiseql.error_entry` and return them with `fraiseql.mutation_err_entries`
(both installed by `fraiseql setup`):

```sql
RETURN QUERY SELECT * FROM fraiseql.mutation_err_entries(
    'validation', 'The order cannot be placed',
    fraiseql.error_entry(422::smallint, format('%s_not_found', 'Order line'), 'No such line',
                         jsonb_build_object('line', p_line_id)),
    fraiseql.error_entry(422::smallint, 'quantityTooLow', 'Quantity too low'));
-- error_detail = {"errors": [
--   {"code": 422, "identifier": "order_line_not_found", "message": "No such line",
--    "details": {"line": "…"}},
--   {"code": 422, "identifier": "quantity_too_low", "message": "Quantity too low"}]}
```

`error_entry` normalises the identifier, so one built from a human label or a type name is
still a key: accents removed (`Événement` → `evenement`), camelCase split (`PaymentTerm` →
`payment_term`), and every run of other characters one `_` (`Order line` → `order_line`).
An identifier that normalises to nothing of that shape (empty, only punctuation, starting
with a digit) raises SQLSTATE `22023`, so the mistake surfaces in the function, not in a
client's missing translation. `fraiseql.error_identifier(text)` exposes the normalisation
alone. The helpers need a UTF8 database (for `normalize`), and no extension.

To find the failures that do not follow this shape, set the server key

```toml
# server.toml
mutation_error_shape_check = "warn"   # default "off"
```

Each failed mutation response whose `error_detail` carries no `errors` array (or an empty
one), or an entry whose `identifier` is not a key, is then logged at `warn` (with the
mutation, its function, and what is wrong) and counted in
`fraiseql_mutation_error_shape_violations_total`. The response itself is unchanged: the
check reports, it does not refuse.

---

## `mutation_error_class` enum values

| Value                 | When to use |
|-----------------------|-------------|
| `validation`          | Input failed schema / business-rule validation. |
| `conflict`            | Uniqueness, optimistic-concurrency, or state conflict. |
| `not_found`           | Target entity does not exist (or caller cannot see it). |
| `unauthorized`        | Caller is unauthenticated. |
| `forbidden`           | Caller is authenticated but lacks permission. |
| `internal`            | Unhandled server-side failure. Do not leak details. |
| `transaction_failed`  | Transaction was rolled back (serialization, deadlock, explicit). |
| `timeout`             | Operation exceeded a deadline. |
| `rate_limited`        | Caller exceeded quota. |
| `service_unavailable` | Downstream dependency unreachable. |

### Extension policy

Adding a value requires:

1. ADR amendment to ADR-0013 recording the new value and its HTTP default.
2. `ALTER TYPE app.mutation_error_class ADD VALUE '<name>'` in a migration.
3. New arm in Rust `MutationErrorClass` + `CascadeErrorCode` mapping.
4. New arm in all SDK clients that project the classification.

Removing a value is an `ALTER TYPE ... RENAME VALUE` + full migration. Treat
the enum as append-only unless a release boundary makes full migration cheap.

---

## `MutationErrorClass` → `CascadeErrorCode` mapping

1:1. No fallbacks, no HTTP-code tiebreakers.

| `MutationErrorClass`  | `CascadeErrorCode`    |
|-----------------------|-----------------------|
| `Validation`          | `VALIDATION_ERROR`    |
| `Conflict`            | `CONFLICT`            |
| `NotFound`            | `NOT_FOUND`           |
| `Unauthorized`        | `UNAUTHORIZED`        |
| `Forbidden`           | `FORBIDDEN`           |
| `Internal`            | `INTERNAL_ERROR`      |
| `TransactionFailed`   | `TRANSACTION_FAILED`  |
| `Timeout`             | `TIMEOUT`             |
| `RateLimited`         | `RATE_LIMITED`        |
| `ServiceUnavailable`  | `SERVICE_UNAVAILABLE` |

### Default `http_status` per class

When a mutation function does not supply `http_status`, the builder applies:

| `error_class`         | Default |
|-----------------------|---------|
| `validation`          | 422 |
| `conflict`            | 409 |
| `not_found`           | 404 |
| `unauthorized`        | 401 |
| `forbidden`           | 403 |
| `internal`            | 500 |
| `transaction_failed`  | 500 |
| `timeout`             | 504 |
| `rate_limited`        | 429 |
| `service_unavailable` | 503 |

Success rows default to `200` (or `201` for creates, applied by the builder
via the `operation` parameter passed in).

---

## Rust struct

An excerpt of `crates/fraiseql-core/src/runtime/mutation_result.rs`:

```rust,ignore
/// Typed `app.mutation_response` row.
///
/// Fields map 1:1 to the PostgreSQL composite columns.
pub struct MutationResponse {
    pub succeeded:      bool,
    pub state_changed:  bool,
    pub error_class:    Option<MutationErrorClass>,
    pub status_detail:  Option<String>,
    pub http_status:    Option<i16>,  // matches PG SMALLINT; validated 100..=599
    pub message:        Option<String>,
    pub entity_id:      Option<uuid::Uuid>,
    pub entity_type:    Option<String>,
    pub entity:         serde_json::Value,
    pub updated_fields: Vec<String>,
    pub cascade:        serde_json::Value,
    pub error_detail:   serde_json::Value,
    pub metadata:       serde_json::Value,
    pub result:         Option<serde_json::Value>, // only a row that declares `result`
}
```

`http_status` is validated on ingest: out-of-range values become a
`FraiseQLError::Validation` with the column name and observed value.

Extra columns in the row (e.g. from older DB functions) are silently ignored
by the `serde` deserializer.

---

## Cascade (the typed cascade surface)

A mutation opts into the graphql-cascade surface with `cascade=True`
(`@fraiseql.type(crud=True, cascade=True)` or `@fraiseql.mutation(cascade=True)`).
The compiler then rewrites the mutation to return a **payload wrapper**
`<Name>Payload { entity, cascade, updatedFields }` — cascade lives on the payload,
not on the entity, so normalized client caches never store a `cascade` key against
an entity. A non-cascade mutation is unchanged and never surfaces cascade.

> **Eligibility: every cascade entity has a global `id: ID!`** (the entity-identity
> contract, ADR-0017). Cascade entities ride the `CascadeUpdates` envelope as the
> `CascadeNode` interface (`id: ID!`, per the graphql-cascade spec), auto-implemented
> on every queryable entity so it is selectable via an inline fragment. The **Trinity
> external id `id: UUID` is canonicalized to `id: ID` at compile time** — wire-transparent,
> so the common case is cascade-eligible with no action. Only an entity whose `id` is
> a non-identity type (e.g. a serial `Int`) or absent cannot satisfy the interface:
> `fraiseql compile` then **fails fast** with one aggregated error naming each
> offending type, rather than emitting a schema the runtime would reject. Give such a
> type a UUID surrogate `id` (Trinity), or drop `cascade` from the mutations that
> return it. The identical contract applies to Relay `Node` for `relay = true` types.

The function fills the `cascade` column with the spec-nested shape (see the
graphql-cascade spec): `{ updated: [{__typename, id, operation, entity}],
deleted: [{__typename, id, deletedAt}], invalidations: [...], metadata: {...} }`.
This JSONB is the function's input to the runtime, and its `__typename` names the row's
type (`Post`, `User`): the runtime checks it against the schema (an entry with none, or
naming a type the schema does not have or a framework-internal one, fails the mutation) and
resolves each `entity` with it. A client reads it back as the entry's `typename`, the field
the graphql-cascade spec defines on both entry types:

* An `updated` entry is a GraphQL `UpdatedEntity` `{ typename, id, operation, entity }`. Its
  own `__typename` answers `"UpdatedEntity"`; `typename` answers the row's type, as does
  `entity { __typename }` (resolved through the `CascadeNode` interface). Key a normalized
  cache on `typename` and `id`.
* A `deleted` entry is a `DeletedEntity` `{ typename, id, deletedAt }`. Its own `__typename`
  answers `"DeletedEntity"`; it has no entity, so `typename` and `id` are the deleted row's
  cache key.

With `cascade_source = "pg_tviews"`, a deletion the extension reports of a TVIEW no GraphQL
type serves is left out of the cascade, as a reported update of one is.

Author it with the shipped builders (installed by `fraiseql setup`):

```sql
v_cascade := fraiseql.build_cascade(
    p_updated := jsonb_build_array(
        fraiseql.cascade_entity('Post', v_post_id, 'CREATED', 'v_post'),
        fraiseql.cascade_entity('User', v_author_id, 'UPDATED', 'v_user')
    ),
    p_deleted := jsonb_build_array(
        fraiseql.deleted_entity('Comment', v_comment_id)
    )
);
```

At runtime FraiseQL projects each cascade entity to camelCase and runs the
field-level authorizer (#423) on it, exactly like a queried entity, and enforces
the response limits (`RuntimeConfig.cascade_limits`: max affected entities → the
cascade is truncated with `metadata.truncated`, max response size → rejected).

> **Framework projections are not cascade entities (#665).** When the change-log GraphQL
> surface is exposed (`[changelog] expose = true`), FraiseQL injects two read-only
> projections — `EntityChangeLog` and `TransportCheckpoint`. They are the change-capture
> *mechanism*, not cascade-deliverable entities, so they are marked `internal` and excluded
> from cascade classification: they do **not** implement `CascadeNode` and are exempt from
> the `id: ID!` eligibility check above (`TransportCheckpoint` is keyed by `transport_name`
> and has no `id` by design, so the check would otherwise fail on a framework type the
> user never wrote). The runtime cascade path also rejects a payload entry naming an
> `internal` type, so a change-log row can never ride in a cascade. The two features
> compose freely — see [the change-log-over-GraphQL guide](../guides/changelog-graphql.md).

> **Embedded value objects are not cascade entities (#687).** A type with no independent
> identity — a `Money` amount, a `Dimensions` triple — is *embedded* under a parent entity,
> not a cache node of its own. Declare it `@fraiseql.type(embedded=True)`: it emits no
> `sql_source` and is exempt from the eligibility check above — it does **not** implement
> `CascadeNode` and is never enforced against `id: ID!`.
>
> ```python
> @fraiseql.type(embedded=True)
> class Money:
>     amount: int
>     currency: str
>
> @fraiseql.type(sql_source="v_order")
> class Order:
>     id: str
>     total: Money  # rides inside the Order payload; no id of its own
> ```
>
> This is **author-declared**, not inferred from the source. Without the marker, the SDK
> synthesizes a `v_money` source for every `@fraiseql.type`, which classifies `Money` as a
> cascade entity and fails the compile on a type that has no identity by design — the reason a
> value object under a `cascade` mutation could not compile before #687. The declaration is
> the fix, so `embedded=True` rejects an explicit `sql_source` (no backing view) and `cascade`
> (a value object cannot originate a cascade). Contrast the `internal` exemption above: that is
> set by the framework on projections it synthesizes; `embedded` is the *author's* declaration.

### Cascade from pg_tviews (#1391)

A cascade mutation can also serve the read-model rows its transaction changed, as
[pg_tviews](https://github.com/fraiseql/pg_tviews) reports them, instead of listing every
one by hand:

```python
@fraiseql.mutation(sql_source="fn_update_post", operation="update",
                   cascade=True, cascade_source="pg_tviews")
def update_post(id: ID, title: str) -> Post: ...
```

(`cascadeSource: "pg_tviews"` in TypeScript.) After the function and before the commit,
the executor calls `tviews.pg_tviews_flush_and_report(max, false, true)` on the mutation's
connection and merges the report into the function's `cascade`:

* **Authorization.** pg_tviews' row `data` is never served. Each reported row is read from
  its type's view (`sql_source`) on the mutation's own connection, so its session variables
  and row security apply, exactly as for the rows `cascade_entity` reads; then it is
  field-authorized like every cascade entity. A row that read does not return is not listed:
  its type is invalidated instead, one `INVALIDATE` / `PREFIX` hint per root query returning
  it. (Row security on the TVIEW table itself makes pg_tviews' own report leave the row out,
  type included.)
* **Engine filters.** A type whose reads the engine filters, through an RLS policy (row-mode
  tenancy, for instance) or a root query returning it that injects parameters (a `jwt:sub`
  owner filter), lists none of its derived rows, updated or deleted: the re-read applies
  only the database's visibility, so it cannot tell whether this caller may read the row.
  The type is invalidated instead, and its rows are not read at all.
* **Cost.** The reported rows of a type are read by one prepared statement
  (`WHERE id = ANY(…)`), and the reads of every type are sent together: a derived cascade
  costs the same round trips (`BEGIN`, the function, the report, the reads, `COMMIT`)
  whether pg_tviews reports one row or a hundred (#1573). The report reads no TVIEW: pg_tviews
  takes the ids from its own refresh writes.
* **Precedence.** The function's entry for a row wins over the report's.
* **Truncation.** Past `max_updated_entities` rows (the cascade ceiling, default 500),
  pg_tviews names the types it left out; each is invalidated, and none of its rows is
  listed: no partial set.
* **A function that calls the flush itself** (with `reset`, the default) owns that report:
  the executor's call then reports only later changes, so nothing is listed twice.
* **Refusals.** `cascade_source` needs `cascade = true`. `fraiseql compile --database`
  refuses it against a database without `tviews.pg_tviews_flush_and_report(integer,
  boolean, boolean)`; at run time (an artifact compiled without `--database`) such a write
  fails naming pg_tviews, and commits nothing.
* **Observed** as the histogram `fraiseql_cascade_derived_entries` on `/metrics`.

The tests run against `docker/pg-tviews` (PostgreSQL 18 with pg_tviews v0.1.0-beta.43 and the
jsonb_delta it requires, built from source, preloaded): `make test-pg-tviews`.

**What pg_tviews needs.** pg_tviews must be in `shared_preload_libraries` and installed by a
superuser; without the preload its functions fail with `55000`. It requires the jsonb_delta
extension: `CREATE EXTENSION pg_tviews CASCADE` installs both. A transaction that writes a
table a TVIEW reads, or flushes, must run at `READ COMMITTED`: at `REPEATABLE READ` or
`SERIALIZABLE` pg_tviews refuses it with `0A000`. FraiseQL opens its write transactions at
the database's default level, `READ COMMITTED` unless `default_transaction_isolation` is set
otherwise, and the webhook pipeline offers no other level (#1894).

**Upgrading pg_tviews to beta.43.** Only beta.42 updates to beta.43, and only beta.41 to
beta.42: from beta.41, take both steps in turn (install the new library, restart PostgreSQL,
then run `ALTER EXTENSION pg_tviews UPDATE;` in each database that has the extension), or drop
the extension and create the TVIEWs again from their definitions. From installing the library
until the update, every write to a table a TVIEW reads fails with `55000`, FraiseQL's
mutations included. beta.43 refuses at create (`0A000`) definitions that earlier releases
accepted and could leave stale: a join by columns no unique key of the joined table covers, a
definition reading a partition directly, and one literal key named twice in
`jsonb_build_object`; the error names the way out. The update marks a TVIEW it cannot
re-derive invalid. Its reads then fail with `55000` until `tviews.pg_tviews_reregister()`
succeeds. A TVIEW whose writes pg_tviews did not see (its triggers disabled, a data-only
restore with `--disable-triggers`) is marked the same way until `tviews.pg_tviews_refresh()`.
pg_tviews' own upgrade notes list the rest.

**Upgrading pg_tviews to beta.41.** Only beta.40 updates to beta.41: install the new library,
restart PostgreSQL, then run `ALTER EXTENSION pg_tviews UPDATE;` in each database that has the
extension. The update re-derives every TVIEW; from installing the library until the update,
every write to a table a TVIEW reads fails with `55000`, FraiseQL's mutations included. A
refresh now computes a TVIEW row with the database's and the server's settings: the session
variables FraiseQL sets for a mutation (`[session_variables]`, `fraiseql.started_at`) are not
seen by it, so the row is the same whichever writer refreshed it. A definition that reads a
custom setting by name reads the database's value, or the one its `settings` option pins.
pg_tviews is now the only writer of a TVIEW's table (`55000`), and a definition whose result
depends on row order, or on anything other than the rows it reads, is refused (`0A000`); a
data-only restore must leave the TVIEW tables' data out. pg_tviews' own upgrade notes list the
rest.

**Upgrading pg_tviews to beta.40.** Only beta.39 updates to beta.40, and only beta.38 to
beta.39: from beta.37, take each step in turn (install the new library, restart PostgreSQL,
then run `ALTER EXTENSION pg_tviews UPDATE;` in each database that has the extension), or
drop the extension and create the TVIEWs again from their definitions. From installing the
library until the update, every write to a table a TVIEW reads fails with `55000`, FraiseQL's
mutations included: pause the writers for that window. The update now completes even when it
cannot re-derive a TVIEW: it names each such TVIEW in a WARNING, leaves it marked
`needs_reregister`, and `tviews.pg_tviews_check_health()` lists it under `reregister` until
`tviews.pg_tviews_reregister('<tview>')` succeeds. Creating, replacing or re-registering a
TVIEW is refused (`42P16`, naming the table and the role) when a policy on a table it reads
applies to a role it reads that table as: its owner, the owner of a view it reads through, or
the owner of a function it declares. Let the TVIEW's owner own the tables it reads.
`tviews.pg_tviews_suspend_triggers()` and `tviews.pg_tviews_resume_triggers()` are no longer
executable by every role: `GRANT EXECUTE` on both to the role that loads data in bulk. A TVIEW
that reads a table whole (`to_jsonb(t)`, `jsonb_agg(t)`, a system column, a function it
declares) is now refreshed on every write to that table. pg_tviews' own upgrade notes list the
rest.

**Upgrading pg_tviews to beta.37.** Only beta.36 updates to beta.37: install the new library,
restart PostgreSQL, then run `ALTER EXTENSION pg_tviews UPDATE;` in each database that has
the extension. The update re-derives every TVIEW, as `tviews.pg_tviews_reregister_all()`
does, and refuses (`42501`, naming the TVIEW and the role) one whose owner, or the owner of a
view it reads through, can no longer read its sources; the extension then stays at beta.36.
A write to a table a TVIEW reads, a FraiseQL mutation included, fails with `42501` when the
TVIEW's owner can no longer read its sources. The change report now names, in
`invalidated_types`, the type of a changed row it leaves out; FraiseQL already evicts and
invalidates such a type whole. pg_tviews' own upgrade notes list the rest.

**Upgrading pg_tviews to beta.36.** Only beta.35 updates to beta.36: install the new library,
restart PostgreSQL, then run `ALTER EXTENSION pg_tviews UPDATE;` in each database that has
the extension. The update re-derives every TVIEW as its owner. It refuses, leaving the
extension at beta.35, when an owner can no longer read what its TVIEW reads, or when two TVIEWs
share a GraphQL type name: a type name now belongs to one TVIEW (`42710`). A function a TVIEW
calls with a `search_path` setting that does not end in `pg_temp` draws a WARNING; declare it
`SET search_path = <schema>, pg_temp`. Creating or replacing a TVIEW now needs `READ
COMMITTED`, like writing to its tables. A definition reading another role's TVIEW needs
`TRIGGER` on that TVIEW's table. pg_tviews' own upgrade notes list the rest.

**Upgrading pg_tviews to beta.35.** Only beta.34 updates to beta.35; an older install is
dropped and recreated. Move any writer of yours that runs at `REPEATABLE READ` or
`SERIALIZABLE` to `READ COMMITTED`, and remove the settings beta.35 dropped from
`postgresql.conf` and `ALTER … SET` (setting one now fails). Install both libraries, restart
PostgreSQL, then in each database that has the extension run `CREATE EXTENSION IF NOT EXISTS
jsonb_delta;` and `ALTER EXTENSION pg_tviews UPDATE;` (the update refuses to run without
jsonb_delta). The update swaps the triggers beta.34 created for each TVIEW for one set per
base table, `trg_tview_<role>_on_<schema>_<table>`. If an old per-TVIEW trigger comes back,
say from a dump taken before the update, every write to its table fails, FraiseQL's mutations
included, until `SELECT * FROM tviews.pg_tviews_reregister_all();`. Disabling one of the new
triggers with `ALTER TABLE … DISABLE TRIGGER` pauses every TVIEW that reads the table; to pause
refresh for a bulk load, call `tviews.pg_tviews_suspend_triggers()` in that session instead
(from beta.40, as a role granted `EXECUTE` on it and on `tviews.pg_tviews_resume_triggers()`).
Upgrade FraiseQL in the same step: beta.35 renamed the change-feed gap count
FraiseQL reads (#1896), so a FraiseQL and a pg_tviews from either side of the rename cannot
count gaps; the server logs that once and falls back on reconnects and the cache TTL
([cache](../modules/cache.md)). pg_tviews' own upgrade notes list the rest.

### Success fields (#1397)

A cascade mutation can also report facts about the operation itself, next to its entity:
`createOrder` re-attaches orphaned lines and says how many. It declares them, and the
compiler adds each to its `<Mutation>Payload`:

```python
@fraiseql.mutation(sql_source="fn_create_order", operation="insert", cascade=True,
                   success_fields={"recovered_items": int, "recovery": Recovery | None})
def create_order(total: int) -> Order: ...
```

```typescript
registerMutation("createOrder", "Order", false, false, args, undefined, {
  sqlSource: "fn_create_order", operation: "CREATE", cascade: true,
  successFields: [{ name: "recoveredItems", type: "Int", nullable: false }],
});
```

The function returns them in a 14th column, `result jsonb`, keyed by each field's snake_case
name as the engine spells it: `recoveredItems` → `recovered_items`, and a digit is a word of
its own, `step2` → `step_2` (except a registered acronym such as `s3` or `oauth2`). Only a mutation with success fields needs that column: its function declares its own
row (the 13 columns above, then `result jsonb`) and builds it with the 14-column form of each
helper (helpers 2.4.0, `fraiseql setup`). Every other function keeps the 13-column row.

```sql
CREATE FUNCTION fn_create_order(p_total int)
RETURNS TABLE(succeeded boolean, state_changed boolean, error_class text,
    status_detail text, http_status smallint, message text, entity_id uuid,
    entity_type text, entity jsonb, updated_fields text[], cascade jsonb,
    error_detail jsonb, metadata jsonb, result jsonb)
LANGUAGE plpgsql AS $$
BEGIN
    -- ...
    IF v_total < 0 THEN
        RETURN QUERY SELECT * FROM fraiseql.mutation_err_result('validation', 'negative total');
        RETURN;
    END IF;
    RETURN QUERY SELECT * FROM fraiseql.mutation_ok_result(
        jsonb_build_object('recovered_items', v_recovered),   -- result
        v_entity, v_id, 'Order', p_cascade => v_cascade);    -- mutation_ok's arguments
END $$;
```

`mutation_ok_result(p_result, …)`, `mutation_err_result(…)` and
`mutation_err_entries_result(…)` take their 13-column builder's arguments (`p_result` first
on success) and return its row with `result` appended (`NULL` on an error). Do not add
`result` to a shared `app.mutation_response` that other functions fill with the 13-column
builders: they would stop matching it.

```graphql
mutation { createOrder(total: 9) { entity { id } recoveredItems } }
```

* Only on a `cascade` mutation (the payload carries them), only leaf types (a scalar or an
  enum), never under a name the payload already has (`entity`, `cascade`, `updatedFields`).
  Each is a compile error otherwise.
* A key `result` carries that no field declares is never served.
* A mutation with success fields whose row has no `result jsonb` is reported by
  `fraiseql compile --database` and `fraiseql doctor` as contract drift, and refused at
  runtime as the function's contract error (never served as nulls).
* A value its field's type cannot hold, or no value for a non-null field, is the function's
  contract error: the write is rolled back and counted
  (`fraiseql_mutation_contract_errors_total`), whatever the client selected. Each type is
  held to the JSON it is served as: a date, a UUID or a rich scalar (`Email`, `URL`, …) is a
  string, never an object or a list; `Json` and a custom scalar are served as returned. The
  refusal names the kind of value returned, never the value.
* Served wherever the payload is: GraphQL; REST (`POST /<payload resource>`, every leaf
  field); MCP. gRPC answers a mutation with `success` / `id` / `error` and serves no payload
  field.

### Row-visibility boundary (RLS)

FraiseQL enforces **field-level** authorization on every cascade entity, but it
does **not** re-check row visibility on the wire — just as it does not for a
queried entity. Row visibility comes from RLS: `cascade_entity` reads each entity
from its **RLS-protected view** (`v_*`) on the mutation function's own connection,
whose session variables are pinned (the #329 fix), so a row the caller cannot see
is not returned by the view and never rides in the cascade — symmetric with a
query. The residual risk is an author bypassing that paved path — reading a base
table (`tb_*`) directly, or using `SECURITY DEFINER` — which no runtime check can
catch. **Always assemble cascade entities from the RLS views**, never base tables.

> **The view must be `security_invoker = true`** (FraiseQL's standard view
> convention). A *default* view runs with the view owner's
> privileges and silently bypasses the caller's RLS — a cross-tenant leak the
> runtime cannot catch. `security_invoker` runs the view as the querying role, so
> the base-table policy applies. This is verified by the `cascade_rls_conformance`
> 2-tenant integration test: with a `security_invoker` view, tenant B's rows never
> ride in tenant A's cascade; with a default view, they leak.

---

## See also

[`change-log-contract.md`](./change-log-contract.md) — the Change Spine outbox
the executor writes in-transaction from this row (`entity_id` → `object_id`,
`entity` → `object_data`, `updated_fields`, `cascade`).
