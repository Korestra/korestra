// SPDX-License-Identifier: Apache-2.0
//! Source registration.
//!
//! Sources were once inserted with hand-written SQL — a pilot
//! script did it, and so did anyone following the runbook. That is fine for a
//! drill and wrong for a product: it means the only way to connect GitHub or
//! Jira is to know the schema, and nothing validates the configuration before
//! a collection job fails at 3am.
//!
//! This module is the supported path. It validates the provider, normalises
//! the configuration into the shape the connector factory expects, records
//! the audience (`personal` by default — sharing is a decision, see the
//! cutover), and creates the schedule in the SAME transaction, so a source
//! can never exist without a way to collect it.

use chrono::{Duration, Utc};
use korestra_domain::{ProjectId, TenantId};
use sqlx::{PgPool, Row};
use uuid::Uuid;

#[derive(Debug, thiserror::Error)]
pub enum SourceError {
    #[error("database: {0}")]
    Db(#[from] sqlx::Error),
    #[error("{0}")]
    Invalid(String),
}

/// Providers this build can actually collect from. Deliberately a closed
/// list: registering a source whose connector does not exist produces a job
/// that fails forever, and "no connector available" at 3am is a worse way to
/// learn that than a refusal at registration.
pub const SUPPORTED_PROVIDERS: &[&str] = &[
    "github",
    "jira",
    "slack",
    "confluence",
    "google_drive",
    "google_chat",
];

#[derive(Debug, Clone)]
pub struct NewSource {
    pub provider: String,
    pub name: String,
    pub account: String,
    pub config: serde_json::Value,
    /// Minutes between collection passes.
    pub interval_minutes: i32,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct SourceRow {
    pub id: Uuid,
    pub provider: String,
    pub name: String,
    pub account: String,
    pub visibility: String,
    pub acl_mode: String,
    pub interval_minutes: Option<i32>,
    pub enabled: Option<bool>,
    pub revisions: i64,
    pub last_success: Option<chrono::DateTime<Utc>>,
    pub last_error: Option<String>,
}

/// Build the stored config for one provider from operator-supplied values.
///
/// Each provider gets exactly the keys `RealConnectorFactory` reads. The
/// validation here exists so a typo is caught now rather than becoming an
/// empty collection that looks like "the source has nothing in it".
pub fn build_config(provider: &str, values: &[String]) -> Result<serde_json::Value, SourceError> {
    // Blank values are dropped before anything else. A drill
    // found this the hard way: `--confluence ""` registered a source whose
    // configured space key was the empty string, and the connector reported
    // "configured space not visible to this credential" every interval. An
    // empty flag means "no value", never "a value that is empty".
    let values: Vec<String> = values
        .iter()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .collect();
    let values = &values[..];
    match provider {
        "github" => {
            if values.is_empty() {
                return Err(SourceError::Invalid(
                    "github needs at least one repository as owner/name".into(),
                ));
            }
            for v in values {
                let (owner, name) = v.split_once('/').ok_or_else(|| {
                    SourceError::Invalid(format!("repository '{v}' must be owner/name"))
                })?;
                if owner.is_empty() || name.is_empty() {
                    return Err(SourceError::Invalid(format!(
                        "repository '{v}' must be owner/name"
                    )));
                }
            }
            Ok(serde_json::json!({ "repos": values }))
        }
        "jira" => {
            if values.is_empty() {
                return Err(SourceError::Invalid(
                    "jira needs at least one project key (e.g. PLAT)".into(),
                ));
            }
            Ok(serde_json::json!({ "project_keys": values }))
        }
        "confluence" => {
            // An empty space list means "every space this credential can
            // read", which the connector supports and an operator may want.
            Ok(serde_json::json!({ "space_keys": values }))
        }
        "slack" => {
            // An empty channel list is a real configuration: the connector
            // discovers the conversations the bot is a member of. Naming
            // channels narrows that. The workspace comes from the login.
            Ok(serde_json::json!({ "channels": values, "team_id": "" }))
        }
        // Folders and files by id.
        "google_drive" => Ok(serde_json::json!({ "items": values })),
        "google_chat" => Ok(serde_json::json!({ "spaces": values })),
        other => Err(SourceError::Invalid(format!(
            "unsupported provider '{other}'; this build collects from: {}",
            SUPPORTED_PROVIDERS.join(", ")
        ))),
    }
}

/// Where a provider's credential comes from, as a reference — the variable
/// NAME, never its value. Recorded on the source so health can say "this
/// source authenticates from the environment" instead of "unconnected".
pub fn credential_ref_for(provider: &str) -> Option<&'static str> {
    match provider {
        "github" => Some("env:GITHUB_TOKEN"),
        "jira" | "confluence" => Some("env:ATLASSIAN_TOKEN"),
        "slack" => Some("env:SLACK_BOT_TOKEN"),
        _ => None,
    }
}

/// A human label for the account a source reads as: a GitHub repository's
/// owner; for the others the login says it, not the source.
pub fn default_account(provider: &str, values: &[String]) -> String {
    match provider {
        "github" => values
            .iter()
            .find_map(|v| v.split_once('/').map(|(owner, _)| owner.to_string()))
            .unwrap_or_default(),
        _ => String::new(),
    }
}

/// A project's collection schedule:
/// `(mode, every_minutes, at_minute_utc, timezone)`. Every source of the
/// project follows it; a new source inherits it.
pub async fn project_schedule(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    tenant: TenantId,
    project: ProjectId,
) -> Result<(String, i32, i32, String), sqlx::Error> {
    let row: Option<(String, i32, i32, String)> = sqlx::query_as(
        "SELECT collect_mode, collect_every_minutes, collect_at_minute_utc, collect_timezone
           FROM projects WHERE tenant_id = $1 AND id = $2",
    )
    .bind(tenant.as_uuid())
    .bind(project.as_uuid())
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.unwrap_or_else(|| ("interval".into(), 60, 0, "UTC".into())))
}

