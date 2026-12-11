// SPDX-License-Identifier: Apache-2.0
//! Chat HTTP routes, stored session management, turn lifecycle, and compaction triggers.

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::Json;
use korestra_domain::{ProjectId, RequestContext};
use korestra_model::ModelService;
use korestra_storage::policy::SourceScope;
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use uuid::Uuid;

use crate::caller::{ApiError, Caller};
use crate::AppState;

use super::*;

pub(crate) fn bad_request(error: &str) -> ApiError {
    (
        StatusCode::BAD_REQUEST,
        Json(serde_json::json!({ "error": error })),
    )
}

/// A 404 naming `error`.
pub fn not_found(error: &str) -> ApiError {
    (
        StatusCode::NOT_FOUND,
        Json(serde_json::json!({ "error": error })),
    )
}

/// What a chat error answers.
pub fn failed(e: ChatError) -> ApiError {
    match e {
        ChatError::NotFound => not_found("chat_not_found"),
        ChatError::AttachmentNotFound => not_found("attachment_not_found"),
        ChatError::TurnInProgress => (
            StatusCode::CONFLICT,
            Json(serde_json::json!({
                "error": "turn_in_progress",
                "detail": "this conversation is still waiting for a reply"
            })),
        ),
        ChatError::NothingToCompact => (
            StatusCode::CONFLICT,
            Json(serde_json::json!({
                "error": "nothing_to_compact",
                "detail": "nothing was said since the last compaction"
            })),
        ),
        ChatError::Held { code, why } => (
            StatusCode::TOO_MANY_REQUESTS,
            Json(serde_json::json!({"error": code, "detail": why})),
        ),
        ChatError::AgentNotReady(why) => (
            StatusCode::CONFLICT,
            Json(serde_json::json!({"error": "agent_not_ready", "detail": why})),
        ),
        ChatError::CompactionNeedsModel => (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(serde_json::json!({
                "error": "compaction_needs_model",
                "detail": "compacting is written by the chat model; none is configured"
            })),
        ),
        other => crate::caller::internal_error("chat_failed", other),
    }
}

/// Authorization and existence, in that order, for every chat route.
/// Unknown project and other-tenant project are indistinguishable.
pub async fn guard_project(
    state: &AppState,
    caller: &Caller,
    project: ProjectId,
) -> Result<PgPool, ApiError> {
    state
        .authorize(caller, Some(project), korestra_domain::authz::Action::Ask)
        .await?;
    let Some(pool) = state.pg.clone() else {
        return Err((
            StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({
                "error": "ledger_unavailable",
                "detail": "chat requires the SQL ledger (configure the local database)"
            })),
        ));
    };
    let exists = state
        .projects
        .get_project(caller.context.tenant_id, project)
        .await
        .ok()
        .flatten()
        .is_some();
    if !exists {
        return Err(not_found("project_not_found"));
    }
    Ok(pool)
}

/// Refused before any egress, rather than silently withheld: the person
/// should know their question was not sent.
fn check_message(message: &str) -> Result<(), ApiError> {
    check_message_with(message, false)
}

/// A question may be only files.
pub(crate) fn check_message_with(message: &str, has_files: bool) -> Result<(), ApiError> {
    if message.trim().is_empty() && !has_files {
        return Err(bad_request("empty_message"));
    }
    if has_files && message.trim().is_empty() {
        return Ok(());
    }
    if message.chars().count() > max_message_chars() {
        return Err(bad_request("message_too_long"));
    }
    if korestra_model::contains_secret_shape(message) {
        return Err(bad_request("message_contains_secret"));
    }
    Ok(())
}

/// `POST /api/v1/projects/{id}/chat` — one stateless turn; the caller holds
/// the transcript. For API clients and scripts; the browser uses sessions.
pub async fn chat(
    State(state): State<AppState>,
    caller: Caller,
    Path(project_id): Path<Uuid>,
    Json(request): Json<ChatRequest>,
) -> Result<Json<ChatResponse>, ApiError> {
    let input = request.input;
    let project = ProjectId::from_uuid(project_id);
    let pool = guard_project(&state, &caller, project).await?;
    if !request.attachments.is_empty() {
        return Err(bad_request("attachments_need_a_saved_chat"));
    }
    check_message(&input.message)?;
    if input.history.len() > MAX_HISTORY
        || input
            .history
            .iter()
            .any(|h| h.text.chars().count() > max_message_chars().max(MIN_HISTORY_TEXT))
    {
        return Err(bad_request("history_too_long"));
    }
    let scope = state.source_scope(&caller, project).await?;
    let model = as_person(
        &pool,
        caller.context,
        pick_chat_model(request.model.as_deref(), request.effort.as_deref()),
    )
    .await?;
    // Another place reads the pages when the installed one names it.
    let web = crate::web_fetch::WebFetcher::for_work(&pool, state.shared.is_some()).await;
    let mcp_ctx = crate::mcp_servers::TurnMcpContext {
        pool: &pool,
        tenant: *caller.context.tenant_id.as_uuid(),
        project: *project.as_uuid(),
        principal: *caller.context.principal_id.as_uuid(),
        shared: state.shared.is_some(),
        agent_tags: None,
        picked: None,
    };
    let toolbox = crate::mcp_servers::toolbox_for_turn(&mcp_ctx).await;
    let mut reply = as_person(&pool, caller.context, async {
        let live = LiveConnectors::fresh(caller.context.tenant_id).await;
        let wide = crate::projects::searches_widely(
            &pool,
            *caller.context.tenant_id.as_uuid(),
            *project.as_uuid(),
        )
        .await;
        let media = match model.as_ref() {
            Some((_, name, _)) => crate::chat_attachments::takes_for(name).await,
            None => crate::chat_attachments::Takes::none(),
        };
        chat_turn(
            Turn {
                pool: &pool,
                evidence: &state.evidence,
                model: model.as_ref().map(|(m, name, _)| (m, name.as_str())),
                live: Some(&live),
                context: caller.context,
                project,
                wide,
                scope,
                events: None,
                web: web.as_ref(),
                web_search: crate::llm::web_search_allowed(state.shared.is_some()),
                mcp: toolbox.as_ref(),
                files: None,
                transcripts: &[],
                feedback_chat: None,
                agent: None,
                commands: None,
                approvals: None,
                unattended: false,
                media,
                history_scope: None,
                reply_seq: None,
            },
            &input,
        )
        .await
    })
    .await
    .map_err(failed)?;
    if reply.mode == "model" {
        reply.effort = model.and_then(|(_, _, effort)| effort);
    }
    // A chat that is not stored has nowhere to keep a file.
    if !reply.files.is_empty() {
        reply.files.clear();
        reply.file_contents.clear();
        reply
            .notes
            .push("A file was written, but files are kept only in a saved chat.".into());
    }
    Ok(Json(reply))
}

// ---------------------------------------------------------------------------
// Stored sessions
// ---------------------------------------------------------------------------

pub use korestra_storage::chat::SessionSummary;
use korestra_storage::chat::{ChatStore, ChatStoreError, StoredMessage};

