// SPDX-License-Identifier: Apache-2.0
//! Changes the chat proposes and a person applies:
//! answer a
//! conflict, correct / add / withdraw a memory statement, add a note to the
//! references.
//!
//! A chat tool never changes anything: it records a proposed action and says
//! what it would change. The person's Apply runs it, as that person, through
//! the same code as Review. Chat reads untrusted source text; the click is
//! the authorization.

use std::collections::BTreeMap;

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::Json;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sqlx::{PgPool, Row};
use uuid::Uuid;

use crate::caller::Caller;
use crate::review::{
    claim_proposal_in_sql, is_conflict, persist_decision, persist_proposal, CasOutcome, ClaimSide,
    EvidenceRef, ProposalStatus, ReviewProposal,
};
use crate::AppState;

type ApiError = (StatusCode, Json<Value>);

/// The longest statement or note the chat may propose.
const MAX_TEXT_CHARS: usize = 8_192;

/// A proposed change, as the reply shows it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatAction {
    pub id: Uuid,
    pub kind: String,
    /// What applying changes, in words.
    pub summary: String,
    /// `proposed` | `applied` | `dismissed` | `failed`
    pub status: String,
    #[serde(default)]
    pub result: String,
    /// The editable draft of a write (Jira, a Doc, a Slack message).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub draft: Option<Value>,
    /// Read-only preview of a proposed custom agent or agent change (secrets masked).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview: Option<Value>,
}

