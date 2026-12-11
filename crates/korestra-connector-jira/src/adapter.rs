// SPDX-License-Identifier: Apache-2.0
//! Jira adapter implementing the `SourceConnector` contract.
//!
//! Read-only. Status/fields are deterministic observations; the native version
//! combines the source `updated` timestamp with a content hash so timestamp
//! collisions cannot merge revisions. Changelog pagination that cannot be
//! completed is an explicit gap, never a silent partial history.

use std::collections::BTreeMap;

use async_trait::async_trait;
use chrono::Utc;
use korestra_connectors::capability::{CapabilityManifest, ConnectorFeatures, PaginationPolicy};
use korestra_connectors::{
    AclSnapshot, AclVisibility, ChangeCursor, ChangePage, ConnectorError, DiscoveredSource, Gap,
    NormalizedItem, ProviderIdentity, ProviderItemStamp, ReconcileReport, SourceConnector,
};
use korestra_domain::TenantId;
use serde_json::Value;

use crate::adf::adf_to_text;
use crate::client::{encode_path_segment, JiraClient, JiraError};
use crate::model::{
    author_label, comment_removal_gaps, content_hash_with_custom, diff_comments, native_version,
    JiraComment, JiraIssue, JiraProject, PROVIDER,
};

pub const MAX_ISSUES_PER_PROJECT: usize = 500;
pub const PAGE_SIZE: usize = 50;
pub const MAX_CHANGELOG_PAGES: usize = 20;

#[derive(Debug, Clone)]
pub struct JiraConnectorConfig {
    /// Project keys to observe. Empty = discover all visible projects.
    pub project_keys: Vec<String>,
    pub max_issues_per_project: usize,
}

impl JiraConnectorConfig {
    pub fn new(project_keys: Vec<String>) -> Self {
        Self {
            project_keys,
            max_issues_per_project: MAX_ISSUES_PER_PROJECT,
        }
    }
}

pub struct JiraConnector<T: HttpTransportAlias> {
    client: JiraClient<T>,
    tenant_id: TenantId,
    config: JiraConnectorConfig,
    capabilities: CapabilityManifest,
}

// Re-export alias so the trait bound reads clearly.
use korestra_connector_http::HttpTransport as HttpTransportAlias;

impl<T: HttpTransportAlias> JiraConnector<T> {
    pub fn new(client: JiraClient<T>, tenant_id: TenantId, config: JiraConnectorConfig) -> Self {
        Self {
            client,
            tenant_id,
            config,
            capabilities: CapabilityManifest {
                manifest_version: 1,
                provider: PROVIDER.into(),
                features: ConnectorFeatures {
                    revisions: true,
                    deltas: true,
                    deletes: true,
                    acls: true,
                },
                pagination: PaginationPolicy {
                    kind: "offset".into(),
                    max_page_size: PAGE_SIZE as u32,
                },
                limitations: vec![
                    "read-only: no issue edits, comments, transitions or links created".into(),
                    "changelog is only complete when every page was read; otherwise a gap is emitted".into(),
                    "comment deletion has no provider API; removals are reported as gaps, history retained".into(),
                    "status is recorded as observed (name/category), never interpreted as progress".into(),
                    "rich text is normalized to inert plain text; unknown/media nodes are labeled".into(),
                ],
            },
        }
    }

    pub fn client(&self) -> &JiraClient<T> {
        &self.client
    }

    pub fn config(&self) -> &JiraConnectorConfig {
        &self.config
    }

    fn identity(&self, issue_key: &str, part: &str) -> ProviderIdentity {
        ProviderIdentity::new(self.tenant_id, PROVIDER, &format!("jira:{part}"), issue_key)
    }

