//! Full 3-way reconciliation between `sync_dir`, Google Drive, and the SQLite state store.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use chrono::Utc;

use crate::db::models::{FileRecord, SyncStatus};
use crate::drive_client::DriveBackend;
use crate::error::SyncError;
use crate::hash::{get_file_mtime, hash_file_md5};
use crate::sync_engine::SyncEngine;
use crate::sync_engine::conflict::preserve_local_conflict;
use crate::sync_engine::paths::{ResolvedRemoteItem, parent_rel_path, resolve_remote_tree};
use crate::sync_engine::workspace::is_workspace_native;

impl<B: DriveBackend> SyncEngine<B> {
    /// Performs a full 3-way reconciliation between `sync_dir`, Google Drive, and SQLite state.
    pub async fn reconcile_all(&self) -> Result<(), SyncError> {
        let _guard = self.sync_lock.lock().await;
        self.reload_ignore().await?;

        let root_id = self.ensure_root_id().await?;
        tracing::info!(root_id = %root_id, "fetching remote Google Drive inventory");

        // Capture start_page_token BEFORE listing files so no concurrent remote changes are missed.
        let start_token = self.backend.get_start_page_token().await?;
        let remote_files = self.backend.list_all_files(&root_id).await?;

        let mut db_records = self.db.list_all().await?;
        let resolved_remote = {
            let db_by_id: HashMap<String, FileRecord> = db_records
                .iter()
                .map(|r| (r.file_id.clone(), r.clone()))
                .collect();
            resolve_remote_tree(
                &remote_files,
                &root_id,
                &db_by_id,
                self.config.workspace_docs_mode,
            )
        };

        let mut local_scan = self.scan_local_tree().await?;
        tracing::info!(
            remote_items = resolved_remote.len(),
            local_files = local_scan.files.len(),
            local_dirs = local_scan.dirs.len(),
            "reconciling local and remote files"
        );

        // Step 1: Apply remote moves/renames for items tracked in DB that shifted paths offline.
        if self
            .align_offline_moves(&resolved_remote, &db_records)
            .await?
        {
            db_records = self.db.list_all().await?;
            local_scan = self.scan_local_tree().await?;
        }

        let db_by_id: HashMap<&str, &FileRecord> =
            db_records.iter().map(|r| (r.file_id.as_str(), r)).collect();
        let db_by_path: HashMap<&str, &FileRecord> = db_records
            .iter()
            .map(|r| (r.local_rel_path.as_str(), r))
            .collect();

        let local_file_set: HashSet<String> = local_scan.files.iter().cloned().collect();
        let mut local_files_remaining: HashSet<String> = local_scan.files.into_iter().collect();
        let local_dirs_set: HashSet<String> = local_scan.dirs.iter().cloned().collect();

        // Step 2: Reconcile remote directories.
        let mut remote_dir_ids_present = HashSet::new();
        let mut remote_dir_paths = HashSet::new();
        for item in resolved_remote.iter().filter(|i| i.is_dir) {
            if self.is_ignored(&item.rel_path, true).await {
                continue;
            }
            remote_dir_ids_present.insert(item.file.id.clone());
            remote_dir_paths.insert(item.rel_path.as_str());

            let abs = self.config.sync_dir.join(&item.rel_path);
            let tracked = db_by_id.contains_key(item.file.id.as_str());
            let exists_locally = abs.is_dir();

            if !tracked && !exists_locally {
                self.ensure_local_dir(&item.rel_path).await?;
            }
            if (!tracked && !exists_locally) || exists_locally {
                self.db
                    .upsert_file(FileRecord {
                        file_id: item.file.id.clone(),
                        local_rel_path: item.rel_path.clone(),
                        parent_id: Some(item.parent_id.clone()),
                        mime_type: item.file.mime_type.clone(),
                        is_dir: true,
                        md5_checksum: None,
                        local_mtime: None,
                        remote_mtime: item.file.modified_time,
                        sync_status: SyncStatus::Synced,
                    })
                    .await?;
            }
        }

        // Step 3: Create untracked local directories remotely (shallowest-first).
        for local_dir in &local_scan.dirs {
            if !db_by_path.contains_key(local_dir.as_str())
                && !remote_dir_paths.contains(local_dir.as_str())
            {
                self.ensure_remote_dir_path(local_dir, &root_id).await?;
            }
        }

        // Step 4: Reconcile remote files against local disk and DB.
        let mut handled_remote_ids = remote_dir_ids_present;
        for item in resolved_remote.iter().filter(|i| !i.is_dir) {
            if self.is_ignored(&item.rel_path, false).await {
                continue;
            }
            handled_remote_ids.insert(item.file.id.clone());
            local_files_remaining.remove(&item.rel_path);

            let tracked = db_by_id.get(item.file.id.as_str()).copied();
            if let Err(err) = self.reconcile_remote_file(item, tracked).await {
                if Self::is_fatal_sync_error(&err) {
                    return Err(err);
                }
                self.record_file_error(
                    tracked,
                    Some(&item.file.id),
                    &item.rel_path,
                    Some(&item.parent_id),
                    Some(&item.file.mime_type),
                    &err,
                )
                .await?;
            }
        }

        // Step 5: Handle local files not present on remote.
        let mut remaining_sorted: Vec<String> = local_files_remaining.into_iter().collect();
        remaining_sorted.sort();
        for local_rel in remaining_sorted {
            let tracked = db_by_path.get(local_rel.as_str()).copied();
            let res = if let Some(rec) = tracked {
                self.reconcile_missing_remote_file(rec, &local_rel, &root_id)
                    .await
            } else {
                self.push_new_file(&local_rel, &root_id, None).await
            };
            if let Err(err) = res {
                if Self::is_fatal_sync_error(&err) {
                    return Err(err);
                }
                self.record_file_error(
                    tracked,
                    tracked.map(|r| r.file_id.as_str()),
                    &local_rel,
                    tracked.and_then(|r| r.parent_id.as_deref()),
                    tracked.map(|r| r.mime_type.as_str()),
                    &err,
                )
                .await?;
            }
        }

        // Step 6: Clean up tracked folders deleted on one side (deepest-first) and stale DB rows.
        self.cleanup_deleted_dirs_and_stale_rows(
            &db_records,
            &resolved_remote,
            &db_by_id,
            &handled_remote_ids,
            &local_dirs_set,
            &local_file_set,
            &root_id,
        )
        .await?;

        self.db.set_meta("start_page_token", &start_token).await?;
        self.db
            .set_meta("last_sync_at", &Utc::now().to_rfc3339())
            .await?;
        tracing::info!(start_page_token = %start_token, "reconciliation complete");

        Ok(())
    }

