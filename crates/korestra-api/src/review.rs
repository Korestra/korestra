// SPDX-License-Identifier: Apache-2.0
//! Knowledge Delta and review interface (backend).
//!
//! In-memory review store + axum routes. Storage note: with no database
//! configured the store is in-memory (documented limitation — review state
//! survives only the process); the SQL ledger remains canonical and
//! The approval transaction persists decisions there when a DB is
//! configured. Optimistic concurrency: every decision carries the exact
//! proposal version; wrong version → 409 stale. Batch approval is atomic:
//! any unresolved conflict in the batch refuses the WHOLE batch.
//!
//! Authorization: routes live under the same local session guard as all
//! other routes (Host/Origin/CSRF + session). In local mode the implicit
//! principal is the reviewer; with sign-in, the reviewer roles apply.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::Json;
use serde::{Deserialize, Serialize};
use serde_json::json;
use uuid::Uuid;

use crate::caller::Caller;
use crate::AppState;

// ---------------------------------------------------------------------------
// Domain records
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct EvidenceRef {
    pub revision_id: String,
    pub locator: String,
    pub quote: String,
    /// What Korestra wrote that this quote is, when it is Korestra's own words copied
    /// into the source: a statement resting
    /// on one is never published automatically.
    #[serde(
        default,
        alias = "korestra_words",
        skip_serializing_if = "Option::is_none"
    )]
    pub own_words: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClaimSide {
    pub subject: String,
    pub predicate: String,
    pub object_value: serde_json::Value,
    pub statement: String,
    pub kind: String,
    pub modality: String,
    pub evidence: Vec<EvidenceRef>,
    /// The already-published claim this side IS, when it is one. Set on the
    /// neighbor of a change proposal so `supersede` knows which claim to
    /// retire; absent on a brand-new candidate. Optional so every proposal
    /// payload written before it existed still deserializes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claim_id: Option<Uuid>,
    /// Scope the source stated (component, environment, customer segment,
    /// release), when it stated one. Unknown stays absent, never guessed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<serde_json::Value>,
    /// Effective interval the source stated, as given (ISO date or time).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub valid_from: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub valid_to: Option<String>,
    /// The source's own words for when it happens ("by the end of the
    /// month"), copied from a quote.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub time_words: Option<String>,
    /// A date (YYYY-MM-DD) it happens on, when one is known; unknown stays
    /// absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_date: Option<String>,
    /// `stated` (a quote writes the date) | `inferred` (worked out from the
    /// words and when they were said — never shown as what the source said).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub date_basis: Option<String>,
}

impl ClaimSide {
    /// The empty side of a proposal that has no neighbor: a brand-new
    /// assertion with nothing already published to compare it against.
    pub fn none() -> Self {
        Self {
            subject: String::new(),
            predicate: String::new(),
            object_value: serde_json::Value::Null,
            statement: String::new(),
            kind: String::new(),
            modality: String::new(),
            evidence: vec![],
            claim_id: None,
            scope: None,
            valid_from: None,
            valid_to: None,
            time_words: None,
            resolved_date: None,
            date_basis: None,
        }
    }

    /// True when this side is something already recorded: a published claim,
    /// or a statement shown for comparison.
    pub fn is_present(&self) -> bool {
        self.claim_id.is_some() || !self.statement.trim().is_empty()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProposalStatus {
    Open,
    Resolved,
    Approved,
}

/// One reviewable comparison (from the comparison engine or deterministic
/// scalar rules). Status/version live here; the relationship is a LABEL
/// produced by the engine, never a decision.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReviewProposal {
    pub id: Uuid,
    pub project_id: Uuid,
    pub title: String,
    pub relationship: String,
    pub candidate: ClaimSide,
    pub neighbor: ClaimSide,
    /// When the neighbor is a proposal still waiting for review rather than
    /// published memory: that proposal's id (it publishes under the same id,
    /// so `neighbor.claim_id` carries it too). While this proposal is open,
    /// that one is CONTESTED and cannot be approved on its own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub neighbor_proposal_id: Option<Uuid>,
    pub missing_information: Vec<String>,
    pub status: ProposalStatus,
    pub proposal_version: u64,
    /// Disposition recorded by the reviewer decision ("keep_current",
    /// "supersede", "scope_both", "edit", "reject", "defer").
    pub disposition: Option<String>,
    /// Reviewer-edited statement (authorship = reviewer_edit, preserved).
    pub edited_statement: Option<String>,
    /// Routing/aging. `first_seen_at` is the FIRST sighting of this
    /// meaning, preserved across re-derivation so backlog age stays honest.
    pub fingerprint: String,
    pub assignee: Option<String>,
    pub first_seen_at: chrono::DateTime<chrono::Utc>,
    pub notify_count: u32,
    /// Set when a newer source answered this conflict before anyone did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settled_by: Option<SettledBy>,
    /// The owner chose to leave this conflict open: no reminders.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub left_open_at: Option<chrono::DateTime<chrono::Utc>>,
    /// The owner reopened what a source had settled: only a person answers
    /// it from now on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reopened_at: Option<chrono::DateTime<chrono::Utc>>,
    /// For a `scoped_compatible` statement: the recorded statement it was
    /// judged to hold beside, with its quotes, so the owner sees both.
    /// Never a neighbor: publishing
    /// it replaces nothing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub beside: Option<ClaimSide>,
}

/// What settled a conflict nobody had answered: the item, its words, and
/// the answer it gives.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SettledBy {
    /// `new` (the new statement replaces the recorded one), `recorded`
    /// (keep it) or `both` (not a conflict).
    pub answer: String,
    /// The item, as the owner would recognise it ("Confluence page …").
    pub source: String,
    pub evidence: Vec<EvidenceRef>,
    pub why: String,
    pub at: chrono::DateTime<chrono::Utc>,
    /// Whether settling appended `evidence` to the candidate's own (an item
    /// that decided it); a judged settlement quotes the conflict's own items
    /// and appends nothing. Unset on records written before it was recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub appended: Option<bool>,
}

