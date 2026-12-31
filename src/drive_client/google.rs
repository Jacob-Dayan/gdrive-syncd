//! Real `google-drive3` implementation of [`DriveBackend`].

use std::collections::{HashSet, VecDeque};
use std::io::Cursor;
use std::path::Path;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use google_drive3::DriveHub;
use google_drive3::api::{File as DriveApiFile, Scope};
use google_drive3::common::Response as DriveResponse;
use http_body_util::BodyExt;
use md5::{Digest, Md5};
use tokio::io::{AsyncWriteExt, BufWriter};

use crate::auth::{DriveHttpsConnector, build_authenticator, build_https_client};
use crate::drive_client::{
    ChangePage, DriveAbout, DriveBackend, DriveError, FOLDER_MIME_TYPE, RemoteChange, RemoteFile,
};
use crate::error::SyncError;
use google_drive3::yup_oauth2::authenticator::Authenticator;

const FILE_FIELDS: &str = "id,name,parents,mimeType,md5Checksum,size,modifiedTime,trashed";
const LIST_FIELDS: &str =
    "nextPageToken,files(id,name,parents,mimeType,md5Checksum,size,modifiedTime,trashed)";
const CHANGES_FIELDS: &str = "nextPageToken,newStartPageToken,changes(fileId,removed,file(id,name,parents,mimeType,md5Checksum,size,modifiedTime,trashed))";
const PARENT_BATCH_SIZE: usize = 25;
const DOWNLOAD_BUF_SIZE: usize = 256 * 1024;
const DOWNLOAD_PROGRESS_INTERVAL: Duration = Duration::from_secs(5);

/// Live Google Drive API v3 backend powered by `google-drive3`.
pub struct GoogleDriveBackend {
    hub: DriveHub<DriveHttpsConnector>,
}

impl GoogleDriveBackend {
    /// Constructs a [`GoogleDriveBackend`] reusing an existing [`Authenticator`].
    pub fn from_authenticator(auth: Authenticator<DriveHttpsConnector>) -> Result<Self, SyncError> {
        let client = build_https_client()?;
        let hub = DriveHub::new(client, auth);
        Ok(Self { hub })
    }

    /// Constructs a [`GoogleDriveBackend`] using OAuth2 credentials and cached tokens.
    pub async fn connect(
        credentials_path: Option<&Path>,
        token_cache_path: &Path,
    ) -> Result<Self, SyncError> {
        let auth = build_authenticator(credentials_path, token_cache_path).await?;
        Self::from_authenticator(auth)
    }
}

#[async_trait]
impl DriveBackend for GoogleDriveBackend {
    async fn about(&self) -> Result<DriveAbout, DriveError> {
        let (_, about) = self
            .hub
            .about()
            .get()
            .add_scope(Scope::Full)
            .param("fields", "user(displayName,emailAddress)")
            .doit()
            .await
            .map_err(map_google_error)?;

        let (display_name, email_address) = match about.user {
            Some(u) => (u.display_name, u.email_address),
            None => (None, None),
        };

        Ok(DriveAbout {
            display_name,
            email_address,
        })
    }

    async fn resolve_root_id(&self, root_ref: &str) -> Result<String, DriveError> {
        let (_, file) = self
            .hub
            .files()
            .get(root_ref)
            .add_scope(Scope::Full)
            .param("fields", "id")
            .supports_all_drives(true)
            .doit()
            .await
            .map_err(map_google_error)?;

        file.id
            .ok_or_else(|| DriveError::Other(format!("Drive returned no id for '{root_ref}'")))
    }

    async fn get_start_page_token(&self) -> Result<String, DriveError> {
        let (_, token) = self
            .hub
            .changes()
            .get_start_page_token()
            .add_scope(Scope::Full)
            .supports_all_drives(true)
            .doit()
            .await
            .map_err(map_google_error)?;

        token
            .start_page_token
            .ok_or_else(|| DriveError::Other("missing startPageToken in Drive response".into()))
    }

