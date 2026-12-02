// SPDX-License-Identifier: Apache-2.0
//! The review inbox.
//!
//! * Statements that conflict with nothing are published automatically at the
//!   end of a proposal pass, and shown once so the owner can acknowledge or
//!   withdraw them.
//! * Conflicts wait for Approve (the new statement replaces the recorded one),
//!   Reject (keep what is recorded) or something else: both are correct, or
//!   the owner writes the correct statement.
//!   A conflict may also be left
//!   open (no reminders); while nobody has answered it, a newer source may
//!   settle it, which is shown once and can be reopened.
//! * Choices are staged in the browser and sent together; a background agent
//!   applies them, publishes what they released and rewrites the project's
//!   memory document.

use std::collections::{BTreeMap, BTreeSet};

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Value};
use sqlx::{PgPool, Row};
use uuid::Uuid;

use crate::caller::Caller;
use crate::review::{
    claim_proposal_in_sql, is_conflict, link_evidence, persist_decision, CasOutcome, ClaimSide,
    EvidenceRef, ProposalStatus, ReviewProposal, SettledBy,
};
use crate::AppState;

type ApiError = (StatusCode, Json<Value>);

/// Whether statements that conflict with nothing are published without a
/// click. Unset: on in local mode, off in shared mode.
/// `KORESTRA_AUTO_APPROVE=on` or `off`
/// wins either way.
pub fn auto_approve_enabled() -> bool {
    crate::hardening::auto_approve_enabled()
}

/// What a rejected statement is recognised by when it is found again:
/// subject, predicate and value, ignoring case and spacing. The wording of the
/// statement is not part of it, so a rewording does not bring it back.
pub fn rejected_key(side: &ClaimSide) -> String {
    let norm = |s: &str| {
        s.split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .to_lowercase()
    };
    let value = match &side.object_value {
        Value::String(v) => v.clone(),
        other => other.to_string(),
    };
    format!(
        "{}|{}|{}",
        norm(&side.subject),
        norm(&side.predicate),
        norm(&value)
    )
}

/// Statements a person rejected in this project: a conflict answered "keep
/// what is recorded", an automatically published statement withdrawn, or
/// both sides of a conflict the owner answered with their own statement
/// ("neither as written") — and a statement a newer source settled against,
/// unless the owner reopened that.
pub async fn rejected_keys(
    pool: &PgPool,
    tenant: Uuid,
    project: Uuid,
) -> Result<BTreeSet<String>, sqlx::Error> {
    let rows: Vec<(Value,)> = sqlx::query_as(
        "SELECT p.payload FROM proposals p
          WHERE p.tenant_id = $1 AND p.project_id = $2 AND p.payload IS NOT NULL
            AND p.status = 'resolved'
            AND ((p.payload->>'disposition' = 'reject'
                  AND EXISTS (SELECT 1 FROM review_decisions d
                               WHERE d.tenant_id = p.tenant_id AND d.project_id = p.project_id
                                 AND d.proposal_id = p.id AND d.action IN ('reject', 'retract')))
              OR (p.payload->>'disposition' = 'edit'
                  AND EXISTS (SELECT 1 FROM review_decisions d
                               WHERE d.tenant_id = p.tenant_id AND d.project_id = p.project_id
                                 AND d.proposal_id = p.id AND d.action = 'edit'))
              OR (p.payload->>'disposition' = 'settled_recorded'
                  AND NOT (p.payload ? 'reopened_at')
                  AND EXISTS (SELECT 1 FROM review_decisions d
                               WHERE d.tenant_id = p.tenant_id AND d.project_id = p.project_id
                                 AND d.proposal_id = p.id AND d.action = 'settled_recorded')))",
    )
    .bind(tenant)
    .bind(project)
    .fetch_all(pool)
    .await?;
    let mut keys = BTreeSet::new();
    for p in rows
        .into_iter()
        .filter_map(|(payload,)| serde_json::from_value::<ReviewProposal>(payload).ok())
    {
        keys.insert(rejected_key(&p.candidate));
        keys.insert(rejected_text_key(&p.candidate.statement));
        if p.disposition.as_deref() == Some("edit") && is_conflict(&p) && p.neighbor.is_present() {
            keys.insert(rejected_key(&p.neighbor));
            keys.insert(rejected_text_key(&p.neighbor.statement));
        }
    }
    Ok(keys)
}

/// The content words of a statement, for matching it in other words.
fn statement_words(statement: &str) -> BTreeSet<String> {
    const SMALL: &[&str] = &[
        "the", "a", "an", "is", "are", "was", "were", "be", "to", "of", "in", "on", "for", "and",
        "or", "with", "by", "as", "at", "from", "that", "this", "it", "its", "will", "must",
        "should", "can", "may", "not", "no", "we", "our", "they", "their", "has", "have", "had",
        "do", "does", "than", "then", "so", "if", "but", "into", "per", "all", "each", "also",
    ];
    statement
        .to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty() && !SMALL.contains(w))
        .map(|w| {
            if w.chars().count() > 4 && w.ends_with('s') && !w.ends_with("ss") {
                w[..w.len() - 1].to_string()
            } else {
                w.to_string()
            }
        })
        .collect()
}

/// A rejected statement, kept by its words (`text:` keys beside
/// `rejected_key`'s), so the same statement in other words is still
/// rejected (shared-mode e2e).
pub fn rejected_text_key(statement: &str) -> String {
    format!(
        "text:{}",
        statement_words(statement)
            .into_iter()
            .collect::<Vec<_>>()
            .join(" ")
    )
}

/// Whether `side` says a rejected statement again in other words: at least
/// four fifths of the words the two have between them are shared, and every
/// number is the same (5 customers is not 3 customers).
pub fn rejected_reworded(side: &ClaimSide, rejected: &BTreeSet<String>) -> bool {
    let words = statement_words(&side.statement);
    if words.len() < 4 {
        return false;
    }
    let numbers = |w: &BTreeSet<String>| -> BTreeSet<String> {
        w.iter()
            .filter(|x| x.chars().any(|c| c.is_ascii_digit()))
            .cloned()
            .collect()
    };
    rejected
        .iter()
        .filter_map(|k| k.strip_prefix("text:"))
        .any(|k| {
            let other: BTreeSet<String> = k.split(' ').map(str::to_string).collect();
            let shared = words.intersection(&other).count() as f64;
            let all = words.union(&other).count().max(1) as f64;
            numbers(&words) == numbers(&other) && shared / all >= 0.8
        })
}

async fn open_proposals(
    pool: &PgPool,
    tenant: Uuid,
    project: Uuid,
) -> Result<Vec<ReviewProposal>, sqlx::Error> {
    let rows: Vec<(Value,)> = sqlx::query_as(
        "SELECT payload FROM proposals
          WHERE tenant_id = $1 AND project_id = $2 AND status = 'open'
            AND payload IS NOT NULL",
    )
    .bind(tenant)
    .bind(project)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .filter_map(|(payload,)| serde_json::from_value(payload).ok())
        .collect())
}

/// A statement with a quote that is Korestra's own words copied into a source:
/// never published automatically, never settled by the agent.
pub fn from_korestra(p: &ReviewProposal) -> bool {
    p.candidate.evidence.iter().any(|e| e.own_words.is_some())
}

