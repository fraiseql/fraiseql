//! Password-reset flow for local email + password accounts (#367).
//!
//! Extends [`LocalPasswordAuthenticator`](super::LocalPasswordAuthenticator) with a
//! single-use, TTL-bounded, non-enumerable password reset on top of #412's Argon2
//! credentials and #411's identity store. Reset tokens live in a new
//! `auth.tb_password_reset_token` table mirroring the #411/#412 RLS posture.
//!
//! This ships the reset **primitive** as a library service — no HTTP routes and no
//! concrete SMTP sender — matching #412's service-only precedent. Email delivery is
//! abstracted behind the [`ResetEmailSender`] trait; the server wires a concrete impl.
//!
//! # Token security model
//!
//! - **Selector + verifier** ([`super::opaque_token`]). The token is `b64url(16B selector) "."
//!   b64url(32B verifier)`. The store keeps the `selector` (non-secret, indexed) and `verifier_hash
//!   = sha256(verifier)`. Redemption fetches the row `WHERE selector = $1` — no secret in the
//!   `WHERE`, so the lookup is not an existence oracle — then compares the SHA-256 of the presented
//!   verifier against the stored hash in **constant time** ([`ConstantTimeOps::compare`]).
//! - **Single-use.** A `used_at` column is stamped atomically on redemption (`UPDATE … WHERE
//!   used_at IS NULL AND expires_at > now()`); a concurrent second redemption sees zero affected
//!   rows and is rejected. On success the user's *other* outstanding tokens are invalidated too.
//! - **Short TTL.** Tokens expire one hour after issuance ([`RESET_TOKEN_TTL_SECS`]).
//! - **Non-enumerable start.**
//!   [`start_password_reset`](super::LocalPasswordAuthenticator::start_password_reset) always
//!   returns `Ok(())`. The email → credential lookup runs on every path, and the email is
//!   dispatched in a spawned task, so a "no such account" path returns indistinguishably from one
//!   that issued a token. A token is issued only for an email that has a local credential; unknown
//!   / OAuth-only emails are a silent no-op.
//! - **Audit asymmetry.** The caller sees one generic [`AuthError::InvalidToken`] for any
//!   bad/expired/used token; the audit log records the precise reason (`unknown_selector` /
//!   `bad_verifier` / `expired` / `used` / `race`).
//!
//! ## Deferred (named, not unconsidered)
//!
//! - **HTTP endpoints** and a concrete [`ResetEmailSender`] (lettre / bridging the #349 observer
//!   SMTP path) — deferred to the step that wires #412's login/signup routes.
//! - **Rate limiting** on `start` (token-issuance flooding) — the same follow-up as #412's login
//!   rate limiting.
//! - **Residual start timing.** The token `INSERT` runs only on the account-exists path; that
//!   sub-millisecond delta is dwarfed by the spawned email dispatch (equal on both paths) and is an
//!   accepted trade-off, consistent with standard reset designs.

use std::sync::Arc;

use async_trait::async_trait;
use fraiseql_time::{Timestamp, jiff::SignedDuration};
use sqlx::Row;

use super::{
    LOCAL_PROVIDER, LocalPasswordAuthenticator, db_error, opaque_token::OpaqueToken,
    validate_password,
};
use crate::{
    account_linking::normalize_email,
    audit::logger::{AuditEventType, SecretType, get_audit_logger},
    constant_time::ConstantTimeOps,
    error::{AuthError, Result},
    session::SessionStore,
};

/// Reset-token lifetime in seconds (1 hour, per #367).
pub const RESET_TOKEN_TTL_SECS: i64 = 3600;

/// Flow label carried into [`OpaqueToken::parse`]'s diagnostic reasons.
const TOKEN_KIND: &str = "reset";

