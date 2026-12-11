// SPDX-License-Identifier: Apache-2.0
//! A follow-up keeps what earlier turns read: the chat is one agent loop, and
//! a follow-up does not read memory or search the code again when what the
//! first turn read answers it.
//!
//! On a real ledger, with a model that reads again only when it cannot see
//! what an earlier turn read.

use serde_json::json;

use korestra_api::chat::{create_session, load_session, start_turn, TurnOptions};
use korestra_model::ModelService;

#[path = "support/chat_fixture.rs"]
mod chat_fixture;
#[path = "../../korestra-storage/tests/pg_retrieval_harness.rs"]
mod harness;
use chat_fixture::*;

const OPTS: TurnOptions = TurnOptions {
    include_sources: true,
    include_pending: false,
};

/// Tool rounds since the person's latest question (earlier turns' rounds
/// are part of the conversation now).
fn rounds_this_turn(prompt: &str) -> usize {
    let messages = messages_of(prompt);
    let asked = messages
        .iter()
        .rposition(|(r, c)| {
            r == "user" && !c.starts_with("TOOL_RESULTS_DATA") && !c.starts_with("NOTICE")
        })
        .unwrap_or(0);
    messages[asked..]
        .iter()
        .filter(|(_, c)| c.starts_with("TOOL_RESULTS_DATA"))
        .count()
}

/// Reads only when what it needs is not in the conversation already.
fn reads_once(prompt: &str) -> String {
    let question = question_of(prompt);
    let header = id_with(prompt, "`token` request header");
    if question.starts_with("What else") {
        if rounds_this_turn(prompt) == 0 {
            return tools(json!([{"tool": "search_sources", "args": {"query": "token"}}]));
        }
        return answer(json!([{"text": "Nothing else.", "citation_ids": []}]));
    }
    match header {
        // Already read, in this turn or an earlier one: answer from it.
        Some(m) => answer(json!([{"text": "Clients send the JWT in a token header.",
                                 "citation_ids": [m]}])),
        None => tools(json!([
            {"tool": "search_memory", "args": {"query": "JWT token header"}},
            {"tool": "search_sources", "args": {"query": "token"}}
        ])),
    }
}

async fn ask(
    f: &Fixture,
    session: uuid::Uuid,
    q: &str,
    respond: fn(&str) -> String,
) -> Vec<String> {
    let (m, prompts): (ModelService, _) = model(respond);
    start_turn(
        korestra_api::OwnedRunCtx {
            pool: f.pg.pool.clone(),
            evidence: f.state.evidence.clone(),
            model: (Some((m, "fake".into()))).map(|(m, n)| (m, n, None)),
            live: None,
            context: f.ctx,
            project: f.project,
            scope: None,
        },
        session,
        q.into(),
        OPTS,
    )
    .await
    .unwrap()
    .await
    .unwrap();
    let sent = prompts.lock().unwrap().clone();
    sent
}

