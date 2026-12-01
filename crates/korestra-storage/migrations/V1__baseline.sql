-- The schema of Korestra, built in one step.
--
-- korestra_app is the role the application serves as: row-level security applies
-- to it. korestra_platform reads the identity tables for sign-in.

-- A function may name a table created further down.
SET LOCAL check_function_bodies = false;

DO $$
BEGIN
    IF NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'korestra_app') THEN
        CREATE ROLE korestra_app NOLOGIN NOSUPERUSER NOBYPASSRLS NOCREATEDB NOCREATEROLE;
    END IF;
    IF NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'korestra_platform') THEN
        CREATE ROLE korestra_platform NOLOGIN NOSUPERUSER NOBYPASSRLS NOCREATEDB NOCREATEROLE;
    END IF;
END
$$;

CREATE FUNCTION public.korestra_account_memberships(p_account uuid) RETURNS TABLE(org_id uuid, org_name text, org_slug text, org_suspended boolean, principal_id uuid, role text, status text)
    LANGUAGE sql STABLE SECURITY DEFINER
    SET search_path TO 'public', 'pg_temp'
    AS $$
    SELECT t.id, t.name, t.slug, t.suspended_at IS NOT NULL, p.id, m.role, m.status
      FROM principals p
      JOIN memberships m ON m.tenant_id = p.tenant_id AND m.principal_id = p.id
      JOIN tenants t ON t.id = p.tenant_id
     WHERE p.account_id = p_account AND t.shared_enabled
     ORDER BY t.name
$$;

CREATE FUNCTION public.korestra_active_tenants() RETURNS TABLE(id uuid)
    LANGUAGE sql STABLE SECURITY DEFINER
    SET search_path TO 'public', 'pg_temp'
    AS $$
    SELECT t.id FROM tenants t WHERE t.shared_enabled AND t.suspended_at IS NULL ORDER BY t.created_at
$$;

CREATE FUNCTION public.korestra_claim_in_scope(t uuid, p uuid, c uuid) RETURNS boolean
    LANGUAGE sql STABLE
    AS $$
    SELECT CASE
        WHEN EXISTS (
                 SELECT 1 FROM claim_tombstones ct
                  WHERE ct.tenant_id = t AND ct.project_id = p AND ct.claim_id = c
             ) THEN FALSE
        WHEN NOT korestra_scope_enforced() THEN TRUE
        WHEN NOT EXISTS (
                 SELECT 1 FROM evidence_links el
                  WHERE el.tenant_id = t AND el.project_id = p AND el.claim_id = c
             )
            THEN EXISTS (
                 SELECT 1 FROM review_decisions d
                  WHERE d.tenant_id = t AND d.project_id = p AND d.proposal_id = c
                    AND d.action = 'edit'
             )
        ELSE NOT EXISTS (
                 SELECT 1 FROM evidence_links el
                  WHERE el.tenant_id = t AND el.project_id = p AND el.claim_id = c
                    AND NOT (el.source_id = ANY (korestra_source_scope()))
             )
    END
$$;

CREATE FUNCTION public.korestra_drop_project_scoped_rows() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN
    DELETE FROM mcp_servers WHERE tenant_id = OLD.tenant_id AND project_id = OLD.id;
    DELETE FROM tool_switches WHERE tenant_id = OLD.tenant_id AND project_id = OLD.id;
    DELETE FROM project_variables WHERE tenant_id = OLD.tenant_id AND project_id = OLD.id;
    RETURN OLD;
END
$$;

CREATE FUNCTION public.korestra_list_orgs() RETURNS TABLE(id uuid, name text, slug text, suspended boolean, members bigint, projects bigint, created_at timestamp with time zone)
    LANGUAGE sql STABLE SECURITY DEFINER
    SET search_path TO 'public', 'pg_temp'
    AS $$
    SELECT t.id, t.name, t.slug, t.suspended_at IS NOT NULL,
           (SELECT count(*) FROM memberships m WHERE m.tenant_id = t.id AND m.status = 'active'),
           (SELECT count(*) FROM projects p WHERE p.tenant_id = t.id AND NOT p.archived),
           t.created_at
      FROM tenants t
     WHERE t.shared_enabled
     ORDER BY t.name
$$;

CREATE FUNCTION public.korestra_org_by_id(p_id uuid) RETURNS TABLE(id uuid, name text, slug text, suspended boolean)
    LANGUAGE sql STABLE SECURITY DEFINER
    SET search_path TO 'public', 'pg_temp'
    AS $$
    SELECT t.id, t.name, t.slug, t.suspended_at IS NOT NULL
      FROM tenants t
     WHERE t.id = p_id AND t.shared_enabled
$$;

CREATE FUNCTION public.korestra_org_by_slug(p_slug text) RETURNS TABLE(id uuid, name text, slug text, suspended boolean)
    LANGUAGE sql STABLE SECURITY DEFINER
    SET search_path TO 'public', 'pg_temp'
    AS $$
    SELECT t.id, t.name, t.slug, t.suspended_at IS NOT NULL
      FROM tenants t
     WHERE t.slug = lower(p_slug) AND t.shared_enabled
$$;

CREATE FUNCTION public.korestra_scope_enforced() RETURNS boolean
    LANGUAGE sql STABLE
    AS $$
    SELECT COALESCE(current_setting('korestra.scope_enforced', true), '') = 'on'
$$;

CREATE FUNCTION public.korestra_shared_tenant() RETURNS uuid
    LANGUAGE sql STABLE SECURITY DEFINER
    SET search_path TO 'public', 'pg_temp'
    AS $$
    -- PostgreSQL has no min(uuid), so "exactly one" is expressed as a count
    -- guard around the pick rather than as an aggregate over the ids.
    SELECT CASE
        WHEN (SELECT count(*) FROM tenants WHERE shared_enabled = TRUE) = 1
        THEN (SELECT id FROM tenants WHERE shared_enabled = TRUE LIMIT 1)
    END
$$;

CREATE FUNCTION public.korestra_source_enables_connector() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
DECLARE
    c TEXT;
BEGIN
    c := CASE lower(NEW.provider)
        WHEN 'github' THEN 'GITHUB'
        WHEN 'jira' THEN 'ATLASSIAN'
        WHEN 'confluence' THEN 'ATLASSIAN'
        WHEN 'slack' THEN 'SLACK'
        WHEN 'google_drive' THEN 'GOOGLE_DRIVE'
        WHEN 'google_chat' THEN 'GOOGLE_CHAT'
        ELSE NULL
    END;
    IF c IS NOT NULL THEN
        INSERT INTO project_settings (tenant_id, project_id, name, value, updated_at)
        VALUES (NEW.tenant_id, NEW.project_id, 'KORESTRA_CONNECTOR_' || c, 'on', NOW())
        ON CONFLICT (tenant_id, project_id, name) DO NOTHING;
    END IF;
    RETURN NEW;
END $$;

CREATE FUNCTION public.korestra_source_scope() RETURNS uuid[]
    LANGUAGE sql STABLE
    AS $$
    SELECT CASE
        WHEN NULLIF(current_setting('korestra.visible_sources', true), '') IS NULL
            THEN ARRAY[]::uuid[]
        ELSE string_to_array(current_setting('korestra.visible_sources', true), ',')::uuid[]
    END
$$;


SET default_tablespace = '';

SET default_table_access_method = heap;

CREATE TABLE public.account_invites (
    id uuid NOT NULL,
    token_sha256 text NOT NULL,
    org_id uuid NOT NULL,
    email text,
    org_role text NOT NULL,
    project_id uuid,
    project_role text,
    invited_by_account uuid,
    created_at timestamp with time zone NOT NULL,
    expires_at timestamp with time zone NOT NULL,
    used_at timestamp with time zone,
    used_by_account uuid,
    revoked_at timestamp with time zone,
    CONSTRAINT ck_invite_org_role CHECK ((org_role = ANY (ARRAY['owner'::text, 'admin'::text, 'member'::text]))),
    CONSTRAINT ck_invite_project_pair CHECK (((project_id IS NULL) = (project_role IS NULL))),
    CONSTRAINT ck_invite_project_role CHECK (((project_role IS NULL) OR (project_role = ANY (ARRAY['project_admin'::text, 'reviewer'::text, 'contributor'::text, 'reader'::text]))))
);

CREATE TABLE public.account_sessions (
    id uuid NOT NULL,
    account_id uuid NOT NULL,
    token_sha256 text NOT NULL,
    current_org uuid,
    created_at timestamp with time zone NOT NULL,
    expires_at timestamp with time zone NOT NULL,
    revoked_at timestamp with time zone,
    last_seen_at timestamp with time zone
);

CREATE TABLE public.accounts (
    id uuid NOT NULL,
    email text NOT NULL,
    display_name text,
    password_hash text,
    platform_admin boolean DEFAULT false NOT NULL,
    disabled_at timestamp with time zone,
    failed_logins integer DEFAULT 0 NOT NULL,
    locked_until timestamp with time zone,
    password_changed_at timestamp with time zone,
    last_login_at timestamp with time zone,
    created_at timestamp with time zone NOT NULL,
    updated_at timestamp with time zone NOT NULL,
    CONSTRAINT ck_account_email CHECK (((email = lower(email)) AND (POSITION(('@'::text) IN (email)) > 1)))
);

CREATE TABLE public.agent_checkpoints (
    tenant_id uuid NOT NULL,
    project_id uuid NOT NULL,
    agent text NOT NULL,
    scope text DEFAULT ''::text NOT NULL,
    last_started_at timestamp with time zone NOT NULL,
    last_success_started_at timestamp with time zone,
    last_finished_at timestamp with time zone,
    last_status text DEFAULT 'running'::text NOT NULL,
    detail jsonb DEFAULT '{}'::jsonb NOT NULL
);

CREATE TABLE public.agent_feedback (
    tenant_id uuid NOT NULL,
    project_id uuid NOT NULL,
    id uuid NOT NULL,
    run_id uuid,
    last_run_id uuid,
    kind text NOT NULL,
    text text NOT NULL,
    target text DEFAULT ''::text NOT NULL,
    key text NOT NULL,
    status text DEFAULT 'open'::text NOT NULL,
    times integer DEFAULT 1 NOT NULL,
    first_seen_at timestamp with time zone NOT NULL,
    last_seen_at timestamp with time zone NOT NULL,
    decided_by uuid,
    decided_at timestamp with time zone,
    origin text DEFAULT 'agent'::text NOT NULL,
    chat_id uuid,
    principal_id uuid,
    items jsonb DEFAULT '[]'::jsonb NOT NULL,
    CONSTRAINT ck_agent_feedback_kind CHECK ((kind = ANY (ARRAY['finding'::text, 'access'::text, 'tool'::text, 'source'::text, 'instructions'::text, 'other'::text, 'feature'::text, 'connector'::text, 'prompt'::text]))),
    CONSTRAINT ck_agent_feedback_origin CHECK ((origin = ANY (ARRAY['agent'::text, 'chat'::text]))),
    CONSTRAINT ck_agent_feedback_status CHECK ((status = ANY (ARRAY['open'::text, 'done'::text, 'dismissed'::text])))
);

CREATE TABLE public.agent_kept (
    tenant_id uuid NOT NULL,
    project_id uuid NOT NULL,
    revision_id uuid NOT NULL,
    source_id uuid NOT NULL,
    run_id uuid,
    why text DEFAULT ''::text NOT NULL,
    kept_at timestamp with time zone NOT NULL
);

CREATE TABLE public.agent_next_files (
    tenant_id uuid NOT NULL,
    project_id uuid NOT NULL,
    id uuid NOT NULL,
    filename text NOT NULL,
    media_type text,
    role text NOT NULL,
    note text DEFAULT ''::text NOT NULL,
    byte_len bigint NOT NULL,
    sha256 text NOT NULL,
    text text DEFAULT ''::text NOT NULL,
    uncertain boolean DEFAULT false NOT NULL,
    bytes bytea,
    created_by uuid NOT NULL,
    created_at timestamp with time zone NOT NULL,
    run_id uuid,
    claimed_at timestamp with time zone,
    removed_at timestamp with time zone,
    CONSTRAINT ck_agent_next_files_role CHECK ((role = ANY (ARRAY['context'::text, 'evidence'::text])))
);

CREATE TABLE public.agent_runs (
    tenant_id uuid NOT NULL,
    project_id uuid NOT NULL,
    id uuid NOT NULL,
    trigger text NOT NULL,
    status text NOT NULL,
    model text,
    search_mode text NOT NULL,
    model_calls integer DEFAULT 0 NOT NULL,
    tool_calls integer DEFAULT 0 NOT NULL,
    references_stored integer DEFAULT 0 NOT NULL,
    proposals integer DEFAULT 0 NOT NULL,
    published integer DEFAULT 0 NOT NULL,
    conflicts integer DEFAULT 0 NOT NULL,
    set_aside integer DEFAULT 0 NOT NULL,
    compactions integer DEFAULT 0 NOT NULL,
    context_peak integer DEFAULT 0 NOT NULL,
    summary text DEFAULT ''::text NOT NULL,
    notes text DEFAULT ''::text NOT NULL,
    error text,
    started_by uuid NOT NULL,
    started_at timestamp with time zone NOT NULL,
    finished_at timestamp with time zone,
    instructions text DEFAULT ''::text NOT NULL,
    input_tokens bigint DEFAULT 0 NOT NULL,
    cache_read_tokens bigint DEFAULT 0 NOT NULL,
    cache_write_tokens bigint DEFAULT 0 NOT NULL,
    output_tokens bigint DEFAULT 0 NOT NULL,
    cost_usd numeric(24,12),
    price_source text DEFAULT 'unknown'::text NOT NULL,
    backlog boolean DEFAULT false NOT NULL,
    context jsonb,
    CONSTRAINT ck_agent_runs_status CHECK ((status = ANY (ARRAY['running'::text, 'done'::text, 'stopped'::text, 'failed'::text]))),
    CONSTRAINT ck_agent_runs_trigger CHECK ((trigger = ANY (ARRAY['schedule'::text, 'manual'::text, 'rebuild'::text, 'verify'::text, 'faq'::text, 'continue'::text])))
);

CREATE TABLE public.agent_sources (
    tenant_id uuid NOT NULL,
    project_id uuid NOT NULL,
    id uuid NOT NULL,
    provider text NOT NULL,
    kind text NOT NULL,
    container text NOT NULL,
    item text DEFAULT ''::text NOT NULL,
    url text NOT NULL,
    label text NOT NULL,
    why text NOT NULL,
    check_every_days integer DEFAULT 7 NOT NULL,
    status text DEFAULT 'watching'::text NOT NULL,
    status_reason text DEFAULT ''::text NOT NULL,
    status_by uuid,
    status_at timestamp with time zone,
    added_run_id uuid,
    updated_run_id uuid,
    added_at timestamp with time zone NOT NULL,
    updated_at timestamp with time zone NOT NULL,
    last_checked_at timestamp with time zone,
    last_checked_run_id uuid,
    times_checked integer DEFAULT 0 NOT NULL,
    CONSTRAINT ck_agent_sources_every CHECK (((check_every_days >= 1) AND (check_every_days <= 90))),
    CONSTRAINT ck_agent_sources_provider CHECK ((provider = ANY (ARRAY['github'::text, 'jira'::text, 'confluence'::text, 'slack'::text, 'web'::text, 'google_drive'::text, 'google_chat'::text]))),
    CONSTRAINT ck_agent_sources_status CHECK ((status = ANY (ARRAY['watching'::text, 'dropped'::text, 'removed'::text])))
);

CREATE TABLE public.agent_steps (
    tenant_id uuid NOT NULL,
    project_id uuid NOT NULL,
    run_id uuid NOT NULL,
    n integer NOT NULL,
    kind text NOT NULL,
    tool text DEFAULT ''::text NOT NULL,
    detail text DEFAULT ''::text NOT NULL,
    outcome text DEFAULT ''::text NOT NULL,
    at timestamp with time zone NOT NULL
);

CREATE TABLE public.brief_marks (
    tenant_id uuid NOT NULL,
    project_id uuid NOT NULL,
    principal_id uuid NOT NULL,
    seen_at timestamp with time zone NOT NULL
);

CREATE TABLE public.chat_actions (
    tenant_id uuid NOT NULL,
    project_id uuid NOT NULL,
    id uuid NOT NULL,
    principal_id uuid NOT NULL,
    kind text NOT NULL,
    summary text NOT NULL,
    payload jsonb NOT NULL,
    status text DEFAULT 'proposed'::text NOT NULL,
    result text DEFAULT ''::text NOT NULL,
    created_at timestamp with time zone NOT NULL,
    decided_at timestamp with time zone,
    CONSTRAINT ck_chat_actions_kind CHECK ((kind = ANY (ARRAY['answer_conflict'::text, 'correct_memory'::text, 'add_memory'::text, 'withdraw_memory'::text, 'add_note'::text, 'create_agent'::text, 'update_agent'::text, 'create_jira_issue'::text, 'create_google_doc'::text, 'send_slack_message'::text]))),
    CONSTRAINT ck_chat_actions_status CHECK ((status = ANY (ARRAY['proposed'::text, 'applied'::text, 'dismissed'::text, 'failed'::text])))
);

CREATE TABLE public.chat_attachments (
    tenant_id uuid NOT NULL,
    project_id uuid NOT NULL,
    id uuid NOT NULL,
    principal_id uuid NOT NULL,
    session_id uuid,
    seq integer,
    name text NOT NULL,
    media_type text NOT NULL,
    kind text NOT NULL,
    format text DEFAULT ''::text NOT NULL,
    size bigint NOT NULL,
    sha256 text NOT NULL,
    content bytea NOT NULL,
    model_content bytea,
    model_media_type text,
    text text,
    note text,
    meta jsonb DEFAULT '{}'::jsonb NOT NULL,
    created_at timestamp with time zone NOT NULL
);

CREATE TABLE public.chat_files (
    tenant_id uuid NOT NULL,
    project_id uuid NOT NULL,
    session_id uuid NOT NULL,
    id uuid NOT NULL,
    seq integer NOT NULL,
    name text NOT NULL,
    media_type text NOT NULL,
    size integer NOT NULL,
    content bytea NOT NULL,
    created_at timestamp with time zone NOT NULL
);

