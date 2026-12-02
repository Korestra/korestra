// SPDX-License-Identifier: Apache-2.0
//! Shared mode, deployable from environment variables.
//!
//! The platform is everything ABOVE an organization: built-in accounts and
//! their sessions, invitations, password resets, the Korestra administrator, and
//! the dispatch of every other request to the organization the session is
//! working in. The organization is served by the `shared_router` over its
//! own row-level-security pool, so nothing its router does can reach rows of
//! another tenant.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::extract::{Path as UrlPath, Request, State};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, patch, post};
use axum::{Json, Router};
use korestra_domain::authz::{MembershipStatus, ProjectRole, TenantRole};
use korestra_domain::{PrincipalId, ProjectId, RequestContext, TenantId};
use korestra_storage::accounts::{
    self, Account, AccountSession, NewAccount, NewInvite, OrgInfo, PlatformStore,
};
use korestra_storage::membership::PgMembershipStore;
use serde::Deserialize;
use serde_json::{json, Value};
use sqlx::PgPool;
use tower::ServiceExt;
use uuid::Uuid;

use crate::caller::{ApiError, Caller, CallerPrincipal};
use crate::shared::SharedState;
use crate::AppState;

/// Shortest password accepted.
pub const MIN_PASSWORD_CHARS: usize = 10;
/// How long an invitation and a reset link stay open.
pub const INVITE_HOURS: i64 = 7 * 24;
pub const RESET_HOURS: i64 = 24;

// ---------------------------------------------------------------------------
// Configuration
// ---------------------------------------------------------------------------

#[derive(Clone)]
pub struct PlatformConfig {
    /// The organization's name until the first administrator gives one.
    pub org_name: String,
    pub self_signup: bool,
    /// An administrator made at start when no account has this email: for a
    /// program that embeds the server (a test). The command line never sets
    /// it — the first administrator is made on the setup screen
    /// ([`Platform::announce_setup`]).
    pub admin_email: Option<String>,
    pub admin_password: Option<String>,
    /// What browsers reach this deployment on: the Origin check, links,
    /// the redirects after sign-in.
    pub public_url: String,
    pub allow_http: bool,
    pub session_ttl_hours: i64,
    pub data_dir: PathBuf,
    pub object_master_key: String,
}

impl std::fmt::Debug for PlatformConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PlatformConfig")
            .field("org_name", &self.org_name)
            .field("self_signup", &self.self_signup)
            .field("admin_email", &self.admin_email)
            .field("public_url", &self.public_url)
            .field("allow_http", &self.allow_http)
            .finish_non_exhaustive()
    }
}

fn env(name: &str) -> Option<String> {
    korestra_domain::environment::var(name)
        .ok()
        .filter(|v| !v.trim().is_empty())
}

fn switch_on(name: &str) -> bool {
    matches!(
        env(name).map(|v| v.trim().to_ascii_lowercase()).as_deref(),
        Some("on" | "1" | "true" | "yes")
    )
}

impl PlatformConfig {
    /// The platform variables (`.env.example`). The administrator and the
    /// organization's name are set on the setup screen, never here.
    pub fn from_env(
        data_dir: PathBuf,
        public_url: Option<String>,
        session_ttl_hours: i64,
    ) -> Result<Self, String> {
        let session_ttl_hours = env("KORESTRA_SESSION_TTL_HOURS")
            .and_then(|v| v.trim().parse::<i64>().ok())
            .filter(|h| *h > 0)
            .unwrap_or(session_ttl_hours);
        Ok(Self {
            org_name: "My organization".into(),
            self_signup: switch_on("KORESTRA_SELF_SIGNUP"),
            admin_email: None,
            admin_password: None,
            public_url: public_url
                .or_else(|| env("KORESTRA_PUBLIC_URL"))
                .unwrap_or_default(),
            allow_http: switch_on("KORESTRA_ALLOW_HTTP"),
            session_ttl_hours,
            data_dir,
            object_master_key: env("KORESTRA_OBJECT_MASTER_KEY").unwrap_or_default(),
        })
    }

    /// The checks that make a public deployment refuse to start rather than
    /// run insecurely.
    ///
    /// `KORESTRA_PUBLIC_URL` is optional. Unset, each request is judged by the
    /// address the browser opened (localhost, an IP, a hostname, or the host
    /// a reverse proxy forwarded). Set, that one origin is the only one
    /// accepted, and a non-loopback `http://` URL still needs `KORESTRA_ALLOW_HTTP`.
    pub fn validate(&self) -> Result<(), String> {
        let url = self.public_url.trim();
        if url.is_empty() {
            return self.validate_rest();
        }
        let parsed = reqwest::Url::parse(url)
            .map_err(|_| format!("KORESTRA_PUBLIC_URL '{url}' is not a URL"))?;
        let host = parsed.host_str().unwrap_or("");
        let loopback = matches!(host, "127.0.0.1" | "localhost" | "[::1]" | "::1");
        match parsed.scheme() {
            "https" => {}
            "http" if loopback || self.allow_http => {}
            "http" => {
                return Err(format!(
                    "KORESTRA_PUBLIC_URL '{url}' is plain HTTP: passwords and sessions would cross \
                     the network in clear text. Put HTTPS in front (deploy/Caddyfile) and give \
                     the https:// URL, or set KORESTRA_ALLOW_HTTP=on for a test"
                ))
            }
            other => {
                return Err(format!(
                    "KORESTRA_PUBLIC_URL has an unsupported scheme {other}"
                ))
            }
        }
        self.validate_rest()
    }

    fn validate_rest(&self) -> Result<(), String> {
        if self.object_master_key.trim().len() < 32 {
            return Err(
                "shared mode needs KORESTRA_OBJECT_MASTER_KEY (32+ characters; `openssl rand -hex 32`)"
                    .into(),
            );
        }
        if let Some(e) = &self.admin_email {
            accounts::normalize_email(e).map_err(|e| format!("the administrator's email: {e}"))?;
        }
        Ok(())
    }

    pub fn public_base(&self) -> String {
        self.public_url.trim().trim_end_matches('/').to_string()
    }
}

// ---------------------------------------------------------------------------
// The platform
// ---------------------------------------------------------------------------

/// The parts of the signed-in server another program may supply: more ways
/// to sign in, and the parts every organization's routes are built with.
#[derive(Clone)]
pub struct ServerParts {
    /// The ways to sign in beside a password.
    pub sign_in: Vec<Arc<dyn crate::parts::SignInMethod>>,
    /// Passed to the state of each organization's routes.
    pub state: crate::parts::Parts,
    /// More routes of the server as a whole, beside sign-in and the
    /// organization's own administration. Each applies its own state.
    pub routes: Vec<fn(P) -> Router>,
    /// The organizations whose scheduled work this server runs; `None` is
    /// the installation's one organization.
    pub tenants: Option<Arc<dyn crate::parts::Tenants>>,
    /// Where a new account starts; `None`: the server's one organization.
    pub placement: Option<Arc<dyn Placement>>,
}

/// Where a signed-in server's people start, which another program supplies
/// ([`ServerParts::placement`]). Without one the server has one organization,
/// made at its first start, and sign-up joins it as a member.
#[async_trait::async_trait]
pub trait Placement: Send + Sync + 'static {
    /// What the sign-in page and the session are told about it.
    fn describe(&self) -> Vec<(&'static str, Value)>;

    /// Whether the server holds exactly one organization, made at its first
    /// start.
    fn one_organization(&self) -> bool;

    /// The refusal when it should hold one and the database holds `held`.
    fn refuse_held(&self, held: usize) -> String {
        format!(
            "{}: it holds {held} organizations",
            crate::parts::OTHER_INSTALLATION
        )
    }

    /// Sign-up: the organization the new `account` starts in, and its role
    /// there; `more` is what the sign-up sent beyond its own fields.
    async fn for_signup(
        &self,
        p: &Platform,
        account: &Account,
        more: &serde_json::Map<String, Value>,
    ) -> Result<(Uuid, TenantRole), ApiError>;
}

impl ServerParts {
    /// Nothing supplied: password sign-in and this crate's own parts.
    pub fn standard() -> Self {
        ServerParts {
            sign_in: Vec::new(),
            state: crate::parts::Parts::standard(),
            routes: Vec::new(),
            tenants: None,
            placement: None,
        }
    }
}

static INSTALLED_SERVER: std::sync::RwLock<Option<ServerParts>> = std::sync::RwLock::new(None);

/// Put `parts` in force for every signed-in server this process builds
/// without naming its own.
pub fn install_server_parts(parts: ServerParts) {
    if let Ok(mut p) = INSTALLED_SERVER.write() {
        *p = Some(parts);
    }
}

impl Default for ServerParts {
    /// What a server is built with when nothing is named: the installed parts
    /// ([`install_server_parts`]), else [`ServerParts::standard`].
    fn default() -> Self {
        if let Ok(p) = INSTALLED_SERVER.read() {
            if let Some(p) = p.as_ref() {
                return p.clone();
            }
        }
        ServerParts::standard()
    }
}

/// One organization's serving pieces.
pub struct OrgRuntime {
    pub org: Uuid,
    pub pool: PgPool,
    pub state: AppState,
    pub(crate) router: Router,
}

pub struct Platform {
    pub config: PlatformConfig,
    pub store: PlatformStore,
    /// What another program supplied for the server as a whole.
    pub parts: ServerParts,
    app_url: String,
    pools: tokio::sync::Mutex<HashMap<Uuid, PgPool>>,
    runtimes: tokio::sync::Mutex<HashMap<Uuid, Arc<OrgRuntime>>>,
    objects: Arc<korestra_storage::FsObjectStore>,
    /// Failed sign-ins per address, in memory: an address with no account
    /// is slowed down like one with an account.
    failures: std::sync::Mutex<HashMap<String, (u32, Instant)>>,
    /// The one-use code that makes the first administrator, while there is
    /// no account ([`Platform::announce_setup`]).
    setup_code: std::sync::Mutex<Option<String>>,
    /// One setup at a time.
    setup_lock: tokio::sync::Mutex<()>,
}

impl Platform {
    /// The organizations whose scheduled work this server runs.
    pub fn tenants(&self) -> Arc<dyn crate::parts::Tenants> {
        self.parts
            .tenants
            .clone()
            .unwrap_or_else(|| Arc::new(crate::parts::OneOrganization))
    }
}

