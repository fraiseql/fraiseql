//! A gRPC call is charged to its tenant's cost window over a real database.
//!
//! The service is built in process over PostgreSQL, with the caller's tenant read from the
//! `tenant_id` claim of a token the test issuer signs, and the tenant registry lent to it.
//!
//! - A tenant's mutation against its spent window is refused before it runs: `RESOURCE_EXHAUSTED`,
//!   naming the window's wait in `retry-after-ms`, and the table holds the rows it held. The same
//!   call from a tenant with room is written.
//! - A server-streaming read is charged once, before its first message: a stream of several rows is
//!   served under a window of exactly one read's score, and the tenant's next call is refused with
//!   the window's wait.
//!
//! **Execution engine:** `PostgreSQL` · **Infrastructure:** `DATABASE_URL` ·
//! **Parallelism:** each test creates and drops a database of its own.
#![allow(clippy::unwrap_used, clippy::panic, clippy::print_stderr)] // Reason: test code — panics and skip diagnostics are acceptable

use std::sync::Arc;

use fraiseql_core::{
    db::postgres::PostgresAdapter,
    prelude::DatabaseAdapter as _,
    runtime::{Executor, RuntimeConfig},
    schema::{
        ArgumentDefinition, CompiledSchema, CostBudgetConfig, FieldDefinition, FieldType,
        GrpcConfig, MutationDefinition, MutationOperation, QueryDefinition, SecurityConfig,
        TypeDefinition,
    },
    security::{OidcConfig, OidcValidator},
};
use fraiseql_server::routes::{
    graphql::{TenantExecutorRegistry, tenant_registry::TenantQuota},
    grpc::{self, DynamicGrpcService},
};
use fraiseql_test_support::{
    boot_locks::{FreshDatabase, fresh_database},
    issuer::TestIssuer,
};
use http_body_util::BodyExt as _;
use prost::Message as _;
use prost_reflect::prost_types::{
    DescriptorProto, FieldDescriptorProto, FileDescriptorProto, FileDescriptorSet,
    MethodDescriptorProto, ServiceDescriptorProto, field_descriptor_proto,
};
use tower::ServiceExt as _;

const PACKAGE: &str = "fraiseql.v1";
const SERVICE: &str = "fraiseql.v1.FraiseqlService";

/// A window larger than any call here costs, for the tenants that are meant to be served.
const WINDOW: usize = 400;

/// `tb_note`, read through `v_note` (and its row view `vr_v_note`), written by
/// `fn_create_note`, which returns the canonical mutation response.
fn provision() -> Vec<String> {
    let mut statements = vec![
        "CREATE SCHEMA app".to_string(),
        "CREATE TYPE app.mutation_error_class AS ENUM ('validation','conflict','not_found',\
         'unauthorized','forbidden','internal','transaction_failed','timeout','rate_limited',\
         'service_unavailable')"
            .to_string(),
        "CREATE TYPE app.mutation_response AS (succeeded BOOLEAN, state_changed BOOLEAN, \
         error_class app.mutation_error_class, status_detail TEXT, http_status SMALLINT, \
         message TEXT, entity_id UUID, entity_type TEXT, entity JSONB, updated_fields TEXT[], \
         cascade JSONB, error_detail JSONB, metadata JSONB)"
            .to_string(),
        "CREATE TABLE tb_note (id int GENERATED ALWAYS AS IDENTITY PRIMARY KEY, body text)"
            .to_string(),
        "CREATE VIEW vr_v_note AS SELECT id, body FROM tb_note".to_string(),
        "CREATE VIEW v_note AS SELECT id, jsonb_build_object('id', id, 'body', body) AS data \
         FROM tb_note"
            .to_string(),
        "CREATE FUNCTION fn_create_note(p_body text) RETURNS app.mutation_response \
         LANGUAGE plpgsql AS $$ DECLARE v app.mutation_response; n int; BEGIN \
         INSERT INTO tb_note (body) VALUES (p_body) RETURNING id INTO n; \
         v.succeeded := true; v.state_changed := true; v.entity_type := 'Note'; \
         v.entity := jsonb_build_object('id', n, 'body', p_body); RETURN v; END; $$"
            .to_string(),
    ];
    statements.extend(fraiseql_test_support::changelog::entity_change_log_provision_statements());
    statements
}

