// SPDX-License-Identifier: Apache-2.0
//! The daily loop, checked end to end on a real ledger:
//!
//! * new material is checked for conflicts, and the owner is told;
//! * a conflict waits for a person to say which statement is correct;
//! * at the scheduled time the work runs and leaves a summary to read;
//! * transcripts are a source.
//!
//! Each piece has its own tests; these drive them together.
//! The model is scripted here (an external boundary); the live model is
//! exercised by a live drill.

use axum::http::StatusCode;
use base64::Engine as _;
use serde_json::json;
use std::sync::{Arc, Mutex};
use uuid::Uuid;

use korestra_api::distill::{distill_project, DistillLimits};
use korestra_model::ModelService;

#[path = "../../korestra-storage/tests/pg_retrieval_harness.rs"]
mod harness;
#[path = "support/loop_world.rs"]
mod loop_world;
use loop_world::{claim, extraction, Scripted, World};

// ---------------------------------------------------------------------------
// 1. A changed conclusion is a conflict, and the reviewer must say which is
//    correct.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_changed_conclusion_is_a_conflict_that_needs_an_explicit_answer() {
    let mut w = World::new("changed").await;
    let old = w
        .approved(
            "Orders database",
            "engine",
            "PostgreSQL",
            "Orders are stored in PostgreSQL.",
        )
        .await;
    let text = "Change of plan: orders move to MySQL from next sprint.";
    let rev = w.slack(text).await;
    // The model words the subject and predicate differently in case only;
    // structural pairs now go to the conflict classifier instead of bypassing it.
    let model = ModelService::new(
        Box::new(Scripted {
            extraction: extraction(vec![claim(
                "c1",
                "orders database",
                "Engine",
                "MySQL",
                "Orders move to MySQL from next sprint.",
                rev,
                "orders move to MySQL from next sprint",
            )]),
            conflict: json!({"schema_version":"conflict-classification-v1","comparisons":[
                {"candidate_id":"K1","related_id":"N1","relationship":"contradiction",
                 "scope_comparison":"same database","time_comparison":"unresolved",
                 "reason":"Orders database engine is PostgreSQL vs MySQL.",
                 "missing_information":[],"reviewer_question":"Is Orders database PostgreSQL or MySQL?"}]})
            .to_string(),
            prompts: Arc::new(Mutex::new(Vec::new())),
        }),
        u64::MAX,
    );
    let report = distill_project(
        &w.pg.pool,
        &w.evidence,
        &model,
        "fixture",
        w.ctx(),
        w.project,
        DistillLimits::default(),
    )
    .await
    .unwrap();
    assert_eq!(report.proposals_created, 1, "{report:?}");

    let items = w.open_items().await;
    assert_eq!(items.len(), 1);
    let item = &items[0];
    assert_eq!(
        item["relationship"], "contradiction",
        "same subject and predicate, different value, no time or scope that separates them: {item}"
    );
    assert_eq!(
        item["neighbor"]["statement"],
        "Orders are stored in PostgreSQL."
    );
    assert_eq!(item["neighbor"]["claim_id"], old.to_string());
    let actions: Vec<&str> = item["actions"]
        .as_array()
        .expect("the server says which decisions are allowed")
        .iter()
        .map(|a| a.as_str().unwrap())
        .collect();
    assert!(actions.contains(&"supersede") && actions.contains(&"keep_current"));
    assert!(
        !actions.contains(&"approve_new"),
        "a plain approve would leave both current"
    );
    let id = item["id"].as_str().unwrap();
    let version = item["proposal_version"].as_u64().unwrap();

    // Not in a batch.
    let (status, body) = w
        .call(
            "POST",
            &format!("/api/v1/projects/{}/review/batch", w.project),
            Some(json!({"decision":"approve","items":[{"proposal_id":id,"proposal_version":version}]})),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"], "unresolved_conflict_in_batch");

    // Not by a plain approve either.
    let (status, body) = w
        .call(
            "POST",
            &format!("/api/v1/projects/{}/proposals/{id}/resolve", w.project),
            Some(json!({"proposal_version": version, "decision": "approve_new"})),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"], "conflict_needs_explicit_resolution");

    // The reviewer says the new one is correct: exactly one current claim.
    let (status, body) = w
        .call(
            "POST",
            &format!("/api/v1/projects/{}/proposals/{id}/resolve", w.project),
            Some(json!({"proposal_version": version, "decision": "supersede"})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        w.current_statements().await,
        vec!["Orders move to MySQL from next sprint.".to_string()]
    );
    w.finish().await;
}

// ---------------------------------------------------------------------------
// 2. The same change in different words is found, and the model says how the
//    two relate. The review flag is still decided in code.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_change_in_different_words_is_found_and_classified() {
    let mut w = World::new("worded").await;
    w.approved(
        "v2 release",
        "ships on",
        "Friday",
        "The v2 release ships on Friday.",
    )
    .await;
    // Unrelated approved memory must not be dragged into the comparison.
    w.approved(
        "invoice PDFs",
        "rendered with",
        "wkhtmltopdf",
        "Invoice PDFs are rendered with wkhtmltopdf.",
    )
    .await;
    let rev = w
        .slack("Update: the v2 launch slips to Monday because QA found blockers.")
        .await;
    let prompts = Arc::new(Mutex::new(Vec::new()));
    let model = ModelService::new(
        Box::new(Scripted {
            extraction: extraction(vec![claim(
                "c1",
                "v2 launch",
                "release date",
                "Monday",
                "The v2 launch slips to Monday.",
                rev,
                "the v2 launch slips to Monday",
            )]),
            conflict: json!({"schema_version":"conflict-classification-v1","comparisons":[
                {"candidate_id":"K1","related_id":"N1","relationship":"contradiction",
                 "scope_comparison":"same release","time_comparison":"both current",
                 "reason":"Friday versus Monday for the same release",
                 "missing_information":[],
                 "reviewer_question":"Does v2 ship on Friday or on Monday?"}]})
            .to_string(),
            prompts: prompts.clone(),
        }),
        u64::MAX,
    );
    distill_project(
        &w.pg.pool,
        &w.evidence,
        &model,
        "scripted",
        w.ctx(),
        w.project,
        DistillLimits::default(),
    )
    .await
    .unwrap();

    let asked = prompts.lock().unwrap().clone();
    let conflict_prompt = asked
        .iter()
        .find(|p| p.contains("conflict-classification-v1"))
        .expect("related memory is shown to the model for classification");
    assert!(conflict_prompt.contains("The v2 release ships on Friday."));
    assert!(
        !conflict_prompt.contains("wkhtmltopdf"),
        "unrelated memory is not sent"
    );

    let items = w.open_items().await;
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["relationship"], "contradiction", "{}", items[0]);
    assert_eq!(
        items[0]["neighbor"]["statement"],
        "The v2 release ships on Friday."
    );
    assert!(
        items[0]["missing_information"]
            .to_string()
            .contains("Does v2 ship on Friday or on Monday?"),
        "the reviewer sees the question to answer: {}",
        items[0]
    );
    w.finish().await;
}

