// SPDX-License-Identifier: Apache-2.0
//! Confluence observation types.
//!
//! The native version combines the page `version.number` with a content hash:
//! two different revisions that share a version number (or a page edited
//! without a version bump by an integration) cannot be collapsed, and
//! identical content stays idempotent. Hierarchy (ancestor chain) is recorded
//! verbatim as observed — a renamed ancestor keeps its id, and the chain is
//! never re-derived by title.

use chrono::{DateTime, Utc};
use korestra_connectors::Gap;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

pub const PROVIDER: &str = "confluence";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfluenceSpace {
    pub id: String,
    pub key: String,
    pub name: String,
    pub space_type: String,
    pub status: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PageComment {
    pub id: String,
    /// The author's display name (the account id when it cannot be looked up).
    pub author: Option<String>,
    pub created: Option<String>,
    /// Inert normalized body text.
    pub body_text: String,
    pub body_uncertain: bool,
    /// An inline comment (on a passage), not a footer comment.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub inline: bool,
    /// The passage an inline comment is on, as it read when commented.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selection: Option<String>,
    /// An inline comment's state: `open`, `resolved`, `reopened`, `dangling`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolution: Option<String>,
    /// The comment this one replies to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<String>,
}

/// One recorded update of a page:
/// who made it, when, why, and the text it left.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PageVersion {
    pub number: u64,
    /// Display name (the account id when it cannot be looked up).
    pub author: Option<String>,
    pub author_id: Option<String>,
    pub created_at: Option<String>,
    pub message: Option<String>,
    pub minor_edit: bool,
    /// Inert normalized text of the page at this version, when returned.
    pub body_text: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PageLabel {
    pub id: String,
    pub name: String,
    pub prefix: String,
}

/// One observed ancestor link in the page hierarchy (`parentId` + id chain).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AncestorLink {
    pub id: String,
    pub title: String,
}

/// One page as observed at a point in time.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ConfluencePage {
    pub id: String,
    pub space_id: String,
    pub space_key: Option<String>,
    pub title: String,
    /// Inert normalized body text (plain text; never HTML).
    pub body_text: String,
    pub body_uncertain: bool,
    pub status: String,
    pub version_number: u64,
    pub version_created_at: Option<String>,
    pub version_author: Option<String>,
    pub parent_id: Option<String>,
    pub parent_title: Option<String>,
    pub ancestor_ids: Vec<String>,
    pub comments: Vec<PageComment>,
    pub comment_total: u64,
    pub labels: Vec<PageLabel>,
    /// Updates since the last collection (all, up to a bound, on a first
    /// read), oldest first. Empty when history was not asked for.
    #[serde(default)]
    pub versions: Vec<PageVersion>,
    /// Restriction/ACL visibility as observed (`none`, `restricted`); the raw
    /// permitted users/groups are NOT fetched in this slice, so the snapshot
    /// is always incomplete (uncertainty stays visible).
    pub restriction_status: Option<String>,
    pub archived: bool,
    pub gaps: Vec<Gap>,
    /// SHA-256 over the canonical content of this observation.
    pub content_hash: String,
    /// `<version.number>` + content hash: edits stay distinct revisions.
    pub native_version: String,
}

/// Canonical content used for the observation hash. Excludes fetch-time
/// fields; includes comment/label identities so edits and removals change
/// the hash.
pub fn page_content_hash(
    title: &str,
    body_text: &str,
    status: &str,
    version_number: u64,
    parent_id: Option<&str>,
    comments: &[PageComment],
    labels: &[PageLabel],
) -> String {
    page_content_hash_by(
        title,
        body_text,
        status,
        version_number,
        parent_id,
        comments,
        labels,
        None,
    )
}