CREATE TABLE public.chat_messages (
    tenant_id uuid NOT NULL,
    project_id uuid NOT NULL,
    session_id uuid NOT NULL,
    seq integer NOT NULL,
    role text NOT NULL,
    status text NOT NULL,
    text text NOT NULL,
    reply jsonb,
    citations jsonb DEFAULT '[]'::jsonb NOT NULL,
    created_at timestamp with time zone NOT NULL,
    updated_at timestamp with time zone NOT NULL,
    model text,
    model_calls integer DEFAULT 0 NOT NULL,
    input_tokens bigint DEFAULT 0 NOT NULL,
    cache_read_tokens bigint DEFAULT 0 NOT NULL,
    cache_write_tokens bigint DEFAULT 0 NOT NULL,
    output_tokens bigint DEFAULT 0 NOT NULL,
    cost_usd numeric(24,12),
    price_source text DEFAULT 'unknown'::text NOT NULL,
    transcript jsonb,
    kind text DEFAULT 'message'::text NOT NULL,
    asked_by uuid,
    CONSTRAINT ck_chat_kind CHECK ((kind = ANY (ARRAY['message'::text, 'compact'::text]))),
    CONSTRAINT ck_chat_role CHECK ((role = ANY (ARRAY['user'::text, 'assistant'::text]))),
    CONSTRAINT ck_chat_status CHECK ((status = ANY (ARRAY['complete'::text, 'pending'::text, 'failed'::text, 'withdrawn'::text, 'stopped'::text])))
);

CREATE TABLE public.chat_sessions (
    tenant_id uuid NOT NULL,
    project_id uuid NOT NULL,
    id uuid NOT NULL,
    principal_id uuid NOT NULL,
    title text NOT NULL,
    created_at timestamp with time zone NOT NULL,
    updated_at timestamp with time zone NOT NULL,
    agent_id uuid,
    trigger text DEFAULT 'chat'::text NOT NULL,
    schedule_id uuid,
    CONSTRAINT ck_chat_session_trigger CHECK ((trigger = ANY (ARRAY['chat'::text, 'manual'::text, 'schedule'::text])))
);

CREATE TABLE public.claim_fts (
    tenant_id uuid NOT NULL,
    project_id uuid NOT NULL,
    claim_id uuid NOT NULL,
    claim_version integer NOT NULL,
    review_status text NOT NULL,
    lifecycle text NOT NULL,
    kind text NOT NULL,
    effective_from timestamp with time zone,
    known_at timestamp with time zone NOT NULL,
    subject text NOT NULL,
    predicate text NOT NULL,
    object_value text NOT NULL,
    fts tsvector NOT NULL,
    projected_at timestamp with time zone DEFAULT now() NOT NULL,
    statement text
);

CREATE TABLE public.claim_history (
    tenant_id uuid NOT NULL,
    project_id uuid NOT NULL,
    claim_id uuid NOT NULL,
    claim_version integer NOT NULL,
    subject text NOT NULL,
    predicate text NOT NULL,
    object_value text NOT NULL,
    kind text NOT NULL,
    modality text NOT NULL,
    scope text NOT NULL,
    review_status text NOT NULL,
    lifecycle text NOT NULL,
    dispute text NOT NULL,
    support text NOT NULL,
    effective_from timestamp with time zone,
    effective_to timestamp with time zone,
    applied_at timestamp with time zone,
    known_at timestamp with time zone NOT NULL,
    recorded_by uuid NOT NULL,
    evidence_revision_ids jsonb DEFAULT '[]'::jsonb NOT NULL,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    statement text,
    CONSTRAINT chk_claim_history_dispute CHECK ((dispute = ANY (ARRAY['clear'::text, 'disputed'::text, 'unresolved'::text]))),
    CONSTRAINT chk_claim_history_interval CHECK (((effective_from IS NULL) OR (effective_to IS NULL) OR (effective_from < effective_to))),
    CONSTRAINT chk_claim_history_lifecycle CHECK ((lifecycle = ANY (ARRAY['current'::text, 'historical'::text, 'superseded'::text, 'deprecated'::text]))),
    CONSTRAINT chk_claim_history_review CHECK ((review_status = ANY (ARRAY['pending'::text, 'approved'::text, 'rejected'::text, 'deferred'::text]))),
    CONSTRAINT chk_claim_history_support CHECK ((support = ANY (ARRAY['supported'::text, 'weakened'::text, 'unavailable'::text, 'withdrawn'::text])))
);

CREATE TABLE public.claim_tombstones (
    tenant_id uuid NOT NULL,
    project_id uuid NOT NULL,
    claim_id uuid NOT NULL,
    revoked_at timestamp with time zone NOT NULL
);

CREATE TABLE public.claims (
    tenant_id uuid NOT NULL,
    project_id uuid NOT NULL,
    id uuid NOT NULL,
    claim_version integer DEFAULT 1 NOT NULL,
    subject text NOT NULL,
    predicate text NOT NULL,
    object_value text NOT NULL,
    kind text DEFAULT 'assertion'::text NOT NULL,
    modality text DEFAULT 'asserted'::text NOT NULL,
    scope text DEFAULT 'project'::text NOT NULL,
    status text DEFAULT 'draft'::text NOT NULL,
    effective_from timestamp with time zone,
    effective_to timestamp with time zone,
    recorded_at timestamp with time zone NOT NULL,
    created_at timestamp with time zone NOT NULL,
    updated_at timestamp with time zone NOT NULL
);

CREATE TABLE public.collection_jobs (
    tenant_id uuid NOT NULL,
    project_id uuid NOT NULL,
    source_id uuid NOT NULL,
    id uuid NOT NULL,
    scheduled_for timestamp with time zone NOT NULL,
    state text NOT NULL,
    attempt integer DEFAULT 0 NOT NULL,
    max_attempts integer DEFAULT 5 NOT NULL,
    lease_owner text,
    lease_expires_at timestamp with time zone,
    fencing_token bigint DEFAULT 0 NOT NULL,
    cursor_before text,
    cursor_after text,
    evidence_ref text,
    last_error text,
    retry_after timestamp with time zone,
    created_at timestamp with time zone NOT NULL,
    updated_at timestamp with time zone NOT NULL,
    started_at timestamp with time zone,
    finished_at timestamp with time zone,
    CONSTRAINT ck_job_attempts CHECK (((attempt >= 0) AND (max_attempts >= 1))),
    CONSTRAINT ck_job_cursor_needs_evidence CHECK (((cursor_after IS NULL) OR (evidence_ref IS NOT NULL))),
    CONSTRAINT ck_job_running_lease CHECK (((state <> 'running'::text) OR ((lease_owner IS NOT NULL) AND (lease_expires_at IS NOT NULL)))),
    CONSTRAINT ck_job_state CHECK ((state = ANY (ARRAY['queued'::text, 'running'::text, 'succeeded'::text, 'failed'::text, 'dead'::text])))
);

CREATE TABLE public.collection_schedules (
    tenant_id uuid NOT NULL,
    project_id uuid NOT NULL,
    source_id uuid NOT NULL,
    mode text NOT NULL,
    preferred_minute_utc integer DEFAULT 0 NOT NULL,
    interval_minutes integer,
    timezone_label text DEFAULT 'UTC'::text NOT NULL,
    enabled boolean DEFAULT true NOT NULL,
    next_run_at timestamp with time zone NOT NULL,
    created_at timestamp with time zone NOT NULL,
    updated_at timestamp with time zone NOT NULL,
    CONSTRAINT ck_sched_interval CHECK (((interval_minutes IS NULL) OR (interval_minutes >= 1))),
    CONSTRAINT ck_sched_minute CHECK (((preferred_minute_utc >= 0) AND (preferred_minute_utc <= 1439))),
    CONSTRAINT ck_sched_mode CHECK ((mode = ANY (ARRAY['daily'::text, 'interval'::text])))
);

CREATE TABLE public.components (
    tenant_id uuid NOT NULL,
    project_id uuid NOT NULL,
    id uuid NOT NULL,
    name text NOT NULL,
    slug text NOT NULL,
    relative_path text,
    created_at timestamp with time zone NOT NULL
);

CREATE TABLE public.connection_secrets (
    tenant_id uuid NOT NULL,
    provider text NOT NULL,
    field text NOT NULL,
    sealed bytea NOT NULL,
    updated_at timestamp with time zone NOT NULL,
    CONSTRAINT ck_connection_secret_provider CHECK ((provider = ANY (ARRAY['github'::text, 'atlassian'::text, 'slack'::text, 'google_drive'::text, 'google_chat'::text])))
);

CREATE TABLE public.connections (
    tenant_id uuid NOT NULL,
    provider text NOT NULL,
    via text DEFAULT 'official'::text NOT NULL,
    settings jsonb DEFAULT '{}'::jsonb NOT NULL,
    secrets text[] DEFAULT '{}'::text[] NOT NULL,
    updated_at timestamp with time zone NOT NULL,
    CONSTRAINT ck_connection_provider CHECK ((provider = ANY (ARRAY['github'::text, 'atlassian'::text, 'slack'::text, 'google_drive'::text, 'google_chat'::text]))),
    CONSTRAINT ck_connection_via CHECK ((via = ANY (ARRAY['official'::text, 'built_in'::text])))
);

CREATE TABLE public.custom_agent_schedules (
    tenant_id uuid NOT NULL,
    project_id uuid NOT NULL,
    id uuid NOT NULL,
    agent_id uuid NOT NULL,
    owner_id uuid NOT NULL,
    mode text NOT NULL,
    at_minute_utc integer DEFAULT 540 NOT NULL,
    every_minutes integer DEFAULT 1440 NOT NULL,
    message text NOT NULL,
    enabled boolean DEFAULT true NOT NULL,
    last_run_at timestamp with time zone,
    last_chat_id uuid,
    last_skipped text,
    created_at timestamp with time zone NOT NULL,
    updated_at timestamp with time zone NOT NULL,
    CONSTRAINT ck_custom_agent_schedule_every CHECK (((every_minutes >= 15) AND (every_minutes <= 43200))),
    CONSTRAINT ck_custom_agent_schedule_minute CHECK (((at_minute_utc >= 0) AND (at_minute_utc <= 1439))),
    CONSTRAINT ck_custom_agent_schedule_mode CHECK ((mode = ANY (ARRAY['daily'::text, 'interval'::text])))
);

CREATE TABLE public.custom_agents (
    tenant_id uuid NOT NULL,
    project_id uuid NOT NULL,
    id uuid NOT NULL,
    name text NOT NULL,
    description text DEFAULT ''::text NOT NULL,
    instructions text NOT NULL,
    commands boolean DEFAULT false NOT NULL,
    allowed_commands text[] DEFAULT '{}'::text[] NOT NULL,
    max_calls integer DEFAULT 40 NOT NULL,
    model text,
    effort text,
    variables jsonb DEFAULT '[]'::jsonb NOT NULL,
    sealed bytea,
    mcp_servers jsonb DEFAULT '[]'::jsonb NOT NULL,
    origin_chat uuid,
    created_by uuid,
    created_at timestamp with time zone NOT NULL,
    updated_at timestamp with time zone NOT NULL,
    CONSTRAINT ck_custom_agent_calls CHECK (((max_calls >= 1) AND (max_calls <= 150))),
    CONSTRAINT ck_custom_agent_name CHECK ((name ~ '^[A-Za-z0-9][A-Za-z0-9 ._-]{0,63}$'::text))
);

CREATE TABLE public.cutover_runs (
    tenant_id uuid NOT NULL,
    id uuid NOT NULL,
    state text NOT NULL,
    dry_run boolean DEFAULT false NOT NULL,
    ledger_digest text NOT NULL,
    snapshot_path text,
    report jsonb DEFAULT '{}'::jsonb NOT NULL,
    last_error text,
    started_at timestamp with time zone NOT NULL,
    updated_at timestamp with time zone NOT NULL,
    finished_at timestamp with time zone
);

CREATE TABLE public.derivatives (
    tenant_id uuid NOT NULL,
    project_id uuid NOT NULL,
    id uuid NOT NULL,
    kind text NOT NULL,
    policy_epoch bigint NOT NULL,
    principal_id uuid,
    created_at timestamp with time zone NOT NULL,
    invalidated_at timestamp with time zone
);

CREATE TABLE public.entity_aliases (
    tenant_id uuid NOT NULL,
    project_id uuid NOT NULL,
    id uuid NOT NULL,
    entity_ref text NOT NULL,
    alias text NOT NULL,
    reviewed_by uuid,
    created_at timestamp with time zone DEFAULT now() NOT NULL
);

CREATE TABLE public.evidence_fts (
    tenant_id uuid NOT NULL,
    project_id uuid NOT NULL,
    claim_id uuid NOT NULL,
    source_id uuid NOT NULL,
    revision_id uuid NOT NULL,
    fts tsvector NOT NULL,
    projected_at timestamp with time zone DEFAULT now() NOT NULL
);

CREATE TABLE public.evidence_links (
    tenant_id uuid NOT NULL,
    project_id uuid NOT NULL,
    claim_id uuid NOT NULL,
    source_id uuid NOT NULL,
    revision_id uuid NOT NULL,
    id uuid NOT NULL,
    locator text NOT NULL,
    quote text NOT NULL,
    support_relation text DEFAULT 'supports'::text NOT NULL,
    created_at timestamp with time zone NOT NULL
);

CREATE TABLE public.export_previews (
    tenant_id uuid NOT NULL,
    project_id uuid NOT NULL,
    id uuid NOT NULL,
    audience text NOT NULL,
    requested_by text NOT NULL,
    included_count integer DEFAULT 0 NOT NULL,
    excluded_count integer DEFAULT 0 NOT NULL,
    refused boolean DEFAULT false NOT NULL,
    refusal_reason text,
    created_at timestamp with time zone NOT NULL,
    CONSTRAINT ck_export_counts CHECK (((included_count >= 0) AND (excluded_count >= 0))),
    CONSTRAINT ck_export_refusal_has_reason CHECK (((refused = false) OR (refusal_reason IS NOT NULL)))
);

CREATE TABLE public.intent_checks (
    tenant_id uuid NOT NULL,
    project_id uuid NOT NULL,
    checked_at timestamp with time zone NOT NULL
);

CREATE TABLE public.item_relevance (
    tenant_id uuid NOT NULL,
    project_id uuid NOT NULL,
    source_id uuid NOT NULL,
    item_ref text NOT NULL,
    container text DEFAULT ''::text NOT NULL,
    verdict text NOT NULL,
    reason text DEFAULT ''::text NOT NULL,
    decided_by text NOT NULL,
    revision_id uuid,
    basis_hash text NOT NULL,
    decided_at timestamp with time zone NOT NULL,
    CONSTRAINT ck_item_relevance_verdict CHECK ((verdict = ANY (ARRAY['relevant'::text, 'not_relevant'::text])))
);

CREATE TABLE public.job_stages (
    tenant_id uuid NOT NULL,
    project_id uuid NOT NULL,
    source_id uuid NOT NULL,
    job_id uuid NOT NULL,
    stage text NOT NULL,
    state text NOT NULL,
    detail jsonb DEFAULT '{}'::jsonb NOT NULL,
    started_at timestamp with time zone,
    finished_at timestamp with time zone,
    CONSTRAINT ck_stage_state CHECK ((state = ANY (ARRAY['pending'::text, 'running'::text, 'succeeded'::text, 'failed'::text, 'skipped'::text])))
);

CREATE TABLE public.ledger_outbox (
    tenant_id uuid NOT NULL,
    project_id uuid NOT NULL,
    id uuid NOT NULL,
    event_type text NOT NULL,
    payload jsonb NOT NULL,
    published boolean DEFAULT false NOT NULL,
    created_at timestamp with time zone NOT NULL
);

CREATE TABLE public.mcp_servers (
    tenant_id uuid NOT NULL,
    name text NOT NULL,
    "position" integer NOT NULL,
    kind text NOT NULL,
    disabled boolean DEFAULT false NOT NULL,
    sealed bytea NOT NULL,
    status text DEFAULT 'unknown'::text NOT NULL,
    error text,
    tools jsonb DEFAULT '[]'::jsonb NOT NULL,
    checked_at timestamp with time zone,
    updated_at timestamp with time zone NOT NULL,
    project_id uuid DEFAULT '00000000-0000-0000-0000-000000000000'::uuid NOT NULL,
    CONSTRAINT ck_mcp_server_kind CHECK ((kind = ANY (ARRAY['stdio'::text, 'http'::text, 'sse'::text]))),
    CONSTRAINT ck_mcp_server_name CHECK (((name ~ '^[A-Za-z0-9][A-Za-z0-9_-]{0,47}$'::text) AND (POSITION(('__'::text) IN (name)) = 0))),
    CONSTRAINT ck_mcp_server_status CHECK ((status = ANY (ARRAY['unknown'::text, 'connected'::text, 'failed'::text, 'disabled'::text])))
);

CREATE TABLE public.memberships (
    tenant_id uuid NOT NULL,
    principal_id uuid NOT NULL,
    issuer text NOT NULL,
    subject text NOT NULL,
    role text NOT NULL,
    status text DEFAULT 'invited'::text NOT NULL,
    invited_email text,
    invited_by uuid,
    accepted_at timestamp with time zone,
    created_at timestamp with time zone NOT NULL,
    updated_at timestamp with time zone NOT NULL,
    CONSTRAINT ck_membership_role CHECK ((role = ANY (ARRAY['owner'::text, 'admin'::text, 'member'::text]))),
    CONSTRAINT ck_membership_status CHECK ((status = ANY (ARRAY['active'::text, 'suspended'::text, 'deprovisioned'::text, 'invited'::text])))
);

CREATE TABLE public.memory_documents (
    tenant_id uuid NOT NULL,
    project_id uuid NOT NULL,
    version integer NOT NULL,
    content text NOT NULL,
    claim_count integer DEFAULT 0 NOT NULL,
    model text,
    submission_id uuid,
    notes jsonb DEFAULT '[]'::jsonb NOT NULL,
    created_at timestamp with time zone NOT NULL,
    claims_fingerprint text,
    parts jsonb DEFAULT '[]'::jsonb NOT NULL
);

CREATE TABLE public.memory_rebuilds (
    tenant_id uuid NOT NULL,
    project_id uuid NOT NULL,
    id uuid NOT NULL,
    requested_by uuid NOT NULL,
    requested_at timestamp with time zone NOT NULL,
    status text NOT NULL,
    statements_withdrawn integer DEFAULT 0 NOT NULL,
    proposals_closed integer DEFAULT 0 NOT NULL,
    revisions_reset integer DEFAULT 0 NOT NULL,
    sources_resynced integer DEFAULT 0 NOT NULL,
    passes integer DEFAULT 0 NOT NULL,
    read_items integer DEFAULT 0 NOT NULL,
    published integer DEFAULT 0 NOT NULL,
    conflicts integer DEFAULT 0 NOT NULL,
    detail text DEFAULT ''::text NOT NULL,
    finished_at timestamp with time zone,
    references_cleared integer DEFAULT 0 NOT NULL,
    agent_run uuid,
    CONSTRAINT ck_memory_rebuilds_status CHECK ((status = ANY (ARRAY['reading'::text, 'done'::text, 'failed'::text])))
);

CREATE TABLE public.memory_section_reviews (
    tenant_id uuid NOT NULL,
    project_id uuid NOT NULL,
    heading text NOT NULL,
    review_by date NOT NULL
);