impl std::fmt::Debug for Platform {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Platform")
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

/// The application role's password, derived from the secrets key so every
/// process holding the key agrees on it. Hex, so it is safe in
/// an `ALTER ROLE … PASSWORD` literal.
pub fn derived_app_password(secrets_key: &[u8; 32]) -> String {
    derived_role_password(secrets_key, b"korestra_app database password")
}

/// The platform role's password. Same key as [`derived_app_password`], a
/// different label, so the two roles never share a secret.
pub fn derived_platform_password(secrets_key: &[u8; 32]) -> String {
    derived_role_password(secrets_key, b"korestra_platform database password")
}

fn derived_role_password(secrets_key: &[u8; 32], info: &[u8]) -> String {
    let hk =
        hkdf::Hkdf::<sha2::Sha256>::new(Some(b"korestra-role-password".as_slice()), secrets_key);
    let mut out = [0u8; 32];
    hk.expand(info, &mut out)
        .expect("32 bytes is a valid HKDF length");
    hex::encode(out)
}

/// Start the platform: migrate (when the owner's URL is given), give the
/// application role its login, connect as it, check row-level security, and
/// make the Korestra administrator and — in single mode — the organization.
pub async fn open_platform(
    owner_url: Option<&str>,
    app_url: Option<&str>,
    config: PlatformConfig,
) -> Result<Arc<Platform>, String> {
    open_platform_with(owner_url, app_url, config, ServerParts::default()).await
}

/// [`open_platform`] with the parts another program supplies.
pub async fn open_platform_with(
    owner_url: Option<&str>,
    app_url: Option<&str>,
    config: PlatformConfig,
    parts: ServerParts,
) -> Result<Arc<Platform>, String> {
    config.validate()?;
    let secrets_key = crate::connections::secrets_key(true)?;
    let (app_url, platform_url) = match (owner_url.filter(|u| !u.trim().is_empty()), app_url) {
        (Some(owner), explicit) => {
            migrate(owner).await?;
            refuse_local_install(owner).await?;
            let password = derived_app_password(&secrets_key);
            let platform_password = derived_platform_password(&secrets_key);
            let pool = sqlx::PgPool::connect(owner)
                .await
                .map_err(|e| format!("database: {e}"))?;
            for (role, pw) in [("korestra_app", &password), ("korestra_platform", &platform_password)] {
                sqlx::query(sqlx::AssertSqlSafe(format!(
                    "ALTER ROLE {role} WITH LOGIN PASSWORD '{pw}'"
                )))
                .execute(&pool)
                .await
                .map_err(|e| {
                    format!(
                        "cannot give the role {role} its login ({e}). The database user in \
                         KORESTRA_DATABASE_URL needs CREATEROLE"
                    )
                })?;
            }
            pool.close().await;
            let app = match explicit.map(str::trim).filter(|u| !u.is_empty()) {
                Some(url) => url.to_string(),
                None => korestra_storage::tenancy::app_role_url(owner, "korestra_app", &password),
            };
            let platform =
                korestra_storage::tenancy::app_role_url(owner, "korestra_platform", &platform_password);
            (app, platform)
        }
        (None, Some(url)) if !url.trim().is_empty() => {
            let url = url.to_string();
            (url.clone(), url)
        }
        _ => {
            return Err(
                "shared mode needs KORESTRA_DATABASE_URL (the database owner's URL; the server \
                 migrates, serves organizations as korestra_app, and serves sign-in as korestra_platform)"
                    .into(),
            )
        }
    };
    let platform_pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(16)
        .connect(&platform_url)
        .await
        .map_err(|e| format!("connect as korestra_platform: {e}"))?;
    korestra_storage::assert_rls_enforced(&platform_pool)
        .await
        .map_err(|e| e.to_string())?;
    if app_url != platform_url {
        let app_check_pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(1)
            .connect(&app_url)
            .await
            .map_err(|e| format!("connect as korestra_app: {e}"))?;
        let res = korestra_storage::assert_rls_enforced(&app_check_pool)
            .await
            .map_err(|e| e.to_string());
        app_check_pool.close().await;
        res?;
    }
    if let Err(refused) = check_secrets_key(&platform_pool, &secrets_key, true).await {
        // `KORESTRA_SECRETS_KEY` set (often from a `.env` written for shared mode)
        // over a cut-over install sealed with the data directory's key file:
        // say exactly that.
        let path = crate::connections::secrets_key_path();
        let file_opens = match crate::connections::key_from_file(&path, false) {
            Ok(k) => check_secrets_key(&platform_pool, &k, false).await.is_ok(),
            Err(_) => false,
        };
        let env_set = korestra_domain::environment::var("KORESTRA_SECRETS_KEY")
            .is_ok_and(|v| !v.trim().is_empty());
        return Err(secrets_key_refusal(env_set, file_opens, &path).unwrap_or(refused));
    }
    let versions = korestra_storage::ledger::schema_versions(&platform_pool)
        .await
        .map_err(|e| format!("cannot read the schema version: {e}"))?;
    if !versions
        .iter()
        .all(|(_, applied, supported)| *applied == Some(*supported as i32))
    {
        return Err(format!(
            "the schema is {}; start once with KORESTRA_DATABASE_URL (the owner) so it can \
             migrate",
            korestra_storage::ledger::describe_versions(&versions)
        ));
    }
    std::fs::create_dir_all(&config.data_dir)
        .map_err(|e| format!("{}: {e}", config.data_dir.display()))?;
    let objects = Arc::new(
        korestra_storage::FsObjectStore::new(
            config.data_dir.join("objects"),
            config.object_master_key.as_bytes(),
        )
        .map_err(|e| e.to_string())?,
    );
    let platform = Arc::new(Platform {
        store: PlatformStore::new(platform_pool),
        app_url,
        pools: tokio::sync::Mutex::new(HashMap::new()),
        runtimes: tokio::sync::Mutex::new(HashMap::new()),
        objects,
        failures: std::sync::Mutex::new(HashMap::new()),
        setup_code: std::sync::Mutex::new(None),
        setup_lock: tokio::sync::Mutex::new(()),
        config,
        parts,
    });
    platform.bootstrap().await?;
    Ok(platform)
}

/// A local install that was not cut over holds projects in a tenant that is
/// not shared. Serving shared mode beside it would make a NEW, empty
/// organization and leave every local project out of reach.
/// The owner's URL
/// reads every tenant (row-level security is not forced on the owner).
async fn refuse_local_install(owner_url: &str) -> Result<(), String> {
    let pool = sqlx::PgPool::connect(owner_url)
        .await
        .map_err(|e| format!("database: {e}"))?;
    let local: (i64, i64) = sqlx::query_as(
        "SELECT count(DISTINCT t.id), count(p.id)
           FROM tenants t JOIN projects p ON p.tenant_id = t.id
          WHERE NOT t.shared_enabled",
    )
    .fetch_one(&pool)
    .await
    .map_err(|e| format!("database: {e}"))?;
    pool.close().await;
    if local.1 > 0 {
        return Err(format!(
            "this database holds a LOCAL install's memory ({} project(s)) that was not moved \
             into an organization. Stop `korestra serve`, then run `korestra cutover plan` and \
             `korestra cutover run --owner-email <you>` with the local install's data directory \
             (KORESTRA_DATA) and this database; start shared mode on that same data directory. Or \
             point KORESTRA_DATABASE_URL at an empty database for a new deployment.",
            local.1
        ));
    }
    Ok(())
}

/// The refusal when `KORESTRA_SECRETS_KEY` is set but the key file in the data
/// directory is the one this database was sealed with; `None` otherwise.
pub fn secrets_key_refusal(
    env_set: bool,
    file_opens: bool,
    path: &std::path::Path,
) -> Option<String> {
    (env_set && file_opens).then(|| {
        format!(
            "KORESTRA_SECRETS_KEY is set in this environment, but this database's logins, model keys, \
             variables and MCP servers were sealed with {} (the key file of the install that was \
             cut over). Remove KORESTRA_SECRETS_KEY from the environment (and from .env if it is set \
             there) and start again; nothing was changed.",
            path.display()
        )
    })
}

/// The name of the sealed check value: whatever key sealed this database's
/// values sealed it too.
pub const SECRETS_CHECK: &str = "KORESTRA_SECRETS_CHECK";
fn secrets_check_value() -> String {
    format!("{} secrets key check", korestra_domain::stored::label())
}

/// Refuse a key that does not open this database's check value; write one
/// when there is none and `write` (the cutover, and shared mode's first
/// start). A key that cannot open it would leave every login, model key,
/// variable and MCP server silently unreadable.
pub async fn check_secrets_key(pool: &PgPool, key: &[u8; 32], write: bool) -> Result<(), String> {
    let stored: Option<Option<Vec<u8>>> =
        sqlx::query_scalar("SELECT sealed FROM platform_settings WHERE name = $1")
            .bind(SECRETS_CHECK)
            .fetch_optional(pool)
            .await
            .map_err(|e| format!("database: {e}"))?;
    match stored.flatten() {
        Some(sealed) => {
            let opened = crate::connections::open_with(
                key,
                Uuid::nil(),
                PLATFORM_OWNER,
                SECRETS_CHECK,
                &sealed,
            );
            if opened.as_deref() != Some(secrets_check_value().as_str()) {
                return Err(format!(
                    "the values sealed in this database (logins, model keys, variables, MCP \
                     servers) were sealed with another secrets key. Leave KORESTRA_SECRETS_KEY unset \
                     to use {} (the key a local install sealed them with), or give the \
                     KORESTRA_SECRETS_KEY they were sealed with.",
                    crate::connections::secrets_key_path().display()
                ));
            }
            Ok(())
        }
        None if write => {
            let sealed = crate::connections::seal_with(
                key,
                Uuid::nil(),
                PLATFORM_OWNER,
                SECRETS_CHECK,
                &secrets_check_value(),
            )?;
            sqlx::query(
                "INSERT INTO platform_settings (name, sealed, updated_at) VALUES ($1, $2, NOW())
                 ON CONFLICT (name) DO NOTHING",
            )
            .bind(SECRETS_CHECK)
            .bind(sealed)
            .execute(pool)
            .await
            .map_err(|e| format!("database: {e}"))?;
            Ok(())
        }
        None => Ok(()),
    }
}

/// Keep `client id` (and its secret) as the platform's sign-in app for
/// `platform` when the administrator set none — the owner's own app of a
/// local install, carried by the cutover. Returns the names written.
pub async fn put_sign_in_app_if_absent(
    pool: &PgPool,
    platform: &str,
    client_id: &str,
    secret: Option<&str>,
) -> Result<Vec<String>, String> {
    let (id_name, secret_name) = app_names(platform);
    let taken: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM platform_settings WHERE name = $1 AND value IS NOT NULL
                          AND value <> '')",
    )
    .bind(&id_name)
    .fetch_one(pool)
    .await
    .map_err(|e| e.to_string())?;
    if taken {
        return Ok(vec![]);
    }
    let mut written = vec![];
    sqlx::query(
        "INSERT INTO platform_settings (name, value, updated_at) VALUES ($1, $2, NOW())
         ON CONFLICT (name) DO UPDATE SET value = EXCLUDED.value, sealed = NULL, updated_at = NOW()",
    )
    .bind(&id_name)
    .bind(client_id)
    .execute(pool)
    .await
    .map_err(|e| e.to_string())?;
    written.push(id_name);
    if let Some(secret) = secret.filter(|s| !s.is_empty()) {
        let sealed = crate::connections::seal_with(
            &crate::connections::secrets_key(true)?,
            Uuid::nil(),
            PLATFORM_OWNER,
            &secret_name,
            secret,
        )?;
        sqlx::query(
            "INSERT INTO platform_settings (name, sealed, updated_at) VALUES ($1, $2, NOW())
             ON CONFLICT (name) DO UPDATE SET sealed = EXCLUDED.sealed, value = NULL,
                                              updated_at = NOW()",
        )
        .bind(&secret_name)
        .bind(sealed)
        .execute(pool)
        .await
        .map_err(|e| e.to_string())?;
        written.push(secret_name);
    }
    Ok(written)
}

async fn migrate(owner_url: &str) -> Result<(), String> {
    let pool = sqlx::PgPool::connect(owner_url)
        .await
        .map_err(|e| format!("database: {e}"))?;
    if let Ok(explicit) = korestra_domain::environment::var("KORESTRA_MIGRATIONS") {
        let dir = PathBuf::from(explicit);
        if dir.join("V1__baseline.sql").is_file() {
            korestra_storage::apply_migrations(&pool, &dir)
                .await
                .map_err(|e| format!("migrations: {e:?}"))?;
            pool.close().await;
            return Ok(());
        }
    }
    korestra_storage::ledger::run_embedded_migrations(&pool)
        .await
        .map_err(|e| format!("migrations: {e:?}"))?;
    pool.close().await;
    Ok(())
}

impl Platform {
    pub fn public_base(&self) -> String {
        self.config.public_base()
    }

    /// The pool serving one organization (row-level security in force).
    pub async fn pool(&self, org: Uuid) -> Result<PgPool, String> {
        let mut pools = self.pools.lock().await;
        if let Some(p) = pools.get(&org) {
            return Ok(p.clone());
        }
        let tenant = TenantId::from_uuid(org);
        let tenant_text = org.to_string();
        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(16)
            .min_connections(0)
            .idle_timeout(Some(Duration::from_secs(300)))
            .after_connect(move |conn, _meta| {
                let tenant_text = tenant_text.clone();
                Box::pin(async move {
                    sqlx::query("SELECT set_config('korestra.tenant_id', $1, false)")
                        .bind(&tenant_text)
                        .execute(&mut *conn)
                        .await?;
                    Ok(())
                })
            })
            .connect(&self.app_url)
            .await
            .map_err(|e| format!("connect for organization {tenant}: {e}"))?;
        pools.insert(org, pool.clone());
        Ok(pool)
    }

    /// One organization's state and router, built on first use.
    pub async fn runtime(&self, org: Uuid) -> Result<Arc<OrgRuntime>, String> {
        if let Some(rt) = self.runtimes.lock().await.get(&org) {
            return Ok(rt.clone());
        }
        let pool = self.pool(org).await?;
        let tenant = TenantId::from_uuid(org);
        let org_dir = self.config.data_dir.join("orgs").join(org.to_string());
        std::fs::create_dir_all(&org_dir).map_err(|e| format!("{}: {e}", org_dir.display()))?;
        let evidence = korestra_storage::EvidenceStore::open(&org_dir.join("evidence"))
            .map_err(|e| format!("evidence store: {e:?}"))?;
        let shared = Arc::new(SharedState {
            tenant,
            sign_in: None,
            members: PgMembershipStore::new(pool.clone()),
            public_base_url: self.public_base(),
            session_ttl_hours: self.config.session_ttl_hours,
        });
        let state = AppState {
            // Never the authority in shared mode: every handler reads the
            // per-request caller. A nil principal so a route that still used
            // it would write nothing attributable.
            local_context: RequestContext::new(tenant, PrincipalId::from_uuid(Uuid::nil())),
            sessions: crate::guard::SessionStore::new(),
            projects: Arc::new(korestra_storage::PgProjectStore::new(pool.clone())),
            evidence: Arc::new(evidence),
            uploads: Arc::new(korestra_storage::PgUploadRegistry::new(pool.clone())),
            pg: Some(pool.clone()),
            repo_ref: None,
            reviews: crate::review::ReviewStore::new(),
            maintenance: crate::maintenance::MaintenanceConfig {
                data_dir: Some(org_dir),
                database_url: None,
                port: None,
            },
            objects: Some(self.objects.clone()),
            shared: Some(shared.clone()),
            parts: self.parts.state.clone(),
        };
        let router = crate::shared_router(state.clone(), shared);
        let rt = Arc::new(OrgRuntime {
            org,
            pool: pool.clone(),
            state: state.clone(),
            router,
        });
        let mut runtimes = self.runtimes.lock().await;
        if let Some(existing) = runtimes.get(&org) {
            return Ok(existing.clone());
        }
        runtimes.insert(org, rt.clone());
        drop(runtimes);
        // What a stopped process left half done in this organization.
        let resume = state;
        crate::settings::spawn(async move {
            if let Some(pool) = resume.pg.as_ref() {
                crate::rebuild::close_interrupted(pool).await;
                crate::project_agent::close_interrupted(pool).await;
            }
            crate::inbox::resume_pending(&resume).await
        });
        Ok(rt)
    }

    /// Close every pool (tests; shutdown).
    pub async fn close(&self) {
        for (_, p) in self.pools.lock().await.drain() {
            p.close().await;
        }
        self.runtimes.lock().await.clear();
        self.store.pool().close().await;
    }

