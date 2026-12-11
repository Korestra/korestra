// SPDX-License-Identifier: Apache-2.0
//! Replay tests: deterministic negatives over recorded fixture shapes,
//! no live calls. The live sandbox pass lives in `live_sandbox.rs` (opt-in via
//! `KORESTRA_CONFLUENCE_LIVE=1`).
//!
//! Pinned request shapes (must match `adapter.rs` exactly; the live v2 API
//! rejects a literal cursor on the first request, so none is sent):
//!   spaces:       /wiki/api/v2/spaces?limit=50
//!   pages:        /wiki/api/v2/pages?space-id=11101&limit=50
//!   page:         /wiki/api/v2/pages/{id}?body-format=storage
//!   ancestor walk (only when `ancestors` is absent, as in live GETs):
//!                 /wiki/api/v2/pages/{parent_id} (title/parentId only)
//!   comments:     /wiki/api/v2/pages/{id}/footer-comments?body-format=storage&limit=50
//!                 (the old `/footer-comments?page-id=` ignores `page-id` and
//!                 returns no bodies — verified live)
//!   inline:       /wiki/api/v2/pages/{id}/inline-comments?body-format=storage&limit=50
//!   versions:     /wiki/api/v2/pages/{id}/versions?body-format=storage&limit=50&sort=-modified-date
//!   people:       /wiki/rest/api/user?accountId={id}
//!   labels:       /wiki/api/v2/pages/{id}/labels?limit=50
//!   restrictions: /wiki/rest/api/content/{id}/restriction/byoperation

use korestra_connector_confluence::{
    confluence_transport, ConfluenceClient, ConfluenceConnector, ConfluenceConnectorConfig,
};
use korestra_connector_http::ReplayTransport;
use korestra_connectors::{
    AclVisibility, ChangeCursor, ConnectorError, Gap, ProviderIdentity, ProviderItemStamp,
    SourceConnector,
};
use korestra_domain::TenantId;
use serde_json::{json, Value};

const SPACES: &str = "/wiki/api/v2/spaces?limit=50";
// Oldest-modified first, so a large space is read in resumable chunks.
const PAGES: &str = "/wiki/api/v2/pages?space-id=11101&limit=50&sort=modified-date";

fn page_path(id: &str) -> String {
    format!("/wiki/api/v2/pages/{id}?body-format=storage")
}

fn comments_path(id: &str) -> String {
    format!("/wiki/api/v2/pages/{id}/footer-comments?body-format=storage&limit=50")
}

fn inline_path(id: &str) -> String {
    format!("/wiki/api/v2/pages/{id}/inline-comments?body-format=storage&limit=50")
}

fn versions_path(id: &str) -> String {
    format!("/wiki/api/v2/pages/{id}/versions?body-format=storage&limit=50&sort=-modified-date")
}

fn user_path(account: &str) -> String {
    format!(
        "/wiki/rest/api/user?accountId={}",
        account.replace(':', "%3A")
    )
}

fn labels_path(id: &str) -> String {
    format!("/wiki/api/v2/pages/{id}/labels?limit=50")
}

fn restrictions_path(id: &str) -> String {
    format!("/wiki/rest/api/content/{id}/restriction/byoperation")
}

macro_rules! fixture {
    ($name:literal) => {
        serde_json::from_str(include_str!(concat!("fixtures/", $name))).unwrap()
    };
}

fn load(name: &'static str) -> Value {
    match name {
        "spaces.json" => fixture!("spaces.json"),
        "pages_list.json" => fixture!("pages_list.json"),
        "pages_list_truncated.json" => fixture!("pages_list_truncated.json"),
        "page_2001.json" => fixture!("page_2001.json"),
        "page_2002.json" => fixture!("page_2002.json"),
        "page_2002_edited.json" => fixture!("page_2002_edited.json"),
        "page_2003.json" => fixture!("page_2003.json"),
        "comments_2002.json" => fixture!("comments_2002.json"),
        "comments_2003.json" => fixture!("comments_2003.json"),
        "labels_2002.json" => fixture!("labels_2002.json"),
        "labels_2003.json" => fixture!("labels_2003.json"),
        "restrictions_2002.json" => fixture!("restrictions_2002.json"),
        "restrictions_2002_restricted.json" => fixture!("restrictions_2002_restricted.json"),
        "restrictions_2003.json" => fixture!("restrictions_2003.json"),
        "denied.json" => fixture!("denied.json"),
        "versions_2002.json" => fixture!("versions_2002.json"),
        "inline_comments_2002.json" => fixture!("inline_comments_2002.json"),
        "user_owner.json" => fixture!("user_owner.json"),
        "user_editor.json" => fixture!("user_editor.json"),
        other => panic!("unknown fixture {other}"),
    }
}

