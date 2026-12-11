// SPDX-License-Identifier: Apache-2.0
//! Generated OpenAPI 3.1 contract for the HTTP API (`utoipa`).
//!
//! This module is the single source of truth for the core HTTP schema shared
//! between the Rust server and the web frontend (`apps/web/src/openapi.json`
//! and `apps/web/src/api.generated.ts`).

use std::collections::BTreeMap;

use axum::http::header::CONTENT_TYPE;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use serde::{Deserialize, Serialize};
use utoipa::{OpenApi, ToSchema};

use crate::caller::Caller;

/// Standard JSON error body returned on HTTP 4xx/5xx responses.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ApiErrorBody {
    pub error: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub detail: Option<String>,
}

/// Canonical project lifecycle state from the SQL ledger.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ProjectLifecycleState {
    Active,
    Archived,
    Deleted,
}

/// Supported external source link providers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum LinkProvider {
    Github,
    Jira,
    Confluence,
    Slack,
    GoogleDrive,
    GoogleChat,
}

/// Effective caller access flags on a project.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ProjectAccess {
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub role: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub review: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub manage: Option<bool>,
}

/// External source link attached to a project (`/api/v1/projects/{id}/links`).
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ProjectLink {
    pub id: String,
    pub url: String,
    pub provider: LinkProvider,
    pub container: String,
    pub kind: String,
    #[schema(required = true)]
    pub page_id: Option<String>,
    pub label: String,
    pub created_at: String,
}

/// Project record returned by `/api/v1/project` and `/api/v1/projects/{id}`.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct Project {
    pub tenant_id: String,
    pub id: String,
    pub name: String,
    pub slug: String,
    /// What the project is about; agents read it first.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub description: Option<String>,
    /// Dedicated folder for the project (`PROJECT.md`, `MEMORY.md`).
    pub local_path: String,
    pub archived: bool,
    /// Canonical lifecycle state from the SQL ledger, when configured.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub lifecycle: Option<ProjectLifecycleState>,
    pub settings_version: u32,
    pub created_at: String,
    pub updated_at: String,
    /// Where the project's knowledge lives (`/api/v1/projects/{id}/links`).
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub links: Option<Vec<ProjectLink>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub search_mode: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub access: Option<ProjectAccess>,
}

/// Core project identity section of [`ProjectManifest`].
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ManifestProject {
    pub id: String,
    pub slug: String,
    pub name: String,
    pub local_path: String,
    pub owners: Vec<String>,
    pub reviewers: Vec<String>,
}

/// One component entry inside [`ProjectManifest`].
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ManifestComponent {
    pub id: String,
    pub slug: String,
    pub name: String,
    #[schema(required = true)]
    pub relative_path: Option<String>,
}

/// Sync policy section inside [`ProjectManifest`].
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ManifestSync {
    pub interval_hours: u32,
    pub catch_up_on_start: bool,
    pub timezone: String,
}

/// Settings snapshot inside [`ProjectManifest`].
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ManifestSettings {
    pub settings_version: u32,
    pub inclusion_patterns: Vec<String>,
    pub exclusion_patterns: Vec<String>,
    pub archived: bool,
}

/// Machine-readable project manifest (`/api/v1/projects/{id}/manifest`).
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ProjectManifest {
    pub manifest_version: String,
    pub tenant_id: String,
    pub project: ManifestProject,
    pub components: Vec<ManifestComponent>,
    pub sync: ManifestSync,
    pub authority: BTreeMap<String, String>,
    pub settings: ManifestSettings,
}

/// Provenance receipt returned for an uploaded document (`/api/v1/projects/{id}/uploads`).
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct UploadReceipt {
    pub id: String,
    pub tenant_id: String,
    pub project_id: String,
    pub source_label: String,
    #[schema(required = true)]
    pub declared_media_type: Option<String>,
    pub detected_format: String,
    pub raw_sha256: String,
    pub raw_len: usize,
    pub object_ref: String,
    pub normalized_sha256: String,
    pub normalized_chars: usize,
    pub segment_count: usize,
    pub active_content_stripped: bool,
    pub uncertain: bool,
    #[schema(required = true)]
    pub uncertainty_reason: Option<String>,
    pub decoded_encoding: String,
    pub observed_time: String,
    #[schema(required = true)]
    pub event_time: Option<String>,
}

/// Lifecycle response for archive / unarchive transitions.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct LifecycleResponse {
    pub lifecycle: ProjectLifecycleState,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub collection_stopped: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub collection_resumed: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub note: Option<String>,
}

