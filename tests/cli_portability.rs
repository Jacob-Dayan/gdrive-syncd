use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Output};

use tempfile::TempDir;

fn run_clean_env(tmp: &Path, args: &[&str]) -> Output {
    let bin = env!("CARGO_BIN_EXE_gdrive-syncd");
    Command::new(bin)
        .args(args)
        .env_clear()
        .env("HOME", tmp)
        .env("XDG_CONFIG_HOME", tmp.join("cfg"))
        .env("XDG_DATA_HOME", tmp.join("data"))
        .env("PATH", "/usr/bin:/bin")
        .output()
        .unwrap()
}

#[test]
fn clean_env_init_and_status_respect_xdg_and_private_permissions() {
    let tmp = TempDir::new().unwrap();

    let init_out = run_clean_env(tmp.path(), &["init"]);
    assert!(
        init_out.status.success(),
        "init failed: {}",
        String::from_utf8_lossy(&init_out.stderr)
    );

    let cfg_dir = tmp.path().join("cfg/gdrive-syncd");
    let data_dir = tmp.path().join("data/gdrive-syncd");
    let sync_dir = tmp.path().join("GoogleDrive");

    assert!(cfg_dir.join("config.toml").is_file());
    assert!(sync_dir.is_dir());
    assert!(sync_dir.join(".gdriveignore").is_file());
    assert!(data_dir.is_dir());

    let cfg_mode = std::fs::metadata(&cfg_dir).unwrap().permissions().mode() & 0o777;
    let data_mode = std::fs::metadata(&data_dir).unwrap().permissions().mode() & 0o777;
    assert_eq!(cfg_mode, 0o700);
    assert_eq!(data_mode, 0o700);

    let status_out = run_clean_env(tmp.path(), &["status", "--json"]);
    assert!(
        status_out.status.success(),
        "status failed: {}",
        String::from_utf8_lossy(&status_out.stderr)
    );
    assert!(data_dir.join("state.db").is_file());

    let parsed: serde_json::Value = serde_json::from_slice(&status_out.stdout).unwrap();
    assert_eq!(parsed["total_files"], 0);
    assert_eq!(parsed["total_dirs"], 0);
}

#[test]
fn tilde_paths_in_config_expand_against_isolated_home() {
    let tmp = TempDir::new().unwrap();
    let custom_cfg = tmp.path().join("tilde_config.toml");
    std::fs::write(
        &custom_cfg,
        r#"
sync_dir = "~/MyDrive"
credentials_path = "~/secrets/credentials.json"
token_cache_path = "~/custom_data/token_cache.json"
db_path = "~/custom_data/state.db"
"#,
    )
    .unwrap();

    let status_out = run_clean_env(
        tmp.path(),
        &["--config", custom_cfg.to_str().unwrap(), "status", "--json"],
    );
    assert!(
        status_out.status.success(),
        "status with ~ config failed: {}",
        String::from_utf8_lossy(&status_out.stderr)
    );
    assert!(tmp.path().join("custom_data/state.db").is_file());
}

#[test]
fn missing_config_returns_clean_error_without_panic() {
    let tmp = TempDir::new().unwrap();
    let bin = env!("CARGO_BIN_EXE_gdrive-syncd");

    for subcmd in ["auth", "status"] {
        let out = run_clean_env(tmp.path(), &[subcmd]);
        assert!(!out.status.success());

        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            !stderr.contains("panicked at"),
            "unexpected panic for {subcmd}: {stderr}"
        );
        assert!(
            !stderr.contains("os error 2"),
            "unexpected raw OS errno for {subcmd}: {stderr}"
        );
        assert!(
            stderr.contains(&format!("{bin} init")),
            "expected `{bin} init` prompt for {subcmd}, got: {stderr}"
        );
    }

    let custom_cfg = tmp.path().join("custom.toml");
    let custom_out = run_clean_env(
        tmp.path(),
        &["--config", custom_cfg.to_str().unwrap(), "auth"],
    );
    assert!(!custom_out.status.success());
    let custom_stderr = String::from_utf8_lossy(&custom_out.stderr);
    assert!(
        custom_stderr.contains(&format!("{bin} --config {} init", custom_cfg.display())),
        "expected custom --config init prompt, got: {custom_stderr}"
    );
}

#[test]
fn nonexistent_explicit_credentials_errors_cleanly_without_panic() {
    let tmp = TempDir::new().unwrap();
    let missing_creds = tmp.path().join("nonexistent_creds.json");

    let init_out = run_clean_env(
        tmp.path(),
        &["init", "--credentials", missing_creds.to_str().unwrap()],
    );
    assert!(!init_out.status.success());
    let init_stderr = String::from_utf8_lossy(&init_out.stderr);
    assert!(!init_stderr.contains("panicked at"));
    assert!(init_stderr.contains("credentials file not found"));

    // Default init without --credentials succeeds cleanly, and auth with explicit missing
    // --credentials fails cleanly without panicking.
    assert!(run_clean_env(tmp.path(), &["init"]).status.success());
    let auth_out = run_clean_env(
        tmp.path(),
        &["auth", "--credentials", missing_creds.to_str().unwrap()],
    );
    assert!(!auth_out.status.success());
    let auth_stderr = String::from_utf8_lossy(&auth_out.stderr);
    assert!(!auth_stderr.contains("panicked at"));
    assert!(auth_stderr.contains("credentials file not found"));
}

#[test]
fn init_prints_only_single_auth_next_step() {
    let tmp = TempDir::new().unwrap();
    let bin = env!("CARGO_BIN_EXE_gdrive-syncd");

    let out = run_clean_env(tmp.path(), &["init"]);
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("Next step:"));
    assert!(stdout.contains(&format!("Run: {bin} auth")));
    assert!(!stdout.contains("Next steps:"));
    assert!(!stdout.contains("daemon"));

    let custom_cfg = tmp.path().join("custom/config.toml");
    let custom_out = run_clean_env(
        tmp.path(),
        &["--config", custom_cfg.to_str().unwrap(), "init"],
    );
    assert!(custom_out.status.success());
    let custom_stdout = String::from_utf8_lossy(&custom_out.stdout);
    assert!(custom_stdout.contains(&format!(
        "Run: {bin} --config {} auth",
        custom_cfg.display()
    )));
    assert!(!custom_stdout.contains("daemon"));
}