/// The chat's write tools, for the tool list.
pub const CHAT_WRITE_TOOLS: &str = concat!("\
Tools that PROPOSE a change to what ", korestra_domain::product!(), " stored — nothing changes until the person presses Apply \
under your reply. Use them only when the person asks to correct, add, remove or decide something:
- list_conflicts {\"query\": \"what it is about (optional)\"}: the open conflicts (C1…), each with both statements; \
with a query, those about it.
- answer_conflict {\"conflict\": \"C1\", \"answer\": \"approve|reject|both|edit|leave_open\", \"statement\": \"for edit: the correct statement\"}: \
approve = the new statement replaces the recorded one; reject = keep the recorded one; both = both are correct; \
edit = the person's own statement replaces both; leave_open = not now.
- correct_memory {\"memory\": \"M2\", \"statement\": \"the corrected statement\", \"why\": \"what the person said\"}: replace a memory item.
- add_memory {\"statement\": \"…\", \"why\": \"…\"}: add a statement the person gives.
- withdraw_memory {\"memory\": \"M2\", \"why\": \"…\"}: take a memory item out.
- add_note {\"text\": \"…\", \"about\": \"what it concerns (optional)\"}: keep a note in the references (searchable, with who and when).
After proposing, tell the person what will change and that they apply it with the Apply button.
");

/// One turn's proposals, and the conflicts it listed.
#[derive(Debug, Default)]
pub struct Proposer {
    /// `C…` → (proposal, version, one line).
    conflicts: BTreeMap<String, (Uuid, u64, String)>,
    pub actions: Vec<ChatAction>,
}

fn text(v: &Value, keys: &[&str]) -> String {
    keys.iter()
        .find_map(|k| v.get(*k).and_then(|x| x.as_str()))
        .unwrap_or("")
        .trim()
        .to_string()
}

fn short(s: &str, n: usize) -> String {
    let s: String = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if s.chars().count() <= n {
        s
    } else {
        format!("{}…", s.chars().take(n).collect::<String>())
    }
}

fn checked(s: &str, what: &str) -> Result<String, String> {
    let s = s.trim();
    if s.is_empty() {
        return Err(format!("{what} is required"));
    }
    if s.chars().count() > MAX_TEXT_CHARS {
        return Err(format!("{what} is longer than {MAX_TEXT_CHARS} characters"));
    }
    if korestra_model::contains_secret_shape(s) {
        return Err(format!("{what} looks like it holds a credential"));
    }
    Ok(s.to_string())
}

/// What a memory item (`M…`) stands for: its claim, and its statement now.
pub struct MemoryItem {
    pub claim_id: Uuid,
    pub statement: String,
}

impl Proposer {
    /// `list_conflicts`
    pub async fn list_conflicts(
        &mut self,
        pool: &PgPool,
        tenant: Uuid,
        project: Uuid,
        query: &str,
    ) -> Result<(String, Value), String> {
        // With a query: those whose statements share a word with it, best
        // first.
        let wanted = korestra_storage::answer::content_terms(query);
        let score = |p: &ReviewProposal| {
            let words = korestra_storage::answer::content_terms(&format!(
                "{} {}",
                p.candidate.statement, p.neighbor.statement
            ));
            wanted.intersection(&words).count()
        };
        let rows: Vec<(Value,)> = sqlx::query_as(
            "SELECT payload FROM proposals
              WHERE tenant_id = $1 AND project_id = $2 AND status = 'open'
                AND submission_id IS NULL AND payload IS NOT NULL
              ORDER BY created_at",
        )
        .bind(tenant)
        .bind(project)
        .fetch_all(pool)
        .await
        .map_err(|e| e.to_string())?;
        self.conflicts.clear();
        let mut out = Vec::new();
        let mut found: Vec<(usize, ReviewProposal)> = rows
            .into_iter()
            .filter_map(|(v,)| serde_json::from_value::<ReviewProposal>(v).ok())
            .filter(is_conflict)
            .map(|p| (score(&p), p))
            .filter(|(s, _)| wanted.is_empty() || *s > 0)
            .collect();
        // Stable: equal scores keep the oldest first.
        found.sort_by_key(|f| std::cmp::Reverse(f.0));
        for (_, p) in found.into_iter().take(30) {
            let key = format!("C{}", self.conflicts.len() + 1);
            let other = if p.neighbor_proposal_id.is_some() {
                "waiting"
            } else {
                "recorded"
            };
            let line = format!(
                "new \"{}\" vs {other} \"{}\"",
                short(&p.candidate.statement, 200),
                short(&p.neighbor.statement, 200)
            );
            out.push(json!({
                "id": key, "new": p.candidate.statement, other: p.neighbor.statement,
                "left_open": p.left_open_at.is_some(),
                "open_since": p.first_seen_at.format("%Y-%m-%d").to_string(),
            }));
            self.conflicts.insert(key, (p.id, p.proposal_version, line));
        }
        Ok((
            format!(
                "{} open conflict{}",
                out.len(),
                if out.len() == 1 { "" } else { "s" }
            ),
            json!({ "conflicts": out }),
        ))
    }

    pub(crate) async fn propose(
        &mut self,
        pool: &PgPool,
        scope: crate::ActorScope,
        kind: &str,
        summary: String,
        payload: Value,
    ) -> Result<(String, Value), String> {
        let id = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO chat_actions (tenant_id, project_id, id, principal_id, kind, summary,
                                       payload, status, created_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, 'proposed', NOW())",
        )
        .bind(scope.tenant)
        .bind(scope.project)
        .bind(id)
        .bind(scope.principal)
        .bind(kind)
        .bind(&summary)
        .bind(&payload)
        .execute(pool)
        .await
        .map_err(|e| e.to_string())?;
        self.actions.push(ChatAction {
            id,
            kind: kind.into(),
            summary: summary.clone(),
            status: "proposed".into(),
            result: String::new(),
            draft: crate::writeback::is_write(kind).then(|| payload.clone()),
            preview: None,
        });
        Ok((
            format!("proposed: {}", short(&summary, 120)),
            json!({"proposed": summary,
                   "note": "nothing has changed yet: the person applies it with the Apply button"}),
        ))
    }

    /// `answer_conflict`
    pub async fn answer_conflict(
        &mut self,
        pool: &PgPool,
        tenant: Uuid,
        project: Uuid,
        principal: Uuid,
        args: &Value,
    ) -> Result<(String, Value), String> {
        if self.conflicts.is_empty() {
            self.list_conflicts(pool, tenant, project, "").await?;
        }
        let key = text(args, &["conflict", "id"]).to_uppercase();
        let Some((proposal, version, line)) = self.conflicts.get(&key).cloned() else {
            return Err(format!("{key:?} is not an open conflict (list_conflicts)"));
        };
        let answer = text(args, &["answer", "decision"]).to_lowercase();
        let words = match answer.as_str() {
            "approve" => "the new statement replaces the other".to_string(),
            "reject" => "keep the other statement; the new one is refused".to_string(),
            "both" => "both are correct (not a conflict)".to_string(),
            "leave_open" => "leave it open (no reminders)".to_string(),
            "edit" => format!(
                "neither as written — replace both with \"{}\"",
                short(&checked(&text(args, &["statement"]), "statement")?, 300)
            ),
            _ => return Err("answer must be approve, reject, both, edit or leave_open".into()),
        };
        let statement = (answer == "edit").then(|| text(args, &["statement"]));
        self.propose(
            pool,
            crate::ActorScope::new(tenant, project, principal),
            "answer_conflict",
            format!("Answer the conflict {line}: {words}."),
            json!({"proposal_id": proposal, "proposal_version": version, "action": answer,
                   "statement": statement}),
        )
        .await
    }

    /// `correct_memory`
    pub async fn correct_memory(
        &mut self,
        pool: &PgPool,
        tenant: Uuid,
        project: Uuid,
        principal: Uuid,
        item: Option<MemoryItem>,
        args: &Value,
    ) -> Result<(String, Value), String> {
        let Some(item) = item else {
            return Err("name a memory item (M…) this chat has seen — search_memory first".into());
        };
        let statement = checked(&text(args, &["statement", "text"]), "statement")?;
        let why = short(&text(args, &["why", "reason"]), 500);
        self.propose(
            pool,
            crate::ActorScope::new(tenant, project, principal),
            "correct_memory",
            format!(
                "Replace in project memory: \"{}\" → \"{}\"{}",
                short(&item.statement, 300),
                short(&statement, 300),
                if why.is_empty() {
                    String::new()
                } else {
                    format!(" ({why})")
                }
            ),
            json!({"claim_id": item.claim_id, "old_statement": item.statement,
                   "statement": statement, "why": why}),
        )
        .await
    }

    /// `add_memory`
    pub async fn add_memory(
        &mut self,
        pool: &PgPool,
        tenant: Uuid,
        project: Uuid,
        principal: Uuid,
        args: &Value,
    ) -> Result<(String, Value), String> {
        let statement = checked(&text(args, &["statement", "text"]), "statement")?;
        if let Some(talk) = crate::personal_talk::why_personal(&statement) {
            return Err(crate::personal_talk::refusal("proposed", &talk));
        }
        let why = short(&text(args, &["why", "reason"]), 500);
        self.propose(
            pool,
            crate::ActorScope::new(tenant, project, principal),
            "add_memory",
            format!("Add to project memory: \"{}\"", short(&statement, 300)),
            json!({"statement": statement, "why": why}),
        )
        .await
    }

    /// `withdraw_memory`
    pub async fn withdraw_memory(
        &mut self,
        pool: &PgPool,
        tenant: Uuid,
        project: Uuid,
        principal: Uuid,
        item: Option<MemoryItem>,
        args: &Value,
    ) -> Result<(String, Value), String> {
        let Some(item) = item else {
            return Err("name a memory item (M…) this chat has seen — search_memory first".into());
        };
        let why = short(&text(args, &["why", "reason"]), 500);
        self.propose(
            pool,
            crate::ActorScope::new(tenant, project, principal),
            "withdraw_memory",
            format!(
                "Take out of project memory: \"{}\"{}",
                short(&item.statement, 300),
                if why.is_empty() {
                    String::new()
                } else {
                    format!(" ({why})")
                }
            ),
            json!({"claim_id": item.claim_id, "statement": item.statement, "why": why}),
        )
        .await
    }

    /// `propose_agent`: a
    /// definition, its values sealed in the card's record, created on Apply.
    pub async fn propose_agent(
        &mut self,
        pool: &PgPool,
        scope: crate::ActorScope,
        chat: Option<Uuid>,
        args: &Value,
        body: &crate::custom_agents::AgentBody,
    ) -> Result<ChatAction, String> {
        let sealed = crate::custom_agents::seal_proposal(scope.tenant, scope.project, args)?;
        self.propose(
            pool,
            scope,
            "create_agent",
            crate::custom_agents::describe_new(body),
            json!({"sealed": sealed, "chat": chat}),
        )
        .await?;
        if let Some(last) = self.actions.last_mut() {
            last.preview = Some(crate::custom_agents::preview_new(body));
        }
        self.actions
            .last()
            .cloned()
            .ok_or_else(|| "not recorded".to_string())
    }

    /// `propose_agent_change`: an `update_agent` card for the
    /// agent as it is now, recorded by id; applied by who may edit agents.
    pub async fn propose_agent_change(
        &mut self,
        pool: &PgPool,
        tenant: Uuid,
        project: Uuid,
        principal: Uuid,
        args: &Value,
    ) -> Result<ChatAction, String> {
        let change = crate::custom_agents::change_from_proposal(args)?;
        let rows = crate::custom_agents::load_all(pool, tenant, project)
            .await
            .map_err(|e| e.to_string())?;
        let row = crate::custom_agents::find_named(&rows, &change.agent)?;
        let summary = crate::custom_agents::describe_change(row, &change)?;
        let preview = crate::custom_agents::preview_change(Some(row), &change);
        let sealed = crate::custom_agents::seal_proposal(tenant, project, args)?;
        self.propose(
            pool,
            crate::ActorScope::new(tenant, project, principal),
            "update_agent",
            summary,
            json!({"sealed": sealed, "agent_id": row.id, "agent": row.name}),
        )
        .await?;
        if let Some(last) = self.actions.last_mut() {
            last.preview = Some(preview);
        }
        self.actions
            .last()
            .cloned()
            .ok_or_else(|| "not recorded".to_string())
    }

    /// `add_note`
    pub async fn add_note(
        &mut self,
        pool: &PgPool,
        tenant: Uuid,
        project: Uuid,
        principal: Uuid,
        args: &Value,
    ) -> Result<(String, Value), String> {
        let note = checked(&text(args, &["text", "note"]), "text")?;
        let about = short(&text(args, &["about"]), 200);
        self.propose(
            pool,
            crate::ActorScope::new(tenant, project, principal),
            "add_note",
            format!("Add a note to the references: \"{}\"", short(&note, 300)),
            json!({"text": note, "about": about}),
        )
        .await
    }
}

// ---------------------------------------------------------------------------
// Applying
// ---------------------------------------------------------------------------

fn refuse(status: StatusCode, error: &str, detail: String) -> ApiError {
    (status, Json(json!({"error": error, "detail": detail})))
}

fn db(e: sqlx::Error) -> ApiError {
    crate::caller::internal_error("chat_action_failed", e)
}

/// The person's name for a note, or "the owner".
async fn who(pool: &PgPool, tenant: Uuid, principal: Uuid) -> String {
    sqlx::query_scalar::<_, Option<String>>(
        "SELECT display_name FROM principals WHERE tenant_id = $1 AND id = $2",
    )
    .bind(tenant)
    .bind(principal)
    .fetch_optional(pool)
    .await
    .ok()
    .flatten()
    .flatten()
    .filter(|n| !n.trim().is_empty())
    .unwrap_or_else(|| "the owner".into())
}

/// Keep a note written by a person as a reference: a revision of the
/// project's "Korestra notes" source, kept and indexed like anything the agent
/// keeps. Returns the revision.
pub(crate) async fn owner_note(
    pool: &PgPool,
    evidence: &korestra_storage::EvidenceStore,
    tenant: Uuid,
    project: Uuid,
    principal: Uuid,
    text: &str,
    about: &str,
) -> Result<Uuid, String> {
    let e = |e: sqlx::Error| e.to_string();
    let source: Uuid = match sqlx::query_scalar(
        "SELECT id FROM sources WHERE tenant_id = $1 AND project_id = $2 AND provider = 'korestra'
          ORDER BY created_at LIMIT 1",
    )
    .bind(tenant)
    .bind(project)
    .fetch_optional(pool)
    .await
    .map_err(e)?
    {
        Some(id) => id,
        None => {
            let id = Uuid::new_v4();
            sqlx::query(concat!(
                "INSERT INTO sources (tenant_id, project_id, id, provider, name, account, config,
                                      visibility, created_at, updated_at)
                 VALUES ($1, $2, $3, 'korestra', '",
                korestra_domain::product!(),
                " notes', '', '{\"kind\": \"notes\"}'::jsonb,
                         CASE WHEN EXISTS (SELECT 1 FROM tenants WHERE id = $1 AND mode = 'shared')
                              THEN 'shared' ELSE 'personal' END,
                         NOW(), NOW())"
            ))
            .bind(tenant)
            .bind(project)
            .bind(id)
            .execute(pool)
            .await
            .map_err(e)?;
            id
        }
    };
    let author = who(pool, tenant, principal).await;
    let now = chrono::Utc::now();
    let record = json!({
        "kind": "owner_note", "text": text, "about": about, "author": author,
        "author_id": principal, "created_at": now.to_rfc3339(),
    });
    let bytes = serde_json::to_vec(&record).map_err(|e| e.to_string())?;
    let object = evidence.put(&bytes).map_err(|e| e.to_string())?;
    let revision = Uuid::new_v4();
    let key = format!("korestra\u{1f}notes\u{1f}{revision}");
    sqlx::query(
        "INSERT INTO source_revisions (tenant_id, project_id, source_id, id, native_version,
                                       item_ref, content_hash, observed_timestamp, object_ref,
                                       metadata, created_at)
         VALUES ($1, $2, $3, $4, '1', $5, $6, NOW(), $7, $8, NOW())",
    )
    .bind(tenant)
    .bind(project)
    .bind(source)
    .bind(revision)
    .bind(&key)
    .bind(object.as_str())
    .bind(object.as_str())
    .bind(json!({"stored_by": "owner"}))
    .execute(pool)
    .await
    .map_err(e)?;
    sqlx::query(
        "INSERT INTO agent_kept (tenant_id, project_id, revision_id, source_id, why, kept_at)
         VALUES ($1, $2, $3, $4, 'a note written by a person', NOW())
         ON CONFLICT DO NOTHING",
    )
    .bind(tenant)
    .bind(project)
    .bind(revision)
    .bind(source)
    .execute(pool)
    .await
    .map_err(e)?;
    crate::reference_index::index_pending(pool, evidence, tenant, project, 50)
        .await
        .map_err(e)?;
    Ok(revision)
}

/// Publish a statement a person gave, citing their note; replacing `old`
/// when given (history keeps it, and neither the old statement nor the
/// replaced value comes back as a proposal).
async fn publish_owner_statement(
    pool: &PgPool,
    scope: crate::ActorScope,
    statement: &str,
    note: Uuid,
    old: Option<Uuid>,
    why: &str,
) -> Result<Uuid, String> {
    let crate::ActorScope {
        tenant,
        project,
        principal,
    } = scope;
    let e = |e: sqlx::Error| e.to_string();
    let (subject, predicate, kind, neighbor) = match old {
        Some(claim) => {
            let row = sqlx::query(
                "SELECT h.subject, h.predicate, h.object_value, h.kind, h.modality, h.statement
                   FROM claim_history h
                  WHERE h.tenant_id = $1 AND h.project_id = $2 AND h.claim_id = $3
                  ORDER BY h.claim_version DESC LIMIT 1",
            )
            .bind(tenant)
            .bind(project)
            .bind(claim)
            .fetch_optional(pool)
            .await
            .map_err(e)?
            .ok_or("that memory item no longer exists")?;
            let subject: String = row.get("subject");
            let predicate: String = row.get("predicate");
            let kind: String = row.get("kind");
            let neighbor = ClaimSide {
                subject: subject.clone(),
                predicate: predicate.clone(),
                object_value: Value::String(row.get::<String, _>("object_value")),
                statement: row.get("statement"),
                kind: kind.clone(),
                modality: row.get("modality"),
                evidence: vec![],
                claim_id: Some(claim),
                ..ClaimSide::none()
            };
            (subject, predicate, kind, neighbor)
        }
        None => (
            "project".to_string(),
            "states".to_string(),
            "decision".to_string(),
            ClaimSide::none(),
        ),
    };
    let id = Uuid::new_v4();
    let replaces = old.is_some();
    let p = ReviewProposal {
        id,
        project_id: project,
        title: statement.chars().take(140).collect(),
        relationship: if replaces {
            "possible_supersession".into()
        } else {
            "new".into()
        },
        candidate: ClaimSide {
            subject,
            predicate,
            object_value: Value::String(statement.to_string()),
            statement: statement.to_string(),
            kind,
            modality: "asserted".into(),
            evidence: vec![EvidenceRef {
                revision_id: note.to_string(),
                locator: concat!(korestra_domain::product!(), " note").into(),
                quote: statement.to_string(),
                own_words: None,
            }],
            ..ClaimSide::none()
        },
        neighbor,
        neighbor_proposal_id: None,
        missing_information: vec![],
        status: ProposalStatus::Open,
        proposal_version: 1,
        disposition: None,
        edited_statement: None,
        fingerprint: format!("chat:{id}"),
        assignee: None,
        first_seen_at: chrono::Utc::now(),
        notify_count: 0,
        settled_by: None,
        left_open_at: None,
        reopened_at: None,
        beside: None,
    };
    persist_proposal(pool, tenant, principal, &p)
        .await
        .map_err(e)?;
    let CasOutcome::Won { new_version } = claim_proposal_in_sql(pool, tenant, project, id, 1)
        .await
        .map_err(e)?
    else {
        return Err("could not be recorded".into());
    };
    // A replacement is the person's statement over the old one (`edit`);
    // an addition is their approval of a new one.
    let decision = if replaces { "edit" } else { "approve_new" };
    let mut q = p;
    q.status = ProposalStatus::Resolved;
    q.disposition = Some(decision.into());
    q.proposal_version = new_version;
    if replaces {
        q.edited_statement = Some(statement.to_string());
    }
    persist_decision(
        pool,
        tenant,
        principal,
        &q,
        decision,
        1,
        &format!("from chat, by the person: {}", short(why, 300)),
    )
    .await
    .map_err(e)?;
    sqlx::query(
        "UPDATE proposals SET acknowledged_at = NOW()
          WHERE tenant_id = $1 AND project_id = $2 AND id = $3",
    )
    .bind(tenant)
    .bind(project)
    .bind(id)
    .execute(pool)
    .await
    .map_err(e)?;
    Ok(id)
}

/// Take a statement out of memory as the person, and keep it from being
/// proposed again from the same words.
async fn withdraw(
    pool: &PgPool,
    tenant: Uuid,
    project: Uuid,
    principal: Uuid,
    claim: Uuid,
    why: &str,
) -> Result<(), String> {
    crate::inbox::withdraw_statement(
        pool,
        tenant,
        project,
        principal,
        claim,
        &format!(
            "withdrawn from memory in chat by the person: {}",
            short(why, 300)
        ),
    )
    .await
    .map_err(|e| e.to_string())
}

async fn load(
    pool: &PgPool,
    tenant: Uuid,
    project: Uuid,
    id: Uuid,
) -> Result<Option<(Uuid, String, Value, String)>, sqlx::Error> {
    Ok(sqlx::query(
        "SELECT principal_id, kind, payload, status FROM chat_actions
          WHERE tenant_id = $1 AND project_id = $2 AND id = $3",
    )
    .bind(tenant)
    .bind(project)
    .bind(id)
    .fetch_optional(pool)
    .await?
    .map(|r| {
        (
            r.get("principal_id"),
            r.get("kind"),
            r.get("payload"),
            r.get("status"),
        )
    }))
}

async fn decide(
    pool: &PgPool,
    tenant: Uuid,
    project: Uuid,
    id: Uuid,
    status: &str,
    result: &str,
) -> Result<bool, sqlx::Error> {
    Ok(sqlx::query(
        "UPDATE chat_actions SET status = $4, result = $5, decided_at = NOW()
          WHERE tenant_id = $1 AND project_id = $2 AND id = $3 AND status = 'proposed'",
    )
    .bind(tenant)
    .bind(project)
    .bind(id)
    .bind(status)
    .bind(result)
    .execute(pool)
    .await?
    .rows_affected()
        == 1)
}

/// The action, if it is this person's and still only proposed.
async fn pending(
    state: &AppState,
    caller: &Caller,
    project: Uuid,
    id: Uuid,
) -> Result<(PgPool, String, Value), ApiError> {
    state
        .authorize(
            caller,
            Some(korestra_domain::ProjectId::from_uuid(project)),
            korestra_domain::authz::Action::ReviewDecide,
        )
        .await?;
    let pool = state.pg.clone().ok_or_else(|| {
        refuse(
            StatusCode::SERVICE_UNAVAILABLE,
            "ledger_unavailable",
            "no database is connected".into(),
        )
    })?;
    let tenant = *caller.context.tenant_id.as_uuid();
    let Some((principal, kind, payload, status)) =
        load(&pool, tenant, project, id).await.map_err(db)?
    else {
        return Err(refuse(
            StatusCode::NOT_FOUND,
            "not_found",
            "no such action".into(),
        ));
    };
    if principal != *caller.context.principal_id.as_uuid() {
        return Err(refuse(
            StatusCode::NOT_FOUND,
            "not_found",
            "no such action".into(),
        ));
    }
    if status != "proposed" {
        return Err(refuse(
            StatusCode::CONFLICT,
            "already_decided",
            format!("this change was already {status}"),
        ));
    }
    Ok((pool, kind, payload))
}

/// Who may create or change an agent.
async fn may_edit_agents(
    state: &AppState,
    caller: &Caller,
    project: Uuid,
    what: &str,
) -> Result<(), String> {
    if crate::custom_agents::may_manage(state, caller, project).await {
        Ok(())
    } else {
        Err(format!(
            "only a project admin can {what} an agent: ask one to apply it"
        ))
    }
}

/// `POST /api/v1/projects/{id}/chat-actions/{action}/dismiss`
pub async fn dismiss_action(
    State(state): State<AppState>,
    caller: Caller,
    Path((project, id)): Path<(Uuid, Uuid)>,
) -> Result<Json<Value>, ApiError> {
    let (pool, _, _) = pending(&state, &caller, project, id).await?;
    let tenant = *caller.context.tenant_id.as_uuid();
    if !decide(&pool, tenant, project, id, "dismissed", "")
        .await
        .map_err(db)?
    {
        return Err(refuse(
            StatusCode::CONFLICT,
            "already_decided",
            "already decided".into(),
        ));
    }
    Ok(Json(json!({"id": id, "status": "dismissed"})))
}

/// `POST /api/v1/projects/{id}/chat-actions/{action}/apply`
pub async fn apply_action(
    State(state): State<AppState>,
    caller: Caller,
    Path((project, id)): Path<(Uuid, Uuid)>,
) -> Result<Json<Value>, ApiError> {
    let (pool, kind, payload) = pending(&state, &caller, project, id).await?;
    let tenant = *caller.context.tenant_id.as_uuid();
    let principal = *caller.context.principal_id.as_uuid();
    // Claim it first: two clicks apply it once.
    if !decide(&pool, tenant, project, id, "applied", "applying")
        .await
        .map_err(db)?
    {
        return Err(refuse(
            StatusCode::CONFLICT,
            "already_decided",
            "already decided".into(),
        ));
    }
    let outcome: Result<String, String> = async {
        let t = |k: &str| {
            payload
                .get(k)
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string()
        };
        let claim = || {
            payload
                .get("claim_id")
                .and_then(|v| v.as_str())
                .and_then(|v| Uuid::parse_str(v).ok())
                .ok_or_else(|| "the memory item is missing".to_string())
        };
        let author = who(&pool, tenant, principal).await;
        let today = chrono::Utc::now().format("%Y-%m-%d");
        match kind.as_str() {
            "answer_conflict" => {
                let item = crate::inbox::SubmissionItem {
                    proposal_id: payload
                        .get("proposal_id")
                        .and_then(|v| v.as_str())
                        .and_then(|v| Uuid::parse_str(v).ok())
                        .ok_or("the conflict is missing")?,
                    proposal_version: payload
                        .get("proposal_version")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(0),
                    action: t("action"),
                    note: None,
                    statement: Some(t("statement")).filter(|s| !s.is_empty()),
                };
                let submission = crate::inbox::submit_items(
                    &state,
                    &pool,
                    tenant,
                    project,
                    principal,
                    crate::inbox::SubmissionRequest { items: vec![item] },
                )
                .await
                .map_err(|(_, Json(body))| {
                    body.get("detail")
                        .or_else(|| body.get("error"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("the answer could not be submitted")
                        .to_string()
                })?;
                Ok(format!("submitted for applying (submission {submission})"))
            }
            "correct_memory" => {
                let statement = t("statement");
                let note = owner_note(
                    &pool,
                    &state.evidence,
                    tenant,
                    project,
                    principal,
                    &format!(
                        "Correction by {author} on {today}: {statement} (was: {}).{}",
                        t("old_statement"),
                        Some(t("why"))
                            .filter(|w| !w.is_empty())
                            .map(|w| format!(" Why: {w}"))
                            .unwrap_or_default()
                    ),
                    "correction",
                )
                .await?;
                publish_owner_statement(
                    &pool,
                    crate::ActorScope::new(tenant, project, principal),
                    &statement,
                    note,
                    Some(claim()?),
                    &t("why"),
                )
                .await?;
                Ok("project memory corrected; the old statement is kept in history".into())
            }
            "add_memory" => {
                let statement = t("statement");
                let note = owner_note(
                    &pool,
                    &state.evidence,
                    tenant,
                    project,
                    principal,
                    &format!(
                        "Stated by {author} on {today}: {statement}{}",
                        Some(t("why"))
                            .filter(|w| !w.is_empty())
                            .map(|w| format!(" Why: {w}"))
                            .unwrap_or_default()
                    ),
                    "statement",
                )
                .await?;
                publish_owner_statement(
                    &pool,
                    crate::ActorScope::new(tenant, project, principal),
                    &statement,
                    note,
                    None,
                    &t("why"),
                )
                .await?;
                Ok("added to project memory".into())
            }
            "withdraw_memory" => {
                owner_note(
                    &pool,
                    &state.evidence,
                    tenant,
                    project,
                    principal,
                    &format!(
                        "Withdrawn by {author} on {today}: {}{}",
                        t("statement"),
                        Some(t("why"))
                            .filter(|w| !w.is_empty())
                            .map(|w| format!(" Why: {w}"))
                            .unwrap_or_default()
                    ),
                    "withdrawal",
                )
                .await?;
                withdraw(&pool, tenant, project, principal, claim()?, &t("why")).await?;
                Ok("taken out of project memory; history keeps it".into())
            }
            "create_agent" => {
                may_edit_agents(&state, &caller, project, "create").await?;
                // Sealed; a card proposed before cards were sealed kept its
                // arguments in the clear and was never to carry values.
                let body = match payload.get("sealed").and_then(|v| v.as_str()) {
                    Some(sealed) => crate::custom_agents::body_from_proposal(
                        &crate::custom_agents::open_proposal(tenant, project, sealed)?,
                        true,
                    )?,
                    None => crate::custom_agents::body_from_proposal(&payload["args"], false)?,
                };
                let chat = payload
                    .get("chat")
                    .and_then(|v| v.as_str())
                    .and_then(|v| Uuid::parse_str(v).ok());
                let name = body.name.trim().to_string();
                let missing: Vec<String> = body
                    .variables
                    .iter()
                    .filter(|v| {
                        !v.optional.unwrap_or(false) && v.value.as_deref().is_none_or(str::is_empty)
                    })
                    .map(|v| v.name.clone())
                    .collect();
                crate::custom_agents::save(&pool, tenant, project, None, body, principal, chat)
                    .await
                    .map_err(|(_, Json(e))| {
                        e.get("detail")
                            .and_then(|v| v.as_str())
                            .unwrap_or("the agent could not be created")
                            .to_string()
                    })?;
                Ok(if missing.is_empty() {
                    format!("created the agent {name}: run it from the Agents page")
                } else {
                    format!(
                        "created the agent {name}: fill in {} on the Agents page before it runs",
                        missing.join(", ")
                    )
                })
            }
            "update_agent" => {
                may_edit_agents(&state, &caller, project, "change").await?;
                let agent = payload
                    .get("agent_id")
                    .and_then(|v| v.as_str())
                    .and_then(|v| Uuid::parse_str(v).ok())
                    .ok_or("the agent is missing")?;
                let sealed = payload
                    .get("sealed")
                    .and_then(|v| v.as_str())
                    .ok_or("the change is missing")?;
                let change = crate::custom_agents::change_from_proposal(
                    &crate::custom_agents::open_proposal(tenant, project, sealed)?,
                )?;
                let name = crate::custom_agents::apply_change(
                    &pool, tenant, project, agent, change, principal,
                )
                .await?;
                Ok(format!("changed the agent {name}"))
            }
            "add_note" => {
                owner_note(
                    &pool,
                    &state.evidence,
                    tenant,
                    project,
                    principal,
                    &t("text"),
                    &t("about"),
                )
                .await?;
                Ok("kept in the references".into())
            }
            kind if crate::writeback::is_write(kind) => {
                crate::writeback::perform(&pool, tenant, project, kind, &payload).await
            }
            other => Err(format!(
                "{other:?} is not a change {product_name} knows",
                product_name = korestra_domain::PRODUCT
            )),
        }
    }
    .await;
    let (status, result) = match &outcome {
        Ok(r) => ("applied", r.clone()),
        Err(e) => ("failed", e.clone()),
    };
    sqlx::query(
        "UPDATE chat_actions SET status = $4, result = $5, decided_at = NOW()
          WHERE tenant_id = $1 AND project_id = $2 AND id = $3",
    )
    .bind(tenant)
    .bind(project)
    .bind(id)
    .bind(status)
    .bind(&result)
    .execute(&pool)
    .await
    .map_err(db)?;
    // Memory changed: the document follows (a conflict answer's submission
    // rewrites it itself).
    if status == "applied"
        && matches!(
            kind.as_str(),
            "correct_memory" | "add_memory" | "withdraw_memory"
        )
    {
        let _ =
            crate::inbox::queue_memory_rewrite(&state, &pool, tenant, project, principal, false)
                .await;
    }
    match outcome {
        Ok(_) => Ok(Json(json!({"id": id, "status": status, "result": result}))),
        Err(e) => Err(refuse(StatusCode::UNPROCESSABLE_ENTITY, "not_applied", e)),
    }
}

/// `PATCH /api/v1/projects/{id}/chat-actions/{action}` — edit a write draft
/// while it is still proposed.
pub async fn update_draft(
    State(state): State<AppState>,
    caller: Caller,
    Path((project, id)): Path<(Uuid, Uuid)>,
    Json(edit): Json<Value>,
) -> Result<Json<Value>, ApiError> {
    let (pool, kind, payload) = pending(&state, &caller, project, id).await?;
    if !crate::writeback::is_write(&kind) {
        return Err(refuse(
            StatusCode::UNPROCESSABLE_ENTITY,
            "not_a_draft",
            "this change has no draft to edit".into(),
        ));
    }
    let tenant = *caller.context.tenant_id.as_uuid();
    let next = crate::writeback::merge_edit(&kind, &payload, &edit)
        .map_err(|e| refuse(StatusCode::UNPROCESSABLE_ENTITY, "invalid_draft", e))?;
    let summary = crate::writeback::summary(&kind, &next);
    sqlx::query(
        "UPDATE chat_actions SET payload = $4, summary = $5
          WHERE tenant_id = $1 AND project_id = $2 AND id = $3 AND status = 'proposed'",
    )
    .bind(tenant)
    .bind(project)
    .bind(id)
    .bind(&next)
    .bind(&summary)
    .execute(&pool)
    .await
    .map_err(db)?;
    Ok(Json(json!({
        "id": id,
        "status": "proposed",
        "summary": summary,
        "draft": next,
    })))
}

/// The current status of each action a stored reply proposed.
pub struct ActionNow {
    pub status: String,
    pub result: String,
    pub draft: Value,
    pub preview: Option<Value>,
}

/// The current status of each action a stored reply proposed.
pub async fn statuses(
    pool: &PgPool,
    tenant: Uuid,
    project: Uuid,
    ids: &[Uuid],
) -> Result<BTreeMap<Uuid, ActionNow>, sqlx::Error> {
    if ids.is_empty() {
        return Ok(BTreeMap::new());
    }
    let rows = sqlx::query(
        "SELECT id, kind, status, result, payload FROM chat_actions
          WHERE tenant_id = $1 AND project_id = $2 AND id = ANY($3)",
    )
    .bind(tenant)
    .bind(project)
    .bind(ids)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|r| {
            let id: Uuid = r.get("id");
            let kind: String = r.get("kind");
            let kind_payload: Value = r.get("payload");
            let preview = match kind.as_str() {
                "create_agent" => kind_payload
                    .get("sealed")
                    .and_then(|v| v.as_str())
                    .and_then(|s| crate::custom_agents::open_proposal(tenant, project, s).ok())
                    .and_then(|opened| crate::custom_agents::body_from_proposal(&opened, true).ok())
                    .map(|body| crate::custom_agents::preview_new(&body)),
                "update_agent" => kind_payload
                    .get("sealed")
                    .and_then(|v| v.as_str())
                    .and_then(|s| crate::custom_agents::open_proposal(tenant, project, s).ok())
                    .and_then(|opened| crate::custom_agents::change_from_proposal(&opened).ok())
                    .map(|change| crate::custom_agents::preview_change(None, &change)),
                _ => None,
            };
            (
                id,
                ActionNow {
                    status: r.get("status"),
                    result: r.get("result"),
                    draft: kind_payload,
                    preview,
                },
            )
        })
        .collect())
}
