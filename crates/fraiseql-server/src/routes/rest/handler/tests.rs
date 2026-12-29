//! Tests for the `handler` module.

#![allow(clippy::unwrap_used)] // Reason: test code
#![allow(clippy::missing_panics_doc)] // Reason: test code

// ---------------------------------------------------------------------------
// routing tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod routing {
    use super::super::routing::match_route_path;
    use crate::routes::rest::resource::{
        HttpMethod, RestResource, RestRoute, RestRouteTable, RouteSource,
    };

    fn make_test_route_table() -> RestRouteTable {
        RestRouteTable {
            base_path:   "/rest/v1".to_string(),
            resources:   vec![RestResource {
                name:      "users".to_string(),
                type_name: "User".to_string(),
                id_arg:    Some("id".to_string()),
                routes:    vec![
                    RestRoute {
                        method:          HttpMethod::Get,
                        path:            "/users".to_string(),
                        source:          RouteSource::Query {
                            name: "users".to_string(),
                        },
                        update_coverage: None,
                        success_status:  200,
                    },
                    RestRoute {
                        method:          HttpMethod::Get,
                        path:            "/users/{id}".to_string(),
                        source:          RouteSource::Query {
                            name: "user".to_string(),
                        },
                        update_coverage: None,
                        success_status:  200,
                    },
                    RestRoute {
                        method:          HttpMethod::Post,
                        path:            "/users".to_string(),
                        source:          RouteSource::Mutation {
                            name: "createUser".to_string(),
                        },
                        update_coverage: None,
                        success_status:  201,
                    },
                    RestRoute {
                        method:          HttpMethod::Put,
                        path:            "/users/{id}".to_string(),
                        source:          RouteSource::Mutation {
                            name: "updateUser".to_string(),
                        },
                        update_coverage: None,
                        success_status:  200,
                    },
                    RestRoute {
                        method:          HttpMethod::Patch,
                        path:            "/users/{id}".to_string(),
                        source:          RouteSource::Mutation {
                            name: "updateUser".to_string(),
                        },
                        update_coverage: None,
                        success_status:  200,
                    },
                    RestRoute {
                        method:          HttpMethod::Patch,
                        path:            "/users/{id}/update-email".to_string(),
                        source:          RouteSource::Mutation {
                            name: "updateUserEmail".to_string(),
                        },
                        update_coverage: None,
                        success_status:  200,
                    },
                    RestRoute {
                        method:          HttpMethod::Delete,
                        path:            "/users/{id}".to_string(),
                        source:          RouteSource::Mutation {
                            name: "deleteUser".to_string(),
                        },
                        update_coverage: None,
                        success_status:  204,
                    },
                    RestRoute {
                        method:          HttpMethod::Post,
                        path:            "/users/{id}/archive".to_string(),
                        source:          RouteSource::Mutation {
                            name: "archiveUser".to_string(),
                        },
                        update_coverage: None,
                        success_status:  200,
                    },
                ],
            }],
            diagnostics: Vec::new(),
        }
    }

    #[test]
    fn resolve_collection_get() {
        let table = make_test_route_table();
        let resolved = table.resolve("/users", HttpMethod::Get).unwrap();
        assert_eq!(
            resolved.route.source,
            RouteSource::Query {
                name: "users".to_string(),
            }
        );
        assert!(resolved.path_params.is_empty(), "{:?}", resolved.path_params);
    }

    #[test]
    fn resolve_single_get() {
        let table = make_test_route_table();
        let resolved = table.resolve("/users/42", HttpMethod::Get).unwrap();
        assert_eq!(
            resolved.route.source,
            RouteSource::Query {
                name: "user".to_string(),
            }
        );
        assert_eq!(resolved.path_params.len(), 1);
        assert_eq!(resolved.path_params[0], ("id".to_string(), "42".to_string()));
    }

    #[test]
    fn resolve_post_collection() {
        let table = make_test_route_table();
        let resolved = table.resolve("/users", HttpMethod::Post).unwrap();
        assert_eq!(
            resolved.route.source,
            RouteSource::Mutation {
                name: "createUser".to_string(),
            }
        );
    }

    #[test]
    fn resolve_put_single() {
        let table = make_test_route_table();
        let resolved = table.resolve("/users/42", HttpMethod::Put).unwrap();
        assert_eq!(
            resolved.route.source,
            RouteSource::Mutation {
                name: "updateUser".to_string(),
            }
        );
    }

    #[test]
    fn resolve_patch_single() {
        let table = make_test_route_table();
        let resolved = table.resolve("/users/42", HttpMethod::Patch).unwrap();
        assert_eq!(
            resolved.route.source,
            RouteSource::Mutation {
                name: "updateUser".to_string(),
            }
        );
    }

    #[test]
    fn resolve_patch_nested() {
        let table = make_test_route_table();
        let resolved = table.resolve("/users/42/update-email", HttpMethod::Patch).unwrap();
        assert_eq!(
            resolved.route.source,
            RouteSource::Mutation {
                name: "updateUserEmail".to_string(),
            }
        );
        assert_eq!(resolved.path_params.len(), 1);
    }

    #[test]
    fn resolve_delete_single() {
        let table = make_test_route_table();
        let resolved = table.resolve("/users/42", HttpMethod::Delete).unwrap();
        assert_eq!(
            resolved.route.source,
            RouteSource::Mutation {
                name: "deleteUser".to_string(),
            }
        );
    }

    #[test]
    fn resolve_post_action() {
        let table = make_test_route_table();
        let resolved = table.resolve("/users/42/archive", HttpMethod::Post).unwrap();
        assert_eq!(
            resolved.route.source,
            RouteSource::Mutation {
                name: "archiveUser".to_string(),
            }
        );
    }

    #[test]
    fn resolve_not_found() {
        let table = make_test_route_table();
        assert!(table.resolve("/nonexistent", HttpMethod::Get).is_none());
    }

    #[test]
    fn resolve_wrong_method() {
        let table = make_test_route_table();
        assert!(table.resolve("/users", HttpMethod::Delete).is_none());
    }

    #[test]
    fn match_route_path_static() {
        let path_params = match_route_path("/users", &["users"]);
        assert!(path_params.is_some());
        let params = path_params.unwrap();
        assert!(params.is_empty(), "{params:?}");
    }

    #[test]
    fn match_route_path_dynamic() {
        let path_params = match_route_path("/users/{id}", &["users", "42"]);
        assert!(path_params.is_some());
        let params = path_params.unwrap();
        assert_eq!(params.len(), 1);
        assert_eq!(params[0], ("id".to_string(), "42".to_string()));
    }

    #[test]
    fn match_route_path_multiple_params() {
        let path_params =
            match_route_path("/users/{uid}/posts/{pid}", &["users", "1", "posts", "2"]);
        assert!(path_params.is_some());
        let params = path_params.unwrap();
        assert_eq!(params.len(), 2);
        assert_eq!(params[0].0, "uid");
        assert_eq!(params[1].0, "pid");
    }

    #[test]
    fn match_route_path_mismatch() {
        let path_params = match_route_path("/users/{id}", &["posts", "42"]);
        assert!(path_params.is_none());
    }

    #[test]
    fn match_route_path_wrong_segment_count() {
        let path_params = match_route_path("/users/{id}", &["users"]);
        assert!(path_params.is_none());
    }
}

