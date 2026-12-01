// SPDX-License-Identifier: Apache-2.0
//! What Korestra found for a project by itself, for the Projects screen.
//!
//! `GET  /api/v1/projects/{id}/discovery` — the search names and topics, each
//!      tool's latest search, each link with how many of its items were found
//!      to be about the project, and what was found.
//! `POST /api/v1/projects/{id}/discovery/run` — search now (local mode).

use std::str::FromStr;

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::Json;
use serde_json::{json, Value};
use sqlx::{PgPool, Row};
use uuid::Uuid;

use korestra_domain::ProjectId;

use crate::caller::Caller;
use crate::AppState;

type Refusal = (StatusCode, Json<Value>);

fn refuse(code: StatusCode, error: &str, detail: impl Into<String>) -> Refusal {
    (code, Json(json!({"error": error, "detail": detail.into()})))
}

fn internal(e: impl std::fmt::Display) -> Refusal {
    refuse(StatusCode::INTERNAL_SERVER_ERROR, "internal", e.to_string())
}

async fn allowed(
    state: &AppState,
    caller: &Caller,
    id: &str,
    action: korestra_domain::authz::Action,
) -> Result<(PgPool, Uuid, Uuid), Refusal> {
    let project = ProjectId::from_str(id)
        .map_err(|_| refuse(StatusCode::NOT_FOUND, "not_found", "project not found"))?;
    crate::projects::gate(state, caller, Some(project), action)
        .await
        .map_err(|(code, body)| {
            (
                code,
                Json(serde_json::to_value(&body.0).unwrap_or_default()),
            )
        })?;
    let pool = state.pg.clone().ok_or_else(|| {
        refuse(
            StatusCode::SERVICE_UNAVAILABLE,
            "ledger_unavailable",
            "discovery needs the ledger database",
        )
    })?;
    Ok((
        pool,
        *caller.context.tenant_id.as_uuid(),
        *project.as_uuid(),
    ))
}

/// Everything the Projects screen shows about discovery. `readable` is the
/// caller's source scope in shared mode (`None`: every source): found items
/// and per-link counts come only from sources the caller may read.
pub async fn discovery_view(
    pool: &PgPool,
    tenant: Uuid,
    project: Uuid,
    readable: Option<&[Uuid]>,
) -> Result<Value, sqlx::Error> {
    let scoped = readable.is_some();
    let readable: Vec<Uuid> = readable.map(<[Uuid]>::to_vec).unwrap_or_default();
    let profile = sqlx::query(
        "SELECT names, topics, decided_by, note, reports, created_at
           FROM project_search_profiles WHERE tenant_id = $1 AND project_id = $2",
    )
    .bind(tenant)
    .bind(project)
    .fetch_optional(pool)
    .await?;
    let (profile_json, reports) = match profile {
        Some(r) => (
            json!({
                "names": r.get::<Value, _>("names"),
                "topics": r.get::<Value, _>("topics"),
                "decided_by": r.get::<String, _>("decided_by"),
                "note": r.get::<String, _>("note"),
                "updated_at": r.get::<chrono::DateTime<chrono::Utc>, _>("created_at"),
            }),
            r.get::<Value, _>("reports"),
        ),
        None => (Value::Null, json!({})),
    };
    let mut tools = Vec::new();
    for provider in [
        "jira",
        "confluence",
        "github",
        "slack",
        "google_drive",
        "google_chat",
    ] {
        let r = &reports[provider];
        tools.push(json!({
            "provider": provider,
            "at": r["at"],
            "skipped": r["skipped"],
            "error": r["error"],
            "found": r["found"].as_u64().unwrap_or(0),
            "stored": r["stored"].as_u64().unwrap_or(0),
            "in_links": r["in_links"].as_u64().unwrap_or(0),
        }));
    }

    // Per link: its items found to be about the project, and set aside.
    let counts: Vec<(String, String, i64)> = sqlx::query_as(
        "SELECT container, verdict, count(*) FROM item_relevance
          WHERE tenant_id = $1 AND project_id = $2 AND container <> ''
            AND (NOT $3 OR source_id = ANY($4))
          GROUP BY container, verdict",
    )
    .bind(tenant)
    .bind(project)
    .bind(scoped)
    .bind(&readable)
    .fetch_all(pool)
    .await?;
    let links: Vec<(Uuid, String, String, String, String, String)> = sqlx::query_as(
        "SELECT id, url, provider, container, kind, label FROM project_links
          WHERE tenant_id = $1 AND project_id = $2 ORDER BY created_at",
    )
    .bind(tenant)
    .bind(project)
    .fetch_all(pool)
    .await?;
    let links: Vec<Value> = links
        .into_iter()
        .map(|(id, url, provider, container, kind, label)| {
            let key = crate::relevance::link_container(&provider, &container);
            let n = |verdict: &str| {
                counts
                    .iter()
                    .filter(|(c, v, _)| c.eq_ignore_ascii_case(&key) && v == verdict)
                    .map(|(_, _, n)| *n)
                    .sum::<i64>()
            };
            json!({
                "id": id, "url": url, "provider": provider, "container": container,
                "kind": kind, "label": label,
                "about_project": n("relevant"), "set_aside": n("not_relevant"),
            })
        })
        .collect();

    let found = sqlx::query(
        r#"
        SELECT DISTINCT ON (r.item_ref) r.item_ref, r.metadata, r.observed_timestamp,
               v.verdict, v.reason
          FROM source_revisions r
          JOIN sources s ON s.tenant_id = r.tenant_id AND s.project_id = r.project_id
                        AND s.id = r.source_id AND s.provider = 'reference'
          LEFT JOIN item_relevance v ON v.tenant_id = r.tenant_id
                AND v.project_id = r.project_id AND v.source_id = r.source_id
                AND v.item_ref = r.item_ref
         WHERE r.tenant_id = $1 AND r.project_id = $2
           AND (NOT $3 OR r.source_id = ANY($4))
         ORDER BY r.item_ref, r.observed_timestamp DESC
        "#,
    )
    .bind(tenant)
    .bind(project)
    .bind(scoped)
    .bind(&readable)
    .fetch_all(pool)
    .await?;
    let mut found: Vec<(chrono::DateTime<chrono::Utc>, Value)> = found
        .into_iter()
        .map(|r| {
            let meta: Value = r.get("metadata");
            let item_ref: String = r.get("item_ref");
            let at: chrono::DateTime<chrono::Utc> = r.get("observed_timestamp");
            // `reference␟provider␟id␟title`
            let parts: Vec<&str> = item_ref.split('\u{1f}').collect();
            let title = meta["title"]
                .as_str()
                .map(String::from)
                .unwrap_or_else(|| parts.get(3).copied().unwrap_or("").to_string());
            let id = parts.get(2).copied().unwrap_or("");
            (
                at,
                json!({
                    "provider": meta["provider"], "container": meta["container"],
                    "id": id,
                    "title": if title.contains(id) { title.clone() } else { format!("{id}: {title}") },
                    "url": meta["evidence_url"], "term": meta["found_by_term"],
                    "in_link": meta["in_link"].as_bool().unwrap_or(false),
                    "found_at": at,
                    "verdict": r.get::<Option<String>, _>("verdict"),
                    "reason": r.get::<Option<String>, _>("reason"),
                }),
            )
        })
        .collect();
    found.sort_by_key(|f| std::cmp::Reverse(f.0));
    let total = found.len();
    let found: Vec<Value> = found.into_iter().take(100).map(|(_, v)| v).collect();

    Ok(json!({
        "profile": profile_json,
        "wide": crate::references::wide_search_enabled(),
        "tools": tools,
        "links": links,
        "found": found,
        "found_total": total,
    }))
}

