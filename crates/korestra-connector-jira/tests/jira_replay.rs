// SPDX-License-Identifier: Apache-2.0
//! Replay tests: deterministic negatives with no live calls.
//! Live sandbox coverage is in `live_sandbox.rs` (opt-in via `KORESTRA_JIRA_LIVE=1`).

use korestra_connector_jira::{
    jira_transport, JiraClient, JiraConnector, JiraConnectorConfig, ReplayTransport,
};
use korestra_connectors::{ChangeCursor, ProviderIdentity, ProviderItemStamp, SourceConnector};
use korestra_domain::TenantId;
use serde_json::Value;

const PROJECTS: &str = "/rest/api/3/project/search?startAt=0&maxResults=50";

fn json(s: &str) -> Value {
    serde_json::from_str(s).unwrap()
}

fn issue_path(key: &str) -> String {
    format!("/rest/api/3/issue/{key}?expand=names")
}

fn changelog_path(key: &str, start: usize) -> String {
    format!("/rest/api/3/issue/{key}/changelog?startAt={start}&maxResults=50")
}

fn search_path(project: &str, since: Option<&str>, _start: usize) -> String {
    let mut jql = format!("project = \"{project}\"");
    if let Some(w) = since {
        // JQL takes minute-precision local time; an ISO timestamp matches
        // NOTHING (live check), which silently emptied every
        // incremental run.
        jql.push_str(&format!(" AND updated >= \"{w}\""));
    }
    jql.push_str(" ORDER BY updated ASC");
    let enc: String = jql
        .bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect::<Vec<_>>()
        .join("");
    format!("/rest/api/3/search/jql?jql={enc}&maxResults=50&fields=summary,updated")
}

fn connector(t: ReplayTransport, keys: Vec<&str>) -> JiraConnector<ReplayTransport> {
    JiraConnector::new(
        JiraClient::new(t),
        TenantId::new(),
        JiraConnectorConfig::new(keys.into_iter().map(String::from).collect()),
    )
}

/// Baseline transport: project search + one issue + full changelog.
fn base_transport() -> ReplayTransport {
    ReplayTransport::new()
        .on(
            PROJECTS,
            200,
            json(include_str!("fixtures/project_search.json")),
        )
        .on(
            &issue_path("PLAT-1"),
            200,
            json(include_str!("fixtures/issue_PLAT-1.json")),
        )
        .on(
            &changelog_path("PLAT-1", 0),
            200,
            json(include_str!("fixtures/changelog_full.json")),
        )
        .on(
            &search_path("PLAT", None, 0),
            200,
            json(include_str!("fixtures/search_issues.json")),
        )
}

#[tokio::test]
async fn bootstrap_records_status_as_observation_and_normalizes_rich_text() {
    let c = connector(base_transport(), vec!["PLAT"]);
    let (items, gaps) = c.bootstrap().await.unwrap();
    assert_eq!(items.len(), 1);
    assert!(gaps.is_empty(), "clean fixture has no gaps: {gaps:?}");

    let item = &items[0];
    assert_eq!(item.content["status"]["name"], "To Do");
    assert_eq!(item.content["status"]["category"], "To Do");
    assert_eq!(item.content["description_text"], "Original description");
    assert_eq!(item.content["changelog_complete"], true);
    // Native version = updated + content hash (never the timestamp alone).
    let updated = item.content["updated"].as_str().unwrap();
    assert!(item.native_version.starts_with(updated));
    assert!(item.native_version.contains('#'));
    assert_ne!(item.native_version, updated);
    // Who and when, for the references.
    assert_eq!(item.content["reporter"], "Alex Example");
    assert!(
        item.content["assignee"].is_null(),
        "unassigned stays unassigned"
    );
    assert_eq!(item.content["created"], "2026-08-01T10:00:00.000+0000");
    assert_eq!(item.content["labels"], serde_json::json!(["demo"]));
    assert_eq!(item.content["components"], serde_json::json!([]));
}

