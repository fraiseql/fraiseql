//! The field a relay query's cursor reads cannot be restricted.
//!
//! A relay connection pages by one column, `relay_cursor_column` (`pk_<type>`), and every
//! edge's cursor carries that column's value for the edge's row, whatever the client
//! selects: a `totalCount` or a `pageInfo` alone still positions the page by it. A field
//! that reads the same stored value under a scope or a policy would answer `null`, or
//! refuse, while each cursor beside it holds the value.

use super::CompiledSchema;

impl CompiledSchema {
    /// Relay queries keyed on a field that is restricted by `requires_scope` (either
    /// `on_deny`) or by the field authorizer (`authorize`), one message per field.
    ///
    /// The fields are those stored under the cursor column's key
    /// ([`fields_at_storage_key`](crate::schema::TypeDefinition::fields_at_storage_key)),
    /// so a camelCase declaration of `pk_<type>` is one of them. Empty when every relay
    /// cursor reads an unrestricted value. Called when a schema loads, in the compiler and
    /// at server boot, and by the server's boot gates for a schema handed over in memory.
    #[must_use]
    pub fn relay_cursor_field_violations(&self) -> Vec<String> {
        let mut violations = Vec::new();
        for query in self.queries.iter().filter(|q| q.relay) {
            let Some(column) = query.relay_cursor_column.as_deref() else {
                continue;
            };
            let Some(type_def) = self.find_type(&query.return_type) else {
                continue;
            };
            for field in type_def.fields_at_storage_key(column) {
                let restriction = match (field.requires_scope.as_deref(), field.authorize) {
                    (Some(scope), _) => format!("requires the scope `{scope}`"),
                    (None, true) => "is decided by the field authorizer".to_string(),
                    (None, false) => continue,
                };
                violations.push(format!(
                    "relay query `{}` pages `{}` by `{column}`, and every cursor it serves \
                     carries that value, but `{}.{}`, which reads it, {restriction}. Leave the \
                     field unrestricted (a client identifies the row by `id`), or remove \
                     `relay` from the query",
                    query.name, type_def.name, type_def.name, field.name
                ));
            }
        }
        violations
    }
}
