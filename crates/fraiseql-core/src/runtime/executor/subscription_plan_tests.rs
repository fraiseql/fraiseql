//! A subscription's read plan (ruling AA 4): what it refuses at subscribe time, and what it
//! serves or suppresses per event.

#![allow(clippy::unwrap_used)] // Reason: test code, panics are acceptable

use std::{
    collections::{BTreeMap, HashMap},
    sync::Arc,
};

use serde_json::json;

use super::suppressed_subscription_events;
use crate::{
    error::{FraiseQLError, Result},
    runtime::{Executor, RuntimeConfig, executor::test_support::CapturingMockAdapter},
    schema::{
        CompiledSchema, FieldDefinition, FieldDenyPolicy, FieldType, RoleDefinition,
        SecurityConfig, StaticFilterCondition, SubscriptionDefinition, SubscriptionFilter,
        TypeDefinition,
    },
    security::{FieldAuthorizer, FieldAuthzDecision, FieldAuthzRequest, SecurityContext},
};

fn principal(roles: &[&str]) -> SecurityContext {
    SecurityContext {
        user_id:          "user-1".into(),
        roles:            roles.iter().map(|r| (*r).to_string()).collect(),
        tenant_id:        None,
        scopes:           vec![],
        attributes:       HashMap::default(),
        request_id:       "req-1".to_string(),
        ip_address:       None,
        expires_at:       fraiseql_time::Timestamp::now()
            + fraiseql_time::jiff::SignedDuration::from_hours(1),
        authenticated_at: fraiseql_time::Timestamp::now(),
        issuer:           None,
        audience:         None,
        email:            None,
        display_name:     None,
    }
}

/// `Order { id, note (Mask, read:note), secret (Reject, read:secret), owner_note (authorize) }`
/// and `orderCreated: Order`; the role `analyst` grants `read:note`.
fn schema() -> CompiledSchema {
    let mut schema = CompiledSchema::new();
    let mut owner_note = FieldDefinition::nullable("owner_note", FieldType::String);
    owner_note.authorize = true;
    schema.types.push(TypeDefinition {
        fields: vec![
            FieldDefinition::new("id", FieldType::Id),
            FieldDefinition::nullable("note", FieldType::String)
                .with_requires_scope("read:note")
                .with_on_deny(FieldDenyPolicy::Mask),
            FieldDefinition::nullable("secret", FieldType::String)
                .with_requires_scope("read:secret"),
            owner_note,
        ],
        ..TypeDefinition::new("Order", "v_order")
    });
    schema.subscriptions.push(SubscriptionDefinition::new("orderCreated", "Order"));
    let mut security = SecurityConfig::default();
    security.add_role(RoleDefinition::new("analyst", vec!["read:note".to_string()]));
    schema.security = Some(security);
    schema.build_indexes();
    schema
}

fn executor(schema: CompiledSchema, config: RuntimeConfig) -> Executor {
    Executor::with_config(schema, Arc::new(CapturingMockAdapter::new(vec![])), config)
}

/// [`executor`] whose reads return `rows`, each read by its `id`: the store a subscriber's
/// read of an event's row reads.
fn reading_executor(
    schema: CompiledSchema,
    config: RuntimeConfig,
    rows: &[serde_json::Value],
) -> Executor {
    let rows = rows.iter().cloned().map(crate::db::types::JsonbValue::new).collect();
    Executor::with_config(
        schema,
        Arc::new(CapturingMockAdapter::new(rows).answering_by_id()),
        config,
    )
}

/// The next payload `rx` holds, served to its subscriber; `None` when it is not delivered.
async fn served(
    manager: &crate::runtime::subscription::SubscriptionManager,
    rx: &mut tokio::sync::broadcast::Receiver<crate::runtime::subscription::SubscriptionPayload>,
) -> Option<crate::runtime::subscription::SubscriptionPayload> {
    let payload = rx.try_recv().ok()?;
    manager
        .serve(payload, &mut crate::runtime::SubscriberReads::default())
        .await
        .unwrap()
}

fn plan(
    exec: &Executor,
    query: &str,
    variables: &serde_json::Value,
    who: Option<&SecurityContext>,
) -> Result<super::SubscriptionPlan> {
    let document = crate::graphql::parse_query(query).unwrap();
    exec.plan_subscription(
        &document,
        Some(variables),
        who.cloned().map(crate::security::AdmittedCaller::for_test).as_ref(),
    )
}

/// `document` as a subscriber's read returned it: what the plan serves.
fn row(document: &serde_json::Value) -> super::SubscriberRow {
    super::SubscriberRow::read_as(document.clone())
}

fn event() -> serde_json::Value {
    json!({"id": "o1", "note": "n", "secret": "s", "owner_note": "mine"})
}

#[test]
fn a_field_the_type_does_not_declare_refuses_the_plan() {
    let exec = executor(schema(), RuntimeConfig::default());
    let err =
        plan(&exec, "subscription { orderCreated { id margin } }", &json!({}), None).unwrap_err();
    assert!(matches!(err, FraiseQLError::Validation { .. }), "{err:?}");
    assert!(err.to_string().contains("margin"), "{err}");
}

#[test]
fn a_field_outside_the_compiled_field_list_refuses_the_plan() {
    let mut schema = schema();
    schema.subscriptions[0].fields = vec!["id".to_string()];
    let exec = executor(schema, RuntimeConfig::default());
    let err =
        plan(&exec, "subscription { orderCreated { id note } }", &json!({}), None).unwrap_err();
    assert!(err.to_string().contains("does not deliver field 'note'"), "{err}");
}

#[test]
fn a_type_whose_role_the_subscriber_lacks_refuses_the_plan() {
    let mut schema = schema();
    schema.types[0].requires_role = Some("finance".to_string());
    let exec = executor(schema, RuntimeConfig::default());
    let err =
        plan(&exec, "subscription { orderCreated { id } }", &json!({}), Some(&principal(&[])))
            .unwrap_err();
    assert!(matches!(err, FraiseQLError::Authorization { .. }), "{err:?}");
    plan(
        &exec,
        "subscription { orderCreated { id } }",
        &json!({}),
        Some(&principal(&["finance"])),
    )
    .expect("the role's holder may subscribe");
}

#[test]
fn a_masked_field_is_null_in_every_event_and_served_to_its_scopes_holder() {
    let exec = executor(schema(), RuntimeConfig::default());
    let query = "subscription { orderCreated { id note } }";
    let anonymous = plan(&exec, query, &json!({}), None).unwrap();
    assert_eq!(
        anonymous.deliver(&row(&event()), false).map(|s| s.data),
        Some(json!({"id": "o1", "note": null}))
    );
    let analyst = plan(&exec, query, &json!({}), Some(&principal(&["analyst"]))).unwrap();
    assert_eq!(
        analyst.deliver(&row(&event()), false).map(|s| s.data),
        Some(json!({"id": "o1", "note": "n"}))
    );
}

#[test]
fn a_static_filter_on_a_field_the_subscriber_may_not_read_refuses_the_plan() {
    let mut schema = schema();
    schema.subscriptions[0].filter = Some(SubscriptionFilter {
        argument_paths: BTreeMap::new(),
        static_filters: vec![StaticFilterCondition {
            path:     "/secret".to_string(),
            operator: crate::schema::FilterOperator::Eq,
            value:    json!("s"),
        }],
    });
    let exec = executor(schema, RuntimeConfig::default());
    let err = plan(&exec, "subscription { orderCreated { id } }", &json!({}), None).unwrap_err();
    assert!(matches!(err, FraiseQLError::Authorization { .. }), "{err:?}");
    assert!(err.to_string().contains("Order.secret"), "{err}");
}

/// `orderCreated(secret: String)`, filtering on `/secret` by that argument.
fn schema_filtering_by_secret() -> CompiledSchema {
    let mut schema = schema();
    schema.subscriptions[0]
        .arguments
        .push(crate::schema::ArgumentDefinition::optional("secret", FieldType::String));
    schema.subscriptions[0].filter = Some(SubscriptionFilter {
        argument_paths: BTreeMap::from([("secret".to_string(), "/secret".to_string())]),
        static_filters: vec![],
    });
    schema
}

#[test]
fn an_argument_filter_is_a_reference_only_when_the_subscriber_binds_it() {
    let exec = executor(schema_filtering_by_secret(), RuntimeConfig::default());
    let query = "subscription($secret: String) { orderCreated(secret: $secret) { id } }";
    plan(&exec, query, &json!({}), None).expect("an unbound filter filters by nothing");
    let err = plan(&exec, query, &json!({"secret": "s"}), None).unwrap_err();
    assert!(matches!(err, FraiseQLError::Authorization { .. }), "{err:?}");
}

