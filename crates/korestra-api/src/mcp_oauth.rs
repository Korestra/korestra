// SPDX-License-Identifier: Apache-2.0
//! OAuth 2.1 Authorization Server for MCP clients.
//!
//! Supports both shared mode (accounts + organizations) and local mode
//! (loopback-only consent with no password screen):
//! - `GET /.well-known/oauth-protected-resource` (RFC 9728)
//! - `GET /.well-known/oauth-authorization-server` (RFC 8414)
//! - `POST /oauth/register` (RFC 7591 Dynamic Client Registration)
//! - `GET /oauth/authorize` and `POST /oauth/authorize` (Authorization Code + PKCE S256)
//! - `POST /oauth/token` (`authorization_code` and `refresh_token` with rotation & reuse detection)
//! - `POST /oauth/revoke` (RFC 7009)
//!
//! All codes, access tokens, and refresh tokens are stored exclusively as
//! SHA-256 hex digests in PostgreSQL (`mcp_oauth_*` tables).

use axum::body::{Body, Bytes};
use axum::extract::{Query, State};
use axum::http::header::{
    ACCESS_CONTROL_ALLOW_HEADERS, ACCESS_CONTROL_ALLOW_METHODS, ACCESS_CONTROL_ALLOW_ORIGIN,
    ACCESS_CONTROL_EXPOSE_HEADERS, CACHE_CONTROL, CONTENT_SECURITY_POLICY, CONTENT_TYPE,
    SET_COOKIE,
};
use axum::http::{HeaderMap, HeaderValue, Method, Request, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::{Form, Json, Router};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use chrono::{DateTime, Duration, Utc};
use korestra_storage::accounts::{Account, AccountSession};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use sqlx::{PgPool, Row};
use uuid::Uuid;

use crate::platform::{external_origin, header, request_is_https, require_org, session_cookie, P};
use crate::AppState;

/// Token prefixes so callers and guards can distinguish MCP OAuth tokens from
/// browser sessions without extra round-trips.
pub const ACCESS_TOKEN_PREFIX: &str = "kmcp_at_";
pub const REFRESH_TOKEN_PREFIX: &str = "kmcp_rt_";
const AUTH_CODE_PREFIX: &str = "kmcp_code_";

/// Built-in public client ID for `korestra-mcp login`.
pub const BUILTIN_CLIENT_ID: &str = "korestra-mcp-cli";
const BUILTIN_CLIENT_NAME: &str = "korestra-mcp";

/// Token lifetimes.
pub const CODE_TTL_SECONDS: i64 = 300;
pub const ACCESS_TOKEN_TTL_SECONDS: i64 = 3600;
pub const REFRESH_TOKEN_TTL_DAYS: i64 = 30;

const OAUTH_CSRF_COOKIE: &str = "korestra_oauth_csrf";

// ---------------------------------------------------------------------------
// Crypto & validation helpers
// ---------------------------------------------------------------------------

fn sha256_hex(input: &str) -> String {
    hex::encode(Sha256::digest(input.as_bytes()))
}

fn random_token(prefix: &str) -> String {
    let mut bytes = [0u8; 32];
    rand::rng().fill_bytes(&mut bytes);
    format!("{prefix}{}", hex::encode(bytes))
}

fn random_csrf() -> String {
    let mut bytes = [0u8; 16];
    rand::rng().fill_bytes(&mut bytes);
    hex::encode(bytes)
}

fn ct_eq(a: &str, b: &str) -> bool {
    a.len() == b.len()
        && a.bytes()
            .zip(b.bytes())
            .fold(0u8, |acc, (x, y)| acc | (x ^ y))
            == 0
}

fn verify_pkce_s256(verifier: &str, expected_challenge: &str) -> bool {
    if !(43..=128).contains(&verifier.len()) {
        return false;
    }
    let computed = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
    ct_eq(&computed, expected_challenge)
}

fn is_loopback_host(host: &str) -> bool {
    matches!(host, "127.0.0.1" | "localhost" | "[::1]" | "::1")
}

/// Allowed redirect URIs for public OAuth clients: HTTPS, or loopback HTTP
/// (RFC 8252 §7.3). Fragments are forbidden per RFC 6749 §3.1.2.
pub fn validate_redirect_uri(raw: &str) -> Result<reqwest::Url, &'static str> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 2048 {
        return Err("redirect_uri is empty or too long");
    }
    let parsed = reqwest::Url::parse(trimmed).map_err(|_| "redirect_uri is not a valid URL")?;
    if parsed.fragment().is_some() {
        return Err("redirect_uri must not contain a fragment");
    }
    let host = parsed
        .host_str()
        .ok_or("redirect_uri must include a host")?;
    match parsed.scheme() {
        "https" => Ok(parsed),
        "http" if is_loopback_host(host) => Ok(parsed),
        _ => Err("redirect_uri must use https:// or a loopback http:// address"),
    }
}

/// RFC 8252 §7.3: loopback redirect URIs match on scheme, host, and path
/// regardless of ephemeral port; all other URIs require exact equality.
fn redirect_uri_matches(registered: &str, presented: &str) -> bool {
    if registered == presented {
        return true;
    }
    let (Ok(reg), Ok(pres)) = (
        reqwest::Url::parse(registered),
        reqwest::Url::parse(presented),
    ) else {
        return false;
    };
    let (Some(rh), Some(ph)) = (reg.host_str(), pres.host_str()) else {
        return false;
    };
    reg.scheme() == "http"
        && pres.scheme() == "http"
        && is_loopback_host(rh)
        && is_loopback_host(ph)
        && rh == ph
        && reg.path() == pres.path()
}

fn html_escape(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for c in input.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(c),
        }
    }
    out
}

fn cookie_value(headers: &HeaderMap, name: &str) -> Option<String> {
    let raw = headers
        .get(axum::http::header::COOKIE)
        .and_then(|v| v.to_str().ok())?;
    for part in raw.split(';') {
        let Some(val) = part
            .trim()
            .strip_prefix(name)
            .and_then(|rest| rest.strip_prefix('='))
        else {
            continue;
        };
        let val = val.trim();
        if !val.is_empty() {
            return Some(val.to_string());
        }
    }
    None
}

fn oauth_error(status: StatusCode, code: &str, description: impl Into<String>) -> Response {
    (
        status,
        [(CACHE_CONTROL, "no-store")],
        Json(json!({
            "error": code,
            "error_description": description.into(),
        })),
    )
        .into_response()
}

// ---------------------------------------------------------------------------
// Database helpers (clients, codes, tokens, validation)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct OAuthClient {
    client_id: String,
    client_name: String,
    redirect_uris: Vec<String>,
}

