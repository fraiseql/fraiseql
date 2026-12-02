//! Postgres-backed [`MfaStore`] (#367).
//!
//! `InMemoryMfaStore` keeps enrollments in process memory, so a restart
//! silently destroys every user's second factor and a second replica does not
//! see enrollments made against the first. Enrollments are **durable account
//! data**, not a short-lived code — mounting the MFA endpoints on a per-process
//! store would lock users out of their own accounts on every deploy. This store
//! is what makes `[auth.local] mfa = true` safe to serve.
//!
//! At rest: the `TOTP` secret is stored base32-encoded (it must be recoverable
//! to verify codes — it is a shared secret, not a password), recovery codes are
//! `bcrypt`-hashed and deleted as they are consumed, and challenge tokens are
//! stored as their SHA-256 hash so a database read cannot replay a live
//! challenge. The per-user failure budget lives in the same table as the
//! enrollment, so it survives restarts too — a brute-force budget that resets
//! on redeploy is not a budget.

use async_trait::async_trait;
use sha2::{Digest, Sha256};
use sqlx::{PgPool, Row};

use super::{
    BCRYPT_COST, CHALLENGE_TTL_SECS, ChallengeToken, EnrollmentResponse, FAILURE_WINDOW_SECS,
    MAX_CHALLENGE_ATTEMPTS, MAX_USER_FAILURES, MfaStore, RECOVERY_CODE_COUNT, SecondFactorPassed,
    build_totp, check_recovery_code, generate_challenge_token, generate_recovery_code,
    verify_totp_code,
};
use crate::{
    error::{AuthError, Result},
    session::{SessionStore, TokenPair, unix_now},
};