/// A subscription variable the subscriber omits takes its declared default (§ 6.4.1,
/// #1504), so a defaulted argument binds its filter exactly as a supplied one does.
#[test]
fn a_defaulted_variable_binds_its_argument_filter() {
    let exec = executor(schema_filtering_by_secret(), RuntimeConfig::default());
    let query = r#"subscription S($secret: String = "s") { orderCreated(secret: $secret) { id } }"#;
    let err = plan(&exec, query, &json!({}), None).unwrap_err();
    assert!(matches!(err, FraiseQLError::Authorization { .. }), "{err:?}");
}

/// A filter value sent as a variable the operation never defines binds nothing (#1158):
/// it used to bind the argument of the same name. Refused, naming the fix, rather than
/// dropped, which would widen the subscription to every event.
#[test]
fn an_undefined_variable_named_like_an_argument_is_refused() {
    let exec = executor(schema_filtering_by_secret(), RuntimeConfig::default());
    let err = plan(&exec, "subscription { orderCreated { id } }", &json!({"secret": "s"}), None)
        .unwrap_err();
    assert!(matches!(err, FraiseQLError::Validation { .. }), "{err:?}");
    assert!(err.to_string().contains("orderCreated(secret: $secret)"), "{err}");
}

struct DenyReject;
impl FieldAuthorizer for DenyReject {
    fn authorize_field(&self, _r: &FieldAuthzRequest<'_>) -> Result<FieldAuthzDecision> {
        Ok(FieldAuthzDecision::Deny {
            code:    "not_owner".into(),
            on_deny: FieldDenyPolicy::Reject,
        })
    }
}

// The #423 decision is per document: a Reject over this event suppresses it for this
// subscriber — no frame — and counts once in the aggregate figure.
#[test]
fn an_event_the_field_authorizer_rejects_is_suppressed() {
    let config = RuntimeConfig::default().with_field_authorizer(Arc::new(DenyReject));
    let exec = executor(schema(), config);
    let planned = plan(
        &exec,
        "subscription { orderCreated { id owner_note } }",
        &json!({}),
        Some(&principal(&[])),
    )
    .unwrap();
    let before = suppressed_subscription_events();
    assert_eq!(
        planned.deliver(&row(&event()), false).map(|s| s.data),
        None,
        "a rejected event is not delivered"
    );
    assert!(suppressed_subscription_events() > before, "the suppression is counted");
}

// The #423 refusals that need no document are decided at subscribe time.
#[test]
fn an_authorize_field_selected_anonymously_refuses_the_plan() {
    let config = RuntimeConfig::default().with_field_authorizer(Arc::new(DenyReject));
    let exec = executor(schema(), config);
    let err = plan(&exec, "subscription { orderCreated { id owner_note } }", &json!({}), None)
        .unwrap_err();
    assert!(matches!(err, FraiseQLError::Authorization { .. }), "{err:?}");
}

// A planned subscription whose event the plan suppresses is not delivered, and the event
// counts as no match.
#[tokio::test]
async fn the_manager_delivers_nothing_for_a_suppressed_event() {
    use crate::runtime::subscription::{
        SubscriptionEvent, SubscriptionManager, SubscriptionOperation,
    };
    let config = RuntimeConfig::default().with_field_authorizer(Arc::new(DenyReject));
    let exec = reading_executor(schema(), config, &[event()]);
    let planned = plan(
        &exec,
        "subscription { orderCreated { id owner_note } }",
        &json!({}),
        Some(&principal(&[])),
    )
    .unwrap();
    let manager = SubscriptionManager::new(Arc::new(schema()));
    let mut rx = manager.receiver();
    manager
        .subscribe_planned(Arc::new(planned), json!({}), json!({}), "c1", vec![])
        .unwrap();
    let delivered = manager.publish_event(SubscriptionEvent::new(
        "Order",
        "o1",
        SubscriptionOperation::Create,
        event(),
    ));
    assert_eq!(delivered, 1, "routed to its subscriber");
    assert!(served(&manager, &mut rx).await.is_none(), "nothing is delivered");
}

// ── AC 4: the subscription type's own row policy applies to the root after-image ──

/// `schema()` with `Order` carrying the keys the default policy reads (`tenant_id`,
/// `author_id`), under that policy.
#[allow(clippy::disallowed_types)] // Reason: the test builds the policy it passes in, which is the assertion, not a production construction
fn row_policy_executor() -> Executor {
    row_policy_store(&[]).0
}

/// [`row_policy_executor`] over a store of `rows`, read by `id`, and the store.
#[allow(clippy::disallowed_types)] // Reason: the test builds the policy it passes in, which is the assertion, not a production construction
fn row_policy_store(rows: &[serde_json::Value]) -> (Executor, Arc<CapturingMockAdapter>) {
    let mut schema = schema();
    let order = schema.types.iter_mut().find(|t| t.name == "Order").unwrap();
    order.fields.push(FieldDefinition::nullable("tenant_id", FieldType::String));
    order.fields.push(FieldDefinition::nullable("author_id", FieldType::String));
    schema.build_indexes();
    let config = RuntimeConfig::default()
        .with_rls_policy(Arc::new(crate::security::DefaultRLSPolicy::new()));
    store(schema, config, rows)
}

/// An executor over a store of `rows`, read by `id`, and the store.
fn store(
    schema: CompiledSchema,
    config: RuntimeConfig,
    rows: &[serde_json::Value],
) -> (Executor, Arc<CapturingMockAdapter>) {
    let rows = rows.iter().cloned().map(crate::db::types::JsonbValue::new).collect();
    let adapter = Arc::new(CapturingMockAdapter::new(rows).answering_by_id());
    (Executor::with_config(schema, adapter.clone(), config), adapter)
}

/// The filter `planned`'s subscriber reads row `id` under.
async fn read_filter(
    planned: &super::SubscriptionPlan,
    adapter: &CapturingMockAdapter,
    id: &str,
) -> crate::db::WhereClause {
    planned.read(id).await.unwrap();
    adapter.captured_where().expect("the subscriber read the row")
}

fn tenant_principal() -> SecurityContext {
    SecurityContext {
        tenant_id: Some("t1".into()),
        ..principal(&[])
    }
}

// A subscription is a read of its type: the subscriber reads each event's row under its row
// policy, as a query would, so a row the policy excludes is not returned to it.
#[tokio::test]
async fn the_subscribers_read_of_a_row_carries_its_row_policy() {
    let (exec, adapter) = row_policy_store(&[]);
    let planned = plan(
        &exec,
        "subscription { orderCreated { id } }",
        &json!({}),
        Some(&tenant_principal()),
    )
    .unwrap();
    let filter = format!("{:?}", read_filter(&planned, &adapter, "o2").await);
    for held in ["author_id", "user-1", "tenant_id", "t1", "o2"] {
        assert!(filter.contains(held), "the read's filter holds {held}: {filter}");
    }
}

// No principal, no policy to evaluate (#784): refused as a query is.
#[test]
fn an_anonymous_subscription_under_a_row_policy_is_refused() {
    let exec = row_policy_executor();
    let res = plan(&exec, "subscription { orderCreated { id } }", &json!({}), None);
    assert!(res.is_err(), "{res:?}");
}

// The same refusal for a type with a read of its own, whose predicate the plan composes
// from that read (`query_nested::row_predicate`) rather than from the subscription's name.
#[test]
#[allow(clippy::disallowed_types)] // Reason: the test builds the policy it passes in, which is the assertion, not a production construction
fn an_anonymous_subscription_to_a_type_with_its_own_read_under_a_row_policy_is_refused() {
    let mut schema = schema();
    schema.queries.push(
        crate::schema::QueryDefinition::new("orders", "Order")
            .returning_list()
            .with_sql_source("v_order"),
    );
    schema.build_indexes();
    let config = RuntimeConfig::default()
        .with_rls_policy(Arc::new(crate::security::DefaultRLSPolicy::new()));
    let exec = executor(schema, config);
    let res = plan(&exec, "subscription { orderCreated { id } }", &json!({}), None);
    assert!(res.is_err(), "{res:?}");
}