/// Publish every open proposal that conflicts with nothing and that no open
/// proposal disputes, exactly as a person's `approve_new` would, recorded as
/// `auto_approve`. Proposals in a submitted batch are left to it. Returns how
/// many were published.
pub async fn auto_publish_ready(
    pool: &PgPool,
    tenant: Uuid,
    project: Uuid,
    actor: Uuid,
) -> Result<usize, sqlx::Error> {
    let open = open_proposals(pool, tenant, project).await?;
    let disputed: BTreeSet<Uuid> = open.iter().filter_map(|q| q.neighbor_proposal_id).collect();
    let submitted: BTreeSet<Uuid> = sqlx::query_scalar(
        "SELECT id FROM proposals
          WHERE tenant_id = $1 AND project_id = $2 AND status = 'open'
            AND submission_id IS NOT NULL",
    )
    .bind(tenant)
    .bind(project)
    .fetch_all(pool)
    .await?
    .into_iter()
    .collect();
    let mut published = 0;
    for p in open {
        if is_conflict(&p)
            || disputed.contains(&p.id)
            || submitted.contains(&p.id)
            || from_korestra(&p)
        {
            continue;
        }
        let acted = p.proposal_version;
        let CasOutcome::Won { new_version } =
            claim_proposal_in_sql(pool, tenant, project, p.id, acted).await?
        else {
            // Someone decided it first: theirs stands.
            continue;
        };
        let mut q = p;
        q.status = ProposalStatus::Approved;
        q.disposition = Some("auto_approve".into());
        q.proposal_version = new_version;
        persist_decision(
            pool,
            tenant,
            actor,
            &q,
            "auto_approve",
            acted,
            "published automatically: it conflicts with nothing recorded or proposed",
        )
        .await?;
        sqlx::query(
            "UPDATE proposals SET auto_published_at = NOW()
              WHERE tenant_id = $1 AND project_id = $2 AND id = $3",
        )
        .bind(tenant)
        .bind(project)
        .bind(q.id)
        .execute(pool)
        .await?;
        published += 1;
    }
    Ok(published)
}

/// Withdraw an automatically published statement: a new history version that
/// is rejected, deprecated and withdrawn, so nothing reads it as current. The
/// earlier versions stay readable.
async fn retract(
    pool: &PgPool,
    tenant: Uuid,
    project: Uuid,
    actor: Uuid,
    proposal: Uuid,
    version: u64,
) -> Result<Outcome, sqlx::Error> {
    let mut tx = pool.begin().await?;
    let row = sqlx::query(
        "UPDATE proposals
            SET status = 'resolved', proposal_version = proposal_version + 1,
                acknowledged_at = NOW(),
                payload = jsonb_set(jsonb_set(jsonb_set(payload,
                            '{status}', '\"resolved\"'),
                            '{disposition}', '\"reject\"'),
                            '{proposal_version}', to_jsonb(proposal_version + 1)),
                updated_at = NOW()
          WHERE tenant_id = $1 AND project_id = $2 AND id = $3 AND proposal_version = $4
            AND status = 'approved' AND auto_published_at IS NOT NULL
      RETURNING proposal_version",
    )
    .bind(tenant)
    .bind(project)
    .bind(proposal)
    .bind(version as i32)
    .fetch_optional(&mut *tx)
    .await?;
    if row.is_none() {
        return Ok(Outcome::Skipped(
            "it changed since it was shown; it is shown again".into(),
        ));
    }
    sqlx::query(
        r#"
        INSERT INTO claim_history (tenant_id, project_id, claim_id, claim_version,
                                   subject, predicate, object_value, kind, modality,
                                   scope, review_status, lifecycle, dispute, support,
                                   effective_from, effective_to, known_at, recorded_by,
                                   evidence_revision_ids, statement, created_at)
        SELECT tenant_id, project_id, claim_id, claim_version + 1,
               subject, predicate, object_value, kind, modality,
               scope, 'rejected', 'deprecated', dispute, 'withdrawn',
               effective_from, effective_to, NOW(), $4,
               evidence_revision_ids, statement, NOW()
          FROM claim_history
         WHERE tenant_id = $1 AND project_id = $2 AND claim_id = $3
         ORDER BY claim_version DESC
         LIMIT 1
        ON CONFLICT (tenant_id, project_id, claim_id, claim_version) DO NOTHING
        "#,
    )
    .bind(tenant)
    .bind(project)
    .bind(proposal)
    .bind(actor)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "UPDATE claims SET status = 'rejected', updated_at = NOW()
          WHERE tenant_id = $1 AND project_id = $2 AND id = $3",
    )
    .bind(tenant)
    .bind(project)
    .bind(proposal)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "INSERT INTO review_decisions (tenant_id, project_id, proposal_id, id,
                                       proposal_version, actor_id, action, rationale, decided_at)
         VALUES ($1,$2,$3,$4,$5,$6,'retract','withdrawn from memory by the reviewer',NOW())",
    )
    .bind(tenant)
    .bind(project)
    .bind(proposal)
    .bind(Uuid::new_v4())
    .bind(version as i32)
    .bind(actor)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(Outcome::Applied)
}

// ---------------------------------------------------------------------------
// The inbox
// ---------------------------------------------------------------------------

/// Which section an item is in, and what may be done with it there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Section {
    Conflict,
    Added,
    Waiting,
    /// A conflict a newer source answered before anyone did: shown once.
    Settled,
    /// Published because the model called it compatible with a recorded
    /// statement (`scoped_compatible`): listed with both until the owner
    /// keeps it or rejects it.
    Compatible,
    /// Resting on Korestra's own words copied into a source: never published
    /// automatically.
    FromKorestra,
}

impl Section {
    fn actions(self) -> &'static [&'static str] {
        match self {
            // Approve = the new one; reject = keep the recorded one; both
            // are correct (not a conflict); the owner's own statement; or
            // not now (no reminders; a newer source may still settle it).
            Section::Conflict => &["approve", "reject", "both", "edit", "leave_open"],
            Section::Waiting | Section::FromKorestra => &["approve", "reject"],
            Section::Added => &["mark_read", "reject"],
            Section::Settled => &["mark_read", "reopen"],
            Section::Compatible => &["keep", "reject"],
        }
    }
}

struct Row0 {
    proposal: ReviewProposal,
    status: String,
    auto_published_at: Option<chrono::DateTime<chrono::Utc>>,
}

/// Every item that still needs the owner, with its section. Items in a
/// submitted batch, decided items and acknowledged ones are not here.
async fn inbox_items(
    pool: &PgPool,
    tenant: Uuid,
    project: Uuid,
) -> Result<Vec<(Section, Row0)>, sqlx::Error> {
    let rows = sqlx::query(
        "SELECT payload, status, auto_published_at FROM proposals
          WHERE tenant_id = $1 AND project_id = $2 AND payload IS NOT NULL
            AND submission_id IS NULL
            AND (status = 'open'
                 OR (status = 'approved' AND auto_published_at IS NOT NULL
                     AND acknowledged_at IS NULL)
                 OR (status = 'approved' AND auto_published_at IS NOT NULL
                     AND payload->>'relationship' = 'scoped_compatible'
                     AND NOT (payload ? 'compatible_kept_at'))
                 OR (status = 'resolved' AND payload ? 'settled_by'
                     AND acknowledged_at IS NULL))
          ORDER BY created_at",
    )
    .bind(tenant)
    .bind(project)
    .fetch_all(pool)
    .await?;
    let mut all = Vec::new();
    for r in rows {
        let Ok(proposal) = serde_json::from_value::<ReviewProposal>(r.get("payload")) else {
            continue;
        };
        all.push(Row0 {
            proposal,
            status: r.get("status"),
            auto_published_at: r.get("auto_published_at"),
        });
    }
    // A statement another open proposal disputes is decided through that
    // one ("which is correct?"), so it is not offered on its own.
    let disputed: BTreeSet<Uuid> = all
        .iter()
        .filter(|r| r.status == "open")
        .filter_map(|r| r.proposal.neighbor_proposal_id)
        .collect();
    Ok(all
        .into_iter()
        .filter_map(|r| {
            let section = if r.status == "resolved" && r.proposal.settled_by.is_some() {
                Section::Settled
            } else if r.status == "approved" && r.proposal.relationship == "scoped_compatible" {
                Section::Compatible
            } else if r.status != "open" {
                Section::Added
            } else if is_conflict(&r.proposal) {
                Section::Conflict
            } else if disputed.contains(&r.proposal.id) {
                return None;
            } else if from_korestra(&r.proposal) {
                Section::FromKorestra
            } else {
                Section::Waiting
            };
            Some((section, r))
        })
        .collect())
}

