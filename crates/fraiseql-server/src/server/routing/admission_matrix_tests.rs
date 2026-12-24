//! Every mounted transport refuses the same hostile requests.
//!
//! The matrix is generated from the mounted surface, not written from memory: the
//! [`mount_scan`](super::mount_scan) finds every function that adds routes to a router,
//! [`MOUNTS`] classifies each one as the [`Transport`] it serves, and each transport's
//! cells are an exhaustive `match`. A new mount function fails the scan until it is
//! classified; a new transport fails to compile until its row is written.

#![allow(clippy::panic)] // Reason: test module — a scan or table mismatch must fail loudly

use std::collections::{BTreeMap, BTreeSet};

use super::mount_scan::{self, MountFn};

/// A surface the server serves, with one admission rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Transport {
    /// `/graphql` over POST, GET and QUERY, including its `@stream` SSE responses.
    GraphQl,
    /// `/operations/v1`: a GraphQL operation submitted now, read later.
    AsyncOperations,
    /// `/ws`: GraphQL subscriptions.
    Subscriptions,
    /// `/rest/v1`.
    Rest,
    /// The MCP tool endpoint.
    Mcp,
    /// `/storage/v1`.
    Storage,
    /// Platform administration behind the static admin bearer token.
    AdminBearer,
    /// Administration that also accepts a tenant administrator's credential, scoped to
    /// that tenant.
    AdminPrincipal,
    /// Administration behind an OIDC token carrying the admin scope.
    AdminOidc,
    /// The SQL console: the admin bearer token or an OIDC admin.
    AdminDual,
    /// SCIM 2.0 provisioning, behind a provisioning bearer token.
    Scim,
    /// Introspection and the schema exports, authenticated when configured to be.
    Introspection,
    /// The design-audit API, authenticated when configured to be.
    DesignAudit,
    /// Prometheus and JSON metrics, behind the admin bearer token.
    Metrics,
    /// The GraphQL playground and the Studio shell: static pages.
    Playground,
    /// Sign-in flows and the issuer's public documents: these mint credentials or publish
    /// what verifies them, so they serve anonymous callers.
    AuthFlows,
    /// `/auth/me` and token revocation: the caller's own session.
    AuthSession,
    /// Inbound webhooks, authenticated by the sender's signature.
    InboundWebhook,
    /// `/health`, `/health/live`, `/health/ready`.
    Health,
}