// A policy that reads a key the type does not declare cannot be evaluated over the
// after-image: refused at subscribe, never delivered unfiltered.
#[test]
#[allow(clippy::disallowed_types)] // Reason: the test builds the policy it passes in, which is the assertion, not a production construction
fn a_root_policy_the_after_image_cannot_answer_refuses_the_plan() {
    let config = RuntimeConfig::default()
        .with_rls_policy(Arc::new(crate::security::DefaultRLSPolicy::new()));
    let exec = executor(schema(), config);
    let res = plan(
        &exec,
        "subscription { orderCreated { id } }",
        &json!({}),
        Some(&tenant_principal()),
    );
    assert!(matches!(res, Err(FraiseQLError::Authorization { .. })), "{res:?}");
}

/// A policy over `Order` rows whose predicate and declared keys a test chooses.
struct ChosenPolicy {
    clause: crate::db::WhereClause,
    paths:  crate::security::ConstrainedPaths,
}

impl crate::security::RLSPolicy for ChosenPolicy {
    fn evaluate(
        &self,
        _context: &SecurityContext,
        _target: &crate::security::rls_policy::RlsTarget<'_>,
    ) -> Result<Option<crate::security::RlsWhereClause>> {
        Ok(Some(crate::security::RlsWhereClause::new(self.clause.clone())))
    }

    fn constrained_paths(
        &self,
        _target: &crate::security::rls_policy::RlsTarget<'_>,
    ) -> crate::security::ConstrainedPaths {
        self.paths.clone()
    }
}

fn eq(key: &str) -> crate::db::WhereClause {
    crate::db::WhereClause::Field {
        path:     vec![key.to_string()],
        operator: crate::db::WhereOperator::Eq,
        value:    json!("t1"),
    }
}

fn plan_under(policy: ChosenPolicy) -> Result<super::SubscriptionPlan> {
    let mut schema = schema();
    let order = schema.types.iter_mut().find(|t| t.name == "Order").unwrap();
    order.fields.push(FieldDefinition::nullable("tenant_id", FieldType::String));
    order.fields.push(FieldDefinition::nullable("author_id", FieldType::String));
    schema.build_indexes();
    let exec = executor(schema, RuntimeConfig::default().with_rls_policy(Arc::new(policy)));
    plan(
        &exec,
        "subscription { orderCreated { id } }",
        &json!({}),
        Some(&tenant_principal()),
    )
}

// Each shape a document cannot answer refuses the subscription; the answerable one plans.
#[test]
fn a_root_policy_is_planned_only_in_the_shape_a_document_can_answer() {
    use crate::security::ConstrainedPaths::{Declared, Opaque};
    plan_under(ChosenPolicy {
        clause: eq("tenant_id"),
        paths:  Declared(vec!["tenant_id".to_string()]),
    })
    .expect("a declared equality over a declared key");
    for (why, policy) in [
        (
            "undeclared keys",
            ChosenPolicy {
                clause: eq("tenant_id"),
                paths:  Opaque,
            },
        ),
        (
            "a key outside its declaration",
            ChosenPolicy {
                clause: eq("author_id"),
                paths:  Declared(vec!["tenant_id".to_string()]),
            },
        ),
        (
            "a disjunction",
            ChosenPolicy {
                clause: crate::db::WhereClause::Or(vec![eq("tenant_id"), eq("author_id")]),
                paths:  Declared(vec!["tenant_id".to_string(), "author_id".to_string()]),
            },
        ),
    ] {
        let res = plan_under(policy);
        assert!(matches!(res, Err(FraiseQLError::Authorization { .. })), "{why}: {res:?}");
    }
}

// ── AC 7: every push seam carries only what the plan served ──

// The broadcast payload is what every seam consumes — `/ws` sends its `data`, the Kafka
// mirror and the webhook adapter serialise its `event`. The event must carry the served
// document, and no before-image (which no plan covers).
#[tokio::test]
async fn a_planned_payload_carries_only_the_served_document() {
    use crate::runtime::subscription::{
        SubscriptionEvent, SubscriptionManager, SubscriptionOperation,
    };
    let exec = reading_executor(schema(), RuntimeConfig::default(), &[event()]);
    let planned = plan(&exec, "subscription { orderCreated { id } }", &json!({}), None).unwrap();
    let manager = SubscriptionManager::new(Arc::new(schema()));
    let mut rx = manager.receiver();
    manager
        .subscribe_planned(Arc::new(planned), json!({}), json!({}), "c1", vec![])
        .unwrap();
    let mut event = SubscriptionEvent::new("Order", "o1", SubscriptionOperation::Update, event());
    event.old_data = Some(json!({"id": "o1", "secret": "old"}));
    assert_eq!(manager.publish_event(event), 1);
    let payload = served(&manager, &mut rx).await.unwrap();
    assert_eq!(payload.data, json!({"id": "o1"}));
    assert_eq!(payload.event.data, json!({"id": "o1"}), "the event a seam serialises");
    assert_eq!(payload.event.old_data, None, "no plan covers the before-image");
}

// ── AC 7: a REST stream is planned as a `GET` of its resource with no `?select=` ──

#[test]
fn a_type_stream_reads_every_declared_field_masking_what_the_reader_may_not_read() {
    let mut schema = schema();
    // No `Reject` field and no `authorize` field: a whole-type read of `Order` would
    // otherwise be refused for this reader, as its `GET` is.
    schema.types[0].fields.retain(|f| f.name == "id" || f.name == "note");
    let exec = executor(schema, RuntimeConfig::default());
    let planned = exec
        .plan_type_stream("Order", Some(&crate::security::AdmittedCaller::for_test(principal(&[]))))
        .unwrap();
    assert_eq!(
        planned.deliver(&row(&event()), false).map(|s| s.data),
        Some(json!({"id": "o1", "note": null}))
    );
}

#[test]
fn a_type_stream_is_refused_what_its_get_is_refused() {
    let exec = executor(schema(), RuntimeConfig::default());
    let err = exec
        .plan_type_stream("Order", Some(&crate::security::AdmittedCaller::for_test(principal(&[]))))
        .unwrap_err();
    assert!(matches!(err, FraiseQLError::Authorization { .. }), "a Reject field: {err:?}");
    let mut role_gated = schema();
    role_gated.types[0].fields.retain(|f| f.name == "id");
    role_gated.types[0].requires_role = Some("finance".to_string());
    let exec = executor(role_gated, RuntimeConfig::default());
    let err = exec
        .plan_type_stream("Order", Some(&crate::security::AdmittedCaller::for_test(principal(&[]))))
        .unwrap_err();
    assert!(err.to_string().contains("requires a role"), "{err}");
    exec.plan_type_stream(
        "Order",
        Some(&crate::security::AdmittedCaller::for_test(principal(&["finance"]))),
    )
    .expect("the role's holder may stream it");
}

// ── AA 5: a subscriber sees its own delivery position, never a server-wide one ──

// Positions count what this subscription delivered, gap-free: an event its plan suppressed
// (another owner's row) leaves no hole, and the Change-Spine `seq` — a server-wide position
// that counts every change, including the ones withheld — never reaches the payload.
#[tokio::test]
async fn a_subscription_counts_its_own_deliveries_and_carries_no_server_position() {
    use crate::runtime::subscription::{
        ChangeSpineEnvelope, SubscriptionEvent, SubscriptionManager, SubscriptionOperation,
    };
    // The subscriber's read returns its own rows: `o2`, another author's, is not among them.
    let (exec, _) = row_policy_store(&[
        json!({"id": "o1", "tenant_id": "t1", "author_id": "user-1"}),
        json!({"id": "o3", "tenant_id": "t1", "author_id": "user-1"}),
    ]);
    let planned = plan(
        &exec,
        "subscription { orderCreated { id } }",
        &json!({}),
        Some(&tenant_principal()),
    )
    .unwrap();
    let manager = SubscriptionManager::new(Arc::new(schema()));
    let mut rx = manager.receiver();
    manager
        .subscribe_planned(Arc::new(planned), json!({}), json!({}), "c1", vec![])
        .unwrap();
    let publish = |id: &str, author: &str, seq: i64| {
        manager.publish_event(
            SubscriptionEvent::new(
                "Order",
                id,
                SubscriptionOperation::Create,
                json!({"id": id, "tenant_id": "t1", "author_id": author}),
            )
            .with_change_spine(ChangeSpineEnvelope {
                seq: Some(seq),
                ..ChangeSpineEnvelope::default()
            }),
        )
    };
    publish("o1", "user-1", 41);
    publish("o2", "someone-else", 42);
    publish("o3", "user-1", 43);
    let first = served(&manager, &mut rx).await.unwrap();
    assert!(served(&manager, &mut rx).await.is_none(), "o2 is not delivered");
    let second = served(&manager, &mut rx).await.unwrap();
    assert_eq!(
        (first.event.sequence_number, second.event.sequence_number),
        (1, 2),
        "positions count this subscription's deliveries, without the suppressed one"
    );
    for payload in [&first, &second] {
        assert!(
            payload.event.change_spine.as_ref().is_none_or(|e| e.seq.is_none()),
            "the Change-Spine seq is server-side: {:?}",
            payload.event.change_spine
        );
    }
}

