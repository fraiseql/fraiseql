//! End-to-end integration tests for the gRPC transport.
#![cfg(feature = "grpc")]
//! Tests the full stack: compile schema → build descriptor → build
//! `DynamicGrpcService` → exercise gRPC requests via `tower::ServiceExt::oneshot`
//! against a `FailingAdapter` with canned row-shaped responses.

#![allow(clippy::unwrap_used, clippy::panic, clippy::missing_assert_message)] // Reason: test code, panics acceptable
#![allow(clippy::missing_panics_doc)] // Reason: test code
#![allow(clippy::missing_errors_doc)] // Reason: test code

use std::sync::Arc;

use fraiseql_core::{
    db::types::ColumnValue,
    runtime::Executor,
    schema::{CompiledSchema, GrpcConfig},
};
use fraiseql_server::routes::grpc::{self, DynamicGrpcService};
use fraiseql_test_utils::{
    failing_adapter::FailingAdapter,
    schema_builder::{
        TestFieldBuilder, TestMutationBuilder, TestQueryBuilder, TestSchemaBuilder, TestTypeBuilder,
    },
};
use http_body_util::BodyExt as _;
use prost::Message as _;
use prost_reflect::prost_types::{
    DescriptorProto, FieldDescriptorProto, FileDescriptorProto, FileDescriptorSet,
    MethodDescriptorProto, ServiceDescriptorProto, field_descriptor_proto,
};
use tower::ServiceExt as _;

// ---------------------------------------------------------------------------
// Constants
// ---------------------------------------------------------------------------

const PACKAGE: &str = "fraiseql.v1";
const SERVICE_NAME: &str = "fraiseql.v1.FraiseqlService";

// ---------------------------------------------------------------------------
// Helper: build a CompiledSchema with gRPC enabled and a single User type
// ---------------------------------------------------------------------------

/// The records the process's audit logger was given: every service this binary builds
/// starts at [`builder`], which installs it first, so no call can write a record before it
/// is the logger (the logger is set once, by whichever writes first).
#[cfg(feature = "auth")]
struct Ledger {
    entries: std::sync::Mutex<Vec<fraiseql_auth::audit::logger::AuditEntry>>,
}

#[cfg(feature = "auth")]
impl fraiseql_auth::audit::logger::AuditLogger for Ledger {
    fn log_entry(&self, entry: fraiseql_auth::audit::logger::AuditEntry) {
        self.entries.lock().unwrap().push(entry);
    }
}

#[cfg(feature = "auth")]
static LEDGER: std::sync::LazyLock<Arc<Ledger>> = std::sync::LazyLock::new(|| {
    let ledger = Arc::new(Ledger {
        entries: std::sync::Mutex::new(Vec::new()),
    });
    fraiseql_auth::audit::logger::init_audit_logger(ledger.clone());
    ledger
});

/// The builder every service in this binary starts from, once the audit ledger is the
/// process's logger.
#[cfg_attr(not(feature = "auth"), allow(clippy::missing_const_for_fn))] // Reason: with `auth` the body installs the ledger, which a const fn cannot
fn builder(
    executor: Arc<Executor>,
    #[cfg(feature = "auth")] identity: fraiseql_server::identity::RequestIdentity,
    error_sanitizer: Arc<fraiseql_server::config::ErrorSanitizer>,
) -> grpc::GrpcServiceBuilder {
    #[cfg(feature = "auth")]
    std::sync::LazyLock::force(&LEDGER);
    grpc::GrpcServiceBuilder::new(
        executor,
        #[cfg(feature = "auth")]
        identity,
        error_sanitizer,
        grpc::GrpcTenancy::Single,
    )
}

/// The service over `executor`, with an empty identity under `auth`.
///
/// #1336 gave the constructor a required identity argument — required rather than a
/// setter, so an embedder mounting gRPC has to decide about it instead of inheriting
/// nothing by omission. These tests all pass an empty one: none of them configures
/// enrichment or role assignments, and the point of each is the transport.
fn service_for_test(
    executor: Arc<Executor>,
    oidc_validator: Option<Arc<fraiseql_core::security::OidcValidator>>,
    rate_limiter: Option<Arc<fraiseql_server::middleware::RateLimiter>>,
) -> Result<Option<grpc::GrpcServices>, fraiseql_core::error::FraiseQLError> {
    service_sanitizing(
        executor,
        oidc_validator,
        rate_limiter,
        fraiseql_server::config::ErrorSanitizer::disabled(),
    )
}

/// [`service_for_test`] with the deployment's error sanitizer.
fn service_sanitizing(
    executor: Arc<Executor>,
    oidc_validator: Option<Arc<fraiseql_core::security::OidcValidator>>,
    rate_limiter: Option<Arc<fraiseql_server::middleware::RateLimiter>>,
    error_sanitizer: fraiseql_server::config::ErrorSanitizer,
) -> Result<Option<grpc::GrpcServices>, fraiseql_core::error::FraiseQLError> {
    let mut builder = builder(
        executor,
        #[cfg(feature = "auth")]
        fraiseql_server::identity::RequestIdentity::default(),
        Arc::new(error_sanitizer),
    );
    if let Some(validator) = oidc_validator {
        builder = builder.oidc_validator(validator);
    }
    if let Some(limiter) = rate_limiter {
        builder = builder.rate_limiter(limiter);
    }
    builder.build()
}

/// An `Executor` carrying the deployment's configured RLS policy.
///
/// #1351 routed the gRPC read arms through the engine, so the policy a read applies
/// is the one on `RuntimeConfig` — which is what #1348 was about. These tests used to
/// hand the policy to the handler as an argument; passing it through the executor is
/// the same assertion made one layer closer to how a deployment actually configures it.
fn executor_with_policy<
    A: fraiseql_core::db::traits::DatabaseAdapter + fraiseql_core::db::traits::Writer + 'static,
>(
    schema: &CompiledSchema,
    adapter: Arc<A>,
    rls_policy: Option<Arc<dyn fraiseql_core::security::RLSPolicy>>,
) -> Executor {
    Executor::with_config(
        schema.clone(),
        adapter,
        fraiseql_core::runtime::RuntimeConfig {
            rls_policy,
            ..fraiseql_core::runtime::RuntimeConfig::default()
        },
    )
}

fn build_grpc_schema(descriptor_path: &str) -> CompiledSchema {
    let mut schema = TestSchemaBuilder::new()
        .with_query(TestQueryBuilder::new("user", "User").build())
        .with_query(TestQueryBuilder::new("users", "User").returns_list(true).build())
        .with_mutation(
            TestMutationBuilder::new("createUser", "User")
                .with_sql_source("fn_create_user")
                .build(),
        )
        .with_type(
            TestTypeBuilder::new("User", "tb_users")
                .with_field(
                    TestFieldBuilder::new("id", fraiseql_core::schema::FieldType::Id).build(),
                )
                .with_field(
                    TestFieldBuilder::new("name", fraiseql_core::schema::FieldType::String).build(),
                )
                .with_field(
                    TestFieldBuilder::nullable("email", fraiseql_core::schema::FieldType::String)
                        .build(),
                )
                .with_field(
                    TestFieldBuilder::new("age", fraiseql_core::schema::FieldType::Int).build(),
                )
                .build(),
        )
        .build();

    schema.grpc_config = Some(GrpcConfig {
        enabled: true,
        descriptor_path: descriptor_path.to_string(),
        ..GrpcConfig::default()
    });

    schema.build_indexes();
    schema
}

// ---------------------------------------------------------------------------
// Helper: build a FileDescriptorSet with User message, request/response
// messages, and FraiseqlService with GetUser and ListUsers RPCs
// ---------------------------------------------------------------------------

fn build_descriptor_set() -> FileDescriptorSet {
    // User message: fields sorted alphabetically (age=1, email=2, id=3, name=4)
    let user_msg = DescriptorProto {
        name: Some("User".into()),
        field: vec![
            FieldDescriptorProto {
                name: Some("age".into()),
                number: Some(1),
                r#type: Some(field_descriptor_proto::Type::Int32.into()),
                label: Some(field_descriptor_proto::Label::Optional.into()),
                ..Default::default()
            },
            FieldDescriptorProto {
                name: Some("email".into()),
                number: Some(2),
                r#type: Some(field_descriptor_proto::Type::String.into()),
                label: Some(field_descriptor_proto::Label::Optional.into()),
                ..Default::default()
            },
            FieldDescriptorProto {
                name: Some("id".into()),
                number: Some(3),
                r#type: Some(field_descriptor_proto::Type::String.into()),
                label: Some(field_descriptor_proto::Label::Optional.into()),
                ..Default::default()
            },
            FieldDescriptorProto {
                name: Some("name".into()),
                number: Some(4),
                r#type: Some(field_descriptor_proto::Type::String.into()),
                label: Some(field_descriptor_proto::Label::Optional.into()),
                ..Default::default()
            },
        ],
        ..Default::default()
    };

    // GetUserRequest (for single-item query "user" → GetUser)
    let get_user_request = DescriptorProto {
        name: Some("GetUserRequest".into()),
        field: vec![FieldDescriptorProto {
            name: Some("id".into()),
            number: Some(1),
            r#type: Some(field_descriptor_proto::Type::String.into()),
            label: Some(field_descriptor_proto::Label::Optional.into()),
            ..Default::default()
        }],
        ..Default::default()
    };

    // ListUsersRequest (for list query "users" → ListUsers)
    let list_users_request = DescriptorProto {
        name: Some("ListUsersRequest".into()),
        field: vec![
            FieldDescriptorProto {
                name: Some("limit".into()),
                number: Some(1),
                r#type: Some(field_descriptor_proto::Type::Int32.into()),
                label: Some(field_descriptor_proto::Label::Optional.into()),
                ..Default::default()
            },
            FieldDescriptorProto {
                name: Some("offset".into()),
                number: Some(2),
                r#type: Some(field_descriptor_proto::Type::Int32.into()),
                label: Some(field_descriptor_proto::Label::Optional.into()),
                ..Default::default()
            },
        ],
        ..Default::default()
    };

    // ListUsersResponse: repeated User items = 1; int32 total_count = 2;
    let list_users_response = DescriptorProto {
        name: Some("ListUsersResponse".into()),
        field: vec![
            FieldDescriptorProto {
                name: Some("items".into()),
                number: Some(1),
                r#type: Some(field_descriptor_proto::Type::Message.into()),
                label: Some(field_descriptor_proto::Label::Repeated.into()),
                type_name: Some(".fraiseql.v1.User".into()),
                ..Default::default()
            },
            FieldDescriptorProto {
                name: Some("total_count".into()),
                number: Some(2),
                r#type: Some(field_descriptor_proto::Type::Int32.into()),
                label: Some(field_descriptor_proto::Label::Optional.into()),
                ..Default::default()
            },
        ],
        ..Default::default()
    };

    // CreateUserRequest (for mutation "createUser" → CreateUser)
    let create_user_request = DescriptorProto {
        name: Some("CreateUserRequest".into()),
        field: vec![
            FieldDescriptorProto {
                name: Some("name".into()),
                number: Some(1),
                r#type: Some(field_descriptor_proto::Type::String.into()),
                label: Some(field_descriptor_proto::Label::Optional.into()),
                ..Default::default()
            },
            FieldDescriptorProto {
                name: Some("email".into()),
                number: Some(2),
                r#type: Some(field_descriptor_proto::Type::String.into()),
                label: Some(field_descriptor_proto::Label::Optional.into()),
                ..Default::default()
            },
        ],
        ..Default::default()
    };

    // MutationResponse: bool success = 1; optional string id = 2; optional string error = 3;
    let mutation_response = DescriptorProto {
        name: Some("MutationResponse".into()),
        field: vec![
            FieldDescriptorProto {
                name: Some("success".into()),
                number: Some(1),
                r#type: Some(field_descriptor_proto::Type::Bool.into()),
                label: Some(field_descriptor_proto::Label::Optional.into()),
                ..Default::default()
            },
            FieldDescriptorProto {
                name: Some("id".into()),
                number: Some(2),
                r#type: Some(field_descriptor_proto::Type::String.into()),
                label: Some(field_descriptor_proto::Label::Optional.into()),
                ..Default::default()
            },
            FieldDescriptorProto {
                name: Some("error".into()),
                number: Some(3),
                r#type: Some(field_descriptor_proto::Type::String.into()),
                label: Some(field_descriptor_proto::Label::Optional.into()),
                ..Default::default()
            },
        ],
        ..Default::default()
    };

    // Service definition
    let service = ServiceDescriptorProto {
        name: Some("FraiseqlService".into()),
        method: vec![
            MethodDescriptorProto {
                name: Some("GetUser".into()),
                input_type: Some(".fraiseql.v1.GetUserRequest".into()),
                output_type: Some(".fraiseql.v1.User".into()),
                ..Default::default()
            },
            MethodDescriptorProto {
                name: Some("ListUsers".into()),
                input_type: Some(".fraiseql.v1.ListUsersRequest".into()),
                output_type: Some(".fraiseql.v1.User".into()),
                server_streaming: Some(true),
                ..Default::default()
            },
            MethodDescriptorProto {
                name: Some("CreateUser".into()),
                input_type: Some(".fraiseql.v1.CreateUserRequest".into()),
                output_type: Some(".fraiseql.v1.MutationResponse".into()),
                ..Default::default()
            },
        ],
        ..Default::default()
    };

    let file = FileDescriptorProto {
        name: Some("service.proto".into()),
        package: Some(PACKAGE.into()),
        syntax: Some("proto3".into()),
        message_type: vec![
            user_msg,
            get_user_request,
            list_users_request,
            list_users_response,
            create_user_request,
            mutation_response,
        ],
        service: vec![service],
        ..Default::default()
    };

    FileDescriptorSet { file: vec![file] }
}

/// Write the descriptor to a temp file and return the path.
fn write_descriptor(dir: &std::path::Path) -> String {
    let fds = build_descriptor_set();
    let bytes = fds.encode_to_vec();
    let path = dir.join("descriptor.binpb");
    std::fs::write(&path, &bytes).expect("write descriptor");
    path.to_string_lossy().into_owned()
}

// ---------------------------------------------------------------------------
// Helper: build service + adapter with canned row data
// ---------------------------------------------------------------------------

fn build_service(adapter: FailingAdapter, schema: CompiledSchema) -> DynamicGrpcService {
    let schema = Arc::new(schema);
    let adapter = Arc::new(adapter);

    let services = service_for_test(
        Arc::new(Executor::new((*schema).clone(), Arc::clone(&adapter))),
        None,
        None,
    )
    .expect("the service should build")
    .expect("gRPC should be enabled");

    assert_eq!(services.service_name, SERVICE_NAME);
    services.service
}

// ---------------------------------------------------------------------------
// Helper: build a gRPC request with framed body
// ---------------------------------------------------------------------------

fn grpc_request(method: &str, msg_bytes: &[u8]) -> http::Request<tonic::body::Body> {
    // gRPC frame: 1 byte compression flag + 4 bytes big-endian length + payload
    let mut framed = Vec::with_capacity(5 + msg_bytes.len());
    framed.push(0); // no compression
    let len = u32::try_from(msg_bytes.len()).unwrap();
    framed.extend_from_slice(&len.to_be_bytes());
    framed.extend_from_slice(msg_bytes);

    let uri = format!("/{SERVICE_NAME}/{method}");

    http::Request::builder()
        .method("POST")
        .uri(&uri)
        .header("content-type", "application/grpc")
        .header("te", "trailers")
        .body(tonic::body::Body::new(axum::body::Body::from(framed)))
        .unwrap()
}

/// Send a gRPC request through the service and return (`status_code`, `grpc_status`, `body_bytes`).
async fn send_grpc(
    svc: &DynamicGrpcService,
    method: &str,
    msg_bytes: &[u8],
) -> (http::StatusCode, Option<String>, Vec<u8>) {
    let req = grpc_request(method, msg_bytes);
    let response = svc.clone().oneshot(req).await.expect("service call should not error");

    let status = response.status();
    let grpc_status = response
        .headers()
        .get("grpc-status")
        .and_then(|v| v.to_str().ok())
        .map(String::from);

    let body_bytes =
        response.into_body().collect().await.expect("collect body").to_bytes().to_vec();

    (status, grpc_status, body_bytes)
}

/// Decode multiple gRPC frames from a streaming response body.
///
/// Each frame: 1 byte compression flag + 4 bytes big-endian length + payload.
/// Returns a vec of decoded `DynamicMessage` values.
fn decode_streaming_frames(body: &[u8], message_name: &str) -> Vec<prost_reflect::DynamicMessage> {
    let fds = build_descriptor_set();
    let pool = prost_reflect::DescriptorPool::decode(fds.encode_to_vec().as_slice()).unwrap();
    let desc = pool
        .get_message_by_name(&format!("{PACKAGE}.{message_name}"))
        .unwrap_or_else(|| panic!("Message {message_name} not found in pool"));

    let mut messages = Vec::new();
    let mut offset = 0;
    while offset + 5 <= body.len() {
        // byte 0: compression flag (skip)
        let _ = body[offset];
        let len = u32::from_be_bytes([
            body[offset + 1],
            body[offset + 2],
            body[offset + 3],
            body[offset + 4],
        ]) as usize;
        offset += 5;
        if offset + len > body.len() {
            break;
        }
        let msg_bytes = &body[offset..offset + len];
        let msg = prost_reflect::DynamicMessage::decode(desc.clone(), msg_bytes)
            .expect("decode streaming frame");
        messages.push(msg);
        offset += len;
    }
    messages
}

/// Send a gRPC request and collect the full streaming response.
///
/// Returns (`grpc_status_from_trailers`, `body_bytes_without_trailers`).
/// For streaming responses, `grpc-status` arrives via HTTP/2 trailers
/// (extracted by `http_body_util`), not headers.
async fn send_grpc_streaming(
    svc: &DynamicGrpcService,
    method: &str,
    msg_bytes: &[u8],
) -> (Option<String>, Vec<u8>) {
    let req = grpc_request(method, msg_bytes);
    let response = svc.clone().oneshot(req).await.expect("service call should not error");

    // Check for grpc-status in headers (Trailers-Only error responses).
    let header_status = response
        .headers()
        .get("grpc-status")
        .and_then(|v| v.to_str().ok())
        .map(String::from);

    // Collect the entire body and extract trailers.
    let collected = response.into_body().collect().await.expect("collect body");

    let trailer_status = collected
        .trailers()
        .and_then(|t| t.get("grpc-status"))
        .and_then(|v| v.to_str().ok())
        .map(String::from);

    let data_bytes = collected.to_bytes().to_vec();

    // Prefer trailer status (streaming), fall back to header status (error).
    let status = trailer_status.or(header_status);
    (status, data_bytes)
}

/// Decode a gRPC response body (skip 5-byte frame header) into a `DynamicMessage`.
fn decode_response(body: &[u8], message_name: &str) -> prost_reflect::DynamicMessage {
    assert!(body.len() >= 5, "gRPC response body too short: {} bytes", body.len());
    let msg_bytes = &body[5..];

    let fds = build_descriptor_set();
    let pool = prost_reflect::DescriptorPool::decode(fds.encode_to_vec().as_slice()).unwrap();
    let desc = pool
        .get_message_by_name(&format!("{PACKAGE}.{message_name}"))
        .unwrap_or_else(|| panic!("Message {message_name} not found in pool"));

    prost_reflect::DynamicMessage::decode(desc, msg_bytes).expect("decode response message")
}

// ---------------------------------------------------------------------------
// Canned row data
// ---------------------------------------------------------------------------

fn alice_row() -> Vec<ColumnValue> {
    vec![
        ColumnValue::Text("a1b2c3".into()), // id (Uuid rendered as text by handler)
        ColumnValue::Text("Alice".into()),  // name
        ColumnValue::Text("alice@example.com".into()), // email
        ColumnValue::Int32(30),             // age
    ]
}

fn bob_row() -> Vec<ColumnValue> {
    vec![
        ColumnValue::Text("d4e5f6".into()),
        ColumnValue::Text("Bob".into()),
        ColumnValue::Null, // email is null
        ColumnValue::Int32(25),
    ]
}

// ═══════════════════════════════════════════════════════════════════════════
// Tests
// ═══════════════════════════════════════════════════════════════════════════

