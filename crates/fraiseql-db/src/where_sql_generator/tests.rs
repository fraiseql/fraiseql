#![allow(clippy::unwrap_used, clippy::panic)] // Reason: test code, panics acceptable
use serde_json::json;

use super::*;

#[test]
fn test_simple_equality() {
    let clause = WhereClause::Field {
        path:     vec!["status".to_string()],
        operator: WhereOperator::Eq,
        value:    json!("active"),
    };

    let sql = WhereSqlGenerator::to_sql(&clause).unwrap();
    assert_eq!(sql, "data->>'status' = 'active'");
}

#[test]
fn test_nested_path() {
    let clause = WhereClause::Field {
        path:     vec!["user".to_string(), "email".to_string()],
        operator: WhereOperator::Eq,
        value:    json!("test@example.com"),
    };

    let sql = WhereSqlGenerator::to_sql(&clause).unwrap();
    assert_eq!(sql, "data#>'{user}'->>'email' = 'test@example.com'");
}

#[test]
fn test_icontains() {
    let clause = WhereClause::Field {
        path:     vec!["name".to_string()],
        operator: WhereOperator::Icontains,
        value:    json!("john"),
    };

    let sql = WhereSqlGenerator::to_sql(&clause).unwrap();
    assert_eq!(sql, "data->>'name' ILIKE '%john%'");
}

#[test]
fn test_startswith() {
    let clause = WhereClause::Field {
        path:     vec!["email".to_string()],
        operator: WhereOperator::Startswith,
        value:    json!("admin"),
    };

    let sql = WhereSqlGenerator::to_sql(&clause).unwrap();
    assert_eq!(sql, "data->>'email' LIKE 'admin%'");
}

#[test]
fn test_and_clause() {
    let clause = WhereClause::And(vec![
        WhereClause::Field {
            path:     vec!["status".to_string()],
            operator: WhereOperator::Eq,
            value:    json!("active"),
        },
        WhereClause::Field {
            path:     vec!["age".to_string()],
            operator: WhereOperator::Gte,
            value:    json!(18),
        },
    ]);

    let sql = WhereSqlGenerator::to_sql(&clause).unwrap();
    assert_eq!(sql, "(data->>'status' = 'active' AND (data->>'age')::numeric >= 18)");
}

#[test]
fn test_or_clause() {
    let clause = WhereClause::Or(vec![
        WhereClause::Field {
            path:     vec!["type".to_string()],
            operator: WhereOperator::Eq,
            value:    json!("admin"),
        },
        WhereClause::Field {
            path:     vec!["type".to_string()],
            operator: WhereOperator::Eq,
            value:    json!("moderator"),
        },
    ]);

    let sql = WhereSqlGenerator::to_sql(&clause).unwrap();
    assert_eq!(sql, "(data->>'type' = 'admin' OR data->>'type' = 'moderator')");
}

#[test]
fn test_not_clause() {
    let clause = WhereClause::Not(Box::new(WhereClause::Field {
        path:     vec!["deleted".to_string()],
        operator: WhereOperator::Eq,
        value:    json!(true),
    }));

    let sql = WhereSqlGenerator::to_sql(&clause).unwrap();
    assert_eq!(sql, "NOT ((data->>'deleted')::boolean = true)");
}

#[test]
fn test_is_null() {
    let clause = WhereClause::Field {
        path:     vec!["deleted_at".to_string()],
        operator: WhereOperator::IsNull,
        value:    json!(true),
    };

    let sql = WhereSqlGenerator::to_sql(&clause).unwrap();
    assert_eq!(sql, "data->>'deleted_at' IS NULL");
}

#[test]
fn test_is_not_null() {
    let clause = WhereClause::Field {
        path:     vec!["updated_at".to_string()],
        operator: WhereOperator::IsNull,
        value:    json!(false),
    };

    let sql = WhereSqlGenerator::to_sql(&clause).unwrap();
    assert_eq!(sql, "data->>'updated_at' IS NOT NULL");
}