    async fn list_changes(&self, page_token: &str) -> Result<ChangePage, DriveError> {
        let (_, list) = self
            .hub
            .changes()
            .list(page_token)
            .add_scope(Scope::Full)
            .spaces("drive")
            .include_removed(true)
            .supports_all_drives(true)
            .include_items_from_all_drives(true)
            .page_size(500)
            .param("fields", CHANGES_FIELDS)
            .doit()
            .await
            .map_err(map_google_error)?;

        let changes = list
            .changes
            .unwrap_or_default()
            .into_iter()
            .filter_map(|c| {
                let file_id = c.file_id?;
                let removed = c.removed.unwrap_or(false);
                let file = c.file.and_then(api_file_to_remote);
                Some(RemoteChange {
                    file_id,
                    removed,
                    file,
                })
            })
            .collect();

        Ok(ChangePage {
            changes,
            next_page_token: list.next_page_token,
            new_start_page_token: list.new_start_page_token,
        })
    }

    async fn list_all_files(&self, root_id: &str) -> Result<Vec<RemoteFile>, DriveError> {
        let mut all = Vec::new();
        let mut seen_ids: HashSet<String> = HashSet::new();
        let mut visited_folders: HashSet<String> = HashSet::new();
        visited_folders.insert(root_id.to_string());

        let mut queue: VecDeque<String> = VecDeque::new();
        queue.push_back(root_id.to_string());

        let mut batch_idx: usize = 0;
        let mut page: usize = 0;

        while !queue.is_empty() {
            batch_idx += 1;
            let mut batch = Vec::with_capacity(PARENT_BATCH_SIZE.min(queue.len()));
            while batch.len() < PARENT_BATCH_SIZE {
                let Some(folder_id) = queue.pop_front() else {
                    break;
                };
                batch.push(folder_id);
            }

            let query = build_parents_query(&batch);
            let mut page_token: Option<String> = None;

            loop {
                page += 1;
                let mut call = self
                    .hub
                    .files()
                    .list()
                    .add_scope(Scope::Full)
                    .spaces("drive")
                    .q(&query)
                    .page_size(1000)
                    .supports_all_drives(true)
                    .include_items_from_all_drives(true)
                    .param("fields", LIST_FIELDS);

                if let Some(ref token) = page_token {
                    call = call.page_token(token);
                }

                let (_, file_list) = call.doit().await.map_err(map_google_error)?;
                if let Some(files) = file_list.files {
                    for f in files {
                        if let Some(rf) = api_file_to_remote(f) {
                            if rf.is_folder() && visited_folders.insert(rf.id.clone()) {
                                queue.push_back(rf.id.clone());
                            }
                            if seen_ids.insert(rf.id.clone()) {
                                all.push(rf);
                            }
                        }
                    }
                }
                tracing::info!(
                    batch = batch_idx,
                    page,
                    files_fetched = all.len(),
                    "fetched remote Drive inventory page"
                );

                match file_list.next_page_token {
                    Some(next) if !next.is_empty() => page_token = Some(next),
                    _ => break,
                }
            }
        }

        Ok(all)
    }

    async fn get_file(&self, file_id: &str) -> Result<RemoteFile, DriveError> {
        let (_, file) = self
            .hub
            .files()
            .get(file_id)
            .add_scope(Scope::Full)
            .supports_all_drives(true)
            .param("fields", FILE_FIELDS)
            .doit()
            .await
            .map_err(map_google_error)?;

        api_file_to_remote(file)
            .ok_or_else(|| DriveError::Other(format!("incomplete metadata for file {file_id}")))
    }

    async fn create_folder(&self, name: &str, parent_id: &str) -> Result<RemoteFile, DriveError> {
        let meta = DriveApiFile {
            name: Some(name.to_string()),
            parents: Some(vec![parent_id.to_string()]),
            mime_type: Some(FOLDER_MIME_TYPE.to_string()),
            ..Default::default()
        };

        let mime: mime::Mime = FOLDER_MIME_TYPE
            .parse()
            .map_err(|e| DriveError::Other(format!("invalid folder MIME type: {e}")))?;

        let (_, created) = self
            .hub
            .files()
            .create(meta)
            .add_scope(Scope::Full)
            .supports_all_drives(true)
            .param("fields", FILE_FIELDS)
            .upload(Cursor::new(Vec::<u8>::new()), mime)
            .await
            .map_err(map_google_error)?;

        api_file_to_remote(created)
            .ok_or_else(|| DriveError::Other("created folder missing metadata".into()))
    }

