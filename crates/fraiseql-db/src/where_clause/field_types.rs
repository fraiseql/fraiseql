//! Declared scalar types for the fields a WHERE clause filters on.

use std::{collections::HashMap, sync::Arc};

use serde::{Deserialize, Serialize};

use crate::{projection_generator::PeriodRead, types::sql_hints::ScalarFieldType};

/// The declared scalar type of every field a WHERE clause may reference,
/// keyed by the dotted snake_case storage path (`"created_at"`,
/// `"machine.serial_number"`).
///
/// A JSON extraction is always `text`, so the generator has to cast before the
/// database can compare it as a number, an instant or a boolean. Which cast is
/// correct is a property of the *field*, not of the operator — deciding it from
/// the operator is what made every date, UUID and string range filter a hard
/// SQL error (#798) and made `in: [19.9]` miss rows `eq: 19.9` matched (#800).
///
/// A path that is absent from the map has no declared type; the generator then
/// falls back to the shape of the supplied JSON value.
///
/// # Native columns (#1561)
///
/// A top-level field can also name a column of the filtered relation that holds
/// the same value as the document. A comparison on that field then reads the
/// column — which an index on it serves — instead of extracting the key from
/// every row's document. Only the caller that knows the relation can say a
/// column exists and agrees with the field, so the map carries no column unless
/// it was given one ([`with_columns`](Self::with_columns)).
///
/// # Period flags
///
/// A field can also be a period flag (`isCurrent`), which no document stores: it is
/// computed from the keys of the object it sits in when the row is read. A comparison on
/// such a path reads the flag's SQL ([`PeriodRead`]) over that object instead of a key
/// ([`with_periods`](Self::with_periods)).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FieldTypeMap {
    types:   HashMap<String, ScalarFieldType>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    columns: HashMap<String, String>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    periods: HashMap<String, PeriodRead>,
}

impl FieldTypeMap {
    /// Build a map from `(dotted snake_case path, type)` pairs.
    #[must_use]
    pub fn from_pairs<I, S>(pairs: I) -> Self
    where
        I: IntoIterator<Item = (S, ScalarFieldType)>,
        S: Into<String>,
    {
        pairs.into_iter().map(|(k, v)| (k.into(), v)).collect()
    }

    /// Declared type of `path`, or `None` when the field is not declared.
    #[must_use]
    pub fn get(&self, path: &[String]) -> Option<ScalarFieldType> {
        if path.len() == 1 {
            // Reason: length checked on the line above.
            return self.types.get(path.first()?).copied();
        }
        self.types.get(&path.join(".")).copied()
    }

    /// This map, with the relation's native columns: `(top-level snake_case key,
    /// column name)` pairs, each a column that holds that field's value.
    #[must_use]
    pub fn with_columns<I>(mut self, columns: I) -> Self
    where
        I: IntoIterator<Item = (String, String)>,
    {
        self.columns.extend(columns);
        self
    }

    /// The native column holding the top-level field `path`, if the relation has one.
    #[must_use]
    pub fn column(&self, path: &[String]) -> Option<&str> {
        match path {
            [key] => self.columns.get(key).map(String::as_str),
            _ => None,
        }
    }

    /// This map, with the period flags among its paths: `(dotted snake_case path, flag)`
    /// pairs. An existing entry wins, as in [`with_paths`](Self::with_paths).
    #[must_use]
    pub fn with_periods<I>(mut self, periods: I) -> Self
    where
        I: IntoIterator<Item = (String, PeriodRead)>,
    {
        for (path, read) in periods {
            self.periods.entry(path).or_insert(read);
        }
        self
    }

    /// The period flag `path` reads, when it is one.
    #[must_use]
    pub fn period(&self, path: &[String]) -> Option<&PeriodRead> {
        if self.periods.is_empty() {
            return None;
        }
        self.periods.get(&path.join("."))
    }

    /// `true` when some field is read from a native column.
    #[must_use]
    pub fn has_columns(&self) -> bool {
        !self.columns.is_empty()
    }

