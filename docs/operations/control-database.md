# The control database role

Some of what the server keeps in PostgreSQL decides who it lets in: the tenant administrator
tokens, the roles, permissions and role assignments the RBAC management API writes, the
API keys kept in the database, the token revocations kept there, and the object-storage
bucket policies pushed over the admin API. That
state lives in a schema of its own, `fraiseql_control`, owned by a PostgreSQL role of its own,
the control role, which the server reaches through a pool of its own.

The engine's role, which runs your queries and mutations, holds nothing on `fraiseql_control`.
A statement that runs as the engine's role, whatever it is, cannot read or change a tenant
administrator token, a role assignment, an API key, a revocation or a bucket policy.

`[control.database]` names the control role's connection:

```toml
# server.toml
[control.database]
url_env = "FRAISEQL_CONTROL_DATABASE_URL"  # the environment variable that holds the URL
pool_max = 2                               # optional: the most connections (default 2 or 10)
pool_min = 0                               # optional: connections kept open (default 0)
acquire_timeout_secs = 30                  # optional: how long a caller waits (default 30)
```

```sh
export FRAISEQL_CONTROL_DATABASE_URL="postgresql://fraiseql_control:<password>@db:5432/app"
```

When `pool_max` is unset, the pool holds 2 connections while the admin routes are its only
users, and 10 once a store that requests read is configured (API keys or token revocations
kept in the database): every request that presents a key or a token then waits on this
pool. Set `pool_max` to size
it yourself; it always wins.

The configuration carries the variable's name, never the URL. The server reads the URL at
boot, and its logs name the variable, never its value. The pool connects with the same
`[database_tls]` settings as the engine's pool, and every connection pins its `search_path`
to `pg_catalog, fraiseql_control`.

## Which tables it holds

| Table | Written by |
| --- | --- |
| `fraiseql_control.tb_admin_token` | `POST /api/admin-tokens` (tenant administrator tokens) |
| `fraiseql_control.fraiseql_roles` | `/api/roles` |
| `fraiseql_control.fraiseql_permissions` | `/api/permissions` |
| `fraiseql_control.fraiseql_role_permissions` | `/api/roles/{id}/permissions` |
| `fraiseql_control.fraiseql_user_roles` | `/api/user-roles` |
| `fraiseql_control.fraiseql_permission_audit` | every change made through the RBAC API |
| `fraiseql_control.tb_api_key` | `/api/v1/admin/api-keys` (API keys, `[security.api_keys] storage = "postgres"`) |
| `fraiseql_control.fraiseql_revoked_tokens` | token revocation (`[security.token_revocation] backend = "postgres"`) |
| `fraiseql_control.fraiseql_revoked_users` | revoking every token of a user (same setting) |
| `fraiseql_control._fraiseql_storage_policies` | `/api/v1/admin/storage/{bucket}/policies` (`[storage.<name>]`) |

The server creates them at boot, as the control role, under its migration lock.

## When it is required

Four settings turn these tables on: `admin_token` (the administrator tokens and the RBAC
tables), `[storage.<name>]` (the bucket policies) and, in the compiled schema,
`[security.api_keys] storage = "postgres"` (the API keys) and
`[security.token_revocation] backend = "postgres"` (the revocations). A server
with any of them needs `[control.database]`. Without it the server refuses to boot, in
every mode, naming each setting and the section to add. A server with
`[control.database]` and none of them refuses too, because nothing would use the pool.

A server with none of them needs no control role and creates no `fraiseql_control` schema: it
boots exactly as before.

The boot also refuses:

- a `url_env` that is empty or is not an environment variable name (for example a URL pasted
  where the name goes);
- a variable that is unset or empty, or a value that is not a PostgreSQL connection URL;
- a control URL that logs in as the user `database_url` logs in as;
- `pool_max = 0`, and `pool_min` above `pool_max`, or above the default size when
  `pool_max` is unset.

## The boot check

After it creates the tables, and before it listens, the server checks that the engine's role
(the user its own connections run as) and the control role are kept apart. It refuses to
serve, listing every finding, when:

- the engine's role is a superuser, may ignore row-level security, or is a member of
  `pg_read_all_data`, `pg_write_all_data`, `pg_read_server_files`, `pg_write_server_files`
  or `pg_execute_server_program`;
- the engine's role and the control role are one role, or either is a member of the other;
- the engine's role holds any privilege on schema `fraiseql_control`, or on a table, column,
  sequence or function in it;
