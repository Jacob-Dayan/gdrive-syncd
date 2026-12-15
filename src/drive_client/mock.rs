//! Deterministic in-memory [`DriveBackend`] mock for offline unit and integration tests.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use tokio::sync::RwLock;

use crate::drive_client::{
    ChangePage, DriveAbout, DriveBackend, DriveError, FOLDER_MIME_TYPE, RemoteChange, RemoteFile,
};
use crate::hash::md5_bytes;

/// Canonical root folder ID used by [`MockDriveBackend`].
pub const MOCK_ROOT_ID: &str = "root-folder-id";

/// Recorded Drive API operation for verifying sync engine behavior in tests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MockOp {
    /// Folder created remotely.
    CreateFolder {
        /// Folder name.
        name: String,
        /// Remote parent folder ID.
        parent_id: String,
    },
    /// New file uploaded.
    UploadNew {
        /// Uploaded file name.
        name: String,
        /// Remote parent folder ID.
        parent_id: String,
        /// Whether resumable upload protocol was requested.
        resumable: bool,
    },
    /// Existing file content updated.
    UpdateContent {
        /// Target remote file ID.
        file_id: String,
        /// Whether resumable upload protocol was requested.
        resumable: bool,
    },
    /// File or folder moved/renamed.
    MoveOrRename {
        /// Target remote file or folder ID.
        file_id: String,
        /// Optional new remote name.
        new_name: Option<String>,
        /// Optional parent folder ID added.
        add_parent: Option<String>,
        /// Optional parent folder ID removed.
        remove_parent: Option<String>,
    },
    /// File or folder trashed.
    Trash {
        /// Target remote file or folder ID.
        file_id: String,
    },
    /// File or folder permanently deleted.
    Delete {
        /// Target remote file or folder ID.
        file_id: String,
    },
    /// File downloaded.
    Download {
        /// Downloaded remote file ID.
        file_id: String,
    },
    /// Google Workspace document exported.
    Export {
        /// Exported Workspace document ID.
        file_id: String,
        /// Target export MIME type.
        mime_type: String,
    },
}

#[derive(Debug, Clone)]
struct StoredEntry {
    meta: RemoteFile,
    content: Vec<u8>,
    exports: HashMap<String, Vec<u8>>,
}

#[derive(Debug)]
struct MockState {
    next_id: u64,
    entries: HashMap<String, StoredEntry>,
    changes: Vec<RemoteChange>,
    ops: Vec<MockOp>,
    injected_errors: VecDeque<DriveError>,
    change_page_size: usize,
    force_download_md5_mismatch: bool,
}

impl Default for MockState {
    fn default() -> Self {
        let mut entries = HashMap::new();
        entries.insert(
            MOCK_ROOT_ID.to_string(),
            StoredEntry {
                meta: RemoteFile {
                    id: MOCK_ROOT_ID.to_string(),
                    name: "My Drive".to_string(),
                    parents: Vec::new(),
                    mime_type: FOLDER_MIME_TYPE.to_string(),
                    md5_checksum: None,
                    size: None,
                    modified_time: Some(1_700_000_000),
                    trashed: false,
                },
                content: Vec::new(),
                exports: HashMap::new(),
            },
        );
        Self {
            next_id: 1,
            entries,
            changes: Vec::new(),
            ops: Vec::new(),
            injected_errors: VecDeque::new(),
            change_page_size: 100,
            force_download_md5_mismatch: false,
        }
    }
}

/// Thread-safe, in-memory Google Drive backend simulator.
#[derive(Debug, Clone, Default)]
pub struct MockDriveBackend {
    state: Arc<RwLock<MockState>>,
}

impl MockDriveBackend {
    /// Creates an empty [`MockDriveBackend`] with root folder `"root-folder-id"`.
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets the maximum number of changes returned per `list_changes` page (useful for pagination tests).
    pub async fn set_change_page_size(&self, size: usize) {
        self.state.write().await.change_page_size = size.max(1);
    }

