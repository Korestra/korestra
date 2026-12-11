// SPDX-License-Identifier: Apache-2.0
//! Acceptance: source ACL propagation and revocation.
//!
//! The scenario is the one that makes source-aware access necessary at all:
//! two people hold the SAME project role, and one of them was never allowed
//! to see the restricted source in the system the evidence came from.
//!
//! Asserted here:
//!  * a project role cannot override restricted evidence — the reader with
//!    no grant gets neither the claim nor any hint that it exists;
//!  * a claim supported PARTLY by a restricted source is withheld whole,
//!    because delivering it would disclose that the restricted source says
//!    something (the private-metadata leak);
//!  * revocation suppresses immediately, with no review step;
//!  * the policy epoch moves on every access change and invalidates
//!    derivatives built before it.

use korestra_domain::{PrincipalId, ProjectId, TenantId};
use korestra_domain::{RequestContext, ReviewMode};
use korestra_storage::ledger::apply_migrations;
use korestra_storage::policy::{PolicyError, PolicyService};
use korestra_storage::retrieval::RetrievalService;
use std::path::PathBuf;
use uuid::Uuid;

#[path = "pg_retrieval_harness.rs"]
mod harness;
use harness::TempPostgres;

fn migrations_path() -> PathBuf {
    korestra_storage::ledger::migrations_dir()
}

struct World {
    tenant: TenantId,
    project: ProjectId,
    open_reader: PrincipalId,
    cleared_reader: PrincipalId,
    open_source: Uuid,
    restricted_source: Uuid,
    open_claim: Uuid,
    restricted_claim: Uuid,
    mixed_claim: Uuid,
}

