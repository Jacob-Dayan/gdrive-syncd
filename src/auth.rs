//! OAuth2 authentication and pure-Rust HTTPS (`rustls`) client construction.

use std::future::Future;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::time::Duration;

use google_drive3::common::Client as HyperClient;
use google_drive3::hyper_rustls::{HttpsConnector, HttpsConnectorBuilder};
use google_drive3::hyper_util::client::legacy::Client;
use google_drive3::hyper_util::client::legacy::connect::HttpConnector;
use google_drive3::hyper_util::rt::TokioExecutor;
use google_drive3::yup_oauth2::{
    self, ApplicationSecret, InstalledFlowAuthenticator, InstalledFlowReturnMethod,
    authenticator::Authenticator, authenticator_delegate::InstalledFlowDelegate,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

use crate::config::{Config, ensure_private_dir};
use crate::error::SyncError;

/// Timeout applied to individual OAuth2 HTTP token exchange and verification requests.
pub const AUTH_HTTP_TIMEOUT: Duration = Duration::from_secs(30);

/// Maximum time to wait for the user to complete browser OAuth2 consent.
pub const AUTH_FLOW_TIMEOUT: Duration = Duration::from_secs(300);

const CALLBACK_READ_TIMEOUT: Duration = Duration::from_secs(5);
const CALLBACK_MAX_REQUEST_BYTES: usize = 8 * 1024;

/// Full Google Drive read/write scope required for bidirectional sync.
pub const DRIVE_SCOPES: &[&str] = &["https://www.googleapis.com/auth/drive"];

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
}

/// Concrete pure-Rust HTTPS connector type used by `DriveHub` and `yup-oauth2`.
pub type DriveHttpsConnector = HttpsConnector<HttpConnector>;

/// Outcome parsed from a single OAuth2 loopback callback request target.
#[derive(Debug, Clone, PartialEq, Eq)]
enum CallbackQueryResult {
    /// Redirect carried an authorization `code` parameter.
    Code(String),
    /// Redirect carried an OAuth2 `error` parameter (e.g. `access_denied`).
    OAuthError {
        /// OAuth2 error code string.
        error: String,
        /// Optional human-readable error description.
        description: Option<String>,
    },
    /// Request was unrelated to the OAuth callback (e.g. `/favicon.ico`).
    Ignored,
}

/// Interactive OAuth2 delegate with a cancellable, bounded loopback HTTP callback listener.
///
/// Uses `InstalledFlowReturnMethod::Interactive` in `yup-oauth2` while supplying its own
/// loopback `redirect_uri`, avoiding `yup-oauth2`'s uncancellable server loop, keep-alive
/// shutdown stall, and indefinite hang on `?error=...` redirects.
struct LoopbackFlowDelegate {
    redirect_uri: String,
    port: u16,
    listener: Mutex<Option<TcpListener>>,
    cancel: CancellationToken,
}

impl LoopbackFlowDelegate {
    async fn bind(cancel: CancellationToken) -> Result<Self, SyncError> {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.map_err(|e| {
            SyncError::Auth(format!(
                "failed to bind local OAuth2 callback listener on 127.0.0.1: {e}"
            ))
        })?;
        let port = listener
            .local_addr()
            .map_err(|e| SyncError::Auth(format!("failed to read callback listener address: {e}")))?
            .port();
        Ok(Self {
            redirect_uri: format!("http://localhost:{port}"),
            port,
            listener: Mutex::new(Some(listener)),
            cancel,
        })
    }
}

impl InstalledFlowDelegate for LoopbackFlowDelegate {
    fn redirect_uri(&self) -> Option<&str> {
        Some(&self.redirect_uri)
    }

    fn present_user_url<'a>(
        &'a self,
        url: &'a str,
        _need_code: bool,
    ) -> Pin<Box<dyn Future<Output = Result<String, String>> + Send + 'a>> {
        Box::pin(async move {
            print_auth_prompt(url, Some(self.port));
            let listener = self.listener.lock().await.take().ok_or_else(|| {
                "OAuth2 loopback callback listener was already consumed".to_string()
            })?;
            wait_for_loopback_callback(listener, self.cancel.clone(), AUTH_FLOW_TIMEOUT).await
        })
    }
}

