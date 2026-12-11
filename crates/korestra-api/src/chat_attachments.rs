// SPDX-License-Identifier: Apache-2.0
//! Files in chat:
//! uploading, downloading and removing a file, and which kinds
//! of files a chat model reads — a file it cannot read is not sent to it.
//!
//! What a turn gives the model of each file is the chat agent's
//! (`chat/files.rs`); this module decides nothing about the model's words.

use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::Json;
use korestra_domain::ProjectId;
use korestra_model::MediaKind;
use korestra_storage::chat::{AttachmentMeta, ChatStore, NewAttachment};
use serde::Deserialize;
use uuid::Uuid;

use crate::caller::{ApiError, Caller};
use crate::AppState;

/// Files one message may carry.
pub const MAX_FILES_PER_MESSAGE: usize = 20;
const DEFAULT_UPLOAD_MB: usize = 100;
const DEFAULT_INLINE_MB: usize = 20;
/// Longest a file is read for before it is kept unread.
const PREPARE_LIMIT: std::time::Duration = std::time::Duration::from_secs(90);

fn megabytes(var: &str, default: usize, max: usize) -> usize {
    crate::settings::var(var)
        .and_then(|v| v.trim().parse::<usize>().ok())
        .filter(|n| *n > 0)
        .map(|n| n.min(max))
        .unwrap_or(default)
        * 1024
        * 1024
}

/// Largest file accepted: `KORESTRA_CHAT_UPLOAD_MAX_MB` (default 100, at most 1 024).
pub fn max_upload_bytes() -> usize {
    megabytes("KORESTRA_CHAT_UPLOAD_MAX_MB", DEFAULT_UPLOAD_MB, 1_024)
}

/// Most media sent inside one request: `KORESTRA_MEDIA_INLINE_MAX_MB` (default 20).
pub fn inline_media_bytes() -> usize {
    megabytes("KORESTRA_MEDIA_INLINE_MAX_MB", DEFAULT_INLINE_MB, 200)
}

/// The kinds of files a model takes inside a message.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Takes {
    pub image: bool,
    pub audio: bool,
    pub video: bool,
    pub pdf: bool,
}

impl Takes {
    pub fn all() -> Self {
        Self {
            image: true,
            audio: true,
            video: true,
            pdf: true,
        }
    }

    pub fn none() -> Self {
        Self::default()
    }

    pub fn of(&self, kind: MediaKind) -> bool {
        match kind {
            MediaKind::Image => self.image,
            MediaKind::Audio => self.audio,
            MediaKind::Video => self.video,
            MediaKind::Pdf => self.pdf,
        }
    }

    fn without(mut self, kind: MediaKind) -> Self {
        match kind {
            MediaKind::Image => self.image = false,
            MediaKind::Audio => self.audio = false,
            MediaKind::Video => self.video = false,
            MediaKind::Pdf => self.pdf = false,
        }
        self
    }

    /// What a model list's `input_modalities` say; `None` when they say
    /// nothing.
    pub fn from_modalities(modalities: &[String]) -> Option<Self> {
        if modalities.is_empty() {
            return None;
        }
        let has = |m: &str| modalities.iter().any(|x| x == m);
        Some(Self {
            image: has("image"),
            audio: has("audio"),
            video: has("video"),
            pdf: has("pdf") || has("file"),
        })
    }

    /// What LiteLLM's flags say; an image is tried when nothing says.
    pub fn from_litellm(media: Option<korestra_model::litellm::MediaSupport>) -> Self {
        let m = media.unwrap_or_default();
        Self {
            image: m.image.unwrap_or(true),
            audio: m.audio.unwrap_or(false),
            video: m.video.unwrap_or(false),
            pdf: m.pdf.unwrap_or(false),
        }
    }
}

/// How one turn gives files to its model.
pub struct MediaSetup {
    pub takes: Takes,
    /// Most media bytes sent inside one request.
    pub inline_max_bytes: usize,
}

impl MediaSetup {
    pub fn new(takes: Takes) -> Self {
        Self {
            takes,
            inline_max_bytes: inline_media_bytes(),
        }
    }

    /// For the chat model `model`: what it reads (`takes_for`).
    pub async fn for_chat_model(model: &str) -> Self {
        Self::new(takes_for(model).await)
    }
}

