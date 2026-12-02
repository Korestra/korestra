// SPDX-License-Identifier: Apache-2.0
//! Korestra's own words coming back from a source.
//! What a chat or a custom agent wrote — a reply, a Markdown page — is often
//! pasted into Slack or Confluence; read back, it must not count as a source
//! that confirms what Korestra said.
//!
//! On a real ledger: a chat turn writes a reply and a file; both are pasted
//! into Slack (one line edited by a person); the project agent reads the
//! channel and proposes from it.
//!
//! - what the chat composed is fingerprinted, what it was given is not;
//! - the read says which item repeats Korestra's own words;
//! - a statement quoting Korestra's own words is not published automatically: it
//!   waits in Review → From Korestra's own words, its quote marked;
//! - a statement quoting the line a person edited is published as usual;
//! - what Korestra wrote before the upgrade is fingerprinted once (backfill).

use serde_json::json;

use korestra_api::chat::{chat_turn, create_session, start_turn, ChatInput, TurnOptions};
use korestra_api::own_words::Kind;
use korestra_api::project_agent::{run_project_agent, RunOptions};

#[path = "support/chat_fixture.rs"]
mod chat_fixture;
#[path = "../../korestra-storage/tests/pg_retrieval_harness.rs"]
mod harness;
use chat_fixture::*;

const MAX_STEPS: usize = 5;

fn agent_step(prompt: &str) -> usize {
    let left = prompt
        .rsplit("NOTICE:")
        .next()
        .and_then(|n| {
            n.split_whitespace()
                .zip(n.split_whitespace().skip(1))
                .find(|(_, next)| *next == "model")
                .and_then(|(num, _)| num.parse::<usize>().ok())
        })
        .unwrap_or(MAX_STEPS);
    MAX_STEPS - left
}

/// Tool rounds since the person's question.
fn rounds(prompt: &str) -> usize {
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

/// Reads the Slack decision, writes a file, then answers quoting the
/// decision and adding a sentence of its own.
fn writer(prompt: &str) -> String {
    match rounds(prompt) {
        0 => tools(json!([{"tool": "search_sources", "args": {"query": "token"}}])),
        1 => tools(json!([{"tool": "create_file", "args": {
            "name": "release-notes.md",
            "content": format!("# Release notes\n\n{KORESTRA_FILE_TEXT}\n")}}])),
        _ => {
            let decision = id_with(prompt, "`token` request header").unwrap_or_default();
            answer(json!([
                {"text": "Clients must follow the decision: API clients must send the JWT in a `token` request header, not Authorization.",
                 "citation_ids": [decision]},
                {"text": KORESTRA_REPLY_TEXT, "citation_ids": []}
            ]))
        }
    }
}

fn reader(prompt: &str) -> String {
    match agent_step(prompt) {
        0 => tools(json!([{"tool": "slack_read_channel", "args": {"channel": "CPASTE"}}])),
        1 => {
            let pasted = id_with(prompt, "PASTE-MARKER").unwrap_or_default();
            let edited = id_with(prompt, "EDITED-PASTE-MARKER").unwrap_or_default();
            tools(json!([
                {"tool": "propose_memory", "args": {
                    "statement": "The kiln restarts every Sunday at 2 am, after the nightly backup.",
                    "subject": "kiln", "predicate": "restart schedule", "value": "Sunday 2 am",
                    "kind": "decision",
                    "evidence": [{"id": pasted, "quote": "restarts every Sunday at two in the morning, right after the nightly backup finishes"}]}},
                {"tool": "propose_memory", "args": {
                    "statement": "Releases go out on Thursday mornings once the payments team signs off.",
                    "subject": "releases", "predicate": "release day", "value": "Thursday mornings",
                    "kind": "decision",
                    "evidence": [{"id": edited, "quote": "Deploy plan: releases go out on Thursday mornings once the payments team signs off."}]}}
            ]))
        }
        _ => tools(json!([{"tool": "finish", "args": {"summary": "read the channel"}}])),
    }
}

async fn count(f: &Fixture, sql: &'static str) -> i64 {
    sqlx::query_scalar(sql)
        .bind(f.ctx.tenant_id.as_uuid())
        .bind(f.project.as_uuid())
        .fetch_one(&f.pg.pool)
        .await
        .unwrap()
}

async fn chat_writes(f: &Fixture) {
    let s = create_session(&f.pg.pool, f.ctx, f.project, "How do clients send tokens?")
        .await
        .unwrap();
    let (m, _) = model(writer);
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
        s.id,
        "How do clients send tokens? Also write release notes.".into(),
        TurnOptions {
            include_sources: true,
            include_pending: false,
        },
    )
    .await
    .unwrap()
    .await
    .unwrap();
    let reply: String = sqlx::query_scalar(
        "SELECT text FROM chat_messages WHERE tenant_id = $1 AND project_id = $2
            AND role = 'assistant' AND status = 'complete'",
    )
    .bind(f.ctx.tenant_id.as_uuid())
    .bind(f.project.as_uuid())
    .fetch_one(&f.pg.pool)
    .await
    .unwrap();
    assert!(reply.contains("nightly backup"), "{reply}");
}

