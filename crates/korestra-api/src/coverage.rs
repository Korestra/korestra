// SPDX-License-Identifier: Apache-2.0
//! Coverage: every link and watched place of a
//! project with when the project agent last read something in it, the last
//! read of it that failed and why, or "never read" — kept across runs
//! (`place_reads`, V50), not only named once inside a run. And what memory
//! updates cost, from the usage figures Korestra already records.

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::Json;
use serde_json::{json, Value};
use sqlx::{PgPool, Row};
use uuid::Uuid;

use crate::agent_sources::Place;
use crate::caller::{ApiError, Caller};
use crate::AppState;

/// A read that failed, as a run saw it: the place its tool named (empty for
/// a search, which names none), the tool, and why.
#[derive(Debug, Clone)]
pub struct FailedRead {
    pub provider: String,
    pub place: String,
    pub item: Option<String>,
    pub tool: String,
    pub error: String,
}

/// What one project agent run read, for coverage.
pub struct RunReads<'a> {
    /// The items it read: their key and record.
    pub read: &'a [(String, Value)],
    /// The reads that failed.
    pub failed: &'a [FailedRead],
    /// Providers a read naming no place (a search) worked for.
    pub searched_ok: &'a std::collections::BTreeSet<String>,
    /// The run could read only the links.
    pub confined: bool,
}

/// The one link a search naming no place can only have been inside: when
/// the run read only the links and exactly one link is of its provider.
fn sole_link<'a>(
    links: impl Iterator<Item = (Uuid, &'a Place)>,
    provider: &str,
    confined: bool,
) -> Option<Uuid> {
    if !confined {
        return None;
    }
    let mut same = links
        .filter(|(_, p)| p.provider == provider)
        .map(|(id, _)| id);
    match (same.next(), same.next()) {
        (Some(id), None) => Some(id),
        _ => None,
    }
}

/// The row a provider's searches that name no place are kept under.
fn unplaced_id(provider: &str) -> Uuid {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(format!("{}-unplaced-reads\x1f", korestra_domain::stored::label()).as_bytes());
    h.update(provider.as_bytes());
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&h.finalize()[..16]);
    uuid::Builder::from_random_bytes(bytes).into_uuid()
}

/// Whether a failed read named a place inside `p`: the same container (a
/// channel, a repository, a space), the page or issue it points at, or an
/// issue of its Jira project.
fn names(p: &Place, f: &FailedRead) -> bool {
    if p.provider != f.provider {
        return false;
    }
    let place = f.place.trim();
    p.container.eq_ignore_ascii_case(place)
        || (!p.item.is_empty() && p.item.eq_ignore_ascii_case(place))
        || (p.provider == "jira"
            && p.item.is_empty()
            && place
                .to_uppercase()
                .starts_with(&format!("{}-", p.container.to_uppercase())))
}

async fn links(
    pool: &PgPool,
    tenant: Uuid,
    project: Uuid,
) -> Result<Vec<(Uuid, Place)>, sqlx::Error> {
    let rows = sqlx::query(
        "SELECT id, url, provider, container, kind, page_id, label FROM project_links
          WHERE tenant_id = $1 AND project_id = $2 ORDER BY created_at, id",
    )
    .bind(tenant)
    .bind(project)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|r| {
            (
                r.get("id"),
                Place::from_link(korestra_domain::ProjectLink {
                    url: r.get("url"),
                    provider: r.get("provider"),
                    container: r.get("container"),
                    kind: r.get("kind"),
                    page_id: r.get("page_id"),
                    label: r.get("label"),
                }),
            )
        })
        .collect())
}

async fn upsert_ok(
    pool: &PgPool,
    tenant: Uuid,
    project: Uuid,
    kind: &str,
    target: Uuid,
    run: Uuid,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO place_reads (tenant_id, project_id, target_kind, target_id, last_ok_at,
                                  last_ok_run, reads_ok)
         VALUES ($1, $2, $3, $4, NOW(), $5, 1)
         ON CONFLICT (tenant_id, project_id, target_kind, target_id) DO UPDATE
            SET last_ok_at = NOW(), last_ok_run = $5,
                reads_ok = place_reads.reads_ok + 1",
    )
    .bind(tenant)
    .bind(project)
    .bind(kind)
    .bind(target)
    .bind(run)
    .execute(pool)
    .await?;
    Ok(())
}

