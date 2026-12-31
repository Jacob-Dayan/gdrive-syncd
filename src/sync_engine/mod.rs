//! Core bidirectional Google Drive synchronization engine.

pub mod conflict;
mod local;
pub mod paths;
mod reconcile;
mod remote;
pub mod workspace;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{Mutex, RwLock, mpsc};
use tokio_util::sync::CancellationToken;

use crate::config::Config;
use crate::db::StateStore;
use crate::db::models::{FileRecord, SyncStatus};
use crate::drive_client::{DriveBackend, DriveError, FOLDER_MIME_TYPE, RemoteFile};
use crate::error::SyncError;
use crate::hash::{get_file_mtime, hash_file_md5, set_file_mtime};
use crate::ignore_rules::{INTERNAL_TEMP_PREFIX, IgnoreMatcher};
use crate::sync_engine::conflict::preserve_local_conflict;
use crate::sync_engine::paths::{file_name_of_rel, normalize_rel_path, parent_rel_path};
use crate::watcher::{FilesystemWatcher, InFlightGuard, WatchEvent};

/// Coordinates local filesystem events, remote Drive changes, conflict resolution, and state storage.
pub struct SyncEngine<B: DriveBackend> {
    config: Config,
    db: StateStore,
    backend: Arc<B>,
    in_flight: InFlightGuard,
    ignore: Arc<RwLock<Arc<IgnoreMatcher>>>,
    sync_lock: Arc<Mutex<()>>,
    root_id: Arc<RwLock<Option<String>>>,
}

impl<B: DriveBackend> SyncEngine<B> {
    /// Creates a new [`SyncEngine`] and ensures `config.sync_dir` exists on disk.
    pub fn new(config: Config, db: StateStore, backend: Arc<B>) -> Result<Self, SyncError> {
        std::fs::create_dir_all(&config.sync_dir)?;
        let matcher = Arc::new(IgnoreMatcher::load(
            &config.sync_dir,
            &config.extra_ignore_patterns,
        )?);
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
        let matcher = Arc::new(IgnoreMatcher::load(
            &self.config.sync_dir,
            &self.config.extra_ignore_patterns,
        )?);
        *self.ignore.write().await = matcher;
        Ok(())
    }

    async fn is_ignored(&self, rel_path: &str, is_dir: bool) -> bool {
        self.ignore
            .read()
            .await
            .is_ignored(Path::new(rel_path), is_dir)
    }

    pub(super) fn is_fatal_sync_error(err: &SyncError) -> bool {
        matches!(
            err,
            SyncError::Cancelled | SyncError::Drive(DriveError::Auth(_))
        )
    }

    pub(super) async fn record_file_error(
        &self,
        existing: Option<&FileRecord>,
        file_id: Option<&str>,
        rel_path: &str,
        parent_id: Option<&str>,
        mime_type: Option<&str>,
        err: &SyncError,
    ) -> Result<(), SyncError> {
        tracing::error!(path = %rel_path, error = %err, "per-file sync error; recording error status and continuing");
        let record = if let Some(rec) = existing {
            let mut updated = rec.clone();
            updated.sync_status = SyncStatus::Error;
            updated
        } else {
            let id = file_id
                .map(str::to_string)
                .unwrap_or_else(|| format!("local-error:{rel_path}"));
            FileRecord {
                file_id: id,
                local_rel_path: rel_path.to_string(),
                parent_id: parent_id.map(str::to_string),
                mime_type: mime_type.unwrap_or("application/octet-stream").to_string(),
                is_dir: false,
                md5_checksum: None,
                local_mtime: None,
                remote_mtime: None,
                sync_status: SyncStatus::Error,
            }
        };
        self.db.upsert_file(record).await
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

        let downloaded_md5 = match export_mime {
            Some(mime) => {
                tracing::info!(
                    path = %rel_path,
                    export_mime = mime,
                    "exporting Google Workspace document"
                );
                self.backend
                    .export_file(&remote.id, mime, &temp_path)
                    .await?
            }
            None => {
                tracing::info!(
                    path = %rel_path,
                    size_bytes = ?remote.size,
                    "downloading remote file"
                );
                self.backend.download_file(&remote.id, &temp_path).await?
            }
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

    async fn push_new_file(
        &self,
        rel_path: &str,
        root_id: &str,
        precomputed_md5: Option<String>,
    ) -> Result<(), SyncError> {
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
        let local_md5 = match precomputed_md5 {
            Some(m) => m,
            None => hash_file_md5(abs_path.clone()).await?,
        };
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
                    return self
                        .push_new_file(&rec.local_rel_path, &root_id, Some(local_md5.to_string()))
                        .await;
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
        let ignore = Arc::clone(&*self.ignore.read().await);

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
