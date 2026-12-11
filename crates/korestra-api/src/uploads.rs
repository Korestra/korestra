// SPDX-License-Identifier: Apache-2.0
//! Upload routes: safe document/transcript ingestion.
//!
//! Transport is bounded base64-in-JSON (not multipart) so every field is
//! schema-validated before it reaches the parser; the global body limit caps
//! the wire size. The parser (`korestra_connectors::upload`) strips active content,
//! rejects archives/traversal/bombs, preserves transcript timing/speakers and
//! labels uncertain input. Exact raw bytes are written to the content-addressed
//! evidence store; the receipt references that hash.

use axum::{
    extract::{Path, State},
    http::StatusCode,
    Json,
};
use base64::Engine as _;
use korestra_connectors::upload::{parse_upload, UploadError, UploadFormat, UploadLimits};
use korestra_domain::ProjectId;
use korestra_storage::uploads::{UploadReceipt, UploadStoreError};
use serde::{Deserialize, Serialize};
use std::str::FromStr;
use uuid::Uuid;

use crate::caller::Caller;
use crate::projects::ErrorResponse;
use crate::AppState;

#[derive(Debug, Deserialize)]
pub struct UploadRequest {
    /// Client-supplied filename (sanitized server-side; display label only).
    pub filename: String,
    #[serde(default)]
    pub media_type: Option<String>,
    /// Base64-encoded exact file bytes (standard alphabet, padded).
    pub content_base64: String,
    /// Optional source-provided event timestamp (RFC3339).
    #[serde(default)]
    pub event_time: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct UploadResponse {
    pub receipt: UploadReceipt,
}

fn map_upload_error(err: UploadError) -> (StatusCode, Json<ErrorResponse>) {
    let status = match &err {
        UploadError::TooLarge | UploadError::ParserLimit { .. } => StatusCode::PAYLOAD_TOO_LARGE,
        UploadError::Empty | UploadError::InvalidEncoding | UploadError::UnsupportedFormat => {
            StatusCode::UNPROCESSABLE_ENTITY
        }
        // Archives, traversal and bombs are refused outright (never extracted).
        UploadError::ArchiveRejected { .. }
        | UploadError::ZipTraversal
        | UploadError::DecompressionExhaustion => StatusCode::UNPROCESSABLE_ENTITY,
    };
    (status, Json(ErrorResponse::new(err.to_string())))
}

fn format_name(format: UploadFormat) -> String {
    serde_json::to_value(format)
        .ok()
        .and_then(|v| v.as_str().map(String::from))
        .unwrap_or_else(|| "unknown".into())
}

/// The body an upload request may carry: the largest document as base64,
/// and room for the JSON around it.
pub fn body_limit() -> usize {
    (crate::chat_attachments::max_upload_bytes() / 3 * 4 + 1024 * 1024)
        .max(crate::UPLOAD_BODY_LIMIT)
}

/// The label a file with no text gets (scans, pictures, recordings).
pub const NO_TEXT: &str = "no text extracted";

/// Read an upload: text, Markdown, HTML, CSV and transcripts with the
/// transcript-aware reader; PDF, Word, PowerPoint, Excel, OpenDocument,
/// images, audio and video with the chat's file reader — the same kinds a
/// chat attachment is read as. What yields no text is kept and labelled
/// [`NO_TEXT`]. Returns the outcome and the format to show.
pub async fn read_upload(
    filename: &str,
    media_type: Option<&str>,
    bytes: &[u8],
) -> Result<(korestra_connectors::upload::UploadOutcome, String), UploadError> {
    if bytes.is_empty() {
        return Err(UploadError::Empty);
    }
    if bytes.len() > crate::chat_attachments::max_upload_bytes() {
        return Err(UploadError::TooLarge);
    }
    let prepared = korestra_attachments::prepare(
        filename,
        media_type,
        bytes,
        &korestra_attachments::Limits::default(),
    );
    use korestra_attachments::Kind;
    // A file only a reader turns into text (an old .doc/.ppt, a HEIC
    // picture; an RTF when a converter is configured) is a document too.
    let reader =
        crate::readers::Reader::for_file(prepared.kind.as_str(), &prepared.format, &prepared.name);
    let needs_reader = match reader {
        Some(crate::readers::Reader::Convert) if prepared.kind == Kind::Text => {
            crate::readers::configured(crate::readers::Reader::Convert).is_some()
        }
        Some(_) => prepared.kind == Kind::Binary,
        None => false,
    };
    if !needs_reader
        && !matches!(
            prepared.kind,
            Kind::Document | Kind::Image | Kind::Audio | Kind::Video
        )
    {
        let outcome = parse_upload(filename, media_type, bytes, &UploadLimits::default())?;
        let format = format_name(outcome.detected_format);
        return Ok((outcome, format));
    }
    let mut text = if needs_reader {
        String::new()
    } else {
        prepared.text.unwrap_or_default()
    };
    let mut uncertain_text = false;
    let mut reason = None;
    if text.trim().is_empty() {
        let outcome = match reader {
            Some(r) => Some(crate::readers::read(r, filename, bytes).await),
            None => None,
        };
        match outcome {
            Some(crate::readers::Outcome::Read { reader, text: read }) => {
                text = format!("[{}]\n{read}", reader.label());
                uncertain_text = reader.uncertain();
                reason = Some(reader.label().to_string());
            }
            other => {
                let why = other
                    .and_then(|o| o.no_text_reason())
                    .or_else(|| prepared.note.clone().filter(|n| !n.trim().is_empty()));
                reason = Some(match why {
                    Some(w) => format!("{NO_TEXT}: {w}"),
                    None => NO_TEXT.to_string(),
                });
            }
        }
    }
    let empty = text.trim().is_empty();
    let outcome = korestra_connectors::upload::UploadOutcome {
        source_label: korestra_connectors::upload::sanitize_source_label(filename),
        declared_media_type: media_type
            .filter(|t| !t.trim().is_empty())
            .map(String::from)
            .or(Some(prepared.media_type.clone())),
        detected_format: UploadFormat::Document,
        raw_sha256: korestra_connectors::upload::UploadOutcome::sha256_of(bytes),
        raw_len: bytes.len(),
        normalized_text: if empty { String::new() } else { text },
        segments: vec![],
        active_content_stripped: false,
        uncertain: empty || uncertain_text,
        uncertainty_reason: reason,
        decoded_encoding: "binary".into(),
        observed_time: chrono::Utc::now(),
        event_time: None,
    };
    let format = if prepared.format.is_empty() {
        prepared.kind.as_str().to_string()
    } else {
        prepared.format
    };
    Ok((outcome, format))
}

/// An upload no text came out of — a picture, a recording, a video, a scan —
/// by the revision it became: its name, declared type and exact bytes, for a
/// model that looks at it. `None` for an upload with
/// text, or one whose bytes are gone.
pub async fn file_without_text(
    pool: &sqlx::PgPool,
    evidence: &korestra_storage::EvidenceStore,
    tenant: Uuid,
    project: Uuid,
    revision: Uuid,
) -> Option<(String, Option<String>, Vec<u8>)> {
    // The revision's record says whether text came out; its version names
    // the exact bytes, which the evidence store keeps by their hash.
    let (version, record_ref, name): (String, Option<String>, Option<String>) = sqlx::query_as(
        "SELECT r.native_version, r.object_ref, r.metadata->>'source_label'
           FROM source_revisions r JOIN sources s
             ON s.tenant_id = r.tenant_id AND s.project_id = r.project_id AND s.id = r.source_id
          WHERE r.tenant_id = $1 AND r.project_id = $2 AND r.id = $3 AND s.provider = 'upload'",
    )
    .bind(tenant)
    .bind(project)
    .bind(revision)
    .fetch_optional(pool)
    .await
    .ok()??;
    let record: serde_json::Value =
        serde_json::from_slice(&evidence.get_by_str(&record_ref?).ok()?).ok()?;
    if record["text"]
        .as_str()
        .is_some_and(|t| !t.trim().is_empty())
    {
        return None;
    }
    let hash = version.strip_prefix("sha256:")?;
    let bytes = evidence
        .get_by_str(&format!(
            "{label}-obj://sha256/{hash}",
            label = korestra_domain::stored::label()
        ))
        .ok()?;
    Some((name.unwrap_or_else(|| "upload".into()), None, bytes))
}

/// Keep `bytes` as an upload of `project`: exact bytes in the evidence
/// store, a receipt, and a revision of the project's upload source.
pub async fn store_upload(
    state: &AppState,
    tenant: korestra_domain::TenantId,
    project_id: ProjectId,
    filename: &str,
    media_type: Option<&str>,
    bytes: &[u8],
    event_time: Option<chrono::DateTime<chrono::Utc>>,
) -> Result<UploadReceipt, (StatusCode, Json<ErrorResponse>)> {
    let (outcome, format) = read_upload(filename, media_type, bytes)
        .await
        .map_err(map_upload_error)?;

    // Exact bytes -> content-addressed evidence store (durable, hash-verified).
    let object_ref = state.evidence.put(bytes).map_err(|e| {
        tracing::error!(error = ?e, "evidence store write failed");
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ErrorResponse::new("internal server error")),
        )
    })?;

    let normalized_sha256 =
        korestra_connectors::upload::UploadOutcome::sha256_of(outcome.normalized_text.as_bytes());
    let receipt = UploadReceipt {
        id: Uuid::new_v4(),
        tenant_id: tenant,
        project_id,
        source_label: outcome.source_label.clone(),
        declared_media_type: outcome.declared_media_type.clone(),
        detected_format: format,
        raw_sha256: outcome.raw_sha256.clone(),
        raw_len: outcome.raw_len,
        object_ref: object_ref.as_str(),
        normalized_sha256,
        normalized_chars: outcome.normalized_text.chars().count(),
        segment_count: outcome.segments.len(),
        active_content_stripped: outcome.active_content_stripped,
        uncertain: outcome.uncertain,
        uncertainty_reason: outcome.uncertainty_reason.clone(),
        decoded_encoding: outcome.decoded_encoding.clone(),
        observed_time: outcome.observed_time,
        event_time: outcome.event_time.or(event_time),
    };
    state.uploads.record(receipt.clone()).await.map_err(|e| {
        tracing::error!(error = %e, "upload receipt store failed");
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ErrorResponse::new("internal server error")),
        )
    })?;

    // An upload is a source like any other: it becomes a revision that
    // distillation reads and an approved claim can cite.
    if let Some(pool) = state.pg.as_ref() {
        materialize(
            pool,
            &state.evidence,
            *tenant.as_uuid(),
            *project_id.as_uuid(),
            &receipt,
            &outcome,
        )
        .await
        .map_err(|e| {
            tracing::error!(error = %e, "upload revision materialization failed");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ErrorResponse::new("internal server error")),
            )
        })?;
    }
    Ok(receipt)
}