/// What a mount function contributes.
#[derive(Debug, Clone, Copy)]
enum Role {
    /// It serves routes of these transports itself.
    Serves(&'static [Transport]),
    /// It only merges routers built by other classified functions, or wraps them in
    /// layers; it adds no route of its own (checked).
    Composes,
}

/// Every mount function the scan finds, keyed `crate/src/path.rs::fn`.
const MOUNTS: &[(&str, Role)] = &[
    // fraiseql-auth
    (
        "fraiseql-auth/src/local_password/routes/mod.rs::email_verification_routes",
        Role::Serves(&[Transport::AuthFlows]),
    ),
    (
        "fraiseql-auth/src/local_password/routes/mod.rs::local_password_routes",
        Role::Serves(&[Transport::AuthFlows]),
    ),
    (
        "fraiseql-auth/src/saml/handler.rs::saml_routes",
        Role::Serves(&[Transport::AuthFlows]),
    ),
    (
        "fraiseql-auth/src/session_routes.rs::session_routes",
        Role::Serves(&[Transport::AuthFlows]),
    ),
    // fraiseql-storage
    (
        "fraiseql-storage/src/routes/mod.rs::render_routes",
        Role::Serves(&[Transport::Storage]),
    ),
    (
        "fraiseql-storage/src/routes/mod.rs::storage_router",
        Role::Serves(&[Transport::Storage]),
    ),
    // fraiseql-server: transport routers
    (
        "fraiseql-server/src/api/admin_principal.rs::admin_token_management_router",
        Role::Serves(&[Transport::AdminBearer]),
    ),
    (
        "fraiseql-server/src/api/api_key_management.rs::api_key_management_router",
        Role::Serves(&[Transport::AdminBearer]),
    ),
    (
        "fraiseql-server/src/api/rbac_management.rs::rbac_management_router",
        Role::Serves(&[Transport::AdminPrincipal]),
    ),
    (
        "fraiseql-server/src/api/saml_idp_management.rs::saml_idp_management_router",
        Role::Serves(&[Transport::AdminPrincipal]),
    ),
    (
        "fraiseql-server/src/api/scim/mod.rs::scim_router",
        Role::Serves(&[Transport::Scim]),
    ),
    (
        "fraiseql-server/src/api/scim/mod.rs::scim_token_management_router",
        Role::Serves(&[Transport::AdminPrincipal]),
    ),
    (
        "fraiseql-server/src/first_party/routes.rs::routes",
        Role::Serves(&[Transport::AuthFlows]),
    ),
    (
        "fraiseql-server/src/identity/admin.rs::identity_admin_router",
        Role::Serves(&[Transport::AdminBearer]),
    ),
    (
        "fraiseql-server/src/inbound/email/admin.rs::suppression_admin_router",
        Role::Serves(&[Transport::AdminBearer]),
    ),
    (
        "fraiseql-server/src/inbound/webhook.rs::webhook_router",
        Role::Serves(&[Transport::InboundWebhook]),
    ),
    ("fraiseql-server/src/mcp/http.rs::mcp_router", Role::Serves(&[Transport::Mcp])),
    (
        "fraiseql-server/src/observers/routes.rs::observer_changelog_routes",
        Role::Serves(&[Transport::AdminOidc]),
    ),
    (
        "fraiseql-server/src/observers/routes.rs::observer_dlq_routes",
        Role::Serves(&[Transport::AdminOidc]),
    ),
    (
        "fraiseql-server/src/observers/routes.rs::observer_routes",
        Role::Serves(&[Transport::AdminOidc]),
    ),
    (
        "fraiseql-server/src/observers/routes.rs::observer_runtime_routes",
        Role::Serves(&[Transport::AdminOidc]),
    ),
    (
        "fraiseql-server/src/routes/async_operations.rs::router",
        Role::Serves(&[Transport::AsyncOperations]),
    ),
    (
        "fraiseql-server/src/routes/rest/router/mod.rs::rest_query_router",
        Role::Serves(&[Transport::Rest]),
    ),
    (
        "fraiseql-server/src/routes/rest/router/mod.rs::rest_router",
        Role::Serves(&[Transport::Rest]),
    ),
    // fraiseql-server: capability mounts
    (
        "fraiseql-server/src/server/capabilities/identity.rs::Identity::routes",
        Role::Serves(&[Transport::AdminBearer]),
    ),
    (
        "fraiseql-server/src/server/capabilities/inbound_email.rs::InboundEmail::routes",
        Role::Serves(&[Transport::AdminBearer]),
    ),
    (
        "fraiseql-server/src/server/capabilities/inbound_webhooks.rs::InboundWebhooks::routes",
        Role::Serves(&[Transport::InboundWebhook]),
    ),
    (
        "fraiseql-server/src/server/capabilities/mcp.rs::Mcp::routes",
        Role::Serves(&[Transport::Mcp]),
    ),
    (
        "fraiseql-server/src/server/capabilities/observers.rs::Observers::routes",
        Role::Serves(&[Transport::AdminOidc]),
    ),
    (
        "fraiseql-server/src/server/capabilities/rest.rs::Rest::routes",
        Role::Serves(&[Transport::Rest]),
    ),
    (
        "fraiseql-server/src/server/capabilities/saml.rs::Saml::routes",
        Role::Serves(&[Transport::AdminPrincipal]),
    ),
    // fraiseql-server: the application's mount sequence
    (
        "fraiseql-server/src/server/routing/admin.rs::Server::mount_admin_api",
        Role::Serves(&[Transport::AdminBearer]),
    ),
    (
        "fraiseql-server/src/server/routing/admin.rs::Server::mount_admin_sql_console",
        Role::Serves(&[Transport::AdminDual]),
    ),
    (
        "fraiseql-server/src/server/routing/admin.rs::Server::mount_base_and_admin_routes",
        Role::Serves(&[Transport::Health, Transport::Playground]),
    ),
    (
        "fraiseql-server/src/server/routing/admin.rs::Server::mount_design_audit",
        Role::Serves(&[Transport::DesignAudit]),
    ),
    (
        "fraiseql-server/src/server/routing/admin.rs::Server::mount_introspection",
        Role::Serves(&[Transport::Introspection]),
    ),
    (
        "fraiseql-server/src/server/routing/admin.rs::Server::mount_jwks_refresh",
        Role::Serves(&[Transport::AdminBearer]),
    ),
    (
        "fraiseql-server/src/server/routing/admin.rs::Server::mount_metrics",
        Role::Serves(&[Transport::Metrics]),
    ),
    (
        "fraiseql-server/src/server/routing/admin.rs::Server::mount_playground",
        Role::Serves(&[Transport::Playground]),
    ),
    (
        "fraiseql-server/src/server/routing/admin.rs::Server::mount_storage_policy_admin",
        Role::Serves(&[Transport::AdminBearer]),
    ),
    (
        "fraiseql-server/src/server/routing/admin.rs::Server::mount_studio_admin_api",
        Role::Serves(&[Transport::AdminBearer]),
    ),
    ("fraiseql-server/src/server/mount_ledger.rs::MountLedger::merge", Role::Composes),
    ("fraiseql-server/src/server/mount_ledger.rs::MountLedger::nest", Role::Composes),
    (
        "fraiseql-server/src/server/routing/admin.rs::Server::mount_subscriptions",
        Role::Serves(&[Transport::Subscriptions]),
    ),
    (
        "fraiseql-server/src/server/routing/auth.rs::Server::behind_session",
        Role::Composes,
    ),
    (
        "fraiseql-server/src/server/routing/auth.rs::Server::mount_auth_routes",
        Role::Serves(&[Transport::AuthFlows, Transport::AuthSession]),
    ),
    (
        "fraiseql-server/src/server/routing/auth.rs::social_router",
        Role::Serves(&[Transport::AuthFlows]),
    ),
    (
        "fraiseql-server/src/server/routing/extensions.rs::Server::add_inbound_routes",
        Role::Serves(&[Transport::InboundWebhook]),
    ),
    (
        "fraiseql-server/src/server/routing/extensions.rs::Server::mount_capability_routes",
        Role::Composes,
    ),
    (
        "fraiseql-server/src/server/routing/extensions.rs::Server::mount_extensions",
        Role::Composes,
    ),
    (
        "fraiseql-server/src/server/routing/extensions.rs::Server::mount_mcp",
        Role::Serves(&[Transport::Mcp]),
    ),
    (
        "fraiseql-server/src/server/routing/extensions.rs::Server::mount_rbac",
        Role::Serves(&[Transport::AdminPrincipal]),
    ),
    (
        "fraiseql-server/src/server/routing/extensions.rs::Server::mount_storage_state",
        Role::Serves(&[Transport::Storage]),
    ),
    (
        "fraiseql-server/src/server/routing/graphql.rs::Server::build_graphql_router",
        Role::Serves(&[Transport::GraphQl]),
    ),
    (
        "fraiseql-server/src/server/routing/middleware.rs::Server::apply_middleware",
        Role::Composes,
    ),
    ("fraiseql-server/src/server/routing/mod.rs::Server::attach_auth", Role::Composes),
    (
        "fraiseql-server/src/server/routing/mod.rs::Server::build_router",
        Role::Composes,
    ),
    (
        "fraiseql-server/src/server/routing/observers.rs::Server::add_observer_routes",
        Role::Serves(&[Transport::AdminOidc]),
    ),
    (
        "fraiseql-server/src/server/routing/observers.rs::mount_observer_runtime_routes",
        Role::Serves(&[Transport::AdminOidc]),
    ),
];

fn table() -> BTreeMap<&'static str, Role> {
    let mut out = BTreeMap::new();
    for (key, role) in MOUNTS {
        assert!(out.insert(*key, *role).is_none(), "`{key}` is classified twice");
    }
    out
}

#[test]
fn every_mount_function_is_classified() {
    let surface = mount_scan::scan();
    let table = table();
    let found: BTreeSet<String> = surface.mounts.iter().map(MountFn::key).collect();
    let unclassified: Vec<&String> =
        found.iter().filter(|k| !table.contains_key(k.as_str())).collect();
    assert!(
        unclassified.is_empty(),
        "these functions add routes to a router but are not in MOUNTS, so no matrix row \
         says which refusals they owe: {unclassified:#?}"
    );
    let stale: Vec<&&str> = table.keys().filter(|k| !found.contains(**k)).collect();
    assert!(
        stale.is_empty(),
        "MOUNTS names functions the scan no longer finds; a stale entry would vouch for \
         a mount nobody checks: {stale:#?}"
    );
}

#[test]
fn a_composing_function_adds_no_route_of_its_own() {
    let table = table();
    let direct: Vec<String> = mount_scan::scan()
        .mounts
        .iter()
        .filter(|m| m.direct && matches!(table.get(m.key().as_str()), Some(Role::Composes)))
        .map(MountFn::key)
        .collect();
    assert!(
        direct.is_empty(),
        "classified as only composing routers, yet they add routes themselves; classify \
         the transport those routes serve: {direct:#?}"
    );
}

