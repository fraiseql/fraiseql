//! Live-`PostgreSQL` catalog access for the `--against-db` checks.
//!
//! A thin wrapper over a [`deadpool_postgres`] pool that answers the two
//! questions the `validate --against-db` (#397) and `doctor --against-db`
//! (#409) checks need:
//!
//! - **Function resolution / signature** — for a `sql_source` name, which overloads exist, what are
//!   their *input* argument types/names (in call order), and what columns does each return?
//!   (`resolve_functions`)
//! - **PL/pgSQL body resolution** — does the `plpgsql_check` extension exist, and which managed
//!   functions call something the catalog can't resolve? (`plpgsql_check_available` /
//!   `plpgsql_check_unresolved_calls`)
//!
//! All catalog queries are `PostgreSQL`-specific (`pg_proc`, `pg_type`,
//! `pg_attribute`, `plpgsql_check`); the surrounding logic in
//! [`super::mutation_contract`] is database-agnostic and unit-tested without a
//! connection.

use anyhow::{Context, Result};
use deadpool_postgres::Pool;
use fraiseql_db::postgres::PostgresTlsConfig;

/// A single output column of a `PostgreSQL` function's result row.
///
/// Populated from either the `OUT`/`TABLE` parameters of a `RETURNS TABLE(…)`
/// function or the attributes of a composite `RETURNS <type>` — both are how
/// FraiseQL mutation functions declare the row the server decodes into
/// `MutationResponse`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutColumn {
    /// Column name as it appears in the result row (matched against the
    /// `MutationResponse` field names).
    pub name:      String,
    /// `format_type` rendering of the column type (e.g. `"boolean"`,
    /// `"jsonb"`, `"text[]"`, `"app.mutation_error_class"`).
    pub type_name: String,
    /// Whether the column type is a `PostgreSQL` `enum` (`pg_type.typtype = 'e'`).
    /// Mutation functions legitimately type `error_class` as either `text` or a
    /// project-specific enum, so the contract check accepts both.
    pub is_enum:   bool,
}

/// One overload of a `PostgreSQL` function, reduced to what the mutation-contract
/// check needs: the *input* arguments (in positional call order, excluding
/// `OUT`/`TABLE` columns) and the output columns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PgFunction {
    /// Schema the function lives in.
    pub schema:      String,
    /// Function name (unqualified).
    pub name:        String,
    /// Input argument types in call order (`format_type`), modes `IN`/`INOUT`/
    /// `VARIADIC` only — these are the positions the server binds.
    pub in_types:    Vec<String>,
    /// Input argument names in call order; `None` for unnamed positions.
    pub in_names:    Vec<Option<String>>,
    /// Output columns of the result row (see [`OutColumn`]). Empty when the
    /// function returns a scalar / `record` the catalog cannot expand.
    pub out_columns: Vec<OutColumn>,
    /// Whether the function returns a set (`RETURNS SETOF …` / `RETURNS
    /// TABLE(…)`). A function a query reads from must.
    pub returns_set: bool,
    /// `pg_proc.provolatile`: `"i"` (`IMMUTABLE`), `"s"` (`STABLE`) or `"v"` (`VOLATILE`).
    /// A function a query reads from may not be `VOLATILE`: a read may be cached,
    /// retried or served from a replica, and none of those is safe for a function that
    /// writes.
    pub volatility:  String,
    /// Implementation language (`pg_language.lanname`, e.g. `plpgsql`, `sql`,
    /// `c`). The payload-key consumption scan (#384) only reads `plpgsql`/`sql`
    /// bodies — for other languages `source` is a symbol, not scannable text.
    pub language:    String,
    /// Function body (`pg_proc.prosrc`). For `plpgsql`/`sql` functions this is
    /// the actual source text.
    pub source:      String,
}

/// A single unresolved internal call surfaced by `plpgsql_check` (#409).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BodyError {
    /// Calling function, rendered as `schema.fn(argtypes)` (`regprocedure`).
    pub caller:  String,
    /// Line number within the function body, when reported.
    pub lineno:  Option<i32>,
    /// The `plpgsql_check` diagnostic message.
    pub message: String,
}

/// A single live column of a table, as the change-log contract drift check
/// (#380) reads it from `information_schema.columns`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveColumn {
    /// Column name (`information_schema.columns.column_name`).
    pub name:     String,
    /// `PostgreSQL` base type (`information_schema.columns.udt_name`): the
    /// lower-case underlying type, e.g. `"uuid"`, `"int8"`, `"text"`, `"jsonb"`,
    /// `"timestamptz"`, `"_text"` (the element form of `text[]`). Compared
    /// against [`fraiseql_observers::migrations::ContractColumn::udt`].
    pub udt_name: String,
}

/// Outcome of the PL/pgSQL body-resolution pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlpgsqlCheckOutcome {
    /// `plpgsql_check` is not available on this server — the pass was skipped.
    Unavailable,
    /// The pass ran; `errors` is empty when every internal call resolved.
    Ran {
        /// Unresolved internal calls found.
        errors: Vec<BodyError>,
    },
}

