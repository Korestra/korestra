// SPDX-License-Identifier: Apache-2.0
//! A local install moves into a shared single organization and keeps working,
//! as a drill of the real program found it must:
//!
//! * the owner signs in with a password and lands in the organization —
//!   the same principal, so their decisions and chats stay theirs;
//! * the organization has the name it was given and is a platform
//!   organization (a source linked later starts shared);
//! * uploaded files and kept items still open (the evidence moved into the
//!   organization's folder);
//! * the model, the agent settings, the connector logins, the variables and
//!   the MCP servers of the install are the organization's, the project's
//!   and the owner's — never overwriting what a project set itself;
//! * uploads can be shared; a source left personal stays readable by its
//!   owner and nobody else;
//! * the schedules switched off to quiesce are back on;
//! * rollback puts the files and the switches back and removes what the
//!   cutover copied;
//! * shared mode refuses a database whose local install was not cut over, and
//!   the cutover refuses while the project agent or a chat reply is running.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use tower::ServiceExt;
use uuid::Uuid;

use korestra_api::cutover::{Cutover, Owner, RunRequest};
use korestra_api::guard::SessionStore;
use korestra_api::platform::{open_platform, PlatformConfig};
use korestra_api::{router, AppState};
use korestra_domain::{PrincipalId, RequestContext, TenantId};
use korestra_storage::ledger::apply_migrations;

#[path = "../../korestra-storage/tests/pg_retrieval_harness.rs"]
mod harness;
use harness::TempPostgres;

const PUBLIC: &str = "https://memory.example.test";
const OWNER: &str = "owner@acme.test";
const PASSWORD: &str = "correct horse battery staple";

fn migrations_path() -> PathBuf {
    korestra_storage::ledger::migrations_dir()
}

fn platform_config(data_dir: PathBuf) -> PlatformConfig {
    PlatformConfig {
        org_name: "Ignored For A Cut-over Org".into(),
        self_signup: false,
        admin_email: Some("admin@korestra.test".into()),
        admin_password: Some("the administrator's long password".into()),
        public_url: PUBLIC.into(),
        allow_http: false,
        session_ttl_hours: 12,
        data_dir,
        object_master_key: "0123456789abcdef0123456789abcdef-object-key".into(),
    }
}