impl SettledBy {
    /// Whether the candidate's evidence ends with what settling added.
    pub fn appended_evidence(&self) -> bool {
        self.appended
            .unwrap_or_else(|| !self.source.starts_with("judged by the agent"))
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ReviewDecisionRecord {
    pub proposal_id: Uuid,
    pub proposal_version: u64,
    pub decision: String,
    pub actor_id: String,
    pub decided_at: chrono::DateTime<chrono::Utc>,
    pub reviewer_note: String,
}

#[derive(Default)]
pub struct ReviewStoreInner {
    proposals: BTreeMap<Uuid, ReviewProposal>,
    decisions: Vec<ReviewDecisionRecord>,
}

/// Shared review store. Concurrency control is version-CAS on the proposal
/// row under the mutex; two reviewers at the same version → exactly one win.
#[derive(Clone, Default)]
pub struct ReviewStore {
    inner: Arc<Mutex<ReviewStoreInner>>,
}

impl ReviewStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// Insert a proposal. Duplicate-nagging guard: when a proposal
    /// with the SAME fingerprint is already open, the existing one is
    /// returned unchanged instead of queueing a second entry for the same
    /// meaning. `first_seen_at` is therefore never reset by a re-run.
    pub fn insert(&self, mut p: ReviewProposal) -> ReviewProposal {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = inner
            .proposals
            .values()
            .find(|e| {
                e.project_id == p.project_id
                    && e.fingerprint == p.fingerprint
                    && e.status == ProposalStatus::Open
            })
            .cloned()
        {
            return existing;
        }
        p.proposal_version = 1;
        inner.proposals.insert(p.id, p.clone());
        p
    }

    /// Load a proposal read back from the ledger into the process cache.
    /// Unlike `insert` this does NOT apply the fingerprint dedupe rule: the
    /// row already exists, and re-deriving its identity would be a second
    /// opinion about something already decided.
    ///
    /// The ledger is canonical, so a stored row REPLACES the cached copy
    /// unless the cache is already ahead of it (a decision this process made
    /// whose write is still in flight). Before the worker could change a
    /// proposal from outside this process (a conflict found later, a
    /// proposal closed by a decision on another), keeping the first copy
    /// forever was harmless; now it would show a stale version nobody can
    /// decide.
    pub fn hydrate(&self, p: ReviewProposal) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        match inner.proposals.get(&p.id) {
            Some(cached) if cached.proposal_version > p.proposal_version => {}
            _ => {
                inner.proposals.insert(p.id, p);
            }
        }
    }

    /// Open proposals that name this one as the pending statement they
    /// conflict with. While any exists, this one is contested.
    pub fn contested_by(&self, id: Uuid) -> Vec<Uuid> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        contested_in(&inner.proposals, id)
    }

    pub fn get(&self, id: Uuid) -> Option<ReviewProposal> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .proposals
            .get(&id)
            .cloned()
    }

    pub fn list_by_project(&self, project_id: Uuid) -> Vec<ReviewProposal> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner
            .proposals
            .values()
            .filter(|p| p.project_id == project_id)
            .cloned()
            .collect()
    }

    /// Apply a decision the SQL compare-and-set already won.
    ///
    /// Deliberately does NOT re-check the version: re-checking would be a
    /// second opinion from a cache about something the ledger has already
    /// settled, and the two can disagree when another replica moved first.
    pub fn apply_decision(
        &self,
        id: Uuid,
        new_version: u64,
        decision: &str,
        edited_statement: Option<&str>,
    ) -> Option<ReviewProposal> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let p = inner.proposals.get_mut(&id)?;
        if decision == "edit" {
            p.edited_statement = edited_statement.map(str::trim).map(str::to_string);
        }
        p.disposition = Some(decision.to_string());
        p.status = ProposalStatus::Resolved;
        p.proposal_version = new_version;
        Some(p.clone())
    }

    /// Resolve one proposal under optimistic concurrency. Returns
    /// Err(()) when the version is stale (caller maps to 409).
    pub fn resolve(
        &self,
        id: Uuid,
        expected_version: u64,
        decision: &str,
        edited_statement: Option<&str>,
        reviewer_note: &str,
        actor_id: &str,
    ) -> Result<ReviewProposal, ResolveError> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let Some(p) = inner.proposals.get_mut(&id) else {
            return Err(ResolveError::NotFound);
        };
        if p.proposal_version != expected_version {
            return Err(ResolveError::StaleVersion {
                expected: expected_version,
                actual: p.proposal_version,
            });
        }
        if p.status != ProposalStatus::Open {
            return Err(ResolveError::AlreadyResolved);
        }
        // Edited text is REVALIDATED before recording (acceptance criterion):
        // must be non-empty after trim and bounded.
        if decision == "edit" {
            let Some(text) = edited_statement.map(str::trim) else {
                return Err(ResolveError::InvalidEdit);
            };
            if text.is_empty() || text.len() > 8_192 {
                return Err(ResolveError::InvalidEdit);
            }
        }
        let record = {
            let Some(p) = inner.proposals.get_mut(&id) else {
                return Err(ResolveError::NotFound);
            };
            if decision == "edit" {
                p.edited_statement = edited_statement.map(str::trim).map(str::to_string);
            }
            p.disposition = Some(decision.to_string());
            p.status = ProposalStatus::Resolved;
            p.proposal_version += 1;
            p.clone()
        };
        inner.decisions.push(ReviewDecisionRecord {
            proposal_id: id,
            proposal_version: expected_version,
            decision: decision.to_string(),
            actor_id: actor_id.to_string(),
            decided_at: chrono::Utc::now(),
            reviewer_note: reviewer_note.to_string(),
        });
        Ok(record)
    }

    /// Batch approve: refuses the WHOLE batch if any item is unresolved-
    /// conflict or stale. Returns the approved proposal ids.
    pub fn batch_approve(
        &self,
        items: &[(Uuid, u64)],
        actor_id: &str,
    ) -> Result<Vec<Uuid>, BatchError> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        // Pre-flight under one lock: atomic refusal, nothing half-approved.
        for (id, version) in items {
            let Some(p) = inner.proposals.get(id) else {
                return Err(BatchError::NotFound(*id));
            };
            if p.proposal_version != *version {
                return Err(BatchError::StaleVersion {
                    id: *id,
                    expected: *version,
                    actual: p.proposal_version,
                });
            }
            if p.status != ProposalStatus::Open {
                return Err(BatchError::NotOpen(*id));
            }
            // A bulk approval NEVER includes concealed conflicts: not a
            // proposal that disagrees with something recorded, and not one
            // that another open proposal disagrees with.
            if is_conflict(p) || !contested_in(&inner.proposals, *id).is_empty() {
                return Err(BatchError::UnresolvedConflict(*id));
            }
        }
        let mut approved = Vec::new();
        for (id, _) in items {
            let (record, id) = {
                let Some(p) = inner.proposals.get_mut(id) else {
                    return Err(BatchError::NotFound(*id));
                };
                p.status = ProposalStatus::Approved;
                p.disposition = Some("approve".into());
                p.proposal_version += 1;
                (
                    ReviewDecisionRecord {
                        proposal_id: p.id,
                        proposal_version: p.proposal_version - 1,
                        decision: "approve".into(),
                        actor_id: actor_id.to_string(),
                        decided_at: chrono::Utc::now(),
                        reviewer_note: String::new(),
                    },
                    p.id,
                )
            };
            inner.decisions.push(record);
            approved.push(id);
        }
        Ok(approved)
    }
}

