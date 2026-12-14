//! Token revocation — reject JWTs whose `jti` claim has been revoked.
//!
//! After JWT signature verification succeeds, the server checks the token's
//! `jti` (JWT ID) claim against a revocation store.  If the `jti` is present,
//! the token is rejected with 401.
//!
//! Two production backends: Redis (recommended) and PostgreSQL (fallback).
//! An in-memory backend is provided for testing and single-instance dev.
//!
//! Revoked JTIs expire automatically when the JWT's `exp` claim passes, keeping
//! the store bounded.

#[cfg(test)]
mod tests;

use std::sync::Arc;

use async_trait::async_trait;
use dashmap::DashMap;
// ───────────────────────────────────────────────────────────────
// Configuration
// ───────────────────────────────────────────────────────────────
/// Token revocation configuration embedded in the compiled schema.
///
/// The compiled `[security.token_revocation]` shape — the schema seam owns it
/// (#977), so the CLI, the compiled artefact and this server share one type.
pub use fraiseql_core::schema::TokenRevocationSecurityConfig as TokenRevocationConfig;
use fraiseql_core::utils::clock::{Clock, SystemClock};
use fraiseql_guard::deployment::Deployment;
use fraiseql_time::Timestamp;
use tracing::{debug, info, warn};

// ───────────────────────────────────────────────────────────────
// Trait
// ───────────────────────────────────────────────────────────────

/// Revocation store abstraction.
// Reason: used as dyn Trait (Arc<dyn RevocationStore>); async_trait ensures Send bounds and
// dyn-compatibility async_trait: dyn-dispatch required; remove when RTN + Send is stable (RFC 3425)
#[async_trait]
pub trait RevocationStore: Send + Sync {
    /// Whether revocation state is shared across replicas (#874).
    ///
    /// Defaults to `false` (per-process): a store must opt in. Redis and
    /// PostgreSQL stores share state; the in-memory store does not, so a
    /// logout on one replica leaves the token accepted by the others.
    fn is_distributed(&self) -> bool {
        false
    }

    /// Check if a JTI has been revoked.
    async fn is_revoked(&self, jti: &str) -> Result<bool, RevocationError>;

    /// Revoke a single JTI.  `ttl_secs` is the remaining JWT lifetime —
    /// the store should auto-expire the entry after this duration.
    async fn revoke(&self, jti: &str, ttl_secs: u64) -> Result<(), RevocationError>;

    /// Revoke **all** of a user's tokens by recording a per-user *epoch*: every token
    /// for `sub` whose `iat` (issued-at) is at or before now is henceforth rejected by
    /// [`user_revoked_after`](Self::user_revoked_after).
    ///
    /// This is an epoch, not a row delete — it catches tokens that were never
    /// individually revoked (and tokens with no `jti`), which the previous sub-keyed
    /// delete could not. `ttl_secs` bounds how long the epoch is retained; it must
    /// exceed the maximum access-token lifetime so no pre-revocation token outlives it.
    async fn revoke_all_for_user(&self, sub: &str, ttl_secs: u64) -> Result<(), RevocationError>;

    /// Return the `revoke-all` epoch (unix seconds) currently in effect for `sub`, or
    /// `None` when the user has no active epoch. Tokens with `iat <= epoch` are revoked.
    async fn user_revoked_after(&self, sub: &str) -> Result<Option<i64>, RevocationError>;
}

/// Revocation store error.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum RevocationError {
    /// Backend is unreachable or returned an error.
    #[error("revocation store error: {0}")]
    Backend(String),
}

/// `clock`'s time as a [`Timestamp`]; the last representable one past its range.
fn now_on(clock: &dyn Clock) -> Timestamp {
    let since = clock.now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
    i64::try_from(since.as_secs())
        .ok()
        .and_then(|second| {
            Timestamp::new(second, i32::try_from(since.subsec_nanos()).unwrap_or(0)).ok()
        })
        .unwrap_or_else(crate::time_text::last)
}

// ───────────────────────────────────────────────────────────────
// In-memory backend
// ───────────────────────────────────────────────────────────────

/// In-memory revocation store for testing and single-instance dev.
pub struct InMemoryRevocationStore {
    /// Map of JTI → (sub, `expires_at`).
    pub(crate) entries:     DashMap<String, (String, Timestamp)>,
    /// Per-user `revoke-all` epochs: `sub` → (`revoked_after` unix seconds, entry expiry).
    pub(crate) user_epochs: DashMap<String, (i64, Timestamp)>,
    clock:                  Arc<dyn Clock>,
}

