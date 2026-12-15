//! Asynchronous WAL-mode SQLite state store.
//!
//! All SQLite operations execute inside `tokio::task::spawn_blocking` so Tokio async worker
//! threads are never blocked by disk or lock waits.

pub mod models;

use std::path::Path;
use std::str::FromStr;
use std::sync::{Arc, Mutex};

use rusqlite::{Connection, OptionalExtension, Row, params};

use crate::error::SyncError;
use models::{FileRecord, SyncStatus, SyncSummary};

/// Thread-safe, asynchronously usable SQLite state store.
#[derive(Debug, Clone)]
pub struct StateStore {
    conn: Arc<Mutex<Connection>>,
}

impl StateStore {
    /// Opens (or creates) the SQLite database at `path`, enables WAL mode, and initializes tables.
    pub async fn open(path: &Path) -> Result<Self, SyncError> {
        let db_path = path.to_path_buf();
        let conn = tokio::task::spawn_blocking(move || -> Result<Connection, SyncError> {
            if let Some(parent) = db_path.parent()
                && !parent.as_os_str().is_empty()
            {
                std::fs::create_dir_all(parent)?;
            }

            let conn = Connection::open(&db_path)?;
            conn.execute_batch(
                "
                PRAGMA journal_mode = WAL;
                PRAGMA synchronous = NORMAL;
                PRAGMA foreign_keys = ON;
                PRAGMA busy_timeout = 5000;
                PRAGMA temp_store = MEMORY;
                PRAGMA cache_size = -8000;

                CREATE TABLE IF NOT EXISTS files (
                    file_id TEXT PRIMARY KEY,
                    local_rel_path TEXT NOT NULL UNIQUE,
                    parent_id TEXT,
                    mime_type TEXT NOT NULL,
                    is_dir INTEGER NOT NULL,
                    md5_checksum TEXT,
                    local_mtime INTEGER,
                    remote_mtime INTEGER,
                    sync_status TEXT NOT NULL
                );

                CREATE INDEX IF NOT EXISTS idx_files_rel_path ON files(local_rel_path);
                CREATE INDEX IF NOT EXISTS idx_files_parent_id ON files(parent_id);

                CREATE TABLE IF NOT EXISTS metadata (
                    key TEXT PRIMARY KEY,
                    value TEXT NOT NULL
                );
                ",
            )?;
            Ok(conn)
        })
        .await
        .map_err(|e| SyncError::Db(format!("db open task panicked: {e}")))??;

        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
        })
    }

    async fn with_conn<F, T>(&self, f: F) -> Result<T, SyncError>
    where
        F: FnOnce(&mut Connection) -> Result<T, SyncError> + Send + 'static,
        T: Send + 'static,
    {
        let conn = Arc::clone(&self.conn);
        tokio::task::spawn_blocking(move || {
            let mut guard = conn
                .lock()
                .map_err(|e| SyncError::Db(format!("database mutex poisoned: {e}")))?;
            f(&mut guard)
        })
        .await
        .map_err(|e| SyncError::Db(format!("database task panicked: {e}")))?
    }

    /// Queries the active SQLite `journal_mode` pragma (useful for diagnostics and tests).
    pub async fn journal_mode(&self) -> Result<String, SyncError> {
        self.with_conn(|conn| {
            let mode: String = conn.query_row("PRAGMA journal_mode;", [], |r| r.get(0))?;
            Ok(mode)
        })
        .await
    }

    /// Inserts or updates a [`FileRecord`], evicting any stale row that previously held `local_rel_path`.
    pub async fn upsert_file(&self, record: FileRecord) -> Result<(), SyncError> {
        self.with_conn(move |conn| {
            let tx = conn.transaction()?;
            tx.execute(
                "DELETE FROM files WHERE local_rel_path = ?1 AND file_id != ?2",
                params![record.local_rel_path, record.file_id],
            )?;
            tx.execute(
                "
                INSERT INTO files (
                    file_id, local_rel_path, parent_id, mime_type, is_dir,
                    md5_checksum, local_mtime, remote_mtime, sync_status
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
                ON CONFLICT(file_id) DO UPDATE SET
                    local_rel_path = excluded.local_rel_path,
                    parent_id = excluded.parent_id,
                    mime_type = excluded.mime_type,
                    is_dir = excluded.is_dir,
                    md5_checksum = excluded.md5_checksum,
                    local_mtime = excluded.local_mtime,
                    remote_mtime = excluded.remote_mtime,
                    sync_status = excluded.sync_status
                ",
                params![
                    record.file_id,
                    record.local_rel_path,
                    record.parent_id,
                    record.mime_type,
                    i64::from(record.is_dir),
                    record.md5_checksum,
                    record.local_mtime,
                    record.remote_mtime,
                    record.sync_status.as_str(),
                ],
            )?;
            tx.commit()?;
            Ok(())
        })
        .await
    }

    /// Fetches a record by its Google Drive `file_id`.
    pub async fn get_by_id(&self, file_id: &str) -> Result<Option<FileRecord>, SyncError> {
        let id = file_id.to_string();
        self.with_conn(move |conn| {
            let row = conn
                .query_row(
                    "SELECT file_id, local_rel_path, parent_id, mime_type, is_dir,
                            md5_checksum, local_mtime, remote_mtime, sync_status
                     FROM files WHERE file_id = ?1",
                    params![id],
                    row_to_file_record,
                )
                .optional()?;
            Ok(row)
        })
        .await
    }

    /// Fetches a record by its `local_rel_path`.
    pub async fn get_by_path(&self, rel_path: &str) -> Result<Option<FileRecord>, SyncError> {
        let path = rel_path.to_string();
        self.with_conn(move |conn| {
            let row = conn
                .query_row(
                    "SELECT file_id, local_rel_path, parent_id, mime_type, is_dir,
                            md5_checksum, local_mtime, remote_mtime, sync_status
                     FROM files WHERE local_rel_path = ?1",
                    params![path],
                    row_to_file_record,
                )
                .optional()?;
            Ok(row)
        })
        .await
    }

    /// Returns all tracked records ordered by `local_rel_path`.
    pub async fn list_all(&self) -> Result<Vec<FileRecord>, SyncError> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT file_id, local_rel_path, parent_id, mime_type, is_dir,
                        md5_checksum, local_mtime, remote_mtime, sync_status
                 FROM files ORDER BY local_rel_path ASC",
            )?;
            let rows = stmt
                .query_map([], row_to_file_record)?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(rows)
        })
        .await
    }

    /// Lists all direct children with `parent_id = ?`.
    pub async fn list_by_parent_id(&self, parent_id: &str) -> Result<Vec<FileRecord>, SyncError> {
        let pid = parent_id.to_string();
        self.with_conn(move |conn| {
            let mut stmt = conn.prepare(
                "SELECT file_id, local_rel_path, parent_id, mime_type, is_dir,
                        md5_checksum, local_mtime, remote_mtime, sync_status
                 FROM files WHERE parent_id = ?1 ORDER BY local_rel_path ASC",
            )?;
            let rows = stmt
                .query_map(params![pid], row_to_file_record)?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(rows)
        })
        .await
    }

    /// Lists all descendant records strictly beneath `dir_rel_path` (not including `dir_rel_path` itself).
    pub async fn list_descendants(&self, dir_rel_path: &str) -> Result<Vec<FileRecord>, SyncError> {
        let prefix = dir_rel_path.to_string();
        self.with_conn(move |conn| {
            let mut stmt = conn.prepare(
                "SELECT file_id, local_rel_path, parent_id, mime_type, is_dir,
                        md5_checksum, local_mtime, remote_mtime, sync_status
                 FROM files
                 WHERE SUBSTR(local_rel_path, 1, LENGTH(?1) + 1) = ?1 || '/'
                 ORDER BY local_rel_path ASC",
            )?;
            let rows = stmt
                .query_map(params![prefix], row_to_file_record)?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(rows)
        })
        .await
    }

    /// Deletes a single record by `file_id`.
    pub async fn delete_by_id(&self, file_id: &str) -> Result<(), SyncError> {
        let id = file_id.to_string();
        self.with_conn(move |conn| {
            conn.execute("DELETE FROM files WHERE file_id = ?1", params![id])?;
            Ok(())
        })
        .await
    }

    /// Deletes a directory record and all of its descendants in a single transaction.
    pub async fn delete_subtree(&self, dir_rel_path: &str) -> Result<usize, SyncError> {
        let target = dir_rel_path.to_string();
        self.with_conn(move |conn| {
            let deleted = conn.execute(
                "DELETE FROM files
                 WHERE local_rel_path = ?1
                    OR SUBSTR(local_rel_path, 1, LENGTH(?1) + 1) = ?1 || '/'",
                params![target],
            )?;
            Ok(deleted)
        })
        .await
    }

    /// Atomically renames/moves a directory and rewrites the `local_rel_path` prefix of all descendants.
    pub async fn rename_subtree(
        &self,
        dir_file_id: &str,
        old_rel_path: &str,
        new_rel_path: &str,
        new_parent_id: Option<String>,
    ) -> Result<(), SyncError> {
        let dir_id = dir_file_id.to_string();
        let old_path = old_rel_path.to_string();
        let new_path = new_rel_path.to_string();

        self.with_conn(move |conn| {
            let tx = conn.transaction()?;

            // Evict any conflicting path occupying the destination before moving.
            tx.execute(
                "DELETE FROM files WHERE local_rel_path = ?1 AND file_id != ?2",
                params![new_path, dir_id],
            )?;

            tx.execute(
                "UPDATE files
                 SET local_rel_path = ?1, parent_id = ?2
                 WHERE file_id = ?3",
                params![new_path, new_parent_id, dir_id],
            )?;

            // Collect descendants first, then rewrite their path prefix inside the same transaction.
            let descendants: Vec<(String, String)> = {
                let mut stmt = tx.prepare(
                    "SELECT file_id, local_rel_path FROM files
                     WHERE SUBSTR(local_rel_path, 1, LENGTH(?1) + 1) = ?1 || '/'",
                )?;
                stmt.query_map(params![old_path], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                })?
                .collect::<Result<Vec<_>, _>>()?
            };

            let old_prefix = format!("{old_path}/");
            for (child_id, child_path) in descendants {
                if let Some(suffix) = child_path.strip_prefix(&old_prefix) {
                    let updated_child_path = format!("{new_path}/{suffix}");
                    tx.execute(
                        "DELETE FROM files WHERE local_rel_path = ?1 AND file_id != ?2",
                        params![updated_child_path, child_id],
                    )?;
                    tx.execute(
                        "UPDATE files SET local_rel_path = ?1 WHERE file_id = ?2",
                        params![updated_child_path, child_id],
                    )?;
                }
            }

            tx.commit()?;
            Ok(())
        })
        .await
    }

    /// Reads a key from the `metadata` table.
    pub async fn get_meta(&self, key: &str) -> Result<Option<String>, SyncError> {
        let k = key.to_string();
        self.with_conn(move |conn| {
            let val = conn
                .query_row(
                    "SELECT value FROM metadata WHERE key = ?1",
                    params![k],
                    |r| r.get(0),
                )
                .optional()?;
            Ok(val)
        })
        .await
    }

    /// Writes or updates a key in the `metadata` table.
    pub async fn set_meta(&self, key: &str, value: &str) -> Result<(), SyncError> {
        let k = key.to_string();
        let v = value.to_string();
        self.with_conn(move |conn| {
            conn.execute(
                "INSERT INTO metadata (key, value) VALUES (?1, ?2)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                params![k, v],
            )?;
            Ok(())
        })
        .await
    }

    /// Deletes a key from the `metadata` table.
    pub async fn delete_meta(&self, key: &str) -> Result<(), SyncError> {
        let k = key.to_string();
        self.with_conn(move |conn| {
            conn.execute("DELETE FROM metadata WHERE key = ?1", params![k])?;
            Ok(())
        })
        .await
    }

    /// Computes an aggregate [`SyncSummary`] from the `files` and `metadata` tables.
    pub async fn summary(&self) -> Result<SyncSummary, SyncError> {
        self.with_conn(|conn| {
            let mut summary = SyncSummary::default();

            let mut stmt = conn.prepare(
                "SELECT local_rel_path, is_dir, sync_status FROM files ORDER BY local_rel_path ASC",
            )?;
            let mut rows = stmt.query([])?;
            while let Some(row) = rows.next()? {
                let rel_path: String = row.get(0)?;
                let is_dir: i64 = row.get(1)?;
                let status_str: String = row.get(2)?;
                let status = SyncStatus::from_str(&status_str).map_err(SyncError::Db)?;

                if is_dir != 0 {
                    summary.total_dirs += 1;
                } else {
                    summary.total_files += 1;
                }

                match status {
                    SyncStatus::Synced => summary.synced += 1,
                    SyncStatus::PendingUpload => summary.pending_upload += 1,
                    SyncStatus::PendingDownload => summary.pending_download += 1,
                    SyncStatus::Conflict => {
                        summary.conflicts += 1;
                        summary.conflict_paths.push(rel_path);
                    }
                    SyncStatus::Error => {
                        summary.errors += 1;
                        summary.error_paths.push(rel_path);
                    }
                    SyncStatus::Deleted => {}
                }
            }

            summary.start_page_token = conn
                .query_row(
                    "SELECT value FROM metadata WHERE key = 'start_page_token'",
                    [],
                    |r| r.get(0),
                )
                .optional()?;
            summary.root_folder_id = conn
                .query_row(
                    "SELECT value FROM metadata WHERE key = 'root_folder_id'",
                    [],
                    |r| r.get(0),
                )
                .optional()?;
            summary.last_sync_at = conn
                .query_row(
                    "SELECT value FROM metadata WHERE key = 'last_sync_at'",
                    [],
                    |r| r.get(0),
                )
                .optional()?;

            Ok(summary)
        })
        .await
    }
}

