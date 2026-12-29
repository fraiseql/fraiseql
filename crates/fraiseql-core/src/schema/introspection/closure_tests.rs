//! Introspection is closed: every type it names (a field's or an argument's type, an
//! interface, a possible type, a root) is one of the types it publishes. A client builds its
//! schema from these types, and refuses one that names a type it does not define.

#![allow(clippy::unwrap_used)] // Reason: test code, panics are acceptable

use std::collections::BTreeSet;

use super::{IntrospectionBuilder, IntrospectionSchema, IntrospectionType};
use crate::{
    compiler::relay::inject_relay_types,
    schema::{
        CompiledSchema, FieldDefinition, FieldType, InterfaceDefinition, QueryDefinition,
        TypeDefinition, UnionDefinition,
    },
};

/// The named type a reference resolves to, through its `LIST` / `NON_NULL` wrappers.
fn named(reference: &IntrospectionType) -> &str {
    match (&reference.name, &reference.of_type) {
        (Some(name), _) => name,
        (None, Some(inner)) => named(inner),
        (None, None) => "",
    }
}

/// Every type name `introspection` refers to that is not one of its types.
fn undefined_references(introspection: &IntrospectionSchema) -> BTreeSet<String> {
    let defined: BTreeSet<&str> =
        introspection.types.iter().filter_map(|t| t.name.as_deref()).collect();
    let mut referenced: BTreeSet<String> = BTreeSet::new();
    let mut refer = |name: &str| {
        referenced.insert(name.to_string());
    };
    refer(&introspection.query_type.name);
    for root in [
        &introspection.mutation_type,
        &introspection.subscription_type,
    ]
    .into_iter()
    .flatten()
    {
        refer(&root.name);
    }
    for ty in &introspection.types {
        for field in ty.fields.iter().flatten() {
            refer(named(&field.field_type));
            for arg in &field.args {
                refer(named(&arg.input_type));
            }
        }
        for input in ty.input_fields.iter().flatten() {
            refer(named(&input.input_type));
        }
        for other in ty.interfaces.iter().flatten().chain(ty.possible_types.iter().flatten()) {
            refer(&other.name);
        }
    }
    for directive in &introspection.directives {
        for arg in &directive.args {
            refer(named(&arg.input_type));
        }
    }
    referenced.into_iter().filter(|name| !defined.contains(name.as_str())).collect()
}

/// `Item` (`id`, `name`, `pk_item`), marked `relay` when `relay_type`, read from `v_item`; the
/// interface `Named` it implements and the union `Hit = Item`; the relay query `items`, the
/// list `named` and the list `hits`. The Relay surface is generated as the compiler does.
fn schema(relay_type: bool) -> CompiledSchema {
    let mut schema = CompiledSchema::new();
    schema.types.push(TypeDefinition {
        fields: vec![
            FieldDefinition::new("id", FieldType::Id),
            FieldDefinition::nullable("name", FieldType::String),
            FieldDefinition::new("pk_item", FieldType::Int),
        ],
        implements: vec!["Named".to_string()],
        relay: relay_type,
        ..TypeDefinition::new("Item", "v_item")
    });
    schema.interfaces.push(
        InterfaceDefinition::new("Named").with_field(FieldDefinition::new("id", FieldType::Id)),
    );
    let mut hit = UnionDefinition::new("Hit");
    hit.member_types = vec!["Item".to_string()];
    schema.unions.push(hit);
    let mut items =
        QueryDefinition::new("items", "Item").returning_list().with_sql_source("v_item");
    items.relay = true;
    items.relay_cursor_column = Some("pk_item".to_string());
    schema.queries.push(items);
    for (name, ty) in [("named", "Named"), ("hits", "Hit")] {
        schema
            .queries
            .push(QueryDefinition::new(name, ty).returning_list().with_sql_source("v_item"));
    }
    inject_relay_types(&mut schema).unwrap();
    schema.build_indexes();
    schema
}

/// A schema with a relay query, loaded as a server loads it, names only types it publishes.
#[test]
fn introspection_names_only_the_types_it_publishes() {
    let loaded = CompiledSchema::from_json(&schema(true).to_json().unwrap(), false).unwrap();
    let undefined = undefined_references(&IntrospectionBuilder::build(&loaded));
    assert!(
        undefined.is_empty(),
        "introspection names types it does not publish: {undefined:?}"
    );
}

/// The check sees a type introspection names and does not publish: a relay query over a type
/// not marked `relay`, a schema the loader refuses, names a connection nothing generated.
#[test]
fn the_closure_check_names_a_connection_nothing_generated() {
    let undefined = undefined_references(&IntrospectionBuilder::build(&schema(false)));
    assert!(undefined.contains("ItemConnection"), "{undefined:?}");
}
