// SPDX-License-Identifier: Apache-2.0
//! References (RAG) keep everything, with who, when and what changed.
//!
//! What these tests hold the product to, through chat's `search_sources`:
//! - a Confluence page's every recorded update says who made it, when, with
//!   what message, and which lines were added and removed;
//! - a page's comments carry their author and time;
//! - a Jira issue says who reported it, who it is assigned to, and each
//!   changelog entry (who changed which field, when, from → to);
//! - a Slack message says who wrote it and when;
//! - the worker indexes after collecting, so an item far older than the
//!   newest 2 000 of its source is still found;
//! - an item found to be about another project stays out.

use serde_json::{json, Value};
use uuid::Uuid;

use korestra_api::chat::{chat_turn, ChatInput};

#[path = "support/chat_fixture.rs"]
mod chat_fixture;
#[path = "../../korestra-storage/tests/pg_retrieval_harness.rs"]
mod harness;
use chat_fixture::*;

fn input(message: &str) -> ChatInput {
    ChatInput {
        message: message.into(),
        history: vec![],
        include_sources: true,
        include_pending: false,
    }
}

async fn put(
    f: &Fixture,
    source: Uuid,
    item: &str,
    native: &str,
    observed: &str,
    record: Value,
) -> Uuid {
    let obj = f.state.evidence.put(record.to_string().as_bytes()).unwrap();
    let rev = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO source_revisions
           (tenant_id,project_id,source_id,id,native_version,item_ref,content_hash,
            observed_timestamp,object_ref,created_at)
         VALUES ($1,$2,$3,$4,$5,$6,$7,$8::timestamptz,$9,NOW())",
    )
    .bind(f.ctx.tenant_id.as_uuid())
    .bind(f.project.as_uuid())
    .bind(source)
    .bind(rev)
    .bind(native)
    .bind(item)
    .bind(format!("hash-{item}-{native}"))
    .bind(observed)
    .bind(obj.as_str())
    .execute(&f.pg.pool)
    .await
    .unwrap();
    keep(f, source, rev).await;
    rev
}

/// What the project agent kept as a reference:
/// only kept items are in the index.
async fn keep(f: &Fixture, source: Uuid, rev: Uuid) {
    sqlx::query(
        "INSERT INTO agent_kept (tenant_id, project_id, revision_id, source_id, why, kept_at)
         VALUES ($1, $2, $3, $4, 'test', NOW())
         ON CONFLICT DO NOTHING",
    )
    .bind(f.ctx.tenant_id.as_uuid())
    .bind(f.project.as_uuid())
    .bind(rev)
    .bind(source)
    .execute(&f.pg.pool)
    .await
    .unwrap();
}

/// The texts of every S item the model was shown this turn.
fn source_texts(prompts: &[String]) -> Vec<String> {
    let last = prompts.last().expect("the model was called");
    tool_results(last)
        .into_iter()
        .filter(|r| r["tool"] == "search_sources")
        .flat_map(|r| r["result"]["items"].as_array().cloned().unwrap_or_default())
        .map(|i| i["text"].as_str().unwrap_or("").to_string())
        .collect()
}

fn searcher(prompt: &str) -> String {
    // One query per step, taken from the question's own line after "Q:".
    let queries: Vec<String> = question_of(prompt)
        .split(" | ")
        .map(|q| q.trim_start_matches("Q:").trim().to_string())
        .collect();
    let step = steps_so_far(prompt);
    if step < queries.len() {
        return tools(json!([{"tool": "search_sources", "args": {"query": queries[step]}}]));
    }
    answer(json!([{"text": "Found it.", "citation_ids": []}]))
}

