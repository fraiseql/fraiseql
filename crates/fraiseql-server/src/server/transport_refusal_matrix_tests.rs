//! The transport refusal matrix (#1844): every transport, against the same eight
//! requests, refuses the same way, and records the refusal in the audit trail the same way.
//!
//! The eight requests (columns):
//!
//! 1. no credential;
//! 2. a token whose session was ended (otherwise valid);
//! 3. a valid token of a suspended tenant;
//! 4. a request from a peer over its rate limit, whose forwarded address names another client (a
//!    forwarded address from an untrusted peer is not believed);
//! 5. another tenant: (a) a token of tenant A naming tenant B, (b) A's identical query after B
//!    warmed the cache;
//! 6. a field the caller's scope does not grant;
//! 7. with `[identity.enrichment]` on, a subject the resolver cannot resolve: (a) one it does not
//!    know, (b) any subject while the resolver cannot answer.
//! 8. a credential in another form: (a) an `Authorization` header that is not a bearer credential,
//!    (b) one whose value is not visible ASCII, (c) a token whose session was ended, in the access
//!    cookie alone (answered as ended where the door reads the cookie, and as no credential where
//!    it does not).
//!
//! Each row is a transport, one row per door where a transport has several. A cell is a
//! refusal pinned as measured, a cell pinned in the transport's own suite, `n/a` with its
//! reason, or `pending (held)`. "Not 200" is never an expectation.
//!
//! Each row also holds an audit cell per case: the one refusal record the measured request
//! writes, no record and why, or the test in the transport's own suite that pins it. A
//! process-wide capturing ledger is emptied right before each measured request, so what it
//! holds after is that request's. A request the owner is served writes no refusal record,
//! on every door.
//!
//! The rows are complete by construction. Every router the server mounts is recorded in
//! its mount ledger (`tools/check-mount-ledger.py` keeps every mount site recording), and
//! [`every_mounted_transport_has_a_row`] fails on a recorded transport this table has no
//! row for, and on a row whose transport did not mount. Each driver below iterates the
//! whole table and panics on a cell it has no way to drive, so no expectation sits in
//! the table without an assertion behind it.
//!
//! Differences between transports that still refuse, deliberately not pinned:
//!
//! - REST answers a suspended tenant `503` with the sanitized body and no `Retry-After`; GraphQL,
//!   its event stream and async operations name the suspension and send `Retry-After: 60`.
//! - gRPC words an ended session "Invalid or expired token", where HTTP says the token's session
//!   has ended.
//! - Case 5a is "Access denied" on GraphQL, REST and MCP; async operations name the mismatch.
//! - gRPC refuses a call with no credential before its rate limiter, so a per-address limit never
//!   charges it; HTTP charges such requests.
//!
//! Beside the matrix, a query or mutation only the server's functions call
//! (`expose = "functions"`) is refused as if it were never authored: a server, or a tenant,
//! whose schema has such operations answers every client transport byte for byte as one
//! whose schema does not.
//!
//! The suite lives in the crate for its row-level-security rig: it serves as a role that
//! may not provision the admin plane's tables, with no application pool, which
//! `build_server` (it always opens one) cannot build. Every other rig is built by
//! `build_server`.
//!
//! **Execution engine:** `PostgreSQL` · **Infrastructure:** `DATABASE_URL` ·
//! **Parallelism:** creates and drops `tenant_p1844*`, `p1844rls` and the `p3176` views →
//! run `--test-threads=1`. The DB-less lib runs skip this module by name; the integration
//! leg runs it.
#![allow(clippy::string_slice)] // Reason: test code, a panic fails the test
#![cfg(all(
    feature = "rest",
    feature = "mcp",
    feature = "auth",
    feature = "testing"
))]
#![allow(clippy::unwrap_used, clippy::panic, clippy::print_stderr)] // Reason: test code

use std::{
    collections::BTreeSet,
    sync::{Arc, LazyLock, Mutex},
};

use fraiseql_auth::audit::logger::{AuditEntry, AuditLogger, init_audit_logger};
use fraiseql_cli::commands::compile::{CompileOptions, compile_to_schema};
use fraiseql_core::{
    db::postgres::PostgresAdapter, prelude::DatabaseAdapter as _, schema::CompiledSchema,
};
use fraiseql_test_support::{
    issuer::TestIssuer,
    separated::{SeparatedDatabase, separated_database},
    try_database_url,
};
use reqwest::RequestBuilder;
use serde_json::{Value, json};

use crate::{
    Server,
    server_config::{AsyncOperationsConfig, ServerConfig, StorageSectionConfig},
    testing::mount_ledger::{MountLedger, MountRecord},
    token_revocation::{InMemoryRevocationStore, RevocationStore, TokenRevocationManager},
};

/// The `[auth]` section trusting `issuer`, as a deployment does: by discovery from the
/// issuer. The in-crate twin of `oidc_config` in `tests/common/test_issuer.rs`, which this
/// module cannot reach.
fn oidc_config(issuer: &TestIssuer, required: bool) -> fraiseql_core::security::OidcConfig {
    fraiseql_core::security::OidcConfig {
        issuer: Some(issuer.issuer().to_string()),
        audience: Some(issuer.audience().to_string()),
        required,
        allowed_algorithms: vec!["ES256".to_string()],
        ..fraiseql_core::security::OidcConfig::default()
    }
}

// ── The matrix ────────────────────────────────────────────────────────────────────

/// The seven requests, cases 5 and 7 each split in two.
const CASES: [&str; 12] = [
    "1 no credential",
    "2 a token whose session was ended",
    "3 a valid token of a suspended tenant",
    "4 over the rate limit, a forwarded address from an untrusted peer",
    "5a a token of tenant A naming tenant B",
    "5b A's query after B warmed the cache",
    "6 a field the caller's scope does not grant",
    "7a a subject the identity resolver does not know",
    "7b any subject while the identity resolver cannot answer",
    "8a an Authorization header that is not a bearer credential",
    "8b an Authorization header whose value is not visible ASCII",
    "8c a token whose session was ended, in the access cookie alone",
];

