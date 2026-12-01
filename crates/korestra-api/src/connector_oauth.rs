// SPDX-License-Identifier: Apache-2.0
//! Signing in to a connector with OAuth 2.0.
//!
//! - The OAuth apps are set in the app: where people sign in, what the server's
//!   administrator set under Sign-in apps; without sign-in, the owner's own
//!   app on the Connectors page.
//! - A sign-in is for a holder: the install (local mode), a project (its
//!   project admin), or a person (their own). The one-use `state` — ten
//!   minutes, bound to the holder and the PKCE verifier — is what authorizes
//!   the callback, which carries no session.
//! - Tokens are sealed where the holder keeps logins and refreshed before
//!   they expire, one refresh at a time per login (an advisory lock: GitHub's
//!   and Atlassian's refresh tokens are single-use).

use std::collections::{BTreeMap, HashMap};
use std::sync::{Mutex, OnceLock, RwLock};
use std::time::{Duration, Instant};

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use korestra_domain::authz::Action;
use korestra_domain::{ProjectId, TenantId};
use serde::Deserialize;
use serde_json::{json, Value};
use sqlx::PgPool;
use uuid::Uuid;

use crate::caller::{ApiError, Caller, CallerPrincipal};
use crate::connections::{bad_request, internal, OAuthTokens};
use crate::connectors::{Connector, OAuthSpec};
use crate::settings::Holder;
use crate::AppState;

// ---------------------------------------------------------------------------
// The operator's apps
// ---------------------------------------------------------------------------

/// An OAuth app: its client id and (for a confidential app) its secret.
#[derive(Clone, PartialEq, Eq)]
pub struct App {
    pub client_id: String,
    pub client_secret: Option<String>,
    /// `administrator` | `owner`
    pub from: &'static str,
}

impl std::fmt::Debug for App {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "App({}, from {})", self.client_id, self.from)
    }
}

/// The platforms that have an OAuth app, in screen order.
pub const PLATFORMS: &[(&str, &str)] = &[
    ("github", "GitHub"),
    ("atlassian", "Atlassian"),
    ("slack", "Slack"),
    ("google", "Google"),
];

fn env(name: &str) -> Option<String> {
    korestra_domain::environment::var(name)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

fn env_prefix(platform: &str) -> String {
    format!("KORESTRA_{}", platform.to_ascii_uppercase())
}

/// Apps the Korestra administrator set (shared mode), loaded by the platform at
/// start and after every change.
static ADMIN_APPS: RwLock<BTreeMap<String, (String, Option<String>)>> =
    RwLock::new(BTreeMap::new());

pub fn set_admin_apps(apps: BTreeMap<String, (String, Option<String>)>) {
    if let Ok(mut a) = ADMIN_APPS.write() {
        *a = apps;
    }
}

/// The app for a platform: the administrator's (where people sign in), else
/// the owner's own (`local`, from the install's logins).
pub fn app(platform: &str, local: Option<&crate::connections::Resolved>) -> Option<App> {
    if let Some((id, secret)) = ADMIN_APPS
        .read()
        .ok()
        .and_then(|a| a.get(platform).cloned())
    {
        return Some(App {
            client_id: id,
            client_secret: secret,
            from: "administrator",
        });
    }
    let (id, secret) = local?.apps.get(platform)?.clone();
    Some(App {
        client_id: id,
        client_secret: secret,
        from: "owner",
    })
}

/// The scopes Korestra asks a platform for: `KORESTRA_<PLATFORM>_OAUTH_SCOPES`, or
/// the connector's read-only defaults.
pub fn scopes(spec: &OAuthSpec) -> Vec<String> {
    match env(&format!("{}_OAUTH_SCOPES", env_prefix(spec.platform))) {
        Some(s) => s
            .split(|c: char| c == ',' || c.is_whitespace())
            .filter(|s| !s.is_empty())
            .map(String::from)
            .collect(),
        None => spec.scopes.iter().map(|s| s.to_string()).collect(),
    }
}

/// Where a platform issues tokens: `KORESTRA_<PLATFORM>_TOKEN_URL` (a stand-in,
/// tests; a self-hosted GitHub), else its documented endpoint.
pub fn token_url(spec: &OAuthSpec) -> String {
    env(&format!("{}_TOKEN_URL", env_prefix(spec.platform)))
        .unwrap_or_else(|| spec.token_url.to_string())
}

/// The path a platform calls back on: one per
/// platform, so an operator registers one URL per app.
pub fn callback_path(platform: &str) -> String {
    format!("/api/v1/connectors/{platform}/oauth/callback")
}

/// The redirect a platform returns to. Slack treats a `localhost` redirect
/// as a desktop client (with PKCE), so a loopback origin is registered under
/// `localhost` for Slack.
pub fn redirect_uri(platform: &str, origin: &str) -> String {
    let origin = origin.trim_end_matches('/');
    if platform == "slack" {
        if let Some(port) = origin
            .strip_prefix("http://127.0.0.1:")
            .or_else(|| origin.strip_prefix("http://localhost:"))
        {
            return format!("http://localhost:{port}{}", callback_path(platform));
        }
    }
    format!("{origin}{}", callback_path(platform))
}

// ---------------------------------------------------------------------------
// Waiting sign-ins
// ---------------------------------------------------------------------------

/// Whose login a sign-in stores.
#[derive(Clone)]
pub enum For {
    Install {
        tenant: Uuid,
    },
    Project {
        tenant: Uuid,
        project: Uuid,
    },
    /// Where another program keeps it ([`crate::settings::LoginPlace`]).
    Elsewhere(std::sync::Arc<dyn crate::settings::LoginPlace>),
}

impl For {
    fn key(&self, connector: &str) -> String {
        match self {
            For::Install { tenant } => format!("install:{tenant}:{connector}"),
            For::Project { tenant, project } => format!("project:{tenant}:{project}:{connector}"),
            For::Elsewhere(place) => format!("{}:{connector}", place.key()),
        }
    }
}

impl PartialEq for For {
    fn eq(&self, other: &Self) -> bool {
        self.key("") == other.key("")
    }
}

impl Eq for For {}

impl std::fmt::Debug for For {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "For({})", self.key(""))
    }
}

