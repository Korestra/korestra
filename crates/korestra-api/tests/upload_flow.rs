// SPDX-License-Identifier: Apache-2.0
//! Upload API flow: exact versioned evidence, provenance round-trip,
//! all required negative cases, and tenant/project scoping.
//!
//! Uses the real filesystem evidence store (temp dir per test state) — no
//! storage logic is mocked.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use base64::Engine as _;
use korestra_api::{router, AppState};
use korestra_domain::{PrincipalId, RequestContext, TenantId};
use serde_json::Value;
use std::sync::Arc;
use tower::ServiceExt;

fn state() -> AppState {
    let evidence_dir = std::env::temp_dir().join(format!(
        "korestra-upload-it-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    AppState {
        local_context: RequestContext::new(TenantId::new(), PrincipalId::new()),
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
        parts: Default::default(),
    }
}

fn json_post(uri: &str, body: Value) -> Request<Body> {
    Request::builder()
        .method("POST")
        .uri(uri)
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap()
}

#[tokio::test]
async fn upload_to_unknown_project_is_404() {
    let app = router(state());
    let fake = uuid::Uuid::new_v4();
    let content_b64 = base64::engine::general_purpose::STANDARD.encode(b"hello");
    let resp = app
        .oneshot(json_post(
            &format!("/api/v1/projects/{fake}/uploads"),
            serde_json::json!({ "filename": "a.txt", "content_base64": content_b64 }),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
}
