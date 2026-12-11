// SPDX-License-Identifier: Apache-2.0
//! Connector logins: with which credentials Korestra reads each connector.
//!
//! - Local mode: the owner's logins, one per connector for the install
//!   (V19 `connections`, V26/V47 sealed `connection_secrets`), set on the
//!   Connectors page or `korestra connector set`. The environment is never
//!   read for a login.
//! - Shared mode: inside a project scope the same names are answered by
//!   `settings::var` from the project's login or the asking person's
//!   (never the environment).
//! - Only Korestra's own read-only API clients read; there is no provider MCP
//!   server and no fallback between two ways in.
//! - Secrets are sealed with a key that is not in the database, and never in
//!   a response or a log; the OS keychain is not used (it prompted for a
//!   password).

use std::collections::{BTreeMap, HashMap};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::Json;
use korestra_domain::TenantId;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sqlx::PgPool;
use uuid::Uuid;

use crate::caller::{ApiError, Caller};
use crate::AppState;

/// The connectors an install signs in to (`connectors::CONNECTORS`).
pub const PROVIDERS: &[&str] = &[
    "github",
    "atlassian",
    "slack",
    "google_drive",
    "google_chat",
];

/// Where a value came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Origin {
    /// Set in Korestra (Connectors page, `korestra connector set`, a sign-in).
    Korestra,
    /// Shared mode: the project's or person's stored login.
    Env,
}

#[derive(Clone, PartialEq, Eq)]
pub struct Secret {
    pub value: String,
    pub origin: Origin,
}

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Secret({:?})", self.origin)
    }
}

/// Tokens from signing in with a platform (OAuth 2.0), sealed whole.
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct OAuthTokens {
    pub client_id: String,
    pub access_token: String,
    pub refresh_token: Option<String>,
    /// Unix seconds.
    pub expires_at: Option<i64>,
    pub token_endpoint: String,
    /// The app's secret, needed again to refresh. Sealed with the tokens,
    /// like them never shown.
    #[serde(default)]
    pub client_secret: Option<String>,
    /// What the sign-in found: the account (`account`), and for Atlassian
    /// the site (`site`) and its cloud id (`cloud_id`). Never a secret.
    #[serde(default)]
    pub extra: Value,
}

impl std::fmt::Debug for OAuthTokens {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "OAuthTokens(expires_at={:?})", self.expires_at)
    }
}

impl OAuthTokens {
    /// The account the sign-in is (`name` or email), for screens.
    pub fn account(&self) -> Option<&str> {
        self.extra["account"].as_str().filter(|s| !s.is_empty())
    }
}

/// A Google login: a sign-in, or a service account's key (optionally acting
/// as a Workspace user).
#[derive(Debug, Clone, Default)]
pub struct GoogleLogin {
    pub oauth: Option<OAuthTokens>,
    pub service_account: Option<Secret>,
    pub subject: Option<String>,
}

impl GoogleLogin {
    pub fn is_set(&self) -> bool {
        self.oauth.is_some() || self.service_account.is_some()
    }
}

/// Everything Korestra knows about reaching the connectors, for one install
/// (local) or one project / person (shared).
#[derive(Debug, Clone, Default)]
pub struct Resolved {
    pub github_token: Option<Secret>,
    pub github_oauth: Option<OAuthTokens>,
    pub atlassian_site: Option<(String, Origin)>,
    pub atlassian_email: Option<(String, Origin)>,
    pub atlassian_token: Option<Secret>,
    pub atlassian_oauth: Option<OAuthTokens>,
    pub slack_user_token: Option<Secret>,
    pub slack_bot_token: Option<Secret>,
    pub slack_oauth: Option<OAuthTokens>,
    /// Values of the login fields another program adds
    /// ([`crate::connectors::MoreLogin`]), by canonical name.
    pub more: BTreeMap<String, Secret>,
    pub google_drive: GoogleLogin,
    pub google_chat: GoogleLogin,
    /// Local mode: the owner's own OAuth apps set on the Connectors page,
    /// by platform: `(client id, client secret)`.
    pub apps: BTreeMap<String, (String, Option<String>)>,
    /// Secrets named for a login that could not be used, and why.
    pub missing: BTreeMap<(String, String), String>,
    /// Sign-ins that expired and could not be renewed, by connector, and
    /// why ([`resolved_fresh`]): no login now, and not "not connected".
    pub expired: BTreeMap<String, String>,
}

/// How Korestra reaches a site's Jira and Confluence: an API token, or a
/// sign-in through Atlassian's REST gateway
/// (`https://api.atlassian.com/ex/{jira|confluence}/{cloudid}`).
#[derive(Clone)]
pub enum AtlassianAccess {
    Basic {
        site: String,
        email: String,
        token: String,
    },
    Bearer {
        site: String,
        cloud_id: String,
        token: String,
    },
}

impl std::fmt::Debug for AtlassianAccess {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AtlassianAccess::Basic { site, .. } => write!(f, "Basic({site})"),
            AtlassianAccess::Bearer { site, .. } => write!(f, "Bearer({site})"),
        }
    }
}

/// Atlassian's REST gateway for a sign-in (`AtlassianAccess::Bearer`).
pub const ATLASSIAN_GATEWAY: &str = "https://api.atlassian.com/ex";

impl AtlassianAccess {
    /// The site's own address (`https://acme.atlassian.net`), for links.
    pub fn site(&self) -> &str {
        match self {
            AtlassianAccess::Basic { site, .. } | AtlassianAccess::Bearer { site, .. } => site,
        }
    }

    fn transport(
        &self,
        product: &str,
    ) -> Result<korestra_connector_http::ReqwestTransport, korestra_connector_http::TransportError>
    {
        let guarded =
            !crate::settings::from_environment() && !crate::settings::private_addresses_allowed();
        match self {
            AtlassianAccess::Basic { site, email, token } => {
                if guarded {
                    Ok(
                        korestra_connector_http::ReqwestTransport::with_dns_resolver(
                            korestra_exec::web::guarded_resolver(false),
                        )?
                        .with_base(site_url(site))
                        .with_header("Accept", "application/json")
                        .with_basic(email.clone(), token.clone()),
                    )
                } else {
                    match product {
                        "jira" => korestra_connector_jira::jira_transport(site, email, token),
                        _ => {
                            korestra_connector_confluence::confluence_transport(site, email, token)
                        }
                    }
                }
            }
            AtlassianAccess::Bearer {
                cloud_id, token, ..
            } => {
                let custom = korestra_domain::environment::var("KORESTRA_ATLASSIAN_GATEWAY")
                    .ok()
                    .filter(|b| !b.trim().is_empty());
                let base = custom
                    .clone()
                    .unwrap_or_else(|| ATLASSIAN_GATEWAY.to_string());
                let transport = if guarded && custom.is_none() {
                    korestra_connector_http::ReqwestTransport::with_dns_resolver(
                        korestra_exec::web::guarded_resolver(false),
                    )?
                } else {
                    korestra_connector_http::ReqwestTransport::new()?
                };
                Ok(transport
                    .with_base(format!(
                        "{}/{product}/{cloud_id}",
                        base.trim_end_matches('/')
                    ))
                    .with_header("Accept", "application/json")
                    .with_bearer(token.clone()))
            }
        }
    }

