use std::collections::HashSet;

use anyhow::Result;
use fraiseql_core::{
    schema::{MutationDefinition, MutationOperation},
    utils::config_diagnostic::DiagnosticCode,
};

use super::{DeclaredTypeNames, SchemaConverter, found};
use crate::diagnostic::Diagnostic;

/// The fields a cascade payload has of its own (`cascade_types::cascade_payload_type`).
const PAYLOAD_OWN_FIELDS: [&str; 3] = ["entity", "cascade", "updatedFields"];
use crate::schema::intermediate::IntermediateMutation;

impl SchemaConverter {
    /// Convert `IntermediateMutation` to `MutationDefinition`
    pub(super) fn convert_mutation(
        intermediate: IntermediateMutation,
        declared: &DeclaredTypeNames,
    ) -> Result<MutationDefinition> {
        let mut found = Vec::new();
        found::keep(&mut found, "", Self::refuse_sql_settings_beside_a_function(&intermediate))?;
        let arguments = found::each(
            &mut found,
            "arguments",
            intermediate.arguments.into_iter().enumerate(),
            |a| Self::convert_argument(a, declared),
        )?;

        let arg_names: HashSet<&str> = arguments.iter().map(|a| a.name.as_str()).collect();
        let inject_params = found::keep(
            &mut found,
            "",
            Self::convert_inject_params(&intermediate.name, &arg_names, intermediate.inject, false),
        )?
        .unwrap_or_default();

        let operation = found::keep(
            &mut found,
            "",
            Self::parse_mutation_operation(
                intermediate.operation.as_deref(),
                intermediate.sql_source.as_deref(),
            ),
        )?
        .unwrap_or(MutationOperation::Custom);

        let deprecation = intermediate
            .deprecated
            .map(|d| fraiseql_core::schema::DeprecationInfo { reason: d.reason });

        // Validate invalidates_fact_tables entries as safe SQL identifiers.
        for (index, table) in intermediate.invalidates_fact_tables.iter().enumerate() {
            if !Self::is_safe_sql_identifier(table) {
                found.push(Diagnostic::error(
                    DiagnosticCode::InvalidIdentifier,
                    format!("invalidates_fact_tables[{index}]"),
                    format!(
                        "Mutation '{}': invalidates_fact_tables entry {:?} is not a valid SQL \
                     identifier. Use only letters, digits, and underscores (must start with \
                     a letter or underscore).",
                        intermediate.name, table
                    ),
                ));
            }
        }

        // Validate invalidates_views entries as safe SQL identifiers.
        for (index, view) in intermediate.invalidates_views.iter().enumerate() {
            if !Self::is_safe_sql_identifier(view) {
                found.push(Diagnostic::error(
                    DiagnosticCode::InvalidIdentifier,
                    format!("invalidates_views[{index}]"),
                    format!(
                        "Mutation '{}': invalidates_views entry {:?} is not a valid SQL \
                     identifier. Use only letters, digits, and underscores (must start with \
                     a letter or underscore).",
                        intermediate.name, view
                    ),
                ));
            }
        }

        // #846: see the query converter — one shared helper, validating loudly.
        let (rest_path, rest_method) = found::keep(
            &mut found,
            "",
            Self::convert_rest_annotation("Mutation", &intermediate.name, intermediate.rest),
        )?
        .unwrap_or_default();

        let requires_actor = found::keep(
            &mut found,
            "",
            super::parse_requires_actor(
                "Mutation",
                &intermediate.name,
                &intermediate.requires_actor,
            ),
        )?
        .unwrap_or_default();

        // #1391: pg_tviews' affected set is merged into a cascade; without one there is
        // nothing to merge it into.
        if !intermediate.cascade_source.is_function() && !intermediate.cascade {
            found.push(Diagnostic::error(
                DiagnosticCode::InvalidValue,
                "cascade_source",
                format!(
                    "Mutation `{}`: cascade_source = \"pg_tviews\" merges pg_tviews' affected set \
                 into the mutation's cascade, and this mutation has none; declare it `cascade = \
                 true`, or drop cascade_source",
                    intermediate.name
                ),
            ));
        }

        let success_fields = found::keep(
            &mut found,
            "",
            Self::convert_success_fields(
                &intermediate.name,
                intermediate.cascade,
                intermediate.success_fields,
                declared,
            ),
        )?
        .unwrap_or_default();
        found::unless_found(found)?;

        Ok(MutationDefinition {
            name: intermediate.name,
            return_type: intermediate.return_type,
            arguments,
            description: intermediate.description,
            operation,
            deprecation,
            sql_source: intermediate.sql_source,
            function: intermediate.function,
            inject_params,
            invalidates_fact_tables: intermediate.invalidates_fact_tables,
            invalidates_views: intermediate.invalidates_views,
            rest_path,
            rest_method,
            upsert_function: None,
            requires_role: intermediate.requires_role,
            expose: intermediate.expose,
            requires_actor,
            changelog: intermediate.changelog,
            input_style: intermediate.input_style,
            changelog_pre_image: intermediate.changelog_pre_image,
            cascade: intermediate.cascade,
            retry_on_abort: intermediate.retry_on_abort,
            success_fields,
            cascade_source: intermediate.cascade_source,
        })
    }