#[tokio::test]
async fn every_update_says_who_when_and_what_changed() {
    let f = fixture().await;
    put(
        &f,
        f.confluence_source,
        "confluence\u{1f}confluence:eng\u{1f}77",
        "v3#aaaa",
        "2026-03-04T00:00:00Z",
        json!({
            "kind": "confluence_page", "id": "77", "space_key": "ENG",
            "title": "Order storage", "status": "current",
            "body_text": "Orders are stored in PostgreSQL. Invoices join orders by customer.",
            "version_number": 3, "version_created_at": "2026-03-02T10:00:00Z",
            "version_author": "Bob Stone",
            "versions": [
                {"number": 2, "author": "Alice Wong", "created_at": "2026-02-01T09:00:00Z",
                 "message": "first draft", "minor_edit": false,
                 "body_text": "Orders are stored in MongoDB. Invoices join orders by customer."},
                {"number": 3, "author": "Bob Stone", "created_at": "2026-03-02T10:00:00Z",
                 "message": "switch orders to PostgreSQL", "minor_edit": false,
                 "body_text": "Orders are stored in PostgreSQL. Invoices join orders by customer."}
            ],
            "comments": [
                {"id": "c1", "author": "Carol Diaz", "created": "2026-03-03T08:00:00Z",
                 "body_text": "Agreed: MongoDB could not do the joins we need for invoices."}
            ]
        }),
    )
    .await;
    put(
        &f,
        f.jira_source,
        "jira\u{1f}jira:pay\u{1f}PAY-9",
        "2026-04-02#bbbb",
        "2026-04-03T00:00:00Z",
        json!({
            "kind": "jira_issue", "key": "PAY-9", "project": "PAY",
            "summary": "Reconcile refunds nightly", "issue_type": "Task",
            "status": {"name": "Done", "category": "Done"},
            "created": "2026-03-20T09:00:00Z", "updated": "2026-04-02T16:00:00Z",
            "reporter": "Frank Moss", "assignee": "Dana Lee",
            "description_text": "Refunds must be reconciled against the bank file every night.",
            "comments": [{"id": "10", "author": "Dana Lee", "created": "2026-04-01T11:00:00Z",
                          "body_text": "Using the bank's SFTP drop; the API has no refund feed."}],
            "changelog": [
                {"id": "501", "author": "Dana Lee", "created": "2026-03-25T10:00:00Z",
                 "items": [{"field": "status", "from": "To Do", "to": "In Progress"}]},
                {"id": "502", "author": "Dana Lee", "created": "2026-04-02T16:00:00Z",
                 "items": [{"field": "status", "from": "In Progress", "to": "Done"}]}
            ],
            "changelog_complete": true
        }),
    )
    .await;
    put(
        &f,
        f.slack_source,
        "slack/eng/77",
        "v1",
        "2026-09-18T12:00:00Z",
        json!({"kind": "slack_message", "subtype": null, "channel": "C1",
               "channel_name": "eng", "ts": "1789723273.253499", "user": "U7",
               "user_name": "Eve Park",
               "text": "We picked SFTP for refunds because the bank throttles its API."}),
    )
    .await;

    let (svc, prompts) = model(searcher);
    chat_turn(
        turn(&f, Some((&svc, "fake")), None, None),
        &input(
            "Q: orders PostgreSQL MongoDB changed | Q: MongoDB joins invoices | \
             Q: PAY-9 refunds status Done | Q: SFTP refunds bank",
        ),
    )
    .await
    .unwrap();
    let texts = source_texts(&prompts.lock().unwrap());
    let has = |all: &[&str]| texts.iter().any(|t| all.iter().all(|n| t.contains(n)));

    assert!(
        has(&[
            "Bob Stone",
            "2026-03-02",
            "version 3",
            "switch orders to PostgreSQL",
            "- Orders are stored in MongoDB.",
            "+ Orders are stored in PostgreSQL.",
        ]),
        "a page update says who, when, why and what changed: {texts:#?}"
    );
    assert!(
        has(&["Alice Wong", "2026-02-01", "version 2"]),
        "the earlier update is kept too: {texts:#?}"
    );
    assert!(
        has(&["Carol Diaz", "2026-03-03", "joins we need for invoices"]),
        "a comment says who wrote it and when: {texts:#?}"
    );
    assert!(
        has(&[
            "PAY-9",
            "Frank Moss",
            "Dana Lee",
            "Refunds must be reconciled"
        ]),
        "an issue says who reported it and who it is assigned to: {texts:#?}"
    );
    assert!(
        has(&["Dana Lee", "2026-04-02", "status: In Progress → Done"]),
        "a changelog entry says who changed which field, when, from and to: {texts:#?}"
    );
    assert!(
        has(&["Eve Park", "2026-09-18", "bank throttles its API"]),
        "a Slack message says who wrote it and when: {texts:#?}"
    );

    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}