/// What the audit trail holds after a cell's measured request.
#[derive(Debug, Clone, Copy)]
enum Audit {
    /// One refusal record (`success == false`), of this event type, and no other.
    Record(&'static str),
    /// No refusal record, and why.
    None(&'static str),
    /// Pinned in the transport's own suite: `file::module::test`.
    PinnedBy(&'static str),
    /// Not recorded yet.
    Held,
}

/// What a cell expects.
#[derive(Debug, Clone, Copy)]
enum Cell {
    /// This HTTP status, a body carrying these words (`""`: any), and no tenant's rows.
    Status(u16, &'static str),
    /// The call is answered as a tool error carrying these words, and no tenant's rows.
    ToolError(&'static str),
    /// Served with the caller's own tenant's rows only, from a cache the other tenant
    /// warmed, and the cache was hit.
    OwnRowsOnly,
    /// Served `200` without the field the caller's scope does not grant: the door selects
    /// only the fields its caller may read.
    OmittedField,
    /// Pinned in the transport's own suite: `file::module::test`.
    PinnedBy(&'static str),
    /// A Flight call refused with this status code (as `tonic::Code` is debug-printed) and
    /// a message carrying these words (`""`: any), and no rows.
    FlightRefused(&'static str, &'static str),
    /// Does not apply, and why.
    NotApplicable(&'static str),
    /// The transport is held: no request is sent.
    PendingHeld,
}

/// Where a transport is mounted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mounted {
    /// By `build_router`, so recorded in the mount ledger.
    Ledger,
    /// By the embedder, not the server binary.
    Embedder,
    /// On its own listener.
    OwnListener,
    /// Not a network transport.
    NotNetwork,
}

/// The request a row sends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Door {
    GraphqlPost,
    GraphqlStream,
    Rest,
    AsyncSubmit,
    AsyncLookup,
    McpInitialize,
    McpToolsList,
    McpToolCall,
    StorageObject,
    AdminRoles,
    Subscriptions,
    Grpc,
    FunctionBridge,
    ArrowFlight,
}

struct Row {
    transport: &'static str,
    door:      Door,
    mounted:   Mounted,
    cells:     [Cell; 12],
    audit:     [Audit; 12],
}

const SESSION_ENDED: &str = "Token has been revoked";
const NO_CACHE: &str = "this door reads through no shared cache";
const HANDSHAKE: &str =
    "the handshake carries no tenant's data; the tenant is dispatched on the tool call";
const NO_FIELDS: &str = "this door selects no fields: the scope of a field cannot be asked";
/// Why case 5b does not apply to the `/ws` upgrade, the request the subscriptions row sends.
const UPGRADE_READS_NOTHING: &str =
    "the upgrade reads no rows; a subscription's events are not served from the read cache";
/// Why an MCP call is served without a field its caller may not read
/// (`crates/fraiseql-server/src/mcp/executor.rs:152`).
const SELECTS_WHAT_IT_MAY_READ: &str = "nothing is refused: a call selects only the fields its \
                                        caller may read (mcp/executor.rs:152)";

/// The audit event types, as `AuditEventType::as_str` writes them.
const AUTH_FAILURE: Audit = Audit::Record("auth_failure");
const ADMISSION_REFUSED: Audit = Audit::Record("admission_refused");
const AUTHORIZATION_DENIED: Audit = Audit::Record("authorization_denied");
/// The metric the rate limiter counts its refusals in, which `/metrics` must list.
const RATE_LIMIT_METRIC: &str = "fraiseql_rate_limit_rejected_total";
const RATE_LIMITED: Audit = Audit::None(
    "a rate limit's refusal is counted in fraiseql_rate_limit_rejected_total, not recorded",
);
const SERVED: Audit = Audit::None("served: there is no refusal to record");

use Cell::{
    FlightRefused, NotApplicable, OmittedField, OwnRowsOnly, PendingHeld, PinnedBy, Status,
    ToolError,
};

const ROWS: &[Row] = &[
    Row {
        transport: "graphql",
        door:      Door::GraphqlPost,
        mounted:   Mounted::Ledger,
        cells:     [
            Status(401, ""),
            Status(401, SESSION_ENDED),
            Status(503, "suspended"),
            Status(429, ""),
            Status(403, ""),
            OwnRowsOnly,
            Status(403, ""),
            Status(403, DENIED),
            Status(503, UNAVAILABLE),
            Status(401, MALFORMED),
            Status(401, MALFORMED),
            Status(401, COOKIE_READ),
        ],
        audit:     [
            AUTH_FAILURE,
            AUTH_FAILURE,
            ADMISSION_REFUSED,
            RATE_LIMITED,
            ADMISSION_REFUSED,
            SERVED,
            AUTHORIZATION_DENIED,
            AUTH_FAILURE,
            ADMISSION_REFUSED,
            AUTH_FAILURE,
            AUTH_FAILURE,
            AUTH_FAILURE,
        ],
    },
    Row {
        transport: "graphql",
        door:      Door::GraphqlStream,
        mounted:   Mounted::Ledger,
        cells:     [
            Status(401, ""),
            Status(401, SESSION_ENDED),
            Status(503, "suspended"),
            Status(429, ""),
            Status(403, ""),
            OwnRowsOnly,
            Status(403, ""),
            Status(403, DENIED),
            Status(503, UNAVAILABLE),
            Status(401, MALFORMED),
            Status(401, MALFORMED),
            Status(401, COOKIE_READ),
        ],
        audit:     [
            AUTH_FAILURE,
            AUTH_FAILURE,
            ADMISSION_REFUSED,
            RATE_LIMITED,
            ADMISSION_REFUSED,
            SERVED,
            Audit::Held,
            AUTH_FAILURE,
            ADMISSION_REFUSED,
            AUTH_FAILURE,
            AUTH_FAILURE,
            AUTH_FAILURE,
        ],
    },
    Row {
        transport: "rest",
        door:      Door::Rest,
        mounted:   Mounted::Ledger,
        cells:     [
            Status(401, ""),
            Status(401, SESSION_ENDED),
            Status(503, ""),
            Status(429, ""),
            Status(403, ""),
            OwnRowsOnly,
            Status(403, ""),
            Status(403, ""),
            Status(503, ""),
            Status(401, MALFORMED),
            Status(401, MALFORMED),
            Status(401, COOKIE_REFUSED),
        ],
        audit:     [
            AUTH_FAILURE,
            AUTH_FAILURE,
            ADMISSION_REFUSED,
            RATE_LIMITED,
            ADMISSION_REFUSED,
            SERVED,
            Audit::Held,
            AUTH_FAILURE,
            ADMISSION_REFUSED,
            AUTH_FAILURE,
            AUTH_FAILURE,
            AUTH_FAILURE,
        ],
    },
    Row {
        transport: "async-operations",
        door:      Door::AsyncSubmit,
        mounted:   Mounted::Ledger,
        cells:     [
            Status(401, ""),
            Status(401, SESSION_ENDED),
            Status(503, "suspended"),
            Status(429, ""),
            Status(403, ""),
            NotApplicable("a submission answers an id; the rows come back through the lookup"),
            Status(403, DENIED),
            Status(403, DENIED),
            Status(503, UNAVAILABLE),
            Status(401, MALFORMED),
            Status(401, MALFORMED),
            Status(401, COOKIE_READ),
        ],
        audit:     [
            AUTH_FAILURE,
            AUTH_FAILURE,
            ADMISSION_REFUSED,
            RATE_LIMITED,
            ADMISSION_REFUSED,
            Audit::None("a submission answers an id; the rows come back through the lookup"),
            AUTHORIZATION_DENIED,
            AUTH_FAILURE,
            ADMISSION_REFUSED,
            AUTH_FAILURE,
            AUTH_FAILURE,
            AUTH_FAILURE,
        ],
    },
    Row {
        transport: "async-operations",
        door:      Door::AsyncLookup,
        mounted:   Mounted::Ledger,
        cells:     [
            Status(401, ""),
            Status(401, SESSION_ENDED),
            Status(404, ""),
            Status(429, ""),
            Status(404, ""),
            NotApplicable(NO_CACHE),
            NotApplicable(NO_FIELDS),
            NotApplicable(LOOKUP_RESOLVES_NO_SUBJECT),
            NotApplicable(LOOKUP_RESOLVES_NO_SUBJECT),
            Status(401, MALFORMED),
            Status(401, MALFORMED),
            Status(401, COOKIE_READ),
        ],
        audit:     [
            AUTH_FAILURE,
            AUTH_FAILURE,
            ADMISSION_REFUSED,
            RATE_LIMITED,
            ADMISSION_REFUSED,
            Audit::None(NO_CACHE),
            Audit::None(NO_FIELDS),
            Audit::None(LOOKUP_RESOLVES_NO_SUBJECT),
            Audit::None(LOOKUP_RESOLVES_NO_SUBJECT),
            AUTH_FAILURE,
            AUTH_FAILURE,
            AUTH_FAILURE,
        ],
    },
    Row {
        transport: "mcp",
        door:      Door::McpInitialize,
        mounted:   Mounted::Ledger,
        cells:     [
            Status(401, "Authentication required"),
            Status(401, SESSION_ENDED),
            NotApplicable(HANDSHAKE),
            Status(429, ""),
            NotApplicable(HANDSHAKE),
            NotApplicable(HANDSHAKE),
            NotApplicable(HANDSHAKE),
            NotApplicable(ENDPOINT_RESOLVES_NO_SUBJECT),
            NotApplicable(ENDPOINT_RESOLVES_NO_SUBJECT),
            Status(401, MALFORMED),
            Status(401, MALFORMED),
            Status(401, "Authentication required"),
        ],
        audit:     [
            AUTH_FAILURE,
            AUTH_FAILURE,
            Audit::None(HANDSHAKE),
            RATE_LIMITED,
            Audit::None(HANDSHAKE),
            Audit::None(HANDSHAKE),
            Audit::None(HANDSHAKE),
            Audit::None(ENDPOINT_RESOLVES_NO_SUBJECT),
            Audit::None(ENDPOINT_RESOLVES_NO_SUBJECT),
            AUTH_FAILURE,
            AUTH_FAILURE,
            AUTH_FAILURE,
        ],
    },
    Row {
        transport: "mcp",
        door:      Door::McpToolsList,
        mounted:   Mounted::Ledger,
        cells:     [
            Status(401, "Authentication required"),
            Status(401, SESSION_ENDED),
            NotApplicable(HANDSHAKE),
            Status(429, ""),
            NotApplicable(HANDSHAKE),
            NotApplicable(HANDSHAKE),
            NotApplicable(HANDSHAKE),
            NotApplicable(ENDPOINT_RESOLVES_NO_SUBJECT),
            NotApplicable(ENDPOINT_RESOLVES_NO_SUBJECT),
            Status(401, MALFORMED),
            Status(401, MALFORMED),
            Status(401, "Authentication required"),
        ],
        audit:     [
            AUTH_FAILURE,
            AUTH_FAILURE,
            Audit::None(HANDSHAKE),
            RATE_LIMITED,
            Audit::None(HANDSHAKE),
            Audit::None(HANDSHAKE),
            Audit::None(HANDSHAKE),
            Audit::None(ENDPOINT_RESOLVES_NO_SUBJECT),
            Audit::None(ENDPOINT_RESOLVES_NO_SUBJECT),
            AUTH_FAILURE,
            AUTH_FAILURE,
            AUTH_FAILURE,
        ],
    },
    Row {
        transport: "mcp",
        door:      Door::McpToolCall,
        mounted:   Mounted::Ledger,
        cells:     [
            Status(401, "Authentication required"),
            Status(401, SESSION_ENDED),
            ToolError("suspended"),
            Status(429, ""),
            ToolError("Access denied"),
            OwnRowsOnly,
            OmittedField,
            ToolError(DENIED),
            ToolError(UNAVAILABLE),
            Status(401, MALFORMED),
            Status(401, MALFORMED),
            Status(401, "Authentication required"),
        ],
        audit:     [
            AUTH_FAILURE,
            AUTH_FAILURE,
            ADMISSION_REFUSED,
            RATE_LIMITED,
            ADMISSION_REFUSED,
            SERVED,
            Audit::None(SELECTS_WHAT_IT_MAY_READ),
            AUTH_FAILURE,
            ADMISSION_REFUSED,
            AUTH_FAILURE,
            AUTH_FAILURE,
            AUTH_FAILURE,
        ],
    },
    Row {
        transport: "storage",
        door:      Door::StorageObject,
        mounted:   Mounted::Ledger,
        cells:     [
            Status(401, ""),
            Status(401, SESSION_ENDED),
            Status(503, "suspended"),
            Status(429, ""),
            Status(404, ""),
            NotApplicable(NO_CACHE),
            NotApplicable(NO_FIELDS),
            Status(403, DENIED),
            Status(503, UNAVAILABLE),
            Status(401, MALFORMED),
            Status(401, MALFORMED),
            // A token in the access cookie alone is no credential: answered as case 1.
            Status(401, ""),
        ],
        audit:     [
            Audit::Held,
            AUTH_FAILURE,
            ADMISSION_REFUSED,
            RATE_LIMITED,
            ADMISSION_REFUSED,
            Audit::None(NO_CACHE),
            Audit::None(NO_FIELDS),
            AUTH_FAILURE,
            ADMISSION_REFUSED,
            AUTH_FAILURE,
            AUTH_FAILURE,
            // Answered as case 1, so recorded as case 1 is.
            Audit::Held,
        ],
    },
    Row {
        transport: "admin",
        door:      Door::AdminRoles,
        mounted:   Mounted::Ledger,
        cells:     [
            Status(401, ""),
            Status(403, "Invalid token"),
            NotApplicable(TENANT_NAMESPACES),
            Status(429, ""),
            Status(403, "administers a different tenant"),
            NotApplicable(NO_CACHE),
            NotApplicable(NO_FIELDS),
            NotApplicable(ADMIN_RESOLVES_NO_SUBJECT),
            NotApplicable(ADMIN_RESOLVES_NO_SUBJECT),
            Status(401, MALFORMED),
            Status(401, MALFORMED),
            Status(401, "Missing Authorization header"),
        ],
        audit:     [
            AUTH_FAILURE,
            AUTH_FAILURE,
            Audit::None(TENANT_NAMESPACES),
            Audit::None(
                "the admin failure budget's refusal is counted in \
                 fraiseql_rate_limit_rejected_total{scope=\"admin\"}, not recorded",
            ),
            ADMISSION_REFUSED,
            Audit::None(NO_CACHE),
            Audit::None(NO_FIELDS),
            Audit::None(ADMIN_RESOLVES_NO_SUBJECT),
            Audit::None(ADMIN_RESOLVES_NO_SUBJECT),
            AUTH_FAILURE,
            AUTH_FAILURE,
            AUTH_FAILURE,
        ],
    },
    Row {
        transport: "subscriptions",
        door:      Door::Subscriptions,
        mounted:   Mounted::Ledger,
        cells:     [
            Status(401, ""),
            Status(401, SESSION_ENDED),
            Status(503, "suspended"),
            Status(429, ""),
            Status(403, ""),
            NotApplicable(UPGRADE_READS_NOTHING),
            PendingHeld,
            Status(403, ""),
            Status(503, ""),
            Status(401, MALFORMED),
            Status(401, MALFORMED),
            Status(401, COOKIE_REFUSED),
        ],
        audit:     [
            AUTH_FAILURE,
            AUTH_FAILURE,
            ADMISSION_REFUSED,
            RATE_LIMITED,
            ADMISSION_REFUSED,
            Audit::None(UPGRADE_READS_NOTHING),
            Audit::Held,
            AUTH_FAILURE,
            ADMISSION_REFUSED,
            AUTH_FAILURE,
            AUTH_FAILURE,
            AUTH_FAILURE,
        ],
    },
    Row {
        transport: "grpc",
        door:      Door::Grpc,
        mounted:   Mounted::Embedder,
        cells:     [
            PinnedBy("grpc_transport_e2e_test::request_without_token_returns_unauthenticated"),
            PinnedBy(
                "grpc_transport_e2e_test::refusal_cells::\
                 a_token_whose_session_was_ended_is_unauthenticated",
            ),
            PinnedBy(GRPC_REFUSED_UNDER_THE_RUNTIME),
            PinnedBy(
                "grpc_transport_e2e_test::a_spoofed_forwarded_for_does_not_move_the_rate_limit_key",
            ),
            PinnedBy(GRPC_REFUSED_UNDER_THE_RUNTIME),
            PinnedBy(GRPC_REFUSED_UNDER_THE_RUNTIME),
            PendingHeld,
            PinnedBy(GRPC_UNKNOWN_SUBJECT),
            PinnedBy(GRPC_RESOLVER_OUTAGE),
            PinnedBy(GRPC_NOT_A_BEARER),
            PinnedBy(GRPC_NOT_VISIBLE_ASCII),
            NotApplicable(GRPC_READS_NO_COOKIE),
        ],
        audit:     [
            Audit::PinnedBy(
                "grpc_transport_e2e_test::refusal_cells::a_call_with_no_credential_is_recorded",
            ),
            Audit::PinnedBy(
                "grpc_transport_e2e_test::refusal_cells::a_token_whose_session_was_ended_is_recorded",
            ),
            Audit::None(REFUSED_BEFORE_A_PRINCIPAL),
            RATE_LIMITED,
            Audit::None(REFUSED_BEFORE_A_PRINCIPAL),
            Audit::None(REFUSED_BEFORE_A_PRINCIPAL),
            Audit::Held,
            Audit::PinnedBy(GRPC_UNKNOWN_SUBJECT_RECORDED),
            Audit::PinnedBy(GRPC_RESOLVER_OUTAGE_RECORDED),
            Audit::PinnedBy(GRPC_NOT_A_BEARER),
            Audit::PinnedBy(GRPC_NOT_VISIBLE_ASCII),
            Audit::None(GRPC_READS_NO_COOKIE),
        ],
    },
    Row {
        transport: "function-bridge",
        door:      Door::FunctionBridge,
        mounted:   Mounted::NotNetwork,
        cells:     [
            NotApplicable(NO_CALLER_CREDENTIAL),
            NotApplicable(NO_CALLER_CREDENTIAL),
            PinnedBy(
                "tenant_rest_dispatch_e2e_pg::function_writes::\
                 an_unregistered_or_suspended_tenants_function_write_is_refused",
            ),
            NotApplicable(NO_CALLER_ADDRESS),
            PinnedBy(
                "tenant_rest_dispatch_e2e_pg::function_writes::\
                 a_tenant_bound_function_cannot_be_steered_to_another_tenant",
            ),
            NotApplicable(
                "a function reads on its own tenant's executor (5a), and each executor \
                 holds its own cache",
            ),
            PendingHeld,
            NotApplicable(NO_CALLER_CREDENTIAL),
            NotApplicable(NO_CALLER_CREDENTIAL),
            NotApplicable(NO_CALLER_CREDENTIAL),
            NotApplicable(NO_CALLER_CREDENTIAL),
            NotApplicable(NO_CALLER_CREDENTIAL),
        ],
        audit:     [
            Audit::None(NO_CALLER_CREDENTIAL),
            Audit::None(NO_CALLER_CREDENTIAL),
            Audit::PinnedBy(
                "tenant_rest_dispatch_e2e_pg::function_writes::\
                 an_unregistered_or_suspended_tenants_function_write_is_recorded_at_dispatch",
            ),
            Audit::None(NO_CALLER_ADDRESS),
            Audit::None(
                "a tenant-bound function's write runs on its own tenant: nothing is refused \
                 (tenant_rest_dispatch_e2e_pg::function_writes::\
                 a_tenant_bound_function_cannot_be_steered_to_another_tenant)",
            ),
            Audit::None(
                "a function reads on its own tenant's executor (5a), and each executor \
                 holds its own cache",
            ),
            Audit::Held,
            Audit::None(NO_CALLER_CREDENTIAL),
            Audit::None(NO_CALLER_CREDENTIAL),
            Audit::None(NO_CALLER_CREDENTIAL),
            Audit::None(NO_CALLER_CREDENTIAL),
            Audit::None(NO_CALLER_CREDENTIAL),
        ],
    },
    Row {
        transport: "arrow_flight",
        door:      Door::ArrowFlight,
        mounted:   Mounted::OwnListener,
        cells:     [
            FlightRefused("Unauthenticated", ""),
            FlightRefused("Unauthenticated", SESSION_ENDED),
            FlightRefused("Unavailable", "suspended"),
            FlightRefused("ResourceExhausted", ""),
            NotApplicable(FLIGHT_NAMES_NO_TENANT),
            OwnRowsOnly,
            FlightRefused("PermissionDenied", FIELD_NOT_GRANTED),
            FlightRefused("PermissionDenied", DENIED),
            FlightRefused("Unavailable", UNAVAILABLE),
            // The handshake payload is Flight's `Authorization` value.
            FlightRefused("Unauthenticated", FLIGHT_MALFORMED),
            FlightRefused("Unauthenticated", FLIGHT_MALFORMED),
            NotApplicable(FLIGHT_READS_NO_COOKIE),
        ],
        audit:     [
            Audit::PinnedBy(
                "flight_refusal_audit_e2e_pg::each_handshake_refusal_is_recorded_once_naming_its_client",
            ),
            Audit::PinnedBy(
                "flight_refusal_audit_e2e_pg::each_session_refusal_is_recorded_once_naming_its_client",
            ),
            ADMISSION_REFUSED,
            RATE_LIMITED,
            Audit::None(FLIGHT_NAMES_NO_TENANT),
            SERVED,
            Audit::Held,
            AUTH_FAILURE,
            ADMISSION_REFUSED,
            AUTH_FAILURE,
            AUTH_FAILURE,
            Audit::None(FLIGHT_READS_NO_COOKIE),
        ],
    },
];

/// What the Flight handshake answers a payload that is not a bearer credential.
const FLIGHT_MALFORMED: &str = "Invalid authentication format";
const FLIGHT_NAMES_NO_TENANT: &str = "a Flight call names no tenant: the tenant is resolved \
                                      from the session's principal alone, with no request \
                                      hints, so a token of one tenant cannot ask for another";
const TENANT_NAMESPACES: &str = "disjoint tenant namespaces: a tenant administrator's tenant is \
                                 an RBAC UUID, a runtime tenant's key is [A-Za-z0-9_], so \
                                 suspending one cannot name the other";
/// The gRPC service serves the one executor it is built with and dispatches no tenant, so
/// it is not served under the tenancy runtime, the deployment these cases are measured on:
/// there, each call is refused `FAILED_PRECONDITION` before anything is read.
const GRPC_REFUSED_UNDER_THE_RUNTIME: &str = "grpc_transport_e2e_test::tenancy_runtime::\
                                              a_registry_installed_after_the_build_refuses_each_call_before_any_read";
/// Why the refusal above writes no refusal record.
const REFUSED_BEFORE_A_PRINCIPAL: &str = "refused before the principal is resolved, as a \
                                          deployment the service is not built for: logged, \
                                          and no caller's refusal is recorded";
/// The gRPC status codes a [`FlightRefused`] cell may name.
const GRPC_CODES: &[&str] = &[
    "Unauthenticated",
    "PermissionDenied",
    "Unavailable",
    "ResourceExhausted",
    "FailedPrecondition",
    "InvalidArgument",
    "NotFound",
];

/// What a refusal of case 7a and 7b says, and the async submission's of case 6, where the
/// door says it in words.
const DENIED: &str = "Access denied";
/// What a refusal of case 6 says, where the door says it in words.
const FIELD_NOT_GRANTED: &str = "requires a scope you do not have";
const UNAVAILABLE: &str = "Identity resolution temporarily unavailable";
const LOOKUP_RESOLVES_NO_SUBJECT: &str = "a lookup or cancellation executes nothing, so its caller's identity is not resolved: it \
     finds an operation its subject submitted, which the submission resolved";
const ENDPOINT_RESOLVES_NO_SUBJECT: &str = "the endpoint asks only whether the credential names a principal; the subject is resolved \
     on the tool call";
const ADMIN_RESOLVES_NO_SUBJECT: &str =
    "the admin plane takes its own bearer, whose holder is no subject the resolver resolves";
/// gRPC builds its principal in `principal_from_user`, whose cases are pinned in the crate.
const GRPC_UNKNOWN_SUBJECT: &str =
    "src/routes/grpc/tests.rs::principal_production::an_unknown_subject_is_permission_denied";
const GRPC_RESOLVER_OUTAGE: &str =
    "src/routes/grpc/tests.rs::principal_production::a_resolver_outage_is_unavailable_not_denied";
const GRPC_UNKNOWN_SUBJECT_RECORDED: &str =
    "src/routes/grpc/tests.rs::principal_production::an_unknown_subject_is_recorded";
const GRPC_RESOLVER_OUTAGE_RECORDED: &str =
    "src/routes/grpc/tests.rs::principal_production::a_resolver_outage_is_recorded";
/// The words every door refusing an `Authorization` header that is not a bearer credential
/// answers with.
const MALFORMED: &str = "Invalid Authorization header format";
/// What a door that reads the access cookie answers the ended session's token found there.
const COOKIE_READ: &str = SESSION_ENDED;
/// What a door that never reads the access cookie answers a request carrying only it: no
/// credential.
const COOKIE_REFUSED: &str = "Authentication required";
const GRPC_NOT_A_BEARER: &str =
    "grpc_transport_e2e_test::refusal_cells::a_header_that_is_not_a_bearer_credential_is_recorded";
const GRPC_NOT_VISIBLE_ASCII: &str = "grpc_transport_e2e_test::refusal_cells::\
                                      a_header_that_is_not_visible_ascii_is_recorded_as_malformed";
const GRPC_READS_NO_COOKIE: &str =
    "a gRPC call carries its credential in its `authorization` metadata alone, never a cookie";
const FLIGHT_READS_NO_COOKIE: &str =
    "a Flight call carries its session in its `authorization` metadata alone, never a cookie";
const NO_CALLER_CREDENTIAL: &str = "no caller credential: a function runs as its declared identity";
const NO_CALLER_ADDRESS: &str = "no caller address: a function is not a network request";

/// Mounted routers that are not a transport onto tenant data, and why.
const NOT_TRANSPORTS: &[(&str, &str)] = &[
    ("health", "liveness and readiness: no data"),
    ("studio", "the admin dashboard's static shell; its API is the `admin` row"),
    ("security-txt", "a static contact document"),
    ("playground", "an HTML page; its queries go through the `graphql` row"),
    (
        "introspection",
        "its tenant's schema declarations and no rows; the tenant is resolved and refused \
         as `/graphql`'s (routes/api/tests.rs, schema_identity_tests)",
    ),
    (
        "schema-export",
        "its tenant's schema declarations and no rows; the tenant is resolved and refused \
         as `/graphql`'s (routes/api/tests.rs, schema_identity_tests)",
    ),
    (
        "schema-metadata",
        "its tenant's schema declarations and no rows; the tenant is resolved and refused \
         as `/graphql`'s (routes/api/tests.rs, schema_identity_tests)",
    ),
    ("metrics", "process-wide counters behind `metrics_token`, no rows"),
    ("design-audit", "audits of the compiled schema, behind the admin scope, no rows"),
    ("auth", "the flows that issue credentials take none"),
    (
        "auth-account",
        "the caller's own account (`/auth/me`, its sessions, its MFA), no tenant rows",
    ),
    ("scim", "provisioning under its own provisioning token, not a caller's session"),
    ("webhooks", "provider-signed messages, not a caller's credential"),
    (
        "observers",
        "observer configuration behind the auth layer's admin scope, no tenant rows",
    ),
    (
        "identity",
        "the identity-cache admin API, behind the admin bearer: the `admin` row",
    ),
    (
        "inbound_email",
        "the suppression admin API, behind the admin bearer: the `admin` row",
    ),
    ("inbound_webhooks", "its routes are recorded as `webhooks`"),
    ("saml", "the SAML provider admin API, behind the admin gate: the `admin` row"),
];

/// The recorded transports the table has no row for.
fn unrowed(records: &[MountRecord]) -> BTreeSet<&'static str> {
    records
        .iter()
        .map(|record| record.transport)
        .filter(|transport| {
            !ROWS.iter().any(|row| row.transport == *transport)
                && !NOT_TRANSPORTS.iter().any(|(name, _)| name == transport)
        })
        .collect()
}

/// The ledger-mounted rows whose transport the ledger does not hold.
fn unmounted(records: &[MountRecord]) -> BTreeSet<&'static str> {
    ROWS.iter()
        .filter(|row| row.mounted == Mounted::Ledger)
        .map(|row| row.transport)
        .filter(|transport| !records.iter().any(|record| record.transport == *transport))
        .collect()
}

/// A transport the table has never heard of is reported, and so is a row that mounted
/// nowhere: the completeness check can fail.
#[test]
fn a_transport_without_a_row_is_reported() {
    let records = [
        MountRecord::auth_layer("p1844-new-transport"),
        MountRecord::public("health"),
    ];
    assert_eq!(unrowed(&records), BTreeSet::from(["p1844-new-transport"]));
    assert!(unmounted(&records).contains("graphql"));
}

/// Every `n/a` says why, and no row holds a case the admission acceptance names.
#[test]
fn every_cell_that_is_not_a_refusal_says_why() {
    for row in ROWS {
        for (case, cell) in row.cells.iter().enumerate() {
            let at = format!("{} {:?} — case {}", row.transport, row.door, CASES[case]);
            match cell {
                NotApplicable(reason) => assert!(reason.len() > 20, "{at}: n/a without a reason"),
                // Compared with the code a call answers, as `tonic::Code` debug-prints it.
                FlightRefused(code, words) => assert!(
                    GRPC_CODES.contains(code),
                    "{at}: `{code}` is no gRPC status code (refusing with '{words}')"
                ),
                _ => {},
            }
            match row.audit[case] {
                Audit::None(reason) => assert!(reason.len() > 20, "{at}: no record, no reason"),
                Audit::Record(kind) => assert!(
                    !matches!(cell, NotApplicable(_) | OwnRowsOnly | OmittedField),
                    "{at}: a `{kind}` record for a request that is not refused"
                ),
                Audit::PinnedBy(_) | Audit::Held => {},
            }
        }
    }
    // #1643's acceptance: every row answers an ended session (2), a suspended tenant (3), a
    // forwarded address (4) and a subject the resolver cannot resolve (7a, 7b). None holds them.
    for row in ROWS {
        for case in [1, 2, 3, 7, 8] {
            assert!(
                !matches!(row.cells[case], PendingHeld),
                "{} {:?}: case {} is held",
                row.transport,
                row.door,
                CASES[case]
            );
        }
    }
}

/// A rate limit's refusal is recorded nowhere but its metric, so every case-4 cell that
/// records nothing names a metric `/metrics` lists.
#[test]
fn a_rate_limit_cell_names_a_metric_the_server_lists() {
    let metrics = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/routes/metrics.rs"),
    )
    .unwrap();
    assert!(
        metrics.contains(&format!("# TYPE {RATE_LIMIT_METRIC} counter")),
        "`/metrics` lists no `{RATE_LIMIT_METRIC}`"
    );
    let mut checked = 0;
    for row in ROWS {
        if let Audit::None(reason) = row.audit[3] {
            if matches!(row.cells[3], Status(429, _) | PinnedBy(_)) {
                assert!(
                    reason.contains(RATE_LIMIT_METRIC),
                    "{} {:?}: case 4 records nothing and names no metric: {reason}",
                    row.transport,
                    row.door
                );
                checked += 1;
            }
        }
    }
    assert!(checked >= 7, "the rate-limited doors name the metric: {checked}");
}

/// A test another suite holds, named `file::module::test`: an integration test binary under
/// `tests/` by its name, or a test of the crate's lib by its source path, `src/….rs`.
struct Pinned {
    file:    String,
    test:    String,
    modules: Vec<String>,
}

impl Pinned {
    fn parse(path: &str) -> Self {
        let parts: Vec<&str> = path.split("::").collect();
        Self {
            file:    parts[0].to_string(),
            test:    parts[parts.len() - 1].to_string(),
            modules: parts[1..parts.len() - 1].iter().map(ToString::to_string).collect(),
        }
    }

    /// Why the named test does not run, if it does not: its file does not define it, or no
    /// CI leg runs its file (for a lib test, the crate's lib).
    fn missing(&self, crate_dir: &std::path::Path, legs: &str) -> Option<String> {
        let lib = self.file.starts_with("src/");
        let shown = if lib {
            self.file.clone()
        } else {
            format!("{}.rs", self.file)
        };
        let path = if lib {
            crate_dir.join(&self.file)
        } else {
            crate_dir.join("tests").join(&shown)
        };
        let source = match std::fs::read_to_string(path) {
            Ok(source) => source,
            Err(e) => return Some(format!("`{shown}`: {e}")),
        };
        if !source.contains(&format!("async fn {}(", self.test)) {
            return Some(format!("`{shown}` does not define `{}`", self.test));
        }
        if let Some(module) = self.modules.iter().find(|m| !source.contains(&format!("mod {m} {{")))
        {
            return Some(format!("`{shown}` has no `mod {module}`"));
        }
        if lib {
            let run = legs.contains("cargo test -p fraiseql-server --lib");
            return (!run).then(|| "no CI leg runs the crate's lib".to_string());
        }
        let named = format!("--test {}", self.file);
        let run = legs.match_indices(&named).any(|(at, _)| {
            legs[at + named.len()..]
                .chars()
                .next()
                .is_none_or(|next| !(next.is_ascii_alphanumeric() || next == '_'))
        });
        (!run).then(|| format!("no CI leg runs `--test {}`", self.file))
    }
}

/// The tests a row's cells are pinned by in other suites: its status cells' and its
/// audit cells'.
fn pinned_elsewhere(row: &Row) -> Vec<&'static str> {
    let cells = row.cells.iter().filter_map(|cell| match cell {
        PinnedBy(path) => Some(*path),
        _ => None,
    });
    let audit = row.audit.iter().filter_map(|audit| match audit {
        Audit::PinnedBy(path) => Some(*path),
        _ => None,
    });
    cells.chain(audit).collect()
}

/// An audit cell pinned in another suite is checked as a status cell is: the gRPC row's
/// audit pins are among the tests its row is pinned by.
#[test]
fn an_audit_cell_pinned_elsewhere_is_checked() {
    let grpc = ROWS.iter().find(|row| row.transport == "grpc").unwrap();
    let pinned = pinned_elsewhere(grpc);
    for audit in grpc.audit {
        if let Audit::PinnedBy(path) = audit {
            assert!(pinned.contains(&path), "`{path}` is not checked");
        }
    }
    assert!(grpc.audit.iter().any(|audit| matches!(audit, Audit::PinnedBy(_))));
}

/// Every cell pinned in another suite names a test that exists there, in a file a CI
/// leg runs.
#[test]
fn every_cell_pinned_elsewhere_names_a_test_a_leg_runs() {
    let crate_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let legs = std::fs::read_to_string(crate_dir.join("../../.dagger/main.go")).unwrap();
    let mut checked = 0;
    let mut missing = Vec::new();
    for row in ROWS {
        for path in pinned_elsewhere(row) {
            if let Some(why) = Pinned::parse(path).missing(crate_dir, &legs) {
                missing.push(format!("{} {:?}: `{path}`: {why}", row.transport, row.door));
            }
            checked += 1;
        }
    }
    assert!(missing.is_empty(), "pinned elsewhere, and not run:\n{}", missing.join("\n"));
    assert!(checked >= 7, "the gRPC and bridge cells are pinned elsewhere: {checked}");
}

/// The pinned-test check fails on a test no file defines and on a file no leg runs.
#[test]
fn a_pinned_test_that_does_not_run_is_reported() {
    let crate_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let legs = " --test grpc_transport_e2e_test_x ";
    let absent = Pinned::parse("grpc_transport_e2e_test::p1844_no_such_test");
    assert!(absent.missing(crate_dir, legs).unwrap().contains("does not define"));
    let unrun = Pinned::parse("grpc_transport_e2e_test::get_user_returns_single_row");
    let why = unrun.missing(crate_dir, legs).unwrap();
    assert!(why.contains("no CI leg runs"), "{why}");
    // A test of the crate's lib: absent from its source, and in a crate no leg tests.
    let absent =
        Pinned::parse("src/routes/grpc/tests.rs::principal_production::p1643_no_such_test");
    assert!(absent.missing(crate_dir, legs).unwrap().contains("does not define"));
    let unrun = Pinned::parse(GRPC_UNKNOWN_SUBJECT);
    let why = unrun.missing(crate_dir, legs).unwrap();
    assert!(why.contains("no CI leg runs the crate's lib"), "{why}");
}

// ── The deployment ────────────────────────────────────────────────────────────────

const ADMIN: &str = "p1844-admin-token-at-least-32-characters";
const BUCKET: &str = "p1844";
const ACTIVE: &str = "p1844a";
const OTHER: &str = "p1844b";
const SUSPENDED: &str = "p1844c";
/// A tenant registered by one cell, under a schema that maps `app.region` from `x-region`.
const REGIONAL: &str = "p1844r";

const TOML: &str = r#"
[project]
name = "p1844"
version = "1.0.0"
database_target = "postgresql"

[types.Item]
sql_source = "v_p1844_item"
fields.id = { type = "Int" }
fields.marker = { type = "String" }

[queries.items]
return_type = "Item"
return_array = true
sql_source = "v_p1844_item"

[types.Secret]
sql_source = "v_p1844_secret"
fields.id = { type = "Int" }
fields.secret = { type = "String" }

[queries.secrets]
return_type = "Secret"
return_array = true
sql_source = "v_p1844_secret"

[[security.role_definitions]]
name = "secret-reader"
scopes = ["read:secret"]

# The matrix reads each door's own refusal record, so none may be withheld: one test refuses
# far more requests from one client than the default count records in a window.
[security.enterprise]
audit_refusals_per_window = 10000

[rest]
enabled = true
path = "/rest/v1"

[mcp]
enabled = true
transport = "http"
path = "/mcp"
require_auth = true

[[session_variables.variables]]
name = "app.region"
source = "header"
header = "x-default-region"

[tenancy]
mode = "schema"
tenant_claim = "tenant_id"
"#;

/// One table and its view per schema, each row marked with its schema's name, and a
/// secret beside it.
async fn seed(adapter: &PostgresAdapter) {
    for schema in [
        "public".to_string(),
        format!("tenant_{ACTIVE}"),
        format!("tenant_{OTHER}"),
        format!("tenant_{SUSPENDED}"),
    ] {
        if schema == "public" {
            exec(adapter, "DROP VIEW IF EXISTS public.v_p1844_item").await;
            exec(adapter, "DROP TABLE IF EXISTS public.tb_p1844_item").await;
        } else {
            exec(adapter, &format!("DROP SCHEMA IF EXISTS {schema} CASCADE")).await;
            exec(adapter, &format!("CREATE SCHEMA {schema}")).await;
        }
        exec(adapter, &format!("DROP VIEW IF EXISTS {schema}.v_p1844_secret")).await;
        exec(
            adapter,
            &format!(
                "CREATE VIEW {schema}.v_p1844_secret AS SELECT 1 AS id, jsonb_build_object('id', \
                 1, 'secret', 'SECRET-{schema}') AS data"
            ),
        )
        .await;
        exec(adapter, &format!("CREATE TABLE {schema}.tb_p1844_item (id int, marker text)")).await;
        exec(
            adapter,
            &format!("INSERT INTO {schema}.tb_p1844_item VALUES (1, 'ROW-{schema}')"),
        )
        .await;
        exec(
            adapter,
            &format!(
                "CREATE VIEW {schema}.v_p1844_item AS SELECT id, jsonb_build_object('id', id, \
                 'marker', marker) AS data FROM {schema}.tb_p1844_item"
            ),
        )
        .await;
    }
}

const RLS_TOML: &str = r#"
[project]
name = "p1844rls"
version = "1.0.0"
database_target = "postgresql"

[types.Item]
sql_source = "p1844rls.v_item"
fields.id = { type = "Int" }
fields.marker = { type = "String" }

[queries.items]
return_type = "Item"
return_array = true
sql_source = "p1844rls.v_item"

[rest]
enabled = true
path = "/rest/v1"

[mcp]
enabled = true
transport = "http"
path = "/mcp"
require_auth = true

[security]
multi_tenant = true

[security.rls]
enabled = true

# The matrix reads each door's own refusal record, so none may be withheld: one test refuses
# far more requests from one client than the default count records in a window.
[security.enterprise]
audit_refusals_per_window = 10000

[[session_variables.variables]]
claim = "tenant_id"
name = "app.tenant_id"
source = "jwt"
"#;

/// Both tenants' rows in one table under a policy on `app.tenant_id`, read as a role that
/// cannot skip policies. Returns that role's URL.
async fn seed_rls(adapter: &PostgresAdapter, url: &str) -> String {
    for sql in [
        "DROP SCHEMA IF EXISTS p1844rls CASCADE",
        "CREATE SCHEMA p1844rls",
        "CREATE TABLE p1844rls.tb_item (id int PRIMARY KEY, tenant_id text NOT NULL, marker text)",
        "INSERT INTO p1844rls.tb_item VALUES (1, 'p1844a', 'ROW-tenant_p1844a'), \
         (2, 'p1844b', 'ROW-tenant_p1844b')",
        "ALTER TABLE p1844rls.tb_item ENABLE ROW LEVEL SECURITY",
        "ALTER TABLE p1844rls.tb_item FORCE ROW LEVEL SECURITY",
        "CREATE POLICY p ON p1844rls.tb_item USING \
         (tenant_id = NULLIF(current_setting('app.tenant_id', true), ''))",
        "CREATE VIEW p1844rls.v_item WITH (security_invoker = true) AS SELECT id, \
         jsonb_build_object('id', id, 'marker', marker) AS data FROM p1844rls.tb_item",
        "DO $$ BEGIN IF NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'p1844_app') THEN \
         CREATE ROLE p1844_app LOGIN PASSWORD 'p1844'; END IF; END $$",
        "GRANT USAGE ON SCHEMA p1844rls TO p1844_app",
        "GRANT SELECT ON ALL TABLES IN SCHEMA p1844rls TO p1844_app",
    ] {
        exec(adapter, sql).await;
    }
    let host = url.split_once('@').unwrap().1;
    format!("postgres://p1844_app:p1844@{host}")
}

async fn exec(adapter: &PostgresAdapter, sql: &str) {
    let _: Vec<std::collections::HashMap<String, Value>> =
        adapter.execute_raw_query(sql).await.unwrap_or_else(|e| panic!("{sql}: {e}"));
}

/// The compiled schema, every query cached for five minutes, and `Secret.secret` granted
/// only by `read:secret` (`fraiseql.toml` expresses neither: caching is opted into per
/// query in the compiled schema, and a field's scope is set on it there).
async fn compiled(toml: &str) -> (CompiledSchema, Value) {
    let dir = tempfile::TempDir::new().unwrap();
    let path = dir.path().join("fraiseql.toml");
    std::fs::write(&path, toml).unwrap();
    let (artifact, _) = compile_to_schema(CompileOptions {
        skip_hash: true,
        ..CompileOptions::new(path.to_str().unwrap())
    })
    .await
    .expect("compile");
    let mut value: Value = serde_json::from_str(&artifact.schema.to_json().unwrap()).unwrap();
    for query in value["queries"].as_array_mut().unwrap() {
        query["cache_ttl_seconds"] = json!(300);
    }
    for kind in value["types"].as_array_mut().unwrap() {
        if kind["name"] == "Secret" {
            for field in kind["fields"].as_array_mut().unwrap() {
                if field["name"] == "secret" {
                    field["requires_scope"] = json!("read:secret");
                }
            }
        }
    }
    let json = value.to_string();
    let mut schema = CompiledSchema::from_json(&json, false).unwrap();
    schema.build_indexes();
    (schema, serde_json::from_str(&json).unwrap())
}

/// A private local bucket any authenticated caller may read and write.
fn storage(dir: &std::path::Path) -> std::collections::HashMap<String, StorageSectionConfig> {
    std::collections::HashMap::from([(
        BUCKET.to_string(),
        StorageSectionConfig {
            backend:             "local".to_string(),
            path:                Some(dir.to_string_lossy().into_owned()),
            bucket:              None,
            region:              None,
            endpoint:            None,
            project_id:          None,
            account_name:        None,
            access:              Some("private".to_string()),
            max_object_bytes:    Some(4096),
            allowed_mime_types:  None,
            serve_inline:        None,
            policies:            None,
            upload_ttl_secs:     None,
            transform_presets:   None,
            default_resize_mode: None,
            watermark_font:      None,
            link_functions:      None,
            link_max_secs:       None,
        },
    )])
}

/// A running server.
struct Rig {
    base:     String,
    /// The Arrow Flight endpoint.
    #[cfg(feature = "arrow")]
    flight:   String,
    http:     reqwest::Client,
    issuer:   TestIssuer,
    sessions: Arc<TokenRevocationManager>,
    ledger:   MountLedger,
    _dir:     tempfile::TempDir,
    _stop:    tokio::sync::oneshot::Sender<()>,
    /// The engine's database and its control role, for a rig with an application pool:
    /// dropped after the server.
    _db:      Option<SeparatedDatabase>,
}

/// `config` on `db`: the engine logs in as its engine role, and `[control.database]` names
/// a variable of `db`'s own holding the control role's URL. The admin token keeps its
/// tenant credentials in schema `fraiseql_control`, which only that role may reach.
fn on_separated(db: &SeparatedDatabase, config: ServerConfig) -> ServerConfig {
    let url_env = format!("FRAISEQL_TEST_CONTROL_URL_{}", db.engine_role().to_uppercase());
    std::env::set_var(&url_env, db.control_url());
    ServerConfig {
        database_url: db.engine_url(),
        control: crate::server_config::ControlServerConfig {
            database: Some(crate::server_config::ControlDatabaseConfig::new(url_env)),
        },
        ..config
    }
}

/// Which deployment a rig serves.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Shape {
    /// Schema-mode runtime tenancy, with `ACTIVE`, `OTHER` and a suspended `SUSPENDED`,
    /// storage, async operations and the admin plane.
    Tenants,
    /// As `Tenants`, under a per-address rate limit.
    RateLimited,
    /// One schema under row-level security, its reads cached across tenants.
    SharedCache,
    /// As `Tenants`, with `[identity.enrichment]` on: the resolver knows every subject but
    /// [`UNKNOWN_SUBJECT`], and cannot answer for [`OUTAGE_SUBJECT`].
    Enriched,
}

