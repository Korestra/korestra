// SPDX-License-Identifier: Apache-2.0
//! Discovery:
//! Korestra searches
//! every connected tool for the project's names and topics — inside the
//! linked containers and, in local mode (one person's user tokens), everywhere
//! those tokens can read — with or without links. Shared mode keeps the
//! configured boundary.

/// Whether local-mode agents may read beyond the links
/// (`KORESTRA_WIDE_SEARCH=off` keeps them inside).
pub fn wide_search_enabled() -> bool {
    !matches!(
        crate::settings::var("KORESTRA_WIDE_SEARCH")
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase()
            .as_str(),
        "0" | "off" | "false" | "no"
    )
}

use std::collections::BTreeSet;

use serde::Serialize;
use sqlx::{PgPool, Row};
use uuid::Uuid;

use crate::checkpoints::Time;
use crate::live::{LiveReference, LiveSources, ReferenceScope};

/// How often and how much reference search asks.
#[derive(Debug, Clone, Copy)]
pub struct ReferenceSettings {
    /// A provider is searched again only this long after its last run started.
    pub every: chrono::Duration,
    /// Hits asked for per term, per tool and run.
    pub per_provider: usize,
}

impl ReferenceSettings {
    /// `KORESTRA_REFERENCE_EVERY_MINUTES` (default 60).
    pub fn from_env() -> Self {
        let minutes = crate::settings::var("KORESTRA_REFERENCE_EVERY_MINUTES")
            .and_then(|v| v.trim().parse::<i64>().ok())
            .filter(|m| *m >= 1)
            .unwrap_or(60);
        Self {
            every: chrono::Duration::minutes(minutes),
            per_provider: 10,
        }
    }
}

/// Why a tool was not searched on this run because it ran recently.
pub const NOT_DUE: &str = "not due yet";

/// Hits stored per tool and run.
const MAX_STORED_PER_RUN: usize = 40;

#[derive(Debug, Clone, Default, Serialize)]
pub struct ReferenceReport {
    pub provider: String,
    /// What this run read after: the start of the last successful run.
    pub since: Option<Time>,
    pub found: usize,
    /// The names and topics searched for.
    pub terms: Vec<String>,
    /// Found inside a linked container (kept: read before the rest of it).
    pub in_links: usize,
    /// New or changed items recorded as revisions.
    pub stored: usize,
    /// Why this provider was not searched.
    pub skipped: Option<String>,
    pub error: Option<String>,
}

/// The project's `reference` source: derived from the project, so two passes
/// cannot create two.
pub fn reference_source_id(project: Uuid) -> Uuid {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(format!("{}-reference-source\x1f", korestra_domain::stored::label()).as_bytes());
    h.update(project.as_bytes());
    let digest = h.finalize();
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    uuid::Builder::from_random_bytes(bytes).into_uuid()
}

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

/// Spaces a Chat discovery pass reads at most (linked ones first).
const GCHAT_SPACES_SEARCHED: usize = 20;