    pub fn jira_transport(
        &self,
    ) -> Result<korestra_connector_http::ReqwestTransport, korestra_connector_http::TransportError>
    {
        self.transport("jira")
    }

    pub fn confluence_transport(
        &self,
    ) -> Result<korestra_connector_http::ReqwestTransport, korestra_connector_http::TransportError>
    {
        self.transport("confluence")
    }
}

/// Where people sign in, a login's site on the server's own network is not
/// read unless the server's operator allows it. This checks the site's
/// literal address; a name is resolved and checked when the login is saved
/// and when it is tested ([`crate::connectors::check_site`]).
pub fn site_allowed(site: &str) -> bool {
    if crate::settings::from_environment() || crate::settings::private_addresses_allowed() {
        return true;
    }
    let Ok(url) = reqwest::Url::parse(&site_url(site)) else {
        return false;
    };
    let Some(host) = url.host_str() else {
        return false;
    };
    let host = host.trim_start_matches('[').trim_end_matches(']');
    match host.parse::<std::net::IpAddr>() {
        Ok(ip) => korestra_exec::web::allowed(ip, false),
        Err(_) => {
            let host = host.to_ascii_lowercase();
            host != "localhost" && !host.ends_with(".localhost")
        }
    }
}

/// A site written any way (`acme.atlassian.net`, `https://acme…/`) as a URL.
pub fn site_url(site: &str) -> String {
    let s = site.trim().trim_end_matches('/');
    if s.starts_with("http") {
        s.to_string()
    } else {
        format!("https://{s}")
    }
}

impl Resolved {
    /// The person's Slack APP token: from Sign in with Slack when there is
    /// one, else a pasted `xoxp-…`. A browser
    /// session is not one.
    pub fn slack_person_token(&self) -> Option<String> {
        self.slack_oauth
            .as_ref()
            .map(|o| o.access_token.clone())
            .or_else(|| self.slack_user_token.as_ref().map(|t| t.value.clone()))
    }

    /// How Korestra reads Slack as a person: an app token (above), else what
    /// login fields another program added say.
    pub fn slack_person(&self) -> Option<SlackPerson> {
        if let Some(token) = self.slack_person_token() {
            return Some(SlackPerson {
                token,
                headers: Vec::new(),
            });
        }
        self.more_slack_person().map(|(_, p)| p)
    }

    /// Slack as a person through login fields another program added, and
    /// how the login page names it.
    pub fn more_slack_person(&self) -> Option<(&'static str, SlackPerson)> {
        crate::connectors::more_logins()
            .into_iter()
            .filter(|m| m.connector == "slack")
            .find_map(|m| Some((m.how, (m.slack_person?)(self)?)))
    }

    /// The GitHub token: a sign-in's, else a pasted one.
    pub fn github(&self) -> Option<String> {
        self.github_oauth
            .as_ref()
            .map(|o| o.access_token.clone())
            .or_else(|| self.github_token.as_ref().map(|t| t.value.clone()))
    }

    /// The Atlassian site as a URL (`https://x.atlassian.net`).
    pub fn atlassian_site_url(&self) -> Option<String> {
        if let Some(site) = self
            .atlassian_oauth
            .as_ref()
            .and_then(|o| o.extra["site"].as_str())
            .filter(|s| !s.is_empty())
        {
            return Some(site_url(site));
        }
        self.atlassian_site.as_ref().map(|(s, _)| site_url(s))
    }

    /// How to reach Jira and Confluence: a sign-in through Atlassian's
    /// gateway, else the site, email and API token.
    pub fn atlassian(&self) -> Option<AtlassianAccess> {
        if let Some(o) = &self.atlassian_oauth {
            if let (Some(cloud_id), Some(site)) = (
                o.extra["cloud_id"].as_str().filter(|s| !s.is_empty()),
                o.extra["site"].as_str().filter(|s| !s.is_empty()),
            ) {
                return Some(AtlassianAccess::Bearer {
                    site: site_url(site),
                    cloud_id: cloud_id.to_string(),
                    token: o.access_token.clone(),
                });
            }
        }
        Some(AtlassianAccess::Basic {
            site: self
                .atlassian_site
                .as_ref()
                .filter(|(s, _)| site_allowed(s))
                .map(|(s, _)| site_url(s))?,
            email: self.atlassian_email.as_ref()?.0.clone(),
            token: self.atlassian_token.as_ref()?.value.clone(),
        })
    }

    /// Whether a connector has a login Korestra can read with.
    pub fn connected(&self, connector: &str) -> bool {
        match connector {
            "github" => self.github().is_some(),
            "atlassian" => self.atlassian().is_some(),
            "slack" => self.slack_person().is_some() || self.slack_bot_token.is_some(),
            "google_drive" => self.google_drive.is_set(),
            "google_chat" => self.google_chat.is_set(),
            _ => false,
        }
    }

    /// The OAuth tokens of a connector's sign-in, when there is one.
    pub fn oauth(&self, connector: &str) -> Option<&OAuthTokens> {
        match connector {
            "github" => self.github_oauth.as_ref(),
            "atlassian" => self.atlassian_oauth.as_ref(),
            "slack" => self.slack_oauth.as_ref(),
            "google_drive" => self.google_drive.oauth.as_ref(),
            "google_chat" => self.google_chat.oauth.as_ref(),
            _ => None,
        }
    }

    fn oauth_mut(&mut self, connector: &str) -> Option<&mut OAuthTokens> {
        match connector {
            "github" => self.github_oauth.as_mut(),
            "atlassian" => self.atlassian_oauth.as_mut(),
            "slack" => self.slack_oauth.as_mut(),
            "google_drive" => self.google_drive.oauth.as_mut(),
            "google_chat" => self.google_chat.oauth.as_mut(),
            _ => None,
        }
    }

    /// The Google login of a connector.
    pub fn google(&self, connector: &str) -> Option<&GoogleLogin> {
        match connector {
            "google_drive" => Some(&self.google_drive),
            "google_chat" => Some(&self.google_chat),
            _ => None,
        }
    }
}

