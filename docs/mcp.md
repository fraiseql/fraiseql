# MCP (Model Context Protocol) Integration

FraiseQL includes built-in support for the [Model Context Protocol](https://modelcontextprotocol.io/) (MCP), an open standard that lets AI assistants and LLM-based tools interact with external systems through a uniform interface. When MCP is enabled, FraiseQL exposes its compiled GraphQL queries and mutations as MCP tools, allowing AI clients such as Claude Desktop, Claude Code, or Cursor to read and write your database using the same schema you already defined.

## Enabling MCP

MCP support is compiled behind the `mcp` Cargo feature flag of `fraiseql-server`. It is
not in the crate's default feature set. The `fraiseql-server` binary in the `-full` release
archive and the `server-platform` Docker image are built with it; the lean release binary
and the `server` image are not.
`mcp` enables `auth`, because the session state below is `fraiseql-auth`'s store.

### 1. Build with the `mcp` feature

```bash
cargo build --release -p fraiseql-server --features mcp
```

### 2. Enable MCP in `fraiseql.toml`

Add an `[mcp]` section to your project configuration and recompile the schema:

```toml
# fraiseql.toml
[mcp]
enabled = true
```

The section is read in both workflows: in a TOML schema, and in the `fraiseql.toml` beside
an SDK's `schema.json`. A `schema.json` that carries its own `mcp_config` must agree with
`[mcp]`; the compile refuses a disagreement and names the key.

Then recompile so the MCP configuration is embedded in the compiled schema:

```bash
fraiseql-cli compile fraiseql.toml -o schema.compiled.json
```

### 3. Launch in stdio mode

MCP stdio mode is activated by setting the `FRAISEQL_MCP_STDIO` environment variable (any value). It is the only switch for stdio: the `[mcp] transport` key does not start it. When this variable is present, the server reads JSON-RPC requests from **stdin** and writes responses to **stdout** instead of starting its normal HTTP listener.

```bash
FRAISEQL_MCP_STDIO=1 fraiseql-server
```

All standard server configuration still applies (database URL, schema path, etc.). The only difference is the transport layer: stdio replaces HTTP. It starts the same background work the HTTP server starts (the observers, `cron:` functions, sources, mailbox pollers and the change-log drain), so a stdio server can be a deployment's only process; next to an HTTP server of the same deployment, each scheduled firing and each dispatched row still runs once. It reloads its schema on `SIGUSR1`. The tool list a client sees is the one at boot: a stdio session lasts as long as the process, and a reloaded schema answers the tools it already lists.

## Configuring AI Tools

### Claude Code

Add the following to your Claude Code MCP settings (`.mcp.json` in the project root, or `~/.claude/mcp.json` globally):

```json
{
  "mcpServers": {
    "fraiseql": {
      "command": "fraiseql-server",
      "env": {
        "FRAISEQL_MCP_STDIO": "1",
        "DATABASE_URL": "postgres://user:pass@localhost:5432/mydb",
        "FRAISEQL_SCHEMA_PATH": "./schema.compiled.json"
      }
    }
  }
}
```

### Cursor

In Cursor settings, add an MCP server entry:

```json
{
  "mcpServers": {
    "fraiseql": {
      "command": "fraiseql-server",
      "env": {
        "FRAISEQL_MCP_STDIO": "1",
        "DATABASE_URL": "postgres://user:pass@localhost:5432/mydb",
        "FRAISEQL_SCHEMA_PATH": "./schema.compiled.json"
      }
    }
  }
}
```

### Claude Desktop

In Claude Desktop's `claude_desktop_config.json`:

```json
{
  "mcpServers": {
    "fraiseql": {
      "command": "fraiseql-server",
      "env": {
        "FRAISEQL_MCP_STDIO": "1",
        "DATABASE_URL": "postgres://user:pass@localhost:5432/mydb",
        "FRAISEQL_SCHEMA_PATH": "./schema.compiled.json"
      }
    }
  }
}
```

## Available Tools

Every query and mutation in your compiled schema is exposed as an MCP tool, subject to `include`, `exclude` and `read_only`. The tool name is the operation's GraphQL name (camelCased under the default naming convention). The input schema is the operation's declared arguments plus, for a query, the auto-wired `where`, `orderBy`, `limit` and `offset` arguments its `auto_params` enable. The description is the operation's own description, or `Query: <name>` / `Mutation: <name>` when it has none.

For example, given this schema:

```python
@fraiseql.type
class User:
    id: int
    name: str
    email: str

@fraiseql.query(sql_source="v_user")
def users(limit: int = 10) -> list[User]:
    """Fetches user records."""

@fraiseql.mutation(sql_source="fn_create_user", operation="CREATE")
def create_user(name: str, email: str) -> User:
    """Creates a new user."""
```

The following MCP tools are registered:

| Tool name | Type | Arguments | Description |
|-----------|------|-----------|-------------|
| `users` | Query | `limit` (integer, optional), plus the auto-wired `where`, `orderBy`, `offset` (optional) | Fetches user records |
| `createUser` | Mutation | `name` (string, required), `email` (string, required) | Creates a new user |

When an AI client calls a tool, FraiseQL builds a GraphQL query from the tool name and arguments, executes it through the standard query pipeline (including RLS, caching, and validation), and returns the JSON result.

### How tool calls work internally

1. The MCP client sends a `tools/call` JSON-RPC request with the tool name and arguments.
2. FraiseQL resolves the tool name against the advertised tool list — the same list `tools/list` returns, after `include`/`exclude`/`read_only`. A name that is not on it is refused here.
3. FraiseQL constructs a GraphQL operation whose values travel as variables: `query ($limit: Int) { users(limit: $limit) { id name email } }` with `{"limit": 10}`. Argument *names* must be ones the operation declares; anything else is refused. The selection is the caller's: every leaf field of the return type the caller may read, and for a union or an interface `__typename` plus each member's (or implementor's) readable fields under an inline fragment. A `requires_scope` field is selected only for a caller holding the scope (a masked one is left out rather than returned as `null`), and an `authorize` field only for an authenticated caller when a field authorizer is configured, so a call is never refused for a field the agent did not ask for. A tool whose result has such fields says so in its description, without naming them.
4. The caller's tenant is resolved (JWT claim, `X-Tenant-ID`, or `Host`) and the operation is executed on that tenant's `Executor`, applying all security rules.
5. The JSON result is returned as an MCP text content block. Execution errors pass through the configured error sanitizer first, and are returned as `{"errors": [...]}`, each error as `/graphql` renders it.

## Resources and Prompts

Alongside tools, the server advertises two discovery surfaces (#967). Both are
derived from the **same** exposed set `tools/list` uses, so `include`, `exclude`
and `read_only` govern all three at once — an operation you withheld is not
advertised, described, or readable.

### Resources — `fraiseql://query/{name}`

Every exposed **query** is a readable Resource. Mutations are not: `resources/read`
is a read verb in every MCP client, and a mutation behind it would be a write
under a verb that promises otherwise.

```text
resources/list  → [{ "uri": "fraiseql://query/users", "name": "users",
                     "description": "Fetches user records",
                     "mimeType": "application/json" }, …]
resources/read  → { "contents": [{ "uri": "…", "text": "<the query's JSON result>" }] }
```

**Reading a Resource runs the same operation, through the same path, as calling
its tool.** `read_resource` delegates to the tool seam rather than executing on
its own, so authentication, tenant resolution, the concurrency and per-second
quotas, RLS, `requires_role`, `requires_actor` and the field gates are the tool
path's — not a second copy that could drift. There is one execution path, which
is why RLS parity here is structural rather than asserted.

A refused read is a **protocol error**, never a successful read whose body says
"access denied": `resources/read` has no error flag, so returning the refusal as
content would hand a client a success it did not get.

Queries whose return type declares a vector field additionally publish a
`similarity-search` **resource template**, so a RAG client can discover that the
operation takes an embedding rather than inferring it from the tool's JSON
schema. The template is a discovery aid — its URI resolves through the same
`read_resource`.

### Prompts

Every exposed operation — queries **and** mutations — is advertised as a Prompt:
the operation's own `description` rendered as an instruction, with one argument
per operation argument and required-ness taken from nullability.

```text
prompts/list → [{ "name": "createUser", "description": "Creates a new user",
                  "arguments": [{ "name": "name", "required": true }, …] }, …]
prompts/get  → the instruction, with the supplied arguments substituted
```

Mutations are included here even though they are excluded from Resources, because
a prompt is a sentence and getting one changes nothing. Whether the agent may then
*call* the operation is the tool allowlist's decision — and if you set
`read_only = true`, the mutation is not in the exposed set at all, so it is not
described either.

`prompts/get` touches no database and needs no identity.

## Session continuity

With `[mcp] session_state = true` and a configured `[session_state]` backend, an
authenticated agent's tool calls accumulate into a thread, and every result
carries that thread back in `_meta`:

```jsonc
"_meta": { "fraiseql/session": {
  "threadId": "the client's mcp-session-id",
  "calls": [{ "tool": "users", "arguments": ["limit"], "at": "…" }, …]
}}
```

`_meta` rather than the content block, because the content is the operation's
answer — an agent parsing a query result should not have to strip the server's
bookkeeping out of it first.

Only the tool **name** and the argument **names** are recorded, never argument
values. An argument may be a customer identifier, a search term or an embedding;
the thread exists so an agent can see the shape of what it has done, and copying
values into a second durable store is a data-retention decision nobody made. A
thread remembers its most recent 20 calls.

Only calls that happened are recorded: a refused or failed call did nothing, and
a thread that logged it would tell the agent it had already done work it has not.

### What the thread is keyed on

rmcp's streamable-HTTP transport surfaces a session in the `mcp-session-id`
header. **That header is client-controlled**, so it is deliberately *not* the key.
The store is two-level, and the two levels come from different places:

| Level | Source |
|---|---|
| `session_id` | UUIDv5 over the **authenticated** `user_id`. Nothing the client sends contributes. |
| `thread_id` | the client's `mcp-session-id`, verbatim |

A client therefore partitions its **own** threads freely and can address nothing
else — reaching another principal's thread would require producing their token
subject, which is not a header. Two callers sending the identical
`mcp-session-id` get entirely separate histories.

The derivation is a pure function of the principal, so a thread survives a server
restart.

### When continuity is simply off

- `[mcp] session_state = false` (the default) — nothing is read or written, and no `_meta` is attached. This is opt-in because it writes to a durable store on every authenticated call and makes one call's result depend on the ones before it.
- No `[session_state]` backend configured.
- **An unauthenticated caller** — there is no principal to scope a thread to, and one unscoped thread shared by every anonymous caller is worse than no continuity.
- **No `mcp-session-id`** — including the stdio transport, which carries no headers. The caller has not asked for a thread, and inventing an id would start writing state nobody requested.

A store read or write that fails is logged and the tool call still succeeds:
continuity is an aid, and a store hiccup must not turn a working query into an
error — nor report an error for a database write that did happen.

## Configuration Reference

All MCP settings live under `[mcp]` in `fraiseql.toml`:

```toml
# fraiseql.toml
[mcp]
# Enable MCP server endpoint (default: false).
enabled = true

# Transport: "http" (default), "stdio" or "both". The HTTP endpoint is mounted
# only for "http" and "both". Stdio mode is started by FRAISEQL_MCP_STDIO=1 alone,
# whatever this key says; the process then serves stdio and no HTTP listener.
transport = "stdio"

# HTTP path for the MCP endpoint, used when transport includes "http" (default: "/mcp").
path = "/mcp"

# Require authentication for MCP requests (default: true).
require_auth = true

# Whitelist of query/mutation names to expose as tools (default: [] = all).
# When non-empty, only the listed operations are registered as MCP tools.
include = ["users", "getUserById"]

# Blacklist of query/mutation names to hide (default: []).
# These operations are never exposed, even if they match the include list.
exclude = ["deleteAllUsers", "dangerousReset"]

# Never expose any mutation as a tool, whatever `include` says (default: false).
# See "Prefer read_only = true" under Limitations.
read_only = true

# Keep per-thread working state across an agent's tool calls (default: false).
# Requires an authenticated caller and a configured [session_state] backend.
# See "Session continuity" above for what the thread is keyed on — and why it
# is not keyed on the client-controlled `mcp-session-id` header.
session_state = true
```

### Filtering exposed tools

Use `include` and `exclude` to control which operations are reachable as MCP tools:

- **Both empty** (default): all queries and mutations are exposed.
- **`include` non-empty**: only the listed operations are exposed.
- **`exclude` non-empty**: the listed operations are hidden; everything else is exposed.
- **Both non-empty**: an operation must be in `include` AND not in `exclude` to be exposed.

The names in these lists are the names tools are **advertised** under, which under
`naming_convention = "camelCase"` (the compiler default) are the camelCased ones —
`listUsers`, not `list_users`. The raw compiled name is not an alias and does not
reach the operation.

Filtering is enforced where the call executes, not only where the tool list is
built: naming a withheld operation directly in `tools/call` is refused, and the
refusal is the same "unknown tool" answer a genuinely nonexistent name gets, so it
cannot be used to probe for hidden operations.

This is useful for hiding administrative mutations from AI clients while still exposing read queries.

### Authentication

MCP accepts the same Bearer tokens as `/graphql`: an external OIDC provider's
(`[auth]`) or the sessions the server's own issuer mints (`[auth_issuer]`). With
`require_auth = true` (the default) and neither configured, the HTTP endpoint
refuses to mount, loudly. A validated
token becomes the same security context `/graphql` builds — the claim named by
`[tenancy] tenant_claim` (default `tenant_id`) resolves the tenant, custom
claims feed RLS session variables, and the #390
actor classification is derived — so an MCP call is authorized exactly like a
GraphQL request, by construction.

With `require_auth = true` every request to the endpoint needs a credential that
resolves (a Bearer token, a static API key or a service-account secret), whatever its
method: `initialize`, `tools/list`, `resources/list`, the event stream and the rest are
answered `401` with `WWW-Authenticate: Bearer` without one, before any session is
opened. An expired, invalid or ended token, or an unknown API key, is refused with the
same words `/graphql` uses. The tool call itself still resolves the caller in full,
subject enrichment included.

With `require_auth = false` (development only) no credential is asked for, but on a
deployment with `[auth]` or `[auth_issuer]` a bearer token sent is still validated. There,
as on every door that validates bearer tokens, an `Authorization` header that is not a
bearer credential (another scheme, an empty credential, a byte outside visible ASCII) is
answered `401` with `Invalid Authorization header format` and the challenge
`Bearer error="invalid_request"`, whatever the method, and recorded once as an
`auth_failure`: it is never read as no credential. A deployment with neither reads no
`Authorization` header, as `/graphql` without `[auth]` does.

The `Host` header follows the same switch. With `require_auth = true` the endpoint
answers any `Host`, so it works behind the deployment's own hostname and a tenant's
domain. With `require_auth = false` (development only) it answers only `localhost`,
`127.0.0.1` and `::1` and refuses any other `Host` with 403. That stops a web page
from reaching an unauthenticated local server through DNS rebinding.

Under `[tenancy.runtime]`, an anonymous tool call that names no tenant is answered by
the default tenant only on one of `default_hosts`. On any other host the call is refused
as a tool error, as a call refused for its tenant is
([A host no tenant is served on](operations/tenant-registry.md#a-host-no-tenant-is-served-on)).

### Behaviour hints (tool annotations)

Every advertised tool carries MCP `annotations` so agent clients can behave
appropriately without guessing:

- **Queries**: `readOnlyHint: true`, `openWorldHint: false`.
- **Mutations**: `readOnlyHint: false`, `destructiveHint: true`,
  `idempotentHint: false` — deliberately conservative (the schema cannot prove
  a backing function is additive-only or idempotent), so a well-behaved client
  asks for confirmation before invoking a write.

### Audit trail

An MCP-originated mutation's change-log row (`core.tb_entity_change_log`) is
tagged `extra_metadata.transport = "mcp"`, alongside the #390 actor columns —
so "everything AI agents wrote through MCP" is one query:

```sql
SELECT created_at, object_type, modification_type, object_id, actor_type
FROM core.v_entity_change_log
WHERE extra_metadata->>'transport' = 'mcp'
ORDER BY created_at DESC;
```

The tag is stamped server-side from the transport itself (a framework-reserved
security-context attribute the extractor strips from token claims), so a caller
cannot forge or suppress it.

### Tenancy and errors

An MCP tool call goes through the same per-tenant dispatch as `/graphql`. An
authenticated caller is served the tenant its token names in the schema's tenant claim
(`[tenancy] tenant_claim`, default `tenant_id`); an `X-Tenant-ID` or `Host`
header may only agree with it, and one naming another tenant, or sent with a token that
names none, is refused. An anonymous caller is addressed by `X-Tenant-ID`, then `Host`.
An unregistered key is refused rather than served from the default executor, a suspended
tenant is refused, and the tenant's concurrency and per-second quotas apply. The stdio
transport carries no headers, so there the token is the only source.

Execution errors are passed through the configured
`[security.error_sanitization]` sanitizer before reaching the client, so a database
fault does not hand an AI agent internal relation names or SQLSTATE codes. The error
result's text is the JSON `{"errors": [...]}`, each error as `/graphql` renders it, with
its `code` and `extensions`: a [refusal written in SQL](features/sql-refusals.md) names
its `extensions.identifier`.

## Limitations

- **One transport per process.** `transport = "http"` (default) or `"both"` mounts the HTTP endpoint; `"stdio"` does not. Setting `FRAISEQL_MCP_STDIO=1` switches the process to stdio. HTTP and stdio cannot serve simultaneously in a single process, so `"both"` behaves like `"http"`.
- **Prefer `read_only = true`.** Set `[mcp] read_only = true` unless you deliberately
  expose write operations — it guarantees **no mutation is ever exposed as an MCP tool**,
  regardless of `include`/`exclude`, and (critically) a mutation added to the schema later
  is not silently exposed to AI callers. `read_only` wins over `include` (fail-closed;
  a load-time warning is logged if `include` names a mutation under `read_only`). Using
  `exclude` alone is a footgun: every future write op must be remembered, and a forgotten
  one is exposed. RLS and authentication still apply, but AI-initiated writes carry
  inherent risk, so default to read-only.
- **No streaming.** MCP tool results are returned as a single JSON text block. Large result sets should be paginated using query arguments (`limit`/`offset`).
- **Feature flag required.** MCP support is not in `fraiseql-server`'s default features. Build with `--features mcp`, or use the `-full` release archive or the `server-platform` image, which include it.
- **Single session.** The stdio transport serves one MCP client at a time. For multi-client scenarios, run separate server processes.
- **Tenant cost budgets do not apply to MCP.** An MCP document's shape is fixed by the schema, so its estimated cost is constant per tool and the check would meter nothing — it would either always pass or permanently disable that tool. Volume is bounded by the tenant's concurrency permit and per-second limiter, which do apply, and the schema-wide `[security.cost_budget] per_request_max` is enforced inside the executor for MCP as for every transport.