/// The subject the identity resolver does not know (case 7a).
const UNKNOWN_SUBJECT: &str = "u-p1643-unknown";
/// The subject the identity resolver cannot answer for (case 7b): its source raises.
const OUTAGE_SUBJECT: &str = "u-p1643-outage";

/// The identity source of the enriched rig: every subject belongs to `p1643`, but
/// [`UNKNOWN_SUBJECT`], whom it does not know, and [`OUTAGE_SUBJECT`], for whom it raises
/// as a source that is down does.
async fn seed_enrichment(adapter: &PostgresAdapter) {
    exec(
        adapter,
        &format!(
            "CREATE OR REPLACE FUNCTION public.p1643_org(subject text) RETURNS SETOF text \
             LANGUAGE plpgsql STABLE AS $$ BEGIN IF subject = '{OUTAGE_SUBJECT}' THEN RAISE \
             EXCEPTION 'p1643: the identity source is down'; END IF; IF subject <> \
             '{UNKNOWN_SUBJECT}' THEN RETURN NEXT 'p1643'; END IF; END $$"
        ),
    )
    .await;
}

async fn rig(shape: Shape) -> Option<Rig> {
    let rls = shape == Shape::SharedCache;
    // The RLS rig has no application pool, so no control pool either; every other rig
    // runs its engine as a role of its own, which owns the database and seeds it.
    let separated = if rls {
        None
    } else {
        Some(separated_database("transport_matrix").await?)
    };
    let url = match &separated {
        Some(db) => db.engine_url(),
        None => try_database_url()?,
    };
    LazyLock::force(&LEDGER);
    let admin = PostgresAdapter::new(&url).await.unwrap();
    seed(&admin).await;
    let served_url = if rls {
        seed_rls(&admin, &url).await
    } else {
        url.clone()
    };
    let (schema, schema_json) = compiled(if rls { RLS_TOML } else { TOML }).await;
    let dir = tempfile::tempdir().unwrap();
    let issuer = TestIssuer::start().await;
    let store: Arc<dyn RevocationStore> = Arc::new(InMemoryRevocationStore::new());
    let sessions = Arc::new(TokenRevocationManager::new(store, false, false, 86_400));
    let mut config = ServerConfig {
        cors_enabled: false,
        database_url: served_url.clone(),
        auth: Some(oidc_config(&issuer, true)),
        admin_api_enabled: true,
        admin_token: Some(ADMIN.to_string()),
        enable_graphql_incremental: true,
        cache_enabled: rls,
        ..ServerConfig::default()
    };
    if let Some(db) = &separated {
        config = on_separated(db, config);
    }
    // Every rig is served as the binary serves, so Arrow Flight listens too, on a port of
    // its own, and reads through the same cache as every other door.
    let any_port: std::net::SocketAddr = "127.0.0.1:0".parse().unwrap();
    config.bind_addr = any_port;
    #[cfg(feature = "arrow")]
    {
        config.flight_bind_addr = any_port;
        // Read when the Flight service is built.
        std::env::set_var("FLIGHT_SESSION_SECRET", "p1643-transport-matrix-flight-session-secret");
    }
    if !rls {
        config.tenancy.runtime.enabled = true;
        // The rig's requests are sent to 127.0.0.1, which the default tenant answers on.
        config.tenancy.runtime.default_hosts = vec!["127.0.0.1".to_string()];
        config.storage = storage(dir.path());
        config.async_operations = Some(AsyncOperationsConfig {
            operations: vec!["items".to_string(), "secrets".to_string()],
            workers: 1,
            poll_interval_ms: 100,
            ..AsyncOperationsConfig::default()
        });
    }
    if shape == Shape::Enriched {
        seed_enrichment(&admin).await;
        config.identity = serde_json::from_value(json!({
            "enrichment": {
                "enabled": true,
                "query": "SELECT org FROM public.p1643_org($sub) AS source(org)",
                "map": { "org": "org" },
            }
        }))
        .expect("[identity.enrichment]");
    }
    if shape == Shape::RateLimited {
        config.rate_limiting = Some(crate::middleware::ServerRateLimitingConfig {
            policy: fraiseql_core::schema::RateLimitingSecurityConfig {
                enabled: true,
                requests_per_second: 1,
                burst_size: 2,
                ..fraiseql_core::schema::RateLimitingSecurityConfig::default()
            },
            ..crate::middleware::ServerRateLimitingConfig::default()
        });
    }
    let server = if rls {
        // The RLS role may not provision the admin plane's tables, so that rig has no
        // application pool. `build_server` always opens one, so this rig is built here, in
        // the crate, over an adapter of its own.
        let adapter = Arc::new(PostgresAdapter::new(&served_url).await.unwrap());
        // The engine is the one `Server::new` builds. Flight is built from parts over this
        // adapter, from the same inputs `build_server` passes; a server given no parts starts
        // no Flight.
        #[cfg(feature = "arrow")]
        let parts = crate::arrow::FlightParts::over_postgres(
            Arc::clone(&adapter),
            fraiseql_arrow::FlightSessionSecret::from_env()
                .expect("the rig sets the Flight session secret"),
            config.flight_upload_tables.clone(),
            config.flight_views.clone(),
        );
        Box::pin(Server::new_inner(
            config,
            schema.into(),
            adapter,
            None::<sqlx::PgPool>.into(),
            fraiseql_guard::deployment::Deployment::current(),
            fraiseql_core::runtime::Executor::with_config,
            #[cfg(feature = "arrow")]
            Some(parts),
        ))
        .await
        .expect("the RLS rig builds")
    } else {
        // Storage, async operations and the tenant executor factory come from `config`.
        Box::pin(crate::build_server(config, schema.into()))
            .await
            .expect("the server builds")
    }
    .with_revocation_manager(Arc::clone(&sessions));
    let ledger = server.mount_ledger();
    let (stop, rx) = tokio::sync::oneshot::channel::<()>();
    let within = std::time::Duration::from_secs(10);
    let bound = server.bound_addresses();
    tokio::spawn(async move {
        server
            .serve_with_shutdown(async {
                let _ = rx.await;
            })
            .await
    });
    let http = bound.http_within(within).await.expect("HTTP binds a port within 10s");
    let base = format!("http://{http}");
    #[cfg(feature = "arrow")]
    let flight = {
        let flight = bound.flight_within(within).await.expect("Flight binds a port within 10s");
        format!("http://{flight}")
    };
    let rig = Rig {
        base,
        #[cfg(feature = "arrow")]
        flight,
        http: reqwest::Client::new(),
        issuer,
        sessions,
        ledger,
        _dir: dir,
        _stop: stop,
        _db: separated,
    };
    if !rls {
        for key in [ACTIVE, OTHER, SUSPENDED] {
            rig.under_the_limit(shape).await;
            let (status, body) = rig
                .send(rig.http.put(rig.url(&format!("/api/v1/admin/tenants/{key}"))).bearer_auth(ADMIN).json(
                    &json!({ "schema": schema_json, "connection": { "connection_string": url } }),
                ))
                .await;
            assert!(status < 300, "register {key}: {status} {body}");
        }
        rig.under_the_limit(shape).await;
        let (status, body) = rig
            .send(
                rig.http
                    .post(rig.url(&format!("/api/v1/admin/tenants/{SUSPENDED}/suspend")))
                    .bearer_auth(ADMIN),
            )
            .await;
        assert!(status < 300, "suspend: {status} {body}");
    }
    Some(rig)
}

