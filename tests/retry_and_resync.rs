use std::sync::Arc;
use std::time::Duration;

use tempfile::TempDir;
use tokio_util::sync::CancellationToken;

use gdrive_syncd::config::Config;
use gdrive_syncd::db::StateStore;
use gdrive_syncd::drive_client::DriveBackend;
use gdrive_syncd::drive_client::mock::{MOCK_ROOT_ID, MockDriveBackend};
use gdrive_syncd::drive_client::retry::RetryingDriveBackend;
use gdrive_syncd::error::{DriveError, SyncError};
use gdrive_syncd::sync_engine::SyncEngine;

#[tokio::test]
async fn retrying_backend_recovers_from_429_and_5xx_during_sync() {
    let dir = TempDir::new().unwrap();
    let sync_dir = dir.path().join("sync");
    let db_path = dir.path().join("state.db");
    std::fs::create_dir_all(&sync_dir).unwrap();

    let cfg = Config {
        sync_dir: sync_dir.clone(),
        db_path: db_path.clone(),
        credentials_path: None,
        token_cache_path: dir.path().join("tokens.json"),
        debounce_ms: 100,
        in_flight_cooldown_ms: 300,
        ..Config::default()
    };

    let db = StateStore::open(&db_path).await.unwrap();
    let mock = Arc::new(MockDriveBackend::new());
    mock.seed_remote_file(
        Some("r1"),
        "data.txt",
        MOCK_ROOT_ID,
        b"hello",
        1_700_000_000,
    )
    .await;

    // Inject transient 429 + 503 + network errors before sync starts.
    mock.push_error(DriveError::RateLimited {
        retry_after_secs: Some(0),
        message: "rate limited".into(),
    })
    .await;
    mock.push_error(DriveError::ServerError {
        status: 503,
        message: "backend error".into(),
    })
    .await;
    mock.push_error(DriveError::Network("connection reset".into()))
        .await;

    let retrying = Arc::new(RetryingDriveBackend::new(
        MockDriveHandle(Arc::clone(&mock)),
        5,
        Duration::from_millis(5),
        Duration::from_millis(20),
        CancellationToken::new(),
    ));

    let engine = SyncEngine::new(cfg, db, retrying).unwrap();
    engine.reconcile_all().await.unwrap();

    assert_eq!(
        tokio::fs::read(sync_dir.join("data.txt")).await.unwrap(),
        b"hello"
    );
}

#[tokio::test]
async fn non_retryable_errors_fail_immediately() {
    let dir = TempDir::new().unwrap();
    let sync_dir = dir.path().join("sync");
    let db_path = dir.path().join("state.db");
    std::fs::create_dir_all(&sync_dir).unwrap();

    let cfg = Config {
        sync_dir,
        db_path: db_path.clone(),
        credentials_path: None,
        token_cache_path: dir.path().join("tokens.json"),
        debounce_ms: 100,
        in_flight_cooldown_ms: 300,
        ..Config::default()
    };

    let db = StateStore::open(&db_path).await.unwrap();
    let mock = Arc::new(MockDriveBackend::new());
    mock.push_error(DriveError::Auth("token revoked".into()))
        .await;
    mock.push_error(DriveError::NotFound("should remain unpopped".into()))
        .await;

    let retrying = Arc::new(RetryingDriveBackend::new(
        MockDriveHandle(Arc::clone(&mock)),
        5,
        Duration::from_millis(5),
        Duration::from_millis(20),
        CancellationToken::new(),
    ));

    let engine = SyncEngine::new(cfg, db, retrying).unwrap();
    let err = engine.reconcile_all().await.unwrap_err();
    assert!(matches!(err, SyncError::Drive(DriveError::Auth(_))));

    // Verify second queued error was NOT consumed by retries.
    let next_err = mock.get_file("anything").await.unwrap_err();
    assert!(matches!(next_err, DriveError::NotFound(_)));
}

