// SPDX-License-Identifier: Apache-2.0
//! HTTP transport (axum): secure local launcher pieces — install
//! identity, loopback/Host/Origin/CSRF guards, one-use bootstrap nonce.

#![cfg_attr(not(test), deny(clippy::unwrap_used))]

use axum::response::IntoResponse;
use axum::{
    extract::State,
    http::StatusCode,
    middleware,
    routing::{get, post},
    Json, Router,
};
use korestra_domain::RequestContext;
use serde::{Deserialize, Serialize};

use guard::{GuardState, SharedSessions};
use korestra_storage::uploads::UploadRegistry;
use korestra_storage::{EvidenceStore, ProjectStore};
use std::sync::Arc;

/// The program's name as people run it: `korestra`, or the name a program
/// that embeds this crate gave itself ([`set_program`]). Messages that name
/// a command (`… logs --errors`) say it.
pub fn program() -> &'static str {
    PROGRAM.get().copied().unwrap_or("korestra")
}

/// Name the program, once at start.
pub fn set_program(name: &'static str) {
    let _ = PROGRAM.set(name);
}

static PROGRAM: std::sync::OnceLock<&'static str> = std::sync::OnceLock::new();

pub mod activity;
pub mod agent_feedback;
pub mod agent_sources;
pub mod agent_worker;
pub mod answers;
pub mod asked;
pub mod brief;
pub mod caller;
pub mod chat;
pub mod chat_actions;
pub mod chat_attachments;
pub mod checkpoints;
pub mod clip;
pub mod collection;
pub mod commands;
mod conflicts;
pub mod connections;
pub mod connector_oauth;
pub mod connectors;
pub mod contexts;
pub mod coverage;
pub mod custom_agents;
pub mod cutover;
pub mod discovery;
pub mod distill;
pub mod excludes;
pub mod exec_place;
pub mod executor;
pub mod extend;
pub mod factory;
pub mod freshness;
pub mod google;
pub mod guard;
pub mod hardening;
pub mod health;
pub mod inbox;
pub mod install;
pub mod intent;
pub mod launch;
pub mod lifecycle;
pub mod link_scope;
pub mod live;
pub mod llm;
pub mod logfile;
pub mod maintenance;
pub mod mcp_http;
pub mod mcp_oauth;
pub mod mcp_servers;
pub mod memory;
pub mod model_usage;
pub mod next_files;
pub mod notify;
pub mod objects;
pub mod open_loops;
pub mod openapi;
pub mod osintegration;
pub mod own_words;
pub mod parts;
pub mod personal_talk;
pub mod pipeline;
pub mod run_ctx;

pub use run_ctx::{ActorScope, OwnedRunCtx, ProjectScope, RunCtx};
pub mod platform;
pub mod price_book;
pub mod project_agent;
pub mod projects;
mod quote_match;
pub mod rag;
pub mod readers;
pub mod rebuild;
pub mod reference_index;
pub mod references;
pub mod relevance;
pub mod repo_map;
pub mod review;
pub mod route_actions;
pub mod routes;
pub mod schedule;
pub mod set_aside;
pub mod settings;
pub mod shared;
pub mod sheets;
pub mod texts;
pub mod time_words;
pub mod time_zone_links;
pub mod tool_catalog;
pub mod tool_switches;
pub mod turn_feed;
pub mod uploads;
pub mod variables;
pub mod web_fetch;
pub mod writeback;

/// Maximum wire size accepted for an upload request (base64-in-JSON). The
/// parser enforces the smaller decoded-content limit; this is the outer bound.
pub const UPLOAD_BODY_LIMIT: usize = 16 * 1024 * 1024;

