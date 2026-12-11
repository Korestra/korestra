// SPDX-License-Identifier: Apache-2.0
//! A project's values and its organization's, with no layer beyond them:
//! what a program built with [`StoredLayers`] reads.
//!
//! * where people sign in: outside a project nothing a project sets is read,
//!   never from the environment; inside, the project's values over the
//!   organization's model, each with the layer it came from; every member's
//!   turn reads with the project's logins, and those logins are never the
//!   asker's own;
//! * without sign-in: a project's own values over the environment;
//! * the catalog holds the crate's own settings only.
//!
//! Installing layers is process-wide, so this file is one test.

use std::path::PathBuf;
use std::sync::Arc;

use korestra_api::settings::{self, Holder, Layer, Scope, StoredLayers};
use korestra_domain::TenantId;
use korestra_storage::accounts;
use korestra_storage::ledger::apply_migrations;
use serde_json::json;
use uuid::Uuid;

#[path = "../../korestra-storage/tests/pg_retrieval_harness.rs"]
mod harness;
use harness::TempPostgres;

fn migrations_path() -> PathBuf {
    korestra_storage::ledger::migrations_dir()
}

async fn project(pool: &sqlx::PgPool, tenant: Uuid, name: &str) -> Uuid {
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO projects (tenant_id, id, name, slug, local_path, created_at, updated_at)
         VALUES ($1,$2,$3,$3,'/tmp/p',NOW(),NOW())",
    )
    .bind(tenant)
    .bind(id)
    .bind(name)
    .execute(pool)
    .await
    .unwrap();
    id
}

fn map(v: serde_json::Value) -> serde_json::Map<String, serde_json::Value> {
    v.as_object().unwrap().clone()
}

