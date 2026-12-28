//! `__schema` query response construction.
//!
//! Builds the Query, Mutation, and Subscription root introspection types, and
//! the `IntrospectionBuilder` and `IntrospectionResponses` public entry points.

use std::{collections::HashMap, sync::Arc};

use super::{
    super::{
        CompiledSchema, MutationDefinition, QueryDefinition, SubscriptionDefinition,
        fact_table_surface::FactRoot,
    },
    directive_builder::{build_custom_directives, builtin_directives},
    field_resolver::{build_arg_input_value, type_ref},
    type_resolver::{
        build_enum_type, build_input_object_type, build_interface_type, build_object_type,
        build_union_type, builtin_scalars, referenced_scalar_type,
    },
    types::{
        IntrospectionField, IntrospectionInputValue, IntrospectionSchema, IntrospectionType,
        IntrospectionTypeRef, TypeKind,
    },
};

/// The query root's type name: the one introspection and the SDL publish, and the root a
/// request's selection is collected on.
pub const QUERY_TYPE_NAME: &str = "Query";
/// The mutation root's type name, published when the schema has a mutation.
pub const MUTATION_TYPE_NAME: &str = "Mutation";
/// The subscription root's type name, published when the schema has a subscription.
pub const SUBSCRIPTION_TYPE_NAME: &str = "Subscription";

// =============================================================================
// IntrospectionBuilder
// =============================================================================

/// Builds introspection schema from compiled schema.
#[must_use = "call .build() to construct the final value"]
pub struct IntrospectionBuilder;

impl IntrospectionBuilder {
    /// Build complete introspection schema from compiled schema.
    #[must_use]
    pub fn build(schema: &CompiledSchema) -> IntrospectionSchema {
        let mut types = Vec::new();

        // Add built-in scalar types
        types.extend(builtin_scalars());

        // Add user-defined types, and the fact-table rows
        for type_def in schema.types.iter().chain(&schema.derived.fact_rows) {
            types.push(build_object_type(type_def));
        }
        // The element type of every translations sibling (#1513).
        if schema.types.iter().any(|t| t.fields.iter().any(|f| f.localized)) {
            types.push(super::field_resolver::build_localized_string_type());
        }

        // Add enum types
        for enum_def in &schema.enums {
            types.push(build_enum_type(enum_def));
        }

        // Add input object types
        for input_def in &schema.input_types {
            types.push(build_input_object_type(input_def, schema));
        }
        // The input types of localized arguments and input fields (#1513).
        if schema.has_localized_inputs() {
            types.extend(super::field_resolver::build_localized_input_types());
        }

        // Add interface types
        for interface_def in &schema.interfaces {
            types.push(build_interface_type(interface_def, schema));
        }

        // Add union types
        for union_def in &schema.unions {
            types.push(build_union_type(union_def));
        }

        // Add Query root type
        types.push(build_query_type(schema));

        // Add Mutation root type if mutations exist
        if !schema.mutations.is_empty() {
            types.push(build_mutation_type(schema));
        }

        // Add Subscription root type if subscriptions exist
        if !schema.subscriptions.is_empty() {
            types.push(build_subscription_type(schema));
        }

        // Publish a SCALAR node for every leaf name the schema references but does
        // not define (#1156), from the same collection the SDL declares
        // `scalar Name` from — so the two surfaces agree by construction rather
        // than by coincidence. Without this, `__schema` advertised names that
        // resolved to nothing: a field typed `Object(datetime)` where no type
        // declares `datetime` introspected as an OBJECT reference with no node
        // behind it.
        //
        // This runs last, and skips any name already published, because
        // `referenced_scalars` excludes only the five GraphQL built-ins while
        // `builtin_scalars` publishes more — `DateTime`, `UUID`, `JSON`, `Date`,
        // `Time`, `BigInt` and `Decimal` are referenced names that already have a
        // node. A duplicate would be invalid GraphQL and would silently collapse
        // in `build_type_map`, which is a last-write-wins `HashMap`.
        let published: std::collections::HashSet<&str> =
            types.iter().filter_map(|t| t.name.as_deref()).collect();
        let dangling: Vec<String> = schema
            .referenced_scalars()
            .into_iter()
            .filter(|name| !published.contains(name.as_str()))
            .collect();
        types.extend(dangling.iter().map(|name| referenced_scalar_type(name)));

        // Build directives: built-in + custom
        let mut directives = builtin_directives();
        directives.extend(build_custom_directives(&schema.directives, schema));

        IntrospectionSchema {
            description: Some("FraiseQL GraphQL Schema".to_string()),
            types,
            query_type: IntrospectionTypeRef {
                name: "Query".to_string(),
            },
            mutation_type: if schema.mutations.is_empty() {
                None
            } else {
                Some(IntrospectionTypeRef {
                    name: "Mutation".to_string(),
                })
            },
            subscription_type: if schema.subscriptions.is_empty() {
                None
            } else {
                Some(IntrospectionTypeRef {
                    name: "Subscription".to_string(),
                })
            },
            directives,
        }
    }

