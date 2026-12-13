//! Refuse intermediate schemas that declare something under a key the compiler does not
//! read, and say what to write instead.
//!
//! Every entry in the tables below is a key a **shipped** SDK emits today, for a control
//! that the compiler reads under a different name. Because `IntermediateSchema` uses
//! `#[serde(default)]` with no `deny_unknown_fields`, each one bound to an empty default
//! and the compile reported success:
//!
//! * `#806` — `TypeScript`, Go and Java emit `inject_params`; the compiler read `inject`. Result:
//!   every query and mutation those SDKs produced compiled with **no tenant predicate**, and
//!   `fraiseql compile` printed `✓ Schema compiled successfully`.
//! * `#807` — Go, C# and F# emit `scope`/`scopes`; the Rust authoring SDK emits `requiresScope`;
//!   Java and Elixir emit the plural `requires_scopes`. The compiler reads `requires_scope`.
//!   Result: the compiled field carries `requires_scope: None`, which the runtime field filter
//!   treats as *public and always accessible* — on a column the author explicitly gated and the SDK
//!   validated the grammar of.
//!
//! `#806`'s key half is retired structurally: the intermediate wire key is now
//! `inject_params`, the same name the compiled schema uses, so an SDK author reading a
//! compiled artifact to learn the name gets it right. This guard covers the rest — the
//! spellings that remain wrong, and the old `inject` key — and it **fails the compile**
//! rather than aliasing them. An alias would keep six spellings working and leave the
//! seventh SDK free to invent a seventh; an error tells the author exactly what to write,
//! once.
//!
//! `#890` is the same drift one layer out from security: `return_array` is the
//! `[queries.*]` TOML spelling of the key the JSON/intermediate surface calls
//! `returns_list`. That one no longer silently drops — `deny_unknown_fields` on
//! `IntermediateQuery` has refused it since `#755` — but it is refused with a serde message
//! listing all seventeen valid field names, which never tells an author who wrote the TOML
//! spelling that the two authoring surfaces disagree about one word. This module supplies
//! that sentence; serde supplies the refusal.
//!
//! Scope is deliberately narrow: these specific keys, on these specific structures. The
//! general "no unknown fields anywhere in the compiled-schema seam" invariant is a larger
//! change that belongs with the rest of that class.

use serde_json::Value;

/// Injection keys that do not bind, and the key to use instead.
const DRIFTED_INJECT_KEYS: &[(&str, &str)] = &[("inject", "inject_params")];

/// Operation-shape keys that do not bind, and the key to use instead (`#890`).
///
/// Distinct from the security tables above: a drop here does not open an access hole, it
/// changes the *cardinality* the compiled query advertises. It earns a place in this guard
/// because the failure is the same one — one concept, two authoring spellings — and because
/// the author who hits it is following the other surface's documentation correctly.
const DRIFTED_SHAPE_KEYS: &[(&str, &str)] = &[("return_array", "returns_list")];

/// Field-scope keys that do not bind, and the key to use instead.
const DRIFTED_SCOPE_KEYS: &[&str] = &[
    "scope",
    "scopes",
    "requiresScope",
    "requiresScopes",
    "requires_scopes",
];

/// The key the compiler reads for a field-level scope requirement.
const CANONICAL_SCOPE_KEY: &str = "requires_scope";

/// Reject a raw intermediate schema that declares something under a drifted key.
///
/// Called on the raw JSON *before* deserialization, because after deserialization the
/// evidence is gone: that is the entire defect — the key vanishes into a default and
/// nothing downstream can tell "the author declared no scope" from "the author declared a
/// scope the compiler could not see".
///
/// # Errors
///
/// Returns a message naming the operation or field, the key found, and the key to use.
pub fn reject_drifted_keys(raw: &Value) -> Result<(), String> {
    for collection in ["queries", "mutations"] {
        for operation in raw.get(collection).and_then(Value::as_array).into_iter().flatten() {
            let name = operation.get("name").and_then(Value::as_str).unwrap_or("<unnamed>");
            for (found, canonical) in DRIFTED_INJECT_KEYS {
                if operation.get(*found).is_some() {
                    return Err(format!(
                        "{collection} → '{name}' declares server-side parameter injection under \
                         `{found}`, which the compiler does not read — it would compile to a query \
                         with no injected filter and no diagnostic. Rename it to `{canonical}`. \
                         Values may be either \"jwt:<claim>\" or {{\"source\": \"jwt\", \"claim\": \
                         \"<claim>\"}}."
                    ));
                }
            }
            for (found, canonical) in DRIFTED_SHAPE_KEYS {
                if operation.get(*found).is_some() {
                    return Err(format!(
                        "{collection} → '{name}' declares list-ness under `{found}`, which is the \
                         TOML `[queries.*]` spelling — this authoring surface reads `{canonical}`. \
                         Rename it to `{canonical}`. The two surfaces name one concept two ways; \
                         only `{canonical}` binds here."
                    ));
                }
            }
        }
    }

    for type_def in raw.get("types").and_then(Value::as_array).into_iter().flatten() {
        let type_name = type_def.get("name").and_then(Value::as_str).unwrap_or("<unnamed>");
        for field in type_def.get("fields").and_then(Value::as_array).into_iter().flatten() {
            let field_name = field.get("name").and_then(Value::as_str).unwrap_or("<unnamed>");
            for found in DRIFTED_SCOPE_KEYS {
                if field.get(*found).is_some() {
                    return Err(format!(
                        "field '{type_name}.{field_name}' declares a scope requirement under \
                         `{found}`, which the compiler does not read — the compiled field would \
                         carry no scope at all and the runtime would serve it to callers with no \
                         scopes. Rename it to `{CANONICAL_SCOPE_KEY}` (a single scope string; \
                         multiple required scopes are not supported by the runtime field filter)."
                    ));
                }
            }
        }
    }

    reject_subscription_audience(raw)?;
    reject_removed_grpc_keys(raw)?;
    reject_input_validation_rules(raw)
}