    async fn upload_new_file(
        &self,
        name: &str,
        parent_id: &str,
        local_path: &Path,
        mime_type: &str,
        modified_time: Option<i64>,
        resumable: bool,
    ) -> Result<RemoteFile, DriveError> {
        let meta = DriveApiFile {
            name: Some(name.to_string()),
            parents: Some(vec![parent_id.to_string()]),
            modified_time: modified_time.and_then(|s| DateTime::from_timestamp(s, 0)),
            ..Default::default()
        };

        let parsed_mime: mime::Mime = mime_type.parse().unwrap_or(mime::APPLICATION_OCTET_STREAM);

        let path = local_path.to_path_buf();
        let file = tokio::task::spawn_blocking(move || std::fs::File::open(&path))
            .await
            .map_err(|e| DriveError::Io(format!("file open task panicked: {e}")))?
            .map_err(|e| DriveError::Io(format!("failed to open {}: {e}", local_path.display())))?;

        let call = self
            .hub
            .files()
            .create(meta)
            .add_scope(Scope::Full)
            .supports_all_drives(true)
            .param("fields", FILE_FIELDS);

        let (_, uploaded) = if resumable {
            call.upload_resumable(file, parsed_mime).await
        } else {
            call.upload(file, parsed_mime).await
        }
        .map_err(map_google_error)?;

        api_file_to_remote(uploaded)
            .ok_or_else(|| DriveError::Other("uploaded file missing metadata".into()))
    }

    async fn update_file_content(
        &self,
        file_id: &str,
        local_path: &Path,
        mime_type: &str,
        modified_time: Option<i64>,
        resumable: bool,
    ) -> Result<RemoteFile, DriveError> {
        let meta = DriveApiFile {
            modified_time: modified_time.and_then(|s| DateTime::from_timestamp(s, 0)),
            ..Default::default()
        };

        let parsed_mime: mime::Mime = mime_type.parse().unwrap_or(mime::APPLICATION_OCTET_STREAM);

        let path = local_path.to_path_buf();
        let file = tokio::task::spawn_blocking(move || std::fs::File::open(&path))
            .await
            .map_err(|e| DriveError::Io(format!("file open task panicked: {e}")))?
            .map_err(|e| DriveError::Io(format!("failed to open {}: {e}", local_path.display())))?;

        let call = self
            .hub
            .files()
            .update(meta, file_id)
            .add_scope(Scope::Full)
            .supports_all_drives(true)
            .param("fields", FILE_FIELDS);

        let (_, updated) = if resumable {
            call.upload_resumable(file, parsed_mime).await
        } else {
            call.upload(file, parsed_mime).await
        }
        .map_err(map_google_error)?;

        api_file_to_remote(updated)
            .ok_or_else(|| DriveError::Other("updated file missing metadata".into()))
    }

    async fn move_or_rename_file(
        &self,
        file_id: &str,
        new_name: Option<&str>,
        add_parent: Option<&str>,
        remove_parent: Option<&str>,
    ) -> Result<RemoteFile, DriveError> {
        let meta = DriveApiFile {
            name: new_name.map(str::to_string),
            ..Default::default()
        };

        let mut call = self
            .hub
            .files()
            .update(meta, file_id)
            .add_scope(Scope::Full)
            .supports_all_drives(true)
            .param("fields", FILE_FIELDS);

        if let Some(add) = add_parent {
            call = call.add_parents(add);
        }
        if let Some(remove) = remove_parent {
            call = call.remove_parents(remove);
        }

        let (_, updated) = call.doit_without_upload().await.map_err(map_google_error)?;
        api_file_to_remote(updated)
            .ok_or_else(|| DriveError::Other("moved file missing metadata".into()))
    }

    async fn trash_file(&self, file_id: &str) -> Result<(), DriveError> {
        let meta = DriveApiFile {
            trashed: Some(true),
            ..Default::default()
        };
        self.hub
            .files()
            .update(meta, file_id)
            .add_scope(Scope::Full)
            .supports_all_drives(true)
            .param("fields", "id,trashed")
            .doit_without_upload()
            .await
            .map_err(map_google_error)?;
        Ok(())
    }

    async fn delete_file(&self, file_id: &str) -> Result<(), DriveError> {
        self.hub
            .files()
            .delete(file_id)
            .add_scope(Scope::Full)
            .supports_all_drives(true)
            .doit()
            .await
            .map_err(map_google_error)?;
        Ok(())
    }

    async fn download_file(&self, file_id: &str, dest_path: &Path) -> Result<String, DriveError> {
        let (resp, _) = self
            .hub
            .files()
            .get(file_id)
            .add_scope(Scope::Full)
            .supports_all_drives(true)
            .param("alt", "media")
            .doit()
            .await
            .map_err(map_google_error)?;

        stream_response_to_file(resp, dest_path).await
    }

