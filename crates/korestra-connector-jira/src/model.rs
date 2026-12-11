// SPDX-License-Identifier: Apache-2.0
//! Jira observation types. Status/fields are recorded as deterministic
//! observations (never interpreted), and the native version combines the
//! source `updated` timestamp with a content hash so two different revisions
//! that share a timestamp cannot be collapsed into one claim.

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use korestra_connectors::Gap;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

pub const PROVIDER: &str = "jira";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JiraProject {
    pub id: String,
    pub key: String,
    pub name: String,
    /// Jira project style/type as reported (`next-gen`/`classic`, software type).
    pub style: Option<String>,
    pub simplified: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChangelogItem {
    pub field: String,
    pub from: Option<String>,
    pub to: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JiraChangelogEntry {
    pub id: String,
    pub created: Option<String>,
    pub author: Option<String>,
    pub items: Vec<ChangelogItem>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JiraComment {
    pub id: String,
    pub author: Option<String>,
    pub created: Option<String>,
    pub updated: Option<String>,
    /// Inert normalized body text (see `adf`).
    pub body_text: String,
    /// True when the body contained unknown/media nodes or was truncated.
    pub body_uncertain: bool,
}

/// One issue as observed at a point in time.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JiraIssue {
    pub key: String,
    pub project_key: String,
    pub summary: String,
    /// Inert normalized description text (plain text; never HTML).
    pub description_text: String,
    pub description_uncertain: bool,
    /// Status recorded verbatim as an observation, not an interpretation.
    pub status_name: String,
    pub status_category: Option<String>,
    pub issue_type: Option<String>,
    pub created: Option<String>,
    pub updated: String,
    pub reporter: Option<String>,
    pub assignee: Option<String>,
    pub labels: Vec<String>,
    pub components: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub custom_fields: BTreeMap<String, String>,
    pub comments: Vec<JiraComment>,
    pub comment_total: u64,
    pub changelog: Vec<JiraChangelogEntry>,
    /// True only when every changelog page was read.
    pub changelog_complete: bool,
    pub gaps: Vec<Gap>,
    /// SHA-256 over the canonical content of this observation.
    pub content_hash: String,
    /// `updated` + content hash: timestamp collisions cannot merge revisions.
    pub native_version: String,
}

/// Canonical content used for the observation hash. Excludes fields that are
/// not content (fetched-at time), and includes comment/changelog identities so
/// edits and deletions change the hash.
pub fn content_hash(
    summary: &str,
    description_text: &str,
    status_name: &str,
    issue_type: Option<&str>,
    updated: &str,
    comments: &[JiraComment],
    changelog: &[JiraChangelogEntry],
) -> String {
    content_hash_with_custom(
        summary,
        description_text,
        status_name,
        issue_type,
        updated,
        comments,
        changelog,
        &BTreeMap::new(),
    )
}

#[allow(clippy::too_many_arguments)]
pub fn content_hash_with_custom(
    summary: &str,
    description_text: &str,
    status_name: &str,
    issue_type: Option<&str>,
    updated: &str,
    comments: &[JiraComment],
    changelog: &[JiraChangelogEntry],
    custom_fields: &BTreeMap<String, String>,
) -> String {
    let mut canonical = serde_json::json!({
        "summary": summary,
        "description": description_text,
        "status": status_name,
        "issue_type": issue_type,
        "updated": updated,
        "comments": comments.iter().map(|c| serde_json::json!({
            "id": c.id, "updated": c.updated, "body": c.body_text,
            "author": c.author,
        })).collect::<Vec<_>>(),
        "changelog_ids": changelog.iter().map(|e| e.id.clone()).collect::<Vec<_>>(),
    });
    if !custom_fields.is_empty() {
        canonical["custom_fields"] = serde_json::json!(custom_fields);
    }
    let mut hasher = Sha256::new();
    hasher.update(canonical.to_string().as_bytes());
    hex::encode(hasher.finalize())
}

/// Build a native version from the source timestamp and the content hash.
pub fn native_version(updated: &str, content_hash: &str) -> String {
    format!("{updated}#{}", &content_hash[..content_hash.len().min(16)])
}

/// Comment identity diff between two observations.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct CommentDiff {
    pub added: Vec<String>,
    pub removed: Vec<String>,
}

/// Detect comments that disappeared between observations. Removals are
/// reported (never silently dropped) and are not treated as editorial approval
/// of anything.
pub fn diff_comments(previous: &[String], current: &[String]) -> CommentDiff {
    let cur: std::collections::HashSet<&str> = current.iter().map(|s| s.as_str()).collect();
    let prev: std::collections::HashSet<&str> = previous.iter().map(|s| s.as_str()).collect();
    let mut removed: Vec<String> = previous
        .iter()
        .filter(|id| !cur.contains(id.as_str()))
        .cloned()
        .collect();
    let mut added: Vec<String> = current
        .iter()
        .filter(|id| !prev.contains(id.as_str()))
        .cloned()
        .collect();
    removed.sort();
    added.sort();
    CommentDiff { added, removed }
}

/// Build the explicit gaps for comment removals (history is preserved; the
/// disappearance is uncertainty about the source, not a deletion we assert).
pub fn comment_removal_gaps(issue_key: &str, diff: &CommentDiff) -> Vec<Gap> {
    if diff.removed.is_empty() {
        return vec![];
    }
    vec![Gap::ListingIncomplete {
        scope: format!("comments:{issue_key}"),
        reason: format!(
            "{} comment(s) no longer present at source (ids: {}); prior revisions retained",
            diff.removed.len(),
            diff.removed.join(",")
        ),
    }]
}

pub fn parse_ts(s: &str) -> Option<DateTime<Utc>> {
    // Jira writes `+0530`, not RFC 3339's `+05:30`.
    DateTime::parse_from_rfc3339(s)
        .or_else(|_| DateTime::parse_from_str(s, "%Y-%m-%dT%H:%M:%S%.f%z"))
        .ok()
        .map(|d| d.with_timezone(&Utc))
}

/// Extract a display-safe author label (accountId preferred, never fabricated).
pub fn author_label(v: &Value) -> Option<String> {
    v.get("displayName")
        .and_then(|d| d.as_str())
        .map(String::from)
        .or_else(|| {
            v.get("accountId")
                .and_then(|a| a.as_str())
                .map(String::from)
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timestamp_collision_yields_distinct_native_versions() {
        let h1 = content_hash(
            "A",
            "body A",
            "To Do",
            Some("Task"),
            "2026-01-01T00:00:00Z",
            &[],
            &[],
        );
        let h2 = content_hash(
            "A",
            "body B",
            "To Do",
            Some("Task"),
            "2026-01-01T00:00:00Z",
            &[],
            &[],
        );
        assert_ne!(h1, h2);
        let v1 = native_version("2026-01-01T00:00:00Z", &h1);
        let v2 = native_version("2026-01-01T00:00:00Z", &h2);
        assert_ne!(
            v1, v2,
            "same timestamp, different content => different revision"
        );
    }

    #[test]
    fn identical_content_is_idempotent() {
        let h1 = content_hash("A", "b", "To Do", Some("Task"), "t", &[], &[]);
        let h2 = content_hash("A", "b", "To Do", Some("Task"), "t", &[], &[]);
        assert_eq!(native_version("t", &h1), native_version("t", &h2));
    }

    #[test]
    fn deleted_comment_is_reported_not_silently_dropped() {
        let diff = diff_comments(
            &["1".into(), "2".into(), "3".into()],
            &["1".into(), "3".into()],
        );
        assert_eq!(diff.removed, vec!["2".to_string()]);
        assert!(diff.added.is_empty());
        let gaps = comment_removal_gaps("PLAT-1", &diff);
        assert_eq!(gaps.len(), 1);
        assert!(format!("{:?}", gaps[0]).contains("no longer present"));
    }
}
