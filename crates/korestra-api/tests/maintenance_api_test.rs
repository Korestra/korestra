// SPDX-License-Identifier: Apache-2.0
//! Maintenance API tests.
//!
//! Acceptance under test:
//! - Recovery readiness is SERVER-computed and honest: with no ledger
//!   configured it says so instead of implying a backup exists.
//! - Backups are addressed by NAME inside the private backup root; a request
//!   cannot steer the service at arbitrary filesystem paths.
//! - The maintenance surface never echoes the database credential.
//! - Every route is registered on BOTH routers (a route on the test router
//!   only would pass unit tests and 404 in the real local service).
//!
//! Negative cases: path traversal, absolute path, unknown archive, and
//! backup attempted with no ledger configured.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use tower::ServiceExt;

use korestra_api::guard::SessionStore;
use korestra_api::maintenance::MaintenanceConfig;
use korestra_api::{local_router, router, AppState};
use korestra_domain::{PrincipalId, RequestContext, TenantId};

const PORT: u16 = 8788;

fn tmp_dir(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "korestra-maint-test-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn test_state(maintenance: MaintenanceConfig) -> AppState {
    AppState {
        local_context: RequestContext::new(TenantId::new(), PrincipalId::new()),
        sessions: SessionStore::new(),
        projects: std::sync::Arc::new(korestra_storage::MemoryProjectStore::new()),
        evidence: std::sync::Arc::new(
            korestra_storage::EvidenceStore::open(&tmp_dir("evidence")).expect("evidence store"),
        ),
        uploads: std::sync::Arc::new(korestra_storage::MemoryUploadRegistry::new()),
        pg: None,
        objects: None,
        shared: None,
        parts: Default::default(),
        repo_ref: None,
        reviews: korestra_api::review::ReviewStore::new(),
        maintenance,
    }
}