fn print_auth_prompt(url: &str, port: Option<u16>) {
    println!("\nOpen this URL in a browser to authorize gdrive-syncd:\n\n  {url}\n");
    if let Some(p) = port.or_else(|| extract_redirect_port(url)) {
        println!(
            "If running on a headless/SSH machine, forward the callback port from your local machine:\n  ssh -L {p}:127.0.0.1:{p} <user>@<host>\n"
        );
    }
    let _ = std::io::stdout().flush();
}

/// Decodes `application/x-www-form-urlencoded` percent escapes and `+` spaces.
fn percent_decode_form(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                    out.push((hi << 4) | lo);
                    i += 3;
                } else {
                    out.push(bytes[i]);
                    i += 1;
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Parses an HTTP request target (e.g. `/?code=4%2Fabc&scope=...`) for OAuth2 callback parameters.
fn parse_oauth_callback_query(target: &str) -> CallbackQueryResult {
    let without_fragment = target.split('#').next().unwrap_or(target);
    let Some((_, query)) = without_fragment.split_once('?') else {
        return CallbackQueryResult::Ignored;
    };

    let mut code = None;
    let mut error = None;
    let mut description = None;

    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (raw_k, raw_v) = pair.split_once('=').unwrap_or((pair, ""));
        let key = percent_decode_form(raw_k);
        let val = percent_decode_form(raw_v);
        match key.as_str() {
            "code" if !val.is_empty() => code = Some(val),
            "error" if !val.is_empty() => error = Some(val),
            "error_description" if !val.is_empty() => description = Some(val),
            _ => {}
        }
    }

    if let Some(code) = code {
        CallbackQueryResult::Code(code)
    } else if let Some(error) = error {
        CallbackQueryResult::OAuthError { error, description }
    } else {
        CallbackQueryResult::Ignored
    }
}

async fn write_http_response(
    stream: &mut TcpStream,
    status_line: &str,
    content_type: &str,
    body: &str,
) {
    let response = format!(
        "HTTP/1.1 {status_line}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(response.as_bytes()).await;
    let _ = stream.flush().await;
    let _ = stream.shutdown().await;
}

async fn read_http_request_target(stream: &mut TcpStream) -> Option<String> {
    let mut buf = Vec::with_capacity(1024);
    let mut chunk = [0u8; 1024];

    let read_res = tokio::time::timeout(CALLBACK_READ_TIMEOUT, async {
        loop {
            let n = stream.read(&mut chunk).await.ok()?;
            if n == 0 {
                break;
            }
            let remaining = CALLBACK_MAX_REQUEST_BYTES.saturating_sub(buf.len());
            let take = n.min(remaining);
            buf.extend_from_slice(&chunk[..take]);
            if buf.windows(2).any(|w| w == b"\r\n") || buf.contains(&b'\n') {
                break;
            }
            if buf.len() >= CALLBACK_MAX_REQUEST_BYTES {
                break;
            }
        }
        Some(())
    })
    .await;

    if !matches!(read_res, Ok(Some(()))) || buf.is_empty() {
        return None;
    }

    let text = String::from_utf8_lossy(&buf);
    let request_line = text.lines().next()?;
    let mut parts = request_line.split_whitespace();
    let _method = parts.next()?;
    let target = parts.next()?;
    Some(target.to_string())
}

async fn wait_for_loopback_callback(
    listener: TcpListener,
    cancel: CancellationToken,
    timeout: Duration,
) -> Result<String, String> {
    let deadline = tokio::time::Instant::now() + timeout;

    loop {
        let mut stream = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                return Err("cancelled while waiting for OAuth2 callback".to_string());
            }
            _ = tokio::time::sleep_until(deadline) => {
                return Err(format!(
                    "timed out after {}s waiting for OAuth2 browser callback",
                    timeout.as_secs()
                ));
            }
            accepted = listener.accept() => {
                match accepted {
                    Ok((stream, _)) => stream,
                    Err(err) => {
                        tracing::debug!(error = %err, "error accepting OAuth2 loopback connection");
                        continue;
                    }
                }
            }
        };

        let Some(target) = read_http_request_target(&mut stream).await else {
            continue;
        };

        match parse_oauth_callback_query(&target) {
            CallbackQueryResult::Code(code) => {
                write_http_response(
                    &mut stream,
                    "200 OK",
                    "text/html; charset=utf-8",
                    "<!doctype html><html><head><title>gdrive-syncd</title></head><body><h1>Authorization received</h1><p>You may now close this browser tab.</p></body></html>",
                )
                .await;
                return Ok(code);
            }
            CallbackQueryResult::OAuthError { error, description } => {
                let detail = match description {
                    Some(desc) => format!("{error}: {desc}"),
                    None => error,
                };
                write_http_response(
                    &mut stream,
                    "400 Bad Request",
                    "text/plain; charset=utf-8",
                    &format!("Authorization failed: {detail}\n"),
                )
                .await;
                return Err(format!("OAuth2 authorization denied ({detail})"));
            }
            CallbackQueryResult::Ignored => {
                write_http_response(
                    &mut stream,
                    "404 Not Found",
                    "text/plain; charset=utf-8",
                    "Waiting for OAuth2 callback.\n",
                )
                .await;
            }
        }
    }
}