async fn build(pool: &sqlx::PgPool) -> World {
    let tenant = TenantId::new();
    let project = ProjectId::new();
    sqlx::query(
        "INSERT INTO tenants (id,name,slug,mode,region,policy_version,created_at,updated_at)
         VALUES ($1,'Org','org','shared','local',1,NOW(),NOW())",
    )
    .bind(tenant.as_uuid())
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO projects (tenant_id,id,name,slug,local_path,created_at,updated_at)
         VALUES ($1,$2,'P','p','/tmp/p',NOW(),NOW())",
    )
    .bind(tenant.as_uuid())
    .bind(project.as_uuid())
    .execute(pool)
    .await
    .unwrap();

    let mut principals = Vec::new();
    for name in ["open", "cleared"] {
        let p = PrincipalId::new();
        sqlx::query(
            "INSERT INTO principals (tenant_id,id,identity_ref,role,status,created_at,updated_at)
             VALUES ($1,$2,$3,'member','active',NOW(),NOW())",
        )
        .bind(tenant.as_uuid())
        .bind(p.as_uuid())
        .bind(format!("account:{name}"))
        .execute(pool)
        .await
        .unwrap();
        principals.push(p);
    }

    let mut sources = Vec::new();
    for name in ["open wiki", "restricted space"] {
        let id = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO sources
               (tenant_id,project_id,id,provider,name,account,config,visibility,created_at,updated_at)
             VALUES ($1,$2,$3,'confluence',$4,'acct','{}'::jsonb,'shared',NOW(),NOW())",
        )
        .bind(tenant.as_uuid())
        .bind(project.as_uuid())
        .bind(id)
        .bind(name)
        .execute(pool)
        .await
        .unwrap();
        sources.push(id);
    }

    // Three claims: one from the open source, one from the restricted source,
    // one supported by BOTH.
    let mut claims = Vec::new();
    for (i, text) in ["open decision", "restricted decision", "mixed decision"]
        .iter()
        .enumerate()
    {
        let claim = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO claims
               (tenant_id,project_id,id,subject,predicate,object_value,status,recorded_at,
                created_at,updated_at)
             VALUES ($1,$2,$3,$4,'is',$5,'approved',NOW(),NOW(),NOW())",
        )
        .bind(tenant.as_uuid())
        .bind(project.as_uuid())
        .bind(claim)
        .bind(format!("subject-{i}"))
        .bind(*text)
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO claim_history
               (tenant_id,project_id,claim_id,claim_version,subject,predicate,object_value,kind,
                modality,scope,review_status,lifecycle,dispute,support,known_at,
                evidence_revision_ids,recorded_by,created_at)
             VALUES ($1,$2,$3,1,$4,'is',$5,'decision','asserted','project','approved','current',
                     'clear','supported',NOW(),'[]'::jsonb,$6,NOW())",
        )
        .bind(tenant.as_uuid())
        .bind(project.as_uuid())
        .bind(claim)
        .bind(format!("subject-{i}"))
        .bind(*text)
        .bind(principals[0].as_uuid())
        .execute(pool)
        .await
        .unwrap();
        claims.push(claim);
    }

    // Evidence links: claim0 -> open, claim1 -> restricted, claim2 -> both.
    let links: &[(usize, &[usize])] = &[(0, &[0]), (1, &[1]), (2, &[0, 1])];
    for (claim_idx, source_idxs) in links {
        for source_idx in *source_idxs {
            let revision = Uuid::new_v4();
            sqlx::query(
                "INSERT INTO source_revisions
                   (tenant_id,project_id,source_id,id,native_version,item_ref,content_hash,
                    observed_timestamp,created_at)
                 VALUES ($1,$2,$3,$4,'v1',$5,$6,NOW(),NOW())",
            )
            .bind(tenant.as_uuid())
            .bind(project.as_uuid())
            .bind(sources[*source_idx])
            .bind(revision)
            .bind(format!("item-{claim_idx}-{source_idx}"))
            .bind(format!("hash-{claim_idx}-{source_idx}"))
            .execute(pool)
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO evidence_links
                   (tenant_id,project_id,claim_id,source_id,revision_id,id,locator,quote,created_at)
                 VALUES ($1,$2,$3,$4,$5,$6,'loc','quote',NOW())",
            )
            .bind(tenant.as_uuid())
            .bind(project.as_uuid())
            .bind(claims[*claim_idx])
            .bind(sources[*source_idx])
            .bind(revision)
            .bind(Uuid::new_v4())
            .execute(pool)
            .await
            .unwrap();
        }
    }

    World {
        tenant,
        project,
        open_reader: principals[0],
        cleared_reader: principals[1],
        open_source: sources[0],
        restricted_source: sources[1],
        open_claim: claims[0],
        restricted_claim: claims[1],
        mixed_claim: claims[2],
    }
}

async fn search_ids(
    pool: &sqlx::PgPool,
    w: &World,
    principal: PrincipalId,
    policy: &PolicyService,
    text: &str,
) -> Vec<Uuid> {
    let scope = policy
        .scope_for(w.tenant, w.project, principal)
        .await
        .unwrap();
    let retrieval = RetrievalService::new(pool.clone()).with_scope(scope);
    retrieval.rebuild_fts(w.tenant, w.project).await.unwrap();
    let ctx = RequestContext::new(w.tenant, principal);
    retrieval
        .lexical_search(&ctx, w.project, text, ReviewMode::AcceptedCurrent)
        .await
        .unwrap()
        .items
        .into_iter()
        .map(|i| *i.claim_id.as_uuid())
        .collect()
}