#[test]
fn test_in_operator() {
    let clause = WhereClause::Field {
        path:     vec!["status".to_string()],
        operator: WhereOperator::In,
        value:    json!(["active", "pending", "approved"]),
    };

    let sql = WhereSqlGenerator::to_sql(&clause).unwrap();
    assert_eq!(sql, "data->>'status' = ANY (ARRAY['active', 'pending', 'approved'])");
}

#[test]
fn test_sql_injection_prevention() {
    let clause = WhereClause::Field {
        path:     vec!["name".to_string()],
        operator: WhereOperator::Eq,
        value:    json!("'; DROP TABLE users; --"),
    };

    let sql = WhereSqlGenerator::to_sql(&clause).unwrap();
    assert_eq!(sql, "data->>'name' = '''; DROP TABLE users; --'");
    // Single quotes are escaped to ''
}

#[test]
fn test_numeric_comparison() {
    let clause = WhereClause::Field {
        path:     vec!["price".to_string()],
        operator: WhereOperator::Gt,
        value:    json!(99.99),
    };

    let sql = WhereSqlGenerator::to_sql(&clause).unwrap();
    assert_eq!(sql, "(data->>'price')::numeric > 99.99");
}

#[test]
fn test_boolean_value() {
    let clause = WhereClause::Field {
        path:     vec!["published".to_string()],
        operator: WhereOperator::Eq,
        value:    json!(true),
    };

    let sql = WhereSqlGenerator::to_sql(&clause).unwrap();
    assert_eq!(sql, "(data->>'published')::boolean = true");
}

#[test]
fn test_empty_and_clause() {
    let clause = WhereClause::And(vec![]);
    let sql = WhereSqlGenerator::to_sql(&clause).unwrap();
    assert_eq!(sql, "TRUE");
}

#[test]
fn test_empty_or_clause() {
    let clause = WhereClause::Or(vec![]);
    let sql = WhereSqlGenerator::to_sql(&clause).unwrap();
    assert_eq!(sql, "FALSE");
}

#[test]
fn test_complex_nested_condition() {
    let clause = WhereClause::And(vec![
        WhereClause::Field {
            path:     vec!["type".to_string()],
            operator: WhereOperator::Eq,
            value:    json!("article"),
        },
        WhereClause::Or(vec![
            WhereClause::Field {
                path:     vec!["status".to_string()],
                operator: WhereOperator::Eq,
                value:    json!("published"),
            },
            WhereClause::And(vec![
                WhereClause::Field {
                    path:     vec!["status".to_string()],
                    operator: WhereOperator::Eq,
                    value:    json!("draft"),
                },
                WhereClause::Field {
                    path:     vec!["author".to_string(), "role".to_string()],
                    operator: WhereOperator::Eq,
                    value:    json!("admin"),
                },
            ]),
        ]),
    ]);

    let sql = WhereSqlGenerator::to_sql(&clause).unwrap();
    assert_eq!(
        sql,
        "(data->>'type' = 'article' AND (data->>'status' = 'published' OR (data->>'status' = 'draft' AND data#>'{author}'->>'role' = 'admin')))"
    );
}

#[test]
fn test_sql_injection_in_field_name_simple() {
    // Test that malicious field names are escaped to prevent SQL injection
    let clause = WhereClause::Field {
        path:     vec!["name'; DROP TABLE users; --".to_string()],
        operator: WhereOperator::Eq,
        value:    json!("value"),
    };

    let sql = WhereSqlGenerator::to_sql(&clause).unwrap();
    // Field name should be escaped with doubled single quotes
    // Result: data->>'name''; DROP TABLE users; --' = 'value'
    // The doubled '' prevents the quote from closing the string
    assert!(sql.contains("''")); // Escaped quotes present
    // The SQL structure should be: identifier->>'field' operator value
    // With escaping, DROP TABLE becomes part of the field string, not executable
    assert!(sql.contains("data->>'"));
    assert!(sql.contains("= 'value'")); // Proper value comparison
}

