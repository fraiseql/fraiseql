//! Read-time period flags: `isCurrent`, `isPast` and `isFuture`, computed when a row
//! is read, against "today" in the **row's** time zone.
//!
//! A period is a start date, an end date (or none) and the zone of the row's owner, all
//! stored keys of the row's document. The flags are never stored: a stored flag goes stale
//! the moment the day turns, though no row changed. With `today` the date of the read's
//! `now()` in the row's zone, inclusive at both ends:
//!
//! - current: `start <= today AND (end IS NULL OR end >= today)`, and not when the exclusion key is
//!   `true`;
//! - past: `end < today`;
//! - future: `start > today`.
//!
//! The exclusion affects the current flag only: an excluded period is not current, and is
//! past or future exactly as its dates say.
//!
//! Each flag is a `Boolean!` field of the type carrying its [`PeriodFlag`]: the whole
//! declaration, so a reader at any depth of a document has what it needs without looking
//! the period up. The checks a schema must pass are [`period_violations`].

use serde::{Deserialize, Serialize};

use super::{FieldDefinition, FieldType, TypeDefinition};

/// `[periods]`: the project's settings for every period it declares.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PeriodsConfig {
    /// The time zone a row with no zone of its own is read in, as the time-zone database
    /// names it (`"Europe/Paris"`, `"UTC"`). Required once any type declares a period.
    pub default_zone: String,
}

/// Which of a period's flags a field is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PeriodFlagKind {
    /// The period includes today, and its exclusion key is not `true`.
    Current,
    /// The period ended before today.
    Past,
    /// The period starts after today.
    Future,
}

impl PeriodFlagKind {
    /// The name the declaration spells it with.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Current => "current",
            Self::Past => "past",
            Self::Future => "future",
        }
    }
}

/// A period's flag, as the field computing it carries it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PeriodFlag {
    /// The period's name, unique within its type: what an error names.
    pub name:         String,
    /// Which flag this field is.
    pub flag:         PeriodFlagKind,
    /// The stored key of the start date: a `Date` field of the type.
    pub start:        String,
    /// The stored key of the end date, a `Date` field of the type; `None`, the period never
    /// ends. A row whose end is absent or `null` never ends either.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end:          Option<String>,
    /// The stored key of the row's time zone, a `String` field of the type; `None`, every
    /// row is read in [`default_zone`](Self::default_zone).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub zone:         Option<String>,
    /// The zone a row with no zone (absent, or `null`) is read in: a name the time-zone
    /// database knows. Written into the read's SQL, so it is checked at load.
    pub default_zone: String,
    /// The stored key that, when `true`, makes a current period not current: a `Boolean`
    /// field of the type.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exclude_when: Option<String>,
}

impl PeriodFlag {
    /// The declaration the flags of one period share: everything but which flag it is.
    fn declaration(&self) -> (&str, &str, Option<&str>, Option<&str>, &str, Option<&str>) {
        (
            &self.name,
            &self.start,
            self.end.as_deref(),
            self.zone.as_deref(),
            &self.default_zone,
            self.exclude_when.as_deref(),
        )
    }
}

/// Whether `zone` is a zone name the bundled time-zone database knows, spelled as a name:
/// letters, digits and `/`, `_`, `+`, `-` only, so it can stand in a SQL string literal.
#[must_use]
pub fn is_known_zone(zone: &str) -> bool {
    is_zone_spelling(zone) && fraiseql_time::jiff::tz::db().get(zone).is_ok()
}

/// Whether `zone` is spelled as a zone name: non-empty, and letters, digits and `/`, `_`,
/// `+`, `-` only. This, not the time-zone database's contents, is what keeps a zone safe
/// to write inside a SQL string literal.
fn is_zone_spelling(zone: &str) -> bool {
    !zone.is_empty()
        && zone
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'_' | b'+' | b'-'))
}

/// What makes the period flags of `types` impossible to compute, one message per problem,
/// each naming the type and field (or the period) at fault.
#[must_use]
pub fn period_violations(types: &[TypeDefinition]) -> Vec<String> {
    let mut violations = Vec::new();
    for ty in types {
        let flags: Vec<(&FieldDefinition, &PeriodFlag)> =
            ty.fields.iter().filter_map(|f| f.period.as_ref().map(|p| (f, p))).collect();
        for (field, period) in &flags {
            let at = format!("{}.{}", ty.name, field.name);
            if field.field_type != FieldType::Boolean || field.nullable {
                violations.push(format!("`{at}` is a period flag, so it is a `Boolean!`"));
            }
            let keys = [
                ("start", Some(&period.start), FieldType::Date),
                ("end", period.end.as_ref(), FieldType::Date),
                ("zone", period.zone.as_ref(), FieldType::String),
                ("exclude_when", period.exclude_when.as_ref(), FieldType::Boolean),
            ];
            for (role, key, expected) in keys {
                let Some(key) = key else { continue };
                match ty.fields.iter().find(|f| f.name == key.as_str()) {
                    Some(stored) if stored.field_type == expected && stored.period.is_none() => {},
                    Some(_) => violations.push(format!(
                        "`{at}`: its period's `{role}` key `{key}` is not a `{}` field of `{}`",
                        expected.to_graphql_string(),
                        ty.name
                    )),
                    None => violations.push(format!(
                        "`{at}`: its period's `{role}` key `{key}` is not a field of `{}` (it \
                         must be a `{}` field)",
                        ty.name,
                        expected.to_graphql_string()
                    )),
                }
            }
            if !is_known_zone(&period.default_zone) {
                violations.push(format!(
                    "`{at}`: its period's default zone {:?} is not a time zone the time-zone \
                     database knows",
                    period.default_zone
                ));
            }
        }
        // One declaration per period, and each flag of it once.
        let mut names: Vec<&str> = flags.iter().map(|(_, p)| p.name.as_str()).collect();
        names.sort_unstable();
        names.dedup();
        for name in names {
            let of: Vec<&PeriodFlag> =
                flags.iter().filter(|(_, p)| p.name == name).map(|(_, p)| *p).collect();
            if of.iter().any(|p| p.declaration() != of[0].declaration()) {
                violations.push(format!(
                    "period `{name}` of `{}`: its flags declare it differently (start, end, \
                     zone, default zone and exclusion are the period's, shared by its flags)",
                    ty.name
                ));
            }
            for kind in [
                PeriodFlagKind::Current,
                PeriodFlagKind::Past,
                PeriodFlagKind::Future,
            ] {
                if of.iter().filter(|p| p.flag == kind).count() > 1 {
                    violations.push(format!(
                        "period `{name}` of `{}`: more than one field is its `{}` flag",
                        ty.name,
                        kind.as_str()
                    ));
                }
            }
        }
    }
    violations
}

#[cfg(test)]
#[path = "period_tests.rs"]
mod tests;