/// `POST /api/v1/projects/{id}/uploads`
pub async fn create_upload(
    State(state): State<AppState>,
    caller: Caller,
    Path(id_str): Path<String>,
    Json(req): Json<UploadRequest>,
) -> Result<(StatusCode, Json<UploadResponse>), (StatusCode, Json<ErrorResponse>)> {
    let project_id = ProjectId::from_str(&id_str).map_err(|_| {
        (
            StatusCode::NOT_FOUND,
            Json(ErrorResponse::new("project not found")),
        )
    })?;
    crate::projects::gate(
        &state,
        &caller,
        Some(project_id),
        korestra_domain::authz::Action::ProposeClaim,
    )
    .await?;
    // The project must exist in this tenant before evidence is created.
    let exists = state
        .projects
        .get_project(caller.context.tenant_id, project_id)
        .await
        .map_err(|_| {
            (
                StatusCode::NOT_FOUND,
                Json(ErrorResponse::new("project not found")),
            )
        })?;
    if exists.is_none() {
        return Err((
            StatusCode::NOT_FOUND,
            Json(ErrorResponse::new("project not found")),
        ));
    }

    let bytes = base64::engine::general_purpose::STANDARD
        .decode(req.content_base64.as_bytes())
        .map_err(|_| {
            (
                StatusCode::BAD_REQUEST,
                Json(ErrorResponse::new("content_base64 is not valid base64")),
            )
        })?;

    let event_time = req
        .event_time
        .as_deref()
        .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
        .map(|dt| dt.with_timezone(&chrono::Utc));
    let receipt = store_upload(
        &state,
        caller.context.tenant_id,
        project_id,
        &req.filename,
        req.media_type.as_deref(),
        &bytes,
        event_time,
    )
    .await?;
    Ok((StatusCode::CREATED, Json(UploadResponse { receipt })))
}