#[tokio::test]
async fn a_project_role_cannot_override_restricted_evidence() {
    let pg = TempPostgres::start().await.expect("postgres");
    apply_migrations(&pg.pool, &migrations_path())
        .await
        .unwrap();
    let w = build(&pg.pool).await;
    let policy = PolicyService::new(pg.pool.clone());

    // No ACLs yet: both readers see everything (the preserved earlier
    // default — a cut-over organization must not go dark).
    let seen = search_ids(&pg.pool, &w, w.open_reader, &policy, "decision").await;
    assert_eq!(
        seen.len(),
        3,
        "with no ACLs every shared source is readable"
    );

    // Restrict the second source to the cleared reader only.
    policy
        .set_acl(
            w.tenant,
            w.project,
            w.restricted_source,
            korestra_storage::policy::AclEntry::read(
                "principal",
                &w.cleared_reader.to_string(),
                "confluence:space-restrictions",
            ),
        )
        .await
        .unwrap();

    // The OPEN reader holds the same project role and now sees strictly less.
    let seen = search_ids(&pg.pool, &w, w.open_reader, &policy, "decision").await;
    assert_eq!(
        seen,
        vec![w.open_claim],
        "a project role must not override a source restriction"
    );
    assert!(
        !seen.contains(&w.restricted_claim),
        "the restricted claim must not be delivered"
    );
    assert!(
        !seen.contains(&w.mixed_claim),
        "a claim supported partly by a restricted source must be withheld whole"
    );

    // The CLEARED reader sees all three.
    let seen = search_ids(&pg.pool, &w, w.cleared_reader, &policy, "decision").await;
    assert_eq!(seen.len(), 3, "the cleared reader keeps full sight");

    // REVOCATION: immediate, no review step, no approval.
    let before = policy.policy_epoch(w.tenant).await.unwrap();
    policy
        .revoke_acl(
            w.tenant,
            w.project,
            w.restricted_source,
            "principal",
            &w.cleared_reader.to_string(),
        )
        .await
        .unwrap();
    let after = policy.policy_epoch(w.tenant).await.unwrap();
    assert!(after > before, "a revocation must move the policy epoch");

    // With the only grant gone, an explicit-ACL source is readable by nobody.
    let seen = search_ids(&pg.pool, &w, w.cleared_reader, &policy, "decision").await;
    assert_eq!(
        seen,
        vec![w.open_claim],
        "revocation suppresses on the very next request"
    );

    // A DENY beats a grant, even for the open source.
    policy
        .set_acl(
            w.tenant,
            w.project,
            w.open_source,
            korestra_storage::policy::AclEntry::read("everyone", "", "test"),
        )
        .await
        .unwrap();
    policy
        .set_acl(
            w.tenant,
            w.project,
            w.open_source,
            korestra_storage::policy::AclEntry::deny(
                "principal",
                &w.open_reader.to_string(),
                "test",
            ),
        )
        .await
        .unwrap();
    let seen = search_ids(&pg.pool, &w, w.open_reader, &policy, "decision").await;
    assert!(seen.is_empty(), "an explicit deny must beat a broad grant");
    let seen = search_ids(&pg.pool, &w, w.cleared_reader, &policy, "decision").await;
    assert_eq!(
        seen,
        vec![w.open_claim],
        "the deny applies to one principal"
    );

    pg.pool.close().await;
}

