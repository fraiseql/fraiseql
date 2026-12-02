//! Live-PostgreSQL tests for SCIM provisioning storage and, above all, deactivation (#946).
//!
//! The issue's own framing: SAML stops an offboarded employee signing in *through the IdP*,
//! and every other credential on the same account keeps working. So the test that carries
//! this feature is not "does POST /Users create a row" — it is **`active = false` blocks a
//! real credential path**, exercised here through the local-password login the SCIM surface
//! knows nothing about.
//!
//! Self-skips when no `DATABASE_URL` is set (no `#[ignore]`), inert in the database-free
//! `test` leg and live in the Dagger `integration: saml` suite.
//!
//! **Execution engine:** `PostgreSQL` · **Infrastructure:** `DATABASE_URL` ·
//! **Parallelism:** truncates the shared `auth` tables on setup → run `--test-threads=1`.
#![allow(clippy::unwrap_used, clippy::print_stderr)] // Reason: test code — panics/skips are fine
#![allow(clippy::doc_markdown)] // Reason: technical terms (IdP, SCIM, NameID) throughout

mod common;

mod rls_reader;
mod rls_writes;

use std::sync::Arc;

use common::minting_store;
use fraiseql_auth::{
    AccountStore, AuthError, LocalPasswordAuthenticator, PostgresAccountStore,
    PostgresSessionStore, SessionStore,
    scim::{PgScimStore, PgScimTokenStore, ScimStore as _, ScimUserWrite},
};
use fraiseql_test_support::{boot_locks::fresh_database, try_database_url};
use sqlx::{PgPool, postgres::PgPoolOptions};
use uuid::Uuid;

/// A policy-satisfying password.
const PASSWORD: &str = "correct horse battery staple";
/// Fast Argon2 cost — correctness is parameter-independent.
const FAST_M_COST: u32 = 8;

struct Rig {
    scim:      PgScimStore,
    tokens:    PgScimTokenStore,
    sessions:  PostgresSessionStore,
    passwords: LocalPasswordAuthenticator,
    accounts:  Arc<dyn AccountStore>,
    pool:      PgPool,
}

async fn fresh() -> Option<Rig> {
    Some(fresh_at(&try_database_url()?).await)
}

/// [`fresh`], on the database `url` names.
async fn fresh_at(url: &str) -> Rig {
    let pool = PgPoolOptions::new().max_connections(6).connect(url).await.unwrap();

    let accounts: Arc<dyn AccountStore> = Arc::new(PostgresAccountStore::new(pool.clone()));
    PostgresAccountStore::new(pool.clone()).init().await.unwrap();
    let scim = PgScimStore::new(pool.clone(), None);
    scim.init().await.unwrap();
    let sessions = minting_store(pool.clone());
    sessions.init().await.unwrap();
    let passwords =
        LocalPasswordAuthenticator::with_params(pool.clone(), accounts.clone(), FAST_M_COST, 1, 1)
            .unwrap();
    passwords.init().await.unwrap();

    sqlx::query(
        "TRUNCATE auth.tb_scim_group_member, auth.tb_scim_group, auth.tb_scim_token, \
         auth.tb_password_credential, auth.tb_auth_identity, auth.tb_user \
         RESTART IDENTITY CASCADE",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query("DELETE FROM auth.sessions").execute(&pool).await.ok();

    Rig {
        scim,
        tokens: PgScimTokenStore::new(pool.clone()),
        sessions,
        passwords,
        accounts,
        pool,
    }
}

/// Whether the session behind `refresh_token` is live: its row exists and is not revoked.
async fn session_is_live(pool: &PgPool, refresh_token: &str) -> bool {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM auth.sessions \
         WHERE refresh_token_hash = $1 AND revoked_at IS NULL)",
    )
    .bind(fraiseql_auth::session::hash_token(refresh_token))
    .fetch_one(pool)
    .await
    .expect("read auth.sessions")
}

