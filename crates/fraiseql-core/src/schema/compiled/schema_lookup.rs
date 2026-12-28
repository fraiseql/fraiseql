//! Lookup and indexing methods for [`CompiledSchema`].
//!
//! All `find_*` methods, `build_indexes`, `display_name`, and `operation_count`.

use super::{
    directive::DirectiveDefinition, mutation::MutationDefinition, query::QueryDefinition,
    schema::CompiledSchema,
};
use crate::schema::{
    config_types::NamingConvention,
    graphql_type_defs::{
        EnumDefinition, InputObjectDefinition, InterfaceDefinition, TypeDefinition, UnionDefinition,
    },
    subscription_types::SubscriptionDefinition,
};

impl CompiledSchema {
    /// The relations this schema reads: every type's and every query's `sql_source`,
    /// sorted, once each (#1392: the relations whose `pg_tviews` health is reported).
    #[must_use]
    pub fn read_sources(&self) -> Vec<String> {
        let mut sources: Vec<String> = self
            .types
            .iter()
            .map(|t| t.sql_source.as_str().to_string())
            .chain(self.queries.iter().filter_map(|q| q.sql_source.clone()))
            .filter(|s| !s.is_empty())
            .collect();
        sources.sort();
        sources.dedup();
        sources
    }

    /// Whether an input type of this schema declares a field default, which the reads and
    /// writes ask before walking their arguments for one.
    ///
    /// Computed once per schema value and kept in [`DerivedState`], like
    /// [`declares_enrichment_consumer`](Self::declares_enrichment_consumer): filled on
    /// first use, so a schema that skipped `build_indexes` still answers from its
    /// declarations; a clone starts unfilled, and `build_indexes` clears it.
    ///
    /// [`DerivedState`]: super::DerivedState
    #[must_use]
    pub fn declares_input_defaults(&self) -> bool {
        self.derived.input_defaults.get(|| {
            self.input_types
                .iter()
                .any(|t| t.fields.iter().any(|f| f.default_value.is_some()))
        })
    }

    /// Whether this schema reads the enriched identity at all: whether
    /// [`enriched_fields_read`](Self::enriched_fields_read) is non-empty, through any of
    /// its seven reader kinds.
    ///
    /// Computed once per schema value and kept in [`DerivedState`]: the engine backstop
    /// asks on every request. The value is filled on first use, never set to a default,
    /// so a schema that skipped `build_indexes` still answers from its declarations: a
    /// backstop that switches itself off on a hand-built fixture is worse than none. A
    /// clone starts unfilled, and `build_indexes` clears it, so a schema changed through
    /// either path answers for its new declarations.
    ///
    /// ⚠ This answers "does anything *read* enriched identity", which is **not**
    /// the same question as "must this request resolve". Resolution is enforced by
    /// the transport's producer seam and runs whenever a resolver is configured,
    /// whether or not anything reads the result — making the fail-closed boundary
    /// conditional on a declaration is precisely the silent-skip the design fights.
    /// This is read only by the engine's *backstop*, which asks a narrower question:
    /// "may a principal that never met a resolver execute here".
    ///
    /// [`DerivedState`]: super::DerivedState
    #[must_use]
    pub fn declares_enrichment_consumer(&self) -> bool {
        self.derived
            .enrichment_consumer
            .get(|| self.enriched_field_readers().next().is_some())
    }

    /// Every enriched field this schema reads from the `fraiseql.enriched.*` namespace
    /// (#1989), whichever reader reads it: an `enrichment`-sourced session variable, an
    /// `enrichment` inject param on a query, a mutation, a type or a fact table, a
    /// `[locale]` resolve entry, or a subscription policy's identity field.
    ///
    /// The one list of readers: a `static_enriched` field outside it answers nothing,
    /// and [`declares_enrichment_consumer`](Self::declares_enrichment_consumer) is
    /// whether it is non-empty.
    #[must_use]
    pub fn enriched_fields_read(&self) -> std::collections::BTreeSet<&str> {
        self.enriched_field_readers().collect()
    }