impl InMemoryRevocationStore {
    /// Create a new, empty in-memory revocation store.
    #[must_use]
    pub fn new() -> Self {
        Self {
            entries:     DashMap::new(),
            user_epochs: DashMap::new(),
            clock:       Arc::new(SystemClock),
        }
    }

    /// This store on `clock`: every instant it records or compares is read from it.
    #[must_use]
    pub fn with_clock(mut self, clock: Arc<dyn Clock>) -> Self {
        self.clock = clock;
        self
    }

    /// Remove expired entries (single-JTI revocations and per-user epochs).
    pub fn cleanup_expired(&self) {
        let now = now_on(&*self.clock);
        self.entries.retain(|_, (_, exp)| *exp > now);
        self.user_epochs.retain(|_, (_, exp)| *exp > now);
    }
}

impl Default for InMemoryRevocationStore {
    fn default() -> Self {
        Self::new()
    }
}

// Reason: RevocationStore is defined with #[async_trait]; all implementations must match
// its transformed method signatures to satisfy the trait contract
// async_trait: dyn-dispatch required; remove when RTN + Send is stable (RFC 3425)
#[async_trait]
impl RevocationStore for InMemoryRevocationStore {
    async fn is_revoked(&self, jti: &str) -> Result<bool, RevocationError> {
        if let Some(entry) = self.entries.get(jti) {
            let (_, expires_at) = entry.value();
            if *expires_at > now_on(&*self.clock) {
                return Ok(true);
            }
            // Expired — remove lazily.
            drop(entry);
            self.entries.remove(jti);
        }
        Ok(false)
    }

    async fn revoke(&self, jti: &str, ttl_secs: u64) -> Result<(), RevocationError> {
        let expires_at = crate::time_text::later_by(now_on(&*self.clock), ttl_secs);
        // We store an empty sub — single-JTI revocation doesn't need sub. A shorter
        // lifetime recorded later does not shorten the one already held.
        self.entries
            .entry(jti.to_string())
            .and_modify(|(_, held)| *held = (*held).max(expires_at))
            .or_insert((String::new(), expires_at));
        Ok(())
    }

    async fn revoke_all_for_user(&self, sub: &str, ttl_secs: u64) -> Result<(), RevocationError> {
        // Record a per-user epoch: every token for `sub` with iat <= now is revoked.
        // This catches tokens that were never individually revoked (and tokens with no
        // jti) — unlike the previous sub-keyed delete, which only ever matched the empty
        // sub written by `revoke`, so it removed nothing.
        // The epoch and its retention only move forward: a call on a clock stepped back
        // does not end fewer tokens than an earlier one did.
        let now = now_on(&*self.clock);
        let expires_at = crate::time_text::later_by(now, ttl_secs);
        self.user_epochs
            .entry(sub.to_string())
            .and_modify(|(after, held)| {
                *after = (*after).max(now.as_second());
                *held = (*held).max(expires_at);
            })
            .or_insert((now.as_second(), expires_at));
        Ok(())
    }

    async fn user_revoked_after(&self, sub: &str) -> Result<Option<i64>, RevocationError> {
        if let Some(entry) = self.user_epochs.get(sub) {
            let (revoked_after, expires_at) = *entry.value();
            if expires_at > now_on(&*self.clock) {
                return Ok(Some(revoked_after));
            }
            // Expired — remove lazily.
            drop(entry);
            self.user_epochs.remove(sub);
        }
        Ok(None)
    }
}

// ───────────────────────────────────────────────────────────────
// Redis backend (optional)
// ───────────────────────────────────────────────────────────────

/// Redis-backed JWT revocation store.
///
/// Stores revoked JTI claims in Redis with automatic TTL-based expiry.
/// Requires the `redis-rate-limiting` feature.
#[cfg(feature = "redis-rate-limiting")]
pub struct RedisRevocationStore {
    pool:       redis::aio::ConnectionManager,
    key_prefix: String,
    clock:      Arc<dyn Clock>,
}

/// Write `ARGV[1]` under `KEYS[1]` for `ARGV[2]` seconds unless the key already holds a
/// larger value or a longer time to live: each only moves forward, in one step.
#[cfg(feature = "redis-rate-limiting")]
const KEEP_LATEST: &str = r"
local value = tonumber(ARGV[1])
local ttl = tonumber(ARGV[2])
local held = tonumber(redis.call('GET', KEYS[1]))
if held and held > value then value = held end
local left = redis.call('TTL', KEYS[1])
if left > ttl then ttl = left end
redis.call('SET', KEYS[1], value, 'EX', ttl)
return value
";

