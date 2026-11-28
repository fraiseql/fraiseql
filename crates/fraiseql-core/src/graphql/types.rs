//! GraphQL AST types for query representation.
//!
//! These types represent parsed GraphQL queries in a Rust-native format.
//! They are produced by the parser and consumed by fragment resolution
//! and directive evaluation.

use std::{collections::HashSet, sync::Arc};

use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// Parsed GraphQL query.
///
/// Contains all information extracted from a GraphQL query string,
/// including operation details, selections, variables, and fragments.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ParsedQuery {
    /// Operation type: "query", "mutation", or "subscription"
    pub operation_type: String,

    /// Optional operation name (e.g., "`GetUsers`")
    pub operation_name: Option<String>,

    /// First field in selection set (root field for single-root queries)
    pub root_field: String,

    /// Field selections in query
    pub selections: Vec<FieldSelection>,

    /// Variable definitions
    pub variables: Vec<VariableDefinition>,

    /// Fragment definitions, each name defined once
    pub fragments: Fragments,

    /// Original query string (preserved for debug/error messages).
    ///
    /// Stored behind `Arc<str>` so cloning a `ParsedQuery` (which the
    /// fragment-resolution and directive-evaluation paths do for nested
    /// `FieldSelection`s) is a single atomic ref-count bump rather than a
    /// fresh heap allocation. The serde wire form is identical to a plain
    /// JSON string — hand-written `Serialize`/`Deserialize` impls keep
    /// the workspace `serde` declaration off the `rc` feature.
    #[serde(
        serialize_with = "serialize_arc_str",
        deserialize_with = "deserialize_arc_str"
    )]
    pub source: Arc<str>,
}

impl ParsedQuery {
    /// Get query signature for caching (ignores variables).
    #[must_use]
    pub fn signature(&self) -> String {
        format!("{}::{}", self.operation_type, self.root_field)
    }

    /// Check if query is cacheable (no variables).
    #[must_use]
    pub const fn is_cacheable(&self) -> bool {
        self.variables.is_empty()
    }
}

impl Default for ParsedQuery {
    fn default() -> Self {
        Self {
            operation_type: "query".to_string(),
            operation_name: None,
            root_field:     String::new(),
            selections:     Vec::new(),
            variables:      Vec::new(),
            fragments:      Fragments::default(),
            source:         Arc::from(""),
        }
    }
}

// Reason: hand-written serde impls keep `source` as a plain JSON string on the
//         wire (no `serde = ["rc"]` feature dependency) while still letting the
//         in-memory representation be `Arc<str>` for cheap clones.
fn serialize_arc_str<S>(value: &Arc<str>, serializer: S) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    serializer.serialize_str(value)
}

fn deserialize_arc_str<'de, D>(deserializer: D) -> Result<Arc<str>, D::Error>
where
    D: Deserializer<'de>,
{
    let s = String::deserialize(deserializer)?;
    Ok(Arc::from(s.into_boxed_str()))
}

/// Field selection in GraphQL query.
///
/// Represents a single field selection with optional alias, arguments,
/// nested selections, and directives.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FieldSelection {
    /// GraphQL field name (e.g., "users")
    pub name: String,

    /// Alias if provided (e.g., `device: equipment`)
    pub alias: Option<String>,

    /// Arguments like `where: {...}, limit: 10`, each name once.
    pub arguments: Arguments,

    /// Recursive nested field selections
    pub nested_fields: Vec<FieldSelection>,

    /// Directives: @include, @skip, etc. with arguments
    pub directives: Vec<Directive>,
}

impl FieldSelection {
    /// Get the response key for this field (alias if present, otherwise name).
    #[must_use]
    pub fn response_key(&self) -> &str {
        self.alias.as_deref().unwrap_or(&self.name)
    }

