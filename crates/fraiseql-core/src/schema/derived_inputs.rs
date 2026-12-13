//! The filter and sort input types FraiseQL derives from a compiled schema.
//!
//! `where` and `orderBy` are auto-wired arguments: a query enables them through
//! [`AutoParams`](super::AutoParams) and the runtime reads their raw value off
//! the argument map, so they are deliberately absent from
//! [`QueryDefinition::arguments`](super::QueryDefinition::arguments). Until
//! v2.15.0 they were also *typed* as the `JSON` scalar, which made the
//! conventional names every client writes — `OrderWhereInput`,
//! `OrderOrderByInput` — resolve against nothing, and § 5.8.2 refused documents
//! that were correct in every other respect.
//!
//! This module makes those names real. It is the **only** place they are
//! spelled, so the name a query publishes and the type a schema defines cannot
//! drift: [`CompiledSchema::build_indexes`](super::CompiledSchema::build_indexes)
//! materialises what [`derive()`] returns, and
//! [`QueryDefinition::graphql_arguments`](super::QueryDefinition::graphql_arguments)
//! types an argument **iff** the schema carries the type it would name.
//!
//! # What is not derived, and why
//!
//! Deriving a filter is advertising an operator. #869 deleted a 48-type
//! `<RichType>WhereInput` surface that advertised 35 operator names the WHERE
//! parser could not serve, two of which silently bound to unrelated operators.
//! Every rule below is the same rule: **do not advertise what the engine cannot
//! run, and do not advertise a name no type backs.**
//!
//! * The **fulltext, network and ltree** operator families are not bucketed onto any leaf.
//!   `matches` needs a `tsvector`, `is_private` an `inet`, `ancestor_of` an `ltree`; a declared
//!   field type cannot say whether the column behind it is one. They stay executable — nothing
//!   coerces argument values — but they are not promised.
//! * A **list of relations** gets a list filter, not a nested entity filter. The engine lowers
//!   `{lines: {sku: {eq: …}}}` to `data->'lines'->>'sku'`, which cannot index into an array and so
//!   matches nothing, silently.
//! * An `Object(T)` that **no type declares** is an opaque leaf, not a relation. Authoring layers
//!   emit these — one real schema carries `datetime`, `date`, `dict`, `IPAddress`, `Hostname`,
//!   `LTree`, `MACAddress` and `CIDR` — and the runtime already treats them as text.
//! * A name the **author declared** is never derived over.
//!
//! # Operands are enforced; operators are advertised
//!
//! An operand's value is held to the type its operator publishes: a read's resolved
//! arguments are walked through these inputs before any SQL runs
//! ([`validate_resolved_arguments`](crate::runtime::validate_resolved_arguments)), so
//! `{n: {eq: "abc"}}` on an `Int` is refused naming `where.n.eq` and `Int`, never the value.
//! The operator set is not enforced: a key a leaf does not publish is passed to the engine,
//! which restricts no operator by field type.

use std::{
    collections::{BTreeMap, HashMap},
    sync::Arc,
};

use fraiseql_db::where_clause::{RelationFieldMaps, WhereFieldInfo};

use super::{
    CompiledSchema, EnumDefinition, EnumValueDefinition, FieldType, InputFieldDefinition,
    InputObjectDefinition,
};

/// The enum a derived `orderBy` item's `direction` is typed with.
pub const SORT_DIRECTION_ENUM: &str = "SortDirection";