CREATE TABLE public.notifications (
    tenant_id uuid NOT NULL,
    project_id uuid NOT NULL,
    id uuid NOT NULL,
    kind text DEFAULT 'review_needed'::text NOT NULL,
    title text NOT NULL,
    body text NOT NULL,
    counts jsonb DEFAULT '{}'::jsonb NOT NULL,
    proposal_ids jsonb DEFAULT '[]'::jsonb NOT NULL,
    channels jsonb DEFAULT '{}'::jsonb NOT NULL,
    created_at timestamp with time zone NOT NULL,
    read_at timestamp with time zone,
    CONSTRAINT ck_notifications_kind CHECK ((kind = 'review_needed'::text))
);

CREATE TABLE public.open_loops (
    tenant_id uuid NOT NULL,
    project_id uuid NOT NULL,
    id uuid NOT NULL,
    text text NOT NULL,
    citations jsonb DEFAULT '[]'::jsonb NOT NULL,
    status text DEFAULT 'open'::text NOT NULL,
    closed_by text,
    proposed_by text NOT NULL,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    closed_at timestamp with time zone,
    CONSTRAINT ck_open_loops_by CHECK ((proposed_by = ANY (ARRAY['agent'::text, 'owner'::text]))),
    CONSTRAINT ck_open_loops_status CHECK ((status = ANY (ARRAY['open'::text, 'closed'::text, 'dismissed'::text])))
);

CREATE TABLE public.organization_settings (
    tenant_id uuid NOT NULL,
    name text NOT NULL,
    value text,
    sealed bytea,
    updated_by uuid,
    updated_at timestamp with time zone NOT NULL,
    CONSTRAINT ck_organization_settings_name CHECK ((name ~ '^[A-Z][A-Z0-9_]{0,99}$'::text)),
    CONSTRAINT ck_organization_settings_one CHECK (((value IS NULL) <> (sealed IS NULL)))
);

CREATE TABLE public.password_resets (
    id uuid NOT NULL,
    account_id uuid NOT NULL,
    token_sha256 text NOT NULL,
    created_by_account uuid,
    created_at timestamp with time zone NOT NULL,
    expires_at timestamp with time zone NOT NULL,
    used_at timestamp with time zone
);

CREATE TABLE public.place_reads (
    tenant_id uuid NOT NULL,
    project_id uuid NOT NULL,
    target_kind text NOT NULL,
    target_id uuid NOT NULL,
    last_ok_at timestamp with time zone,
    last_ok_run uuid,
    last_error text,
    last_error_at timestamp with time zone,
    reads_ok integer DEFAULT 0 NOT NULL,
    reads_failed integer DEFAULT 0 NOT NULL,
    provider text,
    CONSTRAINT ck_place_reads_kind CHECK ((target_kind = ANY (ARRAY['link'::text, 'watched'::text, 'unplaced'::text])))
);

CREATE TABLE public.platform_settings (
    name text NOT NULL,
    value text,
    sealed bytea,
    updated_at timestamp with time zone NOT NULL,
    CONSTRAINT ck_platform_settings_name CHECK ((name ~ '^[A-Z][A-Z0-9_]{0,99}$'::text)),
    CONSTRAINT ck_platform_settings_one CHECK (((value IS NULL) <> (sealed IS NULL)))
);

CREATE TABLE public.korestra_quoted_shingles (
    tenant_id uuid NOT NULL,
    project_id uuid NOT NULL,
    hash bigint NOT NULL
);

CREATE TABLE public.korestra_writing_shingles (
    tenant_id uuid NOT NULL,
    hash bigint NOT NULL,
    writing_id uuid NOT NULL
);

CREATE TABLE public.korestra_writings (
    tenant_id uuid NOT NULL,
    project_id uuid NOT NULL,
    id uuid NOT NULL,
    kind text NOT NULL,
    origin jsonb DEFAULT '{}'::jsonb NOT NULL,
    created_at timestamp with time zone NOT NULL,
    shingles integer DEFAULT 0 NOT NULL,
    CONSTRAINT ck_korestra_writings_kind CHECK ((kind = ANY (ARRAY['chat_reply'::text, 'agent_reply'::text, 'chat_file'::text, 'write_back'::text, 'memory_document'::text])))
);

CREATE TABLE public.korestra_writings_backfill (
    tenant_id uuid NOT NULL,
    project_id uuid NOT NULL,
    queued_at timestamp with time zone NOT NULL
);

CREATE TABLE public.principal_groups (
    tenant_id uuid NOT NULL,
    principal_id uuid NOT NULL,
    group_name text NOT NULL,
    synced_at timestamp with time zone NOT NULL
);

CREATE TABLE public.principals (
    tenant_id uuid NOT NULL,
    id uuid NOT NULL,
    identity_ref text NOT NULL,
    role text DEFAULT 'owner'::text NOT NULL,
    status text DEFAULT 'active'::text NOT NULL,
    created_at timestamp with time zone NOT NULL,
    updated_at timestamp with time zone NOT NULL,
    subject text,
    email text,
    email_verified boolean DEFAULT false NOT NULL,
    display_name text,
    deprovisioned_at timestamp with time zone,
    account_id uuid
);

CREATE TABLE public.project_excludes (
    tenant_id uuid NOT NULL,
    project_id uuid NOT NULL,
    id uuid NOT NULL,
    url text NOT NULL,
    provider text NOT NULL,
    container text NOT NULL,
    kind text NOT NULL,
    page_id text,
    label text DEFAULT ''::text NOT NULL,
    created_by uuid,
    created_at timestamp with time zone NOT NULL,
    CONSTRAINT ck_project_excludes_provider CHECK ((provider = ANY (ARRAY['github'::text, 'jira'::text, 'confluence'::text, 'slack'::text, 'google_drive'::text, 'google_chat'::text, 'web'::text, 'mcp'::text])))
);

CREATE TABLE public.project_lifecycle (
    tenant_id uuid NOT NULL,
    project_id uuid NOT NULL,
    state text DEFAULT 'active'::text NOT NULL,
    changed_by text NOT NULL,
    reason text DEFAULT ''::text NOT NULL,
    archived_at timestamp with time zone,
    deleted_at timestamp with time zone,
    updated_at timestamp with time zone NOT NULL,
    CONSTRAINT ck_lifecycle_archived_at CHECK (((state <> 'archived'::text) OR (archived_at IS NOT NULL))),
    CONSTRAINT ck_lifecycle_deleted_at CHECK (((state <> 'deleted'::text) OR (deleted_at IS NOT NULL))),
    CONSTRAINT ck_lifecycle_state CHECK ((state = ANY (ARRAY['active'::text, 'archived'::text, 'deleted'::text])))
);

CREATE TABLE public.project_lifecycle_events (
    tenant_id uuid NOT NULL,
    project_id uuid NOT NULL,
    id uuid NOT NULL,
    from_state text NOT NULL,
    to_state text NOT NULL,
    changed_by text NOT NULL,
    reason text DEFAULT ''::text NOT NULL,
    occurred_at timestamp with time zone NOT NULL
);

CREATE TABLE public.project_links (
    tenant_id uuid NOT NULL,
    project_id uuid NOT NULL,
    id uuid NOT NULL,
    url text NOT NULL,
    provider text NOT NULL,
    container text NOT NULL,
    kind text NOT NULL,
    page_id text,
    label text DEFAULT ''::text NOT NULL,
    created_at timestamp with time zone NOT NULL,
    CONSTRAINT ck_project_links_provider CHECK ((provider = ANY (ARRAY['github'::text, 'jira'::text, 'confluence'::text, 'slack'::text, 'google_drive'::text, 'google_chat'::text, 'web'::text])))
);

CREATE TABLE public.project_memberships (
    tenant_id uuid NOT NULL,
    project_id uuid NOT NULL,
    principal_id uuid NOT NULL,
    role text NOT NULL,
    status text DEFAULT 'active'::text NOT NULL,
    granted_by uuid,
    created_at timestamp with time zone NOT NULL,
    updated_at timestamp with time zone NOT NULL,
    CONSTRAINT ck_pmembership_role CHECK ((role = ANY (ARRAY['project_admin'::text, 'reviewer'::text, 'contributor'::text, 'reader'::text]))),
    CONSTRAINT ck_pmembership_status CHECK ((status = ANY (ARRAY['active'::text, 'suspended'::text, 'deprovisioned'::text, 'invited'::text])))
);

CREATE TABLE public.project_search_profiles (
    tenant_id uuid NOT NULL,
    project_id uuid NOT NULL,
    input_hash text NOT NULL,
    names jsonb DEFAULT '[]'::jsonb NOT NULL,
    topics jsonb DEFAULT '[]'::jsonb NOT NULL,
    decided_by text NOT NULL,
    note text DEFAULT ''::text NOT NULL,
    model_id text,
    prompt_version text,
    reports jsonb DEFAULT '{}'::jsonb NOT NULL,
    created_at timestamp with time zone NOT NULL
);

CREATE TABLE public.project_secrets (
    tenant_id uuid NOT NULL,
    project_id uuid NOT NULL,
    name text NOT NULL,
    sealed bytea NOT NULL,
    updated_by uuid,
    updated_at timestamp with time zone NOT NULL,
    CONSTRAINT ck_project_secrets_name CHECK ((name ~ '^[A-Z][A-Z0-9_]{0,99}$'::text))
);

CREATE TABLE public.project_settings (
    tenant_id uuid NOT NULL,
    project_id uuid NOT NULL,
    name text NOT NULL,
    value text NOT NULL,
    updated_by uuid,
    updated_at timestamp with time zone NOT NULL,
    CONSTRAINT ck_project_settings_name CHECK ((name ~ '^[A-Z][A-Z0-9_]{0,99}$'::text))
);

CREATE TABLE public.project_variables (
    tenant_id uuid NOT NULL,
    project_id uuid DEFAULT '00000000-0000-0000-0000-000000000000'::uuid NOT NULL,
    name text NOT NULL,
    "position" integer DEFAULT 0 NOT NULL,
    secret boolean DEFAULT true NOT NULL,
    sealed bytea,
    updated_by uuid,
    updated_at timestamp with time zone NOT NULL,
    CONSTRAINT ck_project_variable_name CHECK ((name ~ '^[A-Za-z_][A-Za-z0-9_]{0,63}$'::text))
);

CREATE TABLE public.projects (
    tenant_id uuid NOT NULL,
    id uuid NOT NULL,
    name text NOT NULL,
    slug text NOT NULL,
    local_path text NOT NULL,
    inclusion_patterns jsonb DEFAULT '[]'::jsonb NOT NULL,
    exclusion_patterns jsonb DEFAULT '[]'::jsonb NOT NULL,
    archived boolean DEFAULT false NOT NULL,
    settings_version integer DEFAULT 1 NOT NULL,
    created_at timestamp with time zone NOT NULL,
    updated_at timestamp with time zone NOT NULL,
    description text DEFAULT ''::text NOT NULL,
    collect_mode text DEFAULT 'interval'::text NOT NULL,
    collect_every_minutes integer DEFAULT 60 NOT NULL,
    collect_at_minute_utc integer DEFAULT 0 NOT NULL,
    collect_timezone text DEFAULT 'UTC'::text NOT NULL,
    search_mode text DEFAULT 'links'::text NOT NULL,
    agent_instructions_always text DEFAULT ''::text NOT NULL,
    agent_instructions_next text DEFAULT ''::text NOT NULL,
    agent_instructions_next_at timestamp with time zone,
    learned_answering text DEFAULT ''::text NOT NULL,
    learned_collecting text DEFAULT ''::text NOT NULL,
    learned_at timestamp with time zone,
    learned_by_run uuid,
    CONSTRAINT ck_projects_collect_every CHECK (((collect_every_minutes >= 1) AND (collect_every_minutes <= 10080))),
    CONSTRAINT ck_projects_collect_minute CHECK (((collect_at_minute_utc >= 0) AND (collect_at_minute_utc <= 1439))),
    CONSTRAINT ck_projects_collect_mode CHECK ((collect_mode = ANY (ARRAY['interval'::text, 'daily'::text, 'off'::text]))),
    CONSTRAINT ck_projects_search_mode CHECK ((search_mode = ANY (ARRAY['links'::text, 'dynamic'::text])))
);

CREATE TABLE public.proposals (
    tenant_id uuid NOT NULL,
    project_id uuid NOT NULL,
    id uuid NOT NULL,
    proposal_version integer DEFAULT 1 NOT NULL,
    title text NOT NULL,
    description text NOT NULL,
    status text DEFAULT 'open'::text NOT NULL,
    owner_id uuid NOT NULL,
    created_at timestamp with time zone NOT NULL,
    updated_at timestamp with time zone NOT NULL,
    payload jsonb,
    auto_published_at timestamp with time zone,
    acknowledged_at timestamp with time zone,
    submission_id uuid
);

CREATE TABLE public.reference_entries (
    tenant_id uuid NOT NULL,
    project_id uuid NOT NULL,
    source_id uuid NOT NULL,
    revision_id uuid NOT NULL,
    entry_no integer NOT NULL,
    item_ref text NOT NULL,
    entry_kind text NOT NULL,
    history_key text,
    actor text,
    occurred_at timestamp with time zone,
    observed_at timestamp with time zone NOT NULL,
    superseded boolean DEFAULT false NOT NULL,
    body text NOT NULL,
    fts tsvector GENERATED ALWAYS AS (to_tsvector('english'::regconfig, body)) STORED,
    indexed_at timestamp with time zone NOT NULL,
    CONSTRAINT ck_reference_entries_kind CHECK ((entry_kind = ANY (ARRAY['content'::text, 'history'::text])))
);

CREATE TABLE public.reference_index_state (
    tenant_id uuid NOT NULL,
    project_id uuid NOT NULL,
    source_id uuid NOT NULL,
    revision_id uuid NOT NULL,
    entries integer NOT NULL,
    index_version integer NOT NULL,
    indexed_at timestamp with time zone NOT NULL
);

CREATE TABLE public.review_decisions (
    tenant_id uuid NOT NULL,
    project_id uuid NOT NULL,
    proposal_id uuid NOT NULL,
    id uuid NOT NULL,
    proposal_version integer NOT NULL,
    actor_id uuid NOT NULL,
    action text NOT NULL,
    rationale text NOT NULL,
    decided_at timestamp with time zone NOT NULL
);

CREATE TABLE public.review_routing (
    tenant_id uuid NOT NULL,
    project_id uuid NOT NULL,
    proposal_id uuid NOT NULL,
    fingerprint text NOT NULL,
    assignee text,
    first_seen_at timestamp with time zone NOT NULL,
    last_notified_at timestamp with time zone,
    notify_count integer DEFAULT 0 NOT NULL,
    snoozed_until timestamp with time zone,
    updated_at timestamp with time zone NOT NULL,
    CONSTRAINT ck_routing_notify_count CHECK ((notify_count >= 0))
);

CREATE TABLE public.review_submissions (
    tenant_id uuid NOT NULL,
    project_id uuid NOT NULL,
    id uuid NOT NULL,
    actor_id uuid NOT NULL,
    items jsonb NOT NULL,
    status text DEFAULT 'queued'::text NOT NULL,
    results jsonb DEFAULT '[]'::jsonb NOT NULL,
    memory_status text DEFAULT 'queued'::text NOT NULL,
    error text,
    created_at timestamp with time zone NOT NULL,
    started_at timestamp with time zone,
    finished_at timestamp with time zone,
    model text,
    model_calls integer DEFAULT 0 NOT NULL,
    input_tokens bigint DEFAULT 0 NOT NULL,
    cache_read_tokens bigint DEFAULT 0 NOT NULL,
    cache_write_tokens bigint DEFAULT 0 NOT NULL,
    output_tokens bigint DEFAULT 0 NOT NULL,
    cost_usd numeric(24,12),
    price_source text DEFAULT 'unknown'::text NOT NULL,
    CONSTRAINT ck_review_submissions_status CHECK ((status = ANY (ARRAY['queued'::text, 'applying'::text, 'applied'::text, 'failed'::text])))
);

CREATE TABLE public.reviewed_identity_links (
    tenant_id uuid NOT NULL,
    project_id uuid NOT NULL,
    id uuid NOT NULL,
    entity_a text NOT NULL,
    entity_b text NOT NULL,
    relation text NOT NULL,
    reviewed_by uuid NOT NULL,
    decided_at timestamp with time zone NOT NULL,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    CONSTRAINT chk_identity_links_distinct CHECK ((entity_a <> entity_b)),
    CONSTRAINT chk_identity_links_relation CHECK ((relation = ANY (ARRAY['merged'::text, 'split'::text])))
);

CREATE TABLE public.revision_distillations (
    tenant_id uuid NOT NULL,
    project_id uuid NOT NULL,
    revision_id uuid NOT NULL,
    status text NOT NULL,
    reason text,
    proposals_created integer DEFAULT 0 NOT NULL,
    claims_dropped integer DEFAULT 0 NOT NULL,
    model_id text,
    prompt_version text,
    distilled_at timestamp with time zone NOT NULL,
    CONSTRAINT ck_distill_status CHECK ((status = ANY (ARRAY['done'::text, 'skipped'::text, 'failed'::text])))
);

CREATE TABLE public.service_identities (
    tenant_id uuid NOT NULL,
    id uuid NOT NULL,
    name text NOT NULL,
    purpose text NOT NULL,
    source_kind text DEFAULT ''::text NOT NULL,
    token_sha256 text NOT NULL,
    status text DEFAULT 'active'::text NOT NULL,
    created_by uuid,
    created_at timestamp with time zone NOT NULL,
    rotated_at timestamp with time zone,
    revoked_at timestamp with time zone,
    CONSTRAINT ck_service_purpose CHECK ((purpose = ANY (ARRAY['collect'::text, 'worker'::text]))),
    CONSTRAINT ck_service_status CHECK ((status = ANY (ARRAY['active'::text, 'suspended'::text, 'deprovisioned'::text, 'invited'::text])))
);

CREATE TABLE public.set_aside_places (
    tenant_id uuid NOT NULL,
    project_id uuid NOT NULL,
    id uuid NOT NULL,
    provider text NOT NULL,
    kind text NOT NULL,
    container text NOT NULL,
    item text DEFAULT ''::text NOT NULL,
    url text NOT NULL,
    label text NOT NULL,
    verdict text DEFAULT 'set_aside'::text NOT NULL,
    reason text NOT NULL,
    decided_by text DEFAULT 'model'::text NOT NULL,
    run_id uuid,
    decided_at timestamp with time zone NOT NULL,
    CONSTRAINT ck_set_aside_places_by CHECK ((decided_by = ANY (ARRAY['model'::text, 'owner'::text]))),
    CONSTRAINT ck_set_aside_places_verdict CHECK ((verdict = ANY (ARRAY['set_aside'::text, 'put_back'::text])))
);

CREATE TABLE public.shared_sessions (
    tenant_id uuid NOT NULL,
    id uuid NOT NULL,
    principal_id uuid NOT NULL,
    token_sha256 text NOT NULL,
    issuer text NOT NULL,
    subject text NOT NULL,
    created_at timestamp with time zone NOT NULL,
    expires_at timestamp with time zone NOT NULL,
    revoked_at timestamp with time zone,
    last_seen_at timestamp with time zone
);

