// SPDX-License-Identifier: Apache-2.0
//! "Where can I see what went wrong?" — the Activity view.
//!
//! One read of what ran for a project: each source's collection state in
//! plain words (reading, more to come, retrying, stopped) with the error
//! EXPLAINED and the fix; every agent run (collect, references, propose,
//! memory) from `agent_checkpoints`; the last notification's delivery; and,
//! in local mode, the problems in the log file and where that file is.
//!
//! Metadata only: no source content, no statement, no credential.

use axum::extract::{Path, State};
use axum::Json;
use serde::Serialize;
use serde_json::{json, Value};
use sqlx::Row;
use uuid::Uuid;

use crate::caller::{ApiError, Caller};
use crate::AppState;

/// An error as a person reads it: what happened, and what to do.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Explained {
    pub what: String,
    pub fix: String,
}

fn has(text: &str, words: &[&str]) -> bool {
    words.iter().any(|w| text.contains(w))
}

/// Explain a recorded job error in plain words, with the fix, for the mode
/// this process serves.
pub fn explain(error: &str) -> Explained {
    explain_for(error, !crate::settings::from_environment())
}

/// Explain an error for a mode: shared mode names the screen to use, never a
/// terminal command or `.env`.
pub fn explain_for(error: &str, shared: bool) -> Explained {
    let e = error.to_ascii_lowercase();
    let pick =
        |local: &'static str, shared_text: &'static str| if shared { shared_text } else { local };
    let (what, fix) = if has(&e, &["interrupted", "korestra stopped", "stopped during"]) {
        (
            concat!(korestra_domain::product!(), " stopped while this ran (it was restarted or shut down)."),
            "Nothing is lost: the next run starts from what was kept. Use Run agent now on Agents to start it at once.",
        )
    } else if has(&e, &["lease lost", "fencing", "taken over", "took over"]) {
        (
            concat!("Another ", korestra_domain::product!(), " process picked this job up while it was running."),
            pick(
                "Run one of `korestra serve` or `korestra worker` for this data, not both. Nothing is lost: the other process finishes the job.",
                concat!("Nothing to do: the other ", korestra_domain::product!(), " process finishes the job, and nothing is lost."),
            ),
        )
    } else if e.contains(": not found") && !has(&e, &["credential_rejected", "bad credentials"]) {
        (
            "The provider could not find what was asked for (a repository, branch, commit or page that is gone or not visible to this token).",
            pick(
                "The token itself works. Check the link or the name that was read, and that the token can see it.",
                "The login works. Check the link or the name that was read, and that the project's login can see it.",
            ),
        )
    } else if has(
        &e,
        &[
            "credential_rejected",
            "credentials missing",
            "not configured",
            "invalid_auth",
            "bad credentials",
            "401",
            "token_revoked",
            "not_authed",
        ],
    ) {
        (
            "The provider did not accept the token, or no token is set.",
            pick(
                "Connect it on Connectors (sign in, or a token with the access written beside it); the next run uses it.",
                crate::texts::text(
                    "activity.connect-login",
                    "A project admin connects the project's login on Settings → Connectors; the next run uses it.",
                ),
            ),
        )
    } else if has(
        &e,
        &["rate limited", "ratelimited", "429", "too many requests"],
    ) {
        (
            concat!(
                "The provider asked ",
                korestra_domain::product!(),
                " to slow down."
            ),
            concat!(
                "Nothing to do: ",
                korestra_domain::product!(),
                " waits and retries on its own."
            ),
        )
    } else if has(
        &e,
        &[
            "access_denied",
            "403",
            "not found",
            "not_in_channel",
            "missing_scope",
            "denied",
        ],
    ) {
        (
            "The token cannot see this repository, project, space or channel.",
            "Check the link in the project, or give the token access (for Slack, invite the app to the channel).",
        )
    } else if has(
        &e,
        &["cursor_unavailable", "history rewrite", "cursor rejected"],
    ) {
        (
            "The saved reading position is no longer valid (history was rewritten, or the position expired).",
            pick(
                "Read the source again from the start: `korestra jobs reread --project <slug> --source <provider>`.",
                concat!("Ask the ", korestra_domain::product!(), " administrator to read this source again from the start."),
            ),
        )
    } else if has(&e, &["listing_incomplete", "partial"]) {
        (
            "Part of the listing could not be read this time. What was read is kept.",
            "Nothing to do unless it repeats: the run is retried on its own.",
        )
    } else if has(
        &e,
        &[
            "timed out",
            "timeout",
            "connection",
            "transport",
            "dns",
            "reset by peer",
        ],
    ) {
        (
            concat!(
                korestra_domain::product!(),
                " could not reach the provider."
            ),
            concat!(
                "Check the network; ",
                korestra_domain::product!(),
                " retries on its own."
            ),
        )
    } else {
        (
            "The run failed.",
            pick(
                "See the log (korestra logs --errors) for the full message.",
                concat!(
                    "The exact error is below. If it repeats, the ",
                    korestra_domain::product!(),
                    " administrator sees the full message on Administration → Server problems."
                ),
            ),
        )
    };
    let prog = crate::program();
    Explained {
        what: what.into(),
        // The command is the program's own, as people run it.
        fix: fix
            .replace("`korestra logs", &format!("`{prog} logs"))
            .replace("`korestra serve", &format!("`{prog} serve"))
            .replace("`korestra worker", &format!("`{prog} worker"))
            .replace("`korestra jobs", &format!("`{prog} jobs")),
    }
}