/// The [`SORT_DIRECTION_ENUM`] enum, as every sort surface publishes it: one definition, so a
/// schema whose list queries and fact tables both sort publishes it once.
///
/// `ASC` and `DESC` put a key's NULLs where PostgreSQL does, last ascending and first
/// descending; the other four name the placement.
#[must_use]
pub fn sort_direction_enum() -> EnumDefinition {
    let value = |name: &str, description: &str| {
        EnumValueDefinition::new(name).with_description(description)
    };
    EnumDefinition::new(SORT_DIRECTION_ENUM)
        .with_value(value("ASC", "Ascending, nulls last."))
        .with_value(value("DESC", "Descending, nulls first."))
        .with_value(value("ASC_NULLS_FIRST", "Ascending, nulls first."))
        .with_value(value("ASC_NULLS_LAST", "Ascending, nulls last."))
        .with_value(value("DESC_NULLS_FIRST", "Descending, nulls first."))
        .with_value(value("DESC_NULLS_LAST", "Descending, nulls last."))
        .with_description("Sort direction, and where the key puts its nulls.")
}

/// Comparison operators, advertised on every leaf.
pub const COMPARISON_OPERATORS: &[&str] = &["eq", "neq", "gt", "gte", "lt", "lte", "in", "nin"];

/// NULL checks, advertised on every leaf.
pub const NULL_OPERATORS: &[&str] = &["isnull", "is_not_null"];

/// LIKE/ILIKE/regex operators, advertised on text-backed leaves.
pub const STRING_OPERATORS: &[&str] = &[
    "contains",
    "icontains",
    "startswith",
    "istartswith",
    "endswith",
    "iendswith",
    "like",
    "ilike",
    "nlike",
    "nilike",
    "regex",
    "iregex",
    "nregex",
    "niregex",
];

/// Accent- and case-insensitive operators, advertised on text-backed leaves of a schema that
/// declares `[accent_insensitive]`, and only there: they fold through the function it names.
pub const ACCENT_INSENSITIVE_OPERATORS: &[&str] = &[
    "aicontains",
    "aistartswith",
    "aiendswith",
    "aieq",
    "ailike",
    "nailike",
    "airegex",
    "nairegex",
];

/// JSONB array containment and length operators, advertised on lists and `JSON`.
pub const ARRAY_OPERATORS: &[&str] = &[
    "array_contains",
    "array_contained_by",
    "array_overlaps",
    "len_eq",
    "len_neq",
    "len_gt",
    "len_gte",
    "len_lt",
    "len_lte",
];

/// JSONB containment, advertised on `JSON`.
pub const CONTAINMENT_OPERATORS: &[&str] = &["strictly_contains"];

/// pgvector distance operators, advertised on the vector leaves.
pub const VECTOR_OPERATORS: &[&str] = &[
    "cosine_distance",
    "l2_distance",
    "l1_distance",
    "hamming_distance",
    "inner_product",
    "jaccard_distance",
];

/// The combinators [`WhereClause::from_graphql_json`] implements — and the only
/// ones it implements.
///
/// v1 emitted `AND`/`OR`/`NOT`. Publishing that spelling against this engine
/// would advertise three fields no request can execute.
///
/// [`WhereClause::from_graphql_json`]: fraiseql_db::where_clause::WhereClause::from_graphql_json
pub const COMBINATORS: [&str; 3] = ["_and", "_or", "_not"];

/// The input objects and enums a schema's auto-wired filter/sort surface needs.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct DerivedInputs {
    /// Entity filters, scalar filters and `orderBy` items, in a deterministic order.
    pub input_types: Vec<InputObjectDefinition>,

    /// [`SORT_DIRECTION_ENUM`], when a sort surface was derived and the schema
    /// does not already declare it.
    pub enums: Vec<EnumDefinition>,
}

/// The type name a `where` argument on `entity` publishes.
#[must_use]
pub fn where_input_type_name(entity: &str) -> String {
    format!("{entity}WhereInput")
}

/// The item type name an `orderBy` argument on `entity` publishes.
#[must_use]
pub fn order_by_input_type_name(entity: &str) -> String {
    format!("{entity}OrderByInput")
}

