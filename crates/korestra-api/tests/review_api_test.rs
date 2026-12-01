// SPDX-License-Identifier: Apache-2.0
//! Behavioral tests: Knowledge Delta and review interface API.
//!
//! Acceptance under test:
//! - "Authorized reviewer and exact versions required" — decisions carry the
//!   actor and the exact proposal/claim versions; stale versions rejected.
//! - "edited text revalidated" — a reviewer EDITED statement must be
//!   revalidated (non-empty, bounded) before it can be recorded.
//! - "no hidden conflict in batch approval" — batch approve refuses when any
//!   included item carries an unresolved conflict relationship.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use tower::ServiceExt;

use korestra_api::guard::SessionStore;
use korestra_api::{router, AppState};
use korestra_domain::{PrincipalId, RequestContext, TenantId};

fn test_state() -> AppState {
    AppState {
        local_context: RequestContext::new(TenantId::new(), PrincipalId::new()),
        sessions: SessionStore::new(),
        projects: std::sync::Arc::new(korestra_storage::MemoryProjectStore::new()),
        evidence: {
            let dir = std::env::temp_dir().join(format!(
                "korestra-review-test-evidence-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            std::sync::Arc::new(
                korestra_storage::EvidenceStore::open(&dir).expect("evidence store"),
            )
        },
        uploads: std::sync::Arc::new(korestra_storage::MemoryUploadRegistry::new()),
        pg: None,
        repo_ref: None,
        reviews: korestra_api::review::ReviewStore::new(),
        maintenance: korestra_api::maintenance::MaintenanceConfig::default(),
        objects: None,
        shared: None,
        parts: Default::default(),
    }
}

async fn post_json(state: &AppState, uri: &str, body: Value) -> (StatusCode, Value) {
    let app = router(state.clone());
    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(uri)
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let json = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, json)
}

async fn get_json(state: &AppState, uri: &str) -> (StatusCode, Value) {
    let app = router(state.clone());
    let response = app
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(uri)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let json = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, json)
}

async fn seed_project(state: &AppState) -> String {
    let project = korestra_domain::Project::new(
        state.local_context.tenant_id,
        "Review Test".into(),
        korestra_domain::Slug::parse("review-test").unwrap(),
        "/tmp/kilo/korestra-review-test",
        vec![],
        vec![],
    )
    .unwrap();
    state.projects.create_project(&project).await.unwrap();
    project.id.to_string()
}

fn proposal_json(project_id: &str, title: &str) -> Value {
    json!({
        "project_id": project_id,
        "title": title,
        "description": "candidate payment retry claim",
        "relationship": "contradiction",
        "candidate": {
            "subject": "payment retry policy",
            "predicate": "maximum_attempts",
            "object_value": "5",
            "statement": "Retries up to five times.",
            "kind": "decision",
            "modality": "asserted",
            "evidence": [{"revision_id": "rev-a", "locator": "body[0:24]", "quote": "retries up to five times"}]
        },
        "neighbor": {
            "subject": "payment retry policy",
            "predicate": "maximum_attempts",
            "object_value": "3",
            "statement": "Retries three times.",
            "kind": "decision",
            "modality": "asserted",
            "evidence": [{"revision_id": "rev-b", "locator": "body[0:21]", "quote": "retries three times"}]
        },
        "missing_information": ["missing effective time on both sides"]
    })
}

#[tokio::test]
async fn delta_groups_items_by_component_meaning_and_risk() {
    let state = test_state();
    let pid = seed_project(&state).await;
    let (status, created) = post_json(
        &state,
        "/api/v1/projects/{id}/proposals"
            .replace("{id}", &pid)
            .as_str(),
        proposal_json(&pid, "Retry policy contradiction"),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created:?}");

    let (status, delta) = get_json(&state, &format!("/api/v1/projects/{pid}/delta")).await;
    assert_eq!(status, StatusCode::OK);
    // Grouped output: groups array with meaning labels, counts derived from
    // records, not model prose.
    let groups = delta["groups"].as_array().expect("groups array");
    assert!(!groups.is_empty());
    let conflict_group = groups
        .iter()
        .find(|g| g["meaning"] == "conflict")
        .expect("contradiction lands in conflict group");
    assert_eq!(conflict_group["count"], 1);
    let item = &conflict_group["items"][0];
    // Exact before/after evidence both present.
    assert_eq!(item["candidate"]["object_value"], "5");
    assert_eq!(item["neighbor"]["object_value"], "3");
    assert!(item["candidate"]["evidence"].is_array());
    assert!(item["neighbor"]["evidence"].is_array());
}

