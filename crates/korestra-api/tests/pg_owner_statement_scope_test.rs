// SPDX-License-Identifier: Apache-2.0
//! Shared-mode e2e: a statement a person wrote in Review
//! ("Something else → the correct statement") was published with no
//! evidence, and shared mode shows only evidence-backed statements
//! (`korestra_claim_in_scope`, V13) — the owner's own correction vanished from the
//! memory page and from chat, and every such statement a local install holds
//! would vanish at its cutover. New ones now cite a Korestra note; a statement
//! recorded by a person's `edit` decision before that has no source to
//! restrict and is readable by the project's members (V54).

use uuid::Uuid;

#[path = "support/chat_fixture.rs"]
mod chat_fixture;
#[path = "../../korestra-storage/tests/pg_retrieval_harness.rs"]
mod harness;
use chat_fixture::*;

async fn proposal_decided(f: &Fixture, id: Uuid, action: &str) {
    let tenant = *f.ctx.tenant_id.as_uuid();
    let project = *f.project.as_uuid();
    let actor = *f.ctx.principal_id.as_uuid();
    sqlx::query(
        "INSERT INTO proposals (tenant_id, project_id, id, proposal_version, title, description,
                                status, owner_id, created_at, updated_at)
         VALUES ($1, $2, $3, 1, 't', 'd', 'resolved', $4, NOW(), NOW())",
    )
    .bind(tenant)
    .bind(project)
    .bind(id)
    .bind(actor)
    .execute(&f.pg.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO review_decisions (tenant_id, project_id, proposal_id, id, proposal_version,
                                       actor_id, action, rationale, decided_at)
         VALUES ($1, $2, $3, $4, 1, $5, $6, 'review inbox', NOW())",
    )
    .bind(tenant)
    .bind(project)
    .bind(id)
    .bind(Uuid::new_v4())
    .bind(actor)
    .bind(action)
    .execute(&f.pg.pool)
    .await
    .unwrap();
}

async fn in_scope(f: &Fixture, claim: Uuid) -> bool {
    let mut tx = f.pg.pool.begin().await.unwrap();
    sqlx::query("SELECT set_config('korestra.scope_enforced', 'on', true)")
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("SELECT set_config('korestra.visible_sources', '', true)")
        .execute(&mut *tx)
        .await
        .unwrap();
    let ok: bool = sqlx::query_scalar("SELECT korestra_claim_in_scope($1, $2, $3)")
        .bind(f.ctx.tenant_id.as_uuid())
        .bind(f.project.as_uuid())
        .bind(claim)
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    tx.rollback().await.unwrap();
    ok
}

#[tokio::test]
async fn an_owners_own_statement_is_readable_by_the_projects_members() {
    let f = fixture().await;
    let written = Uuid::new_v4();
    let approved = Uuid::new_v4();
    proposal_decided(&f, written, "edit").await;
    proposal_decided(&f, approved, "approve").await;
    assert!(
        in_scope(&f, written).await,
        "a statement a person wrote, with no source to restrict, is readable"
    );
    assert!(
        !in_scope(&f, approved).await,
        "a statement from sources needs evidence in the reader's scope, as before"
    );

    // The memory page in shared mode keeps its line.
    let short = |id: Uuid| id.simple().to_string()[..8].to_string();
    let content = format!(
        "# Decisions\n- On-call changes every two weeks. [C:{}]\n- Unsupported. [C:{}]\n",
        short(written),
        short(approved)
    );
    sqlx::query(
        "INSERT INTO memory_documents (tenant_id, project_id, version, content, claim_count,
                                       created_at)
         VALUES ($1, $2, 1, $3, 2, NOW())",
    )
    .bind(f.ctx.tenant_id.as_uuid())
    .bind(f.project.as_uuid())
    .bind(&content)
    .execute(&f.pg.pool)
    .await
    .unwrap();
    let scope = korestra_storage::policy::SourceScope {
        tenant: f.ctx.tenant_id,
        project: f.project,
        principal: f.ctx.principal_id,
        sources: vec![],
        policy_epoch: 0,
    };
    let shown = korestra_api::memory::content_in_scope(
        &f.pg.pool,
        *f.ctx.tenant_id.as_uuid(),
        *f.project.as_uuid(),
        Some(&scope),
    )
    .await
    .unwrap()
    .unwrap_or_default();
    assert!(
        shown.contains("On-call changes every two weeks."),
        "{shown}"
    );
    assert!(!shown.contains("Unsupported."), "{shown}");
    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}
