//! Exponential backoff retry decorator for [`DriveBackend`].

use std::future::Future;
use std::path::Path;
use std::time::Duration;

use async_trait::async_trait;
use tokio_util::sync::CancellationToken;

use crate::drive_client::{
    ChangePage, DriveAbout, DriveBackend, DriveError, RemoteFile,
};

/// Wraps any [`DriveBackend`] and retries transient errors (`429`, `5xx`, network) with
/// exponential backoff, jitter, `Retry-After` honoring, and cancellation awareness.
pub struct RetryingDriveBackend<B> {
    inner: B,
    max_retries: u32,
    initial_backoff: Duration,
    max_backoff: Duration,
    cancel: CancellationToken,
}

impl<B: DriveBackend> RetryingDriveBackend<B> {
    /// Creates a new [`RetryingDriveBackend`] decorator around `inner`.
    pub fn new(
        inner: B,
        max_retries: u32,
        initial_backoff: Duration,
        max_backoff: Duration,
        cancel: CancellationToken,
    ) -> Self {
        Self {
            inner,
            max_retries,
            initial_backoff,
            max_backoff,
            cancel,
        }
    }

    /// Returns a reference to the wrapped backend.
    pub fn inner(&self) -> &B {
        &self.inner
    }

    async fn retry_op<F, Fut, T>(&self, op_name: &str, mut f: F) -> Result<T, DriveError>
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = Result<T, DriveError>>,
    {
        let mut attempt: u32 = 0;
        loop {
            if self.cancel.is_cancelled() {
                return Err(DriveError::Other("cancelled during Drive operation".into()));
            }

            match f().await {
                Ok(val) => return Ok(val),
                Err(err) if err.is_retryable() && attempt < self.max_retries => {
                    attempt += 1;
                    let delay = compute_backoff_delay(
                        attempt,
                        self.initial_backoff,
                        self.max_backoff,
                        err.retry_after_secs(),
                    );
                    tracing::warn!(
                        operation = op_name,
                        attempt,
                        max_retries = self.max_retries,
                        delay_ms = delay.as_millis() as u64,
                        error = %err,
                        "transient Drive error; retrying after backoff"
                    );

                    tokio::select! {
                        _ = self.cancel.cancelled() => {
                            return Err(DriveError::Other("cancelled while backing off".into()));
                        }
                        _ = tokio::time::sleep(delay) => {}
                    }
                }
                Err(err) => return Err(err),
            }
        }
    }
}

fn compute_backoff_delay(
    attempt: u32,
    initial_backoff: Duration,
    max_backoff: Duration,
    retry_after_secs: Option<u64>,
) -> Duration {
    let shift = attempt.saturating_sub(1).min(16);
    let exp = initial_backoff.saturating_mul(1u32 << shift);
    let capped = exp.min(max_backoff);

    // Deterministic lightweight jitter (+0..25% derived from subsec nanos) without external RNG crate.
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    let jitter_pct = u64::from(nanos % 25);
    let jittered = capped + capped.mul_f64(jitter_pct as f64 / 100.0);
    let final_exp = jittered.min(max_backoff);

    match retry_after_secs {
        Some(secs) => final_exp.max(Duration::from_secs(secs)),
        None => final_exp,
    }
}

#[async_trait]
impl<B: DriveBackend> DriveBackend for RetryingDriveBackend<B> {
    async fn about(&self) -> Result<DriveAbout, DriveError> {
        self.retry_op("about", || self.inner.about()).await
    }

    async fn resolve_root_id(&self, root_ref: &str) -> Result<String, DriveError> {
        self.retry_op("resolve_root_id", || self.inner.resolve_root_id(root_ref))
            .await
    }

    async fn get_start_page_token(&self) -> Result<String, DriveError> {
        self.retry_op("get_start_page_token", || {
            self.inner.get_start_page_token()
        })
        .await
    }

    async fn list_changes(&self, page_token: &str) -> Result<ChangePage, DriveError> {
        self.retry_op("list_changes", || self.inner.list_changes(page_token))
            .await
    }

    async fn list_all_files(&self) -> Result<Vec<RemoteFile>, DriveError> {
        self.retry_op("list_all_files", || self.inner.list_all_files())
            .await
    }

    async fn get_file(&self, file_id: &str) -> Result<RemoteFile, DriveError> {
        self.retry_op("get_file", || self.inner.get_file(file_id))
            .await
    }

    async fn create_folder(&self, name: &str, parent_id: &str) -> Result<RemoteFile, DriveError> {
        self.retry_op("create_folder", || {
            self.inner.create_folder(name, parent_id)
        })
        .await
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
        self.retry_op("upload_new_file", || {
            self.inner.upload_new_file(
                name,
                parent_id,
                local_path,
                mime_type,
                modified_time,
                resumable,
            )
        })
        .await
    }

    async fn update_file_content(
        &self,
        file_id: &str,
        local_path: &Path,
        mime_type: &str,
        modified_time: Option<i64>,
        resumable: bool,
    ) -> Result<RemoteFile, DriveError> {
        self.retry_op("update_file_content", || {
            self.inner
                .update_file_content(file_id, local_path, mime_type, modified_time, resumable)
        })
        .await
    }

    async fn move_or_rename_file(
        &self,
        file_id: &str,
        new_name: Option<&str>,
        add_parent: Option<&str>,
        remove_parent: Option<&str>,
    ) -> Result<RemoteFile, DriveError> {
        self.retry_op("move_or_rename_file", || {
            self.inner
                .move_or_rename_file(file_id, new_name, add_parent, remove_parent)
        })
        .await
    }

    async fn trash_file(&self, file_id: &str) -> Result<(), DriveError> {
        self.retry_op("trash_file", || self.inner.trash_file(file_id))
            .await
    }

    async fn delete_file(&self, file_id: &str) -> Result<(), DriveError> {
        self.retry_op("delete_file", || self.inner.delete_file(file_id))
            .await
    }

    async fn download_file(&self, file_id: &str, dest_path: &Path) -> Result<String, DriveError> {
        self.retry_op("download_file", || {
            self.inner.download_file(file_id, dest_path)
        })
        .await
    }

    async fn export_file(
        &self,
        file_id: &str,
        export_mime_type: &str,
        dest_path: &Path,
    ) -> Result<String, DriveError> {
        self.retry_op("export_file", || {
            self.inner.export_file(file_id, export_mime_type, dest_path)
        })
        .await
    }
}
