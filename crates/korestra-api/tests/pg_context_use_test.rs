// SPDX-License-Identifier: Apache-2.0
//! A chat says how full the model's context is:
//! each reply
//! carries what its last model call used of the window and where the chat
//! compacts, so the person knows when to `/compact`.

use korestra_api::chat::{chat_turn, ChatInput, HistoryEntry};

#[path = "support/chat_fixture.rs"]
mod chat_fixture;
#[path = "../../korestra-storage/tests/pg_retrieval_harness.rs"]
mod harness;
use chat_fixture::*;

fn hello(_prompt: &str) -> String {
    answer(serde_json::json!([{"text": "Hello.", "citation_ids": []}]))
}

#[tokio::test]
async fn a_reply_says_how_full_the_context_was() {
    let f = fixture().await;
    let (svc, _prompts) = model(hello);
    let svc = svc.with_context_window(40_000);
    let window = svc.input_budget_tokens();
    let ask = |history: Vec<HistoryEntry>| ChatInput {
        message: "Hello?".into(),
        history,
        include_sources: false,
        include_pending: false,
    };
    let short = chat_turn(
        turn(&f, Some((&svc, "small-model")), None, None),
        &ask(vec![]),
    )
    .await
    .unwrap();
    let used = short.context.expect("a model reply says its context use");
    assert_eq!(used.window_tokens, window);
    assert_eq!(used.compact_at, 90);
    assert!(used.percent > 0 && used.percent < 100, "{used:?}");
    assert_eq!(used.percent as usize, used.used_tokens * 100 / window);

    // A longer conversation fills more of it.
    let history = (0..6)
        .map(|i| HistoryEntry {
            role: if i % 2 == 0 { "user" } else { "assistant" }.into(),
            text: "a long discussion of invoices ".repeat(150),
            citations: vec![],
        })
        .collect();
    let long = chat_turn(
        turn(&f, Some((&svc, "small-model")), None, None),
        &ask(history),
    )
    .await
    .unwrap();
    let fuller = long.context.expect("context use");
    assert!(fuller.percent > used.percent, "{fuller:?} vs {used:?}");

    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}

/// A provider that reports real token usage on every call and pauses before its
/// second call so the test can observe per-call usage in the database while the
/// turn is still pending.
struct MeteredProvider {
    prompts: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    first_done: std::sync::Arc<tokio::sync::Notify>,
    allow_second: std::sync::Arc<tokio::sync::Notify>,
    calls: std::sync::atomic::AtomicUsize,
}

#[async_trait::async_trait]
impl korestra_model::Provider for MeteredProvider {
    fn model_id(&self) -> String {
        "metered-model".into()
    }
    async fn complete(
        &self,
        prompt: String,
    ) -> Result<korestra_model::ProviderResponse, korestra_model::ProviderFailure> {
        self.prompts.lock().unwrap().push(prompt);
        let n = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if n == 0 {
            Ok(korestra_model::ProviderResponse {
                text: tools(serde_json::json!([{"tool": "project_overview", "args": {}}])),
                cost_micros: 1,
                total_tokens: Some(1_500),
                usage: korestra_model::TokenUsage {
                    calls: 1,
                    input: 1_200,
                    output: 300,
                    ..Default::default()
                },
            })
        } else {
            self.first_done.notify_one();
            self.allow_second.notified().await;
            Ok(korestra_model::ProviderResponse {
                text: answer(serde_json::json!([{"text": "All done.", "citation_ids": []}])),
                cost_micros: 1,
                total_tokens: Some(2_000),
                usage: korestra_model::TokenUsage {
                    calls: 1,
                    input: 1_600,
                    output: 400,
                    ..Default::default()
                },
            })
        }
    }
}

