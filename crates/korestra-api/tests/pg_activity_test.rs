// SPDX-License-Identifier: Apache-2.0
//! "Where are the logs? Where can I see what went wrong?":
//! the
//! Activity view says, per source, what state it is in and — for a failure —
//! what happened in plain words and how to fix it.

use axum::http::StatusCode;
use uuid::Uuid;

#[path = "../../korestra-storage/tests/pg_retrieval_harness.rs"]
mod harness;
#[path = "support/loop_world.rs"]
mod loop_world;
use loop_world::World;

async fn source(w: &World, provider: &str, name: &str) -> Uuid {
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO sources (tenant_id,project_id,id,provider,name,account,config,created_at,updated_at)
         VALUES ($1,$2,$3,$4,$5,'acct','{}'::jsonb,NOW(),NOW())",
    )
    .bind(w.tenant.as_uuid())
    .bind(w.project)
    .bind(id)
    .bind(provider)
    .bind(name)
    .execute(&w.pg.pool)
    .await
    .unwrap();
    id
}

async fn job(w: &World, source: Uuid, state: &str, error: Option<&str>) {
    sqlx::query(
        "INSERT INTO collection_jobs (tenant_id,project_id,source_id,id,scheduled_for,state,attempt,
                                      max_attempts,last_error,created_at,updated_at,started_at,finished_at)
         VALUES ($1,$2,$3,$4,NOW(),$5,5,5,$6,NOW(),NOW(),NOW(),NOW())",
    )
    .bind(w.tenant.as_uuid())
    .bind(w.project)
    .bind(source)
    .bind(Uuid::new_v4())
    .bind(state)
    .bind(error)
    .execute(&w.pg.pool)
    .await
    .unwrap();
}