    /// Forces `download_file` to return a bogus MD5 digest to test integrity verification failures.
    pub async fn set_force_download_md5_mismatch(&self, enabled: bool) {
        self.state.write().await.force_download_md5_mismatch = enabled;
    }

    /// Queues an error that will be returned by the next DriveBackend method call.
    pub async fn push_error(&self, err: DriveError) {
        self.state.write().await.injected_errors.push_back(err);
    }

    /// Returns a snapshot of all recorded operations.
    pub async fn recorded_ops(&self) -> Vec<MockOp> {
        self.state.read().await.ops.clone()
    }

    /// Clears recorded operations.
    pub async fn clear_ops(&self) {
        self.state.write().await.ops.clear();
    }

    /// Returns the number of `UploadNew` + `UpdateContent` operations recorded so far.
    pub async fn upload_count(&self) -> usize {
        self.state
            .read()
            .await
            .ops
            .iter()
            .filter(|op| matches!(op, MockOp::UploadNew { .. } | MockOp::UpdateContent { .. }))
            .count()
    }

    /// Returns the raw bytes currently stored for a remote `file_id`.
    pub async fn read_remote_bytes(&self, file_id: &str) -> Option<Vec<u8>> {
        self.state
            .read()
            .await
            .entries
            .get(file_id)
            .map(|e| e.content.clone())
    }

    /// Looks up a non-trashed remote item by `name` and `parent_id`.
    pub async fn find_by_name_and_parent(&self, name: &str, parent_id: &str) -> Option<RemoteFile> {
        self.state
            .read()
            .await
            .entries
            .values()
            .find(|e| {
                !e.meta.trashed
                    && e.meta.name == name
                    && e.meta.parents.iter().any(|p| p == parent_id)
            })
            .map(|e| e.meta.clone())
    }

    /// Simulates a remote file created on Google Drive by another client and records a change event.
    pub async fn seed_remote_file(
        &self,
        id: Option<&str>,
        name: &str,
        parent_id: &str,
        content: &[u8],
        modified_time: i64,
    ) -> RemoteFile {
        let mut st = self.state.write().await;
        let file_id = match id {
            Some(explicit) => explicit.to_string(),
            None => {
                let n = st.next_id;
                st.next_id += 1;
                format!("remote-file-{n}")
            }
        };
        let meta = RemoteFile {
            id: file_id.clone(),
            name: name.to_string(),
            parents: vec![parent_id.to_string()],
            mime_type: "text/plain".to_string(),
            md5_checksum: Some(md5_bytes(content)),
            size: Some(content.len() as u64),
            modified_time: Some(modified_time),
            trashed: false,
        };
        st.entries.insert(
            file_id.clone(),
            StoredEntry {
                meta: meta.clone(),
                content: content.to_vec(),
                exports: HashMap::new(),
            },
        );
        st.changes.push(RemoteChange {
            file_id,
            removed: false,
            file: Some(meta.clone()),
        });
        meta
    }

    /// Simulates a remote folder created on Google Drive by another client.
    pub async fn seed_remote_folder(
        &self,
        id: Option<&str>,
        name: &str,
        parent_id: &str,
        modified_time: i64,
    ) -> RemoteFile {
        let mut st = self.state.write().await;
        let file_id = match id {
            Some(explicit) => explicit.to_string(),
            None => {
                let n = st.next_id;
                st.next_id += 1;
                format!("remote-dir-{n}")
            }
        };
        let meta = RemoteFile {
            id: file_id.clone(),
            name: name.to_string(),
            parents: vec![parent_id.to_string()],
            mime_type: FOLDER_MIME_TYPE.to_string(),
            md5_checksum: None,
            size: None,
            modified_time: Some(modified_time),
            trashed: false,
        };
        st.entries.insert(
            file_id.clone(),
            StoredEntry {
                meta: meta.clone(),
                content: Vec::new(),
                exports: HashMap::new(),
            },
        );
        st.changes.push(RemoteChange {
            file_id,
            removed: false,
            file: Some(meta.clone()),
        });
        meta
    }