- a function in the schema runs with its owner's rights (`SECURITY DEFINER`);
- anything in the schema (the schema itself, a table, a function, a trigger function or a
  type) belongs to a role other than the control role.

The check reads the catalog as it is at that boot: a grant made later is found at the next one.

## Setting up the role

The control role needs to log in and to create schema `fraiseql_control` in its database.
It does not need to be a superuser, and the engine's role must not be one:

```sql
CREATE ROLE fraiseql_control LOGIN PASSWORD '<password>' NOSUPERUSER;
GRANT CONNECT, CREATE ON DATABASE app TO fraiseql_control;
```

Grant the engine's role nothing on `fraiseql_control`, and do not make it a member of the
control role.

### In Docker Compose

The canonical `docker-compose.yml` creates the control role when `.env` sets
`CONTROL_DB_PASSWORD`:

```sh
# .env
CONTROL_DB_PASSWORD=<password>
```

On every `docker compose up`, the one-shot `roles` service logs in as the database's
superuser, `postgres` (whose password is `DB_ADMIN_PASSWORD`), and creates the roles: the
engine's `fraiseql` as an ordinary role that owns the database, and `fraiseql_control` with
`CONNECT` and `CREATE` on it. The server then starts with `FRAISEQL_CONTROL_DATABASE_URL`
naming the control role, so the configuration file the stack mounts, which the server
reads, says:

```toml
# server.toml, the file the stack mounts
[control.database]
url_env = "FRAISEQL_CONTROL_DATABASE_URL"
```

Without `CONTROL_DB_PASSWORD`, `FRAISEQL_CONTROL_DATABASE_URL` is empty: a server with none of
the four settings above runs as before, and one with `[control.database]` refuses to boot,
naming the variable.

#### A volume an earlier release initialised

Before the `roles` service, the stack's postgres service created `fraiseql` as the database's
superuser, and the server logged in as it. On such a volume the `roles` service cannot log
in, because the volume holds no `postgres`, and PostgreSQL refuses to make `fraiseql` an
ordinary role: the role the database was initialised with must stay a superuser. Rename it to
`postgres` and create `fraiseql` anew, with the old stack stopped and only its database
running:

```sh
docker compose up -d postgres
# As the old superuser: a second superuser, because a role cannot rename itself.
docker compose exec postgres psql -U fraiseql -d fraiseql -c 'CREATE ROLE fraiseql_upgrade SUPERUSER LOGIN'
# As that role: the old superuser becomes `postgres`, with DB_ADMIN_PASSWORD.
docker compose exec postgres psql -U fraiseql_upgrade -d fraiseql \
  -c 'ALTER ROLE fraiseql RENAME TO postgres' \
  -c "ALTER ROLE postgres PASSWORD '<DB_ADMIN_PASSWORD>'"
docker compose exec postgres psql -U postgres -d fraiseql -c 'DROP ROLE fraiseql_upgrade'
```

Then set `DB_ADMIN_PASSWORD` in `.env` and run `docker compose up -d`. The `roles` service
creates `fraiseql` as an ordinary role, with `DB_PASSWORD`, and makes it the database's owner.
What the old superuser created still belongs to `postgres`; give it to the engine:

```sh
docker compose exec -T postgres psql -U postgres -d fraiseql -v ON_ERROR_STOP=1 <<'SQL'
DO $$
DECLARE
    item record;
BEGIN
    FOR item IN
        SELECT format('ALTER SCHEMA %I OWNER TO fraiseql', n.nspname) AS statement
          FROM pg_namespace n
         WHERE n.nspowner = 'postgres'::regrole
           AND n.nspname NOT LIKE 'pg\_%' AND n.nspname <> 'information_schema'
        UNION ALL
        SELECT format('ALTER %s %I.%I OWNER TO fraiseql',
                      CASE c.relkind WHEN 'v' THEN 'VIEW' WHEN 'm' THEN 'MATERIALIZED VIEW'
                                     WHEN 'S' THEN 'SEQUENCE' WHEN 'f' THEN 'FOREIGN TABLE'
                                     ELSE 'TABLE' END,
                      n.nspname, c.relname)
          FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
         WHERE c.relowner = 'postgres'::regrole
           AND c.relkind IN ('r', 'p', 'v', 'm', 'S', 'f')
           AND n.nspname NOT LIKE 'pg\_%' AND n.nspname <> 'information_schema'
           -- a column's sequence follows its table, and an extension keeps its objects
           AND NOT EXISTS (SELECT 1 FROM pg_depend d
                            WHERE d.classid = 'pg_class'::regclass AND d.objid = c.oid
                              AND d.deptype IN ('a', 'i', 'e'))
        UNION ALL
        SELECT format('ALTER ROUTINE %s OWNER TO fraiseql', p.oid::regprocedure)
          FROM pg_proc p JOIN pg_namespace n ON n.oid = p.pronamespace
         WHERE p.proowner = 'postgres'::regrole
           AND n.nspname NOT LIKE 'pg\_%' AND n.nspname <> 'information_schema'
           AND NOT EXISTS (SELECT 1 FROM pg_depend d
                            WHERE d.classid = 'pg_proc'::regclass AND d.objid = p.oid
                              AND d.deptype = 'e')
        UNION ALL
        SELECT format('ALTER %s %s OWNER TO fraiseql',
                      CASE t.typtype WHEN 'd' THEN 'DOMAIN' ELSE 'TYPE' END, t.oid::regtype)
          FROM pg_type t JOIN pg_namespace n ON n.oid = t.typnamespace
         WHERE t.typowner = 'postgres'::regrole
           -- a domain, an enum, a range, or a composite type of its own (not a table's row)
           AND (t.typtype IN ('d', 'e', 'r')
                OR (t.typtype = 'c'
                    AND (SELECT c.relkind FROM pg_class c WHERE c.oid = t.typrelid) = 'c'))
           AND n.nspname NOT LIKE 'pg\_%' AND n.nspname <> 'information_schema'
           AND NOT EXISTS (SELECT 1 FROM pg_depend d
                            WHERE d.classid = 'pg_type'::regclass AND d.objid = t.oid
                              AND d.deptype = 'e')
    LOOP
        EXECUTE item.statement;
    END LOOP;
END
$$;
SQL
```

The tables, views, sequences, functions and types of the schemas you created belong to
`fraiseql` afterwards. An extension stays with `postgres`, which created it.

### In development

`fraiseql run --admin-database-url` creates the control role too, from the URL in the
variable `[control.database] url_env` names, as it does the engine's role and first-party
auth's (see [the auth database role](../auth/database.md)). It refuses a control URL that
names the engine's user before it creates any role.

## Upgrading from a release that kept these tables beside the engine

Earlier releases created `core.tb_admin_token`, `core.tb_api_key`, the five RBAC tables, the
two revocation tables and `_fraiseql_storage_policies` (in the engine's default schema,
usually `public`) as the engine's role. This release does not read them and
does not move them.

1. Create the control role and grant it `CONNECT` and `CREATE` on the database (above).
2. Make sure the engine's role is not a superuser and holds none of the attributes the boot
   check refuses.
3. Set the control role's URL in an environment variable and add `[control.database]`
   naming it.
4. Boot the new release once. It creates the new, empty tables as the control role.
5. Copy the RBAC rows, the API keys, the revocations and the bucket policies across, as a
   superuser, before serving traffic:

   ```sql
   INSERT INTO fraiseql_control.fraiseql_roles SELECT * FROM public.fraiseql_roles;
   INSERT INTO fraiseql_control.fraiseql_permissions SELECT * FROM public.fraiseql_permissions;
   INSERT INTO fraiseql_control.fraiseql_role_permissions
       SELECT * FROM public.fraiseql_role_permissions;
   INSERT INTO fraiseql_control.fraiseql_user_roles SELECT * FROM public.fraiseql_user_roles;
   INSERT INTO fraiseql_control.fraiseql_permission_audit
       SELECT * FROM public.fraiseql_permission_audit;
   INSERT INTO fraiseql_control.tb_api_key SELECT * FROM core.tb_api_key;
   INSERT INTO fraiseql_control.fraiseql_revoked_tokens
       SELECT * FROM public.fraiseql_revoked_tokens;
   INSERT INTO fraiseql_control.fraiseql_revoked_users SELECT * FROM public.fraiseql_revoked_users;
   INSERT INTO fraiseql_control._fraiseql_storage_policies
       SELECT * FROM public._fraiseql_storage_policies;
   ```

   API keys keep working across the copy: the table stores each key's verifier hash, and
   the copied rows carry their expiry and revocation unchanged. A revoked token stays
   revoked only if its row is copied before the new release serves, and a bucket whose
   pushed policy is not copied falls back to its configured policy.

6. Mint each tenant administrator token again (`POST /api/admin-tokens`) and hand the new
   tokens out. Tokens minted by an earlier release are not carried over and no longer
   authenticate.
7. Once the new release serves, drop the old tables.