    /// The Korestra administrator and, in single mode, the organization.
    async fn bootstrap(&self) -> Result<(), String> {
        // The sign-in apps the administrator set.
        crate::connector_oauth::set_admin_apps(load_sign_in_apps(self.store.pool()).await?);
        let admin = match self.config.admin_email.as_deref() {
            Some(email) => Some(match self.store.account_by_email(email).await.map_err(s)? {
                Some(existing) => {
                    if !existing.platform_admin {
                        self.store
                            .set_platform_admin(existing.id, true)
                            .await
                            .map_err(s)?;
                    }
                    existing
                }
                None => {
                    let password =
                        self.config.admin_password.as_deref().ok_or(
                            "the administrator's password is needed to create the account",
                        )?;
                    check_password(password)?;
                    let hash = hash_password(password.to_string()).await?;
                    let created = self
                        .store
                        .create_account(&NewAccount {
                            email: email.to_string(),
                            display_name: Some(
                                concat!(korestra_domain::product!(), " administrator").into(),
                            ),
                            password_hash: Some(hash),
                            platform_admin: true,
                        })
                        .await
                        .map_err(s)?;
                    eprintln!(
                        "{product_name} administrator created: {}",
                        created.email,
                        product_name = korestra_domain::PRODUCT
                    );
                    created
                }
            }),
            None => None,
        };
        let placement = self.parts.placement.clone();
        if placement.as_ref().is_none_or(|p| p.one_organization()) {
            let orgs = self.store.list_orgs().await.map_err(s)?;
            match orgs.len() {
                0 => {
                    let org = Uuid::new_v4();
                    let pool = self.pool(org).await?;
                    let name = self.config.org_name.trim().to_string();
                    accounts::create_org(
                        &pool,
                        TenantId::from_uuid(org),
                        &name,
                        &accounts::slug_from_name(&name),
                        admin.as_ref().map(|a| a.id),
                    )
                    .await
                    .map_err(s)?;
                    if let Some(admin) = &admin {
                        accounts::add_member(
                            &pool,
                            TenantId::from_uuid(org),
                            admin,
                            TenantRole::Owner,
                        )
                        .await
                        .map_err(s)?;
                    }
                    eprintln!("organization created: {name}");
                }
                1 => {
                    // Data another installation type made is not opened here.
                    let pool = self.pool(orgs[0].info.id).await?;
                    crate::parts::check_projects(&pool, self.parts.state.directory().as_ref())
                        .await?;
                }
                n => {
                    return Err(match &placement {
                        Some(p) => p.refuse_held(n),
                        None => format!(
                            "{}: it holds {n} organizations",
                            crate::parts::OTHER_INSTALLATION
                        ),
                    })
                }
            }
        }
        Ok(())
    }

    /// Whether nobody has an account yet: the first administrator is still
    /// to be made on the setup screen.
    pub async fn setup_required(&self) -> Result<bool, String> {
        Ok(self.store.account_count().await.map_err(s)? == 0)
    }

    /// The server that people open says how its first administrator is made:
    /// while there is no account, a one-use setup code (made now, kept in
    /// memory) is returned for the start-up lines and the log. Whoever opens
    /// the server and gives the code makes the administrator's account and
    /// names the organization; the code then stops working. `None` once
    /// someone has an account.
    pub async fn announce_setup(&self) -> Result<Option<String>, String> {
        if !self.setup_required().await? {
            return Ok(None);
        }
        let mut code = self.setup_code.lock().expect("setup code");
        if code.is_none() {
            let raw = Uuid::new_v4().simple().to_string().to_ascii_uppercase();
            *code = Some(format!("{}-{}-{}", &raw[..4], &raw[4..8], &raw[8..12]));
        }
        Ok(code.clone())
    }

    /// Whether `given` is the setup code (any case, with or without dashes).
    fn setup_code_matches(&self, given: &str) -> bool {
        let norm = |c: &str| -> String {
            c.chars()
                .filter(|c| c.is_ascii_alphanumeric())
                .map(|c| c.to_ascii_uppercase())
                .collect()
        };
        let Some(code) = self.setup_code.lock().expect("setup code").clone() else {
            return false;
        };
        let (a, b) = (norm(&code), norm(given));
        // Every byte is compared, so the time says nothing about the code.
        a.len() == b.len()
            && a.bytes()
                .zip(b.bytes())
                .fold(0u8, |acc, (x, y)| acc | (x ^ y))
                == 0
    }

    /// The server's organization (the first, where there could be more).
    pub async fn single_org(&self) -> Result<Option<Uuid>, String> {
        Ok(self
            .store
            .list_orgs()
            .await
            .map_err(s)?
            .first()
            .map(|o| o.info.id))
    }

    fn note_failure(&self, key: &str) -> bool {
        const MAX_FAILURE_KEYS: usize = 10_000;
        let mut f = self.failures.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        f.retain(|_, (_, at)| now.duration_since(*at) < Duration::from_secs(15 * 60));
        if f.len() >= MAX_FAILURE_KEYS && !f.contains_key(key) {
            if let Some(oldest) = f
                .iter()
                .min_by_key(|(_, (_, at))| *at)
                .map(|(k, _)| k.clone())
            {
                f.remove(&oldest);
            }
        }
        let entry = f.entry(key.to_string()).or_insert((0, now));
        entry.0 += 1;
        entry.1 = now;
        entry.0 > accounts::LOCK_AFTER_FAILURES as u32
    }

    fn too_many_failures(&self, key: &str) -> bool {
        let f = self.failures.lock().unwrap_or_else(|e| e.into_inner());
        f.get(key)
            .map(|(n, at)| {
                *n >= accounts::LOCK_AFTER_FAILURES as u32
                    && at.elapsed() < Duration::from_secs(15 * 60)
            })
            .unwrap_or(false)
    }

    fn clear_failures(&self, key: &str) {
        if let Ok(mut f) = self.failures.lock() {
            f.remove(key);
        }
    }

    fn invite_url(&self, headers: &HeaderMap, token: &str) -> String {
        format!(
            "{}/#invite={token}",
            external_origin(&self.public_base(), headers)
        )
    }

    /// Forget what is kept open for organization `org` (its pool and its
    /// routes), after it is removed.
    pub async fn forget_org(&self, org: Uuid) {
        self.pools.lock().await.remove(&org);
        self.runtimes.lock().await.remove(&org);
    }

    /// Verify email + password using the same lockout and hashing checks as
    /// `POST /api/v1/auth/login`, minting a browser session capability.
    pub(crate) async fn authenticate_password(
        &self,
        email: &str,
        password: &str,
    ) -> Result<(Account, Option<Uuid>, String), String> {
        let key = email.trim().to_lowercase();
        let refused = "that email and password do not match an account";
        if self.too_many_failures(&key) {
            return Err("too many failed sign-ins; try again in 15 minutes".into());
        }
        let account = self
            .store
            .account_by_email(&key)
            .await
            .map_err(|e| e.to_string())?;
        if account.as_ref().is_some_and(Account::is_locked) {
            return Err("too many failed sign-ins; try again in 15 minutes".into());
        }
        let ok = verify_password(
            password.to_string(),
            account.as_ref().and_then(|a| a.password_hash.clone()),
        )
        .await;
        let Some(account) = account else {
            self.note_failure(&key);
            return Err(refused.into());
        };
        if !ok || account.disabled {
            let _ = self.store.record_login(account.id, false).await;
            self.note_failure(&key);
            return Err(refused.into());
        }
        self.store
            .record_login(account.id, true)
            .await
            .map_err(|e| e.to_string())?;
        self.clear_failures(&key);
        let org = first_org(self, account.id).await.map_err(|(_, Json(v))| {
            v["detail"]
                .as_str()
                .unwrap_or("org lookup failed")
                .to_string()
        })?;
        let token = self
            .store
            .create_session(account.id, org, self.config.session_ttl_hours)
            .await
            .map_err(|e| e.to_string())?;
        Ok((account, org, token))
    }

    /// Where the password reset `token` is opened.
    pub fn reset_url(&self, headers: &HeaderMap, token: &str) -> String {
        format!(
            "{}/#reset={token}",
            external_origin(&self.public_base(), headers)
        )
    }
}

fn s(e: impl std::fmt::Display) -> String {
    e.to_string()
}

// ---------------------------------------------------------------------------
// Passwords
// ---------------------------------------------------------------------------

pub fn check_password(password: &str) -> Result<(), String> {
    let n = password.chars().count();
    if n < MIN_PASSWORD_CHARS {
        return Err(format!(
            "a password needs at least {MIN_PASSWORD_CHARS} characters"
        ));
    }
    if n > 512 {
        return Err("a password is at most 512 characters".into());
    }
    Ok(())
}

/// argon2id, off the async threads.
pub async fn hash_password(password: String) -> Result<String, String> {
    tokio::task::spawn_blocking(move || {
        use argon2::password_hash::{rand_core::OsRng, PasswordHasher, SaltString};
        let salt = SaltString::generate(&mut OsRng);
        argon2::Argon2::default()
            .hash_password(password.as_bytes(), &salt)
            .map(|h| h.to_string())
            .map_err(|e| format!("password hashing failed: {e}"))
    })
    .await
    .map_err(|e| e.to_string())?
}

/// A known argon2id hash nobody's password matches: verifying against it
/// for an unknown address keeps the time the same as for a known one.
const DUMMY_HASH: &str =
    "$argon2id$v=19$m=19456,t=2,p=1$c29tZXNhbHRzb21lc2FsdA$WWlBmhb6FmmN8/fJ38MBlMPP+hKHzVmUiAH7hdDYdwk";

pub async fn verify_password(password: String, hash: Option<String>) -> bool {
    tokio::task::spawn_blocking(move || {
        use argon2::password_hash::{PasswordHash, PasswordVerifier};
        let stored = hash.unwrap_or_else(|| DUMMY_HASH.to_string());
        let Ok(parsed) = PasswordHash::new(&stored) else {
            return false;
        };
        argon2::Argon2::default()
            .verify_password(password.as_bytes(), &parsed)
            .is_ok()
    })
    .await
    .unwrap_or(false)
}

// ---------------------------------------------------------------------------
// Errors and helpers
// ---------------------------------------------------------------------------

pub fn err(status: StatusCode, code: &str, detail: impl Into<String>) -> ApiError {
    (
        status,
        Json(json!({"error": code, "detail": detail.into()})),
    )
}

pub fn internal(e: impl std::fmt::Display) -> ApiError {
    tracing::error!(error = %e, "platform internal error");
    err(
        StatusCode::INTERNAL_SERVER_ERROR,
        "internal",
        "internal server error",
    )
}

pub fn header<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|v| v.to_str().ok())
}

pub(crate) const SESSION_COOKIE: &str = "korestra_session";

/// HttpOnly session cookie. `Secure` only on an https public URL so a
/// loopback deployment still receives it.
/// The `Set-Cookie` value of a session.
pub fn session_cookie(token: &str, ttl_hours: i64, secure: bool) -> String {
    let secure = if secure { "; Secure" } else { "" };
    format!(
        "{SESSION_COOKIE}={token}; HttpOnly; SameSite=Strict; Path=/; Max-Age={}{secure}",
        ttl_hours.max(1) * 3600
    )
}

pub(crate) fn clear_session_cookie() -> String {
    format!("{SESSION_COOKIE}=; HttpOnly; SameSite=Strict; Path=/; Max-Age=0")
}

