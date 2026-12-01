// SPDX-License-Identifier: Apache-2.0
//! Switching a project's Slack source to the owner's own token,
//! on a real ledger.

use korestra_domain::{ProjectId, TenantId};
use korestra_storage::ledger::apply_migrations;
use std::path::PathBuf;
use uuid::Uuid;

#[path = "pg_retrieval_harness.rs"]
mod harness;
use harness::TempPostgres;

fn migrations() -> PathBuf {
    korestra_storage::ledger::migrations_dir()
}

#[tokio::test]
async fn a_slack_source_switches_to_the_personal_token_and_rereads_everything() {
    let pg = TempPostgres::start().await.expect("postgres");
    apply_migrations(&pg.pool, &migrations()).await.unwrap();
    let tenant = TenantId::new();
    let project = ProjectId::new();
    sqlx::query(
        "INSERT INTO tenants (id,name,slug,mode,region,policy_version,created_at,updated_at)
         VALUES ($1,'T','t','local','local',1,NOW(),NOW())",
    )
    .bind(tenant.as_uuid())
    .execute(&pg.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO projects (tenant_id,id,name,slug,local_path,created_at,updated_at)
         VALUES ($1,$2,'P','p','/tmp/p',NOW(),NOW())",
    )
    .bind(tenant.as_uuid())
    .bind(project.as_uuid())
    .execute(&pg.pool)
    .await
    .unwrap();
    let new = |provider: &str, values: &[&str]| korestra_storage::sources::NewSource {
        provider: provider.into(),
        name: provider.into(),
        account: String::new(),
        config: korestra_storage::sources::build_config(
            provider,
            &values.iter().map(|v| v.to_string()).collect::<Vec<_>>(),
        )
        .unwrap(),
        interval_minutes: 60,
    };
    let slack =
        korestra_storage::sources::add_source(&pg.pool, tenant, project, &new("slack", &["C1"]))
            .await
            .unwrap();
    let github =
        korestra_storage::sources::add_source(&pg.pool, tenant, project, &new("github", &["o/r"]))
            .await
            .unwrap();
    for source in [slack, github] {
        sqlx::query(
            "INSERT INTO source_checkpoints (tenant_id,project_id,source_id,cursor,advanced_at)
             VALUES ($1,$2,$3,'{}',NOW())",
        )
        .bind(tenant.as_uuid())
        .bind(project.as_uuid())
        .bind(source)
        .execute(&pg.pool)
        .await
        .unwrap();
    }

    let n = korestra_storage::sources::set_slack_auth(&pg.pool, tenant, project, true, true, true)
        .await
        .unwrap();
    assert_eq!(n, 1, "only Slack sources change");

    let (config, credential, visibility): (serde_json::Value, Option<String>, String) =
        sqlx::query_as("SELECT config, credential_ref, visibility FROM sources WHERE id = $1")
            .bind(slack)
            .fetch_one(&pg.pool)
            .await
            .unwrap();
    assert_eq!(config["auth"], "user");
    assert_eq!(config["include_dms"], true);
    assert!(
        config.get("channels").is_none(),
        "every conversation, not one channel"
    );
    assert_eq!(credential.as_deref(), Some("env:SLACK_USER_TOKEN"));
    assert_eq!(visibility, "personal");

    let remaining: Vec<Uuid> = sqlx::query_scalar("SELECT source_id FROM source_checkpoints")
        .fetch_all(&pg.pool)
        .await
        .unwrap();
    assert_eq!(
        remaining,
        vec![github],
        "Slack re-reads in full; GitHub is untouched"
    );

    // And back to the bot: DMs off whatever was set before.
    korestra_storage::sources::set_slack_auth(&pg.pool, tenant, project, false, true, false)
        .await
        .unwrap();
    let config: serde_json::Value = sqlx::query_scalar("SELECT config FROM sources WHERE id = $1")
        .bind(slack)
        .fetch_one(&pg.pool)
        .await
        .unwrap();
    assert_eq!(config["auth"], "bot");
    assert_eq!(config["include_dms"], false);
    pg.pool.close().await;
}
