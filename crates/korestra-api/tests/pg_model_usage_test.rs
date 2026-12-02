// SPDX-License-Identifier: Apache-2.0
//! Tokens and cost of every agent run, chat reply and memory rewrite,
//! shown for each agent run and each chat, priced for input, output, cache
//! reads and cache writes.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde_json::{json, Value};
use uuid::Uuid;

use korestra_api::chat::{create_session, start_turn, TurnOptions};
use korestra_api::project_agent::{run_project_agent, RunOptions};
use korestra_model::{
    ModelPrices, ModelService, Provider, ProviderFailure, ProviderResponse, TokenUsage,
};

#[path = "support/chat_fixture.rs"]
mod chat_fixture;
#[path = "../../korestra-storage/tests/pg_retrieval_harness.rs"]
mod harness;
use chat_fixture::*;

/// Every call reports the same usage: 10 000 input tokens, of which 4 000
/// read from the cache and 1 000 written to it, and 500 output tokens.
const PER_CALL: TokenUsage = TokenUsage {
    calls: 1,
    input: 10_000,
    cache_read: 4_000,
    cache_write: 1_000,
    cache_write_1h: 0,
    output: 500,
};

/// $2 input, $8 output, $0.50 cache read, $2.50 cache write per million:
/// 5 000 × 2 + 4 000 × 0.5 + 1 000 × 2.5 + 500 × 8 = 18 500 per million.
const PRICES: ModelPrices = ModelPrices {
    input: Some(2.0),
    output: Some(8.0),
    cache_read: Some(0.5),
    cache_write: Some(2.5),
    cache_write_1h: None,
};
const COST_PER_CALL: f64 = 0.0185;

struct Metered {
    respond: fn(&str) -> String,
    prompts: Arc<Mutex<Vec<String>>>,
}

#[async_trait]
impl Provider for Metered {
    fn model_id(&self) -> String {
        "metered-fake".into()
    }
    async fn complete(&self, prompt: String) -> Result<ProviderResponse, ProviderFailure> {
        let text = (self.respond)(&prompt);
        self.prompts.lock().unwrap().push(prompt);
        Ok(ProviderResponse {
            text,
            cost_micros: 1,
            total_tokens: Some(10_500),
            usage: PER_CALL,
        })
    }
}

fn metered(
    respond: fn(&str) -> String,
    prices: Option<(ModelPrices, &'static str)>,
) -> ModelService {
    let svc = ModelService::new(
        Box::new(Metered {
            respond,
            prompts: Arc::default(),
        }),
        u64::MAX,
    );
    match prices {
        Some((p, source)) => svc.with_prices(p, source),
        None => svc,
    }
}

fn close(v: &Value, want: f64) -> bool {
    v.as_f64().is_some_and(|x| (x - want).abs() < 1e-9)
}

fn read_then_finish(prompt: &str) -> String {
    if steps_so_far(prompt) == 0 {
        tools(json!([{"tool": "search_memory", "args": {"query": "tokens"}}]))
    } else {
        tools(json!([{"tool": "finish", "args": {"summary": "done"}}]))
    }
}

fn cite_claim(prompt: &str) -> String {
    if steps_so_far(prompt) == 0 {
        return tools(json!([{"tool": "search_memory", "args": {"query": "JWT token header"}}]));
    }
    let found = id_with(prompt, "`token` request header");
    answer(json!([{"text": "Tokens go in a `token` header.",
                   "citation_ids": found.into_iter().collect::<Vec<_>>()}]))
}

async fn run_agent(f: &Fixture, svc: &ModelService) -> korestra_api::project_agent::AgentRunReport {
    run_project_agent(
        korestra_api::RunCtx {
            pool: &f.pg.pool,
            evidence: &f.state.evidence,
            model: svc,
            model_name: "metered-fake",
            live: Some(&FakeLive::default()),
            context: f.ctx,
            project: *f.project.as_uuid(),
        },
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
        },
    )
    .await
    .unwrap()
}