CREATE TABLE public.source_acls (
    tenant_id uuid NOT NULL,
    project_id uuid NOT NULL,
    source_id uuid NOT NULL,
    subject_kind text NOT NULL,
    subject_ref text NOT NULL,
    grant_kind text NOT NULL,
    provenance text DEFAULT 'unknown'::text NOT NULL,
    created_at timestamp with time zone NOT NULL,
    updated_at timestamp with time zone NOT NULL,
    CONSTRAINT ck_source_acl_grant CHECK ((grant_kind = ANY (ARRAY['read'::text, 'deny'::text]))),
    CONSTRAINT ck_source_acl_subject CHECK ((subject_kind = ANY (ARRAY['principal'::text, 'group'::text, 'everyone'::text])))
);

CREATE TABLE public.source_checkpoints (
    tenant_id uuid NOT NULL,
    project_id uuid NOT NULL,
    source_id uuid NOT NULL,
    cursor text NOT NULL,
    evidence_count bigint DEFAULT 0 NOT NULL,
    advanced_at timestamp with time zone NOT NULL
);

CREATE TABLE public.source_event_inbox (
    tenant_id uuid NOT NULL,
    project_id uuid NOT NULL,
    source_id uuid NOT NULL,
    id uuid NOT NULL,
    provider text NOT NULL,
    delivery_id text NOT NULL,
    dedupe_key text NOT NULL,
    event_type text DEFAULT ''::text NOT NULL,
    payload_digest text NOT NULL,
    verification text NOT NULL,
    process_state text DEFAULT 'pending'::text NOT NULL,
    refusal_reason text,
    received_at timestamp with time zone NOT NULL,
    verified_at timestamp with time zone,
    processed_at timestamp with time zone,
    CONSTRAINT ck_inbox_only_verified_processed CHECK (((process_state <> 'processed'::text) OR (verification = 'verified'::text))),
    CONSTRAINT ck_inbox_process_state CHECK ((process_state = ANY (ARRAY['pending'::text, 'processed'::text, 'refused'::text]))),
    CONSTRAINT ck_inbox_refusal_has_reason CHECK (((process_state <> 'refused'::text) OR (refusal_reason IS NOT NULL))),
    CONSTRAINT ck_inbox_verification CHECK ((verification = ANY (ARRAY['verified'::text, 'rejected'::text, 'unverifiable'::text])))
);

CREATE TABLE public.source_revisions (
    tenant_id uuid NOT NULL,
    project_id uuid NOT NULL,
    source_id uuid NOT NULL,
    id uuid NOT NULL,
    native_version text NOT NULL,
    item_ref text NOT NULL,
    content_hash text NOT NULL,
    event_timestamp timestamp with time zone,
    observed_timestamp timestamp with time zone NOT NULL,
    parent_revision_id uuid,
    object_ref text,
    metadata jsonb DEFAULT '{}'::jsonb NOT NULL,
    created_at timestamp with time zone NOT NULL
);

CREATE TABLE public.sources (
    tenant_id uuid NOT NULL,
    project_id uuid NOT NULL,
    id uuid NOT NULL,
    provider text NOT NULL,
    name text NOT NULL,
    account text DEFAULT ''::text NOT NULL,
    credential_ref text,
    config jsonb DEFAULT '{}'::jsonb NOT NULL,
    created_at timestamp with time zone NOT NULL,
    updated_at timestamp with time zone NOT NULL,
    visibility text DEFAULT 'personal'::text NOT NULL,
    audience_approved_at timestamp with time zone,
    audience_approved_by uuid,
    acl_mode text DEFAULT 'open'::text NOT NULL,
    review_by date,
    owner_principal_id uuid,
    sensitivity text DEFAULT 'internal'::text NOT NULL,
    CONSTRAINT ck_sources_acl_mode CHECK ((acl_mode = ANY (ARRAY['open'::text, 'restricted'::text]))),
    CONSTRAINT ck_sources_sensitivity CHECK ((sensitivity = ANY (ARRAY['public'::text, 'internal'::text, 'confidential'::text, 'restricted'::text]))),
    CONSTRAINT ck_sources_visibility CHECK ((visibility = ANY (ARRAY['personal'::text, 'shared'::text])))
);

CREATE TABLE public.stored_format (
    one boolean DEFAULT true NOT NULL,
    label text NOT NULL,
    CONSTRAINT ck_stored_format_label CHECK ((label ~ '^[a-z][a-z0-9]{0,31}$'::text)),
    CONSTRAINT ck_stored_format_one CHECK (one)
);

COMMENT ON TABLE public.stored_format IS 'The label this database''s stored formats carry, when its data was made under another one. No row: the default.';

CREATE TABLE public.tenant_policy (
    tenant_id uuid NOT NULL,
    policy_epoch bigint DEFAULT 1 NOT NULL,
    updated_at timestamp with time zone NOT NULL
);

CREATE TABLE public.tenants (
    id uuid NOT NULL,
    name text NOT NULL,
    slug text NOT NULL,
    mode text DEFAULT 'local'::text NOT NULL,
    region text DEFAULT 'local'::text NOT NULL,
    policy_version integer DEFAULT 1 NOT NULL,
    created_at timestamp with time zone NOT NULL,
    updated_at timestamp with time zone NOT NULL,
    shared_enabled boolean DEFAULT false NOT NULL,
    suspended_at timestamp with time zone,
    created_by_account uuid,
    platform_org boolean DEFAULT false NOT NULL
);

CREATE TABLE public.tool_switches (
    tenant_id uuid NOT NULL,
    tool text NOT NULL,
    enabled boolean NOT NULL,
    updated_by uuid,
    updated_at timestamp with time zone DEFAULT now() NOT NULL,
    project_id uuid DEFAULT '00000000-0000-0000-0000-000000000000'::uuid NOT NULL,
    CONSTRAINT ck_tool_switches_tool CHECK ((tool ~ '^[A-Za-z0-9_.-]{1,200}$'::text))
);

CREATE TABLE public.upload_receipts (
    tenant_id uuid NOT NULL,
    project_id uuid NOT NULL,
    id uuid NOT NULL,
    source_label text NOT NULL,
    declared_media_type text,
    detected_format text NOT NULL,
    raw_sha256 text NOT NULL,
    raw_len bigint NOT NULL,
    object_ref text NOT NULL,
    normalized_sha256 text NOT NULL,
    normalized_chars bigint NOT NULL,
    segment_count integer NOT NULL,
    active_content_stripped boolean NOT NULL,
    uncertain boolean NOT NULL,
    uncertainty_reason text,
    decoded_encoding text NOT NULL,
    observed_time timestamp with time zone NOT NULL,
    event_time timestamp with time zone,
    created_at timestamp with time zone NOT NULL
);

ALTER TABLE ONLY public.account_invites
    ADD CONSTRAINT account_invites_pkey PRIMARY KEY (id);

ALTER TABLE ONLY public.account_sessions
    ADD CONSTRAINT account_sessions_pkey PRIMARY KEY (id);

ALTER TABLE ONLY public.accounts
    ADD CONSTRAINT accounts_pkey PRIMARY KEY (id);

ALTER TABLE ONLY public.agent_checkpoints
    ADD CONSTRAINT agent_checkpoints_pkey PRIMARY KEY (tenant_id, project_id, agent, scope);

ALTER TABLE ONLY public.agent_feedback
    ADD CONSTRAINT agent_feedback_pkey PRIMARY KEY (tenant_id, project_id, id);

ALTER TABLE ONLY public.agent_kept
    ADD CONSTRAINT agent_kept_pkey PRIMARY KEY (tenant_id, project_id, revision_id);

ALTER TABLE ONLY public.agent_next_files
    ADD CONSTRAINT agent_next_files_pkey PRIMARY KEY (tenant_id, id);

ALTER TABLE ONLY public.agent_runs
    ADD CONSTRAINT agent_runs_pkey PRIMARY KEY (tenant_id, project_id, id);

ALTER TABLE ONLY public.agent_sources
    ADD CONSTRAINT agent_sources_pkey PRIMARY KEY (tenant_id, project_id, id);

ALTER TABLE ONLY public.agent_steps
    ADD CONSTRAINT agent_steps_pkey PRIMARY KEY (tenant_id, project_id, run_id, n);

ALTER TABLE ONLY public.brief_marks
    ADD CONSTRAINT brief_marks_pkey PRIMARY KEY (tenant_id, project_id, principal_id);

ALTER TABLE ONLY public.chat_actions
    ADD CONSTRAINT chat_actions_pkey PRIMARY KEY (tenant_id, project_id, id);

ALTER TABLE ONLY public.chat_attachments
    ADD CONSTRAINT chat_attachments_pkey PRIMARY KEY (tenant_id, project_id, id);

ALTER TABLE ONLY public.chat_files
    ADD CONSTRAINT chat_files_pkey PRIMARY KEY (tenant_id, project_id, session_id, id);

ALTER TABLE ONLY public.chat_messages
    ADD CONSTRAINT chat_messages_pkey PRIMARY KEY (tenant_id, project_id, session_id, seq);

ALTER TABLE ONLY public.chat_sessions
    ADD CONSTRAINT chat_sessions_pkey PRIMARY KEY (tenant_id, project_id, id);

ALTER TABLE ONLY public.claim_fts
    ADD CONSTRAINT claim_fts_pkey PRIMARY KEY (tenant_id, project_id, claim_id, claim_version);

ALTER TABLE ONLY public.claim_history
    ADD CONSTRAINT claim_history_pkey PRIMARY KEY (tenant_id, project_id, claim_id, claim_version);

ALTER TABLE ONLY public.claim_tombstones
    ADD CONSTRAINT claim_tombstones_pkey PRIMARY KEY (tenant_id, project_id, claim_id);

ALTER TABLE ONLY public.claims
    ADD CONSTRAINT claims_pkey PRIMARY KEY (tenant_id, project_id, id);

ALTER TABLE ONLY public.collection_jobs
    ADD CONSTRAINT collection_jobs_pkey PRIMARY KEY (tenant_id, project_id, source_id, id);

ALTER TABLE ONLY public.collection_schedules
    ADD CONSTRAINT collection_schedules_pkey PRIMARY KEY (tenant_id, project_id, source_id);

ALTER TABLE ONLY public.components
    ADD CONSTRAINT components_pkey PRIMARY KEY (tenant_id, project_id, id);

ALTER TABLE ONLY public.connection_secrets
    ADD CONSTRAINT connection_secrets_pkey PRIMARY KEY (tenant_id, provider, field);

ALTER TABLE ONLY public.connections
    ADD CONSTRAINT connections_pkey PRIMARY KEY (tenant_id, provider);

ALTER TABLE ONLY public.custom_agent_schedules
    ADD CONSTRAINT custom_agent_schedules_pkey PRIMARY KEY (tenant_id, project_id, id);

ALTER TABLE ONLY public.custom_agents
    ADD CONSTRAINT custom_agents_pkey PRIMARY KEY (tenant_id, project_id, id);

ALTER TABLE ONLY public.cutover_runs
    ADD CONSTRAINT cutover_runs_pkey PRIMARY KEY (tenant_id, id);

ALTER TABLE ONLY public.derivatives
    ADD CONSTRAINT derivatives_pkey PRIMARY KEY (tenant_id, project_id, id);

ALTER TABLE ONLY public.entity_aliases
    ADD CONSTRAINT entity_aliases_pkey PRIMARY KEY (tenant_id, project_id, id);

ALTER TABLE ONLY public.evidence_fts
    ADD CONSTRAINT evidence_fts_pkey PRIMARY KEY (tenant_id, project_id, revision_id);

ALTER TABLE ONLY public.evidence_links
    ADD CONSTRAINT evidence_links_pkey PRIMARY KEY (tenant_id, project_id, claim_id, id);

ALTER TABLE ONLY public.export_previews
    ADD CONSTRAINT export_previews_pkey PRIMARY KEY (tenant_id, project_id, id);

ALTER TABLE ONLY public.intent_checks
    ADD CONSTRAINT intent_checks_pkey PRIMARY KEY (tenant_id, project_id);

ALTER TABLE ONLY public.item_relevance
    ADD CONSTRAINT item_relevance_pkey PRIMARY KEY (tenant_id, project_id, source_id, item_ref);

ALTER TABLE ONLY public.job_stages
    ADD CONSTRAINT job_stages_pkey PRIMARY KEY (tenant_id, project_id, source_id, job_id, stage);

ALTER TABLE ONLY public.ledger_outbox
    ADD CONSTRAINT ledger_outbox_pkey PRIMARY KEY (tenant_id, project_id, id);

ALTER TABLE ONLY public.mcp_servers
    ADD CONSTRAINT mcp_servers_pkey PRIMARY KEY (tenant_id, project_id, name);

ALTER TABLE ONLY public.memberships
    ADD CONSTRAINT memberships_pkey PRIMARY KEY (tenant_id, principal_id);

ALTER TABLE ONLY public.memory_documents
    ADD CONSTRAINT memory_documents_pkey PRIMARY KEY (tenant_id, project_id, version);

ALTER TABLE ONLY public.memory_rebuilds
    ADD CONSTRAINT memory_rebuilds_pkey PRIMARY KEY (tenant_id, project_id, id);

ALTER TABLE ONLY public.memory_section_reviews
    ADD CONSTRAINT memory_section_reviews_pkey PRIMARY KEY (tenant_id, project_id, heading);

ALTER TABLE ONLY public.notifications
    ADD CONSTRAINT notifications_pkey PRIMARY KEY (tenant_id, project_id, id);

ALTER TABLE ONLY public.open_loops
    ADD CONSTRAINT open_loops_pkey PRIMARY KEY (tenant_id, project_id, id);

ALTER TABLE ONLY public.organization_settings
    ADD CONSTRAINT organization_settings_pkey PRIMARY KEY (tenant_id, name);

ALTER TABLE ONLY public.password_resets
    ADD CONSTRAINT password_resets_pkey PRIMARY KEY (id);

ALTER TABLE ONLY public.place_reads
    ADD CONSTRAINT place_reads_pkey PRIMARY KEY (tenant_id, project_id, target_kind, target_id);

ALTER TABLE ONLY public.platform_settings
    ADD CONSTRAINT platform_settings_pkey PRIMARY KEY (name);

ALTER TABLE ONLY public.korestra_quoted_shingles
    ADD CONSTRAINT korestra_quoted_shingles_pkey PRIMARY KEY (tenant_id, project_id, hash);

ALTER TABLE ONLY public.korestra_writing_shingles
    ADD CONSTRAINT korestra_writing_shingles_pkey PRIMARY KEY (tenant_id, hash, writing_id);

ALTER TABLE ONLY public.korestra_writings_backfill
    ADD CONSTRAINT korestra_writings_backfill_pkey PRIMARY KEY (tenant_id, project_id);

ALTER TABLE ONLY public.korestra_writings
    ADD CONSTRAINT korestra_writings_pkey PRIMARY KEY (tenant_id, id);

ALTER TABLE ONLY public.principal_groups
    ADD CONSTRAINT principal_groups_pkey PRIMARY KEY (tenant_id, principal_id, group_name);

ALTER TABLE ONLY public.principals
    ADD CONSTRAINT principals_pkey PRIMARY KEY (tenant_id, id);

ALTER TABLE ONLY public.project_excludes
    ADD CONSTRAINT project_excludes_pkey PRIMARY KEY (tenant_id, project_id, id);

ALTER TABLE ONLY public.project_lifecycle_events
    ADD CONSTRAINT project_lifecycle_events_pkey PRIMARY KEY (tenant_id, project_id, id);

ALTER TABLE ONLY public.project_lifecycle
    ADD CONSTRAINT project_lifecycle_pkey PRIMARY KEY (tenant_id, project_id);

ALTER TABLE ONLY public.project_links
    ADD CONSTRAINT project_links_pkey PRIMARY KEY (tenant_id, project_id, id);

ALTER TABLE ONLY public.project_memberships
    ADD CONSTRAINT project_memberships_pkey PRIMARY KEY (tenant_id, project_id, principal_id);

ALTER TABLE ONLY public.project_search_profiles
    ADD CONSTRAINT project_search_profiles_pkey PRIMARY KEY (tenant_id, project_id);

ALTER TABLE ONLY public.project_secrets
    ADD CONSTRAINT project_secrets_pkey PRIMARY KEY (tenant_id, project_id, name);

ALTER TABLE ONLY public.project_settings
    ADD CONSTRAINT project_settings_pkey PRIMARY KEY (tenant_id, project_id, name);

ALTER TABLE ONLY public.project_variables
    ADD CONSTRAINT project_variables_pkey PRIMARY KEY (tenant_id, project_id, name);

ALTER TABLE ONLY public.projects
    ADD CONSTRAINT projects_pkey PRIMARY KEY (tenant_id, id);

ALTER TABLE ONLY public.proposals
    ADD CONSTRAINT proposals_pkey PRIMARY KEY (tenant_id, project_id, id);

ALTER TABLE ONLY public.reference_entries
    ADD CONSTRAINT reference_entries_pkey PRIMARY KEY (tenant_id, project_id, revision_id, entry_no);

ALTER TABLE ONLY public.reference_index_state
    ADD CONSTRAINT reference_index_state_pkey PRIMARY KEY (tenant_id, project_id, revision_id);

ALTER TABLE ONLY public.review_decisions
    ADD CONSTRAINT review_decisions_pkey PRIMARY KEY (tenant_id, project_id, proposal_id, id);

ALTER TABLE ONLY public.review_routing
    ADD CONSTRAINT review_routing_pkey PRIMARY KEY (tenant_id, project_id, proposal_id);

ALTER TABLE ONLY public.review_submissions
    ADD CONSTRAINT review_submissions_pkey PRIMARY KEY (tenant_id, project_id, id);

ALTER TABLE ONLY public.reviewed_identity_links
    ADD CONSTRAINT reviewed_identity_links_pkey PRIMARY KEY (tenant_id, project_id, id);

ALTER TABLE ONLY public.revision_distillations
    ADD CONSTRAINT revision_distillations_pkey PRIMARY KEY (tenant_id, project_id, revision_id);

ALTER TABLE ONLY public.service_identities
    ADD CONSTRAINT service_identities_pkey PRIMARY KEY (tenant_id, id);

ALTER TABLE ONLY public.set_aside_places
    ADD CONSTRAINT set_aside_places_pkey PRIMARY KEY (tenant_id, project_id, id);

ALTER TABLE ONLY public.shared_sessions
    ADD CONSTRAINT shared_sessions_pkey PRIMARY KEY (tenant_id, id);

ALTER TABLE ONLY public.source_acls
    ADD CONSTRAINT source_acls_pkey PRIMARY KEY (tenant_id, project_id, source_id, subject_kind, subject_ref);

