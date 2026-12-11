// SPDX-License-Identifier: Apache-2.0
//! What a project is searched for, and whether an item is about it.
//!
//! A link says where Korestra starts, not that everything there is the project:
//! each item read from a link or found by search is judged against the
//! project's name and description when the extraction pass reads it.

use std::collections::BTreeSet;

use serde_json::{json, Value};
use sqlx::{PgPool, Row};
use uuid::Uuid;

use korestra_domain::RequestContext;
use korestra_model::ModelService;

/// Most terms searched per tool and run: names first, then topics.
pub const MAX_TERMS: usize = 6;

/// The prefix of the reason recorded on a revision set aside.
pub const SET_ASIDE: &str = "not about this project";

/// What an item was judged against: the project's name and description.
pub fn basis_hash(name: &str, description: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(name.trim().as_bytes());
    h.update(b"\x1f");
    h.update(description.trim().as_bytes());
    hex::encode(h.finalize())
}

/// The project's name and description.
pub async fn name_and_description(
    pool: &PgPool,
    tenant: Uuid,
    project: Uuid,
) -> Result<(String, String), sqlx::Error> {
    let row: Option<(String, String)> =
        sqlx::query_as("SELECT name, description FROM projects WHERE tenant_id = $1 AND id = $2")
            .bind(tenant)
            .bind(project)
            .fetch_optional(pool)
            .await?;
    Ok(row.unwrap_or_default())
}

/// What to search for.
#[derive(Debug, Clone, Default)]
pub struct Profile {
    pub names: Vec<String>,
    pub topics: Vec<String>,
    /// [`basis_hash`] of the name and description it was made from.
    pub hash: String,
    /// `model` | `name`
    pub decided_by: String,
    /// Why only the name is used, when it is.
    pub note: String,
}

impl Profile {
    /// Names, then topics, at most [`MAX_TERMS`].
    pub fn terms(&self) -> Vec<String> {
        self.names
            .iter()
            .chain(self.topics.iter())
            .take(MAX_TERMS)
            .cloned()
            .collect()
    }
}

fn strings(v: &Value) -> Vec<String> {
    v.as_array()
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default()
}

/// The stored profile, if any.
pub async fn stored_profile(
    pool: &PgPool,
    tenant: Uuid,
    project: Uuid,
) -> Result<Option<Profile>, sqlx::Error> {
    let row = sqlx::query(
        "SELECT input_hash, names, topics, decided_by, note FROM project_search_profiles
          WHERE tenant_id = $1 AND project_id = $2",
    )
    .bind(tenant)
    .bind(project)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(|r| Profile {
        names: strings(&r.get::<Value, _>("names")),
        topics: strings(&r.get::<Value, _>("topics")),
        hash: r.get("input_hash"),
        decided_by: r.get("decided_by"),
        note: r.get("note"),
    }))
}

/// The project's search profile for its current name and description: the
/// stored one while they are unchanged, else a new one — from the model when
/// there is one, else the name alone. A profile made without a model is
/// made again once a model is configured.
pub async fn ensure_profile(
    pool: &PgPool,
    model: Option<(&ModelService, &str)>,
    context: RequestContext,
    project: Uuid,
) -> Result<Profile, sqlx::Error> {
    let tenant = *context.tenant_id.as_uuid();
    let (name, description) = name_and_description(pool, tenant, project).await?;
    let hash = basis_hash(&name, &description);
    let stored = stored_profile(pool, tenant, project).await?;
    if let Some(p) = &stored {
        if p.hash == hash && (p.decided_by == "model" || model.is_none()) {
            return Ok(p.clone());
        }
    }
    let (names, topics, decided_by, note, record) = match model {
        Some((svc, _)) => {
            let request = korestra_model::SearchTermsRequest {
                context,
                purpose: "project search profile".into(),
                policy_epoch: "1".into(),
                budget: korestra_model::Budget {
                    max_total_cost_micros: 50_000_000,
                },
                project_name: name.clone(),
                description: description.clone(),
            };
            match svc.run_search_terms(&request).await {
                Ok(r) => (r.names, r.topics, "model", String::new(), Some(r.record)),
                Err(e) => {
                    let (names, topics) = korestra_model::validate_search_terms(&name, "");
                    (
                        names,
                        topics,
                        "name",
                        format!("the model could not be asked ({e}); searching for the name only"),
                        None,
                    )
                }
            }
        }
        None => {
            let (names, topics) = korestra_model::validate_search_terms(&name, "");
            (
                names,
                topics,
                "name",
                "no model is configured; searching for the name only".to_string(),
                None,
            )
        }
    };
    let same_basis = stored.as_ref().is_some_and(|p| p.hash == hash);
    sqlx::query(
        r#"
        INSERT INTO project_search_profiles
            (tenant_id, project_id, input_hash, names, topics, decided_by, note, model_id,
             prompt_version, reports, created_at)
        VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, '{}'::jsonb, NOW())
        ON CONFLICT (tenant_id, project_id) DO UPDATE SET
            input_hash = EXCLUDED.input_hash, names = EXCLUDED.names, topics = EXCLUDED.topics,
            decided_by = EXCLUDED.decided_by, note = EXCLUDED.note,
            model_id = EXCLUDED.model_id, prompt_version = EXCLUDED.prompt_version,
            reports = CASE WHEN $10 THEN project_search_profiles.reports ELSE '{}'::jsonb END,
            created_at = NOW()
        "#,
    )
    .bind(tenant)
    .bind(project)
    .bind(&hash)
    .bind(json!(names))
    .bind(json!(topics))
    .bind(decided_by)
    .bind(&note)
    .bind(record.as_ref().map(|r| r.model_id.clone()))
    .bind(record.as_ref().map(|r| r.prompt_version.clone()))
    .bind(same_basis)
    .execute(pool)
    .await?;
    Ok(Profile {
        names,
        topics,
        hash,
        decided_by: decided_by.into(),
        note,
    })
}

