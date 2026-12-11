// SPDX-License-Identifier: Apache-2.0
//! Every Slack listing is read to its end, page by page:
//! people past
//! the 20th page, conversations past the per-run bound (the rest on the next
//! runs), and a thread continued after its last reply read. Replay only; no
//! live calls.

use korestra_connector_http::ReplayTransport;
use korestra_connector_slack::{SlackClient, SlackConnector, SlackConnectorConfig};
use korestra_connectors::{Gap, SourceConnector};
use korestra_domain::TenantId;
use serde_json::json;

const MINE: &str = "/api/users.conversations?limit=200&types=public_channel,private_channel";
const USERS: &str = "/api/users.list?limit=200";

fn msg(ts: &str, text: &str) -> serde_json::Value {
    json!({"type": "message", "ts": ts, "user": "U1", "text": text})
}

fn page(messages: Vec<serde_json::Value>) -> serde_json::Value {
    json!({"ok": true, "has_more": false, "messages": messages})
}

/// A workspace with more than 20 pages of people: the owner saw names
/// missing from messages written by people listed late.
#[tokio::test]
async fn people_are_listed_past_the_twentieth_page() {
    let mut t = ReplayTransport::new();
    for n in 0..25 {
        let path = match n {
            0 => USERS.to_string(),
            n => format!("{USERS}&cursor=c{n}"),
        };
        let next = if n == 24 {
            String::new()
        } else {
            format!("c{}", n + 1)
        };
        t = t.on(
            &path,
            200,
            json!({"ok": true, "members": [
                {"id": format!("U{n}"), "name": format!("p{n}"), "real_name": format!("Person {n}")}
            ], "response_metadata": {"next_cursor": next}}),
        );
    }
    let c = SlackConnector::new(
        SlackClient::new(t),
        TenantId::new(),
        SlackConnectorConfig::new(vec![], None).with_user_token(false),
    );
    let people = c.users_list().await.unwrap();
    assert_eq!(people.len(), 25, "every page of people was read");
    assert_eq!(people["U24"].1, "Person 24");
}

/// More conversations than one run reads: the next run continues with the
/// ones not read yet, instead of re-reading the same first ones forever.
#[tokio::test]
async fn conversations_past_the_per_run_bound_are_read_on_the_next_run() {
    let t = ReplayTransport::new()
        .on(
            MINE,
            200,
            json!({"ok": true, "channels": [
                {"id": "C1", "name": "one", "is_member": true},
                {"id": "C2", "name": "two", "is_member": true},
                {"id": "C3", "name": "three", "is_member": true}
            ], "response_metadata": {"next_cursor": ""}}),
        )
        .on(USERS, 200, json!({"ok": true, "members": []}))
        .on(
            "/api/conversations.history?channel=C1&limit=200",
            200,
            page(vec![msg("1.1", "one words")]),
        )
        .on(
            "/api/conversations.history?channel=C2&limit=200",
            200,
            page(vec![msg("2.1", "two words")]),
        )
        .on(
            "/api/conversations.history?channel=C3&limit=200",
            200,
            page(vec![msg("3.1", "THIRD-CONVERSATION words")]),
        )
        .on(
            "/api/conversations.history?channel=C1&limit=200&oldest=1.1",
            200,
            page(vec![]),
        );
    let mut config = SlackConnectorConfig::new(vec![], None).with_user_token(false);
    config.max_conversations = 2;
    let c = SlackConnector::new(SlackClient::new(t), TenantId::new(), config);

    let (first, gaps) = c.bootstrap().await.unwrap();
    let read = |items: &[korestra_connectors::NormalizedItem]| -> Vec<String> {
        items
            .iter()
            .map(|i| i.content["channel"].as_str().unwrap_or("").to_string())
            .collect()
    };
    assert_eq!(read(&first), vec!["C1", "C2"]);
    assert!(
        gaps.iter()
            .any(|g| matches!(g, Gap::Deferred { scope, .. } if scope == "conversations")),
        "the rest is deferred, not dropped: {gaps:?}"
    );
    let cursor = c.bootstrap_cursor(&first).expect("a cursor");

    let next = c.changes(Some(&cursor)).await.unwrap();
    assert!(
        read(&next.items).contains(&"C3".to_string()),
        "the conversation past the bound was read on the next run: {:?} {:?}",
        read(&next.items),
        next.gaps
    );
}

/// A thread longer than one read continues after the last reply read.
#[tokio::test]
async fn a_thread_continues_after_the_last_reply_read() {
    let t = ReplayTransport::new().on(
        "/api/conversations.replies?channel=C1&ts=5.0&limit=200&oldest=5.2",
        200,
        json!({"ok": true, "has_more": false, "messages": [
            msg("5.0", "the parent again"),
            msg("5.3", "reply three"),
            msg("5.4", "reply four"),
            msg("5.5", "reply five")
        ]}),
    );
    let c = SlackConnector::new(
        SlackClient::new(t),
        TenantId::new(),
        SlackConnectorConfig::new(vec![], None),
    );
    let chunk = c
        .thread_range("C1", None, "5.0", Some("5.2"), 2)
        .await
        .unwrap();
    let ts: Vec<&str> = chunk.messages.iter().map(|m| m.ts.as_str()).collect();
    assert_eq!(ts, vec!["5.3", "5.4"], "no parent, oldest first");
    assert_eq!(chunk.continue_after.as_deref(), Some("5.4"));
}