/// Register a source and its schedule atomically.
///
/// `next_run_at` is set in the PAST so the first collection happens on the
/// next worker tick rather than one interval from now: an operator who just
/// connected a source expects to see data, not to wait an hour to find out
/// whether the credentials work.
pub async fn add_source(
    pool: &PgPool,
    tenant: TenantId,
    project: ProjectId,
    new: &NewSource,
) -> Result<Uuid, SourceError> {
    if !SUPPORTED_PROVIDERS.contains(&new.provider.as_str()) {
        return Err(SourceError::Invalid(format!(
            "unsupported provider '{}'; this build collects from: {}",
            new.provider,
            SUPPORTED_PROVIDERS.join(", ")
        )));
    }
    if new.interval_minutes < 1 {
        return Err(SourceError::Invalid(
            "the collection interval must be at least one minute".into(),
        ));
    }
    let id = Uuid::new_v4();
    let mut tx = pool.begin().await?;
    sqlx::query(
        "INSERT INTO sources
           (tenant_id, project_id, id, provider, name, account, config, credential_ref,
            visibility, created_at, updated_at)
         VALUES ($1,$2,$3,$4,$5,$6,$7,$8,
                 CASE WHEN EXISTS (SELECT 1 FROM tenants WHERE id = $1 AND mode = 'shared')
                      THEN 'shared' ELSE 'personal' END,
                 NOW(),NOW())",
    )
    .bind(tenant.as_uuid())
    .bind(project.as_uuid())
    .bind(id)
    .bind(&new.provider)
    .bind(&new.name)
    .bind(&new.account)
    .bind(&new.config)
    .bind(credential_ref_for(&new.provider))
    .execute(&mut *tx)
    .await?;
    // A project collecting at a daily time keeps its sources on that time;
    // otherwise the interval asked for. Either way the first collection is
    // now.
    let (mode, _, at_minute, timezone) = project_schedule(&mut tx, tenant, project).await?;
    let daily = mode == "daily";
    sqlx::query(
        "INSERT INTO collection_schedules
           (tenant_id, project_id, source_id, mode, preferred_minute_utc, interval_minutes,
            timezone_label, next_run_at, created_at, updated_at)
         VALUES ($1,$2,$3,$4,$5,$6,$7,$8,NOW(),NOW())",
    )
    .bind(tenant.as_uuid())
    .bind(project.as_uuid())
    .bind(id)
    .bind(if daily { "daily" } else { "interval" })
    .bind(if daily { at_minute } else { 0 })
    .bind(if daily {
        None
    } else {
        Some(new.interval_minutes)
    })
    .bind(if daily { timezone } else { "UTC".to_string() })
    .bind(Utc::now() - Duration::minutes(1))
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(id)
}

