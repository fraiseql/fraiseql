#![allow(clippy::unwrap_used, clippy::print_stdout, clippy::print_stderr)] // Reason: test code, panics are acceptable

use super::*;

#[test]
fn test_postgres_projection_single_field() {
    let generator = PostgresProjectionGenerator::new();
    let fields = vec!["id".to_string()];

    let sql = generator.generate_projection_sql(&fields).unwrap();
    assert_eq!(sql, "JSON_OBJECT('id' VALUE \"data\"->>'id' RETURNING json)");
}

#[test]
fn test_postgres_projection_multiple_fields() {
    let generator = PostgresProjectionGenerator::new();
    let fields = vec!["id".to_string(), "name".to_string(), "email".to_string()];

    let sql = generator.generate_projection_sql(&fields).unwrap();
    assert!(sql.starts_with("JSON_OBJECT("));
    assert!(sql.contains("'id' VALUE \"data\"->>'id', 'name' VALUE \"data\"->>'name', 'email'"));
}

#[test]
fn test_postgres_projection_digit_field_maps_to_snake_key() {
    // The camelized surface name `phone1` must read the `phone_1` JSONB key — the
    // end-to-end payoff of the digit-boundary round trip (issue: digit fields).
    let generator = PostgresProjectionGenerator::new();
    let fields = vec!["phone1".to_string(), "userId".to_string()];

    let sql = generator.generate_projection_sql(&fields).unwrap();
    assert!(sql.contains("'phone1' VALUE \"data\"->>'phone_1'"), "got: {sql}");
    assert!(sql.contains("'userId' VALUE \"data\"->>'user_id'"), "got: {sql}");
}

#[test]
fn test_postgres_projection_empty_fields() {
    let generator = PostgresProjectionGenerator::new();
    let fields: Vec<String> = vec![];

    let sql = generator.generate_projection_sql(&fields).unwrap();
    // Empty projection should pass through the JSONB column
    assert_eq!(sql, "\"data\"");
}

#[test]
fn test_postgres_projection_custom_column() {
    let generator = PostgresProjectionGenerator::with_column("metadata");
    let fields = vec!["id".to_string()];

    let sql = generator.generate_projection_sql(&fields).unwrap();
    assert_eq!(sql, "JSON_OBJECT('id' VALUE \"metadata\"->>'id' RETURNING json)");
}

#[test]
fn test_postgres_select_clause() {
    let generator = PostgresProjectionGenerator::new();
    let fields = vec!["id".to_string(), "name".to_string()];

    let sql = generator.generate_select_clause("users", &fields).unwrap();
    assert!(sql.starts_with("SELECT JSON_OBJECT("));
    assert!(sql.contains("as \"data\""));
    assert!(sql.contains("FROM \"users\""));
}

#[test]
fn test_to_snake_case_conversion() {
    // Test camelCase to snake_case conversion
    assert_eq!(super::to_snake_case("id"), "id");
    assert_eq!(super::to_snake_case("firstName"), "first_name");
    assert_eq!(super::to_snake_case("createdAt"), "created_at");
    assert_eq!(super::to_snake_case("userId"), "user_id");
    assert_eq!(super::to_snake_case("updatedAtTimestamp"), "updated_at_timestamp");
}

#[test]
fn test_postgres_projection_with_field_mapping_snake_case() {
    // Problem: GraphQL converts field names to camelCase (first_name → firstName)
    // But JSONB stores them in snake_case (first_name).
    // When generating JSONB extraction SQL, we must use the original snake_case key,
    // not the camelCase GraphQL name.

    let generator = PostgresProjectionGenerator::new();

    // Simulate what happens when fields come from GraphQL query
    // These are camelCase field names (what GraphQL expects in response)
    let graphql_fields = vec![
        "id".to_string(),
        "firstName".to_string(),
        "createdAt".to_string(),
    ];

    let sql = generator.generate_projection_sql(&graphql_fields).unwrap();

    eprintln!("Generated SQL: {}", sql);

    // Current broken behavior generates:
    // jsonb_build_object('id', data->>'id', 'firstName', data->>'firstName', 'createdAt',
    // data->>'createdAt')
    //
    // This fails because JSONB has snake_case keys: first_name, created_at
    // Result: data->>'firstName' returns NULL (key not found)

    // Regression guard: SQL must use snake_case keys for JSONB access.
    // camelCase field names in the schema (firstName, createdAt) must be
    // mapped to snake_case in generated SQL (first_name, created_at) because
    // PostgreSQL stores JSONB keys verbatim and FraiseQL always writes snake_case.
    assert!(
        !sql.contains("->>'firstName'") && !sql.contains("->>'createdAt'"),
        "Regression: SQL is using camelCase keys for JSONB access. \
         JSONB has snake_case keys ('first_name', 'created_at'). SQL: {}",
        sql
    );
}