// ── AI: the Change-Spine envelope names no principal but the subscriber ──

const SUBSCRIBER: &str = "5a1e0000-0000-4000-8000-000000000001";
const SOMEONE_ELSE: &str = "5a1e0000-0000-4000-8000-000000000002";

/// Plans `orderCreated { id }` for `who`, subscribes it with `user_context` (the transport's
/// view of the connection: its tenant), publishes `event` and returns the envelope the
/// subscriber received — `None` when the frame carries none.
async fn delivered_envelope(
    who: &SecurityContext,
    user_context: serde_json::Value,
    event: crate::runtime::subscription::SubscriptionEvent,
) -> Option<crate::runtime::subscription::ChangeSpineEnvelope> {
    use crate::runtime::subscription::SubscriptionManager;
    let exec = reading_executor(schema(), RuntimeConfig::default(), &[json!({"id": "o1"})]);
    let planned =
        plan(&exec, "subscription { orderCreated { id } }", &json!({}), Some(who)).unwrap();
    let manager = SubscriptionManager::new(Arc::new(schema()));
    let mut rx = manager.receiver();
    manager
        .subscribe_planned(Arc::new(planned), user_context, json!({}), "c1", vec![])
        .unwrap();
    assert_eq!(manager.publish_event(event), 1, "the subscriber may read the event");
    served(&manager, &mut rx).await.unwrap().event.change_spine
}

fn order_event() -> crate::runtime::subscription::SubscriptionEvent {
    crate::runtime::subscription::SubscriptionEvent::new(
        "Order",
        "o1",
        crate::runtime::subscription::SubscriptionOperation::Create,
        json!({"id": "o1"}),
    )
}

// An agent acting for someone else wrote the row: the subscriber may read the row, not learn
// who the agent acted for — another principal's identity, which no schema gate governs (a
// type masking its author field would otherwise name the author here). Nor the mutation's
// duration, which rows the subscriber cannot read shape. What describes the event stays.
#[tokio::test]
async fn a_subscriber_is_not_told_whom_another_principals_agent_acted_for() {
    use crate::runtime::subscription::ChangeSpineEnvelope;
    let who = SecurityContext {
        user_id: SUBSCRIBER.into(),
        tenant_id: Some("t1".into()),
        ..principal(&[])
    };
    let event = order_event().with_tenant_id("t1").with_change_spine(ChangeSpineEnvelope {
        actor_type:     Some("ai_agent".into()),
        acting_for:     Some(SOMEONE_ELSE.into()),
        schema_version: Some("v3".into()),
        tenant_id:      Some("t1".into()),
        duration_ms:    Some(12),
        seq:            Some(42),
    });
    assert_eq!(
        delivered_envelope(&who, json!({"tenant_id": "t1"}), event).await,
        Some(ChangeSpineEnvelope {
            actor_type: Some("ai_agent".into()),
            schema_version: Some("v3".into()),
            tenant_id: Some("t1".into()),
            ..ChangeSpineEnvelope::default()
        }),
    );
}

// The agent acted for the subscriber: that names no one else, so it is kept — "my agent did
// this". The identity is compared as a UUID, not as text.
#[tokio::test]
async fn a_subscriber_is_told_when_the_agent_acted_for_them() {
    use crate::runtime::subscription::ChangeSpineEnvelope;
    let who = SecurityContext {
        user_id: SUBSCRIBER.into(),
        ..principal(&[])
    };
    let own = SUBSCRIBER.to_uppercase();
    let event = order_event().with_change_spine(ChangeSpineEnvelope {
        actor_type: Some("ai_agent".into()),
        acting_for: Some(own.clone()),
        ..ChangeSpineEnvelope::default()
    });
    let envelope = delivered_envelope(&who, json!({}), event).await.expect("an envelope");
    assert_eq!(envelope.acting_for, Some(own));
}

// A subscriber with no tenant (single-tenant mode lets it read a tenant-stamped event) is not
// told the event's tenant, which is not its own; and an envelope left with nothing to say is
// not sent at all — the plain `next` frame of an unstamped event.
#[tokio::test]
async fn a_subscriber_is_not_told_another_tenants_id_and_an_empty_envelope_is_not_sent() {
    use crate::runtime::subscription::ChangeSpineEnvelope;
    let event = order_event().with_tenant_id("t2").with_change_spine(ChangeSpineEnvelope {
        tenant_id: Some("t2".into()),
        duration_ms: Some(5),
        ..ChangeSpineEnvelope::default()
    });
    assert_eq!(delivered_envelope(&principal(&[]), json!({}), event).await, None);
}

// ── A subscription and a stream read their type as its own read does ─────────────────────
//
// Their roots deliver the type's rows, so they are refused what the type's own read (its
// list query) refuses — its `requires_role` and its `requires_actor` — as a nested level of
// the type is; and a stream asks the #422 authorizer as the resource's `GET` does.

/// `schema()` with `Order { id, note }` and `orders: [Order]`, the type's own read, requiring
/// `role` / `actor`.
fn schema_with_own_read(
    role: Option<&str>,
    actor: &[crate::security::ActorType],
) -> CompiledSchema {
    let mut schema = schema();
    // No `Reject` and no `authorize` field: a whole-type stream is not refused on their account.
    schema.types[0].fields.retain(|f| f.name == "id" || f.name == "note");
    let mut orders = crate::schema::QueryDefinition::new("orders", "Order")
        .returning_list()
        .with_sql_source("v_order");
    orders.requires_role = role.map(ToString::to_string);
    orders.requires_actor = actor.to_vec();
    schema.queries.push(orders);
    schema.build_indexes();
    schema
}

/// **Reproduction.** `Order` is ungated; `orders` requires `clerk`.
#[test]
fn a_subscription_and_a_stream_are_refused_their_types_own_reads_role() {
    let exec = executor(schema_with_own_read(Some("clerk"), &[]), RuntimeConfig::default());
    let err =
        plan(&exec, "subscription { orderCreated { id } }", &json!({}), Some(&principal(&[])))
            .unwrap_err();
    assert!(matches!(err, FraiseQLError::Authorization { .. }), "{err:?}");
    let err = exec
        .plan_type_stream("Order", Some(&crate::security::AdmittedCaller::for_test(principal(&[]))))
        .unwrap_err();
    assert!(matches!(err, FraiseQLError::Authorization { .. }), "{err:?}");

    let clerk = principal(&["clerk"]);
    plan(&exec, "subscription { orderCreated { id } }", &json!({}), Some(&clerk))
        .expect("the role's holder may subscribe");
    exec.plan_type_stream("Order", Some(&crate::security::AdmittedCaller::for_test(clerk)))
        .expect("the role's holder may stream");
}

/// **Reproduction.** `orders` is restricted to service accounts.
#[test]
fn a_subscription_and_a_stream_are_refused_their_types_own_reads_actor_restriction() {
    use crate::security::ActorType;
    let exec = executor(
        schema_with_own_read(None, &[ActorType::ServiceAccount]),
        RuntimeConfig::default(),
    );
    let human = principal(&[]);
    let err =
        plan(&exec, "subscription { orderCreated { id } }", &json!({}), Some(&human)).unwrap_err();
    assert!(matches!(err, FraiseQLError::Authorization { .. }), "{err:?}");
    let err = exec
        .plan_type_stream("Order", Some(&crate::security::AdmittedCaller::for_test(human)))
        .unwrap_err();
    assert!(matches!(err, FraiseQLError::Authorization { .. }), "{err:?}");

    let service = principal(&[]).with_actor_type(ActorType::ServiceAccount);
    plan(&exec, "subscription { orderCreated { id } }", &json!({}), Some(&service))
        .expect("a service account may subscribe");
    exec.plan_type_stream("Order", Some(&crate::security::AdmittedCaller::for_test(service)))
        .expect("a service account may stream");
}

/// Denies every read of `orders`.
struct DenyOrderReads;