    /// Each enriched field read, once per reader, in declaration order.
    fn enriched_field_readers(&self) -> impl Iterator<Item = &str> {
        use crate::schema::{InjectedParamSource, SessionVariableSource};

        let session_variables =
            self.session_variables
                .variables
                .iter()
                .filter_map(|mapping| match &mapping.source {
                    SessionVariableSource::Enrichment { field } => Some(field.as_str()),
                    _ => None,
                });
        let inject_params = self
            .queries
            .iter()
            .flat_map(|query| query.inject_params.values())
            .chain(self.mutations.iter().flat_map(|mutation| mutation.inject_params.values()))
            .chain(self.types.iter().flat_map(|type_def| type_def.inject_params.values()))
            .chain(self.fact_tables.values().flat_map(|table| table.inject_params.values()))
            .filter_map(|source| match source {
                InjectedParamSource::Enrichment(field) => Some(field.as_str()),
                _ => None,
            });
        let locale = self.locale.iter().flat_map(|locale| locale.enrichment_fields());
        let subscription_policies = self
            .types
            .iter()
            .filter_map(|type_def| type_def.subscription_policy.as_ref())
            .map(|policy| policy.identity_field.as_str());

        session_variables
            .chain(inject_params)
            .chain(locale)
            .chain(subscription_policies)
    }

    /// The role names this schema reads: every name a role gate, a scope grant, a
    /// subscription bypass or the default role compares a principal's roles against.
    ///
    /// A role outside this set grants nothing the schema can see. Identity enrichment
    /// keeps only these names when it contributes roles from an application table, so a
    /// stale or mistyped row is inert rather than an authority no gate mentions.
    #[must_use]
    pub fn role_names_read(&self) -> std::collections::BTreeSet<&str> {
        let security = self.security.as_ref();
        let role_definitions = security
            .into_iter()
            .flat_map(|security| security.role_definitions.iter().map(|role| role.name.as_str()));
        let default_role = security.and_then(|security| security.default_role.as_deref());
        let gates = self
            .queries
            .iter()
            .filter_map(|query| query.requires_role.as_deref())
            .chain(self.mutations.iter().filter_map(|mutation| mutation.requires_role.as_deref()))
            .chain(self.types.iter().filter_map(|type_def| type_def.requires_role.as_deref()));
        let bypass_roles = self
            .types
            .iter()
            .filter_map(|type_def| type_def.subscription_policy.as_ref())
            .flat_map(|policy| policy.bypass_roles.iter().map(String::as_str));
        role_definitions.chain(default_role).chain(gates).chain(bypass_roles).collect()
    }

    /// Build the schema's derived state: O(1) operation lookup indexes, and the
    /// filter/sort input surface `where`/`orderBy` are typed against.
    ///
    /// Called automatically by `from_json()`. Must be called manually after any
    /// direct mutation of `self.queries`, `self.mutations`, or `self.subscriptions`.
    ///
    /// # The derived filter surface
    ///
    /// [`derived_inputs::derive`] emits `{Entity}WhereInput`,
    /// `{Entity}OrderByInput` and their leaf filters; they are appended to
    /// `input_types`/`enums` so introspection, the federation SDL, § 5.8.2 and
    /// the client emitters all read one materialised surface rather than four
    /// re-derivations of it. Nothing is overwritten — a name the author declared
    /// is never derived over — which is also what makes a second call inert.
    ///
    /// They are deliberately *not* part of the compiled artifact. The `where`
    /// and `orderBy` arguments themselves are synthesized at read time from
    /// [`auto_params`](crate::schema::QueryDefinition::auto_params) rather than
    /// stored; their types follow the same rule, so a schema compiled by an
    /// older CLI gains the surface on load and the artifact's content hash does
    /// not move.
    ///
    /// A bare `serde_json::from_str::<CompiledSchema>` skips this, as it always
    /// has for the operation indexes. The consequence is a *degraded* surface,
    /// never a wrong one: `graphql_arguments` types an argument only when the
    /// schema carries the type, so a schema that was never built falls back to
    /// `JSON` rather than naming something undefined. Load through
    /// [`from_json`](Self::from_json) to get the typed surface.
    ///
    /// [`derived_inputs::derive`]: crate::schema::derived_inputs::derive
    pub fn build_indexes(&mut self) {
        self.derived.enrichment_consumer = super::LazyFlag::default();
        self.derived.input_defaults = super::LazyFlag::default();
        self.derived.period_reach = super::LazyNames::default();
        let derived = crate::schema::derived_inputs::derive(self);
        self.input_types.extend(derived.input_types);
        self.enums.extend(derived.enums);
        self.derived.where_relation_fields =
            crate::schema::derived_inputs::relation_field_maps(self);
        // The fact-table roots' surface, on the same terms: a name already present
        // is not derived over, which keeps a second call inert. A declared name that differs
        // from the derived one is refused at load.
        let surface = crate::schema::fact_table_surface::derive(self);
        for input in surface.input_types {
            if self.find_input_type(&input.name).is_none() {
                self.input_types.push(input);
            }
        }
        for enum_def in surface.enums {
            if self.find_enum(&enum_def.name).is_none() {
                self.enums.push(enum_def);
            }
        }
        self.derived.fact_rows = surface.row_types;
        self.derived.fact_roots = surface.roots;
        self.derived.stored_keys =
            super::schema::stored_keys::StoredKeyTable::build(&self.types, &self.naming_acronyms);
        self.index_operations();
    }