/// Google Drive and Google Chat finds for one term (neither has the others'
/// "search everything" call for this: Drive's file search is used as it is;
/// Chat lists named spaces — never a direct message or a group chat — and
/// keeps recent messages holding the term). Each hit says whether it is
/// inside a link.
async fn google_references(
    live: &dyn LiveSources,
    provider: &str,
    term: &str,
    since: Option<&str>,
    linked: &BTreeSet<(String, String)>,
    limit: usize,
) -> Result<Vec<(LiveReference, bool)>, String> {
    let roots: Vec<String> = linked
        .iter()
        .filter(|(p, _)| p == provider)
        .map(|(_, c)| c.clone())
        .collect();
    let mut out = Vec::new();
    if provider == "google_drive" {
        let (files, _) = live.drive_search(term, since, None).await?;
        for f in files.into_iter().filter(|f| !f.is_folder()).take(limit) {
            let Ok(read) = live.drive_read(&f.id).await else {
                continue;
            };
            let in_link =
                !roots.is_empty() && live.drive_under(&f.id, &roots).await.unwrap_or(false);
            let mut text = read.text.chars().take(20_000).collect::<String>();
            for c in read.comments.iter().take(20) {
                text.push_str(&format!("\n\nComment by {}: {}", c.author, c.content));
            }
            out.push((
                LiveReference {
                    provider: provider.into(),
                    id: f.id.clone(),
                    container: f.parents.first().cloned().unwrap_or_default(),
                    title: f.name.clone(),
                    text,
                    url: (!f.web_view_link.is_empty()).then(|| f.web_view_link.clone()),
                    updated: f.modified_time.clone(),
                },
                in_link,
            ));
        }
        return Ok(out);
    }
    // Google Chat: named spaces, the linked ones first (linked Chat ids are
    // kept upper-cased, Drive ids as written).
    let needle = term.to_lowercase();
    let mut spaces: Vec<korestra_connector_google::ChatSpace> = live
        .gchat_spaces()
        .await?
        .into_iter()
        .filter(|s| s.space_type == "SPACE")
        .collect();
    let id_of =
        |s: &korestra_connector_google::ChatSpace| s.name.trim_start_matches("spaces/").to_string();
    spaces.sort_by_key(|s| !roots.contains(&id_of(s).to_uppercase()));
    for space in spaces.into_iter().take(GCHAT_SPACES_SEARCHED) {
        let id = id_of(&space);
        let query = korestra_connector_google::ChatQuery {
            page_size: 100,
            after: since.map(String::from),
            ..Default::default()
        };
        let (messages, _) = live.gchat_messages(&id, &query).await?;
        let in_link = roots.contains(&id.to_uppercase());
        for m in messages
            .into_iter()
            .filter(|m| m.text.to_lowercase().contains(&needle))
        {
            if out.len() >= limit {
                break;
            }
            let place = if space.display_name.is_empty() {
                id.clone()
            } else {
                space.display_name.clone()
            };
            out.push((
                LiveReference {
                    provider: provider.into(),
                    id: m.name.clone(),
                    container: id.clone(),
                    title: format!("message in {place}"),
                    text: format!("{}: {}", m.sender, m.text),
                    url: (!space.uri.is_empty()).then(|| space.uri.clone()),
                    updated: if m.last_update_time.is_empty() {
                        m.create_time.clone()
                    } else {
                        m.last_update_time.clone()
                    },
                },
                in_link,
            ));
        }
    }
    Ok(out)
}

/// Containers the project's own sources read, by provider (upper-cased).
async fn linked(
    pool: &PgPool,
    tenant: Uuid,
    project: Uuid,
) -> Result<BTreeSet<(String, String)>, sqlx::Error> {
    let rows = sqlx::query(
        "SELECT provider, config FROM sources WHERE tenant_id = $1 AND project_id = $2",
    )
    .bind(tenant)
    .bind(project)
    .fetch_all(pool)
    .await?;
    let mut out = BTreeSet::new();
    for r in rows {
        let provider: String = r.get("provider");
        let config: serde_json::Value = r.get("config");
        for c in config[list_key(&provider)]
            .as_array()
            .cloned()
            .unwrap_or_default()
        {
            if let Some(c) = c.as_str() {
                // Drive ids are case-sensitive; the rest compare upper-cased.
                if provider == "google_drive" {
                    out.insert((provider.clone(), c.to_string()));
                } else {
                    out.insert((provider.clone(), c.to_uppercase()));
                }
            }
        }
    }
    Ok(out)
}

