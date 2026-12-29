#![allow(clippy::unwrap_used)] // Reason: test code, panics are acceptable

use std::sync::Arc;

use super::super::mutation::any_write_selections;
use crate::{
    error::FraiseQLError,
    runtime::{Executor, executor::test_support::MockAdapter},
    schema::{
        CompiledSchema, InjectedParamSource, MutationDefinition, QueryDefinition,
        SessionVariableMapping, SessionVariableSource, TypeDefinition,
    },
    security::{EnrichmentMark, SecurityContext},
};

/// A schema that reads enriched identity, with one query and one mutation so
/// every entry family has something to dispatch to.
fn schema() -> CompiledSchema {
    let mut schema = CompiledSchema::default();
    schema.session_variables.variables.push(SessionVariableMapping {
        name:   "app.actor_id".to_string(),
        source: SessionVariableSource::Enrichment {
            field: "actor_id".to_string(),
        },
    });

    let mut order = TypeDefinition::new("Order", "v_order");
    order.fields = vec![crate::schema::FieldDefinition::new(
        "id",
        crate::schema::FieldType::Id,
    )];
    schema.types.push(order);

    let mut query = QueryDefinition::new("orders", "Order");
    query.sql_source = Some("v_order".to_string());
    query.returns_list = true;
    schema.queries.push(query);

    let mut create = MutationDefinition::new("createOrder", "Order");
    create.sql_source = Some("fn_create_order".to_string());
    schema.mutations.push(create);

    schema.build_indexes();
    schema
}

fn executor() -> Executor {
    Executor::new(schema(), Arc::new(MockAdapter::new(vec![])))
}

/// A principal exactly as a transport that never resolved would produce it.
fn unresolved() -> SecurityContext {
    SecurityContext {
        user_id:          crate::types::UserId::new("user-1336"),
        roles:            vec![],
        tenant_id:        None,
        scopes:           vec![],
        attributes:       std::collections::HashMap::new(),
        request_id:       "req-1336".to_string(),
        ip_address:       None,
        authenticated_at: fraiseql_time::Timestamp::now(),
        expires_at:       fraiseql_time::Timestamp::now()
            + fraiseql_time::jiff::SignedDuration::from_hours(1),
        issuer:           None,
        audience:         None,
        email:            None,
        display_name:     None,
    }
}

fn resolved() -> SecurityContext {
    let mut ctx = unresolved();
    ctx.mark_enrichment(EnrichmentMark::Resolved);
    ctx
}

fn is_refusal(err: &FraiseQLError) -> bool {
    matches!(err, FraiseQLError::Authorization { .. })
}

#[tokio::test]
async fn the_graphql_document_entry_refuses_an_unresolved_principal() {
    // `execute_with_security` is how `fraiseql-arrow`'s Flight server reaches the
    // engine, from a crate that cannot see the resolver at all.
    let err = executor()
        .execute_with_security(
            "{ orders { id } }",
            None,
            &crate::security::AdmittedCaller::for_test(unresolved().clone()),
        )
        .await
        .expect_err("an unresolved principal must not execute");

    assert!(is_refusal(&err), "expected an authorization refusal, got: {err}");
}

/// The document entry consults the predicate for every reader kind, so a schema whose
/// only reader is a type's inject param (read by `_entities`), a fact table's (read by
/// its aggregate roots) or a subscription policy refuses an unresolved principal
/// before dispatch, naming the cause.
#[tokio::test]
async fn the_graphql_document_entry_refuses_for_every_reader_kind() {
    let reader_free = || {
        let mut schema = schema();
        schema.session_variables.variables.clear();
        schema
    };
    let mut type_inject = reader_free();
    type_inject.types[0]
        .inject_params
        .insert("tenant_id".to_string(), InjectedParamSource::Enrichment("tenant".to_string()));
    let mut fact_inject = reader_free();
    fact_inject.fact_tables.insert(
        "tf_sales".to_string(),
        serde_json::from_value(serde_json::json!({
            "table_name": "tf_sales",
            "measures": [{"name": "revenue", "sql_type": "Decimal", "nullable": false}],
            "dimensions": {"name": "data", "paths": []},
            "denormalized_filters": [{"name": "author_id", "sql_type": "Text", "indexed": true}],
            "inject_params": {"author_id": {"source": "enrichment", "claim": "author_ref"}}
        }))
        .unwrap(),
    );
    let mut policy = reader_free();
    policy.types[0].subscription_policy = Some(crate::schema::SubscriptionPolicy {
        owner_path:     "$.owner_id".to_string(),
        identity_field: "user_id".to_string(),
        bypass_roles:   vec![],
    });

    let control = Executor::new(reader_free(), Arc::new(MockAdapter::new(vec![])))
        .execute_with_security(
            "{ orders { id } }",
            None,
            &crate::security::AdmittedCaller::for_test(unresolved().clone()),
        )
        .await;
    assert!(
        control.as_ref().err().is_none_or(|e| !is_refusal(e)),
        "non-vacuity: the reader-free schema admits the principal; got: {control:?}"
    );
    for (kind, schema) in [
        ("type inject", type_inject),
        ("fact-table inject", fact_inject),
        ("policy", policy),
    ] {
        let err = Executor::new(schema, Arc::new(MockAdapter::new(vec![])))
            .execute_with_security(
                "{ orders { id } }",
                None,
                &crate::security::AdmittedCaller::for_test(unresolved().clone()),
            )
            .await
            .expect_err("an unresolved principal must not execute");
        assert!(
            is_refusal(&err) && err.to_string().contains("not resolved"),
            "{kind}: expected the backstop's refusal, got: {err}"
        );
    }
}

