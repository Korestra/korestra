// SPDX-License-Identifier: Apache-2.0
//! Every tool of every connector and MCP server is listed and can be switched
//! on or off; only tools that are on are sent to the model, and the built-in
//! tools describe how to use them.
//!
//! The real API, ledger and chat loop, a real stdio MCP server, and a scripted
//! model that calls what it was told about — and what it was not.

use serde_json::{json, Value};

use korestra_api::chat::{chat_turn, ChatInput};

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
    })
}

async fn api(f: &Fixture, method: &str, uri: &str, body: Option<Value>) -> (u16, Value) {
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

fn input(message: &str) -> ChatInput {
    ChatInput {
        message: message.into(),
        history: vec![],
        include_sources: true,
        include_pending: false,
    }
}

fn calls_switched_off_tools(prompt: &str) -> String {
    match steps_so_far(prompt) {
        0 => tools(json!([
            {"tool": "github_search_code", "args": {"query": "token"}},
            {"tool": "mcp__fake__echo", "args": {"text": "ECHO-MARKER"}},
            {"tool": "github_read_file", "args": {"path": "auth/token.js"}}
        ])),
        _ => answer(json!([{"text": "Done.", "citation_ids": []}])),
    }
}

fn group<'a>(body: &'a Value, id: &str) -> &'a Value {
    body["groups"]
        .as_array()
        .unwrap()
        .iter()
        .find(|g| g["id"] == id)
        .unwrap_or_else(|| panic!("group {id}: {body}"))
}

fn tool<'a>(body: &'a Value, group_id: &str, name: &str) -> &'a Value {
    group(body, group_id)["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == name)
        .unwrap_or_else(|| panic!("{name}: {body}"))
}