#[tokio::test]
async fn korestra_words_pasted_into_a_source_wait_for_review_and_a_persons_edit_does_not() {
    let f = fixture().await;
    let tenant = *f.ctx.tenant_id.as_uuid();
    let project = *f.project.as_uuid();
    sqlx::query("UPDATE sources SET config = $1 WHERE id = $2")
        .bind(json!({"channels": ["C1", "CPASTE"]}))
        .bind(f.slack_source)
        .execute(&f.pg.pool)
        .await
        .unwrap();

    chat_writes(&f).await;
    assert_eq!(
        count(
            &f,
            "SELECT count(*) FROM korestra_writings WHERE tenant_id = $1 AND project_id = $2
                AND kind = 'chat_reply'"
        )
        .await,
        1,
        "the reply is fingerprinted"
    );
    assert_eq!(
        count(
            &f,
            "SELECT count(*) FROM korestra_writings WHERE tenant_id = $1 AND project_id = $2
                AND kind = 'chat_file'"
        )
        .await,
        1,
        "the file it wrote is fingerprinted"
    );
    let pasted = "PASTE-MARKER **The kiln** restarts every Sunday at two in the morning, right \
                  after the nightly backup finishes [1]";
    let origin = korestra_api::own_words::quote_origin(
        &f.pg.pool,
        tenant,
        project,
        pasted,
        "restarts every Sunday at two in the morning",
    )
    .await
    .unwrap();
    assert!(
        origin.as_deref().is_some_and(|o| o.starts_with(concat!(
            "a chat reply ",
            korestra_domain::product!(),
            " wrote on "
        ))),
        "{origin:?}"
    );
    // The source the reply quoted is not Korestra's: it was given, not composed.
    let quoted = format!("QUOTED-MARKER {SLACK_TEXT}");
    assert_eq!(
        korestra_api::own_words::quote_origin(
            &f.pg.pool,
            tenant,
            project,
            &quoted,
            "API clients must send the JWT in a `token` request header, not Authorization."
        )
        .await
        .unwrap(),
        None
    );

    let live = FakeLive::default();
    let (svc, prompts) = model(reader);
    let report = run_project_agent(
        korestra_api::RunCtx {
            pool: &f.pg.pool,
            evidence: &f.state.evidence,
            model: &svc,
            model_name: "fake",
            live: Some(&live),
            context: f.ctx,
            project,
        },
        RunOptions {
            trigger: "manual",
            instruction: None,
            max_steps: MAX_STEPS,
            auto_publish: true,
            shared: false,
            notifier: None,
            compact_at: korestra_api::project_agent::COMPACT_REQUIRED,
            fresh_start: false,
            web: None,
        },
    )
    .await
    .unwrap();
    assert_eq!(report.status, "done", "{report:?}");

    // The read said which item repeats Korestra's own words.
    let said = prompts.lock().unwrap().clone();
    let step1 = said
        .iter()
        .find(|p| agent_step(p) == 1)
        .expect("a second step");
    let paste_id = id_with(step1, "PASTE-MARKER").unwrap();
    let edited_id = id_with(step1, "EDITED-PASTE-MARKER").unwrap();
    let marked: Vec<String> = tool_results(step1)
        .iter()
        .flat_map(|r| {
            r["result"]["korestra_own_words"]
                .as_array()
                .cloned()
                .unwrap_or_default()
        })
        .filter_map(|m| m["item"].as_str().map(String::from))
        .collect();
    assert_eq!(marked, vec![paste_id.clone()], "{step1}");
    assert!(!marked.contains(&edited_id));
    assert!(
        said[0].contains(concat!(korestra_domain::product!(), "'S OWN WORDS")),
        "the rules say what the mark means"
    );

    // The statement from Korestra's words waits; the person's edit is published.
    let rows: Vec<(
        String,
        String,
        Option<chrono::DateTime<chrono::Utc>>,
        serde_json::Value,
    )> = sqlx::query_as(
        "SELECT payload->'candidate'->>'statement', status, auto_published_at,
                    payload->'candidate'->'evidence'
               FROM proposals WHERE tenant_id = $1 AND project_id = $2
                AND payload->'candidate'->>'subject' IN ('kiln', 'releases')
              ORDER BY payload->'candidate'->>'subject'",
    )
    .bind(tenant)
    .bind(project)
    .fetch_all(&f.pg.pool)
    .await
    .unwrap();
    assert_eq!(rows.len(), 2, "{rows:?}");
    let (kiln, releases) = (&rows[0], &rows[1]);
    assert_eq!(kiln.1, "open", "not published automatically: {kiln:?}");
    assert!(kiln.2.is_none());
    assert!(
        kiln.3[0]["own_words"]
            .as_str()
            .is_some_and(|w| w.starts_with(concat!(
                "a chat reply ",
                korestra_domain::product!(),
                " wrote on "
            ))),
        "{kiln:?}"
    );
    assert_eq!(releases.1, "approved", "the person's words: {releases:?}");
    assert!(releases.2.is_some());
    assert!(releases.3[0].get("own_words").is_none(), "{releases:?}");

    let (status, inbox) = call(
        &f.state,
        "GET",
        &format!("/api/v1/projects/{project}/review/inbox"),
        None,
    )
    .await;
    assert!(status.is_success(), "{inbox}");
    let from_korestra: Vec<&str> = inbox["from_korestra"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|i| i["candidate"]["statement"].as_str())
        .collect();
    assert_eq!(
        from_korestra,
        vec!["The kiln restarts every Sunday at 2 am, after the nightly backup."],
        "{inbox}"
    );
    assert_eq!(
        inbox["from_korestra"][0]["actions"],
        json!(["approve", "reject"]),
        "{inbox}"
    );
    assert!(inbox["waiting"].as_array().is_some_and(|w| w.is_empty()));
}