/// A credential that reads Slack as a person: a bearer token, and the
/// headers sent beside it.
#[derive(Clone, PartialEq, Eq)]
pub struct SlackPerson {
    pub token: String,
    /// More headers each call carries (never logged).
    pub headers: Vec<(&'static str, String)>,
}

impl std::fmt::Debug for SlackPerson {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "SlackPerson(headers={})", self.headers.len())
    }
}

impl SlackPerson {
    /// The Web API transport for this credential (on `SLACK_URL` when set).
    pub fn transport(
        &self,
    ) -> Result<korestra_connector_http::ReqwestTransport, korestra_connector_http::TransportError>
    {
        let base = korestra_domain::environment::var("SLACK_URL")
            .ok()
            .filter(|b| !b.trim().is_empty())
            .unwrap_or_else(|| korestra_connector_slack::SLACK_API_BASE.to_string());
        let mut transport = korestra_connector_slack::slack_transport_at(&base, &self.token)?;
        for (name, value) in &self.headers {
            transport = transport.with_header(*name, value.clone());
        }
        Ok(transport)
    }
}

// ---------------------------------------------------------------------------
// Secret storage: sealed in the database
// ---------------------------------------------------------------------------

/// Korestra's secrets key: an in-memory key (tests), `KORESTRA_SECRETS_KEY`, or a
/// random key in `<data dir>/secrets.key`. Never in the database.
static MEMORY_KEY: OnceLock<[u8; 32]> = OnceLock::new();
static DATA_DIR: OnceLock<std::path::PathBuf> = OnceLock::new();
/// The key file read last, and its key.
type KeyFile = Option<(std::path::PathBuf, [u8; 32])>;
static FILE_KEY: OnceLock<Mutex<KeyFile>> = OnceLock::new();

/// Seal with a key held in memory for this process (tests). Call before
/// anything else touches a connection.
pub fn use_memory_secrets() {
    let _ = MEMORY_KEY.get_or_init(|| {
        let mut k = [0u8; 32];
        use rand::RngCore;
        rand::rng().fill_bytes(&mut k);
        k
    });
}

/// Where the secrets key file lives: this data directory.
pub fn register_data_dir(dir: &std::path::Path) {
    let _ = DATA_DIR.set(dir.to_path_buf());
}

/// The key file Korestra uses when `KORESTRA_SECRETS_KEY` is not set.
pub fn secrets_key_path() -> std::path::PathBuf {
    DATA_DIR
        .get()
        .cloned()
        .or_else(|| {
            korestra_domain::environment::var("KORESTRA_DATA")
                .ok()
                .map(std::path::PathBuf::from)
        })
        .unwrap_or_else(korestra_domain::environment::default_data_dir)
        .join("secrets.key")
}

/// Read the key file, creating it (random, 0600) when `create` and absent.
pub fn key_from_file(path: &std::path::Path, create: bool) -> Result<[u8; 32], String> {
    match std::fs::read_to_string(path) {
        Ok(text) => {
            let bytes = hex::decode(text.trim()).map_err(|_| {
                format!(
                    "{} is not a {product_name} secrets key",
                    path.display(),
                    product_name = korestra_domain::PRODUCT
                )
            })?;
            <[u8; 32]>::try_from(bytes.as_slice()).map_err(|_| {
                format!(
                    "{} is not a {product_name} secrets key",
                    path.display(),
                    product_name = korestra_domain::PRODUCT
                )
            })
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && create => {
            let mut k = [0u8; 32];
            use rand::RngCore;
            rand::rng().fill_bytes(&mut k);
            if let Some(dir) = path.parent() {
                std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
            }
            use std::io::Write;
            let mut opts = std::fs::OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            match opts.open(path) {
                Ok(mut f) => {
                    f.write_all(hex::encode(k).as_bytes())
                        .map_err(|e| e.to_string())?;
                    Ok(k)
                }
                // Another process made it first: use theirs.
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    key_from_file(path, false)
                }
                Err(e) => Err(format!("cannot create {}: {e}", path.display())),
            }
        }
        Err(e) => Err(format!("cannot read {}: {e}", path.display())),
    }
}

/// The secrets key; `create` makes the key file when there is none (a
/// write), a read does not.
pub fn secrets_key(create: bool) -> Result<[u8; 32], String> {
    secrets_key_at(&secrets_key_path(), create)
}

/// The secrets key for an explicit data directory (e.g. CLI `--data-dir`).
pub fn secrets_key_in(data_dir: &std::path::Path, create: bool) -> Result<[u8; 32], String> {
    secrets_key_at(&data_dir.join("secrets.key"), create)
}

fn secrets_key_at(path: &std::path::Path, create: bool) -> Result<[u8; 32], String> {
    if let Some(k) = MEMORY_KEY.get() {
        return Ok(*k);
    }
    if let Some(v) = env("KORESTRA_SECRETS_KEY") {
        if v.trim().len() < 32 {
            return Err("KORESTRA_SECRETS_KEY must be at least 32 characters".into());
        }
        use sha2::Digest;
        return Ok(sha2::Sha256::digest(v.trim().as_bytes()).into());
    }
    let cell = FILE_KEY.get_or_init(|| Mutex::new(None));
    let mut cached = cell.lock().map_err(|e| e.to_string())?;
    if let Some((p, k)) = cached.as_ref() {
        if p == path {
            return Ok(*k);
        }
    }
    let k = key_from_file(path, create)?;
    *cached = Some((path.to_path_buf(), k));
    Ok(k)
}

/// Where credentials are kept, for the health check. Never touches the OS
/// keychain.
pub fn credentials_health() -> Value {
    let (status, detail) = if MEMORY_KEY.get().is_some() {
        (
            "ok",
            "sealed in the database with a key held in memory (tests)".to_string(),
        )
    } else if env("KORESTRA_SECRETS_KEY").is_some() {
        (
            "ok",
            "sealed in the database with KORESTRA_SECRETS_KEY".to_string(),
        )
    } else {
        let path = secrets_key_path();
        match key_from_file(&path, false) {
            Ok(_) => (
                "ok",
                format!("sealed in the database with the key {}", path.display()),
            ),
            Err(_) if !path.exists() => (
                "ok",
                format!(
                    "sealed in the database; the key {} is made when a token is first set",
                    path.display()
                ),
            ),
            Err(e) => ("degraded", e),
        }
    };
    json!({"status": status, "kind": "database-sealed", "detail": detail})
}

fn sealing_key(key: &[u8; 32], tenant: Uuid) -> chacha20poly1305::Key {
    use hmac::Mac;
    let mut mac = <hmac::Hmac<sha2::Sha256> as hmac::Mac>::new_from_slice(key)
        .expect("hmac accepts any key length");
    mac.update(format!("{}-connection-secret-v1:", korestra_domain::stored::label()).as_bytes());
    mac.update(tenant.as_bytes());
    let bytes = mac.finalize().into_bytes();
    let mut k = chacha20poly1305::Key::default();
    k.copy_from_slice(&bytes);
    k
}