#[tokio::test]
async fn every_tool_is_listed_with_how_to_use_it_and_a_tool_turned_off_never_reaches_the_model() {
    let f = fixture().await;
    korestra_api::connections::use_memory_secrets();
    let tenant = *f.ctx.tenant_id.as_uuid();
    korestra_api::mcp_servers::save(
        &f.pg.pool,
        tenant,
        &json!({"mcpServers": {"fake": fake_server()}}),
    )
    .await
    .unwrap();
    // The server reports its tools once (Connections → Test).
    let (status, body) = api(&f, "POST", "/api/v1/mcp-servers/fake/test", None).await;
    assert_eq!(status, 200, "{body}");

    // Everything is listed, grouped, with how to use it; all on at first.
    let (status, body) = api(&f, "GET", "/api/v1/tools", None).await;
    assert_eq!(status, 200, "{body}");
    let search = tool(&body, "github", "github_search_code");
    assert_eq!(search["enabled"], true);
    assert_eq!(search["switchable"], true);
    assert!(search["how"].as_str().unwrap().split_whitespace().count() > 20);
    assert!(search["params"][0]["about"].as_str().unwrap().len() > 10);
    for (g, name) in [
        ("confluence", "confluence_read_page"),
        ("jira", "jira_read_board"),
        ("slack", "slack_read_thread"),
        ("web", "web_fetch"),
    ] {
        assert_eq!(tool(&body, g, name)["enabled"], true, "{name}");
    }
    let echo = tool(&body, "mcp:fake", "mcp__fake__echo");
    assert_eq!(echo["switchable"], true);
    assert!(!echo["summary"].as_str().unwrap().is_empty());
    assert_eq!(
        tool(&body, "mcp:fake", "mcp__fake__add_note")["read_only"],
        false
    );
    let memory = tool(&body, "korestra", "search_memory");
    assert_eq!(memory["switchable"], false);
    assert_eq!(memory["enabled"], true);
    let total = body["total"].as_u64().unwrap();
    assert_eq!(body["on"].as_u64(), Some(total));

    // Two off: one built-in, one MCP tool.
    let (status, body) = api(
        &f,
        "PUT",
        "/api/v1/tools",
        Some(json!({"switches": {"github_search_code": false, "mcp__fake__echo": false}})),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        tool(&body, "github", "github_search_code")["enabled"],
        false
    );
    assert_eq!(tool(&body, "mcp:fake", "mcp__fake__echo")["enabled"], false);
    assert_eq!(body["on"].as_u64(), Some(total - 2));
    // Korestra's own tools and names nobody has are refused.
    for name in ["search_memory", "finish", "no_such_tool", "mcp__nobody__x"] {
        let (status, refused) = api(
            &f,
            "PUT",
            "/api/v1/tools",
            Some(json!({"switches": {name: false}})),
        )
        .await;
        assert_eq!(status, 422, "{name}: {refused}");
    }

    // A chat turn: neither is offered, and calling them anyway is refused.
    let toolbox = korestra_api::mcp_servers::toolbox(&f.pg.pool, tenant)
        .await
        .expect("the server starts");
    let (svc, prompts) = model(calls_switched_off_tools);
    let live = FakeLive::default();
    let mut t = turn(&f, Some((&svc, "fake")), Some(&live), None);
    t.mcp = Some(&toolbox);
    chat_turn(t, &input("Where is the token signed?"))
        .await
        .unwrap();
    let sent = prompts.lock().unwrap().clone();
    let system = &messages_of(&sent[0])[0].1;
    assert!(!system.contains("- github_search_code {"), "not offered");
    assert!(!system.contains("- mcp__fake__echo "), "not offered");
    assert!(system.contains("- github_read_file {"), "the rest still is");
    assert!(
        system.contains("- mcp__fake__add_note "),
        "the rest still is"
    );
    // The guide says how to use a tool, argument by argument.
    assert!(
        system.contains("path — the file's path exactly as github_list_files gives it"),
        "{system}"
    );
    let results = tool_results(&sent[1]);
    for name in ["github_search_code", "mcp__fake__echo"] {
        let r = results.iter().find(|r| r["tool"] == name).unwrap();
        assert!(
            r["result"]["error"]
                .as_str()
                .unwrap_or_default()
                .contains("turned off"),
            "{r}"
        );
    }
    let calls = live.calls.lock().unwrap().clone();
    assert!(
        calls.iter().all(|c| !c.starts_with("github_search_code")),
        "GitHub was never searched: {calls:?}"
    );
    let file = results
        .iter()
        .find(|r| r["tool"] == "github_read_file")
        .unwrap();
    assert!(file["result"]["error"].is_null(), "{file}");

    // On again: offered again.
    let (status, _) = api(
        &f,
        "PUT",
        "/api/v1/tools",
        Some(json!({"switches": {"github_search_code": true}})),
    )
    .await;
    assert_eq!(status, 200);
    let (svc, prompts) = model(calls_switched_off_tools);
    chat_turn(
        turn(&f, Some((&svc, "fake")), Some(&live), None),
        &input("Where is the token signed?"),
    )
    .await
    .unwrap();
    let system = messages_of(&prompts.lock().unwrap()[0])[0].1.clone();
    assert!(system.contains("- github_search_code {"));
    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}

/// Every tool chat can be offered is in the catalog, and every switchable
/// catalog tool is offered when everything is connected and looked everywhere.
#[tokio::test]
async fn the_catalog_and_the_tools_offered_are_the_same_tools() {
    let f = fixture().await;
    // Every connector linked: Google Drive and Google Chat too.
    for (provider, config) in [
        ("google_drive", json!({"items": ["fold1"]})),
        ("google_chat", json!({"spaces": ["S1"]})),
    ] {
        sqlx::query(
            "INSERT INTO sources (tenant_id,project_id,id,provider,name,account,config,created_at,updated_at)
             VALUES ($1,$2,$3,$4,$4,'acct',$5,NOW(),NOW())",
        )
        .bind(f.ctx.tenant_id.as_uuid())
        .bind(f.project.as_uuid())
        .bind(uuid::Uuid::new_v4())
        .bind(provider)
        .bind(config)
        .execute(&f.pg.pool)
        .await
        .unwrap();
    }
    let (svc, prompts) = model(|_| answer(json!([{"text": "Hi.", "citation_ids": []}])));
    let live = FakeLive::default();
    let mut t = turn(&f, Some((&svc, "fake")), Some(&live), None);
    t.wide = true;
    chat_turn(t, &input("hello")).await.unwrap();
    let system = messages_of(&prompts.lock().unwrap()[0])[0].1.clone();
    let offered: Vec<String> = system
        .lines()
        .filter_map(|l| l.strip_prefix("- "))
        .filter_map(|l| l.split([' ', '{']).next())
        .filter(|n| n.contains('_') && !n.starts_with("mcp__"))
        .map(String::from)
        .collect();
    for name in &offered {
        assert!(
            korestra_api::tool_catalog::spec(name).is_some(),
            "{name} is offered but not in the catalog"
        );
    }
    for t in korestra_api::tool_catalog::CATALOG
        .iter()
        // run_command is offered only with somewhere to run a command and
        // someone to allow it (a stored chat's turn);
        // ask_question only with someone to answer.
        .filter(|t| {
            t.switchable
                && t.group != "web"
                && t.name != "slack_search"
                && t.name != "run_command"
                && t.name != "ask_question"
        })
    {
        assert!(
            offered.iter().any(|o| o == t.name),
            "{} is in the catalog but not offered: {offered:?}",
            t.name
        );
    }
    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}