fn item_json(section: Section, r: &Row0) -> Value {
    let p = &r.proposal;
    json!({
        "id": p.id,
        "title": p.title,
        "proposal_version": p.proposal_version,
        "relationship": p.relationship,
        "conflict": section == Section::Conflict,
        "candidate": p.candidate,
        // A compatible statement is shown beside the one it holds with
        // (both in local Compatible and shared-mode Waiting sections).
        "neighbor": match (&p.beside, section) {
            (Some(b), Section::Compatible | Section::Waiting) => b,
            _ => &p.neighbor,
        },
        "neighbor_proposal_id": p.neighbor_proposal_id,
        "missing_information": p.missing_information,
        "auto_published_at": r.auto_published_at,
        "first_seen_at": p.first_seen_at,
        "settled_by": p.settled_by,
        "left_open_at": p.left_open_at,
        "reopened_at": p.reopened_at,
        "actions": section.actions(),
    })
}

fn ledger(state: &AppState) -> Result<PgPool, ApiError> {
    state.pg.clone().ok_or_else(|| {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error": "ledger_unavailable"})),
        )
    })
}

fn db_error(e: sqlx::Error) -> ApiError {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(json!({"error": "review_inbox_failed", "detail": e.to_string()})),
    )
}

async fn submission_json(
    pool: &PgPool,
    tenant: Uuid,
    project: Uuid,
    id: Uuid,
) -> Result<Option<Value>, sqlx::Error> {
    let row = sqlx::query(
        "SELECT id, status, items, results, memory_status, error, created_at, started_at,
                finished_at
           FROM review_submissions
          WHERE tenant_id = $1 AND project_id = $2 AND id = $3",
    )
    .bind(tenant)
    .bind(project)
    .bind(id)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(|r| {
        let items: Value = r.get("items");
        json!({
            "id": r.get::<Uuid, _>("id"),
            "status": r.get::<String, _>("status"),
            "items": items.as_array().map(|a| a.len()).unwrap_or(0),
            "results": r.get::<Value, _>("results"),
            "memory_status": r.get::<String, _>("memory_status"),
            "error": r.get::<Option<String>, _>("error"),
            "created_at": r.get::<chrono::DateTime<chrono::Utc>, _>("created_at"),
            "started_at": r.get::<Option<chrono::DateTime<chrono::Utc>>, _>("started_at"),
            "finished_at": r.get::<Option<chrono::DateTime<chrono::Utc>>, _>("finished_at"),
        })
    }))
}