struct Pending {
    connector: &'static str,
    platform: &'static str,
    holder: For,
    pool: PgPool,
    verifier: Option<String>,
    tx_hash: String,
    wanted_atlassian_site: Option<String>,
    app: App,
    token_url: String,
    redirect_uri: String,
    started: Instant,
}

static PENDING: OnceLock<Mutex<HashMap<String, Pending>>> = OnceLock::new();
const SIGN_IN_FOR: Duration = Duration::from_secs(600);
const MAX_PENDING: usize = 256;
const OAUTH_TX_COOKIE: &str = "korestra_oauth_state";

fn sha256_hex(input: &str) -> String {
    use sha2::Digest;
    hex::encode(sha2::Sha256::digest(input.as_bytes()))
}

fn tx_cookie_value(headers: &HeaderMap) -> Option<String> {
    let raw = headers
        .get(axum::http::header::COOKIE)
        .and_then(|v| v.to_str().ok())?;
    for part in raw.split(';') {
        let Some(value) = part
            .trim()
            .strip_prefix(OAUTH_TX_COOKIE)
            .and_then(|rest| rest.strip_prefix('='))
        else {
            continue;
        };
        let value = value.trim();
        if !value.is_empty() {
            return Some(value.to_string());
        }
    }
    None
}

fn oauth_tx_set_cookie(token: &str, secure: bool) -> String {
    let secure = if secure { "; Secure" } else { "" };
    format!(
        "{OAUTH_TX_COOKIE}={token}; HttpOnly; SameSite=Lax; Path=/api/v1/connectors; Max-Age={}{secure}",
        SIGN_IN_FOR.as_secs()
    )
}

fn clear_oauth_tx_cookie() -> String {
    format!("{OAUTH_TX_COOKIE}=; HttpOnly; SameSite=Lax; Path=/api/v1/connectors; Max-Age=0")
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn pending() -> &'static Mutex<HashMap<String, Pending>> {
    PENDING.get_or_init(|| Mutex::new(HashMap::new()))
}

fn random_url_safe(bytes: usize) -> String {
    use base64::Engine as _;
    use rand::RngCore;
    let mut b = vec![0u8; bytes];
    rand::rng().fill_bytes(&mut b);
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b)
}

/// The PKCE S256 challenge of a verifier (RFC 7636).
pub fn challenge(verifier: &str) -> String {
    use base64::Engine as _;
    use sha2::Digest;
    base64::engine::general_purpose::URL_SAFE_NO_PAD
        .encode(sha2::Sha256::digest(verifier.as_bytes()))
}

fn http_client() -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .user_agent("korestra (korestra)")
        .timeout(Duration::from_secs(20))
        .build()
        .map_err(|e| e.to_string())
}

/// The address the browser is sent to.
pub fn authorize_url(
    spec: &OAuthSpec,
    client_id: &str,
    redirect_uri: &str,
    state: &str,
    verifier: Option<&str>,
) -> String {
    let mut url = reqwest::Url::parse(spec.authorize_url).expect("a valid constant URL");
    {
        let mut q = url.query_pairs_mut();
        q.append_pair("client_id", client_id)
            .append_pair("redirect_uri", redirect_uri)
            .append_pair("response_type", "code")
            .append_pair("state", state)
            .append_pair("scope", &scopes(spec).join(spec.scope_separator));
        for (k, v) in spec.extra {
            q.append_pair(k, v);
        }
        if let Some(v) = verifier {
            q.append_pair("code_challenge", &challenge(v))
                .append_pair("code_challenge_method", "S256");
        }
    }
    url.to_string()
}

#[derive(Debug, Default, Deserialize)]
pub struct StartBody {
    /// `install` (local mode), `project` (its admin), `me` (shared mode).
    #[serde(rename = "for")]
    pub for_whom: Option<String>,
    pub project: Option<Uuid>,
    /// The address the page is on, for a local sign-in's callback.
    pub origin: Option<String>,
}