// =========================================================================
// Additional projection_generator.rs tests
// =========================================================================

#[test]
fn test_postgres_projection_sql_injection_in_field_name() {
    // A field name containing a single quote is rejected by the validator — it is
    // not a valid GraphQL / FraiseQL field identifier and must never reach SQL.
    let generator = PostgresProjectionGenerator::new();
    let fields = vec!["user'name".to_string()];
    let result = generator.generate_projection_sql(&fields);
    assert!(result.is_err(), "Field name with single quote must be rejected");
}

#[test]
fn test_postgres_projection_rejects_field_with_semicolon() {
    let generator = PostgresProjectionGenerator::new();
    let fields = vec!["id; DROP TABLE users--".to_string()];
    let result = generator.generate_projection_sql(&fields);
    assert!(result.is_err(), "Field name with SQL injection characters must be rejected");
}

#[test]
fn test_validate_field_name_accepts_valid_names() {
    assert!(super::validate_field_name("id").is_ok());
    assert!(super::validate_field_name("user_id").is_ok());
    assert!(super::validate_field_name("firstName").is_ok());
    assert!(super::validate_field_name("createdAt").is_ok());
    assert!(super::validate_field_name("field123").is_ok());
    assert!(super::validate_field_name("_private").is_ok());
}

#[test]
fn test_validate_field_name_rejects_unsafe_chars() {
    assert!(super::validate_field_name("user'name").is_err());
    assert!(super::validate_field_name("field-name").is_err());
    assert!(super::validate_field_name("field.name").is_err());
    assert!(super::validate_field_name("field;inject").is_err());
    assert!(super::validate_field_name("field\"inject").is_err());
    assert!(super::validate_field_name("field`hack").is_err());
}

#[test]
fn test_postgres_projection_camel_to_snake_in_jsonb_key() {
    let generator = PostgresProjectionGenerator::new();
    let fields = vec!["updatedAt".to_string()];
    let sql = generator.generate_projection_sql(&fields).unwrap();
    // The JSONB extraction key should be snake_case
    assert!(
        sql.contains("'updated_at'"),
        "updatedAt must be mapped to updated_at for JSONB key"
    );
    // The response key in jsonb_build_object should be the original camelCase
    assert!(sql.contains("'updatedAt'"), "Response key must remain camelCase");
}

#[test]
fn test_postgres_select_clause_contains_from() {
    let generator = PostgresProjectionGenerator::new();
    let fields = vec!["id".to_string()];
    let sql = generator.generate_select_clause("orders", &fields).unwrap();
    assert!(
        sql.contains("FROM \"orders\""),
        "SELECT clause must include FROM clause with table name"
    );
    assert!(sql.contains("SELECT"), "SELECT clause must start with SELECT");
}

// ── generate_typed_projection_sql tests (C12) ─────────────────────────

#[test]
fn test_typed_projection_empty_fields_projects_nothing() {
    // Not the JSONB column: an empty request must not be answered with every
    // column in the view (#827).
    let generator = PostgresProjectionGenerator::new();
    let result = generator.generate_typed_projection_sql(&[]).unwrap();
    assert_eq!(result, "jsonb_build_object()");
}

#[test]
fn test_typed_projection_text_field_uses_text_extraction() {
    let generator = PostgresProjectionGenerator::new();
    let fields = vec![ProjectionField::scalar("name")];
    let sql = generator.generate_typed_projection_sql(&fields).unwrap();
    // Text fields use ->> (text extraction)
    assert!(sql.contains("->>'name'"), "text field must use ->> operator, got: {sql}");
    assert!(!sql.contains("->'name'"), "text field must NOT use -> operator, got: {sql}");
}

#[test]
fn test_typed_projection_composite_field_uses_jsonb_extraction() {
    let generator = PostgresProjectionGenerator::new();
    let fields = vec![ProjectionField::composite("address")];
    let sql = generator.generate_typed_projection_sql(&fields).unwrap();
    // Composite fields with no sub_fields use -> (full JSONB blob)
    assert!(sql.contains("->'address'"), "composite field must use -> operator, got: {sql}");
}

