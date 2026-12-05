#![allow(clippy::unwrap_used)] // Reason: test code, panics are acceptable

use serde_json::json;

use super::*;

#[test]
fn test_deduplicate_representations() {
    let reps = vec![
        EntityRepresentation {
            typename:   "User".to_string(),
            key_fields: {
                let mut m = HashMap::new();
                m.insert("id".to_string(), json!("123"));
                m
            },
            all_fields: HashMap::new(),
        },
        EntityRepresentation {
            typename:   "User".to_string(),
            key_fields: {
                let mut m = HashMap::new();
                m.insert("id".to_string(), json!("123"));
                m
            },
            all_fields: HashMap::new(),
        },
        EntityRepresentation {
            typename:   "User".to_string(),
            key_fields: {
                let mut m = HashMap::new();
                m.insert("id".to_string(), json!("456"));
                m
            },
            all_fields: HashMap::new(),
        },
    ];

    let deduped = deduplicate_representations(&reps);
    assert_eq!(deduped.len(), 2);
}

#[test]
fn test_group_entities_by_typename() {
    let reps = vec![
        EntityRepresentation {
            typename:   "User".to_string(),
            key_fields: HashMap::new(),
            all_fields: HashMap::new(),
        },
        EntityRepresentation {
            typename:   "Order".to_string(),
            key_fields: HashMap::new(),
            all_fields: HashMap::new(),
        },
        EntityRepresentation {
            typename:   "User".to_string(),
            key_fields: HashMap::new(),
            all_fields: HashMap::new(),
        },
    ];

    let grouped = group_entities_by_typename(&reps);
    assert_eq!(grouped.len(), 2);
    assert_eq!(grouped["User"].len(), 2);
    assert_eq!(grouped["Order"].len(), 1);
}

#[test]
fn test_multi_key_extract_key_fields() {
    let input = json!({
        "__typename": "OrderItem",
        "order_id": "O1",
        "product_id": "P1",
        "quantity": 5
    });

    let mut rep = EntityRepresentation::from_any(&input).unwrap();
    rep.extract_key_fields(&["order_id".to_string(), "product_id".to_string()]);

    assert_eq!(rep.key_fields.len(), 2);
    assert_eq!(rep.key_fields["order_id"], json!("O1"));
    assert_eq!(rep.key_fields["product_id"], json!("P1"));
}

#[test]
fn test_multi_key_deduplicate() {
    let make_rep = |oid: &str, pid: &str| {
        let mut rep = EntityRepresentation {
            typename:   "OrderItem".to_string(),
            key_fields: HashMap::new(),
            all_fields: HashMap::new(),
        };
        rep.key_fields.insert("order_id".to_string(), json!(oid));
        rep.key_fields.insert("product_id".to_string(), json!(pid));
        rep
    };

    let reps = vec![
        make_rep("O1", "P1"),
        make_rep("O1", "P1"), // duplicate
        make_rep("O1", "P2"), // different product
    ];

    let deduped = deduplicate_representations(&reps);
    assert_eq!(deduped.len(), 2, "should deduplicate identical multi-key reps");
}

// ── H31: `_entities` ordering must follow input position, not group order ──────

/// Build a bare representation carrying only a typename (key fields are
/// irrelevant to the ordering logic under test).
fn typed_rep(typename: &str) -> EntityRepresentation {
    EntityRepresentation {
        typename:   typename.to_string(),
        key_fields: HashMap::new(),
        all_fields: HashMap::new(),
    }
}

#[test]
fn group_indexed_preserves_original_positions() {
    // Interleaved typenames: User @0, Product @1, User @2.
    let reps = vec![typed_rep("User"), typed_rep("Product"), typed_rep("User")];

    let grouped = group_entities_by_typename_indexed(&reps);

    // First-appearance order of typenames is preserved, and each group carries
    // the ORIGINAL input indices of its members (not a per-group running count).
    assert_eq!(grouped.len(), 2);
    assert_eq!(grouped[0].0, "User");
    assert_eq!(grouped[0].1, vec![0, 2]);
    assert_eq!(grouped[1].0, "Product");
    assert_eq!(grouped[1].1, vec![1]);
}