    /// This map, plus the casts discovered while parsing a nested predicate.
    ///
    /// The entry type's own casts are built once per query from the compiled
    /// schema; nested paths are only knowable once the parser has walked them
    /// (#1157), so they are folded in here rather than pre-computed. An existing
    /// entry wins: the entry type's map is the authority for its own keys, and
    /// the parser never records a top-level path.
    #[must_use]
    pub fn with_paths<I>(mut self, paths: I) -> Self
    where
        I: IntoIterator<Item = (String, ScalarFieldType)>,
    {
        for (path, cast) in paths {
            self.types.entry(path).or_insert(cast);
        }
        self
    }

    /// `true` when no field carries a declared type.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.types.is_empty()
    }

    /// Number of declared fields.
    #[must_use]
    pub fn len(&self) -> usize {
        self.types.len()
    }
}

impl FromIterator<(String, ScalarFieldType)> for FieldTypeMap {
    fn from_iter<I: IntoIterator<Item = (String, ScalarFieldType)>>(iter: I) -> Self {
        Self {
            types:   iter.into_iter().collect(),
            columns: HashMap::new(),
            periods: HashMap::new(),
        }
    }
}

/// Shared handle to a [`FieldTypeMap`], as carried by [`WhereClause::Typed`].
///
/// [`WhereClause::Typed`]: crate::WhereClause::Typed
pub type SharedFieldTypes = Arc<FieldTypeMap>;

/// What the schema knows about one `where` key.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct WhereFieldInfo {
    /// The name as the schema declares it, used for "did you mean" hints
    /// because that is the spelling a client writes.
    pub declared_name: String,
    /// Whether `{field: {sub: {eq: …}}}` is a legitimate nested relation filter
    /// on this field rather than a scalar handed a bogus operator.
    ///
    /// This is the same question the published `{Entity}WhereInput` answers by
    /// giving the field a nested filter type instead of an operator bag, and it
    /// must be answered the same way: a field is a relation exactly when the
    /// derived surface publishes a nested `WhereInput` for it.
    pub is_relation:   bool,
    /// The declared type a nested predicate on this field filters, when the
    /// schema can name it.
    ///
    /// `None` on a scalar, and on a relation whose target the caller could not
    /// resolve — the nested level is then unadjudicated rather than refused.
    pub relation_type: Option<String>,
    /// The declared cast for a comparison against this field, when the caller
    /// can name one (#1157).
    ///
    /// A JSON extraction is always `text`, so a comparison needs to be told what
    /// the field really is. At the top level that came from
    /// [`FieldTypeMap`]; one level down there was no entry at all, and the
    /// generator inferred from the shape of the supplied JSON value. Inference is
    /// right whenever the JSON type matches the SQL type and wrong whenever a
    /// JSON *string* denotes something else — an instant, a date, a UUID. A
    /// timestamp filter then compares text, and `2024-01-01T10:00:00+02:00`
    /// (08:00Z) sorts *after* `2024-01-01T09:00:00Z` while being *before* it.
    ///
    /// Carrying it here rather than pre-computing every dotted path is what keeps
    /// a relation cycle from making the path set unbounded: the parser records
    /// only the paths it actually walks.
    ///
    /// `None` means the caller has keys but no type information — the level is
    /// then typed exactly as it was before, by value shape.
    pub cast:          Option<ScalarFieldType>,
    /// Where this field's hierarchy keeps node paths, when the field is linked to one
    /// (`hierarchy = "<name>"` + `[hierarchies.<name>]`) — what `descendantOfId` /
    /// `ancestorOfId` on it resolve against (#1396).
    pub hierarchy:     Option<crate::where_generator::HierarchyContext>,
    /// The field is localized (#1513): a comparison reads the label the request locale
    /// chooses from its stored locale map, which the parser takes from the schema's
    /// [`LocaleReading`].
    pub localized:     bool,
    /// The field is a period flag: a comparison reads the flag computed over the object
    /// it sits in, not a stored key.
    pub period:        Option<PeriodRead>,
}

/// How the request a `where` is parsed for reads localized fields (#1513): its locale's
/// fallback chain and collation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocaleReading {
    /// The request locale's fallback chain.
    pub chain:     Vec<String>,
    /// The request locale's collation, when the schema names one.
    pub collation: Option<String>,
}

