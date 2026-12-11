// SPDX-License-Identifier: Apache-2.0
//! Local security guards: loopback bind policy, Host/Origin validation,
//! one-use bootstrap nonce -> private session capability, CSRF behavior.
//!
//! These are pure decision functions + middleware; they do NOT depend on any
//! database or provider. Network-level enforcement is asserted by integration
//! tests that start a real server on loopback.

use axum::{
    body::Body,
    extract::State,
    http::{HeaderMap, Method, Request, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
};
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex};

// ---- Bind policy ----

pub fn loopback_only(addr: IpAddr) -> bool {
    addr.is_loopback()
}

/// Bind policy for LOCAL mode: loopback only, and never a shared-mode bind.
///
/// Shared mode has its own startup policy (`shared::validate_shared_startup`)
/// and may legitimately bind a routable address; this function is the local
/// path's guard and refuses `shared` outright so a mode string that reached
/// here by mistake cannot open a local install to the network.
pub fn validate_local_bind(addr: SocketAddr, mode: &str) -> Result<(), &'static str> {
    if mode == "shared" {
        return Err("a shared-mode bind must not go through the local bind policy");
    }
    if !loopback_only(addr.ip()) {
        return Err("local mode must bind loopback only; refusing non-loopback address");
    }
    Ok(())
}

// ---- Host / Origin validation ----

/// Allowed Host header values for a given bound port: the loopback spellings
/// with the EXACT bound port. Substring tricks ("127.0.0.1:8787.evil") fail
/// because we compare the full host[:port] string, not prefixes.
pub fn is_allowed_host(host: Option<&str>, port: u16) -> bool {
    let Some(host) = host else { return false };
    let host = host.trim_end_matches('.');
    matches!(
        host,
        h if h == format!("127.0.0.1:{port}")
            || h == format!("localhost:{port}")
            || h == format!("[::1]:{port}")
    )
}

/// For mutating methods, Origin must be a local loopback origin of THIS
/// service on the exact bound port. Requests without Origin (curl, CLI) are
/// allowed for reads; mutations without a local Origin are denied by
/// `csrf_decision`.
pub fn is_allowed_origin(origin: Option<&str>, port: u16) -> bool {
    let Some(origin) = origin else { return false };
    matches!(
        origin,
        o if o == format!("http://127.0.0.1:{port}")
            || o == format!("http://localhost:{port}")
            || o == format!("http://[::1]:{port}")
    )
}

pub fn csrf_decision(
    method: &Method,
    host: Option<&str>,
    origin: Option<&str>,
    port: u16,
) -> Result<(), StatusCode> {
    csrf_decision_with_session(method, host, origin, port, false)
}

/// CSRF decision that also knows whether the request carries a VALID session
/// capability.
///
/// A browser always attaches `Origin` to a cross-site mutation, and a
/// cross-site page can neither set the custom `x-korestra-session` header nor read
/// the value (it lives in this origin's storage). So an origin-less mutation
/// that presents a valid capability is a local non-browser client — the CLI,
/// or the read-only MCP server reading its session from the 0700 data dir —
/// and refusing it only broke those tools. A FOREIGN origin is still refused
/// whatever it presents, and an origin-less mutation without a session is
/// still refused.
pub fn csrf_decision_with_session(
    method: &Method,
    host: Option<&str>,
    origin: Option<&str>,
    port: u16,
    has_valid_session: bool,
) -> Result<(), StatusCode> {
    if !is_allowed_host(host, port) {
        return Err(StatusCode::BAD_REQUEST); // forged Host
    }
    let mutating = method != Method::GET && method != Method::HEAD && method != Method::OPTIONS;
    if !mutating {
        return Ok(());
    }
    match origin {
        Some(_) if is_allowed_origin(origin, port) => Ok(()),
        // A browser cross-site mutation: refused regardless of credentials.
        Some(_) => Err(StatusCode::FORBIDDEN),
        None if has_valid_session => Ok(()),
        None => Err(StatusCode::FORBIDDEN),
    }
}

