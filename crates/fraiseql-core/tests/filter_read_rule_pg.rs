//! A field the caller cannot select cannot be filtered on, executed against PostgreSQL.
//!
//! `User.ledger` reaches `Ledger`. Selecting it applies `Ledger`'s read rule, among it the
//! role its own read query requires and that query's actor types. A `where` that walks
//! through `ledger` applies the same rule, so a caller refused the selection is refused the
//! filter, as an authorization error. A caller the rule admits is served the filter. Each
//! schema is loaded the way the server loads one (`CompiledSchema::from_json`), which
//! refuses a role-gated type under a field of a type not gated the same way, so the rule's
//! type-role arm is reached at the root, not here.
//!
//! Self-skips when no `DATABASE_URL` is set, so it is inert in the database-free `test` leg
//! and runs in the Dagger `integration: postgres` leg (`--test '*'`).
//!
//! **Execution engine:** `PostgreSQL` · **Infrastructure:** `DATABASE_URL` ·
//! **Parallelism:** creates and drops its own `frr_*` fixtures → run `--test-threads=1`.
#![allow(clippy::unwrap_used, clippy::panic, clippy::print_stderr)] // Reason: test code — panics and skip diagnostics are acceptable

use std::{collections::HashMap, sync::Arc};

use fraiseql_core::{
    db::{postgres::PostgresAdapter, traits::DatabaseAdapter},
    error::FraiseQLError,
    runtime::Executor,
    schema::CompiledSchema,
    security::{ActorType, SecurityContext},
};
use serde_json::{Value, json};

const USERS: &str = "v_frr_user";
const LEDGERS: &str = "v_frr_ledger";

/// The rule `Ledger`'s read is held to, one arm each.
#[derive(Clone, Copy, Debug)]
enum Rule {
    /// Its own read query requires a role.
    QueryRole,
    /// Its own read query admits only some actor types.
    QueryActor,
}

fn schema(rule: Rule) -> CompiledSchema {
    let ledger = json!({
        "name": "Ledger",
        "sql_source": LEDGERS,
        "fields": [{ "name": "id", "field_type": "ID" }, { "name": "total", "field_type": "Int" }]
    });
    let users = json!({
        "name": "users", "return_type": "User", "returns_list": true, "sql_source": USERS,
        "auto_params": { "has_where": true }
    });
    let mut ledgers = json!({
        "name": "ledgers", "return_type": "Ledger", "returns_list": true, "sql_source": LEDGERS
    });
    match rule {
        Rule::QueryRole => ledgers["requires_role"] = json!("auditor"),
        Rule::QueryActor => ledgers["requires_actor"] = json!(["service_account"]),
    }
    let document = json!({
        "types": [
            {
                "name": "User",
                "sql_source": USERS,
                "fields": [
                    { "name": "id", "field_type": "ID" },
                    { "name": "ledger", "field_type": { "Object": "Ledger" }, "nullable": true }
                ]
            },
            ledger
        ],
        "queries": [users, ledgers]
    });
    CompiledSchema::from_json(&document.to_string(), false).unwrap()
}

async fn executor(rule: Rule) -> Option<Executor> {
    let url = fraiseql_test_support::try_database_url()?;
    let adapter = PostgresAdapter::new(&url).await.unwrap();
    for ddl in [
        format!("DROP TABLE IF EXISTS {USERS}, {LEDGERS}"),
        format!("CREATE TABLE {USERS} (data jsonb)"),
        format!(
            r#"INSERT INTO {USERS} VALUES
               ('{{"id": "1", "ledger": {{"id": "9", "total": 5, "__typename": "Ledger"}}}}'),
               ('{{"id": "2", "ledger": {{"id": "8", "total": 7, "__typename": "Ledger"}}}}')"#
        ),
        format!("CREATE TABLE {LEDGERS} (data jsonb)"),
    ] {
        let _: Vec<HashMap<String, Value>> = adapter.execute_raw_query(&ddl).await.unwrap();
    }
    Some(Executor::new(schema(rule), Arc::new(adapter)))
}