/// Make the next collection pass a FULL read of a source instead of an
/// incremental one, by clearing its resume point.
///
/// Needed when a connector learns to collect something new: the GitHub
/// connector started reading commit history, but an already-connected source
/// resumes from its last commit and would never read the history before it.
/// Nothing collected is deleted; items already stored are recognised by
/// identity and version and are not duplicated. Returns the number of sources
/// reset.
pub async fn resync(
    pool: &PgPool,
    tenant: TenantId,
    project: ProjectId,
    provider: Option<&str>,
) -> Result<u64, SourceError> {
    let mut tx = pool.begin().await?;
    let n = resync_in(&mut tx, tenant, project, provider).await?;
    tx.commit().await?;
    Ok(n)
}

async fn resync_in(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    tenant: TenantId,
    project: ProjectId,
    provider: Option<&str>,
) -> Result<u64, SourceError> {
    let n = sqlx::query(
        "DELETE FROM source_checkpoints c
          USING sources s
          WHERE c.tenant_id = s.tenant_id AND c.project_id = s.project_id AND c.source_id = s.id
            AND s.tenant_id = $1 AND s.project_id = $2
            AND ($3::text IS NULL OR s.provider = $3)",
    )
    .bind(tenant.as_uuid())
    .bind(project.as_uuid())
    .bind(provider)
    .execute(&mut **tx)
    .await?
    .rows_affected();
    // Due now, so the full read happens on the next pass, not in an hour.
    sqlx::query(
        "UPDATE collection_schedules sc SET next_run_at = NOW() - INTERVAL '1 second'
           FROM sources s
          WHERE sc.tenant_id = s.tenant_id AND sc.project_id = s.project_id
            AND sc.source_id = s.id
            AND s.tenant_id = $1 AND s.project_id = $2
            AND ($3::text IS NULL OR s.provider = $3)",
    )
    .bind(tenant.as_uuid())
    .bind(project.as_uuid())
    .bind(provider)
    .execute(&mut **tx)
    .await?;
    Ok(n)
}

/// Switch a project's Slack sources between the bot token and one person's
/// own token. Returns how many changed.
///
/// With the personal token the source becomes `personal` — it holds that
/// person's private conversations, so it is never shared — and
/// `all_conversations` drops the channel list so every conversation the token
/// can see is read. DMs need the personal token AND `include_dms`; switching
/// back to the bot turns them off. Either way the next pass is a full read,
/// so conversations the old token could not see are collected from the start.
pub async fn set_slack_auth(
    pool: &PgPool,
    tenant: TenantId,
    project: ProjectId,
    as_user: bool,
    include_dms: bool,
    all_conversations: bool,
) -> Result<u64, SourceError> {
    let mut tx = pool.begin().await?;
    let n = sqlx::query(
        "UPDATE sources
            SET config = (CASE WHEN $4 THEN config - 'channels' ELSE config END)
                         || jsonb_build_object('auth', $5::text, 'include_dms', $6),
                credential_ref = $7,
                visibility = CASE WHEN $3 THEN 'personal' ELSE visibility END,
                updated_at = NOW()
          WHERE tenant_id = $1 AND project_id = $2 AND provider = 'slack'",
    )
    .bind(tenant.as_uuid())
    .bind(project.as_uuid())
    .bind(as_user)
    .bind(all_conversations)
    .bind(if as_user { "user" } else { "bot" })
    .bind(as_user && include_dms)
    .bind(if as_user {
        "env:SLACK_USER_TOKEN"
    } else {
        "env:SLACK_BOT_TOKEN"
    })
    .execute(&mut *tx)
    .await?
    .rows_affected();
    resync_in(&mut tx, tenant, project, Some("slack")).await?;
    tx.commit().await?;
    Ok(n)
}