pub async fn get_discovery(
    State(state): State<AppState>,
    caller: Caller,
    Path(id): Path<String>,
) -> Result<Json<Value>, Refusal> {
    let (pool, tenant, project) = allowed(
        &state,
        &caller,
        &id,
        korestra_domain::authz::Action::ReadContent,
    )
    .await?;
    let scope = state
        .source_scope(&caller, ProjectId::from_uuid(project))
        .await?;
    let mut view = discovery_view(
        &pool,
        tenant,
        project,
        scope.as_ref().map(|s| s.sources.as_slice()),
    )
    .await
    .map_err(internal)?;
    view["shared_mode"] = json!(state.shared.is_some());
    Ok(Json(view))
}

/// Search now, in the background: every tool, whether due or not.
pub async fn run_discovery(
    State(state): State<AppState>,
    caller: Caller,
    Path(id): Path<String>,
) -> Result<(StatusCode, Json<Value>), Refusal> {
    let (pool, _, project) = allowed(
        &state,
        &caller,
        &id,
        korestra_domain::authz::Action::ManageSources,
    )
    .await?;
    if !crate::references::wide_search_enabled() {
        return Err(refuse(
            StatusCode::CONFLICT,
            "search_inside_links_only",
            "searching every connected tool is turned off (KORESTRA_WIDE_SEARCH)",
        ));
    }
    let context = caller.context;
    let evidence = state.evidence.clone();
    crate::settings::spawn(async move {
        let model = crate::llm::extraction_model().await.ok().flatten();
        let live = crate::live::LiveConnectors::fresh(context.tenant_id).await;
        let settings = crate::references::ReferenceSettings {
            every: chrono::Duration::zero(),
            ..crate::references::ReferenceSettings::from_env()
        };
        if let Err(e) = crate::references::search_references(
            &pool,
            &evidence,
            &live,
            model.as_ref().map(|(m, s)| (m, s.model.as_str())),
            context,
            project,
            settings,
        )
        .await
        {
            eprintln!("discovery [{project}] failed: {e}");
        }
    });
    Ok((StatusCode::ACCEPTED, Json(json!({"started": true}))))
}