/// Live Row-Level Security posture of `core.tb_entity_change_log` and whether the
/// connecting role can read it under that posture (for the `fraiseql doctor`
/// change-log RLS check, #437 F6 / #443).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangeLogRlsStatus {
    /// Whether `ENABLE ROW LEVEL SECURITY` is active on the table.
    pub rls_enabled: bool,
    /// Whether the connecting role bypasses RLS (`BYPASSRLS` or superuser).
    pub can_bypass:  bool,
    /// Whether the connecting role owns the table (owners are exempt under `ENABLE`).
    pub is_owner:    bool,
    /// The connecting role name (for the diagnostic message).
    pub role_name:   String,
}

/// PUBLIC-held privileges on one change-log relation, for the `fraiseql doctor`
/// least-privilege check (#443).
///
/// Migration 12 `REVOKE ALL … FROM PUBLIC` keeps the change-log — every tenant's
/// before/after payload — off the world-readable `PUBLIC` pseudo-role; a non-empty
/// `privileges` means that REVOKE is not in force and the relation is
/// world-accessible.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublicGrant {
    /// Relation name (`tb_entity_change_log` / `v_entity_change_log` /
    /// `v_entity_change_log_debezium`).
    pub relname:    String,
    /// Privilege types currently granted to PUBLIC (e.g. `["SELECT"]`); empty when
    /// the least-privilege baseline is intact.
    pub privileges: Vec<String>,
}

/// Live actor-attribution posture of `core.tb_entity_change_log` for the
/// `fraiseql doctor` actor check (#390).
///
/// The actor model stamps every mutation-runner write with a canonical
/// [`fraiseql_core::security::ActorType`] token; migration 08's
/// `chk_entity_change_log_actor_type` refuses anything else on new writes. This
/// introspection reports what the *live* table actually holds, so the doctor can
/// surface pre-constraint rogue values and unattributed rows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangeLogActorStats {
    /// Rows whose `actor_type` is NULL — pre-actor-model rows, or writes made
    /// without an authenticated security context.
    pub null_rows:            i64,
    /// Distinct non-NULL `actor_type` values outside the canonical token set —
    /// evidence of a rogue writer (only possible before the CHECK constraint, or
    /// while it is missing).
    pub unknown_values:       Vec<String>,
    /// Whether `chk_entity_change_log_actor_type` is installed on the table.
    pub constraint_installed: bool,
}

/// Security posture of `core.fn_entity_change_log_capture()` for the
/// `fraiseql doctor` capture-function check (#443 / #437 F6).
///
/// The external-write capture function must be `SECURITY DEFINER` (so it runs as
/// the table owner, exempt under change-log RLS) **with a pinned `search_path`** (a
/// DEFINER function with a mutable `search_path` is a privilege-escalation vector).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaptureFnSecurity {
    /// Whether the function is `SECURITY DEFINER` (`pg_proc.prosecdef`).
    pub security_definer: bool,
    /// The pinned `search_path` value from `pg_proc.proconfig` (the text after
    /// `search_path=`), or `None` when no `search_path` is pinned.
    pub search_path:      Option<String>,
}

/// Result of auditing `sql_source` views for the `security_invoker` requirement.
#[derive(Debug)]
pub struct SecurityInvokerAudit {
    /// Whether any RLS policy exists in the database (RLS is in use at all).
    pub rls_in_use:            bool,
    /// The audited views (by bare relname) that are NOT `security_invoker`.
    pub views_without_invoker: Vec<String>,
}

pub use fraiseql_core::schema::PolicySettingRead;

/// A live `PostgreSQL` connection pool for catalog introspection.
pub struct PgCatalog {
    pool: Pool,
}

/// The characters Rust's `str::trim` strips (`char::is_whitespace`), for `btrim`: the
/// catalogue trims an email exactly as account linking does. SQL's one-argument `btrim`
/// strips only spaces.
pub const TRIMMED_WHITESPACE: &str = "\t\n\u{b}\u{c}\r \u{85}\u{a0}\u{1680}\u{2000}\u{2001}\
                                      \u{2002}\u{2003}\u{2004}\u{2005}\u{2006}\u{2007}\
                                      \u{2008}\u{2009}\u{200a}\u{2028}\u{2029}\u{202f}\
                                      \u{205f}\u{3000}";

/// How the emails in `auth.tb_user` are spelled, as account linking will read them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountEmailSpellings {
    /// Accounts in one account space (a tenant, or the platform when `None`) whose emails
    /// are the same address once lowercased and trimmed: `(tenant, user_ids)`.
    pub same_address:   Vec<(Option<String>, Vec<String>)>,
    /// Accounts whose stored email has capitals or surrounding spaces.
    pub not_normalised: i64,
}

impl PgCatalog {
    /// Read the catalogue through a pool the caller already connected.
    #[must_use]
    pub(crate) const fn from_pool(pool: Pool) -> Self {
        Self { pool }
    }

    /// Connect to `db_url` (`PostgreSQL` only) for catalog introspection.
    ///
    /// # Errors
    ///
    /// Returns an error if `db_url` is not a PostgreSQL connection string (see
    /// [`crate::connection::require_postgres`]), the server cannot be reached, or
    /// it is older than PostgreSQL 18.
    pub async fn connect(db_url: &str, tls: &PostgresTlsConfig) -> Result<Self> {
        let pool = crate::connection::postgres_pool(db_url, "catalogue introspection", tls).await?;
        Ok(Self { pool })
    }

