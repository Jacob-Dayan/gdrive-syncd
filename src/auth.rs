//! OAuth2 authentication and pure-Rust HTTPS (`rustls`) client construction.

use std::future::Future;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::pin::Pin;

use google_drive3::common::Client as HyperClient;
use google_drive3::hyper_rustls::{HttpsConnector, HttpsConnectorBuilder};
use google_drive3::hyper_util::client::legacy::Client;
use google_drive3::hyper_util::client::legacy::connect::HttpConnector;
use google_drive3::hyper_util::rt::TokioExecutor;
use google_drive3::yup_oauth2::{
    self, ApplicationSecret, InstalledFlowAuthenticator, InstalledFlowReturnMethod,
    authenticator::Authenticator, authenticator_delegate::InstalledFlowDelegate,
};

use crate::config::{Config, ensure_private_dir};
use crate::error::SyncError;

/// Full Google Drive read/write scope required for bidirectional sync.
pub const DRIVE_SCOPES: &[&str] = &["https://www.googleapis.com/auth/drive"];

/// Default embedded Google Cloud Desktop OAuth2 client ID for out-of-the-box usage.
pub const DEFAULT_CLIENT_ID: &str =
    "REDACTED_CLIENT_ID";

/// Default embedded Google Cloud Desktop OAuth2 client secret (public Desktop app secret).
pub const DEFAULT_CLIENT_SECRET: &str = "REDACTED_CLIENT_SECRET";

/// Google OAuth2 authorization endpoint URI.
pub const GOOGLE_AUTH_URI: &str = "https://accounts.google.com/o/oauth2/auth";

/// Google OAuth2 token exchange endpoint URI.
pub const GOOGLE_TOKEN_URI: &str = "https://oauth2.googleapis.com/token";

/// Default installed Desktop app loopback redirect URI.
pub const DEFAULT_REDIRECT_URI: &str = "http://localhost";

/// Origin of the resolved OAuth2 [`ApplicationSecret`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CredentialSource {
    /// Loaded from an explicit `--credentials` flag or `credentials_path` config entry.
    ExplicitFile(PathBuf),
    /// Loaded from the default override path (`~/.config/gdrive-syncd/credentials.json`).
    DefaultFile(PathBuf),
    /// Provided at compile time via `GDRIVE_SYNCD_CLIENT_ID` / `GDRIVE_SYNCD_CLIENT_SECRET`.
    CompileTimeEnv,
    /// Built-in default Desktop App credentials embedded in the binary.
    BuiltInDefault,
}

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
    let provider = if let Some(installed) = rustls::crypto::CryptoProvider::get_default() {
        installed.clone()
    } else {
        #[allow(deprecated)]
        std::sync::Arc::new(rustls::crypto::ring::default_provider())
    };
    let connector = HttpsConnectorBuilder::new()
        .with_provider_and_native_roots(provider)
        .map_err(|e| SyncError::Auth(format!("failed to load native TLS root certificates: {e}")))?
        .https_or_http()
        .enable_http1()
        .enable_http2()
        .build();

    Ok(Client::builder(TokioExecutor::new()).build(connector))
}

/// Builds the embedded [`ApplicationSecret`], preferring a non-empty compile-time env override
/// (`GDRIVE_SYNCD_CLIENT_ID` + `GDRIVE_SYNCD_CLIENT_SECRET`) before falling back to the built-in default.
pub fn embedded_application_secret(
    env_override: Option<(&str, &str)>,
) -> (ApplicationSecret, CredentialSource) {
    if let Some((raw_id, raw_secret)) = env_override {
        let id = raw_id.trim();
        let secret = raw_secret.trim();
        if !id.is_empty() && !secret.is_empty() {
            return (
                ApplicationSecret {
                    client_id: id.to_string(),
                    client_secret: secret.to_string(),
                    auth_uri: GOOGLE_AUTH_URI.to_string(),
                    token_uri: GOOGLE_TOKEN_URI.to_string(),
                    redirect_uris: vec![DEFAULT_REDIRECT_URI.to_string()],
                    ..Default::default()
                },
                CredentialSource::CompileTimeEnv,
            );
        }
    }

    (
        ApplicationSecret {
            client_id: DEFAULT_CLIENT_ID.to_string(),
            client_secret: DEFAULT_CLIENT_SECRET.to_string(),
            auth_uri: GOOGLE_AUTH_URI.to_string(),
            token_uri: GOOGLE_TOKEN_URI.to_string(),
            redirect_uris: vec![DEFAULT_REDIRECT_URI.to_string()],
            ..Default::default()
        },
        CredentialSource::BuiltInDefault,
    )
}