#[tokio::test]
async fn each_source_says_what_state_it_is_in_and_a_failure_says_how_to_fix_it() {
    let mut w = World::new("activity").await;
    let data = std::env::temp_dir().join(format!("korestra-activity-{}", Uuid::new_v4()));
    w.state.maintenance.data_dir = Some(data.clone());
    {
        let mut log =
            korestra_api::logfile::LogWriter::open(&korestra_api::logfile::log_path(&data))
                .unwrap();
        log.write_line("collection worker: processed=2 succeeded=1 failed=1")
            .unwrap();
        log.write_line("collection: another worker took over job 5aeeea7b (its lease was lost)")
            .unwrap();
    }
    let jira = source(&w, "jira", "jira: PLAT").await;
    job(
        &w,
        jira,
        "dead",
        Some("fatal: credential_rejected: jira: 401 Unauthorized"),
    )
    .await;
    let github = source(&w, "github", "github: acme/api").await;
    job(&w, github, "succeeded", None).await;
    sqlx::query(
        "INSERT INTO agent_checkpoints (tenant_id,project_id,agent,scope,last_started_at,
                                        last_success_started_at,last_finished_at,last_status,detail)
         VALUES ($1,$2,'collect',$3,NOW(),NOW(),NOW(),'succeeded','{\"items\":500,\"more\":true}'::jsonb)",
    )
    .bind(w.tenant.as_uuid())
    .bind(w.project)
    .bind(github.to_string())
    .execute(&w.pg.pool)
    .await
    .unwrap();

    // The agent reads now (nothing collects in bulk): a source it kept an
    // item from was shown "10 item(s) collected" beside "not read yet — the
    // worker starts it shortly".
    let confluence = source(&w, "confluence", "confluence: ENG").await;
    sqlx::query(
        "INSERT INTO source_revisions (tenant_id,project_id,source_id,id,native_version,item_ref,
                                       content_hash,observed_timestamp,created_at)
         VALUES ($1,$2,$3,$4,'1','page-1','h',NOW(),NOW())",
    )
    .bind(w.tenant.as_uuid())
    .bind(w.project)
    .bind(confluence)
    .bind(Uuid::new_v4())
    .execute(&w.pg.pool)
    .await
    .unwrap();
    source(&w, "slack", "slack: #general").await;
    // Logins the agent could read with (made up; never a real credential):
    // without them a source says it has no login, checked below.
    // They are the install's own, as the Connectors page keeps them.
    korestra_api::connections::use_memory_secrets();
    korestra_api::connections::register_pool(w.pg.pool.clone());
    let logins = [
        (
            "atlassian",
            serde_json::json!({
                "ATLASSIAN_SITE": "acme.atlassian.net",
                "ATLASSIAN_EMAIL": "agent@acme.test",
                "ATLASSIAN_TOKEN": "made-up-token",
            }),
        ),
        (
            "slack",
            serde_json::json!({"SLACK_BOT_TOKEN": "xoxb-made-up"}),
        ),
    ];
    for (connector, values) in logins {
        korestra_api::connections::apply_values(
            &w.pg.pool,
            *w.tenant.as_uuid(),
            connector,
            values.as_object().unwrap(),
        )
        .await
        .unwrap();
    }

    let (status, body) = w
        .call(
            "GET",
            &format!("/api/v1/projects/{}/activity", w.project),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let sources = body["sources"].as_array().unwrap();
    let kept = sources
        .iter()
        .find(|s| s["provider"] == "confluence")
        .unwrap();
    assert_eq!(kept["state"], "kept", "{kept}");
    assert!(
        kept["summary"].as_str().unwrap().contains("1 item"),
        "{kept}"
    );
    assert!(
        !kept["last_finished_at"].is_null(),
        "when it last kept: {kept}"
    );
    let unread = sources.iter().find(|s| s["provider"] == "slack").unwrap();
    assert_eq!(unread["state"], "not_read_yet", "{unread}");
    let said = unread["summary"].as_str().unwrap();
    assert!(
        said.contains("next run") && !said.contains("worker"),
        "{said}"
    );
    let jira = sources.iter().find(|s| s["provider"] == "jira").unwrap();
    assert_eq!(jira["state"], "stopped", "{jira}");
    assert!(
        jira["explained"]["fix"]
            .as_str()
            .unwrap()
            .contains("Connectors"),
        "{jira}"
    );
    let github = sources.iter().find(|s| s["provider"] == "github").unwrap();
    assert_eq!(github["state"], "more_to_come", "{github}");
    assert_eq!(github["items_last_run"], 500);
    assert!(github["error"].is_null());

    // A connector's row covers every link of it (and, looking everywhere,
    // what was found beyond them): it is named by the connector, never by
    // the first link that created it ("github: acme/api" read as if the
    // count were that repository's).
    for (provider, label) in [
        ("github", "GitHub"),
        ("jira", "Jira"),
        ("confluence", "Confluence"),
        ("slack", "Slack"),
    ] {
        let row = sources.iter().find(|s| s["provider"] == provider).unwrap();
        assert_eq!(row["name"], label, "{row}");
    }
    let collect = body["runs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["agent"] == "collect")
        .unwrap();
    assert_eq!(collect["scope"], "GitHub", "{collect}");
    let upload = source(&w, "upload", "Uploaded files").await;
    let (_, again) = w
        .call(
            "GET",
            &format!("/api/v1/projects/{}/activity", w.project),
            None,
        )
        .await;
    let uploads = again["sources"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["source_id"] == upload.to_string())
        .unwrap()
        .clone();
    assert_eq!(uploads["name"], "Uploaded files", "{uploads}");

    // Without a login a source says so, whatever its last run did;
    // a public GitHub
    // repository needs none.
    for connector in ["atlassian", "slack"] {
        korestra_api::connections::remove(&w.pg.pool, *w.tenant.as_uuid(), connector)
            .await
            .unwrap();
    }
    let (_, now) = w
        .call(
            "GET",
            &format!("/api/v1/projects/{}/activity", w.project),
            None,
        )
        .await;
    let state = |p: &str| {
        now["sources"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["provider"] == p)
            .unwrap()["state"]
            .clone()
    };
    assert_eq!(state("confluence"), "no_login", "{now}");
    assert_eq!(state("jira"), "no_login", "{now}");
    assert_eq!(state("slack"), "no_login", "{now}");
    assert_eq!(state("github"), "more_to_come", "{now}");

    assert!(body["log_file"]
        .as_str()
        .unwrap()
        .ends_with("logs/korestra.log"));
    let problems = body["log_problems"].as_array().unwrap();
    assert_eq!(problems.len(), 2, "{problems:?}");

    let (status, _) = w
        .call(
            "GET",
            &format!("/api/v1/projects/{}/activity", Uuid::new_v4()),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    w.finish().await;
}