ALTER TABLE ONLY public.source_checkpoints
    ADD CONSTRAINT source_checkpoints_pkey PRIMARY KEY (tenant_id, project_id, source_id);

ALTER TABLE ONLY public.source_event_inbox
    ADD CONSTRAINT source_event_inbox_pkey PRIMARY KEY (tenant_id, project_id, source_id, id);

ALTER TABLE ONLY public.source_revisions
    ADD CONSTRAINT source_revisions_pkey PRIMARY KEY (tenant_id, project_id, source_id, id);

ALTER TABLE ONLY public.sources
    ADD CONSTRAINT sources_pkey PRIMARY KEY (tenant_id, project_id, id);

ALTER TABLE ONLY public.stored_format
    ADD CONSTRAINT stored_format_pkey PRIMARY KEY (one);

ALTER TABLE ONLY public.tenant_policy
    ADD CONSTRAINT tenant_policy_pkey PRIMARY KEY (tenant_id);

ALTER TABLE ONLY public.tenants
    ADD CONSTRAINT tenants_pkey PRIMARY KEY (id);

ALTER TABLE ONLY public.tenants
    ADD CONSTRAINT tenants_slug_key UNIQUE (slug);

ALTER TABLE ONLY public.tool_switches
    ADD CONSTRAINT tool_switches_pkey PRIMARY KEY (tenant_id, project_id, tool);

ALTER TABLE ONLY public.upload_receipts
    ADD CONSTRAINT upload_receipts_pkey PRIMARY KEY (tenant_id, project_id, id);

ALTER TABLE ONLY public.account_invites
    ADD CONSTRAINT uq_account_invite_token UNIQUE (token_sha256);

ALTER TABLE ONLY public.account_sessions
    ADD CONSTRAINT uq_account_session_token UNIQUE (token_sha256);

ALTER TABLE ONLY public.components
    ADD CONSTRAINT uq_components_slug UNIQUE (tenant_id, project_id, slug);

ALTER TABLE ONLY public.custom_agents
    ADD CONSTRAINT uq_custom_agent_name UNIQUE (tenant_id, project_id, name);

ALTER TABLE ONLY public.entity_aliases
    ADD CONSTRAINT uq_entity_aliases_ref_alias UNIQUE (tenant_id, project_id, entity_ref, alias);

ALTER TABLE ONLY public.memberships
    ADD CONSTRAINT uq_membership_tenant_subject UNIQUE (tenant_id, issuer, subject);

ALTER TABLE ONLY public.password_resets
    ADD CONSTRAINT uq_password_reset_token UNIQUE (token_sha256);

ALTER TABLE ONLY public.principals
    ADD CONSTRAINT uq_principals_identity UNIQUE (tenant_id, identity_ref);

ALTER TABLE ONLY public.projects
    ADD CONSTRAINT uq_projects_tenant_slug UNIQUE (tenant_id, slug);

ALTER TABLE ONLY public.service_identities
    ADD CONSTRAINT uq_service_token UNIQUE (token_sha256);

ALTER TABLE ONLY public.shared_sessions
    ADD CONSTRAINT uq_session_token UNIQUE (token_sha256);

ALTER TABLE ONLY public.source_revisions
    ADD CONSTRAINT uq_source_revisions_identity UNIQUE (tenant_id, project_id, source_id, item_ref, native_version);

ALTER TABLE ONLY public.upload_receipts
    ADD CONSTRAINT uq_upload_receipt_object UNIQUE (tenant_id, project_id, object_ref);

CREATE INDEX idx_account_invites_org ON public.account_invites USING btree (org_id);

CREATE INDEX idx_account_sessions_account ON public.account_sessions USING btree (account_id);

CREATE INDEX idx_agent_next_files_project ON public.agent_next_files USING btree (tenant_id, project_id, created_at);

CREATE INDEX idx_agent_runs_latest ON public.agent_runs USING btree (tenant_id, project_id, started_at DESC);

CREATE INDEX idx_chat_attachments_message ON public.chat_attachments USING btree (tenant_id, project_id, session_id, seq);

CREATE INDEX idx_chat_attachments_unsent ON public.chat_attachments USING btree (tenant_id, principal_id, created_at) WHERE (session_id IS NULL);

CREATE INDEX idx_chat_files_message ON public.chat_files USING btree (tenant_id, project_id, session_id, seq);

CREATE INDEX idx_chat_messages_citations ON public.chat_messages USING gin (citations jsonb_path_ops);

CREATE INDEX idx_chat_sessions_agent ON public.chat_sessions USING btree (tenant_id, project_id, agent_id, updated_at DESC) WHERE (agent_id IS NOT NULL);

CREATE INDEX idx_chat_sessions_owner ON public.chat_sessions USING btree (tenant_id, project_id, principal_id, updated_at DESC);

CREATE INDEX idx_claim_fts_scope ON public.claim_fts USING btree (tenant_id, project_id, review_status, lifecycle);

CREATE INDEX idx_claim_fts_tsvec ON public.claim_fts USING gin (fts);

CREATE INDEX idx_claim_history_effective ON public.claim_history USING btree (tenant_id, project_id, claim_id, effective_from);

CREATE INDEX idx_claim_history_known ON public.claim_history USING btree (tenant_id, project_id, claim_id, known_at);

CREATE INDEX idx_claims_status ON public.claims USING btree (tenant_id, project_id, status);

CREATE INDEX idx_cutover_state ON public.cutover_runs USING btree (tenant_id, state);

CREATE INDEX idx_derivatives_epoch ON public.derivatives USING btree (tenant_id, policy_epoch);

CREATE INDEX idx_distill_status ON public.revision_distillations USING btree (tenant_id, project_id, status);

CREATE INDEX idx_evidence_fts_claim ON public.evidence_fts USING btree (tenant_id, project_id, claim_id);

CREATE INDEX idx_evidence_fts_tsvec ON public.evidence_fts USING gin (fts);

CREATE INDEX idx_export_previews_scope ON public.export_previews USING btree (tenant_id, project_id, created_at DESC);

CREATE INDEX idx_inbox_pending ON public.source_event_inbox USING btree (tenant_id, project_id, source_id, process_state, received_at);

CREATE INDEX idx_item_relevance_container ON public.item_relevance USING btree (tenant_id, project_id, source_id, container, verdict);

CREATE INDEX idx_jobs_claimable ON public.collection_jobs USING btree (state, lease_expires_at, scheduled_for);

CREATE INDEX idx_lifecycle_events_scope ON public.project_lifecycle_events USING btree (tenant_id, project_id, occurred_at DESC);

CREATE INDEX idx_memberships_status ON public.memberships USING btree (tenant_id, status);

CREATE INDEX idx_notifications_recent ON public.notifications USING btree (tenant_id, project_id, created_at DESC);

CREATE INDEX idx_outbox_published ON public.ledger_outbox USING btree (published, created_at);

CREATE INDEX idx_pmemberships_principal ON public.project_memberships USING btree (tenant_id, principal_id);

CREATE INDEX idx_korestra_quoted_shingles_hash ON public.korestra_quoted_shingles USING btree (tenant_id, hash);

CREATE INDEX idx_korestra_writing_shingles_writing ON public.korestra_writing_shingles USING btree (tenant_id, writing_id);

CREATE INDEX idx_korestra_writings_project ON public.korestra_writings USING btree (tenant_id, project_id, created_at);

CREATE INDEX idx_principals_tenant_id ON public.principals USING btree (tenant_id, id);

CREATE INDEX idx_projects_tenant_slug ON public.projects USING btree (tenant_id, slug);

CREATE INDEX idx_proposals_status ON public.proposals USING btree (tenant_id, project_id, status);

CREATE INDEX idx_reference_entries_fts ON public.reference_entries USING gin (fts);

CREATE INDEX idx_reference_entries_item ON public.reference_entries USING btree (tenant_id, project_id, source_id, item_ref, entry_kind);

CREATE INDEX idx_review_submissions_pending ON public.review_submissions USING btree (tenant_id, project_id, status, created_at);

CREATE INDEX idx_revisions_content_hash ON public.source_revisions USING btree (content_hash);

CREATE INDEX idx_revisions_source ON public.source_revisions USING btree (tenant_id, project_id, source_id);

CREATE INDEX idx_routing_age ON public.review_routing USING btree (tenant_id, project_id, first_seen_at);

CREATE INDEX idx_sessions_expiry ON public.shared_sessions USING btree (expires_at);

CREATE INDEX idx_sessions_principal ON public.shared_sessions USING btree (tenant_id, principal_id);

CREATE INDEX idx_source_acls_subject ON public.source_acls USING btree (tenant_id, subject_kind, subject_ref);

CREATE INDEX idx_upload_receipts_project ON public.upload_receipts USING btree (tenant_id, project_id, observed_time DESC);

CREATE UNIQUE INDEX uq_accounts_email ON public.accounts USING btree (email);

CREATE UNIQUE INDEX uq_inbox_dedupe ON public.source_event_inbox USING btree (tenant_id, project_id, source_id, dedupe_key);

CREATE UNIQUE INDEX uq_jobs_active_per_source ON public.collection_jobs USING btree (tenant_id, project_id, source_id) WHERE (state = ANY (ARRAY['queued'::text, 'running'::text]));

CREATE UNIQUE INDEX uq_jobs_slot ON public.collection_jobs USING btree (tenant_id, project_id, source_id, scheduled_for);

CREATE UNIQUE INDEX uq_principals_account ON public.principals USING btree (tenant_id, account_id) WHERE (account_id IS NOT NULL);

CREATE UNIQUE INDEX uq_project_excludes_target ON public.project_excludes USING btree (tenant_id, project_id, provider, container, COALESCE(page_id, ''::text));

CREATE UNIQUE INDEX uq_project_links_target ON public.project_links USING btree (tenant_id, project_id, provider, container, COALESCE(page_id, ''::text));

CREATE UNIQUE INDEX uq_reference_entries_history ON public.reference_entries USING btree (tenant_id, project_id, source_id, item_ref, history_key) WHERE (history_key IS NOT NULL);

CREATE UNIQUE INDEX uq_routing_fingerprint ON public.review_routing USING btree (tenant_id, project_id, fingerprint);

CREATE UNIQUE INDEX ux_agent_feedback_open_key ON public.agent_feedback USING btree (tenant_id, project_id, key) WHERE (status = 'open'::text);

CREATE UNIQUE INDEX ux_agent_sources_place ON public.agent_sources USING btree (tenant_id, project_id, provider, lower(container), item);

CREATE UNIQUE INDEX ux_set_aside_places_place ON public.set_aside_places USING btree (tenant_id, project_id, provider, lower(container), item);

CREATE TRIGGER trg_projects_drop_scoped_rows AFTER DELETE ON public.projects FOR EACH ROW EXECUTE FUNCTION public.korestra_drop_project_scoped_rows();

CREATE TRIGGER trg_sources_enable_connector AFTER INSERT ON public.sources FOR EACH ROW EXECUTE FUNCTION public.korestra_source_enables_connector();

ALTER TABLE ONLY public.account_invites
    ADD CONSTRAINT account_invites_invited_by_account_fkey FOREIGN KEY (invited_by_account) REFERENCES public.accounts(id) ON DELETE SET NULL;

ALTER TABLE ONLY public.account_invites
    ADD CONSTRAINT account_invites_used_by_account_fkey FOREIGN KEY (used_by_account) REFERENCES public.accounts(id) ON DELETE SET NULL;

ALTER TABLE ONLY public.account_sessions
    ADD CONSTRAINT account_sessions_account_id_fkey FOREIGN KEY (account_id) REFERENCES public.accounts(id) ON DELETE CASCADE;

ALTER TABLE ONLY public.connection_secrets
    ADD CONSTRAINT connection_secrets_tenant_id_fkey FOREIGN KEY (tenant_id) REFERENCES public.tenants(id) ON DELETE CASCADE;

ALTER TABLE ONLY public.connections
    ADD CONSTRAINT connections_tenant_id_fkey FOREIGN KEY (tenant_id) REFERENCES public.tenants(id) ON DELETE CASCADE;

ALTER TABLE ONLY public.agent_checkpoints
    ADD CONSTRAINT fk_agent_checkpoints_project FOREIGN KEY (tenant_id, project_id) REFERENCES public.projects(tenant_id, id) ON DELETE CASCADE;

ALTER TABLE ONLY public.agent_feedback
    ADD CONSTRAINT fk_agent_feedback_project FOREIGN KEY (tenant_id, project_id) REFERENCES public.projects(tenant_id, id) ON DELETE CASCADE;

ALTER TABLE ONLY public.agent_kept
    ADD CONSTRAINT fk_agent_kept_revision FOREIGN KEY (tenant_id, project_id, source_id, revision_id) REFERENCES public.source_revisions(tenant_id, project_id, source_id, id) ON DELETE CASCADE;

ALTER TABLE ONLY public.agent_next_files
    ADD CONSTRAINT fk_agent_next_files_project FOREIGN KEY (tenant_id, project_id) REFERENCES public.projects(tenant_id, id) ON DELETE CASCADE;

ALTER TABLE ONLY public.agent_runs
    ADD CONSTRAINT fk_agent_runs_project FOREIGN KEY (tenant_id, project_id) REFERENCES public.projects(tenant_id, id) ON DELETE CASCADE;

ALTER TABLE ONLY public.agent_sources
    ADD CONSTRAINT fk_agent_sources_project FOREIGN KEY (tenant_id, project_id) REFERENCES public.projects(tenant_id, id) ON DELETE CASCADE;

ALTER TABLE ONLY public.agent_steps
    ADD CONSTRAINT fk_agent_steps_run FOREIGN KEY (tenant_id, project_id, run_id) REFERENCES public.agent_runs(tenant_id, project_id, id) ON DELETE CASCADE;

ALTER TABLE ONLY public.brief_marks
    ADD CONSTRAINT fk_brief_marks_project FOREIGN KEY (tenant_id, project_id) REFERENCES public.projects(tenant_id, id) ON DELETE CASCADE;

ALTER TABLE ONLY public.chat_actions
    ADD CONSTRAINT fk_chat_actions_project FOREIGN KEY (tenant_id, project_id) REFERENCES public.projects(tenant_id, id) ON DELETE CASCADE;

ALTER TABLE ONLY public.chat_attachments
    ADD CONSTRAINT fk_chat_attachments_session FOREIGN KEY (tenant_id, project_id, session_id) REFERENCES public.chat_sessions(tenant_id, project_id, id) ON DELETE CASCADE;

ALTER TABLE ONLY public.chat_files
    ADD CONSTRAINT fk_chat_files_session FOREIGN KEY (tenant_id, project_id, session_id) REFERENCES public.chat_sessions(tenant_id, project_id, id) ON DELETE CASCADE;

ALTER TABLE ONLY public.chat_messages
    ADD CONSTRAINT fk_chat_messages_session FOREIGN KEY (tenant_id, project_id, session_id) REFERENCES public.chat_sessions(tenant_id, project_id, id) ON DELETE CASCADE;

ALTER TABLE ONLY public.chat_sessions
    ADD CONSTRAINT fk_chat_sessions_agent FOREIGN KEY (tenant_id, project_id, agent_id) REFERENCES public.custom_agents(tenant_id, project_id, id) ON DELETE CASCADE;

ALTER TABLE ONLY public.chat_sessions
    ADD CONSTRAINT fk_chat_sessions_project FOREIGN KEY (tenant_id, project_id) REFERENCES public.projects(tenant_id, id) ON DELETE CASCADE;

ALTER TABLE ONLY public.source_checkpoints
    ADD CONSTRAINT fk_checkpoint_source FOREIGN KEY (tenant_id, project_id, source_id) REFERENCES public.sources(tenant_id, project_id, id) ON DELETE CASCADE;

ALTER TABLE ONLY public.claim_fts
    ADD CONSTRAINT fk_claim_fts_claim FOREIGN KEY (tenant_id, project_id, claim_id) REFERENCES public.claims(tenant_id, project_id, id) ON DELETE CASCADE;

ALTER TABLE ONLY public.claim_history
    ADD CONSTRAINT fk_claim_history_actor FOREIGN KEY (tenant_id, recorded_by) REFERENCES public.principals(tenant_id, id) ON DELETE CASCADE;

ALTER TABLE ONLY public.claim_history
    ADD CONSTRAINT fk_claim_history_claim FOREIGN KEY (tenant_id, project_id, claim_id) REFERENCES public.claims(tenant_id, project_id, id) ON DELETE CASCADE;

ALTER TABLE ONLY public.claims
    ADD CONSTRAINT fk_claims_project FOREIGN KEY (tenant_id, project_id) REFERENCES public.projects(tenant_id, id) ON DELETE CASCADE;

ALTER TABLE ONLY public.components
    ADD CONSTRAINT fk_components_project FOREIGN KEY (tenant_id, project_id) REFERENCES public.projects(tenant_id, id) ON DELETE CASCADE;

ALTER TABLE ONLY public.custom_agent_schedules
    ADD CONSTRAINT fk_custom_agent_schedules_agent FOREIGN KEY (tenant_id, project_id, agent_id) REFERENCES public.custom_agents(tenant_id, project_id, id) ON DELETE CASCADE;

ALTER TABLE ONLY public.custom_agents
    ADD CONSTRAINT fk_custom_agents_project FOREIGN KEY (tenant_id, project_id) REFERENCES public.projects(tenant_id, id) ON DELETE CASCADE;

ALTER TABLE ONLY public.cutover_runs
    ADD CONSTRAINT fk_cutover_tenant FOREIGN KEY (tenant_id) REFERENCES public.tenants(id) ON DELETE CASCADE;

ALTER TABLE ONLY public.derivatives
    ADD CONSTRAINT fk_derivatives_project FOREIGN KEY (tenant_id, project_id) REFERENCES public.projects(tenant_id, id) ON DELETE CASCADE;

ALTER TABLE ONLY public.revision_distillations
    ADD CONSTRAINT fk_distill_project FOREIGN KEY (tenant_id, project_id) REFERENCES public.projects(tenant_id, id) ON DELETE CASCADE;

ALTER TABLE ONLY public.entity_aliases
    ADD CONSTRAINT fk_entity_aliases_project FOREIGN KEY (tenant_id, project_id) REFERENCES public.projects(tenant_id, id) ON DELETE CASCADE;

ALTER TABLE ONLY public.entity_aliases
    ADD CONSTRAINT fk_entity_aliases_reviewer FOREIGN KEY (tenant_id, reviewed_by) REFERENCES public.principals(tenant_id, id) ON DELETE CASCADE;

ALTER TABLE ONLY public.evidence_links
    ADD CONSTRAINT fk_evidence_claim FOREIGN KEY (tenant_id, project_id, claim_id) REFERENCES public.claims(tenant_id, project_id, id) ON DELETE CASCADE;

