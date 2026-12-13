//! Period flags of documents read whole.
//!
//! A read that projects in SQL computes each flag there, against the statement's `now()`
//! (`fraiseql_db::PeriodRead`). A read that takes its documents whole and shapes them after
//! the fetch computes them here, from one instant the database gives ([`database_now`]),
//! with the bundled time-zone database: [`stamp`] writes each flag into the stored document,
//! at every depth, before the walk that shapes it reads them. The rules are the SQL's, and
//! a parity suite holds the two to them.
//!
//! The two read a zone name from their own time-zone databases: `PostgreSQL`'s and the one
//! bundled here. They agree on every zone the IANA database names; a spelling only one of
//! them knows (a `POSIX` rule, an abbreviation, a zone retired or added in one release and
//! not the other) can read on one path and fail on the other.

use fraiseql_db::{PeriodKind, PeriodRead};
use fraiseql_time::jiff::{Timestamp, civil::Date, tz};
use serde_json::{Map, Value as JsonValue};

use crate::{
    db::traits::DatabaseAdapter,
    error::{FraiseQLError, Result},
    schema::{CompiledSchema, FieldType, PeriodFlag, PeriodFlagKind},
    utils::casing::to_snake_case,
};

/// SQLSTATE `invalid_parameter_value`, what `PostgreSQL` raises for a zone it does not know.
const UNKNOWN_ZONE: &str = "22023";

/// SQLSTATE `invalid_datetime_format`, what a stored date that is not a date raises.
const NOT_A_DATE: &str = "22007";

/// The flag `period` declares, read in SQL from the object at the projection's path.
///
/// # Errors
///
/// As [`PeriodRead::new`]: a key or a default zone a loaded schema could not hold.
pub fn period_read(period: &PeriodFlag) -> Result<PeriodRead> {
    let key = |name: &str| to_snake_case(name);
    let kind = match period.flag {
        PeriodFlagKind::Current => PeriodKind::Current,
        PeriodFlagKind::Past => PeriodKind::Past,
        PeriodFlagKind::Future => PeriodKind::Future,
    };
    PeriodRead::new(
        kind,
        &key(&period.start),
        period.end.as_deref().map(key).as_deref(),
        period.zone.as_deref().map(key).as_deref(),
        period.exclude_when.as_deref().map(key).as_deref(),
        &period.default_zone,
    )
}

/// The database's `now()`, the instant a read that shapes documents after the fetch
/// computes their flags against.
///
/// # Errors
///
/// The adapter's, and `FraiseQLError::Database` for an answer that is not an instant.
pub async fn database_now<A: DatabaseAdapter + ?Sized>(adapter: &A) -> Result<Timestamp> {
    let rows = adapter
        .execute_raw_query("SELECT (extract(epoch FROM now()) * 1000000)::bigint AS now_us")
        .await?;
    rows.first()
        .and_then(|row| row.get("now_us"))
        .and_then(JsonValue::as_i64)
        .and_then(|us| Timestamp::from_microsecond(us).ok())
        .ok_or_else(|| FraiseQLError::Database {
            message:    "the database's now() did not read as an instant".to_string(),
            sql_state:  None,
            constraint: None,
        })
}

/// Whether any type of `schema` declares a period: a type that declares one reaches it.
#[must_use]
pub fn declares_periods(schema: &CompiledSchema) -> bool {
    !reaching(schema).is_empty()
}

/// The database's `now()` when `schema` declares a period, for a read whose documents can
/// be of any of its types; `None`, and no clock read, when it declares none.
///
/// # Errors
///
/// As [`database_now`].
pub async fn clock_if_declared<A: DatabaseAdapter + ?Sized>(
    adapter: &A,
    schema: &CompiledSchema,
) -> Result<Option<Timestamp>> {
    if declares_periods(schema) {
        Ok(Some(database_now(adapter).await?))
    } else {
        Ok(None)
    }
}

