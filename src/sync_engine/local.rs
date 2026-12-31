//! Handling of debounced local filesystem events (Local -> Cloud).

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use crate::db::models::{FileRecord, SyncStatus};
use crate::drive_client::{DriveBackend, DriveError};
use crate::error::SyncError;
use crate::hash::{EMPTY_FILE_MD5, get_file_mtime, hash_file_md5};
use crate::sync_engine::SyncEngine;
use crate::sync_engine::paths::{file_name_of_rel, parent_rel_path, rel_path_from_abs};
use crate::sync_engine::workspace::is_workspace_native;

impl<B: DriveBackend> SyncEngine<B> {
    /// Processes a batch of debounced local filesystem event paths.
    pub async fn handle_local_paths(&self, raw_paths: Vec<PathBuf>) -> Result<(), SyncError> {
        let _guard = self.sync_lock.lock().await;
        let root_id = self.ensure_root_id().await?;

        let ignore_file = self.config.sync_dir.join(".gdriveignore");
        if raw_paths.iter().any(|p| p == &ignore_file) {
            self.reload_ignore().await?;
        }

        let mut candidate_rels: HashSet<String> = HashSet::new();
        for abs in raw_paths {
            let Some(rel) = rel_path_from_abs(&self.config.sync_dir, &abs) else {
                continue;
            };
            if self.in_flight.is_suppressed(Path::new(&rel)) {
                continue;
            }
            let is_dir = abs.is_dir();
            if self.is_ignored(&rel, is_dir).await {
                continue;
            }
            candidate_rels.insert(rel.clone());

            if is_dir {
                for item in self.walk_subtree_rel(&rel).await? {
                    if !self.in_flight.is_suppressed(Path::new(&item)) {
                        candidate_rels.insert(item);
                    }
                }
            }
        }

        if candidate_rels.is_empty() {
            return Ok(());
        }
        tracing::debug!(
            paths = candidate_rels.len(),
            "processing local filesystem changes"
        );

        let mut existing_dirs: Vec<String> = Vec::new();
        let mut existing_files: Vec<String> = Vec::new();
        let mut missing_tracked_dirs: Vec<FileRecord> = Vec::new();
        let mut missing_tracked_files: Vec<FileRecord> = Vec::new();

        for rel in candidate_rels {
            let abs = self.config.sync_dir.join(&rel);
            match tokio::fs::symlink_metadata(&abs).await {
                Ok(m) if m.file_type().is_symlink() => continue,
                Ok(m) if m.is_dir() => existing_dirs.push(rel),
                Ok(m) if m.is_file() => existing_files.push(rel),
                Ok(_) => continue,
                Err(_) => {
                    if let Some(rec) = self.db.get_by_path(&rel).await? {
                        if rec.is_dir {
                            missing_tracked_dirs.push(rec);
                        } else {
                            missing_tracked_files.push(rec);
                        }
                    }
                }
            }
        }

        existing_dirs.sort_by(|a, b| {
            a.matches('/')
                .count()
                .cmp(&b.matches('/').count())
                .then_with(|| a.cmp(b))
        });
        existing_files.sort();

        // Detect directory renames/moves before creating or deleting folders.
        self.detect_dir_renames(
            &existing_dirs,
            &mut missing_tracked_dirs,
            &mut missing_tracked_files,
            &root_id,
        )
        .await?;

        // Detect file renames/moves while caching computed MD5s so new files aren't hashed twice.
        let precomputed_md5s = self
            .detect_file_renames(&mut existing_files, &mut missing_tracked_files, &root_id)
            .await?;

        // Create any remaining untracked directories shallowest-first.
        for dir_rel in existing_dirs {
            if self.db.get_by_path(&dir_rel).await?.is_none() {
                self.ensure_remote_dir_path(&dir_rel, &root_id).await?;
            }
        }

        // Upload or update remaining existing files.
        for file_rel in existing_files {
            let abs = self.config.sync_dir.join(&file_rel);
            if !abs.is_file() {
                continue;
            }
            if let Some(rec) = self.db.get_by_path(&file_rel).await? {
                if is_workspace_native(&rec.mime_type) {
                    tracing::warn!(
                        path = %file_rel,
                        "skipping local modification upload for read-only exported Google Workspace document"
                    );
                    continue;
                }
                let local_md5 = match precomputed_md5s.get(&file_rel) {
                    Some(m) => m.clone(),
                    None => hash_file_md5(abs.clone()).await?,
                };
                if rec.md5_checksum.as_deref() == Some(local_md5.as_str()) {
                    let local_mtime = get_file_mtime(abs).await.ok();
                    if local_mtime != rec.local_mtime {
                        let mut updated = rec;
                        updated.local_mtime = local_mtime;
                        self.db.upsert_file(updated).await?;
                    }
                    continue;
                }
                self.push_updated_file_inner(&rec, &local_md5, true).await?;
            } else {
                let cached = precomputed_md5s.get(&file_rel).cloned();
                self.push_new_file(&file_rel, &root_id, cached).await?;
            }
        }

        // Process remaining deletions (deepest-first; skip children covered by a deleted parent dir).
        let deleted_dir_prefixes: Vec<String> = missing_tracked_dirs
            .iter()
            .map(|d| format!("{}/", d.local_rel_path))
            .collect();

        missing_tracked_files.sort_by_key(|a| std::cmp::Reverse(a.local_rel_path.len()));
        for file_rec in missing_tracked_files {
            if deleted_dir_prefixes
                .iter()
                .any(|p| file_rec.local_rel_path.starts_with(p))
            {
                continue;
            }
            match self.remove_remote_item(&file_rec.file_id).await {
                Ok(()) | Err(SyncError::Drive(DriveError::NotFound(_))) => {}
                Err(e) => return Err(e),
            }
            self.db.delete_by_id(&file_rec.file_id).await?;
        }

        missing_tracked_dirs.sort_by_key(|a| std::cmp::Reverse(a.local_rel_path.len()));
        for dir_rec in missing_tracked_dirs {
            match self.remove_remote_item(&dir_rec.file_id).await {
                Ok(()) | Err(SyncError::Drive(DriveError::NotFound(_))) => {}
                Err(e) => return Err(e),
            }
            self.db.delete_subtree(&dir_rec.local_rel_path).await?;
        }

        Ok(())
    }

