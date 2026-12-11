// SPDX-License-Identifier: Apache-2.0
//! Large workspaces and long histories.
//! Replay
//! only; no live calls.

use korestra_connector_http::ReplayTransport;
use korestra_connector_slack::{SlackClient, SlackConnector, SlackConnectorConfig};
use korestra_connectors::{Gap, SourceConnector};
use korestra_domain::TenantId;
use serde_json::json;

const CH: &str = "C100";

fn info(id: &str, name: &str) -> serde_json::Value {
    json!({"ok": true, "channel": {"id": id, "name": name, "is_private": false, "is_member": true}})
}

fn msg(ts: &str, text: &str) -> serde_json::Value {
    json!({"type": "message", "ts": ts, "user": "U1", "text": text})
}

fn connector(t: ReplayTransport, max: usize) -> SlackConnector<ReplayTransport> {
    let mut config = SlackConnectorConfig::new(vec![CH.to_string()], None);
    config.max_messages_per_channel = max;
    SlackConnector::new(SlackClient::new(t), TenantId::new(), config)
}

/// The reported "channel listing exceeds 51 pages": a source that names its
/// channels must never page through every channel in the workspace.
#[tokio::test]
async fn configured_channels_are_looked_up_without_listing_the_workspace() {
    let t = ReplayTransport::new()
        .on(&format!("/api/conversations.info?channel={CH}"), 200, info(CH, "general"))
        .on(
            &format!("/api/conversations.history?channel={CH}&limit=200"),
            200,
            json!({"ok": true, "has_more": false, "messages": [msg("1758000000.000100", "Decision: ship on Friday")]}),
        );
    let c = connector(t.clone(), 2000);
    let (items, gaps) = c.bootstrap().await.unwrap();
    assert_eq!(items.len(), 1, "{gaps:?}");
    assert!(gaps.is_empty(), "{gaps:?}");
    assert_eq!(items[0].content["channel_name"], "general");
    assert!(
        !t.requested()
            .iter()
            .any(|p| p.contains("conversations.list")),
        "no workspace listing: {:?}",
        t.requested()
    );
}

/// A history longer than one chunk: the newest chunk is kept, the run is
/// deferred (not failed), and the next run continues further back.
#[tokio::test]
async fn a_long_history_is_read_newest_first_in_chunks_and_continues_backwards() {
    let newest = "1758000200.000300";
    let older = "1758000100.000200";
    let t = ReplayTransport::new()
        .on(&format!("/api/conversations.info?channel={CH}"), 200, info(CH, "general"))
        .on(
            &format!("/api/conversations.history?channel={CH}&limit=200"),
            200,
            json!({"ok": true, "has_more": false, "messages": [msg(newest, "newest words"), msg(older, "older words")]}),
        )
        .on(
            &format!("/api/conversations.history?channel={CH}&limit=200&latest={newest}"),
            200,
            json!({"ok": true, "has_more": false, "messages": [msg(older, "older words")]}),
        )
        .on(
            &format!("/api/conversations.history?channel={CH}&limit=200&oldest={newest}"),
            200,
            json!({"ok": true, "has_more": false, "messages": []}),
        );
    let c = connector(t, 1);
    let (items, gaps) = c.bootstrap().await.unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].content["ts"], newest);
    assert!(
        gaps.iter().any(|g| matches!(g, Gap::Deferred { .. })),
        "{gaps:?}"
    );
    assert!(
        !gaps
            .iter()
            .any(|g| matches!(g, Gap::ListingIncomplete { .. })),
        "{gaps:?}"
    );
    let cursor = c
        .bootstrap_cursor(&items)
        .expect("a cursor to continue from");
    assert!(
        cursor.as_opaque().contains(&format!("{CH}#before")),
        "{}",
        cursor.as_opaque()
    );

    let page = c.changes(Some(&cursor)).await.unwrap();
    assert_eq!(page.items.len(), 1, "{:?}", page.gaps);
    assert_eq!(page.items[0].content["ts"], older);
    let next = page.cursor.unwrap();
    assert!(
        !next.as_opaque().contains("#before"),
        "the history is complete now: {}",
        next.as_opaque()
    );
    assert!(next.as_opaque().contains(newest), "{}", next.as_opaque());
}

/// Thread replies are fetched only for messages that have replies — one
/// request per message made a large channel take hours.
#[tokio::test]
async fn replies_are_read_only_for_messages_that_have_them() {
    let t = ReplayTransport::new()
        .on(&format!("/api/conversations.info?channel={CH}"), 200, info(CH, "general"))
        .on(
            &format!("/api/conversations.history?channel={CH}&limit=200"),
            200,
            json!({"ok": true, "has_more": false, "messages": [
                {"type": "message", "ts": "1758000000.000100", "user": "U1", "text": "parent", "thread_ts": "1758000000.000100", "reply_count": 1},
                msg("1758000100.000200", "no replies here")
            ]}),
        )
        .on(
            &format!("/api/conversations.replies?channel={CH}&ts=1758000000.000100&limit=200"),
            200,
            json!({"ok": true, "has_more": false, "messages": [
                {"type": "message", "ts": "1758000000.000100", "user": "U1", "text": "parent", "thread_ts": "1758000000.000100"},
                {"type": "message", "ts": "1758000050.000150", "user": "U2", "text": "a reply", "thread_ts": "1758000000.000100"}
            ]}),
        );
    let c = connector(t.clone(), 2000);
    let (items, gaps) = c.bootstrap().await.unwrap();
    assert_eq!(items.len(), 3, "{gaps:?}");
    let replies_calls = t
        .requested()
        .iter()
        .filter(|p| p.contains("conversations.replies"))
        .count();
    assert_eq!(replies_calls, 1, "{:?}", t.requested());
}

/// A user token lists only the conversations that person is in
/// (`users.conversations`), never the whole workspace.
#[tokio::test]
async fn a_personal_token_lists_only_its_own_conversations() {
    let t = ReplayTransport::new()
        .on(
            "/api/users.conversations?limit=200&types=public_channel,private_channel",
            200,
            json!({"ok": true, "channels": [{"id": CH, "name": "general", "is_private": false, "is_member": true}], "response_metadata": {"next_cursor": ""}}),
        )
        .on("/api/users.list?limit=200", 200, json!({"ok": true, "members": [], "response_metadata": {"next_cursor": ""}}))
        .on(
            &format!("/api/conversations.history?channel={CH}&limit=200"),
            200,
            json!({"ok": true, "has_more": false, "messages": [msg("1758000000.000100", "hello team")]}),
        );
    let c = SlackConnector::new(
        SlackClient::new(t.clone()),
        TenantId::new(),
        SlackConnectorConfig::new(vec![], None).with_user_token(false),
    );
    let (items, gaps) = c.bootstrap().await.unwrap();
    assert_eq!(items.len(), 1, "{gaps:?}");
    assert!(
        !t.requested()
            .iter()
            .any(|p| p.contains("conversations.list")),
        "{:?}",
        t.requested()
    );
}
