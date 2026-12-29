//! Serialization, deserialization, and integrity checking for [`CompiledSchema`].

use sha2::{Digest, Sha256};
use tracing::{info, warn};

use super::schema::CompiledSchema;
use crate::{
    error::FraiseQLError,
    schema::{SessionVariableMapping, SessionVariableSource},
};

/// The setting namespace the server sets its own session settings in (`fraiseql.locale`,
/// `fraiseql.started_at`), closed to `[[session_variables.variables]]`.
const RESERVED_SETTING_PREFIX: &str = "fraiseql.";

/// Where the header a session variable would read a credential from comes from.
enum CredentialHeader {
    /// A header every deployment reads one from.
    Fixed,
    /// The schema's own `[security.api_keys] header`.
    ApiKeys,
    /// A header the server serving the schema reads one from.
    Server,
}

/// Whether `name` is a custom setting name: two or more `.`-separated parts, each starting
/// with an ASCII letter or `_` and continuing with ASCII letters, digits, `_` or `$`.
/// PostgreSQL's own settings have no `.`; this is the form PostgreSQL itself requires of a
/// custom setting, without the non-ASCII bytes it also accepts.
fn is_custom_setting_name(name: &str) -> bool {
    let mut parts = name.split('.');
    let well_formed = |part: &str| {
        let mut chars = part.chars();
        chars.next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
            && chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$')
    };
    parts.next().is_some_and(well_formed) && {
        let mut rest = parts.peekable();
        rest.peek().is_some() && rest.all(well_formed)
    }
}

/// Recursively sort all JSON object keys to produce a canonical representation.
///
/// This guarantees deterministic serialization regardless of `HashMap` iteration
/// order or `serde_json` feature flags (`preserve_order`). Used by both the CLI
/// (hash embed) and `from_json` (hash verify) to ensure round-trip consistency.
///
/// # Example
///
/// ```
/// use fraiseql_core::schema::canonicalize_json;
///
/// let v: serde_json::Value = serde_json::from_str(r#"{"b":1,"a":2}"#).unwrap();
/// let c = canonicalize_json(&v);
/// assert_eq!(serde_json::to_string(&c).unwrap(), r#"{"a":2,"b":1}"#);
/// ```
#[must_use]
pub fn canonicalize_json(value: &serde_json::Value) -> serde_json::Value {
    match value {
        serde_json::Value::Object(map) => {
            let mut sorted = serde_json::Map::new();
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            for key in keys {
                sorted.insert(key.clone(), canonicalize_json(&map[key]));
            }
            serde_json::Value::Object(sorted)
        },
        serde_json::Value::Array(arr) => {
            serde_json::Value::Array(arr.iter().map(canonicalize_json).collect())
        },
        other => other.clone(),
    }
}

/// The content hash of a compiled schema, as a hex string.
///
/// This is the **one** place the digest is defined. The CLI embeds it, `from_json`
/// re-derives it to verify, [`CompiledSchema::content_hash`] uses it as the cache
/// version, and the integrity test drives it — because three hand-copies of
/// "canonicalize, pretty-print, SHA-256, take 16 bytes" is three chances to
/// disagree, and they did: the integrity test hashed the *uncanonicalized* value
/// and passed only because `serde_json::Map` happened to be a sorted `BTreeMap`
/// in the build it ran in (#899).
///
/// `value` must not contain the `_content_hash` key: a schema cannot hash its own
/// hash.
#[must_use]
pub fn content_hash_of(value: &serde_json::Value) -> String {
    let canonical = canonicalize_json(value);
    // `to_string_pretty` on a canonicalized value cannot fail — every node is a
    // plain JSON value with no non-string map keys.
    let rendered = serde_json::to_string_pretty(&canonical).unwrap_or_default();
    let digest = Sha256::digest(rendered.as_bytes());
    hex::encode(&digest[..16]) // 32 hex chars — sufficient collision resistance
}

impl CompiledSchema {
    /// Deserialize from JSON string.
    ///
    /// This is the primary way to create a schema from any authoring language.
    /// The authoring language emits `schema.json`; `fraiseql-cli compile` produces
    /// `schema.compiled.json`; Rust deserializes and owns the result.
    ///
    /// # Integrity Checking
    ///
    /// `fraiseql-cli compile` embeds a `_content_hash` field (SHA-256 of the compiled JSON
    /// body, first 16 bytes as lowercase hex) in the compiled output. This function
    /// extracts that field, recomputes the hash over the remaining JSON, and compares.
    ///
    /// - `strict_integrity = true`: missing or mismatched hash returns `Err`.
    /// - `strict_integrity = false`: missing hash logs a warning; mismatch logs a warning but
    ///   proceeds (backwards compatibility for schemas compiled without `_content_hash`).
    ///
    /// # Errors
    ///
    /// Returns error if JSON is malformed or doesn't match schema structure.
    ///
    /// # Example
    ///
    /// ```
    /// use fraiseql_core::schema::CompiledSchema;
    ///
    /// let json = r#"{"types": [], "queries": [], "mutations": [], "subscriptions": []}"#;
    /// let schema = CompiledSchema::from_json(json, false).unwrap();
    /// ```
    ///
    /// # The public view
    ///
    /// The schema answered is the [public view](Self::public_view): without the operations
    /// only functions may call, nor what only they reach. Every client transport is served
    /// from it. The function runtime and the tools that work on the whole schema load it
    /// with [`from_json_with_function_operations`](Self::from_json_with_function_operations).
    pub fn from_json(
        json: &str,
        strict_integrity: bool,
    ) -> std::result::Result<Self, FraiseQLError> {
        Ok(Self::from_json_with_function_operations(json, strict_integrity)?.public_view())
    }