impl crate::security::Authorizer for DenyOrderReads {
    fn authorize(
        &self,
        req: &crate::security::AuthzRequest<'_>,
    ) -> Result<crate::security::AuthzDecision> {
        Ok(if req.name == "orders" {
            crate::security::AuthzDecision::Deny {
                reason: "no order reads".to_string(),
            }
        } else {
            crate::security::AuthzDecision::Allow
        })
    }
}

/// **Reproduction.** A `GET` of the resource asks the #422 authorizer; the stream of the same
/// resource did not.
#[test]
fn a_type_stream_asks_the_authorizer_as_its_get_does() {
    let config = RuntimeConfig::default().with_authorizer(Arc::new(DenyOrderReads));
    let exec = executor(schema_with_own_read(None, &[]), config);
    let err = exec
        .plan_type_stream("Order", Some(&crate::security::AdmittedCaller::for_test(principal(&[]))))
        .unwrap_err();
    assert!(err.to_string().contains("no order reads"), "{err}");

    // Control: without the authorizer the same stream is planned.
    let exec = executor(schema_with_own_read(None, &[]), RuntimeConfig::default());
    exec.plan_type_stream(
        "Order",
        Some(&crate::security::AdmittedCaller::for_test(principal(&[]))),
    )
    .expect("nothing refuses it");
}

/// #1522: an event whose served document misses a field published non-null is `null`, with
/// the error at the field's path; a complete event carries no error.
#[test]
fn an_event_that_cannot_be_completed_is_null_with_an_error() {
    let exec = executor(schema(), RuntimeConfig::default());
    let planned =
        plan(&exec, "subscription { orderCreated { id note } }", &json!({}), None).unwrap();

    let served = planned.deliver(&row(&json!({"note": "n"})), false).unwrap();
    assert_eq!(served.data, serde_json::Value::Null, "{served:?}");
    assert_eq!(served.errors.len(), 1, "{served:?}");
    assert_eq!(served.errors[0]["path"], json!(["orderCreated", "id"]), "{served:?}");

    let complete = planned.deliver(&row(&event()), false).unwrap();
    assert!(complete.errors.is_empty(), "{complete:?}");
}

/// #1523: a masked localized field's translations sibling is `[]` in every event served to
/// a subscriber without its scope, and every label to one with it.
#[test]
fn a_masked_localized_fields_translations_are_empty_without_its_scope() {
    let mut schema = schema();
    let mut motto = FieldDefinition::nullable("motto", FieldType::String);
    motto.localized = true;
    motto.requires_scope = Some("read:note".to_string());
    motto.on_deny = FieldDenyPolicy::Mask;
    schema.types[0].fields.push(motto);
    schema.locale = Some(
        crate::schema::LocaleConfig::new(
            "en-US",
            vec!["en-US".into(), "fr-FR".into()],
            BTreeMap::new(),
            vec![],
        )
        .unwrap(),
    );
    schema.build_indexes();
    let exec = executor(schema, RuntimeConfig::default());
    let query = "subscription { orderCreated { id mottoTranslations { value } } }";
    let event = json!({"id": "o1", "motto": {"en-US": "Hi", "fr-FR": "Salut"}});

    let anonymous = plan(&exec, query, &json!({}), None).unwrap();
    assert_eq!(
        anonymous.deliver(&row(&event), false).unwrap().data["mottoTranslations"],
        json!([])
    );
    let analyst = plan(&exec, query, &json!({}), Some(&principal(&["analyst"]))).unwrap();
    assert_eq!(
        analyst.deliver(&row(&event), false).unwrap().data["mottoTranslations"],
        json!([{"value": "Hi"}, {"value": "Salut"}])
    );
}

// ── #1579: a native `inject_params` column read off the after-image ──

/// `schema()` with a list read of `Order` scoped by `column`, a native column of its view,
/// from the token's `tenant_id`; `Order` publishes `tenant_id`.
fn native_scope_executor(column: &str) -> Executor {
    native_scope_store(column).0
}

/// [`native_scope_executor`] over an empty store read by `id`, and the store.
fn native_scope_store(column: &str) -> (Executor, Arc<CapturingMockAdapter>) {
    let mut schema = schema();
    let order = schema.types.iter_mut().find(|t| t.name == "Order").unwrap();
    order.fields.push(FieldDefinition::nullable("tenant_id", FieldType::String));
    let mut orders = crate::schema::QueryDefinition::new("orders", "Order")
        .returning_list()
        .with_sql_source("v_order");
    orders.inject_params.insert(
        column.to_string(),
        crate::schema::InjectedParamSource::Jwt("tenant_id".to_string()),
    );
    orders
        .native_columns
        .insert(column.to_string(), crate::schema::NativeColumn::nullable("text"));
    schema.queries.push(orders);
    schema.build_indexes();
    store(schema, RuntimeConfig::default(), &[])
}

// A native scope column is read as the view's column, under the subscriber's tenant.
#[tokio::test]
async fn the_subscribers_read_of_a_row_carries_a_native_scope_as_its_column() {
    let (exec, adapter) = native_scope_store("tenant_id");
    let planned = plan(
        &exec,
        "subscription { orderCreated { id } }",
        &json!({}),
        Some(&tenant_principal()),
    )
    .unwrap();
    let filter = read_filter(&planned, &adapter, "o2").await;
    let conditions = match &filter {
        crate::db::WhereClause::And(conditions) => conditions.as_slice(),
        _ => &[],
    };
    assert!(
        conditions.iter().any(|c| matches!(
            c,
            crate::db::WhereClause::NativeField { column, value, .. }
                if column == "tenant_id" && *value == json!("t1")
        )),
        "{filter:?}"
    );
}

// A column the type does not publish is in no after-image: refused (fail closed).
#[test]
fn a_native_scope_the_type_does_not_publish_refuses_the_plan() {
    let exec = native_scope_executor("region");
    let planned = plan(
        &exec,
        "subscription { orderCreated { id } }",
        &json!({}),
        Some(&tenant_principal()),
    );
    assert!(matches!(planned, Err(FraiseQLError::Authorization { .. })), "{planned:?}");
}

// A selected field the event's image lacks (#2123).

/// `Order { id, status, customer: Customer, owner: Customer! }` and `orderChanged: Order`,
/// captured from `tb_order` as its row, or, with `document`, as the document in `data`.
fn captured_schema(document: bool) -> CompiledSchema {
    let mut schema = CompiledSchema::new();
    let mut order = TypeDefinition::new("Order", "v_order");
    order.fields = vec![
        FieldDefinition::new("id", FieldType::Id),
        FieldDefinition::nullable("status", FieldType::String),
        FieldDefinition::nullable("customer", FieldType::Object("Customer".to_string())),
        FieldDefinition::new("owner", FieldType::Object("Customer".to_string())),
        FieldDefinition::nullable("quantity", FieldType::Int),
    ];
    let mut customer = TypeDefinition::new("Customer", "v_customer");
    customer.fields = vec![FieldDefinition::nullable("name", FieldType::String)];
    schema.types = vec![order, customer];
    schema.subscriptions.push(SubscriptionDefinition::new("orderChanged", "Order"));
    schema.subscribable.push(crate::schema::SubscribableEntity {
        entity_type: "Order".to_string(),
        tables:      vec!["tb_order".to_string()],
        pre_image:   false,
    });
    let mut subscriptions = crate::schema::SubscriptionsConfig::default();
    if document {
        subscriptions.capture.insert(
            "tb_order".to_string(),
            crate::schema::CaptureTableConfig {
                document_column: "data".to_string(),
            },
        );
    }
    schema.subscriptions_config = Some(subscriptions);
    schema.build_indexes();
    schema
}

fn captured_plan(document: bool, selection: &str) -> super::SubscriptionPlan {
    let exec = executor(captured_schema(document), RuntimeConfig::default());
    plan(
        &exec,
        &format!("subscription {{ orderChanged {{ {selection} }} }}"),
        &json!({}),
        None,
    )
    .unwrap()
}

/// A write to `tb_order` made outside a mutation: its row, with a column for the customer.
fn captured_row() -> serde_json::Value {
    json!({"id": "o1", "status": "open", "fk_customer": 7})
}

fn messages(served: &super::Served) -> Vec<&str> {
    served.errors.iter().filter_map(|e| e["message"].as_str()).collect()
}

/// The pin #2123 must not move: a mutation's event that lacks a nullable field is served
/// as before, the field `null` and no error.
#[test]
fn a_mutation_event_lacking_a_nullable_selected_field_raises_no_error() {
    let planned = captured_plan(false, "id customer { name }");
    let served = planned.deliver(&row(&captured_row()), false).unwrap();
    assert_eq!(served.errors, Vec::<serde_json::Value>::new());
    assert_eq!(served.data, json!({"id": "o1", "customer": null}));
}