// ---------------------------------------------------------------------------
// prefer tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod prefer {
    use axum::http::HeaderMap;

    use super::super::prefer::{CountPreference, HandlingPreference, PreferHeader};

    #[test]
    fn prefer_parse_count_exact() {
        let prefer = PreferHeader::parse("count=exact");
        assert!(prefer.count_exact);
        assert!(!prefer.return_representation);
        assert!(!prefer.return_minimal);
    }

    #[test]
    fn prefer_parse_return_representation() {
        let prefer = PreferHeader::parse("return=representation");
        assert!(!prefer.count_exact);
        assert!(prefer.return_representation);
        assert!(!prefer.return_minimal);
    }

    #[test]
    fn prefer_parse_return_minimal() {
        let prefer = PreferHeader::parse("return=minimal");
        assert!(!prefer.count_exact);
        assert!(!prefer.return_representation);
        assert!(prefer.return_minimal);
    }

    #[test]
    fn prefer_parse_combined() {
        let prefer = PreferHeader::parse("count=exact, return=representation");
        assert!(prefer.count_exact);
        assert!(prefer.return_representation);
        assert!(!prefer.return_minimal);
    }

    #[test]
    fn prefer_parse_case_insensitive() {
        let prefer = PreferHeader::parse("Count=Exact");
        assert!(prefer.count_exact);
    }

    /// A preference whose length reaches past a prefix's end inside a multi-byte
    /// character is compared without splitting that character, and ignored as
    /// unknown. Ten `a` then `€` cover the `resolution=` boundary (byte 11), twelve
    /// cover `max-affected=` (byte 13).
    #[test]
    fn prefer_parse_multibyte_preference_is_ignored() {
        for value in ["aaaaaaaaaa€", "aaaaaaaaaaaa€", "count=exact, aaaaaaaaaaaa€"] {
            let prefer = PreferHeader::parse(value);
            assert_eq!(prefer.resolution, None, "{value}");
            assert_eq!(prefer.max_affected, None, "{value}");
        }
        assert!(PreferHeader::parse("count=exact, aaaaaaaaaaaa€").count_exact);
    }

    #[test]
    fn prefer_parse_unknown_ignored() {
        let prefer = PreferHeader::parse("respond-async, count=exact");
        assert!(prefer.count_exact);
    }

    #[test]
    fn prefer_minimal_overrides_representation() {
        let prefer = PreferHeader::parse("return=representation, return=minimal");
        assert!(prefer.return_minimal);
        assert!(!prefer.return_representation);
    }

    #[test]
    fn prefer_from_headers_multiple() {
        let mut headers = HeaderMap::new();
        headers.append("prefer", axum::http::HeaderValue::from_static("count=exact"));
        headers.append("prefer", axum::http::HeaderValue::from_static("return=representation"));
        let prefer = PreferHeader::from_headers(&headers);
        assert!(prefer.count_exact);
        assert!(prefer.return_representation);
    }

    #[test]
    fn prefer_parse_resolution_merge() {
        let prefer = PreferHeader::parse("resolution=merge-duplicates");
        assert_eq!(prefer.resolution.as_deref(), Some("merge-duplicates"));
    }

    #[test]
    fn prefer_parse_resolution_ignore() {
        let prefer = PreferHeader::parse("resolution=ignore-duplicates");
        assert_eq!(prefer.resolution.as_deref(), Some("ignore-duplicates"));
    }

    #[test]
    fn prefer_parse_tx_rollback() {
        let prefer = PreferHeader::parse("tx=rollback");
        assert!(prefer.tx_rollback);
    }

    #[test]
    fn prefer_parse_tx_commit() {
        let prefer = PreferHeader::parse("tx=commit");
        assert!(!prefer.tx_rollback);
    }

    #[test]
    fn prefer_parse_handling_strict() {
        let prefer = PreferHeader::parse("handling=strict");
        assert_eq!(prefer.handling, Some(HandlingPreference::Strict));
    }

    #[test]
    fn prefer_parse_handling_lenient() {
        let prefer = PreferHeader::parse("handling=lenient");
        assert_eq!(prefer.handling, Some(HandlingPreference::Lenient));
    }

    #[test]
    fn prefer_parse_max_affected() {
        let prefer = PreferHeader::parse("max-affected=100");
        assert_eq!(prefer.max_affected, Some(100));
    }

    #[test]
    fn prefer_count_preference_exact() {
        let prefer = PreferHeader::parse("count=exact");
        assert_eq!(prefer.count_preference(), Some(CountPreference::Exact));
    }

    #[test]
    fn prefer_count_preference_none() {
        let prefer = PreferHeader::parse("return=minimal");
        assert_eq!(prefer.count_preference(), None);
    }
}

// ---------------------------------------------------------------------------
// headers tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod headers {
    use axum::http::HeaderMap;

    use super::super::headers::{set_preference_applied, set_request_id};

    #[test]
    fn set_preference_applied_single() {
        let mut headers = HeaderMap::new();
        set_preference_applied(&mut headers, &["count=exact"]);
        assert_eq!(headers.get("preference-applied").unwrap().to_str().unwrap(), "count=exact");
    }

    #[test]
    fn set_preference_applied_multiple() {
        let mut headers = HeaderMap::new();
        set_preference_applied(&mut headers, &["count=exact", "return=representation"]);
        let value = headers.get("preference-applied").unwrap().to_str().unwrap();
        assert!(value.contains("count=exact"));
        assert!(value.contains("return=representation"));
    }

    #[test]
    fn set_preference_applied_empty() {
        let mut headers = HeaderMap::new();
        set_preference_applied(&mut headers, &[]);
        assert!(headers.get("preference-applied").is_none());
    }

    #[test]
    fn set_preference_applied_filters_empty() {
        let mut headers = HeaderMap::new();
        set_preference_applied(&mut headers, &["", "count=exact", ""]);
        let value = headers.get("preference-applied").unwrap().to_str().unwrap();
        assert_eq!(value, "count=exact");
    }

    #[test]
    fn set_request_id_from_request() {
        let mut request_headers = HeaderMap::new();
        request_headers.insert("x-request-id", "test-id-123".parse().unwrap());
        let mut response_headers = HeaderMap::new();
        set_request_id(&request_headers, &mut response_headers);
        assert_eq!(response_headers.get("x-request-id").unwrap().to_str().unwrap(), "test-id-123");
    }

    #[test]
    fn set_request_id_generate_new() {
        let request_headers = HeaderMap::new();
        let mut response_headers = HeaderMap::new();
        set_request_id(&request_headers, &mut response_headers);
        let id = response_headers.get("x-request-id").unwrap().to_str().unwrap();
        assert!(uuid::Uuid::parse_str(id).is_ok());
    }
}

// ---------------------------------------------------------------------------
// query tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod query {
    use serde_json::json;

    use super::super::query::{build_query_response, extract_relay_page_info};
    use crate::routes::rest::params::PaginationParams;

    #[test]
    fn build_query_response_single() {
        let result = json!({
            "data": {
                "user": {
                    "id": 1,
                    "name": "Alice"
                }
            }
        });
        let response = build_query_response(&result, None, &PaginationParams::None).unwrap();
        assert_eq!(response["data"]["id"], 1);
        assert!(!response.get("meta").is_some_and(|m| m.is_object()));
    }

    #[test]
    fn build_query_response_with_offset_pagination() {
        let result = json!({
            "data": {
                "users": [
                    {"id": 1},
                    {"id": 2}
                ]
            }
        });
        let pagination = PaginationParams::Offset {
            limit:  10,
            offset: 0,
        };
        let response = build_query_response(&result, Some(100), &pagination).unwrap();
        assert_eq!(response["meta"]["limit"], 10);
        assert_eq!(response["meta"]["offset"], 0);
        assert_eq!(response["meta"]["total"], 100);
    }

    #[test]
    fn extract_relay_page_info_present() {
        let data = json!({
            "pageInfo": {
                "hasNextPage": true,
                "hasPreviousPage": false
            }
        });
        let info = extract_relay_page_info(&data);
        assert!(info.is_some());
        assert_eq!(info.unwrap()["hasNextPage"], true);
    }

    #[test]
    fn extract_relay_page_info_missing() {
        let data = json!({"items": []});
        let info = extract_relay_page_info(&data);
        assert!(info.is_none());
    }
}

