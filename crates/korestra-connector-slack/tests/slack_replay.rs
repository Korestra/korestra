// SPDX-License-Identifier: Apache-2.0
//! Replay tests: deterministic Slack negatives with no live calls.
//! Live sandbox coverage is in `live_sandbox.rs` (opt-in via `KORESTRA_SLACK_LIVE=1`)
//! and is BLOCKED until Slack workspace/bot credentials are provided.

use korestra_connector_http::ReplayTransport;
use korestra_connector_slack::{
    slack_transport, slack_transport_at, SlackClient, SlackConnector, SlackConnectorConfig,
};
use korestra_connectors::{ChangeCursor, Gap, ProviderItemStamp, SourceConnector};
use korestra_domain::TenantId;
use serde_json::Value;

const TEAM_A: &str = "TAAA1111";
const TEAM_B: &str = "TBBB2222";
const CH_GENERAL: &str = "C001GENERAL";
const CH_PRIVATE: &str = "C002PRIVATE";

fn json(s: &str) -> Value {
    serde_json::from_str(s).unwrap()
}

fn channels_path() -> &'static str {
    "/api/conversations.list?limit=200&types=public_channel,private_channel"
}

fn history_path(channel: &str, oldest: Option<&str>) -> String {
    match oldest {
        Some(o) => format!("/api/conversations.history?channel={channel}&limit=200&oldest={o}"),
        None => format!("/api/conversations.history?channel={channel}&limit=200"),
    }
}

fn replies_path(channel: &str, ts: &str) -> String {
    format!("/api/conversations.replies?channel={channel}&ts={ts}&limit=200")
}

fn channels_fixture() -> Value {
    // One public channel the bot is a member of, one private channel it is not
    // (workspace-app visibility, not org-wide).
    json(include_str!("fixtures/channels_list.json"))
}

/// `conversations.info` answers for every channel in a listing fixture:
/// configured channels are looked up one by one, never by listing the
/// workspace.
fn with_info(mut t: ReplayTransport, listing: &Value) -> ReplayTransport {
    for ch in listing["channels"].as_array().into_iter().flatten() {
        let id = ch["id"].as_str().unwrap_or_default();
        t = t.on(
            &format!("/api/conversations.info?channel={id}"),
            200,
            serde_json::json!({"ok": true, "channel": ch}),
        );
    }
    t
}

fn base_transport() -> ReplayTransport {
    use ReplayTransport as T;
    with_info(T::new(), &channels_fixture())
        .on(channels_path(), 200, channels_fixture())
        .on(
            &history_path(CH_GENERAL, None),
            200,
            json(include_str!("fixtures/history_general.json")),
        )
        .on(
            &replies_path(CH_GENERAL, "1758000000.000100"),
            200,
            json(include_str!("fixtures/replies_general.json")),
        )
        .on(
            // Slack returns the parent alone for a message with no thread.
            &replies_path(CH_GENERAL, "1758000100.000200"),
            200,
            json(include_str!("fixtures/replies_bot.json")),
        )
        .on(
            &history_path(CH_PRIVATE, None),
            200,
            serde_json::json!({"ok": false, "error": "not_in_channel"}),
        )
}

fn connector(t: ReplayTransport, channels: Vec<&str>) -> SlackConnector<ReplayTransport> {
    SlackConnector::new(
        SlackClient::new(t),
        TenantId::new(),
        SlackConnectorConfig::new(
            channels.into_iter().map(String::from).collect(),
            Some(TEAM_A.to_string()),
        ),
    )
}

#[tokio::test]
async fn bootstrap_collects_selected_channel_with_full_thread() {
    let c = connector(base_transport(), vec![CH_GENERAL]);
    let (items, gaps) = c.bootstrap().await.unwrap();
    // 2 top-level messages + 2 thread replies (full-thread reconciliation).
    assert_eq!(
        items.len(),
        4,
        "got {:?}",
        items
            .iter()
            .map(|i| i.content["ts"].clone())
            .collect::<Vec<_>>()
    );
    assert!(gaps.is_empty(), "clean fixture has no gaps: {gaps:?}");

    // Thread linkage preserved: replies carry the parent thread_ts.
    let replies: Vec<&Value> = items
        .iter()
        .filter(|i| i.content["is_thread_reply"] == true)
        .map(|i| &i.content)
        .collect();
    assert_eq!(replies.len(), 2);
    for r in replies {
        assert_eq!(r["thread_ts"], "1758000000.000100");
        assert_eq!(r["channel"], CH_GENERAL);
    }

    // Native version = ts + content hash (never the timestamp alone).
    let top = items
        .iter()
        .find(|i| i.content["ts"] == "1758000000.000100")
        .unwrap();
    assert!(top.native_version.starts_with("1758000000.000100#"));
    assert_ne!(top.native_version, "1758000000.000100");

    // Each message is individually attributed (no aggregate synthesis).
    for item in &items {
        assert!(
            item.content.get("user").is_some() || item.content.get("bot_id").is_some(),
            "every message keeps its author: {:?}",
            item.content
        );
    }
}

