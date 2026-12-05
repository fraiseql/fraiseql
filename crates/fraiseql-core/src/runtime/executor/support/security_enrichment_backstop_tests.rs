#![allow(clippy::unwrap_used)] // Reason: test code, panics are acceptable

use super::enforce_enrichment_resolved;
use crate::{
    schema::{CompiledSchema, InjectedParamSource, SessionVariableMapping, SessionVariableSource},
    security::{EnrichmentMark, SecurityContext},
};

fn principal() -> SecurityContext {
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

/// A schema that reads enriched identity through a **session variable**.
fn schema_with_session_variable_consumer() -> CompiledSchema {
    let mut schema = CompiledSchema::default();
    schema.session_variables.variables.push(SessionVariableMapping {
        name:   "app.actor_id".to_string(),
        source: SessionVariableSource::Enrichment {
            field: "actor_id".to_string(),
        },
    });
    schema
}

/// A schema that reads enriched identity through an **inject param** instead.
///
/// Both declaration sites, because a scan that covered one would let the other
/// deployment through the backstop entirely — and they are separate loops.
fn schema_with_inject_param_consumer() -> CompiledSchema {
    let mut schema = CompiledSchema::default();
    let mut query = crate::schema::QueryDefinition::new("orders", "Order");
    query
        .inject_params
        .insert("actor".to_string(), InjectedParamSource::Enrichment("actor_id".to_string()));
    schema.queries.push(query);
    schema
}

#[test]
fn an_unresolved_principal_is_refused() {
    // The case this guard exists for: a transport that builds a principal and
    // dispatches it without resolving. REST, MCP and gRPC each did, and the
    // Flight server in `fraiseql-arrow` still cannot reach the resolver at all.
    for schema in [
        schema_with_session_variable_consumer(),
        schema_with_inject_param_consumer(),
    ] {
        assert!(
            enforce_enrichment_resolved(&schema, Some(&principal())).is_err(),
            "a principal carrying no enrichment mark must not execute against a schema \
                 that reads enriched identity"
        );
    }
}

/// The readers the predicate once left out: a type's inject param (federation
/// entity resolution), a fact table's (its aggregate roots) and a subscription
/// policy's identity field. Each reads the enriched identity, so an unresolved
/// principal is refused here, naming the cause, rather than by the reader.
#[test]
fn an_unresolved_principal_is_refused_for_every_reader_kind() {
    let mut type_inject = CompiledSchema::default();
    let mut order = crate::schema::TypeDefinition::new("Order", "v_order");
    order
        .inject_params
        .insert("tenant_id".to_string(), InjectedParamSource::Enrichment("tenant".to_string()));
    type_inject.types.push(order);

    let mut fact_inject = CompiledSchema::default();
    let table = serde_json::from_value(serde_json::json!({
        "table_name": "tf_sales",
        "measures": [{"name": "revenue", "sql_type": "Decimal", "nullable": false}],
        "dimensions": {"name": "data", "paths": []},
        "denormalized_filters": [{"name": "author_id", "sql_type": "Text", "indexed": true}],
        "inject_params": {"author_id": {"source": "enrichment", "claim": "author_ref"}}
    }))
    .unwrap();
    fact_inject.fact_tables.insert("tf_sales".to_string(), table);

    let mut policy = CompiledSchema::default();
    policy.types.push(
        crate::schema::TypeDefinition::new("Order", "v_order").with_subscription_policy(
            crate::schema::SubscriptionPolicy {
                owner_path:     "$.owner_id".to_string(),
                identity_field: "user_id".to_string(),
                bypass_roles:   vec![],
            },
        ),
    );

    for (kind, schema) in [
        ("type inject", type_inject),
        ("fact-table inject", fact_inject),
        ("policy", policy),
    ] {
        let refused = enforce_enrichment_resolved(&schema, Some(&principal()));
        assert!(
            refused.as_ref().is_err_and(|e| e.to_string().contains("not resolved")),
            "{kind}: {refused:?}"
        );
    }
}

#[test]
fn a_resolved_principal_proceeds() {
    // The positive twin. Without it a guard that refused everything would satisfy
    // every refusal case in this module.
    let mut ctx = principal();
    ctx.mark_enrichment(EnrichmentMark::Resolved);

    assert!(
        enforce_enrichment_resolved(&schema_with_session_variable_consumer(), Some(&ctx)).is_ok(),
        "a principal that passed a transport's seam must execute"
    );
}

#[test]
fn a_system_job_is_exempt() {
    // The server acting as itself has no subject a resolver could look up, so a
    // scheduled Source must keep running against an enrichment-declaring schema.
    let ctx = SecurityContext::system_job("ingest", "req-1", vec![], vec![], None);

    assert_eq!(ctx.enrichment_mark(), Some(EnrichmentMark::Exempt));
    assert!(
        enforce_enrichment_resolved(&schema_with_session_variable_consumer(), Some(&ctx)).is_ok(),
        "a system job must not be refused by a gate about resolving request subjects"
    );
}

#[test]
fn an_anonymous_request_is_not_this_gates_business() {
    assert!(
        enforce_enrichment_resolved(&schema_with_session_variable_consumer(), None).is_ok(),
        "there is no subject to resolve, so there is nothing to refuse here — the \
             operation's own inject/session-variable requirements still apply downstream"
    );
}

#[test]
fn a_schema_that_reads_no_enriched_field_admits_an_unmarked_principal() {
    // The over-refusal case. Every deployment that does not use enriched identity
    // dispatches unmarked principals — including every fixture in this repo — so a
    // guard keyed on the principal alone would refuse the entire test suite.
    assert!(
        enforce_enrichment_resolved(&CompiledSchema::default(), Some(&principal())).is_ok(),
        "a schema declaring no enrichment consumer must be unaffected by this guard"
    );
}