macro_rules! skip_if_no_db {
    () => {
        match fresh().await {
            Some(rig) => rig,
            None => {
                eprintln!("skipping #946 SCIM provisioning test: DATABASE_URL not set");
                return;
            },
        }
    };
}

fn write(user_name: &str, active: bool) -> ScimUserWrite {
    ScimUserWrite {
        user_name: user_name.to_string(),
        external_id: Some(format!("ext-{user_name}")),
        email: Some(format!("{user_name}@example.com")),
        given_name: Some("Ada".to_string()),
        family_name: Some("Lovelace".to_string()),
        display_name: Some("Ada Lovelace".to_string()),
        active,
    }
}

// ─── The offboarding property ────────────────────────────────────────────────

/// **The test this feature exists for.** An offboarded employee's *non-SAML* credential must
/// stop working — here a local password, which the SCIM surface never touches.
#[tokio::test]
async fn deactivation_blocks_a_credential_scim_knows_nothing_about() {
    let rig = skip_if_no_db!();

    // Someone signs up with a password, entirely outside SCIM.
    let user_id = rig.passwords.signup("ada@example.com", PASSWORD).await.unwrap();
    let logged_in = rig.passwords.login("ada@example.com", PASSWORD).await.unwrap();
    assert_eq!(logged_in.user_id(), user_id, "the password path resolves the same account");
    rig.sessions
        .create_session(&user_id, unix_in(3600))
        .await
        .expect("an active account may start a session");

    // The IdP offboards them. SCIM addresses the SAME row the password resolved to.
    let deactivated = rig.scim.set_user_active(&user_id, false).await.unwrap();
    assert!(!deactivated.active);

    // The password is still correct — and no longer buys a session.
    let still_correct = rig.passwords.login("ada@example.com", PASSWORD).await;
    assert!(still_correct.is_ok(), "the credential itself is unchanged");
    let refused = rig.sessions.create_session(&user_id, unix_in(3600)).await;
    assert!(
        matches!(refused, Err(AuthError::AccountDeactivated)),
        "a deactivated account must not be able to start a new session: {refused:?}"
    );

    // Reactivation restores it, so this is a switch and not a one-way door.
    rig.scim.set_user_active(&user_id, true).await.unwrap();
    rig.sessions
        .create_session(&user_id, unix_in(3600))
        .await
        .expect("reactivation must restore sign-in");
}

/// Deactivation must also end sessions that already exist, or offboarding at 09:00 lasts
/// until a refresh token happens to expire.
#[tokio::test]
async fn revoking_sessions_ends_access_already_granted() {
    let rig = skip_if_no_db!();
    let user = rig.scim.create_user(&write("bob", true)).await.unwrap();

    let tokens = rig.sessions.create_session(&user.id, unix_in(3600)).await.unwrap();
    assert!(
        session_is_live(&rig.pool, &tokens.refresh_token).await,
        "the session starts usable"
    );

    rig.scim.set_user_active(&user.id, false).await.unwrap();
    rig.sessions.revoke_all_sessions(&user.id).await.unwrap();

    assert!(
        !session_is_live(&rig.pool, &tokens.refresh_token).await,
        "an existing session must not survive deactivation"
    );
}

/// A user with no `auth.tb_user` row — an anonymous or JWT-only principal — is a different
/// identity space and must not be caught by the provisioning check.
#[tokio::test]
async fn an_unprovisioned_principal_is_unaffected() {
    let rig = skip_if_no_db!();
    rig.sessions
        .create_session("anon-principal-with-no-account-row", unix_in(3600))
        .await
        .expect("a principal that was never provisioned must still be able to hold a session");
}

// ─── Storage ─────────────────────────────────────────────────────────────────