    /// Whether the plan of `select` reads any index once sequential scans are priced out
    /// (#1513): the question "is there an index that serves this", asked of the planner
    /// rather than of index names, so an equivalent index under any name counts.
    ///
    /// Runs in a read-only transaction that is rolled back; `enable_seqscan = off` is
    /// local to it.
    ///
    /// # Errors
    ///
    /// Returns an error if the connection fails or `select` does not plan (a missing
    /// relation).
    pub async fn plan_reads_an_index(&self, select: &str) -> Result<bool> {
        let mut client = self.pool.get().await.context("failed to acquire DB connection")?;
        let tx = client.build_transaction().read_only(true).start().await?;
        tx.batch_execute("SET LOCAL enable_seqscan = off").await?;
        let row = tx.query_one(&format!("EXPLAIN (FORMAT JSON) {select}"), &[]).await?;
        let plan: serde_json::Value = row.try_get(0)?;
        tx.rollback().await?;
        Ok(plan_reads_index(&plan))
    }

    /// How the emails in `auth.tb_user` are spelled; `None` when there is no such table.
    ///
    /// Reads with `row_security = off`: a role the table's row policies would filter gets an
    /// error, not a partial read that looks clean. Runs in a read-only transaction that is
    /// rolled back.
    ///
    /// # Errors
    ///
    /// Returns an error if the connection or a query fails, including when the connecting
    /// role's reads are subject to the table's row policies.
    pub async fn account_email_spellings(&self) -> Result<Option<AccountEmailSpellings>> {
        let mut client = self.pool.get().await.context("failed to acquire DB connection")?;
        let tx = client.build_transaction().read_only(true).start().await?;
        let present: bool = tx
            .query_one("SELECT to_regclass('auth.tb_user') IS NOT NULL", &[])
            .await?
            .get(0);
        if !present {
            tx.rollback().await?;
            return Ok(None);
        }
        tx.batch_execute("SET LOCAL row_security = off").await?;
        let same_address = tx
            .query(
                "SELECT tenant_id::text AS tenant, \
                        array_agg(user_id ORDER BY user_id) AS user_ids \
                 FROM auth.tb_user WHERE email IS NOT NULL \
                 GROUP BY lower(btrim(email, $1)), tenant_id HAVING count(*) > 1 \
                 ORDER BY 2",
                &[&TRIMMED_WHITESPACE],
            )
            .await
            .context("failed to read account emails from auth.tb_user")?
            .iter()
            .map(|row| (row.get("tenant"), row.get("user_ids")))
            .collect();
        let not_normalised: i64 = tx
            .query_one(
                "SELECT count(*) FROM auth.tb_user WHERE email <> lower(btrim(email, $1))",
                &[&TRIMMED_WHITESPACE],
            )
            .await
            .context("failed to read account emails from auth.tb_user")?
            .get(0);
        tx.rollback().await?;
        Ok(Some(AccountEmailSpellings {
            same_address,
            not_normalised,
        }))
    }

    /// Resolve all overloads of a (possibly schema-qualified) function name.
    ///
    /// Unqualified names resolve against the connection's `search_path`
    /// (`current_schemas(false)`), mirroring how the runtime resolves an
    /// unqualified `sql_source`. Matching is case-sensitive — the runtime quotes
    /// each identifier component, so `proname` is compared verbatim.
    ///
    /// Returns an empty vec when no function of that name is visible.
    ///
    /// # Errors
    ///
    /// Returns an error if the connection or any catalog query fails.
    pub async fn resolve_functions(&self, sql_source: &str) -> Result<Vec<PgFunction>> {
        // One row per overload: input-arg types/names (modes IN/INOUT/VARIADIC
        // only — OUT/TABLE columns are excluded so the count matches what the
        // server binds positionally) plus oid + proretset for follow-up.
        const BASE: &str = "\
            SELECT p.oid, n.nspname, p.proname, p.proretset, p.provolatile::text AS provolatile, \
              l.lanname, COALESCE(p.prosrc, '') AS prosrc, \
              COALESCE((SELECT array_agg(format_type(t, NULL) ORDER BY ord) \
                FROM unnest(COALESCE(p.proallargtypes, p.proargtypes::oid[])) \
                  WITH ORDINALITY AS a(t, ord) \
                LEFT JOIN unnest(p.proargmodes) WITH ORDINALITY AS m(mode, mord) ON mord = ord \
                WHERE COALESCE(m.mode, 'i') IN ('i','b','v')), ARRAY[]::text[]) AS in_types, \
              COALESCE((SELECT array_agg(COALESCE(nm, '') ORDER BY ord) \
                FROM unnest(COALESCE(p.proallargtypes, p.proargtypes::oid[])) \
                  WITH ORDINALITY AS a(t, ord) \
                LEFT JOIN unnest(p.proargmodes) WITH ORDINALITY AS m(mode, mord) ON mord = ord \
                LEFT JOIN unnest(p.proargnames) WITH ORDINALITY AS nmt(nm, nord) ON nord = ord \
                WHERE COALESCE(m.mode, 'i') IN ('i','b','v')), ARRAY[]::text[]) AS in_names \
            FROM pg_proc p \
              JOIN pg_namespace n ON n.oid = p.pronamespace \
              JOIN pg_language l ON l.oid = p.prolang ";

        let client = self.pool.get().await.context("failed to acquire DB connection")?;
        let (schema, name) = split_qualified(sql_source);

        let rows = if let Some(schema) = schema {
            client
                .query(
                    &format!("{BASE} WHERE n.nspname = $1 AND p.proname = $2"),
                    &[&schema, &name],
                )
                .await
        } else {
            client
                .query(
                    &format!(
                        "{BASE} WHERE p.proname = $1 AND n.nspname = ANY(current_schemas(false))"
                    ),
                    &[&name],
                )
                .await
        }
        .context("failed to query pg_proc for function resolution")?;

        let mut functions = Vec::with_capacity(rows.len());
        for row in rows {
            let oid: u32 = row.get("oid");
            let in_names: Vec<String> = row.get("in_names");
            functions.push(PgFunction {
                schema:      row.get("nspname"),
                name:        row.get("proname"),
                in_types:    row.get("in_types"),
                in_names:    in_names
                    .into_iter()
                    .map(|n| if n.is_empty() { None } else { Some(n) })
                    .collect(),
                out_columns: self.out_columns(oid).await?,
                returns_set: row.get("proretset"),
                volatility:  row.get("provolatile"),
                language:    row.get("lanname"),
                source:      row.get("prosrc"),
            });
        }
        Ok(functions)
    }

