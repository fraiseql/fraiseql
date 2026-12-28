//! Projection field builders and type-mapping utilities for query execution.
//!
//! These pure functions transform GraphQL selection sets into SQL projection
//! hints and enrich ORDER BY clauses with schema-derived type information.

use std::sync::Arc;

use super::query_params::NestedPages;
use crate::{
    backend::{
        OrderByClause, ProjectionField, ScalarFieldType,
        projection_generator::FieldKind,
        where_clause::{SharedFieldTypes, WhereFieldSchema},
    },
    graphql::{FieldSelection, selection_set::ProjectionKey},
    schema::CompiledSchema,
};

/// Build a recursive [`ProjectionField`] tree from a GraphQL selection set.
///
/// For each field in `selections`, consults the compiled schema to determine
/// whether the field is composite (Object) or scalar, and — for Object fields —
/// recurses into the requested sub-fields to produce a nested
/// `jsonb_build_object(...)` at the SQL level instead of returning the full blob.
///
/// List fields always fall back to `data->'field'` (full blob) because
/// sub-projection inside aggregated JSONB arrays is out of scope.
///
/// An object field is projected through its sub-selection at every depth, and one with
/// no sub-selection projects to `{}`: no depth or shape falls back to the stored
/// sub-object. The recursion follows the selection, which `max_query_depth` bounds. A
/// cap of 4 used to hand everything below it back as stored — every key of an object
/// five levels down, gated or not.
///
/// `__typename` is not stored, so it is never read from the document. Selected on an
/// object type, it is that type's name, written as a literal where it was selected and
/// under its alias; selected on an interface or a union, it is the type of each
/// value, which the SQL does not know, so it is left to the walk that resolves it.
///
/// What the request varies is read from `key` alone, never from the request's scope, so
/// the projection is built from its arguments and nothing else: a localized field read
/// without `locale:` reads the request locale's chain, and a field the caller's scopes mask
/// is written as `null` (`[]` for a translations sibling) under its response key, its stored
/// key never read. A mask is of a field of an object type; below an interface or a union
/// the walk that resolves each value's type applies it.
///
/// A list reads the page its arguments ask for, and the default page when they ask for
/// none ([`NestedPages`]): its elements are cut in SQL, at every depth, before they leave
/// the database.
///
/// # Errors
///
/// As [`NestedPages::of`], for a list whose page is refused.
pub fn build_typed_projection_fields(
    selections: &[FieldSelection],
    schema: &CompiledSchema,
    parent_type_name: &str,
    key: &ProjectionKey,
    pages: &NestedPages,
) -> crate::error::Result<Vec<ProjectionField>> {
    let type_def = schema.find_type(parent_type_name);
    let request_chain = key.request_chain.as_deref();
    selections
        .iter()
        .filter_map(|sel| {
            if sel.name == "__typename" {
                // `find_type` holds object types alone: an abstract parent finds none.
                return type_def
                    .map(|_| Ok(ProjectionField::typename(sel.response_key(), parent_type_name)));
            }
            if type_def.is_some() && key.masks(parent_type_name, &sel.name) {
                let list = type_def.and_then(|td| td.translations_of(&sel.name)).is_some();
                return Some(Ok(ProjectionField::masked(sel.response_key(), list)));
            }
            // A localized field's translations sibling reads the field's stored map (#1513).
            if let Some(base) = type_def.and_then(|td| td.translations_of(&sel.name)) {
                return Some(Ok(ProjectionField {
                    name:       sel.response_key().to_string(),
                    source:     base.name.to_string(),
                    kind:       FieldKind::Composite,
                    sub_fields: None,
                    localized:  crate::runtime::translations_read(schema, sel),
                    computed:   None,
                    page:       None,
                    period:     None,
                }));
            }
            let field_def =
                type_def.and_then(|td| td.fields.iter().find(|f| f.name == sel.name.as_str()));
            // A period flag is computed from the keys of the object it sits in, never read.
            if let Some(period) = field_def.and_then(|fd| fd.period.as_ref()) {
                return Some(
                    crate::runtime::period::period_read(period)
                        .map(|read| ProjectionField::period(sel.response_key(), read)),
                );
            }

            let is_composite = field_def.is_some_and(|fd| !fd.field_type.is_scalar());
            // A `Decimal` is read as text: `->>` prints the digits jsonb stored, which a
            // decoded number would round. Every other scalar is read as stored, an `ID` and a
            // `String` included: `->>` would print a number, a Boolean or an object as text,
            // and serve as one what completion must judge by its kind (§ 3.5).
            let is_text = field_def
                .is_some_and(|fd| matches!(fd.field_type, crate::schema::FieldType::Decimal));

            // A list of objects is built element by element, from the same sub-fields.
            let element = field_def
                .and_then(|fd| fd.field_type.inner_type())
                .filter(|item| item.is_object())
                .and_then(crate::schema::FieldType::type_name);
            let kind = if element.is_some() {
                FieldKind::ObjectList
            } else if is_composite {
                FieldKind::Composite
            } else if is_text {
                FieldKind::Text
            } else {
                FieldKind::Native
            };

            // Recurse into a single object or a list's — an enum is composite too, and is
            // its stored value. Any other list falls back to its stored array, which
            // `shape_projected` re-projects element by element. So does a union or an
            // interface: its value is shaped as the member its stored `__typename` names, which
            // a projection through the declared type would drop.
            let sub_fields = field_def
                .filter(|fd| matches!(fd.field_type, crate::schema::FieldType::Object(_)))
                .and_then(|fd| fd.field_type.type_name())
                .or(element)
                .map(|child_type| {
                    build_typed_projection_fields(
                        &sel.nested_fields,
                        schema,
                        child_type,
                        key,
                        pages,
                    )
                })
                .transpose();
            let sub_fields = match sub_fields {
                Ok(sub_fields) => sub_fields,
                Err(e) => return Some(Err(e)),
            };
            // A list, of any element type, reads one page of its elements.
            let page = match field_def.filter(|fd| fd.field_type.is_list()) {
                Some(_) => match pages.of(&sel.arguments) {
                    Ok(page) => Some(page),
                    Err(e) => return Some(Err(e)),
                },
                None => None,
            };

            Some(Ok(ProjectionField {
                // Output under the response key (alias when present)…
                name: sel.response_key().to_string(),
                // …but read the JSONB column from the *source* field name so an
                // aliased field reads the right column (#418).
                source: sel.name.clone(),
                kind,
                sub_fields,
                // #1513: a localized field reads its selection's chain.
                localized: field_def
                    .filter(|fd| fd.localized)
                    .and_then(|_| crate::runtime::selection_chain_in(schema, sel, request_chain))
                    .map(fraiseql_db::LocalizedRead::Label),
                computed: None,
                page,
                period: None,
            }))
        })
        .collect()
}