#[tokio::test]
async fn users_round_trip_and_meet_the_accounts_other_paths_resolve() {
    let rig = skip_if_no_db!();
    let created = rig.scim.create_user(&write("carol", true)).await.unwrap();

    assert_eq!(created.user_name, "carol");
    assert_eq!(created.email.as_deref(), Some("carol@example.com"));
    assert!(created.active, "a created user is active unless told otherwise");
    assert_eq!(created.version, 1, "the version starts at 1 for ETag purposes");

    let fetched = rig.scim.get_user(&created.id).await.unwrap().unwrap();
    assert_eq!(fetched, created);

    // The SCIM id IS the account-store user_id: a later social sign-in with the same
    // verified email lands on this very account rather than creating a second one.
    let linked = rig
        .accounts
        .link_or_create_user(None, Some("carol@example.com"), true, "google", "g-carol")
        .await
        .unwrap();
    assert_eq!(linked.user_id, created.id, "SCIM provisions the account other paths reach");

    // Replace bumps the version, which is what If-Match compares.
    let replaced = rig.scim.replace_user(&created.id, &write("carol-renamed", true)).await.unwrap();
    assert_eq!(replaced.id, created.id);
    assert_eq!(replaced.user_name, "carol-renamed");
    assert!(replaced.version > created.version, "a write must bump the version");

    rig.scim.delete_user(&created.id).await.unwrap();
    assert!(rig.scim.get_user(&created.id).await.unwrap().is_none());
    assert!(matches!(rig.scim.delete_user(&created.id).await, Err(AuthError::TokenNotFound)));
}

/// A `write` whose email is `email`, as the IdP spells it.
fn write_with_email(user_name: &str, email: &str) -> ScimUserWrite {
    ScimUserWrite {
        email: Some(email.to_string()),
        ..write(user_name, true)
    }
}

/// An IdP that spells an address with capitals provisions the account a sign-in with that
/// address reaches: SCIM stores the email as account linking reads it.
#[tokio::test]
async fn a_mixed_case_email_provisions_the_account_a_sign_in_reaches() {
    let rig = skip_if_no_db!();
    let created = rig
        .scim
        .create_user(&write_with_email("erin", " Erin.Doe@Example.COM "))
        .await
        .unwrap();
    let linked = rig
        .accounts
        .link_or_create_user(None, Some("Erin.Doe@Example.COM"), true, "google", "g-erin")
        .await
        .unwrap();
    assert_eq!(linked.user_id, created.id, "the sign-in must reach the provisioned account");
    assert!(!linked.is_new, "no second account");
    assert_eq!(created.email.as_deref(), Some("erin.doe@example.com"));
}

/// A replace stores the email the same way as a create.
#[tokio::test]
async fn a_replace_stores_the_email_as_linking_reads_it() {
    let rig = skip_if_no_db!();
    let created = rig.scim.create_user(&write("frank", true)).await.unwrap();
    let replaced = rig
        .scim
        .replace_user(&created.id, &write_with_email("frank", "Frank@Example.COM"))
        .await
        .unwrap();
    assert_eq!(replaced.email.as_deref(), Some("frank@example.com"));
}

/// An address that differs from an existing account's only in case is that account's
/// address: provisioning it again is a conflict, not a second account.
#[tokio::test]
async fn an_email_differing_only_in_case_is_a_conflict() {
    let rig = skip_if_no_db!();
    rig.scim
        .create_user(&write_with_email("gail", "gail@example.com"))
        .await
        .unwrap();
    let again = rig.scim.create_user(&write_with_email("gail-2", "GAIL@example.com")).await;
    assert!(matches!(again, Err(AuthError::EmailAlreadyRegistered)), "{again:?}");
}

/// An empty email, after trimming, is no email: it is stored as absent.
#[tokio::test]
async fn a_blank_email_is_stored_as_absent() {
    let rig = skip_if_no_db!();
    let created = rig.scim.create_user(&write_with_email("hana", "   ")).await.unwrap();
    assert_eq!(created.email, None);
}

#[tokio::test]
async fn a_duplicate_user_name_is_a_conflict_not_a_second_account() {
    let rig = skip_if_no_db!();
    rig.scim.create_user(&write("dave", true)).await.unwrap();
    let again = rig.scim.create_user(&write("dave", true)).await;
    assert!(
        matches!(again, Err(AuthError::EmailAlreadyRegistered)),
        "a repeated userName must conflict so the client reconciles: {again:?}"
    );
}