/// Idempotent DDL for the password-reset token store.
///
/// Exposed so a migration runner can apply it explicitly;
/// [`LocalPasswordAuthenticator::init`](super::LocalPasswordAuthenticator::init) runs it
/// after the #411 identity DDL (the table FK-references `auth.tb_user`). Mirrors the
/// #411/#412 tables: Trinity `pk_`/`id` columns, deny-by-default RLS (`ENABLE`, not
/// `FORCE`, so the owning store bypasses while any other role reads zero rows without the
/// `fraiseql.tenant_id` GUC), and `REVOKE ALL … FROM PUBLIC`.
pub const PASSWORD_RESET_SCHEMA_SQL: &str = concat!(
    claim_auth_schema!(),
    r"

CREATE TABLE IF NOT EXISTS auth.tb_password_reset_token (
    pk_password_reset_token BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    id            UUID NOT NULL DEFAULT gen_random_uuid(),
    fk_user       BIGINT NOT NULL REFERENCES auth.tb_user (pk_user) ON DELETE CASCADE,
    user_id       TEXT NOT NULL,
    selector      TEXT NOT NULL,
    verifier_hash BYTEA NOT NULL,
    expires_at    TIMESTAMPTZ NOT NULL,
    used_at       TIMESTAMPTZ,
    tenant_id     UUID,
    created_at    TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE (selector)
);
-- Each statement is guarded by the catalog: a boot over a current schema takes no
-- table lock, where `IF NOT EXISTS` alone still would.
DO $reset_shape$
BEGIN
    IF to_regclass('auth.idx_password_reset_token_fk_user') IS NULL THEN
        CREATE INDEX idx_password_reset_token_fk_user ON auth.tb_password_reset_token (fk_user);
    END IF;
END
$reset_shape$;

-- RLS deny-by-default (mirrors auth.tb_user / auth.tb_auth_identity / tb_password_credential).

-- `ENABLE ROW LEVEL SECURITY`, `DROP POLICY` and `CREATE POLICY` each take an ACCESS
-- EXCLUSIVE lock even when they change nothing, so each is guarded by the catalog: RLS by
-- `relrowsecurity`, each policy by its whole definition in `pg_policies`, and a policy
-- whose definition differs is replaced. `tenant_read` is the read policy's expression as
-- PostgreSQL 18 (the supported floor) stores it; should it differ from what the CREATE
-- below stores, every boot replaces the policy under its lock and the boot-lock test fails.
DO $password_reset_token_rls$
DECLARE
    tenant_read CONSTANT text :=
        $q$(tenant_id = (NULLIF(current_setting('fraiseql.tenant_id'::text, true), ''::text))::uuid)$q$;
BEGIN
    IF NOT (SELECT relrowsecurity FROM pg_class WHERE oid = 'auth.tb_password_reset_token'::regclass) THEN
        ALTER TABLE auth.tb_password_reset_token ENABLE ROW LEVEL SECURITY;
    END IF;
    IF NOT EXISTS (
        SELECT 1 FROM pg_policies
        WHERE schemaname = 'auth' AND tablename = 'tb_password_reset_token' AND policyname = 'p_password_reset_token_tenant_read'
          AND permissive = 'PERMISSIVE' AND roles = '{public}'::name[] AND cmd = 'SELECT'
          AND qual = tenant_read AND with_check IS NULL
    ) THEN
        DROP POLICY IF EXISTS p_password_reset_token_tenant_read ON auth.tb_password_reset_token;
        CREATE POLICY p_password_reset_token_tenant_read ON auth.tb_password_reset_token
            FOR SELECT USING (tenant_id = NULLIF(current_setting('fraiseql.tenant_id', true), '')::uuid);
    END IF;
    IF NOT EXISTS (
        SELECT 1 FROM pg_policies
        WHERE schemaname = 'auth' AND tablename = 'tb_password_reset_token' AND policyname = 'p_password_reset_token_insert'
          AND permissive = 'PERMISSIVE' AND roles = '{public}'::name[] AND cmd = 'INSERT'
          AND qual IS NULL AND with_check = 'true'
    ) THEN
        DROP POLICY IF EXISTS p_password_reset_token_insert ON auth.tb_password_reset_token;
        CREATE POLICY p_password_reset_token_insert ON auth.tb_password_reset_token
            FOR INSERT WITH CHECK (true);
    END IF;
END
$password_reset_token_rls$;

-- Least-privilege baseline: never world-readable. RLS is defence-in-depth on top.
REVOKE ALL ON auth.tb_password_reset_token FROM PUBLIC;
"
);