fn drafts_a_jira_issue(prompt: &str) -> String {
    match steps_so_far(prompt) {
        0 => tools(json!([{"tool": "propose_jira_issue",
                           "args": {"project_key": "PAY", "summary": "Rotate the signing key"}}])),
        _ => answer(json!([{"text": "Drafted.", "citation_ids": []}])),
    }
}

async fn jira_drafts(f: &Fixture) -> i64 {
    sqlx::query_scalar(
        "SELECT COUNT(*) FROM chat_actions
          WHERE tenant_id = $1 AND project_id = $2 AND kind = 'create_jira_issue'",
    )
    .bind(f.ctx.tenant_id.as_uuid())
    .bind(f.project.as_uuid())
    .fetch_one(&f.pg.pool)
    .await
    .unwrap()
}

/// The write tools are
/// offered in a person's chat under their connector, only where the project
/// links a place of that kind to write to — never named by the rules; a
/// connector that cannot be read and a switch turned off take them away, and
/// a call to one not offered drafts nothing.
#[tokio::test]
async fn a_write_tool_is_offered_only_with_its_connector_and_a_place_to_write() {
    let f = fixture().await;
    // Jira (PAY) and Slack (C1) are linked; Google Drive is not.
    let live = FakeLive::default();
    let (svc, prompts) = model(drafts_a_jira_issue);
    chat_turn(
        turn(&f, Some((&svc, "fake")), Some(&live), None),
        &input("File it"),
    )
    .await
    .unwrap();
    let sent = prompts.lock().unwrap().clone();
    let system = messages_of(&sent[0])[0].1.clone();
    let jira_at = system.find("Live Jira").expect("a Jira section");
    let write_at = system.find("- propose_jira_issue {").expect("offered");
    assert!(write_at > jira_at, "listed under Jira");
    assert!(system.contains("- propose_slack_message {"));
    assert!(
        !system.contains("propose_google_doc"),
        "no Drive link, no Drive write"
    );
    assert!(tool_results(&sent[1])[0]["result"].get("error").is_none());
    assert_eq!(jira_drafts(&f).await, 1, "a card to apply");

    // Jira cannot be read here: no Jira write, and a call drafts nothing.
    let no_jira = FakeLive {
        unavailable: vec!["jira"],
        ..FakeLive::default()
    };
    let (svc, prompts) = model(drafts_a_jira_issue);
    chat_turn(
        turn(&f, Some((&svc, "fake")), Some(&no_jira), None),
        &input("File it"),
    )
    .await
    .unwrap();
    let sent = prompts.lock().unwrap().clone();
    assert!(!messages_of(&sent[0])[0].1.contains("propose_jira_issue"));
    assert!(tool_results(&sent[1])[0]["result"]["error"].is_string());
    assert_eq!(jira_drafts(&f).await, 1);

    // Turned off on the Tools page: never offered, refused when called.
    let (status, body) = api(
        &f,
        "PUT",
        "/api/v1/tools",
        Some(json!({"switches": {"propose_jira_issue": false}})),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    let (svc, prompts) = model(drafts_a_jira_issue);
    chat_turn(
        turn(&f, Some((&svc, "fake")), Some(&live), None),
        &input("File it"),
    )
    .await
    .unwrap();
    let sent = prompts.lock().unwrap().clone();
    let system = messages_of(&sent[0])[0].1.clone();
    assert!(!system.contains("propose_jira_issue"));
    assert!(system.contains("- propose_slack_message {"));
    assert!(tool_results(&sent[1])[0]["result"]["error"].is_string());
    assert_eq!(jira_drafts(&f).await, 1);

    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}