/// Seal a value for one tenant, provider and field: nonce || ciphertext.
pub fn seal_with(
    key: &[u8; 32],
    tenant: Uuid,
    provider: &str,
    field: &str,
    value: &str,
) -> Result<Vec<u8>, String> {
    use chacha20poly1305::aead::{Aead, KeyInit};
    let cipher = chacha20poly1305::ChaCha20Poly1305::new(&sealing_key(key, tenant));
    let mut nonce_bytes = [0u8; 12];
    {
        use rand::RngCore;
        rand::rng().fill_bytes(&mut nonce_bytes);
    }
    let nonce = chacha20poly1305::Nonce::from(nonce_bytes);
    let aad = format!(
        "{tenant}:{provider}:{}",
        korestra_domain::stored::sealed_name(field)
    );
    let sealed = cipher
        .encrypt(
            &nonce,
            chacha20poly1305::aead::Payload {
                msg: value.as_bytes(),
                aad: aad.as_bytes(),
            },
        )
        .map_err(|_| "sealing failed".to_string())?;
    let mut out = nonce_bytes.to_vec();
    out.extend_from_slice(&sealed);
    Ok(out)
}

/// Open a sealed value; `None` when it does not open (another key, another
/// row, damaged).
pub fn open_with(
    key: &[u8; 32],
    tenant: Uuid,
    provider: &str,
    field: &str,
    sealed: &[u8],
) -> Option<String> {
    use chacha20poly1305::aead::{Aead, KeyInit};
    if sealed.len() < 12 {
        return None;
    }
    let (nonce, body) = sealed.split_at(12);
    let mut nonce_bytes = [0u8; 12];
    nonce_bytes.copy_from_slice(nonce);
    let cipher = chacha20poly1305::ChaCha20Poly1305::new(&sealing_key(key, tenant));
    let aad = format!(
        "{tenant}:{provider}:{}",
        korestra_domain::stored::sealed_name(field)
    );
    cipher
        .decrypt(
            &chacha20poly1305::Nonce::from(nonce_bytes),
            chacha20poly1305::aead::Payload {
                msg: body,
                aad: aad.as_bytes(),
            },
        )
        .ok()
        .and_then(|v| String::from_utf8(v).ok())
}

/// Store (`Some`) or remove (`None`) one secret value.
pub async fn put_secret(
    pool: &PgPool,
    tenant: Uuid,
    provider: &str,
    field: &str,
    value: Option<&str>,
) -> Result<(), String> {
    match value {
        Some(v) => {
            let sealed = seal_with(&secrets_key(true)?, tenant, provider, field, v)?;
            sqlx::query(
                "INSERT INTO connection_secrets (tenant_id, provider, field, sealed, updated_at)
                 VALUES ($1, $2, $3, $4, NOW())
                 ON CONFLICT (tenant_id, provider, field)
                 DO UPDATE SET sealed = EXCLUDED.sealed, updated_at = NOW()",
            )
            .bind(tenant)
            .bind(provider)
            .bind(field)
            .bind(sealed)
            .execute(pool)
            .await
            .map_err(|e| e.to_string())?;
        }
        None => {
            sqlx::query(
                "DELETE FROM connection_secrets
                  WHERE tenant_id = $1 AND provider = $2 AND field = $3",
            )
            .bind(tenant)
            .bind(provider)
            .bind(field)
            .execute(pool)
            .await
            .map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

/// Every sealed value of a tenant, opened: `Ok(value)`, or `Err(why)` when
/// it does not open.
async fn stored_secrets(
    pool: &PgPool,
    tenant: Uuid,
) -> Result<HashMap<(String, String), Result<String, String>>, String> {
    let rows: Vec<(String, String, Vec<u8>)> = sqlx::query_as(
        "SELECT provider, field, sealed FROM connection_secrets WHERE tenant_id = $1",
    )
    .bind(tenant)
    .fetch_all(pool)
    .await
    .map_err(|e| e.to_string())?;
    if rows.is_empty() {
        return Ok(HashMap::new());
    }
    let key = secrets_key(false);
    Ok(rows
        .into_iter()
        .map(|(p, f, sealed)| {
            let opened = match &key {
                Ok(k) => open_with(k, tenant, &p, &f, &sealed).ok_or_else(|| {
                    format!(
                        "stored, but it cannot be opened with this machine's secrets key ({}) — \
                         set it again, or copy the secrets.key it was set with",
                        secrets_key_path().display()
                    )
                }),
                Err(e) => Err(format!("stored, but the secrets key cannot be read: {e}")),
            };
            ((p, f), opened)
        })
        .collect())
}

fn account(tenant: Uuid, provider: &str, field: &str) -> String {
    format!("connection:{tenant}:{provider}:{field}")
}

/// The secret fields an install's login of a connector has.
pub fn secret_fields(provider: &str) -> &'static [&'static str] {
    match provider {
        "github" => &["token", "oauth", "client_secret"],
        "atlassian" => &["token", "oauth", "client_secret"],
        "slack" => &["user_token", "bot_token", "client_secret", "oauth"],
        "google_drive" => &["oauth", "service_account", "client_secret"],
        "google_chat" => &["oauth", "service_account"],
        _ => &[],
    }
}

/// Where a canonical credential name is kept in an install's login:
/// `(connector, field, sealed)`; a plain field lives in the row's settings.
pub fn install_field(canonical: &str) -> Option<(&'static str, &'static str, bool)> {
    Some(match canonical {
        "GITHUB_TOKEN" => ("github", "token", true),
        "GITHUB_OAUTH" => ("github", "oauth", true),
        "ATLASSIAN_SITE" => ("atlassian", "site", false),
        "ATLASSIAN_EMAIL" => ("atlassian", "email", false),
        "ATLASSIAN_TOKEN" => ("atlassian", "token", true),
        "ATLASSIAN_OAUTH" => ("atlassian", "oauth", true),
        "SLACK_BOT_TOKEN" => ("slack", "bot_token", true),
        "SLACK_TEAM_ID" => ("slack", "team_id", false),
        "SLACK_USER_TOKEN" => ("slack", "user_token", true),
        "SLACK_OAUTH" => ("slack", "oauth", true),
        "GOOGLE_DRIVE_OAUTH" => ("google_drive", "oauth", true),
        "GOOGLE_DRIVE_SERVICE_ACCOUNT" => ("google_drive", "service_account", true),
        "GOOGLE_DRIVE_SUBJECT" => ("google_drive", "subject", false),
        "GOOGLE_CHAT_OAUTH" => ("google_chat", "oauth", true),
        "GOOGLE_CHAT_SERVICE_ACCOUNT" => ("google_chat", "service_account", true),
        "GOOGLE_CHAT_SUBJECT" => ("google_chat", "subject", false),
        other => {
            return crate::connectors::more_logins().into_iter().find_map(|m| {
                m.install
                    .iter()
                    .find(|(name, _, _)| *name == other)
                    .map(|(_, field, sealed)| (m.connector, *field, *sealed))
            })
        }
    })
}

/// The install row that keeps a platform's own OAuth app (local mode).
pub fn app_row(platform: &str) -> Option<&'static str> {
    Some(match platform {
        "github" => "github",
        "atlassian" => "atlassian",
        "slack" => "slack",
        "google" => "google_drive",
        _ => return None,
    })
}

// ---------------------------------------------------------------------------
// Resolution and cache
// ---------------------------------------------------------------------------

static POOL: OnceLock<PgPool> = OnceLock::new();
type Cache = Mutex<HashMap<Uuid, (Instant, Resolved)>>;
static CACHE: OnceLock<Cache> = OnceLock::new();
const FRESH_FOR: Duration = Duration::from_secs(30);

fn cache() -> &'static Cache {
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Let connectors and chat read logins from this database.
pub fn register_pool(pool: PgPool) {
    let _ = POOL.set(pool);
}

/// The database registered for logins, if any.
pub fn registered_pool() -> Option<&'static PgPool> {
    POOL.get()
}

