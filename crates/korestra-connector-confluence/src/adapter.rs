// SPDX-License-Identifier: Apache-2.0
//! Confluence adapter implementing the `SourceConnector` contract.
//!
//! Read-only. Page versions are deterministic observations; the native version
//! combines `version.number` with a content hash so edits (even without a
//! version bump) stay distinct revisions and identical content stays
//! idempotent. Pagination that cannot be completed is an explicit gap, never
//! a silent partial listing — and a missing page is never a deletion.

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

use crate::client::{encode_path_segment, ConfluenceClient, ConfluenceError};
use crate::model::{
    author_label, hierarchy_gap, native_version, page_content_hash_by, parse_ts,
    unavailable_page_gap, AncestorLink, ConfluencePage, ConfluenceSpace, PageComment, PageLabel,
    PageVersion, PROVIDER,
};

/// Wrap an explicit gap so it can surface on the `Err` path of a structured
/// result (the caller converts it back with `Gap::from(err)`; see `observe_space`).
fn gap_error(gap: Gap) -> ConnectorError {
    ConnectorError::ListingIncomplete(match gap {
        Gap::ListingIncomplete { reason, .. } => reason,
        other => format!("{other:?}"),
    })
}

use crate::storage::{mention_ids, name_mentions, storage_body_to_text};

pub const MAX_PAGES_PER_SPACE: usize = 500;
pub const PAGE_SIZE: usize = 50;
/// Bounded ancestor-chain walk when the provider omits `ancestors`.
pub const MAX_ANCESTOR_HOPS: usize = 20;

#[derive(Debug, Clone)]
pub struct ConfluenceConnectorConfig {
    /// Space keys to observe. Empty = discover all visible spaces.
    pub space_keys: Vec<String>,
    /// Cross-space boundary: when set, pages observed under a different space
    /// than the configured target are never attributed to it (no namespace
    /// mixing), mirroring the Slack team-boundary rule.
    pub expected_space_keys: Vec<String>,
    pub max_pages_per_space: usize,
}

impl ConfluenceConnectorConfig {
    pub fn new(space_keys: Vec<String>) -> Self {
        Self {
            space_keys,
            expected_space_keys: vec![],
            max_pages_per_space: MAX_PAGES_PER_SPACE,
        }
    }
}

pub struct ConfluenceConnector<T: HttpTransportAlias> {
    client: ConfluenceClient<T>,
    tenant_id: TenantId,
    config: ConfluenceConnectorConfig,
    capabilities: CapabilityManifest,
    /// The listing-based watermark the last `bootstrap` reached per space,
    /// handed to `bootstrap_cursor` (which only sees items).
    pending_cursor: std::sync::Mutex<Option<BTreeMap<String, String>>>,
    /// Display names by account id, looked up once per connector.
    names: std::sync::Mutex<BTreeMap<String, String>>,
}

/// Page versions read per page per collection; older ones are reported as a
/// gap.
pub const MAX_VERSIONS_PER_PAGE: usize = 100;

/// A page as the space listing shows it: enough to decide whether to read it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PageSummary {
    pub id: String,
    pub title: String,
    /// When the current version was created, as the LISTING says. Watermarks
    /// come from here, never from a later page read, so an edit made while a
    /// run is reading is never skipped.
    pub version_at: Option<String>,
}

// Re-export alias so the trait bound reads clearly.
use korestra_connector_http::HttpTransport as HttpTransportAlias;