#[test]
fn no_route_is_added_to_a_router_after_its_guard() {
    let unguarded: Vec<String> = mount_scan::scan()
        .unguarded
        .iter()
        .map(|u| format!("{}:{} .{}", u.mount.key(), u.line, u.method))
        .collect();
    assert!(
        unguarded.is_empty(),
        "axum's layers wrap only the routes already on a router, so these are served \
         without the guard every other route of their transport has: {unguarded:#?}"
    );
}

#[test]
fn the_scan_reaches_every_crate_that_mounts_routes() {
    let scanned = mount_scan::router_crates();
    let mounting = mount_scan::crates_that_mount_routes();
    let missed: Vec<&String> = mounting.difference(&scanned).collect();
    assert!(
        missed.is_empty(),
        "these crates add routes to a router but the scan does not read them: {missed:?}"
    );
    assert!(
        mounting.contains("fraiseql-server"),
        "the server crate mounts routes; a scan that finds none is reading nothing"
    );
}

/// The transports some mount serves: the matrix's rows. Generated from [`MOUNTS`], so a
/// row exists because a route does. A variant no mount serves is never constructed,
/// which `dead_code` refuses.
fn mounted_transports() -> BTreeSet<Transport> {
    MOUNTS
        .iter()
        .filter_map(|(_, role)| match role {
            Role::Serves(ts) => Some(ts.iter().copied()),
            Role::Composes => None,
        })
        .flatten()
        .collect()
}

#[test]
fn the_rows_include_every_data_transport() {
    let rows = mounted_transports();
    for t in [
        Transport::GraphQl,
        Transport::AsyncOperations,
        Transport::Subscriptions,
        Transport::Rest,
        Transport::Mcp,
        Transport::Storage,
    ] {
        assert!(rows.contains(&t), "{t:?} serves data but has no row: the scan read nothing");
    }
}

// ── The cells: which admission checks each surface applies ──────────────────────────────

/// A surface that accepts or builds a GraphQL document: the data transports above, and the
/// surfaces that are not axum mounts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Surface {
    /// `/graphql`, buffered and `@stream`.
    GraphQl,
    /// `/ws`.
    Subscriptions,
    /// `/operations/v1`: submission now, execution by a worker later.
    AsyncOperations,
    /// `/rest/v1`.
    Rest,
    /// The MCP tool endpoint.
    Mcp,
    /// `/storage/v1`.
    Storage,
    /// Arrow Flight, served by its own listener.
    Flight,
    /// gRPC, the service an embedder builds with `GrpcServiceBuilder` and mounts itself.
    Grpc,
    /// GraphQL a deployed function runs through the server.
    FunctionsBridge,
    /// The query-explain endpoint, which plans a document without executing it.
    Explain,
    /// Introspection, the SDL and JSON exports and the security metadata: the schema as its
    /// caller may see it, which runs no document.
    SchemaRead,
}

const SURFACES: [Surface; 11] = [
    Surface::GraphQl,
    Surface::Subscriptions,
    Surface::AsyncOperations,
    Surface::Rest,
    Surface::Mcp,
    Surface::Storage,
    Surface::Flight,
    Surface::Grpc,
    Surface::FunctionsBridge,
    Surface::Explain,
    Surface::SchemaRead,
];

/// A check a surface owes the documents it runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Check {
    /// Trusted documents: the text is admitted by `trusted_documents::admit`, so a store
    /// that admits registered documents only is enforced.
    TrustedDocuments,
    /// Depth, complexity and alias count by `stages::document_refusal`, the limits
    /// `/graphql` applies.
    StructuralLimits,
    /// The document selects exactly the one root field its route names.
    SingleRootField,
    /// Work that runs after the request that admitted it re-checks the principal first.
    ExecutionRecheck,
    /// A stored result is read through the caller's own request admission.
    ResultRead,
    /// The tenant's cost budgets (per request and per minute) are charged with the
    /// request's estimated cost, by `admission::Tenant::charge` or the seam it wraps.
    TenantCostBudget,
    /// The reads a `before:mutation` hook makes are charged to the request's cost meter:
    /// the work the surface hands the engine runs with the meter in scope.
    HookReadCost,
    /// The reads a function-backed query makes are charged to the request's cost meter,
    /// in the same scope.
    FunctionQueryReadCost,
    /// A read delivered in batches is charged each batch after the first, as the page it
    /// is, to the request's one budget, before the batch is delivered.
    StreamDeliveryCost,
    /// The request's tenant is resolved from its headers by admission (`.tenant` or
    /// `Tenant::of`), the one place the tenancy runtime answers an anonymous request on a
    /// host no tenant is served on.
    HostRouting,
    /// Where the surface validates bearer tokens, an `Authorization` header that is sent but
    /// is not a bearer credential is refused, never read as no credential: the value is
    /// classified by `credential::authorization` or core's `authorization_bytes`.
    MalformedAuthorization,
}

const CHECKS: [Check; 11] = [
    Check::TrustedDocuments,
    Check::StructuralLimits,
    Check::SingleRootField,
    Check::ExecutionRecheck,
    Check::ResultRead,
    Check::TenantCostBudget,
    Check::HookReadCost,
    Check::FunctionQueryReadCost,
    Check::StreamDeliveryCost,
    Check::HostRouting,
    Check::MalformedAuthorization,
];

/// Where a call is made: `function` in `file` (under `crates/`), calling `callee`. A callee
/// is a path suffix (`trusted_documents::admit`) or a method (`.check`).
#[derive(Debug, Clone, Copy)]
struct Site {
    file:     &'static str,
    function: &'static str,
    callee:   &'static str,
}

