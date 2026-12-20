//! A file beside the owner file: the owner is the file, not its directory.

pub fn read(value: &str) -> Option<&str> {
    bearer_credential(value)
}
