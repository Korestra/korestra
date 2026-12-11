// SPDX-License-Identifier: Apache-2.0
//! Coding-context compile route. Authorization mirrors every
//! other route: session-guarded, project ownership validated against the
//! request context tenant BEFORE compilation exposes any content.
//!
//! The checkout mapping (branch/commit) is SUPPLIED by the caller and
//! validated against the configured repo ref; the compiler refuses a
//! mismatched checkout rather than inventing repository paths. Readiness
//! blocks only relevant critical uncertainty; budget shortfalls fail
//! explicitly with the critical items named (never silently truncated).

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::Json;
use korestra_domain::ProjectId;
use korestra_storage::context::{CompileRequest, ContextError};
use serde::Deserialize;

use crate::caller::Caller;
use crate::AppState;

#[derive(Deserialize)]
pub struct CompileContextRequest {
    pub task: String,
    pub branch: String,
    pub commit: String,
    #[serde(default)]
    pub component: Option<String>,
    #[serde(default = "default_budget")]
    pub budget_chars: u32,
    /// Open issues the caller knows about (e.g. from the ticket system).
    /// Readiness evaluates RELEVANCE against the task; unrelated issues
    /// never block.
    #[serde(default)]
    pub open_issues: Vec<String>,
}

fn default_budget() -> u32 {
    8000
}

pub async fn compile_context(
    State(state): State<AppState>,
    caller: Caller,
    axum::extract::Path(project_id): axum::extract::Path<uuid::Uuid>,
    Json(req): Json<CompileContextRequest>,
) -> Result<impl IntoResponse, (StatusCode, Json<serde_json::Value>)> {
    state
        .authorize(
            &caller,
            Some(korestra_domain::ProjectId::from_uuid(project_id)),
            korestra_domain::authz::Action::ReadContent,
        )
        .await?;
    // Authorization first: project must exist AND belong to the tenant.
    let project_ok = state
        .projects
        .get_project(caller.context.tenant_id, ProjectId::from_uuid(project_id))
        .await
        .ok()
        .flatten()
        .is_some();
    if !project_ok {
        return Err((
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"error": "project_not_found"})),
        ));
    }
    if req.task.trim().is_empty() || req.branch.trim().is_empty() || req.commit.trim().is_empty() {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": "missing_required_fields"})),
        ));
    }

    // The repo ref comes from launch/runtime configuration (loopback local
    // checkout). Without a configured checkout, compilation is refused —
    // never silently compiled against an unknown checkout.
    let Some(repo_ref) = state.repo_ref.clone() else {
        return Err((
            StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({
                "error": "checkout_not_configured",
                "detail": "context compilation requires a validated repository checkout (configure via launch)"
            })),
        ));
    };

    let compiler = korestra_storage::context::ContextCompiler::new(repo_ref);
    let creq = CompileRequest {
        context: caller.context,
        project_id: ProjectId::from_uuid(project_id),
        task: req.task,
        branch: req.branch,
        commit: req.commit,
        component: req.component,
        budget_chars: req.budget_chars,
    };
    let issue_refs: Vec<&str> = req.open_issues.iter().map(String::as_str).collect();
    let compiled = compiler
        .compile_with_open_issues(&creq, &issue_refs)
        .map_err(context_error)?;
    let mut body = serde_json::to_value(compiled).unwrap_or_default();
    if let Some(pool) = state.pg.as_ref() {
        crate::repo_map::attach(
            pool,
            *caller.context.tenant_id.as_uuid(),
            project_id,
            &creq.task,
            &mut body,
        )
        .await;
    }
    Ok((StatusCode::OK, Json(body)))
}

fn context_error(e: ContextError) -> (StatusCode, Json<serde_json::Value>) {
    let (code, kind) = match &e {
        ContextError::BranchMismatch { .. } | ContextError::CommitMismatch { .. } => {
            (StatusCode::CONFLICT, "checkout_mismatch")
        }
        ContextError::BudgetTooSmall(_) => (StatusCode::UNPROCESSABLE_ENTITY, "budget_too_small"),
        ContextError::UnsupportedLanguage(_) => {
            (StatusCode::UNPROCESSABLE_ENTITY, "unsupported_language")
        }
    };
    (
        code,
        Json(serde_json::json!({"error": kind, "detail": e.to_string()})),
    )
}
