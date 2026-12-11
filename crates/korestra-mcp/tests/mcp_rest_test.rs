// SPDX-License-Identifier: Apache-2.0
//! HTTP transport & OAuth refresh behavioral tests for `korestra-mcp`.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post};
use axum::{Form, Json, Router};
use chrono::{Duration, Utc};
use korestra_mcp::{
    HttpTransport, KorestraProvider, StoredAuth, TokenManager, TokenStoreFile, ToolProvider,
};
use serde::Deserialize;
use serde_json::{json, Value};

#[derive(Clone)]
struct FakeOAuthServer {
    refreshes: Arc<AtomicUsize>,
}

#[derive(Deserialize)]
struct RefreshForm {
    grant_type: String,
    refresh_token: String,
}

async fn healthz(headers: HeaderMap) -> (StatusCode, Json<Value>) {
    let auth = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if auth == "Bearer fresh-access-token" {
        (StatusCode::OK, Json(json!({"status": "ok"})))
    } else {
        (
            StatusCode::UNAUTHORIZED,
            Json(json!({"error": "unauthenticated"})),
        )
    }
}

async fn token_endpoint(
    State(st): State<FakeOAuthServer>,
    Form(form): Form<RefreshForm>,
) -> (StatusCode, Json<Value>) {
    if form.grant_type == "refresh_token" && form.refresh_token == "old-refresh-token" {
        st.refreshes.fetch_add(1, Ordering::SeqCst);
        (
            StatusCode::OK,
            Json(json!({
                "access_token": "fresh-access-token",
                "token_type": "Bearer",
                "expires_in": 3600,
                "refresh_token": "rotated-refresh-token",
                "scope": "mcp",
            })),
        )
    } else {
        (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "invalid_grant"})),
        )
    }
}

#[tokio::test]
async fn http_transport_refreshes_on_401_and_persists_rotated_refresh_token() {
    let refreshes = Arc::new(AtomicUsize::new(0));
    let app = Router::new()
        .route("/healthz", get(healthz))
        .route("/oauth/token", post(token_endpoint))
        .with_state(FakeOAuthServer {
            refreshes: refreshes.clone(),
        });

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://{addr}");
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let dir = std::env::temp_dir().join(format!(
        "korestra-mcp-refresh-test-{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    let token_file = dir.join("mcp-auth.json");
    let mut store = TokenStoreFile::default();
    store.put(StoredAuth {
        url: base_url.clone(),
        client_id: "c-test".into(),
        access_token: "stale-access-token".into(),
        refresh_token: "old-refresh-token".into(),
        // Not expired locally, so the first call gets 401 and triggers force_refresh!
        expires_at: Utc::now() + Duration::hours(1),
        scope: "mcp".into(),
        token_endpoint: format!("{base_url}/oauth/token"),
        revocation_endpoint: None,
    });
    store.save(&token_file).unwrap();

    let client = reqwest::Client::new();
    let tm =
        Arc::new(TokenManager::from_store(&base_url, token_file.clone(), client.clone()).unwrap());
    let transport = HttpTransport::new(&base_url, tm, client).unwrap();
    let provider = KorestraProvider::new(transport);

    let out = provider.korestra_health().await.unwrap();
    assert_eq!(out["service"]["status"], "ok");
    assert_eq!(refreshes.load(Ordering::SeqCst), 1);

    // Persisted file now holds the rotated refresh token and new access token.
    let reloaded = TokenStoreFile::load(&token_file).unwrap();
    let saved = reloaded.get(&base_url).unwrap();
    assert_eq!(saved.access_token, "fresh-access-token");
    assert_eq!(saved.refresh_token, "rotated-refresh-token");

    handle.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn token_manager_refuses_missing_token() {
    let dir = std::env::temp_dir().join(format!(
        "korestra-mcp-missing-test-{}",
        uuid::Uuid::new_v4()
    ));
    let token_file = dir.join("does-not-exist.json");
    let err = TokenManager::from_store(
        "https://korestra.example.com",
        token_file,
        reqwest::Client::new(),
    )
    .err()
    .expect("must refuse without token");
    assert!(err.contains("korestra-mcp login"));
}

#[test]
fn tool_kind_has_only_read_only_variant() {
    assert_eq!(std::mem::size_of::<korestra_mcp::ToolKind>(), 0);
}