#[test]
fn test_typed_projection_mixed_text_native_and_composite() {
    let generator = PostgresProjectionGenerator::new();
    let fields = vec![
        ProjectionField::scalar("id"),
        ProjectionField::native("age"),
        ProjectionField::composite("address"),
        ProjectionField::composite("tags"),
        ProjectionField::scalar("email"),
    ];
    let sql = generator.generate_typed_projection_sql(&fields).unwrap();

    // Text scalars use ->>
    assert!(sql.contains("->>'id'"), "id (text) must use ->>, got: {sql}");
    assert!(sql.contains("->>'email'"), "email (text) must use ->>, got: {sql}");

    // Native scalars use ->
    assert!(sql.contains("->'age'"), "age (native) must use ->, got: {sql}");

    // Composites use ->
    assert!(sql.contains("->'address'"), "address (composite) must use ->, got: {sql}");
    assert!(sql.contains("->'tags'"), "tags (composite) must use ->, got: {sql}");

    // Built as a `json` object, in selection order (#1563).
    assert!(sql.starts_with("JSON_OBJECT("), "must wrap in JSON_OBJECT, got: {sql}");
}

#[test]
fn test_typed_projection_camel_case_maps_to_snake_case_jsonb_key() {
    let generator = PostgresProjectionGenerator::new();
    let fields = vec![ProjectionField::scalar("firstName")];
    let sql = generator.generate_typed_projection_sql(&fields).unwrap();
    // Response key is camelCase, JSONB key is snake_case
    assert!(
        sql.contains("'firstName'"),
        "response key must be camelCase 'firstName', got: {sql}"
    );
    assert!(
        sql.contains("->>'first_name'"),
        "JSONB key must be snake_case 'first_name', got: {sql}"
    );
}

#[test]
fn test_typed_projection_single_quote_in_field_name_escaped() {
    let generator = PostgresProjectionGenerator::new();
    let fields = vec![ProjectionField::scalar("it's")];
    let sql = generator.generate_typed_projection_sql(&fields).unwrap();
    // Single quotes must be doubled for SQL safety
    assert!(
        sql.contains("'it''s'"),
        "single quote in field name must be escaped, got: {sql}"
    );
}

// ── Native field extraction tests (issue #197 / #202) ──────────────────────

#[test]
fn test_native_field_uses_jsonb_extraction() {
    let generator = PostgresProjectionGenerator::new();
    let fields = vec![
        ProjectionField::native("isActive"),
        ProjectionField::scalar("name"),
    ];
    let sql = generator.generate_typed_projection_sql(&fields).unwrap();
    // Native: -> (not ->>) to preserve native JSON type (boolean, int, etc.)
    assert!(sql.contains("->'is_active'"), "native field must use -> operator, got: {sql}");
    // Text scalar still uses ->>
    assert!(sql.contains("->>'name'"), "text scalar field must use ->> operator, got: {sql}");
}

#[test]
fn test_native_field_mixed_with_composite() {
    let generator = PostgresProjectionGenerator::new();
    let fields = vec![
        ProjectionField::native("isActive"),
        ProjectionField::composite("address"),
        ProjectionField::scalar("email"),
    ];
    let sql = generator.generate_typed_projection_sql(&fields).unwrap();
    assert!(sql.contains("->'is_active'"), "native uses ->, got: {sql}");
    assert!(sql.contains("->'address'"), "composite uses ->, got: {sql}");
    assert!(sql.contains("->>'email'"), "text scalar uses ->>, got: {sql}");
}

#[test]
fn test_native_int_and_float_use_jsonb_extraction() {
    let generator = PostgresProjectionGenerator::new();
    let fields = vec![
        ProjectionField::native("age"),
        ProjectionField::native("price"),
        ProjectionField::scalar("name"),
        ProjectionField::scalar("id"),
    ];
    let sql = generator.generate_typed_projection_sql(&fields).unwrap();
    // Native scalars (Int, Float) use ->
    assert!(sql.contains("->'age'"), "int (native) must use ->, got: {sql}");
    assert!(sql.contains("->'price'"), "float (native) must use ->, got: {sql}");
    // Text scalars (String, ID) use ->>
    assert!(sql.contains("->>'name'"), "string (text) must use ->>, got: {sql}");
    assert!(sql.contains("->>'id'"), "id (text) must use ->>, got: {sql}");
}

// ── Deep nested projection tests (issue #189) ─────────────────────────────