/// The cuts a read taking its stored documents whole applies in SQL: every list
/// `selections` reach through objects, kept to the longest prefix any selection of it
/// reads (its `offset` plus its `limit`).
///
/// SQL stops at the lists reachable through objects. A list inside a list's elements
/// would need each element rebuilt in turn, and the read is shaped after the fetch
/// anyway: the shaper cuts every list to its exact page at every depth
/// ([`crate::runtime::projection`]), so the prefix kept here bounds what leaves the
/// database and the exact window is the shaper's. A list with no bound (the page ceiling
/// turned off) or a page refused is not cut here; the refusal is
/// [`NestedPages::check`]'s, before any statement.
///
/// A field read as a level of a composed statement (`levels`, the root's) is not cut in
/// its parent's document: the level reads its rows from it, under its own row security,
/// and keeps its own page of the rows that pass. Cutting the document first would cut
/// the rows before they are filtered.
#[must_use]
pub fn document_cuts(
    selections: &[FieldSelection],
    schema: &CompiledSchema,
    type_name: &str,
    pages: &NestedPages,
    levels: &[crate::backend::ComposedEmbed],
) -> Vec<(String, crate::backend::DocumentCut)> {
    use crate::backend::DocumentCut;
    let Some(type_def) = schema.find_type(type_name) else {
        return Vec::new();
    };
    // Every selection of one stored key: an alias reads the key the field names.
    let mut cuts: Vec<(String, DocumentCut)> = Vec::new();
    for sel in crate::runtime::projection::effective_selections(selections, type_name, schema) {
        let Some(field_def) = type_def.fields.iter().find(|f| f.name == sel.name.as_str()) else {
            continue;
        };
        let (stored, fallback) = crate::runtime::stored_key_candidates(&sel.name);
        if levels.iter().any(|level| level.output_key == stored) {
            continue;
        }
        let cut = if field_def.field_type.is_list() {
            match pages.of(&sel.arguments) {
                Ok(crate::backend::ElementPage {
                    limit: Some(limit),
                    offset,
                }) => DocumentCut::List {
                    keep: u64::from(limit) + u64::from(offset.unwrap_or(0)),
                },
                _ => continue,
            }
        } else if let crate::schema::FieldType::Object(child) = &field_def.field_type {
            // An object that is not a level holds no level below it.
            let inner = document_cuts(&sel.nested_fields, schema, child, pages, &[]);
            if inner.is_empty() {
                continue;
            }
            DocumentCut::Object(inner)
        } else {
            continue;
        };
        for key in std::iter::once(stored).chain(fallback) {
            merge_cut(&mut cuts, key, cut.clone());
        }
    }
    cuts
}

