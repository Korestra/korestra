// SPDX-License-Identifier: Apache-2.0
//! Stored chat sessions.
//!
//! Plain persistence. Every query filters by tenant, project AND the owning
//! principal — a conversation belongs to one person; another program may let
//! others read or ask in it ([`set_others_mode`]; `access` says who may do
//! what).
//! Re-authorizing what a stored reply cites is the caller's job
//! (`korestra-api::chat`), because it needs the caller's source scope; this module
//! only stores and returns rows.

use chrono::{DateTime, Utc};
use korestra_domain::{ProjectId, RequestContext};
use serde::{Deserialize, Serialize};
use sqlx::{PgPool, Row};
use uuid::Uuid;

/// A turn still `pending` that has not been heard from for this long was cut
/// off (the process stopped mid-turn). It is reported as interrupted and no
/// longer blocks the session. "Heard from" is the row's `updated_at`: a running
/// turn writes its progress and, every minute, a heartbeat
/// (`ChatStore::touch_turn`), so a long reply is never called interrupted
/// merely for being long.
pub const STALE_PENDING_MINUTES: i32 = 10;

#[derive(Debug, thiserror::Error)]
pub enum ChatStoreError {
    #[error("database: {0}")]
    Db(#[from] sqlx::Error),
    #[error("no such chat session")]
    NotFound,
    #[error("this session is already waiting for a reply")]
    TurnInProgress,
    /// A file named with a question is not one of the caller's unsent files.
    #[error("an attached file was not found, or was already sent")]
    AttachmentNotFound,
}

/// What a stored reply rests on: a claim id or a source revision id.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredCitation {
    pub kind: String,
    pub id: Uuid,
}

#[derive(Debug, Clone, Serialize)]
pub struct SessionSummary {
    pub id: Uuid,
    pub title: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    /// A reply is being composed right now.
    pub pending: bool,
    pub messages: i64,
    /// The custom agent this session is a run of.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<Uuid>,
    /// `chat` | `manual` | `schedule`
    pub trigger: String,
    /// Whose session this is, when it is not the caller's ([`set_others_mode`]).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner: Option<Uuid>,
    /// What the caller may do in a session that is not theirs: `read`, or
    /// `continue` (ask in it).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
}

/// What the caller may do with a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChatRole {
    Owner,
    /// May ask in it.
    Continue,
    /// May read it.
    Read,
}

impl ChatRole {
    fn from_mode(mode: &str) -> ChatRole {
        if mode == MODE_CONTINUE {
            ChatRole::Continue
        } else {
            ChatRole::Read
        }
    }

    pub fn mode(&self) -> Option<&'static str> {
        match self {
            ChatRole::Owner => None,
            ChatRole::Continue => Some(MODE_CONTINUE),
            ChatRole::Read => Some(MODE_READ),
        }
    }
}

/// What someone other than its owner may do in a session.
pub const MODE_READ: &str = "read";
pub const MODE_CONTINUE: &str = "continue";

/// What the caller may do in a session that is not theirs, as SQL another
/// program supplies: an expression over the session `s` and the caller
/// (written `{caller}`) giving `read`, `continue`, or NULL. Without one, a
/// session is its owner's alone.
static OTHERS_MODE: std::sync::RwLock<&'static str> = std::sync::RwLock::new("NULL::text");

/// Name the SQL of [`OTHERS_MODE`] for this process.
pub fn set_others_mode(sql: &'static str) {
    if let Ok(mut m) = OTHERS_MODE.write() {
        *m = sql;
    }
}

/// The SQL of [`set_others_mode`] for the caller written `caller` (`$3`, say).
pub fn others_mode(caller: &str) -> String {
    let sql = OTHERS_MODE.read().map(|m| *m).unwrap_or("NULL::text");
    format!("({})", sql.replace("{caller}", caller))
}

/// The caller's access to one session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChatAccess {
    pub owner: Uuid,
    pub role: ChatRole,
    pub agent_id: Option<Uuid>,
}

/// Which sessions a listing shows.
#[derive(Debug, Clone, Copy)]
enum Listing {
    /// The caller's plain chats (not agent runs).
    Chats,
    /// One agent's runs: the caller's and those they may see.
    Agent(Uuid),
}

#[derive(Debug, Clone)]
pub struct StoredMessage {
    pub seq: i32,
    pub role: String,
    /// `complete` | `pending` | `failed` | `withdrawn` | `interrupted` | `stopped`
    /// (a stale `pending`, computed on read).
    pub status: String,
    pub text: String,
    pub reply: Option<serde_json::Value>,
    pub citations: Vec<StoredCitation>,
    pub created_at: DateTime<Utc>,
    /// What the turn read, for the turns after it (V35; never for the page).
    pub transcript: Option<serde_json::Value>,
    /// `message` | `compact` (V36): a compaction row holds the summary of
    /// the conversation before it.
    pub kind: String,
    /// Who asked this question (or the question this reply answers), when
    /// not the chat's owner.
    pub asked_by: Option<Uuid>,
}

/// `StoredMessage::kind` of a compaction row.
pub const KIND_COMPACT: &str = "compact";

/// A session title from its first question: one line, bounded.
pub fn title_from(message: &str) -> String {
    let line = message.split_whitespace().collect::<Vec<_>>().join(" ");
    if line.chars().count() <= 80 {
        line
    } else {
        let mut t: String = line.chars().take(79).collect();
        t.push('…');
        t
    }
}

/// `%term%` for ILIKE, with the term's own `%`, `_` and `\\` taken literally.
fn like_pattern(term: &str) -> String {
    let mut out = String::from("%");
    for c in term.chars() {
        if matches!(c, '%' | '_' | '\\') {
            out.push('\\');
        }
        out.push(c);
    }
    out.push('%');
    out
}

pub struct ChatStore {
    pool: PgPool,
}