#[cfg(feature = "redis-rate-limiting")]
impl RedisRevocationStore {
    /// [`KEEP_LATEST`] on `key`.
    async fn keep_latest(
        &self,
        key: &str,
        value: i64,
        ttl_secs: u64,
    ) -> Result<(), RevocationError> {
        let mut conn = self.pool.clone();
        let _: i64 = redis::Script::new(KEEP_LATEST)
            .key(key)
            .arg(value)
            .arg(ttl_secs)
            .invoke_async(&mut conn)
            .await
            .map_err(|e| RevocationError::Backend(format!("Redis SET EX: {e}")))?;
        Ok(())
    }

    /// Connect to Redis and prepare the revocation store.
    ///
    /// Connects eagerly: `redis::Client::open` only validates the URL, so a
    /// well-formed URL pointing at nothing used to "build" a store whose every
    /// operation failed at request time — which is how a configured-but-down
    /// Redis booted into a silent per-process fallback (#770). The
    /// `ConnectionManager` reconnects on its own across runtime blips; the only
    /// window that needs a hard check is boot.
    ///
    /// # Errors
    ///
    /// Returns an error if the Redis URL is invalid or the initial connection
    /// fails.
    pub async fn new(redis_url: &str) -> Result<Self, RevocationError> {
        let client = redis::Client::open(redis_url)
            .map_err(|e| RevocationError::Backend(format!("Redis connection error: {e}")))?;
        let pool = redis::aio::ConnectionManager::new(client)
            .await
            .map_err(|e| RevocationError::Backend(format!("Redis connection error: {e}")))?;
        Ok(Self {
            pool,
            key_prefix: "fraiseql:revoked:".into(),
            clock: Arc::new(SystemClock),
        })
    }

    /// This store on `clock`: the sign-out-everywhere epoch it records is read from it. Entry
    /// expiry is Redis's own TTL.
    #[must_use]
    pub fn with_clock(mut self, clock: Arc<dyn Clock>) -> Self {
        self.clock = clock;
        self
    }
}

#[cfg(feature = "redis-rate-limiting")]
// Reason: RevocationStore is defined with #[async_trait]; all implementations must match
// its transformed method signatures to satisfy the trait contract
// async_trait: dyn-dispatch required; remove when RTN + Send is stable (RFC 3425)
#[async_trait]
impl RevocationStore for RedisRevocationStore {
    fn is_distributed(&self) -> bool {
        true
    }

    async fn is_revoked(&self, jti: &str) -> Result<bool, RevocationError> {
        use redis::AsyncCommands;
        let mut conn = self.pool.clone();
        let key = format!("{}{jti}", self.key_prefix);
        let exists: bool = conn
            .exists(&key)
            .await
            .map_err(|e| RevocationError::Backend(format!("Redis EXISTS: {e}")))?;
        Ok(exists)
    }

    async fn revoke(&self, jti: &str, ttl_secs: u64) -> Result<(), RevocationError> {
        // A shorter lifetime recorded later does not shorten the one already held.
        let key = format!("{}{jti}", self.key_prefix);
        self.keep_latest(&key, 1, ttl_secs).await
    }

    async fn revoke_all_for_user(&self, sub: &str, ttl_secs: u64) -> Result<(), RevocationError> {
        // Record a per-user epoch under a single key (`…:user:{sub}`) with TTL. The old
        // implementation SCANned `…:user:{sub}:*`, a namespace `revoke` never wrote, so it
        // always matched nothing. The epoch is checked against each token's `iat`. It and
        // its retention only move forward: a replica whose clock is behind does not end
        // fewer tokens than an earlier call did.
        let key = format!("{}user:{sub}", self.key_prefix);
        self.keep_latest(&key, now_on(&*self.clock).as_second(), ttl_secs).await
    }

    async fn user_revoked_after(&self, sub: &str) -> Result<Option<i64>, RevocationError> {
        use redis::AsyncCommands;
        let mut conn = self.pool.clone();
        let key = format!("{}user:{sub}", self.key_prefix);
        // Redis auto-expires the key after its TTL, so a present value is always live.
        let epoch: Option<i64> = conn
            .get(&key)
            .await
            .map_err(|e| RevocationError::Backend(format!("Redis GET: {e}")))?;
        Ok(epoch)
    }
}

// ───────────────────────────────────────────────────────────────
// PostgreSQL backend
// ───────────────────────────────────────────────────────────────