    async fn export_file(
        &self,
        file_id: &str,
        export_mime_type: &str,
        dest_path: &Path,
    ) -> Result<String, DriveError> {
        let resp = self
            .hub
            .files()
            .export(file_id, export_mime_type)
            .add_scope(Scope::Full)
            .doit()
            .await
            .map_err(map_google_error)?;

        stream_response_to_file(resp, dest_path).await
    }
}

fn build_parents_query(parent_ids: &[String]) -> String {
    let mut query = String::with_capacity(parent_ids.len() * 44 + 24);
    query.push('(');
    for (idx, id) in parent_ids.iter().enumerate() {
        if idx > 0 {
            query.push_str(" or ");
        }
        query.push('\'');
        for ch in id.chars() {
            if ch == '\'' || ch == '\\' {
                query.push('\\');
            }
            query.push(ch);
        }
        query.push_str("' in parents");
    }
    query.push_str(") and trashed = false");
    query
}

async fn stream_response_to_file(
    resp: DriveResponse,
    dest_path: &Path,
) -> Result<String, DriveError> {
    let mut body = resp.into_body();
    let out = tokio::fs::File::create(dest_path)
        .await
        .map_err(|e| DriveError::Io(format!("failed to create {}: {e}", dest_path.display())))?;
    let mut writer = BufWriter::with_capacity(DOWNLOAD_BUF_SIZE, out);
    let mut hasher = Md5::new();
    let mut bytes_written: u64 = 0;
    let mut last_log = Instant::now();

    while let Some(frame_res) = body.frame().await {
        let frame =
            frame_res.map_err(|e| DriveError::Network(format!("stream read error: {e}")))?;
        if let Some(chunk) = frame.data_ref() {
            hasher.update(chunk);
            writer.write_all(chunk).await.map_err(|e| {
                DriveError::Io(format!("failed to write {}: {e}", dest_path.display()))
            })?;
            bytes_written += chunk.len() as u64;
            if last_log.elapsed() >= DOWNLOAD_PROGRESS_INTERVAL {
                tracing::info!(
                    written_mib = format!("{:.1}", bytes_written as f64 / (1024.0 * 1024.0)),
                    "downloading remote file in progress"
                );
                last_log = Instant::now();
            }
        }
    }

    writer
        .flush()
        .await
        .map_err(|e| DriveError::Io(format!("failed to flush {}: {e}", dest_path.display())))?;
    Ok(hex::encode(hasher.finalize()))
}

fn api_file_to_remote(f: DriveApiFile) -> Option<RemoteFile> {
    let id = f.id?;
    let name = f.name?;
    let mime_type = f
        .mime_type
        .unwrap_or_else(|| "application/octet-stream".to_string());
    let modified_time = f.modified_time.map(|dt: DateTime<Utc>| dt.timestamp());
    let size = f.size.and_then(|s| u64::try_from(s).ok());

    Some(RemoteFile {
        id,
        name,
        parents: f.parents.unwrap_or_default(),
        mime_type,
        md5_checksum: f.md5_checksum,
        size,
        modified_time,
        trashed: f.trashed.unwrap_or(false),
    })
}

fn map_google_error(err: google_drive3::Error) -> DriveError {
    match err {
        google_drive3::Error::Failure(resp) => {
            let status = resp.status().as_u16();
            let retry_after_secs = resp
                .headers()
                .get("retry-after")
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.trim().parse::<u64>().ok());

            match status {
                429 => DriveError::RateLimited {
                    retry_after_secs,
                    message: "HTTP 429 Too Many Requests".to_string(),
                },
                403 => {
                    // Drive returns 403 for userRateLimitExceeded / rateLimitExceeded as well as permissions.
                    // Treat 403 with Retry-After as rate-limited; otherwise inspect conservatively.
                    if retry_after_secs.is_some() {
                        DriveError::RateLimited {
                            retry_after_secs,
                            message: "HTTP 403 rate limited".to_string(),
                        }
                    } else {
                        DriveError::InvalidRequest {
                            status,
                            message: "HTTP 403 Forbidden".to_string(),
                        }
                    }
                }
                401 => DriveError::Auth("HTTP 401 Unauthorized (token expired or revoked)".into()),
                404 => DriveError::NotFound("HTTP 404 Not Found".to_string()),
                500..=599 => DriveError::ServerError {
                    status,
                    message: format!("HTTP {status} Server Error"),
                },
                _ => DriveError::InvalidRequest {
                    status,
                    message: format!("HTTP {status}"),
                },
            }
        }
        google_drive3::Error::HttpError(e) => DriveError::Network(e.to_string()),
        google_drive3::Error::Io(e) => DriveError::Network(e.to_string()),
        google_drive3::Error::MissingToken(e) => DriveError::Auth(e.to_string()),
        google_drive3::Error::BadRequest(val) => map_bad_request_json(&val),
        other => DriveError::Other(other.to_string()),
    }
}

