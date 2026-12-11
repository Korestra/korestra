// SPDX-License-Identifier: Apache-2.0
//! End-to-end PostgreSQL integration tests for:
//! - OAuth 2.1 Authorization Server (discovery, DCR, authorize + PKCE,
//!   rotating refresh tokens, reuse family revocation, token revocation)
//! - Streamable HTTP `/mcp` endpoint (401 + WWW-Authenticate challenge,
//!   authenticated JSON-RPC dispatch in shared and local modes)
//! - Reference-only search (`POST /api/v1/projects/{id}/references/search`
//!   and MCP `korestra_search_references`) isolated from memory search.

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use tower::ServiceExt;
use uuid::Uuid;

use korestra_api::platform::{open_platform_with, platform_router, PlatformConfig, ServerParts};
use korestra_mcp::pkce_s256;

#[path = "support/chat_fixture.rs"]
mod chat_fixture;
#[path = "../../korestra-storage/tests/pg_retrieval_harness.rs"]
mod harness;
use harness::TempPostgres;

const PUBLIC: &str = "https://memory.example.test";

async fn send(
    app: &axum::Router,
    req: Request<Body>,
) -> (StatusCode, axum::http::HeaderMap, String) {
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let headers = resp.headers().clone();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        headers,
        String::from_utf8_lossy(&bytes).into_owned(),
    )
}

fn extract_cookie(headers: &axum::http::HeaderMap, name: &str) -> Option<String> {
    for val in headers.get_all(header::SET_COOKIE) {
        let Ok(s) = val.to_str() else { continue };
        let first = s.split(';').next().unwrap_or("");
        if let Some(v) = first.strip_prefix(&format!("{name}=")) {
            return Some(v.to_string());
        }
    }
    None
}

fn extract_query_param(location: &str, key: &str) -> Option<String> {
    let url = reqwest::Url::parse(location).ok()?;
    url.query_pairs()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.into_owned())
}

fn url_encode_form(pairs: &[(&str, &str)]) -> String {
    let mut u = reqwest::Url::parse("http://localhost/").unwrap();
    {
        let mut qp = u.query_pairs_mut();
        for (k, v) in pairs {
            qp.append_pair(k, v);
        }
    }
    u.query().unwrap_or("").to_string()
}