// ---------------------------------------------------------------------------
// response tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod response {
    use axum::http::StatusCode;
    use serde_json::json;

    use super::super::response::RestError;

    #[test]
    fn rest_error_bad_request() {
        let err = RestError::bad_request("test message");
        assert_eq!(err.status, StatusCode::BAD_REQUEST);
        assert_eq!(err.code, "BAD_REQUEST");
        assert_eq!(err.message, "test message");
    }

    #[test]
    fn rest_error_forbidden() {
        let err = RestError::forbidden();
        assert_eq!(err.status, StatusCode::FORBIDDEN);
        assert_eq!(err.code, "FORBIDDEN");
    }

    #[test]
    fn rest_error_not_found() {
        let err = RestError::not_found("resource not found");
        assert_eq!(err.status, StatusCode::NOT_FOUND);
        assert_eq!(err.code, "NOT_FOUND");
    }

    #[test]
    fn rest_error_unprocessable_entity() {
        let details = json!({"field": "name"});
        let err = RestError::unprocessable_entity("invalid entity", details.clone());
        assert_eq!(err.status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(err.details, Some(details));
    }

    // #413: REST maps client-input DB faults (SQLSTATE 22xxx/23xxx) to 400, mirroring
    // the GraphQL mapper. Genuine server faults (other classes, none, pool) stay 500.
    #[test]
    fn rest_error_from_sqlstate_22_is_bad_user_input_400() {
        let err = RestError::from(fraiseql_error::FraiseQLError::Database {
            message:    "invalid input syntax for type uuid: \"not-a-uuid\"".into(),
            sql_state:  Some("22P02".into()),
            constraint: None,
        });
        assert_eq!(err.status, StatusCode::BAD_REQUEST);
        assert_eq!(err.code, "BAD_USER_INPUT");
        assert!(err.message.contains("not-a-uuid"));
    }

    #[test]
    fn rest_error_from_sqlstate_23_is_constraint_violation_400() {
        for code in ["23502", "23503", "23505", "23514"] {
            let err = RestError::from(fraiseql_error::FraiseQLError::Database {
                message:    "violates constraint".into(),
                sql_state:  Some(code.into()),
                constraint: None,
            });
            assert_eq!(err.status, StatusCode::BAD_REQUEST, "SQLSTATE {code}");
            assert_eq!(err.code, "CONSTRAINT_VIOLATION", "SQLSTATE {code}");
        }
    }

    /// A rule written in SQL that refused the request answers 403, naming the rule.
    #[test]
    fn rest_error_from_a_refusal_by_rule_is_forbidden_naming_its_identifier() {
        let err = RestError::from(fraiseql_error::FraiseQLError::Refused {
            identifier: "region".into(),
        });
        assert_eq!(err.status, StatusCode::FORBIDDEN);
        assert_eq!(
            err.to_json(),
            serde_json::json!({ "error": {
                "code": "FORBIDDEN",
                "message": "Access denied",
                "details": { "identifier": "region" },
            }})
        );
    }

    #[test]
    fn rest_error_from_non_client_database_stays_500() {
        for sql_state in [Some("08006".to_string()), None] {
            let err = RestError::from(fraiseql_error::FraiseQLError::Database {
                message: "connection failure".into(),
                sql_state,
                constraint: None,
            });
            assert_eq!(err.status, StatusCode::INTERNAL_SERVER_ERROR);
            assert_eq!(err.code, "INTERNAL_SERVER_ERROR");
        }
        let pool = RestError::from(fraiseql_error::FraiseQLError::ConnectionPool {
            message: "pool exhausted".into(),
        });
        assert_eq!(pool.status, StatusCode::INTERNAL_SERVER_ERROR);
    }

    #[test]
    fn rest_error_internal() {
        let err = RestError::internal("internal error");
        assert_eq!(err.status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(err.code, "INTERNAL_SERVER_ERROR");
    }

    #[test]
    fn rest_error_to_json() {
        let err = RestError::bad_request("test error");
        let json = err.to_json();
        assert_eq!(json["error"]["code"], "BAD_REQUEST");
        assert_eq!(json["error"]["message"], "test error");
    }

    #[test]
    fn rest_error_to_json_with_details() {
        let details = json!({"field": "email"});
        let err = RestError::unprocessable_entity("validation error", details.clone());
        let json = err.to_json();
        assert_eq!(json["error"]["details"], details);
    }
}

// ---------------------------------------------------------------------------
// coercion tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod coercion {
    use fraiseql_core::schema::{
        ArgumentDefinition, CompiledSchema, FieldType, MutationDefinition,
    };
    use serde_json::json;

    use super::super::coercion::{coerce_path_param_value, declared_arg_type};

    /// A schema whose `update_thing` mutation declares one argument per type the
    /// coercion has to distinguish.
    fn schema() -> CompiledSchema {
        let mut mutation = MutationDefinition::new("update_thing", "Thing");
        for (name, ty) in [
            ("id", FieldType::Id),
            ("code", FieldType::String),
            ("seq", FieldType::Int),
            ("ratio", FieldType::Float),
            ("active", FieldType::Boolean),
            ("price", FieldType::Decimal),
        ] {
            mutation.arguments.push(ArgumentDefinition::new(name, ty));
        }
        let mut schema = CompiledSchema {
            mutations: vec![mutation],
            ..CompiledSchema::default()
        };
        schema.build_indexes();
        schema
    }

    fn coerce(arg: &str, value: &str) -> serde_json::Value {
        let schema = schema();
        coerce_path_param_value(value, declared_arg_type(&schema, "update_thing", arg))
    }

    #[test]
    fn an_int_argument_is_coerced_to_a_number() {
        assert_eq!(coerce("seq", "42"), json!(42i64));
    }

    #[test]
    fn a_float_argument_is_coerced_to_a_number() {
        assert_eq!(coerce("ratio", "1.5"), json!(1.5f64));
    }

    #[test]
    fn a_boolean_argument_is_coerced_to_a_bool() {
        assert_eq!(coerce("active", "true"), json!(true));
        assert_eq!(coerce("active", "false"), json!(false));
    }

    // ── #731: the defect — coercing by parse-ability, not by declared type ───

    /// The headline case: a leading-zero string ID survives. Under the old
    /// parse-ability heuristic `"0123"` became the integer `123`, so the row the
    /// client addressed and the row the server updated were different rows.
    #[test]
    fn a_numeric_looking_id_stays_a_string() {
        assert_eq!(coerce("id", "0123"), json!("0123"));
        assert_eq!(coerce("code", "42"), json!("42"));
    }

    /// `"true"` is a perfectly ordinary string ID.
    #[test]
    fn a_boolean_looking_string_stays_a_string() {
        assert_eq!(coerce("code", "true"), json!("true"));
        assert_eq!(coerce("id", "false"), json!("false"));
    }

    /// `Decimal` is carried as a string for precision; parsing it to a float
    /// would silently drop digits.
    #[test]
    fn a_decimal_argument_keeps_its_precision_as_a_string() {
        assert_eq!(coerce("price", "10.000000000000000001"), json!("10.000000000000000001"));
    }

    /// An argument the schema does not declare is not a licence to guess.
    #[test]
    fn an_undeclared_argument_stays_a_string() {
        assert_eq!(coerce("nonexistent", "42"), json!("42"));
        assert_eq!(coerce_path_param_value("42", None), json!("42"));
    }

    /// Counterweight: a value that does not parse as its declared type is passed
    /// through unchanged so the input validator can report it, rather than being
    /// silently replaced.
    #[test]
    fn an_unparseable_value_reaches_the_validator_intact() {
        assert_eq!(coerce("seq", "not-a-number"), json!("not-a-number"));
        assert_eq!(coerce("active", "yes"), json!("yes"));
    }
}

// ---------------------------------------------------------------------------
// mutation tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod mutation {
    use axum::http::{HeaderMap, StatusCode};
    use serde_json::json;

    use super::super::mutation::stored_response_to_rest;
    use crate::routes::rest::idempotency::StoredResponse;

    #[test]
    fn stored_response_replay() {
        let stored = StoredResponse {
            status:  201,
            headers: vec![("x-rows-affected".to_string(), "1".to_string())],
            body:    Some(json!({"id": 1})),
        };
        let request_headers = HeaderMap::new();
        let rest = stored_response_to_rest(stored, &request_headers);
        assert_eq!(rest.status, StatusCode::CREATED);
        assert_eq!(rest.headers.get("idempotency-key").unwrap().to_str().unwrap(), "replayed=true");
        assert_eq!(rest.body.unwrap()["id"], 1);
    }
}

// ---------------------------------------------------------------------------
// error→HTTP status convergence (M-rest-error-mapper, L-error-map-triplication)
// ---------------------------------------------------------------------------

#[cfg(test)]
mod error_status {
    use axum::http::StatusCode;
    use fraiseql_error::FraiseQLError;

    use crate::routes::rest::handler::response::RestError;

    /// The REST HTTP status for every error variant equals the canonical
    /// [`FraiseQLError::status_code`] — the single source of truth. Guards against
    /// the reintroduction of a divergent hand-rolled map (L-error-map-triplication)
    /// and the bug where Conflict/Timeout/RateLimited/ServiceUnavailable silently
    /// collapsed to 500 (M-rest-error-mapper). The `Database` SQLSTATE override is
    /// the one documented divergence, checked separately below.
    #[test]
    fn rest_status_matches_canonical_status_code() {
        let cases = vec![
            FraiseQLError::validation("m"),
            FraiseQLError::not_found("User", "1"),
            FraiseQLError::Authorization {
                message:  "m".into(),
                action:   None,
                resource: None,
            },
            FraiseQLError::Authentication {
                message: "m".into(),
            },
            FraiseQLError::Conflict {
                message: "m".into(),
            },
            FraiseQLError::RateLimited {
                message:          "m".into(),
                retry_after_secs: 1,
            },
            FraiseQLError::Timeout {
                timeout_ms: 1,
                query:      None,
            },
            FraiseQLError::cancelled("q", "r"),
            FraiseQLError::Unsupported {
                message: "m".into(),
            },
            FraiseQLError::ServiceUnavailable {
                message:     "m".into(),
                retry_after: None,
            },
            FraiseQLError::Configuration {
                message: "m".into(),
            },
            FraiseQLError::internal("m"),
        ];
        for err in cases {
            let expected = err.status_code();
            let rest = RestError::from(err);
            assert_eq!(
                rest.status.as_u16(),
                expected,
                "REST status must equal the canonical status_code() ({expected}); got {} ({})",
                rest.status.as_u16(),
                rest.code,
            );
        }
    }