/// Delivers a password-reset link to a user's email address.
///
/// Defined in `fraiseql-auth` so the reset flow stays transport-agnostic and fully
/// unit-testable; the server provides a concrete implementation (e.g. `lettre`, or
/// bridging the #349 observer SMTP path). The `token` is the full opaque reset token to
/// embed in the link — it is never persisted (only its selector and verifier hash are).
// async_trait: dyn-dispatch required (Arc<dyn ResetEmailSender>); remove when RTN + Send
// is stable (RFC 3425)
#[async_trait]
pub trait ResetEmailSender: Send + Sync {
    /// Send the reset link carrying `token` to `to`.
    ///
    /// # Errors
    ///
    /// Returns an [`AuthError`] if delivery fails. The reset flow dispatches this in a
    /// spawned task and only logs failures, so an error never leaks account existence to
    /// the requester.
    async fn send_reset_link(&self, to: &str, token: &str) -> Result<()>;
}

/// The generic error returned to the caller for any unredeemable token. The precise
/// reason is recorded in the audit log, never disclosed to the caller.
fn invalid_reset_token() -> AuthError {
    AuthError::InvalidToken {
        reason: "invalid, expired, or already-used password reset token".to_string(),
    }
}

impl LocalPasswordAuthenticator {
    /// Attach the [`ResetEmailSender`] used to deliver reset links.
    ///
    /// Without it, [`start_password_reset`](Self::start_password_reset) still issues and
    /// persists a token but logs a warning instead of delivering it.
    #[must_use]
    pub fn with_email_sender(mut self, sender: Arc<dyn ResetEmailSender>) -> Self {
        self.email_sender = Some(sender);
        self
    }

    /// Attach the session store whose sessions a reset ends, in its own transaction.
    ///
    /// Without it, [`confirm_password_reset`](Self::confirm_password_reset) refuses every
    /// reset: it could not end the sessions the old password opened.
    #[must_use]
    pub fn with_session_store(mut self, store: Arc<dyn SessionStore>) -> Self {
        self.session_store = Some(store);
        self
    }

    /// Deny the user's access tokens on every later reset, before it commits.
    ///
    /// Set where the routes are mounted rather than at construction: the server installs
    /// some revocation stores after the authenticator is built. Only the first call takes
    /// effect. Without it, [`confirm_password_reset`](Self::confirm_password_reset) refuses
    /// every reset.
    pub fn set_access_denial(&self, denial: Arc<dyn crate::DenyAccessTokens>) {
        let _ = self.access_denial.set(denial);
    }

    /// Begin a password reset for `email`. Always returns `Ok(())` (non-enumerable).
    ///
    /// Resolves the local credential for `email`; if one exists, issues a single-use,
    /// one-hour token, persists its selector + verifier hash, and dispatches the reset
    /// link via the configured [`ResetEmailSender`] in a spawned task. An unknown or
    /// OAuth-only email is a silent no-op. The return value and timing do not reveal
    /// whether an account exists.
    ///
    /// # Errors
    ///
    /// Returns [`AuthError::DatabaseError`] only if the credential lookup or the token
    /// insert fails — i.e. infrastructure errors, never "account does not exist".
    pub async fn start_password_reset(&self, email: &str) -> Result<()> {
        let normalized = normalize_email(email);
        let logger = get_audit_logger();

        // The lookup runs on every path so a missing account cannot be timed apart. Reset is
        // a platform path, like the sign-in it restores (#1088).
        let row = sqlx::query(
            "SELECT c.fk_user, c.user_id \
             FROM auth.tb_password_credential c \
             JOIN auth.tb_auth_identity i ON i.fk_user = c.fk_user \
             WHERE i.provider = $1 AND i.provider_id = $2 AND i.tenant_id IS NULL",
        )
        .bind(LOCAL_PROVIDER)
        .bind(&normalized)
        .fetch_optional(&self.db)
        .await
        .map_err(|e| db_error("lookup credential for reset", &e))?;

        let Some(row) = row else {
            // No local credential — silent no-op. Audited, not surfaced.
            logger.log_failure(
                AuditEventType::AuthFailure,
                SecretType::SessionToken,
                None,
                "password_reset_start",
                "no_local_credential",
            );
            return Ok(());
        };

        let fk_user: i64 = row.get("fk_user");
        let user_id: String = row.get("user_id");

        let token = OpaqueToken::generate();
        let expires_at = Timestamp::now() + SignedDuration::from_secs(RESET_TOKEN_TTL_SECS);

        sqlx::query(
            "INSERT INTO auth.tb_password_reset_token \
             (fk_user, user_id, selector, verifier_hash, expires_at) \
             VALUES ($1, $2, $3, $4, $5)",
        )
        .bind(fk_user)
        .bind(&user_id)
        .bind(token.selector_b64())
        .bind(token.verifier_hash())
        .bind(expires_at)
        .execute(&self.db)
        .await
        .map_err(|e| db_error("insert reset token", &e))?;

        // Dispatch in a spawned task: the email I/O latency never leaks existence, and a
        // delivery failure is logged rather than surfaced to the requester.
        if let Some(sender) = self.email_sender.clone() {
            let to = normalized;
            let token_str = token.to_token_string();
            tokio::spawn(async move {
                if let Err(e) = sender.send_reset_link(&to, &token_str).await {
                    tracing::warn!("password_reset_start: reset email dispatch failed: {e}");
                }
            });
        } else {
            tracing::warn!(
                "password_reset_start: token issued but no ResetEmailSender is configured; \
                 the reset link was not delivered"
            );
        }

        logger.log_success(
            AuditEventType::AuthSuccess,
            SecretType::SessionToken,
            Some(user_id),
            "password_reset_start",
        );
        Ok(())
    }

