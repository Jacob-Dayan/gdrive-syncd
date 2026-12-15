//! Abstract Google Drive backend boundary, DTOs, real implementation, retry wrapper, and mock.

pub mod google;
pub mod mock;
pub mod retry;

use std::path::Path;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

pub use crate::error::DriveError;

/// Google Drive folder MIME type.
pub const FOLDER_MIME_TYPE: &str = "application/vnd.google-apps.folder";

/// MIME prefix identifying Google Workspace native documents (Docs, Sheets, Slides, etc.).
pub const GOOGLE_APPS_MIME_PREFIX: &str = "application/vnd.google-apps.";

/// Metadata describing a remote Google Drive file or folder.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteFile {
    /// Canonical Drive file ID.
    pub id: String,
    /// Filename or folder name.
    pub name: String,
    /// Parent folder IDs (usually 1 element in My Drive).
    pub parents: Vec<String>,
    /// MIME type reported by Drive.
    pub mime_type: String,
    /// Hexadecimal MD5 checksum (`None` for folders and Google Workspace native docs).
    pub md5_checksum: Option<String>,
    /// File size in bytes (`None` for folders and Workspace native docs).
    pub size: Option<u64>,
    /// Remote modification timestamp in Unix seconds.
    pub modified_time: Option<i64>,
    /// Whether the file is in Google Drive Trash.
    pub trashed: bool,
}

impl RemoteFile {
    /// Returns `true` if this remote item is a Drive folder.
    pub fn is_folder(&self) -> bool {
        self.mime_type == FOLDER_MIME_TYPE
    }

    /// Returns `true` if this remote item is a non-folder Google Workspace native document.
    pub fn is_workspace_doc(&self) -> bool {
        self.mime_type.starts_with(GOOGLE_APPS_MIME_PREFIX) && !self.is_folder()
    }
}

/// A single entry returned by `changes.list`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteChange {
    /// Drive file ID associated with this change.
    pub file_id: String,
    /// `true` if the file was permanently deleted or access was lost.
    pub removed: bool,
    /// Latest file metadata (`None` when `removed == true`).
    pub file: Option<RemoteFile>,
}

/// One page of results from `changes.list`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangePage {
    /// Changes contained in this page.
    pub changes: Vec<RemoteChange>,
    /// Token to fetch the next page if more changes remain in this batch.
    pub next_page_token: Option<String>,
    /// Token to persist and pass to the next poll once `next_page_token` is `None`.
    pub new_start_page_token: Option<String>,
}

/// Basic account information returned by `about.get`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DriveAbout {
    /// User's display name, if available.
    pub display_name: Option<String>,
    /// User's email address, if available.
    pub email_address: Option<String>,
}

/// Async boundary abstracting all Google Drive operations for deterministic offline testing.
#[async_trait]
pub trait DriveBackend: Send + Sync + 'static {
    /// Fetches account information for the authenticated Drive user.
    async fn about(&self) -> Result<DriveAbout, DriveError>;

    /// Resolves a configured root reference (such as `"root"`) to its canonical Drive folder ID.
    async fn resolve_root_id(&self, root_ref: &str) -> Result<String, DriveError>;

    /// Fetches the current starting `pageToken` for subsequent `changes.list` calls.
    async fn get_start_page_token(&self) -> Result<String, DriveError>;

    /// Lists one page of remote changes starting at `page_token`.
    async fn list_changes(&self, page_token: &str) -> Result<ChangePage, DriveError>;

    /// Lists all non-trashed files and folders reachable under `root_id`.
    async fn list_all_files(&self, root_id: &str) -> Result<Vec<RemoteFile>, DriveError>;

    /// Fetches metadata for a single file by `file_id`.
    async fn get_file(&self, file_id: &str) -> Result<RemoteFile, DriveError>;

    /// Creates a new remote folder named `name` inside `parent_id`.
    async fn create_folder(&self, name: &str, parent_id: &str) -> Result<RemoteFile, DriveError>;

    /// Uploads a new local file into `parent_id`, using resumable upload when `resumable` is `true`.
    async fn upload_new_file(
        &self,
        name: &str,
        parent_id: &str,
        local_path: &Path,
        mime_type: &str,
        modified_time: Option<i64>,
        resumable: bool,
    ) -> Result<RemoteFile, DriveError>;

    /// Replaces the content of an existing remote file `file_id`.
    async fn update_file_content(
        &self,
        file_id: &str,
        local_path: &Path,
        mime_type: &str,
        modified_time: Option<i64>,
        resumable: bool,
    ) -> Result<RemoteFile, DriveError>;

    /// Renames or moves a remote file/folder between parent folders without re-uploading content.
    async fn move_or_rename_file(
        &self,
        file_id: &str,
        new_name: Option<&str>,
        add_parent: Option<&str>,
        remove_parent: Option<&str>,
    ) -> Result<RemoteFile, DriveError>;

    /// Moves a remote file or folder to Drive Trash (`trashed = true`).
    async fn trash_file(&self, file_id: &str) -> Result<(), DriveError>;

    /// Permanently deletes a remote file or folder.
    async fn delete_file(&self, file_id: &str) -> Result<(), DriveError>;

    /// Streams a remote file's binary content to `dest_path` and returns its computed lowercase hex MD5.
    async fn download_file(&self, file_id: &str, dest_path: &Path) -> Result<String, DriveError>;

    /// Exports a Google Workspace native document to `export_mime_type` at `dest_path`, returning hex MD5.
    async fn export_file(
        &self,
        file_id: &str,
        export_mime_type: &str,
        dest_path: &Path,
    ) -> Result<String, DriveError>;
}