#[test]
fn a_captured_row_lacking_a_selected_embedded_field_reports_it_on_the_event() {
    let planned = captured_plan(false, "id customer { name }");
    let served = planned.deliver(&row(&captured_row()), true).unwrap();

    assert_eq!(
        served.data,
        json!({"id": "o1", "customer": null}),
        "the field is null, not absent"
    );
    assert_eq!(served.errors.len(), 1, "one error: {:?}", served.errors);
    let error = &served.errors[0];
    assert_eq!(error["path"], json!(["orderChanged", "customer"]));
    let message = error["message"].as_str().unwrap();
    for part in ["`Order.customer`", "`tb_order`", "carry no `customer`"] {
        assert!(message.contains(part), "names {part}: {message}");
    }
}

/// A non-null field the row lacks nulls the event, as any non-null violation does, and the
/// error says why instead of "Cannot return null".
#[test]
fn a_captured_row_lacking_a_non_null_selected_field_says_why_the_event_is_null() {
    let planned = captured_plan(false, "id owner { name }");
    let served = planned.deliver(&row(&captured_row()), true).unwrap();

    assert_eq!(served.data, serde_json::Value::Null);
    let said = messages(&served);
    assert_eq!(said.len(), 1, "{said:?}");
    assert!(said[0].contains("`Order.owner`") && said[0].contains("`tb_order`"), "{said:?}");
}

/// An event is completed as a query's response is: an `Int` past the 32-bit range is a
/// field error at its path, and a whole decimal is served as the integer it is (§ 3.5.1).
#[test]
fn an_event_int_past_the_range_is_a_field_error_and_a_whole_decimal_its_integer() {
    let planned = captured_plan(false, "id quantity");

    let served = planned
        .deliver(&row(&json!({"id": "o1", "quantity": 3_000_000_000_i64})), false)
        .unwrap();
    assert_eq!(served.data, json!({"id": "o1", "quantity": null}));
    assert_eq!(served.errors.len(), 1, "{:?}", served.errors);
    assert_eq!(served.errors[0]["path"], json!(["orderChanged", "quantity"]));
    assert!(messages(&served)[0].contains("Order.quantity"), "{:?}", served.errors);
    assert!(
        !messages(&served)[0].contains("3000000000"),
        "never the value: {:?}",
        served.errors
    );

    let served = planned.deliver(&row(&json!({"id": "o1", "quantity": 2.0})), false).unwrap();
    assert_eq!(served.errors, Vec::<serde_json::Value>::new());
    assert_eq!(served.data, json!({"id": "o1", "quantity": 2}));
    assert!(served.data["quantity"].is_i64());
}

#[test]
fn a_captured_row_holding_every_selected_field_raises_no_error() {
    let planned = captured_plan(false, "id status");
    let served = planned.deliver(&row(&captured_row()), true).unwrap();
    assert_eq!(served.errors, Vec::<serde_json::Value>::new());
    assert_eq!(served.data, json!({"id": "o1", "status": "open"}));
}

/// A table that keeps its document is captured as the document: what it lacks is reported
/// without blaming a row.
#[test]
fn a_captured_document_lacking_a_selected_field_reports_it_without_a_table() {
    let planned = captured_plan(true, "id customer { name }");
    let served = planned.deliver(&row(&json!({"id": "o1"})), true).unwrap();
    let said = messages(&served);
    assert_eq!(said.len(), 1, "{said:?}");
    assert!(
        said[0].contains("`Order.customer`") && !said[0].contains("tb_order"),
        "{said:?}"
    );
}

#[test]
fn an_aliased_field_a_captured_row_lacks_is_reported_at_its_response_key() {
    let planned = captured_plan(false, "id buyer: customer { name }");
    let served = planned.deliver(&row(&captured_row()), true).unwrap();
    assert_eq!(served.data, json!({"id": "o1", "buyer": null}));
    assert_eq!(served.errors[0]["path"], json!(["orderChanged", "buyer"]));
}

/// An event's `ID` is completed as a query's is (§ 3.5.5): a string as stored, an integer
/// as its decimal text, anything else a field error at its path.
#[test]
fn an_event_id_is_served_as_a_string() {
    let planned = captured_plan(false, "id quantity");
    for (id, served) in [
        (json!("o1"), Some(json!("o1"))),
        (json!(5), Some(json!("5"))),
        (json!(12_345_678_901_234_567_890_u64), Some(json!("12345678901234567890"))),
        (json!(1.5), None),
        (json!(true), None),
        (json!({"a": 1}), None),
    ] {
        let delivered = planned.deliver(&row(&json!({"id": id, "quantity": 1})), false).unwrap();
        if let Some(served) = served {
            assert_eq!(delivered.data["id"], served, "{id}");
            assert_eq!(delivered.errors, Vec::<serde_json::Value>::new(), "{id}");
        } else {
            assert_eq!(delivered.errors.len(), 1, "{id}: {:?}", delivered.errors);
            assert_eq!(delivered.errors[0]["path"], json!(["orderChanged", "id"]), "{id}");
        }
    }
}

/// `Order { id customer: Customer { id name } }` and `orderCreated: Order`.
fn schema_with_customer() -> CompiledSchema {
    let mut schema = CompiledSchema::new();
    schema.types.push(TypeDefinition {
        fields: vec![
            FieldDefinition::new("id", FieldType::Id),
            FieldDefinition::nullable("customer", FieldType::Object("Customer".into())),
        ],
        ..TypeDefinition::new("Order", "v_order")
    });
    schema.types.push(TypeDefinition {
        fields: vec![
            FieldDefinition::new("id", FieldType::Id),
            FieldDefinition::new("name", FieldType::String),
        ],
        ..TypeDefinition::new("Customer", "v_customer")
    });
    schema.subscriptions.push(SubscriptionDefinition::new("orderCreated", "Order"));
    schema.build_indexes();
    schema
}

#[test]
fn an_event_merges_a_key_selected_again_in_an_inline_fragment() {
    let exec = executor(schema_with_customer(), RuntimeConfig::default());
    let event = json!({"id": "o1", "customer": {"id": "c1", "name": "Ada"}});
    for query in [
        "subscription { orderCreated { customer { id name } } }",
        "subscription { orderCreated { customer { id } ... on Order { customer { name } } } }",
    ] {
        let plan = plan(&exec, query, &json!({}), None)
            .map_err(|e| format!("{query}: {e:?}"))
            .unwrap();
        assert_eq!(
            plan.deliver(&row(&event), false).map(|s| s.data),
            Some(json!({"customer": {"id": "c1", "name": "Ada"}})),
            "{query}"
        );
    }
}

#[test]
fn an_event_honours_skip_and_include_inside_a_fragment_read_into_its_set() {
    let exec = executor(schema_with_customer(), RuntimeConfig::default());
    let event = json!({"id": "o1", "customer": {"id": "c1", "name": "Ada"}});
    let both = json!({"customer": {"id": "c1", "name": "Ada"}});
    let id_only = json!({"customer": {"id": "c1"}});
    for (query, when_true, when_false) in [
        (
            "subscription($v: Boolean!) { orderCreated { customer { id } \
             ... on Order @include(if: $v) { customer { name } } } }",
            &both,
            &id_only,
        ),
        (
            "subscription($v: Boolean!) { orderCreated { customer { id } \
             ... on Order { customer { name @skip(if: $v) } } } }",
            &id_only,
            &both,
        ),
    ] {
        for (v, expected) in [(true, when_true), (false, when_false)] {
            let plan = plan(&exec, query, &json!({ "v": v }), None)
                .map_err(|e| format!("{query} v={v}: {e:?}"))
                .unwrap();
            assert_eq!(
                plan.deliver(&row(&event), false).map(|s| s.data).as_ref(),
                Some(expected),
                "{query} v={v}"
            );
        }
    }
}

