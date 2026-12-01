// SPDX-License-Identifier: Apache-2.0
//! Local launcher composition: data dir -> identity -> bind validation ->
//! loopback listener. The CLI `serve` command uses this. No browser opening
//! here (a packaging concern); the launcher returns the bound address
//! and the issued one-use bootstrap nonce so the caller can hand it to the
//! browser WITHOUT putting it in a URL query string (fragment only).

use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use korestra_domain::RequestContext;
use tokio::net::TcpListener;

use crate::guard::{self, SharedSessions};
use crate::install;

pub struct LauncherConfig {
    pub data_dir: PathBuf,
    pub mode: String,
    /// Port hint; 0 lets the OS pick a free loopback port.
    pub port: u16,
    /// Optional PostgreSQL URL for the collection ledger. When set, migrations
    /// are applied at startup and collection health reads real stored records.
    pub database_url: Option<String>,
    /// SHARED MODE ONLY. The address browsers reach this deployment on, e.g.
    /// `https://memory.example.com`. Used for links and for the Origin check;
    /// never inferred from a request header, because a header is exactly what
    /// an attacker controls.
    pub public_url: Option<String>,
    /// SHARED MODE ONLY. Bind address. Local mode ignores this and always
    /// binds loopback.
    pub bind: Option<String>,
    /// SHARED MODE ONLY. Session lifetime.
    pub session_ttl_hours: i64,
    /// SHARED MODE ONLY. Master key that seals the object namespace and signs
    /// object grants. From the environment/secret manager, never a flag.
    pub object_master_key: Option<String>,
}

impl LauncherConfig {
    /// A local-mode configuration, which is what almost every caller wants.
    pub fn local(data_dir: PathBuf, port: u16, database_url: Option<String>) -> Self {
        Self {
            data_dir,
            mode: "local".into(),
            port,
            database_url,
            public_url: None,
            bind: None,
            session_ttl_hours: 12,
            object_master_key: None,
        }
    }

    pub fn is_shared(&self) -> bool {
        self.mode == "shared"
    }
}

#[derive(Debug)]
pub struct Launched {
    pub addr: SocketAddr,
    pub listener: TcpListener,
    pub context: RequestContext,
    pub sessions: SharedSessions,
    pub bootstrap_nonce: String,
    /// Durable content-addressed exact-bytes store for this data dir.
    pub evidence: std::sync::Arc<korestra_storage::EvidenceStore>,
    /// Upload provenance receipts for this process.
    pub uploads: korestra_storage::SharedUploadRegistry,
    /// Collection ledger pool, when a database URL was configured.
    pub pg: Option<sqlx::PgPool>,
    /// Validated repository checkout for the context compiler. Derived
    /// from the local data dir when it is a git work tree; None otherwise
    /// (context compilation is then refused, never run against an unknown
    /// checkout).
    pub repo_ref: Option<korestra_storage::context::RepoRef>,
    /// Local install paths for backup/restore and OS service integration,
    /// derived from the launcher config rather than read from the
    /// environment inside handlers.
    pub maintenance: crate::maintenance::MaintenanceConfig,
    /// Shared object namespace. `None` for a local install.
    pub objects: Option<std::sync::Arc<korestra_storage::FsObjectStore>>,
    /// Shared-organization state. `None` for a local install.
    pub shared: Option<crate::shared::SharedHandle>,
}