    async fn align_offline_moves(
        &self,
        resolved_remote: &[ResolvedRemoteItem],
        db_records: &[FileRecord],
    ) -> Result<bool, SyncError> {
        let db_by_id: HashMap<&str, &FileRecord> =
            db_records.iter().map(|r| (r.file_id.as_str(), r)).collect();
        // Track effective DB paths in memory so descendants updated by `rename_subtree`
        // are skipped instead of triggering redundant per-file DB upserts.
        let mut current_paths: HashMap<String, String> = db_records
            .iter()
            .map(|r| (r.file_id.clone(), r.local_rel_path.clone()))
            .collect();
        let mut any_moved = false;

        for item in resolved_remote {
            let Some(old_rec) = db_by_id.get(item.file.id.as_str()).copied() else {
                continue;
            };
            let Some(current_rel) = current_paths.get(&item.file.id).cloned() else {
                continue;
            };
            if current_rel == item.rel_path {
                continue;
            }

            any_moved = true;
            let old_abs = self.config.sync_dir.join(&current_rel);
            let new_abs = self.config.sync_dir.join(&item.rel_path);
            if old_abs.exists() && !new_abs.exists() {
                if let Some(parent_rel) = parent_rel_path(&item.rel_path) {
                    self.ensure_local_dir(parent_rel).await?;
                }
                let _l1 = self.in_flight.acquire(PathBuf::from(&current_rel));
                let _l2 = self.in_flight.acquire(PathBuf::from(&item.rel_path));
                tokio::fs::rename(&old_abs, &new_abs).await?;
            }

            if item.is_dir {
                self.db
                    .rename_subtree(
                        &item.file.id,
                        &current_rel,
                        &item.rel_path,
                        Some(item.parent_id.clone()),
                    )
                    .await?;
                let old_prefix = format!("{current_rel}/");
                current_paths.insert(item.file.id.clone(), item.rel_path.clone());
                for path in current_paths.values_mut() {
                    if let Some(suffix) = path.strip_prefix(&old_prefix) {
                        *path = format!("{}/{suffix}", item.rel_path);
                    }
                }
            } else {
                let mut updated = old_rec.clone();
                updated.local_rel_path = item.rel_path.clone();
                updated.parent_id = Some(item.parent_id.clone());
                self.db.upsert_file(updated).await?;
                current_paths.insert(item.file.id.clone(), item.rel_path.clone());
            }
        }

        Ok(any_moved)
    }