/// A named fragment spread applies only where its type condition holds: on an event whose
/// `party` is an `Org`, a spread of a fragment on `Person` selects nothing, as the same
/// fragment written inline does, and one on `Org` selects its fields.
#[test]
fn a_named_spread_on_one_member_answers_nothing_on_another_in_an_event() {
    let mut schema = schema();
    schema.types[0]
        .fields
        .push(FieldDefinition::nullable("party", FieldType::Union("Party".to_string())));
    for name in ["Org", "Person"] {
        let mut member = TypeDefinition::new(name, "v_party");
        member.fields = vec![FieldDefinition::new("name", FieldType::String)];
        schema.types.push(member);
    }
    schema.unions.push(
        crate::schema::UnionDefinition::new("Party")
            .with_members(vec!["Org".to_string(), "Person".to_string()]),
    );
    schema.build_indexes();
    let exec = executor(schema, RuntimeConfig::default());
    let event = json!({"id": "o1", "party": {"__typename": "Org", "name": "o"}});
    let party = |document: &str| {
        let data = plan(&exec, document, &json!({}), None)
            .unwrap()
            .deliver(&row(&event), false)
            .unwrap()
            .data;
        data["party"].clone()
    };
    for document in [
        "subscription { orderCreated { party { ... on Person { name } } } }",
        "subscription { orderCreated { party { ...P } } } fragment P on Person { name }",
    ] {
        assert_eq!(party(document), json!({}), "{document}");
    }
    for document in [
        "subscription { orderCreated { party { ... on Org { name } } } }",
        "subscription { orderCreated { party { ...O } } } fragment O on Org { name }",
    ] {
        assert_eq!(party(document), json!({"name": "o"}), "{document}");
    }
}

/// [`schema`], declaring an enriched-identity consumer: a query injecting an enriched field.
fn schema_with_enrichment_consumer() -> CompiledSchema {
    let mut schema = schema();
    let mut orders = crate::schema::QueryDefinition::new("orders", "Order");
    orders.inject_params.insert(
        "tenant_id".to_string(),
        crate::schema::InjectedParamSource::Enrichment("org_id".to_string()),
    );
    schema.queries.push(orders);
    schema.build_indexes();
    schema
}

/// A subscriber planned with an identity no transport resolved is refused, as every other
/// executor entry point refuses one, when the schema consumes the enriched identity.
#[test]
fn an_unresolved_subscriber_is_refused_when_the_schema_consumes_enrichment() {
    let exec = executor(schema_with_enrichment_consumer(), RuntimeConfig::default());
    let err =
        plan(&exec, "subscription { orderCreated { id } }", &json!({}), Some(&principal(&[])))
            .unwrap_err();
    assert!(matches!(err, FraiseQLError::Authorization { .. }), "{err:?}");
    assert!(err.to_string().contains("Identity was not resolved"), "{err}");
}

/// The positive twin: a resolved subscriber plans under the same schema.
#[test]
fn a_resolved_subscriber_plans_when_the_schema_consumes_enrichment() {
    let exec = executor(schema_with_enrichment_consumer(), RuntimeConfig::default());
    let mut subscriber = principal(&[]);
    subscriber.mark_enrichment(crate::security::EnrichmentMark::Resolved);
    plan(&exec, "subscription { orderCreated { id } }", &json!({}), Some(&subscriber))
        .expect("a resolved subscriber plans");
}

// ── A subscriber is served its own read of the row an event names ──

/// `schema()` with the session variable `app.sub` set from the principal's `sub`.
fn session_schema() -> CompiledSchema {
    let mut schema = schema();
    schema.session_variables.variables.push(crate::schema::SessionVariableMapping {
        name:   "app.sub".to_string(),
        source: crate::schema::SessionVariableSource::Jwt {
            claim: "sub".to_string(),
        },
    });
    schema
}

/// A store holding `rows`, read by `id`, and the executor over it.
fn reading_store(rows: &[serde_json::Value]) -> (Executor, Arc<CapturingMockAdapter>) {
    let rows = rows.iter().cloned().map(crate::db::types::JsonbValue::new).collect();
    let adapter = Arc::new(CapturingMockAdapter::new(rows).answering_by_id());
    let exec = Executor::with_config(session_schema(), adapter.clone(), RuntimeConfig::default());
    (exec, adapter)
}

fn reads_made(adapter: &CapturingMockAdapter) -> Vec<Vec<(String, String)>> {
    adapter.projected_session_vars.lock().unwrap().clone()
}

fn change(entity_id: &str, deleted: bool) -> super::Change<'_> {
    super::Change {
        event_id: entity_id,
        entity_id,
        deleted,
        captured: false,
    }
}

#[tokio::test]
async fn an_event_is_served_from_the_subscribers_read_not_the_writes_document() {
    use crate::runtime::subscription::{
        SubscriptionEvent, SubscriptionManager, SubscriptionOperation,
    };
    let (exec, adapter) = reading_store(&[json!({"id": "o1", "note": "as the reader reads it"})]);
    let analyst = principal(&["analyst"]);
    let planned =
        plan(&exec, "subscription { orderCreated { id note } }", &json!({}), Some(&analyst))
            .unwrap();
    let manager = SubscriptionManager::new(Arc::new(session_schema()));
    let mut rx = manager.receiver();
    manager
        .subscribe_planned(Arc::new(planned), json!({}), json!({}), "c1", vec![])
        .unwrap();
    manager.publish_event(SubscriptionEvent::new(
        "Order",
        "o1",
        SubscriptionOperation::Update,
        json!({"id": "o1", "note": "as the writer wrote it"}),
    ));

    let payload = served(&manager, &mut rx).await.unwrap();
    assert_eq!(payload.data, json!({"id": "o1", "note": "as the reader reads it"}));
    assert_eq!(payload.event.data, payload.data, "the event a seam serialises");
    assert_eq!(
        reads_made(&adapter),
        vec![vec![("app.sub".to_string(), "user-1".to_string())]],
        "one read, in the subscriber's session"
    );
}

#[tokio::test]
async fn the_payload_publish_leaves_pending_carries_no_document_of_the_write() {
    use crate::runtime::subscription::{
        SubscriptionEvent, SubscriptionManager, SubscriptionOperation,
    };
    let (exec, _) = reading_store(&[]);
    let planned = plan(&exec, "subscription { orderCreated { id } }", &json!({}), None).unwrap();
    let manager = SubscriptionManager::new(Arc::new(session_schema()));
    let mut rx = manager.receiver();
    manager
        .subscribe_planned(Arc::new(planned), json!({}), json!({}), "c1", vec![])
        .unwrap();
    let mut event = SubscriptionEvent::new("Order", "o1", SubscriptionOperation::Update, event());
    event.old_data = Some(event.data.clone());
    manager.publish_event(event);

    let pending = rx.try_recv().unwrap();
    assert!(pending.pending);
    assert_eq!((pending.data, pending.event.data), (json!(null), json!(null)));
    assert_eq!(pending.event.old_data, None);
}

#[tokio::test]
async fn a_row_the_subscribers_read_does_not_return_is_not_delivered() {
    let (exec, _) = reading_store(&[]);
    let planned =
        plan(&exec, "subscription { orderCreated { id } }", &json!({}), Some(&principal(&[])))
            .unwrap();
    let served = planned
        .serve_change(
            change("o1", false),
            &mut super::DeliveredRows::default(),
            &mut super::SubscriberReads::default(),
            |_| true,
        )
        .await
        .unwrap();
    assert_eq!(served, None);
}

#[tokio::test]
async fn a_delete_is_served_only_for_a_row_this_subscription_was_delivered_as_it_read_it() {
    let (exec, adapter) = reading_store(&[json!({"id": "o1"})]);
    let planned =
        plan(&exec, "subscription { orderCreated { id } }", &json!({}), Some(&principal(&[])))
            .unwrap();
    let mut delivered = super::DeliveredRows::default();
    let mut reads = super::SubscriberReads::default();

    let never = planned.serve_change(change("o9", true), &mut delivered, &mut reads, |_| true);
    assert_eq!(never.await.unwrap(), None, "a row this subscription was never delivered");
    assert!(reads_made(&adapter).is_empty(), "a delete reads nothing");

    let created = planned.serve_change(change("o1", false), &mut delivered, &mut reads, |_| true);
    assert_eq!(created.await.unwrap().map(|s| s.data), Some(json!({"id": "o1"})));
    let deleted = planned.serve_change(change("o1", true), &mut delivered, &mut reads, |_| true);
    assert_eq!(deleted.await.unwrap().map(|s| s.data), Some(json!({"id": "o1"})));
    let again = planned.serve_change(change("o1", true), &mut delivered, &mut reads, |_| true);
    assert_eq!(again.await.unwrap(), None, "a row is deleted once");
}