#[derive(Debug, thiserror::Error)]
pub enum LaunchError {
    #[error("policy: {0}")]
    Policy(&'static str),
    #[error("identity: {0}")]
    Identity(#[from] install::IdentityError),
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("evidence store: {0}")]
    Evidence(String),
    #[error("database: {0}")]
    Database(String),
    #[error("shared mode: {0}")]
    Shared(String),
}

/// Pure pre-flight policy decisions (unit-testable without sockets): mode
/// agreement between flag and data dir, and bind address selection.
///
/// The two modes are mutually exclusive on one data directory, in both
/// directions. `korestra serve --mode shared` against a data dir that was never
/// cut over would serve a shared login over a ledger whose only principal is
/// the implicit local operator; `--mode local` against a data dir that HAS
/// been cut over would serve that organization's memory with no login at all.
/// Both are refused here, before a socket exists.
fn validate(config: &LauncherConfig) -> Result<SocketAddr, LaunchError> {
    let mode_file = config.data_dir.join("mode");
    let persisted_shared = install::refuses_shared_mode_flag(&mode_file);
    if config.is_shared() {
        if !persisted_shared {
            return Err(LaunchError::Policy(
                "this data directory is a LOCAL install; run `korestra cutover` before serving it as \
                 shared",
            ));
        }
        if config
            .database_url
            .as_deref()
            .map(|u| u.trim().is_empty())
            .unwrap_or(true)
        {
            return Err(LaunchError::Policy(
                "shared mode requires --database-url: the shared ledger is the only authority",
            ));
        }
        let bind = config.bind.as_deref().unwrap_or("127.0.0.1");
        let addr: SocketAddr = format!("{bind}:{}", config.port)
            .parse()
            .map_err(|_| LaunchError::Policy("invalid bind address"))?;
        return Ok(addr);
    }
    if persisted_shared {
        return Err(LaunchError::Policy(
            "this data directory has been cut over to SHARED mode; refusing to serve it with no \
             login. Start it with --mode shared, or restore the pre-cutover backup.",
        ));
    }
    let addr: SocketAddr = format!("127.0.0.1:{}", config.port).parse().unwrap();
    guard::validate_local_bind(addr, &config.mode).map_err(LaunchError::Policy)?;
    Ok(addr)
}

/// Full launcher: identity load/create, durable session capability
/// load/create (private 0600 file — the browser session survives restarts),
/// policy checks, real loopback bind, nonce issuance.
pub async fn launch(config: LauncherConfig) -> Result<Launched, LaunchError> {
    let addr = validate(&config)?;
    if config.is_shared() {
        // A server with sign-in is opened by `open_shared` and served by
        // `serve_shared`; this launcher serves the owner on loopback.
        return Err(LaunchError::Policy(
            "this launcher serves without sign-in; start shared mode with `korestra serve --mode shared`",
        ));
    }
    // The key that seals connection tokens in the database lives beside the
    // data.
    crate::connections::register_data_dir(Path::new(&config.data_dir));
    let identity = install::load_or_create(Path::new(&config.data_dir))?;
    if install::identity_file_mode(&config.data_dir)? != 0o600 {
        return Err(LaunchError::Policy("identity file is not 0600; refusing"));
    }
    let durable_session = install::load_or_create_session(Path::new(&config.data_dir))?;
    let listener = TcpListener::bind(addr).await?;
    let bound = listener.local_addr()?;
    // re-check the ACTUAL bound address, not just the requested one
    guard::validate_local_bind(bound, &config.mode).map_err(LaunchError::Policy)?;

    let sessions = guard::SessionStore::new_durable(Some(durable_session), config.data_dir.clone());
    let evidence = korestra_storage::EvidenceStore::open(&config.data_dir.join("evidence"))
        .map_err(|e| LaunchError::Evidence(format!("{e:?}")))?;
    // Optional collection ledger: connect and apply migrations so health reads
    // real stored records. Absence is not fatal; health reports it honestly.
    let pg = match config.database_url.as_deref() {
        Some(url) if !url.trim().is_empty() => {
            let pool = sqlx::PgPool::connect(url)
                .await
                .map_err(|e| LaunchError::Database(e.to_string()))?;
            // Without sign-in the program migrates itself using embedded
            // migrations (works even when the binary is relocated off the
            // build host).
            korestra_storage::ledger::run_embedded_migrations(&pool)
                .await
                .map_err(|e| LaunchError::Database(format!("{e:?}")))?;
            // Record the installation's own identity in the CANONICAL store.
            // Every request carries this tenant and principal; until they
            // exist as rows, nothing that references a principal
            // (`review_decisions.actor_id`, `claim_history.recorded_by`) can
            // be written, and "non-null tenant + principal" would hold only
            // in process memory.
            ensure_install_identity(&pool, &identity.context())
                .await
                .map_err(|e| LaunchError::Database(e.to_string()))?;
            // Data another installation type made is not opened here.
            crate::parts::check_projects(
                &pool,
                crate::parts::Parts::default().directory().as_ref(),
            )
            .await
            .map_err(LaunchError::Database)?;
            // Logins set on the Connectors page (sealed in the database)
            // reach the connectors and the chat.
            crate::connections::register_pool(pool.clone());
            // The person this installation serves, for the settings layers.
            crate::settings::layers().local_owner(
                &pool,
                *identity.tenant_id.as_uuid(),
                *identity.principal_id.as_uuid(),
            );
            Some(pool)
        }
        _ => None,
    };
    let nonce = guard::new_capability();
    sessions.issue_nonce(nonce.clone());
    let bootstrap_nonce = nonce;
    Ok(Launched {
        addr: bound,
        listener,
        context: identity.context(),
        sessions,
        bootstrap_nonce,
        evidence: std::sync::Arc::new(evidence),
        uploads: std::sync::Arc::new(korestra_storage::MemoryUploadRegistry::new()),
        pg,
        repo_ref: detect_repo_ref(),
        maintenance: crate::maintenance::MaintenanceConfig {
            data_dir: Some(config.data_dir.clone()),
            database_url: config.database_url.clone(),
            // The bound port is known when the local router is built.
            port: None,
        },
        objects: None,
        shared: None,
    })
}

/// Idempotently record this installation's tenant and principal.
///
/// Both inserts are `ON CONFLICT DO NOTHING`: a restart must not rewrite an
/// identity the operator's history already references. The local operator is
/// the owner — local mode has one principal and no login screen, so there is
/// no weaker role to assign.
async fn ensure_install_identity(
    pool: &sqlx::PgPool,
    context: &RequestContext,
) -> Result<(), sqlx::Error> {
    let tenant = *context.tenant_id.as_uuid();
    sqlx::query(
        "INSERT INTO tenants (id, name, slug, mode, region, policy_version, created_at, updated_at)
         VALUES ($1, 'Default Tenant', $2, 'local', 'local', 1, NOW(), NOW())
         ON CONFLICT (id) DO NOTHING",
    )
    .bind(tenant)
    .bind(format!("tenant-{}", &context.tenant_id.to_string()[..8]))
    .execute(pool)
    .await?;
    sqlx::query(
        "INSERT INTO principals (tenant_id, id, identity_ref, role, status, created_at, updated_at)
         VALUES ($1, $2, $3, 'owner', 'active', NOW(), NOW())
         ON CONFLICT DO NOTHING",
    )
    .bind(tenant)
    .bind(*context.principal_id.as_uuid())
    .bind(format!("local:{}", context.principal_id))
    .execute(pool)
    .await?;
    Ok(())
}

/// Detect the local checkout for context compilation: the process working
/// directory's git work tree, with branch/commit read from git. Unknown
/// values stay None (the compiler then refuses instead of guessing).
fn detect_repo_ref() -> Option<korestra_storage::context::RepoRef> {
    use std::process::Command;
    let root = std::env::current_dir().ok()?;
    let branch = Command::new("git")
        .args(["rev-parse", "--abbrev-ref", "HEAD"])
        .current_dir(&root)
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())?;
    let commit = Command::new("git")
        .args(["rev-parse", "HEAD"])
        .current_dir(&root)
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())?;
    if branch.is_empty() || commit.is_empty() {
        return None;
    }
    Some(korestra_storage::context::RepoRef {
        checkout_root: root,
        branch,
        commit,
    })
}