ALTER TABLE ONLY public.evidence_fts
    ADD CONSTRAINT fk_evidence_fts_claim FOREIGN KEY (tenant_id, project_id, claim_id) REFERENCES public.claims(tenant_id, project_id, id) ON DELETE CASCADE;

ALTER TABLE ONLY public.evidence_fts
    ADD CONSTRAINT fk_evidence_fts_revision FOREIGN KEY (tenant_id, project_id, source_id, revision_id) REFERENCES public.source_revisions(tenant_id, project_id, source_id, id) ON DELETE CASCADE;

ALTER TABLE ONLY public.evidence_links
    ADD CONSTRAINT fk_evidence_revision FOREIGN KEY (tenant_id, project_id, source_id, revision_id) REFERENCES public.source_revisions(tenant_id, project_id, source_id, id) ON DELETE CASCADE;

ALTER TABLE ONLY public.export_previews
    ADD CONSTRAINT fk_export_project FOREIGN KEY (tenant_id, project_id) REFERENCES public.projects(tenant_id, id) ON DELETE CASCADE;

ALTER TABLE ONLY public.reviewed_identity_links
    ADD CONSTRAINT fk_identity_links_project FOREIGN KEY (tenant_id, project_id) REFERENCES public.projects(tenant_id, id) ON DELETE CASCADE;

ALTER TABLE ONLY public.reviewed_identity_links
    ADD CONSTRAINT fk_identity_links_reviewer FOREIGN KEY (tenant_id, reviewed_by) REFERENCES public.principals(tenant_id, id) ON DELETE CASCADE;

ALTER TABLE ONLY public.source_event_inbox
    ADD CONSTRAINT fk_inbox_source FOREIGN KEY (tenant_id, project_id, source_id) REFERENCES public.sources(tenant_id, project_id, id) ON DELETE CASCADE;

ALTER TABLE ONLY public.intent_checks
    ADD CONSTRAINT fk_intent_checks_project FOREIGN KEY (tenant_id, project_id) REFERENCES public.projects(tenant_id, id) ON DELETE CASCADE;

ALTER TABLE ONLY public.item_relevance
    ADD CONSTRAINT fk_item_relevance_project FOREIGN KEY (tenant_id, project_id) REFERENCES public.projects(tenant_id, id) ON DELETE CASCADE;

ALTER TABLE ONLY public.collection_jobs
    ADD CONSTRAINT fk_job_source FOREIGN KEY (tenant_id, project_id, source_id) REFERENCES public.sources(tenant_id, project_id, id) ON DELETE CASCADE;

ALTER TABLE ONLY public.project_lifecycle_events
    ADD CONSTRAINT fk_lifecycle_event_project FOREIGN KEY (tenant_id, project_id) REFERENCES public.projects(tenant_id, id) ON DELETE CASCADE;

ALTER TABLE ONLY public.project_lifecycle
    ADD CONSTRAINT fk_lifecycle_project FOREIGN KEY (tenant_id, project_id) REFERENCES public.projects(tenant_id, id) ON DELETE CASCADE;

ALTER TABLE ONLY public.memberships
    ADD CONSTRAINT fk_membership_principal FOREIGN KEY (tenant_id, principal_id) REFERENCES public.principals(tenant_id, id) ON DELETE CASCADE;

ALTER TABLE ONLY public.memory_documents
    ADD CONSTRAINT fk_memory_documents_project FOREIGN KEY (tenant_id, project_id) REFERENCES public.projects(tenant_id, id) ON DELETE CASCADE;

ALTER TABLE ONLY public.memory_rebuilds
    ADD CONSTRAINT fk_memory_rebuilds_project FOREIGN KEY (tenant_id, project_id) REFERENCES public.projects(tenant_id, id) ON DELETE CASCADE;

ALTER TABLE ONLY public.memory_section_reviews
    ADD CONSTRAINT fk_memory_section_reviews_project FOREIGN KEY (tenant_id, project_id) REFERENCES public.projects(tenant_id, id) ON DELETE CASCADE;

ALTER TABLE ONLY public.notifications
    ADD CONSTRAINT fk_notifications_project FOREIGN KEY (tenant_id, project_id) REFERENCES public.projects(tenant_id, id) ON DELETE CASCADE;

ALTER TABLE ONLY public.open_loops
    ADD CONSTRAINT fk_open_loops_project FOREIGN KEY (tenant_id, project_id) REFERENCES public.projects(tenant_id, id) ON DELETE CASCADE;

ALTER TABLE ONLY public.ledger_outbox
    ADD CONSTRAINT fk_outbox_project FOREIGN KEY (tenant_id, project_id) REFERENCES public.projects(tenant_id, id) ON DELETE CASCADE;

ALTER TABLE ONLY public.place_reads
    ADD CONSTRAINT fk_place_reads_project FOREIGN KEY (tenant_id, project_id) REFERENCES public.projects(tenant_id, id) ON DELETE CASCADE;

ALTER TABLE ONLY public.project_memberships
    ADD CONSTRAINT fk_pmembership_principal FOREIGN KEY (tenant_id, principal_id) REFERENCES public.principals(tenant_id, id) ON DELETE CASCADE;

ALTER TABLE ONLY public.project_memberships
    ADD CONSTRAINT fk_pmembership_project FOREIGN KEY (tenant_id, project_id) REFERENCES public.projects(tenant_id, id) ON DELETE CASCADE;

ALTER TABLE ONLY public.korestra_quoted_shingles
    ADD CONSTRAINT fk_korestra_quoted_shingles_project FOREIGN KEY (tenant_id, project_id) REFERENCES public.projects(tenant_id, id) ON DELETE CASCADE;

ALTER TABLE ONLY public.korestra_writing_shingles
    ADD CONSTRAINT fk_korestra_writing_shingles_writing FOREIGN KEY (tenant_id, writing_id) REFERENCES public.korestra_writings(tenant_id, id) ON DELETE CASCADE;

ALTER TABLE ONLY public.korestra_writings_backfill
    ADD CONSTRAINT fk_korestra_writings_backfill_project FOREIGN KEY (tenant_id, project_id) REFERENCES public.projects(tenant_id, id) ON DELETE CASCADE;

ALTER TABLE ONLY public.korestra_writings
    ADD CONSTRAINT fk_korestra_writings_project FOREIGN KEY (tenant_id, project_id) REFERENCES public.projects(tenant_id, id) ON DELETE CASCADE;

ALTER TABLE ONLY public.principal_groups
    ADD CONSTRAINT fk_principal_groups_principal FOREIGN KEY (tenant_id, principal_id) REFERENCES public.principals(tenant_id, id) ON DELETE CASCADE;

ALTER TABLE ONLY public.principals
    ADD CONSTRAINT fk_principals_tenant FOREIGN KEY (tenant_id) REFERENCES public.tenants(id) ON DELETE CASCADE;

ALTER TABLE ONLY public.project_excludes
    ADD CONSTRAINT fk_project_excludes_project FOREIGN KEY (tenant_id, project_id) REFERENCES public.projects(tenant_id, id) ON DELETE CASCADE;

ALTER TABLE ONLY public.project_links
    ADD CONSTRAINT fk_project_links_project FOREIGN KEY (tenant_id, project_id) REFERENCES public.projects(tenant_id, id) ON DELETE CASCADE;

ALTER TABLE ONLY public.project_search_profiles
    ADD CONSTRAINT fk_project_search_profiles_project FOREIGN KEY (tenant_id, project_id) REFERENCES public.projects(tenant_id, id) ON DELETE CASCADE;

ALTER TABLE ONLY public.project_secrets
    ADD CONSTRAINT fk_project_secrets_project FOREIGN KEY (tenant_id, project_id) REFERENCES public.projects(tenant_id, id) ON DELETE CASCADE;

ALTER TABLE ONLY public.project_settings
    ADD CONSTRAINT fk_project_settings_project FOREIGN KEY (tenant_id, project_id) REFERENCES public.projects(tenant_id, id) ON DELETE CASCADE;

ALTER TABLE ONLY public.projects
    ADD CONSTRAINT fk_projects_tenant FOREIGN KEY (tenant_id) REFERENCES public.tenants(id) ON DELETE CASCADE;

ALTER TABLE ONLY public.proposals
    ADD CONSTRAINT fk_proposals_owner FOREIGN KEY (tenant_id, owner_id) REFERENCES public.principals(tenant_id, id) ON DELETE CASCADE;

ALTER TABLE ONLY public.proposals
    ADD CONSTRAINT fk_proposals_project FOREIGN KEY (tenant_id, project_id) REFERENCES public.projects(tenant_id, id) ON DELETE CASCADE;

ALTER TABLE ONLY public.reference_entries
    ADD CONSTRAINT fk_reference_entries_revision FOREIGN KEY (tenant_id, project_id, source_id, revision_id) REFERENCES public.source_revisions(tenant_id, project_id, source_id, id) ON DELETE CASCADE;

ALTER TABLE ONLY public.reference_index_state
    ADD CONSTRAINT fk_reference_index_state_revision FOREIGN KEY (tenant_id, project_id, source_id, revision_id) REFERENCES public.source_revisions(tenant_id, project_id, source_id, id) ON DELETE CASCADE;

ALTER TABLE ONLY public.review_submissions
    ADD CONSTRAINT fk_review_submissions_actor FOREIGN KEY (tenant_id, actor_id) REFERENCES public.principals(tenant_id, id) ON DELETE CASCADE;

ALTER TABLE ONLY public.review_submissions
    ADD CONSTRAINT fk_review_submissions_project FOREIGN KEY (tenant_id, project_id) REFERENCES public.projects(tenant_id, id) ON DELETE CASCADE;

ALTER TABLE ONLY public.review_decisions
    ADD CONSTRAINT fk_reviews_actor FOREIGN KEY (tenant_id, actor_id) REFERENCES public.principals(tenant_id, id) ON DELETE CASCADE;

ALTER TABLE ONLY public.review_decisions
    ADD CONSTRAINT fk_reviews_proposal FOREIGN KEY (tenant_id, project_id, proposal_id) REFERENCES public.proposals(tenant_id, project_id, id) ON DELETE CASCADE;

ALTER TABLE ONLY public.source_revisions
    ADD CONSTRAINT fk_revisions_parent FOREIGN KEY (tenant_id, project_id, source_id, parent_revision_id) REFERENCES public.source_revisions(tenant_id, project_id, source_id, id) ON DELETE SET NULL;

ALTER TABLE ONLY public.source_revisions
    ADD CONSTRAINT fk_revisions_source FOREIGN KEY (tenant_id, project_id, source_id) REFERENCES public.sources(tenant_id, project_id, id) ON DELETE CASCADE;

ALTER TABLE ONLY public.review_routing
    ADD CONSTRAINT fk_routing_project FOREIGN KEY (tenant_id, project_id) REFERENCES public.projects(tenant_id, id) ON DELETE CASCADE;

ALTER TABLE ONLY public.collection_schedules
    ADD CONSTRAINT fk_sched_source FOREIGN KEY (tenant_id, project_id, source_id) REFERENCES public.sources(tenant_id, project_id, id) ON DELETE CASCADE;

ALTER TABLE ONLY public.service_identities
    ADD CONSTRAINT fk_service_tenant FOREIGN KEY (tenant_id) REFERENCES public.tenants(id) ON DELETE CASCADE;

ALTER TABLE ONLY public.shared_sessions
    ADD CONSTRAINT fk_session_principal FOREIGN KEY (tenant_id, principal_id) REFERENCES public.principals(tenant_id, id) ON DELETE CASCADE;

ALTER TABLE ONLY public.set_aside_places
    ADD CONSTRAINT fk_set_aside_places_project FOREIGN KEY (tenant_id, project_id) REFERENCES public.projects(tenant_id, id) ON DELETE CASCADE;

ALTER TABLE ONLY public.source_acls
    ADD CONSTRAINT fk_source_acls_source FOREIGN KEY (tenant_id, project_id, source_id) REFERENCES public.sources(tenant_id, project_id, id) ON DELETE CASCADE;

ALTER TABLE ONLY public.sources
    ADD CONSTRAINT fk_sources_project FOREIGN KEY (tenant_id, project_id) REFERENCES public.projects(tenant_id, id) ON DELETE CASCADE;

ALTER TABLE ONLY public.job_stages
    ADD CONSTRAINT fk_stage_job FOREIGN KEY (tenant_id, project_id, source_id, job_id) REFERENCES public.collection_jobs(tenant_id, project_id, source_id, id) ON DELETE CASCADE;

ALTER TABLE ONLY public.tenant_policy
    ADD CONSTRAINT fk_tenant_policy_tenant FOREIGN KEY (tenant_id) REFERENCES public.tenants(id) ON DELETE CASCADE;

ALTER TABLE ONLY public.upload_receipts
    ADD CONSTRAINT fk_upload_receipt_project FOREIGN KEY (tenant_id, project_id) REFERENCES public.projects(tenant_id, id) ON DELETE CASCADE;

ALTER TABLE ONLY public.mcp_servers
    ADD CONSTRAINT mcp_servers_tenant_id_fkey FOREIGN KEY (tenant_id) REFERENCES public.tenants(id) ON DELETE CASCADE;

ALTER TABLE ONLY public.organization_settings
    ADD CONSTRAINT organization_settings_tenant_id_fkey FOREIGN KEY (tenant_id) REFERENCES public.tenants(id) ON DELETE CASCADE;

ALTER TABLE ONLY public.password_resets
    ADD CONSTRAINT password_resets_account_id_fkey FOREIGN KEY (account_id) REFERENCES public.accounts(id) ON DELETE CASCADE;

ALTER TABLE ONLY public.password_resets
    ADD CONSTRAINT password_resets_created_by_account_fkey FOREIGN KEY (created_by_account) REFERENCES public.accounts(id) ON DELETE SET NULL;

ALTER TABLE ONLY public.project_variables
    ADD CONSTRAINT project_variables_tenant_id_fkey FOREIGN KEY (tenant_id) REFERENCES public.tenants(id) ON DELETE CASCADE;

ALTER TABLE ONLY public.tool_switches
    ADD CONSTRAINT tool_switches_tenant_id_fkey FOREIGN KEY (tenant_id) REFERENCES public.tenants(id) ON DELETE CASCADE;

ALTER TABLE public.agent_checkpoints ENABLE ROW LEVEL SECURITY;

ALTER TABLE public.agent_feedback ENABLE ROW LEVEL SECURITY;

ALTER TABLE public.agent_kept ENABLE ROW LEVEL SECURITY;

ALTER TABLE public.agent_next_files ENABLE ROW LEVEL SECURITY;

ALTER TABLE public.agent_runs ENABLE ROW LEVEL SECURITY;

ALTER TABLE public.agent_sources ENABLE ROW LEVEL SECURITY;

ALTER TABLE public.agent_steps ENABLE ROW LEVEL SECURITY;

ALTER TABLE public.brief_marks ENABLE ROW LEVEL SECURITY;

ALTER TABLE public.chat_actions ENABLE ROW LEVEL SECURITY;

ALTER TABLE public.chat_attachments ENABLE ROW LEVEL SECURITY;

ALTER TABLE public.chat_files ENABLE ROW LEVEL SECURITY;

ALTER TABLE public.chat_messages ENABLE ROW LEVEL SECURITY;

ALTER TABLE public.chat_sessions ENABLE ROW LEVEL SECURITY;

ALTER TABLE public.claim_fts ENABLE ROW LEVEL SECURITY;

ALTER TABLE public.claim_history ENABLE ROW LEVEL SECURITY;

ALTER TABLE public.claim_tombstones ENABLE ROW LEVEL SECURITY;

ALTER TABLE public.claims ENABLE ROW LEVEL SECURITY;

ALTER TABLE public.collection_jobs ENABLE ROW LEVEL SECURITY;

ALTER TABLE public.collection_schedules ENABLE ROW LEVEL SECURITY;

ALTER TABLE public.components ENABLE ROW LEVEL SECURITY;

ALTER TABLE public.connection_secrets ENABLE ROW LEVEL SECURITY;

ALTER TABLE public.connections ENABLE ROW LEVEL SECURITY;

ALTER TABLE public.custom_agent_schedules ENABLE ROW LEVEL SECURITY;

ALTER TABLE public.custom_agents ENABLE ROW LEVEL SECURITY;

ALTER TABLE public.cutover_runs ENABLE ROW LEVEL SECURITY;

ALTER TABLE public.derivatives ENABLE ROW LEVEL SECURITY;

ALTER TABLE public.entity_aliases ENABLE ROW LEVEL SECURITY;

ALTER TABLE public.evidence_fts ENABLE ROW LEVEL SECURITY;

ALTER TABLE public.evidence_links ENABLE ROW LEVEL SECURITY;

ALTER TABLE public.export_previews ENABLE ROW LEVEL SECURITY;

ALTER TABLE public.intent_checks ENABLE ROW LEVEL SECURITY;

ALTER TABLE public.item_relevance ENABLE ROW LEVEL SECURITY;

ALTER TABLE public.job_stages ENABLE ROW LEVEL SECURITY;

ALTER TABLE public.ledger_outbox ENABLE ROW LEVEL SECURITY;

ALTER TABLE public.mcp_servers ENABLE ROW LEVEL SECURITY;

ALTER TABLE public.memberships ENABLE ROW LEVEL SECURITY;

ALTER TABLE public.memory_documents ENABLE ROW LEVEL SECURITY;

ALTER TABLE public.memory_rebuilds ENABLE ROW LEVEL SECURITY;

ALTER TABLE public.memory_section_reviews ENABLE ROW LEVEL SECURITY;

ALTER TABLE public.notifications ENABLE ROW LEVEL SECURITY;

ALTER TABLE public.open_loops ENABLE ROW LEVEL SECURITY;

ALTER TABLE public.organization_settings ENABLE ROW LEVEL SECURITY;

ALTER TABLE public.place_reads ENABLE ROW LEVEL SECURITY;

ALTER TABLE public.korestra_quoted_shingles ENABLE ROW LEVEL SECURITY;

CREATE POLICY korestra_tenant_isolation ON public.agent_checkpoints USING ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid)) WITH CHECK ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid));

CREATE POLICY korestra_tenant_isolation ON public.agent_feedback USING ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid)) WITH CHECK ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid));

CREATE POLICY korestra_tenant_isolation ON public.agent_kept USING ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid)) WITH CHECK ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid));

CREATE POLICY korestra_tenant_isolation ON public.agent_next_files USING ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid)) WITH CHECK ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid));

CREATE POLICY korestra_tenant_isolation ON public.agent_runs USING ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid)) WITH CHECK ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid));

CREATE POLICY korestra_tenant_isolation ON public.agent_sources USING ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid)) WITH CHECK ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid));

CREATE POLICY korestra_tenant_isolation ON public.agent_steps USING ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid)) WITH CHECK ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid));

CREATE POLICY korestra_tenant_isolation ON public.brief_marks USING ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid)) WITH CHECK ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid));

CREATE POLICY korestra_tenant_isolation ON public.chat_actions USING ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid)) WITH CHECK ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid));