/// Name the tool, title and link of every quote on the page, so the owner
/// can see where a statement comes from and open it.
async fn name_sources(
    pool: &PgPool,
    caller: &Caller,
    project: Uuid,
    sections: &mut BTreeMap<&str, Vec<Value>>,
) -> Result<(), sqlx::Error> {
    let mut ids = Vec::new();
    for items in sections.values() {
        for item in items {
            for side in ["candidate", "neighbor"] {
                for e in item[side]["evidence"].as_array().into_iter().flatten() {
                    if let Some(id) = e["revision_id"]
                        .as_str()
                        .and_then(|v| Uuid::parse_str(v).ok())
                    {
                        ids.push(id);
                    }
                }
            }
        }
    }
    let facts = crate::chat::source_facts(
        pool,
        caller.context,
        korestra_domain::ProjectId::from_uuid(project),
        &ids,
    )
    .await?;
    for items in sections.values_mut() {
        for item in items.iter_mut() {
            for side in ["candidate", "neighbor"] {
                let Some(ev) = item[side]["evidence"].as_array_mut() else {
                    continue;
                };
                for e in ev {
                    let Some(id) = e["revision_id"]
                        .as_str()
                        .and_then(|v| Uuid::parse_str(v).ok())
                    else {
                        continue;
                    };
                    if let Some((provider, title, url)) = facts.get(&id) {
                        e["source_provider"] = json!(provider);
                        if let Some(t) = title {
                            e["source_title"] = json!(t);
                        }
                        if let Some(u) = url {
                            e["source_url"] = json!(u);
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

/// `GET /api/v1/projects/{id}/review/inbox`
pub async fn get_inbox(
    State(state): State<AppState>,
    caller: Caller,
    Path(project_id): Path<Uuid>,
) -> Result<Json<Value>, ApiError> {
    state
        .authorize(
            &caller,
            Some(korestra_domain::ProjectId::from_uuid(project_id)),
            korestra_domain::authz::Action::ReadContent,
        )
        .await?;
    let pool = ledger(&state)?;
    let tenant = *caller.context.tenant_id.as_uuid();
    let items = inbox_items(&pool, tenant, project_id)
        .await
        .map_err(db_error)?;
    let mut sections: BTreeMap<&str, Vec<Value>> = BTreeMap::new();
    for key in [
        "conflicts",
        "added",
        "waiting",
        "settled",
        "compatible",
        "from_korestra",
    ] {
        sections.insert(key, Vec::new());
    }
    for (section, r) in &items {
        let key = match section {
            Section::Conflict => "conflicts",
            Section::Added => "added",
            Section::Waiting => "waiting",
            Section::Settled => "settled",
            Section::Compatible => "compatible",
            Section::FromKorestra => "from_korestra",
        };
        sections
            .entry(key)
            .or_default()
            .push(item_json(*section, r));
    }
    name_sources(&pool, &caller, project_id, &mut sections)
        .await
        .map_err(db_error)?;
    let latest: Option<Uuid> = sqlx::query_scalar(
        "SELECT id FROM review_submissions WHERE tenant_id = $1 AND project_id = $2
          ORDER BY created_at DESC LIMIT 1",
    )
    .bind(tenant)
    .bind(project_id)
    .fetch_optional(&pool)
    .await
    .map_err(db_error)?;
    let submission = match latest {
        Some(id) => submission_json(&pool, tenant, project_id, id)
            .await
            .map_err(db_error)?,
        None => None,
    };
    let memory = crate::memory::latest_summary(&pool, tenant, project_id)
        .await
        .map_err(db_error)?;
    Ok(Json(json!({
        "conflicts": sections["conflicts"],
        "added": sections["added"],
        "waiting": sections["waiting"],
        "settled": sections["settled"],
        "compatible": sections["compatible"],
        "from_korestra": sections["from_korestra"],
        "auto_publish": auto_approve_enabled(),
        "submission": submission,
        "memory": memory,
    })))
}

#[derive(Debug, Clone, Deserialize, serde::Serialize)]
pub struct SubmissionItem {
    pub proposal_id: Uuid,
    pub proposal_version: u64,
    pub action: String,
    /// The owner's own statement, for `edit` only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub statement: Option<String>,
    /// The Korestra note holding that statement in the owner's words, made when
    /// the batch is recorded — what the published statement cites. Never
    /// taken from the request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<Uuid>,
}

/// The longest statement an owner may write (as the review engine allows).
const MAX_STATEMENT_CHARS: usize = 8_192;

/// An `edit` carries the owner's statement, trimmed and bounded; nothing
/// else carries one.
fn owner_statement(item: &SubmissionItem) -> Result<Option<String>, &'static str> {
    if item.action != "edit" {
        return Ok(None);
    }
    match item.statement.as_deref().map(str::trim) {
        Some(t) if !t.is_empty() && t.chars().count() <= MAX_STATEMENT_CHARS => {
            Ok(Some(t.to_string()))
        }
        _ => Err("statement_required"),
    }
}

#[derive(Deserialize, Default)]
pub struct SubmissionRequest {
    #[serde(default)]
    pub items: Vec<SubmissionItem>,
}

/// `POST /api/v1/projects/{id}/review/submissions` — record the batch and
/// start the agent that applies it. Nothing is decided here: every item is
/// checked, and a single wrong item refuses the whole batch.
pub async fn create_submission(
    State(state): State<AppState>,
    caller: Caller,
    Path(project_id): Path<Uuid>,
    Json(mut req): Json<SubmissionRequest>,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    state
        .authorize(
            &caller,
            Some(korestra_domain::ProjectId::from_uuid(project_id)),
            korestra_domain::authz::Action::ReviewDecide,
        )
        .await?;
    let pool = ledger(&state)?;
    let items = req.items.len();
    let id = submit_items(
        &state,
        &pool,
        *caller.context.tenant_id.as_uuid(),
        project_id,
        *caller.context.principal_id.as_uuid(),
        std::mem::take(&mut req),
    )
    .await?;
    Ok((
        StatusCode::ACCEPTED,
        Json(json!({"submission_id": id, "items": items, "status": "queued"})),
    ))
}

/// Check and record a batch of decisions, and start the agent that applies
/// it — for Review's Submit and for an answer applied from chat.
pub(crate) async fn submit_items(
    state: &AppState,
    pool: &PgPool,
    tenant: Uuid,
    project: Uuid,
    actor: Uuid,
    mut req: SubmissionRequest,
) -> Result<Uuid, ApiError> {
    let pool = pool.clone();
    if req.items.is_empty() || req.items.len() > 1_000 {
        return Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({"error": "no_items", "detail": "submit between 1 and 1000 items"})),
        ));
    }
    let current: BTreeMap<Uuid, (Section, u64)> = inbox_items(&pool, tenant, project)
        .await
        .map_err(db_error)?
        .into_iter()
        .map(|(s, r)| (r.proposal.id, (s, r.proposal.proposal_version)))
        .collect();
    let mut seen = BTreeSet::new();
    for item in &req.items {
        if !seen.insert(item.proposal_id) {
            return Err((
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({"error": "duplicate_item", "proposal_id": item.proposal_id})),
            ));
        }
        let Some((section, version)) = current.get(&item.proposal_id) else {
            return Err((
                StatusCode::CONFLICT,
                Json(json!({
                    "error": "not_in_inbox",
                    "proposal_id": item.proposal_id,
                    "detail": "already decided, already submitted, or not in this project",
                })),
            ));
        };
        if !section.actions().contains(&item.action.as_str()) {
            return Err((
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({
                    "error": "action_not_allowed",
                    "proposal_id": item.proposal_id,
                    "allowed": section.actions(),
                })),
            ));
        }
        if let Err(error) = owner_statement(item) {
            return Err((
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({
                    "error": error,
                    "proposal_id": item.proposal_id,
                    "detail": format!(
                        "write the correct statement (1 to {MAX_STATEMENT_CHARS} characters)"
                    ),
                })),
            ));
        }
        if *version != item.proposal_version {
            return Err((
                StatusCode::CONFLICT,
                Json(json!({
                    "error": "stale_version",
                    "proposal_id": item.proposal_id,
                    "expected": item.proposal_version,
                    "actual": version,
                })),
            ));
        }
    }
    for item in &mut req.items {
        item.statement = owner_statement(item).unwrap_or_default();
        item.note = None;
        // An owner-written statement cites the owner's own words: without
        // evidence it would be published unsupported, and shared mode shows
        // no statement without evidence (`korestra_claim_in_scope`).
        if let Some(statement) = item.statement.clone().filter(|_| item.action == "edit") {
            let note = crate::chat_actions::owner_note(
                &pool,
                &state.evidence,
                tenant,
                project,
                actor,
                &format!("Written in Review as the correct statement: {statement}"),
                "statement",
            )
            .await
            .map_err(|e| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({"error": "note_failed", "detail": e})),
                )
            })?;
            item.note = Some(note);
        }
    }
    let id = Uuid::new_v4();
    let mut tx = pool.begin().await.map_err(db_error)?;
    sqlx::query(
        "INSERT INTO review_submissions (tenant_id, project_id, id, actor_id, items, status,
                                         created_at)
         VALUES ($1,$2,$3,$4,$5,'queued',NOW())",
    )
    .bind(tenant)
    .bind(project)
    .bind(id)
    .bind(actor)
    .bind(serde_json::to_value(&req.items).unwrap_or(Value::Null))
    .execute(&mut *tx)
    .await
    .map_err(db_error)?;
    // Claim the items for this batch: hidden from the inbox from now on, and
    // a concurrent submission of the same item loses here.
    for item in &req.items {
        let claimed = sqlx::query(
            "UPDATE proposals SET submission_id = $4
              WHERE tenant_id = $1 AND project_id = $2 AND id = $3 AND submission_id IS NULL",
        )
        .bind(tenant)
        .bind(project)
        .bind(item.proposal_id)
        .bind(id)
        .execute(&mut *tx)
        .await
        .map_err(db_error)?
        .rows_affected();
        if claimed == 0 {
            return Err((
                StatusCode::CONFLICT,
                Json(json!({"error": "already_submitted", "proposal_id": item.proposal_id})),
            ));
        }
    }
    tx.commit().await.map_err(db_error)?;
    spawn_apply(state.clone(), tenant, project, id, false);
    Ok(id)
}

/// `POST /api/v1/projects/{id}/memory` — rewrite the memory document now,
/// without decisions (a batch of none): with nothing to review there is
/// nothing to submit, and the document must still be writable.
pub async fn rewrite_memory_now(
    State(state): State<AppState>,
    caller: Caller,
    Path(project_id): Path<Uuid>,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    state
        .authorize(
            &caller,
            Some(korestra_domain::ProjectId::from_uuid(project_id)),
            korestra_domain::authz::Action::ReviewDecide,
        )
        .await?;
    let pool = ledger(&state)?;
    let id = queue_memory_rewrite(
        &state,
        &pool,
        *caller.context.tenant_id.as_uuid(),
        project_id,
        *caller.context.principal_id.as_uuid(),
        true,
    )
    .await?;
    Ok((
        StatusCode::ACCEPTED,
        Json(json!({"submission_id": id, "items": 0, "status": "queued"})),
    ))
}

/// Rewrite the memory document in the background (a batch of no decisions);
/// one already queued or applying does it too. `whole`: every part again (a
/// person asked for it), else only what changed.
pub(crate) async fn queue_memory_rewrite(
    state: &AppState,
    pool: &PgPool,
    tenant: Uuid,
    project: Uuid,
    actor: Uuid,
    whole: bool,
) -> Result<Uuid, ApiError> {
    let pool = pool.clone();
    let running: Option<Uuid> = sqlx::query_scalar(
        "SELECT id FROM review_submissions
          WHERE tenant_id = $1 AND project_id = $2 AND status IN ('queued', 'applying')
          LIMIT 1",
    )
    .bind(tenant)
    .bind(project)
    .fetch_optional(&pool)
    .await
    .map_err(db_error)?;
    if let Some(id) = running {
        // One is already on its way; it rewrites the document too.
        return Ok(id);
    }
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO review_submissions (tenant_id, project_id, id, actor_id, items, status,
                                         created_at)
         VALUES ($1,$2,$3,$4,'[]'::jsonb,'queued',NOW())",
    )
    .bind(tenant)
    .bind(project)
    .bind(id)
    .bind(actor)
    .execute(&pool)
    .await
    .map_err(db_error)?;
    spawn_apply(state.clone(), tenant, project, id, whole);
    Ok(id)
}