pub(crate) fn cookie_token(headers: &HeaderMap) -> Option<String> {
    let raw = headers
        .get(axum::http::header::COOKIE)
        .and_then(|v| v.to_str().ok())?;
    for part in raw.split(';') {
        let Some(value) = part
            .trim()
            .strip_prefix(SESSION_COOKIE)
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

/// Non-cookie capability header (`x-korestra-session` or `Authorization: Bearer`).
/// Unlike [`session_token`], never reads ambient `Cookie` headers, so it can
/// safely distinguish non-browser API clients from ambient browser cookies in
/// CSRF checks.
pub fn explicit_session_token(headers: &HeaderMap) -> Option<String> {
    header(headers, "x-korestra-session")
        .or_else(|| {
            header(headers, "authorization")
                .and_then(|v| v.strip_prefix("Bearer "))
                .map(str::trim)
        })
        .map(str::to_string)
        .filter(|t| !t.is_empty())
}

pub fn session_token(headers: &HeaderMap) -> Option<String> {
    explicit_session_token(headers).or_else(|| cookie_token(headers))
}

pub fn with_session_cookie(
    p: &Platform,
    headers: &HeaderMap,
    status: StatusCode,
    mut body: Value,
    token: &str,
) -> Response {
    // Browser sign-in requests cookie-only transport so the raw session token
    // never enters JavaScript memory; API/CLI clients without the header still
    // receive `session` in JSON.
    let cookie_only = header(headers, "x-korestra-session-transport")
        .is_some_and(|v| v.eq_ignore_ascii_case("cookie"));
    if !cookie_only {
        body["session"] = json!(token);
    }
    let mut res = (status, Json(body)).into_response();
    let secure = request_is_https(&p.public_base(), headers);
    if let Ok(value) = axum::http::HeaderValue::from_str(&session_cookie(
        token,
        p.config.session_ttl_hours,
        secure,
    )) {
        res.headers_mut()
            .insert(axum::http::header::SET_COOKIE, value);
    }
    res
}

pub fn redirect_with_session(p: &Platform, headers: &HeaderMap, token: &str) -> Response {
    let home = external_origin(&p.public_base(), headers);
    let target = if home.is_empty() {
        "/".to_string()
    } else {
        format!("{home}/")
    };
    let mut res = Redirect::to(&target).into_response();
    let secure = request_is_https(&p.public_base(), headers);
    if let Ok(value) = axum::http::HeaderValue::from_str(&session_cookie(
        token,
        p.config.session_ttl_hours,
        secure,
    )) {
        res.headers_mut()
            .insert(axum::http::header::SET_COOKIE, value);
    }
    res
}

/// The address links and the session cookie use.
///
/// A configured public URL wins, so invite links and OAuth callbacks stay on
/// one host. With none set, the address is the one this browser request used:
/// its `Origin` when that names the same host as `Host`, otherwise
/// `X-Forwarded-Proto` (a reverse proxy) or `http`, plus the `Host` header.
/// `X-Forwarded-Host` is ignored: a page on another site can set it, and
/// cannot set `Host`.
pub fn external_origin(configured: &str, headers: &HeaderMap) -> String {
    let pinned = configured.trim().trim_end_matches('/');
    if !pinned.is_empty() {
        return pinned.to_string();
    }
    let Some(host) = header(headers, "host")
        .map(str::trim)
        .filter(|h| !h.is_empty())
    else {
        return String::new();
    };
    if let Some(origin) = header(headers, "origin") {
        let origin = origin.trim().trim_end_matches('/');
        if same_browser_host(origin, host) {
            return origin.to_string();
        }
    }
    let scheme = forwarded_proto(headers).unwrap_or("http");
    format!("{scheme}://{host}")
}

fn forwarded_proto(headers: &HeaderMap) -> Option<&'static str> {
    let first = header(headers, "x-forwarded-proto")?
        .split(',')
        .next()?
        .trim();
    match first {
        "https" => Some("https"),
        "http" => Some("http"),
        _ => None,
    }
}

/// Whether a browser `Origin` is this deployment.
///
/// With a public URL, only that origin. Without one, the origin's host and
/// port must be the `Host` the browser actually called. Scheme is not
/// compared: a proxy terminates TLS, so the browser's `https` origin and an
/// `http` hop share one host.
pub fn origin_allowed(origin: &str, headers: &HeaderMap, configured: &str) -> bool {
    let origin = origin.trim().trim_end_matches('/');
    let pinned = configured.trim().trim_end_matches('/');
    if !pinned.is_empty() {
        return origin == pinned;
    }
    header(headers, "host").is_some_and(|host| same_browser_host(origin, host.trim()))
}

fn same_browser_host(origin: &str, host_header: &str) -> bool {
    if host_header.is_empty()
        || host_header.len() > 262
        || host_header.contains(['/', ' ', '\\', '@'])
    {
        return false;
    }
    let Ok(origin) = reqwest::Url::parse(origin) else {
        return false;
    };
    let Ok(host_url) = reqwest::Url::parse(&format!("http://{host_header}")) else {
        return false;
    };
    let Some(origin_host) = origin.host_str() else {
        return false;
    };
    let Some(header_host) = host_url.host_str() else {
        return false;
    };
    if !origin_host.eq_ignore_ascii_case(header_host) {
        return false;
    }
    match (origin.port_or_known_default(), host_url.port()) {
        (Some(origin_port), Some(header_port)) => origin_port == header_port,
        // The browser omits :80 and :443. `Host: example.com` parsed as http
        // has no explicit port; an https origin's default is 443.
        (Some(443) | Some(80), None) => true,
        (None, None) => true,
        _ => false,
    }
}

pub fn request_is_https(configured: &str, headers: &HeaderMap) -> bool {
    let pinned = configured.trim();
    if !pinned.is_empty() {
        return pinned.starts_with("https://");
    }
    header(headers, "origin").is_some_and(|o| o.trim().starts_with("https://"))
        || forwarded_proto(headers) == Some("https")
}

/// CSRF, as in shared mode: a mutation carrying a browser Origin must
/// name this deployment; an origin-less one needs a capability.
pub fn csrf(method: &Method, headers: &HeaderMap, public: &str) -> Result<(), ApiError> {
    let mutating = !matches!(*method, Method::GET | Method::HEAD | Method::OPTIONS);
    if !mutating {
        return Ok(());
    }
    match header(headers, "origin") {
        Some(o) if origin_allowed(o, headers, public) => Ok(()),
        Some(_) => Err(err(
            StatusCode::FORBIDDEN,
            "cross_site_request",
            "this request came from another site",
        )),
        None if explicit_session_token(headers).is_some() => Ok(()),
        None => Err(err(
            StatusCode::FORBIDDEN,
            "cross_site_request",
            "a change needs this deployment's origin",
        )),
    }
}

pub fn account_json(a: &Account) -> Value {
    json!({
        "id": a.id,
        "email": a.email,
        "display_name": a.display_name,
        "platform_admin": a.platform_admin,
        "has_password": a.password_hash.is_some(),
    })
}

pub fn org_json(o: &OrgInfo) -> Value {
    json!({
        "id": o.id,
        "name": o.name,
        "slug": o.slug,
        "suspended": o.suspended,
    })
}

/// An organization as the routes show it: [`org_json`] with what each sign-in
/// method adds ([`crate::parts::SignInMethod::describe_org`]).
pub async fn org_described(p: &Platform, o: &OrgInfo) -> Value {
    let mut v = org_json(o);
    for method in &p.parts.sign_in {
        for (k, x) in method.describe_org(p, o.id).await {
            v[k] = x;
        }
    }
    v
}

pub type P = Arc<Platform>;

/// The signed-in session (any route that needs a person). Accepts browser
/// sessions and MCP OAuth 2.1 Bearer access tokens.
pub async fn require_session(
    p: &Platform,
    headers: &HeaderMap,
) -> Result<(AccountSession, String), ApiError> {
    let token = session_token(headers).ok_or_else(crate::caller::unauthorized)?;
    if token.starts_with(crate::mcp_oauth::ACCESS_TOKEN_PREFIX) {
        let session = crate::mcp_oauth::validate_shared_access_token(p.store.pool(), &token)
            .await
            .map_err(internal)?
            .ok_or_else(crate::caller::unauthorized)?;
        return Ok((session, token));
    }
    let session = p
        .store
        .validate_session(&token)
        .await
        .map_err(internal)?
        .ok_or_else(crate::caller::unauthorized)?;
    Ok((session, token))
}

pub async fn require_admin(p: &Platform, headers: &HeaderMap) -> Result<AccountSession, ApiError> {
    let (session, _) = require_session(p, headers).await?;
    if !session.account.platform_admin {
        return Err(err(
            StatusCode::FORBIDDEN,
            "not_platform_admin",
            concat!(
                "only the ",
                korestra_domain::product!(),
                " administrator may do this"
            ),
        ));
    }
    Ok(session)
}

/// The organization the session works in, and the person's membership
/// there — re-read now.
pub struct InOrg {
    pub session: AccountSession,
    pub rt: Arc<OrgRuntime>,
    pub member: korestra_storage::membership::ResolvedPrincipal,
}

pub async fn require_org(p: &Platform, headers: &HeaderMap) -> Result<InOrg, ApiError> {
    let (session, _) = require_session(p, headers).await?;
    let org = session.current_org.ok_or_else(|| {
        err(
            StatusCode::CONFLICT,
            "no_organization",
            "choose or join an organization first",
        )
    })?;
    let info = p
        .store
        .org_by_id(org)
        .await
        .map_err(internal)?
        .ok_or_else(|| {
            err(
                StatusCode::FORBIDDEN,
                "no_organization",
                "that organization is gone",
            )
        })?;
    if info.suspended {
        return Err(err(
            StatusCode::FORBIDDEN,
            "organization_suspended",
            concat!(
                "this organization is suspended; ask the ",
                korestra_domain::product!(),
                " administrator"
            ),
        ));
    }
    let rt = p.runtime(org).await.map_err(internal)?;
    let member = accounts::resolve_member(&rt.pool, session.account.id)
        .await
        .map_err(internal)?
        .filter(|m| m.status == MembershipStatus::Active)
        .ok_or_else(|| {
            err(
                StatusCode::FORBIDDEN,
                "not_a_member",
                "you are not an active member of this organization",
            )
        })?;
    Ok(InOrg {
        session,
        rt,
        member,
    })
}

pub fn require_org_admin(in_org: &InOrg) -> Result<(), ApiError> {
    match in_org.member.tenant_role {
        TenantRole::Owner | TenantRole::Admin => Ok(()),
        TenantRole::Member => Err(err(
            StatusCode::FORBIDDEN,
            "not_org_admin",
            "only this organization's owners and admins may do this",
        )),
    }
}

/// The organization a new session should start in: the first active one.
async fn first_org(p: &Platform, account: Uuid) -> Result<Option<Uuid>, ApiError> {
    Ok(p.store
        .memberships(account)
        .await
        .map_err(internal)?
        .into_iter()
        .find(|m| m.status == MembershipStatus::Active && !m.org_suspended)
        .map(|m| m.org_id))
}

/// What the page needs to know about the signed-in person.
pub async fn me_json(p: &Platform, session: &AccountSession) -> Result<Value, ApiError> {
    let memberships = p
        .store
        .memberships(session.account.id)
        .await
        .map_err(internal)?;
    let orgs: Vec<Value> = memberships
        .iter()
        .filter(|m| m.status == MembershipStatus::Active)
        .map(|m| {
            json!({
                "id": m.org_id,
                "name": m.org_name,
                "slug": m.org_slug,
                "suspended": m.org_suspended,
                "role": m.role.as_str(),
            })
        })
        .collect();
    let current = session.current_org.and_then(|c| {
        memberships
            .iter()
            .find(|m| m.org_id == c && m.status == MembershipStatus::Active)
    });
    let mut me = json!({
        "mode": "shared",
        "account": account_json(&session.account),
        "orgs": orgs,
        "current_org": current.map(|m| json!({
            "id": m.org_id, "name": m.org_name, "slug": m.org_slug, "suspended": m.org_suspended,
        })),
        "role": current.map(|m| m.role.as_str()),
        "principal_id": current.map(|m| m.principal_id),
        "session_expires_at": session.expires_at,
    });
    if let Some(placement) = &p.parts.placement {
        for (key, value) in placement.describe() {
            me[key] = value;
        }
    }
    Ok(me)
}

// ---------------------------------------------------------------------------
// Sign-in
// ---------------------------------------------------------------------------

async fn auth_config(State(p): State<P>) -> Json<Value> {
    let mut config = json!({
        "mode": "shared",
        "self_signup": p.config.self_signup,
        "min_password_chars": MIN_PASSWORD_CHARS,
        // Nobody has an account yet: the setup screen makes the first
        // administrator.
        "setup_required": p.setup_required().await.unwrap_or(false),
        // The program's name, for the commands screens name (`… logs`).
        "program": crate::program(),
    });
    if let Some(placement) = &p.parts.placement {
        for (key, value) in placement.describe() {
            config[key] = value;
        }
    }
    // What each further way to sign in tells the sign-in page.
    for method in &p.parts.sign_in {
        for (key, value) in method.describe(&p).await {
            config[key] = value;
        }
    }
    Json(config)
}

#[derive(Deserialize)]
struct LoginBody {
    email: String,
    password: String,
}

async fn login(
    State(p): State<P>,
    headers: HeaderMap,
    Json(body): Json<LoginBody>,
) -> Result<Response, ApiError> {
    let key = body.email.trim().to_lowercase();
    let refused = || {
        err(
            StatusCode::UNAUTHORIZED,
            "sign_in_failed",
            "that email and password do not match an account",
        )
    };
    if p.too_many_failures(&key) {
        return Err(err(
            StatusCode::TOO_MANY_REQUESTS,
            "too_many_attempts",
            "too many failed sign-ins; try again in 15 minutes",
        ));
    }
    let account = p.store.account_by_email(&key).await.map_err(internal)?;
    if account.as_ref().is_some_and(Account::is_locked) {
        return Err(err(
            StatusCode::TOO_MANY_REQUESTS,
            "too_many_attempts",
            "too many failed sign-ins; try again in 15 minutes",
        ));
    }
    let ok = verify_password(
        body.password.clone(),
        account.as_ref().and_then(|a| a.password_hash.clone()),
    )
    .await;
    let Some(account) = account else {
        p.note_failure(&key);
        return Err(refused());
    };
    if !ok || account.disabled {
        p.store
            .record_login(account.id, false)
            .await
            .map_err(internal)?;
        p.note_failure(&key);
        return Err(refused());
    }
    p.store
        .record_login(account.id, true)
        .await
        .map_err(internal)?;
    p.clear_failures(&key);
    let org = first_org(&p, account.id).await?;
    let token = p
        .store
        .create_session(account.id, org, p.config.session_ttl_hours)
        .await
        .map_err(internal)?;
    let session = p
        .store
        .validate_session(&token)
        .await
        .map_err(internal)?
        .ok_or_else(|| internal("the new session did not validate"))?;
    let out = me_json(&p, &session).await?;
    Ok(with_session_cookie(
        &p,
        &headers,
        StatusCode::OK,
        out,
        &token,
    ))
}

async fn logout(State(p): State<P>, headers: HeaderMap) -> Result<Response, ApiError> {
    let token = session_token(&headers).ok_or_else(crate::caller::unauthorized)?;
    let revoked = p.store.revoke_session(&token).await.map_err(internal)?;
    let mut res = Json(json!({"revoked": revoked})).into_response();
    if let Ok(value) = axum::http::HeaderValue::from_str(&clear_session_cookie()) {
        res.headers_mut()
            .insert(axum::http::header::SET_COOKIE, value);
    }
    Ok(res)
}

async fn me(State(p): State<P>, headers: HeaderMap) -> Result<Json<Value>, ApiError> {
    let (session, _) = require_session(&p, &headers).await?;
    Ok(Json(me_json(&p, &session).await?))
}

#[derive(Deserialize)]
struct SignupBody {
    email: String,
    password: String,
    #[serde(default)]
    name: Option<String>,
    /// What [`Placement::for_signup`] reads.
    #[serde(flatten)]
    more: serde_json::Map<String, Value>,
}

async fn signup(
    State(p): State<P>,
    headers: HeaderMap,
    Json(body): Json<SignupBody>,
) -> Result<Response, ApiError> {
    if !p.config.self_signup {
        return Err(err(
            StatusCode::FORBIDDEN,
            "signup_closed",
            "sign-up is off on this server; ask for an invitation",
        ));
    }
    let signup_key = format!("signup:{}", body.email.trim().to_lowercase());
    if p.too_many_failures(&signup_key) {
        return Err(err(
            StatusCode::TOO_MANY_REQUESTS,
            "too_many_attempts",
            "too many sign-up attempts; try again in 15 minutes",
        ));
    }
    check_password(&body.password).map_err(|e| err(StatusCode::BAD_REQUEST, "weak_password", e))?;
    if p.store
        .account_by_email(&body.email)
        .await
        .map_err(internal)?
        .is_some()
    {
        p.note_failure(&signup_key);
        return Err(err(
            StatusCode::CONFLICT,
            "account_exists",
            "an account with this email exists; sign in instead",
        ));
    }
    let hash = hash_password(body.password.clone())
        .await
        .map_err(internal)?;
    let account = p
        .store
        .create_account(&NewAccount {
            email: body.email.clone(),
            display_name: body.name.clone(),
            password_hash: Some(hash),
            platform_admin: false,
        })
        .await
        .map_err(|e| err(StatusCode::BAD_REQUEST, "invalid_account", e.to_string()))?;
    let (org, role) = match &p.parts.placement {
        Some(placement) => placement.for_signup(&p, &account, &body.more).await?,
        None => (
            p.single_org()
                .await
                .map_err(internal)?
                .ok_or_else(|| internal("the organization is missing"))?,
            TenantRole::Member,
        ),
    };
    let pool = p.pool(org).await.map_err(internal)?;
    accounts::add_member(&pool, TenantId::from_uuid(org), &account, role)
        .await
        .map_err(internal)?;
    let token = p
        .store
        .create_session(account.id, Some(org), p.config.session_ttl_hours)
        .await
        .map_err(internal)?;
    let session = p
        .store
        .validate_session(&token)
        .await
        .map_err(internal)?
        .ok_or_else(|| internal("the new session did not validate"))?;
    let out = me_json(&p, &session).await?;
    Ok(with_session_cookie(
        &p,
        &headers,
        StatusCode::CREATED,
        out,
        &token,
    ))
}

/// The key wrong setup codes are counted under (never an email).
const SETUP_ATTEMPTS: &str = "setup code";

#[derive(Deserialize)]
struct SetupBody {
    setup_code: String,
    email: String,
    password: String,
    #[serde(default)]
    name: Option<String>,
    /// The organization's name; unchanged when absent.
    #[serde(default)]
    org_name: Option<String>,
}

/// `POST /api/v1/auth/setup`: the first administrator, while nobody has an
/// account. The setup code the server printed when it started authorizes it;
/// the account administers the server and owns its organization, which it
/// may name. Signed in at once.
async fn setup(
    State(p): State<P>,
    headers: HeaderMap,
    Json(body): Json<SetupBody>,
) -> Result<Response, ApiError> {
    let _one = p.setup_lock.lock().await;
    if !p.setup_required().await.map_err(internal)? {
        return Err(err(
            StatusCode::CONFLICT,
            "already_set_up",
            "this server has its administrator; sign in",
        ));
    }
    if p.too_many_failures(SETUP_ATTEMPTS) {
        return Err(err(
            StatusCode::TOO_MANY_REQUESTS,
            "too_many_attempts",
            "too many wrong setup codes; try again in 15 minutes",
        ));
    }
    if !p.setup_code_matches(&body.setup_code) {
        p.note_failure(SETUP_ATTEMPTS);
        return Err(err(
            StatusCode::FORBIDDEN,
            "wrong_setup_code",
            format!(
                "that is not the setup code: it is printed where the server was started, and in \
                 its log (`{} logs`)",
                crate::program()
            ),
        ));
    }
    p.clear_failures(SETUP_ATTEMPTS);
    check_password(&body.password).map_err(|e| err(StatusCode::BAD_REQUEST, "weak_password", e))?;
    let org_name = body
        .org_name
        .as_deref()
        .map(str::trim)
        .filter(|n| !n.is_empty());
    let hash = hash_password(body.password.clone())
        .await
        .map_err(internal)?;
    let account = p
        .store
        .create_account(&NewAccount {
            email: body.email.clone(),
            display_name: body
                .name
                .as_deref()
                .map(str::trim)
                .filter(|n| !n.is_empty())
                .map(String::from),
            password_hash: Some(hash),
            platform_admin: true,
        })
        .await
        .map_err(|e| err(StatusCode::BAD_REQUEST, "invalid_account", e.to_string()))?;
    // The server's organization: made at start, else now.
    let org = match p.single_org().await.map_err(internal)? {
        Some(org) => org,
        None => {
            create_org_with_unique_slug(
                &p,
                org_name.unwrap_or(p.config.org_name.trim()),
                None,
                Some(account.id),
            )
            .await?
        }
    };
    let pool = p.pool(org).await.map_err(internal)?;
    if let Some(name) = org_name {
        accounts::rename_org(&pool, TenantId::from_uuid(org), name)
            .await
            .map_err(|e| err(StatusCode::BAD_REQUEST, "invalid_name", e.to_string()))?;
        // Its short name follows the name it was given here: the one made at
        // start ("my-organization") was never used, nobody had an account.
        // Kept as it was when another organization has that one.
        let _ = accounts::set_org_slug(
            &pool,
            TenantId::from_uuid(org),
            &accounts::slug_from_name(name),
        )
        .await;
    }
    accounts::add_member(&pool, TenantId::from_uuid(org), &account, TenantRole::Owner)
        .await
        .map_err(internal)?;
    if let Ok(mut code) = p.setup_code.lock() {
        *code = None;
    }
    eprintln!(
        "{product_name} administrator created on the setup screen: {}",
        account.email,
        product_name = korestra_domain::PRODUCT
    );
    let token = p
        .store
        .create_session(account.id, Some(org), p.config.session_ttl_hours)
        .await
        .map_err(internal)?;
    let session = p
        .store
        .validate_session(&token)
        .await
        .map_err(internal)?
        .ok_or_else(|| internal("the new session did not validate"))?;
    let out = me_json(&p, &session).await?;
    Ok(with_session_cookie(
        &p,
        &headers,
        StatusCode::CREATED,
        out,
        &token,
    ))
}

/// Create an organization, adding a short suffix when its short name is taken.
pub async fn create_org_with_unique_slug(
    p: &Platform,
    name: &str,
    slug: Option<&str>,
    created_by: Option<Uuid>,
) -> Result<Uuid, ApiError> {
    let base = match slug.map(str::trim).filter(|s| !s.is_empty()) {
        Some(s) => accounts::normalize_slug(s)
            .map_err(|e| err(StatusCode::BAD_REQUEST, "invalid_slug", e.to_string()))?,
        None => accounts::slug_from_name(name),
    };
    for attempt in 0..6 {
        let candidate = if attempt == 0 {
            base.clone()
        } else {
            let suffix: String = Uuid::new_v4().simple().to_string()[..4].to_string();
            format!("{}-{suffix}", base.trim_end_matches('-'))
        };
        if p.store
            .org_by_slug(&candidate)
            .await
            .map_err(internal)?
            .is_some()
        {
            if slug.is_some() && attempt == 0 {
                return Err(err(
                    StatusCode::CONFLICT,
                    "slug_taken",
                    format!("the short name '{candidate}' is taken"),
                ));
            }
            continue;
        }
        let org = Uuid::new_v4();
        let pool = p.pool(org).await.map_err(internal)?;
        match accounts::create_org(
            &pool,
            TenantId::from_uuid(org),
            name,
            &candidate,
            created_by,
        )
        .await
        {
            Ok(()) => return Ok(org),
            Err(accounts::AccountError::Refused(m)) if m.contains("taken") => continue,
            Err(accounts::AccountError::Refused(m)) => {
                return Err(err(StatusCode::BAD_REQUEST, "invalid_organization", m))
            }
            Err(e) => return Err(internal(e)),
        }
    }
    Err(err(
        StatusCode::CONFLICT,
        "slug_taken",
        "could not find a free short name; give one",
    ))
}

// ---- invitations --------------------------------------------------------------

async fn invite_info(
    State(p): State<P>,
    UrlPath(token): UrlPath<String>,
) -> Result<Json<Value>, ApiError> {
    let invite = p
        .store
        .invite(&token)
        .await
        .map_err(internal)?
        .ok_or_else(gone)?;
    let org = p
        .store
        .org_by_id(invite.org_id)
        .await
        .map_err(internal)?
        .ok_or_else(gone)?;
    let account_exists = match &invite.email {
        Some(e) => p
            .store
            .account_by_email(e)
            .await
            .map_err(internal)?
            .is_some(),
        None => false,
    };
    // The project the invitation names, by name: the person holding the link
    // is the one asked to join it.
    let mut project_name: Option<String> = None;
    if let Some((project, _)) = invite.project {
        if let Ok(pool) = p.pool(invite.org_id).await {
            project_name = sqlx::query_scalar("SELECT name FROM projects WHERE id = $1")
                .bind(project)
                .fetch_optional(&pool)
                .await
                .ok()
                .flatten();
        }
    }
    Ok(Json(json!({
        "org": org_described(&p, &org).await,
        "role": invite.org_role.as_str(),
        "email": invite.email,
        "project_role": invite.project.map(|(_, r)| r.as_str()),
        "project_name": project_name,
        "expires_at": invite.expires_at,
        "account_exists": account_exists,
        "min_password_chars": MIN_PASSWORD_CHARS,
    })))
}

fn gone() -> ApiError {
    err(
        StatusCode::GONE,
        "invitation_closed",
        "this invitation was used, withdrawn or has expired",
    )
}

#[derive(Deserialize, Default)]
struct AcceptBody {
    #[serde(default)]
    email: Option<String>,
    #[serde(default)]
    password: Option<String>,
    #[serde(default)]
    name: Option<String>,
}

fn rank(r: TenantRole) -> u8 {
    match r {
        TenantRole::Owner => 3,
        TenantRole::Admin => 2,
        TenantRole::Member => 1,
    }
}

async fn accept_invite(
    State(p): State<P>,
    headers: HeaderMap,
    UrlPath(token): UrlPath<String>,
    body: Option<Json<AcceptBody>>,
) -> Result<Response, ApiError> {
    let body = body.map(|Json(b)| b).unwrap_or_default();
    let invite = p
        .store
        .invite(&token)
        .await
        .map_err(internal)?
        .ok_or_else(gone)?;
    let org = p
        .store
        .org_by_id(invite.org_id)
        .await
        .map_err(internal)?
        .ok_or_else(gone)?;
    if org.suspended {
        return Err(err(
            StatusCode::FORBIDDEN,
            "organization_suspended",
            "this organization is suspended",
        ));
    }
    let wrong_address = || {
        err(
            StatusCode::FORBIDDEN,
            "invitation_for_another_address",
            "this invitation is for another email address",
        )
    };
    // Signed in already: accept as that account.
    let existing_session = match session_token(&headers) {
        Some(t) => p
            .store
            .validate_session(&t)
            .await
            .map_err(internal)?
            .map(|s| (s, t)),
        None => None,
    };
    let (account, session_token_kept) = match existing_session {
        Some((session, token)) => {
            if let Some(e) = &invite.email {
                if *e != session.account.email {
                    return Err(wrong_address());
                }
            }
            (session.account.clone(), Some((session, token)))
        }
        None => {
            let email = body
                .email
                .as_deref()
                .or(invite.email.as_deref())
                .ok_or_else(|| err(StatusCode::BAD_REQUEST, "email_needed", "give your email"))?;
            let email = accounts::normalize_email(email)
                .map_err(|e| err(StatusCode::BAD_REQUEST, "invalid_email", e.to_string()))?;
            if let Some(bound) = &invite.email {
                if *bound != email {
                    return Err(wrong_address());
                }
            }
            let password = body.password.clone().ok_or_else(|| {
                err(
                    StatusCode::BAD_REQUEST,
                    "password_needed",
                    "choose a password",
                )
            })?;
            let invite_key = format!("invite:{email}");
            if p.too_many_failures(&invite_key) {
                return Err(err(
                    StatusCode::TOO_MANY_REQUESTS,
                    "too_many_attempts",
                    "too many failed attempts; try again in 15 minutes",
                ));
            }
            match p.store.account_by_email(&email).await.map_err(internal)? {
                Some(account) => {
                    if account.is_locked() {
                        return Err(err(
                            StatusCode::TOO_MANY_REQUESTS,
                            "too_many_attempts",
                            "too many failed sign-ins; try again in 15 minutes",
                        ));
                    }
                    // An existing account accepts by proving it is theirs.
                    if account.disabled
                        || !verify_password(password, account.password_hash.clone()).await
                    {
                        p.store
                            .record_login(account.id, false)
                            .await
                            .map_err(internal)?;
                        p.note_failure(&invite_key);
                        return Err(err(
                            StatusCode::UNAUTHORIZED,
                            "sign_in_failed",
                            "this email has an account: give its password",
                        ));
                    }
                    p.clear_failures(&invite_key);
                    (account, None)
                }
                None => {
                    check_password(&password)
                        .map_err(|e| err(StatusCode::BAD_REQUEST, "weak_password", e))?;
                    let hash = hash_password(password).await.map_err(internal)?;
                    let account = p
                        .store
                        .create_account(&NewAccount {
                            email,
                            display_name: body.name.clone(),
                            password_hash: Some(hash),
                            platform_admin: false,
                        })
                        .await
                        .map_err(|e| {
                            err(StatusCode::BAD_REQUEST, "invalid_account", e.to_string())
                        })?;
                    (account, None)
                }
            }
        }
    };
    // One use, decided by the database.
    if !p
        .store
        .mark_invite_used(invite.id, account.id)
        .await
        .map_err(internal)?
    {
        return Err(gone());
    }
    let pool = p.pool(org.id).await.map_err(internal)?;
    let tenant = TenantId::from_uuid(org.id);
    let current = accounts::resolve_member(&pool, account.id)
        .await
        .map_err(internal)?
        .filter(|m| m.status == MembershipStatus::Active);
    let principal = match current {
        // Never a downgrade by invitation.
        Some(m) if rank(m.tenant_role) >= rank(invite.org_role) => m.principal_id,
        _ => accounts::add_member(&pool, tenant, &account, invite.org_role)
            .await
            .map_err(internal)?,
    };
    if let Some((project, role)) = invite.project {
        PgMembershipStore::new(pool.clone())
            .grant_project_role(tenant, ProjectId::from_uuid(project), principal, role, None)
            .await
            .map_err(internal)?;
    }
    p.parts
        .state
        .directory()
        .member_joined(&pool, tenant, principal, invite.project.is_some())
        .await
        .map_err(internal)?;
    let token = match session_token_kept {
        Some((session, token)) => {
            p.store
                .set_session_org(session.session_id, org.id)
                .await
                .map_err(internal)?;
            token
        }
        None => p
            .store
            .create_session(account.id, Some(org.id), p.config.session_ttl_hours)
            .await
            .map_err(internal)?,
    };
    let session = p
        .store
        .validate_session(&token)
        .await
        .map_err(internal)?
        .ok_or_else(|| internal("the session did not validate"))?;
    let out = me_json(&p, &session).await?;
    Ok(with_session_cookie(
        &p,
        &headers,
        StatusCode::OK,
        out,
        &token,
    ))
}

/// An invitation: to whom, with which organization role, and optionally a
/// role on a project.
#[derive(Deserialize)]
pub struct InviteBody {
    #[serde(default)]
    pub email: Option<String>,
    #[serde(default)]
    pub role: Option<String>,
    #[serde(default)]
    pub project_id: Option<Uuid>,
    #[serde(default)]
    pub project_role: Option<String>,
}

/// Make the invitation `body` describes into organization `org`, and its link.
pub async fn make_invite(
    p: &Platform,
    headers: &HeaderMap,
    org: Uuid,
    pool: &PgPool,
    body: &InviteBody,
    invited_by: Uuid,
    may_invite_owner: bool,
) -> Result<Value, ApiError> {
    let role = match body.role.as_deref().map(str::trim) {
        None | Some("") => TenantRole::Member,
        Some(r) => TenantRole::parse(r).ok_or_else(|| {
            err(
                StatusCode::BAD_REQUEST,
                "invalid_role",
                "owner, admin or member",
            )
        })?,
    };
    if role == TenantRole::Owner && !may_invite_owner {
        return Err(err(
            StatusCode::FORBIDDEN,
            "owner_invites_owner",
            "only an owner may invite an owner",
        ));
    }
    let project = match (body.project_id, body.project_role.as_deref()) {
        (None, None) => None,
        (Some(id), role) => {
            let role = ProjectRole::parse(role.unwrap_or("reader")).ok_or_else(|| {
                err(
                    StatusCode::BAD_REQUEST,
                    "invalid_project_role",
                    "project_admin, reviewer, contributor or reader",
                )
            })?;
            let exists: bool =
                sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM projects WHERE id = $1)")
                    .bind(id)
                    .fetch_one(pool)
                    .await
                    .map_err(internal)?;
            if !exists {
                return Err(err(
                    StatusCode::NOT_FOUND,
                    "no_such_project",
                    "that project is not in this organization",
                ));
            }
            Some((id, role))
        }
        (None, Some(_)) => {
            return Err(err(
                StatusCode::BAD_REQUEST,
                "project_needed",
                "a project role needs project_id",
            ))
        }
    };
    let email = body
        .email
        .as_deref()
        .map(str::trim)
        .filter(|e| !e.is_empty())
        .map(accounts::normalize_email)
        .transpose()
        .map_err(|e| err(StatusCode::BAD_REQUEST, "invalid_email", e.to_string()))?;
    let token = p
        .store
        .create_invite(&NewInvite {
            org_id: org,
            email: email.clone(),
            org_role: role,
            project,
            invited_by: Some(invited_by),
            ttl_hours: INVITE_HOURS,
        })
        .await
        .map_err(internal)?;
    Ok(json!({
        "invite_url": p.invite_url(headers, &token),
        "email": email,
        "role": role.as_str(),
        "expires_in_hours": INVITE_HOURS,
    }))
}

