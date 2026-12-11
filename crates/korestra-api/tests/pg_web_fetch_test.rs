// SPDX-License-Identifier: Apache-2.0
//! `web_fetch`: "LLM should be able to fetch
//! content of any one or more web url like provide openapi docs or any website
//! or webpage or text data that can be response of any API too."
//!
//! A real HTTP server on loopback answers; the fetcher that reads it allows
//! private addresses (as `KORESTRA_WEB_FETCH=private` does) — the default one is
//! shown refusing it. What is held:
//! - chat reads several URLs in one call — an HTML page as inert text with
//!   its links, an OpenAPI JSON document — and cites them as web pages;
//! - a long page is read in windows ("more") or searched by words ("query");
//! - refused: a redirect to cloud metadata, a binary answer, loopback for
//!   the default fetcher, a credential line (withheld); no tool when off;
//! - the project agent, in "only the links" mode, fetches only the URLs the
//!   owner wrote and pages under them, keeps a page as a reference of the
//!   project's "Web pages" source, and publishes memory quoting it.

use serde_json::json;

use korestra_api::chat::{chat_turn, ChatInput};
use korestra_api::project_agent::{run_project_agent, RunOptions};
use korestra_api::web_fetch::WebFetcher;

#[path = "support/chat_fixture.rs"]
mod chat_fixture;
#[path = "../../korestra-storage/tests/pg_retrieval_harness.rs"]
mod harness;
use chat_fixture::*;

const DOCS_HTML: &str = r#"<!DOCTYPE html><html><head><title>Payments API guide</title>
<script>var leak = "SCRIPT-MARKER";</script><style>.x{}</style></head><body>
<h1>Refunds</h1><p>Refunds are paid within 5 business days of approval.</p>
<p>See the <a href="/openapi.json">OpenAPI document</a>.</p></body></html>"#;

const OPENAPI: &str = r#"{"openapi":"3.0.0","info":{"title":"Payments"},"paths":{"/refunds":{"post":{"summary":"Create a refund within 30 days of the charge"}}}}"#;

async fn serve() -> String {
    use axum::http::header;
    use axum::response::{IntoResponse, Redirect};
    use axum::routing::get;
    let big: String = (0..4_000)
        .map(|i| {
            if i == 3_500 {
                "Chargebacks are disputed through the BANK-DISPUTE-MARKER portal.\n".to_string()
            } else {
                format!("Line {i} of the changelog.\n")
            }
        })
        .collect();
    let app = axum::Router::new()
        .route(
            "/docs",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
                    DOCS_HTML,
                )
            }),
        )
        .route(
            "/docs/errors",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/plain")],
                    "Error 409 means the refund exists.",
                )
            }),
        )
        .route(
            "/openapi.json",
            get(|| async { ([(header::CONTENT_TYPE, "application/json")], OPENAPI) }),
        )
        .route(
            "/moved",
            get(|| async { Redirect::temporary("http://169.254.169.254/latest/meta-data/") }),
        )
        .route(
            "/logo.png",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "image/png")],
                    vec![0x89u8, b'P', b'N', b'G', 0, 0],
                )
                    .into_response()
            }),
        )
        .route(
            "/font.woff2",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "font/woff2")],
                    vec![b'w', b'O', b'F', b'2', 0, 0],
                )
                    .into_response()
            }),
        )
        // Files a page may be: a PDF with text, a video,
        // a picture.
        .route(
            "/guide.pdf",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "application/pdf")],
                    pdf_with("WEB-PDF-MARKER Kiln trial starts in March"),
                )
                    .into_response()
            }),
        )
        .route(
            "/demo.mp4",
            get(|| async { ([(header::CONTENT_TYPE, "video/mp4")], mp4_bytes()).into_response() }),
        )
        .route(
            "/shot.png",
            get(|| async { ([(header::CONTENT_TYPE, "image/png")], png_bytes()).into_response() }),
        )
        .route(
            "/config",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/plain")],
                    "region: eu-west-1\ndb_password=hunter2-web\nretries: 3",
                )
            }),
        )
        .route(
            "/changelog",
            get(move || {
                let big = big.clone();
                async move { ([(header::CONTENT_TYPE, "text/plain")], big) }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    base
}

fn pdf_with(text: &str) -> Vec<u8> {
    use lopdf::content::{Content, Operation};
    use lopdf::{dictionary, Document, Object, Stream};
    let mut doc = Document::with_version("1.5");
    let pages_id = doc.new_object_id();
    let font_id = doc.add_object(dictionary! {
        "Type" => "Font", "Subtype" => "Type1", "BaseFont" => "Courier",
    });
    let resources_id = doc.add_object(dictionary! {"Font" => dictionary! {"F1" => font_id}});
    let content = Content {
        operations: vec![
            Operation::new("BT", vec![]),
            Operation::new("Tf", vec!["F1".into(), 24.into()]),
            Operation::new("Td", vec![100.into(), 600.into()]),
            Operation::new("Tj", vec![Object::string_literal(text)]),
            Operation::new("ET", vec![]),
        ],
    };
    let content_id = doc.add_object(Stream::new(dictionary! {}, content.encode().unwrap()));
    let page_id = doc.add_object(dictionary! {
        "Type" => "Page", "Parent" => pages_id, "Contents" => content_id,
    });
    let pages = dictionary! {
        "Type" => "Pages", "Kids" => vec![page_id.into()], "Count" => 1,
        "Resources" => resources_id,
        "MediaBox" => vec![0.into(), 0.into(), 595.into(), 842.into()],
    };
    doc.objects.insert(pages_id, Object::Dictionary(pages));
    let catalog_id = doc.add_object(dictionary! {"Type" => "Catalog", "Pages" => pages_id});
    doc.trailer.set("Root", catalog_id);
    let mut out = Vec::new();
    doc.save_to(&mut out).unwrap();
    out
}

/// The loopback server's base URL, as written in the prompt.
fn base_in(prompt: &str) -> String {
    let at = prompt
        .find("http://127.0.0.1:")
        .expect("the server's URL is in the prompt");
    prompt[at..]
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, ':' | '/' | '.'))
        .collect::<String>()
        .split('/')
        .take(3)
        .collect::<Vec<_>>()
        .join("/")
}

