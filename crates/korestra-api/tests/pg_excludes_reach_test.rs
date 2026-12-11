// SPDX-License-Identifier: Apache-2.0
//! Excludes reach what was already kept, and cover web pages and MCP
//! servers, on a real
//! ledger.
//!
//! - saving an exclusion withdraws the statements in memory whose every
//!   piece of evidence is from an excluded place (history kept, as a reject);
//!   a statement with evidence from elsewhere too stays;
//! - a web address (and everything under it) and an MCP server can be
//!   excluded: `web_fetch` of it and a call to that server are refused.

use axum::routing::get;
use serde_json::{json, Value};
use uuid::Uuid;

use korestra_api::chat::{chat_turn, ChatInput};
use korestra_api::web_fetch::WebFetcher;

#[path = "support/chat_fixture.rs"]
mod chat_fixture;
#[path = "../../korestra-storage/tests/pg_retrieval_harness.rs"]
mod harness;
use chat_fixture::*;

async fn revision(f: &Fixture, source: Uuid, item: &str, record: Value) -> Uuid {
    let obj = f.state.evidence.put(record.to_string().as_bytes()).unwrap();
    let rev = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO source_revisions
           (tenant_id,project_id,source_id,id,native_version,item_ref,content_hash,
            observed_timestamp,object_ref,created_at)
         VALUES ($1,$2,$3,$4,'v1',$5,$6,NOW(),$7,NOW())",
    )
    .bind(f.ctx.tenant_id.as_uuid())
    .bind(f.project.as_uuid())
    .bind(source)
    .bind(rev)
    .bind(item)
    .bind(format!("hash-{rev}"))
    .bind(obj.as_str())
    .execute(&f.pg.pool)
    .await
    .unwrap();
    rev
}

/// Publish a statement the way a reviewer does, cited to `evidence`.
async fn publish(f: &Fixture, statement: &str, evidence: &[(Uuid, &str)]) -> Uuid {
    let project = f.project.as_uuid();
    let ev: Vec<Value> = evidence
        .iter()
        .map(|(rev, quote)| json!({"revision_id": rev.to_string(), "locator": "x", "quote": quote}))
        .collect();
    let (_, created) = call(
        &f.state,
        "POST",
        &format!("/api/v1/projects/{project}/proposals"),
        Some(json!({
            "project_id": project, "title": statement, "relationship": "new",
            "candidate": {"subject": statement, "predicate": "is", "object_value": "x",
                          "statement": statement, "kind": "decision", "modality": "asserted",
                          "evidence": ev},
            "neighbor": {"subject":"","predicate":"","object_value":null,"statement":"",
                         "kind":"","modality":"","evidence":[]},
            "missing_information": []
        })),
    )
    .await;
    let id = created["id"]
        .as_str()
        .expect("proposal created")
        .to_string();
    let (status, body) = call(
        &f.state,
        "POST",
        &format!("/api/v1/projects/{project}/proposals/{id}/resolve"),
        Some(json!({"proposal_version": 1, "decision": "approve_new"})),
    )
    .await;
    assert_eq!(status.as_u16(), 200, "{body}");
    Uuid::parse_str(&id).unwrap()
}

async fn in_memory(f: &Fixture) -> Vec<String> {
    let mut v: Vec<String> = sqlx::query_scalar(
        "SELECT h.statement FROM claim_history h
          WHERE h.tenant_id=$1 AND h.project_id=$2
            AND h.claim_version = (SELECT max(x.claim_version) FROM claim_history x
                                    WHERE x.tenant_id=h.tenant_id AND x.project_id=h.project_id
                                      AND x.claim_id=h.claim_id)
            AND h.lifecycle='current' AND h.review_status='approved'",
    )
    .bind(f.ctx.tenant_id.as_uuid())
    .bind(f.project.as_uuid())
    .fetch_all(&f.pg.pool)
    .await
    .unwrap();
    v.sort();
    v
}