/// A connector's readiness for a project's own work: (turned on, has a login).
pub type Readiness = std::collections::HashMap<String, (bool, bool)>;

/// What every connector of `project` can do now for the project's own work
/// (its agent): turned on, and a login to read with — the project's in shared
/// mode, the install's in local mode.
pub async fn readiness(
    pool: &sqlx::PgPool,
    tenant: Uuid,
    project: Uuid,
    shared: bool,
) -> Result<Readiness, String> {
    Ok(readiness_and_why(pool, tenant, project, shared).await?.0)
}

/// [`readiness`], with the sign-ins that expired and could not be renewed,
/// by connector, and why.
pub async fn readiness_and_why(
    pool: &sqlx::PgPool,
    tenant: Uuid,
    project: Uuid,
    shared: bool,
) -> Result<(Readiness, std::collections::BTreeMap<String, String>), String> {
    let on = crate::connectors::enabled_for(pool, tenant, project)
        .await
        .map_err(|e| e.to_string())?;
    let login = if shared {
        crate::connectors::project_login(pool, tenant, project).await?
    } else {
        let tid = korestra_domain::TenantId::from_uuid(tenant);
        crate::connections::freshen(crate::connections::load(pool, tenant).await?, tid).await
    };
    let ready = crate::connectors::CONNECTORS
        .iter()
        .map(|c| (c.id.to_string(), (on.contains(c.id), login.connected(c.id))))
        .collect();
    Ok((ready, login.expired.clone()))
}

/// Per provider, the agent's latest failed read of a place of it that no
/// read since has made good: when, and the error (`place_reads`).
async fn failed_reads(
    pool: &sqlx::PgPool,
    tenant: Uuid,
    project: Uuid,
) -> Result<std::collections::HashMap<String, (chrono::DateTime<chrono::Utc>, String)>, sqlx::Error>
{
    let rows = sqlx::query(
        r#"
        SELECT coalesce(l.provider, r.provider) AS provider, r.last_error, r.last_error_at
          FROM place_reads r
          LEFT JOIN project_links l
                 ON l.tenant_id = r.tenant_id AND l.project_id = r.project_id
                AND l.id = r.target_id AND r.target_kind = 'link'
         WHERE r.tenant_id = $1 AND r.project_id = $2
           AND r.last_error_at IS NOT NULL
           AND (r.last_ok_at IS NULL OR r.last_error_at > r.last_ok_at)
        "#,
    )
    .bind(tenant)
    .bind(project)
    .fetch_all(pool)
    .await?;
    let mut out: std::collections::HashMap<String, (chrono::DateTime<chrono::Utc>, String)> =
        std::collections::HashMap::new();
    for row in rows {
        let (Some(provider), Some(at)) = (
            row.get::<Option<String>, _>("provider"),
            row.get::<Option<chrono::DateTime<chrono::Utc>>, _>("last_error_at"),
        ) else {
            continue;
        };
        let error: String = row
            .get::<Option<String>, _>("last_error")
            .unwrap_or_default();
        if out.get(&provider).is_none_or(|(seen, _)| *seen < at) {
            out.insert(provider, (at, error));
        }
    }
    Ok(out)
}