#[derive(Debug)]
pub enum ResolveError {
    NotFound,
    StaleVersion { expected: u64, actual: u64 },
    AlreadyResolved,
    InvalidEdit,
}

#[derive(Debug)]
pub enum BatchError {
    NotFound(Uuid),
    StaleVersion {
        id: Uuid,
        expected: u64,
        actual: u64,
    },
    NotOpen(Uuid),
    UnresolvedConflict(Uuid),
}

// ---------------------------------------------------------------------------
// Knowledge Delta grouping (deterministic; counts derived from records)
// ---------------------------------------------------------------------------

/// Labels meaning "these two cannot simply both be recorded as current":
/// the reviewer has to say which is correct.
const CONFLICT_LABELS: &[&str] = &[
    "contradiction",
    "intent_code_drift",
    "possible_supersession",
    "superseded",
    "scoped_variation",
    "historical_transition",
    "stale_documentation",
];

/// Labels that add nothing to disagree with.
const COMPATIBLE_LABELS: &[&str] = &[
    "new",
    "duplicate",
    "corroboration",
    "elaboration",
    // Holds beside a recorded statement, each in its own scope (the model's
    // `scoped_variation`).
    "scoped_compatible",
];

/// Decisions that publish the candidate as current WITHOUT saying what
/// happens to the statement it conflicts with. Refused for a conflict:
/// accepting them left two contradicting claims current.
const PLAIN_APPROVALS: &[&str] = &["approve", "approve_new", "merge"];

/// Does this proposal need the reviewer to say which statement is correct?
pub fn is_conflict(p: &ReviewProposal) -> bool {
    let rel = p.relationship.as_str();
    CONFLICT_LABELS.contains(&rel)
        || (!COMPATIBLE_LABELS.contains(&rel)
            && (p.neighbor.is_present() || p.neighbor_proposal_id.is_some()))
}

fn contested_in(proposals: &BTreeMap<Uuid, ReviewProposal>, id: Uuid) -> Vec<Uuid> {
    proposals
        .values()
        .filter(|q| {
            q.id != id && q.status == ProposalStatus::Open && q.neighbor_proposal_id == Some(id)
        })
        .map(|q| q.id)
        .collect()
}

/// The decisions a reviewer may take on this proposal now. Derived from the
/// record, so the UI never offers a button the server would refuse.
pub fn allowed_actions(p: &ReviewProposal, contested: bool) -> Vec<&'static str> {
    if p.status != ProposalStatus::Open {
        return vec![];
    }
    let mut out = if is_conflict(p) {
        vec![
            "keep_current",
            "supersede",
            "approve_historical",
            "scope_both",
            "edit",
            "reject",
            "defer",
        ]
    } else {
        vec![
            "approve_new",
            "approve_historical",
            "edit",
            "reject",
            "defer",
        ]
    };
    // A contested statement waits for the proposal that disputes it: only
    // decisions that publish nothing are open to it meanwhile.
    if contested {
        out.retain(|d| publication_for(d).is_none());
    }
    out
}

/// Meaning labels for the Knowledge Delta. Grouping is
/// derived from the recorded relationship + status, never model prose.
fn meaning_for(p: &ReviewProposal) -> &'static str {
    match p.relationship.as_str() {
        "contradiction" | "intent_code_drift" => "conflict",
        "possible_supersession" | "superseded" | "stale_documentation" => "change",
        "scoped_variation" => "scoped_change",
        "historical_transition" => "history",
        "duplicate" | "corroboration" | "elaboration" | "new" | "scoped_compatible" => "addition",
        _ => "other",
    }
}

/// Canonical key for one side of a comparison. Structural fields only: the
/// free-text `statement` is excluded so a reworded-but-identical claim does
/// not read as a new meaning and re-nag the reviewer.
pub(crate) fn side_key(side: &ClaimSide) -> String {
    format!(
        "{}|{}|{}",
        side.subject.trim(),
        side.predicate.trim(),
        side.object_value
    )
}

fn risk_for(p: &ReviewProposal) -> &'static str {
    match p.relationship.as_str() {
        "contradiction" | "intent_code_drift" => "high",
        "scoped_variation" | "superseded" | "possible_supersession" => "medium",
        _ => "low",
    }
}

// ---------------------------------------------------------------------------
// Durability
// ---------------------------------------------------------------------------
//
// The SQL ledger is canonical. The in-process store stays the concurrency
// arbiter (version CAS, atomic batch refusal) because local mode runs one
// service against its own database; every accepted change is written through
// to SQL in the same request, and a write failure is a 500 rather than a
// decision the API claims but did not record.

fn status_str(s: ProposalStatus) -> &'static str {
    match s {
        ProposalStatus::Open => "open",
        ProposalStatus::Resolved => "resolved",
        ProposalStatus::Approved => "approved",
    }
}

fn persistence_error(e: impl std::fmt::Display) -> (StatusCode, Json<serde_json::Value>) {
    crate::caller::internal_error("review_persistence_failed", e)
}

/// Write a proposal row (insert or update in place). `payload` carries the
/// reviewable body; the first-class columns stay queryable.
pub(crate) async fn persist_proposal(
    pool: &sqlx::PgPool,
    tenant: Uuid,
    owner: Uuid,
    p: &ReviewProposal,
) -> Result<(), sqlx::Error> {
    let payload = serde_json::to_value(p).unwrap_or(serde_json::Value::Null);
    sqlx::query(
        r#"
        INSERT INTO proposals (tenant_id, project_id, id, proposal_version, title,
                               description, status, owner_id, payload, created_at, updated_at)
        VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,NOW(),NOW())
        ON CONFLICT (tenant_id, project_id, id) DO UPDATE
           SET proposal_version = EXCLUDED.proposal_version,
               status = EXCLUDED.status,
               payload = EXCLUDED.payload,
               updated_at = NOW()
        "#,
    )
    .bind(tenant)
    .bind(p.project_id)
    .bind(p.id)
    .bind(p.proposal_version as i32)
    .bind(&p.title)
    .bind(&p.relationship)
    .bind(status_str(p.status))
    .bind(owner)
    .bind(payload)
    .execute(pool)
    .await?;
    Ok(())
}

