// SPDX-License-Identifier: Apache-2.0
//! A reading pass skips an item whose text did not change;
//! the rebuild itself is tested in
//! `pg_rebuild_agent_test.rs`.

use serde_json::json;
use uuid::Uuid;

use korestra_api::distill::DistillLimits;
use korestra_model::ModelService;

#[path = "../../korestra-storage/tests/pg_retrieval_harness.rs"]
mod harness;
#[path = "support/loop_world.rs"]
mod loop_world;
use loop_world::{claim, extraction, World};

/// The HTTP route builds its model from the environment; these tests must
/// never reach a real provider, whatever the shell exported.
fn no_model_in_environment() {
    for var in [
        "LLM_API_KEY",
        "LLM_BASE_URL",
        "LLM_MODEL",
        "LLM_CHAT_MODEL",
        "LLM_PROVIDER",
        "LLM_CHAT_PROVIDER",
        "AWS_BEARER_TOKEN_BEDROCK",
    ] {
        std::env::remove_var(var);
    }
}

fn publishing() -> DistillLimits {
    DistillLimits {
        auto_publish: true,
        ..DistillLimits::default()
    }
}

/// A ticket moving from In Progress to Done changes its record (status,
/// changelog) but not what it says: that is a reference, not something for
/// the model to read again.
#[tokio::test]
async fn a_status_change_is_a_reference_not_something_to_read_again() {
    no_model_in_environment();
    let w = World::new("status-change").await;
    let source = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO sources (tenant_id,project_id,id,provider,name,account,config,created_at,updated_at)
         VALUES ($1,$2,$3,'jira','PAY','acct','{}'::jsonb,NOW(),NOW())",
    )
    .bind(w.tenant.as_uuid())
    .bind(w.project)
    .bind(source)
    .execute(&w.pg.pool)
    .await
    .unwrap();
    let put = |native: &'static str, observed: &'static str, status: &'static str| {
        let record = json!({"kind": "jira_issue", "key": "PAY-9", "summary": "Reconcile refunds nightly",
            "description_text": "Refunds must be reconciled against the bank file every night.",
            "status": {"name": status}, "assignee": "Dana Lee",
            "changelog": [{"id": native, "author": "Dana Lee", "created": observed,
                           "items": [{"field": "status", "from": "To Do", "to": status}]}]});
        let obj = w.evidence.put(record.to_string().as_bytes()).unwrap();
        let pool = w.pg.pool.clone();
        let (tenant, project) = (*w.tenant.as_uuid(), w.project);
        async move {
            let rev = Uuid::new_v4();
            sqlx::query(
                "INSERT INTO source_revisions
                   (tenant_id,project_id,source_id,id,native_version,item_ref,content_hash,
                    observed_timestamp,object_ref,created_at)
                 VALUES ($1,$2,$3,$4,$5,'jira/PAY-9',$6,$7::timestamptz,$8,NOW())",
            )
            .bind(tenant)
            .bind(project)
            .bind(source)
            .bind(rev)
            .bind(native)
            .bind(format!("hash-{native}"))
            .bind(observed)
            .bind(obj.as_str())
            .execute(&pool)
            .await
            .unwrap();
            rev
        }
    };
    let first = put("501", "2026-03-25T10:00:00Z", "In Progress").await;
    let m = ModelService::with_fixture_output(extraction(vec![claim(
        "c1",
        "refunds",
        "reconciliation",
        "nightly",
        "Refunds are reconciled against the bank file every night.",
        first,
        "Refunds must be reconciled against the bank file every night",
    )]));
    let one = korestra_api::distill::distill_project(
        &w.pg.pool,
        &w.evidence,
        &m,
        "fixture",
        w.ctx(),
        w.project,
        publishing(),
    )
    .await
    .unwrap();
    assert_eq!(one.revisions_sent, 1, "{one:?}");

    put("502", "2026-04-02T16:00:00Z", "Done").await;
    let two = korestra_api::distill::distill_project(
        &w.pg.pool,
        &w.evidence,
        &m,
        "fixture",
        w.ctx(),
        w.project,
        publishing(),
    )
    .await
    .unwrap();
    assert_eq!(two.revisions_sent, 0, "nothing new to read: {two:?}");
    assert_eq!(two.skipped_unchanged, 1, "{two:?}");
    let reason: String = sqlx::query_scalar(
        "SELECT reason FROM revision_distillations d JOIN source_revisions r
            ON r.tenant_id = d.tenant_id AND r.project_id = d.project_id AND r.id = d.revision_id
          WHERE d.tenant_id = $1 AND d.project_id = $2 AND r.native_version = '502'",
    )
    .bind(w.tenant.as_uuid())
    .bind(w.project)
    .fetch_one(&w.pg.pool)
    .await
    .unwrap();
    assert!(reason.contains("same text"), "{reason}");
    w.finish().await;
}