#[tokio::test]
async fn a_follow_up_answers_from_what_the_first_turn_read() {
    let f = fixture().await;
    let pool = f.pg.pool.clone();
    let s = create_session(&pool, f.ctx, f.project, "How are tokens sent?")
        .await
        .unwrap();
    let first = ask(&f, s.id, "How are tokens sent?", reads_once).await;
    assert_eq!(first.len(), 2, "the first turn reads, then answers");
    let first_ids: Vec<String> = tool_results(first.last().unwrap())
        .iter()
        .flat_map(|r| r["result"]["items"].as_array().cloned().unwrap_or_default())
        .filter_map(|i| i["id"].as_str().map(String::from))
        .collect();
    assert!(
        first_ids.iter().any(|i| i.starts_with('S')),
        "{first_ids:?}"
    );

    let second = ask(&f, s.id, "Why a header and not Authorization?", reads_once).await;
    assert_eq!(
        second.len(),
        1,
        "the follow-up answers at once: no tool call"
    );
    let system = &messages_of(&second[0])[0].1;
    assert!(
        system.contains("earlier in this conversation"),
        "the rules say earlier results may be reused"
    );
    let view = load_session(&pool, f.ctx, f.project, None, s.id)
        .await
        .unwrap()
        .unwrap();
    let reply = view.messages[3].reply.clone().unwrap();
    assert_eq!(reply["steps"], json!([]), "{reply}");
    assert_eq!(
        reply["sections"][0]["citations"][0]["kind"], "claim",
        "it cites what the first turn read: {reply}"
    );
    // The first turn's answer comes back with its ids.
    assert!(
        messages_of(&second[0])
            .iter()
            .any(|(r, c)| r == "assistant" && c.contains("[M1]")),
        "{:?}",
        messages_of(&second[0])
    );

    // A new read continues the numbering: nothing reuses an earlier id.
    let third = ask(&f, s.id, "What else changed?", reads_once).await;
    let new_ids: Vec<String> = tool_results(third.last().unwrap())
        .into_iter()
        .rev()
        .take(1)
        .flat_map(|r| r["result"]["items"].as_array().cloned().unwrap_or_default())
        .filter_map(|i| i["id"].as_str().map(String::from))
        .collect();
    assert!(!new_ids.is_empty());
    for id in &new_ids {
        assert!(!first_ids.contains(id), "{id} was already {first_ids:?}");
    }

    // Nothing of the transcript reaches the page.
    let raw = serde_json::to_string(&view).unwrap();
    assert!(!raw.contains("TOOL_RESULTS_DATA"));

    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}

/// Reads the claim and cites nothing.
fn reads_without_citing(prompt: &str) -> String {
    if rounds_this_turn(prompt) == 0 && !prompt.contains("`token` request header") {
        return tools(json!([{"tool": "search_memory", "args": {"query": "JWT token header"}}]));
    }
    answer(json!([{"text": "Noted.", "citation_ids": []}]))
}

#[tokio::test]
async fn a_revoked_claim_leaves_no_transcript_that_read_it() {
    let f = fixture().await;
    let pool = f.pg.pool.clone();
    let s = create_session(&pool, f.ctx, f.project, "Look at the token rules")
        .await
        .unwrap();
    ask(&f, s.id, "Look at the token rules", reads_without_citing).await;
    let kept: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM chat_messages WHERE session_id = $1 AND transcript IS NOT NULL",
    )
    .bind(s.id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(kept, 1, "the turn kept its transcript");

    let (status, _) = call(
        &f.state,
        "POST",
        &format!("/api/v1/projects/{}/revoke", f.project),
        Some(json!({"claim_id": f.claim})),
    )
    .await;
    assert_eq!(status, axum::http::StatusCode::OK);
    let kept: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM chat_messages WHERE session_id = $1 AND transcript IS NOT NULL",
    )
    .bind(s.id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(kept, 0, "a transcript that read a revoked claim is cleared");
    let next = ask(&f, s.id, "And now?", reads_without_citing).await;
    assert!(
        !next[0].contains("`token` request header"),
        "the revoked claim's words never reach the model again"
    );

    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}

/// In a follow-up asking to change a document the chat
/// wrote, the model thought "I need to recreate the whole document from
/// scratch since I don't have the prior file content".
fn writes_then_edits(prompt: &str) -> String {
    let question = question_of(prompt);
    if question.starts_with("Write") {
        if rounds_this_turn(prompt) == 0 {
            return tools(json!([{"tool": "create_file", "args": {"name": "plan.md",
                "content": "# Plan\nPLAN-BODY-MARKER keep this paragraph.\n"}}]));
        }
        return answer(json!([{"text": "I wrote plan.md.", "citation_ids": []}]));
    }
    answer(json!([{"text": "Changed the title.", "citation_ids": []}]))
}

#[tokio::test]
async fn a_follow_up_sees_the_file_it_wrote_earlier() {
    let f = fixture().await;
    let s = create_session(&f.pg.pool, f.ctx, f.project, "Write a plan")
        .await
        .unwrap();
    ask(&f, s.id, "Write a plan", writes_then_edits).await;
    let second = ask(&f, s.id, "Change its title to Roadmap", writes_then_edits).await;
    assert!(
        second[0].contains("PLAN-BODY-MARKER"),
        "the file's content is in the conversation"
    );
    assert!(
        second[0].contains("do not start over"),
        "the rules say to change it, not redo it"
    );

    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}