/// Application state handed to every handler. Immutable local context plus the
/// session store and the local storage handles.
#[derive(Clone)]
pub struct AppState {
    pub local_context: RequestContext,
    pub sessions: SharedSessions,
    /// Project/component store. SQL-backed when a ledger database is configured
    /// so the registry survives restarts; otherwise in-memory.
    pub projects: Arc<dyn ProjectStore>,
    /// Content-addressed exact-bytes store (durable on disk in local mode).
    pub evidence: Arc<EvidenceStore>,
    /// Upload provenance receipts. SQL-backed when a database is configured.
    pub uploads: Arc<dyn UploadRegistry>,
    /// Collection ledger pool (None when no database URL is configured).
    pub pg: Option<sqlx::PgPool>,
    /// Validated repository checkout for the context compiler
    /// (None until a checkout is configured at launch; compilation is
    /// refused — never silently run against an unknown checkout).
    pub repo_ref: Option<korestra_storage::context::RepoRef>,
    /// Knowledge Delta / review store. In-memory in local mode;
    /// decisions persist to the SQL ledger via the approval
    /// transaction when a database is configured.
    pub reviews: review::ReviewStore,
    /// Local install paths for backup/restore and OS service integration.
    /// Empty in tests that do not exercise maintenance, which
    /// then report "unavailable" rather than guessing a path.
    pub maintenance: maintenance::MaintenanceConfig,
    /// Shared object namespace. `None` in local mode, where the
    /// 0700 evidence directory is the access control.
    pub objects: Option<Arc<korestra_storage::FsObjectStore>>,
    /// Shared-organization state. `None` means this process is a LOCAL
    /// install: there is no login, no membership lookup and no remote
    /// exposure. `Some` means every request must present a verified
    /// capability — the `Caller` extractor fails closed on this field.
    pub shared: Option<shared::SharedHandle>,
    /// The parts another program supplied (`parts.rs`).
    pub parts: parts::Parts,
}

impl AppState {
    /// The tenant this process serves, for status and health output.
    pub fn tenant_for_status(&self) -> korestra_domain::TenantId {
        match &self.shared {
            Some(shared) => shared.tenant,
            None => self.local_context.tenant_id,
        }
    }
}

#[derive(Deserialize)]
pub struct BootstrapRequest {
    pub nonce: String,
}

#[derive(Serialize)]
pub struct BootstrapResponse {
    pub session: String,
    pub tenant_id: String,
}

/// One-use nonce exchange. POST-only with a JSON body (never a query string):
/// the session capability must never appear in URLs, referrers or server logs.
async fn bootstrap(
    State(state): State<AppState>,
    Json(req): Json<BootstrapRequest>,
) -> Result<Json<BootstrapResponse>, StatusCode> {
    let Some(session) = state.sessions.exchange_nonce(&req.nonce) else {
        return Err(StatusCode::FORBIDDEN);
    };
    Ok(Json(BootstrapResponse {
        session,
        tenant_id: state.local_context.tenant_id.to_string(),
    }))
}

/// `POST /api/v1/session` (local mode): the install's session for a page that
/// opened `http://127.0.0.1:<port>/` directly. Only a same-origin request gets
/// here — the local guard refuses another website's Origin, a forged Host and
/// an origin-less request without a session.
async fn open_session(
    State(state): State<AppState>,
) -> Result<axum::response::Response, StatusCode> {
    let session = state
        .sessions
        .current_or_issue()
        .ok_or(StatusCode::INTERNAL_SERVER_ERROR)?;
    let mut res = Json(BootstrapResponse {
        session: session.clone(),
        tenant_id: state.local_context.tenant_id.to_string(),
    })
    .into_response();
    if let Ok(value) =
        axum::http::HeaderValue::from_str(&platform::session_cookie(&session, 12, false))
    {
        res.headers_mut()
            .insert(axum::http::header::SET_COOKIE, value);
    }
    Ok(res)
}