async fn ensure_builtin_client(pool: &PgPool) -> Result<(), sqlx::Error> {
    let defaults = json!([
        "http://127.0.0.1/callback",
        "http://localhost/callback",
        "http://[::1]/callback"
    ]);
    sqlx::query(
        "INSERT INTO mcp_oauth_clients
           (client_id, client_name, redirect_uris, grant_types, token_endpoint_auth_method)
         VALUES ($1, $2, $3, '[\"authorization_code\",\"refresh_token\"]'::jsonb, 'none')
         ON CONFLICT (client_id) DO NOTHING",
    )
    .bind(BUILTIN_CLIENT_ID)
    .bind(BUILTIN_CLIENT_NAME)
    .bind(defaults)
    .execute(pool)
    .await?;
    Ok(())
}

async fn load_client(pool: &PgPool, client_id: &str) -> Result<Option<OAuthClient>, sqlx::Error> {
    if client_id == BUILTIN_CLIENT_ID {
        ensure_builtin_client(pool).await?;
    }
    let row = sqlx::query(
        "SELECT client_id, client_name, redirect_uris FROM mcp_oauth_clients WHERE client_id = $1",
    )
    .bind(client_id)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(|r| {
        let uris: Value = r.get("redirect_uris");
        let redirect_uris = uris
            .as_array()
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default();
        OAuthClient {
            client_id: r.get("client_id"),
            client_name: r.get("client_name"),
            redirect_uris,
        }
    }))
}

#[derive(Debug, Clone)]
struct IssuedCode {
    code: String,
}

#[allow(clippy::too_many_arguments)]
async fn issue_auth_code(
    pool: &PgPool,
    client_id: &str,
    redirect_uri: &str,
    code_challenge: &str,
    scope: &str,
    resource: Option<&str>,
    mode: &str,
    account_id: Option<Uuid>,
    org_id: Uuid,
    principal_id: Option<Uuid>,
) -> Result<IssuedCode, sqlx::Error> {
    let code = random_token(AUTH_CODE_PREFIX);
    let expires_at = Utc::now() + Duration::seconds(CODE_TTL_SECONDS);
    sqlx::query(
        "INSERT INTO mcp_oauth_codes
           (code_sha256, client_id, redirect_uri, code_challenge, code_challenge_method,
            scope, resource, mode, account_id, org_id, principal_id, expires_at)
         VALUES ($1, $2, $3, $4, 'S256', $5, $6, $7, $8, $9, $10, $11)",
    )
    .bind(sha256_hex(&code))
    .bind(client_id)
    .bind(redirect_uri)
    .bind(code_challenge)
    .bind(scope)
    .bind(resource)
    .bind(mode)
    .bind(account_id)
    .bind(org_id)
    .bind(principal_id)
    .bind(expires_at)
    .execute(pool)
    .await?;
    Ok(IssuedCode { code })
}

#[derive(Debug, Clone, Serialize)]
struct IssuedTokens {
    access_token: String,
    token_type: &'static str,
    expires_in: i64,
    refresh_token: String,
    scope: String,
}

#[allow(clippy::too_many_arguments)]
async fn insert_token_pair(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    family_id: Uuid,
    client_id: &str,
    scope: &str,
    mode: &str,
    account_id: Option<Uuid>,
    org_id: Uuid,
    principal_id: Option<Uuid>,
) -> Result<IssuedTokens, sqlx::Error> {
    let access_token = random_token(ACCESS_TOKEN_PREFIX);
    let refresh_token = random_token(REFRESH_TOKEN_PREFIX);
    let now = Utc::now();
    let access_expires = now + Duration::seconds(ACCESS_TOKEN_TTL_SECONDS);
    let refresh_expires = now + Duration::days(REFRESH_TOKEN_TTL_DAYS);
    sqlx::query(
        "INSERT INTO mcp_oauth_tokens
           (id, family_id, client_id, access_token_sha256, refresh_token_sha256,
            scope, mode, account_id, org_id, principal_id,
            access_expires_at, refresh_expires_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)",
    )
    .bind(Uuid::new_v4())
    .bind(family_id)
    .bind(client_id)
    .bind(sha256_hex(&access_token))
    .bind(sha256_hex(&refresh_token))
    .bind(scope)
    .bind(mode)
    .bind(account_id)
    .bind(org_id)
    .bind(principal_id)
    .bind(access_expires)
    .bind(refresh_expires)
    .execute(&mut **tx)
    .await?;
    Ok(IssuedTokens {
        access_token,
        token_type: "Bearer",
        expires_in: ACCESS_TOKEN_TTL_SECONDS,
        refresh_token,
        scope: scope.to_string(),
    })
}

/// Validate a shared-mode MCP OAuth access token, returning an `AccountSession`
/// so `platform::require_org` re-checks org status and live membership on every
/// request. Disabled accounts or revoked/rotated/expired tokens fail immediately.
pub async fn validate_shared_access_token(
    pool: &PgPool,
    token: &str,
) -> Result<Option<AccountSession>, sqlx::Error> {
    if !token.starts_with(ACCESS_TOKEN_PREFIX) {
        return Ok(None);
    }
    let row = sqlx::query(
        "SELECT t.id AS token_id, t.org_id, t.access_expires_at,
                a.id, a.email, a.display_name, a.password_hash, a.platform_admin,
                a.disabled_at, a.failed_logins, a.locked_until, a.created_at
           FROM mcp_oauth_tokens t
           JOIN accounts a ON a.id = t.account_id
          WHERE t.access_token_sha256 = $1
            AND t.mode = 'shared'
            AND t.revoked_at IS NULL
            AND t.rotated_at IS NULL
            AND t.access_expires_at > NOW()
            AND a.disabled_at IS NULL",
    )
    .bind(sha256_hex(token))
    .fetch_optional(pool)
    .await?;
    let Some(r) = row else {
        return Ok(None);
    };
    let token_id: Uuid = r.get("token_id");
    let _ = sqlx::query(
        "UPDATE mcp_oauth_tokens SET last_used_at = NOW()
          WHERE id = $1 AND (last_used_at IS NULL OR last_used_at < NOW() - INTERVAL '1 minute')",
    )
    .bind(token_id)
    .execute(pool)
    .await;
    Ok(Some(AccountSession {
        session_id: token_id,
        account: Account {
            id: r.get("id"),
            email: r.get("email"),
            display_name: r.get("display_name"),
            password_hash: r.get("password_hash"),
            platform_admin: r.get("platform_admin"),
            disabled: r.get::<Option<DateTime<Utc>>, _>("disabled_at").is_some(),
            failed_logins: r.get("failed_logins"),
            locked_until: r.get("locked_until"),
            created_at: r.get("created_at"),
        },
        current_org: Some(r.get("org_id")),
        expires_at: r.get("access_expires_at"),
    }))
}