/// `cut` of `key` into `cuts`, widened to what both read when the key is already cut.
fn merge_cut(
    cuts: &mut Vec<(String, crate::backend::DocumentCut)>,
    key: String,
    cut: crate::backend::DocumentCut,
) {
    use crate::backend::DocumentCut;
    let Some(slot) = cuts.iter_mut().find(|(k, _)| *k == key) else {
        cuts.push((key, cut));
        return;
    };
    match (&mut slot.1, cut) {
        (DocumentCut::List { keep }, DocumentCut::List { keep: other }) => {
            *keep = (*keep).max(other);
        },
        (DocumentCut::Object(inner), DocumentCut::Object(other)) => {
            for (k, c) in other {
                merge_cut(inner, k, c);
            }
        },
        // One key read as a list and as an object cannot both be: leave it whole.
        _ => {
            cuts.retain(|(k, _)| *k != key);
        },
    }
}

/// Whether `fields`, projected from a document of `parent_type_name`, print every `Decimal`
/// they can hold as text, so the projected rows need no quoting of their numbers to keep
/// a `Decimal`'s digits.
///
/// Proven per field, never assumed: a `->>` leaf of a declared field, an object built from
/// sub-fields that are themselves proven, a list of objects whose elements are, or a value
/// whose declared type reaches no `Decimal`. Anything else can carry a `Decimal` as a
/// number and fails the read: a list or an object taken whole, a field below a union or an
/// interface (projected without its type, so with `->`), and a field the parent type does
/// not declare. A wrong `true` would round a `Decimal` silently, so an unrecognised shape
/// is a `false`.
#[must_use]
pub fn projects_decimals_as_text(
    fields: &[ProjectionField],
    schema: &CompiledSchema,
    parent_type_name: &str,
    decimals: &crate::runtime::DecimalIndex,
) -> bool {
    let type_def = schema.find_type(parent_type_name);
    fields.iter().all(|field| {
        // A vector distance and a localized label or map are never a `Decimal`.
        if field.computed.is_some() || field.localized.is_some() {
            return true;
        }
        let Some(field_def) =
            type_def.and_then(|td| td.fields.iter().find(|f| f.name == field.source.as_str()))
        else {
            return false;
        };
        match (&field.kind, &field_def.field_type, &field.sub_fields) {
            (FieldKind::Text, _, _) => true,
            (FieldKind::Composite, crate::schema::FieldType::Object(child), Some(sub_fields)) => {
                projects_decimals_as_text(sub_fields, schema, child, decimals)
            },
            (FieldKind::ObjectList, list, Some(sub_fields)) => {
                list.inner_type().and_then(crate::schema::FieldType::type_name).is_some_and(
                    |child| projects_decimals_as_text(sub_fields, schema, child, decimals),
                )
            },
            _ => !decimals.holds_decimal(&field_def.field_type),
        }
    })
}