async fn upsert_error(
    pool: &PgPool,
    tenant: Uuid,
    project: Uuid,
    (kind, target, provider): (&str, Uuid, Option<&str>),
    error: &str,
) -> Result<(), sqlx::Error> {
    let error: String = crate::distill::withhold_secret_lines(error)
        .0
        .chars()
        .take(500)
        .collect();
    sqlx::query(
        "INSERT INTO place_reads (tenant_id, project_id, target_kind, target_id, last_error,
                                  last_error_at, reads_failed, provider)
         VALUES ($1, $2, $3, $4, $5, NOW(), 1, $6)
         ON CONFLICT (tenant_id, project_id, target_kind, target_id) DO UPDATE
            SET last_error = $5, last_error_at = NOW(),
                reads_failed = place_reads.reads_failed + 1",
    )
    .bind(tenant)
    .bind(project)
    .bind(kind)
    .bind(target)
    .bind(error)
    .bind(provider)
    .execute(pool)
    .await?;
    Ok(())
}

/// A search naming no place worked: its provider's row, if one was ever
/// kept, is read now. No row is made for it.
async fn unplaced_ok(
    pool: &PgPool,
    tenant: Uuid,
    project: Uuid,
    provider: &str,
    run: Uuid,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE place_reads SET last_ok_at = NOW(), last_ok_run = $4, reads_ok = reads_ok + 1
          WHERE tenant_id = $1 AND project_id = $2 AND target_kind = 'unplaced'
            AND target_id = $3",
    )
    .bind(tenant)
    .bind(project)
    .bind(unplaced_id(provider))
    .bind(run)
    .execute(pool)
    .await?;
    Ok(())
}

/// What one run read: the items it read (their key and record) and the
/// reads that failed. Each link or watched place one of the items is in
/// was read now; each one a failed read named failed now. A failed read
/// naming no place is its only possible link's, else kept per provider as
/// not tied to a place.
pub async fn record_run(
    pool: &PgPool,
    tenant: Uuid,
    project: Uuid,
    run: Uuid,
    reads: RunReads<'_>,
) -> Result<(), sqlx::Error> {
    let RunReads {
        read,
        failed,
        searched_ok,
        confined,
    } = reads;
    let mut targets: Vec<(&'static str, Uuid, Place)> = links(pool, tenant, project)
        .await?
        .into_iter()
        .map(|(id, p)| ("link", id, p))
        .collect();
    targets.extend(
        crate::agent_sources::watching(pool, tenant, project)
            .await?
            .into_iter()
            .map(|w| ("watched", w.id, w.place)),
    );
    // A Jira search, saved filter or board link names no issue key to match
    // an item with. In a run that may read only the links, a Jira item no
    // other Jira link covers came through such a link — the project's only
    // one of them (shared-mode e2e).
    let query_link =
        |p: &Place| p.provider == "jira" && matches!(p.kind.as_str(), "jira_filter" | "jira_board");
    let query_links: Vec<Uuid> = targets
        .iter()
        .filter(|(kind, _, p)| *kind == "link" && query_link(p))
        .map(|(_, id, _)| *id)
        .collect();
    let through_query = confined
        && query_links.len() == 1
        && read.iter().any(|(key, record)| {
            key.starts_with("jira:")
                && !targets.iter().any(|(_, _, p)| {
                    p.provider == "jira"
                        && !query_link(p)
                        && crate::agent_sources::covers(p, key, record)
                })
        });
    for (kind, id, place) in &targets {
        if read
            .iter()
            .any(|(key, record)| crate::agent_sources::covers(place, key, record))
            || (through_query && query_links.contains(id))
        {
            upsert_ok(pool, tenant, project, kind, *id, run).await?;
        }
        if let Some(f) = failed.iter().rev().find(|f| names(place, f)) {
            upsert_error(pool, tenant, project, (kind, *id, None), &f.error).await?;
        }
    }
    // Searches: a place they could only have been in, or none.
    let mut failed_search = std::collections::BTreeSet::new();
    for f in failed.iter().filter(|f| f.place.trim().is_empty()) {
        failed_search.insert(f.provider.as_str());
        let error = format!("{}: {}", f.tool, f.error);
        let links = targets
            .iter()
            .filter(|(kind, _, _)| *kind == "link")
            .map(|(_, id, p)| (*id, p));
        match sole_link(links, &f.provider, confined) {
            Some(id) => {
                upsert_error(pool, tenant, project, ("link", id, None), &error).await?;
            }
            None => {
                let target = (
                    "unplaced",
                    unplaced_id(&f.provider),
                    Some(f.provider.as_str()),
                );
                upsert_error(pool, tenant, project, target, &error).await?;
            }
        }
    }
    for provider in searched_ok {
        if failed_search.contains(provider.as_str()) {
            continue;
        }
        // A search that worked could only have been inside the one link of
        // its kind, as a failed one is that link's error (shared-mode e2e,
        // A Jira search link stayed "never read").
        let links = targets
            .iter()
            .filter(|(kind, _, _)| *kind == "link")
            .map(|(_, id, p)| (*id, p));
        match sole_link(links, provider, confined) {
            Some(id) => upsert_ok(pool, tenant, project, "link", id, run).await?,
            None => unplaced_ok(pool, tenant, project, provider, run).await?,
        }
    }
    Ok(())
}

fn state_of(
    ok: Option<chrono::DateTime<chrono::Utc>>,
    err: Option<chrono::DateTime<chrono::Utc>>,
) -> &'static str {
    match (ok, err) {
        (None, None) => "never_read",
        (None, Some(_)) => "failing",
        (Some(_), None) => "ok",
        (Some(o), Some(e)) if e > o => "failing",
        _ => "ok",
    }
}