/// Forget what is cached for a tenant (after a change).
pub fn invalidate(tenant: Uuid) {
    if let Ok(mut c) = cache().lock() {
        c.remove(&tenant);
    }
}

fn env(key: &str) -> Option<String> {
    crate::settings::var(key)
}

fn env_secret(key: &str) -> Option<Secret> {
    env(key).map(|value| Secret {
        value,
        origin: Origin::Env,
    })
}

fn env_oauth(key: &str) -> Option<OAuthTokens> {
    env(key).and_then(|v| serde_json::from_str(&v).ok())
}

/// Logins as `settings::var` answers them: inside a shared-mode project
/// scope the project's login or the asking person's, per connector; nothing
/// without sign-in, where [`load`] reads the install's logins.
pub fn from_env() -> Resolved {
    Resolved {
        github_token: env_secret("GITHUB_TOKEN"),
        github_oauth: env_oauth("GITHUB_OAUTH"),
        atlassian_site: env("ATLASSIAN_SITE").map(|s| (s, Origin::Env)),
        atlassian_email: env("ATLASSIAN_EMAIL").map(|s| (s, Origin::Env)),
        atlassian_token: env_secret("ATLASSIAN_TOKEN"),
        atlassian_oauth: env_oauth("ATLASSIAN_OAUTH"),
        slack_user_token: env_secret("SLACK_USER_TOKEN"),
        slack_bot_token: env_secret("SLACK_BOT_TOKEN"),
        slack_oauth: env_oauth("SLACK_OAUTH"),
        more: crate::connectors::more_logins()
            .iter()
            .flat_map(|m| m.names.iter())
            .filter_map(|n| env_secret(n.canonical).map(|v| (n.canonical.to_string(), v)))
            .collect(),
        google_drive: GoogleLogin {
            oauth: env_oauth("GOOGLE_DRIVE_OAUTH"),
            service_account: env_secret("GOOGLE_DRIVE_SERVICE_ACCOUNT"),
            subject: env("GOOGLE_DRIVE_SUBJECT"),
        },
        google_chat: GoogleLogin {
            oauth: env_oauth("GOOGLE_CHAT_OAUTH"),
            service_account: env_secret("GOOGLE_CHAT_SERVICE_ACCOUNT"),
            subject: env("GOOGLE_CHAT_SUBJECT"),
        },
        apps: BTreeMap::new(),
        missing: BTreeMap::new(),
        expired: BTreeMap::new(),
    }
}

/// The stored login rows of a tenant: `(connector, settings, secret names)`.
pub async fn rows(
    pool: &PgPool,
    tenant: Uuid,
) -> Result<Vec<(String, Value, Vec<String>)>, sqlx::Error> {
    sqlx::query_as("SELECT provider, settings, secrets FROM connections WHERE tenant_id = $1")
        .bind(tenant)
        .fetch_all(pool)
        .await
}

/// Load an install's logins: database settings and sealed secrets.
pub async fn load(pool: &PgPool, tenant: Uuid) -> Result<Resolved, String> {
    let rows = rows(pool, tenant).await.map_err(|e| e.to_string())?;
    let mut r = from_env();
    // Sealed in the database; the OS keychain is never read here.
    let stored = stored_secrets(pool, tenant).await?;
    let mut found: HashMap<(String, String), String> = HashMap::new();
    for ((p, f), v) in stored {
        match v {
            Ok(v) => {
                found.insert((p, f), v);
            }
            Err(why) => {
                r.missing.insert((p, f), why);
            }
        }
    }
    for (p, _, names) in &rows {
        for f in names {
            let k = (p.clone(), f.clone());
            if !found.contains_key(&k) && !r.missing.contains_key(&k) {
                r.missing.insert(
                    k,
                    concat!(
                        "kept in the OS keychain by an earlier ",
                        korestra_domain::product!(),
                        ", which is no longer read — set it \
                     again, or move it once with `korestra connector import-keychain`"
                    )
                    .into(),
                );
            }
        }
    }
    let korestra = |p: &str, f: &str| {
        found.get(&(p.to_string(), f.to_string())).map(|v| Secret {
            value: v.clone(),
            origin: Origin::Korestra,
        })
    };
    let oauth = |p: &str| korestra(p, "oauth").and_then(|s| serde_json::from_str(&s.value).ok());
    let text = |settings: &Value, k: &str| {
        settings[k]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from)
    };
    // What another program's login fields keep in an installation's rows.
    for m in crate::connectors::more_logins() {
        for (name, field, _) in m.install {
            if let Some(v) = korestra(m.connector, field) {
                r.more.insert(name.to_string(), v);
            }
        }
    }
    for (provider, settings, _) in &rows {
        if let Some(platform) = crate::connectors::CONNECTORS
            .iter()
            .filter_map(|c| c.oauth)
            .map(|o| o.platform)
            .find(|pl| app_row(pl) == Some(provider.as_str()))
        {
            if let Some(id) = text(settings, "client_id") {
                r.apps.insert(
                    platform.to_string(),
                    (id, korestra(provider, "client_secret").map(|s| s.value)),
                );
            }
        }
        match provider.as_str() {
            "github" => {
                if let Some(s) = korestra("github", "token") {
                    r.github_token = Some(s);
                }
                if let Some(o) = oauth("github") {
                    r.github_oauth = Some(o);
                }
            }
            "atlassian" => {
                if let Some(site) = text(settings, "site") {
                    r.atlassian_site = Some((site, Origin::Korestra));
                }
                if let Some(email) = text(settings, "email") {
                    r.atlassian_email = Some((email, Origin::Korestra));
                }
                if let Some(s) = korestra("atlassian", "token") {
                    r.atlassian_token = Some(s);
                }
                if let Some(o) = oauth("atlassian") {
                    r.atlassian_oauth = Some(o);
                }
            }
            "slack" => {
                if let Some(s) = korestra("slack", "user_token") {
                    r.slack_user_token = Some(s);
                }
                if let Some(s) = korestra("slack", "bot_token") {
                    r.slack_bot_token = Some(s);
                }
                if let Some(o) = oauth("slack") {
                    r.slack_oauth = Some(o);
                }
            }
            "google_drive" | "google_chat" => {
                let login = if provider == "google_drive" {
                    &mut r.google_drive
                } else {
                    &mut r.google_chat
                };
                if let Some(o) = oauth(provider) {
                    login.oauth = Some(o);
                }
                if let Some(s) = korestra(provider, "service_account") {
                    login.service_account = Some(s);
                }
                if let Some(s) = text(settings, "subject") {
                    login.subject = Some(s);
                }
            }
            _ => {}
        }
    }
    Ok(r)
}