#[tokio::test]
async fn a_delete_of_a_row_past_the_bound_is_not_delivered() {
    let rows: Vec<serde_json::Value> = (0..=super::DELIVERED_ROWS_BOUND)
        .map(|i| json!({"id": format!("o{i}")}))
        .collect();
    let (exec, _) = reading_store(&rows);
    let planned =
        plan(&exec, "subscription { orderCreated { id } }", &json!({}), Some(&principal(&[])))
            .unwrap();
    let mut delivered = super::DeliveredRows::default();
    let mut reads = super::SubscriberReads::default();
    for i in 0..=super::DELIVERED_ROWS_BOUND {
        let id = format!("o{i}");
        let served = planned.serve_change(change(&id, false), &mut delivered, &mut reads, |_| true);
        assert!(served.await.unwrap().is_some());
    }
    let oldest = planned.serve_change(change("o0", true), &mut delivered, &mut reads, |_| true);
    assert_eq!(oldest.await.unwrap(), None, "forgotten past the bound: not delivered");
    let newest = format!("o{}", super::DELIVERED_ROWS_BOUND);
    let kept = planned.serve_change(change(&newest, true), &mut delivered, &mut reads, |_| true);
    assert!(kept.await.unwrap().is_some(), "within the bound: delivered");
}

#[tokio::test]
async fn one_event_is_read_once_per_reader_and_never_shared_between_readers() {
    let (exec, adapter) = reading_store(&[json!({"id": "o1"})]);
    let query = "subscription { orderCreated { id } }";
    let alice = SecurityContext {
        user_id: "alice".into(),
        ..principal(&[])
    };
    let carol = SecurityContext {
        user_id: "carol".into(),
        ..principal(&[])
    };
    let plans = [
        plan(&exec, query, &json!({}), Some(&alice)).unwrap(),
        plan(&exec, query, &json!({}), Some(&alice)).unwrap(),
        plan(&exec, query, &json!({}), Some(&carol)).unwrap(),
    ];
    let mut reads = super::SubscriberReads::default();
    for planned in &plans {
        let served = planned
            .serve_change(
                change("o1", false),
                &mut super::DeliveredRows::default(),
                &mut reads,
                |_| true,
            )
            .await
            .unwrap();
        assert!(served.is_some());
    }
    let sub = |who: &str| vec![("app.sub".to_string(), who.to_string())];
    assert_eq!(reads_made(&adapter), vec![sub("alice"), sub("carol")]);
}

#[tokio::test]
async fn a_delete_of_a_row_past_the_byte_bound_is_not_delivered() {
    // Four rows of a third of the byte bound each: remembering the fourth forgets the first.
    let filler = "x".repeat(super::DELIVERED_ROWS_BYTES / 3);
    let rows: Vec<serde_json::Value> =
        (0..4).map(|i| json!({"id": format!("o{i}"), "note": filler})).collect();
    let (exec, _) = reading_store(&rows);
    let planned =
        plan(&exec, "subscription { orderCreated { id } }", &json!({}), Some(&principal(&[])))
            .unwrap();
    let mut delivered = super::DeliveredRows::default();
    let mut reads = super::SubscriberReads::default();
    for i in 0..4 {
        let id = format!("o{i}");
        let served = planned.serve_change(change(&id, false), &mut delivered, &mut reads, |_| true);
        assert!(served.await.unwrap().is_some());
    }
    let oldest = planned.serve_change(change("o0", true), &mut delivered, &mut reads, |_| true);
    assert_eq!(oldest.await.unwrap(), None, "forgotten past the byte bound: not delivered");
    let newest = planned.serve_change(change("o3", true), &mut delivered, &mut reads, |_| true);
    assert!(newest.await.unwrap().is_some(), "within the byte bound: delivered");
}

/// One change to row `entity_id`, named `event_id` across its subscribers.
fn change_of<'a>(event_id: &'a str, entity_id: &'a str) -> super::Change<'a> {
    super::Change {
        event_id,
        entity_id,
        deleted: false,
        captured: false,
    }
}

/// An analyst's subscription to `Order { id note }`, its read of `o1` returning `note`.
fn reading_o1(note: &str) -> (Executor, super::SubscriptionPlan) {
    let (exec, _) = reading_store(&[json!({"id": "o1", "note": note})]);
    // `note` is the analyst's to read in this schema.
    let analyst = principal(&["analyst"]);
    let planned =
        plan(&exec, "subscription { orderCreated { id note } }", &json!({}), Some(&analyst))
            .unwrap();
    (exec, planned)
}

/// What each change in `changes` serves, in turn, through one subscription's record of the
/// rows it was delivered: `(event, the plan reading the row's state then)`.
async fn served_in_turn(
    changes: &[(&str, &super::SubscriptionPlan)],
) -> Vec<Option<serde_json::Value>> {
    let mut delivered = super::DeliveredRows::default();
    let mut out = Vec::new();
    for (event_id, planned) in changes {
        let served = planned
            .serve_change(
                change_of(event_id, "o1"),
                &mut delivered,
                &mut super::SubscriberReads::default(),
                |_| true,
            )
            .await
            .unwrap();
        out.push(served.map(|s| s.data));
    }
    out
}

#[tokio::test]
async fn a_change_read_as_the_state_last_delivered_for_its_row_is_not_delivered_again() {
    // Two writes to o1 land before either change is served, so both reads return the
    // second write's state: it is sent once.
    let (_exec, current) = reading_o1("second");
    let served = served_in_turn(&[("e1", &current), ("e2", &current)]).await;
    assert_eq!(served, vec![Some(json!({"id": "o1", "note": "second"})), None]);
}

#[tokio::test]
async fn a_change_read_as_a_new_state_is_delivered_and_an_earlier_state_again_is_too() {
    // Only a repeat of the state last delivered for the row is held back: a state the row
    // returns to after another is a change the subscriber has not been sent.
    let (_a, first) = reading_o1("first");
    let (_b, second) = reading_o1("second");
    let served = served_in_turn(&[
        ("e1", &first),
        ("e2", &second),
        ("e3", &second),
        ("e4", &first),
    ])
    .await;
    assert_eq!(
        served,
        vec![
            Some(json!({"id": "o1", "note": "first"})),
            Some(json!({"id": "o1", "note": "second"})),
            None,
            Some(json!({"id": "o1", "note": "first"})),
        ]
    );
}

#[tokio::test]
async fn a_row_deleted_and_written_again_as_it_was_is_delivered() {
    let (_exec, planned) = reading_o1("same");
    let mut delivered = super::DeliveredRows::default();
    let steps = [
        change_of("e1", "o1"),
        change("o1", true),
        change_of("e3", "o1"),
    ];
    let mut served = Vec::new();
    for step in steps {
        let out = planned
            .serve_change(step, &mut delivered, &mut super::SubscriberReads::default(), |_| true)
            .await
            .unwrap();
        served.push(out.is_some());
    }
    assert_eq!(served, vec![true, true, true], "created, deleted, created again");
}

#[tokio::test]
async fn past_the_bound_a_state_already_delivered_may_be_sent_again() {
    // The record of delivered rows is bounded: a row it has forgotten is sent its state
    // again. A repeat, never a loss.
    let rows: Vec<serde_json::Value> = (0..=super::DELIVERED_ROWS_BOUND)
        .map(|i| json!({"id": format!("o{i}")}))
        .collect();
    let (exec, _) = reading_store(&rows);
    let planned =
        plan(&exec, "subscription { orderCreated { id } }", &json!({}), Some(&principal(&[])))
            .unwrap();
    let mut delivered = super::DeliveredRows::default();
    for i in 0..=super::DELIVERED_ROWS_BOUND {
        let id = format!("o{i}");
        let event = format!("e{i}");
        let served = planned
            .serve_change(
                change_of(&event, &id),
                &mut delivered,
                &mut super::SubscriberReads::default(),
                |_| true,
            )
            .await
            .unwrap();
        assert!(served.is_some(), "{id}");
    }
    let newest = format!("o{}", super::DELIVERED_ROWS_BOUND);
    let held = planned
        .serve_change(
            change_of("again-newest", &newest),
            &mut delivered,
            &mut super::SubscriberReads::default(),
            |_| true,
        )
        .await
        .unwrap();
    assert_eq!(held, None, "within the bound: not sent twice");
    let forgotten = planned
        .serve_change(
            change_of("again-o0", "o0"),
            &mut delivered,
            &mut super::SubscriberReads::default(),
            |_| true,
        )
        .await
        .unwrap();
    assert_eq!(
        forgotten.map(|s| s.data),
        Some(json!({"id": "o0"})),
        "past the bound: sent again"
    );
}