fn loopback(origin: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(origin) else {
        return false;
    };
    url.scheme() == "http"
        && url.username().is_empty()
        && url.password().is_none()
        && matches!(url.host_str(), Some("127.0.0.1" | "localhost" | "[::1]"))
        && url.port().is_some()
        && url.path() == "/"
        && url.query().is_none()
        && url.fragment().is_none()
}

/// `POST /api/v1/connectors/{id}/oauth/start` → `{authorize_url, redirect_uri}`.
pub async fn start(
    State(state): State<AppState>,
    caller: Caller,
    Path(id): Path<String>,
    headers: axum::http::HeaderMap,
    body: Option<Json<StartBody>>,
) -> Result<Response, ApiError> {
    let body = body.map(|b| b.0).unwrap_or_default();
    let connector =
        crate::connectors::connector(&id).ok_or_else(|| bad_request("unknown connector"))?;
    let spec = connector
        .oauth
        .ok_or_else(|| bad_request("this connector has no sign-in"))?;
    let pool = crate::connections::pool(&state)?.clone();
    let tenant = *caller.context.tenant_id.as_uuid();
    let (holder, origin, local) = match &state.shared {
        None => {
            crate::connections::require_owner(&state, &caller).await?;
            let origin = match body.origin.clone() {
                Some(o) => o,
                None => format!(
                    "http://{}",
                    headers
                        .get("host")
                        .and_then(|v| v.to_str().ok())
                        .ok_or_else(|| bad_request("no Host"))?
                ),
            };
            let origin = origin.trim_end_matches('/').to_string();
            if !loopback(&origin) {
                return Err(bad_request(
                    "a local sign-in completes on this machine's loopback address only",
                ));
            }
            (For::Install { tenant }, origin, true)
        }
        Some(shared) => {
            let holder = match body.for_whom.as_deref().unwrap_or("me") {
                "project" => {
                    let project = body
                        .project
                        .ok_or_else(|| bad_request("name the project to sign in for"))?;
                    state
                        .authorize(
                            &caller,
                            Some(ProjectId::from_uuid(project)),
                            Action::ManageProjectSettings,
                        )
                        .await?;
                    For::Project { tenant, project }
                }
                other => {
                    let CallerPrincipal::Human(p) = &caller.principal else {
                        return Err(bad_request("sign in for 'project'"));
                    };
                    match crate::settings::layers().sign_in_place(
                        other,
                        tenant,
                        *p.principal_id.as_uuid(),
                    ) {
                        Some(place) => For::Elsewhere(place),
                        None => {
                            return Err(bad_request(&format!(
                                "sign in for 'project', not '{other}'"
                            )))
                        }
                    }
                }
            };
            let origin = crate::platform::external_origin(&shared.public_base_url, &headers);
            if origin.is_empty() {
                return Err(bad_request(
                    "open this page at the address people use, or set KORESTRA_PUBLIC_URL, so the sign-in callback has a host",
                ));
            }
            (holder, origin, false)
        }
    };
    let install = if local {
        crate::connections::invalidate(tenant);
        Some(
            crate::connections::load(&pool, tenant)
                .await
                .map_err(internal)?,
        )
    } else {
        None
    };
    let app = app(spec.platform, install.as_ref()).ok_or_else(|| {
        (
            StatusCode::CONFLICT,
            Json(json!({
                "error": "no_oauth_app",
                "detail": if local {
                    format!("Set your own {} OAuth app first (Connectors → Your OAuth apps), or use a token.", spec.platform)
                } else {
                    format!("The operator has not set up a {} sign-in app (KORESTRA_{}_CLIENT_ID, or Administration → Sign-in apps). Use a token instead.", spec.platform, spec.platform.to_ascii_uppercase())
                },
            })),
        )
    })?;
    let redirect = redirect_uri(spec.platform, &origin);
    let verifier = spec.pkce.then(|| random_url_safe(48));
    let state_token = random_url_safe(32);
    let tx_token = random_url_safe(32);
    let tx_hash = sha256_hex(&tx_token);
    let wanted_atlassian_site = if connector.id == "atlassian" {
        install
            .as_ref()
            .and_then(|r| r.atlassian_site.as_ref().map(|(s, _)| s.clone()))
            .or_else(|| crate::settings::var("ATLASSIAN_SITE"))
            .map(|s| crate::connections::site_url(&s).to_ascii_lowercase())
    } else {
        None
    };
    let url = authorize_url(
        &spec,
        &app.client_id,
        &redirect,
        &state_token,
        verifier.as_deref(),
    );
    if let Ok(mut m) = pending().lock() {
        m.retain(|_, v| v.started.elapsed() < SIGN_IN_FOR);
        if m.len() >= MAX_PENDING {
            return Err((
                StatusCode::TOO_MANY_REQUESTS,
                Json(json!({
                    "error": "too_many_sign_ins",
                    "detail": "too many sign-ins in progress; wait a moment and try again",
                })),
            ));
        }
        m.insert(
            state_token,
            Pending {
                connector: connector.id,
                platform: spec.platform,
                holder,
                pool,
                verifier,
                tx_hash,
                wanted_atlassian_site,
                app,
                token_url: token_url(&spec),
                redirect_uri: redirect.clone(),
                started: Instant::now(),
            },
        );
    }
    let secure = origin.starts_with("https://");
    let mut res = Json(json!({"authorize_url": url, "redirect_uri": redirect})).into_response();
    if let Ok(cookie) = HeaderValue::from_str(&oauth_tx_set_cookie(&tx_token, secure)) {
        res.headers_mut()
            .insert(axum::http::header::SET_COOKIE, cookie);
    }
    Ok(res)
}