/// Everything the schema's `where`/`orderBy` surface needs and does not already
/// declare.
///
/// Deterministic: entity filters follow the breadth-first walk from the queries
/// in declaration order, `orderBy` items follow query order, and scalar filters
/// are sorted by name.
#[must_use]
pub fn derive(schema: &CompiledSchema) -> DerivedInputs {
    let mut leaves: BTreeMap<String, LeafFilter> = BTreeMap::new();
    let mut entities: Vec<InputObjectDefinition> = Vec::new();
    let mut walked: Vec<String> = Vec::new();

    // Breadth-first from every entity a `where`-enabled query returns, following
    // single-object relations. The walk continues through an entity whose filter
    // the author declared — their type is kept, but the entities it can reach
    // still need theirs.
    let mut queue: Vec<String> = filterable_entities(schema);
    while let Some(entity) = pop_front(&mut queue) {
        if walked.contains(&entity) {
            continue;
        }
        let Some(type_def) = adjudicable_type(schema, &entity) else {
            continue;
        };
        walked.push(entity.clone());

        let mut fields = Vec::new();
        for field in &type_def.fields {
            match classify(schema, &field.field_type) {
                Slot::Relation(target) => {
                    queue.push(target.clone());
                    fields.push(
                        InputFieldDefinition::new(
                            field.name.as_str(),
                            where_input_type_name(&target),
                        )
                        .with_description(format!("Filter by the related `{target}`.")),
                    );
                },
                Slot::Leaf(leaf) => {
                    let type_name = leaf.type_name();
                    fields.push(
                        InputFieldDefinition::new(field.name.as_str(), type_name.clone())
                            .with_description(format!("Filter on `{}`.", field.name)),
                    );
                    leaves.entry(type_name).or_insert(leaf);
                },
                // Omission is the safe direction: an interface- or union-typed
                // field has no filter shape this can justify, and inventing one
                // would advertise a predicate the engine cannot honour.
                Slot::Unfilterable => {},
            }
        }

        let name = where_input_type_name(&entity);
        if schema.find_input_type(&name).is_some() {
            continue;
        }
        fields.extend(combinator_fields(&name));
        entities.push(InputObjectDefinition::new(name).with_fields(fields).with_description(
            format!(
                "Filter predicate over `{entity}`. Top-level keys are combined with AND; \
                     `_and`/`_or`/`_not` nest explicitly."
            ),
        ));
    }

    let mut input_types = entities;
    let (order_by_items, order_by_fields) = order_by_inputs(schema);
    input_types.extend(order_by_items);
    // A leaf filter is collected while walking an entity, including an entity
    // whose own filter is already present — so the "already declared" check has
    // to happen here rather than at collection time, or a second `build_indexes`
    // would append every leaf again.
    input_types.extend(
        leaves
            .into_values()
            .filter(|leaf| schema.find_input_type(&leaf.type_name()).is_none())
            .map(LeafFilter::into_input_object),
    );

    let mut enums = order_by_fields;
    if input_types.iter().any(|i| i.name.ends_with("OrderByInput"))
        && schema.find_enum(SORT_DIRECTION_ENUM).is_none()
    {
        enums.push(sort_direction_enum());
    }

    DerivedInputs { input_types, enums }
}

/// The enum an `orderBy` item's `field` is typed with, for an owner (an entity, or a query
/// whose keys differ from its siblings').
#[must_use]
pub fn order_by_field_enum_name(owner: &str) -> String {
    format!("{owner}OrderByField")
}

