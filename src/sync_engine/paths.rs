//! Path normalization, remote filename sanitization, and deterministic duplicate disambiguation.

use std::collections::{HashMap, HashSet};
use std::path::{Component, Path};

use crate::config::WorkspaceDocsMode;
use crate::db::models::FileRecord;
use crate::drive_client::RemoteFile;
use crate::error::SyncError;
use crate::sync_engine::workspace::{WorkspaceClassification, classify_remote_mime};

/// A remote item resolved into a unique, sanitized local relative path beneath `sync_dir`.
#[derive(Debug, Clone)]
pub struct ResolvedRemoteItem {
    /// Original remote metadata.
    pub file: RemoteFile,
    /// Relative local path (forward-slash separated).
    pub rel_path: String,
    /// Immediate parent Drive folder ID.
    pub parent_id: String,
    /// Path depth (`0` for items directly in root).
    pub depth: usize,
    /// `true` if this item is a folder.
    pub is_dir: bool,
    /// Target export MIME type if this is an exported Google Workspace document.
    pub export_mime: Option<&'static str>,
}

/// Normalizes a relative filesystem path to UTF-8 forward-slash notation.
pub fn normalize_rel_path(path: &Path) -> Result<String, SyncError> {
    let mut parts = Vec::new();
    for comp in path.components() {
        match comp {
            Component::Normal(seg) => {
                let s = seg.to_str().ok_or_else(|| {
                    SyncError::Other(format!("non-UTF-8 path segment in {}", path.display()))
                })?;
                parts.push(s);
            }
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(SyncError::Other(format!(
                    "unsafe or non-relative path: {}",
                    path.display()
                )));
            }
        }
    }
    Ok(parts.join("/"))
}

/// Converts an absolute path inside `sync_dir` to a normalized non-empty relative path string.
pub fn rel_path_from_abs(sync_dir: &Path, abs: &Path) -> Option<String> {
    let stripped = abs.strip_prefix(sync_dir).ok()?;
    let rel = normalize_rel_path(stripped).ok()?;
    if rel.is_empty() { None } else { Some(rel) }
}

/// Returns the parent relative path (`None` if `rel_path` is at the sync root).
pub fn parent_rel_path(rel_path: &str) -> Option<&str> {
    rel_path.rsplit_once('/').map(|(parent, _)| parent)
}

/// Returns the final path segment (filename or folder name).
pub fn file_name_of_rel(rel_path: &str) -> &str {
    rel_path
        .rsplit_once('/')
        .map(|(_, name)| name)
        .unwrap_or(rel_path)
}

/// Replaces characters invalid on Linux filesystems (`/` and `\0`) and special `.`/`..` names.
pub fn sanitize_remote_name(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| match c {
            '/' | '\0' => '_',
            other => other,
        })
        .collect();
    if cleaned.is_empty() || cleaned == "." || cleaned == ".." {
        "_unnamed".to_string()
    } else {
        cleaned
    }
}

/// Deterministically disambiguates a duplicate remote filename in the same folder using `file_id`.
pub fn disambiguate_filename(name: &str, file_id: &str, is_dir: bool) -> String {
    let short_id: String = file_id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .take(8)
        .collect();
    let suffix = if short_id.is_empty() {
        "dup".to_string()
    } else {
        short_id
    };

    if is_dir {
        return format!("{name} (id-{suffix})");
    }

    if let Some((stem, ext)) = name.rsplit_once('.')
        && !stem.is_empty()
        && !ext.is_empty()
    {
        return format!("{stem} (id-{suffix}).{ext}");
    }
    format!("{name} (id-{suffix})")
}

/// Builds the full candidate filename for a remote item (appending export extension if needed).
pub fn candidate_local_name(file: &RemoteFile, export_ext: Option<&str>) -> String {
    let base = sanitize_remote_name(&file.name);
    match export_ext {
        Some(ext) if !base.to_lowercase().ends_with(ext) => format!("{base}{ext}"),
        _ => base,
    }
}

type ParentChildEntry<'a> = (&'a RemoteFile, Option<&'static str>, bool);

