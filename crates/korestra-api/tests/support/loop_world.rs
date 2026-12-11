// SPDX-License-Identifier: Apache-2.0
//! Shared world for the daily-loop tests (`pg_daily_loop_test.rs`,
//! `pg_notify_worker_test.rs`): a throwaway ledger with one project, a Slack
//! source, and helpers that act the way a reviewer and a model do.
#![allow(dead_code)]

use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use tower::ServiceExt;
use uuid::Uuid;

use korestra_api::guard::SessionStore;
use korestra_api::{router, AppState};
use korestra_domain::{PrincipalId, Project, RequestContext, Slug, TenantId};
use korestra_model::{Provider, ProviderFailure, ProviderResponse};
use korestra_storage::ledger::apply_migrations;
use korestra_storage::projects::PgProjectStore;

use super::harness::TempPostgres;

fn migrations_path() -> PathBuf {
    korestra_storage::ledger::migrations_dir()
}

pub struct World {
    pub pg: TempPostgres,
    pub tenant: TenantId,
    pub principal: PrincipalId,
    pub project: Uuid,
    pub evidence: Arc<korestra_storage::EvidenceStore>,
    pub evidence_dir: PathBuf,
    pub state: AppState,
    pub source: Option<Uuid>,
}

impl World {
    pub async fn new(slug: &str) -> World {
        // Background work (a Submit's memory rewrite, a rebuild) builds its
        // model from the environment. These tests must never reach a real
        // provider, whatever the shell running them exported.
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
        let pg = TempPostgres::start().await.expect("postgres");
        apply_migrations(&pg.pool, &migrations_path())
            .await
            .unwrap();
        let tenant = TenantId::new();
        let principal = PrincipalId::new();
        sqlx::query(
            "INSERT INTO tenants (id,name,slug,mode,region,policy_version,created_at,updated_at)
             VALUES ($1,'T',$2,'local','local',1,NOW(),NOW())",
        )
        .bind(tenant.as_uuid())
        .bind(slug)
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
            "Invoicing Platform".into(),
            Slug::parse(slug).unwrap(),
            "/tmp/invoicing",
            vec![],
            vec![],
        )
        .unwrap();
        let project_id = *project.id.as_uuid();
        PgProjectStore::new(pg.pool.clone())
            .create_project(&project)
            .await
            .unwrap();
        let evidence_dir = std::env::temp_dir().join(format!("korestra-loop-{}", Uuid::new_v4()));
        let evidence = Arc::new(korestra_storage::EvidenceStore::open(&evidence_dir).unwrap());
        let state = AppState {
            local_context: RequestContext::new(tenant, principal),
            sessions: SessionStore::new(),
            projects: Arc::new(PgProjectStore::new(pg.pool.clone())),
            evidence: evidence.clone(),
            uploads: Arc::new(korestra_storage::uploads::PgUploadRegistry::new(
                pg.pool.clone(),
            )),
            pg: Some(pg.pool.clone()),
            repo_ref: None,
            reviews: korestra_api::review::ReviewStore::new(),
            maintenance: Default::default(),
            objects: None,
            shared: None,
            parts: Default::default(),
        };
        World {
            pg,
            tenant,
            principal,
            project: project_id,
            evidence,
            evidence_dir,
            state,
            source: None,
        }
    }

    pub fn ctx(&self) -> RequestContext {
        RequestContext::new(self.tenant, self.principal)
    }

    pub async fn call_with_headers(
        &self,
        method: &str,
        uri: &str,
        body: Option<Value>,
        extra_headers: &[(&str, &str)],
    ) -> (StatusCode, axum::http::HeaderMap, Vec<u8>) {
        let mut builder = Request::builder()
            .method(method)
            .uri(uri)
            .header("content-type", "application/json");
        for (k, v) in extra_headers {
            builder = builder.header(*k, *v);
        }
        let req = builder
            .body(match &body {
                Some(b) => Body::from(b.to_string()),
                None => Body::empty(),
            })
            .unwrap();
        let resp = router(self.state.clone()).oneshot(req).await.unwrap();
        let status = resp.status();
        let headers = resp.headers().clone();
        let bytes = resp
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec();
        (status, headers, bytes)
    }

    pub async fn call(&self, method: &str, uri: &str, body: Option<Value>) -> (StatusCode, Value) {
        let req = Request::builder()
            .method(method)
            .uri(uri)
            .header("content-type", "application/json")
            .body(match &body {
                Some(b) => Body::from(b.to_string()),
                None => Body::empty(),
            })
            .unwrap();
        let resp = router(self.state.clone()).oneshot(req).await.unwrap();
        let status = resp.status();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    /// A request whose answer is a page, not JSON.
    #[allow(dead_code)]
    pub async fn call_text(&self, method: &str, uri: &str) -> (StatusCode, String) {
        let req = Request::builder()
            .method(method)
            .uri(uri)
            .body(Body::empty())
            .unwrap();
        let resp = router(self.state.clone()).oneshot(req).await.unwrap();
        let status = resp.status();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        (status, String::from_utf8_lossy(&bytes).into_owned())
    }

    /// A collected Slack message, as the connector stores it.
    pub async fn slack(&mut self, text: &str) -> Uuid {
        let source = match self.source {
            Some(s) => s,
            None => {
                let s = Uuid::new_v4();
                sqlx::query(
                    "INSERT INTO sources (tenant_id,project_id,id,provider,name,account,config,created_at,updated_at)
                     VALUES ($1,$2,$3,'slack','eng','acct','{}'::jsonb,NOW(),NOW())",
                )
                .bind(self.tenant.as_uuid())
                .bind(self.project)
                .bind(s)
                .execute(&self.pg.pool)
                .await
                .unwrap();
                self.source = Some(s);
                s
            }
        };
        let record =
            json!({"kind":"slack_message","subtype":null,"channel_name":"eng","text":text});
        let obj = self
            .evidence
            .put(serde_json::to_vec(&record).unwrap().as_slice())
            .unwrap();
        let rev = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO source_revisions
               (tenant_id,project_id,source_id,id,native_version,item_ref,content_hash,
                observed_timestamp,object_ref,created_at)
             VALUES ($1,$2,$3,$4,'v1',$5,$6,NOW(),$7,NOW())",
        )
        .bind(self.tenant.as_uuid())
        .bind(self.project)
        .bind(source)
        .bind(rev)
        .bind(format!("slack/eng/{rev}"))
        .bind(format!("hash-{rev}"))
        .bind(obj.as_str())
        .execute(&self.pg.pool)
        .await
        .unwrap();
        rev
    }

    /// Put a claim into approved memory the way a reviewer does.
    pub async fn approved(
        &self,
        subject: &str,
        predicate: &str,
        value: &str,
        statement: &str,
    ) -> Uuid {
        let (status, created) = self
            .call(
                "POST",
                &format!("/api/v1/projects/{}/proposals", self.project),
                Some(json!({
                    "project_id": self.project, "title": statement, "relationship": "new",
                    "candidate": {"subject":subject,"predicate":predicate,"object_value":value,
                                  "statement":statement,"kind":"decision","modality":"asserted",
                                  "evidence":[]},
                    "neighbor": {"subject":"","predicate":"","object_value":null,"statement":"",
                                 "kind":"","modality":"","evidence":[]},
                    "missing_information": []
                })),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{created}");
        let id = created["id"].as_str().unwrap().to_string();
        let (status, body) = self
            .call(
                "POST",
                &format!("/api/v1/projects/{}/proposals/{id}/resolve", self.project),
                Some(json!({"proposal_version": 1, "decision": "approve_new"})),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        Uuid::parse_str(&id).unwrap()
    }

    pub async fn open_items(&self) -> Vec<Value> {
        let (status, delta) = self
            .call(
                "GET",
                &format!("/api/v1/projects/{}/delta", self.project),
                None,
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{delta}");
        delta["groups"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|g| g["items"].as_array().unwrap().clone())
            .filter(|i| i["status"] == "open")
            .collect()
    }

    /// Current approved statements, newest version of each claim.
    pub async fn current_statements(&self) -> Vec<String> {
        sqlx::query_scalar(
            "SELECT h.statement FROM claim_history h
              WHERE h.tenant_id=$1 AND h.project_id=$2
                AND h.claim_version = (SELECT max(x.claim_version) FROM claim_history x
                                        WHERE x.tenant_id=h.tenant_id AND x.project_id=h.project_id
                                          AND x.claim_id=h.claim_id)
                AND h.lifecycle='current' AND h.review_status='approved'
              ORDER BY h.statement",
        )
        .bind(self.tenant.as_uuid())
        .bind(self.project)
        .fetch_all(&self.pg.pool)
        .await
        .unwrap()
    }

    pub async fn finish(self) {
        std::fs::remove_dir_all(&self.evidence_dir).ok();
        self.pg.pool.close().await;
    }
}

pub fn claim(
    tmp: &str,
    subject: &str,
    predicate: &str,
    value: &str,
    statement: &str,
    rev: Uuid,
    quote: &str,
) -> Value {
    json!({"temporary_id":tmp,"subject_ref":null,"subject_label":subject,
           "predicate":predicate,"value":value,"statement":statement,
           "kind":"decision","modality":"asserted",
           "scope":{"component":null,"environment":null,"customer_segment":null,"release":null},
           "valid_from":null,"valid_to":null,
           "evidence":[{"revision_id":rev.to_string(),"start":0,"end":1,"quote":quote}],
           "uncertainty":[]})
}

pub fn extraction(claims: Vec<Value>) -> String {
    json!({"schema_version":"claim-extraction-v1","claims":claims,
           "relationships":[],"needs_context":[]})
    .to_string()
}

/// A model that answers extraction prompts with one script and conflict
/// prompts with another, and remembers what it was asked.
pub struct Scripted {
    pub extraction: String,
    pub conflict: String,
    pub prompts: Arc<Mutex<Vec<String>>>,
}

#[async_trait::async_trait]
impl Provider for Scripted {
    fn model_id(&self) -> String {
        "scripted".into()
    }
    async fn complete(&self, prompt_text: String) -> Result<ProviderResponse, ProviderFailure> {
        let text = if prompt_text.contains("conflict-classification-v1") {
            self.conflict.clone()
        } else {
            self.extraction.clone()
        };
        self.prompts.lock().unwrap().push(prompt_text);
        Ok(ProviderResponse {
            text,
            cost_micros: 1,
            total_tokens: None,
            usage: Default::default(),
        })
    }
}