/// Record one decision and the proposal transition it caused, atomically.
/// `acted_version` is the version the reviewer actually saw.
pub(crate) async fn persist_decision(
    pool: &sqlx::PgPool,
    tenant: Uuid,
    actor: Uuid,
    p: &ReviewProposal,
    decision: &str,
    acted_version: u64,
    note: &str,
) -> Result<(), sqlx::Error> {
    let payload = serde_json::to_value(p).unwrap_or(serde_json::Value::Null);
    let mut tx = pool.begin().await?;
    sqlx::query(
        r#"
        INSERT INTO review_decisions (tenant_id, project_id, proposal_id, id,
                                      proposal_version, actor_id, action, rationale, decided_at)
        VALUES ($1,$2,$3,$4,$5,$6,$7,$8,NOW())
        "#,
    )
    .bind(tenant)
    .bind(p.project_id)
    .bind(p.id)
    .bind(Uuid::new_v4())
    .bind(acted_version as i32)
    .bind(actor)
    .bind(decision)
    .bind(note)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "UPDATE proposals SET status = $4, proposal_version = $5, payload = $6, updated_at = NOW()
          WHERE tenant_id = $1 AND project_id = $2 AND id = $3",
    )
    .bind(tenant)
    .bind(p.project_id)
    .bind(p.id)
    .bind(status_str(p.status))
    .bind(p.proposal_version as i32)
    .bind(payload)
    .execute(&mut *tx)
    .await?;
    // The decision and what it publishes commit together: a decision the
    // ledger recorded but whose claim never appeared would be an approval
    // with no effect, and a claim with no decision would be publication
    // without approval.
    publish_decision(&mut tx, tenant, actor, p, decision).await?;
    settle_related(&mut tx, tenant, actor, p, decision).await?;
    tx.commit().await?;
    Ok(())
}

/// Does this decision retire the statement the proposal conflicts with?
fn replaces_neighbor(p: &ReviewProposal, decision: &str) -> bool {
    decision == "supersede" || decision == "settled_new" || (decision == "edit" && is_conflict(p))
}

/// What a decision settles beyond its own proposal, in the same transaction.
///
/// * The decided proposal stops being routed for notification.
/// * "This one is correct" over a PENDING statement closes that statement's
///   proposal: the reviewer has just answered its question too.
/// * A statement that was not accepted no longer disputes anything, so
///   proposals that conflicted only with it are reviewed on their own.
async fn settle_related(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    tenant: Uuid,
    actor: Uuid,
    p: &ReviewProposal,
    decision: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "DELETE FROM review_routing WHERE tenant_id = $1 AND project_id = $2 AND proposal_id = $3",
    )
    .bind(tenant)
    .bind(p.project_id)
    .bind(p.id)
    .execute(&mut **tx)
    .await?;
    if replaces_neighbor(p, decision) {
        if let Some(other) = p.neighbor_proposal_id {
            let closed: Option<i32> = sqlx::query_scalar(
                r#"
                UPDATE proposals
                   SET status = 'resolved',
                       proposal_version = proposal_version + 1,
                       payload = jsonb_set(jsonb_set(jsonb_set(payload,
                                   '{status}', '"resolved"'),
                                   '{disposition}', '"reject"'),
                                   '{proposal_version}', to_jsonb(proposal_version + 1)),
                       updated_at = NOW()
                 WHERE tenant_id = $1 AND project_id = $2 AND id = $3 AND status = 'open'
             RETURNING proposal_version
                "#,
            )
            .bind(tenant)
            .bind(p.project_id)
            .bind(other)
            .fetch_optional(&mut **tx)
            .await?;
            if let Some(new_version) = closed {
                sqlx::query(
                    r#"
                    INSERT INTO review_decisions (tenant_id, project_id, proposal_id, id,
                                                  proposal_version, actor_id, action, rationale,
                                                  decided_at)
                    VALUES ($1,$2,$3,$4,$5,$6,'reject',$7,NOW())
                    "#,
                )
                .bind(tenant)
                .bind(p.project_id)
                .bind(other)
                .bind(Uuid::new_v4())
                .bind(new_version - 1)
                .bind(actor)
                .bind(format!(
                    "superseded by the reviewer's decision on proposal {}",
                    p.id
                ))
                .execute(&mut **tx)
                .await?;
                sqlx::query(
                    "DELETE FROM review_routing
                      WHERE tenant_id = $1 AND project_id = $2 AND proposal_id = $3",
                )
                .bind(tenant)
                .bind(p.project_id)
                .bind(other)
                .execute(&mut **tx)
                .await?;
                release_dependents(tx, tenant, p.project_id, other, Some(p.id)).await?;
            }
        }
    }
    if publication_for(decision).is_none() && decision != "defer" {
        release_dependents(tx, tenant, p.project_id, p.id, None).await?;
    }
    Ok(())
}

/// Open proposals whose only dispute was with `gone`, which was not
/// accepted: they become ordinary new statements again.
async fn release_dependents(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    tenant: Uuid,
    project: Uuid,
    gone: Uuid,
    except: Option<Uuid>,
) -> Result<(), sqlx::Error> {
    let rows: Vec<(serde_json::Value,)> = sqlx::query_as(
        "SELECT payload FROM proposals
          WHERE tenant_id = $1 AND project_id = $2 AND status = 'open'
            AND payload->>'neighbor_proposal_id' = $3",
    )
    .bind(tenant)
    .bind(project)
    .bind(gone.to_string())
    .fetch_all(&mut **tx)
    .await?;
    for (payload,) in rows {
        let Ok(mut q) = serde_json::from_value::<ReviewProposal>(payload) else {
            continue;
        };
        if Some(q.id) == except {
            continue;
        }
        q.relationship = "new".into();
        q.neighbor = ClaimSide::none();
        q.neighbor_proposal_id = None;
        q.missing_information.push(
            "The statement this one conflicted with was not accepted; review it on its own.".into(),
        );
        q.proposal_version += 1;
        sqlx::query(
            "UPDATE proposals SET proposal_version = $4, description = 'new', payload = $5,
                                  updated_at = NOW()
              WHERE tenant_id = $1 AND project_id = $2 AND id = $3 AND status = 'open'",
        )
        .bind(tenant)
        .bind(project)
        .bind(q.id)
        .bind(q.proposal_version as i32)
        .bind(serde_json::to_value(&q).unwrap_or(serde_json::Value::Null))
        .execute(&mut **tx)
        .await?;
    }
    Ok(())
}

