//! Error types for DB Hive
//!
//! This module defines the custom error types used throughout the application.
//! The `DbError` enum represents all possible errors that can occur during
//! database operations and is serializable for transmission over serialization.

use serde::Serializer;
use thiserror::Error;

/// An SSH server presented a host key this installation has never approved.
///
/// Carried by [`DbError::UnknownHostKey`] so a caller can show the key to the
/// user and, once they accept it, record it with
/// `ssh::trust_host_key(&host, port, &fingerprint)` and connect again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnknownHostKey {
    /// The SSH server's host, as written in the profile.
    pub host: String,
    /// The SSH server's port.
    pub port: u16,
    /// The key algorithm, e.g. `ssh-ed25519`.
    pub key_type: String,
    /// The key's SHA256 fingerprint, base64 without padding and without the
    /// `SHA256:` prefix: the value the known hosts store keeps.
    pub fingerprint: String,
}

impl std::fmt::Display for UnknownHostKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}:{} presented a host key that has not been approved yet ({}, SHA256:{})",
            self.host, self.port, self.key_type, self.fingerprint
        )
    }
}

/// Main error type for all database operations
///
/// This enum covers all possible error scenarios in DB Hive, from connection
/// failures to query execution errors. It implements `Serialize` to enable
/// transmission to the frontend via serialization.
#[derive(Debug, Error)]
pub enum DbError {
    /// Error occurred while establishing or maintaining a database connection
    #[error("Connection failed: {0}")]
    ConnectionError(String),

    /// Error occurred during query execution
    #[error("Query execution failed: {0}")]
    QueryError(String),

    /// Authentication or authorization error
    #[error("Authentication failed: {0}")]
    AuthError(String),

    /// Operation timed out
    #[error("Operation timed out: {0}")]
    TimeoutError(String),

    /// Invalid input provided by the user
    #[error("Invalid input: {0}")]
    InvalidInput(String),

    /// Requested resource was not found
    #[error("Not found: {0}")]
    NotFound(String),

    /// Internal error that doesn't fit other categories
    #[error("Internal error: {0}")]
    InternalError(String),

    /// Error occurred during credential storage/retrieval
    #[error("Credential error: {0}")]
    CredentialError(String),

    /// Error occurred during data import
    #[error("Import error: {0}")]
    ImportError(String),

    /// Error occurred during AI operations
    #[error("AI error: {0}")]
    AiError(String),

    /// The SSH server's host key is not known yet. Nothing was stored and no
    /// credentials were sent; the user has to approve the key first.
    #[error("SSH host key not approved: {0}")]
    UnknownHostKey(UnknownHostKey),
}

impl DbError {
    /// The unapproved SSH host key behind this error, if that is what it is.
    pub fn unknown_host_key(&self) -> Option<&UnknownHostKey> {
        match self {
            DbError::UnknownHostKey(key) => Some(key),
            _ => None,
        }
    }
}

impl serde::Serialize for DbError {
    /// Serialize the error for transmission over serialization
    ///
    /// Converts the error into a JSON object with `kind` and `message` fields:
    /// ```json
    /// {
    ///   "kind": "connection",
    ///   "message": "Connection failed: timeout"
    /// }
    /// ```
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        use serde::ser::SerializeStruct;

        let mut state = serializer.serialize_struct("DbError", 2)?;

        // Determine error kind
        let kind = match self {
            DbError::ConnectionError(_) => "connection",
            DbError::QueryError(_) => "query",
            DbError::AuthError(_) => "auth",
            DbError::TimeoutError(_) => "timeout",
            DbError::InvalidInput(_) => "invalid_input",
            DbError::NotFound(_) => "not_found",
            DbError::InternalError(_) => "internal",
            DbError::CredentialError(_) => "credential",
            DbError::ImportError(_) => "import",
            DbError::AiError(_) => "ai",
            DbError::UnknownHostKey(_) => "unknown_host_key",
        };

        state.serialize_field("kind", kind)?;
        state.serialize_field("message", &self.to_string())?;
        state.end()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_error_serialization() {
        let error = DbError::ConnectionError("timeout".to_string());
        let json = serde_json::to_string(&error).unwrap();
        assert!(json.contains("\"kind\":\"connection\""));
        assert!(json.contains("\"message\":"));
    }

    #[test]
    fn unknown_host_key_is_matchable_and_names_the_key() {
        let error = DbError::UnknownHostKey(UnknownHostKey {
            host: "bastion.example.com".to_string(),
            port: 2222,
            key_type: "ssh-ed25519".to_string(),
            fingerprint: "abc123".to_string(),
        });
        let key = error.unknown_host_key().expect("typed payload");
        assert_eq!((key.host.as_str(), key.port), ("bastion.example.com", 2222));
        let text = error.to_string();
        assert!(text.contains("bastion.example.com:2222"), "{text}");
        assert!(text.contains("ssh-ed25519") && text.contains("SHA256:abc123"));
        let json = serde_json::to_string(&error).unwrap();
        assert!(json.contains("\"kind\":\"unknown_host_key\""));
        assert!(DbError::ConnectionError("x".into())
            .unknown_host_key()
            .is_none());
    }

    #[test]
    fn test_error_display() {
        let error = DbError::QueryError("syntax error".to_string());
        assert_eq!(error.to_string(), "Query execution failed: syntax error");
    }
}