/// The install's connector logins: LOCAL mode
/// only — the person at this machine signs in. Shared mode has a project's
/// and a person's logins instead (`connector_routes`).
fn connection_routes() -> Router<AppState> {
    Router::new()
        .route("/api/v1/connections", get(connections::list))
        .route(
            "/api/v1/connections/{provider}",
            axum::routing::delete(connections::delete),
        )
        .route(
            "/api/v1/connectors/apps/{platform}",
            axum::routing::put(connectors::put_app),
        )
        // MCP servers the owner connects: local
        // mode only, like the rest of this router.
        .route(
            "/api/v1/mcp-servers",
            get(mcp_servers::list).put(mcp_servers::update),
        )
        .route(
            "/api/v1/mcp-servers/{name}/always-allow",
            axum::routing::put(mcp_servers::set_always_allow_route),
        )
        .route("/api/v1/mcp-servers/{name}/test", post(mcp_servers::test))
        // Which tools chat and the agent are offered:
        // local mode, like the rest.
        .route(
            "/api/v1/tools",
            get(tool_switches::get_tools).put(tool_switches::put_tools),
        )
}

/// Unguarded router (unit tests / composition base), with the local-mode
/// connection routes.
pub fn router(state: AppState) -> Router {
    let mode = state.mode();
    let product = match mode {
        // The installation's own logins: the person at this machine signs in.
        parts::Mode::Local => routes::product().merge(routes::own_logins()),
        parts::Mode::Shared => routes::product(),
    };
    product
        .merge(state.part_routes(mode))
        .merge(connection_routes())
        .layer(middleware::from_fn_with_state(
            state.clone(),
            route_actions::gate,
        ))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            settings::local_project_scope_layer,
        ))
        .with_state(state)
}

/// Full local router with security guards layered on top:
/// Host/Origin/CSRF checks on every route; session required except on
/// `/healthz` and `/api/v1/bootstrap` (bootstrap is gated by the one-use nonce
/// instead). Port is the actually-bound loopback port.
pub fn local_router(mut state: AppState, port: u16) -> Router {
    state.maintenance.port = Some(port);
    let sessions = state.sessions.clone();
    let guard_state = GuardState {
        port,
        sessions,
        service_paths: state.parts.service_paths.clone(),
        oauth_pool: state.pg.clone(),
        oauth_tenant: *state.local_context.tenant_id.as_uuid(),
    };
    let pool = state.pg.clone();
    // The person this installation serves, for the settings layers.
    if let Some(pool) = &pool {
        crate::settings::layers().local_owner(
            pool,
            *state.local_context.tenant_id.as_uuid(),
            *state.local_context.principal_id.as_uuid(),
        );
    }
    let app = routes::product()
        // The installation's own logins: the person at this machine signs in.
        .merge(routes::own_logins())
        .merge(state.part_routes(parts::Mode::Local))
        .route("/api/v1/bootstrap", post(bootstrap))
        .route("/api/v1/session", post(open_session))
        .merge(connection_routes())
        // What each route needs, asked before its handler runs.
        .layer(middleware::from_fn_with_state(
            state.clone(),
            route_actions::gate,
        ))
        // A request about a project runs with what that project set for
        // itself.
        .layer(middleware::from_fn_with_state(
            state.clone(),
            settings::local_project_scope_layer,
        ))
        .with_state(state.clone());
    let (services, services_state) = (state.parts.services.clone(), state);
    // Callers that carry their own credential, on this loopback server too.
    let app = services
        .iter()
        .filter_map(|service| service(&services_state))
        .fold(app, |app, more| app.merge(more));
    let mcp_and_oauth = mcp_oauth::local_routes(services_state.clone(), app.clone());
    let app = app.merge(mcp_and_oauth);
    let app = app.layer(middleware::from_fn_with_state(
        guard_state,
        guard::local_guard,
    ));
    // What another program puts around every route.
    services_state.parts.wrap(app)
}