CREATE POLICY korestra_tenant_isolation ON public.chat_attachments USING ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid)) WITH CHECK ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid));

CREATE POLICY korestra_tenant_isolation ON public.chat_files USING ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid)) WITH CHECK ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid));

CREATE POLICY korestra_tenant_isolation ON public.chat_messages USING ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid)) WITH CHECK ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid));

CREATE POLICY korestra_tenant_isolation ON public.chat_sessions USING ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid)) WITH CHECK ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid));

CREATE POLICY korestra_tenant_isolation ON public.claim_fts USING ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid)) WITH CHECK ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid));

CREATE POLICY korestra_tenant_isolation ON public.claim_history USING ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid)) WITH CHECK ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid));

CREATE POLICY korestra_tenant_isolation ON public.claim_tombstones USING ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid)) WITH CHECK ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid));

CREATE POLICY korestra_tenant_isolation ON public.claims USING ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid)) WITH CHECK ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid));

CREATE POLICY korestra_tenant_isolation ON public.collection_jobs USING ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid)) WITH CHECK ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid));

CREATE POLICY korestra_tenant_isolation ON public.collection_schedules USING ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid)) WITH CHECK ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid));

CREATE POLICY korestra_tenant_isolation ON public.components USING ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid)) WITH CHECK ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid));

CREATE POLICY korestra_tenant_isolation ON public.connection_secrets USING ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid)) WITH CHECK ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid));

CREATE POLICY korestra_tenant_isolation ON public.connections USING ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid)) WITH CHECK ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid));

CREATE POLICY korestra_tenant_isolation ON public.custom_agent_schedules USING ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid)) WITH CHECK ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid));

CREATE POLICY korestra_tenant_isolation ON public.custom_agents USING ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid)) WITH CHECK ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid));

CREATE POLICY korestra_tenant_isolation ON public.cutover_runs USING ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid)) WITH CHECK ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid));

CREATE POLICY korestra_tenant_isolation ON public.derivatives USING ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid)) WITH CHECK ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid));

CREATE POLICY korestra_tenant_isolation ON public.entity_aliases USING ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid)) WITH CHECK ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid));

CREATE POLICY korestra_tenant_isolation ON public.evidence_fts USING ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid)) WITH CHECK ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid));

CREATE POLICY korestra_tenant_isolation ON public.evidence_links USING ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid)) WITH CHECK ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid));

CREATE POLICY korestra_tenant_isolation ON public.export_previews USING ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid)) WITH CHECK ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid));

CREATE POLICY korestra_tenant_isolation ON public.intent_checks USING ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid)) WITH CHECK ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid));

CREATE POLICY korestra_tenant_isolation ON public.item_relevance USING ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid)) WITH CHECK ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid));

CREATE POLICY korestra_tenant_isolation ON public.job_stages USING ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid)) WITH CHECK ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid));

CREATE POLICY korestra_tenant_isolation ON public.ledger_outbox USING ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid)) WITH CHECK ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid));

CREATE POLICY korestra_tenant_isolation ON public.mcp_servers USING ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid)) WITH CHECK ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid));

CREATE POLICY korestra_tenant_isolation ON public.memberships USING ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid)) WITH CHECK ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid));

CREATE POLICY korestra_tenant_isolation ON public.memory_documents USING ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid)) WITH CHECK ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid));

CREATE POLICY korestra_tenant_isolation ON public.memory_rebuilds USING ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid)) WITH CHECK ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid));

CREATE POLICY korestra_tenant_isolation ON public.memory_section_reviews USING ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid)) WITH CHECK ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid));

CREATE POLICY korestra_tenant_isolation ON public.notifications USING ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid)) WITH CHECK ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid));

CREATE POLICY korestra_tenant_isolation ON public.open_loops USING ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid)) WITH CHECK ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid));

CREATE POLICY korestra_tenant_isolation ON public.organization_settings USING ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid)) WITH CHECK ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid));

CREATE POLICY korestra_tenant_isolation ON public.place_reads USING ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid)) WITH CHECK ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid));

CREATE POLICY korestra_tenant_isolation ON public.korestra_quoted_shingles USING ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid)) WITH CHECK ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid));

CREATE POLICY korestra_tenant_isolation ON public.korestra_writing_shingles USING ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid)) WITH CHECK ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid));

CREATE POLICY korestra_tenant_isolation ON public.korestra_writings USING ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid)) WITH CHECK ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid));

CREATE POLICY korestra_tenant_isolation ON public.korestra_writings_backfill USING ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid)) WITH CHECK ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid));

CREATE POLICY korestra_tenant_isolation ON public.principal_groups USING ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid)) WITH CHECK ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid));

CREATE POLICY korestra_tenant_isolation ON public.principals USING ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid)) WITH CHECK ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid));

CREATE POLICY korestra_tenant_isolation ON public.project_excludes USING ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid)) WITH CHECK ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid));

CREATE POLICY korestra_tenant_isolation ON public.project_lifecycle USING ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid)) WITH CHECK ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid));

CREATE POLICY korestra_tenant_isolation ON public.project_lifecycle_events USING ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid)) WITH CHECK ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid));

CREATE POLICY korestra_tenant_isolation ON public.project_links USING ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid)) WITH CHECK ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid));

CREATE POLICY korestra_tenant_isolation ON public.project_memberships USING ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid)) WITH CHECK ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid));

CREATE POLICY korestra_tenant_isolation ON public.project_search_profiles USING ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid)) WITH CHECK ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid));

CREATE POLICY korestra_tenant_isolation ON public.project_secrets USING ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid)) WITH CHECK ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid));

CREATE POLICY korestra_tenant_isolation ON public.project_settings USING ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid)) WITH CHECK ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid));

CREATE POLICY korestra_tenant_isolation ON public.project_variables USING ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid)) WITH CHECK ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid));

CREATE POLICY korestra_tenant_isolation ON public.projects USING ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid)) WITH CHECK ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid));

CREATE POLICY korestra_tenant_isolation ON public.proposals USING ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid)) WITH CHECK ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid));

CREATE POLICY korestra_tenant_isolation ON public.reference_entries USING ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid)) WITH CHECK ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid));

CREATE POLICY korestra_tenant_isolation ON public.reference_index_state USING ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid)) WITH CHECK ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid));

CREATE POLICY korestra_tenant_isolation ON public.review_decisions USING ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid)) WITH CHECK ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid));

CREATE POLICY korestra_tenant_isolation ON public.review_routing USING ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid)) WITH CHECK ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid));

CREATE POLICY korestra_tenant_isolation ON public.review_submissions USING ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid)) WITH CHECK ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid));

CREATE POLICY korestra_tenant_isolation ON public.reviewed_identity_links USING ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid)) WITH CHECK ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid));

CREATE POLICY korestra_tenant_isolation ON public.revision_distillations USING ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid)) WITH CHECK ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid));

CREATE POLICY korestra_tenant_isolation ON public.service_identities USING ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid)) WITH CHECK ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid));

CREATE POLICY korestra_tenant_isolation ON public.set_aside_places USING ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid)) WITH CHECK ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid));

CREATE POLICY korestra_tenant_isolation ON public.shared_sessions USING ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid)) WITH CHECK ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid));

CREATE POLICY korestra_tenant_isolation ON public.source_acls USING ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid)) WITH CHECK ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid));

CREATE POLICY korestra_tenant_isolation ON public.source_checkpoints USING ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid)) WITH CHECK ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid));

CREATE POLICY korestra_tenant_isolation ON public.source_event_inbox USING ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid)) WITH CHECK ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid));

CREATE POLICY korestra_tenant_isolation ON public.source_revisions USING ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid)) WITH CHECK ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid));

CREATE POLICY korestra_tenant_isolation ON public.sources USING ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid)) WITH CHECK ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid));

CREATE POLICY korestra_tenant_isolation ON public.tenant_policy USING ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid)) WITH CHECK ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid));

CREATE POLICY korestra_tenant_isolation ON public.tenants USING ((id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid)) WITH CHECK ((id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid));

CREATE POLICY korestra_tenant_isolation ON public.tool_switches USING ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid)) WITH CHECK ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid));

CREATE POLICY korestra_tenant_isolation ON public.upload_receipts USING ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid)) WITH CHECK ((tenant_id = (NULLIF(current_setting('korestra.tenant_id'::text, true), ''::text))::uuid));

ALTER TABLE public.korestra_writing_shingles ENABLE ROW LEVEL SECURITY;

ALTER TABLE public.korestra_writings ENABLE ROW LEVEL SECURITY;

ALTER TABLE public.korestra_writings_backfill ENABLE ROW LEVEL SECURITY;

ALTER TABLE public.principal_groups ENABLE ROW LEVEL SECURITY;

ALTER TABLE public.principals ENABLE ROW LEVEL SECURITY;

ALTER TABLE public.project_excludes ENABLE ROW LEVEL SECURITY;

ALTER TABLE public.project_lifecycle ENABLE ROW LEVEL SECURITY;

ALTER TABLE public.project_lifecycle_events ENABLE ROW LEVEL SECURITY;

ALTER TABLE public.project_links ENABLE ROW LEVEL SECURITY;

ALTER TABLE public.project_memberships ENABLE ROW LEVEL SECURITY;

ALTER TABLE public.project_search_profiles ENABLE ROW LEVEL SECURITY;

ALTER TABLE public.project_secrets ENABLE ROW LEVEL SECURITY;

ALTER TABLE public.project_settings ENABLE ROW LEVEL SECURITY;

ALTER TABLE public.project_variables ENABLE ROW LEVEL SECURITY;

ALTER TABLE public.projects ENABLE ROW LEVEL SECURITY;

ALTER TABLE public.proposals ENABLE ROW LEVEL SECURITY;

ALTER TABLE public.reference_entries ENABLE ROW LEVEL SECURITY;

ALTER TABLE public.reference_index_state ENABLE ROW LEVEL SECURITY;

ALTER TABLE public.review_decisions ENABLE ROW LEVEL SECURITY;

ALTER TABLE public.review_routing ENABLE ROW LEVEL SECURITY;

ALTER TABLE public.review_submissions ENABLE ROW LEVEL SECURITY;

ALTER TABLE public.reviewed_identity_links ENABLE ROW LEVEL SECURITY;

ALTER TABLE public.revision_distillations ENABLE ROW LEVEL SECURITY;

ALTER TABLE public.service_identities ENABLE ROW LEVEL SECURITY;

ALTER TABLE public.set_aside_places ENABLE ROW LEVEL SECURITY;

ALTER TABLE public.shared_sessions ENABLE ROW LEVEL SECURITY;

ALTER TABLE public.source_acls ENABLE ROW LEVEL SECURITY;

ALTER TABLE public.source_checkpoints ENABLE ROW LEVEL SECURITY;

ALTER TABLE public.source_event_inbox ENABLE ROW LEVEL SECURITY;

ALTER TABLE public.source_revisions ENABLE ROW LEVEL SECURITY;

ALTER TABLE public.sources ENABLE ROW LEVEL SECURITY;

ALTER TABLE public.tenant_policy ENABLE ROW LEVEL SECURITY;

ALTER TABLE public.tenants ENABLE ROW LEVEL SECURITY;

ALTER TABLE public.tool_switches ENABLE ROW LEVEL SECURITY;

ALTER TABLE public.upload_receipts ENABLE ROW LEVEL SECURITY;

GRANT USAGE ON SCHEMA public TO korestra_app;
GRANT USAGE ON SCHEMA public TO korestra_platform;

GRANT ALL ON FUNCTION public.korestra_account_memberships(p_account uuid) TO korestra_app;
GRANT ALL ON FUNCTION public.korestra_account_memberships(p_account uuid) TO korestra_platform;

GRANT ALL ON FUNCTION public.korestra_active_tenants() TO korestra_app;
GRANT ALL ON FUNCTION public.korestra_active_tenants() TO korestra_platform;

GRANT ALL ON FUNCTION public.korestra_claim_in_scope(t uuid, p uuid, c uuid) TO korestra_app;
GRANT ALL ON FUNCTION public.korestra_claim_in_scope(t uuid, p uuid, c uuid) TO korestra_platform;

GRANT ALL ON FUNCTION public.korestra_drop_project_scoped_rows() TO korestra_platform;

GRANT ALL ON FUNCTION public.korestra_list_orgs() TO korestra_app;
GRANT ALL ON FUNCTION public.korestra_list_orgs() TO korestra_platform;

GRANT ALL ON FUNCTION public.korestra_org_by_id(p_id uuid) TO korestra_app;
GRANT ALL ON FUNCTION public.korestra_org_by_id(p_id uuid) TO korestra_platform;

GRANT ALL ON FUNCTION public.korestra_org_by_slug(p_slug text) TO korestra_app;
GRANT ALL ON FUNCTION public.korestra_org_by_slug(p_slug text) TO korestra_platform;

GRANT ALL ON FUNCTION public.korestra_scope_enforced() TO korestra_app;
GRANT ALL ON FUNCTION public.korestra_scope_enforced() TO korestra_platform;

GRANT ALL ON FUNCTION public.korestra_shared_tenant() TO korestra_app;
GRANT ALL ON FUNCTION public.korestra_shared_tenant() TO korestra_platform;

GRANT ALL ON FUNCTION public.korestra_source_enables_connector() TO korestra_platform;

GRANT ALL ON FUNCTION public.korestra_source_scope() TO korestra_app;
GRANT ALL ON FUNCTION public.korestra_source_scope() TO korestra_platform;

GRANT SELECT,INSERT,DELETE,UPDATE ON TABLE public.account_invites TO korestra_platform;

GRANT SELECT,INSERT,DELETE,UPDATE ON TABLE public.account_sessions TO korestra_platform;

GRANT SELECT,INSERT,DELETE,UPDATE ON TABLE public.accounts TO korestra_platform;

GRANT SELECT,INSERT,DELETE,UPDATE ON TABLE public.agent_checkpoints TO korestra_app;

GRANT SELECT,INSERT,DELETE,UPDATE ON TABLE public.agent_feedback TO korestra_app;

GRANT SELECT,INSERT,DELETE,UPDATE ON TABLE public.agent_kept TO korestra_app;

GRANT SELECT,INSERT,DELETE,UPDATE ON TABLE public.agent_next_files TO korestra_app;

GRANT SELECT,INSERT,DELETE,UPDATE ON TABLE public.agent_runs TO korestra_app;

GRANT SELECT,INSERT,DELETE,UPDATE ON TABLE public.agent_sources TO korestra_app;

GRANT SELECT,INSERT,DELETE,UPDATE ON TABLE public.agent_steps TO korestra_app;

GRANT SELECT,INSERT,DELETE,UPDATE ON TABLE public.brief_marks TO korestra_app;

GRANT SELECT,INSERT,DELETE,UPDATE ON TABLE public.chat_actions TO korestra_app;

GRANT SELECT,INSERT,DELETE,UPDATE ON TABLE public.chat_attachments TO korestra_app;

GRANT SELECT,INSERT,DELETE,UPDATE ON TABLE public.chat_files TO korestra_app;

GRANT SELECT,INSERT,DELETE,UPDATE ON TABLE public.chat_messages TO korestra_app;

GRANT SELECT,INSERT,DELETE,UPDATE ON TABLE public.chat_sessions TO korestra_app;

GRANT SELECT,INSERT,DELETE,UPDATE ON TABLE public.claim_fts TO korestra_app;

GRANT SELECT,INSERT,DELETE,UPDATE ON TABLE public.claim_history TO korestra_app;

GRANT SELECT,INSERT,DELETE,UPDATE ON TABLE public.claim_tombstones TO korestra_app;

GRANT SELECT,INSERT,DELETE,UPDATE ON TABLE public.claims TO korestra_app;

GRANT SELECT,INSERT,DELETE,UPDATE ON TABLE public.collection_jobs TO korestra_app;

GRANT SELECT,INSERT,DELETE,UPDATE ON TABLE public.collection_schedules TO korestra_app;

GRANT SELECT,INSERT,DELETE,UPDATE ON TABLE public.components TO korestra_app;

GRANT SELECT,INSERT,DELETE,UPDATE ON TABLE public.connection_secrets TO korestra_app;

GRANT SELECT,INSERT,DELETE,UPDATE ON TABLE public.connections TO korestra_app;

GRANT SELECT,INSERT,DELETE,UPDATE ON TABLE public.custom_agent_schedules TO korestra_app;

GRANT SELECT,INSERT,DELETE,UPDATE ON TABLE public.custom_agents TO korestra_app;

GRANT SELECT,INSERT,DELETE,UPDATE ON TABLE public.cutover_runs TO korestra_app;

GRANT SELECT,INSERT,DELETE,UPDATE ON TABLE public.derivatives TO korestra_app;

GRANT SELECT,INSERT,DELETE,UPDATE ON TABLE public.entity_aliases TO korestra_app;

GRANT SELECT,INSERT,DELETE,UPDATE ON TABLE public.evidence_fts TO korestra_app;

GRANT SELECT,INSERT,DELETE,UPDATE ON TABLE public.evidence_links TO korestra_app;

GRANT SELECT,INSERT,DELETE,UPDATE ON TABLE public.export_previews TO korestra_app;

GRANT SELECT,INSERT,DELETE,UPDATE ON TABLE public.intent_checks TO korestra_app;

GRANT SELECT,INSERT,DELETE,UPDATE ON TABLE public.item_relevance TO korestra_app;

GRANT SELECT,INSERT,DELETE,UPDATE ON TABLE public.job_stages TO korestra_app;

GRANT SELECT,INSERT,DELETE,UPDATE ON TABLE public.ledger_outbox TO korestra_app;

GRANT SELECT,INSERT,DELETE,UPDATE ON TABLE public.mcp_servers TO korestra_app;

GRANT SELECT,INSERT,DELETE,UPDATE ON TABLE public.memberships TO korestra_app;

GRANT SELECT,INSERT,DELETE,UPDATE ON TABLE public.memory_documents TO korestra_app;

GRANT SELECT,INSERT,DELETE,UPDATE ON TABLE public.memory_rebuilds TO korestra_app;

GRANT SELECT,INSERT,DELETE,UPDATE ON TABLE public.memory_section_reviews TO korestra_app;

GRANT SELECT,INSERT,DELETE,UPDATE ON TABLE public.notifications TO korestra_app;

GRANT SELECT,INSERT,DELETE,UPDATE ON TABLE public.open_loops TO korestra_app;

GRANT SELECT,INSERT,DELETE,UPDATE ON TABLE public.organization_settings TO korestra_app;

GRANT SELECT,INSERT,DELETE,UPDATE ON TABLE public.password_resets TO korestra_platform;

GRANT SELECT,INSERT,DELETE,UPDATE ON TABLE public.place_reads TO korestra_app;

GRANT SELECT,INSERT,DELETE,UPDATE ON TABLE public.platform_settings TO korestra_platform;

