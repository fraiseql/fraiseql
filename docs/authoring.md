# FraiseQL Authoring Guide

## Overview

FraiseQL uses a **compile-time schema authoring** model. You define your GraphQL types,
queries, mutations, and subscriptions in Python or TypeScript using decorators. The
`fraiseql-cli compile` command converts these definitions into a `schema.compiled.json`
file that the FraiseQL runtime loads at startup.

No Python or TypeScript code runs at request time — the runtime is pure Rust.

```text
Python/TypeScript decorators
         ↓  fraiseql generate-schema
    schema.json
         ↓  fraiseql compile
  schema.compiled.json
         ↓  fraiseql-server loads
    GraphQL API (Rust)
```

---

## Python Quick Start

### 1. Install

```bash
pip install fraiseql
```

### 2. Define types and operations

```python
# schema.py
import fraiseql
from typing import Annotated

@fraiseql.type
class User:
    id: str
    email: str
    name: str | None
    created_at: str

@fraiseql.query(
    sql_source="v_user",
    entity_type="User",
)
def users(email: str | None = None, limit: int = 10) -> list[User]:
    """List all users with optional filtering."""

@fraiseql.query(
    sql_source="v_user",
    entity_type="User",
)
def user(id: str) -> User | None:
    """Fetch a single user by ID."""

@fraiseql.mutation(
    sql_source="fn_create_user",
    operation="insert",
    invalidates=["v_user"],
)
def create_user(email: str, name: str | None = None) -> User:
    """Create a new user account."""
```

### 3. Generate and compile

```bash
# Generate schema.json from Python definitions
fraiseql generate-schema schema.py > schema.json

# Compile to optimized schema.compiled.json
fraiseql compile schema.json
```

### 4. Run the server

```bash
fraiseql-server --schema schema.compiled.json --database-url postgres://...
```

---

## Decorator Reference

### `@fraiseql.type`

Marks a Python class as a GraphQL object type.

```python
@fraiseql.type
class Post:
    id: str
    title: str
    body: str | None
    author_id: str
    published: bool
```

**Parameters:**

| Parameter | Type | Description |
|-----------|------|-------------|
| `implements` | `list[str] \| None` | Interface names this type implements |
| `relay` | `bool` | Enable Relay cursor pagination for this type |
| `requires_role` | `str \| None` | JWT role required to execute any operation returning this type. Lowered onto every query and mutation whose return type it is, so the operation-level role gate enforces it. A gated type reachable as a field of a type that is not gated the same way is a **compile error** — the containing type's operations would carry no role, leaving the gated type ungated. Does **not** hide the type from GraphQL `__schema` introspection (only the REST `/introspection` route filters on it) |
| `embedded` | `bool` | Mark an embedded value object (no independent identity, nested under a parent). Declares no `sql_source`; exempt from the cascade `CascadeNode` `id: ID!` contract |
| `relationships` | `list[Relationship]` | Sub-resources the REST transport can embed — `?select=orders(id,total)`, `?select=orders.count`, `?orders.status=paid`. Also advertised per type in the served OpenAPI document and emitted by the client generator as `relationships.{ts,rs,go,py}` |

```python
@fraiseql.type(relay=True, requires_role="admin")
class AuditLog:
    id: str
    action: str
    created_at: str
```

**Relationships.** A relationship declares a sub-resource served by *its own* view and
list query, which is what lets the REST transport filter, count and paginate it
independently. That is different from a nested object field, which is projected out of the
parent row's JSONB and cannot be filtered server-side.

```python
@fraiseql.type(
    sql_source="v_user",
    relationships=[
        fraiseql.Relationship(
            name="orders",
            target_type="Order",
            cardinality="OneToMany",
            foreign_key="fk_user",     # column on the child table
            referenced_key="id",       # column on the parent table
        )
    ],
)
class User:
    id: str
```

`foreign_key` and `referenced_key` are SQL **column** names, not declared field names.
Which side each is read from swaps with the cardinality — `OneToMany` reads
`referenced_key` off the declaring type and filters `foreign_key` on the target;
`ManyToOne` and `OneToOne` do the reverse. Under the default `camelCase` naming convention
the column `fk_user` is published as the field `fkUser`, and the compiler resolves one to
the other.

