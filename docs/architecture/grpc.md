# gRPC Transport (Preview)

The `grpc` capability answers gRPC calls from the compiled schema's queries and
mutations, over a service described by a protobuf descriptor set you supply. Every call
runs on the same executor, with the same row policies and field rules, as a GraphQL
request.

**Preview.** It is behind the `grpc` Cargo feature, which no published artifact
compiles in, and **no server entry point mounts it**: neither the `fraiseql-server`
binary nor `fraiseql run` serves gRPC, even when it is compiled in and enabled, and
`/health` reports the enabled capability `started: false` rather than a transport
nobody can reach. An
embedder can mount the service itself (below). See the
[feature compatibility matrix](../features-compatibility-matrix.md) for what Preview
and Source mean.

## Configuration

```toml
# fraiseql.toml
[grpc]
enabled = true
descriptor_path = "proto/service.binpb"   # required when enabled
reflection = true                         # the default
stream_batch_size = 500                   # the default
```

| Key | Default | Meaning |
|-----|---------|---------|
| `enabled` | `false` | Writes `grpc_config` into the compiled schema |
| `descriptor_path` | none | A `FileDescriptorSet` (`protoc --descriptor_set_out`); an empty path is refused at compile time |
| `reflection` | `true` | The service keeps the descriptor bytes for a reflection service |
| `stream_batch_size` | `500` | Rows per batch on a server-streaming call; `0` is refused at compile time |

The methods of the descriptor set are the served surface: to leave a type out of gRPC,
leave its methods out of the `.proto` you build the set from, or gate the operation with
`requires_role`. The former `include_types` and `exclude_types` keys never restricted the
service and are refused by name, in `fraiseql.toml`, in a schema document, and in a
compiled schema a server loads.

A server built without the `grpc` feature refuses a compiled schema whose `grpc_config`
is enabled, at boot, naming the feature.

## How calls map to operations

The first service in the descriptor set is served. Each of its methods is matched to an
operation by name:

| Method | Operation |
|--------|-----------|
| `Get<Type>` | the single-item query, e.g. `GetUser` → `user` |
| `List<Types>` | the list query, e.g. `ListUsers` → `users`; a server-streaming method streams it in `stream_batch_size` batches, from one SQL statement and one snapshot |
| anything else | the mutation of the same name, first letter lowered: `CreateUser` → `createUser` |

A method with no matching operation is skipped and answers `UNIMPLEMENTED`; so is a
function-backed query. Column values are encoded into the response message by type:
text, numbers and booleans directly; temporal values, JSON and UUIDs as strings; a
`NULL` leaves the field unset.

## The row view

A read selects from `vr_<sql_source>`, a view the project writes with one column per
scalar field, named as the field. Each cell is read by its column's own PostgreSQL type:
a `timestamptz` is written with its offset (`2024-01-15T10:00:00+00:00`), a `timestamp`
without one (`2024-01-15T10:00:00`), a `date` as `2024-01-15`, and a `text` column as it
is stored.

The view has no `data` document, so a read's filter (the request's fields) and the row
policy's predicate compare each field on its column, every value bound as a parameter of a
statement prepared once per connection. An `ID` is compared as its text, so its column may
be a `uuid`, an integer or a text. A row read filters a scalar field of its type with a
comparison (`eq`, `neq`, `gt`, `gte`, `lt`, `lte`), `in`, `nin` or a null test. Any other
filter (another operator, a nested field, a period flag, a localized or accent-insensitive
field, a field the type does not declare) is refused with `UNIMPLEMENTED` before any SQL
runs, naming the field. A row policy reads the same columns, so each field it compares must
be a scalar field of the type.