    /// List visible projects (bounded, paginated).
    pub async fn list_projects(&self) -> Result<Vec<JiraProject>, ConnectorError> {
        let mut out = Vec::new();
        let mut start_at = 0usize;
        loop {
            let path =
                format!("/rest/api/3/project/search?startAt={start_at}&maxResults={PAGE_SIZE}");
            let body = self
                .client
                .get(&path)
                .await
                .map_err(|e| map_jira_error("list_projects", e))?;
            let values = body
                .get("values")
                .and_then(|v| v.as_array())
                .ok_or_else(|| ConnectorError::Transport("list_projects: missing values".into()))?;
            for p in values {
                out.push(JiraProject {
                    id: p
                        .get("id")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string(),
                    key: p
                        .get("key")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string(),
                    name: p
                        .get("name")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string(),
                    style: p.get("style").and_then(|v| v.as_str()).map(String::from),
                    simplified: p
                        .get("simplified")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false),
                });
            }
            let total = body.get("total").and_then(|t| t.as_u64()).unwrap_or(0) as usize;
            start_at += values.len();
            if values.is_empty() || start_at >= total {
                break;
            }
        }
        Ok(out)
    }

    /// Fetch and normalize one issue, including comments, custom fields and changelog.
    /// `previous_comment_ids` enables deleted-comment detection.
    pub async fn observe_issue(
        &self,
        key: &str,
        previous_comment_ids: Option<&[String]>,
    ) -> Result<JiraIssue, ConnectorError> {
        let path = format!(
            "/rest/api/3/issue/{}?expand=names",
            encode_path_segment(key),
        );
        let body = self
            .client
            .get(&path)
            .await
            .map_err(|e| map_jira_error("observe_issue", e))?;
        let f = body.get("fields").cloned().unwrap_or(Value::Null);
        let custom_fields = extract_custom_fields(&f, body.get("names"));
        let project_key = body
            .get("fields")
            .and_then(|f| f.get("project"))
            .and_then(|p| p.get("key"))
            .and_then(|k| k.as_str())
            .map(String::from)
            .or_else(|| key.split('-').next().map(String::from))
            .unwrap_or_default();

        let description = f.get("description").cloned().unwrap_or(Value::Null);
        let adf = adf_to_text(&description);

        // Comments (bounded by the provider page in `fields.comment`).
        let comment_block = f.get("comment").cloned().unwrap_or(Value::Null);
        let comment_total = comment_block
            .get("total")
            .and_then(|t| t.as_u64())
            .unwrap_or(0);
        let mut comments = Vec::new();
        if let Some(arr) = comment_block.get("comments").and_then(|c| c.as_array()) {
            for c in arr {
                let body_text = adf_to_text(&c.get("body").cloned().unwrap_or(Value::Null));
                comments.push(JiraComment {
                    id: c
                        .get("id")
                        .and_then(|i| i.as_str())
                        .unwrap_or("")
                        .to_string(),
                    author: c.get("author").and_then(author_label),
                    created: c.get("created").and_then(|v| v.as_str()).map(String::from),
                    updated: c.get("updated").and_then(|v| v.as_str()).map(String::from),
                    body_text: body_text.text.clone(),
                    body_uncertain: body_text.is_uncertain(),
                });
            }
        }

        // Changelog: paginated; incomplete pagination is an explicit gap.
        let mut changelog = Vec::new();
        let mut changelog_complete = false;
        let mut gaps: Vec<Gap> = Vec::new();
        let mut start_at = 0usize;
        let mut pages = 0usize;
        loop {
            pages += 1;
            if pages > MAX_CHANGELOG_PAGES {
                gaps.push(Gap::Truncated {
                    scope: format!("changelog:{key}"),
                    reason: format!(
                        "changelog exceeds {MAX_CHANGELOG_PAGES} pages; history partial"
                    ),
                });
                break;
            }
            let cl_path = format!(
                "/rest/api/3/issue/{}/changelog?startAt={start_at}&maxResults={PAGE_SIZE}",
                encode_path_segment(key)
            );
            let cl = match self.client.get(&cl_path).await {
                Ok(v) => v,
                Err(e) => {
                    gaps.push(Gap::ListingIncomplete {
                        scope: format!("changelog:{key}"),
                        reason: format!("changelog page {start_at} unreadable: {e}"),
                    });
                    break;
                }
            };
            if let Some(values) = cl.get("values").and_then(|v| v.as_array()) {
                for entry in values {
                    changelog.push(parse_changelog_entry(entry));
                }
                let total = cl.get("total").and_then(|t| t.as_u64()).unwrap_or(0) as usize;
                start_at += values.len();
                if values.is_empty() {
                    changelog_complete = true;
                    break;
                }
                if start_at >= total {
                    changelog_complete = true;
                    break;
                }
            } else {
                gaps.push(Gap::ListingIncomplete {
                    scope: format!("changelog:{key}"),
                    reason: "changelog response had no values".into(),
                });
                break;
            }
        }
        if !changelog_complete
            && !gaps
                .iter()
                .any(|g| format!("{g:?}").contains(&format!("changelog:{key}")))
        {
            gaps.push(Gap::ListingIncomplete {
                scope: format!("changelog:{key}"),
                reason: "changelog pagination did not complete".into(),
            });
        }

        if comment_total as usize > comments.len() {
            gaps.push(Gap::ListingIncomplete {
                scope: format!("comments:{key}"),
                reason: format!(
                    "{} of {} comments returned in this page",
                    comments.len(),
                    comment_total
                ),
            });
        }
        if adf.is_uncertain() {
            gaps.push(Gap::ListingIncomplete {
                scope: format!("description:{key}"),
                reason: format!(
                    "description contains {} unknown node type(s), {} media node(s)",
                    adf.unknown_nodes.len(),
                    adf.media_count
                ),
            });
        }
        if let Some(previous) = previous_comment_ids {
            let current: Vec<String> = comments.iter().map(|c| c.id.clone()).collect();
            gaps.extend(comment_removal_gaps(
                key,
                &diff_comments(previous, &current),
            ));
        }

        let updated = f
            .get("updated")
            .and_then(|u| u.as_str())
            .unwrap_or("")
            .to_string();
        let summary = f
            .get("summary")
            .and_then(|s| s.as_str())
            .unwrap_or("")
            .to_string();
        let status_name = f
            .get("status")
            .and_then(|s| s.get("name"))
            .and_then(|n| n.as_str())
            .unwrap_or("unknown")
            .to_string();
        let status_category = f
            .get("status")
            .and_then(|s| s.get("statusCategory"))
            .and_then(|c| c.get("name"))
            .and_then(|n| n.as_str())
            .map(String::from);
        let issue_type = f
            .get("issuetype")
            .and_then(|t| t.get("name"))
            .and_then(|n| n.as_str())
            .map(String::from);
        let labels = string_array(&f, "labels");
        let components = f
            .get("components")
            .and_then(|c| c.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|c| c.get("name").and_then(|n| n.as_str()).map(String::from))
                    .collect()
            })
            .unwrap_or_default();

        let hash = content_hash_with_custom(
            &summary,
            &adf.text,
            &status_name,
            issue_type.as_deref(),
            &updated,
            &comments,
            &changelog,
            &custom_fields,
        );
        let description_uncertain = adf.is_uncertain();
        Ok(JiraIssue {
            key: key.to_string(),
            project_key,
            summary,
            description_text: adf.text,
            description_uncertain,
            status_name,
            status_category,
            issue_type,
            created: f.get("created").and_then(|v| v.as_str()).map(String::from),
            updated: updated.clone(),
            reporter: f.get("reporter").and_then(author_label),
            assignee: f.get("assignee").and_then(author_label),
            labels,
            components,
            custom_fields,
            comments,
            comment_total,
            changelog,
            changelog_complete,
            gaps,
            content_hash: hash.clone(),
            native_version: native_version(&updated, &hash),
        })
    }

    /// Search issues using the current Jira Cloud search API
    /// (`/rest/api/3/search/jql`, token pagination). The legacy
    /// `/rest/api/3/search` endpoint returns 410 Gone on current tenants.
    pub async fn search_issues(
        &self,
        project_key: &str,
        updated_after: Option<&str>,
        max_issues: usize,
    ) -> Result<(Vec<JiraIssue>, Vec<Gap>), ConnectorError> {
        let mut jql = format!("project = \"{project_key}\"");
        if let Some(watermark) = updated_after {
            // JQL compares minutes in the reading user's time zone; Jira
            // renders `updated` in that zone, so its wall-clock minute is the
            // right literal. `>=` re-reads the boundary minute (idempotent);
            // an ISO timestamp here matches nothing at all.
            jql.push_str(&format!(" AND updated >= \"{}\"", jql_minute(watermark)));
        }
        jql.push_str(" ORDER BY updated ASC");
        let mut keys: Vec<String> = Vec::new();
        let mut gaps = Vec::new();
        let mut next_token: Option<String> = None;
        loop {
            let mut path = format!(
                "/rest/api/3/search/jql?jql={}&maxResults={PAGE_SIZE}&fields=summary,updated",
                encode_path_segment(&jql)
            );
            if let Some(token) = &next_token {
                path.push_str(&format!("&nextPageToken={}", encode_path_segment(token)));
            }
            let body = self
                .client
                .get(&path)
                .await
                .map_err(|e| map_jira_error("search_issues", e))?;
            let Some(issues) = body.get("issues").and_then(|i| i.as_array()) else {
                gaps.push(Gap::ListingIncomplete {
                    scope: format!("issues:{project_key}"),
                    reason: "search returned no issues array".into(),
                });
                break;
            };
            for i in issues {
                if let Some(k) = i.get("key").and_then(|k| k.as_str()) {
                    keys.push(k.to_string());
                }
            }
            let is_last = body
                .get("isLast")
                .and_then(|b| b.as_bool())
                .unwrap_or(false);
            let token = body
                .get("nextPageToken")
                .and_then(|t| t.as_str())
                .map(String::from);
            if keys.len() >= max_issues {
                if !is_last && token.is_some() {
                    // Issues come oldest-update first, so the newest one read
                    // is exactly where the next chunk starts.
                    gaps.push(Gap::Deferred {
                        scope: format!("issues:{project_key}"),
                        reason: format!(
                            "read {max_issues} issues this run; the next run continues"
                        ),
                    });
                }
                break;
            }
            if issues.is_empty() || is_last || token.is_none() {
                break;
            }
            next_token = token;
        }
        let mut observations = Vec::with_capacity(keys.len());
        for key in keys {
            match self.observe_issue(&key, None).await {
                Ok(issue) => observations.push(issue),
                // One issue this account may not read (issue security, moved
                // meanwhile) says nothing about the others: recorded, and the
                // project goes on. A transport failure is still retried.
                Err(ConnectorError::AccessDenied(reason)) => gaps.push(Gap::Truncated {
                    scope: format!("issue:{key}"),
                    reason: format!("not readable with this account: {reason}"),
                }),
                Err(e) => gaps.push(Gap::from(e)),
            }
        }
        Ok((observations, gaps))
    }
}

