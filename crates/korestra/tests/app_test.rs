// SPDX-License-Identifier: Apache-2.0
//! Embedding Korestra: a program supplies its own parts to [`korestra::App`]
//! — here an access policy that only lets people read, and one more route —
//! and the server built afterwards answers with them.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::routing::get;
use http_body_util::BodyExt;
use serde_json::{json, Value};
use tower::ServiceExt;

use korestra::api::caller::{ApiError, Caller};
use korestra::api::parts::{Refused, Resource};
use korestra::domain::authz::Action;
use korestra::domain::{ProjectId, RequestContext};
use korestra::{AccessPolicy, App, AppState, Declared, Mode, Parts, RouteAction};

/// People may read, and nothing else.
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
    ) -> Result<Option<korestra::storage::policy::SourceScope>, ApiError> {
        Ok(None)
    }

    async fn describe(&self, _caller: &Caller, _project: ProjectId) -> Option<Value> {
        Some(json!({"read": true}))
    }
}

/// One more route.
async fn hello() -> &'static str {
    "hello from the program that embeds it"
}

fn hello_routes(_mode: Mode) -> axum::Router<AppState> {
    axum::Router::new().route("/api/v1/hello", get(hello))
}

/// What the route needs of its caller: anyone resolved.
static HELLO: &[RouteAction] = &[("GET", "/api/v1/hello", Declared::Caller)];

/// A server's state with the parts in force for this process.
fn state() -> AppState {
    let evidence = std::env::temp_dir().join(format!("korestra-app-test-{}", uuid::Uuid::new_v4()));
    AppState {
        local_context: RequestContext::new(
            korestra::domain::TenantId::new(),
            korestra::domain::PrincipalId::new(),
        ),
        sessions: korestra::api::guard::SessionStore::new(),
        projects: Arc::new(korestra::storage::MemoryProjectStore::new()),
        evidence: Arc::new(korestra::storage::EvidenceStore::open(&evidence).unwrap()),
        uploads: Arc::new(korestra::storage::MemoryUploadRegistry::new()),
        pg: None,
        repo_ref: None,
        reviews: korestra::api::review::ReviewStore::new(),
        maintenance: korestra::api::maintenance::MaintenanceConfig::default(),
        objects: None,
        shared: None,
        parts: Parts::default(),
    }
}

async fn call(
    app: &axum::Router,
    method: &str,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, String) {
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
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

#[tokio::test]
async fn a_supplied_policy_and_route_take_effect() {
    let app = App::new()
        .access_policy(Arc::new(ReadOnly))
        .routes(hello_routes, HELLO);
    // What `App::run` does before it parses the command line.
    app.install();
    let server = korestra::api::router(state());

    // The route is served.
    let (status, body) = call(&server, "GET", "/api/v1/hello", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, "hello from the program that embeds it");

    // Reading is allowed: there is simply no project yet.
    let (status, _) = call(&server, "GET", "/api/v1/project", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Setting the project up is not, and the refusal is the policy's.
    let (status, body) = call(
        &server,
        "PUT",
        "/api/v1/project",
        Some(json!({"name": "Payments"})),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert!(body.contains("read only"), "{body}");
}
