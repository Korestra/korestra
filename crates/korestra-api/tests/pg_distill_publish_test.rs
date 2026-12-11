// SPDX-License-Identifier: Apache-2.0
//! The product loop, end to end, on a real ledger:
//!   collected revision -> distilled PENDING proposal -> human approval ->
//!   published claim -> a cited answer.
//!
//! Written because, tested by hand, the loop did not close: 414 revisions
//! were collected and every question abstained. Two links were missing —
//! nothing turned revisions into proposals, and approving a proposal
//! published nothing. This test fails if either link breaks again.
//!
//! The model is a FIXTURE here (deterministic); the live model is exercised
//! by a live drill against the configured provider.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::Arc;
use tower::ServiceExt;
use uuid::Uuid;

use korestra_api::distill::{distill_project, DistillLimits};
use korestra_api::guard::SessionStore;
use korestra_api::{router, AppState};
use korestra_domain::{PrincipalId, Project, RequestContext, Slug, TenantId};
use korestra_model::ModelService;
use korestra_storage::ledger::apply_migrations;
use korestra_storage::projects::PgProjectStore;

#[path = "../../korestra-storage/tests/pg_retrieval_harness.rs"]
mod harness;
use harness::TempPostgres;

fn migrations_path() -> PathBuf {
    korestra_storage::ledger::migrations_dir()
}