GRANT SELECT,INSERT,DELETE,UPDATE ON TABLE public.korestra_quoted_shingles TO korestra_app;

GRANT SELECT,INSERT,DELETE,UPDATE ON TABLE public.korestra_writing_shingles TO korestra_app;

GRANT SELECT,INSERT,DELETE,UPDATE ON TABLE public.korestra_writings TO korestra_app;

GRANT SELECT,INSERT,DELETE,UPDATE ON TABLE public.korestra_writings_backfill TO korestra_app;

GRANT SELECT,INSERT,DELETE,UPDATE ON TABLE public.principal_groups TO korestra_app;

GRANT SELECT,INSERT,DELETE,UPDATE ON TABLE public.principals TO korestra_app;

GRANT SELECT,INSERT,DELETE,UPDATE ON TABLE public.project_excludes TO korestra_app;

GRANT SELECT,INSERT,DELETE,UPDATE ON TABLE public.project_lifecycle TO korestra_app;

GRANT SELECT,INSERT,DELETE,UPDATE ON TABLE public.project_lifecycle_events TO korestra_app;

GRANT SELECT,INSERT,DELETE,UPDATE ON TABLE public.project_links TO korestra_app;

GRANT SELECT,INSERT,DELETE,UPDATE ON TABLE public.project_memberships TO korestra_app;

GRANT SELECT,INSERT,DELETE,UPDATE ON TABLE public.project_search_profiles TO korestra_app;

GRANT SELECT,INSERT,DELETE,UPDATE ON TABLE public.project_secrets TO korestra_app;

GRANT SELECT,INSERT,DELETE,UPDATE ON TABLE public.project_settings TO korestra_app;

GRANT SELECT,INSERT,DELETE,UPDATE ON TABLE public.project_variables TO korestra_app;

GRANT SELECT,INSERT,DELETE,UPDATE ON TABLE public.projects TO korestra_app;

GRANT SELECT,INSERT,DELETE,UPDATE ON TABLE public.proposals TO korestra_app;

GRANT SELECT,INSERT,DELETE,UPDATE ON TABLE public.reference_entries TO korestra_app;

GRANT SELECT,INSERT,DELETE,UPDATE ON TABLE public.reference_index_state TO korestra_app;

GRANT SELECT,INSERT,DELETE,UPDATE ON TABLE public.review_decisions TO korestra_app;

GRANT SELECT,INSERT,DELETE,UPDATE ON TABLE public.review_routing TO korestra_app;

GRANT SELECT,INSERT,DELETE,UPDATE ON TABLE public.review_submissions TO korestra_app;

GRANT SELECT,INSERT,DELETE,UPDATE ON TABLE public.reviewed_identity_links TO korestra_app;

GRANT SELECT,INSERT,DELETE,UPDATE ON TABLE public.revision_distillations TO korestra_app;

GRANT SELECT,INSERT,DELETE,UPDATE ON TABLE public.service_identities TO korestra_app;

GRANT SELECT,INSERT,DELETE,UPDATE ON TABLE public.set_aside_places TO korestra_app;

GRANT SELECT,INSERT,DELETE,UPDATE ON TABLE public.shared_sessions TO korestra_app;

GRANT SELECT,INSERT,DELETE,UPDATE ON TABLE public.source_acls TO korestra_app;

GRANT SELECT,INSERT,DELETE,UPDATE ON TABLE public.source_checkpoints TO korestra_app;

GRANT SELECT,INSERT,DELETE,UPDATE ON TABLE public.source_event_inbox TO korestra_app;

GRANT SELECT,INSERT,DELETE,UPDATE ON TABLE public.source_revisions TO korestra_app;

GRANT SELECT,INSERT,DELETE,UPDATE ON TABLE public.sources TO korestra_app;

GRANT SELECT,INSERT,DELETE,UPDATE ON TABLE public.tenant_policy TO korestra_app;

GRANT SELECT ON TABLE public.stored_format TO korestra_app;
GRANT SELECT ON TABLE public.stored_format TO korestra_platform;
GRANT SELECT,INSERT,DELETE,UPDATE ON TABLE public.tenants TO korestra_app;

GRANT SELECT,INSERT,DELETE,UPDATE ON TABLE public.tool_switches TO korestra_app;

GRANT SELECT,INSERT,DELETE,UPDATE ON TABLE public.upload_receipts TO korestra_app;

-- Hybrid RAG projection, conversion state, and embedding usage metering.
CREATE TABLE public.project_rag_state (
    tenant_id uuid NOT NULL,
    project_id uuid NOT NULL,
    mode text NOT NULL DEFAULT 'raw',
    status text NOT NULL DEFAULT 'idle',
    target_mode text,
    embedding_model text,
    embedding_provider text,
    embedding_dim integer,
    active_job_id uuid,
    total_items integer NOT NULL DEFAULT 0,
    processed_items integer NOT NULL DEFAULT 0,
    embedded_items integer NOT NULL DEFAULT 0,
    failed_items integer NOT NULL DEFAULT 0,
    detail text NOT NULL DEFAULT '',
    error text,
    started_at timestamp with time zone,
    finished_at timestamp with time zone,
    updated_at timestamp with time zone NOT NULL DEFAULT NOW(),
    PRIMARY KEY (tenant_id, project_id),
    CONSTRAINT ck_project_rag_mode CHECK (mode IN ('raw', 'rag')),
    CONSTRAINT ck_project_rag_status CHECK (status IN ('idle', 'converting_to_rag', 'converting_to_raw', 'failed')),
    CONSTRAINT ck_project_rag_target_mode CHECK (target_mode IS NULL OR target_mode IN ('raw', 'rag')),
    CONSTRAINT fk_project_rag_state_project FOREIGN KEY (tenant_id, project_id)
        REFERENCES public.projects (tenant_id, id) ON DELETE CASCADE
);

CREATE TABLE public.rag_conversion_jobs (
    tenant_id uuid NOT NULL,
    project_id uuid NOT NULL,
    id uuid NOT NULL,
    direction text NOT NULL,
    status text NOT NULL,
    requested_by uuid,
    embedding_model text,
    embedding_provider text,
    embedding_dim integer,
    total_items integer NOT NULL DEFAULT 0,
    processed_items integer NOT NULL DEFAULT 0,
    embedded_items integer NOT NULL DEFAULT 0,
    failed_items integer NOT NULL DEFAULT 0,
    detail text NOT NULL DEFAULT '',
    error text,
    started_at timestamp with time zone NOT NULL DEFAULT NOW(),
    finished_at timestamp with time zone,
    PRIMARY KEY (tenant_id, project_id, id),
    CONSTRAINT ck_rag_conversion_direction CHECK (direction IN ('to_rag', 'to_raw')),
    CONSTRAINT ck_rag_conversion_status CHECK (status IN ('running', 'done', 'failed')),
    CONSTRAINT fk_rag_conversion_jobs_project FOREIGN KEY (tenant_id, project_id)
        REFERENCES public.projects (tenant_id, id) ON DELETE CASCADE
);

CREATE INDEX idx_rag_conversion_jobs_recent
    ON public.rag_conversion_jobs (tenant_id, project_id, started_at DESC);

CREATE TABLE public.rag_reference_embeddings (
    tenant_id uuid NOT NULL,
    project_id uuid NOT NULL,
    revision_id uuid NOT NULL,
    entry_no integer NOT NULL,
    model_id text NOT NULL,
    content_hash text NOT NULL,
    dim integer NOT NULL,
    vector bytea NOT NULL,
    embedded_at timestamp with time zone NOT NULL DEFAULT NOW(),
    PRIMARY KEY (tenant_id, project_id, revision_id, entry_no, model_id),
    CONSTRAINT ck_rag_ref_dim CHECK (dim > 0),
    CONSTRAINT fk_rag_ref_embeddings_entry FOREIGN KEY (tenant_id, project_id, revision_id, entry_no)
        REFERENCES public.reference_entries (tenant_id, project_id, revision_id, entry_no) ON DELETE CASCADE
);

CREATE INDEX idx_rag_reference_embeddings_scope
    ON public.rag_reference_embeddings (tenant_id, project_id, model_id);

CREATE TABLE public.rag_claim_embeddings (
    tenant_id uuid NOT NULL,
    project_id uuid NOT NULL,
    claim_id uuid NOT NULL,
    model_id text NOT NULL,
    claim_version integer NOT NULL,
    content_hash text NOT NULL,
    dim integer NOT NULL,
    vector bytea NOT NULL,
    embedded_at timestamp with time zone NOT NULL DEFAULT NOW(),
    PRIMARY KEY (tenant_id, project_id, claim_id, model_id),
    CONSTRAINT ck_rag_claim_dim CHECK (dim > 0),
    CONSTRAINT fk_rag_claim_embeddings_claim FOREIGN KEY (tenant_id, project_id, claim_id)
        REFERENCES public.claims (tenant_id, project_id, id) ON DELETE CASCADE
);

CREATE INDEX idx_rag_claim_embeddings_scope
    ON public.rag_claim_embeddings (tenant_id, project_id, model_id);

CREATE TABLE public.rag_embedding_usage (
    tenant_id uuid NOT NULL,
    project_id uuid NOT NULL,
    id uuid NOT NULL,
    operation text NOT NULL,
    source text NOT NULL,
    principal_id uuid,
    model text NOT NULL,
    provider text NOT NULL,
    model_calls integer NOT NULL DEFAULT 1,
    input_tokens bigint NOT NULL DEFAULT 0,
    cost_usd numeric,
    price_source text NOT NULL DEFAULT 'unknown',
    created_at timestamp with time zone NOT NULL DEFAULT NOW(),
    PRIMARY KEY (tenant_id, project_id, id),
    CONSTRAINT ck_rag_embedding_usage_op CHECK (operation IN ('store', 'retrieve')),
    CONSTRAINT fk_rag_embedding_usage_project FOREIGN KEY (tenant_id, project_id)
        REFERENCES public.projects (tenant_id, id) ON DELETE CASCADE
);

CREATE INDEX idx_rag_embedding_usage_recent
    ON public.rag_embedding_usage (tenant_id, project_id, created_at DESC);

ALTER TABLE public.project_rag_state ENABLE ROW LEVEL SECURITY;
CREATE POLICY korestra_tenant_isolation ON public.project_rag_state
    USING (tenant_id = (NULLIF(current_setting('korestra.tenant_id', true), ''))::uuid)
    WITH CHECK (tenant_id = (NULLIF(current_setting('korestra.tenant_id', true), ''))::uuid);

ALTER TABLE public.rag_conversion_jobs ENABLE ROW LEVEL SECURITY;
CREATE POLICY korestra_tenant_isolation ON public.rag_conversion_jobs
    USING (tenant_id = (NULLIF(current_setting('korestra.tenant_id', true), ''))::uuid)
    WITH CHECK (tenant_id = (NULLIF(current_setting('korestra.tenant_id', true), ''))::uuid);

ALTER TABLE public.rag_reference_embeddings ENABLE ROW LEVEL SECURITY;
CREATE POLICY korestra_tenant_isolation ON public.rag_reference_embeddings
    USING (tenant_id = (NULLIF(current_setting('korestra.tenant_id', true), ''))::uuid)
    WITH CHECK (tenant_id = (NULLIF(current_setting('korestra.tenant_id', true), ''))::uuid);

ALTER TABLE public.rag_claim_embeddings ENABLE ROW LEVEL SECURITY;
CREATE POLICY korestra_tenant_isolation ON public.rag_claim_embeddings
    USING (tenant_id = (NULLIF(current_setting('korestra.tenant_id', true), ''))::uuid)
    WITH CHECK (tenant_id = (NULLIF(current_setting('korestra.tenant_id', true), ''))::uuid);

ALTER TABLE public.rag_embedding_usage ENABLE ROW LEVEL SECURITY;
CREATE POLICY korestra_tenant_isolation ON public.rag_embedding_usage
    USING (tenant_id = (NULLIF(current_setting('korestra.tenant_id', true), ''))::uuid)
    WITH CHECK (tenant_id = (NULLIF(current_setting('korestra.tenant_id', true), ''))::uuid);

GRANT SELECT,INSERT,DELETE,UPDATE ON TABLE public.project_rag_state TO korestra_app;
GRANT SELECT,INSERT,DELETE,UPDATE ON TABLE public.rag_conversion_jobs TO korestra_app;
GRANT SELECT,INSERT,DELETE,UPDATE ON TABLE public.rag_reference_embeddings TO korestra_app;
GRANT SELECT,INSERT,DELETE,UPDATE ON TABLE public.rag_claim_embeddings TO korestra_app;
GRANT SELECT,INSERT,DELETE,UPDATE ON TABLE public.rag_embedding_usage TO korestra_app;

-- OAuth 2.1 clients, short-lived authorization codes, and rotating tokens for MCP clients.
CREATE TABLE public.mcp_oauth_clients (
    client_id text NOT NULL PRIMARY KEY,
    client_name text NOT NULL,
    redirect_uris jsonb NOT NULL DEFAULT '[]'::jsonb,
    grant_types jsonb NOT NULL DEFAULT '["authorization_code","refresh_token"]'::jsonb,
    token_endpoint_auth_method text NOT NULL DEFAULT 'none',
    created_at timestamp with time zone NOT NULL DEFAULT NOW()
);

CREATE TABLE public.mcp_oauth_codes (
    code_sha256 text NOT NULL PRIMARY KEY,
    client_id text NOT NULL REFERENCES public.mcp_oauth_clients (client_id) ON DELETE CASCADE,
    redirect_uri text NOT NULL,
    code_challenge text NOT NULL,
    code_challenge_method text NOT NULL DEFAULT 'S256',
    scope text NOT NULL DEFAULT 'mcp',
    resource text,
    mode text NOT NULL,
    account_id uuid,
    org_id uuid NOT NULL,
    principal_id uuid,
    expires_at timestamp with time zone NOT NULL,
    used_at timestamp with time zone,
    created_at timestamp with time zone NOT NULL DEFAULT NOW(),
    CONSTRAINT ck_mcp_oauth_codes_mode CHECK (mode IN ('local', 'shared')),
    CONSTRAINT ck_mcp_oauth_codes_pkce CHECK (code_challenge_method = 'S256')
);

CREATE INDEX idx_mcp_oauth_codes_expires
    ON public.mcp_oauth_codes (expires_at);

CREATE TABLE public.mcp_oauth_tokens (
    id uuid NOT NULL PRIMARY KEY,
    family_id uuid NOT NULL,
    client_id text NOT NULL REFERENCES public.mcp_oauth_clients (client_id) ON DELETE CASCADE,
    access_token_sha256 text NOT NULL UNIQUE,
    refresh_token_sha256 text NOT NULL UNIQUE,
    scope text NOT NULL DEFAULT 'mcp',
    mode text NOT NULL,
    account_id uuid,
    org_id uuid NOT NULL,
    principal_id uuid,
    access_expires_at timestamp with time zone NOT NULL,
    refresh_expires_at timestamp with time zone NOT NULL,
    rotated_at timestamp with time zone,
    revoked_at timestamp with time zone,
    last_used_at timestamp with time zone,
    created_at timestamp with time zone NOT NULL DEFAULT NOW(),
    CONSTRAINT ck_mcp_oauth_tokens_mode CHECK (mode IN ('local', 'shared'))
);

CREATE INDEX idx_mcp_oauth_tokens_family
    ON public.mcp_oauth_tokens (family_id);

CREATE INDEX idx_mcp_oauth_tokens_account
    ON public.mcp_oauth_tokens (account_id) WHERE account_id IS NOT NULL;

GRANT SELECT,INSERT,DELETE,UPDATE ON TABLE public.mcp_oauth_clients TO korestra_platform;
GRANT SELECT,INSERT,DELETE,UPDATE ON TABLE public.mcp_oauth_codes TO korestra_platform;
GRANT SELECT,INSERT,DELETE,UPDATE ON TABLE public.mcp_oauth_tokens TO korestra_platform;
GRANT SELECT,INSERT,DELETE,UPDATE ON TABLE public.mcp_oauth_clients TO korestra_app;
GRANT SELECT,INSERT,DELETE,UPDATE ON TABLE public.mcp_oauth_codes TO korestra_app;
GRANT SELECT,INSERT,DELETE,UPDATE ON TABLE public.mcp_oauth_tokens TO korestra_app;

ALTER DEFAULT PRIVILEGES IN SCHEMA public GRANT SELECT,INSERT,DELETE,UPDATE ON TABLES TO korestra_app;

-- Incremental claim_fts maintenance so searches do not wipe and rebuild the
-- whole project projection on every request.
CREATE FUNCTION public.korestra_sync_claim_fts() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN
    DELETE FROM public.claim_fts
     WHERE tenant_id = NEW.tenant_id
       AND project_id = NEW.project_id
       AND claim_id = NEW.claim_id;

    IF NOT EXISTS (
        SELECT 1 FROM public.project_lifecycle pl
         WHERE pl.tenant_id = NEW.tenant_id
           AND pl.project_id = NEW.project_id
           AND pl.state = 'deleted'
    ) AND NOT EXISTS (
        SELECT 1 FROM public.claim_tombstones t
         WHERE t.tenant_id = NEW.tenant_id
           AND t.project_id = NEW.project_id
           AND t.claim_id = NEW.claim_id
    ) THEN
        INSERT INTO public.claim_fts (
            tenant_id, project_id, claim_id, claim_version,
            review_status, lifecycle, kind, effective_from, known_at,
            subject, predicate, object_value, statement, fts
        )
        SELECT h.tenant_id, h.project_id, h.claim_id, h.claim_version,
               h.review_status, h.lifecycle, h.kind, h.effective_from, h.known_at,
               h.subject, h.predicate, h.object_value, h.statement,
               to_tsvector('english', h.subject || ' ' || h.predicate || ' ' || h.object_value
                                      || ' ' || COALESCE(h.statement, ''))
          FROM public.claim_history h
         WHERE h.tenant_id = NEW.tenant_id
           AND h.project_id = NEW.project_id
           AND h.claim_id = NEW.claim_id
         ORDER BY h.claim_version DESC
         LIMIT 1
        ON CONFLICT (tenant_id, project_id, claim_id, claim_version) DO NOTHING;
    END IF;
    RETURN NEW;
END;
$$;

CREATE TRIGGER trg_claim_history_sync_fts
    AFTER INSERT OR UPDATE ON public.claim_history
    FOR EACH ROW EXECUTE FUNCTION public.korestra_sync_claim_fts();

CREATE FUNCTION public.korestra_tombstone_claim_fts() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN
    DELETE FROM public.claim_fts
     WHERE tenant_id = NEW.tenant_id
       AND project_id = NEW.project_id
       AND claim_id = NEW.claim_id;
    RETURN NEW;
END;
$$;

CREATE TRIGGER trg_claim_tombstones_sync_fts
    AFTER INSERT ON public.claim_tombstones
    FOR EACH ROW EXECUTE FUNCTION public.korestra_tombstone_claim_fts();