/// Idempotent DDL for the PostgreSQL revocation store.
///
/// `fraiseql_revoked_tokens` holds single-JTI revocations; `fraiseql_revoked_users`
/// holds per-user `revoke-all` epochs (`revoked_after` unix seconds, retained until
/// `expires_at`).
pub const REVOKED_TOKENS_SCHEMA_SQL: &str = "\
CREATE SCHEMA IF NOT EXISTS fraiseql_control;
CREATE TABLE IF NOT EXISTS fraiseql_control.fraiseql_revoked_tokens (
    jti TEXT PRIMARY KEY,
    sub TEXT,
    expires_at TIMESTAMPTZ NOT NULL
);
CREATE TABLE IF NOT EXISTS fraiseql_control.fraiseql_revoked_users (
    sub TEXT PRIMARY KEY,
    revoked_after BIGINT NOT NULL,
    expires_at TIMESTAMPTZ NOT NULL
);
-- Each index is guarded by the catalog: a boot over a current schema takes no
-- table lock, where `IF NOT EXISTS` alone still would.
DO $revoked_tokens_shape$
BEGIN
    IF to_regclass('fraiseql_control.idx_fraiseql_revoked_tokens_sub') IS NULL THEN
        CREATE INDEX idx_fraiseql_revoked_tokens_sub ON fraiseql_control.fraiseql_revoked_tokens (sub);
    END IF;
    IF to_regclass('fraiseql_control.idx_fraiseql_revoked_tokens_expires') IS NULL THEN
        CREATE INDEX idx_fraiseql_revoked_tokens_expires ON fraiseql_control.fraiseql_revoked_tokens (expires_at);
    END IF;
    IF to_regclass('fraiseql_control.idx_fraiseql_revoked_users_expires') IS NULL THEN
        CREATE INDEX idx_fraiseql_revoked_users_expires ON fraiseql_control.fraiseql_revoked_users (expires_at);
    END IF;
END
$revoked_tokens_shape$;";

/// PostgreSQL-backed JWT revocation store.
///
/// Persists revoked `jti` claims in `fraiseql_revoked_tokens`, so revocations
/// survive a restart and are shared across replicas — unlike the in-memory
/// backend, which the server silently fell back to for `backend = "postgres"`
/// before this was implemented (#357). Each row carries an `expires_at` matching
/// the JWT's remaining lifetime; `is_revoked` ignores expired rows and
/// [`cleanup_expired`](Self::cleanup_expired) prunes them.
pub struct PostgresRevocationStore {
    pool:  sqlx::PgPool,
    clock: Arc<dyn Clock>,
}

impl PostgresRevocationStore {
    /// Create a Postgres revocation store, ensuring the backing table exists
    /// (idempotent DDL).
    ///
    /// # Errors
    ///
    /// Returns [`RevocationError::Backend`] if the schema cannot be created.
    pub async fn new(pool: sqlx::PgPool) -> Result<Self, RevocationError> {
        crate::migration_lock::run_migration(&pool, REVOKED_TOKENS_SCHEMA_SQL)
            .await
            .map_err(|e| RevocationError::Backend(format!("schema creation failed: {e}")))?;
        Ok(Self {
            pool,
            clock: Arc::new(SystemClock),
        })
    }

    /// This store on `clock`: every instant it records or compares is read from it, not
    /// from the database's `NOW()`.
    #[must_use]
    pub fn with_clock(mut self, clock: Arc<dyn Clock>) -> Self {
        self.clock = clock;
        self
    }

    /// Delete expired revocation rows. Optional housekeeping; `is_revoked` already
    /// ignores expired entries, so this only reclaims space.
    ///
    /// # Errors
    ///
    /// Returns [`RevocationError::Backend`] if the delete fails.
    pub async fn cleanup_expired(&self) -> Result<u64, RevocationError> {
        let now = now_on(&*self.clock);
        let tokens = sqlx::query(
            "DELETE FROM fraiseql_control.fraiseql_revoked_tokens WHERE expires_at <= $1",
        )
        .bind(now)
        .execute(&self.pool)
        .await
        .map_err(|e| RevocationError::Backend(format!("cleanup failed: {e}")))?;
        let users = sqlx::query(
            "DELETE FROM fraiseql_control.fraiseql_revoked_users WHERE expires_at <= $1",
        )
        .bind(now)
        .execute(&self.pool)
        .await
        .map_err(|e| RevocationError::Backend(format!("cleanup failed: {e}")))?;
        Ok(tokens.rows_affected() + users.rows_affected())
    }
}

// Reason: RevocationStore is defined with #[async_trait]; all implementations must match
// its transformed method signatures to satisfy the trait contract
// async_trait: dyn-dispatch required; remove when RTN + Send is stable (RFC 3425)
#[async_trait]
impl RevocationStore for PostgresRevocationStore {
    fn is_distributed(&self) -> bool {
        // The database is shared by every replica.
        true
    }

