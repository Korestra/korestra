// SPDX-License-Identifier: Apache-2.0
//! Collection health and digest.
//!
//! Every number here is derived from stored records — `sources`,
//! `collection_jobs`, `source_checkpoints`, `collection_schedules` — never from
//! a fixture or a cached UI count. Providers are labelled `real` or `fixture`
//! from stored provenance, and incomplete/credential-less sources are visibly
//! degraded rather than silently "ok".

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::PgPool;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SourceStatus {
    Ok,
    Degraded,
    Unknown,
}

impl SourceStatus {
    fn worst(self, other: SourceStatus) -> SourceStatus {
        let rank = |s| match s {
            SourceStatus::Ok => 0,
            SourceStatus::Unknown => 1,
            SourceStatus::Degraded => 2,
        };
        if rank(self) >= rank(other) {
            self
        } else {
            other
        }
    }
}

/// Stored-provenance classification: a `fixture`-provider source is
/// deterministic contract evidence, not a real integration.
pub fn source_kind(provider: &str) -> &'static str {
    if provider.eq_ignore_ascii_case("fixture") || provider == "upload" {
        "fixture"
    } else {
        "real"
    }
}

/// Parse an optional credential ref into a connection label.
///
/// `env:<NAME>` records that the credential is read from an environment
/// variable at collection time (the connector factory's supported path) —
/// the NAME, never the value. Treating that as "unconnected" labelled every
/// working source `degraded` in the UI while its jobs succeeded.
pub fn credential_state(credential_ref: Option<&str>) -> &'static str {
    match credential_ref.map(str::trim) {
        None | Some("") => "unconnected",
        Some(s) if s.starts_with("env:") => "environment",
        Some(_) => "connected",
    }
}