// ---------------------------------------------------------------------------
// Uploads as source revisions
// ---------------------------------------------------------------------------

/// The project's `upload` source id: derived from the project, so two
/// concurrent uploads cannot create two of them.
pub fn upload_source_id(project: Uuid) -> Uuid {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(format!("{}-upload-source\x1f", korestra_domain::stored::label()).as_bytes());
    h.update(project.as_bytes());
    let digest = h.finalize();
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    uuid::Builder::from_random_bytes(bytes).into_uuid()
}

/// The stored record distillation reads: the normalized text, and for a
/// transcript its segments with speakers and times.
fn upload_record(
    receipt: &UploadReceipt,
    outcome: &korestra_connectors::upload::UploadOutcome,
) -> serde_json::Value {
    serde_json::json!({
        "kind": "upload",
        "upload_id": receipt.id,
        "source_label": receipt.source_label,
        "detected_format": receipt.detected_format,
        "uncertain": receipt.uncertain,
        "uncertainty_reason": receipt.uncertainty_reason,
        "text": outcome.normalized_text,
        "segments": outcome.segments,
    })
}

/// Record one upload as a revision of the project's `upload` source.
/// Idempotent: a receipt already recorded is left as it is.
pub async fn materialize(
    pool: &sqlx::PgPool,
    evidence: &korestra_storage::EvidenceStore,
    tenant: Uuid,
    project: Uuid,
    receipt: &UploadReceipt,
    outcome: &korestra_connectors::upload::UploadOutcome,
) -> Result<bool, String> {
    let version = format!("sha256:{}", receipt.raw_sha256);
    materialize_as(
        pool,
        evidence,
        (tenant, project),
        receipt,
        outcome,
        &version,
    )
    .await
}