fn connector(t: ReplayTransport) -> ConfluenceConnector<ReplayTransport> {
    ConfluenceConnector::new(
        ConfluenceClient::new(t),
        TenantId::new(),
        ConfluenceConnectorConfig::new(vec!["WIKI".into()]),
    )
}

/// Baseline: space + 4-page list + per-page observation fixtures.
fn base_transport() -> ReplayTransport {
    ReplayTransport::new()
        .on(SPACES, 200, load("spaces.json"))
        .on(PAGES, 200, load("pages_list.json"))
        .on(&page_path("2001"), 200, load("page_2001.json"))
        .on(&page_path("2002"), 200, load("page_2002_edited.json"))
        .on(&page_path("2003"), 200, load("page_2003.json"))
        .on(&comments_path("2001"), 200, load("comments_2003.json"))
        .on(&comments_path("2002"), 200, load("comments_2002.json"))
        .on(&comments_path("2003"), 200, load("comments_2003.json"))
        .on(&labels_path("2001"), 200, load("labels_2003.json"))
        .on(&labels_path("2002"), 200, load("labels_2002.json"))
        .on(&labels_path("2003"), 200, load("labels_2003.json"))
        .on(
            &restrictions_path("2001"),
            200,
            load("restrictions_2002.json"),
        )
        .on(
            &restrictions_path("2002"),
            200,
            load("restrictions_2002.json"),
        )
        .on(
            &restrictions_path("2003"),
            200,
            load("restrictions_2003.json"),
        )
}

#[tokio::test]
async fn bootstrap_normalizes_storage_and_observes_hierarchy() {
    let c = connector(base_transport());
    let (items, gaps) = c.bootstrap().await.unwrap();
    // 3 in-space pages (2001, 2002, 2003); the foreign-space page 2999 is skipped.
    assert_eq!(items.len(), 3, "gaps were {gaps:?}");

    let runbook = items.iter().find(|i| i.content["id"] == "2001").unwrap();
    assert_eq!(runbook.content["space_key"], "WIKI");
    assert_eq!(runbook.content["kind"], "confluence_page");
    // Storage format normalized to inert plain text: headings kept, no tags.
    let body = runbook.content["body_text"].as_str().unwrap();
    assert!(body.contains("Trading Ops Runbook"), "body was {body:?}");
    assert!(body.contains("- Check gateway health before session start."));
    assert!(
        !body.contains("<h2>"),
        "output must be inert text: {body:?}"
    );
    assert!(!body.contains("<ac:link"), "macros are not emitted as tags");
    // Native version = version number + content hash, not a timestamp alone.
    let nv = runbook.native_version.as_str();
    assert!(nv.starts_with("v1#"), "native version was {nv}");
    assert_eq!(nv.len(), 2 + 1 + 16, "v1#<16-hex> expected, got {nv}");

    let latency = items.iter().find(|i| i.content["id"] == "2002").unwrap();
    // Renamed ancestor: the chain is observed verbatim (id + current title),
    // never re-derived from titles recorded elsewhere.
    assert_eq!(latency.content["parent_id"], "2001");
    assert_eq!(latency.content["parent_title"], "Runbook (renamed)");
    assert_eq!(latency.content["ancestor_ids"], json!(["2001"]));
    assert_eq!(latency.content["comment_total"], 1);
    assert_eq!(
        latency.content["labels"],
        json!([{ "id": "41001", "name": "trading", "prefix": "global" }, { "id": "41002", "name": "latency", "prefix": "global" }])
    );
}

