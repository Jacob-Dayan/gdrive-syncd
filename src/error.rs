//! Application and synchronization error types.

use std::path::PathBuf;
use thiserror::Error;

/// Unified error type for `gdrive-syncd` operations.
#[derive(Debug, Error)]
pub enum SyncError {
    /// Configuration loading, saving, or validation error.
    #[error("configuration error: {0}")]
    Config(String),

    /// SQLite state store error.
    #[error("database error: {0}")]
    Db(String),

    /// Google Drive backend or API error.
    #[error("drive backend error: {0}")]
    Drive(#[from] DriveError),

    /// Local filesystem I/O error.
    #[error("filesystem I/O error: {0}")]
    Io(#[from] std::io::Error),

    /// Filesystem watcher error.
    #[error("filesystem watcher error: {0}")]
    Watcher(String),

    /// OAuth2 authentication or token error.
    #[error("authentication error: {0}")]
    Auth(String),

    /// Data integrity verification failure (e.g. MD5 mismatch).
    #[error("integrity check failed for {path}: expected {expected}, got {actual}")]
    Integrity {
        /// Path of the file whose checksum failed.
        path: PathBuf,
        /// Expected MD5 hex digest.
        expected: String,
        /// Actual computed MD5 hex digest.
        actual: String,
    },

    /// Operation cancelled via shutdown signal.
    #[error("operation cancelled")]
    Cancelled,

    /// Any other unexpected error.
    #[error("{0}")]
    Other(String),
}

impl From<rusqlite::Error> for SyncError {
    fn from(err: rusqlite::Error) -> Self {
        Self::Db(err.to_string())
    }
}

/// Errors produced by a [`crate::drive_client::DriveBackend`] implementation.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum DriveError {
    /// HTTP 429 or Google Drive rate-limit 403.
    #[error("rate limited by Drive API (retry_after={retry_after_secs:?}s): {message}")]
    RateLimited {
        /// Optional server-supplied `Retry-After` duration in seconds.
        retry_after_secs: Option<u64>,
        /// Diagnostic message from API response.
        message: String,
    },

    /// Transient 5xx server error from Drive API.
    #[error("Drive API server error ({status}): {message}")]
    ServerError {
        /// HTTP status code.
        status: u16,
        /// Diagnostic message from API response.
        message: String,
    },

    /// Transient network or transport failure.
    #[error("network error: {0}")]
    Network(String),

    /// Resource not found (HTTP 404).
    #[error("remote resource not found: {0}")]
    NotFound(String),

    /// Authentication or authorization failure (HTTP 401 or invalid token).
    #[error("authentication failure: {0}")]
    Auth(String),

    /// Non-retryable invalid client request (4xx other than 401/404/429).
    #[error("invalid Drive API request ({status}): {message}")]
    InvalidRequest {
        /// HTTP status code.
        status: u16,
        /// Diagnostic message from API response.
        message: String,
    },

    /// Local file I/O error during upload/download streaming.
    #[error("Drive I/O error: {0}")]
    Io(String),

    /// Other non-categorized Drive error.
    #[error("Drive error: {0}")]
    Other(String),
}

impl DriveError {
    /// Returns `true` if this error is transient and safe to retry with backoff.
    pub fn is_retryable(&self) -> bool {
        matches!(
            self,
            Self::RateLimited { .. } | Self::ServerError { .. } | Self::Network(_)
        )
    }

    /// Returns an optional `Retry-After` delay in seconds if provided by the server.
    pub fn retry_after_secs(&self) -> Option<u64> {
        match self {
            Self::RateLimited {
                retry_after_secs, ..
            } => *retry_after_secs,
            _ => None,
        }
    }
}