async fn chat_once(f: &Fixture, svc: ModelService, question: &str) -> (Uuid, Value) {
    let s = create_session(&f.pg.pool, f.ctx, f.project, question)
        .await
        .unwrap();
    start_turn(
        korestra_api::OwnedRunCtx {
            pool: f.pg.pool.clone(),
            evidence: f.state.evidence.clone(),
            model: (Some((svc, "metered-fake".into()))).map(|(m, n)| (m, n, None)),
            live: None,
            context: f.ctx,
            project: f.project,
            scope: None,
        },
        s.id,
        question.into(),
        TurnOptions {
            include_sources: true,
            include_pending: false,
        },
    )
    .await
    .unwrap()
    .await
    .unwrap();
    let (status, view) = call(
        &f.state,
        "GET",
        &format!("/api/v1/projects/{}/chats/{}", f.project, s.id),
        None,
    )
    .await;
    assert_eq!(status.as_u16(), 200, "{view}");
    (s.id, view)
}

#[tokio::test]
async fn each_agent_run_records_its_tokens_and_cost() {
    let f = fixture().await;
    let svc = metered(read_then_finish, Some((PRICES, "settings")));
    let report = run_agent(&f, &svc).await;
    assert_eq!(report.status, "done", "{report:?}");
    let calls = report.model_calls as u64;
    assert!(calls >= 2);
    assert_eq!(report.usage.usage.input, 10_000 * calls);
    assert!(close(
        &json!(report.usage.cost_usd),
        COST_PER_CALL * calls as f64
    ));

    let (input, read, write, output, cost, source): (i64, i64, i64, i64, Option<f64>, String) =
        sqlx::query_as(
            "SELECT input_tokens, cache_read_tokens, cache_write_tokens, output_tokens,
                    cost_usd::float8, price_source
               FROM agent_runs WHERE tenant_id = $1 AND id = $2",
        )
        .bind(f.ctx.tenant_id.as_uuid())
        .bind(report.id)
        .fetch_one(&f.pg.pool)
        .await
        .unwrap();
    let c = calls as i64;
    assert_eq!(
        (input, read, write, output),
        (10_000 * c, 4_000 * c, 1_000 * c, 500 * c)
    );
    assert!(close(&json!(cost), COST_PER_CALL * calls as f64));
    assert_eq!(source, "settings");

    // The Agent card shows it.
    let (_, runs) = call(
        &f.state,
        "GET",
        &format!("/api/v1/projects/{}/agent/runs", f.project),
        None,
    )
    .await;
    let run = &runs["runs"][0];
    assert!(
        close(&run["cost_usd"], COST_PER_CALL * calls as f64),
        "{run}"
    );
    assert_eq!(run["cache_write_tokens"], 1_000 * c, "{run}");
    assert_eq!(run["price_source"], "settings");

    // Unpriced: the tokens are kept, the cost is unknown — never a guess.
    let unpriced = metered(read_then_finish, None);
    let report = run_agent(&f, &unpriced).await;
    let (tokens, cost, source): (i64, Option<f64>, String) = sqlx::query_as(
        "SELECT input_tokens, cost_usd::float8, price_source FROM agent_runs
          WHERE tenant_id = $1 AND id = $2",
    )
    .bind(f.ctx.tenant_id.as_uuid())
    .bind(report.id)
    .fetch_one(&f.pg.pool)
    .await
    .unwrap();
    assert!(tokens > 0);
    assert_eq!((cost, source.as_str()), (None, "unknown"));
    f.pg.pool.close().await;
}

