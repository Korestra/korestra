// SPDX-License-Identifier: Apache-2.0
//! Bookmarklet clipper.
//! The bookmarklet opens this app with the page's URL. The page, which has
//! the local session, POSTs it onto the project's web source.

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Value};
use uuid::Uuid;

use crate::caller::{ApiError, Caller};
use crate::AppState;

#[derive(Debug, Deserialize)]
pub struct ClipBody {
    pub url: String,
}

/// The bookmarklet. It navigates to this app so the POST uses the session.
pub fn bookmarklet(origin: &str) -> String {
    let origin = origin.trim_end_matches('/');
    format!(
        "javascript:(function(){{location.href={}+encodeURIComponent(location.href);}})()",
        serde_json::to_string(&format!("{origin}/clip?url=")).unwrap_or_else(|_| "''".into())
    )
}

/// `POST /api/v1/projects/{id}/clip`
pub async fn clip(
    State(state): State<AppState>,
    caller: Caller,
    Path(id): Path<Uuid>,
    Json(body): Json<ClipBody>,
) -> Result<Json<Value>, ApiError> {
    state
        .authorize(
            &caller,
            Some(korestra_domain::ProjectId::from_uuid(id)),
            korestra_domain::authz::Action::ManageSources,
        )
        .await?;
    let pool = state.pg.clone().ok_or_else(|| {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error": "ledger_unavailable"})),
        )
    })?;
    let url = reqwest::Url::parse(body.url.trim()).map_err(|_| {
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({"error": "invalid_url", "detail": "that is not a URL"})),
        )
    })?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({"error": "invalid_url", "detail": "only http(s) pages can be clipped"})),
        ));
    }
    crate::web_fetch::check_public_url(&url)
        .await
        .map_err(|e| {
            (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({"error": "not_public", "detail": e})),
            )
        })?;
    let tenant = *caller.context.tenant_id.as_uuid();
    let url_text = url.to_string();
    let host = url.host_str().unwrap_or("web").to_string();
    let existing: Option<Uuid> = sqlx::query_scalar(
        "SELECT id FROM project_links
          WHERE tenant_id = $1 AND project_id = $2 AND provider = 'web' AND page_id = $3",
    )
    .bind(tenant)
    .bind(id)
    .bind(&url_text)
    .fetch_optional(&pool)
    .await
    .map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": "clip_failed", "detail": e.to_string()})),
        )
    })?;
    if let Some(link) = existing {
        return Ok(Json(json!({"id": link, "url": url_text, "already": true})));
    }
    crate::web_fetch::ensure_web_source(&pool, tenant, id)
        .await
        .map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": "clip_failed", "detail": e.to_string()})),
            )
        })?;
    let link = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO project_links (tenant_id, project_id, id, url, provider, container, kind, page_id, label, created_at)
         VALUES ($1, $2, $3, $4, 'web', $5, 'web_page', $4, $6, NOW())",
    )
    .bind(tenant)
    .bind(id)
    .bind(link)
    .bind(&url_text)
    .bind(&host)
    .bind(format!("Clipped page {host}"))
    .execute(&pool)
    .await
    .map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": "clip_failed", "detail": e.to_string()})),
        )
    })?;
    Ok(Json(json!({"id": link, "url": url_text, "already": false})))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_bookmarklet_opens_this_app_with_the_page_url() {
        let js = bookmarklet("http://127.0.0.1:8787");
        assert!(js.starts_with("javascript:"));
        assert!(js.contains("http://127.0.0.1:8787/clip?url="));
        assert!(js.contains("encodeURIComponent(location.href)"));
    }
}