async fn store(
    pool: &PgPool,
    evidence: &korestra_storage::EvidenceStore,
    tenant: Uuid,
    project: Uuid,
    hit: &LiveReference,
    term: &str,
    in_link: bool,
) -> Result<bool, String> {
    use sha2::{Digest, Sha256};
    let source = reference_source_id(project);
    sqlx::query(
        r#"
        INSERT INTO sources (tenant_id, project_id, id, provider, name, account, config,
                             visibility, created_at, updated_at)
        VALUES ($1, $2, $3, 'reference', 'Found by reference search', '',
                '{"kind":"reference"}'::jsonb,
                CASE WHEN EXISTS (SELECT 1 FROM tenants WHERE id = $1 AND mode = 'shared')
                     THEN 'shared' ELSE 'personal' END,
                NOW(), NOW())
        ON CONFLICT (tenant_id, project_id, id) DO NOTHING
        "#,
    )
    .bind(tenant)
    .bind(project)
    .bind(source)
    .execute(pool)
    .await
    .map_err(|e| e.to_string())?;
    let record = serde_json::json!({
        "kind": "reference",
        "provider": hit.provider,
        "id": hit.id,
        "container": hit.container,
        "title": hit.title,
        "text": hit.text,
        "url": hit.url,
        "updated": hit.updated,
    });
    let bytes = serde_json::to_vec(&record).map_err(|e| e.to_string())?;
    let hash = hex::encode(Sha256::digest(&bytes));
    // The version is what changed: the provider's own marker, else the text.
    let version = if hit.updated.is_empty() {
        format!("sha256:{hash}")
    } else {
        hit.updated.clone()
    };
    let item_ref = format!(
        "reference\u{1f}{}\u{1f}{}\u{1f}{}",
        hit.provider, hit.id, hit.title
    );
    let exists: Option<Uuid> = sqlx::query_scalar(
        "SELECT id FROM source_revisions WHERE tenant_id = $1 AND project_id = $2
            AND source_id = $3 AND item_ref LIKE $4 AND native_version = $5 LIMIT 1",
    )
    .bind(tenant)
    .bind(project)
    .bind(source)
    .bind(format!(
        "reference\u{1f}{}\u{1f}{}\u{1f}%",
        hit.provider,
        hit.id.replace('%', "\\%").replace('_', "\\_")
    ))
    .bind(&version)
    .fetch_optional(pool)
    .await
    .map_err(|e| e.to_string())?;
    if exists.is_some() {
        return Ok(false);
    }
    let object = evidence.put(&bytes).map_err(|e| format!("{e:?}"))?;
    let inserted = sqlx::query(
        r#"
        INSERT INTO source_revisions (tenant_id, project_id, source_id, id, native_version,
                                      item_ref, content_hash, observed_timestamp, object_ref,
                                      metadata, created_at)
        VALUES ($1, $2, $3, $4, $5, $6, $7, NOW(), $8, $9, NOW())
        ON CONFLICT (tenant_id, project_id, source_id, item_ref, native_version) DO NOTHING
        "#,
    )
    .bind(tenant)
    .bind(project)
    .bind(source)
    .bind(Uuid::new_v4())
    .bind(&version)
    .bind(&item_ref)
    .bind(&hash)
    .bind(object.as_str())
    .bind(serde_json::json!({
        "provider": hit.provider, "container": hit.container, "evidence_url": hit.url,
        "title": hit.title, "found_by": "reference_search", "found_by_term": term,
        "in_link": in_link,
    }))
    .execute(pool)
    .await
    .map_err(|e| e.to_string())?;
    Ok(inserted.rows_affected() == 1)
}