/// A Jira `updated` value (`2026-09-11T20:01:40.495+0530`) as the JQL
/// literal for its minute (`2026/09/11 20:01`), in the zone Jira rendered it
/// in — the reading user's zone, which is also how JQL reads a literal.
pub fn jql_minute(updated: &str) -> String {
    let t = updated.trim();
    if t.len() >= 16
        && t.is_char_boundary(10)
        && t.is_char_boundary(11)
        && t.is_char_boundary(16)
        && t.as_bytes().get(10) == Some(&b'T')
    {
        return format!("{} {}", t[..10].replace('-', "/"), &t[11..16]);
    }
    // Already a JQL literal (or something else): passed through, quoted by
    // the caller.
    t.replace('"', "")
}

/// The first instant of the minute after `updated`'s minute, in the same
/// rendering (used when a whole chunk shares one minute).
fn next_minute(updated: &str) -> String {
    let t = updated.trim();
    if let Ok(dt) = chrono::DateTime::parse_from_str(t, "%Y-%m-%dT%H:%M:%S%.f%z") {
        let start = dt
            - chrono::Duration::seconds(dt.timestamp() % 60)
            - chrono::Duration::nanoseconds(dt.timestamp_subsec_nanos() as i64);
        return (start + chrono::Duration::minutes(1))
            .format("%Y-%m-%dT%H:%M:%S%.3f%z")
            .to_string();
    }
    t.to_string()
}