    async fn is_revoked(&self, jti: &str) -> Result<bool, RevocationError> {
        let revoked: bool = sqlx::query_scalar(
            "SELECT EXISTS (
                 SELECT 1 FROM fraiseql_control.fraiseql_revoked_tokens WHERE jti = $1 AND expires_at > $2
             )",
        )
        .bind(jti)
        .bind(now_on(&*self.clock))
        .fetch_one(&self.pool)
        .await
        .map_err(|e| RevocationError::Backend(format!("is_revoked query failed: {e}")))?;
        Ok(revoked)
    }

    async fn revoke(&self, jti: &str, ttl_secs: u64) -> Result<(), RevocationError> {
        let expires_at = crate::time_text::later_by(now_on(&*self.clock), ttl_secs);
        // Single-JTI revocation does not carry a `sub` (the trait signature has none);
        // it is recorded NULL, matching the in-memory backend.
        sqlx::query(
            "INSERT INTO fraiseql_control.fraiseql_revoked_tokens (jti, sub, expires_at)
             VALUES ($1, NULL, $2)
             ON CONFLICT (jti) DO UPDATE
                 SET expires_at = GREATEST(fraiseql_revoked_tokens.expires_at, EXCLUDED.expires_at)",
        )
        .bind(jti)
        .bind(expires_at)
        .execute(&self.pool)
        .await
        .map_err(|e| RevocationError::Backend(format!("revoke insert failed: {e}")))?;
        Ok(())
    }

    async fn revoke_all_for_user(&self, sub: &str, ttl_secs: u64) -> Result<(), RevocationError> {
        // Upsert a per-user epoch. The previous `DELETE … WHERE sub = $1` removed nothing
        // because `revoke` records sub = NULL; this records "all of sub's tokens issued at
        // or before now are revoked", checked against each token's `iat`. "Now" is the
        // store's clock, as for the other stores, not the database's. The epoch and its
        // retention only move forward: a replica whose clock is behind does not end fewer
        // tokens than an earlier call did.
        let now = now_on(&*self.clock);
        let expires_at = crate::time_text::later_by(now, ttl_secs);
        sqlx::query(
            "INSERT INTO fraiseql_control.fraiseql_revoked_users (sub, revoked_after, expires_at)
             VALUES ($1, $2, $3)
             ON CONFLICT (sub) DO UPDATE
                 SET revoked_after = GREATEST(fraiseql_revoked_users.revoked_after,
                                              EXCLUDED.revoked_after),
                     expires_at = GREATEST(fraiseql_revoked_users.expires_at, EXCLUDED.expires_at)",
        )
        .bind(sub)
        .bind(now.as_second())
        .bind(expires_at)
        .execute(&self.pool)
        .await
        .map_err(|e| RevocationError::Backend(format!("revoke_all_for_user failed: {e}")))?;
        Ok(())
    }

    async fn user_revoked_after(&self, sub: &str) -> Result<Option<i64>, RevocationError> {
        let epoch: Option<i64> = sqlx::query_scalar(
            "SELECT revoked_after FROM fraiseql_control.fraiseql_revoked_users
             WHERE sub = $1 AND expires_at > $2",
        )
        .bind(sub)
        .bind(now_on(&*self.clock))
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| RevocationError::Backend(format!("user_revoked_after query failed: {e}")))?;
        Ok(epoch)
    }
}

// ───────────────────────────────────────────────────────────────
// Token Revocation Manager
// ───────────────────────────────────────────────────────────────

/// High-level token revocation manager wrapping a backend store.
pub struct TokenRevocationManager {
    store:               Arc<dyn RevocationStore>,
    require_jti:         bool,
    fail_open:           bool,
    revoke_all_ttl_secs: u64,
}

impl TokenRevocationManager {
    /// Whether revocation state is shared across replicas (#874).
    #[must_use]
    pub fn is_distributed(&self) -> bool {
        self.store.is_distributed()
    }

    /// Create a new revocation manager.
    ///
    /// `revoke_all_ttl_secs` is how long a `revoke-all` epoch is retained (see
    /// [`TokenRevocationConfig::revoke_all_ttl_secs`]).
    #[must_use]
    pub fn new(
        store: Arc<dyn RevocationStore>,
        require_jti: bool,
        fail_open: bool,
        revoke_all_ttl_secs: u64,
    ) -> Self {
        Self {
            store,
            require_jti,
            fail_open,
            revoke_all_ttl_secs,
        }
    }