/// The local URL to open. The nonce is passed as a URL FRAGMENT (#...) so it
/// is never sent to the server as a query string, never logged in access logs
/// and never leaks via Referer. The SPA reads it once and POSTs it back.
pub fn bootstrap_url(addr: SocketAddr, nonce: &str) -> String {
    format!("http://{addr}/#bootstrap={nonce}")
}

/// Where the built web UI is, if anywhere: `KORESTRA_WEB_DIST` when it holds a
/// build, else `apps/web/dist` beside the working directory (the checkout or
/// the directory that holds it), else beside the `korestra` binary
/// (`target/<profile>/korestra` in a checkout, or a `web/` directory next to an
/// installed binary).
///
/// Without this the UI was served only when the variable was exported, and
/// a plain `korestra serve` answered every page with a 404.
pub fn locate_web_dist(
    explicit: Option<PathBuf>,
    cwd: &Path,
    exe: Option<&Path>,
) -> Option<PathBuf> {
    locate_web_app(explicit, cwd, exe, "korestra")
}

/// [`locate_web_dist`] for a program whose checkout is the directory
/// `checkout`: its own `apps/web/dist`, found the same ways.
pub fn locate_web_app(
    explicit: Option<PathBuf>,
    cwd: &Path,
    exe: Option<&Path>,
    checkout: &str,
) -> Option<PathBuf> {
    let built = |p: &Path| p.join("index.html").is_file();
    if let Some(p) = explicit.filter(|p| built(p)) {
        return Some(p);
    }
    let mut candidates = vec![
        cwd.join("apps/web/dist"),
        cwd.join(checkout).join("apps/web/dist"),
        cwd.join("web"),
    ];
    if let Some(dir) = exe.and_then(Path::parent) {
        for ancestor in dir.ancestors().take(4) {
            candidates.push(ancestor.join("apps/web/dist"));
            candidates.push(ancestor.join(checkout).join("apps/web/dist"));
            candidates.push(ancestor.join("web"));
        }
    }
    candidates.into_iter().find(|p| built(p))
}

/// What `/` says when no built UI was found: how to get one, instead of a
/// bare 404 that looks like a broken server.
pub(crate) async fn ui_not_built() -> (axum::http::StatusCode, axum::response::Html<&'static str>) {
    (
        axum::http::StatusCode::SERVICE_UNAVAILABLE,
        axum::response::Html(
            concat!("<!doctype html><title>", korestra_domain::product!(), "</title><h1>The ", korestra_domain::product!(), " service is running, but its web UI              was not found.</h1><p>Build it once: <code>cd apps/web &amp;&amp; npm install              &amp;&amp; npm run build</code>, then restart <code>korestra serve</code>. If the build is              somewhere else, set <code>KORESTRA_WEB_DIST</code> to its <code>dist</code> directory.</p>"),
        ),
    )
}