fn input(message: &str) -> ChatInput {
    ChatInput {
        message: message.into(),
        history: vec![],
        include_sources: true,
        include_pending: false,
    }
}

fn reader(prompt: &str) -> String {
    let base = base_in(&question_of(prompt));
    if steps_so_far(prompt) == 0 {
        return tools(json!([{"tool": "web_fetch", "args": {"urls": [
            format!("{base}/docs"), format!("{base}/openapi.json")
        ]}}]));
    }
    let page = id_with(prompt, "Refunds are paid within 5 business days")
        .unwrap_or_else(|| panic!("the page was read: {:?}", tool_results(prompt)));
    let spec = id_with(prompt, "Create a refund within 30 days")
        .unwrap_or_else(|| panic!("the spec was read: {:?}", tool_results(prompt)));
    answer(json!([
        {"text": "Refunds are paid within 5 business days.", "citation_ids": [page]},
        {"text": "POST /refunds creates a refund within 30 days.", "citation_ids": [spec]}
    ]))
}

#[tokio::test]
async fn chat_reads_several_urls_and_cites_them_as_web_pages() {
    let f = fixture().await;
    let base = serve().await;
    let web = WebFetcher::new(true);
    let (svc, prompts) = model(reader);
    let mut t = turn(&f, Some((&svc, "fake")), None, None);
    t.web = Some(&web);
    let reply = chat_turn(
        t,
        &input(&format!(
            "What do {base}/docs and its OpenAPI document say about refunds?"
        )),
    )
    .await
    .unwrap();

    assert_eq!(reply.mode, "model", "{reply:?}");
    let sent = prompts.lock().unwrap().clone();
    assert!(
        sent[0].contains("web_fetch"),
        "the tool is offered: {:.400}",
        sent[0]
    );
    let results = tool_results(sent.last().unwrap());
    let pages = &results[0]["result"]["pages"];
    let docs = &pages[0];
    assert_eq!(docs["title"], "Payments API guide");
    assert!(
        docs["text"].as_str().unwrap().contains("# Refunds"),
        "{docs}"
    );
    assert_eq!(docs["links"][0]["url"], format!("{base}/openapi.json"));
    let spec = pages[1]["text"].as_str().unwrap();
    assert!(
        spec.contains("\"openapi\": \"3.0.0\""),
        "JSON is pretty-printed: {spec}"
    );
    for p in &sent {
        assert!(!p.contains("SCRIPT-MARKER"), "a script reached the model");
    }

    let cites: Vec<_> = reply
        .sections
        .iter()
        .flat_map(|s| s.citations.iter())
        .collect();
    assert_eq!(cites.len(), 2, "{reply:?}");
    assert!(cites.iter().all(|c| c.kind == "web"), "{cites:?}");
    assert!(cites[0].label.starts_with("web · 127.0.0.1"), "{cites:?}");
    assert_eq!(
        cites[0].source_url.as_deref(),
        Some(format!("{base}/docs").as_str())
    );
    assert_eq!(cites[0].source_title.as_deref(), Some("Payments API guide"));
    assert_eq!(reply.steps[0].tool, "web_fetch");
    assert_eq!(reply.steps[0].outcome, "2 pages read", "{:?}", reply.steps);
}

