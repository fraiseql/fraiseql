//! Schema loading and management.

pub mod loader;

pub use loader::{Artifact, CompiledSchemaLoader, FunctionsConfig};

#[cfg(test)]
mod tests;