/// `GET /api/v1/projects/{id}/review/submissions/{submission_id}`
pub async fn get_submission(
    State(state): State<AppState>,
    caller: Caller,
    Path((project_id, submission_id)): Path<(Uuid, Uuid)>,
) -> Result<Json<Value>, ApiError> {
    state
        .authorize(
            &caller,
            Some(korestra_domain::ProjectId::from_uuid(project_id)),
            korestra_domain::authz::Action::ReadContent,
        )
        .await?;
    let pool = ledger(&state)?;
    match submission_json(
        &pool,
        *caller.context.tenant_id.as_uuid(),
        project_id,
        submission_id,
    )
    .await
    .map_err(db_error)?
    {
        Some(s) => Ok(Json(s)),
        None => Err((
            StatusCode::NOT_FOUND,
            Json(json!({"error": "submission_not_found"})),
        )),
    }
}

// ---------------------------------------------------------------------------
// The agent that applies a submission
// ---------------------------------------------------------------------------

#[derive(Debug)]
enum Outcome {
    Applied,
    Skipped(String),
}

/// The project's own folder: `<data dir>/projects/<project id>`.
pub fn project_folder(state: &AppState, project: Uuid) -> Option<std::path::PathBuf> {
    state
        .maintenance
        .data_dir
        .as_ref()
        .map(|d| d.join("projects").join(project.to_string()))
}

fn spawn_apply(state: AppState, tenant: Uuid, project: Uuid, submission: Uuid, whole: bool) {
    crate::settings::spawn(async move {
        let Some(pool) = state.pg.clone() else { return };
        let model = match crate::llm::extraction_model().await {
            Ok(Some((m, settings))) => Some((m, settings.model)),
            Ok(None) => None,
            Err(e) => {
                eprintln!("review submission {submission}: model settings invalid: {e}");
                None
            }
        };
        let folder = project_folder(&state, project);
        if let Err(e) = apply_submission(
            &pool,
            model.as_ref().map(|(m, n)| (m, n.as_str())),
            tenant,
            project,
            submission,
            folder.as_deref(),
            whole,
        )
        .await
        {
            eprintln!("review submission {submission} failed: {e}");
        }
    });
}

/// Start (again) every submission a stopped process left unfinished.
pub async fn resume_pending(state: &AppState) {
    let Some(pool) = state.pg.clone() else { return };
    let rows: Vec<(Uuid, Uuid, Uuid)> = sqlx::query_as(
        "SELECT tenant_id, project_id, id FROM review_submissions
          WHERE status IN ('queued', 'applying') ORDER BY created_at",
    )
    .fetch_all(&pool)
    .await
    .unwrap_or_default();
    for (tenant, project, id) in rows {
        spawn_apply(state.clone(), tenant, project, id, false);
    }
}

/// Apply one submission: every decision in order, then what they released,
/// then the memory document — only what changed, or all of it when `whole`.
/// Safe to run twice: an item already decided is skipped by its version
/// check.
#[allow(clippy::too_many_arguments)]
pub async fn apply_submission(
    pool: &PgPool,
    model: Option<(&korestra_model::ModelService, &str)>,
    tenant: Uuid,
    project: Uuid,
    submission: Uuid,
    folder: Option<&std::path::Path>,
    whole: bool,
) -> Result<(), sqlx::Error> {
    let row = sqlx::query(
        "UPDATE review_submissions SET status = 'applying', started_at = COALESCE(started_at, NOW())
          WHERE tenant_id = $1 AND project_id = $2 AND id = $3
            AND status IN ('queued', 'applying')
      RETURNING actor_id, items",
    )
    .bind(tenant)
    .bind(project)
    .bind(submission)
    .fetch_optional(pool)
    .await?;
    let Some(row) = row else { return Ok(()) };
    let actor: Uuid = row.get("actor_id");
    let items: Vec<SubmissionItem> =
        serde_json::from_value(row.get::<Value, _>("items")).unwrap_or_default();
    crate::checkpoints::started(pool, tenant, project, "memory", "").await?;

    let mut results = Vec::new();
    for item in &items {
        let outcome = match apply_one(pool, tenant, project, actor, item).await {
            Ok(o) => o,
            Err(e) => Outcome::Skipped(format!("could not be applied: {e}")),
        };
        if let Outcome::Skipped(_) = outcome {
            // Not decided: back in the inbox.
            sqlx::query(
                "UPDATE proposals SET submission_id = NULL
                  WHERE tenant_id = $1 AND project_id = $2 AND id = $3 AND submission_id = $4",
            )
            .bind(tenant)
            .bind(project)
            .bind(item.proposal_id)
            .bind(submission)
            .execute(pool)
            .await?;
        }
        results.push(match outcome {
            Outcome::Applied => json!({
                "proposal_id": item.proposal_id, "action": item.action, "outcome": "applied",
            }),
            Outcome::Skipped(why) => json!({
                "proposal_id": item.proposal_id, "action": item.action, "outcome": "skipped",
                "detail": why,
            }),
        });
    }
    // A rejected dispute releases the statement it disputed.
    let mut released = 0;
    if auto_approve_enabled() {
        released = auto_publish_ready(pool, tenant, project, actor).await?;
    }
    sqlx::query(
        "UPDATE review_submissions SET results = $4, memory_status = 'rewriting'
          WHERE tenant_id = $1 AND project_id = $2 AND id = $3",
    )
    .bind(tenant)
    .bind(project)
    .bind(submission)
    .bind(Value::Array(results))
    .execute(pool)
    .await?;

    let usage_start = model.map(|(m, _)| m.usage());
    let memory_status = match model {
        None => "skipped: no model is configured (LLM_MODEL and a provider)".to_string(),
        Some((model, name)) => {
            let written = if whole {
                crate::memory::rewrite_memory(
                    pool,
                    model,
                    name,
                    tenant,
                    project,
                    Some(submission),
                    folder,
                )
                .await
            } else {
                crate::memory::update_memory(
                    pool,
                    model,
                    name,
                    tenant,
                    project,
                    Some(submission),
                    folder,
                )
                .await
            };
            match written {
                Ok(r) => r.status(),
                Err(e) => format!("failed: {e}"),
            }
        }
    };
    if let (Some((m, name)), Some(start)) = (model, usage_start) {
        let spend = crate::model_usage::Spend::of(m, name, &start);
        if spend.usage.calls > 0 {
            crate::model_usage::record_submission(pool, tenant, project, submission, &spend)
                .await?;
        }
    }
    let ok = !memory_status.starts_with("failed");
    crate::checkpoints::finished(
        pool,
        tenant,
        project,
        "memory",
        "",
        if ok { "succeeded" } else { &memory_status },
        json!({"submission": submission, "released": released}),
    )
    .await?;
    sqlx::query(
        "UPDATE review_submissions
            SET status = 'applied', memory_status = $4, finished_at = NOW()
          WHERE tenant_id = $1 AND project_id = $2 AND id = $3",
    )
    .bind(tenant)
    .bind(project)
    .bind(submission)
    .bind(&memory_status)
    .execute(pool)
    .await?;
    Ok(())
}

async fn load(
    pool: &PgPool,
    tenant: Uuid,
    project: Uuid,
    id: Uuid,
) -> Result<Option<(ReviewProposal, String)>, sqlx::Error> {
    let row = sqlx::query(
        "SELECT payload, status FROM proposals
          WHERE tenant_id = $1 AND project_id = $2 AND id = $3 AND payload IS NOT NULL",
    )
    .bind(tenant)
    .bind(project)
    .bind(id)
    .fetch_optional(pool)
    .await?;
    Ok(row.and_then(|r| {
        serde_json::from_value::<ReviewProposal>(r.get("payload"))
            .ok()
            .map(|p| (p, r.get::<String, _>("status")))
    }))
}