#[test]
fn test_sql_injection_prevention_in_array_operator() {
    // SECURITY: Ensure JSON injection in array operators is escaped
    let clause = WhereClause::Field {
        path:     vec!["tags".to_string()],
        operator: WhereOperator::ArrayContains,
        value:    json!(["normal", "'; DROP TABLE users; --"]),
    };

    let sql = WhereSqlGenerator::to_sql(&clause).unwrap();
    // The JSON serializer will escape the inner quotes, and we escape SQL single quotes.
    // The result should be a properly escaped JSONB literal, not executable SQL.
    assert!(sql.contains("::jsonb"), "Must produce valid JSONB cast");
    // Verify the value is inside a JSON string (double-quoted), not a raw SQL string.
    // serde_json serializes this as: ["normal","'; DROP TABLE users; --"]
    // After SQL escaping: ["normal","''; DROP TABLE users; --"]
    // The single quote inside the JSON value is doubled for SQL safety.
    assert!(
        sql.contains("''"),
        "Single quotes inside JSON values must be doubled for SQL safety"
    );
}

#[test]
fn test_sql_injection_in_nested_field_name() {
    // Test that malicious nested field names are also escaped
    let clause = WhereClause::Field {
        path:     vec![
            "user".to_string(),
            "role'; DROP TABLE users; --".to_string(),
        ],
        operator: WhereOperator::Eq,
        value:    json!("admin"),
    };

    let sql = WhereSqlGenerator::to_sql(&clause).unwrap();
    // Both simple and nested path components should be escaped
    assert!(sql.contains("''")); // Escaped quotes present
    assert!(sql.contains("data#>'{")); // Nested path syntax
}

#[test]
fn escape_sql_string_rejects_oversized_input() {
    let large = "a".repeat(MAX_SQL_VALUE_BYTES + 1);
    let result = WhereSqlGenerator::escape_sql_string(&large);
    assert!(matches!(result, Err(FraiseQLError::Validation { .. })));
}

#[test]
fn escape_sql_string_accepts_exactly_max_bytes() {
    let at_limit = "a".repeat(MAX_SQL_VALUE_BYTES);
    WhereSqlGenerator::escape_sql_string(&at_limit)
        .unwrap_or_else(|e| panic!("expected Ok for string at exactly MAX_SQL_VALUE_BYTES: {e}"));
}

#[test]
fn escape_sql_string_escapes_single_quotes() {
    let result = WhereSqlGenerator::escape_sql_string("it's").unwrap();
    assert_eq!(result, "it''s");
}

#[test]
fn value_to_sql_rejects_oversized_string_value() {
    let large = "a".repeat(MAX_SQL_VALUE_BYTES + 1);
    let clause = WhereClause::Field {
        path:     vec!["name".to_string()],
        operator: WhereOperator::Eq,
        value:    json!(large),
    };
    assert!(matches!(
        WhereSqlGenerator::to_sql(&clause),
        Err(FraiseQLError::Validation { .. })
    ));
}

#[test]
fn value_to_sql_rejects_oversized_jsonb_value() {
    // Build an array large enough to exceed MAX_SQL_VALUE_BYTES when serialized
    let large_element = "a".repeat(MAX_SQL_VALUE_BYTES);
    let clause = WhereClause::Field {
        path:     vec!["tags".to_string()],
        operator: WhereOperator::ArrayContains,
        value:    json!([large_element]),
    };
    assert!(matches!(
        WhereSqlGenerator::to_sql(&clause),
        Err(FraiseQLError::Validation { .. })
    ));
}

