// SPDX-License-Identifier: Apache-2.0
//! A project's links and the sources they make.
//!
//! Links of one provider share one source: adding a link adds its container
//! to that source (creating the source and its schedule the first time) and
//! makes the next pass read the source in full, so the new container is
//! bootstrapped rather than reported as "no cursor". Removing a link removes
//! its container; nothing collected is deleted.

use korestra_domain::{ProjectId, ProjectLink, TenantId};
use serde::Serialize;
use sqlx::{PgPool, Row};
use uuid::Uuid;

#[derive(Debug, Clone, Serialize)]
pub struct StoredLink {
    pub id: Uuid,
    pub url: String,
    pub provider: String,
    pub container: String,
    pub kind: String,
    pub page_id: Option<String>,
    pub label: String,
    pub created_at: chrono::DateTime<chrono::Utc>,
}

#[derive(Debug, thiserror::Error)]
pub enum LinkError {
    #[error("database: {0}")]
    Db(#[from] sqlx::Error),
    #[error("{0} is already linked to this project")]
    Duplicate(String),
    #[error("link not found")]
    NotFound,
}

/// The config key listing a provider's containers.
fn list_key(provider: &str) -> &'static str {
    match provider {
        "github" => "repos",
        "jira" => "project_keys",
        "confluence" => "space_keys",
        "google_drive" => "items",
        "google_chat" => "spaces",
        _ => "channels",
    }
}

/// The connector a link's provider belongs to (`korestra_api::connectors`).
pub fn connector_of(provider: &str) -> Option<&'static str> {
    Some(match provider {
        "github" => "github",
        "jira" | "confluence" => "atlassian",
        "slack" => "slack",
        "google_drive" => "google_drive",
        "google_chat" => "google_chat",
        _ => return None,
    })
}

/// Providers the agent reads only through its tools: no bulk collection
/// schedule.
fn agent_read_only(provider: &str) -> bool {
    provider.starts_with("google_")
}

/// Providers where an EMPTY list means "everything the credential can see"
/// (`sources::build_config`): a source like that already covers any link.
fn empty_means_all(provider: &str) -> bool {
    matches!(provider, "confluence" | "slack")
}

pub async fn list_links(
    pool: &PgPool,
    tenant: TenantId,
    project: ProjectId,
) -> Result<Vec<StoredLink>, sqlx::Error> {
    let rows = sqlx::query(
        "SELECT id, url, provider, container, kind, page_id, label, created_at
           FROM project_links WHERE tenant_id = $1 AND project_id = $2
          ORDER BY created_at, provider, container",
    )
    .bind(tenant.as_uuid())
    .bind(project.as_uuid())
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|r| StoredLink {
            id: r.get("id"),
            url: r.get("url"),
            provider: r.get("provider"),
            container: r.get("container"),
            kind: r.get("kind"),
            page_id: r.get("page_id"),
            label: r.get("label"),
            created_at: r.get("created_at"),
        })
        .collect())
}

/// Record a link and make its provider's source read its container.
pub async fn add_link(
    pool: &PgPool,
    tenant: TenantId,
    project: ProjectId,
    link: &ProjectLink,
) -> Result<StoredLink, LinkError> {
    let mut tx = pool.begin().await?;
    let id = Uuid::new_v4();
    let inserted = sqlx::query(
        "INSERT INTO project_links (tenant_id, project_id, id, url, provider, container, kind,
                                    page_id, label, created_at)
         VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,NOW())
         ON CONFLICT DO NOTHING
      RETURNING created_at",
    )
    .bind(tenant.as_uuid())
    .bind(project.as_uuid())
    .bind(id)
    .bind(&link.url)
    .bind(&link.provider)
    .bind(&link.container)
    .bind(&link.kind)
    .bind(&link.page_id)
    .bind(&link.label)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(row) = inserted else {
        return Err(LinkError::Duplicate(link.label.clone()));
    };
    let created_at = row.get("created_at");
    // A link of a kind turns its connector on for the project.
    if let Some(connector) = connector_of(&link.provider) {
        sqlx::query(
            "INSERT INTO project_settings (tenant_id, project_id, name, value, updated_at)
             VALUES ($1, $2, $3, 'on', NOW())
             ON CONFLICT (tenant_id, project_id, name)
             DO UPDATE SET value = 'on', updated_at = NOW()",
        )
        .bind(tenant.as_uuid())
        .bind(project.as_uuid())
        .bind(format!(
            "KORESTRA_CONNECTOR_{}",
            connector.to_ascii_uppercase()
        ))
        .execute(&mut *tx)
        .await?;
    }
    // A GitHub account is where discovery searches, not a repository to
    // collect.
    if link.kind != "github_owner" {
        include_container(&mut tx, tenant, project, &link.provider, &link.container).await?;
    }
    tx.commit().await?;
    Ok(StoredLink {
        id,
        url: link.url.clone(),
        provider: link.provider.clone(),
        container: link.container.clone(),
        kind: link.kind.clone(),
        page_id: link.page_id.clone(),
        label: link.label.clone(),
        created_at,
    })
}