impl<T: HttpTransportAlias> ConfluenceConnector<T> {
    pub fn new(
        client: ConfluenceClient<T>,
        tenant_id: TenantId,
        config: ConfluenceConnectorConfig,
    ) -> Self {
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
                    // Polling has no deletion tombstones: an unavailable page is
                    // an explicit gap (archive/permission/404 are all just
                    // absence), never an asserted deletion.
                    deletes: false,
                    acls: true,
                },
                pagination: PaginationPolicy {
                    kind: "offset".into(),
                    max_page_size: PAGE_SIZE as u32,
                },
                limitations: vec![
                    concat!("read-only: no pages, comments or labels are created, edited or removed by ", korestra_domain::product!()).into(),
                    "page bodies are storage-format XHTML normalized to inert plain text; unknown macros are labeled, never rendered".into(),
                    "pagination truncation (page cap reached before the last page) is an explicit gap; reconciliation never deletes from an incomplete view".into(),
                    "unavailable pages (404/denied/archived-hidden) are explicit gaps with prior revisions retained; never deletions".into(),
                    "restriction snapshots record the restriction status only; permitted users/groups are not expanded (incomplete ACL snapshot)".into(),
                    "hierarchy is observed via ancestor ids (renamed ancestors keep their ids); when the API omits the ancestor chain it is resolved by walking parent ids upward, never re-derived from recorded titles".into(),
                    "space boundary is enforced: pages observed under a different space than configured are reported as gaps, never attributed cross-space".into(),
                    "pages are read oldest-modified first in chunks; a large space arrives over the following runs, and later runs read only pages modified since".into(),
                ],
            },
            pending_cursor: std::sync::Mutex::new(None),
            names: std::sync::Mutex::new(BTreeMap::new()),
        }
    }

    /// `text` with each person mention written as `@<name>`: storage holds only
    /// the account id, which a table cell of owners showed as nothing.
    pub async fn name_people(&self, text: &str) -> String {
        let ids = mention_ids(text);
        if ids.is_empty() {
            return text.to_string();
        }
        let mut names = std::collections::BTreeMap::new();
        for id in ids {
            if let Some(n) = self.person(&Value::String(id.clone())).await {
                names.insert(id, n);
            }
        }
        name_mentions(text, &names)
    }

    /// A person as people know them: the display name for an account id,
    /// looked up once (`/wiki/rest/api/user`); the id itself when the lookup
    /// fails, so an author is never dropped or invented.
    pub async fn person(&self, account: &Value) -> Option<String> {
        if let Some(name) = author_label(account).filter(|_| account.is_object()) {
            return Some(name);
        }
        let id = account.as_str()?.trim().to_string();
        if id.is_empty() {
            return None;
        }
        if let Some(n) = self.names.lock().ok().and_then(|m| m.get(&id).cloned()) {
            return Some(n);
        }
        let path = format!("/wiki/rest/api/user?accountId={}", encode_path_segment(&id));
        let name = match self.client.get(&path).await {
            Ok(u) => ["displayName", "publicName"]
                .iter()
                .find_map(|k| u.get(*k).and_then(|v| v.as_str()))
                .map(|n| n.trim().to_string())
                .filter(|n| !n.is_empty())
                .unwrap_or_else(|| id.clone()),
            Err(_) => id.clone(),
        };
        if let Ok(mut m) = self.names.lock() {
            m.insert(id, name.clone());
        }
        Some(name)
    }

    /// One page with its updates since `since` (every update up to
    /// `MAX_VERSIONS_PER_PAGE` when `None`): who made each, when, its message
    /// and the text it left.
    pub async fn observe_page_with_history(
        &self,
        page_id: &str,
        space_key_hint: Option<&str>,
        previous_comment_ids: Option<&[String]>,
        since: Option<&str>,
    ) -> Result<ConfluencePage, ConnectorError> {
        let mut page = self
            .observe_page(page_id, space_key_hint, previous_comment_ids)
            .await?;
        let (versions, gaps) = self.page_versions(page_id, since).await;
        page.versions = versions;
        page.gaps.extend(gaps);
        Ok(page)
    }

    async fn page_versions(
        &self,
        page_id: &str,
        since: Option<&str>,
    ) -> (Vec<PageVersion>, Vec<Gap>) {
        let mut out: Vec<PageVersion> = Vec::new();
        let mut gaps = Vec::new();
        let mut cursor: Option<String> = None;
        let since_t = since.and_then(parse_ts);
        'pages: loop {
            let mut path = format!(
                "/wiki/api/v2/pages/{}/versions?body-format=storage&limit={PAGE_SIZE}&sort=-modified-date",
                encode_path_segment(page_id)
            );
            if let Some(c) = &cursor {
                path.push_str(&format!("&cursor={}", encode_path_segment(c)));
            }
            let body = match self.client.get(&path).await {
                Ok(b) => b,
                // No history endpoint for this page: the observed version stands.
                Err(ConfluenceError::NotFound) => break,
                Err(e) => {
                    gaps.push(Gap::Truncated {
                        scope: format!("versions:{page_id}"),
                        reason: format!("version history unreadable: {e:?}"),
                    });
                    break;
                }
            };
            let results = body
                .get("results")
                .and_then(|r| r.as_array())
                .cloned()
                .unwrap_or_default();
            for v in &results {
                let created_at = v
                    .get("createdAt")
                    .and_then(|t| t.as_str())
                    .map(String::from);
                if let (Some(since), Some(at)) = (since_t, created_at.as_deref().and_then(parse_ts))
                {
                    if at <= since {
                        break 'pages;
                    }
                }
                if out.len() >= MAX_VERSIONS_PER_PAGE {
                    gaps.push(Gap::Truncated {
                        scope: format!("versions:{page_id}"),
                        reason: format!(
                            "more than {MAX_VERSIONS_PER_PAGE} updates since the last read; \
                             older ones were not recorded"
                        ),
                    });
                    break 'pages;
                }
                let author_id = v.get("authorId").and_then(|a| a.as_str()).map(String::from);
                let author = match v.get("authorId") {
                    Some(a) => self.person(a).await,
                    None => None,
                };
                let storage = v
                    .get("page")
                    .and_then(|p| p.get("body"))
                    .or_else(|| v.get("body"))
                    .filter(|b| b.get("storage").is_some())
                    .map(storage_body_to_text);
                let storage_text = match &storage {
                    Some(t) => Some(self.name_people(&t.text).await),
                    None => None,
                };
                out.push(PageVersion {
                    number: v.get("number").and_then(|n| n.as_u64()).unwrap_or(0),
                    author,
                    author_id,
                    created_at,
                    message: v
                        .get("message")
                        .and_then(|m| m.as_str())
                        .map(str::trim)
                        .filter(|m| !m.is_empty())
                        .map(String::from),
                    minor_edit: v
                        .get("minorEdit")
                        .and_then(|m| m.as_bool())
                        .unwrap_or(false),
                    body_text: storage_text,
                });
            }
            cursor = body
                .get("_links")
                .and_then(|l| l.get("next"))
                .and_then(|n| n.as_str())
                .and_then(extract_cursor);
            if cursor.is_none() || results.is_empty() {
                break;
            }
        }
        out.sort_by_key(|v| v.number);
        (out, gaps)
    }

    pub fn client(&self) -> &ConfluenceClient<T> {
        &self.client
    }

    pub fn config(&self) -> &ConfluenceConnectorConfig {
        &self.config
    }

    /// Identity namespace: `confluence:<space_key>` account, native id page id.
    /// Space keys are case-insensitive per Confluence convention.
    pub fn identity(&self, space_key: &str, page_id: &str) -> ProviderIdentity {
        ProviderIdentity::new(
            self.tenant_id,
            PROVIDER,
            &format!("confluence:{}", space_key.to_uppercase()),
            page_id,
        )
    }

    /// List visible spaces (bounded, cursor pagination). The first request
    /// carries NO cursor param (the live v2 Cursor type rejects "0");
    /// subsequent requests echo the opaque cursor from `_links.next`.
    pub async fn list_spaces(&self) -> Result<Vec<ConfluenceSpace>, ConnectorError> {
        const MAX_SPACE_PAGES: usize = 200;
        let mut out = Vec::new();
        let mut next_cursor: Option<String> = None;
        for _ in 0..MAX_SPACE_PAGES {
            let path = match &next_cursor {
                Some(c) => format!(
                    "/wiki/api/v2/spaces?limit={PAGE_SIZE}&cursor={}",
                    encode_path_segment(c)
                ),
                None => format!("/wiki/api/v2/spaces?limit={PAGE_SIZE}"),
            };
            let body = self
                .client
                .get(&path)
                .await
                .map_err(|e| map_error("list_spaces", e))?;
            let values = body
                .get("results")
                .and_then(|v| v.as_array())
                .ok_or_else(|| ConnectorError::Transport("list_spaces: missing results".into()))?;
            for s in values {
                out.push(ConfluenceSpace {
                    id: s
                        .get("id")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string(),
                    key: s
                        .get("key")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string(),
                    name: s
                        .get("name")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string(),
                    space_type: s
                        .get("type")
                        .and_then(|v| v.as_str())
                        .unwrap_or("global")
                        .to_string(),
                    status: s
                        .get("status")
                        .and_then(|v| v.as_str())
                        .unwrap_or("current")
                        .to_string(),
                });
            }
            // v2 pagination is cursor-based; a missing or repeated `next` link ends it.
            let prev_cursor = next_cursor;
            next_cursor = body
                .get("_links")
                .and_then(|l| l.get("next"))
                .and_then(|n| n.as_str())
                .and_then(extract_cursor);
            if values.is_empty() || next_cursor.is_none() || next_cursor == prev_cursor {
                break;
            }
        }
        Ok(out)
    }

    /// List page ids/titles in one space (bounded). Truncation is an explicit
    /// gap attached to the returned vec.
    pub async fn list_page_summaries(
        &self,
        space_id: &str,
        space_key: &str,
    ) -> Result<(Vec<(String, String)>, Vec<Gap>), ConnectorError> {
        let mut out = Vec::new();
        let mut gaps = Vec::new();
        let mut next_cursor: Option<String> = None;
        loop {
            let path = format!(
                "/wiki/api/v2/pages?space-id={}&limit={PAGE_SIZE}{}",
                encode_path_segment(space_id),
                match &next_cursor {
                    Some(c) => format!("&cursor={}", encode_path_segment(c)),
                    None => String::new(),
                }
            );
            let body = self
                .client
                .get(&path)
                .await
                .map_err(|e| map_error("list_page_summaries", e))?;
            let values = body
                .get("results")
                .and_then(|v| v.as_array())
                .ok_or_else(|| {
                    ConnectorError::Transport("list_page_summaries: missing results".into())
                })?;
            for p in values {
                let id = p
                    .get("id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let title = p
                    .get("title")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                // Cross-space boundary: never attribute a page observed under a
                // foreign space id to the configured space.
                if let Some(observed_space) = p.get("spaceId").and_then(|v| v.as_str()) {
                    if observed_space != space_id {
                        gaps.push(Gap::ListingIncomplete {
                            scope: format!("space:{space_key}"),
                            reason: format!(
                                "page {id} observed under space {observed_space}, not {space_id}; skipped"
                            ),
                        });
                        continue;
                    }
                }
                out.push((id, title));
            }
            next_cursor = body
                .get("_links")
                .and_then(|l| l.get("next"))
                .and_then(|n| n.as_str())
                .and_then(extract_cursor);
            let next = next_cursor.is_some();
            if values.is_empty() || out.len() >= self.config.max_pages_per_space {
                // Cap reached: only an explicit gap if the listing was not
                // actually exhausted. `next` is the honest signal; when the
                // provider stopped without `next`, the listing is complete.
                if out.len() >= self.config.max_pages_per_space && next {
                    gaps.push(Gap::ListingIncomplete {
                        scope: format!("space:{space_key}"),
                        reason: format!(
                            "page cap {} reached before the last page; partial",
                            self.config.max_pages_per_space
                        ),
                    });
                }
                break;
            }
            if !next {
                break;
            }
        }
        Ok((out, gaps))
    }

    /// One comment as the v2 API returns it: its text, author and time
    /// (nested under `version`, or on top in older shapes), and for an
    /// inline comment the passage it is on and whether it was resolved.
    async fn page_comment(&self, c: &Value, inline: bool, parent: Option<&str>) -> PageComment {
        let body_value = c.get("body").cloned().unwrap_or(Value::Null);
        let mut st = storage_body_to_text(&body_value);
        st.text = self.name_people(&st.text).await;
        let text = |v: Option<&Value>| v.and_then(|v| v.as_str()).map(String::from);
        let created = text(c.get("createdAt"))
            .or_else(|| text(c.get("version").and_then(|v| v.get("createdAt"))));
        let author_ref = c
            .get("authorId")
            .or_else(|| c.get("version").and_then(|v| v.get("authorId")))
            .cloned();
        let author = match &author_ref {
            Some(a) => self.person(a).await,
            None => None,
        };
        PageComment {
            id: text(c.get("id")).unwrap_or_default(),
            author,
            created,
            body_text: st.text.clone(),
            body_uncertain: st.is_uncertain(),
            inline,
            selection: text(
                c.get("properties")
                    .and_then(|p| p.get("inlineOriginalSelection")),
            )
            .filter(|s| !s.trim().is_empty()),
            resolution: text(c.get("resolutionStatus")),
            parent_id: parent
                .map(String::from)
                .or_else(|| text(c.get("parentCommentId"))),
        }
    }

    /// Fetch and normalize one page, including comments, labels, hierarchy and
    /// restriction status. `previous_comment_ids` enables removed-comment gaps.
    pub async fn observe_page(
        &self,
        page_id: &str,
        space_key_hint: Option<&str>,
        previous_comment_ids: Option<&[String]>,
    ) -> Result<ConfluencePage, ConnectorError> {
        let path = format!(
            "/wiki/api/v2/pages/{}?body-format=storage",
            encode_path_segment(page_id)
        );
        let body = match self.client.get(&path).await {
            Ok(b) => b,
            Err(ConfluenceError::NotFound) => {
                // Unavailable page: explicit gap (never a deletion).
                return Err(gap_error(unavailable_page_gap(page_id, "HTTP 404")));
            }
            Err(ConfluenceError::Denied(m)) => {
                return Err(gap_error(unavailable_page_gap(
                    page_id,
                    &format!("denied: {m}"),
                )));
            }
            Err(e) => return Err(map_error("observe_page", e)),
        };
        let space_id = body
            .get("spaceId")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let title = body
            .get("title")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let status = body
            .get("status")
            .and_then(|v| v.as_str())
            .unwrap_or("current")
            .to_string();
        let archived = status == "archived";

        let version = body.get("version").cloned().unwrap_or(Value::Null);
        let version_number = version.get("number").and_then(|v| v.as_u64()).unwrap_or(0);
        let version_created_at = version
            .get("createdAt")
            .and_then(|v| v.as_str())
            .map(String::from);
        let version_author = match version.get("authorId") {
            Some(a) => self.person(a).await,
            None => None,
        };

        let mut body_text = storage_body_to_text(body.get("body").unwrap_or(&Value::Null));
        body_text.text = self.name_people(&body_text.text).await;

        // Hierarchy: ancestor chain as observed (ids stable across renames).
        let mut ancestors: Vec<AncestorLink> = Vec::new();
        if let Some(list) = body.get("ancestors").and_then(|a| a.as_array()) {
            for a in list {
                ancestors.push(AncestorLink {
                    id: a
                        .get("id")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string(),
                    title: a
                        .get("title")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string(),
                });
            }
        }
        let parent_id = body
            .get("parentId")
            .and_then(|v| v.as_str())
            .map(String::from)
            .or_else(|| ancestors.last().map(|a| a.id.clone()));
        let mut parent_title = ancestors.last().map(|a| a.title.clone());

        let mut gaps: Vec<Gap> = Vec::new();
        // The live v2 page GET omits `ancestors` (only the fixture shape
        // carries it); when the chain is absent, resolve it by walking parent
        // ids upward — bounded and cycle-guarded. Titles/ids stay observed at
        // source, never re-derived from anything recorded elsewhere.
        if parent_title.is_none() {
            if let Some(pid) = parent_id.clone() {
                let mut walked: Vec<AncestorLink> = Vec::new();
                let mut seen: Vec<String> = vec![page_id.to_string()];
                let mut cursor: Option<String> = Some(pid);
                let mut chain_truncated: Option<String> = None;
                while let Some(cur) = cursor {
                    if walked.len() >= MAX_ANCESTOR_HOPS {
                        chain_truncated = Some(format!(
                            "ancestor chain exceeds {MAX_ANCESTOR_HOPS} hops; truncated at {cur}"
                        ));
                        break;
                    }
                    let p_path = format!("/wiki/api/v2/pages/{}", encode_path_segment(&cur));
                    match self.client.get(&p_path).await {
                        Ok(pb) => {
                            let next = pb
                                .get("parentId")
                                .and_then(|v| v.as_str())
                                .filter(|n| !n.is_empty() && !seen.iter().any(|s| s == n))
                                .map(String::from);
                            walked.push(AncestorLink {
                                id: cur.clone(),
                                title: pb
                                    .get("title")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("")
                                    .to_string(),
                            });
                            seen.push(cur);
                            cursor = next;
                        }
                        Err(e) => {
                            chain_truncated = Some(format!("ancestor {cur} unreadable: {e:?}"));
                            break;
                        }
                    }
                }
                if !walked.is_empty() {
                    // Nearest ancestor last to match the recorded chain shape.
                    ancestors = walked.into_iter().rev().collect();
                    parent_title = ancestors.last().map(|a| a.title.clone());
                    if let Some(reason) = chain_truncated {
                        gaps.push(hierarchy_gap(page_id, &reason));
                    }
                }
            }
        }

        // Comments: the page's own footer and inline comments, with their
        // text (`body-format=storage`), one bounded page each (a gap if the
        // provider has more). The site-wide `/footer-comments?page-id=` list
        // ignores `page-id` and returns no bodies (verified live),
        // so it is not used.
        let mut comments = Vec::new();
        let mut comment_total = 0u64;
        for (kind, inline) in [("footer-comments", false), ("inline-comments", true)] {
            // Up to COMMENT_PAGES pages of each kind, following `_links.next`.
            let first = format!(
                "/wiki/api/v2/pages/{}/{kind}?body-format=storage&limit={PAGE_SIZE}",
                encode_path_segment(page_id)
            );
            let mut path = first.clone();
            let mut got = 0u64;
            let mut pages = 0;
            loop {
                match self.client.get(&path).await {
                    Ok(cb) => {
                        pages += 1;
                        for c in cb
                            .get("results")
                            .and_then(|r| r.as_array())
                            .into_iter()
                            .flatten()
                        {
                            comments.push(self.page_comment(c, inline, None).await);
                            got += 1;
                        }
                        let next = cb
                            .get("_links")
                            .and_then(|l| l.get("next"))
                            .and_then(|n| n.as_str())
                            .and_then(extract_cursor)
                            .map(|c| percent_decode(&c));
                        if let Some(cursor) = next {
                            if pages < COMMENT_PAGES {
                                path = format!("{first}&cursor={}", encode_path_segment(&cursor));
                                continue;
                            }
                            gaps.push(Gap::ListingIncomplete {
                                scope: format!("comments:{page_id}"),
                                reason: format!(
                                    "{kind} exceed {} read; partial",
                                    COMMENT_PAGES * PAGE_SIZE
                                ),
                            });
                            comment_total += got;
                            break;
                        }
                        let total = cb
                            .get("meta")
                            .and_then(|m| m.get("total"))
                            .and_then(|t| t.as_u64())
                            .unwrap_or(got)
                            .max(got);
                        comment_total += total;
                        if total > got {
                            gaps.push(Gap::ListingIncomplete {
                                scope: format!("comments:{page_id}"),
                                reason: format!("{got} of {total} {kind} returned"),
                            });
                        }
                        break;
                    }
                    Err(ConfluenceError::NotFound) => break, // none
                    Err(ConfluenceError::Denied(m)) => {
                        gaps.push(Gap::ListingIncomplete {
                            scope: format!("comments:{page_id}"),
                            reason: format!("{kind} unreadable: denied: {m}"),
                        });
                        break;
                    }
                    Err(e) => return Err(map_error("observe_page:comments", e)),
                }
            }
        }
        // Replies — where a discussion is often settled — one page each, for
        // the first REPLY_LOOKUPS comments.
        let parents: Vec<(String, bool)> = comments
            .iter()
            .filter(|c| !c.id.is_empty())
            .take(REPLY_LOOKUPS)
            .map(|c| (c.id.clone(), c.inline))
            .collect();
        for (parent, inline) in parents {
            let kind = if inline {
                "inline-comments"
            } else {
                "footer-comments"
            };
            let r_path = format!(
                "/wiki/api/v2/{kind}/{}/children?body-format=storage&limit={PAGE_SIZE}",
                encode_path_segment(&parent)
            );
            match self.client.get(&r_path).await {
                Ok(rb) => {
                    for c in rb
                        .get("results")
                        .and_then(|r| r.as_array())
                        .into_iter()
                        .flatten()
                    {
                        let reply = self.page_comment(c, inline, Some(&parent)).await;
                        if !comments.iter().any(|x| x.id == reply.id) {
                            comment_total += 1;
                            comments.push(reply);
                        }
                    }
                    if rb
                        .get("_links")
                        .and_then(|l| l.get("next"))
                        .and_then(|n| n.as_str())
                        .is_some()
                    {
                        gaps.push(Gap::ListingIncomplete {
                            scope: format!("comments:{page_id}"),
                            reason: format!("replies to comment {parent} exceed one page; partial"),
                        });
                    }
                }
                Err(ConfluenceError::NotFound) => {}
                Err(ConfluenceError::Denied(m)) => gaps.push(Gap::ListingIncomplete {
                    scope: format!("comments:{page_id}"),
                    reason: format!("replies to comment {parent} unreadable: denied: {m}"),
                }),
                Err(e) => return Err(map_error("observe_page:comment replies", e)),
            }
        }
        if let Some(previous) = previous_comment_ids {
            let current: Vec<String> = comments.iter().map(|c| c.id.clone()).collect();
            let removed: Vec<String> = previous
                .iter()
                .filter(|id| !current.contains(id))
                .cloned()
                .collect();
            if !removed.is_empty() {
                gaps.push(Gap::ListingIncomplete {
                    scope: format!("comments:{page_id}"),
                    reason: format!(
                        "{} comment(s) no longer present at source (ids: {}); prior revisions retained",
                        removed.len(),
                        removed.join(",")
                    ),
                });
            }
        }

        // Labels (single bounded page).
        let mut labels = Vec::new();
        let l_path = format!(
            "/wiki/api/v2/pages/{}/labels?limit={PAGE_SIZE}",
            encode_path_segment(page_id)
        );
        match self.client.get(&l_path).await {
            Ok(lb) => {
                if let Some(arr) = lb.get("results").and_then(|r| r.as_array()) {
                    for l in arr {
                        labels.push(PageLabel {
                            id: l
                                .get("id")
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                                .to_string(),
                            name: l
                                .get("name")
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                                .to_string(),
                            prefix: l
                                .get("prefix")
                                .and_then(|v| v.as_str())
                                .unwrap_or("global")
                                .to_string(),
                        });
                    }
                }
                if lb
                    .get("_links")
                    .and_then(|l| l.get("next"))
                    .and_then(|n| n.as_str())
                    .is_some()
                {
                    gaps.push(Gap::ListingIncomplete {
                        scope: format!("labels:{page_id}"),
                        reason: "labels exceed one page; partial".into(),
                    });
                }
            }
            Err(ConfluenceError::NotFound) => { /* zero labels */ }
            Err(ConfluenceError::Denied(m)) => {
                gaps.push(Gap::ListingIncomplete {
                    scope: format!("labels:{page_id}"),
                    reason: format!("labels unreadable: denied: {m}"),
                });
            }
            Err(e) => return Err(map_error("observe_page:labels", e)),
        }

        // Restrictions: v1 single-page check. A page with restrictions set has
        // a non-empty `results` array; empty results or 404 means `none`.
        let restriction_status: Option<String>;
        let r_path = format!(
            "/wiki/rest/api/content/{}/restriction/byoperation",
            encode_path_segment(page_id)
        );
        match self.client.get(&r_path).await {
            Ok(rb) => {
                let has = rb
                    .get("results")
                    .and_then(|r| r.as_array())
                    .map(|a| !a.is_empty())
                    .unwrap_or(false);
                restriction_status = Some(if has {
                    "restricted".to_string()
                } else {
                    "none".to_string()
                });
            }
            Err(ConfluenceError::NotFound | ConfluenceError::Denied(_)) => {
                // Restrictions unreadable: keep uncertainty visible.
                restriction_status = Some("unknown".to_string());
                gaps.push(Gap::AclPartial {
                    scope: format!("page:{page_id}"),
                    reason: "restriction check unreadable; ACL snapshot incomplete".into(),
                });
            }
            Err(e) => return Err(map_error("observe_page:restrictions", e)),
        }

        // Body uncertainty and hierarchy truncation become explicit gaps.
        if body_text.is_uncertain() {
            // CONTENT uncertainty, not an incomplete listing: the page was
            // read in full, some of its markup was not interpretable, and no
            // retry will change that. Reporting it as a listing gap stalled
            // every collection job for this source.
            gaps.push(Gap::ContentUncertain {
                scope: format!("body:{page_id}"),
                reason: if body_text.truncated {
                    format!(
                        "body exceeded the node budget; {} unknown node type(s) seen",
                        body_text.unknown_nodes.len()
                    )
                } else {
                    format!(
                        "body contains {} unrecognized node type(s): {}",
                        body_text.unknown_nodes.len(),
                        body_text.unknown_nodes.join(", ")
                    )
                },
            });
        }
        if ancestors.is_empty() && parent_id.is_some() {
            gaps.push(hierarchy_gap(
                page_id,
                "ancestor chain unresolved (parent id present, chain empty)",
            ));
        }

        let hash = page_content_hash_by(
            &title,
            &body_text.text,
            &status,
            version_number,
            parent_id.as_deref(),
            &comments,
            &labels,
            version_author.as_deref(),
        );
        Ok(ConfluencePage {
            id: page_id.to_string(),
            space_id: space_id.clone(),
            space_key: space_key_hint.map(String::from),
            title,
            body_text: body_text.text.clone(),
            body_uncertain: body_text.is_uncertain(),
            status,
            version_number,
            version_created_at,
            version_author,
            parent_id,
            parent_title,
            ancestor_ids: ancestors.iter().map(|a| a.id.clone()).collect(),
            comments,
            comment_total,
            labels,
            versions: Vec::new(),
            restriction_status,
            archived,
            gaps,
            content_hash: hash.clone(),
            native_version: native_version(version_number, &hash),
        })
    }

    /// Bounded observation of one space: every page id, then full page reads.
    /// Every page of a space, oldest-modified first, with the version date
    /// the listing shows. Listing is metadata (250 per request), so it is read
    /// to the end; only pages are read in chunks.
    pub async fn list_pages_by_modified(
        &self,
        space_id: &str,
        space_key: &str,
    ) -> Result<(Vec<PageSummary>, Vec<Gap>), ConnectorError> {
        let mut out = Vec::new();
        let mut gaps = Vec::new();
        let mut next_cursor: Option<String> = None;
        for request in 1.. {
            if request > 400 {
                gaps.push(Gap::Truncated {
                    scope: format!("space:{space_key}"),
                    reason: format!("space listing has more than 400 pages of results; the first {} pages are used", out.len()),
                });
                break;
            }
            let path = format!(
                "/wiki/api/v2/pages?space-id={}&limit={PAGE_SIZE}&sort=modified-date{}",
                encode_path_segment(space_id),
                match &next_cursor {
                    Some(c) => format!("&cursor={}", encode_path_segment(c)),
                    None => String::new(),
                }
            );
            let body = self
                .client
                .get(&path)
                .await
                .map_err(|e| map_error("list_pages", e))?;
            let values = body
                .get("results")
                .and_then(|v| v.as_array())
                .ok_or_else(|| ConnectorError::Transport("list_pages: missing results".into()))?;
            for p in values {
                let s = |k: &str| p.get(k).and_then(|v| v.as_str()).unwrap_or("").to_string();
                let id = s("id");
                // Cross-space boundary: never attribute a page observed under a
                // foreign space id to the configured space.
                if let Some(observed_space) = p.get("spaceId").and_then(|v| v.as_str()) {
                    if observed_space != space_id {
                        gaps.push(Gap::Truncated {
                            scope: format!("space:{space_key}"),
                            reason: format!(
                                "page {id} observed under space {observed_space}, not {space_id}; skipped"
                            ),
                        });
                        continue;
                    }
                }
                out.push(PageSummary {
                    id,
                    title: s("title"),
                    version_at: p
                        .get("version")
                        .and_then(|v| v.get("createdAt"))
                        .and_then(|v| v.as_str())
                        .map(String::from),
                });
            }
            next_cursor = body
                .get("_links")
                .and_then(|l| l.get("next"))
                .and_then(|n| n.as_str())
                .and_then(extract_cursor);
            if values.is_empty() || next_cursor.is_none() {
                break;
            }
        }
        Ok((out, gaps))
    }

    /// One chunk of a space: the pages modified after `since` (all when
    /// `None`), oldest first, at most `max_pages_per_space` — extended so no
    /// page sharing the last one's timestamp is left behind. Returns the items,
    /// gaps, and the listing watermark reached.
    pub async fn read_space(
        &self,
        space_id: &str,
        space_key: &str,
        since: Option<&str>,
    ) -> Result<(Vec<NormalizedItem>, Vec<Gap>, Option<String>), ConnectorError> {
        let observed = Utc::now();
        let (summaries, mut gaps) = self.list_pages_by_modified(space_id, space_key).await?;
        let mut due: Vec<PageSummary> = summaries
            .into_iter()
            .filter(|p| match (&p.version_at, since) {
                (Some(at), Some(since)) => at.as_str() > since,
                // Undated: cannot prove it is unchanged; read it (idempotent).
                _ => true,
            })
            .collect();
        let max = self.config.max_pages_per_space.max(1);
        let mut deferred = false;
        if due.len() > max {
            let boundary = due[max - 1].version_at.clone();
            let mut end = max;
            while end < due.len() && due[end].version_at == boundary && boundary.is_some() {
                end += 1;
            }
            deferred = end < due.len();
            due.truncate(end);
        }
        let mut items = Vec::new();
        let mut watermark = since.map(String::from);
        let mut unread: Vec<String> = Vec::new();
        for summary in &due {
            if let Some(at) = &summary.version_at {
                if watermark.as_deref().is_none_or(|w| at.as_str() > w) {
                    watermark = Some(at.clone());
                }
            }
            match self
                .observe_page_with_history(&summary.id, Some(space_key), None, since)
                .await
            {
                // A page's own gaps (a partial comment list) stay on the item:
                // they describe that page, not what else the space holds.
                Ok(page) => {
                    let identity = self.identity(space_key, &page.id);
                    items.push(page_to_item(&page, identity, observed));
                }
                // Unavailable page: explicit gap, never a deletion — and not a
                // reason to hold the rest of the space back.
                Err(ConnectorError::Transport(reason)) => {
                    return Err(ConnectorError::Transport(reason));
                }
                Err(e) => {
                    let gap = match Gap::from(e) {
                        Gap::ListingIncomplete { scope, reason } => {
                            Gap::Truncated { scope, reason }
                        }
                        other => other,
                    };
                    unread.push(format!("{gap:?}"));
                    gaps.push(gap);
                }
            }
        }
        // Not ONE page could be read: that is the connection, not the pages
        // (seen live: a server without a page tool answered "not
        // found" for every page). Keep the watermark where it was, so the
        // next run tries them again, and say so.
        if !due.is_empty() && items.is_empty() && unread.len() == due.len() {
            watermark = since.map(String::from);
            gaps.push(Gap::Truncated {
                scope: format!("space:{space_key}"),
                reason: format!(
                    "no page of space {space_key} could be read ({} listed); the next run \
                     tries again — first failure: {}",
                    due.len(),
                    unread[0].chars().take(300).collect::<String>()
                ),
            });
            deferred = false;
        }
        if deferred {
            gaps.push(Gap::Deferred {
                scope: format!("space:{space_key}"),
                reason: format!("read {max} pages this run; the next run continues"),
            });
        }
        Ok((items, gaps, watermark))
    }

    pub async fn observe_space(
        &self,
        space_id: &str,
        space_key: &str,
    ) -> Result<(Vec<NormalizedItem>, Vec<Gap>), ConnectorError> {
        let observed = Utc::now();
        let (summaries, mut gaps) = self.list_page_summaries(space_id, space_key).await?;
        let mut items = Vec::new();
        for (page_id, _title) in summaries {
            match self
                .observe_page_with_history(&page_id, Some(space_key), None, None)
                .await
            {
                Ok(page) => {
                    gaps.extend(page.gaps.clone());
                    let identity = self.identity(space_key, &page.id);
                    items.push(page_to_item(&page, identity, observed));
                }
                Err(e) => {
                    // Unavailable page: explicit gap, never a deletion.
                    gaps.push(Gap::from(e));
                }
            }
        }
        Ok((items, gaps))
    }
}

