// SPDX-License-Identifier: Apache-2.0
//! What is under a Confluence folder or page, listed page after page.
//! The project agent
//! reported: "confluence_search with empty query and searching folder ID … did
//! not enumerate children. A read-only folder-child listing with pagination is
//! needed to verify every page under the linked … folder was covered."
//!
//! - `confluence_list_children` lists a linked folder's direct children
//!   (pages AND sub-folders) with a `more` cursor, and a sub-folder under it;
//! - it stays inside the link: a page beside the folder, or another space, is
//!   refused before anything under it is listed.

use serde_json::json;
use uuid::Uuid;

use korestra_api::chat::{chat_turn, ChatInput};

#[path = "support/chat_fixture.rs"]
mod chat_fixture;
#[path = "../../korestra-storage/tests/pg_retrieval_harness.rs"]
mod harness;
use chat_fixture::*;

async fn link_folder(f: &Fixture) {
    sqlx::query(
        "INSERT INTO project_links (tenant_id, project_id, id, url, provider, container, kind,
                                    page_id, label, created_at)
         VALUES ($1, $2, $3, 'https://acme.atlassian.net/wiki/spaces/ENG/folder/77',
                 'confluence', 'ENG', 'confluence_folder', '77', 'Refunds', NOW())",
    )
    .bind(f.ctx.tenant_id.as_uuid())
    .bind(f.project.as_uuid())
    .bind(Uuid::new_v4())
    .execute(&f.pg.pool)
    .await
    .unwrap();
}

fn lister(prompt: &str) -> String {
    match steps_so_far(prompt) {
        0 => tools(json!([
            {"tool": "confluence_list_children", "args": {"id": "77"}},
            {"tool": "confluence_list_children", "args": {"id": "123"}},
            {"tool": "confluence_list_children", "args": {"id": "500"}}
        ])),
        1 => {
            // Follow "more" and the sub-folder, as the guide says.
            let more = tool_results(prompt)
                .into_iter()
                .find(|r| r["args"]["id"] == "77")
                .map(|r| r["result"]["more"][0].clone())
                .expect("the folder's first page says there is more");
            tools(json!([
                {"tool": "confluence_list_children", "args": more},
                {"tool": "confluence_list_children", "args": {"id": "90"}}
            ]))
        }
        _ => answer(json!([{"text": "Done.", "citation_ids": []}])),
    }
}

#[tokio::test]
async fn a_linked_folder_is_listed_page_after_page_and_nothing_outside_it() {
    let f = fixture().await;
    link_folder(&f).await;
    let (svc, prompts) = model(lister);
    let live = FakeLive::default();
    chat_turn(
        turn(&f, Some((&svc, "fake")), Some(&live), None),
        &ChatInput {
            message: "Which pages are in the Refunds folder?".into(),
            history: vec![],
            include_sources: true,
            include_pending: false,
        },
    )
    .await
    .unwrap();

    let sent = prompts.lock().unwrap().clone();
    let system = &messages_of(&sent[0])[0].1;
    assert!(
        system.contains("confluence_list_children"),
        "the tool is offered"
    );
    let results: Vec<serde_json::Value> = sent.iter().flat_map(|p| tool_results(p)).collect();
    let of = |id: &str, cursor: Option<&str>| {
        results
            .iter()
            .find(|r| {
                r["tool"] == "confluence_list_children"
                    && r["args"]["id"] == id
                    && r["args"]["cursor"].as_str() == cursor
            })
            .cloned()
            .unwrap_or_else(|| panic!("no listing of {id} {cursor:?} in {results:#?}"))
    };
    let ids = |r: &serde_json::Value| -> Vec<String> {
        r["result"]["children"]
            .as_array()
            .unwrap_or_else(|| panic!("children in {r}"))
            .iter()
            .map(|c| {
                format!(
                    "{}:{}",
                    c["type"].as_str().unwrap(),
                    c["id"].as_str().unwrap()
                )
            })
            .collect()
    };
    let first = of("77", None);
    assert_eq!(ids(&first), ["page:78", "folder:90"], "{first}");
    assert_eq!(
        first["result"]["more"],
        json!([{"id": "77", "cursor": "c2"}])
    );
    let second = of("77", Some("c2"));
    assert_eq!(ids(&second), ["page:79"]);
    assert!(second["result"].get("more").is_none(), "{second}");
    assert_eq!(
        ids(&of("90", None)),
        ["page:80"],
        "a sub-folder of the link"
    );

    for (id, why) in [
        ("123", "outside the linked page/folder"),
        ("500", "outside this project's Confluence"),
    ] {
        let r = of(id, None);
        assert!(
            r["result"]["error"].as_str().unwrap_or("").contains(why),
            "{id}: {r}"
        );
    }
    let called = live.called();
    assert!(
        !called
            .iter()
            .any(|c| c.starts_with("confluence_children")
                && (c.contains(" 123") || c.contains(" 500"))),
        "nothing outside the link is listed: {called:?}"
    );

    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}