// ---- passwords ------------------------------------------------------------------

#[derive(Deserialize)]
struct PasswordBody {
    #[serde(default)]
    current: Option<String>,
    new: String,
}

async fn change_password(
    State(p): State<P>,
    headers: HeaderMap,
    Json(body): Json<PasswordBody>,
) -> Result<Json<Value>, ApiError> {
    let (session, _) = require_session(&p, &headers).await?;
    if session.account.password_hash.is_some() {
        let current = body.current.clone().unwrap_or_default();
        if !verify_password(current, session.account.password_hash.clone()).await {
            return Err(err(
                StatusCode::FORBIDDEN,
                "wrong_password",
                "your current password does not match",
            ));
        }
    }
    check_password(&body.new).map_err(|e| err(StatusCode::BAD_REQUEST, "weak_password", e))?;
    let hash = hash_password(body.new).await.map_err(internal)?;
    p.store
        .set_password(session.account.id, &hash)
        .await
        .map_err(internal)?;
    // Every OTHER session ends: a changed password locks out whoever else
    // had it.
    let ended = p
        .store
        .revoke_account_sessions(session.account.id, Some(session.session_id))
        .await
        .map_err(internal)?;
    Ok(Json(
        json!({"changed": true, "other_sessions_ended": ended}),
    ))
}