impl<T: HttpTransportAlias> ConfluenceConnector<T> {
    /// Read every configured (or visible) space against `watermark`,
    /// building the next one. Only pages modified since are read.
    async fn read_spaces(
        &self,
        watermark: &BTreeMap<String, String>,
    ) -> Result<(Vec<NormalizedItem>, Vec<Gap>, BTreeMap<String, String>), ConnectorError> {
        let mut items = Vec::new();
        let mut gaps = Vec::new();
        let mut next = watermark.clone();
        let visible = self.list_spaces().await?;
        let spaces: Vec<ConfluenceSpace> = if self.config.space_keys.is_empty() {
            visible
        } else {
            let mut chosen = Vec::new();
            for key in &self.config.space_keys {
                match visible
                    .iter()
                    .find(|s| s.key.to_uppercase() == key.to_uppercase())
                {
                    Some(s) => chosen.push(s.clone()),
                    None => gaps.push(Gap::Truncated {
                        scope: format!("space:{}", key.to_uppercase()),
                        reason: "configured space not visible to this credential".into(),
                    }),
                }
            }
            chosen
        };
        for space in spaces {
            let key = space.key.to_uppercase();
            let since = watermark
                .get(&key)
                .or_else(|| watermark.get(&space.key))
                .cloned();
            let (space_items, space_gaps, reached) = self
                .read_space(&space.id, &space.key, since.as_deref())
                .await?;
            gaps.extend(space_gaps);
            items.extend(space_items);
            if let Some(at) = reached {
                next.insert(key, at);
            }
        }
        Ok((items, gaps, next))
    }
}