async fn apply_one(
    pool: &PgPool,
    tenant: Uuid,
    project: Uuid,
    actor: Uuid,
    item: &SubmissionItem,
) -> Result<Outcome, sqlx::Error> {
    let Some((p, status)) = load(pool, tenant, project, item.proposal_id).await? else {
        return Ok(Outcome::Skipped("the proposal no longer exists".into()));
    };
    if p.proposal_version != item.proposal_version {
        return Ok(Outcome::Skipped(
            "it changed since it was shown; it is shown again".into(),
        ));
    }
    if status != "open" {
        // An automatically published statement: acknowledged or withdrawn.
        return match item.action.as_str() {
            "mark_read" => {
                sqlx::query(
                    "UPDATE proposals SET acknowledged_at = NOW()
                      WHERE tenant_id = $1 AND project_id = $2 AND id = $3",
                )
                .bind(tenant)
                .bind(project)
                .bind(p.id)
                .execute(pool)
                .await?;
                Ok(Outcome::Applied)
            }
            "keep" if p.relationship == "scoped_compatible" => {
                sqlx::query(
                    "UPDATE proposals
                        SET acknowledged_at = NOW(),
                            payload = jsonb_set(payload, '{compatible_kept_at}', to_jsonb(NOW()))
                      WHERE tenant_id = $1 AND project_id = $2 AND id = $3",
                )
                .bind(tenant)
                .bind(project)
                .bind(p.id)
                .execute(pool)
                .await?;
                Ok(Outcome::Applied)
            }
            "reopen" if p.settled_by.is_some() => reopen_settled(pool, tenant, project, p).await,
            "reject" if p.settled_by.is_none() => {
                retract(pool, tenant, project, actor, p.id, p.proposal_version).await
            }
            other => Ok(Outcome::Skipped(format!(
                "'{other}' does not apply to a published statement"
            ))),
        };
    }
    if item.action == "leave_open" {
        return leave_open(pool, tenant, project, &p).await;
    }
    let decision = match (item.action.as_str(), is_conflict(&p)) {
        // "Which is correct?" — the new one: it replaces the recorded one.
        ("approve", true) => "supersede",
        ("approve", false) => "approve_new",
        // Keep what is recorded; the new statement is refused.
        ("reject", _) => "reject",
        // Not a conflict: both are memory.
        ("both", true) => "scope_both",
        // Neither as written: the owner's statement replaces both.
        ("edit", true) => "edit",
        (other, _) => {
            return Ok(Outcome::Skipped(format!(
                "'{other}' does not apply to an open proposal"
            )))
        }
    };
    let CasOutcome::Won { new_version } =
        claim_proposal_in_sql(pool, tenant, project, p.id, item.proposal_version).await?
    else {
        return Ok(Outcome::Skipped(
            "someone decided it first; their decision stands".into(),
        ));
    };
    let mut q = p;
    q.status = ProposalStatus::Resolved;
    q.disposition = Some(decision.to_string());
    q.proposal_version = new_version;
    let note = match decision {
        "edit" => {
            q.edited_statement = item.statement.clone();
            if let (Some(note), Some(statement)) = (item.note, item.statement.clone()) {
                q.candidate.evidence.push(EvidenceRef {
                    revision_id: note.to_string(),
                    locator: concat!(korestra_domain::product!(), " note").into(),
                    quote: statement,
                    own_words: None,
                });
            }
            "review inbox: the reviewer wrote the correct statement in place of both"
        }
        "scope_both" => "review inbox: both statements are correct (not a conflict)",
        _ => "review inbox",
    };
    persist_decision(
        pool,
        tenant,
        actor,
        &q,
        decision,
        item.proposal_version,
        note,
    )
    .await?;
    if decision == "scope_both" {
        if let Some(other) = q.neighbor_proposal_id {
            publish_other_side(pool, tenant, project, actor, other, q.id).await?;
        }
    }
    // A person decided: nothing left to acknowledge.
    sqlx::query(
        "UPDATE proposals SET acknowledged_at = NOW()
          WHERE tenant_id = $1 AND project_id = $2 AND id = $3",
    )
    .bind(tenant)
    .bind(project)
    .bind(q.id)
    .execute(pool)
    .await?;
    Ok(Outcome::Applied)
}

/// "Not now": the conflict stays a question, without reminders, and is back
/// in the inbox at once. Its version does not change, so a choice staged
/// against it still applies.
async fn leave_open(
    pool: &PgPool,
    tenant: Uuid,
    project: Uuid,
    p: &ReviewProposal,
) -> Result<Outcome, sqlx::Error> {
    if !is_conflict(p) {
        return Ok(Outcome::Skipped("only a conflict can be left open".into()));
    }
    let mut tx = pool.begin().await?;
    sqlx::query(
        "UPDATE proposals
            SET payload = jsonb_set(payload, '{left_open_at}', to_jsonb(NOW())),
                submission_id = NULL, updated_at = NOW()
          WHERE tenant_id = $1 AND project_id = $2 AND id = $3 AND status = 'open'",
    )
    .bind(tenant)
    .bind(project)
    .bind(p.id)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "DELETE FROM review_routing WHERE tenant_id = $1 AND project_id = $2 AND proposal_id = $3",
    )
    .bind(tenant)
    .bind(project)
    .bind(p.id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(Outcome::Applied)
}

/// A newer source's answer to a conflict nobody has answered, as the
/// project agent's `settle_conflict` gives it.
#[derive(Debug, Clone)]
pub struct Settlement {
    /// `new`, `recorded` or `both`.
    pub answer: String,
    /// The item, as the owner would recognise it.
    pub source: String,
    /// Quotes already checked word for word against that item.
    pub evidence: Vec<EvidenceRef>,
    pub why: String,
}

