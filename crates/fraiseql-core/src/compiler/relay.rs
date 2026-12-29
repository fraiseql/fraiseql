//! The Relay surface a schema with Relay types is given: the `Node` interface, `PageInfo`, and
//! a `<T>Edge` and `<T>Connection` per Relay type.
//!
//! A compile step: the schema converter runs it once the document is assembled, and a
//! schema built in Rust (a test fixture) runs the same step, so there is one way the
//! surface comes to exist.

use crate::schema::{
    CompiledSchema, FieldDefinition, FieldDenyPolicy, FieldType, InterfaceDefinition,
    TypeDefinition,
    relay_surface::{
        CONNECTION_FIELDS, EDGE_FIELDS, PAGE_INFO_FIELDS, PAGE_INFO_TYPE, SurfaceField,
        connection_type, edge_type,
    },
};

/// Give `schema` the Relay surface of its Relay types (`relay = true`); a schema with none is
/// left as it is.
///
/// For each Relay type `T`:
/// - `"Node"` is added to `T.implements` (if not already present);
/// - `TEdge { cursor: String!, node: T }` is generated;
/// - `TConnection { edges: [TEdge!]!, pageInfo: PageInfo!, totalCount: Int }` is generated.
///
/// Once: the `PageInfo` type (`hasNextPage: Boolean!`, `hasPreviousPage: Boolean!`,
/// `startCursor: String`, `endCursor: String`) and the `Node` interface (`id: ID!`).
/// An interface the schema already declares as `Node` is kept.
///
/// A compile step. It does not check that each Relay type can back `id: ID!`: the caller
/// refuses a schema whose Relay type cannot, before running it.
///
/// # Errors
///
/// Every type the schema declares under a name generated for its Relay types
/// ([`generated_names_taken`]); the schema is then given nothing.
pub fn inject_relay_types(schema: &mut CompiledSchema) -> Result<(), Vec<GeneratedNameTaken>> {
    let relay_types = relay_types(schema);

    if relay_types.is_empty() {
        return Ok(());
    }
    let taken = generated_names_taken(schema);
    if !taken.is_empty() {
        return Err(taken);
    }

    // --- Node interface (inject once if not already present) ---
    let has_node_interface = schema.interfaces.iter().any(|i| i.name == "Node");
    if !has_node_interface {
        let node_id_field = FieldDefinition {
            name:               "id".into(),
            field_type:         FieldType::Id,
            nullable:           false,
            description:        Some("Globally unique identifier (UUID).".to_string()),
            default_value:      None,
            vector_config:      None,
            vector_distance:    None,
            alias:              None,
            deprecation:        None,
            requires_scope:     None,
            on_deny:            FieldDenyPolicy::default(),
            authorize:          false,
            encryption:         None,
            hierarchy:          None,
            unique:             false,
            localized:          false,
            scoped_like_parent: false,
            period:             None,
        };
        schema.interfaces.push(
            InterfaceDefinition::new("Node")
                .with_description("Relay Node interface — types with a globally unique ID.")
                .with_field(node_id_field),
        );
    }

    // --- PageInfo type, once ---
    let page_info = TypeDefinition {
        name:                PAGE_INFO_TYPE.into(),
        sql_source:          String::new().into(), // synthetic — no DB source
        jsonb_column:        String::new(),
        fields:              surface_fields(&PAGE_INFO_FIELDS, ""),
        description:         Some("Relay pagination info.".to_string()),
        sql_projection_hint: None,
        implements:          Vec::new(),
        requires_role:       None,
        is_error:            false,
        relay:               false,
        internal:            false,
        embedded:            false,
        relationships:       Vec::new(),
        inject_params:       indexmap::IndexMap::new(),
        subscription_policy: None,
    };
    schema.types.push(page_info);

    // --- Add "Node" to implements of each relay type ---
    for type_def in &mut schema.types {
        if type_def.relay && !type_def.implements.iter().any(|i| i == "Node") {
            type_def.implements.push("Node".to_string());
        }
    }

    // --- Generate XxxEdge and XxxConnection for each relay type ---
    let mut new_types: Vec<TypeDefinition> = Vec::new();

    for type_name in &relay_types {
        let edge_name = edge_type(type_name);
        let conn_name = connection_type(type_name);

        new_types.push(TypeDefinition {
            name:                edge_name.into(),
            sql_source:          String::new().into(),
            jsonb_column:        String::new(),
            fields:              surface_fields(&EDGE_FIELDS, type_name),
            description:         Some(format!("An edge in the {type_name} Relay connection.")),
            sql_projection_hint: None,
            implements:          Vec::new(),
            requires_role:       None,
            is_error:            false,
            relay:               false,
            internal:            false,
            embedded:            false,
            relationships:       Vec::new(),
            inject_params:       indexmap::IndexMap::new(),
            subscription_policy: None,
        });

        new_types.push(TypeDefinition {
            name:                conn_name.into(),
            sql_source:          String::new().into(),
            jsonb_column:        String::new(),
            fields:              surface_fields(&CONNECTION_FIELDS, type_name),
            description:         Some(format!(
                "A Relay connection for paginating {type_name} records."
            )),
            sql_projection_hint: None,
            implements:          Vec::new(),
            requires_role:       None,
            is_error:            false,
            relay:               false,
            internal:            false,
            embedded:            false,
            relationships:       Vec::new(),
            inject_params:       indexmap::IndexMap::new(),
            subscription_policy: None,
        });
    }

    schema.types.extend(new_types);
    Ok(())
}