/// What a decision publishes into the delivery ledger.
///
/// Until this existed, NOTHING wrote `claims`/`claim_history` in production:
/// a reviewer could approve a proposal and Ask would still abstain, because
/// the approval was recorded and never published. A human decision reaches
/// this function, or — for a statement that conflicts with nothing — the
/// end of a proposal pass (`auto_approve`); the
/// extraction step itself creates proposals, never claims.
fn publication_for(decision: &str) -> Option<&'static str> {
    match decision {
        // The candidate becomes current memory.
        "approve" | "approve_new" | "supersede" | "scope_both" | "merge" | "edit" => {
            Some("current")
        }
        // Conflicts with nothing: published by the pass, shown once to the
        // owner.
        "auto_approve" => Some("current"),
        // A newer source answered a conflict nobody had: shown once, and
        // the owner can reopen it.
        "settled_new" | "settled_both" => Some("current"),
        // True, but no longer in force.
        "approve_historical" => Some("historical"),
        // Nothing new is published: the existing claim stands, or the
        // candidate is refused or parked.
        _ => None,
    }
}

/// Tie quotes to a claim, each to the exact revision it came from. A
/// reference that no longer resolves in this project is not linked — a
/// citation must point at something real. Returns the revisions linked.
pub(crate) async fn link_evidence(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    tenant: Uuid,
    project: Uuid,
    claim_id: Uuid,
    evidence: &[EvidenceRef],
) -> Result<Vec<String>, sqlx::Error> {
    use sqlx::Row;
    let mut linked: Vec<String> = Vec::new();
    for ev in evidence {
        let Ok(revision) = Uuid::parse_str(&ev.revision_id) else {
            continue;
        };
        let source: Option<Uuid> = sqlx::query(
            "SELECT source_id FROM source_revisions
              WHERE tenant_id = $1 AND project_id = $2 AND id = $3",
        )
        .bind(tenant)
        .bind(project)
        .bind(revision)
        .fetch_optional(&mut **tx)
        .await?
        .map(|r| r.get("source_id"));
        let Some(source) = source else { continue };
        let exists: Option<Uuid> = sqlx::query_scalar(
            "SELECT id FROM evidence_links
              WHERE tenant_id=$1 AND project_id=$2 AND claim_id=$3 AND revision_id=$4 AND quote=$5
              LIMIT 1",
        )
        .bind(tenant)
        .bind(project)
        .bind(claim_id)
        .bind(revision)
        .bind(&ev.quote)
        .fetch_optional(&mut **tx)
        .await?;
        if exists.is_none() {
            sqlx::query(
                r#"
                INSERT INTO evidence_links (tenant_id, project_id, claim_id, source_id,
                                            revision_id, id, locator, quote, support_relation,
                                            created_at)
                VALUES ($1,$2,$3,$4,$5,$6,$7,$8,'supports',NOW())
                "#,
            )
            .bind(tenant)
            .bind(project)
            .bind(claim_id)
            .bind(source)
            .bind(revision)
            .bind(Uuid::new_v4())
            .bind(&ev.locator)
            .bind(&ev.quote)
            .execute(&mut **tx)
            .await?;
        }
        linked.push(revision.to_string());
    }
    Ok(linked)
}

async fn publish_decision(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    tenant: Uuid,
    actor: Uuid,
    p: &ReviewProposal,
    decision: &str,
) -> Result<(), sqlx::Error> {
    let Some(lifecycle) = publication_for(decision) else {
        return Ok(());
    };
    let side = &p.candidate;
    // A proposal publishes at most one claim, so the proposal id IS the
    // claim id: replaying the same decision is a no-op, not a duplicate.
    let claim_id = p.id;
    let statement = p
        .edited_statement
        .clone()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| side.statement.clone());
    // An owner-written statement is the value: what they said, not the
    // proposal's value it replaced.
    let owner_wrote = decision == "edit" && statement != side.statement;
    let object_text = match &side.object_value {
        _ if owner_wrote => statement.clone(),
        serde_json::Value::String(v) => v.clone(),
        serde_json::Value::Null => statement.clone(),
        other => other.to_string(),
    };
    let subject = if side.subject.trim().is_empty() {
        "project".to_string()
    } else {
        side.subject.clone()
    };
    let predicate = if side.predicate.trim().is_empty() {
        "states".to_string()
    } else {
        side.predicate.clone()
    };

    sqlx::query(
        r#"
        INSERT INTO claims (tenant_id, project_id, id, claim_version, subject, predicate,
                            object_value, kind, modality, scope, status, recorded_at,
                            created_at, updated_at)
        VALUES ($1,$2,$3,1,$4,$5,$6,$7,$8,'project','approved',NOW(),NOW(),NOW())
        ON CONFLICT (tenant_id, project_id, id) DO NOTHING
        "#,
    )
    .bind(tenant)
    .bind(p.project_id)
    .bind(claim_id)
    .bind(&subject)
    .bind(&predicate)
    .bind(&object_text)
    .bind(&side.kind)
    .bind(&side.modality)
    .execute(&mut **tx)
    .await?;

    // Evidence links: every quote the reviewer saw, tied to the exact
    // revision it came from.
    let linked = link_evidence(tx, tenant, p.project_id, claim_id, &side.evidence).await?;

    sqlx::query(
        r#"
        INSERT INTO claim_history (tenant_id, project_id, claim_id, claim_version, subject,
                                   predicate, object_value, kind, modality, scope,
                                   review_status, lifecycle, dispute, support, known_at,
                                   recorded_by, evidence_revision_ids, statement, created_at)
        VALUES ($1,$2,$3,1,$4,$5,$6,$7,$8,'project','approved',$9,'clear',$10,NOW(),$11,$12,$13,NOW())
        ON CONFLICT (tenant_id, project_id, claim_id, claim_version) DO NOTHING
        "#,
    )
    .bind(tenant)
    .bind(p.project_id)
    .bind(claim_id)
    .bind(&subject)
    .bind(&predicate)
    .bind(&object_text)
    .bind(&side.kind)
    .bind(&side.modality)
    .bind(lifecycle)
    // Unknown stays unknown: a claim whose evidence no longer resolves is
    // published as `unavailable`, not as if it were still supported.
    .bind(if linked.is_empty() { "unavailable" } else { "supported" })
    .bind(actor)
    .bind(serde_json::json!(linked))
    .bind(&statement)
    .execute(&mut **tx)
    .await?;

    // Supersession retires the claim it replaces with a NEW history version.
    // History is appended, never rewritten: the old version stays readable
    // for "what did we believe then?".
    if replaces_neighbor(p, decision) {
        if let Some(old) = p.neighbor.claim_id {
            sqlx::query(
                r#"
                INSERT INTO claim_history (tenant_id, project_id, claim_id, claim_version,
                                           subject, predicate, object_value, kind, modality,
                                           scope, review_status, lifecycle, dispute, support,
                                           effective_from, effective_to, known_at, recorded_by,
                                           evidence_revision_ids, statement, created_at)
                SELECT tenant_id, project_id, claim_id, claim_version + 1,
                       subject, predicate, object_value, kind, modality,
                       scope, review_status, 'superseded', dispute, support,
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
            .bind(p.project_id)
            .bind(old)
            .bind(actor)
            .execute(&mut **tx)
            .await?;
        }
    }
    Ok(())
}