/// A comparison that could not run never reads as "no conflict".
#[tokio::test]
async fn when_the_comparison_fails_the_pair_is_still_shown_as_a_conflict() {
    let mut w = World::new("cmpfail").await;
    w.approved(
        "v2 release",
        "ships on",
        "Friday",
        "The v2 release ships on Friday.",
    )
    .await;
    let rev = w
        .slack("Update: the v2 launch slips to Monday because QA found blockers.")
        .await;
    let model = ModelService::new(
        Box::new(Scripted {
            extraction: extraction(vec![claim(
                "c1",
                "v2 launch",
                "release date",
                "Monday",
                "The v2 launch slips to Monday.",
                rev,
                "the v2 launch slips to Monday",
            )]),
            conflict: "I am not JSON".into(),
            prompts: Arc::new(Mutex::new(Vec::new())),
        }),
        u64::MAX,
    );
    distill_project(
        &w.pg.pool,
        &w.evidence,
        &model,
        "scripted",
        w.ctx(),
        w.project,
        DistillLimits::default(),
    )
    .await
    .unwrap();
    let items = w.open_items().await;
    assert_eq!(items.len(), 1);
    assert_ne!(items[0]["relationship"], "new", "{}", items[0]);
    assert!(!items[0]["actions"]
        .as_array()
        .unwrap()
        .iter()
        .any(|a| a == "approve_new"));
    assert!(items[0]["missing_information"]
        .to_string()
        .contains("comparison failed"));
    w.finish().await;
}