    /// The specific variants that previously collapsed to 500 now map correctly.
    #[test]
    fn rest_maps_specific_variants_off_500() {
        assert_eq!(
            RestError::from(FraiseQLError::Conflict {
                message: "x".into(),
            })
            .status,
            StatusCode::CONFLICT,
        );
        assert_eq!(
            RestError::from(FraiseQLError::RateLimited {
                message:          "x".into(),
                retry_after_secs: 1,
            })
            .status,
            StatusCode::TOO_MANY_REQUESTS,
        );
        assert_eq!(
            RestError::from(FraiseQLError::ServiceUnavailable {
                message:     "x".into(),
                retry_after: None,
            })
            .status,
            StatusCode::SERVICE_UNAVAILABLE,
        );
        assert_eq!(
            RestError::from(FraiseQLError::Unsupported {
                message: "x".into(),
            })
            .status,
            StatusCode::NOT_IMPLEMENTED,
        );
    }

    /// An error that names a wait carries it to the response's `Retry-After`: a spent
    /// cost window and a rate limit. A cost ceiling names none, and the error none either.
    #[test]
    fn rest_error_carries_the_wait_an_error_names() {
        let cost = |retry_after_secs| FraiseQLError::CostExceeded {
            message: "x".into(),
            cost: 2,
            limit: 1,
            retry_after_secs,
        };
        assert_eq!(RestError::from(cost(Some(7))).retry_after_secs.map(u32::from), Some(7));
        assert_eq!(RestError::from(cost(None)).retry_after_secs, None);
        let limited = FraiseQLError::RateLimited {
            message:          "x".into(),
            retry_after_secs: 3,
        };
        assert_eq!(RestError::from(limited).retry_after_secs.map(u32::from), Some(3));
    }

    /// #413: client-input DB faults (SQLSTATE 22xxx/23xxx) are 400 — the one place
    /// the REST status intentionally diverges from `status_code()` (which is 500 for
    /// all `Database`). Genuine server DB faults stay 500.
    #[test]
    fn rest_database_client_input_is_400_server_fault_is_500() {
        let client = FraiseQLError::Database {
            message:    "bad input".into(),
            sql_state:  Some("22001".into()),
            constraint: None,
        };
        assert_eq!(RestError::from(client).status, StatusCode::BAD_REQUEST);

        let server = FraiseQLError::Database {
            message:    "boom".into(),
            sql_state:  None,
            constraint: None,
        };
        assert_eq!(RestError::from(server).status, StatusCode::INTERNAL_SERVER_ERROR);
    }
}

// ---------------------------------------------------------------------------
// #1153: which errors carry database-written text
// ---------------------------------------------------------------------------

#[cfg(test)]
mod database_text_provenance {
    use super::super::response::RestError;
    use crate::error::ErrorCode;

    /// The two surfaces must agree on which errors carry database text, or one of
    /// them sanitizes less than the other and the deployment's control means
    /// different things depending on the transport the caller picked. That is #808's
    /// shape, and #966 paid for it once already.
    ///
    /// The REST side asks the question of a wire string because `RestError.code` is
    /// one; this pins that string list to the enum it mirrors, in **both**
    /// directions — a code added to one list and not the other fails here.
    #[test]
    fn database_text_codes_agree_across_surfaces() {
        // Every code, with the answer stated once. Serde renders `ErrorCode` in
        // SCREAMING_SNAKE_CASE, which is exactly the REST spelling.
        let cases = [
            (ErrorCode::InternalServerError, "INTERNAL_SERVER_ERROR", true),
            (ErrorCode::DatabaseError, "DATABASE_ERROR", true),
            (ErrorCode::BadUserInput, "BAD_USER_INPUT", true),
            (ErrorCode::ConstraintViolation, "CONSTRAINT_VIOLATION", true),
            // Client-authored messages: no database text, must keep passing through.
            (ErrorCode::ValidationError, "VALIDATION_ERROR", false),
            (ErrorCode::Unauthenticated, "UNAUTHENTICATED", false),
            (ErrorCode::Forbidden, "FORBIDDEN", false),
            (ErrorCode::NotFound, "NOT_FOUND", false),
            (ErrorCode::Conflict, "CONFLICT", false),
            (ErrorCode::RequestError, "REQUEST_ERROR", false),
        ];

        for (code, wire, expected) in cases {
            assert_eq!(code.carries_database_text(), expected, "ErrorCode::{code:?} provenance");

            // The wire spelling in the table is the one serde actually emits — so a
            // renamed variant fails here rather than silently unpinning the REST side.
            let rendered = serde_json::to_string(&code).unwrap();
            assert_eq!(rendered, format!("\"{wire}\""), "wire spelling of {code:?}");

            let rest = RestError {
                status:           code.status_code(),
                code:             wire,
                message:          "x".to_string(),
                details:          None,
                retry_after_secs: None,
            };
            assert_eq!(
                rest.carries_database_text(),
                expected,
                "RestError {wire} must agree with ErrorCode::{code:?}"
            );
        }
    }

    /// The message class is chosen from the code, so a 400 is never answered with a
    /// sentence asserting an internal error occurred.
    #[test]
    fn a_client_fault_maps_to_its_own_error_code() {
        let cases = [
            ("BAD_USER_INPUT", ErrorCode::BadUserInput),
            ("CONSTRAINT_VIOLATION", ErrorCode::ConstraintViolation),
            ("DATABASE_ERROR", ErrorCode::InternalServerError),
            ("INTERNAL_SERVER_ERROR", ErrorCode::InternalServerError),
        ];
        for (wire, expected) in cases {
            let rest = RestError {
                status:           expected.status_code(),
                code:             wire,
                message:          "x".to_string(),
                details:          None,
                retry_after_secs: None,
            };
            assert_eq!(rest.database_error_code(), expected, "{wire}");
        }
    }
}

// ---------------------------------------------------------------------------
// Export request refusal (#1268)
// ---------------------------------------------------------------------------

/// `refuse_unstreamable_request` is the whole of what the export representations leave
/// out of the JSON envelope's request surface — count, pagination, and `?select=` embeds
/// and counts.
///
/// It is one function tested once, replacing three hand-copied validators tested three
/// times over. The copies were already drifting in wording, and the fourth rule that
/// #1268 is about was missing from all three at once, which is what a copied check buys.
#[cfg(test)]
mod export_refusal {
    use axum::http::StatusCode;

    use super::super::query::refuse_unstreamable_request;
    use crate::routes::rest::{
        handler::PreferHeader,
        params::{
            EmbeddedSpec, ExtractedParams, PaginationParams, RequestedPagination, RestFieldSpec,
            SelectEntry,
        },
    };

    /// `RestConfig::default().default_page_size` — the value `resolve_pagination` fills in,
    /// on either pagination family, when the client names no page.
    const DEFAULT_PAGE: u64 = 100;

    /// A request the exports accept: no count, no page asked for, nothing embedded.
    ///
    /// Every case below is this value with exactly one field changed, so a refusal can
    /// only be attributed to that field. `an_acceptable_request_is_the_baseline` asserts this
    /// value itself passes — without it, "always refuse" would satisfy every other test
    /// here.
    ///
    /// ⚠ Both pagination fields are set, and they **disagree** — the plan serves a default
    /// page the request never asked for. That is the shape every export request actually
    /// carries (`RestParamExtractor::extract` fills a default whenever the client names no
    /// page), and a fixture whose two fields agree cannot tell which one the code under
    /// test reads. Reading the plan is what refused every relay export (#1273).
    fn acceptable() -> ExtractedParams {
        ExtractedParams {
            path_params:          Vec::new(),
            where_clause:         None,
            order_by:             None,
            pagination:           PaginationParams::Offset {
                limit:  DEFAULT_PAGE,
                offset: 0,
            },
            requested_pagination: RequestedPagination::default(),
            field_selection:      RestFieldSpec::Fields(vec!["id".to_string()]),
            search_query:         None,
            embeddings:           Vec::new(),
            embedding_filters:    std::collections::HashMap::new(),
            embedding_pages:      std::collections::BTreeMap::new(),
            embedding_counts:     Vec::new(),
        }
    }