/// Full shared-organization router.
///
/// Note what is NOT here: `/api/v1/bootstrap`. The local no-login exchange is
/// not a route that shared mode disables — it is a route shared mode does not
/// have, so no configuration mistake can expose it remotely.
pub fn shared_router(state: AppState, shared: shared::SharedHandle) -> Router {
    routes::product()
        .merge(state.part_routes(parts::Mode::Shared))
        // Who holds which role on the project, and changing it.
        .route(
            "/api/v1/projects/{id}/members",
            get(platform::project_members),
        )
        .route(
            "/api/v1/projects/{id}/members/{principal}",
            axum::routing::put(platform::set_project_member),
        )
        .route(
            "/api/v1/objects/{tenant}/{digest}",
            get(objects::get_object),
        )
        // MCP servers and tool switches per project
        //  — they were only on the
        // local router.
        .route(
            "/api/v1/mcp-servers",
            get(mcp_servers::list).put(mcp_servers::update),
        )
        .route(
            "/api/v1/mcp-servers/{name}/always-allow",
            axum::routing::put(mcp_servers::set_always_allow_route),
        )
        .route("/api/v1/mcp-servers/{name}/test", post(mcp_servers::test))
        .route(
            "/api/v1/tools",
            get(tool_switches::get_tools).put(tool_switches::put_tools),
        )
        .merge(shared::auth_routes())
        // Inner first: what each route needs is asked once the guard below
        // has put the caller on the request, and the project's settings come
        // into force for it.
        .layer(middleware::from_fn_with_state(
            state.clone(),
            route_actions::gate,
        ))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            platform::project_scope_layer,
        ))
        .layer(middleware::from_fn_with_state(
            (state.clone(), shared),
            shared::shared_guard,
        ))
        .with_state(state)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    pub fn test_state() -> AppState {
        let evidence_dir = std::env::temp_dir().join(format!(
            "korestra-api-test-evidence-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        AppState {
            local_context: RequestContext::new(
                korestra_domain::TenantId::new(),
                korestra_domain::PrincipalId::new(),
            ),
            sessions: guard::SessionStore::new(),
            projects: Arc::new(korestra_storage::MemoryProjectStore::new()),
            evidence: Arc::new(EvidenceStore::open(&evidence_dir).expect("temp evidence store")),
            uploads: Arc::new(korestra_storage::MemoryUploadRegistry::new()),
            pg: None,
            repo_ref: None,
            reviews: review::ReviewStore::new(),
            maintenance: maintenance::MaintenanceConfig::default(),
            objects: None,
            shared: None,
            parts: Default::default(),
        }
    }

    async fn body_json(resp: axum::response::Response) -> serde_json::Value {
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        serde_json::from_slice(&bytes).unwrap()
    }

    #[tokio::test]
    async fn healthz_returns_200_with_ready_status() {
        let app = router(test_state());
        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/healthz")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let v = body_json(resp).await;
        assert_eq!(v["status"], "ok");
        assert_eq!(v["application"], "korestra");
    }

    #[tokio::test]
    async fn unknown_route_returns_404_not_placeholder_success() {
        // negative case: scaffold must not answer everything with 200
        let app = router(test_state());
        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/api/v1/nonexistent")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn bootstrap_exchange_is_one_use_over_http() {
        let state = test_state();
        state.sessions.issue_nonce("nonce-http".into());
        let app = local_router(state.clone(), 8787);
        let post = |body: &str, session: Option<&str>| {
            let mut b = Request::builder()
                .method("POST")
                .uri("/api/v1/bootstrap")
                .header("host", "127.0.0.1:8787")
                .header("origin", "http://127.0.0.1:8787")
                .header("content-type", "application/json");
            if let Some(s) = session {
                b = b.header("x-korestra-session", s);
            }
            b.body(Body::from(body.to_string())).unwrap()
        };
        let body = r#"{"nonce":"nonce-http"}"#;

        // first exchange succeeds
        let resp = app.clone().oneshot(post(body, None)).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let v = body_json(resp).await;
        assert_eq!(v["tenant_id"], state.local_context.tenant_id.to_string());
        let session = v["session"].as_str().unwrap().to_string();
        assert!(!session.is_empty());

        // negative case: replayed bootstrap token -> 403
        let resp = app.clone().oneshot(post(body, None)).await.unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);

        // cross-origin POST to bootstrap -> 403 (CSRF layer)
        let evil = Request::builder()
            .method("POST")
            .uri("/api/v1/bootstrap")
            .header("host", "127.0.0.1:8787")
            .header("origin", "http://evil.example")
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        let resp = app.clone().oneshot(evil).await.unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);

        // unknown API path with valid session must still 404, not leak success
        let req = Request::builder()
            .uri("/api/v1/unknown_route")
            .header("host", "127.0.0.1:8787")
            .header("x-korestra-session", &session)
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn guarded_routes_reject_forged_host_and_missing_session() {
        let state = test_state();
        let app = local_router(state, 8787);

        // forged Host on healthz -> 400
        let req = Request::builder()
            .uri("/healthz")
            .header("host", "evil.example")
            .body(Body::empty())
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

        // healthz with good host, no session -> OK (public-local)
        let req = Request::builder()
            .uri("/healthz")
            .header("host", "127.0.0.1:8787")
            .body(Body::empty())
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        // future data routes will require session: bootstrap w/o session but
        // with WRONG nonce -> 403 (never 401 leak about nonce validity)
        let req = Request::builder()
            .method("POST")
            .uri("/api/v1/bootstrap")
            .header("host", "127.0.0.1:8787")
            .header("origin", "http://localhost:8787")
            .header("content-type", "application/json")
            .body(Body::from(r#"{"nonce":"guessed"}"#))
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn dependency_health_reports_honest_local_status() {
        let state = test_state();
        let app = router(state.clone());

        let req = Request::builder()
            .uri("/api/v1/health/dependencies")
            .body(Body::empty())
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let v = body_json(resp).await;
        assert_eq!(v["application"], "korestra");
        for dep in ["project_store", "evidence_store", "credentials"] {
            let status = v["dependencies"][dep]["status"].as_str().unwrap();
            assert!(
                matches!(status, "ok" | "degraded" | "unavailable"),
                "{dep} must report an honest status, got {status}"
            );
            assert!(
                !v["dependencies"][dep]["detail"]
                    .as_str()
                    .unwrap()
                    .is_empty(),
                "{dep} must explain its status"
            );
        }
        // Local memory project store round-trips: must be ok in-process.
        assert_eq!(v["dependencies"]["project_store"]["status"], "ok");
        // Overall is the worst of the three, never better.
        let overall = v["status"].as_str().unwrap();
        assert!(matches!(overall, "ok" | "degraded" | "unavailable"));

        // Guarded router: dependency health needs NO session (pre-login UI),
        // but still enforces Host; project routes still need a session.
        let guarded = local_router(test_state(), 8787);
        let req = Request::builder()
            .uri("/api/v1/health/dependencies")
            .header("host", "127.0.0.1:8787")
            .body(Body::empty())
            .unwrap();
        let resp = guarded.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        let req = Request::builder()
            .uri("/api/v1/projects")
            .header("host", "127.0.0.1:8787")
            .body(Body::empty())
            .unwrap();
        let resp = guarded.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }

    /// Seen in the browser pass: a server started with
    /// `--data-dir X` reported its evidence store at `.korestra-data/evidence`
    /// (the default), so Overview showed "degraded" for a healthy store.
    #[tokio::test]
    async fn dependency_health_checks_the_evidence_store_of_the_served_data_dir() {
        let dir = std::env::temp_dir().join(format!(
            "korestra-health-datadir-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(dir.join("evidence")).unwrap();
        let mut state = test_state();
        state.maintenance.data_dir = Some(dir.clone());
        let req = Request::builder()
            .uri("/api/v1/health/dependencies")
            .body(Body::empty())
            .unwrap();
        let v = body_json(router(state).oneshot(req).await.unwrap()).await;
        let ev = &v["dependencies"]["evidence_store"];
        assert_eq!(ev["status"], "ok", "{ev}");
        assert!(
            ev["detail"]
                .as_str()
                .unwrap()
                .contains(&dir.display().to_string()),
            "{ev}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