#[tokio::test]
async fn no_inferred_consensus_is_ever_synthesized() {
    let c = connector(base_transport(), vec![CH_GENERAL]);
    let (items, _) = c.bootstrap().await.unwrap();
    for item in &items {
        let keys: Vec<String> = item.content.as_object().unwrap().keys().cloned().collect();
        for banned in ["consensus", "summary", "agreed", "decision_summary"] {
            assert!(
                !keys.contains(&banned.to_string()),
                "connector must not synthesize `{banned}`: content keys {keys:?}"
            );
        }
    }
}

#[tokio::test]
async fn private_channel_denied_is_membership_gap_not_deletion() {
    let c = connector(base_transport(), vec![CH_GENERAL, CH_PRIVATE]);
    let (items, gaps) = c.bootstrap().await.unwrap();
    // Only the public channel's messages are present.
    assert!(items.iter().all(|i| i.content["channel"] != CH_PRIVATE));
    // The denial is explicit: membership gap for the private channel.
    let joined = format!("{gaps:?}");
    assert!(
        joined.contains("membership") && joined.contains(CH_PRIVATE),
        "membership/retention gaps must be shown, got {joined}"
    );
    // And it is uncertainty, never a deletion assertion.
    assert!(items.iter().all(|i| !i.deleted));
}

#[tokio::test]
async fn rate_limited_is_distinct_from_denied_and_surfaces_retry_after() {
    // Bootstrap lists channels first; the throttle hits the history call.
    let t = with_info(ReplayTransport::new(), &channels_fixture())
        .on(channels_path(), 200, channels_fixture())
        .on_with_headers(
            &history_path(CH_GENERAL, None),
            429,
            &[("retry-after", "30")],
            serde_json::json!({"ok": false, "error": "ratelimited"}),
        );
    let c = connector(t, vec![CH_GENERAL]);
    let err = c.bootstrap().await.unwrap_err();
    let rendered = format!("{err}");
    assert!(
        rendered.contains("rate limited") && rendered.contains("30"),
        "429 must surface Retry-After, got {rendered}"
    );
    // And it is NOT an access denial.
    assert!(!rendered.contains("denied"), "got {rendered}");
}

#[tokio::test]
async fn old_thread_new_reply_collected_in_incremental_changes() {
    // Cursor watermark at the last bootstrap observation: the only new thing
    // at the source is a reply to an OLD parent (1758000000.000100).
    let watermark = "1758000000.000100";
    let t = base_transport()
        .on(
            &history_path(CH_GENERAL, Some(watermark)),
            200,
            json(include_str!("fixtures/history_new_reply.json")),
        )
        .on(
            // The current thread at re-read time: parent + 2 old replies + the
            // new one (the whole thread is what the guarantee returns).
            &replies_path(CH_GENERAL, "1758000000.000100"),
            200,
            json(include_str!("fixtures/replies_general_new_reply.json")),
        );
    let c = connector(t, vec![CH_GENERAL]);
    let cursor =
        ChangeCursor::from_opaque(&format!("{{\"{CH_GENERAL}\":\"{watermark}\"}}")).unwrap();
    let page = c.changes(Some(&cursor)).await.unwrap();
    // The old-thread guarantee: a new reply to an old parent re-reads the WHOLE
    // thread — parent, both sibling replies, and the triggering new reply.
    assert_eq!(
        page.items.len(),
        4,
        "got {:?}",
        page.items
            .iter()
            .map(|i| i.content["ts"].clone())
            .collect::<Vec<_>>()
    );
    let reply = page
        .items
        .iter()
        .find(|i| i.content["ts"] == "1758001200.000300")
        .unwrap();
    assert_eq!(reply.content["thread_ts"], "1758000000.000100");
    assert!(
        page.items
            .iter()
            .any(|i| i.content["ts"] == "1758000000.000100"),
        "parent is included for thread context"
    );
    assert!(
        page.items
            .iter()
            .any(|i| i.content["ts"] == "1758000050.000110"),
        "sibling replies are re-collected (full-thread guarantee)"
    );
    // Cursor advances to the new watermark.
    let next = page.cursor.unwrap();
    assert!(next.as_opaque().contains("1758001200.000300"));
}