    /// Simulates a Google Workspace native document on Drive with optional export payloads.
    pub async fn seed_workspace_doc(
        &self,
        id: Option<&str>,
        name: &str,
        parent_id: &str,
        mime_type: &str,
        exports: HashMap<String, Vec<u8>>,
        modified_time: i64,
    ) -> RemoteFile {
        let mut st = self.state.write().await;
        let file_id = match id {
            Some(explicit) => explicit.to_string(),
            None => {
                let n = st.next_id;
                st.next_id += 1;
                format!("remote-ws-{n}")
            }
        };
        let meta = RemoteFile {
            id: file_id.clone(),
            name: name.to_string(),
            parents: vec![parent_id.to_string()],
            mime_type: mime_type.to_string(),
            md5_checksum: None,
            size: None,
            modified_time: Some(modified_time),
            trashed: false,
        };
        st.entries.insert(
            file_id.clone(),
            StoredEntry {
                meta: meta.clone(),
                content: Vec::new(),
                exports,
            },
        );
        st.changes.push(RemoteChange {
            file_id,
            removed: false,
            file: Some(meta.clone()),
        });
        meta
    }

    /// Simulates a remote content edit by another client.
    pub async fn remote_modify_file(
        &self,
        file_id: &str,
        new_content: &[u8],
        new_modified_time: i64,
    ) -> Result<RemoteFile, DriveError> {
        let mut st = self.state.write().await;
        let entry = st
            .entries
            .get_mut(file_id)
            .ok_or_else(|| DriveError::NotFound(file_id.to_string()))?;
        entry.content = new_content.to_vec();
        entry.meta.md5_checksum = Some(md5_bytes(new_content));
        entry.meta.size = Some(new_content.len() as u64);
        entry.meta.modified_time = Some(new_modified_time);
        entry.meta.trashed = false;
        let updated = entry.meta.clone();
        st.changes.push(RemoteChange {
            file_id: file_id.to_string(),
            removed: false,
            file: Some(updated.clone()),
        });
        Ok(updated)
    }

    /// Simulates a remote rename and/or folder move by another client.
    pub async fn remote_move_or_rename(
        &self,
        file_id: &str,
        new_name: Option<&str>,
        new_parent_id: Option<&str>,
        new_modified_time: i64,
    ) -> Result<RemoteFile, DriveError> {
        let mut st = self.state.write().await;
        let entry = st
            .entries
            .get_mut(file_id)
            .ok_or_else(|| DriveError::NotFound(file_id.to_string()))?;
        if let Some(name) = new_name {
            entry.meta.name = name.to_string();
        }
        if let Some(parent) = new_parent_id {
            entry.meta.parents = vec![parent.to_string()];
        }
        entry.meta.modified_time = Some(new_modified_time);
        let updated = entry.meta.clone();
        st.changes.push(RemoteChange {
            file_id: file_id.to_string(),
            removed: false,
            file: Some(updated.clone()),
        });
        Ok(updated)
    }

    /// Simulates a remote trash event by another client.
    pub async fn remote_trash(&self, file_id: &str) -> Result<(), DriveError> {
        let mut st = self.state.write().await;
        let entry = st
            .entries
            .get_mut(file_id)
            .ok_or_else(|| DriveError::NotFound(file_id.to_string()))?;
        entry.meta.trashed = true;
        let updated = entry.meta.clone();
        st.changes.push(RemoteChange {
            file_id: file_id.to_string(),
            removed: false,
            file: Some(updated),
        });
        Ok(())
    }