fn field(name: &str, number: i32, ty: field_descriptor_proto::Type) -> FieldDescriptorProto {
    FieldDescriptorProto {
        name: Some(name.into()),
        number: Some(number),
        r#type: Some(ty.into()),
        label: Some(field_descriptor_proto::Label::Optional.into()),
        ..Default::default()
    }
}

/// `Note { id, body }`; `ListNoteStream` streams notes, `CreateNote` writes one.
fn descriptor_set() -> FileDescriptorSet {
    use field_descriptor_proto::Type;
    let message = |name: &str, field: Vec<FieldDescriptorProto>| DescriptorProto {
        name: Some(name.into()),
        field,
        ..Default::default()
    };
    let method = |name: &str, input: &str, output: &str, streaming: bool| MethodDescriptorProto {
        name: Some(name.into()),
        input_type: Some(format!(".{PACKAGE}.{input}")),
        output_type: Some(format!(".{PACKAGE}.{output}")),
        server_streaming: Some(streaming),
        ..Default::default()
    };
    FileDescriptorSet {
        file: vec![FileDescriptorProto {
            name: Some("service.proto".into()),
            package: Some(PACKAGE.into()),
            syntax: Some("proto3".into()),
            message_type: vec![
                message("Note", vec![field("id", 1, Type::Int64), field("body", 2, Type::String)]),
                message("ListRequest", vec![field("limit", 1, Type::Int32)]),
                message("CreateNoteRequest", vec![field("body", 1, Type::String)]),
                message(
                    "MutationResponse",
                    vec![
                        field("success", 1, Type::Bool),
                        field("id", 2, Type::String),
                        field("error", 3, Type::String),
                    ],
                ),
            ],
            service: vec![ServiceDescriptorProto {
                name: Some("FraiseqlService".into()),
                method: vec![
                    method("ListNoteStream", "ListRequest", "Note", true),
                    method("CreateNote", "CreateNoteRequest", "MutationResponse", false),
                ],
                ..Default::default()
            }],
            ..Default::default()
        }],
    }
}

/// `note_stream` (a list over `v_note`) and `createNote(body: String)`, under a per-tenant
/// window so the service must be lent the registry that charges it.
fn schema(descriptor_path: &str) -> CompiledSchema {
    let mut schema = CompiledSchema::new();
    let mut note = TypeDefinition::new("Note", "v_note");
    note.fields = vec![
        FieldDefinition::new("id", FieldType::Int),
        FieldDefinition::nullable("body", FieldType::String),
    ];
    schema.types.push(note);
    schema.queries.push(
        QueryDefinition::new("note_stream", "Note")
            .returning_list()
            .with_sql_source("v_note"),
    );
    let mut create = MutationDefinition::new("createNote", "Note");
    create.sql_source = Some("fn_create_note".to_string());
    create.operation = MutationOperation::Insert {
        table: "tb_note".to_string(),
    };
    create.arguments = vec![ArgumentDefinition::optional("body", FieldType::String)];
    schema.mutations.push(create);
    schema.security = Some(SecurityConfig {
        cost_budget: Some(CostBudgetConfig {
            per_request_max:               None,
            per_tenant_per_minute_default: Some(WINDOW as u64),
        }),
        ..SecurityConfig::default()
    });
    schema.grpc_config = Some(GrpcConfig {
        enabled: true,
        descriptor_path: descriptor_path.to_string(),
        ..GrpcConfig::default()
    });
    schema.build_indexes();
    schema
}

/// The service over a database of its own, the issuer whose tokens it trusts, and the
/// registry it charges.
struct Rig {
    svc:      DynamicGrpcService,
    issuer:   TestIssuer,
    registry: Arc<TenantExecutorRegistry>,
    executor: Arc<Executor>,
    adapter:  Arc<PostgresAdapter>,
    db:       FreshDatabase,
    _dir:     tempfile::TempDir,
}

