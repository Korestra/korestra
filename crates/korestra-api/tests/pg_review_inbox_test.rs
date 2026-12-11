// SPDX-License-Identifier: Apache-2.0
//! The review inbox:
//!
//! * each item is shown once;
//! * auto-approved items: select, "mark read" or "reject";
//! * conflicts: select, "approve", "reject", or a third answer — both are
//!   right, or the person writes the statement;
//! * a conflict may be left open: no more reminders, answer any time;
//! * a decision is submitted, and an agent run in the background updates the
//!   memory, never a direct write.
//!
//! The model is scripted (an external boundary); the ledger is real.

use axum::http::StatusCode;
use serde_json::{json, Value};
use uuid::Uuid;

use korestra_api::distill::{distill_project, DistillLimits};
use korestra_model::ModelService;

#[path = "../../korestra-storage/tests/pg_retrieval_harness.rs"]
mod harness;
#[path = "support/loop_world.rs"]
mod loop_world;
use loop_world::{claim, extraction, World};

fn publishing() -> DistillLimits {
    DistillLimits {
        auto_publish: true,
        ..DistillLimits::default()
    }
}

async fn inbox(w: &World) -> Value {
    let (status, body) = w
        .call(
            "GET",
            &format!("/api/v1/projects/{}/review/inbox", w.project),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body
}

fn ids(list: &Value) -> Vec<String> {
    list.as_array()
        .unwrap()
        .iter()
        .map(|i| i["id"].as_str().unwrap().to_string())
        .collect()
}

async fn submit(w: &World, items: Value) -> (StatusCode, Value) {
    w.call(
        "POST",
        &format!("/api/v1/projects/{}/review/submissions", w.project),
        Some(json!({ "items": items })),
    )
    .await
}

/// Submit and wait for the background agent to finish.
async fn submit_and_wait(w: &World, items: Value) -> Value {
    let (status, body) = submit(w, items).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let id = body["submission_id"].as_str().unwrap().to_string();
    for _ in 0..100 {
        let (status, s) = w
            .call(
                "GET",
                &format!("/api/v1/projects/{}/review/submissions/{id}", w.project),
                None,
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{s}");
        if s["status"] == "applied" || s["status"] == "failed" {
            return s;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    panic!("submission {id} never finished");
}

async fn propose(w: &World, c: Value, limits: DistillLimits) {
    let model = ModelService::with_fixture_output(extraction(vec![c]));
    distill_project(
        &w.pg.pool,
        &w.evidence,
        &model,
        "fixture",
        w.ctx(),
        w.project,
        limits,
    )
    .await
    .unwrap();
}

// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_statement_that_conflicts_with_nothing_is_published_and_shown_once() {
    let mut w = World::new("added").await;
    // Something approved long ago is not shown again.
    w.approved("Billing", "currency", "EUR", "Invoices are issued in EUR.")
        .await;
    let text = "We settled on Stripe for card payments.";
    let rev = w.slack(text).await;
    let model = ModelService::with_fixture_output(extraction(vec![claim(
        "c1",
        "Card payments",
        "provider",
        "Stripe",
        "Card payments go through Stripe.",
        rev,
        "settled on Stripe for card payments",
    )]));
    let report = distill_project(
        &w.pg.pool,
        &w.evidence,
        &model,
        "fixture",
        w.ctx(),
        w.project,
        publishing(),
    )
    .await
    .unwrap();
    assert_eq!(report.auto_published, 1, "{report:?}");
    assert!(
        w.current_statements()
            .await
            .contains(&"Card payments go through Stripe.".to_string()),
        "published without a click"
    );

    let first = inbox(&w).await;
    assert!(first["conflicts"].as_array().unwrap().is_empty(), "{first}");
    let added = first["added"].as_array().unwrap().clone();
    assert_eq!(added.len(), 1, "only the new statement, once: {first}");
    assert_eq!(added[0]["actions"], json!(["mark_read", "reject"]));
    // Each quote says where it comes from, so the page can name and link it.
    assert_eq!(
        added[0]["candidate"]["evidence"][0]["source_provider"], "slack",
        "{first}"
    );
    let item = &added[0];

    let (status, body) = submit(
        &w,
        json!([{"proposal_id": item["id"], "proposal_version": item["proposal_version"],
                "action": "mark_read"}]),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    // Hidden from the moment it is submitted, not only once applied.
    assert!(inbox(&w).await["added"].as_array().unwrap().is_empty());
    let sid = body["submission_id"].as_str().unwrap();
    let mut done = Value::Null;
    for _ in 0..100 {
        done = w
            .call(
                "GET",
                &format!("/api/v1/projects/{}/review/submissions/{sid}", w.project),
                None,
            )
            .await
            .1;
        if done["status"] == "applied" {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert_eq!(done["status"], "applied", "{done}");
    assert_eq!(done["results"][0]["outcome"], "applied", "{done}");
    // Without a model the decisions still apply; the document says why not.
    assert!(
        done["memory_status"]
            .as_str()
            .unwrap()
            .starts_with("skipped"),
        "{done}"
    );

    let after = inbox(&w).await;
    for key in ["conflicts", "added", "waiting"] {
        assert!(after[key].as_array().unwrap().is_empty(), "{key}: {after}");
    }
    assert!(w
        .current_statements()
        .await
        .contains(&"Card payments go through Stripe.".to_string()));
    w.finish().await;
}

#[tokio::test]
async fn a_conflict_is_never_auto_published_and_approve_replaces_the_recorded_statement() {
    let mut w = World::new("approve").await;
    w.approved(
        "Orders database",
        "engine",
        "PostgreSQL",
        "Orders are stored in PostgreSQL.",
    )
    .await;
    let rev = w
        .slack("Change of plan: orders move to MySQL from next sprint.")
        .await;
    propose(
        &w,
        claim(
            "c1",
            "orders database",
            "Engine",
            "MySQL",
            "Orders move to MySQL from next sprint.",
            rev,
            "orders move to MySQL from next sprint",
        ),
        publishing(),
    )
    .await;
    assert_eq!(
        w.current_statements().await,
        vec!["Orders are stored in PostgreSQL.".to_string()],
        "a conflict waits for a person"
    );
    let first = inbox(&w).await;
    let conflicts = first["conflicts"].as_array().unwrap().clone();
    assert_eq!(conflicts.len(), 1, "{first}");
    assert!(first["added"].as_array().unwrap().is_empty(), "{first}");
    assert_eq!(
        conflicts[0]["actions"],
        json!(["approve", "reject", "both", "edit", "leave_open"])
    );

    let done = submit_and_wait(
        &w,
        json!([{"proposal_id": conflicts[0]["id"],
                "proposal_version": conflicts[0]["proposal_version"],
                "action": "approve"}]),
    )
    .await;
    assert_eq!(done["status"], "applied", "{done}");
    assert_eq!(
        w.current_statements().await,
        vec!["Orders move to MySQL from next sprint.".to_string()],
        "approve = the new statement replaces the recorded one"
    );
    assert!(inbox(&w).await["conflicts"].as_array().unwrap().is_empty());
    w.finish().await;
}

#[tokio::test]
async fn rejecting_a_conflict_keeps_what_is_recorded() {
    let mut w = World::new("keep").await;
    w.approved(
        "Orders database",
        "engine",
        "PostgreSQL",
        "Orders are stored in PostgreSQL.",
    )
    .await;
    let rev = w.slack("Someone said orders might move to MySQL.").await;
    propose(
        &w,
        claim(
            "c1",
            "Orders database",
            "engine",
            "MySQL",
            "Orders move to MySQL.",
            rev,
            "orders might move to MySQL",
        ),
        publishing(),
    )
    .await;
    let conflicts = inbox(&w).await["conflicts"].as_array().unwrap().clone();
    assert_eq!(conflicts.len(), 1);
    let done = submit_and_wait(
        &w,
        json!([{"proposal_id": conflicts[0]["id"],
                "proposal_version": conflicts[0]["proposal_version"],
                "action": "reject"}]),
    )
    .await;
    assert_eq!(done["results"][0]["outcome"], "applied", "{done}");
    assert_eq!(
        w.current_statements().await,
        vec!["Orders are stored in PostgreSQL.".to_string()]
    );
    assert!(inbox(&w).await["conflicts"].as_array().unwrap().is_empty());
    w.finish().await;
}

#[tokio::test]
async fn rejecting_an_auto_published_statement_withdraws_it_and_it_does_not_come_back() {
    let mut w = World::new("withdraw").await;
    let rev = w.slack("Deploys happen on Fridays.").await;
    let c = claim(
        "c1",
        "Deploys",
        "day",
        "Friday",
        "Deploys happen on Fridays.",
        rev,
        "Deploys happen on Fridays",
    );
    propose(&w, c, publishing()).await;
    assert_eq!(
        w.current_statements().await,
        vec!["Deploys happen on Fridays.".to_string()]
    );
    let added = inbox(&w).await["added"].as_array().unwrap().clone();
    let done = submit_and_wait(
        &w,
        json!([{"proposal_id": added[0]["id"], "proposal_version": added[0]["proposal_version"],
                "action": "reject"}]),
    )
    .await;
    assert_eq!(done["results"][0]["outcome"], "applied", "{done}");
    assert!(
        w.current_statements().await.is_empty(),
        "withdrawn from memory"
    );
    let latest: (String, String, String) = sqlx::query_as(
        "SELECT review_status, lifecycle, support FROM claim_history
          WHERE tenant_id = $1 AND project_id = $2 AND claim_id = $3
          ORDER BY claim_version DESC LIMIT 1",
    )
    .bind(w.tenant.as_uuid())
    .bind(w.project)
    .bind(Uuid::parse_str(added[0]["id"].as_str().unwrap()).unwrap())
    .fetch_one(&w.pg.pool)
    .await
    .unwrap();
    assert_eq!(
        latest,
        ("rejected".into(), "deprecated".into(), "withdrawn".into()),
        "history is appended, not rewritten"
    );

    // The same statement collected again is not proposed (and so not
    // published) a second time.
    let rev2 = w.slack("Reminder: deploys happen on Fridays.").await;
    let model = ModelService::with_fixture_output(extraction(vec![claim(
        "c1",
        "Deploys",
        "day",
        "Friday",
        "Deploys happen on Fridays.",
        rev2,
        "deploys happen on Fridays",
    )]));
    let report = distill_project(
        &w.pg.pool,
        &w.evidence,
        &model,
        "fixture",
        w.ctx(),
        w.project,
        publishing(),
    )
    .await
    .unwrap();
    assert_eq!(report.previously_rejected, 1, "{report:?}");
    assert_eq!(report.auto_published, 0, "{report:?}");
    assert!(w.current_statements().await.is_empty());
    let again = inbox(&w).await;
    assert!(again["added"].as_array().unwrap().is_empty(), "{again}");
    w.finish().await;
}

#[tokio::test]
async fn a_submission_refuses_what_an_item_does_not_allow_and_a_stale_view() {
    let mut w = World::new("refuse").await;
    w.approved(
        "Orders database",
        "engine",
        "PostgreSQL",
        "Orders are stored in PostgreSQL.",
    )
    .await;
    let rev = w.slack("Orders move to MySQL.").await;
    propose(
        &w,
        claim(
            "c1",
            "Orders database",
            "engine",
            "MySQL",
            "Orders move to MySQL.",
            rev,
            "Orders move to MySQL",
        ),
        publishing(),
    )
    .await;
    let conflict = inbox(&w).await["conflicts"][0].clone();
    let (status, body) = submit(
        &w,
        json!([{"proposal_id": conflict["id"], "proposal_version": conflict["proposal_version"],
                "action": "mark_read"}]),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"], "action_not_allowed");
    assert_eq!(
        body["allowed"],
        json!(["approve", "reject", "both", "edit", "leave_open"])
    );

    let (status, body) = submit(
        &w,
        json!([{"proposal_id": conflict["id"], "proposal_version": 99, "action": "approve"}]),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"], "stale_version");

    let (status, body) = submit(&w, json!([])).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

    // Nothing was recorded by the refused submissions.
    assert_eq!(
        inbox(&w).await["conflicts"].as_array().unwrap().len(),
        1,
        "still waiting"
    );
    w.finish().await;
}

#[tokio::test]
async fn with_auto_publish_off_a_new_statement_waits_for_approve() {
    let mut w = World::new("waiting").await;
    let rev = w.slack("Support hours are 9 to 5 CET.").await;
    propose(
        &w,
        claim(
            "c1",
            "Support",
            "hours",
            "9-5 CET",
            "Support hours are 9 to 5 CET.",
            rev,
            "Support hours are 9 to 5 CET",
        ),
        DistillLimits {
            auto_publish: false,
            ..DistillLimits::default()
        },
    )
    .await;
    assert!(w.current_statements().await.is_empty());
    let first = inbox(&w).await;
    let waiting = first["waiting"].as_array().unwrap().clone();
    assert_eq!(waiting.len(), 1, "{first}");
    assert_eq!(waiting[0]["actions"], json!(["approve", "reject"]));
    let done = submit_and_wait(
        &w,
        json!([{"proposal_id": waiting[0]["id"],
                "proposal_version": waiting[0]["proposal_version"], "action": "approve"}]),
    )
    .await;
    assert_eq!(done["results"][0]["outcome"], "applied", "{done}");
    assert_eq!(
        w.current_statements().await,
        vec!["Support hours are 9 to 5 CET.".to_string()]
    );
    let after = inbox(&w).await;
    assert!(ids(&after["waiting"]).is_empty(), "{after}");
    assert!(
        ids(&after["added"]).is_empty(),
        "approved by a person: nothing to acknowledge"
    );
    w.finish().await;
}

/// With nothing to review there is nothing to submit, so the memory document
/// must be writable on request (seen live: "not written yet — after your
/// first Submit" with an empty inbox).
#[tokio::test]
async fn the_memory_document_can_be_written_when_nothing_needs_review() {
    let w = World::new("memnow").await;
    w.approved("Billing", "currency", "EUR", "Invoices are issued in EUR.")
        .await;
    let (status, body) = w
        .call(
            "POST",
            &format!("/api/v1/projects/{}/memory", w.project),
            Some(json!({})),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let sid = body["submission_id"].as_str().unwrap().to_string();
    let mut done = Value::Null;
    for _ in 0..100 {
        done = w
            .call(
                "GET",
                &format!("/api/v1/projects/{}/review/submissions/{sid}", w.project),
                None,
            )
            .await
            .1;
        if done["status"] == "applied" {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert_eq!(done["status"], "applied", "{done}");
    assert_eq!(done["items"], 0, "{done}");
    // No model in tests: the status says why the document was not written.
    assert!(
        done["memory_status"]
            .as_str()
            .unwrap()
            .starts_with("skipped"),
        "{done}"
    );
    w.finish().await;
}

// ---------------------------------------------------------------------------
// The third answer: "say something else"
// ---------------------------------------------------------------------------

async fn orders_conflict(w: &mut World) -> Value {
    w.approved(
        "Orders database",
        "engine",
        "PostgreSQL",
        "Orders are stored in PostgreSQL.",
    )
    .await;
    let rev = w.slack("Archived orders are kept in MySQL.").await;
    propose(
        w,
        claim(
            "c1",
            "Orders database",
            "engine",
            "MySQL",
            "Archived orders are kept in MySQL.",
            rev,
            "Archived orders are kept in MySQL",
        ),
        publishing(),
    )
    .await;
    let conflicts = inbox(w).await["conflicts"].as_array().unwrap().clone();
    assert_eq!(conflicts.len(), 1, "{conflicts:?}");
    conflicts[0].clone()
}

#[tokio::test]
async fn both_correct_keeps_the_recorded_statement_and_adds_the_new_one() {
    let mut w = World::new("both").await;
    let c = orders_conflict(&mut w).await;
    let done = submit_and_wait(
        &w,
        json!([{"proposal_id": c["id"], "proposal_version": c["proposal_version"],
                "action": "both"}]),
    )
    .await;
    assert_eq!(done["results"][0]["outcome"], "applied", "{done}");
    let mut now = w.current_statements().await;
    now.sort();
    assert_eq!(
        now,
        vec![
            "Archived orders are kept in MySQL.".to_string(),
            "Orders are stored in PostgreSQL.".to_string()
        ],
        "not a conflict: both are memory"
    );
    assert!(inbox(&w).await["conflicts"].as_array().unwrap().is_empty());
    w.finish().await;
}

#[tokio::test]
async fn both_correct_on_two_waiting_statements_publishes_both() {
    let mut w = World::new("both2").await;
    let rev = w
        .slack("Refunds are reconciled nightly. Chargebacks are reconciled hourly.")
        .await;
    let model = ModelService::with_fixture_output(extraction(vec![
        claim(
            "c1",
            "Reconciliation",
            "frequency",
            "nightly",
            "Refunds are reconciled nightly.",
            rev,
            "Refunds are reconciled nightly",
        ),
        claim(
            "c2",
            "Reconciliation",
            "frequency",
            "hourly",
            "Chargebacks are reconciled hourly.",
            rev,
            "Chargebacks are reconciled hourly",
        ),
    ]));
    distill_project(
        &w.pg.pool,
        &w.evidence,
        &model,
        "fixture",
        w.ctx(),
        w.project,
        publishing(),
    )
    .await
    .unwrap();
    assert!(w.current_statements().await.is_empty(), "a conflict waits");
    let first = inbox(&w).await;
    let conflicts = first["conflicts"].as_array().unwrap().clone();
    assert_eq!(conflicts.len(), 1, "{first}");
    assert!(conflicts[0]["neighbor_proposal_id"].is_string(), "{first}");
    let done = submit_and_wait(
        &w,
        json!([{"proposal_id": conflicts[0]["id"],
                "proposal_version": conflicts[0]["proposal_version"], "action": "both"}]),
    )
    .await;
    assert_eq!(done["results"][0]["outcome"], "applied", "{done}");
    let mut now = w.current_statements().await;
    now.sort();
    assert_eq!(
        now,
        vec![
            "Chargebacks are reconciled hourly.".to_string(),
            "Refunds are reconciled nightly.".to_string()
        ]
    );
    let after = inbox(&w).await;
    assert!(
        after["conflicts"].as_array().unwrap().is_empty()
            && after["waiting"].as_array().unwrap().is_empty(),
        "{after}"
    );
    w.finish().await;
}

#[tokio::test]
async fn something_else_replaces_both_with_the_owners_statement() {
    let mut w = World::new("else").await;
    let c = orders_conflict(&mut w).await;

    // No statement: refused before anything is recorded.
    for bad in [json!(null), json!("   ")] {
        let (status, body) = submit(
            &w,
            json!([{"proposal_id": c["id"], "proposal_version": c["proposal_version"],
                    "action": "edit", "statement": bad}]),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(body["error"], "statement_required", "{body}");
    }
    assert_eq!(inbox(&w).await["conflicts"].as_array().unwrap().len(), 1);

    let mine = "Live orders are in PostgreSQL; MySQL was only evaluated for archives.";
    let done = submit_and_wait(
        &w,
        json!([{"proposal_id": c["id"], "proposal_version": c["proposal_version"],
                "action": "edit", "statement": format!("  {mine}  ")}]),
    )
    .await;
    assert_eq!(done["results"][0]["outcome"], "applied", "{done}");
    assert_eq!(
        w.current_statements().await,
        vec![mine.to_string()],
        "the owner's words replace both"
    );
    // Recorded as the owner's: the decision says edit, by the person.
    let (action, value): (String, String) = sqlx::query_as(
        "SELECT d.action, c.object_value FROM review_decisions d
           JOIN claims c ON c.tenant_id = d.tenant_id AND c.project_id = d.project_id
                        AND c.id = d.proposal_id
          WHERE d.tenant_id = $1 AND d.project_id = $2 AND d.proposal_id = $3",
    )
    .bind(w.ctx().tenant_id.as_uuid())
    .bind(w.project)
    .bind(Uuid::parse_str(c["id"].as_str().unwrap()).unwrap())
    .fetch_one(&w.pg.pool)
    .await
    .unwrap();
    assert_eq!(action, "edit");
    assert_eq!(value, mine, "the claim's value is what the owner said");
    let superseded: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM claim_history WHERE tenant_id = $1 AND project_id = $2
            AND statement = 'Orders are stored in PostgreSQL.' AND lifecycle = 'superseded'",
    )
    .bind(w.ctx().tenant_id.as_uuid())
    .bind(w.project)
    .fetch_one(&w.pg.pool)
    .await
    .unwrap();
    assert_eq!(superseded, 1, "history keeps the old statement");

    // Read again, neither original statement comes back.
    let rev = w
        .slack("Reminder: orders are stored in PostgreSQL; archived orders are kept in MySQL.")
        .await;
    let model = ModelService::with_fixture_output(extraction(vec![
        claim(
            "c1",
            "Orders database",
            "engine",
            "MySQL",
            "Archived orders are kept in MySQL.",
            rev,
            "archived orders are kept in MySQL",
        ),
        claim(
            "c2",
            "Orders database",
            "engine",
            "PostgreSQL",
            "Orders are stored in PostgreSQL.",
            rev,
            "orders are stored in PostgreSQL",
        ),
    ]));
    let report = distill_project(
        &w.pg.pool,
        &w.evidence,
        &model,
        "fixture",
        w.ctx(),
        w.project,
        publishing(),
    )
    .await
    .unwrap();
    assert_eq!(report.previously_rejected, 2, "{report:?}");
    assert!(inbox(&w).await["conflicts"].as_array().unwrap().is_empty());
    assert_eq!(w.current_statements().await, vec![mine.to_string()]);
    w.finish().await;
}

struct Quiet;

impl korestra_api::notify::Notifier for Quiet {
    fn channel(&self) -> &'static str {
        "desktop"
    }
    fn deliver(&self, _: &korestra_api::notify::NotificationMessage) -> Result<(), String> {
        Ok(())
    }
}

async fn routed(w: &World, proposal: &Value) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*) FROM review_routing WHERE tenant_id = $1 AND project_id = $2
            AND proposal_id = $3",
    )
    .bind(w.ctx().tenant_id.as_uuid())
    .bind(w.project)
    .bind(Uuid::parse_str(proposal["id"].as_str().unwrap()).unwrap())
    .fetch_one(&w.pg.pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn a_conflict_can_be_left_open_without_reminders_and_answered_later() {
    let mut w = World::new("leave").await;
    let c = orders_conflict(&mut w).await;
    let tenant = *w.ctx().tenant_id.as_uuid();
    let first = korestra_api::notify::notify_project(&w.pg.pool, tenant, w.project, &Quiet)
        .await
        .unwrap();
    assert_eq!(first.counts.conflicts, 1, "told once: {first:?}");
    assert_eq!(routed(&w, &c).await, 1);

    let done = submit_and_wait(
        &w,
        json!([{"proposal_id": c["id"], "proposal_version": c["proposal_version"],
                "action": "leave_open"}]),
    )
    .await;
    assert_eq!(done["results"][0]["outcome"], "applied", "{done}");
    // Still a question, marked as left open; memory unchanged.
    let after = inbox(&w).await;
    let conflicts = after["conflicts"].as_array().unwrap();
    assert_eq!(conflicts.len(), 1, "{after}");
    assert!(conflicts[0]["left_open_at"].is_string(), "{after}");
    assert_eq!(
        w.current_statements().await,
        vec!["Orders are stored in PostgreSQL.".to_string()]
    );
    // No more reminders about it.
    korestra_api::notify::notify_project(&w.pg.pool, tenant, w.project, &Quiet)
        .await
        .unwrap();
    assert_eq!(routed(&w, &c).await, 0, "not routed for reminders");

    // It can still be answered at any time.
    let done = submit_and_wait(
        &w,
        json!([{"proposal_id": conflicts[0]["id"],
                "proposal_version": conflicts[0]["proposal_version"], "action": "reject"}]),
    )
    .await;
    assert_eq!(done["results"][0]["outcome"], "applied", "{done}");
    assert!(inbox(&w).await["conflicts"].as_array().unwrap().is_empty());
    w.finish().await;
}

#[tokio::test]
async fn a_newer_source_can_settle_a_conflict_for_the_recorded_statement() {
    let mut w = World::new("settle").await;
    let c = orders_conflict(&mut w).await;
    let conflict = Uuid::parse_str(c["id"].as_str().unwrap()).unwrap();
    let tenant = *w.ctx().tenant_id.as_uuid();
    let actor = *w.ctx().principal_id.as_uuid();
    let settle = |rev: Uuid, quote: &str| korestra_api::inbox::Settlement {
        answer: "recorded".into(),
        source: "slack #orders".into(),
        evidence: vec![korestra_api::review::EvidenceRef {
            revision_id: rev.to_string(),
            locator: "slack #orders".into(),
            quote: quote.into(),
            own_words: None,
        }],
        why: "the team confirmed it".into(),
    };
    let rev = w
        .slack("Confirmed: all orders, archived too, stay in PostgreSQL.")
        .await;
    korestra_api::inbox::settle_from_source(
        &w.pg.pool,
        tenant,
        w.project,
        actor,
        conflict,
        settle(rev, "all orders, archived too, stay in PostgreSQL"),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(
        w.current_statements().await,
        vec!["Orders are stored in PostgreSQL.".to_string()]
    );
    let after = inbox(&w).await;
    assert!(after["conflicts"].as_array().unwrap().is_empty(), "{after}");
    assert_eq!(after["settled"][0]["settled_by"]["answer"], "recorded");
    // The recorded statement now cites what settled it.
    let quotes: Vec<String> = sqlx::query_scalar(
        "SELECT l.quote FROM evidence_links l JOIN claim_history h
            ON h.tenant_id = l.tenant_id AND h.project_id = l.project_id AND h.claim_id = l.claim_id
          WHERE l.tenant_id = $1 AND l.project_id = $2
            AND h.statement = 'Orders are stored in PostgreSQL.'",
    )
    .bind(tenant)
    .bind(w.project)
    .fetch_all(&w.pg.pool)
    .await
    .unwrap();
    assert!(
        quotes.iter().any(|q| q.contains("archived too")),
        "{quotes:?}"
    );
    // A second answer to the same conflict is refused.
    let again = korestra_api::inbox::settle_from_source(
        &w.pg.pool,
        tenant,
        w.project,
        actor,
        conflict,
        settle(rev, "all orders, archived too, stay in PostgreSQL"),
    )
    .await
    .unwrap();
    assert!(again.unwrap_err().contains("already answered"));

    // Mark read: seen once, then gone.
    let s = after["settled"][0].clone();
    let done = submit_and_wait(
        &w,
        json!([{"proposal_id": s["id"], "proposal_version": s["proposal_version"],
                "action": "mark_read"}]),
    )
    .await;
    assert_eq!(done["results"][0]["outcome"], "applied", "{done}");
    assert!(inbox(&w).await["settled"].as_array().unwrap().is_empty());
    w.finish().await;
}

/// Korestra's own words copied into a source
/// cannot settle a conflict, and a conflict whose new statement rests on
/// them is only the owner's to answer.
#[tokio::test]
async fn korestra_own_words_never_settle_a_conflict() {
    let mut w = World::new("own-words").await;
    let c = orders_conflict(&mut w).await;
    let conflict = Uuid::parse_str(c["id"].as_str().unwrap()).unwrap();
    let tenant = *w.ctx().tenant_id.as_uuid();
    let actor = *w.ctx().principal_id.as_uuid();
    let rev = w
        .slack("Confirmed: all orders, archived too, stay in PostgreSQL.")
        .await;
    let settle = |own_words: Option<String>| korestra_api::inbox::Settlement {
        answer: "recorded".into(),
        source: "slack #orders".into(),
        evidence: vec![korestra_api::review::EvidenceRef {
            revision_id: rev.to_string(),
            locator: "slack #orders".into(),
            quote: "all orders, archived too, stay in PostgreSQL".into(),
            own_words,
        }],
        why: "the team confirmed it".into(),
    };
    let refused = korestra_api::inbox::settle_from_source(
        &w.pg.pool,
        tenant,
        w.project,
        actor,
        conflict,
        settle(Some(
            concat!(
                "a chat reply ",
                korestra_domain::product!(),
                " wrote on 2026-10-20"
            )
            .into(),
        )),
    )
    .await
    .unwrap();
    assert!(
        refused.unwrap_err().contains(concat!(
            korestra_domain::product!(),
            "'s own words cannot settle"
        )),
        "a pasted reply is not a newer source"
    );
    // The conflict's new statement itself rests on Korestra's own words.
    sqlx::query(concat!(
        "UPDATE proposals
            SET payload = jsonb_set(payload, '{candidate,evidence,0,own_words}',
                                    '\"a chat reply ",
        korestra_domain::product!(),
        " wrote on 2026-10-20\"')
          WHERE tenant_id = $1 AND project_id = $2 AND id = $3"
    ))
    .bind(tenant)
    .bind(w.project)
    .bind(conflict)
    .execute(&w.pg.pool)
    .await
    .unwrap();
    let refused = korestra_api::inbox::settle_from_source(
        &w.pg.pool,
        tenant,
        w.project,
        actor,
        conflict,
        settle(None),
    )
    .await
    .unwrap();
    assert!(
        refused.unwrap_err().contains("only the owner answers it"),
        "the owner decides"
    );
    let after = inbox(&w).await;
    assert_eq!(after["conflicts"].as_array().unwrap().len(), 1, "{after}");
    w.finish().await;
}

/// A decision may have been made in conversation, with no record in Slack or
/// Confluence; the model then decides which side counts, so few conflicts are
/// left for a person. With no record that
/// decides it, the agent answers by which source is authoritative; the side
/// it keeps keeps its own evidence, and the owner can still reopen it.
#[tokio::test]
async fn the_agent_answers_a_conflict_no_record_decides_by_which_source_counts() {
    let mut w = World::new("judged").await;
    let c = orders_conflict(&mut w).await;
    let conflict = Uuid::parse_str(c["id"].as_str().unwrap()).unwrap();
    let tenant = *w.ctx().tenant_id.as_uuid();
    let actor = *w.ctx().principal_id.as_uuid();
    korestra_api::inbox::settle_from_source(
        &w.pg.pool,
        tenant,
        w.project,
        actor,
        conflict,
        korestra_api::inbox::Settlement {
            answer: "new".into(),
            source: String::new(),
            evidence: vec![],
            why: "the archive job in the code writes to MySQL; the code is what runs now".into(),
        },
    )
    .await
    .unwrap()
    .expect("a judgement needs no new record");
    let after = inbox(&w).await;
    assert!(after["conflicts"].as_array().unwrap().is_empty(), "{after}");
    let settled = &after["settled"][0];
    assert_eq!(settled["settled_by"]["answer"], "new", "{after}");
    assert!(
        settled["settled_by"]["source"]
            .as_str()
            .unwrap()
            .contains("judged"),
        "{settled}"
    );
    assert_eq!(
        settled["settled_by"]["evidence"][0]["quote"], "Archived orders are kept in MySQL",
        "the side it keeps keeps its own evidence: {settled}"
    );
    assert_eq!(settled["actions"], json!(["mark_read", "reopen"]));
    w.finish().await;
}