/// Validate a local-mode MCP OAuth access token.
pub async fn validate_local_access_token(
    pool: &PgPool,
    expected_tenant: Uuid,
    token: &str,
) -> Result<bool, sqlx::Error> {
    if !token.starts_with(ACCESS_TOKEN_PREFIX) {
        return Ok(false);
    }
    let token_id: Option<Uuid> = sqlx::query_scalar(
        "SELECT id FROM mcp_oauth_tokens
          WHERE access_token_sha256 = $1
            AND mode = 'local'
            AND org_id = $2
            AND revoked_at IS NULL
            AND rotated_at IS NULL
            AND access_expires_at > NOW()",
    )
    .bind(sha256_hex(token))
    .bind(expected_tenant)
    .fetch_optional(pool)
    .await?;
    if let Some(id) = token_id {
        let _ = sqlx::query(
            "UPDATE mcp_oauth_tokens SET last_used_at = NOW()
              WHERE id = $1 AND (last_used_at IS NULL OR last_used_at < NOW() - INTERVAL '1 minute')",
        )
        .bind(id)
        .execute(pool)
        .await;
        Ok(true)
    } else {
        Ok(false)
    }
}

/// Revoke every MCP OAuth token owned by `account_id` (e.g. when disabled).
pub async fn revoke_account_tokens(pool: &PgPool, account_id: Uuid) -> Result<u64, sqlx::Error> {
    let res = sqlx::query(
        "UPDATE mcp_oauth_tokens SET revoked_at = NOW()
          WHERE account_id = $1 AND revoked_at IS NULL",
    )
    .bind(account_id)
    .execute(pool)
    .await?;
    Ok(res.rows_affected())
}

// ---------------------------------------------------------------------------
// Discovery & Dynamic Client Registration (shared by both modes)
// ---------------------------------------------------------------------------

fn origin_for_request(configured_public: &str, headers: &HeaderMap) -> String {
    let o = external_origin(configured_public, headers);
    if !o.is_empty() {
        return o;
    }
    if let Some(h) = header(headers, "host").filter(|s| !s.is_empty()) {
        return format!("http://{h}");
    }
    "http://127.0.0.1:8787".to_string()
}

pub fn protected_resource_metadata(origin: &str) -> Value {
    json!({
        "resource": format!("{origin}/mcp"),
        "authorization_servers": [origin],
        "bearer_methods_supported": ["header"],
        "scopes_supported": ["mcp"],
    })
}

pub fn authorization_server_metadata(origin: &str) -> Value {
    json!({
        "issuer": origin,
        "authorization_endpoint": format!("{origin}/oauth/authorize"),
        "token_endpoint": format!("{origin}/oauth/token"),
        "registration_endpoint": format!("{origin}/oauth/register"),
        "revocation_endpoint": format!("{origin}/oauth/revoke"),
        "response_types_supported": ["code"],
        "grant_types_supported": ["authorization_code", "refresh_token"],
        "code_challenge_methods_supported": ["S256"],
        "token_endpoint_auth_methods_supported": ["none"],
        "scopes_supported": ["mcp"],
    })
}

#[derive(Debug, Deserialize)]
struct RegisterRequest {
    #[serde(default)]
    client_name: Option<String>,
    redirect_uris: Vec<String>,
    #[serde(default)]
    grant_types: Option<Vec<String>>,
    #[serde(default)]
    response_types: Option<Vec<String>>,
}

async fn register_client_impl(pool: &PgPool, body: RegisterRequest) -> Response {
    if body.redirect_uris.is_empty() || body.redirect_uris.len() > 16 {
        return oauth_error(
            StatusCode::BAD_REQUEST,
            "invalid_redirect_uri",
            "redirect_uris must contain between 1 and 16 URIs",
        );
    }
    let mut validated = Vec::with_capacity(body.redirect_uris.len());
    for raw in &body.redirect_uris {
        if let Err(msg) = validate_redirect_uri(raw) {
            return oauth_error(StatusCode::BAD_REQUEST, "invalid_redirect_uri", msg);
        }
        validated.push(raw.trim().to_string());
    }
    let client_name = body
        .client_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.chars().take(120).collect::<String>())
        .unwrap_or_else(|| "MCP Client".to_string());
    let grant_types = body
        .grant_types
        .unwrap_or_else(|| vec!["authorization_code".into(), "refresh_token".into()]);
    let response_types = body.response_types.unwrap_or_else(|| vec!["code".into()]);
    let client_id = format!("kmcp_c_{}", Uuid::new_v4().simple());

    if let Err(e) = sqlx::query(
        "INSERT INTO mcp_oauth_clients
           (client_id, client_name, redirect_uris, grant_types, token_endpoint_auth_method)
         VALUES ($1, $2, $3, $4, 'none')",
    )
    .bind(&client_id)
    .bind(&client_name)
    .bind(json!(validated))
    .bind(json!(grant_types))
    .execute(pool)
    .await
    {
        return oauth_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "server_error",
            e.to_string(),
        );
    }

    (
        StatusCode::CREATED,
        [(CACHE_CONTROL, "no-store")],
        Json(json!({
            "client_id": client_id,
            "client_name": client_name,
            "redirect_uris": validated,
            "grant_types": grant_types,
            "response_types": response_types,
            "token_endpoint_auth_method": "none",
        })),
    )
        .into_response()
}

// ---------------------------------------------------------------------------
// Token endpoint & revocation (shared by both modes)
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize, Default)]
struct TokenParams {
    #[serde(default)]
    grant_type: String,
    #[serde(default)]
    client_id: String,
    #[serde(default)]
    code: String,
    #[serde(default)]
    redirect_uri: String,
    #[serde(default)]
    code_verifier: String,
    #[serde(default)]
    refresh_token: String,
}

fn parse_form_or_json<T: serde::de::DeserializeOwned>(
    headers: &HeaderMap,
    body: &[u8],
) -> Result<T, String> {
    let ct = header(headers, "content-type")
        .unwrap_or("")
        .to_ascii_lowercase();
    if ct.contains("application/json") {
        return serde_json::from_slice(body).map_err(|e| format!("invalid JSON body: {e}"));
    }
    let text = std::str::from_utf8(body).map_err(|e| format!("invalid UTF-8 body: {e}"))?;
    if let Ok(parsed) = serde_json::from_str::<T>(text) {
        return Ok(parsed);
    }
    let dummy = format!("http://localhost/?{text}");
    let url = reqwest::Url::parse(&dummy).map_err(|e| format!("invalid form body: {e}"))?;
    let mut map = serde_json::Map::new();
    for (k, v) in url.query_pairs() {
        map.insert(k.into_owned(), Value::String(v.into_owned()));
    }
    serde_json::from_value(Value::Object(map)).map_err(|e| format!("invalid form body: {e}"))
}

