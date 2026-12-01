// SPDX-License-Identifier: Apache-2.0
//! Sign in with a platform,
//! against a stand-in that answers as Atlassian documents its 3LO flow:
//!
//! * no OAuth app → the sign-in cannot start and says what is missing;
//! * the owner's own app → the browser goes to the authorize address with
//!   the client id, the audience, the read scopes, the loopback callback and
//!   a one-use state;
//! * the callback exchanges the code (JSON body, client secret), finds the
//!   site and its cloud id, seals the tokens, and Jira/Confluence are then
//!   reached through the REST gateway with the access token;
//! * a forged or reused state is refused;
//! * an expiring token is refreshed once, the rotated refresh token kept.

use std::sync::{Arc, Mutex};

use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{json, Value};

#[path = "../../korestra-storage/tests/pg_retrieval_harness.rs"]
mod harness;
#[path = "support/loop_world.rs"]
mod loop_world;
use loop_world::World;

#[derive(Default)]
struct Seen {
    exchanges: Vec<Value>,
}

#[tokio::test]
async fn sign_in_with_atlassian_reaches_jira_through_the_gateway_and_refreshes_once() {
    korestra_api::connections::use_memory_secrets();
    for k in [
        "ATLASSIAN_SITE",
        "ATLASSIAN_EMAIL",
        "ATLASSIAN_TOKEN",
        "KORESTRA_ATLASSIAN_CLIENT_ID",
    ] {
        std::env::remove_var(k);
    }
    let seen = Arc::new(Mutex::new(Seen::default()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let s2 = seen.clone();
    let app = Router::new()
        .route(
            "/oauth/token",
            post(move |Json(body): Json<Value>| {
                let seen = s2.clone();
                async move {
                    let n = {
                        let mut s = seen.lock().unwrap();
                        s.exchanges.push(body.clone());
                        s.exchanges.len()
                    };
                    Json(json!({"access_token": format!("atl-access-{n}"),
                        "refresh_token": format!("atl-refresh-{n}"),
                        "expires_in": if n == 1 { 60 } else { 3600 }}))
                }
            }),
        )
        .route(
            "/oauth/token/accessible-resources",
            get(|h: HeaderMap| async move {
                assert!(h["authorization"]
                    .to_str()
                    .unwrap()
                    .starts_with("Bearer atl-access"));
                Json(
                    json!([{"id": "cloud-1", "url": "https://acme.atlassian.net", "name": "acme",
                    "scopes": ["read:jira-work"]}]),
                )
            }),
        )
        .route(
            "/ex/jira/cloud-1/rest/api/3/myself",
            get(|h: HeaderMap| async move {
                let bearer = h["authorization"].to_str().unwrap().to_string();
                Json(json!({"displayName": format!("Ann ({bearer})")}))
            }),
        );
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    std::env::set_var(
        "KORESTRA_ATLASSIAN_TOKEN_URL",
        format!("{base}/oauth/token"),
    );
    std::env::set_var("KORESTRA_ATLASSIAN_API", &base);
    std::env::set_var("KORESTRA_ATLASSIAN_GATEWAY", format!("{base}/ex"));

    let w = World::new("signin").await;
    korestra_api::connections::register_pool(w.pg.pool.clone());
    let (status, body) = w
        .call(
            "POST",
            "/api/v1/connectors/atlassian/oauth/start",
            Some(json!({"origin": "http://127.0.0.1:8787"})),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"], "no_oauth_app");

    let (status, body) = w
        .call(
            "PUT",
            "/api/v1/connectors/apps/atlassian",
            Some(json!({"client_id": "atl-client", "client_secret": "atl-SECRET"})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (_, list) = w.call("GET", "/api/v1/connectors", None).await;
    assert!(!list.to_string().contains("atl-SECRET"));

    let (status, start_headers, start_bytes) = w
        .call_with_headers(
            "POST",
            "/api/v1/connectors/atlassian/oauth/start",
            Some(json!({"origin": "http://127.0.0.1:8787"})),
            &[],
        )
        .await;
    let body: Value = serde_json::from_slice(&start_bytes).unwrap();
    assert_eq!(status, StatusCode::OK, "{body}");
    let tx_cookie = start_headers
        .get(axum::http::header::SET_COOKIE)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.split(';').next())
        .expect("start must set an HttpOnly OAuth transaction cookie")
        .to_string();
    let url = reqwest::Url::parse(body["authorize_url"].as_str().unwrap()).unwrap();
    assert!(url
        .as_str()
        .starts_with("https://auth.atlassian.com/authorize?"));
    let q: std::collections::HashMap<String, String> = url.query_pairs().into_owned().collect();
    assert_eq!(q["client_id"], "atl-client");
    assert_eq!(q["audience"], "api.atlassian.com");
    assert_eq!(
        q["redirect_uri"],
        "http://127.0.0.1:8787/api/v1/connectors/atlassian/oauth/callback"
    );
    assert!(q["scope"].contains("read:jira-work") && q["scope"].contains("offline_access"));
    assert!(!q["scope"].contains("write"));
    let state = q["state"].clone();

    // Without the transaction cookie (e.g. login CSRF / hijacking), callback is refused
    // and does not consume the legitimate caller's state.
    let (_, _, missing_cookie_bytes) = w
        .call_with_headers(
            "GET",
            &format!("/api/v1/connectors/atlassian/oauth/callback?code=the-code&state={state}"),
            None,
            &[],
        )
        .await;
    let missing_cookie_page = String::from_utf8_lossy(&missing_cookie_bytes);
    assert!(
        missing_cookie_page.contains("same browser"),
        "{missing_cookie_page}"
    );

    // Wrong platform path is also refused.
    let (_, _, wrong_platform_bytes) = w
        .call_with_headers(
            "GET",
            &format!("/api/v1/connectors/github/oauth/callback?code=the-code&state={state}"),
            None,
            &[("cookie", &tx_cookie)],
        )
        .await;
    let wrong_platform_page = String::from_utf8_lossy(&wrong_platform_bytes);
    assert!(
        wrong_platform_page.contains("platform did not match"),
        "{wrong_platform_page}"
    );

    let (status, _, cb_bytes) = w
        .call_with_headers(
            "GET",
            &format!("/api/v1/connectors/atlassian/oauth/callback?code=the-code&state={state}"),
            None,
            &[("cookie", &tx_cookie)],
        )
        .await;
    let page = String::from_utf8_lossy(&cb_bytes).into_owned();
    assert_eq!(status, StatusCode::OK);
    assert!(page.contains("connected"), "{page}");
    let first = seen.lock().unwrap().exchanges[0].clone();
    assert_eq!(first["grant_type"], "authorization_code");
    assert_eq!(first["code"], "the-code");
    assert!(
        first["client_secret"] == "atl-SECRET",
        "the app's secret is sent"
    );

    // The state was one-use; a forged one is refused.
    for forged in [state.as_str(), "forged"] {
        let (_, page) = w
            .call_text(
                "GET",
                &format!("/api/v1/connectors/atlassian/oauth/callback?code=x&state={forged}"),
            )
            .await;
        assert!(page.contains("unknown or was already used"), "{page}");
    }

    // Sealed; the gateway is used with the access token.
    let sealed: bool = sqlx::query_scalar(
        "SELECT position(convert_to('atl-access', 'UTF8') in sealed) > 0
           FROM connection_secrets WHERE tenant_id = $1 AND field = 'oauth'",
    )
    .bind(w.tenant.as_uuid())
    .fetch_one(&w.pg.pool)
    .await
    .unwrap();
    assert!(!sealed, "the tokens are sealed");
    korestra_api::connections::invalidate(*w.tenant.as_uuid());
    let r = korestra_api::connections::load(&w.pg.pool, *w.tenant.as_uuid())
        .await
        .unwrap();
    assert!(matches!(
        r.atlassian(),
        Some(korestra_api::connections::AtlassianAccess::Bearer { ref cloud_id, .. }) if cloud_id == "cloud-1"
    ));
    assert_eq!(
        r.atlassian_site_url().as_deref(),
        Some("https://acme.atlassian.net")
    );

    // The first token lasts 60 s — within the refresh margin: Test refreshes
    // it once, then reads with the new one.
    let (status, t) = w
        .call("POST", "/api/v1/connectors/atlassian/test", None)
        .await;
    assert_eq!(status, StatusCode::OK, "{t}");
    assert_eq!(t["ok"], true, "{t}");
    assert!(
        t["said"].as_str().unwrap().contains("Bearer atl-access-2"),
        "{t}"
    );
    let exchanges = seen.lock().unwrap().exchanges.clone();
    assert_eq!(exchanges.len(), 2, "one refresh");
    assert_eq!(exchanges[1]["grant_type"], "refresh_token");
    assert_eq!(exchanges[1]["refresh_token"], "atl-refresh-1");
    korestra_api::connections::invalidate(*w.tenant.as_uuid());
    let r = korestra_api::connections::load(&w.pg.pool, *w.tenant.as_uuid())
        .await
        .unwrap();
    let kept = r.atlassian_oauth.unwrap();
    assert!(
        kept.refresh_token.as_deref() == Some("atl-refresh-2"),
        "the rotated token is kept"
    );

    // A second test does not refresh again.
    let (_, t) = w
        .call("POST", "/api/v1/connectors/atlassian/test", None)
        .await;
    assert_eq!(t["ok"], true, "{t}");
    assert_eq!(seen.lock().unwrap().exchanges.len(), 2);

    for k in [
        "KORESTRA_ATLASSIAN_TOKEN_URL",
        "KORESTRA_ATLASSIAN_API",
        "KORESTRA_ATLASSIAN_GATEWAY",
    ] {
        std::env::remove_var(k);
    }
    w.finish().await;
}
