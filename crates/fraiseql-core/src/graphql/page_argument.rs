//! Which pagination argument a root pages by.
//!
//! A relay connection pages by `first`, or by `last` when no `first` is given; a list or
//! an aggregate root pages by `limit`. A root declares only its own of these names, so one
//! order answers for every kind of root. The runner, the complexity score and the
//! direct-read charge all ask it, so each reads the page size the runner applies.

/// The pagination arguments in the order a root applies them.
pub const PAGE_ARGUMENTS: [&str; 3] = ["first", "last", "limit"];

/// The first of [`PAGE_ARGUMENTS`] that `given` answers for, with its name.
///
/// `given` says what the caller reads for one argument name: `None` when the argument is
/// not written, or is written as `null`.
pub fn page_argument<T>(
    mut given: impl FnMut(&'static str) -> Option<T>,
) -> Option<(&'static str, T)> {
    PAGE_ARGUMENTS
        .into_iter()
        .find_map(|name| given(name).map(|value| (name, value)))
}