/// The keys an `orderBy` accepts on a query over `return_type` with `native_columns` (#1159).
///
/// The type's fields that order meaningfully, in declaration order, then the native columns a
/// client can name, in name order. **One set, two readers:** the engine accepts exactly these
/// (`enrich_order_by_clauses`) and the derived `…OrderByField` enum lists exactly these, so the
/// schema cannot advertise a key the engine refuses, nor the engine accept one the schema
/// hides.
///
/// A native column keyed by a field's name (`createdAt`) is sorted on as that field. One the
/// type has no field for is listed only when its key is its own storage key (`snake_case`),
/// the column's name; a key in any other spelling names no field and no column.
///
/// `None` when the schema cannot adjudicate the type (#939): absent, or carrying no fields.
#[must_use]
pub fn sortable_keys<S: std::hash::BuildHasher>(
    schema: &CompiledSchema,
    return_type: &str,
    native_columns: &HashMap<String, crate::schema::NativeColumn, S>,
) -> Option<Vec<String>> {
    let type_def = adjudicable_type(schema, return_type)?;
    let mut keys: Vec<String> = type_def
        .fields
        .iter()
        // A period flag has no stored key to sort on: it is computed when the row is read.
        .filter(|f| f.period.is_none() && orders_meaningfully(schema, &f.field_type))
        .map(|f| f.name.to_string())
        .collect();
    let mut native: Vec<&String> = native_columns
        .keys()
        .filter(|key| fraiseql_db::utils::to_snake_case(key) == **key)
        .collect();
    native.sort();
    for key in native {
        if !keys.contains(key) {
            keys.push(key.clone());
        }
    }
    Some(keys)
}

/// Whether ordering by a value of this type means anything. A relation, a list, a JSON
/// document or a vector compares as its serialized text, which is no order a client asked for
/// (a vector is ranked by `nearest`, not sorted). An `Object` no type declares cannot come
/// from the compiler or a loaded artifact (#1530 refuses both); a hand-built schema's is read
/// as text, as [`classify`] reads it.
pub(super) fn orders_meaningfully(schema: &CompiledSchema, field_type: &FieldType) -> bool {
    match field_type {
        FieldType::Object(name) => adjudicable_type(schema, name).is_none(),
        FieldType::String
        | FieldType::Int
        | FieldType::BigInt
        | FieldType::Float
        | FieldType::Boolean
        | FieldType::Id
        | FieldType::DateTime
        | FieldType::LocalDateTime
        | FieldType::Date
        | FieldType::Time
        | FieldType::Uuid
        | FieldType::Decimal
        | FieldType::Scalar(_)
        | FieldType::Enum(_) => true,
        FieldType::Json
        | FieldType::Vector
        | FieldType::BitVector
        | FieldType::HalfVector
        | FieldType::SparseVector
        | FieldType::List { .. }
        | FieldType::Input(_)
        | FieldType::Interface(_)
        | FieldType::Union(_) => false,
    }
}

/// The names `orderBy` publishes on `query`: its item input type and its field enum.
///
/// Entity-wide (`{Entity}OrderByInput`, `{Entity}OrderByField`) when every sortable query
/// returning the entity accepts the same keys; the query's own (`{Query}OrderByInput`,
/// `{Query}OrderByField`, the name in `PascalCase`) when they differ, so no query is advertised
/// a sibling's key. `None` when the query does not sort, its type cannot be adjudicated, or it
/// accepts no key (it then publishes no `orderBy` at all).
#[must_use]
pub fn order_by_type_names(
    schema: &CompiledSchema,
    query: &super::QueryDefinition,
) -> Option<(String, String)> {
    if !query.auto_params.has_order_by {
        return None;
    }
    let keys = sortable_keys(schema, &query.return_type, &query.native_columns)?;
    if keys.is_empty() {
        return None;
    }
    let owner = if entity_sort_keys_agree(schema, &query.return_type) {
        query.return_type.clone()
    } else {
        pascal_case(&query.name)
    };
    Some((order_by_input_type_name(&owner), order_by_field_enum_name(&owner)))
}

/// Whether every sortable query returning `entity` accepts the same keys.
fn entity_sort_keys_agree(schema: &CompiledSchema, entity: &str) -> bool {
    let mut sets = schema
        .queries
        .iter()
        .filter(|q| q.return_type == entity && q.auto_params.has_order_by)
        .filter_map(|q| sortable_keys(schema, entity, &q.native_columns))
        .filter(|keys| !keys.is_empty());
    let Some(first) = sets.next() else {
        return true;
    };
    sets.all(|keys| keys == first)
}