#[tokio::test]
async fn listing_filters_and_paginates() {
    let rig = skip_if_no_db!();
    for name in ["u1", "u2", "u3"] {
        rig.scim.create_user(&write(name, true)).await.unwrap();
    }

    let all = rig.scim.list_users(None, 1, 100).await.unwrap();
    assert_eq!(all.total_results, 3);
    assert_eq!(all.resources.len(), 3);

    // startIndex is 1-based, so page two of one item is the second user.
    let page = rig.scim.list_users(None, 2, 1).await.unwrap();
    assert_eq!(page.total_results, 3, "totalResults ignores pagination");
    assert_eq!(page.resources.len(), 1);
    assert_eq!(page.resources[0].user_name, "u2");

    let filtered = rig.scim.list_users(Some("u3"), 1, 100).await.unwrap();
    assert_eq!(filtered.total_results, 1);
    assert_eq!(filtered.resources[0].user_name, "u3");
}

#[tokio::test]
async fn groups_carry_membership_and_patch_incrementally() {
    let rig = skip_if_no_db!();
    let a = rig.scim.create_user(&write("ga", true)).await.unwrap();
    let b = rig.scim.create_user(&write("gb", true)).await.unwrap();

    let group = rig
        .scim
        .create_group("Engineering", Some("ext-eng"), std::slice::from_ref(&a.id))
        .await
        .unwrap();
    assert_eq!(group.members, vec![a.id.clone()]);
    assert_eq!(rig.scim.groups_of_user(&a.id).await.unwrap(), vec!["Engineering".to_string()]);

    let patched = rig
        .scim
        .patch_group_members(group.id, std::slice::from_ref(&b.id), std::slice::from_ref(&a.id))
        .await
        .unwrap();
    assert_eq!(patched.members, vec![b.id.clone()], "patch adds and removes without a full PUT");
    let groups = rig.scim.groups_of_user(&a.id).await.unwrap();
    assert!(groups.is_empty(), "{groups:?}");

    // Adding an existing member twice is idempotent — provisioning clients retry.
    let again = rig
        .scim
        .patch_group_members(group.id, std::slice::from_ref(&b.id), &[])
        .await
        .unwrap();
    assert_eq!(again.members, vec![b.id.clone()]);

    assert!(rig.scim.get_group(group.id).await.unwrap().is_some());
    rig.scim.delete_group(group.id).await.unwrap();
    assert!(rig.scim.get_group(group.id).await.unwrap().is_none());
    // Deleting a group must not delete its people.
    assert!(rig.scim.get_user(&b.id).await.unwrap().is_some());
}

// ─── Tenant isolation ────────────────────────────────────────────────────────

const TENANT_A: Uuid = Uuid::from_u128(0xaaaa_aaaa_aaaa_4aaa_8aaa_aaaa_aaaa_aaaa);
const TENANT_B: Uuid = Uuid::from_u128(0xbbbb_bbbb_bbbb_4bbb_8bbb_bbbb_bbbb_bbbb);

fn store_for(rig: &Rig, tenant: Option<Uuid>) -> PgScimStore {
    PgScimStore::new(rig.scim.pool().clone(), tenant)
}

