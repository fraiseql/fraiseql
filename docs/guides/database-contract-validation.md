# Validating the database contract (`--against-db`)

FraiseQL compiles your schema to SQL calls that the server makes at runtime, but
two things are only mirrored *by hand* between the compiled schema and your
PostgreSQL functions:

1. The **server↔database mutation contract** — which function the server calls
   for each mutation, with which arguments, and which columns it decodes back.
2. **Internal PL/pgSQL calls** — one of your functions calling another.

PostgreSQL does not validate either at `CREATE FUNCTION`/`compile` time (it
defers PL/pgSQL body analysis to runtime), so drift surfaces as an opaque 500
the first time the affected path runs. Two CLI checks catch this at CI time
instead, against a live database, without booting a server.

> Both checks are PostgreSQL-only and read-only. Neither invokes a mutation, so
> they have no database side effects.

## `validate --against-db` — the mutation contract (#397)

```bash
fraiseql-cli validate --against-db "$DATABASE_URL" schema.compiled.json
```

For each database-backed mutation it verifies, against `pg_proc` and the
function's return type:

**Call binding**

- `sql_source` resolves to **exactly one** function (catches *function does not
  exist* and *function is not unique*).
- The function's input arity equals what the runtime sends: the positional
  arguments (flat arguments, the flattened fields of a single `input` object, or
  — on the update path — a single `jsonb` payload) **plus** the trailing
  injected (`@inject`) parameters.
- On the update path, the first parameter is `jsonb`.
- The trailing parameter names match the inject keys, in order (the server binds
  inject values positionally, so a reordering silently mis-binds them).

**Response shape**

- The result row carries `succeeded` and `state_changed` (both `boolean`) — the
  columns the server *requires* to decode `MutationResponse`.
- Any optional `MutationResponse` columns it declares (`error_class`,
  `http_status`, `entity`, …) have compatible types. `error_class` may be `text`
  or a project enum.

**Literal stamps**

