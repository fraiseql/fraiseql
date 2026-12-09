//! The ICU collations a schema's `[locale]` needs, read from `pg_collation`.

use crate::{db::DatabaseAdapter, error::Result, schema::CompiledSchema};

/// The ICU collations `schema`'s `[locale]` allows that this database does not have, each
/// as `` `name` (for `tag`) ``. Empty, with no query, when the schema declares no `[locale]`.
///
/// # Errors
///
/// `FraiseQLError::Database` if `pg_collation` cannot be read.
pub async fn missing_locale_collations<A: DatabaseAdapter + ?Sized>(
    adapter: &A,
    schema: &CompiledSchema,
) -> Result<Vec<String>> {
    let Some(locale) = schema.locale.as_ref() else {
        return Ok(Vec::new());
    };
    let wanted: Vec<(&str, String)> = locale.collations().collect();
    // Tags are validated BCP 47 (letters, digits, hyphens) at compile and at load, so the
    // names are safe literals; doubled quotes regardless.
    let literals: Vec<String> = wanted
        .iter()
        .map(|(_, name)| format!("'{}'", name.replace('\'', "''")))
        .collect();
    let rows = adapter
        .execute_raw_query(&format!(
            "SELECT collname FROM pg_catalog.pg_collation WHERE collname IN ({})",
            literals.join(", ")
        ))
        .await?;
    let present: Vec<&str> = rows.iter().filter_map(|r| r.get("collname")?.as_str()).collect();
    Ok(wanted
        .iter()
        .filter(|(_, name)| !present.contains(&name.as_str()))
        .map(|(tag, name)| format!("`{name}` (for `{tag}`)"))
        .collect())
}