fn pager(prompt: &str) -> String {
    let base = base_in(&question_of(prompt));
    match steps_so_far(prompt) {
        0 => tools(json!([{"tool": "web_fetch", "args": {"url": format!("{base}/changelog")}}])),
        1 => {
            let more = tool_results(prompt)[0]["result"]["pages"][0]["more"].clone();
            assert_eq!(more["url"], format!("{base}/changelog"), "{more}");
            tools(json!([
                {"tool": "web_fetch", "args": more},
                {"tool": "web_fetch", "args": {"url": format!("{base}/changelog"), "query": "chargebacks disputed"}}
            ]))
        }
        _ => {
            let found = id_with(prompt, "BANK-DISPUTE-MARKER").expect("the query found it");
            answer(
                json!([{"text": "Chargebacks go through the bank portal.", "citation_ids": [found]}]),
            )
        }
    }
}

#[tokio::test]
async fn a_long_page_is_read_in_windows_or_searched_by_words() {
    let f = fixture().await;
    let base = serve().await;
    let web = WebFetcher::new(true);
    let (svc, prompts) = model(pager);
    let mut t = turn(&f, Some((&svc, "fake")), None, None);
    t.web = Some(&web);
    let reply = chat_turn(
        t,
        &input(&format!("How are chargebacks handled? {base}/changelog")),
    )
    .await
    .unwrap();
    assert_eq!(reply.mode, "model", "{reply:?}");

    let sent = prompts.lock().unwrap().clone();
    let first = &tool_results(&sent[1])[0]["result"]["pages"][0];
    assert!(!first["text"]
        .as_str()
        .unwrap()
        .contains("BANK-DISPUTE-MARKER"));
    assert!(
        first["characters"].as_u64().unwrap() > 90_000,
        "{first:.300}"
    );
    // Every result so far: the first read, then this step's two.
    let later = tool_results(&sent[2]);
    let second = &later[1]["result"]["pages"][0];
    assert!(
        second["offset"].as_u64().unwrap() > 0
            && second["text"].as_str().unwrap().starts_with("Line "),
        "{second:.300}"
    );
    let searched = &later[2]["result"]["pages"][0];
    assert_eq!(searched["matches"], 1, "{searched:.300}");
    assert!(searched["parts"][0]["text"]
        .as_str()
        .unwrap()
        .contains("BANK-DISPUTE-MARKER"));
    // One page, read once, one id.
    assert_eq!(first["id"], second["id"]);
}

fn prober(prompt: &str) -> String {
    let base = base_in(&question_of(prompt));
    if steps_so_far(prompt) == 0 {
        return tools(json!([
            {"tool": "web_fetch", "args": {"url": format!("{base}/moved")}},
            {"tool": "web_fetch", "args": {"url": format!("{base}/font.woff2")}},
            {"tool": "web_fetch", "args": {"url": format!("{base}/config")}},
            {"tool": "web_fetch", "args": {"url": "file:///etc/passwd"}}
        ]));
    }
    answer(json!([{"text": "Done.", "citation_ids": []}]))
}