    /// Check if a token should be rejected, by single-JTI revocation **and** by the
    /// caller's `revoke-all` epoch.
    ///
    /// `jti`/`iat` are the token's claims; `sub` is the subject. The single-JTI check
    /// uses `jti`; the epoch check rejects when the user has an active `revoke-all` epoch
    /// and the token's `iat` is at or before it. A token with no `iat` cannot show it was
    /// issued after the epoch, so while one is active it is rejected too.
    ///
    /// Returns `Ok(())` if the token is allowed, or an error reason if rejected.
    ///
    /// # Errors
    ///
    /// Returns `TokenRejection::MissingJti` if JTI is required but absent.
    /// Returns `TokenRejection::Revoked` if the token's `jti` is revoked, or if the user
    /// has an active `revoke-all` epoch and the token's `iat` is at or before it or absent.
    /// Returns `TokenRejection::StoreUnavailable` if the revocation store is unreachable and
    /// `fail_open` is false.
    pub async fn check_token(
        &self,
        jti: Option<&str>,
        sub: &str,
        iat: Option<i64>,
    ) -> Result<(), TokenRejection> {
        // 1. Single-JTI revocation.
        match jti {
            Some(j) if !j.is_empty() => match self.store.is_revoked(j).await {
                Ok(true) => return Err(TokenRejection::Revoked),
                Ok(false) => {},
                Err(e) => {
                    warn!(error = %e, jti = %j, "Revocation store check failed");
                    if self.fail_open {
                        debug!("fail_open=true — allowing request despite store error");
                        return Ok(());
                    }
                    return Err(TokenRejection::StoreUnavailable);
                },
            },
            _ => {
                if self.require_jti {
                    return Err(TokenRejection::MissingJti);
                }
                // No JTI and not required — fall through to the epoch check.
            },
        }

        // 2. Per-user `revoke-all` epoch (catches tokens never individually revoked).
        match self.store.user_revoked_after(sub).await {
            Ok(Some(epoch)) => {
                if iat.is_none_or(|issued| issued <= epoch) {
                    return Err(TokenRejection::Revoked);
                }
                Ok(())
            },
            Ok(None) => Ok(()),
            Err(e) => {
                warn!(error = %e, sub = %sub, "Revoke-all epoch check failed");
                if self.fail_open {
                    debug!("fail_open=true — allowing request despite store error");
                    Ok(())
                } else {
                    Err(TokenRejection::StoreUnavailable)
                }
            },
        }
    }

    /// Revoke a single token by JTI.
    ///
    /// # Errors
    ///
    /// Returns `RevocationError` if the underlying revocation store operation fails.
    pub async fn revoke(&self, jti: &str, ttl_secs: u64) -> Result<(), RevocationError> {
        self.store.revoke(jti, ttl_secs).await
    }

    /// Revoke all of a user's tokens by recording a `revoke-all` epoch retained for
    /// the manager's configured `revoke_all_ttl_secs` (see
    /// [`RevocationStore::revoke_all_for_user`]).
    ///
    /// # Errors
    ///
    /// Returns `RevocationError` if the underlying revocation store operation fails.
    pub async fn revoke_all_for_user(&self, sub: &str) -> Result<(), RevocationError> {
        self.store.revoke_all_for_user(sub, self.revoke_all_ttl_secs).await
    }

    /// How long a `revoke-all` is kept, in seconds.
    #[cfg(all(test, feature = "auth"))]
    #[must_use]
    pub(crate) const fn revoke_all_ttl_secs(&self) -> u64 {
        self.revoke_all_ttl_secs
    }

    /// Return the `revoke-all` epoch currently in effect for `sub`, if any.
    ///
    /// # Errors
    ///
    /// Returns `RevocationError` if the underlying revocation store operation fails.
    pub async fn user_revoked_after(&self, sub: &str) -> Result<Option<i64>, RevocationError> {
        self.store.user_revoked_after(sub).await
    }

    /// Whether JTI is required.
    #[must_use]
    pub const fn require_jti(&self) -> bool {
        self.require_jti
    }
}

impl std::fmt::Debug for TokenRevocationManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TokenRevocationManager")
            .field("require_jti", &self.require_jti)
            .field("fail_open", &self.fail_open)
            .finish_non_exhaustive()
    }
}

/// Why a token was rejected.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum TokenRejection {
    /// Token has been revoked.
    Revoked,
    /// Token lacks a `jti` claim and `require_jti` is enabled.
    MissingJti,
    /// Revocation store is unavailable and `fail_open` is false.
    StoreUnavailable,
}

impl TokenRejection {
    /// What a refused caller is told, worded the same on every transport.
    #[must_use]
    pub const fn reason(&self) -> &'static str {
        match self {
            Self::Revoked => crate::admission::TOKEN_REVOKED,
            Self::MissingJti => "Token lacks required jti claim",
            Self::StoreUnavailable => "Revocation store unavailable",
        }
    }
}