#[tokio::test]
async fn get_user_returns_single_row() {
    let tmp = tempfile::tempdir().unwrap();
    let desc_path = write_descriptor(tmp.path());
    let schema = build_grpc_schema(&desc_path);

    let adapter = FailingAdapter::new().with_row_response("vr_tb_users", vec![alice_row()]);

    let svc = build_service(adapter, schema);

    // Build an empty GetUserRequest (no filter fields set).
    let fds = build_descriptor_set();
    let pool = prost_reflect::DescriptorPool::decode(fds.encode_to_vec().as_slice()).unwrap();
    let req_desc = pool.get_message_by_name("fraiseql.v1.GetUserRequest").unwrap();
    let req_msg = prost_reflect::DynamicMessage::new(req_desc);
    let req_bytes = req_msg.encode_to_vec();

    let (status, grpc_status, body) = send_grpc(&svc, "GetUser", &req_bytes).await;

    assert_eq!(status, http::StatusCode::OK);
    assert_eq!(grpc_status.as_deref(), Some("0"), "gRPC status should be OK");

    // Decode response as a User message (GetUser returns User directly).
    let response = decode_response(&body, "User");

    let user_desc = pool.get_message_by_name("fraiseql.v1.User").unwrap();
    let id_field = user_desc.get_field_by_name("id").unwrap();
    let name_field = user_desc.get_field_by_name("name").unwrap();
    let email_field = user_desc.get_field_by_name("email").unwrap();
    let age_field = user_desc.get_field_by_name("age").unwrap();

    assert_eq!(
        response.get_field(&id_field).into_owned(),
        prost_reflect::Value::String("a1b2c3".into())
    );
    assert_eq!(
        response.get_field(&name_field).into_owned(),
        prost_reflect::Value::String("Alice".into())
    );
    assert_eq!(
        response.get_field(&email_field).into_owned(),
        prost_reflect::Value::String("alice@example.com".into())
    );
    assert_eq!(response.get_field(&age_field).into_owned(), prost_reflect::Value::I32(30));
}

#[tokio::test]
async fn list_users_streams_individual_rows() {
    let tmp = tempfile::tempdir().unwrap();
    let desc_path = write_descriptor(tmp.path());
    let schema = build_grpc_schema(&desc_path);

    let adapter =
        FailingAdapter::new().with_row_response("vr_tb_users", vec![alice_row(), bob_row()]);

    let svc = build_service(adapter, schema);

    // Build an empty ListUsersRequest.
    let fds = build_descriptor_set();
    let pool = prost_reflect::DescriptorPool::decode(fds.encode_to_vec().as_slice()).unwrap();
    let req_desc = pool.get_message_by_name("fraiseql.v1.ListUsersRequest").unwrap();
    let req_msg = prost_reflect::DynamicMessage::new(req_desc);
    let req_bytes = req_msg.encode_to_vec();

    let (grpc_status, body) = send_grpc_streaming(&svc, "ListUsers", &req_bytes).await;

    assert_eq!(grpc_status.as_deref(), Some("0"), "gRPC streaming should return OK");

    // Decode streaming frames — each frame is an individual User message.
    let users = decode_streaming_frames(&body, "User");
    assert_eq!(users.len(), 2, "Expected 2 streamed User messages");

    let user_desc = pool.get_message_by_name("fraiseql.v1.User").unwrap();
    let name_field = user_desc.get_field_by_name("name").unwrap();

    // First: Alice
    assert_eq!(
        users[0].get_field(&name_field).into_owned(),
        prost_reflect::Value::String("Alice".into())
    );

    // Second: Bob
    assert_eq!(
        users[1].get_field(&name_field).into_owned(),
        prost_reflect::Value::String("Bob".into())
    );

    // Bob's email is null — field should be unset.
    let email_field = user_desc.get_field_by_name("email").unwrap();
    assert!(!users[1].has_field(&email_field), "Bob's email should be unset (null)");
}

#[tokio::test]
async fn get_user_empty_result_returns_default_message() {
    let tmp = tempfile::tempdir().unwrap();
    let desc_path = write_descriptor(tmp.path());
    let schema = build_grpc_schema(&desc_path);

    // No canned rows — adapter returns empty.
    let adapter = FailingAdapter::new();
    let svc = build_service(adapter, schema);

    let fds = build_descriptor_set();
    let pool = prost_reflect::DescriptorPool::decode(fds.encode_to_vec().as_slice()).unwrap();
    let req_desc = pool.get_message_by_name("fraiseql.v1.GetUserRequest").unwrap();
    let req_msg = prost_reflect::DynamicMessage::new(req_desc);
    let req_bytes = req_msg.encode_to_vec();

    let (status, grpc_status, body) = send_grpc(&svc, "GetUser", &req_bytes).await;

    assert_eq!(status, http::StatusCode::OK);
    assert_eq!(grpc_status.as_deref(), Some("0"));

    // Response should be a User with all default values (no fields set).
    let response = decode_response(&body, "User");
    let user_desc = pool.get_message_by_name("fraiseql.v1.User").unwrap();
    let id_field = user_desc.get_field_by_name("id").unwrap();
    assert!(!response.has_field(&id_field), "Empty result should leave fields unset");
}

#[tokio::test]
async fn list_users_empty_result_streams_zero_messages() {
    let tmp = tempfile::tempdir().unwrap();
    let desc_path = write_descriptor(tmp.path());
    let schema = build_grpc_schema(&desc_path);

    let adapter = FailingAdapter::new();
    let svc = build_service(adapter, schema);

    let fds = build_descriptor_set();
    let pool = prost_reflect::DescriptorPool::decode(fds.encode_to_vec().as_slice()).unwrap();
    let req_desc = pool.get_message_by_name("fraiseql.v1.ListUsersRequest").unwrap();
    let req_msg = prost_reflect::DynamicMessage::new(req_desc);
    let req_bytes = req_msg.encode_to_vec();

    let (grpc_status, body) = send_grpc_streaming(&svc, "ListUsers", &req_bytes).await;

    assert_eq!(grpc_status.as_deref(), Some("0"), "Empty stream should return OK");

    // No data frames expected — just trailers.
    let users = decode_streaming_frames(&body, "User");
    assert_eq!(users.len(), 0, "Empty result should stream zero messages");
}

#[tokio::test]
async fn unknown_method_returns_unimplemented() {
    let tmp = tempfile::tempdir().unwrap();
    let desc_path = write_descriptor(tmp.path());
    let schema = build_grpc_schema(&desc_path);

    let adapter = FailingAdapter::new();
    let svc = build_service(adapter, schema);

    let (status, grpc_status, _body) = send_grpc(&svc, "NonExistentMethod", &[]).await;

    assert_eq!(status, http::StatusCode::OK); // gRPC always returns 200
    // gRPC status 12 = UNIMPLEMENTED
    assert_eq!(grpc_status.as_deref(), Some("12"));
}

#[tokio::test]
async fn short_body_returns_invalid_argument() {
    let tmp = tempfile::tempdir().unwrap();
    let desc_path = write_descriptor(tmp.path());
    let schema = build_grpc_schema(&desc_path);

    let adapter = FailingAdapter::new();
    let svc = build_service(adapter, schema);

    // Send a request with only 3 bytes (less than the 5-byte gRPC frame header).
    let short_body = vec![0u8, 0, 0];
    let uri = format!("/{SERVICE_NAME}/GetUser");
    let req = http::Request::builder()
        .method("POST")
        .uri(&uri)
        .header("content-type", "application/grpc")
        .body(tonic::body::Body::new(axum::body::Body::from(short_body)))
        .unwrap();

    let response = svc.clone().oneshot(req).await.unwrap();
    let grpc_status = response
        .headers()
        .get("grpc-status")
        .and_then(|v| v.to_str().ok())
        .map(String::from);

    // gRPC status 3 = INVALID_ARGUMENT
    assert_eq!(grpc_status.as_deref(), Some("3"));
}

#[tokio::test]
async fn grpc_disabled_returns_none() {
    let tmp = tempfile::tempdir().unwrap();
    let desc_path = write_descriptor(tmp.path());
    let mut schema = build_grpc_schema(&desc_path);

    // Disable gRPC
    schema.grpc_config.as_mut().unwrap().enabled = false;

    let adapter = FailingAdapter::new();
    let result = service_for_test(Arc::new(Executor::new(schema, Arc::new(adapter))), None, None)
        .expect("should not error");
    assert!(result.is_none(), "Disabled gRPC should return None");
}

#[tokio::test]
async fn no_grpc_config_returns_none() {
    let mut schema = TestSchemaBuilder::new()
        .with_type(
            TestTypeBuilder::new("User", "tb_users")
                .with_field(
                    TestFieldBuilder::new("id", fraiseql_core::schema::FieldType::Id).build(),
                )
                .build(),
        )
        .build();
    schema.grpc_config = None;

    let adapter = FailingAdapter::new();
    let result = service_for_test(Arc::new(Executor::new(schema, Arc::new(adapter))), None, None)
        .expect("should not error");
    assert!(result.is_none(), "No gRPC config should return None");
}

#[tokio::test]
async fn adapter_failure_propagates_as_grpc_error() {
    let tmp = tempfile::tempdir().unwrap();
    let desc_path = write_descriptor(tmp.path());
    let schema = build_grpc_schema(&desc_path);

    // Configure adapter to fail on the first query.
    let adapter = FailingAdapter::new().fail_on_query(0);
    let svc = build_service(adapter, schema);

    let fds = build_descriptor_set();
    let pool = prost_reflect::DescriptorPool::decode(fds.encode_to_vec().as_slice()).unwrap();
    let req_desc = pool.get_message_by_name("fraiseql.v1.GetUserRequest").unwrap();
    let req_msg = prost_reflect::DynamicMessage::new(req_desc);
    let req_bytes = req_msg.encode_to_vec();

    let (status, grpc_status, _body) = send_grpc(&svc, "GetUser", &req_bytes).await;

    assert_eq!(status, http::StatusCode::OK); // gRPC always returns 200
    // gRPC status 13 = INTERNAL
    assert_eq!(grpc_status.as_deref(), Some("13"));
}

#[tokio::test]
async fn a_read_targets_the_row_shaped_view_end_to_end() {
    let tmp = tempfile::tempdir().unwrap();
    let desc_path = write_descriptor(tmp.path());
    let schema = build_grpc_schema(&desc_path);

    let adapter = FailingAdapter::new().with_row_response("vr_tb_users", vec![alice_row()]);

    let svc = build_service(adapter.clone(), schema);

    // Send a GetUser request — the adapter should receive a query to "vr_tb_users".
    let fds = build_descriptor_set();
    let pool = prost_reflect::DescriptorPool::decode(fds.encode_to_vec().as_slice()).unwrap();
    let req_desc = pool.get_message_by_name("fraiseql.v1.GetUserRequest").unwrap();
    let req_msg = prost_reflect::DynamicMessage::new(req_desc);
    let req_bytes = req_msg.encode_to_vec();

    let (_status, grpc_status, _body) = send_grpc(&svc, "GetUser", &req_bytes).await;
    assert_eq!(grpc_status.as_deref(), Some("0"));

    // The view is now the engine's to derive (#1351) — the dispatch table no longer
    // carries one. This pins that the object reached end-to-end is still the
    // row-shaped view, not the query's JSONB `sql_source`, which would answer every
    // field as NULL rather than failing.
    let queries = adapter.recorded_queries();
    assert_eq!(queries, vec!["vr_tb_users"]);
}

// ═══════════════════════════════════════════════════════════════════════════
// Mutation tests
// ═══════════════════════════════════════════════════════════════════════════

#[tokio::test]
async fn create_user_mutation_returns_mutation_response() {
    let tmp = tempfile::tempdir().unwrap();
    let desc_path = write_descriptor(tmp.path());
    let schema = build_grpc_schema(&desc_path);

    // Canned function response: canonical mutation_response row.
    let mut function_row = std::collections::HashMap::new();
    function_row.insert("succeeded".to_string(), serde_json::json!(true));
    function_row.insert("state_changed".to_string(), serde_json::json!(true));
    function_row.insert(
        "entity_id".to_string(),
        serde_json::json!("3f2504e0-4f89-11d3-9a0c-0305e82c3301"),
    );

    let adapter =
        FailingAdapter::new().with_function_response("fn_create_user", vec![function_row]);

    let svc = build_service(adapter, schema);

    // Build a CreateUserRequest with name and email fields.
    let fds = build_descriptor_set();
    let pool = prost_reflect::DescriptorPool::decode(fds.encode_to_vec().as_slice()).unwrap();
    let req_desc = pool.get_message_by_name("fraiseql.v1.CreateUserRequest").unwrap();
    let mut req_msg = prost_reflect::DynamicMessage::new(req_desc.clone());

    let name_field = req_desc.get_field_by_name("name").unwrap();
    req_msg.set_field(&name_field, prost_reflect::Value::String("Charlie".into()));

    let email_field = req_desc.get_field_by_name("email").unwrap();
    req_msg.set_field(&email_field, prost_reflect::Value::String("charlie@example.com".into()));

    let req_bytes = req_msg.encode_to_vec();

    let (status, grpc_status, body) = send_grpc(&svc, "CreateUser", &req_bytes).await;

    assert_eq!(status, http::StatusCode::OK);
    assert_eq!(grpc_status.as_deref(), Some("0"), "gRPC status should be OK");

    // Decode response as MutationResponse.
    let response = decode_response(&body, "MutationResponse");
    let resp_desc = pool.get_message_by_name("fraiseql.v1.MutationResponse").unwrap();

    let success_field = resp_desc.get_field_by_name("success").unwrap();
    assert_eq!(
        response.get_field(&success_field).into_owned(),
        prost_reflect::Value::Bool(true)
    );

    let id_field = resp_desc.get_field_by_name("id").unwrap();
    assert_eq!(
        response.get_field(&id_field).into_owned(),
        prost_reflect::Value::String("3f2504e0-4f89-11d3-9a0c-0305e82c3301".into()),
        "the envelope's entity_id reaches the wire — #1330 routes the write through the \
         chokepoint, which parses that column as a UUID"
    );
}

#[tokio::test]
async fn create_user_mutation_failure_returns_error_in_response() {
    let tmp = tempfile::tempdir().unwrap();
    let desc_path = write_descriptor(tmp.path());
    let schema = build_grpc_schema(&desc_path);

    // Canned function response: failure case.
    let mut function_row = std::collections::HashMap::new();
    function_row.insert("succeeded".to_string(), serde_json::json!(false));
    function_row.insert("state_changed".to_string(), serde_json::json!(false));
    function_row.insert("error_class".to_string(), serde_json::json!("conflict"));
    function_row.insert("message".to_string(), serde_json::json!("email already exists"));

    let adapter =
        FailingAdapter::new().with_function_response("fn_create_user", vec![function_row]);

    let svc = build_service(adapter, schema);

    let fds = build_descriptor_set();
    let pool = prost_reflect::DescriptorPool::decode(fds.encode_to_vec().as_slice()).unwrap();
    let req_desc = pool.get_message_by_name("fraiseql.v1.CreateUserRequest").unwrap();
    let req_msg = prost_reflect::DynamicMessage::new(req_desc);
    let req_bytes = req_msg.encode_to_vec();

    let (status, grpc_status, body) = send_grpc(&svc, "CreateUser", &req_bytes).await;

    assert_eq!(status, http::StatusCode::OK);
    assert_eq!(grpc_status.as_deref(), Some("0"));

    let response = decode_response(&body, "MutationResponse");
    let resp_desc = pool.get_message_by_name("fraiseql.v1.MutationResponse").unwrap();

    let success_field = resp_desc.get_field_by_name("success").unwrap();
    assert_eq!(
        response.get_field(&success_field).into_owned(),
        prost_reflect::Value::Bool(false)
    );

    let error_field = resp_desc.get_field_by_name("error").unwrap();
    assert_eq!(
        response.get_field(&error_field).into_owned(),
        prost_reflect::Value::String("email already exists".into())
    );
}

#[tokio::test]
async fn mutation_adapter_failure_propagates_as_grpc_error() {
    let tmp = tempfile::tempdir().unwrap();
    let desc_path = write_descriptor(tmp.path());
    let schema = build_grpc_schema(&desc_path);

    // Configure adapter to fail on function call.
    let adapter = FailingAdapter::new().fail_on_query(0);
    let svc = build_service(adapter, schema);

    let fds = build_descriptor_set();
    let pool = prost_reflect::DescriptorPool::decode(fds.encode_to_vec().as_slice()).unwrap();
    let req_desc = pool.get_message_by_name("fraiseql.v1.CreateUserRequest").unwrap();
    let req_msg = prost_reflect::DynamicMessage::new(req_desc);
    let req_bytes = req_msg.encode_to_vec();

    let (status, grpc_status, _body) = send_grpc(&svc, "CreateUser", &req_bytes).await;

    assert_eq!(status, http::StatusCode::OK);
    // gRPC status 13 = INTERNAL
    assert_eq!(grpc_status.as_deref(), Some("13"));
}

#[tokio::test]
async fn all_three_rpcs_are_callable() {
    let tmp = tempfile::tempdir().unwrap();
    let desc_path = write_descriptor(tmp.path());
    let schema = build_grpc_schema(&desc_path);

    let mut function_row = std::collections::HashMap::new();
    function_row.insert("succeeded".to_string(), serde_json::json!(true));
    function_row.insert("state_changed".to_string(), serde_json::json!(true));
    function_row.insert(
        "entity_id".to_string(),
        serde_json::json!("3f2504e0-4f89-11d3-9a0c-0305e82c3302"),
    );

    let adapter = FailingAdapter::new()
        .with_row_response("vr_tb_users", vec![alice_row()])
        .with_function_response("fn_create_user", vec![function_row]);

    let svc = build_service(adapter, schema);

    let fds = build_descriptor_set();
    let pool = prost_reflect::DescriptorPool::decode(fds.encode_to_vec().as_slice()).unwrap();

    // 1. GetUser — query RPC
    let req_desc = pool.get_message_by_name("fraiseql.v1.GetUserRequest").unwrap();
    let req_msg = prost_reflect::DynamicMessage::new(req_desc);
    let (_, grpc_status, _) = send_grpc(&svc, "GetUser", &req_msg.encode_to_vec()).await;
    assert_eq!(grpc_status.as_deref(), Some("0"), "GetUser should succeed");

    // 2. ListUsers — server-streaming RPC
    let req_desc = pool.get_message_by_name("fraiseql.v1.ListUsersRequest").unwrap();
    let req_msg = prost_reflect::DynamicMessage::new(req_desc);
    let (grpc_status, _) = send_grpc_streaming(&svc, "ListUsers", &req_msg.encode_to_vec()).await;
    assert_eq!(grpc_status.as_deref(), Some("0"), "ListUsers should succeed");

    // 3. CreateUser — mutation RPC
    let req_desc = pool.get_message_by_name("fraiseql.v1.CreateUserRequest").unwrap();
    let req_msg = prost_reflect::DynamicMessage::new(req_desc);
    let (_, grpc_status, _) = send_grpc(&svc, "CreateUser", &req_msg.encode_to_vec()).await;
    assert_eq!(grpc_status.as_deref(), Some("0"), "CreateUser should succeed");

    // 4. Unknown method — still returns UNIMPLEMENTED
    let (_, grpc_status, _) = send_grpc(&svc, "DeleteUser", &[]).await;
    assert_eq!(grpc_status.as_deref(), Some("12"), "Unknown method should return UNIMPLEMENTED");
}

// ═══════════════════════════════════════════════════════════════════════════
// Auth interceptor + RLS tests
// ═══════════════════════════════════════════════════════════════════════════

/// Build a `DynamicGrpcService` with OIDC authentication enabled.
///
/// Uses `OidcValidator::with_jwks_uri` to skip OIDC discovery (no network
/// access needed). The JWKS URI points to `http://localhost:0/jwks` which
/// will never be called for the "no token" test path.
fn build_service_with_auth(adapter: FailingAdapter, schema: CompiledSchema) -> DynamicGrpcService {
    use fraiseql_core::security::{OidcConfig, OidcValidator};

    let config = OidcConfig {
        issuer: Some("https://test-issuer.example.com".to_string()),
        audience: Some("test-audience".to_string()),
        required: true,
        ..OidcConfig::default()
    };
    let validator = OidcValidator::with_jwks_uri(config, "http://localhost:0/jwks")
        .expect("a loopback http jwks_uri is accepted");

    let schema = Arc::new(schema);
    let adapter = Arc::new(adapter);

    let services = service_for_test(
        Arc::new(Executor::new((*schema).clone(), Arc::clone(&adapter))),
        Some(Arc::new(validator)),
        None,
    )
    .expect("the service should build")
    .expect("gRPC should be enabled");

    services.service
}

/// Build a gRPC request with an Authorization header.
fn grpc_request_with_auth(
    method: &str,
    msg_bytes: &[u8],
    bearer_token: &str,
) -> http::Request<tonic::body::Body> {
    let mut framed = Vec::with_capacity(5 + msg_bytes.len());
    framed.push(0);
    let len = u32::try_from(msg_bytes.len()).unwrap();
    framed.extend_from_slice(&len.to_be_bytes());
    framed.extend_from_slice(msg_bytes);

    let uri = format!("/{SERVICE_NAME}/{method}");

    http::Request::builder()
        .method("POST")
        .uri(&uri)
        .header("content-type", "application/grpc")
        .header("te", "trailers")
        .header("authorization", format!("Bearer {bearer_token}"))
        .body(tonic::body::Body::new(axum::body::Body::from(framed)))
        .unwrap()
}