    /// [`from_json`](Self::from_json), keeping the operations only functions may call
    /// and what only they reach.
    ///
    /// For the function runtime, and for the tools that work on the whole schema
    /// (compiling, generating views and triggers, diagnosing a deployment). A schema loaded
    /// this way is never served to a client as it is: an executor built on it serves the
    /// public view. `whole_schema_readers_tests::every_read_of_the_whole_schema_is_listed` in
    /// `fraiseql-server` lists every production caller with its reason.
    ///
    /// # Errors
    ///
    /// As [`from_json`](Self::from_json).
    pub fn from_json_with_function_operations(
        json: &str,
        strict_integrity: bool,
    ) -> std::result::Result<Self, FraiseQLError> {
        let serde_err = |e: serde_json::Error| FraiseQLError::Parse {
            message:  format!("Schema JSON parse error: {e}"),
            location: String::new(),
        };
        // Typed deserialization goes through `serde_path_to_error` so a refused
        // schema names the offending section ("security.rate_limiting.…"), not
        // just a line/column into a machine-formatted file — the #778 property,
        // kept now that malformed sections are refused at load (#977).
        let path_err = |e: serde_path_to_error::Error<serde_json::Error>| FraiseQLError::Parse {
            message:  format!("Schema JSON parse error at `{}`: {}", e.path(), e.inner()),
            location: e.path().to_string(),
        };

        let mut value: serde_json::Value = serde_json::from_str(json).map_err(serde_err)?;
        refuse_removed_keys(&value)?;

        let obj = value.as_object_mut().ok_or_else(|| FraiseQLError::Validation {
            message: "Schema JSON must be an object".to_string(),
            path:    None,
        })?;

        // Extract and remove _content_hash
        let expected_hash = if let Some(hash_val) = obj.remove("_content_hash") {
            if let Some(hash_str) = hash_val.as_str() {
                Some(hash_str.to_string())
            } else {
                return Err(FraiseQLError::Validation {
                    message: "_content_hash must be a string".to_string(),
                    path:    None,
                });
            }
        } else if strict_integrity {
            return Err(FraiseQLError::Validation {
                message: "Schema integrity check failed: missing _content_hash field. Enable strict_schema_integrity=false for backwards compatibility.".to_string(),
                path: None,
            });
        } else {
            warn!(
                "Schema integrity check skipped: no _content_hash field present. Consider recompiling with a newer CLI for integrity verification."
            );
            // No hash, parse directly from original
            let de = &mut serde_json::Deserializer::from_str(json);
            let mut schema: Self = serde_path_to_error::deserialize(de).map_err(path_err)?;
            schema.build_indexes();
            schema.finish_load()?;
            return Ok(schema);
        };

        // Canonicalize and serialize deterministically (sorted keys at all levels)
        let computed_hash = content_hash_of(&value);

        if let Some(expected) = expected_hash {
            if expected != computed_hash {
                if strict_integrity {
                    return Err(FraiseQLError::Validation {
                        message: format!(
                            "Schema integrity check failed: hash mismatch (expected {expected}, got {computed_hash})"
                        ),
                        path:    None,
                    });
                }
                warn!(
                    "Schema integrity check: hash mismatch (expected {expected}, got {computed_hash}). Proceeding because strict_integrity is disabled."
                );
            } else {
                info!("Schema integrity verified: hash matches");
            }
        }

        // Now deserialize the schema from the remaining JSON (the parsed value
        // with `_content_hash` already removed).
        let mut schema: Self = serde_path_to_error::deserialize(value).map_err(path_err)?;
        schema.build_indexes();
        schema.finish_load()?;
        Ok(schema)
    }

    /// Normalization every load must perform, and the checks that must hold after it.
    ///
    /// Lives here rather than in `build_indexes` because it can fail, and because
    /// both `from_json` branches must run it — the hashed and the unhashed one. A
    /// normalization step performed on one load path and not its sibling is the
    /// shape that produced #748 and #812 in other subsystems.
    ///
    /// Today it refuses a schema that declares a name twice (#1265), lowers each
    /// type's `requires_role` onto the operations that return it (#677) and refuses a
    /// schema whose role declarations the runtime cannot honour, then refuses one whose
    /// type-level and query-level scoping declarations contradict each other (#1142),
    /// one whose subscription row-visibility policy the delivery path cannot honour
    /// (#596/#1265), one whose subscription filter names an argument it does not
    /// declare (#1262), one declaring `requires_scope` with no role able to grant it
    /// (ruling Y 7), and one declaring a relationship no embed can follow (#1266).
    ///
    /// # Errors
    ///
    /// Returns [`FraiseQLError::Validation`] when a role-gated type is declared in a
    /// shape no execution path can enforce — see
    /// [`CompiledSchema::type_role_violations`] — when a query returns a type scoped by its
    /// own `inject_params` under another scope, see
    /// [`CompiledSchema::type_inject_violations`], when a federation entity's `@key`
    /// cannot be served, see [`CompiledSchema::federation_key_problems`], or when a
    /// relationship names a target, a join column or a list query the embed executor
    /// cannot resolve, see [`CompiledSchema::relationship_violations`].
    /// Every field whose `hierarchy` names no `[hierarchies.<name>]` entry, and every
    /// fact-table filter whose `hierarchy` names none or sits on a column that is not an
    /// ltree path.
    /// Fields whose type names an object, interface or union declared nowhere (#1530).
    ///
    /// The compiler refuses one; a hand-written artifact is held to the same rule, because a
    /// served field of such a type is answered with no value at all.
    fn unresolved_field_type_violations(&self) -> Vec<String> {
        use crate::schema::FieldType;
        let declared: std::collections::HashSet<&str> = self
            .types
            .iter()
            .map(|t| t.name.as_str())
            .chain(self.interfaces.iter().map(|i| i.name.as_str()))
            .chain(self.unions.iter().map(|u| u.name.as_str()))
            .collect();
        let owners = self
            .types
            .iter()
            .map(|t| (t.name.as_str(), &t.fields))
            .chain(self.interfaces.iter().map(|i| (i.name.as_str(), &i.fields)));
        let mut violations = Vec::new();
        for (owner, fields) in owners {
            for field in fields {
                let mut base = &field.field_type;
                while let FieldType::List { item: inner, .. } = base {
                    base = inner;
                }
                let (kind, name) = match base {
                    FieldType::Object(n) => ("object", n),
                    FieldType::Interface(n) => ("interface", n),
                    FieldType::Union(n) => ("union", n),
                    _ => continue,
                };
                if !declared.contains(name.as_str()) {
                    violations.push(format!(
                        "field `{owner}.{}` is typed as the {kind} `{name}`, which is not \
                         declared",
                        field.name
                    ));
                }
            }
        }
        violations
    }

    fn hierarchy_link_violations(&self) -> Vec<String> {
        let declared = self.hierarchies_config.as_ref();
        let mut violations: Vec<String> = self
            .types
            .iter()
            .flat_map(|t| t.fields.iter().map(move |f| (t, f)))
            .filter_map(|(t, f)| {
                let name = f.hierarchy.as_deref()?;
                if declared.is_some_and(|h| h.contains_key(name)) {
                    return None;
                }
                Some(format!(
                    "field `{}.{}` links hierarchy `{name}`, which no `[hierarchies.{name}]` \
                     table declares (table + path_column)",
                    t.name, f.name
                ))
            })
            .collect();
        // A fact table's path column resolves node ids through its hierarchy too (#1498).
        for (table, metadata) in &self.fact_tables {
            for filter in &metadata.denormalized_filters {
                let Some(name) = filter.hierarchy.as_deref() else {
                    continue;
                };
                if filter.sql_type != crate::compiler::fact_table::SqlType::Ltree {
                    violations.push(format!(
                        "fact table filter `{table}.{}` links hierarchy `{name}` but is not an \
                         ltree path column (sql_type {:?})",
                        filter.name, filter.sql_type
                    ));
                } else if !declared.is_some_and(|h| h.contains_key(name)) {
                    violations.push(format!(
                        "fact table filter `{table}.{}` links hierarchy `{name}`, which no \
                         `[hierarchies.{name}]` table declares (table + path_column)",
                        filter.name
                    ));
                }
            }
        }
        violations.sort();
        violations
    }