    /// Index the queries, mutations and subscriptions by name, for the `find_*` lookups.
    ///
    /// The part of [`build_indexes`](Self::build_indexes) a copy of this schema with
    /// operations removed needs: its positions moved, and nothing else is derived again.
    pub(crate) fn index_operations(&mut self) {
        let camel = matches!(self.naming_convention, NamingConvention::CamelCase);

        self.derived.query_index = self
            .queries
            .iter()
            .enumerate()
            .flat_map(|(i, q)| {
                let mut entries = vec![(q.name.clone(), i)];
                if camel {
                    let converted = crate::utils::casing::to_camel_case(&q.name);
                    if converted != q.name {
                        entries.push((converted, i));
                    }
                }
                entries
            })
            .collect();

        self.derived.mutation_index = self
            .mutations
            .iter()
            .enumerate()
            .flat_map(|(i, m)| {
                let mut entries = vec![(m.name.clone(), i)];
                if camel {
                    let converted = crate::utils::casing::to_camel_case(&m.name);
                    if converted != m.name {
                        entries.push((converted, i));
                    }
                }
                entries
            })
            .collect();

        self.derived.subscription_index = self
            .subscriptions
            .iter()
            .enumerate()
            .flat_map(|(i, s)| {
                let mut entries = vec![(s.name.clone(), i)];
                if camel {
                    let converted = crate::utils::casing::to_camel_case(&s.name);
                    if converted != s.name {
                        entries.push((converted, i));
                    }
                }
                entries
            })
            .collect();
    }

    /// Return the display name for an operation, applying the naming convention.
    ///
    /// When `naming_convention` is `CamelCase`, converts `snake_case` names to
    /// `camelCase` (e.g., `create_dns_server` → `createDnsServer`).
    /// When `Preserve`, returns the name unchanged.
    #[must_use]
    pub fn display_name(&self, name: &str) -> String {
        match self.naming_convention {
            NamingConvention::CamelCase => crate::utils::casing::to_camel_case(name),
            NamingConvention::Preserve => name.to_string(),
        }
    }

    /// Find a type definition by name.
    #[must_use]
    pub fn find_type(&self, name: &str) -> Option<&TypeDefinition> {
        self.types.iter().find(|t| t.name == name)
    }

    /// Whether the named type has any policy-gated field
    /// ([`FieldDefinition::authorize`](crate::schema::FieldDefinition)).
    ///
    /// Used by projection paths that do not (yet) run the dynamic field authorizer
    /// to fail closed conservatively when a gated type could be projected (#423).
    #[must_use]
    pub fn type_has_gated_field(&self, type_name: &str) -> bool {
        self.find_type(type_name).is_some_and(|t| t.fields.iter().any(|f| f.authorize))
    }

