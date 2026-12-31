use std::sync::Arc;

use tempfile::TempDir;

use gdrive_syncd::config::Config;
use gdrive_syncd::db::StateStore;
use gdrive_syncd::drive_client::mock::{MOCK_ROOT_ID, MockDriveBackend, MockOp};
use gdrive_syncd::hash::get_file_mtime;
use gdrive_syncd::sync_engine::SyncEngine;

async fn setup_test_env(
    trash_on_delete: bool,
    resumable_threshold: u64,
) -> (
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
        credentials_path: None,
        token_cache_path: dir.path().join("tokens.json"),
        trash_on_delete,
        resumable_upload_threshold_bytes: resumable_threshold,
        debounce_ms: 100,
        in_flight_cooldown_ms: 300,
        ..Config::default()
    };

    let db = StateStore::open(&db_path).await.unwrap();
    let mock = Arc::new(MockDriveBackend::new());
    let engine = SyncEngine::new(cfg.clone(), db.clone(), Arc::clone(&mock)).unwrap();
    (dir, cfg, db, mock, engine)
}

#[tokio::test]
async fn initial_reconcile_uploads_downloads_and_adopts_identical() {
    let (_dir, cfg, db, mock, engine) = setup_test_env(true, 1024 * 1024).await;

    // 1. Remote-only file with explicit mtime
    let remote_ts = 1_700_000_555i64;
    mock.seed_remote_file(
        Some("r-only"),
        "cloud.txt",
        MOCK_ROOT_ID,
        b"from cloud",
        remote_ts,
    )
    .await;

    // 2. Identical file on both sides
    mock.seed_remote_file(
        Some("both-id"),
        "same.txt",
        MOCK_ROOT_ID,
        b"identical content",
        1_700_000_100,
    )
    .await;
    tokio::fs::write(cfg.sync_dir.join("same.txt"), b"identical content")
        .await
        .unwrap();

    // 3. Local-only file inside nested subfolder
    tokio::fs::create_dir_all(cfg.sync_dir.join("sub"))
        .await
        .unwrap();
    tokio::fs::write(cfg.sync_dir.join("sub/local.txt"), b"from local")
        .await
        .unwrap();

    mock.clear_changes().await;
    mock.clear_ops().await;

    engine.reconcile_all().await.unwrap();

    // Remote-only downloaded with preserved mtime
    let cloud_local = tokio::fs::read(cfg.sync_dir.join("cloud.txt"))
        .await
        .unwrap();
    assert_eq!(cloud_local, b"from cloud");
    assert_eq!(
        get_file_mtime(cfg.sync_dir.join("cloud.txt"))
            .await
            .unwrap(),
        remote_ts
    );

    // Local-only uploaded into created remote folder
    let remote_sub = mock
        .find_by_name_and_parent("sub", MOCK_ROOT_ID)
        .await
        .expect("sub folder created remotely");
    let remote_local = mock
        .find_by_name_and_parent("local.txt", &remote_sub.id)
        .await
        .expect("local.txt uploaded");
    assert_eq!(
        mock.read_remote_bytes(&remote_local.id).await.unwrap(),
        b"from local"
    );

    // Identical file adopted with zero upload/download ops
    let ops = mock.recorded_ops().await;
    assert!(!ops.iter().any(|op| matches!(
        op,
        MockOp::Download { file_id } if file_id == "both-id"
    )));
    assert!(!ops.iter().any(|op| matches!(
        op,
        MockOp::UploadNew { name, .. } if name == "same.txt"
    )));
    assert!(db.get_by_path("same.txt").await.unwrap().is_some());
}