    /// The shape a **relay** export request actually carries when the client named no cursor.
    ///
    /// Resolving `first`/`after`/`last`/`before` from nothing does not mean "no pagination":
    /// the default arm fills `first: Some(default_page_size)`. So a bare `GET /rest/v1/posts`
    /// on a relay route arrives with a `Cursor` **plan** and an empty **request**, and only
    /// the second of those says whether the client asked for a page.
    fn relay_with_no_cursor_requested() -> ExtractedParams {
        ExtractedParams {
            pagination: PaginationParams::Cursor {
                first:  Some(DEFAULT_PAGE),
                after:  None,
                last:   None,
                before: None,
            },
            ..acceptable()
        }
    }

    /// The same relay plan, with the cursor the client actually sent recorded beside it.
    fn relay_with_cursor_requested(requested: RequestedPagination) -> ExtractedParams {
        ExtractedParams {
            requested_pagination: requested,
            ..relay_with_no_cursor_requested()
        }
    }

    /// `embedding_filters` as `extract_embedding_filters` builds it: keyed by relationship,
    /// each value an object of field -> `{op: value}`.
    fn filters(spec: &[(&str, &[&str])]) -> std::collections::HashMap<String, serde_json::Value> {
        spec.iter()
            .map(|(relationship, fields)| {
                let obj = fields
                    .iter()
                    .map(|f| ((*f).to_string(), serde_json::json!({ "eq": "x" })))
                    .collect::<serde_json::Map<_, _>>();
                ((*relationship).to_string(), serde_json::Value::Object(obj))
            })
            .collect()
    }

    fn embed(relationship: &str) -> EmbeddedSpec {
        EmbeddedSpec {
            relationship: relationship.to_string(),
            rename:       None,
            fields:       vec![SelectEntry::Field("name".to_string())],
        }
    }

    #[test]
    fn an_acceptable_request_is_the_baseline() {
        assert!(refuse_unstreamable_request(&PreferHeader::default(), &acceptable()).is_ok());
    }

    #[test]
    fn a_limit_without_an_offset_is_accepted() {
        // `?limit=` bounds the export total (#811); it is not a page. This is the one
        // pagination parameter a client may send an export, so it is set on the *request*
        // here — setting only the plan would pass whether or not the rule reads it.
        let params = ExtractedParams {
            pagination: PaginationParams::Offset {
                limit:  100,
                offset: 0,
            },
            requested_pagination: RequestedPagination {
                limit: Some(100),
                ..RequestedPagination::default()
            },
            ..acceptable()
        };
        assert!(refuse_unstreamable_request(&PreferHeader::default(), &params).is_ok());
    }

    /// #1282: a `?search=` reaches an export and is **honoured**, so this gate must not
    /// refuse it.
    ///
    /// `search_query` was the one field the exhaustiveness audit could not classify by
    /// reading: parsed and validated by the extractor, with no consumer visible from the
    /// export path and no refusal branch — which is the shape `embedding_filters` had until
    /// #1275, and the shape three of the four defects on this path shared. It resolves the
    /// other way. `resolve_get_query` merges the full-text clause into `arguments["where"]`
    /// before a representation is chosen, and `export_rows` streams that same `QueryMatch`,
    /// removing only `limit`.
    ///
    /// This half pins the gate's answer, and it is the half the required test leg can run.
    /// That the clause actually narrows the rows needs a database:
    /// `a_search_narrows_an_export` in `tests/rest_export_integrity_e2e_pg.rs`, which
    /// self-skips off the leg that has none.
    #[test]
    fn a_search_is_not_refused_because_an_export_honours_it() {
        let params = ExtractedParams {
            search_query: Some("row-42".to_string()),
            ..acceptable()
        };
        assert!(
            refuse_unstreamable_request(&PreferHeader::default(), &params).is_ok(),
            "`?search=` narrows the rows an export emits; refusing it would remove a              capability the export path already has"
        );
    }

    /// #1278: `?first=` bounds a relay export's total, as `?limit=` bounds an offset one's.
    ///
    /// Set on the **request** and not on the plan: a relay plan carries
    /// `first: Some(default_page_size)` whenever the client named no cursor, so asserting on
    /// the plan would pass whether or not the rule reads what was sent (#1273).
    ///
    /// The pair that matters is this against `every_pagination_parameter_a_client_can_send_is_
    /// refused`: `first` alone is accepted, `first` with a cursor position is not — the count
    /// is honoured, the position is what an export cannot answer.
    #[test]
    fn the_cursor_familys_count_bounds_an_export_like_the_offset_familys() {
        let params = ExtractedParams {
            pagination: PaginationParams::Cursor {
                first:  Some(10),
                after:  None,
                last:   None,
                before: None,
            },
            requested_pagination: RequestedPagination {
                first: Some(10),
                ..RequestedPagination::default()
            },
            ..acceptable()
        };
        assert!(
            refuse_unstreamable_request(&PreferHeader::default(), &params).is_ok(),
            "`?first=` is the cursor family's count; refusing it left a relay export bounded \
             by nothing, since `?limit=` is refused on a relay route as the wrong vocabulary"
        );

        // The half that must not move: the same count, with a position beside it.
        let with_cursor = ExtractedParams {
            requested_pagination: RequestedPagination {
                first: Some(10),
                after: Some("Y3Vyc29yOjE=".to_string()),
                ..RequestedPagination::default()
            },
            ..acceptable()
        };
        let err = refuse_unstreamable_request(&PreferHeader::default(), &with_cursor).unwrap_err();
        assert!(
            err.message.contains("pagination not available"),
            "a cursor position is still refused even when a count is present: {}",
            err.message
        );
    }

    #[test]
    fn every_count_preference_is_refused() {
        let cases = [
            PreferHeader {
                count_exact: true,
                ..PreferHeader::default()
            },
            PreferHeader {
                count_planned: true,
                ..PreferHeader::default()
            },
            PreferHeader {
                count_estimated: true,
                ..PreferHeader::default()
            },
        ];
        for prefer in cases {
            let err = refuse_unstreamable_request(&prefer, &acceptable()).unwrap_err();
            assert_eq!(err.status, StatusCode::BAD_REQUEST);
            assert!(err.message.contains("count not available"), "{}", err.message);
        }
    }

    /// Every parameter naming a **position** or a **direction** is refused, one at a time.
    ///
    /// One case per field, because the rule is a disjunction and a single case leaves the
    /// others provable by an `always false` arm.
    ///
    /// Neither **count** is here, and that is the rule rather than two exceptions to it
    /// (#1278): an export starts at the beginning of the relation and reads to the end, so a
    /// position has nothing to modify, while a count bounds how much is emitted — which an
    /// export honours exactly. `?limit=` is the offset family's count (#811) and `?first=` is
    /// the cursor family's; both are asserted *accepted*, by
    /// `a_limit_without_an_offset_is_accepted` and
    /// `the_cursor_familys_count_bounds_an_export_like_the_offset_familys`.
    #[test]
    fn every_pagination_parameter_a_client_can_send_is_refused() {
        let cases = [
            (
                "offset",
                RequestedPagination {
                    offset: Some(5),
                    ..RequestedPagination::default()
                },
            ),
            (
                "after",
                RequestedPagination {
                    after: Some("Y3Vyc29yOjE=".to_string()),
                    ..RequestedPagination::default()
                },
            ),
            (
                "last",
                RequestedPagination {
                    last: Some(10),
                    ..RequestedPagination::default()
                },
            ),
            (
                "before",
                RequestedPagination {
                    before: Some("Y3Vyc29yOjE=".to_string()),
                    ..RequestedPagination::default()
                },
            ),
        ];
        for (parameter, requested) in cases {
            let params = ExtractedParams {
                requested_pagination: requested,
                ..acceptable()
            };
            let err = refuse_unstreamable_request(&PreferHeader::default(), &params).unwrap_err();
            assert_eq!(err.status, StatusCode::BAD_REQUEST, "?{parameter}=");
            assert!(
                err.message.contains("pagination not available"),
                "?{parameter}= is refused with its own diagnosis: {}",
                err.message
            );
        }
    }