Compiled with `--database` over pg_tviews TVIEWs, a relationship also records the SQL columns
the database proves it joins on (`tviews.registry.references`), and composed reads correlate
on them: see [Composed reads](performance.md#composed-reads-correlate-on-the-foreign-key).

A relationship no embed could follow is a **compile error**, not a silent empty result: an
undeclared `target_type`, a join column no field of that side publishes, a `target_type`
returned by no list query, an empty key, or one name declared twice. The compiled schema is
checked again when it loads, so a hand-edited artifact cannot carry one either.

**A to-one joins on a key that identifies one row.** `ManyToOne` and `OneToOne` answer with
a single object, so the key they filter the target on — `referenced_key` — must match at
most one target row. If it does not, "the" object is whichever row came back first, served
under a `200`. That is refused rather than answered, at compile time and again at load.

The entity identity needs no declaration: `id: ID` is unique under the identity contract
(ADR-0017), which is what Relay `Node`, federation `@key` and cache normalization already
read it as, and it is the conventional `referenced_key` for a to-one. Any **other** column
must say so:

```toml
# fraiseql.toml
[types.User.fields.identifier]
type = "String"
unique = true
```

A FraiseQL type is usually a view, and the catalogue reports no uniqueness for a view — so
this is your assertion about the relation, held to the same standard as a declared
pagination ordering key. Declaring `unique` on a column the relation does not enforce
reintroduces the arbitrary row it exists to prevent. If the key genuinely matches several
rows, the relationship is a `OneToMany`.

The same declaration in `fraiseql.toml`, for a TOML-declared type:

```toml
# fraiseql.toml
[types.User.relationships.orders]
target_type = "Order"
cardinality = "OneToMany"
foreign_key = "fk_user"
referenced_key = "id"
```

**Embedded value objects.** A type with no independent identity — a `Money` amount, a
`Dimensions` triple, an address-as-value — is *embedded* under a parent entity rather than
being a cache node of its own. Mark it `embedded=True`: it declares no `sql_source` and is
exempt from the cascade identity contract, so a schema that nests it under a `cascade=True`
mutation compiles (without the marker its synthesized `v_{name}` source makes it a cascade
entity that fails the `id: ID!` requirement).

```python
@fraiseql.type(embedded=True)
class Money:
    amount: int
    currency: str

@fraiseql.type(sql_source="v_order")
class Order:
    id: str
    total: Money  # embedded value object — no id of its own
```

`embedded=True` cannot be combined with `sql_source` (a value object has no backing view) or
with `cascade=True` (a value object cannot originate a cascade); both raise a `ValueError` at
authoring time. See [entity identity](adr/0017-entity-identity-contract.md) and the
[cascade surface](architecture/mutation-response.md#cascade-the-typed-cascade-surface).

**Subscription row visibility.** `subscription_policy` scopes a type's subscription
deliveries to the rows a subscriber owns: a row is delivered only when its `owner_path`
field equals the subscriber's enriched `identity_field`, unless the subscriber holds one of
`bypass_roles`. A subscriber whose identity cannot be resolved is refused, never served
every row ([enriched identity](architecture/enriched-identity-rls.md#the-push-path-subscription-row-visibility-596)).

```python
@fraiseql.type(
    sql_source="v_order",
    subscription_policy={"owner_path": "$.fk_user", "identity_field": "user_id"},
)
class Order:
    id: str
    fk_user: str  # published as `fkUser`; the row stores it as `fk_user`
```

`owner_path` names the key the **stored row** carries, a single level deep: under the
default `camelCase` convention that is the field's snake_case spelling (`$.fk_user` for
`fkUser`). `fraiseql compile` refuses a path that names no field of the type, or a nested
one. TypeScript takes `subscriptionPolicy: { ownerPath, identityField, bypassRoles }` in
`registerTypeFields`, and `fraiseql.toml` takes a `[types.Order.subscription_policy]` table.

---

### `@fraiseql.query`

Marks a function as a GraphQL query backed by a SQL view.

```python
@fraiseql.query(
    sql_source="v_post",
    entity_type="Post",
)
def posts(author_id: str | None = None, limit: int = 20) -> list[Post]:
    """List all posts with optional filtering."""
```

**Parameters:**

| Parameter | Type | Description |
|-----------|------|-------------|
| `sql_source` | `str` | SQL view name (e.g., `"v_post"`) |
| `entity_type` | `str` | Return type name (e.g., `"Post"`) |
| `operation` | `str \| None` | SQL operation hint for the compiler |
| `inject` | `dict[str, str] \| None` | JWT claim injections (e.g., `{"user_id": "jwt:sub"}`) |
| `expose` | `str` | Who may call it: `"public"` (the default) or `"functions"`, only functions and scheduled sources ([Operations only functions call](architecture/functions.md#operations-only-functions-call--expose--functions-3176)) |

---

### `@fraiseql.mutation`

Marks a function as a GraphQL mutation backed by a SQL function.

```python
@fraiseql.mutation(
    sql_source="fn_create_post",
    operation="insert",
    invalidates=["v_post"],
)
def create_post(title: str, body: str | None = None) -> Post:
    """Create a new post."""
```

**Parameters:**

| Parameter | Type | Description |
|-----------|------|-------------|
| `sql_source` | `str` | SQL function name (e.g., `"fn_create_post"`) |
| `operation` | `str` | Operation type: `"insert"`, `"update"`, `"delete"`, `"custom"` |
| `invalidates` | `list[str] \| None` | Cache views to invalidate on success |
| `inject` | `dict[str, str] \| None` | JWT claim injections |
| `expose` | `str` | Who may call it: `"public"` (the default) or `"functions"`, only functions and scheduled sources |

**Arguments reach the function's parameters as PostgreSQL reads them.** The call carries no
cast: each argument is typed by the function's signature and read by that type's own input
function, so a parameter may be any type, `float8`, `numeric`, `date`, `timestamptz`,
`interval`, an enum or a domain included, and takes what that type accepts as text
(`"NaN"`, `"infinity"`, an offset like `"+02:00"`; a timestamp without one is read in the
session's time zone). An argument declared `DateTime`, `LocalDateTime`, `Date` or `Time` is
first held to that scalar's format ([Temporal values](features/temporal-values.md)), so an
offset-less `DateTime` or a word such as `now` is refused before the call. A list argument binds to an array parameter (`list[str]` to `text[]`,
a list of lists to a two-dimensional array) and to a `jsonb` one as JSON. Its items are
non-null unless declared nullable (`list[str | None]` is `[String]`): a `null` item at a
non-null position is refused with its path (`names[0]`) before the function is called.

---

### `@fraiseql.subscription`

Marks a function as a GraphQL subscription (real-time updates via WebSocket).

```python
@fraiseql.subscription(
    entity_type="Post",
    topic="posts",
    operation="created",
)
def post_created(author_id: str | None = None) -> Post:
    """Subscribe to new post creation events."""
```

**Parameters:**

| Parameter | Type | Description |
|-----------|------|-------------|
| `entity_type` | `str` | Return type name |
| `topic` | `str` | Event topic (e.g., channel name in Redis or NATS subject) |
| `operation` | `str` | Event operation: `"created"`, `"updated"`, `"deleted"`, `"custom"` |

---

### `fraiseql.field()`

Adds metadata to individual fields — access control, deprecation, description.

```python
from typing import Annotated

@fraiseql.type
class Employee:
    id: str
    name: str
    # Requires scope to read — rejects the query if unauthorized
    salary: Annotated[float, fraiseql.field(requires_scope="hr:read_salary")]
    # Mask mode — returns null instead of rejecting
    ssn: Annotated[str, fraiseql.field(
        requires_scope="hr:view_pii",
        on_deny="mask",
    )]
    # Deprecated field
    legacy_id: Annotated[str, fraiseql.field(
        deprecated="Use id instead. Will be removed in v3.",
    )]
```

**Parameters:**

| Parameter | Type | Default | Description |
|-----------|------|---------|-------------|
| `requires_scope` | `str \| None` | `None` | JWT scope required (e.g., `"read:User.salary"`) |
| `on_deny` | `"reject" \| "mask" \| None` | `"reject"` | Policy when scope is missing |
| `deprecated` | `str \| None` | `None` | Deprecation reason |
| `description` | `str \| None` | `None` | Field description for schema docs |
| `scoped_like_parent` | `bool` | `False` | Declares that the scoped type this field embeds is scoped like the type that holds it (see [Embedding a scoped type](#embedding-a-scoped-type)) |
| `rules` | `list[Rule] \| None` | `None` | On an `@fraiseql.input` field only: the rules every written value is held to, built by `fraiseql.rule` (see [Input field rules](features/input-rules.md)) |

---

### `@fraiseql.enum`

Marks a Python `Enum` as a GraphQL enum type.

```python
import fraiseql
from enum import Enum

@fraiseql.enum
class UserRole(Enum):
    ADMIN = "ADMIN"
    EDITOR = "EDITOR"
    VIEWER = "VIEWER"
```

The GraphQL members are the member **names**, and each member is stored as its **value**,
a `str` or an `int`, as Python's own serializers write it:

```python
@fraiseql.enum
class OrderStatus(Enum):
    PENDING = "pending"
    SHIPPED = "shipped"

@fraiseql.enum
class Priority(Enum):
    LOW = 1
    HIGH = 3
```

A request names `SHIPPED` (in an argument, an input field or a `where:` operand) and the
database compares and stores `"shipped"`; a stored `"shipped"` is served as `SHIPPED`, over
GraphQL, REST and gRPC. `Priority.LOW` is stored as the JSON integer `1`, and a function
parameter of type `int` receives `1`. An `auto()` member is stored as the integer it is
(`1`, `2`, in declaration order: inserting a member renumbers the ones after it), and a
`StrEnum` with `auto()` as its lowercase name. A member whose value is its name is stored as
its name. A value that is neither a `str` nor an `int` (a float, a bool, a tuple, `None`)
is refused when the enum is declared, and two members cannot be stored as the same value.

A stored value that is no member's (a `7` under `Priority`, a `"shipped"` under an enum
whose members are stored as their names) is a field error naming the value and how the
members are stored, never served as it is (GraphQL § 3.9); over gRPC it refuses the row.

---

### `@fraiseql.input`

Marks a Python dataclass or class as a GraphQL input type.

```python
@fraiseql.input
class CreatePostInput:
    title: str
    body: str | None = None
    tags: list[str] | None = None
```

A field can declare rules every value written at it is held to; a value that breaks one is
refused before the mutation's SQL function runs:

```python
from fraiseql import rule

@fraiseql.input
class CreateUserInput:
    email: Annotated[str, fraiseql.field(rules=[rule.email(), rule.length(max=255)])]
```

See [Input field rules](features/input-rules.md) for every rule and what is refused.

---

### `@fraiseql.interface`

Marks a Python class as a GraphQL interface.

```python
@fraiseql.interface
class Node:
    id: str

@fraiseql.type(implements=["Node"])
class User:
    id: str
    email: str
```

A query returning an interface (or a union) answers each row as the object type it is:
`__typename` names that type, and the inline fragments it satisfies are applied
(`{ nodes { id ... on User { email } } }`). The type is the one the row's data names under
`__typename`, or, when the data names none, the one implementor whose `sql_source` the query
reads; a view holding rows of several types must store `__typename` in each row's data. A
field reached through a fragment is gated as on its own type: a `requires_scope` field is
refused or masked per its `on_deny`, and a policy-gated (`authorize`) field refuses the read.

---

### `@fraiseql.scalar`

Registers a custom scalar type with validation logic.

```python
@fraiseql.scalar
class SlugScalar:
    """URL-safe slug (e.g., 'my-post-title')."""
    graphql_name = "Slug"
    serialize = staticmethod(str)
    parse_value = staticmethod(str)  # validation happens in SQL constraints
```

---

## TypeScript Quick Start

### 1. Install

```bash
npm install @fraiseql/sdk
```

### 2. Define types and operations

```typescript
// schema.ts
import { fraiseql } from "@fraiseql/sdk";

@fraiseql.type({ description: "A registered user" })
class User {
  id!: string;
  email!: string;
  name?: string;
}

fraiseql.registerQuery("users", {
  returnType: "User",
  returnsList: true,
  sqlSource: "v_user",
  arguments: [
    { name: "email", type: "String", nullable: true },
    { name: "limit", type: "Int",    nullable: true },
  ],
});

fraiseql.registerMutation("createUser", {
  returnType: "User",
  sqlSource: "fn_create_user",
  operation: "insert",
  invalidates: ["v_user"],
  arguments: [
    { name: "email", type: "String", nullable: false },
    { name: "name",  type: "String", nullable: true },
  ],
});
```

### 3. Generate and compile

```bash
npx fraiseql generate-schema schema.ts > schema.json
npx fraiseql compile schema.json
```

---

## Schema Compilation

The `fraiseql-cli compile` command performs:

1. **Validation** — checks type references, argument types, SQL identifier safety
2. **Binding** — binds each query and mutation to the view or SQL function its `sql_source`
   names; with `--database`, checks those relations against the live database
3. **Config embedding** — merges `fraiseql.toml` security/caching config into the output

SQL is not generated at compile time: the server generates it for PostgreSQL per request,
and builds its lookup indexes when it loads the compiled schema.

```bash
# Compile with custom config
fraiseql compile schema.json --config fraiseql.toml --output schema.compiled.json

# Check without writing output
fraiseql compile schema.json --check
```

**Which `fraiseql.toml` applies.** A `schema.json` compiles with the nearest
`fraiseql.toml` in its own directory or a parent directory, stopping at the repository
root (the directory holding `.git`). The working directory plays no part, so in a
repository with several subgraphs each schema gets its own subgraph's config wherever the
command runs from. `--config <path>` names the file explicitly. Every compile prints the
file it used (`Config: …`), or that none applied. `fraiseql run` reads its `[server]` and
`[database]` sections from the same file. It also reads the server configuration file that
`FRAISEQL_CONFIG` names, the way `fraiseql-server` does, so every section the server reads
reaches it. A setting made in both, such as `[database] pool_max` and `pool_max_size`, is
refused at startup.

The compiled schema is a self-contained JSON file. Deploy it alongside the
`fraiseql-server` binary — no Python or Node.js needed at runtime.

---

## Common Patterns

### Relay Cursor Pagination

Enable Relay-compatible cursor pagination on any type:

```python
@fraiseql.type(relay=True)
class Post:
    id: str
    title: str
    created_at: str

@fraiseql.query(sql_source="v_post", entity_type="Post")
def posts(
    first: int | None = None,
    after: str | None = None,
    last: int | None = None,
    before: str | None = None,
) -> list[Post]:
    """Paginate posts using Relay cursor pagination."""
```

This generates `PostConnection`, `PostEdge`, and `PageInfo` types automatically.

### Field-Level Authorization

```python
@fraiseql.type
class User:
    id: str
    name: str
    # Requires 'admin:read' scope — query fails if missing
    internal_notes: Annotated[str, fraiseql.field(requires_scope="admin:read")]
    # Returns null if user lacks 'hr:view_salary' scope
    salary: Annotated[float, fraiseql.field(
        requires_scope="hr:view_salary",
        on_deny="mask",
    )]
```

### JWT Claim Injection

Inject JWT claims as SQL parameters — useful for row-level security:

```python
@fraiseql.query(
    sql_source="v_document",
    entity_type="Document",
    inject={"tenant_id": "jwt:org_id"},  # injects JWT "org_id" claim as $tenant_id
)
def documents(status: str | None = None) -> list[Document]:
    """List documents for the current user's organization."""
```

The SQL view receives `$tenant_id` as a parameter, enabling database-level tenant isolation.

The key is matched against the view: a column of that name is compared natively; otherwise
the server filters on `data->>'tenant_id'`. A query argument is matched the same way, by
the snake_case form of its GraphQL name (`customerId` filters the `customer_id` column, or
`data->>'customer_id'`). `compile --database` refuses a key or argument the view can
provide neither way — no such column, and none of the sampled `data` rows carries the key —
because that predicate is false for every row and every caller would get an empty list. An
empty view cannot be checked and is reported as a warning. Without `--database` the
compiler cannot see the view, so this check needs it.

The type's documents are scoped by the same key wherever another view embeds them
(`{ orders { customer { name } } }`) or a write returns them, and a filter through the
relation (`orders(where: {customer: …})`) reads only the related rows the caller may read.
There the key is read off the embedded document, so **the type must publish it as a field**
(`tenant_id: ID` on `Customer`): a type scoped by a key it does not publish cannot be
embedded, and the read is refused naming it, unless the parent declares the relationship to
read it through. A native column and the document key of the same name must therefore hold
the same value (#1579): `compile --database` compares them over sampled rows and refuses a
view where they differ. Build the key from the column
(`jsonb_build_object('tenant_id', tenant_id, …)`) and they always agree.

#### Embedding a scoped type

A type whose own query carries `inject` is a **scoped type**. Embedded in another type's
view, its rows are stored inside that type's documents and reach every reader of them, so
the compiler refuses the schema, naming the field, the embedded type and the key:

```python
@fraiseql.type(sql_source="v_order")
class Order:
    id: ID
    lines: list[OrderLine]  # refused: `orderLines` is scoped by `tenant_id`
```

There are two ways out. Read the rows through a query of their own and drop the field, or,
when the type that holds the field is scoped by the same key, say so on the field:

```python
@fraiseql.type(sql_source="v_order")
class Order:
    id: ID
    lines: Annotated[list[OrderLine], fraiseql.field(scoped_like_parent=True)]
```

```typescript
{ name: "lines", type: "[OrderLine!]", nullable: false, scopedLikeParent: true }
```

```toml
# fraiseql.toml
[types.Order]
sql_source = "v_order"
fields.id = { type = "ID" }
fields.lines = { type = "[OrderLine]", scoped_like_parent = true }
```

The declaration is checked, never inferred. It compiles only where **every** query that
reads the holding type's view carries each `inject` column of the embedded type, from the
same source (the same claim): one unscoped `order(id)` beside a scoped `orders` is refused,
naming that query. A field under a type that has no view of its own (a value object) is in
the document of whichever type embeds that object, and each of those must bear the
declaration out. A type no query returns, served by a subscription or as a federation
entity, is held to the `inject_params` it declares on itself. A declaration on a field that
embeds no scoped type is refused too, so it cannot outlive the scope it was written for.

What this does not change:

- The rows are still filtered when they are read, on the key the embedded documents carry,
  as described above. The declaration states that the schema is scoped consistently; the
  data is checked by `compile --database` (below). Build the key into the embedded
  documents from the same column.
- A mutation's result type is not a served document: its SQL function builds it for the
  caller, and it may carry a scoped entity undeclared.
- Only `inject` is visible to the compiler. A type scoped solely by a row-security policy
  installed on the server is not covered by this check.

`compile --database` checks the data too. For each declared field, it samples up to 1000
rows of every view a query reads the holding document from, finds the embedded documents
at each place the document holds the field, and refuses the compile when one of them lacks
the scope key (or holds it as `null`), or holds another value than its row: the nested level
would be refused or empty, or the documents filtered out of their own parent. The row's
value is its native column when the view has one, its own document's key otherwise; a row
with no value is served to nobody and is skipped. The values are compared as JSON, exactly as
the server filters the nested level, so a key stored as `"5"` under a row whose column holds
`5` fails here because it fails when it is read. Findings name the type, the field, the key,
the row's column and counts, never a sampled value. An empty view is a warning. A document that holds
declared fields at more than 64 places is checked at the first 64, and the rest are counted
in a warning. A type no query returns has no view to sample and is not checked.

`compile --database` also warns when an `Int`, a signed 32-bit integer, is wider in the
database. Sampled documents holding an `Int` field outside that range, at the root or
embedded, are counted: a response refuses each value as a field error. An `Int` argument
that filters a `bigint` column is named too: a value of the column past 32 bits cannot be
passed to it. Both warnings name `BigInt`, a signed 64-bit integer served as the string of
its digits, and never quote a sampled value.

> **RLS + views: make `sql_source` views `security_invoker`.** If you enforce
> tenant isolation with PostgreSQL Row-Level Security, every `sql_source` view MUST
> be created `WITH (security_invoker = true)`:
>
> ```sql
> CREATE VIEW v_document WITH (security_invoker = true) AS SELECT … FROM tb_document;
> ```
>
> A *default* view runs with the view owner's privileges and **silently bypasses the
> querying role's RLS** — a cross-tenant leak on ordinary reads (and in mutation
> cascades, which read the same views). `security_invoker` runs the view as the
> caller so the base-table policy applies. `fraiseql doctor --against-db` warns when
> a `sql_source` view lacks `security_invoker` while the database uses RLS.

### Hierarchy filters (`ltree`)

A field holding an `ltree` path can be filtered by a node's **id**: `descendantOfId`
returns the rows whose path is under that node's path, `ancestorOfId` the rows whose path
is above it. The node's path is read from the hierarchy's table, which the field names:

```toml
# fraiseql.toml
[hierarchies.node]
table       = "app.tb_node"   # schema-qualified names are fine
path_column = "path"          # the ltree column; the node is looked up by its `id` (UUID)
```

```json
{ "name": "path", "type": "LTree", "hierarchy": "node" }
```

```graphql
{ items(where: { path: { descendantOfId: "6f1c…" } }) { name } }
```

A field that links an undeclared hierarchy is refused when the schema loads, and either
operator on a field with no `hierarchy` is refused when the query is parsed, naming what to
configure.

### Project-wide inject defaults

Rather than repeating `inject=` on every operation, declare defaults once in
`fraiseql.toml`. Every query and mutation is then scoped unless it opts out, which is the
fail-closed shape: a new query is scoped, rather than unscoped until someone remembers.

```toml
# fraiseql.toml
[inject_defaults]
tenant_id = "jwt:tenant_id"     # queries and mutations

[inject_defaults.queries]
read_scope = "jwt:scope"        # queries only

[inject_defaults.mutations]
user_id = "jwt:sub"             # mutations only
```

How a default lands on an operation:

- An operation that declares the parameter itself keeps its own source.
- An operation that already injects the **same source under another name** gets nothing
  added. A mutation whose function takes the tenant as `p_tenant_id` already receives it,
  and a second argument would only break the function's arity.
- An operation opts out next to itself, for global reference data that has no tenant to
  filter on:

  ```python
  @fraiseql.query(sql_source="v_country", exclude_inject_defaults=["tenant_id"])
  def countries() -> list[Country]: ...
  ```

  An exclusion must name a default that would otherwise apply, and must not also be
  declared in `inject=`; either mistake is a compile error.

`compile --database` checks that every mutation function takes the arguments its defaults
add. A default that does not fit is reported once, naming the default and every mutation
it does not fit, with the two ways out (exclude it there, or move it from the base table
to `[inject_defaults.queries]`).

The SDK config loaders read the same section. When the schema document also carries
`inject_defaults` (emitted by an SDK from this file), the two must agree, or the compile
is refused.

### Cache Invalidation

```python
@fraiseql.mutation(
    sql_source="fn_update_post",
    operation="update",
    invalidates=["v_post", "v_post_summary"],  # clears these views from cache
)
def update_post(id: str, title: str | None = None) -> Post:
    """Update a post and invalidate related caches."""
```

---

## Troubleshooting

### `ValueError: sql_source is not a valid SQL identifier`

The `sql_source` parameter only accepts ASCII letters, digits, underscores, and an
optional schema prefix. Spaces, hyphens, and SQL keywords are rejected:

```python
# ❌ Wrong
@fraiseql.query(sql_source="my-view")

# ✅ Correct
@fraiseql.query(sql_source="v_my_view")
@fraiseql.query(sql_source="public.v_my_view")
```

### `ScopeValidationError: requires_scope format is invalid`

Scopes must follow the `namespace:resource` format:

```python
# ❌ Wrong
fraiseql.field(requires_scope="readUserSalary")

# ✅ Correct
fraiseql.field(requires_scope="read:User.salary")
fraiseql.field(requires_scope="hr:view_pii")
```

### `on_deny has no effect without requires_scope`

`on_deny` only applies when `requires_scope` is also set:

```python
# ❌ Wrong
fraiseql.field(on_deny="mask")

# ✅ Correct
fraiseql.field(requires_scope="hr:view_pii", on_deny="mask")
```

### Compilation errors: `unknown type 'MyType'`

Ensure all types referenced in queries/mutations are defined with `@fraiseql.type`
before running `fraiseql compile`. The compiler resolves all cross-references and
reports missing types with their location.

### Schema format version mismatch at runtime

If the server logs:
```text
Schema format version mismatch: compiled schema has version X, but this runtime expects version Y.
```

Recompile your schema with the matching `fraiseql-cli` version:

```bash
pip install --upgrade fraiseql
fraiseql compile schema.json
```