    /// Simulates permanent remote removal by another client.
    pub async fn remote_remove(&self, file_id: &str) -> Result<(), DriveError> {
        let mut st = self.state.write().await;
        st.entries
            .remove(file_id)
            .ok_or_else(|| DriveError::NotFound(file_id.to_string()))?;
        st.changes.push(RemoteChange {
            file_id: file_id.to_string(),
            removed: true,
            file: None,
        });
        Ok(())
    }

    /// Clears the change log (useful when setting up initial pre-reconcile state).
    pub async fn clear_changes(&self) {
        self.state.write().await.changes.clear();
    }

    fn pop_injected_error(st: &mut MockState) -> Result<(), DriveError> {
        if let Some(err) = st.injected_errors.pop_front() {
            return Err(err);
        }
        Ok(())
    }
}

#[async_trait]
impl DriveBackend for MockDriveBackend {
    async fn about(&self) -> Result<DriveAbout, DriveError> {
        let mut st = self.state.write().await;
        Self::pop_injected_error(&mut st)?;
        Ok(DriveAbout {
            display_name: Some("Mock User".to_string()),
            email_address: Some("mock@example.com".to_string()),
        })
    }

    async fn resolve_root_id(&self, root_ref: &str) -> Result<String, DriveError> {
        let mut st = self.state.write().await;
        Self::pop_injected_error(&mut st)?;
        if root_ref == "root" {
            return Ok(MOCK_ROOT_ID.to_string());
        }
        if st.entries.contains_key(root_ref) {
            return Ok(root_ref.to_string());
        }
        Err(DriveError::NotFound(root_ref.to_string()))
    }

    async fn get_start_page_token(&self) -> Result<String, DriveError> {
        let mut st = self.state.write().await;
        Self::pop_injected_error(&mut st)?;
        Ok(st.changes.len().to_string())
    }

    async fn list_changes(&self, page_token: &str) -> Result<ChangePage, DriveError> {
        let mut st = self.state.write().await;
        Self::pop_injected_error(&mut st)?;
        let offset: usize = page_token.parse().map_err(|_| DriveError::InvalidRequest {
            status: 400,
            message: format!("invalid mock page token: {page_token}"),
        })?;

        if offset >= st.changes.len() {
            return Ok(ChangePage {
                changes: Vec::new(),
                next_page_token: None,
                new_start_page_token: Some(st.changes.len().to_string()),
            });
        }

        let end = (offset + st.change_page_size).min(st.changes.len());
        let slice = st.changes[offset..end].to_vec();
        if end < st.changes.len() {
            Ok(ChangePage {
                changes: slice,
                next_page_token: Some(end.to_string()),
                new_start_page_token: None,
            })
        } else {
            Ok(ChangePage {
                changes: slice,
                next_page_token: None,
                new_start_page_token: Some(st.changes.len().to_string()),
            })
        }
    }

    async fn list_all_files(&self, root_id: &str) -> Result<Vec<RemoteFile>, DriveError> {
        let mut st = self.state.write().await;
        Self::pop_injected_error(&mut st)?;

        let mut children_by_parent: HashMap<&str, Vec<&RemoteFile>> = HashMap::new();
        for entry in st.entries.values() {
            if entry.meta.trashed || entry.meta.id == root_id {
                continue;
            }
            for parent in &entry.meta.parents {
                children_by_parent
                    .entry(parent.as_str())
                    .or_default()
                    .push(&entry.meta);
            }
        }

        let mut queue: VecDeque<String> = VecDeque::new();
        let mut visited_folders: HashSet<String> = HashSet::new();
        let mut seen_ids: HashSet<String> = HashSet::new();
        let mut files = Vec::new();

        queue.push_back(root_id.to_string());
        visited_folders.insert(root_id.to_string());

        while let Some(folder_id) = queue.pop_front() {
            if let Some(children) = children_by_parent.get(folder_id.as_str()) {
                for child in children {
                    if child.is_folder() && visited_folders.insert(child.id.clone()) {
                        queue.push_back(child.id.clone());
                    }
                    if seen_ids.insert(child.id.clone()) {
                        files.push((*child).clone());
                    }
                }
            }
        }

        files.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(files)
    }

