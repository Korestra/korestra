// SPDX-License-Identifier: Apache-2.0
//! Durable source-event inbox.
//!
//! Acceptance: "events durable/deduped". The pre-existing GitHub webhook
//! helper only had a process-local HashSet, so a restart lost the dedupe
//! set and a redelivery appended duplicate work. This suite pins the
//! durable behavior.
//!
//! Negative cases (task prompt):
//! - FORGED delivery: a bad signature is recorded as rejected and is never
//!   processable. It must not be silently dropped (that hides an attack)
//!   and must not be processed (that trusts it).
//! - REPLAYED delivery: the same delivery id + body arriving twice yields
//!   exactly one pending work item.

use korestra_domain::*;
use korestra_storage::events::{EventInbox, EventReceipt, ReceiptOutcome, Verification};
use korestra_storage::ledger::*;
use sqlx::PgPool;

mod harness {
    include!("pg_retrieval_harness.rs");
}
use harness::TempPostgres;

async fn setup() -> (TempPostgres, EventInbox, TenantId, ProjectId, SourceId) {
    let pg = TempPostgres::start().await.expect("start postgres");
    run_embedded_migrations(&pg.pool).await.expect("migrate");
    let store = PgLedgerStore::new(pg.pool.clone());
    let tenant = TenantId::new();
    store
        .create_tenant(
            &Tenant::new(
                tenant,
                "Inbox Tenant".into(),
                Slug::parse(&format!("ib-{}", &tenant.to_string()[..8])).unwrap(),
                None,
                None,
            )
            .unwrap(),
        )
        .await
        .unwrap();
    let projects = korestra_storage::PgProjectStore::new(pg.pool.clone());
    let project = Project::new(
        tenant,
        "Inbox Project".into(),
        Slug::parse("inbox-project").unwrap(),
        "/srv/inbox",
        vec![],
        vec![],
    )
    .unwrap();
    projects.create_project(&project).await.unwrap();
    let source_id = SourceId::new();
    store
        .create_source(
            &Source::new(
                tenant,
                project.id,
                source_id,
                "github".into(),
                "inbox-source".into(),
                "".into(),
                None,
                serde_json::json!({}),
            )
            .unwrap(),
        )
        .await
        .unwrap();
    let inbox = EventInbox::new(pg.pool.clone());
    (pg, inbox, tenant, project.id, source_id)
}

fn receipt(tenant: TenantId, project: ProjectId, source: SourceId, delivery: &str) -> EventReceipt {
    EventReceipt {
        tenant_id: tenant,
        project_id: project,
        source_id: source,
        provider: "github".into(),
        delivery_id: delivery.into(),
        event_type: "push".into(),
        body: b"{\"ref\":\"refs/heads/main\"}".to_vec(),
        verification: Verification::Verified,
    }
}

