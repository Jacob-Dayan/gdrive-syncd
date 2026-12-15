//! Core bidirectional Google Drive synchronization engine.

pub mod conflict;
pub mod paths;
pub mod workspace;

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use tokio::sync::{Mutex, RwLock, mpsc};
use tokio_util::sync::CancellationToken;

use crate::config::Config;
use crate::db::StateStore;
use crate::db::models::{FileRecord, SyncStatus};
use crate::drive_client::{DriveBackend, DriveError, FOLDER_MIME_TYPE, RemoteChange, RemoteFile};
use crate::error::SyncError;
use crate::hash::{get_file_mtime, hash_file_md5, set_file_mtime};
use crate::ignore_rules::{INTERNAL_TEMP_PREFIX, IgnoreMatcher};
use crate::sync_engine::conflict::preserve_local_conflict;
use crate::sync_engine::paths::{
    ResolvedRemoteItem, candidate_local_name, disambiguate_filename, file_name_of_rel,
    normalize_rel_path, parent_rel_path, rel_path_from_abs, resolve_remote_tree,
};
use crate::sync_engine::workspace::{
    WorkspaceClassification, classify_remote_mime, is_workspace_native,
};
use crate::watcher::{FilesystemWatcher, InFlightGuard, InFlightLease, WatchEvent};

/// Coordinates local filesystem events, remote Drive changes, conflict resolution, and state storage.
pub struct SyncEngine<B: DriveBackend> {
    config: Config,
    db: StateStore,
    backend: Arc<B>,
    in_flight: InFlightGuard,
    ignore: Arc<RwLock<IgnoreMatcher>>,
    sync_lock: Arc<Mutex<()>>,
    root_id: Arc<RwLock<Option<String>>>,
}

impl<B: DriveBackend> SyncEngine<B> {
    /// Creates a new [`SyncEngine`] and ensures `config.sync_dir` exists on disk.
    pub fn new(config: Config, db: StateStore, backend: Arc<B>) -> Result<Self, SyncError> {
        std::fs::create_dir_all(&config.sync_dir)?;
        let matcher = IgnoreMatcher::load(&config.sync_dir, &config.extra_ignore_patterns)?;
        let cooldown = Duration::from_millis(config.in_flight_cooldown_ms);

        Ok(Self {
            config,
            db,
            backend,
            in_flight: InFlightGuard::new(cooldown),
            ignore: Arc::new(RwLock::new(matcher)),
            sync_lock: Arc::new(Mutex::new(())),
            root_id: Arc::new(RwLock::new(None)),
        })
    }

    /// Returns a reference to the engine's [`InFlightGuard`].
    pub fn in_flight(&self) -> &InFlightGuard {
        &self.in_flight
    }

    /// Returns a reference to the underlying [`StateStore`].
    pub fn db(&self) -> &StateStore {
        &self.db
    }

    /// Reloads `.gdriveignore` and extra ignore patterns from disk.
    pub async fn reload_ignore(&self) -> Result<(), SyncError> {
        let matcher =
            IgnoreMatcher::load(&self.config.sync_dir, &self.config.extra_ignore_patterns)?;
        *self.ignore.write().await = matcher;
        Ok(())
    }

    async fn is_ignored(&self, rel_path: &str, is_dir: bool) -> bool {
        self.ignore
            .read()
            .await
            .is_ignored(Path::new(rel_path), is_dir)
    }

    async fn ensure_root_id(&self) -> Result<String, SyncError> {
        if let Some(id) = self.root_id.read().await.clone() {
            return Ok(id);
        }
        if let Some(id) = self.db.get_meta("root_folder_id").await? {
            *self.root_id.write().await = Some(id.clone());
            return Ok(id);
        }
        let resolved = self
            .backend
            .resolve_root_id(&self.config.remote_root_id)
            .await?;
        self.db.set_meta("root_folder_id", &resolved).await?;
        *self.root_id.write().await = Some(resolved.clone());
        Ok(resolved)
    }