    /// Build a lookup map for `__type(name:)` queries.
    #[must_use]
    pub fn build_type_map(schema: &IntrospectionSchema) -> HashMap<String, IntrospectionType> {
        let mut map = HashMap::new();
        for t in &schema.types {
            if let Some(ref name) = t.name {
                map.insert(name.clone(), t.clone());
            }
        }
        map
    }

    /// Expose `type_ref` as an associated function for use in tests.
    #[must_use]
    pub fn type_ref(name: &str) -> IntrospectionType {
        type_ref(name)
    }
}

// =============================================================================
// Root type builders
// =============================================================================

/// Build Query root type.
fn build_query_type(schema: &CompiledSchema) -> IntrospectionType {
    let mut fields: Vec<IntrospectionField> =
        schema.queries.iter().map(|q| build_query_field(q, schema)).collect();
    fields.extend(schema.derived.fact_roots.iter().map(|root| build_fact_root_field(root, schema)));

    // Inject synthetic `node(id: ID!): Node` field when the schema publishes it.
    if schema.publishes_node() && !fields.iter().any(|f| f.name == "node") {
        fields.push(build_node_query_field());
    }

    IntrospectionType {
        kind:               TypeKind::Object,
        name:               Some("Query".to_string()),
        description:        Some("Root query type".to_string()),
        fields:             Some(fields),
        interfaces:         Some(vec![]),
        possible_types:     None,
        enum_values:        None,
        input_fields:       None,
        of_type:            None,
        specified_by_u_r_l: None,
    }
}

/// Build a fact-table root (#1800): a non-null list of its rows, under its routed name, which
/// the naming convention does not recase.
fn build_fact_root_field(root: &FactRoot, schema: &CompiledSchema) -> IntrospectionField {
    let mut query =
        QueryDefinition::new(root.name.as_str(), root.row_type.as_deref().unwrap_or("JSON"))
            .returning_list();
    query.nullable = false;
    query.arguments.clone_from(&root.arguments);
    query.description = Some(format!(
        "{} over fact table `{}`.",
        if root.row_type.is_some() {
            "Aggregates"
        } else {
            "Window functions"
        },
        root.fact_table
    ));
    let mut field = build_query_field(&query, schema);
    field.name.clone_from(&root.name);
    field
}

/// Build Mutation root type.
fn build_mutation_type(schema: &CompiledSchema) -> IntrospectionType {
    let fields: Vec<IntrospectionField> =
        schema.mutations.iter().map(|m| build_mutation_field(m, schema)).collect();

    IntrospectionType {
        kind:               TypeKind::Object,
        name:               Some("Mutation".to_string()),
        description:        Some("Root mutation type".to_string()),
        fields:             Some(fields),
        interfaces:         Some(vec![]),
        possible_types:     None,
        enum_values:        None,
        input_fields:       None,
        of_type:            None,
        specified_by_u_r_l: None,
    }
}

/// Build Subscription root type.
fn build_subscription_type(schema: &CompiledSchema) -> IntrospectionType {
    let fields: Vec<IntrospectionField> = schema
        .subscriptions
        .iter()
        .map(|s| build_subscription_field(s, schema))
        .collect();

    IntrospectionType {
        kind:               TypeKind::Object,
        name:               Some("Subscription".to_string()),
        description:        Some("Root subscription type".to_string()),
        fields:             Some(fields),
        interfaces:         Some(vec![]),
        possible_types:     None,
        enum_values:        None,
        input_fields:       None,
        of_type:            None,
        specified_by_u_r_l: None,
    }
}

// =============================================================================
// Operation field builders
// =============================================================================