/// Whether Korestra reads the owner's Slack direct messages and group DMs for a
/// project, beside its linked channels:
/// `(slack sources, of which include DMs)`.
pub async fn slack_dms(
    pool: &PgPool,
    tenant: TenantId,
    project: ProjectId,
) -> Result<(i64, i64), SourceError> {
    let row: (i64, i64) = sqlx::query_as(
        "SELECT count(*),
                count(*) FILTER (WHERE COALESCE((config->>'include_dms')::boolean, false))
           FROM sources
          WHERE tenant_id = $1 AND project_id = $2 AND provider = 'slack'
            -- A source read with one person's login is theirs, not the project's.
            AND NOT coalesce((config->>'own_login')::boolean, false)",
    )
    .bind(tenant.as_uuid())
    .bind(project.as_uuid())
    .fetch_one(pool)
    .await?;
    Ok(row)
}

/// Turn the project agent's Slack group DMs on or off for a project's Slack
/// sources, keeping their channels and token choice. A source with DMs reads
/// as the owner (a bot never reads one); `personal` (local mode) makes it the
/// owner's — never shared or promoted. In shared mode it stays the project's:
/// a personal source would hide its channels from every member. Its next
/// pass is a full read. Returns how many sources changed.
pub async fn set_slack_dms(
    pool: &PgPool,
    tenant: TenantId,
    project: ProjectId,
    on: bool,
    personal: bool,
) -> Result<u64, SourceError> {
    let mut tx = pool.begin().await?;
    let n = sqlx::query(
        "UPDATE sources
            SET config = config || jsonb_build_object('include_dms', $3::boolean),
                visibility = CASE WHEN $3 AND $4 THEN 'personal' ELSE visibility END,
                updated_at = NOW()
          WHERE tenant_id = $1 AND project_id = $2 AND provider = 'slack'
            AND NOT coalesce((config->>'own_login')::boolean, false)",
    )
    .bind(tenant.as_uuid())
    .bind(project.as_uuid())
    .bind(on)
    .bind(personal)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if on {
        resync_in(&mut tx, tenant, project, Some("slack")).await?;
    }
    tx.commit().await?;
    Ok(n)
}

