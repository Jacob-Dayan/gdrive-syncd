//! `.gdriveignore` glob matching and built-in exclusion rules.

use std::path::{Path, PathBuf};

use ignore::gitignore::{Gitignore, GitignoreBuilder};

use crate::error::SyncError;

/// Prefix used by `gdrive-syncd` for atomic download staging files.
pub const INTERNAL_TEMP_PREFIX: &str = ".gdrive-syncd-tmp-";

/// Name of the user ignore file inside the sync directory.
pub const GDRIVEIGNORE_FILENAME: &str = ".gdriveignore";

/// Built-in filename globs/patterns that are always excluded from sync.
const BUILTIN_PATTERNS: &[&str] = &[
    ".gdriveignore",
    ".gdrive-syncd-tmp-*",
    "*.swp",
    "*.swo",
    "*.swn",
    "*~",
    ".#*",
    "#*#",
    "4913",
    ".DS_Store",
    "Thumbs.db",
];

/// Evaluates whether a relative path under `sync_dir` should be excluded from synchronization.
#[derive(Debug, Clone)]
pub struct IgnoreMatcher {
    sync_dir: PathBuf,
    builtins: Gitignore,
    user_rules: Gitignore,
}

impl IgnoreMatcher {
    /// Loads built-in exclusions, `<sync_dir>/.gdriveignore` (if present), and `extra_patterns`.
    pub fn load(sync_dir: &Path, extra_patterns: &[String]) -> Result<Self, SyncError> {
        let mut builtin_builder = GitignoreBuilder::new(sync_dir);
        for pat in BUILTIN_PATTERNS {
            builtin_builder.add_line(None, pat).map_err(|e| {
                SyncError::Config(format!("invalid built-in ignore pattern '{pat}': {e}"))
            })?;
        }
        let builtins = builtin_builder
            .build()
            .map_err(|e| SyncError::Config(format!("failed to compile built-in ignores: {e}")))?;

        let mut user_builder = GitignoreBuilder::new(sync_dir);
        let ignore_file = sync_dir.join(GDRIVEIGNORE_FILENAME);
        if ignore_file.exists()
            && let Some(err) = user_builder.add(&ignore_file)
        {
            tracing::warn!(
                path = %ignore_file.display(),
                error = %err,
                "warning while parsing .gdriveignore"
            );
        }
        for pat in extra_patterns {
            let trimmed = pat.trim();
            if !trimmed.is_empty() && !trimmed.starts_with('#') {
                user_builder.add_line(None, trimmed).map_err(|e| {
                    SyncError::Config(format!("invalid ignore pattern '{trimmed}': {e}"))
                })?;
            }
        }
        let user_rules = user_builder
            .build()
            .map_err(|e| SyncError::Config(format!("failed to compile .gdriveignore: {e}")))?;

        Ok(Self {
            sync_dir: sync_dir.to_path_buf(),
            builtins,
            user_rules,
        })
    }

    /// Returns `true` if `name` is an internal staging file or built-in editor temp/swap name.
    pub fn is_internal_temp_name(name: &str) -> bool {
        if name.starts_with(INTERNAL_TEMP_PREFIX) {
            return true;
        }
        name == GDRIVEIGNORE_FILENAME
            || name == "4913"
            || name == ".DS_Store"
            || name == "Thumbs.db"
            || name.ends_with(".swp")
            || name.ends_with(".swo")
            || name.ends_with(".swn")
            || name.ends_with('~')
            || name.starts_with(".#")
            || (name.starts_with('#') && name.ends_with('#') && name.len() >= 2)
    }

    /// Returns `true` if `rel_path` (relative to `sync_dir`) is excluded by built-ins or `.gdriveignore`.
    ///
    /// Checks all ancestor directory segments as well so files inside an ignored folder
    /// (e.g. `build/output.o` when `build/` is ignored) are reliably excluded.
    pub fn is_ignored(&self, rel_path: &Path, is_dir: bool) -> bool {
        if rel_path.as_os_str().is_empty() {
            return false;
        }

        // Fast check on each path component for built-in temp/editor names.
        for comp in rel_path.components() {
            if let std::path::Component::Normal(os_name) = comp {
                let name = os_name.to_string_lossy();
                if Self::is_internal_temp_name(&name) {
                    return true;
                }
            }
        }

        let abs_path = self.sync_dir.join(rel_path);
        if self
            .builtins
            .matched_path_or_any_parents(&abs_path, is_dir)
            .is_ignore()
        {
            return true;
        }

        // Evaluate user `.gdriveignore` rules using `matched_path_or_any_parents`.
        self.user_rules
            .matched_path_or_any_parents(&abs_path, is_dir)
            .is_ignore()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn builtin_exclusions_ignore_temp_and_swap_files() {
        let dir = TempDir::new().unwrap();
        let matcher = IgnoreMatcher::load(dir.path(), &[]).unwrap();

        assert!(matcher.is_ignored(Path::new(".gdrive-syncd-tmp-1234"), false));
        assert!(matcher.is_ignored(Path::new(".gdriveignore"), false));
        assert!(matcher.is_ignored(Path::new("notes.txt.swp"), false));
        assert!(matcher.is_ignored(Path::new("sub/doc.swo"), false));
        assert!(matcher.is_ignored(Path::new("backup~"), false));
        assert!(matcher.is_ignored(Path::new(".#draft.md"), false));
        assert!(matcher.is_ignored(Path::new("#autosave#"), false));
        assert!(matcher.is_ignored(Path::new("4913"), false));
        assert!(matcher.is_ignored(Path::new(".DS_Store"), false));
        assert!(!matcher.is_ignored(Path::new("docs/readme.md"), false));
    }

    #[test]
    fn gdriveignore_globs_and_negations_work() {
        let dir = TempDir::new().unwrap();
        std::fs::write(
            dir.path().join(".gdriveignore"),
            "*.log\n!important.log\nbuild/\nsecret/**\n",
        )
        .unwrap();

        let matcher = IgnoreMatcher::load(dir.path(), &["*.bak".to_string()]).unwrap();

        assert!(matcher.is_ignored(Path::new("debug.log"), false));
        assert!(matcher.is_ignored(Path::new("sub/app.log"), false));
        assert!(!matcher.is_ignored(Path::new("important.log"), false));
        assert!(matcher.is_ignored(Path::new("build"), true));
        assert!(matcher.is_ignored(Path::new("build/out.bin"), false));
        assert!(matcher.is_ignored(Path::new("secret/keys.txt"), false));
        assert!(matcher.is_ignored(Path::new("old.bak"), false));
        assert!(!matcher.is_ignored(Path::new("src/main.rs"), false));
    }
}