#[tokio::test]
async fn each_chat_reply_shows_its_cost_and_the_usage_page_totals_runs_and_chats() {
    let f = fixture().await;
    let (session, view) = chat_once(
        &f,
        metered(cite_claim, Some((PRICES, "provider"))),
        "How are tokens sent?",
    )
    .await;
    let reply = &view["messages"][1];
    assert_eq!(reply["role"], "assistant");
    let usage = &reply["reply"]["usage"];
    assert_eq!(usage["model"], "metered-fake", "{reply}");
    let calls = usage["usage"]["calls"].as_u64().unwrap();
    assert!(calls >= 2, "{usage}");
    assert_eq!(usage["usage"]["cache_read"], 4_000 * calls);
    assert!(
        close(&usage["cost_usd"], COST_PER_CALL * calls as f64),
        "{usage}"
    );
    assert_eq!(usage["price_source"], "provider");
    let (tokens, cost): (i64, Option<f64>) = sqlx::query_as(
        "SELECT output_tokens, cost_usd::float8 FROM chat_messages
          WHERE tenant_id = $1 AND session_id = $2 AND role = 'assistant'",
    )
    .bind(f.ctx.tenant_id.as_uuid())
    .bind(session)
    .fetch_one(&f.pg.pool)
    .await
    .unwrap();
    assert_eq!(tokens, 500 * calls as i64);
    assert!(close(&json!(cost), COST_PER_CALL * calls as f64));

    let run = run_agent(&f, &metered(read_then_finish, Some((PRICES, "settings")))).await;

    // Another person's chat in the same project is not on this person's page.
    let other = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO chat_sessions (tenant_id, project_id, id, principal_id, title, created_at, updated_at)
         VALUES ($1, $2, $3, $4, 'Someone else', NOW(), NOW())",
    )
    .bind(f.ctx.tenant_id.as_uuid())
    .bind(f.project.as_uuid())
    .bind(other)
    .bind(Uuid::new_v4())
    .execute(&f.pg.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO chat_messages (tenant_id, project_id, session_id, seq, role, status, text,
                                    created_at, updated_at, model, model_calls, input_tokens,
                                    cost_usd, price_source)
         VALUES ($1, $2, $3, 2, 'assistant', 'complete', 'x', NOW(), NOW(), 'm', 1, 99, 5, 'settings')",
    )
    .bind(f.ctx.tenant_id.as_uuid())
    .bind(f.project.as_uuid())
    .bind(other)
    .execute(&f.pg.pool)
    .await
    .unwrap();

    let (status, page) = call(
        &f.state,
        "GET",
        &format!("/api/v1/usage?project={}", f.project),
        None,
    )
    .await;
    assert_eq!(status.as_u16(), 200, "{page}");
    let runs = page["agent_runs"].as_array().unwrap();
    assert_eq!(runs.len(), 1, "{page}");
    assert_eq!(runs[0]["id"], run.id.to_string());
    let chats = page["chats"].as_array().unwrap();
    assert_eq!(chats.len(), 1, "only the caller's own chats: {page}");
    assert_eq!(chats[0]["title"], "How are tokens sent?");
    assert!(close(&chats[0]["cost_usd"], COST_PER_CALL * calls as f64));
    let total = COST_PER_CALL * (calls + run.model_calls as u64) as f64;
    assert!(close(&page["totals"]["cost_usd"], total), "{page}");
    assert_eq!(
        page["totals"]["input_tokens"],
        10_000 * (calls + run.model_calls as u64)
    );
    assert_eq!(page["totals"]["unpriced"], 0);
    f.pg.pool.close().await;
}

#[tokio::test]
async fn a_memory_rewrite_after_submit_records_what_it_cost() {
    let f = fixture().await;
    let submission = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO review_submissions (tenant_id, project_id, id, actor_id, items, status, created_at)
         VALUES ($1, $2, $3, $4, '[]'::jsonb, 'queued', NOW())",
    )
    .bind(f.ctx.tenant_id.as_uuid())
    .bind(f.project.as_uuid())
    .bind(submission)
    .bind(f.ctx.principal_id.as_uuid())
    .execute(&f.pg.pool)
    .await
    .unwrap();
    let svc = metered(
        |_| "# Project\n\nTokens go in a `token` header. [M1]".into(),
        Some((PRICES, "settings")),
    );
    korestra_api::inbox::apply_submission(
        &f.pg.pool,
        Some((&svc, "metered-fake")),
        *f.ctx.tenant_id.as_uuid(),
        *f.project.as_uuid(),
        submission,
        None,
        false,
    )
    .await
    .unwrap();
    let (calls, input, cost, model): (i32, i64, Option<f64>, Option<String>) = sqlx::query_as(
        "SELECT model_calls, input_tokens, cost_usd::float8, model FROM review_submissions
          WHERE tenant_id = $1 AND id = $2",
    )
    .bind(f.ctx.tenant_id.as_uuid())
    .bind(submission)
    .fetch_one(&f.pg.pool)
    .await
    .unwrap();
    assert!(calls >= 1);
    assert_eq!(input, 10_000 * calls as i64);
    assert!(close(&json!(cost), COST_PER_CALL * calls as f64));
    assert_eq!(model.as_deref(), Some("metered-fake"));

    let (_, page) = call(
        &f.state,
        "GET",
        &format!("/api/v1/usage?project={}", f.project),
        None,
    )
    .await;
    assert_eq!(
        page["memory_rewrites"][0]["id"],
        submission.to_string(),
        "{page}"
    );
    f.pg.pool.close().await;
}