/// What a model reads, from what a provider's list says of it (`listed`),
/// else LiteLLM's flags (an image is tried when nothing says), less what it
/// refused in this process.
pub fn takes_of(
    model: &str,
    listed: Option<&korestra_model::catalog::ModelInfo>,
    hint: crate::price_book::PriceHint,
) -> Takes {
    let mut takes = listed
        .and_then(|m| Takes::from_modalities(&m.input_modalities))
        .unwrap_or_else(|| {
            Takes::from_litellm(crate::price_book::lookup(model, hint).map(|m| m.media))
        });
    for kind in refused_by(model) {
        takes = takes.without(kind);
    }
    takes
}

/// What the chat model `model` reads, from the chat endpoint's list.
pub async fn takes_for(model: &str) -> Takes {
    takes_for_role(crate::llm::Role::Chat, model).await
}

/// What `model` reads, from the list of the endpoint `role` uses (the
/// project agent's model is the extraction role's).
pub async fn takes_for_role(role: crate::llm::Role, model: &str) -> Takes {
    let settings = crate::llm::LlmSettings::from_env(role).ok().flatten();
    let listed = match &settings {
        Some(s) => crate::llm::list_models(&s.endpoint)
            .await
            .unwrap_or_default(),
        None => vec![],
    };
    let hint = match settings.as_ref().map(|s| &s.endpoint) {
        Some(crate::llm::Endpoint::Bedrock { .. }) => crate::price_book::PriceHint::Bedrock,
        _ => crate::price_book::PriceHint::OpenAiCompatible,
    };
    takes_of(model, listed.iter().find(|m| m.id == model), hint)
}

/// The kinds a model reads, as `GET /api/v1/models` says them.
pub fn inputs_of(takes: &Takes) -> Vec<&'static str> {
    [
        (takes.image, "image"),
        (takes.audio, "audio"),
        (takes.video, "video"),
        (takes.pdf, "pdf"),
    ]
    .into_iter()
    .filter_map(|(on, k)| on.then_some(k))
    .collect()
}

/// The kind of media a model must take to read a file: an image, a
/// recording, a video, a PDF with no text layer; `None` for a file read as
/// text (or named only).
pub fn needs(m: &AttachmentMeta) -> Option<MediaKind> {
    match m.kind.as_str() {
        "image" => Some(MediaKind::Image),
        "audio" => Some(MediaKind::Audio),
        "video" => Some(MediaKind::Video),
        "document" if m.media_type == "application/pdf" && m.meta["scanned"] == true => {
            Some(MediaKind::Pdf)
        }
        _ => None,
    }
}

/// Whether a reader turned the file into text.
pub fn read_by_reader(m: &AttachmentMeta) -> bool {
    m.meta.get("text_by").and_then(|v| v.as_str()).is_some() && m.chars.unwrap_or(0) > 0
}

/// Why `model` cannot be sent these files, when it cannot: a kind it does not
/// read, or more media than is sent at once.
pub fn unreadable(files: &[AttachmentMeta], takes: &Takes, model: Option<&str>) -> Option<String> {
    let model = model.unwrap_or("no model is configured, and so nothing");
    let mut why = Vec::new();
    let mut bytes = 0i64;
    for f in files {
        let Some(kind) = needs(f) else { continue };
        // Its reader's text stands in for it.
        if !takes.of(kind) && read_by_reader(f) {
            continue;
        }
        if !takes.of(kind) {
            let hint = crate::readers::Reader::for_file(&f.kind, &f.format, &f.name)
                .map(|r| format!("; or have it read: set {}", r.setting()))
                .unwrap_or_default();
            why.push(format!(
                "{model} cannot read {} ({}{}{hint})",
                f.name,
                kind.as_str(),
                if kind == MediaKind::Pdf {
                    " with no text layer"
                } else {
                    ""
                }
            ));
        } else {
            bytes += f.size;
        }
    }
    if bytes > inline_media_bytes() as i64 {
        why.push(format!(
            "the images, recordings and videos are {} MB together, more than the {} MB a model \
             is sent at once (KORESTRA_MEDIA_INLINE_MAX_MB)",
            bytes / (1024 * 1024),
            inline_media_bytes() / (1024 * 1024)
        ));
    }
    (!why.is_empty()).then(|| why.join("; "))
}

type Refusals = std::sync::Mutex<std::collections::BTreeSet<(String, &'static str)>>;

fn refusals() -> &'static Refusals {
    static R: std::sync::OnceLock<Refusals> = std::sync::OnceLock::new();
    R.get_or_init(Default::default)
}

/// Remember, for this process, that `model` refused files of `kind`.
pub fn remember_refusal(model: &str, kind: MediaKind) {
    if let Ok(mut r) = refusals().lock() {
        r.insert((model.to_string(), kind.as_str()));
    }
}

