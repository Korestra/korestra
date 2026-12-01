// SPDX-License-Identifier: Apache-2.0
//! Intent versus the repo.
//! A scheduled check compares a memory statement that cites a GitHub file or
//! pull request with the current file. A mismatch is a finding, with both
//! quotes. Memory is not edited.

use std::future::Future;

use serde_json::json;
use sqlx::{PgPool, Row};
use uuid::Uuid;

use crate::agent_feedback::{give, Giver};

#[derive(Debug, Clone)]
pub struct Cite {
    pub repo: String,
    pub path: String,
    pub pull: Option<u64>,
    pub quote: String,
    pub statement: String,
    pub claim_id: Uuid,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Report {
    pub checked: usize,
    pub findings: usize,
    pub skipped: Option<String>,
}

/// `owner/repo/path/file.ext` or `owner/repo#123` / `owner/repo/pull/123`.
pub fn parse_cite(locator: &str, quote: &str, statement: &str, claim_id: Uuid) -> Option<Cite> {
    let locator = locator.trim().trim_start_matches("https://github.com/");
    let locator = locator.trim_start_matches("http://github.com/");
    if let Some((repo, rest)) = locator.split_once('#') {
        let pull = rest.trim().parse().ok()?;
        let (owner, name) = repo.split_once('/')?;
        if owner.is_empty() || name.is_empty() {
            return None;
        }
        return Some(Cite {
            repo: format!("{owner}/{name}"),
            path: String::new(),
            pull: Some(pull),
            quote: quote.trim().to_string(),
            statement: statement.to_string(),
            claim_id,
        });
    }
    let parts: Vec<&str> = locator.split('/').filter(|p| !p.is_empty()).collect();
    if parts.len() < 3 {
        return None;
    }
    let repo = format!("{}/{}", parts[0], parts[1]);
    if parts[2] == "pull" {
        let pull = parts.get(3).and_then(|n| n.parse().ok())?;
        return Some(Cite {
            repo,
            path: String::new(),
            pull: Some(pull),
            quote: quote.trim().to_string(),
            statement: statement.to_string(),
            claim_id,
        });
    }
    let path_start = if parts.get(2) == Some(&"blob") { 4 } else { 2 };
    if path_start >= parts.len() {
        return None;
    }
    let path = parts[path_start..].join("/");
    if !path.contains('.') {
        return None;
    }
    Some(Cite {
        repo,
        path,
        pull: None,
        quote: quote.trim().to_string(),
        statement: statement.to_string(),
        claim_id,
    })
}

fn folded(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

async fn cites(pool: &PgPool, tenant: Uuid, project: Uuid) -> Result<Vec<Cite>, String> {
    let rows = sqlx::query(
        "SELECT h.claim_id, h.statement, e.quote, e.locator, r.item_ref
           FROM claim_history h
           JOIN evidence_links e
             ON e.tenant_id = h.tenant_id AND e.project_id = h.project_id AND e.claim_id = h.claim_id
           JOIN source_revisions r
             ON r.tenant_id = e.tenant_id AND r.project_id = e.project_id
            AND r.source_id = e.source_id AND r.id = e.revision_id
           JOIN sources s
             ON s.tenant_id = r.tenant_id AND s.project_id = r.project_id AND s.id = r.source_id
          WHERE h.tenant_id = $1 AND h.project_id = $2
            AND h.review_status = 'approved' AND h.lifecycle = 'current'
            AND h.claim_version = (
                SELECT max(x.claim_version) FROM claim_history x
                 WHERE x.tenant_id = h.tenant_id AND x.project_id = h.project_id
                   AND x.claim_id = h.claim_id)
            AND s.provider = 'github'",
    )
    .bind(tenant)
    .bind(project)
    .fetch_all(pool)
    .await
    .map_err(|e| e.to_string())?;
    let mut out = Vec::new();
    for row in rows {
        let locator: String = row.get("locator");
        let item: String = row.get("item_ref");
        let quote: String = row.get("quote");
        let statement: String = row.get("statement");
        let claim: Uuid = row.get("claim_id");
        if let Some(cite) = parse_cite(&locator, &quote, &statement, claim)
            .or_else(|| parse_cite(&item, &quote, &statement, claim))
        {
            if !cite.quote.is_empty() {
                out.push(cite);
            }
        }
    }
    Ok(out)
}

/// Compare the cites with whatever `fetch` returns as the file now.
pub async fn check_with<F, Fut>(
    pool: &PgPool,
    tenant: Uuid,
    project: Uuid,
    mut fetch: F,
) -> Result<Report, String>
where
    F: FnMut(Cite) -> Fut,
    Fut: Future<Output = Result<String, String>>,
{
    let cites = cites(pool, tenant, project).await?;
    let mut findings = 0;
    for cite in &cites {
        let current = match fetch(cite.clone()).await {
            Ok(text) => text,
            Err(_) => continue,
        };
        if folded(&current).contains(&folded(&cite.quote)) {
            continue;
        }
        let excerpt: String = current.chars().take(400).collect();
        let where_ = if let Some(n) = cite.pull {
            format!("{}#{}", cite.repo, n)
        } else {
            format!("{}/{}", cite.repo, cite.path)
        };
        let text = format!(
            "Memory says \"{}\" (quote: \"{}\") but the current file {where_} does not contain that quote. Current file begins: \"{excerpt}\"",
            cite.statement.chars().take(300).collect::<String>(),
            cite.quote.chars().take(300).collect::<String>()
        );
        give(
            pool,
            tenant,
            project,
            Giver::Run(Uuid::nil()),
            "finding",
            &text,
            "intent",
            vec![json!({"locator": where_, "claim_id": cite.claim_id})],
        )
        .await?;
        findings += 1;
    }
    Ok(Report {
        checked: cites.len(),
        findings,
        skipped: None,
    })
}

async fn github_fetch(cite: Cite) -> Result<String, String> {
    let token =
        crate::settings::var("GITHUB_TOKEN").ok_or_else(|| "no GitHub token".to_string())?;
    let url = if let Some(n) = cite.pull {
        format!("https://api.github.com/repos/{}/pulls/{n}/files", cite.repo)
    } else {
        format!(
            "https://api.github.com/repos/{}/contents/{}",
            cite.repo, cite.path
        )
    };
    let client = reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(10))
        .timeout(std::time::Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .dns_resolver(std::sync::Arc::new(korestra_exec::web::GuardedResolver {
            allow_private: false,
        }))
        .build()
        .map_err(|e| e.to_string())?;
    let res = client
        .get(url)
        .header("Authorization", format!("Bearer {token}"))
        .header("Accept", "application/vnd.github.raw")
        .header("User-Agent", "korestra")
        .send()
        .await
        .map_err(|e| e.to_string())?;
    if !res.status().is_success() {
        return Err(format!("GitHub {}", res.status()));
    }
    res.text().await.map_err(|e| e.to_string())
}

/// The scheduled check. No token, or checked in the last 20 hours: skipped.
/// Memory is not changed.
pub async fn maybe_check(pool: &PgPool, tenant: Uuid, project: Uuid) -> Result<Report, String> {
    let recent: bool = sqlx::query_scalar(
        "SELECT EXISTS (
            SELECT 1 FROM intent_checks
             WHERE tenant_id = $1 AND project_id = $2
               AND checked_at > NOW() - interval '20 hours'
         )",
    )
    .bind(tenant)
    .bind(project)
    .fetch_one(pool)
    .await
    .unwrap_or(false);
    if recent {
        return Ok(Report {
            checked: 0,
            findings: 0,
            skipped: Some("checked recently".into()),
        });
    }
    if crate::settings::var("GITHUB_TOKEN").is_none() {
        return Ok(Report {
            checked: 0,
            findings: 0,
            skipped: Some("no GitHub token".into()),
        });
    }
    let report = check_with(pool, tenant, project, github_fetch).await?;
    sqlx::query(
        "INSERT INTO intent_checks (tenant_id, project_id, checked_at)
         VALUES ($1, $2, NOW())
         ON CONFLICT (tenant_id, project_id)
         DO UPDATE SET checked_at = NOW()",
    )
    .bind(tenant)
    .bind(project)
    .execute(pool)
    .await
    .map_err(|e| e.to_string())?;
    Ok(report)
}

/// `POST /api/v1/projects/{id}/intent/check` — run the comparison now.
pub async fn post_check(
    axum::extract::State(state): axum::extract::State<crate::AppState>,
    caller: crate::caller::Caller,
    axum::extract::Path(id): axum::extract::Path<Uuid>,
) -> Result<axum::Json<serde_json::Value>, crate::caller::ApiError> {
    use axum::http::StatusCode;
    use axum::Json;
    use serde_json::json;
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
    if crate::settings::var("GITHUB_TOKEN").is_none() {
        return Ok(Json(json!({
            "checked": 0,
            "findings": 0,
            "skipped": "no GitHub token"
        })));
    }
    let report = check_with(&pool, tenant, id, github_fetch)
        .await
        .map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": "intent_failed", "detail": e})),
            )
        })?;
    Ok(Json(json!({
        "checked": report.checked,
        "findings": report.findings,
    })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_path_and_a_pull_request_are_cites() {
        let id = Uuid::nil();
        let file = parse_cite(
            "acme/billing/src/pay.rs",
            "token header",
            "clients send the token",
            id,
        )
        .unwrap();
        assert_eq!(file.repo, "acme/billing");
        assert_eq!(file.path, "src/pay.rs");
        assert!(file.pull.is_none());
        let pr = parse_cite("acme/billing#340", "the quote", "the statement", id).unwrap();
        assert_eq!(pr.pull, Some(340));
    }
}
