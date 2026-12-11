// SPDX-License-Identifier: Apache-2.0
//! A Slack source read with a user token:
//! every conversation they are in — channels, private channels and, only when
//! the owner configured `include_dms`, DMs and group DMs. Replay only; no
//! live calls.

use korestra_connector_http::ReplayTransport;
use korestra_connector_slack::{SlackClient, SlackConnector, SlackConnectorConfig};
use korestra_connectors::{ChangeCursor, Gap, SourceConnector};
use korestra_domain::TenantId;
use serde_json::json;

// Only the user's own conversations (`users.conversations`), never the
// whole workspace.
const WITH_DMS: &str =
    "/api/users.conversations?limit=200&types=public_channel,private_channel,mpim,im";
const WITHOUT_DMS: &str = "/api/users.conversations?limit=200&types=public_channel,private_channel";
const USERS: &str = "/api/users.list?limit=200";

fn history(channel: &str, oldest: Option<&str>) -> String {
    match oldest {
        Some(o) => format!("/api/conversations.history?channel={channel}&limit=200&oldest={o}"),
        None => format!("/api/conversations.history?channel={channel}&limit=200"),
    }
}

fn one_message(ts: &str, user: &str, text: &str) -> serde_json::Value {
    json!({"ok": true, "has_more": false, "messages": [{"type": "message", "ts": ts, "user": user, "text": text}]})
}

fn conversations(with_dms: bool) -> serde_json::Value {
    let mut list = vec![
        json!({"id": "C100", "name": "general", "is_private": false, "is_member": true}),
        // Public, but the person never joined it: reachable live, not collected.
        json!({"id": "C200", "name": "random", "is_private": false, "is_member": false}),
        json!({"id": "C300", "name": "leads", "is_private": true, "is_member": true}),
    ];
    if with_dms {
        list.push(json!({"id": "D400", "is_im": true, "user": "U2"}));
        list.push(json!({"id": "G500", "name": "mpdm-sam--alice--bob-1", "is_mpim": true, "is_member": true}));
    }
    json!({"ok": true, "channels": list, "response_metadata": {"next_cursor": ""}})
}

fn users() -> serde_json::Value {
    json!({"ok": true, "members": [
        {"id": "U1", "name": "sam", "real_name": "Sam", "profile": {"display_name": "Sam"}},
        {"id": "U2", "name": "alice", "real_name": "Alice", "profile": {"display_name": ""}},
        {"id": "U3", "name": "bob", "real_name": "Bob", "profile": {"display_name": "Bob"}}
    ], "response_metadata": {"next_cursor": ""}})
}

fn user_connector(t: ReplayTransport, include_dms: bool) -> SlackConnector<ReplayTransport> {
    SlackConnector::new(
        SlackClient::new(t),
        TenantId::new(),
        SlackConnectorConfig::new(vec![], None).with_user_token(include_dms),
    )
}

fn transport(with_dms: bool) -> ReplayTransport {
    ReplayTransport::new()
        .on(
            if with_dms { WITH_DMS } else { WITHOUT_DMS },
            200,
            conversations(with_dms),
        )
        .on(USERS, 200, users())
        .on(
            &history("C100", None),
            200,
            one_message("1.0001", "U1", "GENERAL-TEXT"),
        )
        // The private channel's history is unreadable: a gap, not a failed run.
        .on(
            &history("C300", None),
            200,
            json!({"ok": false, "error": "missing_scope"}),
        )
        .on(
            &history("D400", None),
            200,
            one_message("2.0001", "U2", "DM-TEXT"),
        )
        .on(
            &history("G500", None),
            200,
            one_message("3.0001", "U3", "GROUP-DM-TEXT"),
        )
}

#[tokio::test]
async fn a_user_token_collects_every_conversation_the_person_is_in_including_dms() {
    let c = user_connector(transport(true), true);
    let (items, gaps) = c
        .bootstrap()
        .await
        .expect("one unreadable conversation is not a failure");
    let texts: Vec<&str> = items
        .iter()
        .filter_map(|i| i.content["text"].as_str())
        .collect();
    assert!(texts.contains(&"GENERAL-TEXT"));
    assert!(texts.contains(&"DM-TEXT"));
    assert!(texts.contains(&"GROUP-DM-TEXT"));
    assert!(
        !items.iter().any(|i| i.content["channel"] == "C200"),
        "a public channel the person never joined is not collected"
    );
    assert!(
        // Unreadable with this token: recorded, and it does not hold the
        // rest of the source back (a retry cannot grant a scope).
        gaps.iter()
            .any(|g| matches!(g, Gap::Truncated { scope, .. } if scope.contains("C300"))),
        "{gaps:?}"
    );

    let dm = items
        .iter()
        .find(|i| i.content["text"] == "DM-TEXT")
        .unwrap();
    assert_eq!(dm.content["conversation_kind"], "im");
    assert_eq!(dm.content["channel_name"], "DM with Alice");
    let group = items
        .iter()
        .find(|i| i.content["text"] == "GROUP-DM-TEXT")
        .unwrap();
    assert_eq!(group.content["conversation_kind"], "mpim");
    assert_eq!(
        group.content["channel_name"],
        "group DM with Sam, Alice, Bob"
    );
    let channel = items
        .iter()
        .find(|i| i.content["text"] == "GENERAL-TEXT")
        .unwrap();
    assert!(
        channel.content.get("conversation_kind").is_none(),
        "a channel message keeps its old shape, so nothing already collected changes"
    );
    assert_eq!(channel.content["channel_name"], "general");
}

#[tokio::test]
async fn without_include_dms_a_user_token_never_lists_dms() {
    // Only the DM-free listing is registered: asking for im/mpim would 404.
    let c = user_connector(transport(false), false);
    let (items, _) = c.bootstrap().await.expect("bootstrap");
    assert!(items.iter().any(|i| i.content["text"] == "GENERAL-TEXT"));
    assert!(items
        .iter()
        .all(|i| i.content.get("conversation_kind").is_none()));
}

#[tokio::test]
async fn a_conversation_joined_after_the_first_run_is_picked_up() {
    let t = ReplayTransport::new()
        .on(WITH_DMS, 200, conversations(true))
        .on(USERS, 200, users())
        .on(
            &history("C100", Some("1.0001")),
            200,
            json!({"ok": true, "has_more": false, "messages": []}),
        )
        .on(
            &history("C300", None),
            200,
            json!({"ok": false, "error": "missing_scope"}),
        )
        .on(
            &history("D400", None),
            200,
            one_message("2.0001", "U2", "DM-TEXT"),
        )
        .on(
            &history("G500", None),
            200,
            one_message("3.0001", "U3", "GROUP-DM-TEXT"),
        );
    let c = user_connector(t, true);
    let cursor = ChangeCursor::from_opaque(&json!({"C100": "1.0001"}).to_string()).unwrap();
    let page = c.changes(Some(&cursor)).await.expect("changes");
    let texts: Vec<&str> = page
        .items
        .iter()
        .filter_map(|i| i.content["text"].as_str())
        .collect();
    assert!(
        texts.contains(&"DM-TEXT") && texts.contains(&"GROUP-DM-TEXT"),
        "{texts:?}"
    );
}
