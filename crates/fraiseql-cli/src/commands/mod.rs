//! CLI commands module

pub mod analyze;
#[cfg(feature = "run-server")]
pub mod auth;
#[cfg(feature = "run-server")]
pub mod capabilities;
pub mod compile;
pub mod cost;
pub mod dependency_graph;
pub mod doctor;
pub mod explain;
pub mod extract;
pub mod federation;
#[cfg(feature = "functions-invoke")]
pub mod functions;
pub mod generate;
pub mod generate_capture_triggers;
pub mod generate_client;
pub mod generate_views;
pub mod init;
pub mod introspect_facts;
pub mod lint;
pub mod migrate;
pub mod pagination_index_advice;
pub mod perf;
pub mod query;
#[cfg(feature = "run-server")]
pub mod run;
#[cfg(feature = "run-server")]
mod run_provision;
#[cfg(all(test, feature = "run-server"))]
mod run_serve_tests;
pub mod sbom;
pub mod schema;
pub mod semi_additive_index_advice;
pub mod setup;
pub mod sources;
pub mod validate;
pub mod validate_documents;
pub mod validate_facts;
pub mod watch;

#[cfg(test)]
mod tests;

#[cfg(test)]
mod function_only_tests;

#[cfg(test)]
mod input_rules_compile_tests;