async fn token_impl(
    pool: &PgPool,
    expected_mode: &str,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let params: TokenParams = match parse_form_or_json(&headers, &body) {
        Ok(p) => p,
        Err(msg) => return oauth_error(StatusCode::BAD_REQUEST, "invalid_request", msg),
    };

    match params.grant_type.as_str() {
        "authorization_code" => exchange_auth_code(pool, expected_mode, &params).await,
        "refresh_token" => rotate_refresh_token(pool, expected_mode, &params).await,
        _ => oauth_error(
            StatusCode::BAD_REQUEST,
            "unsupported_grant_type",
            "supported grant_types are authorization_code and refresh_token",
        ),
    }
}

async fn exchange_auth_code(pool: &PgPool, expected_mode: &str, p: &TokenParams) -> Response {
    if p.code.is_empty()
        || p.client_id.is_empty()
        || p.redirect_uri.is_empty()
        || p.code_verifier.is_empty()
    {
        return oauth_error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "code, client_id, redirect_uri, and code_verifier are required",
        );
    }

    let mut tx = match pool.begin().await {
        Ok(tx) => tx,
        Err(e) => {
            return oauth_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "server_error",
                e.to_string(),
            )
        }
    };

    let code_hash = sha256_hex(&p.code);
    let row = match sqlx::query(
        "SELECT client_id, redirect_uri, code_challenge, scope, mode,
                account_id, org_id, principal_id, expires_at, used_at
           FROM mcp_oauth_codes
          WHERE code_sha256 = $1
            FOR UPDATE",
    )
    .bind(&code_hash)
    .fetch_optional(&mut *tx)
    .await
    {
        Ok(Some(r)) => r,
        Ok(None) => {
            return oauth_error(
                StatusCode::BAD_REQUEST,
                "invalid_grant",
                "authorization code is unknown",
            )
        }
        Err(e) => {
            return oauth_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "server_error",
                e.to_string(),
            )
        }
    };

    let used_at: Option<DateTime<Utc>> = row.get("used_at");
    let expires_at: DateTime<Utc> = row.get("expires_at");
    let stored_client: String = row.get("client_id");
    let stored_redirect: String = row.get("redirect_uri");
    let stored_challenge: String = row.get("code_challenge");
    let scope: String = row.get("scope");
    let mode: String = row.get("mode");
    let account_id: Option<Uuid> = row.get("account_id");
    let org_id: Uuid = row.get("org_id");
    let principal_id: Option<Uuid> = row.get("principal_id");

    if used_at.is_some() || expires_at <= Utc::now() {
        return oauth_error(
            StatusCode::BAD_REQUEST,
            "invalid_grant",
            "authorization code has already been used or expired",
        );
    }
    if mode != expected_mode
        || stored_client != p.client_id
        || !redirect_uri_matches(&stored_redirect, &p.redirect_uri)
        || !verify_pkce_s256(&p.code_verifier, &stored_challenge)
    {
        return oauth_error(
            StatusCode::BAD_REQUEST,
            "invalid_grant",
            "authorization code verification failed",
        );
    }

    if let Err(e) = sqlx::query("UPDATE mcp_oauth_codes SET used_at = NOW() WHERE code_sha256 = $1")
        .bind(&code_hash)
        .execute(&mut *tx)
        .await
    {
        return oauth_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "server_error",
            e.to_string(),
        );
    }

    let family_id = Uuid::new_v4();
    let issued = match insert_token_pair(
        &mut tx,
        family_id,
        &stored_client,
        &scope,
        &mode,
        account_id,
        org_id,
        principal_id,
    )
    .await
    {
        Ok(t) => t,
        Err(e) => {
            return oauth_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "server_error",
                e.to_string(),
            )
        }
    };

    if let Err(e) = tx.commit().await {
        return oauth_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "server_error",
            e.to_string(),
        );
    }

    (
        StatusCode::OK,
        [
            (CACHE_CONTROL, "no-store"),
            (CONTENT_TYPE, "application/json"),
        ],
        Json(issued),
    )
        .into_response()
}

async fn rotate_refresh_token(pool: &PgPool, expected_mode: &str, p: &TokenParams) -> Response {
    if p.refresh_token.is_empty() {
        return oauth_error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "refresh_token is required",
        );
    }

    let mut tx = match pool.begin().await {
        Ok(tx) => tx,
        Err(e) => {
            return oauth_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "server_error",
                e.to_string(),
            )
        }
    };

    let hash = sha256_hex(&p.refresh_token);
    let row = match sqlx::query(
        "SELECT id, family_id, client_id, scope, mode, account_id, org_id, principal_id,
                refresh_expires_at, rotated_at, revoked_at
           FROM mcp_oauth_tokens
          WHERE refresh_token_sha256 = $1
            FOR UPDATE",
    )
    .bind(&hash)
    .fetch_optional(&mut *tx)
    .await
    {
        Ok(Some(r)) => r,
        Ok(None) => {
            return oauth_error(
                StatusCode::BAD_REQUEST,
                "invalid_grant",
                "refresh token is unknown",
            )
        }
        Err(e) => {
            return oauth_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "server_error",
                e.to_string(),
            )
        }
    };

    let id: Uuid = row.get("id");
    let family_id: Uuid = row.get("family_id");
    let stored_client: String = row.get("client_id");
    let scope: String = row.get("scope");
    let mode: String = row.get("mode");
    let account_id: Option<Uuid> = row.get("account_id");
    let org_id: Uuid = row.get("org_id");
    let principal_id: Option<Uuid> = row.get("principal_id");
    let refresh_expires_at: DateTime<Utc> = row.get("refresh_expires_at");
    let rotated_at: Option<DateTime<Utc>> = row.get("rotated_at");
    let revoked_at: Option<DateTime<Utc>> = row.get("revoked_at");

    // Reuse detection: replaying an already-rotated refresh token revokes the
    // entire token family immediately.
    if rotated_at.is_some() {
        let _ = sqlx::query(
            "UPDATE mcp_oauth_tokens SET revoked_at = NOW()
              WHERE family_id = $1 AND revoked_at IS NULL",
        )
        .bind(family_id)
        .execute(&mut *tx)
        .await;
        let _ = tx.commit().await;
        return oauth_error(
            StatusCode::BAD_REQUEST,
            "invalid_grant",
            "refresh token reuse detected; session family revoked",
        );
    }

    if revoked_at.is_some()
        || refresh_expires_at <= Utc::now()
        || mode != expected_mode
        || (!p.client_id.is_empty() && stored_client != p.client_id)
    {
        return oauth_error(
            StatusCode::BAD_REQUEST,
            "invalid_grant",
            "refresh token is revoked, expired, or invalid",
        );
    }

    // In shared mode, ensure the account is still enabled before rotating.
    if mode == "shared" {
        let Some(acct_id) = account_id else {
            return oauth_error(StatusCode::BAD_REQUEST, "invalid_grant", "missing account");
        };
        let active: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM accounts WHERE id = $1 AND disabled_at IS NULL)",
        )
        .bind(acct_id)
        .fetch_one(&mut *tx)
        .await
        .unwrap_or(false);
        if !active {
            let _ = sqlx::query(
                "UPDATE mcp_oauth_tokens SET revoked_at = NOW()
                  WHERE family_id = $1 AND revoked_at IS NULL",
            )
            .bind(family_id)
            .execute(&mut *tx)
            .await;
            let _ = tx.commit().await;
            return oauth_error(
                StatusCode::BAD_REQUEST,
                "invalid_grant",
                "account is disabled",
            );
        }
    }

    if let Err(e) = sqlx::query("UPDATE mcp_oauth_tokens SET rotated_at = NOW() WHERE id = $1")
        .bind(id)
        .execute(&mut *tx)
        .await
    {
        return oauth_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "server_error",
            e.to_string(),
        );
    }

    let issued = match insert_token_pair(
        &mut tx,
        family_id,
        &stored_client,
        &scope,
        &mode,
        account_id,
        org_id,
        principal_id,
    )
    .await
    {
        Ok(t) => t,
        Err(e) => {
            return oauth_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "server_error",
                e.to_string(),
            )
        }
    };

    if let Err(e) = tx.commit().await {
        return oauth_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "server_error",
            e.to_string(),
        );
    }

    (
        StatusCode::OK,
        [
            (CACHE_CONTROL, "no-store"),
            (CONTENT_TYPE, "application/json"),
        ],
        Json(issued),
    )
        .into_response()
}