/// `itemsByRank` → `ItemsByRank`.
pub(crate) fn pascal_case(name: &str) -> String {
    let camel = crate::utils::casing::to_camel_case(name);
    let mut chars = camel.chars();
    chars
        .next()
        .map_or_else(String::new, |first| first.to_uppercase().chain(chars).collect())
}

/// The `orderBy` item types and their field enums, for every sortable query (relay
/// connections included): see [`order_by_type_names`].
///
/// Follows queries rather than the relation closure: `orderBy` applies at the query's own
/// level and never nests. A name the author declared is not derived over.
fn order_by_inputs(schema: &CompiledSchema) -> (Vec<InputObjectDefinition>, Vec<EnumDefinition>) {
    let mut items: Vec<InputObjectDefinition> = Vec::new();
    let mut fields: Vec<EnumDefinition> = Vec::new();
    for query in &schema.queries {
        let Some((item, field)) = order_by_type_names(schema, query) else {
            continue;
        };
        if schema.find_input_type(&item).is_some() || items.iter().any(|i| i.name == item) {
            continue;
        }
        let keys =
            sortable_keys(schema, &query.return_type, &query.native_columns).unwrap_or_default();
        if schema.find_enum(&field).is_none() {
            fields.push(
                keys.iter()
                    .fold(EnumDefinition::new(field.as_str()), |e, key| {
                        e.with_value(EnumValueDefinition::new(key.as_str()))
                    })
                    .with_description(format!("A key `{}` can be sorted by.", query.return_type)),
            );
        }
        items.push(
            InputObjectDefinition::new(item)
                .with_fields(vec![
                    InputFieldDefinition::new("field", field)
                        .with_nullable(false)
                        .with_description("Field to sort by."),
                    InputFieldDefinition::new("direction", SORT_DIRECTION_ENUM)
                        // JSON text, as every stored default is: published as `ASC`.
                        .with_default_value(r#""ASC""#)
                        .with_description("Sort direction; ascending when omitted."),
                ])
                .with_description(format!("One sort key over `{}`.", query.return_type)),
        );
    }
    (items, fields)
}

/// Entities a `where`-enabled query returns, list or relay connection (#1535): both
/// publish the filter through `QueryDefinition::where_argument`.
fn filterable_entities(schema: &CompiledSchema) -> Vec<String> {
    schema
        .queries
        .iter()
        .filter(|q| q.auto_params.has_where)
        .map(|q| q.return_type.clone())
        .collect()
}

/// The type definition backing `name`, when the schema can adjudicate its
/// fields.
///
/// A type that is absent, or present with no fields, means the compiler emitted
/// no field information — not that the entity has no fields. Deriving a filter
/// from that absence would publish an input object that positively forbids every
/// key the engine still accepts (#939).
fn adjudicable_type<'a>(
    schema: &'a CompiledSchema,
    name: &str,
) -> Option<&'a super::TypeDefinition> {
    schema.find_type(name).filter(|t| !t.fields.is_empty())
}

fn combinator_fields(self_name: &str) -> Vec<InputFieldDefinition> {
    vec![
        InputFieldDefinition::new("_and", format!("[{self_name}!]"))
            .with_description("Every predicate in the list must match."),
        InputFieldDefinition::new("_or", format!("[{self_name}!]"))
            .with_description("At least one predicate in the list must match."),
        // Typed, not `JSON`: v1 left `NOT` untyped while typing `AND`/`OR`, and
        // an untyped hole in a typed surface is where the next silent wrong
        // answer lives.
        InputFieldDefinition::new("_not", self_name)
            .with_description("The predicate must not match."),
    ]
}