/// Keep each tool's latest search outcome for the Projects screen. A tool
/// that was merely not due keeps its previous outcome.
pub async fn save_reports(
    pool: &PgPool,
    tenant: Uuid,
    project: Uuid,
    reports: &[crate::references::ReferenceReport],
) -> Result<(), sqlx::Error> {
    let mut merged = serde_json::Map::new();
    for r in reports
        .iter()
        .filter(|r| r.skipped.as_deref() != Some(crate::references::NOT_DUE))
    {
        let mut v = serde_json::to_value(r).unwrap_or(Value::Null);
        v["at"] = json!(chrono::Utc::now());
        merged.insert(r.provider.clone(), v);
    }
    if merged.is_empty() {
        return Ok(());
    }
    sqlx::query(
        "UPDATE project_search_profiles SET reports = reports || $3
          WHERE tenant_id = $1 AND project_id = $2",
    )
    .bind(tenant)
    .bind(project)
    .bind(Value::Object(merged))
    .execute(pool)
    .await?;
    Ok(())
}

/// Where an item lives, qualified by its tool: `confluence:ENG`, `jira:PAY`,
/// `slack:C1`, `github:acme/api`. Empty when the record does not say.
pub fn container_of(provider: &str, record: &Value) -> String {
    let s = |k: &str| record.get(k).and_then(|v| v.as_str()).unwrap_or("").trim();
    let (tool, key) = match (provider, s("kind")) {
        ("reference", _) => (s("provider"), s("container").to_string()),
        (_, "confluence_page") => ("confluence", s("space_key").to_uppercase()),
        (_, "jira_issue") => ("jira", s("project").to_uppercase()),
        (_, "slack_message") => ("slack", s("channel").to_string()),
        ("github", _) => ("github", s("repo").to_lowercase()),
        _ => (provider, String::new()),
    };
    if key.is_empty() {
        return String::new();
    }
    let key = match tool {
        "confluence" | "jira" => key.to_uppercase(),
        "github" => key.to_lowercase(),
        _ => key,
    };
    format!("{tool}:{key}")
}

/// A link's container in the same form as [`container_of`].
pub fn link_container(provider: &str, container: &str) -> String {
    let key = match provider {
        "confluence" | "jira" => container.to_uppercase(),
        "github" => container.to_lowercase(),
        _ => container.to_string(),
    };
    format!("{provider}:{key}")
}

/// Judging items while they are read, for one extraction pass.
#[derive(Debug, Clone, Default)]
pub struct Judge {
    pub name: String,
    pub description: String,
    pub basis: String,
    /// Confluence pages the owner linked directly.
    linked_pages: BTreeSet<String>,
    /// Jira issues the owner linked directly.
    linked_issues: BTreeSet<String>,
    /// Slack messages the owner linked directly: (channel, ts).
    linked_messages: BTreeSet<(String, String)>,
}

/// A Slack permalink's `p1712345678123456` as a message ts.
fn slack_ts(p: &str) -> Option<String> {
    let digits = p.strip_prefix('p')?;
    (digits.len() > 6 && digits.chars().all(|c| c.is_ascii_digit())).then(|| {
        format!(
            "{}.{}",
            &digits[..digits.len() - 6],
            &digits[digits.len() - 6..]
        )
    })
}