/// The declared `where` keys of every type a nested predicate can descend into,
/// by declared type name.
///
/// Prebuilt once per compiled schema rather than per request: a nested level is
/// adjudicated against the *target* type's keys, and rebuilding the reachable
/// closure on every query would put a map-per-type allocation in front of every
/// filter.
pub type RelationFieldMaps = Arc<HashMap<String, Arc<HashMap<String, WhereFieldInfo>>>>;

/// The `where` keys a type declares, alongside their casts.
///
/// # Why this is not just [`FieldTypeMap`]
///
/// `FieldTypeMap` cannot distinguish *"this type has no fields"* from *"this
/// type was not found"* — both produce an empty map, and the generator reads
/// empty as *"no type information, skip the casts"*. Reusing it as an allowlist
/// would therefore fail **open** on a missing type, or — if inverted — fail
/// **closed** on every schema with no field metadata.
///
/// So the "cannot adjudicate" state is a distinct value here (`known: None`)
/// rather than a property of an empty collection. Every consumer has to name
/// that branch explicitly.
#[derive(Debug, Clone, Default)]
pub struct WhereFieldSchema {
    /// Declared casts, keyed by dotted snake_case path.
    casts:                SharedFieldTypes,
    /// Declared top-level keys, by snake_case name.
    ///
    /// `None` means the schema could not adjudicate — the type was not found,
    /// or it carries no field metadata. It does **not** mean "no keys".
    known:                Option<Arc<HashMap<String, WhereFieldInfo>>>,
    /// Keys of every type a nested predicate can descend into.
    ///
    /// Empty is the honest default for a caller that knows the entry type but
    /// nothing beyond it — the nested levels then pass unadjudicated, which is
    /// what this did at every depth before the derived filter surface made the
    /// target type nameable.
    relations:            RelationFieldMaps,
    /// The request's locale reading, for a filter on a localized field.
    locale:               Option<LocaleReading>,
    /// The schema's declared unaccent function; `None` refuses accent-insensitive
    /// operators.
    unaccent:             Option<super::UnaccentFunction>,
    /// Refuse an unknown key without a "Did you mean" hint (#1717). Stored negated so
    /// the derived `Default` keeps the hint, as every constructor does.
    withhold_suggestions: bool,
}

impl WhereFieldSchema {
    /// The same schema, parsing a localized field's comparisons as `locale` reads them.
    #[must_use]
    pub fn with_locale(mut self, locale: LocaleReading) -> Self {
        self.locale = Some(locale);
        self
    }

    /// The same schema, folding accent-insensitive comparisons through `function`.
    #[must_use]
    pub fn with_unaccent(mut self, function: super::UnaccentFunction) -> Self {
        self.unaccent = Some(function);
        self
    }

    /// The schema's declared unaccent function, when it declares accent-insensitive
    /// filters.
    #[must_use]
    pub const fn unaccent(&self) -> Option<&super::UnaccentFunction> {
        self.unaccent.as_ref()
    }

    /// The same schema, with "Did you mean" hints on an unknown key on or off (#1717).
    #[must_use]
    pub const fn with_suggestions(mut self, enabled: bool) -> Self {
        self.withhold_suggestions = !enabled;
        self
    }

    /// Whether an unknown key's refusal carries a "Did you mean" hint.
    #[must_use]
    pub const fn suggests(&self) -> bool {
        !self.withhold_suggestions
    }

    /// The request's locale reading, when one was given.
    #[must_use]
    pub const fn locale(&self) -> Option<&LocaleReading> {
        self.locale.as_ref()
    }

    /// A schema that cannot adjudicate field names: casts only, no allowlist.
    ///
    /// This is the honest constructor for a caller that has type information but
    /// no type *definition* — fuzzers, benchmarks, and the wire path.
    #[must_use]
    pub fn casts_only(casts: SharedFieldTypes) -> Self {
        Self {
            casts,
            known: None,
            relations: RelationFieldMaps::default(),
            locale: None,
            unaccent: None,
            withhold_suggestions: false,
        }
    }