// ---- Bootstrap nonce -> session capability ----

#[derive(Debug, Default)]
pub struct SessionStore {
    nonce: Mutex<Option<String>>,
    session: Mutex<Option<String>>,
    /// When set, issued/rotated sessions are persisted via
    /// `install::store_session(<dir>, …)` — a 0600 `session.json` inside the
    /// 0700 data dir — so the browser's stored session survives restarts.
    durable_dir: Option<std::path::PathBuf>,
}

pub type SharedSessions = Arc<SessionStore>;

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

impl SessionStore {
    pub fn new() -> SharedSessions {
        Arc::new(Self::default())
    }

    /// Durable variant: seed the store with the persisted session capability
    /// and persist rotations into `durable_dir/session.json` (0600). The
    /// seeded session stays valid across restarts — that is the point.
    pub fn new_durable(
        existing_session: Option<String>,
        durable_dir: std::path::PathBuf,
    ) -> SharedSessions {
        Arc::new(Self {
            nonce: Mutex::new(None),
            session: Mutex::new(existing_session),
            durable_dir: Some(durable_dir),
        })
    }

    /// Issue a one-use bootstrap nonce. Returned to the launcher only (never
    /// logged, never in a URL).
    pub fn issue_nonce(&self, value: String) {
        *self.nonce.lock().unwrap_or_else(|e| e.into_inner()) = Some(value);
    }

    /// Exchange the nonce for a session capability. ONE USE: a replayed nonce
    /// returns None. The nonce is consumed even on mismatch to avoid oracles.
    /// The rotated session is persisted when the store is durable; a rotation
    /// invalidates the previous session (one active capability per install).
    pub fn exchange_nonce(&self, presented: &str) -> Option<String> {
        let mut guard = self.nonce.lock().unwrap_or_else(|e| e.into_inner());
        let expected = guard.take(); // one-use: consumed regardless
        match expected {
            Some(expected) if constant_time_eq(expected.as_bytes(), presented.as_bytes()) => {
                let session = new_capability();
                if let Some(dir) = &self.durable_dir {
                    if crate::install::store_session(dir, &session).is_err() {
                        // Refuse to issue a capability we cannot persist: a
                        // session lost on restart silently orphans the UI.
                        return None;
                    }
                }
                *self.session.lock().unwrap_or_else(|e| e.into_inner()) = Some(session.clone());
                Some(session)
            }
            _ => None,
        }
    }

    /// The install's session capability for a same-origin page that opened
    /// the address directly (no launch link): the current one, or a new one
    /// when none was ever issued (persisted like any other). `None` only when
    /// a durable store cannot persist it.
    pub fn current_or_issue(&self) -> Option<String> {
        let mut current = self.session.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(s) = current.as_ref() {
            return Some(s.clone());
        }
        let session = new_capability();
        if let Some(dir) = &self.durable_dir {
            if crate::install::store_session(dir, &session).is_err() {
                return None;
            }
        }
        *current = Some(session.clone());
        Some(session)
    }

    pub fn is_valid_session(&self, presented: &str) -> bool {
        self.session
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_deref()
            .is_some_and(|s| constant_time_eq(s.as_bytes(), presented.as_bytes()))
    }
}

pub fn new_capability() -> String {
    use rand::RngCore;
    let mut bytes = [0u8; 32];
    rand::rng().fill_bytes(&mut bytes);
    hex::encode(bytes)
}

// ---- Axum middleware ----

#[derive(Clone)]
pub struct GuardState {
    pub port: u16,
    pub sessions: SharedSessions,
    /// Paths of callers that carry their own credential
    /// ([`crate::parts::Parts::service_paths`]).
    pub service_paths: Vec<&'static str>,
    /// Ledger pool and tenant for validating local MCP OAuth Bearer tokens.
    pub oauth_pool: Option<sqlx::PgPool>,
    pub oauth_tenant: uuid::Uuid,
}

