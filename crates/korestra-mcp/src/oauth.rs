// SPDX-License-Identifier: Apache-2.0
//! OAuth 2.1 client for `korestra-mcp`: discovery, Dynamic Client Registration,
//! Authorization Code + PKCE (S256) with loopback callback, rotating refresh
//! tokens, revocation, and `0600` local credential storage.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::extract::{Query, State};
use axum::response::Html;
use axum::routing::get;
use axum::Router;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use chrono::{DateTime, Duration, Utc};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::sync::{oneshot, Mutex};

/// Default client name registered during Dynamic Client Registration.
pub const DEFAULT_CLIENT_NAME: &str = "korestra-mcp";
/// Built-in public client ID accepted by Korestra if DCR is unavailable.
pub const BUILTIN_CLIENT_ID: &str = "korestra-mcp-cli";
/// Refresh access tokens this many seconds before expiry.
const REFRESH_SKEW_SECONDS: i64 = 60;

/// Normalize a Korestra base URL (strip trailing slashes).
pub fn normalize_base_url(url: &str) -> Result<String, String> {
    let trimmed = url.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return Err("Korestra URL must not be empty".into());
    }
    let parsed = reqwest::Url::parse(trimmed)
        .map_err(|e| format!("invalid Korestra URL '{trimmed}': {e}"))?;
    match parsed.scheme() {
        "http" | "https" => {}
        other => {
            return Err(format!(
                "unsupported URL scheme '{other}' (expected http or https)"
            ))
        }
    }
    if parsed.host_str().is_none() {
        return Err(format!("Korestra URL '{trimmed}' has no host"));
    }
    Ok(trimmed.to_string())
}

/// Default credential cache path: `$KORESTRA_MCP_TOKEN_FILE`, else
/// `$XDG_CONFIG_HOME/korestra/mcp-auth.json`, else `$HOME/.config/korestra/mcp-auth.json`.
pub fn default_token_file() -> PathBuf {
    if let Ok(p) = korestra_domain::environment::var("KORESTRA_MCP_TOKEN_FILE") {
        if !p.trim().is_empty() {
            return PathBuf::from(p.trim());
        }
    }
    if let Ok(xdg) = korestra_domain::environment::var("XDG_CONFIG_HOME") {
        if !xdg.trim().is_empty() {
            return PathBuf::from(xdg).join("korestra").join("mcp-auth.json");
        }
    }
    if let Ok(home) = korestra_domain::environment::var("HOME") {
        if !home.trim().is_empty() {
            return PathBuf::from(home)
                .join(".config")
                .join("korestra")
                .join("mcp-auth.json");
        }
    }
    PathBuf::from(".korestra-mcp-auth.json")
}

/// Stored OAuth credentials for one Korestra server URL.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoredAuth {
    pub url: String,
    pub client_id: String,
    pub access_token: String,
    pub refresh_token: String,
    pub expires_at: DateTime<Utc>,
    #[serde(default)]
    pub scope: String,
    #[serde(default)]
    pub token_endpoint: String,
    #[serde(default)]
    pub revocation_endpoint: Option<String>,
}

impl StoredAuth {
    pub fn is_expiring(&self) -> bool {
        self.expires_at <= Utc::now() + Duration::seconds(REFRESH_SKEW_SECONDS)
    }
}

/// Multi-server credential file stored with `0600` permissions.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TokenStoreFile {
    #[serde(default)]
    pub servers: BTreeMap<String, StoredAuth>,
}

impl TokenStoreFile {
    pub fn load(path: &Path) -> Result<Self, String> {
        if !path.exists() {
            return Ok(Self::default());
        }
        let text = std::fs::read_to_string(path)
            .map_err(|e| format!("failed to read {}: {e}", path.display()))?;
        serde_json::from_str(&text)
            .map_err(|e| format!("corrupt auth file {}: {e}", path.display()))
    }

    pub fn save(&self, path: &Path) -> Result<(), String> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| format!("failed to prepare {}: {e}", parent.display()))?;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let _ =
                        std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
                }
            }
        }
        let body =
            serde_json::to_string_pretty(self).map_err(|e| format!("serialize auth store: {e}"))?;
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, &body)
            .map_err(|e| format!("failed to save {}: {e}", tmp.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))
                .map_err(|e| format!("chmod {}: {e}", tmp.display()))?;
        }
        std::fs::rename(&tmp, path)
            .map_err(|e| format!("failed to store {}: {e}", path.display()))?;
        Ok(())
    }

    pub fn get(&self, base_url: &str) -> Option<&StoredAuth> {
        self.servers.get(base_url)
    }

    pub fn put(&mut self, auth: StoredAuth) {
        self.servers.insert(auth.url.clone(), auth);
    }

    pub fn remove(&mut self, base_url: &str) -> Option<StoredAuth> {
        self.servers.remove(base_url)
    }
}