#[tokio::test]
async fn full_resync_after_clearing_page_token_reconciles_safely() {
    let dir = TempDir::new().unwrap();
    let sync_dir = dir.path().join("sync");
    let db_path = dir.path().join("state.db");
    std::fs::create_dir_all(&sync_dir).unwrap();

    let cfg = Config {
        sync_dir: sync_dir.clone(),
        db_path: db_path.clone(),
        credentials_path: None,
        token_cache_path: dir.path().join("tokens.json"),
        debounce_ms: 100,
        in_flight_cooldown_ms: 300,
        ..Config::default()
    };

    let db = StateStore::open(&db_path).await.unwrap();
    let mock = Arc::new(MockDriveBackend::new());
    let engine = SyncEngine::new(cfg, db.clone(), Arc::clone(&mock)).unwrap();

    tokio::fs::write(sync_dir.join("local.txt"), b"keep me")
        .await
        .unwrap();
    engine.reconcile_all().await.unwrap();
    assert!(db.get_meta("start_page_token").await.unwrap().is_some());

    // Simulate `resync --full`: clear start_page_token while new remote file arrives.
    db.delete_meta("start_page_token").await.unwrap();
    mock.seed_remote_file(
        Some("new-r"),
        "remote_new.txt",
        MOCK_ROOT_ID,
        b"new",
        1_700_000_500,
    )
    .await;

    engine.reconcile_all().await.unwrap();

    assert_eq!(
        tokio::fs::read(sync_dir.join("local.txt")).await.unwrap(),
        b"keep me"
    );
    assert_eq!(
        tokio::fs::read(sync_dir.join("remote_new.txt"))
            .await
            .unwrap(),
        b"new"
    );
    assert!(db.get_meta("start_page_token").await.unwrap().is_some());
}

#[tokio::test]
async fn reconcile_all_isolates_per_file_errors_and_advances_page_token() {
    let dir = TempDir::new().unwrap();
    let sync_dir = dir.path().join("sync");
    let db_path = dir.path().join("state.db");
    std::fs::create_dir_all(&sync_dir).unwrap();

    let cfg = Config {
        sync_dir: sync_dir.clone(),
        db_path: db_path.clone(),
        credentials_path: None,
        token_cache_path: dir.path().join("tokens.json"),
        debounce_ms: 100,
        in_flight_cooldown_ms: 300,
        ..Config::default()
    };

    let db = StateStore::open(&db_path).await.unwrap();
    let mock = Arc::new(MockDriveBackend::new());
    mock.seed_remote_file(
        Some("bad-file"),
        "bad.txt",
        MOCK_ROOT_ID,
        b"forbidden content",
        1_700_000_010,
    )
    .await;
    mock.seed_remote_file(
        Some("good-file"),
        "good.txt",
        MOCK_ROOT_ID,
        b"healthy content",
        1_700_000_020,
    )
    .await;

    let backend = Arc::new(FailingFileMock {
        inner: Arc::clone(&mock),
        fail_download_id: "bad-file".to_string(),
    });
    let engine = SyncEngine::new(cfg, db.clone(), backend).unwrap();
    engine.reconcile_all().await.unwrap();

    assert_eq!(
        tokio::fs::read(sync_dir.join("good.txt")).await.unwrap(),
        b"healthy content"
    );
    assert!(!sync_dir.join("bad.txt").exists());
    assert!(db.get_meta("start_page_token").await.unwrap().is_some());

    let summary = db.summary().await.unwrap();
    assert_eq!(summary.errors, 1);
    assert_eq!(summary.error_paths, vec!["bad.txt".to_string()]);
}

