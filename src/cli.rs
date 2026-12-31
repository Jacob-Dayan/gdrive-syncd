//! Command-line interface (`clap`) and subcommand handlers.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use clap::{Parser, Subcommand};
use tokio_util::sync::CancellationToken;

use crate::auth::{AUTH_HTTP_TIMEOUT, authenticate_interactive, has_compile_time_credentials};
use crate::config::{Config, ensure_private_dir, expand_tilde, invoked_program_name};
use crate::db::StateStore;
use crate::db::models::SyncSummary;
use crate::drive_client::DriveBackend;
use crate::drive_client::google::GoogleDriveBackend;
use crate::drive_client::retry::RetryingDriveBackend;
use crate::error::SyncError;
use crate::ignore_rules::GDRIVEIGNORE_FILENAME;
use crate::sync_engine::SyncEngine;

const STARTER_GDRIVEIGNORE: &str = "\
# Patterns in this file follow .gitignore syntax.
# Built-in exclusions (.gdriveignore, *.swp, *~, .DS_Store, etc.) always apply.
*.tmp
";

/// Bidirectional Google Drive sync daemon for Linux.
#[derive(Debug, Parser)]
#[command(name = "gdrive-syncd", version, about)]
pub struct Cli {
    /// Path to configuration TOML file (defaults to ~/.config/gdrive-syncd/config.toml).
    #[arg(long, global = true, value_name = "PATH")]
    pub config: Option<PathBuf>,

    /// Optional path to a custom OAuth2 Desktop App credentials.json override.
    #[arg(long, global = true, value_name = "PATH")]
    pub credentials: Option<PathBuf>,

    /// Log level filter (e.g. trace, debug, info, warn, error).
    #[arg(long, global = true, default_value = "info", value_name = "LEVEL")]
    pub log_level: String,

    /// Emit structured logs directly to systemd journald (auto-enabled under JOURNAL_STREAM).
    #[arg(long, global = true)]
    pub journald: bool,

    /// Subcommand to execute.
    #[command(subcommand)]
    pub command: Command,
}

/// Available `gdrive-syncd` subcommands.
#[derive(Debug, Subcommand)]
pub enum Command {
    /// Initialize configuration, sync directory, and starter .gdriveignore.
    Init {
        /// Local directory to synchronize with Google Drive.
        #[arg(long, value_name = "PATH")]
        sync_dir: Option<PathBuf>,

        /// Directory for state database and token cache (defaults to ~/.local/share/gdrive-syncd).
        #[arg(long, value_name = "PATH")]
        data_dir: Option<PathBuf>,

        /// Overwrite existing config.toml if present.
        #[arg(long)]
        force: bool,
    },

    /// Perform interactive browser OAuth2 authentication and cache refresh token.
    Auth,

    /// Run the continuous bidirectional sync daemon.
    Daemon,

    /// Display current synchronization state and statistics.
    Status {
        /// Output status summary as pretty-printed JSON.
        #[arg(long)]
        json: bool,
    },

    /// Perform an immediate one-shot reconciliation with Google Drive.
    Resync {
        /// Clear saved change page token before reconciling from scratch.
        #[arg(long)]
        full: bool,
    },
}

/// Resolves the effective configuration file path from `--config` or XDG default.
pub fn resolve_config_path(cli_config: Option<&Path>) -> PathBuf {
    cli_config
        .map(expand_tilde)
        .unwrap_or_else(Config::default_config_path)
}

