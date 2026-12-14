use std::collections::HashMap;
use std::sync::Arc;

use tempfile::TempDir;

use gdrive_syncd::config::{Config, WorkspaceDocsMode};
use gdrive_syncd::db::StateStore;
use gdrive_syncd::drive_client::mock::{MOCK_ROOT_ID, MockDriveBackend};
use gdrive_syncd::sync_engine::SyncEngine;

async fn setup_mode_env(
    workspace_mode: WorkspaceDocsMode,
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
        credentials_path: dir.path().join("creds.json"),
        token_cache_path: dir.path().join("tokens.json"),
        workspace_docs_mode: workspace_mode,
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
async fn gdriveignore_and_builtin_exclusions_prevent_uploads() {
    let (_dir, cfg, _db, mock, engine) = setup_mode_env(WorkspaceDocsMode::Skip).await;

    tokio::fs::write(
        cfg.sync_dir.join(".gdriveignore"),
        "*.log\n!keep.log\nbuild/\n",
    )
    .await
    .unwrap();
    tokio::fs::create_dir_all(cfg.sync_dir.join("build"))
        .await
        .unwrap();

    tokio::fs::write(cfg.sync_dir.join("debug.log"), b"ignored")
        .await
        .unwrap();
    tokio::fs::write(cfg.sync_dir.join("keep.log"), b"kept")
        .await
        .unwrap();
    tokio::fs::write(cfg.sync_dir.join("build/artifact.bin"), b"ignored")
        .await
        .unwrap();
    tokio::fs::write(cfg.sync_dir.join(".gdrive-syncd-tmp-abc"), b"tmp")
        .await
        .unwrap();
    tokio::fs::write(cfg.sync_dir.join("notes.txt.swp"), b"swap")
        .await
        .unwrap();
    tokio::fs::write(cfg.sync_dir.join("draft~"), b"tilde")
        .await
        .unwrap();
    tokio::fs::write(cfg.sync_dir.join(".DS_Store"), b"mac")
        .await
        .unwrap();
    tokio::fs::write(cfg.sync_dir.join("normal.txt"), b"ok")
        .await
        .unwrap();

    engine.reconcile_all().await.unwrap();

    assert!(
        mock.find_by_name_and_parent("normal.txt", MOCK_ROOT_ID)
            .await
            .is_some()
    );
    assert!(
        mock.find_by_name_and_parent("keep.log", MOCK_ROOT_ID)
            .await
            .is_some()
    );
    assert!(
        mock.find_by_name_and_parent("debug.log", MOCK_ROOT_ID)
            .await
            .is_none()
    );
    assert!(
        mock.find_by_name_and_parent("build", MOCK_ROOT_ID)
            .await
            .is_none()
    );
    assert!(
        mock.find_by_name_and_parent(".gdriveignore", MOCK_ROOT_ID)
            .await
            .is_none()
    );
    assert!(
        mock.find_by_name_and_parent(".gdrive-syncd-tmp-abc", MOCK_ROOT_ID)
            .await
            .is_none()
    );
    assert!(
        mock.find_by_name_and_parent("notes.txt.swp", MOCK_ROOT_ID)
            .await
            .is_none()
    );
    assert!(
        mock.find_by_name_and_parent("draft~", MOCK_ROOT_ID)
            .await
            .is_none()
    );
    assert!(
        mock.find_by_name_and_parent(".DS_Store", MOCK_ROOT_ID)
            .await
            .is_none()
    );

    // Also confirm handle_local_paths ignores watcher events for excluded files.
    mock.clear_ops().await;
    tokio::fs::write(cfg.sync_dir.join("extra.log"), b"ignored2")
        .await
        .unwrap();
    engine
        .handle_local_paths(vec![
            cfg.sync_dir.join("extra.log"),
            cfg.sync_dir.join("notes.txt.swp"),
        ])
        .await
        .unwrap();
    assert_eq!(mock.upload_count().await, 0);
}

#[tokio::test]
async fn workspace_native_docs_skip_and_export_modes() {
    // 1. Skip mode (default)
    let (_dir_skip, cfg_skip, _db_skip, mock_skip, engine_skip) =
        setup_mode_env(WorkspaceDocsMode::Skip).await;

    let mut doc_exports = HashMap::new();
    doc_exports.insert(
        "application/vnd.openxmlformats-officedocument.wordprocessingml.document".to_string(),
        b"DOCX_BYTES".to_vec(),
    );
    let mut sheet_exports = HashMap::new();
    sheet_exports.insert(
        "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet".to_string(),
        b"XLSX_BYTES".to_vec(),
    );

    mock_skip
        .seed_workspace_doc(
            Some("ws-doc"),
            "Spec",
            MOCK_ROOT_ID,
            "application/vnd.google-apps.document",
            doc_exports.clone(),
            1_700_000_001,
        )
        .await;
    mock_skip
        .seed_workspace_doc(
            Some("ws-form"),
            "Survey",
            MOCK_ROOT_ID,
            "application/vnd.google-apps.form",
            HashMap::new(),
            1_700_000_002,
        )
        .await;
    mock_skip
        .seed_remote_file(
            Some("reg"),
            "plain.txt",
            MOCK_ROOT_ID,
            b"plain",
            1_700_000_003,
        )
        .await;

    engine_skip.reconcile_all().await.unwrap();
    assert!(cfg_skip.sync_dir.join("plain.txt").is_file());
    assert!(!cfg_skip.sync_dir.join("Spec").exists());
    assert!(!cfg_skip.sync_dir.join("Spec.docx").exists());
    assert!(!cfg_skip.sync_dir.join("Survey").exists());

    // 2. Export mode
    let (_dir_exp, cfg_exp, _db_exp, mock_exp, engine_exp) =
        setup_mode_env(WorkspaceDocsMode::Export).await;

    mock_exp
        .seed_workspace_doc(
            Some("ws-doc"),
            "Spec",
            MOCK_ROOT_ID,
            "application/vnd.google-apps.document",
            doc_exports,
            1_700_000_001,
        )
        .await;
    mock_exp
        .seed_workspace_doc(
            Some("ws-sheet"),
            "Budget",
            MOCK_ROOT_ID,
            "application/vnd.google-apps.spreadsheet",
            sheet_exports,
            1_700_000_002,
        )
        .await;
    mock_exp
        .seed_workspace_doc(
            Some("ws-shortcut"),
            "Link",
            MOCK_ROOT_ID,
            "application/vnd.google-apps.shortcut",
            HashMap::new(),
            1_700_000_003,
        )
        .await;

    engine_exp.reconcile_all().await.unwrap();
    assert_eq!(
        tokio::fs::read(cfg_exp.sync_dir.join("Spec.docx"))
            .await
            .unwrap(),
        b"DOCX_BYTES"
    );
    assert_eq!(
        tokio::fs::read(cfg_exp.sync_dir.join("Budget.xlsx"))
            .await
            .unwrap(),
        b"XLSX_BYTES"
    );
    assert!(!cfg_exp.sync_dir.join("Link").exists());

    // Local edit to exported read-only file must not crash or upload.
    mock_exp.clear_ops().await;
    tokio::fs::write(cfg_exp.sync_dir.join("Spec.docx"), b"local tamper")
        .await
        .unwrap();
    engine_exp
        .handle_local_paths(vec![cfg_exp.sync_dir.join("Spec.docx")])
        .await
        .unwrap();
    assert_eq!(mock_exp.upload_count().await, 0);
}