/// Whether a document of `type_name` can hold a period flag, at any depth.
///
/// A lookup: the walk over the schema runs once, on the first call, for every type,
/// interface and union it names.
#[must_use]
pub fn reaches_period(schema: &CompiledSchema, type_name: &str) -> bool {
    reaching(schema).contains(type_name)
}

/// The names of `schema` whose documents can hold a period flag, walked on first read.
fn reaching(schema: &CompiledSchema) -> &std::collections::HashSet<String> {
    schema.derived.period_reach.get(|| {
        let names = schema.types.iter().map(|t| t.name.as_str());
        let names = names.chain(schema.interfaces.iter().map(|i| i.name.as_str()));
        let names = names.chain(schema.unions.iter().map(|u| u.name.as_str()));
        names
            .filter(|name| reaches(schema, name, &mut Vec::new()))
            .map(str::to_string)
            .collect()
    })
}

fn reaches<'s>(schema: &'s CompiledSchema, type_name: &'s str, seen: &mut Vec<&'s str>) -> bool {
    if seen.contains(&type_name) {
        return false;
    }
    seen.push(type_name);
    let members: Vec<&str> = schema
        .possible_types(type_name)
        .map_or_else(|| vec![type_name], |members| members.into_iter().collect());
    members.into_iter().any(|member| {
        schema.find_type(member).is_some_and(|td| {
            td.fields.iter().any(|f| {
                f.period.is_some()
                    || object_type(&f.field_type).is_some_and(|child| reaches(schema, child, seen))
            })
        })
    })
}

/// The first period flag `fields`, a selection on `type_name`, selects at any depth, as
/// `(type, field, period)`: what a read that cannot compute the flags refuses by name.
#[must_use]
pub fn selected_flag(
    schema: &CompiledSchema,
    type_name: &str,
    fields: &[crate::graphql::FieldSelection],
) -> Option<(String, String, String)> {
    fields.iter().find_map(|sel| {
        if let Some(member) = sel.name.strip_prefix("...on ") {
            return selected_flag(schema, member.trim(), &sel.nested_fields);
        }
        let members: Vec<&str> = schema
            .possible_types(type_name)
            .map_or_else(|| vec![type_name], |members| members.into_iter().collect());
        members.into_iter().find_map(|member| {
            let td = schema.find_type(member)?;
            let field = td.find_field(&sel.name)?;
            if let Some(period) = &field.period {
                return Some((td.name.to_string(), field.name.to_string(), period.name.clone()));
            }
            selected_flag(schema, object_type(&field.field_type)?, &sel.nested_fields)
        })
    })
}

/// The first period flag `filter`, a client's `where` on `type_name`, compares, as
/// `(type, field, period)`, through `_and`, `_or`, `_not` and nested relations.
#[must_use]
pub fn filtered_flag(
    schema: &CompiledSchema,
    type_name: &str,
    filter: &JsonValue,
) -> Option<(String, String, String)> {
    let JsonValue::Object(object) = filter else {
        return None;
    };
    object.iter().find_map(|(key, value)| match key.as_str() {
        "_and" | "_or" => {
            value.as_array()?.iter().find_map(|item| filtered_flag(schema, type_name, item))
        },
        "_not" => filtered_flag(schema, type_name, value),
        _ => {
            let td = schema.find_type(type_name)?;
            let field = td.find_field(key)?;
            if let Some(period) = &field.period {
                return Some((td.name.to_string(), field.name.to_string(), period.name.clone()));
            }
            filtered_flag(schema, object_type(&field.field_type)?, value)
        },
    })
}

/// The object, union or interface type a field of `field_type` holds, itself or as a
/// list's elements.
fn object_type(field_type: &FieldType) -> Option<&str> {
    let inner = field_type.inner_type().unwrap_or(field_type);
    if inner.is_scalar() {
        None
    } else {
        inner.type_name()
    }
}

