// SPDX-License-Identifier: Apache-2.0
//! Review routing, aging and notification safety.
//!
//! Acceptance: "notifications safe" + negative case "duplicate nagging
//! proposal".
//!
//! - A re-derived proposal for UNCHANGED evidence must reuse its routing
//!   row (same fingerprint) instead of creating a second queue entry that
//!   nags the reviewer again.
//! - Notification is bounded: once notified, a proposal is not re-notified
//!   until its snooze elapses.
//! - A notification payload carries METADATA ONLY. It must never contain
//!   claim statements or evidence quotes, because a notification can reach
//!   a channel the recipient is not authorized to read source content in.

use korestra_domain::*;
use korestra_storage::ledger::*;
use korestra_storage::review_routing::{Notification, ReviewRouter};
use uuid::Uuid;

mod harness {
    include!("pg_retrieval_harness.rs");
}
use harness::TempPostgres;

async fn setup() -> (TempPostgres, ReviewRouter, TenantId, ProjectId) {
    let pg = TempPostgres::start().await.expect("start postgres");
    run_embedded_migrations(&pg.pool).await.expect("migrate");
    let store = PgLedgerStore::new(pg.pool.clone());
    let tenant = TenantId::new();
    store
        .create_tenant(
            &Tenant::new(
                tenant,
                "Routing Tenant".into(),
                Slug::parse(&format!("rt-{}", &tenant.to_string()[..8])).unwrap(),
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
        "Routing Project".into(),
        Slug::parse("routing-project").unwrap(),
        "/srv/routing",
        vec![],
        vec![],
    )
    .unwrap();
    projects.create_project(&project).await.unwrap();
    let router = ReviewRouter::new(pg.pool.clone());
    (pg, router, tenant, project.id)
}

#[tokio::test]
async fn a_rederived_proposal_reuses_its_routing_row_instead_of_nagging_again() {
    let (pg, router, t, p) = setup().await;
    // Two DIFFERENT proposal ids carrying the SAME meaning: this is exactly
    // what a re-run of the conflict engine over unchanged evidence produces.
    let fingerprint = ReviewRouter::fingerprint(
        "contradiction",
        "payments gateway|uses|token bucket",
        "payments gateway|uses|leaky bucket",
    );
    let first_id = Uuid::new_v4();
    let second_id = Uuid::new_v4();

    let first = router
        .upsert(t, p, first_id, &fingerprint, None)
        .await
        .expect("first routing row");
    assert!(first.is_new, "a genuinely new meaning creates a row");

    let second = router
        .upsert(t, p, second_id, &fingerprint, None)
        .await
        .expect("re-derived proposal");
    assert!(
        !second.is_new,
        "an identical meaning must NOT create a second queue entry"
    );
    assert_eq!(
        second.proposal_id, first_id,
        "the routing row keeps pointing at the ORIGINAL proposal so its \
         age and notification history are preserved"
    );
    assert_eq!(
        second.first_seen_at, first.first_seen_at,
        "re-derivation must not reset the age clock (that would hide backlog)"
    );

    let rows: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM review_routing WHERE tenant_id=$1 AND project_id=$2",
    )
    .bind(*t.as_uuid())
    .bind(*p.as_uuid())
    .fetch_one(&pg.pool)
    .await
    .unwrap();
    assert_eq!(rows, 1, "exactly one routing row per meaning");

    // A genuinely DIFFERENT meaning still gets its own row (the dedupe must
    // not swallow real new work).
    let other =
        ReviewRouter::fingerprint("contradiction", "billing|uses|stripe", "billing|uses|adyen");
    let third = router
        .upsert(t, p, Uuid::new_v4(), &other, None)
        .await
        .unwrap();
    assert!(third.is_new, "a different meaning is new work");
}

#[tokio::test]
async fn notification_is_bounded_and_carries_metadata_only() {
    let (_pg, router, t, p) = setup().await;
    let fp = ReviewRouter::fingerprint("contradiction", "a|b|c", "a|b|d");
    let id = Uuid::new_v4();
    router.upsert(t, p, id, &fp, Some("owner")).await.unwrap();

    // First notification is due.
    let due = router.due_notifications(t, p, 3600).await.unwrap();
    assert_eq!(due.len(), 1, "a fresh unreviewed proposal is notifiable");
    let n: &Notification = &due[0];
    assert_eq!(n.proposal_id, id);
    assert_eq!(n.assignee.as_deref(), Some("owner"));

    // SAFETY: the notification must be metadata only. Assert on the whole
    // serialized payload so a future field addition cannot smuggle content.
    let payload = serde_json::to_string(n).unwrap();
    for forbidden in ["token bucket", "quote", "statement", "evidence"] {
        assert!(
            !payload.contains(forbidden),
            "notification must not carry source content ({forbidden}): {payload}"
        );
    }

    // Record it, then confirm the nag is bounded: not due again inside the
    // snooze window.
    router.record_notified(t, p, id, 3600).await.unwrap();
    assert!(
        router
            .due_notifications(t, p, 3600)
            .await
            .unwrap()
            .is_empty(),
        "a just-notified proposal must not be re-notified immediately"
    );

    // With a zero window it becomes due again (the bound is time, not a
    // one-shot flag — a stale backlog still gets surfaced eventually).
    let again = router.due_notifications(t, p, 0).await.unwrap();
    assert_eq!(again.len(), 1, "after the window elapses it is due again");
    assert_eq!(again[0].notify_count, 1, "notification count is tracked");
}

#[tokio::test]
async fn resolved_proposals_leave_the_notification_queue() {
    let (_pg, router, t, p) = setup().await;
    let fp = ReviewRouter::fingerprint("possible_supersession", "x|y|z", "x|y|w");
    let id = Uuid::new_v4();
    router.upsert(t, p, id, &fp, None).await.unwrap();
    assert_eq!(router.due_notifications(t, p, 3600).await.unwrap().len(), 1);

    // Once the reviewer has decided, the proposal must stop nagging.
    router.clear(t, p, id).await.expect("clear on resolution");
    assert!(
        router
            .due_notifications(t, p, 3600)
            .await
            .unwrap()
            .is_empty(),
        "a resolved proposal must not keep notifying"
    );

    // And a later re-derivation of the SAME meaning is new work again
    // (evidence changed enough for the engine to re-raise it).
    let re = router
        .upsert(t, p, Uuid::new_v4(), &fp, None)
        .await
        .unwrap();
    assert!(
        re.is_new,
        "after resolution the meaning may legitimately be raised again"
    );
}