/// Executes a parsed [`Cli`] command with the provided cancellation token.
pub async fn execute_command(cli: Cli, cancel: CancellationToken) -> Result<(), SyncError> {
    let config_path = resolve_config_path(cli.config.as_deref());
    let cli_creds = cli.credentials.as_deref().map(expand_tilde);

    match cli.command {
        Command::Init {
            sync_dir,
            data_dir,
            force,
        } => {
            let cfg = run_init(&config_path, sync_dir, cli_creds, data_dir, force).await?;
            println!("Initialized gdrive-syncd configuration:");
            println!("  config:      {}", config_path.display());
            println!("  sync_dir:    {}", cfg.sync_dir.display());
            let default_creds = Config::default_credentials_path();
            match &cfg.credentials_path {
                Some(path) => println!("  credentials: {}", path.display()),
                None if default_creds.exists() => {
                    println!("  credentials: {}", default_creds.display());
                }
                None if has_compile_time_credentials() => println!(
                    "  credentials: compile-time default (override with --credentials or {})",
                    default_creds.display()
                ),
                None => println!(
                    "  credentials: not configured (pass --credentials <PATH>, place credentials.json at {}, or use an official release binary)",
                    default_creds.display()
                ),
            }
            println!("  token_cache: {}", cfg.token_cache_path.display());
            println!("  database:    {}", cfg.db_path.display());
            println!();
            let prog = invoked_program_name();
            println!("{}", format_next_step(&prog, cli.config.as_deref(), "auth"));
            Ok(())
        }
        Command::Auth => {
            let cfg = Config::load_with_cli_hint(&config_path, cli.config.as_deref())?;
            let effective_creds = cli_creds.or_else(|| cfg.credentials_path.clone());
            let auth = authenticate_interactive(
                effective_creds.as_deref(),
                &cfg.token_cache_path,
                cancel.clone(),
            )
            .await?;
            let backend = GoogleDriveBackend::from_authenticator(auth)?;
            let about_res = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(SyncError::Cancelled),
                res = tokio::time::timeout(AUTH_HTTP_TIMEOUT, backend.about()) => res,
            };
            let about = match about_res {
                Ok(Ok(about)) => about,
                Ok(Err(err)) => return Err(err.into()),
                Err(_) => {
                    return Err(SyncError::Auth(format!(
                        "timed out after {}s verifying Google Drive account",
                        AUTH_HTTP_TIMEOUT.as_secs()
                    )));
                }
            };
            println!(
                "Authenticated Google Drive account: {} ({})",
                about.display_name.as_deref().unwrap_or("Unknown"),
                about.email_address.as_deref().unwrap_or("no email")
            );
            let prog = invoked_program_name();
            println!(
                "\n{}",
                format_next_step(&prog, cli.config.as_deref(), "daemon")
            );
            Ok(())
        }
        Command::Daemon => {
            let cfg = Config::load_with_cli_hint(&config_path, cli.config.as_deref())?;
            let effective_creds = cli_creds.or_else(|| cfg.credentials_path.clone());
            let db = StateStore::open(&cfg.db_path).await?;
            let raw_backend =
                GoogleDriveBackend::connect(effective_creds.as_deref(), &cfg.token_cache_path)
                    .await?;
            let retrying = Arc::new(RetryingDriveBackend::new(
                raw_backend,
                cfg.max_retries,
                Duration::from_millis(cfg.initial_backoff_ms),
                Duration::from_secs(cfg.max_backoff_secs),
                cancel.clone(),
            ));
            let engine = SyncEngine::new(cfg, db, retrying)?;
            engine.run_daemon(cancel).await
        }
        Command::Status { json } => {
            let summary = run_status_with_hint(&config_path, cli.config.as_deref()).await?;
            if json {
                let encoded = serde_json::to_string_pretty(&summary)
                    .map_err(|e| SyncError::Other(format!("JSON serialization failed: {e}")))?;
                println!("{encoded}");
            } else {
                print_human_status(&config_path, &summary);
            }
            Ok(())
        }
        Command::Resync { full } => {
            let cfg = Config::load_with_cli_hint(&config_path, cli.config.as_deref())?;
            let effective_creds = cli_creds.or_else(|| cfg.credentials_path.clone());
            let db = StateStore::open(&cfg.db_path).await?;
            if full {
                db.delete_meta("start_page_token").await?;
                tracing::info!("cleared start_page_token for full resync");
            }
            let raw_backend =
                GoogleDriveBackend::connect(effective_creds.as_deref(), &cfg.token_cache_path)
                    .await?;
            let retrying = Arc::new(RetryingDriveBackend::new(
                raw_backend,
                cfg.max_retries,
                Duration::from_millis(cfg.initial_backoff_ms),
                Duration::from_secs(cfg.max_backoff_secs),
                cancel,
            ));
            let engine = SyncEngine::new(cfg, db.clone(), retrying)?;
            engine.reconcile_all().await?;
            let summary = db.summary().await?;
            print_human_status(&config_path, &summary);
            Ok(())
        }
    }
}