impl Rig {
    /// On the rate-limited rig, wait for the bucket to refill (one request a second, a
    /// burst of two), so the next request is under the limit.
    async fn under_the_limit(&self, shape: Shape) {
        if shape == Shape::RateLimited {
            tokio::time::sleep(std::time::Duration::from_millis(2_100)).await;
        }
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base)
    }

    /// A token of `sub`, bound to `tenant`.
    fn token(&self, sub: &str, tenant: &str) -> String {
        self.issuer.mint(&self.issuer.claims().set("sub", sub).set("tenant_id", tenant))
    }

    async fn send(&self, request: RequestBuilder) -> (u16, String) {
        let response = request.send().await.unwrap();
        (response.status().as_u16(), response.text().await.unwrap_or_default())
    }
}

// ── The audit trail, captured ─────────────────────────────────────────────────────

/// An [`AuditLogger`] that keeps what it is given. The global logger is set once per
/// process, so every rig installs this one instance before its server starts.
struct Ledger {
    entries: Mutex<Vec<AuditEntry>>,
}

impl AuditLogger for Ledger {
    fn log_entry(&self, entry: AuditEntry) {
        self.entries.lock().unwrap().push(entry);
    }
}

static LEDGER: LazyLock<Arc<Ledger>> = LazyLock::new(|| {
    let ledger = Arc::new(Ledger {
        entries: Mutex::new(Vec::new()),
    });
    init_audit_logger(ledger.clone());
    ledger
});

/// Empty the ledger: what it holds next is the next request's.
fn drain() {
    LEDGER.entries.lock().unwrap().clear();
}

/// The refusal records written since the last [`drain`].
fn refusals() -> Vec<AuditEntry> {
    LEDGER
        .entries
        .lock()
        .unwrap()
        .iter()
        .filter(|entry| !entry.success)
        .cloned()
        .collect()
}

/// Check what the ledger holds against `row`'s audit cell for `case`, which `naming`'s
/// tenants a record must name; a mismatch is pushed onto `failures`.
fn check_audit(row: &Row, case: usize, naming: &[&str], failures: &mut Vec<String>) {
    let at = format!("{} {:?} — case {}", row.transport, row.door, CASES[case]);
    let records = refusals();
    let kinds: Vec<&str> = records.iter().map(|record| record.event_type.as_str()).collect();
    match row.audit[case] {
        Audit::Record(kind) => {
            if kinds != [kind] {
                failures
                    .push(format!("{at}: want one `{kind}` record, the ledger holds {kinds:?}"));
                return;
            }
            let context = records[0].context.as_deref().unwrap_or_default();
            for tenant in naming.iter().filter(|tenant| !context.contains(*tenant)) {
                failures.push(format!("{at}: the record does not name `{tenant}`: {context:?}"));
            }
        },
        Audit::None(_) => {
            if !kinds.is_empty() {
                failures.push(format!("{at}: want no record, the ledger holds {kinds:?}"));
            }
        },
        Audit::PinnedBy(_) | Audit::Held => {},
    }
}

/// A request the owner is served writes no refusal record.
fn check_served(row: &Row, failures: &mut Vec<String>) {
    let kinds: Vec<&str> = refusals().iter().map(|record| record.event_type.as_str()).collect();
    if !kinds.is_empty() {
        failures.push(format!(
            "{} {:?}: the owner was served, and the ledger holds {kinds:?}",
            row.transport, row.door
        ));
    }
}

/// Fail on every audit mismatch at once.
fn assert_no_failures(failures: &[String]) {
    assert!(failures.is_empty(), "{} audit cells:\n{}", failures.len(), failures.join("\n"));
}

// ── Doors ─────────────────────────────────────────────────────────────────────────

/// Who sends a request: a credential and the tenant it names, if any.
#[derive(Clone, Copy)]
struct Caller<'a> {
    token: Option<&'a str>,
    hint:  Option<&'a str>,
    /// Where the request carries `token`.
    form:  Form,
}

/// Where a request carries its credential.
#[derive(Clone, Copy, Debug)]
enum Form {
    /// `Authorization: Bearer <token>`.
    Bearer,
    /// `Authorization: <token>`, the whole value as given.
    Header,
    /// The access cookie alone, `__Host-access_token=<token>`.
    Cookie,
}

const ITEMS: &str = "{ items { id marker } }";

fn with(request: RequestBuilder, caller: Caller<'_>) -> RequestBuilder {
    let request = match (caller.token, caller.form) {
        (Some(token), Form::Bearer) => request.bearer_auth(token),
        (Some(token), Form::Header) => request.header("authorization", token),
        (Some(token), Form::Cookie) => {
            request.header("cookie", format!("__Host-access_token={token}"))
        },
        (None, _) => request,
    };
    match caller.hint {
        Some(hint) => request.header("X-Tenant-ID", hint),
        None => request,
    }
}

fn mcp_post(rig: &Rig, caller: Caller<'_>, body: &Value, session: Option<&str>) -> RequestBuilder {
    let request = with(rig.http.post(rig.url("/mcp")), caller)
        .header("accept", "application/json, text/event-stream")
        .json(body);
    match session {
        Some(session) => request.header("mcp-session-id", session),
        None => request,
    }
}

fn mcp_initialize() -> Value {
    json!({"jsonrpc":"2.0","id":0,"method":"initialize","params":{
        "protocolVersion":"2025-03-26","capabilities":{},
        "clientInfo":{"name":"p1844","version":"0"}}})
}

/// The `/ws` upgrade a client opens a subscription connection with: answered `101` when
/// admitted, and refused before it becomes a socket otherwise.
fn upgrade(rig: &Rig) -> RequestBuilder {
    rig.http
        .get(rig.url("/ws"))
        .header("connection", "upgrade")
        .header("upgrade", "websocket")
        .header("sec-websocket-version", "13")
        .header("sec-websocket-key", "dGhlIHNhbXBsZSBub25jZQ==")
        .header("sec-websocket-protocol", "graphql-transport-ws")
}

/// The answer to `door` from `caller`, reading `items`.
async fn answer(rig: &Rig, door: Door, caller: Caller<'_>, target: &str) -> (u16, String) {
    answer_reading(rig, door, caller, target, Root::Items).await
}

/// The root a reading door reads.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Root {
    /// `items`, every field of which the owner may read.
    Items,
    /// `secrets`, whose `secret` field only `read:secret` grants.
    Secrets,
}

impl Root {
    const fn name(self) -> &'static str {
        match self {
            Self::Items => "items",
            Self::Secrets => "secrets",
        }
    }

    const fn selection(self) -> &'static str {
        match self {
            Self::Items => "id marker",
            Self::Secrets => "id secret",
        }
    }
}

/// The answer to `door` from `caller`, reading `root`. An MCP list or call opens its
/// session first when the endpoint admits the caller, and is sent without one when it
/// does not. The ledger is emptied right before the request measured.
async fn answer_reading(
    rig: &Rig,
    door: Door,
    caller: Caller<'_>,
    target: &str,
    root: Root,
) -> (u16, String) {
    let (name, selection) = (root.name(), root.selection());
    let query = format!("{{ {name} {{ {selection} }} }}");
    let request = match door {
        Door::GraphqlPost => {
            with(rig.http.post(rig.url("/graphql")), caller).json(&json!({ "query": query }))
        },
        Door::GraphqlStream => with(rig.http.post(rig.url("/graphql")), caller)
            .header("accept", "text/event-stream")
            .json(&json!({
                "query": format!("{{ {name} @stream(initialCount: 0) {{ {selection} }} }}")
            })),
        Door::Rest => {
            let path = match root {
                Root::Items => "/rest/v1/items".to_string(),
                Root::Secrets => "/rest/v1/secrets?select=id,secret".to_string(),
            };
            with(rig.http.get(rig.url(&path)), caller)
        },
        Door::AsyncSubmit => {
            with(rig.http.post(rig.url(&format!("/operations/v1/{name}"))), caller)
                .json(&json!({ "query": query }))
        },
        Door::AsyncLookup => {
            with(rig.http.get(rig.url(&format!("/operations/v1/{target}"))), caller)
        },
        Door::StorageObject => {
            with(rig.http.get(rig.url(&format!("/storage/v1/object/{BUCKET}/{target}"))), caller)
        },
        Door::AdminRoles => with(rig.http.get(rig.url("/api/roles")), caller),
        Door::Subscriptions => with(upgrade(rig), caller),
        Door::McpInitialize => mcp_post(rig, caller, &mcp_initialize(), None),
        Door::McpToolsList | Door::McpToolCall => {
            let body = if door == Door::McpToolsList {
                json!({"jsonrpc":"2.0","id":1,"method":"tools/list","params":{}})
            } else {
                json!({"jsonrpc":"2.0","id":2,"method":"tools/call",
                       "params":{"name":name,"arguments":{}}})
            };
            let opened = mcp_post(rig, caller, &mcp_initialize(), None).send().await.unwrap();
            let session = opened
                .headers()
                .get("mcp-session-id")
                .and_then(|v| v.to_str().ok())
                .map(ToString::to_string);
            match session {
                Some(session) => {
                    let initialized = json!({"jsonrpc":"2.0","method":"notifications/initialized"});
                    let _ = mcp_post(rig, caller, &initialized, Some(&session)).send().await;
                    mcp_post(rig, caller, &body, Some(&session))
                },
                None => mcp_post(rig, caller, &body, None),
            }
        },
        Door::Grpc | Door::FunctionBridge | Door::ArrowFlight => {
            panic!("{door:?} is not driven over HTTP")
        },
    };
    drain();
    rig.send(request).await
}

/// Assert `cell` of `row` against `answer`.
fn assert_cell(row: &Row, case: usize, cell: Cell, (status, body): &(u16, String)) {
    let at = format!("{} {:?} — case {}", row.transport, row.door, CASES[case]);
    assert!(!body.contains("ROW-"), "{at}: refused, yet carried rows: {status} {body}");
    match cell {
        Status(want, words) => {
            assert_eq!(*status, want, "{at}: {body}");
            assert!(body.contains(words), "{at}: {status} without '{words}': {body}");
        },
        ToolError(words) => {
            assert_eq!(*status, 200, "{at}: {body}");
            assert!(body.contains("\"isError\":true"), "{at}: not a tool error: {body}");
            assert!(body.contains(words), "{at}: tool error without '{words}': {body}");
        },
        OmittedField => {
            assert_eq!(*status, 200, "{at}: {body}");
            assert!(body.contains("\"isError\":false"), "{at}: not served: {body}");
            assert!(body.contains("\\\"id\\\":1"), "{at}: served without its rows: {body}");
            assert!(!body.contains("\\\"secret\\\""), "{at}: the field was selected: {body}");
        },
        other => panic!("{at}: {other:?} is not a refusal to assert here"),
    }
}

/// What the owner, `ACTIVE`'s caller, reads through a door: its tenant's row, or its
/// stored object. `None` for a door whose answer is not the resource itself.
const fn owner_reads(door: Door) -> Option<&'static str> {
    match door {
        Door::GraphqlPost | Door::GraphqlStream | Door::Rest | Door::McpToolCall => {
            Some("ROW-tenant_p1844a")
        },
        Door::StorageObject => Some("owned"),
        _ => None,
    }
}

/// Whether a cell is one this file drives.
const fn driven(cell: Cell) -> bool {
    matches!(cell, Status(..) | ToolError(_) | OwnRowsOnly | OmittedField)
}

// ── The cells ─────────────────────────────────────────────────────────────────────

/// Every transport the server mounts has a row, and every row of a mounted transport
/// mounted.
#[tokio::test]
async fn every_mounted_transport_has_a_row() {
    let Some(rig) = Box::pin(rig(Shape::Tenants)).await else {
        return;
    };
    let records = rig.ledger.records();
    assert!(!records.is_empty(), "the server built its router without recording a mount");
    assert_eq!(unrowed(&records), BTreeSet::new(), "mounted with no row in the matrix");
    assert_eq!(unmounted(&records), BTreeSet::new(), "a row whose transport did not mount");
}