#[test]
fn test_typed_projection_nested_sub_fields_generate_a_nested_object() {
    let generator = PostgresProjectionGenerator::new();
    // Simulate: comments { id content author { id username fullName } }
    let fields = vec![
        ProjectionField::scalar("id"),
        ProjectionField::scalar("content"),
        ProjectionField::composite_with_sub_fields(
            "author",
            vec![
                ProjectionField::scalar("id"),
                ProjectionField::scalar("username"),
                ProjectionField::scalar("fullName"),
            ],
        ),
    ];
    let sql = generator.generate_typed_projection_sql(&fields).unwrap();
    // author must be built from its sub-fields instead of returned as the full blob
    assert!(
        sql.contains("'author' VALUE CASE WHEN jsonb_typeof("),
        "author must produce a nested object, got: {sql}"
    );
    // Nested scalars must use path operator with full path prefix
    assert!(
        sql.contains("'author'->>'id'"),
        "nested 'id' must use path \"data\"->'author'->>'id', got: {sql}"
    );
    assert!(
        sql.contains("'author'->>'username'"),
        "nested 'username' must use correct path, got: {sql}"
    );
    // camelCase sub-field must map to snake_case key
    assert!(
        sql.contains("->>'full_name'"),
        "fullName sub-field must map to snake_case 'full_name', got: {sql}"
    );
    // Root scalars still use top-level path
    assert!(
        sql.contains("\"data\"->>'id'"),
        "root id must use top-level data path, got: {sql}"
    );
}

#[test]
fn test_typed_projection_composite_without_sub_fields_returns_full_blob() {
    // When sub_fields is None, fall back to data->'field' (no regression)
    let generator = PostgresProjectionGenerator::new();
    let fields = vec![ProjectionField::composite("author")];
    let sql = generator.generate_typed_projection_sql(&fields).unwrap();
    assert!(
        sql.contains("\"data\"->'author'"),
        "composite without sub_fields must return full blob, got: {sql}"
    );
    // The outer object wraps all fields — that's expected.
    // What must NOT appear is a *nested* object built as the value for 'author'.
    assert!(
        !sql.contains("'author' VALUE CASE WHEN jsonb_typeof("),
        "must NOT build a nested object for author when sub_fields is None, got: {sql}"
    );
}

#[test]
fn test_typed_projection_depth_2_recursion() {
    // Three levels: post → author → profile
    let generator = PostgresProjectionGenerator::new();
    let fields = vec![
        ProjectionField::scalar("id"),
        ProjectionField::composite_with_sub_fields(
            "author",
            vec![
                ProjectionField::scalar("id"),
                ProjectionField::composite_with_sub_fields(
                    "profile",
                    vec![ProjectionField::scalar("bio")],
                ),
            ],
        ),
    ];
    let sql = generator.generate_typed_projection_sql(&fields).unwrap();
    assert!(
        sql.contains("'author' VALUE CASE WHEN jsonb_typeof("),
        "author must be nested, got: {sql}"
    );
    assert!(
        sql.contains("'profile' VALUE CASE WHEN jsonb_typeof("),
        "profile must be nested inside author, got: {sql}"
    );
    assert!(sql.contains("'profile'->>'bio'"), "bio must use depth-2 path, got: {sql}");
}

/// Every depth is projected from its sub-fields: an object ten and fifty levels down is
/// built as the one at the top is, never read whole as `data->'parent'->…` in their
/// place — the fallback a cap of 4 used to take, serving every key stored below it.
#[test]
fn test_typed_projection_recurses_at_every_depth() {
    for depth in [10, 50] {
        let mut field = ProjectionField::composite_with_sub_fields(
            "parent",
            vec![ProjectionField::scalar("id")],
        );
        for _ in 1..depth {
            field = ProjectionField::composite_with_sub_fields("parent", vec![field]);
        }
        let sql = PostgresProjectionGenerator::new()
            .generate_typed_projection_sql(&[field])
            .unwrap();
        assert_eq!(sql.matches("JSON_OBJECT(").count(), depth + 1, "{sql}");
        let leaf = format!("\"data\"{}->>'id'", "->'parent'".repeat(depth));
        assert!(sql.contains(&leaf), "{sql}");
    }
}

/// An object with no sub-field selected projects nothing of it — not the stored object.
#[test]
fn test_typed_projection_of_an_object_with_no_sub_fields_is_empty() {
    let field = ProjectionField::composite_with_sub_fields("author", vec![]);
    let sql = PostgresProjectionGenerator::new()
        .generate_typed_projection_sql(&[field])
        .unwrap();
    assert_eq!(
        sql,
        "JSON_OBJECT('author' VALUE CASE WHEN jsonb_typeof(\"data\"->'author') = 'object' \
         THEN JSON_OBJECT(RETURNING json) END RETURNING json)"
    );
}

