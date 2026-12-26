//! Protocol-level tests for the Arrow Flight service that run without a live database.
//!
//! These tests verify:
//! - `list_flights` enumerates the registered default views
//! - `get_schema` returns correct schemas and informative errors
//! - `get_flight_info` returns consistent errors for unsupported ticket types
//! - `poll_flight_info` names the target version in its error message
//! - `do_get` streams placeholder data when no database adapter is configured
//! - `list_actions` advertises all four documented admin actions
#![allow(clippy::unwrap_used, clippy::panic)] // Reason: test code, panics acceptable
#![allow(clippy::default_trait_access)] // Reason: test code uses Default::default() for struct field initialization
#![allow(clippy::cast_sign_loss)] // Reason: test data uses small positive integers

use std::sync::Arc;

use arrow_flight::{
    Criteria, Empty, FlightDescriptor, Ticket, flight_service_server::FlightService as _,
};
use async_trait::async_trait;
use fraiseql_arrow::{
    ArrowDatabaseAdapter, DatabaseResult, FlightTicket, FraiseQLFlightService,
    db::DescribedRows,
    fraiseql_time::{Timestamp, jiff::SignedDuration},
};
use futures::StreamExt as _;
use jsonwebtoken::{Algorithm, EncodingKey, Header, encode};
use serde::Serialize;
use tonic::Request;

// ---------------------------------------------------------------------------
// Mock database adapter (no live DB required)
// ---------------------------------------------------------------------------

/// Minimal mock adapter that returns two hard-coded rows for any query.
///
/// Rows match the `ta_users` schema (`id`, `email`, `name`, `created_at` — all Utf8)
/// to avoid unsupported Arrow type conversions (e.g. `Timestamp(Microsecond, UTC)`).
struct MockAdapter;