/// [`materialize`] under a given native version: the same file read again
/// into other text is another revision of the same upload, not the same one.
async fn materialize_as(
    pool: &sqlx::PgPool,
    evidence: &korestra_storage::EvidenceStore,
    (tenant, project): (Uuid, Uuid),
    receipt: &UploadReceipt,
    outcome: &korestra_connectors::upload::UploadOutcome,
    native_version: &str,
) -> Result<bool, String> {
    let source = upload_source_id(project);
    sqlx::query(
        r#"
        INSERT INTO sources (tenant_id, project_id, id, provider, name, account, config,
                             visibility, created_at, updated_at)
        VALUES ($1, $2, $3, 'upload', 'Uploaded files', '', '{"kind":"upload"}'::jsonb,
                CASE WHEN EXISTS (SELECT 1 FROM tenants WHERE id = $1 AND mode = 'shared')
                     THEN 'shared' ELSE 'personal' END,
                NOW(), NOW())
        ON CONFLICT (tenant_id, project_id, id) DO NOTHING
        "#,
    )
    .bind(tenant)
    .bind(project)
    .bind(source)
    .execute(pool)
    .await
    .map_err(|e| e.to_string())?;
    let record = upload_record(receipt, outcome);
    let bytes = serde_json::to_vec(&record).map_err(|e| e.to_string())?;
    let object = evidence.put(&bytes).map_err(|e| format!("{e:?}"))?;
    // The label is last so a locator shows the file's name.
    let item_ref = format!("upload\u{1f}{}\u{1f}{}", receipt.id, receipt.source_label);
    let inserted = sqlx::query(
        r#"
        INSERT INTO source_revisions (tenant_id, project_id, source_id, id, native_version,
                                      item_ref, content_hash, event_timestamp,
                                      observed_timestamp, object_ref, metadata, created_at)
        VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, NOW())
        ON CONFLICT (tenant_id, project_id, source_id, item_ref, native_version) DO NOTHING
        "#,
    )
    .bind(tenant)
    .bind(project)
    .bind(source)
    .bind(Uuid::new_v4())
    .bind(native_version)
    .bind(&item_ref)
    .bind(&receipt.normalized_sha256)
    .bind(receipt.event_time)
    .bind(receipt.observed_time)
    .bind(object.as_str())
    .bind(serde_json::json!({"upload_id": receipt.id, "source_label": receipt.source_label}))
    .execute(pool)
    .await
    .map_err(|e| e.to_string())?;
    Ok(inserted.rows_affected() == 1)
}