#[tokio::test]
async fn archived_page_is_preserved_not_deleted() {
    let c = connector(base_transport());
    let (items, gaps) = c.bootstrap().await.unwrap();
    let archived = items.iter().find(|i| i.content["id"] == "2003").unwrap();
    assert_eq!(archived.content["status"], "archived");
    assert_eq!(archived.content["archived"], true);
    assert!(!archived.deleted, "archive is never a deletion");
    let title = archived.title.as_deref().unwrap();
    assert!(title.ends_with("(archived)"), "title was {title:?}");
    // Archived pages still carry their full observed body.
    assert!(archived.content["body_text"]
        .as_str()
        .unwrap()
        .contains("Max position"));
    assert!(gaps.iter().all(|g| g.scope() != "page:2003"));
}

#[tokio::test]
async fn page_edit_yields_distinct_native_version_and_reconcile_upserts() {
    // Before: version 1 fixture. After: version 2 (p99 regression note).
    let c_before = connector(
        ReplayTransport::new()
            .on(PAGES, 200, load("pages_list.json"))
            .on(&page_path("2002"), 200, load("page_2002.json"))
            .on(&comments_path("2002"), 200, load("comments_2002.json"))
            .on(&labels_path("2002"), 200, load("labels_2002.json"))
            .on(
                &restrictions_path("2002"),
                200,
                load("restrictions_2002.json"),
            ),
    );
    let before = c_before
        .observe_page("2002", Some("WIKI"), None)
        .await
        .unwrap();

    let c = connector(base_transport());
    let (items, _) = c.bootstrap().await.unwrap();
    let after = items.iter().find(|i| i.content["id"] == "2002").unwrap();

    assert_eq!(after.content["version_number"], 2);
    assert_ne!(
        after.native_version, before.native_version,
        "an edit must be a distinct revision"
    );
    assert!(after.native_version.starts_with("v2#"));

    // Reconcile against the prior stamp upserts the new revision, deletes nothing.
    let known = vec![ProviderItemStamp {
        identity: ProviderIdentity::new(TenantId::new(), "confluence", "confluence:WIKI", "2002"),
        native_version: before.native_version.clone(),
    }];
    let report = c.reconcile(&known).await.unwrap();
    assert_eq!(report.items_upserted.len(), 1);
    assert!(report.items_deleted.is_empty(), "confluence never deletes");
}

#[tokio::test]
async fn restricted_page_is_restricted_in_acl_snapshot() {
    let t = base_transport().on(
        &restrictions_path("2002"),
        200,
        load("restrictions_2002_restricted.json"),
    );
    let c = connector(t);
    let (items, _) = c.bootstrap().await.unwrap();
    let latency = items.iter().find(|i| i.content["id"] == "2002").unwrap();
    assert_eq!(latency.content["restriction_status"], "restricted");
    assert_eq!(latency.acl.visibility, AclVisibility::Restricted);
    // ACL snapshot is intentionally partial (permitted principals not expanded).
    assert!(latency.acl.incomplete);
}

#[tokio::test]
async fn restrictions_unreadable_is_unknown_with_acl_partial_gap() {
    let t = base_transport().on(&restrictions_path("2002"), 403, load("denied.json"));
    let c = connector(t);
    let (items, _) = c.bootstrap().await.unwrap();
    let latency = items.iter().find(|i| i.content["id"] == "2002").unwrap();
    assert_eq!(latency.content["restriction_status"], "unknown");
    assert!(
        latency
            .gaps
            .iter()
            .any(|g| matches!(g, Gap::AclPartial { scope, .. } if scope == "page:2002")),
        "expected AclPartial on page:2002, got {:?}",
        latency.gaps
    );
}

#[tokio::test]
async fn unavailable_page_404_is_explicit_gap_never_deletion() {
    // Page 2002 disappears from the source (404 on the page read).
    let t = base_transport().on(&page_path("2002"), 404, json!({"message": "no page"}));
    let c = connector(t);
    let (items, gaps) = c.bootstrap().await.unwrap();
    // The other pages survive; 2002 is absent from items.
    assert_eq!(items.len(), 2);
    assert!(items.iter().all(|i| i.content["id"] != "2002"));
    let rendered = format!("{gaps:?}");
    assert!(
        rendered.contains("page 2002") && rendered.contains("no longer present"),
        "expected explicit unavailable-page gap, got {rendered}"
    );
}