#[tokio::test]
async fn the_worker_indexes_so_an_old_item_is_still_found() {
    let f = fixture().await;
    // The item asked about, collected long ago …
    put(
        &f,
        f.slack_source,
        "slack/eng/old",
        "v1",
        "2025-01-01T00:00:00Z",
        json!({"kind": "slack_message", "subtype": null, "channel_name": "eng",
               "user_name": "Gus Hale",
               "text": "We chose the zeolite catalyst because it survives the reactor's 400 degree peaks."}),
    )
    .await;
    // … an item set aside as another project's …
    let other = put(
        &f,
        f.slack_source,
        "slack/eng/other",
        "v1",
        "2025-01-02T00:00:00Z",
        json!({"kind": "slack_message", "subtype": null, "channel_name": "eng",
               "text": "Plant B: the zeolite catalyst order for the other customer ships Monday."}),
    )
    .await;
    sqlx::query(
        "INSERT INTO item_relevance (tenant_id,project_id,source_id,item_ref,container,verdict,
                                     reason,decided_by,revision_id,basis_hash,decided_at)
         VALUES ($1,$2,$3,'slack/eng/other','eng','not_relevant','Plant B','model',$4,'h',NOW())",
    )
    .bind(f.ctx.tenant_id.as_uuid())
    .bind(f.project.as_uuid())
    .bind(f.slack_source)
    .bind(other)
    .execute(&f.pg.pool)
    .await
    .unwrap();
    // … and 2 100 newer messages from the same channel.
    let filler = f
        .state
        .evidence
        .put(
            json!({"kind": "slack_message", "subtype": null, "channel_name": "eng",
                   "text": "Standup notes: nothing blocked today, carry on."})
            .to_string()
            .as_bytes(),
        )
        .unwrap();
    sqlx::query(
        "INSERT INTO source_revisions
           (tenant_id,project_id,source_id,id,native_version,item_ref,content_hash,
            observed_timestamp,object_ref,created_at)
         SELECT $1,$2,$3,gen_random_uuid(),'v1','slack/eng/f' || g,'hash-f' || g,
                '2026-01-01T00:00:00Z'::timestamptz + make_interval(mins => g),$4,NOW()
           FROM generate_series(1, 2100) g",
    )
    .bind(f.ctx.tenant_id.as_uuid())
    .bind(f.project.as_uuid())
    .bind(f.slack_source)
    .bind(filler.as_str())
    .execute(&f.pg.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO agent_kept (tenant_id, project_id, revision_id, source_id, why, kept_at)
         SELECT tenant_id, project_id, id, source_id, 'test', NOW() FROM source_revisions
          WHERE tenant_id = $1 AND project_id = $2 AND item_ref LIKE 'slack/eng/f%'",
    )
    .bind(f.ctx.tenant_id.as_uuid())
    .bind(f.project.as_uuid())
    .execute(&f.pg.pool)
    .await
    .unwrap();

    // The references are indexed (what every distillation pass and
    // `korestra references index` do).
    korestra_api::reference_index::index_all(
        &f.pg.pool,
        &f.state.evidence,
        *f.ctx.tenant_id.as_uuid(),
        *f.project.as_uuid(),
    )
    .await
    .unwrap();

    let (svc, prompts) = model(searcher);
    chat_turn(
        turn(&f, Some((&svc, "fake")), None, None),
        &input("Q: zeolite catalyst reactor"),
    )
    .await
    .unwrap();
    let texts = source_texts(&prompts.lock().unwrap());
    assert!(
        texts
            .iter()
            .any(|t| t.contains("400 degree peaks") && t.contains("Gus Hale")),
        "the old message is found, with its author: {texts:#?}"
    );
    assert!(
        !texts.iter().any(|t| t.contains("Plant B")),
        "another project's message stays out: {texts:#?}"
    );

    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}

/// A deleted project's references are dropped with its other projections,
/// and never rebuilt from the retained evidence.
#[tokio::test]
async fn a_deleted_projects_references_are_dropped_and_never_rebuilt() {
    let f = fixture().await;
    let (tenant, project) = (*f.ctx.tenant_id.as_uuid(), *f.project.as_uuid());
    let count = || async {
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM reference_entries WHERE tenant_id = $1 AND project_id = $2",
        )
        .bind(tenant)
        .bind(project)
        .fetch_one(&f.pg.pool)
        .await
        .unwrap()
    };
    keep(&f, f.slack_source, f.slack_rev).await;
    keep(&f, f.github_source, f.commit_rev).await;
    korestra_api::reference_index::index_all(&f.pg.pool, &f.state.evidence, tenant, project)
        .await
        .unwrap();
    assert!(count().await > 0);

    korestra_storage::lifecycle::ProjectLifecycleService::new(f.pg.pool.clone())
        .delete(f.ctx.tenant_id, f.project, "owner", "references test")
        .await
        .unwrap();
    assert_eq!(count().await, 0, "dropped with the project");
    let again =
        korestra_api::reference_index::index_all(&f.pg.pool, &f.state.evidence, tenant, project)
            .await
            .unwrap();
    assert_eq!(again.revisions, 0, "{again:?}");
    assert_eq!(count().await, 0, "never rebuilt");
    assert!(korestra_api::reference_index::search(
        &f.pg.pool,
        None,
        tenant,
        project,
        "JWT token",
        10
    )
    .await
    .unwrap()
    .is_empty());

    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}
