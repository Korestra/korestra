// SPDX-License-Identifier: Apache-2.0
// GENERATED FROM src/openapi.json (Rust utoipa ApiDoc). Do not edit by hand.
// Regenerate with: KORESTRA_UPDATE_OPENAPI=1 cargo test -p korestra-api --test openapi_contract_test && npm run gen:api-types

/** Body for `PUT /api/v1/projects/{id}/agent/instructions`. */
export interface AgentInstructionsRequest {
  instructions: string
}

/** Standard JSON error body returned on HTTP 4xx/5xx responses. */
export interface ApiErrorBody {
  detail?: string
  error: string
}

/** One backup archive summary entry in [`MaintenanceStatus`]. */
export interface BackupSummary {
  created_at?: string
  evidence_bytes?: number
  evidence_objects?: number
  name: string
  problem?: string
  readable: boolean
  schema_version?: number
  tables?: number
}

/** Result of a read-only backup verification (`POST /api/v1/maintenance/backups/verify`). */
export interface BackupVerification {
  archive: string
  evidence_objects?: number
  note?: string
  problem?: string
  schema_version?: number
  suppression_tables_present?: boolean
  tables?: string[]
  verified: boolean
}

/** Body for `POST /api/v1/projects/{id}/chats/{session_id}/compact`. */
export interface ChatCompactRequest {
  focus?: string
}

/** Body for `PUT /api/v1/projects/{id}/chats/{session_id}`. */
export interface ChatRenameRequest {
  title: string
}

/** Body for `POST /api/v1/projects/{id}/chats` and `.../messages`. */
export interface ChatSendRequest {
  attachments?: string[]
  effort?: string
  include_pending?: boolean
  include_sources?: boolean
  message: string
  model?: string
}

/** Server-computed invalidation counts returned on project deletion. */
export interface DeleteInvalidated {
  claims_suppressed?: number
  jobs_cancelled?: number
  note?: string
  projections_dropped?: number
  schedules_disabled?: number
}

/** Response returned when a project is deleted (`DELETE /api/v1/projects/{id}`). */
export interface DeleteResponse {
  evidence_retained: boolean
  invalidated: DeleteInvalidated
  lifecycle: ProjectLifecycleState
}

/** One discovered item in [`DiscoveryView`]. */
export interface DiscoveryFoundItem {
  container: string
  found_at: string
  id: string
  in_link: boolean
  provider: string
  reason: string | null
  term: string | null
  title: string
  url: string | null
  verdict: null | DiscoveryVerdict
}

/** Per-link relevance counts in [`DiscoveryView`]. */
export interface DiscoveryLink {
  about_project: number
  container: string
  id: string
  kind: string
  label: string
  provider: string
  set_aside: number
  url: string
}

/** Search profile stored for discovery. */
export interface DiscoveryProfile {
  decided_by: string
  names: string[]
  note: string
  topics: string[]
  updated_at: string
}

/** Per-connector discovery run status. */
export interface DiscoveryToolStatus {
  at: string | null
  error: string | null
  found: number
  in_links: number
  provider: string
  skipped: string | null
  stored: number
}

/** Relevance verdict on a discovered item. */
export type DiscoveryVerdict = "relevant" | "not_relevant"

/** Discovery state for a project (`GET /api/v1/projects/{id}/discovery`). */
export interface DiscoveryView {
  found: DiscoveryFoundItem[]
  found_total: number
  links: DiscoveryLink[]
  profile: null | DiscoveryProfile
  shared_mode: boolean
  tools: DiscoveryToolStatus[]
  wide: boolean
}

/** Server-computed export audience preview (`POST /api/v1/projects/{id}/exports/preview`). */
export interface ExportPreview {
  audience: string
  contents?: string
  excluded_count?: number
  included_count?: number
  lifecycle?: string
  note?: string
  refusal_reason?: string
  refused: boolean
}

/** Body for `PATCH /api/v1/projects/{id}/feedback/{feedback_id}`. */
export interface FeedbackDecisionRequest {
  status: string
}