/// Build the guarded router for a launched instance. If `web_dist` exists
/// (production build of the SPA), it is served at `/` as a fallback — the
/// same loopback service hosts the UI (no second server).
pub fn router_for(launched: &Launched, web_dist: Option<&Path>) -> axum::Router {
    // Registry durability: use SQL-backed stores when a ledger database is
    // configured so projects/components/upload receipts survive a restart;
    // fall back to in-memory only when no database exists (dev/offline).
    let (projects, uploads): (
        std::sync::Arc<dyn korestra_storage::ProjectStore>,
        std::sync::Arc<dyn korestra_storage::uploads::UploadRegistry>,
    ) = match &launched.pg {
        Some(pool) => (
            std::sync::Arc::new(korestra_storage::PgProjectStore::new(pool.clone())),
            std::sync::Arc::new(korestra_storage::PgUploadRegistry::new(pool.clone())),
        ),
        None => (
            std::sync::Arc::new(korestra_storage::MemoryProjectStore::new()),
            std::sync::Arc::new(korestra_storage::MemoryUploadRegistry::new()),
        ),
    };
    let app_state = crate::AppState {
        local_context: launched.context,
        sessions: launched.sessions.clone(),
        projects,
        evidence: launched.evidence.clone(),
        uploads,
        pg: launched.pg.clone(),
        repo_ref: launched.repo_ref.clone(),
        reviews: crate::review::ReviewStore::new(),
        maintenance: launched.maintenance.clone(),
        objects: launched.objects.clone(),
        shared: launched.shared.clone(),
        parts: Default::default(),
    };
    // A review submission a stopped process left unfinished is applied now.
    if app_state.pg.is_some() {
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            let resume = app_state.clone();
            rt.spawn(async move {
                // A memory rebuild a stopped process left reading is closed
                // as interrupted; the worker reads what it left.
                if let Some(pool) = resume.pg.as_ref() {
                    crate::rebuild::close_interrupted(pool).await;
                    crate::project_agent::close_interrupted(pool).await;
                }
                crate::inbox::resume_pending(&resume).await
            });
        }
    }
    let mut router = match &launched.shared {
        Some(shared) => crate::shared_router(app_state, shared.clone()),
        None => crate::local_router(app_state, launched.addr.port()),
    };
    match web_dist.filter(|d| d.is_dir()) {
        Some(dist) => {
            let dist = dist.to_path_buf();
            router =
                router.fallback(move |req: axum::extract::Request| serve_ui(dist.clone(), req));
        }
        None => router = router.fallback(ui_not_built),
    }
    router.layer(axum::middleware::from_fn(static_cache_headers))
}

/// The built UI: a file when one is asked for (`/assets/…`), else the app
/// itself — every page has its own address (`/review`, `/ask`…), and opening
/// or reloading one must show it. An API path is never the app.
async fn serve_ui(
    dist: std::path::PathBuf,
    req: axum::extract::Request,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    use tower::ServiceExt;
    let path = req.uri().path();
    let not_found = || axum::http::StatusCode::NOT_FOUND.into_response();
    if path.starts_with("/api/") || path == "/api" {
        return not_found();
    }
    // A file name (`app-abc.js`, `favicon.ico`) is a file or nothing.
    let file_like = path
        .rsplit('/')
        .next()
        .is_some_and(|last| last.contains('.'));
    let served = if file_like {
        tower_http::services::ServeDir::new(&dist)
            .oneshot(req)
            .await
    } else {
        tower_http::services::ServeFile::new(dist.join("index.html"))
            .oneshot(req)
            .await
    };
    match served {
        Ok(response) => response.into_response(),
        Err(_) => not_found(),
    }
}