    /// Prepend an enclosing selection's directives to this field's own.
    ///
    /// Flattening a fragment spread or an inline fragment into its parent
    /// selection set destroys the only place its `@skip`/`@include` was
    /// recorded; carrying the conditions onto each contributed field preserves
    /// them (#826, #827). They are *prepended* so the enclosing condition is
    /// evaluated first, and they compose with — never replace — the field's own:
    /// `...F @include(if: true)` cannot resurrect a field that `@skip(if: true)`
    /// inside `F` withheld.
    pub fn inherit_directives(&mut self, enclosing: &[Directive]) {
        if enclosing.is_empty() {
            return;
        }
        let mut directives = enclosing.to_vec();
        directives.append(&mut self.directives);
        self.directives = directives;
    }
}

impl PartialEq for FieldSelection {
    fn eq(&self, other: &Self) -> bool {
        self.name == other.name && self.alias == other.alias && self.arguments == other.arguments
    }
}

/// GraphQL directive (e.g., `@skip(if: true)`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Directive {
    /// Directive name (e.g., "skip", "include")
    pub name: String,

    /// Directive arguments, each name once.
    pub arguments: Arguments,
}

/// GraphQL argument (e.g., `where: {...}`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GraphQLArgument {
    /// Argument name
    pub name: String,

    /// Value type: "object", "variable", "string", "int", "boolean", etc.
    pub value_type: String,

    /// Serialized value as JSON string
    pub value_json: String,
}

impl PartialEq for GraphQLArgument {
    fn eq(&self, other: &Self) -> bool {
        self.name == other.name && self.value_json == other.value_json
    }
}

/// The arguments written on one field or one directive, each name once (GraphQL § 5.4.2).
///
/// Every reader of a field's or a directive's arguments looks one up by name, so two
/// occurrences of a name would leave each reader to choose one. The only ways to build a
/// value refuse a repeated name: `TryFrom<Vec<GraphQLArgument>>`, and deserializing, which
/// goes through it. A reader asks for an argument by name ([`Arguments::get`]) or walks the
/// unique entries in the order they were written ([`Arguments::iter`]).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "Vec<GraphQLArgument>", into = "Vec<GraphQLArgument>")]
pub struct Arguments(Vec<GraphQLArgument>);

/// An argument name given a second time to one field or one directive.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error(
    "the argument `{name}` is given twice; the arguments of a field or a directive have unique \
     names (GraphQL § 5.4.2)"
)]
pub struct DuplicateArgument {
    /// The repeated name.
    pub name:  String,
    /// Where the second occurrence is in the list it was built from.
    pub index: usize,
}

impl Arguments {
    /// No arguments, for a reader that has no field to read them from.
    #[must_use]
    pub fn none() -> &'static Self {
        static NONE: Arguments = Arguments(Vec::new());
        &NONE
    }

    /// The argument named `name`.
    #[must_use]
    pub fn get(&self, name: &str) -> Option<&GraphQLArgument> {
        self.0.iter().find(|argument| argument.name == name)
    }

    /// The arguments in the order they were written.
    pub fn iter(&self) -> std::slice::Iter<'_, GraphQLArgument> {
        self.0.iter()
    }

    /// How many arguments there are.
    #[must_use]
    pub const fn len(&self) -> usize {
        self.0.len()
    }

    /// Whether there are none.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Put `argument` in place of the argument of its name, where it was written. Returns
    /// whether there was one.
    pub(crate) fn replace(&mut self, argument: GraphQLArgument) -> bool {
        match self.0.iter_mut().find(|held| held.name == argument.name) {
            Some(held) => {
                *held = argument;
                true
            },
            None => false,
        }
    }

    /// Remove the argument named `name`, and return it.
    pub(crate) fn remove(&mut self, name: &str) -> Option<GraphQLArgument> {
        let at = self.0.iter().position(|held| held.name == name)?;
        Some(self.0.remove(at))
    }
}

impl<'a> IntoIterator for &'a Arguments {
    type IntoIter = std::slice::Iter<'a, GraphQLArgument>;
    type Item = &'a GraphQLArgument;

    fn into_iter(self) -> Self::IntoIter {
        self.0.iter()
    }
}