#[tokio::test]
async fn denied_space_is_access_denied_distinct_from_rate_limit() {
    // 403 on the space listing: a denial, not a throttle.
    let t = ReplayTransport::new().on(SPACES, 403, load("denied.json"));
    let c = connector(t);
    let err = c.list_spaces().await.unwrap_err();
    match &err {
        ConnectorError::AccessDenied(msg) => {
            assert!(msg.contains("do not have permission"), "was {msg}");
        }
        other => panic!("expected AccessDenied, got {other:?}"),
    }

    // 429 with Retry-After: a throttle, mapped to Transport, never AccessDenied.
    let t = ReplayTransport::new().on_with_headers(
        SPACES,
        429,
        &[("retry-after", "7")],
        json!({"message": "too many requests"}),
    );
    let c = connector(t);
    let err = c.list_spaces().await.unwrap_err();
    match &err {
        ConnectorError::Transport(msg) => assert!(msg.contains("retry after 7s"), "was {msg}"),
        other => panic!("expected Transport(rate limited), got {other:?}"),
    }
}

#[tokio::test]
async fn pagination_truncation_is_an_explicit_gap() {
    // The first listing page already carries a `next` cursor; with the page
    // cap set to 1 the listing is partial and must say so explicitly.
    let t = base_transport()
        .on(PAGES, 200, load("pages_list_truncated.json"))
        .on(
            &format!("{PAGES}&cursor=abc123def456"),
            200,
            load("pages_list.json"),
        )
        .on(&page_path("2101"), 200, load("page_2001.json"));
    let c = ConfluenceConnector::new(
        ConfluenceClient::new(t),
        TenantId::new(),
        ConfluenceConnectorConfig {
            space_keys: vec!["WIKI".into()],
            expected_space_keys: vec![],
            max_pages_per_space: 1,
        },
    );
    let (items, gaps) = c.bootstrap().await.unwrap();
    // A space larger than one chunk is not a failure: the chunk is kept, the
    // gap says the next run continues, and the cursor says from where.
    assert_eq!(items.len(), 1, "{gaps:?}");
    assert!(
        gaps.iter().any(|g| matches!(g, Gap::Deferred { .. })),
        "a bound is a deferral, got {gaps:?}"
    );
    assert!(
        !gaps
            .iter()
            .any(|g| matches!(g, Gap::ListingIncomplete { .. })),
        "{gaps:?}"
    );
    let cursor = c.bootstrap_cursor(&items).unwrap();
    assert!(
        cursor.as_opaque().contains("2026-09-17T09:30:00"),
        "the listing date of the last page read: {}",
        cursor.as_opaque()
    );
}

#[tokio::test]
async fn cross_space_page_is_skipped_with_gap_never_attributed() {
    let c = connector(base_transport());
    let (items, gaps) = c.bootstrap().await.unwrap();
    // Page 2999 lives under space 11199; it is never attributed to WIKI.
    assert!(items.iter().all(|i| i.content["id"] != "2999"));
    assert!(
        items
            .iter()
            .all(|i| i.identity.account == "confluence:WIKI"),
        "namespace must never mix accounts"
    );
    let rendered = format!("{gaps:?}");
    assert!(
        rendered.contains("page 2999 observed under space 11199, not 11101"),
        "expected cross-space boundary gap, got {rendered}"
    );
}

#[tokio::test]
async fn removed_comment_is_reported_and_prior_revisions_retained() {
    // Previous observation had comment 31001; the current fixture shows none.
    let t = base_transport().on(&comments_path("2002"), 200, load("comments_2003.json"));
    let c = connector(t);
    let previous = vec!["31001".to_string()];
    let page = c
        .observe_page("2002", Some("WIKI"), Some(&previous))
        .await
        .unwrap();
    let rendered = format!("{:?}", page.gaps);
    assert!(
        rendered.contains("comments:2002") && rendered.contains("no longer present"),
        "comment removal must be an explicit gap, got {rendered}"
    );
    assert_eq!(page.comments.len(), 0);
}