/// A source Korestra cannot read now, and why: its connector is off for the
/// project, or there is no login for it.
/// `None` for Korestra's own sources and for a readable connector.
pub fn unreadable(
    provider: &str,
    ready: &dyn Fn(&str) -> Option<(bool, bool)>,
    shared: bool,
) -> Option<(&'static str, String)> {
    let c = crate::connectors::of_kind(provider)?;
    let (enabled, connected) = ready(c.id)?;
    if !enabled {
        return Some((
            "connector_off",
            format!(
                "{} is turned off for this project, so the agent does not read it. Turn it on on Settings → Connectors.",
                c.name
            ),
        ));
    }
    // A public GitHub repository is read without a login: no login is not
    // "cannot read" there.
    if !connected && c.id != "github" {
        return Some((
            "no_login",
            if shared {
                format!(
                    "No login for {}: the project's agent cannot read it. A project admin connects it on Settings → Connectors.",
                    c.name
                )
            } else {
                format!(
                    "No login for {}: the agent cannot read it. Connect it on Connectors.",
                    c.name
                )
            },
        ));
    }
    None
}

/// What a source is called on Activity. A connector's source holds every
/// link of that connector (and, looking everywhere, what was found beyond
/// them) but is named after the first link that created it
/// (`project_links.rs`), so it is shown by the connector's name; Korestra's own
/// sources (uploads, web pages, notes, …) keep theirs.
fn shown_name(provider: &str, name: &str) -> String {
    match provider {
        "github" => "GitHub",
        "jira" => "Jira",
        "confluence" => "Confluence",
        "slack" => "Slack",
        "google_drive" => "Google Drive",
        "google_chat" => "Google Chat",
        _ => name,
    }
    .to_string()
}

/// One source as the Activity view shows it.
#[derive(Debug, Clone, Serialize)]
pub struct SourceActivity {
    pub source_id: Uuid,
    pub provider: String,
    /// The connector's name for a connector's source (see `shown_name`).
    pub name: String,
    /// `not_read_yet` | `kept` | `reading` | `more_to_come` | `up_to_date` |
    /// `retrying` | `stopped` | `no_login` | `connector_off`
    pub state: String,
    /// The state in words.
    pub summary: String,
    pub last_started_at: Option<chrono::DateTime<chrono::Utc>>,
    pub last_finished_at: Option<chrono::DateTime<chrono::Utc>>,
    pub next_attempt_at: Option<chrono::DateTime<chrono::Utc>>,
    pub attempts: i32,
    /// Items the last successful run read.
    pub items_last_run: Option<u64>,
    /// Revisions recorded for this source so far.
    pub items_total: i64,
    pub error: Option<String>,
    pub explained: Option<Explained>,
}