/// Declared scalar type of every filterable field on `return_type`, keyed by
/// the JSONB storage key.
///
/// Both ORDER BY and WHERE need this: a JSON extraction is `text`, so the SQL
/// generator has to be told what the field really is before it can compare or
/// sort it. ORDER BY has consulted the schema since it was written; WHERE never
/// did, which is why every date, UUID and string range filter was a hard SQL
/// error (#798) and `in: [19.9]` silently missed rows `eq: 19.9` matched (#800).
///
/// Only the top level is mapped **here**. A nested relation path
/// (`machine.installed_at`) gets its cast during the parse descent instead
/// (#1157): `WhereFieldInfo` carries the declared cast at every level, and the
/// parser records the dotted path it actually walked. Resolving per level
/// rather than enumerating paths up front is what keeps a relation cycle
/// (`Order → Customer → Order`) from making the path set unbounded — the set
/// is bounded by the query's own depth.
///
/// # Adjudication
///
/// The returned [`WhereFieldSchema`] distinguishes *"this type declares these
/// keys"* from *"the schema could not tell us"*. A type that is **not found**,
/// or one that carries **no fields**, yields a carrier that cannot adjudicate —
/// so an unknown `where` key passes rather than being rejected on an absence of
/// evidence (#939). Encoding that as a distinct state, rather than as an empty
/// map, is what stops the allowlist failing open on a missing type or failing
/// closed on every schema without field metadata.
#[must_use]
pub fn where_field_types(schema: &CompiledSchema, return_type: &str) -> WhereFieldSchema {
    where_field_types_reading(schema, return_type, &std::collections::HashMap::new())
}

/// [`where_field_types`], for a query whose relation carries `native_columns` (#1561).
///
/// A top-level field the query maps to a native column of a matching type is
/// compared on that column rather than on its document key, so an index on the
/// column serves the filter — the routing `orderBy` already does for the same map.
/// See [`where_native_column`] for which pairs qualify.
#[must_use]
pub fn where_field_types_reading(
    schema: &CompiledSchema,
    return_type: &str,
    native_columns: &std::collections::HashMap<String, crate::schema::NativeColumn>,
) -> WhereFieldSchema {
    let Some(type_def) = schema.find_type(return_type) else {
        return WhereFieldSchema::default();
    };
    if type_def.fields.is_empty() {
        return WhereFieldSchema::default();
    }

    let columns = type_def
        .fields
        .iter()
        .filter_map(|f| {
            where_native_column(f, native_columns)
                .map(|column| (crate::utils::to_snake_case(f.name.as_str()), column))
        })
        .collect::<Vec<_>>();
    let casts: SharedFieldTypes = Arc::new(
        type_def
            .fields
            .iter()
            .map(|f| {
                (
                    crate::utils::to_snake_case(f.name.as_str()),
                    field_type_to_where_type(&f.field_type),
                )
            })
            .collect::<fraiseql_db::where_clause::FieldTypeMap>()
            .with_columns(columns),
    );

    // Whether `{field: {sub: …}}` is a legitimate nested predicate is decided by
    // the same function that decides whether the published `{Entity}WhereInput`
    // gives that field a nested filter type. Answering it twice is how a schema
    // ends up advertising a filter the engine refuses — or accepting one the
    // schema says is not there.
    let known = crate::schema::derived_inputs::where_keys_of(schema, type_def);

    let mut fields = WhereFieldSchema::with_relations(
        casts,
        known,
        Arc::clone(&schema.derived.where_relation_fields),
    );
    // The `ai*` operators fold through the declared function, and are refused without one.
    if let Some(accent) = &schema.accent_insensitive {
        fields = fields.with_unaccent(accent.function.clone());
    }
    // #1513: a filter on a localized field reads the request locale's label, collated.
    match (
        crate::runtime::localization_chain(schema),
        crate::runtime::request_locale(schema),
    ) {
        (Some(chain), Some(locale)) => {
            fields.with_locale(fraiseql_db::where_clause::LocaleReading {
                chain,
                collation: schema.locale.as_ref().and_then(|l| l.collation(&locale)),
            })
        },
        _ => fields,
    }
}

