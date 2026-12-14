//! Linux `inotify` debounced filesystem watcher and in-flight loop prevention guard.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use dashmap::DashMap;
use notify::RecursiveMode;
use notify_debouncer_mini::{
    DebounceEventResult, DebouncedEventBatch, Debouncer, new_debouncer, notify::RecommendedWatcher,
};
use tokio::sync::mpsc;

use crate::error::SyncError;

#[derive(Debug, Clone, Copy)]
struct GuardEntry {
    active_leases: usize,
    expires_at: Instant,
}

/// Thread-safe guard suppressing local watcher events triggered by Cloud -> Local writes.
#[derive(Debug, Clone)]
pub struct InFlightGuard {
    entries: Arc<DashMap<PathBuf, GuardEntry>>,
    cooldown: Duration,
}

impl InFlightGuard {
    /// Creates a new [`InFlightGuard`] with the specified post-write `cooldown` duration.
    pub fn new(cooldown: Duration) -> Self {
        Self {
            entries: Arc::new(DashMap::new()),
            cooldown,
        }
    }

    /// Returns the configured cooldown duration.
    pub fn cooldown(&self) -> Duration {
        self.cooldown
    }

    /// Acquires an RAII lease keeping `rel_path` suppressed until dropped, then for `cooldown`.
    pub fn acquire(&self, rel_path: PathBuf) -> InFlightLease {
        let now = Instant::now();
        self.entries
            .entry(rel_path.clone())
            .and_modify(|e| {
                e.active_leases += 1;
                e.expires_at = now + self.cooldown;
            })
            .or_insert(GuardEntry {
                active_leases: 1,
                expires_at: now + self.cooldown,
            });

        InFlightLease {
            entries: Arc::clone(&self.entries),
            rel_path,
            cooldown: self.cooldown,
        }
    }

    /// Marks `rel_path` as suppressed for `cooldown` starting immediately.
    pub fn mark_with_cooldown(&self, rel_path: PathBuf) {
        let expires_at = Instant::now() + self.cooldown;
        self.entries
            .entry(rel_path)
            .and_modify(|e| {
                if e.expires_at < expires_at {
                    e.expires_at = expires_at;
                }
            })
            .or_insert(GuardEntry {
                active_leases: 0,
                expires_at,
            });
    }

    /// Returns `true` if `rel_path` currently has an active lease or unexpired cooldown.
    pub fn is_suppressed(&self, rel_path: &Path) -> bool {
        let now = Instant::now();
        let should_remove = if let Some(entry) = self.entries.get(rel_path) {
            if entry.active_leases > 0 || now < entry.expires_at {
                return true;
            }
            true
        } else {
            false
        };

        if should_remove {
            self.entries.remove_if(rel_path, |_, e| {
                e.active_leases == 0 && Instant::now() >= e.expires_at
            });
        }
        false
    }

    /// Removes all expired entries from the map.
    pub fn prune_expired(&self) {
        let now = Instant::now();
        self.entries
            .retain(|_, e| e.active_leases > 0 || now < e.expires_at);
    }
}

/// RAII lease returned by [`InFlightGuard::acquire`].
///
/// While alive, the path remains suppressed. When dropped, the post-write cooldown begins.
#[derive(Debug)]
pub struct InFlightLease {
    entries: Arc<DashMap<PathBuf, GuardEntry>>,
    rel_path: PathBuf,
    cooldown: Duration,
}

impl Drop for InFlightLease {
    fn drop(&mut self) {
        let expires_at = Instant::now() + self.cooldown;
        if let Some(mut entry) = self.entries.get_mut(&self.rel_path) {
            entry.active_leases = entry.active_leases.saturating_sub(1);
            if entry.expires_at < expires_at {
                entry.expires_at = expires_at;
            }
        }
    }
}

/// Events emitted by [`FilesystemWatcher`].
#[derive(Debug, Clone)]
pub enum WatchEvent {
    /// Debounced batch of modified/created/deleted/renamed filesystem paths.
    Paths(Vec<PathBuf>),
    /// The underlying watcher missed events and a full reconciliation is advised.
    Rescan,
}

/// Debounced recursive `inotify` watcher over `sync_dir`.
pub struct FilesystemWatcher {
    _debouncer: Debouncer<RecommendedWatcher>,
}