#[tokio::test]
async fn changes_without_cursor_is_a_cursor_gap_not_a_silent_full_list() {
    let c = connector(base_transport());
    let page = c.changes(None).await.unwrap();
    assert!(page.items.is_empty());
    assert!(!page.complete);
    assert!(
        page.gaps
            .iter()
            .any(|g| matches!(g, Gap::CursorUnavailable { .. })),
        "expected CursorUnavailable, got {:?}",
        page.gaps
    );
}

#[tokio::test]
async fn cursor_watermark_roundtrips_and_drives_incremental_changes() {
    let c = connector(base_transport());
    let (items, _) = c.bootstrap().await.unwrap();
    let cursor = c.bootstrap_cursor(&items).expect("watermark derivable");
    // The cursor is opaque JSON of {SPACE_KEY: newest version date}, taken
    // from the LISTING the run acted on (11:00), never from a later page read
    // (page 2002's detail says 12:00): an edit made while a run reads must not
    // be skipped by the next one.
    let opaque = cursor.as_opaque();
    assert!(
        opaque.contains("WIKI") && opaque.contains("2026-09-17T11:00:00"),
        "was {opaque}"
    );

    // Incremental run over the same fixtures: nothing is newer than the
    // watermark, so the delta page is empty and complete.
    let page = c.changes(Some(&cursor)).await.unwrap();
    assert!(page.complete);
    assert!(
        page.items.is_empty(),
        "no fixture is newer than the watermark"
    );
    assert!(page.cursor.is_some());

    // A cursor frozen before the edit (11:00) sees the v2 page and advances.
    let stale = ChangeCursor::from_opaque("{\"WIKI\":\"2026-09-17T10:00:00.000Z\"}").unwrap();
    let page = c.changes(Some(&stale)).await.unwrap();
    assert!(page.items.iter().any(|i| i.content["id"] == "2002"));
    let next = page.cursor.unwrap();
    assert!(
        next.as_opaque().contains("2026-09-17T11:00:00"),
        "watermark must advance to the newest listed version, was {}",
        next.as_opaque()
    );
}

#[tokio::test]
async fn discover_lists_spaces_with_namespaced_accounts() {
    let c = connector(base_transport());
    let found = c.discover().await.unwrap();
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].provider, "confluence");
    assert_eq!(found[0].account, "confluence:WIKI");
    assert_eq!(
        found[0].name,
        concat!(korestra_domain::product!(), " Trading Sandbox")
    );
    assert!(!found[0].enumeration_uncertain);
}

#[tokio::test]
async fn manifest_pins_read_only_no_delete_behavior() {
    let c = connector(base_transport());
    let caps = c.capabilities();
    assert_eq!(caps.provider, "confluence");
    assert!(
        !caps.features.deletes,
        "polling has no tombstones; gaps only"
    );
    assert!(caps.features.revisions);
    assert!(caps.features.acls);
    let joined = caps.limitations.join("\n");
    assert!(joined.contains("read-only"));
    assert!(joined.contains("explicit gap"));
}

#[tokio::test]
async fn missing_page_body_field_is_recorded_not_crashed() {
    // A page with no body.storage at all: empty text, still a valid observation.
    let t = base_transport().on(
        &page_path("2002"),
        200,
        json!({
            "id": "2002", "status": "current", "title": "Order execution latency",
            "spaceId": "11101", "parentId": "2001",
            "version": {"number": 1, "createdAt": "2026-09-17T10:05:00.000Z", "authorId": "712020:owner"},
            "ancestors": [{"id": "2001", "title": "Runbook (renamed)"}]
        }),
    );
    let c = connector(t);
    let page = c.observe_page("2002", Some("WIKI"), None).await.unwrap();
    assert_eq!(page.body_text, "");
    assert!(!page.body_uncertain);
}

#[test]
fn transport_builder_builds_without_network() {
    let t = confluence_transport("https://example.atlassian.net", "a@b.test", "token").unwrap();
    let _ = t; // construction only; no request is made here
}