/// DDL for the `MFA` tables. Executed at boot and by the live-PG suite — which
/// is what keeps it valid PostgreSQL (the `#748` precedent).
pub const PG_MFA_SCHEMA_SQL: &str = concat!(
    claim_auth_schema!(),
    r"
CREATE TABLE IF NOT EXISTS auth.tb_mfa_enrollment (
    user_id              TEXT PRIMARY KEY,
    secret_base32        TEXT NOT NULL,
    recovery_code_hashes TEXT[] NOT NULL DEFAULT '{}',
    confirmed            BOOLEAN NOT NULL DEFAULT false,
    failure_count        INTEGER NOT NULL DEFAULT 0,
    failure_window_start BIGINT NOT NULL DEFAULT 0,
    created_at           TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE TABLE IF NOT EXISTS auth.tb_mfa_challenge (
    token_hash BYTEA PRIMARY KEY,
    user_id    TEXT NOT NULL,
    expires_at BIGINT NOT NULL,
    attempts   INTEGER NOT NULL DEFAULT 0
);
-- Each statement is guarded by the catalog: a boot over a current schema takes no
-- table lock, where `IF NOT EXISTS` alone still would.
DO $mfa_shape$
BEGIN
    IF to_regclass('auth.idx_mfa_challenge_expires') IS NULL THEN
        CREATE INDEX idx_mfa_challenge_expires ON auth.tb_mfa_challenge (expires_at);
    END IF;
END
$mfa_shape$;
REVOKE ALL ON auth.tb_mfa_enrollment FROM PUBLIC;
REVOKE ALL ON auth.tb_mfa_challenge FROM PUBLIC;
"
);

/// Hash a challenge token for storage/lookup. Storing the token verbatim would
/// let a database read replay a live challenge.
fn challenge_hash(token: &str) -> Vec<u8> {
    Sha256::digest(token.as_bytes()).to_vec()
}

fn db_err(e: sqlx::Error) -> AuthError {
    AuthError::DatabaseError {
        message: e.to_string(),
    }
}

/// End the second-factor challenges still pending for `user_id`, on `conn`, so that the
/// sign-ins they were issued for do not complete.
///
/// A deployment without the `MFA` tables has no challenge to end; any other failure is
/// returned, and fails the step it is part of.
///
/// # Errors
///
/// [`AuthError::DatabaseError`] if the store fails.
pub(crate) async fn end_pending_challenges(
    conn: &mut sqlx::PgConnection,
    user_id: &str,
) -> Result<()> {
    let present: bool =
        sqlx::query_scalar("SELECT to_regclass('auth.tb_mfa_challenge') IS NOT NULL")
            .fetch_one(&mut *conn)
            .await
            .map_err(db_err)?;
    if present {
        sqlx::query("DELETE FROM auth.tb_mfa_challenge WHERE user_id = $1")
            .bind(user_id)
            .execute(&mut *conn)
            .await
            .map_err(db_err)?;
    }
    Ok(())
}

/// Postgres-backed `TOTP` `MFA` store.
#[derive(Debug, Clone)]
pub struct PgMfaStore {
    db: PgPool,
}

/// A loaded enrollment row.
struct EnrollmentRow {
    secret_base32:        String,
    recovery_code_hashes: Vec<String>,
    confirmed:            bool,
    failure_count:        i32,
    failure_window_start: i64,
}

impl PgMfaStore {
    /// Create a store over an existing pool.
    #[must_use]
    pub const fn new(db: PgPool) -> Self {
        Self { db }
    }

    /// Execute the table DDL. Idempotent.
    ///
    /// # Errors
    ///
    /// Returns [`AuthError::DatabaseError`] if a statement fails.
    pub async fn init(&self) -> Result<()> {
        // raw_sql: a multi-statement batch whose schema claim is a `DO` block, which a
        // split on `;` would cut apart.
        // Reason: the crate's own DDL constant, behind the workspace's fixed lock statement.
        sqlx::raw_sql(sqlx::AssertSqlSafe(fraiseql_guard::ddl::lock_prefixed(PG_MFA_SCHEMA_SQL)))
            .execute(&self.db)
            .await
            .map_err(db_err)?;
        Ok(())
    }

    /// A challenge for `user_id` when it has a confirmed enrollment, `None` when it has none
    /// or one still unconfirmed. Called where every sign-in path mints its session.
    ///
    /// A deployment that never enabled `MFA` has no enrollment table, and that one condition
    /// (the Postgres `undefined_table` code) reads as "not enrolled", as the account check
    /// beside it does. Every other error refuses the sign-in: answering "not enrolled" to a
    /// store that cannot answer would skip the second factor.
    ///
    /// # Errors
    ///
    /// [`AuthError::RateLimited`] while the user's failure budget is spent, and
    /// [`AuthError::DatabaseError`] if the store fails.
    pub async fn challenge_if_enrolled(&self, user_id: &str) -> Result<Option<ChallengeToken>> {
        let confirmed = sqlx::query_scalar::<_, bool>(
            "SELECT confirmed FROM auth.tb_mfa_enrollment WHERE user_id = $1",
        )
        .bind(user_id)
        .fetch_optional(&self.db)
        .await;
        match confirmed {
            Ok(Some(true)) => Ok(Some(ChallengeToken(self.create_challenge(user_id).await?))),
            Ok(Some(false) | None) => Ok(None),
            Err(sqlx::Error::Database(e)) if e.code().as_deref() == Some("42P01") => Ok(None),
            Err(e) => Err(db_err(e)),
        }
    }

    async fn load(&self, user_id: &str) -> Result<Option<EnrollmentRow>> {
        let row = sqlx::query(
            "SELECT secret_base32, recovery_code_hashes, confirmed, failure_count, \
             failure_window_start FROM auth.tb_mfa_enrollment WHERE user_id = $1",
        )
        .bind(user_id)
        .fetch_optional(&self.db)
        .await
        .map_err(db_err)?;
        Ok(row.map(|r| EnrollmentRow {
            secret_base32:        r.get("secret_base32"),
            recovery_code_hashes: r.get("recovery_code_hashes"),
            confirmed:            r.get("confirmed"),
            failure_count:        r.get("failure_count"),
            failure_window_start: r.get("failure_window_start"),
        }))
    }

    /// Seconds left in the current lockout, or `None` if not locked out.
    #[allow(clippy::cast_sign_loss)] // Reason: counters are only ever written non-negative
    fn lockout_remaining(row: &EnrollmentRow, now: u64) -> Option<u64> {
        let elapsed = now.saturating_sub(row.failure_window_start as u64);
        (row.failure_count as u32 >= MAX_USER_FAILURES && elapsed < FAILURE_WINDOW_SECS)
            .then(|| FAILURE_WINDOW_SECS - elapsed)
    }

    /// Charge one failed verification, opening a fresh window if the previous
    /// one has elapsed. Done in SQL so concurrent verifies cannot lose a
    /// failure to a read-modify-write race — the whole point of the budget.
    #[allow(clippy::cast_possible_wrap)] // Reason: unix seconds and small counters fit i64/i32
    async fn record_failure(&self, user_id: &str, now: u64) -> Result<()> {
        sqlx::query(
            "UPDATE auth.tb_mfa_enrollment
             SET failure_count = CASE
                     WHEN $2 - failure_window_start >= $3 THEN 1
                     ELSE failure_count + 1 END,
                 failure_window_start = CASE
                     WHEN $2 - failure_window_start >= $3 THEN $2
                     ELSE failure_window_start END
             WHERE user_id = $1",
        )
        .bind(user_id)
        .bind(now as i64)
        .bind(FAILURE_WINDOW_SECS as i64)
        .execute(&self.db)
        .await
        .map_err(db_err)?;
        Ok(())
    }

    async fn clear_failures(&self, user_id: &str) -> Result<()> {
        sqlx::query(
            "UPDATE auth.tb_mfa_enrollment SET failure_count = 0, failure_window_start = 0 \
             WHERE user_id = $1",
        )
        .bind(user_id)
        .execute(&self.db)
        .await
        .map_err(db_err)?;
        Ok(())
    }
}

/// How a redemption's code passed its check.
enum CodePassed {
    /// A `TOTP` code of the current window.
    Totp,
    /// A recovery code, by the stored hash it matched.
    Recovery(String),
}

impl PgMfaStore {
    /// Remove the challenge `hash` names, on the pool: whether it removed it.
    async fn consume(&self, hash: &[u8]) -> Result<bool> {
        sqlx::query("DELETE FROM auth.tb_mfa_challenge WHERE token_hash = $1")
            .bind(hash)
            .execute(&self.db)
            .await
            .map_err(db_err)
            .map(|done| done.rows_affected() > 0)
    }

    /// What a redemption checks before it takes the challenge: the challenge, its expiry,
    /// the user's lockout and enrollment, and the code. A wrong code is charged here.
    ///
    /// Nothing is locked: a reset or a sign-out-everywhere landing after this check is
    /// seen by [`Self::take`], which finds the challenge gone.
    #[allow(clippy::cast_sign_loss)] // Reason: expiry is only ever written from unix_now()
    async fn check_redemption(&self, hash: &[u8], code: &str) -> Result<(String, CodePassed)> {
        let now = unix_now()?;
        let challenge = sqlx::query(
            "SELECT user_id, expires_at, attempts FROM auth.tb_mfa_challenge WHERE token_hash = $1",
        )
        .bind(hash)
        .fetch_optional(&self.db)
        .await
        .map_err(db_err)?
        .ok_or_else(spent)?;
        let user_id: String = challenge.get("user_id");
        let expires_at: i64 = challenge.get("expires_at");

        // A failed DELETE must fail the step it is part of (#984): the challenge it leaves
        // behind would still verify.
        if now >= expires_at as u64 {
            self.consume(hash).await?;
            return Err(AuthError::InvalidToken {
                reason: "challenge token expired".into(),
            });
        }
        let row = self.load(&user_id).await?.ok_or_else(|| AuthError::InvalidToken {
            reason: "user has no MFA enrollment".into(),
        })?;
        if let Some(retry_after_secs) = Self::lockout_remaining(&row, now) {
            self.consume(hash).await?;
            return Err(AuthError::RateLimited { retry_after_secs });
        }
        if !row.confirmed {
            return Err(AuthError::InvalidToken {
                reason: "MFA enrollment not confirmed".into(),
            });
        }
        if verify_totp_code(&row.secret_base32, code)? {
            return Ok((user_id, CodePassed::Totp));
        }
        // Recovery codes (bcrypt, slow — intentional), checked here, outside any lock.
        if let Some(i) = check_recovery_code(code, &row.recovery_code_hashes) {
            return Ok((user_id, CodePassed::Recovery(row.recovery_code_hashes[i].clone())));
        }
        Err(self.charge_wrong_code(&user_id, hash, now).await?)
    }

    /// Charge a wrong code to the per-user budget and burn one challenge attempt,
    /// consuming the challenge once they are exhausted. The error the redemption answers.
    async fn charge_wrong_code(&self, user_id: &str, hash: &[u8], now: u64) -> Result<AuthError> {
        self.record_failure(user_id, now).await?;
        let attempts = sqlx::query(
            "UPDATE auth.tb_mfa_challenge SET attempts = attempts + 1 WHERE token_hash = $1
             RETURNING attempts",
        )
        .bind(hash)
        .fetch_optional(&self.db)
        .await
        .map_err(db_err)?
        .map_or(i32::MAX, |r| r.get::<i32, _>("attempts"));
        #[allow(clippy::cast_possible_wrap)] // Reason: MAX_CHALLENGE_ATTEMPTS is a small constant
        if attempts >= MAX_CHALLENGE_ATTEMPTS as i32 {
            self.consume(hash).await?;
        }
        Ok(AuthError::InvalidToken {
            reason: "invalid TOTP or recovery code".into(),
        })
    }

    /// Take the challenge, and the recovery code that passed, in `tx`.
    ///
    /// The challenge's row stays locked until `tx` ends, so a step deleting the user's
    /// challenges waits for it. A challenge already gone (spent by another redemption, a
    /// reset or a sign-out-everywhere) is refused as unknown. `false` when the recovery
    /// code is no longer in the enrollment (used by another redemption, or replaced by a
    /// re-enrollment): the caller rolls `tx` back, leaving the challenge in place, and
    /// charges it as a wrong code.
    async fn take(
        tx: &mut sqlx::PgConnection,
        hash: &[u8],
        user_id: &str,
        passed: &CodePassed,
    ) -> Result<bool> {
        let taken = sqlx::query("DELETE FROM auth.tb_mfa_challenge WHERE token_hash = $1")
            .bind(hash)
            .execute(&mut *tx)
            .await
            .map_err(db_err)?
            .rows_affected();
        if taken == 0 {
            return Err(spent());
        }
        if let CodePassed::Recovery(code_hash) = passed {
            let used = sqlx::query(
                "UPDATE auth.tb_mfa_enrollment
                 SET recovery_code_hashes = array_remove(recovery_code_hashes, $2)
                 WHERE user_id = $1 AND $2 = ANY(recovery_code_hashes)",
            )
            .bind(user_id)
            .bind(code_hash)
            .execute(&mut *tx)
            .await
            .map_err(db_err)?
            .rows_affected();
            return Ok(used == 1);
        }
        Ok(true)
    }

    /// Roll `tx` back and charge the recovery code [`Self::take`] found gone as a wrong
    /// one. The rollback comes first: the charge updates the challenge `tx` holds.
    async fn refuse_gone_code(
        &self,
        tx: sqlx::Transaction<'_, sqlx::Postgres>,
        hash: &[u8],
        user_id: &str,
    ) -> AuthError {
        if let Err(e) = tx.rollback().await {
            return db_err(e);
        }
        match unix_now() {
            Ok(now) => self.charge_wrong_code(user_id, hash, now).await.unwrap_or_else(|e| e),
            Err(e) => e,
        }
    }
}

/// The refusal of a challenge no longer there.
fn spent() -> AuthError {
    AuthError::InvalidToken {
        reason: "unknown challenge token".into(),
    }
}

// Reason: async_trait required for dyn-compatibility; remove when RTN + Send is stable
#[async_trait]
impl MfaStore for PgMfaStore {
    #[allow(clippy::cast_possible_wrap)] // Reason: expiry is only ever written from unix_now()
    async fn sweep_expired(&self) -> Result<u64> {
        let now = unix_now()? as i64;
        let removed = sqlx::query("DELETE FROM auth.tb_mfa_challenge WHERE expires_at <= $1")
            .bind(now)
            .execute(&self.db)
            .await
            .map_err(db_err)?
            .rows_affected();
        Ok(removed)
    }

    async fn begin_enrollment(
        &self,
        user_id: &str,
        issuer: &str,
        account_name: &str,
        current_code: Option<&str>,
    ) -> Result<EnrollmentResponse> {
        let now = unix_now()?;
        if let Some(row) = self.load(user_id).await?.filter(|row| row.confirmed) {
            if let Some(retry_after_secs) = Self::lockout_remaining(&row, now) {
                return Err(AuthError::RateLimited { retry_after_secs });
            }
            let proven = match current_code {
                Some(code) => {
                    verify_totp_code(&row.secret_base32, code)?
                        || check_recovery_code(code, &row.recovery_code_hashes).is_some()
                },
                None => false,
            };
            if !proven {
                if current_code.is_some() {
                    self.record_failure(user_id, now).await?;
                }
                return Err(AuthError::InvalidToken {
                    reason: "replacing a confirmed MFA enrollment needs a current code".into(),
                });
            }
        }

        let secret = totp_rs::Secret::generate_secret();
        let secret_base32 = secret.to_encoded().to_string();
        let totp = build_totp(&secret_base32, Some(issuer), account_name)?;
        let otpauth_uri = totp.get_url();

        let mut recovery_codes_plain = Vec::with_capacity(RECOVERY_CODE_COUNT);
        let mut recovery_code_hashes = Vec::with_capacity(RECOVERY_CODE_COUNT);
        for _ in 0..RECOVERY_CODE_COUNT {
            let code = generate_recovery_code();
            let hash = bcrypt::hash(&code, BCRYPT_COST).map_err(|e| AuthError::Internal {
                message: format!("bcrypt error: {e}"),
            })?;
            recovery_codes_plain.push(code);
            recovery_code_hashes.push(hash);
        }

        // Re-enrolling replaces the previous enrollment and resets the failure budget: a
        // confirmed one only after a current code of it was proven above.
        sqlx::query(
            "INSERT INTO auth.tb_mfa_enrollment
                 (user_id, secret_base32, recovery_code_hashes, confirmed,
                  failure_count, failure_window_start)
             VALUES ($1, $2, $3, false, 0, 0)
             ON CONFLICT (user_id) DO UPDATE SET
                 secret_base32 = EXCLUDED.secret_base32,
                 recovery_code_hashes = EXCLUDED.recovery_code_hashes,
                 confirmed = false,
                 failure_count = 0,
                 failure_window_start = 0",
        )
        .bind(user_id)
        .bind(&secret_base32)
        .bind(&recovery_code_hashes)
        .execute(&self.db)
        .await
        .map_err(db_err)?;

        Ok(EnrollmentResponse {
            secret_base32,
            otpauth_uri,
            recovery_codes: recovery_codes_plain,
        })
    }

    async fn confirm_enrollment(&self, user_id: &str, totp_code: &str) -> Result<()> {
        let row = self.load(user_id).await?.ok_or_else(|| AuthError::InvalidToken {
            reason: "no pending MFA enrollment for user".into(),
        })?;
        if !verify_totp_code(&row.secret_base32, totp_code)? {
            return Err(AuthError::InvalidToken {
                reason: "invalid TOTP code".into(),
            });
        }
        sqlx::query("UPDATE auth.tb_mfa_enrollment SET confirmed = true WHERE user_id = $1")
            .bind(user_id)
            .execute(&self.db)
            .await
            .map_err(db_err)?;
        Ok(())
    }

    #[allow(clippy::cast_possible_wrap)] // Reason: unix seconds fit i64
    async fn create_challenge(&self, user_id: &str) -> Result<String> {
        let now = unix_now()?;
        let row = self.load(user_id).await?.ok_or_else(|| AuthError::InvalidToken {
            reason: "user has no MFA enrollment".into(),
        })?;
        if let Some(retry_after_secs) = Self::lockout_remaining(&row, now) {
            return Err(AuthError::RateLimited { retry_after_secs });
        }
        let token = generate_challenge_token();
        sqlx::query(
            "INSERT INTO auth.tb_mfa_challenge (token_hash, user_id, expires_at, attempts)
             VALUES ($1, $2, $3, 0)",
        )
        .bind(challenge_hash(&token))
        .bind(user_id)
        .bind((now + CHALLENGE_TTL_SECS) as i64)
        .execute(&self.db)
        .await
        .map_err(db_err)?;
        Ok(token)
    }

    async fn verify_challenge(&self, challenge_token: &str, code: &str) -> Result<String> {
        let hash = challenge_hash(challenge_token);
        let (user_id, passed) = self.check_redemption(&hash, code).await?;
        let mut tx = self.db.begin().await.map_err(db_err)?;
        if !Self::take(&mut tx, &hash, &user_id, &passed).await? {
            return Err(self.refuse_gone_code(tx, &hash, &user_id).await);
        }
        tx.commit().await.map_err(db_err)?;
        self.clear_failures(&user_id).await?;
        Ok(user_id)
    }

    async fn redeem_challenge(
        &self,
        challenge_token: &str,
        code: &str,
        sessions: &dyn SessionStore,
        expires_at: u64,
    ) -> Result<(String, TokenPair)> {
        let hash = challenge_hash(challenge_token);
        let (user_id, passed) = self.check_redemption(&hash, code).await?;
        // The challenge is taken and the session written in one transaction: a password
        // reset or a sign-out-everywhere deletes the user's challenges before it ends their
        // sessions, so it waits here for the session to commit, then ends it; one that
        // came first left no challenge to take.
        let mut tx = self.db.begin().await.map_err(db_err)?;
        if !Self::take(&mut tx, &hash, &user_id, &passed).await? {
            return Err(self.refuse_gone_code(tx, &hash, &user_id).await);
        }
        let tokens = sessions
            .create_session_after_second_factor_on(
                &mut tx,
                SecondFactorPassed {
                    user_id: user_id.clone(),
                },
                expires_at,
            )
            .await?;
        tx.commit().await.map_err(db_err)?;
        self.clear_failures(&user_id).await?;
        Ok((user_id, tokens))
    }

    async fn unenroll(&self, user_id: &str, code: &str) -> Result<()> {
        let now = unix_now()?;
        let row = self.load(user_id).await?.ok_or_else(|| AuthError::InvalidToken {
            reason: "user has no MFA enrollment".into(),
        })?;
        // unenroll accepts the same secrets as verify_challenge, so it is the
        // same brute-force surface and shares the same budget.
        if let Some(retry_after_secs) = Self::lockout_remaining(&row, now) {
            return Err(AuthError::RateLimited { retry_after_secs });
        }
        if !row.confirmed {
            return Err(AuthError::InvalidToken {
                reason: "MFA enrollment not confirmed".into(),
            });
        }

        let totp_ok = verify_totp_code(&row.secret_base32, code)?;
        let recovery_ok =
            !totp_ok && check_recovery_code(code, &row.recovery_code_hashes).is_some();
        if !totp_ok && !recovery_ok {
            self.record_failure(user_id, now).await?;
            return Err(AuthError::InvalidToken {
                reason: "re-authentication failed — invalid TOTP or recovery code".into(),
            });
        }

        sqlx::query("DELETE FROM auth.tb_mfa_enrollment WHERE user_id = $1")
            .bind(user_id)
            .execute(&self.db)
            .await
            .map_err(db_err)?;
        sqlx::query("DELETE FROM auth.tb_mfa_challenge WHERE user_id = $1")
            .bind(user_id)
            .execute(&self.db)
            .await
            .map_err(db_err)?;
        Ok(())
    }

    async fn is_enrolled(&self, user_id: &str) -> bool {
        // A database error reads as "not enrolled", so this must never decide whether a
        // sign-in owes the second factor: `challenge_if_enrolled` decides that, and refuses
        // on an error.
        (self.load(user_id).await).is_ok_and(|row| row.is_some_and(|r| r.confirmed))
    }
}