#[tokio::test]
async fn shared_mode_oauth_flow_refresh_rotation_reuse_revocation_and_mcp_http() {
    korestra_api::connections::use_memory_secrets();
    let pg = TempPostgres::start().await.expect("postgres");
    let data = std::env::temp_dir().join(format!("korestra-mcp-oauth-shared-{}", Uuid::new_v4()));
    let platform = open_platform_with(
        Some(pg.url()),
        None,
        PlatformConfig {
            org_name: "Acme".into(),
            self_signup: false,
            admin_email: Some("admin@korestra.test".into()),
            admin_password: Some("correct horse battery staple".into()),
            public_url: PUBLIC.into(),
            allow_http: false,
            session_ttl_hours: 12,
            data_dir: data.clone(),
            object_master_key: "0123456789abcdef0123456789abcdef-object-key".into(),
        },
        ServerParts::standard(),
    )
    .await
    .expect("platform starts");
    let app = platform_router(platform.clone(), None);

    // 1. Discovery endpoints.
    let (st, _, prm_body) = send(
        &app,
        Request::builder()
            .method("GET")
            .uri("/.well-known/oauth-protected-resource")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let prm: Value = serde_json::from_str(&prm_body).unwrap();
    assert_eq!(prm["resource"], format!("{PUBLIC}/mcp"));
    assert_eq!(prm["authorization_servers"][0], PUBLIC);

    let (st, _, asm_body) = send(
        &app,
        Request::builder()
            .method("GET")
            .uri("/.well-known/oauth-authorization-server")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let asm: Value = serde_json::from_str(&asm_body).unwrap();
    assert_eq!(asm["token_endpoint"], format!("{PUBLIC}/oauth/token"));
    assert_eq!(asm["code_challenge_methods_supported"][0], "S256");

    // 1b. Path-suffixed RFC 9728 discovery + CORS preflight on /mcp.
    let (st, hdrs, _) = send(
        &app,
        Request::builder()
            .method("GET")
            .uri("/.well-known/oauth-protected-resource/mcp")
            .header("origin", "https://client.example")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(
        hdrs.get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
            .and_then(|v| v.to_str().ok()),
        Some("*")
    );

    let (st, hdrs, _) = send(
        &app,
        Request::builder()
            .method("OPTIONS")
            .uri("/mcp")
            .header("origin", "https://client.example")
            .header("access-control-request-method", "POST")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::NO_CONTENT);
    assert_eq!(
        hdrs.get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
            .and_then(|v| v.to_str().ok()),
        Some("*")
    );

    // 2. Unauthenticated POST /mcp (even with a foreign browser Origin) returns
    //    401 + WWW-Authenticate resource_metadata, never 403 cross_site_request.
    let (st, hdrs, _) = send(
        &app,
        Request::builder()
            .method("POST")
            .uri("/mcp")
            .header("origin", "https://client.example")
            .header("content-type", "application/json")
            .body(Body::from(
                json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}).to_string(),
            ))
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);
    let www_auth = hdrs
        .get(header::WWW_AUTHENTICATE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(
        www_auth.contains("resource_metadata=\"https://memory.example.test/.well-known/oauth-protected-resource\""),
        "WWW-Authenticate missing resource_metadata: {www_auth}"
    );

    // 3. Dynamic Client Registration (DCR) also succeeds with a foreign Origin.
    let redirect_uri = "http://127.0.0.1:43210/callback";
    let (st, _, reg_body) = send(
        &app,
        Request::builder()
            .method("POST")
            .uri("/oauth/register")
            .header("origin", "https://client.example")
            .header("content-type", "application/json")
            .body(Body::from(
                json!({
                    "client_name": "Test Coding Agent",
                    "redirect_uris": [redirect_uri],
                })
                .to_string(),
            ))
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED, "{reg_body}");
    let reg: Value = serde_json::from_str(&reg_body).unwrap();
    let client_id = reg["client_id"].as_str().unwrap().to_string();

    // 4. GET /oauth/authorize (renders sign-in form + sets CSRF cookie).
    let verifier = "test-pkce-verifier-with-sufficient-entropy-0123456789abcdef";
    let challenge = pkce_s256(verifier);
    let state_param = "state-xyz-123";
    let auth_qs = url_encode_form(&[
        ("response_type", "code"),
        ("client_id", &client_id),
        ("redirect_uri", redirect_uri),
        ("code_challenge", &challenge),
        ("code_challenge_method", "S256"),
        ("state", state_param),
        ("scope", "mcp"),
    ]);
    let (st, hdrs, html) = send(
        &app,
        Request::builder()
            .method("GET")
            .uri(format!("/oauth/authorize?{auth_qs}"))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{html}");
    assert!(html.contains("Test Coding Agent"));
    assert!(html.contains("type=\"password\""));
    let csp = hdrs
        .get(header::CONTENT_SECURITY_POLICY)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(
        !csp.contains("form-action"),
        "OAuth authorize CSP must not block redirect_uri with form-action: {csp}"
    );
    let csrf = extract_cookie(&hdrs, "korestra_oauth_csrf").expect("csrf cookie");

    // 5. POST /oauth/authorize (sign in & approve) -> 302 with code + state.
    let form_body = url_encode_form(&[
        ("action", "signin_approve"),
        ("csrf_token", &csrf),
        ("client_id", &client_id),
        ("redirect_uri", redirect_uri),
        ("code_challenge", &challenge),
        ("code_challenge_method", "S256"),
        ("state", state_param),
        ("scope", "mcp"),
        ("email", "admin@korestra.test"),
        ("password", "correct horse battery staple"),
    ]);
    let (st, hdrs, body) = send(
        &app,
        Request::builder()
            .method("POST")
            .uri("/oauth/authorize")
            .header("origin", PUBLIC)
            .header("content-type", "application/x-www-form-urlencoded")
            .header("cookie", format!("korestra_oauth_csrf={csrf}"))
            .body(Body::from(form_body))
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::SEE_OTHER, "{body}");
    let session_cookie_val = extract_cookie(&hdrs, "korestra_session").expect("session cookie");
    let location = hdrs
        .get(header::LOCATION)
        .and_then(|v| v.to_str().ok())
        .unwrap();
    assert_eq!(
        extract_query_param(location, "state").as_deref(),
        Some(state_param)
    );
    let code = extract_query_param(location, "code").expect("code in redirect");

    // 5b. Cookie-only POST /mcp is rejected (401): /mcp accepts Bearer tokens
    //     only so cross-origin browsers cannot perform ambient-cookie CSRF.
    let (st, _, _) = send(
        &app,
        Request::builder()
            .method("POST")
            .uri("/mcp")
            .header("origin", "https://evil.example")
            .header("cookie", format!("korestra_session={session_cookie_val}"))
            .header("content-type", "application/json")
            .body(Body::from(
                json!({"jsonrpc":"2.0","id":99,"method":"ping","params":{}}).to_string(),
            ))
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);

    // 6. Wrong PKCE verifier is refused.
    let bad_exchange = url_encode_form(&[
        ("grant_type", "authorization_code"),
        ("client_id", &client_id),
        ("redirect_uri", redirect_uri),
        ("code", &code),
        (
            "code_verifier",
            "wrong-pkce-verifier-with-sufficient-entropy-0123456789abcdef",
        ),
    ]);
    let (st, _, _) = send(
        &app,
        Request::builder()
            .method("POST")
            .uri("/oauth/token")
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from(bad_exchange))
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);

    // 7. Valid PKCE exchange returns access_token + refresh_token.
    let good_exchange = url_encode_form(&[
        ("grant_type", "authorization_code"),
        ("client_id", &client_id),
        ("redirect_uri", redirect_uri),
        ("code", &code),
        ("code_verifier", verifier),
    ]);
    let (st, _, tok_body) = send(
        &app,
        Request::builder()
            .method("POST")
            .uri("/oauth/token")
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from(good_exchange.clone()))
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{tok_body}");
    let tok1: Value = serde_json::from_str(&tok_body).unwrap();
    let access1 = tok1["access_token"].as_str().unwrap().to_string();
    let refresh1 = tok1["refresh_token"].as_str().unwrap().to_string();
    assert!(access1.starts_with("kmcp_at_"));
    assert!(refresh1.starts_with("kmcp_rt_"));

    // Replaying the same authorization code fails.
    let (st, _, _) = send(
        &app,
        Request::builder()
            .method("POST")
            .uri("/oauth/token")
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from(good_exchange))
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);

    // 8. Authenticated POST /mcp works: tools/list + korestra_list_projects.
    let (st, _, body) = send(
        &app,
        Request::builder()
            .method("POST")
            .uri("/mcp")
            .header("authorization", format!("Bearer {access1}"))
            .header("content-type", "application/json")
            .body(Body::from(
                json!({"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}).to_string(),
            ))
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{body}");
    let listed: Value = serde_json::from_str(&body).unwrap();
    let names: Vec<&str> = listed["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["name"].as_str())
        .collect();
    assert!(names.contains(&"korestra_search_memory"));
    assert!(names.contains(&"korestra_search_references"));
    assert!(names.contains(&"korestra_ask"));
    assert!(names.contains(&"korestra_run_agent"));
    assert!(names.contains(&"korestra_watch_session"));

    // Create the single project via PUT /api/v1/project using the Bearer token.
    let (st, _, proj_body) = send(
        &app,
        Request::builder()
            .method("PUT")
            .uri("/api/v1/project")
            .header("authorization", format!("Bearer {access1}"))
            .header("content-type", "application/json")
            .body(Body::from(
                json!({"name": "Alpha", "description": "Billing service"}).to_string(),
            ))
            .unwrap(),
    )
    .await;
    assert!(
        st == StatusCode::OK || st == StatusCode::CREATED,
        "unexpected status {st}: {proj_body}"
    );

    let (st, _, lp_body) = send(
        &app,
        Request::builder()
            .method("POST")
            .uri("/mcp")
            .header("authorization", format!("Bearer {access1}"))
            .header("content-type", "application/json")
            .body(Body::from(
                json!({
                    "jsonrpc": "2.0",
                    "id": 3,
                    "method": "tools/call",
                    "params": {"name": "korestra_list_projects", "arguments": {}}
                })
                .to_string(),
            ))
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{lp_body}");
    let lp: Value = serde_json::from_str(&lp_body).unwrap();
    assert_eq!(lp["result"]["isError"], false, "{lp}");
    let lp_text = lp["result"]["content"][0]["text"].as_str().unwrap();
    assert!(lp_text.contains("Alpha"), "{lp_text}");

    // 9. Refresh token rotation: new tokens work, old access token stops working.
    let refresh_req = url_encode_form(&[
        ("grant_type", "refresh_token"),
        ("client_id", &client_id),
        ("refresh_token", &refresh1),
    ]);
    let (st, _, tok2_body) = send(
        &app,
        Request::builder()
            .method("POST")
            .uri("/oauth/token")
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from(refresh_req.clone()))
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{tok2_body}");
    let tok2: Value = serde_json::from_str(&tok2_body).unwrap();
    let access2 = tok2["access_token"].as_str().unwrap().to_string();
    let refresh2 = tok2["refresh_token"].as_str().unwrap().to_string();
    assert_ne!(access1, access2);
    assert_ne!(refresh1, refresh2);

    // Old access token is now rejected.
    let (st, _, _) = send(
        &app,
        Request::builder()
            .method("POST")
            .uri("/mcp")
            .header("authorization", format!("Bearer {access1}"))
            .header("content-type", "application/json")
            .body(Body::from(
                json!({"jsonrpc":"2.0","id":4,"method":"ping","params":{}}).to_string(),
            ))
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);

    // New access token succeeds.
    let (st, _, _) = send(
        &app,
        Request::builder()
            .method("POST")
            .uri("/mcp")
            .header("authorization", format!("Bearer {access2}"))
            .header("content-type", "application/json")
            .body(Body::from(
                json!({"jsonrpc":"2.0","id":5,"method":"ping","params":{}}).to_string(),
            ))
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    // 10. Refresh token reuse detection: replaying refresh1 revokes the ENTIRE
    //     family, including access2!
    let (st, _, _) = send(
        &app,
        Request::builder()
            .method("POST")
            .uri("/oauth/token")
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from(refresh_req))
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);

    let (st, _, _) = send(
        &app,
        Request::builder()
            .method("POST")
            .uri("/mcp")
            .header("authorization", format!("Bearer {access2}"))
            .header("content-type", "application/json")
            .body(Body::from(
                json!({"jsonrpc":"2.0","id":6,"method":"ping","params":{}}).to_string(),
            ))
            .unwrap(),
    )
    .await;
    assert_eq!(
        st,
        StatusCode::UNAUTHORIZED,
        "refresh token reuse must revoke the active access token too"
    );

    platform.close().await;
    let _ = std::fs::remove_dir_all(&data);
}

#[tokio::test]
async fn local_mode_oauth_consent_and_reference_only_vs_memory_only_search() {
    let f = chat_fixture::fixture().await;
    let tenant = *f.ctx.tenant_id.as_uuid();
    let project = *f.project.as_uuid();

    // Seed two reference sources (github and jira) so we can verify
    // reference-only search AND provider filtering.
    let gh_source = Uuid::new_v4();
    let jira_source = Uuid::new_v4();
    for (sid, provider, name, item_ref, body) in [
        (
            gh_source,
            "github",
            "acme/payments",
            "github:pr:42",
            "GitHub PR #42 in acme/payments by Alice: retry backoff uses exponential jitter",
        ),
        (
            jira_source,
            "jira",
            "PAY",
            "jira:PAY-99",
            "Jira issue PAY-99 by Bob: exponential jitter rollout checklist",
        ),
    ] {
        sqlx::query(
            "INSERT INTO sources (tenant_id, project_id, id, provider, name, account, config,
                                  visibility, created_at, updated_at)
             VALUES ($1, $2, $3, $4, $5, '', '{}'::jsonb, 'shared', NOW(), NOW())",
        )
        .bind(tenant)
        .bind(project)
        .bind(sid)
        .bind(provider)
        .bind(name)
        .execute(&f.pg.pool)
        .await
        .unwrap();

        let rev_id = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO source_revisions (tenant_id, project_id, source_id, id, item_ref,
                                           content_hash, native_version, observed_timestamp,
                                           object_ref, created_at)
             VALUES ($1, $2, $3, $4, $5, $6, 'v1', NOW(), NULL, NOW())",
        )
        .bind(tenant)
        .bind(project)
        .bind(sid)
        .bind(rev_id)
        .bind(item_ref)
        .bind(format!("hash-{rev_id}"))
        .execute(&f.pg.pool)
        .await
        .unwrap();

        sqlx::query(
            "INSERT INTO reference_entries
               (tenant_id, project_id, revision_id, entry_no, source_id, item_ref,
                entry_kind, actor, occurred_at, observed_at, superseded, body, indexed_at)
             VALUES ($1, $2, $3, 1, $4, $5, 'content', 'tester', NOW(), NOW(), false, $6, NOW())",
        )
        .bind(tenant)
        .bind(project)
        .bind(rev_id)
        .bind(sid)
        .bind(item_ref)
        .bind(body)
        .execute(&f.pg.pool)
        .await
        .unwrap();
    }

    let app = korestra_api::local_router(f.state.clone(), 8787);
    let host = "127.0.0.1:8787";
    let origin = "http://127.0.0.1:8787";
    let redirect_uri = "http://127.0.0.1:51111/callback";
    let verifier = "local-mode-pkce-verifier-with-enough-entropy-0123456789abcdef";
    let challenge = pkce_s256(verifier);

    // Local /oauth/authorize must NOT render a password sign-in screen.
    let auth_qs = url_encode_form(&[
        ("response_type", "code"),
        ("client_id", "korestra-mcp-cli"),
        ("redirect_uri", redirect_uri),
        ("code_challenge", &challenge),
        ("code_challenge_method", "S256"),
        ("state", "local-state"),
    ]);
    let (st, hdrs, html) = send(
        &app,
        Request::builder()
            .method("GET")
            .uri(format!("/oauth/authorize?{auth_qs}"))
            .header("host", host)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{html}");
    assert!(
        !html.contains("type=\"password\""),
        "local mode must never show a password login screen"
    );
    let csrf = extract_cookie(&hdrs, "korestra_oauth_csrf").expect("csrf cookie");

    // Approve on loopback -> code -> token.
    let form = url_encode_form(&[
        ("action", "approve"),
        ("csrf_token", &csrf),
        ("client_id", "korestra-mcp-cli"),
        ("redirect_uri", redirect_uri),
        ("code_challenge", &challenge),
        ("code_challenge_method", "S256"),
        ("state", "local-state"),
        ("scope", "mcp"),
    ]);
    let (st, hdrs, _) = send(
        &app,
        Request::builder()
            .method("POST")
            .uri("/oauth/authorize")
            .header("host", host)
            .header("origin", origin)
            .header("content-type", "application/x-www-form-urlencoded")
            .header("cookie", format!("korestra_oauth_csrf={csrf}"))
            .body(Body::from(form))
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::SEE_OTHER);
    let code = extract_query_param(
        hdrs.get(header::LOCATION).unwrap().to_str().unwrap(),
        "code",
    )
    .expect("code");

    let exchange = url_encode_form(&[
        ("grant_type", "authorization_code"),
        ("client_id", "korestra-mcp-cli"),
        ("redirect_uri", redirect_uri),
        ("code", &code),
        ("code_verifier", verifier),
    ]);
    let (st, _, tok_body) = send(
        &app,
        Request::builder()
            .method("POST")
            .uri("/oauth/token")
            .header("host", host)
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from(exchange))
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{tok_body}");
    let tok: Value = serde_json::from_str(&tok_body).unwrap();
    let access = tok["access_token"].as_str().unwrap();

    // Call korestra_search_references via POST /mcp (filtered to github).
    let (st, _, ref_body) = send(
        &app,
        Request::builder()
            .method("POST")
            .uri("/mcp")
            .header("host", host)
            .header("authorization", format!("Bearer {access}"))
            .header("content-type", "application/json")
            .body(Body::from(
                json!({
                    "jsonrpc": "2.0",
                    "id": 10,
                    "method": "tools/call",
                    "params": {
                        "name": "korestra_search_references",
                        "arguments": {
                            "project_id": project.to_string(),
                            "query": "exponential jitter",
                            "provider": "github"
                        }
                    }
                })
                .to_string(),
            ))
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{ref_body}");
    let rpc: Value = serde_json::from_str(&ref_body).unwrap();
    assert_eq!(rpc["result"]["isError"], false, "{rpc}");
    let payload: Value =
        serde_json::from_str(rpc["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(payload["scope"], "references_only");
    let items = payload["results"]["items"].as_array().unwrap();
    assert_eq!(items.len(), 1, "{payload}");
    assert_eq!(items[0]["provider"], "github");
    assert_eq!(items[0]["item_ref"], "github:pr:42");

    // Memory-only search does NOT return those reference entries (no claims exist).
    let (st, _, mem_body) = send(
        &app,
        Request::builder()
            .method("POST")
            .uri("/mcp")
            .header("host", host)
            .header("authorization", format!("Bearer {access}"))
            .header("content-type", "application/json")
            .body(Body::from(
                json!({
                    "jsonrpc": "2.0",
                    "id": 11,
                    "method": "tools/call",
                    "params": {
                        "name": "korestra_search_memory",
                        "arguments": {
                            "project_id": project.to_string(),
                            "query": "exponential jitter"
                        }
                    }
                })
                .to_string(),
            ))
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{mem_body}");
    let rpc: Value = serde_json::from_str(&mem_body).unwrap();
    assert_eq!(rpc["result"]["isError"], false, "{rpc}");
    let payload: Value =
        serde_json::from_str(rpc["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(payload["scope"], "memory_only");
    assert_eq!(payload["results"]["items"].as_array().unwrap().len(), 0);

    // Revoke token -> immediate 401 on /mcp.
    let (st, _, _) = send(
        &app,
        Request::builder()
            .method("POST")
            .uri("/oauth/revoke")
            .header("host", host)
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from(url_encode_form(&[("token", access)])))
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    let (st, _, _) = send(
        &app,
        Request::builder()
            .method("POST")
            .uri("/mcp")
            .header("host", host)
            .header("authorization", format!("Bearer {access}"))
            .header("content-type", "application/json")
            .body(Body::from(
                json!({"jsonrpc":"2.0","id":12,"method":"ping","params":{}}).to_string(),
            ))
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);
}
