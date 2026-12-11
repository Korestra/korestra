// SPDX-License-Identifier: Apache-2.0
//! Live sandbox (OPT-IN): runs against the owner-authorized site when
//! `KORESTRA_CONFLUENCE_LIVE=1` and reads credentials from `ATLASSIAN_SITE`,
//! `ATLASSIAN_EMAIL`, `ATLASSIAN_TOKEN`. Skipped (ok, 0 assertions) otherwise.
//!
//! Assertions pin the observed live content created for this task:
//! space WIKI "Korestra Trading Sandbox" with the runbook hierarchy, one edited
//! page (v2), a footer comment, a label, and an explicit-gap behavior check.

use korestra_connector_confluence::{
    confluence_transport, ConfluenceClient, ConfluenceConnector, ConfluenceConnectorConfig,
    PROVIDER,
};
use korestra_connectors::SourceConnector;
use korestra_domain::TenantId;

fn env(name: &str) -> Option<String> {
    korestra_domain::environment::var(name)
        .ok()
        .filter(|v| !v.trim().is_empty())
}

#[tokio::test]
async fn live_sandbox_observes_real_content() {
    let Ok(live) = korestra_domain::environment::var("KORESTRA_CONFLUENCE_LIVE") else {
        eprintln!("live_sandbox: KORESTRA_CONFLUENCE_LIVE not set; skipping (offline by default)");
        return;
    };
    if live.trim().is_empty() || live.trim() == "0" {
        eprintln!("live_sandbox: KORESTRA_CONFLUENCE_LIVE is unset/empty; skipping");
        return;
    }
    let (Some(site), Some(email), Some(token)) = (
        env("ATLASSIAN_SITE"),
        env("ATLASSIAN_EMAIL"),
        env("ATLASSIAN_TOKEN"),
    ) else {
        panic!("KORESTRA_CONFLUENCE_LIVE=1 but ATLASSIAN_SITE/EMAIL/TOKEN are missing");
    };

    let transport = confluence_transport(&site, &email, &token).expect("live transport builds");
    let connector = ConfluenceConnector::new(
        ConfluenceClient::new(transport),
        TenantId::new(),
        ConfluenceConnectorConfig::new(vec!["WIKI".into()]),
    );

    // Discovery: the sandbox space is visible, namespaced under its key.
    let found = connector.discover().await.expect("discover");
    assert!(
        found.iter().any(|s| s.account == "confluence:WIKI"),
        "WIKI must be discovered, got {:?}",
        found.iter().map(|s| &s.account).collect::<Vec<_>>()
    );

    // Full bootstrap over the live space.
    let (items, gaps) = connector.bootstrap().await.expect("bootstrap");
    let by_id = |id: &str| items.iter().find(|i| i.content["id"] == id).cloned();

    let runbook = by_id("557057").expect("runbook page observed");
    assert_eq!(runbook.identity.account, "confluence:WIKI");
    assert_eq!(runbook.identity.provider, PROVIDER);
    assert_eq!(runbook.content["space_key"], "WIKI");
    let body = runbook.content["body_text"].as_str().unwrap();
    assert!(
        body.contains("Trading Ops Runbook"),
        "normalized body: {body:?}"
    );
    assert!(!body.contains('<'), "inert text only: {body:?}");

    // The edited latency page: version 2 + content hash => distinct revision.
    let latency = by_id("589825").expect("latency page observed");
    assert_eq!(latency.content["version_number"], 2);
    let nv = latency.native_version.as_str();
    assert!(nv.starts_with("v2#"), "native version was {nv}");
    assert_eq!(latency.content["parent_id"], "557057");
    // Renamed/renamed-back ancestor title is observed verbatim.
    assert!(latency.content["parent_title"].as_str().is_some());
    assert_eq!(
        latency.content["comment_total"].as_u64(),
        Some(1),
        "live footer comment must be observed"
    );
    assert!(
        latency.content["labels"]
            .as_array()
            .map(|l| l.iter().any(|x| x["name"] == "latency"))
            .unwrap_or(false),
        "live label must be observed"
    );

    // Manifest still pins read-only/no-delete behavior live.
    let caps = connector.capabilities();
    assert!(!caps.features.deletes);
    assert!(caps.features.acls);

    // Cursor is derivable from the live observations and changes() honors it.
    let cursor = connector
        .bootstrap_cursor(&items)
        .expect("live watermark derivable");
    let page = connector.changes(Some(&cursor)).await.expect("changes");
    assert!(page.complete, "complete listing behind the watermark");

    // A stale cursor sees the edited page as a delta.
    let stale =
        korestra_connectors::ChangeCursor::from_opaque("{\"WIKI\":\"2026-01-01T00:00:00.000Z\"}")
            .unwrap();
    let page = connector
        .changes(Some(&stale))
        .await
        .expect("stale changes");
    assert!(
        page.items.iter().any(|i| i.content["id"] == "589825"),
        "the v2 edit must appear in an incremental run"
    );

    // Structural honesty: every observed item is an upsert candidate, none is
    // a tombstone; unknowns stay explicit as gaps (restriction endpoint is
    // absent on this plan => AclPartial gaps are expected and recorded).
    assert!(items.iter().all(|i| !i.deleted));
    eprintln!(
        "live_sandbox: {} items, {} gaps (WIKI)",
        items.len(),
        gaps.len()
    );
}