#[test]
fn entities_scattered_back_to_input_order_for_interleaved_typenames() {
    // Apollo Router zips the `_entities` result array against the input
    // `representations` array by index. With interleaved typenames the
    // per-group results MUST land at their original input positions.
    //
    // Input:   [User#1 @0, Product#1 @1, User#2 @2]
    // User group resolves [U1, U2] for original indices [0, 2];
    // Product group resolves [P1] for original index [1].
    let mut out: Vec<Option<serde_json::Value>> = vec![None; 3];
    scatter_resolved(&mut out, &[0, 2], vec![Some(json!({"id": "U1"})), Some(json!({"id": "U2"}))]);
    scatter_resolved(&mut out, &[1], vec![Some(json!({"id": "P1"}))]);

    assert_eq!(out[0], Some(json!({"id": "U1"})));
    assert_eq!(
        out[1],
        Some(json!({"id": "P1"})),
        "Product#1 must land at its input index, not be displaced by User#2"
    );
    assert_eq!(out[2], Some(json!({"id": "U2"})));
}

/// A resolver for a `Product` keyed by `id`, over an adapter that fails every query
/// with a database error.
fn product_resolver_over_a_failing_adapter()
-> (FederationResolver, Arc<fraiseql_test_utils::failing_adapter::FailingAdapter>) {
    use fraiseql_test_utils::failing_adapter::{FailError, FailingAdapter};

    use crate::types::{FederatedType, FederationMetadata};

    let adapter = Arc::new(FailingAdapter::new().fail_with_error(FailError::Database {
        message:   "injected batch failure".to_string(),
        sql_state: None,
    }));

    let metadata = FederationMetadata {
        enabled: true,
        version: "v2".to_string(),
        types:   vec![FederatedType {
            name:                "Product".to_string(),
            keys:                vec![crate::types::KeyDirective {
                fields:     vec!["id".to_string()],
                resolvable: true,
            }],
            is_extends:          false,
            external_fields:     Vec::new(),
            shareable_fields:    Vec::new(),
            inaccessible_fields: Vec::new(),
            field_directives:    HashMap::new(),
            type_shareable:      false,
        }],
    };
    (FederationResolver::new(metadata), adapter)
}

/// A `Product` representation keyed by `id`.
fn product_rep(id: &str) -> EntityRepresentation {
    let key = HashMap::from([("id".to_string(), json!(id))]);
    EntityRepresentation {
        typename:   "Product".to_string(),
        key_fields: key.clone(),
        all_fields: key,
    }
}

/// #764 — a database failure while resolving an `_entities` batch must surface
/// as an **error**, never as `data: [null, …]`. The adapter is configured to
/// fail every query, so the batch query genuinely fails; the public wrappers
/// must propagate that instead of dropping it into all-`None` entities (a
/// router then merges nulls and nothing signals the outage).
#[tokio::test]
async fn database_errors_are_errors_not_null_entities() {
    let (fed_resolver, adapter) = product_resolver_over_a_failing_adapter();
    let rep = product_rep("p1");
    let selection = crate::selection_parser::FieldSelection::new(vec!["id".to_string()]);

    let enforced = batch_load_entities_enforced(
        std::slice::from_ref(&rep),
        &fed_resolver,
        Arc::clone(&adapter),
        &selection,
        None,
        &HashMap::new(),
        &[],
    )
    .await;
    assert!(
        enforced.is_err(),
        "a failed batch must be an Err, not Ok([None]) — the router cannot tell a \
         database outage from 'entity does not exist': {enforced:?}"
    );

    let plain = batch_load_entities(
        std::slice::from_ref(&rep),
        &fed_resolver,
        Arc::clone(&adapter),
        &selection,
    )
    .await;
    assert!(plain.is_err(), "the non-enforced wrapper must propagate too: {plain:?}");
}

/// The resolver refuses a batch over `MAX_ENTITIES_BATCH_SIZE` before it queries the
/// database, whatever parsed the representations. A batch at the cap reaches the
/// database, so it gets the adapter's injected failure instead.
#[tokio::test]
async fn the_resolver_refuses_a_batch_over_the_cap_before_querying() {
    let (fed_resolver, adapter) = product_resolver_over_a_failing_adapter();
    let selection = crate::selection_parser::FieldSelection::new(vec!["id".to_string()]);
    let batch = |size: usize| (0..size).map(|n| product_rep(&format!("p{n}"))).collect::<Vec<_>>();

    let at_cap =
        batch_load_entities(&batch(1_000), &fed_resolver, Arc::clone(&adapter), &selection).await;
    assert!(
        matches!(&at_cap, Err(FraiseQLError::Database { message, .. }) if message.contains("injected batch failure")),
        "a batch at the cap reaches the database: {at_cap:?}"
    );

    let over_cap =
        batch_load_entities(&batch(1_001), &fed_resolver, Arc::clone(&adapter), &selection).await;
    assert!(
        matches!(&over_cap, Err(FraiseQLError::Validation { message, .. })
            if message == "Federation batch size 1001 exceeds maximum 1000"),
        "a batch over the cap is refused: {over_cap:?}"
    );
}