/// Write each period flag of `document`, a stored `type_name`, into it, at every depth,
/// computed against `now`: under the flag's stored key, which a stored key of the same
/// name gives way to.
///
/// # Errors
///
/// `FraiseQLError::Database`, SQLSTATE `22023`, naming the period, its zone key and the
/// zone, for an object whose zone the time-zone database does not know; SQLSTATE `22007`
/// for a bound that is not a date.
pub fn stamp(
    document: &mut JsonValue,
    type_name: &str,
    schema: &CompiledSchema,
    now: Timestamp,
) -> Result<()> {
    match document {
        JsonValue::Array(items) => {
            for item in items {
                stamp(item, type_name, schema, now)?;
            }
            Ok(())
        },
        JsonValue::Object(object) => {
            let type_name =
                crate::runtime::named_member(object, type_name, schema).unwrap_or(type_name);
            let Some(type_def) = schema.find_type(type_name) else {
                return Ok(());
            };
            for field in &type_def.fields {
                if let Some(period) = &field.period {
                    let value = flag(period, object, now)?;
                    object.insert(to_snake_case(field.name.as_str()), JsonValue::Bool(value));
                } else if let Some(child) = object_type(&field.field_type) {
                    let (snake, camel) = crate::runtime::stored_key_candidates(field.name.as_str());
                    let key = if object.contains_key(&snake) {
                        Some(snake)
                    } else {
                        camel.filter(|c| object.contains_key(c))
                    };
                    if let Some(value) = key.and_then(|k| object.get_mut(&k)) {
                        stamp(value, child, schema, now)?;
                    }
                }
            }
            Ok(())
        },
        _ => Ok(()),
    }
}

/// Stamp the period flags of `rows`, stored `type_name`s read whole, against the database's
/// `now()`: nothing, not even the clock read, when `type_name` holds no period at any depth.
///
/// # Errors
///
/// As [`database_now`] and [`stamp`].
pub async fn stamp_rows<A: DatabaseAdapter + ?Sized>(
    adapter: &A,
    schema: &CompiledSchema,
    type_name: &str,
    rows: &mut [crate::db::JsonbValue],
) -> Result<()> {
    if rows.is_empty() || !reaches_period(schema, type_name) {
        return Ok(());
    }
    let now = database_now(adapter).await?;
    for row in rows {
        stamp(&mut row.data, type_name, schema, now)?;
    }
    Ok(())
}

/// [`stamp_rows`] on rows the row cache may share: they are copied for this read only
/// when `type_name` reaches a period, never on a read with no flag to compute.
///
/// # Errors
///
/// As [`stamp_rows`].
pub async fn stamp_shared_rows<A: DatabaseAdapter + ?Sized>(
    adapter: &A,
    schema: &CompiledSchema,
    type_name: &str,
    rows: &mut std::sync::Arc<Vec<crate::db::JsonbValue>>,
) -> Result<()> {
    if rows.is_empty() || !reaches_period(schema, type_name) {
        return Ok(());
    }
    stamp_rows(adapter, schema, type_name, std::sync::Arc::make_mut(rows).as_mut_slice()).await
}

/// The value of `name`'s stored key in `object`.
fn stored<'a>(object: &'a Map<String, JsonValue>, name: &str) -> Option<&'a JsonValue> {
    let (snake, camel) = crate::runtime::stored_key_candidates(name);
    object.get(&snake).or_else(|| camel.and_then(|c| object.get(&c)))
}