    async fn get_file(&self, file_id: &str) -> Result<RemoteFile, DriveError> {
        let mut st = self.state.write().await;
        Self::pop_injected_error(&mut st)?;
        st.entries
            .get(file_id)
            .map(|e| e.meta.clone())
            .ok_or_else(|| DriveError::NotFound(file_id.to_string()))
    }

    async fn create_folder(&self, name: &str, parent_id: &str) -> Result<RemoteFile, DriveError> {
        let mut st = self.state.write().await;
        Self::pop_injected_error(&mut st)?;
        if !st.entries.contains_key(parent_id) {
            return Err(DriveError::NotFound(format!("parent {parent_id}")));
        }

        let n = st.next_id;
        st.next_id += 1;
        let id = format!("dir-{n}");
        let meta = RemoteFile {
            id: id.clone(),
            name: name.to_string(),
            parents: vec![parent_id.to_string()],
            mime_type: FOLDER_MIME_TYPE.to_string(),
            md5_checksum: None,
            size: None,
            modified_time: Some(chrono::Utc::now().timestamp()),
            trashed: false,
        };
        st.entries.insert(
            id.clone(),
            StoredEntry {
                meta: meta.clone(),
                content: Vec::new(),
                exports: HashMap::new(),
            },
        );
        st.changes.push(RemoteChange {
            file_id: id,
            removed: false,
            file: Some(meta.clone()),
        });
        st.ops.push(MockOp::CreateFolder {
            name: name.to_string(),
            parent_id: parent_id.to_string(),
        });
        Ok(meta)
    }

    async fn upload_new_file(
        &self,
        name: &str,
        parent_id: &str,
        local_path: &Path,
        mime_type: &str,
        modified_time: Option<i64>,
        resumable: bool,
    ) -> Result<RemoteFile, DriveError> {
        let content = tokio::fs::read(local_path)
            .await
            .map_err(|e| DriveError::Io(format!("read {}: {e}", local_path.display())))?;

        let mut st = self.state.write().await;
        Self::pop_injected_error(&mut st)?;
        if !st.entries.contains_key(parent_id) {
            return Err(DriveError::NotFound(format!("parent {parent_id}")));
        }

        let n = st.next_id;
        st.next_id += 1;
        let id = format!("file-{n}");
        let meta = RemoteFile {
            id: id.clone(),
            name: name.to_string(),
            parents: vec![parent_id.to_string()],
            mime_type: mime_type.to_string(),
            md5_checksum: Some(md5_bytes(&content)),
            size: Some(content.len() as u64),
            modified_time: Some(modified_time.unwrap_or_else(|| chrono::Utc::now().timestamp())),
            trashed: false,
        };
        st.entries.insert(
            id.clone(),
            StoredEntry {
                meta: meta.clone(),
                content,
                exports: HashMap::new(),
            },
        );
        st.changes.push(RemoteChange {
            file_id: id,
            removed: false,
            file: Some(meta.clone()),
        });
        st.ops.push(MockOp::UploadNew {
            name: name.to_string(),
            parent_id: parent_id.to_string(),
            resumable,
        });
        Ok(meta)
    }