/// What a surface does for a check.
#[derive(Debug, Clone, Copy)]
enum Cell {
    /// Applied: `site` makes the call (scanned).
    Applied(Site),
    /// Not applied, for the stated reason. With a site, the scan checks the call is absent
    /// there, so applying it fails this test until the cell is updated.
    Different(Option<Site>, &'static str),
    /// The check has no object on this surface, for the stated reason.
    NotApplicable(&'static str),
}

const fn at(file: &'static str, function: &'static str, callee: &'static str) -> Site {
    Site {
        file,
        function,
        callee,
    }
}

const NO_DOCUMENT: &str = "the client sends no GraphQL document";
const AT_REQUEST_TIME: &str = "the document runs within the request that admitted it";
const NO_STORED_RESULT: &str = "no result is stored to be read later";
const ANSWERED_WHOLE: &str = "the result is answered whole, never delivered in batches";

#[allow(clippy::too_many_lines)] // Reason: the matrix is one table; splitting it hides a row
fn cell(surface: Surface, check: Check) -> Cell {
    use Cell::{Applied, Different, NotApplicable};
    use Check::{
        ExecutionRecheck, FunctionQueryReadCost, HookReadCost, HostRouting, MalformedAuthorization,
        ResultRead, SingleRootField, StreamDeliveryCost, StructuralLimits, TenantCostBudget,
        TrustedDocuments,
    };

    // The auth layer every data transport is mounted behind (`Server::attach_auth`).
    const OIDC_LAYER: &str = "fraiseql-server/src/middleware/oidc_auth.rs";

    const STAGES: &str = "fraiseql-server/src/routes/graphql/handler/stages.rs";
    const WS: &str = "fraiseql-server/src/routes/subscriptions.rs";
    const ASYNC: &str = "fraiseql-server/src/routes/async_operations.rs";
    const WORKER: &str = "fraiseql-server/src/async_operations/worker.rs";
    const FLIGHT: &str = "fraiseql-server/src/arrow/policy_seam.rs";
    const EXPLAIN: &str = "fraiseql-server/src/routes/api/query.rs";

    match surface {
        Surface::GraphQl => match check {
            // A deployment without [auth] reads no Authorization.
            MalformedAuthorization => {
                Applied(at(OIDC_LAYER, "extract_bearer_or_cookie", "credential::authorization"))
            },
            // An `@stream` response resolves its own, in `handle_sse`: pinned by
            // `an_sse_response_resolves_its_tenant_through_admission`.
            HostRouting => Applied(at(
                "fraiseql-server/src/routes/graphql/handler.rs",
                "execute_admitted",
                ".tenant",
            )),
            TrustedDocuments => Applied(at(STAGES, "resolve_document", "trusted_documents::admit")),
            StructuralLimits => Applied(at(STAGES, "validate_request", "document_refusal")),
            SingleRootField => {
                NotApplicable("a request names what it runs; no route names an operation to match")
            },
            // Each batch runs as the principal its re-check identified.
            ExecutionRecheck => Applied(at(
                "fraiseql-server/src/routes/graphql/handler/sse.rs",
                "batch_step",
                ".recheck",
            )),
            ResultRead => NotApplicable(NO_STORED_RESULT),
            TenantCostBudget => Applied(at(
                "fraiseql-server/src/routes/graphql/handler.rs",
                "execute_admitted",
                ".charge",
            )),
            // A `@defer` or nested `@stream` delivery runs here too; a root `@stream`'s batches
            // run in the meter `handle_sse` seeds for them, which `run_batch` scopes.
            HookReadCost | FunctionQueryReadCost => Applied(at(
                "fraiseql-server/src/routes/graphql/handler.rs",
                "execute_admitted",
                "dispatch::admitted_request_read_meter",
            )),
            // A root `@stream`'s continuation batches; a `@defer` or nested `@stream`
            // delivery is answered whole and charged at admission.
            StreamDeliveryCost => Applied(at(
                "fraiseql-server/src/routes/graphql/handler/sse.rs",
                "run_batch",
                ".charge_batch",
            )),
        },
        Surface::Subscriptions => match check {
            // A deployment without [auth] reads no Authorization.
            MalformedAuthorization => {
                Applied(at(OIDC_LAYER, "extract_bearer_or_cookie", "credential::authorization"))
            },
            HostRouting => Applied(at(WS, "admit_upgrade", "Tenant::of")),
            TrustedDocuments => {
                Applied(at(WS, "handle_client_message", "trusted_documents::admit"))
            },
            StructuralLimits => Applied(at(WS, "handle_client_message", "document_refusal")),
            SingleRootField => {
                Applied(at(WS, "handle_client_message", "extract_subscription_root"))
            },
            // The re-checks run inside `tokio::select!`, which the scan does not read; the
            // connection's one principal and its guard are bound where it is admitted.
            ExecutionRecheck => Applied(at(WS, "subscription_handler", "StreamPrincipal::new")),
            ResultRead => NotApplicable(NO_STORED_RESULT),
            TenantCostBudget => Applied(at(WS, "admit_subscription", ".charge")),
            HookReadCost => NotApplicable("a subscription runs no write, so no hook reads"),
            FunctionQueryReadCost => {
                NotApplicable("a function backs a query root only, and a subscription selects none")
            },
            StreamDeliveryCost => NotApplicable(
                "a subscription delivers one event per change, not the batches of one read",
            ),
        },
        Surface::AsyncOperations => match check {
            // A deployment without [auth] reads no Authorization.
            MalformedAuthorization => {
                Applied(at(OIDC_LAYER, "extract_bearer_or_cookie", "credential::authorization"))
            },
            // A result is read through the same resolution (`lookup_tenant`).
            HostRouting => Applied(at(ASYNC, "submit", ".tenant")),
            TrustedDocuments => Applied(at(ASYNC, "submit", "trusted_documents::admit")),
            StructuralLimits => Applied(at(ASYNC, "submit", "document_refusal")),
            // Introspection fields count as root fields: beside the operation they are a
            // second root, and alone they are not the operation.
            SingleRootField => Applied(at(ASYNC, "submit", "selects_only_the_operation")),
            ExecutionRecheck => Applied(at(WORKER, "execute_claimed", "readmit_stored_caller")),
            // A poll is mounted behind the deployment's auth layer, whose revocation check
            // `mount_authz_tests::async_operations_revocation` holds it to.
            ResultRead => Applied(at(ASYNC, "lookup_tenant", "admission::identify")),
            TenantCostBudget => Applied(at(ASYNC, "submit", ".charge")),
            // The operation runs in the worker, which charges its hooks' and its functions'
            // reads as they run.
            HookReadCost | FunctionQueryReadCost => {
                Applied(at(WORKER, "execute_claimed", "dispatch::admitted_request_read_meter"))
            },
            StreamDeliveryCost => NotApplicable(
                "the operation's result is produced whole and stored, never delivered in batches",
            ),
        },
        Surface::Rest => match check {
            // A deployment without [auth] reads no Authorization.
            MalformedAuthorization => {
                Applied(at(OIDC_LAYER, "extract_bearer_or_cookie", "credential::authorization"))
            },
            HostRouting => Applied(at(
                "fraiseql-server/src/routes/rest/router/mod.rs",
                "from_request_parts",
                ".tenant",
            )),
            TrustedDocuments | StructuralLimits | SingleRootField => NotApplicable(
                "the client sends no GraphQL document: a read resolves its root without one \
                 and a write calls its mutation by name; page size, response bytes, cost \
                 and the embedding depth bound it",
            ),
            // Each frame of an open `/stream` is checked, and the stream planned again as the
            // reader the check identified, before the frame is rendered.
            ExecutionRecheck => Applied(at(
                "fraiseql-server/src/routes/rest/resumable_stream.rs",
                "served_frames",
                ".replan",
            )),
            ResultRead => NotApplicable(NO_STORED_RESULT),
            // Every REST handler is built with the meter, and lends it with the request
            // budget: a read, a write, a bulk write, an export and an exact count are each
            // charged their score before the database is asked. A `?search=` read is charged as
            // the read it filters.
            TenantCostBudget => Applied(at(
                "fraiseql-server/src/routes/rest/router/mod.rs",
                "handler",
                ".with_cost_meter",
            )),
            FunctionQueryReadCost => NotApplicable(
                "no REST route runs a function-backed query: deriving the resources skips each \
                 one (rest::resource::tests::a_function_backed_query_is_skipped_and_reported)",
            ),
            // Every REST handler runs in a scope holding the meter its handler charges.
            HookReadCost => Applied(at(
                "fraiseql-server/src/routes/rest/router/mod.rs",
                "rest_post_handler",
                ".request_reads",
            )),
            // NDJSON, CSV and XLSX all read through `export_rows`; an XLSX workbook is built
            // before it is sent, so its refused batch answers a status instead.
            StreamDeliveryCost => Applied(at(
                "fraiseql-server/src/routes/rest/streaming/helpers.rs",
                "export_rows",
                "stream_cost::charged_per_batch",
            )),
        },
        Surface::Mcp => match check {
            // Under `require_auth`, and without it wherever a validator is configured. A
            // deployment without [auth] reads no Authorization.
            MalformedAuthorization => Applied(at(
                "fraiseql-server/src/mcp/http.rs",
                "malformed_authorization",
                "credential::authorization",
            )),
            HostRouting => {
                Applied(at("fraiseql-server/src/mcp/handler.rs", "call_tool_from", ".tenant"))
            },
            TrustedDocuments | SingleRootField => NotApplicable(
                "the server builds each document from the tool name and its declared \
                 arguments; the client sends no GraphQL text",
            ),
            StructuralLimits => NotApplicable(
                "the generator fixes alias count, root count and depth; the cost the \
                 argument values steer is bounded by the page size and the executor's \
                 per-request cost cap, not by document_refusal",
            ),
            ExecutionRecheck => NotApplicable(AT_REQUEST_TIME),
            ResultRead => NotApplicable(NO_STORED_RESULT),
            TenantCostBudget => {
                Applied(at("fraiseql-server/src/mcp/handler.rs", "call_tool_from", ".charge"))
            },
            HookReadCost | FunctionQueryReadCost => Applied(at(
                "fraiseql-server/src/mcp/handler.rs",
                "call_tool_from",
                "dispatch::tenant_cost_meter",
            )),
            StreamDeliveryCost => NotApplicable(ANSWERED_WHOLE),
        },
        Surface::Storage => match check {
            MalformedAuthorization => Applied(at(
                "fraiseql-server/src/server/routing/extensions.rs",
                "identify_storage_caller",
                "credential::authorization",
            )),
            HostRouting => Applied(at(
                "fraiseql-server/src/server/routing/extensions.rs",
                "admit_storage_request",
                ".tenant",
            )),
            TrustedDocuments | StructuralLimits | SingleRootField | ExecutionRecheck => {
                NotApplicable(NO_DOCUMENT)
            },
            ResultRead => NotApplicable(NO_STORED_RESULT),
            TenantCostBudget => {
                NotApplicable("an object request has no query cost; the storage quota bounds it")
            },
            HookReadCost | FunctionQueryReadCost | StreamDeliveryCost => NotApplicable(NO_DOCUMENT),
        },
        Surface::Flight => match check {
            MalformedAuthorization => Applied(at(
                "fraiseql-arrow/src/flight_server/auth.rs",
                "extract_session_token",
                "authorization_bytes",
            )),
            // Pinned by `flights_tenant_is_resolved_from_its_session_alone`.
            HostRouting => Different(
                Some(at(FLIGHT, "execute_with_security", ".tenant")),
                "a Flight call is authenticated by its session and resolves its tenant from \
                 that alone, through `Tenant::of` with no headers: it names no host, and the \
                 host rule, which is for anonymous requests, never applies to it",
            ),
            TrustedDocuments => {
                Applied(at(FLIGHT, "execute_with_security", "trusted_documents::admit"))
            },
            StructuralLimits => Applied(at(FLIGHT, "execute_with_security", "document_refusal")),
            SingleRootField => NotApplicable(
                "a ticket or message names what it runs; no route names an operation to match",
            ),
            // Each request an open exchange carries is admitted again.
            ExecutionRecheck => Applied(at(
                "fraiseql-arrow/src/flight_server/handlers/do_exchange.rs",
                "handle",
                ".admit_principal",
            )),
            ResultRead => NotApplicable(NO_STORED_RESULT),
            TenantCostBudget => Applied(at(FLIGHT, "execute_with_security", ".charge")),
            HookReadCost | FunctionQueryReadCost => Applied(at(
                FLIGHT,
                "execute_with_security",
                "dispatch::admitted_request_read_meter",
            )),
            // `flights_graphql_ticket_is_executed_whole_before_it_streams` pins it.
            StreamDeliveryCost => NotApplicable(
                "a GraphQL ticket is executed whole, and charged at admission as its \
                 document, before its first batch is sent",
            ),
        },
        Surface::Grpc => match check {
            // A deployment without [auth] reads no Authorization.
            MalformedAuthorization => Applied(at(
                "fraiseql-server/src/routes/grpc/mod.rs",
                "authenticate",
                "credential::authorization",
            )),
            // The refusal, in `GrpcServiceBuilder::build` and `handle_request`, is pinned by
            // `tenancy_runtime::*` in `tests/grpc_transport_e2e_test.rs`.
            HostRouting => Different(
                Some(at("fraiseql-server/src/routes/grpc/mod.rs", "handle_request", ".tenant")),
                "the gRPC service dispatches no tenants: it serves the one executor it is built \
                 with and never resolves a tenant from `:authority`, so it is refused at build \
                 for a deployment that runs the tenancy runtime, and a call is refused once the \
                 registry it was lent serves tenants",
            ),
            TrustedDocuments | StructuralLimits | SingleRootField => NotApplicable(
                "the client sends no GraphQL document: a call names its method, which the \
                 descriptor maps to one query or mutation; the compiled page ceiling, \
                 response bytes and cost bound it",
            ),
            // A server stream is one statement, opened before its first message.
            ExecutionRecheck => NotApplicable(
                "the one statement a call runs, streamed or not, runs within the request \
                 that admitted it",
            ),
            ResultRead => NotApplicable(NO_STORED_RESULT),
            // Each call's budget carries the meter of the authenticated principal's tenant,
            // which admission's `Admitter` lends, and every method charges it before the
            // database is asked: a read and a stream their read's score, once, and a
            // mutation its write score.
            TenantCostBudget => Applied(at(
                "fraiseql-server/src/routes/grpc/mod.rs",
                "handle_request",
                ".call_cost_meter",
            )),
            FunctionQueryReadCost => NotApplicable(
                "no call runs a function-backed query: the descriptor registers no method for \
                 one (grpc::tests::a_function_backed_query_registers_no_grpc_method)",
            ),
            // The call's one meter, which its budget charges too.
            HookReadCost => Applied(at(
                "fraiseql-server/src/routes/grpc/mod.rs",
                "handle_request",
                "RequestReadMeter::from_meter",
            )),
            StreamDeliveryCost => Applied(at(
                "fraiseql-server/src/routes/grpc/streaming.rs",
                "build_streaming_body",
                "stream_cost::charged_per_batch",
            )),
        },
        Surface::FunctionsBridge => match check {
            MalformedAuthorization => NotApplicable(
                "a function's GraphQL runs in process under its stored identity; no \
                 Authorization header is sent",
            ),
            HostRouting => NotApplicable(
                "a function's queries run in the tenant its stored identity or triggering \
                 write names; no client host is read",
            ),
            TrustedDocuments => {
                NotApplicable("the document is the deployed function's code, not a client's text")
            },
            StructuralLimits => NotApplicable(
                "the document is written into the deployed function; a cap would limit \
                 deployed code, not callers",
            ),
            SingleRootField => {
                NotApplicable("the function's code names what it runs; no route names an operation")
            },
            // A replayed dispatch admits its stored caller again, identity included.
            ExecutionRecheck => Applied(at(
                "fraiseql-server/src/function_dispatch.rs",
                "replayed_caller",
                "readmit_stored_caller",
            )),
            ResultRead => NotApplicable(NO_STORED_RESULT),
            // Charged to the triggering tenant, under the job's actor class.
            TenantCostBudget => Applied(at(
                "fraiseql-server/src/query_bridge.rs",
                "execute_query",
                "dispatch::charge_tenant_cost",
            )),
            HookReadCost | FunctionQueryReadCost => Applied(at(
                "fraiseql-server/src/query_bridge.rs",
                "execute_query",
                "dispatch::registry_admitted_request_read_meter",
            )),
            StreamDeliveryCost => NotApplicable(ANSWERED_WHOLE),
        },
        Surface::Explain => match check {
            MalformedAuthorization => Applied(at(
                "fraiseql-server/src/middleware/auth.rs",
                "bearer_auth_middleware",
                "credential::authorization",
            )),
            HostRouting => NotApplicable(
                "an operator surface behind the admin read token: it plans against the \
                 default schema and runs nothing for a tenant",
            ),
            TrustedDocuments => Different(
                Some(at(EXPLAIN, "explain_handler", "trusted_documents::admit")),
                "an operator surface behind the admin read token, outside the trusted-document \
                 policy: it plans an operator's text and runs none",
            ),
            StructuralLimits => Different(
                Some(at(EXPLAIN, "explain_handler", "document_refusal")),
                "the limits are measured for the report, not applied",
            ),
            SingleRootField => {
                NotApplicable("a request names what it plans; no route names an operation")
            },
            ExecutionRecheck
            | TenantCostBudget
            | HookReadCost
            | FunctionQueryReadCost
            | StreamDeliveryCost => NotApplicable("the document is planned, never executed"),
            ResultRead => NotApplicable(NO_STORED_RESULT),
        },
        Surface::SchemaRead => match check {
            HostRouting => Applied(at(
                "fraiseql-server/src/routes/api/schema.rs",
                "resolved_caller",
                ".tenant",
            )),
            MalformedAuthorization => Applied(at(
                "fraiseql-server/src/middleware/oidc_auth.rs",
                "extract_bearer_or_cookie",
                "credential::authorization",
            )),
            TrustedDocuments
            | StructuralLimits
            | SingleRootField
            | ExecutionRecheck
            | TenantCostBudget
            | HookReadCost
            | FunctionQueryReadCost
            | StreamDeliveryCost => NotApplicable(
                "a schema read runs no document: it answers the schema's declarations",
            ),
            ResultRead => NotApplicable(NO_STORED_RESULT),
        },
    }
}

/// The surface a mounted transport is, for the transports that take or build a document.
const fn surface_of(transport: Transport) -> Option<Surface> {
    match transport {
        Transport::GraphQl => Some(Surface::GraphQl),
        Transport::AsyncOperations => Some(Surface::AsyncOperations),
        Transport::Subscriptions => Some(Surface::Subscriptions),
        Transport::Rest => Some(Surface::Rest),
        Transport::Mcp => Some(Surface::Mcp),
        Transport::Storage => Some(Surface::Storage),
        Transport::Introspection => Some(Surface::SchemaRead),
        Transport::AdminBearer
        | Transport::AdminPrincipal
        | Transport::AdminOidc
        | Transport::AdminDual
        | Transport::Scim
        | Transport::DesignAudit
        | Transport::Metrics
        | Transport::Playground
        | Transport::AuthFlows
        | Transport::AuthSession
        | Transport::InboundWebhook
        | Transport::Health => None,
    }
}

/// The calls `function` in `file` makes: each path call's segments joined by `::`, and each
/// method call as `.name`. Closures and async blocks inside it count; test modules do not.
fn calls_in(file: &str, function: &str) -> Vec<String> {
    use syn::visit::Visit;

    struct Finder<'a> {
        function: &'a str,
        bodies:   Vec<syn::Block>,
    }
    impl<'ast> Visit<'ast> for Finder<'_> {
        fn visit_item_mod(&mut self, m: &'ast syn::ItemMod) {
            if !mount_scan::is_test_only(&m.attrs) {
                syn::visit::visit_item_mod(self, m);
            }
        }

        fn visit_item_fn(&mut self, f: &'ast syn::ItemFn) {
            if f.sig.ident == self.function {
                self.bodies.push((*f.block).clone());
            }
            syn::visit::visit_item_fn(self, f);
        }

        fn visit_impl_item_fn(&mut self, f: &'ast syn::ImplItemFn) {
            if f.sig.ident == self.function {
                self.bodies.push(f.block.clone());
            }
            syn::visit::visit_impl_item_fn(self, f);
        }
    }
    struct Calls(Vec<String>);
    impl<'ast> Visit<'ast> for Calls {
        fn visit_expr_call(&mut self, call: &'ast syn::ExprCall) {
            if let syn::Expr::Path(p) = &*call.func {
                let path: Vec<String> =
                    p.path.segments.iter().map(|s| s.ident.to_string()).collect();
                self.0.push(path.join("::"));
            }
            syn::visit::visit_expr_call(self, call);
        }

