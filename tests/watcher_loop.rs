use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use tempfile::TempDir;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use gdrive_syncd::config::Config;
use gdrive_syncd::db::StateStore;
use gdrive_syncd::drive_client::mock::{MOCK_ROOT_ID, MockDriveBackend};
use gdrive_syncd::drive_client::{ChangePage, DriveAbout, DriveBackend, DriveError, RemoteFile};
use gdrive_syncd::ignore_rules::INTERNAL_TEMP_PREFIX;
use gdrive_syncd::sync_engine::SyncEngine;

async fn setup_daemon_env(
    debounce_ms: u64,
    cooldown_ms: u64,
    poll_secs: u64,
) -> (
    TempDir,
    Config,
    StateStore,
    Arc<MockDriveBackend>,
    Arc<SyncEngine<MockDriveBackend>>,
) {
    let dir = TempDir::new().unwrap();
    let sync_dir = dir.path().join("sync");
    let db_path = dir.path().join("state.db");
    std::fs::create_dir_all(&sync_dir).unwrap();

    let cfg = Config {
        sync_dir,
        db_path: db_path.clone(),
        credentials_path: None,
        token_cache_path: dir.path().join("tokens.json"),
        debounce_ms,
        in_flight_cooldown_ms: cooldown_ms,
        poll_interval_secs: poll_secs,
        ..Config::default()
    };

    let db = StateStore::open(&db_path).await.unwrap();
    let mock = Arc::new(MockDriveBackend::new());
    let engine = Arc::new(SyncEngine::new(cfg.clone(), db.clone(), Arc::clone(&mock)).unwrap());
    (dir, cfg, db, mock, engine)
}