    async fn detect_dir_renames(
        &self,
        existing_dirs: &[String],
        missing_tracked_dirs: &mut Vec<FileRecord>,
        missing_tracked_files: &mut Vec<FileRecord>,
        root_id: &str,
    ) -> Result<(), SyncError> {
        if missing_tracked_dirs.is_empty() {
            return Ok(());
        }

        let mut untracked_new_dirs: Vec<String> = Vec::new();
        for dir_rel in existing_dirs {
            if self.db.get_by_path(dir_rel).await?.is_none() {
                untracked_new_dirs.push(dir_rel.clone());
            }
        }
        if untracked_new_dirs.is_empty() {
            return Ok(());
        }

        // Cache subtree file signatures once per candidate directory.
        let mut cand_sigs: HashMap<String, Vec<(String, String)>> =
            HashMap::with_capacity(untracked_new_dirs.len());
        for cand_dir in &untracked_new_dirs {
            let cand_sub = self.walk_subtree_rel(cand_dir).await?;
            let cand_prefix = format!("{cand_dir}/");
            let mut files = Vec::new();
            for p in cand_sub {
                let abs = self.config.sync_dir.join(&p);
                if abs.is_file()
                    && let Some(sub) = p.strip_prefix(&cand_prefix)
                {
                    let md5 = hash_file_md5(abs).await?;
                    files.push((sub.to_string(), md5));
                }
            }
            cand_sigs.insert(cand_dir.clone(), files);
        }

        let mut matched_missing_dir_ids: HashSet<String> = HashSet::new();
        let mut matched_new_dirs: HashSet<String> = HashSet::new();
        let mut moved_old_file_ids: HashSet<String> = HashSet::new();

        for missing_dir in missing_tracked_dirs.iter() {
            let old_descendants = self
                .db
                .list_descendants(&missing_dir.local_rel_path)
                .await?;
            let old_prefix = format!("{}/", missing_dir.local_rel_path);
            let old_file_sigs: HashMap<String, String> = old_descendants
                .iter()
                .filter(|d| !d.is_dir)
                .filter_map(|d| {
                    let sub = d.local_rel_path.strip_prefix(&old_prefix)?.to_string();
                    let md5 = d.md5_checksum.clone()?;
                    Some((sub, md5))
                })
                .collect();

            let matched_target = untracked_new_dirs.iter().find(|cand_dir| {
                if matched_new_dirs.contains(*cand_dir) {
                    return false;
                }
                let cand_files = &cand_sigs[*cand_dir];
                if !old_file_sigs.is_empty() && !cand_files.is_empty() {
                    cand_files
                        .iter()
                        .any(|(sub, md5)| old_file_sigs.get(sub) == Some(md5))
                } else {
                    old_file_sigs.is_empty()
                        && cand_files.is_empty()
                        && missing_tracked_dirs.len() == 1
                        && untracked_new_dirs.len() == 1
                }
            });

            if let Some(new_dir_rel) = matched_target.cloned() {
                let new_parent_id = match parent_rel_path(&new_dir_rel) {
                    Some(p) => self.ensure_remote_dir_path(p, root_id).await?,
                    None => root_id.to_string(),
                };
                let new_name = file_name_of_rel(&new_dir_rel);
                let add_parent = if missing_dir.parent_id.as_deref() != Some(new_parent_id.as_str())
                {
                    Some(new_parent_id.as_str())
                } else {
                    None
                };
                let remove_parent = if add_parent.is_some() {
                    missing_dir.parent_id.as_deref()
                } else {
                    None
                };

                self.backend
                    .move_or_rename_file(
                        &missing_dir.file_id,
                        Some(new_name),
                        add_parent,
                        remove_parent,
                    )
                    .await?;
                self.db
                    .rename_subtree(
                        &missing_dir.file_id,
                        &missing_dir.local_rel_path,
                        &new_dir_rel,
                        Some(new_parent_id),
                    )
                    .await?;

                matched_missing_dir_ids.insert(missing_dir.file_id.clone());
                matched_new_dirs.insert(new_dir_rel);
                for d in old_descendants {
                    moved_old_file_ids.insert(d.file_id);
                }
            }
        }

        missing_tracked_dirs.retain(|d| !matched_missing_dir_ids.contains(&d.file_id));
        missing_tracked_files.retain(|f| !moved_old_file_ids.contains(&f.file_id));
        Ok(())
    }