#[tokio::test]
async fn poll_remote_changes_isolates_per_file_errors_and_advances_page_token() {
    let dir = TempDir::new().unwrap();
    let sync_dir = dir.path().join("sync");
    let db_path = dir.path().join("state.db");
    std::fs::create_dir_all(&sync_dir).unwrap();

    let cfg = Config {
        sync_dir: sync_dir.clone(),
        db_path: db_path.clone(),
        credentials_path: None,
        token_cache_path: dir.path().join("tokens.json"),
        debounce_ms: 100,
        in_flight_cooldown_ms: 300,
        ..Config::default()
    };

    let db = StateStore::open(&db_path).await.unwrap();
    let mock = Arc::new(MockDriveBackend::new());
    let backend = Arc::new(FailingFileMock {
        inner: Arc::clone(&mock),
        fail_download_id: "poll-bad".to_string(),
    });
    let engine = SyncEngine::new(cfg, db.clone(), backend).unwrap();
    engine.reconcile_all().await.unwrap();
    let initial_token = db.get_meta("start_page_token").await.unwrap().unwrap();

    mock.seed_remote_file(
        Some("poll-bad"),
        "poll_bad.txt",
        MOCK_ROOT_ID,
        b"bad",
        1_700_000_100,
    )
    .await;
    mock.seed_remote_file(
        Some("poll-good"),
        "poll_good.txt",
        MOCK_ROOT_ID,
        b"good",
        1_700_000_110,
    )
    .await;

    engine.poll_remote_changes().await.unwrap();

    assert_eq!(
        tokio::fs::read(sync_dir.join("poll_good.txt"))
            .await
            .unwrap(),
        b"good"
    );
    assert!(!sync_dir.join("poll_bad.txt").exists());
    let updated_token = db.get_meta("start_page_token").await.unwrap().unwrap();
    assert_ne!(updated_token, initial_token);

    let summary = db.summary().await.unwrap();
    assert_eq!(summary.errors, 1);
    assert_eq!(summary.error_paths, vec!["poll_bad.txt".to_string()]);
}

/// Mock wrapper that fails `download_file` with HTTP 403 for one targeted `file_id`.
struct FailingFileMock {
    inner: Arc<MockDriveBackend>,
    fail_download_id: String,
}

