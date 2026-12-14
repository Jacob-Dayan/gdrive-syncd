//! Data models persisted in the SQLite synchronization state store.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

/// Synchronization status for a tracked file or directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SyncStatus {
    /// Local and remote copies match the last synchronized state.
    Synced,
    /// Local changes are queued or awaiting upload.
    PendingUpload,
    /// Remote changes are queued or awaiting download.
    PendingDownload,
    /// Divergent edit conflict resolved by preserving a `.conflict-*` copy.
    Conflict,
    /// Marked deleted pending final cleanup.
    Deleted,
    /// Synchronization encountered a persistent error for this path.
    Error,
}

impl SyncStatus {
    /// Returns the canonical database string representation.
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Synced => "synced",
            Self::PendingUpload => "pending_upload",
            Self::PendingDownload => "pending_download",
            Self::Conflict => "conflict",
            Self::Deleted => "deleted",
            Self::Error => "error",
        }
    }
}

impl fmt::Display for SyncStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for SyncStatus {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "synced" => Ok(Self::Synced),
            "pending_upload" => Ok(Self::PendingUpload),
            "pending_download" => Ok(Self::PendingDownload),
            "conflict" => Ok(Self::Conflict),
            "deleted" => Ok(Self::Deleted),
            "error" => Ok(Self::Error),
            other => Err(format!("unknown sync_status '{other}'")),
        }
    }
}

/// Persisted metadata for a synchronized file or directory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileRecord {
    /// Canonical Google Drive file ID.
    pub file_id: String,
    /// Path relative to `sync_dir` using forward slashes (e.g. `"docs/readme.md"`).
    pub local_rel_path: String,
    /// Google Drive parent folder ID.
    pub parent_id: Option<String>,
    /// MIME type reported by Drive or guessed locally.
    pub mime_type: String,
    /// Whether this record represents a directory.
    pub is_dir: bool,
    /// Hexadecimal MD5 checksum of the last synchronized file content (`None` for directories).
    pub md5_checksum: Option<String>,
    /// Local modification time (Unix seconds) at last sync.
    pub local_mtime: Option<i64>,
    /// Remote modification time (Unix seconds) at last sync.
    pub remote_mtime: Option<i64>,
    /// Current synchronization status.
    pub sync_status: SyncStatus,
}

/// Summary statistics and metadata returned by `gdrive-syncd status`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct SyncSummary {
    /// Number of tracked regular/exported files.
    pub total_files: u64,
    /// Number of tracked directories.
    pub total_dirs: u64,
    /// Number of entries in `Synced` state.
    pub synced: u64,
    /// Number of entries in `PendingUpload` state.
    pub pending_upload: u64,
    /// Number of entries in `PendingDownload` state.
    pub pending_download: u64,
    /// Number of entries in `Conflict` state.
    pub conflicts: u64,
    /// Number of entries in `Error` state.
    pub errors: u64,
    /// Persisted Google Drive `changes.list` start page token.
    pub start_page_token: Option<String>,
    /// Resolved Google Drive root folder ID.
    pub root_folder_id: Option<String>,
    /// RFC3339 timestamp of the last completed sync/poll cycle.
    pub last_sync_at: Option<String>,
    /// Relative paths currently flagged with `Conflict`.
    pub conflict_paths: Vec<String>,
    /// Relative paths currently flagged with `Error`.
    pub error_paths: Vec<String>,
}