fn principal(roles: &[&str], actor: ActorType) -> SecurityContext {
    SecurityContext {
        user_id:          "user-1".into(),
        roles:            roles.iter().map(ToString::to_string).collect(),
        tenant_id:        None,
        scopes:           vec![],
        attributes:       HashMap::new(),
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
    .with_actor_type(actor)
}

/// The callers `rule` refuses, and one it admits.
fn callers(rule: Rule) -> (Vec<Option<SecurityContext>>, SecurityContext) {
    let refused = match rule {
        Rule::QueryRole => principal(&[], ActorType::HumanUser),
        Rule::QueryActor => principal(&["auditor"], ActorType::HumanUser),
    };
    let admitted = match rule {
        Rule::QueryRole => principal(&["auditor"], ActorType::HumanUser),
        Rule::QueryActor => principal(&[], ActorType::ServiceAccount),
    };
    (vec![None, Some(refused)], admitted)
}

async fn run(
    executor: &Executor,
    document: &str,
    caller: Option<&SecurityContext>,
) -> fraiseql_core::error::Result<Value> {
    match caller {
        None => executor.execute(document, None).await,
        Some(caller) => {
            executor
                .execute_with_security(
                    document,
                    None,
                    &fraiseql_core::security::AdmittedCaller::for_test(caller.clone()),
                )
                .await
        },
    }
}

const RULES: [Rule; 2] = [Rule::QueryRole, Rule::QueryActor];

const FILTERS: [&str; 2] = [
    "{ users(where: {ledger: {total: {eq: 5}}}) { id } }",
    "{ users(where: {ledger: {total: {gt: 6}}}) { id } }",
];

/// A caller refused selecting `ledger` is refused filtering through it, as an authorization
/// error, whichever arm of the rule refuses it.
#[tokio::test]
async fn a_field_the_caller_cannot_select_cannot_be_filtered_on() {
    for rule in RULES {
        let Some(executor) = executor(rule).await else {
            eprintln!("SKIP: no PostgreSQL (set DATABASE_URL)");
            return;
        };
        let (refused, _) = callers(rule);
        for caller in &refused {
            for filter in FILTERS {
                let answer = run(&executor, filter, caller.as_ref()).await;
                match answer {
                    Err(FraiseQLError::Authorization {
                        message, action, ..
                    }) => {
                        assert!(
                            message.contains("'User.ledger' cannot be used to filter by"),
                            "{rule:?} {filter}: {message}"
                        );
                        assert_eq!(action.as_deref(), Some("read"), "{rule:?} {filter}");
                    },
                    other => panic!(
                        "{rule:?} {filter} {:?}: {other:?}",
                        caller.as_ref().map(|c| &c.roles)
                    ),
                }
            }
            // The selection the filter is held to the rule of.
            let selection =
                run(&executor, "{ users { id ledger { __typename } } }", caller.as_ref())
                    .await
                    .expect_err("the selection is refused");
            assert!(
                matches!(selection, FraiseQLError::Authorization { .. }),
                "{rule:?}: {selection:?}"
            );
        }
    }
}

/// A caller the rule admits is served the filter, row for row.
#[tokio::test]
async fn a_caller_who_may_select_the_field_is_served_the_filter() {
    for rule in RULES {
        let Some(executor) = executor(rule).await else {
            eprintln!("SKIP: no PostgreSQL (set DATABASE_URL)");
            return;
        };
        let (_, admitted) = callers(rule);
        let served = [json!([{ "id": "1" }]), json!([{ "id": "2" }])];
        for (filter, users) in FILTERS.iter().zip(served) {
            let answer = run(&executor, filter, Some(&admitted)).await.unwrap();
            assert_eq!(answer, json!({ "data": { "users": users } }), "{rule:?} {filter}");
        }
    }
}

/// The suite's schemas load with no database.
#[test]
fn the_document_loads_without_a_database() {
    for rule in [Rule::QueryRole, Rule::QueryActor] {
        schema(rule);
    }
}
