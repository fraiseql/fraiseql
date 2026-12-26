//! Security features
//!
//! This module provides core security infrastructure:
//! - Sensitive field masking for PII/regulated data
//! - Field selection filtering for access control
//! - `before:mutation` enforcement at the write chokepoint
//! - Security error types
//! - Authentication middleware (JWT, Auth0, Clerk)
//! - OIDC/JWKS support for any OIDC-compliant provider
//! - Query validation (depth, complexity)
//! - The response-bytes ceiling (what a read delivers, not what it asks for)
//! - Audit logging
//! - Introspection control

pub mod actor_type;
pub mod admitted_caller;
pub mod audit;
#[cfg(feature = "audit-syslog")]
pub mod audit_export_syslog;
#[cfg(feature = "audit-webhook")]
pub mod audit_export_webhook;
pub mod auth_middleware;
pub mod authorization;
pub mod authorizer;
pub mod bearer;
pub mod claim_time;
// A test rig: test-only, listed so by tools/check-principal-producers.sh.
#[cfg(any(test, feature = "test-utils"))]
pub mod claims_admission;
pub mod errors;
pub mod field_authorizer;
pub mod field_masking;
pub mod guest_query_bridge;
pub mod introspection_enforcer;
pub mod kms;
pub mod mutation_gate;
pub mod oidc;
pub mod provenance;
pub mod query_validator;
pub mod request_budget;
pub mod request_read_meter;
pub mod response_budget;
pub mod rls_policy;
pub mod role_gate;
pub mod scope;
pub mod security_context;

/// Reserved attribute-namespace prefix for DB-resolved enriched-identity fields.
///
/// The request extractor strips any incoming JWT claim whose key begins with
/// `fraiseql.`, so an attribute under this prefix cannot be forged by a token —
/// it can only originate from the server's identity resolver (#539). Read with
/// **no** fallback by `SessionVariableSource::Enrichment` and
/// `InjectedParamSource::Enrichment`, and written by the server when it merges a
/// resolved identity into the security context.
pub const ENRICHED_NAMESPACE_PREFIX: &str = "fraiseql.enriched.";

// Re-export key types for convenience
pub use actor_type::{ActorType, derive_actor};
pub use admitted_caller::{AdmittedCaller, DeclaredCaller};
pub use audit::{
    AuditEntry, AuditExportConfig, AuditExporter, AuditLevel, AuditLogger, AuditStats,
    SyslogExportConfig, WebhookExportConfig,
};
#[cfg(feature = "audit-syslog")]
pub use audit_export_syslog::SyslogAuditExporter;
#[cfg(feature = "audit-webhook")]
pub use audit_export_webhook::WebhookAuditExporter;
pub use auth_middleware::AuthenticatedUser;
pub use authorization::{Authorization, Malformed, authorization_bytes};
pub use authorizer::{
    Authorizer, AuthzDecision, AuthzNesting, AuthzOperation, AuthzRequest, OperationKind,
};
pub use bearer::bearer_credential;
pub use claim_time::instant_from_claim;
#[cfg(any(test, feature = "test-utils"))]
pub use claims_admission::ClaimsAdmission;
pub use errors::SecurityError;
pub use field_authorizer::{FieldAuthorizer, FieldAuthzDecision, FieldAuthzRequest};
pub use field_masking::{FieldMasker, FieldSensitivity};
pub use guest_query_bridge::GuestQueryBridge;
pub use introspection_enforcer::{IntrospectionEnforcer, IntrospectionPolicy};
pub use kms::{
    BaseKmsProvider, DataKeyPair, EncryptedData, KeyPurpose, KeyReference, KeyState, KmsError,
    KmsResult, RotationPolicy, VaultConfig, VaultKmsProvider,
};
pub use mutation_gate::{BeforeMutationGate, BeforeMutationOutcome, BeforeMutationRequest};
pub use oidc::{OidcConfig, OidcValidator};
pub use provenance::Provenance;
pub use query_validator::{QueryValidator, QueryValidatorConfig};
pub use request_budget::{CostBudget, CostMeter, RequestBudget};
#[cfg(any(test, feature = "test-utils"))]
pub use request_read_meter::request_read_scope;
pub use request_read_meter::{RequestReadMeter, RequestReadScope, with_request_read_meter};
pub use response_budget::{ResponseBudget, column_bytes, json_bytes};
#[allow(clippy::disallowed_types)]
// Reason: the policies' public names; naming one is still refused at its use
pub use rls_policy::{
    CompiledRLSPolicy, ConstrainedPaths, DefaultRLSPolicy, NoRLSPolicy, RLSPolicy, RlsWhereClause,
};
pub use scope::scope_grants;
pub use security_context::{
    BearerAdmission, BoxFuture, CallerAdmission, EnrichmentMark, EnrichmentOutcome,
    SecurityContext, TokenRevocationCheck, Unresolved,
};

pub use crate::graphql::complexity::QueryMetrics;

#[cfg(test)]
mod tests;

#[cfg(test)]
mod admitted_caller_ban_tests;
#[cfg(test)]
mod rls_policy_ban_tests;