/// The revocation check of a transport outside this crate (Arrow Flight): the store's
/// verdict, worded as the HTTP transports word it.
impl fraiseql_core::security::TokenRevocationCheck for TokenRevocationManager {
    fn check<'a>(
        &'a self,
        jti: Option<&'a str>,
        sub: &'a str,
        iat: Option<i64>,
    ) -> fraiseql_core::security::BoxFuture<'a, Result<(), &'static str>> {
        Box::pin(async move { self.check_token(jti, sub, iat).await.map_err(|r| r.reason()) })
    }
}

// ───────────────────────────────────────────────────────────────
// Builder from compiled schema
// ───────────────────────────────────────────────────────────────

/// Refuse a configured-but-unavailable Redis revocation store.
///
/// An operator who wrote `backend = "redis"` asked for revocation state shared
/// across replicas. An in-memory store is not a degraded version of that: a token
/// revoked on one replica stays valid on every other replica for its full
/// lifetime, while `/auth` keeps reporting the revocation succeeded. Both ways of
/// reaching the fallback — the `redis-rate-limiting` feature not compiled in, and
/// the Redis connection failing — used to `warn!` and carry on.
///
/// In production this is a hard error so the server refuses to boot with a false
/// "revocation is enforced" posture; in development
/// (`FRAISEQL_ENV=development`/`dev`) it is downgraded to a warning so local runs
/// still come up. Same shape as `observer_transport_check` (#350).
///
/// # Errors
///
/// Returns `ServerError::ConfigError` when `deployment` is production.
pub(crate) fn redis_revocation_unavailable_check(
    cause: &str,
    deployment: Deployment,
) -> crate::Result<()> {
    if deployment.is_production() {
        return Err(crate::ServerError::ConfigError(format!(
            "FraiseQL failed to start\n\n  \
             [security.token_revocation] backend = \"redis\" but the Redis store is \
             unavailable: {cause}.\n  \
             Falling back to in-memory would make revocation per-process: a token revoked \
             on\n  one replica would stay valid on every other replica until it expires, \
             while the\n  admin API reported success.\n\n  \
             To fix, choose one:\n    \
             - make Redis reachable (and build with `--features redis-rate-limiting`)\n    \
             - [security.token_revocation] backend = \"postgres\"\n    \
             - [security.token_revocation] backend = \"memory\" to accept per-process \
             revocation\n    \
             - [security.token_revocation] enabled = false\n\n  \
             For local development only:\n    \
             Set FRAISEQL_ENV=development to downgrade this to a warning."
        )));
    }
    warn!(
        cause,
        "[security.token_revocation] backend = \"redis\" is unavailable — falling back to \
         in-memory. Revocation is per-process: a token revoked here stays valid on other \
         replicas. Allowed only because FRAISEQL_ENV=development."
    );
    Ok(())
}

/// Build a `TokenRevocationManager` for the DB-agnostic backends (`memory`, `redis`)
/// from the compiled schema's `security.token_revocation` JSON.
///
/// The `postgres` backend is **deferred** here (returns `Ok(None)`) because it needs
/// a database connection; it is provisioned by [`build_postgres_revocation_manager`]
/// on the PostgreSQL runtime path and installed via `Server::with_revocation_manager`.
///
/// # Errors
///
/// Returns `ServerError::ConfigError` when the `token_revocation` JSON cannot be
/// parsed, or when `backend` is an unrecognised value — previously an unknown
/// backend silently fell back to in-memory, defeating the operator's intent (#357).
///
/// `revoke_all_ttl_secs` is how long the manager keeps a `revoke-all`: the value
/// [`crate::revoke_all_ttl::for_server`] resolves, not the schema's field.
pub async fn revocation_manager_from_schema(
    schema: &fraiseql_core::schema::CompiledSchema,
    revoke_all_ttl_secs: u64,
) -> crate::Result<Option<Arc<TokenRevocationManager>>> {
    revocation_manager_from_schema_in(schema, Deployment::current(), revoke_all_ttl_secs).await
}