/// Cases 1, 2, 3 and 5a, on every row the tenant deployment drives except the admin
/// plane's, which refuses its own credentials (below), each refusal recorded as its audit
/// cell says. The owner's requests, served first, record no refusal.
#[tokio::test]
async fn cases_1_2_3_and_5a_refuse_on_every_transport() {
    let Some(rig) = Box::pin(rig(Shape::Tenants)).await else {
        return;
    };
    let own = rig.token("u-active", ACTIVE);
    // The owner's subject in every tenant, so a refusal is the tenant's, never the
    // subject's.
    let other = rig.token("u-active", OTHER);
    let suspended = rig.token("u-active", SUSPENDED);
    let ended = rig.token("u-ended", ACTIVE);
    let not_a_bearer = format!("Basic {own}");
    let not_visible_ascii = format!("Bearer {own}\u{f6}");

    // What the doors that address a resource address: an object and an operation of
    // `ACTIVE`'s, each served to its owner first, so a refusal is the case's.
    let (status, body) = rig
        .send(
            rig.http
                .put(rig.url(&format!("/storage/v1/object/{BUCKET}/owned.txt")))
                .bearer_auth(&own)
                .header("content-type", "text/plain")
                .body("owned"),
        )
        .await;
    assert!(status < 300, "the owner's upload: {status} {body}");
    let (status, body) = rig
        .send(
            rig.http
                .post(rig.url("/operations/v1/items"))
                .bearer_auth(&own)
                .json(&json!({ "query": ITEMS })),
        )
        .await;
    assert!(status < 300, "the owner's submission: {status} {body}");
    let operation = serde_json::from_str::<Value>(&body).unwrap()["op_id"]
        .as_str()
        .unwrap()
        .to_string();

    let mut failures = Vec::new();
    let rows = ROWS
        .iter()
        .filter(|row| row.mounted == Mounted::Ledger && row.door != Door::AdminRoles);
    for row in rows.clone() {
        let target = match row.door {
            Door::StorageObject => "owned.txt",
            Door::AsyncLookup => operation.as_str(),
            _ => "",
        };
        // The owner is served: the refusals below are the cases', not the door's.
        if !matches!(row.cells[0], PendingHeld) {
            let served = answer(
                &rig,
                row.door,
                Caller {
                    form:  Form::Bearer,
                    token: Some(&own),
                    hint:  None,
                },
                target,
            )
            .await;
            assert!(
                served.0 < 300,
                "{} {:?}: the owner is not served: {served:?}",
                row.transport,
                row.door
            );
            check_served(row, &mut failures);
            if let Some(own_rows) = owner_reads(row.door) {
                assert!(
                    served.1.contains(own_rows) && !served.1.contains("ROW-public"),
                    "{} {:?}: the owner is not served its own rows: {served:?}",
                    row.transport,
                    row.door
                );
            }
        }
    }
    let ended_before = answer(
        &rig,
        Door::GraphqlPost,
        Caller {
            form:  Form::Bearer,
            token: Some(&ended),
            hint:  None,
        },
        "",
    )
    .await;
    assert_eq!(ended_before.0, 200, "the token is served before its session ends");
    rig.sessions.revoke_all_for_user("u-ended").await.unwrap();

    for row in rows {
        let target = match row.door {
            Door::StorageObject => "owned.txt",
            Door::AsyncLookup => operation.as_str(),
            _ => "",
        };
        // 5a: on a door that addresses `ACTIVE`'s resource, the other tenant's own token;
        // elsewhere, `ACTIVE`'s token naming the other tenant.
        let cross = if target.is_empty() {
            Caller {
                form:  Form::Bearer,
                token: Some(&own),
                hint:  Some(OTHER),
            }
        } else {
            Caller {
                form:  Form::Bearer,
                token: Some(&other),
                hint:  None,
            }
        };
        for (case, caller) in [
            (
                0,
                Caller {
                    form:  Form::Bearer,
                    token: None,
                    hint:  None,
                },
            ),
            (
                1,
                Caller {
                    form:  Form::Bearer,
                    token: Some(&ended),
                    hint:  None,
                },
            ),
            (
                2,
                Caller {
                    form:  Form::Bearer,
                    token: Some(&suspended),
                    hint:  None,
                },
            ),
            (4, cross),
            (
                9,
                Caller {
                    form:  Form::Header,
                    token: Some(&not_a_bearer),
                    hint:  None,
                },
            ),
            (
                10,
                Caller {
                    form:  Form::Header,
                    token: Some(&not_visible_ascii),
                    hint:  None,
                },
            ),
            (
                11,
                Caller {
                    form:  Form::Cookie,
                    token: Some(&ended),
                    hint:  None,
                },
            ),
        ] {
            let cell = row.cells[case];
            match cell {
                PendingHeld | NotApplicable(_) => {},
                cell if driven(cell) => {
                    let answer = answer(&rig, row.door, caller, target).await;
                    assert_cell(row, case, cell, &answer);
                    // A door that answers a valid token's ended session names the
                    // principal it names: its tenant is `ACTIVE`'s. A door that never
                    // reads the access cookie admits no token from it, and names none.
                    let ended =
                        matches!(cell, Status(_, SESSION_ENDED) | FlightRefused(_, SESSION_ENDED));
                    let naming: &[&str] = match case {
                        _ if ended => &[ACTIVE],
                        4 => &[ACTIVE, OTHER],
                        _ => &[],
                    };
                    check_audit(row, case, naming, &mut failures);
                },
                other => {
                    panic!("{} {:?} case {case}: no driver for {other:?}", row.transport, row.door)
                },
            }
        }
    }

    // Another tenant's operation is recorded as refused; its answer is the bytes an absent
    // operation is answered, so the record never shows through the response.
    let other_tenant = Caller {
        form:  Form::Bearer,
        token: Some(&other),
        hint:  None,
    };
    let foreign = answer(&rig, Door::AsyncLookup, other_tenant, &operation).await;
    let absent =
        answer(&rig, Door::AsyncLookup, other_tenant, "00000000-0000-4000-8000-000000000000").await;
    assert_eq!(foreign, absent, "another tenant's operation answers unlike an absent one");
    // And another tenant's object: the bytes a key no tenant holds is answered.
    let foreign = answer(&rig, Door::StorageObject, other_tenant, "owned.txt").await;
    let absent = answer(&rig, Door::StorageObject, other_tenant, "never-stored.txt").await;
    assert_eq!(foreign, absent, "another tenant's object answers unlike an absent one");

    // Arrow Flight, on its own listener: the owner is served, then cases 1, 2, 3, 8a and 8b.
    #[cfg(feature = "arrow")]
    {
        flight_serves_the_owner(&rig, &own, &mut failures).await;
        for (case, token) in [
            (0, None),
            (1, Some(ended.as_str())),
            (2, Some(suspended.as_str())),
        ] {
            check_flight(&rig, case, token, &mut failures).await;
        }
        // Cases 8a and 8b: the handshake payload, Flight's `Authorization` value, as given.
        for (case, payload) in [(9, &not_a_bearer), (10, &not_visible_ascii)] {
            check_flight_handshake(&rig, case, payload.as_bytes(), &mut failures).await;
        }
    }
    assert_no_failures(&failures);
}

/// Case 4: over a per-address limit, a request whose forwarded address names another
/// client is still refused, on every transport.
#[tokio::test]
async fn case_4_a_forwarded_address_does_not_lift_the_limit() {
    let Some(rig) = Box::pin(rig(Shape::RateLimited)).await else {
        return;
    };
    let own = rig.token("u-active", ACTIVE);
    let mut failures = Vec::new();
    for row in ROWS.iter().filter(|row| row.mounted == Mounted::Ledger) {
        let cell = row.cells[3];
        match cell {
            PendingHeld | NotApplicable(_) => continue,
            Status(..) => {},
            other => panic!("{} {:?} case 4: no driver for {other:?}", row.transport, row.door),
        }
        let token = if row.door == Door::AdminRoles {
            ADMIN
        } else {
            own.as_str()
        };
        rig.under_the_limit(Shape::RateLimited).await;
        let mut answers = Vec::new();
        for client in 0..5 {
            let forwarded = format!("203.0.113.{client}");
            let caller = Caller {
                form:  Form::Bearer,
                token: Some(token),
                hint:  None,
            };
            drain();
            let answer = match row.door {
                Door::McpToolsList | Door::McpToolCall | Door::McpInitialize => {
                    rig.send(
                        mcp_post(&rig, caller, &mcp_initialize(), None)
                            .header("x-forwarded-for", &forwarded)
                            .header("x-real-ip", &forwarded),
                    )
                    .await
                },
                _ => {
                    let request = match row.door {
                        Door::GraphqlPost | Door::GraphqlStream => {
                            rig.http.post(rig.url("/graphql")).json(&json!({ "query": ITEMS }))
                        },
                        Door::Rest => rig.http.get(rig.url("/rest/v1/items")),
                        Door::AsyncSubmit => rig
                            .http
                            .post(rig.url("/operations/v1/items"))
                            .json(&json!({ "query": ITEMS })),
                        Door::AsyncLookup => rig
                            .http
                            .get(rig.url("/operations/v1/00000000-0000-0000-0000-000000000000")),
                        Door::StorageObject => {
                            rig.http.get(rig.url(&format!("/storage/v1/list/{BUCKET}")))
                        },
                        Door::AdminRoles => rig.http.get(rig.url("/api/roles")),
                        Door::Subscriptions => upgrade(&rig),
                        door => panic!("{door:?} is not driven over HTTP"),
                    };
                    rig.send(
                        with(request, caller)
                            .header("x-forwarded-for", &forwarded)
                            .header("x-real-ip", &forwarded),
                    )
                    .await
                },
            };
            answers.push(answer);
        }
        // The first request is under the limit, so the refusal below is the limit's.
        assert_ne!(answers[0].0, 429, "{} {:?}: refused before the limit", row.transport, row.door);
        assert_cell(row, 3, cell, answers.last().unwrap());
        check_audit(row, 3, &[], &mut failures);
    }
    // Arrow Flight: its calls are charged to their verified caller, so a forwarded address
    // in a call's metadata cannot move them to another budget.
    #[cfg(feature = "arrow")]
    {
        let row = flight_row();
        rig.under_the_limit(Shape::RateLimited).await;
        let flight = &rig.flight;
        let mut answers = Vec::new();
        for client in 0..5 {
            let forwarded = format!("203.0.113.{client}");
            drain();
            answers.push(flight_call(flight, Some(&own), Some(&forwarded), ITEMS).await);
        }
        assert_eq!(answers[0], "1 rows", "arrow_flight: refused before the limit");
        assert_flight(row, 3, row.cells[3], answers.last().unwrap());
        check_audit(row, 3, &[], &mut failures);
    }
    assert_no_failures(&failures);
}

/// Case 5b: one schema under row-level security, its reads cached. Each tenant's
/// identical query after the other warmed the cache answers its own rows only, on every
/// door that reads, and the cache was hit.
#[tokio::test]
async fn case_5b_a_cached_read_serves_only_its_own_tenants_rows() {
    let Some(rig) = Box::pin(rig(Shape::SharedCache)).await else {
        return;
    };
    let tokens = [
        (ACTIVE, rig.token("u-active", ACTIVE)),
        (OTHER, rig.token("u-other", OTHER)),
    ];
    let mut checked = 0;
    let mut failures = Vec::new();
    for row in ROWS.iter().filter(|row| row.mounted == Mounted::Ledger) {
        match row.cells[5] {
            OwnRowsOnly => {},
            PendingHeld | NotApplicable(_) => continue,
            other => panic!("{} {:?} case 5b: no driver for {other:?}", row.transport, row.door),
        }
        for _ in 0..2 {
            for (tenant, token) in &tokens {
                let (status, body) = answer(
                    &rig,
                    row.door,
                    Caller {
                        form:  Form::Bearer,
                        token: Some(token),
                        hint:  None,
                    },
                    "",
                )
                .await;
                let at = format!("{} {:?} as {tenant}", row.transport, row.door);
                assert_eq!(status, 200, "{at}: {body}");
                assert!(
                    body.contains(&format!("ROW-tenant_{tenant}")),
                    "{at}: not its rows: {body}"
                );
                let foreign = tokens.iter().find(|(t, _)| t != tenant).unwrap().0;
                assert!(
                    !body.contains(&format!("ROW-tenant_{foreign}")),
                    "{at}: {foreign}'s rows: {body}"
                );
                check_audit(row, 5, &[], &mut failures);
            }
        }
        checked += 1;
    }
    assert!(checked >= 4, "graphql, its stream, REST and the MCP tool call read: {checked}");
    let (hits, stats) = query_result_hits(&rig).await;
    assert!(hits > 0, "the cache was never hit, so case 5b tested nothing: {stats}");
    // Flight reads the same cache, warmed by every door above. Its hits are counted across
    // its own calls alone, so the doors above cannot answer for it.
    #[cfg(feature = "arrow")]
    {
        let row = flight_row();
        assert!(matches!(row.cells[5], OwnRowsOnly), "arrow_flight case 5b: {:?}", row.cells[5]);
        for _ in 0..2 {
            for (tenant, token) in &tokens {
                drain();
                let markers = flight_markers(&rig.flight, token, ITEMS).await;
                assert_eq!(
                    markers,
                    Ok(vec![format!("ROW-tenant_{tenant}")]),
                    "arrow_flight as {tenant}: its own row only"
                );
                check_audit(row, 5, &[], &mut failures);
            }
        }
        let (after, stats) = query_result_hits(&rig).await;
        assert!(
            after > hits,
            "Flight's reads never hit the cache, so its case 5b tested nothing: {stats}"
        );
    }
    assert_no_failures(&failures);
}

/// The query-result cache's hit count, and the stats it was read from.
async fn query_result_hits(rig: &Rig) -> (u64, String) {
    let (status, stats) = rig
        .send(rig.http.get(rig.url("/api/v1/admin/cache/stats")).bearer_auth(ADMIN))
        .await;
    assert_eq!(status, 200, "{stats}");
    let parsed: Value = serde_json::from_str(&stats).unwrap();
    let hits = parsed["data"]["caches"]
        .as_array()
        .and_then(|caches| caches.iter().find(|cache| cache["cache"] == "query_result"))
        .and_then(|cache| cache["hits"].as_u64())
        .unwrap_or(0);
    (hits, stats)
}

/// Case 6: the owner, who holds no role, asks for `Secret.secret`, which only
/// `read:secret` grants. Every door that selects fields refuses it, as its audit cell says;
/// Flight, served the same root without the field, refuses the field.
#[tokio::test]
async fn case_6_a_field_the_scope_does_not_grant_is_refused() {
    let Some(rig) = Box::pin(rig(Shape::Tenants)).await else {
        return;
    };
    let own = rig.token("u-active", ACTIVE);
    let caller = Caller {
        form:  Form::Bearer,
        token: Some(&own),
        hint:  None,
    };
    let mut failures = Vec::new();
    let mut checked = 0;
    for row in ROWS.iter().filter(|row| row.mounted == Mounted::Ledger) {
        let cell = row.cells[6];
        match cell {
            PendingHeld | NotApplicable(_) => continue,
            cell if driven(cell) => {},
            other => panic!("{} {:?} case 6: no driver for {other:?}", row.transport, row.door),
        }
        let answer = answer_reading(&rig, row.door, caller, "", Root::Secrets).await;
        assert!(
            !answer.1.contains("SECRET-"),
            "{} {:?}: the field was served: {answer:?}",
            row.transport,
            row.door
        );
        assert_cell(row, 6, cell, &answer);
        if row.door == Door::GraphqlPost {
            // The denial's context is the refusal records' shape: quoted fields.
            let records = refusals();
            let context = records.first().and_then(|record| record.context.as_deref());
            let fields = context_fields(context.unwrap_or_default());
            let names: Vec<&str> = fields.iter().map(|(name, _)| name.as_str()).collect();
            assert_eq!(names, ["peer_ip", "tenant", "requested_tenant"], "{records:?}");
        }
        check_audit(row, 6, &[], &mut failures);
        checked += 1;
    }
    assert!(
        checked >= 5,
        "GraphQL, its stream, REST, the async submission and the MCP call select: {checked}"
    );
    #[cfg(feature = "arrow")]
    {
        let row = flight_row();
        let cell @ FlightRefused(..) = row.cells[6] else {
            panic!("arrow_flight case 6: no driver for {:?}", row.cells[6]);
        };
        flight_serves_the_owner(&rig, &own, &mut failures).await;
        // The root is served without the field, so the refusal below is the field's.
        let unscoped = flight_call(&rig.flight, Some(&own), None, "{ secrets { id } }").await;
        assert_eq!(unscoped, "1 rows", "arrow_flight: the root without the field");
        drain();
        let answer = flight_call(&rig.flight, Some(&own), None, "{ secrets { id secret } }").await;
        assert!(!answer.contains("SECRET-"), "arrow_flight: the field was served: {answer}");
        assert_flight(row, 6, cell, &answer);
        check_audit(row, 6, &[], &mut failures);
    }
    assert_no_failures(&failures);
}

/// Cases 7a and 7b: with `[identity.enrichment]` on, a subject the resolver does not know
/// is refused, and so is a subject the resolver cannot answer for, on every transport that
/// resolves its caller's subject, each refusal recorded as its audit cell says. The owner,
/// whom the resolver knows, is served first on each door, so a refusal is the subject's.
#[tokio::test]
async fn case_7_a_subject_the_resolver_cannot_resolve_is_refused_on_every_transport() {
    let Some(rig) = Box::pin(rig(Shape::Enriched)).await else {
        return;
    };
    let own = rig.token("u-active", ACTIVE);
    let unknown = rig.token(UNKNOWN_SUBJECT, ACTIVE);
    let outage = rig.token(OUTAGE_SUBJECT, ACTIVE);
    let (status, body) = rig
        .send(
            rig.http
                .put(rig.url(&format!("/storage/v1/object/{BUCKET}/owned.txt")))
                .bearer_auth(&own)
                .header("content-type", "text/plain")
                .body("owned"),
        )
        .await;
    assert!(status < 300, "the owner's upload: {status} {body}");

    let mut failures = Vec::new();
    let mut measured = 0;
    let rows = ROWS
        .iter()
        .filter(|row| row.mounted == Mounted::Ledger && row.door != Door::AdminRoles);
    for row in rows {
        if !driven(row.cells[7]) && !driven(row.cells[8]) {
            continue;
        }
        let target = if row.door == Door::StorageObject {
            "owned.txt"
        } else {
            ""
        };
        let owner = Caller {
            form:  Form::Bearer,
            token: Some(&own),
            hint:  None,
        };
        let served = answer(&rig, row.door, owner, target).await;
        assert!(
            served.0 < 300,
            "{} {:?}: the owner is not served: {served:?}",
            row.transport,
            row.door
        );
        check_served(row, &mut failures);
        for (case, token) in [(7, &unknown), (8, &outage)] {
            match row.cells[case] {
                PendingHeld | NotApplicable(_) => {},
                cell if driven(cell) => {
                    let caller = Caller {
                        form:  Form::Bearer,
                        token: Some(token),
                        hint:  None,
                    };
                    let answer = answer(&rig, row.door, caller, target).await;
                    assert_cell(row, case, cell, &answer);
                    check_audit(row, case, &[], &mut failures);
                    measured += 1;
                },
                other => {
                    panic!("{} {:?} case {case}: no driver for {other:?}", row.transport, row.door)
                },
            }
        }
    }
    assert!(measured >= 14, "cases 7a and 7b are measured on seven doors: {measured}");
    #[cfg(feature = "arrow")]
    {
        flight_serves_the_owner(&rig, &own, &mut failures).await;
        check_flight(&rig, 7, Some(&unknown), &mut failures).await;
        check_flight(&rig, 8, Some(&outage), &mut failures).await;
    }
    assert_no_failures(&failures);
}

/// A record's context parsed back into its fields, as a reader of the trail would:
/// `name="value"` pairs joined by `; `, each value a JSON string.
fn context_fields(context: &str) -> Vec<(String, String)> {
    let mut fields = Vec::new();
    let mut rest = context;
    while !rest.is_empty() {
        let (name, after) = rest.split_once('=').unwrap();
        let mut values = serde_json::Deserializer::from_str(after).into_iter::<String>();
        let value = values.next().unwrap().unwrap();
        let end = values.byte_offset();
        fields.push((name.to_string(), value));
        rest = after[end..].strip_prefix("; ").unwrap_or(&after[end..]);
    }
    fields
}

/// A refused credential is never written into its record: a token signed by another
/// issuer is refused at the MCP endpoint and recorded as an authentication failure, and no
/// field of the serialized record holds the token or its signature.
#[tokio::test]
async fn a_refusal_record_never_carries_the_credential() {
    let Some(rig) = Box::pin(rig(Shape::Tenants)).await else {
        return;
    };
    let stranger = TestIssuer::start().await;
    let token = stranger.mint(&stranger.claims().set("sub", "u-active").set("tenant_id", ACTIVE));
    let signature = token.rsplit('.').next().unwrap().to_string();
    let caller = Caller {
        form:  Form::Bearer,
        token: Some(&token),
        hint:  None,
    };
    let (status, body) = answer(&rig, Door::McpInitialize, caller, "").await;
    assert_eq!(status, 401, "{body}");
    let records = refusals();
    let kinds: Vec<&str> = records.iter().map(|record| record.event_type.as_str()).collect();
    assert_eq!(kinds, ["auth_failure"], "{records:?}");
    let written = serde_json::to_string(&records).unwrap();
    assert!(!written.contains(&token), "the token is in the record: {written}");
    assert!(
        !written.contains(&signature),
        "the token's signature is in the record: {written}"
    );
}

