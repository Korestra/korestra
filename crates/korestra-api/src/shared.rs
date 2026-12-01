// SPDX-License-Identifier: Apache-2.0
//! Shared-organization mode — login, session guard, administration.
//!
//! The boundary this module draws:
//!
//! * **Local mode has no login screen and is loopback-only.** Shared mode has
//!   a login and may be reached over a network. They are different routers:
//!   the shared router has no `/api/v1/bootstrap` route at all, so the
//!   local no-login exchange is not merely disabled remotely, it does not
//!   exist in the shared process. Conversely the local router has no login.
//! * **Tenant comes from membership.** `resolve_caller` never reads a tenant
//!   from a header, a query parameter or a token claim other than through the
//!   membership row keyed on (issuer, subject). A forged `x-korestra-tenant` is
//!   ignored because nothing reads it.
//! * **Roles are re-read per request.** The session stores no role. A role
//!   changed or revoked between two requests is in force on the second one.

use std::sync::Arc;

use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, Method, Request, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use korestra_domain::authz::{Action, ServicePurpose, TenantRole};
use korestra_domain::TenantId;
use korestra_storage::membership::PgMembershipStore;
use serde::Deserialize;
use uuid::Uuid;

use crate::caller::{unauthorized, ApiError, Caller, CallerPrincipal};
use crate::AppState;

/// Everything shared mode needs that local mode does not have.
///
/// `Debug` deliberately omits what the way to sign in keeps, which may hold
/// a secret: a `Debug` print is exactly how a secret ends up in a log line.
pub struct SharedState {
    pub tenant: TenantId,
    /// What the organization's way to sign in keeps for it, when that is
    /// something other than the accounts of the server in front.
    pub sign_in: Option<Arc<dyn std::any::Any + Send + Sync>>,
    pub members: PgMembershipStore,
    /// The externally reachable base URL (scheme + host [+ port]) this
    /// deployment is served on. Used for Origin checks and for the
    /// post-login redirect; never guessed from the request.
    pub public_base_url: String,
    pub session_ttl_hours: i64,
}

impl std::fmt::Debug for SharedState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SharedState")
            .field("tenant", &self.tenant)
            .field("public_base_url", &self.public_base_url)
            .field("session_ttl_hours", &self.session_ttl_hours)
            .finish_non_exhaustive()
    }
}

pub type SharedHandle = Arc<SharedState>;

// ---------------------------------------------------------------------------
// Request guard
// ---------------------------------------------------------------------------

fn header<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|v| v.to_str().ok())
}

/// Paths reachable without a session: status, and the login handshake itself.
/// Everything else in shared mode requires an authenticated caller.
fn session_exempt(path: &str) -> bool {
    path == "/healthz"
        || path == "/readyz"
        || path == "/api/v1/health/dependencies"
        || path == "/api/v1/auth/login"
        || path == "/api/v1/auth/callback"
        || !path.starts_with("/api/")
}

/// CSRF for shared mode: a mutation carrying a browser `Origin` must name
/// this deployment. With `KORESTRA_PUBLIC_URL` set, that is the only origin.
/// With it unset, the origin's host must be the `Host` the browser called
/// (`platform::origin_allowed`). An origin-less mutation is a non-browser
/// client and is allowed only with a valid capability.
fn shared_csrf(
    method: &Method,
    headers: &HeaderMap,
    public_base_url: &str,
    has_capability: bool,
) -> Result<(), StatusCode> {
    let mutating = method != Method::GET && method != Method::HEAD && method != Method::OPTIONS;
    if !mutating {
        return Ok(());
    }
    match header(headers, "origin") {
        Some(o) if crate::platform::origin_allowed(o, headers, public_base_url) => Ok(()),
        Some(_) => Err(StatusCode::FORBIDDEN),
        None if has_capability => Ok(()),
        None => Err(StatusCode::FORBIDDEN),
    }
}