/// Uploads recorded before they became revisions (or whose revision write
/// failed): re-read the exact stored bytes and record them now. Returns how
/// many were recorded.
pub async fn materialize_pending(
    pool: &sqlx::PgPool,
    evidence: &korestra_storage::EvidenceStore,
    tenant: Uuid,
    project: Uuid,
) -> Result<usize, String> {
    let registry = korestra_storage::uploads::PgUploadRegistry::new(pool.clone());
    let pending: Vec<(Uuid,)> = sqlx::query_as(
        "SELECT u.id FROM upload_receipts u
          WHERE u.tenant_id = $1 AND u.project_id = $2
            AND NOT EXISTS (SELECT 1 FROM source_revisions r
                             WHERE r.tenant_id = u.tenant_id AND r.project_id = u.project_id
                               AND r.metadata->>'upload_id' = u.id::text)",
    )
    .bind(tenant)
    .bind(project)
    .fetch_all(pool)
    .await
    .map_err(|e| e.to_string())?;
    let mut recorded = 0;
    for (id,) in pending {
        use korestra_storage::uploads::UploadRegistry as _;
        let receipt = registry
            .get(
                korestra_domain::TenantId::from_uuid(tenant),
                ProjectId::from_uuid(project),
                id,
            )
            .await
            .map_err(|e| e.to_string())?;
        let Ok(bytes) = evidence.get_by_str(&receipt.object_ref) else {
            continue;
        };
        let Ok((outcome, _)) = read_upload(
            &receipt.source_label,
            receipt.declared_media_type.as_deref(),
            &bytes,
        )
        .await
        else {
            continue;
        };
        if materialize(pool, evidence, tenant, project, &receipt, &outcome).await? {
            recorded += 1;
        }
    }
    Ok(recorded)
}

#[derive(Debug, Deserialize)]
pub struct FromChat {
    /// A file the caller attached in a chat of this project.
    #[serde(default)]
    pub attachment_id: Option<Uuid>,
    /// A file a chat of the caller's wrote: its chat and its id.
    #[serde(default)]
    pub session_id: Option<Uuid>,
    #[serde(default)]
    pub file_id: Option<Uuid>,
}

/// `POST /api/v1/projects/{id}/uploads/from-chat` — keep a chat file as a
/// project upload: a file the caller
/// attached (`attachment_id`), or one the caller's chat wrote
/// (`session_id` + `file_id`). Only the chat's person may; the upload is the
/// project's from then on, whatever happens to the chat.
pub async fn create_from_chat(
    State(state): State<AppState>,
    caller: Caller,
    Path(id_str): Path<String>,
    Json(req): Json<FromChat>,
) -> Result<(StatusCode, Json<UploadResponse>), (StatusCode, Json<ErrorResponse>)> {
    let not_found = || {
        (
            StatusCode::NOT_FOUND,
            Json(ErrorResponse::new("file not found")),
        )
    };
    let project_id = ProjectId::from_str(&id_str).map_err(|_| {
        (
            StatusCode::NOT_FOUND,
            Json(ErrorResponse::new("project not found")),
        )
    })?;
    crate::projects::gate(
        &state,
        &caller,
        Some(project_id),
        korestra_domain::authz::Action::ProposeClaim,
    )
    .await?;
    let Some(pool) = state.pg.clone() else {
        return Err((
            StatusCode::SERVICE_UNAVAILABLE,
            Json(ErrorResponse::new("chat files need the ledger")),
        ));
    };
    let store = korestra_storage::chat::ChatStore::new(pool);
    let failed = |e: korestra_storage::chat::ChatStoreError| {
        tracing::error!(error = %e, "upload from chat failed");
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ErrorResponse::new("internal server error")),
        )
    };
    let (name, media_type, bytes) = match (req.attachment_id, req.session_id, req.file_id) {
        (Some(id), None, None) => {
            let a = store
                .attachment(caller.context, project_id, id)
                .await
                .map_err(failed)?
                .ok_or_else(not_found)?;
            (a.meta.name, a.meta.media_type, a.content)
        }
        (None, Some(session), Some(file)) => store
            .file(caller.context, project_id, session, file)
            .await
            .map_err(failed)?
            .ok_or_else(not_found)?,
        _ => {
            return Err((
                StatusCode::BAD_REQUEST,
                Json(ErrorResponse::new(
                    "name an attachment_id, or a session_id and a file_id",
                )),
            ))
        }
    };
    let receipt = store_upload(
        &state,
        caller.context.tenant_id,
        project_id,
        &name,
        Some(media_type.as_str()),
        &bytes,
        None,
    )
    .await?;
    Ok((StatusCode::CREATED, Json(UploadResponse { receipt })))
}