/// Settle an open conflict from a newer source.
/// Checked here:
/// the conflict is open, not being answered by the owner right now, not one
/// the owner reopened, and the settling item is not one the conflict already
/// cites. The answer is applied with the same rules as a person's (new =
/// supersede, recorded = keep, both = not a conflict), recorded as
/// `settled_*`, and shown to the owner once. `Ok(Err(why))` is a refusal.
pub async fn settle_from_source(
    pool: &PgPool,
    tenant: Uuid,
    project: Uuid,
    actor: Uuid,
    conflict: Uuid,
    s: Settlement,
) -> Result<Result<(), String>, sqlx::Error> {
    let decision = match s.answer.as_str() {
        "new" => "settled_new",
        "recorded" => "settled_recorded",
        "both" => "settled_both",
        _ => return Ok(Err("answer must be new, recorded or both".into())),
    };
    let row = sqlx::query(
        "SELECT payload, status, submission_id FROM proposals
          WHERE tenant_id = $1 AND project_id = $2 AND id = $3 AND payload IS NOT NULL",
    )
    .bind(tenant)
    .bind(project)
    .bind(conflict)
    .fetch_optional(pool)
    .await?;
    let Some(row) = row else {
        return Ok(Err("there is no such conflict".into()));
    };
    let Ok(p) = serde_json::from_value::<ReviewProposal>(row.get("payload")) else {
        return Ok(Err("there is no such conflict".into()));
    };
    if row.get::<String, _>("status") != "open" || !is_conflict(&p) {
        return Ok(Err("that conflict is already answered".into()));
    }
    if row.get::<Option<Uuid>, _>("submission_id").is_some() {
        return Ok(Err("the owner is answering it right now".into()));
    }
    if p.reopened_at.is_some() {
        return Ok(Err(
            "the owner reopened it after a source settled it: only they answer it".into(),
        ));
    }
    // A new statement resting on Korestra's own words is a person's to decide.
    if from_korestra(&p) {
        return Ok(Err(concat!(
            "its new statement rests on ",
            korestra_domain::product!(),
            "'s own words copied into a source: only the owner \
             answers it"
        )
        .into()));
    }
    if s.evidence.iter().any(|e| e.own_words.is_some()) {
        return Ok(Err(concat!(
            korestra_domain::product!(),
            "'s own words cannot settle a conflict"
        )
        .into()));
    }
    // No record decides it: the agent judged which source counts, and the
    // side it keeps keeps its own evidence.
    let judged = s.evidence.is_empty();
    let mut s = s;
    if judged {
        if s.why.trim().chars().count() < 12 {
            return Ok(Err(
                "say which source counts for this and why (the why is shown to the owner)".into(),
            ));
        }
        s.evidence = match decision {
            "settled_new" => p.candidate.evidence.clone(),
            "settled_recorded" => p.neighbor.evidence.clone(),
            _ => p
                .candidate
                .evidence
                .iter()
                .chain(&p.neighbor.evidence)
                .cloned()
                .collect(),
        };
        s.source = format!(
            "judged by the agent from {}",
            s.evidence
                .first()
                .map(|e| e.locator.clone())
                .unwrap_or_else(|| "the sources the conflict cites".into())
        );
    }
    let acted = p.proposal_version;
    let CasOutcome::Won { new_version } =
        claim_proposal_in_sql(pool, tenant, project, p.id, acted).await?
    else {
        return Ok(Err("it changed meanwhile; look at it again".into()));
    };
    let mut q = p;
    q.status = ProposalStatus::Resolved;
    q.disposition = Some(decision.to_string());
    q.proposal_version = new_version;
    q.settled_by = Some(SettledBy {
        answer: s.answer.clone(),
        source: s.source.clone(),
        evidence: s.evidence.clone(),
        why: s.why.chars().take(500).collect(),
        at: chrono::Utc::now(),
        appended: Some(decision != "settled_recorded" && !judged),
    });
    if decision != "settled_recorded" && !judged {
        // The published statement cites what settled it, too.
        q.candidate.evidence.extend(s.evidence.iter().cloned());
    }
    let first = s
        .evidence
        .first()
        .map(|e| e.quote.chars().take(200).collect::<String>())
        .unwrap_or_default();
    let note = format!(
        "settled by the agent ({}): \"{first}\" — {}",
        s.source,
        s.why.chars().take(300).collect::<String>()
    );
    persist_decision(pool, tenant, actor, &q, decision, acted, &note).await?;
    match decision {
        "settled_recorded" if !judged => {
            // What is recorded now cites what settled it.
            if let (None, Some(claim)) = (q.neighbor_proposal_id, q.neighbor.claim_id) {
                let mut tx = pool.begin().await?;
                link_evidence(&mut tx, tenant, project, claim, &s.evidence).await?;
                tx.commit().await?;
            }
        }
        "settled_both" => {
            if let Some(other) = q.neighbor_proposal_id {
                publish_other_side(pool, tenant, project, actor, other, q.id).await?;
            }
        }
        _ => {}
    }
    Ok(Ok(()))
}

/// The owner disagrees with what a source settled: memory goes back to what
/// it was, and the question is theirs again — as a new item, so the settled
/// one stays in the history. Only a person answers it from then on.
async fn reopen_settled(
    pool: &PgPool,
    tenant: Uuid,
    project: Uuid,
    p: ReviewProposal,
) -> Result<Outcome, sqlx::Error> {
    let Some(settled) = p.settled_by.clone() else {
        return Ok(Outcome::Skipped(
            "only a settled conflict can be reopened".into(),
        ));
    };
    let decision = p.disposition.clone().unwrap_or_default();
    let mut tx = pool.begin().await?;
    let marked = sqlx::query(
        "UPDATE proposals
            SET acknowledged_at = NOW(),
                payload = jsonb_set(payload, '{reopened_at}', to_jsonb(NOW())),
                updated_at = NOW()
          WHERE tenant_id = $1 AND project_id = $2 AND id = $3 AND proposal_version = $4
            AND status = 'resolved' AND acknowledged_at IS NULL",
    )
    .bind(tenant)
    .bind(project)
    .bind(p.id)
    .bind(p.proposal_version as i32)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if marked == 0 {
        return Ok(Outcome::Skipped(
            "it changed since it was shown; it is shown again".into(),
        ));
    }
    if decision == "settled_new" || decision == "settled_both" {
        // What the source published is withdrawn (history kept).
        withdraw_claim(&mut tx, tenant, project, p.id).await?;
    }
    if decision == "settled_new" {
        match (p.neighbor_proposal_id, p.neighbor.claim_id) {
            // The recorded statement it replaced is current again.
            (None, Some(claim)) => {
                sqlx::query(
                    r#"
                    INSERT INTO claim_history (tenant_id, project_id, claim_id, claim_version,
                                               subject, predicate, object_value, kind, modality,
                                               scope, review_status, lifecycle, dispute, support,
                                               effective_from, effective_to, known_at, recorded_by,
                                               evidence_revision_ids, statement, created_at)
                    SELECT tenant_id, project_id, claim_id, claim_version + 1,
                           subject, predicate, object_value, kind, modality,
                           scope, review_status, 'current', dispute, support,
                           effective_from, effective_to, NOW(), recorded_by,
                           evidence_revision_ids, statement, NOW()
                      FROM claim_history
                     WHERE tenant_id = $1 AND project_id = $2 AND claim_id = $3
                     ORDER BY claim_version DESC
                     LIMIT 1
                    ON CONFLICT (tenant_id, project_id, claim_id, claim_version) DO NOTHING
                    "#,
                )
                .bind(tenant)
                .bind(project)
                .bind(claim)
                .execute(&mut *tx)
                .await?;
            }
            // The waiting statement it closed waits again.
            (Some(other), _) => {
                sqlx::query(
                    "UPDATE proposals
                        SET status = 'open', proposal_version = proposal_version + 1,
                            payload = jsonb_set(jsonb_set(jsonb_set(payload,
                                        '{status}', '\"open\"'),
                                        '{disposition}', 'null'),
                                        '{proposal_version}', to_jsonb(proposal_version + 1)),
                            updated_at = NOW()
                      WHERE tenant_id = $1 AND project_id = $2 AND id = $3
                        AND status = 'resolved' AND payload->>'disposition' = 'reject'",
                )
                .bind(tenant)
                .bind(project)
                .bind(other)
                .execute(&mut *tx)
                .await?;
            }
            _ => {}
        }
    }
    if decision == "settled_recorded" {
        if let (None, Some(claim)) = (p.neighbor_proposal_id, p.neighbor.claim_id) {
            for ev in &settled.evidence {
                if let Ok(rev) = Uuid::parse_str(&ev.revision_id) {
                    sqlx::query(
                        "DELETE FROM evidence_links
                          WHERE tenant_id = $1 AND project_id = $2 AND claim_id = $3
                            AND revision_id = $4 AND quote = $5",
                    )
                    .bind(tenant)
                    .bind(project)
                    .bind(claim)
                    .bind(rev)
                    .bind(&ev.quote)
                    .execute(&mut *tx)
                    .await?;
                }
            }
        }
    }
    // The question again, as the owner's: without what settling appended to
    // the candidate's evidence, and with every quote it was raised with (a
    // judged settlement quotes the candidate's own items and added nothing).
    let mut again = p.clone();
    again.id = Uuid::new_v4();
    let key = |e: &EvidenceRef| (e.revision_id.clone(), e.quote.clone());
    let tail = settled.evidence.len();
    let own = &again.candidate.evidence;
    if settled.appended_evidence()
        && tail <= own.len()
        && own[own.len() - tail..]
            .iter()
            .map(key)
            .eq(settled.evidence.iter().map(key))
    {
        let keep = own.len() - tail;
        again.candidate.evidence.truncate(keep);
    }
    again.status = ProposalStatus::Open;
    again.proposal_version = 1;
    again.disposition = None;
    again.edited_statement = None;
    again.left_open_at = None;
    again.reopened_at = Some(chrono::Utc::now());
    again.notify_count = 0;
    let owner: Uuid = sqlx::query_scalar(
        "SELECT owner_id FROM proposals WHERE tenant_id = $1 AND project_id = $2 AND id = $3",
    )
    .bind(tenant)
    .bind(project)
    .bind(p.id)
    .fetch_one(&mut *tx)
    .await?;
    sqlx::query(
        "INSERT INTO proposals (tenant_id, project_id, id, proposal_version, title, description,
                                status, owner_id, payload, created_at, updated_at)
         VALUES ($1,$2,$3,1,$4,$5,'open',$6,$7,NOW(),NOW())",
    )
    .bind(tenant)
    .bind(project)
    .bind(again.id)
    .bind(&again.title)
    .bind(&again.relationship)
    .bind(owner)
    .bind(serde_json::to_value(&again).unwrap_or(Value::Null))
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(Outcome::Applied)
}

