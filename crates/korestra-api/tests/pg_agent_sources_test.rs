// SPDX-License-Identifier: Apache-2.0
//! Sources the agent finds and watches: the places closely related to the
//! project that need checking regularly (more Slack channels, repositories,
//! Jira, Confluence spaces and pages, web pages, API documents). They are added
//! automatically, listed in a section of their own (not the Projects page), the
//! agent decides when to look, and only when the project searches everywhere.
//!
//! A scripted model drives the real loop, tools and ledger; a stand-in answers
//! for the providers.

use serde_json::{json, Value};

use korestra_api::project_agent::{run_project_agent, AgentRunReport, RunOptions};

#[path = "support/chat_fixture.rs"]
mod chat_fixture;
#[path = "../../korestra-storage/tests/pg_retrieval_harness.rs"]
mod harness;
use chat_fixture::*;

fn options(max_steps: usize) -> RunOptions {
    RunOptions {
        trigger: "manual",
        instruction: None,
        max_steps,
        auto_publish: true,
        shared: false,
        notifier: None,
        compact_at: korestra_api::project_agent::COMPACT_REQUIRED,
        fresh_start: false,
        web: None,
    }
}

async fn run(f: &Fixture, svc: &korestra_model::ModelService, opts: RunOptions) -> AgentRunReport {
    let live = FakeLive::default();
    run_project_agent(
        korestra_api::RunCtx {
            pool: &f.pg.pool,
            evidence: &f.state.evidence,
            model: svc,
            model_name: "fake",
            live: Some(&live),
            context: f.ctx,
            project: *f.project.as_uuid(),
        },
        opts,
    )
    .await
    .unwrap()
}

async fn search_everywhere(f: &Fixture) {
    sqlx::query("UPDATE projects SET search_mode = 'dynamic' WHERE tenant_id = $1 AND id = $2")
        .bind(f.ctx.tenant_id.as_uuid())
        .bind(f.project.as_uuid())
        .execute(&f.pg.pool)
        .await
        .unwrap();
}

fn results_of(prompt: &str, tool: &str) -> Vec<Value> {
    tool_results(prompt)
        .into_iter()
        .filter(|r| r["tool"] == tool)
        .map(|r| r["result"].clone())
        .collect()
}

/// The W id of the watched place whose line in the prompt names `needle`.
fn watched_id(prompt: &str, needle: &str) -> Option<String> {
    prompt
        .lines()
        .find(|l| l.starts_with("- W") && l.contains(needle))
        .and_then(|l| l.trim_start_matches("- ").split(':').next())
        .map(String::from)
}

fn watched_line(prompt: &str, needle: &str) -> Option<String> {
    prompt
        .lines()
        .find(|l| l.starts_with("- W") && l.contains(needle))
        .map(String::from)
}

async fn sources(f: &Fixture) -> Vec<Value> {
    let (status, body) = call(
        &f.state,
        "GET",
        &format!("/api/v1/projects/{}/agent/sources", f.project.as_uuid()),
        None,
    )
    .await;
    assert!(status.is_success(), "{status} {body}");
    body["sources"].as_array().cloned().unwrap_or_default()
}

fn find<'a>(list: &'a [Value], needle: &str) -> &'a Value {
    list.iter()
        .find(|s| s.to_string().contains(needle))
        .unwrap_or_else(|| panic!("{needle} in {list:?}"))
}

// ---------------------------------------------------------------------------

fn watches(prompt: &str) -> String {
    match steps_so_far(prompt) {
        0 => tools(json!([
            {"tool": "slack_read_channel", "args": {"channel": "C777"}},
            {"tool": "slack_read_channel", "args": {"channel": "CLINK"}}
        ])),
        1 => {
            let release = id_with(prompt, "UNJOINED-CHANNEL-MARKER").expect("C777 was read");
            tools(json!([
                {"tool": "watch_source", "args": {"id": release, "why": "release notes of this project",
                    "check_every_days": 3, "name": "#releases"}},
                {"tool": "watch_source", "args": {"url": "https://docs.example.com/payments/openapi.json",
                    "why": "the payments API the project calls", "check_every_days": 14}},
                {"tool": "watch_source", "args": {"url": "C0ALERT424", "name": "#payments-alerts",
                    "why": "alerts about the payments the project makes"}},
                {"tool": "watch_source", "args": {"url": "https://acme.slack.com/archives/C0GUESS515",
                    "why": "sounds related"}},
                {"tool": "watch_source", "args": {"url": "https://github.com/acme",
                    "why": "the team's account"}}
            ]))
        }
        _ => tools(json!([{"tool": "finish", "args": {"summary": "done"}}])),
    }
}