impl TryFrom<Vec<GraphQLArgument>> for Arguments {
    type Error = DuplicateArgument;

    fn try_from(arguments: Vec<GraphQLArgument>) -> Result<Self, Self::Error> {
        let mut names = HashSet::with_capacity(arguments.len());
        for (index, argument) in arguments.iter().enumerate() {
            if !names.insert(argument.name.as_str()) {
                return Err(DuplicateArgument {
                    name: argument.name.clone(),
                    index,
                });
            }
        }
        Ok(Self(arguments))
    }
}

impl From<Arguments> for Vec<GraphQLArgument> {
    fn from(arguments: Arguments) -> Self {
        arguments.0
    }
}

/// GraphQL type representation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GraphQLType {
    /// Type name (e.g., "String", "User")
    pub name:          String,
    /// Whether the type is nullable
    pub nullable:      bool,
    /// Whether it's a list type
    pub list:          bool,
    /// Whether list items are nullable
    pub list_nullable: bool,
}

/// Variable definition.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VariableDefinition {
    /// Variable name without $ prefix
    pub name: String,

    /// Structured type information
    pub var_type: GraphQLType,

    /// Default value as JSON string
    pub default_value: Option<String>,
}

/// Fragment definition.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FragmentDefinition {
    /// Fragment name
    pub name: String,

    /// Type this fragment applies to (e.g., "User")
    pub type_condition: String,

    /// Fields selected in fragment
    pub selections: Vec<FieldSelection>,

    /// Names of other fragments this one spreads
    pub fragment_spreads: Vec<String>,
}

/// A document's fragment definitions, in document order, each name defined once
/// (§ 5.5.1.1 Fragment Name Uniqueness).
///
/// Every reader of a document's fragments looks a spread up by name, so two definitions
/// under one name would let two readers pick different ones: the analyser could score one
/// selection while the executor runs another. The only ways to build a value refuse a
/// repeated name: [`Fragments::try_push`], `TryFrom<Vec<FragmentDefinition>>`, and
/// deserializing, which goes through `TryFrom`. The names are indexed beside the
/// definitions, so a document of many fragments costs one lookup per fragment.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(try_from = "Vec<FragmentDefinition>", into = "Vec<FragmentDefinition>")]
pub struct Fragments {
    definitions: Vec<FragmentDefinition>,
    names:       HashSet<String>,
}

/// A fragment name defined a second time in one document.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("There can be only one fragment named \"{name}\"")]
pub struct DuplicateFragment {
    /// The repeated name.
    pub name: String,
}

impl Fragments {
    /// Append `fragment`.
    ///
    /// # Errors
    ///
    /// Returns [`DuplicateFragment`] when a fragment of the same name is already held.
    pub fn try_push(&mut self, fragment: FragmentDefinition) -> Result<(), DuplicateFragment> {
        if !self.names.insert(fragment.name.clone()) {
            return Err(DuplicateFragment {
                name: fragment.name,
            });
        }
        self.definitions.push(fragment);
        Ok(())
    }
}

impl std::ops::Deref for Fragments {
    type Target = [FragmentDefinition];

    fn deref(&self) -> &Self::Target {
        &self.definitions
    }
}

impl<'a> IntoIterator for &'a Fragments {
    type IntoIter = std::slice::Iter<'a, FragmentDefinition>;
    type Item = &'a FragmentDefinition;

    fn into_iter(self) -> Self::IntoIter {
        self.definitions.iter()
    }
}

impl TryFrom<Vec<FragmentDefinition>> for Fragments {
    type Error = DuplicateFragment;

    fn try_from(definitions: Vec<FragmentDefinition>) -> Result<Self, Self::Error> {
        let mut fragments = Self::default();
        for definition in definitions {
            fragments.try_push(definition)?;
        }
        Ok(fragments)
    }
}

impl From<Fragments> for Vec<FragmentDefinition> {
    fn from(fragments: Fragments) -> Self {
        fragments.definitions
    }
}
