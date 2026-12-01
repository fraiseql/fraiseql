//! `fraiseql setup` - Install FraiseQL helpers to a PostgreSQL database.
//!
//! Installs SQL helper functions (`fraiseql.mutation_ok`, `fraiseql.mutation_err`,
//! etc.) to the target database. These helpers reduce boilerplate when writing
//! mutation functions under the v2.4.0 protocol.

use anyhow::{Context, Result};
use fraiseql_guard::ddl::lock_prefixed;
use tracing::info;

use crate::output::OutputFormatter;

/// SQL helper library version (must match sql/helpers/mutation_response.sql)
const HELPERS_VERSION: &str = "2.4.0";

/// The SQL helper library content embedded as a const
const MUTATION_RESPONSE_SQL: &str = include_str!("../../../sql/helpers/mutation_response.sql");

/// The cascade builders (`fraiseql.build_cascade`, `cascade_entity`,
/// `deleted_entity`, `cascade_invalidation`) — the paved path for authoring a
/// spec-conformant, RLS-safe cascade.
const CASCADE_SQL: &str = include_str!("../../../sql/helpers/cascade.sql");

/// The change-log contract table (`core.tb_entity_change_log`) the mutation executor's
/// transactional-outbox CTE writes in-txn (#569). Vendored **byte-for-byte** from
/// `crates/fraiseql-observers/migrations/08_create_entity_change_log_contract.sql`, which
/// owns the contract; the `changelog_contract_matches_observers_migration` test fails if
/// the two drift. Idempotent DDL (`CREATE TABLE IF NOT EXISTS` + `ALTER … ADD COLUMN IF
/// NOT EXISTS`), so re-running `setup` is safe.
const CHANGELOG_CONTRACT_SQL: &str =
    include_str!("../../../sql/helpers/entity_change_log_contract.sql");

/// What `fraiseql setup` does besides installing the helpers and the change-log table.
#[derive(Debug, Clone, Copy, Default)]
pub struct SetupOptions {
    /// Print what would be installed and change nothing.
    pub dry_run:        bool,
    /// Also turn on Row-Level Security for `core.tb_entity_change_log`, with its tenant
    /// read policy and its write policy (observers migration 12), after the table.
    pub change_log_rls: bool,
}

/// Run the setup command to install helpers to a database.
///
/// # Errors
///
/// Returns an error if database connection fails, SQL execution fails,
/// or the URL cannot be resolved.
pub async fn run(
    database_url: Option<&str>,
    options: SetupOptions,
    formatter: &OutputFormatter,
) -> Result<()> {
    if options.dry_run {
        // For dry-run, use provided URL or a placeholder
        let db_url = database_url.unwrap_or("postgres://user:pass@localhost/db");
        print_dry_run(db_url, options, formatter);
        return Ok(());
    }

    // Resolve database URL for actual execution
    let db =
        super::migrate::resolve_database(database_url).context("Failed to resolve database URL")?;

    formatter.progress(&format!(
        "🔧 Installing FraiseQL mutation helpers (v{}) to database...",
        HELPERS_VERSION
    ));

    // Connect to database and get a pool
    let pool = connect_to_database(&db.url, &db.tls)
        .await
        .context("Failed to connect to database")?;

    // Apply the SQL helpers
    apply_helpers(&pool, formatter).await.context("Failed to apply helpers")?;
    if options.change_log_rls {
        apply_change_log_rls(&pool, formatter)
            .await
            .context("Failed to turn on Row-Level Security for the change-log")?;
    }

    // Report success
    formatter.progress(&format!(
        "✅ FraiseQL mutation helpers v{} installed successfully",
        HELPERS_VERSION
    ));

    formatter.progress("Installed functions:");
    formatter.progress("  - fraiseql.library_version()");
    formatter.progress("  - fraiseql.mutation_ok(...)");
    formatter.progress("  - fraiseql.mutation_err(...)");
    formatter.progress("Installed tables:");
    formatter.progress("  - core.tb_entity_change_log (mutation change-log outbox — #569)");
    if options.change_log_rls {
        formatter.progress("Row-Level Security on core.tb_entity_change_log:");
        formatter.progress("  - p_change_log_tenant_read, p_change_log_insert");
    }

    Ok(())
}