/// Take a published statement out of memory with a new history version
/// (rejected, deprecated, withdrawn); earlier versions stay readable.
pub(crate) async fn withdraw_claim(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    tenant: Uuid,
    project: Uuid,
    claim: Uuid,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        r#"
        INSERT INTO claim_history (tenant_id, project_id, claim_id, claim_version,
                                   subject, predicate, object_value, kind, modality,
                                   scope, review_status, lifecycle, dispute, support,
                                   effective_from, effective_to, known_at, recorded_by,
                                   evidence_revision_ids, statement, created_at)
        SELECT tenant_id, project_id, claim_id, claim_version + 1,
               subject, predicate, object_value, kind, modality,
               scope, 'rejected', 'deprecated', dispute, 'withdrawn',
               effective_from, effective_to, NOW(), recorded_by,
               evidence_revision_ids, statement, NOW()
          FROM claim_history
         WHERE tenant_id = $1 AND project_id = $2 AND claim_id = $3
         ORDER BY claim_version DESC
         LIMIT 1
        ON CONFLICT (tenant_id, project_id, claim_id, claim_version) DO NOTHING
        "#,
    )
    .bind(tenant)
    .bind(project)
    .bind(claim)
    .execute(&mut **tx)
    .await?;
    sqlx::query(
        "UPDATE claims SET status = 'rejected', updated_at = NOW()
          WHERE tenant_id = $1 AND project_id = $2 AND id = $3",
    )
    .bind(tenant)
    .bind(project)
    .bind(claim)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Take a statement out of memory on a person's decision, as a reject does:
/// a new version (history kept), the claim rejected, and the proposal it was
/// published from resolved as rejected so the same words are not proposed
/// again; `rationale` is recorded with the decision.
pub(crate) async fn withdraw_statement(
    pool: &PgPool,
    tenant: Uuid,
    project: Uuid,
    actor: Uuid,
    claim: Uuid,
    rationale: &str,
) -> Result<(), sqlx::Error> {
    let mut tx = pool.begin().await?;
    withdraw_claim(&mut tx, tenant, project, claim).await?;
    // A statement published from a proposal shares its id: mark that
    // proposal rejected, so the same statement is not proposed again.
    let version: Option<i32> = sqlx::query_scalar(
        "UPDATE proposals
            SET status = 'resolved', acknowledged_at = NOW(),
                payload = jsonb_set(payload, '{disposition}', '\"reject\"'), updated_at = NOW()
          WHERE tenant_id = $1 AND project_id = $2 AND id = $3 AND payload IS NOT NULL
      RETURNING proposal_version",
    )
    .bind(tenant)
    .bind(project)
    .bind(claim)
    .fetch_optional(&mut *tx)
    .await?;
    if let Some(v) = version {
        sqlx::query(
            "INSERT INTO review_decisions (tenant_id, project_id, proposal_id, id,
                                           proposal_version, actor_id, action, rationale,
                                           decided_at)
             VALUES ($1, $2, $3, $4, $5, $6, 'retract', $7, NOW())",
        )
        .bind(tenant)
        .bind(project)
        .bind(claim)
        .bind(Uuid::new_v4())
        .bind(v)
        .bind(actor)
        .bind(rationale)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await
}

/// "Both are correct" over a statement still waiting for review publishes
/// that one too — unless it conflicts with memory on its own, in which case
/// it is asked about as its own conflict.
async fn publish_other_side(
    pool: &PgPool,
    tenant: Uuid,
    project: Uuid,
    actor: Uuid,
    other: Uuid,
    decided: Uuid,
) -> Result<(), sqlx::Error> {
    let Some((p, status)) = load(pool, tenant, project, other).await? else {
        return Ok(());
    };
    if status != "open" || is_conflict(&p) {
        return Ok(());
    }
    let CasOutcome::Won { new_version } =
        claim_proposal_in_sql(pool, tenant, project, p.id, p.proposal_version).await?
    else {
        return Ok(());
    };
    let acted = p.proposal_version;
    let mut q = p;
    q.status = ProposalStatus::Resolved;
    q.disposition = Some("approve_new".into());
    q.proposal_version = new_version;
    persist_decision(
        pool,
        tenant,
        actor,
        &q,
        "approve_new",
        acted,
        &format!("review inbox: both correct, answered on proposal {decided}"),
    )
    .await?;
    sqlx::query(
        "UPDATE proposals SET acknowledged_at = NOW()
          WHERE tenant_id = $1 AND project_id = $2 AND id = $3",
    )
    .bind(tenant)
    .bind(project)
    .bind(q.id)
    .execute(pool)
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Shared-mode e2e: the owner rejected a statement; a
    /// rebuild found it again in other words and published it, although
    /// "your earlier rejections stay in force".
    #[test]
    fn a_rejected_statement_reworded_is_still_rejected() {
        let mut rejected = BTreeSet::new();
        rejected.insert(rejected_text_key(
            "The month-end close report for finance is to cover trial balance, unbilled revenue \
             and open receivables per customer and be exportable as CSV; it is needed for the pilot.",
        ));
        let mut again = ClaimSide::none();
        again.statement = "The month-end close report for finance must give trial balance, unbilled \
             revenue and open receivables per customer, exportable as CSV, and is needed for the pilot."
            .into();
        assert!(rejected_reworded(&again, &rejected));
        let mut other = ClaimSide::none();
        other.statement = "The month-end close must finish by the third working day.".into();
        assert!(!rejected_reworded(&other, &rejected));
        // Other numbers are another statement.
        let mut pilot = BTreeSet::new();
        pilot.insert(rejected_text_key(
            "The Orion Ledger pilot runs with 3 customers.",
        ));
        let mut five = ClaimSide::none();
        five.statement = "The Orion Ledger pilot runs with 5 customers.".into();
        assert!(!rejected_reworded(&five, &pilot));
    }

    fn side(subject: &str, predicate: &str, value: &str) -> ClaimSide {
        ClaimSide {
            subject: subject.into(),
            predicate: predicate.into(),
            object_value: Value::String(value.into()),
            ..ClaimSide::none()
        }
    }

    #[test]
    fn a_rejected_statement_is_recognised_in_other_case_and_spacing() {
        assert_eq!(
            rejected_key(&side("Deploys ", "day", "Friday")),
            rejected_key(&side("deploys", "Day", "  friday"))
        );
        assert_ne!(
            rejected_key(&side("Deploys", "day", "Friday")),
            rejected_key(&side("Deploys", "day", "Monday"))
        );
    }

    #[test]
    fn each_section_offers_its_own_actions() {
        assert_eq!(
            Section::Conflict.actions(),
            &["approve", "reject", "both", "edit", "leave_open"]
        );
        assert_eq!(Section::Settled.actions(), &["mark_read", "reopen"]);
        assert_eq!(Section::Added.actions(), &["mark_read", "reject"]);
        assert_eq!(Section::Waiting.actions(), &["approve", "reject"]);
    }
}