async fn call(
    state: &AppState,
    method: &str,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let req = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json")
        .body(match &body {
            Some(b) => Body::from(b.to_string()),
            None => Body::empty(),
        })
        .unwrap();
    let resp = router(state.clone()).oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

const SLACK_TEXT: &str =
    "Decision: API clients must send the JWT in a `token` request header, not Authorization.";

#[tokio::test]
async fn a_collected_message_becomes_a_cited_answer_only_after_a_human_approves_it() {
    let pg = TempPostgres::start().await.expect("postgres");
    apply_migrations(&pg.pool, &migrations_path())
        .await
        .unwrap();

    let tenant = TenantId::new();
    let principal = PrincipalId::new();
    sqlx::query(
        "INSERT INTO tenants (id,name,slug,mode,region,policy_version,created_at,updated_at)
         VALUES ($1,'T','t','local','local',1,NOW(),NOW())",
    )
    .bind(tenant.as_uuid())
    .execute(&pg.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO principals (tenant_id,id,identity_ref,role,status,created_at,updated_at)
         VALUES ($1,$2,'local:op','owner','active',NOW(),NOW())",
    )
    .bind(tenant.as_uuid())
    .bind(principal.as_uuid())
    .execute(&pg.pool)
    .await
    .unwrap();
    let project = Project::new(
        tenant,
        "Chemicals".into(),
        Slug::parse("chemicals").unwrap(),
        "/tmp/chemicals",
        vec![],
        vec![],
    )
    .unwrap();
    let project_id = *project.id.as_uuid();
    PgProjectStore::new(pg.pool.clone())
        .create_project(&project)
        .await
        .unwrap();

    let evidence_dir = std::env::temp_dir().join(format!("korestra-distill-{}", Uuid::new_v4()));
    let evidence = Arc::new(korestra_storage::EvidenceStore::open(&evidence_dir).unwrap());

    // A source and three collected revisions: a real decision, a join notice
    // (nothing to extract) and a message that leaks a credential (must never
    // reach the model).
    let source = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO sources (tenant_id,project_id,id,provider,name,account,config,created_at,updated_at)
         VALUES ($1,$2,$3,'slack','eng','acct','{}'::jsonb,NOW(),NOW())",
    )
    .bind(tenant.as_uuid())
    .bind(project_id)
    .bind(source)
    .execute(&pg.pool)
    .await
    .unwrap();
    let mut revs = Vec::new();
    for (i, record) in [
        json!({"kind":"slack_message","subtype":null,"channel_name":"eng","text":SLACK_TEXT}),
        json!({"kind":"slack_message","subtype":"channel_join","channel_name":"eng","text":"<@U1> has joined the channel"}),
        json!({"kind":"slack_message","subtype":null,"channel_name":"eng","text":"for local testing use password: 'hunter2-not-real' on the mysql box"}),
    ]
    .iter()
    .enumerate()
    {
        let obj = evidence.put(serde_json::to_vec(record).unwrap().as_slice()).unwrap();
        let rev = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO source_revisions
               (tenant_id,project_id,source_id,id,native_version,item_ref,content_hash,
                observed_timestamp,object_ref,created_at)
             VALUES ($1,$2,$3,$4,'v1',$5,$6,NOW(),$7,NOW())",
        )
        .bind(tenant.as_uuid())
        .bind(project_id)
        .bind(source)
        .bind(rev)
        .bind(format!("slack/eng/{i}"))
        .bind(format!("hash-{i}"))
        .bind(obj.as_str())
        .execute(&pg.pool)
        .await
        .unwrap();
        revs.push(rev);
    }

    // The model's answer, as a live model would give it: offsets WRONG, and
    // one claim quoting text that is not there.
    let rendered = format!("Slack message in #eng:\n{SLACK_TEXT}");
    assert!(rendered.contains("must send the JWT in a `token` request header"));
    let fixture = json!({
        "schema_version": "claim-extraction-v1",
        "claims": [
            {"temporary_id":"c1","subject_ref":null,"subject_label":"API clients",
             "predicate":"auth header","value":"token",
             "statement":"API clients must send the JWT in a `token` request header, not Authorization.",
             "kind":"decision","modality":"asserted",
             "scope":{"component":null,"environment":null,"customer_segment":null,"release":null},
             "valid_from":null,"valid_to":null,
             "evidence":[{"revision_id": revs[0].to_string(),"start":0,"end":5,
                          "quote":"API clients must send the JWT in a `token` request header, not Authorization."}],
             "uncertainty":[]},
            {"temporary_id":"c2","subject_ref":null,"subject_label":"API clients",
             "predicate":"token expiry","value":"24h","statement":"Tokens expire after a day.",
             "kind":"decision","modality":"asserted",
             "scope":{"component":null,"environment":null,"customer_segment":null,"release":null},
             "valid_from":null,"valid_to":null,
             "evidence":[{"revision_id": revs[0].to_string(),"start":0,"end":5,"quote":"tokens expire after a day"}],
             "uncertainty":[]}
        ],
        "relationships":[],"needs_context":[]
    });
    let model = ModelService::with_fixture_output(fixture.to_string());
    let ctx = RequestContext::new(tenant, principal);

    let report = distill_project(
        &pg.pool,
        &evidence,
        &model,
        "fixture",
        ctx,
        project_id,
        DistillLimits::default(),
    )
    .await
    .expect("distill");
    assert_eq!(report.revisions_examined, 3);
    assert_eq!(
        report.skipped_no_text, 1,
        "the join notice has nothing to extract"
    );
    assert_eq!(
        report.skipped_secret, 1,
        "the credential must never reach the model"
    );
    assert_eq!(report.revisions_sent, 1);
    assert_eq!(
        report.proposals_created, 1,
        "the verbatim claim becomes a proposal"
    );
    assert_eq!(
        report.claims_dropped, 1,
        "the invented quote is dropped, not proposed"
    );

    // NOTHING is published by distillation.
    let published: i64 = sqlx::query_scalar("SELECT count(*) FROM claim_history")
        .fetch_one(&pg.pool)
        .await
        .unwrap();
    assert_eq!(published, 0, "extraction proposes; only a human publishes");

    // Re-running offers nothing new: every revision is accounted for.
    let again = distill_project(
        &pg.pool,
        &evidence,
        &model,
        "fixture",
        ctx,
        project_id,
        DistillLimits::default(),
    )
    .await
    .unwrap();
    assert_eq!(again.revisions_examined, 0, "a revision is distilled once");

    let state = AppState {
        local_context: ctx,
        sessions: SessionStore::new(),
        projects: Arc::new(PgProjectStore::new(pg.pool.clone())),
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

    // Before approval: the question abstains.
    let question = json!({"question": "Which header do API clients send the JWT in?"});
    let (_, before) = call(
        &state,
        "POST",
        &format!("/api/v1/projects/{project_id}/answers"),
        Some(question.clone()),
    )
    .await;
    assert_eq!(
        before["abstained"], true,
        "an unapproved proposal must not answer"
    );

    // The reviewer sees it in the queue, with its verbatim evidence.
    let (status, delta) = call(
        &state,
        "GET",
        &format!("/api/v1/projects/{project_id}/delta"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let item = delta["groups"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|g| g["items"].as_array().unwrap().clone())
        .next()
        .expect("the proposal is in the review queue");
    assert_eq!(item["relationship"], "new");
    let proposal_id = item["id"].as_str().unwrap().to_string();

    // Approve it.
    let (status, resolved) = call(
        &state,
        "POST",
        &format!("/api/v1/projects/{project_id}/proposals/{proposal_id}/resolve"),
        Some(
            json!({"proposal_version": 1, "decision": "approve_new", "reviewer_note": "confirmed"}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{resolved}");

    // After approval: a cited answer, quoting the source verbatim.
    let (status, after) = call(
        &state,
        "POST",
        &format!("/api/v1/projects/{project_id}/answers"),
        Some(question),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        after["abstained"], false,
        "an approved claim must answer: {after}"
    );
    let sentence = &after["sentences"][0];
    assert!(
        sentence["text"]
            .as_str()
            .unwrap()
            .contains("`token` request header"),
        "the answer reads as the approved statement: {sentence}"
    );
    let citation = &sentence["citations"][0];
    assert_eq!(
        citation["revision_id"],
        revs[0].to_string(),
        "cites the real revision"
    );
    assert!(
        SLACK_TEXT.contains(citation["quote"].as_str().unwrap()),
        "the cited quote is verbatim from the source: {citation}"
    );
    assert!(
        !sentence["support_label"]
            .as_str()
            .unwrap()
            .contains("human-asserted"),
        "a source-backed claim is not labelled human-asserted"
    );

    // Search finds it by the words of its statement.
    let (_, found) = call(
        &state,
        "POST",
        &format!("/api/v1/projects/{project_id}/search"),
        Some(json!({"query": "JWT header"})),
    )
    .await;
    assert_eq!(found["items"].as_array().unwrap().len(), 1, "{found}");

    std::fs::remove_dir_all(&evidence_dir).ok();
    pg.pool.close().await;
}

#[tokio::test]
async fn reject_and_keep_current_publish_nothing() {
    let pg = TempPostgres::start().await.expect("postgres");
    apply_migrations(&pg.pool, &migrations_path())
        .await
        .unwrap();
    let tenant = TenantId::new();
    let principal = PrincipalId::new();
    sqlx::query(
        "INSERT INTO tenants (id,name,slug,mode,region,policy_version,created_at,updated_at)
         VALUES ($1,'T','t2','local','local',1,NOW(),NOW())",
    )
    .bind(tenant.as_uuid())
    .execute(&pg.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO principals (tenant_id,id,identity_ref,role,status,created_at,updated_at)
         VALUES ($1,$2,'local:op','owner','active',NOW(),NOW())",
    )
    .bind(tenant.as_uuid())
    .bind(principal.as_uuid())
    .execute(&pg.pool)
    .await
    .unwrap();
    let project = Project::new(
        tenant,
        "P".into(),
        Slug::parse("p").unwrap(),
        "/tmp/p",
        vec![],
        vec![],
    )
    .unwrap();
    let project_id = *project.id.as_uuid();
    PgProjectStore::new(pg.pool.clone())
        .create_project(&project)
        .await
        .unwrap();
    let dir = std::env::temp_dir().join(format!("korestra-reject-{}", Uuid::new_v4()));
    let state = AppState {
        local_context: RequestContext::new(tenant, principal),
        sessions: SessionStore::new(),
        projects: Arc::new(PgProjectStore::new(pg.pool.clone())),
        evidence: Arc::new(korestra_storage::EvidenceStore::open(&dir).unwrap()),
        uploads: Arc::new(korestra_storage::MemoryUploadRegistry::new()),
        pg: Some(pg.pool.clone()),
        repo_ref: None,
        reviews: korestra_api::review::ReviewStore::new(),
        maintenance: Default::default(),
        objects: None,
        shared: None,
        parts: Default::default(),
    };
    for decision in ["reject", "keep_current", "defer"] {
        let (_, created) = call(
            &state,
            "POST",
            &format!("/api/v1/projects/{project_id}/proposals"),
            Some(json!({
                "project_id": project_id, "title": decision, "relationship": "new",
                "candidate": {"subject":"s","predicate":decision,"object_value":"v","statement":"s p v",
                              "kind":"decision","modality":"asserted","evidence":[]},
                "neighbor": {"subject":"","predicate":"","object_value":null,"statement":"",
                             "kind":"","modality":"","evidence":[]},
                "missing_information": []
            })),
        )
        .await;
        let id = created["id"].as_str().unwrap().to_string();
        let (status, _) = call(
            &state,
            "POST",
            &format!("/api/v1/projects/{project_id}/proposals/{id}/resolve"),
            Some(json!({"proposal_version": 1, "decision": decision})),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
    }
    let published: i64 = sqlx::query_scalar("SELECT count(*) FROM claim_history")
        .fetch_one(&pg.pool)
        .await
        .unwrap();
    assert_eq!(
        published, 0,
        "reject, keep_current and defer must publish nothing"
    );
    std::fs::remove_dir_all(&dir).ok();
    pg.pool.close().await;
}

/// "What is this project?" names nothing but the project itself. Every word
/// in it is a stopword, so it matched nothing and abstained — while memory
/// held a sentence saying exactly what the project is. A question about
/// "this project" is a question about the project's NAME.
#[tokio::test]
async fn a_question_about_this_project_is_answered_from_claims_about_it() {
    let pg = TempPostgres::start().await.expect("postgres");
    apply_migrations(&pg.pool, &migrations_path())
        .await
        .unwrap();
    let tenant = TenantId::new();
    let principal = PrincipalId::new();
    sqlx::query(
        "INSERT INTO tenants (id,name,slug,mode,region,policy_version,created_at,updated_at)
         VALUES ($1,'T','t3','local','local',1,NOW(),NOW())",
    )
    .bind(tenant.as_uuid())
    .execute(&pg.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO principals (tenant_id,id,identity_ref,role,status,created_at,updated_at)
         VALUES ($1,$2,'local:op','owner','active',NOW(),NOW())",
    )
    .bind(tenant.as_uuid())
    .bind(principal.as_uuid())
    .execute(&pg.pool)
    .await
    .unwrap();
    let project = Project::new(
        tenant,
        "Shreenathji Chemicals Backend".into(),
        Slug::parse("shreenathji-chemicals").unwrap(),
        "/tmp/scb",
        vec![],
        vec![],
    )
    .unwrap();
    let project_id = *project.id.as_uuid();
    PgProjectStore::new(pg.pool.clone())
        .create_project(&project)
        .await
        .unwrap();
    let dir = std::env::temp_dir().join(format!("korestra-overview-{}", Uuid::new_v4()));
    let state = AppState {
        local_context: RequestContext::new(tenant, principal),
        sessions: SessionStore::new(),
        projects: Arc::new(PgProjectStore::new(pg.pool.clone())),
        evidence: Arc::new(korestra_storage::EvidenceStore::open(&dir).unwrap()),
        uploads: Arc::new(korestra_storage::MemoryUploadRegistry::new()),
        pg: Some(pg.pool.clone()),
        repo_ref: None,
        reviews: korestra_api::review::ReviewStore::new(),
        maintenance: Default::default(),
        objects: None,
        shared: None,
        parts: Default::default(),
    };
    // Two approved claims: one about what the project IS, one unrelated detail.
    for (statement, subject) in [
        (
            "Shreenathji Chemicals Backend is a Node.js Express API for a chemicals distributor.",
            "Shreenathji Chemicals Backend",
        ),
        (
            "Passwords are hashed with bcryptjs using 13 salt rounds.",
            "passwords",
        ),
    ] {
        let (_, created) = call(
            &state,
            "POST",
            &format!("/api/v1/projects/{project_id}/proposals"),
            Some(json!({
                "project_id": project_id, "title": statement, "relationship": "new",
                "candidate": {"subject":subject,"predicate":"is","object_value":statement,
                              "statement":statement,"kind":"code_observation","modality":"asserted",
                              "evidence":[]},
                "neighbor": {"subject":"","predicate":"","object_value":null,"statement":"",
                             "kind":"","modality":"","evidence":[]},
                "missing_information": []
            })),
        )
        .await;
        let id = created["id"].as_str().unwrap().to_string();
        call(
            &state,
            "POST",
            &format!("/api/v1/projects/{project_id}/proposals/{id}/resolve"),
            Some(json!({"proposal_version": 1, "decision": "approve_new"})),
        )
        .await;
    }

    for question in [
        "What is this project?",
        "What does this repo do?",
        "Tell me about the project",
    ] {
        let (_, answer) = call(
            &state,
            "POST",
            &format!("/api/v1/projects/{project_id}/answers"),
            Some(json!({"question": question})),
        )
        .await;
        assert_eq!(answer["abstained"], false, "{question}: {answer}");
        let first = answer["sentences"][0]["text"].as_str().unwrap();
        assert!(
            first.contains("Node.js Express API"),
            "{question} must be answered by what the project is, got: {first}"
        );
        assert!(
            !answer.to_string().contains("bcryptjs"),
            "{question} must not be padded with unrelated details: {answer}"
        );
    }

    // A question that is NOT about the project as a whole is unaffected.
    let (_, answer) = call(
        &state,
        "POST",
        &format!("/api/v1/projects/{project_id}/answers"),
        Some(json!({"question": "What is the Kubernetes deployment strategy?"})),
    )
    .await;
    assert_eq!(answer["abstained"], true);

    std::fs::remove_dir_all(&dir).ok();
    pg.pool.close().await;
}