/// Ruling AL, the inline generator: a relation read from its target's own view guards the
/// value with the related row's visibility there.
#[test]
fn a_view_guarded_path_reads_its_value_only_where_the_related_row_is_visible() {
    let clause = WhereClause::Guarded {
        under: vec!["team".to_string()],
        guard: Box::new(WhereClause::KeyIn {
            path:       vec!["fk_team".to_string()],
            key_type:   crate::types::sql_hints::ScalarFieldType::Integer,
            view:       "app.v_team".to_string(),
            target_key: vec!["id".to_string()],
            predicate:  Box::new(WhereClause::Field {
                path:     vec!["tenant_id".to_string()],
                operator: WhereOperator::Eq,
                value:    json!("A"),
            }),
        }),
        inner: Box::new(WhereClause::Field {
            path:     vec!["team".to_string(), "name".to_string()],
            operator: WhereOperator::Eq,
            value:    json!("blue"),
        }),
    };
    let sql = WhereSqlGenerator::to_sql(&clause).unwrap();
    assert_eq!(
        sql,
        "(CASE WHEN ((data->>'fk_team')::bigint IN (SELECT (data->>'id')::bigint FROM \
         \"app\".\"v_team\" WHERE data->>'tenant_id' = 'A')) THEN data#>'{team}'->>'name' END) \
         = 'blue'"
    );
}

/// Ruling AH, the inline generator: a guarded relation reads its value through the guard.
#[test]
fn a_guarded_path_reads_its_value_only_where_the_guard_holds() {
    let clause = WhereClause::Guarded {
        under: vec!["team".to_string()],
        guard: Box::new(WhereClause::Field {
            path:     vec!["team".to_string(), "tenant_id".to_string()],
            operator: WhereOperator::Eq,
            value:    json!("A"),
        }),
        inner: Box::new(WhereClause::Field {
            path:     vec!["team".to_string(), "name".to_string()],
            operator: WhereOperator::Eq,
            value:    json!("blue"),
        }),
    };
    let sql = WhereSqlGenerator::to_sql(&clause).unwrap();
    assert_eq!(
        sql,
        "(CASE WHEN data#>'{team}'->>'tenant_id' = 'A' THEN data#>'{team}'->>'name' END) = 'blue'"
    );
}

/// The wire backend embeds literals and folds nothing: an accent-insensitive comparison is
/// refused, in its node or bare, rather than run as a plain one.
#[test]
fn an_accent_insensitive_comparison_is_refused_on_the_wire_backend() {
    for name in [
        "aicontains",
        "aistartswith",
        "aiendswith",
        "aieq",
        "ailike",
        "nailike",
        "airegex",
        "nairegex",
    ] {
        let leaf = WhereClause::Field {
            path:     vec!["name".to_string()],
            operator: WhereOperator::from_str(name).unwrap(),
            value:    json!("creme"),
        };
        let err = WhereSqlGenerator::to_sql(&leaf).unwrap_err();
        assert!(
            err.to_string().contains("accent-insensitive operators are not supported"),
            "{name}: {err}"
        );
        let node = WhereClause::Unaccented {
            function: crate::where_clause::UnaccentFunction::default(),
            inner:    Box::new(leaf),
        };
        // The node itself is refused, not left to the operator's own arm.
        let err = WhereSqlGenerator::to_sql(&node).unwrap_err();
        assert!(
            err.to_string().contains("an accent-insensitive filter is not supported"),
            "{name}: {err}"
        );
    }
}

/// The wire backend's `where` does not compute a period flag: a comparison on one is
/// refused naming the path, not read from a stored key the document does not have.
#[test]
fn a_period_flag_is_refused_by_the_wire_where() {
    let read = crate::PeriodRead::new(
        crate::PeriodKind::Past,
        "starts_on",
        Some("ends_on"),
        None,
        None,
        "UTC",
    )
    .unwrap();
    let types = FieldTypeMap::default().with_periods([("is_past".to_string(), read)]);
    let flag = WhereClause::Field {
        path:     vec!["is_past".to_string()],
        operator: WhereOperator::Eq,
        value:    json!(true),
    };
    let err =
        WhereSqlGenerator::to_sql(&flag.typed(std::sync::Arc::new(types.clone()))).unwrap_err();
    assert!(err.to_string().contains("`is_past` is a period flag"), "{err}");

    // Control: the same map, a stored key.
    let stored = WhereClause::Field {
        path:     vec!["status".to_string()],
        operator: WhereOperator::Eq,
        value:    json!("active"),
    };
    WhereSqlGenerator::to_sql(&stored.typed(std::sync::Arc::new(types))).unwrap();
}