/// Pop from the front, keeping the walk breadth-first and its output stable.
fn pop_front(queue: &mut Vec<String>) -> Option<String> {
    if queue.is_empty() {
        return None;
    }
    Some(queue.remove(0))
}

/// What a field of a given type contributes to its entity's filter.
enum Slot {
    /// A nested entity predicate: `{T}WhereInput`.
    Relation(String),
    /// An operator bag over a leaf type.
    Leaf(LeafFilter),
    /// No filter shape this can justify; the field is left out of the surface.
    Unfilterable,
}

/// Which operator families a leaf advertises beyond comparison and NULL.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct Ops {
    /// LIKE/ILIKE/regex — text-backed leaves.
    string:      bool,
    /// The accent-insensitive family — text-backed leaves, where the schema declares it.
    accent:      bool,
    /// JSONB array containment and length.
    array:       bool,
    /// JSONB containment.
    containment: bool,
    /// pgvector distances.
    vector:      bool,
}

impl Ops {
    const fn none() -> Self {
        Self {
            string:      false,
            accent:      false,
            array:       false,
            containment: false,
            vector:      false,
        }
    }

    const fn string() -> Self {
        Self {
            string: true,
            ..Self::none()
        }
    }

    const fn array() -> Self {
        Self {
            array: true,
            ..Self::none()
        }
    }

    const fn json() -> Self {
        Self {
            array: true,
            containment: true,
            ..Self::none()
        }
    }

    const fn vector() -> Self {
        Self {
            vector: true,
            ..Self::none()
        }
    }

    /// Every operator name this leaf advertises, in a fixed family order.
    fn operator_names(self) -> Vec<&'static str> {
        let mut names: Vec<&'static str> = COMPARISON_OPERATORS.to_vec();
        names.extend(NULL_OPERATORS);
        if self.string {
            names.extend(STRING_OPERATORS);
        }
        if self.accent {
            names.extend(ACCENT_INSENSITIVE_OPERATORS);
        }
        if self.array {
            names.extend(ARRAY_OPERATORS);
        }
        if self.containment {
            names.extend(CONTAINMENT_OPERATORS);
        }
        if self.vector {
            names.extend(VECTOR_OPERATORS);
        }
        names
    }
}

/// An operator bag over one leaf type.
#[derive(Debug, Clone, PartialEq, Eq)]
struct LeafFilter {
    /// Names the generated type: `{key}Filter`.
    key:     String,
    /// GraphQL type of a single operand — what `eq` takes.
    operand: String,
    ops:     Ops,
}

impl LeafFilter {
    fn type_name(&self) -> String {
        format!("{}Filter", self.key)
    }

    fn into_input_object(self) -> InputObjectDefinition {
        let fields = self
            .ops
            .operator_names()
            .into_iter()
            .map(|op| {
                InputFieldDefinition::new(op, operand_type(op, &self.operand))
                    .with_description(operator_description(op))
            })
            .collect();
        InputObjectDefinition::new(self.type_name())
            .with_fields(fields)
            .with_description(format!(
                "Filter operators over `{}`. Every key is ANDed.",
                self.operand
            ))
    }
}

/// The GraphQL type an operator's operand takes.
///
/// Follows the operator, not the field: `in` takes a list of the field's type,
/// a NULL check takes a `Boolean`, a LIKE pattern is always a `String`, a length
/// comparison an `Int`, JSONB containment a `JSON` document, and a vector distance the
/// `{vector, threshold}` object its comparison is written as, whatever the vector's own
/// text form.
fn operand_type(op: &str, operand: &str) -> String {
    if matches!(op, "in" | "nin") {
        return format!("[{operand}!]");
    }
    if NULL_OPERATORS.contains(&op) {
        return "Boolean".to_string();
    }
    if STRING_OPERATORS.contains(&op) || ACCENT_INSENSITIVE_OPERATORS.contains(&op) {
        return "String".to_string();
    }
    if op.starts_with("len_") {
        return "Int".to_string();
    }
    if ARRAY_OPERATORS.contains(&op)
        || CONTAINMENT_OPERATORS.contains(&op)
        || VECTOR_OPERATORS.contains(&op)
    {
        return "JSON".to_string();
    }
    operand.to_string()
}