#[derive(Debug, Deserialize)]
pub struct Callback {
    pub code: Option<String>,
    pub state: Option<String>,
    pub error: Option<String>,
    pub error_description: Option<String>,
}

fn page(title: &str, body: &str) -> axum::response::Html<String> {
    let esc = |s: &str| {
        s.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
    };
    axum::response::Html(format!(
        "<!doctype html><meta charset=utf-8><title>{}</title><body style=\"font-family:sans-serif;max-width:36rem;margin:4rem auto\"><h1>{}</h1><p>{}</p><p><a href=\"/connectors\">Back to {product_name}</a></p></body>",
        esc(title),
        esc(title),
        esc(body), product_name = korestra_domain::PRODUCT
    ))
}

/// Exchange a code (or a refresh token) at a token endpoint:
/// `(access_token, refresh_token, expires_in, the whole answer)`. Reads the
/// standard OAuth answer and Slack's (`ok`, and the token at the top level
/// or under `authed_user`); a refusal comes back in the provider's words.
/// Atlassian takes JSON, the others a form.
pub async fn exchange_code(
    token_endpoint: &str,
    form: &[(&str, &str)],
    as_json: bool,
) -> Result<(String, Option<String>, Option<i64>, Value), String> {
    let http = http_client()?;
    let req = http
        .post(token_endpoint)
        .header("Accept", "application/json");
    let req = if as_json {
        let body: serde_json::Map<String, Value> = form
            .iter()
            .map(|(k, v)| (k.to_string(), json!(v)))
            .collect();
        req.json(&body)
    } else {
        req.form(form)
    };
    let answer: Value = req
        .send()
        .await
        .map_err(|e| e.without_url().to_string())?
        .json()
        .await
        .map_err(|e| format!("token answer: {e}"))?;
    let refused = answer["ok"] == false
        || (answer["access_token"].is_null() && answer["authed_user"]["access_token"].is_null());
    if refused {
        // The platform's code (invalid_grant: expired or revoked) says more
        // than its description alone.
        return Err(
            match (
                answer["error"].as_str(),
                answer["error_description"].as_str(),
            ) {
                (Some(code), Some(text)) if text != code => format!("{code}: {text}"),
                (Some(code), _) => code.to_string(),
                (None, Some(text)) => text.to_string(),
                (None, None) => "no token was issued".to_string(),
            },
        );
    }
    let from = |k: &str| {
        answer[k]
            .as_str()
            .or(answer["authed_user"][k].as_str())
            .map(String::from)
    };
    let expires = answer["expires_in"]
        .as_i64()
        .or(answer["authed_user"]["expires_in"].as_i64());
    Ok((
        from("access_token").unwrap_or_default(),
        from("refresh_token"),
        expires,
        answer,
    ))
}

/// Atlassian's token endpoint is documented with a JSON body; the others
/// take a form.
fn json_token_body(connector: &str) -> bool {
    connector == "atlassian"
}

/// What a sign-in found: the account, and for Atlassian the site and its
/// cloud id. A failure here fails the sign-in (Atlassian without a site is
/// not a login).
async fn describe_login(
    connector: &str,
    token: &str,
    wanted_atlassian_site: Option<&str>,
) -> Result<Value, String> {
    let http = http_client()?;
    let get = |url: String| {
        http.get(url)
            .bearer_auth(token)
            .header("Accept", "application/json")
            .send()
    };
    let api = |k: &str, default: &str| {
        korestra_domain::environment::var(k)
            .ok()
            .filter(|v| !v.trim().is_empty())
            .unwrap_or_else(|| default.to_string())
    };
    match connector {
        "github" => {
            let me: Value = get(format!(
                "{}/user",
                api("KORESTRA_GITHUB_API", "https://api.github.com")
            ))
            .await
            .map_err(|e| e.without_url().to_string())?
            .json()
            .await
            .map_err(|e| e.to_string())?;
            Ok(json!({"account": me["login"].as_str().unwrap_or("")}))
        }
        "atlassian" => {
            let sites: Value = get(format!(
                "{}/oauth/token/accessible-resources",
                api("KORESTRA_ATLASSIAN_API", "https://api.atlassian.com")
            ))
            .await
            .map_err(|e| e.without_url().to_string())?
            .json()
            .await
            .map_err(|e| e.to_string())?;
            let wanted = wanted_atlassian_site.map(str::to_string).or_else(|| {
                crate::settings::var("ATLASSIAN_SITE")
                    .map(|s| crate::connections::site_url(&s).to_ascii_lowercase())
            });
            let list = sites.as_array().cloned().unwrap_or_default();
            let site = list
                .iter()
                .find(|s| {
                    wanted.as_deref().is_some_and(|w| {
                        s["url"]
                            .as_str()
                            .is_some_and(|u| u.to_ascii_lowercase() == w)
                    })
                })
                .or_else(|| list.first())
                .ok_or("the account reaches no Atlassian site")?;
            Ok(json!({
                "account": site["name"].as_str().unwrap_or(""),
                "site": site["url"].as_str().unwrap_or(""),
                "cloud_id": site["id"].as_str().unwrap_or(""),
                "sites": list.iter().filter_map(|s| s["url"].as_str()).collect::<Vec<_>>(),
            }))
        }
        "slack" => {
            let base = korestra_domain::environment::var("SLACK_URL")
                .ok()
                .filter(|b| !b.trim().is_empty())
                .unwrap_or_else(|| "https://slack.com".into());
            let me: Value = get(format!("{}/api/auth.test", base.trim_end_matches('/')))
                .await
                .map_err(|e| e.without_url().to_string())?
                .json()
                .await
                .map_err(|e| e.to_string())?;
            Ok(json!({
                "account": format!("{} in {}", me["user"].as_str().unwrap_or("?"), me["team"].as_str().unwrap_or("?")),
                "team_id": me["team_id"].as_str().unwrap_or(""),
            }))
        }
        _ => {
            let me: Value = get(format!(
                "{}/v1/userinfo",
                api(
                    "KORESTRA_GOOGLE_USERINFO",
                    "https://openidconnect.googleapis.com"
                )
            ))
            .await
            .map_err(|e| e.without_url().to_string())?
            .json()
            .await
            .map_err(|e| e.to_string())?;
            Ok(json!({"account": me["email"].as_str().unwrap_or("")}))
        }
    }
}

