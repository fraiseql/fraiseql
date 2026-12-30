//! Tests for `graphql/` modules.
//! Re-export items not in `crate::graphql::*` so submodules can reach them via `use super::*`.
#![allow(unused_imports)] // Reason: blanket re-exports for test convenience
#![allow(clippy::panic)] // Reason: test code, panics acceptable
pub use std::collections::{HashMap, HashSet};

pub use serde_json::json;

mod fragment_resolver_tests {

    #![allow(clippy::unwrap_used)] // Reason: test code, panics are acceptable

    use super::super::*;
    #[allow(unused_imports)]
    // Reason: nested test mod re-imports may not all be used by every test
    use super::*;

    fn make_field(name: &str, nested: Vec<FieldSelection>) -> FieldSelection {
        FieldSelection {
            name:          name.to_string(),
            alias:         None,
            arguments:     crate::graphql::Arguments::default(),
            nested_fields: nested,
            directives:    vec![],
        }
    }

    fn make_fragment(name: &str, selections: Vec<FieldSelection>) -> FragmentDefinition {
        FragmentDefinition {
            name: name.to_string(),
            type_condition: "User".to_string(),
            selections,
            fragment_spreads: vec![],
        }
    }

    #[test]
    fn test_simple_fragment_spread_resolution() {
        let fragment =
            make_fragment("UserFields", vec![make_field("id", vec![]), make_field("name", vec![])]);

        let selections = vec![FieldSelection {
            name:          "...UserFields".to_string(),
            alias:         None,
            arguments:     crate::graphql::Arguments::default(),
            nested_fields: vec![],
            directives:    vec![],
        }];

        let resolver = FragmentResolver::new(&[fragment]);
        let result_selections = resolver.resolve_spreads(&selections).unwrap();

        // The spread stands as the inline fragment on its type condition.
        assert_eq!(result_selections.len(), 1);
        assert_eq!(result_selections[0].name, "...on User");
        let fields: Vec<&str> =
            result_selections[0].nested_fields.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(fields, ["id", "name"]);
    }

    #[test]
    fn a_spread_keeps_its_directives_on_the_fragment_it_stands_for() {
        let fragment = make_fragment("UserFields", vec![make_field("id", vec![])]);
        let skip = crate::graphql::Directive {
            name:      "skip".to_string(),
            arguments: crate::graphql::Arguments::default(),
        };
        let selections = vec![FieldSelection {
            name:          "...UserFields".to_string(),
            alias:         None,
            arguments:     crate::graphql::Arguments::default(),
            nested_fields: vec![],
            directives:    vec![skip],
        }];

        let resolved = FragmentResolver::new(&[fragment]).resolve_spreads(&selections).unwrap();

        assert_eq!(resolved[0].directives.len(), 1);
        assert_eq!(resolved[0].directives[0].name, "skip");
    }

    #[test]
    fn test_fragment_not_found() {
        let selections = vec![FieldSelection {
            name:          "...NonexistentFragment".to_string(),
            alias:         None,
            arguments:     crate::graphql::Arguments::default(),
            nested_fields: vec![],
            directives:    vec![],
        }];

        let resolver = FragmentResolver::new(&[]);
        let result = resolver.resolve_spreads(&selections);

        assert!(matches!(result, Err(FragmentError::FragmentNotFound(_))));
    }

    #[test]
    fn test_nested_fragment_spreads() {
        // Fragment A references fields
        let fragment_a = make_fragment("FragmentA", vec![make_field("id", vec![])]);

        // Fragment B spreads Fragment A
        let fragment_b = make_fragment(
            "FragmentB",
            vec![
                FieldSelection {
                    name:          "...FragmentA".to_string(),
                    alias:         None,
                    arguments:     crate::graphql::Arguments::default(),
                    nested_fields: vec![],
                    directives:    vec![],
                },
                make_field("name", vec![]),
            ],
        );

        // Query spreads Fragment B
        let selections = vec![FieldSelection {
            name:          "...FragmentB".to_string(),
            alias:         None,
            arguments:     crate::graphql::Arguments::default(),
            nested_fields: vec![],
            directives:    vec![],
        }];

        let resolver = FragmentResolver::new(&[fragment_a, fragment_b]);
        let result_selections = resolver.resolve_spreads(&selections).unwrap();

        // `...on User { ...on User { id } name }`: each spread stands as its fragment.
        assert_eq!(result_selections.len(), 1);
        let b = &result_selections[0];
        assert_eq!(b.name, "...on User");
        assert_eq!(b.nested_fields.len(), 2);
        assert_eq!(b.nested_fields[0].name, "...on User");
        assert_eq!(b.nested_fields[0].nested_fields[0].name, "id");
        assert_eq!(b.nested_fields[1].name, "name");
    }

    #[test]
    fn test_depth_limit() {
        // Create deeply nested fragment references
        let mut fragments = vec![];
        for i in 0..12 {
            let name = format!("Fragment{i}");
            let next_spread = if i < 11 {
                FieldSelection {
                    name:          format!("...Fragment{}", i + 1),
                    alias:         None,
                    arguments:     crate::graphql::Arguments::default(),
                    nested_fields: vec![],
                    directives:    vec![],
                }
            } else {
                make_field("field", vec![])
            };

            fragments.push(FragmentDefinition {
                name,
                type_condition: "User".to_string(),
                selections: vec![next_spread],
                fragment_spreads: vec![],
            });
        }

        let selections = vec![FieldSelection {
            name:          "...Fragment0".to_string(),
            alias:         None,
            arguments:     crate::graphql::Arguments::default(),
            nested_fields: vec![],
            directives:    vec![],
        }];

        let resolver = FragmentResolver::new(&fragments);
        let result = resolver.resolve_spreads(&selections);

        assert!(matches!(result, Err(FragmentError::FragmentDepthExceeded(_))));
    }

    #[test]
    fn test_circular_reference_detection() {
        // FragmentA -> FragmentB -> FragmentA (circular)
        let fragment_a = FragmentDefinition {
            name:             "FragmentA".to_string(),
            type_condition:   "User".to_string(),
            selections:       vec![FieldSelection {
                name:          "...FragmentB".to_string(),
                alias:         None,
                arguments:     crate::graphql::Arguments::default(),
                nested_fields: vec![],
                directives:    vec![],
            }],
            fragment_spreads: vec!["FragmentB".to_string()],
        };

        let fragment_b = FragmentDefinition {
            name:             "FragmentB".to_string(),
            type_condition:   "User".to_string(),
            selections:       vec![FieldSelection {
                name:          "...FragmentA".to_string(),
                alias:         None,
                arguments:     crate::graphql::Arguments::default(),
                nested_fields: vec![],
                directives:    vec![],
            }],
            fragment_spreads: vec!["FragmentA".to_string()],
        };

        let selections = vec![FieldSelection {
            name:          "...FragmentA".to_string(),
            alias:         None,
            arguments:     crate::graphql::Arguments::default(),
            nested_fields: vec![],
            directives:    vec![],
        }];

        let resolver = FragmentResolver::new(&[fragment_a, fragment_b]);
        let result = resolver.resolve_spreads(&selections);

        assert!(matches!(result, Err(FragmentError::CircularFragmentReference)));
    }
}

