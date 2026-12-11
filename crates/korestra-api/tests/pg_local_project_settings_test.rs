// SPDX-License-Identifier: Apache-2.0
//! Local mode: a project sets its own model and agent/chat settings on its
//! Settings page, and they are read only from there. Source credentials stay
//! on Connections.
//!
//! * a value saved for a project answers inside that project's requests,
//!   chat turns, agent runs and the tasks they start;
//! * what the project did not set is unset — the environment is never read
//!   for it, even when a variable of that name is set;
//! * another project, and anything outside a project, see none of it;
//! * a connector setting is refused here (Connections owns it);
//! * the settings page is editable in local mode.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use std::path::PathBuf;
use tower::ServiceExt;
use uuid::Uuid;

use korestra_api::guard::SessionStore;
use korestra_api::{router, settings, AppState};
use korestra_domain::{PrincipalId, RequestContext, TenantId};
use korestra_storage::ledger::apply_migrations;

#[path = "../../korestra-storage/tests/pg_retrieval_harness.rs"]
mod harness;
use harness::TempPostgres;

fn migrations_path() -> PathBuf {
    korestra_storage::ledger::migrations_dir()
}

async fn project(pool: &sqlx::PgPool, tenant: Uuid, name: &str) -> Uuid {
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO projects (tenant_id, id, name, slug, local_path, created_at, updated_at)
         VALUES ($1,$2,$3,$3,'/tmp/p',NOW(),NOW())",
    )
    .bind(tenant)
    .bind(id)
    .bind(name)
    .execute(pool)
    .await
    .unwrap();
    id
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
        .body(Body::from(body.map(|b| b.to_string()).unwrap_or_default()))
        .unwrap();
    let response = router(state.clone()).oneshot(req).await.unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

fn setting<'a>(body: &'a Value, name: &str) -> Option<&'a Value> {
    body["settings"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["name"] == name)
}

#[tokio::test]
async fn a_local_project_sets_its_own_model_and_the_environment_is_never_read() {
    korestra_api::connections::use_memory_secrets();
    let pg = TempPostgres::start().await.expect("postgres");
    apply_migrations(&pg.pool, &migrations_path())
        .await
        .unwrap();
    let pool = pg.pool.clone();
    let tenant = TenantId::new();
    let principal = PrincipalId::new();
    sqlx::query(
        "INSERT INTO tenants (id, name, slug, mode, created_at, updated_at)
         VALUES ($1,'local','local','local',NOW(),NOW())",
    )
    .bind(*tenant.as_uuid())
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO principals (tenant_id, id, identity_ref, role, status, created_at, updated_at)
         VALUES ($1,$2,'local-owner','owner','active',NOW(),NOW())",
    )
    .bind(*tenant.as_uuid())
    .bind(*principal.as_uuid())
    .execute(&pool)
    .await
    .unwrap();
    let a = project(&pool, *tenant.as_uuid(), "alpha").await;
    let b = project(&pool, *tenant.as_uuid(), "beta").await;

    // Set in the environment: never read for a project's setting.
    std::env::set_var("LLM_MODEL", "env-model");
    std::env::set_var("LLM_REASONING_EFFORT", "low");
    std::env::remove_var("LLM_CHAT_MODEL");

    let dir = std::env::temp_dir().join(format!("korestra-local-settings-{}", Uuid::new_v4()));
    let state = AppState {
        local_context: RequestContext::new(tenant, principal),
        sessions: SessionStore::new(),
        projects: std::sync::Arc::new(korestra_storage::PgProjectStore::new(pool.clone())),
        evidence: std::sync::Arc::new(
            korestra_storage::EvidenceStore::open(&dir).expect("evidence"),
        ),
        uploads: std::sync::Arc::new(korestra_storage::MemoryUploadRegistry::new()),
        pg: Some(pool.clone()),
        repo_ref: None,
        reviews: korestra_api::review::ReviewStore::new(),
        maintenance: korestra_api::maintenance::MaintenanceConfig::default(),
        objects: None,
        shared: None,
        parts: Default::default(),
    };

    // The page is editable in local mode, without the connector settings.
    let (status, body) = call(
        &state,
        "GET",
        &format!("/api/v1/projects/{a}/settings"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["editable"], true, "{body}");
    assert!(
        setting(&body, "GITHUB_TOKEN").is_none(),
        "connector settings live on Connections"
    );
    let model = setting(&body, "LLM_MODEL").expect("the model is a project setting");
    assert_eq!(model["set"], false);
    assert!(model.get("inherited").is_none(), "{model}");
    // Nothing answers yet: the environment is not a layer.
    assert!(model["from"].is_null(), "{model}");
    assert_eq!(body["effective"]["configured"], false, "{body}");

    // Saved for project A only.
    let (status, body) = call(
        &state,
        "PUT",
        &format!("/api/v1/projects/{a}/settings"),
        Some(json!({"settings": {"LLM_MODEL": "alpha-model", "LLM_CHAT_MODEL": "alpha-chat"}})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    // A connector setting is refused, and says where it belongs.
    let (status, body) = call(
        &state,
        "PUT",
        &format!("/api/v1/projects/{a}/settings"),
        Some(json!({"settings": {"GITHUB_TOKEN": "ghp-not-here"}})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(
        body["detail"].as_str().unwrap_or("").contains("Connectors"),
        "{body}"
    );

    let (_, body) = call(
        &state,
        "GET",
        &format!("/api/v1/projects/{a}/settings"),
        None,
    )
    .await;
    let model = setting(&body, "LLM_MODEL").unwrap();
    assert_eq!(model["set"], true);
    assert_eq!(model["value"], "alpha-model");
    assert_eq!(model["from"], "project", "{model}");

    // In force inside project A's work, and in what it starts.
    let (model, effort, spawned, shared_signal) =
        settings::in_local_project(&pool, *tenant.as_uuid(), a, async {
            let spawned = settings::spawn(async { settings::var("LLM_MODEL") })
                .await
                .unwrap();
            (
                settings::var("LLM_MODEL"),
                settings::var("LLM_REASONING_EFFORT"),
                spawned,
                settings::in_project_scope() || settings::current_project().is_some(),
            )
        })
        .await;
    assert_eq!(model.as_deref(), Some("alpha-model"));
    assert_eq!(
        effort, None,
        "not set for the project: unset, never the environment's"
    );
    assert_eq!(
        spawned.as_deref(),
        Some("alpha-model"),
        "a spawned task keeps the project's values"
    );
    assert!(
        !shared_signal,
        "a local project's values are not shared mode"
    );

    // Project B, and anything outside a project, have none of it.
    let other = settings::in_local_project(&pool, *tenant.as_uuid(), b, async {
        settings::var("LLM_MODEL")
    })
    .await;
    assert_eq!(other, None);
    assert_eq!(settings::var("LLM_MODEL"), None);

    // An emptied value is unset again.
    let (status, _) = call(
        &state,
        "PUT",
        &format!("/api/v1/projects/{a}/settings"),
        Some(json!({"settings": {"LLM_MODEL": null}})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let back = settings::in_local_project(&pool, *tenant.as_uuid(), a, async {
        (settings::var("LLM_MODEL"), settings::var("LLM_CHAT_MODEL"))
    })
    .await;
    assert_eq!(back.0, None);
    assert_eq!(back.1.as_deref(), Some("alpha-chat"));
    for var in ["LLM_MODEL", "LLM_REASONING_EFFORT"] {
        std::env::remove_var(var);
    }
}