/// A Jira issue key in a link (`…/browse/PAY-12`, `…?selectedIssue=PAY-12`).
fn issue_key_in(url: &str) -> Option<String> {
    let after = url
        .split("/browse/")
        .nth(1)
        .or_else(|| url.split("selectedIssue=").nth(1))?;
    let key: String = after
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .collect();
    let (project, number) = key.split_once('-')?;
    (!project.is_empty() && !number.is_empty() && number.chars().all(|c| c.is_ascii_digit()))
        .then(|| key.to_uppercase())
}

impl Judge {
    /// Load what the owner linked directly, and re-open what was set aside
    /// against an older name or description.
    pub async fn load(pool: &PgPool, tenant: Uuid, project: Uuid) -> Result<Self, sqlx::Error> {
        let (name, description) = name_and_description(pool, tenant, project).await?;
        let basis = basis_hash(&name, &description);
        sqlx::query(
            r#"
            WITH gone AS (
                DELETE FROM item_relevance
                 WHERE tenant_id = $1 AND project_id = $2 AND verdict = 'not_relevant'
                   AND basis_hash <> $3
                   -- the owner's own decision stands whatever the description
                   AND decided_by <> 'owner'
                   -- what the agent set aside is about the project (archived,
                   -- superseded), whatever the description says
                   AND basis_hash <> 'agent'
             RETURNING source_id, item_ref
            )
            DELETE FROM revision_distillations d
             USING source_revisions r, gone g
             WHERE d.tenant_id = $1 AND d.project_id = $2
               AND r.tenant_id = $1 AND r.project_id = $2 AND d.revision_id = r.id
               AND r.source_id = g.source_id AND r.item_ref = g.item_ref
               AND d.status = 'skipped' AND d.reason LIKE $4
            "#,
        )
        .bind(tenant)
        .bind(project)
        .bind(&basis)
        .bind(format!("{SET_ASIDE}%"))
        .execute(pool)
        .await?;
        let links: Vec<(String, Option<String>, String, String)> = sqlx::query_as(
            "SELECT provider, page_id, url, container FROM project_links
              WHERE tenant_id = $1 AND project_id = $2",
        )
        .bind(tenant)
        .bind(project)
        .fetch_all(pool)
        .await?;
        let mut judge = Self {
            name,
            description,
            basis,
            ..Default::default()
        };
        for (provider, page, url, container) in links {
            match provider.as_str() {
                "confluence" => {
                    if let Some(p) = page.filter(|p| !p.trim().is_empty()) {
                        judge.linked_pages.insert(p.trim().to_string());
                    }
                }
                "jira" => {
                    if let Some(key) = page
                        .map(|p| p.trim().to_uppercase())
                        .filter(|p| p.contains('-'))
                        .or_else(|| issue_key_in(&url))
                    {
                        judge.linked_issues.insert(key);
                    }
                }
                "slack" => {
                    if let Some(ts) = page.as_deref().and_then(slack_ts) {
                        judge.linked_messages.insert((container, ts));
                    }
                }
                _ => {}
            }
        }
        Ok(judge)
    }

    /// Whether the owner put this item in the project themselves: an upload,
    /// a Confluence page they linked (or a page under it), a Jira issue
    /// they linked. Such items are never set aside.
    pub fn owner_item(&self, provider: &str, record: &Value) -> bool {
        if provider == "upload" {
            return true;
        }
        let s = |k: &str| record.get(k).and_then(|v| v.as_str()).unwrap_or("").trim();
        match s("kind") {
            "confluence_page" => {
                self.linked_pages.contains(s("id"))
                    || record
                        .get("ancestor_ids")
                        .and_then(|a| a.as_array())
                        .is_some_and(|a| {
                            a.iter()
                                .filter_map(|x| x.as_str())
                                .any(|x| self.linked_pages.contains(x))
                        })
            }
            "jira_issue" => self.linked_issues.contains(&s("key").to_uppercase()),
            // The message and the replies in its thread.
            "slack_message" => [s("ts"), s("thread_ts")].iter().any(|ts| {
                !ts.is_empty()
                    && self
                        .linked_messages
                        .contains(&(s("channel").to_string(), ts.to_string()))
            }),
            _ => false,
        }
    }

    /// Whether items of this provider are judged at all: uploads are the
    /// owner's own.
    pub fn judges(provider: &str) -> bool {
        provider != "upload"
    }
}