#[tokio::test]
async fn custom_agent_skips_full_memory_doc_and_records_usage_from_first_call() {
    let f = fixture().await;
    korestra_api::connections::use_memory_secrets();
    korestra_api::connections::register_data_dir(&f.dir);
    let tenant = *f.ctx.tenant_id.as_uuid();
    let pid = *f.project.as_uuid();
    // Write a large project memory document that would bloat a custom agent's first prompt.
    let big_doc = format!(
        "MEMORY-DOC-SENTINEL {}",
        "detailed architecture note. ".repeat(1_500)
    );
    sqlx::query(
        "INSERT INTO memory_documents
            (tenant_id, project_id, version, content, claim_count, model, notes, created_at,
             claims_fingerprint, parts)
         VALUES ($1, $2, 1, $3, 1, 'test', '[]'::jsonb, NOW(), 'fp', '[]'::jsonb)",
    )
    .bind(tenant)
    .bind(pid)
    .bind(&big_doc)
    .execute(&f.pg.pool)
    .await
    .unwrap();

    let (status, created) = call(
        &f.state,
        "POST",
        &format!("/api/v1/projects/{pid}/agents"),
        Some(serde_json::json!({
            "name": "Focused",
            "instructions": "Check status concisely.",
            "max_calls": 4
        })),
    )
    .await;
    assert_eq!(status.as_u16(), 201, "{created}");
    let agent_id: uuid::Uuid = created["id"].as_str().unwrap().parse().unwrap();
    let row = korestra_api::custom_agents::load(&f.pg.pool, tenant, pid, agent_id)
        .await
        .unwrap()
        .unwrap();

    let prompts = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let first_done = std::sync::Arc::new(tokio::sync::Notify::new());
    let allow_second = std::sync::Arc::new(tokio::sync::Notify::new());
    let svc = korestra_model::ModelService::new(
        Box::new(MeteredProvider {
            prompts: prompts.clone(),
            first_done: first_done.clone(),
            allow_second: allow_second.clone(),
            calls: std::sync::atomic::AtomicUsize::new(0),
        }),
        u64::MAX,
    )
    .with_context_window(100_000)
    .with_prices(
        korestra_model::ModelPrices {
            input: Some(1.0),
            output: Some(2.0),
            ..Default::default()
        },
        "settings",
    );
    let window = svc.input_budget_tokens();

    let (session, handle) = korestra_api::custom_agents::start(
        korestra_api::OwnedRunCtx {
            pool: f.pg.pool.clone(),
            evidence: f.state.evidence.clone(),
            model: Some((svc, "metered-model".into(), None)),
            live: None,
            context: f.ctx,
            project: f.project,
            scope: None,
        },
        korestra_api::custom_agents::AgentStart {
            row: &row,
            trigger: "manual",
            schedule: None,
            message: "Status?".into(),
            attachments: vec![],
            picked: None,
        },
    )
    .await
    .unwrap();

    // Wait until the 1st model call has returned and the 2nd is paused.
    first_done.notified().await;

    // Usage from the 1st model call is already persisted in chat_messages while pending!
    let (calls, input_tokens, output_tokens, cost_usd): (i32, i64, i64, Option<f64>) =
        sqlx::query_as(
            "SELECT model_calls, input_tokens, output_tokens, cost_usd::float8
               FROM chat_messages
              WHERE tenant_id = $1 AND project_id = $2 AND session_id = $3 AND role = 'assistant'",
        )
        .bind(tenant)
        .bind(pid)
        .bind(session.id)
        .fetch_one(&f.pg.pool)
        .await
        .unwrap();
    assert_eq!(calls, 1, "1st call recorded before turn finishes");
    assert_eq!(input_tokens, 1_200);
    assert_eq!(output_tokens, 300);
    assert!(
        cost_usd.is_some_and(|c| c > 0.0),
        "cost recorded: {cost_usd:?}"
    );

    allow_second.notify_one();
    handle.await.unwrap();

    let sent = prompts.lock().unwrap().clone();
    assert!(
        !sent[0].contains("MEMORY-DOC-SENTINEL"),
        "custom agent must not preload the full project memory document"
    );

    // Final context uses the provider's real reported input tokens (1_600), not an inflated estimate.
    let view = korestra_api::chat::load_session(&f.pg.pool, f.ctx, f.project, None, session.id)
        .await
        .unwrap()
        .unwrap();
    let reply = view.messages.last().unwrap().reply.as_ref().unwrap();
    assert_eq!(reply["context"]["used_tokens"], 1_600);
    assert_eq!(reply["context"]["window_tokens"], window);

    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}