A `DateTime`, `LocalDateTime`, `Date` or `Time` field is a proto `string` carrying its
scalar's format, as GraphQL and REST serve it (see
[temporal values](../features/temporal-values.md)). A value outside that format refuses the
read with `INTERNAL`, naming the field and the kind of value stored, in the words GraphQL
uses, on a unary and a streaming call alike. It is never rewritten: a `DateTime` stored
without an offset is not read in any time zone. Give each such column the type its scalar
reads: `timestamptz` for a `DateTime`, `timestamp` for a `LocalDateTime`, or the document's
text (`data->>'at'`). A cast in the view such as `(data->>'at')::timestamptz` reads an
offset-less text in the session's time zone before the server sees it, and its output is a
valid value: `compile --database` and `doctor --against-db` warn on such a cast in the row
view, naming the view and the key (see
[temporal values](../features/temporal-values.md#where-a-served-value-is-checked)).

An `ID` field is a proto `string` too, read as text whatever its column holds: a string is
served as stored, an integer as its decimal text (`7` as `"7"`), as GraphQL serves them, and
any other kind (a fraction, a Boolean) refuses the read in GraphQL's words. A `UUID` field is
a `string` carrying the UUID's text.

The server refuses to start with a descriptor declaring one of those fields as anything but
a single `string`, naming the field and what to declare. A `google.protobuf.Timestamp` is an
instant, which a `LocalDateTime`, a `Date` or a `Time` is not; an integer field cannot carry
an `ID` that is not one.

A value of a kind its proto field cannot carry (a number at a `string`, a string at an
`int32`) refuses the read with `INTERNAL`, naming the field and its declared kind, never the
value.

A `BigInt` field reads its column as a proto `int64`, every digit a `bigint` holds, past
the 2^53 a JSON number holds exactly. Declare it `int64`.

A `Decimal` column carries the exact digits the database stored, scale included (`1.50`).
Declare its field as a `string`, or as a decimal message with a `string value` field, the
`google.type.Decimal` shape:

```proto
message Decimal { string value = 1; }
message Order { Decimal total = 1; }
```

A `Decimal` declared as a `double`, a `float` or an integer would lose its scale and any
digit past the seventeenth, so the server refuses to start with that descriptor, naming the
field.

A `NUMERIC` can also hold `NaN`, `Infinity` and `-Infinity`. A `string` field carries them
as that text. A decimal message has no form for them, as `google.type.Decimal` defines none,
so a read that meets one is refused with an error naming the field and the value, on a
unary and a streaming call alike
([#1819](https://github.com/fraiseql/fraiseql/issues/1819)). Declare the field `string` to
receive them.

## Authentication and errors

A call carries `authorization: Bearer <jwt>` metadata, checked by the server's OIDC
validator (`[auth]`). A missing or invalid token answers `UNAUTHENTICATED`; a revoked
one is refused when the embedder passes the server's revocation store. Identity
enrichment failures answer `PERMISSION_DENIED` or `UNAVAILABLE`, and the per-user (or,
unauthenticated, per-IP) rate limit answers `RESOURCE_EXHAUSTED`.

Errors map to status codes as follows, with sanitized messages:

| Engine error | gRPC status |
|--------------|-------------|
| validation | `INVALID_ARGUMENT` |
| unsupported | `UNIMPLEMENTED` |
| authorization, a [refusal written in SQL](../features/sql-refusals.md) | `PERMISSION_DENIED` |
| service unavailable | `UNAVAILABLE` |
| cost, rate limit, response size, storage quota | `RESOURCE_EXHAUSTED` |
| anything else | `INTERNAL` |

A server-streaming call refused before its first message answers with the same code, in
its one trailers frame. A refusal written in SQL names its identifier in the metadata
`x-fraiseql-identifier`, on a unary response and in a stream's trailers.

A refusal that names a wait (the rate limit, or a spent per-minute cost window) carries
it as `retry-after-ms` metadata: the wait HTTP sends in `Retry-After`, in milliseconds.
A refusal that names no wait, such as the per-request cost ceiling, carries none.

## Mounting it as an embedder

`fraiseql_server::routes::grpc::GrpcServiceBuilder` builds the tonic service (and the
reflection descriptor bytes) for an executor, from the schema it serves its clients:
`GrpcServiceBuilder::new(executor, identity, error_sanitizer, tenancy)` (`identity` under
the `auth` feature), then the optional `.oidc_validator(..)`, `.rate_limiter(..)`,
`.revocation(..)` and `.cost_budgets(..)`, then `.build()`, which returns `None` when gRPC
is not enabled. Three things are the embedder's to get right:

- **Revocation.** Pass the store the HTTP transports check with `.revocation(..)`;
  without it, a revoked token keeps working over gRPC until it expires.
- **Tenancy.** The service answers every caller from the one executor it is given; it
  does not dispatch tenants ([#1550](https://github.com/fraiseql/fraiseql/issues/1550)).
  `tenancy` states whether the deployment runs the tenancy runtime (`[tenancy.runtime]`):
  `GrpcTenancy::Single` or `GrpcTenancy::Runtime`, and `.build()` refuses `Runtime`. It
  also refuses a registry lent with `.cost_budgets(..)` that a server's state dispatches
  tenants through, and a service built before its registry was installed refuses each
  call from then on with `FAILED_PRECONDITION`, before anything is read. The builder sees
  only what it is given: a deployment that runs the tenancy runtime, states `Single` and
  lends no registry is not detected, and its service answers every tenant from the one
  executor.
- **Cost budgets.** `per_request_max` applies to every call. Lend a tenant registry with
  `.cost_budgets(..)` to charge a call to the per-tenant budgets of its authenticated
  principal's `tenant_id` claim: a read and a stream once, before the database is asked,
  and a mutation before it writes. `.build()` refuses when the schema sets
  `[security.cost_budget] per_tenant_per_minute_default` and no registry is lent. The
  registry is one the embedder builds and fills for the service, never the one a server's
  state dispatches tenants through. See
  [GraphQL complexity limits](../security/graphql-complexity-limits.md#grpc).

## See also

- The `grpc` capability fixture, `crates/fraiseql-server/tests/capabilities/grpc/`: a
  descriptor set and schema that enable gRPC, and the `/health` report that it is
  configured and not started.
- [GraphQL complexity limits](../security/graphql-complexity-limits.md), which apply to
  gRPC reads as to GraphQL.