#[tokio::test]
async fn a_project_and_its_organization_answer_and_nothing_beyond_them() {
    korestra_api::connections::use_memory_secrets();
    let pg = TempPostgres::start().await.expect("postgres");
    apply_migrations(&pg.pool, &migrations_path())
        .await
        .unwrap();
    let pool = pg.pool.clone();

    // ---- where people sign in ------------------------------------------------
    settings::install(Arc::new(StoredLayers::team()));

    // The crate's own settings.
    assert!(settings::def("LLM_MODEL").is_some());
    assert!(settings::def("KORESTRA_REMOTE_EGRESS").is_some());
    let own: Vec<&str> = settings::user_defs().map(|d| d.name).collect();
    assert_eq!(own, vec!["MY_LLM_CACHE_TTL"]);
    assert!(settings::org_defs().all(|d| d.scope == Scope::Project));

    let org = TenantId::new();
    accounts::create_org(&pool, org, "Org", "org", None)
        .await
        .unwrap();
    let tenant = *org.as_uuid();
    let p = project(&pool, tenant, "alpha").await;

    // The environment holds values of its own: none may reach the project.
    std::env::set_var("LLM_MODEL", "env-model");
    std::env::set_var("LLM_CHAT_MODEL", "env-chat-model");
    std::env::set_var("SLACK_USER_TOKEN", "xoxp-from-the-environment");
    std::env::set_var("MY_LLM_CACHE_TTL", "5m");

    // Outside a project: nothing, and never the environment.
    assert!(!settings::from_environment());
    assert_eq!(settings::var("LLM_MODEL"), None);
    assert_eq!(settings::var("SLACK_USER_TOKEN"), None);
    assert_eq!(settings::var("MY_LLM_CACHE_TTL"), None);
    assert!(!settings::slack_is_own());
    assert!(matches!(
        settings::connector_holder("slack"),
        Holder::Nobody
    ));

    // The organization's model; the project's own model id and Slack login.
    settings::save_org(
        &pool,
        tenant,
        &map(json!({
            "LLM_PROVIDER": "openai",
            "LLM_API_KEY": "sk-organization-test",
            "LLM_MODEL": "organization-model",
        })),
        None,
    )
    .await
    .unwrap();
    settings::save_project(
        &pool,
        tenant,
        p,
        &map(json!({
            "LLM_MODEL": "project-model",
            "KORESTRA_CONNECTOR_SLACK": "on",
            "SLACK_PROJECT_USER_TOKEN": "xoxp-project-test",
        })),
        None,
    )
    .await
    .unwrap();

    let scope = settings::project_scope(&pool, tenant, p, None)
        .await
        .unwrap();
    let source = scope.source().clone();
    assert!(!source.environment());
    assert_eq!(
        source.layer("LLM_MODEL", Scope::Project),
        Some(Layer::Project)
    );
    assert_eq!(
        source.layer("LLM_API_KEY", Scope::Project),
        Some(Layer::Organization)
    );
    assert_eq!(source.layer("LLM_CHAT_MODEL", Scope::Project), None);
    settings::scoped(scope.clone(), async {
        assert_eq!(settings::var("LLM_MODEL").as_deref(), Some("project-model"));
        assert_eq!(
            settings::var("LLM_API_KEY").as_deref(),
            Some("sk-organization-test")
        );
        assert_eq!(settings::var("LLM_CHAT_MODEL"), None);
        assert_eq!(settings::model_source(), "organization");
        assert_eq!(
            settings::var("SLACK_USER_TOKEN").as_deref(),
            Some("xoxp-project-test")
        );
        // The project's login is the project's, also in its own runs.
        assert!(!settings::slack_is_own());
    })
    .await;

    // A member's turn reads with the project's logins and model, and nothing
    // else.
    let member = Uuid::new_v4();
    let turn = settings::scoped(scope.clone(), async {
        settings::with_user(&pool, tenant, member).await
    })
    .await
    .expect("a member's turn inside the project");
    assert_eq!(turn.principal, Some(member));
    settings::scoped(turn.clone(), async {
        assert_eq!(
            settings::var("SLACK_USER_TOKEN").as_deref(),
            Some("xoxp-project-test")
        );
        assert!(!settings::slack_is_own());
        assert!(matches!(
            settings::connector_holder("slack"),
            Holder::Project { project, .. } if project == p
        ));
        assert_eq!(settings::var("LLM_MODEL").as_deref(), Some("project-model"));
        assert_eq!(settings::var("MY_LLM_CACHE_TTL"), None);
    })
    .await;
    // What a background pass started from that turn reads is the same.
    settings::scoped(turn.without_user(), async {
        assert_eq!(settings::var("LLM_MODEL").as_deref(), Some("project-model"));
    })
    .await;

    // A connector the project does not use gives nothing, even with a login.
    settings::save_project(
        &pool,
        tenant,
        p,
        &map(json!({"KORESTRA_CONNECTOR_SLACK": "off"})),
        None,
    )
    .await
    .unwrap();
    let off = settings::project_scope(&pool, tenant, p, None)
        .await
        .unwrap();
    settings::scoped(off, async {
        assert_eq!(settings::var("SLACK_USER_TOKEN"), None);
        assert!(matches!(
            settings::connector_holder("slack"),
            Holder::Nobody
        ));
    })
    .await;

    // ---- without sign-in -----------------------------------------------------
    // The environment still holds values: they are not read here either.
    settings::install(Arc::new(StoredLayers::without_sign_in()));
    assert!(settings::from_environment());
    assert_eq!(settings::var("LLM_MODEL"), None);
    assert_eq!(settings::var("SLACK_USER_TOKEN"), None);
    assert!(settings::slack_is_own());
    assert!(matches!(
        settings::connector_holder("slack"),
        Holder::Install
    ));

    let q = project(&pool, tenant, "beta").await;
    settings::save_local_project(
        &pool,
        tenant,
        q,
        &map(json!({"LLM_MODEL": "local-project-model"})),
        None,
    )
    .await
    .unwrap();
    let local = settings::local_scope(&pool, tenant, q)
        .await
        .expect("a project's own values");
    assert!(local.source().environment());
    assert_eq!(
        local.source().layer("LLM_MODEL", Scope::Project),
        Some(Layer::Project)
    );
    assert_eq!(local.source().layer("LLM_CHAT_MODEL", Scope::Project), None);
    settings::scoped(local, async {
        assert_eq!(
            settings::var("LLM_MODEL").as_deref(),
            Some("local-project-model")
        );
        assert_eq!(settings::var("LLM_CHAT_MODEL"), None);
        assert_eq!(settings::var("MY_LLM_CACHE_TTL"), None);
        assert!(!settings::in_project_scope());
        assert_eq!(settings::model_source(), "project");
    })
    .await;
    for var in [
        "LLM_MODEL",
        "LLM_CHAT_MODEL",
        "SLACK_USER_TOKEN",
        "MY_LLM_CACHE_TTL",
    ] {
        std::env::remove_var(var);
    }
}