#[tokio::test]
async fn deleted_message_is_gap_and_history_retained() {
    // Previous observation knew a message that the source no longer returns
    // (it was deleted between observations).
    let t = base_transport().on(
        &history_path(CH_GENERAL, None),
        200,
        json(include_str!("fixtures/history_after_delete.json")),
    );
    let c2 = SlackConnector::new(
        SlackClient::new(t),
        TenantId::new(),
        SlackConnectorConfig::new(vec![CH_GENERAL.to_string()], Some(TEAM_A.to_string())),
    );
    let known = vec![ProviderItemStamp {
        identity: korestra_connectors::ProviderIdentity::new(
            TenantId::new(),
            "slack",
            &format!("slack:{TEAM_A}"),
            &format!("{CH_GENERAL}:1759000000.000900"),
        ),
        native_version: "1759000000.000900#deadbeefdeadbeef".into(),
    }];
    let report = c2.reconcile(&known).await.unwrap();
    assert!(
        report.items_deleted.is_empty(),
        "polling has no deletion tombstones; disappearance is a gap"
    );
    let joined = format!("{:?}", report.gaps);
    assert!(
        joined.contains("no longer present") && joined.contains("1759000000.000900"),
        "deleted message must be an explicit gap, got {joined}"
    );
}

#[tokio::test]
async fn workspace_app_team_boundary_is_enforced() {
    // A channel observed from another team (org/distributed app context) is
    // NEVER attributed to the configured workspace account. Discovery mode
    // (empty explicit list) makes the foreign-team channel a target so the
    // boundary actually runs.
    // With no channel list the source reads what the app is a member of
    // (`users.conversations`), never the whole workspace.
    let t = base_transport().on(
        "/api/users.conversations?limit=200&types=public_channel,private_channel",
        200,
        json(include_str!("fixtures/channels_list_org.json")),
    );
    let c = connector(t, vec![]);
    let (items, gaps) = c.bootstrap().await.unwrap();
    // The other-team channel is skipped with an explicit gap.
    let joined = format!("{gaps:?}");
    assert!(
        joined.contains("team") && joined.contains(TEAM_B),
        "cross-team observation must be an explicit gap, got {joined}"
    );
    for item in &items {
        assert_eq!(
            item.identity.account,
            format!("slack:{TEAM_A}"),
            "no cross-team namespace mixing"
        );
    }
}

#[tokio::test]
async fn changes_without_cursor_requires_bootstrap() {
    let c = connector(base_transport(), vec![CH_GENERAL]);
    let page = c.changes(None).await.unwrap();
    assert!(page.items.is_empty());
    assert!(!page.complete);
    assert!(page
        .gaps
        .iter()
        .any(|g| matches!(g, Gap::CursorUnavailable { .. })));
}

#[tokio::test]
async fn edited_message_is_a_distinct_revision() {
    let c = connector(base_transport(), vec![CH_GENERAL]);
    let before_items = c.bootstrap().await.unwrap().0;
    let before = before_items
        .iter()
        .find(|i| i.content["ts"] == "1758000000.000100")
        .unwrap()
        .native_version
        .clone();

    let t = base_transport().on(
        &history_path(CH_GENERAL, None),
        200,
        json(include_str!("fixtures/history_edited.json")),
    );
    // Slack always includes thread parents in replies output; register the
    // bot parent so the edited fetch stays within this fixture set.
    let t = t.on(
        &replies_path(CH_GENERAL, "1758000100.000200"),
        200,
        json(include_str!("fixtures/replies_general.json")),
    );
    let c2 = SlackConnector::new(
        SlackClient::new(t),
        TenantId::new(),
        SlackConnectorConfig::new(vec![CH_GENERAL.to_string()], Some(TEAM_A.to_string())),
    );
    let after_items = c2.bootstrap().await.unwrap().0;
    let after = after_items
        .iter()
        .find(|i| i.content["ts"] == "1758000000.000100")
        .unwrap();
    // Same ts, edited text => distinct native version via the content hash.
    assert_ne!(after.native_version, before);
    assert!(after.content["edited"].as_bool().unwrap());
}