#[tokio::test]
async fn what_korestra_wrote_before_the_upgrade_is_fingerprinted_once() {
    let f = fixture().await;
    let tenant = *f.ctx.tenant_id.as_uuid();
    let project = *f.project.as_uuid();
    chat_writes(&f).await;
    // As if written before V61: no fingerprint, and the project queued.
    sqlx::query("DELETE FROM korestra_writings WHERE tenant_id = $1")
        .bind(tenant)
        .execute(&f.pg.pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO memory_documents (tenant_id, project_id, version, content, claim_count,
                                       notes, created_at)
         VALUES ($1, $2, 1, $3, 1, '[]'::jsonb, NOW())",
    )
    .bind(tenant)
    .bind(project)
    .bind("# Plant\n\n## Shipping\n\nThe plant ships orders from the north dock every weekday morning before nine.\n")
    .execute(&f.pg.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO korestra_writings_backfill (tenant_id, project_id, queued_at)
         VALUES ($1, $2, NOW()) ON CONFLICT DO NOTHING",
    )
    .bind(tenant)
    .bind(project)
    .execute(&f.pg.pool)
    .await
    .unwrap();

    let done = korestra_api::own_words::backfill(&f.pg.pool, &f.state.evidence, tenant, project)
        .await
        .unwrap();
    assert_eq!(done, 3, "the reply, its file and the memory document");
    assert_eq!(
        korestra_api::own_words::backfill(&f.pg.pool, &f.state.evidence, tenant, project)
            .await
            .unwrap(),
        0,
        "once"
    );
    let origin = |text: &'static str, quote: &'static str| {
        let pool = f.pg.pool.clone();
        async move {
            korestra_api::own_words::quote_origin(&pool, tenant, project, text, quote)
                .await
                .unwrap()
        }
    };
    assert!(origin(
        "Copied: the plant ships orders from the north dock every weekday morning before nine.",
        "ships orders from the north dock every weekday"
    )
    .await
    .is_some_and(|o| o.starts_with("the project memory document")));
    assert!(
        origin(KORESTRA_REPLY_TEXT, "every Sunday at two in the morning")
            .await
            .is_some()
    );
    assert!(
        origin(KORESTRA_FILE_TEXT, "releases go out on Thursday afternoons")
            .await
            .is_some_and(|o| o.starts_with(concat!(
                "a file ",
                korestra_domain::product!(),
                " wrote in a chat on "
            )))
    );
    // What the reply was given stays the source's.
    assert_eq!(
        origin(
            SLACK_TEXT,
            "API clients must send the JWT in a `token` request header"
        )
        .await,
        None
    );

    // The approved statement's words found in the Slack decision it cites
    // are recorded as the source's.
    let repeated: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM korestra_quoted_shingles WHERE tenant_id = $1 AND project_id = $2",
    )
    .bind(tenant)
    .bind(project)
    .fetch_one(&f.pg.pool)
    .await
    .unwrap();
    assert!(repeated > 0, "repeated words recorded");
}