    async fn reconcile_remote_file(
        &self,
        item: &ResolvedRemoteItem,
        tracked: Option<&FileRecord>,
    ) -> Result<(), SyncError> {
        let abs_path = self.config.sync_dir.join(&item.rel_path);

        match (tracked, abs_path.is_file()) {
            (Some(rec), true) => {
                if item.export_mime.is_some() {
                    if rec.remote_mtime != item.file.modified_time {
                        self.pull_remote_file(
                            &item.file,
                            &item.rel_path,
                            &item.parent_id,
                            item.export_mime,
                            SyncStatus::Synced,
                        )
                        .await?;
                    }
                    return Ok(());
                }

                let local_md5 = hash_file_md5(abs_path.clone()).await?;
                let remote_md5 = item.file.md5_checksum.as_deref();
                let stored_md5 = rec.md5_checksum.as_deref();

                if remote_md5 == Some(local_md5.as_str()) {
                    let local_mtime = get_file_mtime(abs_path).await.ok();
                    self.db
                        .upsert_file(FileRecord {
                            file_id: item.file.id.clone(),
                            local_rel_path: item.rel_path.clone(),
                            parent_id: Some(item.parent_id.clone()),
                            mime_type: item.file.mime_type.clone(),
                            is_dir: false,
                            md5_checksum: Some(local_md5),
                            local_mtime,
                            remote_mtime: item.file.modified_time,
                            sync_status: SyncStatus::Synced,
                        })
                        .await?;
                } else if stored_md5 == Some(local_md5.as_str()) {
                    self.pull_remote_file(
                        &item.file,
                        &item.rel_path,
                        &item.parent_id,
                        None,
                        SyncStatus::Synced,
                    )
                    .await?;
                } else if remote_md5 == stored_md5 {
                    self.push_updated_file_inner(rec, &local_md5, false).await?;
                } else {
                    tracing::warn!(
                        path = %item.rel_path,
                        "divergent edits detected during reconciliation; preserving conflict copy"
                    );
                    preserve_local_conflict(
                        &self.config.sync_dir,
                        Path::new(&item.rel_path),
                        &self.in_flight,
                    )
                    .await?;
                    self.pull_remote_file(
                        &item.file,
                        &item.rel_path,
                        &item.parent_id,
                        None,
                        SyncStatus::Conflict,
                    )
                    .await?;
                }
            }
            (Some(rec), false) => {
                if item.export_mime.is_some()
                    || (rec.md5_checksum.is_some() && item.file.md5_checksum != rec.md5_checksum)
                {
                    self.pull_remote_file(
                        &item.file,
                        &item.rel_path,
                        &item.parent_id,
                        item.export_mime,
                        SyncStatus::Synced,
                    )
                    .await?;
                } else {
                    self.remove_remote_item(&item.file.id).await?;
                    self.db.delete_by_id(&item.file.id).await?;
                }
            }
            (None, true) => {
                if item.export_mime.is_some() {
                    preserve_local_conflict(
                        &self.config.sync_dir,
                        Path::new(&item.rel_path),
                        &self.in_flight,
                    )
                    .await?;
                    self.pull_remote_file(
                        &item.file,
                        &item.rel_path,
                        &item.parent_id,
                        item.export_mime,
                        SyncStatus::Conflict,
                    )
                    .await?;
                } else {
                    let local_md5 = hash_file_md5(abs_path.clone()).await?;
                    if item.file.md5_checksum.as_deref() == Some(local_md5.as_str()) {
                        let local_mtime = get_file_mtime(abs_path).await.ok();
                        self.db
                            .upsert_file(FileRecord {
                                file_id: item.file.id.clone(),
                                local_rel_path: item.rel_path.clone(),
                                parent_id: Some(item.parent_id.clone()),
                                mime_type: item.file.mime_type.clone(),
                                is_dir: false,
                                md5_checksum: Some(local_md5),
                                local_mtime,
                                remote_mtime: item.file.modified_time,
                                sync_status: SyncStatus::Synced,
                            })
                            .await?;
                    } else {
                        preserve_local_conflict(
                            &self.config.sync_dir,
                            Path::new(&item.rel_path),
                            &self.in_flight,
                        )
                        .await?;
                        self.pull_remote_file(
                            &item.file,
                            &item.rel_path,
                            &item.parent_id,
                            None,
                            SyncStatus::Conflict,
                        )
                        .await?;
                    }
                }
            }
            (None, false) => {
                self.pull_remote_file(
                    &item.file,
                    &item.rel_path,
                    &item.parent_id,
                    item.export_mime,
                    SyncStatus::Synced,
                )
                .await?;
            }
        }

        Ok(())
    }

