//! Polling and applying remote Google Drive `changes.list` updates (Cloud -> Local).

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use chrono::Utc;

use crate::db::models::{FileRecord, SyncStatus};
use crate::drive_client::{DriveBackend, DriveError, RemoteChange, RemoteFile};
use crate::error::SyncError;
use crate::hash::{get_file_mtime, hash_file_md5};
use crate::sync_engine::SyncEngine;
use crate::sync_engine::conflict::preserve_local_conflict;
use crate::sync_engine::paths::{
    candidate_local_name, disambiguate_filename, file_name_of_rel, parent_rel_path,
};
use crate::sync_engine::workspace::{
    WorkspaceClassification, classify_remote_mime, is_workspace_native,
};
use crate::watcher::InFlightLease;

impl<B: DriveBackend> SyncEngine<B> {
    /// Polls Google Drive `changes.list` using the persisted `pageToken` and applies remote changes.
    pub async fn poll_remote_changes(&self) -> Result<(), SyncError> {
        let Some(page_token) = self.db.get_meta("start_page_token").await? else {
            return self.reconcile_all().await;
        };

        let _guard = self.sync_lock.lock().await;
        let root_id = self.ensure_root_id().await?;
        tracing::debug!(page_token = %page_token, "polling remote Drive changes");

        let (raw_changes, new_start_token) = self.fetch_change_pages(page_token).await?;
        if raw_changes.is_empty() {
            self.db
                .set_meta("start_page_token", &new_start_token)
                .await?;
            self.db
                .set_meta("last_sync_at", &Utc::now().to_rfc3339())
                .await?;
            return Ok(());
        }
        tracing::info!(changes = raw_changes.len(), "applying remote Drive changes");

        let mut latest_by_id: HashMap<String, RemoteChange> = HashMap::new();
        for ch in raw_changes {
            latest_by_id.insert(ch.file_id.clone(), ch);
        }

        let mut active_files: HashMap<String, RemoteFile> = HashMap::new();
        let mut removals: Vec<String> = Vec::new();
        for (file_id, ch) in latest_by_id {
            if file_id == root_id {
                continue;
            }
            if ch.removed {
                removals.push(file_id);
                continue;
            }
            match ch.file {
                Some(file) if file.trashed => removals.push(file_id),
                Some(file) => {
                    active_files.insert(file_id, file);
                }
                None => removals.push(file_id),
            }
        }

        let mut remote_cache: HashMap<String, RemoteFile> = active_files.clone();
        let mut active_depths: Vec<(String, usize)> = Vec::new();
        let all_ids: Vec<String> = active_files.keys().cloned().collect();
        for id in all_ids {
            match self
                .compute_depth_under_root(&id, &root_id, &mut remote_cache)
                .await?
            {
                Some(depth) => active_depths.push((id, depth)),
                None => {
                    active_files.remove(&id);
                    removals.push(id);
                }
            }
        }

        let mut active_dirs: Vec<(RemoteFile, usize)> = Vec::new();
        let mut active_non_dirs: Vec<(RemoteFile, usize, Option<&'static str>)> = Vec::new();
        for (id, depth) in active_depths {
            if let Some(file) = active_files.remove(&id) {
                match classify_remote_mime(&file.mime_type, self.config.workspace_docs_mode) {
                    WorkspaceClassification::Folder => active_dirs.push((file, depth)),
                    WorkspaceClassification::RegularFile => {
                        active_non_dirs.push((file, depth, None));
                    }
                    WorkspaceClassification::Exportable { export_mime, .. } => {
                        active_non_dirs.push((file, depth, Some(export_mime)));
                    }
                    WorkspaceClassification::SkippedWorkspace => continue,
                }
            }
        }

        active_dirs.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.id.cmp(&b.0.id)));
        active_non_dirs.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.id.cmp(&b.0.id)));

        self.apply_remote_dirs(active_dirs, &root_id).await?;
        self.apply_remote_files(active_non_dirs, &root_id).await?;
        self.apply_remote_removals(removals, &root_id).await?;

        self.db
            .set_meta("start_page_token", &new_start_token)
            .await?;
        self.db
            .set_meta("last_sync_at", &Utc::now().to_rfc3339())
            .await?;

        Ok(())
    }

    async fn fetch_change_pages(
        &self,
        mut page_token: String,
    ) -> Result<(Vec<RemoteChange>, String), SyncError> {
        let mut raw_changes: Vec<RemoteChange> = Vec::new();
        loop {
            let page = self.backend.list_changes(&page_token).await?;
            raw_changes.extend(page.changes);
            if let Some(next) = page.next_page_token {
                page_token = next;
            } else if let Some(start) = page.new_start_page_token {
                return Ok((raw_changes, start));
            } else {
                return Ok((raw_changes, page_token));
            }
        }
    }

    async fn apply_remote_dirs(
        &self,
        active_dirs: Vec<(RemoteFile, usize)>,
        root_id: &str,
    ) -> Result<(), SyncError> {
        for (dir, _) in active_dirs {
            let Some(parent_id) = dir.parents.first().cloned() else {
                continue;
            };
            let existing = self.db.get_by_id(&dir.id).await?;
            let target_rel = self
                .resolve_single_remote_rel_path(&dir, &parent_id, root_id, None, existing.as_ref())
                .await?;

            if self.is_ignored(&target_rel, true).await {
                continue;
            }

            if let Some(old_rec) = existing {
                if old_rec.local_rel_path != target_rel {
                    let old_abs = self.config.sync_dir.join(&old_rec.local_rel_path);
                    let new_abs = self.config.sync_dir.join(&target_rel);

                    let descendants = self.db.list_descendants(&old_rec.local_rel_path).await?;
                    let mut leases: Vec<InFlightLease> =
                        Vec::with_capacity(2 + descendants.len() * 2);
                    leases.push(
                        self.in_flight
                            .acquire(PathBuf::from(&old_rec.local_rel_path)),
                    );
                    leases.push(self.in_flight.acquire(PathBuf::from(&target_rel)));

                    let old_prefix = format!("{}/", old_rec.local_rel_path);
                    for desc in &descendants {
                        leases.push(self.in_flight.acquire(PathBuf::from(&desc.local_rel_path)));
                        if let Some(suffix) = desc.local_rel_path.strip_prefix(&old_prefix) {
                            leases.push(
                                self.in_flight
                                    .acquire(PathBuf::from(format!("{target_rel}/{suffix}"))),
                            );
                        }
                    }

                    if let Some(parent_rel) = parent_rel_path(&target_rel) {
                        self.ensure_local_dir(parent_rel).await?;
                    }
                    if old_abs.is_dir() && !new_abs.exists() {
                        tokio::fs::rename(&old_abs, &new_abs).await?;
                    } else {
                        self.ensure_local_dir(&target_rel).await?;
                    }

                    self.db
                        .rename_subtree(
                            &dir.id,
                            &old_rec.local_rel_path,
                            &target_rel,
                            Some(parent_id),
                        )
                        .await?;
                }
            } else {
                self.ensure_local_dir(&target_rel).await?;
                self.db
                    .upsert_file(FileRecord {
                        file_id: dir.id,
                        local_rel_path: target_rel,
                        parent_id: Some(parent_id),
                        mime_type: dir.mime_type,
                        is_dir: true,
                        md5_checksum: None,
                        local_mtime: None,
                        remote_mtime: dir.modified_time,
                        sync_status: SyncStatus::Synced,
                    })
                    .await?;
            }
        }
        Ok(())
    }

    async fn apply_remote_files(
        &self,
        active_non_dirs: Vec<(RemoteFile, usize, Option<&'static str>)>,
        root_id: &str,
    ) -> Result<(), SyncError> {
        for (file, _, export_mime) in active_non_dirs {
            let Some(parent_id) = file.parents.first().cloned() else {
                continue;
            };
            let existing = self.db.get_by_id(&file.id).await?;
            let fallback_rel = existing
                .as_ref()
                .map(|r| r.local_rel_path.clone())
                .unwrap_or_else(|| file.name.clone());
            if let Err(err) = self
                .apply_single_remote_file(
                    &file,
                    &parent_id,
                    export_mime,
                    existing.as_ref(),
                    root_id,
                )
                .await
            {
                if Self::is_fatal_sync_error(&err) {
                    return Err(err);
                }
                self.record_file_error(
                    existing.as_ref(),
                    Some(&file.id),
                    &fallback_rel,
                    Some(&parent_id),
                    Some(&file.mime_type),
                    &err,
                )
                .await?;
            }
        }
        Ok(())
    }

    async fn apply_single_remote_file(
        &self,
        file: &RemoteFile,
        parent_id: &str,
        export_mime: Option<&'static str>,
        existing: Option<&FileRecord>,
        root_id: &str,
    ) -> Result<(), SyncError> {
        let export_ext = export_mime.and_then(|_| {
            match classify_remote_mime(&file.mime_type, self.config.workspace_docs_mode) {
                WorkspaceClassification::Exportable { ext, .. } => Some(ext),
                _ => None,
            }
        });

        let target_rel = self
            .resolve_single_remote_rel_path(file, parent_id, root_id, export_ext, existing)
            .await?;

        if self.is_ignored(&target_rel, false).await {
            return Ok(());
        }

        let mut tracked_after_move = existing.cloned();
        if let Some(old_rec) = existing
            && old_rec.local_rel_path != target_rel
        {
            let old_abs = self.config.sync_dir.join(&old_rec.local_rel_path);
            let new_abs = self.config.sync_dir.join(&target_rel);
            if let Some(parent_rel) = parent_rel_path(&target_rel) {
                self.ensure_local_dir(parent_rel).await?;
            }
            if old_abs.is_file() && !new_abs.exists() {
                let _l1 = self
                    .in_flight
                    .acquire(PathBuf::from(&old_rec.local_rel_path));
                let _l2 = self.in_flight.acquire(PathBuf::from(&target_rel));
                tokio::fs::rename(&old_abs, &new_abs).await?;
            }
            let mut moved_rec = old_rec.clone();
            moved_rec.local_rel_path = target_rel.clone();
            moved_rec.parent_id = Some(parent_id.to_string());
            self.db.upsert_file(moved_rec.clone()).await?;
            tracked_after_move = Some(moved_rec);
        }

        let abs_path = self.config.sync_dir.join(&target_rel);
        if abs_path.is_file() {
            if export_mime.is_some() {
                let unchanged = tracked_after_move
                    .as_ref()
                    .is_some_and(|r| r.remote_mtime == file.modified_time);
                if !unchanged {
                    self.pull_remote_file(
                        file,
                        &target_rel,
                        parent_id,
                        export_mime,
                        SyncStatus::Synced,
                    )
                    .await?;
                }
                return Ok(());
            }

            let local_md5 = hash_file_md5(abs_path.clone()).await?;
            if file.md5_checksum.as_deref() == Some(local_md5.as_str()) {
                let local_mtime = get_file_mtime(abs_path).await.ok();
                self.db
                    .upsert_file(FileRecord {
                        file_id: file.id.clone(),
                        local_rel_path: target_rel,
                        parent_id: Some(parent_id.to_string()),
                        mime_type: file.mime_type.clone(),
                        is_dir: false,
                        md5_checksum: Some(local_md5),
                        local_mtime,
                        remote_mtime: file.modified_time,
                        sync_status: SyncStatus::Synced,
                    })
                    .await?;
            } else if tracked_after_move
                .as_ref()
                .and_then(|r| r.md5_checksum.as_deref())
                == Some(local_md5.as_str())
            {
                self.pull_remote_file(file, &target_rel, parent_id, None, SyncStatus::Synced)
                    .await?;
            } else if let Some(ref rec) = tracked_after_move
                && rec.md5_checksum.is_some()
                && file.md5_checksum == rec.md5_checksum
            {
                // Remote only changed metadata/name/parent while content was untouched; push local edits.
                self.push_updated_file_inner(rec, &local_md5, false).await?;
            } else {
                tracing::warn!(
                    path = %target_rel,
                    "conflict on remote change: preserving local edits before pulling remote version"
                );
                preserve_local_conflict(
                    &self.config.sync_dir,
                    Path::new(&target_rel),
                    &self.in_flight,
                )
                .await?;
                self.pull_remote_file(file, &target_rel, parent_id, None, SyncStatus::Conflict)
                    .await?;
            }
        } else {
            self.pull_remote_file(
                file,
                &target_rel,
                parent_id,
                export_mime,
                SyncStatus::Synced,
            )
            .await?;
        }
        Ok(())
    }

    async fn apply_remote_removals(
        &self,
        removals: Vec<String>,
        root_id: &str,
    ) -> Result<(), SyncError> {
        let mut file_removals: Vec<FileRecord> = Vec::new();
        let mut dir_removals: Vec<FileRecord> = Vec::new();
        for id in removals {
            if let Some(rec) = self.db.get_by_id(&id).await? {
                if rec.is_dir {
                    dir_removals.push(rec);
                } else {
                    file_removals.push(rec);
                }
            }
        }

        let mut seen_file_ids: HashSet<String> =
            file_removals.iter().map(|f| f.file_id.clone()).collect();
        for dir_rec in &dir_removals {
            for desc in self.db.list_descendants(&dir_rec.local_rel_path).await? {
                if !desc.is_dir && seen_file_ids.insert(desc.file_id.clone()) {
                    file_removals.push(desc);
                }
            }
        }

        let removed_dir_ids: HashSet<String> =
            dir_removals.iter().map(|d| d.file_id.clone()).collect();

        for file_rec in file_removals {
            if let Err(err) = self
                .apply_single_remote_removal(&file_rec, &removed_dir_ids, root_id)
                .await
            {
                if Self::is_fatal_sync_error(&err) {
                    return Err(err);
                }
                self.record_file_error(
                    Some(&file_rec),
                    Some(&file_rec.file_id),
                    &file_rec.local_rel_path,
                    file_rec.parent_id.as_deref(),
                    Some(&file_rec.mime_type),
                    &err,
                )
                .await?;
            }
        }

        dir_removals.sort_by_key(|a| std::cmp::Reverse(a.local_rel_path.len()));
        for dir_rec in dir_removals {
            let abs = self.config.sync_dir.join(&dir_rec.local_rel_path);
            if abs.is_dir() {
                let _lease = self
                    .in_flight
                    .acquire(PathBuf::from(&dir_rec.local_rel_path));
                let _ = tokio::fs::remove_dir(&abs).await;
            }
            self.db.delete_subtree(&dir_rec.local_rel_path).await?;
        }

        Ok(())
    }

    async fn apply_single_remote_removal(
        &self,
        file_rec: &FileRecord,
        removed_dir_ids: &HashSet<String>,
        root_id: &str,
    ) -> Result<(), SyncError> {
        let abs = self.config.sync_dir.join(&file_rec.local_rel_path);
        if !abs.is_file() || is_workspace_native(&file_rec.mime_type) {
            if abs.is_file() {
                self.remove_local_file_with_lease(&file_rec.local_rel_path)
                    .await?;
            }
            self.db.delete_by_id(&file_rec.file_id).await?;
            return Ok(());
        }

        let local_md5 = hash_file_md5(abs).await?;
        if file_rec.md5_checksum.as_deref() == Some(local_md5.as_str()) {
            self.remove_local_file_with_lease(&file_rec.local_rel_path)
                .await?;
            self.db.delete_by_id(&file_rec.file_id).await?;
        } else {
            tracing::warn!(
                path = %file_rec.local_rel_path,
                "remote file was trashed/removed while local file has uncommitted edits; preserving local copy"
            );
            self.db.delete_by_id(&file_rec.file_id).await?;
            let parent_removed = file_rec
                .parent_id
                .as_ref()
                .is_some_and(|pid| removed_dir_ids.contains(pid));
            if !parent_removed {
                self.push_new_file(&file_rec.local_rel_path, root_id, Some(local_md5))
                    .await?;
            }
        }
        Ok(())
    }

    async fn compute_depth_under_root(
        &self,
        file_id: &str,
        root_id: &str,
        cache: &mut HashMap<String, RemoteFile>,
    ) -> Result<Option<usize>, SyncError> {
        let mut cur_id = file_id.to_string();
        let mut visited: HashSet<String> = HashSet::new();
        let mut depth = 0usize;

        loop {
            if !visited.insert(cur_id.clone()) {
                return Ok(None);
            }
            let file = if let Some(f) = cache.get(&cur_id) {
                f.clone()
            } else {
                match self.backend.get_file(&cur_id).await {
                    Ok(f) => {
                        cache.insert(cur_id.clone(), f.clone());
                        f
                    }
                    Err(DriveError::NotFound(_)) => return Ok(None),
                    Err(e) => return Err(e.into()),
                }
            };

            if file.trashed {
                return Ok(None);
            }

            let Some(parent_id) = file.parents.first().cloned() else {
                return Ok(None);
            };
            if parent_id == root_id {
                return Ok(Some(depth));
            }
            cur_id = parent_id;
            depth += 1;
        }
    }

    async fn resolve_single_remote_rel_path(
        &self,
        file: &RemoteFile,
        parent_id: &str,
        root_id: &str,
        export_ext: Option<&str>,
        existing: Option<&FileRecord>,
    ) -> Result<String, SyncError> {
        let parent_rel = if parent_id == root_id {
            String::new()
        } else if let Some(parent_rec) = self.db.get_by_id(parent_id).await? {
            parent_rec.local_rel_path
        } else {
            let remote_parent = self.backend.get_file(parent_id).await?;
            let gp_id = remote_parent
                .parents
                .first()
                .cloned()
                .unwrap_or_else(|| root_id.to_string());
            Box::pin(self.resolve_single_remote_rel_path(
                &remote_parent,
                &gp_id,
                root_id,
                None,
                None,
            ))
            .await?
        };

        let base_name = candidate_local_name(file, export_ext);
        let mut candidate = if parent_rel.is_empty() {
            base_name.clone()
        } else {
            format!("{parent_rel}/{base_name}")
        };

        if let Some(ex) = existing
            && ex.parent_id.as_deref() == Some(parent_id)
            && file_name_of_rel(&ex.local_rel_path).starts_with(&format!(
                "{} (id-",
                base_name
                    .rsplit_once('.')
                    .map(|(s, _)| s)
                    .unwrap_or(&base_name)
            ))
        {
            return Ok(ex.local_rel_path.clone());
        }

        if let Some(occupant) = self.db.get_by_path(&candidate).await?
            && occupant.file_id != file.id
        {
            let disambig = disambiguate_filename(&base_name, &file.id, file.is_folder());
            candidate = if parent_rel.is_empty() {
                disambig
            } else {
                format!("{parent_rel}/{disambig}")
            };
        }

        Ok(candidate)
    }
}
