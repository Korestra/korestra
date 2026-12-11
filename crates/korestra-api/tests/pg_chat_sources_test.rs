// SPDX-License-Identifier: Apache-2.0
//! A citation says where it comes from in words and links to the original
//! (seen live: memory sources showed only "1572865#chars=41-175"
//! or a bare commit sha — no tool, no title, nothing to open).

use serde_json::json;

use korestra_api::chat::{chat_turn, ChatInput};

#[path = "support/chat_fixture.rs"]
mod chat_fixture;
#[path = "../../korestra-storage/tests/pg_retrieval_harness.rs"]
mod harness;
use chat_fixture::*;

fn reader(prompt: &str) -> String {
    if steps_so_far(prompt) == 0 {
        return tools(json!([{"tool": "search_memory", "args": {"query": "JWT header"}}]));
    }
    let m = id_with(prompt, "token").expect("a memory item was found");
    answer(json!([{"text": "Clients send the JWT in a token header.", "citation_ids": [m]}]))
}

#[tokio::test]
async fn a_citation_names_its_tool_and_title_and_links_to_the_original() {
    let f = fixture().await;
    sqlx::query(
        "UPDATE source_revisions SET metadata = $2
          WHERE id = $1",
    )
    .bind(f.slack_rev)
    .bind(json!({"title": "#eng: API clients must send the JWT",
                 "evidence_url": "https://acme.slack.com/archives/C1/p1"}))
    .execute(&f.pg.pool)
    .await
    .unwrap();

    // A new reply.
    let (svc, _) = model(reader);
    let reply = chat_turn(
        turn(&f, Some((&svc, "fake")), None, None),
        &ChatInput {
            message: "Which header carries the JWT?".into(),
            history: vec![],
            include_sources: false,
            include_pending: false,
        },
    )
    .await
    .unwrap();
    let c = serde_json::to_value(&reply.sections[0].citations[0]).unwrap();
    assert_eq!(c["kind"], "claim", "{c}");
    assert_eq!(c["source_provider"], "slack", "{c}");
    assert_eq!(
        c["source_title"], "#eng: API clients must send the JWT",
        "{c}"
    );
    assert_eq!(
        c["source_url"], "https://acme.slack.com/archives/C1/p1",
        "{c}"
    );

    // A stored reply, read back later (written before titles existed).
    let (status, created) = call(
        &f.state,
        "POST",
        &format!("/api/v1/projects/{}/chats", f.project),
        Some(json!({"message": "Which header carries the JWT?"})),
    )
    .await;
    assert_eq!(status, axum::http::StatusCode::ACCEPTED, "{created}");
    let id = created["session"]["id"].as_str().unwrap().to_string();
    let mut opened = serde_json::Value::Null;
    for _ in 0..80 {
        opened = call(
            &f.state,
            "GET",
            &format!("/api/v1/projects/{}/chats/{id}", f.project),
            None,
        )
        .await
        .1;
        if opened["pending"] == false {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    let cite = &opened["messages"][1]["reply"]["sections"][0]["citations"][0];
    assert_eq!(cite["source_provider"], "slack", "{opened}");
    assert_eq!(
        cite["source_url"], "https://acme.slack.com/archives/C1/p1",
        "{opened}"
    );

    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}

fn search_limits_responder(prompt: &str) -> String {
    match steps_so_far(prompt) {
        0 => tools(json!([
            {"tool": "search_memory", "args": {"query": "shard"}},
            {"tool": "search_sources", "args": {"query": "shard"}},
        ])),
        1 => tools(json!([
            {"tool": "search_memory", "args": {"query": "shard", "limit": 12}},
            {"tool": "search_sources", "args": {"query": "shard", "limit": 4}},
        ])),
        _ => answer(json!([{"text": "Found shards.", "citation_ids": []}])),
    }
}

#[tokio::test]
async fn search_memory_and_sources_default_to_ten_and_honor_limit() {
    let f = fixture().await;
    let pid = *f.project.as_uuid();
    let tenant = *f.ctx.tenant_id.as_uuid();

    // Seed 12 distinct kept Slack reference revisions and 12 approved memory claims.
    for i in 1..=12 {
        let rev = uuid::Uuid::new_v4();
        let record = json!({
            "kind": "slack_message",
            "subtype": null,
            "channel_name": "eng",
            "text": format!("Shard routing rule number {i} routes traffic to region-{i}."),
        });
        let bytes = serde_json::to_vec(&record).unwrap();
        let sha = format!("shard-sha-{i}");
        let obj = f.state.evidence.put(&bytes).unwrap();
        let item_ref = format!("slack/eng/shard-{i}");
        sqlx::query(
            "INSERT INTO source_revisions
               (tenant_id, project_id, source_id, id, native_version, item_ref, content_hash,
                observed_timestamp, object_ref, created_at)
             VALUES ($1, $2, $3, $4, 'v1', $5, $6, NOW(), $7, NOW())",
        )
        .bind(tenant)
        .bind(pid)
        .bind(f.slack_source)
        .bind(rev)
        .bind(&item_ref)
        .bind(&sha)
        .bind(obj.as_str())
        .execute(&f.pg.pool)
        .await
        .unwrap();

        let (_, created) = call(
            &f.state,
            "POST",
            &format!("/api/v1/projects/{pid}/proposals"),
            Some(json!({
                "project_id": pid,
                "title": format!("shard {i}"),
                "relationship": "new",
                "candidate": {
                    "subject": format!("Shard {i}"),
                    "predicate": "routes to",
                    "object_value": format!("region-{i}"),
                    "statement": format!("Shard routing rule {i} sends traffic to region-{i}."),
                    "kind": "decision",
                    "modality": "asserted",
                    "evidence": [{
                        "revision_id": rev.to_string(),
                        "locator": item_ref,
                        "quote": format!("Shard routing rule number {i} routes traffic to region-{i}.")
                    }]
                },
                "neighbor": {"subject":"","predicate":"","object_value":null,"statement":"","kind":"","modality":"","evidence":[]},
                "missing_information": []
            })),
        )
        .await;
        let pid_prop = created["id"].as_str().unwrap();
        let (st, _) = call(
            &f.state,
            "POST",
            &format!("/api/v1/projects/{pid}/proposals/{pid_prop}/resolve"),
            Some(json!({"proposal_version": 1, "decision": "approve_new"})),
        )
        .await;
        assert_eq!(st, axum::http::StatusCode::OK);
    }
    keep_all_items(&f).await;

    let (svc, prompts) = model(search_limits_responder);
    chat_turn(
        turn(&f, Some((&svc, "fake")), None, None),
        &ChatInput {
            message: "List all shard routing rules.".into(),
            history: vec![],
            include_sources: true,
            include_pending: false,
        },
    )
    .await
    .unwrap();

    let seen = prompts.lock().unwrap().clone();
    let results = tool_results(seen.last().unwrap());
    // Step 0: default limits (10 items each out of 12 matches).
    let mem_default = results[0]["result"]["items"].as_array().unwrap().len();
    let src_default = results[1]["result"]["items"].as_array().unwrap().len();
    assert_eq!(mem_default, 10, "default memory limit is 10");
    assert_eq!(src_default, 10, "default sources limit is 10");
    // Step 1: explicit limit respected (both >10 and <10).
    let mem_limited = results[2]["result"]["items"].as_array().unwrap().len();
    let src_limited = results[3]["result"]["items"].as_array().unwrap().len();
    assert_eq!(mem_limited, 12);
    assert_eq!(src_limited, 4);

    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}