fn string_array(fields: &Value, name: &str) -> Vec<String> {
    fields
        .get(name)
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default()
}

/// Extract non-empty `customfield_*` values using human-readable field names
/// from Jira's `expand=names` map when present.
fn extract_custom_fields(fields: &Value, names: Option<&Value>) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let Some(map) = fields.as_object() else {
        return out;
    };
    let names_map = names.and_then(|n| n.as_object());
    let mut pairs: Vec<(&String, &Value)> = map
        .iter()
        .filter(|(k, _)| k.starts_with("customfield_"))
        .collect();
    pairs.sort_by_key(|(a, _)| *a);
    for (field_id, val) in pairs {
        let display_name = names_map
            .and_then(|m| m.get(field_id))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(field_id.as_str());
        if matches!(display_name, "Rank" | "Development") {
            continue;
        }
        let Some(rendered) = format_custom_value(val) else {
            continue;
        };
        if rendered.starts_with("{summary={") {
            continue;
        }
        let key = if out.contains_key(display_name) {
            format!("{display_name} ({field_id})")
        } else {
            display_name.to_string()
        };
        out.insert(key, rendered);
    }
    out
}

fn format_custom_value(val: &Value) -> Option<String> {
    match val {
        Value::Null => None,
        Value::Bool(b) => Some(b.to_string()),
        Value::Number(n) => Some(n.to_string()),
        Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            }
        }
        Value::Array(arr) => {
            let parts: Vec<String> = arr.iter().filter_map(format_custom_value).collect();
            if parts.is_empty() {
                None
            } else if parts.iter().any(|p| p.contains('\n')) {
                Some(parts.join("\n"))
            } else {
                Some(parts.join(", "))
            }
        }
        Value::Object(obj) => {
            // Jira Cloud rich-text fields use Atlassian Document Format (ADF).
            if obj.get("type").and_then(|t| t.as_str()) == Some("doc")
                && obj.get("content").is_some()
            {
                let text = adf_to_text(val).text;
                let trimmed = text.trim();
                return if trimmed.is_empty() {
                    None
                } else {
                    Some(trimmed.to_string())
                };
            }
            // Skip opaque Jira SLA timer blobs.
            if obj.contains_key("ongoingCycle") || obj.contains_key("completedCycles") {
                return None;
            }
            // Single-select, radio, or cascading select option.
            if let Some(v) = obj.get("value").and_then(|v| v.as_str()).map(str::trim) {
                if !v.is_empty() {
                    if let Some(child) = obj
                        .get("child")
                        .and_then(|c| c.get("value"))
                        .and_then(|c| c.as_str())
                        .map(str::trim)
                        .filter(|c| !c.is_empty())
                    {
                        return Some(format!("{v} - {child}"));
                    }
                    return Some(v.to_string());
                }
            }
            // User picker.
            if let Some(who) = author_label(val) {
                if !who.trim().is_empty() {
                    return Some(who);
                }
            }
            // Sprint, version, group, priority, asset, linked issue, etc.
            for k in ["name", "title", "label", "text", "key"] {
                if let Some(s) = obj.get(k).and_then(|v| v.as_str()).map(str::trim) {
                    if !s.is_empty() {
                        return Some(s.to_string());
                    }
                }
            }
            None
        }
    }
}