/// `GET /api/v1/connectors/{platform}/oauth/callback` — on the local router
/// and the platform router. Reached by the browser coming back from the
/// platform, authorized by the one-use `state` bound to the caller's
/// `HttpOnly; SameSite=Lax` transaction cookie.
pub async fn callback(
    Path(platform): Path<String>,
    headers: HeaderMap,
    Query(q): Query<Callback>,
) -> Response {
    let finish = |html: axum::response::Html<String>| {
        let mut res = html.into_response();
        if let Ok(v) = HeaderValue::from_str(&clear_oauth_tx_cookie()) {
            res.headers_mut().insert(axum::http::header::SET_COOKIE, v);
        }
        res
    };
    let Some(key) = q.state.as_deref() else {
        return finish(page("Sign-in failed", "The answer had no state."));
    };
    let presented_hash = tx_cookie_value(&headers).map(|v| sha256_hex(&v));
    let taken = pending().lock().ok().and_then(|mut m| {
        let entry = m.get(key)?;
        if entry.platform != platform {
            return Some(Err("platform_mismatch"));
        }
        let cookie_ok = presented_hash
            .as_deref()
            .is_some_and(|h| constant_time_eq(h.as_bytes(), entry.tx_hash.as_bytes()));
        if !cookie_ok {
            return Some(Err("cookie_mismatch"));
        }
        m.remove(key).map(Ok)
    });
    let p = match taken {
        Some(Ok(p)) => p,
        Some(Err("platform_mismatch")) => {
            return finish(page(
                "Sign-in failed",
                "The callback platform did not match the sign-in that was started.",
            ));
        }
        Some(Err(_)) => {
            return finish(page(
                "Sign-in failed",
                concat!(
                    "This sign-in must finish in the same browser that started it. Start it again from ",
                    korestra_domain::product!(),
                    "."
                ),
            ));
        }
        None => {
            return finish(page(
                "Sign-in failed",
                concat!(
                    "This sign-in is unknown or was already used. Start it again from ",
                    korestra_domain::product!(),
                    "."
                ),
            ));
        }
    };
    let name = crate::connectors::connector(p.connector)
        .map(|c| c.name)
        .unwrap_or("the platform");
    if p.started.elapsed() > SIGN_IN_FOR {
        return finish(page(
            "Sign-in expired",
            concat!("Start it again from ", korestra_domain::product!(), "."),
        ));
    }
    if let Some(err) = q.error {
        let said = q.error_description.unwrap_or(err);
        return finish(page(
            "Sign-in was not completed",
            &format!("{name} said: {said}"),
        ));
    }
    let Some(code) = q.code else {
        return finish(page("Sign-in failed", &format!("{name} sent no code.")));
    };
    let mut form: Vec<(&str, &str)> = vec![
        ("grant_type", "authorization_code"),
        ("code", code.as_str()),
        ("redirect_uri", p.redirect_uri.as_str()),
        ("client_id", p.app.client_id.as_str()),
    ];
    if let Some(v) = p.verifier.as_deref() {
        form.push(("code_verifier", v));
    }
    if let Some(secret) = p.app.client_secret.as_deref() {
        form.push(("client_secret", secret));
    }
    let (access, refresh, expires, _) =
        match exchange_code(&p.token_url, &form, json_token_body(p.connector)).await {
            Ok(t) => t,
            Err(e) => {
                return finish(page(
                    "Sign-in failed",
                    &format!("{name} did not issue a token: {e}"),
                ))
            }
        };
    let extra = match describe_login(p.connector, &access, p.wanted_atlassian_site.as_deref()).await
    {
        Ok(v) => v,
        Err(e) => {
            return finish(page(
                "Sign-in failed",
                &format!("{name} signed in, but: {e}"),
            ))
        }
    };
    let tokens = OAuthTokens {
        client_id: p.app.client_id.clone(),
        access_token: access,
        refresh_token: refresh,
        expires_at: expires.map(|s| chrono::Utc::now().timestamp() + s),
        token_endpoint: p.token_url.clone(),
        client_secret: p.app.client_secret.clone(),
        extra,
    };
    if let Err(e) = store(&p.pool, &p.holder, p.connector, Some(&tokens)).await {
        return finish(page("Sign-in failed", &e));
    }
    if let For::Project { tenant, project } = &p.holder {
        let _ = crate::connectors::enable(&p.pool, *tenant, *project, &[p.connector], None).await;
    }
    forget_fresh(&p.holder.key(p.connector));
    finish(page(
        &format!("{name} connected"),
        &format!(
            "{product_name} now reads {name} as {}. You can close this tab.",
            tokens.account().unwrap_or("this account"),
            product_name = korestra_domain::PRODUCT
        ),
    ))
}