    /// `?offset=0` is not a page, and was never refused as one.
    ///
    /// The offset branch has always asked `offset > 0` rather than "is there an offset",
    /// which is why it alone escaped #1273 — it happened to be asking what the client
    /// requested rather than what the server planned. Pinning it keeps a rewrite of the
    /// rule in terms of `is_some()` from quietly refusing a request that names the first
    /// row.
    #[test]
    fn an_explicit_zero_offset_is_not_a_page() {
        let params = ExtractedParams {
            requested_pagination: RequestedPagination {
                offset: Some(0),
                ..RequestedPagination::default()
            },
            ..acceptable()
        };
        assert!(refuse_unstreamable_request(&PreferHeader::default(), &params).is_ok());
    }

    /// #1273: a relay route's export is refused for a cursor, not for being relay-shaped.
    ///
    /// The plan here is `Cursor { first: Some(default_page_size) }` — the page the JSON
    /// representation would have served — while the request named nothing. Refusing on the
    /// plan made a `relay = true` + `rest_stream = true` query unexportable in all three
    /// representations, naming a parameter the client never sent.
    #[test]
    fn a_relay_request_that_named_no_cursor_is_accepted() {
        assert!(
            refuse_unstreamable_request(
                &PreferHeader::default(),
                &relay_with_no_cursor_requested(),
            )
            .is_ok(),
            "a bare request on a relay route asked for no page, so there is none to refuse"
        );
    }

    /// The other half: the same relay plan, with a cursor the client did send.
    ///
    /// Paired with the case above, this is what distinguishes the fix from deleting the
    /// cursor rule — the two differ only in `requested_pagination`.
    #[test]
    fn a_relay_request_that_named_a_cursor_is_still_refused() {
        let requested = RequestedPagination {
            first: Some(10),
            after: Some("Y3Vyc29yOjE=".to_string()),
            ..RequestedPagination::default()
        };
        let err = refuse_unstreamable_request(
            &PreferHeader::default(),
            &relay_with_cursor_requested(requested),
        )
        .unwrap_err();
        assert_eq!(err.status, StatusCode::BAD_REQUEST);
        assert!(
            err.message.contains("pagination not available"),
            "the refusal states its own diagnosis: {}",
            err.message
        );
    }

    /// #1268: an embed used to be validated here and then dropped by the export, which
    /// answered `200` with the relationship simply absent from every row.
    #[test]
    fn an_embedded_relationship_is_refused_by_name() {
        let params = ExtractedParams {
            embeddings: vec![embed("author")],
            ..acceptable()
        };
        let err = refuse_unstreamable_request(&PreferHeader::default(), &params).unwrap_err();
        assert_eq!(err.status, StatusCode::BAD_REQUEST);
        assert!(
            err.message.contains("embedded relationship"),
            "the embed branch states its own diagnosis: {}",
            err.message
        );
        assert!(
            err.message.contains("`author`"),
            "a client cannot act on a refusal that does not name the selection: {}",
            err.message
        );
        assert!(
            err.message.contains("application/json"),
            "the refusal names the representation that does embed: {}",
            err.message
        );
    }

    #[test]
    fn every_embedded_relationship_is_named_in_selection_order() {
        let params = ExtractedParams {
            embeddings: vec![embed("author"), embed("comments")],
            ..acceptable()
        };
        let err = refuse_unstreamable_request(&PreferHeader::default(), &params).unwrap_err();
        assert!(
            err.message.contains("`author`, `comments`"),
            "naming only the first would leave a client fixing one at a time: {}",
            err.message
        );
    }

    /// A renamed embed (`author:fk_user(name)`) is refused under the **relationship**,
    /// which is the half of the syntax the schema knows and the parser stores.
    #[test]
    fn a_renamed_embed_is_refused_under_its_relationship() {
        let params = ExtractedParams {
            embeddings: vec![EmbeddedSpec {
                relationship: "fk_user".to_string(),
                rename:       Some("author".to_string()),
                fields:       vec![SelectEntry::Field("name".to_string())],
            }],
            ..acceptable()
        };
        let err = refuse_unstreamable_request(&PreferHeader::default(), &params).unwrap_err();
        assert!(err.message.contains("`fk_user`"), "{}", err.message);
    }

    /// The count half of #1268. `embeddings` and `embedding_counts` are separate fields
    /// filled by separate `?select=` syntaxes, so the two branches must diagnose
    /// differently — a shared message would let either be deleted with the suite green.
    #[test]
    fn an_embedded_count_is_refused_with_its_own_diagnosis() {
        let params = ExtractedParams {
            embedding_counts: vec!["posts".to_string()],
            ..acceptable()
        };
        let err = refuse_unstreamable_request(&PreferHeader::default(), &params).unwrap_err();
        assert_eq!(err.status, StatusCode::BAD_REQUEST);
        assert!(
            err.message.contains("embedded count"),
            "the count branch must not answer with the embed branch's sentence: {}",
            err.message
        );
        assert!(
            !err.message.contains("embedded relationship"),
            "and must not answer with both: {}",
            err.message
        );
        assert!(
            err.message.contains("`posts.count`"),
            "echoed as the client wrote it, not as the bare relationship: {}",
            err.message
        );
    }

    /// Order of record when a request carries both: the embed is reported.
    ///
    /// Stated as a test rather than left to chance because it is the message a client
    /// sees, and because a reordering would otherwise change the answer silently.
    #[test]
    fn an_embed_is_reported_before_a_count() {
        let params = ExtractedParams {
            embeddings: vec![embed("author")],
            embedding_counts: vec!["posts".to_string()],
            ..acceptable()
        };
        let err = refuse_unstreamable_request(&PreferHeader::default(), &params).unwrap_err();
        assert!(err.message.contains("embedded relationship"), "{}", err.message);
    }

    /// #1275: `?rel.field=value` filters were accepted and dropped by every export.
    ///
    /// The field arrives populated whether or not `?select=` named an embed — the producer
    /// (`extract_embedding_filters`) reads every query pair unconditionally — while its only
    /// consumer, `execute_embeddings`, belongs to the JSON path. `bulk/mod.rs` already
    /// refuses the same parameter, for its own reason.
    #[test]
    fn an_embedding_filter_is_refused_by_name() {
        let params = ExtractedParams {
            embedding_filters: filters(&[("author", &["name"])]),
            ..acceptable()
        };
        let err = refuse_unstreamable_request(&PreferHeader::default(), &params).unwrap_err();
        assert_eq!(err.status, StatusCode::BAD_REQUEST);
        assert!(
            err.message.contains("filters are not available"),
            "the filter branch must not answer with the embed branch's sentence: {}",
            err.message
        );
        assert!(
            err.message.contains("`author.name`"),
            "echoed as the client wrote it — relationship and field: {}",
            err.message
        );
    }

    /// An export carries no embed, so it has no level for `?rel.limit=` to page.
    #[test]
    fn an_embedding_page_is_refused_by_name() {
        let params = ExtractedParams {
            embedding_pages: std::collections::BTreeMap::from([("author".to_string(), 5)]),
            ..acceptable()
        };
        let err = refuse_unstreamable_request(&PreferHeader::default(), &params).unwrap_err();
        assert_eq!(err.status, StatusCode::BAD_REQUEST);
        assert!(err.message.contains("`author.limit`"), "{}", err.message);
    }

    /// The rendered list is sorted, and the assertion is on the whole of it.
    ///
    /// `embedding_filters` is a `HashMap`, so it carries no order and the refusal has to
    /// impose one; asserting a substring of the list would pass over an iteration-order
    /// message that names the same request differently on consecutive runs.
    #[test]
    fn every_embedding_filter_parameter_is_named_in_a_stable_order() {
        let params = ExtractedParams {
            embedding_filters: filters(&[("comments", &["status"]), ("author", &["name", "age"])]),
            ..acceptable()
        };
        let err = refuse_unstreamable_request(&PreferHeader::default(), &params).unwrap_err();
        assert!(
            err.message.contains("`author.age`, `author.name`, `comments.status`"),
            "every parameter, sorted, so a client fixes them in one pass: {}",
            err.message
        );
    }