#[derive(Debug, Deserialize, Default)]
struct RevokeParams {
    #[serde(default)]
    token: String,
}

async fn revoke_impl(pool: &PgPool, headers: HeaderMap, body: Bytes) -> Response {
    let params: RevokeParams = match parse_form_or_json(&headers, &body) {
        Ok(p) => p,
        Err(_) => return (StatusCode::OK, Json(json!({"revoked": false}))).into_response(),
    };
    if params.token.trim().is_empty() {
        return (StatusCode::OK, Json(json!({"revoked": false}))).into_response();
    }
    let hash = sha256_hex(params.token.trim());
    // Revoke the entire family matching either access or refresh token.
    let family: Option<Uuid> = sqlx::query_scalar(
        "SELECT family_id FROM mcp_oauth_tokens
          WHERE access_token_sha256 = $1 OR refresh_token_sha256 = $1
          LIMIT 1",
    )
    .bind(&hash)
    .fetch_optional(pool)
    .await
    .ok()
    .flatten();
    if let Some(fam) = family {
        let _ = sqlx::query(
            "UPDATE mcp_oauth_tokens SET revoked_at = NOW()
              WHERE family_id = $1 AND revoked_at IS NULL",
        )
        .bind(fam)
        .execute(pool)
        .await;
    }
    (StatusCode::OK, Json(json!({"revoked": family.is_some()}))).into_response()
}

// ---------------------------------------------------------------------------
// Authorize query / form & HTML rendering
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Deserialize)]
struct AuthorizeQuery {
    #[serde(default)]
    response_type: String,
    #[serde(default)]
    client_id: String,
    #[serde(default)]
    redirect_uri: String,
    #[serde(default)]
    code_challenge: String,
    #[serde(default)]
    code_challenge_method: String,
    #[serde(default)]
    state: String,
    #[serde(default)]
    scope: Option<String>,
    #[serde(default)]
    resource: Option<String>,
}

#[derive(Debug, Deserialize)]
struct AuthorizeForm {
    #[serde(default)]
    action: String,
    #[serde(default)]
    csrf_token: String,
    #[serde(default)]
    client_id: String,
    #[serde(default)]
    redirect_uri: String,
    #[serde(default)]
    code_challenge: String,
    #[serde(default)]
    code_challenge_method: String,
    #[serde(default)]
    state: String,
    #[serde(default)]
    scope: String,
    #[serde(default)]
    resource: String,
    #[serde(default)]
    email: String,
    #[serde(default)]
    password: String,
}

async fn validate_authorize_request(
    pool: &PgPool,
    q: &AuthorizeQuery,
) -> Result<OAuthClient, (StatusCode, String)> {
    if q.response_type != "code" {
        return Err((
            StatusCode::BAD_REQUEST,
            "response_type must be 'code'".into(),
        ));
    }
    if q.code_challenge_method != "S256" || !(43..=128).contains(&q.code_challenge.len()) {
        return Err((
            StatusCode::BAD_REQUEST,
            "PKCE S256 code_challenge is required".into(),
        ));
    }
    let client = load_client(pool, q.client_id.trim())
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .ok_or_else(|| (StatusCode::BAD_REQUEST, "unknown client_id".into()))?;

    validate_redirect_uri(&q.redirect_uri).map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;
    if !client
        .redirect_uris
        .iter()
        .any(|reg| redirect_uri_matches(reg, &q.redirect_uri))
    {
        return Err((
            StatusCode::BAD_REQUEST,
            "redirect_uri is not registered for this client".into(),
        ));
    }
    Ok(client)
}

fn redirect_with_params(redirect_uri: &str, pairs: &[(&str, &str)]) -> Response {
    let Ok(mut url) = reqwest::Url::parse(redirect_uri) else {
        return (StatusCode::BAD_REQUEST, "invalid redirect_uri").into_response();
    };
    {
        let mut qp = url.query_pairs_mut();
        for (k, v) in pairs {
            if !v.is_empty() {
                qp.append_pair(k, v);
            }
        }
    }
    Redirect::to(url.as_str()).into_response()
}

fn html_page(title: &str, body: &str) -> String {
    let product = html_escape(korestra_domain::PRODUCT);
    format!(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\">\
         <meta name=\"viewport\" content=\"width=device-width,initial-scale=1\">\
         <title>{title} — {product}</title>\
         <style>\
         body{{font-family:system-ui,-apple-system,sans-serif;background:#f7f7f5;color:#1c1917;\
         display:flex;align-items:center;justify-content:center;min-height:100vh;margin:0;padding:1rem}}\
         .card{{background:#fff;border:1px solid #e7e5e4;border-radius:12px;max-width:440px;width:100%;\
         padding:2rem;box-shadow:0 4px 20px rgba(0,0,0,.05)}}\
         h1{{font-size:1.25rem;margin:0 0 .5rem}}p{{color:#57534e;line-height:1.5;font-size:.95rem}}\
         label{{display:block;font-size:.85rem;font-weight:600;margin:.85rem 0 .25rem}}\
         input[type=email],input[type=password]{{width:100%;box-sizing:border-box;padding:.6rem .75rem;\
         border:1px solid #d6d3d1;border-radius:8px;font-size:.95rem}}\
         .err{{background:#fef2f2;border:1px solid #fecaca;color:#991b1b;padding:.65rem .75rem;\
         border-radius:8px;font-size:.88rem;margin:.75rem 0}}\
         .actions{{display:flex;gap:.75rem;margin-top:1.5rem}}\
         button{{flex:1;padding:.65rem 1rem;border-radius:8px;font-size:.95rem;font-weight:600;cursor:pointer;border:1px solid #d6d3d1;background:#fff;color:#1c1917}}\
         button.primary{{background:#1c1917;color:#fff;border-color:#1c1917}}\
         .meta{{background:#fafaf9;border:1px solid #e7e5e4;border-radius:8px;padding:.75rem;font-size:.88rem;margin:1rem 0}}\
         .hint{{font-size:.83rem;color:#78716c;margin-top:1rem}}\
         a{{color:#1c1917}}\
         </style></head><body><div class=\"card\">{body}</div></body></html>"
    )
}