/// A cheap model's call costs millionths of a dollar: the stored cost keeps
/// them (the first schema kept 8 decimals and rounded a live run's cost).
#[tokio::test]
async fn a_cost_of_a_fraction_of_a_cent_is_kept_exactly() {
    let f = fixture().await;
    let run = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO agent_runs (tenant_id, project_id, id, trigger, status, model, search_mode,
                                 started_by, started_at, instructions)
         VALUES ($1, $2, $3, 'manual', 'done', 'm', 'links', $4, NOW(), '')",
    )
    .bind(f.ctx.tenant_id.as_uuid())
    .bind(f.project.as_uuid())
    .bind(run)
    .bind(f.ctx.principal_id.as_uuid())
    .execute(&f.pg.pool)
    .await
    .unwrap();
    // 2 048 cache-read tokens at $0.006/M and 2 408 input at $0.30/M, 340
    // output at $1.20/M: $0.001142688 (the live drill's first run).
    let prices = ModelPrices {
        input: Some(0.3),
        output: Some(1.2),
        cache_read: Some(0.006),
        cache_write: None,
        cache_write_1h: None,
    };
    let usage = TokenUsage {
        calls: 2,
        input: 4_456,
        cache_read: 2_048,
        cache_write: 0,
        cache_write_1h: 0,
        output: 340,
    };
    let spend = korestra_api::model_usage::Spend {
        model: "m".into(),
        usage,
        cost_usd: prices.cost(&usage),
        price_source: "provider".into(),
    };
    korestra_api::model_usage::record_run(&f.pg.pool, *f.ctx.tenant_id.as_uuid(), run, &spend)
        .await
        .unwrap();
    let stored: f64 = sqlx::query_scalar("SELECT cost_usd::float8 FROM agent_runs WHERE id = $1")
        .bind(run)
        .fetch_one(&f.pg.pool)
        .await
        .unwrap();
    assert!((stored - 0.001142688).abs() < 1e-12, "{stored}");
    f.pg.pool.close().await;
}

/// Each table of the Usage screen is paged on its own, and the totals count every run of the period, not only the rows
/// shown (they were summed from at most 500 rows).
#[tokio::test]
async fn usage_lists_are_paged_and_totals_count_the_whole_period() {
    let f = fixture().await;
    for i in 0..30i64 {
        sqlx::query(
            "INSERT INTO agent_runs (tenant_id, project_id, id, trigger, status, model, search_mode,
                                     started_by, started_at, instructions, model_calls,
                                     input_tokens, output_tokens, cost_usd, price_source)
             VALUES ($1, $2, $3, 'manual', 'done', 'm', 'links', $4,
                     NOW() - make_interval(mins => $5::int), '', 1, 1000, 10, 0.5, 'settings')",
        )
        .bind(f.ctx.tenant_id.as_uuid())
        .bind(f.project.as_uuid())
        .bind(Uuid::new_v4())
        .bind(f.ctx.principal_id.as_uuid())
        .bind(i as i32)
        .execute(&f.pg.pool)
        .await
        .unwrap();
    }
    let (status, page) = call(
        &f.state,
        "GET",
        &format!(
            "/api/v1/usage?project={}&page_size=10&runs_page=2",
            f.project
        ),
        None,
    )
    .await;
    assert_eq!(status.as_u16(), 200, "{page}");
    assert_eq!(page["agent_runs"].as_array().unwrap().len(), 10, "{page}");
    assert_eq!(page["pages"]["agent_runs"]["total"], 30, "{page}");
    assert_eq!(page["pages"]["agent_runs"]["page"], 2);
    assert_eq!(page["pages"]["agent_runs"]["page_size"], 10);
    // The third page holds the oldest ten (started 20–29 minutes ago).
    let oldest: Vec<String> = page["agent_runs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["started_at"].as_str().unwrap().to_string())
        .collect();
    let (_, first) = call(
        &f.state,
        "GET",
        &format!("/api/v1/usage?project={}&page_size=10", f.project),
        None,
    )
    .await;
    let newest = first["agent_runs"][0]["started_at"].as_str().unwrap();
    assert!(oldest.iter().all(|t| t.as_str() < newest), "{oldest:?}");
    // Totals over all thirty, whatever page is shown.
    assert_eq!(page["by_kind"]["agent_runs"]["count"], 30, "{page}");
    assert_eq!(page["totals"]["input_tokens"], 30_000);
    assert!(close(&page["totals"]["cost_usd"], 15.0), "{page}");
    // A page past the end is empty, not an error.
    let (status, past) = call(
        &f.state,
        "GET",
        &format!(
            "/api/v1/usage?project={}&page_size=10&runs_page=9",
            f.project
        ),
        None,
    )
    .await;
    assert_eq!(status.as_u16(), 200);
    assert_eq!(past["agent_runs"].as_array().unwrap().len(), 0);
    assert_eq!(past["pages"]["agent_runs"]["total"], 30);
    f.pg.pool.close().await;
}

