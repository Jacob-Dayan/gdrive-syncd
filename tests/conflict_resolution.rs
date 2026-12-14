use std::sync::Arc;
use std::time::Duration;

use tempfile::TempDir;

use gdrive_syncd::config::Config;
use gdrive_syncd::db::StateStore;
use gdrive_syncd::drive_client::mock::{MOCK_ROOT_ID, MockDriveBackend};
use gdrive_syncd::sync_engine::SyncEngine;

async fn setup_conflict_env() -> (
    TempDir,
    Config,
    StateStore,
    Arc<MockDriveBackend>,
    SyncEngine<MockDriveBackend>,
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
        debounce_ms: 10,
        in_flight_cooldown_ms: 30,
        ..Config::default()
    };

    let db = StateStore::open(&db_path).await.unwrap();
    let mock = Arc::new(MockDriveBackend::new());
    let engine = SyncEngine::new(cfg.clone(), db.clone(), Arc::clone(&mock)).unwrap();
    (dir, cfg, db, mock, engine)
}

fn find_conflict_files(dir: &std::path::Path, prefix: &str) -> Vec<std::path::PathBuf> {
    std::fs::read_dir(dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .map(|n| {
                    let s = n.to_string_lossy();
                    s.starts_with(prefix) && s.contains(".conflict-")
                })
                .unwrap_or(false)
        })
        .collect()
}

#[tokio::test]
async fn divergent_edits_on_remote_poll_preserve_both_copies() {
    let (_dir, cfg, db, mock, engine) = setup_conflict_env().await;

    let remote = mock
        .seed_remote_file(Some("f1"), "doc.txt", MOCK_ROOT_ID, b"base", 1_700_000_000)
        .await;
    engine.reconcile_all().await.unwrap();

    // Divergent local and remote edits
    tokio::fs::write(cfg.sync_dir.join("doc.txt"), b"local edit")
        .await
        .unwrap();
    mock.remote_modify_file(&remote.id, b"remote edit", 1_700_000_010)
        .await
        .unwrap();

    engine.poll_remote_changes().await.unwrap();

    assert_eq!(
        tokio::fs::read(cfg.sync_dir.join("doc.txt")).await.unwrap(),
        b"remote edit"
    );
    let conflicts = find_conflict_files(&cfg.sync_dir, "doc.conflict-");
    assert_eq!(conflicts.len(), 1);
    assert_eq!(tokio::fs::read(&conflicts[0]).await.unwrap(), b"local edit");
    assert_eq!(db.summary().await.unwrap().conflicts, 1);
}

#[tokio::test]
async fn divergent_edits_caught_on_local_pre_upload_check() {
    let (_dir, cfg, db, mock, engine) = setup_conflict_env().await;

    let remote = mock
        .seed_remote_file(Some("f2"), "notes.md", MOCK_ROOT_ID, b"v1", 1_700_000_000)
        .await;
    engine.reconcile_all().await.unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;

    // Both sides change before poll runs; local watcher triggers first.
    mock.remote_modify_file(&remote.id, b"remote v2", 1_700_000_010)
        .await
        .unwrap();
    tokio::fs::write(cfg.sync_dir.join("notes.md"), b"local v2")
        .await
        .unwrap();

    engine
        .handle_local_paths(vec![cfg.sync_dir.join("notes.md")])
        .await
        .unwrap();

    assert_eq!(
        tokio::fs::read(cfg.sync_dir.join("notes.md"))
            .await
            .unwrap(),
        b"remote v2"
    );
    let conflicts = find_conflict_files(&cfg.sync_dir, "notes.conflict-");
    assert_eq!(conflicts.len(), 1);
    assert_eq!(tokio::fs::read(&conflicts[0]).await.unwrap(), b"local v2");
    assert_eq!(db.summary().await.unwrap().conflicts, 1);
}

#[tokio::test]
async fn remote_trash_preserves_uncommitted_local_edits() {
    let (_dir, cfg, _db, mock, engine) = setup_conflict_env().await;

    let remote = mock
        .seed_remote_file(
            Some("f3"),
            "important.txt",
            MOCK_ROOT_ID,
            b"v1",
            1_700_000_000,
        )
        .await;
    engine.reconcile_all().await.unwrap();

    tokio::fs::write(
        cfg.sync_dir.join("important.txt"),
        b"uncommitted local work",
    )
    .await
    .unwrap();
    mock.remote_trash(&remote.id).await.unwrap();

    engine.poll_remote_changes().await.unwrap();

    // Local edits must never be deleted!
    let content = tokio::fs::read(cfg.sync_dir.join("important.txt"))
        .await
        .unwrap();
    assert_eq!(content, b"uncommitted local work");

    // And they should be re-uploaded as an active file on Drive.
    let reuploaded = mock
        .find_by_name_and_parent("important.txt", MOCK_ROOT_ID)
        .await
        .expect("uncommitted local edits re-uploaded");
    assert_ne!(reuploaded.id, remote.id);
    assert_eq!(
        mock.read_remote_bytes(&reuploaded.id).await.unwrap(),
        b"uncommitted local work"
    );
}

#[tokio::test]
async fn initial_reconcile_collision_preserves_both_versions() {
    let (_dir, cfg, _db, mock, engine) = setup_conflict_env().await;

    tokio::fs::write(cfg.sync_dir.join("shared.txt"), b"local init")
        .await
        .unwrap();
    mock.seed_remote_file(
        Some("f-init"),
        "shared.txt",
        MOCK_ROOT_ID,
        b"remote init",
        1_700_000_000,
    )
    .await;

    engine.reconcile_all().await.unwrap();

    assert_eq!(
        tokio::fs::read(cfg.sync_dir.join("shared.txt"))
            .await
            .unwrap(),
        b"remote init"
    );
    let conflicts = find_conflict_files(&cfg.sync_dir, "shared.conflict-");
    assert_eq!(conflicts.len(), 1);
    assert_eq!(tokio::fs::read(&conflicts[0]).await.unwrap(), b"local init");
}
