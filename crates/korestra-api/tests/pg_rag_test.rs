// SPDX-License-Identifier: Apache-2.0
//! End-to-end PostgreSQL tests for Hybrid RAG:
//! - Strict embedding-only model filtering for both OpenAI-compatible and
//!   Amazon Bedrock API key credentials (both reusing existing LLM credentials
//!   and using separate RAG credentials).
//! - Background Raw → Hybrid RAG conversion & Hybrid RAG → Raw conversion.
//! - Hybrid RRF retrieval surfacing paraphrased semantic-only matches AND exact
//!   lexical matches for both references and memory claims.
//! - Strict enforcement of source ACL scope and immediate tombstone revocation.
//! - Locking scheduled project agent runs, scheduled custom agents, and manual
//!   agent runs while conversion is active, plus crash-recovery unlocking.

use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tower::ServiceExt;
use uuid::Uuid;

use korestra_api::guard::SessionStore;
use korestra_api::rag;
use korestra_api::{router, AppState};
use korestra_domain::{ClaimId, PrincipalId, Project, RequestContext, ReviewMode, Slug, TenantId};
use korestra_storage::answer::AnswerService;
use korestra_storage::ledger::apply_migrations;
use korestra_storage::policy::SourceScope;
use korestra_storage::projects::PgProjectStore;
use korestra_storage::retrieval::RetrievalService;

#[path = "../../korestra-storage/tests/pg_retrieval_harness.rs"]
mod harness;
use harness::TempPostgres;

/// Deterministic semantic mock embedder: maps domain concepts into a 4D unit
/// space so paraphrased queries ("bearer credential lifetime") match
/// ("JWT sessions expire after sixty minutes") with cosine similarity ~1.0,
/// while unrelated topics are orthogonal (~0.0).
fn semantic_vec(text: &str) -> Vec<f32> {
    let t = text.to_ascii_lowercase();
    let auth = [
        "jwt",
        "token",
        "header",
        "bearer",
        "credential",
        "lifetime",
        "expire",
        "sixty",
        "session",
        "auth",
    ]
    .iter()
    .filter(|w| t.contains(**w))
    .count() as f32;
    let billing = ["invoice", "refund", "stripe", "payment", "billing"]
        .iter()
        .filter(|w| t.contains(**w))
        .count() as f32;
    let deploy = ["kubernetes", "deploy", "release", "cluster", "helm"]
        .iter()
        .filter(|w| t.contains(**w))
        .count() as f32;
    let mut v = vec![auth + 0.01, billing + 0.01, deploy + 0.01, 0.05];
    let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt();
    for x in &mut v {
        *x /= norm;
    }
    v
}