/// Resolves the OAuth2 [`ApplicationSecret`] using the documented precedence order:
/// 1. Explicit `--credentials` / `credentials_path` override (error if missing or malformed)
/// 2. Default `~/.config/gdrive-syncd/credentials.json` if present on disk (error if malformed)
/// 3. Compile-time `GDRIVE_SYNCD_CLIENT_ID` / `GDRIVE_SYNCD_CLIENT_SECRET`
/// 4. Built-in default Desktop App credentials
pub async fn resolve_application_secret(
    explicit_credentials_path: Option<&Path>,
    default_credentials_path: Option<&Path>,
) -> Result<(ApplicationSecret, CredentialSource), SyncError> {
    if let Some(path) = explicit_credentials_path {
        if !path.exists() {
            return Err(SyncError::Auth(format!(
                "OAuth2 credentials file not found at {}. Verify --credentials / credentials_path or remove it to use the built-in client.",
                path.display()
            )));
        }
        warn_if_credentials_permissive(path).await;
        let secret = yup_oauth2::read_application_secret(path)
            .await
            .map_err(|e| {
                SyncError::Auth(format!(
                    "failed to parse OAuth2 credentials {}: {e}",
                    path.display()
                ))
            })?;
        return Ok((secret, CredentialSource::ExplicitFile(path.to_path_buf())));
    }

    if let Some(default_path) = default_credentials_path
        && default_path.exists()
    {
        warn_if_credentials_permissive(default_path).await;
        let secret = yup_oauth2::read_application_secret(default_path)
            .await
            .map_err(|e| {
                SyncError::Auth(format!(
                    "failed to parse OAuth2 credentials {}: {e}",
                    default_path.display()
                ))
            })?;
        return Ok((
            secret,
            CredentialSource::DefaultFile(default_path.to_path_buf()),
        ));
    }

    let compile_env = match (
        option_env!("GDRIVE_SYNCD_CLIENT_ID"),
        option_env!("GDRIVE_SYNCD_CLIENT_SECRET"),
    ) {
        (Some(id), Some(secret)) => Some((id, secret)),
        _ => None,
    };
    Ok(embedded_application_secret(compile_env))
}

/// Builds a persistent `InstalledFlowAuthenticator` using `HTTPRedirect` local callback.
pub async fn build_authenticator(
    credentials_path: Option<&Path>,
    token_cache_path: &Path,
) -> Result<Authenticator<DriveHttpsConnector>, SyncError> {
    let default_creds = Config::default_credentials_path();
    let (secret, source) =
        resolve_application_secret(credentials_path, Some(default_creds.as_path())).await?;
    tracing::debug!(?source, "resolved OAuth2 application secret");

    if let Some(parent) = token_cache_path.parent()
        && !parent.as_os_str().is_empty()
    {
        let parent_buf = parent.to_path_buf();
        tokio::task::spawn_blocking(move || ensure_private_dir(&parent_buf))
            .await
            .map_err(|e| SyncError::Auth(format!("directory setup task panicked: {e}")))??;
    }

    restrict_token_permissions(token_cache_path).await;

    let auth = InstalledFlowAuthenticator::builder(secret, InstalledFlowReturnMethod::HTTPRedirect)
        .flow_delegate(Box::new(ConsoleFlowDelegate))
        .persist_tokens_to_disk(token_cache_path)
        .build()
        .await
        .map_err(|e| SyncError::Auth(format!("failed to initialize OAuth2 authenticator: {e}")))?;

    Ok(auth)
}