fn revisits(prompt: &str) -> String {
    match steps_so_far(prompt) {
        0 => {
            let alerts = watched_id(prompt, "C0ALERT424").expect("C0ALERT424 is listed");
            tools(json!([
                {"tool": "slack_read_channel", "args": {"channel": "C777"}},
                {"tool": "unwatch_source", "args": {"source": alerts,
                    "why": "alerts of another team, not this project"}}
            ]))
        }
        _ => tools(json!([{"tool": "finish", "args": {"summary": "done"}}])),
    }
}

#[tokio::test]
async fn searching_everywhere_the_agent_watches_places_it_read_and_decides_when_to_look_again() {
    let f = fixture().await;
    search_everywhere(&f).await;

    // Run 1: two channels read, five places offered.
    let (svc, prompts) = model(watches);
    let report = run(&f, &svc, options(5)).await;
    assert_eq!(report.status, "done", "{report:?}");
    let first = prompts.lock().unwrap()[0].clone();
    assert!(first.contains("watch_source"), "the tool is offered");
    let after = prompts.lock().unwrap()[2].clone();
    let watched = results_of(&after, "watch_source");
    assert_eq!(watched.len(), 5, "{watched:?}");
    for (i, w) in watched.iter().take(3).enumerate() {
        assert!(w.get("error").is_none(), "{i}: {w}");
        assert_eq!(w["added"], true, "{i}: {w}");
    }
    let guessed = watched[3]["error"].as_str().unwrap_or_default();
    assert!(
        guessed.contains("did not read"),
        "a place nothing read names is refused: {guessed}"
    );
    let account = watched[4]["error"].as_str().unwrap_or_default();
    assert!(
        account.contains("account"),
        "an account is not a source: {account}"
    );

    let list = sources(&f).await;
    assert_eq!(list.len(), 3, "{list:?}");
    let releases = find(&list, "C777");
    assert_eq!(releases["provider"], "slack");
    assert_eq!(releases["kind"], "slack_channel");
    assert_eq!(releases["status"], "watching");
    assert_eq!(releases["check_every_days"], 3);
    assert_eq!(releases["why"], "release notes of this project");
    assert!(
        releases["label"].as_str().unwrap().contains("#releases"),
        "{releases}"
    );
    assert_eq!(releases["times_checked"], 1, "read in this run: {releases}");
    assert!(!releases["last_checked_at"].is_null());
    let spec = find(&list, "openapi.json");
    assert_eq!(spec["provider"], "web");
    assert_eq!(spec["kind"], "web_page");
    assert_eq!(
        spec["url"],
        "https://docs.example.com/payments/openapi.json"
    );
    assert_eq!(spec["check_every_days"], 14);
    assert_eq!(spec["times_checked"], 0, "not read yet: {spec}");
    let alerts = find(&list, "C0ALERT424");
    assert_eq!(alerts["check_every_days"], 7, "the default interval");

    // A separate section: the Projects page shows only the owner's links.
    let (status, view) = call(
        &f.state,
        "GET",
        &format!("/api/v1/projects/{}", f.project.as_uuid()),
        None,
    )
    .await;
    assert!(status.is_success(), "{status} {view}");
    assert!(
        !view["links"].to_string().contains("C777"),
        "{}",
        view["links"]
    );

    // Run 2: the list is shown with what is due; the agent reads one and
    // drops another.
    let (svc, prompts) = model(revisits);
    let report = run(&f, &svc, options(3)).await;
    assert_eq!(report.status, "done", "{report:?}");
    let first = prompts.lock().unwrap()[0].clone();
    assert!(first.contains("SOURCES YOU WATCH"), "listed");
    let releases_line = watched_line(&first, "#releases").expect("#releases listed");
    assert!(
        releases_line.contains("every 3 days") && releases_line.contains("last read"),
        "{releases_line}"
    );
    assert!(
        !releases_line.contains("due"),
        "read today: {releases_line}"
    );
    let spec_line = watched_line(&first, "openapi.json").expect("the spec listed");
    assert!(spec_line.contains("due"), "never read: {spec_line}");
    let dropped = results_of(&prompts.lock().unwrap()[1], "unwatch_source");
    assert!(dropped[0].get("error").is_none(), "{dropped:?}");

    let list = sources(&f).await;
    assert_eq!(find(&list, "C777")["times_checked"], 2);
    let alerts = find(&list, "C0ALERT424");
    assert_eq!(alerts["status"], "dropped");
    assert_eq!(
        alerts["status_reason"],
        "alerts of another team, not this project"
    );

    // The owner removes one: never added again, and no longer listed.
    let id = find(&list, "C777")["id"].as_str().unwrap().to_string();
    let (status, body) = call(
        &f.state,
        "POST",
        &format!(
            "/api/v1/projects/{}/agent/sources/{id}",
            f.project.as_uuid()
        ),
        Some(json!({"status": "removed"})),
    )
    .await;
    assert!(status.is_success(), "{status} {body}");
    let (svc, prompts) = model(watches);
    run(&f, &svc, options(5)).await;
    let first = prompts.lock().unwrap()[0].clone();
    assert!(
        watched_line(&first, "#releases").is_none(),
        "a removed place is not listed"
    );
    let again = results_of(&prompts.lock().unwrap()[2], "watch_source");
    let refused = again[0]["error"].as_str().unwrap_or_default();
    assert!(refused.contains("owner removed"), "{refused}");
    assert!(
        again[2].get("error").is_none(),
        "the agent may watch again a place it dropped: {}",
        again[2]
    );
    let list = sources(&f).await;
    assert_eq!(find(&list, "C777")["status"], "removed");
    assert_eq!(find(&list, "C0ALERT424")["status"], "watching");

    // Restored, it is watched again.
    let (status, body) = call(
        &f.state,
        "POST",
        &format!(
            "/api/v1/projects/{}/agent/sources/{id}",
            f.project.as_uuid()
        ),
        Some(json!({"status": "watching"})),
    )
    .await;
    assert!(status.is_success(), "{status} {body}");
    assert_eq!(find(&sources(&f).await, "C777")["status"], "watching");
    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}

