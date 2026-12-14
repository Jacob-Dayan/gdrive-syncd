//! OAuth2 authentication and pure-Rust HTTPS (`rustls`) client construction.

use std::future::Future;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::pin::Pin;

use google_drive3::common::Client as HyperClient;
use google_drive3::hyper_rustls::{HttpsConnector, HttpsConnectorBuilder};
use google_drive3::hyper_util::client::legacy::Client;
use google_drive3::hyper_util::client::legacy::connect::HttpConnector;
use google_drive3::hyper_util::rt::TokioExecutor;
use google_drive3::yup_oauth2::{
    self, InstalledFlowAuthenticator, InstalledFlowReturnMethod,
    authenticator::Authenticator,
    authenticator_delegate::InstalledFlowDelegate,
};

use crate::config::ensure_private_dir;
use crate::error::SyncError;

/// Full Google Drive read/write scope required for bidirectional sync.
pub const DRIVE_SCOPES: &[&str] = &["https://www.googleapis.com/auth/drive"];

/// Concrete pure-Rust HTTPS connector type used by `DriveHub` and `yup-oauth2`.
pub type DriveHttpsConnector = HttpsConnector<HttpConnector>;

/// Interactive OAuth2 delegate that clearly prints the consent URL and SSH port-forwarding
/// guidance for headless Linux environments.
struct ConsoleFlowDelegate;

impl InstalledFlowDelegate for ConsoleFlowDelegate {
    fn present_user_url<'a>(
        &'a self,
        url: &'a str,
        need_code: bool,
    ) -> Pin<Box<dyn Future<Output = Result<String, String>> + Send + 'a>> {
        Box::pin(async move {
            println!("\nOpen this URL in a browser to authorize gdrive-syncd:\n\n  {url}\n");
            if let Some(port) = extract_redirect_port(url) {
                println!(
                    "If running on a headless/SSH machine, forward the callback port from your local machine:\n  ssh -L {port}:127.0.0.1:{port} <user>@<host>\n"
                );
            }
            let _ = std::io::stdout().flush();

            if need_code {
                println!("Enter the authorization code displayed by Google: ");
                let _ = std::io::stdout().flush();
                let mut user_input = String::new();
                tokio::io::AsyncBufReadExt::read_line(
                    &mut tokio::io::BufReader::new(tokio::io::stdin()),
                    &mut user_input,
                )
                .await
                .map_err(|e| format!("failed to read authorization code from stdin: {e}"))?;
                Ok(user_input.trim_end().to_string())
            } else {
                Ok(String::new())
            }
        })
    }
}

/// Extracts the localhost callback port from the `redirect_uri` query parameter of an OAuth URL.
fn extract_redirect_port(auth_url: &str) -> Option<u16> {
    let query = auth_url.split_once('?')?.1.split('#').next()?;
    for pair in query.split('&') {
        let (k, v) = pair.split_once('=')?;
        if k == "redirect_uri" {
            let decoded = v
                .replace("%3A", ":")
                .replace("%3a", ":")
                .replace("%2F", "/")
                .replace("%2f", "/");
            let without_scheme = decoded
                .strip_prefix("http://")
                .or_else(|| decoded.strip_prefix("https://"))
                .unwrap_or(&decoded);
            let authority = without_scheme.split('/').next()?;
            let port_str = authority.rsplit_once(':')?.1;
            return port_str.parse::<u16>().ok();
        }
    }
    None
}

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

    warn_if_credentials_permissive(credentials_path).await;

    if let Some(parent) = token_cache_path.parent()
        && !parent.as_os_str().is_empty()
    {
        let parent_buf = parent.to_path_buf();
        tokio::task::spawn_blocking(move || ensure_private_dir(&parent_buf))
            .await
            .map_err(|e| SyncError::Auth(format!("directory setup task panicked: {e}")))??;
    }

    restrict_token_permissions(token_cache_path).await;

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
            .flow_delegate(Box::new(ConsoleFlowDelegate))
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

/// Emits a warning if `credentials_path` is readable or writable by group/other users on Unix.
pub async fn warn_if_credentials_permissive(credentials_path: &Path) {
    let path = credentials_path.to_path_buf();
    let mode_res = tokio::task::spawn_blocking(move || -> std::io::Result<u32> {
        let meta = std::fs::metadata(&path)?;
        Ok(meta.permissions().mode() & 0o777)
    })
    .await;

    if let Ok(Ok(mode)) = mode_res
        && mode & 0o077 != 0
    {
        tracing::warn!(
            path = %credentials_path.display(),
            mode = format!("{mode:03o}"),
            "credentials file has overly permissive permissions; recommend running: chmod 600 {}",
            credentials_path.display()
        );
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_port_from_encoded_and_plain_redirect_uri() {
        let encoded = "https://accounts.google.com/o/oauth2/v2/auth?client_id=abc&redirect_uri=http%3A%2F%2F127.0.0.1%3A43215&response_type=code";
        assert_eq!(extract_redirect_port(encoded), Some(43215));

        let plain = "https://accounts.google.com/o/oauth2/v2/auth?redirect_uri=http://localhost:8080/callback&state=1";
        assert_eq!(extract_redirect_port(plain), Some(8080));

        let missing = "https://accounts.google.com/o/oauth2/v2/auth?client_id=abc";
        assert_eq!(extract_redirect_port(missing), None);
    }
}
