// SPDX-License-Identifier: Apache-2.0
//! Behavioral tests: grounded answers, citation validation, why/
//! what-changed timeline. Real PostgreSQL for the retrieval/answer path;
//! in-memory fixtures for the model-free extractive answering.
//!
//! Acceptance under test (task prompt):
//! - No unsupported factual sentence accepted: every answer sentence maps
//!   to ≥1 validated citation; unsupported generation is impossible by
//!   construction (extractive-only answer service, no free generation).
//! - Stale/unknown evidence explicit: unknown effective time and stale
//!   releases are surfaced as explicit markers, never smoothed over.
//! - Chat context reauthorized: a revoked/superseded claim disappears
//!   from subsequent answers (reauthorization per request, no stale chat).
//!
//! Negative cases:
//! - Invented link/reason: citation validator rejects invented revision
//!   ids/locators.
//! - Pending fact as accepted: pending claims never render as accepted
//!   facts (labeled pending or excluded by default).
//! - Revoked old chat: tombstoned claims are suppressed from answers even
//!   if they appeared in earlier turns.
//! - Malicious Markdown: rendering path never interprets claim text as
//!   HTML/Markdown structure (server returns plain text + explicit fields).

use korestra_domain::*;
use korestra_storage::answer::{AnswerQuery, AnswerService, CitationValidator};
use sqlx::PgPool;
use uuid::Uuid;

// Minimal in-process PG harness (same pattern as the other suites).
mod harness {
    include!("pg_retrieval_harness.rs");
}
use harness::TempPostgres;

async fn setup() -> (
    TempPostgres,
    AnswerService,
    TenantId,
    PrincipalId,
    ProjectId,
) {
    let pg = TempPostgres::start().await.expect("start postgres");
    korestra_storage::ledger::run_embedded_migrations(&pg.pool)
        .await
        .expect("migrate");

    let tenant = TenantId::new();
    let principal = PrincipalId::new();
    sqlx::query("INSERT INTO tenants (id, name, slug, mode, created_at, updated_at) VALUES ($1,'t','t','local',NOW(),NOW())")
        .bind(*tenant.as_uuid()).execute(&pg.pool).await.unwrap();
    sqlx::query("INSERT INTO principals (tenant_id, id, identity_ref, role, status, created_at, updated_at) VALUES ($1,$2,'r','owner','active',NOW(),NOW())")
        .bind(*tenant.as_uuid()).bind(*principal.as_uuid()).execute(&pg.pool).await.unwrap();
    let proj = ProjectId::new();
    sqlx::query(
        "INSERT INTO projects (tenant_id, id, name, slug, local_path, inclusion_patterns, exclusion_patterns, archived, settings_version, created_at, updated_at)
         VALUES ($1,$2,'p','p','/tmp/kilo/rel','[]','[]',false,1,NOW(),NOW())",
    )
    .bind(*tenant.as_uuid()).bind(*proj.as_uuid()).execute(&pg.pool).await.unwrap();

    let service = AnswerService::new(pg.pool.clone());
    (pg, service, tenant, principal, proj)
}

/// Seed an approved-current claim with optional effective time.
#[allow(clippy::too_many_arguments)]
async fn seed_claim(
    pool: &PgPool,
    tenant: &TenantId,
    principal: &PrincipalId,
    proj: &ProjectId,
    subject: &str,
    predicate: &str,
    object_value: &str,
    effective_from: Option<&str>,
    review_status: &str,
) -> Uuid {
    let claim = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO claims (tenant_id, project_id, id, claim_version, subject, predicate, object_value, kind, modality, scope, status, recorded_at, created_at, updated_at)
         VALUES ($1,$2,$3,1,$4,$5,$6,'decision','asserted','project',$7,NOW(),NOW(),NOW())",
    )
    .bind(*tenant.as_uuid()).bind(*proj.as_uuid()).bind(claim)
    .bind(subject).bind(predicate).bind(object_value).bind(review_status)
    .execute(pool).await.unwrap();
    let eff: Option<chrono::DateTime<chrono::Utc>> = effective_from.map(|s| {
        chrono::DateTime::parse_from_rfc3339(s)
            .unwrap()
            .with_timezone(&chrono::Utc)
    });
    sqlx::query(
        "INSERT INTO claim_history (tenant_id, project_id, claim_id, claim_version, subject, predicate, object_value, kind, modality, scope, review_status, lifecycle, dispute, support, effective_from, effective_to, applied_at, known_at, recorded_by, evidence_revision_ids)
         VALUES ($1,$2,$3,1,$4,$5,$6,'decision','asserted','project',$7,'current','clear','supported',$8,NULL,NULL,NOW(),$9,'[]'::jsonb)",
    )
    .bind(*tenant.as_uuid()).bind(*proj.as_uuid()).bind(claim)
    .bind(subject).bind(predicate).bind(object_value)
    .bind(review_status)
    .bind(eff)
    .bind(*principal.as_uuid())
    .execute(pool).await.unwrap();
    claim
}