/// Resolves a flat slice of Drive files into unique local relative paths rooted at `root_id`.
///
/// Duplicate names in the same folder are disambiguated deterministically instead of overwriting,
/// while preserving existing DB-tracked names when possible.
pub fn resolve_remote_tree(
    files: &[RemoteFile],
    root_id: &str,
    existing_db: &HashMap<String, FileRecord>,
    workspace_mode: WorkspaceDocsMode,
) -> Vec<ResolvedRemoteItem> {
    let mut children_by_parent: HashMap<&str, Vec<ParentChildEntry<'_>>> = HashMap::new();

    for file in files {
        if file.trashed || file.id == root_id {
            continue;
        }
        let class = classify_remote_mime(&file.mime_type, workspace_mode);
        let (is_dir, export_mime, export_ext) = match class {
            WorkspaceClassification::Folder => (true, None, None),
            WorkspaceClassification::RegularFile => (false, None, None),
            WorkspaceClassification::Exportable { export_mime, ext } => {
                (false, Some(export_mime), Some(ext))
            }
            WorkspaceClassification::SkippedWorkspace => continue,
        };

        // Pick first parent (or root_id if orphan/shared item? Skip items with no parent matching tree).
        let Some(parent_id) = file.parents.first().map(String::as_str) else {
            continue;
        };

        let _ = export_ext;
        children_by_parent
            .entry(parent_id)
            .or_default()
            .push((file, export_mime, is_dir));
    }

    let mut resolved = Vec::new();
    let mut queue: Vec<(String, String, usize)> = vec![(root_id.to_string(), String::new(), 0)];
    let mut visited_dirs: HashSet<String> = HashSet::new();
    visited_dirs.insert(root_id.to_string());

    while let Some((parent_id, parent_rel, depth)) = queue.pop() {
        let Some(mut children) = children_by_parent.remove(parent_id.as_str()) else {
            continue;
        };

        // Sort deterministically: DB-tracked items keep canonical name priority, then sort by file ID.
        children.sort_by(|(a, _, _), (b, _, _)| {
            let a_tracked = existing_db
                .get(&a.id)
                .is_some_and(|rec| rec.parent_id.as_deref() == Some(parent_id.as_str()));
            let b_tracked = existing_db
                .get(&b.id)
                .is_some_and(|rec| rec.parent_id.as_deref() == Some(parent_id.as_str()));
            b_tracked.cmp(&a_tracked).then_with(|| a.id.cmp(&b.id))
        });

        let mut used_names: HashSet<String> = HashSet::new();
        for (file, export_mime, is_dir) in children {
            let export_ext = export_mime.and_then(|_| {
                match classify_remote_mime(&file.mime_type, workspace_mode) {
                    WorkspaceClassification::Exportable { ext, .. } => Some(ext),
                    _ => None,
                }
            });

            let mut local_name = if let Some(rec) = existing_db.get(&file.id)
                && rec.parent_id.as_deref() == Some(parent_id.as_str())
                && !used_names.contains(file_name_of_rel(&rec.local_rel_path))
            {
                let base_expected = candidate_local_name(file, export_ext);
                let existing_name = file_name_of_rel(&rec.local_rel_path);
                if existing_name == base_expected
                    || existing_name.starts_with(&format!(
                        "{} (id-",
                        base_expected
                            .rsplit_once('.')
                            .map(|(s, _)| s)
                            .unwrap_or(&base_expected)
                    ))
                {
                    existing_name.to_string()
                } else {
                    base_expected
                }
            } else {
                candidate_local_name(file, export_ext)
            };

            if used_names.contains(&local_name) {
                local_name = disambiguate_filename(&local_name, &file.id, is_dir);
                let mut counter = 1usize;
                while used_names.contains(&local_name) {
                    local_name = format!("{local_name}-{counter}");
                    counter += 1;
                }
            }
            used_names.insert(local_name.clone());

            let rel_path = if parent_rel.is_empty() {
                local_name
            } else {
                format!("{parent_rel}/{local_name}")
            };

            if is_dir && visited_dirs.insert(file.id.clone()) {
                queue.push((file.id.clone(), rel_path.clone(), depth + 1));
            }

            resolved.push(ResolvedRemoteItem {
                file: file.clone(),
                rel_path,
                parent_id: parent_id.clone(),
                depth,
                is_dir,
                export_mime,
            });
        }
    }

    // Order: directories first (shallowest first), then files (shallowest first), then rel_path.
    resolved.sort_by(|a, b| {
        b.is_dir
            .cmp(&a.is_dir)
            .then_with(|| a.depth.cmp(&b.depth))
            .then_with(|| a.rel_path.cmp(&b.rel_path))
    });
    resolved
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::drive_client::FOLDER_MIME_TYPE;

    fn file(id: &str, name: &str, parent: &str, is_dir: bool) -> RemoteFile {
        RemoteFile {
            id: id.to_string(),
            name: name.to_string(),
            parents: vec![parent.to_string()],
            mime_type: if is_dir {
                FOLDER_MIME_TYPE.to_string()
            } else {
                "text/plain".to_string()
            },
            md5_checksum: None,
            size: None,
            modified_time: None,
            trashed: false,
        }
    }

    #[test]
    fn disambiguates_duplicate_names_deterministically() {
        let files = vec![
            file("id_bbb", "notes.txt", "root", false),
            file("id_aaa", "notes.txt", "root", false),
        ];
        let resolved =
            resolve_remote_tree(&files, "root", &HashMap::new(), WorkspaceDocsMode::Skip);
        assert_eq!(resolved.len(), 2);
        let a = resolved.iter().find(|r| r.file.id == "id_aaa").unwrap();
        let b = resolved.iter().find(|r| r.file.id == "id_bbb").unwrap();
        assert_eq!(a.rel_path, "notes.txt");
        assert_eq!(b.rel_path, "notes (id-id_bbb).txt");
    }

    #[test]
    fn sanitizes_dangerous_remote_names() {
        assert_eq!(sanitize_remote_name("a/b\0c"), "a_b_c");
        assert_eq!(sanitize_remote_name(".."), "_unnamed");
        assert_eq!(sanitize_remote_name("."), "_unnamed");
        assert_eq!(sanitize_remote_name(""), "_unnamed");
    }
}