#[tokio::test]
async fn request_without_token_returns_unauthenticated() {
    let tmp = tempfile::tempdir().unwrap();
    let desc_path = write_descriptor(tmp.path());
    let schema = build_grpc_schema(&desc_path);

    let adapter = FailingAdapter::new().with_row_response("vr_tb_users", vec![alice_row()]);

    let svc = build_service_with_auth(adapter, schema);

    // Send a GetUser request with NO Authorization header.
    let fds = build_descriptor_set();
    let pool = prost_reflect::DescriptorPool::decode(fds.encode_to_vec().as_slice()).unwrap();
    let req_desc = pool.get_message_by_name("fraiseql.v1.GetUserRequest").unwrap();
    let req_msg = prost_reflect::DynamicMessage::new(req_desc);
    let req_bytes = req_msg.encode_to_vec();

    let (status, grpc_status, _body) = send_grpc(&svc, "GetUser", &req_bytes).await;

    assert_eq!(status, http::StatusCode::OK); // gRPC always returns 200
    // gRPC status 16 = UNAUTHENTICATED
    assert_eq!(
        grpc_status.as_deref(),
        Some("16"),
        "Missing token should return UNAUTHENTICATED"
    );
}

#[tokio::test]
async fn request_with_invalid_token_returns_unauthenticated() {
    let tmp = tempfile::tempdir().unwrap();
    let desc_path = write_descriptor(tmp.path());
    let schema = build_grpc_schema(&desc_path);

    let adapter = FailingAdapter::new();
    let svc = build_service_with_auth(adapter, schema);

    // Send a request with an invalid JWT.
    let fds = build_descriptor_set();
    let pool = prost_reflect::DescriptorPool::decode(fds.encode_to_vec().as_slice()).unwrap();
    let req_desc = pool.get_message_by_name("fraiseql.v1.GetUserRequest").unwrap();
    let req_msg = prost_reflect::DynamicMessage::new(req_desc);
    let req_bytes = req_msg.encode_to_vec();

    let req = grpc_request_with_auth("GetUser", &req_bytes, "not-a-valid-jwt");
    let response = svc.clone().oneshot(req).await.expect("service call should not error");

    let grpc_status = response
        .headers()
        .get("grpc-status")
        .and_then(|v| v.to_str().ok())
        .map(String::from);

    // gRPC status 16 = UNAUTHENTICATED
    assert_eq!(
        grpc_status.as_deref(),
        Some("16"),
        "Invalid token should return UNAUTHENTICATED"
    );
}

#[tokio::test]
async fn request_with_bad_auth_scheme_returns_unauthenticated() {
    let tmp = tempfile::tempdir().unwrap();
    let desc_path = write_descriptor(tmp.path());
    let schema = build_grpc_schema(&desc_path);

    let adapter = FailingAdapter::new();
    let svc = build_service_with_auth(adapter, schema);

    // Send a request with "Basic" instead of "Bearer".
    let uri = format!("/{SERVICE_NAME}/GetUser");
    let req = http::Request::builder()
        .method("POST")
        .uri(&uri)
        .header("content-type", "application/grpc")
        .header("authorization", "Basic dXNlcjpwYXNz")
        .body(tonic::body::Body::new(axum::body::Body::from(vec![0u8; 5])))
        .unwrap();

    let response = svc.clone().oneshot(req).await.unwrap();
    let grpc_status = response
        .headers()
        .get("grpc-status")
        .and_then(|v| v.to_str().ok())
        .map(String::from);

    assert_eq!(grpc_status.as_deref(), Some("16"), "Basic auth should return UNAUTHENTICATED");
}

/// Test that when a `SecurityContext` is provided, the gRPC read generates
/// RLS WHERE clauses (`DefaultRLSPolicy`: owner-based filtering).
#[tokio::test]
#[allow(clippy::disallowed_types)] // Reason: the test builds the policy it passes in, which is the assertion, not a production construction
async fn query_with_security_context_applies_rls_where_clause() {
    use std::collections::HashMap;

    use fraiseql_core::security::SecurityContext;
    use fraiseql_server::routes::grpc::handler;

    let tmp = tempfile::tempdir().unwrap();
    let desc_path = write_descriptor(tmp.path());
    let schema = build_grpc_schema(&desc_path);

    let adapter = FailingAdapter::new().with_row_response("vr_tb_users", vec![alice_row()]);

    // Build a SecurityContext for user "user-42" (non-admin).
    let ctx = SecurityContext {
        user_id:          fraiseql_core::types::UserId("user-42".to_string()),
        roles:            vec!["viewer".to_string()],
        tenant_id:        None,
        scopes:           vec![],
        attributes:       HashMap::new(),
        request_id:       "grpc-test".to_string(),
        ip_address:       None,
        authenticated_at: fraiseql_core::fraiseql_time::Timestamp::now(),
        expires_at:       fraiseql_core::fraiseql_time::Timestamp::now()
            + fraiseql_core::fraiseql_time::jiff::SignedDuration::from_hours(1),
        issuer:           None,
        audience:         None,
        email:            None,
        display_name:     None,
    };

    // Build the request message (empty GetUserRequest).
    let fds = build_descriptor_set();
    let pool = prost_reflect::DescriptorPool::decode(fds.encode_to_vec().as_slice()).unwrap();
    let req_desc = pool.get_message_by_name("fraiseql.v1.GetUserRequest").unwrap();
    let req_msg = prost_reflect::DynamicMessage::new(req_desc);

    let type_def = schema.find_type("User").expect("User type must exist");

    let columns = handler::column_specs_from_type(type_def);

    // Execute with SecurityContext → RLS should inject WHERE clause.
    // #1348: the policy arrives from `RuntimeConfig.rls_policy`. This arm used to
    // construct `DefaultRLSPolicy` itself, so it applied one whether or not the
    // deployment had configured any — and ignored the one it had.
    let adapter = Arc::new(adapter);
    let executor = executor_with_policy(
        &schema,
        Arc::clone(&adapter),
        Some(Arc::new(fraiseql_core::security::DefaultRLSPolicy::new())),
    );
    let _result = handler::execute_grpc_read(
        &executor,
        "user",
        &columns,
        false,
        &req_msg,
        type_def,
        Some(&fraiseql_core::security::AdmittedCaller::for_test(ctx.clone())),
        &executor.request_budget(),
    )
    .await
    .expect("query should succeed");

    // Verify the adapter received a query (confirms it was called).
    let queries = adapter.recorded_queries();
    assert_eq!(queries, vec!["vr_tb_users"], "Adapter should be queried");

    // Verify the adapter received a WHERE clause containing the RLS filter.
    // The DefaultRLSPolicy generates: author_id = $1 (parameterized).
    let where_clauses = adapter.recorded_where_clauses();
    assert!(!where_clauses.is_empty(), "RLS should have generated a WHERE clause");
    let where_sql = &where_clauses[0];
    assert!(
        where_sql.as_ref().is_some_and(|s| s.contains("author_id")),
        "RLS WHERE clause should contain author_id filter: got {where_sql:?}"
    );
}

/// Test that without a `SecurityContext`, no RLS is applied (anonymous access).
#[tokio::test]
async fn query_without_security_context_has_no_rls() {
    use fraiseql_server::routes::grpc::handler;

    let tmp = tempfile::tempdir().unwrap();
    let desc_path = write_descriptor(tmp.path());
    let schema = build_grpc_schema(&desc_path);

    let adapter = FailingAdapter::new().with_row_response("vr_tb_users", vec![alice_row()]);

    let fds = build_descriptor_set();
    let pool = prost_reflect::DescriptorPool::decode(fds.encode_to_vec().as_slice()).unwrap();
    let req_desc = pool.get_message_by_name("fraiseql.v1.GetUserRequest").unwrap();
    let req_msg = prost_reflect::DynamicMessage::new(req_desc);

    let type_def = schema.find_type("User").expect("User type must exist");
    let columns = handler::column_specs_from_type(type_def);

    // Execute WITHOUT SecurityContext → no RLS.
    let adapter = Arc::new(adapter);
    let executor = executor_with_policy(&schema, Arc::clone(&adapter), None);
    let _result = handler::execute_grpc_read(
        &executor,
        "user",
        &columns,
        false,
        &req_msg,
        type_def,
        None,
        &executor.request_budget(),
    )
    .await
    .expect("query should succeed");

    // Verify no WHERE clause was passed (no RLS, no user filters).
    let where_clauses = adapter.recorded_where_clauses();
    assert!(
        where_clauses.is_empty() || where_clauses[0].is_none(),
        "Without SecurityContext, no WHERE clause should be passed: got {where_clauses:?}"
    );
}

// ═══════════════════════════════════════════════════════════════════════════
// Rate limiting + observability tests
// ═══════════════════════════════════════════════════════════════════════════

/// Build a `DynamicGrpcService` with rate limiting enabled.
fn build_service_with_rate_limiter(
    adapter: FailingAdapter,
    schema: CompiledSchema,
    rate_limiter: Arc<fraiseql_server::middleware::RateLimiter>,
) -> DynamicGrpcService {
    let schema = Arc::new(schema);
    let adapter = Arc::new(adapter);

    let services = service_for_test(
        Arc::new(Executor::new((*schema).clone(), Arc::clone(&adapter))),
        None,
        Some(rate_limiter),
    )
    .expect("the service should build")
    .expect("gRPC should be enabled");

    assert_eq!(services.service_name, SERVICE_NAME);
    services.service
}

#[tokio::test]
async fn rate_limited_request_returns_resource_exhausted() {
    use fraiseql_server::middleware::rate_limit::RateLimitConfig;

    let tmp = tempfile::tempdir().unwrap();
    let desc_path = write_descriptor(tmp.path());
    let schema = build_grpc_schema(&desc_path);

    let adapter = FailingAdapter::new().with_row_response("vr_tb_users", vec![alice_row()]);

    // Create a rate limiter that allows only 1 request per second per IP.
    let config = RateLimitConfig {
        enabled:               true,
        rps_per_ip:            1,
        rps_per_user:          1,
        burst_size:            1,
        cleanup_interval_secs: 300,
        trust_proxy_headers:   false,
        trusted_proxy_cidrs:   Vec::new(),
        max_buckets:           100_000,
    };
    let limiter = Arc::new(fraiseql_server::middleware::RateLimiter::new(config));
    let svc = build_service_with_rate_limiter(adapter, schema, limiter);

    // Build a valid request.
    let fds = build_descriptor_set();
    let pool = prost_reflect::DescriptorPool::decode(fds.encode_to_vec().as_slice()).unwrap();
    let req_desc = pool.get_message_by_name("fraiseql.v1.GetUserRequest").unwrap();
    let req_msg = prost_reflect::DynamicMessage::new(req_desc);
    let req_bytes = req_msg.encode_to_vec();

    // First request should succeed (consumes the single token).
    let (_status, grpc_status, _body) = send_grpc(&svc, "GetUser", &req_bytes).await;
    assert_eq!(grpc_status.as_deref(), Some("0"), "First request should succeed");

    // Second request should be rate-limited (burst exhausted).
    let (_status, grpc_status, _body) = send_grpc(&svc, "GetUser", &req_bytes).await;
    // gRPC status 8 = RESOURCE_EXHAUSTED
    assert_eq!(
        grpc_status.as_deref(),
        Some("8"),
        "Second request should return RESOURCE_EXHAUSTED"
    );
}

/// A call refused over the rate limit is counted in
/// `fraiseql_rate_limit_rejected_total{scope="ip"}`: gRPC charges the shared limiter, which
/// counts every refusal.
///
/// The counter is the whole process's, and other tests in this binary are refused too, so
/// the count moves by at least this test's refusals. Every refusal in this binary is a
/// gRPC call's: had gRPC stopped charging the counting limiter, nothing here would move it.
#[tokio::test]
async fn a_rate_limited_call_is_counted_as_a_refusal() {
    use fraiseql_server::middleware::rate_limit::{
        RateLimitConfig, RejectedScope, rate_limit_rejected_total,
    };

    let tmp = tempfile::tempdir().unwrap();
    let desc_path = write_descriptor(tmp.path());
    let schema = build_grpc_schema(&desc_path);
    let adapter = FailingAdapter::new().with_row_response("vr_tb_users", vec![alice_row()]);
    let config = RateLimitConfig {
        enabled: true,
        rps_per_ip: 1,
        rps_per_user: 1,
        burst_size: 1,
        ..RateLimitConfig::default()
    };
    let limiter = Arc::new(fraiseql_server::middleware::RateLimiter::new(config));
    let svc = build_service_with_rate_limiter(adapter, schema, limiter);

    let fds = build_descriptor_set();
    let pool = prost_reflect::DescriptorPool::decode(fds.encode_to_vec().as_slice()).unwrap();
    let req_desc = pool.get_message_by_name("fraiseql.v1.GetUserRequest").unwrap();
    let req_bytes = prost_reflect::DynamicMessage::new(req_desc).encode_to_vec();

    let before = rate_limit_rejected_total(RejectedScope::Ip);
    let mut refused = 0;
    for _ in 0..6 {
        let (_status, grpc_status, _body) = send_grpc(&svc, "GetUser", &req_bytes).await;
        // gRPC status 8 = RESOURCE_EXHAUSTED
        refused += u64::from(grpc_status.as_deref() == Some("8"));
    }
    assert!(refused > 0, "six calls on one token, none refused");
    let moved = rate_limit_rejected_total(RejectedScope::Ip) - before;
    assert!(moved >= refused, "{refused} calls refused, the count moved by {moved}");
}

/// A call refused over the rate limit names the limiter's wait in `retry-after-ms`, as
/// HTTP names it in `Retry-After`: one token a second is a wait of 1000 ms.
#[tokio::test]
async fn a_rate_limited_call_names_the_wait() {
    use fraiseql_server::middleware::rate_limit::RateLimitConfig;

    let tmp = tempfile::tempdir().unwrap();
    let schema = build_grpc_schema(&write_descriptor(tmp.path()));
    let adapter = FailingAdapter::new().with_row_response("vr_tb_users", vec![alice_row()]);
    let limiter = Arc::new(fraiseql_server::middleware::RateLimiter::new(RateLimitConfig {
        enabled:               true,
        rps_per_ip:            1,
        rps_per_user:          1,
        burst_size:            1,
        cleanup_interval_secs: 300,
        trust_proxy_headers:   false,
        trusted_proxy_cidrs:   Vec::new(),
        max_buckets:           100_000,
    }));
    let svc = build_service_with_rate_limiter(adapter, schema, limiter);
    let fds = build_descriptor_set();
    let pool = prost_reflect::DescriptorPool::decode(fds.encode_to_vec().as_slice()).unwrap();
    let request = prost_reflect::DynamicMessage::new(
        pool.get_message_by_name("fraiseql.v1.GetUserRequest").unwrap(),
    )
    .encode_to_vec();

    let served = svc.clone().oneshot(grpc_request("GetUser", &request)).await.unwrap();
    assert_eq!(served.headers().get("grpc-status").unwrap(), "0");
    assert!(served.headers().get("retry-after-ms").is_none(), "a served call names no wait");

    let refused = svc.clone().oneshot(grpc_request("GetUser", &request)).await.unwrap();
    assert_eq!(refused.headers().get("grpc-status").unwrap(), "8");
    assert_eq!(refused.headers().get("retry-after-ms").unwrap(), "1000");
}

#[tokio::test]
async fn rate_limiter_allows_requests_within_budget() {
    use fraiseql_server::middleware::rate_limit::RateLimitConfig;

    let tmp = tempfile::tempdir().unwrap();
    let desc_path = write_descriptor(tmp.path());
    let schema = build_grpc_schema(&desc_path);

    let adapter = FailingAdapter::new().with_row_response("vr_tb_users", vec![alice_row()]);

    // Generous rate limit: 100 rps with burst of 100.
    let config = RateLimitConfig {
        enabled:               true,
        rps_per_ip:            100,
        rps_per_user:          100,
        burst_size:            100,
        cleanup_interval_secs: 300,
        trust_proxy_headers:   false,
        trusted_proxy_cidrs:   Vec::new(),
        max_buckets:           100_000,
    };
    let limiter = Arc::new(fraiseql_server::middleware::RateLimiter::new(config));
    let svc = build_service_with_rate_limiter(adapter, schema, limiter);

    let fds = build_descriptor_set();
    let pool = prost_reflect::DescriptorPool::decode(fds.encode_to_vec().as_slice()).unwrap();
    let req_desc = pool.get_message_by_name("fraiseql.v1.GetUserRequest").unwrap();
    let req_msg = prost_reflect::DynamicMessage::new(req_desc);
    let req_bytes = req_msg.encode_to_vec();

    // Multiple requests should all succeed within the generous budget.
    for i in 0..5 {
        let (_status, grpc_status, _body) = send_grpc(&svc, "GetUser", &req_bytes).await;
        assert_eq!(grpc_status.as_deref(), Some("0"), "Request {i} should succeed");
    }
}

#[tokio::test]
async fn no_rate_limiter_allows_all_requests() {
    let tmp = tempfile::tempdir().unwrap();
    let desc_path = write_descriptor(tmp.path());
    let schema = build_grpc_schema(&desc_path);

    let adapter = FailingAdapter::new().with_row_response("vr_tb_users", vec![alice_row()]);

    // No rate limiter — all requests allowed.
    let svc = build_service(adapter, schema);

    let fds = build_descriptor_set();
    let pool = prost_reflect::DescriptorPool::decode(fds.encode_to_vec().as_slice()).unwrap();
    let req_desc = pool.get_message_by_name("fraiseql.v1.GetUserRequest").unwrap();
    let req_msg = prost_reflect::DynamicMessage::new(req_desc);
    let req_bytes = req_msg.encode_to_vec();

    // Send many requests — should all succeed without rate limiter.
    for i in 0..10 {
        let (_status, grpc_status, _body) = send_grpc(&svc, "GetUser", &req_bytes).await;
        assert_eq!(grpc_status.as_deref(), Some("0"), "Request {i} should succeed without limiter");
    }
}

// ═══════════════════════════════════════════════════════════════════════════
// Reflection service tests
// ═══════════════════════════════════════════════════════════════════════════

#[test]
fn reflection_descriptor_bytes_present_when_enabled() {
    let tmp = tempfile::tempdir().unwrap();
    let desc_path = write_descriptor(tmp.path());
    let schema = build_grpc_schema(&desc_path);

    let adapter = FailingAdapter::new();
    let services = service_for_test(Arc::new(Executor::new(schema, Arc::new(adapter))), None, None)
        .expect("the service should build")
        .expect("gRPC should be enabled");

    // Default: reflection = true → descriptor bytes should be present.
    assert!(
        services.reflection_descriptor_bytes.is_some(),
        "Reflection descriptor bytes should be present when reflection is enabled"
    );
    assert_eq!(services.service_name, SERVICE_NAME);
}

#[test]
fn reflection_descriptor_bytes_absent_when_disabled() {
    let tmp = tempfile::tempdir().unwrap();
    let desc_path = write_descriptor(tmp.path());
    let mut schema = build_grpc_schema(&desc_path);

    // Disable reflection.
    schema.grpc_config.as_mut().unwrap().reflection = false;

    let adapter = FailingAdapter::new();
    let services = service_for_test(Arc::new(Executor::new(schema, Arc::new(adapter))), None, None)
        .expect("the service should build")
        .expect("gRPC should be enabled");

    assert!(
        services.reflection_descriptor_bytes.is_none(),
        "Reflection descriptor bytes should be absent when reflection is disabled"
    );
}

#[test]
fn reflection_service_builds_from_descriptor_bytes() {
    let tmp = tempfile::tempdir().unwrap();
    let desc_path = write_descriptor(tmp.path());
    let schema = build_grpc_schema(&desc_path);

    let adapter = FailingAdapter::new();
    let services = service_for_test(Arc::new(Executor::new(schema, Arc::new(adapter))), None, None)
        .expect("the service should build")
        .expect("gRPC should be enabled");

    let bytes = services
        .reflection_descriptor_bytes
        .expect("descriptor bytes should be present");

    // Verify that tonic-reflection can build a v1 service from these bytes.
    let result = tonic_reflection::server::Builder::configure()
        .register_encoded_file_descriptor_set(&bytes)
        .build_v1();

    assert!(
        result.is_ok(),
        "Reflection service should build successfully from descriptor bytes"
    );
}