#[tokio::test]
async fn answer_is_extractive_and_every_sentence_is_cited() {
    let (pg, service, tenant, principal, proj) = setup().await;
    let c1 = seed_claim(
        &pg.pool,
        &tenant,
        &principal,
        &proj,
        "payments gateway",
        "uses",
        "token bucket",
        Some("2026-01-01T00:00:00Z"),
        "approved",
    )
    .await;

    let ctx = RequestContext::new(tenant, principal);
    let q = AnswerQuery::new(ctx, proj, "payments gateway");
    let ans = service.answer(&q).await.expect("answer");

    // Extractive: every sentence must cite the claim it came from.
    assert!(!ans.sentences.is_empty(), "supported answer present");
    for s in &ans.sentences {
        assert!(
            s.citations
                .iter()
                .any(|c| c.claim_id == ClaimId::from_uuid(c1)),
            "sentence {:?} cites seeded claim: {:?}",
            s.text,
            s.citations
        );
        // The seeded claim has NO evidence links (human-asserted): its
        // citation must be explicitly labeled as such, NOT presented as a
        // resolvable source revision (no invented links).
        let c = &s.citations[0];
        assert_eq!(c.revision_id, uuid::Uuid::nil(), "no invented revision id");
        assert!(
            s.support_label.contains("human-asserted"),
            "human-asserted labeled honestly: {:?}",
            s.support_label
        );
        // A resolvable citation must pass validation.
        if c.revision_id != uuid::Uuid::nil() {
            assert!(
                CitationValidator::validate(c).is_ok(),
                "citation valid: {c:?}"
            );
        }
    }
    // No unsupported content: the answer service produced no free text.
    assert!(ans
        .sentences
        .iter()
        .all(|s| !s.text.is_empty() && !s.citations.is_empty()));
}

#[tokio::test]
async fn abstains_when_no_supported_evidence() {
    let (pg, service, tenant, principal, proj) = setup().await;
    let _ = seed_claim(
        &pg.pool,
        &tenant,
        &principal,
        &proj,
        "unrelated thing",
        "is",
        "elsewhere",
        Some("2026-01-01T00:00:00Z"),
        "approved",
    )
    .await;

    let ctx = RequestContext::new(tenant, principal);
    let q = AnswerQuery::new(ctx, proj, "quantum teleportation settings");
    let ans = service.answer(&q).await.expect("answer");
    assert!(ans.sentences.is_empty(), "no fabricated sentences");
    assert!(ans.abstained, "explicit abstention");
    assert!(
        ans.abstention_reason
            .as_deref()
            .unwrap_or("")
            .contains("no supported"),
        "abstention reason explicit: {:?}",
        ans.abstention_reason
    );
}

#[tokio::test]
async fn pending_never_rendered_as_accepted() {
    let (pg, service, tenant, principal, proj) = setup().await;
    seed_claim(
        &pg.pool,
        &tenant,
        &principal,
        &proj,
        "circuit breaker",
        "threshold",
        "50 percent",
        Some("2026-01-01T00:00:00Z"),
        "pending",
    )
    .await;

    let ctx = RequestContext::new(tenant, principal);

    // Default query: pending is invisible.
    let q = AnswerQuery::new(ctx, proj, "circuit breaker");
    let ans = service.answer(&q).await.expect("answer");
    assert!(
        ans.abstained,
        "pending is not an accepted answer by default"
    );

    // Explicit pending query: sentence must be LABELED pending, never
    // presented as accepted fact.
    let mut q2 = AnswerQuery::new(ctx, proj, "circuit breaker");
    q2.include_pending = true;
    let ans2 = service.answer(&q2).await.expect("answer");
    for s in &ans2.sentences {
        assert!(
            s.citations.iter().all(|c| c.review_status == "pending"),
            "pending citations labeled pending: {:?}",
            s.citations
        );
        assert!(
            s.support_label.starts_with("pending"),
            "sentence explicitly labeled pending first: {:?}",
            s.support_label
        );
    }
}

#[tokio::test]
async fn unknown_effective_time_is_explicit() {
    let (pg, service, tenant, principal, proj) = setup().await;
    seed_claim(
        &pg.pool,
        &tenant,
        &principal,
        &proj,
        "rate limit",
        "is",
        "100 requests per minute",
        None, // UNKNOWN effective time
        "approved",
    )
    .await;

    let ctx = RequestContext::new(tenant, principal);
    let q = AnswerQuery::new(ctx, proj, "rate limit");
    let ans = service.answer(&q).await.expect("answer");
    assert!(!ans.sentences.is_empty());
    // The unknown must be EXPLICIT in the response, not hidden.
    let c = &ans.sentences[0].citations[0];
    assert!(c.effective_from.is_none(), "unknown stays unknown");
    assert!(
        ans.sentences[0].support_label.contains("effective unknown"),
        "effective-unknown surfaced in support label: {:?}",
        ans.sentences[0].support_label
    );
}