/// Pilot finding, against the owner's REAL Confluence space: every
/// collection job failed with `transient: listing_incomplete: body contains 3
/// unknown node type(s)` and retried forever. Two separate bugs met here:
///
/// 1. Ordinary Confluence markup — task lists, emoticons, images, `<u>`,
///    `<sup>`, `colgroup` — was not recognized by the normalizer, so normal
///    pages were "uncertain".
/// 2. Body-render uncertainty was reported as `ListingIncomplete`, which
///    means "I do not know what else exists" and blocks the cursor. Unknown
///    markup inside a page body says nothing about the listing, and no
///    number of retries changes it: collection stalled permanently.
///
/// Uncertainty must stay VISIBLE (the page is still marked uncertain and
/// carries a gap) without pretending the listing was incomplete.
#[tokio::test]
async fn unknown_body_markup_is_content_uncertainty_not_an_incomplete_listing() {
    let body = "<p>Runbook</p>\
                <ac:task-list><ac:task><ac:task-id>1</ac:task-id>\
                <ac:task-status>incomplete</ac:task-status>\
                <ac:task-body>rotate the key</ac:task-body></ac:task></ac:task-list>\
                <p><u>underlined</u> and <sup>1</sup> and <ac:emoticon ac:name=\"smile\"/></p>\
                <table><colgroup><col/></colgroup><tbody><tr><td>cell</td></tr></tbody></table>";
    let t = base_transport().on(
        &page_path("2002"),
        200,
        json!({
            "id": "2002", "status": "current", "title": "Runbook",
            "spaceId": "11101", "parentId": "2001",
            "version": {"number": 4, "createdAt": "2026-09-20T10:05:00.000Z", "authorId": "712020:owner"},
            "ancestors": [{"id": "2001", "title": "Runbook (renamed)"}],
            "body": {"storage": {"value": body, "representation": "storage"}}
        }),
    );
    let page = connector(t)
        .observe_page("2002", Some("WIKI"), None)
        .await
        .unwrap();

    // Ordinary markup is understood: the text is extracted and nothing is
    // flagged as unknown.
    assert!(
        page.body_text.contains("rotate the key"),
        "task body text is extracted: {:?}",
        page.body_text
    );
    assert!(page.body_text.contains("underlined"));
    assert!(page.body_text.contains("cell"));
    assert!(
        !page.body_uncertain,
        "standard Confluence markup must not make a page uncertain"
    );
    assert!(
        !page
            .gaps
            .iter()
            .any(|g| matches!(g, Gap::ListingIncomplete { .. })),
        "no listing gap for a fully-read page: {:?}",
        page.gaps
    );

    // A genuinely unrecognized element stays visible — as CONTENT
    // uncertainty, which does not claim anything about the listing.
    let exotic = "<p>text</p><weird-widget data=\"x\">?</weird-widget>";
    let t = base_transport().on(
        &page_path("2002"),
        200,
        json!({
            "id": "2002", "status": "current", "title": "Runbook",
            "spaceId": "11101", "parentId": "2001",
            "version": {"number": 5, "createdAt": "2026-09-20T10:06:00.000Z", "authorId": "712020:owner"},
            "ancestors": [{"id": "2001", "title": "Runbook (renamed)"}],
            "body": {"storage": {"value": exotic, "representation": "storage"}}
        }),
    );
    let page = connector(t)
        .observe_page("2002", Some("WIKI"), None)
        .await
        .unwrap();
    assert!(
        page.body_uncertain,
        "an unrecognized element is uncertainty"
    );
    assert!(
        page.gaps
            .iter()
            .any(|g| matches!(g, Gap::ContentUncertain { .. })),
        "recorded as content uncertainty: {:?}",
        page.gaps
    );
    assert!(
        !page
            .gaps
            .iter()
            .any(|g| matches!(g, Gap::ListingIncomplete { .. })),
        "and NOT as an incomplete listing, which would stall collection forever: {:?}",
        page.gaps
    );
}