/// [`revocation_manager_from_schema`] with the deployment mode passed in.
///
/// Split out so tests can drive the production/development split without
/// mutating process environment (mirrors `resolve_rate_limiter`).
///
/// # Errors
///
/// See [`revocation_manager_from_schema`].
pub async fn revocation_manager_from_schema_in(
    schema: &fraiseql_core::schema::CompiledSchema,
    deployment: Deployment,
    revoke_all_ttl_secs: u64,
) -> crate::Result<Option<Arc<TokenRevocationManager>>> {
    let Some(security) = schema.security.as_ref() else {
        return Ok(None);
    };
    let Some(config) = security.token_revocation.clone() else {
        return Ok(None);
    };

    if !config.enabled {
        return Ok(None);
    }

    let store: Arc<dyn RevocationStore> = match config.backend.as_str() {
        #[cfg(feature = "redis-rate-limiting")]
        "redis" => {
            let redis_url = crate::server::initialization::configured_redis_url(
                "token_revocation",
                config.redis_url.as_deref(),
                config.redis_url_env.as_deref(),
            )?;
            let url = redis_url.as_deref().unwrap_or("redis://localhost:6379");
            match RedisRevocationStore::new(url).await {
                Ok(s) => {
                    info!(backend = "redis", "Token revocation store initialized");
                    Arc::new(s)
                },
                Err(e) => {
                    redis_revocation_unavailable_check(&e.to_string(), deployment)?;
                    Arc::new(InMemoryRevocationStore::new())
                },
            }
        },
        #[cfg(not(feature = "redis-rate-limiting"))]
        "redis" => {
            redis_revocation_unavailable_check(
                "the `redis-rate-limiting` Cargo feature is not compiled into this binary",
                deployment,
            )?;
            Arc::new(InMemoryRevocationStore::new())
        },
        "memory" => {
            info!(backend = "memory", "Token revocation store initialized (in-memory)");
            Arc::new(InMemoryRevocationStore::new())
        },
        "postgres" => {
            // Needs a database connection — provisioned by the PostgreSQL runtime path
            // (build_postgres_revocation_manager) and installed via with_revocation_manager.
            info!(
                backend = "postgres",
                "Token revocation backend = postgres; provisioned by the PostgreSQL runtime"
            );
            return Ok(None);
        },
        other => {
            return Err(crate::ServerError::ConfigError(format!(
                "unknown token_revocation backend {other:?}; \
                 expected \"memory\", \"redis\", or \"postgres\""
            )));
        },
    };

    Ok(Some(Arc::new(TokenRevocationManager::new(
        store,
        config.require_jti,
        config.fail_open,
        revoke_all_ttl_secs,
    ))))
}

/// Build a PostgreSQL-backed `TokenRevocationManager` from the compiled schema's
/// `security.token_revocation` config, on the control role's pool `control`: its tables
/// live in schema `fraiseql_control`.
///
/// Returns `Ok(None)` when token revocation is disabled or the backend is not
/// `"postgres"` (the `memory`/`redis` backends are built on the generic construction
/// path by [`revocation_manager_from_schema`]). Call this on the PostgreSQL runtime
/// path and install the result with `Server::with_revocation_manager`.
///
/// # Errors
///
/// Returns an error message when the `token_revocation` config is invalid, when the
/// backend is `"postgres"` and there is no control pool, or when the backing tables
/// cannot be created.
///
/// `revoke_all_ttl_secs` is as for [`revocation_manager_from_schema`].
pub async fn build_postgres_revocation_manager(
    control: Option<&sqlx::PgPool>,
    schema: &fraiseql_core::schema::CompiledSchema,
    revoke_all_ttl_secs: u64,
) -> std::result::Result<Option<Arc<TokenRevocationManager>>, String> {
    let Some(security) = schema.security.as_ref() else {
        return Ok(None);
    };
    let Some(config) = security.token_revocation.clone() else {
        return Ok(None);
    };

    if !config.enabled || config.backend != "postgres" {
        return Ok(None);
    }

    let pool = control.cloned().ok_or_else(|| {
        "[security.token_revocation] backend = \"postgres\" keeps its state in schema \
         `fraiseql_control`, through the control role: add [control.database]"
            .to_string()
    })?;

    let store = PostgresRevocationStore::new(pool)
        .await
        .map_err(|e| format!("token revocation: {e}"))?;

    info!(backend = "postgres", "Token revocation store initialized (PostgreSQL)");
    Ok(Some(Arc::new(TokenRevocationManager::new(
        Arc::new(store),
        config.require_jti,
        config.fail_open,
        revoke_all_ttl_secs,
    ))))
}

/// Returns `true` when token revocation is enabled with the `postgres` backend.
///
/// Non-PostgreSQL runtime paths use this to warn that the backend is unavailable:
/// the binary cannot connect a PostgreSQL pool from, e.g., a MySQL `database_url`,
/// so `revocation_manager_from_schema` defers the backend and nothing builds it.
#[must_use]
pub fn revocation_backend_is_postgres(schema: &fraiseql_core::schema::CompiledSchema) -> bool {
    schema
        .security
        .as_ref()
        .and_then(|s| s.token_revocation.as_ref())
        .is_some_and(|c| c.enabled && c.backend == "postgres")
}