    /// A localized argument or input field (#1513) is a `String` written as a locale map,
    /// coerced through `[locale]`: on another type, or without `[locale]`, there is nothing to
    /// coerce it with. And the names its input types are published under are the schema's.
    fn localized_input_violations(&self) -> Vec<String> {
        let mut violations = Vec::new();
        let mut check = |at: String, is_string: bool| {
            if !is_string {
                violations.push(format!(
                    "`{at}` is localized but is not a String (a localized input is a String \
                     written as a locale map)"
                ));
            } else if self.locale.is_none() {
                violations.push(format!(
                    "`{at}` is localized, but the schema declares no [locale]: add [locale] to \
                     fraiseql.toml"
                ));
            }
        };
        let operations = self
            .queries
            .iter()
            .map(|q| (q.name.as_str(), &q.arguments))
            .chain(self.mutations.iter().map(|m| (m.name.as_str(), &m.arguments)))
            .chain(self.subscriptions.iter().map(|s| (s.name.as_str(), &s.arguments)));
        for (operation, arguments) in operations {
            for argument in arguments.iter().filter(|a| a.localized) {
                check(
                    format!("{operation}({})", argument.name),
                    matches!(argument.arg_type, crate::schema::FieldType::String),
                );
            }
        }
        for input in &self.input_types {
            for field in input.fields.iter().filter(|f| f.localized) {
                check(
                    format!("{}.{}", input.name, field.name),
                    field.field_type.trim_end_matches('!') == "String",
                );
            }
        }
        if self.has_localized_inputs() {
            for name in [
                crate::schema::LOCALIZED_INPUT_TYPE,
                crate::schema::LOCALIZED_STRING_INPUT_TYPE,
            ] {
                let declared = self.types.iter().any(|t| t.name == name)
                    || self.enums.iter().any(|e| e.name == name)
                    || self.input_types.iter().any(|i| i.name == name)
                    || self.interfaces.iter().any(|i| i.name == name)
                    || self.unions.iter().any(|u| u.name == name);
                if declared {
                    violations.push(format!(
                        "`{name}` is declared, but it is the input type of every localized \
                         argument and input field: rename the type"
                    ));
                }
            }
        }
        violations
    }

    /// The uses of a localized field that have no meaning (#1513): a fact-table measure (a
    /// label is text, and a measure is a number aggregated, #1524) and a federation `@key`
    /// (#1526). A localized dimension groups by its label (#1524), and a subscription filter
    /// compares it (#1525).
    fn localized_use_violations(&self) -> Vec<String> {
        use crate::compiler::fact_table::dimension_key;
        let localized_of = |type_name: &str| -> Vec<&str> {
            self.find_type(type_name).map_or_else(Vec::new, |t| {
                t.fields.iter().filter(|f| f.localized).map(|f| f.name.as_str()).collect()
            })
        };
        let mut violations = Vec::new();
        let mut fact_tables: Vec<_> = self.fact_tables.values().collect();
        fact_tables.sort_by(|a, b| a.table_name.cmp(&b.table_name));
        for ft in fact_tables {
            let Some(type_name) = ft.type_name.as_deref() else {
                continue;
            };
            for field in localized_of(type_name) {
                let key = dimension_key(field);
                if ft.measures.iter().any(|m| dimension_key(&m.name) == key) {
                    violations.push(format!(
                        "fact table `{}` has a measure `{field}`, but `{type_name}.{field}` is \
                         localized: a measure is a number aggregated, and a label is text (group \
                         by it as a dimension instead, #1524)",
                        ft.table_name
                    ));
                }
            }
        }
        if let Some(federation) = &self.federation {
            for entity in &federation.entities {
                let localized = localized_of(&entity.name);
                let keyed = entity.key_fields.iter().flat_map(|k| {
                    k.split(|c: char| !(c.is_alphanumeric() || c == '_')).filter(|t| !t.is_empty())
                });
                for field in keyed.filter(|t| localized.contains(t)) {
                    violations.push(format!(
                        "federation entity `{}` is keyed by `{field}`, which is localized: a \
                         localized field cannot be an `@key` (#1526)",
                        entity.name
                    ));
                }
            }
        }
        violations
    }