// --- A ticket made from a chat's words, then read back by a later chat: the
// words the chat had repeated from an earlier source are not its own, and a
// passage that matches is marked, not the whole ticket.

const TICKET: &str = "SNA-12: The payment retry job must back off for five minutes after each \
                      failed attempt and stop after the third one, then page the on-call engineer.";

/// Words Korestra repeated from a source never count as its own — not in the
/// writing that repeated them, nor in a later one that copied them again
/// from Korestra's earlier reply, nor in the memory written from a statement.
#[tokio::test]
async fn words_korestra_repeated_from_a_source_never_count_as_its_own() {
    let f = fixture().await;
    let tenant = *f.ctx.tenant_id.as_uuid();
    let project = *f.project.as_uuid();
    let now = chrono::Utc::now();
    let pool = &f.pg.pool;
    let scope = korestra_api::ProjectScope::new(tenant, project);
    // A reply that read the ticket and repeated it.
    korestra_api::own_words::record(
        pool,
        scope,
        Kind::ChatReply,
        json!({}),
        now,
        &[&format!(
            "As the ticket says: {TICKET} I can draft the page next."
        )],
        &[TICKET],
    )
    .await
    .unwrap();
    // A later page copied from that reply, with the ticket no longer in
    // front of the model.
    korestra_api::own_words::record(
        pool,
        scope,
        Kind::ChatFile,
        json!({}),
        now,
        &[&format!("# Payment retries\n\n{TICKET}\n")],
        &[],
    )
    .await
    .unwrap();
    let origin = korestra_api::own_words::quote_origin(
        pool,
        tenant,
        project,
        TICKET,
        "must back off for five minutes after each failed attempt",
    )
    .await
    .unwrap();
    assert_eq!(
        origin,
        None,
        "the ticket is the source, not {product_name}",
        product_name = korestra_domain::PRODUCT
    );

    // A statement that carries more of its item's words than its quote,
    // and the memory document written from it.
    let page = "The plant ships orders from the north dock every weekday morning before nine, \
                and the south dock takes returns only.";
    let statement = "The plant ships orders from the north dock every weekday morning before nine.";
    korestra_api::own_words::note_repeated(pool, tenant, project, &[statement], &[page])
        .await
        .unwrap();
    korestra_api::own_words::record(
        pool,
        scope,
        Kind::MemoryDocument,
        json!({}),
        now,
        &[&format!("# Plant\n\n## Shipping\n\n{statement}\n")],
        &["ships orders from the north dock"],
    )
    .await
    .unwrap();
    assert_eq!(
        korestra_api::own_words::quote_origin(
            pool,
            tenant,
            project,
            page,
            "from the north dock every weekday morning before nine"
        )
        .await
        .unwrap(),
        None,
        "the page the statement came from is not {product_name}'s",
        product_name = korestra_domain::PRODUCT
    );

    // What Korestra composed itself is still recognised.
    korestra_api::own_words::record(
        pool,
        scope,
        Kind::ChatReply,
        json!({}),
        now,
        &[KORESTRA_REPLY_TEXT],
        &[],
    )
    .await
    .unwrap();
    assert!(korestra_api::own_words::quote_origin(
        pool,
        tenant,
        project,
        KORESTRA_REPLY_TEXT,
        "every Sunday at two in the morning"
    )
    .await
    .unwrap()
    .is_some());
}

fn reads_the_mixed_ticket(prompt: &str) -> String {
    match agent_step(prompt) {
        0 => tools(json!([{"tool": "slack_read_channel", "args": {"channel": "CMIXED"}}])),
        1 => {
            let item = id_with(prompt, "MIXED-MARKER").unwrap_or_default();
            tools(json!([{"tool": "propose_memory", "args": {
                "statement": "The supplier trains the night shift on the new kiln controller in March.",
                "subject": "kiln controller", "predicate": "training", "value": "March",
                "kind": "decision",
                "evidence": [{"id": item, "quote": "the supplier trains the night shift in March"}]}}]))
        }
        _ => tools(json!([{"tool": "finish", "args": {"summary": "read it"}}])),
    }
}

