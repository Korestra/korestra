// SPDX-License-Identifier: Apache-2.0
//! Files in chat.
//! Any kind of file can be sent: text, images, video and audio, as in a chat
//! assistant's web app.
//!
//! On a real ledger: a file is uploaded (raw bytes), sent with a question,
//! read by the model — small text inside the message, a long one through
//! `read_attachment`, an image as a part of the message — cited as
//! `file · <name>`, downloaded only by its owner, and deleted with the chat.
//! A file the chosen model cannot read is refused when it is sent;
//! a model
//! that refuses images anyway is asked again without them.

use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use tower::ServiceExt;
use uuid::Uuid;

use korestra_api::chat::{create_session, load_session, start_turn_files, TurnOptions};
use korestra_api::chat_attachments::{MediaSetup, Takes};
use korestra_domain::{PrincipalId, RequestContext};
use korestra_model::{ModelService, Provider, ProviderFailure, ProviderResponse};

#[path = "support/chat_fixture.rs"]
mod chat_fixture;
#[path = "../../korestra-storage/tests/pg_retrieval_harness.rs"]
mod harness;
use chat_fixture::*;

const OPTS: TurnOptions = TurnOptions {
    include_sources: true,
    include_pending: false,
};

async fn upload(
    f: &Fixture,
    name: &str,
    content_type: &str,
    bytes: Vec<u8>,
) -> (StatusCode, Value) {
    let req = Request::builder()
        .method("POST")
        .uri(format!(
            "/api/v1/projects/{}/chat-attachments?name={}",
            f.project,
            korestra_connector_http::encode_path_segment(name)
        ))
        .header("content-type", content_type)
        .body(Body::from(bytes))
        .unwrap();
    let resp = korestra_api::router(f.state.clone())
        .oneshot(req)
        .await
        .unwrap();
    let status = resp.status();
    let body = resp.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&body).unwrap_or(Value::Null))
}

async fn uploaded(f: &Fixture, name: &str, content_type: &str, bytes: Vec<u8>) -> Value {
    let (status, body) = upload(f, name, content_type, bytes).await;
    assert_eq!(status, StatusCode::CREATED, "{name}: {body}");
    body["attachment"].clone()
}

fn id_of(v: &Value) -> Uuid {
    v["id"].as_str().unwrap().parse().unwrap()
}

fn png(w: u32, h: u32) -> Vec<u8> {
    let img = image::RgbImage::from_pixel(w, h, image::Rgb([10, 200, 10]));
    let mut buf = std::io::Cursor::new(Vec::new());
    img.write_to(&mut buf, image::ImageFormat::Png).unwrap();
    buf.into_inner()
}

/// The `L…` id the question gives a file.
fn file_id(prompt: &str, name: &str) -> Option<String> {
    let words: Vec<&str> = prompt.split_whitespace().collect();
    words
        .windows(2)
        .find(|w| w[1].trim_matches(|c: char| !c.is_alphanumeric() && c != '.') == name)
        .map(|w| {
            w[0].trim_matches(|c: char| !c.is_alphanumeric())
                .to_string()
        })
        .filter(|id| id.starts_with('L'))
}

fn reads_the_files(prompt: &str) -> String {
    match steps_so_far(prompt) {
        0 => {
            let big = file_id(prompt, "big.txt").unwrap_or_default();
            tools(json!([
                {"tool": "read_attachment", "args": {"id": big, "query": "BIG-MARKER-2"}}
            ]))
        }
        _ => {
            let plan = file_id(prompt, "plan.md").unwrap_or_default();
            answer(json!([{"text": "Regional desks own bulk enquiries.", "citation_ids": [plan]}]))
        }
    }
}

fn big_text() -> String {
    let mut t = "BIG-MARKER-1 start of the long file.\n".to_string();
    t.push_str(&"Plants report their capacity every week.\n".repeat(1_200));
    t.push_str("BIG-MARKER-2 the Dahej plant runs at 1200 tonnes.\n");
    t
}