/// Usage is shown per day in the person's time zone, or for any range of
/// time they choose, to the minute:
/// each day of the caller's time zone is one row, a
/// period starts at that zone's midnight, and any range of timestamps can be
/// asked for, to the minute.
#[tokio::test]
async fn usage_is_counted_per_day_of_the_callers_time_zone_and_in_any_range() {
    let f = fixture().await;
    let (tenant, project, me) = (
        *f.ctx.tenant_id.as_uuid(),
        *f.project.as_uuid(),
        *f.ctx.principal_id.as_uuid(),
    );
    let run_at = |at: &'static str, cost: f64| {
        let pool = f.pg.pool.clone();
        async move {
            sqlx::query(
                "INSERT INTO agent_runs (tenant_id, project_id, id, trigger, status, model, search_mode,
                                         started_by, started_at, instructions, model_calls,
                                         input_tokens, output_tokens, cost_usd, price_source)
                 VALUES ($1, $2, $3, 'manual', 'done', 'm', 'links', $4, $5::timestamptz, '', 1,
                         1000, 10, $6::float8::numeric, 'settings')",
            )
            .bind(tenant)
            .bind(project)
            .bind(Uuid::new_v4())
            .bind(me)
            .bind(at)
            .bind(cost)
            .execute(&pool)
            .await
            .unwrap();
        }
    };
    // 26 Oct 20:00 UTC is 27 Oct 01:30 in Kolkata; 17:00 UTC is 22:30 there.
    run_at("2024-10-26T20:00:00Z", 1.0).await;
    run_at("2024-10-26T17:00:00Z", 2.0).await;
    run_at("2024-10-27T09:15:00Z", 4.0).await;
    // One of the caller's chat replies and one memory rewrite, the same day.
    let session = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO chat_sessions (tenant_id, project_id, id, principal_id, title, created_at, updated_at)
         VALUES ($1, $2, $3, $4, 'Mine', '2024-10-27T03:00:00Z', '2024-10-27T03:00:00Z')",
    )
    .bind(tenant)
    .bind(project)
    .bind(session)
    .bind(me)
    .execute(&f.pg.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO chat_messages (tenant_id, project_id, session_id, seq, role, status, text,
                                    created_at, updated_at, model, model_calls, input_tokens,
                                    cost_usd, price_source)
         VALUES ($1, $2, $3, 2, 'assistant', 'complete', 'x', '2024-10-27T03:00:00Z',
                 '2024-10-27T03:00:00Z', 'm', 2, 500, 0.25, 'settings')",
    )
    .bind(tenant)
    .bind(project)
    .bind(session)
    .execute(&f.pg.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO review_submissions (tenant_id, project_id, id, actor_id, items, status, created_at,
                                         model, model_calls, input_tokens, cost_usd, price_source)
         VALUES ($1, $2, $3, $4, '[]'::jsonb, 'queued', '2024-10-27T04:00:00Z', 'm', 1, 300,
                 0.5, 'settings')",
    )
    .bind(tenant)
    .bind(project)
    .bind(Uuid::new_v4())
    .bind(me)
    .execute(&f.pg.pool)
    .await
    .unwrap();

    let usage = |q: String| {
        let state = f.state.clone();
        async move {
            call(
                &state,
                "GET",
                &format!("/api/v1/usage?project={project}&{q}"),
                None,
            )
            .await
        }
    };
    let days = |page: &Value| -> Vec<(String, i64, i64, i64, f64)> {
        page["by_day"]
            .as_array()
            .unwrap_or_else(|| panic!("no by_day: {page}"))
            .iter()
            .map(|d| {
                (
                    d["day"].as_str().unwrap().to_string(),
                    d["agent_runs"].as_i64().unwrap(),
                    d["chat_replies"].as_i64().unwrap(),
                    d["memory_rewrites"].as_i64().unwrap(),
                    d["cost_usd"].as_f64().unwrap(),
                )
            })
            .collect()
    };
    let range = "from=2024-10-26T00:00:00Z&to=2024-10-28T00:00:00Z";

    // Days of Kolkata, newest first.
    let (status, page) = usage(format!("{range}&tz=Asia/Kolkata")).await;
    assert_eq!(status.as_u16(), 200, "{page}");
    assert_eq!(
        days(&page),
        vec![
            ("2024-10-27".into(), 2, 1, 1, 5.75),
            ("2024-10-26".into(), 1, 0, 0, 2.0)
        ],
        "{page}"
    );
    assert_eq!(page["range"]["time_zone"], "Asia/Kolkata", "{page}");
    assert!(close(&page["by_day"][0]["chats_cost_usd"], 0.25), "{page}");
    assert!(close(&page["totals"]["cost_usd"], 7.75), "{page}");
    // Chrome reports India as the former name `Asia/Calcutta`, which a
    // server's tzdata may leave out: it is counted as Asia/Kolkata.
    let (status, page) = usage(format!("{range}&tz=Asia/Calcutta")).await;
    assert_eq!(status.as_u16(), 200, "{page}");
    assert_eq!(page["range"]["time_zone"], "Asia/Kolkata", "{page}");
    assert_eq!(page["by_day"].as_array().unwrap().len(), 2, "{page}");
    // The same rows fall on other days in UTC.
    let (_, page) = usage(format!("{range}&tz=UTC")).await;
    assert_eq!(
        days(&page),
        vec![
            ("2024-10-27".into(), 1, 1, 1, 4.75),
            ("2024-10-26".into(), 2, 0, 0, 3.0)
        ],
        "{page}"
    );

    // A range to the minute: only the run at 20:00; `to` is not included.
    let (_, page) = usage("from=2024-10-26T19:59:00Z&to=2024-10-26T20:01:00Z".into()).await;
    assert_eq!(page["agent_runs"].as_array().unwrap().len(), 1, "{page}");
    assert!(close(&page["totals"]["cost_usd"], 1.0), "{page}");
    let (_, page) = usage("from=2024-10-26T19:00:00Z&to=2024-10-26T20:00:00Z".into()).await;
    assert_eq!(page["agent_runs"].as_array().unwrap().len(), 0, "{page}");
    // An offset other than Z is the same instant (01:29–01:31 in Kolkata).
    let (_, page) = usage(
        "from=2024-10-27T01:29:00%2B05:30&to=2024-10-27T01:31:00%2B05:30&tz=Asia/Kolkata".into(),
    )
    .await;
    assert_eq!(page["agent_runs"].as_array().unwrap().len(), 1, "{page}");

    // "Today" starts at the caller's midnight, not 24 hours ago.
    for (minutes, cost) in [(0, 8.0), (-1, 16.0)] {
        sqlx::query(
            "INSERT INTO agent_runs (tenant_id, project_id, id, trigger, status, model, search_mode,
                                     started_by, started_at, instructions, model_calls,
                                     input_tokens, output_tokens, cost_usd, price_source)
             VALUES ($1, $2, $3, 'manual', 'done', 'm', 'links', $4,
                     (date_trunc('day', now() AT TIME ZONE 'Pacific/Kiritimati')
                        AT TIME ZONE 'Pacific/Kiritimati') + make_interval(mins => $5),
                     '', 1, 1000, 10, $6::float8::numeric, 'settings')",
        )
        .bind(tenant)
        .bind(project)
        .bind(Uuid::new_v4())
        .bind(me)
        .bind(minutes)
        .bind(cost)
        .execute(&f.pg.pool)
        .await
        .unwrap();
    }
    let (_, today) = usage("days=1&tz=Pacific/Kiritimati".into()).await;
    assert!(close(&today["totals"]["cost_usd"], 8.0), "{today}");
    assert_eq!(today["by_day"].as_array().unwrap().len(), 1, "{today}");
    let (_, two) = usage("days=2&tz=Pacific/Kiritimati".into()).await;
    assert!(close(&two["totals"]["cost_usd"], 24.0), "{two}");

    // A zone PostgreSQL does not know, or a range that ends before it
    // starts, is refused.
    let (status, bad) = usage("days=1&tz=Mars/Olympus".into()).await;
    assert_eq!(status.as_u16(), 400, "{bad}");
    assert_eq!(bad["error"], "bad_time_zone", "{bad}");
    let (status, bad) = usage("from=2024-10-27T00:00:00Z&to=2024-10-26T00:00:00Z".into()).await;
    assert_eq!(status.as_u16(), 400, "{bad}");
    assert_eq!(bad["error"], "bad_range", "{bad}");
    f.pg.pool.close().await;
}
