# Intermediate Schema Format

The intermediate schema is the **contract between SDK authoring tools and the FraiseQL compiler**.

Language SDKs (Python, TypeScript, C#, Go, Rust) emit a `schema.json` file in this format.
`fraiseql-cli compile schema.json` reads it, validates it, and produces `schema.compiled.json`.

```text
Python/TS/C#/Go/Rust decorators
          │
          ▼
     schema.json          ← intermediate schema format (this document)
          │
          ▼
fraiseql-cli compile
          │
          ▼
schema.compiled.json      ← consumed by fraiseql-server at runtime
```

The Rust definition lives in `crates/fraiseql-cli/src/schema/intermediate/`, and
`crates/fraiseql-cli/src/schema/seam.rs` is the single list of authorable top-level
sections that every loader and the TOML merger consume.

## This document is normative, and it is enforced

`IntermediateSchema` and every struct below it carry `#[serde(deny_unknown_fields)]`. A
key this document does not list is **not** ignored — it fails the compile with a message
naming the key and listing the accepted ones. That is deliberate: for two years the
combination of `#[serde(default)]` and no `deny_unknown_fields` meant a misspelled or
renamed key bound to an empty default and `fraiseql compile` reported success, which is
the mechanism behind nine separate shipped defects.

This document was itself one of the producers. It previously documented `inject` where
the compiler reads `inject_params`, and `invalidates` where the compiler reads
`invalidates_views` — and the PHP SDK emitted exactly those two keys, so every
PHP-authored mutation compiled with no cache invalidation and no injected predicate.
Its "minimal valid example" did not compile.

**The suite that keeps this honest** is `sdks/official/conformance/`: a canonical schema
authored through each of the eleven SDKs' public APIs, compiled by the real CLI, and
compared on what survived. `reference/full.json` and `reference/minimal.json` there are
the worked examples, and they are compiled on every CI run — so an example in this
document cannot rot into one that does not compile.

---

## Versioning

The root object has a `"version"` string field (default `"2.0.0"`). A change is
**breaking** if it removes a field, renames a field, or changes a field's type.
Adding optional fields is non-breaking.

SDK authors should pin to a minor version and test against the current compiler.

---

## Root Object — `IntermediateSchema`

| Field | Type | Required | Description |
|-------|------|----------|-------------|
| `version` | `string` | no (default `"2.0.0"`) | Schema format version |
| `types` | `IntermediateType[]` | no | GraphQL object types |
| `enums` | `IntermediateEnum[]` | no | GraphQL enum types |
| `input_types` | `IntermediateInputObject[]` | no | GraphQL input object types |
| `interfaces` | `IntermediateInterface[]` | no | GraphQL interface types |
| `unions` | `IntermediateUnion[]` | no | GraphQL union types |
| `queries` | `IntermediateQuery[]` | no | GraphQL query operations |
| `mutations` | `IntermediateMutation[]` | no | GraphQL mutation operations |
| `subscriptions` | `IntermediateSubscription[]` | no | GraphQL subscription operations |
| `fragments` | `IntermediateFragment[]?` | no | Reusable field selections |
| `directives` | `IntermediateDirective[]?` | no | Custom directive definitions |
| `fact_tables` | `IntermediateFactTable[]?` | no | Analytics fact tables |
| `aggregate_queries` | — | — | Refused: a fact table alone gives the `<name>_aggregate` root field |
| `observers` | `IntermediateObserver[]?` | no | Database change event listeners |
| `custom_scalars` | `IntermediateScalar[]?` | no | Custom scalar type definitions |
| `security` | `object?` | no | Security config (from `fraiseql.toml`) |
| `observers_config` | `object?` | no | Observer backend config |
| `federation_config` | `object?` | no | Apollo Federation config |
| `subscriptions_config` | `SubscriptionsConfig?` | no | WebSocket limits/hooks |
| `validation_config` | `ValidationConfig?` | no | Query depth/complexity limits |
| `debug_config` | `DebugConfig?` | no | Debug/dev configuration |
| `mcp_config` | `McpConfig?` | no | Model Context Protocol config |
| `sources` | `SourceDefinition[]?` | no | Scheduled ingress sources (#573) |
| `functions` | `FunctionDefinition[]?` | no | Serverless function definitions (#1325) |
| `inject_defaults` | `IntermediateInjectDefaults?` | no | Project-wide default injected params |
| `naming_convention` | `string` | no | `camelCase` (default) or `snake_case` |
| `session_variables` | `SessionVariablesConfig?` | no | Per-request `set_config()` injection |
| `rest_config` | `RestConfig?` | no | REST transport config (from `[rest]`) |
| `grpc_config` | `GrpcConfig?` | no | gRPC transport config (from `[grpc]`) |
| `hierarchies_config` | `HierarchiesConfig?` | no | ltree hierarchy definitions |
| `changelog_config` | `ChangelogConfig?` | no | Change-log GraphQL exposure |
| `query_defaults` | `IntermediateQueryDefaults?` | no | Global auto-param defaults |
| `periods` | `{default_zone: string}?` | no | The zone a period's row with none is read in (from `[periods]`); a copy that differs from the project config's is refused |

---

## Core Types

### `IntermediateType`

A GraphQL object type (e.g. `User`, `Post`).

| Field | Type | Required | Description |
|-------|------|----------|-------------|
| `name` | `string` | yes | Type name, e.g. `"User"` |
| `fields` | `IntermediateField[]` | yes | Fields on this type |
| `description` | `string?` | no | From docstring |
| `implements` | `string[]` | no | Interface names this type implements |
| `requires_role` | `string?` | no | Role required to run the operations that return this type; GraphQL introspection lists the type only to a caller who reaches it through an operation it may run |
| `sql_source` | `string?` | no | Backing view; normally bound on the *query*, needed here only for an owner-split federation entity |
| `inject_params` | `{[col]: source}` | no | Tenant/owner scoping for an entity **no query returns** (#1142). Same value shapes as the operation-level key. Consulted only on the `_entities` path, behind the backing query; see below |
| `is_error` | `bool` | no | `true` if tagged with `@fraiseql.error` |
| `is_input` | `bool` | no | `true` to declare a GraphQL **input** object; the compiler moves it into `input_types` and refuses `sql_source`/`relay`/`is_error`/`requires_role`/`implements` alongside it |
| `relay` | `bool` | no | `true` if this type implements Relay `Node`. Load-bearing: it synthesizes the `Node` interface and the `Edge`/`Connection`/`PageInfo` types |
| `embedded` | `bool` | no | `true` for a value object with no independent identity (#687) |
| `subscribable_tables` | `string[]?` | no | Base tables whose external writes feed this type's subscriptions (#366) |
| `subscribable_pre_image` | `bool` | no | Whether those capture triggers also record the pre-image |
| `relationships` | `IntermediateRelationship[]` | no | Relationships followed by REST resource embedding (#1266); see below |
| `periods` | `IntermediatePeriod[]` | no | Periods whose `Boolean!` flags the compiler adds; see below |

#### Relationships (#1266)

A relationship declares a sub-resource the REST transport can embed:
`?select=orders(id,total)`, `?select=orders.count`, `?orders.status=paid`. It is also what
the served OpenAPI document advertises per type and what the client generator emits as
`relationships.{ts,rs,go,py}`.

| Field | Type | Required | Description |
|-------|------|----------|-------------|
| `name` | `string` | yes | The key in `?select=` and in the response |
| `target_type` | `string` | yes | A declared type that some **list** query returns |
| `cardinality` | `"OneToMany" \| "ManyToOne" \| "OneToOne"` | yes | |
| `foreign_key` | `string` | yes | Foreign key **column** on the child table, e.g. `fk_user` |
| `referenced_key` | `string` | yes | Referenced key **column** on the parent table, e.g. `id` |

Both keys are SQL **column** names, not declared field names. Which side each is read from
swaps with the cardinality:

| `cardinality` | key read off the **declaring** type's row | key filtered on the **target** row |
|---|---|---|
| `OneToMany` | `referenced_key` | `foreign_key` |
| `ManyToOne` | `foreign_key` | `referenced_key` |
| `OneToOne` | `foreign_key` | `referenced_key` |

Under the default `camelCase` naming convention the column `fk_user` is published as the
field `fkUser`; the compiler resolves one to the other, and the runtime reads the join key
off the parent row in the declared spelling.

`fraiseql compile` **refuses** a relationship no embed could follow, and
`CompiledSchema::from_json` refuses it again so a hand-edited compiled artifact cannot
carry one:

- the target type is not declared;
- a join column names no field of the side it is read from — the #1230 shape, where the
  join key the projection omitted made every embed resolve to `null` under a 200;
- the target type is returned by no list query, which the embed sources its rows from;
- `foreign_key` or `referenced_key` is empty;
- one type declares the same relationship name twice.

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

#### Periods

A period names the fields of a type a date range is read from. The compiler adds its three
flags to the type as `Boolean!` fields, each carrying the period and the project's
`[periods] default_zone`; the server computes them when a row is read.

| Field | Type | Required | Description |
|-------|------|----------|-------------|
| `name` | `string` | yes | The period's name, unique on the type |
| `start` | `string` | yes | A `Date` field of the type |
| `end` | `string?` | no | A `Date` field; without one the period never ends |
| `zone` | `string?` | no | A `String` field holding the row's time zone |
| `exclude_when` | `string?` | no | A `Boolean` field that, when true, makes the period not current |
| `flags` | `{current?, past?, future?}` | no | The flags' names, `isCurrent`, `isPast` and `isFuture` by default |

A flag named like a field of the type or like another period's flag is refused, naming
both by position, and so is a period in a project that declares no default zone. An input
object takes no period.

#### Scoping an entity no query returns (#1142)

Tenant/owner scoping normally rides on the operation: a query declares `inject_params`, and
every read through it carries the predicate. A federation entity resolved only through
`_entities` — its relation supplied by the type-level `sql_source` above — has no such
operation, so before this key its author could declare `requires_role` (honoured from the
type) but had nowhere to declare tenant scoping. The compile succeeded and the annotation
covered nothing on that path.

Declaring `inject_params` on the type closes that. Both `_entities` consumers read it —
the gate that refuses an anonymous caller, and the builder that composes the per-row
`"tenant_id" = $N` predicate — each *behind* the backing query, so a query-backed entity is
unaffected.

Two rules follow from the merge:

- A type and its backing query may declare the same column, but only from the **same**
  source. Two different sources for one column is refused when the compiled schema loads,
  naming the query, the type, the column and both sources.
- With `[tenancy] mode = "row"`, a `@tenant_id`-annotated type that **no query
  returns** has the scoping auto-injected onto the type, exactly as a query would get it.
  A type a query returns is left alone — the query already carries it.
- `mode = "row"` on a schema where **no** field carries `@tenant_id` is refused at compile
  ("matched 0 of N types"): row isolation configured to scope nothing is a
  misconfiguration. A project whose isolation is enforced by database RLS declares
  `[security] multi_tenant = true` with `[security.rls] enabled = true`
  instead.
- A **mutation** returning an annotated type is scoped when any of its `inject_params`
  reads `jwt:<tenant_claim>`, under whatever name its function's parameter has — the
  annotation names a column of the returned rows, not a parameter of the writer. Only a
  mutation with no `inject_params` at all gets one added (named after the annotated field);
  one with `inject_params` that pass the tenant nowhere is refused.
- With `mode = "row"`, every object type a root can return declares its scope: it carries a
  `@tenant_id` field, or it is listed in `[tenancy] shared_types` (every tenant
  reads the same rows). The roots are the queries; the subscriptions; the mutations, except
  one whose `inject_params` read `jwt:<tenant_claim>`; and, with federation enabled, the
  entity types no query returns. A union counts by its members and an interface by its
  implementors. A type declaring neither is refused at compile, naming it and the roots that
  return it; a type declaring both is refused as a contradiction.

### `IntermediateField`

A single field within a type or input type.

| Field | Type | Required | Description |
|-------|------|----------|-------------|
| `name` | `string` | yes | Field name, e.g. `"id"` |
| `type` | `string` | yes | Field type name (serialised as `"type"`, not `"field_type"`) |
| `nullable` | `bool` | yes | Whether the field is nullable |
| `description` | `string?` | no | From docstring |
| `directives` | `IntermediateAppliedDirective[]?` | no | Applied directives: `@deprecated`; on an object type's field also `@tenant_id`, and `@inaccessible` in a federated schema. Any other directive fails the compile |
| `requires_scope` | `string?` | no | JWT scope required to access this field. **Exactly one** — there is no `requires_scopes`; a multi-scope declaration cannot be honoured and is refused by the SDKs |
| `on_deny` | `string?` | no | `"reject"` (default) or `"mask"` when scope check fails |
| `scoped_like_parent` | `bool` | no | Declares that the scoped type this field embeds is scoped like the type that holds it (#1737). Required on such a field, checked against every query of the holding type, refused where nothing scoped is embedded; see [Embedding a scoped type](../authoring.md#embedding-a-scoped-type) |

There is **no** `computed` on a field: it is an authoring-time flag that an SDK's own
CRUD generator consumes before export, and emitting it fails the compile. Deprecation is
the `deprecated` key (`IntermediateDeprecation`); a `@deprecated` entry in `directives` is
the older spelling and still works, and the key wins when both are present.

`@inaccessible` hides the field from the supergraph. The compiler moves it into the
compiled `federation.inaccessible_fields` (type name → field names), from which the
`_service` SDL renders the directive, introspection omits the field and `_entities` never
selects it. In a schema without an enabled `federation` section it is refused, since it
would hide nothing. On an interface field it is refused too.

### `IntermediateEnum` / `IntermediateEnumValue`

```json
{
  "name": "OrderStatus",
  "description": "Possible states of an order",
  "values": [
    { "name": "PENDING" },
    { "name": "SHIPPED", "description": "Package shipped" },
    { "name": "LEGACY", "deprecated": { "reason": "Use SHIPPED" } }
  ]
}
```

### `IntermediateDeprecation`

| Field | Type | Required | Description |
|-------|------|----------|-------------|
| `reason` | `string?` | no | Deprecation reason message |

### `IntermediateScalar`

Custom GraphQL scalar type.

| Field | Type | Required | Description |
|-------|------|----------|-------------|
| `name` | `string` | yes | Scalar name, e.g. `"DateTime"` |
| `description` | `string?` | no | Description |
| `validation_rules` | `ValidationRule[]?` | no | **Refused** when non-empty: no compiled schema carries a scalar's rules, so none would run. Declare them on the input fields instead (rules on custom scalars: #3337) |
| `coerce_from` | `string[]?` | no | Accepted source types for coercion |
| `serialize_as` | `string?` | no | Wire representation type |

---

## Operations

### `IntermediateQuery`

| Field | Type | Required | Description |
|-------|------|----------|-------------|
| `name` | `string` | yes | Query name, e.g. `"users"` |
| `return_type` | `string` | yes | Return type name |
| `returns_list` | `bool` | no | `true` for list queries |
| `nullable` | `bool` | no | `true` if result is nullable |
| `arguments` | `IntermediateArgument[]` | no | Query arguments |
| `description` | `string?` | no | From docstring |
| `sql_source` | `string?` | no | Database view/table name |
| `auto_params` | `IntermediateAutoParams?` | no | Auto-generated pagination params |
| `deprecated` | `IntermediateDeprecation?` | no | Deprecation info |
| `jsonb_column` | `string?` | no | The column the rows hold their document in: `data`, the default and the column the runtime reads; any other name, `""` included, is refused at compile. A flat-column federation entity declares `""` on its type (ADR 0014) |
| `relay` | `bool` | no | `true` for Relay connection queries |
| `inject_params` | `{[col]: source}` | no | Server-injected params (not exposed as args). Values are `"jwt:<claim>"` or `{"source": "jwt", "claim": "<claim>"}`. On a mutation, `"jwt_optional:<claim>"` passes SQL `NULL` when the token lacks the claim (refused on queries and types, whose inject params filter rows, and for the tenant claim). **The key is `inject_params`, not `inject`** |
| `exclude_inject_defaults` | `string[]` | no | `inject_defaults` keys this operation opts out of. Each must name a default that would otherwise apply and must not also be in `inject_params`; both are compile errors |
| `rest` | `{path, method?}?` | no | REST route override for this operation |
| `cache_ttl_seconds` | `integer?` | no | Per-query cache TTL override |
| `additional_views` | `string[]` | no | Extra views read (for cache invalidation) |
| `requires_role` | `string?` | no | Role required to execute |
| `relay_cursor_type` | `string?` | no | `"uuid"` or `"int64"` (Relay only) |

### `IntermediateMutation`

Similar to `IntermediateQuery` with additional fields:

| Extra Field | Type | Description |
|-------------|------|-------------|
| `operation` | `string?` | `CREATE`/`INSERT`, `UPDATE`, `DELETE` or `CUSTOM`. Matched **case-insensitively**, so `"insert"` and `"INSERT"` are the same verb; anything else is a hard error |
| `invalidates_views` | `string[]` | Views whose cached results are invalidated after this mutation. **The key is `invalidates_views`, not `invalidates`** |
| `invalidates_fact_tables` | `string[]` | Fact tables whose cached aggregates are invalidated. No inference fallback — an aggregate is only ever invalidated from this list |
| `changelog` | `bool` | Whether to write a Change-Spine row; defaults to `true` |
| `changelog_pre_image` | `bool` | Whether to record the entity's before-state |
| `input_style` | `string` | `"flatten"` (default) or `"jsonb"` |
| `cascade` | `bool` | Whether the success payload exposes the typed `cascade` field |
| `retry_on_abort` | `bool` | Whether the server's transaction retry policy may run the mutation again; defaults to `true`, `false` runs it once |

There is **no** `input_type`. A mutation names its input object in an argument's `type`.

### `IntermediateArgument`

| Field | Type | Required | Description |
|-------|------|----------|-------------|
| `name` | `string` | yes | Argument name |
| `type` (serialised as `"type"`) | `string` | yes | Argument type name |
| `nullable` | `bool` | yes | Whether argument is optional |
| `description` | `string?` | no | From docstring |
| `default_value` | `any?` | no | Default value for optional args |

### `IntermediateAutoParams`

Controls auto-generated `limit`, `offset`, `order_by`, and `where` arguments.

### `IntermediateQueryDefaults`

Global defaults for auto-params, injected from `[query_defaults]` in `fraiseql.toml`.
Never present in `schema.json` — populated at compile time.

---

## Advanced Types

### `IntermediateInterface`

| Field | Type | Description |
|-------|------|-------------|
| `name` | `string` | Interface name |
| `fields` | `IntermediateField[]` | Interface fields |
| `description` | `string?` | Description |

### `IntermediateUnion`

| Field | Type | Description |
|-------|------|-------------|
| `name` | `string` | Union name |
| `member_types` | `string[]` | Member type names, in the order authored |
| `description` | `string?` | Description |

### `IntermediateInputObject` / `IntermediateInputField`

Input objects are used as mutation arguments. `IntermediateInputField` carries `name`,
`type`, `nullable`, `description`, `default`, `deprecated`, `localized` and
`validation_rules`.

`validation_rules` is the rules every value written at the field is held to, in the
compiled spelling: `[{"type": "email"}, {"type": "length", "value": {"min": 1, "max": 255}}]`.
The kinds are `email`, `phone`, `pattern`, `length`, `range`, `enum`, `checksum` (`luhn`
or `mod97`), `all` and `any`; each is checked against the field's type at compile and at
load. `required` and the object-level kinds are refused by name. See
[Input field rules](../features/input-rules.md).

A type in `types` marked `is_input: true` compiles to the same input object. Its fields are
`IntermediateField`s, and every output-only member is **refused** by name rather than
dropped: `requires_scope`, `on_deny`, `authorize: true`, `function`, `hierarchy`,
`unique: true`, `vector_config`, `vector_distance`, and any directive other than
`@deprecated`. Deprecation is carried.

There is **no** `validation_rules` on a field of an `is_input` type or on an
`IntermediateArgument`: a declared one is refused with a message naming the value and each
rule. Declare the type under `input_types` to give its fields rules; an operation's own
argument takes no rules (rules on arguments: #3336).

---

## Subscriptions

### `IntermediateSubscription`

| Field | Type | Description |
|-------|------|-------------|
| `name` | `string` | Subscription name |
| `return_type` | `string` | The entity type being subscribed to |
| `arguments` | `IntermediateArgument[]` | Arguments the client may supply (default `[]`) |
| `topic` | `string?` | Pub/sub topic name |
| `filter` | `IntermediateSubscriptionFilter?` | Event filter |
| `fields` | `string[]` | Fields to project from the event payload; all if omitted |
| `description` | `string?` | Description |
| `deprecated` | `IntermediateDeprecation?` | Deprecation info |

This struct denies unknown fields, so a key that is not in this table fails the **whole
document** at `fraiseql compile` rather than being ignored. In particular there is no
`entity_type`, no `filters` (it is singular) and no `operation` — the runtime subscription
model has no operation concept, and emitting one was #1024.

### `IntermediateSubscriptionFilter`

| Field | Type | Description |
|-------|------|-------------|
| `conditions` | `IntermediateFilterCondition[]` | Argument-to-payload-path bindings |

Each condition is `{"argument": string, "path": string}`, where `argument` is a
**reference to one of the subscription's own `arguments`** and `path` is a JSON pointer
into the event payload.

⚠ Spell `argument` exactly as the subscription declares it — the *translated* GraphQL
name (`orderId`), not the authoring-language parameter (`order_id`). A reference that
names no declared argument is a compile error (#1262). It used to be accepted and then
skipped at runtime, because the delivery loop cannot distinguish "this argument does not
exist" from "the client did not supply this optional argument", which it skips by design
— so the filter was not applied at all and the subscription delivered every event on its
topic.

### `IntermediateObserver`

Database change event listener (triggers from DB → subscription event).

| Field | Type | Description |
|-------|------|-------------|
| `name` | `string` | Observer name |
| `entity` | `string` | Entity type to watch |
| `on_create` / `on_update` / `on_delete` | `IntermediateObserverAction?` | Handlers |
| `retry_config` | `IntermediateRetryConfig?` | Retry policy |

---

## Fragments & Directives

### `IntermediateFragment`

Reusable field selection that can be spread into queries.

| Field | Type | Description |
|-------|------|-------------|
| `name` | `string` | Fragment name |
| `on_type` | `string` | The type this fragment applies to |
| `fields` | `IntermediateFragmentField[]` | Field selections |

`IntermediateFragmentField` is an enum: either a plain field name (`Scalar`) or a
nested field selection (`Nested { name, fields }`).

### `IntermediateDirective`

Custom directive definition.

| Field | Type | Description |
|-------|------|-------------|
| `name` | `string` | Directive name (without `@`) |
| `locations` | `string[]` | Where directive can be applied |
| `arguments` | `IntermediateArgument[]` | Directive arguments |
| `description` | `string?` | Description |

### `IntermediateAppliedDirective`

An instance of a directive applied to a field or type.

| Field | Type | Description |
|-------|------|-------------|
| `name` | `string` | Directive name |
| `arguments` | `{[name]: value}?` | Argument values |

---

## Functions

### `FunctionDefinition`

A serverless function (#1325) — an out-of-band handler the server dispatches on a
trigger and runs in a WASM or Deno sandbox.

| Field | Type | Required | Description |
|-------|------|----------|-------------|
| `name` | `string` | **yes** | Function name, **and the module file stem** |
| `trigger` | `string` | **yes** | e.g. `after:mutation:Order:update` |
| `runtime` | `"Deno" \| "Wasm"` | **yes** | Which sandbox runs the module |
| `timeout_ms` | `number?` | no | Wall-clock ceiling on every trigger kind (default 5 s); a `before:mutation` hook is also capped by the chain budget (500 ms by default) |
| `run_as` | `object?` | no | `{roles, scopes, tenant, user_id, static_enriched}` authority ceiling (#594); `user_id` answers `jwt:sub` injects (#1700); `static_enriched` holds the enriched fields it presents (#1989); absent ⇒ fail-closed |
| `when` | `FunctionPredicate[]?` | no | Conjunction evaluated before firing (#597) |
| `re_runnable` | `boolean?` | no | Opt out of durable dispatch (ADR 0015) |
| `retry` | `object?` | no | Per-function retry policy |
| `operations` | `string[]?` | no | The root queries and mutations it sends through `fraiseql_query` (#3176); absent ⇒ any, `[]` ⇒ none |

Unknown keys are **refused**: `FunctionDefinition` denies them, so `timeout_msec` fails
the compile naming the key rather than compiling to the trigger default.

`name` is the one name an SDK must carry **verbatim** — it is the module file stem the
server loads from `<module_dir>/<name>.<ext>`, not a GraphQL name, so the camelCase
recasing every other name gets would send the compiler looking for a file the author
never wrote.

`module_dir` and `dlq_store` are **not** fields here. They are deployment settings owned
by `[functions]` in `fraiseql.toml`; the compiler pairs the two halves into the compiled
`functions` section. See [config-vs-settings.md](./config-vs-settings.md).

### `FunctionPredicate`

| Field | Type | Required | Description |
|-------|------|----------|-------------|
| `field` | `string` | **yes** | A field of the triggering entity type |
| `eq` | `any?` | no | The field currently equals this value |
| `changed_to` | `any?` | no | `old.field != v && new.field == v`; UPDATE-only |

Exactly one operator per predicate. A `field` the entity type does not have fails the
compile — a predicate that can never match is a function that never fires, which reads
exactly like a condition that held false.

---

## Analytics

### `IntermediateFactTable`

OLAP-style fact table for aggregate queries.

| Field | Type | Description |
|-------|------|-------------|
| `table_name` | `string` | Fact table name (`tf_*`) |
| `type_name` | `string?` | The type the table is read as (alias `type`) |
| `row_scope` | `"relation"?` \| `"shared"?` | `"relation"`: the relation filters its own rows by tenant, on a session variable the server sets per request from the token (`jwt`) or an enriched field (`enrichment`), which the schema must declare; the server adds no tenant predicate. `"shared"`: every tenant reads the same rows; the server adds no tenant predicate. One of them is required on a tenant-scoped fact table that no row policy or `inject_params` scopes, and on every fact table of a multi-tenant schema that `inject_params` does not scope ([fact tables](../modules/fact-table.md#tenant-scoping-of-aggregate-and-window-roots)) |
| `inject_params` | `object?` | Filters the server composes into every aggregate and window over the table: `{column: {"source": "jwt", "claim": …}}` or `{column: "jwt:<claim>"}`, each column a denormalized filter. Absent, inherited from the linked type's `inject_params`. Not with `row_scope` ([fact tables](../modules/fact-table.md#the-fact-tables-own-filters-inject_params)) |
| `measures` | `{name, sql_type, nullable, additivity?, column?}[]` | Numeric measures. `column` is the SQL column a measure is stored in when it is not `name`: one identifier. The measure is published as `name` and typed by `sql_type` either way |
| `dimensions` | `{name, paths: {name, json_path, data_type}[]}` | The JSONB dimensions column |
| `denormalized_filters` | `{name, sql_type, indexed, hierarchy?}[]` | Filter columns. `hierarchy` names the `[hierarchies.<name>]` an `LTREE` path column belongs to, for node-id filters |
| `native_dimension_mapping` | `{[path]: column}?` | Dimensions stored as flat columns; each column must be declared in `denormalized_filters` (it gives the column its type) |
| `grain` | `{column, bucket, edges_from?}?` | The period one row stands for, when the table is rolled up: `column` a `date` denormalized filter, `bucket` one of `day`, `week`, `half_month`, `month`, `quarter`, `semester`, `year`. A request that would split a row is refused ([fact tables](../modules/fact-table.md#a-rolled-up-table-grain)), unless `edges_from` names a fact table holding the same rows at a finer grain, which then answers the split range's edges for sums of additive measures ([linked grains](../modules/fact-table.md#linked-grains-edges_from)) |

A fact table gives the `<name>_aggregate` root field. There is no `aggregate_queries`
section: the compiler refuses one. Nor is there a `native_measures` section: a measure
stored under another column declares it as `measures[].column`, and the compiler (and the
server, loading an older artifact) refuses the section by name.

The `<name>_aggregate` and `<name>_window` root fields read the fact table `tf_<name>`, and
take their request (`groupBy` or `select`, `aggregates` or `windows`, `where`, `having`,
`orderBy`, `limit`, `offset`) as arguments, written inline or as declared `$variables`, as
every root field does: an argument is the one the document writes, and an `orderBy` list
applies its items in the order written (`orderBy: [{field: revenue_sum,
direction: DESC}, {field: region}]`). An argument the planner does not read is refused, naming the ones it does, never
ignored (#1609). `limit` and `offset` are read as a list's: a value that is not a
non-negative `Int` is refused, `limit` is held to `[validation] max_page_size` and `offset`
to `max_offset`, all before any statement (#1532, #1306).

The root names its table, so a `table` argument is refused, inline or as a variable, rather
than read. A root is executed alone: a document holding it beside another root is refused,
naming the roots. An aliased root answers under its alias.

---

## Worked examples

Both of these are the checked-in conformance fixtures, compiled on every CI run — so an
example here cannot rot into one that does not compile. Their canonical copies live at
`sdks/official/conformance/reference/`.

### Minimal

The smallest schema that compiles. Note what is **absent**: a section with no entries is
omitted entirely. It must never be emitted as `null` — the compiler hands an explicit
`null` to `Vec::deserialize` and fails with `invalid type: null, expected a sequence` and
no indication of which key is at fault.

```json
{
  "version": "2.0.0",
  "types": [
    {
      "name": "User",
      "sql_source": "v_user",
      "fields": [
        { "name": "id", "type": "ID", "nullable": false },
        { "name": "email", "type": "String", "nullable": false }
      ]
    }
  ],
  "queries": [
    {
      "name": "users",
      "return_type": "User",
      "returns_list": true,
      "nullable": false,
      "sql_source": "v_user",
      "arguments": []
    }
  ]
}
```

### Full

Every construct the conformance suite holds the SDKs to.

```json
{
  "version": "2.0.0",
  "types": [
    {
      "name": "User",
      "sql_source": "v_user",
      "relay": true,
      "fields": [
        { "name": "id", "type": "ID", "nullable": false },
        { "name": "email", "type": "String", "nullable": false },
        { "name": "name", "type": "String", "nullable": true, "description": "The user's \"display\" name" },
        { "name": "salary", "type": "Float", "nullable": true, "requires_scope": "read:User.salary" }
      ]
    },
    {
      "name": "Order",
      "sql_source": "v_order",
      "fields": [
        { "name": "id", "type": "ID", "nullable": false },
        { "name": "total", "type": "Float", "nullable": false },
        { "name": "status", "type": "String", "nullable": false }
      ]
    },
    {
      "name": "UserNotFound",
      "sql_source": "v_user_not_found",
      "is_error": true,
      "fields": [
        { "name": "message", "type": "String", "nullable": false },
        { "name": "code", "type": "String", "nullable": false }
      ]
    }
  ],
  "enums": [
    {
      "name": "OrderStatus",
      "values": [
        { "name": "PENDING" },
        { "name": "SHIPPED" },
        { "name": "CANCELLED" }
      ]
    }
  ],
  "input_types": [
    {
      "name": "CreateUserInput",
      "fields": [
        { "name": "email", "type": "String", "nullable": false },
        { "name": "name", "type": "String", "nullable": true }
      ]
    }
  ],
  "queries": [
    {
      "name": "users",
      "return_type": "User",
      "returns_list": true,
      "nullable": false,
      "sql_source": "v_user",
      "arguments": []
    },
    {
      "name": "user",
      "return_type": "User",
      "returns_list": false,
      "nullable": true,
      "sql_source": "v_user",
      "arguments": [
        { "name": "id", "type": "ID", "nullable": false }
      ]
    },
    {
      "name": "tenantOrders",
      "return_type": "Order",
      "returns_list": true,
      "nullable": false,
      "sql_source": "v_order",
      "arguments": [],
      "inject_params": { "tenant_id": "jwt:tenant_id" },
      "cache_ttl_seconds": 300,
      "requires_role": "admin"
    }
  ],
  "mutations": [
    {
      "name": "createUser",
      "return_type": "User",
      "returns_list": false,
      "nullable": false,
      "sql_source": "fn_create_user",
      "operation": "INSERT",
      "arguments": [
        { "name": "email", "type": "String", "nullable": false },
        { "name": "name", "type": "String", "nullable": true }
      ],
      "invalidates_views": ["v_user", "v_user_summary"],
      "invalidates_fact_tables": ["tf_signup"]
    },
    {
      "name": "placeOrder",
      "return_type": "Order",
      "returns_list": false,
      "nullable": false,
      "sql_source": "fn_place_order",
      "operation": "INSERT",
      "arguments": [],
      "inject_params": { "user_id": "jwt:sub" },
      "invalidates_views": ["v_order_summary"],
      "invalidates_fact_tables": ["tf_sale"]
    }
  ]
}
```

---

## Conventions, settled once

These are the answers an SDK author needs before writing an exporter. Where an SDK's own
idiom conflicts with one, **the SDK adapts** — the compiler is the fixed point.

| Question | Answer |
|---|---|
| Section containers | Arrays of objects, each carrying its own `name`. Never a map keyed by name. |
| Key casing | `snake_case`, everywhere, including nested blocks. |
| Empty sections | Omit the key, or emit `[]`. **Never `null`.** |
| Nullability | An explicit `nullable` boolean on every field and argument. Never a `!` suffix on the type string. |
| Type strings | The bare GraphQL name (`String`, `User`), or a list wrapper (`[User!]`). `returns_list` is a separate boolean on operations, not `[...]` around `return_type`. |
| Names | Every type, interface, union, enum, enum value, input type, field, argument, query, mutation, subscription and directive name is a GraphQL Name (`[_A-Za-z][_0-9A-Za-z]*`) not starting with `__`; an enum value is also not `true`, `false` or `null`. A field's `alias`, and an operation's name as the naming convention publishes it, are held to the same rule. The compiler refuses any other name, and so does a server loading a compiled schema, listing every offender in one error. |
| Unknown keys | Rejected. Every struct denies unknown fields. |
| Booleans that default false | Omit when false, so a schema not using the feature is byte-identical to one authored before it existed. |
| Mutation verbs | Case-insensitive within the closed set; an unrecognized verb is an error, not a fallback to `CUSTOM`. |

## See also

- `crates/fraiseql-cli/src/schema/intermediate.rs` — Rust struct definitions
- `docs/architecture/overview.md` — end-to-end architecture