    async fn detect_file_renames(
        &self,
        existing_files: &mut Vec<String>,
        missing_tracked_files: &mut Vec<FileRecord>,
        root_id: &str,
    ) -> Result<HashMap<String, String>, SyncError> {
        let mut precomputed_md5s = HashMap::new();
        if missing_tracked_files.is_empty() {
            return Ok(precomputed_md5s);
        }

        let mut untracked_existing_files: Vec<(String, String)> = Vec::new();
        for f_rel in existing_files.iter() {
            if self.db.get_by_path(f_rel).await?.is_none() {
                let abs = self.config.sync_dir.join(f_rel);
                if abs.is_file() {
                    let md5 = hash_file_md5(abs).await?;
                    precomputed_md5s.insert(f_rel.clone(), md5.clone());
                    untracked_existing_files.push((f_rel.clone(), md5));
                }
            }
        }

        let mut matched_missing_file_ids: HashSet<String> = HashSet::new();
        let mut moved_target_files: HashSet<String> = HashSet::new();
        for missing_file in missing_tracked_files.iter() {
            if is_workspace_native(&missing_file.mime_type) {
                continue;
            }
            let Some(ref expected_md5) = missing_file.md5_checksum else {
                continue;
            };
            // Empty files all share the same MD5 digest; avoid misclassifying delete+create as rename.
            if expected_md5 == EMPTY_FILE_MD5 {
                continue;
            }
            if let Some((idx, (new_rel, _))) = untracked_existing_files
                .iter()
                .enumerate()
                .find(|(_, (path, md5))| md5 == expected_md5 && !moved_target_files.contains(path))
            {
                let new_rel = new_rel.clone();
                let new_parent_id = match parent_rel_path(&new_rel) {
                    Some(p) => self.ensure_remote_dir_path(p, root_id).await?,
                    None => root_id.to_string(),
                };
                let new_name = file_name_of_rel(&new_rel);
                let add_parent =
                    if missing_file.parent_id.as_deref() != Some(new_parent_id.as_str()) {
                        Some(new_parent_id.as_str())
                    } else {
                        None
                    };
                let remove_parent = if add_parent.is_some() {
                    missing_file.parent_id.as_deref()
                } else {
                    None
                };

                let updated_remote = self
                    .backend
                    .move_or_rename_file(
                        &missing_file.file_id,
                        Some(new_name),
                        add_parent,
                        remove_parent,
                    )
                    .await?;
                let local_mtime = get_file_mtime(self.config.sync_dir.join(&new_rel))
                    .await
                    .ok();

                let mut updated_rec = missing_file.clone();
                updated_rec.local_rel_path = new_rel.clone();
                updated_rec.parent_id = Some(new_parent_id);
                updated_rec.local_mtime = local_mtime;
                updated_rec.remote_mtime = updated_remote.modified_time;
                updated_rec.sync_status = SyncStatus::Synced;
                self.db.upsert_file(updated_rec).await?;

                matched_missing_file_ids.insert(missing_file.file_id.clone());
                moved_target_files.insert(new_rel);
                untracked_existing_files.remove(idx);
            }
        }

        missing_tracked_files.retain(|f| !matched_missing_file_ids.contains(&f.file_id));
        existing_files.retain(|f| !moved_target_files.contains(f));
        Ok(precomputed_md5s)
    }
}
