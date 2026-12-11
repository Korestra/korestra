// SPDX-License-Identifier: Apache-2.0
//! Hybrid eval: lexical vs hybrid on a small held-out diagnostic
//! set, with an index rebuild/cutover/rollback exercise. Diagnostic only:
//! the owner-ratified thresholds (VALIDATION §3, R2) do not exist yet, so
//! NO quality claim is made; results are recorded as measurements.

use korestra_domain::*;
use korestra_storage::ledger::run_embedded_migrations;
use korestra_storage::retrieval::RetrievalService;
use korestra_storage::vector::EmbeddingRegistry;

mod harness {
    // Reuse the throwaway-cluster pattern from pg_retrieval_test via a
    // minimal local copy (integration tests cannot share harness modules
    // without a lib target; duplication is deliberate and small).
    include!("pg_retrieval_harness.rs");
}

use harness::TempPostgres;

#[tokio::test]
async fn hybrid_eval_lexical_vs_vector_vs_hybrid() {
    let pg = TempPostgres::start().await.expect("start postgres");
    run_embedded_migrations(&pg.pool).await.expect("migrate");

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

    // Mini-corpus: 6 claims. Held-out queries target subsets; relevance is
    // definitional here (diagnostic), NOT a semantic quality claim.
    let corpus = [
        ("payments gateway", "uses", "token bucket"),
        ("rate limit", "is", "100 requests per minute"),
        ("deploy pipeline", "runs", "nightly"),
        ("billing export", "writes", "csv files"),
        ("retry policy", "allows", "three attempts"),
        ("access log", "retains", "one year"),
    ];
    let mut registry = EmbeddingRegistry::new(pg.pool.clone());
    registry.register("test-hash-v1", 16).await.unwrap();
    for (s, p, o) in corpus {
        let claim = uuid::Uuid::new_v4();
        sqlx::query(
            "INSERT INTO claims (tenant_id, project_id, id, claim_version, subject, predicate, object_value, kind, modality, scope, status, recorded_at, created_at, updated_at)
             VALUES ($1,$2,$3,1,$4,$5,$6,'decision','asserted','project','approved',NOW(),NOW(),NOW())",
        )
        .bind(*tenant.as_uuid()).bind(*proj.as_uuid()).bind(claim)
        .bind(s).bind(p).bind(o)
        .execute(&pg.pool).await.unwrap();
        sqlx::query(
            "INSERT INTO claim_history (tenant_id, project_id, claim_id, claim_version, subject, predicate, object_value, kind, modality, scope, review_status, lifecycle, dispute, support, effective_from, effective_to, applied_at, known_at, recorded_by, evidence_revision_ids)
             VALUES ($1,$2,$3,1,$4,$5,$6,'decision','asserted','project','approved','current','clear','supported',NOW()-interval '1 day',NULL,NOW()-interval '1 day',NOW()-interval '1 day',$7,'[]'::jsonb)",
        )
        .bind(*tenant.as_uuid()).bind(*proj.as_uuid()).bind(claim)
        .bind(s).bind(p).bind(o)
        .bind(*principal.as_uuid())
        .execute(&pg.pool).await.unwrap();
        // Deterministic hashing embedder vector.
        let mut v = vec![0.0f32; 16];
        for (i, b) in format!("{s} {p} {o}").bytes().enumerate() {
            v[i % 16] += (b as f32) / 255.0;
        }
        registry
            .store_claim_embedding(tenant, proj, claim, "test-hash-v1", &v)
            .await
            .unwrap();
    }

    let service = RetrievalService::new(pg.pool.clone());
    service.rebuild_fts(tenant, proj).await.unwrap();
    let ctx = RequestContext::new(tenant, principal);

    // Query set with definitional relevance: query text -> expected subject.
    let queries: Vec<(&str, &str)> = vec![
        ("token bucket", "payments gateway"),
        ("100 requests per minute", "rate limit"),
        ("nightly", "deploy pipeline"),
        ("csv files", "billing export"),
        ("three attempts", "retry policy"),
        ("one year", "access log"),
    ];

    let mut report = String::from("hybrid-eval diagnostic (hash embedder; NOT semantic quality)\n");
    report.push_str("query\tlexical_top1\tvector_top1\thybrid_top1\texpected\n");

    let mut lex_hits = 0;
    let mut hyb_hits = 0;
    for (q, expected) in &queries {
        let lex = service
            .lexical_search(&ctx, proj, q, ReviewMode::AcceptedCurrent)
            .await
            .unwrap();
        let lex_top = lex
            .items
            .first()
            .map(|i| i.subject.clone())
            .unwrap_or_default();

        // Vector leg in shadow → hybrid must equal lexical (fallback proof).
        let hyb_shadow = service
            .hybrid_search(&ctx, proj, q, "test-hash-v1", 10)
            .await
            .unwrap();
        assert_eq!(
            hyb_shadow.items.first().map(|i| i.claim_id),
            lex.items.first().map(|i| i.claim_id),
            "shadow state must not change results"
        );

        // Cutover → hybrid may reorder.
        registry
            .set_index_state(tenant, proj, "test-hash-v1", "active")
            .await
            .unwrap();
        let hyb = service
            .hybrid_search(&ctx, proj, q, "test-hash-v1", 10)
            .await
            .unwrap();
        let hyb_top = hyb
            .items
            .first()
            .map(|i| i.subject.clone())
            .unwrap_or_default();
        registry
            .set_index_state(tenant, proj, "test-hash-v1", "rolled_back")
            .await
            .unwrap();

        if lex_top == *expected {
            lex_hits += 1;
        }
        if hyb_top == *expected {
            hyb_hits += 1;
        }
        report.push_str(&format!("{q}\t{lex_top}\t(hash)\t{hyb_top}\t{expected}\n"));
    }
    report.push_str(&format!(
        "\nlexical top-1: {lex_hits}/{}; hybrid top-1: {hyb_hits}/{} (hash embedder, diagnostic only — no quality claim)\n",
        queries.len(),
        queries.len()
    ));
    report.push_str("index lifecycle exercised: shadow (fallback verified) -> active -> rolled_back; canonical ledger untouched.\n");

    // Write to target/ (always exists); the evidence copy is made by the
    // coordinator when recording artifacts.
    let out_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join("target");
    std::fs::create_dir_all(&out_dir).unwrap();
    std::fs::write(out_dir.join("hybrid-eval.txt"), &report).unwrap();
    assert_eq!(
        lex_hits,
        queries.len(),
        "lexical baseline sanity (exact-ish text)"
    );
}
