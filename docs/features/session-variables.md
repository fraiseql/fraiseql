# Session variables (`[session_variables]`)

Session variables give your SQL per-request values. Before each statement, FraiseQL sets
each declared variable transaction-locally (`set_config(name, value, true)`), so views,
functions and row-level security policies read it with `current_setting(name, true)`.

```toml
# fraiseql.toml
[[session_variables.variables]]
name   = "app.tenant_id"
source = "jwt"
claim  = "tenant_id"

[[session_variables.variables]]
name   = "app.region"
source = "header"
header = "x-region"

[[session_variables.variables]]
name   = "app.flavor"
source = "literal"
value  = "vanilla"
```

## Sources

| `source` | Value | Without a principal |
|---|---|---|
| `jwt` | The named claim of the verified token. `sub` falls back to the user id and `tenant_id` to the tenant. A missing claim leaves the variable unset. | unset |
| `enrichment` | A field of the [enriched identity](../architecture/enriched-identity-rls.md), with no fallback. A missing field is an error. | unset |
| `header` | The named request header (gRPC: request metadata), matched case-insensitively. An absent header leaves the variable unset. | set |
| `literal` | The fixed `value`. | set |

An anonymous request gets its `header` and `literal` variables. `jwt` and `enrichment`
variables need a principal, so they stay unset.

## A header is client-controlled

Any client can send any header with any value. **Never use a `header` variable for
row-level security or tenant scoping.** Scope rows with a `jwt` or `enrichment` variable,
whose value comes from a verified token or from your database.

A `header` variable never names a header a credential is read from: `Authorization`,
`Proxy-Authorization`, `Cookie`, `X-API-Key`, or the header `[security.api_keys] header`
names, whether or not API keys are enabled. The names are compared case-insensitively, and
a schema that declares one does not load: `fraiseql compile`, server boot and reload, and
tenant registration refuse it, naming the variable and the header. Read such a value
through the principal or a claim (`source = "jwt"`) instead.

A tenant's requests are admitted by the server that serves it, so a tenant's schema is also
checked against that server: a `header` variable on the header that server reads an API key
from (its own `[security.api_keys] header`, when its API keys are enabled) is refused at
registration, and a stored tenant with one is held when the server boots, with the same
error.

The server refuses to boot when an RLS policy's `USING` or `WITH CHECK` expression calls
`current_setting` on a header-sourced variable, and names each such policy;
`fraiseql doctor --against-db` reports the same policies as failures. Both read the
expression PostgreSQL stores for the policy, in which the setting's name is matched
case-insensitively and whitespace or the optional second argument make no difference. They
do not see a policy that reads the variable only through a function it calls, or that
builds the variable's name from parts.

A header-sourced value is never read from a claim of the same name: the header and the
token's claims are different inputs. A request is refused, with a validation error, when a
header a variable reads:

- was sent more than once (values are never joined);
- is not valid UTF-8;
- is longer than 1024 bytes (values are never truncated).

## Transports

Each transport reads the headers once per request and runs the request in them: GraphQL
over HTTP (including SSE `@stream` continuation batches), REST, MCP, gRPC and async
operations, which store the headers at submission so the worker that executes the
operation later runs with them. Transports without request headers set no `header`
variables: the MCP stdio transport and Arrow Flight. The admin SQL console's RLS preview
has no request either, so its preview sets none. Subscriptions over `/ws` run no SQL per
event, so no session variable reaches them.

## Reads and writes

Reads and writes both carry the variables. A write also carries `fraiseql.started_at`
([mutation timing](mutation-timing.md)); a read also carries `fraiseql.locale`
([request locale](request-locale.md)). The `fraiseql.` namespace is the server's: a variable
declared in it (`fraiseql.locale`, `fraiseql.started_at`, or any other `fraiseql.` name, in
any case, since PostgreSQL resolves setting names case-insensitively) would overwrite the
server's own setting, so it is refused at compile and at load.

A variable sets a custom setting, never one of PostgreSQL's own: its name has the form
`prefix.name`, two or more parts joined by `.`, each starting with a letter or `_` and
continuing with letters, digits, `_` or `$` (ASCII). A name of another form, such as
`role` or `search_path`, is refused at compile and at load.

Variables are set in declaration order, so a name declared twice would take the later
declaration's value. A name declared twice, in any case spelling, is refused at load.