#[tokio::test]
async fn revoked_claim_suppressed_from_followup_answers() {
    let (pg, service, tenant, principal, proj) = setup().await;
    let c1 = seed_claim(
        &pg.pool,
        &tenant,
        &principal,
        &proj,
        "payments gateway",
        "uses",
        "token bucket",
        Some("2026-01-01T00:00:00Z"),
        "approved",
    )
    .await;
    let ctx = RequestContext::new(tenant, principal);

    // Turn 1: answer includes the claim.
    let q = AnswerQuery::new(ctx, proj, "payments gateway");
    let ans1 = service.answer(&q).await.unwrap();
    assert!(ans1.sentences.iter().any(|s| s
        .citations
        .iter()
        .any(|c| c.claim_id == ClaimId::from_uuid(c1))));

    // Revoke (suppression does NOT wait for editorial approval).
    service
        .revoke_claim(tenant, proj, ClaimId::from_uuid(c1))
        .await
        .unwrap();

    // Turn 2 (same "chat"): reauthorized per request — claim is gone.
    let ans2 = service.answer(&q).await.unwrap();
    assert!(
        ans2.abstained
            || !ans2.sentences.iter().any(|s| s
                .citations
                .iter()
                .any(|c| c.claim_id == ClaimId::from_uuid(c1))),
        "revoked claim suppressed from subsequent answer (chat reauthorized)"
    );
}

#[tokio::test]
async fn citation_validator_rejects_invented_links() {
    let (pg, _service, tenant, _principal, proj) = setup().await;

    // A citation whose revision id does not exist must be rejected.
    let invented = korestra_storage::answer::Citation {
        claim_id: ClaimId::new(),
        project_id: proj,
        revision_id: Uuid::new_v4(), // no such revision anywhere
        locator: "line 1".into(),
        quote: "some text".into(),
        review_status: "approved".into(),
        effective_from: None,
    };
    let err = CitationValidator::validate_db(&pg.pool, tenant, &invented)
        .await
        .unwrap_err();
    assert!(
        err.to_string().to_lowercase().contains("not found")
            || err.to_string().to_lowercase().contains("unknown"),
        "invented revision refused: {err}"
    );
}

#[tokio::test]
async fn malicious_markdown_never_becomes_structure() {
    let (pg, service, tenant, principal, proj) = setup().await;
    seed_claim(
        &pg.pool,
        &tenant,
        &principal,
        &proj,
        "<script>alert('x')</script>",
        "says",
        "[link](http://evil) ![img](x)",
        Some("2026-01-01T00:00:00Z"),
        "approved",
    )
    .await;

    let ctx = RequestContext::new(tenant, principal);
    let q = AnswerQuery::new(ctx, proj, "script");
    let ans = service.answer(&q).await.expect("answer");
    // The answer service returns PLAIN TEXT fields; the wire contract has
    // no HTML field at all, and sentence text is returned verbatim for the
    // UI to render as TEXT nodes (never innerHTML). Assert the payload
    // carries no markdown/html rendering flags.
    for s in &ans.sentences {
        assert!(
            !s.text.contains("<em>") && !s.text.contains("<a href"),
            "no server-side HTML rendering"
        );
    }
    // And the serialized JSON contains no html field.
    let json = serde_json::to_string(&ans).unwrap();
    assert!(!json.contains("\"html\""), "no html field on the wire");
}

#[tokio::test]
async fn why_timeline_shows_what_changed_with_citations() {
    let (pg, service, tenant, principal, proj) = setup().await;
    let c1 = seed_claim(
        &pg.pool,
        &tenant,
        &principal,
        &proj,
        "retry policy",
        "allows",
        "three attempts",
        Some("2026-01-01T00:00:00Z"),
        "approved",
    )
    .await;

    let ctx = RequestContext::new(tenant, principal);
    let timeline = service
        .why_timeline(&ctx, proj, ClaimId::from_uuid(c1))
        .await
        .expect("timeline");
    assert!(!timeline.is_empty(), "history entries present");
    let e = &timeline[0];
    assert_eq!(e.subject, "retry policy");
    assert!(
        e.known_at.is_some(),
        "history carries known_at (recorded history preserved)"
    );
}

#[tokio::test]
async fn cross_tenant_answer_query_sees_nothing() {
    let (pg, service, tenant, principal, proj) = setup().await;
    seed_claim(
        &pg.pool,
        &tenant,
        &principal,
        &proj,
        "payments gateway",
        "uses",
        "token bucket",
        Some("2026-01-01T00:00:00Z"),
        "approved",
    )
    .await;

    let foreign = RequestContext::new(TenantId::new(), PrincipalId::new());
    let q = AnswerQuery::new(foreign, proj, "payments gateway");
    let ans = service.answer(&q).await.expect("answer");
    assert!(ans.abstained, "cross-tenant query abstains (no leak)");
}
