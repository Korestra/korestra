// SPDX-License-Identifier: Apache-2.0
export interface Project {
  tenant_id: string
  id: string
  name: string
  slug: string
  /** What the project is about; agents read it first. */
  description?: string
  /** Korestra's own folder for the project (PROJECT.md, MEMORY.md). */
  local_path: string
  archived: boolean
  /**
   * Canonical lifecycle state from the SQL ledger, when one is configured.
   * `archived` is a V1 registry preference and a DELETED project does not
   * necessarily carry it, so this — not the flag — is what the UI shows.
   * Absent only for a server without a ledger, where `deleted` cannot exist.
   */
  lifecycle?: 'active' | 'archived' | 'deleted'
  settings_version: number
  created_at: string
  updated_at: string
  /** Where the project's knowledge lives (`/api/v1/projects/{id}/links`). */
  links?: ProjectLink[]
  search_mode?: string
  access?: {
    role?: string | null
    review?: boolean
    manage?: boolean
    [key: string]: unknown
  }
}

export interface ProjectLink {
  id: string
  url: string
  provider: 'github' | 'jira' | 'confluence' | 'slack' | 'google_drive' | 'google_chat'
  container: string
  kind: string
  page_id: string | null
  label: string
  created_at: string
}

export interface ProjectManifest {
  manifest_version: string
  tenant_id: string
  project: {
    id: string
    slug: string
    name: string
    local_path: string
    owners: string[]
    reviewers: string[]
  }
  components: Array<{
    id: string
    slug: string
    name: string
    relative_path: string | null
  }>
  sync: {
    interval_hours: number
    catch_up_on_start: boolean
    timezone: string
  }
  authority: Record<string, string>
  settings: {
    settings_version: number
    inclusion_patterns: string[]
    exclusion_patterns: string[]
    archived: boolean
  }
}

export interface UploadReceipt {
  id: string
  tenant_id: string
  project_id: string
  source_label: string
  declared_media_type: string | null
  detected_format: string
  raw_sha256: string
  raw_len: number
  object_ref: string
  normalized_sha256: string
  normalized_chars: number
  segment_count: number
  active_content_stripped: boolean
  uncertain: boolean
  uncertainty_reason: string | null
  decoded_encoding: string
  observed_time: string
  event_time: string | null
}

/** Lifecycle response (archive / unarchive). The server reports the
 * state it recorded and whether collection actually stopped/resumed — the UI
 * never infers either. */
export interface LifecycleResponse {
  lifecycle: 'active' | 'archived' | 'deleted'
  collection_stopped?: boolean
  collection_resumed?: boolean
  note?: string
}

/** What a deletion invalidated. Counts are server-computed facts, not
 * client-side estimates. */
export interface DeleteResponse {
  lifecycle: 'deleted'
  invalidated: {
    schedules_disabled?: number
    jobs_cancelled?: number
    projections_dropped?: number
    claims_suppressed?: number
    note?: string
  }
  evidence_retained: boolean
}

/** Maintenance status. Recovery readiness as the SERVER sees it.
 * Note the absence of any database URL field: the server reports only whether
 * a ledger is configured, never the credential. */
export interface MaintenanceStatus {
  ledger_configured: boolean
  schema_version: number
  supported_schema_version: number
  upgrade_needed: boolean
  data_dir: string | null
  backup_root: string | null
  backups: BackupSummary[]
  service: {
    manager: string
    installed: boolean
    unit_path: string | null
    /** The command that sets Korestra up to start with the computer, on this port. */
    install_command?: string
  }
  restore_note: string
}

/** One archive. `readable: false` means the manifest could not be parsed —
 * surfaced rather than hidden, because a silently skipped archive looks like
 * "no backups", which is the opposite of what an operator needs to know. */
export interface BackupSummary {
  name: string
  readable: boolean
  created_at?: string
  schema_version?: number
  tables?: number
  evidence_objects?: number
  evidence_bytes?: number
  problem?: string
}

/** Result of a read-only restore drill. */
export interface BackupVerification {
  verified: boolean
  archive: string
  schema_version?: number
  tables?: string[]
  evidence_objects?: number
  /** Whether the lifecycle/tombstone tables are in the archive. False means
   * restoring it would resurrect deleted content. */
  suppression_tables_present?: boolean
  problem?: string
  note?: string
}

/** A server-computed export audience preview. There is deliberately no
 * content/download field: a preview never carries exported material. */
export interface ExportPreview {
  refused: boolean
  audience: string
  lifecycle?: string
  included_count?: number
  excluded_count?: number
  contents?: string
  note?: string
  refusal_reason?: string
}

/**
 * What Korestra found for a project by itself
 * (`GET /api/v1/projects/{id}/discovery`).
 */
export interface DiscoveryView {
  profile: {
    names: string[]
    topics: string[]
    decided_by: string
    note: string
    updated_at: string
  } | null
  /** Local mode may search beyond the links (KORESTRA_WIDE_SEARCH). */
  wide: boolean
  shared_mode: boolean
  tools: Array<{
    provider: string
    at: string | null
    skipped: string | null
    error: string | null
    found: number
    stored: number
    in_links: number
  }>
  /** The owner's links, with how many of their items are about the project. */
  links: Array<{
    id: string
    url: string
    provider: string
    container: string
    kind: string
    label: string
    about_project: number
    set_aside: number
  }>
  found: Array<{
    provider: string
    container: string
    id: string
    title: string
    url: string | null
    term: string | null
    in_link: boolean
    found_at: string
    verdict: 'relevant' | 'not_relevant' | null
    reason: string | null
  }>
  found_total: number
}
