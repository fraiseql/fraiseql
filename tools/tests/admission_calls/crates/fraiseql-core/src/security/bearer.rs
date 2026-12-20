//! The fixture's classifier, the owner of `bearer_credential`.

pub fn bearer_credential(value: &str) -> Option<&str> {
    value.strip_prefix("Bearer ")
}

pub fn authorization(value: &str) -> Option<&str> {
    bearer_credential(value)
}