#[tokio::test]
async fn reflection_service_accepts_tonic_add_service() {
    // Verify both services can be added to a tonic server builder without type errors.
    let tmp = tempfile::tempdir().unwrap();
    let desc_path = write_descriptor(tmp.path());
    let schema = build_grpc_schema(&desc_path);

    let adapter = FailingAdapter::new().with_row_response("vr_tb_users", vec![alice_row()]);

    let services = service_for_test(Arc::new(Executor::new(schema, Arc::new(adapter))), None, None)
        .expect("the service should build")
        .expect("gRPC should be enabled");

    let bytes = services
        .reflection_descriptor_bytes
        .expect("descriptor bytes should be present");

    let reflection_svc = tonic_reflection::server::Builder::configure()
        .register_encoded_file_descriptor_set(&bytes)
        .build_v1()
        .expect("reflection service should build");

    // Build a tonic server with both services — verifies type compatibility.
    let mut builder = tonic::transport::Server::builder();
    let _router = builder.add_service(services.service).add_service(reflection_svc);
}

// ═══════════════════════════════════════════════════════════════════════════
// #1348: a gRPC read applies the policy the deployment configured
// ═══════════════════════════════════════════════════════════════════════════
//
// Both read arms constructed `DefaultRLSPolicy::new()` themselves — the only places
// outside `fraiseql-core` that built an `RLSPolicy`. That was wrong in both directions,
// and the two cases below are one per direction.

// ⚠ An `RLSPolicy` implemented **outside** `fraiseql-core` can only ever return
// `None`: `RlsWhereClause::new` is `pub(crate)` on purpose, so a filter can only be
// minted by a policy inside that crate ("only RLS policy implementations within
// `fraiseql-core` may construct this type"). So "a deployment registers a custom
// policy" means "it chooses among core's" — `CompiledRLSPolicy` being the realistic
// one, since it carries the rules a schema compiled. That is what direction 1 drives.

/// A configured policy that is recognisably **not** `DefaultRLSPolicy`.
/// ⚠ The rules are keyed by **query** name, not type name.
///
/// `RLSPolicy::evaluate`'s parameter is declared `type_name`, and this fixture keyed
/// on `"User"` because the gRPC arm used to pass `type_def.name`. Every read path in
/// the engine — regular, relay, node — passes `query_def.name` instead. Routing gRPC
/// through the engine (#1351) makes it agree with the other transports, which is the
/// point; the key it used before matched nothing any other transport would match.
///
/// That the trait's parameter and its every caller disagree is a real defect, and a
/// wider one than this test: a deployment that writes rules against the documented
/// `type_name` gets no filtering on **any** transport. It is not fixed here — renaming
/// the parameter or changing the key is a behaviour change for existing policies, and
/// belongs in its own change.
#[allow(clippy::disallowed_types)] // Reason: the test builds the policy it passes in, which is the assertion, not a production construction
fn marker_policy() -> fraiseql_core::security::rls_policy::CompiledRLSPolicy {
    // Pattern 1 of `evaluate_rls_expression`: `user.{field} == object.{field}`. The
    // object field name is what reaches the SQL, so `p1348_marker` in the WHERE clause
    // can only have come from *this* rule — `DefaultRLSPolicy` emits `author_id`.
    let rule = || fraiseql_core::security::rls_policy::RLSRule {
        name:              "p1348_marker".to_string(),
        expression:        "user.id == object.p1348_marker".to_string(),
        cacheable:         false,
        cache_ttl_seconds: None,
    };
    // Both read arms: the unary test reads `user`, the streaming test reads `users`.
    let mut rules = std::collections::HashMap::new();
    rules.insert("user".to_string(), vec![rule()]);
    rules.insert("users".to_string(), vec![rule()]);
    fraiseql_core::security::rls_policy::CompiledRLSPolicy::new(rules, None)
}

/// Direction 1: a **configured** policy is the one consulted.
///
/// Before #1348 this was impossible to observe from the transport — whatever the
/// deployment registered on `RuntimeConfig`, the read arm evaluated `DefaultRLSPolicy`.
/// A security control that is silently not the one in force.
#[tokio::test]
async fn a_configured_rls_policy_is_the_one_a_grpc_read_applies() {
    use fraiseql_server::routes::grpc::handler;

    let tmp = tempfile::tempdir().unwrap();
    let desc_path = write_descriptor(tmp.path());
    let schema = build_grpc_schema(&desc_path);
    let adapter = FailingAdapter::new().with_row_response("vr_tb_users", vec![alice_row()]);
    let fds = build_descriptor_set();
    let pool = prost_reflect::DescriptorPool::decode(fds.encode_to_vec().as_slice()).unwrap();
    let req_msg = prost_reflect::DynamicMessage::new(
        pool.get_message_by_name("fraiseql.v1.GetUserRequest").unwrap(),
    );
    let type_def = schema.find_type("User").expect("User type must exist");
    let columns = handler::column_specs_from_type(type_def);
    let ctx = fraiseql_core::security::SecurityContext::from_user(
        &fraiseql_core::security::AuthenticatedUser {
            user_id:      fraiseql_core::types::UserId::new("u-1348"),
            email:        None,
            display_name: None,
            scopes:       Vec::new(),
            expires_at:   fraiseql_core::fraiseql_time::Timestamp::now()
                + fraiseql_core::fraiseql_time::jiff::SignedDuration::from_hours(1),
            extra_claims: std::collections::HashMap::new(),
            provenance:   fraiseql_core::security::Provenance::BearerToken,
        },
        "req-1348".to_string(),
    );

    let adapter = Arc::new(adapter);
    let executor =
        executor_with_policy(&schema, Arc::clone(&adapter), Some(Arc::new(marker_policy())));
    handler::execute_grpc_read(
        &executor,
        "user",
        &columns,
        false,
        &req_msg,
        type_def,
        Some(&fraiseql_core::security::AdmittedCaller::for_test(ctx.clone())),
        &executor.request_budget(),
    )
    .await
    .expect("query should succeed");

    let where_clauses = adapter.recorded_where_clauses();
    let where_sql = where_clauses.first().cloned().flatten().unwrap_or_default();
    assert!(
        where_sql.contains("p1348_marker"),
        "#1348: the configured policy's predicate must reach the query. Got: {where_sql:?}"
    );
    assert!(
        !where_sql.contains("author_id"),
        "and DefaultRLSPolicy must NOT also be applied — that is the policy the arm used \
         to invent, and a deployment that configured its own never had it consulted. \
         Got: {where_sql:?}"
    );
}

/// Direction 2: with **no** policy configured, a gRPC read applies none.
///
/// `RuntimeConfig.rls_policy` defaults to `None` — "no row-level security" — and the
/// engine's read path applies a policy only when one is set. This arm invented
/// `DefaultRLSPolicy` instead, so the same query returned different rows depending on
/// which transport asked. It fails safe in the narrow sense that it filters more, but a
/// query whose answer depends on the door is its own defect, and it surfaces as "the
/// gRPC client is missing rows" long after the cause is forgotten.
#[tokio::test]
async fn an_unconfigured_policy_is_not_invented_for_a_grpc_read() {
    use fraiseql_server::routes::grpc::handler;

    let tmp = tempfile::tempdir().unwrap();
    let desc_path = write_descriptor(tmp.path());
    let schema = build_grpc_schema(&desc_path);
    let adapter = FailingAdapter::new().with_row_response("vr_tb_users", vec![alice_row()]);
    let fds = build_descriptor_set();
    let pool = prost_reflect::DescriptorPool::decode(fds.encode_to_vec().as_slice()).unwrap();
    let req_msg = prost_reflect::DynamicMessage::new(
        pool.get_message_by_name("fraiseql.v1.GetUserRequest").unwrap(),
    );
    let type_def = schema.find_type("User").expect("User type must exist");
    let columns = handler::column_specs_from_type(type_def);
    let ctx = fraiseql_core::security::SecurityContext::from_user(
        &fraiseql_core::security::AuthenticatedUser {
            user_id:      fraiseql_core::types::UserId::new("u-1348"),
            email:        None,
            display_name: None,
            scopes:       Vec::new(),
            expires_at:   fraiseql_core::fraiseql_time::Timestamp::now()
                + fraiseql_core::fraiseql_time::jiff::SignedDuration::from_hours(1),
            extra_claims: std::collections::HashMap::new(),
            provenance:   fraiseql_core::security::Provenance::BearerToken,
        },
        "req-1348".to_string(),
    );

    let adapter = Arc::new(adapter);
    let executor = executor_with_policy(&schema, Arc::clone(&adapter), None);
    // A principal IS present — that is the whole point. The old code keyed on the
    // context's presence and invented a policy from it.
    handler::execute_grpc_read(
        &executor,
        "user",
        &columns,
        false,
        &req_msg,
        type_def,
        Some(&fraiseql_core::security::AdmittedCaller::for_test(ctx.clone())),
        &executor.request_budget(),
    )
    .await
    .expect("query should succeed");

    let where_clauses = adapter.recorded_where_clauses();
    assert_eq!(
        where_clauses.first().cloned().flatten(),
        None,
        "#1348: with no policy configured a gRPC read must apply none, exactly as the \
         engine's read path does — so the same query answers the same on every transport"
    );
}

/// A configured policy whose `evaluate` **fails**.
///
/// `CompiledRLSPolicy` refuses an expression it cannot parse — "Unrecognised RLS
/// expression … fail closed to prevent silent cross-tenant access" — so this is a real
/// evaluation error rather than a mock of one.
#[allow(clippy::disallowed_types)] // Reason: the test builds the policy it passes in, which is the assertion, not a production construction
fn failing_policy() -> fraiseql_core::security::rls_policy::CompiledRLSPolicy {
    let mut rules = std::collections::HashMap::new();
    // Keyed by query name — see `marker_policy` for why.
    rules.insert(
        "users".to_string(),
        vec![fraiseql_core::security::rls_policy::RLSRule {
            name:              "p1348_unparseable".to_string(),
            expression:        "this is not a policy expression".to_string(),
            cacheable:         false,
            cache_ttl_seconds: None,
        }],
    );
    fraiseql_core::security::rls_policy::CompiledRLSPolicy::new(rules, None)
}

fn p1348_principal() -> fraiseql_core::security::SecurityContext {
    fraiseql_core::security::SecurityContext::from_user(
        &fraiseql_core::security::AuthenticatedUser {
            user_id:      fraiseql_core::types::UserId::new("u-1348"),
            email:        None,
            display_name: None,
            scopes:       Vec::new(),
            expires_at:   fraiseql_core::fraiseql_time::Timestamp::now()
                + fraiseql_core::fraiseql_time::jiff::SignedDuration::from_hours(1),
            extra_claims: std::collections::HashMap::new(),
            provenance:   fraiseql_core::security::Provenance::BearerToken,
        },
        "req-1348".to_string(),
    )
}

/// #1348: a **server-streaming** read whose RLS evaluation fails must refuse, not serve.
///
/// The streaming arm read `policy.evaluate(...).ok().flatten()`, so an `Err` became
/// `None` — no filter — and the read ran and streamed **every row**. The unary arm uses
/// `?` at the same point, so one failure was fail-closed on a unary read and fail-open on
/// a streaming one. A server-streaming RPC is the shape where that is least visible,
/// since the frames look identical either way.
///
/// The assertion is that the query never ran: "returned an error" alone would also hold
/// for an arm that filtered wrongly and then failed downstream.
#[tokio::test]
async fn a_streaming_read_refuses_when_its_rls_policy_fails() {
    use fraiseql_server::routes::grpc::streaming;

    let tmp = tempfile::tempdir().unwrap();
    let desc_path = write_descriptor(tmp.path());
    let schema = build_grpc_schema(&desc_path);
    let adapter = std::sync::Arc::new(
        FailingAdapter::new().with_row_response("vr_tb_users", vec![alice_row()]),
    );
    let fds = build_descriptor_set();
    let pool = prost_reflect::DescriptorPool::decode(fds.encode_to_vec().as_slice()).unwrap();
    let row_descriptor = pool.get_message_by_name("fraiseql.v1.User").unwrap();
    let req_msg = prost_reflect::DynamicMessage::new(
        pool.get_message_by_name("fraiseql.v1.ListUsersRequest").unwrap(),
    );
    let type_def = schema.find_type("User").expect("User type must exist");
    let columns = fraiseql_server::routes::grpc::handler::column_specs_from_type(type_def);
    let ctx = p1348_principal();

    let executor = Arc::new(executor_with_policy(
        &schema,
        std::sync::Arc::clone(&adapter),
        Some(Arc::new(failing_policy())),
    ));
    let budget = Arc::new(executor.request_budget());
    let body = streaming::build_streaming_body(
        executor,
        "users".to_string(),
        columns,
        row_descriptor,
        type_def,
        &req_msg,
        Some(&fraiseql_core::security::AdmittedCaller::for_test(ctx.clone())),
        budget,
        10,
        Arc::new(fraiseql_server::config::ErrorSanitizer::disabled()),
    )
    .await;

    // Drain the body so the stream is actually polled.
    let frames: Vec<_> = futures::StreamExt::collect::<Vec<_>>(body).await;

    assert_eq!(
        adapter.recorded_queries(),
        Vec::<String>::new(),
        "#1348: an RLS evaluation failure must stop the read. The query ran, which means \
         the failure was swallowed into 'no filter' and every row was about to be streamed"
    );
    assert!(
        !frames.is_empty(),
        "the client must be told — a failure before the first row is one trailers frame"
    );
}

/// The positive twin: a policy that evaluates must still filter the streaming read.
///
/// Without it, an arm that refused every streaming request would satisfy the case above.
#[tokio::test]
async fn a_streaming_read_applies_a_working_rls_policy() {
    use fraiseql_server::routes::grpc::streaming;

    let tmp = tempfile::tempdir().unwrap();
    let desc_path = write_descriptor(tmp.path());
    let schema = build_grpc_schema(&desc_path);
    let adapter = std::sync::Arc::new(
        FailingAdapter::new().with_row_response("vr_tb_users", vec![alice_row()]),
    );
    let fds = build_descriptor_set();
    let pool = prost_reflect::DescriptorPool::decode(fds.encode_to_vec().as_slice()).unwrap();
    let row_descriptor = pool.get_message_by_name("fraiseql.v1.User").unwrap();
    let req_msg = prost_reflect::DynamicMessage::new(
        pool.get_message_by_name("fraiseql.v1.ListUsersRequest").unwrap(),
    );
    let type_def = schema.find_type("User").expect("User type must exist");
    let columns = fraiseql_server::routes::grpc::handler::column_specs_from_type(type_def);
    let ctx = p1348_principal();

    let executor = Arc::new(executor_with_policy(
        &schema,
        std::sync::Arc::clone(&adapter),
        Some(Arc::new(marker_policy())),
    ));
    let budget = Arc::new(executor.request_budget());
    let body = streaming::build_streaming_body(
        executor,
        "users".to_string(),
        columns,
        row_descriptor,
        type_def,
        &req_msg,
        Some(&fraiseql_core::security::AdmittedCaller::for_test(ctx.clone())),
        budget,
        10,
        Arc::new(fraiseql_server::config::ErrorSanitizer::disabled()),
    )
    .await;

    let _frames: Vec<_> = futures::StreamExt::collect::<Vec<_>>(body).await;

    let where_clauses = adapter.recorded_where_clauses();
    let where_sql = where_clauses.first().cloned().flatten().unwrap_or_default();
    assert!(
        where_sql.contains("p1348_marker"),
        "the configured policy's predicate must reach a streaming read too — this arm \
         built its own policy, so a deployment's own was never applied here either. \
         Got: {where_sql:?}"
    );
}

// ═══════════════════════════════════════════════════════════════════════════
// #1351 — the gates the read arms used to skip
// ═══════════════════════════════════════════════════════════════════════════
//
// The read arms called `execute_row_query` directly and built their own WHERE
// clause, so the operation `Authorizer` (#422) and the compiled page-size ceiling
// (#421) never applied to gRPC. #1348 fixed the one gate reachable without moving
// the arms; these cover the move itself.
//
// Each gate is a **pair** on **both** arms. A refusal-only test passes against an
// arm that refuses everything, and #1348 found these two arms had drifted apart in
// exactly the way a single-arm test would not have caught.
//
// The assertion for a refusal is that the adapter was never queried — "returned an
// error" alone would also hold for an arm that read every row and then failed.

struct GrpcDenyAll;
impl fraiseql_core::security::Authorizer for GrpcDenyAll {
    fn authorize(
        &self,
        _req: &fraiseql_core::security::AuthzRequest<'_>,
    ) -> fraiseql_core::error::Result<fraiseql_core::security::AuthzDecision> {
        Ok(fraiseql_core::security::AuthzDecision::Deny {
            reason: "denied for the test".into(),
        })
    }
}

struct GrpcAllowAll;
impl fraiseql_core::security::Authorizer for GrpcAllowAll {
    fn authorize(
        &self,
        _req: &fraiseql_core::security::AuthzRequest<'_>,
    ) -> fraiseql_core::error::Result<fraiseql_core::security::AuthzDecision> {
        Ok(fraiseql_core::security::AuthzDecision::Allow)
    }
}

fn executor_with_runtime_config<
    A: fraiseql_core::db::traits::DatabaseAdapter + fraiseql_core::db::traits::Writer + 'static,
>(
    schema: &CompiledSchema,
    adapter: Arc<A>,
    config: fraiseql_core::runtime::RuntimeConfig,
) -> Executor {
    Executor::with_config(schema.clone(), adapter, config)
}

fn authorizer_config(
    authorizer: Arc<dyn fraiseql_core::security::Authorizer>,
) -> fraiseql_core::runtime::RuntimeConfig {
    fraiseql_core::runtime::RuntimeConfig {
        authorizer: Some(authorizer),
        ..fraiseql_core::runtime::RuntimeConfig::default()
    }
}

/// A `ListUsersRequest`, optionally carrying a `limit`.
fn list_users_request(limit: Option<i32>) -> prost_reflect::DynamicMessage {
    let fds = build_descriptor_set();
    let pool = prost_reflect::DescriptorPool::decode(fds.encode_to_vec().as_slice()).unwrap();
    let desc = pool.get_message_by_name("fraiseql.v1.ListUsersRequest").unwrap();
    let mut msg = prost_reflect::DynamicMessage::new(desc.clone());
    if let Some(n) = limit {
        let field = desc.get_field_by_name("limit").unwrap();
        msg.set_field(&field, prost_reflect::Value::I32(n));
    }
    msg
}

fn user_row_descriptor() -> prost_reflect::MessageDescriptor {
    let fds = build_descriptor_set();
    let pool = prost_reflect::DescriptorPool::decode(fds.encode_to_vec().as_slice()).unwrap();
    pool.get_message_by_name("fraiseql.v1.User").unwrap()
}

/// Drain a streaming body so the read is actually polled.
async fn drain(
    body: impl futures::Stream<Item = Result<http_body::Frame<bytes::Bytes>, std::convert::Infallible>>,
) -> usize {
    futures::StreamExt::collect::<Vec<_>>(body).await.len()
}

/// The `grpc-status` of the trailers a streaming body ends with.
async fn final_status(
    body: impl futures::Stream<Item = Result<http_body::Frame<bytes::Bytes>, std::convert::Infallible>>,
) -> String {
    let frames = futures::StreamExt::collect::<Vec<_>>(body).await;
    let trailers = frames
        .into_iter()
        .filter_map(|frame| frame.unwrap().into_trailers().ok())
        .next_back()
        .expect("the body ends with trailers");
    trailers.get("grpc-status").unwrap().to_str().unwrap().to_string()
}

// ---- the operation Authorizer (#422), unary -------------------------------

#[tokio::test]
async fn a_denied_operation_never_reaches_the_database_on_the_unary_arm() {
    use fraiseql_server::routes::grpc::handler;

    let tmp = tempfile::tempdir().unwrap();
    let schema = build_grpc_schema(&write_descriptor(tmp.path()));
    let adapter =
        Arc::new(FailingAdapter::new().with_row_response("vr_tb_users", vec![alice_row()]));
    let type_def = schema.find_type("User").unwrap();
    let columns = handler::column_specs_from_type(type_def);
    let executor = executor_with_runtime_config(
        &schema,
        Arc::clone(&adapter),
        authorizer_config(Arc::new(GrpcDenyAll)),
    );
    let ctx = p1348_principal();

    let err = handler::execute_grpc_read(
        &executor,
        "users",
        &columns,
        true,
        &list_users_request(None),
        type_def,
        Some(&fraiseql_core::security::AdmittedCaller::for_test(ctx.clone())),
        &executor.request_budget(),
    )
    .await
    .expect_err("a denied operation must be refused");

    assert!(
        matches!(err, fraiseql_core::error::FraiseQLError::Authorization { .. }),
        "expected Authorization, got {err:?}"
    );
    assert_eq!(
        adapter.recorded_queries(),
        Vec::<String>::new(),
        "#1351: a denied read must not reach the database"
    );
}