/// Keep (or, with `None`, forget) a sign-in's tokens where the holder keeps
/// its logins.
pub async fn store(
    pool: &PgPool,
    holder: &For,
    connector: &str,
    tokens: Option<&OAuthTokens>,
) -> Result<(), String> {
    let c = crate::connectors::connector(connector).ok_or("unknown connector")?;
    let canonical = c.oauth_name().ok_or("this connector has no sign-in")?;
    let cred = crate::connectors::credential(canonical)
        .map(|(_, n)| n)
        .ok_or("unknown credential")?;
    let value = match tokens {
        Some(t) => Some(serde_json::to_string(t).map_err(|e| e.to_string())?),
        None => None,
    };
    match holder {
        For::Install { tenant } => {
            crate::connections::put_field(pool, *tenant, connector, "oauth", value.as_deref()).await
        }
        For::Project { tenant, project } => {
            crate::settings::put_project_secret(
                pool,
                *tenant,
                *project,
                cred.project,
                value.as_deref(),
            )
            .await
        }
        For::Elsewhere(place) => place.store(pool, cred, value.as_deref()).await,
    }
}

/// The tokens a holder keeps for a connector now (read fresh, not cached).
async fn stored(pool: &PgPool, holder: &For, connector: &str) -> Option<OAuthTokens> {
    let c = crate::connectors::connector(connector)?;
    let canonical = c.oauth_name()?;
    let (_, cred) = crate::connectors::credential(canonical)?;
    let text = match holder {
        For::Install { tenant } => {
            crate::connections::invalidate(*tenant);
            let r = crate::connections::load(pool, *tenant).await.ok()?;
            return r.oauth(connector).cloned();
        }
        For::Project { tenant, project } => {
            crate::settings::forget_project(*tenant, *project);
            crate::settings::load_project(pool, *tenant, *project)
                .await
                .ok()?
                .remove(cred.project)?
        }
        For::Elsewhere(place) => place.load(pool, cred).await?,
    };
    serde_json::from_str(&text).ok()
}

// ---------------------------------------------------------------------------
// Fresh tokens
// ---------------------------------------------------------------------------

/// Access tokens refreshed in this process, by login: read before the store.
type Fresh = Mutex<HashMap<String, OAuthTokens>>;
static FRESH: OnceLock<Fresh> = OnceLock::new();

fn fresh_cache() -> &'static Fresh {
    FRESH.get_or_init(|| Mutex::new(HashMap::new()))
}

fn forget_fresh(key: &str) {
    if let Ok(mut m) = fresh_cache().lock() {
        m.remove(key);
    }
    if let Ok(mut m) = failed_cache().lock() {
        m.remove(key);
    }
}

/// Refreshes that failed in this process, by login: when, with which refresh
/// token, and why. The same token is not offered again for a while, so a
/// login the platform refused is not asked about on every read.
type Failed = Mutex<HashMap<String, (Instant, Option<String>, String)>>;
static FAILED: OnceLock<Failed> = OnceLock::new();

fn failed_cache() -> &'static Failed {
    FAILED.get_or_init(|| Mutex::new(HashMap::new()))
}

/// How long a refused refresh is not tried again with the same token.
const RETRY_AFTER: Duration = Duration::from_secs(600);

/// One refresh at a time per login in this process.
type Locks = Mutex<HashMap<String, std::sync::Arc<tokio::sync::Mutex<()>>>>;
static LOCKS: OnceLock<Locks> = OnceLock::new();

fn lock_for(key: &str) -> std::sync::Arc<tokio::sync::Mutex<()>> {
    let locks = LOCKS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut m = locks.lock().expect("lock map");
    m.entry(key.to_string()).or_default().clone()
}

/// Seconds before expiry a token counts as expired.
const EARLY: i64 = 120;

fn usable(t: &OAuthTokens) -> bool {
    t.expires_at
        .is_none_or(|at| at - chrono::Utc::now().timestamp() > EARLY)
}