#[tokio::test]
async fn a_file_is_uploaded_sent_read_cited_and_deleted_with_its_chat() {
    let f = fixture().await;
    let pool = f.pg.pool.clone();
    let plan_text = "# Plan\nRegional desks own bulk enquiries. ATTACH-MARKER";
    let plan = uploaded(
        &f,
        "plan.md",
        "text/markdown",
        plan_text.as_bytes().to_vec(),
    )
    .await;
    assert_eq!(plan["kind"], "text");
    assert_eq!(plan["chars"], plan_text.chars().count());
    let big = uploaded(&f, "big.txt", "text/plain", big_text().into_bytes()).await;
    let chart = uploaded(&f, "chart.png", "image/png", png(40, 30)).await;
    assert_eq!(chart["kind"], "image");
    assert_eq!(chart["meta"]["width"], 40);
    let page = uploaded(
        &f,
        "page.html",
        "text/html",
        b"<html><body>hi<script>alert(1)</script></body></html>".to_vec(),
    )
    .await;

    // Download: the owner only, as an attachment, HTML never as HTML.
    let base = format!("/api/v1/projects/{}/chat-attachments", f.project);
    let (status, headers, body) = download(&f.state, &format!("{base}/{}", id_of(&page))).await;
    assert_eq!(status, StatusCode::OK);
    let header = |n: &str| {
        headers
            .iter()
            .find(|(k, _)| k == n)
            .map(|(_, v)| v.clone())
            .unwrap_or_default()
    };
    assert_eq!(header("content-type"), "text/plain; charset=utf-8");
    assert_eq!(
        header("content-disposition"),
        "attachment; filename=\"page.html\""
    );
    assert_eq!(header("x-content-type-options"), "nosniff");
    assert!(
        String::from_utf8(body).unwrap().contains("<script>"),
        "the exact bytes"
    );
    let other = PrincipalId::new();
    sqlx::query(
        "INSERT INTO principals (tenant_id,id,identity_ref,role,status,created_at,updated_at)
         VALUES ($1,$2,'local:other','member','active',NOW(),NOW())",
    )
    .bind(f.ctx.tenant_id.as_uuid())
    .bind(other.as_uuid())
    .execute(&pool)
    .await
    .unwrap();
    let them = RequestContext::new(f.ctx.tenant_id, other);
    let store = korestra_storage::chat::ChatStore::new(pool.clone());
    assert!(store
        .attachment(them, f.project, id_of(&plan))
        .await
        .unwrap()
        .is_none());

    // An unsent file can be removed.
    let (status, _) = call(
        &f.state,
        "DELETE",
        &format!("{base}/{}", id_of(&page)),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);

    // Sent with a question and read by a model that sees images.
    let s = create_session(&pool, f.ctx, f.project, "What do these say?")
        .await
        .unwrap();
    let (m, prompts) = model(reads_the_files);
    let ids = vec![id_of(&plan), id_of(&big), id_of(&chart)];
    start_turn_files(
        korestra_api::OwnedRunCtx {
            pool: pool.clone(),
            evidence: f.state.evidence.clone(),
            model: Some((m, "fake".into(), None)),
            live: None,
            context: f.ctx,
            project: f.project,
            scope: None,
        },
        s.id,
        "What do these say?".into(),
        OPTS,
        ids.clone(),
        Some(MediaSetup::new(Takes::all())),
    )
    .await
    .unwrap()
    .await
    .unwrap();
    let sent = prompts.lock().unwrap().clone();
    let question = question_of(&sent[0]);
    assert!(
        question.contains("ATTACH-MARKER"),
        "a small file is in the message: {question}"
    );
    assert!(
        question.contains("[attached image: chart.png (image/png)]"),
        "the image is a part of the message: {question}"
    );
    assert!(question.contains("big.txt") && question.contains("read_attachment"));
    assert!(
        !question.contains("BIG-MARKER-2"),
        "a long file is read on request"
    );
    let read = tool_results(&sent[1]);
    assert!(
        read[0]["result"].to_string().contains("BIG-MARKER-2"),
        "{:?}",
        read[0]
    );

    let view = load_session(&pool, f.ctx, f.project, None, s.id)
        .await
        .unwrap()
        .unwrap();
    let asked = &view.messages[0];
    let names: Vec<&str> = asked.attachments.iter().map(|a| a.name.as_str()).collect();
    assert_eq!(names, ["plan.md", "big.txt", "chart.png"]);
    let reply = view.messages[1].reply.clone().unwrap();
    let cited = &reply["sections"][0]["citations"][0];
    assert_eq!(cited["kind"], "file", "{reply}");
    assert_eq!(cited["label"], "file · plan.md");

    // A file goes with one question only, and only its owner's.
    let chats = format!("/api/v1/projects/{}/chats", f.project);
    let (status, body) = call(
        &f.state,
        "POST",
        &chats,
        Some(json!({"message": "again", "attachments": [id_of(&plan)]})),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["error"], "attachment_not_found");
    // A message may be only files.
    let solo = uploaded(&f, "notes.txt", "text/plain", b"solo".to_vec()).await;
    let (status, body) = call(
        &f.state,
        "POST",
        &chats,
        Some(json!({"message": "", "attachments": [id_of(&solo)]})),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_eq!(body["session"]["title"], "notes.txt");
    // The stateless route takes none.
    let (status, body) = call(
        &f.state,
        "POST",
        &format!("/api/v1/projects/{}/chat", f.project),
        Some(json!({"message": "hi", "attachments": [id_of(&solo)]})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"], "attachments_need_a_saved_chat");

    // Deleting the chat deletes its files.
    let (status, _) = call(&f.state, "DELETE", &format!("{chats}/{}", s.id), None).await;
    assert!(status.is_success());
    let left: i64 = sqlx::query_scalar("SELECT count(*) FROM chat_attachments WHERE id = ANY ($1)")
        .bind(&ids)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(left, 0);

    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}

/// A provider that refuses any request carrying an image, as gateways do for
/// text-only models.
struct RefusesImages(Arc<Mutex<Vec<String>>>);

#[async_trait::async_trait]
impl Provider for RefusesImages {
    fn model_id(&self) -> String {
        "refusing-fake".into()
    }
    async fn complete(&self, prompt: String) -> Result<ProviderResponse, ProviderFailure> {
        self.0.lock().unwrap().push(prompt.clone());
        if prompt.contains("[attached image") {
            return Err(ProviderFailure::from_http(
                400,
                r#"{"error":{"message":"No endpoints found that support image input"}}"#,
            ));
        }
        Ok(ProviderResponse {
            text: answer(json!([{"text": "Answered without the image.", "citation_ids": []}])),
            cost_micros: 1,
            total_tokens: None,
            usage: Default::default(),
        })
    }
}

#[tokio::test]
async fn a_model_that_refuses_images_is_asked_again_without_them() {
    let f = fixture().await;
    let pool = f.pg.pool.clone();
    let chart = uploaded(&f, "chart.png", "image/png", png(20, 20)).await;
    let s = create_session(&pool, f.ctx, f.project, "chart?")
        .await
        .unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let m = ModelService::new(Box::new(RefusesImages(seen.clone())), u64::MAX);
    start_turn_files(
        korestra_api::OwnedRunCtx {
            pool: pool.clone(),
            evidence: f.state.evidence.clone(),
            model: Some((m, "refusing-fake".into(), None)),
            live: None,
            context: f.ctx,
            project: f.project,
            scope: None,
        },
        s.id,
        "chart?".into(),
        OPTS,
        vec![id_of(&chart)],
        Some(MediaSetup::new(Takes::all())),
    )
    .await
    .unwrap()
    .await
    .unwrap();
    let view = load_session(&pool, f.ctx, f.project, None, s.id)
        .await
        .unwrap()
        .unwrap();
    let reply = view.messages[1].reply.clone().unwrap();
    assert_eq!(reply["mode"], "model", "{reply}");
    assert!(
        reply["notes"]
            .to_string()
            .contains("refusing-fake did not take the image"),
        "{reply}"
    );
    let calls = seen.lock().unwrap().clone();
    assert!(calls[0].contains("[attached image") && !calls[1].contains("[attached image"));

    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}

/// No separate model reads files: a file the chat's model cannot take is
/// refused, one it can take is sent. With no model that sees (none is configured here), an image is refused on
/// send and stays unsent; text goes to any model; the models list says what
/// each model reads.
#[tokio::test]
async fn a_file_the_model_cannot_read_is_refused_when_sent() {
    let f = fixture().await;
    let chart = uploaded(&f, "chart.png", "image/png", png(20, 20)).await;
    let note = uploaded(&f, "note.txt", "text/plain", b"plain words".to_vec()).await;
    let chats = format!("/api/v1/projects/{}/chats", f.project);
    let (status, body) = call(
        &f.state,
        "POST",
        &chats,
        Some(json!({"message": "What is in it?", "attachments": [id_of(&chart), id_of(&note)]})),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"], "model_cannot_read_file");
    assert!(
        body["detail"].as_str().unwrap().contains("chart.png"),
        "{body}"
    );
    let sessions: i64 = sqlx::query_scalar("SELECT count(*) FROM chat_sessions")
        .fetch_one(&f.pg.pool)
        .await
        .unwrap();
    assert_eq!(sessions, 0, "no chat is left behind");
    // Both are still the person's to send.
    let (status, _) = call(
        &f.state,
        "POST",
        &chats,
        Some(json!({"message": "What is in it?", "attachments": [id_of(&note)]})),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "text goes to any model");
    assert!(korestra_storage::chat::ChatStore::new(f.pg.pool.clone())
        .attachment(f.ctx, f.project, id_of(&chart))
        .await
        .unwrap()
        .is_some_and(|a| a.meta.seq.is_none()));

    // What a listed model reads: its list's modalities, else LiteLLM's,
    // an image tried when nothing says, never what it refused.
    use korestra_api::chat_attachments::{inputs_of, Takes};
    let info = |inputs: &[&str]| korestra_model::catalog::ModelInfo {
        id: "m".into(),
        label: None,
        context_tokens: None,
        max_output_tokens: None,
        efforts: vec![],
        prices: Default::default(),
        input_modalities: inputs.iter().map(|s| s.to_string()).collect(),
        output_text_only: true,
        output_modalities: vec!["text".into()],
    };
    assert_eq!(
        inputs_of(
            &Takes::from_modalities(
                &info(&["text", "image", "audio", "video", "file"]).input_modalities
            )
            .unwrap()
        ),
        vec!["image", "audio", "video", "pdf"]
    );
    assert_eq!(
        inputs_of(&Takes::from_modalities(&info(&["text"]).input_modalities).unwrap()),
        Vec::<&str>::new()
    );

    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}