/// A provisioning token is scoped to its tenant, so another tenant's users do not exist for
/// it: not listed, not fetched, and not replaced, deactivated or deleted. Each operation is
/// asserted on its own, because each is its own query and its own guard.
#[tokio::test]
async fn a_tenant_token_cannot_reach_another_tenants_users() {
    let rig = skip_if_no_db!();
    let acme = store_for(&rig, Some(TENANT_A));
    let rival = store_for(&rig, Some(TENANT_B));
    let victim = acme.create_user(&write("victim", true)).await.unwrap();

    let listed = rival.list_users(None, 1, 100).await.unwrap();
    assert_eq!(listed.total_results, 0, "another tenant's user must not be counted");
    assert!(listed.resources.is_empty(), "another tenant's user must not be listed");
    assert!(
        rival.get_user(&victim.id).await.unwrap().is_none(),
        "another tenant's user must not be fetchable by id"
    );
    let replaced = rival.replace_user(&victim.id, &write("hijacked", true)).await;
    assert!(
        matches!(replaced, Err(AuthError::TokenNotFound)),
        "another tenant's user must not be replaceable: {replaced:?}"
    );
    let deactivated = rival.set_user_active(&victim.id, false).await;
    assert!(
        matches!(deactivated, Err(AuthError::TokenNotFound)),
        "another tenant's user must not be deactivatable: {deactivated:?}"
    );
    let deleted = rival.delete_user(&victim.id).await;
    assert!(
        matches!(deleted, Err(AuthError::TokenNotFound)),
        "another tenant's user must not be deletable: {deleted:?}"
    );

    // Untouched, as its own tenant sees it.
    let after = acme.get_user(&victim.id).await.unwrap().expect("the user still exists");
    assert_eq!(after, victim, "no write from another tenant may have landed");
}

/// The shape a deployment actually has: accounts created by a login path carry no tenant.
/// A tenant-bound token must not reach them either — rewriting such an account's email is
/// an account takeover through email linking.
#[tokio::test]
async fn a_tenant_token_cannot_reach_a_platform_account() {
    let rig = skip_if_no_db!();
    let platform_user = rig.passwords.signup("ada@example.com", PASSWORD).await.unwrap();
    let acme = store_for(&rig, Some(TENANT_A));

    assert_eq!(acme.list_users(None, 1, 100).await.unwrap().total_results, 0);
    assert!(acme.get_user(&platform_user).await.unwrap().is_none());
    assert!(matches!(
        acme.replace_user(&platform_user, &write("ada", true)).await,
        Err(AuthError::TokenNotFound)
    ));
    assert!(matches!(
        acme.set_user_active(&platform_user, false).await,
        Err(AuthError::TokenNotFound)
    ));
    assert!(matches!(acme.delete_user(&platform_user).await, Err(AuthError::TokenNotFound)));

    // The untenanted token still manages it: single-tenant deployments are unchanged.
    let platform = store_for(&rig, None);
    assert!(platform.get_user(&platform_user).await.unwrap().is_some());
    platform.set_user_active(&platform_user, false).await.unwrap();
}

/// …and the reverse: the untenanted token does not reach a tenant's users.
#[tokio::test]
async fn the_untenanted_token_cannot_reach_a_tenants_users() {
    let rig = skip_if_no_db!();
    let acme_user = store_for(&rig, Some(TENANT_A)).create_user(&write("t", true)).await.unwrap();
    let platform = store_for(&rig, None);

    assert_eq!(platform.list_users(None, 1, 100).await.unwrap().total_results, 0);
    assert!(platform.get_user(&acme_user.id).await.unwrap().is_none());
    assert!(matches!(
        platform.delete_user(&acme_user.id).await,
        Err(AuthError::TokenNotFound)
    ));
}

/// Another tenant's group is invisible and immutable: not counted or listed, not fetchable,
/// not named among a member's groups, and every write to it answers "not found" and leaves it
/// as it was.
#[tokio::test]
async fn a_tenant_token_cannot_reach_another_tenants_groups() {
    let rig = skip_if_no_db!();
    let acme = store_for(&rig, Some(TENANT_A));
    let rival = store_for(&rig, Some(TENANT_B));
    let member = acme.create_user(&write("member", true)).await.unwrap();
    let group = acme
        .create_group("Finance", None, std::slice::from_ref(&member.id))
        .await
        .unwrap();

    let listed = rival.list_groups(None, 1, 100).await.unwrap();
    assert_eq!(listed.total_results, 0, "another tenant's group must not be counted");
    assert!(listed.resources.is_empty(), "another tenant's group must not be listed");
    assert!(
        rival.get_group(group.id).await.unwrap().is_none(),
        "another tenant's group must not be fetchable by id"
    );
    assert!(
        rival.groups_of_user(&member.id).await.unwrap().is_empty(),
        "another tenant's group must not be named among a user's groups"
    );
    let replaced = rival.replace_group(group.id, "Hijacked", None, &[]).await;
    assert!(
        matches!(replaced, Err(AuthError::TokenNotFound)),
        "another tenant's group must not be replaceable: {replaced:?}"
    );
    let patched = rival.patch_group_members(group.id, &[], std::slice::from_ref(&member.id)).await;
    assert!(
        matches!(patched, Err(AuthError::TokenNotFound)),
        "another tenant's group must not be patchable: {patched:?}"
    );
    let deleted = rival.delete_group(group.id).await;
    assert!(
        matches!(deleted, Err(AuthError::TokenNotFound)),
        "another tenant's group must not be deletable: {deleted:?}"
    );

    // Untouched, as its own tenant sees it.
    let after = acme.get_group(group.id).await.unwrap().expect("the group still exists");
    assert_eq!(after, group, "no write from another tenant may have landed");
}