fn hidden_oauth_inputs(csrf: &str, q: &AuthorizeQuery) -> String {
    let scope = q
        .scope
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("mcp");
    let resource = q.resource.as_deref().unwrap_or("");
    format!(
        "<input type=\"hidden\" name=\"csrf_token\" value=\"{}\">\
         <input type=\"hidden\" name=\"client_id\" value=\"{}\">\
         <input type=\"hidden\" name=\"redirect_uri\" value=\"{}\">\
         <input type=\"hidden\" name=\"code_challenge\" value=\"{}\">\
         <input type=\"hidden\" name=\"code_challenge_method\" value=\"{}\">\
         <input type=\"hidden\" name=\"state\" value=\"{}\">\
         <input type=\"hidden\" name=\"scope\" value=\"{}\">\
         <input type=\"hidden\" name=\"resource\" value=\"{}\">",
        html_escape(csrf),
        html_escape(&q.client_id),
        html_escape(&q.redirect_uri),
        html_escape(&q.code_challenge),
        html_escape(&q.code_challenge_method),
        html_escape(&q.state),
        html_escape(scope),
        html_escape(resource),
    )
}

fn with_csrf_cookie(mut resp: Response, csrf: &str, secure: bool) -> Response {
    let sec = if secure { "; Secure" } else { "" };
    let cookie = format!(
        "{OAUTH_CSRF_COOKIE}={csrf}; HttpOnly; SameSite=Lax; Path=/oauth/authorize; Max-Age=600{sec}"
    );
    if let Ok(val) = HeaderValue::from_str(&cookie) {
        resp.headers_mut().append(SET_COOKIE, val);
    }
    resp.headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    // Omit `form-action 'self'` so browsers allow the OAuth 303 redirect from
    // `POST /oauth/authorize` to the client's validated `redirect_uri`.
    resp.headers_mut().insert(
        CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(
            "default-src 'none'; style-src 'unsafe-inline'; frame-ancestors 'none'; base-uri 'self'",
        ),
    );
    resp
}

fn render_consent_page(
    client_name: &str,
    identity_line: &str,
    csrf: &str,
    q: &AuthorizeQuery,
    secure: bool,
) -> Response {
    let hidden = hidden_oauth_inputs(csrf, q);
    let body = format!(
        "<h1>Authorize {}</h1>\
         <p><strong>{}</strong> wants access to {} via MCP.</p>\
         <div class=\"meta\"><div><strong>Account:</strong> {}</div>\
         <div><strong>Access:</strong> Read project memory, search references, ask questions, and run custom agents with your permissions.</div></div>\
         <form method=\"post\" action=\"/oauth/authorize\">{hidden}\
         <div class=\"actions\">\
         <button type=\"submit\" name=\"action\" value=\"deny\">Deny</button>\
         <button class=\"primary\" type=\"submit\" name=\"action\" value=\"approve\">Approve</button>\
         </div></form>",
        html_escape(client_name),
        html_escape(client_name),
        html_escape(korestra_domain::PRODUCT),
        html_escape(identity_line),
    );
    with_csrf_cookie(
        Html(html_page("Authorize MCP Client", &body)).into_response(),
        csrf,
        secure,
    )
}

fn render_shared_signin_page(
    client_name: &str,
    csrf: &str,
    q: &AuthorizeQuery,
    error: Option<&str>,
    secure: bool,
) -> Response {
    let hidden = hidden_oauth_inputs(csrf, q);
    let err_html = error
        .map(|e| format!("<div class=\"err\">{}</div>", html_escape(e)))
        .unwrap_or_default();
    let body = format!(
        "<h1>Sign in to {}</h1>\
         <p>Sign in to authorize <strong>{}</strong> to access {} via MCP.</p>\
         {err_html}\
         <form method=\"post\" action=\"/oauth/authorize\">{hidden}\
         <label for=\"email\">Email</label>\
         <input id=\"email\" name=\"email\" type=\"email\" autocomplete=\"email\" required>\
         <label for=\"password\">Password</label>\
         <input id=\"password\" name=\"password\" type=\"password\" autocomplete=\"current-password\" required>\
         <div class=\"actions\">\
         <button type=\"submit\" name=\"action\" value=\"deny\" formnovalidate>Deny</button>\
         <button class=\"primary\" type=\"submit\" name=\"action\" value=\"signin_approve\">Sign in &amp; Approve</button>\
         </div></form>\
         <p class=\"hint\">Using another sign-in method? <a href=\"/\" target=\"_blank\" rel=\"noopener\">Sign in to {}</a> in another tab, then refresh this page.</p>",
        html_escape(korestra_domain::PRODUCT),
        html_escape(client_name),
        html_escape(korestra_domain::PRODUCT),
        html_escape(korestra_domain::PRODUCT),
    );
    with_csrf_cookie(
        Html(html_page("Sign in to Authorize", &body)).into_response(),
        csrf,
        secure,
    )
}

// ---------------------------------------------------------------------------
// Shared-mode routes (mounted on platform_router)
// ---------------------------------------------------------------------------

async fn shared_protected_resource(State(p): State<P>, headers: HeaderMap) -> Json<Value> {
    let origin = origin_for_request(&p.public_base(), &headers);
    Json(protected_resource_metadata(&origin))
}

async fn shared_auth_server_metadata(State(p): State<P>, headers: HeaderMap) -> Json<Value> {
    let origin = origin_for_request(&p.public_base(), &headers);
    Json(authorization_server_metadata(&origin))
}

async fn shared_register(State(p): State<P>, Json(body): Json<RegisterRequest>) -> Response {
    register_client_impl(p.store.pool(), body).await
}

async fn shared_token(State(p): State<P>, headers: HeaderMap, body: Bytes) -> Response {
    token_impl(p.store.pool(), "shared", headers, body).await
}

async fn shared_revoke(State(p): State<P>, headers: HeaderMap, body: Bytes) -> Response {
    revoke_impl(p.store.pool(), headers, body).await
}