    /// Refuse a mutation answered by a function that also declares a setting of a SQL
    /// write: nothing would apply it, so it would read as configured.
    fn refuse_sql_settings_beside_a_function(mutation: &IntermediateMutation) -> Result<()> {
        let Some(function) = mutation.function.as_deref() else {
            return Ok(());
        };
        let declared = [
            ("sql_source", mutation.sql_source.is_some()),
            ("operation", mutation.operation.is_some()),
            ("inject_params", !mutation.inject.is_empty()),
            ("invalidates_fact_tables", !mutation.invalidates_fact_tables.is_empty()),
            ("invalidates_views", !mutation.invalidates_views.is_empty()),
            ("changelog_pre_image", mutation.changelog_pre_image),
            ("cascade", mutation.cascade),
            ("success_fields", !mutation.success_fields.is_empty()),
            ("rest", mutation.rest.is_some()),
        ];
        let mut found = Vec::new();
        for (setting, _) in declared.iter().filter(|(_, set)| *set) {
            found.push(Diagnostic::error(DiagnosticCode::SchemaConflict, *setting, format!("Mutation `{}`: `{setting}` cannot be declared beside `function = \"{function}\"`. \
                 The function answers the mutation and writes through `fraiseql_query`, so no SQL \
                 function of this mutation runs for the setting to apply to: each mutation the \
                 function calls carries its own",
                mutation.name)));
        }
        found::unless_found(found)
    }