impl From<ChatStoreError> for ChatError {
    fn from(e: ChatStoreError) -> Self {
        match e {
            ChatStoreError::Db(e) => ChatError::Db(e),
            ChatStoreError::NotFound => ChatError::NotFound,
            ChatStoreError::TurnInProgress => ChatError::TurnInProgress,
            ChatStoreError::AttachmentNotFound => ChatError::AttachmentNotFound,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct TurnOptions {
    pub include_sources: bool,
    pub include_pending: bool,
}

/// One stored message as delivered: re-authorized on this read.
#[derive(Debug, Clone, Serialize)]
pub struct MessageView {
    pub seq: i32,
    pub role: String,
    /// `message` | `compact`: a compaction row holds the summary of the
    /// conversation before it.
    pub kind: String,
    /// `complete` | `pending` | `failed` | `interrupted` | `withdrawn`
    pub status: String,
    pub text: String,
    /// The verified reply (sections with citations, notes, follow-ups).
    pub reply: Option<serde_json::Value>,
    pub created_at: chrono::DateTime<chrono::Utc>,
    /// The files a question carried.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<korestra_storage::chat::AttachmentMeta>,
    /// Who asked this question (or the one this reply answers) when it was
    /// not the chat's owner, and their name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub asked_by: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub asked_by_name: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SessionView {
    pub id: Uuid,
    pub title: String,
    pub created_at: chrono::DateTime<chrono::Utc>,
    pub updated_at: chrono::DateTime<chrono::Utc>,
    pub pending: bool,
    pub messages: Vec<MessageView>,
    /// The custom agent this session is a run of.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<Uuid>,
    /// `chat` | `manual` | `schedule`
    pub trigger: String,
    /// Whose chat or run this is, when it is not the caller's: they read it
    /// re-authorized for them.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner_name: Option<String>,
    /// What the caller may do in it when it is not theirs: `read` or
    /// `continue`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    /// The caller cannot write in it (they may only read it).
    pub read_only: bool,
    /// The caller may follow the reply being written live: they asked it.
    pub follow_live: bool,
    /// Live turn progress when a turn is in flight and the caller may follow it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub live: Option<crate::turn_feed::FeedState>,
}

pub(super) fn answers_for(pool: &PgPool, scope: Option<&SourceScope>) -> AnswerService {
    match scope {
        Some(s) => AnswerService::new(pool.clone()).with_scope(s.clone()),
        None => AnswerService::new(pool.clone()),
    }
}

/// Heads the summary a compaction left in place of the messages before it.
pub(crate) const COMPACT_HEAD: &str = "SUMMARY OF THE EARLIER CONVERSATION (the person compacted \
    it: the messages it covers are no longer sent, and what they read or held is no longer \
    available to you — read again with the tools if you need the text):";

/// Said in place of a summary that can no longer be delivered.
pub(super) const SUMMARY_WITHDRAWN: &str =
    "[The summary of the earlier conversation was withdrawn: evidence \
    it rests on is no longer available to you.]";

pub(super) fn is_summary(h: &HistoryEntry) -> bool {
    h.role == "assistant" && h.text.starts_with(COMPACT_HEAD)
}

fn as_history(m: &StoredMessage) -> HistoryEntry {
    if m.kind == korestra_storage::chat::KIND_COMPACT {
        return HistoryEntry {
            role: "assistant".into(),
            text: format!("{COMPACT_HEAD}\n{}", m.text),
            citations: m.citations.clone(),
        };
    }
    if m.status == "stopped" {
        // What the model was doing when it was stopped, so the person's next
        // message can redirect it. Never cited.
        let partial = m
            .reply
            .as_ref()
            .and_then(|r| r["partial"].as_str())
            .unwrap_or("")
            .trim();
        return HistoryEntry {
            role: m.role.clone(),
            text: if partial.is_empty() {
                "[The person stopped this answer before it was finished.]".into()
            } else {
                format!(
                    "[The person stopped this answer before it was finished. What had been \
                     written: {}]",
                    truncate_chars(partial, STOPPED_CHARS)
                )
            },
            citations: vec![],
        };
    }
    HistoryEntry {
        role: m.role.clone(),
        text: m.text.clone(),
        citations: m.citations.clone(),
    }
}

/// The distinct claims and revisions a reply rests on.
fn rests_on(reply: &ChatResponse) -> Vec<CitedRef> {
    let mut out: Vec<CitedRef> = Vec::new();
    for c in reply.sections.iter().flat_map(|s| s.citations.iter()) {
        let id = match c.kind.as_str() {
            "claim" => c.claim_id,
            "live" | "web" | "mcp" | "file" => c.source_id,
            _ => c.revision_id,
        };
        if let Some(id) = id {
            let r = CitedRef {
                kind: c.kind.clone(),
                id,
            };
            if !out.contains(&r) {
                out.push(r);
            }
        }
    }
    out
}

pub async fn create_session(
    pool: &PgPool,
    context: RequestContext,
    project: ProjectId,
    first_message: &str,
) -> Result<SessionSummary, ChatError> {
    Ok(ChatStore::new(pool.clone())
        .create_session(context, project, first_message)
        .await?)
}

/// The caller's own sessions; a deleted project has none to show.
pub async fn list_sessions(
    pool: &PgPool,
    context: RequestContext,
    project: ProjectId,
) -> Result<Vec<SessionSummary>, ChatError> {
    let (sessions, _) = list_sessions_page(pool, context, project, 500, 0).await?;
    Ok(sessions)
}

/// One page of the caller's own sessions (`has_more` says whether older ones
/// follow); a deleted project has none to show.
pub async fn list_sessions_page(
    pool: &PgPool,
    context: RequestContext,
    project: ProjectId,
    limit: i64,
    offset: i64,
) -> Result<(Vec<SessionSummary>, bool), ChatError> {
    if AnswerService::new(pool.clone())
        .delivery_suppressed(context.tenant_id, project)
        .await?
    {
        return Ok((vec![], false));
    }
    Ok(ChatStore::new(pool.clone())
        .list_sessions_page(context, project, limit, offset)
        .await?)
}

/// Where a search found a session.
#[derive(Debug, Clone, Serialize)]
pub struct SearchHit {
    /// `title` | `user` | `assistant`
    pub role: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub seq: Option<i32>,
    pub snippet: String,
}

/// One session a search found, with where.
#[derive(Debug, Clone, Serialize)]
pub struct FoundSession {
    #[serde(flatten)]
    pub summary: SessionSummary,
    #[serde(rename = "match", skip_serializing_if = "Option::is_none")]
    pub hit: Option<SearchHit>,
}

/// The caller's plain chats in `project` whose title or readable message
/// text holds every word of `query`.
pub async fn search_sessions(
    pool: &PgPool,
    context: RequestContext,
    project: ProjectId,
    scope: Option<SourceScope>,
    query: &str,
) -> Result<Vec<FoundSession>, ChatError> {
    let terms = search_terms(query);
    if terms.is_empty() {
        return Ok(list_sessions(pool, context, project)
            .await?
            .into_iter()
            .map(|summary| FoundSession { summary, hit: None })
            .collect());
    }
    if AnswerService::new(pool.clone())
        .delivery_suppressed(context.tenant_id, project)
        .await?
    {
        return Ok(vec![]);
    }
    let candidates = ChatStore::new(pool.clone())
        .search_candidates(context, project, &terms, SEARCH_CANDIDATES)
        .await?;
    let mut found = Vec::new();
    for id in candidates {
        // The page's own view: a reply the caller may no longer read is
        // withdrawn there, with no text, so it cannot match here either.
        let scope = chat_scope(pool, context, project, id, scope.as_ref()).await?;
        let Some(view) = load_session(pool, context, project, scope, id).await? else {
            continue;
        };
        let lower = |t: &str| t.to_lowercase();
        let title = lower(&view.title);
        let texts: Vec<(usize, String)> = view
            .messages
            .iter()
            .enumerate()
            .filter(|(_, m)| {
                m.kind != korestra_storage::chat::KIND_COMPACT && m.status != "withdrawn"
            })
            .map(|(i, m)| (i, lower(&m.text)))
            .collect();
        let holds = |t: &str| title.contains(t) || texts.iter().any(|(_, x)| x.contains(t));
        if !terms.iter().all(|t| holds(t)) {
            continue;
        }
        let first = &terms[0];
        let hit = if title.contains(first.as_str()) {
            SearchHit {
                role: "title".into(),
                seq: None,
                snippet: view.title.clone(),
            }
        } else {
            let (i, at) = texts
                .iter()
                .find_map(|(i, x)| x.find(first.as_str()).map(|at| (*i, at)))
                .unwrap_or((texts.first().map(|t| t.0).unwrap_or(0), 0));
            let m = &view.messages[i];
            SearchHit {
                role: m.role.clone(),
                seq: Some(m.seq),
                snippet: snippet_around(&m.text, at),
            }
        };
        found.push(FoundSession {
            summary: SessionSummary {
                id: view.id,
                title: view.title,
                created_at: view.created_at,
                updated_at: view.updated_at,
                pending: view.pending,
                messages: view.messages.len() as i64,
                agent_id: view.agent_id,
                trigger: view.trigger,
                owner: None,
                mode: None,
            },
            hit: Some(hit),
        });
        if found.len() >= SEARCH_RESULTS {
            break;
        }
    }
    Ok(found)
}

/// Sessions a search looks at, and at most how many it returns.
const SEARCH_CANDIDATES: i64 = 200;
const SEARCH_RESULTS: usize = 50;

/// The words of a chat search: lower-cased, at most 8 of at most 100
/// characters each.
fn search_terms(query: &str) -> Vec<String> {
    query
        .split_whitespace()
        .take(8)
        .map(|w| w.chars().take(100).collect::<String>().to_lowercase())
        .collect()
}

/// About 160 characters of `text` on one line around the byte offset `at`
/// of its lower-cased copy.
fn snippet_around(text: &str, at: usize) -> String {
    let chars: Vec<char> = text.chars().collect();
    // Lower-casing can change byte lengths; count characters instead.
    let char_at = text
        .to_lowercase()
        .get(..at)
        .map(|p| p.chars().count())
        .unwrap_or(0)
        .min(chars.len());
    let start = char_at.saturating_sub(60);
    let end = (start + 160).min(chars.len());
    let mut out: String = chars[start..end].iter().collect();
    out = out.split_whitespace().collect::<Vec<_>>().join(" ");
    if start > 0 {
        out.insert(0, '…');
    }
    if end < chars.len() {
        out.push('…');
    }
    out
}

/// What a chat's replies are rechecked against, for whoever reads them: what
/// its owner and everyone who asked in it may read. Someone who shares a chat
/// means the others to see what the model replied:
/// a reply is withdrawn when those people lost
/// it, never because a reader lacks it. `None` where nothing is scoped.
pub(crate) async fn chat_scope(
    pool: &PgPool,
    owner: RequestContext,
    project: ProjectId,
    session: Uuid,
    scoped: Option<&SourceScope>,
) -> Result<Option<SourceScope>, ChatError> {
    if scoped.is_none() {
        return Ok(None);
    }
    let policy = korestra_storage::policy::PolicyService::new(pool.clone());
    let mut scope = policy
        .scope_for(owner.tenant_id, project, owner.principal_id)
        .await?;
    let askers = ChatStore::new(pool.clone())
        .session_askers(owner, project, session)
        .await?;
    for asker in askers {
        let theirs = policy
            .scope_for(
                owner.tenant_id,
                project,
                korestra_domain::PrincipalId::from_uuid(asker),
            )
            .await?;
        scope.sources.extend(theirs.sources);
    }
    scope.sources.sort();
    scope.sources.dedup();
    Ok(Some(scope))
}

/// One of the caller's sessions, re-authorized for delivery: every stored
/// reply whose citations are no longer deliverable to this caller is
/// returned as `withdrawn`, with no text. `None` when the session is not
/// theirs or the project is deleted.
pub async fn load_session(
    pool: &PgPool,
    context: RequestContext,
    project: ProjectId,
    scope: Option<SourceScope>,
    session: Uuid,
) -> Result<Option<SessionView>, ChatError> {
    let answers = answers_for(pool, scope.as_ref());
    if answers
        .delivery_suppressed(context.tenant_id, project)
        .await?
    {
        return Ok(None);
    }
    let store = ChatStore::new(pool.clone());
    let Some(summary) = store.session(context, project, session).await? else {
        return Ok(None);
    };
    let stored = store
        .messages_for_view(context, project, session)
        .await?
        .unwrap_or_default();
    let history: Vec<HistoryEntry> = stored.iter().map(as_history).collect();
    let withdrawn =
        withdrawn_turns(pool, &answers, context, project, scope.as_ref(), &history).await?;
    // Every question's files, whoever attached them.
    let files = store.session_files_shown(context, project, session).await?;
    let mut messages: Vec<MessageView> = stored
        .into_iter()
        .enumerate()
        .map(|(i, m)| {
            if withdrawn.contains(&i) || m.status == "withdrawn" {
                MessageView {
                    seq: m.seq,
                    role: m.role,
                    kind: m.kind,
                    status: "withdrawn".into(),
                    text: String::new(),
                    reply: None,
                    created_at: m.created_at,
                    attachments: vec![],
                    asked_by: m.asked_by,
                    asked_by_name: None,
                }
            } else {
                MessageView {
                    attachments: files
                        .iter()
                        .filter(|f| f.seq == Some(m.seq))
                        .cloned()
                        .collect(),
                    seq: m.seq,
                    role: m.role,
                    kind: m.kind,
                    status: m.status,
                    text: m.text,
                    reply: m.reply,
                    created_at: m.created_at,
                    asked_by: m.asked_by,
                    asked_by_name: None,
                }
            }
        })
        .collect();
    let mut replies: Vec<&mut serde_json::Value> = messages
        .iter_mut()
        .filter_map(|m| m.reply.as_mut())
        .collect();
    describe_stored(pool, context, project, &mut replies).await?;
    Ok(Some(SessionView {
        id: summary.id,
        title: summary.title,
        created_at: summary.created_at,
        updated_at: summary.updated_at,
        pending: summary.pending,
        messages,
        agent_id: summary.agent_id,
        trigger: summary.trigger,
        owner: None,
        owner_name: None,
        mode: None,
        read_only: false,
        follow_live: summary.pending,
        live: None,
    }))
}

/// A session as the caller may read it: their own, or someone else's chat or
/// run they may read — read through its owner, rechecked as the people who asked in
/// it may read it (`chat_scope`), and without the text of a reply still being
/// written unless the caller asked it.
/// Returns the owner's context, through which its rows are read.
pub(crate) async fn readable_session(
    state: &AppState,
    caller: &Caller,
    pool: &PgPool,
    project: ProjectId,
    session: Uuid,
) -> Result<(SessionView, RequestContext), ApiError> {
    let scope = state.source_scope(caller, project).await?;
    let access = ChatStore::new(pool.clone())
        .access(caller.context, project, session)
        .await
        .map_err(|e| failed(e.into()))?
        .ok_or_else(|| not_found("chat_not_found"))?;
    let as_owner = RequestContext::new(
        caller.context.tenant_id,
        korestra_domain::PrincipalId::from_uuid(access.owner),
    );
    let scope = chat_scope(pool, as_owner, project, session, scope.as_ref())
        .await
        .map_err(failed)?;
    let mut v = load_session(pool, as_owner, project, scope, session)
        .await
        .map_err(failed)?
        .ok_or_else(|| not_found("chat_not_found"))?;
    let me = *caller.context.principal_id.as_uuid();
    if access.role != korestra_storage::chat::ChatRole::Owner {
        v.read_only = access.role == korestra_storage::chat::ChatRole::Read;
        v.owner = Some(access.owner);
        v.mode = access.role.mode().map(String::from);
    }
    // A reply still being written is the asker's to watch: nobody else sees
    // its unverified text, thinking or waiting cards.
    let mut follow = false;
    for m in v.messages.iter_mut().filter(|m| m.status == "pending") {
        if m.asked_by.unwrap_or(access.owner) == me {
            follow = true;
            continue;
        }
        if let Some(r) = m.reply.as_mut().and_then(|r| r.as_object_mut()) {
            for k in ["text", "thinking", "approval", "question"] {
                r.remove(k);
            }
        }
    }
    v.follow_live = follow;
    // Who asked what, by name (and whose chat it is).
    let mut ids: Vec<Uuid> = v.messages.iter().filter_map(|m| m.asked_by).collect();
    ids.extend(v.owner);
    ids.sort();
    ids.dedup();
    if !ids.is_empty() {
        let names =
            crate::custom_agents::names_of(pool, *caller.context.tenant_id.as_uuid(), &ids).await;
        for m in v.messages.iter_mut() {
            m.asked_by_name = m.asked_by.and_then(|p| names.get(&p).cloned());
        }
        v.owner_name = v.owner.and_then(|p| names.get(&p).cloned());
    }
    Ok((v, as_owner))
}

pub async fn delete_session(
    pool: &PgPool,
    context: RequestContext,
    project: ProjectId,
    session: Uuid,
) -> Result<bool, ChatError> {
    Ok(ChatStore::new(pool.clone())
        .delete_session(context, project, session)
        .await?)
}

/// Store the question and a pending reply, then compose the reply in the
/// background. Returns as soon as the question is stored; the handle is for
/// callers (tests) that want to wait. Several sessions can be composing at
/// once; one session composes one reply at a time.
///
/// Arguments specific to launching a single chat turn.
pub struct TurnLaunch {
    pub session: Uuid,
    pub message: String,
    pub options: TurnOptions,
    pub owner: Option<Uuid>,
    pub attachments: Vec<Uuid>,
    pub media: Option<crate::chat_attachments::MediaSetup>,
    pub picked: Option<std::sync::Arc<dyn crate::exec_place::Pick>>,
}

/// The model's view of the conversation comes from the STORED session, never
/// from the client, and goes through `chat_turn`'s re-authorization.
pub async fn start_turn(
    ctx: crate::OwnedRunCtx,
    session: Uuid,
    message: String,
    options: TurnOptions,
) -> Result<tokio::task::JoinHandle<()>, ChatError> {
    start_turn_files(ctx, session, message, options, vec![], None).await
}

/// Stop the reply being written in one of the caller's chats.
/// `Ok(false)` when none is being written here;
/// `NotFound` when the chat is not the caller's.
pub async fn stop_turn(
    pool: &PgPool,
    context: RequestContext,
    project: ProjectId,
    session: Uuid,
) -> Result<bool, ChatError> {
    let store = ChatStore::new(pool.clone());
    let access = store
        .access(context, project, session)
        .await?
        .ok_or(ChatError::NotFound)?;
    let owner = access.role == korestra_storage::chat::ChatRole::Owner;
    // Running in this process: stopped where it is — by the chat's owner or
    // whoever asked the turn.
    if let Some(feed) = crate::turn_feed::get(session) {
        if (owner || feed.asker() == *context.principal_id.as_uuid()) && feed.request_stop() {
            return Ok(true);
        }
    }
    if !owner {
        return Ok(false);
    }
    // A pending reply no turn here is writing (Korestra restarted, or another
    // process): closed as stopped, so the chat can go on.
    Ok(store
        .stop_turn(
            context,
            project,
            session,
            None,
            &serde_json::json!({
                "mode": "stopped", "sections": [], "steps": [], "partial": "",
                "notes": ["Stopped by you."],
            }),
        )
        .await?)
}

/// How often a running turn marks its reply as alive: every minute, against
/// the ten after which a silent pending reply is declared interrupted.
/// `KORESTRA_CHAT_HEARTBEAT_SECS` is for tests.
fn heartbeat_every() -> std::time::Duration {
    let secs = korestra_domain::environment::var("KORESTRA_CHAT_HEARTBEAT_SECS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|s| *s > 0)
        .unwrap_or(60);
    std::time::Duration::from_secs(secs)
}

/// Most of a stopped answer the next turn is told about.
const STOPPED_CHARS: usize = 2_000;

/// `start_turn`, recording the reasoning effort the model was asked for.
pub async fn start_turn_with(
    ctx: crate::OwnedRunCtx,
    session: Uuid,
    message: String,
    options: TurnOptions,
) -> Result<tokio::task::JoinHandle<()>, ChatError> {
    start_turn_files(ctx, session, message, options, vec![], None).await
}

/// `start_turn_with`, the question carrying the caller's unsent files
/// `attachments`. `media`
/// says what the model takes and who reads what it does not; `None`: from the
/// chat model's settings.
pub async fn start_turn_files(
    ctx: crate::OwnedRunCtx,
    session: Uuid,
    message: String,
    options: TurnOptions,
    attachments: Vec<Uuid>,
    media: Option<crate::chat_attachments::MediaSetup>,
) -> Result<tokio::task::JoinHandle<()>, ChatError> {
    start_turn_as(
        ctx,
        TurnLaunch {
            session,
            message,
            options,
            owner: None,
            attachments,
            media,
            picked: None,
        },
    )
    .await
}

/// `start_turn_files` for `context`'s question in a chat that is `owner`'s
/// when it is not the caller's own — one they may ask in, checked by the
/// caller. The turn is the
/// asker's: their scope, model, logins and files; the rows say who asked.
/// `picked` is the place the person picked, checked by the caller
/// (`crate::exec_place::ExecutionPlace::pick`).
pub async fn start_turn_as(
    ctx: crate::OwnedRunCtx,
    launch: TurnLaunch,
) -> Result<tokio::task::JoinHandle<()>, ChatError> {
    let crate::OwnedRunCtx {
        pool,
        evidence,
        model,
        live,
        context,
        project,
        scope,
    } = ctx;
    let TurnLaunch {
        session,
        message,
        options,
        owner,
        attachments,
        media,
        picked,
    } = launch;
    let asker = *context.principal_id.as_uuid();
    // The session's rows are the owner's; the turn is the asker's.
    let owner_ctx = match owner.filter(|o| *o != asker) {
        Some(o) => RequestContext::new(
            context.tenant_id,
            korestra_domain::PrincipalId::from_uuid(o),
        ),
        None => context,
    };
    let store = ChatStore::new(pool.clone());
    let mut kept: Vec<StoredMessage> = store
        .messages(owner_ctx, project, session)
        .await?
        .ok_or(ChatError::NotFound)?
        .into_iter()
        .filter(|m| {
            if m.kind == korestra_storage::chat::KIND_COMPACT {
                m.status == "complete"
            } else {
                m.status == "complete" || m.status == "stopped"
            }
        })
        .collect();
    // After a compaction the messages before it are not sent: its summary
    // stands in for them.
    if let Some(at) = kept
        .iter()
        .rposition(|m| m.kind == korestra_storage::chat::KIND_COMPACT)
    {
        kept.drain(..at);
    }
    let history: Vec<HistoryEntry> = kept.iter().map(as_history).collect();
    // What each earlier turn read, beside its place in the history (decision
    // 4) — only turns this person asked: another's reads, through their own
    // logins, are never replayed into this turn.
    let owner_id = *owner_ctx.principal_id.as_uuid();
    let transcripts: Vec<Option<serde_json::Value>> = kept
        .iter()
        .map(|m| {
            m.transcript
                .clone()
                .filter(|_| m.status == "complete" && m.asked_by.unwrap_or(owner_id) == asker)
        })
        .collect();
    if attachments.len() > crate::chat_attachments::MAX_FILES_PER_MESSAGE {
        return Err(ChatError::AttachmentNotFound);
    }
    // A custom agent's run: the agent as it
    // is now, checked before anything is stored.
    let agent = match store
        .session_agent(*context.tenant_id.as_uuid(), project, session)
        .await?
    {
        None => None,
        Some(id) => {
            let spec = crate::custom_agents::load_spec_for(
                &pool,
                *context.tenant_id.as_uuid(),
                *project.as_uuid(),
                id,
                scope.is_some(),
                Some(*context.principal_id.as_uuid()),
            )
            .await
            .map_err(ChatError::AgentNotReady)?
            .ok_or(ChatError::NotFound)?;
            let place = match &picked {
                Some(picked) => {
                    crate::custom_agents::Place::Elsewhere(picked.remote(spec.tags.clone()))
                }
                None => {
                    crate::custom_agents::place_for_person(
                        &pool,
                        *context.tenant_id.as_uuid(),
                        *project.as_uuid(),
                        Some(*context.principal_id.as_uuid()),
                        &spec.tags,
                        scope.is_some(),
                    )
                    .await
                }
            };
            Some(crate::custom_agents::AgentTurn { spec, place })
        }
    };
    let picked_for_mcp = picked.clone();
    // A plain chat may run commands, each allowed by the person: with the
    // project's variables, where the execution place sends them.
    let chat_commands = if agent.is_none() {
        crate::custom_agents::ChatCommands::load(
            &pool,
            *context.tenant_id.as_uuid(),
            *project.as_uuid(),
            Some(*context.principal_id.as_uuid()),
            scope.is_some(),
            picked,
        )
        .await
    } else {
        None
    };
    crate::hardening::before_work(&pool, *context.tenant_id.as_uuid())
        .await
        .map_err(|(code, why)| ChatError::Held { code, why })?;
    let unattended: bool = sqlx::query_scalar(
        "SELECT COALESCE(trigger, 'chat') = 'schedule' FROM chat_sessions \
          WHERE tenant_id = $1 AND project_id = $2 AND id = $3",
    )
    .bind(context.tenant_id.as_uuid())
    .bind(project.as_uuid())
    .bind(session)
    .fetch_optional(&pool)
    .await?
    .unwrap_or(false);
    let seq = store
        .begin_turn_as(owner_ctx, asker, project, session, &message, &attachments)
        .await?;
    let history_scope = chat_scope(&pool, owner_ctx, project, session, scope.as_ref()).await?;
    // The chat's files: the question's own, and those of earlier messages
    // by their place in the history.
    let files: Vec<crate::chat_attachments::TurnFile> = store
        .session_files_shown(context, project, session)
        .await?
        .into_iter()
        .filter_map(|meta| {
            let at = meta.seq?;
            if at == seq - 1 {
                return Some(crate::chat_attachments::TurnFile { meta, at: None });
            }
            let i = kept.iter().position(|k| k.seq == at)?;
            Some(crate::chat_attachments::TurnFile { meta, at: Some(i) })
        })
        .collect();
    // Beyond the links only when the project says so
    //  — in shared mode too, with the project's own credentials.
    let wide =
        crate::projects::searches_widely(&pool, *context.tenant_id.as_uuid(), *project.as_uuid())
            .await;
    // Shared mode: values kept for this person are in force for their turn,
    // and only for it.
    let with_user = crate::settings::with_user(
        &pool,
        *context.tenant_id.as_uuid(),
        *context.principal_id.as_uuid(),
    )
    .await;
    // A scope means shared mode, where web_fetch is off unless turned on.
    let web = crate::web_fetch::WebFetcher::for_work(&pool, scope.is_some()).await;
    let web_search = crate::llm::web_search_allowed(scope.is_some());
    // Opened before the turn starts, so a page that connects at once finds it.
    let feed = crate::turn_feed::open(session, *context.principal_id.as_uuid());
    Ok(crate::settings::spawn(crate::settings::maybe_scoped(
        with_user,
        async move {
            let _finish_guard = crate::turn_feed::FinishGuard::new(feed.clone());
            let input = ChatInput {
                message,
                history,
                include_sources: options.include_sources,
                include_pending: options.include_pending,
            };
            // What the model reads: for the person's files and for the
            // images of what the turn reads.
            let setup = match media {
                Some(setup) => setup,
                None => match model.as_ref() {
                    Some((_, name, _)) => {
                        crate::chat_attachments::MediaSetup::for_chat_model(name).await
                    }
                    None => crate::chat_attachments::MediaSetup::new(
                        crate::chat_attachments::Takes::none(),
                    ),
                },
            };
            let media = setup.takes;
            let turn_files = if files.is_empty() {
                None
            } else {
                Some(crate::chat_attachments::TurnFiles { files, setup })
            };
            // What the turn does goes to pages following it live (the feed) and,
            // throttled, onto the pending reply (for pages that poll or reload).
            let (events, mut events_rx) = tokio::sync::mpsc::unbounded_channel::<TurnEvent>();
            let progress_store = ChatStore::new(pool.clone());
            let writer_feed = feed.clone();
            let writer = crate::settings::spawn(async move {
                let mut last_write: Option<std::time::Instant> = None;
                while let Some(event) = events_rx.recv().await {
                    let is_text =
                        matches!(event, TurnEvent::Text { .. } | TurnEvent::Thinking { .. });
                    writer_feed.publish(event);
                    if is_text && last_write.is_some_and(|t| t.elapsed().as_millis() < 700) {
                        continue;
                    }
                    last_write = Some(std::time::Instant::now());
                    let state = writer_feed.state();
                    let _ = progress_store
                        .set_progress(
                            context,
                            project,
                            session,
                            seq,
                            &serde_json::json!({
                                "progress": state.steps,
                                "status": state.status,
                                "running": state.running.map(|(tool, detail)| serde_json::json!({
                                    "tool": tool, "detail": detail,
                                })),
                                "text": state.text,
                                "thinking": state.thinking,
                                "approval": state.approval,
                                "question": state.question,
                                "context": state.context,
                                "usage": state.usage,
                            }),
                        )
                        .await;
                }
            });
            // MCP servers for this turn; a first start can take a while.
            let toolbox = {
                let tenant = *context.tenant_id.as_uuid();
                let mcp_ctx = crate::mcp_servers::TurnMcpContext {
                    pool: &pool,
                    tenant,
                    project: *project.as_uuid(),
                    principal: *context.principal_id.as_uuid(),
                    shared: scope.is_some(),
                    agent_tags: agent.as_ref().map(|a| a.spec.tags.as_slice()),
                    picked: picked_for_mcp.as_deref(),
                };
                if crate::mcp_servers::any_enabled_for_turn(&mcp_ctx).await {
                    let _ = events.send(TurnEvent::Status {
                        text: "Connecting MCP servers…".into(),
                    });
                }
                let base_servers = crate::mcp_servers::toolbox_for_turn(&mcp_ctx).await;
                // A custom agent's own servers, where its commands run.
                match &agent {
                    Some(a) if !a.spec.mcp.is_empty() => {
                        let _ = events.send(TurnEvent::Status {
                            text: "Connecting the agent's MCP servers…".into(),
                        });
                        crate::custom_agents::merged(
                            base_servers,
                            crate::custom_agents::toolbox(&pool, tenant, &a.spec, &a.place).await,
                        )
                    }
                    _ => base_servers,
                }
            };
            let start = model.as_ref().map(|(m, _, _)| m.usage());
            // The person may stop it at any point: what is in flight is dropped.
            let heartbeat = {
                let store = ChatStore::new(pool.clone());
                async move {
                    let every = heartbeat_every();
                    loop {
                        tokio::time::sleep(every).await;
                        let _ = store.touch_turn(context, project, session, seq).await;
                    }
                }
            };
            let outcome = tokio::select! {
                // A turn that is alive says so, however long it takes;
                // it ends with it.
                _ = heartbeat => unreachable!("the heartbeat never ends"),
                outcome = chat_turn(
                    Turn {
                        pool: &pool,
                        evidence: &evidence,
                        model: model.as_ref().map(|(m, n, _)| (m, n.as_str())),
                        live: live.as_deref(),
                        context,
                        project,
                        wide,
                        scope,
                        events: Some(events),
                        web: web.as_ref(),
                        web_search,
                        mcp: toolbox.as_ref(),
                        files: turn_files.as_ref(),
                        transcripts: &transcripts,
                        feedback_chat: Some(session),
                        agent: agent.as_ref(),
                        commands: chat_commands.as_ref(),
                        approvals: Some(feed.clone()),
                        unattended,
                        media,
                        history_scope,
                        reply_seq: Some(seq),
                    },
                    &input,
                ) => Some(outcome),
                _ = feed.stopped() => None,
            };
            let _ = writer.await;
            let mut reply_spend = None;
            let written = match outcome {
                None => {
                    let state = feed.state();
                    let reply = serde_json::json!({
                        "mode": "stopped",
                        "sections": [],
                        "steps": state.steps,
                        "partial": withhold_secret_lines(state.text.trim()).0,
                        "thinking": withhold_secret_lines(state.thinking.trim()).0,
                        "notes": ["Stopped by you before it was finished: not checked, not cited."],
                    });
                    store
                        .stop_turn(context, project, session, Some(seq), &reply)
                        .await
                        .map(|_| ())
                }
                Some(Ok(mut reply)) => {
                    // Relative to the transcript it was computed for; meaningless
                    // once stored.
                    reply.withdrawn_turns.clear();
                    reply_spend = reply.usage.clone();
                    let transcript = reply.transcript.take();
                    if reply.mode == "model" {
                        reply.effort = model.as_ref().and_then(|(_, _, e)| e.clone());
                    }
                    // What the model thought on the way, kept with the reply.
                    let thought = feed.state().thinking;
                    if !thought.trim().is_empty() {
                        reply.thinking = Some(withhold_secret_lines(thought.trim()).0);
                    }
                    // Files the reply offers are saved first, so a download works
                    // the moment the page shows them.
                    // So are the images it shows.
                    let contents = std::mem::take(&mut reply.file_contents);
                    let mut saved = Vec::new();
                    for (id, name, media_type, bytes) in contents {
                        match store
                            .save_file(
                                owner_ctx,
                                project,
                                session,
                                seq,
                                id,
                                &name,
                                &media_type,
                                &bytes,
                            )
                            .await
                        {
                            Ok(true) => saved.push(id),
                            Ok(false) => {}
                            Err(e) => tracing::warn!(error = %e, "chat file could not be stored"),
                        }
                    }
                    if reply.files.iter().any(|f| !saved.contains(&f.id)) {
                        reply.notes.push(
                            "A file this reply wrote could not be saved, so it is not offered."
                                .into(),
                        );
                    }
                    reply.files.retain(|f| saved.contains(&f.id));
                    reply
                        .images
                        .retain(|i| i.file.is_none_or(|f| saved.contains(&f)));
                    let text = reply
                        .sections
                        .iter()
                        .map(|s| s.text.as_str())
                        .collect::<Vec<_>>()
                        .join("\n\n");
                    store
                        .complete_turn_with(
                            context,
                            project,
                            session,
                            seq,
                            &text,
                            &serde_json::to_value(&reply).unwrap_or_default(),
                            &rests_on(&reply),
                            transcript.as_ref(),
                        )
                        .await
                }
                Some(Err(e)) => {
                    tracing::warn!(error = %e, "chat turn failed");
                    store
                        .fail_turn(
                            context,
                            project,
                            session,
                            seq,
                            "The reply could not be produced because of a server error.",
                        )
                        .await
                }
            };
            if let Err(e) = written {
                tracing::warn!(error = %e, "chat turn could not be stored");
            }
            // What the reply cost, on its row — a failed reply's calls too.
            if let (Some((m, name, _)), Some(start)) = (model.as_ref(), start) {
                // The reply's own: the media reader's tokens included.
                let spend =
                    reply_spend.unwrap_or_else(|| crate::model_usage::Spend::of(m, name, &start));
                if spend.usage.calls > 0 {
                    if let Err(e) = crate::model_usage::record_chat_reply(
                        &pool,
                        *context.tenant_id.as_uuid(),
                        *project.as_uuid(),
                        session,
                        seq,
                        &spend,
                    )
                    .await
                    {
                        tracing::warn!(error = %e, "chat usage could not be stored");
                    }
                }
            }
            // Only now: a page told "done" loads the stored, verified reply.
            feed.finish();
        },
    )))
}

/// Longest note on what a compaction should keep.
pub const MAX_FOCUS_CHARS: usize = 2_000;
/// The summary is at most this many tokens, and at most a tenth of the
/// model's window.
const SUMMARY_MAX_TOKENS: usize = 8_000;

/// The turns handed to the summariser as one text: every turn whole while it
/// fits in `room` tokens; otherwise the oldest turns are cut to a line each,
/// and the oldest of those left out, so the newest stay whole.
pub(crate) fn fit_conversation(turns: &[(String, String)], room: usize) -> String {
    let render = |label: &str, text: &str| format!("[{label}]\n{text}");
    let cost = |s: &String| korestra_model::estimate_tokens(s) + 4;
    let total = |v: &[String]| v.iter().map(cost).sum::<usize>();
    let mut parts: Vec<String> = turns.iter().map(|(l, t)| render(l, t)).collect();
    // The newest turn is never shortened here: the oldest go first.
    for (i, (label, text)) in turns.iter().enumerate().take(turns.len().saturating_sub(1)) {
        if total(&parts) <= room {
            break;
        }
        parts[i] = render(label, &one_line(text, 160));
    }
    let mut left_out = 0;
    while total(&parts) > room && parts.len() > 1 {
        parts.remove(0);
        left_out += 1;
    }
    if total_len_over(&parts, room) {
        if let Some(only) = parts.first_mut() {
            *only = truncate_to_tokens(only, room.saturating_sub(8));
        }
    }
    if left_out > 0 {
        parts.insert(
            0,
            format!(
                "[{left_out} earlier message{} not shown: the conversation was too long to \
                 give whole]",
                if left_out == 1 { " is" } else { "s are" }
            ),
        );
    }
    parts.join("\n\n")
}

fn total_len_over(parts: &[String], room: usize) -> bool {
    parts
        .iter()
        .map(|s| korestra_model::estimate_tokens(s) + 4)
        .sum::<usize>()
        > room
}

/// Compact a chat: the model writes
/// one summary of the conversation so far, stored as a row of the chat;
/// later turns send it instead of the messages before it. The row is
/// pending while the model writes, so a reply and a compaction never run at
/// once; the page follows it like a reply (status feed, Stop).
pub async fn start_compaction(
    pool: PgPool,
    model: Option<(ModelService, String, Option<String>)>,
    context: RequestContext,
    project: ProjectId,
    scope: Option<SourceScope>,
    session: Uuid,
    focus: Option<String>,
) -> Result<tokio::task::JoinHandle<()>, ChatError> {
    let store = ChatStore::new(pool.clone());
    let stored = store
        .messages(context, project, session)
        .await?
        .ok_or(ChatError::NotFound)?;
    if stored.iter().any(|m| m.status == "pending") {
        return Err(ChatError::TurnInProgress);
    }
    // What is summarised: the last summary (it already stands for what came
    // before it) and every message after it.
    let rows: Vec<&StoredMessage> = stored
        .iter()
        .filter(|m| {
            if m.kind == korestra_storage::chat::KIND_COMPACT {
                m.status == "complete"
            } else {
                m.status == "complete" || m.status == "stopped"
            }
        })
        .collect();
    let from = rows
        .iter()
        .rposition(|m| m.kind == korestra_storage::chat::KIND_COMPACT)
        .unwrap_or(0);
    let span = &rows[from..];
    if !span.iter().any(|m| {
        m.role == "assistant"
            && m.kind != korestra_storage::chat::KIND_COMPACT
            && m.status == "complete"
    }) {
        return Err(ChatError::NothingToCompact);
    }
    let Some((model, model_name, effort)) = model else {
        return Err(ChatError::CompactionNeedsModel);
    };
    let focus = focus
        .map(|f| f.trim().to_string())
        .filter(|f| !f.is_empty())
        .map(|f| truncate_chars(&f, MAX_FOCUS_CHARS));

    // Nothing the person can no longer be given is summarised: what rests on
    // evidence that is no longer deliverable is left out, as a reply is.
    let history: Vec<HistoryEntry> = span.iter().map(|m| as_history(m)).collect();
    let scope = chat_scope(&pool, context, project, session, scope.as_ref()).await?;
    let answers = answers_for(&pool, scope.as_ref());
    let withdrawn =
        withdrawn_turns(&pool, &answers, context, project, scope.as_ref(), &history).await?;
    let files = store.session_files_shown(context, project, session).await?;
    let limit = max_message_chars();
    let mut turns: Vec<(String, String)> = Vec::new();
    let mut citations: Vec<CitedRef> = Vec::new();
    let mut add_citation = |r: CitedRef| {
        if !citations.contains(&r) {
            citations.push(r);
        }
    };
    for (i, m) in span.iter().enumerate() {
        let compact = m.kind == korestra_storage::chat::KIND_COMPACT;
        let (label, text) = if withdrawn.contains(&i) {
            (
                if compact {
                    "earlier summary"
                } else {
                    "assistant"
                },
                "[withdrawn: the evidence it rested on is no longer available]".to_string(),
            )
        } else {
            for c in &m.citations {
                add_citation(c.clone());
            }
            // What the turn read counts too: the model saw it
            // (`purge_claim` clears a transcript that read a revoked claim).
            if let Some(read) = m
                .transcript
                .as_ref()
                .and_then(|t| serde_json::from_value::<Vec<CitedRef>>(t["read"].clone()).ok())
            {
                for c in read {
                    add_citation(c);
                }
            }
            let mut text = if compact {
                m.text.clone()
            } else {
                history[i].text.clone()
            };
            if m.role == "user" {
                let names: Vec<&str> = files
                    .iter()
                    .filter(|f| f.seq == Some(m.seq))
                    .map(|f| f.name.as_str())
                    .collect();
                if !names.is_empty() {
                    text.push_str(&format!("\n[attached: {}]", names.join(", ")));
                }
            }
            (
                if compact {
                    "earlier summary"
                } else if m.role == "assistant" {
                    "assistant"
                } else {
                    "person"
                },
                withhold_secret_lines(&truncate_chars(&text, limit)).0,
            )
        };
        turns.push((label.to_string(), text));
    }
    let covered = span
        .iter()
        .filter(|m| m.kind != korestra_storage::chat::KIND_COMPACT)
        .count();
    let project_name: String =
        sqlx::query_scalar("SELECT name FROM projects WHERE tenant_id = $1 AND id = $2")
            .bind(context.tenant_id.as_uuid())
            .bind(project.as_uuid())
            .fetch_optional(&pool)
            .await?
            .unwrap_or_default();
    let policy_epoch = scope
        .as_ref()
        .map(|s| s.policy_epoch.to_string())
        .unwrap_or_else(|| "local".into());
    let budget = model.input_budget_tokens();
    let mut request = korestra_model::CompactRequest {
        context,
        purpose: "chat-compact".into(),
        policy_epoch,
        budget: korestra_model::Budget {
            max_total_cost_micros: 10_000_000,
        },
        project_name,
        focus: focus.clone(),
        conversation: String::new(),
    };
    let room = budget
        .saturating_sub(korestra_model::compact_overhead_tokens(&request))
        .saturating_mul(85)
        / 100;
    request.conversation = fit_conversation(&turns, room);
    let cap = SUMMARY_MAX_TOKENS.min(budget / 10).max(300);

    let seq = store.begin_compaction(context, project, session).await?;
    let feed = crate::turn_feed::open(session, *context.principal_id.as_uuid());
    Ok(crate::settings::spawn(async move {
        let _finish_guard = crate::turn_feed::FinishGuard::new(feed.clone());
        feed.publish(TurnEvent::Status {
            text: format!("Compacting the conversation with {model_name}…"),
        });
        let start = model.usage();
        let heartbeat = {
            let store = ChatStore::new(pool.clone());
            async move {
                let every = heartbeat_every();
                loop {
                    tokio::time::sleep(every).await;
                    let _ = store.touch_turn(context, project, session, seq).await;
                }
            }
        };
        let outcome = tokio::select! {
            _ = heartbeat => unreachable!("the heartbeat never ends"),
            r = model.run_chat_compaction(&request) => Some(r),
            _ = feed.stopped() => None,
        };
        let spend = crate::model_usage::Spend::of(&model, &model_name, &start);
        let written = match outcome {
            None => {
                store
                    .fail_turn(context, project, session, seq, "Compaction stopped by you.")
                    .await
            }
            Some(Ok(done)) => {
                let mut summary = withhold_secret_lines(&done.summary).0;
                if korestra_model::estimate_tokens(&summary) > cap {
                    summary = format!(
                        "{}\n[…cut to fit]",
                        truncate_to_tokens(&summary, cap).trim_end()
                    );
                }
                let mut reply = serde_json::json!({
                    "mode": "compact",
                    "model": model_name,
                    "effort": effort,
                    "covered": covered,
                    "focus": focus,
                    "notes": [],
                });
                if spend.usage.calls > 0 {
                    reply["usage"] = serde_json::to_value(&spend).unwrap_or_default();
                }
                store
                    .complete_turn_with(
                        context, project, session, seq, &summary, &reply, &citations, None,
                    )
                    .await
            }
            Some(Err(e)) => {
                tracing::warn!(error = %e, "chat compaction failed");
                store
                    .fail_turn(
                        context,
                        project,
                        session,
                        seq,
                        &format!("The conversation could not be compacted: {e}. Nothing changed; try again."),
                    )
                    .await
            }
        };
        if let Err(e) = written {
            tracing::warn!(error = %e, "chat compaction could not be stored");
        }
        if spend.usage.calls > 0 {
            if let Err(e) = crate::model_usage::record_chat_reply(
                &pool,
                *context.tenant_id.as_uuid(),
                *project.as_uuid(),
                session,
                seq,
                &spend,
            )
            .await
            {
                tracing::warn!(error = %e, "chat compaction usage could not be stored");
            }
        }
        feed.finish();
    }))
}

#[derive(Debug, Deserialize)]
pub struct SendMessage {
    pub message: String,
    #[serde(default = "default_true")]
    pub include_sources: bool,
    #[serde(default)]
    pub include_pending: bool,
    /// Picked in the chat screen; must be on `GET /api/v1/models`.
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub effort: Option<String>,
    /// The caller's unsent files this question carries.
    #[serde(default)]
    pub attachments: Vec<Uuid>,
    /// Where the person picked for this message's commands to run, when the
    /// execution place offers a choice ([`crate::exec_place::ExecutionPlace::pick`]).
    #[serde(default)]
    pub place: Option<Uuid>,
}

impl SendMessage {
    fn options(&self) -> TurnOptions {
        TurnOptions {
            include_sources: self.include_sources,
            include_pending: self.include_pending,
        }
    }
}

/// The names of the caller's unsent files `ids`; refused when one is not
/// one of them (already sent, someone else's, gone), when there are too many,
/// or when `model` cannot read one.
pub(crate) async fn unsent_files(
    pool: &PgPool,
    context: RequestContext,
    project: ProjectId,
    ids: &[Uuid],
    model: Option<&str>,
) -> Result<Vec<String>, ApiError> {
    if ids.len() > crate::chat_attachments::MAX_FILES_PER_MESSAGE {
        return Err(bad_request("too_many_attachments"));
    }
    let store = ChatStore::new(pool.clone());
    let mut metas = Vec::new();
    for id in ids {
        match store
            .attachment(context, project, *id)
            .await
            .map_err(|e| failed(e.into()))?
        {
            Some(f) if f.meta.seq.is_none() => metas.push(f.meta),
            _ => return Err(not_found("attachment_not_found")),
        }
    }
    if metas
        .iter()
        .any(|m| crate::chat_attachments::needs(m).is_some())
    {
        let takes = match model {
            Some(m) => crate::chat_attachments::takes_for(m).await,
            None => crate::chat_attachments::Takes::none(),
        };
        if let Some(why) = crate::chat_attachments::unreadable(&metas, &takes, model) {
            return Err((
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(serde_json::json!({
                    "error": "model_cannot_read_file",
                    "detail": format!("{why}. Pick a model that can, or remove the file."),
                })),
            ));
        }
    }
    Ok(metas.into_iter().map(|m| m.name).collect())
}

#[derive(Debug, Deserialize)]
pub struct ChatListQuery {
    /// Words every listed chat holds in its title or its readable messages.
    #[serde(default)]
    pub q: Option<String>,
    /// Maximum number of chats to return (1–500; default 500).
    #[serde(default)]
    pub limit: Option<i64>,
    /// Zero-based offset into the chat list.
    #[serde(default)]
    pub offset: Option<i64>,
}

/// `GET /api/v1/projects/{id}/chats[?q=words&limit=50&offset=0]`
pub async fn list_chats(
    State(state): State<AppState>,
    caller: Caller,
    Path(project_id): Path<Uuid>,
    axum::extract::Query(query): axum::extract::Query<ChatListQuery>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let project = ProjectId::from_uuid(project_id);
    let pool = guard_project(&state, &caller, project).await?;
    if let Some(q) = query.q.as_deref().filter(|q| !q.trim().is_empty()) {
        let scope = state.source_scope(&caller, project).await?;
        let sessions = search_sessions(&pool, caller.context, project, scope, q)
            .await
            .map_err(failed)?;
        return Ok(Json(serde_json::json!({ "sessions": sessions })));
    }
    let (sessions, has_more) = list_sessions_page(
        &pool,
        caller.context,
        project,
        query.limit.unwrap_or(50),
        query.offset.unwrap_or(0),
    )
    .await
    .map_err(failed)?;
    // Others' chats the caller may read say whose.
    let owners: Vec<Uuid> = sessions.iter().filter_map(|s| s.owner).collect();
    let names =
        crate::custom_agents::names_of(&pool, *caller.context.tenant_id.as_uuid(), &owners).await;
    let sessions: Vec<serde_json::Value> = sessions
        .into_iter()
        .map(|s| {
            let by = s.owner.and_then(|o| names.get(&o).cloned());
            let mut v = serde_json::to_value(&s).unwrap_or_default();
            if let Some(by) = by {
                v["owner_name"] = serde_json::json!(by);
            }
            v
        })
        .collect();
    Ok(Json(
        serde_json::json!({ "sessions": sessions, "has_more": has_more }),
    ))
}

#[derive(Debug, Deserialize)]
pub struct RenameChat {
    pub title: String,
}

/// `PUT /api/v1/projects/{id}/chats/{session_id}` `{"title"}` — rename one
/// of the caller's chats.
pub async fn rename_chat(
    State(state): State<AppState>,
    caller: Caller,
    Path((project_id, session_id)): Path<(Uuid, Uuid)>,
    Json(body): Json<RenameChat>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let project = ProjectId::from_uuid(project_id);
    let pool = guard_project(&state, &caller, project).await?;
    if body.title.trim().is_empty() {
        return Err(bad_request("title_required"));
    }
    let session = ChatStore::new(pool.clone())
        .rename_session(caller.context, project, session_id, body.title.trim())
        .await
        .map_err(|e| failed(e.into()))?
        .ok_or_else(|| not_found("chat_not_found"))?;
    Ok(Json(serde_json::json!({ "session": session })))
}

/// `POST /api/v1/projects/{id}/chats` — a new session, and its first turn.
pub async fn create_chat(
    State(state): State<AppState>,
    caller: Caller,
    Path(project_id): Path<Uuid>,
    Json(body): Json<SendMessage>,
) -> Result<(StatusCode, Json<serde_json::Value>), ApiError> {
    let project = ProjectId::from_uuid(project_id);
    let pool = guard_project(&state, &caller, project).await?;
    check_message_with(&body.message, !body.attachments.is_empty())?;
    // A refused pick or file must not leave an empty session behind.
    let picked = crate::exec_place::installed()
        .pick(
            &crate::exec_place::ExecCtx {
                pool: pool.clone(),
                tenant: *caller.context.tenant_id.as_uuid(),
                project: project_id,
                person: Some(*caller.context.principal_id.as_uuid()),
                shared: state.shared.is_some(),
            },
            body.place,
            &[],
        )
        .await?;
    let model = as_person(
        &pool,
        caller.context,
        pick_chat_model(body.model.as_deref(), body.effort.as_deref()),
    )
    .await?;
    let names = as_person(
        &pool,
        caller.context,
        unsent_files(
            &pool,
            caller.context,
            project,
            &body.attachments,
            model.as_ref().map(|(_, name, _)| name.as_str()),
        ),
    )
    .await?;
    let scope = state.source_scope(&caller, project).await?;
    let title = if body.message.trim().is_empty() {
        names.join(", ")
    } else {
        body.message.clone()
    };
    let mut session = create_session(&pool, caller.context, project, &title)
        .await
        .map_err(failed)?;
    start_turn_as(
        crate::OwnedRunCtx {
            pool,
            evidence: state.evidence.clone(),
            model,
            live: Some(std::sync::Arc::new(
                LiveConnectors::fresh(caller.context.tenant_id).await,
            )),
            context: caller.context,
            project,
            scope,
        },
        TurnLaunch {
            session: session.id,
            message: body.message.clone(),
            options: body.options(),
            owner: None,
            attachments: body.attachments.clone(),
            media: None,
            picked,
        },
    )
    .await
    .map_err(failed)?;
    session.pending = true;
    session.messages = 2;
    Ok((
        StatusCode::ACCEPTED,
        Json(serde_json::json!({ "session": session })),
    ))
}

/// `GET /api/v1/projects/{id}/chats/{session_id}`
pub async fn get_chat(
    State(state): State<AppState>,
    caller: Caller,
    Path((project_id, session_id)): Path<(Uuid, Uuid)>,
) -> Result<Json<SessionView>, ApiError> {
    let project = ProjectId::from_uuid(project_id);
    let pool = guard_project(&state, &caller, project).await?;
    let (mut view, _) = readable_session(&state, &caller, &pool, project, session_id).await?;
    // A proposed change shows what became of it (applied, dismissed…).
    let ids: Vec<Uuid> = view
        .messages
        .iter()
        .filter_map(|m| m.reply.as_ref()?.get("actions")?.as_array().cloned())
        .flatten()
        .filter_map(|a| a.get("id")?.as_str().and_then(|i| Uuid::parse_str(i).ok()))
        .collect();
    if !ids.is_empty() {
        let now = crate::chat_actions::statuses(
            &pool,
            *caller.context.tenant_id.as_uuid(),
            project_id,
            &ids,
        )
        .await
        .map_err(|e| failed(e.into()))?;
        for m in &mut view.messages {
            if let Some(actions) = m
                .reply
                .as_mut()
                .and_then(|r| r.get_mut("actions"))
                .and_then(|a| a.as_array_mut())
            {
                for a in actions {
                    let id = a
                        .get("id")
                        .and_then(|i| i.as_str())
                        .and_then(|i| Uuid::parse_str(i).ok());
                    if let Some(now) = id.and_then(|i| now.get(&i)) {
                        a["status"] = serde_json::json!(now.status);
                        a["result"] = serde_json::json!(now.result);
                        if crate::writeback::is_write(a["kind"].as_str().unwrap_or("")) {
                            a["draft"] = now.draft.clone();
                        }
                        if a.get("preview").is_none() {
                            if let Some(preview) = &now.preview {
                                a["preview"] = preview.clone();
                            }
                        }
                    }
                }
            }
        }
    }
    if view.pending && view.follow_live {
        let me = *caller.context.principal_id.as_uuid();
        if let Some(feed) = crate::turn_feed::get(session_id).filter(|f| f.asker() == me) {
            let state = feed.state();
            if !state.done {
                view.live = Some(state);
            }
        }
    }
    Ok(Json(view))
}

/// `GET /api/v1/projects/{id}/chats/{session}/files/{file}` — a file the chat
/// wrote: the chat's owner only, as an attachment, never
/// rendered.
pub async fn download_chat_file(
    State(state): State<AppState>,
    caller: Caller,
    Path((project_id, session_id, file_id)): Path<(Uuid, Uuid, Uuid)>,
) -> Result<axum::response::Response, ApiError> {
    use axum::response::IntoResponse;
    let project = ProjectId::from_uuid(project_id);
    let pool = guard_project(&state, &caller, project).await?;
    let store = ChatStore::new(pool.clone());
    let mut found = store
        .file(caller.context, project, session_id, file_id)
        .await
        .map_err(|e| failed(e.into()))?;
    // A file of someone else's run: only one a reply the caller may still
    // read offers.
    if found.is_none() {
        if let Ok((view, owner)) =
            readable_session(&state, &caller, &pool, project, session_id).await
        {
            let wanted = file_id.to_string();
            let offered = view.messages.iter().any(|m| {
                m.status != "withdrawn"
                    && m.reply.as_ref().is_some_and(|r| {
                        r.get("files")
                            .and_then(|f| f.as_array())
                            .is_some_and(|files| {
                                files.iter().any(|f| f["id"].as_str() == Some(wanted.as_str()))
                            })
                            // An image the reply shows.
                            || r.get("images").and_then(|f| f.as_array()).is_some_and(
                                |images| {
                                    images
                                        .iter()
                                        .any(|i| i["file"].as_str() == Some(wanted.as_str()))
                                },
                            )
                    })
            });
            if offered {
                found = store
                    .file(owner, project, session_id, file_id)
                    .await
                    .map_err(|e| failed(e.into()))?;
            }
        }
    }
    let (name, media_type, content) = found.ok_or_else(|| not_found("file_not_found"))?;
    // The name is already reduced to safe characters; quotes and backslashes
    // cannot occur, but the header is built defensively anyway. Nothing in a
    // file runs, even opened on its own (an SVG's script).
    let disposition = format!(
        "attachment; filename=\"{}\"",
        name.replace(['"', '\\'], "_")
    );
    Ok((
        [
            (axum::http::header::CONTENT_TYPE, media_type),
            (axum::http::header::CONTENT_DISPOSITION, disposition),
            (
                axum::http::header::X_CONTENT_TYPE_OPTIONS,
                "nosniff".to_string(),
            ),
            (
                axum::http::header::CACHE_CONTROL,
                "private, no-store".to_string(),
            ),
            (
                axum::http::header::CONTENT_SECURITY_POLICY,
                "default-src 'none'; style-src 'unsafe-inline'; sandbox".to_string(),
            ),
        ],
        content,
    )
        .into_response())
}

/// One feed event as a Server-Sent Event.
fn sse_event(e: &TurnEvent) -> axum::response::sse::Event {
    use axum::response::sse::Event;
    let (name, data) = match e {
        TurnEvent::Status { text } => ("status", serde_json::json!({ "text": text })),
        TurnEvent::ToolStart { tool, detail } => (
            "tool",
            serde_json::json!({ "phase": "start", "tool": tool, "detail": detail }),
        ),
        TurnEvent::ToolDone { step } => (
            "tool",
            serde_json::json!({
                "phase": "done", "tool": step.tool, "detail": step.detail,
                "outcome": step.outcome, "command": step.command,
            }),
        ),
        TurnEvent::Text { delta } => ("text", serde_json::json!({ "delta": delta })),
        TurnEvent::Thinking { delta } => ("thinking", serde_json::json!({ "delta": delta })),
        TurnEvent::Reset => ("reset", serde_json::json!({})),
        TurnEvent::Approval {
            id,
            command,
            place,
            check,
            mcp,
        } => {
            let mut body = serde_json::json!({"phase": "ask", "id": id, "command": command, "place": place,
                               "check": check});
            if let Some(m) = mcp {
                body["mcp"] = serde_json::json!(m);
            }
            ("approval", body)
        }
        TurnEvent::Approved { id, run } => (
            "approval",
            serde_json::json!({"phase": "answered", "id": id, "run": run}),
        ),
        TurnEvent::Question(q) => (
            "question",
            serde_json::json!({"phase": "ask", "question": q}),
        ),
        TurnEvent::Answered { id, answer } => (
            "question",
            serde_json::json!({"phase": "answered", "id": id, "answer": answer}),
        ),
        TurnEvent::Context(used) => ("context", serde_json::json!(used)),
        TurnEvent::Usage(spend) => ("usage", serde_json::json!(spend)),
    };
    Event::default().event(name).data(data.to_string())
}

/// `GET /api/v1/projects/{id}/chats/{session_id}/events` — follow a thinking
/// chat live: first the state
/// so far (`snapshot`), then `status`, `tool`, `text` and `reset` events as
/// they happen, and `done` once the verified reply is stored. A chat with
/// nothing pending here (finished, or running in another process) gets
/// `done` at once, and the page loads the stored message.
pub async fn chat_events(
    State(state): State<AppState>,
    caller: Caller,
    Path((project_id, session_id)): Path<(Uuid, Uuid)>,
) -> Result<axum::response::Response, ApiError> {
    use axum::response::sse::{Event, KeepAlive, Sse};
    use axum::response::IntoResponse;
    use futures_util::StreamExt;
    let project = ProjectId::from_uuid(project_id);
    let pool = guard_project(&state, &caller, project).await?;
    // Whoever asked the turn follows it;
    // anyone else who may read the chat reads it when it is stored.
    if ChatStore::new(pool.clone())
        .access(caller.context, project, session_id)
        .await
        .map_err(|e| failed(e.into()))?
        .is_none()
    {
        return Err(not_found("chat_not_found"));
    }
    let me = *caller.context.principal_id.as_uuid();
    let done = || Event::default().event("done").data("{}");
    type Item = Result<Event, std::convert::Infallible>;
    let stream: futures_util::stream::BoxStream<'static, Item> =
        match crate::turn_feed::get(session_id).filter(|f| f.asker() == me) {
            None => futures_util::stream::iter(vec![Ok(done())]).boxed(),
            Some(feed) => {
                let (snapshot, rx) = feed.follow();
                let first = Event::default()
                    .event("snapshot")
                    .data(serde_json::to_string(&snapshot).unwrap_or_default());
                if snapshot.done {
                    futures_util::stream::iter(vec![Ok(first), Ok(done())]).boxed()
                } else {
                    enum Phase {
                        First(Event),
                        Live,
                        End,
                    }
                    futures_util::stream::unfold(
                        (rx, Phase::First(first), feed),
                        move |(mut rx, phase, feed)| async move {
                            match phase {
                                Phase::End => None,
                                Phase::First(e) => Some((Ok(e), (rx, Phase::Live, feed))),
                                Phase::Live => match rx.recv().await {
                                    Ok(crate::turn_feed::FeedMsg::Event(ev)) => {
                                        Some((Ok(sse_event(&ev)), (rx, Phase::Live, feed)))
                                    }
                                    Ok(crate::turn_feed::FeedMsg::Done) => Some((
                                        Ok(Event::default().event("done").data("{}")),
                                        (rx, Phase::End, feed),
                                    )),
                                    // Fell behind: send the whole state again; if the turn
                                    // already finished, close the stream instead of hanging.
                                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                                        let state = feed.state();
                                        let next_phase =
                                            if state.done { Phase::End } else { Phase::Live };
                                        let snap = Event::default().event("snapshot").data(
                                            serde_json::to_string(&state).unwrap_or_default(),
                                        );
                                        Some((Ok(snap), (rx, next_phase, feed)))
                                    }
                                    Err(tokio::sync::broadcast::error::RecvError::Closed) => None,
                                },
                            }
                        },
                    )
                    .boxed()
                }
            }
        };
    let mut resp = Sse::new(stream)
        .keep_alive(KeepAlive::default())
        .into_response();
    // Proxies must not hold the stream back.
    resp.headers_mut().insert(
        "x-accel-buffering",
        axum::http::HeaderValue::from_static("no"),
    );
    Ok(resp)
}

/// `POST /api/v1/projects/{id}/chats/{session_id}/messages` — continue.
pub async fn send_chat_message(
    State(state): State<AppState>,
    caller: Caller,
    Path((project_id, session_id)): Path<(Uuid, Uuid)>,
    Json(body): Json<SendMessage>,
) -> Result<(StatusCode, Json<serde_json::Value>), ApiError> {
    let project = ProjectId::from_uuid(project_id);
    let pool = guard_project(&state, &caller, project).await?;
    check_message_with(&body.message, !body.attachments.is_empty())?;
    if AnswerService::new(pool.clone())
        .delivery_suppressed(caller.context.tenant_id, project)
        .await
        .map_err(|e| failed(e.into()))?
    {
        return Err(not_found("chat_not_found"));
    }
    // A chat the caller may ask in — their turn, on their model and logins.
    let access = ChatStore::new(pool.clone())
        .access(caller.context, project, session_id)
        .await
        .map_err(|e| failed(e.into()))?
        .ok_or_else(|| not_found("chat_not_found"))?;
    if access.role == korestra_storage::chat::ChatRole::Read {
        return Err((
            StatusCode::FORBIDDEN,
            Json(serde_json::json!({
                "error": "read_only_chat",
                "detail": crate::texts::text(
                    "chat.read-only",
                    "you may read this chat but not ask in it",
                ),
            })),
        ));
    }
    // An agent's run answers with the agent's model unless the person picks
    // one.
    let agent_default = match ChatStore::new(pool.clone())
        .session_agent(*caller.context.tenant_id.as_uuid(), project, session_id)
        .await
        .map_err(|e| failed(e.into()))?
    {
        Some(agent) => crate::custom_agents::load(
            &pool,
            *caller.context.tenant_id.as_uuid(),
            project_id,
            agent,
        )
        .await
        .map_err(|e| failed(e.into()))?
        .map(|row| (row.model, row.effort, row.tags))
        .unwrap_or_default(),
        None => (None, None, vec![]),
    };
    let picked = crate::exec_place::installed()
        .pick(
            &crate::exec_place::ExecCtx {
                pool: pool.clone(),
                tenant: *caller.context.tenant_id.as_uuid(),
                project: project_id,
                person: Some(*caller.context.principal_id.as_uuid()),
                shared: state.shared.is_some(),
            },
            body.place,
            &agent_default.2,
        )
        .await?;
    let model = crate::custom_agents::agent_model(
        &pool,
        caller.context,
        body.model.as_deref(),
        agent_default.0.as_deref(),
        body.effort.as_deref().or(agent_default.1.as_deref()),
    )
    .await?;
    as_person(
        &pool,
        caller.context,
        unsent_files(
            &pool,
            caller.context,
            project,
            &body.attachments,
            model.as_ref().map(|(_, name, _)| name.as_str()),
        ),
    )
    .await?;
    let scope = state.source_scope(&caller, project).await?;
    start_turn_as(
        crate::OwnedRunCtx {
            pool,
            evidence: state.evidence.clone(),
            model,
            live: Some(std::sync::Arc::new(
                LiveConnectors::fresh(caller.context.tenant_id).await,
            )),
            context: caller.context,
            project,
            scope,
        },
        TurnLaunch {
            session: session_id,
            message: body.message.clone(),
            options: body.options(),
            owner: Some(access.owner),
            attachments: body.attachments.clone(),
            media: None,
            picked,
        },
    )
    .await
    .map_err(failed)?;
    Ok((
        StatusCode::ACCEPTED,
        Json(serde_json::json!({ "started": true })),
    ))
}

#[derive(Debug, Deserialize)]
pub struct ApprovalBody {
    pub run: bool,
    #[serde(default)]
    pub always_allow: crate::turn_feed::ApprovalScope,
}

/// `POST /api/v1/projects/{id}/chats/{session_id}/approvals/{approval_id}` —
/// `{"run": true|false, "always_allow": "once"|"tool"|"server"}`: the chat's
/// owner allows or refuses the command or MCP tool call its turn is waiting on.
pub async fn answer_approval(
    State(state): State<AppState>,
    caller: Caller,
    Path((project_id, session_id, approval)): Path<(Uuid, Uuid, Uuid)>,
    Json(body): Json<ApprovalBody>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let project = ProjectId::from_uuid(project_id);
    guard_project(&state, &caller, project).await?;
    let decision = crate::turn_feed::ApprovalDecision {
        run: body.run,
        always_allow: if body.run {
            body.always_allow
        } else {
            crate::turn_feed::ApprovalScope::Once
        },
    };
    // Only the person whose turn it is answers.
    let answered = crate::turn_feed::get(session_id)
        .filter(|f| f.asker() == *caller.context.principal_id.as_uuid())
        .is_some_and(|f| f.answer_with(approval, decision));
    if !answered {
        return Err(not_found("no_command_waiting"));
    }
    Ok(Json(serde_json::json!({
        "answered": true,
        "run": body.run,
        "always_allow": decision.always_allow,
    })))
}

/// `POST /api/v1/projects/{id}/chats/{session_id}/questions/{question_id}` —
/// `{"chose": ["label"], "other": "their words"}`: the person whose turn it
/// is answers the question it waits on.
pub async fn answer_question(
    State(state): State<AppState>,
    caller: Caller,
    Path((project_id, session_id, question)): Path<(Uuid, Uuid, Uuid)>,
    Json(body): Json<crate::turn_feed::QuestionAnswer>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let project = ProjectId::from_uuid(project_id);
    guard_project(&state, &caller, project).await?;
    if let Some(other) = body.other.as_deref().filter(|o| !o.trim().is_empty()) {
        check_message(other)?;
    }
    let Some(feed) = crate::turn_feed::get(session_id)
        .filter(|f| f.asker() == *caller.context.principal_id.as_uuid())
    else {
        return Err(not_found("no_question_waiting"));
    };
    match feed.answer_question(question, &body) {
        Ok(Some(answer)) => Ok(Json(
            serde_json::json!({"answered": true, "answer": answer}),
        )),
        Ok(None) => Err(not_found("no_question_waiting")),
        Err(why) => Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(serde_json::json!({"error": why})),
        )),
    }
}

#[derive(Debug, Default, Deserialize)]
pub struct CompactBody {
    /// What the person wants the summary to keep (`/compact <focus>`).
    #[serde(default)]
    pub focus: Option<String>,
    /// Picked in the chat screen, as for a message.
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub effort: Option<String>,
}

/// `POST /api/v1/projects/{id}/chats/{session_id}/compact` — compact the
/// conversation.
pub async fn compact_chat(
    State(state): State<AppState>,
    caller: Caller,
    Path((project_id, session_id)): Path<(Uuid, Uuid)>,
    Json(body): Json<CompactBody>,
) -> Result<(StatusCode, Json<serde_json::Value>), ApiError> {
    let project = ProjectId::from_uuid(project_id);
    let pool = guard_project(&state, &caller, project).await?;
    if body.focus.as_deref().map_or(0, |f| f.chars().count()) > MAX_FOCUS_CHARS {
        return Err(bad_request("focus_too_long"));
    }
    if AnswerService::new(pool.clone())
        .delivery_suppressed(caller.context.tenant_id, project)
        .await
        .map_err(|e| failed(e.into()))?
    {
        return Err(not_found("chat_not_found"));
    }
    let model = as_person(
        &pool,
        caller.context,
        pick_chat_model(body.model.as_deref(), body.effort.as_deref()),
    )
    .await?;
    let scope = state.source_scope(&caller, project).await?;
    start_compaction(
        pool,
        model,
        caller.context,
        project,
        scope,
        session_id,
        body.focus,
    )
    .await
    .map_err(failed)?;
    Ok((
        StatusCode::ACCEPTED,
        Json(serde_json::json!({ "started": true })),
    ))
}

/// `POST /api/v1/projects/{id}/chats/{session_id}/stop` — stop the reply
/// being written.
pub async fn stop_chat(
    State(state): State<AppState>,
    caller: Caller,
    Path((project_id, session_id)): Path<(Uuid, Uuid)>,
) -> Result<(StatusCode, Json<serde_json::Value>), ApiError> {
    let project = ProjectId::from_uuid(project_id);
    let pool = guard_project(&state, &caller, project).await?;
    match stop_turn(&pool, caller.context, project, session_id).await {
        Ok(true) => Ok((
            StatusCode::ACCEPTED,
            Json(serde_json::json!({ "stopped": true })),
        )),
        Ok(false) => Err((
            StatusCode::CONFLICT,
            Json(serde_json::json!({
                "error": "not_running",
                "detail": "no reply is being written in this chat",
            })),
        )),
        Err(e) => Err(failed(e)),
    }
}

/// `DELETE /api/v1/projects/{id}/chats/{session_id}`
pub async fn delete_chat(
    State(state): State<AppState>,
    caller: Caller,
    Path((project_id, session_id)): Path<(Uuid, Uuid)>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let project = ProjectId::from_uuid(project_id);
    let pool = guard_project(&state, &caller, project).await?;
    if delete_session(&pool, caller.context, project, session_id)
        .await
        .map_err(failed)?
    {
        Ok(Json(serde_json::json!({ "deleted": session_id })))
    } else {
        Err(not_found("chat_not_found"))
    }
}
