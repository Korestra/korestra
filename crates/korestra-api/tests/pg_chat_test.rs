// SPDX-License-Identifier: Apache-2.0
//! Chat as an agent loop, on a real ledger.
//!
//! What these tests hold the agent to:
//! - nothing is read in advance: a greeting is one small model call;
//! - the model asks for tools and our code runs them under the caller's
//!   authority; an answer may cite only ids the tools handed out this turn;
//! - approved memory, unreviewed sources and repository files are labelled as
//!   what they are; a credential line never reaches the model, wherever it was;
//! - (live reads of GitHub, Confluence, Jira and Slack: `pg_chat_live_test`);
//! - a source outside the caller's scope is invisible to every tool;
//! - an earlier answer resting on revoked evidence is withdrawn;
//! - a model that never stops asking for tools is cut off and falls back;
//! - with no model configured, chat falls back to extractive memory.
//!
//! The provider is a capturing fake that records every prompt, so "never
//! reached the model" is asserted on the exact egress text.

use axum::http::StatusCode;
use serde_json::{json, Value};

use korestra_api::chat::{chat_turn, ChatInput, CitedRef, HistoryEntry};
use korestra_storage::policy::SourceScope;

#[path = "support/chat_fixture.rs"]
mod chat_fixture;
#[path = "../../korestra-storage/tests/pg_retrieval_harness.rs"]
mod harness;
use chat_fixture::*;

fn input(message: &str, history: Vec<HistoryEntry>) -> ChatInput {
    ChatInput {
        message: message.into(),
        history,
        include_sources: true,
        include_pending: false,
    }
}

fn greet(_prompt: &str) -> String {
    "Hello! Ask me anything about Chemicals API.".into()
}

/// Search memory and sources, then answer: one section cited properly, one
/// with its marker inline, one citing an id no tool returned, one uncited.
fn researcher(prompt: &str) -> String {
    if steps_so_far(prompt) == 0 {
        return tools(json!([
            {"tool": "search_memory", "args": {"query": "JWT header"}},
            // Models name arguments loosely; the only string given is used.
            {"tool": "search_sources", "args": {"q": "JWT token expire"}}
        ]));
    }
    let memory = id_with(prompt, "`token` request header").expect("memory found the claim");
    let commit = id_with(prompt, "expiresIn").expect("sources found the commit");
    answer(json!([
        {"text": "Clients send the JWT in a `token` header.", "citation_ids": [memory]},
        {"text": format!("An unreviewed commit sets tokens to expire after one hour [{commit}]."), "citation_ids": []},
        {"text": "Keys are rotated weekly.", "citation_ids": ["S99"]},
        {"text": "Ask me if you want the code path.", "citation_ids": []}
    ]))
}

fn abstain(prompt: &str) -> String {
    if steps_so_far(prompt) == 0 {
        return tools(json!([{"tool": "search_memory", "args": {"query": "JWT header"}}]));
    }
    json!({"type": "answer", "abstained": true, "uncertainty": [], "followup_questions": [],
           "sections": [{"text": "That is not known from the project's material.", "citation_ids": []}]})
    .to_string()
}

fn restricted_probe(prompt: &str) -> String {
    if steps_so_far(prompt) == 0 {
        return tools(json!([
            {"tool": "search_sources", "args": {"query": "JWT token expire"}},
            {"tool": "github_list_files", "args": {}},
            {"tool": "github_read_file", "args": {"path": "auth/token.js"}}
        ]));
    }
    answer(json!([{"text": "Nothing I can read says.", "citation_ids": []}]))
}

fn not_offered(prompt: &str) -> String {
    if steps_so_far(prompt) == 0 {
        return tools(json!([
            {"tool": "search_sources", "args": {"query": "JWT"}},
            {"tool": "github_read_file", "args": {"path": "auth/token.js"}},
            {"tool": "drop_tables", "args": {}}
        ]));
    }
    answer(json!([{"text": "Only memory is available.", "citation_ids": []}]))
}

fn never_done(_prompt: &str) -> String {
    tools(json!([{"tool": "search_memory", "args": {"query": "JWT"}}]))
}