/// Cache policy for everything this service serves.
///
/// - `/assets/*`: the bundle filenames carry a content hash, so a changed
///   file gets a new name. Immutable, cache forever.
/// - `/api/*`: authorized content. Authorization is rechecked before every
///   delivery, so a response must never be replayed from a store that does
///   not ask again — a revoked claim sitting in a browser cache would be
///   delivered without any recheck. `no-store`.
/// - everything else (`index.html`): revalidate every load. Without this a
///   browser may reuse a heuristically-fresh copy after an upgrade and ask
///   for an asset the new build no longer contains, leaving the operator on
///   a stale or blank UI with a correctly upgraded service behind it.
pub(crate) async fn static_cache_headers(
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let path = req.uri().path();
    let value = if path.starts_with("/assets/") {
        "public, max-age=31536000, immutable"
    } else if path.starts_with("/api/") || path.starts_with("/oauth/") || path == "/mcp" {
        "no-store"
    } else {
        "no-cache"
    };
    let mut res = next.run(req).await;
    res.headers_mut()
        .entry(axum::http::header::CACHE_CONTROL)
        .or_insert(axum::http::HeaderValue::from_static(value));
    res.headers_mut()
        .entry(axum::http::header::CONTENT_SECURITY_POLICY)
        .or_insert(axum::http::HeaderValue::from_static(
            "default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; \
             img-src 'self' data: blob:; connect-src 'self'; font-src 'self' data:; \
             frame-ancestors 'none'; base-uri 'self'; form-action 'self'",
        ));
    res.headers_mut().insert(
        axum::http::header::X_FRAME_OPTIONS,
        axum::http::HeaderValue::from_static("DENY"),
    );
    res.headers_mut().insert(
        axum::http::header::X_CONTENT_TYPE_OPTIONS,
        axum::http::HeaderValue::from_static("nosniff"),
    );
    res.headers_mut().insert(
        axum::http::header::REFERRER_POLICY,
        axum::http::HeaderValue::from_static("no-referrer"),
    );
    res.headers_mut().insert(
        axum::http::header::HeaderName::from_static("permissions-policy"),
        axum::http::HeaderValue::from_static("camera=(), microphone=(), geolocation=()"),
    );
    res
}

/// A data directory for shared mode: a fresh one is marked shared; a local
/// install's (it holds `identity.json` and no `mode` file) is refused, so a
/// local install never silently becomes a public server.
pub fn prepare_shared_data_dir(dir: &Path) -> Result<(), String> {
    std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
    }
    let mode_file = dir.join("mode");
    match std::fs::read_to_string(&mode_file) {
        Ok(m) if m.trim() == "shared" => Ok(()),
        Ok(m) => Err(format!(
            "{} is a {} install's data directory; give shared mode its own KORESTRA_DATA",
            dir.display(),
            m.trim()
        )),
        Err(_) if dir.join("identity.json").exists() => Err(format!(
            "{} is a LOCAL install's data directory (identity.json). To keep its projects, \
             stop `korestra serve` and run `korestra cutover plan`, then `korestra cutover run --owner-email \
             <you>`; shared mode then starts on this same directory and database. For a new, \
             empty deployment give shared mode its own KORESTRA_DATA and an empty database.",
            dir.display()
        )),
        Err(_) => std::fs::write(&mode_file, b"shared")
            .map_err(|e| format!("{}: {e}", mode_file.display())),
    }
}

/// The platform for a shared-mode process, from the launcher config and the
/// environment.
pub async fn open_shared(
    config: &LauncherConfig,
) -> Result<std::sync::Arc<crate::platform::Platform>, String> {
    prepare_shared_data_dir(&config.data_dir)?;
    crate::connections::register_data_dir(&config.data_dir);
    // Project and person settings never come from this process's environment.
    crate::settings::serve_as(crate::parts::Mode::Shared);
    let mut platform_config = crate::platform::PlatformConfig::from_env(
        config.data_dir.clone(),
        config.public_url.clone(),
        config.session_ttl_hours,
    )?;
    if let Some(key) = config
        .object_master_key
        .clone()
        .filter(|k| !k.trim().is_empty())
    {
        platform_config.object_master_key = key;
    }
    let app_url = korestra_domain::environment::var("KORESTRA_APP_DATABASE_URL")
        .ok()
        .filter(|u| !u.trim().is_empty());
    crate::platform::open_platform(
        config.database_url.as_deref(),
        app_url.as_deref(),
        platform_config,
    )
    .await
}