/// The native column a `where` comparison on `field` reads, when the query maps the
/// field to one whose type compares the way the field's document value does (#1561).
///
/// The column is the one an argument of the same name resolved to at compile time
/// (`native_columns` is keyed by argument name, the column by its `snake_case` form).
/// The pairs are the ones where a comparison on the column selects the same rows as
/// the document key compared under the field's declared cast:
///
/// | Field | Column |
/// |---|---|
/// | `String`, enum | `text`, `varchar` (compared under the default collation) |
/// | `Int` | `smallint`, `integer`, `bigint` |
/// | `Decimal` | `numeric` |
/// | `Boolean` | `boolean` |
/// | `DateTime` | `timestamptz` |
/// | `Date`, `Time` | `date`, `time` |
/// | `ID`, `UUID` | `uuid` |
///
/// Anything else keeps the document: a `Float` compared as `numeric` against a
/// `float8` column rounds differently, a `timestamp` column has no zone to compare
/// in, a `citext` or `char(n)` column compares text differently, and a localized
/// field compares the request locale's label, which no column holds.
fn where_native_column(
    field: &crate::schema::FieldDefinition,
    native_columns: &std::collections::HashMap<String, crate::schema::NativeColumn>,
) -> Option<String> {
    use crate::schema::FieldType as FT;
    if field.localized {
        return None;
    }
    let key = crate::utils::to_snake_case(field.name.as_str());
    let native = native_columns
        .iter()
        .find_map(|(name, native)| (crate::utils::to_snake_case(name) == key).then_some(native))?;
    let pg_type = native.pg_type.to_ascii_lowercase();
    let fits = match &field.field_type {
        FT::String | FT::Enum(_) => {
            matches!(pg_type.as_str(), "text" | "varchar" | "character varying")
        },
        FT::Int | FT::BigInt => matches!(
            pg_type.as_str(),
            "smallint" | "integer" | "int" | "bigint" | "int2" | "int4" | "int8"
        ),
        FT::Decimal => matches!(pg_type.as_str(), "numeric" | "decimal"),
        FT::Boolean => matches!(pg_type.as_str(), "boolean" | "bool"),
        FT::DateTime => matches!(pg_type.as_str(), "timestamptz" | "timestamp with time zone"),
        FT::LocalDateTime => {
            matches!(pg_type.as_str(), "timestamp" | "timestamp without time zone")
        },
        FT::Date => pg_type == "date",
        FT::Time => matches!(pg_type.as_str(), "time" | "time without time zone"),
        FT::Id | FT::Uuid => pg_type == "uuid",
        _ => false,
    };
    fits.then_some(key)
}

/// Map a schema [`FieldType`] to the ORDER BY cast hint.
///
/// Returns [`ScalarFieldType::Text`] for types that sort correctly as text
/// (strings, UUIDs, enums) or for composite/container types where a cast
/// would be meaningless.
const fn field_type_to_order_by_type(ft: &crate::schema::FieldType) -> ScalarFieldType {
    scalar_cast_hint(ft)
}