/// One line of prose per operator, taken from the SQL it lowers to.
fn operator_description(op: &str) -> String {
    let Some(spec) = fraiseql_db::where_clause::operator_spec(op) else {
        return format!("`{op}`");
    };
    if ACCENT_INSENSITIVE_OPERATORS.contains(&op) {
        return format!(
            "`{op}` — accent- and case-insensitive: SQL `{}` with both sides unaccented.",
            spec.sql_op
        );
    }
    format!("`{op}` — SQL `{}`.", spec.sql_op)
}

/// The entity a nested `where` predicate on a field of this type filters, if the
/// published surface gives that field a nested filter at all.
///
/// This is the runtime's half of the same question [`derive()`] answers when it
/// gives a field `{Target}WhereInput` instead of an operator bag, and it is
/// deliberately the *same* function: `WhereClause::from_graphql_json` decides
/// whether `{field: {sub: …}}` is a legitimate nested predicate, and if it
/// decided differently from the published type the schema would advertise a
/// filter the engine refuses, or accept one the schema says is not there.
///
/// `None` for a scalar, an enum, an opaque leaf, and for a **list** — the engine
/// lowers a nested predicate on a list to a JSON path that cannot index into an
/// array, so it matches nothing, silently.
#[must_use]
pub fn nested_filter_entity(schema: &CompiledSchema, field_type: &FieldType) -> Option<String> {
    match classify(schema, field_type) {
        Slot::Relation(name) => Some(name),
        Slot::Leaf(_) | Slot::Unfilterable => None,
    }
}

/// The `where` keys of every type a nested predicate can descend into, keyed by
/// declared type name.
///
/// Built once per compiled schema and carried on it, because a nested level is
/// adjudicated against the *target* type's keys and rebuilding the closure per
/// request would put a map-per-type allocation in front of every filter.
#[must_use]
pub fn relation_field_maps(schema: &CompiledSchema) -> RelationFieldMaps {
    Arc::new(
        schema
            .types
            .iter()
            .filter(|t| !t.fields.is_empty())
            .map(|t| (t.name.to_string(), Arc::new(where_keys_of(schema, t))))
            .collect(),
    )
}

/// The `where` keys one type declares, in the shape the parser adjudicates
/// against.
pub(crate) fn where_keys_of(
    schema: &CompiledSchema,
    type_def: &super::TypeDefinition,
) -> HashMap<String, WhereFieldInfo> {
    type_def
        .fields
        .iter()
        .filter_map(|f| {
            // A period flag is compared as computed over the object it sits in. One whose
            // read cannot be built is no key at all, so a filter on it is refused rather
            // than read from a stored key it does not have.
            let period = match &f.period {
                Some(flag) => Some(crate::runtime::period::period_read(flag).ok()?),
                None => None,
            };
            let relation_type = nested_filter_entity(schema, &f.field_type);
            Some((
                crate::utils::to_snake_case(f.name.as_str()),
                WhereFieldInfo {
                    declared_name: f.name.to_string(),
                    is_relation: relation_type.is_some(),
                    relation_type,
                    // #1157: the cast travels with the key, so a nested path can
                    // be typed at the level the parser reaches it.
                    cast: Some(crate::runtime::field_type_to_where_type(&f.field_type)),
                    // #1396: the hierarchy travels with the key too, so the parser can
                    // attach it to `descendantOfId` / `ancestorOfId` on this field. A link
                    // to an undeclared hierarchy is refused when the schema loads.
                    hierarchy: f.hierarchy.as_deref().and_then(|name| {
                        schema.hierarchies_config.as_ref()?.get(name).map(|h| {
                            fraiseql_db::where_generator::HierarchyContext {
                                table:       h.table.clone(),
                                path_column: h.path_column.clone(),
                                fk_column:   None,
                            }
                        })
                    }),
                    // #1513: a comparison on a localized field reads its label.
                    localized: f.localized,
                    period,
                },
            ))
        })
        .collect()
}