async fn reset_info(
    State(p): State<P>,
    UrlPath(token): UrlPath<String>,
) -> Result<Json<Value>, ApiError> {
    let account = p
        .store
        .password_reset_account(&token)
        .await
        .map_err(internal)?
        .ok_or_else(|| {
            err(
                StatusCode::GONE,
                "reset_closed",
                "this reset link was used or expired",
            )
        })?;
    let account = p
        .store
        .account(account)
        .await
        .map_err(internal)?
        .ok_or_else(|| err(StatusCode::GONE, "reset_closed", "the account is gone"))?;
    Ok(Json(
        json!({"email": account.email, "min_password_chars": MIN_PASSWORD_CHARS}),
    ))
}

#[derive(Deserialize)]
struct ResetBody {
    password: String,
}

async fn reset_password(
    State(p): State<P>,
    UrlPath(token): UrlPath<String>,
    Json(body): Json<ResetBody>,
) -> Result<Json<Value>, ApiError> {
    check_password(&body.password).map_err(|e| err(StatusCode::BAD_REQUEST, "weak_password", e))?;
    let account = p
        .store
        .consume_password_reset(&token)
        .await
        .map_err(internal)?
        .ok_or_else(|| {
            err(
                StatusCode::GONE,
                "reset_closed",
                "this reset link was used or expired",
            )
        })?;
    let hash = hash_password(body.password).await.map_err(internal)?;
    p.store
        .set_password(account, &hash)
        .await
        .map_err(internal)?;
    p.store
        .revoke_account_sessions(account, None)
        .await
        .map_err(internal)?;
    Ok(Json(json!({"changed": true})))
}

// ---------------------------------------------------------------------------
// The organization's administration (owner / admin)
// ---------------------------------------------------------------------------

/// The members of organization `org`, with their roles and invitations.
pub async fn members_json(p: &Platform, org: Uuid, pool: &PgPool) -> Result<Value, ApiError> {
    let members = accounts::list_members(pool).await.map_err(internal)?;
    let invites = p.store.invites_for_org(org).await.map_err(internal)?;
    let projects: HashMap<Uuid, String> =
        sqlx::query_as::<_, (Uuid, String)>("SELECT id, name FROM projects")
            .fetch_all(pool)
            .await
            .map_err(internal)?
            .into_iter()
            .collect();
    Ok(json!({
        "members": members.iter().map(|m| json!({
            "principal_id": m.principal_id,
            "account_id": m.account_id,
            "email": m.email,
            "display_name": m.display_name,
            "role": m.role.as_str(),
            "status": m.status.as_str(),
            "sign_in": if m.issuer == accounts::BUILT_IN_ISSUER { "password" } else { "single_sign_on" },
            "projects": m.projects.iter().map(|(id, role)| json!({
                "project_id": id,
                "name": projects.get(id),
                "role": role.as_str(),
            })).collect::<Vec<_>>(),
        })).collect::<Vec<_>>(),
        "invites": invites.iter()
            .filter(|i| i.used_at.is_none() && i.revoked_at.is_none() && i.expires_at > chrono::Utc::now())
            .map(|i| json!({
                "id": i.id,
                "email": i.email,
                "role": i.org_role.as_str(),
                "project": i.project.map(|(id, r)| json!({"project_id": id, "name": projects.get(&id), "role": r.as_str()})),
                "created_at": i.created_at,
                "expires_at": i.expires_at,
            })).collect::<Vec<_>>(),
    }))
}

async fn org_view(State(p): State<P>, headers: HeaderMap) -> Result<Json<Value>, ApiError> {
    let in_org = require_org(&p, &headers).await?;
    let info = p
        .store
        .org_by_id(in_org.rt.org)
        .await
        .map_err(internal)?
        .ok_or_else(|| internal("organization vanished"))?;
    let mut out = json!({
        "org": org_described(&p, &info).await,
        "role": in_org.member.tenant_role.as_str(),
    });
    if require_org_admin(&in_org).is_ok() {
        let members = members_json(&p, in_org.rt.org, &in_org.rt.pool).await?;
        out["members"] = members["members"].clone();
        out["invites"] = members["invites"].clone();
    }
    Ok(Json(out))
}

/// `GET /api/v1/org/model` — the organization's model:
/// every
/// setting to its owners and admins (keys as the mask); to members, whether
/// one is set and used by projects.
async fn org_model(State(p): State<P>, headers: HeaderMap) -> Result<Json<Value>, ApiError> {
    let in_org = require_org(&p, &headers).await?;
    let manage = require_org_admin(&in_org).is_ok();
    crate::settings::org_model_view(&in_org.rt.pool, in_org.rt.org, manage)
        .await
        .map(Json)
        .map_err(internal)
}