impl ChatStore {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    pub async fn create_session(
        &self,
        ctx: RequestContext,
        project: ProjectId,
        title: &str,
    ) -> Result<SessionSummary, ChatStoreError> {
        let id = Uuid::new_v4();
        let now = Utc::now();
        sqlx::query(
            "INSERT INTO chat_sessions
               (tenant_id, project_id, id, principal_id, title, created_at, updated_at)
             VALUES ($1,$2,$3,$4,$5,$6,$6)",
        )
        .bind(ctx.tenant_id.as_uuid())
        .bind(project.as_uuid())
        .bind(id)
        .bind(ctx.principal_id.as_uuid())
        .bind(title_from(title))
        .bind(now)
        .execute(&self.pool)
        .await?;
        Ok(SessionSummary {
            id,
            title: title_from(title),
            created_at: now,
            updated_at: now,
            pending: false,
            messages: 0,
            agent_id: None,
            trigger: "chat".into(),
            owner: None,
            mode: None,
        })
    }

    /// A new session that is a run of a custom agent,
    /// owned by `ctx`'s principal.
    pub async fn create_agent_session(
        &self,
        ctx: RequestContext,
        project: ProjectId,
        agent: Uuid,
        trigger: &str,
        schedule: Option<Uuid>,
        title: &str,
    ) -> Result<SessionSummary, ChatStoreError> {
        let id = Uuid::new_v4();
        let now = Utc::now();
        sqlx::query(
            "INSERT INTO chat_sessions
               (tenant_id, project_id, id, principal_id, title, created_at, updated_at,
                agent_id, trigger, schedule_id)
             VALUES ($1,$2,$3,$4,$5,$6,$6,$7,$8,$9)",
        )
        .bind(ctx.tenant_id.as_uuid())
        .bind(project.as_uuid())
        .bind(id)
        .bind(ctx.principal_id.as_uuid())
        .bind(title_from(title))
        .bind(now)
        .bind(agent)
        .bind(trigger)
        .bind(schedule)
        .execute(&self.pool)
        .await?;
        Ok(SessionSummary {
            id,
            title: title_from(title),
            created_at: now,
            updated_at: now,
            pending: false,
            messages: 0,
            agent_id: Some(agent),
            trigger: trigger.to_string(),
            owner: None,
            mode: None,
        })
    }

    async fn listing(
        &self,
        ctx: RequestContext,
        project: ProjectId,
        which: Listing,
    ) -> Result<Vec<SessionSummary>, ChatStoreError> {
        let (rows, _) = self.listing_page(ctx, project, which, 500, 0).await?;
        Ok(rows)
    }