    /// Whether any object type in the schema declares a policy-gated field (#423).
    ///
    /// Used by projection paths with a dynamic/unknown result type (Relay `node`,
    /// federation `_entities`) to fail closed when field-level authorization is in
    /// use but cannot yet be enforced on that path.
    #[must_use]
    pub fn has_any_authorize_field(&self) -> bool {
        self.types.iter().any(|t| t.fields.iter().any(|f| f.authorize))
    }

    /// Find an enum definition by name.
    #[must_use]
    pub fn find_enum(&self, name: &str) -> Option<&EnumDefinition> {
        self.enums.iter().find(|e| e.name == name)
    }

    /// Find an input object definition by name.
    #[must_use]
    pub fn find_input_type(&self, name: &str) -> Option<&InputObjectDefinition> {
        self.input_types.iter().find(|i| i.name == name)
    }

    /// Find an interface definition by name.
    #[must_use]
    pub fn find_interface(&self, name: &str) -> Option<&InterfaceDefinition> {
        self.interfaces.iter().find(|i| i.name == name)
    }

    /// Find all types that implement a given interface.
    #[must_use]
    pub fn find_implementors(&self, interface_name: &str) -> Vec<&TypeDefinition> {
        self.types
            .iter()
            .filter(|t| t.implements.contains(&interface_name.to_string()))
            .collect()
    }

    /// Whether the schema publishes the Relay `node(id:)` root: it declares a Relay type or
    /// the `Node` interface. Introspection publishes the field, and the executor answers it,
    /// on this one answer.
    #[must_use]
    pub fn publishes_node(&self) -> bool {
        self.types.iter().any(|t| t.relay) || self.find_interface("Node").is_some()
    }

    /// Whether `type_name` is a Node type, one a `node(id:)` lookup can name: it implements
    /// the `Node` interface.
    #[must_use]
    pub fn is_node_type(&self, type_name: &str) -> bool {
        self.find_type(type_name)
            .is_some_and(|t| t.implements.iter().any(|i| i == "Node"))
    }

    /// Find a union definition by name.
    #[must_use]
    pub fn find_union(&self, name: &str) -> Option<&UnionDefinition> {
        self.unions.iter().find(|u| u.name == name)
    }

    /// The object types a value of the interface or union `name` may be: the interface's
    /// implementors, the union's members. `None` when `name` is neither.
    #[must_use]
    pub fn possible_types(&self, name: &str) -> Option<Vec<&str>> {
        if self.find_interface(name).is_some() {
            return Some(
                self.types
                    .iter()
                    .filter(|t| t.implements.iter().any(|i| i == name))
                    .map(|t| t.name.as_str())
                    .collect(),
            );
        }
        Some(self.find_union(name)?.member_types.iter().map(String::as_str).collect())
    }

    /// Whether a fragment on `condition` applies to a value of the object type `type_name`
    /// (§ 6.3.2, `DoesFragmentTypeApply`): `condition` is that type, or an interface or a
    /// union it is one of the [possible types](Self::possible_types) of.
    #[must_use]
    pub fn fragment_applies(&self, condition: &str, type_name: &str) -> bool {
        condition == type_name
            || self
                .possible_types(condition)
                .is_some_and(|possible| possible.contains(&type_name))
    }

