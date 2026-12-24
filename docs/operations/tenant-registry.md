# Tenant and domain registration

With `[tenancy.runtime] enabled = true`, the server routes each request to a per-tenant
executor. The tenants and custom domains it knows are registered at run time through the
admin API. Where they are kept depends on `[tenancy.persistence]`:

- **Off (the default):** they are held in the server process's memory only. Nothing
  writes them to the database and nothing reloads them at boot: whatever registers your
  tenants must register them again after every start, on every replica
  ([What a restart loses](#what-a-restart-loses)).
- **On:** every registration, domain mapping, suspension and deletion is written to the
  tenant registry in schema `fraiseql_control` before it takes effect, with its event. A
  starting server serves every stored tenant again before it accepts a request
  ([Kept tenants](#kept-tenants)).

## The routes

The write routes take `admin_token`. The read routes take `admin_readonly_token` when it
is set, and `admin_token` otherwise:

| Route | Effect |
|---|---|
| `PUT /api/v1/admin/tenants/{key}` | Register a tenant, or replace its registration: schema, connection, quota and budgets |
| `DELETE /api/v1/admin/tenants/{key}` | Remove the tenant. While domains map to it, the answer is 409 naming them: remove each mapping first. With `?purge=true`, a schema-isolated tenant's schema is dropped too (see [Purging a tenant](#purging-a-tenant)) |
| `POST /api/v1/admin/tenants/{key}/suspend`, `…/resume` | Refuse the tenant's requests (503 with `Retry-After`), or serve them again |
| `PUT /api/v1/admin/domains/{domain}` | Map a `Host` to a tenant key: `{"tenant_key": "acme"}`, replacing the domain's mapping if it has one; 400 when `{domain}` is not a host name |
| `DELETE /api/v1/admin/domains/{domain}` | Remove the mapping |
| `GET /api/v1/admin/tenants`, `…/{key}`, `…/{key}/health`, `…/{key}/events` | Read the registry and the tenant lifecycle events |
| `GET /api/v1/admin/domains` | Read the domain mappings |

A tenant's `status` is `active`, `suspended`, `held` (stored, not restored: see
[Held tenants](#held-tenants)) or `purging` (its purge began and is not finished: see
[Purging a tenant](#purging-a-tenant)). Its events, on `…/{key}/events`, are `created`,
`config_changed`, `suspended`, `resumed`, `deleted`, `domain_mapped`, `domain_unmapped` and
`purge_started`.

The request bodies are described with the features that use them:
[tenant storage quota](tenant-storage-quota.md), [actor cost budgets](actor-policies.md),
[read replicas](read-replicas.md).

### The tenant's connection

A registration names the tenant's database in one of two ways, and each mode accepts
exactly one:

- **`connection`**, without `[tenancy.persistence]`: the pool configuration itself, its
  URL included. A body that sends `connection_ref` instead is refused: nothing would read
  it.

  ```json
  { "schema": { "…": "…" },
    "connection": { "connection_string": "postgres://app:…@acme-db/app" } }
  ```

- **`connection_ref`**, with `[tenancy.persistence]`: references into the server's secrets
  backend, never a URL. Each names one of the tenant's own slots under
  `secret_ref_prefix`: `<prefix>/<key>/primary` holds the URL of its primary, and
  `<prefix>/<key>/replica/<n>` the URL of read replica `n`, listed from 0 in order. A
  reference to any other path, another tenant's slot included, is refused before the
  backend is asked. A body that sends `connection` is refused: its URL would be stored.

  ```json
  { "schema": { "…": "…" },
    "connection_ref": {
      "secret_ref": "fraiseql/tenants/acme/primary",
      "read_replica_secret_refs": ["fraiseql/tenants/acme/replica/0"],
      "max_connections": 10
    } }
  ```

  `max_connections`, `connect_timeout_secs` and `idle_timeout_secs` are accepted beside the
  references, with the defaults `connection` has. A reference that cannot be read
  answers 503; an answer never carries the URL a reference resolved to.

## Kept tenants

```toml
# server.toml
[tenancy.runtime]
enabled = true

[tenancy.persistence]
enabled = true
secret_ref_prefix = "fraiseql/tenants"
```

Persistence needs:

- **`[control.database]`**: the registry's tables live in schema `fraiseql_control` and are
  created at boot on the control role, which the engine's role cannot reach. A server
  with `[tenancy.persistence]` and no `[control.database]` refuses to start, naming both.
- **A secrets backend with paths**: `FRAISEQL_SECRETS_BACKEND=vault` or `file`. With no
  backend, or with `env` (whose names cannot be confined to a tenant's slots), the server
  refuses to start.
- **A build with the `secrets` feature**; configuration refuses persistence without it.

Every change the admin API makes is written to the registry, with its lifecycle event, in
one transaction, and only then applied to the running server. A change the registry
refuses is not applied, and the answer is 503. The events route reads the events back
from the registry, newest first, and a deleted tenant's events stay.

A change runs to its end once the server has received it, even when the client
disconnects or the request times out, so the server never serves a tenant otherwise than
the registry keeps it. Changes to one tenant, and to one domain, run one after the other,
and the registry's transactions run one at a time across every server sharing it.

- A change the registry refuses, or that fails before its commit is sent, answers 503
  (409 with the reason when the registry refuses it outright). The server then reads the
  tenant back and serves it as the registry holds it.
- A change whose commit is sent and not answered is looked up by the id its event is
  written with, once any write in flight has ended: it is then made, or answered 503 as
  above.
- When the registry cannot be read to learn it, the answer is 503 with the code
  `CHANGE_OUTCOME_UNKNOWN`, and the tenant's events show whether the change was stored.
  The server reads the tenant back and serves it as the registry holds it; when it cannot
  read it either, it refuses the tenant's requests (503 with `Retry-After`) and reads
  again every few seconds, and before the next change to it, until it can.

A change holds its tenant, or its domain, until the registry answers its write, even
after its request has timed out: a registry that stops answering holds back the next
change to the same tenant or domain until it answers or its connection fails.

### Purging a tenant

`DELETE …/tenants/{key}?purge=true` records that the tenant's purge began and stops
serving it, then drops its schema, then deletes its registration. The registry refuses to
begin a purge while a domain maps to the tenant, whichever replica mapped it: the answer
is 409 naming each domain to remove first, and nothing is dropped.

A purge that stops partway, because the schema could not be dropped or the registration
could not be deleted, leaves the tenant with the status `purging`: it is never served
again, and is not registered again, suspended or resumed. Send the same `DELETE` again to
finish it. A server that starts finishes every purge it finds begun; when the tenant's
database does not answer, the tenant is held and the purge finishes once it answers.

The registry's table gains a `purging` column for this. The server adds it at boot, as
it creates the registry's tables.

A domain maps to a stored tenant through a foreign key: the registry refuses to delete a
tenant while a domain maps to it, as the API does. A domain is stored as a request's
`Host` is compared (see [A host no tenant is served on](#a-host-no-tenant-is-served-on)),
so it is removed under any spelling it could be mapped with.

### At boot

Before the server accepts a request, it reads the registry. A registry the control role
cannot read refuses the boot: the server does not serve a partial list.

Each stored tenant is registered again as its registration was: the same schema gates,
quota checks and pool build, its references resolved through the secrets backend. Its
domains map to it again and a suspended tenant stays suspended.

### Held tenants

A stored tenant that cannot be served is **held**, not dropped. Its own requests answer 503
with `Retry-After: 30`, naming the tenant and nothing of the reason. Every other tenant is
served. While a tenant is held:

- `GET /api/v1/admin/tenants/{key}` answers with `"status": "held"` and a `held` object:
  the `reason`, whether it is `retried`, and `since_unix_secs`. The reason names what
  failed, never a connection URL or a credential.
- `GET /api/v1/admin/tenants` lists it under `held`, with the same `reason`, `retried`
  and `since_unix_secs`; `…/{key}/health` answers 503 with the reason.
- `fraiseql doctor --server <url> --admin-token <token>` reads that list and reports each
  held tenant: a tenant a check refused fails the run, naming the check; one held for the
  retry warns.
- `/health` answers `degraded`, with the number of held tenants under `tenants.held`, and the
  gauge `fraiseql_tenants_held` counts them. The status code stays 200.
- It can be registered again (`PUT`), which serves it if the registration succeeds, or
  deleted. It cannot be suspended or resumed, and no domain can be mapped to it. Registered
  again, it is served as it was stored: suspended, if it was stored suspended.

Why it is held decides what happens next:

| Reason | Example | Retried |
|---|---|---|
| Its own database does not answer | the pool cannot connect | Yes, every `retry_interval_secs` (default 30) |
| A secret it names cannot be read | the backend does not return it, or cannot be reached | Yes, every `retry_interval_secs` |
| A check refuses it under the configuration the server boots with | a moved `secret_ref_prefix` (a reference outside the tenant's own slot), a quota or schema gate the server now refuses | No |
| Its stored row does not verify | a column edited out of shape | No |

A retried tenant is served as soon as its database answers and its secrets are read, suspended from its first
request if it was stored suspended. A retry never overrides what the admin API did in the
meantime: a tenant registered again or deleted while it was held keeps that change. A
tenant that is not retried stays held until it is registered again or deleted.

## A host no tenant is served on

An anonymous request that names no tenant (no token, no `X-Tenant-ID`) is routed by its
host: its `Host` header or, over HTTP/2, its `:authority`. A mapped host is served by its
tenant. The default tenant answers only on the hosts listed in `default_hosts`. Any other
host, and a request that names no host at all, is answered
`421 Misdirected Request` with the code `MISDIRECTED_REQUEST` and a body that does not
repeat the host:

```toml
# server.toml
[tenancy.runtime]
enabled = true
default_hosts = ["api.example.com"]
# unmapped_host = "default"   # serve every unmapped host from the default tenant
```

`unmapped_host = "refuse"` is the default. `unmapped_host = "default"` restores the
earlier answer, where the default tenant serves every host no tenant is mapped to. The
server reports both settings when it starts. If it refuses with `default_hosts` empty, it
also warns that every anonymous request naming no tenant will be refused.

Host names are compared as follows, both in `default_hosts` and in the domain mappings:

- letter case is ignored;
- one trailing dot is ignored;
- a port is ignored.

`API.Example.com.:8443` is therefore `api.example.com`. A bracketed IPv6 address keeps its
brackets (`[::1]`). An entry in `default_hosts` is a bare host name: the server refuses to
start when one has a scheme, a port or a path. A domain mapped again under another spelling
replaces its mapping, as an exact repeat does.

A few cases are answered differently:

- **The 421 comes before any authentication requirement.** A route that requires
  authentication answers `421` on an unmapped host, not `401`: the host is wrong whoever
  asks.
- **`X-Tenant-ID` is handled as before, whatever the host.** A registered tenant is
  served, and an unregistered one is refused as not authorized.
- **An authenticated request is served its token's tenant, and its host is not checked
  against this rule.** A token that binds no tenant is served by the default executor when
  the request names no tenant, as before.
- **The storage admin (`storage_token`) is held to the same rule.** With no `X-Tenant-ID`,
  it reaches the default tenant only on one of `default_hosts`.
- **When both `Host` and `:authority` are present, `Host` is used.**
- **gRPC is outside host routing.** The gRPC service serves the executor it is built with
  and dispatches no tenants, so it is not built for a deployment that runs the tenancy
  runtime: see [gRPC](../architecture/grpc.md#mounting-it-as-an-embedder).
- **Arrow Flight calls are authenticated.** Each one resolves its tenant from its session,
  so this setting changes nothing for Flight.
- **MCP answers a refused tool call inside the protocol,** as it does any refused tool
  call.
- **Each refusal is recorded at admission's tenant step,** with the requested host, for
  the operator.

## What a restart loses

Without `[tenancy.persistence]`, the server starts with an empty registry, holding only the
default executor, and an empty domain map. After a restart, or a crash, or a rolling
deploy:

- every tenant registered with `PUT /api/v1/admin/tenants/{key}` is gone, and so is its
  suspended state, quota and budget;
- every domain mapping is gone;
- the lifecycle events returned by `…/{key}/events` are gone.

Until a tenant is registered again, a request that names it (by its token's tenant claim
or by `X-Tenant-ID`) is refused as not authorized: the tenant is not registered. An
anonymous request whose `Host` is no longer mapped is answered as any host no tenant is
served on ([above](#a-host-no-tenant-is-served-on)): `421`, unless the host is one of
`default_hosts` or `unmapped_host = "default"`.

With `[tenancy.persistence]`, nothing of this is lost: a restart serves the stored tenants
again, or holds them with the reason.

## More than one replica

Each server process has its own registry and its own domain map in memory, and nothing
keeps them in step while they run. A `PUT` sent through a load balancer registers the
tenant on the one replica that received it; the others still refuse the tenant, or answer
its domain as a host no tenant is served on. The same holds for `DELETE`, `suspend` and
`resume`.

Without `[tenancy.persistence]`, address every replica's admin API directly, not through
the load balancer, and treat the registrations as configuration your own provisioning
owns: keep the list outside FraiseQL, and apply it to each replica when it starts and
whenever it changes. A replica that serves traffic before it has been given the list
refuses those tenants' requests in the meantime. Each replica's `…/events` lists only the
operations it received.

With `[tenancy.persistence]`, every replica sharing the control database writes to and
reads from one registry, and a replica that starts serves every stored tenant. A change
made on one running replica reaches the others only when they restart: restart them after
it. Until then a replica acts on what it loaded:

- it refuses a tenant registered elsewhere since it started, and a `PUT` of that tenant
  sent to it answers 503: it would create a tenant the registry already holds;
- it still serves a tenant deleted elsewhere, and a `PUT`, `DELETE`, suspension or
  resumption of that tenant sent to it answers 503: the registry no longer holds it;
- a suspension or a domain mapping made elsewhere is not in force on it.

`…/events` lists every stored change, whichever replica received it.

Replicas following each other's changes while they run, without a restart, is tracked in
#3370.