/// Runs interactive browser OAuth2 consent (or refreshes cached token) and secures token cache with `0600`.
pub async fn authenticate_interactive(
    credentials_path: Option<&Path>,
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
    use tempfile::TempDir;

    fn sample_credentials_json(client_id: &str, client_secret: &str) -> String {
        format!(
            r#"{{
  "installed": {{
    "client_id": "{client_id}",
    "client_secret": "{client_secret}",
    "auth_uri": "https://accounts.google.com/o/oauth2/auth",
    "token_uri": "https://oauth2.googleapis.com/token",
    "redirect_uris": ["http://localhost"]
  }}
}}"#
        )
    }

    #[test]
    fn extracts_port_from_encoded_and_plain_redirect_uri() {
        let encoded = "https://accounts.google.com/o/oauth2/v2/auth?client_id=abc&redirect_uri=http%3A%2F%2F127.0.0.1%3A43215&response_type=code";
        assert_eq!(extract_redirect_port(encoded), Some(43215));

        let plain = "https://accounts.google.com/o/oauth2/v2/auth?redirect_uri=http://localhost:8080/callback&state=1";
        assert_eq!(extract_redirect_port(plain), Some(8080));

        let missing = "https://accounts.google.com/o/oauth2/v2/auth?client_id=abc";
        assert_eq!(extract_redirect_port(missing), None);
    }

    #[tokio::test]
    async fn resolve_uses_builtin_default_when_no_files_present() {
        let dir = TempDir::new().unwrap();
        let missing_default = dir.path().join("credentials.json");

        let (secret, source) = resolve_application_secret(None, Some(&missing_default))
            .await
            .unwrap();

        if option_env!("GDRIVE_SYNCD_CLIENT_ID").is_none()
            || option_env!("GDRIVE_SYNCD_CLIENT_SECRET").is_none()
        {
            assert_eq!(source, CredentialSource::BuiltInDefault);
            assert_eq!(secret.client_id, DEFAULT_CLIENT_ID);
            assert_eq!(secret.client_secret, DEFAULT_CLIENT_SECRET);
            assert_eq!(secret.auth_uri, GOOGLE_AUTH_URI);
            assert_eq!(secret.token_uri, GOOGLE_TOKEN_URI);
            assert_eq!(secret.redirect_uris, vec![DEFAULT_REDIRECT_URI.to_string()]);
        }
    }

    #[tokio::test]
    async fn resolve_uses_default_file_when_present_on_disk() {
        let dir = TempDir::new().unwrap();
        let default_file = dir.path().join("credentials.json");
        tokio::fs::write(
            &default_file,
            sample_credentials_json("default-file-id", "default-file-secret"),
        )
        .await
        .unwrap();

        let (secret, source) = resolve_application_secret(None, Some(&default_file))
            .await
            .unwrap();

        assert_eq!(source, CredentialSource::DefaultFile(default_file));
        assert_eq!(secret.client_id, "default-file-id");
        assert_eq!(secret.client_secret, "default-file-secret");
    }

    #[tokio::test]
    async fn resolve_explicit_file_overrides_default_file() {
        let dir = TempDir::new().unwrap();
        let default_file = dir.path().join("default_creds.json");
        let explicit_file = dir.path().join("explicit_creds.json");
        tokio::fs::write(
            &default_file,
            sample_credentials_json("default-id", "default-secret"),
        )
        .await
        .unwrap();
        tokio::fs::write(
            &explicit_file,
            sample_credentials_json("explicit-id", "explicit-secret"),
        )
        .await
        .unwrap();

        let (secret, source) =
            resolve_application_secret(Some(&explicit_file), Some(&default_file))
                .await
                .unwrap();

        assert_eq!(source, CredentialSource::ExplicitFile(explicit_file));
        assert_eq!(secret.client_id, "explicit-id");
        assert_eq!(secret.client_secret, "explicit-secret");
    }

    #[tokio::test]
    async fn resolve_errors_when_explicit_file_missing() {
        let dir = TempDir::new().unwrap();
        let default_file = dir.path().join("default_creds.json");
        let missing_explicit = dir.path().join("missing.json");
        tokio::fs::write(
            &default_file,
            sample_credentials_json("default-id", "default-secret"),
        )
        .await
        .unwrap();

        let err = resolve_application_secret(Some(&missing_explicit), Some(&default_file))
            .await
            .unwrap_err();
        assert!(matches!(err, SyncError::Auth(_)));
    }

    #[tokio::test]
    async fn resolve_errors_when_existing_file_malformed() {
        let dir = TempDir::new().unwrap();
        let bad_file = dir.path().join("bad.json");
        tokio::fs::write(&bad_file, "{ not valid json }")
            .await
            .unwrap();

        let err_default = resolve_application_secret(None, Some(&bad_file))
            .await
            .unwrap_err();
        assert!(matches!(err_default, SyncError::Auth(_)));

        let err_explicit = resolve_application_secret(Some(&bad_file), None)
            .await
            .unwrap_err();
        assert!(matches!(err_explicit, SyncError::Auth(_)));
    }

    #[test]
    fn embedded_secret_prefers_compile_time_env_override() {
        let (secret, source) = embedded_application_secret(Some(("env-id", "env-secret")));
        assert_eq!(source, CredentialSource::CompileTimeEnv);
        assert_eq!(secret.client_id, "env-id");
        assert_eq!(secret.client_secret, "env-secret");

        let (fallback, fallback_source) = embedded_application_secret(Some(("", "ignored")));
        assert_eq!(fallback_source, CredentialSource::BuiltInDefault);
        assert_eq!(fallback.client_id, DEFAULT_CLIENT_ID);
    }
}