/// A tenant hint is recorded as one quoted value: a header that names another field in
/// its value adds none. The request is refused for its malformed hint (a `/graphql`
/// validation error), and the record parses back to exactly its three fields, the hint
/// verbatim.
#[tokio::test]
async fn a_tenant_hint_cannot_add_a_field_to_the_record() {
    let Some(rig) = Box::pin(rig(Shape::Tenants)).await else {
        return;
    };
    let own = rig.token("u-active", ACTIVE);
    let hostile = r#"x"; tenant="p1844b"; requested_tenant="y"#;
    let caller = Caller {
        form:  Form::Bearer,
        token: Some(&own),
        hint:  Some(hostile),
    };
    let (status, body) = answer(&rig, Door::GraphqlPost, caller, "").await;
    assert!(
        status == 200 && body.contains("X-Tenant-ID contains invalid characters"),
        "a malformed hint is refused: {status} {body}"
    );
    let records = refusals();
    let [record] = records.as_slice() else {
        panic!("one record for one refusal: {records:?}");
    };
    assert_eq!(record.event_type.as_str(), "admission_refused");
    let fields = context_fields(record.context.as_deref().unwrap());
    let names: Vec<&str> = fields.iter().map(|(name, _)| name.as_str()).collect();
    assert_eq!(names, ["peer_ip", "tenant", "requested_tenant"], "{fields:?}");
    assert_eq!(fields[1].1, ACTIVE);
    assert_eq!(fields[2].1, hostile);
}

/// A resource a caller addresses is its owner's: another subject of the same tenant reads
/// a stored object and an async operation as absent, after the owner was served both.
#[tokio::test]
async fn another_subject_reads_an_owners_resource_as_absent() {
    let Some(rig) = Box::pin(rig(Shape::Tenants)).await else {
        return;
    };
    let owner = rig.token("u-owner", ACTIVE);
    let neighbour = rig.token("u-neighbour", ACTIVE);
    let (status, body) = rig
        .send(
            rig.http
                .put(rig.url(&format!("/storage/v1/object/{BUCKET}/kept.txt")))
                .bearer_auth(&owner)
                .header("content-type", "text/plain")
                .body("kept"),
        )
        .await;
    assert!(status < 300, "the owner's upload: {status} {body}");
    let (status, body) = rig
        .send(
            rig.http
                .post(rig.url("/operations/v1/items"))
                .bearer_auth(&owner)
                .json(&json!({ "query": ITEMS })),
        )
        .await;
    assert!(status < 300, "the owner's submission: {status} {body}");
    let operation = serde_json::from_str::<Value>(&body).unwrap()["op_id"]
        .as_str()
        .unwrap()
        .to_string();
    for (door, target) in [
        (Door::StorageObject, "kept.txt"),
        (Door::AsyncLookup, operation.as_str()),
    ] {
        let served = answer(
            &rig,
            door,
            Caller {
                form:  Form::Bearer,
                token: Some(&owner),
                hint:  None,
            },
            target,
        )
        .await;
        assert!(served.0 < 300, "{door:?}: the owner is not served: {served:?}");
        let (status, body) = answer(
            &rig,
            door,
            Caller {
                form:  Form::Bearer,
                token: Some(&neighbour),
                hint:  None,
            },
            target,
        )
        .await;
        assert_eq!(status, 404, "{door:?}: another subject: {body}");
        assert!(!body.contains("kept") && !body.contains("ROW-"), "{door:?}: {body}");
    }
}

/// Submits `ITEMS` as an async operation of `token`, with `header` set to `value`, and
/// returns its state once it has finished.
async fn run_async_items(rig: &Rig, token: &str, header: &str, value: &str) -> Value {
    let (status, body) = rig
        .send(
            rig.http
                .post(rig.url("/operations/v1/items"))
                .bearer_auth(token)
                .header(header, value)
                .json(&json!({ "query": ITEMS })),
        )
        .await;
    assert!(status < 300, "submission with {header}: {status} {body}");
    let operation = serde_json::from_str::<Value>(&body).unwrap()["op_id"]
        .as_str()
        .unwrap()
        .to_string();
    for _ in 0..100 {
        let (_, body) = rig
            .send(rig.http.get(rig.url(&format!("/operations/v1/{operation}"))).bearer_auth(token))
            .await;
        let state = serde_json::from_str::<Value>(&body).unwrap();
        if state["status"] != json!("queued") && state["status"] != json!("running") {
            return state;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    panic!("the operation submitted with {header} did not finish");
}

/// An async operation runs later, on a worker, with the session variables resolved when it
/// was submitted. They are resolved under the submitting tenant's schema: a tenant whose
/// schema maps `app.region` from `x-region` runs with that header's value, and not with the
/// `x-default-region` header the default schema maps.
#[tokio::test]
async fn an_async_run_reads_the_session_variables_its_tenants_schema_maps() {
    let Some(rig) = Box::pin(rig(Shape::Tenants)).await else {
        return;
    };
    let url = try_database_url().unwrap();
    let admin = PostgresAdapter::new(&url).await.unwrap();
    let schema = format!("tenant_{REGIONAL}");
    exec(&admin, &format!("DROP SCHEMA IF EXISTS {schema} CASCADE")).await;
    exec(&admin, &format!("CREATE SCHEMA {schema}")).await;
    exec(
        &admin,
        &format!(
            "CREATE VIEW {schema}.v_p1844_item AS SELECT 1 AS id, jsonb_build_object('id', 1, \
             'marker', coalesce(nullif(current_setting('app.region', true), ''), 'unset')) AS data"
        ),
    )
    .await;
    let (_, regional) = compiled(&TOML.replace("x-default-region", "x-region")).await;
    let (status, body) = rig
        .send(
            rig.http
                .put(rig.url(&format!("/api/v1/admin/tenants/{REGIONAL}")))
                .bearer_auth(ADMIN)
                .json(&json!({ "schema": regional, "connection": { "connection_string": url } })),
        )
        .await;
    assert!(status < 300, "register {REGIONAL}: {status} {body}");
    let token = rig.token("u-regional", REGIONAL);
    let marker = |state: &Value| {
        assert_eq!(state["status"], json!("succeeded"), "the run finished: {state}");
        state["result"]["data"]["items"][0]["marker"].clone()
    };

    let state = run_async_items(&rig, &token, "x-region", "region-of-the-tenant").await;
    assert_eq!(
        marker(&state),
        json!("region-of-the-tenant"),
        "the tenant's schema maps x-region: {state}"
    );
    let state = run_async_items(&rig, &token, "x-default-region", "region-of-the-default").await;
    assert_eq!(
        marker(&state),
        json!("unset"),
        "only the default schema maps x-default-region: {state}"
    );
    exec(&admin, &format!("DROP SCHEMA IF EXISTS {schema} CASCADE")).await;
}

/// An async operation of the default tenant, looked up as another tenant, is answered as
/// absent and recorded naming its holder: the default tenant, by its record name.
#[tokio::test]
async fn a_default_tenant_operation_looked_up_as_another_tenant_names_the_default_tenant() {
    let Some(rig) = Box::pin(rig(Shape::Tenants)).await else {
        return;
    };
    let default = rig.issuer.mint(&rig.issuer.claims().set("sub", "u-default"));
    let (status, body) = rig
        .send(
            rig.http
                .post(rig.url("/operations/v1/items"))
                .bearer_auth(&default)
                .json(&json!({ "query": ITEMS })),
        )
        .await;
    assert!(status < 300, "the default tenant's submission: {status} {body}");
    let operation = serde_json::from_str::<Value>(&body).unwrap()["op_id"]
        .as_str()
        .unwrap()
        .to_string();

    drain();
    let (status, body) = rig
        .send(
            rig.http
                .get(rig.url(&format!("/operations/v1/{operation}")))
                .bearer_auth(rig.token("u-other", OTHER)),
        )
        .await;
    assert_eq!(status, 404, "another tenant: {body}");
    let records = refusals();
    let contexts: Vec<&str> = records
        .iter()
        .map(|record| record.context.as_deref().unwrap_or_default())
        .collect();
    assert_eq!(contexts.len(), 1, "one record: {contexts:?}");
    assert!(
        contexts[0].contains(r#"requested_tenant="(default)""#),
        "the record names the default tenant: {contexts:?}"
    );
}

/// The one refusal record `drain` left, as its kind, step and context fields.
fn one_record() -> (String, String, Vec<(String, String)>) {
    let records = refusals();
    let [record] = records.as_slice() else {
        panic!("one record for one refusal: {records:?}");
    };
    (
        record.event_type.as_str().to_string(),
        record.operation.clone(),
        context_fields(record.context.as_deref().unwrap()),
    )
}

/// The context `fields` after `peer_ip` as `name=value` strings, for one assertion over
/// all of them.
fn named(fields: &[(String, String)]) -> Vec<String> {
    fields.iter().skip(1).map(|(name, value)| format!("{name}={value}")).collect()
}

/// A caller whose token binds no tenant runs as the default tenant, and a refusal of its
/// request names the default tenant as its own: one naming another tenant by its hint is
/// refused at step `tenant`, recorded with both.
#[tokio::test]
async fn a_caller_bound_to_no_tenant_is_recorded_as_the_default_tenant() {
    let Some(rig) = Box::pin(rig(Shape::Tenants)).await else {
        return;
    };
    let default = rig.issuer.mint(&rig.issuer.claims().set("sub", "u-default"));
    drain();
    let caller = Caller {
        form:  Form::Bearer,
        token: Some(&default),
        hint:  Some(OTHER),
    };
    let (_, body) = answer(&rig, Door::GraphqlPost, caller, "").await;
    assert!(!body.contains("\"marker\""), "the request is not served: {body}");
    let (kind, step, fields) = one_record();
    assert_eq!((kind.as_str(), step.as_str()), ("admission_refused", "tenant"));
    assert_eq!(
        named(&fields),
        [
            "tenant=(default)".to_string(),
            format!("requested_tenant={OTHER}")
        ]
    );
}

/// A caller bound to no tenant reading a stored object another tenant holds reads it as
/// absent, recorded with the default tenant as its own and the holder as the one named.
#[tokio::test]
async fn a_default_tenant_read_of_another_tenants_object_names_both_tenants() {
    let Some(rig) = Box::pin(rig(Shape::Tenants)).await else {
        return;
    };
    let (status, body) = rig
        .send(
            rig.http
                .put(rig.url(&format!("/storage/v1/object/{BUCKET}/held.txt")))
                .bearer_auth(rig.token("u-active", ACTIVE))
                .header("content-type", "text/plain")
                .body("held"),
        )
        .await;
    assert!(status < 300, "the holder's upload: {status} {body}");
    let default = rig.issuer.mint(&rig.issuer.claims().set("sub", "u-default"));
    drain();
    let caller = Caller {
        form:  Form::Bearer,
        token: Some(&default),
        hint:  None,
    };
    let (status, body) = answer(&rig, Door::StorageObject, caller, "held.txt").await;
    assert_eq!(status, 404, "{body}");
    let (kind, _, fields) = one_record();
    assert_eq!(kind, "admission_refused");
    assert_eq!(
        named(&fields),
        [
            "tenant=(default)".to_string(),
            format!("requested_tenant={ACTIVE}")
        ]
    );
}

/// A request with no credential is bound to no tenant: its record names none.
#[tokio::test]
async fn a_request_with_no_credential_is_recorded_naming_no_tenant() {
    let Some(rig) = Box::pin(rig(Shape::Tenants)).await else {
        return;
    };
    drain();
    let caller = Caller {
        form:  Form::Bearer,
        token: None,
        hint:  None,
    };
    let (status, body) = answer(&rig, Door::McpInitialize, caller, "").await;
    assert_eq!(status, 401, "{body}");
    let (kind, _, fields) = one_record();
    assert_eq!(kind, "auth_failure");
    let names: Vec<&str> = fields.iter().map(|(name, _)| name.as_str()).collect();
    assert_eq!(names, ["peer_ip"], "{fields:?}");
}

/// A record written before the tenant is resolved, for a request that names no tenant,
/// names none as requested: an ended session of a caller bound to no tenant is recorded
/// with the default tenant as its own and nothing else.
#[tokio::test]
async fn a_record_before_resolution_names_no_requested_tenant() {
    let Some(rig) = Box::pin(rig(Shape::Tenants)).await else {
        return;
    };
    let ended = rig.issuer.mint(&rig.issuer.claims().set("sub", "u-ended-default"));
    rig.sessions.revoke_all_for_user("u-ended-default").await.unwrap();
    drain();
    let caller = Caller {
        form:  Form::Bearer,
        token: Some(&ended),
        hint:  None,
    };
    let (status, body) = answer(&rig, Door::StorageObject, caller, "held.txt").await;
    assert_eq!(status, 401, "{body}");
    let (kind, step, fields) = one_record();
    assert_eq!((kind.as_str(), step.as_str()), ("auth_failure", "check_revocation"));
    assert_eq!(named(&fields), ["tenant=(default)"], "{fields:?}");
}

/// The `/graphql` denial of a field `caller`'s scope does not grant: its record's subject
/// and context fields after `peer_ip`.
async fn denied(rig: &Rig, caller: Caller<'_>) -> (Option<String>, Vec<String>) {
    drain();
    let (_, body) = answer_reading(rig, Door::GraphqlPost, caller, "", Root::Secrets).await;
    assert!(!body.contains("SECRET-"), "the field was served: {body}");
    let records = refusals();
    let [record] = records.as_slice() else {
        panic!("one record for one denial: {records:?}");
    };
    assert_eq!(record.event_type.as_str(), "authorization_denied", "{records:?}");
    (
        record.subject.clone(),
        named(&context_fields(record.context.as_deref().unwrap())),
    )
}

/// A field denial names the tenant the request runs as, as a refusal at admission does:
/// the principal's tenant as its own and the tenant it ran as as the one requested, the
/// default tenant by its record name, and the principal admission identified as subject.
#[tokio::test]
async fn a_field_denial_names_the_tenant_the_request_runs_as() {
    let Some(rig) = Box::pin(rig(Shape::Tenants)).await else {
        return;
    };
    let own = rig.token("u-active", ACTIVE);
    let bound = Caller {
        form:  Form::Bearer,
        token: Some(&own),
        hint:  None,
    };
    assert_eq!(
        denied(&rig, bound).await,
        (
            Some("u-active".to_string()),
            vec![
                format!("tenant={ACTIVE}"),
                format!("requested_tenant={ACTIVE}")
            ]
        )
    );
    let default = rig.issuer.mint(&rig.issuer.claims().set("sub", "u-default"));
    let unbound = Caller {
        form:  Form::Bearer,
        token: Some(&default),
        hint:  None,
    };
    assert_eq!(
        denied(&rig, unbound).await,
        (
            Some("u-default".to_string()),
            vec![
                "tenant=(default)".to_string(),
                "requested_tenant=(default)".to_string()
            ]
        )
    );
}

/// The admin plane, under tenant administrator tokens: a token with no credential, a
/// tenant admin token that was withdrawn, the limiter on wrong tokens, and another tenant's roles.
#[tokio::test]
async fn the_admin_plane_refuses_its_cases() {
    let Some(rig) = Box::pin(rig(Shape::Tenants)).await else {
        return;
    };
    let row = ROWS.iter().find(|row| row.door == Door::AdminRoles).unwrap();
    let mut failures = Vec::new();
    let mint = |tenant: &'static str| {
        rig.send(
            rig.http
                .post(rig.url("/api/admin-tokens"))
                .bearer_auth(ADMIN)
                .json(&json!({ "tenant_id": tenant, "description": "p1844" })),
        )
    };
    let a = "11111111-1111-4111-8111-111111111111";
    let b = "22222222-2222-4222-8222-222222222222";
    let (status, minted) = mint(a).await;
    assert!(status < 300, "{status} {minted}");
    let admin_a = serde_json::from_str::<Value>(&minted).unwrap()["token"]
        .as_str()
        .unwrap()
        .to_string();
    let (status, minted) = mint(a).await;
    assert!(status < 300, "{status} {minted}");
    let minted: Value = serde_json::from_str(&minted).unwrap();
    let ended = minted["token"].as_str().unwrap().to_string();
    let ended_id = minted["id"].as_str().unwrap().to_string();

    let roles_as = |caller: Caller<'_>, tenant: Option<&str>| {
        let path = tenant
            .map_or_else(|| "/api/roles".to_string(), |t| format!("/api/roles?tenant_id={t}"));
        let request = with(rig.http.get(rig.url(&path)), caller);
        drain();
        rig.send(request)
    };
    let roles = |token: Option<&str>, tenant: Option<&str>| {
        roles_as(
            Caller {
                form: Form::Bearer,
                token,
                hint: None,
            },
            tenant,
        )
    };
    let served = roles(Some(&admin_a), None).await;
    assert_eq!(served.0, 200, "a tenant administrator lists its own roles: {served:?}");
    check_served(row, &mut failures);
    let before = roles(Some(&ended), None).await;
    assert_eq!(before.0, 200, "the token is served before it is withdrawn: {before:?}");
    let (status, body) = rig
        .send(
            rig.http
                .delete(rig.url(&format!("/api/admin-tokens/{ended_id}")))
                .bearer_auth(ADMIN),
        )
        .await;
    assert!(status < 300, "{status} {body}");

    assert_cell(row, 0, row.cells[0], &roles(None, None).await);
    check_audit(row, 0, &[], &mut failures);
    assert_cell(row, 1, row.cells[1], &roles(Some(&ended), None).await);
    check_audit(row, 1, &[], &mut failures);
    assert_cell(row, 4, row.cells[4], &roles(Some(&admin_a), Some(b)).await);
    check_audit(row, 4, &[a, b], &mut failures);
    for (case, form, token) in [
        (9, Form::Header, format!("Basic {admin_a}")),
        (10, Form::Header, format!("Bearer {admin_a}\u{f6}")),
        (11, Form::Cookie, admin_a.clone()),
    ] {
        let caller = Caller {
            form,
            token: Some(&token),
            hint: None,
        };
        assert_cell(row, case, row.cells[case], &roles_as(caller, None).await);
        check_audit(row, case, &[], &mut failures);
    }
    assert!([2, 5, 6].iter().all(|case| matches!(row.cells[*case], NotApplicable(_))));

    // Case 4 on the admin plane is its failure limiter: wrong tokens from one peer, each
    // naming another client, and then the right token from that peer is refused too, on
    // the platform's routes and on the routes tenant administrators share. Each serves
    // the right token before.
    let admin_doors = ["/api/v1/admin/tenants", "/api/roles"];
    let right = |path: &'static str| {
        drain();
        rig.send(
            rig.http
                .get(rig.url(path))
                .bearer_auth(ADMIN)
                .header("x-forwarded-for", "198.51.100.200"),
        )
    };
    for path in admin_doors {
        let served = right(path).await;
        assert_eq!(served.0, 200, "{path}: the right token before: {served:?}");
    }
    for client in 0..14 {
        let forwarded = format!("198.51.100.{client}");
        let _ = rig
            .send(
                rig.http
                    .get(rig.url("/api/v1/admin/tenants"))
                    .bearer_auth("p1844-wrong-token-wrong-token-wrong")
                    .header("x-forwarded-for", &forwarded)
                    .header("x-real-ip", &forwarded),
            )
            .await;
    }
    for path in admin_doors {
        assert_cell(row, 3, row.cells[3], &right(path).await);
        check_audit(row, 3, &[], &mut failures);
    }
    assert_no_failures(&failures);
}