    /// Output columns of one function (by oid).
    ///
    /// Tries the `OUT`/`TABLE` parameter path first (`RETURNS TABLE(…)`); if the
    /// function has none, falls back to the attributes of a composite return
    /// type (`RETURNS <composite>` / `RETURNS SETOF <composite>`). A scalar or
    /// bare-`record` return yields an empty vec.
    async fn out_columns(&self, oid: u32) -> Result<Vec<OutColumn>> {
        let client = self.pool.get().await.context("failed to acquire DB connection")?;

        // Path 1: OUT/TABLE output parameters.
        let table_rows = client
            .query(
                "SELECT COALESCE(nm, '') AS name, format_type(t, NULL) AS type_name, \
                   (tt.typtype = 'e') AS is_enum \
                 FROM pg_proc p, \
                   unnest(p.proallargtypes) WITH ORDINALITY AS a(t, ord) \
                   JOIN unnest(p.proargmodes) WITH ORDINALITY AS m(mode, mord) ON mord = ord \
                   LEFT JOIN unnest(p.proargnames) WITH ORDINALITY AS nmt(nm, nord) ON nord = ord \
                   JOIN pg_type tt ON tt.oid = t \
                 WHERE p.oid = $1 AND m.mode IN ('o','b','t') ORDER BY ord",
                &[&oid],
            )
            .await
            .context("failed to query OUT/TABLE result columns")?;
        if !table_rows.is_empty() {
            return Ok(table_rows.iter().map(row_to_out_column).collect());
        }

        // Path 2: composite return type attributes.
        let comp_rows = client
            .query(
                "SELECT att.attname AS name, \
                   format_type(att.atttypid, att.atttypmod) AS type_name, \
                   (at.typtype = 'e') AS is_enum \
                 FROM pg_proc p \
                   JOIN pg_type rt ON rt.oid = p.prorettype \
                   JOIN pg_attribute att ON att.attrelid = rt.typrelid \
                     AND att.attnum > 0 AND NOT att.attisdropped \
                   JOIN pg_type at ON at.oid = att.atttypid \
                 WHERE p.oid = $1 ORDER BY att.attnum",
                &[&oid],
            )
            .await
            .context("failed to query composite result columns")?;
        Ok(comp_rows.iter().map(row_to_out_column).collect())
    }

    /// Whether the `plpgsql_check` extension is installable (present in
    /// `pg_available_extensions`).
    ///
    /// # Errors
    ///
    /// Returns an error if the catalog query fails.
    pub async fn plpgsql_check_available(&self) -> Result<bool> {
        let client = self.pool.get().await.context("failed to acquire DB connection")?;
        let row = client
            .query_one(
                "SELECT EXISTS(SELECT 1 FROM pg_available_extensions WHERE name = 'plpgsql_check')",
                &[],
            )
            .await
            .context("failed to probe for the plpgsql_check extension")?;
        Ok(row.get(0))
    }