/** Health response (`GET /healthz`). */
export interface HealthResponse {
  status: string
}

/** Lifecycle response for archive / unarchive transitions. */
export interface LifecycleResponse {
  collection_resumed?: boolean
  collection_stopped?: boolean
  lifecycle: ProjectLifecycleState
  note?: string
}

/** Supported external source link providers. */
export type LinkProvider = "github" | "jira" | "confluence" | "slack" | "google_drive" | "google_chat"

/** OS service-manager status in [`MaintenanceStatus`]. */
export interface MaintenanceServiceStatus {
  install_command?: string
  installed: boolean
  manager: string
  unit_path: string | null
}

/** Recovery readiness as seen by the server (`GET /api/v1/maintenance/status`). */
export interface MaintenanceStatus {
  backup_root: string | null
  backups: BackupSummary[]
  data_dir: string | null
  ledger_configured: boolean
  restore_note: string
  schema_version: number
  service: MaintenanceServiceStatus
  supported_schema_version: number
  upgrade_needed: boolean
}

/** One component entry inside [`ProjectManifest`]. */
export interface ManifestComponent {
  id: string
  name: string
  relative_path: string | null
  slug: string
}

/** Core project identity section of [`ProjectManifest`]. */
export interface ManifestProject {
  id: string
  local_path: string
  name: string
  owners: string[]
  reviewers: string[]
  slug: string
}

/** Settings snapshot inside [`ProjectManifest`]. */
export interface ManifestSettings {
  archived: boolean
  exclusion_patterns: string[]
  inclusion_patterns: string[]
  settings_version: number
}

/** Sync policy section inside [`ProjectManifest`]. */
export interface ManifestSync {
  catch_up_on_start: boolean
  interval_hours: number
  timezone: string
}

/** Project record returned by `/api/v1/project` and `/api/v1/projects/{id}`. */
export interface Project {
  access?: ProjectAccess
  archived: boolean
  created_at: string
  /** What the project is about; agents read it first. */
  description?: string
  id: string
  /** Canonical lifecycle state from the SQL ledger, when configured. */
  lifecycle?: ProjectLifecycleState
  /** Where the project's knowledge lives (`/api/v1/projects/{id}/links`). */
  links?: ProjectLink[]
  /** Dedicated folder for the project (`PROJECT.md`, `MEMORY.md`). */
  local_path: string
  name: string
  search_mode?: string
  settings_version: number
  slug: string
  tenant_id: string
  updated_at: string
}

/** Effective caller access flags on a project. */
export interface ProjectAccess {
  manage?: boolean
  review?: boolean
  role?: string
  [key: string]: unknown
}

/** Canonical project lifecycle state from the SQL ledger. */
export type ProjectLifecycleState = "active" | "archived" | "deleted"

/** External source link attached to a project (`/api/v1/projects/{id}/links`). */
export interface ProjectLink {
  container: string
  created_at: string
  id: string
  kind: string
  label: string
  page_id: string | null
  provider: LinkProvider
  url: string
}

/** Machine-readable project manifest (`/api/v1/projects/{id}/manifest`). */
export interface ProjectManifest {
  authority: Record<string, string>
  components: ManifestComponent[]
  manifest_version: string
  project: ManifestProject
  settings: ManifestSettings
  sync: ManifestSync
  tenant_id: string
}

/** Body for `POST /api/v1/projects/{id}/references/search`. */
export interface ReferenceSearchRequest {
  entry_kind?: string
  limit?: number
  provider?: string
  query: string
}

/** Provenance receipt returned for an uploaded document (`/api/v1/projects/{id}/uploads`). */
export interface UploadReceipt {
  active_content_stripped: boolean
  declared_media_type: string | null
  decoded_encoding: string
  detected_format: string
  event_time: string | null
  id: string
  normalized_chars: number
  normalized_sha256: string
  object_ref: string
  observed_time: string
  project_id: string
  raw_len: number
  raw_sha256: string
  segment_count: number
  source_label: string
  tenant_id: string
  uncertain: boolean
  uncertainty_reason: string | null
}