fn watches_in_links_mode(prompt: &str) -> String {
    match steps_so_far(prompt) {
        0 => tools(json!([
            {"tool": "slack_read_channel", "args": {"channel": "C1"}},
            {"tool": "watch_source", "args": {"url": "C1", "why": "the main channel"}}
        ])),
        _ => tools(json!([{"tool": "finish", "args": {"summary": "done"}}])),
    }
}

/// Only when the project searches everywhere.
#[tokio::test]
async fn with_only_the_given_sources_the_agent_watches_nothing() {
    let f = fixture().await;
    let (svc, prompts) = model(watches_in_links_mode);
    let report = run(&f, &svc, options(3)).await;
    assert_eq!(report.status, "done", "{report:?}");
    let first = prompts.lock().unwrap()[0].clone();
    assert!(!first.contains("watch_source"), "not offered");
    let refused = results_of(&prompts.lock().unwrap()[1], "watch_source");
    let error = refused[0]["error"].as_str().unwrap_or_default();
    assert!(error.contains("search everywhere"), "{error}");
    assert!(sources(&f).await.is_empty());
    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}

fn watches_eleven(prompt: &str) -> String {
    let channels: Vec<String> = (100..111).map(|i| format!("C0WATCH{i}")).collect();
    match steps_so_far(prompt) {
        0 => tools(json!(channels[..8]
            .iter()
            .map(|c| json!({"tool": "slack_read_channel", "args": {"channel": c}}))
            .collect::<Vec<_>>())),
        1 => tools(json!(channels[8..]
            .iter()
            .map(|c| json!({"tool": "slack_read_channel", "args": {"channel": c}}))
            .collect::<Vec<_>>())),
        2 => tools(json!(channels[..8]
            .iter()
            .map(|c| json!({"tool": "watch_source", "args": {"url": c, "why": "related"}}))
            .collect::<Vec<_>>())),
        3 => tools(json!(channels[8..]
            .iter()
            .map(|c| json!({"tool": "watch_source", "args": {"url": c, "why": "related"}}))
            .collect::<Vec<_>>())),
        _ => tools(json!([{"tool": "finish", "args": {"summary": "done"}}])),
    }
}

#[tokio::test]
async fn a_run_adds_at_most_ten_places() {
    let f = fixture().await;
    search_everywhere(&f).await;
    let (svc, prompts) = model(watches_eleven);
    run(&f, &svc, options(6)).await;
    let last = results_of(&prompts.lock().unwrap()[4], "watch_source");
    assert_eq!(last.len(), 11, "{last:?}");
    let error = last[10]["error"].as_str().unwrap_or_default();
    assert!(error.contains("at most 10"), "{error}");
    assert_eq!(sources(&f).await.len(), 10);
    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}