    /// A stored value the producer cannot emit still names its relationship.
    ///
    /// `extract_embedding_filters` only ever inserts a non-empty object, so this is the arm
    /// no request reaches — and exactly the arm where a `filter_map` over the fields would
    /// yield nothing, leaving a refusal that names no parameter at all. It names the
    /// relationship instead.
    #[test]
    fn a_filter_with_no_field_names_its_relationship() {
        let mut embedding_filters = std::collections::HashMap::new();
        embedding_filters.insert("author".to_string(), serde_json::Value::Null);
        let params = ExtractedParams {
            embedding_filters,
            ..acceptable()
        };
        let err = refuse_unstreamable_request(&PreferHeader::default(), &params).unwrap_err();
        assert!(
            err.message.contains("`author`"),
            "a refusal that exists to name the parameter must name something: {}",
            err.message
        );
    }

    /// Order of record when a request carries both: the embed is reported.
    ///
    /// The embed is the more fundamental refusal — an export cannot embed at all, which is
    /// *why* the filter has nothing to narrow — so a client told about the filter first would
    /// remove it and be refused again for the `?select=`.
    #[test]
    fn an_embed_is_reported_before_a_filter_on_it() {
        let params = ExtractedParams {
            embeddings: vec![embed("author")],
            embedding_filters: filters(&[("author", &["name"])]),
            ..acceptable()
        };
        let err = refuse_unstreamable_request(&PreferHeader::default(), &params).unwrap_err();
        assert!(
            err.message.contains("embedded relationships are not available"),
            "the embed is the root refusal and is stated first: {}",
            err.message
        );
    }

    /// Count and pagination are checked before the selection, which is what keeps the
    /// three deleted validators' behaviour intact for a request that carries both.
    #[test]
    fn count_is_reported_before_an_embed() {
        let prefer = PreferHeader {
            count_exact: true,
            ..PreferHeader::default()
        };
        let params = ExtractedParams {
            embeddings: vec![embed("author")],
            ..acceptable()
        };
        let err = refuse_unstreamable_request(&prefer, &params).unwrap_err();
        assert!(err.message.contains("count not available"), "{}", err.message);
    }
}

// ---------------------------------------------------------------------------
// #1283: a filter the route cannot apply
// ---------------------------------------------------------------------------

#[cfg(test)]
mod unapplicable_filter {
    use std::sync::Arc;

    use axum::http::{HeaderMap, StatusCode};
    use fraiseql_core::{
        runtime::Executor,
        schema::{AutoParams, CompiledSchema, FieldType, RestConfig},
    };
    use fraiseql_test_utils::{
        failing_adapter::FailingAdapter,
        schema_builder::{TestFieldBuilder, TestQueryBuilder, TestTypeBuilder},
    };

    use crate::routes::rest::{handler::RestHandler, resource::RestRouteTable};

    /// Two routes over one view and one type, differing **only** in
    /// `auto_params.has_where`.
    ///
    /// That is the whole fixture design: any assertion below can be attributed to the
    /// flag, because there is nothing else for it to be attributed to.
    pub(super) fn two_routes() -> CompiledSchema {
        let mut filterable = TestQueryBuilder::new("rows", "Row")
            .returns_list(true)
            .with_sql_source("v_row")
            .build();
        filterable.rest_path = Some("/filterable".to_string());

        // Only `has_where` differs, and it is the *restricted* side that has to say so
        // now (#1290): the builder gives a list query the four flags the compiler gives
        // it, so `filterable` needs no declaration and `fixed` needs an explicit one.
        // `[query_defaults] where = false` compiles to exactly this — pages and sorts,
        // accepts no client filter — so the fixture still describes a real route.
        let mut fixed = TestQueryBuilder::new("fixedRows", "Row")
            .returns_list(true)
            .with_sql_source("v_row")
            .auto_params(AutoParams {
                has_where: false,
                ..AutoParams::all()
            })
            .build();
        fixed.rest_path = Some("/fixed".to_string());

        let mut schema = CompiledSchema::new();
        schema.queries.push(filterable);
        schema.queries.push(fixed);
        schema.types.push(
            TestTypeBuilder::new("Row", "v_row")
                .with_field(TestFieldBuilder::new("id", FieldType::Int).build())
                .with_field(TestFieldBuilder::new("label", FieldType::String).build())
                .build(),
        );
        schema.rest_config = Some(RestConfig {
            enabled: true,
            require_auth: false,
            ..RestConfig::default()
        });
        schema.build_indexes();
        schema
    }

    /// The status a GET on `path` answers with, or `None` when it succeeds.
    ///
    /// The adapter is a non-failing [`FailingAdapter`], so a read that reaches the
    /// database succeeds with no rows. That is what makes the refusal discriminating:
    /// a `400` here can only have come from the engine refusing the request, never
    /// from the read going wrong.
    async fn get_status(path: &str, query_pairs: &[(&str, &str)]) -> Option<(StatusCode, String)> {
        let schema = two_routes();
        let adapter = Arc::new(FailingAdapter::new());
        let executor = Arc::new(Executor::new(schema.clone(), adapter));
        let route_table = RestRouteTable::from_compiled_schema(&schema).unwrap();
        let rest_config = schema.rest_config.clone().unwrap();
        let handler = RestHandler::new(&executor, &schema, &rest_config, &route_table);

        handler
            .handle_get(path, query_pairs, &HeaderMap::new(), None)
            .await
            .err()
            .map(|e| (e.status, e.message))
    }

    /// The control: the same filter, on the route that accepts one, is not refused.
    ///
    /// Without it, refusing every filter everywhere would satisfy the case below.
    #[tokio::test]
    async fn a_filter_is_accepted_where_the_route_declares_it() {
        assert!(
            get_status("/filterable", &[("label", "row-42")]).await.is_none(),
            "a route declaring `has_where` applies the filter it accepted"
        );
    }