/// `POST /api/v1/projects/{id}/uploads/{upload_id}/read-again` — an upload
/// kept with no text (a scan or a recording stored before a reader was
/// configured) is read again from its exact stored bytes with the readers
/// configured now. Text → the
/// receipt says how it was read and the text is a new revision of the same
/// upload, so the agent reads it as changed. Still no text → `422
/// still_no_text` saying why, nothing changed. An upload with text → `409
/// has_text`. Only on request: nothing re-reads uploads by itself.
pub async fn read_again(
    State(state): State<AppState>,
    caller: Caller,
    Path((id_str, upload_id_str)): Path<(String, String)>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<ErrorResponse>)> {
    let not_found = |what: &str| {
        (
            StatusCode::NOT_FOUND,
            Json(ErrorResponse::new(format!("{what} not found"))),
        )
    };
    let internal = |e: String| {
        tracing::error!(error = %e, "upload read-again failed");
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ErrorResponse::new("internal server error")),
        )
    };
    let project_id = ProjectId::from_str(&id_str).map_err(|_| not_found("project"))?;
    crate::projects::gate(
        &state,
        &caller,
        Some(project_id),
        korestra_domain::authz::Action::ProposeClaim,
    )
    .await?;
    let upload_id = Uuid::from_str(&upload_id_str).map_err(|_| not_found("upload"))?;
    let pool = state.pg.clone().ok_or_else(|| {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(ErrorResponse::new("ledger_unavailable")),
        )
    })?;
    let receipt = state
        .uploads
        .get(caller.context.tenant_id, project_id, upload_id)
        .await
        .map_err(|e| match e {
            UploadStoreError::NotFound => not_found("upload"),
            other => internal(other.to_string()),
        })?;
    let no_text = receipt.normalized_chars == 0
        || receipt
            .uncertainty_reason
            .as_deref()
            .is_some_and(|r| r.starts_with(NO_TEXT));
    if !no_text {
        return Err((
            StatusCode::CONFLICT,
            Json(ErrorResponse::with_detail(
                "has_text",
                "this upload already has text; only an upload kept with no text is read again",
            )),
        ));
    }
    let bytes = state
        .evidence
        .get_by_str(&receipt.object_ref)
        .map_err(|e| internal(format!("evidence read failed: {e:?}")))?;
    if korestra_connectors::upload::UploadOutcome::sha256_of(&bytes) != receipt.raw_sha256 {
        return Err(internal("stored evidence hash mismatch".into()));
    }
    let (outcome, format) = read_upload(
        &receipt.source_label,
        receipt.declared_media_type.as_deref(),
        &bytes,
    )
    .await
    .map_err(map_upload_error)?;
    if outcome.normalized_text.trim().is_empty() {
        return Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(ErrorResponse::with_detail(
                "still_no_text",
                outcome
                    .uncertainty_reason
                    .unwrap_or_else(|| NO_TEXT.to_string()),
            )),
        ));
    }
    let normalized_sha256 =
        korestra_connectors::upload::UploadOutcome::sha256_of(outcome.normalized_text.as_bytes());
    let receipt = UploadReceipt {
        detected_format: format,
        normalized_sha256: normalized_sha256.clone(),
        normalized_chars: outcome.normalized_text.chars().count(),
        segment_count: outcome.segments.len(),
        uncertain: outcome.uncertain,
        uncertainty_reason: outcome.uncertainty_reason.clone(),
        decoded_encoding: outcome.decoded_encoding.clone(),
        ..receipt
    };
    // The exact bytes, their hash and the evidence object stay as uploaded;
    // only what was read out of them changes.
    state
        .uploads
        .read_again(&receipt)
        .await
        .map_err(|e| internal(e.to_string()))?;
    let recorded = materialize_as(
        &pool,
        &state.evidence,
        (*caller.context.tenant_id.as_uuid(), *project_id.as_uuid()),
        &receipt,
        &outcome,
        &format!("sha256:{}+text:{normalized_sha256}", receipt.raw_sha256),
    )
    .await
    .map_err(internal)?;
    Ok(Json(serde_json::json!({
        "receipt": receipt,
        "revision_recorded": recorded,
    })))
}