/// Print what would be done (dry run mode)
fn print_dry_run(db_url: &str, options: SetupOptions, formatter: &OutputFormatter) {
    formatter.progress("📋 DRY RUN MODE (no changes will be made)");
    formatter.progress("");
    formatter.progress(&format!("Database URL: {}", fraiseql_guard::redact::Url(db_url)));
    formatter.progress("");
    formatter.progress("Would install:");
    formatter.progress("  - fraiseql.mutation_ok/err/library_version helpers");
    formatter.progress("  - fraiseql.build_cascade cascade builders");
    formatter.progress("  - core.tb_entity_change_log change-log contract table (#569)");
    if options.change_log_rls {
        formatter.progress("  - Row-Level Security on core.tb_entity_change_log");
    }
    formatter.progress("");
    formatter.progress("Mutation-helper SQL that will be executed:");
    formatter.progress("");
    formatter.progress(MUTATION_RESPONSE_SQL);
    formatter.progress("");
    formatter.progress("To apply these changes, run without --dry-run:");
    formatter.progress(&format!(
        "  fraiseql setup --database '{}'",
        fraiseql_guard::redact::Url(db_url)
    ));
}

/// Connect to the database using a deadpool connection pool
async fn connect_to_database(
    db_url: &str,
    tls: &fraiseql_db::postgres::PostgresTlsConfig,
) -> Result<deadpool_postgres::Pool> {
    let pool = crate::connection::postgres_pool(db_url, "setup", tls).await?;
    info!("Connected to database");

    Ok(pool)
}

/// Apply the SQL helpers to the database
async fn apply_helpers(pool: &deadpool_postgres::Pool, formatter: &OutputFormatter) -> Result<()> {
    formatter.progress("📝 Applying SQL helpers...");

    // Get a client from the pool
    let client = pool.get().await.context("Failed to acquire database connection")?;

    // Execute the whole helper library as a single simple-query batch. The file
    // defines dollar-quoted PL/pgSQL function bodies (`$$ … ; … $$`) and a
    // trailing `DO`-block self-test, so it CANNOT be split on `;` — doing so
    // shreds the function bodies and installs nothing (#426). `batch_execute`
    // uses the simple-query protocol, which understands dollar-quoting and
    // multi-statement scripts (the same way `psql -f` runs the file). Each script runs as
    // one implicit transaction under the workspace's DDL lock, so `fraiseql setup` against a
    // database a server is booting on does not race the server's own scripts.
    client
        .batch_execute(&lock_prefixed(MUTATION_RESPONSE_SQL))
        .await
        .context("Failed to install FraiseQL helper library")?;

    // Install the cascade builders (depend on the `fraiseql` schema created above).
    client
        .batch_execute(&lock_prefixed(CASCADE_SQL))
        .await
        .context("Failed to install FraiseQL cascade builders")?;

    // Install the change-log contract table (#569). The mutation executor wraps every
    // mutation in a transactional-outbox CTE that writes `core.tb_entity_change_log`, so
    // without this table the first mutation fails at prepare with a bare
    // `relation "core.tb_entity_change_log" does not exist`. Idempotent DDL — safe to
    // re-run. Row-Level Security on the change-log is opt-in: `--change-log-rls`.
    client
        .batch_execute(&lock_prefixed(CHANGELOG_CONTRACT_SQL))
        .await
        .context("Failed to install FraiseQL change-log contract table")?;

    formatter.progress("✓ SQL helpers + change-log contract applied");

    // Verify installation
    let version: String = client
        .query_one("SELECT fraiseql.library_version() AS version", &[])
        .await
        .context("Failed to verify helper installation")?
        .get("version");

    if version == HELPERS_VERSION {
        info!("Helper version verified: {}", version);
    } else {
        // This is a soft warning, not a hard failure
        formatter.progress(&format!(
            "⚠️  Version mismatch: expected {}, got {}",
            HELPERS_VERSION, version
        ));
    }

    Ok(())
}

/// Turn on Row-Level Security for `core.tb_entity_change_log` (observers migration 12):
/// `ENABLE` (not `FORCE`), the tenant read policy and the write policy, and no `PUBLIC`
/// grant on the table or its views. Idempotent, so running setup again changes nothing.
/// Runs after [`apply_helpers`], which creates the table.
async fn apply_change_log_rls(
    pool: &deadpool_postgres::Pool,
    formatter: &OutputFormatter,
) -> Result<()> {
    let client = pool.get().await.context("Failed to acquire database connection")?;
    client
        .batch_execute(&lock_prefixed(fraiseql_observers::migrations::entity_change_log_rls_sql()))
        .await?;
    formatter.progress("✓ Row-Level Security on core.tb_entity_change_log");
    Ok(())
}

#[cfg(test)]
mod tests;