    /// The references between TVIEWs that `sql_sources` name (#1587), from `pg_tviews`'
    /// registry: each child TVIEW's column holding a parent TVIEW's identity, proven by a
    /// `FOREIGN KEY` and indexed (a reference whose index is gone is left out: it would not
    /// be served by one). Both ends are matched by relation, so a plain view over a TVIEW, or
    /// a source naming none, takes part in none. Empty when the registry has no `references`.
    ///
    /// # Errors
    ///
    /// Returns an error if the catalog query fails.
    pub async fn tview_references(
        &self,
        sql_sources: &[String],
    ) -> Result<Vec<crate::schema::native_joins::TviewReference>> {
        let client = self.pool.get().await.context("failed to acquire DB connection")?;
        let has_references: bool = client
            .query_one(
                "SELECT EXISTS (SELECT 1 FROM pg_attribute \
                 WHERE attrelid = to_regclass('tviews.registry') AND attname = 'references' \
                 AND NOT attisdropped)",
                &[],
            )
            .await
            .context("failed to probe for tviews.registry.references")?
            .get(0);
        let mut sql_sources = sql_sources.to_vec();
        sql_sources.sort();
        sql_sources.dedup();
        if !has_references || sql_sources.is_empty() {
            return Ok(Vec::new());
        }
        let rows = client
            .query(
                &format!(
                    "WITH s AS (SELECT name, to_regclass(name)::oid AS rel \
                                FROM unnest($1::text[]) AS name), \
                          tv AS (SELECT {tview}::oid AS rel, \
                                        g.entity, g.\"references\" AS refs \
                                 FROM tviews.registry g) \
                 SELECT c.name AS child, p.name AS parent, ref.key AS foreign_key, \
                        ref.value ->> 'column' AS referenced_key \
                 FROM s c JOIN tv ct ON ct.rel = c.rel \
                 CROSS JOIN LATERAL jsonb_each(ct.refs) ref \
                 JOIN tv pt ON pt.entity = ref.value ->> 'entity' \
                 JOIN s p ON p.rel = pt.rel \
                 WHERE ref.value ->> 'index' IS NOT NULL",
                    tview = fraiseql_db::usable_relation("g.schema", "g.name"),
                ),
                &[&sql_sources],
            )
            .await
            .context("failed to read tviews.registry.references")?;
        Ok(rows
            .iter()
            .map(|row| crate::schema::native_joins::TviewReference {
                child:          row.get("child"),
                parent:         row.get("parent"),
                foreign_key:    row.get("foreign_key"),
                referenced_key: row.get("referenced_key"),
            })
            .collect())
    }

    /// Whether `tviews.pg_tviews_flush_and_report(integer, boolean, boolean)`, the call a
    /// `cascade_source = "pg_tviews"` mutation makes before its commit (#1391), resolves: a
    /// function of that name whose first three parameters are those and whose others all
    /// have defaults. `pg_tviews` added a defaulted fourth (`types`), so an exact signature
    /// is not the question (#1600).
    ///
    /// # Errors
    ///
    /// Returns an error if the catalog query fails.
    pub async fn pg_tviews_flush_available(&self) -> Result<bool> {
        let client = self.pool.get().await.context("failed to acquire DB connection")?;
        let row = client
            .query_one(
                "SELECT EXISTS (SELECT 1 FROM pg_proc p \
                 JOIN pg_namespace n ON n.oid = p.pronamespace \
                 WHERE n.nspname = 'tviews' AND p.proname = 'pg_tviews_flush_and_report' \
                 AND p.pronargs >= 3 AND p.pronargs - p.pronargdefaults <= 3 \
                 AND p.proargtypes[0] = 'integer'::regtype \
                 AND p.proargtypes[1] = 'boolean'::regtype \
                 AND p.proargtypes[2] = 'boolean'::regtype)",
                &[],
            )
            .await
            .context("failed to probe for pg_tviews_flush_and_report")?;
        Ok(row.get(0))
    }

    /// The schema the `unaccent` extension is installed in, or `None` when it is not.
    ///
    /// # Errors
    ///
    /// Returns an error if the catalog query fails.
    pub async fn unaccent_extension_schema(&self) -> Result<Option<String>> {
        let client = self.pool.get().await.context("failed to acquire DB connection")?;
        let row = client
            .query_opt(
                "SELECT n.nspname::text FROM pg_extension e \
                 JOIN pg_namespace n ON n.oid = e.extnamespace WHERE e.extname = 'unaccent'",
                &[],
            )
            .await
            .context("failed to look up the unaccent extension")?;
        Ok(row.map(|r| r.get(0)))
    }

    /// What the database has of the accent-insensitive wrapper `function(text)`: whether a
    /// plain function of that name takes one `text`, and if so its volatility and return type.
    ///
    /// # Errors
    ///
    /// Returns an error if the catalog query fails.
    pub async fn unaccent_wrapper_state(
        &self,
        function: &fraiseql_db::where_clause::UnaccentFunction,
    ) -> Result<crate::schema::accent_insensitive::WrapperState> {
        use crate::schema::accent_insensitive::WrapperState;
        let client = self.pool.get().await.context("failed to acquire DB connection")?;
        let row = client
            .query_opt(
                "SELECT p.provolatile::text, format_type(p.prorettype, NULL) FROM pg_proc p \
                 JOIN pg_namespace n ON n.oid = p.pronamespace \
                 WHERE n.nspname = $1 AND p.proname = $2 AND p.prokind = 'f' \
                 AND p.pronargs = 1 AND p.proargtypes[0] = 'text'::regtype",
                &[&function.schema(), &function.function()],
            )
            .await
            .context("failed to look up the accent-insensitive function")?;
        let Some(row) = row else {
            return Ok(WrapperState::Missing);
        };
        let volatility: String = row.get(0);
        let returns: String = row.get(1);
        Ok(if volatility != "i" {
            WrapperState::NotImmutable(volatility.chars().next().unwrap_or('v'))
        } else if returns != "text" {
            WrapperState::NotText(returns)
        } else {
            WrapperState::Ready
        })
    }