/// `GET /api/v1/projects/{id}/uploads`
pub async fn list_uploads(
    State(state): State<AppState>,
    caller: Caller,
    Path(id_str): Path<String>,
) -> Result<Json<Vec<UploadReceipt>>, (StatusCode, Json<ErrorResponse>)> {
    let project_id = ProjectId::from_str(&id_str).map_err(|_| {
        (
            StatusCode::NOT_FOUND,
            Json(ErrorResponse::new("project not found")),
        )
    })?;
    crate::projects::gate(
        &state,
        &caller,
        Some(project_id),
        korestra_domain::authz::Action::ReadContent,
    )
    .await?;
    let list = state
        .uploads
        .list(caller.context.tenant_id, project_id)
        .await
        .map_err(|e| {
            tracing::error!(error = %e, "list uploads failed");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ErrorResponse::new("internal server error")),
            )
        })?;
    Ok(Json(list))
}

/// `GET /api/v1/projects/{id}/uploads/{upload_id}/content`
///
/// Returns the EXACT uploaded bytes, base64-encoded, after re-verifying the
/// content hash at read time. Retrieval proves round-trip provenance.
pub async fn get_upload_content(
    State(state): State<AppState>,
    caller: Caller,
    Path((id_str, upload_id_str)): Path<(String, String)>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<ErrorResponse>)> {
    let project_id = ProjectId::from_str(&id_str).map_err(|_| {
        (
            StatusCode::NOT_FOUND,
            Json(ErrorResponse::new("project not found")),
        )
    })?;
    crate::projects::gate(
        &state,
        &caller,
        Some(project_id),
        korestra_domain::authz::Action::ReadContent,
    )
    .await?;
    let upload_id = Uuid::from_str(&upload_id_str).map_err(|_| {
        (
            StatusCode::NOT_FOUND,
            Json(ErrorResponse::new("upload not found")),
        )
    })?;
    let receipt = state
        .uploads
        .get(caller.context.tenant_id, project_id, upload_id)
        .await
        .map_err(|e| match e {
            UploadStoreError::NotFound => (
                StatusCode::NOT_FOUND,
                Json(ErrorResponse::new("upload not found")),
            ),
            other => {
                tracing::error!(error = %other, "get upload receipt failed");
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(ErrorResponse::new("internal server error")),
                )
            }
        })?;

    let bytes = state
        .evidence
        .get_by_str(&receipt.object_ref)
        .map_err(|e| {
            tracing::error!(error = ?e, "evidence read failed");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ErrorResponse::new("internal server error")),
            )
        })?;
    // Defense in depth: the stored hash must still match.
    if korestra_connectors::upload::UploadOutcome::sha256_of(&bytes) != receipt.raw_sha256 {
        return Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ErrorResponse::new("stored evidence hash mismatch")),
        ));
    }
    Ok(Json(serde_json::json!({
        "upload_id": receipt.id,
        "source_label": receipt.source_label,
        "raw_sha256": receipt.raw_sha256,
        "raw_len": receipt.raw_len,
        "content_base64": base64::engine::general_purpose::STANDARD.encode(&bytes),
    })))
}
