//! Crate-level error taxonomy for all Laya crates.
//!
//! Adoption is incremental: existing crates keep their domain-specific error enums
//! (`GuardrailError`, `PolicyError`, ...) and grow `From` impls when it is convenient.
//! Nothing in this module is wired into a call site yet, so adding it cannot change
//! behaviour.

use std::fmt;

/// Result alias used by the shared contracts.
pub type Result<T, E = LayaError> = std::result::Result<T, E>;

/// Coarse failure classes shared across the workspace.
///
/// Deliberately small: callers that need detail keep their own typed error and convert
/// with `From` when crossing a crate boundary.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum LayaError {
    /// The request violated a contract: malformed envelope, missing field, failed guardrail.
    InvalidRequest(String),
    /// A configured ceiling (question count, state bytes, ...) was exceeded.
    LimitExceeded {
        what: String,
        limit: usize,
        actual: usize,
    },
    /// A named model, checkpoint, tool or route is not known to this build.
    NotFound(String),
    /// A dependency refused the operation or returned an unusable answer.
    Upstream(String),
    /// Serialisation or deserialisation failed.
    Serde(String),
}

impl fmt::Display for LayaError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LayaError::InvalidRequest(message) => write!(f, "invalid request: {message}"),
            LayaError::LimitExceeded {
                what,
                limit,
                actual,
            } => write!(f, "{what} exceeds limit ({actual} > {limit})"),
            LayaError::NotFound(what) => write!(f, "not found: {what}"),
            LayaError::Upstream(message) => write!(f, "upstream failure: {message}"),
            LayaError::Serde(message) => write!(f, "serialisation failure: {message}"),
        }
    }
}

impl std::error::Error for LayaError {}

impl From<serde_json::Error> for LayaError {
    fn from(err: serde_json::Error) -> Self {
        LayaError::Serde(err.to_string())
    }
}