fn map_bad_request_json(val: &serde_json::Value) -> DriveError {
    let err_obj = val.get("error");
    let code = err_obj
        .and_then(|e| e.get("code"))
        .and_then(|c| c.as_u64())
        .and_then(|c| u16::try_from(c).ok())
        .unwrap_or(400);
    let message = err_obj
        .and_then(|e| e.get("message"))
        .and_then(|m| m.as_str())
        .map(str::to_string)
        .unwrap_or_else(|| val.to_string());

    let is_rate_limit_reason = err_obj
        .and_then(|e| e.get("errors"))
        .and_then(|arr| arr.as_array())
        .is_some_and(|items| {
            items.iter().any(|item| {
                matches!(
                    item.get("reason").and_then(|r| r.as_str()),
                    Some(
                        "rateLimitExceeded"
                            | "userRateLimitExceeded"
                            | "quotaExceeded"
                            | "sharingRateLimitExceeded"
                    )
                )
            })
        });

    match code {
        429 => DriveError::RateLimited {
            retry_after_secs: None,
            message,
        },
        403 if is_rate_limit_reason => DriveError::RateLimited {
            retry_after_secs: None,
            message,
        },
        401 => DriveError::Auth(message),
        404 => DriveError::NotFound(message),
        500..=599 => DriveError::ServerError {
            status: code,
            message,
        },
        _ => DriveError::InvalidRequest {
            status: code,
            message,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn full_scope_matches_auth_drive_scopes() {
        assert_eq!(Scope::Full.as_ref(), crate::auth::DRIVE_SCOPES[0]);
    }

    #[test]
    fn build_parents_query_formats_single_and_batched_parents() {
        assert_eq!(
            build_parents_query(&["root123".to_string()]),
            "('root123' in parents) and trashed = false"
        );
        assert_eq!(
            build_parents_query(&["dirA".to_string(), "dir'B".to_string()]),
            "('dirA' in parents or 'dir\\'B' in parents) and trashed = false"
        );
    }

    #[test]
    fn maps_google_json_errors_to_typed_drive_errors() {
        let not_found = json!({
            "error": {
                "code": 404,
                "message": "File not found: 0ABlEWv9LhQAmUk9PVA.",
                "errors": [{ "reason": "notFound" }]
            }
        });
        assert!(matches!(
            map_bad_request_json(&not_found),
            DriveError::NotFound(_)
        ));

        let unauth = json!({
            "error": { "code": 401, "message": "Invalid Credentials" }
        });
        assert!(matches!(map_bad_request_json(&unauth), DriveError::Auth(_)));

        let rate_429 = json!({
            "error": { "code": 429, "message": "Too many requests" }
        });
        assert!(matches!(
            map_bad_request_json(&rate_429),
            DriveError::RateLimited { .. }
        ));

        let rate_403 = json!({
            "error": {
                "code": 403,
                "message": "User rate limit exceeded.",
                "errors": [{ "reason": "userRateLimitExceeded" }]
            }
        });
        assert!(matches!(
            map_bad_request_json(&rate_403),
            DriveError::RateLimited { .. }
        ));

        let forbidden_403 = json!({
            "error": {
                "code": 403,
                "message": "Insufficient File Permissions",
                "errors": [{ "reason": "insufficientFilePermissions" }]
            }
        });
        assert!(matches!(
            map_bad_request_json(&forbidden_403),
            DriveError::InvalidRequest { status: 403, .. }
        ));

        let server_503 = json!({
            "error": { "code": 503, "message": "Backend Error" }
        });
        assert!(matches!(
            map_bad_request_json(&server_503),
            DriveError::ServerError { status: 503, .. }
        ));

        let bad_400 = json!({
            "error": { "code": 400, "message": "Invalid Value" }
        });
        assert!(matches!(
            map_bad_request_json(&bad_400),
            DriveError::InvalidRequest { status: 400, .. }
        ));
    }
}