/// A group may only hold its own tenant's users. Every membership write — create, replace,
/// patch — refuses a foreign user id, the same way it refuses one that does not exist, so the
/// refusal does not reveal that the id belongs to someone else.
#[tokio::test]
async fn a_group_cannot_take_a_member_from_another_tenant() {
    let rig = skip_if_no_db!();
    let acme = store_for(&rig, Some(TENANT_A));
    let rival = store_for(&rig, Some(TENANT_B));
    let own = acme.create_user(&write("own", true)).await.unwrap();
    let foreign = rival.create_user(&write("foreign", true)).await.unwrap();

    let created = acme.create_group("Admins", None, std::slice::from_ref(&foreign.id)).await;
    assert!(
        matches!(created, Err(AuthError::InvalidRegistration { .. })),
        "create must refuse a foreign member: {created:?}"
    );

    let group = acme.create_group("Staff", None, std::slice::from_ref(&own.id)).await.unwrap();
    let replaced = acme
        .replace_group(group.id, "Staff", None, &[own.id.clone(), foreign.id.clone()])
        .await;
    assert!(
        matches!(replaced, Err(AuthError::InvalidRegistration { .. })),
        "replace must refuse a foreign member: {replaced:?}"
    );
    let patched = acme.patch_group_members(group.id, std::slice::from_ref(&foreign.id), &[]).await;
    assert!(
        matches!(patched, Err(AuthError::InvalidRegistration { .. })),
        "patch must refuse a foreign member: {patched:?}"
    );
    let unknown = acme.patch_group_members(group.id, &["user_nonexistent".to_string()], &[]).await;
    assert!(
        matches!(unknown, Err(AuthError::InvalidRegistration { .. })),
        "an unknown member is refused the same way: {unknown:?}"
    );

    // No partial write: the refused create left no group, and the group still holds exactly
    // its own member.
    assert_eq!(acme.list_groups(Some("Admins"), 1, 10).await.unwrap().total_results, 0);
    let stored = acme.get_group(group.id).await.unwrap().unwrap();
    assert_eq!(stored.members, vec![own.id.clone()]);
    let groups = rival.groups_of_user(&foreign.id).await.unwrap();
    assert!(groups.is_empty(), "{groups:?}");
}

// ─── Provisioning credentials ────────────────────────────────────────────────

#[tokio::test]
async fn a_provisioning_token_authenticates_only_itself_and_only_until_revoked() {
    let rig = skip_if_no_db!();
    let tenant = Uuid::parse_str("33333333-3333-4333-8333-333333333333").unwrap();
    let minted = rig.tokens.mint("acme-okta", Some(tenant), Some("Okta")).await.unwrap();

    let principal = rig.tokens.authenticate(&minted.token).await.unwrap();
    assert_eq!(principal.idp_name, "acme-okta");
    assert_eq!(
        principal.tenant_id,
        Some(tenant),
        "the tenant comes from the credential, never from the request"
    );

    assert!(
        rig.tokens.authenticate("not-a-real-token").await.is_err(),
        "an unknown token must not authenticate"
    );

    rig.tokens.revoke(minted.record.id).await.unwrap();
    assert!(
        rig.tokens.authenticate(&minted.token).await.is_err(),
        "a revoked credential must stop working immediately"
    );
    assert!(rig.tokens.list().await.unwrap().is_empty(), "a revoked token is not listed");
}