#[test]
fn a_typename_is_its_type_written_as_a_text_literal_where_it_was_selected() {
    let generator = PostgresProjectionGenerator::new();
    let fields = vec![
        ProjectionField::scalar("name"),
        ProjectionField::typename("kind", "User"),
    ];

    let sql = generator.generate_typed_projection_sql(&fields).unwrap();

    assert_eq!(
        sql,
        "JSON_OBJECT('name' VALUE \"data\"->>'name', 'kind' VALUE ('User'::text) RETURNING json)"
    );
}

#[test]
fn a_typename_is_quoted_as_a_string_literal_whatever_it_holds() {
    let generator = PostgresProjectionGenerator::new();
    let fields = vec![ProjectionField::typename("__typename", "O'Brien')--")];

    let sql = generator.generate_typed_projection_sql(&fields).unwrap();

    assert_eq!(sql, "JSON_OBJECT('__typename' VALUE ('O''Brien'')--'::text) RETURNING json)");
}

#[test]
fn a_masked_field_is_written_as_null_and_never_read() {
    let generator = PostgresProjectionGenerator::new();
    let fields = vec![
        ProjectionField::scalar("name"),
        ProjectionField::masked("hidden", false),
    ];

    let sql = generator.generate_typed_projection_sql(&fields).unwrap();

    assert_eq!(
        sql,
        "JSON_OBJECT('name' VALUE \"data\"->>'name', 'hidden' VALUE (NULL::json) RETURNING json)"
    );
}

#[test]
fn a_masked_translations_sibling_is_written_as_an_empty_list() {
    let generator = PostgresProjectionGenerator::new();
    let fields = vec![ProjectionField::masked("nameTranslations", true)];

    let sql = generator.generate_typed_projection_sql(&fields).unwrap();

    assert_eq!(sql, "JSON_OBJECT('nameTranslations' VALUE ('[]'::json) RETURNING json)");
}

/// A list of objects is built element by element from its sub-fields, never read whole:
/// in the stored order, a `null` element kept as `null`, no elements as `[]`, and a value
/// that is no array as `NULL`. A list inside an element reads its own elements.
#[test]
fn a_list_of_objects_is_built_from_its_elements_sub_fields() {
    let generator = PostgresProjectionGenerator::new();
    let fields = vec![ProjectionField::object_list(
        "lines",
        vec![
            ProjectionField::scalar("memo"),
            ProjectionField::object_list("splits", vec![ProjectionField::scalar("rate")]),
        ],
    )];
    let sql = generator.generate_typed_projection_sql(&fields).unwrap();
    for part in [
        "'lines' VALUE CASE WHEN jsonb_typeof(\"data\"->'lines') = 'array' THEN (SELECT \
         COALESCE(JSON_ARRAYAGG(CASE WHEN jsonb_typeof(e0.value) = 'object' THEN JSON_OBJECT(",
        "e0.value->>'memo'",
        "ORDER BY e0.ordinality NULL ON NULL RETURNING json), '[]'::json) FROM \
         jsonb_array_elements(\"data\"->'lines') WITH ORDINALITY AS e0) END",
        "jsonb_array_elements(e0.value->'splits') WITH ORDINALITY AS e1",
        "e1.value->>'rate'",
    ] {
        assert!(sql.contains(part), "{part} missing from {sql}");
    }
    assert!(
        !sql.contains("\"data\"->'lines' "),
        "the stored list is never read whole: {sql}"
    );
}

/// A serialized period read comes back only through `PeriodRead::new`'s checks: its keys
/// and zone are written into SQL.
#[test]
fn a_period_read_deserializes_only_through_its_checks() {
    let read =
        PeriodRead::new(PeriodKind::Future, "starts_on", None, Some("tz"), None, "Asia/Kolkata")
            .unwrap();
    let json = serde_json::to_value(&read).unwrap();
    assert_eq!(serde_json::from_value::<PeriodRead>(json.clone()).unwrap(), read);

    for (key, hostile) in [("start", "x'; DROP TABLE t; --"), ("default_zone", "UTC'")] {
        let mut bad = json.clone();
        bad[key] = serde_json::Value::String(hostile.to_string());
        assert!(serde_json::from_value::<PeriodRead>(bad).is_err(), "{key}: {hostile}");
    }
}