/// Outcome of the SQL compare-and-set that claims the right to decide.
#[derive(Debug, PartialEq, Eq)]
pub enum CasOutcome {
    /// This caller won; the proposal is now at this version.
    Won {
        new_version: u64,
    },
    /// Someone else decided first, or the caller was looking at an old view.
    Stale {
        actual: u64,
    },
    AlreadyResolved,
    NotFound,
}

/// Claim the right to decide one proposal, in SQL.
///
/// This was once a compare-and-set under a process mutex, which is
/// exactly right for one local service and useless for two API replicas:
/// both would hold their own mutex, both would see version 1, and both would
/// record a decision. The ledger is the only thing both replicas share, so
/// the CAS belongs there — one `UPDATE ... WHERE proposal_version = $expected`
/// and PostgreSQL decides the winner.
///
/// The update also advances the version, so the loser's retry sees the new
/// one rather than a version that no longer exists.
pub async fn claim_proposal_in_sql(
    pool: &sqlx::PgPool,
    tenant: Uuid,
    project: Uuid,
    proposal: Uuid,
    expected_version: u64,
) -> Result<CasOutcome, sqlx::Error> {
    let won: Option<i32> = sqlx::query_scalar(
        "UPDATE proposals
            SET proposal_version = proposal_version + 1, status = 'resolved', updated_at = NOW()
          WHERE tenant_id = $1 AND project_id = $2 AND id = $3
            AND proposal_version = $4 AND status = 'open'
      RETURNING proposal_version",
    )
    .bind(tenant)
    .bind(project)
    .bind(proposal)
    .bind(expected_version as i32)
    .fetch_optional(pool)
    .await?;
    if let Some(v) = won {
        return Ok(CasOutcome::Won {
            new_version: v as u64,
        });
    }
    // Losing is not one situation but three, and the caller should be told
    // which: a stale view, a decision already made, or nothing there at all.
    let row = sqlx::query(
        "SELECT proposal_version, status FROM proposals
          WHERE tenant_id = $1 AND project_id = $2 AND id = $3",
    )
    .bind(tenant)
    .bind(project)
    .bind(proposal)
    .fetch_optional(pool)
    .await?;
    Ok(match row {
        None => CasOutcome::NotFound,
        Some(r) => {
            use sqlx::Row;
            let actual: i32 = r.get("proposal_version");
            let status: String = r.get("status");
            if status != "open" {
                CasOutcome::AlreadyResolved
            } else {
                CasOutcome::Stale {
                    actual: actual as u64,
                }
            }
        }
    })
}