mod parser_tests {

    #![allow(clippy::unwrap_used)] // Reason: test code, panics are acceptable

    use super::super::*;
    #[allow(unused_imports)]
    // Reason: nested test mod re-imports may not all be used by every test
    use super::*;
    use crate::graphql::value_json::MAX_DEPTH as MAX_SERIALIZE_DEPTH;

    #[test]
    fn test_parse_simple_query() {
        let query = "query { users { id name } }";
        let parsed = parse_query(query).unwrap();

        assert_eq!(parsed.operation_type, "query");
        assert_eq!(parsed.root_field, "users");
        assert_eq!(parsed.selections.len(), 1);
        assert_eq!(parsed.selections[0].nested_fields.len(), 2);
    }

    #[test]
    fn test_parse_query_with_arguments() {
        let query = r#"
            query {
                users(where: {status: "active"}, limit: 10) {
                    id
                    name
                }
            }
        "#;
        let parsed = parse_query(query).unwrap();

        let first_field = &parsed.selections[0];
        assert_eq!(first_field.arguments.len(), 2);
        assert_eq!(first_field.arguments.iter().next().unwrap().name, "where");
        assert_eq!(first_field.arguments.iter().nth(1).unwrap().name, "limit");
    }

    #[test]
    fn test_parse_mutation() {
        let query = "mutation { createUser(input: {}) { id } }";
        let parsed = parse_query(query).unwrap();

        assert_eq!(parsed.operation_type, "mutation");
        assert_eq!(parsed.root_field, "createUser");
    }

    #[test]
    fn test_parse_query_with_variables() {
        let query = r"
            query GetUsers($where: UserWhere!) {
                users(where: $where) {
                    id
                }
            }
        ";
        let parsed = parse_query(query).unwrap();

        assert_eq!(parsed.variables.len(), 1);
        assert_eq!(parsed.variables[0].name, "where");
    }

    #[test]
    fn test_parse_query_with_integer_argument() {
        let query = r"
            query {
                users(limit: 42, offset: 100) {
                    id
                }
            }
        ";
        let parsed = parse_query(query).unwrap();

        let first_field = &parsed.selections[0];
        assert_eq!(first_field.arguments.len(), 2);

        assert_eq!(first_field.arguments.iter().next().unwrap().name, "limit");
        assert_eq!(first_field.arguments.iter().next().unwrap().value_type, "int");
        assert_eq!(first_field.arguments.iter().next().unwrap().value_json, "42");

        assert_eq!(first_field.arguments.iter().nth(1).unwrap().name, "offset");
        assert_eq!(first_field.arguments.iter().nth(1).unwrap().value_type, "int");
        assert_eq!(first_field.arguments.iter().nth(1).unwrap().value_json, "100");
    }

    #[test]
    fn test_parse_query_with_fragment() {
        let query = r"
            fragment UserFields on User {
                id
                name
                email
            }

            query {
                users {
                    ...UserFields
                }
            }
        ";
        let parsed = parse_query(query).unwrap();

        // Should have fragment definition
        assert_eq!(parsed.fragments.len(), 1);
        assert_eq!(parsed.fragments[0].name, "UserFields");
        assert_eq!(parsed.fragments[0].type_condition, "User");
        assert_eq!(parsed.fragments[0].selections.len(), 3);

        // Selection should have fragment spread
        assert_eq!(parsed.selections[0].nested_fields.len(), 1);
        assert_eq!(parsed.selections[0].nested_fields[0].name, "...UserFields");
    }

    #[test]
    fn test_parse_query_with_directives() {
        let query = r"
            query($skipEmail: Boolean!) {
                users {
                    id
                    email @skip(if: $skipEmail)
                    name @include(if: true)
                }
            }
        ";
        let parsed = parse_query(query).unwrap();

        let user_fields = &parsed.selections[0].nested_fields;
        assert_eq!(user_fields.len(), 3);

        // id has no directives
        assert!(user_fields[0].directives.is_empty());

        // email has @skip
        assert_eq!(user_fields[1].directives.len(), 1);
        assert_eq!(user_fields[1].directives[0].name, "skip");

        // name has @include
        assert_eq!(user_fields[2].directives.len(), 1);
        assert_eq!(user_fields[2].directives[0].name, "include");
    }

    #[test]
    fn test_parse_query_with_alias() {
        let query = r"
            query {
                users {
                    id
                    writer: author {
                        name
                    }
                }
            }
        ";
        let parsed = parse_query(query).unwrap();

        let user_fields = &parsed.selections[0].nested_fields;
        assert_eq!(user_fields.len(), 2);

        // Check aliased field
        let aliased_field = &user_fields[1];
        assert_eq!(aliased_field.name, "author");
        assert_eq!(aliased_field.alias, Some("writer".to_string()));
    }

    #[test]
    fn test_parse_inline_fragment() {
        let query = r"
            query {
                users {
                    id
                    ... on Admin {
                        permissions
                    }
                }
            }
        ";
        let parsed = parse_query(query).unwrap();

        let user_fields = &parsed.selections[0].nested_fields;
        assert_eq!(user_fields.len(), 2);

        // Check inline fragment
        assert_eq!(user_fields[1].name, "...on Admin");
        assert_eq!(user_fields[1].nested_fields.len(), 1);
        assert_eq!(user_fields[1].nested_fields[0].name, "permissions");
    }

    // ── value_json::encode depth guard ─────────────────────────────────────────

    /// The stored `value_json` of `literal`, written as an argument, or why it was refused.
    fn encoded(literal: &str) -> Result<String, String> {
        parse_query(&format!("{{ f(a: {literal}) {{ id }} }}"))
            .map(|parsed| parsed.selections[0].arguments.iter().next().unwrap().value_json.clone())
            .map_err(|e| e.to_string())
    }