    async fn listing_page(
        &self,
        ctx: RequestContext,
        project: ProjectId,
        which: Listing,
        limit: i64,
        offset: i64,
    ) -> Result<(Vec<SessionSummary>, bool), ChatStoreError> {
        let mode = others_mode("$3");
        let limit = limit.clamp(1, 500);
        let offset = offset.max(0);
        let (scope_filter, other_expr, agent) = match which {
            Listing::Chats => (
                "s.agent_id IS NULL",
                format!("CASE WHEN s.principal_id = $3 THEN NULL ELSE {mode} END"),
                None,
            ),
            Listing::Agent(a) => (
                "s.agent_id = $5",
                format!("CASE WHEN s.principal_id = $3 THEN NULL ELSE {mode} END"),
                Some(a),
            ),
        };
        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            r#"
            WITH visible AS (
                SELECT s.tenant_id, s.project_id, s.id, s.title, s.created_at, s.updated_at,
                       s.agent_id, s.trigger, s.principal_id,
                       {other_expr} AS other_mode
                  FROM chat_sessions s
                 WHERE s.tenant_id = $1 AND s.project_id = $2 AND {scope_filter}
                   AND ($5::uuid IS NULL OR s.agent_id = $5)
            ),
            page AS (
                SELECT tenant_id, project_id, id, title, created_at, updated_at,
                       agent_id, trigger, principal_id, other_mode
                  FROM visible
                 WHERE principal_id = $3 OR other_mode IS NOT NULL
                 ORDER BY updated_at DESC, id DESC
                 LIMIT $6 OFFSET $7
            )
            SELECT p.id, p.title, p.created_at, p.updated_at, p.agent_id, p.trigger,
                   p.principal_id, p.other_mode,
                   (SELECT count(*) FROM chat_messages m
                     WHERE m.tenant_id = p.tenant_id AND m.project_id = p.project_id
                       AND m.session_id = p.id) AS messages,
                   EXISTS (SELECT 1 FROM chat_messages m
                            WHERE m.tenant_id = p.tenant_id AND m.project_id = p.project_id
                              AND m.session_id = p.id AND m.status = 'pending'
                              AND m.updated_at > NOW() - make_interval(mins => $4)) AS pending
              FROM page p
             ORDER BY p.updated_at DESC, p.id DESC
            "#
        )))
        .bind(ctx.tenant_id.as_uuid())
        .bind(project.as_uuid())
        .bind(ctx.principal_id.as_uuid())
        .bind(STALE_PENDING_MINUTES)
        .bind(agent)
        .bind(limit + 1)
        .bind(offset)
        .fetch_all(&self.pool)
        .await?;
        let has_more = rows.len() as i64 > limit;
        let me = *ctx.principal_id.as_uuid();
        let sessions = rows
            .into_iter()
            .take(limit as usize)
            .map(|r| {
                let owner: Uuid = r.get("principal_id");
                let role = r
                    .get::<Option<String>, _>("other_mode")
                    .map(|m| ChatRole::from_mode(&m));
                SessionSummary {
                    id: r.get("id"),
                    title: r.get("title"),
                    created_at: r.get("created_at"),
                    updated_at: r.get("updated_at"),
                    pending: r.get("pending"),
                    messages: r.get("messages"),
                    agent_id: r.get("agent_id"),
                    trigger: r.get("trigger"),
                    owner: (owner != me).then_some(owner),
                    mode: (owner != me)
                        .then(|| role.and_then(|r| r.mode()).map(String::from))
                        .flatten(),
                }
            })
            .collect();
        Ok((sessions, has_more))
    }

    /// The caller's plain chats in a project (not agent runs) and those they
    /// may see, most recently active first.
    pub async fn list_sessions(
        &self,
        ctx: RequestContext,
        project: ProjectId,
    ) -> Result<Vec<SessionSummary>, ChatStoreError> {
        self.listing(ctx, project, Listing::Chats).await
    }

    /// One page of the caller's plain chats in a project (`has_more` says
    /// whether older ones follow).
    pub async fn list_sessions_page(
        &self,
        ctx: RequestContext,
        project: ProjectId,
        limit: i64,
        offset: i64,
    ) -> Result<(Vec<SessionSummary>, bool), ChatStoreError> {
        self.listing_page(ctx, project, Listing::Chats, limit, offset)
            .await
    }

    /// One agent's runs the caller may see: their own, and others' they may
    /// (`owner` names whose).
    pub async fn list_agent_sessions(
        &self,
        ctx: RequestContext,
        project: ProjectId,
        agent: Uuid,
    ) -> Result<Vec<SessionSummary>, ChatStoreError> {
        self.listing(ctx, project, Listing::Agent(agent)).await
    }

    /// One page of an agent's runs (`has_more` says whether older ones follow).
    pub async fn list_agent_sessions_page(
        &self,
        ctx: RequestContext,
        project: ProjectId,
        agent: Uuid,
        limit: i64,
        offset: i64,
    ) -> Result<(Vec<SessionSummary>, bool), ChatStoreError> {
        self.listing_page(ctx, project, Listing::Agent(agent), limit, offset)
            .await
    }

    /// One session of the caller's (a chat or an agent run), or `None`
    /// (someone else's looks exactly like one that does not exist).
    pub async fn session(
        &self,
        ctx: RequestContext,
        project: ProjectId,
        session: Uuid,
    ) -> Result<Option<SessionSummary>, ChatStoreError> {
        let row = sqlx::query(
            r#"
            SELECT s.id, s.title, s.created_at, s.updated_at, s.agent_id, s.trigger,
                   (SELECT count(*) FROM chat_messages m
                     WHERE m.tenant_id = s.tenant_id AND m.project_id = s.project_id
                       AND m.session_id = s.id) AS messages,
                   EXISTS (SELECT 1 FROM chat_messages m
                            WHERE m.tenant_id = s.tenant_id AND m.project_id = s.project_id
                              AND m.session_id = s.id AND m.status = 'pending'
                              AND m.updated_at > NOW() - make_interval(mins => $5)) AS pending
              FROM chat_sessions s
             WHERE s.tenant_id = $1 AND s.project_id = $2 AND s.id = $3 AND s.principal_id = $4
            "#,
        )
        .bind(ctx.tenant_id.as_uuid())
        .bind(project.as_uuid())
        .bind(session)
        .bind(ctx.principal_id.as_uuid())
        .bind(STALE_PENDING_MINUTES)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(|r| SessionSummary {
            id: r.get("id"),
            title: r.get("title"),
            created_at: r.get("created_at"),
            updated_at: r.get("updated_at"),
            pending: r.get("pending"),
            messages: r.get("messages"),
            agent_id: r.get("agent_id"),
            trigger: r.get("trigger"),
            owner: None,
            mode: None,
        }))
    }

    /// Rename one of the caller's sessions. `None` when it is not theirs.
    pub async fn rename_session(
        &self,
        ctx: RequestContext,
        project: ProjectId,
        session: Uuid,
        title: &str,
    ) -> Result<Option<SessionSummary>, ChatStoreError> {
        let done = sqlx::query(
            "UPDATE chat_sessions SET title = $5
              WHERE tenant_id = $1 AND project_id = $2 AND id = $3 AND principal_id = $4",
        )
        .bind(ctx.tenant_id.as_uuid())
        .bind(project.as_uuid())
        .bind(session)
        .bind(ctx.principal_id.as_uuid())
        .bind(title_from(title))
        .execute(&self.pool)
        .await?;
        if done.rows_affected() == 0 {
            return Ok(None);
        }
        self.session(ctx, project, session).await
    }

    /// The caller's plain chats in `project` whose title or stored message
    /// text holds every one of `terms` (case-insensitive substrings), most
    /// recently active first. A first pass only: what a stored reply says is
    /// re-authorized by the caller before it counts (`korestra-api::chat`).
    pub async fn search_candidates(
        &self,
        ctx: RequestContext,
        project: ProjectId,
        terms: &[String],
        limit: i64,
    ) -> Result<Vec<Uuid>, ChatStoreError> {
        if terms.is_empty() {
            return Ok(vec![]);
        }
        let patterns: Vec<String> = terms.iter().map(|t| like_pattern(t)).collect();
        Ok(sqlx::query_scalar::<_, Uuid>(
            r#"
            SELECT s.id FROM chat_sessions s
             WHERE s.tenant_id = $1 AND s.project_id = $2 AND s.principal_id = $3
               AND s.agent_id IS NULL
               AND NOT EXISTS (
                   SELECT 1 FROM unnest($4::text[]) AS p(pat)
                    WHERE s.title NOT ILIKE p.pat ESCAPE '\'
                      AND NOT EXISTS (
                          SELECT 1 FROM chat_messages m
                           WHERE m.tenant_id = s.tenant_id AND m.project_id = s.project_id
                             AND m.session_id = s.id AND m.kind = 'message'
                             AND m.status <> 'withdrawn'
                             AND m.text ILIKE p.pat ESCAPE '\'))
             ORDER BY s.updated_at DESC
             LIMIT $5
            "#,
        )
        .bind(ctx.tenant_id.as_uuid())
        .bind(project.as_uuid())
        .bind(ctx.principal_id.as_uuid())
        .bind(&patterns)
        .bind(limit)
        .fetch_all(&self.pool)
        .await?)
    }

    /// The custom agent a session is a run of, whoever owns it.
    pub async fn session_agent(
        &self,
        tenant: Uuid,
        project: ProjectId,
        session: Uuid,
    ) -> Result<Option<Uuid>, ChatStoreError> {
        Ok(sqlx::query_scalar::<_, Option<Uuid>>(
            "SELECT agent_id FROM chat_sessions WHERE tenant_id = $1 AND project_id = $2 AND id = $3",
        )
        .bind(tenant)
        .bind(project.as_uuid())
        .bind(session)
        .fetch_optional(&self.pool)
        .await?
        .flatten())
    }

    /// What the caller may do with a session: its owner's, or what
    /// [`set_others_mode`] lets them; `None`: neither (or no such session —
    /// the two look alike).
    pub async fn access(
        &self,
        ctx: RequestContext,
        project: ProjectId,
        session: Uuid,
    ) -> Result<Option<ChatAccess>, ChatStoreError> {
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT s.principal_id, s.agent_id, {} AS other_mode
               FROM chat_sessions s
              WHERE s.tenant_id = $1 AND s.project_id = $2 AND s.id = $3",
            others_mode("$4")
        )))
        .bind(ctx.tenant_id.as_uuid())
        .bind(project.as_uuid())
        .bind(session)
        .bind(ctx.principal_id.as_uuid())
        .fetch_optional(&self.pool)
        .await?;
        let Some(r) = row else {
            return Ok(None);
        };
        let owner: Uuid = r.get("principal_id");
        let role = if owner == *ctx.principal_id.as_uuid() {
            Some(ChatRole::Owner)
        } else {
            r.get::<Option<String>, _>("other_mode")
                .map(|m| ChatRole::from_mode(&m))
        };
        Ok(role.map(|role| ChatAccess {
            owner,
            role,
            agent_id: r.get("agent_id"),
        }))
    }

    /// The caller's session's messages in order, or `None` if it is not theirs.
    pub async fn messages(
        &self,
        ctx: RequestContext,
        project: ProjectId,
        session: Uuid,
    ) -> Result<Option<Vec<StoredMessage>>, ChatStoreError> {
        self.load_messages(ctx, project, session, true).await
    }

    /// The caller's session's messages for display, without the stored tool
    /// transcripts (which only later turns read).
    pub async fn messages_for_view(
        &self,
        ctx: RequestContext,
        project: ProjectId,
        session: Uuid,
    ) -> Result<Option<Vec<StoredMessage>>, ChatStoreError> {
        self.load_messages(ctx, project, session, false).await
    }

    async fn load_messages(
        &self,
        ctx: RequestContext,
        project: ProjectId,
        session: Uuid,
        with_transcript: bool,
    ) -> Result<Option<Vec<StoredMessage>>, ChatStoreError> {
        if !self.owns(ctx, project, session).await? {
            return Ok(None);
        }
        let transcript_col = if with_transcript {
            "transcript"
        } else {
            "NULL::jsonb AS transcript"
        };
        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            r#"
            SELECT seq, role, text, reply, citations, created_at, {transcript_col}, kind, asked_by,
                   CASE WHEN status = 'pending'
                             AND updated_at <= NOW() - make_interval(mins => $4)
                        THEN 'interrupted' ELSE status END AS status
              FROM chat_messages
             WHERE tenant_id = $1 AND project_id = $2 AND session_id = $3
             ORDER BY seq
            "#
        )))
        .bind(ctx.tenant_id.as_uuid())
        .bind(project.as_uuid())
        .bind(session)
        .bind(STALE_PENDING_MINUTES)
        .fetch_all(&self.pool)
        .await?;
        Ok(Some(
            rows.into_iter()
                .map(|r| StoredMessage {
                    seq: r.get("seq"),
                    role: r.get("role"),
                    status: r.get("status"),
                    text: r.get("text"),
                    reply: r.get("reply"),
                    citations: serde_json::from_value(r.get("citations")).unwrap_or_default(),
                    created_at: r.get("created_at"),
                    transcript: r.get("transcript"),
                    kind: r.get("kind"),
                    asked_by: r.get("asked_by"),
                })
                .collect(),
        ))
    }

    /// Whether the session is the caller's.
    pub async fn owns(
        &self,
        ctx: RequestContext,
        project: ProjectId,
        session: Uuid,
    ) -> Result<bool, ChatStoreError> {
        Ok(sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM chat_sessions
                             WHERE tenant_id = $1 AND project_id = $2 AND id = $3
                               AND principal_id = $4)",
        )
        .bind(ctx.tenant_id.as_uuid())
        .bind(project.as_uuid())
        .bind(session)
        .bind(ctx.principal_id.as_uuid())
        .fetch_one(&self.pool)
        .await?)
    }

    /// Store the question and a `pending` reply placeholder, atomically.
    /// Returns the placeholder's `seq`. Refuses while a fresh turn is pending
    /// in the same session; the session row is locked so two sends cannot
    /// both pass that check.
    pub async fn begin_turn(
        &self,
        ctx: RequestContext,
        project: ProjectId,
        session: Uuid,
        question: &str,
    ) -> Result<i32, ChatStoreError> {
        self.begin_turn_with(ctx, project, session, question, &[])
            .await
    }

    /// `begin_turn`, binding the caller's unsent `attachments` to the
    /// question in the same transaction: all of them, or none and
    /// `AttachmentNotFound`.
    pub async fn begin_turn_with(
        &self,
        ctx: RequestContext,
        project: ProjectId,
        session: Uuid,
        question: &str,
        attachments: &[Uuid],
    ) -> Result<i32, ChatStoreError> {
        self.begin_turn_as(
            ctx,
            *ctx.principal_id.as_uuid(),
            project,
            session,
            question,
            attachments,
        )
        .await
    }

    /// `begin_turn_with` in `ctx`'s session, the question asked by `asker`
    /// (someone who may ask in it — checked by the caller — or its owner): the
    /// rows record who asked, and the files bound are the asker's own.
    pub async fn begin_turn_as(
        &self,
        ctx: RequestContext,
        asker: Uuid,
        project: ProjectId,
        session: Uuid,
        question: &str,
        attachments: &[Uuid],
    ) -> Result<i32, ChatStoreError> {
        let asked_by = (asker != *ctx.principal_id.as_uuid()).then_some(asker);
        let mut tx = self.pool.begin().await?;
        let locked: Option<Uuid> = sqlx::query_scalar(
            "SELECT id FROM chat_sessions
              WHERE tenant_id = $1 AND project_id = $2 AND id = $3 AND principal_id = $4
              FOR UPDATE",
        )
        .bind(ctx.tenant_id.as_uuid())
        .bind(project.as_uuid())
        .bind(session)
        .bind(ctx.principal_id.as_uuid())
        .fetch_optional(&mut *tx)
        .await?;
        if locked.is_none() {
            return Err(ChatStoreError::NotFound);
        }
        let busy: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM chat_messages
                             WHERE tenant_id = $1 AND project_id = $2 AND session_id = $3
                               AND status = 'pending'
                               AND updated_at > NOW() - make_interval(mins => $4))",
        )
        .bind(ctx.tenant_id.as_uuid())
        .bind(project.as_uuid())
        .bind(session)
        .bind(STALE_PENDING_MINUTES)
        .fetch_one(&mut *tx)
        .await?;
        if busy {
            return Err(ChatStoreError::TurnInProgress);
        }
        // A stale placeholder is closed for good, so it can never complete
        // into the middle of a later conversation.
        sqlx::query(
            "UPDATE chat_messages
                SET status = 'failed', text = 'The reply was interrupted before it finished.',
                    updated_at = NOW()
              WHERE tenant_id = $1 AND project_id = $2 AND session_id = $3
                AND status = 'pending'",
        )
        .bind(ctx.tenant_id.as_uuid())
        .bind(project.as_uuid())
        .bind(session)
        .execute(&mut *tx)
        .await?;
        let next: i32 = sqlx::query_scalar(
            "SELECT COALESCE(max(seq), 0) + 1 FROM chat_messages
              WHERE tenant_id = $1 AND project_id = $2 AND session_id = $3",
        )
        .bind(ctx.tenant_id.as_uuid())
        .bind(project.as_uuid())
        .bind(session)
        .fetch_one(&mut *tx)
        .await?;
        for (seq, role, status, text) in [
            (next, "user", "complete", question),
            (next + 1, "assistant", "pending", ""),
        ] {
            sqlx::query(
                "INSERT INTO chat_messages
                   (tenant_id, project_id, session_id, seq, role, status, text,
                    created_at, updated_at, asked_by)
                 VALUES ($1,$2,$3,$4,$5,$6,$7,NOW(),NOW(),$8)",
            )
            .bind(ctx.tenant_id.as_uuid())
            .bind(project.as_uuid())
            .bind(session)
            .bind(seq)
            .bind(role)
            .bind(status)
            .bind(text)
            .bind(asked_by)
            .execute(&mut *tx)
            .await?;
        }
        if !attachments.is_empty() {
            let bound = sqlx::query(
                "UPDATE chat_attachments SET session_id = $3, seq = $4
                  WHERE tenant_id = $1 AND project_id = $2 AND principal_id = $5
                    AND session_id IS NULL AND id = ANY ($6)",
            )
            .bind(ctx.tenant_id.as_uuid())
            .bind(project.as_uuid())
            .bind(session)
            .bind(next)
            .bind(asker)
            .bind(attachments)
            .execute(&mut *tx)
            .await?;
            let distinct: std::collections::BTreeSet<&Uuid> = attachments.iter().collect();
            if bound.rows_affected() != distinct.len() as u64 {
                return Err(ChatStoreError::AttachmentNotFound);
            }
        }
        sqlx::query(
            "UPDATE chat_sessions SET updated_at = NOW()
              WHERE tenant_id = $1 AND project_id = $2 AND id = $3",
        )
        .bind(ctx.tenant_id.as_uuid())
        .bind(project.as_uuid())
        .bind(session)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(next + 1)
    }

    /// Store a pending compaction row: one
    /// assistant row, no question. Refused with `TurnInProgress` while a
    /// fresh reply is pending in the session (the session row is locked, so
    /// a send and a compaction cannot both pass). Returns its `seq`; it is
    /// completed with `complete_turn_with` or closed with `fail_turn`.
    pub async fn begin_compaction(
        &self,
        ctx: RequestContext,
        project: ProjectId,
        session: Uuid,
    ) -> Result<i32, ChatStoreError> {
        let mut tx = self.pool.begin().await?;
        let locked: Option<Uuid> = sqlx::query_scalar(
            "SELECT id FROM chat_sessions
              WHERE tenant_id = $1 AND project_id = $2 AND id = $3 AND principal_id = $4
              FOR UPDATE",
        )
        .bind(ctx.tenant_id.as_uuid())
        .bind(project.as_uuid())
        .bind(session)
        .bind(ctx.principal_id.as_uuid())
        .fetch_optional(&mut *tx)
        .await?;
        if locked.is_none() {
            return Err(ChatStoreError::NotFound);
        }
        let busy: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM chat_messages
                             WHERE tenant_id = $1 AND project_id = $2 AND session_id = $3
                               AND status = 'pending'
                               AND updated_at > NOW() - make_interval(mins => $4))",
        )
        .bind(ctx.tenant_id.as_uuid())
        .bind(project.as_uuid())
        .bind(session)
        .bind(STALE_PENDING_MINUTES)
        .fetch_one(&mut *tx)
        .await?;
        if busy {
            return Err(ChatStoreError::TurnInProgress);
        }
        sqlx::query(
            "UPDATE chat_messages
                SET status = 'failed', text = 'The reply was interrupted before it finished.',
                    updated_at = NOW()
              WHERE tenant_id = $1 AND project_id = $2 AND session_id = $3
                AND status = 'pending'",
        )
        .bind(ctx.tenant_id.as_uuid())
        .bind(project.as_uuid())
        .bind(session)
        .execute(&mut *tx)
        .await?;
        let next: i32 = sqlx::query_scalar(
            "SELECT COALESCE(max(seq), 0) + 1 FROM chat_messages
              WHERE tenant_id = $1 AND project_id = $2 AND session_id = $3",
        )
        .bind(ctx.tenant_id.as_uuid())
        .bind(project.as_uuid())
        .bind(session)
        .fetch_one(&mut *tx)
        .await?;
        sqlx::query(
            "INSERT INTO chat_messages
               (tenant_id, project_id, session_id, seq, role, status, text, kind,
                created_at, updated_at)
             VALUES ($1,$2,$3,$4,'assistant','pending','',$5,NOW(),NOW())",
        )
        .bind(ctx.tenant_id.as_uuid())
        .bind(project.as_uuid())
        .bind(session)
        .bind(next)
        .bind(KIND_COMPACT)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "UPDATE chat_sessions SET updated_at = NOW()
              WHERE tenant_id = $1 AND project_id = $2 AND id = $3",
        )
        .bind(ctx.tenant_id.as_uuid())
        .bind(project.as_uuid())
        .bind(session)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(next)
    }

    /// Fill a pending placeholder with the verified reply. Only a row that is
    /// still `pending` is written: a turn that was declared interrupted, or a
    /// session deleted meanwhile, is left alone.
    #[allow(clippy::too_many_arguments)]
    pub async fn complete_turn(
        &self,
        ctx: RequestContext,
        project: ProjectId,
        session: Uuid,
        seq: i32,
        text: &str,
        reply: &serde_json::Value,
        citations: &[StoredCitation],
    ) -> Result<(), ChatStoreError> {
        self.complete_turn_with(ctx, project, session, seq, text, reply, citations, None)
            .await
    }

    /// `complete_turn`, keeping what the turn read for the turns after it.
    #[allow(clippy::too_many_arguments)]
    pub async fn complete_turn_with(
        &self,
        ctx: RequestContext,
        project: ProjectId,
        session: Uuid,
        seq: i32,
        text: &str,
        reply: &serde_json::Value,
        citations: &[StoredCitation],
        transcript: Option<&serde_json::Value>,
    ) -> Result<(), ChatStoreError> {
        sqlx::query(
            "UPDATE chat_messages
                SET status = 'complete', text = $5, reply = $6, citations = $7,
                    transcript = $8, updated_at = NOW()
              WHERE tenant_id = $1 AND project_id = $2 AND session_id = $3 AND seq = $4
                AND status = 'pending'",
        )
        .bind(ctx.tenant_id.as_uuid())
        .bind(project.as_uuid())
        .bind(session)
        .bind(seq)
        .bind(text)
        .bind(reply)
        .bind(serde_json::to_value(citations).unwrap_or_default())
        .bind(transcript)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Close a pending placeholder as stopped by the person:
    /// what it had done and written, never cited. `false` when nothing was
    /// pending.
    pub async fn stop_turn(
        &self,
        ctx: RequestContext,
        project: ProjectId,
        session: Uuid,
        seq: Option<i32>,
        reply: &serde_json::Value,
    ) -> Result<bool, ChatStoreError> {
        let done = sqlx::query(
            "UPDATE chat_messages
                SET status = 'stopped', text = '', reply = $5, citations = '[]'::jsonb,
                    updated_at = NOW()
              WHERE tenant_id = $1 AND project_id = $2 AND session_id = $3
                AND ($4::int IS NULL OR seq = $4) AND status = 'pending'",
        )
        .bind(ctx.tenant_id.as_uuid())
        .bind(project.as_uuid())
        .bind(session)
        .bind(seq)
        .bind(reply)
        .execute(&self.pool)
        .await?;
        Ok(done.rows_affected() > 0)
    }

    /// A turn that is still running says so: its row is "heard from" now. Only
    /// a pending row is touched, and nothing else about it changes.
    pub async fn touch_turn(
        &self,
        ctx: RequestContext,
        project: ProjectId,
        session: Uuid,
        seq: i32,
    ) -> Result<(), ChatStoreError> {
        sqlx::query(
            "UPDATE chat_messages SET updated_at = NOW()
              WHERE tenant_id = $1 AND project_id = $2 AND session_id = $3 AND seq = $4
                AND status = 'pending'",
        )
        .bind(ctx.tenant_id.as_uuid())
        .bind(project.as_uuid())
        .bind(session)
        .bind(seq)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Record progress (tool steps) on a reply still being composed.
    pub async fn set_progress(
        &self,
        ctx: RequestContext,
        project: ProjectId,
        session: Uuid,
        seq: i32,
        progress: &serde_json::Value,
    ) -> Result<(), ChatStoreError> {
        sqlx::query(
            "UPDATE chat_messages SET reply = $5, updated_at = NOW()
              WHERE tenant_id = $1 AND project_id = $2 AND session_id = $3 AND seq = $4
                AND status = 'pending'",
        )
        .bind(ctx.tenant_id.as_uuid())
        .bind(project.as_uuid())
        .bind(session)
        .bind(seq)
        .bind(progress)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn fail_turn(
        &self,
        ctx: RequestContext,
        project: ProjectId,
        session: Uuid,
        seq: i32,
        reason: &str,
    ) -> Result<(), ChatStoreError> {
        sqlx::query(
            "UPDATE chat_messages SET status = 'failed', text = $5, updated_at = NOW()
              WHERE tenant_id = $1 AND project_id = $2 AND session_id = $3 AND seq = $4
                AND status = 'pending'",
        )
        .bind(ctx.tenant_id.as_uuid())
        .bind(project.as_uuid())
        .bind(session)
        .bind(seq)
        .bind(reason)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Keep a file the reply at `seq` offers, in the
    /// caller's own session only. `false` when the session is not theirs.
    #[allow(clippy::too_many_arguments)]
    pub async fn save_file(
        &self,
        ctx: RequestContext,
        project: ProjectId,
        session: Uuid,
        seq: i32,
        id: Uuid,
        name: &str,
        media_type: &str,
        content: &[u8],
    ) -> Result<bool, ChatStoreError> {
        let done = sqlx::query(
            "INSERT INTO chat_files
                 (tenant_id, project_id, session_id, id, seq, name, media_type, size, content, created_at)
             SELECT $1, $2, $3, $4, $5, $6, $7, $8, $9, NOW()
               FROM chat_sessions
              WHERE tenant_id = $1 AND project_id = $2 AND id = $3 AND principal_id = $10
             ON CONFLICT DO NOTHING",
        )
        .bind(ctx.tenant_id.as_uuid())
        .bind(project.as_uuid())
        .bind(session)
        .bind(id)
        .bind(seq)
        .bind(name)
        .bind(media_type)
        .bind(content.len() as i32)
        .bind(content)
        .bind(ctx.principal_id.as_uuid())
        .execute(&self.pool)
        .await?;
        Ok(done.rows_affected() > 0)
    }

    /// One file of the caller's own session: (name, media type, content).
    /// `None` when there is none, the session is someone else's, or the
    /// message that offered it was withdrawn.
    pub async fn file(
        &self,
        ctx: RequestContext,
        project: ProjectId,
        session: Uuid,
        id: Uuid,
    ) -> Result<Option<(String, String, Vec<u8>)>, ChatStoreError> {
        let row = sqlx::query(
            "SELECT f.name, f.media_type, f.content
               FROM chat_files f
               JOIN chat_sessions s
                 ON s.tenant_id = f.tenant_id AND s.project_id = f.project_id AND s.id = f.session_id
               JOIN chat_messages m
                 ON m.tenant_id = f.tenant_id AND m.project_id = f.project_id
                AND m.session_id = f.session_id AND m.seq = f.seq
              WHERE f.tenant_id = $1 AND f.project_id = $2 AND f.session_id = $3 AND f.id = $4
                AND s.principal_id = $5 AND m.status = 'complete'",
        )
        .bind(ctx.tenant_id.as_uuid())
        .bind(project.as_uuid())
        .bind(session)
        .bind(id)
        .bind(ctx.principal_id.as_uuid())
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(|r| (r.get("name"), r.get("media_type"), r.get("content"))))
    }

    /// Delete one of the caller's sessions. `false` when it is not theirs.
    pub async fn delete_session(
        &self,
        ctx: RequestContext,
        project: ProjectId,
        session: Uuid,
    ) -> Result<bool, ChatStoreError> {
        let done = sqlx::query(
            "DELETE FROM chat_sessions
              WHERE tenant_id = $1 AND project_id = $2 AND id = $3 AND principal_id = $4",
        )
        .bind(ctx.tenant_id.as_uuid())
        .bind(project.as_uuid())
        .bind(session)
        .bind(ctx.principal_id.as_uuid())
        .execute(&self.pool)
        .await?;
        Ok(done.rows_affected() > 0)
    }
}

/// A file attached to a chat, without its bytes.
#[derive(Debug, Clone, Serialize)]
pub struct AttachmentMeta {
    pub id: Uuid,
    /// The question it was sent with; `None` while unsent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub seq: Option<i32>,
    pub name: String,
    pub media_type: String,
    /// `text` | `document` | `image` | `audio` | `video` | `archive` | `binary`
    pub kind: String,
    pub format: String,
    pub size: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    pub meta: serde_json::Value,
    /// Characters of text read out of it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub chars: Option<i64>,
    pub created_at: DateTime<Utc>,
}

/// A file to keep: what `korestra_attachments::prepare` read out of it.
#[derive(Debug, Clone)]
pub struct NewAttachment {
    pub id: Uuid,
    pub name: String,
    pub media_type: String,
    pub kind: String,
    pub format: String,
    pub sha256: String,
    pub content: Vec<u8>,
    pub model_content: Option<(Vec<u8>, String)>,
    pub text: Option<String>,
    pub note: Option<String>,
    pub meta: serde_json::Value,
}

/// A file with what the model may be given of it.
#[derive(Debug, Clone)]
pub struct StoredAttachment {
    pub meta: AttachmentMeta,
    pub content: Vec<u8>,
    pub model_content: Option<(Vec<u8>, String)>,
    pub text: Option<String>,
}

/// A compile-time constant: the only text formatted into the queries below.
const ATTACHMENT_META: &str = "id, seq, name, media_type, kind, format, size, note, meta, \
    CASE WHEN text IS NULL THEN NULL ELSE char_length(text)::BIGINT END AS chars, \
    created_at";

fn attachment_meta(r: &sqlx::postgres::PgRow) -> AttachmentMeta {
    AttachmentMeta {
        id: r.get("id"),
        seq: r.get("seq"),
        name: r.get("name"),
        media_type: r.get("media_type"),
        kind: r.get("kind"),
        format: r.get("format"),
        size: r.get("size"),
        note: r.get("note"),
        meta: r.get("meta"),
        chars: r.get("chars"),
        created_at: r.get("created_at"),
    }
}

/// Unsent files are kept this long before the next upload clears them.
pub const UNSENT_ATTACHMENT_HOURS: i32 = 24;

impl ChatStore {
    /// Keep a file the caller uploaded, not yet in any chat; clear their
    /// unsent files older than a day.
    pub async fn add_attachment(
        &self,
        ctx: RequestContext,
        project: ProjectId,
        file: &NewAttachment,
    ) -> Result<AttachmentMeta, ChatStoreError> {
        sqlx::query(
            "DELETE FROM chat_attachments
              WHERE tenant_id = $1 AND principal_id = $2 AND session_id IS NULL
                AND created_at < NOW() - make_interval(hours => $3)",
        )
        .bind(ctx.tenant_id.as_uuid())
        .bind(ctx.principal_id.as_uuid())
        .bind(UNSENT_ATTACHMENT_HOURS)
        .execute(&self.pool)
        .await?;
        let (model_content, model_type) = match &file.model_content {
            Some((b, t)) => (Some(b.as_slice()), Some(t.as_str())),
            None => (None, None),
        };
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "INSERT INTO chat_attachments
               (tenant_id, project_id, id, principal_id, name, media_type, kind, format, size,
                sha256, content, model_content, model_media_type, text, note, meta, created_at)
             VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16,NOW())
             RETURNING {ATTACHMENT_META}"
        )))
        .bind(ctx.tenant_id.as_uuid())
        .bind(project.as_uuid())
        .bind(file.id)
        .bind(ctx.principal_id.as_uuid())
        .bind(&file.name)
        .bind(&file.media_type)
        .bind(&file.kind)
        .bind(&file.format)
        .bind(file.content.len() as i64)
        .bind(&file.sha256)
        .bind(&file.content)
        .bind(model_content)
        .bind(model_type)
        .bind(&file.text)
        .bind(&file.note)
        .bind(&file.meta)
        .fetch_one(&self.pool)
        .await?;
        Ok(attachment_meta(&row))
    }

    /// One of the caller's files, with its bytes. Someone else's looks like
    /// none.
    pub async fn attachment(
        &self,
        ctx: RequestContext,
        project: ProjectId,
        id: Uuid,
    ) -> Result<Option<StoredAttachment>, ChatStoreError> {
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {ATTACHMENT_META}, content, model_content, model_media_type, text
               FROM chat_attachments
              WHERE tenant_id = $1 AND project_id = $2 AND id = $3 AND principal_id = $4"
        )))
        .bind(ctx.tenant_id.as_uuid())
        .bind(project.as_uuid())
        .bind(id)
        .bind(ctx.principal_id.as_uuid())
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.as_ref().map(stored_attachment))
    }

    /// A file a chat holds, whoever attached it: what a turn in that chat
    /// reads. Downloading stays the
    /// uploader's, through `attachment`.
    pub async fn chat_file(
        &self,
        ctx: RequestContext,
        project: ProjectId,
        id: Uuid,
    ) -> Result<Option<StoredAttachment>, ChatStoreError> {
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {ATTACHMENT_META}, content, model_content, model_media_type, text
               FROM chat_attachments
              WHERE tenant_id = $1 AND project_id = $2 AND id = $3
                AND session_id IS NOT NULL"
        )))
        .bind(ctx.tenant_id.as_uuid())
        .bind(project.as_uuid())
        .bind(id)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.as_ref().map(stored_attachment))
    }

    /// Who asked in a session besides its owner.
    pub async fn session_askers(
        &self,
        ctx: RequestContext,
        project: ProjectId,
        session: Uuid,
    ) -> Result<Vec<Uuid>, ChatStoreError> {
        Ok(sqlx::query_scalar(
            "SELECT DISTINCT asked_by FROM chat_messages
              WHERE tenant_id = $1 AND project_id = $2 AND session_id = $3
                AND asked_by IS NOT NULL",
        )
        .bind(ctx.tenant_id.as_uuid())
        .bind(project.as_uuid())
        .bind(session)
        .fetch_all(&self.pool)
        .await?)
    }

    /// The files every question of a session carried, whoever attached them,
    /// in the order they were sent: names and sizes only.
    pub async fn session_files_shown(
        &self,
        ctx: RequestContext,
        project: ProjectId,
        session: Uuid,
    ) -> Result<Vec<AttachmentMeta>, ChatStoreError> {
        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {ATTACHMENT_META} FROM chat_attachments
              WHERE tenant_id = $1 AND project_id = $2 AND session_id = $3
              ORDER BY seq, created_at, name"
        )))
        .bind(ctx.tenant_id.as_uuid())
        .bind(project.as_uuid())
        .bind(session)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.iter().map(attachment_meta).collect())
    }

    /// Remove one of the caller's files that was never sent.
    pub async fn delete_unsent_attachment(
        &self,
        ctx: RequestContext,
        project: ProjectId,
        id: Uuid,
    ) -> Result<bool, ChatStoreError> {
        let done = sqlx::query(
            "DELETE FROM chat_attachments
              WHERE tenant_id = $1 AND project_id = $2 AND id = $3 AND principal_id = $4
                AND session_id IS NULL",
        )
        .bind(ctx.tenant_id.as_uuid())
        .bind(project.as_uuid())
        .bind(id)
        .bind(ctx.principal_id.as_uuid())
        .execute(&self.pool)
        .await?;
        Ok(done.rows_affected() > 0)
    }

    /// Which of `ids` are still files of a chat in the project. A reply's
    /// file is whoever asked it, not the chat's owner.
    pub async fn attachments_present(
        &self,
        ctx: RequestContext,
        project: ProjectId,
        ids: &[Uuid],
    ) -> Result<std::collections::BTreeSet<Uuid>, ChatStoreError> {
        if ids.is_empty() {
            return Ok(Default::default());
        }
        let found: Vec<Uuid> = sqlx::query_scalar(
            "SELECT id FROM chat_attachments
              WHERE tenant_id = $1 AND project_id = $2
                AND session_id IS NOT NULL AND id = ANY ($3)",
        )
        .bind(ctx.tenant_id.as_uuid())
        .bind(project.as_uuid())
        .bind(ids)
        .fetch_all(&self.pool)
        .await?;
        Ok(found.into_iter().collect())
    }
}