        fn visit_expr_method_call(&mut self, call: &'ast syn::ExprMethodCall) {
            self.0.push(format!(".{}", call.method));
            syn::visit::visit_expr_method_call(self, call);
        }
    }

    let path = mount_scan::crates_dir().join(file);
    let src = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("a cell names {}, which cannot be read: {e}", path.display()));
    let parsed = syn::parse_file(&src).unwrap_or_else(|e| panic!("parse {file}: {e}"));
    let mut finder = Finder {
        function,
        bodies: Vec::new(),
    };
    finder.visit_file(&parsed);
    assert_eq!(
        finder.bodies.len(),
        1,
        "a cell names `{function}` in {file}, which defines it {} times; a cell must name \
         one function",
        finder.bodies.len()
    );
    let mut calls = Calls(Vec::new());
    calls.visit_block(&finder.bodies[0]);
    calls.0
}

/// Whether `calls` includes `callee`: a method by name, or a path call ending in its segments.
fn makes_call(calls: &[String], callee: &str) -> bool {
    if callee.starts_with('.') {
        return calls.iter().any(|c| c == callee);
    }
    let want: Vec<&str> = callee.split("::").collect();
    calls.iter().any(|c| {
        let got: Vec<&str> = c.split("::").collect();
        got.len() >= want.len() && got[got.len() - want.len()..] == want[..]
    })
}