fn row_to_file_record(row: &Row<'_>) -> rusqlite::Result<FileRecord> {
    let status_raw: String = row.get(8)?;
    let sync_status = SyncStatus::from_str(&status_raw).map_err(|err| {
        rusqlite::Error::FromSqlConversionFailure(
            8,
            rusqlite::types::Type::Text,
            Box::new(std::io::Error::new(std::io::ErrorKind::InvalidData, err)),
        )
    })?;

    Ok(FileRecord {
        file_id: row.get(0)?,
        local_rel_path: row.get(1)?,
        parent_id: row.get(2)?,
        mime_type: row.get(3)?,
        is_dir: row.get::<_, i64>(4)? != 0,
        md5_checksum: row.get(5)?,
        local_mtime: row.get(6)?,
        remote_mtime: row.get(7)?,
        sync_status,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn sample_file(id: &str, path: &str, parent: &str, is_dir: bool) -> FileRecord {
        FileRecord {
            file_id: id.to_string(),
            local_rel_path: path.to_string(),
            parent_id: Some(parent.to_string()),
            mime_type: if is_dir {
                "application/vnd.google-apps.folder".to_string()
            } else {
                "text/plain".to_string()
            },
            is_dir,
            md5_checksum: if is_dir {
                None
            } else {
                Some("d41d8cd98f00b204e9800998ecf8427e".to_string())
            },
            local_mtime: Some(1_700_000_000),
            remote_mtime: Some(1_700_000_000),
            sync_status: SyncStatus::Synced,
        }
    }

    #[tokio::test]
    async fn wal_mode_is_enabled() {
        let dir = TempDir::new().unwrap();
        let store = StateStore::open(&dir.path().join("state.db"))
            .await
            .unwrap();
        let mode = store.journal_mode().await.unwrap();
        assert_eq!(mode.to_lowercase(), "wal");
    }

    #[tokio::test]
    async fn crud_and_metadata_roundtrip() {
        let dir = TempDir::new().unwrap();
        let store = StateStore::open(&dir.path().join("state.db"))
            .await
            .unwrap();

        let rec = sample_file("f1", "notes.txt", "root", false);
        store.upsert_file(rec.clone()).await.unwrap();
        assert_eq!(store.get_by_id("f1").await.unwrap(), Some(rec.clone()));
        assert_eq!(store.get_by_path("notes.txt").await.unwrap(), Some(rec));

        store.set_meta("start_page_token", "42").await.unwrap();
        assert_eq!(
            store.get_meta("start_page_token").await.unwrap(),
            Some("42".to_string())
        );
        store.delete_meta("start_page_token").await.unwrap();
        assert_eq!(store.get_meta("start_page_token").await.unwrap(), None);
    }

    #[tokio::test]
    async fn atomic_rename_and_delete_subtree() {
        let dir = TempDir::new().unwrap();
        let store = StateStore::open(&dir.path().join("state.db"))
            .await
            .unwrap();

        store
            .upsert_file(sample_file("d1", "projects", "root", true))
            .await
            .unwrap();
        store
            .upsert_file(sample_file("d2", "projects/sub", "d1", true))
            .await
            .unwrap();
        store
            .upsert_file(sample_file("f1", "projects/sub/a.txt", "d2", false))
            .await
            .unwrap();
        // Sibling with shared prefix "projects_extra" must NOT be touched!
        store
            .upsert_file(sample_file("f2", "projects_extra/keep.txt", "root", false))
            .await
            .unwrap();

        store
            .rename_subtree("d1", "projects", "archive/projects", Some("d_arch".into()))
            .await
            .unwrap();

        assert_eq!(
            store.get_by_id("d1").await.unwrap().unwrap().local_rel_path,
            "archive/projects"
        );
        assert_eq!(
            store.get_by_id("d2").await.unwrap().unwrap().local_rel_path,
            "archive/projects/sub"
        );
        assert_eq!(
            store.get_by_id("f1").await.unwrap().unwrap().local_rel_path,
            "archive/projects/sub/a.txt"
        );
        assert_eq!(
            store.get_by_id("f2").await.unwrap().unwrap().local_rel_path,
            "projects_extra/keep.txt"
        );

        let descendants = store.list_descendants("archive/projects").await.unwrap();
        assert_eq!(descendants.len(), 2);

        let deleted = store.delete_subtree("archive/projects").await.unwrap();
        assert_eq!(deleted, 3);
        assert!(store.get_by_id("f1").await.unwrap().is_none());
        assert!(store.get_by_id("f2").await.unwrap().is_some());
    }

    #[tokio::test]
    async fn summary_counts_statuses_and_metadata() {
        let dir = TempDir::new().unwrap();
        let store = StateStore::open(&dir.path().join("state.db"))
            .await
            .unwrap();

        store
            .upsert_file(sample_file("d1", "dir", "root", true))
            .await
            .unwrap();
        let mut conflict = sample_file("f1", "c.txt", "root", false);
        conflict.sync_status = SyncStatus::Conflict;
        store.upsert_file(conflict).await.unwrap();

        let mut err = sample_file("f2", "e.txt", "root", false);
        err.sync_status = SyncStatus::Error;
        store.upsert_file(err).await.unwrap();

        store.set_meta("start_page_token", "99").await.unwrap();
        store.set_meta("root_folder_id", "root-id").await.unwrap();

        let summary = store.summary().await.unwrap();
        assert_eq!(summary.total_dirs, 1);
        assert_eq!(summary.total_files, 2);
        assert_eq!(summary.synced, 1);
        assert_eq!(summary.conflicts, 1);
        assert_eq!(summary.errors, 1);
        assert_eq!(summary.conflict_paths, vec!["c.txt".to_string()]);
        assert_eq!(summary.error_paths, vec!["e.txt".to_string()]);
        assert_eq!(summary.start_page_token.as_deref(), Some("99"));
        assert_eq!(summary.root_folder_id.as_deref(), Some("root-id"));
    }
}
