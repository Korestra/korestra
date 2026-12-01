// SPDX-License-Identifier: Apache-2.0
//! Repo map.
//! A short projection of the manifests, services and OpenAPI documents the
//! agent has kept. Rebuilt on read. Not part of the memory document.

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::Json;
use serde_json::{json, Value};
use sqlx::{PgPool, Row};
use uuid::Uuid;

use crate::caller::{ApiError, Caller};
use crate::AppState;

/// Whether a coding-context task should carry the map.
pub fn task_is_code(task: &str) -> bool {
    let t = task.to_lowercase();
    [
        "code",
        "repo",
        "service",
        "api",
        "function",
        "file",
        "implement",
        "crate",
        "module",
        "endpoint",
        "openapi",
        "manifest",
    ]
    .iter()
    .any(|w| {
        t.split(|c: char| !c.is_alphanumeric())
            .any(|part| part == *w)
    })
}

fn kind_of(item_ref: &str) -> Option<&'static str> {
    let name = item_ref
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(item_ref)
        .to_lowercase();
    if matches!(
        name.as_str(),
        "package.json"
            | "cargo.toml"
            | "go.mod"
            | "pyproject.toml"
            | "pom.xml"
            | "composer.json"
            | "gemfile"
            | "chart.yaml"
            | "dockerfile"
            | "docker-compose.yml"
            | "docker-compose.yaml"
            | "compose.yaml"
            | "compose.yml"
    ) || name.ends_with(".csproj")
    {
        Some("manifest")
    } else if name.contains("openapi") || name == "swagger.json" || name == "swagger.yaml" {
        Some("openapi")
    } else {
        None
    }
}

fn service_name(item_ref: &str) -> String {
    let parts: Vec<&str> = item_ref.split('/').filter(|p| !p.is_empty()).collect();
    if parts.len() >= 2 {
        parts[parts.len() - 2].to_string()
    } else {
        parts.first().copied().unwrap_or(item_ref).to_string()
    }
}

pub async fn lines(pool: &PgPool, tenant: Uuid, project: Uuid) -> Result<Vec<Value>, String> {
    let rows = sqlx::query(
        "SELECT DISTINCT ON (item_ref) item_ref, left(body, 240) AS body
           FROM reference_entries
          WHERE tenant_id = $1 AND project_id = $2
            AND superseded = false AND entry_kind = 'content'
          ORDER BY item_ref, observed_at DESC
          LIMIT 400",
    )
    .bind(tenant)
    .bind(project)
    .fetch_all(pool)
    .await
    .map_err(|e| e.to_string())?;
    let mut out = Vec::new();
    for row in rows {
        let item: String = row.get("item_ref");
        let Some(kind) = kind_of(&item) else {
            continue;
        };
        let body: String = row.get("body");
        out.push(json!({
            "kind": kind,
            "name": service_name(&item),
            "path": item,
            "detail": body.split_whitespace().take(24).collect::<Vec<_>>().join(" "),
            "citation": item,
        }));
        if out.len() == 40 {
            break;
        }
    }
    Ok(out)
}

/// Add the map to a compiled context when the task is about code.
pub async fn attach(pool: &PgPool, tenant: Uuid, project: Uuid, task: &str, context: &mut Value) {
    if !task_is_code(task) {
        return;
    }
    if let Ok(map) = lines(pool, tenant, project).await {
        context["repo_map"] = json!(map);
    }
}

/// `GET /api/v1/projects/{id}/repo-map`
pub async fn get_map(
    State(state): State<AppState>,
    caller: Caller,
    Path(id): Path<Uuid>,
) -> Result<Json<Value>, ApiError> {
    state
        .authorize(
            &caller,
            Some(korestra_domain::ProjectId::from_uuid(id)),
            korestra_domain::authz::Action::ReadContent,
        )
        .await?;
    let pool = state.pg.clone().ok_or_else(|| {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error": "ledger_unavailable"})),
        )
    })?;
    let tenant = *caller.context.tenant_id.as_uuid();
    let lines = lines(&pool, tenant, id).await.map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": "repo_map_failed", "detail": e})),
        )
    })?;
    Ok(Json(json!({"lines": lines, "rebuilt": true})))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn code_tasks_get_the_map_and_a_policy_question_does_not() {
        assert!(task_is_code("how is the billing service implemented"));
        assert!(!task_is_code("what is the vacation policy"));
    }

    #[test]
    fn a_manifest_and_an_openapi_file_are_mapped() {
        assert_eq!(kind_of("billing/package.json"), Some("manifest"));
        assert_eq!(kind_of("docs/openapi.yaml"), Some("openapi"));
        assert_eq!(kind_of("notes/meeting.md"), None);
        assert_eq!(service_name("services/billing/package.json"), "billing");
    }
}