/// Non-interactive delegate used by `build_authenticator` (`daemon` / `resync`) so missing,
/// expired, or revoked tokens fail immediately instead of hanging under `systemd`.
struct NonInteractiveFlowDelegate;

impl InstalledFlowDelegate for NonInteractiveFlowDelegate {
    fn present_user_url<'a>(
        &'a self,
        _url: &'a str,
        _need_code: bool,
    ) -> Pin<Box<dyn Future<Output = Result<String, String>> + Send + 'a>> {
        Box::pin(async move {
            Err(
                "OAuth2 token is missing, expired, or revoked; run `gdrive-syncd auth` interactively to re-authenticate"
                    .to_string(),
            )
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

/// Builds an [`ApplicationSecret`] from compile-time `GDRIVE_SYNCD_CLIENT_ID` /
/// `GDRIVE_SYNCD_CLIENT_SECRET` values, returning `None` unless both are non-empty after trimming.
pub fn embedded_application_secret(
    env_override: Option<(&str, &str)>,
) -> Option<ApplicationSecret> {
    let (raw_id, raw_secret) = env_override?;
    let id = raw_id.trim();
    let secret = raw_secret.trim();
    if id.is_empty() || secret.is_empty() {
        return None;
    }

    Some(ApplicationSecret {
        client_id: id.to_string(),
        client_secret: secret.to_string(),
        auth_uri: GOOGLE_AUTH_URI.to_string(),
        token_uri: GOOGLE_TOKEN_URI.to_string(),
        redirect_uris: vec![DEFAULT_REDIRECT_URI.to_string()],
        ..Default::default()
    })
}

/// Returns `true` if valid compile-time OAuth2 credentials were baked into this binary.
pub fn has_compile_time_credentials() -> bool {
    embedded_application_secret(compile_time_env_credentials()).is_some()
}

fn compile_time_env_credentials() -> Option<(&'static str, &'static str)> {
    match (
        option_env!("GDRIVE_SYNCD_CLIENT_ID"),
        option_env!("GDRIVE_SYNCD_CLIENT_SECRET"),
    ) {
        (Some(id), Some(secret)) => Some((id, secret)),
        _ => None,
    }
}

/// Resolves the OAuth2 [`ApplicationSecret`] using the documented precedence order:
/// 1. Explicit `--credentials` / `credentials_path` override (error if missing or malformed)
/// 2. Default `~/.config/gdrive-syncd/credentials.json` if present on disk (error if malformed)
/// 3. Compile-time `GDRIVE_SYNCD_CLIENT_ID` / `GDRIVE_SYNCD_CLIENT_SECRET`
pub async fn resolve_application_secret(
    explicit_credentials_path: Option<&Path>,
    default_credentials_path: Option<&Path>,
) -> Result<(ApplicationSecret, CredentialSource), SyncError> {
    if let Some(path) = explicit_credentials_path {
        if !path.exists() {
            return Err(SyncError::Auth(format!(
                "OAuth2 credentials file not found at {}. Verify --credentials / credentials_path.",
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

    if let Some(secret) = embedded_application_secret(compile_time_env_credentials()) {
        return Ok((secret, CredentialSource::CompileTimeEnv));
    }

    let default_hint = default_credentials_path
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| Config::default_credentials_path().display().to_string());
    Err(SyncError::Auth(format!(
        "no OAuth2 client credentials configured. Either download an official release binary, pass --credentials <PATH>, place credentials.json at {default_hint}, or rebuild with GDRIVE_SYNCD_CLIENT_ID and GDRIVE_SYNCD_CLIENT_SECRET set."
    )))
}

/// Builds a non-interactive persistent `InstalledFlowAuthenticator` for `daemon` and `resync`.
///
/// Fails fast instead of opening a local callback server or waiting for terminal input if the
/// cached token is missing, expired, or revoked.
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

    let auth = InstalledFlowAuthenticator::builder(secret, InstalledFlowReturnMethod::Interactive)
        .with_timeout(AUTH_HTTP_TIMEOUT)
        .flow_delegate(Box::new(NonInteractiveFlowDelegate))
        .persist_tokens_to_disk(token_cache_path)
        .build()
        .await
        .map_err(|e| SyncError::Auth(format!("failed to initialize OAuth2 authenticator: {e}")))?;

    Ok(auth)
}

/// Runs interactive browser OAuth2 consent (or refreshes cached token) with cancellation and
/// timeouts, and secures the token cache with `0600` permissions.
pub async fn authenticate_interactive(
    credentials_path: Option<&Path>,
    token_cache_path: &Path,
    cancel: CancellationToken,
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

    let delegate = LoopbackFlowDelegate::bind(cancel.clone()).await?;
    let auth = InstalledFlowAuthenticator::builder(secret, InstalledFlowReturnMethod::Interactive)
        .with_timeout(AUTH_HTTP_TIMEOUT)
        .flow_delegate(Box::new(delegate))
        .persist_tokens_to_disk(token_cache_path)
        .build()
        .await
        .map_err(|e| SyncError::Auth(format!("failed to initialize OAuth2 authenticator: {e}")))?;

    let token_res = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(SyncError::Cancelled),
        res = tokio::time::timeout(AUTH_FLOW_TIMEOUT, auth.token(DRIVE_SCOPES)) => res,
    };

    match token_res {
        Ok(Ok(_)) => {}
        Ok(Err(_)) if cancel.is_cancelled() => return Err(SyncError::Cancelled),
        Ok(Err(e)) => {
            return Err(SyncError::Auth(format!(
                "OAuth2 token acquisition failed: {e}"
            )));
        }
        Err(_) => {
            return Err(SyncError::Auth(format!(
                "timed out after {}s waiting for OAuth2 authentication",
                AUTH_FLOW_TIMEOUT.as_secs()
            )));
        }
    }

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
    async fn resolve_errors_when_no_files_or_compile_env_present() {
        let dir = TempDir::new().unwrap();
        let missing_default = dir.path().join("credentials.json");

        let res = resolve_application_secret(None, Some(&missing_default)).await;
        if !has_compile_time_credentials() {
            let err = res.unwrap_err();
            assert!(
                matches!(err, SyncError::Auth(_)),
                "expected Auth error, got: {err}"
            );
            let msg = err.to_string();
            assert!(msg.contains("credentials.json"), "unexpected msg: {msg}");
            assert!(
                msg.contains("GDRIVE_SYNCD_CLIENT_ID"),
                "unexpected msg: {msg}"
            );
        } else {
            let (_, source) = res.unwrap();
            assert_eq!(source, CredentialSource::CompileTimeEnv);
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
        let secret = embedded_application_secret(Some(("env-id", "env-secret"))).unwrap();
        assert_eq!(secret.client_id, "env-id");
        assert_eq!(secret.client_secret, "env-secret");
        assert_eq!(secret.auth_uri, GOOGLE_AUTH_URI);
        assert_eq!(secret.token_uri, GOOGLE_TOKEN_URI);
        assert_eq!(secret.redirect_uris, vec![DEFAULT_REDIRECT_URI.to_string()]);

        assert!(embedded_application_secret(Some(("", "ignored"))).is_none());
        assert!(embedded_application_secret(Some(("id", "   "))).is_none());
        assert!(embedded_application_secret(None).is_none());
    }

    #[test]
    fn parses_oauth_callback_query_variants() {
        assert_eq!(
            parse_oauth_callback_query("/?code=4%2Ftest%2Bcode&scope=drive"),
            CallbackQueryResult::Code("4/test+code".to_string())
        );
        assert_eq!(
            parse_oauth_callback_query(
                "/?error=access_denied&error_description=User+cancelled+consent"
            ),
            CallbackQueryResult::OAuthError {
                error: "access_denied".to_string(),
                description: Some("User cancelled consent".to_string()),
            }
        );
        assert_eq!(
            parse_oauth_callback_query("/favicon.ico"),
            CallbackQueryResult::Ignored
        );
        assert_eq!(
            parse_oauth_callback_query("/?state=abc"),
            CallbackQueryResult::Ignored
        );
    }

    #[tokio::test]
    async fn loopback_callback_accepts_code_after_favicon_and_closes_immediately() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let cancel = CancellationToken::new();

        let server = tokio::spawn(wait_for_loopback_callback(
            listener,
            cancel,
            Duration::from_secs(5),
        ));

        let mut fav_sock = TcpStream::connect(addr).await.unwrap();
        fav_sock
            .write_all(b"GET /favicon.ico HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await
            .unwrap();
        let mut fav_resp = String::new();
        fav_sock.read_to_string(&mut fav_resp).await.unwrap();
        assert!(fav_resp.starts_with("HTTP/1.1 404 Not Found"));
        assert!(fav_resp.contains("Connection: close"));

        let mut code_sock = TcpStream::connect(addr).await.unwrap();
        code_sock
            .write_all(
                b"GET /?code=4%2Ftest%2Bcode&scope=drive HTTP/1.1\r\nHost: localhost\r\n\r\n",
            )
            .await
            .unwrap();
        let mut code_resp = String::new();
        code_sock.read_to_string(&mut code_resp).await.unwrap();
        assert!(code_resp.starts_with("HTTP/1.1 200 OK"));
        assert!(code_resp.contains("Connection: close"));

        let code = server.await.unwrap().unwrap();
        assert_eq!(code, "4/test+code");
    }

    #[tokio::test]
    async fn loopback_callback_fails_immediately_on_oauth_error() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let cancel = CancellationToken::new();

        let server = tokio::spawn(wait_for_loopback_callback(
            listener,
            cancel,
            Duration::from_secs(5),
        ));

        let mut err_sock = TcpStream::connect(addr).await.unwrap();
        err_sock
            .write_all(b"GET /?error=access_denied HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await
            .unwrap();
        let mut resp = String::new();
        err_sock.read_to_string(&mut resp).await.unwrap();
        assert!(resp.starts_with("HTTP/1.1 400 Bad Request"));
        assert!(resp.contains("Connection: close"));

        let err = server.await.unwrap().unwrap_err();
        assert!(err.contains("access_denied"), "unexpected error: {err}");
    }

    #[tokio::test]
    async fn authenticate_interactive_cancels_promptly() {
        let dir = TempDir::new().unwrap();
        let creds_file = dir.path().join("creds.json");
        let token_file = dir.path().join("token_cache.json");
        tokio::fs::write(
            &creds_file,
            sample_credentials_json("test-id", "test-secret"),
        )
        .await
        .unwrap();
        std::fs::set_permissions(&creds_file, std::fs::Permissions::from_mode(0o600)).unwrap();

        let cancel = CancellationToken::new();
        let cancel_trigger = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            cancel_trigger.cancel();
        });

        let res = tokio::time::timeout(
            Duration::from_secs(2),
            authenticate_interactive(Some(&creds_file), &token_file, cancel),
        )
        .await
        .expect("authenticate_interactive did not cancel promptly");

        assert!(matches!(res, Err(SyncError::Cancelled)));
    }

    #[tokio::test]
    async fn build_authenticator_fails_fast_when_token_cache_missing() {
        let dir = TempDir::new().unwrap();
        let creds_file = dir.path().join("creds.json");
        let missing_token = dir.path().join("token_cache.json");
        tokio::fs::write(
            &creds_file,
            sample_credentials_json("test-id", "test-secret"),
        )
        .await
        .unwrap();
        std::fs::set_permissions(&creds_file, std::fs::Permissions::from_mode(0o600)).unwrap();

        let auth = build_authenticator(Some(&creds_file), &missing_token)
            .await
            .unwrap();
        let res = tokio::time::timeout(Duration::from_secs(2), auth.token(DRIVE_SCOPES))
            .await
            .expect("non-interactive build_authenticator must fail fast instead of blocking");
        let err = res.unwrap_err().to_string();
        assert!(
            err.contains("gdrive-syncd auth"),
            "expected actionable auth hint, got: {err}"
        );
    }
}