/// Extract the site URL from a config JSON value (`site` or `base_url`).
pub fn site_url(config: Option<&serde_json::Value>) -> Option<String> {
    let c = config?;
    c.get("site")
        .or_else(|| c.get("base_url"))
        .and_then(|v| v.as_str())
        .map(String::from)
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SourceHealthRow {
    pub provider: String,
    pub account: String,
    pub kind: String,
    pub credentials: String,
    pub status: SourceStatus,
    pub last_job_state: Option<String>,
    pub last_success_at: Option<DateTime<Utc>>,
    pub last_error: Option<String>,
    pub last_status_change_at: Option<DateTime<Utc>>,
    pub checkpoint: Option<String>,
    pub next_run_at: Option<DateTime<Utc>>,
    pub site: Option<String>,
    /// True when a stored error indicates an upstream-retention gap.
    pub retention_gap: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CollectionHealth {
    pub generated_at: DateTime<Utc>,
    /// Worst status across all sources.
    pub status: SourceStatus,
    pub total_sources: usize,
    pub ok_sources: usize,
    pub degraded_sources: usize,
    pub unknown_sources: usize,
    pub real_sources: usize,
    pub fixture_sources: usize,
    pub jobs_succeeded: u64,
    pub jobs_failed: u64,
    pub jobs_active: u64,
    pub digest: String,
    pub sources: Vec<SourceHealthRow>,
}

fn looks_like_retention_gap(err: &str) -> bool {
    let e = err.to_ascii_lowercase();
    e.contains("retention") || e.contains("no longer available") || e.contains("history window")
}

/// Aggregate collection health from stored records.
pub async fn collection_health(pool: &PgPool) -> Result<CollectionHealth, sqlx::Error> {
    let sources = sqlx::query_as::<
        _,
        (
            uuid::Uuid,
            uuid::Uuid,
            uuid::Uuid,
            String,
            String,
            serde_json::Value,
            Option<String>,
        ),
    >(
        r#"
        SELECT s.tenant_id, s.project_id, s.id, s.provider, s.account, s.config, s.credential_ref
          FROM sources s
         ORDER BY s.provider, s.account
        "#,
    )
    .fetch_all(pool)
    .await?;

    let mut out = Vec::new();
    for (tenant_id, project_id, source_id, provider, account, config, cred) in sources {
        // Latest job by scheduled_for.
        let job = sqlx::query_as::<
            _,
            (
                String,
                Option<String>,
                DateTime<Utc>,
                Option<DateTime<Utc>>,
                Option<DateTime<Utc>>,
            ),
        >(
            r#"
            SELECT state, last_error, updated_at, finished_at, started_at
              FROM collection_jobs
             WHERE tenant_id = $1 AND project_id = $2 AND source_id = $3
             ORDER BY scheduled_for DESC
             LIMIT 1
            "#,
        )
        .bind(tenant_id)
        .bind(project_id)
        .bind(source_id)
        .fetch_optional(pool)
        .await?;

        let last_success_at: Option<DateTime<Utc>> = sqlx::query_as::<_, (Option<DateTime<Utc>>,)>(
            r#"
            SELECT MAX(finished_at) FROM collection_jobs
             WHERE tenant_id = $1 AND project_id = $2 AND source_id = $3 AND state = 'succeeded'
            "#,
        )
        .bind(tenant_id)
        .bind(project_id)
        .bind(source_id)
        .fetch_one(pool)
        .await?
        .0;
        // The project agent reads now and keeps items as it goes; nothing
        // collects in bulk. When it last kept one.
        let last_kept: Option<DateTime<Utc>> = sqlx::query_as::<_, (Option<DateTime<Utc>>,)>(
            "SELECT MAX(created_at) FROM source_revisions
              WHERE tenant_id = $1 AND project_id = $2 AND source_id = $3",
        )
        .bind(tenant_id)
        .bind(project_id)
        .bind(source_id)
        .fetch_one(pool)
        .await?
        .0;
        let last_success_at = last_success_at.or(last_kept);

        let checkpoint: Option<String> = sqlx::query_as::<_, (String,)>(
            "SELECT cursor FROM source_checkpoints WHERE tenant_id=$1 AND project_id=$2 AND source_id=$3",
        )
        .bind(tenant_id)
        .bind(project_id)
        .bind(source_id)
        .fetch_optional(pool)
        .await?
        .map(|(c,)| c);

        let next_run_at: Option<DateTime<Utc>> = sqlx::query_as::<_, (DateTime<Utc>,)>(
            "SELECT next_run_at FROM collection_schedules WHERE tenant_id=$1 AND project_id=$2 AND source_id=$3",
        )
        .bind(tenant_id)
        .bind(project_id)
        .bind(source_id)
        .fetch_optional(pool)
        .await?
        .map(|(d,)| d);

        let (last_job_state, last_error, last_status_change_at) = match job {
            Some((state, err, updated, finished, _started)) => {
                (Some(state), err, finished.or(Some(updated)))
            }
            None => (None, None, None),
        };

        // Korestra's own places (notes, uploads, web pages, MCP answers) are
        // written by Korestra itself: no login reaches them, none is missing.
        let built_in = matches!(
            provider.as_str(),
            crate::NOTES_PROVIDER | "upload" | "web" | "mcp"
        );
        let credentials = if built_in {
            "built_in".to_string()
        } else {
            credential_state(cred.as_deref()).to_string()
        };
        let retention_gap = last_error
            .as_deref()
            .map(looks_like_retention_gap)
            .unwrap_or(false);

        // Status rules (deterministic, stored-state driven).
        let status = match last_job_state.as_deref() {
            _ if built_in => SourceStatus::Ok,
            Some("dead") => SourceStatus::Degraded,
            Some("failed") => SourceStatus::Degraded,
            Some("queued") | Some("running") => SourceStatus::Ok,
            Some("succeeded") => {
                if credentials == "unconnected" {
                    SourceStatus::Degraded
                } else {
                    SourceStatus::Ok
                }
            }
            _ => {
                if credentials == "unconnected" {
                    SourceStatus::Degraded
                } else if last_kept.is_some() {
                    // No collection job, but the agent read it and kept items.
                    SourceStatus::Ok
                } else {
                    SourceStatus::Unknown
                }
            }
        };

        out.push(SourceHealthRow {
            provider: provider.clone(),
            account,
            kind: source_kind(&provider).to_string(),
            credentials,
            status,
            last_job_state,
            last_success_at,
            last_error,
            last_status_change_at,
            checkpoint,
            next_run_at,
            site: site_url(Some(&config)),
            retention_gap,
        });
    }

    let count = |s: SourceStatus| out.iter().filter(|r| r.status == s).count();
    let ok_sources = count(SourceStatus::Ok);
    let degraded_sources = count(SourceStatus::Degraded);
    let unknown_sources = count(SourceStatus::Unknown);
    let mut status = SourceStatus::Ok;
    for row in &out {
        status = status.worst(row.status);
    }

    let (jobs_succeeded,): (i64,) =
        sqlx::query_as("SELECT COUNT(*) FROM collection_jobs WHERE state = 'succeeded'")
            .fetch_one(pool)
            .await?;
    let (jobs_failed,): (i64,) =
        sqlx::query_as("SELECT COUNT(*) FROM collection_jobs WHERE state IN ('failed','dead')")
            .fetch_one(pool)
            .await?;
    let (jobs_active,): (i64,) =
        sqlx::query_as("SELECT COUNT(*) FROM collection_jobs WHERE state IN ('queued','running')")
            .fetch_one(pool)
            .await?;

    let real_sources = out.iter().filter(|r| r.kind == "real").count();
    let fixture_sources = out.iter().filter(|r| r.kind == "fixture").count();
    let digest = format!(
        "{} source(s): {} ok, {} degraded, {} unknown ({} real, {} fixture); {} job(s): {} succeeded, {} failed, {} active.",
        out.len(),
        ok_sources,
        degraded_sources,
        unknown_sources,
        real_sources,
        fixture_sources,
        jobs_succeeded + jobs_failed + jobs_active,
        jobs_succeeded,
        jobs_failed,
        jobs_active
    );

    Ok(CollectionHealth {
        generated_at: Utc::now(),
        status,
        total_sources: out.len(),
        ok_sources,
        degraded_sources,
        unknown_sources,
        real_sources,
        fixture_sources,
        jobs_succeeded: jobs_succeeded as u64,
        jobs_failed: jobs_failed as u64,
        jobs_active: jobs_active as u64,
        digest,
        sources: out,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_worst_is_order_independent() {
        assert_eq!(
            SourceStatus::Ok.worst(SourceStatus::Degraded),
            SourceStatus::Degraded
        );
        assert_eq!(
            SourceStatus::Degraded.worst(SourceStatus::Ok),
            SourceStatus::Degraded
        );
        assert_eq!(
            SourceStatus::Unknown.worst(SourceStatus::Degraded),
            SourceStatus::Degraded
        );
        assert_eq!(
            SourceStatus::Ok.worst(SourceStatus::Unknown),
            SourceStatus::Unknown
        );
    }

    #[test]
    fn kind_distinguishes_real_from_fixture() {
        assert_eq!(source_kind("github"), "real");
        assert_eq!(source_kind("jira"), "real");
        assert_eq!(source_kind("fixture"), "fixture");
        assert_eq!(source_kind("upload"), "fixture");
    }

    #[test]
    fn missing_credentials_are_unconnected() {
        assert_eq!(credential_state(Some("env:GITHUB_TOKEN")), "environment");
        assert_eq!(credential_state(None), "unconnected");
        assert_eq!(credential_state(Some("")), "unconnected");
        assert_eq!(
            credential_state(Some(&format!(
                "{}-keychain://x",
                korestra_domain::stored::label()
            ))),
            "connected"
        );
    }

    #[test]
    fn retention_gap_is_detected_from_error_text() {
        assert!(looks_like_retention_gap(
            "upstream retention window exceeded"
        ));
        assert!(looks_like_retention_gap("history window closed"));
        assert!(!looks_like_retention_gap("429 rate limited"));
    }

    #[test]
    fn site_url_reads_site_or_base_url() {
        let v = serde_json::json!({"site": "https://x.atlassian.net"});
        assert_eq!(
            site_url(Some(&v)).as_deref(),
            Some("https://x.atlassian.net")
        );
        let v = serde_json::json!({"base_url": "https://api.github.com"});
        assert_eq!(
            site_url(Some(&v)).as_deref(),
            Some("https://api.github.com")
        );
        assert_eq!(site_url(None), None);
    }
}