/// Server-computed invalidation counts returned on project deletion.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct DeleteInvalidated {
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub schedules_disabled: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub jobs_cancelled: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub projections_dropped: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub claims_suppressed: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub note: Option<String>,
}

/// Response returned when a project is deleted (`DELETE /api/v1/projects/{id}`).
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct DeleteResponse {
    pub lifecycle: ProjectLifecycleState,
    pub invalidated: DeleteInvalidated,
    pub evidence_retained: bool,
}

/// One backup archive summary entry in [`MaintenanceStatus`].
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct BackupSummary {
    pub name: String,
    pub readable: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub created_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub schema_version: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub tables: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub evidence_objects: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub evidence_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub problem: Option<String>,
}

/// OS service-manager status in [`MaintenanceStatus`].
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct MaintenanceServiceStatus {
    pub manager: String,
    pub installed: bool,
    #[schema(required = true)]
    pub unit_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub install_command: Option<String>,
}

/// Recovery readiness as seen by the server (`GET /api/v1/maintenance/status`).
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct MaintenanceStatus {
    pub ledger_configured: bool,
    pub schema_version: u32,
    pub supported_schema_version: u32,
    pub upgrade_needed: bool,
    #[schema(required = true)]
    pub data_dir: Option<String>,
    #[schema(required = true)]
    pub backup_root: Option<String>,
    pub backups: Vec<BackupSummary>,
    pub service: MaintenanceServiceStatus,
    pub restore_note: String,
}

/// Result of a read-only backup verification (`POST /api/v1/maintenance/backups/verify`).
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct BackupVerification {
    pub verified: bool,
    pub archive: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub schema_version: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub tables: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub evidence_objects: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub suppression_tables_present: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub problem: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub note: Option<String>,
}

/// Server-computed export audience preview (`POST /api/v1/projects/{id}/exports/preview`).
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ExportPreview {
    pub refused: bool,
    pub audience: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub lifecycle: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub included_count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub excluded_count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub contents: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub note: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub refusal_reason: Option<String>,
}

/// Relevance verdict on a discovered item.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum DiscoveryVerdict {
    Relevant,
    NotRelevant,
}

/// Search profile stored for discovery.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct DiscoveryProfile {
    pub names: Vec<String>,
    pub topics: Vec<String>,
    pub decided_by: String,
    pub note: String,
    pub updated_at: String,
}

/// Per-connector discovery run status.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct DiscoveryToolStatus {
    pub provider: String,
    #[schema(required = true)]
    pub at: Option<String>,
    #[schema(required = true)]
    pub skipped: Option<String>,
    #[schema(required = true)]
    pub error: Option<String>,
    pub found: usize,
    pub stored: usize,
    pub in_links: usize,
}

/// Per-link relevance counts in [`DiscoveryView`].
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct DiscoveryLink {
    pub id: String,
    pub url: String,
    pub provider: String,
    pub container: String,
    pub kind: String,
    pub label: String,
    pub about_project: usize,
    pub set_aside: usize,
}

/// One discovered item in [`DiscoveryView`].
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct DiscoveryFoundItem {
    pub provider: String,
    pub container: String,
    pub id: String,
    pub title: String,
    #[schema(required = true)]
    pub url: Option<String>,
    #[schema(required = true)]
    pub term: Option<String>,
    pub in_link: bool,
    pub found_at: String,
    #[schema(required = true)]
    pub verdict: Option<DiscoveryVerdict>,
    #[schema(required = true)]
    pub reason: Option<String>,
}

/// Discovery state for a project (`GET /api/v1/projects/{id}/discovery`).
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct DiscoveryView {
    #[schema(required = true)]
    pub profile: Option<DiscoveryProfile>,
    pub wide: bool,
    pub shared_mode: bool,
    pub tools: Vec<DiscoveryToolStatus>,
    pub links: Vec<DiscoveryLink>,
    pub found: Vec<DiscoveryFoundItem>,
    pub found_total: usize,
}

/// Body for `POST /api/v1/projects/{id}/chats` and `.../messages`.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ChatSendRequest {
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub effort: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub include_sources: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub include_pending: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub attachments: Option<Vec<String>>,
}

/// Body for `PUT /api/v1/projects/{id}/chats/{session_id}`.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ChatRenameRequest {
    pub title: String,
}

/// Body for `POST /api/v1/projects/{id}/chats/{session_id}/compact`.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ChatCompactRequest {
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub focus: Option<String>,
}

/// Body for `POST /api/v1/projects/{id}/references/search`.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ReferenceSearchRequest {
    pub query: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub limit: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub provider: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub entry_kind: Option<String>,
}