#[tokio::test]
async fn a_greeting_is_answered_at_once_without_reading_anything() {
    let f = fixture().await;
    let (svc, prompts) = model(greet);
    let reply = chat_turn(
        turn(&f, Some((&svc, "fake")), None, None),
        &input("Hi", vec![]),
    )
    .await
    .unwrap();
    assert_eq!(reply.mode, "model");
    assert!(reply.sections[0].text.starts_with("Hello!"), "{reply:?}");
    assert!(reply.steps.is_empty() && reply.read_claims == 0);
    let sent = prompts.lock().unwrap().clone();
    assert_eq!(sent.len(), 1, "one model call");
    assert!(
        !sent[0].contains("`token` request header") && !sent[0].contains("expiresIn"),
        "nothing from the project is sent before the model asks for it"
    );
    assert!(
        sent[0].contains("search_memory"),
        "the tool list is offered"
    );

    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}

#[tokio::test]
async fn the_agent_searches_when_it_needs_to_and_cites_only_what_it_found() {
    let f = fixture().await;
    let (svc, prompts) = model(researcher);
    let reply = chat_turn(
        turn(&f, Some((&svc, "fake")), None, None),
        &input(
            "How do clients send the JWT, and when does it expire?",
            vec![],
        ),
    )
    .await
    .unwrap();

    assert_eq!(reply.mode, "model", "{reply:?}");
    assert_eq!(reply.sections.len(), 3, "{reply:?}");
    assert!(
        reply.notes.iter().any(|n| n.contains("S99")),
        "{:?}",
        reply.notes
    );
    let c = &reply.sections[0].citations[0];
    assert_eq!(c.kind, "claim");
    assert_eq!(c.claim_id, Some(f.claim));
    assert_eq!(c.revision_id, Some(f.slack_rev));
    assert!(SLACK_TEXT.contains(&c.quote), "verbatim: {c:?}");
    assert!(c.label.contains("approved"));
    let s = &reply.sections[1];
    assert!(!s.text.contains('['), "{}", s.text);
    assert_eq!(s.citations[0].kind, "source");
    assert_eq!(s.citations[0].revision_id, Some(f.commit_rev));
    assert!(s.citations[0].label.contains("unreviewed"));
    assert!(reply.sections[2].citations.is_empty());

    let tools_used: Vec<&str> = reply.steps.iter().map(|s| s.tool.as_str()).collect();
    assert_eq!(tools_used, ["search_memory", "search_sources"]);
    assert_eq!(reply.steps[0].detail, "JWT header");
    assert_eq!(reply.steps[0].outcome, "1 memory item");
    assert!(
        reply.steps.iter().all(|s| !s.outcome.contains("token")),
        "a step says how much, never what"
    );

    let sent = prompts.lock().unwrap().clone();
    assert_eq!(sent.len(), 2);
    assert!(
        !sent[0].contains("`token` request header"),
        "nothing pre-loaded"
    );
    assert!(
        sent.iter().all(|p| !p.contains("hunter2")),
        "a credential reached the model"
    );

    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}

