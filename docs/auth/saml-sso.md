# SAML / Enterprise SSO

FraiseQL supports SAML 2.0 SSO in two ways:

1. **Native SAML Service Provider** (opt-in `auth-saml` build feature) — FraiseQL
   itself terminates SP-initiated login and the Assertion Consumer Service. Use this
   when you want SAML handled in-process without an extra hop. See
   [Native SAML Service Provider](#native-saml-service-provider-auth-saml) below.
2. **Identity proxy** (zero code, default build) — an external proxy (Keycloak, Dex,
   Auth0) accepts SAML assertions and issues JWKS-signed JWTs to FraiseQL. This is the
   industry-standard pattern for microservices and needs no build features. See
   [Identity proxy](#identity-proxy).

## Native SAML Service Provider (`auth-saml`)

> **Status (#381):** this ships SP-initiated SSO + ACS, and — since #947 — a durable
> per-tenant IdP store with hot reload and tenant-scoped login. IdP discovery remains on
> the #381 umbrella.

Enabled by the non-default Cargo feature `auth-saml`, which pulls in
[`samael`](https://crates.io/crates/samael) and its `xmlsec` backend. The default build
stays free of the XML/crypto C stack.

### Build requirements (C libraries)

Signature verification uses the reference **xmlsec1** library (libxml2 + openssl). These
system packages are required to build with `--features auth-saml`, and the requirement is
identical for local development and CI:

| Environment | Install |
|-------------|---------|
| Arch (local) | `sudo pacman -S xmlsec` |
| Debian/Ubuntu (CI) | `apt-get install -y libxml2-dev libxmlsec1-dev libssl-dev pkg-config` |

The dedicated Dagger `integration: saml` suite installs the Debian packages; keep the two
columns in sync if either changes.

### Endpoints

| Route | Purpose |
|-------|---------|
| `GET /auth/saml/login?idp=<name>[&tenant=<id>]` | SP-initiated SSO — builds a signed-relay-state `AuthnRequest` and redirects to the IdP. |
| `POST /auth/saml/acs` | Assertion Consumer Service — verifies the `SAMLResponse` and creates a session. |
| `GET /auth/saml/metadata?idp=<name>[&tenant=<id>]` | Publish this SP's metadata for an IdP to consume (#948). |
| `POST/GET/PUT/DELETE /api/saml/idps[/{name}]` | Per-tenant IdP management (#947). Admin bearer token; mounted only when `[saml] store_enabled = true`. |

### Security model

Every assertion is verified fail-closed before a session is issued:

- **Checked before the signature** — before the signature stack parses the document, a
  pure-Rust reader refuses a response that is not a SAML protocol `Response` carrying
  exactly one `Assertion` or `EncryptedAssertion` as a direct child, with at most one
  signature on the `Response` and one on the `Assertion`. It refuses there, too, an
  `IssueInstant` older than `max_issue_delay`, a `Conditions` `NotOnOrAfter` or every
  bearer confirmation's `NotOnOrAfter` past `max_clock_skew`, and an assertion `ID` the
  replay store already holds. This step can only refuse: everything the login uses is read
  from the verified document. An IdP that sends several assertions in one response is
  refused; the login consumes one. For an `EncryptedAssertion`, whose `ID` and conditions
  are inside the ciphertext, only the shape and the `Response` `IssueInstant` are checked
  here.
- **Signature** — verified against the configured IdP certificate, restricted to a
  SHA-256+ signature/digest **algorithm allow-list** (SHA-1 is rejected). IdP metadata
  that names no signing certificate (a `KeyDescriptor` with `use="signing"` or no `use`)
  is refused when the IdP is configured, created or updated: an encryption-only key does
  not count.
- **XML Signature Wrapping** — the document is *reduced to the bytes covered by the
  verified signature* and only that is parsed; forged/duplicate/nested assertions are
  rejected.
- **XXE / entity expansion** — any `DOCTYPE`/entity declaration is rejected before parsing.
- **Audience / Recipient / Destination** — must match the SP `entity_id` / ACS URL.
- **Conditions** — `NotBefore` / `NotOnOrAfter` enforced with bounded clock skew.
- **Request binding** — the assertion's `InResponseTo` must match an in-flight
  `AuthnRequest` ID bound to the single-use `RelayState`.
- **Browser binding** — the login sets a `SameSite=None` cookie whose hash is stored with
  the `RelayState`; the ACS completes the login only from the browser carrying it (see
  [sessions](sessions.md#a-social-saml-or-oidc-login-completes-in-the-browser-that-started-it)).
- **Replay** — each assertion `ID` is single-use for the lifetime of its validity window.

### Account linking and the email-trust policy

A verified assertion maps to a local user via the same account store as the OIDC/social
path, keyed on `("saml:<idp>", NameID)`. By default a SAML identity **never** auto-merges
with another provider's account on a shared email.

Per-IdP opt-in `trust_asserted_email` allows a verified SAML email to link across
providers *within the IdP's account space*. A tenant-bound IdP signs people into its own
tenant's accounts ([account spaces](identity-store.md#account-spaces-1088)), so its merge can
reach only that tenant's accounts. It can never reach a platform account or another tenant's
that shares the address (the nOAuth class). SAML trust is never added to the global
trusted-provider set; it is computed per IdP.

This applies to stored IdPs exactly as it does to config-file ones: the per-tenant store
(#947) changed where an IdP lives, not what its asserted email is trusted for.

### Minimal configuration

This needs `fraiseql-auth` with its `auth-saml` feature as a direct dependency; the
`fraiseql` umbrella crate does not expose SAML.

```rust,ignore
use fraiseql_auth::{SamlAuthState, SamlIdpConfig};

let idp = SamlIdpConfig::builder(
        "okta",                                  // logical IdP name → "saml:okta"
        "https://api.example.com/saml/metadata", // this SP's entity_id
        "https://api.example.com/auth/saml/acs", // ACS URL
    )
    .idp_metadata_xml(&okta_metadata_xml)?       // IdP signing cert + SSO endpoint
    // .trust_asserted_email(true)               // opt-in cross-provider email linking
    .build()?;

let saml_state = SamlAuthState::new(state_store, session_store)
    .with_idp(idp)
    .with_user_store(account_store);
// mount fraiseql_auth::saml::saml_routes(saml_state)
```

### Cookie transport

By default the ACS answers the session in its `JSON` body. With `[auth.session] transport =
"cookie"` in `fraiseql.toml` it answers `303` to the front end with the session in `HttpOnly`
cookies, and the server needs the page to send the browser to:

```toml
# server.toml
[saml]
post_login_redirect_uri = "https://app.example.com/signed-in"
```

The ACS never takes a redirect target from the request: this page is the only one. It must be
an absolute `https` URL (`http` only on a loopback host) with no fragment. Cookie transport
without it refuses to boot, and so does the key in `JSON` transport. See
[cookie transport](sessions.md#cookie-transport) for the cookies, the same-site requirement
and the first page load.

### Per-tenant IdP store (#947)

`[saml.idps.*]` is resolved once at boot, so adding or rotating an IdP needs a restart and
every IdP is visible to every caller. Turning on the store adds a durable, hot-reloaded,
per-tenant path alongside it — the config-file entries keep working unchanged.

```toml
# server.toml
[saml]
store_enabled = true                     # mounts auth.tb_saml_idp + /api/saml/idps
refresh_interval_secs = 30               # how fast ANOTHER replica's change propagates
certificate_expiry_warning_days = 30     # start warning this far before the cliff
```

`store_enabled` requires a database pool and an `admin_token` (the management routes sit
behind the same admin bearer gate as `/api/roles`). Writes through this server's own API
take effect on the next request — no restart.

```bash
# Create a tenant-bound IdP
curl -X POST https://api.example.com/api/saml/idps \
  -H "Authorization: Bearer $ADMIN_TOKEN" -H 'Content-Type: application/json' \
  -d '{"idp_name":"acme-okta","tenant_id":"…-uuid-…",
       "sp_entity_id":"https://api.example.com/saml/metadata",
       "acs_url":"https://api.example.com/auth/saml/acs",
       "metadata_xml":"<EntityDescriptor …/>"}'

# Rotate its certificate: replace the metadata, same name and tenant
curl -X PUT https://api.example.com/api/saml/idps/acme-okta -H "Authorization: Bearer $ADMIN_TOKEN" …
```

**Tenant scoping is a match, not a filter.** The tenant named by the request must *equal*
the tenant bound to the IdP, where "absent" is a value that equals only itself:

| IdP binding | `?idp=x` | `?idp=x&tenant=A` | `?idp=x&tenant=B` |
|---|---|---|---|
| untenanted | 303 → IdP | 404 | 404 |
| tenant `A` | 404 | 303 → IdP | 404 |

Both directions matter: treating "untenanted" as "belongs to whoever asked" would hand every
tenant the deployment-wide IdP. A refusal is indistinguishable from an unknown name — both
answer `404` — so the route cannot enumerate other tenants' IdPs.

**Two constraints worth knowing before you deploy it:**

- **An IdP name is never reissued, not even after deletion.** The logical name *is* the
  account namespace (`saml:<name>`), so reusing it would hand the new IdP every account the
  old one created. Deletes are tombstones; a re-create answers `409`.
- **A tenant-bound IdP signs people into its tenant's accounts.** Its `tenant_id` (a UUID)
  is the account space: a first sign-in creates an account in that tenant, and
  `trust_asserted_email` merges only with accounts of the same tenant, never with a platform
  account or another tenant's that shares the address ([#1088]). The same person in two
  tenants is two accounts. A tenant's SCIM token manages exactly these accounts.
- The deployment admin token manages every tenant's IdPs. A
  [tenant admin token](tenant-administrators.md) manages only its own tenant's: it creates
  IdPs in its tenant, lists only those, and gets `404` for anyone else's ([#1089]).

[#1088]: https://github.com/fraiseql/fraiseql/issues/1088
[#1089]: https://github.com/fraiseql/fraiseql/issues/1089

### SP request signing and encrypted assertions (#948)

Some IdPs reject an unsigned `AuthnRequest` outright, and some mandate encrypted
assertions. Both need an SP key pair. It is configured once for the deployment and applies
to every IdP — config-file and stored alike, so no private key ever lives in a database row.

```toml
# server.toml
[saml.sp]
private_key_env = "FRAISEQL_SAML_SP_KEY"   # or private_key_path = "/run/secrets/sp.key"
certificate_path = "/etc/fraiseql/sp.crt"  # or certificate_pem = "-----BEGIN…"
sign_authn_requests = true                 # default false — unsigned stays the default

# Rotation window: the previous key stays accepted for DECRYPTION only.
previous_private_key_env = "FRAISEQL_SAML_SP_KEY_PREVIOUS"
previous_certificate_path = "/etc/fraiseql/sp-previous.crt"
```

Configuring a key pair enables assertion decryption immediately; signing additionally needs
`sign_authn_requests`. `sign_authn_requests = true` with no key pair is refused at boot
rather than silently sending unsigned requests, and a key that does not match its
certificate is refused at configuration time rather than at the first login.

`GET /auth/saml/metadata?idp=<name>[&tenant=<id>]` publishes the SP metadata for an IdP to
consume — entity ID, ACS endpoint, `AuthnRequestsSigned`, and the certificate. During a
rotation window the previous certificate stays published as an additional
`use="encryption"` descriptor, so an IdP that has not yet picked up the new one keeps
encrypting to a key we can still read. Only the current certificate is advertised for
signing. The route is tenant-scoped exactly like login.

**What makes an encrypted assertion trustworthy.** The decrypted assertion's own signature
is *never* checked — verification operates on the bytes the IdP signed, and for an
`EncryptedAssertion` those bytes are the **ciphertext**. So:

- the `Response` envelope must be signed and that signature must cover the
  `EncryptedAssertion`; an unsigned response carrying one is refused, not decrypted;
- a tampered ciphertext fails the envelope signature before any decryption happens;
- after decryption the assertion runs the **existing** verification path — audience,
  `Recipient`/`Destination`, conditions, `InResponseTo`, replay — so decryption is not a
  second, weaker door.

An IdP configured to sign only the *inner* assertion and then encrypt it is therefore not
supported: encrypting a signed assertion hides the signature from us, and accepting it
would mean trusting unverified ciphertext. Configure the IdP to sign the response.

Key transport is restricted to **RSA-OAEP** and content encryption to **AES-GCM**.
`rsa-1_5` and the CBC modes are refused: they are the algorithms behind the
Bleichenbacher and padding-oracle breaks of XML Encryption. The envelope-signature
requirement already denies an attacker the chosen-ciphertext oracle those attacks need, so
this is defence in depth — but an IdP configured for them is a misconfiguration worth
refusing loudly.

## Identity proxy

The proxy pattern needs no build features and is the right choice when you already run an
IdP broker or want SAML handled out-of-process.

```text
Browser → SAML IdP (Okta, Azure AD, ADFS)
              ↓
        Identity Proxy (Keycloak / Dex / Auth0)
              ↓
        JWT (signed with JWKS)
              ↓
        FraiseQL (validates JWT via OIDC discovery)
```

The identity proxy:

1. Handles SAML assertion validation and XML signature verification
2. Maps SAML attributes to JWT claims
3. Exposes an OIDC-compatible discovery endpoint (`.well-known/openid-configuration`)

FraiseQL points its `[auth]` configuration at the proxy's OIDC endpoint.

> **⚠️ Status (#621):** The compiled-path PKCE `[auth]` **server-login** blocks below
> (`discovery_url` / `client_id` / `client_secret_env` / `server_redirect_uri`) are
> **not yet functional** — the compiled schema does not carry the `[auth]` block or the
> cached OIDC endpoints the server needs, so `fraiseql compile` currently **rejects** a
> complete `[auth]` client group. Wiring it end-to-end is tracked in
> [#621](https://github.com/fraiseql/fraiseql/issues/621). **JWT validation** via
> `[auth] issuer = "…"` (validating tokens the proxy issues) is unaffected and works today.

## Recommended proxies

| Proxy | Hosting | Best for |
|-------|---------|----------|
| **Keycloak** | Self-hosted (Docker, K8s) | Full control, multi-protocol support |
| **Dex** | Self-hosted (lightweight) | Kubernetes-native, minimal footprint |
| **Auth0** | Managed SaaS | Quick setup, enterprise SAML federation built-in |
| **Okta** | Managed SaaS | Enterprise SSO with SAML + OIDC |

## Example: Keycloak as SAML-to-OIDC bridge

### 1. Deploy Keycloak

```bash
docker run -d --name keycloak \
  -p 8180:8080 \
  -e KEYCLOAK_ADMIN=admin \
  -e KEYCLOAK_ADMIN_PASSWORD=admin \
  quay.io/keycloak/keycloak:latest start-dev
```

### 2. Configure SAML Identity Provider in Keycloak

1. Create a realm (e.g. `fraiseql`)
2. Go to Identity Providers → Add SAML v2.0
3. Enter your corporate IdP metadata URL
4. Map SAML attributes to Keycloak user attributes

### 3. Create an OIDC client for FraiseQL

1. Go to Clients → Create
2. Client ID: `fraiseql`
3. Client Protocol: `openid-connect`
4. Access Type: `confidential`
5. Valid Redirect URIs: `https://api.yourdomain.com/auth/callback`

### 4. Configure FraiseQL

```toml
# fraiseql.toml
[auth]
discovery_url       = "https://keycloak.yourdomain.com/realms/fraiseql"
client_id           = "fraiseql"
client_secret_env   = "KEYCLOAK_CLIENT_SECRET"
server_redirect_uri = "https://api.yourdomain.com/auth/callback"

[security.pkce]
enabled = true
```

## Example: Dex as SAML-to-OIDC bridge

Dex is lightweight and Kubernetes-native:

```yaml
# dex-config.yaml
issuer: https://dex.yourdomain.com
connectors:
  - type: saml
    id: corporate-idp
    name: Corporate SSO
    config:
      ssoURL: https://idp.corp.example.com/saml/sso
      ca: /etc/dex/saml-ca.pem
      redirectURI: https://dex.yourdomain.com/callback
      usernameAttr: name
      emailAttr: email
      groupsAttr: groups

staticClients:
  - id: fraiseql
    secret: ${DEX_CLIENT_SECRET}
    name: FraiseQL
    redirectURIs:
      - https://api.yourdomain.com/auth/callback
```

Then configure FraiseQL to point at Dex:

```toml
# fraiseql.toml
[auth]
discovery_url       = "https://dex.yourdomain.com"
client_id           = "fraiseql"
client_secret_env   = "DEX_CLIENT_SECRET"
server_redirect_uri = "https://api.yourdomain.com/auth/callback"
```

## Attribute mapping

SAML attributes are mapped to JWT claims by the identity proxy. Common mappings:

| SAML Attribute | JWT Claim | FraiseQL Usage |
|---------------|-----------|----------------|
| `NameID` | `sub` | `SecurityContext.user_id` |
| `groups` / `memberOf` | `roles` or custom claim | `SecurityContext.roles` |
| `email` | `email` | `SecurityContext.attributes["email"]` |
| `department` | custom claim | Available via `inject` for RLS |

Configure the mapping in your identity proxy, not in FraiseQL.

## Security considerations

- The identity proxy **must** validate SAML XML signatures
- Use HTTPS between all components
- Rotate the OIDC client secret regularly
- Consider enabling FraiseQL's token revocation (`[security.token_revocation]`)
  for instant session termination when users are deprovisioned in the IdP