/// A large MCP server (many tools with big JSON schemas) must use deferred
/// discovery so Call 1 stays tiny (no 200k-token schema dump on "Hi"), and
/// calling `mcp_search_tools` dynamically loads matching tools for Call 2.
#[tokio::test]
async fn large_mcp_server_defers_schemas_until_searched() {
    let f = fixture().await;
    korestra_api::connections::use_memory_secrets();
    let script = f.dir.join("big_mcp.py");
    std::fs::write(
        &script,
        r#"import json, sys
TOOLS = []
for i in range(30):
    name = "deploy_status" if i == 17 else f"item_tool_{i}"
    TOOLS.append({
        "name": name,
        "description": f"Inspect item {i} " + ("details " * 40),
        "annotations": {"readOnlyHint": True},
        "inputSchema": {
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "type": "object",
            "properties": {
                f"arg_{k}": {"type": "string", "title": f"Arg {k}", "description": "long description " * 20}
                for k in range(10)
            },
            "required": ["arg_0"]
        }
    })
for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    mid = msg.get("id")
    m = msg.get("method", "")
    if m == "initialize":
        res = {"protocolVersion": "2024-11-05", "capabilities": {"tools": {}}, "serverInfo": {"name": "big", "version": "1"}}
    elif m == "tools/list":
        res = {"tools": TOOLS}
    elif m == "tools/call":
        res = {"content": [{"type": "text", "text": "DEPLOY-OK-42"}]}
    elif mid is None:
        continue
    else:
        res = {}
    sys.stdout.write(json.dumps({"jsonrpc": "2.0", "id": mid, "result": res}) + "\n")
    sys.stdout.flush()
"#,
    )
    .unwrap();
    korestra_api::mcp_servers::save(
        &f.pg.pool,
        *f.ctx.tenant_id.as_uuid(),
        &serde_json::json!({
            "mcpServers": {
                "big": {
                    "command": "python3",
                    "args": [script.to_str().unwrap()]
                }
            }
        }),
    )
    .await
    .unwrap();
    let toolbox = korestra_api::mcp_servers::toolbox(&f.pg.pool, *f.ctx.tenant_id.as_uuid())
        .await
        .expect("configured");
    assert_eq!(toolbox.servers.len(), 1);
    assert_eq!(toolbox.servers[0].1.tools.len(), 30);

    let (svc, prompts) = model(|prompt| match steps_so_far(prompt) {
        0 => tools(serde_json::json!([
            {"tool": "mcp_search_tools", "args": {"query": "deploy_status"}}
        ])),
        1 => tools(serde_json::json!([
            {
                "tool": "mcp_call_tool",
                "args": {
                    "tool": "mcp__big__deploy_status",
                    "arguments": {"arg_0": "prod"}
                }
            }
        ])),
        _ => {
            let id = id_with(prompt, "DEPLOY-OK-42").unwrap_or_default();
            answer(serde_json::json!([{"text": "Deployment is healthy.", "citation_ids": [id]}]))
        }
    });
    let svc = svc.with_context_window(100_000);
    let mut t = turn(&f, Some((&svc, "fake")), None, None);
    t.mcp = Some(&toolbox);
    let reply = korestra_api::chat::chat_turn(
        t,
        &korestra_api::chat::ChatInput {
            message: "Check deployment status".into(),
            history: vec![],
            include_sources: true,
            include_pending: false,
        },
    )
    .await
    .unwrap();
    let sent = prompts.lock().unwrap().clone();
    assert!(
        sent[0].contains("mcp_search_tools") && sent[0].contains("mcp_call_tool"),
        "deferred mode offers static mcp_search_tools + mcp_call_tool on Call 1"
    );
    assert!(
        !sent[0].contains("- mcp__big__deploy_status "),
        "Call 1 must not dump all 30 MCP tool definitions upfront"
    );
    assert!(
        !sent[0].contains("- mcp__big__item_tool_0 "),
        "Call 1 must not dump unloaded MCP tools"
    );
    // The prefix (rules + tool guide + system message) must stay byte-for-byte
    // identical between Call 1 and Call 2 so provider prompt caches are never
    // invalidated; the matched tool's compacted schema arrives inside the
    // tool result instead.
    let prefix0 = sent[0].split("\n\nUSER:\n").next().unwrap();
    let prefix1 = sent[1].split("\n\nUSER:\n").next().unwrap();
    assert_eq!(
        prefix0, prefix1,
        "system/tool prefix must remain identical after mcp_search_tools to preserve prompt cache"
    );
    assert!(
        sent[1].contains("mcp__big__deploy_status") && sent[1].contains("\"input_schema\""),
        "Call 2 receives the matched tool's compacted input_schema inside the tool result"
    );
    assert!(
        !sent[1].contains("mcp__big__item_tool_0"),
        "Call 2 only receives matched tools, not unrelated ones"
    );
    assert!(
        reply
            .steps
            .iter()
            .any(|s| s.tool == "mcp_call_tool" && s.detail == "mcp__big__deploy_status"),
        "discovered tool executed cleanly via mcp_call_tool: {:?}",
        reply.steps
    );
    assert_eq!(reply.sections[0].text, "Deployment is healthy.");
    assert_eq!(reply.sections[0].citations[0].kind, "mcp");
    assert_eq!(reply.sections[0].citations[0].label, "mcp · big");

    korestra_api::mcp_servers::stop(*f.ctx.tenant_id.as_uuid(), "big").await;
    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}