#[tokio::test]
async fn debouncer_coalesces_rapid_write_burst_into_single_upload() {
    let (_dir, cfg, db, mock, engine) = setup_daemon_env(100, 350, 60).await;
    let cancel = CancellationToken::new();

    let daemon_engine = Arc::clone(&engine);
    let daemon_cancel = cancel.clone();
    let handle = tokio::spawn(async move { daemon_engine.run_daemon(daemon_cancel).await });

    // Wait until initial reconcile finishes and watcher is active.
    tokio::time::timeout(Duration::from_secs(3), async {
        while db.get_meta("start_page_token").await.unwrap().is_none() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(80)).await;
    mock.clear_ops().await;

    // Rapid write burst within a single debounce window.
    let target = cfg.sync_dir.join("burst.txt");
    for i in 0..20 {
        std::fs::write(&target, format!("write-{i}").as_bytes()).unwrap();
    }

    // Wait until the coalesced upload lands in MockDriveBackend.
    let remote_file = tokio::time::timeout(Duration::from_secs(4), async {
        loop {
            if let Some(f) = mock
                .find_by_name_and_parent("burst.txt", MOCK_ROOT_ID)
                .await
                && mock.read_remote_bytes(&f.id).await.as_deref() == Some(b"write-19".as_slice())
            {
                return f;
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    })
    .await
    .unwrap();

    assert_eq!(
        mock.read_remote_bytes(&remote_file.id).await.unwrap(),
        b"write-19"
    );

    // Wait past debounce + cooldown to confirm no extra uploads arrive.
    tokio::time::sleep(Duration::from_millis(450)).await;
    assert_eq!(mock.upload_count().await, 1);

    cancel.cancel();
    tokio::time::timeout(Duration::from_secs(2), handle)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn cloud_to_local_pull_triggers_zero_echo_uploads_with_real_watcher() {
    let (_dir, cfg, db, mock, engine) = setup_daemon_env(80, 350, 1).await;
    let cancel = CancellationToken::new();

    let daemon_engine = Arc::clone(&engine);
    let daemon_cancel = cancel.clone();
    let handle = tokio::spawn(async move { daemon_engine.run_daemon(daemon_cancel).await });

    // Wait for initial reconcile to finish.
    tokio::time::timeout(Duration::from_secs(3), async {
        while db.get_meta("start_page_token").await.unwrap().is_none() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(80)).await;
    mock.clear_ops().await;

    // Seed remote file while daemon + real inotify watcher are running.
    mock.seed_remote_file(
        Some("cloud-echo-test"),
        "from_cloud.txt",
        MOCK_ROOT_ID,
        b"hello from cloud",
        1_700_000_999,
    )
    .await;

    // Wait for poll_remote_changes to download it to disk.
    let local_path = cfg.sync_dir.join("from_cloud.txt");
    tokio::time::timeout(Duration::from_secs(5), async {
        while !local_path.is_file() {
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        tokio::fs::read(&local_path).await.unwrap(),
        b"hello from cloud"
    );

    // Sleep well beyond debounce_ms + in_flight_cooldown_ms to catch any delayed echo upload.
    tokio::time::sleep(Duration::from_millis(650)).await;
    assert_eq!(
        mock.upload_count().await,
        0,
        "Cloud -> Local pull must never bounce back as Local -> Cloud upload"
    );

    cancel.cancel();
    tokio::time::timeout(Duration::from_secs(2), handle)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

struct SlowDownloadBackend {
    inner: Arc<MockDriveBackend>,
    download_started: Arc<Notify>,
}

#[async_trait::async_trait]
impl DriveBackend for SlowDownloadBackend {
    async fn about(&self) -> Result<DriveAbout, DriveError> {
        self.inner.about().await
    }
    async fn resolve_root_id(&self, root_ref: &str) -> Result<String, DriveError> {
        self.inner.resolve_root_id(root_ref).await
    }
    async fn get_start_page_token(&self) -> Result<String, DriveError> {
        self.inner.get_start_page_token().await
    }
    async fn list_changes(&self, page_token: &str) -> Result<ChangePage, DriveError> {
        self.inner.list_changes(page_token).await
    }
    async fn list_all_files(&self, root_id: &str) -> Result<Vec<RemoteFile>, DriveError> {
        self.inner.list_all_files(root_id).await
    }
    async fn get_file(&self, file_id: &str) -> Result<RemoteFile, DriveError> {
        self.inner.get_file(file_id).await
    }
    async fn create_folder(&self, name: &str, parent_id: &str) -> Result<RemoteFile, DriveError> {
        self.inner.create_folder(name, parent_id).await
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
        self.inner
            .upload_new_file(
                name,
                parent_id,
                local_path,
                mime_type,
                modified_time,
                resumable,
            )
            .await
    }
    async fn update_file_content(
        &self,
        file_id: &str,
        local_path: &Path,
        mime_type: &str,
        modified_time: Option<i64>,
        resumable: bool,
    ) -> Result<RemoteFile, DriveError> {
        self.inner
            .update_file_content(file_id, local_path, mime_type, modified_time, resumable)
            .await
    }
    async fn move_or_rename_file(
        &self,
        file_id: &str,
        new_name: Option<&str>,
        add_parent: Option<&str>,
        remove_parent: Option<&str>,
    ) -> Result<RemoteFile, DriveError> {
        self.inner
            .move_or_rename_file(file_id, new_name, add_parent, remove_parent)
            .await
    }
    async fn trash_file(&self, file_id: &str) -> Result<(), DriveError> {
        self.inner.trash_file(file_id).await
    }
    async fn delete_file(&self, file_id: &str) -> Result<(), DriveError> {
        self.inner.delete_file(file_id).await
    }
    async fn download_file(&self, file_id: &str, dest_path: &Path) -> Result<String, DriveError> {
        let _ = file_id;
        tokio::fs::write(dest_path, b"partial").await.unwrap();
        self.download_started.notify_one();
        tokio::time::sleep(Duration::from_secs(30)).await;
        unreachable!("test should cancel before sleep completes")
    }
    async fn export_file(
        &self,
        file_id: &str,
        export_mime_type: &str,
        dest_path: &Path,
    ) -> Result<String, DriveError> {
        self.inner
            .export_file(file_id, export_mime_type, dest_path)
            .await
    }
}

#[tokio::test]
async fn daemon_cancels_promptly_during_initial_reconcile_and_cleans_temp_files() {
    let dir = TempDir::new().unwrap();
    let sync_dir = dir.path().join("sync");
    let db_path = dir.path().join("state.db");
    std::fs::create_dir_all(&sync_dir).unwrap();

    let cfg = Config {
        sync_dir: sync_dir.clone(),
        db_path: db_path.clone(),
        credentials_path: None,
        token_cache_path: dir.path().join("tokens.json"),
        debounce_ms: 80,
        in_flight_cooldown_ms: 300,
        ..Config::default()
    };

    let db = StateStore::open(&db_path).await.unwrap();
    let mock = Arc::new(MockDriveBackend::new());
    mock.seed_remote_file(
        Some("slow-1"),
        "large.bin",
        MOCK_ROOT_ID,
        b"remote payload",
        1_700_000_000,
    )
    .await;

    let download_started = Arc::new(Notify::new());
    let backend = Arc::new(SlowDownloadBackend {
        inner: mock,
        download_started: Arc::clone(&download_started),
    });
    let engine = Arc::new(SyncEngine::new(cfg, db, backend).unwrap());

    let cancel = CancellationToken::new();
    let daemon_cancel = cancel.clone();
    let handle = tokio::spawn(async move { engine.run_daemon(daemon_cancel).await });

    tokio::time::timeout(Duration::from_secs(3), download_started.notified())
        .await
        .unwrap();

    // Verify staging temp file exists while download is in progress, then cancel.
    let has_temp_while_running = std::fs::read_dir(&sync_dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .any(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with(INTERNAL_TEMP_PREFIX)
        });
    assert!(has_temp_while_running);

    cancel.cancel();

    // Must exit promptly with Ok(()) (clean shutdown, no error).
    let res = tokio::time::timeout(Duration::from_secs(1), handle)
        .await
        .unwrap()
        .unwrap();
    assert!(res.is_ok(), "expected clean Ok(()) shutdown, got: {res:?}");

    // Verify TempPath RAII drop cleaned up the staging file.
    let leftover_temps: Vec<_> = std::fs::read_dir(&sync_dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with(INTERNAL_TEMP_PREFIX)
        })
        .collect();
    assert!(
        leftover_temps.is_empty(),
        "expected TempPath drop to remove staging files, found: {leftover_temps:?}"
    );
}