fn parse_changelog_entry(entry: &Value) -> crate::model::JiraChangelogEntry {
    crate::model::JiraChangelogEntry {
        id: entry
            .get("id")
            .and_then(|i| i.as_str())
            .unwrap_or("")
            .to_string(),
        created: entry
            .get("created")
            .and_then(|c| c.as_str())
            .map(String::from),
        author: entry.get("author").and_then(author_label),
        items: entry
            .get("items")
            .and_then(|i| i.as_array())
            .map(|arr| {
                arr.iter()
                    .map(|item| crate::model::ChangelogItem {
                        field: item
                            .get("field")
                            .and_then(|f| f.as_str())
                            .unwrap_or("")
                            .to_string(),
                        from: item
                            .get("fromString")
                            .and_then(|f| f.as_str())
                            .map(String::from),
                        to: item
                            .get("toString")
                            .and_then(|t| t.as_str())
                            .map(String::from),
                    })
                    .collect()
            })
            .unwrap_or_default(),
    }
}

fn map_jira_error(context: &str, e: JiraError) -> ConnectorError {
    match e {
        JiraError::NotFound => ConnectorError::AccessDenied(format!("{context}: not found")),
        JiraError::Denied(m) => ConnectorError::AccessDenied(format!("{context}: {m}")),
        JiraError::RateLimited { retry_after } => ConnectorError::Transport(format!(
            "{context}: rate limited{}",
            retry_after
                .map(|r| format!(" (retry after {r}s)"))
                .unwrap_or_default()
        )),
        JiraError::Transport(m) => ConnectorError::Transport(format!("{context}: {m}")),
        JiraError::Unexpected(s) => ConnectorError::Transport(format!("{context}: status {s}")),
        JiraError::BadRequest(m) => ConnectorError::Transport(format!("{context}: {m}")),
        JiraError::MissingField(f) => ConnectorError::Transport(format!("{context}: missing {f}")),
    }
}