/// Initializes configuration, directories, and starter `.gdriveignore`.
pub async fn run_init(
    config_path: &Path,
    sync_dir: Option<PathBuf>,
    credentials: Option<PathBuf>,
    data_dir: Option<PathBuf>,
    force: bool,
) -> Result<Config, SyncError> {
    if config_path.exists() && !force {
        return Err(SyncError::Config(format!(
            "config already exists at {} (pass --force to overwrite)",
            config_path.display()
        )));
    }

    let mut cfg = Config::default();
    if let Some(dir) = sync_dir {
        cfg.sync_dir = expand_tilde(&dir);
    }
    if let Some(creds) = credentials {
        let expanded = expand_tilde(&creds);
        if !expanded.exists() {
            return Err(SyncError::Config(format!(
                "specified OAuth2 credentials file not found at {}",
                expanded.display()
            )));
        }
        cfg.credentials_path = Some(expanded);
    }
    if let Some(data) = data_dir {
        let expanded = expand_tilde(&data);
        cfg.token_cache_path = expanded.join("token_cache.json");
        cfg.db_path = expanded.join("state.db");
    }
    cfg.expand_paths();
    cfg.validate()?;

    let sync_dir_to_create = cfg.sync_dir.clone();
    let creds_parent = cfg
        .credentials_path
        .as_deref()
        .and_then(|p| p.parent())
        .filter(|p| !p.as_os_str().is_empty())
        .map(Path::to_path_buf);
    let token_parent = cfg
        .token_cache_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(Path::to_path_buf);
    let db_parent = cfg
        .db_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(Path::to_path_buf);

    tokio::task::spawn_blocking(move || -> Result<(), SyncError> {
        std::fs::create_dir_all(&sync_dir_to_create)?;
        if let Some(p) = creds_parent {
            ensure_private_dir(&p)?;
        }
        if let Some(p) = token_parent {
            ensure_private_dir(&p)?;
        }
        if let Some(p) = db_parent {
            ensure_private_dir(&p)?;
        }
        Ok(())
    })
    .await
    .map_err(|e| SyncError::Other(format!("directory setup task panicked: {e}")))??;

    let ignore_path = cfg.sync_dir.join(GDRIVEIGNORE_FILENAME);
    if !ignore_path.exists() {
        tokio::fs::write(&ignore_path, STARTER_GDRIVEIGNORE).await?;
    }

    cfg.save(config_path)?;
    Ok(cfg)
}

/// Loads config, opens the SQLite state store, and returns the current [`SyncSummary`].
pub async fn run_status(config_path: &Path) -> Result<SyncSummary, SyncError> {
    run_status_with_hint(config_path, None).await
}

async fn run_status_with_hint(
    config_path: &Path,
    custom_config_arg: Option<&Path>,
) -> Result<SyncSummary, SyncError> {
    let cfg = Config::load_with_cli_hint(config_path, custom_config_arg)?;
    let db = StateStore::open(&cfg.db_path).await?;
    db.summary().await
}

fn format_next_step(prog: &str, custom_config: Option<&Path>, next_subcommand: &str) -> String {
    let cfg_flag = match custom_config {
        Some(cfg_arg) => format!("--config {} ", cfg_arg.display()),
        None => String::new(),
    };
    format!("Next step:\n  Run: {prog} {cfg_flag}{next_subcommand}")
}