/// Search every connected tool for the project's names and topics — inside
/// the links first, then everywhere the credential reads. Each tool is its
/// own agent run with its own checkpoint.
pub async fn search_references(
    pool: &PgPool,
    evidence: &korestra_storage::EvidenceStore,
    live: &dyn LiveSources,
    model: Option<(&korestra_model::ModelService, &str)>,
    context: korestra_domain::RequestContext,
    project: Uuid,
    settings: ReferenceSettings,
) -> Result<Vec<ReferenceReport>, sqlx::Error> {
    let tenant = *context.tenant_id.as_uuid();
    // Nothing is searched in, or kept from, a place the project excludes.
    let excludes = crate::excludes::Excludes::load(pool, tenant, project).await?;
    let guarded = (!excludes.is_empty()).then(|| crate::excludes::Excluding::new(live, excludes));
    let live: &dyn LiveSources = match guarded.as_ref() {
        Some(g) => g,
        None => live,
    };
    let profile = crate::relevance::ensure_profile(pool, model, context, project).await?;
    let terms = profile.terms();
    let linked = linked(pool, tenant, project).await?;
    // GitHub has no "everything I can read" search: the linked repositories'
    // owners and the token's own account and organizations bound it.
    let mut owners: BTreeSet<String> = linked
        .iter()
        .filter(|(p, _)| p == "github")
        .filter_map(|(_, repo)| repo.split('/').next().map(|o| o.to_lowercase()))
        .collect();
    // GitHub accounts and organizations the owner linked.
    let linked_owners: Vec<String> = sqlx::query_scalar(
        "SELECT container FROM project_links
          WHERE tenant_id = $1 AND project_id = $2 AND kind = 'github_owner'",
    )
    .bind(tenant)
    .bind(project)
    .fetch_all(pool)
    .await?;
    owners.extend(linked_owners.into_iter().map(|o| o.to_lowercase()));
    let mut owners_error = None;
    if live.available("github") {
        match live.github_account_owners().await {
            Ok(mine) => owners.extend(mine.into_iter().map(|o| o.to_lowercase())),
            Err(e) => owners_error = Some(e),
        }
    }
    let scope = ReferenceScope {
        github_owners: owners.into_iter().collect(),
    };
    let enabled = crate::connectors::enabled_for(pool, tenant, project).await?;
    let mut reports = Vec::new();
    for (provider, credential) in [
        ("jira", "jira"),
        ("confluence", "confluence"),
        ("github", "github"),
        // Slack search needs a person's token; bots cannot search.
        ("slack", "slack-user"),
        ("google_drive", "google_drive"),
        ("google_chat", "google_chat"),
    ] {
        let mut report = ReferenceReport {
            provider: provider.into(),
            terms: terms.clone(),
            ..Default::default()
        };
        if terms.is_empty() {
            report.skipped = Some(
                "nothing to search for: the project's name is shorter than 4 characters and \
                 its description gave no other names"
                    .into(),
            );
            reports.push(report);
            continue;
        }
        if crate::connectors::of_kind(provider).is_some_and(|c| !enabled.contains(c.id)) {
            report.skipped = Some(format!(
                "the {} connector is off for this project (Settings → Connectors)",
                crate::connectors::of_kind(provider)
                    .map(|c| c.name)
                    .unwrap_or(provider)
            ));
            reports.push(report);
            continue;
        }
        if !live.available(credential) {
            report.skipped = Some(match provider {
                "slack" if live.available("slack") => {
                    "Slack search needs your own Slack token (Sign in with Slack, or a user \
                     token): the bot token that is set cannot search"
                        .into()
                }
                "slack" => "no Slack login — sign in with Slack or set a person's token on \
                            Connectors (a bot token cannot search)"
                    .into(),
                "github" => "GitHub is not connected — sign in or set a token on Connectors".into(),
                "google_drive" | "google_chat" => format!(
                    "{} is not connected — sign in with Google or set a service-account key on \
                     Connectors",
                    if provider == "google_drive" {
                        "Google Drive"
                    } else {
                        "Google Chat"
                    }
                ),
                _ => "Atlassian is not connected — sign in or set a token on Connectors".into(),
            });
            reports.push(report);
            continue;
        }
        if provider == "github" && scope.github_owners.is_empty() {
            report.skipped = Some(format!(
                "no GitHub account or organization to search{}",
                owners_error
                    .as_deref()
                    .map(|e| format!(" (the token's account could not be read: {e})"))
                    .unwrap_or_default()
            ));
            reports.push(report);
            continue;
        }
        let last: Option<(Time, serde_json::Value)> = sqlx::query_as(
            "SELECT last_started_at, detail FROM agent_checkpoints
              WHERE tenant_id = $1 AND project_id = $2 AND agent = 'references' AND scope = $3",
        )
        .bind(tenant)
        .bind(project)
        .bind(provider)
        .fetch_optional(pool)
        .await?;
        let searched_hash = last
            .as_ref()
            .and_then(|(_, d)| d["profile_hash"].as_str().map(String::from));
        // A new profile (name or description changed) is due at once, and
        // searches from the start.
        let same_profile = searched_hash.as_deref() == Some(profile.hash.as_str());
        if same_profile
            && last
                .as_ref()
                .is_some_and(|(t, _)| chrono::Utc::now() - *t < settings.every)
        {
            report.skipped = Some(NOT_DUE.into());
            reports.push(report);
            continue;
        }
        let since =
            crate::checkpoints::started(pool, tenant, project, "references", provider).await?;
        let since = since.filter(|_| same_profile);
        report.since = since;
        let since_text = since.map(|t| t.to_rfc3339_opts(chrono::SecondsFormat::Secs, true));
        let mut seen = BTreeSet::new();
        let mut failed = None;
        'terms: for term in &terms {
            let found = if provider.starts_with("google_") {
                google_references(
                    live,
                    provider,
                    term,
                    since_text.as_deref(),
                    &linked,
                    settings.per_provider,
                )
                .await
            } else {
                live.find_references(
                    provider,
                    term,
                    since_text.as_deref(),
                    &scope,
                    settings.per_provider,
                )
                .await
                .map(|hits| {
                    hits.into_iter()
                        .map(|h| {
                            let in_link = linked
                                .contains(&(provider.to_string(), h.container.to_uppercase()));
                            (h, in_link)
                        })
                        .collect()
                })
            };
            let hits = match found {
                Ok(hits) => hits,
                Err(e) => {
                    failed = Some(e);
                    break 'terms;
                }
            };
            for (hit, in_link) in hits {
                if !seen.insert(hit.id.clone()) {
                    continue;
                }
                report.found += 1;
                if in_link {
                    report.in_links += 1;
                }
                if report.stored >= MAX_STORED_PER_RUN {
                    continue;
                }
                match store(pool, evidence, tenant, project, &hit, term, in_link).await {
                    Ok(true) => report.stored += 1,
                    Ok(false) => {}
                    Err(e) => failed = Some(e),
                }
            }
        }
        let status = match &failed {
            None => "succeeded".to_string(),
            Some(e) => {
                report.error = Some(e.clone());
                format!("failed: {e}")
            }
        };
        // Only a successful run moves the searched profile forward, so a
        // failed first run under a new profile still searches from the start.
        let kept_hash = if failed.is_none() {
            Some(profile.hash.clone())
        } else {
            searched_hash
        };
        crate::checkpoints::finished(
            pool,
            tenant,
            project,
            "references",
            provider,
            &status,
            serde_json::json!({
                "found": report.found, "stored": report.stored, "in_links": report.in_links,
                "terms": report.terms, "profile_hash": kept_hash,
            }),
        )
        .await?;
        reports.push(report);
    }
    crate::relevance::save_reports(pool, tenant, project, &reports).await?;
    Ok(reports)
}

/// The worker's reference pass over every active project (local mode).
pub async fn search_all_projects(
    pool: &PgPool,
    evidence: &korestra_storage::EvidenceStore,
    live: &dyn LiveSources,
    model: Option<(&korestra_model::ModelService, &str)>,
    context: korestra_domain::RequestContext,
    settings: ReferenceSettings,
) -> Vec<(String, Vec<ReferenceReport>)> {
    let tenant = *context.tenant_id.as_uuid();
    let projects: Vec<(Uuid, String)> = sqlx::query_as(
        r#"
        SELECT p.id, p.slug FROM projects p
          LEFT JOIN project_lifecycle l ON l.tenant_id = p.tenant_id AND l.project_id = p.id
         WHERE p.tenant_id = $1 AND NOT p.archived AND COALESCE(l.state, 'active') = 'active'
        "#,
    )
    .bind(tenant)
    .fetch_all(pool)
    .await
    .unwrap_or_default();
    let mut out = Vec::new();
    for (project, slug) in projects {
        match search_references(pool, evidence, live, model, context, project, settings).await {
            Ok(r) => out.push((slug, r)),
            Err(e) => eprintln!("reference search [{slug}] failed: {e}"),
        }
    }
    out
}