async fn shared_authorize_get(
    State(p): State<P>,
    headers: HeaderMap,
    Query(q): Query<AuthorizeQuery>,
) -> Response {
    let client = match validate_authorize_request(p.store.pool(), &q).await {
        Ok(c) => c,
        Err((status, msg)) => return (status, msg).into_response(),
    };
    let csrf = random_csrf();
    let secure = request_is_https(&p.public_base(), &headers);
    match require_org(&p, &headers).await {
        Ok(in_org) => {
            let org_name = p
                .store
                .org_by_id(in_org.rt.org)
                .await
                .ok()
                .flatten()
                .map(|o| o.name)
                .unwrap_or_else(|| in_org.rt.org.to_string());
            let identity = format!("{} ({})", in_org.session.account.email, org_name);
            render_consent_page(&client.client_name, &identity, &csrf, &q, secure)
        }
        Err(_) => render_shared_signin_page(&client.client_name, &csrf, &q, None, secure),
    }
}

async fn shared_authorize_post(
    State(p): State<P>,
    headers: HeaderMap,
    Form(form): Form<AuthorizeForm>,
) -> Response {
    let q = AuthorizeQuery {
        response_type: "code".into(),
        client_id: form.client_id.clone(),
        redirect_uri: form.redirect_uri.clone(),
        code_challenge: form.code_challenge.clone(),
        code_challenge_method: form.code_challenge_method.clone(),
        state: form.state.clone(),
        scope: (!form.scope.is_empty()).then(|| form.scope.clone()),
        resource: (!form.resource.is_empty()).then(|| form.resource.clone()),
    };
    let client = match validate_authorize_request(p.store.pool(), &q).await {
        Ok(c) => c,
        Err((status, msg)) => return (status, msg).into_response(),
    };
    let cookie_csrf = cookie_value(&headers, OAUTH_CSRF_COOKIE);
    if cookie_csrf
        .as_deref()
        .is_none_or(|c| !ct_eq(c, &form.csrf_token))
    {
        return (
            StatusCode::FORBIDDEN,
            "CSRF validation failed; please retry",
        )
            .into_response();
    }
    if form.action == "deny" {
        return redirect_with_params(
            &q.redirect_uri,
            &[("error", "access_denied"), ("state", &q.state)],
        );
    }

    let secure = request_is_https(&p.public_base(), &headers);
    let (account_id, org_id, new_cookie) = if form.action == "signin_approve" {
        match p.authenticate_password(&form.email, &form.password).await {
            Ok((account, org, session_token)) => {
                let Some(org_id) = org else {
                    let csrf = random_csrf();
                    return render_shared_signin_page(
                        &client.client_name,
                        &csrf,
                        &q,
                        Some("your account does not belong to an active organization"),
                        secure,
                    );
                };
                (
                    account.id,
                    org_id,
                    Some(session_cookie(
                        &session_token,
                        p.config.session_ttl_hours,
                        secure,
                    )),
                )
            }
            Err(msg) => {
                let csrf = random_csrf();
                return render_shared_signin_page(
                    &client.client_name,
                    &csrf,
                    &q,
                    Some(&msg),
                    secure,
                );
            }
        }
    } else {
        match require_org(&p, &headers).await {
            Ok(in_org) => (in_org.session.account.id, in_org.rt.org, None),
            Err(_) => {
                let csrf = random_csrf();
                return render_shared_signin_page(
                    &client.client_name,
                    &csrf,
                    &q,
                    Some("please sign in first"),
                    secure,
                );
            }
        }
    };

    let scope = q
        .scope
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("mcp");
    let issued = match issue_auth_code(
        p.store.pool(),
        &client.client_id,
        &q.redirect_uri,
        &q.code_challenge,
        scope,
        q.resource.as_deref(),
        "shared",
        Some(account_id),
        org_id,
        None,
    )
    .await
    {
        Ok(c) => c,
        Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    };

    let mut resp = redirect_with_params(
        &q.redirect_uri,
        &[("code", &issued.code), ("state", &q.state)],
    );
    if let Some(cookie) = new_cookie {
        if let Ok(val) = HeaderValue::from_str(&cookie) {
            resp.headers_mut().append(SET_COOKIE, val);
        }
    }
    resp
}

/// CORS middleware for cookie-less OAuth discovery/token/registration and
/// Bearer-authenticated `/mcp` endpoints so browser-based MCP clients and web
/// IDEs can discover OAuth metadata, exchange tokens, and call `/mcp`.
/// Never emits `Access-Control-Allow-Credentials`.
async fn oauth_mcp_cors(req: Request<Body>, next: Next) -> Response {
    let mut resp = if req.method() == Method::OPTIONS {
        StatusCode::NO_CONTENT.into_response()
    } else {
        next.run(req).await
    };
    let h = resp.headers_mut();
    h.insert(ACCESS_CONTROL_ALLOW_ORIGIN, HeaderValue::from_static("*"));
    h.insert(
        ACCESS_CONTROL_ALLOW_METHODS,
        HeaderValue::from_static("GET, POST, DELETE, OPTIONS"),
    );
    h.insert(
        ACCESS_CONTROL_ALLOW_HEADERS,
        HeaderValue::from_static(
            "Authorization, Content-Type, Accept, MCP-Protocol-Version, Mcp-Session-Id",
        ),
    );
    h.insert(
        ACCESS_CONTROL_EXPOSE_HEADERS,
        HeaderValue::from_static("WWW-Authenticate, Mcp-Session-Id"),
    );
    resp
}

async fn preflight() -> StatusCode {
    StatusCode::NO_CONTENT
}

/// Shared-mode OAuth 2.1 + discovery + Streamable HTTP `/mcp` routes.
pub fn shared_routes(platform: P) -> Router<P> {
    let cors_routes = Router::new()
        .route(
            "/.well-known/oauth-protected-resource",
            get(shared_protected_resource).options(preflight),
        )
        .route(
            "/.well-known/oauth-protected-resource/mcp",
            get(shared_protected_resource).options(preflight),
        )
        .route(
            "/.well-known/oauth-authorization-server",
            get(shared_auth_server_metadata).options(preflight),
        )
        .route("/oauth/register", post(shared_register).options(preflight))
        .route("/oauth/token", post(shared_token).options(preflight))
        .route("/oauth/revoke", post(shared_revoke).options(preflight))
        .merge(crate::mcp_http::shared_routes(platform))
        .layer(middleware::from_fn(oauth_mcp_cors));
    Router::new()
        .route(
            "/oauth/authorize",
            get(shared_authorize_get).post(shared_authorize_post),
        )
        .merge(cors_routes)
}

// ---------------------------------------------------------------------------
// Local-mode routes (mounted on local_router; loopback-only, no password screen)
// ---------------------------------------------------------------------------

fn local_pool(state: &AppState) -> Result<&PgPool, Box<Response>> {
    state.pg.as_ref().ok_or_else(|| {
        Box::new(oauth_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "server_error",
            "OAuth requires the SQL ledger (configure KORESTRA_DATABASE_URL)",
        ))
    })
}

async fn local_protected_resource(headers: HeaderMap) -> Json<Value> {
    let origin = origin_for_request("", &headers);
    Json(protected_resource_metadata(&origin))
}