#[tokio::test]
async fn saving_an_exclusion_withdraws_statements_resting_only_on_it() {
    let f = fixture().await;
    let (tenant, project) = (*f.ctx.tenant_id.as_uuid(), *f.project.as_uuid());
    let payroll = revision(
        &f,
        f.slack_source,
        "slack:C777:1712345678.000100",
        json!({"kind":"slack_message","channel":"C777","ts":"1712345678.000100",
               "text":"Payroll runs on the 25th of each month."}),
    )
    .await;
    let web = korestra_api::web_fetch::ensure_web_source(&f.pg.pool, tenant, project)
        .await
        .unwrap();
    let leave = revision(
        &f,
        web,
        "web:https://intranet.example.org/hr/policy",
        json!({"kind":"web_page","url":"https://intranet.example.org/hr/policy",
               "text":"Leave requests need two weeks notice."}),
    )
    .await;
    let mcp = korestra_api::mcp_servers::ensure_mcp_source(&f.pg.pool, tenant, project)
        .await
        .unwrap();
    let wiki = revision(
        &f,
        mcp,
        "mcp:wiki:search:abc",
        json!({"kind":"mcp_result","server":"wiki","tool":"search",
               "text":"The office closes at 6pm."}),
    )
    .await;

    let only_slack = publish(
        &f,
        "Payroll runs on the 25th.",
        &[(payroll, "Payroll runs on the 25th")],
    )
    .await;
    publish(
        &f,
        "Tokens expire after one hour.",
        &[(payroll, "Payroll runs"), (f.commit_rev, "expiresIn: '1h'")],
    )
    .await;
    publish(
        &f,
        "Leave needs two weeks notice.",
        &[(leave, "two weeks notice")],
    )
    .await;
    publish(&f, "The office closes at 6pm.", &[(wiki, "closes at 6pm")]).await;

    let (status, saved) = call(
        &f.state,
        "PUT",
        &format!("/api/v1/projects/{project}/excludes"),
        Some(json!({"excludes": ["slack:C777", "https://intranet.example.org/hr/", "mcp:wiki"]})),
    )
    .await;
    assert_eq!(status.as_u16(), 200, "{saved}");
    let mut withdrawn: Vec<String> = saved["withdrawn"]
        .as_array()
        .unwrap_or_else(|| panic!("withdrawn in {saved}"))
        .iter()
        .map(|w| w["statement"].as_str().unwrap().to_string())
        .collect();
    withdrawn.sort();
    assert_eq!(
        withdrawn,
        vec![
            "Leave needs two weeks notice.",
            "Payroll runs on the 25th.",
            "The office closes at 6pm.",
        ]
    );
    assert_eq!(
        in_memory(&f).await,
        vec![
            "API clients must send the JWT in a `token` request header.".to_string(),
            "Tokens expire after one hour.".to_string(),
        ],
        "a statement with evidence from elsewhere stays"
    );
    // History is kept: the withdrawn version is a new version.
    let versions: Vec<(String, String)> = sqlx::query_as(
        "SELECT review_status, support FROM claim_history
          WHERE tenant_id = $1 AND project_id = $2 AND claim_id = $3 ORDER BY claim_version",
    )
    .bind(tenant)
    .bind(project)
    .bind(only_slack)
    .fetch_all(&f.pg.pool)
    .await
    .unwrap();
    assert_eq!(versions.first().unwrap().0, "approved");
    assert_eq!(
        versions.last().unwrap(),
        &("rejected".to_string(), "withdrawn".to_string())
    );
    // The kinds were recognised.
    let kinds: Vec<&str> = saved["excludes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["provider"].as_str().unwrap())
        .collect();
    assert_eq!(kinds, vec!["slack", "web", "mcp"]);

    // Saved again: nothing more to withdraw.
    let (_, again) = call(
        &f.state,
        "PUT",
        &format!("/api/v1/projects/{project}/excludes"),
        Some(json!({"excludes": ["slack:C777", "https://intranet.example.org/hr/", "mcp:wiki"]})),
    )
    .await;
    assert_eq!(again["withdrawn"], json!([]), "{again}");

    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}

async fn serve() -> String {
    let app = axum::Router::new()
        .route(
            "/private/doc",
            get(|| async { "PRIVATE-PAGE-MARKER: salaries for 2027" }),
        )
        .route(
            "/public/doc",
            get(|| async { "PUBLIC-PAGE-MARKER: office hours" }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    base
}

fn base_in(prompt: &str) -> String {
    let at = prompt
        .find("http://127.0.0.1:")
        .expect("the URL is in the prompt");
    prompt[at..]
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, ':' | '/' | '.'))
        .collect::<String>()
        .split('/')
        .take(3)
        .collect::<Vec<_>>()
        .join("/")
}

fn reads_both(prompt: &str) -> String {
    let base = base_in(&question_of(prompt));
    if steps_so_far(prompt) == 0 {
        return tools(json!([
            {"tool": "web_fetch", "args": {"url": format!("{base}/private/doc")}},
            {"tool": "web_fetch", "args": {"url": format!("{base}/public/doc")}},
            {"tool": "mcp__fake__echo", "args": {"text": "MCP-ECHO-MARKER"}}
        ]));
    }
    answer(json!([{"text": "Done.", "citation_ids": []}]))
}

#[tokio::test]
async fn an_excluded_web_address_and_mcp_server_are_never_read() {
    let f = fixture().await;
    let base = serve().await;
    korestra_api::connections::use_memory_secrets();
    korestra_api::mcp_servers::save(
        &f.pg.pool,
        *f.ctx.tenant_id.as_uuid(),
        &json!({"mcpServers": {"fake": {
            "command": "python3",
            "args": [format!(
                "{}/../korestra-mcp-client/tests/support/fake_stdio_server.py",
                env!("CARGO_MANIFEST_DIR")
            )],
        }}}),
    )
    .await
    .unwrap();
    let (status, saved) = call(
        &f.state,
        "PUT",
        &format!("/api/v1/projects/{}/excludes", f.project.as_uuid()),
        Some(json!({"excludes": [format!("{base}/private/"), "mcp:fake"]})),
    )
    .await;
    assert_eq!(status.as_u16(), 200, "{saved}");

    let toolbox = korestra_api::mcp_servers::toolbox(&f.pg.pool, *f.ctx.tenant_id.as_uuid())
        .await
        .expect("configured");
    let web = WebFetcher::new(true);
    let (svc, prompts) = model(reads_both);
    let mut t = turn(&f, Some((&svc, "fake")), None, None);
    t.web = Some(&web);
    t.mcp = Some(&toolbox);
    chat_turn(
        t,
        &ChatInput {
            message: format!("What do {base}/private/doc and {base}/public/doc say?"),
            history: vec![],
            include_sources: true,
            include_pending: false,
        },
    )
    .await
    .unwrap();
    let sent = prompts.lock().unwrap().clone();
    let results = serde_json::to_string(&tool_results(sent.last().unwrap())).unwrap();
    assert!(!results.contains("PRIVATE-PAGE-MARKER"), "{results}");
    assert!(results.contains("PUBLIC-PAGE-MARKER"), "{results}");
    assert!(!results.contains("echo: MCP-ECHO-MARKER"), "{results}");
    assert!(results.contains("excluded by this project"), "{results}");

    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}
