//! The compiled schema's types, as the selection normaliser reads them ([`SchemaTypes`]).
//!
//! It lives beside the schema, not in the normaliser, so the normaliser depends on the trait
//! alone and never on what the schema depends on. Only what the schema declares. The positions
//! FraiseQL synthesises (a Relay connection's `edges`, `node` and `pageInfo`, a mutation's result
//! being one of its error types) are typed by the reader of each, not here.

use crate::{
    graphql::selection_tree::{FieldKind, SchemaTypes},
    schema::{CompiledSchema, FieldType, TypeDefinition},
};

impl SchemaTypes for CompiledSchema {
    fn possible_types(&self, name: &str) -> Option<Vec<String>> {
        if self.find_type(name).is_some() {
            return Some(vec![name.to_string()]);
        }
        if self.find_interface(name).is_some() {
            return Some(
                self.types
                    .iter()
                    .filter(|t| t.implements.iter().any(|i| i == name))
                    .map(|t| t.name.to_string())
                    .collect(),
            );
        }
        self.find_union(name).map(|u| u.member_types.clone())
    }

    fn field_kind(&self, object: &str, field: &str) -> Option<FieldKind> {
        self.find_type(object)?.selection_field_kind(field)
    }
}

impl TypeDefinition {
    /// What this type's field `field` holds, itself or as a list's elements
    /// ([`SchemaTypes::field_kind`]). `None` when it declares no such field.
    pub(crate) fn selection_field_kind(&self, field: &str) -> Option<FieldKind> {
        let declared = self.find_field(field)?;
        let mut held = &declared.field_type;
        while let Some(item) = held.inner_type() {
            held = item;
        }
        Some(match held {
            FieldType::Object(name) | FieldType::Interface(name) | FieldType::Union(name) => {
                FieldKind::Composite(name.clone())
            },
            _ => FieldKind::Leaf,
        })
    }
}