/// When NO page of a space can be read, the space's watermark does not move:
/// the next run tries those pages again. Seen live: every page read
/// came back "not found" through a server that had no page tool, the run
/// "succeeded" with nothing collected, and the watermark skipped the whole
/// space for good.
#[tokio::test]
async fn a_space_none_of_whose_pages_could_be_read_is_not_marked_read() {
    let t = base_transport()
        .on(
            &page_path("2001"),
            404,
            json!({"message": "Tool getConfluencePage not found"}),
        )
        .on(
            &page_path("2002"),
            404,
            json!({"message": "Tool getConfluencePage not found"}),
        )
        .on(
            &page_path("2003"),
            404,
            json!({"message": "Tool getConfluencePage not found"}),
        );
    let c = connector(t);
    let (items, gaps) = c.bootstrap().await.unwrap();
    assert!(items.is_empty());
    let cursor = c.bootstrap_cursor(&items);
    assert!(
        cursor
            .as_ref()
            .is_none_or(|c| !c.as_opaque().contains("WIKI")),
        "the watermark must not pass pages that were never read: {:?}",
        cursor.map(|c| c.as_opaque().to_string())
    );
    assert!(
        gaps.iter()
            .any(|g| format!("{g:?}").contains("no page of space WIKI could be read")),
        "{gaps:?}"
    );
}

/// every update of a page is
/// recorded with who made it, when, its message and its text; comments —
/// footer and inline — carry their text, author and time.
#[tokio::test]
async fn every_version_and_comment_is_recorded_with_who_and_when() {
    let t = base_transport()
        .on(&versions_path("2002"), 200, load("versions_2002.json"))
        .on(&inline_path("2002"), 200, load("inline_comments_2002.json"))
        .on(&user_path("712020:owner"), 200, load("user_owner.json"))
        .on(&user_path("712020:editor"), 200, load("user_editor.json"));
    let c = connector(t.clone());
    let (items, _) = c.bootstrap().await.unwrap();
    let page = &items
        .iter()
        .find(|i| i.content["id"] == "2002")
        .unwrap()
        .content;

    assert_eq!(page["version_author"], "Olive Owner", "{page:#}");
    let versions = page["versions"].as_array().expect("versions recorded");
    assert_eq!(versions.len(), 2, "{page:#}");
    assert_eq!(versions[0]["number"], 1, "oldest first");
    assert_eq!(versions[0]["author"], "Eddie Editor");
    assert_eq!(versions[0]["created_at"], "2026-09-17T10:05:00.000Z");
    assert_eq!(versions[0]["message"], "initial");
    assert!(versions[0]["body_text"]
        .as_str()
        .unwrap()
        .contains("p99 180ms"));
    assert_eq!(versions[1]["number"], 2);
    assert_eq!(versions[1]["author"], "Olive Owner");
    assert!(versions[1]["body_text"].as_str().unwrap().contains("310ms"));

    let comments = page["comments"].as_array().unwrap();
    let footer = comments.iter().find(|c| c["id"] == "31001").unwrap();
    assert_eq!(footer["author"], "Olive Owner");
    assert_eq!(footer["created"], "2026-09-17T10:30:00.000Z");
    assert!(footer["body_text"]
        .as_str()
        .unwrap()
        .contains("Confirmed on the replay harness"));
    let inline = comments.iter().find(|c| c["id"] == "41001").unwrap();
    assert_eq!(inline["inline"], true);
    assert_eq!(inline["author"], "Eddie Editor");
    assert!(inline["body_text"].as_str().unwrap().contains("backoff"));

    let asked = t.requested();
    assert!(
        !asked.iter().any(|p| p.contains("footer-comments?page-id=")),
        "the site-wide comment list is never used: {asked:?}"
    );
    assert_eq!(
        asked
            .iter()
            .filter(|p| p.starts_with("/wiki/rest/api/user"))
            .count(),
        2,
        "each person is looked up once: {asked:?}"
    );

    // Incremental: only the updates since the last collection.
    let page = c
        .observe_page_with_history("2002", Some("WIKI"), None, Some("2026-09-17T11:00:00.000Z"))
        .await
        .unwrap();
    assert_eq!(
        page.versions.iter().map(|v| v.number).collect::<Vec<_>>(),
        vec![2]
    );
}