impl FilesystemWatcher {
    /// Starts watching `sync_dir` recursively with `debounce` window, forwarding batches on `tx`.
    pub fn start(
        sync_dir: &Path,
        debounce: Duration,
        tx: mpsc::UnboundedSender<WatchEvent>,
    ) -> Result<Self, SyncError> {
        let mut debouncer = new_debouncer(debounce, move |res: DebounceEventResult| match res {
            Ok(DebouncedEventBatch::Events(events)) => {
                let paths: Vec<PathBuf> = events.into_iter().map(|e| e.path).collect();
                if !paths.is_empty() {
                    let _ = tx.send(WatchEvent::Paths(paths));
                }
            }
            Ok(DebouncedEventBatch::Rescan) => {
                let _ = tx.send(WatchEvent::Rescan);
            }
            Ok(_) => {}
            Err(err) => {
                tracing::warn!(error = %err, "filesystem watcher reported error");
            }
        })
        .map_err(|e| SyncError::Watcher(format!("failed to initialize watcher: {e}")))?;

        debouncer
            .watcher()
            .watch(sync_dir, RecursiveMode::Recursive)
            .map_err(|e| SyncError::Watcher(format_watch_error(sync_dir, e)))?;

        Ok(Self {
            _debouncer: debouncer,
        })
    }
}

fn format_watch_error(sync_dir: &Path, err: notify::Error) -> String {
    let is_enospc = matches!(err.kind, notify::ErrorKind::MaxFilesWatch)
        || matches!(&err.kind, notify::ErrorKind::Io(io_err) if io_err.raw_os_error() == Some(28));
    if is_enospc {
        return format!(
            "inotify watch limit reached while watching {} ({err}). Increase fs.inotify.max_user_watches (e.g. `sudo sysctl -w fs.inotify.max_user_watches=524288`) or exclude large build/dependency directories in .gdriveignore",
            sync_dir.display()
        );
    }

    let is_emfile =
        matches!(&err.kind, notify::ErrorKind::Io(io_err) if io_err.raw_os_error() == Some(24));
    if is_emfile {
        return format!(
            "too many open inotify instances/files while watching {} ({err}). Increase fs.inotify.max_user_instances or open file descriptor limit",
            sync_dir.display()
        );
    }

    format!("failed to watch directory {}: {err}", sync_dir.display())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[tokio::test]
    async fn in_flight_lease_suppresses_until_cooldown_expires() {
        let guard = InFlightGuard::new(Duration::from_millis(80));
        let rel = PathBuf::from("docs/report.txt");

        let lease = guard.acquire(rel.clone());
        assert!(guard.is_suppressed(&rel));
        tokio::time::sleep(Duration::from_millis(90)).await;
        // Still suppressed while lease is held!
        assert!(guard.is_suppressed(&rel));

        drop(lease);
        // Suppressed during cooldown immediately after drop.
        assert!(guard.is_suppressed(&rel));

        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(!guard.is_suppressed(&rel));
    }

    #[tokio::test]
    async fn watcher_delivers_debounced_events() {
        let dir = TempDir::new().unwrap();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let _watcher = FilesystemWatcher::start(dir.path(), Duration::from_millis(60), tx).unwrap();

        tokio::time::sleep(Duration::from_millis(40)).await;
        let file = dir.path().join("hello.txt");
        tokio::fs::write(&file, b"v1").await.unwrap();

        let received = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                match rx.recv().await {
                    Some(WatchEvent::Paths(paths)) => {
                        if paths.iter().any(|p| p.ends_with("hello.txt")) {
                            return true;
                        }
                    }
                    Some(WatchEvent::Rescan) => return true,
                    None => return false,
                }
            }
        })
        .await
        .unwrap();

        assert!(received);
    }

    #[test]
    fn format_watch_error_gives_actionable_enospc_guidance() {
        let dir = Path::new("/example/sync");
        let max_err = notify::Error::new(notify::ErrorKind::MaxFilesWatch);
        let msg = format_watch_error(dir, max_err);
        assert!(msg.contains("fs.inotify.max_user_watches"));

        let enospc = notify::Error::io(std::io::Error::from_raw_os_error(28));
        let msg_enospc = format_watch_error(dir, enospc);
        assert!(msg_enospc.contains("fs.inotify.max_user_watches"));
    }
}