#[test]
fn every_document_transport_has_a_column() {
    for t in mounted_transports() {
        if let Some(s) = surface_of(t) {
            assert!(SURFACES.contains(&s), "{t:?} maps to {s:?}, which has no column");
        }
    }
}

#[test]
fn each_applied_cell_makes_its_call_and_each_different_cell_does_not() {
    let mut wrong = Vec::new();
    for surface in SURFACES {
        for check in CHECKS {
            let (site, expected) = match cell(surface, check) {
                Cell::Applied(site) => (site, true),
                Cell::Different(Some(site), _) => (site, false),
                Cell::Different(None, _) | Cell::NotApplicable(_) => continue,
            };
            let made = makes_call(&calls_in(site.file, site.function), site.callee);
            if made != expected {
                wrong.push(format!(
                    "{surface:?} × {check:?}: the cell says {} calls {} {}, but it {}",
                    site.function,
                    site.callee,
                    if expected {
                        "(applied)"
                    } else {
                        "nowhere (different)"
                    },
                    if made { "does" } else { "does not" },
                ));
            }
        }
    }
    assert!(wrong.is_empty(), "the matrix disagrees with the code: {wrong:#?}");
}

/// Where `calls` first includes `callee`, as [`makes_call`] matches it.
fn first_call(calls: &[String], callee: &str) -> Option<usize> {
    (0..calls.len()).find(|&i| makes_call(&calls[i..=i], callee))
}