    /// Convert a mutation's `success_fields` (#1397), refusing any the cascade payload
    /// could not carry: on a mutation with no payload (not `cascade`), under a name the
    /// payload already has or that is declared twice, or of a type that is not a leaf.
    fn convert_success_fields(
        mutation: &str,
        cascade: bool,
        fields: Vec<crate::schema::intermediate::IntermediateField>,
        declared: &DeclaredTypeNames,
    ) -> Result<Vec<fraiseql_core::schema::FieldDefinition>> {
        if fields.is_empty() {
            return Ok(Vec::new());
        }
        if !cascade {
            return Err(found::refusal(
                DiagnosticCode::SchemaConflict,
                "success_fields",
                format!(
                    "Mutation `{mutation}`: success_fields are served on the cascade payload, and \
                 this mutation has none; declare it `cascade = true`, or drop success_fields"
                ),
            ));
        }
        let mut found = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        let mut converted = Vec::with_capacity(fields.len());
        for (index, field) in fields.into_iter().enumerate() {
            let name = field.name.clone();
            if PAYLOAD_OWN_FIELDS.contains(&name.as_str()) || name.starts_with("__") {
                found.push(Diagnostic::error(
                    DiagnosticCode::DuplicateName,
                    format!("success_fields[{index}].name"),
                    format!(
                        "Mutation `{mutation}`: success_fields `{name}` is a name the payload \
                     already has (`entity`, `cascade`, `updatedFields`, `__typename`)"
                    ),
                ));
            }
            if !seen.insert(name.clone()) {
                found.push(Diagnostic::error(
                    DiagnosticCode::DuplicateName,
                    format!("success_fields[{index}].name"),
                    format!("Mutation `{mutation}`: success_fields declares `{name}` twice"),
                ));
            }
            let Some(definition) = found::keep(
                &mut found,
                &format!("success_fields[{index}]"),
                Self::convert_field(field, declared),
            )?
            else {
                continue;
            };
            let leaf = definition.field_type.is_scalar()
                || matches!(definition.field_type, fraiseql_core::schema::FieldType::Enum(_));
            if !leaf {
                found.push(Diagnostic::error(
                    DiagnosticCode::InvalidValue,
                    format!("success_fields[{index}]"),
                    format!(
                        "Mutation `{mutation}`: success_fields `{name}` is a {}, not a scalar or \
                     an enum: a success field is one value the function computes",
                        definition.field_type
                    ),
                ));
            }
            converted.push(definition);
        }
        found::unless_found(found)?;
        Ok(converted)
    }

    /// Parse mutation operation from string
    ///
    /// Converts intermediate format operation string to `MutationOperation` enum.
    ///
    /// # The verb is matched case-insensitively
    ///
    /// Every authoring surface in this repository spells it lowercase — `docs/authoring.md`,
    /// `docs/architecture/intermediate-schema.md`, the Python SDK's
    /// `@fraiseql.mutation(operation="insert")`, the PHP `MutationBuilder`'s own class
    /// docblock, the Java `OperationBuilder` — while this function accepted only uppercase.
    /// A developer following the project's own documentation got
    /// `Error: Unknown mutation operation: insert` and no indication that the *case* was
    /// the problem. Uppercasing eleven SDKs and every doc would have been the larger
    /// breaking change and would have invalidated schemas already written.
    ///
    /// The verb set stays closed: an unrecognized word is still a hard error, because a
    /// mutation whose DML verb the compiler could not read must not silently become
    /// `Custom` and skip the write path's `INSERT`/`UPDATE`/`DELETE` handling.
    pub(super) fn parse_mutation_operation(
        operation: Option<&str>,
        sql_source: Option<&str>,
    ) -> Result<MutationOperation> {
        // Compared uppercase so the arms below read as the canonical spelling.
        let normalized = operation.map(str::to_uppercase);
        match normalized.as_deref() {
            Some("CREATE" | "INSERT") => {
                // Extract table name from sql_source or use empty for Custom
                let table = sql_source.map_or_default(std::string::ToString::to_string);
                Ok(MutationOperation::Insert { table })
            },
            Some("UPDATE") => {
                let table = sql_source.map_or_default(std::string::ToString::to_string);
                Ok(MutationOperation::Update { table })
            },
            Some("DELETE") => {
                let table = sql_source.map_or_default(std::string::ToString::to_string);
                Ok(MutationOperation::Delete { table })
            },
            Some("CUSTOM") | None => Ok(MutationOperation::Custom),
            // Echo what the author wrote, not the uppercased form — reporting `UPSERT`
            // for an authored `upsert` reads as if the compiler mangled the input, and
            // sends the reader looking for a casing bug that is not there.
            Some(_) => {
                let authored = operation.unwrap_or_default();
                Err(found::refusal(
                    DiagnosticCode::InvalidValue,
                    "operation",
                    format!(
                        "Unknown mutation operation: {authored}. Expected one of CREATE, INSERT, \
                     UPDATE, DELETE or CUSTOM (any case)."
                    ),
                ))
            },
        }
    }
}
