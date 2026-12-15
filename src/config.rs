//! Configuration schema, XDG defaults, TOML persistence, and validation.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::SyncError;

/// How Google Workspace native documents (`application/vnd.google-apps.*`) are handled.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum WorkspaceDocsMode {
    /// Skip Google Workspace native documents (default).
    #[default]
    Skip,
    /// Export supported Google Workspace native documents (Docs, Sheets, Slides, Drawings) read-only.
    Export,
}

/// Persistent configuration for `gdrive-syncd`, typically stored at `~/.config/gdrive-syncd/config.toml`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// Local directory synchronized with Google Drive.
    pub sync_dir: PathBuf,

    /// Remote Drive folder ID to sync (`"root"` for My Drive root).
    pub remote_root_id: String,

    /// Optional path to a custom OAuth2 `credentials.json` override.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credentials_path: Option<PathBuf>,

    /// Path to persisted OAuth2 token cache JSON.
    pub token_cache_path: PathBuf,

    /// Path to SQLite state database.
    pub db_path: PathBuf,

    /// Filesystem watcher debounce window in milliseconds.
    pub debounce_ms: u64,

    /// Cooldown duration in milliseconds during which local paths written by Cloud -> Local sync are suppressed.
    pub in_flight_cooldown_ms: u64,

    /// Interval in seconds between remote `changes.list` polls.
    pub poll_interval_secs: u64,

    /// Whether local deletions move remote files to Drive Trash (`true`) or delete permanently (`false`).
    pub trash_on_delete: bool,

    /// File size threshold (bytes) above which resumable upload protocol is used.
    pub resumable_upload_threshold_bytes: u64,

    /// Handling mode for Google Workspace native documents (`skip` or `export`).
    pub workspace_docs_mode: WorkspaceDocsMode,

    /// Maximum number of retries for transient Drive errors (`429`, `5xx`, network).
    pub max_retries: u32,

    /// Initial exponential backoff delay in milliseconds.
    pub initial_backoff_ms: u64,

    /// Maximum exponential backoff delay in seconds.
    pub max_backoff_secs: u64,

    /// Additional gitignore-style patterns applied alongside `.gdriveignore`.
    pub extra_ignore_patterns: Vec<String>,
}

impl Default for Config {
    fn default() -> Self {
        let home_dir = dirs::home_dir().unwrap_or_else(|| PathBuf::from("."));
        let data_dir = dirs::data_local_dir()
            .unwrap_or_else(|| home_dir.join(".local/share"))
            .join("gdrive-syncd");

        Self {
            sync_dir: home_dir.join("GoogleDrive"),
            remote_root_id: "root".to_string(),
            credentials_path: None,
            token_cache_path: data_dir.join("token_cache.json"),
            db_path: data_dir.join("state.db"),
            debounce_ms: 500,
            in_flight_cooldown_ms: 2000,
            poll_interval_secs: 15,
            trash_on_delete: true,
            resumable_upload_threshold_bytes: 5 * 1024 * 1024,
            workspace_docs_mode: WorkspaceDocsMode::Skip,
            max_retries: 5,
            initial_backoff_ms: 500,
            max_backoff_secs: 60,
            extra_ignore_patterns: Vec::new(),
        }
    }
}

impl Config {
    /// Returns the default configuration directory (`~/.config/gdrive-syncd`).
    pub fn default_config_dir() -> PathBuf {
        dirs::config_dir()
            .unwrap_or_else(|| {
                dirs::home_dir()
                    .unwrap_or_else(|| PathBuf::from("."))
                    .join(".config")
            })
            .join("gdrive-syncd")
    }

    /// Returns the default configuration file path (`~/.config/gdrive-syncd/config.toml`).
    pub fn default_config_path() -> PathBuf {
        Self::default_config_dir().join("config.toml")
    }

    /// Returns the default optional override path (`~/.config/gdrive-syncd/credentials.json`).
    pub fn default_credentials_path() -> PathBuf {
        Self::default_config_dir().join("credentials.json")
    }

    /// Loads and validates a TOML configuration file from `path`.
    pub fn load(path: &Path) -> Result<Self, SyncError> {
        Self::load_with_cli_hint(path, None)
    }

