# Functions Architecture

The `fraiseql-functions` crate provides a serverless functions runtime for
FraiseQL, enabling event-driven triggers, scheduled tasks, and custom logic
execution alongside the GraphQL engine.

## Overview

```text
Mutation → Observer Event → Trigger Registry → Function Execution
                                    ↓
                              Cron Scheduler → Periodic Function Execution
```

Functions are **not** part of the hot query path. They execute asynchronously in
response to mutation events or on a cron schedule.

## Components

### Trigger Registry

The `TriggerRegistry` maps mutation events to function handlers. When a mutation
completes, the observer pipeline checks the registry for matching triggers and
dispatches execution.

- Supports `before_mutation` and `after_mutation` hooks
- `BeforeMutationChain` allows ordered execution of pre-mutation logic; it is run by the engine at
  the mutation chokepoint, not by a transport — see [Before-Mutation
  Enforcement](#before-mutation-enforcement-1327)
- Triggers are registered at server startup from the compiled schema
- `after:capture` triggers (#366) fire on **externally-captured** writes (a
  third-party daemon / `psql` INSERT) via the change-log reader — the ingress dual
  of `after:mutation`; see [external-write-capture.md](./external-write-capture.md).
- `request:query` (#1329) and `request:mutation` (#1653) are the triggers that are
  **not events**: each names a capability, and the binding lives on the query or
  mutation that declares `function = "<name>"`. See [Answering a request from a
  function](#answering-a-request-from-a-function-1329) and [Answering a
  mutation](#answering-a-mutation-1653).

### Before-Mutation Enforcement (#1327)

`before:mutation` is the synchronous hook that can rewrite a mutation's input or
abort it, so it is where a validation or business rule goes. That makes it
**enforcement**, and the contract follows from that one word:

> Every route that executes a mutation runs its `before:mutation` chain, once per
> executed root field, in document order, immediately before that root writes, with
> the arguments the write will actually run with.

It is enforced in the engine, not in a transport: the chain is consulted from
`execute_mutation_impl` (`fraiseql-core`), the single point every mutation entry path
converges on — both GraphQL branches, `execute_mutation_as` (gRPC), and
`execute_mutation_with_security`, which is now where **both** REST write arms go,
authenticated and anonymous alike (#1352) — next to
`requires_role`, `requires_actor` (#966) and the operation `Authorizer` (#422), for
the same reason those live there. A transport cannot reach a write without passing
it, so a *new* route needs no wiring and cannot forget any.

The seam is [`BeforeMutationGate`](../../crates/fraiseql-core/src/security/mutation_gate.rs),
installed on the executor's `RuntimeConfig`. `fraiseql-server` implements it with
`FunctionChainGate`, which runs the compiled schema's chain; an embedder can install
its own rule engine instead, with or without functions compiled in.

**Why it moved.** Until #1327 the chain ran in the GraphQL handler, once per HTTP
request, keyed on `parse_query(…).root_field` and handed `request.variables`. Three
request shapes executed a mutation without running its chain:

| Bypass | Why it worked |
|---|---|
| `mutation { harmless(…) { id } guarded(…) { id } }` | the handler keyed on the **first** root; since #759 the executor runs every root serially, so `guarded` wrote after only `harmless`'s chain had run |
| `guarded(input: { … })` with no variables | the chain was handed `request.variables`, so an inline literal was invisible to it, and `Proceed(modified)` rewrote only variables |
| the REST write route | it dispatched `after:mutation` only; no before-chain existed on that path |

Each of the three is pinned by a test in
`runners/mutation/tests.rs::before_mutation_enforcement`, asserting the **write**
(whether the mutation's SQL function was called), not the response envelope.

**Semantics.**

- **Keyed on the field name, never the response alias.** Two roots calling the same mutation differ
  only by alias, so keying on the alias would run one chain twice and skip the other.
- **Resolved arguments.** The chain sees request variables merged with the root field's inline
  literals, nested `$var` references already substituted — the same view the engine binds the SQL
  function's arguments from.
- **A rewrite reaches the write.** `{"input": {…}}` returned by a function replaces the argument
  view the engine binds from, and the view the field authorizer resolves against — not just the
  request variables.
- **Fail-closed.** An abort refuses the write with the rule's own message
  (`FraiseQLError::Validation`). A chain that *fails* — a missing module, a runtime error, a
  decision this build does not recognise — also refuses it; it never falls through to "proceed with
  the original input", which would run a mutation the chain declined to approve.
- **Zero overhead when unused.** A mutation with no registered trigger costs one `HashMap::get`,
  and a build with no gate installed costs an `Option` check.
- **Ordering against the static gates.** The chain runs *after* authorization, `requires_role`,
  `requires_actor`, selection-set validation (#1005) and argument-name validation (#1154), so an
  unauthorized or malformed request never reaches app-authored rule code.

In a multi-root document an aborted root is reported in `errors` under its own
response key with `data.<key>: null`, and the remaining roots still execute — the
#759 partial-outcome contract, unchanged.

**What a hook may read, and what that makes it (#1328).** A rule that depends on
data — a credit limit, a price, a quota, the target row's current state — needs to
read. It can: `fraiseql_query` is available to a before-hook as a **read-only
bridge executed as the requesting principal**. Two words, two properties:

- **read-only** — a document the engine would execute as a write is refused by name, so the hook
  cannot become a second write path and an abort cannot leave a half-applied change behind;
- **as the caller** — not under a `run_as` ceiling, so a hook can never surface a row the caller
  could not have read itself. An anonymous write reads anonymously, which under an RLS policy means
  the read fails closed rather than being promoted.

Each read is the request's, and is charged to its cost budgets: its estimated cost, before it
runs, against the tenant's per-request budget together with the document the request was
admitted for, and against the tenant's minute window. A read that a budget or
`[security.cost_budget] per_request_max` refuses fails inside the hook; a hook that lets it
fail refuses the write with that refusal, which the caller sees as a 429 with `Retry-After`
for a spent window and, for a ceiling, as the operation's cost refusal, which is not
retried: `OPERATION_COST_EXCEEDED` in `errors` on `/graphql`, 400 over REST.

The read runs **outside the mutation's transaction**. That is deliberate: holding a
Postgres transaction, its row locks and a pooled connection open across a V8 isolate
running user-supplied JavaScript would turn function latency into database lock
time, reachable by anyone who can author a function. It has a consequence, and the
consequence is the contract:

> `before:mutation` is **unbypassable** — every route that executes a mutation runs it
> (#1327). For anything derivable from its **input**, it is authoritative. For anything
> requiring a **read**, it is a fast, friendly rejection: the read is not in the
> mutation's transaction, so the authoritative rule must still be a constraint or the
> SQL function.

**A hook author who believes a read-backed check is authoritative has written a
check-then-act race and does not know it.** Two concurrent orders can each read a
credit limit with room left and each be approved. Use the hook for the fast, clear
error message; keep the unique index, the check constraint or the
`fraiseql.mutation_err` in the SQL function as the thing that is actually true.

**Latency budget.** The whole chain for one mutation runs inside a wall-clock
ceiling — **500 ms** by default, overridable with
`FRAISEQL_FUNCTIONS_BEFORE_MUTATION_BUDGET_MS` (`0` disables it, and the server logs
a warning at startup when it is disabled). The same ceiling is passed down as each
hook's isolate watchdog, so a runaway guest is stopped by its own runtime rather
than only waited out. An overrun **refuses the write**, with a diagnosis naming the
budget and the mutation rather than the generic hook-failure message — the one cause
an operator can act on by raising a limit.

**Under the tenancy runtime.** A per-tenant executor is built from the server's
`RuntimeConfig` (#1333), so a tenant-keyed request carries the same gate. A dispatched
function's `fraiseql_query` writes run on the executor of the tenant its identity carries,
and an unregistered or suspended tenant's write is refused (#1550). That tenant is its
`run_as` tenant; for a `run_as` scoped to no tenant, the tenant of the caller whose write
triggered it (a narrowing, never a widening); for a scheduled source, a record's tenant
(`__source_tenant`). An event-dispatched function's `__source_tenant` is ignored. The
bridge takes no request quota: a tenant's `max_concurrent` and `max_requests_per_sec` bound
its clients' requests, not the writes its functions make (its storage quota does, at the
write chokepoint). Its cost budgets do bound them: each bridge query is charged under the
`SystemJob` actor class, to the tenant whose write triggered the function, else the tenant
the query runs in.


### Durable After-Mutation Dispatch

**Where it is dispatched (#1340, #1440).** The engine dispatches it, not a transport:
`execute_mutation_impl`, the write chokepoint every transport converges on, tells the
server's `FunctionDispatchObserver` about each committed write. So a write fires the same
functions whether it came over GraphQL, REST, MCP or gRPC. A failed write never does,
including one served as an error member of an `auto_error_union` result, which is data
rather than an error. A dry run commits nothing and fires nothing. The event carries:

- the entity type the write **produced**: the function's stamp, or the one type its success
  can be. Never the synthesized union's or a cascade payload's name.
- the function's whole entity, not the fields a client selected. So a `when` predicate can
  read any field.

Dispatch used to read the response in the GraphQL and REST handlers. That is why MCP and gRPC
writes fired nothing, and why a union failure looked like a success.

`after:mutation` function dispatch is **durable by default** (ADR 0015): a
transient failure is retried with backoff and, once retries are exhausted, the
invocation is dead-lettered so money- and send-path work is never silently lost.

- **Retry.** Transient failures (5xx, timeouts, execution errors) are retried up
  to `max_attempts` with exponential backoff + jitter. A `4xx` client error is
  treated as permanent and dead-lettered without retry, but for one: a run that fails
  with its tenant's spent per-minute cost window's refusal is retried once the window's
  wait has passed (at most a minute). The wait is the one the server recorded for the
  run's query, never one the function's error names. When that wait would end past the
  ledger's `lease_secs`, the dispatch is dead-lettered at once, naming the wait and the
  lease, rather than run alongside the sweep's replay. A per-request cost refusal stays
  permanent. Backoff and the
  transient/permanent split reuse the observer subsystem via a shared
  `DispatchPolicy` (`fraiseql-observers`), so retries age identically in both.
- **Dead-letter queue.** An exhausted or permanently-failed dispatch is pushed to
  the shared dead-letter queue (`DeadLetterQueue::push_function`), tagged with a
  `DispatchSource` discriminator, under the same size-cap / drop-newest policy as
  observer-action failures. Inspect the count via `function_dlq_count` on the
  observer delivery-health endpoint.
- **Durable DLQ (#598).** The store is selectable via `[functions] dlq_store`:
  `"memory"` (the default — fast, but dead-letters vanish on restart) or
  `"postgres"` (persisted to `_fraiseql_function_dlq`, so a dead-lettered dispatch
  survives a restart and stays listable/replayable). `FRAISEQL_FUNCTIONS_DLQ_STORE`
  overrides the compiled value for production. Any other value, from either, refuses
  boot. The Postgres table is a server-owned
  operational table (no RLS; a dead-letter has no single tenant) whose `payload` can
  contain row data — treat it as sensitive: it is never logged at default level and
  is retention-bounded by `FRAISEQL_FUNCTIONS_DLQ_MAX_SIZE`.
- **Fire-and-forget opt-out.** Set `re_runnable = true` on a function definition
  for re-runnable/idempotent work (e.g. LLM scoring): such dispatch stays
  fire-and-forget with no retry or dead-letter overhead.
- **Surviving a restart: the dispatch ledger (#1628).** A durable `after:mutation`
  dispatch is recorded in the write's own transaction, after the write passed every check
  and before it commits: one `pending` row per function in `_fraiseql_function_dispatch`,
  leased to the dispatch that runs after the commit. A write that does not commit records
  nothing. An `after:capture` dispatch is recorded before the change-log reader moves past
  the change; if it cannot be recorded, the reader does not move past it and reads it again.
  A dispatch that ends deletes its row, and one that is dead-lettered keeps it as
  `dead_lettered`, with its reason, until an operator removes it. A row still `pending` when
  its lease runs out was lost (the process died or shut down mid-dispatch). The server's
  sweep, which runs at startup and then on an interval, over the serving executor and every
  active tenant's (`FOR UPDATE SKIP LOCKED`, so replicas share it), runs it again within
  the tenant that recorded it.

  So durable dispatch is **at-least-once**: a function runs once per write, or more than
  once when a lease expires while a slow first run is still going, never zero times.
  **Handlers must be idempotent.** A replay hands the function the idempotency token the
  first run had. A `re_runnable` function records no row and is not replayed.

  A replay acts for the caller whose write triggered it only while that caller could still
  act: a bearer token that has not expired and still passes the revocation check, or a
  service account that is still configured with the same roles, scopes, tenant,
  `static_enriched` and secret. A dispatch whose caller fails this, or was authenticated in
  any other way (an API key, for instance), is dead-lettered, and its reason names how the
  caller was authenticated. A bearer caller's identity is then resolved again, as
  `/graphql` would resolve it now: the roles its request gained from role assignments or
  from `[identity.enrichment]` are dropped first, the roles its token carried are kept,
  and it holds the ones granted at the replay. A subject the identity query now denies is
  not acted for. A dispatch with no caller runs as the function's `run_as` identity, as it
  did the first time.

  ```toml
  # server.toml
  [function_dispatch]         # server configuration; these are the defaults
  lease_secs = 300            # longer than a dispatch's own retries take, or a slow one runs twice
  sweep_interval_secs = 30
  batch_size = 100            # dispatches one sweep claims at most, per executor
  ```

  The table is created at boot when a function has an `after:mutation` or `after:capture`
  trigger, and in each tenant's schema when the tenant is registered. Its `payload` and
  `caller` columns hold row data and the caller's identity: treat it as sensitive.
- **Configuration.** The retry policy round-trips per-function from the compiled
  schema (`FunctionDefinition.retry`); server-level defaults are overridable via
  `FRAISEQL_FUNCTIONS_RETRY_MAX_ATTEMPTS`,
  `FRAISEQL_FUNCTIONS_RETRY_INITIAL_DELAY_MS`,
  `FRAISEQL_FUNCTIONS_RETRY_MAX_DELAY_MS`, and `FRAISEQL_FUNCTIONS_DLQ_MAX_SIZE`.

  | Variable | Unset |
  |---|---|
  | `FRAISEQL_FUNCTIONS_RETRY_MAX_ATTEMPTS` | 3 attempts |
  | `FRAISEQL_FUNCTIONS_RETRY_INITIAL_DELAY_MS` | 1000 ms before the first retry |
  | `FRAISEQL_FUNCTIONS_RETRY_MAX_DELAY_MS` | 60000 ms, the most one backoff waits |
  | `FRAISEQL_FUNCTIONS_DLQ_MAX_SIZE` | no limit |

  The backoff is exponential. These are the values an observer's retry policy defaults
  to: one policy serves both. A function that states its own `retry` keeps it whole:
  the variables do not apply to it, and any field it leaves out takes the observer
  default above, not the variable.

Durable dispatch requires the `functions-runtime` feature, which enables the
`observers` subsystem (whose dead-letter-queue store is reused).

### Cron Scheduler (#595)

A `cron:` function fires from a running server. At startup the lifecycle builds one
leased `ScheduledPoller` per cron function (server-side, `crate::cron`) and spawns it on
the server's task set. A cron function is **"a scheduled source without a cursor"**: a
source runs on the same poller, which owns the tick, the lease and the invocation.

- **Checked at compile and at boot.** A bad expression or timezone fails `fraiseql
  compile`, and the boot, naming the function. A server that is handed a schedule it
  cannot read does not run without it. Each poller ticks once a minute.
- **`timezone`** (an IANA name such as `"Europe/Paris"`, UTC when absent) is the wall
  clock the expression is read on. It is allowed on a `cron:` function and on a source,
  and refused on every other trigger. Around a daylight-saving change, a job at a fixed
  time of day (neither its minute nor its hour is `*` or `*/n`) follows cron's
  convention:
  - a local time that happens twice fires once, on its first occurrence;
  - a local time the clocks skip fires at the first minute after the gap.

  A job with a wildcard minute or hour runs on the wall clock as it is.
- **Single-firing across replicas** via a PostgreSQL advisory lease
  (`LeaseGuardedRunner`, keyed `cron:<function>`; a source's is keyed on its name, which
  may not contain `:`). The lease alone only keeps two firings from overlapping: each
  replica ticks once a minute from its own start, so two replicas reach one window at
  different seconds. What makes it one firing per window is the window record, read and
  written on the session that holds the lease, before it is released.
- **State persisted** to `_fraiseql_cron_state` (`last_fired_at`, `fire_count`), keyed by
  function name, or `source:<name>` for a source: the record a replica reads under the
  lease to skip a window another replica already fired, and that a restart reads back.
  A firing spends its window whether the module succeeds or fails; a failure is retried
  by the next window.
- **Delivery: at least once.** A replica that dies after the module ran and before the
  record is written leaves the window unrecorded, and another replica ticking later in
  that window fires it again, with the same idempotency token (derived from the
  scheduled instant), so a module that keys its writes on the token applies them once.
- **Authority:** the function runs on the I/O host, so `fraiseql_query` works under the
  function's `run_as` ceiling (fail-closed when absent). A purge or report job can query
  and mutate.
- **Missed-tick policy: skip.** A server down over a scheduled instant does not replay
  on next boot; the next matching window fires normally (cron has no cursor or backlog
  to resume, unlike a source).

> **Design note (A vs B).** We *implemented* `cron:` (variant A) rather than retiring it
> in favor of cron-scheduled sources (variant B): the `_fraiseql_cron_state` migration
> and the sources' lease were already in place, so the delta was small, and the "a
> scheduled job is just a `cron:` function" authoring story is cleaner. It requires a
> DB pool (the lease and the state table).

### Function runtimes

A function module runs on one of two interchangeable backends, selected per
module by its `runtime` field:

| Runtime | Feature | Authoring | Notes |
|---------|---------|-----------|-------|
| **WASM** (`RuntimeType::Wasm`) | `functions-runtime` | a `wasm32-wasip2` component (no Wasm GC, no Wasm exceptions, no async component ABI) | wasmtime, component model |
| **Deno** (`RuntimeType::Deno`) | `functions-runtime-deno` | JavaScript & TypeScript | V8 isolate. `TypeScript` types are stripped to JS before execution (`deno_ast`/swc), gated by `DenoConfig.enable_typescript` (on by default). |

Both reach the same **I/O-capable host surface** through
`FunctionObserver::invoke_with_context`, which dispatches by the module's runtime.
The host surface (`HostContext`) exposes:

- `http_request` — outbound HTTP to the hosts `[egress] allowed_domains` permits
  (**deny-by-default**; `FRAISEQL_EGRESS_ALLOWED_DOMAINS` replaces the list), the same
  list source connectors call out under. Redirects are disabled, and DNS-rebind checks
  apply.
- `query` (`fraiseql_query`) — execute a GraphQL query or mutation back into the
  engine, under the function's **`run_as`** ceiling (see below). Wired for
  `after:mutation` and scheduled sources; `after:ingest` is a tracked follow-up.
  A function with no `run_as` can *read* only what an anonymous principal can and
  can *write* nothing (fail-closed). **`before:mutation` is the exception**: its
  bridge is read-only and runs as the *requesting principal*, not a `run_as`
  ceiling (#1328) — see the per-trigger table below.
- `storage_get` / `storage_put` — object storage, through the same rules as the
  storage API: the bucket's read and write rules, its size and content-type limits, and
  the owner-or-admin rule on an overwrite. A call acts as the dispatch identity (the
  caller whose write triggered the function, else its `run_as` identity), and the
  object's owner is that identity's subject: the caller, the `run_as` `user_id`, else
  `system_job:<function>`. A dispatch with no identity is refused. An identity scoped
  to a tenant stores and reads in that tenant, and so does an unscoped identity on a
  dispatch a tenant's write triggered; either is refused if the call names a tenant,
  its own included. Otherwise the call is in the default tenant, or in the tenant it
  names, which must be registered and active when the server runs tenants. A missing
  object and one the identity may not read get the same error. Without `[storage]`
  both calls are unsupported. A Deno guest names a tenant with a trailing
  `{ tenant: "acme" }` (any other key is refused); a WASM guest passes
  `tenant: option<string>`.
- `storage_download_url` — a short-lived download link to one object, for a caller the
  function has decided may have it. **The bucket's read rule is not applied to the
  mint**: the function's own check, run as its caller (typically a read through
  `query`), is the decision. That is a deliberate exception to "storage acts as the
  dispatch identity": the object is often written by a job and downloaded by someone
  who is neither its owner nor a storage admin, and the read rule would refuse exactly
  them. The mint is confined instead. The bucket must name the function in
  `link_functions`, or the call is refused naming the op. The link lives at most the
  bucket's `link_max_secs` (default 300, at most 3600), and a longer request is refused,
  not shortened. The object is in the identity's tenant under the rules above, so a
  pinned identity naming a tenant is refused. A dispatch with no identity, and an
  anonymous `request:query` caller, are refused. The link always downloads as an
  attachment, optionally under a filename. Nothing is read, so a link to a missing
  object is minted and answers not-found at the store. Only the S3-compatible backends
  sign links; the others refuse as unsupported. Each mint is logged at `info`
  (function, caller, tenant, bucket, key, lifetime; never the URL) and counted in
  `fraiseql_function_download_links_total{function, bucket}`. A Deno guest passes an
  optional trailing `{ tenant, filename }`.
- `env_var` — read secrets/config. A function reads a variable only when it
  **declares** it in its own `env` and the operator **grants** it in
  `FRAISEQL_FUNCTIONS_ALLOWED_ENV_VARS`, which stays the ceiling over every function
  (#1653). A source declares nothing, and reads what `[sources] allowed_env_vars` /
  `FRAISEQL_SOURCES_ALLOWED_ENV_VARS` grants it. A refused name is a loud
  authorization error that names what is missing (the function's `env`, or the
  operator's grant), never a silent `null`.
- `sql_query` — **not implemented**: statements are classified but never
  executed; every call fails loud. Use `query` instead.
- `auth_context` — the caller's authenticated context (RLS-aware execution).
- `log` — structured logging captured into the function result.

#### Which host calls each trigger kind gets (#1328)

The list above is the *union*. No trigger kind has all of it, and until #1328 the
docs never said which had what — `before:mutation` in particular had **none**, and
nothing wrote that down.

| host call | `before:mutation` | `request:query` | `request:mutation` | `after:mutation` / `after:capture` | `after:ingest` | `cron` / scheduled source |
|---|---|---|---|---|---|---|
| `fraiseql_query` | **read-only, as the caller** | **read-only, as the caller** | **reads and writes, as the caller** | yes, under `run_as` | yes, under `run_as` | yes, under `run_as` |
| `fraiseql_auth_context` | the caller's; refused on an anonymous write | the caller's; refused on an anonymous request | the caller's; refused on an anonymous request | the dispatch identity | the dispatch identity | the `run_as` identity |
| `fraiseql_log` | yes | yes | yes | yes | yes | yes |
| the event payload | the mutation's resolved **arguments** | the field's resolved **arguments** | the field's resolved **arguments** | `{event_kind, old, new}` | the inbound message | the schedule/source context |
| `fraiseql_http_request` | **refused** | yes (SSRF allowlist) | yes (SSRF allowlist) | yes (SSRF allowlist) | yes | yes |
| `fraiseql_storage_get` / `_put` | **refused** | **refused** | **refused** | yes | yes | yes |
| `fraiseql_storage_download_url` | **refused** | yes, as the caller (anonymous refused) | yes, as the caller (anonymous refused) | yes | yes | yes |
| `fraiseql_send_email` | **refused** | **refused** | **refused** | yes (when wired) | yes | yes |
| `fraiseql_env_var` | **refused** | declared and granted | declared and granted | declared and granted | declared and granted | declared and granted |
| `fraiseql_sql_query` | refused | refused | refused | not implemented (fails loud) | not implemented | not implemented |
| `fraiseql_idempotency_token` | none (not a durable dispatch) | none (not a durable dispatch) | none (not a durable dispatch) | yes | yes | yes |
| `fraiseql_cursor_*` | no binding: `get` answers `null`, `advance` refuses | same | same | same | same | scheduled sources only |

`before:mutation`'s column is narrow on purpose, and the reason is one sentence: it
is the only kind that runs **synchronously on the write path**, and its side effects
are **not rolled back** when a later hook aborts the write it was deciding on. An
outbound call, an upload or an email from a hook that then refuses the write has
already happened. Those belong in `after:mutation`, which is durable, retried and
dead-lettered.

`request:query` is narrow for a *different* reason, which is why its column differs
(#1329). It decides nothing and rolls nothing back, so the write-path argument does
not apply — it gets the outbound call, and #1329's own examples (an LLM-backed
answer, a BFF-style aggregation) are outbound calls. What it must not do is **cause**
anything: it answers a read, on a path that is cached, that clients retry freely, and
that anyone who can issue the query can reach. So no store and no mail; a variable it
declares and the operator grants is configuration, not an effect, so it reads that. Minting a
download link causes nothing (it reads and writes nothing), so it is allowed, confined
as above; it is the reason a function-backed root field always answers
`Cache-Control: no-store`, since its answer can be minted for one caller alone.

Its reads go through the same read-only bridge, as its caller, and are the request's
in the same way: each is charged its estimated cost, before it runs, against the tenant's
per-request budget together with the document the request was admitted for, and against
the tenant's minute window. A function that lets a refused read fail it fails the field
with that refusal: a 429 with `Retry-After` for a spent window and, for a ceiling, the
operation's cost refusal, which is not retried (`OPERATION_COST_EXCEEDED` in `errors` on
`/graphql`).

Both narrow surfaces are types — `BeforeMutationHost` and `RequestQueryHost` — not
wiring conventions: every op is written out, and the refused ones name themselves, so
the table above is checked against code rather than maintained by hand. The outbound
op itself is one implementation (`host::outbound_http::perform`) shared by every
surface that has one, so "the SSRF allowlist, unchanged" is a fact about the binary
rather than a promise.

### What a function's runtime provides (#1860)

A function gets the host calls above and the language's own built-ins, and nothing
else. Each line below is pinned by a test: `runtime::deno::runtime_surface_tests`,
`runtime::wasm::runtime_surface_tests` (against the probe guest
`tests/fixtures/functions/guest-runtime-probe`), `runtime::deno::default_export_tests` and
`runtime::deno::shared_module_tests`.

**Deno.** The isolate runs `deno_core` with the fraiseql ops and no web-API extension.

| | Available |
|---|---|
| `import` | **`@shared/<path>` only**: a function runs as an ES module (strict mode) and imports the modules of `[functions] shared_dir`, read when the function loads (see [Sharing code between functions](#sharing-code-between-functions-1651)). Any other specifier is refused with a permanent error, and without a `shared_dir` every import is, naming the key. `import type` is erased by the type-stripper and never reaches the runtime. |
| JavaScript built-ins (`JSON`, `Math`, `Date`, `Promise`, `Intl`, `WebAssembly`, typed arrays) | yes |
| `queueMicrotask` | yes |
| `console` | present. Each `console` call, and each `Deno.core.print`, is one of the function's log entries (`info`; a `Deno.core.print(…, true)` is `error`), under the same limit as `fraiseql_log`. Nothing reaches the server's stdout or stderr. |
| `TextEncoder`, `TextDecoder`, `atob`, `btoa`, `URL`, `structuredClone` | **no**. Bundle a polyfill if a library needs one. |
| `setTimeout` and the other timers | **no** |
| `crypto` (`getRandomValues`, `subtle`) | **no**. `Math.random` is not a secure source. A WASM function gets WASI's random source. |
| `fetch` | **no**. Use `fraiseql_http_request`, which applies the egress allowlist. |

**Using a library: bundle it.** A function is one file. esbuild's ESM output runs as
is, including the `export { handler_default as default };` list it ends with:

```bash
esbuild src/notify.ts --bundle --format=esm --platform=neutral --outfile=functions/notify.js
```

The bundle is the function's module, so it sits at `<module_dir>/<name>.js` like any
other (see [Authoring a function](#authoring-a-function-1325)). The entry point is the module's default
export, whether it is written `export default …` or named in an export list. A
re-export from another file (`export { x as default } from "./x.js"`) has no loader to
reach it.

**WASM.** A `wasm32-wasip2` component runs with an empty WASI context:

| | Available |
|---|---|
| environment variables, command-line arguments | **none**. Read configuration with `env_var`. |
| filesystem | **none**: no directory is preopened. |
| sockets | **denied**. Use `http_request`. |
| wall clock, monotonic clock | yes |
| random | yes (WASI's random source) |
| stdout, stderr | writable, and discarded |

**Limits, per invocation, on both runtimes:**

| Limit | Value | Who sets it |
|---|---|---|
| duration | `timeout_ms`; when undeclared, 5 s (a `request:query` function: the request budget) | the **author**, per function. A `before:mutation` chain budget or a `request:query` budget can only lower it (see above and [Timeouts](#timeouts)). On WASM it is checked every 100 ms. |
| memory | 128 MiB (the V8 heap; the WASM store's linear memory) | fixed: neither an author nor an operator can change it |
| log entries | 10,000 `fraiseql_log`, `console` and `Deno.core.print` calls together; later ones are dropped | fixed |

### Declarative `when` predicates (#597)

An `after:mutation` (or `after:capture`, #366) function can declare *when* it fires,
evaluated by the dispatcher on the row images **before** any runtime spins — a false
predicate produces no dispatch record at all (not a skipped/failed dispatch):

```jsonc
{
  "name": "notify_approved",
  "trigger": "after:mutation:Order:update",
  "when": [                                             // conjunction; omitted = always
    { "field": "status", "changed_to": "approved" },    // transition test (UPDATE-only)
    { "field": "kind",   "eq": "standard" }             // state test (INSERT + UPDATE)
  ]
}
```

- **`eq`** — the field currently equals the value, evaluated on the after-image
  (INSERT/UPDATE) or the pre-image (DELETE). A missing field never equals a value.
- **`changed_to`** — `old.field != v && new.field == v`. UPDATE-only (`changed_to` on
  a non-`update` trigger is a **load error**). A DELETE never matches.
- **`field`** is a key of the row image, written as the image holds it. On
  `after:mutation` the image is the entity the mutation's function returned, keyed
  `snake_case` as every stored entity is: a field published as `reviewStatus` is named
  `review_status` here. `fraiseql compile` refuses a `field` that is not a key of the
  triggering type, and names the key when the published spelling was written. On
  `after:capture` the image is keyed by database column.
- The list is a **conjunction** (all must hold); an empty/absent `when` always fires
  (back-compat). Exactly one operator per predicate; unknown keys are a load error.
  This is a dispatch filter, not a rules engine — anything richer stays guest code.

> **Pre-image caveat.** The after:mutation path carries only the after-image (the entity
> the mutation function returned), so `changed_to` there gates on `new.field == v` and cannot
> distinguish a real transition from a re-save. Full transition detection needs the
> pre-image — the `after:capture` path (backed by the change log) with `pre_image=True`.

### Function authority — `run_as` (#594)

A function's `fraiseql_query` writes run under an explicit least-privilege
**ceiling**, exactly the model scheduled sources use (see
[sources.md](./sources.md)). It is declared on the function definition in the
compiled schema:

```jsonc
{
  "name": "recordApproval",
  "trigger": "after:mutation:Order:update",
  "runtime": "Deno",
  "run_as": { "roles": ["order_writer"], "scopes": ["write:order"], "tenant": "acme" }
}
```

- **Fail-closed.** A function with **no `run_as`** runs its bridge under an
  anonymous `system_job` identity — no roles, no scopes, no tenant — so RLS and
  field-authorization deny every write until an operator grants a ceiling. Granting
  authority is a deliberate act, never a default (same words as the sources docs).
- **Audited.** A function-authored write is stamped `system_job:<function-name>`
  under `ActorType::SystemJob` in the change log — the same audit envelope a source
  write carries — so a bridge write is attributable to the function that issued it.
- **What it answers to `jwt:sub` (#1700).** A mutation that injects its caller's id
  (`inject_params: {p_user_id: "jwt:sub"}`) receives `system_job:<function-name>`, which
  a `UUID` parameter refuses. `run_as.user_id` sets what the identity presents to
  `jwt:sub` and `jwt:user_id` injects, and to session variables mapped from them: a
  service principal's id, e.g. `"run_as": {"roles": ["order_approver"], "user_id":
  "6f1c2a9e-…"}`. The change log still records `system_job:<function-name>`. A blank
  `user_id`, or any key `run_as` does not define, fails the compile and the boot.
- **Enriched fields (#1989).** A schema whose session variables or inject params read
  `source = "enrichment"` refuses a function's bridge writes: no enrichment query runs
  for a background identity. `run_as.static_enriched` declares the fields it presents,
  as a service account does (ADR-0018), e.g. `"run_as": {"roles": ["maintenance"],
  "static_enriched": {"agent_role": "manager", "agent_id": ""}}`. Each field must be one
  the schema reads, or the server refuses to boot; a blank field name fails the boot.
- **Bridge-write asymmetry (deliberate).** A write a function or a scheduled source issues
  through `fraiseql_query` does **not** fire `after:mutation` functions. So a bridge-written
  `Order` update does **not** fire `notify_approved`, and a function that writes the entity
  it is triggered by cannot trigger itself. The bridge runs its writes at dispatch depth 1
  (`fraiseql_core::runtime::dispatched_at`), a task-local a client cannot set, and the
  dispatch observer skips any write above depth 0. This used to hold only because dispatch
  sat in the route handlers, which the bridge bypasses. It is now a rule, pinned by
  `query_bridge::tests` and `routes::after_mutation::tests`.

From a TypeScript guest these are `Deno.core.ops.fraiseql_*` (typed via the
`FRAISEQL_HOST_TYPES` declarations); from a WASM guest they are the
`fraiseql:host/io` imports. Both share **one** `DynHostContext` bridge, so the
SSRF/validation policy is defined once, not per runtime. A host op invoked on a
path that has no live host context (the sync `invoke` path) **fails loud** rather
than silently returning empty data.

Never interpolate a value into the query text that `fraiseql_query` sends: bind it as a
variable through the second argument, so no value can change the document.
`make lint-query-variables` holds every example under `docs/` and `examples/` to that.

### Operations only functions call — `expose = "functions"` (#3176)

A query or mutation declared with `expose = "functions"` is part of the schema the
server runs, and absent from the schema it serves. Functions and scheduled sources call
it through `fraiseql_query`, under their `run_as` identity; no client can call or see it.

```python
@fraiseql.query(sql_source="v_due_invoice", expose="functions")
def due_invoices() -> list[Invoice]:
    pass

@fraiseql.mutation(sql_source="fn_settle_invoice", operation="update", expose="functions")
def settle_invoice(id: ID) -> Invoice:
    pass
```

```toml
# fraiseql.toml
[queries.dueInvoices]
return_type = "Invoice"
return_array = true
sql_source = "v_due_invoice"
expose = "functions"
```

TypeScript takes the same option, `expose: "functions"`. The default, `"public"`, is an
operation every caller may call, as before.

- **Clients are answered as if it were never authored.** Every transport serves the
  schema's public view: the schema without its function-only operations, and without each
  type, input, enum, union member and fact table only they reach. GraphQL over HTTP, GET,
  APQ and WebSocket, introspection, `_service { sdl }`, `_entities`, `/api/v1/schema`,
  REST and its OpenAPI document, MCP, gRPC and Arrow Flight each answer a request naming
  one byte for byte as a server compiled without it: `Query 'dueInvoices' not found in
  schema`. A tenant registered with such a schema is served the same way, and the tenant
  administrator counts only the operations its clients can call.
- **Functions and scheduled sources call it.** The `fraiseql_query` bridge that cron
  functions, `after:mutation` functions and scheduled sources run through is the one path
  to the whole schema. A `before:mutation` or `request:query` function reads from the
  public view: it runs inside a client's request, as the client.
- **Its reads share the result cache, not the answers.** A read through the bridge and a
  client's read go through one result cache, keyed by the session variables each identity
  sets, so a row cached for a function's `run_as` identity is never served to a client.
- **The deployment checks read the whole schema.** The checks boot, hot reload and
  tenant registration run judge every operation, function-only ones included: a fault
  they refuse (a cached read no mutation can invalidate, a source the row-level-security
  check refuses, an enriched field no resolver fills, an encrypted field) is refused
  when only a function-only operation declares it. A reload of the same file keeps the
  running executor.
- **The tools read the view they describe.** `fraiseql generate-client`,
  `fraiseql federation sdl`, `fraiseql federation check` and
  `fraiseql validate-documents` read the public view, as a client sees the schema.
  `fraiseql compile`, `fraiseql generate-views`, `fraiseql generate-capture-triggers`,
  `fraiseql sources` and `fraiseql doctor` read the whole schema, as the database must
  serve it.

**What may not be declared on it.** Each client-facing setting contradicts an operation
no client can call, so the compiler refuses it, naming the operation: a REST route,
`rest_stream`, `relay`, `cache_ttl_seconds` (a client response-cache setting), and an
`[mcp] include` entry naming it or its display name. A subscription is always served to
clients, so `expose` on a subscription is refused.

The identity a function-only operation runs as is the caller's `run_as` ceiling: a
function or source with none runs anonymously and is refused what it is not granted. A
service account (ADR-0018) is an external client, so it is served the public view.

### The operations a function calls — `operations` (#3176)

A function may list the root queries and mutations it sends through `fraiseql_query`:

```python
@fraiseql.function(
    trigger="cron:0 3 * * *",
    run_as={"roles": ["billing"]},
    operations=["dueInvoices", "settleInvoice"],
)
def nightly_invoices() -> None:
    pass
```

TypeScript takes the same option, `operations: ["dueInvoices", "settleInvoice"]`.

- **The host admits those only.** Every document the function sends is checked before
  the engine sees it, on every trigger kind: `cron:`, `after:mutation`, `after:ingest`,
  `after:capture`, `before:mutation` and `request:query`. Each root field of each
  operation in it must be listed, read by name (an alias does not rename it) and through
  fragment spreads and inline fragments. `__typename` is always admitted; `__schema` and
  `__type` are root fields like any other, so a function that lists its operations is
  refused them.
- **Anything else is answered as unknown.** A root field the function did not list gets
  the answer a root field the schema does not have gets (`Query 'auditLog' not found in
  schema`), and a debug log names the function and the operation. A document that does
  not parse gets the engine's own parse error.
- **Absent is any; empty is none.** A function that declares no `operations` reaches
  every operation its `run_as` grants, as before. `operations = []` reaches none.
- **The compiler checks the names.** A name that is no query or mutation, a name listed
  twice and a subscription fail `fraiseql compile`, naming the function and the
  operation. Operations for functions only (`expose = "functions"`) are found like any
  other.

**The compile warnings for a global identity.** A `run_as` with no `tenant` is a
global identity: its writes are not confined to one tenant. For a function dispatched
through the bridge (`cron:`, `after:mutation`, `after:ingest`, `after:capture`), the
compile report warns in two cases, and the compile still succeeds:

| Case | Warning |
|---|---|
| it lists a mutation clients can also call | `function "nightly_invoices" runs as a global identity and calls mutation "settleInvoice", which clients can also call; declare it expose = "functions" if only functions should` |
| it lists no `operations`, and the schema has a mutation clients can call | `function "nightly_invoices" runs as a global identity and does not declare the operations it calls, so compile cannot check that it calls no client-callable mutation; declare operations = [...]` |

A function that lists only queries, or only mutations for functions, a `run_as` pinned to
a tenant, a function with no `run_as`, a `request:query` function and a scheduled source
do not warn.

### Which settings each trigger kind applies (#1869)

A dispatch setting is applied by the trigger kinds that have the thing it configures,
and refused, naming the function and the setting, on every other kind, at
`fraiseql compile` and again at boot. None is accepted and then ignored: an
unapplied `run_as` reads as a granted authority, an unapplied `when` as a filter, and an
unapplied `retry` as a delivery guarantee.

| Trigger kind | `run_as` | `when` | `re_runnable` | `retry` |
|---|---|---|---|---|
| `after:mutation`, `after:capture` | applied: the bridge's ceiling | applied: evaluated on the row images | applied | applied |
| `after:ingest` | applied | refused: the function is handed an inbound message, not a row image; select messages with the trigger's source | applied | applied |
| `cron:` | applied | refused: a firing is handed its schedule window, not a row image | refused: a firing is not dispatched durably | refused: a failed firing waits for the next window |
| `before:mutation` | refused: the hook reads as the caller whose write it gates | refused: the hook is handed the mutation's arguments, before there is a row image | refused: the write waits on the hook | refused: the hook's failure refuses the write |
| `request:query` | refused: the function reads as its caller | refused: it is handed the query's arguments | refused: it answers a waiting client | refused: a failed read is reported to the caller |
| `request:mutation` | refused: the function writes as its caller | refused: it is handed the mutation's arguments | refused: it answers a waiting client | refused: a failed write is reported to the caller |

`timeout_ms` applies to every kind (see [Timeouts](#timeouts)), and `timezone` only to
`cron:`.

### Delivering a generated file (#1861)

An export, an invoice or a report a function renders for someone reaches them in one of
two ways. Each keeps the function's `run_as` as it is: the function never needs a wider
grant to hand a file over.

**The caller owns the file their write generated.** A user calls a mutation, and the
`after:mutation` function it triggers renders the file and stores it with
`storage_put`. The function's storage acts as the caller whose write triggered it, so
the object is that caller's, and they download it through the storage API:

```typescript
// renderExport.ts — after:mutation:ExportRequest
export default async (event) => {
  const csv = renderCsv(event.new); // the file's bytes, a Uint8Array
  await Deno.core.ops.fraiseql_storage_put(
    "exports", `requests/${event.new.id}.csv`, csv, "text/csv");
};
```

The caller reads `GET /storage/v1/object/exports/requests/<id>.csv` with their own
token. In a `private` bucket another user is answered as for a key that does not exist,
and an anonymous request is refused. The function's queries still run under its
`run_as`, so the caller gains the file and nothing else of the function's authority. The
function cannot choose the owner: `storage_put` takes none, and an `owner` option is
refused. The edges:

- The caller owns the file only on a dispatch a caller's write triggered. A dispatch with
  no caller (a write with no identity, a `cron:` job) stores as the function's `run_as`
  identity: its `user_id`, else `system_job:<function>`. That identity is never handed to
  a user as an owner.
- A durable replay acts for the caller only while they could still act: a caller whose
  token has expired or been revoked since is not acted for, and the dispatch is
  dead-lettered (see [Durable After-Mutation Dispatch](#durable-after-mutation-dispatch)).
- The bucket's read rule decides the download. A `public_read` bucket serves the file to
  anyone, and a bucket policy can widen or narrow who reads it.

**Someone the application decides may have it gets a link.** When the file is not one
user's, such as a nightly report for each team that any admin of that team may download,
a `request:query` function runs the application's own check as its caller and mints a
short-lived link with `storage_download_url` (see the host surface above). The GraphQL
field that lists the reports then hands out the download, with the access decision the
schema already makes:

```graphql
{ teamReport(team: "x") { url } }   # null for a caller the function's check refuses
```

A file is not returned inside a GraphQL response (as base64 from a `request:query`
field, for instance): that runs into the read path's time, memory and response-size
limits.

## Observability (#598)

Function dispatch is observable on `/metrics` (Prometheus facade; exported when the
server is built with the `metrics` feature, like the source and wire metrics) and in
the structured logs. Emitted per background dispatch:

| Metric | Type | Labels | Meaning |
|--------|------|--------|---------|
| `fraiseql_function_dispatches_total` | counter | `function`, `trigger_kind`, `result` | One background dispatch that ran. `trigger_kind` ∈ {`after:mutation`, `after:ingest`, `after:capture`, `cron`}; `result` ∈ {`ok`, `error`, `dead_lettered`}. A fire-and-forget (`re_runnable`) single-attempt failure is `error`; a durable dispatch that exhausted its retries is `dead_lettered`. |
| `fraiseql_function_run_duration_seconds` | histogram | `function` | Wall-clock of a dispatch that ran (all retry attempts included). |
| `fraiseql_function_predicate_skips_total` | counter | `function` | A `when` predicate (#597) evaluated false, so **no isolate spun** — the zero-cost-skip made visible. |
| `fraiseql_function_dlq_size` | gauge | — | Current function-dispatch DLQ depth (this replica's store view). |
| `fraiseql_function_dlq_evictions_total` | counter | — | Function dead-letters dropped because the DLQ was at capacity (drop-newest). |

**Trigger kinds not metered here.** `before:mutation` runs synchronously at the write
chokepoint (its outcome is the mutation's own success/failure, already on the
GraphQL/HTTP metrics); `http` triggers are **rejected at load** (no route mounting exists yet, so a
declared `http:` function would silently never serve — #871); `after:storage` has no
runtime dispatch path yet and is likewise rejected at load. None is a background
dispatch, so none is a `fraiseql_function_dispatches_total` row.

**Structured logs** — a dead-letter logs at `error` with the `function`, `attempts`,
and the per-dispatch `idempotency_token`, so an alert traces to the exact dispatch
(and the operator can dedupe a manual replay with the same token). The dead-lettered
`payload` is never logged at default level.

The full platform metric set (sources + functions) is listed in one table in
[sources.md](sources.md#observability) and here; a dashboard consuming both keys off
`fraiseql_source_*` and `fraiseql_function_*`.

## Configuration

Functions are enabled via feature flags on `fraiseql-server`:

- `functions` — edge-function HTTP endpoint + the pure `after:mutation` planner.
  The stock binary compiles only this; no runtime, no live host context.
- `functions-runtime` — actually *run* `after:mutation` functions after commit,
  on a live host context (WASM runtime + `host-live`).
- `functions-runtime-deno` — additionally run **TypeScript/JavaScript** functions
  (Deno/V8). Additive to `functions-runtime`; a separate opt-in because V8 adds
  ~30 MB and compile time.

**Which published image.** `ghcr.io/fraiseql/server-platform` is the tag built with
`functions-runtime-deno`; `server` and `server-full` are not built with any function
runtime. Since #1326 that is a refusal rather than a silent drop: a compiled schema
declaring a non-empty `functions` section does not boot on a build that cannot run it,
and the error names the feature and the tag. Before #1326 such a server booted clean,
logged nothing, and every declared function never fired — which is what the published
image did, because it is built `rest,arrow`.

A build without the `v8` prerequisites cannot produce this image at all: the `v8` crate
downloads a prebuilt static archive via `curl`, which the Dockerfile's builder stage now
installs for exactly this reason.

The embedder assembles the `FunctionsSubsystem` and registers the runtime(s) it
built with on the observer, e.g. (with `fraiseql-functions` as a direct dependency):

```rust,ignore
observer.register_runtime(RuntimeType::Deno, DenoRuntime::new(&DenoConfig::default())?);
```

## Authoring a function (#1325)

A function has two halves, with one owner each
([config-vs-settings.md](./config-vs-settings.md)):

- the **definitions** — what fires, on which trigger, under what authority — are schema, authored
  through an SDK and carried in `schema.json`;
- the **settings** — where the modules live and which dead-letter store backs dispatch — are
  deployment facts, declared in `[functions]` in `fraiseql.toml`.

Neither half can reach into the other. A `FunctionDefinition` has no `module_dir` key
and rejects unknown keys, so a schema cannot set a setting; and `[functions]` has no way
to declare a function. Configuring the table with no function declared is a compile
error: there would be nothing for the settings to apply to.

The table is read in both workflows: from a TOML schema, and from the `fraiseql.toml`
beside an SDK's `schema.json`. A `schema.json` that carries its own `functions_config`
must agree with `[functions]`; the compile refuses a disagreement and names the key.

```python
# schema.py
@fraiseql.function(
    trigger="after:mutation:Order:update",
    timeout_ms=2000,
    when=[{"field": "status", "changed_to": "approved"}],
)
def notify_approved() -> None:
    """Runs functions/notify_approved.ts when an order is approved."""
```

```typescript
// schema.ts
class Functions {
  @FraiseFunction({
    trigger: "after:mutation:Order:update",
    timeoutMs: 2000,
    when: [{ field: "status", changed_to: "approved" }],
  })
  notify_approved() {}
}
```

```toml
# fraiseql.toml
[functions]
module_dir = "functions"                # default; where the .ts / .wasm modules live
shared_dir = "functions/shared"         # opt-in; the modules functions import as @shared/
dlq_store = "postgres"                  # memory (default) | postgres
```

**The function name is the module file stem.** The server loads
`<module_dir>/<name>.<ext>`, so `notify_approved` must be `functions/notify_approved.ts`.
It is the one name an SDK carries **verbatim** — every other name is camelCased on the
way out, and recasing this one would send the compiler looking for a file the author
never wrote. The cross-SDK conformance suite asserts the exact spelling for that reason.

**`FRAISEQL_FUNCTIONS_MODULE_DIR` overrides `module_dir` at serve time** (#1715), and
**`FRAISEQL_FUNCTIONS_SHARED_DIR` overrides `shared_dir`** (or declares one). One compiled
schema can then be deployed to hosts that keep the modules somewhere else. A relative
directory resolves against the working directory. `fraiseql functions invoke` applies
the same overrides through the same loader, so it runs the files the server would.

**`timeout_ms` bounds the invocation on every trigger kind** (#1627): `after:mutation`,
`after:ingest`, `after:capture`, `cron`, source connectors, `before:mutation` and
`request:query`, and `fraiseql functions invoke` applies it too. A function that declares
none runs under 5 s. Two triggers also have a ceiling of their own:

- a `before:mutation` hook runs under the smaller of its `timeout_ms` and the chain
  budget, which bounds the whole chain (500 ms by default,
  `FRAISEQL_FUNCTIONS_BEFORE_MUTATION_BUDGET_MS`; `0` disables it);
- a `request:query` function with no `timeout_ms` falls back to the request budget (see
  [Timeouts](#timeouts) below).

Ten of the eleven official SDKs author functions; `fraiseql-rust` declares the gap in
`sdks/official/conformance/manifest.json` (it is field-level-RBAC focused and ships no
builder). See `sdks/official/README.md` for the support matrix.

### What the compiler checks (#1325)

A bad declaration fails `fraiseql compile`, not server boot:

| Check | Example refusal |
|---|---|
| trigger grammar | `whenever:something:happens` |
| `changed_to` on a non-`update` trigger | `after:mutation:Order:insert` + `changed_to` |
| `http:` / `after:storage:` | nothing mounts them (#871) |
| `before:mutation:` names a declared mutation | `before:mutation:deleteOrder` with no such mutation |
| `after:mutation:` names an entity a mutation **writes** | `after:mutation:updateOrder`: it matches the entity a mutation's success produces (its return type, the success member of its `auto_error_union` result, or a cascade payload's entity), not the mutation's name |
| `when` fields exist on that type | `{"field": "statuss"}` on an `Order` with `status` |
| the module is on disk, with an extension the runtime loads | `runtime: "Wasm"` beside a `notify.ts` |
| `shared_dir` is a directory holding no function file, and a `deno.json` in `module_dir` maps `@shared/` to it (when `module_dir` exists) | `shared_dir = "functions"`, or `"@shared/": "./lib/"` beside `shared_dir = "functions/shared"` |
| a query's `function` names a **declared** function | `function = "preview_qoute"` |
| …whose trigger is `request:query` | a query bound to an `after:mutation` handler |
| every `request:query` function is named by a query | a declared function no field points at — it would load, the server would boot, and nothing would ever call it |
| no dispatch setting on a `request:query` function | `run_as`, `when`, `re_runnable`, `retry` — see below |
| a mutation's `function` names a declared `request:mutation` function, and every one is named by a mutation | a mutation bound to a `request:query` function; a `request:mutation` function no mutation names |
| nothing of a SQL write beside a mutation's `function` | `sql_source`, `operation`, `inject_params`, `invalidates_views`, `invalidates_fact_tables`, `changelog_pre_image`, `cascade`, `success_fields`, a `rest` override |
| `env` holds variable names, each once, and not on a `before:mutation` hook | `env = ["STRIPE-KEY"]`, a name listed twice, `env` on a hook that reads none |
| no setting a trigger kind does not apply | `run_as` on a `before:mutation` hook, `retry` on a `cron:` function — see [the table](#which-settings-each-trigger-kind-applies-1869) |
| nothing that lowers into SQL beside a `function` | `relay`, `count`, `inject_params`, `pagination_order`, `auto_params`, `rest_stream`, `jsonb_column`, `read_routing`, `cache_ttl_seconds`, `additional_views`, a `rest` override |
| `function` on a **nested** field | root fields only — see below |
| `operations` names a declared query or mutation, each once | `operations = ["ordres"]`, a name listed twice, or a subscription — see [`operations`](#the-operations-a-function-calls--operations-3176) |

The last one runs only when `module_dir` exists at compile time. The compiler is then
looking at the real project layout and a missing module is a typo it can name; when the
directory is absent it is plainly not looking at the deployment layout — a CI job
compiling before the `.wasm` artifacts are fetched — and refusing would block a
legitimate workflow over a fact it cannot observe. The server still checks at boot. It
is the same trade `--database` makes for column validation.

The trigger-grammar half of that list is **one rule with two call sites**
(`TriggerRegistry::validate_definitions`), not two copies: the server's schema loader
calls it too, because a compiled schema is an input it does not produce and a
hand-written or stale artifact must still fail at boot. It used to keep its own
`VALID_TRIGGER_PREFIXES` list instead, and that list had already fallen two trigger
kinds behind — `after:capture:` (#366) and `after:ingest:` were parsed and dispatched by
the registry and refused by the loader, so a valid schema could not boot.

The query ↔ function pairing is the same shape: `validate_query_bindings`, called by
the compiler and again by the loader; and so is the mutation ↔ function pairing,
`validate_mutation_bindings`.

### Sharing code between functions (#1651)

Code two functions share lives in one declared directory, and a function imports it
under one alias:

```text
functions/
├── deno.json          # for editors only
├── greet.ts           # import { greeting } from "@shared/text.ts";
├── shout.ts           # import { greeting, shout } from "@shared/text.ts";
└── shared/
    └── text.ts
```

```toml
# fraiseql.toml
[functions]
module_dir = "functions"
shared_dir = "functions/shared"
```

```json
{ "imports": { "@shared/": "./shared/" } }
```

`shared_dir` is opt-in and has no default. The `deno.json` line lets an editor and
`deno check` resolve `@shared/`. The engine never reads it, so `fraiseql compile` checks
that it agrees with `shared_dir` and refuses a drift, naming both paths. Only
`deno.json` is checked: a project that keeps its import map in `deno.jsonc` gets no
drift check.

**One form is importable: `@shared/<path>.<ts|js|mts|mjs>`.** Each of these is refused,
naming the module that wrote the import:

- any scheme (`https:`, `file:`, `data:`, `npm:`, `jsr:`, `node:`, …);
- a bare name, or a relative or absolute path;
- a `.`, `..` or empty segment, a backslash, percent-encoding or a control character;
- no module extension, a directory, a missing or non-UTF-8 file;
- import attributes (`with { type: "json" }`);
- a path that resolves outside `shared_dir`, through a link or otherwise.

A function's own file is never importable: `shared_dir` may not be `module_dir` or hold
it. Static `import`, `export … from` and `import()` follow the same rule.

**Everything a function imports is read when it loads**: at server boot, and by
`fraiseql functions invoke`. The loader walks the function's type-stripped code, follows
each import, and transpiles each shared module once. At run time the isolate imports
from that set alone: no import reaches the filesystem or the network. An `import()`
whose specifier is computed reaches only a module the function also imports literally.
An edit to a helper takes effect at the next boot.

Every invocation runs in a fresh isolate, so a shared module's top-level state starts
over each time: a module-level counter or cache does not carry over between calls.

A load reads at most 1 MiB per shared module, 8 MiB across them, and 256 of them; each
refusal names its limit. The function's own file is not counted.

**The function's hash** is a SHA-256 over the function's source and the source of each
shared module it imports. `fraiseql functions invoke` prints it (`hash: …`, `"hash"`
under `--json`) and the server logs it at load (`function module loaded`, with
`function` and `hash`). Both load through the same loader, so equal files give the
same hash. Nothing verifies it; it names what ran.

## Answering a request from a function (#1329)

Every trigger above is a **side effect**: something happened, and a function ran
because of it. None of them can compute and *return* a result without persisting
something first — which rules out a quote preview, a recommendation, an LLM-backed
answer, a BFF-style aggregation.

A `request:query` function can. A root query field declares the function that answers
it, in place of a `sql_source`:

```python
# schema.py
@fraiseql.function(trigger="request:query")
def preview_quote() -> None:
    """Runs from functions/preview_quote.ts."""

@fraiseql.query(function="preview_quote")
def quote_preview(sku: str) -> Quote | None: ...
```

```ts
// functions/preview_quote.ts
export default async function (event) {
  const { sku } = event.data;                 // the field's resolved arguments
  const rows = await Deno.core.ops.fraiseql_query(
    `query ($sku: String!) { price(sku: $sku) { amount } }`,   // read-only, as the caller
    JSON.stringify({ sku }),                                    // values go here, as variables
  );
  return { id: sku, total: computeTotal(JSON.parse(rows)) };  // the field's data
}
```

### What the engine keeps

Everything except the value. The function is asked for the field's **data**; the
engine still enforces `requires_role` and `requires_actor` before asking, applies
field-level RBAC — both the static `requires_scope` gate and the per-row dynamic
authorizer (#423) — to what comes back, projects the selection set at every depth
(nested objects as well as nested lists) and stamps `__typename`. That is the whole
argument for resolving inside the engine: a field resolved beside it would have to
re-implement each of those and would be wrong about one within a release.

The dynamic gate is the sharpest of them. A function-backed field returns documents
of the **same declared type** a SQL-backed one would, so a policy-gated field on that
type is gated here too — and an anonymous caller selecting one is refused before the
invocation, which also means an unauthorized request spends no isolate.

It also means a guest cannot invent a field the schema does not declare, or return
one the caller's scopes deny — the projector sees to both.

### Root fields only

There is no nested-field equivalent and there will not be one. A nested resolver runs
once per row, so a function there is an N+1 measured in V8 isolates. The compiler
refuses the nested spelling rather than documenting against it, and the read bridge
refuses a *guest* read of a function-backed field for the same reason — otherwise a
field that read itself would recurse, one isolate per level, until the query timed out.

### What it costs, in milliseconds

**~5–8 ms per invocation**, before the function does any work. Measured on a release
build with a trivial guest; ~2.65 ms of it is deno_core's own bootstrap.

Put beside this repository's own documented read latencies — ~5–15 ms cold, well
under 1 ms cached — that is the same order as a cold read and roughly 5× a cache hit.
It is a defensible price for computation SQL cannot express and a poor one for
anything a view could answer. The consequence worth acting on:

- **It is not cached.** FraiseQL's result cache keys and invalidates the rows of a relation, and
  a function-backed field reads none, so the function runs on every request. The reads the
  function makes through the read bridge are ordinary reads and are cached on their own terms.
  `cache_ttl_seconds` and `additional_views` are compile errors beside `function` (#1344): each
  would be accepted and never applied. A field whose answer is worth caching across requests is
  usually one a view can answer. Nor may a client or shared cache keep it: a response with a
  function-backed root answers `Cache-Control: no-store`, whatever its other roots allow.

### Which transports carry it

`/graphql` and **MCP**, because both go through the executor — MCP builds a GraphQL
document and hands it to `execute_with_security`, so it needed no change at all. That
is the practical payoff of resolving inside the engine rather than beside it.

**REST and gRPC do not carry it**, and they were each skipped for a different reason:

| surface | why it is skipped |
|---|---|
| REST route table | the surface is *derived* — it invents list/detail routes, filters and pagination from the type, and a function-backed field accepts none of them. The table reports the omission rather than mounting routes that would answer every request with "Query has no SQL source" |
| REST resource **embedding** | it resolves its target list query out of `schema.queries` directly, not from the route table, so it is the one REST path that could still have reached one. A type with both kinds embeds from its SQL-backed list query; a type whose only list query is function-backed embeds nothing |
| gRPC dispatch table | it answers a method by reading `vr_<type.sql_source>` directly and never consults a resolver. Registering one would have served the **type's rows in place of the function's answer** — a wrong result that looks like a right one, which is worse than an absent method |
| `EXPLAIN` | it reports a database plan and there is none. The refusal says so, and points at the reads the function makes through the bridge, each of which has its own plan under its own query name |

The gRPC row is the one worth remembering. Every other gap in this list fails loudly;
that one would have failed silently, and only enumerating the query-selection sites
found it — not review of the paths anyone was thinking about.

### Identity, and the reads it makes

The function runs **as its caller**. Its `fraiseql_query` bridge is the read-only,
caller-scoped one from #1328 — the same object, not a second one — so it can never
surface a row the caller could not have read itself, and an anonymous request reads
anonymously.

That last part is load-bearing on an RLS deployment. The engine's anonymous-read
refusal governs *this query's own read*, and a function-backed field issues none: what
the function reads goes through the bridge, where the same refusal applies to *that*
read. So a function that reads fails closed on its own read, and one that only
computes still answers an unauthenticated visitor — which is the case the field is
for.

### Timeouts

An invocation that overruns yields a GraphQL error naming the field, not a dropped
connection. Two knobs, each doing one thing:

| | Who sets it | Default |
|---|---|---|
| the function's `timeout_ms` | the **author**, about their own function | none |
| `FRAISEQL_FUNCTIONS_REQUEST_QUERY_BUDGET_MS` | the **operator**, for functions that declare none | 5 000 ms (`0` disables, logged loudly) |

The declaration wins over the default rather than being capped by it: a cap would
silently overrule a number the author wrote down, and the request is bounded either
way by the executor's own `query_timeout_ms`.

### What may not be declared beside it

A `request:query` function is not a dispatch, so `run_as`, `when`, `re_runnable` and
`retry` are compile errors on one. `run_as` is the one that matters: it is an
authority ceiling, and a security setting accepted and never applied reads as a
granted authority.

On the query side, everything that lowers into SQL is refused likewise — `relay`,
`count`, `pagination_order`, `auto_params`, `rest_stream`, `jsonb_column`,
`read_routing`, `cache_ttl_seconds`, `additional_views`, a `rest` route override, and
`inject_params`.
`inject_params` is the sharp one: it is how a query is scoped to the caller's tenant,
and dropping it does not break a field, it **widens** one.

### The retired name-dispatched route

`POST /functions/v1/{name}` was a library-only route — mounted by
`Server::with_functions`, which the stock binary never called — that dispatched by
function name and ignored the trigger. It was retired with this decision, so there is
one path from a request to a function rather than two that drift. `http:` triggers
stay refused (#871); they can be revisited on evidence of a case a typed root field
cannot serve.

## Answering a mutation (#1653)

A `request:mutation` function answers a root mutation field the way a `request:query`
function answers a query. The mutation declares `function = "<name>"` in place of
`sql_source`:

```python
# schema.py
@fraiseql.function(trigger="request:mutation", env=["TAX_REGION"])
def place_order_fn() -> None:
    """functions/place_order_fn.ts writes the order and its lines."""

@fraiseql.mutation(function="place_order_fn")
def place_order(label: str) -> Order: ...
```

**The mutation's own gates run first**: its role, its actor types, its argument
validation and its `before:mutation` chain, on the arguments the function will be
handed. A refusal there means the function never runs.

**The function writes as its caller.** Its `fraiseql_query` bridge is caller-scoped
like the `request:query` one, but it also carries mutations. Each write goes through
the engine's security path as the caller, and meets that mutation's gates and RLS. The
change log records the caller as the actor. That is why `run_as` is a compile error on
a `request:mutation` function: a ceiling would let anyone who may call the mutation
write as another identity.

**Its answer is the mutation's data.** The engine projects it through the selection,
with field-level authorization, as it does a query function's answer.

**Each write fires its observers once.** A write the function makes fires the
`after:mutation` functions for that entity, as a client's write would. A function
dispatched from one of those writes through its own bridge at depth 1, and a
depth-1 write fires nothing, so a function that writes the entity that fired it stops
there rather than looping.

**Writes are not one transaction.** Each `fraiseql_query` call commits on its own. A
function that needs all-or-nothing calls one mutation whose SQL function does all of
it. For the same reason, a REST bulk insert of a function-answered mutation is
refused: it could not commit all items or none.

As with queries, a function may not call a field another function answers through
its bridge, and a function-answered mutation's timeout falls back to the request
budget (see [Timeouts](#timeouts)).

## Crate Dependencies

```text
fraiseql-functions
├── fraiseql-error
├── fraiseql-core (optional)
├── fraiseql-db (optional)
├── fraiseql-observers
└── fraiseql-storage (optional)
```

## Testing

```bash
cargo nextest run -p fraiseql-functions --features runtime-wasm,runtime-deno,host-live
cargo test -p fraiseql-server --test platform_e2e_test  # E2E tests
```

> **Use `cargo nextest`, not `cargo test`, for the Deno runtime.** Each test that
> spins up a V8 isolate does so on a fresh thread; the shared-process `cargo test`
> harness can `SIGSEGV` when several isolates are created in one process. Nextest
> runs each test in its own process (fresh V8 platform), which is how CI runs them.

## Authoring: the local invoke harness (`fraiseql functions invoke`)

A function author does not need a running server, a database, or the network to
test a function — `fraiseql functions invoke` runs a compiled function in a **real
V8 isolate** against a fixture payload, with **mocked host ops**, and prints the
result plus every host-op call the guest made. It is the author's inner loop:
fixture → run → observe. Built into the CLI behind the opt-in `functions-invoke`
feature (V8 is ~30 MB, so the stock CLI stays lean).

```bash
# A matching payload runs; --explain shows why the `when` predicate did/didn't fire.
fraiseql functions invoke notifyApproved --payload event.json --explain

# Mock the host ops the function calls (a request matching no mock fails loud).
fraiseql functions invoke syncDeal --payload deal.json \
    --mock-http http.json --mock-query query.json --idempotency-token abc123

# A data-dependent before:mutation rule: the payload IS the mutation's arguments,
# and --mock-query stands in for the read (#1328). The harness prints the decision
# the chain would reach, not just the guest's raw return value.
fraiseql functions invoke creditLimit --payload args.json --mock-query credit.json
#   decision: ABORT `placeOrder` — amount 900 exceeds the remaining credit of 600
```

The module is loaded exactly as the server loads it (from the compiled schema's
`module_dir`). Host ops are answered by a recording mock: `fraiseql_query` /
`fraiseql_http_request` from `--mock-query` / `--mock-http` (a matched entry → its
canned response; a miss against a configured mock **fails loud**, surfacing as a
guest error). A `--mock-query` entry is `{query_contains?, variables?, response}`:
`query_contains` matches a substring of the query text, and `variables` matches only a
call bound with exactly those variables, so a mock for one customer does not answer the
read of another. Other ops return benign defaults so a first run reveals which ops a
function calls before its mocks are written: `fraiseql_storage_download_url` answers a
placeholder link in the reserved `.invalid` domain,
`https://storage.invalid/<bucket>/<key>?expires_in=<secs>`, and records the tenant and
filename the guest named. `--idempotency-token` injects the token the guest reads via
the host op.

**Payload fixtures** are validated against the trigger kind — an `after:mutation` /
`after:capture` fixture is `{ "event_kind": "update", "old": {…}, "new": {…} }` (a
bare object is treated as an insert's `new` image); a **`before:mutation`** fixture
is the mutation's resolved *arguments* object (`{ "input": {…} }`), because the write
has not happened and there are no row images; a **`request:query`** fixture (#1329)
is the query field's resolved arguments object (`{ "sku": "ABC-1" }`), for the same
reason. The `when` predicates (#597) are evaluated *before* any isolate spins, so a
non-matching payload costs nothing.

The `request:query` payload is built by the same routine the server calls
(`request_query_payload`), not by a second copy of the shape. One difference is
unavoidable and is stated rather than hidden: a real invocation carries the name of
the *query field* that named the function, and the harness has no schema to find it
in, so it stands in the function's own name.

For a `before:mutation` function the harness also prints the **decision** —
`ABORT <mutation> — <reason>`, `PROCEED (arguments unchanged)`, or `PROCEED with
rewritten arguments: …` — resolved through the same function the server's chain
decides with, so the harness cannot tell an author one thing while the server does
another. Under `--json` it is a `{"mutation", "decision", "arguments_or_reason",
"rewritten"}` object, so a CI check can assert that a rule refuses a given input.

**Exit codes** are scriptable in CI: `0` = ran; `3` = the `when` predicate did not
match (nothing would fire); `4` = the guest errored; `1` = a config/harness error.

### Typed guest payloads (`functions.d.ts`)

`fraiseql generate-client typescript` emits a `functions.d.ts` alongside the client
whenever the compiled schema declares functions. It gives a function author editor
type-checking for both halves of a function:

- **The host surface** — an ambient `Deno.core.ops.fraiseql_*` declaration
  (`FraiseqlHostOps`), so `fraiseql_query` / `fraiseql_http_request` / … are typed.
- **The event payload** — one interface per function, derived from its trigger. An
  `after:mutation` / `after:capture` function on entity `E` gets
  `{ event_kind, old: E | null, new: E | null }` (with `E` imported from the generated
  `./types`); `cron` gets its schedule context; `after:ingest` gets the inbound-message
  shape. An entity the schema does not define falls back to `unknown` rather than a
  dangling reference. A `request:query` function (#1329) gets a **discriminated union**
  over the root fields that name it — `{ field: "quotePreview"; arguments: { sku: string } }`
  — so a guest answering two fields can tell which one it was invoked for. It is a union
  even when only one field names the function, so the shape a guest destructures does not
  change the day a second one does.

```typescript
import type { NotifyUserEvent } from "./functions";
// `import type` is erased by the runtime's type-stripper; it is authoring-only.
export default async (event: NotifyUserEvent) => {
  if (event.new?.status !== "approved") return;
  await Deno.core.ops.fraiseql_query(/* … typed host op … */);
};
```

> Tracked follow-ups: `cron` / `after:ingest` payload *synthesis* in `invoke`, and a
> `--record` mode that captures real host-op traffic into the mock files for golden replay.

## See Also

- [Storage Architecture](storage.md) -- Object storage backends
- [Architecture Overview](overview.md) -- System-wide architecture
