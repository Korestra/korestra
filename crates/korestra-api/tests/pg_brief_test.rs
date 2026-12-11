// SPDX-License-Identifier: Apache-2.0
//! The morning brief, on a real ledger.
//!
//! - since the last brief the person marked read, or the last 24 hours: the
//!   sources that changed, statements added and withdrawn, open conflicts,
//!   watched places not read, and agent errors with the Activity fix text;
//! - read from the ledger alone: no model is configured and none is called;
//! - a revoked statement never appears, not even as "withdrawn".

use axum::http::StatusCode;
use serde_json::{json, Value};
use uuid::Uuid;

#[path = "support/chat_fixture.rs"]
mod chat_fixture;
#[path = "../../korestra-storage/tests/pg_retrieval_harness.rs"]
mod harness;
use chat_fixture::*;

fn statements(v: &Value, key: &str) -> Vec<String> {
    v[key]
        .as_array()
        .unwrap_or_else(|| panic!("{key} in {v}"))
        .iter()
        .map(|s| s["statement"].as_str().unwrap_or("").to_string())
        .collect()
}

#[tokio::test]
async fn the_brief_lists_what_changed_since_the_last_one_from_the_ledger() {
    let f = fixture().await;
    let pool = f.pg.pool.clone();
    let (tenant, project) = (*f.ctx.tenant_id.as_uuid(), *f.project.as_uuid());
    let url = format!("/api/v1/projects/{project}/brief");

    // A conflict waiting for an answer.
    let (status, conflict) = call(
        &f.state,
        "POST",
        &format!("/api/v1/projects/{project}/proposals"),
        Some(json!({
            "project_id": project, "title": "jwt header again", "relationship": "contradiction",
            "candidate": {"subject":"API clients","predicate":"auth header","object_value":"Authorization",
                          "statement":"API clients send the JWT in the Authorization header.",
                          "kind":"decision","modality":"asserted",
                          "evidence":[{"revision_id": f.slack_rev.to_string(), "locator":"slack/eng/1",
                                       "quote":"API clients must send the JWT"}]},
            "neighbor": {"subject":"","predicate":"","object_value":null,"statement":"",
                         "kind":"","modality":"","evidence":[]},
            "missing_information": []
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{conflict}");
    // A failed agent run, and a watched place never read.
    sqlx::query(
        "INSERT INTO agent_runs (tenant_id, project_id, id, trigger, status, search_mode,
                                 error, started_by, started_at, finished_at)
         VALUES ($1, $2, $3, 'schedule', 'failed', 'links', 'github: 401 Bad credentials',
                 $4, NOW(), NOW())",
    )
    .bind(tenant)
    .bind(project)
    .bind(Uuid::new_v4())
    .bind(f.ctx.principal_id.as_uuid())
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO agent_sources (tenant_id, project_id, id, provider, kind, container, item,
                                    url, label, why, added_at, updated_at)
         VALUES ($1, $2, $3, 'web', 'web_page', 'example.org', 'https://example.org/spec',
                 'https://example.org/spec', 'The spec page', 'the API spec', NOW(), NOW())",
    )
    .bind(tenant)
    .bind(project)
    .bind(Uuid::new_v4())
    .execute(&pool)
    .await
    .unwrap();

    let (status, brief) = call(&f.state, "GET", &url, None).await;
    assert_eq!(status, StatusCode::OK, "{brief}");
    assert_eq!(brief["since_kind"], "24h", "{brief}");
    assert_eq!(
        statements(&brief, "added"),
        vec!["API clients must send the JWT in a `token` request header."]
    );
    assert!(statements(&brief, "withdrawn").is_empty());
    let changed: Vec<&str> = brief["sources"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|s| s["new_items"].as_i64().unwrap() > 0)
        .map(|s| s["provider"].as_str().unwrap())
        .collect();
    assert!(changed.contains(&"slack"), "{brief}");
    assert_eq!(brief["conflicts"].as_array().unwrap().len(), 1, "{brief}");
    assert_eq!(brief["conflicts"][0]["title"], "jwt header again");
    let watched = brief["watched_not_read"].as_array().unwrap();
    assert_eq!(watched.len(), 1, "{brief}");
    assert_eq!(watched[0]["label"], "The spec page");
    let errors = brief["errors"].as_array().unwrap();
    assert_eq!(errors.len(), 1, "{brief}");
    assert!(
        errors[0]["explained"]["fix"]
            .as_str()
            .unwrap()
            .contains("Connectors"),
        "{brief}"
    );
    assert_eq!(brief["model_used"], false);

    // Marked read: the next brief starts there.
    let (status, marked) = call(
        &f.state,
        "POST",
        &format!("{url}/seen"),
        Some(json!({"at": brief["generated_at"]})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{marked}");
    let (_, next) = call(&f.state, "GET", &url, None).await;
    assert_eq!(next["since_kind"], "last_brief", "{next}");
    assert!(statements(&next, "added").is_empty(), "{next}");
    assert!(next["errors"].as_array().unwrap().is_empty(), "{next}");
    // Still open, still listed: a conflict is not news, it is a to-do.
    assert_eq!(next["conflicts"].as_array().unwrap().len(), 1);

    // A statement withdrawn after the mark is listed as withdrawn.
    sqlx::query(
        "INSERT INTO claim_history (tenant_id, project_id, claim_id, claim_version, subject,
                                    predicate, object_value, kind, modality, scope,
                                    review_status, lifecycle, dispute, support, known_at,
                                    recorded_by, evidence_revision_ids, statement, created_at)
         SELECT tenant_id, project_id, claim_id, claim_version + 1, subject, predicate,
                object_value, kind, modality, scope, 'rejected', 'deprecated', dispute,
                'withdrawn', NOW() + interval '1 second', recorded_by, evidence_revision_ids,
                statement, NOW()
           FROM claim_history WHERE tenant_id = $1 AND project_id = $2 AND claim_id = $3
          ORDER BY claim_version DESC LIMIT 1",
    )
    .bind(tenant)
    .bind(project)
    .bind(f.claim)
    .execute(&pool)
    .await
    .unwrap();
    let (_, after) = call(&f.state, "GET", &url, None).await;
    assert_eq!(
        statements(&after, "withdrawn"),
        vec!["API clients must send the JWT in a `token` request header."],
        "{after}"
    );

    // Revoked: gone from the brief entirely.
    let (status, _) = call(
        &f.state,
        "POST",
        &format!("/api/v1/projects/{project}/revoke"),
        Some(json!({"claim_id": f.claim})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (_, revoked) = call(&f.state, "GET", &format!("{url}?hours=48"), None).await;
    assert!(
        !revoked.to_string().contains("`token` request header"),
        "{revoked}"
    );

    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}