/// Map a schema [`FieldType`] to the WHERE comparison cast hint.
///
/// **Currently byte-identical to [`field_type_to_order_by_type`], deliberately
/// so — this is a decoupling, not a behaviour change.** The two were one
/// function serving two jobs, and that shared identity is what makes the `ID`
/// equality defect (F4) dangerous to fix: the natural repair is to cast a
/// UUID-backed field, but `cast_type_name` is read by *both* the WHERE
/// generator and the ORDER BY renderer (`dialect/trait_def.rs`, pinned by
/// `dialect/capability/tests.rs`), so changing the filter cast silently retypes
/// sorting too.
///
/// Splitting them first means whichever repair is chosen touches one job. The
/// sort behaviour is correct today and must stay byte-identical; the filter
/// behaviour is the one under review.
///
/// # The defect this exists to make fixable
///
/// `ID`/`UUID` land on [`ScalarFieldType::Text`], so equality is case-sensitive
/// text equality against the JSONB rendering — which PostgreSQL emits
/// lower-case. `{"id":{"eq":"0000000a-…-b"}}` matches; the same UUID
/// upper-cased returns **zero rows**, which is indistinguishable from "no rows
/// matched". See `docs/adr/0017-entity-identity-contract.md` for why
/// `FieldType::Id` cannot be assumed UUID-backed: it *intentionally* spans
/// uuid / integer / text keys.
pub const fn field_type_to_where_type(ft: &crate::schema::FieldType) -> ScalarFieldType {
    use crate::schema::FieldType as FT;
    match ft {
        // Identity fields compare case-insensitively over the two renderings of
        // a UUID. `ScalarFieldType::Uuid` emits **no cast** — it marks the
        // comparison semantics, not a SQL type. The ORDER BY sibling keeps
        // `Text`, which is why the two were split before this landed.
        FT::Id | FT::Uuid => ScalarFieldType::Uuid,
        // The four pgvector field types, spelled out rather than left to
        // `scalar_cast_hint`'s `_ => Text` (#1117). Like `Uuid` above this emits
        // no cast; it tells the distance predicates that the backing view is
        // contractually required to expose a native column, so the operand is
        // `"embedding"` and not `(data->>'embedding')::vector` — a 122×
        // difference, measured, because the JSONB form re-parses every row's
        // embedding out of text.
        //
        // ⚠ All four are named here, and the arm below is still a wildcard — so
        // a *fifth* pgvector type added to `FieldType` would fall through to
        // `Text` and silently keep the slow operand rather than failing to
        // compile. `vector_field_types_are_not_absorbed_by_the_wildcard` is what
        // catches that instead; it asserts over the list, not over one member.
        FT::Vector | FT::BitVector | FT::HalfVector | FT::SparseVector => ScalarFieldType::Vector,
        _ => scalar_cast_hint(ft),
    }
}

/// The shared type→cast mapping both jobs start from.
const fn scalar_cast_hint(ft: &crate::schema::FieldType) -> ScalarFieldType {
    use crate::schema::FieldType as FT;
    match ft {
        FT::Int | FT::BigInt => ScalarFieldType::Integer,
        FT::Float | FT::Decimal => ScalarFieldType::Numeric,
        FT::Boolean => ScalarFieldType::Boolean,
        FT::DateTime => ScalarFieldType::DateTime,
        FT::LocalDateTime => ScalarFieldType::LocalDateTime,
        FT::Date => ScalarFieldType::Date,
        FT::Time => ScalarFieldType::Time,
        // String, ID, UUID, Json, Enum, Scalar, and container types sort as text.
        _ => ScalarFieldType::Text,
    }
}