async fn sources(
    pool: &sqlx::PgPool,
    tenant: Uuid,
    project: Uuid,
    ready: &Readiness,
    expired: &std::collections::BTreeMap<String, String>,
    shared: bool,
) -> Result<Vec<SourceActivity>, sqlx::Error> {
    let failed = failed_reads(pool, tenant, project).await?;
    let rows = sqlx::query(
        r#"
        SELECT s.id, s.provider, s.name,
               j.state, j.attempt, j.last_error, j.retry_after, j.started_at, j.finished_at,
               c.detail AS detail, c.last_status,
               (SELECT count(*) FROM source_revisions r
                 WHERE r.tenant_id = s.tenant_id AND r.project_id = s.project_id
                   AND r.source_id = s.id) AS items_total,
               (SELECT max(r.created_at) FROM source_revisions r
                 WHERE r.tenant_id = s.tenant_id AND r.project_id = s.project_id
                   AND r.source_id = s.id) AS last_kept
          FROM sources s
          LEFT JOIN LATERAL (
                SELECT state, attempt, last_error, retry_after, started_at, finished_at
                  FROM collection_jobs j
                 WHERE j.tenant_id = s.tenant_id AND j.project_id = s.project_id
                   AND j.source_id = s.id
                 ORDER BY j.updated_at DESC
                 LIMIT 1) j ON TRUE
          LEFT JOIN agent_checkpoints c
                 ON c.tenant_id = s.tenant_id AND c.project_id = s.project_id
                AND c.agent = 'collect' AND c.scope = s.id::text
         WHERE s.tenant_id = $1 AND s.project_id = $2
           AND NOT coalesce((s.config->>'own_login')::boolean, false)
         ORDER BY s.provider, s.name
        "#,
    )
    .bind(tenant)
    .bind(project)
    .fetch_all(pool)
    .await?;
    let mut out = Vec::new();
    for row in rows {
        let job_state: Option<String> = row.get("state");
        let error: Option<String> = row.get("last_error");
        let retry_after: Option<chrono::DateTime<chrono::Utc>> = row.get("retry_after");
        let detail: Option<Value> = row.get("detail");
        let checkpoint_status: Option<String> = row.get("last_status");
        let more = detail
            .as_ref()
            .and_then(|d| d.get("more"))
            .and_then(|m| m.as_bool())
            .unwrap_or(false);
        let items_last_run = detail
            .as_ref()
            .and_then(|d| d.get("items"))
            .and_then(|m| m.as_u64());
        let failed_last = checkpoint_status
            .as_deref()
            .is_some_and(|s| s.starts_with("failed"));
        let items_total: i64 = row.get("items_total");
        let last_kept: Option<chrono::DateTime<chrono::Utc>> = row.get("last_kept");
        // The project agent reads now; nothing collects in bulk:
        // without a collection job, what the
        // agent kept from the source is its state.
        let (state, summary) = match job_state.as_deref() {
            None if items_total > 0 => (
                "kept",
                format!(
                    "The agent has kept {items_total} item{} from it; it looks again at each run.",
                    if items_total == 1 { "" } else { "s" }
                ),
            ),
            None => (
                "not_read_yet",
                "Nothing kept from it yet — the agent reads it at its next run.".to_string(),
            ),
            Some("running") => ("reading", "Reading now.".to_string()),
            Some("dead") => (
                "stopped",
                "Stopped: this needs your attention (see the fix below).".to_string(),
            ),
            Some("queued") if failed_last || error.is_some() => (
                "retrying",
                "The last run failed; it is retried on its own.".to_string(),
            ),
            Some("queued") if more => (
                "more_to_come",
                "Large source: read in chunks, the next chunk is queued.".to_string(),
            ),
            Some("queued") => ("reading", "Queued to read.".to_string()),
            Some("failed") => ("retrying", "The last run failed.".to_string()),
            Some(_) if more => (
                "more_to_come",
                "Large source: read in chunks, more is coming.".to_string(),
            ),
            Some(_) => ("up_to_date", "Up to date.".to_string()),
        };
        // What was true at the last run is not what holds now: a source
        // with no login (or its connector off) cannot be read at all.
        let provider: String = row.get("provider");
        let finished: Option<chrono::DateTime<chrono::Utc>> = row.get("finished_at");
        // The agent's own reads are newer than a collection's record: a read
        // of it that failed since, and nothing read it since, is not "up to
        // date" (a whole run rate-limited, a login refused).
        let mut error = error;
        let (state, summary) = match failed.get(&provider) {
            Some((at, why))
                if matches!(
                    state,
                    "up_to_date" | "kept" | "not_read_yet" | "more_to_come"
                ) && finished.or(last_kept).is_none_or(|f| *at > f) =>
            {
                error = Some(why.clone());
                (
                    "retrying",
                    "The agent's last read of it failed; it tries again at its next run."
                        .to_string(),
                )
            }
            _ => (state, summary),
        };
        let (state, summary) =
            match unreadable(&provider, &|id: &str| ready.get(id).copied(), shared) {
                Some((s, why)) if state != "reading" => {
                    // A sign-in that expired is not "no login": it is signed
                    // in again.
                    let expired = crate::connectors::of_kind(&provider)
                        .and_then(|c| expired.get(c.id).map(|e| (c, e)));
                    match (s, expired) {
                        ("no_login", Some((c, e))) => (
                            "no_login",
                            format!(
                                "{}: {e} — {}",
                                c.name,
                                if shared {
                                    "a project admin signs in again on Settings → Connectors."
                                } else {
                                    "sign in again on Connectors."
                                }
                            ),
                        ),
                        _ => (s, why),
                    }
                }
                _ => (state, summary),
            };
        let shown_error = if matches!(state, "retrying" | "stopped") {
            error.clone()
        } else {
            None
        };
        out.push(SourceActivity {
            source_id: row.get("id"),
            name: shown_name(&provider, row.get("name")),
            provider,
            state: state.into(),
            summary,
            last_started_at: row.get("started_at"),
            last_finished_at: row
                .get::<Option<chrono::DateTime<chrono::Utc>>, _>("finished_at")
                .or(last_kept),
            next_attempt_at: retry_after,
            attempts: row.get::<Option<i32>, _>("attempt").unwrap_or(0),
            items_last_run,
            items_total,
            explained: shown_error.as_deref().map(explain),
            error: shown_error,
        });
    }
    Ok(out)
}