/// Each surface that scores a document against the tenant's schema looks the tenant's
/// executor up before it asks the structural limits: `(surface, file, function, the
/// lookup, the limits)`. A request refused both for its tenant and for its document gets
/// the tenant refusal.
const TENANT_BEFORE_LIMITS: &[(Surface, &str, &str, &str, &str)] = &[
    (
        Surface::GraphQl,
        "fraiseql-server/src/routes/graphql/handler.rs",
        "execute_admitted",
        ".executor",
        "stages::validate_request",
    ),
    (
        Surface::GraphQl,
        "fraiseql-server/src/routes/graphql/handler/sse.rs",
        "handle_sse",
        ".executor",
        "stages::validate_request",
    ),
    (
        Surface::AsyncOperations,
        "fraiseql-server/src/routes/async_operations.rs",
        "submit",
        ".executor",
        "document_refusal",
    ),
    (
        Surface::Subscriptions,
        "fraiseql-server/src/routes/subscriptions.rs",
        "handle_client_message",
        "tenant_executor",
        "document_refusal",
    ),
    (
        Surface::Flight,
        "fraiseql-server/src/arrow/policy_seam.rs",
        "execute_with_security",
        ".executor",
        "stages::document_refusal",
    ),
];

#[test]
fn each_surface_looks_the_tenant_up_before_the_structural_limits() {
    let mut wrong = Vec::new();
    for &(surface, file, function, lookup, limits) in TENANT_BEFORE_LIMITS {
        assert!(
            matches!(cell(surface, Check::StructuralLimits), Cell::Applied(_)),
            "{surface:?} applies the structural limits"
        );
        let calls = calls_in(file, function);
        match (first_call(&calls, lookup), first_call(&calls, limits)) {
            (Some(l), Some(g)) if l < g => {},
            (l, g) => wrong.push(format!(
                "{surface:?}: {function} calls {lookup} at {l:?} and {limits} at {g:?}"
            )),
        }
    }
    assert!(wrong.is_empty(), "the tenant is not looked up first: {wrong:#?}");
}

/// An incremental delivery is planned against the tenant's executor: `handle_sse` looks it
/// up before it plans a `@stream` or a `@defer`, so a request refused both for its tenant
/// and for its placement gets the tenant refusal (pinned by
/// `a_request_refused_for_its_tenant_and_its_stream_gets_the_tenant_refusal`).
#[test]
fn an_incremental_delivery_is_planned_after_the_tenant_is_looked_up() {
    let calls = calls_in("fraiseql-server/src/routes/graphql/handler/sse.rs", "handle_sse");
    let lookup = first_call(&calls, ".executor").expect("the lookup is made");
    for planner in ["plan_stream", "plan_defer", "plan_nested_stream"] {
        let planned =
            first_call(&calls, planner).unwrap_or_else(|| panic!("{planner} is called: {calls:?}"));
        assert!(lookup < planned, "{planner} before the lookup: {calls:?}");
    }
}

#[test]
fn the_order_scan_tells_first_from_second() {
    let calls = calls_in("fraiseql-server/src/routes/async_operations.rs", "submit");
    let lookup = first_call(&calls, ".executor").expect("the lookup is made");
    let limits = first_call(&calls, "document_refusal").expect("the limits are asked");
    assert!(lookup < limits, "{calls:?}");
    assert!(first_call(&calls, "admit::trusted_documents").is_none(), "{calls:?}");
}

#[test]
fn the_call_scan_tells_a_call_from_its_absence() {
    let calls =
        calls_in("fraiseql-server/src/routes/graphql/handler/stages.rs", "resolve_document");
    assert!(makes_call(&calls, "trusted_documents::admit"), "{calls:?}");
    assert!(!makes_call(&calls, "document_refusal"), "{calls:?}");
    assert!(!makes_call(&calls, "admit::trusted_documents"), "{calls:?}");
}

#[test]
fn each_cell_that_does_not_apply_its_check_says_why() {
    for surface in SURFACES {
        for check in CHECKS {
            let reason = match cell(surface, check) {
                Cell::Applied(_) => continue,
                Cell::Different(_, reason) | Cell::NotApplicable(reason) => reason,
            };
            assert!(
                reason.split_whitespace().count() >= 3,
                "{surface:?} × {check:?} states no reason: {reason:?}"
            );
        }
    }
}