/// OAuth 2.1 Authorization Server Metadata (RFC 8414).
#[derive(Debug, Clone, Deserialize)]
pub struct AuthServerMetadata {
    pub issuer: String,
    pub authorization_endpoint: String,
    pub token_endpoint: String,
    #[serde(default)]
    pub registration_endpoint: Option<String>,
    #[serde(default)]
    pub revocation_endpoint: Option<String>,
}

/// OAuth token endpoint response.
#[derive(Debug, Clone, Deserialize)]
pub struct TokenResponse {
    pub access_token: String,
    #[serde(default)]
    pub token_type: String,
    #[serde(default = "default_expires_in")]
    pub expires_in: i64,
    #[serde(default)]
    pub refresh_token: Option<String>,
    #[serde(default)]
    pub scope: Option<String>,
}

fn default_expires_in() -> i64 {
    3600
}

/// Generate a high-entropy random URL-safe string (PKCE verifier / state).
pub fn random_url_safe(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    rand::rng().fill_bytes(&mut buf);
    URL_SAFE_NO_PAD.encode(buf)
}

/// RFC 7636 PKCE S256 challenge for `verifier`.
pub fn pkce_s256(verifier: &str) -> String {
    let digest = Sha256::digest(verifier.as_bytes());
    URL_SAFE_NO_PAD.encode(digest)
}

/// Discover OAuth metadata from `<base_url>/.well-known/oauth-authorization-server`.
pub async fn discover_metadata(
    client: &reqwest::Client,
    base_url: &str,
) -> Result<AuthServerMetadata, String> {
    let url = format!("{base_url}/.well-known/oauth-authorization-server");
    let resp = client
        .get(&url)
        .header("Accept", "application/json")
        .send()
        .await
        .map_err(|e| format!("OAuth discovery request to {url} failed: {e}"))?;
    let status = resp.status();
    let text = resp
        .text()
        .await
        .map_err(|e| format!("failed to read OAuth metadata: {e}"))?;
    if !status.is_success() {
        return Err(format!(
            "OAuth discovery at {url} returned HTTP {}: {text}",
            status.as_u16()
        ));
    }
    serde_json::from_str(&text).map_err(|e| format!("invalid OAuth metadata from {url}: {e}"))
}