#[tokio::test]
async fn the_same_operation_a_permitted_principal_makes_is_read_on_the_unary_arm() {
    use fraiseql_server::routes::grpc::handler;

    let tmp = tempfile::tempdir().unwrap();
    let schema = build_grpc_schema(&write_descriptor(tmp.path()));
    let adapter =
        Arc::new(FailingAdapter::new().with_row_response("vr_tb_users", vec![alice_row()]));
    let type_def = schema.find_type("User").unwrap();
    let columns = handler::column_specs_from_type(type_def);
    let executor = executor_with_runtime_config(
        &schema,
        Arc::clone(&adapter),
        authorizer_config(Arc::new(GrpcAllowAll)),
    );
    let ctx = p1348_principal();

    handler::execute_grpc_read(
        &executor,
        "users",
        &columns,
        true,
        &list_users_request(None),
        type_def,
        Some(&fraiseql_core::security::AdmittedCaller::for_test(ctx.clone())),
        &executor.request_budget(),
    )
    .await
    .expect("a permitted operation must be served");

    assert_eq!(
        adapter.recorded_queries(),
        vec!["vr_tb_users".to_string()],
        "the permitted read must reach the database — without this the case above \
         would hold for an arm that refuses everything"
    );
}

// ---- the operation Authorizer (#422), streaming ---------------------------

#[tokio::test]
async fn a_denied_operation_never_reaches_the_database_on_the_streaming_arm() {
    use fraiseql_server::routes::grpc::{handler, streaming};

    let tmp = tempfile::tempdir().unwrap();
    let schema = build_grpc_schema(&write_descriptor(tmp.path()));
    let adapter =
        Arc::new(FailingAdapter::new().with_row_response("vr_tb_users", vec![alice_row()]));
    let type_def = schema.find_type("User").unwrap();
    let columns = handler::column_specs_from_type(type_def);
    let executor = Arc::new(executor_with_runtime_config(
        &schema,
        Arc::clone(&adapter),
        authorizer_config(Arc::new(GrpcDenyAll)),
    ));
    let ctx = p1348_principal();

    let budget = Arc::new(executor.request_budget());
    let body = streaming::build_streaming_body(
        executor,
        "users".to_string(),
        columns,
        user_row_descriptor(),
        type_def,
        &list_users_request(None),
        Some(&fraiseql_core::security::AdmittedCaller::for_test(ctx.clone())),
        budget,
        10,
        Arc::new(fraiseql_server::config::ErrorSanitizer::disabled()),
    )
    .await;
    let frames = drain(body).await;

    assert_eq!(
        adapter.recorded_queries(),
        Vec::<String>::new(),
        "#1351: a denied streaming read must not reach the database — this arm had no \
         bound of any kind on the number of frames it would emit"
    );
    assert!(frames > 0, "the client must be told, as one trailers frame");
}

#[tokio::test]
async fn the_same_operation_a_permitted_principal_makes_is_read_on_the_streaming_arm() {
    use fraiseql_server::routes::grpc::{handler, streaming};

    let tmp = tempfile::tempdir().unwrap();
    let schema = build_grpc_schema(&write_descriptor(tmp.path()));
    let adapter =
        Arc::new(FailingAdapter::new().with_row_response("vr_tb_users", vec![alice_row()]));
    let type_def = schema.find_type("User").unwrap();
    let columns = handler::column_specs_from_type(type_def);
    let executor = Arc::new(executor_with_runtime_config(
        &schema,
        Arc::clone(&adapter),
        authorizer_config(Arc::new(GrpcAllowAll)),
    ));
    let ctx = p1348_principal();

    let budget = Arc::new(executor.request_budget());
    let body = streaming::build_streaming_body(
        executor,
        "users".to_string(),
        columns,
        user_row_descriptor(),
        type_def,
        &list_users_request(None),
        Some(&fraiseql_core::security::AdmittedCaller::for_test(ctx.clone())),
        budget,
        10,
        Arc::new(fraiseql_server::config::ErrorSanitizer::disabled()),
    )
    .await;
    drain(body).await;

    assert_eq!(
        adapter.recorded_queries(),
        vec!["vr_tb_users".to_string()],
        "the permitted streaming read must reach the database"
    );
}

// ---- the compiled page-size ceiling (#421), both arms ---------------------

#[tokio::test]
async fn a_page_over_the_compiled_ceiling_is_refused_on_the_unary_arm() {
    use fraiseql_server::routes::grpc::handler;

    let tmp = tempfile::tempdir().unwrap();
    let schema = build_grpc_schema(&write_descriptor(tmp.path()));
    let adapter =
        Arc::new(FailingAdapter::new().with_row_response("vr_tb_users", vec![alice_row()]));
    let type_def = schema.find_type("User").unwrap();
    let columns = handler::column_specs_from_type(type_def);
    let executor = executor_with_runtime_config(
        &schema,
        Arc::clone(&adapter),
        fraiseql_core::runtime::RuntimeConfig::default(),
    );

    let err = handler::execute_grpc_read(
        &executor,
        "users",
        &columns,
        true,
        &list_users_request(Some(5000)),
        type_def,
        None,
        &executor.request_budget(),
    )
    .await
    .expect_err("a page over the compiled ceiling must be refused");

    assert!(
        err.to_string().contains("maximum page size"),
        "the refusal must name the ceiling: {err}"
    );
    assert_eq!(
        adapter.recorded_queries(),
        Vec::<String>::new(),
        "#1351: refused before dispatch. This arm used to clamp silently to a \
         transport-local number the operator never wrote"
    );
}

#[tokio::test]
async fn a_page_under_the_compiled_ceiling_is_read_on_the_unary_arm() {
    use fraiseql_server::routes::grpc::handler;

    let tmp = tempfile::tempdir().unwrap();
    let schema = build_grpc_schema(&write_descriptor(tmp.path()));
    let adapter =
        Arc::new(FailingAdapter::new().with_row_response("vr_tb_users", vec![alice_row()]));
    let type_def = schema.find_type("User").unwrap();
    let columns = handler::column_specs_from_type(type_def);
    let executor = executor_with_runtime_config(
        &schema,
        Arc::clone(&adapter),
        fraiseql_core::runtime::RuntimeConfig::default(),
    );

    handler::execute_grpc_read(
        &executor,
        "users",
        &columns,
        true,
        &list_users_request(Some(10)),
        type_def,
        None,
        &executor.request_budget(),
    )
    .await
    .expect("a page under the ceiling must be served");

    assert_eq!(adapter.recorded_queries(), vec!["vr_tb_users".to_string()]);
}

#[tokio::test]
async fn a_page_over_the_compiled_ceiling_is_refused_on_the_streaming_arm() {
    use fraiseql_server::routes::grpc::{handler, streaming};

    let tmp = tempfile::tempdir().unwrap();
    let schema = build_grpc_schema(&write_descriptor(tmp.path()));
    let adapter =
        Arc::new(FailingAdapter::new().with_row_response("vr_tb_users", vec![alice_row()]));
    let type_def = schema.find_type("User").unwrap();
    let columns = handler::column_specs_from_type(type_def);
    let executor = Arc::new(executor_with_runtime_config(
        &schema,
        Arc::clone(&adapter),
        fraiseql_core::runtime::RuntimeConfig::default(),
    ));

    let budget = Arc::new(executor.request_budget());
    let body = streaming::build_streaming_body(
        executor,
        "users".to_string(),
        columns,
        user_row_descriptor(),
        type_def,
        &list_users_request(Some(5000)),
        None,
        budget,
        10,
        Arc::new(fraiseql_server::config::ErrorSanitizer::disabled()),
    )
    .await;
    let status = final_status(body).await;

    assert_eq!(
        adapter.recorded_queries(),
        Vec::<String>::new(),
        "#1351: the streaming arm is where a missing ceiling costs the most — it used \
         to pass `None` for the limit, so there was no bound at all"
    );
    assert_eq!(status, "3", "a page over the ceiling is INVALID_ARGUMENT, not INTERNAL");
}

/// A streaming read over `per_request_max` is refused before the statement, as
/// `RESOURCE_EXHAUSTED`: gRPC's code for an exceeded quota, as the unary arm answers it.
#[tokio::test]
async fn a_streaming_read_over_the_cost_ceiling_is_resource_exhausted() {
    use fraiseql_server::routes::grpc::{handler, streaming};

    let tmp = tempfile::tempdir().unwrap();
    let schema = build_grpc_schema(&write_descriptor(tmp.path()));
    let adapter =
        Arc::new(FailingAdapter::new().with_row_response("vr_tb_users", vec![alice_row()]));
    let type_def = schema.find_type("User").unwrap();
    let columns = handler::column_specs_from_type(type_def);
    let executor = Arc::new(executor_with_runtime_config(
        &schema,
        Arc::clone(&adapter),
        fraiseql_core::runtime::RuntimeConfig {
            max_operation_cost: Some(1),
            ..fraiseql_core::runtime::RuntimeConfig::default()
        },
    ));

    let budget = Arc::new(executor.request_budget());
    let body = streaming::build_streaming_body(
        executor,
        "users".to_string(),
        columns,
        user_row_descriptor(),
        type_def,
        &list_users_request(Some(5)),
        None,
        budget,
        10,
        Arc::new(fraiseql_server::config::ErrorSanitizer::disabled()),
    )
    .await;
    let status = final_status(body).await;

    assert_eq!(adapter.recorded_queries(), Vec::<String>::new(), "refused before the statement");
    assert_eq!(status, "8", "a read over the cost ceiling is RESOURCE_EXHAUSTED, not INTERNAL");
}

#[tokio::test]
async fn a_page_under_the_compiled_ceiling_is_read_on_the_streaming_arm() {
    use fraiseql_server::routes::grpc::{handler, streaming};

    let tmp = tempfile::tempdir().unwrap();
    let schema = build_grpc_schema(&write_descriptor(tmp.path()));
    let adapter =
        Arc::new(FailingAdapter::new().with_row_response("vr_tb_users", vec![alice_row()]));
    let type_def = schema.find_type("User").unwrap();
    let columns = handler::column_specs_from_type(type_def);
    let executor = Arc::new(executor_with_runtime_config(
        &schema,
        Arc::clone(&adapter),
        fraiseql_core::runtime::RuntimeConfig::default(),
    ));

    let budget = Arc::new(executor.request_budget());
    let body = streaming::build_streaming_body(
        executor,
        "users".to_string(),
        columns,
        user_row_descriptor(),
        type_def,
        &list_users_request(Some(10)),
        None,
        budget,
        10,
        Arc::new(fraiseql_server::config::ErrorSanitizer::disabled()),
    )
    .await;
    drain(body).await;

    assert_eq!(adapter.recorded_queries(), vec!["vr_tb_users".to_string()]);
}

/// #1528: a gRPC mutation meets the chokepoint's value check like every other write. The
/// descriptor carries `name` as a string while the schema declares it `Int` (a descriptor
/// out of step with the schema): refused before any function call.
#[tokio::test]
async fn a_wrong_typed_grpc_mutation_argument_is_refused_before_the_function() {
    let tmp = tempfile::tempdir().unwrap();
    let desc_path = write_descriptor(tmp.path());
    let mut schema = build_grpc_schema(&desc_path);
    let create = schema.mutations.iter_mut().find(|m| m.name == "createUser").unwrap();
    create.arguments = vec![fraiseql_core::schema::ArgumentDefinition::optional(
        "name",
        fraiseql_core::schema::FieldType::Int,
    )];
    schema.build_indexes();

    let adapter = Arc::new(
        FailingAdapter::new()
            .with_function_response("fn_create_user", vec![std::collections::HashMap::default()]),
    );
    let schema = Arc::new(schema);
    let svc = service_for_test(
        Arc::new(Executor::new((*schema).clone(), Arc::clone(&adapter))),
        None,
        None,
    )
    .unwrap()
    .unwrap()
    .service;

    let fds = build_descriptor_set();
    let pool = prost_reflect::DescriptorPool::decode(fds.encode_to_vec().as_slice()).unwrap();
    let req_desc = pool.get_message_by_name("fraiseql.v1.CreateUserRequest").unwrap();
    let mut req_msg = prost_reflect::DynamicMessage::new(req_desc.clone());
    req_msg.set_field(
        &req_desc.get_field_by_name("name").unwrap(),
        prost_reflect::Value::String("Charlie".into()),
    );
    let (_, grpc_status, _) = send_grpc(&svc, "CreateUser", &req_msg.encode_to_vec()).await;

    assert_eq!(grpc_status.as_deref(), Some("3"), "INVALID_ARGUMENT");
    assert!(
        !adapter.recorded_queries().iter().any(|q| q.contains("fn_create_user")),
        "the function never ran: {:?}",
        adapter.recorded_queries()
    );
}

/// A declared input rule holds a gRPC write as it holds every other: `CreateUserRequest`
/// carries `input`, a `ContactInput` message whose `contact` declares `email`. `"x"` is
/// refused before any function call; an address runs the function (the control).
#[tokio::test]
async fn a_declared_input_rule_refuses_a_grpc_write_before_the_function() {
    use fraiseql_core::{
        schema::{ArgumentDefinition, FieldType, InputFieldDefinition, InputObjectDefinition},
        validation::ValidationRule,
    };

    let mut fds = build_descriptor_set();
    let file = &mut fds.file[0];
    file.message_type.push(DescriptorProto {
        name: Some("ContactInput".into()),
        field: vec![FieldDescriptorProto {
            name: Some("contact".into()),
            number: Some(1),
            r#type: Some(field_descriptor_proto::Type::String.into()),
            label: Some(field_descriptor_proto::Label::Optional.into()),
            ..Default::default()
        }],
        ..Default::default()
    });
    let request = file
        .message_type
        .iter_mut()
        .find(|m| m.name.as_deref() == Some("CreateUserRequest"))
        .unwrap();
    request.field.push(FieldDescriptorProto {
        name: Some("input".into()),
        number: Some(3),
        r#type: Some(field_descriptor_proto::Type::Message.into()),
        type_name: Some(format!(".{PACKAGE}.ContactInput")),
        label: Some(field_descriptor_proto::Label::Optional.into()),
        ..Default::default()
    });
    let tmp = tempfile::tempdir().unwrap();
    let desc_path = tmp.path().join("descriptor.binpb");
    std::fs::write(&desc_path, fds.encode_to_vec()).unwrap();

    let mut schema = build_grpc_schema(&desc_path.to_string_lossy());
    schema.input_types.push(InputObjectDefinition::new("ContactInput").with_field(
        InputFieldDefinition::new("contact", "String").with_validation_rule(ValidationRule::Email),
    ));
    let create = schema.mutations.iter_mut().find(|m| m.name == "createUser").unwrap();
    create.arguments = vec![ArgumentDefinition::optional(
        "input",
        FieldType::Object("ContactInput".to_string()),
    )];
    schema.build_indexes();

    let pool = prost_reflect::DescriptorPool::decode(fds.encode_to_vec().as_slice()).unwrap();
    let req_desc = pool.get_message_by_name(&format!("{PACKAGE}.CreateUserRequest")).unwrap();
    let contact_desc = pool.get_message_by_name(&format!("{PACKAGE}.ContactInput")).unwrap();
    let message = |contact: &str| {
        let mut input = prost_reflect::DynamicMessage::new(contact_desc.clone());
        input.set_field(
            &contact_desc.get_field_by_name("contact").unwrap(),
            prost_reflect::Value::String(contact.into()),
        );
        let mut req = prost_reflect::DynamicMessage::new(req_desc.clone());
        req.set_field(
            &req_desc.get_field_by_name("input").unwrap(),
            prost_reflect::Value::Message(input),
        );
        req.encode_to_vec()
    };

    for (contact, refused) in [("x", true), ("ada@example.org", false)] {
        let adapter =
            Arc::new(FailingAdapter::new().with_function_response(
                "fn_create_user",
                vec![std::collections::HashMap::default()],
            ));
        let svc = service_for_test(
            Arc::new(Executor::new(schema.clone(), Arc::clone(&adapter))),
            None,
            None,
        )
        .unwrap()
        .unwrap()
        .service;
        let response = svc.oneshot(grpc_request("CreateUser", &message(contact))).await.unwrap();
        let header = |name: &str| {
            response.headers().get(name).and_then(|v| v.to_str().ok()).map(String::from)
        };
        let (grpc_status, grpc_message) = (header("grpc-status"), header("grpc-message"));
        let ran = adapter.recorded_queries().iter().any(|q| q.contains("fn_create_user"));
        if refused {
            assert_eq!(grpc_status.as_deref(), Some("3"), "INVALID_ARGUMENT: {grpc_message:?}");
            let text = grpc_message.unwrap_or_default();
            assert!(text.contains("input.contact") && text.contains("email"), "{text}");
            assert!(!ran, "the function never ran: {:?}", adapter.recorded_queries());
        } else {
            assert!(ran, "the control runs the function: {grpc_status:?} {grpc_message:?}");
        }
    }
}

// ═══════════════════════════════════════════════════════════════════════════
// #1638 — the client IP follows proxy trust; engine text never reaches a status
// ═══════════════════════════════════════════════════════════════════════════

/// The peer every rate-limit case connects from.
const PEER: &str = "198.51.100.7:40000";

/// A limiter of one request per window, trusting proxy headers or not.
fn one_request_limiter(trust_proxy_headers: bool) -> Arc<fraiseql_server::middleware::RateLimiter> {
    use fraiseql_server::middleware::rate_limit::RateLimitConfig;
    Arc::new(fraiseql_server::middleware::RateLimiter::new(RateLimitConfig {
        enabled: true,
        rps_per_ip: 1,
        rps_per_user: 1,
        burst_size: 1,
        cleanup_interval_secs: 300,
        trust_proxy_headers,
        trusted_proxy_cidrs: Vec::new(),
        max_buckets: 100_000,
    }))
}

/// An anonymous `GetUser` from [`PEER`], as axum delivers it, claiming `forwarded_for`.
async fn get_user_forwarded_for(svc: &DynamicGrpcService, forwarded_for: &str) -> Option<String> {
    let fds = build_descriptor_set();
    let pool = prost_reflect::DescriptorPool::decode(fds.encode_to_vec().as_slice()).unwrap();
    let req_desc = pool.get_message_by_name("fraiseql.v1.GetUserRequest").unwrap();
    let mut req =
        grpc_request("GetUser", &prost_reflect::DynamicMessage::new(req_desc).encode_to_vec());
    req.headers_mut().insert("x-forwarded-for", forwarded_for.parse().unwrap());
    req.extensions_mut()
        .insert(axum::extract::ConnectInfo::<std::net::SocketAddr>(PEER.parse().unwrap()));
    let response = svc.clone().oneshot(req).await.expect("service call should not error");
    response
        .headers()
        .get("grpc-status")
        .and_then(|v| v.to_str().ok())
        .map(String::from)
}

/// Without proxy trust the bucket is the peer's, so a client cannot mint a fresh bucket
/// per request by varying `X-Forwarded-For`.
#[tokio::test]
async fn a_spoofed_forwarded_for_does_not_move_the_rate_limit_key() {
    let tmp = tempfile::tempdir().unwrap();
    let schema = build_grpc_schema(&write_descriptor(tmp.path()));
    let adapter = FailingAdapter::new().with_row_response("vr_tb_users", vec![alice_row()]);
    let svc = build_service_with_rate_limiter(adapter, schema, one_request_limiter(false));

    assert_eq!(get_user_forwarded_for(&svc, "1.1.1.1").await.as_deref(), Some("0"));
    assert_eq!(
        get_user_forwarded_for(&svc, "2.2.2.2").await.as_deref(),
        Some("8"),
        "the same peer is one bucket whatever X-Forwarded-For claims (RESOURCE_EXHAUSTED)"
    );
}

/// The control: behind a trusted proxy the forwarded client is the bucket, so two
/// clients behind one proxy are not one client.
#[tokio::test]
async fn a_forwarded_for_from_a_trusted_proxy_keys_the_rate_limit() {
    let tmp = tempfile::tempdir().unwrap();
    let schema = build_grpc_schema(&write_descriptor(tmp.path()));
    let adapter = FailingAdapter::new().with_row_response("vr_tb_users", vec![alice_row()]);
    let svc = build_service_with_rate_limiter(adapter, schema, one_request_limiter(true));

    assert_eq!(get_user_forwarded_for(&svc, "1.1.1.1").await.as_deref(), Some("0"));
    assert_eq!(
        get_user_forwarded_for(&svc, "2.2.2.2").await.as_deref(),
        Some("0"),
        "a second forwarded client behind a trusted proxy has its own bucket"
    );
}

/// Database text an engine error may carry, which no status message may echo.
const LEAKED: &str = "relation \"secret_tbl\" does not exist";
/// What the enabled sanitizer says instead, after the error kind (as Flight renders it).
const SANITIZED_DATABASE: &str = "Database error: An internal error occurred";
const SANITIZED_INTERNAL: &str = "Internal error: An internal error occurred";

