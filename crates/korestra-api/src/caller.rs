// SPDX-License-Identifier: Apache-2.0
//! Who is calling, and may they do this?
//!
//! Every handler once read `AppState::local_context` — one implicit
//! principal for the whole process. That is exactly right for local mode and
//! exactly wrong for a shared organization, where the tenant and principal
//! are properties of the REQUEST.
//!
//! [`Caller`] is that per-request identity. It is produced by the mode's
//! middleware and read by handlers through an extractor that **fails closed**:
//! in shared mode, a handler reached without an authenticated caller returns
//! 401 rather than silently borrowing the process identity. A forgotten
//! guard is then a broken request, not a privilege escalation.

use axum::extract::FromRequestParts;
use axum::http::request::Parts;
use axum::http::StatusCode;
use axum::Json;
use korestra_domain::authz::Action;
use korestra_domain::{ProjectId, RequestContext};
use korestra_storage::membership::{ResolvedPrincipal, ServiceIdentity};

use crate::AppState;

/// What kind of identity is making the request.
#[derive(Clone, Debug)]
pub enum CallerPrincipal {
    /// Local mode: the single implicit operator. There is no weaker role to
    /// hold and no other principal to be.
    LocalOwner,
    /// Shared mode: a person who signed in.
    Human(Box<ResolvedPrincipal>),
    /// Shared mode: a purpose-bound machine identity (collector, worker).
    Service(Box<ServiceIdentity>),
}

#[derive(Clone, Debug)]
pub struct Caller {
    pub context: RequestContext,
    pub principal: CallerPrincipal,
}

impl Caller {
    pub fn local(context: RequestContext) -> Self {
        Self {
            context,
            principal: CallerPrincipal::LocalOwner,
        }
    }

    pub fn is_service(&self) -> bool {
        matches!(self.principal, CallerPrincipal::Service(_))
    }

    /// A stable string for audit records (`review_decisions.actor_id` uses
    /// the principal UUID; this is for logs and responses).
    pub fn display(&self) -> String {
        match &self.principal {
            CallerPrincipal::LocalOwner => "local-owner".into(),
            CallerPrincipal::Human(p) => p
                .email
                .clone()
                .unwrap_or_else(|| format!("sub:{}", p.subject)),
            CallerPrincipal::Service(s) => format!("service:{}", s.name),
        }
    }
}

pub type ApiError = (StatusCode, Json<serde_json::Value>);

/// Build a JSON API error response with a stable error code and human detail.
pub fn api_error(status: StatusCode, code: &str, detail: impl Into<String>) -> ApiError {
    (
        status,
        Json(serde_json::json!({
            "error": code,
            "detail": detail.into(),
        })),
    )
}

/// Build an HTTP 500 JSON response without exposing raw database/OS error text
/// to clients. The underlying error is logged server-side.
pub fn internal_error(code: &str, err: impl std::fmt::Display) -> ApiError {
    tracing::error!(error_code = code, error = %err, "internal server error");
    api_error(
        StatusCode::INTERNAL_SERVER_ERROR,
        code,
        "internal server error",
    )
}

pub fn unauthorized() -> ApiError {
    (
        StatusCode::UNAUTHORIZED,
        Json(serde_json::json!({"error": "unauthenticated"})),
    )
}

pub fn forbidden(action: Action, reason: &str) -> ApiError {
    (
        StatusCode::FORBIDDEN,
        Json(serde_json::json!({
            "error": "forbidden",
            "action": action.as_str(),
            "reason": reason,
        })),
    )
}

impl FromRequestParts<AppState> for Caller {
    type Rejection = ApiError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        if let Some(caller) = parts.extensions.get::<Caller>() {
            return Ok(caller.clone());
        }
        // The resolver of the way this process runs decides; with sign-in it
        // fails closed, so a forgotten guard is a refused request.
        state.callers().resolve(state, parts).await
    }
}

impl AppState {
    /// The sources this caller may read in one project, or `None` where
    /// every source is theirs.
    ///
    /// Computed fresh per request. Caching it would be the bug the policy
    /// epoch exists to catch: a revocation must take effect on the next
    /// request, not when a cache decides to expire.
    pub async fn source_scope(
        &self,
        caller: &Caller,
        project: ProjectId,
    ) -> Result<Option<korestra_storage::policy::SourceScope>, ApiError> {
        self.policy().readable_sources(caller, project).await
    }

    /// What `caller` may do in `project`, from the same policy the routes
    /// use: the screens show only this. `None`: no person (a machine
    /// identity), or the grants could not be read.
    pub async fn access(&self, caller: &Caller, project: ProjectId) -> Option<serde_json::Value> {
        self.policy().describe(caller, project).await
    }

    /// Authorize `action` for `caller`, optionally scoped to a project.
    ///
    /// The policy is asked on every call, so a role changed or revoked a
    /// second ago is already in force: a session carries no role snapshot.
    pub async fn authorize(
        &self,
        caller: &Caller,
        project: Option<ProjectId>,
        action: Action,
    ) -> Result<(), ApiError> {
        match self.policy().can(caller, action, project.into()).await? {
            Ok(()) => Ok(()),
            Err(refused) => Err(forbidden(action, &refused.0)),
        }
    }
}