    /// The defect (#1283): accepted by the extractor — which confirmed `label` is a field
    /// of `Row` and coerced the value to its type — and then dropped by a flag the client
    /// cannot see, answering `200` with the whole relation.
    ///
    /// Every spelling that becomes a `where` argument is here, including `?search=`: the
    /// full-text clause is merged into `arguments["where"]` by `resolve_get_query`, so it
    /// is governed by the same flag and was dropped in the same way.
    #[tokio::test]
    async fn a_filter_is_refused_where_the_route_declares_none() {
        for query_pairs in [
            vec![("label", "row-42")],
            vec![("label[eq]", "row-42")],
            vec![("filter", r#"{"label":{"eq":"row-42"}}"#)],
            vec![("search", "row-42")],
        ] {
            let refusal = get_status("/fixed", &query_pairs).await;
            assert!(
                refusal.is_some(),
                "{query_pairs:?}: a filter that cannot be applied must be refused, not dropped"
            );
            let (status, message) = refusal.unwrap();
            assert_eq!(
                status,
                StatusCode::BAD_REQUEST,
                "{query_pairs:?}: the client sent a bad request, not the server a bad read: \
                 {message}"
            );
            assert!(
                message.contains("fixedRows"),
                "{query_pairs:?}: the refusal names the query whose configuration refuses it: \
                 {message}"
            );
        }
    }

    /// The flag gates filtering, not reading: an unfiltered request on the same route is
    /// served.
    #[tokio::test]
    async fn a_route_that_accepts_no_filter_still_serves_an_unfiltered_read() {
        assert!(
            get_status("/fixed", &[]).await.is_none(),
            "`where_clause = false` refuses a filter, not the query"
        );
    }
}

// ---------------------------------------------------------------------------
// #1285: a filter needs something to apply it to
// ---------------------------------------------------------------------------

#[cfg(test)]
mod unapplied_embedding_filters {
    use std::collections::HashMap;

    use super::super::query::refuse_unapplied_embedding_filters;
    use crate::routes::rest::params::{EmbeddedSpec, SelectEntry};

    /// `embedding_filters` as `extract_embedding_filters` builds it: keyed by relationship,
    /// each value an object of field -> `{op: value}`.
    fn filters(relationships: &[&str]) -> HashMap<String, serde_json::Value> {
        relationships
            .iter()
            .map(|r| ((*r).to_string(), serde_json::json!({ "status": { "eq": "published" } })))
            .collect()
    }

    fn embed(relationship: &str) -> EmbeddedSpec {
        EmbeddedSpec {
            relationship: relationship.to_string(),
            rename:       None,
            fields:       vec![SelectEntry::Field("id".to_string())],
        }
    }

    /// The supported request: the filter names an embed this `?select=` asked for.
    #[test]
    fn a_filter_on_a_selected_embed_is_accepted() {
        assert!(
            refuse_unapplied_embedding_filters(&[embed("posts")], &[], &filters(&["posts"]), false)
                .is_ok()
        );
    }

    /// And on a selected **count**, which reads the same map since #1285 — so it is applied,
    /// and refusing it here would refuse a request the engine honours.
    #[test]
    fn a_filter_on_a_selected_count_is_accepted() {
        assert!(
            refuse_unapplied_embedding_filters(
                &[],
                &["posts".to_string()],
                &filters(&["posts"]),
                false
            )
            .is_ok()
        );
    }

    /// The defect: nothing selected, so nothing reads the filter.
    ///
    /// Both empty selection lists is the no-`?select=` case, which never reached an embed
    /// pass at all — `handle_get` skips the block when both are empty, which is why the
    /// check runs before it.
    #[test]
    fn a_filter_on_nothing_selected_is_refused() {
        let err =
            refuse_unapplied_embedding_filters(&[], &[], &filters(&["posts"]), false).unwrap_err();
        assert_eq!(err.status, axum::http::StatusCode::BAD_REQUEST);
        assert!(err.message.contains("`posts.status`"), "{}", err.message);
        assert!(err.message.contains("`posts(...)`"), "{}", err.message);
    }

    /// A request can be right about one relationship and wrong about another, and only the
    /// second is named. A refusal that named both would send the client to change a
    /// parameter that was already correct.
    #[test]
    fn only_the_unapplied_half_of_a_mixed_request_is_named() {
        let err = refuse_unapplied_embedding_filters(
            &[embed("posts")],
            &[],
            &filters(&["posts", "comments"]),
            false,
        )
        .unwrap_err();
        assert!(err.message.contains("`comments.status`"), "{}", err.message);
        assert!(!err.message.contains("`posts.status`"), "{}", err.message);
    }

    /// `Prefer: handling=lenient` ignores it, as the extractor's unknown-parameter branch
    /// does and as #1279 gave the other dotted-parameter refusal.
    #[test]
    fn lenient_handling_ignores_it() {
        assert!(
            refuse_unapplied_embedding_filters(&[], &[], &filters(&["posts"]), true).is_ok(),
            "lenient means the server may ignore what it cannot use"
        );
    }

    /// No filters, nothing to say — on any selection.
    #[test]
    fn a_request_with_no_filters_is_never_refused() {
        assert!(refuse_unapplied_embedding_filters(&[], &[], &HashMap::new(), false).is_ok());
        assert!(
            refuse_unapplied_embedding_filters(&[embed("posts")], &[], &HashMap::new(), false)
                .is_ok()
        );
    }
}

// ---------------------------------------------------------------------------
// A page needs a level to apply it to
// ---------------------------------------------------------------------------

#[cfg(test)]
mod unapplied_embedding_pages {
    use std::collections::BTreeMap;

    use super::super::query::refuse_unapplied_embedding_pages;
    use crate::routes::rest::params::{EmbeddedSpec, SelectEntry};

    fn pages(paths: &[&str]) -> BTreeMap<String, u32> {
        paths.iter().map(|p| ((*p).to_string(), 5)).collect()
    }

    fn embed(relationship: &str, fields: Vec<SelectEntry>) -> EmbeddedSpec {
        EmbeddedSpec {
            relationship: relationship.to_string(),
            rename: None,
            fields,
        }
    }

    /// `posts(id,comments(id))` embeds two levels, `posts` and `posts.comments`.
    fn posts_with_comments() -> Vec<EmbeddedSpec> {
        vec![embed(
            "posts",
            vec![
                SelectEntry::Field("id".to_string()),
                SelectEntry::Embedded(embed(
                    "comments",
                    vec![SelectEntry::Field("id".to_string())],
                )),
            ],
        )]
    }

    #[test]
    fn a_page_on_an_embedded_level_is_accepted_at_any_depth() {
        let embeds = posts_with_comments();
        assert!(refuse_unapplied_embedding_pages(&embeds, &pages(&["posts"]), false).is_ok());
        assert!(
            refuse_unapplied_embedding_pages(&embeds, &pages(&["posts.comments"]), false).is_ok()
        );
    }

    /// A nested relationship's bare name is not its path: `comments.limit` names a
    /// top-level `comments` this request does not embed.
    #[test]
    fn a_page_on_a_level_not_embedded_is_refused_by_its_path() {
        let err =
            refuse_unapplied_embedding_pages(&posts_with_comments(), &pages(&["comments"]), false)
                .unwrap_err();
        assert_eq!(err.status, axum::http::StatusCode::BAD_REQUEST);
        assert!(err.message.contains("`comments.limit`"), "{}", err.message);
    }

    /// A count has no rows to page, so `posts.count` does not apply `posts.limit`.
    #[test]
    fn a_count_does_not_apply_a_page() {
        assert!(refuse_unapplied_embedding_pages(&[], &pages(&["posts"]), false).is_err());
    }

    #[test]
    fn lenient_handling_ignores_it() {
        assert!(refuse_unapplied_embedding_pages(&[], &pages(&["posts"]), true).is_ok());
    }
}

#[cfg(test)]
mod secret_headers {
    use std::sync::Arc;

    use axum::http::HeaderMap;
    use fraiseql_core::runtime::Executor;
    use fraiseql_test_utils::failing_adapter::FailingAdapter;

    use super::unapplicable_filter::two_routes;
    use crate::routes::rest::{
        handler::{RestHandler, RestResponse},
        resource::RestRouteTable,
    };

    /// A handler built with [`RestHandler::new`] alone, told no secret headers, still reads
    /// `x-api-key` as a credential: a cacheable read carrying it is answered `private`,
    /// and the same read without it `public`.
    #[tokio::test]
    async fn a_handler_told_no_secret_headers_still_reads_the_api_key_header() {
        let mut schema = two_routes();
        let mut rest_config = schema.rest_config.clone().unwrap();
        rest_config.default_cache_ttl = 60;
        schema.rest_config = Some(rest_config.clone());
        let executor = Arc::new(Executor::new(schema.clone(), Arc::new(FailingAdapter::new())));
        let route_table = RestRouteTable::from_compiled_schema(&schema).unwrap();
        let handler = RestHandler::new(&executor, &schema, &rest_config, &route_table);
        let cache_control = |response: &RestResponse| {
            response.headers.get("cache-control").unwrap().to_str().unwrap().to_owned()
        };
        let anonymous = handler.handle_get("/fixed", &[], &HeaderMap::new(), None).await.unwrap();
        assert!(cache_control(&anonymous).starts_with("public"), "{}", cache_control(&anonymous));
        let mut headers = HeaderMap::new();
        headers.insert("x-api-key", "k".parse().unwrap());
        let keyed = handler.handle_get("/fixed", &[], &headers, None).await.unwrap();
        assert!(cache_control(&keyed).starts_with("private"), "{}", cache_control(&keyed));
    }
}

mod relay_links {
    use fraiseql_core::runtime::relay::{
        KEYSET_CURSOR_VERSION, KeysetCursor, encode_keyset_cursor,
    };
    use serde_json::json;

    use super::super::relay_page::body;
    use crate::routes::rest::params::PaginationParams;

    /// A keyset cursor whose sort value is `Až`: its base64 holds a `+` and `=` padding.
    fn cursor_with_a_plus() -> String {
        let cursor = encode_keyset_cursor(&KeysetCursor {
            version:   KEYSET_CURSOR_VERSION,
            ordering:  "0123456789abcdef".to_string(),
            sort_keys: vec![Some("Až".to_string())],
            position:  json!(42),
        });
        assert!(cursor.contains('+') && cursor.ends_with('='), "{cursor}");
        cursor
    }

    /// The links a relay page answers carry its cursors percent-encoded, so a `+`, `/` or `=`
    /// in a cursor reaches the next request as itself.
    #[test]
    fn a_relay_links_cursor_is_percent_encoded() {
        let cursor = cursor_with_a_plus();
        let connection = json!({
            "edges": [],
            "pageInfo": {
                "hasNextPage": true,
                "hasPreviousPage": true,
                "startCursor": cursor,
                "endCursor": cursor,
            },
        });
        let pagination = PaginationParams::Cursor {
            first:  Some(2),
            after:  None,
            last:   None,
            before: None,
        };
        let page = body(&connection, None, &pagination, "/rest/v1/users", &[("sort", "name")]);
        let encoded = cursor.replace('+', "%2B").replace('/', "%2F").replace('=', "%3D");
        assert_eq!(
            page["links"]["next"],
            json!(format!("/rest/v1/users?sort=name&first=2&after={encoded}"))
        );
        assert_eq!(
            page["links"]["prev"],
            json!(format!("/rest/v1/users?sort=name&last=2&before={encoded}"))
        );
    }
}