/// Refuse `expose` on a subscription, by name rather than as the `unknown field` its own
/// parse would report: a subscription is a client stream, and no function consumes one.
fn reject_subscription_audience(raw: &Value) -> Result<(), String> {
    let Some(subscription) = raw
        .get("subscriptions")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .find(|subscription| subscription.get("expose").is_some())
    else {
        return Ok(());
    };
    Err(format!(
        "subscriptions → '{}' declares `expose`, which only a query or a mutation takes: a \
         subscription is a client stream, and no function consumes one. Remove it.",
        named(subscription)
    ))
}

/// Refuse a key `grpc_config` no longer takes, by name rather than as the `unknown field`
/// the section's own parse would report.
fn reject_removed_grpc_keys(raw: &Value) -> Result<(), String> {
    let Some(grpc) = raw.get("grpc_config").and_then(Value::as_object) else {
        return Ok(());
    };
    match fraiseql_core::schema::GRPC_REMOVED_KEYS
        .iter()
        .find(|key| grpc.contains_key(**key))
    {
        Some(key) => Err(fraiseql_core::schema::grpc_removed_key_refusal(key)),
        None => Ok(()),
    }
}

/// Refuse `validation_rules` where the compiled schema does not carry them: an `is_input`
/// type's field, or an operation argument.
///
/// An `input_types` field carries its rules, and the schema validator holds each one to
/// what the server enforces. The two other input values have no slot for them, so serde
/// would refuse the key too, but with an `unknown field` that says neither which rule nor
/// where rules are declared instead.
fn reject_input_validation_rules(raw: &Value) -> Result<(), String> {
    for input in raw
        .get("types")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|t| t.get("is_input").and_then(Value::as_bool) == Some(true))
    {
        for field in input.get("fields").and_then(Value::as_array).into_iter().flatten() {
            refuse_rules(
                field,
                &format!("input field '{}.{}'", named(input), named(field)),
                "Rules are declared on a field of an `input_types` entry; declare the type \
                 there instead of in `types` with `is_input`.",
            )?;
        }
    }

    for collection in ["queries", "mutations", "subscriptions"] {
        for operation in raw.get(collection).and_then(Value::as_array).into_iter().flatten() {
            for argument in
                operation.get("arguments").and_then(Value::as_array).into_iter().flatten()
            {
                refuse_rules(
                    argument,
                    &format!("argument '{}({})'", named(operation), named(argument)),
                    "An operation's own argument carries no rules (rules on arguments: #3336); \
                     take the value in an input type, whose fields carry them, or check it in \
                     the SQL function.",
                )?;
            }
        }
    }
    Ok(())
}

fn named(value: &Value) -> &str {
    value.get("name").and_then(Value::as_str).unwrap_or("<unnamed>")
}

fn refuse_rules(value: &Value, site: &str, instead: &str) -> Result<(), String> {
    let Some(rules) = value.get("validation_rules") else {
        return Ok(());
    };
    let names: Vec<String> = rules
        .as_array()
        .into_iter()
        .flatten()
        .map(|rule| match rule.get("type").and_then(Value::as_str) {
            Some(kind) => format!("`{kind}`"),
            None => rule.to_string(),
        })
        .collect();
    let declared = if names.is_empty() {
        "an empty `validation_rules` list".to_string()
    } else {
        format!("`validation_rules` ({})", names.join(", "))
    };
    Err(format!(
        "{site} declares {declared}, which the compiled schema does not carry here. {instead}"
    ))
}

#[cfg(test)]
mod tests;