/// A service whose engine fails its first statement with [`LEAKED`] (or serves `rows`),
/// behind a sanitizer that is enabled, as a production deployment's is.
fn sanitizing_service(adapter: FailingAdapter) -> (DynamicGrpcService, tempfile::TempDir) {
    let tmp = tempfile::tempdir().unwrap();
    let schema = Arc::new(build_grpc_schema(&write_descriptor(tmp.path())));
    let sanitizer = fraiseql_server::config::ErrorSanitizer::new(
        fraiseql_server::config::ErrorSanitizationConfig {
            enabled: true,
            ..fraiseql_server::config::ErrorSanitizationConfig::default()
        },
    );
    let services = service_sanitizing(
        Arc::new(Executor::new((*schema).clone(), Arc::new(adapter))),
        None,
        None,
        sanitizer,
    )
    .unwrap()
    .unwrap();
    (services.service, tmp)
}

fn failing_with_leak() -> FailingAdapter {
    FailingAdapter::new().fail_on_query(0).fail_with_error(
        fraiseql_test_utils::failing_adapter::FailError::Database {
            message:   LEAKED.to_string(),
            sql_state: Some("42P01".to_string()),
        },
    )
}

/// A `User` row whose non-null `name` is `NULL`: a row the schema forbids.
fn row_missing_a_non_null_field() -> Vec<ColumnValue> {
    vec![
        ColumnValue::Text("a1b2c3".into()),
        ColumnValue::Null,
        ColumnValue::Text("alice@example.com".into()),
        ColumnValue::Int32(30),
    ]
}

/// The status message of a unary call, read from the response headers.
async fn unary_message(svc: &DynamicGrpcService, method: &str, request: &str) -> Option<String> {
    let fds = build_descriptor_set();
    let pool = prost_reflect::DescriptorPool::decode(fds.encode_to_vec().as_slice()).unwrap();
    let desc = pool.get_message_by_name(request).unwrap();
    let mut msg = prost_reflect::DynamicMessage::new(desc.clone());
    if let Some(field) = desc.get_field_by_name("name") {
        msg.set_field(&field, prost_reflect::Value::String("Charlie".into()));
    }
    let response = svc
        .clone()
        .oneshot(grpc_request(method, &msg.encode_to_vec()))
        .await
        .expect("service call should not error");
    response
        .headers()
        .get("grpc-message")
        .and_then(|v| v.to_str().ok())
        .map(String::from)
}

/// The status message of a server-streaming call, read from its trailers.
async fn streaming_message(svc: &DynamicGrpcService) -> Option<String> {
    let fds = build_descriptor_set();
    let pool = prost_reflect::DescriptorPool::decode(fds.encode_to_vec().as_slice()).unwrap();
    let msg = prost_reflect::DynamicMessage::new(
        pool.get_message_by_name("fraiseql.v1.ListUsersRequest").unwrap(),
    );
    let response = svc
        .clone()
        .oneshot(grpc_request("ListUsers", &msg.encode_to_vec()))
        .await
        .expect("service call should not error");
    let collected = response.into_body().collect().await.expect("collect body");
    collected
        .trailers()
        .and_then(|t| t.get("grpc-message"))
        .and_then(|v| v.to_str().ok())
        .map(String::from)
}

/// One assertion for every site: the sanitized text, positively, so a dropped
/// `grpc-message` cannot pass for a sanitized one.
fn assert_sanitized(site: &str, message: Option<&str>, expected: &str) {
    assert_eq!(message, Some(expected), "{site}: the status must carry the sanitized text");
}

#[tokio::test]
async fn a_failed_unary_read_does_not_echo_engine_text() {
    let (svc, _tmp) = sanitizing_service(failing_with_leak());
    let message = unary_message(&svc, "GetUser", "fraiseql.v1.GetUserRequest").await;
    assert_sanitized("unary read", message.as_deref(), SANITIZED_DATABASE);
}

#[tokio::test]
async fn a_failed_mutation_does_not_echo_engine_text() {
    let (svc, _tmp) = sanitizing_service(failing_with_leak());
    let message = unary_message(&svc, "CreateUser", "fraiseql.v1.CreateUserRequest").await;
    assert_sanitized("mutation", message.as_deref(), SANITIZED_DATABASE);
}

#[tokio::test]
async fn a_failed_streaming_read_does_not_echo_engine_text() {
    let (svc, _tmp) = sanitizing_service(failing_with_leak());
    assert_sanitized(
        "streaming read",
        streaming_message(&svc).await.as_deref(),
        SANITIZED_DATABASE,
    );
}

#[tokio::test]
async fn a_forbidden_unary_row_does_not_echo_its_diagnosis() {
    let adapter = FailingAdapter::new()
        .with_row_response("vr_tb_users", vec![row_missing_a_non_null_field()]);
    let (svc, _tmp) = sanitizing_service(adapter);
    let message = unary_message(&svc, "GetUser", "fraiseql.v1.GetUserRequest").await;
    assert_sanitized("unary incomplete row", message.as_deref(), SANITIZED_INTERNAL);
}

#[tokio::test]
async fn a_forbidden_streamed_row_does_not_echo_its_diagnosis() {
    let adapter = FailingAdapter::new()
        .with_row_response("vr_tb_users", vec![row_missing_a_non_null_field()]);
    let (svc, _tmp) = sanitizing_service(adapter);
    assert_sanitized(
        "streamed incomplete row",
        streaming_message(&svc).await.as_deref(),
        SANITIZED_INTERNAL,
    );
}

#[tokio::test]
async fn a_stream_that_fails_part_way_does_not_echo_engine_text() {
    let adapter = FailingAdapter::new()
        .with_row_response("vr_tb_users", vec![alice_row(), bob_row()])
        .fail_stream_after(
            1,
            fraiseql_test_utils::failing_adapter::FailError::Database {
                message:   LEAKED.to_string(),
                sql_state: Some("08006".to_string()),
            },
        );
    let (svc, _tmp) = sanitizing_service(adapter);
    assert_sanitized(
        "stream failing part-way",
        streaming_message(&svc).await.as_deref(),
        SANITIZED_DATABASE,
    );
}

// ═══════════════════════════════════════════════════════════════════════════
// A stream cut part-way through a frame group delivers the rows before the cut
// ═══════════════════════════════════════════════════════════════════════════

/// The `grpc-status` and the decoded `User` messages of a `ListUsers` stream over
/// `executor`.
async fn cut_stream(executor: Executor) -> (Option<String>, Vec<String>) {
    let svc = service_for_test(Arc::new(executor), None, None)
        .expect("the service should build")
        .expect("gRPC should be enabled")
        .service;
    let fds = build_descriptor_set();
    let pool = prost_reflect::DescriptorPool::decode(fds.encode_to_vec().as_slice()).unwrap();
    let request = prost_reflect::DynamicMessage::new(
        pool.get_message_by_name("fraiseql.v1.ListUsersRequest").unwrap(),
    );

    let (status, body) = send_grpc_streaming(&svc, "ListUsers", &request.encode_to_vec()).await;

    let name = pool.get_message_by_name("fraiseql.v1.User").unwrap();
    let name = name.get_field_by_name("name").unwrap();
    let names = decode_streaming_frames(&body, "User")
        .iter()
        .map(|user| user.get_field(&name).as_str().unwrap_or_default().to_string())
        .collect();
    (status, names)
}

/// The response-bytes ceiling cuts the stream at the row that crosses it. The row before
/// it, in the same frame group, was charged and encoded: it is delivered, then the
/// trailers that say why the delivery stopped.
#[tokio::test]
async fn a_stream_cut_by_the_bytes_ceiling_mid_group_delivers_the_rows_before_it() {
    let tmp = tempfile::tempdir().unwrap();
    let schema = build_grpc_schema(&write_descriptor(tmp.path()));
    let alice = fraiseql_core::security::ResponseBudget::new(Some(u64::MAX)).unwrap();
    alice.charge_column_row(&alice_row()).unwrap();
    let config = fraiseql_core::runtime::RuntimeConfig {
        max_response_bytes: Some(alice.used()),
        ..fraiseql_core::runtime::RuntimeConfig::default()
    };
    let adapter =
        FailingAdapter::new().with_row_response("vr_tb_users", vec![alice_row(), bob_row()]);

    let (status, names) =
        cut_stream(Executor::with_config(schema, Arc::new(adapter), config)).await;

    assert_ne!(status.as_deref(), Some("0"), "the cut is not a completed delivery");
    assert!(status.is_some(), "the trailers say why the delivery stopped");
    assert_eq!(names, ["Alice"], "the row before the cut is delivered, the crossing one is not");
}

/// The same for a row the schema forbids: the rows encoded before it go out first.
#[tokio::test]
async fn a_forbidden_row_mid_group_ends_the_stream_after_the_rows_before_it() {
    let tmp = tempfile::tempdir().unwrap();
    let schema = build_grpc_schema(&write_descriptor(tmp.path()));
    let adapter = FailingAdapter::new()
        .with_row_response("vr_tb_users", vec![alice_row(), row_missing_a_non_null_field()]);

    let (status, names) = cut_stream(Executor::new(schema, Arc::new(adapter))).await;

    assert_eq!(status.as_deref(), Some("13"), "a forbidden row is INTERNAL");
    assert_eq!(names, ["Alice"]);
}

// ═══════════════════════════════════════════════════════════════════════════
// A Decimal column on the wire (#1765)
// ═══════════════════════════════════════════════════════════════════════════

/// How a test's proto declares the `User.balance` field the schema types `Decimal`.
enum BalanceProto {
    Double,
    String,
    /// A `fraiseql.v1.Decimal { string value = 1; }`, the `google.type.Decimal` shape.
    DecimalMessage,
}

/// [`build_descriptor_set`] with `User.balance` (field 5) declared as `kind`.
fn decimal_descriptor_set(kind: &BalanceProto) -> FileDescriptorSet {
    let mut fds = build_descriptor_set();
    let file = &mut fds.file[0];
    let (r#type, type_name) = match kind {
        BalanceProto::Double => (field_descriptor_proto::Type::Double, None),
        BalanceProto::String => (field_descriptor_proto::Type::String, None),
        BalanceProto::DecimalMessage => {
            file.message_type.push(DescriptorProto {
                name: Some("Decimal".into()),
                field: vec![FieldDescriptorProto {
                    name: Some("value".into()),
                    number: Some(1),
                    r#type: Some(field_descriptor_proto::Type::String.into()),
                    label: Some(field_descriptor_proto::Label::Optional.into()),
                    ..Default::default()
                }],
                ..Default::default()
            });
            (field_descriptor_proto::Type::Message, Some(".fraiseql.v1.Decimal".to_string()))
        },
    };
    let user = file
        .message_type
        .iter_mut()
        .find(|m| m.name.as_deref() == Some("User"))
        .expect("User message");
    user.field.push(FieldDescriptorProto {
        name: Some("balance".into()),
        number: Some(5),
        r#type: Some(r#type.into()),
        type_name,
        label: Some(field_descriptor_proto::Label::Optional.into()),
        ..Default::default()
    });
    fds
}

/// The `User` schema with a `balance: Decimal`, served from a descriptor declaring it `kind`.
fn decimal_schema(dir: &std::path::Path, kind: &BalanceProto) -> CompiledSchema {
    let path = dir.join("descriptor.binpb");
    std::fs::write(&path, decimal_descriptor_set(kind).encode_to_vec()).expect("write descriptor");
    let mut schema = build_grpc_schema(&path.to_string_lossy());
    let user = schema.types.iter_mut().find(|t| t.name == "User").expect("User type");
    user.fields.push(
        TestFieldBuilder::nullable("balance", fraiseql_core::schema::FieldType::Decimal).build(),
    );
    schema.build_indexes();
    schema
}

/// A Decimal column whose proto field is a `double` cannot carry its digits, so the service
/// refuses to build, naming the field and what to declare instead. Checked once with only the
/// unary `GetUser` served and once with only the server-streaming `ListUsers`: each kind of
/// read is checked where it is built.
#[test]
fn a_decimal_the_proto_declares_double_is_refused_at_boot() {
    for served in ["user", "users"] {
        let tmp = tempfile::tempdir().unwrap();
        let mut schema = decimal_schema(tmp.path(), &BalanceProto::Double);
        schema.queries.retain(|query| query.name == served);
        schema.build_indexes();
        let schema = Arc::new(schema);
        let refused = service_for_test(
            Arc::new(Executor::new((*schema).clone(), Arc::new(FailingAdapter::new()))),
            None,
            None,
        );
        let Err(error) = refused else {
            panic!("serving only `{served}`: a Decimal declared `double` must refuse the service");
        };
        let message = error.to_string();
        assert!(
            message.contains("fraiseql.v1.User.balance") && message.contains("string"),
            "serving only `{served}`: the refusal must name the field and the fix: {message}"
        );
    }
}

/// The service refused at build, and the message it was refused with.
fn build_refusal(schema: CompiledSchema) -> String {
    let schema = Arc::new(schema);
    let built = service_for_test(
        Arc::new(Executor::new((*schema).clone(), Arc::new(FailingAdapter::new()))),
        None,
        None,
    );
    match built {
        Err(error) => error.to_string(),
        Ok(_) => panic!("the service must be refused"),
    }
}

/// A descriptor path that cannot be read refuses the service, naming the path.
#[test]
fn a_descriptor_that_cannot_be_read_refuses_the_service() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("absent.binpb");
    let message = build_refusal(build_grpc_schema(&path.to_string_lossy()));
    assert!(
        message.contains("Failed to read gRPC descriptor file") && message.contains("absent.binpb"),
        "{message}"
    );
}

/// A descriptor file that is not a `FileDescriptorSet` refuses the service.
#[test]
fn a_descriptor_that_does_not_decode_refuses_the_service() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("garbage.binpb");
    std::fs::write(&path, [0xff_u8; 16]).unwrap();
    let message = build_refusal(build_grpc_schema(&path.to_string_lossy()));
    assert!(message.contains("Failed to decode gRPC descriptor file"), "{message}");
}

/// A descriptor that declares messages and no service refuses the service.
#[test]
fn a_descriptor_with_no_service_refuses_the_service() {
    let tmp = tempfile::tempdir().unwrap();
    let mut fds = build_descriptor_set();
    for file in &mut fds.file {
        file.service.clear();
    }
    let path = tmp.path().join("messages.binpb");
    std::fs::write(&path, fds.encode_to_vec()).unwrap();
    let message = build_refusal(build_grpc_schema(&path.to_string_lossy()));
    assert!(message.contains("No gRPC service found"), "{message}");
}

/// A temporal column whose proto field is not a `string` cannot carry its text, so the
/// service refuses to build, naming the field. Checked with only the unary `GetUser` served
/// and with only the server-streaming `ListUsers`: each kind of read is checked where it is
/// built.
#[test]
fn a_temporal_column_the_proto_declares_int_is_refused_at_boot() {
    for served in ["user", "users"] {
        let tmp = tempfile::tempdir().unwrap();
        let mut schema = build_grpc_schema(&write_descriptor(tmp.path()));
        schema.queries.retain(|query| query.name == served);
        let user = schema.types.iter_mut().find(|t| t.name == "User").expect("User type");
        let age = user.fields.iter_mut().find(|f| f.name == "age").expect("age field");
        age.field_type = fraiseql_core::schema::FieldType::Date;
        schema.build_indexes();
        let message = build_refusal(schema);
        assert!(
            message.contains("fraiseql.v1.User.age") && message.contains("string"),
            "serving only `{served}`: {message}"
        );
    }
}

/// `google.type.Decimal` has no `NaN` or infinity, so a `NUMERIC` holding one cannot be put in
/// a decimal message: the read is refused, naming the field and the value, on the unary and
/// the streaming path alike. A `string` field carries the value as its text.
#[tokio::test]
async fn a_numeric_a_decimal_message_cannot_hold_is_refused_naming_it() {
    for special in ["NaN", "Infinity", "-Infinity"] {
        let mut row = alice_row();
        row.push(ColumnValue::Decimal(special.into()));
        for kind in [BalanceProto::DecimalMessage, BalanceProto::String] {
            let tmp = tempfile::tempdir().unwrap();
            let adapter = FailingAdapter::new().with_row_response("vr_tb_users", vec![row.clone()]);
            let svc = build_service(adapter, decimal_schema(tmp.path(), &kind));
            let unary = unary_message(&svc, "GetUser", "fraiseql.v1.GetUserRequest").await;
            let streaming = streaming_message(&svc).await;
            for (path, message) in [("unary", unary), ("streaming", streaming)] {
                match kind {
                    BalanceProto::DecimalMessage => {
                        let message = message.unwrap_or_default();
                        assert!(
                            message.contains("fraiseql.v1.User.balance")
                                && message.contains(&format!("`{special}`")),
                            "{path} {special}: the refusal must name the field and the value: \
                             {message:?}"
                        );
                    },
                    _ => assert_eq!(message, None, "{path} {special}: a string field carries it"),
                }
            }
        }
    }
}

/// A Decimal column reaches a `string` field, and a decimal message's `value`, with every
/// digit and its scale.
#[tokio::test]
async fn a_decimal_reaches_the_client_with_its_digits() {
    for kind in [BalanceProto::String, BalanceProto::DecimalMessage] {
        let tmp = tempfile::tempdir().unwrap();
        let schema = decimal_schema(tmp.path(), &kind);
        let mut row = alice_row();
        row.push(ColumnValue::Decimal("12345678901234567.89".into()));
        let adapter = FailingAdapter::new().with_row_response("vr_tb_users", vec![row]);
        let svc = build_service(adapter, schema);

        let pool = prost_reflect::DescriptorPool::decode(
            decimal_descriptor_set(&kind).encode_to_vec().as_slice(),
        )
        .unwrap();
        let request = prost_reflect::DynamicMessage::new(
            pool.get_message_by_name("fraiseql.v1.GetUserRequest").unwrap(),
        );
        let (status, grpc_status, body) =
            send_grpc(&svc, "GetUser", &request.encode_to_vec()).await;
        assert_eq!(status, http::StatusCode::OK);
        assert_eq!(grpc_status.as_deref(), Some("0"), "gRPC status should be OK");

        let user_desc = pool.get_message_by_name("fraiseql.v1.User").unwrap();
        let user = prost_reflect::DynamicMessage::decode(user_desc.clone(), &body[5..]).unwrap();
        let balance = user.get_field(&user_desc.get_field_by_name("balance").unwrap()).into_owned();
        let digits = match (&kind, balance) {
            (BalanceProto::String, prost_reflect::Value::String(s)) => s,
            (BalanceProto::DecimalMessage, prost_reflect::Value::Message(m)) => m
                .get_field_by_name("value")
                .expect("value")
                .as_str()
                .unwrap_or_default()
                .to_owned(),
            (_, other) => panic!("balance arrived as {other:?}"),
        };
        assert_eq!(digits, "12345678901234567.89");
    }
}

// ═══════════════════════════════════════════════════════════════════════════
// Refusal cells of the transport refusal matrix
// ═══════════════════════════════════════════════════════════════════════════

/// The embedder seam over tokens from a real issuer and a real store of ended sessions.
///
/// Auth-only: the seam takes a validator, a session store and the identity argument,
/// none of which a build without `auth` has.
#[cfg(feature = "auth")]
mod refusal_cells {
    use fraiseql_core::security::{OidcConfig, OidcValidator};
    use fraiseql_server::token_revocation::{
        InMemoryRevocationStore, RevocationStore, TokenRevocationManager,
    };
    use fraiseql_test_support::issuer::TestIssuer;

    use super::*;

    struct Seam {
        svc:      DynamicGrpcService,
        issuer:   TestIssuer,
        sessions: Arc<TokenRevocationManager>,
    }

    impl Seam {
        async fn start() -> Self {
            Self::start_limited(None).await
        }

        /// The seam, its calls rate-limited by `limiter` when one is lent.
        async fn start_limited(
            limiter: Option<Arc<fraiseql_server::middleware::RateLimiter>>,
        ) -> Self {
            let issuer = TestIssuer::start().await;
            let validator = OidcValidator::new(OidcConfig {
                issuer: Some(issuer.issuer().to_string()),
                audience: Some(issuer.audience().to_string()),
                required: true,
                allowed_algorithms: vec!["ES256".to_string()],
                ..OidcConfig::default()
            })
            .await
            .expect("the test issuer is discoverable");
            let store: Arc<dyn RevocationStore> = Arc::new(InMemoryRevocationStore::new());
            let sessions = Arc::new(TokenRevocationManager::new(store, false, false, 86_400));
            let tmp = tempfile::tempdir().unwrap();
            let schema = Arc::new(build_grpc_schema(&write_descriptor(tmp.path())));
            let adapter =
                Arc::new(FailingAdapter::new().with_row_response("vr_tb_users", vec![alice_row()]));
            let svc = builder(
                Arc::new(Executor::new((*schema).clone(), adapter)),
                fraiseql_server::identity::RequestIdentity::default(),
                Arc::new(fraiseql_server::config::ErrorSanitizer::disabled()),
            )
            .oidc_validator(Arc::new(validator))
            .revocation(Arc::clone(&sessions));
            let svc = match limiter {
                Some(limiter) => svc.rate_limiter(limiter),
                None => svc,
            }
            .build()
            .unwrap()
            .unwrap()
            .service;
            Self {
                svc,
                issuer,
                sessions,
            }
        }