/// Build query field introspection.
fn build_query_field(query: &QueryDefinition, schema: &CompiledSchema) -> IntrospectionField {
    // Relay connection queries expose `XxxConnection` as their return type
    // (always non-null) and add the four standard cursor arguments.
    if query.relay {
        return build_relay_query_field(query, schema);
    }
    if query.returns_count {
        return build_count_query_field(query, schema);
    }

    let return_type = type_ref(&query.return_type);
    let return_type = if query.returns_list {
        // `[T!]`: list items are non-null (#1522), as the SDL and generated clients publish.
        let item = IntrospectionType {
            kind:               TypeKind::NonNull,
            name:               None,
            description:        None,
            fields:             None,
            interfaces:         None,
            possible_types:     None,
            enum_values:        None,
            input_fields:       None,
            of_type:            Some(Box::new(return_type)),
            specified_by_u_r_l: None,
        };
        IntrospectionType {
            kind:               TypeKind::List,
            name:               None,
            description:        None,
            fields:             None,
            interfaces:         None,
            possible_types:     None,
            enum_values:        None,
            input_fields:       None,
            of_type:            Some(Box::new(item)),
            specified_by_u_r_l: None,
        }
    } else {
        return_type
    };

    let return_type = if query.nullable {
        return_type
    } else {
        IntrospectionType {
            kind:               TypeKind::NonNull,
            name:               None,
            description:        None,
            fields:             None,
            interfaces:         None,
            possible_types:     None,
            enum_values:        None,
            input_fields:       None,
            of_type:            Some(Box::new(return_type)),
            specified_by_u_r_l: None,
        }
    };

    // Build arguments, including the auto-wired `where`/`orderBy`/`limit`/`offset`
    // arguments derived from `auto_params` so introspection matches the `_service`
    // SDL and generated clients.
    let args: Vec<IntrospectionInputValue> = query
        .graphql_arguments(schema)
        .iter()
        .map(|a| build_arg_input_value(a, schema))
        .collect();

    IntrospectionField {
        name: schema.display_name(&query.name),
        description: query.description.clone(),
        args,
        field_type: return_type,
        is_deprecated: query.is_deprecated(),
        deprecation_reason: query.deprecation_reason().map(ToString::to_string),
    }
}

/// Build introspection for a count sibling query (#938).
///
/// `query.return_type` is the **entity** type — the filter machinery is keyed on
/// it — so the rendered type is built from `Int` rather than from it. Always
/// `Int!`: a nullable count would put "matched no rows" and "could not answer"
/// in the same branch for every client that reads it.
fn build_count_query_field(query: &QueryDefinition, schema: &CompiledSchema) -> IntrospectionField {
    let return_type = IntrospectionType {
        kind:               TypeKind::NonNull,
        name:               None,
        description:        None,
        fields:             None,
        interfaces:         None,
        possible_types:     None,
        enum_values:        None,
        input_fields:       None,
        of_type:            Some(Box::new(type_ref("Int"))),
        specified_by_u_r_l: None,
    };

    // `graphql_arguments()` yields `where` alone here: `count_sibling` clears the
    // pagination auto-params, because a total that shrank with the page would not
    // be the total.
    let args: Vec<IntrospectionInputValue> = query
        .graphql_arguments(schema)
        .iter()
        .map(|a| build_arg_input_value(a, schema))
        .collect();

    IntrospectionField {
        name: schema.display_name(&query.name),
        description: query.description.clone(),
        args,
        field_type: return_type,
        is_deprecated: query.is_deprecated(),
        deprecation_reason: query.deprecation_reason().map(ToString::to_string),
    }
}