/// Starts a mock HTTP server implementing both OpenAI-compatible (`/v1/models`,
/// `/v1/embeddings`) and Amazon Bedrock (`/foundation-models`, `/model/.../invoke`).
async fn start_mock_embedding_server() -> (String, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let mut buf = vec![0u8; 131_072];
                let Ok(n) = stream.read(&mut buf).await else {
                    return;
                };
                if n == 0 {
                    return;
                }
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                let first = req.lines().next().unwrap_or("");
                let path = first.split_whitespace().nth(1).unwrap_or("");
                let body_str = req.split("\r\n\r\n").nth(1).unwrap_or("");

                let (status, resp_body) = if path == "/v1/models" {
                    (
                        "200 OK",
                        json!({
                            "data": [
                                {"id": "gpt-5.4", "object": "model"},
                                {"id": "text-embedding-3-small", "object": "model", "context_length": 8192},
                                {"id": "bge-reranker-large", "object": "model"},
                                {"id": "baai/bge-m3", "object": "model"}
                            ]
                        })
                        .to_string(),
                    )
                } else if path == "/v1/embeddings/models" {
                    ("404 Not Found", json!({"error": "not_found"}).to_string())
                } else if path == "/v1/embeddings" {
                    let parsed: Value = serde_json::from_str(body_str).unwrap_or(Value::Null);
                    let inputs: Vec<String> = match parsed.get("input") {
                        Some(Value::Array(arr)) => arr
                            .iter()
                            .filter_map(|v| v.as_str().map(String::from))
                            .collect(),
                        Some(Value::String(s)) => vec![s.clone()],
                        _ => vec![],
                    };
                    let data: Vec<Value> = inputs
                        .iter()
                        .enumerate()
                        .map(|(i, s)| json!({"index": i, "embedding": semantic_vec(s)}))
                        .collect();
                    (
                        "200 OK",
                        json!({"data": data, "usage": {"prompt_tokens": inputs.len() * 4}})
                            .to_string(),
                    )
                } else if path.starts_with("/foundation-models") {
                    (
                        "200 OK",
                        json!({
                            "modelSummaries": [
                                {
                                    "modelId": "amazon.titan-embed-text-v2:0",
                                    "modelName": "Titan Text Embeddings V2",
                                    "providerName": "Amazon",
                                    "inputModalities": ["TEXT"],
                                    "outputModalities": ["EMBEDDING"],
                                    "inferenceTypesSupported": ["ON_DEMAND"],
                                    "modelLifecycle": {"status": "ACTIVE"}
                                },
                                {
                                    "modelId": "anthropic.claude-sonnet-4-5",
                                    "modelName": "Claude Sonnet",
                                    "providerName": "Anthropic",
                                    "inputModalities": ["TEXT"],
                                    "outputModalities": ["TEXT"],
                                    "inferenceTypesSupported": ["ON_DEMAND"],
                                    "modelLifecycle": {"status": "ACTIVE"}
                                },
                                {
                                    "modelId": "cohere.embed-english-v3",
                                    "modelName": "Embed English",
                                    "providerName": "Cohere",
                                    "inputModalities": ["TEXT"],
                                    "outputModalities": ["EMBEDDING"],
                                    "inferenceTypesSupported": ["ON_DEMAND"],
                                    "modelLifecycle": {"status": "ACTIVE"}
                                }
                            ]
                        })
                        .to_string(),
                    )
                } else if path.starts_with("/model/") && path.ends_with("/invoke") {
                    let parsed: Value = serde_json::from_str(body_str).unwrap_or(Value::Null);
                    let text = parsed
                        .get("inputText")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    (
                        "200 OK",
                        json!({"embedding": semantic_vec(text), "inputTextTokenCount": 4})
                            .to_string(),
                    )
                } else {
                    ("404 Not Found", json!({"error": "unknown"}).to_string())
                };

                let raw = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    resp_body.len(),
                    resp_body
                );
                let _ = stream.write_all(raw.as_bytes()).await;
            });
        }
    });
    (format!("http://{addr}"), handle)
}

async fn json_call(
    app: &axum::Router,
    method: &str,
    uri: &str,
    session: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header("host", "127.0.0.1:4242")
        .header("x-korestra-session", session);
    let body = match body {
        Some(v) => {
            builder = builder.header("content-type", "application/json");
            Body::from(v.to_string())
        }
        None => Body::empty(),
    };
    let resp = app
        .clone()
        .oneshot(builder.body(body).unwrap())
        .await
        .unwrap();
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let parsed = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, parsed)
}

