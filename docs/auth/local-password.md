# Local password authentication

`LocalPasswordAuthenticator` adds email + password sign-in on top of the
[persistent identity store](identity-store.md). Passwords are hashed with **Argon2id**
and stored in `auth.tb_password_credential` — never adjacent to plaintext, never in the
user row. It is always compiled in; you opt in by constructing it and wiring routes.

## Why

The OAuth/OIDC, API-key, TOTP, and email-OTP methods all assume an external identity
provider or a second factor. Email + password is the baseline a self-contained app
expects, and it is the prerequisite for the password-reset flow (#367).

## Usage

```rust,no_run
# use fraiseql::server::{auth as fraiseql_auth, sqlx};
use std::sync::Arc;
use fraiseql_auth::{AccountStore, LocalPasswordAuthenticator, PostgresAccountStore};
use sqlx::postgres::PgPoolOptions;

# async fn example(database_url: String) -> Result<(), Box<dyn std::error::Error>> {
let pool = PgPoolOptions::new().connect(&database_url).await?;
let accounts: Arc<dyn AccountStore> = Arc::new(PostgresAccountStore::new(pool.clone()));
let auth = LocalPasswordAuthenticator::new(pool, accounts);
auth.init().await?; // idempotent; ensures the #411 identity tables + the credential table

// Signup and login both return the stable `user_id`; mint a session from it as usual.
let user_id = auth.signup("alice@example.com", "correct horse battery staple").await?;
let user_id = auth.login("alice@example.com", "correct horse battery staple").await?;
# drop(user_id);
# Ok(())
# }
```

The connecting `PgPool` role must **own** (or carry `BYPASSRLS` for) the `auth` tables —
calling `init()` creates them, so the connecting role owns them by construction. When the
schema declares `[security.rls]`, the server refuses to start with a read pool on a
`BYPASSRLS` role or a superuser, so on a pool auth shares with reads, ownership is the path.

Use `LocalPasswordAuthenticator::with_params(pool, accounts, m_cost, t_cost, p_cost)` to
raise the Argon2id cost above the OWASP default (`new`); credentials hashed with weaker
parameters upgrade automatically on the next successful login (see *Rehash* below).

## Schema

One table in the `auth` schema, created idempotently by `init()` (which also ensures
the #411 identity tables it FK-references):

| Table | Purpose |
| --- | --- |
| `auth.tb_password_credential` | One row per local credential: `fk_user`/`user_id`, the Argon2id `password_hash`, `disabled_at`, `tenant_id`. `UNIQUE (fk_user)` → at most one local password per account. |

It mirrors the #411 tables exactly: Trinity `pk_`/`fk_`/`id` columns and deny-by-default
RLS (`ENABLE`, not `FORCE`; the owning store bypasses, any other non-`BYPASSRLS` role
reads zero rows without the `fraiseql.tenant_id` GUC; `REVOKE ALL … FROM PUBLIC`).
Password sign-in, reset and email verification are **platform** paths: they create and reach
platform accounts only, and an address held by a tenant's account neither answers nor blocks
them (see [account spaces](identity-store.md#account-spaces-1088)).

## Security design

These are deliberate decisions, not defaults — they shape the API behaviour.

### Credential identity: `provider_id` is the normalized email

Signup resolves or creates the user through the `AccountStore` with provider `"local"`
and `provider_id = normalize_email(email)`. Login reuses the
`UNIQUE (provider, provider_id)` index on `auth.tb_auth_identity` as the email → `user_id`
lookup key — a single source of truth, no extra column.

### Signup is fail-closed

Signup links with `email_verified = false`. A local signup therefore keys its **own**
`(local, email)` account and can never auto-merge into an existing verified-email account
(e.g. a prior Google sign-in for the same address). This is the H26 protection: an
attacker cannot sign up locally with a victim's email and reach the victim's account.
`auth.tb_user.email` stays `NULL` for a local account until [email
verification](#email-verification-945) promotes it on a proved mailbox — the one path that
writes it, and one that refuses to move any row between accounts.

### Login is non-enumerable

An **unknown user** and a **wrong password** return the *same* `InvalidCredentials`
(identical 401 body) and pay the *same* Argon2 cost:

- The email → credential lookup runs on **both** paths, so the database round-trip cannot
  leak existence.
- An unknown user is verified against a pre-computed **dummy hash** built from the *same*
  Argon2 parameters as live credentials, so verification timing cannot leak existence.
  The verification always runs.

The server audit log records the precise reason (`unknown_user` / `wrong_password` /
`disabled`) under `AuthFailure`, so operators keep full diagnostics while the client sees
one merged error.

### Disabled is a narrow, deliberate disclosure

`set_password_disabled(user_id, true)` administratively suspends local sign-in. A login
then returns the distinct `AccountDisabled` (403) **only when the supplied password is
correct**; a wrong password against a disabled account still returns `InvalidCredentials`.
Disclosing "this account is disabled" to a party that already holds valid credentials is
an accepted trade-off for this threat model — it is never reachable without the correct
password, so it is not an existence oracle. If "disabled" must be invisible even to a
credentialed party for your deployment, fold it into `InvalidCredentials`.

### Rehash on policy change

When a successful login's stored hash used weaker Argon2 parameters than the current
policy, the (correct) password is transparently re-hashed and the stored hash is updated.
A rehash failure never fails the login — the next login retries.

## Password reset (#367)

`start_password_reset` / `confirm_password_reset` add a single-use, one-hour,
non-enumerable reset on top of the same credential store. Like signup/login they ship as a
library primitive: you construct the authenticator and wire your own routes — no HTTP
endpoint or SMTP client is built in.

```rust,no_run
# use fraiseql::server::{auth as fraiseql_auth, sqlx};
use fraiseql_auth::{DenyAccessTokens, ResetEmailSender, SessionStore};
# use std::sync::Arc;
# use fraiseql_auth::{AccountStore, LocalPasswordAuthenticator};
# async fn example(
#     pool: sqlx::PgPool,
#     accounts: Arc<dyn AccountStore>,
#     email_sender: Arc<dyn ResetEmailSender>,
#     session_store: Arc<dyn SessionStore>,
#     denial: Arc<dyn DenyAccessTokens>,
#     token: String,
# ) -> Result<(), Box<dyn std::error::Error>> {

let auth = LocalPasswordAuthenticator::new(pool, accounts)
    .with_email_sender(email_sender)    // Arc<dyn ResetEmailSender>: delivers the link
    .with_session_store(session_store); // Arc<dyn SessionStore>: ended by a reset
// Arc<dyn DenyAccessTokens>: the sign-out-everywhere that ends the access tokens.
auth.set_access_denial(denial);
auth.init().await?; // also creates auth.tb_password_reset_token

// Non-enumerable: always Ok(()), whether or not the email has a local account.
auth.start_password_reset("alice@example.com").await?;
// The user clicks the emailed link; your route hands the token back here.
auth.confirm_password_reset(&token, "a brand new passphrase!").await?;
# Ok(())
# }
```

### Token design: selector + verifier

The opaque token handed to the user is `selector.verifier` (base64url). The store
(`auth.tb_password_reset_token`, FK-linked to `auth.tb_user`, same deny-by-default RLS as
above) keeps only the **selector** (indexed, non-secret) and **`sha256(verifier)`** — never
the raw token. Redemption looks the row up by selector (no secret in the `WHERE`, so the
lookup is not an existence oracle), then compares the SHA-256 of the presented verifier
against the stored hash in **constant time**. A full database read cannot forge a usable
token: it would need a SHA-256 preimage of a 256-bit CSPRNG verifier. SHA-256 (not Argon2)
suffices precisely because the verifier is high-entropy — there is no brute-force surface.

### Start is non-enumerable

`start_password_reset(email)` always returns `Ok(())`. The credential lookup runs on every
path, a token is issued only for an email that has a local credential, and the link is
dispatched in a spawned task — so an unknown or OAuth-only email returns indistinguishably
from one that issued a token. The audit log records the precise reason
(`no_local_credential` on the no-op path; success otherwise).

### Confirm is single-use and rotates everything

`confirm_password_reset(token, new_password)` enforces the same password-length policy as
signup, then: verifies the token, rejects it if expired or already used, sets the new
Argon2id hash, marks the token used under an atomic guard (`WHERE used_at IS NULL AND
expires_at > now()` — a concurrent second redemption affects zero rows and is rejected),
invalidates the user's **other** outstanding tokens, ends the user's sessions and pending
second-factor challenges through the wired `SessionStore`, and records the user's
sign-out-everywhere through the wired `DenyAccessTokens`, which ends the access tokens
already handed out. All of it happens in one transaction: if any step fails, nothing
changes, the token stays unspent, and the link can be used again. Any unredeemable token (unknown / malformed / expired / used /
wrong verifier) returns one generic `InvalidToken`; the audit log records the precise
reason.

Email delivery is abstracted behind `ResetEmailSender` so `fraiseql-auth` carries no SMTP
dependency; provide a concrete sender (e.g. `lettre`, or one bridging the #349 observer
SMTP path) when you wire routes. Without a sender, a token is still issued and persisted but
a warning is logged rather than delivering it. Without a session store or a
`DenyAccessTokens`, every reset is refused: it could not end what the old password signed.
The server wires both, and refuses to start with `[auth.local] password = true` unless
`[security.token_revocation]` is enabled; the CLI refuses that configuration at compile
time.

## Email verification (#945)

`start_email_verification` / `confirm_email_verification` let a local account *become*
verified. Before this, FraiseQL could only **consume** a verification claim someone else
asserted (a trusted provider's `email_verified`, or a completed email OTP); a local
password account was verified by nobody and stayed that way forever, so the same person's
password and Google sign-ins were two accounts with no way to join them.

Enable it with `[auth.local] email_verification = true`. It requires `password = true`
(verification proves the address a *local* identity claims — without one there is nothing
to verify), `email_from`, and `verification_url_template`; a config missing any of them is
refused at compile time by the CLI and again at boot.

```toml
# fraiseql.toml
[security.token_revocation]
enabled = true
backend = "postgres"

[auth.local]
password                  = true
email_verification        = true
email_from                = "support"
reset_url_template        = "https://app.example.com/reset?token={token}"
verification_url_template = "https://app.example.com/verify-email?token={token}"
```

Two routes mount, and both require an authenticated caller:

| Route | Behaviour |
|---|---|
| `POST /auth/v1/email/verify/start` | Mails a link to the address the **caller's own** local identity claims. Always `202`. |
| `POST /auth/v1/email/verify/confirm` | Body `{ "token": "…" }`. `200` on success, `409` on the refusal below, `422` for any unredeemable token. |

The token uses the same selector + verifier discipline as password reset — single-use,
one-hour TTL, constant-time verifier comparison, `sha256(verifier)` the only persisted
form — in `auth.tb_email_verification_token`, which additionally stores the address the
link was mailed to, so confirmation promotes exactly the mailbox that was proved.

### Both halves are required

`confirm` needs the token **and** a session, and the token's subject must equal the
caller's `user_id`. The token proves control of the mailbox; the session proves ownership
of the account. This is what closes the confused-deputy shape:

> Signup for an arbitrary address is open by design. An attacker signs up locally under
> `victim@example.com` and starts verification — the mail lands in the **victim's** inbox.
> If the token alone sufficed, a victim who clicked the link would complete the attacker's
> verification.

Because the victim is not authenticated as the attacker's account, the confirmation fails
closed, and a token presented by any other account is rejected exactly like a forged one.

### Promotion, not merging

On success the proved address is written to the caller's own `auth.tb_user.email`. That is
what puts the account in the cross-provider `email:<normalized>` key space, so a later
trusted social sign-in for the same address links into it through the ordinary
`AccountStore::link_or_create_user` path — one account, no merge machinery.

If **another** account already holds that verified address, confirmation refuses with
`EmailClaimedByAnotherAccount` (`409`) and changes nothing. The refusal is deliberate and
permanent, not a gap:

- Merging the two would move this account's password credential — chosen by whoever ran
  signup — onto an account it could not previously reach. Combined with the open signup
  above, that completes an account-takeover chain that only needs the mailed code once.
- Signup under an arbitrary address is harmless *precisely because* it can never merge.
  The [`TrustedEmailProviders`](identity-store.md) invariant is re-proved for this new
  path in both directions: a pre-seeded unverified local account cannot absorb a victim's
  later trusted sign-in, and a later-verified local account cannot absorb a trusted
  account that already holds the address.

An account that already carries a *different* verified address is likewise not re-keyed —
a verified address is the account's linking key, and this flow does not move an account
out of the key space a previous trusted sign-in placed it in.

The refused token is still consumed: the refusal is deterministic, so leaving it live
would only offer a replay surface.

## Deferred

Named here so they are tracked, not assumed handled:

- **Rate limiting / lockout** on repeated failures. Argon2's cost throttles online
  guessing only so far; per-account/IP backoff is a follow-up (`fraiseql-auth`'s
  `rate_limiting` primitives are the building block). A lockout is itself a disabled-state
  with the same disclosure trade-off as above.
- **Non-enumerable signup.** `EmailAlreadyRegistered` (409) is a signup existence oracle.
  The standard "we emailed you" mitigation needs the email-action path (#349), not yet
  shipped, so v1 returns the distinct error and documents it.
- **Adding a password to an account that already exists under another provider.** Signing
  in with Google first and then wanting a password is the ordering email verification
  deliberately does *not* serve (see below). The safe direction is a set-password call
  from inside an authenticated session — proving control of the account being changed
  rather than pulling it toward an outside credential — which is not yet shipped.
- **Configurable password policy.** v1 enforces a fixed minimum (12 bytes) and maximum
  (4096 bytes, a DoS guard) length, shared by signup and password reset.
- **Reset rate limiting.** `start_password_reset` is not yet rate-limited against
  token-issuance flooding — the same follow-up as login rate limiting above.