/// `PUT /api/v1/org/model` `{"settings": {"LLM_API_KEY": "…",
/// "KORESTRA_ORG_MODEL_INHERIT": "off", …}}` — owners and admins.
async fn org_put_model(
    State(p): State<P>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiError> {
    let in_org = require_org(&p, &headers).await?;
    require_org_admin(&in_org)?;
    let changes = body
        .get("settings")
        .and_then(Value::as_object)
        .ok_or_else(|| {
            err(
                StatusCode::BAD_REQUEST,
                "invalid_setting",
                "expected {\"settings\": {NAME: value}}",
            )
        })?;
    let changed = crate::settings::save_org(
        &in_org.rt.pool,
        in_org.rt.org,
        changes,
        Some(*in_org.member.principal_id.as_uuid()),
    )
    .await
    .map_err(|e| err(StatusCode::BAD_REQUEST, "invalid_setting", e))?;
    Ok(Json(json!({"changed": changed})))
}

/// `POST /api/v1/org/model/test` — the organization model's provider list,
/// for the model picker.
async fn org_test_model(State(p): State<P>, headers: HeaderMap) -> Result<Json<Value>, ApiError> {
    let in_org = require_org(&p, &headers).await?;
    require_org_admin(&in_org)?;
    let values: HashMap<String, String> = crate::settings::load_org(&in_org.rt.pool, in_org.rt.org)
        .await
        .map_err(internal)?
        .into_iter()
        .filter(|(k, _)| crate::settings::MODEL_LAYER.contains(&k.as_str()))
        .collect();
    let scope = crate::settings::ProjectScope::stored(in_org.rt.org, None, values);
    crate::settings::scoped(scope, crate::llm::model_list())
        .await
        .map(Json)
        .map_err(|(code, error, detail)| err(code, error, detail))
}

#[derive(Deserialize)]
struct RenameBody {
    name: String,
}

async fn org_rename(
    State(p): State<P>,
    headers: HeaderMap,
    Json(body): Json<RenameBody>,
) -> Result<Json<Value>, ApiError> {
    let in_org = require_org(&p, &headers).await?;
    require_org_admin(&in_org)?;
    accounts::rename_org(
        &in_org.rt.pool,
        TenantId::from_uuid(in_org.rt.org),
        &body.name,
    )
    .await
    .map_err(|e| err(StatusCode::BAD_REQUEST, "invalid_name", e.to_string()))?;
    Ok(Json(json!({"renamed": true})))
}

async fn org_invite(
    State(p): State<P>,
    headers: HeaderMap,
    Json(body): Json<InviteBody>,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    let in_org = require_org(&p, &headers).await?;
    require_org_admin(&in_org)?;
    let out = make_invite(
        &p,
        &headers,
        in_org.rt.org,
        &in_org.rt.pool,
        &body,
        in_org.session.account.id,
        in_org.member.tenant_role == TenantRole::Owner,
    )
    .await?;
    Ok((StatusCode::CREATED, Json(out)))
}

async fn org_revoke_invite(
    State(p): State<P>,
    headers: HeaderMap,
    UrlPath(id): UrlPath<Uuid>,
) -> Result<Json<Value>, ApiError> {
    let in_org = require_org(&p, &headers).await?;
    require_org_admin(&in_org)?;
    let revoked = p
        .store
        .revoke_invite(in_org.rt.org, id)
        .await
        .map_err(internal)?;
    Ok(Json(json!({"revoked": revoked})))
}

/// A new organization role.
#[derive(Deserialize)]
pub struct RoleBody {
    pub role: String,
}

async fn member_role(pool: &PgPool, principal: Uuid) -> Result<Option<TenantRole>, ApiError> {
    Ok(sqlx::query_scalar::<_, String>(
        "SELECT role FROM memberships WHERE principal_id = $1 AND status = 'active'",
    )
    .bind(principal)
    .fetch_optional(pool)
    .await
    .map_err(internal)?
    .and_then(|r| TenantRole::parse(&r)))
}

/// Change a member's organization role. Only an owner makes or unmakes an
/// owner, and the last owner stays (enforced transactionally in storage).
pub async fn change_role(
    pool: &PgPool,
    org: Uuid,
    actor_role: TenantRole,
    principal: Uuid,
    role: TenantRole,
) -> Result<(), ApiError> {
    PgMembershipStore::new(pool.clone())
        .change_tenant_role(
            TenantId::from_uuid(org),
            actor_role,
            PrincipalId::from_uuid(principal),
            role,
        )
        .await
        .map_err(|e| match e {
            korestra_storage::membership::MembershipError::NoMembership => err(
                StatusCode::NOT_FOUND,
                "no_such_member",
                "no active member with that id",
            ),
            korestra_storage::membership::MembershipError::OwnerOnly => err(
                StatusCode::FORBIDDEN,
                "owner_only",
                "only an owner makes or unmakes an owner",
            ),
            korestra_storage::membership::MembershipError::LastOwner => err(
                StatusCode::CONFLICT,
                "last_owner",
                "an organization keeps at least one owner",
            ),
            other => internal(other),
        })
}

/// Remove a member from the organization; the last owner stays (enforced
/// transactionally in storage).
pub async fn remove_member(
    pool: &PgPool,
    org: Uuid,
    actor_role: TenantRole,
    actor: Option<Uuid>,
    principal: Uuid,
) -> Result<u64, ApiError> {
    PgMembershipStore::new(pool.clone())
        .deprovision_checked(
            TenantId::from_uuid(org),
            actor_role,
            actor.map(PrincipalId::from_uuid),
            PrincipalId::from_uuid(principal),
        )
        .await
        .map_err(|e| match e {
            korestra_storage::membership::MembershipError::NoMembership => err(
                StatusCode::NOT_FOUND,
                "no_such_member",
                "no active member with that id",
            ),
            korestra_storage::membership::MembershipError::OwnerOnly => err(
                StatusCode::FORBIDDEN,
                "owner_only",
                "only an owner removes an owner",
            ),
            korestra_storage::membership::MembershipError::LastOwner => err(
                StatusCode::CONFLICT,
                "last_owner",
                "an organization keeps at least one owner",
            ),
            other => internal(other),
        })
}

async fn org_set_role(
    State(p): State<P>,
    headers: HeaderMap,
    UrlPath(principal): UrlPath<Uuid>,
    Json(body): Json<RoleBody>,
) -> Result<Json<Value>, ApiError> {
    let in_org = require_org(&p, &headers).await?;
    require_org_admin(&in_org)?;
    let role = TenantRole::parse(body.role.trim()).ok_or_else(|| {
        err(
            StatusCode::BAD_REQUEST,
            "invalid_role",
            "owner, admin or member",
        )
    })?;
    change_role(
        &in_org.rt.pool,
        in_org.rt.org,
        in_org.member.tenant_role,
        principal,
        role,
    )
    .await?;
    Ok(Json(json!({"role": role.as_str()})))
}

async fn org_remove_member(
    State(p): State<P>,
    headers: HeaderMap,
    UrlPath(principal): UrlPath<Uuid>,
) -> Result<Json<Value>, ApiError> {
    let in_org = require_org(&p, &headers).await?;
    require_org_admin(&in_org)?;
    let ended = remove_member(
        &in_org.rt.pool,
        in_org.rt.org,
        in_org.member.tenant_role,
        Some(*in_org.member.principal_id.as_uuid()),
        principal,
    )
    .await?;
    Ok(Json(json!({"removed": true, "sessions_ended": ended})))
}

// ---------------------------------------------------------------------------
// The Korestra administrator
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// Dispatch
// ---------------------------------------------------------------------------

async fn healthz() -> Json<Value> {
    Json(json!({"status": "ok", "application": "korestra", "mode": "shared"}))
}

async fn readyz(State(p): State<P>) -> (StatusCode, Json<Value>) {
    match sqlx::query_scalar::<_, i32>("SELECT 1")
        .fetch_one(p.store.pool())
        .await
    {
        Ok(_) => (StatusCode::OK, Json(json!({"status": "ready"}))),
        Err(e) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"status": "not_ready", "detail": e.to_string()})),
        ),
    }
}

struct Web {
    platform: P,
    dist: Option<PathBuf>,
}

/// Every route this layer does not answer itself: an API request goes to
/// the organization the session works in; anything else is the web UI.
async fn dispatch(State(web): State<Arc<Web>>, req: Request) -> Response {
    let p = &web.platform;
    let path = req.uri().path().to_string();
    if !path.starts_with("/api/") {
        return match &web.dist {
            Some(dist) => tower_http::services::ServeDir::new(dist)
                .fallback(tower_http::services::ServeFile::new(
                    dist.join("index.html"),
                ))
                .oneshot(req)
                .await
                .map(IntoResponse::into_response)
                .unwrap_or_else(|e| internal(e).into_response()),
            None => crate::launch::ui_not_built().await.into_response(),
        };
    }
    if let Err(e) = csrf(req.method(), req.headers(), &p.public_base()) {
        return e.into_response();
    }
    // Before signing in, the page asks what mode it is in.
    if path == "/api/v1/health/dependencies" && session_token(req.headers()).is_none() {
        let mut out = json!({
            "mode": "shared",
            "signed_in": false,
            "self_signup": p.config.self_signup,
        });
        if let Some(placement) = &p.parts.placement {
            for (key, value) in placement.describe() {
                out[key] = value;
            }
        }
        return Json(out).into_response();
    }
    let in_org = match require_org(p, req.headers()).await {
        Ok(o) => o,
        Err(e) => return e.into_response(),
    };
    let caller = Caller {
        context: RequestContext::new(in_org.member.tenant_id, in_org.member.principal_id),
        principal: CallerPrincipal::Human(Box::new(in_org.member)),
    };
    let mut req = req;
    req.extensions_mut().insert(caller);
    match in_org.rt.router.clone().oneshot(req).await {
        Ok(resp) => resp,
        Err(never) => match never {},
    }
}

/// The shared-mode router: sign-in, administration, and dispatch to
/// organizations. `web_dist` serves the built UI.
pub fn platform_router(platform: P, web_dist: Option<&Path>) -> Router {
    let mut sign_in = Router::new();
    for method in &platform.parts.sign_in {
        sign_in = sign_in.merge(method.routes());
    }
    let api = sign_in
        .route("/healthz", get(healthz))
        .route("/readyz", get(readyz))
        .route("/api/v1/auth/config", get(auth_config))
        .route("/api/v1/auth/login", post(login))
        .route("/api/v1/auth/logout", post(logout))
        .route("/api/v1/auth/me", get(me))
        .route("/api/v1/auth/signup", post(signup))
        .route("/api/v1/auth/setup", post(setup))
        .route("/api/v1/auth/password", post(change_password))
        .route("/api/v1/auth/invite/{token}", get(invite_info))
        .route("/api/v1/auth/invite/{token}/accept", post(accept_invite))
        .route(
            "/api/v1/auth/reset/{token}",
            get(reset_info).post(reset_password),
        )
        .route("/api/v1/platform/sign-in-apps", get(sign_in_apps))
        .route(
            "/api/v1/platform/sign-in-apps/{platform}",
            axum::routing::put(put_sign_in_app),
        )
        .route("/api/v1/org", get(org_view).patch(org_rename))
        .route("/api/v1/org/model", get(org_model).put(org_put_model))
        .route("/api/v1/org/model/test", post(org_test_model))
        .route("/api/v1/org/invites", post(org_invite))
        .route(
            "/api/v1/org/invites/{id}",
            axum::routing::delete(org_revoke_invite),
        )
        .route(
            "/api/v1/org/members/{principal}",
            patch(org_set_role).delete(org_remove_member),
        )
        // A connector sign-in coming back: no session, the one-use `state`
        // authorizes it.
        .route(
            "/api/v1/connectors/{id}/oauth/callback",
            get(crate::connector_oauth::callback),
        )
        // MCP OAuth 2.1 Authorization Server + Streamable HTTP /mcp endpoint.
        .merge(crate::mcp_oauth::shared_routes(platform.clone()))
        .layer(axum::middleware::from_fn_with_state(
            platform.clone(),
            platform_csrf,
        ))
        .with_state(platform.clone());
    // The routes the parts add to the server as a whole.
    let api = platform
        .parts
        .routes
        .iter()
        .fold(api, |api, more| api.merge(more(platform.clone())));
    let web = Arc::new(Web {
        platform,
        dist: web_dist.filter(|d| d.is_dir()).map(Path::to_path_buf),
    });
    let around = web.platform.parts.state.clone();
    let app = api
        .fallback_service(Router::new().fallback(dispatch).with_state(web))
        .layer(axum::middleware::from_fn(
            crate::launch::static_cache_headers,
        ));
    // What another program puts around every route.
    around.wrap(app)
}

// ---------------------------------------------------------------------------
// Sign-in apps for connectors
// ---------------------------------------------------------------------------

/// The owner the server's own sealed values are kept under.
pub const PLATFORM_OWNER: &str = "platform";

/// The names of a sign-in app's client id and secret for `platform`.
pub fn app_names(platform: &str) -> (String, String) {
    let p = platform.to_ascii_uppercase();
    (
        format!("KORESTRA_{p}_CLIENT_ID"),
        format!("KORESTRA_{p}_CLIENT_SECRET"),
    )
}

/// The apps the administrator set: `platform → (client id, secret)`.
pub async fn load_sign_in_apps(
    pool: &PgPool,
) -> Result<std::collections::BTreeMap<String, (String, Option<String>)>, String> {
    let rows: Vec<(String, Option<String>, Option<Vec<u8>>)> =
        sqlx::query_as("SELECT name, value, sealed FROM platform_settings")
            .fetch_all(pool)
            .await
            .map_err(|e| e.to_string())?;
    let key = crate::connections::secrets_key(false).ok();
    let mut out = std::collections::BTreeMap::new();
    for (platform, _) in crate::connector_oauth::PLATFORMS {
        let (id_name, secret_name) = app_names(platform);
        let id = rows
            .iter()
            .find(|(n, _, _)| *n == id_name)
            .and_then(|(_, v, _)| v.clone())
            .filter(|v| !v.is_empty());
        let secret = rows
            .iter()
            .find(|(n, _, _)| *n == secret_name)
            .and_then(|(_, _, sealed)| sealed.as_ref())
            .and_then(|b| {
                key.as_ref().and_then(|k| {
                    crate::connections::open_with(k, Uuid::nil(), PLATFORM_OWNER, &secret_name, b)
                })
            });
        if let Some(id) = id {
            out.insert(platform.to_string(), (id, secret));
        }
    }
    Ok(out)
}

/// `GET /api/v1/platform/sign-in-apps` — each platform's app for the
/// connectors' Sign in buttons: whether one is set and the callback address
/// to register. The server's administrator only; never a secret.
async fn sign_in_apps(State(p): State<P>, headers: HeaderMap) -> Result<Json<Value>, ApiError> {
    require_admin(&p, &headers).await?;
    let stored = load_sign_in_apps(p.store.pool()).await.map_err(internal)?;
    let apps: Vec<Value> = crate::connector_oauth::PLATFORMS
        .iter()
        .map(|(id, name)| {
            json!({
                "platform": id,
                "name": name,
                "client_id": stored.get(*id).map(|(c, _)| c.clone()),
                "secret_set": stored.get(*id).is_some_and(|(_, s)| s.is_some()),
                "callback_url": format!(
                    "{}{}",
                    external_origin(&p.public_base(), &headers),
                    crate::connector_oauth::callback_path(id)
                ),
                "connectors": crate::connectors::CONNECTORS
                    .iter()
                    .filter(|c| c.oauth.is_some_and(|o| o.platform == *id))
                    .map(|c| json!({
                        "id": c.id,
                        "name": c.name,
                        "scopes": c.oauth.map(|o| crate::connector_oauth::scopes(&o)),
                        "register_at": c.oauth.map(|o| o.register_at),
                        "docs": c.oauth.map(|o| o.docs),
                    }))
                    .collect::<Vec<_>>(),
            })
        })
        .collect();
    Ok(Json(json!({"apps": apps})))
}

#[derive(Debug, Deserialize)]
struct SignInAppBody {
    client_id: Option<String>,
    client_secret: Option<String>,
}