    async fn update_file_content(
        &self,
        file_id: &str,
        local_path: &Path,
        mime_type: &str,
        modified_time: Option<i64>,
        resumable: bool,
    ) -> Result<RemoteFile, DriveError> {
        let content = tokio::fs::read(local_path)
            .await
            .map_err(|e| DriveError::Io(format!("read {}: {e}", local_path.display())))?;

        let mut st = self.state.write().await;
        Self::pop_injected_error(&mut st)?;
        let entry = st
            .entries
            .get_mut(file_id)
            .ok_or_else(|| DriveError::NotFound(file_id.to_string()))?;
        entry.content = content;
        entry.meta.mime_type = mime_type.to_string();
        entry.meta.md5_checksum = Some(md5_bytes(&entry.content));
        entry.meta.size = Some(entry.content.len() as u64);
        entry.meta.modified_time =
            Some(modified_time.unwrap_or_else(|| chrono::Utc::now().timestamp()));
        entry.meta.trashed = false;
        let updated = entry.meta.clone();

        st.changes.push(RemoteChange {
            file_id: file_id.to_string(),
            removed: false,
            file: Some(updated.clone()),
        });
        st.ops.push(MockOp::UpdateContent {
            file_id: file_id.to_string(),
            resumable,
        });
        Ok(updated)
    }

    async fn move_or_rename_file(
        &self,
        file_id: &str,
        new_name: Option<&str>,
        add_parent: Option<&str>,
        remove_parent: Option<&str>,
    ) -> Result<RemoteFile, DriveError> {
        let mut st = self.state.write().await;
        Self::pop_injected_error(&mut st)?;
        let entry = st
            .entries
            .get_mut(file_id)
            .ok_or_else(|| DriveError::NotFound(file_id.to_string()))?;

        if let Some(name) = new_name {
            entry.meta.name = name.to_string();
        }
        if let Some(rm) = remove_parent {
            entry.meta.parents.retain(|p| p != rm);
        }
        if let Some(add) = add_parent
            && !entry.meta.parents.iter().any(|p| p == add)
        {
            entry.meta.parents.push(add.to_string());
        }
        let updated = entry.meta.clone();

        st.changes.push(RemoteChange {
            file_id: file_id.to_string(),
            removed: false,
            file: Some(updated.clone()),
        });
        st.ops.push(MockOp::MoveOrRename {
            file_id: file_id.to_string(),
            new_name: new_name.map(str::to_string),
            add_parent: add_parent.map(str::to_string),
            remove_parent: remove_parent.map(str::to_string),
        });
        Ok(updated)
    }

    async fn trash_file(&self, file_id: &str) -> Result<(), DriveError> {
        let mut st = self.state.write().await;
        Self::pop_injected_error(&mut st)?;
        let entry = st
            .entries
            .get_mut(file_id)
            .ok_or_else(|| DriveError::NotFound(file_id.to_string()))?;
        entry.meta.trashed = true;
        let updated = entry.meta.clone();

        st.changes.push(RemoteChange {
            file_id: file_id.to_string(),
            removed: false,
            file: Some(updated),
        });
        st.ops.push(MockOp::Trash {
            file_id: file_id.to_string(),
        });
        Ok(())
    }

    async fn delete_file(&self, file_id: &str) -> Result<(), DriveError> {
        let mut st = self.state.write().await;
        Self::pop_injected_error(&mut st)?;
        st.entries
            .remove(file_id)
            .ok_or_else(|| DriveError::NotFound(file_id.to_string()))?;
        st.changes.push(RemoteChange {
            file_id: file_id.to_string(),
            removed: true,
            file: None,
        });
        st.ops.push(MockOp::Delete {
            file_id: file_id.to_string(),
        });
        Ok(())
    }

    async fn download_file(&self, file_id: &str, dest_path: &Path) -> Result<String, DriveError> {
        let (bytes, force_mismatch) = {
            let mut st = self.state.write().await;
            Self::pop_injected_error(&mut st)?;
            let entry = st
                .entries
                .get(file_id)
                .ok_or_else(|| DriveError::NotFound(file_id.to_string()))?;
            let bytes = entry.content.clone();
            let mismatch = st.force_download_md5_mismatch;
            st.ops.push(MockOp::Download {
                file_id: file_id.to_string(),
            });
            (bytes, mismatch)
        };

        tokio::fs::write(dest_path, &bytes)
            .await
            .map_err(|e| DriveError::Io(format!("write {}: {e}", dest_path.display())))?;

        if force_mismatch {
            Ok("00000000000000000000000000000000".to_string())
        } else {
            Ok(md5_bytes(&bytes))
        }
    }