/// `period`'s flag of `object`, against `now` in the object's zone.
///
/// # Errors
///
/// As [`stamp`].
pub fn flag(period: &PeriodFlag, object: &Map<String, JsonValue>, now: Timestamp) -> Result<bool> {
    let zone = match period.zone.as_deref().and_then(|key| stored(object, key)) {
        None | Some(JsonValue::Null) => period.default_zone.as_str(),
        Some(JsonValue::String(zone)) => zone.as_str(),
        Some(other) => return Err(unknown_zone(period, &other.to_string())),
    };
    let zone = tz::db().get(zone).map_err(|_| unknown_zone(period, zone))?;
    let today = now.to_zoned(zone).date();
    let date = |key: &str| -> Result<Option<Date>> {
        match stored(object, key) {
            None | Some(JsonValue::Null) => Ok(None),
            Some(JsonValue::String(text)) => {
                text.parse::<Date>().map(Some).map_err(|_| not_a_date(period, key, text))
            },
            Some(other) => Err(not_a_date(period, key, &other.to_string())),
        }
    };
    let start = date(&period.start)?;
    let end = match period.end.as_deref() {
        Some(key) => date(key)?,
        None => None,
    };
    Ok(match period.flag {
        PeriodFlagKind::Current => {
            let excluded = period
                .exclude_when
                .as_deref()
                .and_then(|key| stored(object, key))
                .is_some_and(|value| *value == JsonValue::Bool(true));
            start.is_some_and(|s| s <= today) && end.is_none_or(|e| e >= today) && !excluded
        },
        PeriodFlagKind::Past => end.is_some_and(|e| e < today),
        PeriodFlagKind::Future => start.is_some_and(|s| s > today),
    })
}

fn unknown_zone(period: &PeriodFlag, zone: &str) -> FraiseQLError {
    FraiseQLError::Database {
        message:    format!(
            "period `{}`: its zone key `{}` holds `{zone}`, which is not a time zone the \
             time-zone database knows",
            period.name,
            period.zone.as_deref().unwrap_or_default(),
        ),
        sql_state:  Some(UNKNOWN_ZONE.to_string()),
        constraint: None,
    }
}

fn not_a_date(period: &PeriodFlag, key: &str, value: &str) -> FraiseQLError {
    FraiseQLError::Database {
        message:    format!(
            "period `{}`: its key `{key}` holds `{value}`, which is not a date",
            period.name
        ),
        sql_state:  Some(NOT_A_DATE.to_string()),
        constraint: None,
    }
}

/// `error`, from a read whose SQL computes the flags of `type_name`'s periods, naming the
/// periods that read a zone when it is the database's refusal of a zone. Any other error
/// is returned as it is.
#[must_use]
pub fn name_the_zone_key(
    error: FraiseQLError,
    schema: &CompiledSchema,
    type_name: &str,
) -> FraiseQLError {
    let FraiseQLError::Database {
        message, sql_state, ..
    } = &error
    else {
        return error;
    };
    if sql_state.as_deref() != Some(UNKNOWN_ZONE) {
        return error;
    }
    let Some(zone) = message
        .split_once("time zone \"")
        .and_then(|(_, rest)| rest.split_once('"'))
        .map(|(zone, _)| zone.to_string())
    else {
        return error;
    };
    let mut keyed = Vec::new();
    collect_zone_keys(schema, type_name, &mut Vec::new(), &mut keyed);
    if keyed.is_empty() {
        return error;
    }
    FraiseQLError::Database {
        message:    format!(
            "a row's zone `{zone}` is not a time zone the database knows; it is read by {}",
            keyed.join(", ")
        ),
        sql_state:  Some(UNKNOWN_ZONE.to_string()),
        constraint: None,
    }
}

/// Each period a document of `type_name` holds, at any depth, that reads a zone from a
/// key, as the period's name and its zone key.
fn collect_zone_keys<'s>(
    schema: &'s CompiledSchema,
    type_name: &'s str,
    seen: &mut Vec<&'s str>,
    out: &mut Vec<String>,
) {
    if seen.contains(&type_name) {
        return;
    }
    seen.push(type_name);
    let members: Vec<&str> = schema
        .possible_types(type_name)
        .map_or_else(|| vec![type_name], |members| members.into_iter().collect());
    for member in members {
        let Some(td) = schema.find_type(member) else {
            continue;
        };
        for field in &td.fields {
            if let Some(period) = &field.period {
                if let Some(key) = period.zone.as_deref() {
                    let named = format!("period `{}`'s zone key `{key}`", period.name);
                    if !out.contains(&named) {
                        out.push(named);
                    }
                }
            } else if let Some(child) = object_type(&field.field_type) {
                collect_zone_keys(schema, child, seen, out);
            }
        }
    }
}