async fn pending_count(pool: &PgPool, tenant: TenantId, project: ProjectId) -> i64 {
    sqlx::query_scalar(
        "SELECT COUNT(*) FROM source_event_inbox
          WHERE tenant_id=$1 AND project_id=$2 AND process_state='pending'",
    )
    .bind(*tenant.as_uuid())
    .bind(*project.as_uuid())
    .fetch_one(pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn a_replayed_delivery_is_deduped_and_queues_work_once() {
    let (pg, inbox, t, p, s) = setup().await;
    let r = receipt(t, p, s, "delivery-aaa");

    let first = inbox.record(&r).await.expect("first receipt persists");
    assert_eq!(
        first,
        ReceiptOutcome::Accepted,
        "a fresh verified delivery is accepted"
    );
    assert_eq!(pending_count(&pg.pool, t, p).await, 1);

    // At-least-once redelivery of the SAME delivery id and body.
    let second = inbox.record(&r).await.expect("replay is not an error");
    assert_eq!(
        second,
        ReceiptOutcome::Duplicate,
        "a redelivery must be recognised as a duplicate, not new work"
    );
    assert_eq!(
        pending_count(&pg.pool, t, p).await,
        1,
        "a replay must not append duplicate work"
    );

    // Durability: a NEW inbox over the same pool (i.e. after a restart —
    // no shared in-process state) must still see the replay as a duplicate.
    let restarted = EventInbox::new(pg.pool.clone());
    assert_eq!(
        restarted.record(&r).await.expect("post-restart replay"),
        ReceiptOutcome::Duplicate,
        "dedupe must survive a process restart (durable, not in-memory)"
    );
    assert_eq!(pending_count(&pg.pool, t, p).await, 1);
}

#[tokio::test]
async fn a_forged_delivery_is_recorded_but_never_processable() {
    let (pg, inbox, t, p, s) = setup().await;
    let mut forged = receipt(t, p, s, "delivery-forged");
    forged.verification = Verification::Rejected("signature mismatch".into());

    let outcome = inbox
        .record(&forged)
        .await
        .expect("forged receipt recorded");
    assert_eq!(
        outcome,
        ReceiptOutcome::Refused,
        "a forged delivery is refused, not accepted"
    );

    // Recorded for audit (an attack is visible), but NOT queued as work.
    assert_eq!(
        pending_count(&pg.pool, t, p).await,
        0,
        "a forged delivery must never become pending work"
    );
    let (state, reason): (String, Option<String>) = sqlx::query_as(
        "SELECT process_state, refusal_reason FROM source_event_inbox
          WHERE tenant_id=$1 AND project_id=$2 AND delivery_id='delivery-forged'",
    )
    .bind(*t.as_uuid())
    .bind(*p.as_uuid())
    .fetch_one(&pg.pool)
    .await
    .expect("the forged delivery IS recorded (not silently dropped)");
    assert_eq!(state, "refused");
    assert!(reason.is_some(), "refusal must carry its reason");

    // The refused row must not be claimable as work.
    let claimed = inbox.claim_pending(t, p, s, 10).await.expect("claim");
    assert!(
        claimed.is_empty(),
        "refused deliveries must not be handed to the worker: {claimed:?}"
    );
}

#[tokio::test]
async fn the_raw_private_payload_is_never_persisted() {
    // Provider bodies are private source content. The inbox stores a digest
    // so replay/equality can be decided, never the body itself.
    let (pg, inbox, t, p, s) = setup().await;
    let mut r = receipt(t, p, s, "delivery-secret");
    r.body = b"{\"secret\":\"CANARY-DO-NOT-PERSIST\"}".to_vec();
    inbox.record(&r).await.expect("recorded");

    let dump: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT delivery_id, dedupe_key, payload_digest FROM source_event_inbox
          WHERE tenant_id=$1 AND project_id=$2",
    )
    .bind(*t.as_uuid())
    .bind(*p.as_uuid())
    .fetch_all(&pg.pool)
    .await
    .unwrap();
    let joined = format!("{dump:?}");
    assert!(
        !joined.contains("CANARY-DO-NOT-PERSIST"),
        "the raw payload must not be stored: {joined}"
    );
    // The digest is still a stable function of the body.
    assert!(dump[0].2.len() == 64, "digest is a sha256 hex string");
}

#[tokio::test]
async fn claiming_marks_processed_exactly_once() {
    let (pg, inbox, t, p, s) = setup().await;
    inbox.record(&receipt(t, p, s, "delivery-1")).await.unwrap();
    inbox.record(&receipt(t, p, s, "delivery-2")).await.unwrap();

    let claimed = inbox.claim_pending(t, p, s, 10).await.unwrap();
    assert_eq!(claimed.len(), 2, "both verified deliveries are work");

    for id in &claimed {
        inbox.mark_processed(t, p, s, *id).await.unwrap();
    }
    assert_eq!(
        pending_count(&pg.pool, t, p).await,
        0,
        "processed deliveries leave the queue"
    );
    // Idempotent: a second drain finds nothing (no duplicate reconciliation).
    assert!(inbox.claim_pending(t, p, s, 10).await.unwrap().is_empty());
}