/// An item with one passage matching a Korestra reply is marked on that passage
/// only: the rest is the source's own and is published as usual.
#[tokio::test]
async fn a_read_marks_only_the_passage_that_matches() {
    let f = fixture().await;
    let project = *f.project.as_uuid();
    sqlx::query("UPDATE sources SET config = $1 WHERE id = $2")
        .bind(json!({"channels": ["C1", "CMIXED"]}))
        .bind(f.slack_source)
        .execute(&f.pg.pool)
        .await
        .unwrap();
    chat_writes(&f).await;
    let live = FakeLive::default();
    let (svc, prompts) = model(reads_the_mixed_ticket);
    let report = run_project_agent(
        korestra_api::RunCtx {
            pool: &f.pg.pool,
            evidence: &f.state.evidence,
            model: &svc,
            model_name: "fake",
            live: Some(&live),
            context: f.ctx,
            project,
        },
        RunOptions {
            trigger: "manual",
            instruction: None,
            max_steps: MAX_STEPS,
            auto_publish: true,
            shared: false,
            notifier: None,
            compact_at: korestra_api::project_agent::COMPACT_REQUIRED,
            fresh_start: false,
            web: None,
        },
    )
    .await
    .unwrap();
    assert_eq!(report.status, "done", "{report:?}");
    let said = prompts.lock().unwrap().clone();
    let step1 = said.iter().find(|p| agent_step(p) == 1).unwrap();
    let marks: Vec<serde_json::Value> = tool_results(step1)
        .iter()
        .flat_map(|r| {
            r["result"]["korestra_own_words"]
                .as_array()
                .cloned()
                .unwrap_or_default()
        })
        .collect();
    assert_eq!(marks.len(), 1, "{step1}");
    let passages = marks[0]["passages"].as_array().cloned().unwrap_or_default();
    assert_eq!(passages.len(), 1, "{marks:?}");
    let passage = passages[0].as_str().unwrap();
    assert!(passage.contains("restarts every Sunday"), "{passage}");
    assert!(!passage.contains("supplier"), "{passage}");
    let note = marks[0]["note"].as_str().unwrap();
    assert!(note.contains("rest of this item"), "{note}");
    assert!(!note.contains("not an independent source"), "{note}");
    let status: String = sqlx::query_scalar(
        "SELECT status FROM proposals WHERE tenant_id = $1 AND project_id = $2
            AND payload->'candidate'->>'subject' = 'kiln controller'",
    )
    .bind(f.ctx.tenant_id.as_uuid())
    .bind(project)
    .fetch_one(&f.pg.pool)
    .await
    .unwrap();
    assert_eq!(status, "approved", "the ticket's own words are a source");
}

fn drafts_a_ticket(prompt: &str) -> String {
    match steps_so_far(prompt) {
        0 => tools(json!([{"tool": "propose_jira_issue",
                           "args": {"project_key": "PAY", "summary": "Payment retries back off",
                                    "description": TICKET}}])),
        _ => answer(
            json!([{"text": "Drafted the ticket for you to edit and apply.", "citation_ids": []}]),
        ),
    }
}

/// A write-back the person edits and applies is theirs: no fingerprint.
#[tokio::test]
async fn a_write_back_draft_is_not_korestra_own_words() {
    let f = fixture().await;
    let live = FakeLive::default();
    let (svc, _) = model(drafts_a_ticket);
    chat_turn(
        turn(&f, Some((&svc, "fake")), Some(&live), None),
        &ChatInput {
            message: "File a ticket for the retries".into(),
            history: vec![],
            include_sources: true,
            include_pending: false,
        },
    )
    .await
    .unwrap();
    let drafts: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM chat_actions WHERE tenant_id = $1 AND kind = 'create_jira_issue'",
    )
    .bind(f.ctx.tenant_id.as_uuid())
    .fetch_one(&f.pg.pool)
    .await
    .unwrap();
    assert_eq!(drafts, 1, "a card to apply");
    assert_eq!(
        count(
            &f,
            "SELECT count(*) FROM korestra_writings WHERE tenant_id = $1 AND project_id = $2
                AND kind = 'write_back'"
        )
        .await,
        0
    );
}