/// The kinds `model` refused in this process.
pub fn refused_by(model: &str) -> Vec<MediaKind> {
    let Ok(r) = refusals().lock() else {
        return vec![];
    };
    [
        MediaKind::Image,
        MediaKind::Audio,
        MediaKind::Video,
        MediaKind::Pdf,
    ]
    .into_iter()
    .filter(|k| r.contains(&(model.to_string(), k.as_str())))
    .collect()
}

/// Whether a provider's error says it would not take a file.
pub fn is_media_refusal(error: &str) -> bool {
    let e = error.to_lowercase();
    [
        "image",
        "vision",
        "multimodal",
        "multi-modal",
        "modalit",
        "audio",
        "video",
        "input_file",
        "file input",
        "file_data",
        "unsupported content",
        "content type",
    ]
    .iter()
    .any(|w| e.contains(w))
}

/// A file of the chat, as one turn sees it.
#[derive(Debug, Clone)]
pub struct TurnFile {
    pub meta: AttachmentMeta,
    /// The earlier message (index in the history) it came with; `None`: the
    /// question being answered.
    pub at: Option<usize>,
}

/// The chat's files and how to give them to the model.
pub struct TurnFiles {
    pub files: Vec<TurnFile>,
    pub setup: MediaSetup,
}

// ---------------------------------------------------------------------------
// Routes
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct UploadQuery {
    #[serde(default)]
    pub name: Option<String>,
}

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    hex::encode(Sha256::digest(bytes))
}

/// `POST /api/v1/projects/{id}/chat-attachments?name=<file name>` — the raw
/// bytes of one file, kept for the caller alone until a question carries it.
pub async fn upload(
    State(state): State<AppState>,
    caller: Caller,
    Path(project_id): Path<Uuid>,
    Query(query): Query<UploadQuery>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<(StatusCode, Json<serde_json::Value>), ApiError> {
    let project = ProjectId::from_uuid(project_id);
    let pool = crate::chat::guard_project(&state, &caller, project).await?;
    if body.is_empty() {
        return Err(crate::chat::bad_request("empty_file"));
    }
    if body.len() > max_upload_bytes() {
        return Err((
            StatusCode::PAYLOAD_TOO_LARGE,
            Json(serde_json::json!({"error": "file_too_large",
                "detail": format!("files may be at most {} MB (KORESTRA_CHAT_UPLOAD_MAX_MB)",
                    max_upload_bytes() / (1024 * 1024))})),
        ));
    }
    let name = query
        .name
        .filter(|n| !n.trim().is_empty())
        .unwrap_or_else(|| "file".into());
    let declared = headers
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string)
        .filter(|t| t != "application/octet-stream");
    let bytes = body.to_vec();
    let sha256 = sha256_hex(&bytes);
    let (for_reading, n, d) = (bytes.clone(), name.clone(), declared.clone());
    let reading = crate::settings::spawn_blocking(move || {
        korestra_attachments::prepare(&n, d.as_deref(), &for_reading, &Default::default())
    });
    let prepared = match tokio::time::timeout(PREPARE_LIMIT, reading).await {
        Ok(Ok(p)) => p,
        _ => {
            // Too slow, or reading it failed: kept, not read.
            let mut p =
                korestra_attachments::prepare(&name, declared.as_deref(), b"", &Default::default());
            p.note = Some("the file could not be read in time; it is kept unread".into());
            p
        }
    };
    let mut prepared = prepared;
    // A file with no text its reader can turn into text:
    // kept as marked text beside the file, so a model that cannot look at
    // the file itself still reads it.
    if prepared.text.as_deref().is_none_or(|t| t.trim().is_empty()) {
        if let Some(reader) = crate::readers::Reader::for_file(
            prepared.kind.as_str(),
            &prepared.format,
            &prepared.name,
        )
        .filter(|r| crate::readers::configured(*r).is_some())
        {
            match crate::readers::read(reader, &name, &bytes).await {
                crate::readers::Outcome::Read { reader, text } => {
                    prepared.text = Some(format!("[{}]\n{text}", reader.label()));
                    prepared.meta["text_by"] = serde_json::json!(reader.as_str());
                    prepared.note = Some(reader.label().to_string());
                }
                other => {
                    prepared.note = other.no_text_reason();
                }
            }
        }
    }
    let file = NewAttachment {
        id: Uuid::new_v4(),
        name: prepared.name,
        media_type: prepared.media_type,
        kind: prepared.kind.as_str().into(),
        format: prepared.format,
        sha256,
        content: bytes,
        model_content: prepared.model_bytes,
        text: prepared.text,
        note: prepared.note,
        meta: prepared.meta,
    };
    let meta = ChatStore::new(pool)
        .add_attachment(caller.context, project, &file)
        .await
        .map_err(|e| crate::chat::failed(e.into()))?;
    Ok((
        StatusCode::CREATED,
        Json(serde_json::json!({ "attachment": meta })),
    ))
}