/// `PUT /api/v1/platform/sign-in-apps/{platform}` `{client_id, client_secret}`
/// — an empty value removes it; the masked secret keeps the stored one.
async fn put_sign_in_app(
    State(p): State<P>,
    headers: HeaderMap,
    UrlPath(platform): UrlPath<String>,
    Json(body): Json<SignInAppBody>,
) -> Result<Json<Value>, ApiError> {
    require_admin(&p, &headers).await?;
    if !crate::connector_oauth::PLATFORMS
        .iter()
        .any(|(id, _)| *id == platform)
    {
        return Err(err(StatusCode::BAD_REQUEST, "unknown_platform", platform));
    }
    let (id_name, secret_name) = app_names(&platform);
    let pool = p.store.pool();
    if let Some(id) = body.client_id.as_deref().map(str::trim) {
        if id.contains(char::is_whitespace) {
            return Err(err(
                StatusCode::BAD_REQUEST,
                "bad_client_id",
                "a client id has no spaces",
            ));
        }
        if id.is_empty() {
            sqlx::query("DELETE FROM platform_settings WHERE name = $1")
                .bind(&id_name)
                .execute(pool)
                .await
                .map_err(internal)?;
        } else {
            sqlx::query(
                "INSERT INTO platform_settings (name, value, updated_at) VALUES ($1, $2, NOW())
                 ON CONFLICT (name) DO UPDATE SET value = EXCLUDED.value, sealed = NULL,
                                                  updated_at = NOW()",
            )
            .bind(&id_name)
            .bind(id)
            .execute(pool)
            .await
            .map_err(internal)?;
        }
    }
    if let Some(secret) = body.client_secret.as_deref().map(str::trim) {
        if secret.is_empty() {
            sqlx::query("DELETE FROM platform_settings WHERE name = $1")
                .bind(&secret_name)
                .execute(pool)
                .await
                .map_err(internal)?;
        } else if secret != crate::settings::MASK {
            let key = crate::connections::secrets_key(true).map_err(internal)?;
            let sealed = crate::connections::seal_with(
                &key,
                Uuid::nil(),
                PLATFORM_OWNER,
                &secret_name,
                secret,
            )
            .map_err(internal)?;
            sqlx::query(
                "INSERT INTO platform_settings (name, sealed, updated_at) VALUES ($1, $2, NOW())
                 ON CONFLICT (name) DO UPDATE SET sealed = EXCLUDED.sealed, value = NULL,
                                                  updated_at = NOW()",
            )
            .bind(&secret_name)
            .bind(sealed)
            .execute(pool)
            .await
            .map_err(internal)?;
        }
    }
    crate::connector_oauth::set_admin_apps(load_sign_in_apps(pool).await.map_err(internal)?);
    Ok(Json(json!({"platform": platform})))
}

/// CSRF on the platform's own routes (the organization router checks its own).
pub async fn platform_csrf(
    State(p): State<P>,
    req: Request<Body>,
    next: axum::middleware::Next,
) -> Response {
    let path = req.uri().path();
    // Cookie-less OAuth 2.1 and Bearer-authenticated MCP protocol endpoints
    // accept cross-origin MCP clients (web IDEs, browser tools, CLI).
    if !crate::mcp_oauth::is_oauth_or_mcp_protocol_path(path) {
        if let Err(e) = csrf(req.method(), req.headers(), &p.public_base()) {
            return e.into_response();
        }
    }
    next.run(req).await
}

// ---------------------------------------------------------------------------
// Inside an organization: a project's members, and the project scope
// ---------------------------------------------------------------------------

/// The project a request is about: `/api/v1/projects/{id}/…`, else a
/// `project` query parameter (the model list, MCP servers, tools).
pub fn project_of(path: &str, query: Option<&str>) -> Option<Uuid> {
    if let Some(rest) = path.strip_prefix("/api/v1/projects/") {
        if let Some(id) = rest.split('/').next().and_then(|s| s.parse().ok()) {
            return Some(id);
        }
    }
    query?.split('&').find_map(|kv| {
        let (k, v) = kv.split_once('=')?;
        matches!(k, "project" | "project_id")
            .then(|| v.parse().ok())
            .flatten()
    })
}

/// Shared-mode middleware inside an organization router: when a request is
/// about a project the caller holds a role in, that project's settings are
/// in force for it (and for anything it starts). Never values kept for one
/// person: those reach only that person's chat turns.
pub async fn project_scope_layer(
    State(state): State<AppState>,
    req: Request<Body>,
    next: axum::middleware::Next,
) -> Response {
    let project = project_of(req.uri().path(), req.uri().query());
    let caller = req.extensions().get::<Caller>().cloned();
    let (Some(project), Some(caller), Some(pool)) = (project, caller, state.pg.clone()) else {
        return next.run(req).await;
    };
    let pid = ProjectId::from_uuid(project);
    if state
        .authorize(
            &caller,
            Some(pid),
            korestra_domain::authz::Action::ReadContent,
        )
        .await
        .is_err()
    {
        // No role: no settings. The handler refuses on its own.
        return next.run(req).await;
    }
    match crate::settings::project_scope(&pool, *caller.context.tenant_id.as_uuid(), project, None)
        .await
    {
        Ok(scope) => crate::settings::scoped(scope, next.run(req)).await,
        Err(e) => internal(e).into_response(),
    }
}

#[derive(Deserialize)]
pub struct ProjectMemberBody {
    pub role: String,
}

/// May `caller` grant roles on `project`: the organization's administrators
/// and the project's own.
pub async fn may_manage_project_members(
    state: &AppState,
    caller: &Caller,
    project: ProjectId,
) -> Result<(), ApiError> {
    if state
        .authorize(caller, None, korestra_domain::authz::Action::ManageMembers)
        .await
        .is_ok()
    {
        return Ok(());
    }
    state
        .authorize(
            caller,
            Some(project),
            korestra_domain::authz::Action::ManageProjectSettings,
        )
        .await
}

/// `GET /api/v1/projects/{id}/members` — who holds a role, and who could.
pub async fn project_members(
    State(state): State<AppState>,
    caller: Caller,
    UrlPath(id): UrlPath<Uuid>,
) -> Result<Json<Value>, ApiError> {
    let project = ProjectId::from_uuid(id);
    // Who works on a project: for its members and for whoever grants its
    // roles.
    if state
        .authorize(
            &caller,
            Some(project),
            korestra_domain::authz::Action::ReadContent,
        )
        .await
        .is_err()
    {
        may_manage_project_members(&state, &caller, project).await?;
    }
    let pool = state.pg.as_ref().ok_or_else(|| internal("no ledger"))?;
    let holders = accounts::project_members(pool, project)
        .await
        .map_err(internal)?;
    let manage = may_manage_project_members(&state, &caller, project)
        .await
        .is_ok();
    let mut out = json!({
        "project_id": id,
        "can_manage": manage,
        "members": holders.iter().map(|(p, email, name, role)| json!({
            "principal_id": p, "email": email, "display_name": name, "role": role.as_str(),
        })).collect::<Vec<_>>(),
    });
    if manage {
        let everyone = accounts::list_members(pool).await.map_err(internal)?;
        out["org_members"] = json!(everyone
            .iter()
            .filter(|m| m.status == MembershipStatus::Active)
            .map(|m| json!({"principal_id": m.principal_id, "email": m.email, "display_name": m.display_name}))
            .collect::<Vec<_>>());
    }
    Ok(Json(out))
}

/// Is `principal` the project's only active project admin?
pub async fn last_project_admin(
    pool: &PgPool,
    project: Uuid,
    principal: Uuid,
) -> Result<bool, ApiError> {
    let (is_admin, others): (Option<bool>, i64) = sqlx::query_as(
        "SELECT bool_or(principal_id = $2), count(*) FILTER (WHERE principal_id <> $2)
           FROM project_memberships
          WHERE project_id = $1 AND role = 'project_admin' AND status = 'active'",
    )
    .bind(project)
    .bind(principal)
    .fetch_one(pool)
    .await
    .map_err(internal)?;
    Ok(is_admin.unwrap_or(false) && others == 0)
}

/// `PUT /api/v1/projects/{id}/members/{principal}` `{"role": …}`.
pub async fn set_project_member(
    State(state): State<AppState>,
    caller: Caller,
    UrlPath((id, principal)): UrlPath<(Uuid, Uuid)>,
    Json(body): Json<ProjectMemberBody>,
) -> Result<Json<Value>, ApiError> {
    let project = ProjectId::from_uuid(id);
    may_manage_project_members(&state, &caller, project).await?;
    let role = ProjectRole::parse(body.role.trim()).ok_or_else(|| {
        err(
            StatusCode::BAD_REQUEST,
            "invalid_project_role",
            "project_admin, reviewer, contributor or reader",
        )
    })?;
    let shared = state
        .shared
        .as_ref()
        .ok_or_else(crate::caller::unauthorized)?;
    let pool = state.pg.as_ref().ok_or_else(|| internal("no ledger"))?;
    member_role(pool, principal).await?.ok_or_else(|| {
        err(
            StatusCode::NOT_FOUND,
            "no_such_member",
            "not an active member",
        )
    })?;
    // A project keeps one project admin: the last one is not demoted.
    if role != ProjectRole::ProjectAdmin && last_project_admin(pool, id, principal).await? {
        return Err(err(
            StatusCode::CONFLICT,
            "last_project_admin",
            "a project keeps at least one project admin: make someone else project admin first",
        ));
    }
    shared
        .members
        .grant_project_role(
            caller.context.tenant_id,
            project,
            PrincipalId::from_uuid(principal),
            role,
            Some(caller.context.principal_id),
        )
        .await
        .map_err(internal)?;
    Ok(Json(json!({"role": role.as_str()})))
}

#[cfg(test)]
mod secrets_key_refusal_tests {
    use super::*;

    /// A set `KORESTRA_SECRETS_KEY` over a database sealed with the key file is
    /// named, with what to remove.
    #[test]
    fn a_secrets_key_that_shadows_the_key_file_is_named() {
        let path = std::path::Path::new(".korestra-data/secrets.key");
        let said = secrets_key_refusal(true, true, path).expect("named");
        assert!(said.contains("Remove KORESTRA_SECRETS_KEY"), "{said}");
        assert!(said.contains(".korestra-data/secrets.key"), "{said}");
        assert_eq!(secrets_key_refusal(false, true, path), None);
        assert_eq!(secrets_key_refusal(true, false, path), None);
    }
}

#[cfg(test)]
mod session_cookie_tests {
    use super::*;

    fn with_cookie(value: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(axum::http::header::COOKIE, value.parse().unwrap());
        headers
    }

    #[test]
    fn the_session_cookie_is_read_among_others() {
        assert_eq!(
            cookie_token(&with_cookie(&format!("theme=dark; {SESSION_COOKIE}=abc"))).as_deref(),
            Some("abc")
        );
        assert_eq!(cookie_token(&with_cookie("theme=dark")), None);
    }
}

#[cfg(test)]
mod public_url_tests {
    use super::*;
    use axum::http::HeaderMap;

    fn config(public_url: &str) -> PlatformConfig {
        PlatformConfig {
            org_name: "Org".into(),
            self_signup: false,
            admin_email: None,
            admin_password: None,
            public_url: public_url.into(),
            allow_http: false,
            session_ttl_hours: 12,
            data_dir: std::path::PathBuf::from("/tmp"),
            object_master_key: "0".repeat(64),
        }
    }

    fn hdrs(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut headers = HeaderMap::new();
        for (name, value) in pairs {
            headers.insert(
                axum::http::HeaderName::from_bytes(name.as_bytes()).unwrap(),
                axum::http::HeaderValue::from_str(value).unwrap(),
            );
        }
        headers
    }

    #[test]
    fn shared_mode_starts_without_a_public_url() {
        assert!(config("").validate().is_ok());
        assert!(config("https://memory.example.com").validate().is_ok());
        assert!(config("http://127.0.0.1:8787").validate().is_ok());
        // A pinned network HTTP URL is still refused unless KORESTRA_ALLOW_HTTP is on.
        let err = config("http://10.0.0.5:8787").validate().unwrap_err();
        assert!(err.contains("plain HTTP"), "{err}");
    }

    #[test]
    fn an_unpinned_server_accepts_each_browser_address() {
        let direct = hdrs(&[
            ("host", "10.0.0.5:8787"),
            ("origin", "http://10.0.0.5:8787"),
        ]);
        assert!(origin_allowed("http://10.0.0.5:8787", &direct, ""));
        let local = hdrs(&[
            ("host", "localhost:8787"),
            ("origin", "http://localhost:8787"),
        ]);
        assert!(origin_allowed("http://localhost:8787", &local, ""));
        let named = hdrs(&[
            ("host", "vm.example:8443"),
            ("origin", "https://vm.example:8443"),
        ]);
        assert!(origin_allowed("https://vm.example:8443", &named, ""));
        let proxied = hdrs(&[
            ("host", "memory.example.com"),
            ("origin", "https://memory.example.com"),
        ]);
        assert!(origin_allowed("https://memory.example.com", &proxied, ""));
        // A page on another site, even if it invents forwarding headers.
        let foreign = hdrs(&[
            ("host", "10.0.0.5:8787"),
            ("origin", "https://evil.example"),
            ("x-forwarded-host", "evil.example"),
            ("x-forwarded-proto", "https"),
        ]);
        assert!(!origin_allowed("https://evil.example", &foreign, ""));
        // A pinned URL stays the only accepted origin.
        assert!(!origin_allowed(
            "http://10.0.0.5:8787",
            &direct,
            "https://memory.example.com"
        ));
        assert!(origin_allowed(
            "https://memory.example.com",
            &direct,
            "https://memory.example.com"
        ));
    }

    #[test]
    fn links_use_the_address_the_browser_opened() {
        let opened = hdrs(&[
            ("host", "vm.example:8443"),
            ("origin", "https://vm.example:8443"),
        ]);
        assert_eq!(external_origin("", &opened), "https://vm.example:8443");
        assert_eq!(
            external_origin("https://memory.example.com", &opened),
            "https://memory.example.com"
        );
        assert!(request_is_https("", &opened));
        assert!(!request_is_https(
            "",
            &hdrs(&[
                ("host", "10.0.0.5:8787"),
                ("origin", "http://10.0.0.5:8787")
            ])
        ));
    }
}