#[tokio::test]
async fn the_graphql_document_entry_admits_a_resolved_principal() {
    // The twin that keeps the case above honest: this query fails for its own
    // reasons against a mock adapter, but it must not fail as a *refusal*.
    let outcome = executor()
        .execute_with_security(
            "{ orders { id } }",
            None,
            &crate::security::AdmittedCaller::for_test(resolved().clone()),
        )
        .await;

    assert!(
        outcome.as_ref().err().is_none_or(|e| !is_refusal(e)),
        "a resolved principal must get past this guard; got: {outcome:?}"
    );
}

#[tokio::test]
async fn the_direct_read_entries_refuse_an_unresolved_principal() {
    // REST does not go through the GraphQL document path, so the guard has to be
    // at these entries too — the gap that let #808 and #739 ship.
    let executor = executor();
    // A real match, built the way REST builds one — route resolution first, then
    // the pre-resolved `QueryMatch` handed straight to the executor.
    let query_match = crate::runtime::QueryMatcher::new(schema())
        .match_query("{ orders { id } }", None)
        .expect("the fixture query matches");

    let read = executor
        .execute_query_direct(
            &query_match,
            None,
            Some(&crate::security::AdmittedCaller::for_test(unresolved().clone())),
            None,
        )
        .await;
    assert!(
        read.as_ref().err().is_some_and(is_refusal),
        "execute_query_direct must refuse; got: {read:?}"
    );

    let count = executor
        .count_rows(
            &query_match,
            None,
            Some(&crate::security::AdmittedCaller::for_test(unresolved().clone())),
        )
        .await;
    assert!(
        count.as_ref().err().is_some_and(is_refusal),
        "count_rows must refuse too — it is the second chokepoint every REST read \
             passes through, and a guard on one of the pair leaves the other open; \
             got: {count:?}"
    );
}

#[tokio::test]
async fn the_streaming_read_entry_refuses_an_unresolved_principal() {
    // Found by mutating the guard away: with only the two non-streaming read cases
    // above, this call site could be deleted and the suite stayed green. REST's
    // NDJSON/CSV/XLSX routes are the ones that reach it, and they carry exactly the
    // same principal the JSON route does.
    let executor = executor();
    let query_match = crate::runtime::QueryMatcher::new(schema())
        .match_query("{ orders { id } }", None)
        .expect("the fixture query matches");

    let stream = executor
        .stream_query_direct(
            query_match,
            None,
            Some(crate::security::AdmittedCaller::for_test(unresolved())),
        )
        .await;

    assert!(
        stream.as_ref().err().is_some_and(is_refusal),
        "stream_query_direct must refuse an unresolved principal too; got an Ok or a \
             non-authorization error"
    );
}

#[tokio::test]
async fn the_mutation_chokepoint_refuses_an_unresolved_principal() {
    let err = executor()
        .execute_mutation_as(
            "createOrder",
            None,
            Some(&crate::security::AdmittedCaller::for_test(unresolved().clone())),
            any_write_selections(),
        )
        .await
        .expect_err("an unresolved principal must not write");

    assert!(is_refusal(&err), "expected an authorization refusal, got: {err}");
}
/// The remaining direct-read entries: a capped REST read, a REST read composed with
/// embeds and counts, and gRPC's buffered and streamed row reads each enter the engine
/// below the GraphQL document path, so each refuses an unresolved principal itself.
#[tokio::test]
async fn the_bounded_composed_and_row_read_entries_refuse_an_unresolved_principal() {
    let executor = executor();
    let query_match = crate::runtime::QueryMatcher::new(schema())
        .match_query("{ orders { id } }", None)
        .expect("the fixture query matches");
    let principal = unresolved();

    let bounded = executor
        .execute_query_direct_bounded(
            &query_match,
            Some(&crate::security::AdmittedCaller::for_test(principal.clone())),
            10,
        )
        .await;
    assert!(
        bounded.as_ref().err().is_some_and(is_refusal),
        "execute_query_direct_bounded must refuse; got: {bounded:?}"
    );

    let composed = executor
        .execute_query_composed(
            &query_match,
            &[],
            &[],
            None,
            Some(&crate::security::AdmittedCaller::for_test(principal.clone())),
            None,
        )
        .await;
    assert!(
        composed.as_ref().err().is_some_and(is_refusal),
        "execute_query_composed must refuse; got: {composed:?}"
    );

    let row = executor
        .execute_row_read(
            &query_match,
            None,
            Some(&crate::security::AdmittedCaller::for_test(principal.clone())),
            &[],
            &executor.request_budget(),
        )
        .await;
    assert!(
        matches!(row, Err(ref e) if is_refusal(e)),
        "execute_row_read must refuse an unresolved principal"
    );

    let streamed = executor
        .stream_row_read(
            &query_match,
            None,
            Some(&crate::security::AdmittedCaller::for_test(principal.clone())),
            &[],
            &executor.request_budget(),
        )
        .await;
    assert!(
        matches!(streamed, Err(ref e) if is_refusal(e)),
        "stream_row_read must refuse an unresolved principal"
    );
}

/// The check an async submission asks before it stores work refuses a principal no
/// transport resolved, as running the operation would, and lets a resolved one past.
/// A query document, so no write's own check can answer for it.
#[test]
fn authorizing_an_operation_refuses_an_unresolved_principal() {
    let executor = executor();
    let refused = executor.authorize_operation("{ orders { id } }", None, Some(&unresolved()));
    assert!(
        refused.as_ref().err().is_some_and(is_refusal),
        "authorize_operation must refuse; got: {refused:?}"
    );
    let resolved = executor.authorize_operation("{ orders { id } }", None, Some(&resolved()));
    assert!(
        resolved.as_ref().err().is_none_or(|e| !is_refusal(e)),
        "a resolved principal must get past this guard; got: {resolved:?}"
    );
}