#[tokio::test]
async fn rag_conversion_hybrid_search_filtering_and_agent_locking() {
    let pg = TempPostgres::start().await.expect("postgres");
    let migrations = korestra_storage::ledger::migrations_dir();
    apply_migrations(&pg.pool, &migrations).await.unwrap();

    // Ensure a local secrets key exists for sealing project API keys.
    let tmp_dir = std::env::temp_dir().join(format!("korestra-rag-test-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&tmp_dir).unwrap();
    let secrets_key = hex::encode([0x42u8; 32]);
    std::env::set_var("KORESTRA_SECRETS_KEY", &secrets_key);
    let evidence =
        Arc::new(korestra_storage::EvidenceStore::open(&tmp_dir.join("evidence")).unwrap());

    let tenant = TenantId::from_uuid(Uuid::new_v4());
    let principal = PrincipalId::from_uuid(Uuid::new_v4());
    let ctx = RequestContext::new(tenant, principal);

    // Seed tenant, principal, project, two sources, kept reference entries, and an approved claim.
    sqlx::query(
        "INSERT INTO tenants (id, name, slug, mode, region, policy_version, created_at, updated_at)
         VALUES ($1, 'Acme', 'acme', 'local', 'local', 1, NOW(), NOW())",
    )
    .bind(*tenant.as_uuid())
    .execute(&pg.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO principals (tenant_id, id, identity_ref, role, status, display_name, created_at, updated_at)
         VALUES ($1, $2, 'owner', 'owner', 'active', 'Owner', NOW(), NOW())",
    )
    .bind(*tenant.as_uuid())
    .bind(*principal.as_uuid())
    .execute(&pg.pool)
    .await
    .unwrap();

    let projects = Arc::new(PgProjectStore::new(pg.pool.clone()));
    let project = Project::new(
        tenant,
        "Auth Service".into(),
        Slug::parse("auth-service").unwrap(),
        "/tmp/auth-service",
        vec![],
        vec![],
    )
    .unwrap();
    projects.create_project(&project).await.unwrap();
    let pid = *project.id.as_uuid();

    let src_auth = Uuid::new_v4();
    let src_billing = Uuid::new_v4();
    for (sid, name) in [(src_auth, "slack-auth"), (src_billing, "slack-billing")] {
        sqlx::query(
            "INSERT INTO sources (tenant_id, project_id, id, provider, name, config, created_at, updated_at)
             VALUES ($1, $2, $3, 'slack', $4, '{}'::jsonb, NOW(), NOW())",
        )
        .bind(*tenant.as_uuid())
        .bind(pid)
        .bind(sid)
        .bind(name)
        .execute(&pg.pool)
        .await
        .unwrap();
    }

    // Store two revisions & reference entries: one about JWT expiry, one about billing.
    let rev_auth = Uuid::new_v4();
    let rev_billing = Uuid::new_v4();
    let auth_rec = json!({
        "kind": "slack_message",
        "channel_name": "auth",
        "user_name": "alice",
        "ts": "1789723273.000000",
        "text": "Decision: API clients send JWT in a token header and sessions expire after sixty minutes."
    });
    let billing_rec = json!({
        "kind": "slack_message",
        "channel_name": "billing",
        "user_name": "bob",
        "ts": "1789723300.000000",
        "text": "Stripe invoices and refund batches run every Friday night."
    });
    let ref_auth_obj = evidence
        .put(&serde_json::to_vec(&auth_rec).unwrap())
        .unwrap();
    let ref_billing_obj = evidence
        .put(&serde_json::to_vec(&billing_rec).unwrap())
        .unwrap();

    for (rid, sid, item_ref, obj_ref) in [
        (rev_auth, src_auth, "slack:C1:1", ref_auth_obj.as_str()),
        (
            rev_billing,
            src_billing,
            "slack:C2:2",
            ref_billing_obj.as_str(),
        ),
    ] {
        sqlx::query(
            "INSERT INTO source_revisions (tenant_id, project_id, source_id, id, native_version, item_ref, content_hash, object_ref, observed_timestamp, created_at)
             VALUES ($1, $2, $3, $4, 'v1', $5, $6, $7, NOW(), NOW())",
        )
        .bind(*tenant.as_uuid())
        .bind(pid)
        .bind(sid)
        .bind(rid)
        .bind(item_ref)
        .bind(&obj_ref)
        .bind(&obj_ref)
        .execute(&pg.pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO agent_kept (tenant_id, project_id, revision_id, source_id, kept_at)
             VALUES ($1, $2, $3, $4, NOW())",
        )
        .bind(*tenant.as_uuid())
        .bind(pid)
        .bind(rid)
        .bind(sid)
        .execute(&pg.pool)
        .await
        .unwrap();
    }

    // Seed one approved claim linked to rev_auth.
    let claim_auth = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO claims (tenant_id, project_id, id, subject, predicate, object_value, status, recorded_at, created_at, updated_at)
         VALUES ($1, $2, $3, 'JWT sessions', 'expire_after', '60 minutes', 'approved', NOW(), NOW(), NOW())",
    )
    .bind(*tenant.as_uuid())
    .bind(pid)
    .bind(claim_auth)
    .execute(&pg.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO claim_history (tenant_id, project_id, claim_id, claim_version,
            subject, predicate, object_value, kind, modality, scope, review_status,
            lifecycle, dispute, support, known_at, recorded_by, evidence_revision_ids,
            statement, created_at)
         VALUES ($1, $2, $3, 1, 'JWT sessions', 'expire_after', '60 minutes', 'decision',
                 'asserted', 'project', 'approved', 'current', 'clear', 'supported',
                 NOW(), $4, $5::jsonb, 'JWT sessions expire after sixty minutes.', NOW())",
    )
    .bind(*tenant.as_uuid())
    .bind(pid)
    .bind(claim_auth)
    .bind(*principal.as_uuid())
    .bind(json!([rev_auth]).to_string())
    .execute(&pg.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO evidence_links (tenant_id, project_id, claim_id, source_id, revision_id, id, locator, quote, created_at)
         VALUES ($1, $2, $3, $4, $5, $6, 'slack #auth', 'sessions expire after sixty minutes', NOW())",
    )
    .bind(*tenant.as_uuid())
    .bind(pid)
    .bind(claim_auth)
    .bind(src_auth)
    .bind(rev_auth)
    .bind(Uuid::new_v4())
    .execute(&pg.pool)
    .await
    .unwrap();

    // Start mock embedding provider (supports both OpenAI-compat and Bedrock).
    let (mock_base, _mock_handle) = start_mock_embedding_server().await;

    let sessions = SessionStore::new();
    let session_tok = sessions.current_or_issue().expect("session token");
    let state = AppState {
        local_context: ctx,
        sessions,
        projects,
        evidence: evidence.clone(),
        uploads: Arc::new(korestra_storage::MemoryUploadRegistry::new()),
        pg: Some(pg.pool.clone()),
        repo_ref: None,
        reviews: korestra_api::review::ReviewStore::new(),
        maintenance: Default::default(),
        objects: None,
        shared: None,
        parts: Default::default(),
    };
    let app = router(state.clone());

    // 1. Configure existing OpenAI-compatible LLM credentials + select RAG model ONLY.
    let (st, _) = json_call(
        &app,
        "PUT",
        &format!("/api/v1/projects/{pid}/settings"),
        &session_tok,
        Some(json!({
            "settings": {
                "LLM_PROVIDER": "openai",
                "LLM_BASE_URL": format!("{mock_base}/v1"),
                "LLM_API_KEY": "sk-existing-test",
                "LLM_MODEL": "gpt-5.4",
                "RAG_EMBEDDING_MODEL": "text-embedding-3-small"
            }
        })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    // 2. Verify POST /rag/models strictly filters to embedding models only (reusing existing creds).
    let (st, models_body) = json_call(
        &app,
        "POST",
        &format!("/api/v1/projects/{pid}/rag/models"),
        &session_tok,
        Some(json!({})),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{models_body}");
    assert_eq!(models_body["ok"], true);
    assert_eq!(models_body["credential_source"], "existing");
    let listed_ids: Vec<&str> = models_body["models"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|m| m["id"].as_str())
        .collect();
    assert_eq!(listed_ids, vec!["baai/bge-m3", "text-embedding-3-small"]);

    // 3. Verify separate Bedrock credentials also filter strictly to embedding models only!
    let (st, _) = json_call(
        &app,
        "PUT",
        &format!("/api/v1/projects/{pid}/settings"),
        &session_tok,
        Some(json!({
            "settings": {
                "RAG_EMBEDDING_CREDENTIAL_SOURCE": "bedrock",
                "RAG_EMBEDDING_BEDROCK_API_KEY": "bedrock-test-key",
                "RAG_EMBEDDING_AWS_REGION": "us-east-1",
                "RAG_EMBEDDING_BEDROCK_ENDPOINT": mock_base,
                "RAG_EMBEDDING_BEDROCK_CONTROL_ENDPOINT": mock_base,
                "RAG_EMBEDDING_MODEL": "amazon.titan-embed-text-v2:0"
            }
        })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    let (st, bedrock_models) = json_call(
        &app,
        "POST",
        &format!("/api/v1/projects/{pid}/rag/models"),
        &session_tok,
        Some(json!({})),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{bedrock_models}");
    assert_eq!(bedrock_models["provider"], "bedrock");
    let bedrock_ids: Vec<&str> = bedrock_models["models"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|m| m["id"].as_str())
        .collect();
    assert_eq!(
        bedrock_ids,
        vec!["cohere.embed-english-v3", "amazon.titan-embed-text-v2:0"]
    );

    // Switch back to existing OpenAI-compat credentials for the conversion test
    // and configure an explicit embedding input price ($0.10 / 1M tokens) to verify cost tracking.
    let (st, _) = json_call(
        &app,
        "PUT",
        &format!("/api/v1/projects/{pid}/settings"),
        &session_tok,
        Some(json!({
            "settings": {
                "RAG_EMBEDDING_CREDENTIAL_SOURCE": null,
                "RAG_EMBEDDING_MODEL": "text-embedding-3-small",
                "RAG_EMBEDDING_PRICE_INPUT_PER_MTOK": "0.10"
            }
        })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    // 4. Before conversion (Raw mode): paraphrased query sharing ZERO keywords returns 0 hits.
    korestra_api::reference_index::index_all(&pg.pool, &evidence, *tenant.as_uuid(), pid)
        .await
        .unwrap();
    let raw_hits = rag::search_references_hybrid(
        &pg.pool,
        None,
        korestra_api::ProjectScope::new(*tenant.as_uuid(), pid),
        Some(*principal.as_uuid()),
        "bearer credential lifetime",
        10,
        true,
    )
    .await
    .unwrap();
    assert!(
        raw_hits.is_empty(),
        "raw FTS should not match paraphrased zero-overlap query"
    );

    // 5. Start Raw -> Hybrid RAG background conversion.
    let (st, start_body) = json_call(
        &app,
        "POST",
        &format!("/api/v1/projects/{pid}/rag/convert"),
        &session_tok,
        Some(json!({"target_mode": "rag"})),
    )
    .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{start_body}");
    assert_eq!(start_body["scheduled_runs_locked"], true);

    // Poll until background conversion completes.
    let mut final_rag = Value::Null;
    for _ in 0..50 {
        let (st, body) = json_call(
            &app,
            "GET",
            &format!("/api/v1/projects/{pid}/rag"),
            &session_tok,
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        if body["converting"] == false {
            final_rag = body;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(final_rag["mode"], "rag", "{final_rag}");
    assert_eq!(final_rag["status"], "idle", "{final_rag}");
    assert_eq!(final_rag["scheduled_runs_locked"], false);
    assert_eq!(final_rag["embedding_dim"], 4);
    assert_eq!(final_rag["counts"]["reference_embeddings"], 2);
    assert_eq!(final_rag["counts"]["claim_embeddings"], 1);

    // 6. Hybrid search now finds paraphrased reference AND claim semantically!
    let scope = korestra_api::settings::local_scope(&pg.pool, *tenant.as_uuid(), pid).await;
    korestra_api::settings::maybe_scoped(scope.clone(), async {
        let ref_hits = rag::search_references_hybrid(
            &pg.pool,
            None,
            korestra_api::ProjectScope::new(*tenant.as_uuid(), pid),
            Some(*principal.as_uuid()),
            "bearer credential lifetime",
            10,
            true,
        )
        .await
        .unwrap();
        assert!(
            !ref_hits.is_empty(),
            "RAG should find paraphrased reference"
        );
        assert_eq!(ref_hits[0].revision_id, rev_auth);

        // Source ACL scope MUST filter BEFORE scoring: caller with only src_billing sees no auth ref!
        let billing_only = SourceScope {
            tenant,
            project: project.id,
            principal,
            sources: vec![src_billing],
            policy_epoch: 1,
        };
        let scoped_hits = rag::search_references_hybrid(
            &pg.pool,
            Some(&billing_only),
            korestra_api::ProjectScope::new(*tenant.as_uuid(), pid),
            Some(*principal.as_uuid()),
            "bearer credential lifetime",
            10,
            true,
        )
        .await
        .unwrap();
        assert!(
            scoped_hits.iter().all(|h| h.source_id == src_billing),
            "out-of-scope auth reference must never leak through RAG"
        );

        // Hybrid claim search finds paraphrased memory statement!
        let retrieval = RetrievalService::new(pg.pool.clone());
        retrieval.rebuild_fts(tenant, project.id).await.unwrap();
        let claim_hits = rag::search_claims_hybrid(
            &pg.pool,
            None,
            &retrieval,
            (&ctx, project.id),
            "bearer credential lifetime",
            ReviewMode::AcceptedCurrent,
            10,
        )
        .await
        .unwrap();
        assert_eq!(claim_hits.items.len(), 1);
        assert_eq!(*claim_hits.items[0].claim_id.as_uuid(), claim_auth);

        // Immediate revocation: tombstoning the claim suppresses it from RAG immediately!
        AnswerService::new(pg.pool.clone())
            .revoke_claim(tenant, project.id, ClaimId::from_uuid(claim_auth))
            .await
            .unwrap();
        let after_revoke = rag::search_claims_hybrid(
            &pg.pool,
            None,
            &retrieval,
            (&ctx, project.id),
            "bearer credential lifetime",
            ReviewMode::AcceptedCurrent,
            10,
        )
        .await
        .unwrap();
        assert!(
            after_revoke.items.is_empty(),
            "revoked claim must be suppressed immediately in Hybrid RAG"
        );
    })
    .await;

    // 6b. Verify GET /api/v1/usage tracks BOTH storing (conversion) AND retrieving embedding usage & cost.
    let (st, usage_body) = json_call(
        &app,
        "GET",
        &format!("/api/v1/usage?days=30&project={pid}"),
        &session_tok,
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{usage_body}");
    let emb_summary = &usage_body["by_kind"]["rag_embeddings"];
    assert!(
        emb_summary["store_calls"].as_u64().unwrap_or(0) >= 3,
        "expected >=3 store embedding calls (probe + refs + claims): {usage_body}"
    );
    assert!(
        emb_summary["store_tokens"].as_u64().unwrap_or(0) > 0,
        "expected non-zero store tokens: {usage_body}"
    );
    assert!(
        emb_summary["store_cost_usd"].as_f64().unwrap_or(0.0) > 0.0,
        "expected non-zero store cost_usd: {usage_body}"
    );
    assert!(
        emb_summary["retrieve_calls"].as_u64().unwrap_or(0) >= 1,
        "expected >=1 retrieve embedding call: {usage_body}"
    );
    assert!(
        emb_summary["retrieve_tokens"].as_u64().unwrap_or(0) > 0,
        "expected non-zero retrieve tokens: {usage_body}"
    );
    assert!(
        emb_summary["retrieve_cost_usd"].as_f64().unwrap_or(0.0) > 0.0,
        "expected non-zero retrieve cost_usd: {usage_body}"
    );
    let emb_rows = usage_body["rag_embeddings"]
        .as_array()
        .expect("rag_embeddings array");
    assert!(
        emb_rows.iter().any(|r| r["operation"] == "store"
            && r["source"] == "conversion"
            && r["price_source"] == "settings"),
        "expected conversion store row with settings price_source: {emb_rows:?}"
    );
    assert!(
        emb_rows
            .iter()
            .any(|r| r["operation"] == "retrieve" && r["price_source"] == "settings"),
        "expected retrieve row with settings price_source: {emb_rows:?}"
    );
    assert!(
        usage_body["totals"]["cost_usd"].as_f64().unwrap_or(0.0) > 0.0,
        "embedding costs must roll up into totals.cost_usd: {usage_body}"
    );
    assert!(
        usage_body["by_day"]
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d["rag_embeddings"].as_u64().unwrap_or(0) >= 2),
        "embedding activity must appear in by_day: {usage_body}"
    );

    // 7. Scheduled & manual agent run locking while converting.
    // Create a custom agent schedule on this project too.
    let agent_id = Uuid::new_v4();
    let sched_id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO custom_agents (tenant_id, project_id, id, name, description, instructions, created_by, created_at, updated_at)
         VALUES ($1, $2, $3, 'Watcher', '', 'Watch', $4, NOW(), NOW())",
    )
    .bind(*tenant.as_uuid())
    .bind(pid)
    .bind(agent_id)
    .bind(*principal.as_uuid())
    .execute(&pg.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO custom_agent_schedules (tenant_id, project_id, id, agent_id, owner_id, mode, at_minute_utc, every_minutes, message, enabled, created_at, updated_at)
         VALUES ($1, $2, $3, $4, $5, 'interval', 0, 60, 'Check', TRUE, NOW(), NOW())",
    )
    .bind(*tenant.as_uuid())
    .bind(pid)
    .bind(sched_id)
    .bind(agent_id)
    .bind(*principal.as_uuid())
    .execute(&pg.pool)
    .await
    .unwrap();

    // Simulate active conversion state in DB.
    sqlx::query(
        "UPDATE project_rag_state SET status = 'converting_to_rag' WHERE tenant_id = $1 AND project_id = $2",
    )
    .bind(*tenant.as_uuid())
    .bind(pid)
    .execute(&pg.pool)
    .await
    .unwrap();

    // Scheduled project agent worker MUST skip the project.
    let due_proj =
        korestra_api::agent_worker::due_projects(&pg.pool, *tenant.as_uuid(), chrono::Utc::now())
            .await
            .unwrap();
    assert!(
        due_proj.iter().all(|(p, _)| *p != pid),
        "scheduled project agent must be locked during RAG conversion"
    );

    // Scheduled custom agent worker MUST skip schedules on this project.
    let due_custom =
        korestra_api::custom_agents::due_schedules(&pg.pool, *tenant.as_uuid(), chrono::Utc::now())
            .await
            .unwrap();
    assert!(
        due_custom.iter().all(|s| s.project != pid),
        "scheduled custom agent must be locked during RAG conversion"
    );

    // Schedule endpoint reports rag_locked = true.
    let (st, sched_view) = json_call(
        &app,
        "GET",
        &format!("/api/v1/projects/{pid}/schedule"),
        &session_tok,
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(sched_view["rag_locked"], true);

    // Manual project agent run endpoint refuses with 409 Conflict.
    let (st, run_refusal) = json_call(
        &app,
        "POST",
        &format!("/api/v1/projects/{pid}/agent/run"),
        &session_tok,
        Some(json!({})),
    )
    .await;
    assert_eq!(st, StatusCode::CONFLICT, "{run_refusal}");
    assert_eq!(run_refusal["error"], "rag_converting");

    // Crash recovery unlocks interrupted conversions on boot.
    let recovered = rag::recover_interrupted_conversions(&pg.pool)
        .await
        .unwrap();
    assert_eq!(recovered, 1);
    assert!(!rag::is_converting(&pg.pool, *tenant.as_uuid(), pid).await);

    // Restore idle RAG state, then convert Hybrid RAG -> Raw text!
    sqlx::query(
        "UPDATE project_rag_state SET mode = 'rag', status = 'idle' WHERE tenant_id = $1 AND project_id = $2",
    )
    .bind(*tenant.as_uuid())
    .bind(pid)
    .execute(&pg.pool)
    .await
    .unwrap();

    let (st, to_raw) = json_call(
        &app,
        "POST",
        &format!("/api/v1/projects/{pid}/rag/convert"),
        &session_tok,
        Some(json!({"target_mode": "raw"})),
    )
    .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{to_raw}");

    let mut final_raw = Value::Null;
    for _ in 0..50 {
        let (st, body) = json_call(
            &app,
            "GET",
            &format!("/api/v1/projects/{pid}/rag"),
            &session_tok,
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        if body["converting"] == false {
            final_raw = body;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(final_raw["mode"], "raw", "{final_raw}");
    assert_eq!(final_raw["status"], "idle", "{final_raw}");
    assert_eq!(final_raw["scheduled_runs_locked"], false);
    assert_eq!(final_raw["counts"]["reference_embeddings"], 0);
    assert_eq!(final_raw["counts"]["claim_embeddings"], 0);

    // Scheduled runs are unlocked again once conversion completes.
    let due_after =
        korestra_api::agent_worker::due_projects(&pg.pool, *tenant.as_uuid(), chrono::Utc::now())
            .await
            .unwrap();
    assert!(
        due_after.iter().any(|(p, _)| *p == pid),
        "scheduled project agent must be unlocked after RAG conversion completes"
    );
}
