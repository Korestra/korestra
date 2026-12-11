// SPDX-License-Identifier: Apache-2.0
//! A team installation built with nothing supplied: one organization, one
//! project, people sign in with a password. Whoever joins the organization is
//! a member of the project.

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

fn token_of(invite_url: &str) -> String {
    invite_url
        .split("#invite=")
        .nth(1)
        .expect("an invitation link carries its token in the fragment")
        .to_string()
}

#[tokio::test]
async fn whoever_joins_the_organization_is_a_member_of_its_project() {
    korestra_api::connections::use_memory_secrets();
    let pg = TempPostgres::start().await.expect("postgres");
    let data = std::env::temp_dir().join(format!("korestra-team-{}", uuid::Uuid::new_v4()));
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
    .expect("the server starts on an empty database");
    let app = platform_router(platform.clone(), None);

    // People sign in with a password; no other way is offered or routed.
    let (status, cfg) = call(&app, "GET", "/api/v1/auth/config", None, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        cfg,
        json!({"mode": "shared", "self_signup": false, "min_password_chars": 10,
               "setup_required": false, "program": "korestra"}),
        "password sign-in and nothing else"
    );
    let (status, admin) = call(
        &app,
        "POST",
        "/api/v1/auth/login",
        None,
        Some(json!({"email": "admin@korestra.test", "password": "correct horse battery staple"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{admin}");
    let admin_session = admin["session"].as_str().unwrap().to_string();
    let admin_s = Some(admin_session.as_str());

    // Someone invited before the project exists.
    let (status, early) = call(
        &app,
        "POST",
        "/api/v1/org/invites",
        admin_s,
        Some(json!({"email": "early@korestra.test"})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{early}");
    let (status, early) = call(
        &app,
        "POST",
        &format!(
            "/api/v1/auth/invite/{}/accept",
            token_of(early["invite_url"].as_str().unwrap())
        ),
        None,
        Some(json!({"email": "early@korestra.test", "password": "a long enough password", "name": "Early"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{early}");
    let early_session = early["session"].as_str().unwrap().to_string();

    // No project yet; there is no list to ask for and nothing to switch to.
    let (status, body) = call(&app, "GET", "/api/v1/project", admin_s, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    let (status, _) = call(&app, "GET", "/api/v1/projects", admin_s, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // A member does not set the project up; the administrator does.
    let (status, body) = call(
        &app,
        "PUT",
        "/api/v1/project",
        Some(&early_session),
        Some(json!({"name": "Payments"})),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let (status, project) = call(
        &app,
        "PUT",
        "/api/v1/project",
        admin_s,
        Some(json!({"name": "Payments", "description": "Card payments."})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{project}");
    let id = project["id"].as_str().unwrap().to_string();

    // Whoever was already a member reads it now.
    let (status, seen) = call(&app, "GET", "/api/v1/project", Some(&early_session), None).await;
    assert_eq!(status, StatusCode::OK, "{seen}");
    assert_eq!(seen["id"], id.as_str());

    // Someone invited afterwards reads it from the moment they join, and may
    // not change it.
    let (status, late) = call(
        &app,
        "POST",
        "/api/v1/org/invites",
        admin_s,
        Some(json!({"email": "late@korestra.test"})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{late}");
    let (status, late) = call(
        &app,
        "POST",
        &format!(
            "/api/v1/auth/invite/{}/accept",
            token_of(late["invite_url"].as_str().unwrap())
        ),
        None,
        Some(json!({"email": "late@korestra.test", "password": "another long password", "name": "Late"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{late}");
    let late_session = late["session"].as_str().unwrap().to_string();
    let (status, seen) = call(&app, "GET", "/api/v1/project", Some(&late_session), None).await;
    assert_eq!(status, StatusCode::OK, "{seen}");
    assert_eq!(seen["id"], id.as_str());
    // The read says what each person may do in it: a reader reads and
    // administers nothing; the administrator administers it.
    assert_eq!(seen["access"]["read"], true, "{seen}");
    assert_eq!(seen["access"]["manage"], false, "{seen}");
    let (_, mine) = call(&app, "GET", "/api/v1/project", admin_s, None).await;
    assert_eq!(mine["access"]["manage"], true, "{mine}");
    let (status, body) = call(
        &app,
        "PUT",
        "/api/v1/project",
        Some(&late_session),
        Some(json!({"name": "Renamed by a reader"})),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");

    // An invitation that names a role on the project gives that role.
    let (status, reviewer) = call(
        &app,
        "POST",
        "/api/v1/org/invites",
        admin_s,
        Some(
            json!({"email": "reviewer@korestra.test", "project_id": id, "project_role": "reviewer"}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{reviewer}");
    let (status, reviewer) = call(
        &app,
        "POST",
        &format!(
            "/api/v1/auth/invite/{}/accept",
            token_of(reviewer["invite_url"].as_str().unwrap())
        ),
        None,
        Some(json!({"email": "reviewer@korestra.test", "password": "a third long password", "name": "Reviewer"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{reviewer}");
    let role: String = sqlx::query_scalar(
        "SELECT pm.role FROM project_memberships pm
           JOIN principals p ON p.tenant_id = pm.tenant_id AND p.id = pm.principal_id
          WHERE p.email = 'reviewer@korestra.test'",
    )
    .fetch_one(&pg.pool)
    .await
    .unwrap();
    assert_eq!(role, "reviewer");
    let roles: Vec<(String, String)> = sqlx::query_as(
        "SELECT p.email, pm.role FROM project_memberships pm
           JOIN principals p ON p.tenant_id = pm.tenant_id AND p.id = pm.principal_id
          ORDER BY p.email",
    )
    .fetch_all(&pg.pool)
    .await
    .unwrap();
    assert_eq!(
        roles,
        vec![
            (
                "admin@korestra.test".to_string(),
                "project_admin".to_string()
            ),
            ("early@korestra.test".to_string(), "reader".to_string()),
            ("late@korestra.test".to_string(), "reader".to_string()),
            ("reviewer@korestra.test".to_string(), "reviewer".to_string()),
        ]
    );

    // Its scheduled work is the one organization's.
    let tenants = platform.tenants().list(&platform).await.unwrap();
    assert_eq!(tenants.len(), 1);

    // An Admin cannot promote themselves or anyone else to Owner, nor demote or
    // remove an Owner, and the sole Owner cannot demote themselves.
    let (owner_id, early_id): (uuid::Uuid, uuid::Uuid) = (
        sqlx::query_scalar("SELECT id FROM principals WHERE email = 'admin@korestra.test'")
            .fetch_one(&pg.pool)
            .await
            .unwrap(),
        sqlx::query_scalar("SELECT id FROM principals WHERE email = 'early@korestra.test'")
            .fetch_one(&pg.pool)
            .await
            .unwrap(),
    );
    // Owner promotes Early to Admin.
    let (status, body) = call(
        &app,
        "POST",
        &format!("/api/v1/admin/members/{early_id}"),
        admin_s,
        Some(json!({"role": "admin"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // Admin cannot promote themselves to Owner via /admin/members/{id} or PATCH /org/members/{id}.
    for (method, path) in [
        ("POST", format!("/api/v1/admin/members/{early_id}")),
        ("PATCH", format!("/api/v1/org/members/{early_id}")),
    ] {
        let (status, body) = call(
            &app,
            method,
            &path,
            Some(&early_session),
            Some(json!({"role": "owner"})),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{method} {path}: {body}");
        assert_eq!(body["error"], "owner_only", "{method} {path}: {body}");
    }
    // Admin cannot demote or deprovision the Owner.
    let (status, body) = call(
        &app,
        "POST",
        &format!("/api/v1/admin/members/{owner_id}"),
        Some(&early_session),
        Some(json!({"role": "member"})),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["error"], "owner_only", "{body}");
    let (status, body) = call(
        &app,
        "POST",
        &format!("/api/v1/admin/members/{owner_id}/deprovision"),
        Some(&early_session),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["error"], "owner_only", "{body}");
    // Sole Owner cannot demote themselves.
    let (status, body) = call(
        &app,
        "POST",
        &format!("/api/v1/admin/members/{owner_id}"),
        admin_s,
        Some(json!({"role": "admin"})),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"], "last_owner", "{body}");

    platform.close().await;
    let _ = std::fs::remove_dir_all(&data);
}