/// Convert an observation into a connector item with a pinned revision.
pub fn issue_to_item(
    issue: &JiraIssue,
    identity: ProviderIdentity,
    observed_time: chrono::DateTime<Utc>,
) -> NormalizedItem {
    let content = serde_json::json!({
        "kind": "jira_issue",
        "key": issue.key,
        "project": issue.project_key,
        "summary": issue.summary,
        "description_text": issue.description_text,
        "status": { "name": issue.status_name, "category": issue.status_category },
        "issue_type": issue.issue_type,
        // Who and when, for the references:
        // fetched before, never written. Not part of the issue's identity.
        "created": issue.created,
        "reporter": issue.reporter,
        "assignee": issue.assignee,
        "labels": issue.labels,
        "components": issue.components,
        "custom_fields": issue.custom_fields,
        "updated": issue.updated,
        "comments": issue.comments,
        "comment_total": issue.comment_total,
        "changelog": issue.changelog,
        "changelog_complete": issue.changelog_complete,
        "content_hash": issue.content_hash,
    });
    NormalizedItem {
        identity,
        native_version: issue.native_version.clone(),
        content_hash: NormalizedItem::content_hash_of(&content),
        event_time: crate::model::parse_ts(&issue.updated),
        observed_time,
        deleted: false,
        title: Some(format!("{} {}", issue.key, issue.summary)),
        acl: AclSnapshot {
            visibility: AclVisibility::Private,
            allowed: vec![],
            incomplete: true,
        },
        gaps: issue.gaps.clone(),
        evidence_url: None,
        content,
    }
}

