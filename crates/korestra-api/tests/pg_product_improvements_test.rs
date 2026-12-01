// SPDX-License-Identifier: Apache-2.0
//! Section 4 product improvements, on a real ledger.

use std::sync::{Arc, Mutex};

use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{json, Value};
use uuid::Uuid;

#[path = "support/chat_fixture.rs"]
mod chat_fixture;
#[path = "../../korestra-storage/tests/pg_retrieval_harness.rs"]
mod harness;
use chat_fixture::*;

#[tokio::test]
async fn an_approved_write_is_edited_then_read_back_and_a_failure_is_not_retried() {
    let f = fixture().await;
    let pool = f.pg.pool.clone();
    let (tenant, project) = (*f.ctx.tenant_id.as_uuid(), *f.project.as_uuid());
    let posts = Arc::new(Mutex::new(Vec::<Value>::new()));
    let seen = posts.clone();
    let app = Router::new()
        .route(
            "/rest/api/3/issue",
            post(move |Json(body): Json<Value>| {
                let seen = seen.clone();
                async move {
                    seen.lock().unwrap().push(body.clone());
                    let summary = body["fields"]["summary"].as_str().unwrap_or("");
                    if summary.contains("FAIL") {
                        (
                            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                            "nope".to_string(),
                        )
                    } else {
                        (
                            axum::http::StatusCode::CREATED,
                            json!({"key": "PAY-9"}).to_string(),
                        )
                    }
                }
            }),
        )
        .route(
            "/rest/api/3/issue/{key}",
            get(|| async { Json(json!({"key": "PAY-9", "fields": {"summary": "Ship the kiln"}})) }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    sqlx::query(
        "INSERT INTO project_links (tenant_id, project_id, id, url, provider, container, kind, label, created_at)
         VALUES ($1, $2, $3, 'https://acme.atlassian.net/jira/PAY', 'jira', 'PAY', 'jira_project', 'PAY', NOW())",
    )
    .bind(tenant)
    .bind(project)
    .bind(Uuid::new_v4())
    .execute(&pool)
    .await
    .unwrap();
    for (name, value) in [
        ("ATLASSIAN_SITE", format!("http://{addr}")),
        ("ATLASSIAN_EMAIL", "owner@example.com".into()),
        ("ATLASSIAN_TOKEN", "token-not-real".into()),
    ] {
        sqlx::query(
            "INSERT INTO project_settings (tenant_id, project_id, name, value, updated_at)
             VALUES ($1, $2, $3, $4, NOW())",
        )
        .bind(tenant)
        .bind(project)
        .bind(name)
        .bind(value)
        .execute(&pool)
        .await
        .unwrap();
    }
    let action = Uuid::new_v4();
    let principal = *f.ctx.principal_id.as_uuid();
    sqlx::query(
        "INSERT INTO chat_actions (tenant_id, project_id, id, principal_id, kind, summary, payload, status, created_at)
         VALUES ($1, $2, $3, $4, 'create_jira_issue', 'draft', $5, 'proposed', NOW())",
    )
    .bind(tenant)
    .bind(project)
    .bind(action)
    .bind(principal)
    .bind(json!({"project_key": "PAY", "summary": "Old title", "description": "body"}))
    .execute(&pool)
    .await
    .unwrap();
    let path = format!("/api/v1/projects/{project}/chat-actions/{action}");
    let (status, edited) = call(
        &f.state,
        "PATCH",
        &path,
        Some(json!({"summary": "Ship the kiln"})),
    )
    .await;
    assert_eq!(status, axum::http::StatusCode::OK, "{edited}");
    assert_eq!(edited["draft"]["summary"], "Ship the kiln");
    let (status, applied) = call(&f.state, "POST", &format!("{path}/apply"), Some(json!({}))).await;
    assert_eq!(status, axum::http::StatusCode::OK, "{applied}");
    assert!(
        applied["result"]
            .as_str()
            .unwrap_or("")
            .contains("read back"),
        "{applied}"
    );
    {
        let sent = posts.lock().unwrap();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0]["fields"]["summary"], "Ship the kiln");
    }

    let failed = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO chat_actions (tenant_id, project_id, id, principal_id, kind, summary, payload, status, created_at)
         VALUES ($1, $2, $3, $4, 'create_jira_issue', 'draft', $5, 'proposed', NOW())",
    )
    .bind(tenant)
    .bind(project)
    .bind(failed)
    .bind(principal)
    .bind(json!({"project_key": "PAY", "summary": "FAIL this", "description": ""}))
    .execute(&pool)
    .await
    .unwrap();
    let fail_path = format!("/api/v1/projects/{project}/chat-actions/{failed}/apply");
    let (status, first) = call(&f.state, "POST", &fail_path, Some(json!({}))).await;
    assert_eq!(
        status,
        axum::http::StatusCode::UNPROCESSABLE_ENTITY,
        "{first}"
    );
    let (status, second) = call(&f.state, "POST", &fail_path, Some(json!({}))).await;
    assert_eq!(status, axum::http::StatusCode::CONFLICT, "{second}");
    assert_eq!(
        posts.lock().unwrap().len(),
        2,
        "the failed write was posted once"
    );
}

#[tokio::test]
async fn a_named_local_endpoint_does_not_use_the_cloud_model() {
    let mut values = std::collections::HashMap::new();
    values.insert(
        "KORESTRA_LOCAL_MODEL_URL".into(),
        "http://127.0.0.1:11434/v1".into(),
    );
    values.insert("KORESTRA_LOCAL_MODEL_ID".into(), "llama".into());
    values.insert("LLM_BASE_URL".into(), "https://cloud.example/v1".into());
    values.insert("LLM_API_KEY".into(), "cloud-secret".into());
    values.insert("LLM_PROVIDER".into(), "bedrock".into());
    values.insert("LLM_MODEL".into(), "cloud-model".into());
    values.insert("AWS_BEARER_TOKEN_BEDROCK".into(), "bedrock-secret".into());
    let scope = korestra_api::settings::ProjectScope::local(Uuid::new_v4(), Uuid::new_v4(), values);
    korestra_api::settings::scoped(scope, async {
        let settings =
            korestra_api::llm::LlmSettings::from_env(korestra_api::llm::Role::Extraction)
                .unwrap()
                .unwrap();
        match settings.endpoint {
            korestra_api::llm::Endpoint::OpenAi { base_url, api_key } => {
                assert_eq!(base_url, "http://127.0.0.1:11434/v1");
                assert_eq!(api_key, "local");
            }
            other => panic!("sent to the cloud endpoint: {other:?}"),
        }
        assert_eq!(settings.model, "llama");
    })
    .await;
}