/// A tenant's logins, cached for a few seconds. Without a registered
/// database (tests, commands that have none) there are none.
/// Inside a shared-mode project scope: that project's or person's logins.
pub async fn resolved(tenant: TenantId) -> Resolved {
    let t = *tenant.as_uuid();
    if crate::settings::in_project_scope() {
        return from_env();
    }
    if let Some(r) = cached(t) {
        return r;
    }
    let Some(pool) = POOL.get() else {
        return from_env();
    };
    match load(pool, t).await {
        Ok(r) => {
            if let Ok(mut c) = cache().lock() {
                c.insert(t, (Instant::now(), r.clone()));
            }
            r
        }
        Err(e) => {
            eprintln!("connector logins: could not be read ({e})");
            from_env()
        }
    }
}

/// [`resolved`] with every sign-in's access token fresh: one about to
/// expire is refreshed first, and the refreshed tokens stored where they
/// came from.
pub async fn resolved_fresh(tenant: TenantId) -> Resolved {
    let r = resolved(tenant).await;
    freshen(r, tenant).await
}

/// `r` with each sign-in's access token usable: refreshed where it expired;
/// one that cannot be renewed is no login, and [`Resolved::expired`] says
/// why.
pub async fn freshen(mut r: Resolved, tenant: TenantId) -> Resolved {
    for c in crate::connectors::CONNECTORS {
        let Some(tokens) = r.oauth(c.id).cloned() else {
            continue;
        };
        match crate::connector_oauth::fresh_or_why(tenant, c.id, tokens).await {
            Ok(fresh) => {
                if let Some(slot) = r.oauth_mut(c.id) {
                    *slot = fresh;
                }
            }
            Err(why) => {
                r.expired.insert(c.id.to_string(), why);
                // A sign-in that can no longer be refreshed is no login.
                match c.id {
                    "github" => r.github_oauth = None,
                    "atlassian" => r.atlassian_oauth = None,
                    "slack" => r.slack_oauth = None,
                    "google_drive" => r.google_drive.oauth = None,
                    "google_chat" => r.google_chat.oauth = None,
                    _ => {}
                }
            }
        }
    }
    r
}

fn cached(tenant: Uuid) -> Option<Resolved> {
    let c = cache().lock().ok()?;
    let (at, r) = c.get(&tenant)?;
    (at.elapsed() < FRESH_FOR).then(|| r.clone())
}

fn last_cached(tenant: Uuid) -> Option<Resolved> {
    let c = cache().lock().ok()?;
    c.get(&tenant).map(|(_, r)| r.clone())
}

/// The Atlassian site known to this process (a local install has one
/// organization), for building links.
pub fn atlassian_site_hint() -> Option<String> {
    if crate::settings::in_project_scope() {
        return from_env().atlassian_site_url();
    }
    let from_cache = cache()
        .lock()
        .ok()
        .and_then(|c| c.values().find_map(|(_, r)| r.atlassian_site_url()));
    from_cache.or_else(|| from_env().atlassian_site_url())
}

/// The cached view (for synchronous callers).
/// Falls back to the last resolved logins for this tenant even after `FRESH_FOR`
/// so live tools do not drop mid-run while async `resolved_fresh` handles refreshes.
pub fn resolved_now(tenant: TenantId) -> Resolved {
    if crate::settings::in_project_scope() {
        return from_env();
    }
    last_cached(*tenant.as_uuid()).unwrap_or_else(from_env)
}

/// A person's Slack APP token, fresh: Sign in with Slack (refreshed), else
/// a pasted `xoxp-…`.
pub async fn slack_person_token(tenant: TenantId) -> Option<String> {
    resolved_fresh(tenant).await.slack_person_token()
}

/// How to read Slack as a person, fresh: an app token (above), else the
/// browser session pair.
pub async fn slack_person(tenant: TenantId) -> Option<SlackPerson> {
    resolved_fresh(tenant).await.slack_person()
}

// ---------------------------------------------------------------------------
// An install's logins (local mode): change, remove, move from the keychain
// ---------------------------------------------------------------------------

pub(crate) fn bad_request(msg: &str) -> ApiError {
    (StatusCode::BAD_REQUEST, Json(json!({"error": msg})))
}

/// A 500 response; logs the underlying message and avoids leaking internal error text.
pub fn internal(msg: String) -> ApiError {
    crate::caller::internal_error("internal", msg)
}

/// The database, or a 500 where there is none.
pub fn pool(state: &AppState) -> Result<&PgPool, ApiError> {
    state.pg.as_ref().ok_or_else(|| {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error": "no database configured"})),
        )
    })
}

/// Local mode only: the one person at this machine owns the install's
/// logins. Shared mode keeps logins per project and per person.
pub(crate) async fn require_owner(state: &AppState, caller: &Caller) -> Result<Uuid, ApiError> {
    if state.shared.is_some() {
        return Err((
            StatusCode::NOT_FOUND,
            Json(json!({
                "error": crate::texts::text(
                    "connections.team-logins",
                    "in shared mode a connector's login belongs to a project (Project settings → \
                     Connectors)"
                )
            })),
        ));
    }
    state
        .authorize(
            caller,
            None,
            korestra_domain::authz::Action::ReadProjectMetadata,
        )
        .await?;
    Ok(*caller.context.tenant_id.as_uuid())
}