    /// Validate `[locale]` and derive its chains; refuse a session variable that would
    /// shadow the setting the server owns (#1512).
    fn validate_locale(&mut self) -> std::result::Result<(), FraiseQLError> {
        if let Some(locale) = self.locale.as_mut() {
            locale.validate()?;
        }
        // #1513: a localized field is a `String` stored as a locale map, resolved through
        // `[locale]`'s chains; on another type, or without `[locale]`, there is nothing to
        // resolve it with.
        let mut localized = Vec::new();
        for type_def in &self.types {
            for field in type_def.fields.iter().filter(|f| f.localized) {
                if !matches!(field.field_type, crate::schema::FieldType::String) {
                    localized.push(format!(
                        "`{}.{}` is localized but is not a String (a localized field is a \
                         String stored as a locale map)",
                        type_def.name, field.name
                    ));
                } else if self.locale.is_none() {
                    localized.push(format!(
                        "`{}.{}` is localized, but the schema declares no [locale]: add \
                         [locale] to fraiseql.toml",
                        type_def.name, field.name
                    ));
                }
                // The translations sibling and its element type are names the schema
                // answers for, so nothing declared may take them.
                let sibling = format!("{}{}", field.name, crate::schema::TRANSLATIONS_SUFFIX);
                if type_def.find_field(&sibling).is_some() {
                    localized.push(format!(
                        "`{}.{sibling}` is declared, but it is the translations sibling of the \
                         localized `{}.{}`: rename the field",
                        type_def.name, type_def.name, field.name
                    ));
                }
            }
        }
        let has_localized = self.types.iter().any(|t| t.fields.iter().any(|f| f.localized));
        let localized_string = crate::schema::LOCALIZED_STRING_TYPE;
        if has_localized
            && (self.types.iter().any(|t| t.name == localized_string)
                || self.enums.iter().any(|e| e.name == localized_string)
                || self.input_types.iter().any(|i| i.name == localized_string)
                || self.interfaces.iter().any(|i| i.name == localized_string)
                || self.unions.iter().any(|u| u.name == localized_string))
        {
            localized.push(format!(
                "`{localized_string}` is declared, but it is the type of every localized \
                 field's translations sibling: rename the type"
            ));
        }
        localized.extend(self.localized_use_violations());
        localized.extend(self.localized_input_violations());
        if !localized.is_empty() {
            return Err(FraiseQLError::Validation {
                message: format!(
                    "localized fields cannot be served:\n  - {}",
                    localized.join("\n  - ")
                ),
                path:    Some("types.fields.localized".to_string()),
            });
        }
        let periods = crate::schema::period::period_violations(&self.types);
        if !periods.is_empty() {
            return Err(FraiseQLError::Validation {
                message: format!(
                    "period flags cannot be computed:\n  - {}",
                    periods.join("\n  - ")
                ),
                path:    Some("types.fields.period".to_string()),
            });
        }
        // A period flag is computed against the read's own `now()`: a cached answer would keep
        // it after the day turns, so a period read is never cached, and a TTL on one would be
        // a number accepted and never applied.
        if let Some(query) = self.queries.iter().find(|q| {
            q.cache_ttl_seconds.is_some()
                && crate::runtime::period::reaches_period(self, &q.return_type)
        }) {
            return Err(FraiseQLError::Validation {
                message: format!(
                    "query `{}` declares `cache_ttl_seconds`, and the `{}` documents it reads \
                     carry period flags, computed when a row is read: a read with period flags \
                     is never cached; remove `cache_ttl_seconds`",
                    query.name, query.return_type
                ),
                path:    Some(format!("queries.{}.cache_ttl_seconds", query.name)),
            });
        }
        // A session variable is set with `set_config(name, value, true)`, which sets any
        // setting, PostgreSQL's own included: `role` would change the role the request runs
        // as. Only a custom setting, `prefix.name`, is one a session variable may set.
        if let Some(mapping) = self
            .session_variables
            .variables
            .iter()
            .find(|m| !is_custom_setting_name(&m.name))
        {
            return Err(FraiseQLError::Validation {
                message: format!(
                    "[[session_variables.variables]] declares `{}`, which is not a custom \
                     setting name: a session variable sets only a custom setting, \
                     `prefix.name` (each part a letter or `_`, then letters, digits, `_` or \
                     `$`), never one of PostgreSQL's own settings",
                    mapping.name
                ),
                path:    Some("session_variables".to_string()),
            });
        }
        // The `fraiseql.` setting namespace is the server's own: `fraiseql.locale` on every
        // read, `fraiseql.started_at` before a mutation. A session variable there would
        // overwrite it, from a header any caller controls. PostgreSQL resolves a setting
        // name case-insensitively, so the comparison is too.
        if let Some(mapping) = self.session_variables.variables.iter().find(|m| {
            m.name
                .get(..RESERVED_SETTING_PREFIX.len())
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case(RESERVED_SETTING_PREFIX))
        }) {
            let advice = if mapping.name.eq_ignore_ascii_case(crate::schema::LOCALE_SESSION_VAR) {
                "; configure the request locale with [locale] instead"
            } else {
                ""
            };
            return Err(FraiseQLError::Validation {
                message: format!(
                    "[[session_variables.variables]] declares `{}`, in the `fraiseql.` \
                     namespace the server sets its own settings in (`fraiseql.locale`, \
                     `fraiseql.started_at`): name it in another namespace{advice}",
                    mapping.name
                ),
                path:    Some("session_variables".to_string()),
            });
        }
        Ok(())
    }

    /// Refuse a `source = "header"` session variable whose header a credential is read
    /// from: a header every deployment reads one from, the header this schema's
    /// `[security.api_keys] header` names (whether or not API keys are enabled), and each of
    /// `served_with`, the headers the server that serves this schema reads one from. The
    /// names are compared case-insensitively.
    ///
    /// A load runs it with no `served_with`: the server a schema boots is configured from
    /// that schema. A tenant's schema is served by a server configured from another, so
    /// registering one runs it again with that server's headers.
    ///
    /// A `header` session variable copies the header's value, as sent, into a setting the
    /// request's SQL can read, and into the record of an async operation. A header a
    /// credential is read from is never such a source.
    ///
    /// # Errors
    ///
    /// [`FraiseQLError::Validation`] naming the variable and the header.
    pub fn validate_session_variables(
        &self,
        served_with: &[&str],
    ) -> std::result::Result<(), FraiseQLError> {
        let Some((mapping, header, origin)) = self.credential_header_variable(served_with) else {
            return Ok(());
        };
        let origin = match origin {
            CredentialHeader::Fixed => "",
            CredentialHeader::ApiKeys => {
                ", which `[security.api_keys] header` names (whether or not API keys are \
                 enabled)"
            },
            CredentialHeader::Server => {
                ", which the server serving this schema reads an API key from (its own \
                 `[security.api_keys] header`)"
            },
        };
        Err(FraiseQLError::Validation {
            message: format!(
                "[[session_variables.variables]] declares `{}` from the header \
                 `{header}`{origin}, a header a credential is read from: a session variable \
                 never takes a credential; read the value through the principal or a claim \
                 (`source = \"jwt\"`) instead",
                mapping.name
            ),
            path:    Some("session_variables".to_string()),
        })
    }

    /// The first `source = "header"` session variable whose header a credential is read
    /// from, compared case-insensitively, and where that header comes from.
    fn credential_header_variable(
        &self,
        served_with: &[&str],
    ) -> Option<(&SessionVariableMapping, &str, CredentialHeader)> {
        // A bearer token, a proxy's credential, the access cookie, the service-account
        // secret.
        const CREDENTIAL_HEADERS: [&str; 4] = [
            "authorization",
            "proxy-authorization",
            "cookie",
            "x-api-key",
        ];
        let api_key_header = self
            .security
            .as_ref()
            .and_then(|security| security.api_keys.as_ref())
            .map(|api_keys| api_keys.header.as_str());
        self.session_variables.variables.iter().find_map(|mapping| {
            let SessionVariableSource::Header { header } = &mapping.source else {
                return None;
            };
            if CREDENTIAL_HEADERS.iter().any(|name| header.eq_ignore_ascii_case(name)) {
                Some((mapping, header.as_str(), CredentialHeader::Fixed))
            } else if api_key_header.is_some_and(|name| header.eq_ignore_ascii_case(name)) {
                Some((mapping, header.as_str(), CredentialHeader::ApiKeys))
            } else if served_with.iter().any(|name| header.eq_ignore_ascii_case(name)) {
                Some((mapping, header.as_str(), CredentialHeader::Server))
            } else {
                None
            }
        })
    }

    fn finish_load(&mut self) -> std::result::Result<(), FraiseQLError> {
        // First: a name declared twice makes every later check ambiguous. `build_indexes`
        // keys by name, so the second definition silently shadows the first and the
        // schema behaves as something nobody wrote (#1265).
        let violations = self.duplicate_name_violations();
        if !violations.is_empty() {
            return Err(FraiseQLError::Validation {
                message: format!(
                    "schema declares a name twice:\n  - {}",
                    violations.join("\n  - ")
                ),
                path:    Some("schema.names".to_string()),
            });
        }
        // A name that is not a GraphQL Name cannot be typed by a client or published as SDL,
        // and a field's name is a JSONB key the SQL is built from.
        let violations = self.name_violations();
        if !violations.is_empty() {
            return Err(FraiseQLError::Validation {
                message: format!(
                    "schema declares names that are not GraphQL Names (§ 2.1.9):\n  - {}",
                    violations.join("\n  - ")
                ),
                path:    Some("schema.names".to_string()),
            });
        }
        // An operation only functions may call has no client surface to declare.
        let contradictions = self.function_only_contradictions();
        if !contradictions.is_empty() {
            return Err(FraiseQLError::Validation {
                message: format!(
                    "an operation with `expose = \"functions\"` is for functions only, so no \
                     client surface may name it; remove the surface or the `expose`:\n  - {}",
                    contradictions.join("\n  - ")
                ),
                path:    Some("expose".to_string()),
            });
        }
        // #1306: a ceiling of 0 refuses every offset page; the compiler refuses it, and a
        // hand-written artifact is held to the same rule.
        if self.validation_config.as_ref().and_then(|v| v.max_offset) == Some(0) {
            return Err(FraiseQLError::Validation {
                message: "`max_offset` of 0 would refuse every offset page; leave it unset for \
                          no ceiling"
                    .to_string(),
                path:    Some("validation_config.max_offset".to_string()),
            });
        }
        // #1459: as `max_offset`, a cell bound of 0 refuses every semi-additive aggregate.
        if self.validation_config.as_ref().and_then(|v| v.max_semi_additive_cells) == Some(0) {
            return Err(FraiseQLError::Validation {
                message: "`max_semi_additive_cells` of 0 would refuse every aggregate over a \
                          semi-additive measure; leave it unset for the default"
                    .to_string(),
                path:    Some("validation_config.max_semi_additive_cells".to_string()),
            });
        }
        // Introspection publishes the rules an input field declares, so each must be one the
        // input walk enforces, on a field it can hold of; the compiler asks the same of the
        // authored schema, and a hand-written artifact is held to it here.
        for input in &self.input_types {
            for field in &input.fields {
                for rule in &field.validation_rules {
                    crate::validation::field_rules::check_declaration(rule, &field.field_type)
                        .map_err(|reason| FraiseQLError::Validation {
                            message: format!(
                                "input field `{}.{}` declares {reason}",
                                input.name, field.name
                            ),
                            path:    Some(format!("input_types.{}.{}", input.name, field.name)),
                        })?;
                }
            }
        }
        // #1512: a tag reaches SQL text, so the compiled `[locale]` is checked again here,
        // where a hand-written artifact passes too, and its chains are derived (never read).
        self.validate_locale()?;
        self.validate_session_variables(&[])?;
        self.propagate_type_roles();
        let violations = self.type_role_violations();
        if !violations.is_empty() {
            return Err(FraiseQLError::Validation {
                message: format!(
                    "type-level `requires_role` cannot be enforced as declared:\n  - {}",
                    violations.join("\n  - ")
                ),
                path:    Some("security.requires_role".to_string()),
            });
        }
        // A declared grain must be one the parser can check requests against.
        let violations: Vec<String> =
            self.fact_tables.values().flat_map(|ft| ft.grain_violations()).collect();
        if !violations.is_empty() {
            return Err(FraiseQLError::Validation {
                message: format!(
                    "a fact table's grain cannot be enforced:\n  - {}",
                    violations.join("\n  - ")
                ),
                path:    Some("fact_tables.grain".to_string()),
            });
        }
        // A linked grain's finer table must be the coarse one at a finer grain.
        let violations = crate::compiler::fact_table::linked_grain_violations(&self.fact_tables);
        if !violations.is_empty() {
            return Err(FraiseQLError::Validation {
                message: format!(
                    "a fact table's linked grain cannot be answered:\n  - {}",
                    violations.join("\n  - ")
                ),
                path:    Some("fact_tables.grain.edges_from".to_string()),
            });
        }
        // #1459: a measure's declared additivity must be one the planner can honour.
        let violations: Vec<String> =
            self.fact_tables.values().flat_map(|ft| ft.additivity_violations()).collect();
        if !violations.is_empty() {
            return Err(FraiseQLError::Validation {
                message: format!(
                    "a measure's additivity cannot be planned:\n  - {}",
                    violations.join("\n  - ")
                ),
                path:    Some("fact_tables.measures.additivity".to_string()),
            });
        }
        // A measure's `column` is interpolated (quoted) into every read of it.
        let violations: Vec<String> = self
            .fact_tables
            .values()
            .flat_map(crate::compiler::fact_table::FactTableMetadata::column_violations)
            .collect();
        if !violations.is_empty() {
            return Err(FraiseQLError::Validation {
                message: format!(
                    "a measure's column is not a SQL column name:\n  - {}",
                    violations.join("\n  - ")
                ),
                path:    Some("fact_tables.measures.column".to_string()),
            });
        }
        // #1530: a field typed as an object no type declares would be served with no value.
        let violations = self.unresolved_field_type_violations();
        if !violations.is_empty() {
            return Err(FraiseQLError::Validation {
                message: format!(
                    "a field's type is declared nowhere:\n  - {}",
                    violations.join("\n  - ")
                ),
                path:    Some("types.fields".to_string()),
            });
        }
        // #1396: a field's `hierarchy` names the table `descendantOfId` / `ancestorOfId`
        // resolve node ids against. One naming nothing would make those operators fail on
        // every request, so the artifact is refused here, where both compile workflows and
        // a hand-edited artifact pass.
        let violations = self.hierarchy_link_violations();
        if !violations.is_empty() {
            return Err(FraiseQLError::Validation {
                message: format!(
                    "a field links a hierarchy that is not declared:\n  - {}",
                    violations.join("\n  - ")
                ),
                path:    Some("hierarchies_config".to_string()),
            });
        }
        let violations = self.type_inject_violations();
        if !violations.is_empty() {
            return Err(FraiseQLError::Validation {
                message: format!(
                    "type-level `inject_params` cannot be enforced as declared:\n  - {}",
                    violations.join("\n  - ")
                ),
                path:    Some("security.inject_params".to_string()),
            });
        }
        // A scoped type inside another type's served document is published to every
        // reader of that document, unless the document is scoped alike and says so.
        let violations = self.embedded_scope_violations();
        if !violations.is_empty() {
            return Err(FraiseQLError::Validation {
                message: format!(
                    "a scoped type is embedded in a served document:\n  - {}",
                    violations.join("\n  - ")
                ),
                path:    Some("types.fields.scoped_like_parent".to_string()),
            });
        }
        // #1159: a query's `orderBy.field` enum lists exactly its sort keys. Derivation never
        // overwrites a name already taken, so an author's type of the same name, or two owners
        // deriving one name, would hand a query someone else's keys: refused, naming it.
        let violations = self.order_by_violations();
        if !violations.is_empty() {
            return Err(FraiseQLError::Validation {
                message: format!(
                    "a query's sort keys cannot be published as derived:\n  - {}",
                    violations.join("\n  - ")
                ),
                path:    Some("queries.orderBy".to_string()),
            });
        }
        // A relay query is answered through the connection generated for its type, so its
        // type is a Relay type.
        let violations = self.relay_query_type_violations();
        if !violations.is_empty() {
            return Err(FraiseQLError::Validation {
                message: format!(
                    "a relay query does not return a Relay type:\n  - {}",
                    violations.join("\n  - ")
                ),
                path:    Some("queries.relay".to_string()),
            });
        }
        // Every cursor a relay query serves carries the value of the column it pages by, so
        // the field that reads that value cannot be restricted.
        let violations = self.relay_cursor_field_violations();
        if !violations.is_empty() {
            return Err(FraiseQLError::Validation {
                message: format!(
                    "a relay query is keyed on a restricted field:\n  - {}",
                    violations.join("\n  - ")
                ),
                path:    Some("queries.relay".to_string()),
            });
        }
        // A capture entry the trigger generator would drop unread, or could not
        // write as a column, is refused where it was declared.
        let violations = self.capture_violations();
        if !violations.is_empty() {
            return Err(FraiseQLError::Validation {
                message: format!(
                    "a capture declaration cannot be generated from:\n  - {}",
                    violations.join("\n  - ")
                ),
                path:    Some("subscriptions_config.capture".to_string()),
            });
        }
        let violations = self.subscription_policy_violations();
        if !violations.is_empty() {
            return Err(FraiseQLError::Validation {
                message: format!(
                    "subscription policies cannot be applied as declared:\n  - {}",
                    violations.join("\n  - ")
                ),
                path:    Some("types.subscription_policy".to_string()),
            });
        }
        let violations = self.subscription_filter_violations();
        if !violations.is_empty() {
            return Err(FraiseQLError::Validation {
                message: format!(
                    "subscription filters cannot be applied as declared:\n  - {}",
                    violations.join("\n  - ")
                ),
                path:    Some("subscriptions.filter".to_string()),
            });
        }
        // The `SortDirection` a list query's `orderBy` publishes holds the six values; before the
        // defaults, whose `ASC` a narrower declaration would refuse without naming why.
        if let Some(violation) = self.sort_direction_violation() {
            return Err(FraiseQLError::Validation {
                message: format!("orderBy cannot be published:\n  - {violation}"),
                path:    Some("enums.SortDirection".to_string()),
            });
        }
        // A default publishes as a GraphQL literal of its type. One with no such
        // literal would be published as absent, which makes an optional field required.
        let violations = self.default_literal_violations();
        if !violations.is_empty() {
            return Err(FraiseQLError::Validation {
                message: format!(
                    "default values have no GraphQL literal of their type; fix each default \
                     and recompile the schema:\n  - {}",
                    violations.join("\n  - ")
                ),
                path:    Some("default_value".to_string()),
            });
        }
        let violations = self.scope_violations();
        if !violations.is_empty() {
            return Err(FraiseQLError::Validation {
                message: format!(
                    "field-level `requires_scope` cannot be enforced as declared:\n  - {}",
                    violations.join("\n  - ")
                ),
                path:    Some("security.requires_scope".to_string()),
            });
        }
        // Every fact table's roots reach it, and no declared query answers to one.
        let violations = self.fact_table_root_violations();
        if !violations.is_empty() {
            return Err(FraiseQLError::Validation {
                message: format!(
                    "fact table roots cannot be reached:\n  - {}",
                    violations.join("\n  - ")
                ),
                path:    Some("fact_tables".to_string()),
            });
        }
        // Each `groupBy` key names one grouping.
        let mut tables: Vec<_> = self.fact_tables.values().collect();
        tables.sort_by(|a, b| a.table_name.cmp(&b.table_name));
        let violations: Vec<String> =
            tables.iter().flat_map(|t| t.group_key_collisions()).collect();
        if !violations.is_empty() {
            return Err(FraiseQLError::Validation {
                message: format!(
                    "fact table groupBy keys have two meanings:\n  - {}",
                    violations.join("\n  - ")
                ),
                path:    Some("fact_tables".to_string()),
            });
        }
        // Each key a fact table's roots publish is a GraphQL name, each row field has one
        // source, and no declared type takes a name the roots publish.
        let violations = self.fact_table_surface_violations(&tables);
        if !violations.is_empty() {
            return Err(FraiseQLError::Validation {
                message: format!(
                    "fact table roots cannot be published:\n  - {}",
                    violations.join("\n  - ")
                ),
                path:    Some("fact_tables".to_string()),
            });
        }
        let violations = self.fact_table_link_violations();
        if !violations.is_empty() {
            return Err(FraiseQLError::Validation {
                message: format!(
                    "fact tables cannot be read as their types:\n  - {}",
                    violations.join("\n  - ")
                ),
                path:    Some("fact_tables.type_name".to_string()),
            });
        }
        // A fact table reads values, not rows: a name inside a type scoped by
        // `inject_params` would serve that type's values to every reader of the table.
        let violations = self.fact_table_scoped_type_violations();
        if !violations.is_empty() {
            return Err(FraiseQLError::Validation {
                message: format!(
                    "fact tables read inside a scoped type:\n  - {}",
                    violations.join("\n  - ")
                ),
                path:    Some("fact_tables.dimensions".to_string()),
            });
        }
        // #1800: a fact table's own `inject_params` filter its roots' rows; a declaration the
        // runtime cannot honour as written never loads.
        let violations = self.fact_table_inject_violations();
        if !violations.is_empty() {
            return Err(FraiseQLError::Validation {
                message: format!(
                    "fact table inject params cannot be enforced as declared:\n  - {}",
                    violations.join("\n  - ")
                ),
                path:    Some("fact_tables.inject_params".to_string()),
            });
        }
        let violations = self.fact_table_mapping_violations();
        if !violations.is_empty() {
            return Err(FraiseQLError::Validation {
                message: format!(
                    "fact table dimensions are declared twice:\n  - {}",
                    violations.join("\n  - ")
                ),
                path:    Some("fact_tables.native_dimension_mapping".to_string()),
            });
        }
        let violations = self.fact_table_mapping_column_violations();
        if !violations.is_empty() {
            return Err(FraiseQLError::Validation {
                message: format!(
                    "fact table dimensions are mapped to undeclared columns:\n  - {}",
                    violations.join("\n  - ")
                ),
                path:    Some("fact_tables.native_dimension_mapping".to_string()),
            });
        }
        let violations = self.fact_table_path_violations();
        if !violations.is_empty() {
            return Err(FraiseQLError::Validation {
                message: format!(
                    "fact table dimension paths cannot be read:\n  - {}",
                    violations.join("\n  - ")
                ),
                path:    Some("fact_tables.dimensions.paths".to_string()),
            });
        }
        let violations = self.federation_key_violations();
        if !violations.is_empty() {
            return Err(FraiseQLError::Validation {
                message: format!(
                    "federation entities cannot be served as declared:\n  - {}",
                    violations.join("\n  - ")
                ),
                path:    Some("federation.entities".to_string()),
            });
        }
        let violations = self.relationship_violations();
        if !violations.is_empty() {
            return Err(FraiseQLError::Validation {
                message: format!(
                    "relationships cannot be followed as declared:\n  - {}",
                    violations.join("\n  - ")
                ),
                path:    Some("types.relationships".to_string()),
            });
        }
        Ok(())
    }

    /// Types whose declared subscription row-visibility policy the delivery path cannot
    /// honour (#596).
    ///
    /// This check lived in `CompiledSchema::validate()`, which had **no caller outside
    /// tests** — so #596's own comment calling it "a load-time error, not a silent
    /// deliver-all at subscribe time" described something that never ran, and
    /// `SubscriptionPolicy::validate` had exactly one caller: the unreachable one
    /// (#1265).
    ///
    /// The compiler checks an authored policy too (`SchemaValidator`); this load-time check
    /// is what a hand-written or post-processed compiled schema still meets.
    /// Every sorting query whose derived `orderBy` item names an enum that is not exactly its
    /// sort keys, or a name another kind of type also takes (#1159). An item type the author
    /// declared is their surface, and not checked. A sort key that cannot be an enum value is
    /// refused earlier, by `name_violations`, as a value of the derived enum.
    fn order_by_violations(&self) -> Vec<String> {
        use crate::schema::derived_inputs::{order_by_type_names, sortable_keys};
        let mut out = Vec::new();
        for query in &self.queries {
            let Some((item, field)) = order_by_type_names(self, query) else {
                continue;
            };
            let derived = self.find_input_type(&item).is_some_and(|input| {
                input.fields.iter().any(|f| f.name == "field" && f.field_type == field)
            });
            if !derived {
                continue;
            }
            let keys =
                sortable_keys(self, &query.return_type, &query.native_columns).unwrap_or_default();
            let listed = self
                .find_enum(&field)
                .map(|e| e.values.iter().map(|v| v.name.as_str()).collect::<Vec<_>>());
            let taken = self.find_type(&field).is_some()
                || self.find_input_type(&field).is_some()
                || self.find_interface(&field).is_some()
                || self.find_union(&field).is_some();
            if taken
                || listed.as_deref()
                    != Some(keys.iter().map(String::as_str).collect::<Vec<_>>().as_slice())
            {
                out.push(format!(
                    "`{}`: its sort keys need the enum `{field}`, and another declaration takes \
                     that name; rename the query or the other type",
                    query.name
                ));
            }
        }
        out
    }

    fn subscription_policy_violations(&self) -> Vec<String> {
        self.types
            .iter()
            .filter_map(|type_def| {
                type_def
                    .subscription_policy
                    .as_ref()
                    .and_then(|policy| policy.validate().err())
                    .map(|e| format!("Type '{}': {e}", type_def.name))
            })
            .collect()
    }

    /// Types, queries, mutations or session variables declared under a name already taken
    /// (#1265).
    ///
    /// `build_indexes` keys each collection by name, so a duplicate does not conflict —
    /// it *shadows*, and the schema serves whichever definition indexed last while the
    /// document plainly contains both. `fraiseql compile` refuses to emit one
    /// (`SchemaValidator::validate` checks the intermediate schema), which leaves the
    /// hand-edited artifact.
    ///
    /// ⚠ `CompiledSchema::validate()` also checked that every query and mutation return
    /// type resolved, and that check is **not** carried over, because it was wrong: it
    /// resolved against `self.types` plus ten builtin scalar names, while the schema
    /// holds `enums`, `interfaces` and `unions` in separate collections. Measured before
    /// its removal, it reported `Query 'orderStatus' references undefined type
    /// 'OrderStatus'` for a valid enum-returning query — so moving it onto this path
    /// would have refused, at boot, every schema with one. Nobody noticed in the years
    /// it existed, because nothing ran it. `SchemaValidator::validate` covers return
    /// types on the compile path, correctly. See
    /// `a_query_returning_an_enum_or_union_still_loads`.
    fn duplicate_name_violations(&self) -> Vec<String> {
        fn duplicates<'a>(kind: &str, names: impl Iterator<Item = &'a str>, out: &mut Vec<String>) {
            let mut seen: std::collections::HashSet<&str> = std::collections::HashSet::new();
            for name in names {
                if !seen.insert(name) {
                    out.push(format!("Duplicate {kind} name: {name}"));
                }
            }
        }

        let mut violations = Vec::new();
        duplicates("type", self.types.iter().map(|t| t.name.as_str()), &mut violations);
        duplicates("query", self.queries.iter().map(|q| q.name.as_str()), &mut violations);
        duplicates("mutation", self.mutations.iter().map(|m| m.name.as_str()), &mut violations);
        // #1580: a stored value is served as the one member stored as it, so two members of
        // an enum cannot share one (a member without a `value` is stored as its name).
        for e in &self.enums {
            let stored: Vec<String> = e.values.iter().map(|v| v.stored().to_string()).collect();
            duplicates(
                &format!("stored value of enum {}", e.name),
                stored.iter().map(String::as_str),
                &mut violations,
            );
        }
        // Session variables are set in declaration order, so a setting declared twice takes
        // the later mapping's value: a `header` mapping after a `jwt` one of the same setting
        // would hand the client the value the token supplies. PostgreSQL resolves a setting
        // name case-insensitively, so the comparison is too.
        let mut settings: std::collections::HashSet<String> = std::collections::HashSet::new();
        for mapping in &self.session_variables.variables {
            if !settings.insert(mapping.name.to_ascii_lowercase()) {
                violations.push(format!(
                    "Duplicate session variable name: {} (setting names are case-insensitive, \
                     and the later declaration would replace the earlier one)",
                    mapping.name
                ));
            }
        }
        violations
    }

    /// Defaults that have no GraphQL literal of their declared type, one entry
    /// per input field (`Input.field`) or argument (`query(arg:)`, `@directive(arg:)`).
    ///
    /// The compiler loads what it writes through this path, so it refuses the same
    /// defaults a server refuses at boot.
    fn default_literal_violations(&self) -> Vec<String> {
        use crate::schema::introspection::{argument_default, input_field_default};

        let inputs = self.input_types.iter().flat_map(|input| {
            input.fields.iter().filter_map(move |f| {
                input_field_default(f, self)
                    .err()
                    .map(|reason| format!("`{}.{}`: {reason}", input.name, f.name))
            })
        });
        let roots = self
            .queries
            .iter()
            .map(|q| (q.name.as_str(), "", &q.arguments))
            .chain(self.mutations.iter().map(|m| (m.name.as_str(), "", &m.arguments)))
            .chain(self.subscriptions.iter().map(|s| (s.name.as_str(), "", &s.arguments)))
            .chain(self.directives.iter().map(|d| (d.name.as_str(), "@", &d.arguments)));
        let args = roots.flat_map(|(owner, sigil, arguments)| {
            arguments.iter().filter_map(move |a| {
                argument_default(a, self)
                    .err()
                    .map(|reason| format!("`{sigil}{owner}({}:)`: {reason}", a.name))
            })
        });
        inputs.chain(args).collect()
    }

    /// Subscriptions whose filter names an argument they do not declare (#1262), or reads a
    /// path that is not a JSON pointer.
    ///
    /// `fraiseql compile` refuses to emit such a document, which leaves the hand-edited
    /// artifact — the case a compile-time check cannot reach, and the reason this is
    /// checked again on the load path every entry point shares.
    fn subscription_filter_violations(&self) -> Vec<String> {
        self.subscriptions
            .iter()
            .filter_map(crate::schema::SubscriptionDefinition::filter_violation)
            .collect()
    }

    /// Serialize to JSON string.
    ///
    /// # Errors
    ///
    /// Returns error if serialization fails (should not happen for valid schema).
    pub fn to_json(&self) -> Result<String, serde_json::Error> {
        serde_json::to_string(self)
    }

    /// Serialize to pretty JSON string (for debugging/config files).
    ///
    /// # Errors
    ///
    /// Returns error if serialization fails.
    pub fn to_json_pretty(&self) -> Result<String, serde_json::Error> {
        serde_json::to_string_pretty(self)
    }

    /// Returns a 32-character hex SHA-256 content hash of this schema's canonical JSON.
    ///
    /// Use as `schema_version` when constructing `CachedDatabaseAdapter` to guarantee
    /// cache invalidation on any schema change, regardless of whether the package
    /// version was bumped.
    ///
    /// Two schemas that differ by even one field will produce different hashes.
    /// The same schema serialised twice always produces the same hash (stable).
    ///
    /// # Panics
    ///
    /// Does not panic — `CompiledSchema` always serialises to valid JSON.
    ///
    /// # Example
    ///
    /// ```
    /// use fraiseql_core::schema::CompiledSchema;
    ///
    /// let schema = CompiledSchema::default();
    /// let hash = schema.content_hash();
    /// assert_eq!(hash.len(), 32); // 16 bytes → 32 hex chars
    /// ```
    #[must_use]
    pub fn content_hash(&self) -> String {
        let json = self.to_json().expect("CompiledSchema always serialises — BUG if this fails");
        let value: serde_json::Value =
            serde_json::from_str(&json).expect("just serialised — always valid JSON");
        content_hash_of(&value)
    }
}

