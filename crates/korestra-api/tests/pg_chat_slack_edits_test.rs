// SPDX-License-Identifier: Apache-2.0
//! Slack messages people edit after posting: a
//! message says when it was edited, and `slack_read_channel` with
//! `changed_since` returns what was posted, edited or replied to since —
//! looking back for edits — and nothing that did not change.

use serde_json::json;

use korestra_api::chat::{chat_turn, ChatInput};

#[path = "support/chat_fixture.rs"]
mod chat_fixture;
#[path = "../../korestra-storage/tests/pg_retrieval_harness.rs"]
mod harness;
use chat_fixture::*;

fn changed(prompt: &str) -> String {
    match steps_so_far(prompt) {
        0 => tools(json!([
            {"tool": "slack_read_channel",
             "args": {"channel": "CEDIT", "changed_since": "2026-09-01"}}
        ])),
        _ => answer(json!([{"text": "Done.", "citation_ids": []}])),
    }
}

#[tokio::test]
async fn changed_since_returns_posted_edited_and_replied_to_messages_only() {
    let f = fixture().await;
    sqlx::query("UPDATE sources SET config = $1 WHERE id = $2")
        .bind(json!({"auth": "user", "include_dms": true}))
        .bind(f.slack_source)
        .execute(&f.pg.pool)
        .await
        .unwrap();
    let (svc, prompts) = model(changed);
    let live = FakeLive::default();
    chat_turn(
        turn(&f, Some((&svc, "fake")), Some(&live), None),
        &ChatInput {
            message: "What changed in the channel since September?".into(),
            history: vec![],
            include_sources: true,
            include_pending: false,
        },
    )
    .await
    .unwrap();

    let sent = prompts.lock().unwrap().clone();
    let system = &messages_of(&sent[0])[0].1;
    assert!(system.contains("changed_since"), "the tool guide names it");
    let results = &messages_of(&sent[1]).last().unwrap().1.clone();
    for present in ["NEWPOST-MARKER", "EDITED-MARKER", "THREADED-MARKER"] {
        assert!(results.contains(present), "{present} missing: {results}");
    }
    for absent in ["UNTOUCHED-MARKER", "ANCIENT-MARKER"] {
        assert!(!results.contains(absent), "{absent} present: {results}");
    }
    // An edited message says when; a thread with a new reply says so.
    assert!(results.contains("\"edited_at\":\"2026-09-"), "{results}");
    assert!(results.contains("\"latest_reply_at\""), "{results}");
}