    /// Run the PL/pgSQL body-resolution pass over `schemas` and return every
    /// unresolved internal call (#409).
    ///
    /// Skips gracefully when `plpgsql_check` is unavailable
    /// ([`PlpgsqlCheckOutcome::Unavailable`]). Trigger functions are excluded
    /// (they need a relation OID to analyse), and only `error`-level
    /// `function … does not exist` diagnostics are reported — warnings and
    /// runtime-only temp-table references are not contract breakage.
    ///
    /// # Errors
    ///
    /// Returns an error if `CREATE EXTENSION` or the analysis query fails (e.g.
    /// insufficient privileges to create the extension).
    pub async fn plpgsql_check_unresolved_calls(
        &self,
        schemas: &[String],
    ) -> Result<PlpgsqlCheckOutcome> {
        if !self.plpgsql_check_available().await? {
            return Ok(PlpgsqlCheckOutcome::Unavailable);
        }
        let client = self.pool.get().await.context("failed to acquire DB connection")?;
        // No DDL lock: not a FraiseQL-owned script; a compile step installs a third-party
        // extension it reads from.
        client
            .batch_execute("CREATE EXTENSION IF NOT EXISTS plpgsql_check")
            .await
            .context("failed to CREATE EXTENSION plpgsql_check")?;

        let rows = client
            .query(
                "SELECT (p.oid::regprocedure)::text AS caller, t.lineno, t.message \
                 FROM pg_proc p \
                   JOIN pg_namespace n ON n.oid = p.pronamespace \
                   JOIN pg_language  l ON l.oid = p.prolang AND l.lanname = 'plpgsql' \
                   CROSS JOIN LATERAL plpgsql_check_function_tb(p.oid, fatal_errors := false) t \
                 WHERE n.nspname = ANY($1) \
                   AND p.prorettype <> 'trigger'::regtype \
                   AND t.level = 'error' \
                   AND t.message ~* 'function .* does not exist' \
                 ORDER BY 1, 2",
                &[&schemas],
            )
            .await
            .context("failed to run the plpgsql_check body-resolution pass")?;

        let errors = rows
            .iter()
            .map(|row| BodyError {
                caller:  row.get("caller"),
                lineno:  row.get("lineno"),
                message: row.get("message"),
            })
            .collect();
        Ok(PlpgsqlCheckOutcome::Ran { errors })
    }

    /// Read the columns of `schema.table` from `information_schema.columns`
    /// (name + `udt_name`), in declaration order.
    ///
    /// Returns an **empty** vec when the table does not exist (or is invisible to
    /// the connecting role) — the change-log contract drift check (#380) reads
    /// that as "table absent, the migration will install it" rather than an
    /// error.
    ///
    /// # Errors
    ///
    /// Returns an error if the connection or the catalog query fails.
    pub async fn table_columns(&self, schema: &str, table: &str) -> Result<Vec<LiveColumn>> {
        let client = self.pool.get().await.context("failed to acquire DB connection")?;
        let rows = client
            .query(
                "SELECT column_name, udt_name FROM information_schema.columns \
                 WHERE table_schema = $1 AND table_name = $2 ORDER BY ordinal_position",
                &[&schema, &table],
            )
            .await
            .context("failed to query information_schema.columns")?;
        Ok(rows
            .iter()
            .map(|row| LiveColumn {
                name:     row.get("column_name"),
                udt_name: row.get("udt_name"),
            })
            .collect())
    }

    /// Read the live RLS posture of `core.tb_entity_change_log` and whether the
    /// connecting role can read it under that posture (#437 F6 / #443).
    ///
    /// Returns `None` when the table is absent (or invisible to the connecting
    /// role) — the doctor check reads that as "not present, skipped".
    ///
    /// # Errors
    ///
    /// Returns an error if the connection or the catalog query fails.
    pub async fn change_log_rls_status(&self) -> Result<Option<ChangeLogRlsStatus>> {
        let client = self.pool.get().await.context("failed to acquire DB connection")?;
        let rows = client
            .query(
                "SELECT c.relrowsecurity AS rls_enabled, \
                        (r.rolbypassrls OR r.rolsuper) AS can_bypass, \
                        (pg_get_userbyid(c.relowner) = current_user) AS is_owner, \
                        current_user::text AS role_name \
                 FROM pg_class c \
                   JOIN pg_namespace n ON n.oid = c.relnamespace \
                   JOIN pg_roles r ON r.rolname = current_user \
                 WHERE n.nspname = 'core' AND c.relname = 'tb_entity_change_log'",
                &[],
            )
            .await
            .context("failed to query change-log RLS status from pg_class/pg_roles")?;
        Ok(rows.first().map(|row| ChangeLogRlsStatus {
            rls_enabled: row.get("rls_enabled"),
            can_bypass:  row.get("can_bypass"),
            is_owner:    row.get("is_owner"),
            role_name:   row.get("role_name"),
        }))
    }