    /// Loads and validates a TOML configuration file from `path`, tailoring the missing-config
    /// initialization prompt with `<argv[0]>` and `--config` when provided.
    pub fn load_with_cli_hint(
        path: &Path,
        custom_config_arg: Option<&Path>,
    ) -> Result<Self, SyncError> {
        let raw = std::fs::read_to_string(path).map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                let prog = invoked_program_name();
                let init_cmd = match custom_config_arg {
                    Some(cfg_arg) => format!("{prog} --config {} init", cfg_arg.display()),
                    None => format!("{prog} init"),
                };
                SyncError::Config(format!(
                    "not initialized: config file not found at {}. Run `{init_cmd}` first.",
                    path.display()
                ))
            } else {
                SyncError::Config(format!(
                    "failed to read config file {}: {e}",
                    path.display()
                ))
            }
        })?;
        let mut cfg: Self = toml::from_str(&raw).map_err(|e| {
            SyncError::Config(format!(
                "failed to parse TOML config {}: {e}",
                path.display()
            ))
        })?;
        cfg.expand_paths();
        cfg.validate()?;
        Ok(cfg)
    }

    /// Saves the configuration as pretty TOML to `path`, creating parent directories as needed.
    pub fn save(&self, path: &Path) -> Result<(), SyncError> {
        self.validate()?;
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            ensure_private_dir(parent).map_err(|e| {
                SyncError::Config(format!(
                    "failed to create config directory {}: {e}",
                    parent.display()
                ))
            })?;
        }
        let encoded = toml::to_string_pretty(self)
            .map_err(|e| SyncError::Config(format!("failed to serialize config: {e}")))?;
        std::fs::write(path, encoded).map_err(|e| {
            SyncError::Config(format!(
                "failed to write config file {}: {e}",
                path.display()
            ))
        })?;
        Ok(())
    }

    /// Expands leading `~/` on configured filesystem paths.
    pub fn expand_paths(&mut self) {
        self.sync_dir = expand_tilde(&self.sync_dir);
        self.credentials_path = self.credentials_path.as_deref().map(expand_tilde);
        self.token_cache_path = expand_tilde(&self.token_cache_path);
        self.db_path = expand_tilde(&self.db_path);
    }

    /// Validates configuration invariants.
    pub fn validate(&self) -> Result<(), SyncError> {
        if self.sync_dir.as_os_str().is_empty() {
            return Err(SyncError::Config("sync_dir must not be empty".to_string()));
        }
        if self.remote_root_id.trim().is_empty() {
            return Err(SyncError::Config(
                "remote_root_id must not be empty".to_string(),
            ));
        }
        if self.debounce_ms == 0 {
            return Err(SyncError::Config(
                "debounce_ms must be greater than 0".to_string(),
            ));
        }
        if self.in_flight_cooldown_ms <= self.debounce_ms {
            return Err(SyncError::Config(format!(
                "in_flight_cooldown_ms ({}) must exceed debounce_ms ({}) to prevent echo loops",
                self.in_flight_cooldown_ms, self.debounce_ms
            )));
        }
        if self.poll_interval_secs < 1 {
            return Err(SyncError::Config(
                "poll_interval_secs must be at least 1".to_string(),
            ));
        }
        if self.initial_backoff_ms == 0 || self.max_backoff_secs == 0 {
            return Err(SyncError::Config(
                "backoff durations must be greater than 0".to_string(),
            ));
        }
        Ok(())
    }
}

/// Creates `dir` if missing and enforces `0o700` permissions on newly created or app-owned
/// (`gdrive-syncd`) directories without altering shared system/XDG parent folders.
pub fn ensure_private_dir(dir: &Path) -> Result<(), SyncError> {
    if dir.as_os_str().is_empty() {
        return Ok(());
    }
    let existed = dir.exists();
    std::fs::create_dir_all(dir)?;

    #[cfg(unix)]
    if !existed || dir.file_name().and_then(|n| n.to_str()) == Some("gdrive-syncd") {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }

    Ok(())
}