/// What a file is served as: never anything a browser renders as a page.
fn served_type(media_type: &str) -> String {
    let t = media_type.to_lowercase();
    let active = ["html", "xml", "javascript", "ecmascript", "svg"]
        .iter()
        .any(|w| t.contains(w));
    if active || t.starts_with("text/") {
        "text/plain; charset=utf-8".into()
    } else if t.is_empty() {
        "application/octet-stream".into()
    } else {
        media_type.to_string()
    }
}

/// `GET /api/v1/projects/{id}/chat-attachments/{file}` — one of the caller's
/// files, as an attachment.
pub async fn download(
    State(state): State<AppState>,
    caller: Caller,
    Path((project_id, file_id)): Path<(Uuid, Uuid)>,
) -> Result<axum::response::Response, ApiError> {
    use axum::response::IntoResponse;
    let project = ProjectId::from_uuid(project_id);
    let pool = crate::chat::guard_project(&state, &caller, project).await?;
    let file = ChatStore::new(pool)
        .attachment(caller.context, project, file_id)
        .await
        .map_err(|e| crate::chat::failed(e.into()))?
        .ok_or_else(|| crate::chat::not_found("file_not_found"))?;
    let disposition = format!(
        "attachment; filename=\"{}\"",
        file.meta.name.replace(['"', '\\'], "_")
    );
    Ok((
        [
            (
                axum::http::header::CONTENT_TYPE,
                served_type(&file.meta.media_type),
            ),
            (axum::http::header::CONTENT_DISPOSITION, disposition),
            (
                axum::http::header::X_CONTENT_TYPE_OPTIONS,
                "nosniff".to_string(),
            ),
            (
                axum::http::header::CACHE_CONTROL,
                "private, no-store".to_string(),
            ),
        ],
        file.content,
    )
        .into_response())
}

/// `DELETE /api/v1/projects/{id}/chat-attachments/{file}` — one of the
/// caller's files that was never sent.
pub async fn delete(
    State(state): State<AppState>,
    caller: Caller,
    Path((project_id, file_id)): Path<(Uuid, Uuid)>,
) -> Result<StatusCode, ApiError> {
    let project = ProjectId::from_uuid(project_id);
    let pool = crate::chat::guard_project(&state, &caller, project).await?;
    let gone = ChatStore::new(pool)
        .delete_unsent_attachment(caller.context, project, file_id)
        .await
        .map_err(|e| crate::chat::failed(e.into()))?;
    if gone {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(crate::chat::not_found("file_not_found"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nothing_is_served_as_something_a_browser_runs() {
        for t in [
            "text/html",
            "image/svg+xml",
            "application/xml",
            "text/javascript",
            "text/markdown",
            "application/xhtml+xml",
        ] {
            assert_eq!(served_type(t), "text/plain; charset=utf-8", "{t}");
        }
        assert_eq!(served_type("image/png"), "image/png");
        assert_eq!(served_type("application/pdf"), "application/pdf");
        assert_eq!(served_type(""), "application/octet-stream");
    }

    #[test]
    fn a_media_refusal_is_told_from_other_errors() {
        assert!(is_media_refusal(
            "provider failure: rejected (400): No endpoints found that support image input"
        ));
        assert!(is_media_refusal("This model does not support audio"));
        assert!(!is_media_refusal("provider failure: rate limited"));
    }

    #[test]
    fn the_list_says_what_a_model_takes_and_litellm_fills_in() {
        let t = Takes::from_modalities(&["text".into(), "image".into(), "file".into()]).unwrap();
        assert_eq!(
            t,
            Takes {
                image: true,
                audio: false,
                video: false,
                pdf: true
            }
        );
        assert_eq!(Takes::from_modalities(&[]), None);
        assert_eq!(
            Takes::from_litellm(None),
            Takes {
                image: true,
                ..Takes::none()
            },
            "an image is tried when nothing says"
        );
    }
}