/// Enrich parsed `OrderByClause` values with schema-derived type information
/// and native column mappings.
///
/// For each clause, looks up the field in the compiled schema's type definition
/// to determine the correct `ScalarFieldType` (so the SQL generator emits a
/// typed cast), and checks `native_columns` for a direct column mapping (so the
/// SQL generator can bypass JSONB extraction entirely).
///
/// # Sorting by a field that does not exist
///
/// An unknown sort key used to keep `ScalarFieldType`'s default and lower to a
/// JSONB extraction of a key that is not there — all-NULL, which orders nothing.
/// The client received rows in whatever order the plan happened to produce, with
/// no signal that its sort had been discarded.
///
/// A key is refused unless it is one of the query's
/// [`sortable_keys`](crate::schema::derived_inputs::sortable_keys): a declared field that
/// orders meaningfully, or a native column (a sort key can be legitimate without being a
/// declared field, since the statement below routes a native column straight to its
/// column). The derived `…OrderByField` enum is the same set (#1159).
///
/// # Errors
///
/// Returns [`FraiseQLError::Validation`] naming the field and the type. Only
/// when the schema can adjudicate: an unknown type, or one carrying no fields,
/// passes unchanged (#939).
pub fn enrich_order_by_clauses(
    mut clauses: Vec<OrderByClause>,
    schema: &CompiledSchema,
    return_type: &str,
    native_columns: &std::collections::HashMap<String, crate::schema::NativeColumn>,
    security_context: Option<&crate::security::SecurityContext>,
    suggestions: bool,
) -> crate::error::Result<Vec<OrderByClause>> {
    let type_def = schema.find_type(return_type);
    // #1159: the keys the derived `…OrderByField` enum lists, and no other. `None` when the
    // schema cannot adjudicate (the type is absent or carries no fields): rejecting on an
    // absence of evidence is what #939 forbids.
    let sortable =
        crate::schema::derived_inputs::sortable_keys(schema, return_type, native_columns);
    // #1512: a text key sorts under the request locale's collation, when there is one.
    let collation = schema
        .locale
        .as_ref()
        .zip(crate::runtime::request_locale(schema))
        .and_then(|(config, locale)| config.collation(&locale));

    for clause in &mut clauses {
        if let Some(keys) = &sortable {
            if !keys.contains(&clause.field) {
                return Err(unknown_sort_field(&clause.field, return_type, keys, suggestions));
            }
        }

        // Look up the field type from the schema definition.
        if let Some(td) = type_def {
            // Ordering by a field the caller may not read ranks rows by it (ruling AA 3),
            // whichever spelling names it: its declared name, or the storage key a mapped
            // column is sorted under.
            for field_def in td.fields_at_storage_key(&clause.field) {
                super::super::support::security::refuse_unreadable_reference(
                    schema,
                    return_type,
                    field_def,
                    security_context,
                    "order by",
                )?;
            }
            if let Some(field_def) = td.find_field(&clause.field) {
                clause.field_type = field_type_to_order_by_type(&field_def.field_type);
                if matches!(field_def.field_type, crate::schema::FieldType::String)
                    && native_column_of(native_columns, clause)
                        .is_none_or(|native| sorts_as_text(&native.pg_type))
                {
                    clause.collation.clone_from(&collation);
                }
                // #1513: a localized field sorts by its label, not its stored map.
                if field_def.localized {
                    clause.localized = crate::runtime::localization_chain(schema);
                }
            }
        }

        // Check if the query definition has a native column mapping for this field.
        if let Some(native) = native_column_of(native_columns, clause) {
            // #1521: the keyset binds the cursor's value for this key as this type.
            clause.native_type = Some(native.pg_type.clone());
            // #1533: whether the keyset may seek on this key.
            clause.native_not_null = native.not_null;
            clause.native_column = Some(clause.storage_key());
        }
    }
    Ok(clauses)
}

/// The native column a sort key reads, if the query maps one (#1877).
///
/// `native_columns` is keyed by the GraphQL argument name (`createdAt`), or by a column name
/// authored as such (`rank_n`); the column itself is the key's `snake_case`. A sort key is a
/// field name, so it is looked up as given first and as its storage key second, the spelling
/// a `snake_case` argument has.
fn native_column_of<'a>(
    native_columns: &'a std::collections::HashMap<String, crate::schema::NativeColumn>,
    clause: &OrderByClause,
) -> Option<&'a crate::schema::NativeColumn> {
    native_columns
        .get(&clause.field)
        .or_else(|| native_columns.get(&clause.storage_key()))
}

/// Whether a native column of PostgreSQL type `cast` is text, and so takes a `COLLATE`
/// (#1512). An empty cast is an untyped column read as text. Anything else (a number, a
/// uuid, a timestamp) sorts by its own type, which a collation does not apply to.
pub(super) fn sorts_as_text(cast: &str) -> bool {
    matches!(
        cast.to_ascii_lowercase().as_str(),
        "" | "text" | "varchar" | "character varying" | "bpchar" | "character" | "citext"
    )
}

/// The error for a sort key the query does not accept, suggesting the nearest it does.
fn unknown_sort_field(
    field: &str,
    return_type: &str,
    sortable: &[String],
    suggestions: bool,
) -> crate::error::FraiseQLError {
    let candidates: Vec<&str> = sortable.iter().map(String::as_str).collect();
    let subject = format!("Cannot sort by '{field}' on type '{return_type}'.");
    let message =
        match super::super::super::suggestions_for(suggestions, field, &candidates).as_slice() {
            [s] => format!("{subject} Did you mean '{s}'?"),
            [a, b] => format!("{subject} Did you mean '{a}' or '{b}'?"),
            [a, b, c, ..] => format!("{subject} Did you mean '{a}', '{b}', or '{c}'?"),
            _ => subject,
        };
    crate::error::FraiseQLError::Validation {
        message,
        path: Some(format!("orderBy.{field}")),
    }
}