#[tokio::test]
async fn group_membership_grants_and_the_epoch_invalidates_derivatives() {
    let pg = TempPostgres::start().await.expect("postgres");
    apply_migrations(&pg.pool, &migrations_path())
        .await
        .unwrap();
    let w = build(&pg.pool).await;
    let policy = PolicyService::new(pg.pool.clone());

    policy
        .set_acl(
            w.tenant,
            w.project,
            w.restricted_source,
            korestra_storage::policy::AclEntry::read(
                "group",
                "security-cleared",
                "directory:groups",
            ),
        )
        .await
        .unwrap();

    // Not in the group: restricted evidence is invisible.
    let seen = search_ids(&pg.pool, &w, w.open_reader, &policy, "decision").await;
    assert_eq!(seen, vec![w.open_claim]);

    // Joining the group opens it, on the next request.
    policy
        .set_groups(w.tenant, w.open_reader, &["security-cleared".to_string()])
        .await
        .unwrap();
    let seen = search_ids(&pg.pool, &w, w.open_reader, &policy, "decision").await;
    assert_eq!(seen.len(), 3);

    // A derivative built now records the epoch it was built under.
    let scope = policy
        .scope_for(w.tenant, w.project, w.open_reader)
        .await
        .unwrap();
    let derivative = policy
        .record_derivative(&scope, "compiled_context")
        .await
        .unwrap();
    policy
        .check_derivative(w.tenant, w.project, derivative)
        .await
        .expect("fresh derivative is servable");

    // Leaving the group moves the epoch, and the derivative is refused
    // WITHOUT anyone having to find and delete it.
    policy
        .set_groups(w.tenant, w.open_reader, &[])
        .await
        .unwrap();
    let err = policy
        .check_derivative(w.tenant, w.project, derivative)
        .await
        .unwrap_err();
    assert!(
        matches!(err, PolicyError::StaleEpoch { .. }),
        "a derivative built before the revocation must be refused, got {err:?}"
    );

    // And the live query agrees.
    let seen = search_ids(&pg.pool, &w, w.open_reader, &policy, "decision").await;
    assert_eq!(seen, vec![w.open_claim]);

    pg.pool.close().await;
}

#[tokio::test]
async fn a_personal_source_is_never_in_any_shared_scope() {
    let pg = TempPostgres::start().await.expect("postgres");
    apply_migrations(&pg.pool, &migrations_path())
        .await
        .unwrap();
    let w = build(&pg.pool).await;
    let policy = PolicyService::new(pg.pool.clone());

    // Mark the open source personal again — as a fresh cut-over would.
    sqlx::query("UPDATE sources SET visibility = 'personal' WHERE id = $1")
        .bind(w.open_source)
        .execute(&pg.pool)
        .await
        .unwrap();

    // Even an explicit grant cannot pull a personal source into scope: the
    // audience decision is made at cutover, not by an ACL row.
    policy
        .set_acl(
            w.tenant,
            w.project,
            w.open_source,
            korestra_storage::policy::AclEntry::read("everyone", "", "test"),
        )
        .await
        .unwrap();
    let scope = policy
        .scope_for(w.tenant, w.project, w.open_reader)
        .await
        .unwrap();
    assert!(
        !scope.sources.contains(&w.open_source),
        "a personal source must never appear in a shared scope"
    );
    assert!(scope.sources.contains(&w.restricted_source));

    pg.pool.close().await;
}

#[tokio::test]
async fn links_created_in_a_shared_tenant_are_shared_by_default() {
    let pg = TempPostgres::start().await.expect("postgres");
    apply_migrations(&pg.pool, &migrations_path())
        .await
        .unwrap();
    let w = build(&pg.pool).await;
    sqlx::query("UPDATE tenants SET mode = 'shared' WHERE id = $1")
        .bind(w.tenant.as_uuid())
        .execute(&pg.pool)
        .await
        .unwrap();

    let link = korestra_domain::links::ProjectLink {
        url: "https://github.com/acme/repo".into(),
        provider: "github".into(),
        container: "acme/repo".into(),
        kind: "github_repo".into(),
        page_id: None,
        label: "GitHub repository acme/repo".into(),
    };
    korestra_storage::project_links::add_link(&pg.pool, w.tenant, w.project, &link)
        .await
        .unwrap();
    let (id, visibility): (uuid::Uuid, String) = sqlx::query_as(
        "SELECT id, visibility FROM sources
          WHERE tenant_id = $1 AND project_id = $2 AND provider = 'github'",
    )
    .bind(w.tenant.as_uuid())
    .bind(w.project.as_uuid())
    .fetch_one(&pg.pool)
    .await
    .unwrap();
    assert_eq!(visibility, "shared");

    let scope = PolicyService::new(pg.pool.clone())
        .scope_for(w.tenant, w.project, w.open_reader)
        .await
        .unwrap();
    assert!(scope.sources.contains(&id));

    pg.pool.close().await;
}
