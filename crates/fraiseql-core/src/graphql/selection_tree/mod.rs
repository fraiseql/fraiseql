//! An operation's selection, collected once into a typed tree (GraphQL § 6.3.2,
//! `CollectFields`).
//!
//! A document writes its selection with fragments: named spreads, inline fragments on a type,
//! `@skip`/`@include` on any of them, the same response key selected more than once, and
//! `@defer` on a fragment. Which fields a value is answered with depends on all of them and on
//! the value's own type. [`normalise`](crate::graphql::selection_tree::normalise) decides it
//! once, for every type a value can have at each position, and
//! [`shape`](crate::graphql::selection_tree::shape) answers a value through the result. Nothing
//! that reads a [`SelectionTree`](crate::graphql::selection_tree::SelectionTree) meets a
//! fragment.
//!
//! - **Fragments** are read into the set of every object type they apply to (§ 6.3.2,
//!   `DoesFragmentTypeApply`): on the type itself, or on an interface or union it belongs to.
//! - **`@skip` and `@include`** are decided on each field, inline fragment and spread, from the
//!   request's variables.
//! - **A response key selected more than once** is one field, whose selection is every
//!   occurrence's, collected again below it.
//! - **An abstract position** (an interface or a union) holds one field list per object type a
//!   value there can be, so each value is answered with exactly the fragments that apply to it.
//! - **`@defer`** follows the incremental-delivery algorithm of graphql-js 17: a field is delivered
//!   with its parent unless every occurrence of it is under a `@defer` its parent is not under, and
//!   then with the fragments it is under. One deferred fragment inside another is delivered by the
//!   outer one.
//!
//! The parser has already read untyped inline fragments and the fragments at the root into
//! their set, carrying each fragment's directives onto its fields. A `@defer` on a field is
//! therefore one its fragment carried, and is read as that fragment's.

mod collect;
mod shape;

pub use collect::normalise;
pub use shape::{Shaped, shape};

use crate::graphql::{Arguments, Directive};

/// The types a selection is collected against.
///
/// A schema implements it for the positions it types. Every name is a type name of that schema.
pub trait SchemaTypes {
    /// The object types a value of the type `name` can be: `name` itself for an object type,
    /// the object types implementing it for an interface, its members for a union. `None` when
    /// `name` is no object, interface or union type.
    fn possible_types(&self, name: &str) -> Option<Vec<String>>;

    /// What the field `field` of the object type `object` holds, itself or as a list's
    /// elements. `None` when `object` declares no such field.
    fn field_kind(&self, object: &str, field: &str) -> Option<FieldKind>;
}

/// What a field holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FieldKind {
    /// A scalar or an enum value: the field selects nothing below it.
    Leaf,
    /// A value of the object, interface or union type named, which the field selects into.
    Composite(String),
}

/// One operation's selection, collected for the request's variables.
#[derive(Debug, Clone)]
pub struct SelectionTree {
    /// The operation's root type.
    pub root_type: String,
    /// The fields selected on it, in the order the response holds them.
    pub fields:    Vec<SelectionNode>,
    /// Every `@defer` that applied, indexed by [`DeferId`].
    pub defers:    Vec<DeferUsage>,
}

/// A `@defer` that applied: one per fragment it stands on, each time that fragment is read in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeferUsage {
    /// Its `label`, when it has one.
    pub label:  Option<String>,
    /// The `@defer` it stands inside, if any.
    pub parent: Option<DeferId>,
}

/// The index of a [`DeferUsage`] in [`SelectionTree::defers`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DeferId(pub usize);

/// One response key of an object, selected once or more.
#[derive(Debug, Clone)]
pub struct SelectionNode {
    /// The key the response holds it under: the alias, or the field's name.
    pub response_key: String,
    /// The field it reads.
    pub field:        String,
    /// The field's arguments, as its first occurrence writes them (validation has refused two
    /// occurrences that differ, § 5.3.2).
    pub arguments:    Arguments,
    /// The directives its first occurrence writes, other than `@skip`, `@include` and `@defer`,
    /// which collection has decided.
    pub directives:   Vec<Directive>,
    /// The `@defer`s it is delivered under, ascending, none of them inside another. Empty when
    /// some occurrence of it is under no `@defer`. A node is deferred where this differs from
    /// its parent's: the root's is empty.
    pub defer:        Vec<DeferId>,
    /// What it selects below it.
    pub children:     Children,
}

/// The selection below a field.
#[derive(Debug, Clone)]
pub enum Children {
    /// The field holds a leaf value.
    Leaf,
    /// The field holds an object type's values, all answered with `fields`.
    Object {
        /// The object type.
        type_name: String,
        /// The fields selected on it.
        fields:    Vec<SelectionNode>,
    },
    /// The field holds an interface's or a union's values: each is answered with its own
    /// type's member.
    Abstract {
        /// The type the field declares.
        type_name: String,
        /// One field list per object type a value there can be.
        members:   Vec<Member>,
    },
}

/// The fields an abstract position selects on one of its object types.
#[derive(Debug, Clone)]
pub struct Member {
    /// The object type.
    pub type_name: String,
    /// The fields selected on a value of it.
    pub fields:    Vec<SelectionNode>,
}

/// A selection [`normalise`] cannot collect.
///
/// Validation refuses each of these first; meeting one here is a selection that reached
/// collection without it, and it is refused rather than answered with a guess.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum NormaliseError {
    /// A spread of a fragment the document does not define.
    #[error("fragment `{0}` is spread and not defined")]
    UnknownFragment(String),
    /// A fragment that spreads itself, directly or through others.
    #[error("fragment `{0}` spreads itself")]
    FragmentCycle(String),
    /// A type the schema does not have as an object, interface or union.
    #[error("`{0}` is no object, interface or union type")]
    UnknownType(String),
    /// A field the object type does not declare.
    #[error("`{object}` has no field `{field}`")]
    UnknownField {
        /// The object type.
        object: String,
        /// The field.
        field:  String,
    },
    /// A selection below a leaf field.
    #[error("`{object}.{field}` is a leaf and selects nothing")]
    SelectionOnLeaf {
        /// The object type.
        object: String,
        /// The field.
        field:  String,
    },
    /// A directive condition that is not a boolean.
    #[error("the `if` of `@{directive}` is not a boolean")]
    Condition {
        /// The directive.
        directive: String,
    },
    /// A stored argument that does not decode.
    #[error("a stored directive argument does not decode: {0}")]
    Argument(String),
}

impl From<NormaliseError> for crate::error::FraiseQLError {
    fn from(err: NormaliseError) -> Self {
        Self::Validation {
            message: err.to_string(),
            path:    None,
        }
    }
}