/// Load this project's stored proposals into the process cache. Called before
/// reading or deciding, so a restarted service works from the queue it left
/// behind instead of an empty one.
async fn hydrate_project(
    state: &AppState,
    caller: &Caller,
    project_id: Uuid,
) -> Result<(), sqlx::Error> {
    let Some(pool) = state.pg.as_ref() else {
        return Ok(());
    };
    let rows: Vec<(serde_json::Value,)> = sqlx::query_as(
        "SELECT payload FROM proposals
          WHERE tenant_id = $1 AND project_id = $2 AND payload IS NOT NULL",
    )
    .bind(*caller.context.tenant_id.as_uuid())
    .bind(project_id)
    .fetch_all(pool)
    .await?;
    for (payload,) in rows {
        // A payload we cannot read is a load ERROR, not a proposal to drop
        // quietly: the reviewer would otherwise never learn it existed.
        match serde_json::from_value::<ReviewProposal>(payload) {
            Ok(p) => state.reviews.hydrate(p),
            Err(e) => {
                return Err(sqlx::Error::Decode(Box::new(std::io::Error::other(
                    format!("stored proposal payload is unreadable: {e}"),
                ))))
            }
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Routes
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
pub struct CreateProposalRequest {
    pub project_id: Uuid,
    pub title: String,
    #[serde(default)]
    pub description: String,
    pub relationship: String,
    pub candidate: ClaimSide,
    pub neighbor: ClaimSide,
    #[serde(default)]
    pub missing_information: Vec<String>,
}

pub async fn create_proposal(
    State(state): State<AppState>,
    caller: Caller,
    Json(req): Json<CreateProposalRequest>,
) -> Result<impl IntoResponse, (StatusCode, Json<serde_json::Value>)> {
    state
        .authorize(
            &caller,
            Some(korestra_domain::ProjectId::from_uuid(req.project_id)),
            korestra_domain::authz::Action::ProposeClaim,
        )
        .await?;
    // The project must exist AND belong to the request context tenant
    // (authorization before exposure).
    let project_ok = state
        .projects
        .get_project(
            caller.context.tenant_id,
            korestra_domain::ProjectId::from_uuid(req.project_id),
        )
        .await
        .ok()
        .flatten()
        .is_some();
    if !project_ok {
        return Err((
            StatusCode::NOT_FOUND,
            Json(json!({"error": "project_not_found"})),
        ));
    }
    // Stable identity of the MEANING, using the same canonical fingerprint
    // the durable router uses, so the in-memory and SQL paths agree.
    let fingerprint = korestra_storage::ReviewRouter::fingerprint(
        &req.relationship,
        &side_key(&req.candidate),
        &side_key(&req.neighbor),
    );
    let proposal = ReviewProposal {
        id: Uuid::new_v4(),
        project_id: req.project_id,
        title: req.title,
        relationship: req.relationship,
        candidate: req.candidate,
        neighbor: req.neighbor,
        neighbor_proposal_id: None,
        missing_information: req.missing_information,
        status: ProposalStatus::Open,
        proposal_version: 1,
        disposition: None,
        edited_statement: None,
        fingerprint,
        assignee: None,
        first_seen_at: chrono::Utc::now(),
        notify_count: 0,
        settled_by: None,
        left_open_at: None,
        reopened_at: None,
        beside: None,
    };
    // Hydrate first so the fingerprint dedupe rule sees proposals recorded
    // before this process started: a restart must not re-queue work that is
    // already waiting.
    if let Some(pool) = state.pg.as_ref() {
        hydrate_project(&state, &caller, req.project_id)
            .await
            .map_err(persistence_error)?;
        let created = state.reviews.insert(proposal);
        persist_proposal(
            pool,
            *caller.context.tenant_id.as_uuid(),
            *caller.context.principal_id.as_uuid(),
            &created,
        )
        .await
        .map_err(persistence_error)?;
        return Ok((
            StatusCode::CREATED,
            Json(json!({
                "id": created.id,
                "project_id": created.project_id,
                "proposal_version": created.proposal_version,
                "status": created.status,
            })),
        ));
    }
    let created = state.reviews.insert(proposal);
    Ok((
        StatusCode::CREATED,
        Json(json!({
            "id": created.id,
            "project_id": created.project_id,
            "proposal_version": created.proposal_version,
            "status": created.status,
        })),
    ))
}

pub async fn get_delta(
    State(state): State<AppState>,
    caller: Caller,
    axum::extract::Path(project_id): axum::extract::Path<Uuid>,
) -> Result<impl IntoResponse, (StatusCode, Json<serde_json::Value>)> {
    state
        .authorize(
            &caller,
            Some(korestra_domain::ProjectId::from_uuid(project_id)),
            korestra_domain::authz::Action::ReadContent,
        )
        .await?;
    hydrate_project(&state, &caller, project_id)
        .await
        .map_err(persistence_error)?;
    let proposals = state.reviews.list_by_project(project_id);
    let open_ids: BTreeMap<Uuid, Vec<Uuid>> = proposals
        .iter()
        .filter(|q| q.status == ProposalStatus::Open)
        .filter_map(|q| q.neighbor_proposal_id.map(|n| (n, q.id)))
        .fold(BTreeMap::new(), |mut m, (n, q)| {
            m.entry(n).or_insert_with(Vec::new).push(q);
            m
        });
    // Group by meaning; counts derived from records. Private-conflict
    // counts never leak to unauthorized audiences — in local mode the
    // session IS the authorized reviewer; with sign-in the roles filter.
    let mut groups: BTreeMap<&str, Vec<serde_json::Value>> = BTreeMap::new();
    for p in &proposals {
        let contested_by = open_ids.get(&p.id).cloned().unwrap_or_default();
        let contested = !contested_by.is_empty();
        groups.entry(meaning_for(p)).or_default().push(json!({
            "id": p.id,
            "title": p.title,
            "status": p.status,
            "proposal_version": p.proposal_version,
            "relationship": p.relationship,
            "risk": risk_for(p),
            "conflict": is_conflict(p),
            // Server-derived, so the UI never offers what would be refused.
            "actions": allowed_actions(p, contested),
            "batchable": p.status == ProposalStatus::Open && !is_conflict(p) && !contested,
            "contested_by": contested_by,
            "neighbor_proposal_id": p.neighbor_proposal_id,
            "candidate": p.candidate,
            "neighbor": p.neighbor,
            "missing_information": p.missing_information,
            "disposition": p.disposition,
            "edited_statement": p.edited_statement,
            // Routing/aging metadata. Content-free by construction: ids,
            // counts and times only, so the same shape is safe to hand to a
            // notification surface.
            "routing": {
                "fingerprint": p.fingerprint,
                "assignee": p.assignee,
                "first_seen_at": p.first_seen_at,
                "age_hours": (chrono::Utc::now() - p.first_seen_at).num_hours(),
                "notify_count": p.notify_count,
            },
        }));
    }
    let groups: Vec<serde_json::Value> = groups
        .into_iter()
        .map(|(meaning, items)| {
            json!({
                "meaning": meaning,
                "count": items.len(),
                "items": items,
            })
        })
        .collect();
    Ok((StatusCode::OK, Json(json!({ "groups": groups }))))
}

#[derive(Deserialize)]
pub struct ResolveRequest {
    pub proposal_version: u64,
    pub decision: String,
    #[serde(default)]
    pub edited_statement: Option<String>,
    #[serde(default)]
    pub reviewer_note: String,
}

const DECISIONS: &[&str] = &[
    "keep_current",
    "approve_new",
    "approve_historical",
    "supersede",
    "scope_both",
    "merge",
    "edit",
    "reject",
    "defer",
];

pub async fn resolve_proposal(
    State(state): State<AppState>,
    caller: Caller,
    axum::extract::Path((project_id, proposal_id)): axum::extract::Path<(Uuid, Uuid)>,
    Json(req): Json<ResolveRequest>,
) -> Result<impl IntoResponse, (StatusCode, Json<serde_json::Value>)> {
    state
        .authorize(
            &caller,
            Some(korestra_domain::ProjectId::from_uuid(project_id)),
            korestra_domain::authz::Action::ReviewDecide,
        )
        .await?;
    if !DECISIONS.contains(&req.decision.as_str()) {
        return Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({"error": "invalid_decision"})),
        ));
    }
    // Local mode: the implicit principal is the authorized reviewer; the
    // exact actor id is recorded on every decision (acceptance: authorized
    // reviewer + exact versions required).
    let actor = caller.context.principal_id.to_string();
    hydrate_project(&state, &caller, project_id)
        .await
        .map_err(persistence_error)?;

    // "Which is correct?" must be answered, not skipped: a plain approval of
    // a conflict would leave both statements current.
    if let Some(p) = state.reviews.get(proposal_id) {
        if p.status == ProposalStatus::Open {
            if is_conflict(&p) && PLAIN_APPROVALS.contains(&req.decision.as_str()) {
                return Err((
                    StatusCode::UNPROCESSABLE_ENTITY,
                    Json(json!({
                        "error": "conflict_needs_explicit_resolution",
                        "allowed": allowed_actions(&p, false),
                    })),
                ));
            }
            let contested = state.reviews.contested_by(proposal_id);
            if !contested.is_empty() && publication_for(&req.decision).is_some() {
                return Err((
                    StatusCode::CONFLICT,
                    Json(json!({"error": "contested_by_open_proposal", "by": contested})),
                ));
            }
        }
    }

    // With a ledger configured, the ledger decides the race. Edited text is
    // revalidated BEFORE the claim, so a rejected edit does not consume the
    // version and leave the proposal unresolvable.
    if let Some(pool) = state.pg.as_ref() {
        if req.decision == "edit" {
            let ok = req
                .edited_statement
                .as_deref()
                .map(str::trim)
                .is_some_and(|t| !t.is_empty() && t.len() <= 8_192);
            if !ok {
                return Err((
                    StatusCode::UNPROCESSABLE_ENTITY,
                    Json(json!({"error": "invalid_edit"})),
                ));
            }
        }
        let outcome = claim_proposal_in_sql(
            pool,
            *caller.context.tenant_id.as_uuid(),
            project_id,
            proposal_id,
            req.proposal_version,
        )
        .await
        .map_err(persistence_error)?;
        let new_version = match outcome {
            CasOutcome::Won { new_version } => new_version,
            CasOutcome::Stale { actual } => {
                return Err((
                    StatusCode::CONFLICT,
                    Json(json!({
                        "error": "stale_version",
                        "expected": req.proposal_version,
                        "actual": actual
                    })),
                ))
            }
            CasOutcome::AlreadyResolved => {
                return Err((
                    StatusCode::CONFLICT,
                    Json(json!({"error": "already_resolved"})),
                ))
            }
            CasOutcome::NotFound => {
                return Err((
                    StatusCode::NOT_FOUND,
                    Json(json!({"error": "proposal_not_found"})),
                ))
            }
        };
        let Some(p) = state.reviews.apply_decision(
            proposal_id,
            new_version,
            &req.decision,
            req.edited_statement.as_deref(),
        ) else {
            return Err((
                StatusCode::NOT_FOUND,
                Json(json!({"error": "proposal_not_found"})),
            ));
        };
        persist_decision(
            pool,
            *caller.context.tenant_id.as_uuid(),
            *caller.context.principal_id.as_uuid(),
            &p,
            &req.decision,
            req.proposal_version,
            &req.reviewer_note,
        )
        .await
        .map_err(persistence_error)?;
        return Ok((
            StatusCode::OK,
            Json(json!({
                "status": "resolved",
                "recorded": {
                    "statement": p.edited_statement.clone().unwrap_or_else(|| p.candidate.statement.clone()),
                    "authorship": if p.edited_statement.is_some() { "reviewer_edit" } else { "source" },
                    "proposal_version": p.proposal_version,
                    "decision": req.decision,
                }
            })),
        ));
    }

    // No ledger (offline/dev): the process mutex is the only thing there is,
    // and it is honest about being one process.
    match state.reviews.resolve(
        proposal_id,
        req.proposal_version,
        &req.decision,
        req.edited_statement.as_deref(),
        &req.reviewer_note,
        &actor,
    ) {
        Ok(p) => {
            if let Some(pool) = state.pg.as_ref() {
                persist_decision(
                    pool,
                    *caller.context.tenant_id.as_uuid(),
                    *caller.context.principal_id.as_uuid(),
                    &p,
                    &req.decision,
                    req.proposal_version,
                    &req.reviewer_note,
                )
                .await
                .map_err(persistence_error)?;
            }
            Ok((
                StatusCode::OK,
                Json(json!({
                    "status": "resolved",
                    "recorded": {
                        "statement": p.edited_statement.clone().unwrap_or_else(|| p.candidate.statement.clone()),
                        "authorship": if p.edited_statement.is_some() { "reviewer_edit" } else { "source" },
                        "proposal_version": p.proposal_version,
                        "decision": req.decision,
                    }
                })),
            ))
        }
        Err(ResolveError::StaleVersion { expected, actual }) => Err((
            StatusCode::CONFLICT,
            Json(json!({"error": "stale_version", "expected": expected, "actual": actual})),
        )),
        Err(ResolveError::InvalidEdit) => Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({"error": "invalid_edit"})),
        )),
        Err(ResolveError::AlreadyResolved) => Err((
            StatusCode::CONFLICT,
            Json(json!({"error": "already_resolved"})),
        )),
        Err(ResolveError::NotFound) => Err((
            StatusCode::NOT_FOUND,
            Json(json!({"error": "proposal_not_found"})),
        )),
    }
}