#[tokio::test]
async fn changelog_pagination_loss_is_an_explicit_gap() {
    // Page 0 says total=5 but page 1 is missing -> history is partial.
    let t = base_transport().on(
        &changelog_path("PLAT-1", 0),
        200,
        json(include_str!("fixtures/changelog_partial.json")),
    );
    let c = connector(t, vec!["PLAT"]);
    let (items, _) = c.bootstrap().await.unwrap();
    let item = &items[0];
    assert_eq!(item.content["changelog_complete"], false);
    let gaps = format!("{:?}", item.gaps);
    assert!(
        gaps.contains("changelog:PLAT-1"),
        "incomplete changelog must be an explicit gap, got {gaps}"
    );
}

#[tokio::test]
async fn old_issue_edit_is_a_new_revision_and_reconcile_upserts() {
    // `before` from the original fixture; `after` from the edited fixture.
    let c_before = connector(base_transport(), vec!["PLAT"]);
    let before = c_before.observe_issue("PLAT-1", None).await.unwrap();

    let t = base_transport().on(
        &issue_path("PLAT-1"),
        200,
        json(include_str!("fixtures/issue_PLAT-1_edited.json")),
    );
    let c = connector(t, vec!["PLAT"]);
    let (items, _) = c.bootstrap().await.unwrap();
    let after = &items[0];

    // The edited observation is a distinct revision, not an overwrite.
    assert_ne!(after.native_version, before.native_version);
    assert_ne!(after.content["content_hash"], before.content_hash);

    // Reconcile against the prior revision upserts the new one (no duplicate claim).
    let known = vec![ProviderItemStamp {
        identity: ProviderIdentity::new(TenantId::new(), "jira", "jira:PLAT", "PLAT-1"),
        native_version: before.native_version.clone(),
    }];
    let report = c.reconcile(&known).await.unwrap();
    assert_eq!(report.items_upserted.len(), 1);
    assert!(report.items_deleted.is_empty());
}

#[tokio::test]
async fn deleted_comment_is_reported_and_history_retained() {
    // Previous observation had comments 1 and 2; the edited fixture has only 1.
    let t = base_transport().on(
        &issue_path("PLAT-1"),
        200,
        json(include_str!("fixtures/issue_PLAT-1_edited.json")),
    );
    let c = connector(t, vec!["PLAT"]);
    let previous = vec!["1".to_string(), "2".to_string()];
    let issue = c.observe_issue("PLAT-1", Some(&previous)).await.unwrap();
    let gaps = format!("{:?}", issue.gaps);
    assert!(
        gaps.contains("no longer present") && gaps.contains("comments:PLAT-1"),
        "comment removal must be reported as a gap, got {gaps}"
    );
    // The current observation reflects the source (1 comment); nothing here
    // deletes or rewrites the prior revision.
    assert_eq!(issue.comments.len(), 1);
}

#[tokio::test]
async fn forbidden_project_is_access_denied() {
    let t = ReplayTransport::new().on(PROJECTS, 403, json(include_str!("fixtures/denied.json")));
    let c = connector(t, vec!["PLAT"]);
    let err = c.list_projects().await.unwrap_err();
    assert!(
        format!("{err:?}").contains("AccessDenied"),
        "expected AccessDenied, got {err:?}"
    );
}

#[tokio::test]
async fn changes_without_cursor_requires_bootstrap() {
    let c = connector(base_transport(), vec!["PLAT"]);
    let page = c.changes(None).await.unwrap();
    assert!(page.items.is_empty());
    assert!(!page.complete);
    assert!(page
        .gaps
        .iter()
        .any(|g| format!("{g:?}").contains("bootstrap")));
}

#[tokio::test]
async fn incremental_changes_use_the_updated_watermark() {
    let watermark = "2026-08-02T10:00:00.000+0000";
    let t = base_transport()
        .on(
            &search_path("PLAT", Some("2026/08/02 10:00"), 0),
            200,
            json(include_str!("fixtures/search_issues.json")),
        )
        .on(
            &issue_path("PLAT-1"),
            200,
            json(include_str!("fixtures/issue_PLAT-1_edited.json")),
        );
    let c = connector(t, vec!["PLAT"]);
    let cursor = ChangeCursor::from_opaque(&format!("{{\"PLAT\":\"{watermark}\"}}")).unwrap();
    let page = c.changes(Some(&cursor)).await.unwrap();
    assert_eq!(page.items.len(), 1);
    // Watermark advances to the observed issue's new updated value.
    let next = page.cursor.unwrap();
    assert!(next.as_opaque().contains("2026-08-20"));
}