fn watches_alerts(prompt: &str) -> String {
    match steps_so_far(prompt) {
        0 => tools(json!([{"tool": "slack_read_channel", "args": {"channel": "CLINK"}}])),
        1 => tools(
            json!([{"tool": "watch_source", "args": {"url": "C0ALERT424",
            "name": "#payments-alerts", "why": "alerts about the payments the project makes",
            "check_every_days": 3}}]),
        ),
        _ => tools(json!([{"tool": "finish", "args": {"summary": "done"}}])),
    }
}

fn slows_quiet_watches(prompt: &str) -> String {
    match steps_so_far(prompt) {
        0 => {
            let releases =
                watched_id(prompt, "#payments-alerts").expect("#payments-alerts is listed");
            tools(json!([
                {"tool": "watch_source", "args": {"source": releases, "check_every_days": 30}},
                {"tool": "watch_source", "args": {"url": "C0ALERT424", "check_every_days": 21,
                    "why": "quiet: nothing new in a month"}},
                {"tool": "watch_source", "args": {"source": "W99", "check_every_days": 30}}
            ]))
        }
        _ => tools(json!([{"tool": "finish", "args": {"summary": "done"}}])),
    }
}

/// The agent's feedback: a quiet watched place could not be
/// slowed down unless something was read from it in the same run.
#[tokio::test]
async fn a_watched_place_takes_a_new_interval_without_a_read_in_the_run() {
    let f = fixture().await;
    search_everywhere(&f).await;
    let (svc, prompts) = model(watches_alerts);
    assert_eq!(run(&f, &svc, options(4)).await.status, "done");
    let added = results_of(&prompts.lock().unwrap()[2], "watch_source");
    assert_eq!(added[0]["added"], true, "{added:?}");

    let (svc, prompts) = model(slows_quiet_watches);
    let report = run(&f, &svc, options(3)).await;
    assert_eq!(report.status, "done", "{report:?}");
    let results = results_of(&prompts.lock().unwrap()[1], "watch_source");
    assert_eq!(results.len(), 3, "{results:?}");
    assert!(results[0].get("error").is_none(), "by W id: {}", results[0]);
    assert_eq!(results[0]["added"], false, "{}", results[0]);
    assert!(
        results[1].get("error").is_none(),
        "by its address: {}",
        results[1]
    );
    let unknown = results[2]["error"].as_str().unwrap_or_default();
    assert!(unknown.contains("not a place you watch"), "{unknown}");

    let list = sources(&f).await;
    assert_eq!(list.len(), 1, "{list:?}");
    assert_eq!(list[0]["check_every_days"], 21);
    assert_eq!(list[0]["why"], "quiet: nothing new in a month");
    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}

/// The id of the open loop whose line in the prompt says `text`.
fn loop_id(prompt: &str, text: &str) -> String {
    prompt
        .lines()
        .find(|l| l.starts_with("- ") && l.contains(text))
        .and_then(|l| l.split_whitespace().nth(1))
        .map(String::from)
        .unwrap_or_else(|| panic!("loop {text:?} listed"))
}

fn closes_loops(prompt: &str) -> String {
    match steps_so_far(prompt) {
        0 => tools(json!([
            {"tool": "slack_read_channel", "args": {"channel": "C777"}},
            {"tool": "slack_read_channel", "args": {"channel": "CLINK"}}
        ])),
        1 => {
            let release = id_with(prompt, "UNJOINED-CHANNEL-MARKER").expect("C777 was read");
            tools(
                json!([{"tool": "store_reference", "args": {"id": release, "why": "the release"}}]),
            )
        }
        2 => {
            let release = id_with(prompt, "UNJOINED-CHANNEL-MARKER").unwrap();
            let reference = results_of(prompt, "store_reference")[0]["reference"]
                .as_str()
                .expect("store_reference names the reference")
                .to_string();
            let unkept = id_with(prompt, "LINK-MARKER").expect("CLINK was read");
            tools(json!([
                {"tool": "close_loop", "args": {"id": loop_id(prompt, "release date"), "citation": release}},
                {"tool": "close_loop", "args": {"id": loop_id(prompt, "release notes"), "citation": reference}},
                {"tool": "close_loop", "args": {"id": loop_id(prompt, "kiln"), "citation": unkept}}
            ]))
        }
        _ => tools(json!([{"tool": "finish", "args": {"summary": "done"}}])),
    }
}