/// The declarations of the surface's `fields`, in a connection over `node_type`.
fn surface_fields(fields: &[SurfaceField], node_type: &str) -> Vec<FieldDefinition> {
    fields
        .iter()
        .map(|f| FieldDefinition {
            name:               f.name.into(),
            field_type:         f.holds.field_type(node_type),
            nullable:           f.nullable,
            description:        Some(f.description.to_string()),
            default_value:      None,
            vector_config:      None,
            vector_distance:    None,
            alias:              None,
            deprecation:        None,
            requires_scope:     None,
            on_deny:            FieldDenyPolicy::default(),
            authorize:          false,
            encryption:         None,
            hierarchy:          None,
            unique:             false,
            localized:          false,
            scoped_like_parent: false,
            period:             None,
        })
        .collect()
}

/// A type a schema declares under a name the Relay surface generates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GeneratedNameTaken {
    /// A Relay type's `<T>Edge` or `<T>Connection`.
    OfType {
        /// The declared type's name.
        declared:   String,
        /// The Relay type `T`.
        relay_type: String,
        /// The other types generated with it: the edge or connection, and `PageInfo`.
        with:       [String; 2],
    },
    /// `PageInfo`, generated once for every Relay type.
    PageInfo {
        /// The schema's Relay types.
        relay_types: Vec<String>,
    },
}

impl GeneratedNameTaken {
    /// The declared type's name.
    #[must_use]
    pub fn declared(&self) -> &str {
        match self {
            Self::OfType { declared, .. } => declared,
            Self::PageInfo { .. } => PAGE_INFO_TYPE,
        }
    }
}

/// The names of `schema`'s Relay types (`relay = true`), in declaration order: the types
/// the Relay surface is generated for.
fn relay_types(schema: &CompiledSchema) -> Vec<String> {
    schema.types.iter().filter(|t| t.relay).map(|t| t.name.to_string()).collect()
}

/// Whether `name` is one of the types the compiler generates for Relay.
///
/// Those are the types [`inject_relay_types`] gives a schema: `PageInfo`, and each Relay
/// type's `<T>Edge` and `<T>Connection`. A schema with no Relay type is generated none, so a
/// type it declares as `PageInfo` is its own.
#[must_use]
pub fn is_relay_surface_type(schema: &CompiledSchema, name: &str) -> bool {
    let relay_types = relay_types(schema);
    !relay_types.is_empty()
        && (name == PAGE_INFO_TYPE
            || relay_types.iter().any(|t| name == edge_type(t) || name == connection_type(t)))
}

/// Each type `schema` declares under a name generated for its Relay types.
///
/// A Relay type's (`relay = true`) `<T>Edge` or `<T>Connection`, and `PageInfo` when the
/// schema has a Relay type. Empty for a schema with no Relay type.
#[must_use]
pub fn generated_names_taken(schema: &CompiledSchema) -> Vec<GeneratedNameTaken> {
    let relay_types = relay_types(schema);
    if relay_types.is_empty() {
        return Vec::new();
    }
    let declared = |name: &str| schema.types.iter().any(|t| t.name == name);
    let mut taken: Vec<GeneratedNameTaken> = Vec::new();
    for relay in &relay_types {
        let (edge, connection) = (edge_type(relay), connection_type(relay));
        for (name, other) in [(&edge, &connection), (&connection, &edge)] {
            if declared(name) {
                taken.push(GeneratedNameTaken::OfType {
                    declared:   name.clone(),
                    relay_type: relay.clone(),
                    with:       [other.clone(), PAGE_INFO_TYPE.to_string()],
                });
            }
        }
    }
    if declared(PAGE_INFO_TYPE) {
        taken.push(GeneratedNameTaken::PageInfo { relay_types });
    }
    taken
}
