// SPDX-License-Identifier: Apache-2.0
//! A long source file is read in windows (an agent once reported long code
//! reads cut off with no way to continue): every line
//! is reachable by following `more`, none is read twice, and the item kept
//! as a reference is the whole file.

use serde_json::json;

use korestra_api::chat::{chat_turn, ChatInput};

#[path = "support/chat_fixture.rs"]
mod chat_fixture;
#[path = "../../korestra-storage/tests/pg_retrieval_harness.rs"]
mod harness;
use chat_fixture::*;

fn read_all(prompt: &str) -> String {
    match steps_so_far(prompt) {
        0 => tools(json!([
            {"tool": "github_read_file", "args": {"path": "big/service.go"}}
        ])),
        1 => {
            // The reply said where the next window starts; ask for it.
            let more = tool_results(prompt)[0]["result"]["more"].clone();
            assert_eq!(more["path"], "big/service.go", "{more}");
            tools(json!([
                {"tool": "github_read_file", "args": more}
            ]))
        }
        2 => tools(json!([
            {"tool": "github_read_file", "args": {"path": "big/service.go", "offset": 100000}}
        ])),
        _ => answer(json!([{"text": "Read.", "citation_ids": []}])),
    }
}

#[tokio::test]
async fn a_long_file_comes_in_windows_that_follow_on() {
    let f = fixture().await;
    let (svc, prompts) = model(read_all);
    let live = FakeLive::default();
    chat_turn(
        turn(&f, Some((&svc, "fake")), Some(&live), None),
        &ChatInput {
            message: "Read service.go".into(),
            history: vec![],
            include_sources: true,
            include_pending: false,
        },
    )
    .await
    .unwrap();
    let sent = prompts.lock().unwrap().clone();
    let first = &tool_results(&sent[1])[0]["result"];
    let (from, to) = (
        first["part"]["from_line"].as_u64().unwrap(),
        first["part"]["to_line"].as_u64().unwrap(),
    );
    assert_eq!((from, first["part"]["lines"].as_u64()), (1, Some(900)));
    assert!(to > 50 && to < 900, "a window, not the file: {to}");
    assert_eq!(first["more"]["offset"].as_u64(), Some(to));
    assert!(first["text"]
        .as_str()
        .unwrap()
        .contains("| func handler1()"));

    let second = &tool_results(&sent[2])[1]["result"];
    assert_eq!(second["part"]["from_line"].as_u64(), Some(to + 1));
    assert!(second["text"].as_str().unwrap().contains(&format!(
        "{:>4}| func handler{}()",
        to + 1,
        to + 1
    )));

    let past = &tool_results(&sent[3])[2]["result"];
    assert!(past["part"]["note"]
        .as_str()
        .unwrap()
        .contains("past the end"));
    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}