/// Refuse, by name, a key a compiled artifact may still carry but no build reads any more.
///
/// The structs do not deny unknown fields (a hand-written fixture with an extra key must keep
/// loading), so a removed field would otherwise be ignored in silence, and what it configured
/// would quietly not happen.
fn refuse_removed_keys(value: &serde_json::Value) -> std::result::Result<(), FraiseQLError> {
    // `grpc_config` denies unknown fields, so a removed key would be refused anyway, as an
    // unknown field; named, the refusal says what decides the served surface instead.
    if let Some(grpc) = value.get("grpc_config").and_then(serde_json::Value::as_object) {
        if let Some(key) = crate::schema::GRPC_REMOVED_KEYS.iter().find(|k| grpc.contains_key(**k))
        {
            return Err(FraiseQLError::Validation {
                message: crate::schema::grpc_removed_key_refusal(key),
                path:    Some(format!("grpc_config.{key}")),
            });
        }
    }
    // Each key a fact table may no longer carry, and what replaced it. Ignored, either would
    // load and then read something other than what was declared.
    let removed: [(&str, &str); 2] = [
        // #1519: `partial_period` had no producer, could not execute on PostgreSQL and would
        // not recombine its branches. Ignored, the query would run on the coarse table alone.
        (
            "partial_period",
            "which was removed (#1519): it had no producer and could not run on PostgreSQL. \
             Remove the key; the table is read as declared.",
        ),
        // `native_measures` named a measure's column but not its type, so its results
        // were published as `Float`. Ignored, its measures would no longer exist.
        (
            "native_measures",
            "which was removed (#2267): declare each one as a measure, with its `sql_type`, \
             and its column as `measures[].column`, then recompile.",
        ),
    ];
    let tables = value
        .get("fact_tables")
        .and_then(serde_json::Value::as_object)
        .into_iter()
        .flatten();
    for (key, why) in removed {
        let carrying: Vec<&str> = tables
            .clone()
            .filter(|(_, table)| table.get(key).is_some())
            .map(|(name, _)| name.as_str())
            .collect();
        if !carrying.is_empty() {
            return Err(FraiseQLError::Validation {
                message: format!("fact table(s) {} declare `{key}`, {why}", carrying.join(", ")),
                path:    Some(format!("fact_tables.{key}")),
            });
        }
    }
    Ok(())
}
