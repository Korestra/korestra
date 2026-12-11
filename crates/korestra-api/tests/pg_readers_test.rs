// SPDX-License-Identifier: Apache-2.0
//! Readers for files that hold no text,
//! on a real ledger, with stand-in reader commands:
//!
//! - with no reader configured, a scan or a recording is kept and says
//!   plainly that no reader is configured, and a chat refuses to send it to
//!   a model that cannot read it, naming the setting;
//! - with `KORESTRA_OCR_COMMAND` / `KORESTRA_TRANSCRIBE_COMMAND`, a scanned PDF and a
//!   recording become text marked as OCR or transcript (uncertain), in
//!   Uploads and in a chat — and nothing is sent to a model for it.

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

fn mp3() -> Vec<u8> {
    let mut b = b"ID3\x03\x00\x00\x00\x00\x00\x00".to_vec();
    b.extend(std::iter::repeat_n(0u8, 512));
    b
}

async fn upload(f: &Fixture, name: &str, bytes: &[u8]) -> Value {
    let (status, body) = call(
        &f.state,
        "POST",
        &format!("/api/v1/projects/{}/uploads", f.project),
        Some(json!({
            "filename": name,
            "content_base64": base64::engine::general_purpose::STANDARD.encode(bytes),
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{name}: {body}");
    body["receipt"].clone()
}

async fn attach(f: &Fixture, name: &str, bytes: Vec<u8>) -> Value {
    let req = Request::builder()
        .method("POST")
        .uri(format!(
            "/api/v1/projects/{}/chat-attachments?name={name}",
            f.project
        ))
        .body(Body::from(bytes))
        .unwrap();
    let resp = korestra_api::router(f.state.clone())
        .oneshot(req)
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    let body: Value =
        serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
    body["attachment"].clone()
}

#[tokio::test]
async fn a_configured_reader_turns_a_scan_and_a_recording_into_marked_text() {
    // One test: the readers are process settings.
    std::env::remove_var("KORESTRA_OCR_COMMAND");
    std::env::remove_var("KORESTRA_TRANSCRIBE_COMMAND");
    let f = fixture().await;
    let chats = format!("/api/v1/projects/{}/chats", f.project);

    // No reader: kept, and it says why there is no text.
    let scan = upload(&f, "scan.pdf", &pdf_with(None)).await;
    assert_eq!(scan["uncertain"], true);
    let why = scan["uncertainty_reason"].as_str().unwrap();
    assert!(why.starts_with("no text extracted"), "{why}");
    assert!(
        why.contains("KORESTRA_OCR_COMMAND"),
        "names the setting: {why}"
    );
    let rec = upload(&f, "standup.mp3", &mp3()).await;
    assert!(
        rec["uncertainty_reason"]
            .as_str()
            .unwrap()
            .contains("KORESTRA_TRANSCRIBE_COMMAND"),
        "{rec}"
    );
    // Read again with still no reader: nothing changes, and it says why.
    let first = scan["id"].clone();
    let again = format!(
        "/api/v1/projects/{}/uploads/{}/read-again",
        f.project,
        scan["id"].as_str().unwrap()
    );
    let (status, body) = call(&f.state, "POST", &again, None).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"], "still_no_text", "{body}");
    assert!(
        body["detail"]
            .as_str()
            .unwrap()
            .contains("KORESTRA_OCR_COMMAND"),
        "{body}"
    );
    // A chat refuses it, and names what would read it.
    let file = attach(&f, "scan.pdf", pdf_with(None)).await;
    let (status, body) = call(
        &f.state,
        "POST",
        &chats,
        Some(json!({"message": "What does it say?", "attachments": [file["id"]]})),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(
        body["detail"]
            .as_str()
            .unwrap()
            .contains("KORESTRA_OCR_COMMAND"),
        "{body}"
    );

    // Readers configured (stand-ins that read the file they are given).
    std::env::set_var(
        "KORESTRA_OCR_COMMAND",
        "test -s {file} && printf 'Kiln trial starts in March'",
    );
    std::env::set_var(
        "KORESTRA_TRANSCRIBE_COMMAND",
        "test -s {file} && printf 'Raj: the kiln is ready for firing'",
    );
    let scan = upload(&f, "scan2.pdf", &pdf_with(None)).await;
    assert_eq!(scan["uncertain"], true, "{scan}");
    assert!(
        scan["uncertainty_reason"]
            .as_str()
            .unwrap()
            .starts_with("OCR text"),
        "{scan}"
    );
    assert!(scan["normalized_chars"].as_u64().unwrap() > 10, "{scan}");
    let rec = upload(&f, "standup2.mp3", &mp3()).await;
    assert!(
        rec["uncertainty_reason"]
            .as_str()
            .unwrap()
            .starts_with("transcript"),
        "{rec}"
    );

    // The scan stored before the reader was configured: Read again reads the
    // stored bytes now, and the text is a new revision of the same upload.
    let (status, body) = call(&f.state, "POST", &again, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let reread = &body["receipt"];
    assert_eq!(reread["id"], first, "{body}");
    assert!(
        reread["uncertainty_reason"]
            .as_str()
            .unwrap()
            .starts_with("OCR text"),
        "{body}"
    );
    assert!(reread["normalized_chars"].as_u64().unwrap() > 10, "{body}");
    assert_eq!(body["revision_recorded"], true, "{body}");
    let (status, list) = call(
        &f.state,
        "GET",
        &format!("/api/v1/projects/{}/uploads", f.project),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let listed = list
        .as_array()
        .unwrap()
        .iter()
        .find(|u| u["id"] == first)
        .unwrap();
    assert!(
        listed["uncertainty_reason"]
            .as_str()
            .unwrap()
            .starts_with("OCR text"),
        "{listed}"
    );
    let revisions: Vec<(String,)> = sqlx::query_as(
        "SELECT native_version FROM source_revisions
          WHERE tenant_id = $1 AND project_id = $2 AND metadata->>'upload_id' = $3
          ORDER BY created_at",
    )
    .bind(f.ctx.tenant_id.as_uuid())
    .bind(f.project.as_uuid())
    .bind(first.as_str().unwrap())
    .fetch_all(&f.pg.pool)
    .await
    .unwrap();
    assert_eq!(revisions.len(), 2, "{revisions:?}");
    assert_ne!(revisions[0].0, revisions[1].0);
    // An upload that has text is not read again.
    let (status, body) = call(&f.state, "POST", &again, None).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"], "has_text", "{body}");

    // In a chat: the scan is read as OCR text, so a model that cannot read
    // PDFs without text (here: none is configured) is not refused.
    let file = attach(&f, "scan3.pdf", pdf_with(None)).await;
    assert_eq!(file["meta"]["text_by"], "ocr", "{file}");
    assert!(file["chars"].as_i64().unwrap() > 10, "{file}");
    let (status, body) = call(
        &f.state,
        "POST",
        &chats,
        Some(json!({"message": "What does it say?", "attachments": [file["id"]]})),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");

    // A reader that fails is said, not an empty file.
    std::env::set_var("KORESTRA_OCR_COMMAND", "echo broken >&2; exit 3");
    let failed = upload(&f, "scan4.pdf", &pdf_with(None)).await;
    let why = failed["uncertainty_reason"].as_str().unwrap();
    assert!(
        why.contains("the reader failed") && why.contains("broken"),
        "{why}"
    );

    std::env::remove_var("KORESTRA_OCR_COMMAND");
    std::env::remove_var("KORESTRA_TRANSCRIBE_COMMAND");
    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}