    async fn reconcile_missing_remote_file(
        &self,
        rec: &FileRecord,
        local_rel: &str,
        root_id: &str,
    ) -> Result<(), SyncError> {
        if is_workspace_native(&rec.mime_type) {
            self.remove_local_file_with_lease(local_rel).await?;
            self.db.delete_by_id(&rec.file_id).await?;
            return Ok(());
        }

        let abs = self.config.sync_dir.join(local_rel);
        let local_md5 = hash_file_md5(abs).await?;
        if rec.md5_checksum.as_deref() == Some(local_md5.as_str()) {
            self.remove_local_file_with_lease(local_rel).await?;
            self.db.delete_by_id(&rec.file_id).await?;
        } else {
            // Never discard uncommitted local edits when remotely trashed.
            tracing::info!(
                path = %local_rel,
                "remote deleted while local has uncommitted edits; preserving and re-uploading"
            );
            self.db.delete_by_id(&rec.file_id).await?;
            self.push_new_file(local_rel, root_id, Some(local_md5))
                .await?;
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn cleanup_deleted_dirs_and_stale_rows(
        &self,
        db_records: &[FileRecord],
        resolved_remote: &[ResolvedRemoteItem],
        db_by_id: &HashMap<&str, &FileRecord>,
        handled_remote_ids: &HashSet<String>,
        local_dirs_set: &HashSet<String>,
        local_file_set: &HashSet<String>,
        root_id: &str,
    ) -> Result<(), SyncError> {
        let mut tracked_dirs_missing_remotely: Vec<&FileRecord> = db_records
            .iter()
            .filter(|r| r.is_dir && !handled_remote_ids.contains(&r.file_id))
            .collect();
        tracked_dirs_missing_remotely.sort_by_key(|a| std::cmp::Reverse(a.local_rel_path.len()));

        for dir_rec in tracked_dirs_missing_remotely {
            let abs = self.config.sync_dir.join(&dir_rec.local_rel_path);
            if abs.is_dir() {
                let _lease = self
                    .in_flight
                    .acquire(PathBuf::from(&dir_rec.local_rel_path));
                if tokio::fs::remove_dir(&abs).await.is_ok() {
                    self.db.delete_by_id(&dir_rec.file_id).await?;
                } else {
                    self.db.delete_by_id(&dir_rec.file_id).await?;
                    self.ensure_remote_dir_path(&dir_rec.local_rel_path, root_id)
                        .await?;
                }
            } else {
                self.db.delete_by_id(&dir_rec.file_id).await?;
            }
        }

        let mut remote_dirs_missing_locally: Vec<&ResolvedRemoteItem> = resolved_remote
            .iter()
            .filter(|i| {
                i.is_dir
                    && db_by_id.contains_key(i.file.id.as_str())
                    && !local_dirs_set.contains(&i.rel_path)
                    && !self.config.sync_dir.join(&i.rel_path).is_dir()
            })
            .collect();
        remote_dirs_missing_locally.sort_by_key(|a| std::cmp::Reverse(a.depth));

        for dir_item in remote_dirs_missing_locally {
            let descendants = self.db.list_descendants(&dir_item.rel_path).await?;
            let has_surviving_child = descendants
                .iter()
                .any(|d| self.config.sync_dir.join(&d.local_rel_path).exists());
            if !has_surviving_child {
                self.remove_remote_item(&dir_item.file.id).await?;
                self.db.delete_by_id(&dir_item.file.id).await?;
            } else {
                self.ensure_local_dir(&dir_item.rel_path).await?;
            }
        }

        let current_db = self.db.list_all().await?;
        for rec in current_db {
            if !rec.is_dir
                && !handled_remote_ids.contains(&rec.file_id)
                && !local_file_set.contains(&rec.local_rel_path)
                && !self.config.sync_dir.join(&rec.local_rel_path).exists()
            {
                self.db.delete_by_id(&rec.file_id).await?;
            }
        }

        Ok(())
    }
}