/// Verdict details recorded by [`record`].
pub struct VerdictInput<'a> {
    pub source: Uuid,
    pub item_ref: &'a str,
    pub container: &'a str,
    pub relevant: bool,
    pub reason: &'a str,
    pub decided_by: &'a str,
    pub revision: Uuid,
    pub basis: &'a str,
}

/// Record whether a source item is about the project.
pub async fn record(
    pool: &PgPool,
    scope: crate::ProjectScope,
    input: VerdictInput<'_>,
) -> Result<(), sqlx::Error> {
    let crate::ProjectScope { tenant, project } = scope;
    let VerdictInput {
        source,
        item_ref,
        container,
        relevant,
        reason,
        decided_by,
        revision,
        basis,
    } = input;
    sqlx::query(
        r#"
        INSERT INTO item_relevance (tenant_id, project_id, source_id, item_ref, container,
                                    verdict, reason, decided_by, revision_id, basis_hash,
                                    decided_at)
        VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, NOW())
        ON CONFLICT (tenant_id, project_id, source_id, item_ref) DO UPDATE SET
            container = EXCLUDED.container, verdict = EXCLUDED.verdict,
            reason = EXCLUDED.reason, decided_by = EXCLUDED.decided_by,
            revision_id = EXCLUDED.revision_id, basis_hash = EXCLUDED.basis_hash,
            decided_at = NOW()
        -- What the owner decided is not judged again.
        WHERE item_relevance.decided_by <> 'owner'
        "#,
    )
    .bind(tenant)
    .bind(project)
    .bind(source)
    .bind(item_ref)
    .bind(container)
    .bind(if relevant { "relevant" } else { "not_relevant" })
    .bind(reason)
    .bind(decided_by)
    .bind(revision)
    .bind(basis)
    .execute(pool)
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn containers_are_qualified_by_their_tool() {
        assert_eq!(
            container_of(
                "confluence",
                &json!({"kind": "confluence_page", "space_key": "eng"})
            ),
            "confluence:ENG"
        );
        assert_eq!(
            container_of("jira", &json!({"kind": "jira_issue", "project": "PAY"})),
            "jira:PAY"
        );
        assert_eq!(
            container_of("slack", &json!({"kind": "slack_message", "channel": "C1"})),
            "slack:C1"
        );
        assert_eq!(
            container_of("github", &json!({"kind": "commit", "repo": "Acme/API"})),
            "github:acme/api"
        );
        assert_eq!(
            container_of(
                "reference",
                &json!({"kind": "reference", "provider": "jira", "container": "sec"})
            ),
            "jira:SEC"
        );
        assert_eq!(container_of("upload", &json!({"kind": "upload"})), "");
        assert_eq!(link_container("github", "Acme/API"), "github:acme/api");
    }

    #[test]
    fn a_linked_issue_is_read_from_its_link() {
        assert_eq!(
            issue_key_in("https://acme.atlassian.net/browse/pay-12?x=1").as_deref(),
            Some("PAY-12")
        );
        assert_eq!(
            issue_key_in("https://acme.atlassian.net/jira/software/projects/PAY/boards/1?selectedIssue=PAY-7")
                .as_deref(),
            Some("PAY-7")
        );
        assert_eq!(
            issue_key_in("https://acme.atlassian.net/jira/projects/PAY"),
            None
        );
    }

    #[test]
    fn a_linked_slack_message_and_its_thread_are_the_owners() {
        assert_eq!(
            slack_ts("p1712345678123456").as_deref(),
            Some("1712345678.123456")
        );
        let mut judge = Judge::default();
        judge
            .linked_messages
            .insert(("C1".into(), "1712345678.123456".into()));
        let reply = json!({"kind": "slack_message", "channel": "C1", "ts": "1712345699.000100",
                           "thread_ts": "1712345678.123456"});
        assert!(judge.owner_item("slack", &reply));
        let other = json!({"kind": "slack_message", "channel": "C1", "ts": "1712345699.000100"});
        assert!(!judge.owner_item("slack", &other));
        assert!(judge.owner_item("upload", &json!({})));
    }

    #[test]
    fn terms_are_names_then_topics_at_most_six() {
        let p = Profile {
            names: vec!["a1a1".into(), "b2b2".into(), "c3c3".into(), "d4d4".into()],
            topics: vec!["e5e5".into(), "f6f6".into(), "g7g7".into()],
            ..Default::default()
        };
        assert_eq!(
            p.terms(),
            vec!["a1a1", "b2b2", "c3c3", "d4d4", "e5e5", "f6f6"]
        );
    }
}