/// Every agent run recorded for the project, newest first.
async fn agent_runs(
    pool: &sqlx::PgPool,
    tenant: Uuid,
    project: Uuid,
) -> Result<Vec<Value>, sqlx::Error> {
    let rows = sqlx::query(
        r#"
        SELECT c.agent, c.scope, c.last_started_at, c.last_finished_at, c.last_status, c.detail,
               s.provider, s.name
          FROM agent_checkpoints c
          LEFT JOIN sources s ON s.tenant_id = c.tenant_id AND s.project_id = c.project_id
                             AND s.id::text = c.scope
         WHERE c.tenant_id = $1 AND c.project_id = $2
         ORDER BY c.last_started_at DESC
         LIMIT 100
        "#,
    )
    .bind(tenant)
    .bind(project)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|r| {
            let status: String = r.get("last_status");
            let agent: String = r.get("agent");
            let scope: String = r.get("scope");
            let provider: Option<String> = r.get("provider");
            let name = r
                .get::<Option<String>, _>("name")
                .map(|n| shown_name(provider.as_deref().unwrap_or_default(), &n));
            let failed = status.starts_with("failed");
            json!({
                "agent": agent,
                "what": match agent.as_str() {
                    "collect" => "Collect",
                    "references" => "Search for the project (inside and beyond the links)",
                    "propose" => "Propose statements",
                    "memory" => "Rewrite the memory document",
                    "agent" => "Agent run",
                    "faq" => "Prepare answers to frequent questions",
                    other => other,
                },
                "scope": name.unwrap_or(scope),
                "provider": provider,
                "started_at": r.get::<chrono::DateTime<chrono::Utc>, _>("last_started_at"),
                "finished_at": r.get::<Option<chrono::DateTime<chrono::Utc>>, _>("last_finished_at"),
                "status": status,
                "ok": !failed,
                "detail": r.get::<Value, _>("detail"),
                "explained": failed.then(|| explain(&status)),
            })
        })
        .collect())
}