    async fn export_file(
        &self,
        file_id: &str,
        export_mime_type: &str,
        dest_path: &Path,
    ) -> Result<String, DriveError> {
        let bytes = {
            let mut st = self.state.write().await;
            Self::pop_injected_error(&mut st)?;
            let entry = st
                .entries
                .get(file_id)
                .ok_or_else(|| DriveError::NotFound(file_id.to_string()))?;
            let payload = entry
                .exports
                .get(export_mime_type)
                .cloned()
                .ok_or_else(|| DriveError::InvalidRequest {
                    status: 400,
                    message: format!(
                        "export mime '{export_mime_type}' unavailable for mock doc {file_id}"
                    ),
                })?;
            st.ops.push(MockOp::Export {
                file_id: file_id.to_string(),
                mime_type: export_mime_type.to_string(),
            });
            payload
        };

        tokio::fs::write(dest_path, &bytes)
            .await
            .map_err(|e| DriveError::Io(format!("write {}: {e}", dest_path.display())))?;

        Ok(md5_bytes(&bytes))
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tokio_util::sync::CancellationToken;

    use super::*;
    use crate::drive_client::retry::RetryingDriveBackend;

    #[tokio::test]
    async fn retry_decorator_recovers_from_transient_errors() {
        let mock = MockDriveBackend::new();
        mock.push_error(DriveError::RateLimited {
            retry_after_secs: Some(0),
            message: "429".into(),
        })
        .await;
        mock.push_error(DriveError::ServerError {
            status: 503,
            message: "unavailable".into(),
        })
        .await;

        let retrying = RetryingDriveBackend::new(
            mock,
            4,
            Duration::from_millis(5),
            Duration::from_millis(20),
            CancellationToken::new(),
        );

        let root = retrying.resolve_root_id("root").await.unwrap();
        assert_eq!(root, MOCK_ROOT_ID);
    }

    #[tokio::test]
    async fn retry_decorator_does_not_retry_non_retryable_errors() {
        let mock = MockDriveBackend::new();
        mock.push_error(DriveError::NotFound("missing".into()))
            .await;
        // Second error should never be popped if first failed immediately without retry.
        mock.push_error(DriveError::Auth("should not be reached".into()))
            .await;

        let retrying = RetryingDriveBackend::new(
            mock.clone(),
            5,
            Duration::from_millis(5),
            Duration::from_millis(20),
            CancellationToken::new(),
        );

        let err = retrying.get_file("missing").await.unwrap_err();
        assert!(matches!(err, DriveError::NotFound(_)));
        // Verify the second queued error is still unconsumed.
        let second_err = mock.get_file("missing").await.unwrap_err();
        assert!(matches!(second_err, DriveError::Auth(_)));
    }

    #[tokio::test]
    async fn mock_list_all_files_scopes_to_root_subtree() {
        let mock = MockDriveBackend::new();
        let sub = mock
            .seed_remote_folder(Some("sub-1"), "sub", MOCK_ROOT_ID, 1)
            .await;
        mock.seed_remote_file(Some("in-root"), "a.txt", MOCK_ROOT_ID, b"a", 1)
            .await;
        mock.seed_remote_file(Some("in-sub"), "b.txt", &sub.id, b"b", 1)
            .await;
        mock.seed_remote_file(Some("orphan"), "shared.txt", "unrelated-owner", b"x", 1)
            .await;

        let listed = mock.list_all_files(MOCK_ROOT_ID).await.unwrap();
        let ids: Vec<&str> = listed.iter().map(|f| f.id.as_str()).collect();
        assert_eq!(ids, vec!["in-root", "in-sub", "sub-1"]);
    }
}