/// Body for `PUT /api/v1/projects/{id}/agent/instructions`.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct AgentInstructionsRequest {
    pub instructions: String,
}

/// Body for `PATCH /api/v1/projects/{id}/feedback/{feedback_id}`.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct FeedbackDecisionRequest {
    pub status: String,
}

/// Health response (`GET /healthz`).
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct HealthResponse {
    pub status: String,
}

// ---------------------------------------------------------------------------
// Path specifications (for OpenAPI documentation & client generation)
// ---------------------------------------------------------------------------

#[utoipa::path(
    get,
    path = "/healthz",
    tag = "health",
    responses((status = 200, description = "Service liveness", body = HealthResponse))
)]
#[allow(dead_code)]
fn op_healthz() {}

#[utoipa::path(
    get,
    path = "/api/v1/project",
    tag = "projects",
    responses(
        (status = 200, description = "Active project", body = Project),
        (status = 404, description = "No project configured", body = ApiErrorBody)
    )
)]
#[allow(dead_code)]
fn op_get_the_project() {}

#[utoipa::path(
    get,
    path = "/api/v1/projects/{id}",
    tag = "projects",
    params(("id" = String, Path, description = "Project UUID")),
    responses(
        (status = 200, description = "Project record", body = Project),
        (status = 404, description = "Project not found", body = ApiErrorBody)
    )
)]
#[allow(dead_code)]
fn op_get_project() {}

#[utoipa::path(
    delete,
    path = "/api/v1/projects/{id}",
    tag = "projects",
    params(("id" = String, Path, description = "Project UUID")),
    responses(
        (status = 200, description = "Project deleted and tombstoned", body = DeleteResponse),
        (status = 404, description = "Project not found", body = ApiErrorBody)
    )
)]
#[allow(dead_code)]
fn op_delete_project() {}

#[utoipa::path(
    post,
    path = "/api/v1/projects/{id}/archive",
    tag = "projects",
    params(("id" = String, Path, description = "Project UUID")),
    responses((status = 200, description = "Project archived", body = LifecycleResponse))
)]
#[allow(dead_code)]
fn op_archive_project() {}

#[utoipa::path(
    post,
    path = "/api/v1/projects/{id}/unarchive",
    tag = "projects",
    params(("id" = String, Path, description = "Project UUID")),
    responses((status = 200, description = "Project unarchived", body = LifecycleResponse))
)]
#[allow(dead_code)]
fn op_unarchive_project() {}

#[utoipa::path(
    get,
    path = "/api/v1/projects/{id}/manifest",
    tag = "projects",
    params(("id" = String, Path, description = "Project UUID")),
    responses((status = 200, description = "Project manifest", body = ProjectManifest))
)]
#[allow(dead_code)]
fn op_get_manifest() {}

#[utoipa::path(
    post,
    path = "/api/v1/projects/{id}/exports/preview",
    tag = "projects",
    params(("id" = String, Path, description = "Project UUID")),
    responses((status = 200, description = "Export audience preview", body = ExportPreview))
)]
#[allow(dead_code)]
fn op_export_preview() {}

#[utoipa::path(
    get,
    path = "/api/v1/projects/{id}/uploads",
    tag = "sources",
    params(("id" = String, Path, description = "Project UUID")),
    responses((status = 200, description = "Uploaded document receipts", body = Vec<UploadReceipt>))
)]
#[allow(dead_code)]
fn op_list_uploads() {}

#[utoipa::path(
    get,
    path = "/api/v1/projects/{id}/discovery",
    tag = "sources",
    params(("id" = String, Path, description = "Project UUID")),
    responses((status = 200, description = "Project discovery view", body = DiscoveryView))
)]
#[allow(dead_code)]
fn op_get_discovery() {}

#[utoipa::path(
    post,
    path = "/api/v1/projects/{id}/chats",
    tag = "chat",
    params(("id" = String, Path, description = "Project UUID")),
    request_body = ChatSendRequest,
    responses(
        (status = 202, description = "Chat session created and turn started"),
        (status = 400, description = "Invalid chat request", body = ApiErrorBody)
    )
)]
#[allow(dead_code)]
fn op_create_chat() {}

#[utoipa::path(
    put,
    path = "/api/v1/projects/{id}/chats/{session_id}",
    tag = "chat",
    params(
        ("id" = String, Path, description = "Project UUID"),
        ("session_id" = String, Path, description = "Chat session UUID")
    ),
    request_body = ChatRenameRequest,
    responses((status = 200, description = "Chat renamed"))
)]
#[allow(dead_code)]
fn op_rename_chat() {}