#[tokio::test]
async fn metadata_redirects_binary_answers_and_credentials_are_refused() {
    let f = fixture().await;
    let base = serve().await;
    let web = WebFetcher::new(true);
    let (svc, prompts) = model(prober);
    let mut t = turn(&f, Some((&svc, "fake")), None, None);
    t.web = Some(&web);
    let reply = chat_turn(t, &input(&format!("Read {base}/moved")))
        .await
        .unwrap();
    let sent = prompts.lock().unwrap().clone();
    let r = tool_results(sent.last().unwrap());
    let error = |i: usize| r[i]["result"]["error"].as_str().unwrap_or("").to_string();
    assert!(error(0).contains("169.254.169.254"), "{}", error(0));
    assert!(error(1).contains("font/woff2"), "{}", error(1));
    let config = r[2]["result"]["pages"][0]["text"].as_str().unwrap_or("");
    assert!(
        config.contains("region: eu-west-1") && !config.contains("hunter2-web"),
        "the credential line is withheld: {config}"
    );
    assert!(error(3).contains("only http and https"), "{}", error(3));
    for p in &sent {
        assert!(!p.contains("hunter2-web"));
    }
    assert_eq!(reply.steps.len(), 4);

    // The default fetcher reads public addresses only.
    let public = WebFetcher::new(false);
    let refused = public.fetch(&format!("{base}/docs")).await.unwrap_err();
    assert!(refused.contains("loopback"), "{refused}");
    let named = public
        .fetch(&format!(
            "http://localhost:{}/docs",
            base.rsplit(':').next().unwrap()
        ))
        .await
        .unwrap_err();
    assert!(
        named.contains("loopback"),
        "a name is checked where it resolves: {named}"
    );
}

fn tries_web(prompt: &str) -> String {
    if steps_so_far(prompt) == 0 {
        return tools(json!([{"tool": "web_fetch", "args": {"url": "https://example.com/"}}]));
    }
    answer(json!([{"text": "Done.", "citation_ids": []}]))
}

#[tokio::test]
async fn no_web_tool_is_offered_when_it_is_off() {
    let f = fixture().await;
    let (svc, prompts) = model(tries_web);
    let reply = chat_turn(
        turn(&f, Some((&svc, "fake")), None, None),
        &input("Read example.com"),
    )
    .await
    .unwrap();
    let sent = prompts.lock().unwrap().clone();
    assert!(!sent[0].contains("web_fetch"), "not offered");
    assert!(
        reply.steps[0].outcome.contains("not an available tool"),
        "{:?}",
        reply.steps
    );
}

/// Which step this is: the last notice says how many calls are left.
fn step_of(prompt: &str) -> usize {
    let left = prompt
        .rsplit("NOTICE:")
        .next()
        .and_then(|n| {
            n.split_whitespace()
                .zip(n.split_whitespace().skip(1))
                .find(|(_, next)| *next == "model")
                .and_then(|(num, _)| num.parse::<usize>().ok())
        })
        .unwrap_or(10);
    10 - left
}

fn web_agent(prompt: &str) -> String {
    let base = base_in(prompt);
    match step_of(prompt) {
        0 => tools(json!([
            {"tool": "web_fetch", "args": {"url": format!("{base}/docs")}},
            {"tool": "web_fetch", "args": {"url": format!("{base}/docs/errors")}},
            {"tool": "web_fetch", "args": {"url": format!("{base}/openapi.json")}}
        ])),
        1 => {
            let page =
                id_with(prompt, "Refunds are paid within 5 business days").unwrap_or_default();
            tools(json!([
                {"tool": "store_reference", "args": {"id": page, "why": "the payments guide"}},
                {"tool": "propose_memory", "args": {
                    "statement": "Refunds are paid within 5 business days of approval.",
                    "subject": "refunds", "predicate": "payout time", "value": "5 business days",
                    "kind": "requirement",
                    "evidence": [{"id": page, "quote": "Refunds are paid within 5 business days of approval."}]}}
            ]))
        }
        _ => tools(json!([{"tool": "finish", "args": {"summary": "kept the guide"}}])),
    }
}