    /// The row-level security policies whose `USING` or `WITH CHECK` expression calls
    /// `current_setting` on one of `settings`, one entry per (policy, setting).
    ///
    /// The query is the server's boot check's
    /// ([`policies_reading_settings_sql`](fraiseql_core::schema::policies_reading_settings_sql)):
    /// it matches the policy's stored expression, so a policy that reads the setting only
    /// through a function it calls, or that builds the setting's name from parts, is not seen.
    ///
    /// # Errors
    ///
    /// Returns an error if the connection or the catalog query fails.
    pub async fn policies_reading_settings(
        &self,
        settings: &[String],
    ) -> Result<Vec<PolicySettingRead>> {
        let client = self.pool.get().await.context("failed to acquire DB connection")?;
        let rows = client
            .query(&fraiseql_core::schema::policies_reading_settings_sql(settings), &[])
            .await
            .context("failed to read policy expressions from pg_policies")?;
        Ok(rows
            .iter()
            .map(|r| PolicySettingRead {
                schema:  r.get("schema_name"),
                table:   r.get("table_name"),
                policy:  r.get("policy_name"),
                setting: r.get("setting"),
            })
            .collect())
    }

    /// Audit the given `sql_source` views (bare relnames) for `security_invoker`.
    ///
    /// A *default* view runs with the view owner's privileges and bypasses the
    /// caller's RLS; only a `security_invoker` view honours base-table RLS
    /// — the requirement the cascade RLS boundary (and the query path) rely on.
    /// Returns which audited views lack the option, plus whether any RLS policy
    /// exists at all (the requirement only bites under RLS).
    ///
    /// # Errors
    ///
    /// Returns an error if the connection or a catalog query fails.
    pub async fn security_invoker_audit(&self, views: &[String]) -> Result<SecurityInvokerAudit> {
        let client = self.pool.get().await.context("failed to acquire DB connection")?;
        let rls_in_use: bool = client
            .query_one("SELECT EXISTS (SELECT 1 FROM pg_policies) AS in_use", &[])
            .await
            .context("failed to query pg_policies for RLS usage")?
            .get("in_use");
        let rows = client
            .query(
                "SELECT c.relname \
                 FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
                 WHERE c.relkind = 'v' AND c.relname = ANY($1) \
                   AND NOT EXISTS ( \
                     SELECT 1 FROM pg_options_to_table(c.reloptions) o \
                     WHERE o.option_name = 'security_invoker' \
                       AND lower(o.option_value) IN ('true', 'on', '1'))",
                &[&views],
            )
            .await
            .context("failed to audit view security_invoker options from pg_class")?;
        Ok(SecurityInvokerAudit {
            rls_in_use,
            views_without_invoker: rows.iter().map(|r| r.get::<_, String>("relname")).collect(),
        })
    }

    /// Read the privileges granted to the `PUBLIC` pseudo-role on the three
    /// change-log relations (the table + its two views) that exist in `core`
    /// (#443).
    ///
    /// Returns one [`PublicGrant`] per *present* relation, listing the privileges
    /// PUBLIC currently holds (empty when none). An empty vec means none of the
    /// three relations exist — the doctor check reads that as "not present,
    /// skipped". PUBLIC grants are read from `pg_class.relacl` via `aclexplode`
    /// (the PUBLIC grantee has OID `0`); a `NULL` ACL (the default for a fresh
    /// relation) explodes to no rows, i.e. PUBLIC holds nothing.
    ///
    /// # Errors
    ///
    /// Returns an error if the connection or the catalog query fails.
    pub async fn change_log_public_grants(&self) -> Result<Vec<PublicGrant>> {
        let client = self.pool.get().await.context("failed to acquire DB connection")?;
        let rows = client
            .query(
                "SELECT c.relname, \
                        COALESCE( \
                          array_agg(DISTINCT a.privilege_type) FILTER (WHERE a.grantee = 0), \
                          ARRAY[]::text[]) AS public_privs \
                 FROM pg_class c \
                   JOIN pg_namespace n ON n.oid = c.relnamespace \
                   LEFT JOIN LATERAL aclexplode(c.relacl) a ON true \
                 WHERE n.nspname = 'core' \
                   AND c.relname IN ('tb_entity_change_log', 'v_entity_change_log', \
                                     'v_entity_change_log_debezium') \
                 GROUP BY c.relname \
                 ORDER BY c.relname",
                &[],
            )
            .await
            .context("failed to query change-log PUBLIC grants from pg_class.relacl")?;
        Ok(rows
            .iter()
            .map(|row| PublicGrant {
                relname:    row.get("relname"),
                privileges: row.get("public_privs"),
            })
            .collect())
    }

