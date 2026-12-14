//! Conflict filename generation and local conflict copy preservation.

use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};

use crate::error::SyncError;
use crate::watcher::InFlightGuard;

/// Builds a non-colliding conflict path formatted `<stem>.conflict-<YYYYMMDD-HHMMSS>.<ext>`.
pub fn build_conflict_path(abs_path: &Path, timestamp: DateTime<Utc>) -> PathBuf {
    let ts = timestamp.format("%Y%m%d-%H%M%S").to_string();
    let parent = abs_path.parent().unwrap_or_else(|| Path::new(""));
    let file_name = abs_path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".to_string());

    let (stem, ext) = match file_name.rsplit_once('.') {
        Some((s, e)) if !s.is_empty() && !e.is_empty() => (s.to_string(), Some(e.to_string())),
        _ => (file_name, None),
    };

    let format_name = |suffix: Option<usize>| -> String {
        let tag = match suffix {
            Some(n) => format!("conflict-{ts}-{n}"),
            None => format!("conflict-{ts}"),
        };
        match &ext {
            Some(e) => format!("{stem}.{tag}.{e}"),
            None => format!("{stem}.{tag}"),
        }
    };

    let mut candidate = parent.join(format_name(None));
    let mut counter = 1usize;
    while candidate.exists() {
        candidate = parent.join(format_name(Some(counter)));
        counter += 1;
    }
    candidate
}

/// Renames the local file at `rel_path` to a timestamped conflict filename under `InFlightGuard`.
///
/// Returns the conflict file's path relative to `sync_dir`.
pub async fn preserve_local_conflict(
    sync_dir: &Path,
    rel_path: &Path,
    in_flight: &InFlightGuard,
) -> Result<PathBuf, SyncError> {
    let abs_old = sync_dir.join(rel_path);
    let abs_conflict = build_conflict_path(&abs_old, Utc::now());
    let conflict_rel = abs_conflict
        .strip_prefix(sync_dir)
        .map(Path::to_path_buf)
        .map_err(|e| SyncError::Other(format!("conflict path outside sync_dir: {e}")))?;

    let _lease_old = in_flight.acquire(rel_path.to_path_buf());
    let _lease_new = in_flight.acquire(conflict_rel.clone());

    tokio::fs::rename(&abs_old, &abs_conflict).await?;
    Ok(conflict_rel)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use tempfile::TempDir;

    #[test]
    fn formats_conflict_filename_with_and_without_extension() {
        let dir = TempDir::new().unwrap();
        let ts = Utc.with_ymd_and_hms(2026, 5, 1, 14, 30, 5).unwrap();

        let with_ext = build_conflict_path(&dir.path().join("report.md"), ts);
        assert_eq!(
            with_ext.file_name().unwrap().to_string_lossy(),
            "report.conflict-20260501-143005.md"
        );

        let no_ext = build_conflict_path(&dir.path().join("README"), ts);
        assert_eq!(
            no_ext.file_name().unwrap().to_string_lossy(),
            "README.conflict-20260501-143005"
        );
    }

    #[test]
    fn appends_counter_if_conflict_name_already_exists() {
        let dir = TempDir::new().unwrap();
        let ts = Utc.with_ymd_and_hms(2026, 5, 1, 14, 30, 5).unwrap();
        std::fs::write(dir.path().join("a.conflict-20260501-143005.txt"), b"x").unwrap();

        let next = build_conflict_path(&dir.path().join("a.txt"), ts);
        assert_eq!(
            next.file_name().unwrap().to_string_lossy(),
            "a.conflict-20260501-143005-1.txt"
        );
    }
}
