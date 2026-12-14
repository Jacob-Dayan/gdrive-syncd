use std::sync::Arc;
use std::time::Duration;

use tempfile::TempDir;
use tokio_util::sync::CancellationToken;

use gdrive_syncd::config::Config;
use gdrive_syncd::db::StateStore;
use gdrive_syncd::drive_client::mock::{MOCK_ROOT_ID, MockDriveBackend};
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
        credentials_path: dir.path().join("creds.json"),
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