    /// Read the live actor-attribution posture of `core.tb_entity_change_log`
    /// (#390): how many rows carry no `actor_type`, which out-of-contract values
    /// exist, and whether the domain CHECK constraint is installed.
    ///
    /// `valid_tokens` is the canonical roster (built from
    /// [`fraiseql_core::security::ActorType::ALL`] by the caller). Returns `None`
    /// when the table is absent — the doctor check reads that as "not present,
    /// skipped".
    ///
    /// # Errors
    ///
    /// Returns an error if the connection or a catalog query fails.
    pub async fn change_log_actor_stats(
        &self,
        valid_tokens: &[String],
    ) -> Result<Option<ChangeLogActorStats>> {
        let client = self.pool.get().await.context("failed to acquire DB connection")?;
        let table_exists: bool = client
            .query_one(
                "SELECT EXISTS (SELECT 1 FROM pg_class c \
                   JOIN pg_namespace n ON n.oid = c.relnamespace \
                 WHERE n.nspname = 'core' AND c.relname = 'tb_entity_change_log') AS present",
                &[],
            )
            .await
            .context("failed to check for core.tb_entity_change_log in pg_class")?
            .get("present");
        if !table_exists {
            return Ok(None);
        }

        let row = client
            .query_one(
                "SELECT \
                   (SELECT count(*) FROM core.tb_entity_change_log \
                     WHERE actor_type IS NULL) AS null_rows, \
                   (SELECT COALESCE(array_agg(DISTINCT actor_type ORDER BY actor_type), \
                                    ARRAY[]::text[]) \
                      FROM core.tb_entity_change_log \
                     WHERE actor_type IS NOT NULL AND actor_type <> ALL($1)) AS unknown_values, \
                   EXISTS (SELECT 1 FROM pg_constraint con \
                             JOIN pg_class c ON c.oid = con.conrelid \
                             JOIN pg_namespace n ON n.oid = c.relnamespace \
                           WHERE n.nspname = 'core' AND c.relname = 'tb_entity_change_log' \
                             AND con.conname = 'chk_entity_change_log_actor_type') \
                     AS constraint_installed",
                &[&valid_tokens],
            )
            .await
            .context("failed to query change-log actor attribution stats")?;
        Ok(Some(ChangeLogActorStats {
            null_rows:            row.get("null_rows"),
            unknown_values:       row.get("unknown_values"),
            constraint_installed: row.get("constraint_installed"),
        }))
    }

    /// Read the security posture of `core.fn_entity_change_log_capture()` (#443 /
    /// #437 F6): whether it is `SECURITY DEFINER` (`pg_proc.prosecdef`) and the
    /// pinned `search_path` from `pg_proc.proconfig`, if any.
    ///
    /// Returns `None` when the function is absent — the doctor check reads that as
    /// "not present, skipped".
    ///
    /// # Errors
    ///
    /// Returns an error if the connection or the catalog query fails.
    pub async fn capture_fn_security(&self) -> Result<Option<CaptureFnSecurity>> {
        let client = self.pool.get().await.context("failed to acquire DB connection")?;
        let rows = client
            .query(
                "SELECT p.prosecdef AS security_definer, \
                        (SELECT cfg FROM unnest(p.proconfig) AS cfg \
                          WHERE cfg LIKE 'search_path=%' LIMIT 1) AS search_path_cfg \
                 FROM pg_proc p \
                   JOIN pg_namespace n ON n.oid = p.pronamespace \
                 WHERE n.nspname = 'core' AND p.proname = 'fn_entity_change_log_capture' \
                 LIMIT 1",
                &[],
            )
            .await
            .context("failed to query capture-function security from pg_proc")?;
        Ok(rows.first().map(|row| {
            let raw: Option<String> = row.get("search_path_cfg");
            CaptureFnSecurity {
                security_definer: row.get("security_definer"),
                search_path:      raw
                    .map(|s| s.strip_prefix("search_path=").unwrap_or(&s).to_string()),
            }
        }))
    }
}

/// Build an [`OutColumn`] from a `(name, type_name, is_enum)` catalog row.
fn row_to_out_column(row: &tokio_postgres::Row) -> OutColumn {
    OutColumn {
        name:      row.get("name"),
        type_name: row.get("type_name"),
        is_enum:   row.get("is_enum"),
    }
}

/// Split a possibly schema-qualified function name into `(schema, name)`.
///
/// Mirrors the runtime's identifier handling: an unqualified name (no `.`)
/// resolves via `search_path`; a `schema.fn` name pins the schema. Split on the
/// first `.` so `schema.fn` → `(Some("schema"), "fn")`.
fn split_qualified(sql_source: &str) -> (Option<String>, String) {
    match sql_source.split_once('.') {
        Some((schema, name)) => (Some(schema.to_string()), name.to_string()),
        None => (None, sql_source.to_string()),
    }
}

/// Whether any node of an `EXPLAIN (FORMAT JSON)` plan reads an index.
fn plan_reads_index(plan: &serde_json::Value) -> bool {
    match plan {
        serde_json::Value::Object(node) => {
            node.contains_key("Index Name") || node.values().any(plan_reads_index)
        },
        serde_json::Value::Array(items) => items.iter().any(plan_reads_index),
        _ => false,
    }
}

#[cfg(test)]
mod trimmed_whitespace_tests {
    use super::TRIMMED_WHITESPACE;

    /// The set is exactly the characters `str::trim` strips, over every code point.
    #[test]
    fn the_set_is_rusts_whitespace() {
        let listed: std::collections::BTreeSet<char> = TRIMMED_WHITESPACE.chars().collect();
        let rust: std::collections::BTreeSet<char> = (0..=u32::from(char::MAX))
            .filter_map(char::from_u32)
            .filter(|c| c.is_whitespace())
            .collect();
        assert_eq!(listed, rust);
        assert_eq!(listed.len(), TRIMMED_WHITESPACE.chars().count(), "no character twice");
    }
}