/// Rename a link (a Slack channel's id replaced by its name once read).
pub async fn set_label(
    pool: &PgPool,
    tenant: TenantId,
    project: ProjectId,
    link: Uuid,
    label: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE project_links SET label = $4
          WHERE tenant_id = $1 AND project_id = $2 AND id = $3",
    )
    .bind(tenant.as_uuid())
    .bind(project.as_uuid())
    .bind(link)
    .bind(label)
    .execute(pool)
    .await?;
    Ok(())
}

async fn include_container(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    tenant: TenantId,
    project: ProjectId,
    provider: &str,
    container: &str,
) -> Result<(), sqlx::Error> {
    let key = list_key(provider);
    let existing = sqlx::query(
        "SELECT id, config FROM sources
          WHERE tenant_id = $1 AND project_id = $2 AND provider = $3
          ORDER BY created_at LIMIT 1",
    )
    .bind(tenant.as_uuid())
    .bind(project.as_uuid())
    .bind(provider)
    .fetch_optional(&mut **tx)
    .await?;
    let Some(row) = existing else {
        // The first link of this provider: a new source, collected soon.
        let config = crate::sources::build_config(provider, &[container.to_string()])
            .unwrap_or_else(|_| serde_json::json!({ key: [container] }));
        let source = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO sources (tenant_id, project_id, id, provider, name, account, config,
                                  credential_ref, visibility, created_at, updated_at)
             VALUES ($1,$2,$3,$4,$5,$6,$7,$8,
                     CASE WHEN EXISTS (SELECT 1 FROM tenants WHERE id = $1 AND mode = 'shared')
                          THEN 'shared' ELSE 'personal' END,
                     NOW(),NOW())",
        )
        .bind(tenant.as_uuid())
        .bind(project.as_uuid())
        .bind(source)
        .bind(provider)
        .bind(format!("{provider}: {container}"))
        .bind(crate::sources::default_account(
            provider,
            &[container.to_string()],
        ))
        .bind(config)
        .bind(crate::sources::credential_ref_for(provider))
        .execute(&mut **tx)
        .await?;
        if agent_read_only(provider) {
            return Ok(());
        }
        // The project's schedule; the first collection is now.
        let (mode, every, at_minute, timezone) =
            crate::sources::project_schedule(tx, tenant, project).await?;
        let daily = mode == "daily";
        sqlx::query(
            "INSERT INTO collection_schedules (tenant_id, project_id, source_id, mode,
                                               preferred_minute_utc, interval_minutes,
                                               timezone_label, next_run_at, created_at,
                                               updated_at)
             VALUES ($1,$2,$3,$4,$5,$6,$7,NOW() - INTERVAL '1 minute',NOW(),NOW())",
        )
        .bind(tenant.as_uuid())
        .bind(project.as_uuid())
        .bind(source)
        .bind(if daily { "daily" } else { "interval" })
        .bind(if daily { at_minute } else { 0 })
        .bind(if daily { None } else { Some(every) })
        .bind(if daily { timezone } else { "UTC".to_string() })
        .execute(&mut **tx)
        .await?;
        return Ok(());
    };
    let source: Uuid = row.get("id");
    let mut config: serde_json::Value = row.get("config");
    let mut list: Vec<String> = config
        .get(key)
        .and_then(|v| serde_json::from_value(v.clone()).ok())
        .unwrap_or_default();
    if list.is_empty() && empty_means_all(provider) {
        return Ok(()); // it already reads everything it can see
    }
    if list.iter().any(|c| c.eq_ignore_ascii_case(container)) {
        return Ok(());
    }
    list.push(container.to_string());
    config[key] = serde_json::json!(list);
    sqlx::query(
        "UPDATE sources SET config = $4, updated_at = NOW()
          WHERE tenant_id = $1 AND project_id = $2 AND id = $3",
    )
    .bind(tenant.as_uuid())
    .bind(project.as_uuid())
    .bind(source)
    .bind(&config)
    .execute(&mut **tx)
    .await?;
    // A container the source has no position for is read from the start:
    // clear the position, so the next pass bootstraps (stored items are
    // recognised and not duplicated), and make it due now.
    sqlx::query(
        "DELETE FROM source_checkpoints WHERE tenant_id = $1 AND project_id = $2 AND source_id = $3",
    )
    .bind(tenant.as_uuid())
    .bind(project.as_uuid())
    .bind(source)
    .execute(&mut **tx)
    .await?;
    sqlx::query(
        "UPDATE collection_schedules SET enabled = TRUE,
                next_run_at = NOW() - INTERVAL '1 second', updated_at = NOW()
          WHERE tenant_id = $1 AND project_id = $2 AND source_id = $3",
    )
    .bind(tenant.as_uuid())
    .bind(project.as_uuid())
    .bind(source)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Remove a link. Its container leaves the source unless another link still