        fn token(&self, sub: &str, tenant: &str) -> String {
            self.issuer.mint(&self.issuer.claims().set("sub", sub).set("tenant_id", tenant))
        }

        /// The `grpc-status` of a `GetUser` call with `headers`, and whether the row came back.
        async fn get_user(&self, headers: &[(&str, String)]) -> (Option<String>, bool) {
            self.get_user_from(None, headers).await
        }

        /// [`get_user`](Self::get_user), sent from the transport peer `peer_ip` when named.
        async fn get_user_from(
            &self,
            peer_ip: Option<&str>,
            headers: &[(&str, String)],
        ) -> (Option<String>, bool) {
            let fds = build_descriptor_set();
            let pool =
                prost_reflect::DescriptorPool::decode(fds.encode_to_vec().as_slice()).unwrap();
            let request_type = pool.get_message_by_name("fraiseql.v1.GetUserRequest").unwrap();
            let mut request = grpc_request(
                "GetUser",
                &prost_reflect::DynamicMessage::new(request_type).encode_to_vec(),
            );
            for (name, value) in headers {
                request.headers_mut().insert(
                    http::HeaderName::from_bytes(name.as_bytes()).unwrap(),
                    http::HeaderValue::from_str(value).unwrap(),
                );
            }
            if let Some(peer_ip) = peer_ip {
                request.extensions_mut().insert(
                    axum::extract::ConnectInfo::<std::net::SocketAddr>(
                        format!("{peer_ip}:40000").parse().unwrap(),
                    ),
                );
            }
            let response = self.svc.clone().oneshot(request).await.expect("service call");
            let status = response
                .headers()
                .get("grpc-status")
                .and_then(|v| v.to_str().ok())
                .map(String::from);
            let body = response.into_body().collect().await.unwrap().to_bytes();
            (status, String::from_utf8_lossy(&body).contains("Alice"))
        }
    }

    /// Case 2: a token whose session was ended is UNAUTHENTICATED, and the same token was
    /// served before, so the refusal is the ended session's.
    #[tokio::test]
    async fn a_token_whose_session_was_ended_is_unauthenticated() {
        let seam = Seam::start().await;
        let token = format!("Bearer {}", seam.token("u-ended", "ta"));
        let (status, served) = seam.get_user(&[("authorization", token.clone())]).await;
        assert_eq!((status.as_deref(), served), (Some("0"), true), "served before it ended");
        seam.sessions.revoke_all_for_user("u-ended").await.unwrap();
        let (status, served) = seam.get_user(&[("authorization", token)]).await;
        assert_eq!((status.as_deref(), served), (Some("16"), false));
    }

    /// A service built for one tenant (`GrpcTenancy::Single`) serves the one executor it is
    /// built with to every caller: neither the tenant a token is bound to nor a tenant named
    /// in request metadata picks an executor (docs/architecture/grpc.md). The refusal matrix
    /// measures cases 3 and 5 under the tenancy runtime instead, where each call is refused
    /// (`tenancy_runtime::a_registry_installed_after_the_build_refuses_each_call_before_any_read`).
    #[tokio::test]
    async fn a_single_tenant_service_serves_every_caller_from_its_one_executor() {
        let seam = Seam::start().await;
        let bound = format!("Bearer {}", seam.token("u-single", "p1844notregistered"));
        let (status, served) = seam.get_user(&[("authorization", bound.clone())]).await;
        assert_eq!((status.as_deref(), served), (Some("0"), true), "the token's tenant");
        let (status, served) = seam
            .get_user(&[
                ("authorization", bound),
                ("x-tenant-id", "p1844other".to_string()),
            ])
            .await;
        assert_eq!((status.as_deref(), served), (Some("0"), true), "a tenant in metadata");
    }

    // ── The record of each refusal ───────────────────────────────────────────────
    //
    // Each cell sends from its own transport peer and reads only the records naming it,
    // so cells running in parallel never read each other's. Each refusal cell finds exactly
    // one record, which also shows the ledger is the logger these calls write to.

    /// The refusal records whose client is `peer_ip`.
    fn records_from(peer_ip: &str) -> Vec<fraiseql_auth::audit::logger::AuditEntry> {
        let named = format!("peer_ip=\"{peer_ip}\"");
        super::LEDGER
            .entries
            .lock()
            .unwrap()
            .iter()
            .filter(|entry| {
                !entry.success
                    && entry
                        .context
                        .as_deref()
                        .is_some_and(|context| context.split("; ").any(|field| field == named))
            })
            .cloned()
            .collect()
    }

    /// The one record naming `peer_ip`, as `(event, step, reason, subject)`, after checking
    /// that no byte of `secrets` is in it.
    fn the_record_from(
        peer_ip: &str,
        secrets: &[&str],
    ) -> (String, String, Option<String>, Option<String>) {
        let records = records_from(peer_ip);
        assert_eq!(records.len(), 1, "one record names {peer_ip}: {records:?}");
        let record = &records[0];
        let serialized = serde_json::to_string(record).unwrap();
        for secret in secrets {
            assert!(!serialized.contains(secret), "the record carries `{secret}`: {serialized}");
        }
        (
            record.event_type.as_str().to_string(),
            record.operation.clone(),
            record.error_message.clone(),
            record.subject.clone(),
        )
    }

    /// A call with no credential, where one is required, is recorded as an
    /// authentication failure naming its client.
    #[tokio::test]
    async fn a_call_with_no_credential_is_recorded() {
        let seam = Seam::start().await;
        let (status, _) = seam.get_user_from(Some("203.0.113.31"), &[]).await;
        assert_eq!(status.as_deref(), Some("16"));
        let (event, step, reason, subject) = the_record_from("203.0.113.31", &[]);
        assert_eq!(
            (event.as_str(), step.as_str(), reason.as_deref(), subject),
            ("auth_failure", "authenticate", Some("Authentication required"), None)
        );
    }

    /// An `Authorization` header that is not a bearer credential is recorded, and the
    /// record carries none of the header's bytes.
    #[tokio::test]
    async fn a_header_that_is_not_a_bearer_credential_is_recorded() {
        const MARKER: &str = "p3c-marker-basic-credential";
        let seam = Seam::start().await;
        let header = format!("Basic {MARKER}");
        let (status, _) =
            seam.get_user_from(Some("203.0.113.32"), &[("authorization", header)]).await;
        assert_eq!(status.as_deref(), Some("16"));
        let (event, step, reason, subject) = the_record_from("203.0.113.32", &[MARKER]);
        assert_eq!(
            (event.as_str(), step.as_str(), reason.as_deref(), subject),
            (
                "auth_failure",
                "authenticate",
                Some("Invalid Authorization header format"),
                None
            )
        );
    }

    /// An `Authorization` header whose value is not visible ASCII is refused and recorded
    /// as one that is not a bearer credential, without its bytes.
    #[tokio::test]
    async fn a_header_that_is_not_visible_ascii_is_recorded_as_malformed() {
        const MARKER: &str = "p3c-marker-not-visible-ascii";
        let seam = Seam::start().await;
        let header = format!("Bearer {MARKER}\u{f6}");
        let (status, _) =
            seam.get_user_from(Some("203.0.113.38"), &[("authorization", header)]).await;
        assert_eq!(status.as_deref(), Some("16"));
        let (event, step, reason, subject) = the_record_from("203.0.113.38", &[MARKER]);
        assert_eq!(
            (event.as_str(), step.as_str(), reason.as_deref(), subject),
            (
                "auth_failure",
                "authenticate",
                Some("Invalid Authorization header format"),
                None
            )
        );
    }

    /// A bearer credential that is not a token is recorded, without its bytes.
    #[tokio::test]
    async fn a_credential_that_is_not_a_token_is_recorded() {
        const MARKER: &str = "p3c-marker-not-a-token";
        let seam = Seam::start().await;
        let header = format!("Bearer {MARKER}");
        let (status, _) =
            seam.get_user_from(Some("203.0.113.33"), &[("authorization", header)]).await;
        assert_eq!(status.as_deref(), Some("16"));
        let (event, step, _, subject) = the_record_from("203.0.113.33", &[MARKER]);
        assert_eq!(
            (event.as_str(), step.as_str(), subject),
            ("auth_failure", "authenticate", None)
        );
    }

    /// An expired token is recorded, and the record carries no part of the token: not
    /// the whole, not its signature, not the marker in its claims.
    #[tokio::test]
    async fn an_expired_token_is_recorded() {
        const MARKER: &str = "p3c-marker-expired-jti";
        let seam = Seam::start().await;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let token = seam.issuer.mint(
            &seam
                .issuer
                .claims()
                .set("sub", "u-p3c-expired")
                .set("jti", MARKER)
                .set("iat", now - 7200)
                .set("nbf", now - 7200)
                .set("exp", now - 3600),
        );
        let signature = token.rsplit('.').next().unwrap().to_string();
        let header = format!("Bearer {token}");
        let (status, _) =
            seam.get_user_from(Some("203.0.113.34"), &[("authorization", header)]).await;
        assert_eq!(status.as_deref(), Some("16"));
        let (event, step, _, subject) =
            the_record_from("203.0.113.34", &[MARKER, &token, &signature, "u-p3c-expired"]);
        assert_eq!(
            (event.as_str(), step.as_str(), subject),
            ("auth_failure", "authenticate", None)
        );
    }