    /// A schema that can adjudicate its **top level** and nothing below it.
    ///
    /// For callers that know the entry type's keys but cannot name what a
    /// relation points at. See [`with_relations`](Self::with_relations) for the
    /// compiled-schema path.
    #[must_use]
    pub fn with_known_keys(
        casts: SharedFieldTypes,
        known: HashMap<String, WhereFieldInfo>,
    ) -> Self {
        Self {
            casts,
            known: Some(Arc::new(known)),
            relations: RelationFieldMaps::default(),
            locale: None,
            unaccent: None,
            withhold_suggestions: false,
        }
    }

    /// A schema that can adjudicate every level a nested predicate reaches.
    ///
    /// `relations` maps a declared type name to that type's `where` keys, so a
    /// key at depth *n* is scored against the type the path actually arrived at
    /// rather than passed through unchecked.
    #[must_use]
    pub fn with_relations(
        casts: SharedFieldTypes,
        known: HashMap<String, WhereFieldInfo>,
        relations: RelationFieldMaps,
    ) -> Self {
        Self {
            casts,
            known: Some(Arc::new(known)),
            relations,
            locale: None,
            unaccent: None,
            withhold_suggestions: false,
        }
    }

    /// The declared casts.
    #[must_use]
    pub const fn casts(&self) -> &SharedFieldTypes {
        &self.casts
    }

    /// What the schema knows about `snake_key`, or `None` when it cannot
    /// adjudicate **or** the key is undeclared — use [`Self::can_adjudicate`] to
    /// tell those apart.
    #[must_use]
    pub fn lookup(&self, snake_key: &str) -> Option<&WhereFieldInfo> {
        self.known.as_ref()?.get(snake_key)
    }

    /// Whether the schema carries enough information to reject an unknown key.
    #[must_use]
    pub const fn can_adjudicate(&self) -> bool {
        self.known.is_some()
    }

    /// Declared names, for "did you mean" hints.
    #[must_use]
    pub fn declared_names(&self) -> Vec<&str> {
        self.known
            .as_ref()
            .map_or_else(Vec::new, |k| k.values().map(|i| i.declared_name.as_str()).collect())
    }

    /// The entry level a `where` object is parsed against.
    #[must_use]
    pub fn root_level(&self) -> Option<&HashMap<String, WhereFieldInfo>> {
        self.known.as_deref()
    }

    /// The level a nested predicate on a field of type `type_name` descends
    /// into, or `None` when this schema carries no keys for it.
    #[must_use]
    pub fn level_of(&self, type_name: &str) -> Option<&HashMap<String, WhereFieldInfo>> {
        self.relations.get(type_name).map(Arc::as_ref)
    }
}

/// Resolve the SQL type a comparison against `path` must be made in.
///
/// The declared type wins whenever the compiled schema names the field: it is
/// the only source that knows a JSON string is an instant rather than text.
/// When the field is not declared — a nested relation path, an RLS-composed
/// condition, a library embedder with no schema — the shape of the supplied
/// JSON value is the best available signal.
///
/// For a containment operand (`in` / `nin`) the array's *elements* carry the
/// shape; a mixed array falls back to text, which keeps the comparison
/// well-typed rather than erroring on the first element.
///
/// Both WHERE generators call this, so the parameterised path and the
/// raw-SQL wire path cannot disagree about how a field is typed.
#[must_use]
pub fn operand_type(
    types: Option<&FieldTypeMap>,
    path: &[String],
    value: &serde_json::Value,
) -> ScalarFieldType {
    if let Some(declared) = types.and_then(|t| t.get(path)) {
        return declared;
    }
    match value.as_array() {
        Some(items) => {
            let first = items.first().map_or(ScalarFieldType::Text, value_shape);
            if items.iter().all(|v| value_shape(v) == first) {
                first
            } else {
                ScalarFieldType::Text
            }
        },
        None => value_shape(value),
    }
}

/// Best-effort scalar type for an operand that has no declared type.
///
/// Only the JSON shape is available, so a date is indistinguishable from any
/// other string and compares as text. A declared type always wins over this.
#[must_use]
pub fn value_shape(value: &serde_json::Value) -> ScalarFieldType {
    if value.is_number() {
        ScalarFieldType::Numeric
    } else if value.is_boolean() {
        ScalarFieldType::Boolean
    } else {
        ScalarFieldType::Text
    }
}
