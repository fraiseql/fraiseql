//! The compiled schema's types, as the selection normaliser reads them ([`SchemaTypes`]).
//!
//! It lives beside the schema, not in the normaliser, so the normaliser depends on the trait
//! alone and never on what the schema depends on. What the schema publishes for its types: the
//! fields each declares, and each localized field's translations sibling, a list of
//! `LocalizedString`. The positions FraiseQL synthesises around them (a Relay connection's
//! `edges`, `node` and `pageInfo`, a mutation's result being one of its error types) are typed
//! by the reader of each, not here.

use crate::{
    graphql::selection_tree::{FieldKind, SchemaTypes},
    schema::{
        CompiledSchema, FieldType, LOCALIZED_STRING_TYPE, TypeDefinition,
        locale::LOCALIZED_STRING_FIELDS,
    },
};

impl SchemaTypes for CompiledSchema {
    fn possible_types(&self, name: &str) -> Option<Vec<String>> {
        if self.find_type(name).is_some() || self.publishes_localized_string(name) {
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
        if self.publishes_localized_string(object) {
            return LOCALIZED_STRING_FIELDS.contains(&field).then_some(FieldKind::Leaf);
        }
        self.find_type(object)?.selection_field_kind(field)
    }
}

impl CompiledSchema {
    /// Whether `name` is `LocalizedString` and the schema publishes it: it has a localized
    /// field, whose translations sibling lists them. A type it declares under that name is its
    /// own.
    fn publishes_localized_string(&self, name: &str) -> bool {
        name == LOCALIZED_STRING_TYPE
            && self.find_type(name).is_none()
            && self.types.iter().any(|t| t.fields.iter().any(|f| f.localized))
    }
}

impl TypeDefinition {
    /// What this type's field `field` holds, itself or as a list's elements
    /// ([`SchemaTypes::field_kind`]): a localized field's translations sibling holds
    /// `LocalizedString`s. `None` when it publishes no such field.
    pub(crate) fn selection_field_kind(&self, field: &str) -> Option<FieldKind> {
        let Some(declared) = self.find_field(field) else {
            return self
                .translations_of(field)
                .map(|_| FieldKind::Composite(LOCALIZED_STRING_TYPE.to_string()));
        };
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
