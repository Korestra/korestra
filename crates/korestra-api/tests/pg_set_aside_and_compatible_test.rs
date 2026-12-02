// SPDX-License-Identifier: Apache-2.0
//! Set-aside review and "published as compatible",
//! on a real ledger.
//!
//! - the owner lists what the agent set aside (a project item that can be
//!   ignored; an extraction pass's "not about this
//!   project" verdict is not listed), puts an item back or keeps it set
//!   aside; their decision outlives a changed description and a later model
//!   verdict, and so does the agent's;
//! - a statement published because the model called it compatible with a
//!   recorded one (`scoped_variation`) is listed with BOTH statements and
//!   their quotes until the owner keeps it or rejects it; Reject withdraws
//!   the new statement through the normal review path.

use std::sync::{Arc, Mutex};

use axum::http::StatusCode;
use serde_json::{json, Value};
use uuid::Uuid;

use korestra_api::distill::{distill_project, DistillLimits};
use korestra_model::ModelService;

#[path = "../../korestra-storage/tests/pg_retrieval_harness.rs"]
mod harness;
#[path = "support/loop_world.rs"]
mod loop_world;
use loop_world::{claim, extraction, Scripted, World};

/// `basis` `agent`: the project agent set it aside; else an extraction
/// pass judged it against that name and description.
async fn set_aside(w: &World, item_ref: &str, basis: &str) {
    let reason = if basis == "agent" {
        "set aside: archived campaign copy"
    } else {
        "not about this project"
    };
    sqlx::query(
        "INSERT INTO item_relevance (tenant_id, project_id, source_id, item_ref, container,
                                     verdict, reason, decided_by, basis_hash, decided_at)
         VALUES ($1, $2, $3, $4, 'eng', 'not_relevant', $6, 'model', $5, NOW())",
    )
    .bind(w.tenant.as_uuid())
    .bind(w.project)
    .bind(w.source.unwrap())
    .bind(item_ref)
    .bind(basis)
    .bind(reason)
    .execute(&w.pg.pool)
    .await
    .unwrap();
}