#[utoipa::path(
    post,
    path = "/api/v1/projects/{id}/chats/{session_id}/compact",
    tag = "chat",
    params(
        ("id" = String, Path, description = "Project UUID"),
        ("session_id" = String, Path, description = "Chat session UUID")
    ),
    request_body = ChatCompactRequest,
    responses((status = 202, description = "Compaction started"))
)]
#[allow(dead_code)]
fn op_compact_chat() {}

#[utoipa::path(
    post,
    path = "/api/v1/projects/{id}/references/search",
    tag = "search",
    params(("id" = String, Path, description = "Project UUID")),
    request_body = ReferenceSearchRequest,
    responses((status = 200, description = "Hybrid reference search results"))
)]
#[allow(dead_code)]
fn op_search_references() {}

#[utoipa::path(
    put,
    path = "/api/v1/projects/{id}/agent/instructions",
    tag = "agent",
    params(("id" = String, Path, description = "Project UUID")),
    request_body = AgentInstructionsRequest,
    responses((status = 200, description = "Project agent instructions updated"))
)]
#[allow(dead_code)]
fn op_put_agent_instructions() {}

#[utoipa::path(
    patch,
    path = "/api/v1/projects/{id}/feedback/{feedback_id}",
    tag = "agent",
    params(
        ("id" = String, Path, description = "Project UUID"),
        ("feedback_id" = String, Path, description = "Feedback UUID")
    ),
    request_body = FeedbackDecisionRequest,
    responses((status = 200, description = "Feedback status updated"))
)]
#[allow(dead_code)]
fn op_decide_feedback() {}

#[utoipa::path(
    get,
    path = "/api/v1/maintenance/status",
    tag = "maintenance",
    responses((status = 200, description = "Maintenance and backup readiness", body = MaintenanceStatus))
)]
#[allow(dead_code)]
fn op_maintenance_status() {}

#[utoipa::path(
    post,
    path = "/api/v1/maintenance/backups/verify",
    tag = "maintenance",
    responses((status = 200, description = "Read-only backup verification result", body = BackupVerification))
)]
#[allow(dead_code)]
fn op_verify_backup() {}

/// Root OpenAPI 3.1 document for the HTTP API.
#[derive(OpenApi)]
#[openapi(
    info(
        title = "API",
        version = "0.1.0",
        description = "HTTP API specification for project memory, sources, chat, agents, and maintenance."
    ),
    paths(
        op_healthz,
        op_get_the_project,
        op_get_project,
        op_delete_project,
        op_archive_project,
        op_unarchive_project,
        op_get_manifest,
        op_export_preview,
        op_list_uploads,
        op_get_discovery,
        op_create_chat,
        op_rename_chat,
        op_compact_chat,
        op_search_references,
        op_put_agent_instructions,
        op_decide_feedback,
        op_maintenance_status,
        op_verify_backup,
    ),
    components(schemas(
        ApiErrorBody,
        ProjectLifecycleState,
        LinkProvider,
        ProjectAccess,
        ProjectLink,
        Project,
        ManifestProject,
        ManifestComponent,
        ManifestSync,
        ManifestSettings,
        ProjectManifest,
        UploadReceipt,
        LifecycleResponse,
        DeleteInvalidated,
        DeleteResponse,
        BackupSummary,
        MaintenanceServiceStatus,
        MaintenanceStatus,
        BackupVerification,
        ExportPreview,
        DiscoveryVerdict,
        DiscoveryProfile,
        DiscoveryToolStatus,
        DiscoveryLink,
        DiscoveryFoundItem,
        DiscoveryView,
        ChatSendRequest,
        ChatRenameRequest,
        ChatCompactRequest,
        ReferenceSearchRequest,
        AgentInstructionsRequest,
        FeedbackDecisionRequest,
        HealthResponse,
    ))
)]
pub struct ApiDoc;

/// Render the canonical pretty-printed OpenAPI 3.1 JSON document.
pub fn openapi_json() -> String {
    let mut doc = ApiDoc::openapi();
    doc.info.title = format!("{} API", korestra_domain::PRODUCT);
    let mut out = serde_json::to_string_pretty(&doc).unwrap_or_else(|_| "{}".into());
    out.push('\n');
    out
}

/// `GET /api/v1/openapi.json` — serve the generated OpenAPI 3.1 specification.
pub async fn serve_openapi(_caller: Caller) -> impl IntoResponse {
    (
        StatusCode::OK,
        [(CONTENT_TYPE, "application/json")],
        openapi_json(),
    )
}