/// `GET /api/v1/projects/{id}/activity` — the project admin's.
pub async fn get_activity(
    State(state): State<AppState>,
    caller: Caller,
    Path(id): Path<Uuid>,
) -> Result<Json<Value>, ApiError> {
    state
        .authorize(
            &caller,
            Some(korestra_domain::ProjectId::from_uuid(id)),
            korestra_domain::authz::Action::ManageProjectSettings,
        )
        .await?;
    let tenant = *caller.context.tenant_id.as_uuid();
    let pool = state.pg.as_ref().ok_or_else(|| {
        (
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error": "no collection database configured"})),
        )
    })?;
    let internal = |e: sqlx::Error| crate::caller::internal_error("activity_failed", e);
    let exists: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM projects WHERE tenant_id = $1 AND id = $2)",
    )
    .bind(tenant)
    .bind(id)
    .fetch_one(pool)
    .await
    .map_err(internal)?;
    if !exists {
        return Err((
            axum::http::StatusCode::NOT_FOUND,
            Json(json!({"error": "project not found"})),
        ));
    }
    let shared = state.shared.is_some();
    // Readiness is a hint on top of the record: when it cannot be read, the
    // record is shown as it is.
    let (ready, expired) = readiness_and_why(pool, tenant, id, shared)
        .await
        .unwrap_or_default();
    let sources = sources(pool, tenant, id, &ready, &expired, shared)
        .await
        .map_err(internal)?;
    let runs = agent_runs(pool, tenant, id).await.map_err(internal)?;
    let notification: Option<Value> = sqlx::query_scalar(
        "SELECT channels FROM notifications WHERE tenant_id = $1 AND project_id = $2
          ORDER BY created_at DESC LIMIT 1",
    )
    .bind(tenant)
    .bind(id)
    .fetch_optional(pool)
    .await
    .map_err(internal)?;
    // The log file belongs to this machine's install: local mode only.
    let (log_file, problems, agent_log_file, agent_log) =
        match (&state.shared, state.maintenance.data_dir.as_deref()) {
            (None, Some(dir)) => (
                Some(crate::logfile::log_path(dir).display().to_string()),
                crate::logfile::tail(dir, 40, true),
                Some(crate::logfile::agent_log_path(dir).display().to_string()),
                crate::logfile::agent_tail(dir, 30),
            ),
            _ => (None, vec![], None, vec![]),
        };
    Ok(Json(json!({
        "project_id": id,
        "generated_at": chrono::Utc::now(),
        "sources": sources,
        "runs": runs,
        // A desktop notification is the machine's: local mode only.
        "notification_delivery": notification
            .as_ref()
            .filter(|_| !shared)
            .and_then(|c| c.as_object())
            .map(crate::notify::describe_channels),
        "log_file": log_file,
        "program": crate::program(),
        "log_problems": problems,
        "agent_log_file": agent_log_file,
        "agent_log": agent_log,
    })))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Errors seen in use, each explained with a fix.
    #[test]
    fn the_reported_errors_are_explained_with_a_fix() {
        let lease = explain("lease lost or fencing token mismatch for job 5aeeea7b");
        assert!(
            lease
                .what
                .contains(concat!("Another ", korestra_domain::product!(), " process")),
            "{lease:?}"
        );
        assert!(lease.fix.contains("not both"), "{lease:?}");
        let rate = explain("transient: transport: history:C1: rate limited (retry after 30s)");
        assert!(rate.fix.contains("retries on its own"), "{rate:?}");
        let token = explain("fatal: credential_rejected: 401");
        assert!(token.fix.contains("Connectors"), "{token:?}");
        let partial = explain("transient: listing_incomplete: HTTP 403 after page 1");
        assert!(!partial.what.is_empty());
        let unknown = explain_for("something odd", false);
        assert!(unknown.fix.contains("korestra logs"), "{unknown:?}");
    }

    /// Shared mode: a person in a browser is pointed at a screen, never at a
    /// terminal or `.env`.
    #[test]
    fn shared_mode_explanations_name_screens_not_commands() {
        for error in [
            "fatal: credential_rejected: 401",
            "something odd",
            "lease lost or fencing token mismatch",
            "cursor_unavailable",
            concat!(
                "interrupted: ",
                korestra_domain::product!(),
                " stopped during the run"
            ),
        ] {
            let e = explain_for(error, true);
            for local_only in ["korestra ", ".env", "Connectors (sign in"] {
                assert!(!e.fix.contains(local_only), "{error}: {e:?}");
            }
        }
        let token = explain_for("fatal: credential_rejected: 401", true);
        assert!(token.fix.contains("Settings → Connectors"), "{token:?}");
        let local = explain_for("fatal: credential_rejected: 401", false);
        assert!(!local.fix.contains("shared mode"), "{local:?}");
    }

    /// A source whose connector has no login, or is off, says so before any
    /// older "up to date".
    #[test]
    fn a_source_that_cannot_be_read_now_says_why() {
        let none = |_: &str| None;
        assert_eq!(
            unreadable("github", &none, true),
            None,
            "unknown readiness changes nothing"
        );
        let ready = |_: &str| Some((true, true));
        assert_eq!(unreadable("confluence", &ready, true), None);
        let no_login = |_: &str| Some((true, false));
        let (state, summary) = unreadable("confluence", &no_login, true).expect("no login");
        assert_eq!(state, "no_login");
        assert!(summary.contains("Atlassian"), "{summary}");
        assert!(summary.contains("Settings → Connectors"), "{summary}");
        let (_, local) = unreadable("slack", &no_login, false).expect("no login");
        assert!(
            local.contains("Connectors") && !local.contains("Settings →"),
            "{local}"
        );
        // Public GitHub repositories are read without a login.
        assert_eq!(unreadable("github", &no_login, true), None);
        let off = |_: &str| Some((false, true));
        assert_eq!(
            unreadable("slack", &off, true).map(|s| s.0),
            Some("connector_off")
        );
        // Korestra's own sources (uploads, web, search) have no connector.
        assert_eq!(unreadable("upload", &no_login, true), None);
    }

    /// A run cut short by a restart is not "the run failed" with no reason.
    #[test]
    fn a_run_interrupted_by_a_restart_is_explained() {
        for shared in [false, true] {
            let e = explain_for(
                concat!(
                    "interrupted: ",
                    korestra_domain::product!(),
                    " stopped during the run"
                ),
                shared,
            );
            assert!(e.what.contains("stopped"), "{e:?}");
            assert!(e.fix.contains("Run agent now"), "{e:?}");
        }
    }
}