/// Only `sha256(token)` is persisted, so reading the table cannot yield a usable credential.
#[tokio::test]
async fn the_token_is_never_stored_in_a_replayable_form() {
    let rig = skip_if_no_db!();
    let minted = rig.tokens.mint("acme-okta", None, None).await.unwrap();

    let stored: Vec<String> = sqlx::query_scalar("SELECT token_hash FROM auth.tb_scim_token")
        .fetch_all(rig.scim.pool())
        .await
        .unwrap();
    assert_eq!(stored.len(), 1);
    assert_ne!(stored[0], minted.token, "the plaintext token must not be stored");
    assert!(!stored[0].contains(&minted.token), "nor may the stored value contain it");
}

fn unix_in(secs: u64) -> u64 {
    fraiseql_auth::session::unix_now().unwrap() + secs
}

/// A group is read only with its tenant set; its members and the provisioning tokens have
/// no read policy, so a role that does not own them reads none, whatever tenant it sets.
/// The test builds its own database: a boot skips row-level security and policies it finds
/// already correct, so on a shared one it would read what an earlier run left.
#[tokio::test]
async fn groups_are_read_through_the_tenant_policy_and_members_and_tokens_not_at_all() {
    let Some(db) = fresh_database("scim_rls").await else {
        eprintln!("skipping RLS test: no postgres");
        return;
    };
    let url = db.url();
    let _rig = fresh_at(&url).await;
    let admin = PgPoolOptions::new().max_connections(2).connect(&url).await.unwrap();
    for (name, tenant) in [
        ("t", Some("7777777a-7777-4777-8777-777777777777")),
        ("u", Some("5555555b-5555-4555-8555-555555555555")),
        ("p", None),
    ] {
        sqlx::query(
            "WITH g AS (INSERT INTO auth.tb_scim_group (display_name, tenant_id) \
                        VALUES ($1, $2::uuid) RETURNING pk_scim_group) \
             INSERT INTO auth.tb_scim_group_member (fk_scim_group, user_id) \
             SELECT pk_scim_group, $1 FROM g",
        )
        .bind(name)
        .bind(tenant)
        .execute(&admin)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO auth.tb_scim_token (token_hash, idp_name, tenant_id) \
             VALUES ($1, 'okta', $2::uuid)",
        )
        .bind(format!("hash-{name}"))
        .bind(tenant)
        .execute(&admin)
        .await
        .unwrap();
    }
    let (groups, members, tokens) =
        ("auth.tb_scim_group", "auth.tb_scim_group_member", "auth.tb_scim_token");
    let reader = rls_reader::reader(
        &admin,
        &url,
        "fraiseql_auth_scim_reader",
        &format!("{groups}, {members}, {tokens}"),
    )
    .await;

    assert_eq!(rls_reader::rows(&reader, groups, None).await, 0, "no tenant set reads no group");
    assert_eq!(
        rls_reader::rows(&reader, groups, Some("7777777a-7777-4777-8777-777777777777")).await,
        1,
        "tenant T reads its own group, not tenant U's or the platform's"
    );
    rls_writes::are_refused(&reader, groups, "7777777a-7777-4777-8777-777777777777").await;
    for table in [members, tokens] {
        assert_eq!(
            rls_reader::rows(&reader, table, Some("7777777a-7777-4777-8777-777777777777")).await,
            0,
            "{table} reads nothing"
        );
        assert_eq!(
            rls_reader::rows(&admin, table, None).await,
            3,
            "control: the owner reads all three rows of {table}"
        );
    }
    assert_eq!(
        rls_reader::rows(&admin, groups, None).await,
        3,
        "control: the owner reads all three groups"
    );
}