    /// A token whose session was ended is recorded once ended, naming the principal it
    /// names, and the same token, admitted from the same client before, wrote no record.
    #[tokio::test]
    async fn a_token_whose_session_was_ended_is_recorded() {
        let seam = Seam::start().await;
        let token = seam.token("u-p3c-ended", "ta");
        let signature = token.rsplit('.').next().unwrap().to_string();
        let header = format!("Bearer {token}");
        let (status, served) = seam
            .get_user_from(Some("203.0.113.35"), &[("authorization", header.clone())])
            .await;
        assert_eq!((status.as_deref(), served), (Some("0"), true), "served before it ended");
        assert!(records_from("203.0.113.35").is_empty(), "an admitted call writes no record");
        seam.sessions.revoke_all_for_user("u-p3c-ended").await.unwrap();
        let (status, _) =
            seam.get_user_from(Some("203.0.113.35"), &[("authorization", header)]).await;
        assert_eq!(status.as_deref(), Some("16"));
        let (event, step, _, subject) = the_record_from("203.0.113.35", &[&token, &signature]);
        // The token is valid, so the record names the principal it names, and its tenant.
        assert_eq!(
            (event.as_str(), step.as_str(), subject.as_deref()),
            ("auth_failure", "authenticate", Some("u-p3c-ended"))
        );
        let context = records_from("203.0.113.35")[0].context.clone().unwrap_or_default();
        assert!(context.contains(r#"tenant="ta""#), "the record names its tenant: {context}");
    }

    /// Behind a proxy the limiter trusts, the record names the forwarded client the
    /// limiter keys the call by, and not the proxy.
    #[tokio::test]
    async fn behind_a_trusted_proxy_the_record_names_the_forwarded_client() {
        let seam = Seam::start_limited(Some(super::one_request_limiter(true))).await;
        let forwarded = [("x-forwarded-for", "192.0.2.36".to_string())];
        let (status, _) = seam.get_user_from(Some("203.0.113.36"), &forwarded).await;
        assert_eq!(status.as_deref(), Some("16"));
        the_record_from("192.0.2.36", &[]);
        assert!(records_from("203.0.113.36").is_empty(), "the proxy is not the client");
    }

    /// The control: from a peer the limiter does not trust, the record names the peer,
    /// whatever `X-Forwarded-For` claims.
    #[tokio::test]
    async fn from_an_untrusted_peer_the_record_names_the_peer() {
        let seam = Seam::start_limited(Some(super::one_request_limiter(false))).await;
        let forwarded = [("x-forwarded-for", "192.0.2.37".to_string())];
        let (status, _) = seam.get_user_from(Some("203.0.113.37"), &forwarded).await;
        assert_eq!(status.as_deref(), Some("16"));
        the_record_from("203.0.113.37", &[]);
        assert!(records_from("192.0.2.37").is_empty(), "a claimed address is not the client");
    }
}

/// gRPC calls are charged to the cost budgets: `per_request_max` for every call, and the
/// per-minute window of the authenticated principal's tenant when the embedder lends the
/// tenant registry. A tenant named in request metadata is never the one charged. A tenant
/// is an authenticated principal's claim, which a build without `auth` has none of.
#[cfg(feature = "auth")]
mod cost_budgets {
    use fraiseql_core::{
        schema::CostBudgetConfig,
        security::{OidcConfig, OidcValidator},
    };
    use fraiseql_server::tenancy::{TenantExecutorRegistry, registry::TenantQuota};
    use fraiseql_test_support::issuer::TestIssuer;

    use super::*;

    /// A per-minute window larger than any call here costs, so a charge shows as a
    /// smaller remainder rather than a refusal.
    const WINDOW: usize = 400;

    /// `createUser`'s SQL function: its presence in the call log is a write.
    const WRITE: &str = "fn_create_user";

    struct Budgeted {
        svc:      DynamicGrpcService,
        issuer:   TestIssuer,
        registry: Arc<TenantExecutorRegistry>,
        adapter:  Arc<FailingAdapter>,
    }

    /// The gRPC test schema, with `[security.cost_budget] per_request_max` set to
    /// `per_request_max`.
    fn schema(dir: &std::path::Path, per_request_max: Option<u64>) -> CompiledSchema {
        let mut schema = build_grpc_schema(&write_descriptor(dir));
        let mut security = schema.security.clone().unwrap_or_default();
        security.cost_budget = Some(CostBudgetConfig {
            per_request_max,
            per_tenant_per_minute_default: None,
        });
        schema.security = Some(security);
        schema
    }

    impl Budgeted {
        /// A service over three users that charges the registry's tenants `ta` and `tb`,
        /// each with a window of [`WINDOW`]. A token is optional: a call without one is
        /// anonymous.
        async fn start(per_request_max: Option<u64>) -> Self {
            Self::serving(per_request_max, vec![alice_row(), bob_row(), alice_row()]).await
        }

        /// As [`start`](Self::start), reading `rows`.
        async fn serving(per_request_max: Option<u64>, rows: Vec<Vec<ColumnValue>>) -> Self {
            Self::streaming(per_request_max, rows, None).await
        }

        /// As [`serving`](Self::serving), a server stream delivered in batches of
        /// `stream_batch_size` rows when one is given.
        async fn streaming(
            per_request_max: Option<u64>,
            rows: Vec<Vec<ColumnValue>>,
            stream_batch_size: Option<u32>,
        ) -> Self {
            let issuer = TestIssuer::start().await;
            let validator = OidcValidator::new(OidcConfig {
                issuer: Some(issuer.issuer().to_string()),
                audience: Some(issuer.audience().to_string()),
                required: false,
                allowed_algorithms: vec!["ES256".to_string()],
                ..OidcConfig::default()
            })
            .await
            .expect("the test issuer is discoverable");
            let tmp = tempfile::tempdir().unwrap();
            let mut schema = schema(tmp.path(), per_request_max);
            if let Some(batch) = stream_batch_size {
                schema.grpc_config.as_mut().unwrap().stream_batch_size = batch;
            }
            let schema = Arc::new(schema);
            let adapter = Arc::new(
                FailingAdapter::new()
                    .with_row_response("vr_tb_users", rows)
                    .with_function_response(WRITE, vec![created_row()]),
            );
            // The executor the server builds: its runtime config derived from the schema,
            // so `per_request_max` is the ceiling in force.
            let config = fraiseql_core::runtime::RuntimeConfig::from_compiled_schema(&schema)
                .expect("the schema's runtime config");
            let executor =
                Arc::new(Executor::with_config((*schema).clone(), Arc::clone(&adapter), config));
            let registry = Arc::new(TenantExecutorRegistry::new(Arc::new(
                arc_swap::ArcSwap::from(Arc::clone(&executor)),
            )));
            for tenant in ["ta", "tb"] {
                registry.upsert_with_quota(
                    tenant,
                    Arc::clone(&executor),
                    TenantQuota {
                        cost_budget_per_minute: Some(WINDOW),
                        ..TenantQuota::default()
                    },
                );
            }
            let svc = builder(
                Arc::clone(&executor),
                fraiseql_server::identity::RequestIdentity::default(),
                Arc::new(fraiseql_server::config::ErrorSanitizer::disabled()),
            )
            .oidc_validator(Arc::new(validator))
            .cost_budgets(Arc::clone(&registry))
            .build()
            .unwrap()
            .unwrap()
            .service;
            Self {
                svc,
                issuer,
                registry,
                adapter,
            }
        }

        /// A bearer token for `sub` in `tenant`.
        fn bearer(&self, sub: &str, tenant: &str) -> (&'static str, String) {
            let token =
                self.issuer.mint(&self.issuer.claims().set("sub", sub).set("tenant_id", tenant));
            ("authorization", format!("Bearer {token}"))
        }

        /// Spend all of `tenant`'s window.
        fn spend(&self, tenant: &str) {
            self.registry.charge_cost_window(tenant, None, WINDOW).unwrap();
        }

        /// What `tenant`'s window has been charged: [`WINDOW`] less the largest charge it
        /// still accepts. Fills the window, so it is read once, last.
        fn charged(&self, tenant: &str) -> usize {
            (0..=WINDOW)
                .rev()
                .find(|&left| self.registry.charge_cost_window(tenant, None, left).is_ok())
                .map(|left| WINDOW - left)
                .unwrap()
        }

        /// Whether `createUser` reached the database.
        fn wrote(&self) -> bool {
            self.adapter.recorded_queries().iter().any(|q| q == WRITE)
        }

        /// Whether a read reached the database.
        fn read(&self) -> bool {
            self.adapter.recorded_queries().iter().any(|q| q == "vr_tb_users")
        }

        /// The `grpc-status`, `retry-after-ms` and body text of a call to `method`, from
        /// its headers on a trailers-only answer and from its trailers on a stream.
        async fn call(
            &self,
            method: &str,
            message: &[u8],
            metadata: &[(&str, String)],
        ) -> (String, Option<String>, String) {
            let mut request = grpc_request(method, message);
            for (name, value) in metadata {
                request.headers_mut().insert(
                    http::HeaderName::from_bytes(name.as_bytes()).unwrap(),
                    http::HeaderValue::from_str(value).unwrap(),
                );
            }
            let response = self.svc.clone().oneshot(request).await.expect("service call");
            let headers = response.headers().clone();
            let collected = response.into_body().collect().await.unwrap();
            let trailers = collected.trailers().cloned().unwrap_or_default();
            let text = |name: &str| {
                headers
                    .get(name)
                    .or_else(|| trailers.get(name))
                    .map(|v| v.to_str().unwrap().to_string())
            };
            let body = String::from_utf8_lossy(&collected.to_bytes()).into_owned();
            (text("grpc-status").unwrap(), text("retry-after-ms"), body)
        }

        async fn get_user(&self, metadata: &[(&str, String)]) -> (String, Option<String>, String) {
            let message = prost_reflect::DynamicMessage::new(
                descriptor_pool().get_message_by_name("fraiseql.v1.GetUserRequest").unwrap(),
            );
            self.call("GetUser", &message.encode_to_vec(), metadata).await
        }

        async fn list_users(
            &self,
            metadata: &[(&str, String)],
        ) -> (String, Option<String>, String) {
            self.call("ListUsers", &list_users_request(Some(3)).encode_to_vec(), metadata)
                .await
        }

        async fn create_user(
            &self,
            metadata: &[(&str, String)],
        ) -> (String, Option<String>, String) {
            let desc =
                descriptor_pool().get_message_by_name("fraiseql.v1.CreateUserRequest").unwrap();
            let mut message = prost_reflect::DynamicMessage::new(desc.clone());
            message.set_field(
                &desc.get_field_by_name("name").unwrap(),
                prost_reflect::Value::String("Carol".to_string()),
            );
            self.call("CreateUser", &message.encode_to_vec(), metadata).await
        }
    }

    fn descriptor_pool() -> prost_reflect::DescriptorPool {
        prost_reflect::DescriptorPool::decode(build_descriptor_set().encode_to_vec().as_slice())
            .unwrap()
    }

    /// `fn_create_user`'s answer: a created user, in the canonical mutation response.
    fn created_row() -> std::collections::HashMap<String, serde_json::Value> {
        std::collections::HashMap::from([
            ("succeeded".to_string(), serde_json::json!(true)),
            ("state_changed".to_string(), serde_json::json!(true)),
            (
                "entity_id".to_string(),
                serde_json::json!("3f2504e0-4f89-11d3-9a0c-0305e82c3301"),
            ),
        ])
    }

    /// R1: a mutation over `per_request_max`, from a caller with no tenant, is refused
    /// before it runs: `RESOURCE_EXHAUSTED`, naming no wait, and nothing written.
    #[tokio::test]
    async fn a_mutation_over_the_request_ceiling_is_refused_before_it_writes() {
        let rig = Budgeted::start(Some(1)).await;
        let (status, wait, _) = rig.create_user(&[]).await;
        assert_eq!((status.as_str(), wait), ("8", None));
        assert!(!rig.wrote(), "a refused mutation writes nothing");
    }

    /// R1's control: the same mutation under a ceiling it fits is written.
    #[tokio::test]
    async fn a_mutation_under_the_request_ceiling_is_written() {
        let rig = Budgeted::start(Some(1_000)).await;
        let (status, ..) = rig.create_user(&[]).await;
        assert_eq!(status, "0");
        assert!(rig.wrote());
    }

    /// R2: a tenant's mutation against its spent window is refused with the window's wait,
    /// and nothing is written. The same call is written while the window has room, and
    /// charged to it.
    #[tokio::test]
    async fn a_tenant_mutation_against_a_spent_window_is_refused_before_it_writes() {
        let rig = Budgeted::start(None).await;
        let (status, ..) = rig.create_user(&[rig.bearer("u1", "ta")]).await;
        assert_eq!(status, "0", "served while the window has room");
        assert!(rig.wrote());
        assert!(rig.charged("ta") > 0, "and charged to the tenant");

        let rig = Budgeted::start(None).await;
        rig.spend("ta");
        let (status, wait, _) = rig.create_user(&[rig.bearer("u1", "ta")]).await;
        assert_eq!(status, "8");
        let wait: u64 = wait.expect("the window's wait").parse().unwrap();
        assert!((1..=60_000).contains(&wait), "a wait within the minute window: {wait}");
        assert!(!rig.wrote(), "a refused mutation writes nothing");
    }

    /// R3: a unary read is charged to the caller's tenant, as its GraphQL twin would be.
    #[tokio::test]
    async fn a_unary_read_is_charged_to_the_tenant() {
        let rig = Budgeted::start(None).await;
        let (status, ..) = rig.get_user(&[rig.bearer("u1", "ta")]).await;
        assert_eq!(status, "0");
        assert!(rig.charged("ta") > 0);
    }

    /// R4: a stream of one batch is charged once, before its first message: what it is
    /// charged does not grow with the rows of that batch, and a second stream is charged as
    /// much again.
    #[tokio::test]
    async fn a_stream_is_charged_once_whatever_it_delivers() {
        let rig = Budgeted::start(None).await;
        let (status, _, body) = rig.list_users(&[rig.bearer("u1", "ta")]).await;
        assert_eq!(status, "0");
        assert!(body.contains("Bob"), "the stream delivered its rows");
        let three_rows = rig.charged("ta");
        assert!(three_rows > 0, "a stream is charged");

        let rig = Budgeted::serving(None, vec![alice_row()]).await;
        let (status, ..) = rig.list_users(&[rig.bearer("u1", "tb")]).await;
        assert_eq!(status, "0");
        let (status, ..) = rig.list_users(&[rig.bearer("u1", "tb")]).await;
        assert_eq!(status, "0");
        assert_eq!(rig.charged("tb"), 2 * three_rows, "each stream charged once, the same");
    }

    /// Five rows of a stream with a page of ten, in batches of two: the first batch is the
    /// read admission charged, and each later one is charged as a page of two rows,
    /// `1 + 4 columns x 2`, the last partial one in full.
    const ONE_BATCH: usize = 1 + 4 * 2;

    async fn list_ten(rig: &Budgeted, tenant: &str) -> (String, Option<String>, String) {
        rig.call(
            "ListUsers",
            &list_users_request(Some(10)).encode_to_vec(),
            &[rig.bearer("u1", tenant)],
        )
        .await
    }

    /// What a stream of `rows` in one batch is charged: admission alone.
    async fn admitted(rows: usize) -> usize {
        let rig = Budgeted::streaming(None, vec![alice_row(); rows], None).await;
        let (status, ..) = list_ten(&rig, "ta").await;
        assert_eq!(status, "0");
        rig.charged("ta")
    }

    /// R5: each batch after the first is charged to the tenant's window before it is sent.
    #[tokio::test]
    async fn a_server_stream_is_charged_each_batch_after_the_first() {
        let admitted = admitted(5).await;
        let rig = Budgeted::streaming(None, vec![alice_row(); 5], Some(2)).await;

        let (status, _, body) = list_ten(&rig, "ta").await;

        assert_eq!(status, "0");
        assert_eq!(body.matches("Alice").count(), 5, "every row delivered");
        assert_eq!(rig.charged("ta"), admitted + 2 * ONE_BATCH);
    }

    /// R6: a batch the spent window refuses ends the stream after the rows before it,
    /// `RESOURCE_EXHAUSTED` with the window's wait.
    #[tokio::test]
    async fn a_batch_the_window_refuses_ends_a_server_stream_with_its_wait() {
        let admitted = admitted(7).await;
        let rig = Budgeted::streaming(None, vec![alice_row(); 7], Some(2)).await;
        rig.registry
            .charge_cost_window("ta", None, WINDOW - admitted - ONE_BATCH)
            .unwrap();

        let (status, wait, body) = list_ten(&rig, "ta").await;

        assert_eq!(status, "8");
        let wait: u64 = wait.expect("the window's wait").parse().unwrap();
        assert!((1..=60_000).contains(&wait), "a wait within the minute window: {wait}");
        assert_eq!(body.matches("Alice").count(), 4, "two batches delivered, then the cut");
    }

    /// R7: `per_request_max` bounds the stream whole: the batch that takes the call over it
    /// ends the stream, `RESOURCE_EXHAUSTED` naming no wait.
    #[tokio::test]
    async fn the_request_ceiling_bounds_a_server_stream_whole() {
        let admitted = admitted(7).await;
        let ceiling = u64::try_from(admitted + ONE_BATCH).unwrap();
        let rig = Budgeted::streaming(Some(ceiling), vec![alice_row(); 7], Some(2)).await;

        let (status, wait, body) = list_ten(&rig, "ta").await;

        assert_eq!((status.as_str(), wait), ("8", None));
        assert_eq!(body.matches("Alice").count(), 4);
    }

    /// R5: a stream against a spent window is refused before its first message, as
    /// `RESOURCE_EXHAUSTED` naming the window's wait, and no statement runs.
    #[tokio::test]
    async fn a_stream_against_a_spent_window_is_refused_with_its_wait() {
        let rig = Budgeted::start(None).await;
        rig.spend("ta");
        let (status, wait, body) = rig.list_users(&[rig.bearer("u1", "ta")]).await;
        assert_eq!(status, "8");
        let wait: u64 = wait.expect("the window's wait").parse().unwrap();
        assert!((1..=60_000).contains(&wait), "a wait within the minute window: {wait}");
        assert!(!body.contains("Alice"), "no row is delivered");
        assert!(!rig.read(), "no statement runs");
    }

    /// R8: a tenant named in request metadata is not the caller's: an anonymous call naming
    /// a spent tenant is served, under `per_request_max` alone, and charges no tenant.
    #[tokio::test]
    async fn a_tenant_named_in_metadata_is_not_charged() {
        let rig = Budgeted::start(Some(1_000)).await;
        rig.spend("ta");
        let named = [("x-tenant-id", "ta".to_string())];
        let (status, _, body) = rig.get_user(&named).await;
        assert_eq!(status, "0", "served: the metadata names no tenant the caller proved");
        assert!(body.contains("Alice"));
        let (status, ..) = rig.create_user(&named).await;
        assert_eq!(status, "0");
        assert_eq!(rig.charged("tb"), 0, "and no other tenant is charged in its place");
    }

    /// R8, the ceiling: an anonymous call is still held to `per_request_max`.
    #[tokio::test]
    async fn an_anonymous_call_is_held_to_the_request_ceiling() {
        let rig = Budgeted::start(Some(1)).await;
        let (status, ..) = rig.get_user(&[("x-tenant-id", "ta".to_string())]).await;
        assert_eq!(status, "8");
        assert!(!rig.read());
    }

    /// R9: one tenant's spent window refuses that tenant alone.
    #[tokio::test]
    async fn a_spent_window_refuses_its_own_tenant_alone() {
        let rig = Budgeted::start(None).await;
        rig.spend("ta");
        let (status, ..) = rig.get_user(&[rig.bearer("u1", "ta")]).await;
        assert_eq!(status, "8");
        let (status, _, body) = rig.get_user(&[rig.bearer("u2", "tb")]).await;
        assert_eq!(status, "0");
        assert!(body.contains("Alice"));
        assert!(rig.charged("tb") > 0, "charged to its own window");
    }

    /// R10: a schema with a per-tenant window is refused a service that could not charge
    /// it, naming the setting and the builder call that lends the registry.
    #[tokio::test]
    async fn a_tenant_window_without_the_registry_refuses_the_service() {
        let tmp = tempfile::tempdir().unwrap();
        let mut schema = schema(tmp.path(), None);
        let mut security = schema.security.clone().unwrap_or_default();
        security.cost_budget = Some(CostBudgetConfig {
            per_request_max:               None,
            per_tenant_per_minute_default: Some(100),
        });
        schema.security = Some(security);
        let refusal = build_refusal(schema);
        assert!(refusal.contains("per_tenant_per_minute_default"), "{refusal}");
        assert!(refusal.contains("GrpcServiceBuilder::cost_budgets"), "{refusal}");
    }

    /// R10's control: `per_request_max` alone needs no registry; the executor charges it.
    #[tokio::test]
    async fn a_request_ceiling_alone_needs_no_registry() {
        let tmp = tempfile::tempdir().unwrap();
        let schema = Arc::new(schema(tmp.path(), Some(1)));
        let adapter = Arc::new(FailingAdapter::new());
        let built = builder(
            Arc::new(Executor::new((*schema).clone(), adapter)),
            fraiseql_server::identity::RequestIdentity::default(),
            Arc::new(fraiseql_server::config::ErrorSanitizer::disabled()),
        )
        .build();
        assert!(matches!(built, Ok(Some(_))), "{:?}", built.err());
    }
}

/// A query or mutation only the server's functions call is no gRPC method: a service over
/// a schema with them answers as one over the same schema without them, built the way an
/// embedder that runs functions builds it, from the whole schema.
mod function_only_operations {
    use super::*;

    /// The suite's schema, its `user` query and `createUser` mutation for functions only
    /// (`with`), or deleted (`!with`). `users` stays public.
    fn schema(descriptor_path: &str, with: bool) -> CompiledSchema {
        let mut schema = build_grpc_schema(descriptor_path);
        if with {
            schema.queries.iter_mut().find(|q| q.name == "user").unwrap().expose =
                fraiseql_core::schema::OperationAudience::Functions;
            schema.mutations.iter_mut().find(|m| m.name == "createUser").unwrap().expose =
                fraiseql_core::schema::OperationAudience::Functions;
        } else {
            schema.queries.retain(|q| q.name != "user");
            schema.mutations.retain(|m| m.name != "createUser");
        }
        schema.build_indexes();
        schema
    }

    /// Each call's HTTP status, `grpc-status`, `grpc-message` and body.
    async fn answers(with: bool) -> Vec<(&'static str, String)> {
        let tmp = tempfile::tempdir().unwrap();
        let schema = Arc::new(schema(&write_descriptor(tmp.path()), with));
        let mut function_row = std::collections::HashMap::new();
        function_row.insert("succeeded".to_string(), serde_json::json!(true));
        function_row.insert("state_changed".to_string(), serde_json::json!(true));
        let adapter = Arc::new(
            FailingAdapter::new()
                .with_row_response("vr_tb_users", vec![alice_row(), bob_row()])
                .with_function_response("fn_create_user", vec![function_row]),
        );
        let service =
            service_for_test(Arc::new(Executor::new((*schema).clone(), adapter)), None, None)
                .unwrap()
                .unwrap()
                .service;
        let pool = prost_reflect::DescriptorPool::decode(
            build_descriptor_set().encode_to_vec().as_slice(),
        )
        .unwrap();
        let mut answers = Vec::new();
        for (method, request) in [
            ("GetUser", "GetUserRequest"),
            ("CreateUser", "CreateUserRequest"),
            ("ListUsers", "ListUsersRequest"),
        ] {
            let message = prost_reflect::DynamicMessage::new(
                pool.get_message_by_name(&format!("{PACKAGE}.{request}")).unwrap(),
            );
            let response = service
                .clone()
                .oneshot(grpc_request(method, &message.encode_to_vec()))
                .await
                .unwrap();
            let (status, headers) = (response.status(), response.headers().clone());
            let collected = response.into_body().collect().await.unwrap();
            let trailers = collected.trailers().cloned().unwrap_or_default();
            let read = |map: &http::HeaderMap, name: &str| {
                map.get(name).map(|v| v.to_str().unwrap().to_string())
            };
            let (grpc_status, grpc_message) =
                (read(&headers, "grpc-status"), read(&headers, "grpc-message"));
            let (trailer_status, trailer_message) =
                (read(&trailers, "grpc-status"), read(&trailers, "grpc-message"));
            answers.push((
                method,
                format!(
                    "{status} {grpc_status:?} {grpc_message:?} {trailer_status:?} \
                     {trailer_message:?} {:?}",
                    collected.to_bytes()
                ),
            ));
        }
        answers
    }

    #[tokio::test]
    async fn a_function_only_operation_is_no_method() {
        let (s, s_prime) = (answers(true).await, answers(false).await);
        let unlike: Vec<String> = s
            .iter()
            .zip(&s_prime)
            .filter(|((_, answer), (_, want))| answer != want)
            .map(|((method, answer), (_, want))| format!("{method}: S {answer}\n    S′ {want}"))
            .collect();
        assert!(unlike.is_empty(), "S answered unlike S′:\n{}", unlike.join("\n"));
        let listed = &s.iter().find(|(method, _)| *method == "ListUsers").unwrap().1;
        assert!(listed.contains("Alice"), "a public method is served: {listed}");
    }
}

/// The service serves the one executor it is built with to every caller and dispatches no
/// tenants, so it is not built for a deployment that runs the tenancy runtime: one an
/// embedder names, or one whose registry, installed in a server's state, is lent to it.
mod tenancy_runtime {
    use fraiseql_server::{
        routes::graphql::AppState,
        tenancy::{TenantExecutorRegistry, registry::TenantQuota},
    };

    use super::*;

    /// An executor over the suite's schema, its descriptor written to `dir`, reading
    /// `adapter`.
    fn executor(dir: &std::path::Path, adapter: &Arc<FailingAdapter>) -> Arc<Executor> {
        let schema = build_grpc_schema(&write_descriptor(dir));
        Arc::new(Executor::new(schema, Arc::clone(adapter)))
    }

    /// A registry whose default executor and tenant `ta`'s are both `executor`: the shape
    /// an embedder builds to charge the cost budgets of a service over one executor.
    fn registry_over(executor: &Arc<Executor>) -> Arc<TenantExecutorRegistry> {
        let registry =
            TenantExecutorRegistry::new(Arc::new(arc_swap::ArcSwap::from(Arc::clone(executor))));
        registry.upsert_with_quota("ta", Arc::clone(executor), TenantQuota::default());
        Arc::new(registry)
    }

    /// A server's state that dispatches tenants through `registry`.
    fn installed(registry: &Arc<TenantExecutorRegistry>) -> AppState {
        AppState::new(Arc::clone(&registry.default_executor()))
            .with_tenant_registry(Arc::clone(registry))
    }

    /// The builder over `executor`, for a deployment of `tenancy`.
    fn builder_for(
        executor: Arc<Executor>,
        tenancy: grpc::GrpcTenancy,
    ) -> grpc::GrpcServiceBuilder {
        #[cfg(feature = "auth")]
        std::sync::LazyLock::force(&LEDGER);
        grpc::GrpcServiceBuilder::new(
            executor,
            #[cfg(feature = "auth")]
            fraiseql_server::identity::RequestIdentity::default(),
            Arc::new(fraiseql_server::config::ErrorSanitizer::disabled()),
            tenancy,
        )
    }

    /// The text of the error `built` must be.
    fn refusal(
        built: Result<Option<grpc::GrpcServices>, fraiseql_core::error::FraiseQLError>,
    ) -> String {
        match built {
            Err(error) => error.to_string(),
            Ok(_) => panic!("the service must be refused"),
        }
    }

    /// An empty `GetUser` call, anonymous: its `grpc-status`.
    async fn get_user(svc: &DynamicGrpcService) -> Option<String> {
        let fds = build_descriptor_set();
        let pool = prost_reflect::DescriptorPool::decode(fds.encode_to_vec().as_slice()).unwrap();
        let request = prost_reflect::DynamicMessage::new(
            pool.get_message_by_name("fraiseql.v1.GetUserRequest").unwrap(),
        );
        send_grpc(svc, "GetUser", &request.encode_to_vec()).await.1
    }

    /// An embedder that names the tenancy runtime is refused the service.
    #[test]
    fn a_service_for_the_tenancy_runtime_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let adapter = Arc::new(FailingAdapter::new());

        let refused = refusal(
            builder_for(executor(tmp.path(), &adapter), grpc::GrpcTenancy::Runtime).build(),
        );

        assert!(refused.contains("[tenancy.runtime]"), "{refused}");
    }

    /// Lent the registry a server's state dispatches tenants through, a service over that
    /// runtime's own default executor is refused, though the embedder named one tenant.
    #[test]
    fn the_runtimes_default_executor_is_refused_though_single_is_named() {
        let tmp = tempfile::tempdir().unwrap();
        let adapter = Arc::new(FailingAdapter::new());
        let registry = registry_over(&executor(tmp.path(), &adapter));
        let _state = installed(&registry);

        let refused = refusal(
            builder_for(Arc::clone(&registry.default_executor()), grpc::GrpcTenancy::Single)
                .cost_budgets(Arc::clone(&registry))
                .build(),
        );

        assert!(refused.contains("[tenancy.runtime]"), "{refused}");
    }

    /// As above, over a tenant's executor: it too would answer every caller.
    #[test]
    fn a_tenants_executor_of_the_runtime_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let adapter = Arc::new(FailingAdapter::new());
        let registry = registry_over(&executor(tmp.path(), &adapter));
        let tenant = executor(tmp.path(), &adapter);
        registry.upsert_with_quota("tb", Arc::clone(&tenant), TenantQuota::default());
        let _state = installed(&registry);

        let refused = refusal(
            builder_for(tenant, grpc::GrpcTenancy::Single)
                .cost_budgets(Arc::clone(&registry))
                .build(),
        );

        assert!(refused.contains("[tenancy.runtime]"), "{refused}");
    }

    /// A service built before its registry was installed in a server's state refuses each
    /// call from then on, before anything is read.
    #[tokio::test]
    async fn a_registry_installed_after_the_build_refuses_each_call_before_any_read() {
        let tmp = tempfile::tempdir().unwrap();
        let adapter =
            Arc::new(FailingAdapter::new().with_row_response("vr_tb_users", vec![alice_row()]));
        let executor = executor(tmp.path(), &adapter);
        let registry = registry_over(&executor);
        let svc = builder_for(Arc::clone(&executor), grpc::GrpcTenancy::Single)
            .cost_budgets(Arc::clone(&registry))
            .build()
            .unwrap()
            .unwrap()
            .service;
        assert_eq!(get_user(&svc).await.as_deref(), Some("0"), "served before");
        let read_before = adapter.query_count();
        assert!(read_before > 0, "the served call read its row");

        let _state = installed(&registry);

        assert_eq!(get_user(&svc).await.as_deref(), Some("9"), "FAILED_PRECONDITION");
        assert_eq!(adapter.query_count(), read_before, "the refused call read nothing");
    }

    /// The control: a registry built only to charge cost budgets, never installed, over the
    /// service's own executor, builds and serves.
    #[tokio::test]
    async fn a_registry_lent_only_for_cost_budgets_builds_and_serves() {
        let tmp = tempfile::tempdir().unwrap();
        let adapter =
            Arc::new(FailingAdapter::new().with_row_response("vr_tb_users", vec![alice_row()]));
        let executor = executor(tmp.path(), &adapter);
        let registry = registry_over(&executor);

        let svc = builder_for(Arc::clone(&executor), grpc::GrpcTenancy::Single)
            .cost_budgets(Arc::clone(&registry))
            .build()
            .unwrap()
            .unwrap()
            .service;

        assert_eq!(get_user(&svc).await.as_deref(), Some("0"));
        assert!(adapter.query_count() > 0);
    }
}