/// Returns `argv[0]` if non-empty, falling back to `"gdrive-syncd"`.
pub fn invoked_program_name() -> String {
    std::env::args()
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "gdrive-syncd".to_string())
}

/// Expands a leading `~` or `~/` path segment to the current user's home directory.
pub fn expand_tilde(path: &Path) -> PathBuf {
    let s = path.to_string_lossy();
    if s == "~" {
        return dirs::home_dir().unwrap_or_else(|| path.to_path_buf());
    }
    if let Some(rest) = s.strip_prefix("~/")
        && let Some(home) = dirs::home_dir()
    {
        return home.join(rest);
    }
    path.to_path_buf()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn default_config_is_valid() {
        let cfg = Config::default();
        assert!(cfg.validate().is_ok());
        assert_eq!(cfg.debounce_ms, 500);
        assert_eq!(cfg.in_flight_cooldown_ms, 2000);
        assert_eq!(cfg.poll_interval_secs, 15);
        assert!(cfg.trash_on_delete);
        assert_eq!(cfg.workspace_docs_mode, WorkspaceDocsMode::Skip);
    }

    #[test]
    fn save_and_load_roundtrip() {
        let dir = TempDir::new().unwrap();
        let cfg_path = dir.path().join("nested/config.toml");
        let cfg = Config {
            sync_dir: dir.path().join("drive"),
            credentials_path: Some(dir.path().join("creds.json")),
            token_cache_path: dir.path().join("tokens.json"),
            db_path: dir.path().join("state.db"),
            workspace_docs_mode: WorkspaceDocsMode::Export,
            extra_ignore_patterns: vec!["*.tmp".to_string()],
            ..Config::default()
        };

        cfg.save(&cfg_path).unwrap();
        let loaded = Config::load(&cfg_path).unwrap();
        assert_eq!(loaded.sync_dir, cfg.sync_dir);
        assert_eq!(loaded.workspace_docs_mode, WorkspaceDocsMode::Export);
        assert_eq!(loaded.extra_ignore_patterns, vec!["*.tmp".to_string()]);
    }

    #[test]
    fn rejects_cooldown_not_exceeding_debounce() {
        let cfg_equal = Config {
            debounce_ms: 1000,
            in_flight_cooldown_ms: 1000,
            ..Config::default()
        };
        assert!(cfg_equal.validate().is_err());

        let cfg_smaller = Config {
            debounce_ms: 1000,
            in_flight_cooldown_ms: 500,
            ..Config::default()
        };
        assert!(cfg_smaller.validate().is_err());
    }

    #[test]
    fn rejects_zero_poll_interval() {
        let cfg = Config {
            poll_interval_secs: 0,
            ..Config::default()
        };
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn expand_tilde_handles_home_subpath_and_passthrough() {
        let home = dirs::home_dir().unwrap();
        assert_eq!(expand_tilde(Path::new("~")), home);
        assert_eq!(
            expand_tilde(Path::new("~/GoogleDrive/docs")),
            home.join("GoogleDrive/docs")
        );
        assert_eq!(
            expand_tilde(Path::new("relative/path.toml")),
            PathBuf::from("relative/path.toml")
        );
    }

    #[cfg(unix)]
    #[test]
    fn ensure_private_dir_enforces_0700_and_save_allows_bare_filename() {
        use std::os::unix::fs::PermissionsExt;

        let dir = TempDir::new().unwrap();
        let private = dir.path().join("gdrive-syncd");
        ensure_private_dir(&private).unwrap();
        let mode = std::fs::metadata(&private).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);

        // Saving to a path whose parent() is empty ("") must not fail create_dir_all("").
        let _ = std::fs::metadata(Path::new(""));
        let prev = std::env::current_dir().unwrap();
        std::env::set_current_dir(dir.path()).unwrap();
        let cfg = Config {
            sync_dir: dir.path().join("drive"),
            credentials_path: None,
            token_cache_path: dir.path().join("tokens.json"),
            db_path: dir.path().join("state.db"),
            ..Config::default()
        };
        let save_res = cfg.save(Path::new("bare-config.toml"));
        std::env::set_current_dir(prev).unwrap();
        save_res.unwrap();
        assert!(dir.path().join("bare-config.toml").is_file());
    }
}