#[async_trait::async_trait]
impl DriveBackend for FailingFileMock {
    async fn about(&self) -> Result<gdrive_syncd::drive_client::DriveAbout, DriveError> {
        self.inner.about().await
    }
    async fn resolve_root_id(&self, root_ref: &str) -> Result<String, DriveError> {
        self.inner.resolve_root_id(root_ref).await
    }
    async fn get_start_page_token(&self) -> Result<String, DriveError> {
        self.inner.get_start_page_token().await
    }
    async fn list_changes(
        &self,
        page_token: &str,
    ) -> Result<gdrive_syncd::drive_client::ChangePage, DriveError> {
        self.inner.list_changes(page_token).await
    }
    async fn list_all_files(
        &self,
        root_id: &str,
    ) -> Result<Vec<gdrive_syncd::drive_client::RemoteFile>, DriveError> {
        self.inner.list_all_files(root_id).await
    }
    async fn get_file(
        &self,
        file_id: &str,
    ) -> Result<gdrive_syncd::drive_client::RemoteFile, DriveError> {
        self.inner.get_file(file_id).await
    }
    async fn create_folder(
        &self,
        name: &str,
        parent_id: &str,
    ) -> Result<gdrive_syncd::drive_client::RemoteFile, DriveError> {
        self.inner.create_folder(name, parent_id).await
    }
    async fn upload_new_file(
        &self,
        name: &str,
        parent_id: &str,
        local_path: &std::path::Path,
        mime_type: &str,
        modified_time: Option<i64>,
        resumable: bool,
    ) -> Result<gdrive_syncd::drive_client::RemoteFile, DriveError> {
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
        local_path: &std::path::Path,
        mime_type: &str,
        modified_time: Option<i64>,
        resumable: bool,
    ) -> Result<gdrive_syncd::drive_client::RemoteFile, DriveError> {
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
    ) -> Result<gdrive_syncd::drive_client::RemoteFile, DriveError> {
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
    async fn download_file(
        &self,
        file_id: &str,
        dest_path: &std::path::Path,
    ) -> Result<String, DriveError> {
        if file_id == self.fail_download_id {
            return Err(DriveError::InvalidRequest {
                status: 403,
                message: "permission denied".into(),
            });
        }
        self.inner.download_file(file_id, dest_path).await
    }
    async fn export_file(
        &self,
        file_id: &str,
        export_mime_type: &str,
        dest_path: &std::path::Path,
    ) -> Result<String, DriveError> {
        self.inner
            .export_file(file_id, export_mime_type, dest_path)
            .await
    }
}

/// Thin newtype forwarding `DriveBackend` to `Arc<MockDriveBackend>` so tests can retain direct mock access.
struct MockDriveHandle(Arc<MockDriveBackend>);

#[async_trait::async_trait]
impl DriveBackend for MockDriveHandle {
    async fn about(&self) -> Result<gdrive_syncd::drive_client::DriveAbout, DriveError> {
        self.0.about().await
    }
    async fn resolve_root_id(&self, root_ref: &str) -> Result<String, DriveError> {
        self.0.resolve_root_id(root_ref).await
    }
    async fn get_start_page_token(&self) -> Result<String, DriveError> {
        self.0.get_start_page_token().await
    }
    async fn list_changes(
        &self,
        page_token: &str,
    ) -> Result<gdrive_syncd::drive_client::ChangePage, DriveError> {
        self.0.list_changes(page_token).await
    }
    async fn list_all_files(
        &self,
        root_id: &str,
    ) -> Result<Vec<gdrive_syncd::drive_client::RemoteFile>, DriveError> {
        self.0.list_all_files(root_id).await
    }
    async fn get_file(
        &self,
        file_id: &str,
    ) -> Result<gdrive_syncd::drive_client::RemoteFile, DriveError> {
        self.0.get_file(file_id).await
    }
    async fn create_folder(
        &self,
        name: &str,
        parent_id: &str,
    ) -> Result<gdrive_syncd::drive_client::RemoteFile, DriveError> {
        self.0.create_folder(name, parent_id).await
    }
    async fn upload_new_file(
        &self,
        name: &str,
        parent_id: &str,
        local_path: &std::path::Path,
        mime_type: &str,
        modified_time: Option<i64>,
        resumable: bool,
    ) -> Result<gdrive_syncd::drive_client::RemoteFile, DriveError> {
        self.0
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
        local_path: &std::path::Path,
        mime_type: &str,
        modified_time: Option<i64>,
        resumable: bool,
    ) -> Result<gdrive_syncd::drive_client::RemoteFile, DriveError> {
        self.0
            .update_file_content(file_id, local_path, mime_type, modified_time, resumable)
            .await
    }
    async fn move_or_rename_file(
        &self,
        file_id: &str,
        new_name: Option<&str>,
        add_parent: Option<&str>,
        remove_parent: Option<&str>,
    ) -> Result<gdrive_syncd::drive_client::RemoteFile, DriveError> {
        self.0
            .move_or_rename_file(file_id, new_name, add_parent, remove_parent)
            .await
    }
    async fn trash_file(&self, file_id: &str) -> Result<(), DriveError> {
        self.0.trash_file(file_id).await
    }
    async fn delete_file(&self, file_id: &str) -> Result<(), DriveError> {
        self.0.delete_file(file_id).await
    }
    async fn download_file(
        &self,
        file_id: &str,
        dest_path: &std::path::Path,
    ) -> Result<String, DriveError> {
        self.0.download_file(file_id, dest_path).await
    }
    async fn export_file(
        &self,
        file_id: &str,
        export_mime_type: &str,
        dest_path: &std::path::Path,
    ) -> Result<String, DriveError> {
        self.0
            .export_file(file_id, export_mime_type, dest_path)
            .await
    }
}
