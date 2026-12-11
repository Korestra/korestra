// SPDX-License-Identifier: Apache-2.0
//! The install's connector logins, local mode.
//!
//! * a token set here is used, and says it came from Korestra;
//! * it is never in the database in the clear, never in a response;
//! * Atlassian is one connector (site, email, token) — no Jira/Confluence
//!   split;
//! * a malformed value is refused with the reason;
//! * every connector of the catalog is listed, Google's included.

use axum::http::StatusCode;
use serde_json::json;

#[path = "../../korestra-storage/tests/pg_retrieval_harness.rs"]
mod harness;
#[path = "support/loop_world.rs"]
mod loop_world;
use loop_world::World;

#[tokio::test]
async fn a_token_set_in_korestra_is_used_kept_out_of_the_database_and_never_echoed() {
    korestra_api::connections::use_memory_secrets();
    let w = World::new("connections").await;

    let (status, body) = w
        .call(
            "PUT",
            "/api/v1/connectors/github",
            Some(json!({"values": {"GITHUB_TOKEN": "ghp_TESTSECRET123"}})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(!body.to_string().contains("TESTSECRET"), "{body}");

    let (status, body) = w
        .call(
            "PUT",
            "/api/v1/connectors/atlassian",
            Some(json!({"values": {"ATLASSIAN_SITE": "acme.atlassian.net",
                "ATLASSIAN_EMAIL": "me@acme.test", "ATLASSIAN_TOKEN": "ATATT-TESTSECRET"}})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let (status, body) = w
        .call(
            "PUT",
            "/api/v1/connectors/slack",
            Some(json!({"values": {"SLACK_USER_TOKEN": "not-a-slack-token"}})),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body["error"].as_str().unwrap().contains("xoxp-"));

    let (status, body) = w
        .call(
            "PUT",
            "/api/v1/connectors/jira",
            Some(json!({"values": {"ATLASSIAN_TOKEN": "x"}})),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(
        body["error"].as_str().unwrap().contains("atlassian"),
        "Jira is part of the Atlassian connector: {body}"
    );

    let (status, body) = w
        .call(
            "PUT",
            "/api/v1/connectors/google_drive",
            Some(json!({"values": {"GOOGLE_DRIVE_SERVICE_ACCOUNT": "{\"type\": \"user\"}"}})),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(
        body["error"].as_str().unwrap().contains("service account"),
        "{body}"
    );

    let (status, list) = w.call("GET", "/api/v1/connectors", None).await;
    assert_eq!(status, StatusCode::OK);
    let ids: Vec<&str> = list["connectors"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["id"].as_str().unwrap())
        .collect();
    assert_eq!(
        ids,
        vec![
            "github",
            "atlassian",
            "slack",
            "google_drive",
            "google_chat"
        ]
    );
    assert!(!list.to_string().contains("TESTSECRET"));
    let atlassian = &list["connectors"][1];
    assert_eq!(atlassian["name"], "Atlassian (Jira and Confluence)");
    assert_eq!(atlassian["login"]["connected"], true);
    assert_eq!(atlassian["login"]["how"], "token");
    assert_eq!(atlassian["login"]["site"], "https://acme.atlassian.net");
    let github_token = &list["connectors"][0]["fields"][0];
    assert_eq!(github_token["set"], true);
    assert_eq!(github_token["value"], korestra_api::settings::MASK);
    assert!(
        list["connectors"][0]["sign_in"]["callback_path"]
            .as_str()
            .unwrap()
            .ends_with("/connectors/github/oauth/callback"),
        "{list}"
    );
    // No official MCP server or "built-in" choice is offered any more.
    assert!(!list.to_string().contains("official"), "{list}");

    // The row names the secrets; it never holds them.
    let stored: Vec<(String, Vec<String>)> = sqlx::query_as(
        "SELECT settings::text, secrets FROM connections WHERE tenant_id = $1 ORDER BY provider",
    )
    .bind(w.tenant.as_uuid())
    .fetch_all(&w.pg.pool)
    .await
    .unwrap();
    assert_eq!(stored.len(), 2);
    for (settings, secrets) in &stored {
        assert!(!settings.contains("TESTSECRET"), "{settings}");
        assert_eq!(secrets, &vec!["token".to_string()]);
    }

    // The connectors resolve the Korestra-set values.
    let r = korestra_api::connections::load(&w.pg.pool, *w.tenant.as_uuid())
        .await
        .unwrap();
    // Compared, never printed: a failure message must not carry a credential
    // (the shell may export the owner's real ones).
    assert!(
        r.github().as_deref() == Some("ghp_TESTSECRET123"),
        "the token set in {product_name} wins",
        product_name = korestra_domain::PRODUCT
    );
    match r.atlassian() {
        Some(korestra_api::connections::AtlassianAccess::Basic { site, email, token }) => assert!(
            site == "https://acme.atlassian.net"
                && email == "me@acme.test"
                && token == "ATATT-TESTSECRET",
            "the Atlassian login set in {product_name} is what the connectors get",
            product_name = korestra_domain::PRODUCT
        ),
        other => panic!("expected the API token: {other:?}"),
    }

    // Disconnecting forgets the Korestra-set token.
    let (status, body) = w.call("DELETE", "/api/v1/connectors/github", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let r = korestra_api::connections::load(&w.pg.pool, *w.tenant.as_uuid())
        .await
        .unwrap();
    assert!(
        r.github_token
            .as_ref()
            .is_none_or(|t| t.origin != korestra_api::connections::Origin::Korestra),
        "the {product_name}-set token is gone",
        product_name = korestra_domain::PRODUCT
    );
    w.finish().await;
}