#[tokio::test]
async fn local_create_modify_rename_move_trash_and_permanent_delete() {
    let (_dir, cfg, db, mock, engine) = setup_test_env(true, 1024 * 1024).await;
    engine.reconcile_all().await.unwrap();

    // Create file & folder locally
    tokio::fs::write(cfg.sync_dir.join("draft.txt"), b"v1")
        .await
        .unwrap();
    tokio::fs::create_dir_all(cfg.sync_dir.join("docs"))
        .await
        .unwrap();
    engine
        .handle_local_paths(vec![
            cfg.sync_dir.join("draft.txt"),
            cfg.sync_dir.join("docs"),
        ])
        .await
        .unwrap();

    let remote_draft = mock
        .find_by_name_and_parent("draft.txt", MOCK_ROOT_ID)
        .await
        .unwrap();
    let remote_docs = mock
        .find_by_name_and_parent("docs", MOCK_ROOT_ID)
        .await
        .unwrap();

    // Modify file
    tokio::fs::write(cfg.sync_dir.join("draft.txt"), b"v2 modified")
        .await
        .unwrap();
    engine
        .handle_local_paths(vec![cfg.sync_dir.join("draft.txt")])
        .await
        .unwrap();
    assert_eq!(
        mock.read_remote_bytes(&remote_draft.id).await.unwrap(),
        b"v2 modified"
    );

    // Rename & move into docs/
    mock.clear_ops().await;
    tokio::fs::rename(
        cfg.sync_dir.join("draft.txt"),
        cfg.sync_dir.join("docs/final.txt"),
    )
    .await
    .unwrap();
    engine
        .handle_local_paths(vec![
            cfg.sync_dir.join("draft.txt"),
            cfg.sync_dir.join("docs/final.txt"),
        ])
        .await
        .unwrap();

    let ops = mock.recorded_ops().await;
    assert!(ops.iter().any(|op| matches!(
        op,
        MockOp::MoveOrRename { file_id, new_name: Some(n), add_parent: Some(p), .. }
        if file_id == &remote_draft.id && n == "final.txt" && p == &remote_docs.id
    )));
    assert_eq!(
        db.get_by_id(&remote_draft.id)
            .await
            .unwrap()
            .unwrap()
            .local_rel_path,
        "docs/final.txt"
    );

    // Directory rename docs -> archive
    tokio::fs::rename(cfg.sync_dir.join("docs"), cfg.sync_dir.join("archive"))
        .await
        .unwrap();
    engine
        .handle_local_paths(vec![
            cfg.sync_dir.join("docs"),
            cfg.sync_dir.join("archive"),
        ])
        .await
        .unwrap();
    assert_eq!(
        db.get_by_id(&remote_draft.id)
            .await
            .unwrap()
            .unwrap()
            .local_rel_path,
        "archive/final.txt"
    );

    // Local delete -> trash remotely (trash_on_delete = true)
    mock.clear_ops().await;
    tokio::fs::remove_file(cfg.sync_dir.join("archive/final.txt"))
        .await
        .unwrap();
    engine
        .handle_local_paths(vec![cfg.sync_dir.join("archive/final.txt")])
        .await
        .unwrap();
    assert!(
        mock.recorded_ops()
            .await
            .iter()
            .any(|op| matches!(op, MockOp::Trash { file_id } if file_id == &remote_draft.id))
    );
    assert!(db.get_by_id(&remote_draft.id).await.unwrap().is_none());

    // Now verify permanent delete when trash_on_delete = false
    let (_dir2, cfg2, _db2, mock2, engine2) = setup_test_env(false, 1024 * 1024).await;
    tokio::fs::write(cfg2.sync_dir.join("temp.txt"), b"bye")
        .await
        .unwrap();
    engine2.reconcile_all().await.unwrap();
    let remote_temp = mock2
        .find_by_name_and_parent("temp.txt", MOCK_ROOT_ID)
        .await
        .unwrap();
    mock2.clear_ops().await;

    tokio::fs::remove_file(cfg2.sync_dir.join("temp.txt"))
        .await
        .unwrap();
    engine2
        .handle_local_paths(vec![cfg2.sync_dir.join("temp.txt")])
        .await
        .unwrap();
    assert!(
        mock2
            .recorded_ops()
            .await
            .iter()
            .any(|op| matches!(op, MockOp::Delete { file_id } if file_id == &remote_temp.id))
    );
}

#[tokio::test]
async fn resumable_upload_triggers_above_threshold() {
    let (_dir, cfg, _db, mock, engine) = setup_test_env(true, 1024).await;

    tokio::fs::write(cfg.sync_dir.join("small.bin"), vec![1u8; 512])
        .await
        .unwrap();
    tokio::fs::write(cfg.sync_dir.join("large.bin"), vec![2u8; 2048])
        .await
        .unwrap();

    engine.reconcile_all().await.unwrap();
    let ops = mock.recorded_ops().await;
    assert!(ops.iter().any(|op| matches!(
        op,
        MockOp::UploadNew { name, resumable: false, .. } if name == "small.bin"
    )));
    assert!(ops.iter().any(|op| matches!(
        op,
        MockOp::UploadNew { name, resumable: true, .. } if name == "large.bin"
    )));

    mock.clear_ops().await;
    tokio::fs::write(cfg.sync_dir.join("large.bin"), vec![3u8; 4096])
        .await
        .unwrap();
    engine
        .handle_local_paths(vec![cfg.sync_dir.join("large.bin")])
        .await
        .unwrap();
    assert!(mock.recorded_ops().await.iter().any(|op| matches!(
        op,
        MockOp::UpdateContent {
            resumable: true,
            ..
        }
    )));
}