/// Dynamically register a public PKCE client if the server exposes `/oauth/register`.
async fn register_client(
    client: &reqwest::Client,
    metadata: &AuthServerMetadata,
    redirect_uri: &str,
) -> Result<String, String> {
    let Some(reg_url) = metadata.registration_endpoint.as_deref() else {
        return Ok(BUILTIN_CLIENT_ID.to_string());
    };
    let resp = client
        .post(reg_url)
        .header("Accept", "application/json")
        .json(&json!({
            "client_name": DEFAULT_CLIENT_NAME,
            "redirect_uris": [redirect_uri],
            "grant_types": ["authorization_code", "refresh_token"],
            "response_types": ["code"],
            "token_endpoint_auth_method": "none",
        }))
        .send()
        .await;
    let Ok(resp) = resp else {
        return Ok(BUILTIN_CLIENT_ID.to_string());
    };
    if !resp.status().is_success() {
        return Ok(BUILTIN_CLIENT_ID.to_string());
    }
    let body: Value = resp.json().await.unwrap_or(Value::Null);
    Ok(body
        .get("client_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .unwrap_or_else(|| BUILTIN_CLIENT_ID.to_string()))
}

#[derive(Debug, Deserialize)]
struct CallbackQuery {
    #[serde(default)]
    code: Option<String>,
    #[serde(default)]
    state: Option<String>,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    error_description: Option<String>,
}

struct CallbackState {
    expected_state: String,
    tx: Mutex<Option<oneshot::Sender<Result<String, String>>>>,
}

async fn handle_callback(
    State(state): State<Arc<CallbackState>>,
    Query(q): Query<CallbackQuery>,
) -> Html<String> {
    let outcome = if let Some(err) = q.error {
        let desc = q.error_description.unwrap_or_default();
        Err(if desc.is_empty() {
            format!("authorization refused: {err}")
        } else {
            format!("authorization refused: {err} ({desc})")
        })
    } else if q.state.as_deref() != Some(state.expected_state.as_str()) {
        Err("OAuth state mismatch; please try again".into())
    } else if let Some(code) = q.code.filter(|c| !c.is_empty()) {
        Ok(code)
    } else {
        Err("missing authorization code in callback".into())
    };
    let ok = outcome.is_ok();
    if let Some(tx) = state.tx.lock().await.take() {
        let _ = tx.send(outcome);
    }
    if ok {
        Html(
            "<!doctype html><html><body style=\"font-family:system-ui;padding:2rem\">\
             <h2>Authorized</h2><p>You can close this window and return to your terminal.</p>\
             </body></html>"
                .to_string(),
        )
    } else {
        Html(
            "<!doctype html><html><body style=\"font-family:system-ui;padding:2rem\">\
             <h2>Authorization failed</h2><p>Check your terminal for details.</p>\
             </body></html>"
                .to_string(),
        )
    }
}

/// Run the interactive OAuth 2.1 Authorization Code + PKCE browser login flow
/// against `base_url`, persist the resulting access + refresh token to
/// `token_file`, and return the stored record.
pub async fn interactive_login(
    base_url: &str,
    token_file: &Path,
    open_browser: bool,
) -> Result<StoredAuth, String> {
    let base_url = normalize_base_url(base_url)?;
    let client = reqwest::Client::builder()
        .user_agent("korestra-mcp/0.1")
        .build()
        .map_err(|e| format!("http client: {e}"))?;

    let metadata = discover_metadata(&client, &base_url).await?;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|e| format!("failed to bind loopback callback listener: {e}"))?;
    let addr: SocketAddr = listener
        .local_addr()
        .map_err(|e| format!("local_addr: {e}"))?;
    let redirect_uri = format!("http://127.0.0.1:{}/callback", addr.port());

    let client_id = register_client(&client, &metadata, &redirect_uri).await?;
    let verifier = random_url_safe(32);
    let challenge = pkce_s256(&verifier);
    let state_param = random_url_safe(24);

    let (tx, rx) = oneshot::channel();
    let cb_state = Arc::new(CallbackState {
        expected_state: state_param.clone(),
        tx: Mutex::new(Some(tx)),
    });
    let app = Router::new()
        .route("/callback", get(handle_callback))
        .with_state(cb_state);
    let server_handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let mut auth_url = reqwest::Url::parse(&metadata.authorization_endpoint)
        .map_err(|e| format!("invalid authorization_endpoint: {e}"))?;
    auth_url
        .query_pairs_mut()
        .append_pair("response_type", "code")
        .append_pair("client_id", &client_id)
        .append_pair("redirect_uri", &redirect_uri)
        .append_pair("code_challenge", &challenge)
        .append_pair("code_challenge_method", "S256")
        .append_pair("scope", "mcp")
        .append_pair("state", &state_param);

    eprintln!("Open this URL in your browser to authorize korestra-mcp:");
    eprintln!("  {auth_url}");
    if open_browser {
        try_open_browser(auth_url.as_str());
    }

    let code = tokio::time::timeout(std::time::Duration::from_secs(300), rx)
        .await
        .map_err(|_| "timed out waiting for browser authorization (5 minutes)".to_string())?
        .map_err(|_| "callback server closed unexpectedly".to_string())??;
    server_handle.abort();

    let token_resp = exchange_code(
        &client,
        &metadata.token_endpoint,
        &client_id,
        &redirect_uri,
        &code,
        &verifier,
    )
    .await?;

    let refresh_token = token_resp
        .refresh_token
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "server did not return a refresh_token".to_string())?;
    let stored = StoredAuth {
        url: base_url.clone(),
        client_id,
        access_token: token_resp.access_token,
        refresh_token,
        expires_at: Utc::now() + Duration::seconds(token_resp.expires_in.max(60)),
        scope: token_resp.scope.unwrap_or_else(|| "mcp".into()),
        token_endpoint: metadata.token_endpoint,
        revocation_endpoint: metadata.revocation_endpoint,
    };

    let mut file = TokenStoreFile::load(token_file)?;
    file.put(stored.clone());
    file.save(token_file)?;
    Ok(stored)
}