async fn send(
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
    let response = router(state.clone()).oneshot(req).await.unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

#[tokio::test]
async fn status_reports_readiness_without_ever_echoing_the_credential() {
    let data_dir = tmp_dir("status");
    let state = test_state(MaintenanceConfig {
        data_dir: Some(data_dir.clone()),
        // A password that must never appear in any response.
        database_url: Some("postgres://korestra:sup3rsecret@127.0.0.1:5432/korestra".into()),
        ..Default::default()
    });

    let (status, body) = send(&state, "GET", "/api/v1/maintenance/status", None).await;
    assert_eq!(status, StatusCode::OK, "status readable: {body}");

    // Configured-ness is reported; the URL is not.
    assert_eq!(body["ledger_configured"], json!(true));
    let serialized = body.to_string();
    assert!(
        !serialized.contains("sup3rsecret") && !serialized.contains("postgres://"),
        "the maintenance status must never echo the database URL: {serialized}"
    );

    // Honest about having no backups yet: the acceptance criterion is about
    // recovery being POSSIBLE, so "no backups" must be visible, not implied.
    assert_eq!(body["backups"], json!([]));
    assert!(body["service"]["manager"].is_string());
    assert!(
        body["restore_note"]
            .as_str()
            .is_some_and(|n| n.contains("stopped")),
        "the UI must be told restore requires the service stopped: {body}"
    );
}

#[tokio::test]
async fn status_is_honest_when_nothing_is_configured() {
    // Negative case: a fresh install with no database. Reporting readiness
    // here must not imply a recoverable state exists.
    let state = test_state(MaintenanceConfig::default());
    let (status, body) = send(&state, "GET", "/api/v1/maintenance/status", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["ledger_configured"], json!(false));
    assert_eq!(body["schema_version"], json!(0));
    assert_eq!(body["backup_root"], Value::Null);

    // And a backup attempt must refuse rather than write an empty archive
    // that would look like a valid recovery point.
    let (status, body) = send(&state, "POST", "/api/v1/maintenance/backup", None).await;
    assert_eq!(
        status,
        StatusCode::SERVICE_UNAVAILABLE,
        "backup with no ledger must refuse: {body}"
    );
    assert_eq!(body["error"], "maintenance_unavailable");
}

#[tokio::test]
async fn archive_names_cannot_escape_the_backup_directory() {
    // Negative case: a crafted archive name. The local service must not be
    // usable as a file-read oracle for arbitrary paths.
    let data_dir = tmp_dir("traversal");
    let state = test_state(MaintenanceConfig {
        data_dir: Some(data_dir.clone()),
        database_url: Some("postgres://localhost/x".into()),
        ..Default::default()
    });

    for bad in ["../../../../etc/passwd", "/etc/passwd", "../outside"] {
        let (status, body) = send(
            &state,
            "POST",
            "/api/v1/maintenance/backups/verify",
            Some(json!({"archive": bad})),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::BAD_REQUEST,
            "{bad} must be refused: {body}"
        );
        assert_eq!(body["error"], "invalid_request");
    }

    // An unknown (but well-formed) name is a verification FAILURE, not a
    // crash, and must say the archive is unusable.
    let (status, body) = send(
        &state,
        "POST",
        "/api/v1/maintenance/backups/verify",
        Some(json!({"archive": "korestra-backup-does-not-exist"})),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["verified"], json!(false));
    assert!(body["problem"].as_str().is_some_and(|p| !p.is_empty()));
}

#[tokio::test]
async fn service_preview_returns_a_unit_with_no_credential_in_it() {
    let data_dir = tmp_dir("preview");
    let state = test_state(MaintenanceConfig {
        data_dir: Some(data_dir.clone()),
        database_url: Some("postgres://korestra:hunter2@127.0.0.1:5432/korestra".into()),
        port: Some(39247),
    });
    let (status, body) = send(&state, "POST", "/api/v1/maintenance/service/preview", None).await;
    assert_eq!(status, StatusCode::OK, "preview: {body}");
    let serialized = body.to_string();
    assert!(
        !serialized.contains("hunter2"),
        "a previewed unit must not contain the password: {serialized}"
    );
    // Preview only: it must state that nothing was installed.
    assert!(
        body["note"].as_str().is_some_and(|n| n.contains("preview")),
        "{body}"
    );
    // The unit starts Korestra where it runs now: a preview said `--port 8787`
    // while the server ran on another port.
    let unit = body["unit_text"].as_str().unwrap_or_default();
    if body["supported"] == true {
        assert!(unit.contains("--port 39247"), "{unit}");
        assert!(!unit.contains("8787"), "{unit}");
    }
    assert_eq!(
        body["install_command"],
        "korestra service install --port 39247"
    );
}

#[tokio::test]
async fn maintenance_routes_exist_on_the_guarded_local_router() {
    // A route registered only on the unguarded router passes unit tests and
    // 404s in the real service.
    let data_dir = tmp_dir("guarded");
    let state = test_state(MaintenanceConfig {
        data_dir: Some(data_dir.clone()),
        database_url: None,
        ..Default::default()
    });
    state.sessions.issue_nonce("n-maint".into());
    let session = state.sessions.exchange_nonce("n-maint").unwrap();

    for (method, uri, body) in [
        ("GET", "/api/v1/maintenance/status", None),
        ("POST", "/api/v1/maintenance/backup", None),
        (
            "POST",
            "/api/v1/maintenance/backups/verify",
            Some(json!({"archive": "x"})),
        ),
        ("POST", "/api/v1/maintenance/service/preview", None),
    ] {
        let req = Request::builder()
            .method(method)
            .uri(uri)
            .header("host", format!("127.0.0.1:{PORT}"))
            .header("origin", format!("http://127.0.0.1:{PORT}"))
            .header("x-korestra-session", &session)
            .header("content-type", "application/json")
            .body(match &body {
                Some(b) => Body::from(b.to_string()),
                None => Body::empty(),
            })
            .unwrap();
        let resp = local_router(state.clone(), PORT)
            .oneshot(req)
            .await
            .unwrap();
        assert_ne!(
            resp.status(),
            StatusCode::NOT_FOUND,
            "{method} {uri} must be registered on the guarded local router"
        );
    }
}

#[tokio::test]
async fn an_unreadable_archive_is_listed_rather_than_silently_skipped() {
    // A directory that looks like an archive but has no manifest must appear
    // as unreadable. Omitting it would read as "no backups", which is the
    // opposite of the truth an operator needs before an upgrade.
    let data_dir = tmp_dir("unreadable");
    let backups = data_dir.join("backups");
    std::fs::create_dir_all(backups.join("korestra-backup-broken")).unwrap();
    let state = test_state(MaintenanceConfig {
        data_dir: Some(data_dir.clone()),
        database_url: Some("postgres://localhost/x".into()),
        ..Default::default()
    });

    let (status, body) = send(&state, "GET", "/api/v1/maintenance/status", None).await;
    assert_eq!(status, StatusCode::OK);
    let listed = body["backups"].as_array().unwrap();
    assert_eq!(listed.len(), 1, "the broken archive must be listed: {body}");
    assert_eq!(listed[0]["name"], "korestra-backup-broken");
    assert_eq!(listed[0]["readable"], json!(false));
    assert!(listed[0]["problem"].as_str().is_some_and(|p| !p.is_empty()));
}