/// Set or clear an install login's values, by canonical name: a value sets
/// it, an empty string removes it. Checked as every login is checked
/// (`connectors::check_value`).
pub async fn apply_values(
    pool: &PgPool,
    tenant: Uuid,
    connector: &str,
    values: &serde_json::Map<String, Value>,
) -> Result<Vec<String>, String> {
    if !PROVIDERS.contains(&connector) {
        return Err(format!(
            "unknown connector '{connector}' ({})",
            PROVIDERS.join(", ")
        ));
    }
    let checked = crate::connectors::check_values(connector, values, "install")?;
    crate::connectors::check_addresses(&checked).await?;
    let current: Option<(Value, Vec<String>)> = sqlx::query_as(
        "SELECT settings, secrets FROM connections WHERE tenant_id = $1 AND provider = $2",
    )
    .bind(tenant)
    .bind(connector)
    .fetch_optional(pool)
    .await
    .map_err(|e| e.to_string())?;
    let (mut settings, mut names) = current.unwrap_or((json!({}), vec![]));
    let mut changed = Vec::new();
    for (canonical, value) in checked {
        let (_, field, sealed) =
            install_field(&canonical).ok_or_else(|| format!("{canonical} is not set here"))?;
        if sealed {
            put_secret(pool, tenant, connector, field, value.as_deref()).await?;
            names.retain(|n| n != field);
            if value.is_some() {
                names.push(field.to_string());
            }
        } else {
            settings[field] = json!(value.clone().unwrap_or_default());
        }
        changed.push(canonical);
    }
    upsert_row(pool, tenant, connector, &settings, &names).await?;
    invalidate(tenant);
    Ok(changed)
}

async fn upsert_row(
    pool: &PgPool,
    tenant: Uuid,
    connector: &str,
    settings: &Value,
    names: &[String],
) -> Result<(), String> {
    sqlx::query(
        r#"
        INSERT INTO connections (tenant_id, provider, via, settings, secrets, updated_at)
        VALUES ($1, $2, 'built_in', $3, $4, NOW())
        ON CONFLICT (tenant_id, provider)
        DO UPDATE SET settings = $3, secrets = $4, updated_at = NOW()
        "#,
    )
    .bind(tenant)
    .bind(connector)
    .bind(settings)
    .bind(names)
    .execute(pool)
    .await
    .map_err(|e| e.to_string())?;
    Ok(())
}

/// Store one sealed field of an install login (a sign-in's tokens).
pub async fn put_field(
    pool: &PgPool,
    tenant: Uuid,
    connector: &str,
    field: &str,
    value: Option<&str>,
) -> Result<(), String> {
    put_secret(pool, tenant, connector, field, value).await?;
    let current: Option<(Value, Vec<String>)> = sqlx::query_as(
        "SELECT settings, secrets FROM connections WHERE tenant_id = $1 AND provider = $2",
    )
    .bind(tenant)
    .bind(connector)
    .fetch_optional(pool)
    .await
    .map_err(|e| e.to_string())?;
    let (settings, mut names) = current.unwrap_or((json!({}), vec![]));
    names.retain(|n| n != field);
    if value.is_some() {
        names.push(field.to_string());
    }
    upsert_row(pool, tenant, connector, &settings, &names).await?;
    invalidate(tenant);
    Ok(())
}

/// Local mode: set the owner's own OAuth app for a platform (client id
/// plain, client secret sealed). Empty values remove them.
pub async fn set_app(
    pool: &PgPool,
    tenant: Uuid,
    platform: &str,
    client_id: Option<&str>,
    client_secret: Option<&str>,
) -> Result<(), String> {
    let row = app_row(platform).ok_or_else(|| format!("unknown platform '{platform}'"))?;
    let current: Option<(Value, Vec<String>)> = sqlx::query_as(
        "SELECT settings, secrets FROM connections WHERE tenant_id = $1 AND provider = $2",
    )
    .bind(tenant)
    .bind(row)
    .fetch_optional(pool)
    .await
    .map_err(|e| e.to_string())?;
    let (mut settings, mut names) = current.unwrap_or((json!({}), vec![]));
    if let Some(id) = client_id {
        let id = id.trim();
        if id.contains(char::is_whitespace) {
            return Err("a client id has no spaces".into());
        }
        settings["client_id"] = json!(id);
    }
    if let Some(secret) = client_secret {
        let secret = secret.trim();
        let value = (!secret.is_empty()).then_some(secret);
        put_secret(pool, tenant, row, "client_secret", value).await?;
        names.retain(|n| n != "client_secret");
        if value.is_some() {
            names.push("client_secret".into());
        }
    }
    upsert_row(pool, tenant, row, &settings, &names).await?;
    invalidate(tenant);
    Ok(())
}

/// Move tokens an earlier Korestra kept in the OS keychain into the database,
/// once. The only place Korestra
/// still asks the keychain — it may prompt to unlock it. Returns what moved.
pub async fn import_from_keychain(pool: &PgPool, tenant: Uuid) -> Result<Vec<String>, String> {
    let named = rows(pool, tenant).await.map_err(|e| e.to_string())?;
    let mut moved = Vec::new();
    for (provider, _, names) in named {
        for field in names {
            let acct = account(tenant, &provider, &field);
            let found = crate::settings::spawn_blocking({
                let acct = acct.clone();
                move || {
                    let r = korestra_domain::parse_credential_ref(&format!(
                        "{}{acct}",
                        korestra_domain::CredentialRef::scheme_prefix()
                    ))
                    .map_err(|e| e.to_string())?;
                    match korestra_storage::resolve_secret(
                        &r,
                        korestra_storage::CredentialPurpose::ConnectorPoll,
                        None,
                    ) {
                        Ok(v) => Ok(Some(v)),
                        Err(korestra_storage::KeychainError::NotFound) => Ok(None),
                        Err(e) => Err(e.to_string()),
                    }
                }
            })
            .await
            .map_err(|e| e.to_string())??;
            if let Some(value) = found {
                put_secret(pool, tenant, &provider, &field, Some(&value)).await?;
                let _ =
                    crate::settings::spawn_blocking(move || korestra_storage::delete_secret(&acct))
                        .await;
                moved.push(format!("{provider} {field}"));
            }
        }
    }
    invalidate(tenant);
    Ok(moved)
}

/// Disconnect an install login: its row and every secret Korestra stored for it
/// — the OAuth app the row keeps stays.
pub async fn remove(pool: &PgPool, tenant: Uuid, provider: &str) -> Result<(), String> {
    sqlx::query(
        "DELETE FROM connection_secrets
          WHERE tenant_id = $1 AND provider = $2 AND field <> 'client_secret'",
    )
    .bind(tenant)
    .bind(provider)
    .execute(pool)
    .await
    .map_err(|e| e.to_string())?;
    sqlx::query(
        "UPDATE connections
            SET settings = CASE WHEN settings ? 'client_id'
                                THEN jsonb_build_object('client_id', settings->'client_id')
                                ELSE '{}'::jsonb END,
                secrets = ARRAY(SELECT s FROM unnest(secrets) s WHERE s = 'client_secret'),
                updated_at = NOW()
          WHERE tenant_id = $1 AND provider = $2",
    )
    .bind(tenant)
    .bind(provider)
    .execute(pool)
    .await
    .map_err(|e| e.to_string())?;
    invalidate(tenant);
    Ok(())
}