/// The agent's feedback: close_loop refused an `L` id stored in
/// the same run, "a loop is closed only from an item that was kept".
#[tokio::test]
async fn a_loop_closes_from_the_l_id_or_reference_of_an_item_kept_in_the_run() {
    let f = fixture().await;
    search_everywhere(&f).await;
    let (tenant, project) = (*f.ctx.tenant_id.as_uuid(), *f.project.as_uuid());
    for text in [
        "When is the release date?",
        "Will the release notes be written?",
        "Will the kiln start?",
    ] {
        korestra_api::open_loops::record(
            &f.pg.pool,
            tenant,
            project,
            text,
            &["Learlier1".into()],
            "agent",
        )
        .await
        .unwrap();
    }
    let (svc, prompts) = model(closes_loops);
    let report = run(&f, &svc, options(5)).await;
    assert_eq!(report.status, "done", "{report:?}");
    let closed = results_of(&prompts.lock().unwrap()[3], "close_loop");
    assert_eq!(closed.len(), 3, "{closed:?}");
    assert_eq!(closed[0]["status"], "closed", "by L id: {}", closed[0]);
    assert_eq!(closed[1]["status"], "closed", "by reference: {}", closed[1]);
    let unkept = closed[2]["error"].as_str().unwrap_or_default();
    assert!(
        unkept.contains("store_reference"),
        "read but not kept: {unkept}"
    );
    let open = korestra_api::open_loops::list_open(&f.pg.pool, tenant, project)
        .await
        .unwrap();
    assert_eq!(open.len(), 1, "{open:?}");
    assert!(open[0]["text"].as_str().unwrap().contains("kiln"));
    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}

fn lists_and_closes_overflow_loop(prompt: &str) -> String {
    match steps_so_far(prompt) {
        0 => tools(json!([
            {"tool": "slack_read_channel", "args": {"channel": "C777"}},
            {"tool": "list_open_loops", "args": {"offset": 30}},
            {"tool": "list_open_loops", "args": {"query": "beta tenant"}}
        ])),
        1 => {
            let release = id_with(prompt, "UNJOINED-CHANNEL-MARKER").expect("C777 was read");
            tools(json!([
                {"tool": "store_reference", "args": {"id": release, "why": "the release"}}
            ]))
        }
        2 => {
            let release = id_with(prompt, "UNJOINED-CHANNEL-MARKER").expect("C777 was read");
            let listed = results_of(prompt, "list_open_loops");
            let id = listed[1]["loops"][0]["id"]
                .as_str()
                .expect("query returned beta tenant loop")
                .to_string();
            tools(json!([
                {"tool": "close_loop", "args": {"id": id, "citation": release}}
            ]))
        }
        _ => tools(json!([{"tool": "finish", "args": {"summary": "done"}}])),
    }
}

#[tokio::test]
async fn list_open_loops_lists_beyond_the_prompt_and_filters_by_query() {
    let f = fixture().await;
    search_everywhere(&f).await;
    let (tenant, project) = (*f.ctx.tenant_id.as_uuid(), *f.project.as_uuid());
    for i in 1..=30 {
        korestra_api::open_loops::record(
            &f.pg.pool,
            tenant,
            project,
            &format!("Earlier question {i}?"),
            &["Learlier1".into()],
            "agent",
        )
        .await
        .unwrap();
    }
    for text in [
        "Alpha gateway endpoint?",
        "Beta tenant allocation?",
        "Gamma schedule?",
    ] {
        korestra_api::open_loops::record(
            &f.pg.pool,
            tenant,
            project,
            text,
            &["Learlier2".into()],
            "agent",
        )
        .await
        .unwrap();
    }
    let (svc, prompts) = model(lists_and_closes_overflow_loop);
    let report = run(&f, &svc, options(5)).await;
    assert_eq!(report.status, "done", "{report:?}");

    let first_prompt = prompts.lock().unwrap()[0].clone();
    assert!(
        first_prompt
            .contains("(+3 more open loop(s) not listed here: list_open_loops {\"offset\": 30})"),
        "prompt hints list_open_loops: {first_prompt}"
    );
    let listed = results_of(&prompts.lock().unwrap()[1], "list_open_loops");
    assert_eq!(listed.len(), 2, "{listed:?}");
    assert_eq!(listed[0]["total"], 33);
    assert_eq!(listed[0]["loops"].as_array().unwrap().len(), 3);
    assert!(listed[0]["more"].is_null());
    assert_eq!(listed[1]["total"], 1);
    assert!(listed[1]["loops"][0]["text"]
        .as_str()
        .unwrap()
        .contains("Beta tenant"));

    let open = korestra_api::open_loops::list_open(&f.pg.pool, tenant, project)
        .await
        .unwrap();
    assert_eq!(open.len(), 32, "beta tenant loop closed");
    assert!(!open
        .iter()
        .any(|v| v["text"].as_str().unwrap_or("").contains("Beta tenant")));

    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}
