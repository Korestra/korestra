// SPDX-License-Identifier: Apache-2.0
//! The first start of a team installation: nobody has an account, and
//! nothing about the administrator comes from the environment. The server
//! makes a one-use setup code; the setup screen makes the administrator with
//! it, names the organization, and signs them in. Then the first project is
//! set up in the app.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use tower::ServiceExt;

use korestra_api::platform::{open_platform_with, platform_router, PlatformConfig, ServerParts};

#[path = "../../korestra-storage/tests/pg_retrieval_harness.rs"]
mod harness;
use harness::TempPostgres;

const PUBLIC: &str = "https://memory.example.test";

async fn call(
    app: &axum::Router,
    method: &str,
    uri: &str,
    session: Option<&str>,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut b = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json")
        .header("origin", PUBLIC);
    if let Some(s) = session {
        b = b.header("x-korestra-session", s);
    }
    let req = b
        .body(match &body {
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
async fn the_first_administrator_and_project_are_made_in_the_app() {
    korestra_api::connections::use_memory_secrets();
    // Variables an earlier version read: never the administrator now.
    std::env::set_var("KORESTRA_ADMIN_EMAIL", "env-admin@korestra.test");
    std::env::set_var("KORESTRA_ADMIN_PASSWORD", "correct horse battery staple");
    std::env::set_var("KORESTRA_ORG_NAME", "From the environment");
    let pg = TempPostgres::start().await.expect("postgres");
    let data = std::env::temp_dir().join(format!("korestra-setup-{}", uuid::Uuid::new_v4()));
    let config = PlatformConfig::from_env(data.clone(), Some(PUBLIC.into()), 12).unwrap();
    assert!(config.admin_email.is_none() && config.admin_password.is_none());
    let config = PlatformConfig {
        object_master_key: "0123456789abcdef0123456789abcdef-object-key".into(),
        ..config
    };
    let platform = open_platform_with(Some(pg.url()), None, config, ServerParts::standard())
        .await
        .expect("the server starts on an empty database");
    let app = platform_router(platform.clone(), None);
    for v in [
        "KORESTRA_ADMIN_EMAIL",
        "KORESTRA_ADMIN_PASSWORD",
        "KORESTRA_ORG_NAME",
    ] {
        std::env::remove_var(v);
    }

    // Nobody has an account: the sign-in page shows the setup screen.
    let (_, cfg) = call(&app, "GET", "/api/v1/auth/config", None, None).await;
    assert_eq!(cfg["setup_required"], true, "{cfg}");
    let (status, _) = call(
        &app,
        "POST",
        "/api/v1/auth/login",
        None,
        Some(
            json!({"email": "env-admin@korestra.test", "password": "correct horse battery staple"}),
        ),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::UNAUTHORIZED,
        "no account from the environment"
    );

    // The code the server printed when it started; a wrong one is refused.
    let code = platform
        .announce_setup()
        .await
        .unwrap()
        .expect("a setup code");
    assert_eq!(
        platform.announce_setup().await.unwrap().as_deref(),
        Some(code.as_str()),
        "one code until it is used"
    );
    let setup = |code: &str| {
        json!({
            "setup_code": code,
            "email": "owner@korestra.test",
            "password": "correct horse battery staple",
            "name": "Owner",
            "org_name": "Acme",
        })
    };
    let (status, body) = call(
        &app,
        "POST",
        "/api/v1/auth/setup",
        None,
        Some(setup("WRONG-CODE-0000")),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["error"], "wrong_setup_code", "{body}");
    let (status, body) = call(
        &app,
        "POST",
        "/api/v1/auth/setup",
        None,
        Some(json!({"setup_code": code, "email": "owner@korestra.test", "password": "short"})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");

    // Any case, with or without the dashes.
    let given = code.to_lowercase().replace('-', "");
    let (status, me) = call(
        &app,
        "POST",
        "/api/v1/auth/setup",
        None,
        Some(setup(&given)),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{me}");
    assert_eq!(me["account"]["platform_admin"], true, "{me}");
    assert_eq!(me["role"], "owner", "{me}");
    assert_eq!(me["current_org"]["name"], "Acme", "{me}");
    let session = me["session"].as_str().unwrap().to_string();
    let named: String = sqlx::query_scalar("SELECT name FROM tenants WHERE shared_enabled")
        .fetch_one(&pg.pool)
        .await
        .unwrap();
    assert_eq!(named, "Acme", "one organization, named on the setup screen");

    // Done once: the code stops working and the screen is gone.
    let (status, body) = call(&app, "POST", "/api/v1/auth/setup", None, Some(setup(&code))).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(platform.announce_setup().await.unwrap(), None);
    let (_, cfg) = call(&app, "GET", "/api/v1/auth/config", None, None).await;
    assert_eq!(cfg["setup_required"], false, "{cfg}");
    let (status, _) = call(
        &app,
        "POST",
        "/api/v1/auth/login",
        None,
        Some(json!({"email": "owner@korestra.test", "password": "correct horse battery staple"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // The first project, set up in the app by the administrator.
    let (status, project) = call(
        &app,
        "PUT",
        "/api/v1/project",
        Some(&session),
        Some(json!({"name": "Order desk", "description": "Orders and refunds", "links": []})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{project}");
    let (status, seen) = call(&app, "GET", "/api/v1/project", Some(&session), None).await;
    assert_eq!(status, StatusCode::OK, "{seen}");
    assert_eq!(seen["name"], "Order desk", "{seen}");

    // The sign-in apps are the administrator's, set in the app.
    let (status, apps) = call(
        &app,
        "GET",
        "/api/v1/platform/sign-in-apps",
        Some(&session),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{apps}");
    assert!(apps["apps"][0]["client_id"].is_null(), "{apps}");
    let (status, _) = call(
        &app,
        "PUT",
        "/api/v1/platform/sign-in-apps/github",
        Some(&session),
        Some(json!({"client_id": "Iv1.abc", "client_secret": "s3cret-never-shown"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (_, apps) = call(
        &app,
        "GET",
        "/api/v1/platform/sign-in-apps",
        Some(&session),
        None,
    )
    .await;
    assert_eq!(apps["apps"][0]["client_id"], "Iv1.abc", "{apps}");
    assert_eq!(apps["apps"][0]["secret_set"], true, "{apps}");
    assert!(!apps.to_string().contains("s3cret-never-shown"));
    assert_eq!(
        korestra_api::connector_oauth::app("github", None).map(|a| a.from),
        Some("administrator")
    );

    platform.close().await;
    let _ = std::fs::remove_dir_all(&data);
}