#[test]
fn manifest_publishes_dms_off_and_no_deletion_tombstones() {
    let c = connector(base_transport(), vec![CH_GENERAL]);
    let caps = c.capabilities();
    caps.validate().unwrap();
    assert!(
        !caps.features.deletes,
        "polling never asserts provider tombstones"
    );
    let joined = caps.limitations.join("\n");
    assert!(joined.contains("DM"), "DMs-off must be published");
    assert!(
        joined.contains("consensus"),
        "no-inferred-consensus must be published"
    );
    assert!(
        joined.to_lowercase().contains("retention"),
        "retention limits must be published"
    );
}

#[test]
fn conversations_list_never_requests_dm_types() {
    // The request path is part of the published behavior: only public/private
    // channels are listed — never im / mpim. (Match on the `types` param
    // value; "limit" happens to contain the letters "im".)
    let types = channels_path()
        .split("types=")
        .nth(1)
        .unwrap_or("")
        .to_string();
    assert!(types.contains("public_channel"));
    assert!(!types.contains("im,"), "mpim must never be requested");
    assert!(!types.contains("=im"), "im must never be requested");
}

#[test]
fn transport_builder_requires_a_token() {
    let t = slack_transport("xoxb-token").unwrap();
    let _ = t; // construction only; no request is made here
}

#[tokio::test]
async fn custom_base_url_routes_requests_to_that_host() {
    // The live-sandbox override seam (SLACK_URL): requests must hit the
    // custom base, here a one-shot loopback HTTP server, not slack.com.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let body = serde_json::json!({
        "ok": true,
        "channels": [
            {"id": "C1LOOP", "name": "general", "is_private": false, "is_member": true,
             "context_team_id": "TAAA1111"}
        ]
    })
    .to_string();
    let server = std::thread::spawn(move || {
        use std::io::{Read, Write};
        let (mut stream, _) = listener.accept().unwrap();
        let mut buf = [0u8; 1024];
        let _ = stream.read(&mut buf);
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        stream.write_all(resp.as_bytes()).unwrap();
    });
    let transport = slack_transport_at(&format!("http://{addr}"), "xoxb-test").unwrap();
    let c = SlackConnector::new(
        SlackClient::new(transport),
        TenantId::new(),
        SlackConnectorConfig::new(vec!["C1LOOP".to_string()], Some(TEAM_A.to_string())),
    );
    let (channels, gaps) = c.list_channels().await.unwrap();
    server.join().unwrap();
    assert!(gaps.is_empty(), "one-shot page is complete: {gaps:?}");
    assert_eq!(channels.len(), 1, "request must reach the custom base");
    assert_eq!(channels[0].name, "general");
}

/// a message says who wrote
/// it by name, for the references. Without `users:read` the id stays.
#[tokio::test]
async fn a_message_names_its_author() {
    let t = base_transport().on(
        "/api/users.list?limit=200",
        200,
        serde_json::json!({"ok": true, "members": [
            {"id": "U1ALICE", "name": "alice", "real_name": "Alice Park",
             "profile": {"display_name": "Alice Park"}},
            {"id": "U2BOB", "name": "bob", "real_name": "Bob Stone", "profile": {"display_name": ""}}
        ], "response_metadata": {"next_cursor": ""}}),
    );
    let c = connector(t, vec![CH_GENERAL]);
    let (items, _) = c.bootstrap().await.unwrap();
    let by = |user: &str| {
        items
            .iter()
            .find(|i| i.content["user"] == user)
            .map(|i| i.content["user_name"].clone())
    };
    assert_eq!(by("U1ALICE"), Some(Value::String("Alice Park".into())));
    assert_eq!(by("U2BOB"), Some(Value::String("Bob Stone".into())));
    // Nobody listed: no name is invented.
    assert!(matches!(by("U3CAROL"), Some(Value::Null) | None));

    let c = connector(base_transport(), vec![CH_GENERAL]);
    let (items, _) = c.bootstrap().await.unwrap();
    assert!(
        items.iter().all(|i| i.content.get("user_name").is_none()),
        "no directory, no names: the recorded shape is unchanged"
    );
}