/// `GET /api/v1/projects/{id}/coverage`
pub async fn get_coverage(
    State(state): State<AppState>,
    caller: Caller,
    Path(project_id): Path<Uuid>,
) -> Result<Json<Value>, ApiError> {
    let project = korestra_domain::ProjectId::from_uuid(project_id);
    state
        .authorize(
            &caller,
            Some(project),
            korestra_domain::authz::Action::ReadContent,
        )
        .await?;
    let pool = state.pg.clone().ok_or_else(|| {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error": "ledger_unavailable"})),
        )
    })?;
    let failed = |e: sqlx::Error| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": "coverage_failed", "detail": e.to_string()})),
        )
    };
    let tenant = *caller.context.tenant_id.as_uuid();
    let reads = sqlx::query(
        "SELECT target_kind, target_id, last_ok_at, last_error, last_error_at, reads_ok,
                reads_failed, provider
           FROM place_reads WHERE tenant_id = $1 AND project_id = $2",
    )
    .bind(tenant)
    .bind(project_id)
    .fetch_all(&pool)
    .await
    .map_err(failed)?;
    let read_of = |kind: &str, id: Uuid| {
        reads.iter().find(|r| {
            r.get::<String, _>("target_kind") == kind && r.get::<Uuid, _>("target_id") == id
        })
    };
    let row = |kind: &str, id: Uuid, p: &Place, extra: Value| {
        let r = read_of(kind, id);
        let ok: Option<chrono::DateTime<chrono::Utc>> = r.and_then(|r| r.get("last_ok_at"));
        let err_at: Option<chrono::DateTime<chrono::Utc>> = r.and_then(|r| r.get("last_error_at"));
        let mut v = json!({
            "id": id,
            "provider": p.provider,
            "label": p.label,
            "url": p.url,
            "state": state_of(ok, err_at),
            "last_ok_at": ok,
            "last_error": r.and_then(|r| r.get::<Option<String>, _>("last_error")),
            "last_error_at": err_at,
            "reads_ok": r.map(|r| r.get::<i32, _>("reads_ok")).unwrap_or(0),
            "reads_failed": r.map(|r| r.get::<i32, _>("reads_failed")).unwrap_or(0),
        });
        if let (Some(o), Value::Object(e)) = (v.as_object_mut(), extra) {
            o.extend(e);
        }
        v
    };
    let links: Vec<Value> = links(&pool, tenant, project_id)
        .await
        .map_err(failed)?
        .iter()
        .map(|(id, p)| row("link", *id, p, json!({})))
        .collect();
    let watched: Vec<Value> = crate::agent_sources::watching(&pool, tenant, project_id)
        .await
        .map_err(failed)?
        .iter()
        .map(|w| {
            // A watched place also knows when the agent last checked it.
            let mut v = row(
                "watched",
                w.id,
                &w.place,
                json!({"check_every_days": w.every_days}),
            );
            if v["last_ok_at"].is_null() {
                if let Some(at) = w.last_checked_at {
                    v["last_ok_at"] = json!(at);
                    v["state"] = json!(state_of(
                        Some(at),
                        v["last_error_at"].as_str().and_then(|s| s.parse().ok())
                    ));
                }
            }
            v
        })
        .collect();
    // Searches that named no place and could not be put in one link,
    // one per provider.
    let mut unplaced: Vec<Value> = reads
        .iter()
        .filter(|r| r.get::<String, _>("target_kind") == "unplaced")
        .map(|r| {
            let ok: Option<chrono::DateTime<chrono::Utc>> = r.get("last_ok_at");
            let err_at: Option<chrono::DateTime<chrono::Utc>> = r.get("last_error_at");
            json!({
                "id": r.get::<Uuid, _>("target_id"),
                "provider": r.get::<Option<String>, _>("provider"),
                "state": state_of(ok, err_at),
                "last_ok_at": ok,
                "last_error": r.get::<Option<String>, _>("last_error"),
                "last_error_at": err_at,
                "reads_ok": r.get::<i32, _>("reads_ok"),
                "reads_failed": r.get::<i32, _>("reads_failed"),
            })
        })
        .collect();
    unplaced.sort_by(|a, b| a["provider"].as_str().cmp(&b["provider"].as_str()));
    // What memory updates cost, from the usage Korestra records: Submits'
    // rewrites have their own rows; the update after an agent run is part of
    // that run's figures.
    let usage = sqlx::query(
        "SELECT COUNT(*)::int8 AS count,
                COALESCE(SUM(input_tokens + cache_read_tokens + cache_write_tokens), 0)::int8
                  AS input_tokens,
                COALESCE(SUM(output_tokens), 0)::int8 AS output_tokens,
                SUM(cost_usd)::float8 AS cost_usd,
                MAX(created_at) AS last_at
           FROM review_submissions
          WHERE tenant_id = $1 AND project_id = $2 AND model_calls > 0
            AND created_at >= NOW() - interval '30 days'",
    )
    .bind(tenant)
    .bind(project_id)
    .fetch_one(&pool)
    .await
    .map_err(failed)?;
    Ok(Json(json!({
        "links": links,
        "watched": watched,
        "unplaced": unplaced,
        "memory_updates": {
            "days": 30,
            "count": usage.get::<i64, _>("count"),
            "input_tokens": usage.get::<i64, _>("input_tokens"),
            "output_tokens": usage.get::<i64, _>("output_tokens"),
            "cost_usd": usage.get::<Option<f64>, _>("cost_usd"),
            "last_at": usage.get::<Option<chrono::DateTime<chrono::Utc>>, _>("last_at"),
            "note": "Memory rewrites after a Submit, from the Usage figures. The update after an \
                     agent run is counted in that run (Usage → Agent runs).",
        },
    })))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn place(provider: &str, container: &str) -> Place {
        Place::from_link(korestra_domain::ProjectLink {
            url: format!("https://x/{container}"),
            provider: provider.into(),
            container: container.into(),
            kind: String::new(),
            page_id: None,
            label: container.into(),
        })
    }

    /// a search is a link's only when the run read
    /// only the links and that link is the only one of its provider.
    #[test]
    fn a_search_is_a_links_only_when_it_could_have_been_nowhere_else() {
        let (a, b, c) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        let links = [
            (a, place("slack", "C9")),
            (b, place("jira", "PAY")),
            (c, place("jira", "OPS")),
        ];
        let it = || links.iter().map(|(id, p)| (*id, p));
        assert_eq!(sole_link(it(), "slack", true), Some(a));
        assert_eq!(sole_link(it(), "jira", true), None, "two Jira links");
        assert_eq!(sole_link(it(), "slack", false), None, "looked everywhere");
        assert_eq!(sole_link(it(), "github", true), None, "no GitHub link");
        assert_eq!(unplaced_id("jira"), unplaced_id("jira"));
        assert_ne!(unplaced_id("jira"), unplaced_id("slack"));
    }
}