// ---------------------------------------------------------------------------
// 3. Two contradicting statements found in the same pass cannot both be
//    approved — the day-one baseline is where this bites.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn two_contradicting_new_statements_are_not_both_approvable() {
    let mut w = World::new("pending").await;
    let r1 = w
        .slack("Decision: the public API rate limit is 100 requests per minute.")
        .await;
    let r2 = w
        .slack("Correction: the public API rate limit is 500 requests per minute.")
        .await;
    let model = ModelService::new(
        Box::new(Scripted {
            extraction: extraction(vec![
                claim(
                    "c1",
                    "public API rate limit",
                    "limit",
                    "100/min",
                    "The public API rate limit is 100 requests per minute.",
                    r1,
                    "the public API rate limit is 100 requests per minute",
                ),
                claim(
                    "c2",
                    "public API rate limit",
                    "limit",
                    "500/min",
                    "The public API rate limit is 500 requests per minute.",
                    r2,
                    "the public API rate limit is 500 requests per minute",
                ),
            ]),
            conflict: json!({"schema_version":"conflict-classification-v1","comparisons":[
                {"candidate_id":"K1","related_id":"N1","relationship":"contradiction",
                 "scope_comparison":"same public API","time_comparison":"same",
                 "reason":"100 requests/min contradicts 500 requests/min.",
                 "missing_information":[],"reviewer_question":"Is the rate limit 100/min or 500/min?"}]})
            .to_string(),
            prompts: Arc::new(Mutex::new(Vec::new())),
        }),
        u64::MAX,
    );
    let report = distill_project(
        &w.pg.pool,
        &w.evidence,
        &model,
        "fixture",
        w.ctx(),
        w.project,
        DistillLimits::default(),
    )
    .await
    .unwrap();
    assert_eq!(report.proposals_created, 2, "{report:?}");

    let items = w.open_items().await;
    let hundred = items
        .iter()
        .find(|i| {
            i["candidate"]["statement"]
                .as_str()
                .unwrap()
                .contains("100")
        })
        .unwrap()
        .clone();
    let five = items
        .iter()
        .find(|i| {
            i["candidate"]["statement"]
                .as_str()
                .unwrap()
                .contains("500")
        })
        .unwrap()
        .clone();
    assert_eq!(five["relationship"], "contradiction", "{five}");
    assert_eq!(five["neighbor_proposal_id"], hundred["id"]);
    assert!(
        hundred["contested_by"]
            .as_array()
            .unwrap()
            .contains(&five["id"]),
        "{hundred}"
    );

    // Neither goes through a batch, and the contested one cannot be approved
    // on its own while the other is open.
    let (status, body) = w
        .call(
            "POST",
            &format!("/api/v1/projects/{}/review/batch", w.project),
            Some(json!({"decision":"approve","items":[
                {"proposal_id":hundred["id"],"proposal_version":hundred["proposal_version"]}]})),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    let (status, body) = w
        .call(
            "POST",
            &format!(
                "/api/v1/projects/{}/proposals/{}/resolve",
                w.project,
                hundred["id"].as_str().unwrap()
            ),
            Some(
                json!({"proposal_version": hundred["proposal_version"], "decision": "approve_new"}),
            ),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"], "contested_by_open_proposal");

    // The reviewer says 500 is correct: 100 is closed in the same decision.
    let (status, body) = w
        .call(
            "POST",
            &format!(
                "/api/v1/projects/{}/proposals/{}/resolve",
                w.project,
                five["id"].as_str().unwrap()
            ),
            Some(json!({"proposal_version": five["proposal_version"], "decision": "supersede"})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(w.open_items().await.is_empty(), "nothing left to decide");
    assert_eq!(
        w.current_statements().await,
        vec!["The public API rate limit is 500 requests per minute.".to_string()]
    );
    w.finish().await;
}

// ---------------------------------------------------------------------------
// 6. A meeting transcript becomes cited, approved memory.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn an_uploaded_transcript_becomes_cited_memory_after_approval() {
    let w = World::new("upload").await;
    let vtt = "WEBVTT\n\n00:00:01.000 --> 00:00:06.000\n<v Priya>We agreed the invoice service will use Stripe for card payments.\n\n00:00:06.000 --> 00:00:09.000\n<v Ravi>Agreed, Stripe it is.\n";
    let (status, body) = w
        .call(
            "POST",
            &format!("/api/v1/projects/{}/uploads", w.project),
            Some(json!({
                "filename": "payments-sync.vtt",
                "content_base64": base64::engine::general_purpose::STANDARD.encode(vtt),
            })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");

    let rev: Option<Uuid> = sqlx::query_scalar(
        "SELECT r.id FROM source_revisions r
           JOIN sources s ON s.tenant_id=r.tenant_id AND s.project_id=r.project_id AND s.id=r.source_id
          WHERE r.tenant_id=$1 AND r.project_id=$2 AND s.provider='upload'",
    )
    .bind(w.tenant.as_uuid())
    .bind(w.project)
    .fetch_optional(&w.pg.pool)
    .await
    .unwrap();
    let rev = rev.expect("an upload is a revision distillation can read");

    let model = ModelService::with_fixture_output(extraction(vec![claim(
        "c1",
        "invoice service",
        "card payments provider",
        "Stripe",
        "The invoice service uses Stripe for card payments.",
        rev,
        "Priya: We agreed the invoice service will use Stripe for card payments.",
    )]));
    let report = distill_project(
        &w.pg.pool,
        &w.evidence,
        &model,
        "fixture",
        w.ctx(),
        w.project,
        DistillLimits::default(),
    )
    .await
    .unwrap();
    assert_eq!(
        report.proposals_created, 1,
        "the transcript is read with its speakers: {report:?}"
    );
    let items = w.open_items().await;
    let id = items[0]["id"].as_str().unwrap();
    assert!(items[0]["candidate"]["evidence"][0]["locator"]
        .as_str()
        .unwrap()
        .contains("payments-sync.vtt"));
    let (status, _) = w
        .call(
            "POST",
            &format!("/api/v1/projects/{}/proposals/{id}/resolve", w.project),
            Some(json!({"proposal_version": 1, "decision": "approve_new"})),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let (_, answer) = w
        .call(
            "POST",
            &format!("/api/v1/projects/{}/answers", w.project),
            Some(json!({"question": "Which provider handles card payments for the invoice service?"})),
        )
        .await;
    assert_eq!(answer["abstained"], false, "{answer}");
    assert_eq!(
        answer["sentences"][0]["citations"][0]["revision_id"],
        rev.to_string()
    );
    w.finish().await;
}
