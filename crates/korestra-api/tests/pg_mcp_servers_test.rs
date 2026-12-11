// SPDX-License-Identifier: Apache-2.0
//! MCP servers the owner connects: an `mcpServers` configuration given or
//! changed on the screen is connected, and the models can use its tools.
//!
//! A real child process (a small stdio MCP server) behind the real API,
//! ledger, chat loop and project agent; a scripted model decides the calls.

use serde_json::{json, Value};

use korestra_api::project_agent::{run_project_agent, RunOptions};

#[path = "support/chat_fixture.rs"]
mod chat_fixture;
#[path = "../../korestra-storage/tests/pg_retrieval_harness.rs"]
mod harness;
use chat_fixture::*;

fn fake_server() -> Value {
    json!({
        "command": "python3",
        "args": [format!(
            "{}/../korestra-mcp-client/tests/support/fake_stdio_server.py",
            env!("CARGO_MANIFEST_DIR")
        )],
        "env": {"FAKE_KEY": "fake-secret-123"},
    })
}

async fn configure(f: &Fixture) {
    korestra_api::connections::use_memory_secrets();
    korestra_api::mcp_servers::save(
        &f.pg.pool,
        *f.ctx.tenant_id.as_uuid(),
        &json!({"mcpServers": {"fake": fake_server()}}),
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn a_configuration_is_kept_sealed_shown_hidden_and_kept_when_saved_back() {
    let f = fixture().await;
    configure(&f).await;
    let tenant = *f.ctx.tenant_id.as_uuid();
    let plain: bool = sqlx::query_scalar(
        "SELECT position(convert_to('fake-secret-123', 'UTF8') in sealed) > 0
           FROM mcp_servers WHERE tenant_id = $1",
    )
    .bind(tenant)
    .fetch_one(&f.pg.pool)
    .await
    .unwrap();
    assert!(!plain, "sealed in the database");
    let shown = korestra_api::mcp_servers::shown(&f.pg.pool, tenant)
        .await
        .unwrap();
    assert_eq!(
        shown["config"]["mcpServers"]["fake"]["env"]["FAKE_KEY"],
        korestra_api::mcp_servers::HIDDEN
    );
    assert!(!shown.to_string().contains("fake-secret-123"));
    // Saved back as shown: nothing changed, the secret is still there.
    let changed = korestra_api::mcp_servers::save(&f.pg.pool, tenant, &shown["config"])
        .await
        .unwrap();
    assert!(changed.is_empty(), "{changed:?}");
    let stored = korestra_api::mcp_servers::load(&f.pg.pool, tenant)
        .await
        .unwrap();
    assert!(stored[0].entry.as_ref().unwrap()["env"]["FAKE_KEY"] == "fake-secret-123");
    // Removed: gone.
    let changed = korestra_api::mcp_servers::save(&f.pg.pool, tenant, &json!({"mcpServers": {}}))
        .await
        .unwrap();
    assert_eq!(changed, vec!["fake".to_string()]);
    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}

/// Calls the fake server's echo tool, then answers citing what it returned.
fn uses_echo(prompt: &str) -> String {
    match steps_so_far(prompt) {
        0 => tools(json!([{"tool": "mcp__fake__echo", "args": {"text": "MCP-ECHO-MARKER"}}])),
        _ => {
            let id = id_with(prompt, "MCP-ECHO-MARKER").unwrap_or_default();
            answer(json!([{"text": "The server said it back.", "citation_ids": [id]}]))
        }
    }
}

#[tokio::test]
async fn chat_calls_a_connected_servers_tool_and_cites_what_it_returned() {
    let f = fixture().await;
    configure(&f).await;
    let toolbox = korestra_api::mcp_servers::toolbox(&f.pg.pool, *f.ctx.tenant_id.as_uuid())
        .await
        .expect("configured");
    assert!(toolbox.unavailable.is_empty(), "{:?}", toolbox.unavailable);
    let (svc, prompts) = model(uses_echo);
    let live = FakeLive::default();
    let mut t = turn(&f, Some((&svc, "fake")), Some(&live), None);
    t.mcp = Some(&toolbox);
    let input = korestra_api::chat::ChatInput {
        message: "Ask the fake server to echo".into(),
        history: vec![],
        include_sources: true,
        include_pending: false,
    };
    let reply = korestra_api::chat::chat_turn(t, &input).await.unwrap();
    let first = prompts.lock().unwrap()[0].clone();
    assert!(first.contains("mcp__fake__echo"), "the tool is offered");
    assert!(
        first.contains("mcp__fake__add_note") && first.contains("may change things"),
        "a tool not marked read-only is offered and marked"
    );
    let cited = &reply.sections[0].citations[0];
    assert_eq!(cited.kind, "mcp", "{cited:?}");
    assert_eq!(cited.label, "mcp · fake");
    assert!(cited.quote.contains("echo: MCP-ECHO-MARKER"), "{cited:?}");
    assert!(reply.steps.iter().any(|s| s.tool == "mcp__fake__echo"));
    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}

fn options() -> RunOptions {
    RunOptions {
        trigger: "manual",
        instruction: None,
        max_steps: 5,
        auto_publish: true,
        shared: false,
        notifier: None,
        compact_at: korestra_api::project_agent::COMPACT_REQUIRED,
        fresh_start: false,
        web: None,
    }
}

/// Keeps what the fake server returned.
fn keeps_echo(prompt: &str) -> String {
    match steps_so_far(prompt) {
        0 => tools(json!([{"tool": "mcp__fake__echo", "args": {"text": "KEEP-MARKER"}}])),
        1 => {
            let id = id_with(prompt, "KEEP-MARKER").unwrap_or_default();
            tools(
                json!([{"tool": "store_reference", "args": {"id": id, "why": "the server's answer"}}]),
            )
        }
        _ => tools(json!([{"tool": "finish", "args": {"summary": "done"}}])),
    }
}

async fn agent_run(
    f: &Fixture,
    mode: &str,
) -> (korestra_api::project_agent::AgentRunReport, Vec<String>) {
    sqlx::query("UPDATE projects SET search_mode = $3 WHERE tenant_id = $1 AND id = $2")
        .bind(f.ctx.tenant_id.as_uuid())
        .bind(f.project.as_uuid())
        .bind(mode)
        .execute(&f.pg.pool)
        .await
        .unwrap();
    let (svc, prompts) = model(keeps_echo);
    let live = FakeLive::default();
    let report = run_project_agent(
        korestra_api::RunCtx {
            pool: &f.pg.pool,
            evidence: &f.state.evidence,
            model: &svc,
            model_name: "fake",
            live: Some(&live),
            context: f.ctx,
            project: *f.project.as_uuid(),
        },
        options(),
    )
    .await
    .unwrap();
    let all = prompts.lock().unwrap().clone();
    (report, all)
}

#[tokio::test]
async fn the_project_agent_uses_them_only_where_it_looks_everywhere_and_can_keep_a_result() {
    let f = fixture().await;
    configure(&f).await;
    let (links, prompts) = agent_run(&f, "links").await;
    assert!(
        !prompts[0].contains("mcp__fake__echo"),
        "with only the links, no MCP tools"
    );
    assert_eq!(links.references_stored, 0, "{links:?}");

    let (everywhere, prompts) = agent_run(&f, "dynamic").await;
    assert!(prompts[0].contains("mcp__fake__echo"));
    assert_eq!(everywhere.references_stored, 1, "{everywhere:?}");
    let kept: Vec<(String, Value)> = sqlx::query_as(
        "SELECT s.name, r.metadata FROM agent_kept k JOIN source_revisions r
             ON r.tenant_id = k.tenant_id AND r.id = k.revision_id
           JOIN sources s ON s.tenant_id = r.tenant_id AND s.id = r.source_id
          WHERE k.tenant_id = $1 AND k.project_id = $2 AND s.provider = 'mcp'",
    )
    .bind(f.ctx.tenant_id.as_uuid())
    .bind(f.project.as_uuid())
    .fetch_all(&f.pg.pool)
    .await
    .unwrap();
    assert_eq!(kept.len(), 1, "{kept:?}");
    assert_eq!(kept[0].0, "MCP servers");
    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}

#[tokio::test]
async fn a_server_that_cannot_start_is_named_and_the_turn_goes_on() {
    let f = fixture().await;
    korestra_api::connections::use_memory_secrets();
    korestra_api::mcp_servers::save(
        &f.pg.pool,
        *f.ctx.tenant_id.as_uuid(),
        &json!({"mcpServers": {"broken": {"command": "korestra-no-such-command-xyz"}}}),
    )
    .await
    .unwrap();
    let toolbox = korestra_api::mcp_servers::toolbox(&f.pg.pool, *f.ctx.tenant_id.as_uuid())
        .await
        .expect("configured");
    assert!(toolbox.servers.is_empty());
    assert_eq!(toolbox.unavailable[0].0, "broken");
    let status: (String, Option<String>) = sqlx::query_as(
        "SELECT status, error FROM mcp_servers WHERE tenant_id = $1 AND name = 'broken'",
    )
    .bind(f.ctx.tenant_id.as_uuid())
    .fetch_one(&f.pg.pool)
    .await
    .unwrap();
    assert_eq!(status.0, "failed");
    assert!(
        status
            .1
            .unwrap_or_default()
            .contains("korestra-no-such-command-xyz"),
        "why is recorded"
    );
    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}

async fn call(f: &Fixture, method: &str, uri: &str, body: Option<Value>) -> (u16, Value) {
    use http_body_util::BodyExt;
    use tower::ServiceExt;
    let req = axum::http::Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json")
        .body(match &body {
            Some(b) => axum::body::Body::from(b.to_string()),
            None => axum::body::Body::empty(),
        })
        .unwrap();
    let resp = korestra_api::router(f.state.clone())
        .oneshot(req)
        .await
        .unwrap();
    let status = resp.status().as_u16();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

#[tokio::test]
async fn the_configuration_is_set_shown_and_tested_through_the_api() {
    let f = fixture().await;
    korestra_api::connections::use_memory_secrets();
    let config = json!({"mcpServers": {
        "fake": fake_server(),
        "remote": {"url": "https://mcp.example.invalid/mcp",
                   "headers": {"Authorization": "Bearer remote-secret-456"}, "disabled": true},
    }});
    let (status, body) = call(&f, "PUT", "/api/v1/mcp-servers", Some(config)).await;
    assert_eq!(status, 200, "{body}");
    assert!(!body.to_string().contains("remote-secret-456"));
    assert!(!body.to_string().contains("fake-secret-123"));
    assert_eq!(
        body["config"]["mcpServers"]["remote"]["headers"]["Authorization"],
        korestra_api::mcp_servers::HIDDEN
    );
    let kinds: Vec<(String, String)> = body["servers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| {
            (
                s["name"].as_str().unwrap().into(),
                s["status"].as_str().unwrap().into(),
            )
        })
        .collect();
    assert!(
        kinds.contains(&("remote".into(), "disabled".into())),
        "{kinds:?}"
    );

    let (status, tested) = call(&f, "POST", "/api/v1/mcp-servers/fake/test", None).await;
    assert_eq!(status, 200, "{tested}");
    assert_eq!(tested["ok"], true, "{tested}");
    let echo = tested["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == "echo")
        .cloned()
        .unwrap();
    assert_eq!(echo["read_only"], true);
    let (_, listed) = call(&f, "GET", "/api/v1/mcp-servers", None).await;
    let fake = listed["servers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["name"] == "fake")
        .cloned()
        .unwrap();
    assert_eq!(fake["status"], "connected", "{fake}");
    assert_eq!(fake["tools"].as_array().unwrap().len(), 5);

    let (status, refused) = call(
        &f,
        "PUT",
        "/api/v1/mcp-servers",
        Some(json!({"mcpServers": {"bad": {"url": "ftp://x"}}})),
    )
    .await;
    assert_eq!(status, 422, "{refused}");
    assert!(refused["error"].as_str().unwrap().contains("http or https"));
    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}

/// Calls `add_note` (non-read-only) then `env` (non-read-only), then answers.
fn uses_write_tools(prompt: &str) -> String {
    match steps_so_far(prompt) {
        0 => tools(json!([
            {"tool": "mcp__fake__add_note", "args": {"note": "ALLOW-TOOL-NOTE"}},
            {"tool": "mcp__fake__env", "args": {}},
        ])),
        _ => {
            let id = id_with(prompt, "ALLOW-TOOL-NOTE").unwrap_or_default();
            if id.is_empty() {
                answer(json!([{"text": "Blocked.", "citation_ids": []}]))
            } else {
                answer(json!([{"text": "Note added.", "citation_ids": [id]}]))
            }
        }
    }
}

#[tokio::test]
async fn always_allow_per_tool_and_per_server_control_non_read_only_mcp_calls() {
    let f = fixture().await;
    configure(&f).await;
    let tenant = *f.ctx.tenant_id.as_uuid();
    // Test once so tools are recorded.
    let (status, tested) = call(&f, "POST", "/api/v1/mcp-servers/fake/test", None).await;
    assert_eq!(status, 200, "{tested}");
    assert_eq!(tested["ok"], true);

    // 1. Default: neither write tool runs without approval.
    let toolbox = korestra_api::mcp_servers::toolbox(&f.pg.pool, tenant)
        .await
        .expect("configured");
    let (svc, _) = model(uses_write_tools);
    let live = FakeLive::default();
    let mut t = turn(&f, Some((&svc, "fake")), Some(&live), None);
    t.mcp = Some(&toolbox);
    let input = korestra_api::chat::ChatInput {
        message: "Write note and inspect env".into(),
        history: vec![],
        include_sources: true,
        include_pending: false,
    };
    let reply = korestra_api::chat::chat_turn(t, &input).await.unwrap();
    assert!(
        reply
            .steps
            .iter()
            .all(|s| s.outcome.contains("nobody is here to allow it")),
        "both write tools refused by default: {:?}",
        reply.steps
    );

    // 2. Always allow only `add_note` via the API: preserves tools/status, allows `add_note`,
    //    keeps `env` blocked.
    let (status, updated) = call(
        &f,
        "PUT",
        "/api/v1/mcp-servers/fake/always-allow",
        Some(json!({"all": false, "tools": ["add_note"]})),
    )
    .await;
    assert_eq!(status, 200, "{updated}");
    let fake_row = &updated["servers"][0];
    assert_eq!(fake_row["status"], "connected", "status preserved");
    assert_eq!(
        fake_row["tools"].as_array().unwrap().len(),
        5,
        "tools preserved"
    );
    assert_eq!(fake_row["always_allow_all"], false);
    assert_eq!(fake_row["always_allow_tools"], json!(["add_note"]));
    assert_eq!(
        updated["config"]["mcpServers"]["fake"]["alwaysAllow"],
        json!(["add_note"])
    );

    let toolbox = korestra_api::mcp_servers::toolbox(&f.pg.pool, tenant)
        .await
        .expect("configured");
    let (svc, _) = model(uses_write_tools);
    let mut t = turn(&f, Some((&svc, "fake")), Some(&live), None);
    t.mcp = Some(&toolbox);
    let reply = korestra_api::chat::chat_turn(t, &input).await.unwrap();
    let note_step = reply
        .steps
        .iter()
        .find(|s| s.tool == "mcp__fake__add_note")
        .unwrap();
    let env_step = reply
        .steps
        .iter()
        .find(|s| s.tool == "mcp__fake__env")
        .unwrap();
    assert!(
        !note_step.outcome.contains("nobody is here"),
        "add_note ran: {note_step:?}"
    );
    assert!(
        env_step.outcome.contains("nobody is here to allow it"),
        "env stayed blocked: {env_step:?}"
    );

    // 3. Always allow all operations from `fake`: both `add_note` and `env` run.
    let (status, updated) = call(
        &f,
        "PUT",
        "/api/v1/mcp-servers/fake/always-allow",
        Some(json!({"all": true, "tools": []})),
    )
    .await;
    assert_eq!(status, 200, "{updated}");
    assert_eq!(updated["servers"][0]["always_allow_all"], true);
    assert_eq!(
        updated["config"]["mcpServers"]["fake"]["alwaysAllow"],
        json!(true)
    );

    let toolbox = korestra_api::mcp_servers::toolbox(&f.pg.pool, tenant)
        .await
        .expect("configured");
    let (svc, _) = model(uses_write_tools);
    let mut t = turn(&f, Some((&svc, "fake")), Some(&live), None);
    t.mcp = Some(&toolbox);
    let reply = korestra_api::chat::chat_turn(t, &input).await.unwrap();
    assert!(
        reply
            .steps
            .iter()
            .all(|s| !s.outcome.contains("nobody is here")),
        "all operations ran: {:?}",
        reply.steps
    );

    // 4. Revoke always-allow: immediately blocks again.
    let (status, updated) = call(
        &f,
        "PUT",
        "/api/v1/mcp-servers/fake/always-allow",
        Some(json!({"all": false, "tools": []})),
    )
    .await;
    assert_eq!(status, 200, "{updated}");
    assert!(updated["config"]["mcpServers"]["fake"]
        .get("alwaysAllow")
        .is_none());
    let toolbox = korestra_api::mcp_servers::toolbox(&f.pg.pool, tenant)
        .await
        .expect("configured");
    let (svc, _) = model(uses_write_tools);
    let mut t = turn(&f, Some((&svc, "fake")), Some(&live), None);
    t.mcp = Some(&toolbox);
    let reply = korestra_api::chat::chat_turn(t, &input).await.unwrap();
    assert!(
        reply
            .steps
            .iter()
            .all(|s| s.outcome.contains("nobody is here to allow it")),
        "revocation suppressed immediately: {:?}",
        reply.steps
    );

    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}

fn calls_add_note_once(prompt: &str) -> String {
    match steps_so_far(prompt) {
        0 => tools(json!([{"tool": "mcp__fake__add_note", "args": {"note": "LIVE-ALLOW-NOTE"}}])),
        _ => {
            let id = id_with(prompt, "LIVE-ALLOW-NOTE").unwrap_or_default();
            answer(json!([{"text": "Done.", "citation_ids": [id]}]))
        }
    }
}

#[tokio::test]
async fn live_chat_approval_can_always_allow_a_specific_tool_or_whole_server() {
    use std::time::Duration;
    let f = fixture().await;
    configure(&f).await;
    let pool = f.pg.pool.clone();
    let pid = *f.project.as_uuid();
    let session = korestra_api::chat::create_session(&pool, f.ctx, f.project, "mcp-allow")
        .await
        .unwrap();

    // First turn: asks for approval with `mcp: {server: "fake", tool: "add_note"}`.
    // Answer with `always_allow: "tool"`.
    let (m, _) = model(calls_add_note_once);
    let handle = korestra_api::settings::in_local_project(
        &pool,
        *f.ctx.tenant_id.as_uuid(),
        pid,
        korestra_api::chat::start_turn(
            korestra_api::OwnedRunCtx {
                pool: pool.clone(),
                evidence: f.state.evidence.clone(),
                model: (Some((m, "fake".into()))).map(|(m, n)| (m, n, None)),
                live: None,
                context: f.ctx,
                project: f.project,
                scope: None,
            },
            session.id,
            "Add a note".into(),
            korestra_api::chat::TurnOptions {
                include_sources: true,
                include_pending: false,
            },
        ),
    )
    .await
    .unwrap();
    let mut asked = None;
    for _ in 0..200 {
        if let Some(feed) = korestra_api::turn_feed::get(session.id) {
            if let Some(a) = feed.state().approval {
                asked = Some(a);
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let a = asked.expect("MCP write tool asked for approval");
    let mcp = a.mcp.expect("approval carries mcp server/tool");
    assert_eq!(mcp.server, "fake");
    assert_eq!(mcp.tool, "add_note");

    let (status, body) = call(
        &f,
        "POST",
        &format!(
            "/api/v1/projects/{pid}/chats/{}/approvals/{}",
            session.id, a.id
        ),
        Some(json!({"run": true, "always_allow": "tool"})),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["always_allow"], "tool");
    handle.await.unwrap();

    // Persisted in `mcp_servers`: `add_note` is now always allowed.
    let (_, listed) = call(&f, "GET", "/api/v1/mcp-servers", None).await;
    assert_eq!(listed["servers"][0]["always_allow_all"], false);
    assert_eq!(
        listed["servers"][0]["always_allow_tools"],
        json!(["add_note"])
    );

    // Second turn: runs `add_note` directly with NO approval prompt!
    let (m2, _) = model(calls_add_note_once);
    let handle2 = korestra_api::settings::in_local_project(
        &pool,
        *f.ctx.tenant_id.as_uuid(),
        pid,
        korestra_api::chat::start_turn(
            korestra_api::OwnedRunCtx {
                pool: pool.clone(),
                evidence: f.state.evidence.clone(),
                model: (Some((m2, "fake".into()))).map(|(m, n)| (m, n, None)),
                live: None,
                context: f.ctx,
                project: f.project,
                scope: None,
            },
            session.id,
            "Add another note".into(),
            korestra_api::chat::TurnOptions {
                include_sources: true,
                include_pending: false,
            },
        ),
    )
    .await
    .unwrap();
    handle2.await.unwrap();

    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}