/// Build introspection for a Relay connection query.
///
/// Relay connection queries differ from normal list queries:
/// - Return type is `XxxConnection!` (non-null), not `[Xxx!]!`
/// - Arguments are `first: Int, after: String, last: Int, before: String` (instead of
///   `limit`/`offset`)
fn build_relay_query_field(query: &QueryDefinition, schema: &CompiledSchema) -> IntrospectionField {
    let connection_type = crate::schema::relay_surface::connection_type(&query.return_type);

    // Return type: XxxConnection! (always non-null)
    let return_type = IntrospectionType {
        kind:               TypeKind::NonNull,
        name:               None,
        description:        None,
        fields:             None,
        interfaces:         None,
        possible_types:     None,
        enum_values:        None,
        input_fields:       None,
        of_type:            Some(Box::new(type_ref(&connection_type))),
        specified_by_u_r_l: None,
    };

    // Standard Relay cursor arguments.
    let nullable_int = || IntrospectionType {
        kind:               TypeKind::Scalar,
        name:               Some("Int".to_string()),
        description:        None,
        fields:             None,
        interfaces:         None,
        possible_types:     None,
        enum_values:        None,
        input_fields:       None,
        of_type:            None,
        specified_by_u_r_l: None,
    };
    let nullable_string = || IntrospectionType {
        kind:               TypeKind::Scalar,
        name:               Some("String".to_string()),
        description:        None,
        fields:             None,
        interfaces:         None,
        possible_types:     None,
        enum_values:        None,
        input_fields:       None,
        of_type:            None,
        specified_by_u_r_l: None,
    };
    let mut relay_args = vec![
        IntrospectionInputValue {
            name:               "first".to_string(),
            description:        Some("Return the first N items.".to_string()),
            input_type:         nullable_int(),
            default_value:      None,
            is_deprecated:      false,
            deprecation_reason: None,
            validation_rules:   vec![],
        },
        IntrospectionInputValue {
            name:               "after".to_string(),
            description:        Some("Cursor: return items after this position.".to_string()),
            input_type:         nullable_string(),
            default_value:      None,
            is_deprecated:      false,
            deprecation_reason: None,
            validation_rules:   vec![],
        },
        IntrospectionInputValue {
            name:               "last".to_string(),
            description:        Some("Return the last N items.".to_string()),
            input_type:         nullable_int(),
            default_value:      None,
            is_deprecated:      false,
            deprecation_reason: None,
            validation_rules:   vec![],
        },
        IntrospectionInputValue {
            name:               "before".to_string(),
            description:        Some("Cursor: return items before this position.".to_string()),
            input_type:         nullable_string(),
            default_value:      None,
            is_deprecated:      false,
            deprecation_reason: None,
            validation_rules:   vec![],
        },
    ];
    // A connection filters and sorts like a list, through the same derived `where` and
    // `orderBy` (#1159, #1535; ordered relay paging resumes past the sort keys since #1521).
    relay_args.extend(
        query
            .connection_arguments(schema)
            .iter()
            .map(|a| build_arg_input_value(a, schema)),
    );

    IntrospectionField {
        name:               schema.display_name(&query.name),
        description:        query.description.clone(),
        args:               relay_args,
        field_type:         return_type,
        is_deprecated:      query.is_deprecated(),
        deprecation_reason: query.deprecation_reason().map(ToString::to_string),
    }
}

/// Build the synthetic `node(id: ID!): Node` field for the Query root type.
///
/// Injected automatically when the schema contains Relay types (relay=true).
fn build_node_query_field() -> IntrospectionField {
    // Return type: Node (nullable per Relay spec — unknown id returns null).
    // Kind must be INTERFACE because Node is declared as an interface type,
    // not an OBJECT. Relay's compiler uses this to dispatch `... on User` fragments.
    let return_type = IntrospectionType {
        kind:               TypeKind::Interface,
        name:               Some("Node".to_string()),
        description:        None,
        fields:             None,
        interfaces:         None,
        possible_types:     None,
        enum_values:        None,
        input_fields:       None,
        of_type:            None,
        specified_by_u_r_l: None,
    };

    // Argument: id: ID! (non-null)
    let id_arg = IntrospectionInputValue {
        name:               "id".to_string(),
        description:        Some("Globally unique opaque identifier.".to_string()),
        input_type:         IntrospectionType {
            kind:               TypeKind::NonNull,
            name:               None,
            description:        None,
            fields:             None,
            interfaces:         None,
            possible_types:     None,
            enum_values:        None,
            input_fields:       None,
            of_type:            Some(Box::new(type_ref("ID"))),
            specified_by_u_r_l: None,
        },
        default_value:      None,
        is_deprecated:      false,
        deprecation_reason: None,
        validation_rules:   vec![],
    };

    IntrospectionField {
        name:               "node".to_string(),
        description:        Some(
            "Fetch any object that implements the Node interface by its global ID.".to_string(),
        ),
        args:               vec![id_arg],
        field_type:         return_type,
        is_deprecated:      false,
        deprecation_reason: None,
    }
}

/// Build mutation field introspection.
fn build_mutation_field(
    mutation: &MutationDefinition,
    schema: &CompiledSchema,
) -> IntrospectionField {
    // Mutations always return a single object (not a list)
    let return_type = type_ref(&mutation.return_type);

    // Build arguments
    let args: Vec<IntrospectionInputValue> =
        mutation.arguments.iter().map(|a| build_arg_input_value(a, schema)).collect();

    IntrospectionField {
        name: schema.display_name(&mutation.name),
        description: mutation.description.clone(),
        args,
        field_type: return_type,
        is_deprecated: mutation.is_deprecated(),
        deprecation_reason: mutation.deprecation_reason().map(ToString::to_string),
    }
}

