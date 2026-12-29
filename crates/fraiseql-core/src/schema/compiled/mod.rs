//! Compiled schema types - pure Rust, no authoring-language references.
//!
//! These types represent GraphQL schemas after compilation from authoring languages.
//! All data is owned by Rust - no foreign object references.

pub mod argument;
mod audience;
mod auth_email;
pub mod directive;
mod document_path;
mod embedded_scope;
mod fact_table_links;
mod fact_table_roots;
mod fact_table_scope;
mod federation_keys;
mod localized_indexes;
pub mod mutation;
mod name_violations;
mod otp_allowed_query;
mod public_view;
pub mod query;
mod relay_cursor_field;
mod relay_query_type;
pub mod schema;
mod schema_domain;
mod schema_lookup;
mod schema_serde;
mod selection_types;
mod sort_direction_rule;
mod type_inject;
mod type_relationships;
mod type_roles;
mod type_scope;
mod type_scopes;
pub mod validation;
pub mod where_bound;

#[cfg(test)]
mod audience_contradiction_tests;
#[cfg(test)]
mod audience_tests;
#[cfg(test)]
mod default_literal_tests;
#[cfg(test)]
mod document_path_tests;
#[cfg(test)]
mod embedded_scope_tests;
#[cfg(test)]
mod enriched_fields_read_tests;
#[cfg(test)]
mod fact_table_inject_tests;
#[cfg(test)]
mod federation_keys_tests;
#[cfg(test)]
mod input_rule_load_tests;
#[cfg(test)]
mod name_violations_tests;
#[cfg(test)]
mod period_tests;
#[cfg(test)]
mod public_view_tests;
#[cfg(test)]
mod relay_cursor_field_tests;
#[cfg(test)]
mod relay_query_type_tests;
#[cfg(test)]
mod role_names_read_tests;
#[cfg(test)]
mod sdl_deprecation_tests;
#[cfg(test)]
mod sort_direction_rule_tests;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod where_bound_readers_tests;

pub use argument::{AUTO_PARAM_NAMES, ArgumentDefinition, AutoParams};
pub use audience::OperationAudience;
pub use auth_email::{
    EmailKind, EmailTemplate, LocalEmailConfig, check_email_header, render_email_template,
    render_link_template,
};
pub use directive::{DirectiveDefinition, DirectiveLocationKind};
pub use document_path::{ConditionRead, UnfillablePath};
pub use embedded_scope::{SCOPED_ROUTE_CAP, ScopedEmbeddingRoot, ScopedEmbeddingRoute};
pub use fact_table_links::fact_field;
pub use fact_table_roots::is_fact_table_root;
pub use fact_table_scope::{FactInjectOrigin, FactInjectScope};
pub use federation_keys::FederationKeyProblem;
pub use localized_indexes::LocalizedIndexAdvice;
pub use mutation::{CascadeSource, InputStyle, MutationDefinition, MutationOperation};
pub use otp_allowed_query::otp_allowed_statement;
pub use query::{CursorType, FunctionParameter, NativeColumn, PaginationOrder, QueryDefinition};
pub use schema::{
    AppleSocialConfig, AuthClientConfig, AuthDatabaseConfig, CURRENT_FRAISEQL_VERSION,
    CompiledSchema, DerivedState, DiscordSocialConfig, FacebookSocialConfig, GitHubSocialConfig,
    GoogleSocialConfig, LazyFlag, LazyNames, LocalAuthConfig, PkceClientConfig, ProducerVersion,
    SessionConfig, SessionTransport, SocialAuthConfig, SubscribableEntity,
};
pub use schema_serde::{canonicalize_json, content_hash_of};
pub use validation::is_safe_sql_identifier;
pub use where_bound::{BoundOperator, WhereBoundParameter};