/// Exchange an authorization code + PKCE verifier at `token_endpoint`.
pub async fn exchange_code(
    client: &reqwest::Client,
    token_endpoint: &str,
    client_id: &str,
    redirect_uri: &str,
    code: &str,
    code_verifier: &str,
) -> Result<TokenResponse, String> {
    let resp = client
        .post(token_endpoint)
        .header("Accept", "application/json")
        .form(&[
            ("grant_type", "authorization_code"),
            ("client_id", client_id),
            ("redirect_uri", redirect_uri),
            ("code", code),
            ("code_verifier", code_verifier),
        ])
        .send()
        .await
        .map_err(|e| format!("token exchange request failed: {e}"))?;
    let status = resp.status();
    let text = resp
        .text()
        .await
        .map_err(|e| format!("failed to read token response: {e}"))?;
    if !status.is_success() {
        return Err(format!(
            "token exchange failed (HTTP {}): {text}",
            status.as_u16()
        ));
    }
    serde_json::from_str(&text).map_err(|e| format!("invalid token response: {e}"))
}

/// Exchange a refresh token for a fresh access token + rotated refresh token.
pub async fn refresh_tokens(
    client: &reqwest::Client,
    auth: &StoredAuth,
) -> Result<StoredAuth, String> {
    let endpoint = if auth.token_endpoint.is_empty() {
        format!("{}/oauth/token", auth.url)
    } else {
        auth.token_endpoint.clone()
    };
    let resp = client
        .post(&endpoint)
        .header("Accept", "application/json")
        .form(&[
            ("grant_type", "refresh_token"),
            ("client_id", auth.client_id.as_str()),
            ("refresh_token", auth.refresh_token.as_str()),
        ])
        .send()
        .await
        .map_err(|e| format!("token refresh request failed: {e}"))?;
    let status = resp.status();
    let text = resp
        .text()
        .await
        .map_err(|e| format!("failed to read refresh response: {e}"))?;
    if !status.is_success() {
        return Err(format!(
            "token refresh failed (HTTP {}): {text}; run `korestra-mcp login --url {}` to sign in again",
            status.as_u16(),
            auth.url
        ));
    }
    let parsed: TokenResponse =
        serde_json::from_str(&text).map_err(|e| format!("invalid refresh response: {e}"))?;
    Ok(StoredAuth {
        url: auth.url.clone(),
        client_id: auth.client_id.clone(),
        access_token: parsed.access_token,
        refresh_token: parsed
            .refresh_token
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| auth.refresh_token.clone()),
        expires_at: Utc::now() + Duration::seconds(parsed.expires_in.max(60)),
        scope: parsed.scope.unwrap_or_else(|| auth.scope.clone()),
        token_endpoint: endpoint,
        revocation_endpoint: auth.revocation_endpoint.clone(),
    })
}

/// Revoke tokens on the server and remove the stored entry for `base_url`.
pub async fn logout(base_url: &str, token_file: &Path) -> Result<bool, String> {
    let base_url = normalize_base_url(base_url)?;
    let mut file = TokenStoreFile::load(token_file)?;
    let Some(auth) = file.remove(&base_url) else {
        return Ok(false);
    };
    let revoke_url = auth
        .revocation_endpoint
        .clone()
        .unwrap_or_else(|| format!("{base_url}/oauth/revoke"));
    if let Ok(client) = reqwest::Client::builder()
        .user_agent("korestra-mcp/0.1")
        .build()
    {
        let _ = client
            .post(&revoke_url)
            .form(&[
                ("token", auth.refresh_token.as_str()),
                ("client_id", auth.client_id.as_str()),
            ])
            .send()
            .await;
    }
    file.save(token_file)?;
    Ok(true)
}

/// Manages a live Bearer token for `HttpTransport`, either static or backed by
/// OAuth with automatic refresh-token rotation.
pub struct TokenManager {
    inner: TokenSource,
}

enum TokenSource {
    Static(String),
    OAuth(Box<OAuthState>),
}

struct OAuthState {
    base_url: String,
    token_file: PathBuf,
    client: reqwest::Client,
    cached: Mutex<StoredAuth>,
}

impl TokenManager {
    pub fn static_token(token: String) -> Result<Self, String> {
        let t = token.trim().to_string();
        if t.is_empty() {
            return Err("auth token must not be empty".into());
        }
        Ok(Self {
            inner: TokenSource::Static(t),
        })
    }

