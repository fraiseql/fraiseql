//! Query Validator
//!
//! This module provides query validation for GraphQL queries.
//! It validates:
//! - Query size (maximum bytes, O(1) check — no parsing required)
//! - Query depth (maximum nesting levels) — via AST analysis
//! - Query complexity (weighted scoring of fields) — via AST analysis
//! - Alias count (alias amplification protection) — via AST analysis
//!
//! # Architecture
//!
//! The Query Validator acts as the third layer in the security middleware:
//! ```text
//! GraphQL Query String
//!     ↓
//! QueryValidator::validate()
//!     ├─ Check 1: Validate query size (O(1) byte count)
//!     ├─ Check 2: AST-based analysis (depth, complexity, alias count)
//!     │           via `RequestValidator` from `graphql::complexity`
//!     ├─ Check 3: Check query depth
//!     ├─ Check 4: Check query complexity
//!     └─ Check 5: Check alias count (alias amplification protection)
//!     ↓
//! Result<QueryMetrics> (validation passed or error)
//! ```
//!
//! # Examples
//!
//! ```rust
//! use std::sync::Arc;
//!
//! use fraiseql_core::{
//!     graphql::list_shapes::ListShapes,
//!     schema::CompiledSchema,
//!     security::{QueryValidator, QueryValidatorConfig},
//! };
//!
//! // The schema says which fields read a list: here, the `users` query.
//! let mut schema: CompiledSchema = serde_json::from_value(serde_json::json!({
//!     "types": [{ "name": "User", "sql_source": "v_user", "fields": [
//!         { "name": "id", "field_type": "Int" }, { "name": "name", "field_type": "String" }
//!     ] }],
//!     "queries": [{ "name": "users", "return_type": "User", "sql_source": "v_user",
//!                   "returns_list": true }]
//! }))
//! .unwrap();
//! schema.build_indexes();
//! let shapes = Arc::new(ListShapes::of_schema(&schema, Some(1000)));
//!
//! // Create validator with standard limits
//! let config = QueryValidatorConfig {
//!     max_depth: 10,
//!     max_complexity: 1000,
//!     max_size_bytes: 100_000,
//!     max_aliases: 30,
//! };
//! let validator = QueryValidator::from_config(config, shapes);
//!
//! // Validate a query. A list scores as the page it reads (at most 100) times what each
//! // element selects: here, 1 + 10 × 2.
//! let query = "{ users(limit: 10) { id name } }";
//! let metrics = validator.validate(query).unwrap();
//! assert_eq!(metrics.complexity, 21);
//! println!("Query depth: {}", metrics.depth);
//! println!("Query complexity: {}", metrics.complexity);
//! println!("Query aliases: {}", metrics.alias_count);
//! ```

use serde::{Deserialize, Serialize};

use crate::{
    graphql::{
        complexity::{ComplexityConfig, QueryMetrics, RequestValidator},
        list_shapes::ListShapes,
    },
    security::errors::{Result, SecurityError},
};

/// Query validation configuration
///
/// Defines limits for query depth, complexity, size, and alias count.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueryValidatorConfig {
    /// Maximum nesting depth for queries
    pub max_depth: usize,

    /// Maximum complexity score for queries
    pub max_complexity: usize,

    /// Maximum query size in bytes
    pub max_size_bytes: usize,

    /// Maximum number of field aliases per query (alias amplification protection).
    pub max_aliases: usize,
}

impl QueryValidatorConfig {
    /// Create a permissive query validation configuration
    ///
    /// - Max depth: 20 levels
    /// - Max complexity: 2 000 000: three levels of lists read without a page
    ///   ([`DEFAULT_MAX_QUERY_COMPLEXITY`](crate::schema::DEFAULT_MAX_QUERY_COMPLEXITY))
    /// - Max size: 1 MB
    /// - Max aliases: 100
    #[must_use]
    pub const fn permissive() -> Self {
        Self {
            max_depth:      20,
            max_complexity: 2_000_000,
            max_size_bytes: 1_000_000, // 1 MB
            max_aliases:    100,
        }
    }

    /// Create a standard query validation configuration
    ///
    /// - Max depth: 10 levels
    /// - Max complexity: 100 000, the default: two levels of lists read without a page
    ///   ([`DEFAULT_MAX_QUERY_COMPLEXITY`](crate::schema::DEFAULT_MAX_QUERY_COMPLEXITY))
    /// - Max size: 256 KB
    /// - Max aliases: 30
    #[must_use]
    pub const fn standard() -> Self {
        Self {
            max_depth:      10,
            max_complexity: crate::schema::DEFAULT_MAX_QUERY_COMPLEXITY as usize,
            max_size_bytes: 256_000, // 256 KB
            max_aliases:    30,
        }
    }

    /// Create a strict query validation configuration
    ///
    /// - Max depth: 5 levels
    /// - Max complexity: 10 000: one level of lists read without a page
    ///   ([`DEFAULT_MAX_QUERY_COMPLEXITY`](crate::schema::DEFAULT_MAX_QUERY_COMPLEXITY))
    /// - Max size: 64 KB (regulated environments)
    /// - Max aliases: 10
    #[must_use]
    pub const fn strict() -> Self {
        Self {
            max_depth:      5,
            max_complexity: 10_000,
            max_size_bytes: 64_000, // 64 KB
            max_aliases:    10,
        }
    }
}