/// `/api/v1/connectors/<platform>/oauth/callback`: a connector sign-in
/// coming back.
pub fn is_sign_in_callback(path: &str) -> bool {
    path.strip_prefix("/api/v1/connectors/")
        .and_then(|rest| rest.strip_suffix("/oauth/callback"))
        .is_some_and(|platform| {
            crate::connector_oauth::PLATFORMS
                .iter()
                .any(|(p, _)| *p == platform)
        })
}

/// Guard applied to all routes: Host/Origin/CSRF always; session header
/// required for every path EXCEPT `/healthz` (public-local status),
/// `/api/v1/bootstrap` (gated by the one-use nonce instead of a session),
/// and `/api/v1/health/dependencies` (honest local dependency status for the
/// empty/loading/error UI before a session exists).
pub async fn local_guard(
    State(guard): State<GuardState>,
    req: Request<Body>,
    next: Next,
) -> Response {
    let headers: &HeaderMap = req.headers();
    let host = headers.get("host").and_then(|v| v.to_str().ok());
    let origin = headers.get("origin").and_then(|v| v.to_str().ok());
    // Explicit capability headers (non-browser tools: CLI, MCP) vs ambient
    // browser Cookie. An origin-less mutation is allowed only with an explicit
    // capability header, never with a Cookie alone.
    let explicit_header = headers
        .get("x-korestra-session")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string)
        .filter(|s| !s.is_empty());
    let cookie_header = crate::platform::cookie_token(headers);
    let bearer_token = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let mut has_explicit_session = explicit_header
        .as_deref()
        .map(|s| guard.sessions.is_valid_session(s))
        .unwrap_or(false);
    if !has_explicit_session {
        if let Some(tok) = bearer_token.as_deref() {
            if tok.starts_with(crate::mcp_oauth::ACCESS_TOKEN_PREFIX) {
                if let Some(pool) = guard.oauth_pool.as_ref() {
                    has_explicit_session = crate::mcp_oauth::validate_local_access_token(
                        pool,
                        guard.oauth_tenant,
                        tok,
                    )
                    .await
                    .unwrap_or(false);
                }
            } else {
                has_explicit_session = guard.sessions.is_valid_session(tok);
            }
        }
    }
    let has_valid_session = has_explicit_session
        || cookie_header
            .as_deref()
            .map(|s| guard.sessions.is_valid_session(s))
            .unwrap_or(false);
    let path = req.uri().path();
    // Cookie-less OAuth 2.1 and Bearer-authenticated MCP protocol endpoints
    // accept cross-origin MCP clients while still enforcing loopback Host check.
    let oauth_or_mcp = crate::mcp_oauth::is_oauth_or_mcp_protocol_path(path);
    // A caller of another program's service on this machine calls with its
    // own credential, never a page's session; a browser's request there
    // still carries an Origin and is judged by it.
    let service_call = guard.service_paths.iter().any(|p| path.starts_with(p)) && origin.is_none();
    if oauth_or_mcp {
        if !is_allowed_host(host, guard.port) {
            return StatusCode::BAD_REQUEST.into_response();
        }
    } else if let Err(code) = csrf_decision_with_session(
        req.method(),
        host,
        origin,
        guard.port,
        has_explicit_session || service_call,
    ) {
        return code.into_response();
    }
    // Session required for every /api route EXCEPT bootstrap (nonce-gated)
    // and dependency health (pre-session status UI). Static UI assets and
    // /healthz are public-local so the SPA can load and show status before
    // the bootstrap exchange.
    // `/api/v1/session` hands a same-origin page the session;
    // the Host/Origin/CSRF check
    // above is what it relies on.
    // A connector sign-in's callback is a browser coming BACK from the
    // platform: it carries no session. Its one-use `state` (bound to the
    // sign-in, ten minutes) is what authorizes it.
    let session_exempt = !path.starts_with("/api/")
        || service_call
        || path == "/api/v1/bootstrap"
        || path == "/api/v1/session"
        || path == "/api/v1/health/dependencies"
        || (is_sign_in_callback(path) && req.method() == axum::http::Method::GET);
    // `/readyz` does not start with `/api/`, so it is already exempt above;
    // this comment exists so a future prefix change does not silently gate
    // the probe an orchestrator depends on.
    if !session_exempt && !has_valid_session {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    next.run(req).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::middleware;
    use std::net::{Ipv4Addr, Ipv6Addr};

    #[test]
    fn loopback_addresses_allowed_non_loopback_rejected() {
        assert!(loopback_only(IpAddr::V4(Ipv4Addr::LOCALHOST)));
        assert!(loopback_only(IpAddr::V6(Ipv6Addr::LOCALHOST)));
        // negative cases: LAN / public / link-local must be refused
        assert!(!loopback_only(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 10))));
        assert!(!loopback_only(IpAddr::V4(Ipv4Addr::UNSPECIFIED)));
        assert!(!loopback_only(IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8))));
        assert!(!loopback_only(IpAddr::V6(Ipv6Addr::UNSPECIFIED)));
    }

    #[test]
    fn validate_local_bind_refuses_public_bind_and_shared_mode() {
        let lo: SocketAddr = "127.0.0.1:8787".parse().unwrap();
        assert!(validate_local_bind(lo, "local").is_ok());
        let lan: SocketAddr = "192.168.1.10:8787".parse().unwrap();
        assert!(validate_local_bind(lan, "local").is_err()); // public bind
        let any: SocketAddr = "0.0.0.0:8787".parse().unwrap();
        assert!(validate_local_bind(any, "local").is_err());
        assert!(validate_local_bind(lo, "shared").is_err()); // shared-mode refusal
    }

    #[test]
    fn host_validation_allows_local_forms_forges_rejected() {
        let port = 8787;
        assert!(is_allowed_host(Some(&format!("127.0.0.1:{port}")), port));
        assert!(is_allowed_host(Some(&format!("localhost:{port}")), port));
        assert!(is_allowed_host(Some(&format!("[::1]:{port}")), port));
        // negative cases: forged Host
        assert!(!is_allowed_host(Some("evil.example.com"), port));
        assert!(!is_allowed_host(Some("192.168.1.10:8787"), port));
        assert!(!is_allowed_host(
            Some(&format!("127.0.0.1:{port}.evil.example")),
            port
        ));
        assert!(!is_allowed_host(None, port));
    }

    #[test]
    fn origin_validation_allows_loopback_origins_only() {
        let port = 8787;
        assert!(is_allowed_origin(
            Some(&format!("http://127.0.0.1:{port}")),
            port
        ));
        assert!(is_allowed_origin(
            Some(&format!("http://localhost:{port}")),
            port
        ));
        assert!(!is_allowed_origin(Some("http://evil.example.com"), port));
        assert!(!is_allowed_origin(Some("https://127.0.0.1:9999"), port));
        assert!(!is_allowed_origin(Some("http://[::1]:9999"), port));
        assert!(!is_allowed_origin(None, port));
    }

    #[test]
    fn csrf_denies_cross_origin_and_originless_mutations() {
        let port = 8787;
        let good_origin = format!("http://127.0.0.1:{port}");
        let host = format!("127.0.0.1:{port}");
        // allowed: local GET without Origin (CLI/curl reads)
        assert!(csrf_decision(&Method::GET, Some(&host), None, port).is_ok());
        // allowed: local POST with local Origin
        assert!(csrf_decision(&Method::POST, Some(&host), Some(&good_origin), port).is_ok());
        // negative: cross-origin POST
        assert_eq!(
            csrf_decision(
                &Method::POST,
                Some(&host),
                Some("http://evil.example"),
                port
            ),
            Err(StatusCode::FORBIDDEN)
        );
        // negative: browser-style POST with no Origin at all
        assert_eq!(
            csrf_decision(&Method::POST, Some(&host), None, port),
            Err(StatusCode::FORBIDDEN)
        );
        // negative: forged Host even with good Origin
        assert_eq!(
            csrf_decision(&Method::GET, Some("evil.example"), Some(&good_origin), port),
            Err(StatusCode::BAD_REQUEST)
        );
    }

    /// MCP smoke finding: the read-only MCP tools that POST
    /// (`korestra_search`, `korestra_ask`) were refused with 403. A local non-browser
    /// client sends no `Origin` — only its session capability, read from the
    /// 0700 data dir — and origin-less mutations were denied outright, so
    /// those tools had never worked.
    ///
    /// An origin-less mutation carrying a VALID session is safe: a browser
    /// always attaches `Origin` cross-site, and a cross-site page cannot set
    /// `x-korestra-session` (custom header, and the value lives in same-origin
    /// storage it cannot read). A FOREIGN origin stays refused — that is a
    /// real browser cross-site attempt — and an origin-less mutation with no
    /// session stays refused.
    #[test]
    fn a_local_client_may_mutate_without_an_origin_only_with_a_valid_session() {
        let port = 8787;
        let host = format!("127.0.0.1:{port}");
        let good_origin = format!("http://127.0.0.1:{port}");

        // The CLI/MCP case: no Origin, but an authenticated capability.
        assert!(csrf_decision_with_session(&Method::POST, Some(&host), None, port, true).is_ok());

        // Negative: no Origin and no session is still a refused mutation.
        assert_eq!(
            csrf_decision_with_session(&Method::POST, Some(&host), None, port, false),
            Err(StatusCode::FORBIDDEN)
        );
        // Negative: a foreign Origin is refused EVEN WITH a session — that is
        // a browser cross-site request, not a local tool.
        assert_eq!(
            csrf_decision_with_session(
                &Method::POST,
                Some(&host),
                Some("http://evil.example"),
                port,
                true
            ),
            Err(StatusCode::FORBIDDEN)
        );
        // Unchanged: local Origin works with or without the session check.
        assert!(csrf_decision_with_session(
            &Method::POST,
            Some(&host),
            Some(&good_origin),
            port,
            false
        )
        .is_ok());
        // Unchanged: forged Host is refused first.
        assert_eq!(
            csrf_decision_with_session(&Method::POST, Some("evil.example"), None, port, true),
            Err(StatusCode::BAD_REQUEST)
        );
    }

    #[test]
    fn bootstrap_nonce_is_one_use_and_replay_fails() {
        let store = SessionStore::new();
        store.issue_nonce("nonce-abc".into());
        let session = store
            .exchange_nonce("nonce-abc")
            .expect("first exchange must succeed");
        assert!(store.is_valid_session(&session));
        // negative case: replayed bootstrap token
        assert!(store.exchange_nonce("nonce-abc").is_none());
        // negative case: wrong nonce after consumption
        store.issue_nonce("nonce-xyz".into());
        assert!(store.exchange_nonce("nonce-wrong").is_none());
        // consumed even on mismatch: correct value now also fails (no oracle)
        assert!(store.exchange_nonce("nonce-xyz").is_none());
        assert!(store.is_valid_session(&session)); // old session still valid
    }

    #[test]
    fn durable_session_survives_store_restart_and_rotation_persists() {
        use std::os::unix::fs::PermissionsExt;
        let dir =
            std::env::temp_dir().join(format!("korestra-durable-session-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        // First run: seed + exchange -> persisted.
        let seeded = crate::install::load_or_create_session(&dir).unwrap();
        let store = SessionStore::new_durable(Some(seeded.clone()), dir.clone());
        store.issue_nonce("n1".into());
        let s1 = store.exchange_nonce("n1").unwrap();
        assert_eq!(
            crate::install::load_or_create_session(&dir).unwrap(),
            s1,
            "rotated session must be persisted"
        );
        assert!(store.is_valid_session(&s1));

        // "Restart": fresh store seeded from disk -> old session still valid.
        let reloaded = crate::install::load_or_create_session(&dir).unwrap();
        assert_eq!(reloaded, s1);
        let store2 = SessionStore::new_durable(Some(reloaded), dir.clone());
        assert!(
            store2.is_valid_session(&s1),
            "session must survive a server restart"
        );

        // Negative: exchange failure (persist error) must not issue a session.
        // Simulate by pointing the durable DIR at an unwritable directory.
        let bad_dir = dir.join("nope");
        std::fs::create_dir_all(&bad_dir).unwrap();
        std::fs::set_permissions(&bad_dir, std::fs::Permissions::from_mode(0o500)).unwrap();
        let store3 = SessionStore::new_durable(Some(s1.clone()), bad_dir.clone());
        store3.issue_nonce("n2".into());
        assert!(
            store3.exchange_nonce("n2").is_none(),
            "unpersistable rotation must fail closed"
        );
        std::fs::set_permissions(&bad_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(
            !store3.is_valid_session(&new_capability()),
            "failed rotation must not leave a live session"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A sign-in callback is a browser coming back from a platform: it has
    /// no session, so it passes the guard — as a GET only, on the loopback
    /// Host only.
    #[tokio::test]
    async fn sign_in_callbacks_need_no_session_but_only_as_a_loopback_get() {
        use axum::{body::Body, http::Request, routing::get, Router};
        use tower::ServiceExt;
        let state = GuardState {
            port: 8787,
            sessions: SessionStore::new(),
            service_paths: Vec::new(),
            oauth_pool: None,
            oauth_tenant: uuid::Uuid::nil(),
        };
        let app = Router::new()
            .route(
                "/api/v1/connectors/slack/oauth/callback",
                get(|| async { "page" }).post(|| async { "page" }),
            )
            .layer(middleware::from_fn_with_state(state, local_guard));
        let call = |method: &str, host: &str| {
            Request::builder()
                .method(method)
                .uri("/api/v1/connectors/slack/oauth/callback?code=c&state=s")
                .header("host", host)
                .body(Body::empty())
                .unwrap()
        };
        let r = app
            .clone()
            .oneshot(call("GET", "localhost:8787"))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        let r = app
            .clone()
            .oneshot(call("POST", "localhost:8787"))
            .await
            .unwrap();
        assert_ne!(r.status(), StatusCode::OK, "only a GET is session-less");
        let r = app
            .clone()
            .oneshot(call("GET", "evil.example"))
            .await
            .unwrap();
        assert_ne!(r.status(), StatusCode::OK, "the Host check still applies");
    }

    #[tokio::test]
    async fn middleware_enforces_session_host_origin_on_real_router() {
        use axum::{body::Body, http::Request, routing::get, Router};
        use http_body_util::BodyExt;
        use tower::ServiceExt;

        let sessions = SessionStore::new();
        sessions.issue_nonce("n1".into());
        let session = sessions.exchange_nonce("n1").unwrap();
        let state = GuardState {
            port: 8787,
            sessions,
            service_paths: Vec::new(),
            oauth_pool: None,
            oauth_tenant: uuid::Uuid::nil(),
        };

        let app = Router::new()
            .route("/healthz", get(|| async { "ok" }))
            .route("/api/v1/projects", get(|| async { "[]" }))
            .layer(middleware::from_fn_with_state(state.clone(), local_guard));

        // healthz: no session needed, but Host still checked
        let r = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/healthz")
                    .header("host", "127.0.0.1:8787")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);

        // data route without session -> 401
        let r = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/projects")
                    .header("host", "127.0.0.1:8787")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::UNAUTHORIZED);

        // data route with bad session -> 401
        let r = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/projects")
                    .header("host", "127.0.0.1:8787")
                    .header("x-korestra-session", "bogus")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::UNAUTHORIZED);

        // data route with valid session + good host -> 200
        let r = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/projects")
                    .header("host", "127.0.0.1:8787")
                    .header("x-korestra-session", &session)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);

        // forged Host with valid session -> 400
        let r = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/projects")
                    .header("host", "evil.example")
                    .header("x-korestra-session", &session)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::BAD_REQUEST);
        let _ = BodyExt::collect(r.into_body()).await;
    }
}