    pub fn from_store(
        base_url: &str,
        token_file: PathBuf,
        client: reqwest::Client,
    ) -> Result<Self, String> {
        let base_url = normalize_base_url(base_url)?;
        let store = TokenStoreFile::load(&token_file)?;
        let auth = store.get(&base_url).cloned().ok_or_else(|| {
            format!(
                "no auth token found for {base_url}. Run `korestra-mcp login --url {base_url}` \
                 or pass --token / KORESTRA_TOKEN"
            )
        })?;
        Ok(Self {
            inner: TokenSource::OAuth(Box::new(OAuthState {
                base_url,
                token_file,
                client,
                cached: Mutex::new(auth),
            })),
        })
    }

    pub fn can_refresh(&self) -> bool {
        matches!(self.inner, TokenSource::OAuth(_))
    }

    /// Return a currently valid access token, proactively refreshing if close to expiry.
    pub async fn bearer_token(&self) -> Result<String, String> {
        match &self.inner {
            TokenSource::Static(t) => Ok(t.clone()),
            TokenSource::OAuth(state) => {
                let OAuthState {
                    base_url,
                    token_file,
                    client,
                    cached,
                } = state.as_ref();
                let mut guard = cached.lock().await;
                if !guard.is_expiring() {
                    return Ok(guard.access_token.clone());
                }
                let next = refresh_tokens(client, &guard).await?;
                let mut file = TokenStoreFile::load(token_file).unwrap_or_default();
                file.put(next.clone());
                if let Err(e) = file.save(token_file) {
                    eprintln!("korestra-mcp: warning: could not persist refreshed token for {base_url}: {e}");
                }
                *guard = next.clone();
                Ok(next.access_token)
            }
        }
    }

    /// Force a refresh after a `401 Unauthorized` response, returning the new
    /// access token if OAuth refresh is configured.
    pub async fn force_refresh(&self) -> Result<Option<String>, String> {
        match &self.inner {
            TokenSource::Static(_) => Ok(None),
            TokenSource::OAuth(state) => {
                let OAuthState {
                    base_url,
                    token_file,
                    client,
                    cached,
                } = state.as_ref();
                let mut guard = cached.lock().await;
                let next = refresh_tokens(client, &guard).await?;
                let mut file = TokenStoreFile::load(token_file).unwrap_or_default();
                file.put(next.clone());
                if let Err(e) = file.save(token_file) {
                    eprintln!("korestra-mcp: warning: could not persist refreshed token for {base_url}: {e}");
                }
                *guard = next.clone();
                Ok(Some(next.access_token))
            }
        }
    }
}

fn try_open_browser(url: &str) {
    #[cfg(target_os = "macos")]
    let _ = std::process::Command::new("open").arg(url).spawn();
    #[cfg(target_os = "linux")]
    let _ = std::process::Command::new("xdg-open").arg(url).spawn();
    #[cfg(target_os = "windows")]
    let _ = std::process::Command::new("cmd")
        .args(["/C", "start", "", url])
        .spawn();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pkce_s256_matches_rfc_7636_test_vector() {
        // RFC 7636 Appendix B test vector.
        let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
        let expected = "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM";
        assert_eq!(pkce_s256(verifier), expected);
    }

    #[test]
    fn normalize_base_url_trims_and_validates() {
        assert_eq!(
            normalize_base_url("https://korestra.example.com///").unwrap(),
            "https://korestra.example.com"
        );
        assert!(normalize_base_url("ftp://example.com").is_err());
        assert!(normalize_base_url("not a url").is_err());
    }

    #[test]
    fn token_store_round_trips_with_0600_permissions() {
        let dir =
            std::env::temp_dir().join(format!("korestra-mcp-oauth-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("mcp-auth.json");

        let mut store = TokenStoreFile::default();
        store.put(StoredAuth {
            url: "https://korestra.example.com".into(),
            client_id: "c1".into(),
            access_token: "at_secret".into(),
            refresh_token: "rt_secret".into(),
            expires_at: Utc::now() + Duration::hours(1),
            scope: "mcp".into(),
            token_endpoint: "https://korestra.example.com/oauth/token".into(),
            revocation_endpoint: Some("https://korestra.example.com/oauth/revoke".into()),
        });
        store.save(&path).unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        let loaded = TokenStoreFile::load(&path).unwrap();
        let auth = loaded.get("https://korestra.example.com").unwrap();
        assert_eq!(auth.access_token, "at_secret");
        assert_eq!(auth.refresh_token, "rt_secret");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