#[derive(Deserialize)]
pub struct BatchRequest {
    pub decision: String,
    pub items: Vec<BatchItem>,
}

#[derive(Deserialize)]
pub struct BatchItem {
    pub proposal_id: Uuid,
    pub proposal_version: u64,
}

pub async fn batch_review(
    State(state): State<AppState>,
    caller: Caller,
    axum::extract::Path(project_id): axum::extract::Path<Uuid>,
    Json(req): Json<BatchRequest>,
) -> Result<impl IntoResponse, (StatusCode, Json<serde_json::Value>)> {
    state
        .authorize(
            &caller,
            Some(korestra_domain::ProjectId::from_uuid(project_id)),
            korestra_domain::authz::Action::ReviewDecide,
        )
        .await?;
    if req.decision != "approve" {
        return Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({"error": "batch_supports_approve_only"})),
        ));
    }
    let actor = caller.context.principal_id.to_string();
    let items: Vec<(Uuid, u64)> = req
        .items
        .iter()
        .map(|i| (i.proposal_id, i.proposal_version))
        .collect();
    hydrate_project(&state, &caller, project_id)
        .await
        .map_err(persistence_error)?;
    match state.reviews.batch_approve(&items, &actor) {
        Ok(approved) => {
            if let Some(pool) = state.pg.as_ref() {
                for (id, acted_version) in &items {
                    let Some(p) = state.reviews.get(*id) else {
                        continue;
                    };
                    persist_decision(
                        pool,
                        *caller.context.tenant_id.as_uuid(),
                        *caller.context.principal_id.as_uuid(),
                        &p,
                        "approve",
                        *acted_version,
                        "",
                    )
                    .await
                    .map_err(persistence_error)?;
                }
            }
            Ok((
                StatusCode::OK,
                Json(json!({
                    "approved": approved,
                })),
            ))
        }
        Err(BatchError::UnresolvedConflict(id)) => Err((
            StatusCode::CONFLICT,
            Json(json!({"error": "unresolved_conflict_in_batch", "proposal_id": id})),
        )),
        Err(BatchError::StaleVersion {
            id,
            expected,
            actual,
        }) => Err((
            StatusCode::CONFLICT,
            Json(
                json!({"error": "stale_version", "proposal_id": id, "expected": expected, "actual": actual}),
            ),
        )),
        Err(BatchError::NotOpen(id)) => Err((
            StatusCode::CONFLICT,
            Json(json!({"error": "not_open", "proposal_id": id})),
        )),
        Err(BatchError::NotFound(id)) => Err((
            StatusCode::NOT_FOUND,
            Json(json!({"error": "proposal_not_found", "proposal_id": id})),
        )),
    }
}