/// Seen in use: "The model could not compose a reply (malformed or
/// schema-invalid model output (quarantined): agent step: EOF while parsing a
/// string at line 1 column 24357)" — a long file in one call, cut off.
fn cut_off_then_in_parts(prompt: &str) -> String {
    if !prompt.contains("could not be read") {
        let long = "word ".repeat(5_000);
        return format!(
            r#"{{"type":"tool_calls","calls":[{{"tool":"create_file","args":{{"name":"big.md","content":"{long}"#
        );
    }
    if rounds_this_turn(prompt) == 0 {
        return tools(json!([
            {"tool": "create_file", "args": {"name": "big.md", "content": "PART-1\n"}},
            {"tool": "create_file", "args": {"name": "big.md", "content": "PART-2\n", "append": true}}
        ]));
    }
    answer(json!([{"text": "big.md is ready.", "citation_ids": []}]))
}

#[tokio::test]
async fn a_reply_cut_off_mid_way_is_explained_and_a_long_file_written_in_parts() {
    let f = fixture().await;
    let pool = f.pg.pool.clone();
    let s = create_session(&pool, f.ctx, f.project, "Write the long report")
        .await
        .unwrap();
    let sent = ask(&f, s.id, "Write the long report", cut_off_then_in_parts).await;
    assert!(
        sent[1].contains("could not be read") && sent[1].contains("append"),
        "the model is told why and how to go on"
    );
    let view = load_session(&pool, f.ctx, f.project, None, s.id)
        .await
        .unwrap()
        .unwrap();
    let reply = view.messages[1].reply.clone().unwrap();
    assert_eq!(reply["mode"], "model", "{reply}");
    let files = reply["files"].as_array().cloned().unwrap_or_default();
    assert_eq!(files.len(), 1, "{reply}");
    let id = files[0]["id"].as_str().unwrap();
    let (_, _, body) = download(
        &f.state,
        &format!("/api/v1/projects/{}/chats/{}/files/{id}", f.project, s.id),
    )
    .await;
    assert_eq!(String::from_utf8(body).unwrap(), "PART-1\nPART-2\n");

    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}

/// Caching keeps a chat's cost down. A provider caches a prompt's unchanged beginning: every turn's
/// prompt must begin with the whole of the turn before — the window of
/// earlier turns moves in blocks, not one turn at a time (it used to slide
/// every turn after the fifth, leaving only the rules cached).
fn short_answers(prompt: &str) -> String {
    // Every third question reads something, the rest answer at once.
    let asked = question_of(prompt);
    let n: usize = asked
        .trim_start_matches("Question ")
        .split('.')
        .next()
        .and_then(|d| d.parse().ok())
        .unwrap_or(0);
    if n.is_multiple_of(3) && rounds_this_turn(prompt) == 0 {
        return tools(json!([{"tool": "search_memory", "args": {"query": format!("topic {n}")}}]));
    }
    answer(json!([{"text": format!("Answer to question {n}."), "citation_ids": []}]))
}

#[tokio::test]
async fn every_turn_begins_with_the_whole_turn_before_so_it_is_cached() {
    let f = fixture().await;
    let s = create_session(&f.pg.pool, f.ctx, f.project, "Question 1.")
        .await
        .unwrap();
    let mut previous_last: Option<String> = None;
    let (mut kept, mut broke) = (0, Vec::new());
    for i in 1..=24 {
        let sent = ask(
            &f,
            s.id,
            &format!("Question {i}. Tell me more."),
            short_answers,
        )
        .await;
        if let Some(before) = &previous_last {
            if sent[0].starts_with(before.as_str()) {
                kept += 1;
            } else {
                broke.push(i);
            }
        }
        previous_last = sent.last().cloned();
    }
    assert!(
        broke.len() <= 1,
        "the prompt's beginning changed at turns {broke:?} ({kept} kept)"
    );

    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}