/// Return `true` if `field_name` appears in `selections`, including inside fragment
/// entries (`FieldSelection` whose name starts with `"..."`), at any depth: a named spread
/// stands there as the inline fragment on its type condition.
pub fn selections_contain_field(selections: &[FieldSelection], field_name: &str) -> bool {
    for sel in selections {
        if sel.name == field_name {
            return true;
        }
        // Inline fragment: name starts with "..." (e.g. "...on UserConnection")
        if sel.name.starts_with("...") && selections_contain_field(&sel.nested_fields, field_name) {
            return true;
        }
    }
    false
}

#[cfg(test)]
#[path = "query_projection_tests.rs"]
mod query_projection_tests;

/// The computed projection fields for the vector-distance fields a selection
/// asks for (#959).
///
/// A field declaring `vector_distance = "embedding"` is not stored anywhere: its
/// value is the distance expression the `nearest` search ordered by, taken from
/// the very clause that ordered it, so the number a row reports and the position
/// it occupies cannot come from two different computations.
///
/// # Errors
///
/// Returns [`FraiseQLError::Validation`] when such a field is selected on a
/// query that ran no `nearest` search, or one that searched a different vector
/// field. Both are answered rather than nulled: a null here reads as "distance
/// unknown" from a query that looks like it succeeded, and the caller cannot
/// tell it from a row that genuinely has no distance.
pub fn vector_distance_projection_fields(
    selections: &[FieldSelection],
    schema: &CompiledSchema,
    parent_type_name: &str,
    nearest: Option<&OrderByClause>,
) -> crate::error::Result<Vec<ProjectionField>> {
    let Some(type_def) = schema.find_type(parent_type_name) else {
        return Ok(Vec::new());
    };

    let mut fields = Vec::new();
    for sel in selections {
        let Some(field_def) = type_def.fields.iter().find(|f| f.name == sel.name.as_str()) else {
            continue;
        };
        let Some(measures) = field_def.vector_distance.as_deref() else {
            continue;
        };

        let Some(clause) = nearest else {
            return Err(crate::error::FraiseQLError::validation(format!(
                "'{parent_type_name}.{}' is the distance to '{measures}' and is only defined \
                 on a query that searches it; add a `nearest` argument or drop the field",
                field_def.name
            )));
        };
        if clause.field != measures {
            return Err(crate::error::FraiseQLError::validation(format!(
                "'{parent_type_name}.{}' is the distance to '{measures}', but this query \
                 searched '{}'",
                field_def.name, clause.field
            )));
        }
        let expr = crate::backend::order_by::vector_distance_expr(
            clause,
            crate::backend::DatabaseType::PostgreSQL,
        )?
        .ok_or_else(|| {
            crate::error::FraiseQLError::internal("a nearest clause carried no vector operand")
        })?;
        fields.push(ProjectionField::computed(sel.response_key(), expr));
    }
    Ok(fields)
}

/// Merge computed distance fields into a typed projection, replacing the
/// stored-key read the selection would otherwise have produced.
///
/// Replacement is by response key and in place, because GraphQL requires the
/// response to keep the query's field order — appending would move the distance
/// to the end of every row.
pub fn merge_computed_fields(typed: &mut Vec<ProjectionField>, computed: Vec<ProjectionField>) {
    for field in computed {
        if let Some(slot) = typed.iter_mut().find(|f| f.name == field.name) {
            *slot = field;
        } else {
            typed.push(field);
        }
    }
}

#[cfg(test)]
#[path = "query_projection_cast_hint_characterisation_tests.rs"]
mod cast_hint_characterisation;

#[cfg(test)]
#[path = "query_projection_order_by_validation_tests.rs"]
mod order_by_validation;