/// Shared mode: built-in accounts, the organization and its project. The
/// first administrator is made on the setup screen.
pub async fn serve_shared(config: LauncherConfig, web_dist: Option<&Path>) -> Result<(), String> {
    let platform = open_shared(&config).await?;
    let bind = config
        .bind
        .clone()
        .filter(|b| !b.trim().is_empty())
        .unwrap_or_else(|| "127.0.0.1".into());
    let addr: SocketAddr = format!("{bind}:{}", config.port)
        .parse()
        .or_else(|_| format!("[{bind}]:{}", config.port).parse())
        .map_err(|_| format!("KORESTRA_BIND '{bind}' is not an address"))?;
    let listener = TcpListener::bind(addr)
        .await
        .map_err(|e| format!("cannot listen on {addr}: {e}"))?;
    let prices = crate::price_book::start(&config.data_dir);
    if let Ok(orgs) = platform.tenants().list(&platform).await {
        for org in orgs {
            if let Ok(pool) = platform.pool(org).await {
                if let Err(e) = crate::rag::recover_interrupted_conversions(&pool).await {
                    tracing::warn!(org = %org, error = %e, "could not recover interrupted RAG conversions");
                }
            }
        }
    }
    let worker_off = matches!(
        korestra_domain::environment::var("KORESTRA_WORKER")
            .ok()
            .map(|v| v.trim().to_ascii_lowercase())
            .as_deref(),
        Some("off" | "0" | "false" | "no")
    );
    let worker = (!worker_off).then(|| crate::agent_worker::spawn_platform_loop(platform.clone()));
    let c = &platform.config;
    eprintln!(
        "korestra listening on {}",
        listener.local_addr().map_err(|e| e.to_string())?
    );
    if c.public_base().is_empty() {
        eprintln!(
            "mode: SHARED — no KORESTRA_PUBLIC_URL: people sign in at whatever address they open \
             (localhost, an IP, a hostname, or the proxy). The proxy must forward the browser's \
             Host header. Plain HTTP sends passwords in clear text."
        );
    } else {
        eprintln!("mode: SHARED — people sign in at {}", c.public_base());
    }
    eprintln!("self sign-up: {}", if c.self_signup { "on" } else { "off" });
    if let Some(code) = platform.announce_setup().await? {
        eprintln!(
            "first start: nobody has an account yet. Open the server in a browser and create \
             the {product_name} administrator there with this setup code: {code} \
             (it works until the administrator exists; a restart makes a new one)",
            product_name = korestra_domain::PRODUCT
        );
    }
    if c.public_base().starts_with("http://") && c.allow_http {
        eprintln!(
            "WARNING: KORESTRA_ALLOW_HTTP=on — passwords and sessions cross the network in clear \
             text. Put HTTPS in front before anyone real signs in."
        );
    }
    eprintln!(
        "agent: {}",
        if worker.is_some() {
            "each project's scheduled runs, with that project's own model (KORESTRA_WORKER=off stops them)"
        } else {
            "scheduled runs off in this process (KORESTRA_WORKER=off); run `korestra worker --mode shared`"
        }
    );
    match web_dist.filter(|d| d.is_dir()) {
        Some(dist) => eprintln!("web UI: {}", dist.display()),
        None => eprintln!(
            "web UI: NOT FOUND — build it (cd apps/web && npm run build) or set KORESTRA_WEB_DIST"
        ),
    }
    let router = crate::platform::platform_router(platform.clone(), web_dist);
    let result = axum::serve(listener, router)
        .await
        .map_err(|e| e.to_string());
    if let Some(w) = worker {
        w.abort();
    }
    prices.abort();
    platform.close().await;
    result
}