/// Extract the opaque cursor from a v2 `_links.next` URL (the cursor value is
/// the `cursor` query parameter of the next link).
/// Pages of each kind of comment read per page (`PAGE_SIZE` each).
const COMMENT_PAGES: usize = 4;
/// Comments whose replies are looked up per page read.
const REPLY_LOOKUPS: usize = 50;

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).ok();
            if let Some(b) = hex.and_then(|h| u8::from_str_radix(h, 16).ok()) {
                out.push(b);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn extract_cursor(next_url: &str) -> Option<String> {
    next_url
        .split(&['?', '&'])
        .find_map(|kv| kv.strip_prefix("cursor="))
        .map(percent_decode)
}

fn map_error(context: &str, e: ConfluenceError) -> ConnectorError {
    match e {
        ConfluenceError::NotFound => ConnectorError::AccessDenied(format!("{context}: not found")),
        ConfluenceError::Denied(m) => ConnectorError::AccessDenied(format!("{context}: {m}")),
        ConfluenceError::RateLimited(retry_after) => ConnectorError::Transport(format!(
            "{context}: rate limited{}",
            retry_after
                .map(|r| format!(" (retry after {r}s)"))
                .unwrap_or_default()
        )),
        ConfluenceError::Transport(m) => ConnectorError::Transport(format!("{context}: {m}")),
        ConfluenceError::Unexpected(s) => {
            ConnectorError::Transport(format!("{context}: status {s}"))
        }
        ConfluenceError::MissingField(f) => {
            ConnectorError::Transport(format!("{context}: missing {f}"))
        }
    }
}

/// Convert an observation into a connector item with a pinned revision.
pub fn page_to_item(
    page: &ConfluencePage,
    identity: ProviderIdentity,
    observed_time: chrono::DateTime<Utc>,
) -> NormalizedItem {
    let content = serde_json::json!({
        "kind": "confluence_page",
        "id": page.id,
        "space_id": page.space_id,
        "space_key": page.space_key,
        "title": page.title,
        "body_text": page.body_text,
        "status": page.status,
        "archived": page.archived,
        "version_number": page.version_number,
        "version_created_at": page.version_created_at,
        "version_author": page.version_author,
        "parent_id": page.parent_id,
        "parent_title": page.parent_title,
        "ancestor_ids": page.ancestor_ids,
        "comments": page.comments,
        "comment_total": page.comment_total,
        "labels": page.labels,
        "restriction_status": page.restriction_status,
        "content_hash": page.content_hash,
    });
    // Additive: every update since the last collection, with who and when.
    // Not part of the page's identity.
    let mut content = content;
    if !page.versions.is_empty() {
        content["versions"] = serde_json::to_value(&page.versions).unwrap_or_default();
    }
    NormalizedItem {
        identity,
        native_version: page.native_version.clone(),
        content_hash: NormalizedItem::content_hash_of(&content),
        event_time: page
            .version_created_at
            .as_deref()
            .and_then(crate::model::parse_ts),
        observed_time,
        deleted: false,
        title: Some(
            format!(
                "{} {}",
                page.title,
                if page.archived { "(archived)" } else { "" }
            )
            .trim_end()
            .to_string(),
        ),
        acl: AclSnapshot {
            visibility: if page.restriction_status.as_deref() == Some("restricted") {
                AclVisibility::Restricted
            } else {
                AclVisibility::Private
            },
            allowed: vec![],
            incomplete: true,
        },
        gaps: page.gaps.clone(),
        evidence_url: None,
        content,
    }
}

#[async_trait]
impl<T: HttpTransportAlias + 'static> SourceConnector for ConfluenceConnector<T> {
    fn capabilities(&self) -> &CapabilityManifest {
        &self.capabilities
    }

    async fn discover(&self) -> Result<Vec<DiscoveredSource>, ConnectorError> {
        let spaces = self.list_spaces().await?;
        Ok(spaces
            .into_iter()
            .map(|s| DiscoveredSource {
                provider: PROVIDER.into(),
                account: format!("confluence:{}", s.key.to_uppercase()),
                name: s.name,
                enumeration_uncertain: false,
            })
            .collect())
    }

    async fn bootstrap(&self) -> Result<(Vec<NormalizedItem>, Vec<Gap>), ConnectorError> {
        let (items, gaps, next) = self.read_spaces(&BTreeMap::new()).await?;
        if let Ok(mut pending) = self.pending_cursor.lock() {
            *pending = Some(next);
        }
        Ok((items, gaps))
    }

    /// The native `{space_key: last version date}` cursor. After a bootstrap
    /// in this process it is the LISTING watermark that run reached (so a
    /// chunked space continues exactly where it stopped); otherwise it is
    /// derived from the observations.
    fn bootstrap_cursor(&self, items: &[NormalizedItem]) -> Option<ChangeCursor> {
        let pending = self.pending_cursor.lock().ok().and_then(|p| p.clone());
        let watermark = match pending {
            Some(map) => map,
            None => {
                let mut watermark: BTreeMap<String, String> = BTreeMap::new();
                for item in items {
                    let (Some(space), Some(at)) = (
                        item.content.get("space_key").and_then(|v| v.as_str()),
                        item.content
                            .get("version_created_at")
                            .and_then(|v| v.as_str()),
                    ) else {
                        continue;
                    };
                    let entry = watermark.entry(space.to_string()).or_default();
                    if at > entry.as_str() {
                        *entry = at.to_string();
                    }
                }
                watermark
            }
        };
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
                    scope: "confluence:changes".into(),
                    reason: "no change cursor recorded; run bootstrap before incremental import"
                        .into(),
                }],
                complete: false,
            });
        };
        let watermark: BTreeMap<String, String> =
            serde_json::from_str(cursor.as_opaque()).map_err(|_| ConnectorError::InvalidCursor)?;
        let (items, gaps, next) = self.read_spaces(&watermark).await?;
        let complete = !gaps.iter().any(|g| matches!(g, Gap::Deferred { .. }));
        Ok(ChangePage {
            items,
            cursor: ChangeCursor::from_opaque(&serde_json::to_string(&next).unwrap_or_default())
                .ok(),
            gaps,
            complete,
        })
    }

    /// Reconcile stored stamps against the current full observation.
    /// Polling has no deletion tombstones: a stamp missing from a COMPLETE
    /// current view is still only an explicit gap (history retained) — a 403
    /// or truncated listing is never interpreted as a deletion.
    async fn reconcile(
        &self,
        known: &[ProviderItemStamp],
    ) -> Result<ReconcileReport, ConnectorError> {
        let mut report = ReconcileReport::default();
        let (current_items, mut gaps) = self.bootstrap().await?;
        report.gaps.append(&mut gaps);
        let current_by_key: BTreeMap<String, &NormalizedItem> = current_items
            .iter()
            .map(|i| (i.identity.namespaced_key(), i))
            .collect();
        for stamp in known {
            if stamp.identity.provider != PROVIDER {
                continue;
            }
            match current_by_key.get(&stamp.identity.namespaced_key()) {
                Some(item) => {
                    if item.native_version != stamp.native_version {
                        report.items_upserted.push((*item).clone());
                    }
                }
                None => {
                    // NEVER a deletion: polling cannot distinguish removal from
                    // archive, permission loss or truncation.
                    report.gaps.push(Gap::ListingIncomplete {
                        scope: format!("page:{}", stamp.identity.native_id),
                        reason: format!(
                            "previously observed page {} no longer present at source; prior revisions retained",
                            stamp.identity.native_id
                        ),
                    });
                }
            }
        }
        Ok(report)
    }
}