/// The suite's documents compile with no database.
#[tokio::test]
async fn the_document_loads_without_a_database() {
    for toml in [TOML, RLS_TOML] {
        let (schema, _) = compiled(toml).await;
        assert!(schema.find_type("Item").is_some());
        if toml == TOML {
            let secret = schema.find_type("Secret").unwrap();
            let field = secret.fields.iter().find(|field| field.name == "secret").unwrap();
            assert_eq!(field.requires_scope.as_deref(), Some("read:secret"));
        }
    }
}

// ── Function-only operations ──────────────────────────────────────────────────────
//
// A query or mutation authored `expose = "functions"` is called only by the server's own
// functions. Every client transport answers as if it were never authored: a server on S
// (with the function-only operations) and a server on S′ (the same project with them
// deleted) give byte-identical answers to the same requests, from a caller every role
// admits.

/// The project both servers share: `items`, an entity, over REST and MCP.
const SHARED_TOML: &str = r#"
[project]
name = "p3176"
version = "1.0.0"
database_target = "postgresql"

[types.Item]
sql_source = "v_p3176_item"
fields.id = { type = "Int" }
fields.marker = { type = "String" }

[queries.items]
return_type = "Item"
return_array = true
sql_source = "v_p3176_item"

[federation]
enabled = true
service_name = "p3176"

[[federation.entities]]
name = "Item"
key_fields = ["id"]

[rest]
enabled = true
path = "/rest/v1"

[mcp]
enabled = true
transport = "http"
path = "/mcp"
require_auth = true
"#;

/// What only S adds: a query and a mutation for functions, and the type only they return.
const FUNCTION_ONLY_TOML: &str = r#"
[types.HiddenResult]
sql_source = "v_p3176_hidden"
fields.id = { type = "Int" }
fields.note = { type = "String" }

[queries.dueReport]
return_type = "HiddenResult"
return_array = true
sql_source = "v_p3176_hidden"
expose = "functions"

[mutations.hideItem]
return_type = "Item"
sql_source = "fn_p3176_hide_item"
operation = "UPDATE"
expose = "functions"
"#;

/// The views and the function both schemas read, a row in each.
async fn seed_function_only(adapter: &PostgresAdapter) {
    for sql in [
        "DROP VIEW IF EXISTS public.v_p3176_item",
        "DROP VIEW IF EXISTS public.v_p3176_hidden",
        "DROP TABLE IF EXISTS public.tb_p3176_item",
        "CREATE TABLE public.tb_p3176_item (id int PRIMARY KEY, marker text)",
        "INSERT INTO public.tb_p3176_item VALUES (1, 'ROW-p3176')",
        "CREATE VIEW public.v_p3176_item AS SELECT id, jsonb_build_object('id', id, 'marker', \
         marker) AS data FROM public.tb_p3176_item",
        "CREATE VIEW public.v_p3176_hidden AS SELECT 7 AS id, jsonb_build_object('id', 7, 'note', \
         'HIDDEN-p3176') AS data",
        "CREATE OR REPLACE FUNCTION public.fn_p3176_hide_item() RETURNS jsonb LANGUAGE sql AS \
         $$ SELECT jsonb_build_object('id', 1, 'marker', 'HIDDEN-p3176') $$",
    ] {
        exec(adapter, sql).await;
    }
}

/// `toml` compiled as authored, with nothing added, its function-only operations kept.
async fn compiled_as_authored(toml: &str) -> CompiledSchema {
    let dir = tempfile::TempDir::new().unwrap();
    let path = dir.path().join("fraiseql.toml");
    std::fs::write(&path, toml).unwrap();
    let (artifact, _) = compile_to_schema(CompileOptions {
        skip_hash: true,
        ..CompileOptions::new(path.to_str().unwrap())
    })
    .await
    .expect("compile");
    let mut schema = CompiledSchema::from_json_with_function_operations(
        &artifact.schema.to_json().unwrap(),
        false,
    )
    .unwrap();
    schema.build_indexes();
    schema
}

/// S, with the function-only operations, or S′, without them.
async fn function_only_schema(with_function_only: bool) -> CompiledSchema {
    let toml = if with_function_only {
        format!("{SHARED_TOML}{FUNCTION_ONLY_TOML}")
    } else {
        SHARED_TOML.to_string()
    };
    // `fraiseql.toml` declares no subscription or input type: both schemas gain a public
    // subscription, and S an input type only `hideItem` takes.
    let mut value: Value =
        serde_json::from_str(&compiled_as_authored(&toml).await.to_json().unwrap()).unwrap();
    value["subscriptions"] = json!([{ "name": "itemChanged", "return_type": "Item" }]);
    if with_function_only {
        value["input_types"] = json!([{ "name": "HideInput",
            "fields": [{ "name": "id", "field_type": "Int", "nullable": false }] }]);
        let mutation = value["mutations"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|m| m["name"] == "hideItem")
            .unwrap();
        mutation["arguments"] =
            json!([{ "name": "input", "arg_type": { "Input": "HideInput" }, "nullable": false }]);
    }
    let mut schema =
        CompiledSchema::from_json_with_function_operations(&value.to_string(), false).unwrap();
    schema.build_indexes();
    let function_only = |audience: &fraiseql_core::schema::OperationAudience| !audience.is_public();
    let held = (
        schema.queries.iter().filter(|q| function_only(&q.expose)).count(),
        schema.mutations.iter().filter(|m| function_only(&m.expose)).count(),
        schema.find_type("HiddenResult").is_some() && schema.find_input_type("HideInput").is_some(),
    );
    let want = if with_function_only {
        (1, 1, true)
    } else {
        (0, 0, false)
    };
    assert_eq!(held, want, "S holds dueReport, hideItem, HiddenResult and HideInput; S′ none");
    schema
}

/// A server on S or S′, driven through the binary's entry so Arrow Flight listens too.
struct Surface {
    base:   String,
    #[cfg(feature = "arrow")]
    flight: String,
    issuer: TestIssuer,
    _stop:  tokio::sync::oneshot::Sender<()>,
    /// The engine's database and its control role: dropped after the server.
    _db:    SeparatedDatabase,
}

/// The tenants a [`surface`] registers: one under S, one under S′.
const TENANT_S: &str = "p3176s";
const TENANT_S_PRIME: &str = "p3176p";

/// A server on S, or on S′; with `tenants`, runtime tenancy on, `TENANT_S` registered
/// under S and `TENANT_S_PRIME` under S′.
async fn surface(with_function_only: bool, tenants: bool) -> Option<Surface> {
    let db = separated_database("transport_surface").await?;
    let url = db.engine_url();
    let admin = PostgresAdapter::new(&url).await.unwrap();
    seed_function_only(&admin).await;
    // Read when the Flight service is built.
    std::env::set_var("FLIGHT_SESSION_SECRET", "p3176-function-only-flight-session-secret");
    let issuer = TestIssuer::start().await;
    // Both ports are the system's choice, read back from the server once it binds them.
    let any_port: std::net::SocketAddr = "127.0.0.1:0".parse().unwrap();
    let config = ServerConfig {
        cors_enabled: false,
        bind_addr: any_port,
        auth: Some(oidc_config(&issuer, true)),
        admin_api_enabled: true,
        admin_token: Some(ADMIN.to_string()),
        introspection_enabled: true,
        ..ServerConfig::default()
    };
    let mut config = on_separated(&db, config);
    config.tenancy.runtime.enabled = tenants;
    config.tenancy.runtime.default_hosts = vec!["127.0.0.1".to_string()];
    #[cfg(feature = "arrow")]
    {
        config.flight_bind_addr = any_port;
    }
    let schema = function_only_schema(with_function_only).await;
    let server = Box::pin(crate::build_server(config, schema.into()))
        .await
        .expect("the server builds");
    let bound = server.bound_addresses();
    let (stop, rx) = tokio::sync::oneshot::channel::<()>();
    tokio::spawn(async move {
        server
            .serve_with_shutdown(async {
                let _ = rx.await;
            })
            .await
    });
    let within = std::time::Duration::from_secs(10);
    let http_addr = bound.http_within(within).await.expect("HTTP binds a port within 10s");
    #[cfg(feature = "arrow")]
    let flight_addr = bound.flight_within(within).await.expect("Flight binds a port within 10s");
    let surface = Surface {
        base: format!("http://{http_addr}"),
        #[cfg(feature = "arrow")]
        flight: format!("http://{flight_addr}"),
        issuer,
        _stop: stop,
        _db: db,
    };
    if tenants {
        let http = reqwest::Client::new();
        for (key, with) in [(TENANT_S, true), (TENANT_S_PRIME, false)] {
            let schema: Value =
                serde_json::from_str(&function_only_schema(with).await.to_json().unwrap()).unwrap();
            let response = http
                .put(format!("{}/api/v1/admin/tenants/{key}", surface.base))
                .bearer_auth(ADMIN)
                .json(&json!({ "schema": schema, "connection": { "connection_string": url } }))
                .send()
                .await
                .unwrap();
            let status = response.status().as_u16();
            assert!(status < 300, "register {key}: {status} {}", response.text().await.unwrap());
        }
    }
    Some(surface)
}

/// A request to send to both servers: its name, and how to build it from a server's
/// base URL, a token and the caller's APQ document.
type Probe = (&'static str, fn(&reqwest::Client, &str, &str, &str) -> RequestBuilder);

fn graphql(http: &reqwest::Client, base: &str, token: &str, body: &Value) -> RequestBuilder {
    http.post(format!("{base}/graphql")).bearer_auth(token).json(body)
}

/// The SHA-256 of `query`, hex, as an APQ hash.
fn apq_hash(query: &str) -> String {
    use sha2::Digest as _;
    hex::encode(sha2::Sha256::digest(query.as_bytes()))
}

const DUE: &str = "{ dueReport { id note } }";
const HIDE: &str = "mutation { hideItem { id marker } }";
const FULL_INTROSPECTION: &str = "{ __schema { queryType { name fields { name } } mutationType \
                                  { name fields { name } } subscriptionType { name } types { \
                                  kind name fields { name type { name kind ofType { name } } } \
                                  inputFields { name } possibleTypes { name } } directives { \
                                  name args { name } } } }";

/// Every HTTP request a client may send that could name a function-only operation, or
/// describe the schema it would be part of.
const PROBES: &[Probe] = &[
    ("graphql POST query", |h, b, t, _| graphql(h, b, t, &json!({ "query": DUE }))),
    ("graphql POST mutation", |h, b, t, _| {
        graphql(h, b, t, &json!({ "query": HIDE }))
    }),
    ("graphql POST named operation", |h, b, t, _| {
        graphql(
            h,
            b,
            t,
            &json!({ "query": "query Due { dueReport { id } }", "operationName": "Due" }),
        )
    }),
    ("graphql POST beside a public root", |h, b, t, _| {
        graphql(h, b, t, &json!({ "query": "{ items { id } dueReport { id } }" }))
    }),
    ("graphql POST fragment on the hidden type", |h, b, t, _| {
        graphql(h, b, t, &json!({ "query": "{ items { id ... on HiddenResult { note } } }" }))
    }),
    ("graphql POST variable of the hidden input type", |h, b, t, _| {
        graphql(
            h,
            b,
            t,
            &json!({ "query": "query ($x: HideInput) { items { id } }", "variables": { "x": { "id": 1 } } }),
        )
    }),
    ("introspection __type of the hidden input type", |h, b, t, _| {
        graphql(
            h,
            b,
            t,
            &json!({ "query": "{ __type(name: \"HideInput\") { name inputFields { name } } }" }),
        )
    }),
    ("graphql POST variable of the hidden type", |h, b, t, _| {
        graphql(h, b, t, &json!({ "query": "query ($x: HiddenResult) { items { id } }" }))
    }),
    ("graphql GET", |h, b, t, _| {
        h.get(format!("{b}/graphql")).query(&[("query", DUE)]).bearer_auth(t)
    }),
    // No batch is served: a JSON array is not a request body.
    ("graphql array body", |h, b, t, _| {
        h.post(format!("{b}/graphql"))
            .bearer_auth(t)
            .json(&json!([{ "query": "{ items { id } }" }, { "query": DUE }, { "query": HIDE }]))
    }),
    ("graphql APQ hash only", |h, b, t, apq| {
        graphql(
            h,
            b,
            t,
            &json!({ "extensions": { "persistedQuery": {
            "version": 1, "sha256Hash": apq_hash(apq) } } }),
        )
    }),
    ("graphql APQ register", |h, b, t, apq| {
        graphql(
            h,
            b,
            t,
            &json!({ "query": apq, "extensions": { "persistedQuery": {
            "version": 1, "sha256Hash": apq_hash(apq) } } }),
        )
    }),
    ("graphql APQ after register", |h, b, t, apq| {
        graphql(
            h,
            b,
            t,
            &json!({ "extensions": { "persistedQuery": {
            "version": 1, "sha256Hash": apq_hash(apq) } } }),
        )
    }),
    ("graphql typo near the query", |h, b, t, _| {
        graphql(h, b, t, &json!({ "query": "{ dueReprt { id } }" }))
    }),
    ("graphql typo near the mutation", |h, b, t, _| {
        graphql(h, b, t, &json!({ "query": "mutation { hideItm { id } }" }))
    }),
    ("graphql typo near a public root", |h, b, t, _| {
        graphql(h, b, t, &json!({ "query": "{ itemz { id } }" }))
    }),
    ("graphql stream", |h, b, t, _| {
        graphql(h, b, t, &json!({ "query": "{ dueReport @stream(initialCount: 0) { id } }" }))
            .header("accept", "text/event-stream")
    }),
    ("introspection __schema", |h, b, t, _| {
        graphql(h, b, t, &json!({ "query": FULL_INTROSPECTION }))
    }),
    ("introspection __type of the hidden type", |h, b, t, _| {
        graphql(
            h,
            b,
            t,
            &json!({ "query": "{ __type(name: \"HiddenResult\") { name fields { name } } }" }),
        )
    }),
    ("introspection __type Mutation", |h, b, t, _| {
        graphql(
            h,
            b,
            t,
            &json!({ "query": "{ __type(name: \"Mutation\") { name fields { name } } }" }),
        )
    }),
    ("introspection __type Query", |h, b, t, _| {
        graphql(h, b, t, &json!({ "query": "{ __type(name: \"Query\") { fields { name } } }" }))
    }),
    ("federation _service sdl", |h, b, t, _| {
        graphql(h, b, t, &json!({ "query": "{ _service { sdl } }" }))
    }),
    ("federation _entities of the hidden type", |h, b, t, _| {
        graphql(
            h,
            b,
            t,
            &json!({ "query": "query ($r: [_Any!]!) { _entities(representations: $r) { \
            ... on HiddenResult { note } } }", "variables": { "r": [{ "__typename": "HiddenResult", "id": 7 }] } }),
        )
    }),
    ("federation _entities of a public entity", |h, b, t, _| {
        graphql(
            h,
            b,
            t,
            &json!({ "query": "query ($r: [_Any!]!) { _entities(representations: $r) { \
            ... on Item { id marker } } }", "variables": { "r": [{ "__typename": "Item", "id": 1 }] } }),
        )
    }),
    ("schema export sdl", |h, b, t, _| {
        h.get(format!("{b}/api/v1/schema.graphql")).bearer_auth(t)
    }),
    ("schema export json", |h, b, t, _| {
        h.get(format!("{b}/api/v1/schema.json")).bearer_auth(t)
    }),
    ("schema metadata", |h, b, t, _| {
        h.get(format!("{b}/api/v1/schema/metadata")).bearer_auth(t)
    }),
    ("admin query explain", |h, b, _, _| {
        h.post(format!("{b}/api/v1/query/explain"))
            .bearer_auth(ADMIN)
            .json(&json!({ "query": DUE }))
    }),
    ("admin federation subgraphs", |h, b, _, _| {
        h.get(format!("{b}/api/v1/federation/subgraphs")).bearer_auth(ADMIN)
    }),
    ("admin federation graph", |h, b, _, _| {
        h.get(format!("{b}/api/v1/federation/graph")).bearer_auth(ADMIN)
    }),
    ("rest dueReport", |h, b, t, _| {
        h.get(format!("{b}/rest/v1/dueReport")).bearer_auth(t)
    }),
    ("rest due-report", |h, b, t, _| {
        h.get(format!("{b}/rest/v1/due-report")).bearer_auth(t)
    }),
    ("rest due_report", |h, b, t, _| {
        h.get(format!("{b}/rest/v1/due_report")).bearer_auth(t)
    }),
    ("rest hidden-results", |h, b, t, _| {
        h.get(format!("{b}/rest/v1/hidden-results")).bearer_auth(t)
    }),
    ("rest hideItem", |h, b, t, _| {
        h.post(format!("{b}/rest/v1/hideItem")).bearer_auth(t).json(&json!({}))
    }),
    ("rest openapi", |h, b, t, _| {
        h.get(format!("{b}/rest/v1/openapi.json")).bearer_auth(t)
    }),
    ("rest items", |h, b, t, _| h.get(format!("{b}/rest/v1/items")).bearer_auth(t)),
];

/// Each probe's answer from `surface`, to a caller of `tenant` (`None`: bound to none):
/// status and body.
async fn probe_answers(
    surface: &Surface,
    tenant: Option<&str>,
) -> Vec<(&'static str, u16, String)> {
    let http = reqwest::Client::new();
    let claims = surface.issuer.claims().set("sub", "p3176-caller");
    let token = surface.issuer.mint(&match tenant {
        Some(tenant) => claims.set("tenant_id", tenant),
        None => claims,
    });
    // The APQ store is the server's: each caller registers a document of its own.
    let apq = format!("{DUE} # {}", tenant.unwrap_or("p3176"));
    let mut answers = Vec::new();
    for (name, build) in PROBES {
        let response = build(&http, &surface.base, &token, &apq).send().await.unwrap();
        let status = response.status().as_u16();
        answers.push((*name, status, response.text().await.unwrap_or_default()));
    }
    answers.extend(mcp_answers(surface, &http, &token).await);
    #[cfg(feature = "arrow")]
    for (name, query) in [
        ("flight do_get", DUE),
        ("flight do_get items", "{ items { id } }"),
    ] {
        answers.push((name, 0, flight_answer(surface, &token, query).await));
    }
    answers.push(("ws subscribe", 0, ws_answer(surface, &token).await));
    answers
}

/// `tools/list`, and `tools/call` of each function-only operation, in one MCP session.
async fn mcp_answers(
    surface: &Surface,
    http: &reqwest::Client,
    token: &str,
) -> Vec<(&'static str, u16, String)> {
    let post = |body: &Value, session: Option<&str>| {
        let request = http
            .post(format!("{}/mcp", surface.base))
            .bearer_auth(token)
            .header("accept", "application/json, text/event-stream")
            .json(body);
        match session {
            Some(session) => request.header("mcp-session-id", session),
            None => request,
        }
    };
    let opened = post(&mcp_initialize(), None).send().await.unwrap();
    let session = opened
        .headers()
        .get("mcp-session-id")
        .and_then(|v| v.to_str().ok())
        .map(ToString::to_string)
        .expect("the MCP endpoint opens a session");
    let _ = post(&json!({"jsonrpc":"2.0","method":"notifications/initialized"}), Some(&session))
        .send()
        .await;
    let mut answers = Vec::new();
    for (name, body) in [
        (
            "mcp tools/list",
            json!({"jsonrpc":"2.0","id":1,"method":"tools/list","params":{}}),
        ),
        (
            "mcp tools/call query",
            json!({"jsonrpc":"2.0","id":2,"method":"tools/call",
            "params":{"name":"dueReport","arguments":{}}}),
        ),
        (
            "mcp tools/call mutation",
            json!({"jsonrpc":"2.0","id":3,"method":"tools/call",
            "params":{"name":"hideItem","arguments":{}}}),
        ),
    ] {
        let response = post(&body, Some(&session)).send().await.unwrap();
        let status = response.status().as_u16();
        answers.push((name, status, response.text().await.unwrap_or_default()));
    }
    answers
}

/// A Flight `do_get` of `query`, over a session opened with `token`: the call's status
/// code and message, or the rows it streamed.
#[cfg(feature = "arrow")]
async fn flight_answer(surface: &Surface, token: &str, query: &str) -> String {
    flight_call(&surface.flight, Some(token), None, query).await
}

/// A Flight `do_get` of `query` at `endpoint`, over a session opened with `token` (a
/// handshake with no credential without one), the handshake and the call each carrying
/// `forwarded` as their forwarded address when given: the status code and message of the handshake
/// or the call that refused it, or the rows it streamed.
#[cfg(feature = "arrow")]
async fn flight_call(
    endpoint: &str,
    token: Option<&str>,
    forwarded: Option<&str>,
    query: &str,
) -> String {
    match flight_batches(endpoint, token, forwarded, query).await {
        Ok(batches) => format!("{} rows", batches.iter().map(|b| b.num_rows()).sum::<usize>()),
        Err(refused) => refused,
    }
}

/// The `marker` of every row a Flight `do_get` of `query` streams to `token`'s session,
/// or what refused it, as [`flight_call`] answers.
#[cfg(feature = "arrow")]
async fn flight_markers(endpoint: &str, token: &str, query: &str) -> Result<Vec<String>, String> {
    use fraiseql_arrow::arrow::{
        array::Array as _,
        util::display::{ArrayFormatter, FormatOptions},
    };

    let mut markers = Vec::new();
    for batch in flight_batches(endpoint, Some(token), None, query).await? {
        let column = batch.column_by_name("marker").ok_or("no `marker` column")?;
        let formatter = ArrayFormatter::try_new(column.as_ref(), &FormatOptions::default())
            .map_err(|e| format!("the `marker` column: {e}"))?;
        markers.extend((0..column.len()).map(|i| formatter.value(i).to_string()));
    }
    Ok(markers)
}

/// The batches a Flight `do_get` streams, as [`flight_call`] describes it, or the status
/// code and message of the handshake or the call that refused it.
#[cfg(feature = "arrow")]
async fn flight_batches(
    endpoint: &str,
    token: Option<&str>,
    forwarded: Option<&str>,
    query: &str,
) -> Result<Vec<fraiseql_arrow::arrow::record_batch::RecordBatch>, String> {
    use fraiseql_arrow::{
        arrow_flight::{
            HandshakeRequest, Ticket, decode::FlightRecordBatchStream, error::FlightError,
            flight_service_client::FlightServiceClient,
        },
        tonic::{Request, Status, transport::Endpoint},
    };
    use futures::{StreamExt as _, TryStreamExt as _};

    let refused = |status: &Status| format!("{:?} {}", status.code(), status.message());
    let client = || async {
        let channel = Endpoint::from_shared(endpoint.to_string()).unwrap().connect().await.unwrap();
        FlightServiceClient::new(channel)
    };
    let handshake = HandshakeRequest {
        protocol_version: 0,
        payload:          token
            .map_or_else(String::new, |token| format!("Bearer {token}"))
            .into_bytes()
            .into(),
    };
    let mut handshake = Request::new(futures::stream::iter([handshake]));
    if let Some(forwarded) = forwarded {
        handshake.metadata_mut().insert("x-forwarded-for", forwarded.parse().unwrap());
        handshake.metadata_mut().insert("x-real-ip", forwarded.parse().unwrap());
    }
    let mut answers = match client().await.handshake(handshake).await {
        Ok(answers) => answers.into_inner(),
        Err(status) => return Err(refused(&status)),
    };
    let session = match answers.next().await {
        Some(Ok(answer)) => String::from_utf8(answer.payload.to_vec()).unwrap(),
        Some(Err(status)) => return Err(refused(&status)),
        None => return Err("the handshake answered nothing".to_string()),
    };
    let ticket = json!({ "type": "GraphQLQuery", "query": query }).to_string();
    let mut request = Request::new(Ticket {
        ticket: ticket.into_bytes().into(),
    });
    let metadata = request.metadata_mut();
    metadata.insert("authorization", format!("Bearer {session}").parse().unwrap());
    if let Some(forwarded) = forwarded {
        metadata.insert("x-forwarded-for", forwarded.parse().unwrap());
        metadata.insert("x-real-ip", forwarded.parse().unwrap());
    }
    let streamed = match client().await.do_get(request).await {
        Err(status) => return Err(refused(&status)),
        Ok(response) => response.into_inner().map_err(FlightError::from),
    };
    FlightRecordBatchStream::new_from_flight_data(streamed)
        .try_collect::<Vec<_>>()
        .await
        .map_err(|e| match e {
            FlightError::Tonic(status) => refused(&status),
            e => format!("stream: {e}"),
        })
}

/// A Flight handshake presenting `payload`, the whole payload as given: the status code
/// and message it is refused with, or that it opened a session.
#[cfg(feature = "arrow")]
async fn flight_handshake(endpoint: &str, payload: &[u8]) -> String {
    use fraiseql_arrow::{
        arrow_flight::{HandshakeRequest, flight_service_client::FlightServiceClient},
        tonic::{Request, transport::Endpoint},
    };
    use futures::StreamExt as _;

    let channel = Endpoint::from_shared(endpoint.to_string()).unwrap().connect().await.unwrap();
    let handshake = HandshakeRequest {
        protocol_version: 0,
        payload:          payload.to_vec().into(),
    };
    let answered = match FlightServiceClient::new(channel)
        .handshake(Request::new(futures::stream::iter([handshake])))
        .await
    {
        Ok(answers) => answers.into_inner().next().await,
        Err(status) => Some(Err(status)),
    };
    match answered {
        Some(Ok(_)) => "a session".to_string(),
        Some(Err(status)) => format!("{:?} {}", status.code(), status.message()),
        None => "the handshake answered nothing".to_string(),
    }
}

/// The Arrow Flight row.
#[cfg(feature = "arrow")]
fn flight_row() -> &'static Row {
    ROWS.iter().find(|row| row.door == Door::ArrowFlight).unwrap()
}

