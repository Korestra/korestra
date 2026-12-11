// SPDX-License-Identifier: Apache-2.0
//! Citation freshness, on a real
//! ledger:
//!
//! - a memory citation says whether the statement is still current, read
//!   when the chat is opened, and the date of the source revision it rests
//!   on; a statement withdrawn later shows as withdrawn (its text stays: only
//!   revocation purges);
//! - a reference that is an item's history (a page version, a changelog
//!   entry) is labelled history, with its date — never as current memory.

use serde_json::json;
use uuid::Uuid;

use korestra_api::chat::{create_session, load_session, start_turn, TurnOptions};

#[path = "support/chat_fixture.rs"]
mod chat_fixture;
#[path = "../../korestra-storage/tests/pg_retrieval_harness.rs"]
mod harness;
use chat_fixture::*;

const OPTS: TurnOptions = TurnOptions {
    include_sources: true,
    include_pending: false,
};

fn cites_both(prompt: &str) -> String {
    if steps_so_far(prompt) == 0 {
        return tools(json!([
            {"tool": "search_memory", "args": {"query": "JWT token header"}},
            {"tool": "search_sources", "args": {"query": "renamed header HISTORYMARK"}}
        ]));
    }
    let claim = id_with(prompt, "`token` request header").expect("memory found");
    let history = id_with(prompt, "HISTORYMARK")
        .unwrap_or_else(|| panic!("history found: {:?}", tool_results(prompt)));
    answer(json!([
        {"text": "Clients send the JWT in a token header.", "citation_ids": [claim]},
        {"text": "The header was renamed once.", "citation_ids": [history]}
    ]))
}

#[tokio::test]
async fn citations_say_current_or_withdrawn_with_dates_and_history_is_history() {
    let f = fixture().await;
    let pool = f.pg.pool.clone();
    let (tenant, project) = (*f.ctx.tenant_id.as_uuid(), *f.project.as_uuid());
    // Index what is kept first, so the entry below is not re-indexed away.
    korestra_api::reference_index::index_pending(&pool, &f.state.evidence, tenant, project, 50)
        .await
        .unwrap();
    // A history entry of the Slack decision: one earlier version of it.
    sqlx::query(
        "UPDATE source_revisions SET event_timestamp = '2026-08-03T10:00:00Z'
          WHERE tenant_id = $1 AND project_id = $2 AND id = $3",
    )
    .bind(tenant)
    .bind(project)
    .bind(f.slack_rev)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO reference_entries (tenant_id, project_id, source_id, revision_id, entry_no,
                                        item_ref, entry_kind, history_key, actor, occurred_at,
                                        observed_at, body, indexed_at)
         VALUES ($1, $2, $3, $4, 99, 'slack/eng/1', 'history', 'version:1', 'Olive',
                 '2026-07-01T09:00:00Z', NOW(),
                 'HISTORYMARK version 1: the renamed header was Authorization', NOW())",
    )
    .bind(tenant)
    .bind(project)
    .bind(f.slack_source)
    .bind(f.slack_rev)
    .execute(&pool)
    .await
    .unwrap();

    let s = create_session(&pool, f.ctx, f.project, "Which header?")
        .await
        .unwrap();
    let (m, _) = model(cites_both);
    start_turn(
        korestra_api::OwnedRunCtx {
            pool: pool.clone(),
            evidence: f.state.evidence.clone(),
            model: (Some((m, "fake".into()))).map(|(m, n)| (m, n, None)),
            live: None,
            context: f.ctx,
            project: f.project,
            scope: None,
        },
        s.id,
        "Which header carries the JWT?".into(),
        OPTS,
    )
    .await
    .unwrap()
    .await
    .unwrap();
    let cites = |view: &korestra_api::chat::SessionView| {
        let reply = view.messages[1].reply.clone().unwrap();
        (
            reply["sections"][0]["citations"][0].clone(),
            reply["sections"][1]["citations"][0].clone(),
        )
    };
    let view = load_session(&pool, f.ctx, f.project, None, s.id)
        .await
        .unwrap()
        .unwrap();
    let (claim, history) = cites(&view);
    assert_eq!(claim["status"], "current", "{claim}");
    assert_eq!(claim["source_date"], "2026-08-03", "{claim}");
    assert_eq!(history["status"], "history", "{history}");
    assert_eq!(history["source_date"], "2026-07-01", "{history}");
    assert!(
        history["label"].as_str().unwrap().starts_with("history"),
        "{history}"
    );

    // Withdrawn later: the citation says so; the reply stays.
    sqlx::query(
        "INSERT INTO claim_history (tenant_id, project_id, claim_id, claim_version, subject,
                                    predicate, object_value, kind, modality, scope,
                                    review_status, lifecycle, dispute, support, known_at,
                                    recorded_by, evidence_revision_ids, statement, created_at)
         SELECT tenant_id, project_id, claim_id, claim_version + 1, subject, predicate,
                object_value, kind, modality, scope, 'rejected', 'deprecated', dispute,
                'withdrawn', NOW(), recorded_by, evidence_revision_ids, statement, NOW()
           FROM claim_history WHERE tenant_id = $1 AND project_id = $2 AND claim_id = $3
          ORDER BY claim_version DESC LIMIT 1",
    )
    .bind(tenant)
    .bind(project)
    .bind(f.claim)
    .execute(&pool)
    .await
    .unwrap();
    let view = load_session(&pool, f.ctx, f.project, None, s.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(view.messages[1].status, "complete");
    let (claim, _) = cites(&view);
    assert_eq!(claim["status"], "withdrawn", "{claim}");
    let _ = Uuid::nil();

    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}