/// Build subscription field introspection.
fn build_subscription_field(
    subscription: &SubscriptionDefinition,
    schema: &CompiledSchema,
) -> IntrospectionField {
    // Subscriptions typically return a single item per event
    let return_type = type_ref(&subscription.return_type);

    // Build arguments
    let args: Vec<IntrospectionInputValue> = subscription
        .arguments
        .iter()
        .map(|a| build_arg_input_value(a, schema))
        .collect();

    IntrospectionField {
        name: schema.display_name(&subscription.name),
        description: subscription.description.clone(),
        args,
        field_type: return_type,
        is_deprecated: subscription.is_deprecated(),
        deprecation_reason: subscription.deprecation_reason().map(ToString::to_string),
    }
}

// =============================================================================
// IntrospectionResponses
// =============================================================================

/// Pre-built introspection responses for fast serving.
///
/// Responses are stored as `Arc<serde_json::Value>` so cloning is O(1)
/// (introspection queries are frequent but the schema is immutable).
#[derive(Debug, Clone)]
pub struct IntrospectionResponses {
    /// Full `__schema` response JSON.
    pub schema_response: Arc<serde_json::Value>,
    /// Map of type name -> `__type` response JSON.
    pub type_responses:  HashMap<String, Arc<serde_json::Value>>,
}

impl IntrospectionResponses {
    /// Build introspection responses from compiled schema.
    ///
    /// This is called once at server startup and cached.
    #[must_use]
    pub fn build(schema: &CompiledSchema) -> Self {
        let introspection = IntrospectionBuilder::build(schema);
        let type_map = IntrospectionBuilder::build_type_map(&introspection);

        // Build __schema response
        let schema_response = Arc::new(serde_json::json!({
            "data": {
                "__schema": introspection
            }
        }));

        // Build __type responses for each type
        let mut type_responses = HashMap::new();
        for (name, t) in type_map {
            let response = Arc::new(serde_json::json!({
                "data": {
                    "__type": t
                }
            }));
            type_responses.insert(name, response);
        }

        Self {
            schema_response,
            type_responses,
        }
    }

    /// Filter `@inaccessible` fields from introspection responses.
    ///
    /// Removes fields listed as inaccessible from both `__type` and `__schema`
    /// responses. This is a DX defence-in-depth measure — Apollo Router uses
    /// `_service { sdl }`, not live introspection, so hiding fields here protects
    /// tooling that queries the subgraph directly.
    ///
    /// Does NOT affect data responses or `_entities` results.
    pub fn filter_inaccessible(&mut self, inaccessible: &HashMap<String, Vec<String>>) {
        if inaccessible.is_empty() {
            return;
        }

        // Filter __type responses
        for (type_name, field_names) in inaccessible {
            if let Some(response) = self.type_responses.get_mut(type_name) {
                let mut val = response.as_ref().clone();
                if let Some(fields) =
                    val.pointer_mut("/data/__type/fields").and_then(|v| v.as_array_mut())
                {
                    fields.retain(|f| {
                        f.get("name")
                            .and_then(|n| n.as_str())
                            .is_none_or(|name| !field_names.contains(&name.to_string()))
                    });
                }
                *response = Arc::new(val);
            }
        }

        // Filter __schema response (types array contains the same fields)
        let mut schema_val = self.schema_response.as_ref().clone();
        if let Some(types) =
            schema_val.pointer_mut("/data/__schema/types").and_then(|v| v.as_array_mut())
        {
            for type_val in types.iter_mut() {
                let type_name = type_val.get("name").and_then(|n| n.as_str()).unwrap_or("");
                if let Some(field_names) = inaccessible.get(type_name) {
                    if let Some(fields) = type_val.get_mut("fields").and_then(|v| v.as_array_mut())
                    {
                        fields.retain(|f| {
                            f.get("name")
                                .and_then(|n| n.as_str())
                                .is_none_or(|name| !field_names.contains(&name.to_string()))
                        });
                    }
                }
            }
        }
        self.schema_response = Arc::new(schema_val);
    }

    /// Get response for `__type(name: "...")` query.
    #[must_use]
    pub fn get_type_response(&self, type_name: &str) -> serde_json::Value {
        self.type_responses.get(type_name).map_or_else(
            || {
                serde_json::json!({
                    "data": {
                        "__type": null
                    }
                })
            },
            |v| v.as_ref().clone(),
        )
    }
}