#[async_trait]
impl<T: HttpTransportAlias + 'static> SourceConnector for JiraConnector<T> {
    fn capabilities(&self) -> &CapabilityManifest {
        &self.capabilities
    }

    async fn discover(&self) -> Result<Vec<DiscoveredSource>, ConnectorError> {
        let projects = self.list_projects().await?;
        Ok(projects
            .into_iter()
            .map(|p| DiscoveredSource {
                provider: PROVIDER.into(),
                account: format!("jira:{}", p.key),
                name: p.name,
                enumeration_uncertain: false,
            })
            .collect())
    }

    async fn bootstrap(&self) -> Result<(Vec<NormalizedItem>, Vec<Gap>), ConnectorError> {
        let observed = Utc::now();
        let projects = if self.config.project_keys.is_empty() {
            self.list_projects().await?
        } else {
            self.config
                .project_keys
                .iter()
                .map(|k| JiraProject {
                    id: String::new(),
                    key: k.clone(),
                    name: k.clone(),
                    style: None,
                    simplified: false,
                })
                .collect()
        };
        let mut items = Vec::new();
        let mut gaps = Vec::new();
        for project in projects {
            let (issues, project_gaps) = self
                .search_issues(&project.key, None, self.config.max_issues_per_project)
                .await?;
            gaps.extend(project_gaps);
            for issue in issues {
                let identity = self.identity(&issue.key, &project.key);
                // An issue's own gaps (a partial changelog) stay on the item:
                // they describe that issue, not what else the project holds.
                items.push(issue_to_item(&issue, identity, observed));
            }
        }
        Ok((items, gaps))
    }

    /// Derive the native `{project_key: updated_watermark}` cursor from the
    /// bootstrap observations, matching the format `changes` decodes.
    fn bootstrap_cursor(&self, items: &[NormalizedItem]) -> Option<ChangeCursor> {
        let mut watermark: BTreeMap<String, String> = BTreeMap::new();
        for item in items {
            let (Some(project), Some(updated)) = (
                item.content.get("project").and_then(|v| v.as_str()),
                item.content.get("updated").and_then(|v| v.as_str()),
            ) else {
                continue;
            };
            watermark
                .entry(project.to_string())
                .and_modify(|current| {
                    if updated > current.as_str() {
                        *current = updated.to_string();
                    }
                })
                .or_insert_with(|| updated.to_string());
        }
        if watermark.is_empty() {
            return None;
        }
        ChangeCursor::from_opaque(&serde_json::to_string(&watermark).ok()?).ok()
    }

    async fn changes(&self, cursor: Option<&ChangeCursor>) -> Result<ChangePage, ConnectorError> {
        let Some(cursor) = cursor else {
            return Ok(ChangePage {
                items: vec![],
                cursor: None,
                gaps: vec![Gap::CursorUnavailable {
                    scope: "jira:changes".into(),
                    reason: "no change cursor recorded; run bootstrap before incremental import"
                        .into(),
                }],
                complete: false,
            });
        };
        let watermark: BTreeMap<String, String> =
            serde_json::from_str(cursor.as_opaque()).map_err(|_| ConnectorError::InvalidCursor)?;
        let observed = Utc::now();
        let mut items = Vec::new();
        let mut gaps = Vec::new();
        let mut next = watermark.clone();
        let keys: Vec<String> = if self.config.project_keys.is_empty() {
            watermark.keys().cloned().collect()
        } else {
            self.config.project_keys.clone()
        };
        for project_key in keys {
            let since = watermark.get(&project_key).cloned();
            let (issues, project_gaps) = self
                .search_issues(
                    &project_key,
                    since.as_deref(),
                    self.config.max_issues_per_project,
                )
                .await?;
            let deferred = project_gaps
                .iter()
                .any(|g| matches!(g, Gap::Deferred { .. }));
            gaps.extend(project_gaps);
            for issue in issues {
                if let Some(current) = next.get(&project_key) {
                    if issue.updated <= *current && issue.updated > String::new() {
                        // Guard against out-of-order timestamps: never move the
                        // watermark backwards, and still emit the revision.
                    } else {
                        next.insert(project_key.clone(), issue.updated.clone());
                    }
                } else {
                    next.insert(project_key.clone(), issue.updated.clone());
                }
                let identity = self.identity(&issue.key, &project_key);
                items.push(issue_to_item(&issue, identity, observed));
            }
            // A whole chunk updated within the minute it started from cannot
            // move the watermark (JQL has minute precision), and would be
            // re-read forever. Say so and move on to the next minute.
            if deferred {
                let started = since.as_deref().map(jql_minute);
                let reached = next.get(&project_key).map(|w| jql_minute(w));
                if started.is_some() && started == reached {
                    gaps.retain(|g| {
                        !(matches!(g, Gap::Deferred { scope, .. } if scope == &format!("issues:{project_key}")))
                    });
                    gaps.push(Gap::Truncated {
                        scope: format!("issues:{project_key}"),
                        reason: format!(
                            "more than {} issues were updated within the minute {}; the rest of that minute is skipped",
                            self.config.max_issues_per_project,
                            started.unwrap_or_default()
                        ),
                    });
                    if let Some(w) = next.get(&project_key).cloned() {
                        next.insert(project_key.clone(), next_minute(&w));
                    }
                }
            }
        }
        let cursor =
            ChangeCursor::from_opaque(&serde_json::to_string(&next).unwrap_or_default()).ok();
        Ok(ChangePage {
            items,
            cursor,
            gaps,
            complete: true,
        })
    }

    async fn reconcile(
        &self,
        known: &[ProviderItemStamp],
    ) -> Result<ReconcileReport, ConnectorError> {
        let mut report = ReconcileReport::default();
        let current = self.bootstrap().await?;
        let current_by_key: BTreeMap<String, &NormalizedItem> = current
            .0
            .iter()
            .filter_map(|i| {
                i.content
                    .get("key")
                    .and_then(|k| k.as_str())
                    .map(|k| (k.to_string(), i))
            })
            .collect();
        report.gaps.extend(current.1);
        for stamp in known {
            if stamp.identity.provider != PROVIDER {
                continue;
            }
            match current_by_key.get(&stamp.identity.native_id) {
                Some(item) => {
                    if item.native_version != stamp.native_version {
                        report.items_upserted.push((*item).clone());
                    }
                }
                None => {
                    // Only conclude a deletion from a complete listing.
                    let complete = !report
                        .gaps
                        .iter()
                        .any(|g| format!("{g:?}").contains("issues:"));
                    if complete && self.capabilities.features.deletes {
                        report.items_deleted.push(stamp.identity.clone());
                    }
                }
            }
        }
        Ok(report)
    }
}

#[cfg(test)]
mod watermark_tests {
    use super::*;

    #[test]
    fn a_jira_timestamp_becomes_its_jql_minute_in_the_zone_it_was_written_in() {
        assert_eq!(
            jql_minute("2026-09-11T20:01:40.495+0530"),
            "2026/09/11 20:01"
        );
        assert_eq!(jql_minute("2026/09/11 20:01"), "2026/09/11 20:01");
    }

    #[test]
    fn the_next_minute_keeps_the_zone_and_moves_the_jql_minute() {
        let next = next_minute("2026-09-11T20:59:40.495+0530");
        assert_eq!(next, "2026-09-11T21:00:00.000+0530");
        assert_eq!(jql_minute(&next), "2026/09/11 21:00");
    }
}