/// What a call answered: its `grpc-status` and `grpc-message`, its `retry-after-ms`, and
/// its messages.
struct Answer {
    status:   String,
    message:  String,
    wait:     Option<u64>,
    messages: Vec<Vec<u8>>,
}

impl Rig {
    /// `None` when no PostgreSQL is available, so the test skips.
    async fn start(tag: &str) -> Option<Self> {
        let db = fresh_database(tag).await?;
        let adapter = Arc::new(PostgresAdapter::new(&db.url()).await.unwrap());
        for statement in provision() {
            adapter
                .execute_raw_query(&statement)
                .await
                .unwrap_or_else(|e| panic!("{statement}: {e}"));
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("descriptor.binpb");
        std::fs::write(&path, descriptor_set().encode_to_vec()).unwrap();
        let schema = Arc::new(schema(path.to_str().unwrap()));
        let config = RuntimeConfig::from_compiled_schema(&schema).unwrap();
        let executor =
            Arc::new(Executor::with_config((*schema).clone(), Arc::clone(&adapter), config));
        let registry = Arc::new(TenantExecutorRegistry::new(Arc::new(arc_swap::ArcSwap::from(
            Arc::clone(&executor),
        ))));
        let issuer = TestIssuer::start().await;
        let validator = OidcValidator::new(OidcConfig {
            issuer: Some(issuer.issuer().to_string()),
            audience: Some(issuer.audience().to_string()),
            required: true,
            allowed_algorithms: vec!["ES256".to_string()],
            ..OidcConfig::default()
        })
        .await
        .unwrap();
        let svc = grpc::GrpcServiceBuilder::new(
            Arc::clone(&schema),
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
        Some(Self {
            svc,
            issuer,
            registry,
            executor,
            adapter,
            db,
            _dir: dir,
        })
    }

    /// Give `tenant` a window of `window`.
    fn window(&self, tenant: &str, window: usize) {
        self.registry.upsert_with_quota(
            tenant,
            Arc::clone(&self.executor),
            TenantQuota {
                cost_budget_per_minute: Some(window),
                ..TenantQuota::default()
            },
        );
    }

    /// What `tenant`'s window of `window` has been charged: `window` less the largest
    /// charge it still accepts. Fills the window, so it is read once, last.
    fn charged(&self, tenant: &str, window: usize) -> usize {
        (0..=window)
            .rev()
            .find(|&left| self.registry.charge_cost_window(tenant, None, left).is_ok())
            .map(|left| window - left)
            .unwrap()
    }

    async fn notes(&self) -> i64 {
        let rows = self
            .adapter
            .execute_raw_query("SELECT count(*) AS n FROM tb_note")
            .await
            .unwrap();
        rows[0]["n"].as_i64().unwrap()
    }

    async fn insert(&self, bodies: &[&str]) {
        for body in bodies {
            self.adapter
                .execute_raw_query(&format!("INSERT INTO tb_note (body) VALUES ('{body}')"))
                .await
                .unwrap();
        }
    }

    /// Call `method` with `message`, as `sub` in `tenant`.
    async fn call(&self, method: &str, message: Vec<u8>, tenant: &str) -> Answer {
        let token = self
            .issuer
            .mint(&self.issuer.claims().set("sub", "u1").set("tenant_id", tenant));
        let mut framed = vec![0];
        framed.extend(u32::try_from(message.len()).unwrap().to_be_bytes());
        framed.extend(message);
        let request = http::Request::builder()
            .method("POST")
            .uri(format!("/{SERVICE}/{method}"))
            .header("content-type", "application/grpc")
            .header("te", "trailers")
            .header("authorization", format!("Bearer {token}"))
            .body(tonic::body::Body::new(axum::body::Body::from(framed)))
            .unwrap();
        let response = self.svc.clone().oneshot(request).await.unwrap();
        let headers = response.headers().clone();
        let collected = response.into_body().collect().await.unwrap();
        let trailers = collected.trailers().cloned().unwrap_or_default();
        let text = |name: &str| {
            headers
                .get(name)
                .or_else(|| trailers.get(name))
                .map(|v| v.to_str().unwrap().to_string())
        };
        let body = collected.to_bytes().to_vec();
        let mut messages = Vec::new();
        let mut at = 0;
        while at + 5 <= body.len() {
            let len = u32::from_be_bytes([body[at + 1], body[at + 2], body[at + 3], body[at + 4]])
                as usize;
            messages.push(body[at + 5..at + 5 + len].to_vec());
            at += 5 + len;
        }
        Answer {
            status: text("grpc-status").unwrap_or_default(),
            message: text("grpc-message").unwrap_or_default(),
            wait: text("retry-after-ms").map(|w| w.parse().unwrap()),
            messages,
        }
    }

    async fn stream_notes(&self, tenant: &str) -> Answer {
        self.call("ListNoteStream", Vec::new(), tenant).await
    }

    async fn create_note(&self, tenant: &str) -> Answer {
        let pool =
            prost_reflect::DescriptorPool::decode(descriptor_set().encode_to_vec().as_slice())
                .unwrap();
        let desc = pool.get_message_by_name(&format!("{PACKAGE}.CreateNoteRequest")).unwrap();
        let mut message = prost_reflect::DynamicMessage::new(desc.clone());
        message.set_field(
            &desc.get_field_by_name("body").unwrap(),
            prost_reflect::Value::String("written".to_string()),
        );
        self.call("CreateNote", message.encode_to_vec(), tenant).await
    }

    async fn finish(self) {
        drop(self.svc);
        drop(self.registry);
        drop(self.executor);
        drop(self.adapter);
        self.db.drop().await;
    }
}

/// A wait within the minute window.
fn within_the_window(wait: Option<u64>) -> u64 {
    let wait = wait.expect("the refusal names the window's wait");
    assert!((1..=60_000).contains(&wait), "a wait within the minute window: {wait}");
    wait
}

/// R2: a tenant's mutation against its spent window is refused before it runs, naming the
/// window's wait, and the table holds what it held. The same call from a tenant whose
/// window has room is written.
#[tokio::test]
async fn a_tenant_mutation_against_a_spent_window_writes_nothing() {
    let Some(rig) = Rig::start("grpc_cost_write").await else {
        eprintln!("skipping: no PostgreSQL");
        return;
    };
    rig.window("roomy", WINDOW);
    let served = rig.create_note("roomy").await;
    assert_eq!(served.status, "0", "written while the window has room");
    assert_eq!(rig.notes().await, 1, "the write reached the table");

    rig.window("spent", WINDOW);
    rig.registry.charge_cost_window("spent", None, WINDOW).unwrap();
    let refused = rig.create_note("spent").await;
    assert_eq!(refused.status, "8", "RESOURCE_EXHAUSTED");
    within_the_window(refused.wait);
    assert_eq!(rig.notes().await, 1, "a refused mutation writes nothing");
    rig.finish().await;
}

/// R4: a stream is charged once, before its first message. A stream of three rows is served
/// under a window of exactly one read's score, measured over one row; the tenant's next
/// call is refused with the window's wait, and delivers nothing.
#[tokio::test]
async fn a_stream_is_charged_once_over_a_real_read() {
    let Some(rig) = Rig::start("grpc_cost_stream").await else {
        eprintln!("skipping: no PostgreSQL");
        return;
    };
    rig.insert(&["a"]).await;
    rig.window("measure", WINDOW);
    let one = rig.stream_notes("measure").await;
    assert_eq!((one.status.as_str(), one.messages.len()), ("0", 1), "{}", one.message);
    let score = rig.charged("measure", WINDOW);
    assert!(score > 0, "a stream is charged");

    rig.insert(&["b", "c"]).await;
    rig.window("exact", score);
    let served = rig.stream_notes("exact").await;
    assert_eq!(served.status, "0", "served: one read's score fits the window");
    assert_eq!(served.messages.len(), 3, "every row delivered, charged once");

    let refused = rig.stream_notes("exact").await;
    assert_eq!(refused.status, "8", "RESOURCE_EXHAUSTED: the window is spent");
    within_the_window(refused.wait);
    assert!(refused.messages.is_empty(), "no row is delivered");
    rig.finish().await;
}