#[tokio::test]
async fn a_follow_up_withdraws_an_answer_whose_claim_was_revoked() {
    let f = fixture().await;
    let (status, _) = call(
        &f.state,
        "POST",
        &format!("/api/v1/projects/{}/revoke", f.project),
        Some(json!({"claim_id": f.claim})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let q1 = "How do clients send the JWT?";
    let history = vec![
        HistoryEntry {
            role: "user".into(),
            text: q1.into(),
            citations: vec![],
        },
        HistoryEntry {
            role: "assistant".into(),
            text: "In a `token` header. EARLIER-ANSWER-MARKER".into(),
            citations: vec![CitedRef {
                kind: "claim".into(),
                id: f.claim,
            }],
        },
    ];
    let (svc, prompts) = model(abstain);
    let reply = chat_turn(
        turn(&f, Some((&svc, "fake")), None, None),
        &input("Why was that chosen?", history),
    )
    .await
    .unwrap();
    assert_eq!(reply.withdrawn_turns, vec![1]);
    let sent = prompts.lock().unwrap().clone();
    assert!(sent.iter().all(|p| !p.contains("EARLIER-ANSWER-MARKER")));
    assert!(sent[0].contains(q1), "the conversation is carried");
    let memory = &tool_results(&sent[1])[0]["result"]["items"];
    assert!(
        memory.as_array().unwrap().is_empty(),
        "a revoked claim is not found again: {memory}"
    );

    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}

#[tokio::test]
async fn a_source_the_caller_may_not_read_is_invisible_to_every_tool() {
    let f = fixture().await;
    let slack_only = SourceScope {
        tenant: f.ctx.tenant_id,
        project: f.project,
        principal: f.ctx.principal_id,
        sources: vec![f.slack_source],
        policy_epoch: 1,
    };
    let history = vec![
        HistoryEntry {
            role: "user".into(),
            text: "When do tokens expire?".into(),
            citations: vec![],
        },
        HistoryEntry {
            role: "assistant".into(),
            text: "After an hour, per a commit. RESTRICTED-ANSWER-MARKER".into(),
            citations: vec![CitedRef {
                kind: "source".into(),
                id: f.commit_rev,
            }],
        },
    ];
    let (svc, prompts) = model(restricted_probe);
    let live = FakeLive::default();
    let reply = chat_turn(
        turn(&f, Some((&svc, "fake")), Some(&live), Some(slack_only)),
        &input("When does the JWT token expire?", history),
    )
    .await
    .unwrap();
    assert_eq!(reply.withdrawn_turns, vec![1]);
    let sent = prompts.lock().unwrap().clone();
    assert_eq!(sent.len(), 2, "the model was still asked");
    for p in &sent {
        assert!(
            !p.contains("expiresIn"),
            "restricted text reached the model"
        );
        assert!(!p.contains("RESTRICTED-ANSWER-MARKER"));
    }
    let results = tool_results(&sent[1]);
    for r in &results[1..] {
        assert!(
            r["result"]["error"]
                .as_str()
                .unwrap()
                .contains("not an available tool"),
            "GitHub is outside this caller's scope: {r}"
        );
    }
    assert!(live.called().is_empty(), "nothing was fetched");

    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}

#[tokio::test]
async fn tools_that_are_not_offered_do_not_run() {
    let f = fixture().await;
    let (svc, prompts) = model(not_offered);
    let live = FakeLive::default();
    let mut memory_only = input("How are tokens sent?", vec![]);
    memory_only.include_sources = false;
    chat_turn(
        turn(&f, Some((&svc, "fake")), Some(&live), None),
        &memory_only,
    )
    .await
    .unwrap();
    let sent = prompts.lock().unwrap().clone();
    let system = &messages_of(&sent[0])[0].1;
    assert!(!system.contains("search_sources") && !system.contains("github_read_file"));
    let results = tool_results(&sent[1]);
    assert_eq!(results.len(), 3);
    for r in &results {
        assert!(
            r["result"]["error"]
                .as_str()
                .unwrap()
                .contains("not an available tool"),
            "{r}"
        );
    }
    assert!(live.called().is_empty());

    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}

#[tokio::test]
async fn a_model_that_never_stops_asking_for_tools_is_cut_off() {
    let f = fixture().await;
    let (svc, prompts) = model(never_done);
    let reply = chat_turn(
        turn(&f, Some((&svc, "fake")), None, None),
        &input("Which header carries the JWT?", vec![]),
    )
    .await
    .unwrap();
    let sent = prompts.lock().unwrap().clone();
    assert_eq!(sent.len(), 20, "bounded number of model calls (default 20)");
    assert!(sent[19].contains("NOTICE: the tool budget"));
    assert!(!sent[18].contains("NOTICE: the tool budget"));
    assert_eq!(reply.mode, "extractive");
    assert!(reply
        .notes
        .iter()
        .any(|n| n.contains("kept asking for tools")));
    assert!(!reply.sections.is_empty());

    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}

/// A reply once said "the tool budget ran out" before it could
/// record a finding — six calls a question was too few. The bound is the
/// setting `KORESTRA_CHAT_MAX_CALLS` (default 20), per project in shared mode.
#[tokio::test]
async fn the_model_calls_a_chat_question_may_make_are_a_setting() {
    let f = fixture().await;
    let (svc, prompts) = model(never_done);
    let scope = korestra_api::settings::ProjectScope::team(
        *f.ctx.tenant_id.as_uuid(),
        Some(*f.project.as_uuid()),
        Some(*f.ctx.principal_id.as_uuid()),
        std::collections::HashMap::from([("KORESTRA_CHAT_MAX_CALLS".to_string(), "3".to_string())]),
    );
    korestra_api::settings::scoped(
        scope,
        chat_turn(
            turn(&f, Some((&svc, "fake")), None, None),
            &input("Which header carries the JWT?", vec![]),
        ),
    )
    .await
    .unwrap();
    let sent = prompts.lock().unwrap().clone();
    assert_eq!(sent.len(), 3, "the project's setting bounds the turn");
    assert!(sent[2].contains("NOTICE: the tool budget"));

    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}

#[tokio::test]
async fn without_a_model_chat_falls_back_to_extractive_memory_and_says_so() {
    let f = fixture().await;
    let reply = chat_turn(
        turn(&f, None, None, None),
        &input("Which header carries the JWT?", vec![]),
    )
    .await
    .expect("chat turn");
    assert_eq!(reply.mode, "extractive");
    assert!(!reply.abstained, "{reply:?}");
    assert!(reply.sections[0].text.contains("`token` request header"));
    assert_eq!(reply.sections[0].citations[0].kind, "claim");
    assert!(reply.notes.iter().any(|n| n.contains("Settings → Model")));

    let uri = format!("/api/v1/projects/{}/chat", f.project);
    let (status, body) = call(&f.state, "POST", &uri, Some(json!({"message": "  "}))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    let (status, body): (StatusCode, Value) = call(
        &f.state,
        "POST",
        &uri,
        Some(json!({"message": "why does ghp_abcdefghijklmnop fail?"})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["error"], "message_contains_secret");

    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}

fn overview_seeker(prompt: &str) -> String {
    if steps_so_far(prompt) == 0 {
        return tools(
            json!([{"tool": "search_sources", "args": {"query": "zanfirogram overview"}}]),
        );
    }
    answer(json!([{"text": "Here is what I found.", "citation_ids": []}]))
}

/// A project is what ALL of its sources say.
/// The page that explains it can be old while Slack keeps adding
/// messages: a search must still reach it, however busy another source is.
#[tokio::test]
async fn a_busy_source_does_not_hide_the_others_from_a_search() {
    let f = fixture().await;
    let evidence = korestra_storage::EvidenceStore::open(&f.dir).unwrap();
    let tenant = *f.ctx.tenant_id.as_uuid();
    let project = *f.project.as_uuid();
    let page = evidence
        .put(
            json!({"kind": "confluence_page", "title": "Project overview",
                   "body_text": "The zanfirogram programme moves every plant's orders to one tracked desk."})
            .to_string()
            .as_bytes(),
        )
        .unwrap();
    sqlx::query(
        "INSERT INTO source_revisions
           (tenant_id,project_id,source_id,id,native_version,item_ref,content_hash,
            observed_timestamp,object_ref,created_at)
         VALUES ($1,$2,$3,$4,'v1','confluence\u{1f}ENG\u{1f}page:overview','hash-overview',
                 NOW() - interval '30 days',$5,NOW())",
    )
    .bind(tenant)
    .bind(project)
    .bind(f.confluence_source)
    .bind(uuid::Uuid::new_v4())
    .bind(page.as_str())
    .execute(&f.pg.pool)
    .await
    .unwrap();
    let chatter = evidence
        .put(
            json!({"kind": "slack_message", "channel_name": "eng",
                   "text": "Routine standup note about lunch and parking."})
            .to_string()
            .as_bytes(),
        )
        .unwrap();
    sqlx::query(
        "INSERT INTO source_revisions
           (tenant_id,project_id,source_id,id,native_version,item_ref,content_hash,
            observed_timestamp,object_ref,created_at)
         SELECT $1,$2,$3,gen_random_uuid(),'v1','slack\u{1f}eng\u{1f}C1/' || n,'hash-chatter-' || n,
                NOW() - make_interval(secs => n),$4,NOW()
           FROM generate_series(1, 2100) AS n",
    )
    .bind(tenant)
    .bind(project)
    .bind(f.slack_source)
    .bind(chatter.as_str())
    .execute(&f.pg.pool)
    .await
    .unwrap();

    keep_all_items(&f).await;
    let (svc, prompts) = model(overview_seeker);
    chat_turn(
        turn(&f, Some((&svc, "fake")), None, None),
        &input("What is this project?", vec![]),
    )
    .await
    .unwrap();
    let sent = prompts.lock().unwrap().clone();
    assert!(
        sent.iter().any(|p| id_with(p, "zanfirogram").is_some()),
        "the overview page is found behind 2 100 newer Slack messages"
    );
}