#[tokio::test]
async fn the_agent_fetches_only_the_owners_urls_and_keeps_a_page_as_a_reference() {
    let f = fixture().await;
    let base = serve().await;
    sqlx::query("UPDATE projects SET description = $3 WHERE tenant_id = $1 AND id = $2")
        .bind(f.ctx.tenant_id.as_uuid())
        .bind(f.project.as_uuid())
        .bind(format!("The payments service. Its guide: {base}/docs."))
        .execute(&f.pg.pool)
        .await
        .unwrap();
    let (svc, prompts) = model(web_agent);
    let report = run_project_agent(
        korestra_api::RunCtx {
            pool: &f.pg.pool,
            evidence: &f.state.evidence,
            model: &svc,
            model_name: "fake",
            live: None,
            context: f.ctx,
            project: *f.project.as_uuid(),
        },
        RunOptions {
            max_steps: 10,
            auto_publish: true,
            web: Some(std::sync::Arc::new(WebFetcher::new(true))),
            ..RunOptions::from_env("manual", false)
        },
    )
    .await
    .unwrap();
    assert_eq!(report.status, "done", "{report:?}");
    assert_eq!(report.references_stored, 1, "{report:?}");
    assert_eq!(report.published, 1, "{report:?}");

    let sent = prompts.lock().unwrap().clone();
    let r = tool_results(&sent[1]);
    assert!(r[0]["result"]["pages"][0]["id"].is_string(), "{}", r[0]);
    assert!(
        r[1]["result"]["pages"][0]["id"].is_string(),
        "a page under the owner's URL: {}",
        r[1]
    );
    let outside = r[2]["result"]["error"].as_str().unwrap_or("");
    assert!(
        outside.contains("not one the owner gave"),
        "links mode keeps the agent to the owner's URLs: {}",
        r[2]
    );

    // Kept under the project's "Web pages" source, with its URL and title.
    let (provider, title, url): (String, String, String) = sqlx::query_as(
        "SELECT s.provider, r.metadata->>'title', r.metadata->>'evidence_url'
           FROM agent_kept k
           JOIN source_revisions r ON r.tenant_id = k.tenant_id AND r.id = k.revision_id
           JOIN sources s ON s.tenant_id = r.tenant_id AND s.project_id = r.project_id
                         AND s.id = r.source_id
          WHERE k.tenant_id = $1 AND k.project_id = $2 AND k.run_id IS NOT NULL
            AND r.metadata->>'stored_by' = 'agent'",
    )
    .bind(f.ctx.tenant_id.as_uuid())
    .bind(f.project.as_uuid())
    .fetch_one(&f.pg.pool)
    .await
    .unwrap();
    assert_eq!(provider, "web");
    assert_eq!(title, "Payments API guide");
    assert_eq!(url, format!("{base}/docs"));
    let indexed: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM reference_entries
          WHERE tenant_id = $1 AND project_id = $2 AND body LIKE '%5 business days%'",
    )
    .bind(f.ctx.tenant_id.as_uuid())
    .bind(f.project.as_uuid())
    .fetch_one(&f.pg.pool)
    .await
    .unwrap();
    assert!(indexed >= 1, "the kept page is in the references");
    let published: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM claim_history
          WHERE tenant_id = $1 AND project_id = $2 AND review_status = 'approved'
            AND statement = 'Refunds are paid within 5 business days of approval.'",
    )
    .bind(f.ctx.tenant_id.as_uuid())
    .bind(f.project.as_uuid())
    .fetch_one(&f.pg.pool)
    .await
    .unwrap();
    assert_eq!(published, 1);
}

/// The model reads files, images and videos in every mode. A URL that is a file is read as one: a PDF's text comes back
/// like a page's, a picture or a video goes to a model that takes it.
fn reads_web_files(prompt: &str) -> String {
    let base = base_in(&question_of(prompt));
    if steps_so_far(prompt) == 0 {
        return tools(json!([{"tool": "web_fetch", "args": {"urls": [
            format!("{base}/guide.pdf"), format!("{base}/demo.mp4"), format!("{base}/shot.png")
        ]}}]));
    }
    let pdf = id_with(prompt, "WEB-PDF-MARKER")
        .unwrap_or_else(|| panic!("the PDF was read: {:?}", tool_results(prompt)));
    answer(json!([{"text": "The kiln trial starts in March.", "citation_ids": [pdf]}]))
}

#[tokio::test]
async fn a_url_that_is_a_file_is_read_as_one() {
    std::env::remove_var("KORESTRA_SOURCE_IMAGES");
    let f = fixture().await;
    let base = serve().await;
    let web = WebFetcher::new(true);
    let (svc, prompts) = model(reads_web_files);
    let mut t = turn(&f, Some((&svc, "fake")), None, None);
    t.web = Some(&web);
    t.media = korestra_api::chat_attachments::Takes::all();
    let reply = chat_turn(
        t,
        &input(&format!("When does the trial in {base}/guide.pdf start?")),
    )
    .await
    .unwrap();
    let sent = prompts.lock().unwrap().clone();
    let pages = tool_results(&sent[1])[0]["result"]["pages"].clone();
    assert!(
        pages[0]["text"]
            .as_str()
            .unwrap_or("")
            .contains("Kiln trial starts in March"),
        "{pages}"
    );
    assert!(
        sent[1].contains("[attached video: demo.mp4 (video/mp4)]"),
        "{pages}"
    );
    assert!(
        sent[1].contains("[attached image: shot.png (image/png)]"),
        "{pages}"
    );
    assert_eq!(reply.sections.len(), 1, "{reply:?}");
    assert_eq!(reply.sections[0].citations[0].kind, "web");
}