#[tokio::test]
async fn cloud_to_local_create_modify_rename_folder_move_and_trash() {
    let (_dir, cfg, db, mock, engine) = setup_test_env(true, 1024 * 1024).await;
    mock.set_change_page_size(2).await;

    let dir_a = mock
        .seed_remote_folder(Some("d-a"), "folder_a", MOCK_ROOT_ID, 1_700_000_010)
        .await;
    let alpha = mock
        .seed_remote_file(
            Some("f-alpha"),
            "alpha.txt",
            &dir_a.id,
            b"alpha v1",
            1_700_000_010,
        )
        .await;
    let gone = mock
        .seed_remote_file(
            Some("f-gone"),
            "gone.txt",
            MOCK_ROOT_ID,
            b"bye",
            1_700_000_010,
        )
        .await;

    engine.reconcile_all().await.unwrap();
    assert!(cfg.sync_dir.join("folder_a/alpha.txt").is_file());
    assert!(cfg.sync_dir.join("gone.txt").is_file());

    // Remote operations spanning multiple change pages
    mock.seed_remote_file(
        Some("f-beta"),
        "beta.txt",
        MOCK_ROOT_ID,
        b"beta v1",
        1_700_000_020,
    )
    .await;
    mock.remote_modify_file(&alpha.id, b"alpha v2", 1_700_000_030)
        .await
        .unwrap();
    mock.remote_move_or_rename(&dir_a.id, Some("folder_b"), None, 1_700_000_040)
        .await
        .unwrap();
    mock.remote_move_or_rename(
        "f-beta",
        Some("beta_moved.txt"),
        Some(&dir_a.id),
        1_700_000_050,
    )
    .await
    .unwrap();
    mock.remote_trash(&gone.id).await.unwrap();

    engine.poll_remote_changes().await.unwrap();

    assert!(!cfg.sync_dir.join("folder_a").exists());
    assert!(!cfg.sync_dir.join("gone.txt").exists());
    assert!(!cfg.sync_dir.join("beta.txt").exists());
    assert_eq!(
        tokio::fs::read(cfg.sync_dir.join("folder_b/alpha.txt"))
            .await
            .unwrap(),
        b"alpha v2"
    );
    assert_eq!(
        tokio::fs::read(cfg.sync_dir.join("folder_b/beta_moved.txt"))
            .await
            .unwrap(),
        b"beta v1"
    );
    assert_eq!(
        db.get_by_id(&alpha.id)
            .await
            .unwrap()
            .unwrap()
            .local_rel_path,
        "folder_b/alpha.txt"
    );
}

#[tokio::test]
async fn duplicate_remote_filenames_disambiguated_deterministically() {
    let (_dir, cfg, _db, mock, engine) = setup_test_env(true, 1024 * 1024).await;

    mock.seed_remote_file(
        Some("id_0001"),
        "notes.txt",
        MOCK_ROOT_ID,
        b"first",
        1_700_000_001,
    )
    .await;
    mock.seed_remote_file(
        Some("id_0002"),
        "notes.txt",
        MOCK_ROOT_ID,
        b"second",
        1_700_000_002,
    )
    .await;

    engine.reconcile_all().await.unwrap();

    let first = tokio::fs::read(cfg.sync_dir.join("notes.txt"))
        .await
        .unwrap();
    let second = tokio::fs::read(cfg.sync_dir.join("notes (id-id_0002).txt"))
        .await
        .unwrap();
    assert_eq!(first, b"first");
    assert_eq!(second, b"second");
}

#[tokio::test]
async fn empty_file_delete_and_create_not_treated_as_rename() {
    let (_dir, cfg, db, mock, engine) = setup_test_env(true, 1024 * 1024).await;

    let old_path = cfg.sync_dir.join("old_empty.txt");
    let new_path = cfg.sync_dir.join("new_empty.txt");
    tokio::fs::write(&old_path, b"").await.unwrap();
    engine.reconcile_all().await.unwrap();

    let remote_old = mock
        .find_by_name_and_parent("old_empty.txt", MOCK_ROOT_ID)
        .await
        .unwrap();
    mock.clear_ops().await;

    tokio::fs::remove_file(&old_path).await.unwrap();
    tokio::fs::write(&new_path, b"").await.unwrap();
    engine
        .handle_local_paths(vec![old_path, new_path])
        .await
        .unwrap();

    let ops = mock.recorded_ops().await;
    assert!(
        !ops.iter()
            .any(|op| matches!(op, MockOp::MoveOrRename { .. })),
        "empty delete+create must not be misclassified as rename: {ops:?}"
    );
    assert!(
        ops.iter()
            .any(|op| matches!(op, MockOp::UploadNew { name, .. } if name == "new_empty.txt")),
        "expected UploadNew for new_empty.txt, got: {ops:?}"
    );
    assert!(
        ops.iter()
            .any(|op| matches!(op, MockOp::Trash { file_id } if file_id == &remote_old.id)),
        "expected Trash for old_empty.txt, got: {ops:?}"
    );
    assert!(db.get_by_id(&remote_old.id).await.unwrap().is_none());
    assert!(db.get_by_path("new_empty.txt").await.unwrap().is_some());
}