/// Serve until Ctrl-C. Returns after clean shutdown.
pub async fn serve(launched: Launched, web_dist: Option<&Path>) -> Result<(), LaunchError> {
    // Model prices: LiteLLM's list, downloaded now and every 24 hours.
    // Never holds up the start.
    let prices = launched
        .maintenance
        .data_dir
        .as_deref()
        .map(crate::price_book::start);
    if let Some(pool) = &launched.pg {
        if let Err(e) = crate::rag::recover_interrupted_conversions(pool).await {
            tracing::warn!(error = %e, "could not recover interrupted RAG conversions");
        }
    }
    // The worker only runs the project agent, at each project's scheduled
    // time: no collector reads the
    // sources on its own. Local mode, with a ledger database.
    let agent_worker =
        crate::agent_worker::AgentWorker::from_env(launched.context, launched.shared.is_some());
    let scheduled = agent_worker.is_some();
    let worker = match (&launched.pg, agent_worker) {
        (Some(pool), Some(w)) => Some(crate::agent_worker::spawn_agent_loop(
            pool.clone(),
            launched.evidence.clone(),
            w,
        )),
        _ => None,
    };
    // Custom agents' schedules: local mode.
    let schedules = match (&launched.pg, launched.shared.is_some()) {
        (Some(pool), false) => Some(crate::custom_agents::spawn_schedule_loop(
            pool.clone(),
            launched.evidence.clone(),
            *launched.context.tenant_id.as_uuid(),
        )),
        _ => None,
    };
    let router = router_for(&launched, web_dist);
    eprintln!("korestra listening on {}", launched.addr);
    if launched.shared.is_some() {
        eprintln!("mode: SHARED — people sign in.");
        eprintln!("there is no launch link in this mode, and no anonymous route.");
    } else {
        // Opening the address is enough.
        eprintln!("open: http://{}/", launched.addr);
        // Scripts that exchange the one-use nonce still can; browsers need
        // nothing but the address.
        eprintln!(
            "scripts only: bootstrap={} (one-use)",
            launched.bootstrap_nonce
        );
    }
    match web_dist.filter(|d| d.is_dir()) {
        Some(dist) => eprintln!("web UI: {}", dist.display()),
        None => eprintln!(
            "web UI: NOT FOUND — build it (cd apps/web && npm run build) or set KORESTRA_WEB_DIST"
        ),
    }
    if launched.pg.is_some() {
        eprintln!("{}", crate::agent_worker::AgentWorker::describe(scheduled));
    } else {
        eprintln!("agent: disabled (no --database-url configured)");
    }
    let result = axum::serve(launched.listener, router)
        .await
        .map_err(LaunchError::Io);
    if let Some(handle) = worker {
        handle.abort();
    }
    if let Some(handle) = schedules {
        handle.abort();
    }
    if let Some(handle) = prices {
        handle.abort();
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "korestra-launch-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn shared_mode_config_is_refused_before_any_bind() {
        let dir = tmp_dir("shared");
        let config = LauncherConfig {
            mode: "shared".into(),
            ..LauncherConfig::local(dir.clone(), 0, None)
        };
        let err = tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(launch(config))
            .unwrap_err();
        assert!(
            matches!(err, LaunchError::Policy(_)),
            "shared must be refused"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn persisted_shared_mode_file_blocks_startup() {
        // negative case: someone flips the persisted mode file -> refuse
        let dir = tmp_dir("modefile");
        std::fs::write(dir.join("mode"), b"shared").unwrap();
        let config = LauncherConfig::local(dir.clone(), 0, None);
        let err = tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(launch(config))
            .unwrap_err();
        assert!(matches!(err, LaunchError::Policy(_)));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Found in a browser pass: after an upgrade the open tab kept
    /// running the PREVIOUS bundle. `index.html` was served with no
    /// `Cache-Control`, so the browser reused a heuristically-fresh copy
    /// pointing at an asset file the new build no longer contains — a
    /// silently stale, and eventually broken, UI after `korestra upgrade`.
    ///
    /// The entry document must always be revalidated; the content-hashed
    /// assets beside it are immutable and should stay cacheable.
    /// The UI once answered 404 after `korestra serve`: it was served only when KORESTRA_WEB_DIST was exported. The built UI is found on
    /// its own: the variable, then beside the working directory, then beside
    /// the `korestra` binary.
    #[test]
    fn the_built_ui_is_found_without_korestra_web_dist() {
        let root = tmp_dir("webdist");
        let dist = root.join("korestra/apps/web/dist");
        std::fs::create_dir_all(&dist).unwrap();
        std::fs::write(dist.join("index.html"), b"<!doctype html>").unwrap();
        let exe = root.join("korestra/target/debug/korestra");

        // From the directory that holds the checkout, from the checkout, and
        // from anywhere via the binary.
        assert_eq!(locate_web_dist(None, &root, None), Some(dist.clone()));
        assert_eq!(
            locate_web_dist(None, &root.join("korestra"), None),
            Some(dist.clone())
        );
        assert_eq!(
            locate_web_dist(None, Path::new("/"), Some(&exe)),
            Some(dist.clone())
        );
        // An explicit setting wins; a wrong one is not silently trusted.
        let other = root.join("other");
        std::fs::create_dir_all(&other).unwrap();
        std::fs::write(other.join("index.html"), b"<!doctype html>").unwrap();
        assert_eq!(
            locate_web_dist(Some(other.clone()), &root, None),
            Some(other)
        );
        assert_eq!(
            locate_web_dist(Some(root.join("missing")), &root, None),
            Some(dist)
        );
        // Nothing built anywhere: nothing found.
        assert_eq!(locate_web_dist(None, Path::new("/"), None), None);
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// A program built around this one serves the web app of its own
    /// checkout, not the one beside it.
    #[test]
    fn a_program_finds_the_web_app_of_its_own_checkout() {
        let root = tmp_dir("webapp");
        for checkout in ["korestra", "wrapper"] {
            let dist = root.join(checkout).join("apps/web/dist");
            std::fs::create_dir_all(&dist).unwrap();
            std::fs::write(dist.join("index.html"), b"<!doctype html>").unwrap();
        }
        let ours = root.join("wrapper/apps/web/dist");
        let exe = root.join("target/debug/wrapper");
        assert_eq!(
            locate_web_app(None, &root, None, "wrapper"),
            Some(ours.clone())
        );
        assert_eq!(
            locate_web_app(None, &root.join("wrapper"), None, "wrapper"),
            Some(ours.clone())
        );
        assert_eq!(
            locate_web_app(None, Path::new("/"), Some(&exe), "wrapper"),
            Some(ours)
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn without_a_built_ui_the_root_says_how_to_build_it() {
        use axum::body::Body;
        use axum::http::Request;
        use http_body_util::BodyExt;
        use tower::ServiceExt;

        let dir = tmp_dir("noui");
        let config = LauncherConfig::local(dir.clone(), 0, None);
        let launched = launch(config).await.expect("must launch");
        let response = router_for(&launched, None)
            .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            axum::http::StatusCode::SERVICE_UNAVAILABLE
        );
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let text = String::from_utf8_lossy(&body);
        assert!(
            text.contains("npm run build") && text.contains("KORESTRA_WEB_DIST"),
            "{text}"
        );
        drop(launched.listener);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Every page has its own address now (`/review`, `/ask`…): opening or
    /// reloading one serves the app, while an unknown API path stays a 404.
    #[tokio::test]
    async fn a_page_address_serves_the_app_and_an_unknown_api_path_does_not() {
        use axum::body::Body;
        use axum::http::Request;
        use http_body_util::BodyExt;
        use tower::ServiceExt;

        let dir = tmp_dir("spa");
        let dist = dir.join("dist");
        std::fs::create_dir_all(dist.join("assets")).unwrap();
        std::fs::write(
            dist.join("index.html"),
            b"<!doctype html><title>app</title>",
        )
        .unwrap();
        std::fs::write(dist.join("assets/app-abc.js"), b"console.log(1)").unwrap();
        let config = LauncherConfig::local(dir.clone(), 0, None);
        let launched = launch(config).await.expect("must launch");
        let router = router_for(&launched, Some(dist.as_path()));
        let get = |uri: &str| {
            router
                .clone()
                .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
        };

        let page = get("/review?project=abc").await.unwrap();
        assert_eq!(page.status(), axum::http::StatusCode::OK);
        let body = page.into_body().collect().await.unwrap().to_bytes();
        assert!(String::from_utf8_lossy(&body).contains("<title>app</title>"));
        let asset = get("/assets/app-abc.js").await.unwrap();
        assert_eq!(asset.status(), axum::http::StatusCode::OK);
        let missing_asset = get("/assets/gone.js").await.unwrap();
        assert_eq!(missing_asset.status(), axum::http::StatusCode::NOT_FOUND);
        let api = get("/api/v1/no-such-route").await.unwrap();
        assert_ne!(
            api.status(),
            axum::http::StatusCode::OK,
            "an API path is never the app"
        );
        drop(launched.listener);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn the_entry_document_is_never_cached_while_hashed_assets_are() {
        use axum::body::Body;
        use axum::http::Request;
        use tower::ServiceExt;

        let dir = tmp_dir("cache");
        let dist = dir.join("dist");
        std::fs::create_dir_all(dist.join("assets")).unwrap();
        std::fs::write(
            dist.join("index.html"),
            b"<!doctype html><script src=\"/assets/app-abc123.js\"></script>",
        )
        .unwrap();
        std::fs::write(dist.join("assets/app-abc123.js"), b"console.log(1)").unwrap();

        let config = LauncherConfig::local(dir.clone(), 0, None);
        let launched = launch(config).await.expect("must launch");
        let router = router_for(&launched, Some(dist.as_path()));

        let index = router
            .clone()
            .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
            .await
            .unwrap();
        let cache = index
            .headers()
            .get("cache-control")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        assert!(
            cache.contains("no-cache") || cache.contains("no-store"),
            "the entry document must be revalidated on every load, got {cache:?}"
        );

        let asset = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/assets/app-abc123.js")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let asset_cache = asset
            .headers()
            .get("cache-control")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        assert!(
            asset_cache.contains("immutable"),
            "a content-hashed asset stays cacheable, got {asset_cache:?}"
        );

        // Authorized content must not be replayable from a browser store:
        // a cached answer would be delivered without the authorization
        // recheck that every delivery owes.
        let api = router
            .oneshot(
                Request::builder()
                    .uri("/api/v1/health")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let api_cache = api
            .headers()
            .get("cache-control")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        assert!(
            api_cache.contains("no-store"),
            "API responses are never stored, got {api_cache:?}"
        );

        drop(launched.listener);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn launch_binds_real_loopback_socket_and_issues_nonce() {
        let dir = tmp_dir("ok");
        let config = LauncherConfig::local(dir.clone(), 0, None);
        let launched = launch(config).await.expect("must launch");
        // REAL socket assertions
        assert!(launched.addr.ip().is_loopback());
        assert!(launched.addr.port() > 0);
        assert!(!launched.bootstrap_nonce.is_empty());
        // identity persisted and stable across restart
        let id1 = install::load_or_create(&dir).unwrap();
        let id2 = install::load_or_create(&dir).unwrap();
        assert_eq!(id1.tenant_id, id2.tenant_id);
        assert_eq!(launched.context.tenant_id, id1.tenant_id);
        // nonce in URL is a fragment, never a query string
        let url = bootstrap_url(launched.addr, "abc123");
        assert!(url.contains("#bootstrap=abc123"));
        assert!(!url.contains("?"));
        drop(launched.listener);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