#[tokio::test]
async fn discover_lists_projects_with_namespaced_accounts() {
    let c = connector(base_transport(), vec![]);
    let found = c.discover().await.unwrap();
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].account, "jira:PLAT");
    assert_eq!(found[0].provider, "jira");
}

#[test]
fn transport_builder_requires_a_site() {
    // Read-only Basic transport builds without touching the network.
    let t = jira_transport("https://example.atlassian.net", "a@b.test", "token").unwrap();
    let _ = t; // construction only; no request is made here
}

/// a project larger than
/// one chunk is read in chunks. The first chunk is kept, the gap says the
/// next run continues (not "listing incomplete"), and the cursor says where.
#[tokio::test]
async fn a_project_larger_than_one_chunk_is_deferred_with_a_resumable_cursor() {
    let more = serde_json::json!({
        "issues": [{"key": "PLAT-1", "fields": {"summary": "Demo issue", "updated": "2026-08-02T10:00:00.000+0000"}}],
        "isLast": false,
        "nextPageToken": "page-2"
    });
    let t = base_transport().on(&search_path("PLAT", None, 0), 200, more);
    let mut config = JiraConnectorConfig::new(vec!["PLAT".into()]);
    config.max_issues_per_project = 1;
    let c = JiraConnector::new(JiraClient::new(t), TenantId::new(), config);
    let (items, gaps) = c.bootstrap().await.unwrap();
    assert_eq!(items.len(), 1, "the chunk that was read is kept");
    assert!(
        gaps.iter()
            .any(|g| matches!(g, korestra_connectors::Gap::Deferred { .. })),
        "a bound is a deferral, got {gaps:?}"
    );
    assert!(
        !gaps
            .iter()
            .any(|g| matches!(g, korestra_connectors::Gap::ListingIncomplete { .. })),
        "{gaps:?}"
    );
    let cursor = c
        .bootstrap_cursor(&items)
        .expect("the next chunk has a cursor");
    assert!(
        cursor.as_opaque().contains("2026-08-02T10:00"),
        "{}",
        cursor.as_opaque()
    );
}

/// A changelog longer than the bound is a truncated history on the item —
/// never a reason to stop collecting the project.
#[tokio::test]
async fn an_item_level_gap_does_not_block_the_project() {
    let t = base_transport().on(
        &changelog_path("PLAT-1", 0),
        500,
        serde_json::json!({"errorMessages": ["boom"]}),
    );
    let c = connector(t, vec!["PLAT"]);
    let (items, gaps) = c.bootstrap().await.unwrap();
    assert_eq!(items.len(), 1);
    assert!(
        !items[0].gaps.is_empty(),
        "the item still says its history is partial"
    );
    assert!(
        !gaps
            .iter()
            .any(|g| matches!(g, korestra_connectors::Gap::ListingIncomplete { .. })),
        "one issue's changelog must not block the project: {gaps:?}"
    );
}