/// The session guard: the origin check, who is asking, and the caller on the
/// request.
pub async fn shared_guard(
    State((state, shared)): State<(AppState, SharedHandle)>,
    req: Request<Body>,
    next: Next,
) -> Response {
    let headers = req.headers().clone();
    let path = req.uri().path().to_string();
    let (parts, body) = req.into_parts();
    // The server in front (`platform.rs`) authenticated this request and
    // resolved the caller in this organization before forwarding it. A typed
    // request extension cannot come from the wire. Otherwise the resolver of
    // this server is asked.
    let caller = match parts.extensions.get::<Caller>() {
        Some(c) => Some(c.clone()),
        None => state.callers().resolve(&state, &parts).await.ok(),
    };
    let mut req = Request::from_parts(parts, body);

    // Non-browser clients without an Origin must prove an explicit header
    // capability (`x-korestra-session` / `Authorization: Bearer`), never an
    // ambient browser Cookie.
    let has_explicit_capability =
        caller.is_some() && crate::platform::explicit_session_token(&headers).is_some();
    if let Err(code) = shared_csrf(
        req.method(),
        &headers,
        &shared.public_base_url,
        has_explicit_capability,
    ) {
        return code.into_response();
    }
    if !session_exempt(&path) {
        let Some(caller) = caller else {
            return unauthorized().into_response();
        };
        req.extensions_mut().insert(caller);
    } else if let Some(caller) = caller {
        // Authenticated calls to exempt paths still carry their identity
        // (e.g. logout, or /auth/me behind the same prefix).
        req.extensions_mut().insert(caller);
    }
    next.run(req).await
}

// ---------------------------------------------------------------------------
// Login
// ---------------------------------------------------------------------------

pub async fn logout(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, ApiError> {
    let shared = require_shared(&state)?;
    let Some(token) = header(&headers, "x-korestra-session") else {
        return Err(unauthorized());
    };
    let revoked = shared
        .members
        .revoke_session(token)
        .await
        .map_err(storage_error)?;
    Ok(Json(serde_json::json!({"revoked": revoked})))
}

pub async fn whoami(
    State(state): State<AppState>,
    caller: Caller,
) -> Result<Json<serde_json::Value>, ApiError> {
    let shared = require_shared(&state)?;
    let CallerPrincipal::Human(resolved) = &caller.principal else {
        return Err(unauthorized());
    };
    let grants = shared
        .members
        .grants_for(resolved, None)
        .await
        .map_err(storage_error)?;
    Ok(Json(serde_json::json!({
        "tenant_id": resolved.tenant_id.to_string(),
        "principal_id": resolved.principal_id.to_string(),
        "email": resolved.email,
        "display_name": resolved.display_name,
        "tenant_role": grants.tenant_role.as_str(),
        "status": grants.status.as_str(),
    })))
}

// ---------------------------------------------------------------------------
// Administration
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
pub struct RoleRequest {
    pub role: String,
}

pub async fn set_member_role(
    State(state): State<AppState>,
    caller: Caller,
    Path(principal): Path<Uuid>,
    Json(req): Json<RoleRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let shared = require_shared(&state)?;
    state
        .authorize(&caller, None, Action::ManageMembers)
        .await?;
    let CallerPrincipal::Human(actor) = &caller.principal else {
        return Err(unauthorized());
    };
    let role = TenantRole::parse(&req.role).ok_or_else(|| bad_request("unknown role"))?;
    if role == TenantRole::Owner && actor.tenant_role != TenantRole::Owner {
        return Err((
            StatusCode::FORBIDDEN,
            Json(serde_json::json!({
                "error": "owner_only",
                "detail": "only an owner can grant the owner role"
            })),
        ));
    }
    crate::platform::change_role(
        shared.members.pool(),
        *shared.tenant.as_uuid(),
        actor.tenant_role,
        principal,
        role,
    )
    .await?;
    Ok(Json(serde_json::json!({"role": role.as_str()})))
}

pub async fn deprovision_member(
    State(state): State<AppState>,
    caller: Caller,
    Path(principal): Path<Uuid>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let shared = require_shared(&state)?;
    state
        .authorize(&caller, None, Action::ManageMembers)
        .await?;
    let CallerPrincipal::Human(actor) = &caller.principal else {
        return Err(unauthorized());
    };
    let sessions_killed = crate::platform::remove_member(
        shared.members.pool(),
        *shared.tenant.as_uuid(),
        actor.tenant_role,
        Some(*actor.principal_id.as_uuid()),
        principal,
    )
    .await?;
    Ok(Json(serde_json::json!({
        "deprovisioned": principal.to_string(),
        "sessions_revoked": sessions_killed,
    })))
}

#[derive(Deserialize)]
pub struct ServiceIdentityRequest {
    pub name: String,
    pub purpose: String,
    #[serde(default)]
    pub source_kind: Option<String>,
}

pub async fn create_service_identity(
    State(state): State<AppState>,
    caller: Caller,
    Json(req): Json<ServiceIdentityRequest>,
) -> Result<(StatusCode, Json<serde_json::Value>), ApiError> {
    let shared = require_shared(&state)?;
    state.authorize(&caller, None, Action::ManageTenant).await?;
    let purpose =
        ServicePurpose::parse(&req.purpose).ok_or_else(|| bad_request("unknown purpose"))?;
    if purpose == ServicePurpose::Collect && req.source_kind.as_deref().unwrap_or("").is_empty() {
        return Err(bad_request(
            "a collector identity must name the source kind it may collect",
        ));
    }
    let (token, id) = shared
        .members
        .create_service_identity(
            shared.tenant,
            &req.name,
            purpose,
            req.source_kind.as_deref().unwrap_or(""),
            Some(caller.context.principal_id),
        )
        .await
        .map_err(storage_error)?;
    // Shown once. The ledger holds only the hash.
    Ok((
        StatusCode::CREATED,
        Json(serde_json::json!({
            "id": id.to_string(),
            "token": token,
            "purpose": purpose.as_str(),
        })),
    ))
}

// ---------------------------------------------------------------------------

pub fn require_shared(state: &AppState) -> Result<SharedHandle, ApiError> {
    state.shared.clone().ok_or_else(|| {
        (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"error": "shared_mode_not_enabled"})),
        )
    })
}