// Reason: DatabaseAdapter is defined with #[async_trait]; all implementations must match
// its transformed method signatures to satisfy the trait contract
#[async_trait]
impl ArrowDatabaseAdapter for MockAdapter
where
    MockAdapter: Send + Sync,
{
    async fn execute_described_query(&self, _sql: &str) -> DatabaseResult<DescribedRows> {
        Ok(DescribedRows::undescribed(vec![
            [
                ("id".to_string(), serde_json::json!("1")),
                ("email".to_string(), serde_json::json!("alice@example.com")),
                ("name".to_string(), serde_json::json!("Alice")),
                ("created_at".to_string(), serde_json::json!("2024-01-01T00:00:00Z")),
            ]
            .into_iter()
            .collect(),
            [
                ("id".to_string(), serde_json::json!("2")),
                ("email".to_string(), serde_json::json!("bob@example.com")),
                ("name".to_string(), serde_json::json!("Bob")),
                ("created_at".to_string(), serde_json::json!("2024-01-02T00:00:00Z")),
            ]
            .into_iter()
            .collect(),
        ]))
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

const TEST_SECRET: &str = "flight-protocol-test-secret-32-x";

/// The server's admission, standing in: each session's user runs as the principal its
/// claims build.
struct Claims;

impl fraiseql_core::security::CallerAdmission for Claims {
    fn admit<'a>(
        &'a self,
        user: &'a fraiseql_core::security::AuthenticatedUser,
        tenant_claim: Option<&'a str>,
    ) -> fraiseql_core::security::BoxFuture<
        'a,
        Result<fraiseql_core::security::AdmittedCaller, fraiseql_core::security::Unresolved>,
    > {
        let caller = fraiseql_core::security::AdmittedCaller::for_test(
            fraiseql_core::security::SecurityContext::from_token_claims(
                user,
                "flight-protocol".to_string(),
                tenant_claim,
            ),
        );
        Box::pin(async move { Ok(caller) })
    }
}

/// JWT claims matching the shape expected by `validate_session`.
#[derive(Serialize)]
struct TestClaims {
    sub:          String,
    exp:          i64,
    iat:          i64,
    scopes:       Vec<String>,
    session_type: String,
    source:       serde_json::Value,
}

/// Create a valid HS256 session token signed with the test secret.
fn make_session_token() -> String {
    let now = Timestamp::now();
    let exp = now + SignedDuration::from_mins(5);
    let claims = TestClaims {
        sub:          "protocol-test-user".to_string(),
        exp:          exp.as_second(),
        iat:          now.as_second(),
        scopes:       vec!["user".to_string()],
        session_type: "flight".to_string(),
        source:       serde_json::json!({"jti": null, "iat": null}),
    };
    encode(
        &Header::new(Algorithm::HS256),
        &claims,
        &EncodingKey::from_secret(TEST_SECRET.as_bytes()).expect("a non-empty test secret"),
    )
    .expect("Failed to encode test session token")
}

/// Encode a `FlightTicket` into a `FlightDescriptor` path entry.
/// `message`, carrying a session the service holding `TEST_SECRET` issued.
fn authorized<T>(message: T) -> Request<T> {
    let mut request = Request::new(message);
    request
        .metadata_mut()
        .insert("authorization", format!("Bearer {}", make_session_token()).parse().unwrap());
    request
}

fn descriptor_for_ticket(ticket: &FlightTicket) -> FlightDescriptor {
    let bytes = ticket.encode().expect("Failed to encode ticket");
    FlightDescriptor {
        r#type: 1, // PATH
        path:   vec![String::from_utf8_lossy(&bytes).to_string()],
        cmd:    Default::default(),
    }
}

/// Build a `Request<Ticket>` with a valid session token in the Authorization header.
fn authenticated_ticket_request(ticket: &FlightTicket) -> Request<Ticket> {
    let bytes = ticket.encode().expect("Failed to encode ticket");
    let mut req = Request::new(Ticket {
        ticket: bytes.into(),
    });
    req.metadata_mut().insert(
        "authorization",
        format!("Bearer {}", make_session_token())
            .parse()
            .expect("Failed to set auth header"),
    );
    req
}

// ---------------------------------------------------------------------------
// Tests: list_flights
// ---------------------------------------------------------------------------

/// The view a listed descriptor's path names: its `OptimizedView` ticket.
fn listed_view(path: &str) -> String {
    match FlightTicket::decode(path.as_bytes()).expect("a listed path is a ticket") {
        FlightTicket::OptimizedView { view, .. } => view,
        other => panic!("a listed path is a view's ticket, got {other:?}"),
    }
}

/// `list_flights` enumerates the four built-in views to a caller with a session.
#[tokio::test]
async fn test_list_flights_enumerates_four_default_views() {
    let service = FraiseQLFlightService::new().with_session_secret(TEST_SECRET);
    let result = service
        .list_flights(authorized(Criteria {
            expression: vec![].into(),
        }))
        .await;

    assert!(result.is_ok(), "list_flights should succeed with a session");
    let mut stream = result.unwrap().into_inner();

    let mut names: Vec<String> = Vec::new();
    while let Some(Ok(info)) = stream.next().await {
        if let Some(desc) = &info.flight_descriptor {
            if let Some(path) = desc.path.first() {
                names.push(listed_view(path));
            }
        }
    }

    assert!(names.contains(&"va_orders".to_string()), "va_orders must be listed");
    assert!(names.contains(&"va_users".to_string()), "va_users must be listed");
    assert!(names.contains(&"ta_orders".to_string()), "ta_orders must be listed");
    assert!(names.contains(&"ta_users".to_string()), "ta_users must be listed");
    assert_eq!(names.len(), 4, "Exactly 4 default views expected, got: {:?}", names);
}

// ---------------------------------------------------------------------------
/// Without a session, every metadata call is refused `Unauthenticated`, as `do_get` is.
#[tokio::test]
async fn test_metadata_calls_without_a_session_are_refused() {
    let service = FraiseQLFlightService::new().with_session_secret(TEST_SECRET);
    let ticket = FlightTicket::OptimizedView {
        view:     "va_orders".to_string(),
        filter:   None,
        order_by: None,
        limit:    None,
        offset:   None,
    };
    let listed = service
        .list_flights(Request::new(Criteria {
            expression: vec![].into(),
        }))
        .await
        .map(|_| ())
        .map_err(|status| status.code());
    let schema = service
        .get_schema(Request::new(descriptor_for_ticket(&ticket)))
        .await
        .map(|_| ())
        .map_err(|status| status.code());
    let info = service
        .get_flight_info(Request::new(descriptor_for_ticket(&ticket)))
        .await
        .map(|_| ())
        .map_err(|status| status.code());
    let poll = service
        .poll_flight_info(Request::new(descriptor_for_ticket(&ticket)))
        .await
        .map(|_| ())
        .map_err(|status| status.code());
    for (call, outcome) in [
        ("ListFlights", listed),
        ("GetSchema", schema),
        ("GetFlightInfo", info),
        ("PollFlightInfo", poll),
    ] {
        assert_eq!(outcome, Err(tonic::Code::Unauthenticated), "{call}");
    }
}

// Tests: get_schema
// ---------------------------------------------------------------------------

/// #1037 — `get_schema` refuses a `GraphQLQuery` ticket rather than advertising a
/// schema `do_get` never produces.
///
/// This test previously asserted only that the returned schema bytes were
/// non-empty, which held for the hardcoded placeholder `{id: Utf8, data: Utf8}` —
/// a shape the data stream never emits. It certified the defect.
#[tokio::test]
async fn test_get_schema_for_graphql_query_is_unimplemented() {
    let service = FraiseQLFlightService::new().with_session_secret(TEST_SECRET);
    let ticket = FlightTicket::GraphQLQuery {
        query:     "{ users { id name } }".to_string(),
        variables: None,
    };
    let result = service.get_schema(authorized(descriptor_for_ticket(&ticket))).await;

    let status = result.expect_err("get_schema for GraphQLQuery must not return a schema");
    assert_eq!(
        status.code(),
        tonic::Code::Unimplemented,
        "expected Unimplemented, got {status:?}"
    );
}

/// #1038 — `get_schema` refuses an `ObserverEvents` ticket, which advertised a
/// concrete 8-field schema for a stream the server cannot produce.
#[tokio::test]
async fn test_get_schema_for_observer_events_is_unimplemented() {
    let service = FraiseQLFlightService::new().with_session_secret(TEST_SECRET);
    let ticket = FlightTicket::ObserverEvents {
        entity_type: "Order".to_string(),
        start_date:  None,
        end_date:    None,
        limit:       None,
    };
    let result = service.get_schema(authorized(descriptor_for_ticket(&ticket))).await;

    let status = result.expect_err("get_schema for ObserverEvents must not return a schema");
    assert_eq!(
        status.code(),
        tonic::Code::Unimplemented,
        "expected Unimplemented, got {status:?}"
    );
}

/// `get_schema` for an `OptimizedView` ticket returns the registered Arrow schema.
#[tokio::test]
async fn test_get_schema_for_optimized_view_returns_schema() {
    let service = FraiseQLFlightService::new().with_session_secret(TEST_SECRET);
    let ticket = FlightTicket::OptimizedView {
        view:     "va_orders".to_string(),
        filter:   None,
        order_by: None,
        limit:    None,
        offset:   None,
    };
    let result = service.get_schema(authorized(descriptor_for_ticket(&ticket))).await;
    assert!(result.is_ok(), "get_schema for va_orders must succeed");
    assert!(!result.unwrap().into_inner().schema.is_empty());
}

/// `get_schema` for a `BulkExport` ticket returns `Unimplemented` naming `do_get`.
#[tokio::test]
async fn test_get_schema_bulk_export_returns_informative_error() {
    let service = FraiseQLFlightService::new().with_session_secret(TEST_SECRET);
    let ticket = FlightTicket::BulkExport {
        table:  "ta_orders".to_string(),
        filter: None,
        limit:  None,
        format: None,
    };
    let result = service.get_schema(authorized(descriptor_for_ticket(&ticket))).await;
    assert!(result.is_err(), "Must fail for BulkExport");

    let err = result.err().unwrap();
    assert_eq!(err.code(), tonic::Code::Unimplemented);
    assert!(
        err.message().contains("do_get"),
        "Error must mention do_get as the alternative; got: {:?}",
        err.message()
    );
}

// ---------------------------------------------------------------------------
// Tests: get_flight_info
// ---------------------------------------------------------------------------

/// `get_flight_info` for `BulkExport` must return the exact same message as `get_schema`.
#[tokio::test]
async fn test_get_flight_info_bulk_export_message_matches_get_schema() {
    let service = FraiseQLFlightService::new().with_session_secret(TEST_SECRET);
    let ticket = FlightTicket::BulkExport {
        table:  "ta_orders".to_string(),
        filter: None,
        limit:  None,
        format: None,
    };

    let get_schema_err = service
        .get_schema(authorized(descriptor_for_ticket(&ticket)))
        .await
        .expect_err("get_schema must fail for BulkExport");

    let get_flight_info_err = service
        .get_flight_info(authorized(descriptor_for_ticket(&ticket)))
        .await
        .expect_err("get_flight_info must fail for BulkExport");

    assert_eq!(
        get_schema_err.message(),
        get_flight_info_err.message(),
        "BulkExport error message must be identical in get_schema and get_flight_info"
    );
}

// ---------------------------------------------------------------------------
// Tests: poll_flight_info
// ---------------------------------------------------------------------------

/// `poll_flight_info` for a known `OptimizedView` ticket must return a completed
/// `PollInfo`: `flight_descriptor = None` (signals done) and `progress = 1.0`.
#[tokio::test]
async fn test_poll_flight_info_returns_completed_poll_info() {
    let service = FraiseQLFlightService::new().with_session_secret(TEST_SECRET);
    let ticket = FlightTicket::OptimizedView {
        view:     "va_orders".to_string(),
        filter:   None,
        order_by: None,
        limit:    None,
        offset:   None,
    };

    let poll_info = service
        .poll_flight_info(authorized(descriptor_for_ticket(&ticket)))
        .await
        .expect("poll_flight_info must succeed for a known view")
        .into_inner();

    // flight_descriptor = None means "complete, no further polling needed"
    assert!(
        poll_info.flight_descriptor.is_none(),
        "flight_descriptor must be None to signal completion"
    );
    // progress = 1.0 confirms 100 % complete
    assert_eq!(poll_info.progress, Some(1.0), "progress must be 1.0 for a synchronous response");
    // info must be populated with the FlightInfo
    assert!(poll_info.info.is_some(), "PollInfo.info must be populated");
    let info = poll_info.info.unwrap();
    assert!(!info.schema.is_empty(), "FlightInfo schema must be non-empty");
}

/// `poll_flight_info` for an unknown view must propagate `NotFound`.
#[tokio::test]
async fn test_poll_flight_info_unknown_view_returns_not_found() {
    let service = FraiseQLFlightService::new().with_session_secret(TEST_SECRET);
    let ticket = FlightTicket::OptimizedView {
        view:     "no_such_view".to_string(),
        filter:   None,
        order_by: None,
        limit:    None,
        offset:   None,
    };

    let err = service
        .poll_flight_info(authorized(descriptor_for_ticket(&ticket)))
        .await
        .expect_err("poll_flight_info must fail for unknown view");

    assert_eq!(err.code(), tonic::Code::NotFound);
}

// ---------------------------------------------------------------------------
// Tests: list_actions
// ---------------------------------------------------------------------------

/// `list_actions` advertises all four documented admin actions.
#[tokio::test]
async fn test_list_actions_includes_all_admin_actions() {
    let service = FraiseQLFlightService::new();
    let mut stream = service.list_actions(Request::new(Empty {})).await.unwrap().into_inner();

    let mut types: Vec<String> = Vec::new();
    while let Some(Ok(action_type)) = stream.next().await {
        types.push(action_type.r#type);
    }

    assert!(types.contains(&"HealthCheck".to_string()), "HealthCheck must be listed");
    assert!(types.contains(&"ClearCache".to_string()), "ClearCache must be listed");
    assert!(
        types.contains(&"RefreshSchemaRegistry".to_string()),
        "RefreshSchemaRegistry must be listed"
    );
    assert!(
        types.contains(&"GetSchemaVersions".to_string()),
        "GetSchemaVersions must be listed"
    );
}

// ---------------------------------------------------------------------------
// Tests: do_get — placeholder path (no database)
// ---------------------------------------------------------------------------

/// `do_get` with an `OptimizedView` ticket must stream Arrow data when a
/// database adapter is configured.  Uses `MockAdapter` so no live DB is needed.
/// Targets `ta_users` (all-Utf8 schema) to avoid unsupported timestamp conversion.
#[tokio::test]
async fn test_do_get_optimized_view_streams_arrow_data() {
    let mut service =
        FraiseQLFlightService::new_with_db(Arc::new(MockAdapter)).with_session_secret(TEST_SECRET);
    service.set_caller_admission(Arc::new(Claims));
    let ticket = FlightTicket::OptimizedView {
        view:     "ta_users".to_string(),
        filter:   None,
        order_by: None,
        limit:    Some(5),
        offset:   None,
    };

    let result = service.do_get(authenticated_ticket_request(&ticket)).await;
    assert!(
        result.is_ok(),
        "do_get for OptimizedView must succeed with a DB adapter; err: {:?}",
        result.as_ref().err()
    );

    let mut stream = result.unwrap().into_inner();
    // First message must be the Arrow schema
    let first = stream.next().await;
    assert!(first.is_some(), "Stream must produce at least the schema message");
    assert!(first.unwrap().is_ok(), "Schema message must be Ok");
}

/// `do_get` with an unknown view name must return `Status::not_found`.
#[tokio::test]
async fn test_do_get_unknown_view_returns_not_found() {
    let mut service = FraiseQLFlightService::new().with_session_secret(TEST_SECRET);
    service.set_caller_admission(Arc::new(Claims));
    let ticket = FlightTicket::OptimizedView {
        view:     "does_not_exist".to_string(),
        filter:   None,
        order_by: None,
        limit:    None,
        offset:   None,
    };

    let result = service.do_get(authenticated_ticket_request(&ticket)).await;
    let Err(err) = result else {
        panic!("Unknown view must fail");
    };

    assert_eq!(
        err.code(),
        tonic::Code::NotFound,
        "Unknown view must return NotFound; got: {:?}",
        err
    );
}

/// `do_get` without an Authorization header must return an authentication error.
#[tokio::test]
async fn test_do_get_without_auth_returns_error() {
    let service = FraiseQLFlightService::new().with_session_secret(TEST_SECRET);
    let ticket = FlightTicket::OptimizedView {
        view:     "va_orders".to_string(),
        filter:   None,
        order_by: None,
        limit:    None,
        offset:   None,
    };

    let bytes = ticket.encode().expect("Failed to encode ticket");
    // Request with no Authorization header
    let req = Request::new(Ticket {
        ticket: bytes.into(),
    });

    let Err(err) = service.do_get(req).await else {
        panic!("Missing auth must fail");
    };
    assert!(
        matches!(err.code(), tonic::Code::Unauthenticated | tonic::Code::InvalidArgument),
        "Missing auth must fail with Unauthenticated or InvalidArgument; got {:?}: {}",
        err.code(),
        err.message()
    );
}

// ---------------------------------------------------------------------------
// Tests: the schema's wire form
// ---------------------------------------------------------------------------

/// Every metadata call sends the schema in the IPC form the Flight spec defines (a length
/// prefix, then the flatbuffer), so arrow-flight's own decoders read back the registered
/// schema. Each call that carries one is checked.
#[tokio::test]
async fn every_metadata_call_sends_a_schema_the_reference_decoder_reads() {
    use fraiseql_arrow::arrow::datatypes::Schema;

    let service = FraiseQLFlightService::new().with_session_secret(TEST_SECRET);
    let registered = service.schema_registry().get("va_orders").unwrap();
    let descriptor = || {
        descriptor_for_ticket(&FlightTicket::OptimizedView {
            view:     "va_orders".to_string(),
            filter:   None,
            order_by: None,
            limit:    None,
            offset:   None,
        })
    };

    let schema = service.get_schema(authorized(descriptor())).await.unwrap().into_inner();
    assert_eq!(Schema::try_from(&schema).unwrap(), *registered, "get_schema");

    let info = service.get_flight_info(authorized(descriptor())).await.unwrap().into_inner();
    assert_eq!(info.try_decode_schema().unwrap(), *registered, "get_flight_info");

    let poll = service.poll_flight_info(authorized(descriptor())).await.unwrap().into_inner();
    let info = poll.info.expect("a completed poll carries its FlightInfo");
    assert_eq!(info.try_decode_schema().unwrap(), *registered, "poll_flight_info");

    let mut listed = service
        .list_flights(authorized(Criteria {
            expression: vec![].into(),
        }))
        .await
        .unwrap()
        .into_inner();
    let mut decoded = None;
    while let Some(info) = listed.next().await {
        let info = info.unwrap();
        let view = info
            .flight_descriptor
            .as_ref()
            .and_then(|d| d.path.first())
            .map(|p| listed_view(p));
        if view.as_deref() == Some("va_orders") {
            decoded = Some(info.try_decode_schema().unwrap());
        }
    }
    assert_eq!(decoded.expect("va_orders is listed"), *registered, "list_flights");
}