#[tokio::test]
async fn observe_issue_extracts_named_custom_fields_and_updates_hash() {
    let cm_issue = serde_json::json!({
        "key": "CM-42",
        "names": {
            "customfield_10100": "Pre-maintenance Tasks",
            "customfield_10101": "Maintenance Tasks",
            "customfield_10102": "Rollback Tasks",
            "customfield_10103": "Customer Notification Required",
            "customfield_10104": "Requested Begin Date",
            "customfield_10105": "Peer Review Status",
            "customfield_10106": "Peer Reviewer",
            "customfield_10107": "Affected Services",
            "customfield_10108": "Empty Field",
            "customfield_10109": "Rank",
            "customfield_10110": "Region",
            "customfield_10111": "Development"
        },
        "fields": {
            "project": {"key": "CM"},
            "summary": "Upgrade primary database",
            "description": {
                "type": "doc",
                "version": 1,
                "content": [{"type": "paragraph", "content": [{"type": "text", "text": "Planned upgrade"}]}]
            },
            "status": {"name": "Scheduled", "statusCategory": {"name": "In Progress"}},
            "issuetype": {"name": "Change"},
            "created": "2026-10-01T08:00:00.000+0000",
            "updated": "2026-10-01T09:00:00.000+0000",
            "labels": ["change"],
            "components": [],
            "comment": {"total": 0, "comments": []},
            "customfield_10100": {
                "type": "doc",
                "version": 1,
                "content": [{"type": "paragraph", "content": [{"type": "text", "text": "Take snapshot before cutover."}]}]
            },
            "customfield_10101": "Run migration script v4",
            "customfield_10102": {
                "type": "doc",
                "version": 1,
                "content": [{"type": "paragraph", "content": [{"type": "text", "text": "Restore snapshot."}]}]
            },
            "customfield_10103": {"value": "Yes"},
            "customfield_10104": "2026-10-05T02:00:00.000+0000",
            "customfield_10105": {"value": "Approved"},
            "customfield_10106": {"displayName": "Priya Patel", "accountId": "acc-9"},
            "customfield_10107": [{"value": "Billing"}, {"value": "Checkout"}],
            "customfield_10108": null,
            "customfield_10109": "0|hzzzzz:",
            "customfield_10110": {"value": "EU", "child": {"value": "Frankfurt"}},
            "customfield_10111": "{summary={pullrequest={overall={count=1}}}}"
        }
    });
    let t = ReplayTransport::new()
        .on(&issue_path("CM-42"), 200, cm_issue.clone())
        .on(
            &changelog_path("CM-42", 0),
            200,
            serde_json::json!({"total": 0, "values": []}),
        );
    let c = connector(t, vec!["CM"]);
    let issue = c.observe_issue("CM-42", None).await.unwrap();
    assert_eq!(
        issue
            .custom_fields
            .get("Pre-maintenance Tasks")
            .map(String::as_str),
        Some("Take snapshot before cutover.")
    );
    assert_eq!(
        issue
            .custom_fields
            .get("Maintenance Tasks")
            .map(String::as_str),
        Some("Run migration script v4")
    );
    assert_eq!(
        issue
            .custom_fields
            .get("Rollback Tasks")
            .map(String::as_str),
        Some("Restore snapshot.")
    );
    assert_eq!(
        issue
            .custom_fields
            .get("Customer Notification Required")
            .map(String::as_str),
        Some("Yes")
    );
    assert_eq!(
        issue
            .custom_fields
            .get("Requested Begin Date")
            .map(String::as_str),
        Some("2026-10-05T02:00:00.000+0000")
    );
    assert_eq!(
        issue
            .custom_fields
            .get("Peer Review Status")
            .map(String::as_str),
        Some("Approved")
    );
    assert_eq!(
        issue.custom_fields.get("Peer Reviewer").map(String::as_str),
        Some("Priya Patel")
    );
    assert_eq!(
        issue
            .custom_fields
            .get("Affected Services")
            .map(String::as_str),
        Some("Billing, Checkout")
    );
    assert_eq!(
        issue.custom_fields.get("Region").map(String::as_str),
        Some("EU - Frankfurt")
    );
    assert!(!issue.custom_fields.contains_key("Empty Field"));
    assert!(!issue.custom_fields.contains_key("Rank"));
    assert!(!issue.custom_fields.contains_key("Development"));

    // Editing a custom field changes content_hash and native_version.
    let mut edited = cm_issue;
    edited["fields"]["customfield_10105"] = serde_json::json!({"value": "Pending"});
    let t2 = ReplayTransport::new()
        .on(&issue_path("CM-42"), 200, edited)
        .on(
            &changelog_path("CM-42", 0),
            200,
            serde_json::json!({"total": 0, "values": []}),
        );
    let c2 = connector(t2, vec!["CM"]);
    let issue2 = c2.observe_issue("CM-42", None).await.unwrap();
    assert_ne!(issue.content_hash, issue2.content_hash);
    assert_ne!(issue.native_version, issue2.native_version);
}
