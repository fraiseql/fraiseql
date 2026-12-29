//! A principal is refused an operation before it runs with the error running it refuses
//! with, and nothing is read to decide it: the adapter counts every read.

#![allow(clippy::unwrap_used, clippy::panic)] // Reason: test code, panics are acceptable

use std::{collections::HashMap, sync::Arc};

use fraiseql_test_utils::failing_adapter::FailingAdapter;
use serde_json::json;

use crate::{
    runtime::{Executor, RuntimeConfig},
    schema::CompiledSchema,
    security::{
        ActorType, AdmittedCaller, Authorizer, AuthzDecision, AuthzRequest, SecurityContext,
    },
};

/// `User.secret` behind `read:secret`; `ledger` and `purge` behind the `auditor` role;
/// `humans` and `humanRename` for a human user only; `rename` answers a `User`. A schema
/// with a `security` section, as one declaring a scope must be to load.
fn executor() -> Executor {
    executor_over(FailingAdapter::new())
}

/// [`executor`]'s schema over `adapter`.
fn executor_over(adapter: FailingAdapter) -> Executor {
    Executor::new(schema(), Arc::new(adapter))
}

/// [`executor`]'s schema over `adapter`, under `authorizer`.
fn authorized_over(adapter: FailingAdapter, authorizer: Arc<dyn Authorizer>) -> Executor {
    let config = RuntimeConfig {
        authorizer: Some(authorizer),
        ..RuntimeConfig::default()
    };
    Executor::with_config(schema(), Arc::new(adapter), config)
}

fn schema() -> CompiledSchema {
    let doc = json!({
        "types": [{"name": "User", "sql_source": "v_user", "fields": [
            {"name": "id", "field_type": "ID", "nullable": false},
            {"name": "secret", "field_type": "String", "requires_scope": "read:secret"}
        ]}],
        "queries": [
            {"name": "user", "return_type": "User", "sql_source": "v_user", "arguments": []},
            {"name": "ledger", "return_type": "User", "sql_source": "v_user",
             "requires_role": "auditor", "arguments": []},
            {"name": "humans", "return_type": "User", "sql_source": "v_user",
             "requires_actor": ["human_user"], "arguments": []}
        ],
        "mutations": [
            {"name": "rename", "return_type": "User", "sql_source": "fn_rename",
             "arguments": []},
            {"name": "purge", "return_type": "User", "sql_source": "fn_purge",
             "requires_role": "auditor", "arguments": []},
            {"name": "humanRename", "return_type": "User", "sql_source": "fn_rename",
             "requires_actor": ["human_user"], "arguments": []}
        ],
        "security": {}
    });
    let mut schema = CompiledSchema::from_json(&doc.to_string(), false).expect("fixture loads");
    schema.build_indexes();
    schema
}

