//! The complexity score and the direct-read charge use the page size the runner applies.
//!
//! A relay connection pages by `first`, or by `last` when no `first` is given; a list root
//! by `limit`. For each written combination, the score's pagination multiplier is the page
//! the runner asks the database for, at a relay root and at a list root.

use super::*;
use crate::{graphql::RequestValidator, security::RequestBudget};

/// The score's pagination multiplier of `users(<arguments>)`, scored as the engine scores
/// it: the score over a root that writes them, against the same root over a page of one.
fn scored_page(arguments: &str, selection: &str, variables: Option<&serde_json::Value>) -> usize {
    let (schema, one) = if selection == CONNECTION {
        (relay_schema(|_| {}), "first: 1")
    } else {
        (plain_schema(), "limit: 1")
    };
    let shapes = std::sync::Arc::new(crate::graphql::list_shapes::ListShapes::of_schema(
        &schema,
        RuntimeConfig::default().max_page_size,
    ));
    let score = |document: &str| {
        RequestValidator::new(std::sync::Arc::clone(&shapes))
            .analyze_with_variables(document, variables)
            .expect("the document scores")
            .complexity
    };
    let declared = if variables.is_some() {
        "query ($n: Int) "
    } else {
        ""
    };
    let paged = score(&format!("{declared}{{ users({arguments}) {selection} }}"));
    let unit = score(&format!("{{ users({one}) {selection} }}"));
    (paged - 1) / (unit - 1)
}

/// The score of `{ users(<arguments>) LIST }` against the plain schema's shapes.
fn list_score(arguments: &str) -> usize {
    let shapes = crate::graphql::list_shapes::ListShapes::of_schema(
        &plain_schema(),
        RuntimeConfig::default().max_page_size,
    );
    RequestValidator::new(std::sync::Arc::new(shapes))
        .analyze(&format!("{{ users{arguments} {LIST} }}"))
        .expect("the document scores")
        .complexity
}

const CONNECTION: &str = "{ edges { node { id name } } }";
const LIST: &str = "{ id name }";

/// The page a connection document asks the database for, and its direction.
async fn relay_page(arguments: &str, variables: Option<serde_json::Value>) -> (u32, bool) {
    let (executor, adapter) = relay_executor(relay_schema(|_| {}), RuntimeConfig::default());
    let declared = if variables.is_some() {
        "query ($n: Int) "
    } else {
        ""
    };
    executor
        .execute_with_security(
            &format!("{declared}{{ users({arguments}) {CONNECTION} }}"),
            variables.as_ref(),
            &crate::security::AdmittedCaller::for_test(principal().clone()),
        )
        .await
        .expect("the connection reads");
    // The runner fetches one row past the page to learn whether another follows.
    let fetched = adapter.captured_limit().expect("the page was read");
    (fetched - 1, adapter.captured_relay_forward().expect("the page was read"))
}

#[tokio::test]
async fn a_connection_is_scored_by_the_page_it_reads_for_each_combination() {
    for (arguments, page, forward) in [
        ("first: 3", 3, true),
        ("last: 4", 4, false),
        ("first: 3, last: 9", 3, true),
        ("last: 9, first: 3", 3, true),
        ("first: null, last: 4", 4, false),
    ] {
        assert_eq!(relay_page(arguments, None).await, (page, forward), "{arguments}");
        assert_eq!(scored_page(arguments, CONNECTION, None), page as usize, "{arguments}");
    }
}

#[tokio::test]
async fn a_connection_is_scored_by_the_page_a_variable_gives() {
    let variables = serde_json::json!({ "n": 3 });
    let arguments = "last: 9, first: $n";
    assert_eq!(relay_page(arguments, Some(variables.clone())).await, (3, true));
    assert_eq!(scored_page(arguments, CONNECTION, Some(&variables)), 3);
}

#[tokio::test]
async fn a_list_is_scored_by_the_limit_it_reads() {
    let (executor, adapter) = executor(plain_schema(), RuntimeConfig::default());
    executor
        .execute_with_security(
            &format!("{{ users(limit: 6) {LIST} }}"),
            None,
            &crate::security::AdmittedCaller::for_test(principal().clone()),
        )
        .await
        .expect("the list reads");
    assert_eq!(adapter.captured_limit(), Some(6));
    assert_eq!(scored_page("limit: 6", LIST, None), 6);
}

/// A name no root pages by is not a page: the runner refuses it as an argument the root
/// does not declare, and the score does not multiply by it: it scores as the default page.
#[tokio::test]
async fn a_name_the_root_does_not_page_by_is_refused_and_not_scored() {
    let (relay, _) = relay_executor(relay_schema(|_| {}), RuntimeConfig::default());
    let (list, _) = executor(plain_schema(), RuntimeConfig::default());
    for (executor, arguments, selection) in [
        (&relay, "take: 5", CONNECTION),
        (&relay, "limit: 5", CONNECTION),
        (&list, "take: 5", LIST),
        (&list, "first: 5", LIST),
        (&list, "last: 5", LIST),
    ] {
        let refused = executor
            .execute_with_security(
                &format!("{{ users({arguments}) {selection} }}"),
                None,
                &crate::security::AdmittedCaller::for_test(principal().clone()),
            )
            .await;
        assert!(refused.is_err_and(|e| is_refusal(&e)), "{arguments} on {selection}");
    }
    // Not a page, so not multiplied by: the root scores the page it reads without one.
    assert_eq!(list_score("(take: 5)"), list_score(""));
}

/// A REST relay page of `first` and `last` is charged for the page it reads, `first`.
#[tokio::test]
async fn a_direct_relay_page_is_charged_for_the_page_it_reads() {
    let (executor, adapter) = relay_executor(relay_schema(|_| {}), RuntimeConfig::default());
    let mut qm = direct_match(&executor, "{ users { id } }");
    qm.arguments.insert("first".to_string(), serde_json::json!(2));
    qm.arguments.insert("last".to_string(), serde_json::json!(50));
    // One field over a page of 2 costs 3; over a page of 50 it would cost 51.
    let budget = RequestBudget::new(None, Some(3));
    executor
        .execute_relay_direct(
            &qm,
            Some(&crate::security::AdmittedCaller::for_test(principal().clone())),
            Some(&budget),
        )
        .await
        .expect("a page of two is within the budget");
    assert_eq!(adapter.captured_limit(), Some(3));
    assert_eq!(adapter.captured_relay_forward(), Some(true));
}