/// The holder a read now uses for `connector`, as a sign-in's `For`.
fn holder_now(tenant: TenantId, connector: &str) -> Option<(For, PgPool)> {
    match crate::settings::connector_holder(connector) {
        Holder::Install => Some((
            For::Install {
                tenant: *tenant.as_uuid(),
            },
            crate::connections::registered_pool()?.clone(),
        )),
        Holder::Project {
            pool,
            tenant,
            project,
        } => Some((For::Project { tenant, project }, pool)),
        Holder::Elsewhere { pool, place } => Some((For::Elsewhere(place), pool)),
        Holder::Nobody => None,
    }
}

/// `tokens` with a usable access token: as they are, refreshed by this
/// process a moment ago, or refreshed now (and stored). `None` when the
/// sign-in cannot be refreshed — the person signs in again.
pub async fn fresh(tenant: TenantId, connector: &str, tokens: OAuthTokens) -> Option<OAuthTokens> {
    fresh_or_why(tenant, connector, tokens).await.ok()
}

/// Why the platform refused to renew this sign-in a moment ago in this
/// process, when it did and the sign-in is unchanged since: without asking
/// again, for checks that cannot wait for an answer.
pub fn refused_lately(tenant: TenantId, connector: &str, tokens: &OAuthTokens) -> Option<String> {
    if usable(tokens) {
        return None;
    }
    let (holder, _) = holder_now(tenant, connector)?;
    let key = holder.key(connector);
    failed_cache().lock().ok().and_then(|m| {
        m.get(&key)
            .filter(|(at, token, _)| at.elapsed() < RETRY_AFTER && *token == tokens.refresh_token)
            .map(|(_, _, why)| why.clone())
    })
}

/// [`fresh`], saying why a sign-in that cannot be used any more cannot: the
/// screens and the tools say so instead of "not connected".
pub async fn fresh_or_why(
    tenant: TenantId,
    connector: &str,
    tokens: OAuthTokens,
) -> Result<OAuthTokens, String> {
    if usable(&tokens) {
        return Ok(tokens);
    }
    let Some((holder, pool)) = holder_now(tenant, connector) else {
        // Nowhere to keep a refresh: GitHub's and Atlassian's refresh tokens
        // are single-use, so refreshing without storing would burn the login.
        let why = "the sign-in expired and there is no database to renew it in".to_string();
        tracing::warn!("{connector}: {why}");
        return Err(why);
    };
    let key = holder.key(connector);
    if let Some(t) = fresh_cache().lock().ok().and_then(|m| m.get(&key).cloned()) {
        if usable(&t) {
            return Ok(t);
        }
    }
    let refused_lately = failed_cache().lock().ok().and_then(|m| {
        m.get(&key)
            .filter(|(at, token, _)| at.elapsed() < RETRY_AFTER && *token == tokens.refresh_token)
            .map(|(_, _, why)| why.clone())
    });
    if let Some(why) = refused_lately {
        return Err(why);
    }
    let lock = lock_for(&key);
    let _held = lock.lock().await;
    // Another process may have refreshed it: one refresh per login, across
    // processes, under a transaction-scoped advisory lock so cancelling this
    // future automatically releases the lock on rollback instead of leaking it
    // back into the pool.
    let unreachable = |e: sqlx::Error| format!("the sign-in could not be renewed now ({e})");
    let mut lock_tx = pool.begin().await.map_err(unreachable)?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtext($1))")
        .bind(&key)
        .execute(&mut *lock_tx)
        .await
        .map_err(unreachable)?;
    let result = async {
        let current = stored(&pool, &holder, connector).await.unwrap_or(tokens);
        if usable(&current) {
            return Ok(current);
        }
        match refresh(connector, &current).await {
            Ok(renewed) => {
                if let Err(e) = store(&pool, &holder, connector, Some(&renewed)).await {
                    tracing::warn!("{connector}: refreshed sign-in not stored: {e}");
                }
                Ok(renewed)
            }
            Err(e) => {
                let why = format!("the sign-in expired and could not be renewed ({e})");
                tracing::warn!("{connector}: {why}; sign in again");
                if let Ok(mut m) = failed_cache().lock() {
                    m.insert(
                        key.clone(),
                        (Instant::now(), current.refresh_token.clone(), why.clone()),
                    );
                }
                Err(why)
            }
        }
    }
    .await;
    let _ = lock_tx.commit().await;
    if let (Ok(t), Ok(mut m)) = (&result, fresh_cache().lock()) {
        m.insert(key, t.clone());
    }
    result
}

/// Ask the token endpoint for a new access token.
async fn refresh(connector: &str, tokens: &OAuthTokens) -> Result<OAuthTokens, String> {
    let refresh = tokens
        .refresh_token
        .clone()
        .ok_or("the sign-in expired and has no refresh token")?;
    let mut form: Vec<(&str, &str)> = vec![
        ("grant_type", "refresh_token"),
        ("refresh_token", refresh.as_str()),
        ("client_id", tokens.client_id.as_str()),
    ];
    if let Some(secret) = tokens.client_secret.as_deref() {
        form.push(("client_secret", secret));
    }
    let (access, new_refresh, expires, _) =
        exchange_code(&tokens.token_endpoint, &form, json_token_body(connector)).await?;
    Ok(OAuthTokens {
        access_token: access,
        refresh_token: new_refresh.or(Some(refresh)),
        expires_at: expires.map(|s| chrono::Utc::now().timestamp() + s),
        ..tokens.clone()
    })
}

