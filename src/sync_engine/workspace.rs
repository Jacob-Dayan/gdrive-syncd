//! Google Workspace native MIME type classification and export mapping.

use crate::config::WorkspaceDocsMode;
use crate::drive_client::{FOLDER_MIME_TYPE, GOOGLE_APPS_MIME_PREFIX};

/// Classification of a remote Drive item's MIME type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkspaceClassification {
    /// Drive folder (`application/vnd.google-apps.folder`).
    Folder,
    /// Regular binary or text file stored on Drive.
    RegularFile,
    /// Google Workspace native document that should be exported read-only.
    Exportable {
        /// Target MIME type passed to `files.export`.
        export_mime: &'static str,
        /// File extension (including leading dot) appended locally.
        ext: &'static str,
    },
    /// Google Workspace native item that should be skipped (either `Skip` mode or unsupported type).
    SkippedWorkspace,
}

/// Returns `true` if `mime_type` is the Google Drive folder MIME type.
pub fn is_folder(mime_type: &str) -> bool {
    mime_type == FOLDER_MIME_TYPE
}

/// Returns `true` if `mime_type` is a non-folder Google Workspace native document.
pub fn is_workspace_native(mime_type: &str) -> bool {
    mime_type.starts_with(GOOGLE_APPS_MIME_PREFIX) && !is_folder(mime_type)
}

/// Maps supported Google Workspace native MIME types to `(export_mime, file_extension)`.
pub fn export_spec(mime_type: &str) -> Option<(&'static str, &'static str)> {
    match mime_type {
        "application/vnd.google-apps.document" => Some((
            "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
            ".docx",
        )),
        "application/vnd.google-apps.spreadsheet" => Some((
            "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
            ".xlsx",
        )),
        "application/vnd.google-apps.presentation" => Some((
            "application/vnd.openxmlformats-officedocument.presentationml.presentation",
            ".pptx",
        )),
        "application/vnd.google-apps.drawing" => Some(("image/png", ".png")),
        _ => None,
    }
}

/// Classifies a remote MIME type according to the configured [`WorkspaceDocsMode`].
pub fn classify_remote_mime(mime_type: &str, mode: WorkspaceDocsMode) -> WorkspaceClassification {
    if is_folder(mime_type) {
        return WorkspaceClassification::Folder;
    }
    if is_workspace_native(mime_type) {
        return match mode {
            WorkspaceDocsMode::Skip => WorkspaceClassification::SkippedWorkspace,
            WorkspaceDocsMode::Export => match export_spec(mime_type) {
                Some((export_mime, ext)) => {
                    WorkspaceClassification::Exportable { export_mime, ext }
                }
                None => WorkspaceClassification::SkippedWorkspace,
            },
        };
    }
    WorkspaceClassification::RegularFile
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_workspace_docs_in_skip_and_export_modes() {
        assert_eq!(
            classify_remote_mime(FOLDER_MIME_TYPE, WorkspaceDocsMode::Skip),
            WorkspaceClassification::Folder
        );
        assert_eq!(
            classify_remote_mime(
                "application/vnd.google-apps.document",
                WorkspaceDocsMode::Skip
            ),
            WorkspaceClassification::SkippedWorkspace
        );
        assert_eq!(
            classify_remote_mime(
                "application/vnd.google-apps.document",
                WorkspaceDocsMode::Export
            ),
            WorkspaceClassification::Exportable {
                export_mime: "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
                ext: ".docx",
            }
        );
        assert_eq!(
            classify_remote_mime(
                "application/vnd.google-apps.form",
                WorkspaceDocsMode::Export
            ),
            WorkspaceClassification::SkippedWorkspace
        );
        assert_eq!(
            classify_remote_mime(
                "application/vnd.google-apps.shortcut",
                WorkspaceDocsMode::Export
            ),
            WorkspaceClassification::SkippedWorkspace
        );
        assert_eq!(
            classify_remote_mime("text/plain", WorkspaceDocsMode::Skip),
            WorkspaceClassification::RegularFile
        );
    }
}