/// Every surface whose hooks' reads are charged is driven by a test that a write's hook
/// reads in an explicit scope there (`routes::before_mutation::hook_reads_tests`), so a
/// surface added to the column without one, or driven without a cell, fails here.
#[test]
fn every_surface_charging_hook_reads_is_driven() {
    let applied: BTreeSet<String> = SURFACES
        .iter()
        .filter(|surface| matches!(cell(**surface, Check::HookReadCost), Cell::Applied(_)))
        .map(|surface| format!("{surface:?}"))
        .collect();
    let driven: BTreeSet<String> = crate::routes::before_mutation::hook_reads_tests::DRIVEN
        .iter()
        .map(ToString::to_string)
        .collect();
    assert_eq!(applied, driven);
}

/// Every surface whose function-backed queries' reads are charged is driven by a test that
/// such a read moves the tenant's window there (`routes::query_function::reads_tests`), so
/// a surface added to the column without one, or driven without a cell, fails here.
#[test]
fn every_surface_charging_function_query_reads_is_driven() {
    let applied: BTreeSet<String> = SURFACES
        .iter()
        .filter(|surface| matches!(cell(**surface, Check::FunctionQueryReadCost), Cell::Applied(_)))
        .map(|surface| format!("{surface:?}"))
        .collect();
    let driven: BTreeSet<String> = crate::routes::query_function::reads_tests::DRIVEN
        .iter()
        .map(ToString::to_string)
        .collect();
    assert_eq!(applied, driven);
}

/// The tests that drive a batched delivery's charge, by surface: each names its file under
/// `crates/` and its function.
const STREAM_DELIVERY_DRIVERS: [(&str, &str, &str); 5] = [
    (
        "GraphQl",
        "fraiseql-server/src/routes/graphql/handler/stream_cost_tests.rs",
        "each_continuation_batch_is_charged_to_the_window_once",
    ),
    (
        "Rest",
        "fraiseql-server/src/routes/rest/streaming/export_cost_tests.rs",
        "an_ndjson_export_is_charged_each_batch_after_the_first",
    ),
    (
        "Rest",
        "fraiseql-server/src/routes/rest/streaming/export_cost_tests.rs",
        "a_csv_export_is_charged_each_batch_after_the_first",
    ),
    (
        "Rest",
        "fraiseql-server/src/routes/rest/streaming/export_cost_tests.rs",
        "an_xlsx_export_is_charged_each_batch_after_the_first",
    ),
    (
        "Grpc",
        "fraiseql-server/tests/grpc_transport_e2e_test.rs",
        "a_server_stream_is_charged_each_batch_after_the_first",
    ),
];

/// Every surface whose batched deliveries are charged is driven by a test that a
/// delivery's later batches move the tenant's window, which exists where it is named: a
/// surface added to the column without one, or driven without a cell, fails here.
#[test]
fn every_surface_charging_a_batched_delivery_is_driven() {
    let applied: BTreeSet<String> = SURFACES
        .iter()
        .filter(|surface| matches!(cell(**surface, Check::StreamDeliveryCost), Cell::Applied(_)))
        .map(|surface| format!("{surface:?}"))
        .collect();
    let driven: BTreeSet<String> = STREAM_DELIVERY_DRIVERS
        .iter()
        .map(|(surface, ..)| (*surface).to_string())
        .collect();
    assert_eq!(applied, driven);
    for (surface, file, test) in STREAM_DELIVERY_DRIVERS {
        assert!(defines_test(file, test), "{surface}: no test `{test}` in {file}");
    }
}

/// Whether `file`, under `crates/`, defines a function `test` marked as a test
/// (`#[test]` or `#[tokio::test]`), at any depth of its modules.
fn defines_test(file: &str, test: &str) -> bool {
    use syn::visit::Visit;

    struct Finder<'a> {
        test:  &'a str,
        found: bool,
    }
    impl<'ast> Visit<'ast> for Finder<'_> {
        fn visit_item_fn(&mut self, f: &'ast syn::ItemFn) {
            let is_test = f.attrs.iter().any(|attr| {
                let path = attr.path();
                path.is_ident("test")
                    || path.segments.last().is_some_and(|last| last.ident == "test")
            });
            self.found |= is_test && f.sig.ident == self.test;
            syn::visit::visit_item_fn(self, f);
        }
    }

    let path = mount_scan::crates_dir().join(file);
    let src = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("a driver names {}, which cannot be read: {e}", path.display()));
    let parsed = syn::parse_file(&src).unwrap_or_else(|e| panic!("parse {file}: {e}"));
    let mut finder = Finder { test, found: false };
    finder.visit_file(&parsed);
    finder.found
}

/// The driver check is not satisfied by a name alone: a test that does not exist, a name
/// written only in prose, and a helper that is not a test each fail it.
#[test]
fn a_driver_must_name_a_test_the_file_defines() {
    const FILE: &str = "fraiseql-server/src/routes/rest/streaming/export_cost_tests.rs";
    assert!(defines_test(FILE, "an_ndjson_export_is_charged_each_batch_after_the_first"));
    assert!(!defines_test(FILE, "an_ndjson_export_is_charged_per_row"), "no such fn");
    assert!(!defines_test(FILE, "export_cost"), "named in the module's prose only");
    assert!(!defines_test(FILE, "tenant_window_meter"), "a helper, not a test");
}

/// Flight's cell: a GraphQL ticket's document is executed whole before the ticket streams
/// its batches, so there is no later batch to charge.
#[test]
fn flights_graphql_ticket_is_executed_whole_before_it_streams() {
    let calls = calls_in("fraiseql-arrow/src/flight_server/service.rs", "execute_graphql_query");
    let executed = calls.iter().position(|call| call == ".execute_with_security");
    let streamed = calls.iter().position(|call| call == "spawn_flight_data_stream");
    assert!(
        matches!((executed, streamed), (Some(executed), Some(streamed)) if executed < streamed),
        "{calls:?}"
    );
}

/// An `@stream` response is admitted by its own handler, which resolves the tenant as
/// `/graphql` does, so the host rule holds for it too.
#[test]
fn an_sse_response_resolves_its_tenant_through_admission() {
    let calls = calls_in("fraiseql-server/src/routes/graphql/handler/sse.rs", "handle_sse");
    assert!(makes_call(&calls, ".tenant"), "{calls:?}");
}

/// A Flight call resolves its tenant from its session alone: `Tenant::of` is given no
/// headers, so no host reaches the resolver, and the host rule cannot apply to it.
#[test]
fn flights_tenant_is_resolved_from_its_session_alone() {
    let calls = calls_in("fraiseql-server/src/arrow/policy_seam.rs", "execute_with_security");
    assert!(makes_call(&calls, "Tenant::of"), "{calls:?}");
    assert!(makes_call(&calls, "HeaderMap::new"), "{calls:?}");
}