/// Sources with the operational facts an operator asks for first: is it
/// collecting, when did it last succeed, and what went wrong if it did not.
pub async fn list_sources(
    pool: &PgPool,
    tenant: TenantId,
    project: ProjectId,
) -> Result<Vec<SourceRow>, SourceError> {
    let rows = sqlx::query(
        r#"
        SELECT s.id, s.provider, s.name, s.account, s.visibility, s.acl_mode,
               sc.interval_minutes, sc.enabled,
               (SELECT count(*) FROM source_revisions r
                 WHERE r.tenant_id = s.tenant_id AND r.project_id = s.project_id
                   AND r.source_id = s.id) AS revisions,
               (SELECT max(finished_at) FROM collection_jobs j
                 WHERE j.source_id = s.id AND j.state = 'succeeded') AS last_success,
               (SELECT j.last_error FROM collection_jobs j
                 WHERE j.source_id = s.id AND j.last_error IS NOT NULL
                 ORDER BY j.updated_at DESC LIMIT 1) AS last_error
          FROM sources s
          LEFT JOIN collection_schedules sc
                 ON sc.tenant_id = s.tenant_id AND sc.project_id = s.project_id
                AND sc.source_id = s.id
         WHERE s.tenant_id = $1 AND s.project_id = $2
           -- A source read with one person's login holds only what their chats cite:
           -- not one of the project's sources.
           AND NOT coalesce((s.config->>'own_login')::boolean, false)
         ORDER BY s.provider, s.name
        "#,
    )
    .bind(tenant.as_uuid())
    .bind(project.as_uuid())
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|r| SourceRow {
            id: r.get("id"),
            provider: r.get("provider"),
            name: r.get("name"),
            account: r.get("account"),
            visibility: r.get("visibility"),
            acl_mode: r.get("acl_mode"),
            interval_minutes: r.get("interval_minutes"),
            enabled: r.get("enabled"),
            revisions: r.get("revisions"),
            last_success: r.get("last_success"),
            last_error: r.get("last_error"),
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn github_repositories_must_be_owner_slash_name() {
        assert!(build_config("github", &["acme/payments".into()]).is_ok());
        // negative cases: the shapes that would otherwise fail at 3am
        assert!(build_config("github", &[]).is_err());
        assert!(build_config("github", &["payments".into()]).is_err());
        assert!(build_config("github", &["/payments".into()]).is_err());
        assert!(build_config("github", &["acme/".into()]).is_err());
    }

    #[test]
    fn jira_needs_a_project_key_and_confluence_does_not_need_a_space() {
        assert!(build_config("jira", &["PLAT".into()]).is_ok());
        assert!(build_config("jira", &[]).is_err());
        // Confluence with no spaces means "everything this credential reads",
        // which is a legitimate configuration.
        assert!(build_config("confluence", &[]).is_ok());
        // Slack reads it the same way: no channel means "the conversations
        // this bot is in", which is what a pilot collected from.
        assert!(build_config("slack", &[]).is_ok());
    }

    /// Found by a drill: `--confluence ""` produced a
    /// source configured with the empty-string space key, which the
    /// connector then failed to find on every collection pass.
    #[test]
    fn a_blank_value_is_no_value_rather_than_an_empty_one() {
        let conf = build_config("confluence", &["".into(), "  ".into()]).unwrap();
        assert_eq!(
            conf["space_keys"].as_array().unwrap().len(),
            0,
            "blank values must not become configured keys"
        );
        let slack = build_config("slack", &["".into()]).unwrap();
        assert_eq!(
            slack["channels"].as_array().unwrap().len(),
            0,
            "a blank channel id must not be registered as a channel named \"\""
        );
        assert!(build_config("github", &["  ".into()]).is_err());
        let gh = build_config("github", &["a/b".into(), " ".into()]).unwrap();
        assert_eq!(gh["repos"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn each_provider_names_its_own_credential_and_account() {
        assert_eq!(credential_ref_for("github"), Some("env:GITHUB_TOKEN"));
        assert_eq!(
            credential_ref_for("confluence"),
            Some("env:ATLASSIAN_TOKEN")
        );
        assert_eq!(credential_ref_for("slack"), Some("env:SLACK_BOT_TOKEN"));
        // A GitHub source reads as the repository owner, not as whoever the
        // Atlassian credential belongs to.
        assert_eq!(default_account("github", &["acme/api".into()]), "acme");
        // References are names, never values.
        for p in ["github", "jira", "confluence", "slack"] {
            assert!(credential_ref_for(p).unwrap().starts_with("env:"));
        }
    }

    #[test]
    fn an_unsupported_provider_is_refused_with_the_list_that_works() {
        let err = build_config("myspace", &[]).unwrap_err().to_string();
        assert!(
            err.contains("github"),
            "the refusal must say what does work: {err}"
        );
    }

    #[test]
    fn the_stored_config_matches_what_the_connector_factory_reads() {
        // These key names are a contract with `RealConnectorFactory`; a
        // rename on either side silently stops collection.
        let gh = build_config("github", &["a/b".into()]).unwrap();
        assert!(gh.get("repos").is_some());
        let jira = build_config("jira", &["KEY".into()]).unwrap();
        assert!(jira.get("project_keys").is_some());
        let conf = build_config("confluence", &["ENG".into()]).unwrap();
        assert!(conf.get("space_keys").is_some());
        let slack = build_config("slack", &["C123".into()]).unwrap();
        assert!(slack.get("channels").is_some() && slack.get("team_id").is_some());
    }
}