async fn verdict(w: &World, item_ref: &str) -> Option<(String, String)> {
    sqlx::query_as(
        "SELECT verdict, decided_by FROM item_relevance
          WHERE tenant_id = $1 AND project_id = $2 AND item_ref = $3",
    )
    .bind(w.tenant.as_uuid())
    .bind(w.project)
    .bind(item_ref)
    .fetch_optional(&w.pg.pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn the_owner_puts_a_set_aside_item_back_or_keeps_it_excluded() {
    let mut w = World::new("aside").await;
    let rev_a = w.slack("Landing page copy for the spring campaign.").await;
    let rev_b = w.slack("Marketing budget for Q3.").await;
    let rev_c = w.slack("Office party on Friday.").await;
    let rev_d = w.slack("Spring campaign copy, first draft.").await;
    let (a, b, c, d) = (
        format!("slack/eng/{rev_a}"),
        format!("slack/eng/{rev_b}"),
        format!("slack/eng/{rev_c}"),
        format!("slack/eng/{rev_d}"),
    );
    let (name, description) =
        korestra_api::relevance::name_and_description(&w.pg.pool, *w.tenant.as_uuid(), w.project)
            .await
            .unwrap();
    let basis = korestra_api::relevance::basis_hash(&name, &description);
    for item in [&a, &b, &d] {
        set_aside(&w, item, "agent").await;
    }
    set_aside(&w, &c, &basis).await;
    let url = format!("/api/v1/projects/{}/set-aside", w.project);

    let (status, listed) = w.call("GET", &url, None).await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    let items = listed["items"].as_array().unwrap();
    assert_eq!(items.len(), 3, "not the extraction pass's: {listed}");
    assert!(items
        .iter()
        .all(|i| i["item_ref"].as_str() != Some(c.as_str())));
    assert!(items[0]["reason"].as_str().unwrap().contains("archived"));
    assert_eq!(items[0]["provider"], "slack");
    assert_eq!(items[0]["decided_by"], "model");

    let decide = |item: &str, action: &str| json!({"source_id": w.source.unwrap(), "item_ref": item, "action": action});
    let (status, body) = w
        .call(
            "POST",
            &format!("{url}/decide"),
            Some(decide(&a, "put_back")),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = w
        .call(
            "POST",
            &format!("{url}/decide"),
            Some(decide(&b, "keep_excluded")),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, _) = w
        .call(
            "POST",
            &format!("{url}/decide"),
            Some(decide(&b, "delete_it")),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    assert_eq!(
        verdict(&w, &a).await,
        Some(("relevant".into(), "owner".into()))
    );
    assert_eq!(
        verdict(&w, &b).await,
        Some(("not_relevant".into(), "owner".into()))
    );
    let (_, listed) = w.call("GET", &url, None).await;
    let refs: Vec<&str> = listed["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["item_ref"].as_str().unwrap())
        .collect();
    assert!(!refs.contains(&a.as_str()), "put back: {listed}");
    assert!(refs.contains(&b.as_str()) && refs.contains(&d.as_str()));

    // A new description re-opens an extraction pass's verdicts, not the
    // owner's nor what the agent set aside.
    sqlx::query("UPDATE projects SET description = 'Now about billing.' WHERE id = $1")
        .bind(w.project)
        .execute(&w.pg.pool)
        .await
        .unwrap();
    korestra_api::relevance::Judge::load(&w.pg.pool, *w.tenant.as_uuid(), w.project)
        .await
        .unwrap();
    assert_eq!(
        verdict(&w, &c).await,
        None,
        "the model's verdict is re-opened"
    );
    assert_eq!(
        verdict(&w, &d).await,
        Some(("not_relevant".into(), "model".into())),
        "the agent's set-aside stays"
    );
    assert_eq!(
        verdict(&w, &a).await,
        Some(("relevant".into(), "owner".into()))
    );
    assert_eq!(
        verdict(&w, &b).await,
        Some(("not_relevant".into(), "owner".into()))
    );

    // A later model verdict does not override the owner's.
    korestra_api::relevance::record(
        &w.pg.pool,
        korestra_api::ProjectScope::new(*w.tenant.as_uuid(), w.project),
        korestra_api::relevance::VerdictInput {
            source: w.source.unwrap(),
            item_ref: &a,
            container: "eng",
            relevant: false,
            reason: "not about this project: still marketing",
            decided_by: "model",
            revision: rev_a,
            basis: "x",
        },
    )
    .await
    .unwrap();
    assert_eq!(
        verdict(&w, &a).await,
        Some(("relevant".into(), "owner".into()))
    );
    w.finish().await;
}

fn scoped(prompts: Arc<Mutex<Vec<String>>>, rev: Uuid) -> ModelService {
    ModelService::new(
        Box::new(Scripted {
            extraction: extraction(vec![claim(
                "c1",
                "CI pipeline",
                "test branch suite",
                "smoke tests only",
                "The test branch pipeline runs only the smoke tests on every push.",
                rev,
                "test branch pipeline runs only the smoke tests",
            )]),
            conflict: json!({"schema_version":"conflict-classification-v1","comparisons":[
            {"candidate_id":"K1","related_id":"N1","relationship":"scoped_variation",
             "scope_comparison":"K1 is the test branch, N1 the default branch",
             "time_comparison":"both current",
             "reason":"They are compatible: different branches.",
             "missing_information":[],"reviewer_question":""}]})
            .to_string(),
            prompts,
        }),
        u64::MAX,
    )
}

async fn compatible_pair(w: &mut World) -> Value {
    // The recorded statement, published with its own quote.
    let rev = w
        .slack("The default branch pipeline runs the full test suite on every push.")
        .await;
    let first = ModelService::with_fixture_output(extraction(vec![claim(
        "c0",
        "CI pipeline",
        "default branch suite",
        "the full test suite",
        "The default branch pipeline runs the full test suite on every push.",
        rev,
        "default branch pipeline runs the full test suite",
    )]));
    let limits = DistillLimits {
        auto_publish: true,
        ..DistillLimits::default()
    };
    distill_project(
        &w.pg.pool,
        &w.evidence,
        &first,
        "fixture",
        w.ctx(),
        w.project,
        limits,
    )
    .await
    .unwrap();
    let rev2 = w
        .slack("FYI the test branch pipeline runs only the smoke tests on every push.")
        .await;
    let report = distill_project(
        &w.pg.pool,
        &w.evidence,
        &scoped(Arc::new(Mutex::new(vec![])), rev2),
        "fixture",
        w.ctx(),
        w.project,
        limits,
    )
    .await
    .unwrap();
    assert_eq!(report.auto_published, 1, "{report:?}");
    let (status, inbox) = w
        .call(
            "GET",
            &format!("/api/v1/projects/{}/review/inbox", w.project),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{inbox}");
    inbox
}

#[tokio::test]
async fn a_pair_called_compatible_is_listed_with_both_quotes_and_reject_withdraws_it() {
    let mut w = World::new("compatible").await;
    let inbox = compatible_pair(&mut w).await;
    let listed = inbox["compatible"]
        .as_array()
        .unwrap_or_else(|| panic!("a compatible section: {inbox}"));
    assert_eq!(listed.len(), 1, "{inbox}");
    let item = &listed[0];
    assert_eq!(item["relationship"], "scoped_compatible");
    assert_eq!(item["actions"], json!(["keep", "reject"]));
    assert_eq!(
        item["candidate"]["statement"],
        "The test branch pipeline runs only the smoke tests on every push."
    );
    assert_eq!(
        item["neighbor"]["statement"],
        "The default branch pipeline runs the full test suite on every push."
    );
    assert_eq!(
        item["candidate"]["evidence"][0]["quote"],
        "test branch pipeline runs only the smoke tests"
    );
    assert_eq!(
        item["neighbor"]["evidence"][0]["quote"],
        "default branch pipeline runs the full test suite"
    );
    // Not also in "Added automatically".
    let added: Vec<&Value> = inbox["added"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|a| a["id"] == item["id"])
        .collect();
    assert!(added.is_empty(), "{inbox}");

    // Reject: the new statement leaves memory; the recorded one stays.
    let (status, body) = w
        .call(
            "POST",
            &format!("/api/v1/projects/{}/review/submissions", w.project),
            Some(json!({"items": [{"proposal_id": item["id"],
                                   "proposal_version": item["proposal_version"],
                                   "action": "reject"}]})),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let sid = body["submission_id"].as_str().unwrap().to_string();
    for _ in 0..100 {
        let (_, s) = w
            .call(
                "GET",
                &format!("/api/v1/projects/{}/review/submissions/{sid}", w.project),
                None,
            )
            .await;
        if s["status"] == "applied" {
            assert_eq!(s["results"][0]["outcome"], "applied", "{s}");
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert_eq!(
        w.current_statements().await,
        vec!["The default branch pipeline runs the full test suite on every push.".to_string()]
    );
    let (_, after) = w
        .call(
            "GET",
            &format!("/api/v1/projects/{}/review/inbox", w.project),
            None,
        )
        .await;
    assert!(
        after["compatible"].as_array().unwrap().is_empty(),
        "{after}"
    );
    w.finish().await;
}

#[tokio::test]
async fn keeping_a_compatible_pair_keeps_both_and_stops_listing_it() {
    let mut w = World::new("compatible-keep").await;
    let inbox = compatible_pair(&mut w).await;
    let item = inbox["compatible"][0].clone();
    let (status, body) = w
        .call(
            "POST",
            &format!("/api/v1/projects/{}/review/submissions", w.project),
            Some(json!({"items": [{"proposal_id": item["id"],
                                   "proposal_version": item["proposal_version"],
                                   "action": "keep"}]})),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    for _ in 0..100 {
        let (_, after) = w
            .call(
                "GET",
                &format!("/api/v1/projects/{}/review/inbox", w.project),
                None,
            )
            .await;
        if after["submission"]["status"] == "applied" {
            assert!(
                after["compatible"].as_array().unwrap().is_empty(),
                "{after}"
            );
            assert!(
                !after["added"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|a| a["id"] == item["id"]),
                "kept is read: {after}"
            );
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert_eq!(w.current_statements().await.len(), 2);
    let _ = Uuid::nil();
    w.finish().await;
}
