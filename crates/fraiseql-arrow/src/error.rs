//! Error types for Arrow Flight operations.

use thiserror::Error;

/// Errors specific to Arrow Flight operations.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum ArrowFlightError {
    /// Arrow library error
    #[error("Arrow error: {0}")]
    Arrow(#[from] arrow::error::ArrowError),

    /// Invalid ticket format or content
    #[error("Invalid ticket: {0}")]
    InvalidTicket(String),

    /// Schema not found for the requested resource
    #[error("Schema not found: {0}")]
    SchemaNotFound(String),

    /// gRPC transport error (boxed to reduce enum size)
    #[error("Transport error: {0}")]
    Transport(Box<tonic::Status>),

    /// JSON serialization/deserialization error
    #[error("Serialization error: {0}")]
    Serialization(#[from] serde_json::Error),

    /// Configuration error (`ClickHouse`)
    #[error("Configuration error: {0}")]
    Configuration(String),

    /// Conversion error (Arrow → Row)
    #[error("Conversion error: {0}")]
    Conversion(String),

    /// External service error (`ClickHouse`, network, etc.)
    #[error("External error: {0}")]
    External(String),

    /// A declared view that cannot be served: it cannot be read, or its row cannot be typed.
    #[error("flight_views: view `{view}` cannot be served: {reason}")]
    UnservableView {
        /// The declared view.
        view:   String,
        /// Why it cannot be served.
        reason: String,
    },
}

/// Result type for Arrow Flight operations
pub type Result<T> = std::result::Result<T, ArrowFlightError>;

impl From<tonic::Status> for ArrowFlightError {
    fn from(status: tonic::Status) -> Self {
        Self::Transport(Box::new(status))
    }
}