/// `GET /api/v1/connections` — kept for older pages and scripts: the
/// install's connectors as the Connectors page shows them.
pub async fn list(State(state): State<AppState>, caller: Caller) -> Result<Json<Value>, ApiError> {
    crate::connectors::list_install(State(state), caller).await
}

/// `DELETE /api/v1/connections/{provider}`.
pub async fn delete(
    State(state): State<AppState>,
    caller: Caller,
    Path(provider): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let tenant = require_owner(&state, &caller).await?;
    let pool = pool(&state)?;
    if !PROVIDERS.contains(&provider.as_str()) {
        return Err(bad_request("unknown connector"));
    }
    remove(pool, tenant, &provider).await.map_err(internal)?;
    Ok(Json(json!({"removed": provider})))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn secret(v: &str) -> Option<Secret> {
        Some(Secret {
            value: v.into(),
            origin: Origin::Korestra,
        })
    }

    #[test]
    fn a_sign_in_reaches_atlassian_through_its_gateway_and_a_token_through_the_site() {
        let mut r = Resolved {
            atlassian_site: Some(("acme.atlassian.net".into(), Origin::Korestra)),
            atlassian_email: Some(("a@acme.test".into(), Origin::Korestra)),
            atlassian_token: secret("ATATT"),
            ..Default::default()
        };
        match r.atlassian().unwrap() {
            AtlassianAccess::Basic { site, .. } => assert_eq!(site, "https://acme.atlassian.net"),
            other => panic!("{other:?}"),
        }
        r.atlassian_oauth = Some(OAuthTokens {
            client_id: "c".into(),
            access_token: "a".into(),
            refresh_token: None,
            expires_at: None,
            token_endpoint: "t".into(),
            client_secret: None,
            extra: json!({"cloud_id": "11-22", "site": "https://other.atlassian.net"}),
        });
        let a = r.atlassian().unwrap();
        assert!(matches!(&a, AtlassianAccess::Bearer { cloud_id, .. } if cloud_id == "11-22"));
        assert_eq!(a.site(), "https://other.atlassian.net");
        assert_eq!(
            r.atlassian_site_url().as_deref(),
            Some("https://other.atlassian.net")
        );
    }

    #[test]
    fn every_canonical_install_field_belongs_to_its_connector() {
        for c in crate::connectors::CONNECTORS {
            for n in c.names {
                let (connector, field, sealed) = install_field(n.canonical)
                    .unwrap_or_else(|| panic!("{} has a place", n.canonical));
                assert_eq!(connector, c.id, "{}", n.canonical);
                if sealed {
                    assert!(secret_fields(connector).contains(&field), "{field}");
                }
            }
        }
    }
}

#[cfg(test)]
mod sealed_tests {
    use super::*;

    /// A sealed value opens with its key, for its tenant, provider and name
    /// only.
    #[test]
    fn a_sealed_value_opens_for_its_own_name_only() {
        let key = [7u8; 32];
        let tenant = Uuid::new_v4();
        let sealed = seal_with(
            &key,
            tenant,
            "settings",
            "KORESTRA_OBJECT_MASTER_KEY",
            "kept",
        )
        .unwrap();
        let open = |tenant, provider, name: &str| open_with(&key, tenant, provider, name, &sealed);
        assert_eq!(
            open(tenant, "settings", "KORESTRA_OBJECT_MASTER_KEY").as_deref(),
            Some("kept")
        );
        assert_eq!(
            open(tenant, "settings", "KORESTRA_SECRETS_KEY"),
            None,
            "another setting"
        );
        assert_eq!(
            open(tenant, "github", "KORESTRA_OBJECT_MASTER_KEY"),
            None,
            "another provider"
        );
        assert_eq!(
            open(Uuid::new_v4(), "settings", "KORESTRA_OBJECT_MASTER_KEY"),
            None,
            "another tenant"
        );
        assert_eq!(
            open_with(
                &[8u8; 32],
                tenant,
                "settings",
                "KORESTRA_OBJECT_MASTER_KEY",
                &sealed
            ),
            None,
            "another key"
        );
    }

    #[test]
    fn the_key_file_is_made_once_readable_only_by_its_owner_and_reused() {
        let dir = std::env::temp_dir().join(format!("korestra-secrets-{}", Uuid::new_v4()));
        let path = dir.join("secrets.key");
        assert!(
            key_from_file(&path, false).is_err(),
            "a read does not create it"
        );
        let k1 = key_from_file(&path, true).unwrap();
        let k2 = key_from_file(&path, true).unwrap();
        assert_eq!(k1, k2, "made once, then reused");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_sealed_value_opens_only_with_its_key_tenant_provider_and_field() {
        let (k, other) = ([7u8; 32], [8u8; 32]);
        let t = Uuid::new_v4();
        let sealed = seal_with(&k, t, "github", "token", "ghp_x").unwrap();
        assert!(!String::from_utf8_lossy(&sealed).contains("ghp_x"));
        assert_eq!(
            open_with(&k, t, "github", "token", &sealed).as_deref(),
            Some("ghp_x")
        );
        assert_eq!(open_with(&other, t, "github", "token", &sealed), None);
        assert_eq!(
            open_with(&k, Uuid::new_v4(), "github", "token", &sealed),
            None
        );
        assert_eq!(open_with(&k, t, "slack", "bot_token", &sealed), None);
        assert_eq!(open_with(&k, t, "github", "token", &sealed[..5]), None);
    }

    #[test]
    fn resolved_now_keeps_cached_credentials_after_fresh_ttl_expires() {
        let tid = TenantId::new();
        let r = Resolved {
            atlassian_site: Some(("acme.atlassian.net".into(), Origin::Korestra)),
            atlassian_email: Some(("a@acme.test".into(), Origin::Korestra)),
            atlassian_token: Some(Secret {
                value: "tok".into(),
                origin: Origin::Korestra,
            }),
            ..Default::default()
        };
        {
            let mut c = cache().lock().unwrap();
            c.insert(
                *tid.as_uuid(),
                (
                    Instant::now() - FRESH_FOR - Duration::from_secs(60),
                    r.clone(),
                ),
            );
        }
        assert!(cached(*tid.as_uuid()).is_none());
        let got = resolved_now(tid);
        assert!(got.atlassian().is_some());
        cache().lock().unwrap().remove(tid.as_uuid());
    }
}
