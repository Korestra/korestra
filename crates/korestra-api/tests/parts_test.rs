// SPDX-License-Identifier: Apache-2.0
//! The parts a server is built from: without any supplied, an installation
//! has one project, the route table decides what reaches a handler, and a
//! supplied access policy is the one that is asked.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::routing::get;
use http_body_util::BodyExt;
use korestra_api::caller::{ApiError, Caller};
use korestra_api::parts::{AccessPolicy, Mode, Parts, Refused, Resource};
use korestra_api::route_actions::{Declared, RouteAction};
use korestra_api::AppState;
use korestra_domain::authz::Action;
use korestra_domain::{ProjectId, RequestContext};
use serde_json::{json, Value};
use tower::ServiceExt;

fn state(parts: Parts) -> AppState {
    let evidence_dir =
        std::env::temp_dir().join(format!("korestra-parts-test-{}", uuid::Uuid::new_v4()));
    AppState {
        local_context: RequestContext::new(
            korestra_domain::TenantId::new(),
            korestra_domain::PrincipalId::new(),
        ),
        sessions: korestra_api::guard::SessionStore::new(),
        projects: Arc::new(korestra_storage::MemoryProjectStore::new()),
        evidence: Arc::new(korestra_storage::EvidenceStore::open(&evidence_dir).unwrap()),
        uploads: Arc::new(korestra_storage::MemoryUploadRegistry::new()),
        pg: None,
        repo_ref: None,
        reviews: korestra_api::review::ReviewStore::new(),
        maintenance: korestra_api::maintenance::MaintenanceConfig::default(),
        objects: None,
        shared: None,
        parts,
    }
}

async fn call(
    app: &axum::Router,
    method: &str,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let req = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json")
        .body(match body {
            Some(v) => Body::from(v.to_string()),
            None => Body::empty(),
        })
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

#[tokio::test]
async fn an_installation_has_one_project_made_when_it_is_set_up() {
    let app = korestra_api::router(state(Parts::standard()));

    // Before it is set up there is no project, and the page is told so.
    let (status, body) = call(&app, "GET", "/api/v1/project", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["error"], "not_set_up");

    // Setting it up makes the project.
    let (status, made) = call(
        &app,
        "PUT",
        "/api/v1/project",
        Some(json!({"name": "Payments", "description": "Card payments."})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{made}");
    let id = made["id"].as_str().unwrap().to_string();
    assert_eq!(made["name"], "Payments");

    let (status, got) = call(&app, "GET", "/api/v1/project", None).await;
    assert_eq!(status, StatusCode::OK, "{got}");
    assert_eq!(got["id"], id.as_str());
    assert_eq!(got["description"], "Card payments.");

    // Sending the form again changes the same project.
    let (status, again) = call(
        &app,
        "PUT",
        "/api/v1/project",
        Some(json!({"name": "Payments platform", "description": "Cards and transfers."})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{again}");
    assert_eq!(again["id"], id.as_str(), "the same project");
    assert_eq!(again["name"], "Payments platform");
    assert_eq!(again["description"], "Cards and transfers.");

    // Its own routes keep their addresses.
    let (status, by_id) = call(&app, "GET", &format!("/api/v1/projects/{id}"), None).await;
    assert_eq!(status, StatusCode::OK, "{by_id}");
    assert_eq!(by_id["name"], "Payments platform");
}

async fn unlisted() -> &'static str {
    "reached"
}

fn more_routes(_mode: Mode) -> axum::Router<AppState> {
    axum::Router::new()
        .route("/api/v1/extra/listed", get(unlisted))
        .route("/api/v1/extra/unlisted", get(unlisted))
}

static MORE: &[RouteAction] = &[("GET", "/api/v1/extra/listed", Declared::Caller)];

#[tokio::test]
async fn a_route_that_is_in_no_table_is_refused_and_named() {
    let app = korestra_api::router(state(Parts {
        routes: vec![more_routes],
        declared: vec![MORE],
        ..Parts::standard()
    }));
    let (status, _) = call(&app, "GET", "/api/v1/extra/listed", None).await;
    assert_eq!(status, StatusCode::OK);
    let (status, body) = call(&app, "GET", "/api/v1/extra/unlisted", None).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["error"], "route_not_classified");
    assert!(
        body["detail"]
            .as_str()
            .unwrap()
            .contains("GET /api/v1/extra/unlisted"),
        "the route is named: {body}"
    );
}

/// Reads, and nothing else.
struct ReadOnly;

#[async_trait::async_trait]
impl AccessPolicy for ReadOnly {
    async fn can(
        &self,
        _caller: &Caller,
        action: Action,
        _on: Resource,
    ) -> Result<Result<(), Refused>, ApiError> {
        Ok(match action {
            Action::ReadProjectMetadata | Action::ReadContent => Ok(()),
            _ => Err(Refused("read only".into())),
        })
    }

    async fn readable_sources(
        &self,
        _caller: &Caller,
        _project: ProjectId,
    ) -> Result<Option<korestra_storage::policy::SourceScope>, ApiError> {
        Ok(None)
    }

    async fn describe(&self, _caller: &Caller, _project: ProjectId) -> Option<Value> {
        Some(json!({"read": true}))
    }
}

#[tokio::test]
async fn a_supplied_access_policy_is_the_one_asked() {
    let app = korestra_api::router(state(Parts {
        policy: Some(Arc::new(ReadOnly)),
        ..Parts::standard()
    }));
    // Reading is allowed: there is simply no project yet.
    let (status, _) = call(&app, "GET", "/api/v1/project", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    // Setting the project up is not, and the reason is the policy's.
    let (status, body) = call(
        &app,
        "PUT",
        "/api/v1/project",
        Some(json!({"name": "Payments"})),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert!(body.to_string().contains("read only"), "{body}");
}
