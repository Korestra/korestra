// SPDX-License-Identifier: Apache-2.0
//! One path from a chat file to a project source,
//! on a real ledger.
//!
//! - the Uploads route takes what the chat's file reader reads — PDF, Word,
//!   spreadsheets, slides — and keeps it as an upload the agent reads like
//!   any other; a scan with no text is kept and labelled "no text
//!   extracted"; a plain zip is still refused;
//! - a file attached in a chat, or one the chat wrote, is kept as a project
//!   upload with one call, by the person whose chat it is.

use std::io::Write;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use base64::Engine as _;
use http_body_util::BodyExt;
use serde_json::{json, Value};
use tower::ServiceExt;

#[path = "support/chat_fixture.rs"]
mod chat_fixture;
#[path = "../../korestra-storage/tests/pg_retrieval_harness.rs"]
mod harness;
use chat_fixture::*;

fn pdf_with(text: Option<&str>) -> Vec<u8> {
    use lopdf::content::{Content, Operation};
    use lopdf::{dictionary, Document, Object, Stream};
    let mut doc = Document::with_version("1.5");
    let pages_id = doc.new_object_id();
    let font_id = doc.add_object(dictionary! {
        "Type" => "Font", "Subtype" => "Type1", "BaseFont" => "Courier",
    });
    let resources_id = doc.add_object(dictionary! {"Font" => dictionary! {"F1" => font_id}});
    let operations = match text {
        Some(t) => vec![
            Operation::new("BT", vec![]),
            Operation::new("Tf", vec!["F1".into(), 24.into()]),
            Operation::new("Td", vec![100.into(), 600.into()]),
            Operation::new("Tj", vec![Object::string_literal(t)]),
            Operation::new("ET", vec![]),
        ],
        None => vec![],
    };
    let content = Content { operations };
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

fn zip_of(entries: &[(&str, &str)]) -> Vec<u8> {
    let mut w = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    for (name, body) in entries {
        w.start_file(*name, zip::write::SimpleFileOptions::default())
            .unwrap();
        w.write_all(body.as_bytes()).unwrap();
    }
    w.finish().unwrap().into_inner()
}

fn docx(text: &str) -> Vec<u8> {
    zip_of(&[
        ("[Content_Types].xml", "<Types/>"),
        (
            "word/document.xml",
            &format!(
                "<w:document xmlns:w=\"x\"><w:body><w:p><w:r><w:t>{text}</w:t></w:r></w:p>\
                 </w:body></w:document>"
            ),
        ),
    ])
}

async fn upload(f: &Fixture, name: &str, bytes: &[u8]) -> (StatusCode, Value) {
    call(
        &f.state,
        "POST",
        &format!("/api/v1/projects/{}/uploads", f.project),
        Some(json!({
            "filename": name,
            "content_base64": base64::engine::general_purpose::STANDARD.encode(bytes),
        })),
    )
    .await
}

/// The text the agent reads for an upload (its stored record).
async fn stored_text(f: &Fixture, upload_id: &str) -> Value {
    let object: String = sqlx::query_scalar(
        "SELECT object_ref FROM source_revisions
          WHERE tenant_id = $1 AND project_id = $2 AND metadata->>'upload_id' = $3",
    )
    .bind(f.ctx.tenant_id.as_uuid())
    .bind(f.project.as_uuid())
    .bind(upload_id)
    .fetch_one(&f.pg.pool)
    .await
    .unwrap_or_else(|e| panic!("a revision for upload {upload_id}: {e}"));
    serde_json::from_slice(&f.state.evidence.get_by_str(&object).unwrap()).unwrap()
}

#[tokio::test]
async fn documents_upload_like_text_and_a_scan_is_kept_without_text() {
    let f = fixture().await;

    let (status, body) = upload(
        &f,
        "kiln plan.pdf",
        &pdf_with(Some("Kiln trial starts in March")),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let pdf = &body["receipt"];
    assert_eq!(pdf["detected_format"], "pdf", "{body}");
    assert_eq!(pdf["uncertain"], false);
    let record = stored_text(&f, pdf["id"].as_str().unwrap()).await;
    assert!(
        record["text"]
            .as_str()
            .unwrap()
            .contains("Kiln trial starts in March"),
        "{record}"
    );

    let (status, body) = upload(&f, "minutes.docx", &docx("Glaze supplier is Acme Clay")).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["receipt"]["detected_format"], "docx");
    let record = stored_text(&f, body["receipt"]["id"].as_str().unwrap()).await;
    assert!(
        record["text"].as_str().unwrap().contains("Acme Clay"),
        "{record}"
    );

    let (status, body) = upload(&f, "scan.pdf", &pdf_with(None)).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let scan = &body["receipt"];
    assert_eq!(scan["uncertain"], true, "{body}");
    assert!(
        scan["uncertainty_reason"]
            .as_str()
            .unwrap()
            .starts_with("no text extracted"),
        "{body}"
    );
    assert_eq!(scan["normalized_chars"], 0);
    stored_text(&f, scan["id"].as_str().unwrap()).await;

    // A plain zip is still refused.
    let (status, _) = upload(&f, "bundle.zip", &zip_of(&[("a.txt", "hello")])).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}

#[tokio::test]
async fn a_chat_attachment_is_kept_as_a_project_upload() {
    let f = fixture().await;
    let req = Request::builder()
        .method("POST")
        .uri(format!(
            "/api/v1/projects/{}/chat-attachments?name=plan.pdf",
            f.project
        ))
        .header("content-type", "application/pdf")
        .body(Body::from(pdf_with(Some("Firing schedule is weekly"))))
        .unwrap();
    let resp = korestra_api::router(f.state.clone())
        .oneshot(req)
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    let attached: Value =
        serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
    let id = attached["attachment"]["id"].as_str().unwrap().to_string();

    let (status, kept) = call(
        &f.state,
        "POST",
        &format!("/api/v1/projects/{}/uploads/from-chat", f.project),
        Some(json!({"attachment_id": id})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{kept}");
    assert_eq!(kept["receipt"]["source_label"], "plan.pdf");
    let record = stored_text(&f, kept["receipt"]["id"].as_str().unwrap()).await;
    assert!(record["text"]
        .as_str()
        .unwrap()
        .contains("Firing schedule is weekly"));

    // Someone else's file, or none: not found.
    let (status, _) = call(
        &f.state,
        "POST",
        &format!("/api/v1/projects/{}/uploads/from-chat", f.project),
        Some(json!({"attachment_id": uuid::Uuid::new_v4()})),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = call(
        &f.state,
        "POST",
        &format!("/api/v1/projects/{}/uploads/from-chat", f.project),
        Some(json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}

/// The model reads files, images and videos in every mode. The scheduled project agent reads an uploaded picture or
/// video by looking at it, when its model takes that kind (it had only the
/// empty text before).
fn looks_at_uploads(prompt: &str) -> String {
    let upload = |name: &str| {
        tool_results(prompt)
            .into_iter()
            .filter(|r| r["tool"] == "list_uploads")
            .flat_map(|r| {
                r["result"]["uploads"]
                    .as_array()
                    .cloned()
                    .unwrap_or_default()
            })
            .find(|u| u["name"] == name)
            .and_then(|u| u["id"].as_str().map(String::from))
            .unwrap_or_else(|| panic!("{name} is listed: {:?}", tool_results(prompt)))
    };
    match steps_so_far(prompt) {
        0 => tools(json!([{"tool": "list_uploads", "args": {}}])),
        1 => tools(json!([
            {"tool": "read_upload", "args": {"id": upload("shot.png")}},
            {"tool": "read_upload", "args": {"id": upload("demo.mp4")}}
        ])),
        _ => tools(json!([{"tool": "finish", "args": {"summary": "looked"}}])),
    }
}

#[tokio::test]
async fn the_scheduled_agent_looks_at_uploaded_pictures_and_videos() {
    let f = fixture().await;
    for (name, bytes) in [("shot.png", png_bytes()), ("demo.mp4", mp4_bytes())] {
        let (status, body) = upload(&f, name, &bytes).await;
        assert_eq!(status, StatusCode::CREATED, "{name}: {body}");
    }
    // Its model (by the price list) looks at pictures and watches video.
    let prices = f.dir.join("prices.json");
    std::fs::write(
        &prices,
        json!({"korestra-test-watcher": {
            "mode": "chat", "litellm_provider": "openai",
            "input_cost_per_token": 1e-7, "output_cost_per_token": 2e-7,
            "supports_vision": true, "supports_video_input": true
        }})
        .to_string(),
    )
    .unwrap();
    korestra_api::price_book::store()
        .load_saved(&prices)
        .unwrap();
    let (svc, prompts) = model(looks_at_uploads);
    let report = korestra_api::project_agent::run_project_agent(
        korestra_api::RunCtx {
            pool: &f.pg.pool,
            evidence: &f.state.evidence,
            model: &svc,
            model_name: "korestra-test-watcher",
            live: None,
            context: f.ctx,
            project: *f.project.as_uuid(),
        },
        korestra_api::project_agent::RunOptions {
            trigger: "schedule",
            instruction: None,
            max_steps: 4,
            auto_publish: true,
            shared: false,
            notifier: None,
            compact_at: korestra_api::project_agent::COMPACT_REQUIRED,
            fresh_start: false,
            web: None,
        },
    )
    .await
    .unwrap();
    assert_eq!(report.status, "done", "{report:?}");
    let sent = prompts.lock().unwrap().clone();
    let reads: Vec<Value> = tool_results(&sent[2])
        .into_iter()
        .filter(|r| r["tool"] == "read_upload")
        .collect();
    assert!(
        sent[2].contains("[attached image: shot.png (image/png)]"),
        "{reads:?}"
    );
    assert!(
        sent[2].contains("[attached video: demo.mp4 (video/mp4)]"),
        "{reads:?}"
    );

    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}