    /// Performs a full 3-way reconciliation between `sync_dir`, Google Drive, and SQLite state.
    pub async fn reconcile_all(&self) -> Result<(), SyncError> {
        let _guard = self.sync_lock.lock().await;
        self.reload_ignore().await?;

        let root_id = self.ensure_root_id().await?;
        tracing::info!(root_id = %root_id, "fetching remote Google Drive inventory");
        // Capture start_page_token BEFORE listing files so no concurrent remote changes are missed.
        let start_token = self.backend.get_start_page_token().await?;
        let remote_files = self.backend.list_all_files(&root_id).await?;

        let db_records = self.db.list_all().await?;
        let mut db_by_id: HashMap<String, FileRecord> = db_records
            .iter()
            .cloned()
            .map(|r| (r.file_id.clone(), r))
            .collect();

        let resolved_remote = resolve_remote_tree(
            &remote_files,
            &root_id,
            &db_by_id,
            self.config.workspace_docs_mode,
        );

        let local_scan = self.scan_local_tree().await?;
        tracing::info!(
            remote_items = resolved_remote.len(),
            local_files = local_scan.files.len(),
            local_dirs = local_scan.dirs.len(),
            "reconciling local and remote files"
        );
        let local_dir_set: HashSet<String> = local_scan.dirs.iter().cloned().collect();
        let local_file_set: HashSet<String> = local_scan.files.iter().cloned().collect();

        // Step 1: Apply remote moves/renames for items tracked in DB that shifted paths offline.
        for item in &resolved_remote {
            if let Some(old_rec) = db_by_id.get(&item.file.id).cloned()
                && old_rec.local_rel_path != item.rel_path
            {
                let old_abs = self.config.sync_dir.join(&old_rec.local_rel_path);
                let new_abs = self.config.sync_dir.join(&item.rel_path);
                if old_abs.exists() && !new_abs.exists() {
                    if let Some(parent_rel) = parent_rel_path(&item.rel_path) {
                        self.ensure_local_dir(parent_rel).await?;
                    }
                    let _l1 = self
                        .in_flight
                        .acquire(PathBuf::from(&old_rec.local_rel_path));
                    let _l2 = self.in_flight.acquire(PathBuf::from(&item.rel_path));
                    tokio::fs::rename(&old_abs, &new_abs).await?;
                }
                if item.is_dir {
                    self.db
                        .rename_subtree(
                            &item.file.id,
                            &old_rec.local_rel_path,
                            &item.rel_path,
                            Some(item.parent_id.clone()),
                        )
                        .await?;
                } else {
                    let mut updated = old_rec;
                    updated.local_rel_path = item.rel_path.clone();
                    updated.parent_id = Some(item.parent_id.clone());
                    self.db.upsert_file(updated).await?;
                }
            }
        }

        // Refresh DB snapshots after offline rename alignment and re-scan local tree if anything moved.
        let db_records = self.db.list_all().await?;
        db_by_id = db_records
            .iter()
            .cloned()
            .map(|r| (r.file_id.clone(), r))
            .collect();
        let db_by_path: HashMap<String, FileRecord> = db_records
            .into_iter()
            .map(|r| (r.local_rel_path.clone(), r))
            .collect();
        let local_scan = self.scan_local_tree().await?;
        let mut local_files_remaining: HashSet<String> = local_scan.files.into_iter().collect();
        let local_dirs_set: HashSet<String> = local_scan.dirs.iter().cloned().collect();

        // Step 2: Reconcile remote directories.
        let mut remote_dir_ids_present: HashSet<String> = HashSet::new();
        for item in resolved_remote.iter().filter(|i| i.is_dir) {
            if self.is_ignored(&item.rel_path, true).await {
                continue;
            }
            remote_dir_ids_present.insert(item.file.id.clone());

            let abs = self.config.sync_dir.join(&item.rel_path);
            let tracked = db_by_id.contains_key(&item.file.id);
            let exists_locally = abs.is_dir();

            if !tracked && !exists_locally {
                self.ensure_local_dir(&item.rel_path).await?;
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
            } else if exists_locally {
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
            if !db_by_path.contains_key(local_dir)
                && !resolved_remote
                    .iter()
                    .any(|r| r.is_dir && r.rel_path == *local_dir)
            {
                self.ensure_remote_dir_path(local_dir, &root_id).await?;
            }
        }

        // Step 4: Reconcile remote files against local disk and DB.
        let mut handled_remote_ids: HashSet<String> = remote_dir_ids_present;
        for item in resolved_remote.iter().filter(|i| !i.is_dir) {
            if self.is_ignored(&item.rel_path, false).await {
                continue;
            }
            handled_remote_ids.insert(item.file.id.clone());

            let abs_path = self.config.sync_dir.join(&item.rel_path);
            let tracked = db_by_id.get(&item.file.id);
            local_files_remaining.remove(&item.rel_path);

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
                        continue;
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
                        // Local unchanged, remote updated.
                        self.pull_remote_file(
                            &item.file,
                            &item.rel_path,
                            &item.parent_id,
                            None,
                            SyncStatus::Synced,
                        )
                        .await?;
                    } else if remote_md5 == stored_md5 {
                        // Remote unchanged, local modified.
                        self.push_updated_file_inner(rec, &local_md5, false).await?;
                    } else {
                        // Both sides modified since last sync -> preserve conflict copy and pull remote.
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
                    // Missing locally: deleted offline unless remote was modified concurrently.
                    if item.export_mime.is_some()
                        || (rec.md5_checksum.is_some()
                            && item.file.md5_checksum != rec.md5_checksum)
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
                    // Untracked collision on disk at same path.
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
                    // Remote-only file -> pull.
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
        }

        // Step 5: Handle local files not present on remote.
        let mut remaining_sorted: Vec<String> = local_files_remaining.into_iter().collect();
        remaining_sorted.sort();
        for local_rel in remaining_sorted {
            if let Some(rec) = db_by_path.get(&local_rel) {
                // Tracked in DB, missing remotely -> deleted/trashed remotely while offline.
                if is_workspace_native(&rec.mime_type) {
                    self.remove_local_file_with_lease(&local_rel).await?;
                    self.db.delete_by_id(&rec.file_id).await?;
                    continue;
                }
                let abs = self.config.sync_dir.join(&local_rel);
                let local_md5 = hash_file_md5(abs).await?;
                if rec.md5_checksum.as_deref() == Some(local_md5.as_str()) {
                    self.remove_local_file_with_lease(&local_rel).await?;
                    self.db.delete_by_id(&rec.file_id).await?;
                } else {
                    // Never discard uncommitted local edits when remotely trashed!
                    tracing::info!(
                        path = %local_rel,
                        "remote deleted while local has uncommitted edits; preserving and re-uploading"
                    );
                    self.db.delete_by_id(&rec.file_id).await?;
                    self.push_new_file(&local_rel, &root_id).await?;
                }
            } else {
                // Untracked local-only file -> upload.
                self.push_new_file(&local_rel, &root_id).await?;
            }
        }

        // Step 6: Clean up tracked folders deleted on one side (deepest-first).
        let mut tracked_dirs_missing_remotely: Vec<FileRecord> = db_by_id
            .values()
            .filter(|r| r.is_dir && !handled_remote_ids.contains(&r.file_id))
            .cloned()
            .collect();
        tracked_dirs_missing_remotely.sort_by_key(|a| std::cmp::Reverse(a.local_rel_path.len()));
        for dir_rec in tracked_dirs_missing_remotely {
            let abs = self.config.sync_dir.join(&dir_rec.local_rel_path);
            if abs.is_dir() {
                let _lease = self
                    .in_flight
                    .acquire(PathBuf::from(&dir_rec.local_rel_path));
                // Only removes directory if empty, preserving any uncommitted files inside.
                if tokio::fs::remove_dir(&abs).await.is_ok() {
                    self.db.delete_by_id(&dir_rec.file_id).await?;
                } else {
                    // Re-create folder remotely if uncommitted files kept it non-empty.
                    self.db.delete_by_id(&dir_rec.file_id).await?;
                    self.ensure_remote_dir_path(&dir_rec.local_rel_path, &root_id)
                        .await?;
                }
            } else {
                self.db.delete_by_id(&dir_rec.file_id).await?;
            }
        }

        // Tracked remote dirs deleted locally while offline (deepest-first).
        let mut remote_dirs_missing_locally: Vec<&ResolvedRemoteItem> = resolved_remote
            .iter()
            .filter(|i| {
                i.is_dir
                    && db_by_id.contains_key(&i.file.id)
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

        // Remove any stale tracked file records whose files are neither local nor remote.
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

        let _ = local_dir_set;
        self.db.set_meta("start_page_token", &start_token).await?;
        self.db
            .set_meta("last_sync_at", &Utc::now().to_rfc3339())
            .await?;
        tracing::info!(start_page_token = %start_token, "reconciliation complete");

        Ok(())
    }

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

            // Walk newly created or moved directories so nested items are discovered.
            if is_dir {
                let nested = self.walk_subtree_rel(&rel).await?;
                for item in nested {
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
            let meta = tokio::fs::symlink_metadata(&abs).await;
            match meta {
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

        // Detect directory renames/moves before creating/deleting folders.
        let mut untracked_new_dirs: Vec<String> = Vec::new();
        for dir_rel in &existing_dirs {
            if self.db.get_by_path(dir_rel).await?.is_none() {
                untracked_new_dirs.push(dir_rel.clone());
            }
        }

        let mut matched_missing_dir_ids: HashSet<String> = HashSet::new();
        let mut matched_new_dirs: HashSet<String> = HashSet::new();
        let mut moved_old_file_ids: HashSet<String> = HashSet::new();

        for missing_dir in &missing_tracked_dirs {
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

            let mut matched_target: Option<String> = None;
            for cand_dir in &untracked_new_dirs {
                if matched_new_dirs.contains(cand_dir) {
                    continue;
                }
                let cand_sub = self.walk_subtree_rel(cand_dir).await?;
                let cand_prefix = format!("{cand_dir}/");
                let mut cand_files: Vec<(String, String)> = Vec::new();
                for p in cand_sub {
                    let abs = self.config.sync_dir.join(&p);
                    if abs.is_file()
                        && let Some(sub) = p.strip_prefix(&cand_prefix)
                    {
                        let md5 = hash_file_md5(abs).await?;
                        cand_files.push((sub.to_string(), md5));
                    }
                }

                let is_match = if !old_file_sigs.is_empty() && !cand_files.is_empty() {
                    cand_files
                        .iter()
                        .any(|(sub, md5)| old_file_sigs.get(sub) == Some(md5))
                } else {
                    old_file_sigs.is_empty()
                        && cand_files.is_empty()
                        && missing_tracked_dirs.len() == 1
                        && untracked_new_dirs.len() == 1
                };

                if is_match {
                    matched_target = Some(cand_dir.clone());
                    break;
                }
            }

            if let Some(new_dir_rel) = matched_target {
                let new_parent_id = match parent_rel_path(&new_dir_rel) {
                    Some(p) => self.ensure_remote_dir_path(p, &root_id).await?,
                    None => root_id.clone(),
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

        // Detect file renames/moves by matching missing tracked files against untracked existing files via MD5.
        let mut untracked_existing_files: Vec<(String, String)> = Vec::new();
        for f_rel in &existing_files {
            if self.db.get_by_path(f_rel).await?.is_none() {
                let abs = self.config.sync_dir.join(f_rel);
                if abs.is_file() {
                    let md5 = hash_file_md5(abs).await?;
                    untracked_existing_files.push((f_rel.clone(), md5));
                }
            }
        }

        let mut matched_missing_file_ids: HashSet<String> = HashSet::new();
        let mut moved_target_files: HashSet<String> = HashSet::new();
        for missing_file in &missing_tracked_files {
            if is_workspace_native(&missing_file.mime_type) {
                continue;
            }
            let Some(ref expected_md5) = missing_file.md5_checksum else {
                continue;
            };
            if let Some((idx, (new_rel, _))) = untracked_existing_files
                .iter()
                .enumerate()
                .find(|(_, (path, md5))| md5 == expected_md5 && !moved_target_files.contains(path))
            {
                let new_rel = new_rel.clone();
                let new_parent_id = match parent_rel_path(&new_rel) {
                    Some(p) => self.ensure_remote_dir_path(p, &root_id).await?,
                    None => root_id.clone(),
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

        // Create any remaining untracked directories shallowest-first.
        for dir_rel in existing_dirs {
            if self.db.get_by_path(&dir_rel).await?.is_none() {
                self.ensure_remote_dir_path(&dir_rel, &root_id).await?;
            }
        }

        // Upload or update existing files.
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
                let local_md5 = hash_file_md5(abs.clone()).await?;
                if rec.md5_checksum.as_deref() == Some(local_md5.as_str()) {
                    // Loop prevention MD5 guard: content unchanged, skip upload!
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
                self.push_new_file(&file_rel, &root_id).await?;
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

    /// Polls Google Drive `changes.list` using the persisted `pageToken` and applies remote changes.
    pub async fn poll_remote_changes(&self) -> Result<(), SyncError> {
        let Some(mut page_token) = self.db.get_meta("start_page_token").await? else {
            return self.reconcile_all().await;
        };

        let _guard = self.sync_lock.lock().await;
        let root_id = self.ensure_root_id().await?;
        tracing::debug!(page_token = %page_token, "polling remote Drive changes");

        let mut raw_changes: Vec<RemoteChange> = Vec::new();
        let new_start_token: String;

        loop {
            let page = self.backend.list_changes(&page_token).await?;
            raw_changes.extend(page.changes);
            if let Some(next) = page.next_page_token {
                page_token = next;
            } else if let Some(start) = page.new_start_page_token {
                new_start_token = start;
                break;
            } else {
                new_start_token = page_token;
                break;
            }
        }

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

        // Collapse multiple changes for the same file_id keeping the latest state.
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

        // Verify ancestor membership under root_id for active items; items moved out of root count as removals.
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

        // Partition active items into directories (shallowest-first) and files (shallowest-first).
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

        // Step 1: Apply active directories (creates and remote folder renames/moves).
        for (dir, _) in active_dirs {
            let Some(parent_id) = dir.parents.first().cloned() else {
                continue;
            };
            let existing = self.db.get_by_id(&dir.id).await?;
            let target_rel = self
                .resolve_single_remote_rel_path(&dir, &parent_id, &root_id, None, existing.as_ref())
                .await?;

            if self.is_ignored(&target_rel, true).await {
                continue;
            }

            if let Some(old_rec) = existing {
                if old_rec.local_rel_path != target_rel {
                    let old_abs = self.config.sync_dir.join(&old_rec.local_rel_path);
                    let new_abs = self.config.sync_dir.join(&target_rel);

                    let descendants = self.db.list_descendants(&old_rec.local_rel_path).await?;
                    let mut leases: Vec<InFlightLease> = Vec::new();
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

        // Step 2: Apply active files (creates, updates, remote renames/moves, conflicts).
        for (file, _, export_mime) in active_non_dirs {
            let Some(parent_id) = file.parents.first().cloned() else {
                continue;
            };
            let export_ext = export_mime.and_then(|_| {
                match classify_remote_mime(&file.mime_type, self.config.workspace_docs_mode) {
                    WorkspaceClassification::Exportable { ext, .. } => Some(ext),
                    _ => None,
                }
            });

            let existing = self.db.get_by_id(&file.id).await?;
            let target_rel = self
                .resolve_single_remote_rel_path(
                    &file,
                    &parent_id,
                    &root_id,
                    export_ext,
                    existing.as_ref(),
                )
                .await?;

            if self.is_ignored(&target_rel, false).await {
                continue;
            }

            // Handle remote rename or folder move before content comparison.
            let mut tracked_after_move = existing.clone();
            if let Some(ref old_rec) = existing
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
                moved_rec.parent_id = Some(parent_id.clone());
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
                            &file,
                            &target_rel,
                            &parent_id,
                            export_mime,
                            SyncStatus::Synced,
                        )
                        .await?;
                    }
                    continue;
                }

                let local_md5 = hash_file_md5(abs_path.clone()).await?;
                if file.md5_checksum.as_deref() == Some(local_md5.as_str()) {
                    let local_mtime = get_file_mtime(abs_path).await.ok();
                    self.db
                        .upsert_file(FileRecord {
                            file_id: file.id,
                            local_rel_path: target_rel,
                            parent_id: Some(parent_id),
                            mime_type: file.mime_type,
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
                    self.pull_remote_file(&file, &target_rel, &parent_id, None, SyncStatus::Synced)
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
                    self.pull_remote_file(
                        &file,
                        &target_rel,
                        &parent_id,
                        None,
                        SyncStatus::Conflict,
                    )
                    .await?;
                }
            } else {
                self.pull_remote_file(
                    &file,
                    &target_rel,
                    &parent_id,
                    export_mime,
                    SyncStatus::Synced,
                )
                .await?;
            }
        }

        // Step 3: Process remote deletions / trashes (files first, then directories deepest-first).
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

        // Include tracked descendants of trashed folders even if Drive only emitted a folder-level trash event.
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
            let abs = self.config.sync_dir.join(&file_rec.local_rel_path);
            if !abs.is_file() || is_workspace_native(&file_rec.mime_type) {
                if abs.is_file() {
                    self.remove_local_file_with_lease(&file_rec.local_rel_path)
                        .await?;
                }
                self.db.delete_by_id(&file_rec.file_id).await?;
                continue;
            }

            let local_md5 = hash_file_md5(abs).await?;
            if file_rec.md5_checksum.as_deref() == Some(local_md5.as_str()) {
                self.remove_local_file_with_lease(&file_rec.local_rel_path)
                    .await?;
                self.db.delete_by_id(&file_rec.file_id).await?;
            } else {
                // Do not discard uncommitted local edits when remotely trashed!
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
                    self.push_new_file(&file_rec.local_rel_path, &root_id)
                        .await?;
                }
            }
        }

        dir_removals.sort_by_key(|a| std::cmp::Reverse(a.local_rel_path.len()));
        for dir_rec in dir_removals {
            let abs = self.config.sync_dir.join(&dir_rec.local_rel_path);
            if abs.is_dir() {
                let _lease = self
                    .in_flight
                    .acquire(PathBuf::from(&dir_rec.local_rel_path));
                // `remove_dir` only succeeds if empty, safely preserving any uncommitted local files.
                let _ = tokio::fs::remove_dir(&abs).await;
            }
            self.db.delete_subtree(&dir_rec.local_rel_path).await?;
        }

        self.db
            .set_meta("start_page_token", &new_start_token)
            .await?;
        self.db
            .set_meta("last_sync_at", &Utc::now().to_rfc3339())
            .await?;

        Ok(())
    }

    /// Runs the continuous daemon event loop until `shutdown` is cancelled.
    pub async fn run_daemon(&self, shutdown: CancellationToken) -> Result<(), SyncError> {
        tracing::info!(
            sync_dir = %self.config.sync_dir.display(),
            "starting gdrive-syncd daemon; running initial reconciliation"
        );

        tokio::select! {
            _ = shutdown.cancelled() => {
                tracing::info!("shutdown signal received during initial reconciliation; stopping cleanly");
                return Ok(());
            }
            res = self.reconcile_all() => {
                res?;
            }
        }

        let (tx, mut rx) = mpsc::unbounded_channel();
        let _watcher = FilesystemWatcher::start(
            &self.config.sync_dir,
            Duration::from_millis(self.config.debounce_ms),
            tx,
        )?;

        let mut poll_interval =
            tokio::time::interval(Duration::from_secs(self.config.poll_interval_secs));
        poll_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        // Consume immediate first tick since reconcile_all just completed.
        poll_interval.tick().await;

        tracing::info!(
            sync_dir = %self.config.sync_dir.display(),
            poll_interval_secs = self.config.poll_interval_secs,
            debounce_ms = self.config.debounce_ms,
            "sync daemon ready and watching for changes"
        );

        loop {
            tokio::select! {
                _ = shutdown.cancelled() => {
                    tracing::info!("shutdown signal received; stopping sync daemon");
                    break;
                }
                maybe_ev = rx.recv() => {
                    match maybe_ev {
                        Some(WatchEvent::Paths(paths)) => {
                            tokio::select! {
                                _ = shutdown.cancelled() => {
                                    tracing::info!("shutdown signal received during local sync; stopping daemon");
                                    break;
                                }
                                res = self.handle_local_paths(paths) => {
                                    if let Err(err) = res {
                                        tracing::error!(error = %err, "failed handling local filesystem changes");
                                    }
                                }
                            }
                        }
                        Some(WatchEvent::Rescan) => {
                            tracing::warn!("watcher missed events; triggering full reconciliation");
                            tokio::select! {
                                _ = shutdown.cancelled() => {
                                    tracing::info!("shutdown signal received during rescan; stopping daemon");
                                    break;
                                }
                                res = self.reconcile_all() => {
                                    if let Err(err) = res {
                                        tracing::error!(error = %err, "full reconciliation after watcher rescan failed");
                                    }
                                }
                            }
                        }
                        None => {
                            tracing::warn!("filesystem watcher channel closed; stopping daemon");
                            break;
                        }
                    }
                }
                _ = poll_interval.tick() => {
                    tokio::select! {
                        _ = shutdown.cancelled() => {
                            tracing::info!("shutdown signal received during remote poll; stopping daemon");
                            break;
                        }
                        res = self.poll_remote_changes() => {
                            if let Err(err) = res {
                                tracing::error!(error = %err, "failed polling remote Drive changes");
                            }
                        }
                    }
                    self.in_flight.prune_expired();
                }
            }
        }

        Ok(())
    }

    async fn pull_remote_file(
        &self,
        remote: &RemoteFile,
        rel_path: &str,
        parent_id: &str,
        export_mime: Option<&str>,
        status: SyncStatus,
    ) -> Result<(), SyncError> {
        if let Some(parent_rel) = parent_rel_path(rel_path) {
            self.ensure_local_dir(parent_rel).await?;
        }

        let abs_path = self.config.sync_dir.join(rel_path);
        let parent_abs = abs_path
            .parent()
            .unwrap_or(&self.config.sync_dir)
            .to_path_buf();

        let _lease = self.in_flight.acquire(PathBuf::from(rel_path));

        // Stage download into a private (0600) same-filesystem TempPath so any early error
        // automatically unlinks the partial file on drop.
        let temp_path = tokio::task::spawn_blocking(move || {
            tempfile::Builder::new()
                .prefix(INTERNAL_TEMP_PREFIX)
                .tempfile_in(&parent_abs)
                .map(|named| named.into_temp_path())
        })
        .await
        .map_err(|e| SyncError::Other(format!("temp file creation task panicked: {e}")))??;

        tracing::info!(
            path = %rel_path,
            size_bytes = ?remote.size,
            export = export_mime.is_some(),
            "pulling remote file"
        );

        let downloaded_md5 = match export_mime {
            Some(mime) => {
                self.backend
                    .export_file(&remote.id, mime, &temp_path)
                    .await?
            }
            None => self.backend.download_file(&remote.id, &temp_path).await?,
        };

        if export_mime.is_none()
            && let Some(ref expected) = remote.md5_checksum
            && !downloaded_md5.eq_ignore_ascii_case(expected)
        {
            return Err(SyncError::Integrity {
                path: abs_path,
                expected: expected.clone(),
                actual: downloaded_md5,
            });
        }

        if let Some(remote_ts) = remote.modified_time {
            set_file_mtime(temp_path.to_path_buf(), remote_ts).await?;
        }

        let abs_path_for_persist = abs_path.clone();
        tokio::task::spawn_blocking(move || temp_path.persist(&abs_path_for_persist))
            .await
            .map_err(|e| SyncError::Other(format!("temp file persist task panicked: {e}")))?
            .map_err(|e| SyncError::Io(e.error))?;
        tracing::debug!(path = %rel_path, "saved remote file");

        let local_mtime = get_file_mtime(abs_path).await.ok();

        self.db
            .upsert_file(FileRecord {
                file_id: remote.id.clone(),
                local_rel_path: rel_path.to_string(),
                parent_id: Some(parent_id.to_string()),
                mime_type: remote.mime_type.clone(),
                is_dir: false,
                md5_checksum: Some(downloaded_md5),
                local_mtime,
                remote_mtime: remote.modified_time,
                sync_status: status,
            })
            .await?;

        Ok(())
    }

    async fn push_new_file(&self, rel_path: &str, root_id: &str) -> Result<(), SyncError> {
        let abs_path = self.config.sync_dir.join(rel_path);
        let meta = tokio::fs::metadata(&abs_path).await?;
        let resumable = meta.len() >= self.config.resumable_upload_threshold_bytes;
        tracing::info!(
            path = %rel_path,
            size_bytes = meta.len(),
            resumable,
            "uploading new file"
        );
        let local_mtime = get_file_mtime(abs_path.clone()).await.ok();
        let local_md5 = hash_file_md5(abs_path.clone()).await?;
        let mime_type = guess_mime(rel_path);

        let parent_id = match parent_rel_path(rel_path) {
            Some(p) => self.ensure_remote_dir_path(p, root_id).await?,
            None => root_id.to_string(),
        };
        let file_name = file_name_of_rel(rel_path);

        let uploaded = self
            .backend
            .upload_new_file(
                file_name,
                &parent_id,
                &abs_path,
                &mime_type,
                local_mtime,
                resumable,
            )
            .await?;

        self.db
            .upsert_file(FileRecord {
                file_id: uploaded.id,
                local_rel_path: rel_path.to_string(),
                parent_id: Some(parent_id),
                mime_type: uploaded.mime_type,
                is_dir: false,
                md5_checksum: uploaded.md5_checksum.or(Some(local_md5)),
                local_mtime,
                remote_mtime: uploaded.modified_time,
                sync_status: SyncStatus::Synced,
            })
            .await?;

        Ok(())
    }

    async fn push_updated_file_inner(
        &self,
        rec: &FileRecord,
        local_md5: &str,
        check_remote_conflict: bool,
    ) -> Result<(), SyncError> {
        let root_id = self.ensure_root_id().await?;
        let abs_path = self.config.sync_dir.join(&rec.local_rel_path);

        if check_remote_conflict {
            match self.backend.get_file(&rec.file_id).await {
                Ok(remote) if !remote.trashed => {
                    if remote.md5_checksum != rec.md5_checksum
                        && remote.md5_checksum.as_deref() != Some(local_md5)
                    {
                        tracing::warn!(
                            path = %rec.local_rel_path,
                            "pre-upload conflict detected; preserving local copy and pulling remote"
                        );
                        preserve_local_conflict(
                            &self.config.sync_dir,
                            Path::new(&rec.local_rel_path),
                            &self.in_flight,
                        )
                        .await?;
                        let parent_id = remote
                            .parents
                            .first()
                            .cloned()
                            .or_else(|| rec.parent_id.clone())
                            .unwrap_or(root_id);
                        return self
                            .pull_remote_file(
                                &remote,
                                &rec.local_rel_path,
                                &parent_id,
                                None,
                                SyncStatus::Conflict,
                            )
                            .await;
                    }
                }
                Ok(_) | Err(DriveError::NotFound(_)) => {
                    tracing::warn!(
                        path = %rec.local_rel_path,
                        "remote file missing/trashed before local upload; preserving edits as new remote file"
                    );
                    self.db.delete_by_id(&rec.file_id).await?;
                    return self.push_new_file(&rec.local_rel_path, &root_id).await;
                }
                Err(e) => return Err(e.into()),
            }
        }

        let meta = tokio::fs::metadata(&abs_path).await?;
        let resumable = meta.len() >= self.config.resumable_upload_threshold_bytes;
        tracing::info!(
            path = %rec.local_rel_path,
            size_bytes = meta.len(),
            resumable,
            "updating remote file"
        );
        let local_mtime = get_file_mtime(abs_path.clone()).await.ok();
        let mime_type = guess_mime(&rec.local_rel_path);

        let updated = self
            .backend
            .update_file_content(&rec.file_id, &abs_path, &mime_type, local_mtime, resumable)
            .await?;

        self.db
            .upsert_file(FileRecord {
                file_id: updated.id,
                local_rel_path: rec.local_rel_path.clone(),
                parent_id: rec.parent_id.clone(),
                mime_type: updated.mime_type,
                is_dir: false,
                md5_checksum: updated.md5_checksum.or_else(|| Some(local_md5.to_string())),
                local_mtime,
                remote_mtime: updated.modified_time,
                sync_status: SyncStatus::Synced,
            })
            .await?;

        Ok(())
    }

    async fn remove_remote_item(&self, file_id: &str) -> Result<(), SyncError> {
        tracing::info!(
            file_id,
            trash = self.config.trash_on_delete,
            "removing remote item"
        );
        if self.config.trash_on_delete {
            self.backend.trash_file(file_id).await?;
        } else {
            self.backend.delete_file(file_id).await?;
        }
        Ok(())
    }

    async fn remove_local_file_with_lease(&self, rel_path: &str) -> Result<(), SyncError> {
        let abs = self.config.sync_dir.join(rel_path);
        let _lease = self.in_flight.acquire(PathBuf::from(rel_path));
        match tokio::fs::remove_file(&abs).await {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e.into()),
        }
    }

    async fn ensure_local_dir(&self, rel_path: &str) -> Result<(), SyncError> {
        if rel_path.is_empty() {
            return Ok(());
        }
        let mut current_rel = PathBuf::new();
        for segment in rel_path.split('/') {
            if segment.is_empty() {
                continue;
            }
            current_rel.push(segment);
            let abs = self.config.sync_dir.join(&current_rel);
            if !abs.is_dir() {
                let _lease = self.in_flight.acquire(current_rel.clone());
                tokio::fs::create_dir_all(&abs).await?;
            }
        }
        Ok(())
    }

    async fn ensure_remote_dir_path(
        &self,
        rel_path: &str,
        root_id: &str,
    ) -> Result<String, SyncError> {
        if rel_path.is_empty() {
            return Ok(root_id.to_string());
        }
        if let Some(rec) = self.db.get_by_path(rel_path).await?
            && rec.is_dir
        {
            return Ok(rec.file_id);
        }

        let mut current_parent_id = root_id.to_string();
        let mut current_rel = String::new();
        for segment in rel_path.split('/') {
            if segment.is_empty() {
                continue;
            }
            if !current_rel.is_empty() {
                current_rel.push('/');
            }
            current_rel.push_str(segment);

            if let Some(rec) = self.db.get_by_path(&current_rel).await? {
                current_parent_id = rec.file_id;
                continue;
            }

            let created = self
                .backend
                .create_folder(segment, &current_parent_id)
                .await?;
            self.db
                .upsert_file(FileRecord {
                    file_id: created.id.clone(),
                    local_rel_path: current_rel.clone(),
                    parent_id: Some(current_parent_id.clone()),
                    mime_type: FOLDER_MIME_TYPE.to_string(),
                    is_dir: true,
                    md5_checksum: None,
                    local_mtime: None,
                    remote_mtime: created.modified_time,
                    sync_status: SyncStatus::Synced,
                })
                .await?;
            current_parent_id = created.id;
        }
        Ok(current_parent_id)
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
            // Ancestor folder wasn't in DB yet; resolve its full relative path recursively.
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

        // Keep existing disambiguated name if file already belongs to this path/parent.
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

    async fn scan_local_tree(&self) -> Result<LocalTreeScan, SyncError> {
        self.walk_from_rel(None).await
    }

    async fn walk_subtree_rel(&self, start_rel: &str) -> Result<Vec<String>, SyncError> {
        let scan = self.walk_from_rel(Some(start_rel.to_string())).await?;
        let mut all = scan.dirs;
        all.extend(scan.files);
        Ok(all)
    }

    async fn walk_from_rel(&self, start_rel: Option<String>) -> Result<LocalTreeScan, SyncError> {
        let sync_dir = self.config.sync_dir.clone();
        let ignore = self.ignore.read().await.clone();

        tokio::task::spawn_blocking(move || -> Result<LocalTreeScan, SyncError> {
            let mut dirs = Vec::new();
            let mut files = Vec::new();
            let start_abs = match &start_rel {
                Some(rel) => sync_dir.join(rel),
                None => sync_dir.clone(),
            };
            if !start_abs.exists() {
                return Ok(LocalTreeScan { dirs, files });
            }

            let mut stack = vec![start_abs];
            while let Some(dir) = stack.pop() {
                let entries = match std::fs::read_dir(&dir) {
                    Ok(e) => e,
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(err) => return Err(err.into()),
                };
                for entry in entries {
                    let entry = entry?;
                    let path = entry.path();
                    let file_type = entry.file_type()?;
                    if file_type.is_symlink() {
                        continue;
                    }
                    let stripped = match path.strip_prefix(&sync_dir) {
                        Ok(s) => s,
                        Err(_) => continue,
                    };
                    let rel = match normalize_rel_path(stripped) {
                        Ok(r) if !r.is_empty() => r,
                        _ => continue,
                    };
                    let is_dir = file_type.is_dir();
                    if ignore.is_ignored(Path::new(&rel), is_dir) {
                        continue;
                    }
                    if is_dir {
                        dirs.push(rel);
                        stack.push(path);
                    } else if file_type.is_file() {
                        files.push(rel);
                    }
                }
            }

            dirs.sort_by(|a, b| {
                a.matches('/')
                    .count()
                    .cmp(&b.matches('/').count())
                    .then_with(|| a.cmp(b))
            });
            files.sort();
            Ok(LocalTreeScan { dirs, files })
        })
        .await
        .map_err(|e| SyncError::Other(format!("directory scan task panicked: {e}")))?
    }
}

struct LocalTreeScan {
    dirs: Vec<String>,
    files: Vec<String>,
}

fn guess_mime(rel_path: &str) -> String {
    mime_guess::from_path(rel_path)
        .first_or_octet_stream()
        .essence_str()
        .to_string()
}