    /// The one type of `possible` whose own view is `view`, if exactly one is: what a row
    /// of `view` that names no `__typename` is.
    #[must_use]
    pub fn type_stored_in<'s>(&self, possible: &[&'s str], view: Option<&str>) -> Option<&'s str> {
        let view = view?;
        let mut stored = possible
            .iter()
            .copied()
            .filter(|t| self.find_type(t).is_some_and(|td| td.sql_source.as_str() == view));
        match (stored.next(), stored.next()) {
            (Some(only), None) => Some(only),
            _ => None,
        }
    }

    /// The types a successful mutation returning `return_type` can produce: the non-error
    /// members of a union, the implementors of an interface, or the type itself.
    ///
    /// The one answer to "what entity does this mutation write" — the mutation runner's
    /// stamp check, the after-mutation dispatcher and the compiler's trigger
    /// cross-reference all read it, so a synthesized error union (`auto_error_union`)
    /// cannot rename the entity for one of them and not the others (#1340).
    #[must_use]
    pub fn success_types(&self, return_type: &str) -> Vec<String> {
        if let Some(union) = self.find_union(return_type) {
            return union
                .member_types
                .iter()
                .filter(|t| self.find_type(t).is_none_or(|td| !td.is_error))
                .cloned()
                .collect();
        }
        if self.find_interface(return_type).is_some() {
            return self
                .types
                .iter()
                .filter(|t| t.implements.iter().any(|i| i == return_type))
                .map(|t| t.name.to_string())
                .collect();
        }
        vec![return_type.to_string()]
    }

    /// Find a query definition by name.
    ///
    /// Uses the O(1) pre-built index when available; falls back to O(n) linear
    /// scan for schemas built directly in tests without calling `build_indexes()`.
    ///
    /// If the exact name is not found, retries with `to_snake_case(name)` to
    /// handle camelCase → `snake_case` normalization (e.g. `dnsServers` →
    /// `dns_servers`). This supports schemas compiled before the SDK camelCase
    /// migration.
    #[must_use]
    pub fn find_query(&self, name: &str) -> Option<&QueryDefinition> {
        if self.derived.query_index.is_empty() && !self.queries.is_empty() {
            self.queries.iter().find(|q| q.name == name).or_else(|| {
                let snake = crate::utils::casing::to_snake_case(name);
                self.queries.iter().find(|q| q.name == snake)
            })
        } else {
            self.derived
                .query_index
                .get(name)
                .or_else(|| {
                    self.derived.query_index.get(&crate::utils::casing::to_snake_case(name))
                })
                .map(|&i| &self.queries[i])
        }
    }

    /// Find a mutation definition by name.
    ///
    /// Uses the O(1) pre-built index when available; falls back to O(n) linear
    /// scan for schemas built directly in tests without calling `build_indexes()`.
    ///
    /// If the exact name is not found, retries with `to_snake_case(name)` to
    /// handle camelCase → `snake_case` normalization. This supports schemas
    /// compiled before the SDK camelCase migration.
    #[must_use]
    pub fn find_mutation(&self, name: &str) -> Option<&MutationDefinition> {
        if self.derived.mutation_index.is_empty() && !self.mutations.is_empty() {
            self.mutations.iter().find(|m| m.name == name).or_else(|| {
                let snake = crate::utils::casing::to_snake_case(name);
                self.mutations.iter().find(|m| m.name == snake)
            })
        } else {
            self.derived
                .mutation_index
                .get(name)
                .or_else(|| {
                    self.derived.mutation_index.get(&crate::utils::casing::to_snake_case(name))
                })
                .map(|&i| &self.mutations[i])
        }
    }

    /// Find a subscription definition by name.
    ///
    /// Uses the O(1) pre-built index when available; falls back to O(n) linear
    /// scan for schemas built directly in tests without calling `build_indexes()`.
    ///
    /// If the exact name is not found, retries with `to_snake_case(name)` to
    /// handle camelCase → `snake_case` normalization. This supports schemas
    /// compiled before the SDK camelCase migration.
    #[must_use]
    pub fn find_subscription(&self, name: &str) -> Option<&SubscriptionDefinition> {
        if self.derived.subscription_index.is_empty() && !self.subscriptions.is_empty() {
            self.subscriptions.iter().find(|s| s.name == name).or_else(|| {
                let snake = crate::utils::casing::to_snake_case(name);
                self.subscriptions.iter().find(|s| s.name == snake)
            })
        } else {
            self.derived
                .subscription_index
                .get(name)
                .or_else(|| {
                    self.derived.subscription_index.get(&crate::utils::casing::to_snake_case(name))
                })
                .map(|&i| &self.subscriptions[i])
        }
    }

    /// Find a custom directive definition by name.
    #[must_use]
    pub fn find_directive(&self, name: &str) -> Option<&DirectiveDefinition> {
        self.directives.iter().find(|d| d.name == name)
    }

    /// Get total number of operations (queries + mutations + subscriptions).
    #[must_use]
    pub const fn operation_count(&self) -> usize {
        self.queries.len() + self.mutations.len() + self.subscriptions.len()
    }
}