/// `page_content_hash` with who made the version:
/// a page recorded before its author
/// was known is recorded once more, with its author and version history.
/// Without an author the hash is exactly `page_content_hash`'s.
#[allow(clippy::too_many_arguments)]
pub fn page_content_hash_by(
    title: &str,
    body_text: &str,
    status: &str,
    version_number: u64,
    parent_id: Option<&str>,
    comments: &[PageComment],
    labels: &[PageLabel],
    version_author: Option<&str>,
) -> String {
    let mut canonical = serde_json::json!({
        "title": title,
        "body": body_text,
        "status": status,
        "version": version_number,
        "parent_id": parent_id,
        "comments": comments.iter().map(|c| serde_json::json!({
            "id": c.id, "created": c.created, "body": c.body_text, "author": c.author,
        })).collect::<Vec<_>>(),
        "labels": labels.iter().map(|l| l.name.clone()).collect::<Vec<_>>(),
    });
    if let Some(author) = version_author {
        canonical["version_author"] = Value::String(author.to_string());
    }
    let mut hasher = Sha256::new();
    hasher.update(canonical.to_string().as_bytes());
    hex::encode(hasher.finalize())
}

/// Build a native version from the page version number and the content hash.
pub fn native_version(version_number: u64, content_hash: &str) -> String {
    format!(
        "v{version_number}#{}",
        &content_hash[..content_hash.len().min(16)]
    )
}

pub fn parse_ts(s: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(s)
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

/// Gap for a page id that could not be fetched. An unavailable page is NEVER
/// a deletion: history is retained and the uncertainty is explicit.
pub fn unavailable_page_gap(page_id: &str, reason: &str) -> Gap {
    Gap::ListingIncomplete {
        scope: format!("page:{page_id}"),
        // The id is repeated in the reason so the gap stays traceable even
        // when a structured->error->gap roundtrip flattens the scope.
        reason: format!("page {page_id} no longer present or unreadable at source: {reason}"),
    }
}

/// Gap for hierarchy truncation (renamed/moved ancestor whose chain cannot be
/// resolved further is reported, never silently dropped).
pub fn hierarchy_gap(page_id: &str, reason: &str) -> Gap {
    Gap::ListingIncomplete {
        scope: format!("hierarchy:{page_id}"),
        reason: reason.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_collision_yields_distinct_native_versions() {
        let h1 = page_content_hash("A", "body A", "current", 2, None, &[], &[]);
        let h2 = page_content_hash("A", "body B", "current", 2, None, &[], &[]);
        assert_ne!(h1, h2);
        let v1 = native_version(2, &h1);
        let v2 = native_version(2, &h2);
        assert_ne!(
            v1, v2,
            "same version number, different content => different revision"
        );
    }

    #[test]
    fn version_bump_is_a_distinct_revision() {
        let h = page_content_hash("A", "b", "current", 1, None, &[], &[]);
        let h2 = page_content_hash("A", "b2", "current", 2, None, &[], &[]);
        assert_ne!(native_version(1, &h), native_version(2, &h2));
        assert!(native_version(3, &h).starts_with("v3#"));
    }

    /// who made a version is part of
    /// it, so a page first recorded without its author is recorded once more
    /// — with its author and its version history.
    #[test]
    fn who_made_a_version_is_part_of_it() {
        let a = page_content_hash_by("A", "b", "current", 3, None, &[], &[], None);
        let b = page_content_hash_by("A", "b", "current", 3, None, &[], &[], Some("Olive Owner"));
        assert_ne!(a, b);
        assert_eq!(
            b,
            page_content_hash_by("A", "b", "current", 3, None, &[], &[], Some("Olive Owner"))
        );
    }

    #[test]
    fn identical_content_is_idempotent() {
        let h1 = page_content_hash("A", "b", "current", 1, Some("1"), &[], &[]);
        let h2 = page_content_hash("A", "b", "current", 1, Some("1"), &[], &[]);
        assert_eq!(native_version(1, &h1), native_version(1, &h2));
    }

    #[test]
    fn unavailable_page_gap_is_explicit_not_deletion() {
        let gap = unavailable_page_gap("123", "HTTP 404");
        let rendered = format!("{gap:?}");
        assert!(rendered.contains("page:123"));
        assert!(rendered.contains("no longer present"));
        assert!(rendered.contains("404"));
    }
}