async fn local_auth_server_metadata(headers: HeaderMap) -> Json<Value> {
    let origin = origin_for_request("", &headers);
    Json(authorization_server_metadata(&origin))
}

async fn local_register(
    State(state): State<AppState>,
    Json(body): Json<RegisterRequest>,
) -> Response {
    let pool = match local_pool(&state) {
        Ok(p) => p,
        Err(r) => return *r,
    };
    register_client_impl(pool, body).await
}

async fn local_token(State(state): State<AppState>, headers: HeaderMap, body: Bytes) -> Response {
    let pool = match local_pool(&state) {
        Ok(p) => p,
        Err(r) => return *r,
    };
    token_impl(pool, "local", headers, body).await
}

async fn local_revoke(State(state): State<AppState>, headers: HeaderMap, body: Bytes) -> Response {
    let pool = match local_pool(&state) {
        Ok(p) => p,
        Err(r) => return *r,
    };
    revoke_impl(pool, headers, body).await
}

async fn local_authorize_get(
    State(state): State<AppState>,
    Query(q): Query<AuthorizeQuery>,
) -> Response {
    let pool = match local_pool(&state) {
        Ok(p) => p,
        Err(r) => return *r,
    };
    let client = match validate_authorize_request(pool, &q).await {
        Ok(c) => c,
        Err((status, msg)) => return (status, msg).into_response(),
    };
    let csrf = random_csrf();
    render_consent_page(
        &client.client_name,
        "Local installation (loopback)",
        &csrf,
        &q,
        false,
    )
}

async fn local_authorize_post(
    State(state): State<AppState>,
    headers: HeaderMap,
    Form(form): Form<AuthorizeForm>,
) -> Response {
    let pool = match local_pool(&state) {
        Ok(p) => p,
        Err(r) => return *r,
    };
    let q = AuthorizeQuery {
        response_type: "code".into(),
        client_id: form.client_id.clone(),
        redirect_uri: form.redirect_uri.clone(),
        code_challenge: form.code_challenge.clone(),
        code_challenge_method: form.code_challenge_method.clone(),
        state: form.state.clone(),
        scope: (!form.scope.is_empty()).then(|| form.scope.clone()),
        resource: (!form.resource.is_empty()).then(|| form.resource.clone()),
    };
    let client = match validate_authorize_request(pool, &q).await {
        Ok(c) => c,
        Err((status, msg)) => return (status, msg).into_response(),
    };
    let cookie_csrf = cookie_value(&headers, OAUTH_CSRF_COOKIE);
    if cookie_csrf
        .as_deref()
        .is_none_or(|c| !ct_eq(c, &form.csrf_token))
    {
        return (
            StatusCode::FORBIDDEN,
            "CSRF validation failed; please retry",
        )
            .into_response();
    }
    if form.action == "deny" {
        return redirect_with_params(
            &q.redirect_uri,
            &[("error", "access_denied"), ("state", &q.state)],
        );
    }

    let scope = q
        .scope
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("mcp");
    let issued = match issue_auth_code(
        pool,
        &client.client_id,
        &q.redirect_uri,
        &q.code_challenge,
        scope,
        q.resource.as_deref(),
        "local",
        None,
        *state.local_context.tenant_id.as_uuid(),
        Some(*state.local_context.principal_id.as_uuid()),
    )
    .await
    {
        Ok(c) => c,
        Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    };

    redirect_with_params(
        &q.redirect_uri,
        &[("code", &issued.code), ("state", &q.state)],
    )
}

/// Local-mode OAuth 2.1 + discovery + Streamable HTTP `/mcp` routes.
pub fn local_routes(state: AppState, inner_app: Router) -> Router {
    let cors_routes = Router::new()
        .route(
            "/.well-known/oauth-protected-resource",
            get(local_protected_resource).options(preflight),
        )
        .route(
            "/.well-known/oauth-protected-resource/mcp",
            get(local_protected_resource).options(preflight),
        )
        .route(
            "/.well-known/oauth-authorization-server",
            get(local_auth_server_metadata).options(preflight),
        )
        .route("/oauth/register", post(local_register).options(preflight))
        .route("/oauth/token", post(local_token).options(preflight))
        .route("/oauth/revoke", post(local_revoke).options(preflight))
        .with_state(state.clone())
        .merge(crate::mcp_http::local_routes(state.clone(), inner_app))
        .layer(middleware::from_fn(oauth_mcp_cors));
    Router::new()
        .route(
            "/oauth/authorize",
            get(local_authorize_get).post(local_authorize_post),
        )
        .with_state(state)
        .merge(cors_routes)
}

/// Whether `path` is an OAuth 2.1 or MCP protocol endpoint that enforces its
/// own protection (Bearer token, PKCE/refresh token, or double-submit CSRF
/// cookie on `/oauth/authorize`) rather than the general browser-Origin CSRF
/// check.
pub fn is_oauth_or_mcp_protocol_path(path: &str) -> bool {
    matches!(
        path,
        "/.well-known/oauth-protected-resource"
            | "/.well-known/oauth-protected-resource/mcp"
            | "/.well-known/oauth-authorization-server"
            | "/oauth/register"
            | "/oauth/authorize"
            | "/oauth/token"
            | "/oauth/revoke"
            | "/mcp"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redirect_uri_validation_allows_https_and_loopback_only() {
        assert!(validate_redirect_uri("https://claude.ai/api/mcp/auth_callback").is_ok());
        assert!(validate_redirect_uri("http://127.0.0.1:41234/callback").is_ok());
        assert!(validate_redirect_uri("http://localhost:8080/callback").is_ok());
        assert!(validate_redirect_uri("http://[::1]:9000/callback").is_ok());

        assert!(validate_redirect_uri("http://evil.example/callback").is_err());
        assert!(validate_redirect_uri("javascript:alert(1)").is_err());
        assert!(validate_redirect_uri("https://example.com/cb#frag").is_err());
        assert!(validate_redirect_uri("").is_err());
    }

    #[test]
    fn loopback_redirect_matching_is_port_flexible_per_rfc_8252() {
        assert!(redirect_uri_matches(
            "http://127.0.0.1/callback",
            "http://127.0.0.1:54321/callback"
        ));
        assert!(!redirect_uri_matches(
            "http://127.0.0.1/callback",
            "http://127.0.0.1:54321/other"
        ));
        assert!(!redirect_uri_matches(
            "https://app.example/cb",
            "https://app.example:8443/cb"
        ));
    }

    #[test]
    fn pkce_verification_matches_rfc_7636_vector() {
        let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
        let challenge = "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM";
        assert!(verify_pkce_s256(verifier, challenge));
        assert!(!verify_pkce_s256(
            "wrong-verifier-with-enough-length-for-check-12345",
            challenge
        ));
        assert!(!verify_pkce_s256("short", challenge));
    }
}