- A literal `entity_type` the function body stamps must be a type the mutation can return
  on that outcome — the same set the server enforces
  ([mutation-response](../architecture/mutation-response.md#the-type-an-outcome-is-served-as)):
  `fraiseql.mutation_ok(…, p_entity_type => 'User')` on a success,
  `fraiseql.mutation_err(…, p_entity_type => 'DuplicateEmailError')` on a failure (by name
  or position), and `result.entity_type := 'User'` against either. Any other literal is an
  error: the server would refuse that write as a contract error and roll it back. Only
  literals are read (a variable or an expression is left to the server); comments and
  string contents are skipped; `plpgsql` and `sql` bodies only.

The same check runs in `fraiseql compile --database` (failing the build) and
`fraiseql doctor --against-db`.

Error-severity findings fail the command (exit code 1) so it gates CI; warnings
(e.g. an advisory inject-name mismatch, or a function whose response shape can't
be introspected) do not. Add `--json` for a machine-readable report.

**Out of scope.** The *behavioural* response invariants (`succeeded ⇒
error_class IS NULL`, `¬succeeded ⇒ error_class IS NOT NULL ∧ ¬state_changed`,
`http_status ∈ 100..=599`) are properties of the function's runtime output and
are only observable by invoking the mutation — which would have side effects.
This static check verifies the *shape*, not the *behaviour*.

## The function a query reads (#1690)

A query declaring `"sql_source_kind": "function"` reads `SELECT data FROM fn($1, …)`
([authoring](../authoring-ir-format.md#query-read-from-a-function)). `compile --database`
(failing the build) and `validate --against-db` check, against `pg_proc`:

- the function exists, as an overload taking exactly the parameters the server binds: the
  query's arguments without the auto-params, with each parameter filled from `where`
  (`from_where`, #1744) at its place, then one per inject param. Two overloads of that
  arity are refused, because the parameters are bound untyped and the call would be ambiguous;
- it returns a set (`RETURNS TABLE(…)` or `RETURNS SETOF …`);
- it returns its document column, `data`, as `json` or `jsonb`;
- it is not `VOLATILE`. A read may be cached, retried or served from a replica, so a function
  that writes belongs in a mutation.

The boot check (`validate_sql_sources`) and `validate --against-db` also report a missing function
root as an unbacked function, with the `EXECUTE` privilege checked like a mutation's.

**Out of scope.** Parameter types are not compared with argument types, nor parameter names with
argument names. The binding is positional, so declare the arguments in the function's parameter
order. The replica readability check (#1390) follows a view to the tables it reads; it cannot
follow a function's body, so an UNLOGGED table read by a function root is not reported.

## `doctor --against-db` — internal-call resolution (#409)

```bash
fraiseql-cli doctor --against-db "$DATABASE_URL" --schemas app,core
```

This runs a PL/pgSQL **body-resolution** pass: for each managed function in the
listed schemas, it resolves every call inside the body against the live catalog
and reports unresolved internal calls (e.g.
`function helper.error_detail_not_found(unknown, uuid, unknown) does not exist`)
as failed doctor checks. This is the *internal-call* analogue of
`validate --against-db`, which only sees a mutation's server-facing signature.

The pass uses the [`plpgsql_check`](https://github.com/okbob/plpgsql_check)
extension. When it is **not installed** (the common case on managed Postgres),
the pass is **skipped with a warning** and an install hint rather than failing —
so `doctor` stays usable everywhere. `--schemas` defaults to `public`.

## `doctor --against-db` — the index a page is ordered by (#1307)

The same run reports the indexes that would remove a sort from every paginated
read. Since #1287 a client sort over a non-unique key is tie-broken by the entity
identity, which is what makes a page a slice of a sequence; the order is correct
either way, but what it costs depends on indexes only the schema author can create.
Measured on 200 000 rows, `ORDER BY status, pk_invoice`:

| indexes on the base table | plan |
|---|---|
| `(status)` and `(pk_invoice)` separately | `Incremental Sort`, presorted key `status` |
| `(status, pk_invoice)` | `Index Scan`, no sort |

Two findings, both warnings — the query is correct, so this never fails a run:

```text
[!] Pagination index   invoices: status indexed on 'tb_invoice' without pk_invoice
                       following — an incremental sort per page
     → CREATE INDEX ON tb_invoice (status, pk_invoice);

[!] Pagination index   invoices: nothing on 'tb_invoice' leads with pk_invoice, so
                       every page sorts the whole relation
     → CREATE INDEX ON tb_invoice (pk_invoice);
```

The second is the larger cost and the more common case. Apply the statement and the
check goes quiet on the next run.

Indexes are read from the view's **base** relation, resolved through `pg_rewrite`
rather than from a `v_`/`tb_` naming convention — a view carries no indexes of its
own, so introspecting the `sql_source` directly could only ever report "no index".
A view that reads more than one relation is reported as such rather than guessed at:
there is no single table to index without reading the view body.

## `doctor --against-db` — the health of the TVIEWs the schema reads (#1392)

When a source the schema reads is a pg_tviews TVIEW, or a view over one (recognised from
pg_tviews' catalog, never by a `tv_` prefix), `doctor` reports each piece of advice
`tviews.pg_tviews_profile()` gives for it:

```text
[!] pg_tviews health   p1392.tv_book: fk_author has no index: a cascade into p1392.tv_book
                       scans the whole table. Run pg_tviews_ensure_propagation_indexes('book')
[!] pg_tviews health   p1392.tv_book: GIN index tv_book_data_gin on data never scanned since
                       statistics reset (never)
```

A TVIEW with no advice passes; a schema that reads none gets no check. Index advice for a
TVIEW (the pagination index above) states the write cost when the advised key reads
`data`: every refresh rewrites `data`, so such an index disables HOT updates for the table,
and the alternative is a structural column of the TVIEW.

The server reports the same TVIEWs on `/metrics`, labelled by TVIEW:
`fraiseql_tview_hot_ratio`, `fraiseql_tview_dead_tuples`, `fraiseql_tview_updates`,
`fraiseql_tview_hot_updates` and `fraiseql_tview_warnings` (the number of pieces of advice).
The profile reads catalogs only (about 5 ms for two TVIEWs on PostgreSQL 18).

The same TVIEWs report their refresh counters from `tviews.stats` (#1551), with the same
label, so the two series join on `tview`. Each is a counter, cumulative since the database
server started or the TVIEW's counters were reset (`tviews.pg_tviews_reset_stats`):

| Metric | `tviews.stats` column |
|---|---|
| `fraiseql_tview_view_recomputes_total` | `view_recomputes` |
| `fraiseql_tview_noop_skipped_total` | `noop_skipped` |
| `fraiseql_tview_patch_captured_total`, `_patch_applied_total`, `_patch_fallbacks_total` | the direct-patch columns |
| `fraiseql_tview_propagation_pruned_total` | `propagation_pruned` |
| `fraiseql_tview_rows_written_total`, `fraiseql_tview_rows_deleted_total` | `rows_written`, `rows_deleted` |
| `fraiseql_tview_full_refreshes_total` | `full_refreshes` |
| `fraiseql_tview_refresh_seconds_total` | `refresh_ms`, in seconds |

`fraiseql_tview_stats_reset_timestamp_seconds` says when a TVIEW's counters started, and
`fraiseql_tview_stats_untracked` is 1 for a TVIEW pg_tviews counts nothing for (its
statistics table was full); such a TVIEW reports no counter rather than zeros.

`tviews.stats` needs `shared_preload_libraries = 'pg_tviews'`. When the schema reads a
TVIEW, `fraiseql_tview_stats_available` is 1 when the database serves the view and 0 when
it does not (pg_tviews not preloaded, or a release older than the view); with 0 the health
series above are still reported, and no counter is.

## `doctor --against-db` — account emails a sign-in can reach

Account linking looks an email up lowercased and trimmed. When the database has an
`auth.tb_user`, `doctor` warns about the accounts that lookup cannot reach as one:

```text
[!] Account email spelling   platform: accounts user_3c6c…, user_9a1f… have the same
                             email in different case
[!] Account email spelling   2 account(s) store an email with capitals or surrounding spaces
```

Two accounts in one account space (a tenant, or the platform) whose emails differ only in
case are one person with two accounts: a sign-in reaches only the one stored lowercased.
Merge them by hand. An account whose email is not stored lowercased is not found at all,
and the sign-in opens a new one beside it: provision it again from the IdP (SCIM stores
the email lowercased), or lowercase the column once no pair remains. Accounts are named by
`user_id`, never by email, so the report is safe to keep in a CI log.

The check reads with `row_security = off`, so it never passes a table whose row policies
hide accounts from the connecting role: it warns that it could not read the table instead.
Run it as the table's owner.

The check trims the same whitespace account linking trims. It lowercases with
PostgreSQL's `lower()`, which can differ from linking's on a few non-ASCII letters, so an
address that differs only in one of those is reported as it reads in SQL.

## Suggested CI usage

```bash
# Fail the build on any server↔database mutation-contract drift.
fraiseql-cli validate --against-db "$DATABASE_URL" schema.compiled.json

# Surface broken internal callers (where plpgsql_check is available).
fraiseql-cli doctor --against-db "$DATABASE_URL" --schemas app,core
```