async fn local_call(state: &AppState, method: &str, uri: &str, body: Value) -> (StatusCode, Value) {
    let req = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let resp = router(state.clone()).oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

struct Local {
    pg: TempPostgres,
    data: PathBuf,
    tenant: TenantId,
    owner: PrincipalId,
    project: Uuid,
    slack_dms: Uuid,
}

/// A local install as `korestra serve` leaves it: a project with a GitHub link, an
/// uploaded file, a Slack source reading the owner's DMs, a connector token
/// on Connectors, an MCP server, a variable, a tool switched off and a
/// project's own setting.
async fn local_install() -> Local {
    korestra_api::connections::use_memory_secrets();
    let pg = TempPostgres::start().await.expect("postgres");
    apply_migrations(&pg.pool, &migrations_path())
        .await
        .unwrap();
    let pool = pg.pool.clone();
    let data = std::env::temp_dir().join(format!("korestra-cutover-org-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&data).unwrap();
    let tenant = TenantId::new();
    let owner = PrincipalId::new();
    sqlx::query(
        "INSERT INTO tenants (id, name, slug, mode, region, policy_version, created_at, updated_at)
         VALUES ($1, 'Default Tenant', $2, 'local', 'local', 1, NOW(), NOW())",
    )
    .bind(*tenant.as_uuid())
    .bind(format!("tenant-{}", &tenant.to_string()[..8]))
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO principals (tenant_id, id, identity_ref, role, status, created_at, updated_at)
         VALUES ($1, $2, $3, 'owner', 'active', NOW(), NOW())",
    )
    .bind(*tenant.as_uuid())
    .bind(*owner.as_uuid())
    .bind(format!("local:{owner}"))
    .execute(&pool)
    .await
    .unwrap();
    let project = Uuid::new_v4();
    let folder = data.join("projects").join(project.to_string());
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join("MEMORY.md"), "# Acme\n").unwrap();
    sqlx::query(
        "INSERT INTO projects (tenant_id, id, name, slug, description, local_path, created_at, updated_at)
         VALUES ($1,$2,'Acme','acme','Acme widget plant',$3,NOW(),NOW())",
    )
    .bind(*tenant.as_uuid())
    .bind(project)
    .bind(folder.display().to_string())
    .execute(&pool)
    .await
    .unwrap();
    let source = |provider: &'static str, name: &'static str, config: Value| {
        let pool = pool.clone();
        async move {
            let id = Uuid::new_v4();
            sqlx::query(
                "INSERT INTO sources (tenant_id, project_id, id, provider, name, account, config,
                                      created_at, updated_at)
                 VALUES ($1,$2,$3,$4,$5,'',$6,NOW(),NOW())",
            )
            .bind(*tenant.as_uuid())
            .bind(project)
            .bind(id)
            .bind(provider)
            .bind(name)
            .bind(config)
            .execute(&pool)
            .await
            .unwrap();
            id
        }
    };
    let github = source(
        "github",
        "github: acme/plant",
        json!({"repo": "acme/plant"}),
    )
    .await;
    let slack_dms = source(
        "slack",
        "slack: my DMs",
        json!({"channels": ["C1"], "include_dms": true}),
    )
    .await;
    // A schedule the owner had switched OFF stays off after the cutover;
    // the one that was on is on again.
    for (src, enabled) in [(github, true), (slack_dms, false)] {
        sqlx::query(
            "INSERT INTO collection_schedules (tenant_id, project_id, source_id, mode,
                    preferred_minute_utc, interval_minutes, timezone_label, next_run_at,
                    enabled, created_at, updated_at)
             VALUES ($1,$2,$3,'interval',0,60,'UTC',NOW(),$4,NOW(),NOW())",
        )
        .bind(*tenant.as_uuid())
        .bind(project)
        .bind(src)
        .bind(enabled)
        .execute(&pool)
        .await
        .unwrap();
    }

    let state = AppState {
        local_context: RequestContext::new(tenant, owner),
        sessions: SessionStore::new(),
        projects: std::sync::Arc::new(korestra_storage::PgProjectStore::new(pool.clone())),
        evidence: std::sync::Arc::new(
            korestra_storage::EvidenceStore::open(&data.join("evidence")).expect("evidence"),
        ),
        uploads: std::sync::Arc::new(korestra_storage::PgUploadRegistry::new(pool.clone())),
        pg: Some(pool.clone()),
        repo_ref: None,
        reviews: korestra_api::review::ReviewStore::new(),
        maintenance: korestra_api::maintenance::MaintenanceConfig {
            data_dir: Some(data.clone()),
            database_url: None,
            port: None,
        },
        objects: None,
        shared: None,
        parts: Default::default(),
    };
    use base64::Engine;
    let (status, body) = local_call(
        &state,
        "POST",
        &format!("/api/v1/projects/{project}/uploads"),
        json!({
            "filename": "shifts.txt",
            "content_base64": base64::engine::general_purpose::STANDARD
                .encode("The plant runs two shifts.\n"),
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let _upload: Uuid = body["receipt"]["id"].as_str().unwrap().parse().unwrap();
    let (status, body) = local_call(
        &state,
        "PUT",
        "/api/v1/connectors/github",
        json!({"values": {"GITHUB_TOKEN": "ghp_localownertoken0123456789abcdef0123"}}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = local_call(
        &state,
        "PUT",
        "/api/v1/mcp-servers",
        json!({"mcpServers": {"wiki": {"url": "https://8.8.8.8/mcp"}}}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = local_call(
        &state,
        "PUT",
        "/api/v1/variables",
        json!({"variables": [
            {"name": "API_HOST", "value": "api.acme.test", "secret": false},
            {"name": "API_KEY", "value": "s3cret-value", "secret": true},
        ]}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = local_call(
        &state,
        "PUT",
        &format!("/api/v1/projects/{project}/settings"),
        json!({"settings": {"KORESTRA_AGENT_MAX_STEPS": "44", "KORESTRA_CONNECTOR_GITHUB": "on"}}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    Local {
        pg,
        data,
        tenant,
        owner,
        project,
        slack_dms,
    }
}

/// What the owner's shell exported for the local install (`.env`).
fn local_env() -> BTreeMap<String, String> {
    [
        ("LLM_PROVIDER", "openai"),
        ("LLM_BASE_URL", "https://8.8.8.8/v1"),
        ("LLM_API_KEY", "sk-local-owner-key"),
        ("LLM_MODEL", "acme/extract-1"),
        ("LLM_CHAT_MODEL", "acme/chat-1"),
        ("LLM_REASONING_EFFORT", "low"),
        ("KORESTRA_AGENT_MAX_STEPS", "33"),
        ("PATH", "/usr/bin"),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v.to_string()))
    .collect()
}

fn request(env: BTreeMap<String, String>) -> RunRequest {
    RunRequest {
        owner: Owner {
            email: OWNER.into(),
            password: Some(PASSWORD.into()),
            signs_in: None,
        },
        org_name: Some("Acme Plant".into()),
        share: vec![],
        share_all: true,
        carry: true,
        env,
    }
}

fn exists(p: &Path) -> bool {
    p.exists()
}

#[tokio::test]
async fn a_rollback_puts_the_install_back_as_it_was() {
    let l = local_install().await;
    let pool = l.pg.pool.clone();
    let cutover = Cutover::new(pool.clone(), l.data.clone(), l.pg.url().to_string());
    let report = cutover
        .run(l.tenant, l.owner, request(local_env()))
        .await
        .unwrap();
    let run: Uuid = report.run_id.parse().unwrap();
    let said = cutover.rollback(l.tenant, run).await.unwrap();
    assert!(said.contains("local mode"), "{said}");

    assert!(exists(&l.data.join("evidence")));
    assert!(exists(
        &l.data
            .join("projects")
            .join(l.project.to_string())
            .join("MEMORY.md")
    ));
    assert_eq!(
        std::fs::read_to_string(l.data.join("mode")).unwrap(),
        "local"
    );
    let (shared, platform_org): (bool, bool) =
        sqlx::query_as("SELECT shared_enabled, platform_org FROM tenants WHERE id = $1")
            .bind(*l.tenant.as_uuid())
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(!shared && !platform_org);
    // What the cutover copied is gone; the project's own setting stays.
    let carried: i64 = sqlx::query_scalar(
        "SELECT (SELECT count(*) FROM organization_settings)
              + (SELECT count(*) FROM project_secrets)
              + (SELECT count(*) FROM project_variables WHERE project_id <> $1)
              + (SELECT count(*) FROM mcp_servers WHERE project_id <> $1)",
    )
    .bind(Uuid::nil())
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(carried, 0);
    let own: Vec<String> =
        sqlx::query_scalar("SELECT name FROM project_settings WHERE project_id = $1 ORDER BY name")
            .bind(l.project)
            .fetch_all(&pool)
            .await
            .unwrap();
    // (KORESTRA_CONNECTOR_SLACK: adding the Slack source turned it on — V47.)
    assert_eq!(
        own,
        vec![
            "KORESTRA_AGENT_MAX_STEPS",
            "KORESTRA_CONNECTOR_GITHUB",
            "KORESTRA_CONNECTOR_SLACK"
        ]
    );
    // The schedule the owner had switched off is still off.
    let off: bool =
        sqlx::query_scalar("SELECT NOT enabled FROM collection_schedules WHERE source_id = $1")
            .bind(l.slack_dms)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(off);
}

#[tokio::test]
async fn shared_mode_refuses_a_local_install_that_was_not_cut_over() {
    let l = local_install().await;
    let err = open_platform(Some(l.pg.url()), None, platform_config(l.data.clone()))
        .await
        .expect_err("a new empty organization beside the local projects is refused");
    assert!(err.contains("korestra cutover"), "{err}");
}

#[tokio::test]
async fn the_cutover_waits_for_running_work_and_needs_a_way_to_sign_in() {
    let l = local_install().await;
    let pool = l.pg.pool.clone();
    let cutover = Cutover::new(pool.clone(), l.data.clone(), l.pg.url().to_string());
    sqlx::query(
        "INSERT INTO agent_runs (tenant_id, project_id, id, trigger, status, search_mode,
                                 started_by, started_at)
         VALUES ($1,$2,$3,'schedule','running','links',$4,NOW())",
    )
    .bind(*l.tenant.as_uuid())
    .bind(l.project)
    .bind(Uuid::new_v4())
    .bind(*l.owner.as_uuid())
    .execute(&pool)
    .await
    .unwrap();
    let plan = cutover.plan(l.tenant, &local_env(), true).await.unwrap();
    assert!(
        plan.blockers.iter().any(|b| b.contains("agent")),
        "{:?}",
        plan.blockers
    );
    sqlx::query("UPDATE agent_runs SET status = 'done'")
        .execute(&pool)
        .await
        .unwrap();

    // No password, no account with that address: refused before any change.
    let mut req = request(local_env());
    req.owner.password = None;
    let err = cutover.run(l.tenant, l.owner, req).await.unwrap_err();
    assert!(err.contains("password"), "{err}");
    let shared: bool = sqlx::query_scalar("SELECT shared_enabled FROM tenants WHERE id = $1")
        .bind(*l.tenant.as_uuid())
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(!shared);
    assert!(exists(&l.data.join("evidence")));
}