pub fn bad_request(detail: &str) -> ApiError {
    (
        StatusCode::BAD_REQUEST,
        Json(serde_json::json!({"error": "bad_request", "detail": detail})),
    )
}

pub fn storage_error(e: impl std::fmt::Display) -> ApiError {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(serde_json::json!({"error": "storage", "detail": e.to_string()})),
    )
}

/// The authentication and administration routes. Composed into the shared
/// router alongside the product routes.
pub fn auth_routes() -> Router<AppState> {
    Router::new()
        .route("/api/v1/auth/logout", post(logout))
        .route("/api/v1/auth/me", get(whoami))
        .route("/api/v1/admin/members/{principal}", post(set_member_role))
        .route(
            "/api/v1/admin/members/{principal}/deprovision",
            post(deprovision_member),
        )
        .route(
            "/api/v1/admin/service-identities",
            post(create_service_identity),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(origin: Option<&str>, host: Option<&str>) -> HeaderMap {
        let mut headers = HeaderMap::new();
        if let Some(origin) = origin {
            headers.insert(axum::http::header::ORIGIN, origin.parse().expect("origin"));
        }
        if let Some(host) = host {
            headers.insert(axum::http::header::HOST, host.parse().expect("host"));
        }
        headers
    }

    #[test]
    fn shared_csrf_matches_this_deployments_origin_only() {
        let base = "https://memory.example.com";
        assert!(shared_csrf(&Method::GET, &headers(None, None), base, false).is_ok());
        assert!(shared_csrf(&Method::POST, &headers(Some(base), None), base, true).is_ok());
        // a CLI/worker: no Origin, but a capability
        assert!(shared_csrf(&Method::POST, &headers(None, None), base, true).is_ok());
        // negative: a browser page on another origin
        assert_eq!(
            shared_csrf(
                &Method::POST,
                &headers(Some("https://evil.example"), None),
                base,
                true
            ),
            Err(StatusCode::FORBIDDEN)
        );
        // negative: no Origin and no capability
        assert_eq!(
            shared_csrf(&Method::POST, &headers(None, None), base, false),
            Err(StatusCode::FORBIDDEN)
        );
    }

    #[test]
    fn shared_csrf_without_a_public_url_uses_the_host_the_browser_called() {
        let same = headers(Some("http://10.0.0.5:8787"), Some("10.0.0.5:8787"));
        assert!(shared_csrf(&Method::POST, &same, "", true).is_ok());
        let foreign = headers(Some("https://evil.example"), Some("10.0.0.5:8787"));
        assert_eq!(
            shared_csrf(&Method::POST, &foreign, "", true),
            Err(StatusCode::FORBIDDEN)
        );
    }

    #[test]
    fn the_shared_router_has_no_local_bootstrap_route() {
        // Structural, not behavioural: the local no-login exchange must not
        // be part of the shared surface at all.
        let routes = format!("{:?}", auth_routes());
        assert!(!routes.contains("bootstrap"));
    }
}