fn stored_attachment(r: &sqlx::postgres::PgRow) -> StoredAttachment {
    let model: Option<Vec<u8>> = r.get("model_content");
    let model_type: Option<String> = r.get("model_media_type");
    StoredAttachment {
        meta: attachment_meta(r),
        content: r.get("content"),
        model_content: model.zip(model_type),
        text: r.get("text"),
    }
}

/// Revocation reaches chat: every stored message, of anyone, that cited the
/// claim loses its text for good. Called from the revocation path itself, so
/// it does not wait for anyone to open the conversation.
pub async fn purge_claim<'e, E>(
    executor: E,
    tenant: Uuid,
    project: Uuid,
    claim: Uuid,
) -> Result<u64, sqlx::Error>
where
    E: sqlx::Executor<'e, Database = sqlx::Postgres>,
{
    let needle = serde_json::json!([{ "kind": "claim", "id": claim }]);
    // The files a withdrawn reply offered go with it; so
    // does every transcript that read the claim, cited or not.
    let withdrawn: i64 = sqlx::query_scalar(
        "WITH w AS (
             UPDATE chat_messages
                SET status = 'withdrawn', text = '', reply = NULL, transcript = NULL,
                    updated_at = NOW()
              WHERE tenant_id = $1 AND project_id = $2 AND citations @> $3
          RETURNING session_id, seq),
         t AS (
             UPDATE chat_messages
                SET transcript = NULL
              WHERE tenant_id = $1 AND project_id = $2
                AND transcript -> 'read' @> $3 AND NOT (citations @> $3)
          RETURNING 1),
         d AS (
             DELETE FROM chat_files f USING w
              WHERE f.tenant_id = $1 AND f.project_id = $2
                AND f.session_id = w.session_id AND f.seq = w.seq
          RETURNING 1)
         SELECT COUNT(*) FROM w",
    )
    .bind(tenant)
    .bind(project)
    .bind(needle)
    .fetch_one(executor)
    .await?;
    Ok(withdrawn as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_title_is_one_bounded_line() {
        assert_eq!(
            title_from("  How are\n tokens   sent? "),
            "How are tokens sent?"
        );
        let long = "word ".repeat(40);
        let t = title_from(&long);
        assert_eq!(t.chars().count(), 80);
        assert!(t.ends_with('…'));
    }
}