/// A principal holding no role and no scope.
fn caller() -> SecurityContext {
    SecurityContext {
        user_id:          "user-1".into(),
        roles:            vec![],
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

/// Each gate kind refuses before running with the error running refuses with.
#[tokio::test]
async fn an_operation_is_refused_before_it_runs_as_running_it_is_refused() {
    let adapter = FailingAdapter::new();
    let executor = executor_over(adapter.clone());
    for document in [
        // A field the principal's scope does not grant, on a query root and on a payload.
        "{ user { id secret } }",
        "mutation { rename { id secret } }",
        // An operation behind a role the principal does not hold.
        "{ ledger { id } }",
        "mutation { purge { id } }",
    ] {
        let refused = executor.authorize_operation(document, None, Some(&caller()));
        assert_eq!(adapter.query_count(), 0, "{document}: deciding read nothing");
        let ran = executor
            .execute_with_security(document, None, &AdmittedCaller::for_test(caller()))
            .await;
        let (Err(refused), Err(ran)) = (refused, ran) else {
            panic!("{document}: not refused before it runs");
        };
        assert_eq!(refused.to_string(), ran.to_string(), "{document}");
    }
    assert_eq!(adapter.query_count(), 0, "no refused run read");
}

/// An operation for another kind of principal is refused before it runs, as running it
/// is refused.
#[tokio::test]
async fn an_operation_for_another_kind_of_principal_is_refused_before_it_runs() {
    let adapter = FailingAdapter::new();
    let executor = executor_over(adapter.clone());
    let agent = caller().with_actor_type(ActorType::AiAgent);
    for document in ["{ humans { id } }", "mutation { humanRename { id } }"] {
        let refused = executor.authorize_operation(document, None, Some(&agent));
        assert_eq!(adapter.query_count(), 0, "{document}: deciding read nothing");
        let ran = executor
            .execute_with_security(document, None, &AdmittedCaller::for_test(agent.clone()))
            .await;
        let (Err(refused), Err(ran)) = (refused, ran) else {
            panic!("{document}: not refused before it runs");
        };
        assert_eq!(refused.to_string(), ran.to_string(), "{document}");
    }
    assert_eq!(adapter.query_count(), 0, "no refused run read");
}

/// Refuses every operation.
struct DenyAll;
impl Authorizer for DenyAll {
    fn authorize(&self, _req: &AuthzRequest<'_>) -> crate::error::Result<AuthzDecision> {
        Ok(AuthzDecision::Deny {
            reason: "not this operation".into(),
        })
    }
}

/// Admits every operation.
struct AllowAll;
impl Authorizer for AllowAll {
    fn authorize(&self, _req: &AuthzRequest<'_>) -> crate::error::Result<AuthzDecision> {
        Ok(AuthzDecision::Allow)
    }
}

/// An operation the configured authorizer denies is refused before it runs, as a denial
/// and as running it is refused; under one that allows, the same operation is admitted.
#[tokio::test]
async fn an_operation_the_configured_authorizer_denies_is_refused_before_it_runs() {
    for document in ["{ user { id } }", "mutation { rename { id } }"] {
        let adapter = FailingAdapter::new();
        let denying = authorized_over(adapter.clone(), Arc::new(DenyAll));
        let refused = denying.authorize_operation(document, None, Some(&caller()));
        assert_eq!(adapter.query_count(), 0, "{document}: deciding read nothing");
        let ran = denying
            .execute_with_security(document, None, &AdmittedCaller::for_test(caller()))
            .await;
        assert_eq!(adapter.query_count(), 0, "{document}: the refused run read nothing");
        let (Err(refused), Err(ran)) = (refused, ran) else {
            panic!("{document}: not refused before it runs");
        };
        assert!(
            matches!(refused, crate::error::FraiseQLError::Authorization { .. }),
            "{document}: {refused:?}"
        );
        assert_eq!(refused.to_string(), ran.to_string(), "{document}");

        let allowing = authorized_over(FailingAdapter::new(), Arc::new(AllowAll));
        allowing
            .authorize_operation(document, None, Some(&caller()))
            .unwrap_or_else(|e| panic!("{document}: an allowing authorizer admits it: {e:?}"));
    }
}

/// A field the scope does not grant is refused as a denial.
#[test]
fn a_field_the_scope_does_not_grant_is_a_denial() {
    let refused = executor().authorize_operation("{ user { id secret } }", None, Some(&caller()));
    assert!(
        matches!(refused, Err(crate::error::FraiseQLError::Authorization { .. })),
        "{refused:?}"
    );
}

/// What the principal may run is admitted without a read, and running it reads.
#[tokio::test]
async fn an_operation_the_principal_may_run_is_admitted_without_a_read() {
    for document in ["{ user { id } }", "mutation { rename { id } }"] {
        let adapter = FailingAdapter::new();
        let executor = executor_over(adapter.clone());
        executor.authorize_operation(document, None, Some(&caller())).unwrap();
        assert_eq!(adapter.query_count(), 0, "{document}: admitting it read nothing");
        let ran = executor
            .execute_with_security(document, None, &AdmittedCaller::for_test(caller()))
            .await;
        assert!(adapter.query_count() > 0, "{document}: running it reads: {ran:?}");
    }
}