    /// Redeem a reset `token` and set `new_password`.
    ///
    /// Validates the new password's length policy, looks the token up by selector,
    /// verifies the verifier in constant time, and rejects it if expired or already used.
    /// In one transaction it marks the token used, sets the new Argon2id hash, invalidates
    /// the user's other outstanding tokens and ends the user's sessions and pending
    /// second-factor challenges, then records the user's sign-out-everywhere and commits.
    /// Any failure leaves all of it undone and the token unspent.
    ///
    /// # Errors
    ///
    /// - [`AuthError::InvalidRegistration`] if `new_password` violates the length policy.
    /// - [`AuthError::InvalidToken`] for any unredeemable token (unknown / malformed / expired /
    ///   used / wrong verifier) — one generic error; the audit log records the precise reason.
    /// - [`AuthError::DatabaseError`] / [`AuthError::Internal`] on a storage failure, when the
    ///   sessions or the sign-out-everywhere cannot be recorded, or when no session store or
    ///   sign-out-everywhere is wired.
    pub async fn confirm_password_reset(&self, token: &str, new_password: &str) -> Result<()> {
        // Without both, a reset could not end what the old password signed: refused before
        // anything is read or spent.
        let (Some(sessions), Some(denial)) =
            (self.session_store.as_ref(), self.access_denial.get())
        else {
            return Err(AuthError::Internal {
                message: "a password reset needs a session store and a sign-out-everywhere, \
                          to end the sessions and access tokens of the old password"
                    .to_string(),
            });
        };
        validate_password(new_password)?;
        let logger = get_audit_logger();

        let Ok(parsed) = OpaqueToken::parse(TOKEN_KIND, token) else {
            logger.log_failure(
                AuditEventType::AuthFailure,
                SecretType::SessionToken,
                None,
                "password_reset_confirm",
                "malformed_token",
            );
            return Err(invalid_reset_token());
        };

        let row = sqlx::query(
            "SELECT pk_password_reset_token AS pk, fk_user, user_id, verifier_hash, \
                    expires_at, used_at \
             FROM auth.tb_password_reset_token WHERE selector = $1",
        )
        .bind(&parsed.selector)
        .fetch_optional(&self.db)
        .await
        .map_err(|e| db_error("lookup reset token", &e))?;

        let Some(row) = row else {
            logger.log_failure(
                AuditEventType::AuthFailure,
                SecretType::SessionToken,
                None,
                "password_reset_confirm",
                "unknown_selector",
            );
            return Err(invalid_reset_token());
        };

        let pk: i64 = row.get("pk");
        let fk_user: i64 = row.get("fk_user");
        let user_id: String = row.get("user_id");
        let stored_hash: Vec<u8> = row.get("verifier_hash");
        let expires_at: Timestamp = row.get("expires_at");
        let used_at: Option<Timestamp> = row.get("used_at");

        // Constant-time verifier comparison. The selector is high-entropy and known to the
        // holder, so an early return on a missing row leaks nothing; the secret check is
        // the verifier hash, which is always compared in constant time when a row exists.
        if !ConstantTimeOps::compare(&stored_hash, &parsed.verifier_hash) {
            logger.log_failure(
                AuditEventType::AuthFailure,
                SecretType::SessionToken,
                Some(user_id),
                "password_reset_confirm",
                "bad_verifier",
            );
            return Err(invalid_reset_token());
        }

        if used_at.is_some() {
            logger.log_failure(
                AuditEventType::AuthFailure,
                SecretType::SessionToken,
                Some(user_id),
                "password_reset_confirm",
                "used",
            );
            return Err(invalid_reset_token());
        }
        if expires_at <= Timestamp::now() {
            logger.log_failure(
                AuditEventType::AuthFailure,
                SecretType::SessionToken,
                Some(user_id),
                "password_reset_confirm",
                "expired",
            );
            return Err(invalid_reset_token());
        }

        let new_hash = self.hash_password(new_password)?;

        let mut tx = self.db.begin().await.map_err(|e| db_error("begin reset transaction", &e))?;

        // Atomic single-use guard: mark THIS token used only if still unused and unexpired.
        // A concurrent redemption that already consumed it affects zero rows -> abort.
        let consumed = sqlx::query(
            "UPDATE auth.tb_password_reset_token SET used_at = now() \
             WHERE pk_password_reset_token = $1 AND used_at IS NULL AND expires_at > now()",
        )
        .bind(pk)
        .execute(&mut *tx)
        .await
        .map_err(|e| db_error("consume reset token", &e))?;

        if consumed.rows_affected() == 0 {
            tx.rollback().await.map_err(|e| db_error("rollback reset transaction", &e))?;
            logger.log_failure(
                AuditEventType::AuthFailure,
                SecretType::SessionToken,
                Some(user_id),
                "password_reset_confirm",
                "race",
            );
            return Err(invalid_reset_token());
        }

        let updated = sqlx::query(
            "UPDATE auth.tb_password_credential SET password_hash = $1, updated_at = now() \
             WHERE fk_user = $2",
        )
        .bind(&new_hash)
        .bind(fk_user)
        .execute(&mut *tx)
        .await
        .map_err(|e| db_error("update credential on reset", &e))?;

        if updated.rows_affected() == 0 {
            tx.rollback().await.map_err(|e| db_error("rollback reset transaction", &e))?;
            return Err(AuthError::Internal {
                message: "reset token resolved to a user with no local credential".to_string(),
            });
        }

        // Invalidate the user's other outstanding tokens (the consumed one is already
        // used_at IS NOT NULL, so this excludes it).
        sqlx::query(
            "UPDATE auth.tb_password_reset_token SET used_at = now() \
             WHERE fk_user = $1 AND used_at IS NULL",
        )
        .bind(fk_user)
        .execute(&mut *tx)
        .await
        .map_err(|e| db_error("invalidate sibling reset tokens", &e))?;

        // The old password's sessions, and the sign-ins still owed a second factor, end in
        // this transaction: with the new password, or not at all.
        sessions.end_user_sessions_on(&mut tx, &user_id).await?;

        // The sign-out-everywhere is recorded after the credential update above, which waited
        // for every sign-in holding the old credential to commit its session: each access
        // token those sign-ins handed out was issued by now, so it falls under the
        // sign-out-everywhere. Recorded before the commit, so a failure changes nothing; a
        // commit that fails after it only signs the user out.
        denial.deny_all_for_user(&user_id).await.map_err(|e| AuthError::Internal {
            message: format!("the sign-out-everywhere of a password reset was not recorded: {e}"),
        })?;

        tx.commit().await.map_err(|e| db_error("commit reset transaction", &e))?;

        logger.log_success(
            AuditEventType::AuthSuccess,
            SecretType::SessionToken,
            Some(user_id),
            "password_reset_confirm",
        );
        Ok(())
    }
}
