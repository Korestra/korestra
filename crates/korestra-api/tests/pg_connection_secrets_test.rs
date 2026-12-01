// SPDX-License-Identifier: Apache-2.0
//! Connection credentials live in the database, sealed — never the OS
//! keychain: "Why we are
//! storing credentials in system's credentials store? This should be in
//! database only. Because system is asking for password in terminal whenever
//! user opens the credentials screen in UI."

use axum::http::StatusCode;
use serde_json::json;

#[path = "../../korestra-storage/tests/pg_retrieval_harness.rs"]
mod harness;
#[path = "support/loop_world.rs"]
mod loop_world;
use loop_world::World;

async fn rows(w: &World) -> Vec<(String, String)> {
    sqlx::query_as(
        "SELECT provider, field FROM connection_secrets WHERE tenant_id = $1 ORDER BY 1, 2",
    )
    .bind(w.tenant.as_uuid())
    .fetch_all(&w.pg.pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn a_token_set_in_korestra_is_kept_sealed_in_the_database() {
    korestra_api::connections::use_memory_secrets();
    let w = World::new("sealed").await;
    let (status, body) = w
        .call(
            "PUT",
            "/api/v1/connectors/github",
            Some(json!({"values": {"GITHUB_TOKEN": "ghp_SEALEDSECRET123"}})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // In the database, sealed: the row is there and the value is not.
    assert_eq!(rows(&w).await, vec![("github".into(), "token".into())]);
    let plain: bool = sqlx::query_scalar(
        "SELECT position(convert_to('SEALEDSECRET', 'UTF8') in sealed) > 0
           FROM connection_secrets WHERE tenant_id = $1",
    )
    .bind(w.tenant.as_uuid())
    .fetch_one(&w.pg.pool)
    .await
    .unwrap();
    assert!(!plain, "the value is not readable in the database");
    let r = korestra_api::connections::load(&w.pg.pool, *w.tenant.as_uuid())
        .await
        .unwrap();
    assert!(
        r.github().as_deref() == Some("ghp_SEALEDSECRET123"),
        "opened for the connectors"
    );

    // Copied into another row it does not open: the tenant, provider and
    // field are sealed with it.
    sqlx::query(
        "INSERT INTO connection_secrets (tenant_id, provider, field, sealed, updated_at)
         SELECT tenant_id, 'atlassian', 'token', sealed, NOW() FROM connection_secrets
          WHERE tenant_id = $1 AND provider = 'github'",
    )
    .bind(w.tenant.as_uuid())
    .execute(&w.pg.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO connections (tenant_id, provider, via, settings, secrets, updated_at)
         VALUES ($1, 'atlassian', 'official', '{}', ARRAY['token'], NOW())",
    )
    .bind(w.tenant.as_uuid())
    .execute(&w.pg.pool)
    .await
    .unwrap();
    korestra_api::connections::invalidate(*w.tenant.as_uuid());
    let r = korestra_api::connections::load(&w.pg.pool, *w.tenant.as_uuid())
        .await
        .unwrap();
    assert!(
        r.atlassian_token
            .as_ref()
            .is_none_or(|t| t.origin != korestra_api::connections::Origin::Korestra),
        "a moved value is not opened"
    );
    let (_, list) = w.call("GET", "/api/v1/connectors", None).await;
    let atlassian = list["connectors"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["id"] == "atlassian")
        .unwrap()
        .clone();
    assert_eq!(atlassian["missing"], json!(["token"]), "{atlassian}");
    let why = r
        .missing
        .get(&("atlassian".to_string(), "token".to_string()))
        .cloned()
        .unwrap_or_default();
    assert!(why.contains("cannot be opened"), "{why}");
    assert!(!list.to_string().contains("SEALEDSECRET"));

    // Removing the connection removes its sealed values.
    let (status, _) = w.call("DELETE", "/api/v1/connectors/github", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(rows(&w).await, vec![("atlassian".into(), "token".into())]);
    w.finish().await;
}

#[tokio::test]
async fn a_token_an_earlier_korestra_kept_in_the_keychain_is_named_not_read() {
    korestra_api::connections::use_memory_secrets();
    let w = World::new("legacy").await;
    // The row names a token; no sealed value: it was in the keychain.
    sqlx::query(
        "INSERT INTO connections (tenant_id, provider, via, settings, secrets, updated_at)
         VALUES ($1, 'github', 'official', '{}', ARRAY['token'], NOW())",
    )
    .bind(w.tenant.as_uuid())
    .execute(&w.pg.pool)
    .await
    .unwrap();
    let (status, list) = w.call("GET", "/api/v1/connectors", None).await;
    assert_eq!(status, StatusCode::OK, "{list}");
    let github = list["connectors"][0].clone();
    assert_eq!(github["fields"][0]["set"], false, "{github}");
    assert_eq!(github["missing"], json!(["token"]), "{github}");
    let r = korestra_api::connections::load(&w.pg.pool, *w.tenant.as_uuid())
        .await
        .unwrap();
    assert!(r.missing[&("github".to_string(), "token".to_string())]
        .contains("korestra connector import-keychain"));
    w.finish().await;
}

#[tokio::test]
async fn health_says_where_credentials_are_kept_without_touching_the_keychain() {
    korestra_api::connections::use_memory_secrets();
    let w = World::new("health").await;
    let (status, body) = w.call("GET", "/api/v1/health/dependencies", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body["dependencies"].get("keychain").is_none(), "{body}");
    assert_eq!(
        body["dependencies"]["credentials"]["kind"], "database-sealed",
        "{body}"
    );
    w.finish().await;
}
