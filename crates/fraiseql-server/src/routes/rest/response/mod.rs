//! REST response helpers the handlers share: the `ETag` of a read and its `If-None-Match`
//! check, and the parts of a created entity's `Location`.

pub mod helpers;

#[cfg(test)]
mod tests;