fn replies_path(kind: &str, id: &str) -> String {
    format!("/wiki/api/v2/{kind}/{id}/children?body-format=storage&limit=50")
}

/// An agent reported that the Confluence tools did not show a page's inline
/// comments. They were read, but without the passage each is on or
/// whether it was resolved; replies — where a discussion is settled — were
/// never read; and only the first 50 of each kind.
#[tokio::test]
async fn inline_comments_carry_their_passage_and_every_comment_its_replies() {
    let t = base_transport()
        .on(
            &inline_path("2002"),
            200,
            json!({
                "results": [{
                    "id": "41001", "status": "current", "pageId": "2002",
                    "resolutionStatus": "resolved",
                    "properties": {"inlineMarkerRef": "m1", "inlineOriginalSelection": "a larger pool"},
                    "version": {"number": 1, "authorId": "712020:editor", "createdAt": "2026-09-17T12:30:00.000Z"},
                    "body": {"storage": {"representation": "storage",
                        "value": "<p>Why not a larger pool?</p>"}}
                }],
                "_links": {"next": "/wiki/api/v2/pages/2002/inline-comments?body-format=storage&limit=50&cursor=abc%3D"}
            }),
        )
        .on(
            &format!("{}&cursor=abc%3D", inline_path("2002")),
            200,
            json!({
                "results": [{
                    "id": "41002", "status": "current", "pageId": "2002",
                    "resolutionStatus": "open",
                    "properties": {"inlineOriginalSelection": "p99 310ms"},
                    "version": {"number": 1, "authorId": "712020:owner", "createdAt": "2026-09-18T09:00:00.000Z"},
                    "body": {"storage": {"representation": "storage", "value": "<p>Measured where?</p>"}}
                }],
                "_links": {}
            }),
        )
        .on(
            &replies_path("inline-comments", "41001"),
            200,
            json!({
                "results": [{
                    "id": "41011", "status": "current",
                    "version": {"number": 1, "authorId": "712020:owner", "createdAt": "2026-09-17T13:00:00.000Z"},
                    "body": {"storage": {"representation": "storage",
                        "value": "<p>Decision: backoff, not a larger pool — the pool hid the storm.</p>"}}
                }],
                "_links": {}
            }),
        )
        .on(
            &replies_path("footer-comments", "31001"),
            200,
            json!({
                "results": [{
                    "id": "31011", "status": "current",
                    "version": {"number": 1, "authorId": "712020:editor", "createdAt": "2026-09-17T11:00:00.000Z"},
                    "body": {"storage": {"representation": "storage",
                        "value": "<p>Agreed: we ship it on Tuesday.</p>"}}
                }],
                "_links": {}
            }),
        )
        .on(&user_path("712020:owner"), 200, load("user_owner.json"))
        .on(&user_path("712020:editor"), 200, load("user_editor.json"));
    let c = connector(t);
    let page = c.observe_page("2002", Some("WIKI"), None).await.unwrap();
    let by_id = |id: &str| {
        page.comments
            .iter()
            .find(|c| c.id == id)
            .unwrap_or_else(|| panic!("{id} in {:#?}", page.comments))
            .clone()
    };

    let first = by_id("41001");
    assert!(first.inline);
    assert_eq!(first.selection.as_deref(), Some("a larger pool"));
    assert_eq!(first.resolution.as_deref(), Some("resolved"));
    let second = by_id("41002");
    assert_eq!(second.selection.as_deref(), Some("p99 310ms"));
    let reply = by_id("41011");
    assert_eq!(reply.parent_id.as_deref(), Some("41001"));
    assert!(reply.inline, "a reply to an inline comment is inline too");
    assert_eq!(reply.author.as_deref(), Some("Olive Owner"));
    assert!(reply.body_text.contains("backoff, not a larger pool"));
    let footer_reply = by_id("31011");
    assert_eq!(footer_reply.parent_id.as_deref(), Some("31001"));
    assert!(footer_reply.body_text.contains("ship it on Tuesday"));
    assert!(
        !page
            .gaps
            .iter()
            .any(|g| format!("{g:?}").contains("inline-comments exceed one page")),
        "the next page was read: {:?}",
        page.gaps
    );
}