/// Query Validator
///
/// Validates incoming GraphQL queries against security policies.
/// Acts as the third layer in the security middleware pipeline.
///
/// Delegates AST-based analysis to [`RequestValidator`] from
/// `graphql::complexity` — the single source of truth for depth,
/// complexity, and alias-amplification logic.
#[derive(Debug, Clone)]
pub struct QueryValidator {
    config: QueryValidatorConfig,
    /// Which fields read a page of rows, for the complexity score; `None` only for a
    /// validator built [`without_schema`](Self::without_schema).
    shapes: Option<std::sync::Arc<ListShapes>>,
}

impl QueryValidator {
    /// A validator with `config`'s limits, scoring against the schema's `shapes`
    /// ([`ListShapes`]).
    #[must_use]
    pub const fn from_config(
        config: QueryValidatorConfig,
        shapes: std::sync::Arc<ListShapes>,
    ) -> Self {
        Self {
            config,
            shapes: Some(shapes),
        }
    }

    /// A validator with `config`'s limits that knows no schema: a field with no page
    /// argument scores 1 ([`RequestValidator::without_schema`]).
    ///
    /// For tests and schema-less tooling only, held to those call sites by
    /// `tools/check-schema-less-scoring.sh`.
    #[must_use]
    pub const fn without_schema(config: QueryValidatorConfig) -> Self {
        Self {
            config,
            shapes: None,
        }
    }

    /// Validate a GraphQL query, enforcing all configured limits.
    ///
    /// Performs checks in order:
    /// 1. Query size (O(1) — no parsing)
    /// 2. AST parse (rejects malformed GraphQL)
    /// 3. Query depth
    /// 4. Query complexity
    /// 5. Alias count (alias amplification protection)
    ///
    /// Returns [`QueryMetrics`] if all checks pass, or the first
    /// [`SecurityError`] encountered.
    ///
    /// # Errors
    ///
    /// Returns [`SecurityError::QueryTooLarge`] if the query exceeds `max_size_bytes`.
    /// Returns [`SecurityError::MalformedQuery`] if GraphQL syntax is invalid.
    /// Returns [`SecurityError::QueryTooDeep`] if nesting depth exceeds `max_depth`.
    /// Returns [`SecurityError::QueryTooComplex`] if complexity exceeds `max_complexity`.
    /// Returns [`SecurityError::TooManyAliases`] if alias count exceeds `max_aliases`.
    pub fn validate(&self, query: &str) -> Result<QueryMetrics> {
        self.validate_with_variables(query, None)
    }

    /// Validate a GraphQL query with the request's variables available for
    /// pagination-argument resolution.
    ///
    /// Identical to [`validate`](Self::validate), except a variable-valued
    /// pagination argument (`first: $n`) is scored at its resolved value
    /// rather than at the fail-closed ceiling (#869). Callers that have the
    /// request variables must use this entry point, or legitimate
    /// variable-paginated queries are over-scored and rejected.
    ///
    /// # Errors
    ///
    /// Same as [`validate`](Self::validate).
    pub fn validate_with_variables(
        &self,
        query: &str,
        variables: Option<&serde_json::Value>,
    ) -> Result<QueryMetrics> {
        // Check 1: Validate query size (O(1) — pre-parse)
        let size_bytes = query.len();
        if size_bytes > self.config.max_size_bytes {
            return Err(SecurityError::QueryTooLarge {
                size:     size_bytes,
                max_size: self.config.max_size_bytes,
            });
        }

        // Checks 2–5: AST-based analysis via RequestValidator
        let limits = ComplexityConfig {
            max_depth:      self.config.max_depth,
            max_complexity: self.config.max_complexity,
            max_aliases:    self.config.max_aliases,
        };
        let rv = match &self.shapes {
            Some(shapes) => RequestValidator::from_config(&limits, std::sync::Arc::clone(shapes)),
            None => RequestValidator::without_schema()
                .with_max_depth(limits.max_depth)
                .with_max_complexity(limits.max_complexity)
                .with_max_aliases(limits.max_aliases),
        };

        let metrics = rv
            .analyze_with_variables(query, variables)
            .map_err(|e| SecurityError::MalformedQuery(e.to_string()))?;

        // Check 3: Query depth
        if metrics.depth > self.config.max_depth {
            return Err(SecurityError::QueryTooDeep {
                depth:     metrics.depth,
                max_depth: self.config.max_depth,
            });
        }

        // Check 4: Query complexity
        if metrics.complexity > self.config.max_complexity {
            return Err(SecurityError::QueryTooComplex {
                complexity:     metrics.complexity,
                max_complexity: self.config.max_complexity,
            });
        }

        // Check 5: Alias count
        if metrics.alias_count > self.config.max_aliases {
            return Err(SecurityError::TooManyAliases {
                alias_count: metrics.alias_count,
                max_aliases: self.config.max_aliases,
            });
        }

        Ok(metrics)
    }

    /// Get the underlying configuration
    #[must_use]
    pub const fn config(&self) -> &QueryValidatorConfig {
        &self.config
    }
}