    #[test]
    fn test_serialize_value_flat_list_accepted() {
        // A flat list of scalars is well within the depth limit.
        assert_eq!(encoded(r#"[1, "hello", true]"#).unwrap(), r#"[1,"hello",true]"#);
    }

    #[test]
    fn test_serialize_value_nested_at_limit_accepted() {
        // A list nested exactly MAX_SERIALIZE_DEPTH levels — must serialize.
        let literal =
            format!("{}true{}", "[".repeat(MAX_SERIALIZE_DEPTH), "]".repeat(MAX_SERIALIZE_DEPTH));
        let result = encoded(&literal).unwrap();
        assert!(result.contains("true"), "value at limit should serialize correctly: {result}");
    }

    #[test]
    fn test_serialize_value_exceeds_depth_is_refused() {
        // A list nested MAX_SERIALIZE_DEPTH + 1 levels — must be refused.
        let n = MAX_SERIALIZE_DEPTH + 1;
        assert!(encoded(&format!("{}true{}", "[".repeat(n), "]".repeat(n))).is_err());
    }

    #[test]
    fn test_serialize_value_deeply_nested_object_is_refused() {
        // Deeply nested object should also hit the depth cap.
        let mut literal = "false".to_string();
        for i in 0..=MAX_SERIALIZE_DEPTH {
            literal = format!("{{k{i}: {literal}}}");
        }
        assert!(encoded(&literal).is_err(), "an over-limit object is refused");
    }
}

mod types_tests {

    use super::super::*;
    #[allow(unused_imports)]
    // Reason: nested test mod re-imports may not all be used by every test
    use super::*;

    #[test]
    fn test_parsed_query_signature() {
        let query = ParsedQuery {
            operation_type: "query".to_string(),
            operation_name: Some("GetUsers".to_string()),
            root_field:     "users".to_string(),
            selections:     vec![],
            variables:      vec![],
            fragments:      crate::graphql::types::Fragments::default(),
            source:         std::sync::Arc::from("{ users { id name } }"),
        };

        assert_eq!(query.signature(), "query::users");
    }

    #[test]
    fn test_parsed_query_cacheable() {
        let query = ParsedQuery {
            operation_type: "query".to_string(),
            operation_name: None,
            root_field:     "users".to_string(),
            selections:     vec![],
            variables:      vec![], // No variables = cacheable
            fragments:      crate::graphql::types::Fragments::default(),
            source:         std::sync::Arc::from("{ users { id } }"),
        };

        assert!(query.is_cacheable());
    }

    #[test]
    fn test_parsed_query_not_cacheable() {
        let query = ParsedQuery {
            operation_type: "query".to_string(),
            operation_name: None,
            root_field:     "users".to_string(),
            selections:     vec![],
            variables:      vec![VariableDefinition {
                name:          "limit".to_string(),
                var_type:      GraphQLType {
                    name:          "Int".to_string(),
                    nullable:      false,
                    list:          false,
                    list_nullable: false,
                },
                default_value: None,
            }],
            fragments:      crate::graphql::types::Fragments::default(),
            source:         std::sync::Arc::from(
                "query($limit: Int) { users(limit: $limit) { id } }",
            ),
        };

        assert!(!query.is_cacheable());
    }

    #[test]
    fn test_field_selection_response_key() {
        let field_no_alias = FieldSelection {
            name:          "author".to_string(),
            alias:         None,
            arguments:     crate::graphql::Arguments::default(),
            nested_fields: vec![],
            directives:    vec![],
        };
        assert_eq!(field_no_alias.response_key(), "author");

        let field_with_alias = FieldSelection {
            name:          "author".to_string(),
            alias:         Some("writer".to_string()),
            arguments:     crate::graphql::Arguments::default(),
            nested_fields: vec![],
            directives:    vec![],
        };
        assert_eq!(field_with_alias.response_key(), "writer");
    }

    #[test]
    fn test_graphql_argument_equality() {
        let arg1 = GraphQLArgument {
            name:       "where".to_string(),
            value_type: "object".to_string(),
            value_json: r#"{"id": 1}"#.to_string(),
        };

        let arg2 = GraphQLArgument {
            name:       "where".to_string(),
            value_type: "object".to_string(),
            value_json: r#"{"id": 1}"#.to_string(),
        };

        assert_eq!(arg1, arg2);
    }

    #[test]
    fn test_fragment_definition() {
        let fragment = FragmentDefinition {
            name:             "UserFields".to_string(),
            type_condition:   "User".to_string(),
            selections:       vec![],
            fragment_spreads: vec![],
        };

        assert_eq!(fragment.name, "UserFields");
        assert_eq!(fragment.type_condition, "User");
    }

    #[test]
    fn test_parsed_query_default() {
        let query = ParsedQuery::default();

        assert_eq!(query.operation_type, "query");
        assert_eq!(query.root_field, "");
        assert!(query.operation_name.is_none());
        assert!(query.selections.is_empty(), "{:?}", query.selections);
        assert!(query.variables.is_empty());
        assert!(query.fragments.is_empty());
    }
}

mod complexity_tests {

    use super::super::*;
    #[allow(unused_imports)]
    // Reason: nested test mod re-imports may not all be used by every test
    use super::*;

    // ── Regression tests: operation names and arguments must NOT be counted ──

    #[test]
    fn test_operation_name_not_counted_as_field() {
        let validator = RequestValidator::without_schema();
        let metrics = validator
            .analyze("query getUserPosts { users { id name } }")
            .expect("valid query");
        // "getUserPosts" is the operation name — must not count as a field.
        // Fields: users→(id, name) = complexity 3
        assert!(
            metrics.complexity <= 10,
            "operation name must not inflate complexity; got {metrics:?}"
        );
    }

    #[test]
    fn test_arguments_not_counted_as_fields() {
        let validator = RequestValidator::without_schema();
        let metrics = validator
            .analyze("{ users(limit: 10, offset: 0) { id } }")
            .expect("valid query");
        // "limit" and "offset" are arguments, NOT fields.
        assert!(
            metrics.complexity < 50,
            "arguments must not be counted as fields; got {metrics:?}"
        );
    }

    // ── Depth ──

    #[test]
    fn test_simple_query_depth() {
        let validator = RequestValidator::without_schema();
        let metrics = validator.analyze("{ users { id name } }").expect("valid");
        assert_eq!(metrics.depth, 2);
    }

    #[test]
    fn test_deeply_nested_query_depth() {
        let validator = RequestValidator::without_schema();
        let query = "{ a { b { c { d { e { f { g { h } } } } } } } }";
        let metrics = validator.analyze(query).expect("valid");
        assert!(metrics.depth >= 8, "expected depth ≥ 8, got {}", metrics.depth);
    }

    #[test]
    fn test_depth_validation_pass() {
        let validator = RequestValidator::without_schema().with_max_depth(5);
        validator
            .validate_query("{ user { id } }")
            .unwrap_or_else(|e| panic!("expected Ok: {e}"));
    }

    #[test]
    fn test_depth_validation_fail() {
        let validator = RequestValidator::without_schema().with_max_depth(3);
        let deep = "{ user { profile { settings { theme } } } }";
        let result = validator.validate_query(deep);
        assert!(
            matches!(result, Err(ComplexityValidationError::QueryTooDeep { .. })),
            "expected QueryTooDeep, got: {result:?}"
        );
    }

    // ── Fragment depth bypass ──

    #[test]
    fn test_fragment_depth_bypass_blocked() {
        let validator = RequestValidator::without_schema().with_max_depth(3);
        let query = "
            fragment Deep on User { a { b { c { d { e } } } } }
            query { ...Deep }
        ";
        assert!(
            validator.validate_query(query).is_err(),
            "fragment depth bypass must be blocked"
        );
    }

    #[test]
    fn test_shallow_fragment_allowed() {
        let validator = RequestValidator::without_schema().with_max_depth(5);
        let query = "
            fragment UserFields on User { id name email }
            query { user { ...UserFields } }
        ";
        validator.validate_query(query).unwrap_or_else(|e| panic!("expected Ok: {e}"));
    }

    // ── Complexity ──

    #[test]
    fn test_complexity_validation_pass() {
        let validator = RequestValidator::without_schema().with_max_complexity(20);
        validator
            .validate_query("query { user { id name email } }")
            .unwrap_or_else(|e| panic!("expected Ok: {e}"));
    }

    #[test]
    fn test_pagination_limit_multiplier() {
        let validator = RequestValidator::without_schema().with_max_complexity(50);
        let query = "query { users(first: 100) { id name } }";
        assert!(
            validator.validate_query(query).is_err(),
            "high pagination limits must increase complexity"
        );
    }

    #[test]
    fn test_nested_list_multiplier() {
        let validator = RequestValidator::without_schema().with_max_complexity(50);
        let query = "query { users(first: 10) { friends(first: 10) { id } } }";
        assert!(
            validator.validate_query(query).is_err(),
            "nested list multipliers must compound"
        );
    }

    /// #869: the multiplier must apply when pagination arguments arrive as
    /// variables — the shape every Relay/Apollo client uses. The variable form
    /// must score exactly as the behaviourally identical literal form.
    #[test]
    fn pagination_multiplier_applies_to_variable_arguments() {
        let validator = RequestValidator::without_schema().with_max_complexity(100);
        let literal = "query { users(first: 100) { posts(first: 100) { id } } }";
        let variable = "query Q($a: Int, $b: Int) { users(first: $a) { posts(first: $b) { id } } }";
        let vars = serde_json::json!({"a": 100, "b": 100});

        let literal_doc = crate::graphql::parse_graphql_document(literal).expect("valid query");
        let variable_doc = crate::graphql::parse_graphql_document(variable).expect("valid query");

        let literal_verdict = validator.validate_query_doc(&literal_doc, None);
        let variable_verdict = validator.validate_query_doc(&variable_doc, Some(&vars));
        assert!(literal_verdict.is_err(), "literal form must exceed max_complexity");
        assert!(
            variable_verdict.is_err(),
            "variable form is behaviourally identical and must be scored identically"
        );
    }

    /// #869: a variable-valued pagination argument whose value is unavailable
    /// (or not an integer) fails closed at the clamp ceiling instead of the
    /// neutral multiplier 1.
    #[test]
    fn pagination_multiplier_fails_closed_on_unresolvable_variable() {
        let validator = RequestValidator::without_schema().with_max_complexity(100);
        let query = "query Q($n: Int) { users(first: $n) { posts(first: $n) { id } } }";
        let doc = crate::graphql::parse_graphql_document(query).expect("valid query");

        assert!(
            validator.validate_query_doc(&doc, None).is_err(),
            "no variables supplied: pagination must score at the ceiling, not 1"
        );
        let non_int = serde_json::json!({"n": "lots"});
        assert!(
            validator.validate_query_doc(&doc, Some(&non_int)).is_err(),
            "non-integer variable: pagination must score at the ceiling, not 1"
        );
    }

    // ── Overflow safety (integer-overflow DoS / fuzz no-panic invariant) ──

    /// Build `query { f0(first: 100) { f1(first: 100) { ... { scalar } } } }`
    /// with `levels` nested multiplier fields. Each `first: 100` compounds
    /// multiplicatively in the complexity scorer, so ~12 levels score past
    /// `usize::MAX` (100^12 ≈ 1e24).
    fn deep_multiplied_query(levels: usize) -> String {
        let mut inner = String::from("scalar");
        for i in 0..levels {
            inner = format!("f{i}(first: 100) {{ {inner} }}");
        }
        format!("query {{ {inner} }}")
    }

    #[test]
    fn analyze_saturates_instead_of_overflowing_on_deep_pagination() {
        // `analyze()` has no depth pre-check, so the scorer walks the full tree.
        // The compounding multiplier must saturate at usize::MAX, never panic
        // (the fuzz invariant) nor wrap to a small value.
        let validator = RequestValidator::without_schema();
        let metrics = validator
            .analyze(&deep_multiplied_query(12))
            .expect("deep query must analyze without panicking");
        assert_eq!(
            metrics.complexity,
            usize::MAX,
            "overflowing complexity must saturate, not wrap"
        );
    }

    #[test]
    fn validate_fails_closed_on_overflowing_complexity() {
        // With depth validation off, the deep query reaches the complexity gate.
        // A saturated score must FAIL CLOSED (rejected) — never wrap under the
        // limit and slip through.
        let validator = RequestValidator::without_schema()
            .with_max_complexity(100)
            .with_depth_validation(false);
        let result = validator.validate_query(&deep_multiplied_query(12));
        assert!(
            matches!(result, Err(ComplexityValidationError::QueryTooComplex { .. })),
            "overflowing query must be rejected, got {result:?}"
        );
    }

    // ── Aliases ──

    /// An inline fragment's fields are scored as fields, not as a spread of a fragment the
    /// document does not define (which scores the depth limit).
    #[test]
    fn an_inline_fragment_scores_its_fields() {
        let validator = RequestValidator::without_schema();
        let inline = validator.analyze("{ users { ... on User { id name } } }").expect("parses");
        let direct = validator.analyze("{ users { id name } }").expect("parses");
        assert_eq!(inline.complexity, direct.complexity);
        assert!(inline.depth <= direct.depth + 1, "{inline:?}");
    }

    #[test]
    fn test_alias_count_within_limit() {
        let validator = RequestValidator::without_schema().with_max_aliases(5);
        let query = "query { a: user { id } b: user { id } c: user { id } }";
        validator.validate_query(query).unwrap_or_else(|e| panic!("expected Ok: {e}"));
    }

    #[test]
    fn test_alias_count_exceeds_limit() {
        let validator = RequestValidator::without_schema().with_max_aliases(2);
        let query = "query { a: user { id } b: user { id } c: user { id } }";
        assert!(
            matches!(
                validator.validate_query(query),
                Err(ComplexityValidationError::TooManyAliases {
                    actual_aliases: 3,
                    ..
                })
            ),
            "should report alias count"
        );
    }

    #[test]
    fn test_default_alias_limit_is_30() {
        let validator = RequestValidator::without_schema();
        let fields_30: String = (0..30).fold(String::new(), |mut s, i| {
            use std::fmt::Write;
            let _ = write!(s, "f{i}: user {{ id }} ");
            s
        });
        validator
            .validate_query(&format!("query {{ {fields_30} }}"))
            .unwrap_or_else(|e| panic!("expected Ok for 30 aliases: {e}"));

        let fields_31: String = (0..31).fold(String::new(), |mut s, i| {
            use std::fmt::Write;
            let _ = write!(s, "f{i}: user {{ id }} ");
            s
        });
        let result_31 = validator.validate_query(&format!("query {{ {fields_31} }}"));
        assert!(
            matches!(result_31, Err(ComplexityValidationError::TooManyAliases { .. })),
            "expected TooManyAliases for 31 aliases, got: {result_31:?}"
        );
    }

    // ── Parse errors ──

    #[test]
    fn test_empty_query_rejected() {
        let validator = RequestValidator::without_schema();
        let r1 = validator.validate_query("");
        assert!(
            matches!(r1, Err(ComplexityValidationError::MalformedQuery(_))),
            "expected MalformedQuery for empty string, got: {r1:?}"
        );
        let r2 = validator.validate_query("   ");
        assert!(
            matches!(r2, Err(ComplexityValidationError::MalformedQuery(_))),
            "expected MalformedQuery for whitespace, got: {r2:?}"
        );
    }

    #[test]
    fn test_malformed_query_rejected() {
        let validator = RequestValidator::without_schema();
        let result = validator.validate_query("{ invalid query {{}}");
        assert!(
            matches!(result, Err(ComplexityValidationError::MalformedQuery(_))),
            "expected MalformedQuery, got: {result:?}"
        );
    }

    // ── Variables ──

    #[test]
    fn test_valid_variables() {
        let validator = RequestValidator::without_schema();
        let vars = serde_json::json!({"id": "123"});
        validator
            .validate_variables(Some(&vars))
            .unwrap_or_else(|e| panic!("expected Ok: {e}"));
    }

    #[test]
    fn test_invalid_variables_not_object() {
        let validator = RequestValidator::without_schema();
        let vars = serde_json::json!([1, 2, 3]);
        let result = validator.validate_variables(Some(&vars));
        assert!(
            matches!(result, Err(ComplexityValidationError::InvalidVariables(_))),
            "expected InvalidVariables, got: {result:?}"
        );
    }

    #[test]
    fn test_validate_variables_too_many() {
        let validator = RequestValidator::without_schema();
        // Build an object with MAX_VARIABLES_COUNT + 1 keys — must be rejected.
        let vars: serde_json::Value = serde_json::Value::Object(
            (0..=MAX_VARIABLES_COUNT)
                .map(|i| (format!("v{i}"), serde_json::Value::Null))
                .collect(),
        );
        let result = validator.validate_variables(Some(&vars));
        assert!(
            matches!(result, Err(ComplexityValidationError::InvalidVariables(_))),
            "expected InvalidVariables for too-many-variables, got: {result:?}"
        );
    }

    #[test]
    fn test_validate_variables_at_limit_is_ok() {
        let validator = RequestValidator::without_schema();
        // Exactly MAX_VARIABLES_COUNT keys — must be accepted.
        let vars: serde_json::Value = serde_json::Value::Object(
            (0..MAX_VARIABLES_COUNT)
                .map(|i| (format!("v{i}"), serde_json::Value::Null))
                .collect(),
        );
        validator
            .validate_variables(Some(&vars))
            .unwrap_or_else(|e| panic!("expected Ok at limit, got: {e}"));
    }

    // ── Disabled validation ──

    #[test]
    fn test_disable_depth_and_complexity_validation() {
        let validator = RequestValidator::without_schema()
            .with_depth_validation(false)
            .with_complexity_validation(false)
            .with_max_depth(1)
            .with_max_complexity(1);
        let deep = "{ a { b { c { d { e { f } } } } } }";
        validator
            .validate_query(deep)
            .unwrap_or_else(|e| panic!("expected Ok when depth/complexity disabled: {e}"));
    }

    // ── Boundary / mutation-test sentinels ──

    #[test]
    fn test_complexity_at_limit_is_allowed() {
        let validator = RequestValidator::without_schema().with_max_complexity(3);
        validator
            .validate_query("query { a b c }")
            .unwrap_or_else(|e| panic!("complexity == max must be allowed: {e}"));
    }

    #[test]
    fn test_complexity_just_over_limit_is_rejected() {
        let validator = RequestValidator::without_schema().with_max_complexity(3);
        assert!(
            matches!(
                validator.validate_query("query { a b c d }"),
                Err(ComplexityValidationError::QueryTooComplex { .. })
            ),
            "complexity > max must be rejected"
        );
    }

    #[test]
    fn test_depth_at_limit_is_allowed() {
        let validator = RequestValidator::without_schema().with_max_depth(3);
        validator
            .validate_query("{ a { b { c } } }")
            .unwrap_or_else(|e| panic!("depth == max must be allowed: {e}"));
    }

    #[test]
    fn test_depth_just_over_limit_is_rejected() {
        let validator = RequestValidator::without_schema().with_max_depth(3);
        assert!(
            matches!(
                validator.validate_query("{ a { b { c { d } } } }"),
                Err(ComplexityValidationError::QueryTooDeep { .. })
            ),
            "depth > max must be rejected"
        );
    }

    #[test]
    fn test_skip_validation_requires_aliases_also_zero() {
        let validator = RequestValidator::without_schema()
            .with_depth_validation(false)
            .with_complexity_validation(false)
            .with_max_aliases(2);
        let query = "query { a: user { id } b: user { id } c: user { id } }";
        assert!(
            validator.validate_query(query).is_err(),
            "alias check must run even when depth/complexity validation is disabled"
        );
    }

    #[test]
    fn test_early_return_requires_depth_disabled() {
        let validator = RequestValidator::without_schema()
            .with_depth_validation(true)
            .with_complexity_validation(false)
            .with_max_aliases(0)
            .with_max_depth(2);
        assert!(
            matches!(
                validator.validate_query("{ a { b { c } } }"),
                Err(ComplexityValidationError::QueryTooDeep { .. })
            ),
            "depth validation must still run when only complexity is disabled"
        );
    }

    #[test]
    fn test_early_return_requires_complexity_disabled() {
        let validator = RequestValidator::without_schema()
            .with_depth_validation(false)
            .with_complexity_validation(true)
            .with_max_aliases(0)
            .with_max_complexity(2);
        assert!(
            matches!(
                validator.validate_query("query { users(first: 100) { id name } }"),
                Err(ComplexityValidationError::QueryTooComplex { .. })
            ),
            "complexity validation must still run when only depth is disabled"
        );
    }

    #[test]
    fn test_deep_fragment_recursion_guard() {
        let validator = RequestValidator::without_schema().with_max_depth(5);
        let mut query = String::from("query { ...F0 }\n");
        for i in 0..34_usize {
            use std::fmt::Write;
            let _ = writeln!(query, "fragment F{i} on T {{ ...F{} }}", i + 1);
        }
        query.push_str("fragment F34 on T { id }\n");
        assert!(
            validator.validate_query(&query).is_err(),
            "deeply nested fragment chain must be rejected by recursion guard"
        );
    }

    #[test]
    fn test_nested_aliases_counted_correctly() {
        let validator = RequestValidator::without_schema().with_max_aliases(3);
        assert!(
            matches!(
                validator.validate_query("query { a: user { id } b: user { c: name d: email } }"),
                Err(ComplexityValidationError::TooManyAliases {
                    actual_aliases: 4,
                    ..
                })
            ),
            "nested aliases must be summed, not subtracted"
        );
    }

    // ── from_config ──

    #[test]
    fn test_from_config() {
        let config = ComplexityConfig {
            max_depth:      5,
            max_complexity: 20,
            max_aliases:    3,
        };
        let validator = RequestValidator::without_schema()
            .with_max_depth(config.max_depth)
            .with_max_complexity(config.max_complexity)
            .with_max_aliases(config.max_aliases);
        // Depth-6 query should fail
        let result = validator.validate_query("{ a { b { c { d { e { f } } } } } }");
        assert!(
            matches!(result, Err(ComplexityValidationError::QueryTooDeep { .. })),
            "expected QueryTooDeep for depth-6 query with max 5, got: {result:?}"
        );
    }

    // ── Fragment-spread amplification & cycles (audit H4 DoS) ──

    /// Builds the audit's worker-pinning construction: `chain` fragments where
    /// each spreads the next `branch` times, fronted by `query { ...f0 }`.
    /// Without memoization this forces `branch^chain` recursive walks
    /// (`31`/`2` ≈ 2.1 billion, ~88 s single-threaded). With memoization each
    /// fragment is walked once.
    fn fragment_bomb(chain: usize, branch: usize) -> String {
        use std::fmt::Write;
        let mut q = String::from("query { ...f0 }\n");
        for i in 0..chain {
            let spreads = (0..branch).fold(String::new(), |mut s, _| {
                let _ = write!(s, "...f{} ", i + 1);
                s
            });
            let _ = writeln!(q, "fragment f{i} on T {{ {spreads} }}");
        }
        // Terminal fragment with a scalar leaf so the chain is well-formed.
        let _ = writeln!(q, "fragment f{chain} on T {{ leaf }}");
        q
    }

    #[test]
    fn fragment_amplification_does_not_pin_the_worker() {
        // The validation step itself must stay cheap regardless of fragment
        // topology. Pre-fix this call runs for ~88 s; memoized it is sub-ms. A
        // generous 2 s bound catches a regression without flaking under load.
        let validator = RequestValidator::without_schema();
        let query = fragment_bomb(31, 2);
        let start = std::time::Instant::now();
        let result = validator.validate_query(&query);
        let elapsed = start.elapsed();
        assert!(
            elapsed < std::time::Duration::from_secs(2),
            "complexity validation must be bounded; took {elapsed:?}"
        );
        // Depth ~31 also exceeds the default max_depth (10), so it is rejected.
        assert!(
            matches!(result, Err(ComplexityValidationError::QueryTooDeep { .. })),
            "deep fragment chain must be rejected, got: {result:?}"
        );
    }

    #[test]
    fn fragment_cycle_is_rejected_not_recursed() {
        // A→B→A is invalid GraphQL and a non-terminating walk pre-fix; the
        // analyzer must terminate and reject (over-limit), never hang or
        // overflow the stack.
        let validator = RequestValidator::without_schema();
        let query = "
            query { ...A }
            fragment A on T { ...B }
            fragment B on T { ...A }
        ";
        let start = std::time::Instant::now();
        let result = validator.validate_query(query);
        assert!(
            start.elapsed() < std::time::Duration::from_secs(2),
            "fragment cycle must terminate quickly"
        );
        assert!(
            result.is_err(),
            "fragment cycle must be rejected as over-limit, got: {result:?}"
        );
    }

    #[test]
    fn self_referential_fragment_is_rejected() {
        let validator = RequestValidator::without_schema();
        let query = "query { ...A } fragment A on T { x ...A }";
        let result = validator.validate_query(query);
        assert!(result.is_err(), "self-referential fragment must be rejected, got: {result:?}");
    }

    #[test]
    fn aliases_inside_spread_fragments_are_counted() {
        // Pre-fix the alias counter scored fragment spreads as 0, so aliases
        // hidden in a fragment spread N times bypassed the limit entirely. Now
        // each spread contributes the fragment's aliases per occurrence:
        // 3 spreads × 2 aliases = 6.
        let validator = RequestValidator::without_schema().with_max_aliases(5);
        let query = "
            query { ...F ...F ...F }
            fragment F on T { x: a y: b }
        ";
        assert!(
            matches!(
                validator.validate_query(query),
                Err(ComplexityValidationError::TooManyAliases {
                    actual_aliases: 6,
                    ..
                })
            ),
            "aliases expanded from fragment spreads must count toward the limit"
        );
    }

    #[test]
    fn shared_fragment_metrics_are_consistent_when_memoized() {
        // A fragment spread twice must contribute its metrics once per
        // occurrence (memoized, no drift): complexity for `...F ...F` is exactly
        // double a single `...F`, depth is unchanged.
        let validator = RequestValidator::without_schema();
        let once = validator.analyze("query { ...F } fragment F on T { a b c }").expect("valid");
        let twice = validator
            .analyze("query { ...F ...F } fragment F on T { a b c }")
            .expect("valid");
        assert_eq!(once.depth, 2, "single spread depth");
        assert_eq!(once.complexity, 3, "single spread complexity (a,b,c)");
        assert_eq!(twice.depth, once.depth, "spreading twice must not change depth");
        assert_eq!(twice.complexity, once.complexity * 2, "each spread contributes once");
    }

    // ── Cost estimation for per-tenant budgets (#379) ──

    fn cost(query: &str, weights: &[(&str, usize)]) -> usize {
        let doc = parse_graphql_document(query).expect("valid query");
        let map: std::collections::BTreeMap<String, usize> =
            weights.iter().map(|(k, v)| ((*k).to_string(), *v)).collect();
        estimate_query_cost_without_schema(&doc, &map, None)
    }

    #[test]
    fn cost_with_no_overrides_equals_complexity() {
        let query = "{ users(limit: 10) { id name } posts { id } }";
        let complexity =
            RequestValidator::without_schema().analyze(query).expect("valid").complexity;
        assert_eq!(
            cost(query, &[]),
            complexity,
            "cost must equal the complexity score when there are no @cost overrides"
        );
    }

    #[test]
    fn root_cost_override_replaces_subtree() {
        // No override: users = 1 + (id, name, email = 3) = 4.
        assert_eq!(cost("{ users { id name email } }", &[]), 4);
        // @cost(weight: 100) on `users` replaces the whole subtree cost.
        assert_eq!(cost("{ users { id name email } }", &[("users", 100)]), 100);
    }

    #[test]
    fn override_targets_only_the_named_root_field() {
        // `users` overridden to 50; `posts` still walked (1 + id = 2).
        assert_eq!(cost("{ users { id } posts { id } }", &[("users", 50)]), 52);
    }

    #[test]
    fn cost_includes_pagination_multiplier_when_not_overridden() {
        // users(limit: 10) = 1 + 1 * 10 = 11.
        assert_eq!(cost("{ users(limit: 10) { id } }", &[]), 11);
    }
}

/// No document a client sends can panic the parser, and every well-formed one is read as the
/// specification reads it (#976).
///
/// The inputs are reduced fuzz artifacts: graphql-parser 0.4 sliced a block string indented
/// with multi-byte whitespace mid-codepoint (#976, run 30736254002); cynic-parser 0.11 did the
/// same, unwrapped an integer literal too large for an `i64`, and reached `unreachable!()` on a
/// NUL inside a block string. Non-ASCII whitespace is not GraphQL whitespace (§ 2.1.7), so a
/// line indented with it has no indentation and the character stays in the value (§ 2.9.4).
mod parser_robustness {

    #![allow(clippy::unwrap_used)] // Reason: test code, panics are acceptable

    use super::super::{
        complexity::{RequestValidator, parse_graphql_document},
        parse_query,
    };

    /// A block string whose second line is indented with U+00A0 (NBSP, 2 bytes) while its
    /// first is indented with one ASCII space.
    const NBSP_INDENT: &str = "{ a(t: \"\"\"\n x\n\u{a0}y\n\"\"\") { id } }";

    /// U+2006 (SIX-PER-EM SPACE, 3 bytes): a different width.
    const EM_SPACE_INDENT: &str = "{ a(t: \"\"\"\n  x\n\u{2006}y\n\"\"\") { id } }";

    /// The value of the root field's first argument, as its JSON.
    fn first_argument(document: &str) -> String {
        let parsed = parse_query(document).unwrap_or_else(|e| panic!("{document:?}: {e}"));
        parsed.selections[0].arguments.iter().next().unwrap().value_json.clone()
    }

    #[test]
    fn a_block_string_indented_with_non_ascii_whitespace_is_read_as_written() {
        assert_eq!(first_argument(NBSP_INDENT), r#"" x\n y""#.replace(" y", "\u{a0}y"));
        assert_eq!(first_argument(EM_SPACE_INDENT), r#""  x\n y""#.replace(" y", "\u{2006}y"));
    }

    #[test]
    fn every_entry_point_reads_it() {
        let validator = RequestValidator::without_schema();
        validator.validate_query(NBSP_INDENT).unwrap();
        validator.analyze_with_variables(NBSP_INDENT, None).unwrap();
    }

    #[test]
    fn ordinary_block_strings_still_parse() {
        assert_eq!(
            first_argument("{ a(t: \"\"\"\n  hello\n    world\n\"\"\") { id } }"),
            r#""hello\n  world""#
        );
        assert_eq!(first_argument("{ a(t: \"x\u{a0}y\") { id } }"), "\"x\u{a0}y\"");
        assert_eq!(
            first_argument("{ a(t: \"\"\"\n  x\u{a0}y\n  z\n\"\"\") { id } }"),
            "\"x\u{a0}y\\nz\""
        );
    }

    /// Any Unicode scalar value is a source character (§ 2.1.1, September 2025 edition), so a
    /// NUL is block-string content like any other.
    #[test]
    fn a_nul_inside_a_block_string_is_read_not_a_panic() {
        let value = first_argument("{a(t: \"\"\",\0\0\0\0\0\0\0\"\"\") { id } }");
        assert_eq!(serde_json::from_str::<String>(&value).unwrap(), ",\0\0\0\0\0\0\0");
    }

    #[test]
    fn a_number_out_of_range_is_refused_with_its_position() {
        for (document, kind) in [
            ("{ users(limit: 99999999999999999999) { id } }", "integer"),
            ("{ users(ratio: 1e400) { id } }", "number"),
        ] {
            let error = parse_query(document).unwrap_err().to_string();
            assert!(
                error.contains(kind) && error.contains("out of range") && error.contains("1:16"),
                "{document}: {error}"
            );
        }
    }

    #[test]
    fn a_type_system_definition_in_a_request_is_refused() {
        let error = parse_graphql_document("type Foo { a: Int } { users { id } }").unwrap_err();
        assert!(error.to_string().contains("type Foo"), "{error}");
    }
}

/// #1562: inside a request's scope a document is parsed once, and only a call with
/// the same source shares it.
mod document_scope {
    #![allow(clippy::unwrap_used)] // Reason: test code, panics are acceptable

    use std::sync::Arc;

    use super::super::complexity::{
        DocumentCache, document_parses_on_this_thread, document_scope, parse_graphql_document,
    };

    #[tokio::test]
    async fn the_same_source_shares_one_parse() {
        document_scope(async {
            let before = document_parses_on_this_thread();
            let first = parse_graphql_document("{ users { id } }").unwrap();
            let again = parse_graphql_document("{ users { id } }").unwrap();
            assert!(Arc::ptr_eq(&first, &again), "the second call reads the first parse");
            assert_eq!(document_parses_on_this_thread() - before, 1, "one parse");
        })
        .await;
    }

    #[tokio::test]
    async fn another_source_gets_its_own_document() {
        document_scope(async {
            let users = parse_graphql_document("{ users { id } }").unwrap();
            let posts = parse_graphql_document("{ posts { id } }").unwrap();
            let fresh = crate::graphql::complexity::parse_graphql_document("{ posts { id } }");
            let root =
                |doc: &crate::graphql::SharedDocument| doc.operations[0].selections[0].name.clone();
            assert_eq!(root(&users), "users");
            assert_eq!(
                root(&posts),
                "posts",
                "a different source is not answered with the kept document"
            );
            assert_eq!(root(&fresh.unwrap()), "posts", "it is answered with its own");
            let users_again = parse_graphql_document("{ users { id } }").unwrap();
            assert!(Arc::ptr_eq(&users, &users_again), "and does not displace the request's");
        })
        .await;
    }

    #[tokio::test]
    async fn a_nested_scope_joins_the_open_one() {
        document_scope(async {
            let before = document_parses_on_this_thread();
            parse_graphql_document("{ users { id } }").unwrap();
            document_scope(async { parse_graphql_document("{ users { id } }").unwrap() }).await;
            assert_eq!(document_parses_on_this_thread() - before, 1, "the inner scope reuses it");
        })
        .await;
    }

    /// A kept document answers only for the source it was parsed from: an entry under
    /// a source's key that holds another source is a miss, and the source is parsed.
    #[tokio::test]
    async fn a_kept_document_answers_only_for_its_own_source() {
        let documents = DocumentCache::new(8);
        let posts = parse_graphql_document("{ posts { id } }").unwrap();
        documents.0.insert(
            DocumentCache::key("{ users { id } }"),
            Arc::new(("{ posts { id } }".into(), posts)),
        );
        let before = document_parses_on_this_thread();
        let users = documents.scope(async { parse_graphql_document("{ users { id } }") }).await;
        assert_eq!(users.unwrap().operations[0].selections[0].name, "users");
        assert_eq!(document_parses_on_this_thread() - before, 1, "parsed, not read from the entry");
    }

    /// A scope a transport opened without the cache reads it once the executor joins: a
    /// transport that opens only `document_scope` still shares the executor's documents.
    #[tokio::test]
    async fn a_scope_joined_with_the_cache_reads_it_from_then_on() {
        let documents = DocumentCache::new(8);
        let before = document_parses_on_this_thread();
        for _ in 0..2 {
            document_scope(documents.scope(async {
                parse_graphql_document("{ users { id } }").unwrap();
            }))
            .await;
        }
        assert_eq!(document_parses_on_this_thread() - before, 1, "the second request reads it");
    }

    #[test]
    fn outside_a_scope_every_call_parses() {
        let before = document_parses_on_this_thread();
        parse_graphql_document("{ users { id } }").unwrap();
        parse_graphql_document("{ users { id } }").unwrap();
        assert_eq!(document_parses_on_this_thread() - before, 2, "nothing is kept");
    }
}

mod page_streamed_root_tests {
    #![allow(clippy::unwrap_used)] // Reason: test code, panics are acceptable

    use crate::graphql::{document::page_streamed_root, parse_graphql_document};

    /// The paged document's operation: its declared variables and the streamed root's
    /// arguments, each by name, in order.
    fn paged(source: &str, operation: Option<&str>, key: &str) -> (Vec<String>, Vec<String>) {
        let text = page_streamed_root(source, operation, key).unwrap();
        let document = parse_graphql_document(&text).unwrap_or_else(|e| panic!("{text}: {e}"));
        let op = document
            .operations
            .iter()
            .find(|op| op.name.as_deref() == operation || operation.is_none())
            .unwrap();
        let root = op.selections.iter().find(|s| s.response_key() == key).unwrap();
        (
            op.variables.iter().map(|v| v.name.clone()).collect(),
            root.arguments.iter().map(|a| format!("{}={}", a.name, a.value_json)).collect(),
        )
    }

    #[test]
    fn a_bare_selection_set_becomes_a_query_declaring_the_page() {
        let (declared, written) = paged("{ items @stream(initialCount: 2) { id } }", None, "items");
        assert_eq!(declared, ["limit", "offset"]);
        assert_eq!(written, [r#"limit={"$var":"limit"}"#, r#"offset={"$var":"offset"}"#]);
    }

    #[test]
    fn a_written_limit_and_offset_are_replaced_and_other_arguments_kept() {
        let (declared, written) = paged(
            "query Q($w: JSON) { items(where: $w, limit: 9, offset: 3) @stream { id } }",
            Some("Q"),
            "items",
        );
        assert_eq!(declared, ["w", "limit", "offset"]);
        assert_eq!(
            written,
            [
                r#"where={"$var":"w"}"#,
                r#"limit={"$var":"limit"}"#,
                r#"offset={"$var":"offset"}"#
            ]
        );
    }

    #[test]
    fn the_field_is_found_by_its_response_key_in_the_named_operation() {
        let source = "query A { items @stream { id } } query B { first: items { id } \
                      second: items @stream { id } }";
        let (declared, written) = paged(source, Some("B"), "second");
        assert_eq!(declared, ["limit", "offset"]);
        assert_eq!(written.len(), 2);
        let text = page_streamed_root(source, Some("B"), "second").unwrap();
        assert!(text.contains("first: items { id }"), "only the streamed field is paged: {text}");
        assert!(text.contains("query A { items @stream { id } }"), "{text}");
    }

    #[test]
    fn an_operation_that_declares_the_page_variables_is_refused() {
        let err = page_streamed_root("query($limit: Int) { items @stream { id } }", None, "items")
            .unwrap_err();
        assert!(err.to_string().contains("`$limit` is already declared"), "{err}");
    }
}

mod page_streamed_root_unused_tests {
    #![allow(clippy::unwrap_used)] // Reason: test code, panics are acceptable

    use crate::graphql::{document::page_streamed_root, parse_graphql_document};

    fn declared(source: &str) -> Vec<String> {
        let text = page_streamed_root(source, None, "items").unwrap();
        let document = parse_graphql_document(&text).unwrap_or_else(|e| panic!("{text}: {e}"));
        document.operations[0].variables.iter().map(|v| v.name.clone()).collect()
    }

    // A variable only the replaced `limit` referenced is no longer declared (§ 5.8.4).
    #[test]
    fn a_variable_only_the_replaced_argument_used_is_dropped() {
        assert_eq!(
            declared("query($n: Int = 3) { items(limit: $n) @stream { id } }"),
            ["limit", "offset"]
        );
    }

    // One the operation still uses elsewhere stays: in another argument, a directive, or a
    // fragment it spreads.
    #[test]
    fn a_variable_still_used_elsewhere_is_kept() {
        assert_eq!(
            declared("query($n: Int) { items(limit: $n, first: $n) @stream { id } }"),
            ["n", "limit", "offset"]
        );
        assert_eq!(
            declared("query($n: Int) { items(limit: $n) @stream(initialCount: $n) { id } }"),
            ["n", "limit", "offset"]
        );
        assert_eq!(
            declared(
                "query($n: Int) { items(offset: $n) @stream { ...F } } \
                 fragment F on Item { tag(at: $n) }"
            ),
            ["n", "limit", "offset"]
        );
    }
}