/// The filter slot a field of `field_type` occupies.
fn classify(schema: &CompiledSchema, field_type: &FieldType) -> Slot {
    let accent = schema.accent_insensitive.is_some();
    let leaf = |key: &str, operand: &str, ops: Ops| {
        Slot::Leaf(LeafFilter {
            key:     key.to_string(),
            operand: operand.to_string(),
            ops:     Ops {
                accent: ops.string && accent,
                ..ops
            },
        })
    };

    match field_type {
        FieldType::Int => leaf("Int", "Int", Ops::none()),
        FieldType::BigInt => leaf("BigInt", "BigInt", Ops::none()),
        FieldType::Float => leaf("Float", "Float", Ops::none()),
        FieldType::Decimal => leaf("Decimal", "Decimal", Ops::none()),
        FieldType::Boolean => leaf("Boolean", "Boolean", Ops::none()),
        FieldType::String => leaf("String", "String", Ops::string()),
        FieldType::Id => leaf("ID", "ID", Ops::none()),
        FieldType::Uuid => leaf("UUID", "UUID", Ops::none()),
        FieldType::DateTime => leaf("DateTime", "DateTime", Ops::none()),
        FieldType::LocalDateTime => leaf("LocalDateTime", "LocalDateTime", Ops::none()),
        FieldType::Date => leaf("Date", "Date", Ops::none()),
        FieldType::Time => leaf("Time", "Time", Ops::none()),
        FieldType::Json => leaf("JSON", "JSON", Ops::json()),
        // A dense vector introspects as `JSON`; a bit or sparse vector as the
        // `String` that is its own text form (#959).
        FieldType::Vector => leaf("Vector", "JSON", Ops::vector()),
        FieldType::HalfVector => leaf("HalfVector", "JSON", Ops::vector()),
        FieldType::BitVector => leaf("BitVector", "String", Ops::vector()),
        FieldType::SparseVector => leaf("SparseVector", "String", Ops::vector()),
        // A rich scalar is stored as TEXT, so the text operators are the ones
        // that actually run against it.
        FieldType::Scalar(name) => leaf(name, name, Ops::string()),
        FieldType::Enum(name) => leaf(name, name, Ops::none()),
        FieldType::Object(name) => match adjudicable_type(schema, name) {
            Some(_) => Slot::Relation(name.clone()),
            // No type declares it, so it is not an entity. The runtime already
            // compares it as text.
            None => leaf(name, name, Ops::string()),
        },
        FieldType::List { item: inner, .. } => match classify(schema, inner) {
            Slot::Leaf(inner_leaf) => Slot::Leaf(LeafFilter {
                key:     format!("{}List", inner_leaf.key),
                operand: format!("[{}!]", inner_leaf.operand),
                ops:     Ops::array(),
            }),
            // A list of a declared entity: a list filter, never a nested entity
            // filter (see the module header).
            Slot::Relation(name) => Slot::Leaf(LeafFilter {
                key:     format!("{name}List"),
                operand: "JSON".to_string(),
                ops:     Ops::array(),
            }),
            Slot::Unfilterable => Slot::Unfilterable,
        },
        // An interface or union field has no single filter shape, and an output
        // field typed as an *input* object is malformed to begin with. Omission
        // is the safe direction: it narrows what is advertised, never what the
        // engine accepts.
        FieldType::Interface(_) | FieldType::Union(_) | FieldType::Input(_) => Slot::Unfilterable,
    }
}

#[cfg(test)]
#[path = "derived_inputs_tests.rs"]
mod tests;
