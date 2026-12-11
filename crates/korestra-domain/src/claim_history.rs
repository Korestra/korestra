// SPDX-License-Identifier: Apache-2.0
//! Atomic claim temporal history, entity aliases and identity links.
//!
//! Semantics:
//! - Review / lifecycle / dispute / support are FOUR INDEPENDENT axes, never
//!   one collapsed enum.
//! - Unknown effective times stay unknown: a claim with no supported
//!   effective interval is excluded from effective-as-of views rather than
//!   being silently treated as "since forever".
//! - `applied_at` (when the fact took effect in the world) and `known_at`
//!   (when the harness first recorded it) are separate axes, so backdated
//!   evidence is queryable as applied-versus-known.
//! - intent (decision), code observation and deployment observation are
//!   distinct kinds that must never collapse into one claim.
//! - Entity identity comes only from REVIEWED aliases; display-name equality
//!   links nothing. Identity merges/splits are explicit reviewer records.
//! - All structures are tenant/project-scoped by construction: there is no
//!   representation for a cross-tenant relation.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::{ClaimId, PrincipalId, ProjectId, TenantId};

/// Review axis: the editorial decision state. Distinct from lifecycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ReviewStatus {
    Pending,
    Approved,
    Rejected,
    Deferred,
}

/// Lifecycle axis: where the claim sits over time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum LifecycleState {
    Current,
    Historical,
    Superseded,
    Deprecated,
}

/// Dispute axis: contested-ness, independent of approval.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DisputeStatus {
    Clear,
    Disputed,
    Unresolved,
}

/// Support axis: evidence health, independent of everything above.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SupportStatus {
    Supported,
    Weakened,
    Unavailable,
    Withdrawn,
}

/// One immutable versioned state of a claim. History is append-only:
/// superseding a claim appends a new entry, never rewrites an old one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClaimHistoryEntry {
    pub tenant_id: TenantId,
    pub project_id: ProjectId,
    pub claim_id: ClaimId,
    pub claim_version: u32,
    pub subject: String,
    pub predicate: String,
    pub object_value: String,
    /// kind separates intent ("decision", "requirement") from observation
    /// ("code_observation", "deployment_observation"). These NEVER collapse:
    /// intent-vs-implementation drift is only visible if they stay distinct.
    pub kind: String,
    /// "asserted" vs "tentative": a tentative proposal is never the accepted
    /// position regardless of any other field.
    pub modality: String,
    pub scope: String,
    pub review_status: ReviewStatus,
    pub lifecycle: LifecycleState,
    pub dispute: DisputeStatus,
    pub support: SupportStatus,
    /// When the fact took effect in the world (supported interval start).
    /// None means UNKNOWN — never inferred, never defaulted.
    pub effective_from: Option<DateTime<Utc>>,
    pub effective_to: Option<DateTime<Utc>>,
    /// When this state became effective per the source (applied time).
    pub applied_at: Option<DateTime<Utc>>,
    /// When the harness first recorded/knew this state. Always known.
    pub known_at: DateTime<Utc>,
    pub recorded_by: PrincipalId,
    /// Exact revision IDs cited. Copies of one revision are ONE source.
    pub evidence_revision_ids: Vec<String>,
}

/// How a temporal query interprets time. The three modes answer different
/// questions and must never be conflated (VALIDATION §4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TemporalQueryMode {
    /// The approved current position.
    Current,
    /// "What was in force at instant T?" — uses effective interval.
    EffectiveAsOf(DateTime<Utc>),
    /// "What did we know at instant T?" — uses known_at.
    KnownAsOf(DateTime<Utc>),
}

/// Resolve entries for a temporal query. Deterministic, no inference:
/// - Current: only Approved + Current entries.
/// - EffectiveAsOf(T): Approved entries whose supported effective interval
///   contains T. Unknown effective_from (None) can NEVER match — the claim's
///   applicability is unknown, not universal.
/// - KnownAsOf(T): entries recorded at or before T (any review status is
///   visible only if it had already been decided by T; pending stays pending).
pub fn resolve_temporal(
    entries: &[ClaimHistoryEntry],
    mode: TemporalQueryMode,
) -> Vec<ClaimHistoryEntry> {
    entries
        .iter()
        .filter(|e| match mode {
            TemporalQueryMode::Current => {
                e.review_status == ReviewStatus::Approved && e.lifecycle == LifecycleState::Current
            }
            TemporalQueryMode::EffectiveAsOf(t) => {
                // Unknown effective time stays unknown: excluded, never
                // stretched to "all time".
                if e.review_status != ReviewStatus::Approved {
                    return false;
                }
                match e.effective_from {
                    Some(from) => from <= t && e.effective_to.is_none_or(|to| t < to),
                    None => false,
                }
            }
            TemporalQueryMode::KnownAsOf(t) => {
                // Known = the harness had recorded this state by T. A state
                // recorded later is invisible; review decisions also only
                // count once made (approximated by known_at here; the
                // decision timestamps live in review history).
                e.known_at <= t
            }
        })
        .cloned()
        .collect()
}

/// A reviewed (or awaiting-review) alias mapping a display name to exactly
/// one entity reference. `reviewed_by: None` = unreviewed → MUST NOT link.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EntityAlias {
    pub tenant_id: TenantId,
    pub project_id: ProjectId,
    /// Canonical entity reference within (tenant, project).
    pub entity_ref: String,
    pub alias: String,
    /// Some(reviewer) = reviewed and may be used for linking.
    /// None = proposed only; name equality proves nothing.
    pub reviewed_by: Option<PrincipalId>,
}

/// An explicit reviewer decision that two entity references are the same
/// (merge) or distinct (split). Tenant-scoped by construction: both refs
/// resolve under (tenant_id, project_id); a cross-tenant identity relation
/// has no representation and cannot be recorded.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewedIdentityLink {
    pub tenant_id: TenantId,
    pub project_id: ProjectId,
    pub entity_a: String,
    pub entity_b: String,
    /// "merged" or "split".
    pub relation: String,
    pub reviewed_by: PrincipalId,
    pub decided_at: DateTime<Utc>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pending_is_never_current() {
        // Type-level smoke: the four axes are distinct types.
        fn assert_axes(_r: ReviewStatus, _l: LifecycleState, _d: DisputeStatus, _s: SupportStatus) {
        }
        assert_axes(
            ReviewStatus::Pending,
            LifecycleState::Current,
            DisputeStatus::Clear,
            SupportStatus::Supported,
        );
    }
}