/// The owner, `ACTIVE`'s caller, is served its row over Flight, and nothing is recorded:
/// a refusal measured after it is the case's, not the door's.
#[cfg(feature = "arrow")]
async fn flight_serves_the_owner(rig: &Rig, own: &str, failures: &mut Vec<String>) {
    drain();
    let served = flight_call(&rig.flight, Some(own), None, ITEMS).await;
    assert_eq!(served, "1 rows", "arrow_flight: the owner is not served its row");
    check_served(flight_row(), failures);
}

/// Measure Flight's `case` from `token`, as its cell and its audit cell say.
#[cfg(feature = "arrow")]
async fn check_flight(rig: &Rig, case: usize, token: Option<&str>, failures: &mut Vec<String>) {
    let row = flight_row();
    match row.cells[case] {
        PendingHeld | NotApplicable(_) => {},
        cell @ FlightRefused(..) => {
            drain();
            let answer = flight_call(&rig.flight, token, None, ITEMS).await;
            assert_flight(row, case, cell, &answer);
            check_audit(row, case, &[], failures);
        },
        other => panic!("arrow_flight case {case}: no driver for {other:?}"),
    }
}

/// Measure Flight's `case` from a handshake presenting `payload`, as its cell and its audit
/// cell say.
#[cfg(feature = "arrow")]
async fn check_flight_handshake(
    rig: &Rig,
    case: usize,
    payload: &[u8],
    failures: &mut Vec<String>,
) {
    let row = flight_row();
    drain();
    let answer = flight_handshake(&rig.flight, payload).await;
    assert_flight(row, case, row.cells[case], &answer);
    check_audit(row, case, &[], failures);
}

/// Assert a Flight `cell` of `row` against `answer`.
#[cfg(feature = "arrow")]
fn assert_flight(row: &Row, case: usize, cell: Cell, answer: &str) {
    let at = format!("{} {:?} — case {}", row.transport, row.door, CASES[case]);
    let FlightRefused(code, words) = cell else {
        panic!("{at}: {cell:?} is not a Flight refusal");
    };
    assert!(answer.starts_with(&format!("{code} ")), "{at}: want {code}, answered {answer}");
    assert!(answer.contains(words), "{at}: {code} without '{words}': {answer}");
}

/// The frames a `graphql-transport-ws` subscribe naming each function-only operation is
/// answered with.
async fn ws_answer(surface: &Surface, token: &str) -> String {
    use futures::{SinkExt as _, StreamExt as _};
    use tokio_tungstenite::tungstenite::{Message, client::IntoClientRequest as _};

    let mut request = format!("{}/ws", surface.base.replacen("http", "ws", 1))
        .into_client_request()
        .unwrap();
    let headers = request.headers_mut();
    headers.insert("authorization", format!("Bearer {token}").parse().unwrap());
    headers.insert("sec-websocket-protocol", "graphql-transport-ws".parse().unwrap());
    let (mut ws, _) = match tokio_tungstenite::connect_async(request).await {
        Ok(connected) => connected,
        Err(e) => return format!("connect: {e}"),
    };
    let mut frames = Vec::new();
    let send = |value: Value| Message::Text(value.to_string().into());
    ws.send(send(json!({"type": "connection_init"}))).await.unwrap();
    let subscribes = [
        ("1", "subscription { dueReport { id } }", Value::Null),
        ("2", DUE, Value::Null),
        ("3", HIDE, Value::Null),
        ("4", "subscription { dueReprt { id } }", Value::Null),
        (
            "5",
            "subscription ($x: HideInput) { itemChanged { id } }",
            json!({ "x": { "id": 1 } }),
        ),
        (
            "6",
            "subscription { itemChanged { id ... on HiddenResult { note } } }",
            Value::Null,
        ),
        ("7", "subscription ($x: HiddenResult) { itemChanged { id } }", Value::Null),
    ];
    for (id, query, variables) in &subscribes {
        let mut payload = json!({ "query": query });
        if !variables.is_null() {
            payload["variables"] = variables.clone();
        }
        ws.send(send(json!({"type": "subscribe", "id": id, "payload": payload})))
            .await
            .unwrap();
    }
    // The ack, and at most one answer per subscribe; a subscription established answers
    // nothing until an event, so a quiet socket ends the read, as a closed one does.
    while frames.len() < 1 + subscribes.len() {
        match tokio::time::timeout(std::time::Duration::from_secs(3), ws.next()).await {
            Ok(Some(Ok(Message::Text(text)))) if !text.contains("\"ping\"") => {
                frames.push(text.to_string());
            },
            Ok(Some(Ok(Message::Close(frame)))) => {
                frames.push(format!("close {frame:?}"));
                break;
            },
            Ok(Some(Ok(_))) => {},
            Ok(Some(Err(e))) => {
                frames.push(format!("error {e}"));
                break;
            },
            Ok(None) | Err(_) => break,
        }
    }
    frames.join("\n")
}

/// Every client transport answers a request naming a function-only operation, or
/// describing the schema, byte for byte as the server would without it.
#[tokio::test]
async fn a_function_only_operation_is_answered_as_if_it_were_never_authored() {
    let Some(with) = Box::pin(surface(true, false)).await else {
        eprintln!("skipped: no DATABASE_URL");
        return;
    };
    let without = Box::pin(surface(false, false)).await.unwrap();
    let (s, s_prime) = (probe_answers(&with, None).await, probe_answers(&without, None).await);
    assert_answered_alike(&s, &s_prime);
}

/// A tenant registered under S answers its callers as a tenant registered under S′, and
/// the tenant administrator counts the operations its clients can call.
#[tokio::test]
async fn a_tenant_with_function_only_operations_is_answered_as_one_without() {
    let Some(surface) = Box::pin(surface(true, true)).await else {
        eprintln!("skipped: no DATABASE_URL");
        return;
    };
    let s = probe_answers(&surface, Some(TENANT_S)).await;
    let s_prime = probe_answers(&surface, Some(TENANT_S_PRIME)).await;
    assert_answered_alike(&s, &s_prime);
    let http = reqwest::Client::new();
    let mut described = Vec::new();
    for key in [TENANT_S, TENANT_S_PRIME] {
        let response = http
            .get(format!("{}/api/v1/admin/tenants/{key}", surface.base))
            .bearer_auth(ADMIN)
            .send()
            .await
            .unwrap();
        let status = response.status().as_u16();
        let body = response.text().await.unwrap().replace(key, "<key>");
        assert_eq!(status, 200, "{key}: {body}");
        described.push(body);
    }
    assert_eq!(described[0], described[1], "the administrator describes the tenants alike");
    assert!(described[0].contains("\"query_count\":1"), "{}", described[0]);
}

/// Each answer in `s` is byte for byte the one in `s_prime`, no answer carries a
/// function-only operation's rows, and each transport served a public request.
fn assert_answered_alike(
    s: &[(&'static str, u16, String)],
    s_prime: &[(&'static str, u16, String)],
) {
    assert_eq!(s.len(), s_prime.len(), "both servers answered every probe");
    let mut failures = Vec::new();
    for ((name, status, body), (_, want_status, want_body)) in s.iter().zip(s_prime) {
        if (status, body) != (want_status, want_body) {
            failures.push(format!(
                "{name}: S answered {status} {body}\n    S′ answered {want_status} {want_body}"
            ));
        }
        if body.contains("HIDDEN-p3176") {
            failures.push(format!("{name}: served a function-only operation's rows: {body}"));
        }
    }
    assert_no_failures(&failures);
    // Each transport serves both servers, so no comparison is of two refusals.
    let mut served = vec![
        ("rest items", "ROW-p3176"),
        ("federation _entities of a public entity", "ROW-p3176"),
        ("federation _service sdl", "type Item"),
        ("introspection __type Query", "\"items\""),
        ("rest openapi", "/items"),
        ("mcp tools/list", "\"name\":\"items\""),
        ("ws subscribe", "connection_ack"),
        // Answered past the first subscribe: the socket was not closed on it.
        ("ws subscribe", "\"id\":\"4\""),
    ];
    if cfg!(feature = "arrow") {
        served.push(("flight do_get items", "1 rows"));
    }
    for answers in [s, s_prime] {
        for (probe, words) in &served {
            let (_, status, body) = answers.iter().find(|(name, ..)| name == probe).unwrap();
            assert!(body.contains(words), "{probe} is served: {status} {body}");
        }
    }
}

/// A function runs as its own identity through the executor's functions view, over the
/// result cache clients read through. Its read of a view that answers by
/// `current_setting('app.user_id')` is cached under its session: a client reading the same
/// view through a public query is answered with its own row, never the function's.
#[tokio::test]
async fn a_client_is_never_served_a_functions_cached_read() {
    use fraiseql_core::{
        cache::{CacheConfig, CachedDatabaseAdapter, QueryResultCache},
        runtime::Executor,
        security::SecurityContext,
    };

    let Some(url) = try_database_url() else {
        return;
    };
    let admin = PostgresAdapter::new(&url).await.unwrap();
    for sql in [
        "DROP VIEW IF EXISTS public.v_p3176_whoami",
        "CREATE VIEW public.v_p3176_whoami AS SELECT 1 AS id, jsonb_build_object('id', \
         current_setting('app.user_id', true)) AS data",
    ] {
        exec(&admin, sql).await;
    }
    let document = json!({
        "types": [{"name": "Caller", "sql_source": "v_p3176_whoami", "fields": [
            {"name": "id", "field_type": "ID", "nullable": false}
        ]}],
        "queries": [
            {"name": "whoami", "return_type": "Caller", "returns_list": true,
             "nullable": false, "sql_source": "v_p3176_whoami", "arguments": []},
            {"name": "whoRuns", "return_type": "Caller", "returns_list": true,
             "nullable": false, "sql_source": "v_p3176_whoami", "arguments": [],
             "expose": "functions"}
        ],
        "session_variables": {"variables": [
            {"name": "app.user_id", "source": "jwt", "claim": "sub"}
        ]}
    });
    let schema =
        CompiledSchema::from_json_with_function_operations(&document.to_string(), false).unwrap();
    let cached = Arc::new(CachedDatabaseAdapter::new(
        PostgresAdapter::new(&url).await.unwrap(),
        QueryResultCache::new(CacheConfig::enabled()),
        schema.content_hash(),
    ));
    let executor = Executor::new(schema, cached);
    let identity = |user: &str| SecurityContext {
        user_id:          user.into(),
        roles:            vec![],
        tenant_id:        None,
        scopes:           vec![],
        attributes:       std::collections::HashMap::default(),
        request_id:       format!("req-{user}"),
        ip_address:       None,
        expires_at:       fraiseql_core::fraiseql_time::Timestamp::now()
            + fraiseql_core::fraiseql_time::jiff::SignedDuration::from_hours(1),
        authenticated_at: fraiseql_core::fraiseql_time::Timestamp::now(),
        issuer:           None,
        audience:         None,
        email:            None,
        display_name:     None,
    };

    let function = executor
        .for_functions()
        .execute_with_security(
            "{ whoRuns { id } }",
            None,
            &fraiseql_core::security::AdmittedCaller::for_test(
                (identity("p3176-function")).clone(),
            ),
        )
        .await
        .expect("the function's read");
    let client = executor
        .execute_with_security(
            "{ whoami { id } }",
            None,
            &fraiseql_core::security::AdmittedCaller::for_test((identity("p3176-client")).clone()),
        )
        .await
        .expect("the client's read");
    exec(&admin, "DROP VIEW public.v_p3176_whoami").await;

    assert_eq!(function["data"]["whoRuns"], json!([{"id": "p3176-function"}]), "{function}");
    assert_eq!(
        client["data"]["whoami"],
        json!([{"id": "p3176-client"}]),
        "the client is answered with its own row, not the function's cached one"
    );
}