#[tokio::test]
async fn resolve_requires_exact_version_and_validates_edited_text() {
    let state = test_state();
    let pid = seed_project(&state).await;
    let (_, created) = post_json(
        &state,
        &format!("/api/v1/projects/{pid}/proposals"),
        proposal_json(&pid, "t"),
    )
    .await;
    let prop_id = created["id"].as_str().unwrap();
    let version = created["proposal_version"].as_u64().unwrap();

    // Edited text: empty statement must be refused (revalidation).
    let (_, err) = post_json(
        &state,
        &format!("/api/v1/projects/{pid}/proposals/{prop_id}/resolve"),
        json!({
            "proposal_version": version,
            "decision": "edit",
            "edited_statement": "   ",
            "reviewer_note": "x"
        }),
    )
    .await;
    assert_eq!(
        err["error"], "invalid_edit",
        "empty edit must be refused: {err:?}"
    );

    // Wrong version must be rejected as stale (optimistic concurrency).
    let (_, stale) = post_json(
        &state,
        &format!("/api/v1/projects/{pid}/proposals/{prop_id}/resolve"),
        json!({
            "proposal_version": version + 99,
            "decision": "keep_current",
            "reviewer_note": "keep"
        }),
    )
    .await;
    assert_eq!(
        stale["error"], "stale_version",
        "wrong version rejected: {stale:?}"
    );

    // Valid resolve with exact version + non-empty edited statement.
    let (status, ok) = post_json(
        &state,
        &format!("/api/v1/projects/{pid}/proposals/{prop_id}/resolve"),
        json!({
            "proposal_version": version,
            "decision": "edit",
            "edited_statement": "Retries up to five times for premium tenants only.",
            "reviewer_note": "clarified scope"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{ok:?}");
    assert_eq!(ok["status"], "resolved");
    // Edited text was revalidated and recorded WITH its provenance.
    assert_eq!(
        ok["recorded"]["statement"],
        "Retries up to five times for premium tenants only."
    );
    assert_eq!(ok["recorded"]["authorship"], "reviewer_edit");
}

#[tokio::test]
async fn batch_approval_refuses_hidden_conflicts() {
    let state = test_state();
    let pid = seed_project(&state).await;
    // Two proposals: one clean (corroboration), one conflict.
    let mut clean = proposal_json(&pid, "clean");
    clean["relationship"] = json!("corroboration");
    clean["neighbor"]["object_value"] = json!("5");
    clean["neighbor"]["statement"] = json!("Retries up to five times.");
    clean["neighbor"]["evidence"] = json!([{"revision_id": "rev-c", "locator": "body[0:24]", "quote": "retries up to five times"}]);
    let (_, c1) = post_json(
        &state,
        &format!("/api/v1/projects/{pid}/proposals"),
        proposal_json(&pid, "conflict item"),
    )
    .await;
    let (_, c2) = post_json(&state, &format!("/api/v1/projects/{pid}/proposals"), clean).await;

    // Batch approve including the conflict item must be REFUSED wholesale.
    let (_, refused) = post_json(
        &state,
        &format!("/api/v1/projects/{pid}/review/batch"),
        json!({
            "decision": "approve",
            "items": [
                {"proposal_id": c1["id"], "proposal_version": c1["proposal_version"]},
                {"proposal_id": c2["id"], "proposal_version": c2["proposal_version"]}
            ]
        }),
    )
    .await;
    assert_eq!(
        refused["error"], "unresolved_conflict_in_batch",
        "{refused:?}"
    );
    // Nothing partially approved: the clean item must still be open.
    let (_, delta) = get_json(&state, &format!("/api/v1/projects/{pid}/delta")).await;
    let items: Vec<&Value> = delta["groups"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|g| g["items"].as_array().unwrap())
        .collect();
    let clean_item = items.iter().find(|i| i["id"] == c2["id"]).unwrap();
    assert_eq!(
        clean_item["status"], "open",
        "batch refusal must be atomic: nothing approved"
    );
}

#[tokio::test]
async fn batch_approval_of_conflict_free_selection_succeeds_atomically() {
    let state = test_state();
    let pid = seed_project(&state).await;
    let mut clean1 = proposal_json(&pid, "clean 1");
    clean1["relationship"] = json!("corroboration");
    clean1["neighbor"]["object_value"] = json!("5");
    clean1["neighbor"]["statement"] = json!("Retries up to five times.");
    clean1["neighbor"]["evidence"] = json!([{"revision_id": "rev-c", "locator": "body[0:24]", "quote": "retries up to five times"}]);
    let mut clean2 = clean1.clone();
    clean2["title"] = json!("clean 2");
    let (_, c1) = post_json(&state, &format!("/api/v1/projects/{pid}/proposals"), clean1).await;
    let (_, c2) = post_json(&state, &format!("/api/v1/projects/{pid}/proposals"), clean2).await;

    let (status, ok) = post_json(
        &state,
        &format!("/api/v1/projects/{pid}/review/batch"),
        json!({
            "decision": "approve",
            "items": [
                {"proposal_id": c1["id"], "proposal_version": c1["proposal_version"]},
                {"proposal_id": c2["id"], "proposal_version": c2["proposal_version"]}
            ]
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{ok:?}");
    assert_eq!(ok["approved"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn two_reviewers_concurrent_resolve_one_wins_other_gets_stale() {
    let state = test_state();
    let pid = seed_project(&state).await;
    let (_, created) = post_json(
        &state,
        &format!("/api/v1/projects/{pid}/proposals"),
        proposal_json(&pid, "t"),
    )
    .await;
    let prop_id = created["id"].as_str().unwrap().to_string();
    let version = created["proposal_version"].as_u64().unwrap();

    let body = json!({
        "proposal_version": version,
        "decision": "keep_current",
        "reviewer_note": "reviewer A"
    });
    // Two concurrent resolves at the same version: exactly one must win.
    let app1 = router(state.clone());
    let app2 = router(state.clone());
    let req1 = Request::builder()
        .method("POST")
        .uri(format!(
            "/api/v1/projects/{pid}/proposals/{prop_id}/resolve"
        ))
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let req2 = Request::builder()
        .method("POST")
        .uri(format!(
            "/api/v1/projects/{pid}/proposals/{prop_id}/resolve"
        ))
        .header("content-type", "application/json")
        .body(Body::from(
            json!({
                "proposal_version": version,
                "decision": "reject",
                "reviewer_note": "reviewer B"
            })
            .to_string(),
        ))
        .unwrap();
    let (r1, r2) = tokio::join!(app1.oneshot(req1), app2.oneshot(req2));
    let s1 = r1.unwrap().status();
    let s2 = r2.unwrap().status();
    let statuses = [s1, s2];
    assert!(
        statuses.contains(&StatusCode::OK) && statuses.contains(&StatusCode::CONFLICT),
        "one reviewer wins (200), the other gets 409 stale; got {statuses:?}"
    );
}