/// names it; a source left with no container stops collecting (for
/// Confluence and Slack an empty list would mean "everything").
pub async fn remove_link(
    pool: &PgPool,
    tenant: TenantId,
    project: ProjectId,
    link: Uuid,
) -> Result<(), LinkError> {
    let mut tx = pool.begin().await?;
    let row = sqlx::query(
        "DELETE FROM project_links WHERE tenant_id = $1 AND project_id = $2 AND id = $3
      RETURNING provider, container",
    )
    .bind(tenant.as_uuid())
    .bind(project.as_uuid())
    .bind(link)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(row) = row else {
        return Err(LinkError::NotFound);
    };
    let provider: String = row.get("provider");
    let container: String = row.get("container");
    let still: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM project_links
          WHERE tenant_id = $1 AND project_id = $2 AND provider = $3 AND container = $4
            AND kind <> 'github_owner'",
    )
    .bind(tenant.as_uuid())
    .bind(project.as_uuid())
    .bind(&provider)
    .bind(&container)
    .fetch_one(&mut *tx)
    .await?;
    if still == 0 {
        let key = list_key(&provider);
        let sources = sqlx::query(
            "SELECT id, config FROM sources
              WHERE tenant_id = $1 AND project_id = $2 AND provider = $3",
        )
        .bind(tenant.as_uuid())
        .bind(project.as_uuid())
        .bind(&provider)
        .fetch_all(&mut *tx)
        .await?;
        for s in sources {
            let id: Uuid = s.get("id");
            let mut config: serde_json::Value = s.get("config");
            let list: Vec<String> = config
                .get(key)
                .and_then(|v| serde_json::from_value(v.clone()).ok())
                .unwrap_or_default();
            if !list.iter().any(|c| c.eq_ignore_ascii_case(&container)) {
                continue;
            }
            let left: Vec<String> = list
                .into_iter()
                .filter(|c| !c.eq_ignore_ascii_case(&container))
                .collect();
            config[key] = serde_json::json!(left);
            sqlx::query(
                "UPDATE sources SET config = $4, updated_at = NOW()
                  WHERE tenant_id = $1 AND project_id = $2 AND id = $3",
            )
            .bind(tenant.as_uuid())
            .bind(project.as_uuid())
            .bind(id)
            .bind(&config)
            .execute(&mut *tx)
            .await?;
            if left.is_empty() {
                sqlx::query(
                    "UPDATE collection_schedules SET enabled = FALSE, updated_at = NOW()
                      WHERE tenant_id = $1 AND project_id = $2 AND source_id = $3",
                )
                .bind(tenant.as_uuid())
                .bind(project.as_uuid())
                .bind(id)
                .execute(&mut *tx)
                .await?;
            }
        }
    }
    tx.commit().await?;
    Ok(())
}

/// Record as links the containers a project's sources already read (sources
/// connected from the CLI). Existing links are left as they are.
pub async fn backfill_from_sources(
    pool: &PgPool,
    tenant: TenantId,
    project: ProjectId,
) -> Result<u64, sqlx::Error> {
    let mut added = 0;
    for (provider, key, kind, label) in [
        ("github", "repos", "repository", "GitHub repository "),
        ("jira", "project_keys", "jira_project", "Jira project "),
        (
            "confluence",
            "space_keys",
            "confluence_space",
            "Confluence space ",
        ),
        ("slack", "channels", "slack_channel", "Slack channel "),
    ] {
        // Jira and Confluence keys are recorded upper-case, as links parse them.
        let sql = "INSERT INTO project_links (tenant_id, project_id, id, url, provider, container,
                                        kind, label, created_at)
             SELECT s.tenant_id, s.project_id, gen_random_uuid(), v.c, s.provider,
                    CASE WHEN s.provider IN ('jira', 'confluence') THEN upper(v.c) ELSE v.c END,
                    $4,
                    $5 || CASE WHEN s.provider IN ('jira', 'confluence') THEN upper(v.c)
                               ELSE v.c END,
                    NOW()
               FROM sources s,
                    jsonb_array_elements_text(COALESCE(s.config->$3, '[]'::jsonb)) AS v(c)
              WHERE s.tenant_id = $1 AND s.project_id = $2 AND s.provider = $6
             ON CONFLICT DO NOTHING";
        added += sqlx::query(sql)
            .bind(tenant.as_uuid())
            .bind(project.as_uuid())
            .bind(key)
            .bind(kind)
            .bind(label)
            .bind(provider)
            .execute(pool)
            .await?
            .rows_affected();
    }
    Ok(added)
}