fn print_human_status(config_path: &Path, summary: &SyncSummary) {
    println!("gdrive-syncd status ({})", config_path.display());
    println!(
        "  root_folder_id:   {}",
        summary
            .root_folder_id
            .as_deref()
            .unwrap_or("<not resolved>")
    );
    println!(
        "  start_page_token: {}",
        summary.start_page_token.as_deref().unwrap_or("<none>")
    );
    println!(
        "  last_sync_at:     {}",
        summary.last_sync_at.as_deref().unwrap_or("<never>")
    );
    println!(
        "  tracked items:    {} files, {} dirs",
        summary.total_files, summary.total_dirs
    );
    println!(
        "  states:           synced={}, pending_up={}, pending_down={}, conflicts={}, errors={}",
        summary.synced,
        summary.pending_upload,
        summary.pending_download,
        summary.conflicts,
        summary.errors
    );
    if !summary.conflict_paths.is_empty() {
        println!("  conflicts:");
        for p in &summary.conflict_paths {
            println!("    - {p}");
        }
    }
    if !summary.error_paths.is_empty() {
        println!("  errors:");
        for p in &summary.error_paths {
            println!("    - {p}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn parses_all_cli_subcommands() {
        let cli = Cli::try_parse_from([
            "gdrive-syncd",
            "--config",
            "custom/config.toml",
            "--log-level",
            "debug",
            "--journald",
            "resync",
            "--full",
        ])
        .unwrap();

        assert_eq!(cli.config, Some(PathBuf::from("custom/config.toml")));
        assert_eq!(cli.log_level, "debug");
        assert!(cli.journald);
        assert!(matches!(cli.command, Command::Resync { full: true }));

        let status = Cli::try_parse_from(["gdrive-syncd", "status", "--json"]).unwrap();
        assert!(matches!(status.command, Command::Status { json: true }));
    }

    #[tokio::test]
    async fn init_and_status_work_end_to_end_in_tempdir() {
        let tmp = TempDir::new().unwrap();
        let cfg_path = tmp.path().join("config/config.toml");
        let sync_dir = tmp.path().join("drive");
        let data_dir = tmp.path().join("data");

        // Default init succeeds without any credentials.json file on disk.
        let cfg = run_init(
            &cfg_path,
            Some(sync_dir.clone()),
            None,
            Some(data_dir.clone()),
            false,
        )
        .await
        .unwrap();

        assert!(cfg_path.exists());
        assert!(sync_dir.is_dir());
        assert!(sync_dir.join(GDRIVEIGNORE_FILENAME).is_file());
        assert_eq!(cfg.sync_dir, sync_dir);
        assert_eq!(cfg.credentials_path, None);
        assert_eq!(cfg.db_path, data_dir.join("state.db"));
        assert_eq!(cfg.token_cache_path, data_dir.join("token_cache.json"));

        // Second init without --force must refuse to overwrite.
        assert!(
            run_init(
                &cfg_path,
                Some(sync_dir.clone()),
                None,
                Some(data_dir.clone()),
                false,
            )
            .await
            .is_err()
        );

        // Explicit --credentials pointing to a missing file must fail cleanly.
        let missing_creds = tmp.path().join("missing_creds.json");
        assert!(
            run_init(
                &cfg_path,
                Some(sync_dir),
                Some(missing_creds),
                Some(data_dir),
                true,
            )
            .await
            .is_err()
        );

        let summary = run_status(&cfg_path).await.unwrap();
        assert_eq!(summary.total_files, 0);
        assert_eq!(summary.total_dirs, 0);
    }

    #[test]
    fn format_next_step_emits_single_step_with_optional_config() {
        let auth_default = format_next_step("gdrive-syncd", None, "auth");
        assert_eq!(auth_default, "Next step:\n  Run: gdrive-syncd auth");
        assert!(!auth_default.contains("daemon"));

        let daemon_custom =
            format_next_step("gdrive-syncd", Some(Path::new("custom.toml")), "daemon");
        assert_eq!(
            daemon_custom,
            "Next step:\n  Run: gdrive-syncd --config custom.toml daemon"
        );
    }
}
