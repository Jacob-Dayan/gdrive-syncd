//! OAuth2 authentication and pure-Rust HTTPS (`rustls`) client construction.

use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use google_drive3::common::Client as HyperClient;
use google_drive3::hyper_rustls::{HttpsConnector, HttpsConnectorBuilder};
use google_drive3::hyper_util::client::legacy::Client;
use google_drive3::hyper_util::client::legacy::connect::HttpConnector;
use google_drive3::hyper_util::rt::TokioExecutor;
use google_drive3::yup_oauth2::{
    self, InstalledFlowAuthenticator, InstalledFlowReturnMethod,
    authenticator::Authenticator,
};

use crate::error::SyncError;

/// Full Google Drive read/write scope required for bidirectional sync.
pub const DRIVE_SCOPES: &[&str] = &["https://www.googleapis.com/auth/drive"];

/// Concrete pure-Rust HTTPS connector type used by `DriveHub` and `yup-oauth2`.
pub type DriveHttpsConnector = HttpsConnector<HttpConnector>;

/// Builds a pure-Rust `hyper` + `rustls` HTTPS client compatible with `google-drive3`.
pub fn build_https_client() -> Result<HyperClient<DriveHttpsConnector>, SyncError> {
    let connector = HttpsConnectorBuilder::new()
        .with_native_roots()
        .map_err(|e| SyncError::Auth(format!("failed to load native TLS root certificates: {e}")))?
        .https_or_http()
        .enable_http1()
        .enable_http2()
        .build();

    Ok(Client::builder(TokioExecutor::new()).build(connector))
}

/// Builds a persistent `InstalledFlowAuthenticator` using `HTTPRedirect` local callback.
pub async fn build_authenticator(
    credentials_path: &Path,
    token_cache_path: &Path,
) -> Result<Authenticator<DriveHttpsConnector>, SyncError> {
    if !credentials_path.exists() {
        return Err(SyncError::Auth(format!(
            "OAuth2 credentials file not found at {}. Download Desktop App JSON from Google Cloud Console and save it there.",
            credentials_path.display()
        )));
    }

    if let Some(parent) = token_cache_path.parent()
        && !parent.as_os_str().is_empty()
    {
        tokio::fs::create_dir_all(parent).await?;
    }

    let secret = yup_oauth2::read_application_secret(credentials_path)
        .await
        .map_err(|e| {
            SyncError::Auth(format!(
                "failed to parse OAuth2 credentials {}: {e}",
                credentials_path.display()
            ))
        })?;

    let auth =
        InstalledFlowAuthenticator::builder(secret, InstalledFlowReturnMethod::HTTPRedirect)
            .persist_tokens_to_disk(token_cache_path)
            .build()
            .await
            .map_err(|e| SyncError::Auth(format!("failed to initialize OAuth2 authenticator: {e}")))?;

    Ok(auth)
}

/// Runs interactive browser OAuth2 consent (or refreshes cached token) and secures token cache with `0600`.
pub async fn authenticate_interactive(
    credentials_path: &Path,
    token_cache_path: &Path,
) -> Result<Authenticator<DriveHttpsConnector>, SyncError> {
    let auth = build_authenticator(credentials_path, token_cache_path).await?;
    auth.token(DRIVE_SCOPES)
        .await
        .map_err(|e| SyncError::Auth(format!("OAuth2 token acquisition failed: {e}")))?;

    restrict_token_permissions(token_cache_path).await;
    Ok(auth)
}

/// Restricts the persisted token cache file to owner read/write (`0600`) on Unix.
pub async fn restrict_token_permissions(token_cache_path: &Path) {
    let path = token_cache_path.to_path_buf();
    let res = tokio::task::spawn_blocking(move || -> std::io::Result<()> {
        if path.exists() {
            let perms = std::fs::Permissions::from_mode(0o600);
            std::fs::set_permissions(&path, perms)?;
        }
        Ok(())
    })
    .await;

    if let Ok(Err(err)) = res {
        tracing::warn!(
            path = %token_cache_path.display(),
            error = %err,
            "failed to set 0600 permissions on token cache"
        );
    }
}
