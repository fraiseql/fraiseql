//! A crate the gate reads.

// GHSA-xxxx-xxxx-xxxx: a comment is reported.
pub const NOTE: &str = "see ghsa-0000-0000-0000";

// Not reported: two groups only (GHSA-xxxx-xxxx), and a longer word (XGHSA-xxxx-xxxx-xxxx).
pub fn served() {}

#[cfg(test)]
mod tests {
    // GHSA-xxxx-xxxx-xxxx: a test item is not reported.
    #[test]
    fn pinned() {}
}

/// After the test item, reported again (GHSA-0000-0000-0000).
pub fn after() {}