/// Tell the platform a sign-in is no longer wanted, where it offers that
/// (Google's revoke endpoint, Slack's `auth.revoke`). Best effort.
pub async fn revoke(connector: &Connector, tokens: &OAuthTokens) {
    let Ok(http) = http_client() else { return };
    if let Some(url) = connector.oauth.and_then(|o| o.revoke_url) {
        let token = tokens
            .refresh_token
            .as_deref()
            .unwrap_or(&tokens.access_token);
        let _ = http.post(url).form(&[("token", token)]).send().await;
    } else if connector.id == "slack" {
        let _ = http
            .get("https://slack.com/api/auth.revoke")
            .bearer_auth(&tokens.access_token)
            .send()
            .await;
    }
}

/// Forget what this process refreshed for a holder's login.
pub fn forget(holder: &For, connector: &str) {
    forget_fresh(&holder.key(connector));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pkce_challenge_is_the_s256_of_the_verifier() {
        // RFC 7636 appendix B.
        assert_eq!(
            challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
    }

    #[test]
    fn loopback_rejects_userinfo_host_bypass() {
        assert!(loopback("http://127.0.0.1:8787"));
        assert!(loopback("http://localhost:8787"));
        assert!(!loopback("http://localhost:80@evil.com"));
        assert!(!loopback("http://127.0.0.1:8787/extra"));
        assert!(!loopback("https://localhost:8787"));
    }

    #[test]
    fn every_sign_in_asks_for_read_scopes_and_is_sent_where_its_docs_say() {
        for c in crate::connectors::CONNECTORS {
            let spec = c.oauth.expect("every connector signs in");
            let url = authorize_url(&spec, "client", "http://127.0.0.1:9/cb", "st", Some("v"));
            assert!(url.starts_with(spec.authorize_url), "{url}");
            assert!(
                url.contains("state=st") && url.contains("redirect_uri="),
                "{url}"
            );
            for s in scopes(&spec) {
                assert!(
                    !s.contains("write") && !s.contains("manage") && !s.contains("delete"),
                    "{}: {s}",
                    c.id
                );
            }
        }
        let slack = crate::connectors::connector("slack")
            .unwrap()
            .oauth
            .unwrap();
        for s in scopes(&slack) {
            assert!(
                s.ends_with(":read") || s.ends_with(":history") || s.starts_with("search:read"),
                "{s}"
            );
        }
        let atlassian = crate::connectors::connector("atlassian")
            .unwrap()
            .oauth
            .unwrap();
        let url = authorize_url(&atlassian, "c", "http://x/cb", "s", None);
        assert!(url.contains("audience=api.atlassian.com") && url.contains("prompt=consent"));
        assert!(
            !url.contains("code_challenge"),
            "Atlassian documents no PKCE"
        );
    }

    #[test]
    fn slack_is_called_back_on_localhost_and_others_on_the_page_address() {
        assert_eq!(
            redirect_uri("slack", "http://127.0.0.1:8787"),
            "http://localhost:8787/api/v1/connectors/slack/oauth/callback"
        );
        assert_eq!(
            redirect_uri("google", "https://korestra.acme.test/"),
            "https://korestra.acme.test/api/v1/connectors/google/oauth/callback"
        );
    }

    /// A token answer is read in Slack's two shapes and the standard one;
    /// `ok: false` is a refusal in the platform's words.
    #[tokio::test]
    async fn a_token_answer_is_read_in_every_shape_and_a_refusal_is_named() {
        use axum::routing::post;
        let app = axum::Router::new()
            .route(
                "/top",
                post(|| async {
                    axum::Json(json!({"ok": true, "access_token": "xoxe.xoxp-1-AAA",
                        "refresh_token": "xoxe-1-RRR", "expires_in": 43200, "token_type": "user"}))
                }),
            )
            .route(
                "/nested",
                post(|| async {
                    axum::Json(json!({"ok": true, "authed_user": {"id": "U1",
                        "access_token": "xoxp-BBB", "token_type": "user"}}))
                }),
            )
            .route(
                "/refused",
                post(|| async {
                    axum::Json(json!({"error": "invalid_grant", "error_description": "Bad code"}))
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        crate::settings::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let form = [("code", "c")];
        let t = exchange_code(&format!("{base}/top"), &form, false)
            .await
            .unwrap();
        assert_eq!(t.0, "xoxe.xoxp-1-AAA");
        assert_eq!(t.1.as_deref(), Some("xoxe-1-RRR"));
        assert!(t.2.is_some());
        let t = exchange_code(&format!("{base}/nested"), &form, false)
            .await
            .unwrap();
        assert_eq!(t.0, "xoxp-BBB");
        let e = exchange_code(&format!("{base}/refused"), &form, false)
            .await
            .unwrap_err();
        assert!(e.contains("Bad code"), "{e}");
        assert!(
            e.contains("invalid_grant"),
            "the platform's code is kept: {e}"
        );
    }
}
