// SPDX-License-Identifier: Apache-2.0
//! Conflict and drift proposal engine.
//!
//! Deterministic comparison of candidate claims against accepted AND pending
//! neighbors. Design rules:
//! - Deterministic scalar/scope/time rules classify; a model may later add
//!   semantic interpretation, but NEVER decides (models propose; the engine
//!   recommends; only human review resolves).
//! - Recency never wins. Source count never wins. Copies of one revision
//!   are one source, never consensus weight.
//! - Every recommendation carries BOTH evidence sets and explicit
//!   missing_information (scope/time gaps).
//! - The engine never resolves: output is a ReviewCandidate only.
//! - Rejected proposals do not recur without materially new evidence.
//! - Cross-tenant comparison is structurally refused (fail closed).

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::claim_history::ReviewStatus;
use crate::{ClaimId, ProjectId, TenantId};

/// A claim as seen by the comparison engine (domain-level view of a
/// claim-history entry or extraction candidate).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CandidateClaim {
    pub tenant_id: TenantId,
    pub project_id: ProjectId,
    pub claim_id: ClaimId,
    pub claim_version: u32,
    pub subject: String,
    pub predicate: String,
    pub object_value: String,
    pub kind: String,
    pub modality: String,
    pub scope_component: Option<String>,
    pub scope_environment: Option<String>,
    pub scope_customer_segment: Option<String>,
    /// Unknown effective times stay None — never guessed.
    pub effective_from: Option<DateTime<Utc>>,
    pub effective_to: Option<DateTime<Utc>>,
    pub known_at: DateTime<Utc>,
    /// Exact revision IDs cited. Copies citing the SAME revision are ONE
    /// source, never independent corroboration.
    pub evidence_revision_ids: Vec<String>,
    pub review_status: ReviewStatus,
}

/// Classification result. Deliberately NOT a resolution.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Relationship {
    /// Identical statement citing the same revision (a copy).
    Duplicate,
    /// Same value, genuinely independent revision(s) — real corroboration.
    Corroboration,
    /// Values differ BUT scopes differ too: both may be valid.
    ScopedVariation,
    /// Disjoint effective intervals: old state → new state over time.
    HistoricalTransition,
    /// Neighbor's interval ended and candidate re-asserts the old value —
    /// possible re-introduction. Recommend only.
    Superseded,
    /// Same subject/predicate/scope/time, different values, live intervals.
    Contradiction,
    /// Decision/intent vs positive conflicting code observation.
    IntentCodeDrift,
    /// Neighbor observation no longer matches any live source state —
    /// only asserted with POSITIVE evidence, never from search absence.
    StaleDocumentation,
    /// Nothing comparable (different subjects or no overlap at all).
    NoConflict,
}

/// A review proposal produced by the engine. Never a decision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewCandidate {
    pub tenant_id: TenantId,
    pub project_id: ProjectId,
    pub candidate_claim_id: ClaimId,
    pub neighbor_claim_id: ClaimId,
    pub relationship: Relationship,
    /// Exact revision IDs cited by the candidate side.
    pub candidate_evidence: Vec<String>,
    /// Exact revision IDs cited by the neighbor side.
    pub neighbor_evidence: Vec<String>,
    /// Explicit gaps: scope differences, missing effective times, etc.
    pub missing_information: Vec<String>,
    pub requires_review: bool,
    /// The engine's recommendation text. ALWAYS a recommendation; the field
    /// name says what it is. Human review decides.
    pub recommendation: String,
    /// Reviewer disposition once decided ("pending"/"rejected"/...). The
    /// engine reads this ONLY to suppress replay of rejected candidates.
    pub disposition: String,
    /// Snapshot of the evidence sets at proposal time — replay suppression
    /// compares against this.
    pub proposed_with_evidence: Vec<String>,
}

impl ReviewCandidate {
    /// Build a review candidate from a comparison result.
    pub fn from_comparison(candidate: &CandidateClaim, neighbor: &CandidateClaim) -> Self {
        let Some(result) = compare_candidates(candidate, neighbor) else {
            // Cross-tenant: structurally impossible; produce nothing.
            return Self {
                tenant_id: candidate.tenant_id,
                project_id: candidate.project_id,
                candidate_claim_id: candidate.claim_id,
                neighbor_claim_id: neighbor.claim_id,
                relationship: Relationship::NoConflict,
                candidate_evidence: vec![],
                neighbor_evidence: vec![],
                missing_information: vec!["cross-tenant comparison refused".into()],
                requires_review: false,
                recommendation: "cross-tenant neighbor cannot be compared".into(),
                disposition: "pending".into(),
                proposed_with_evidence: vec![],
            };
        };
        let mut evidence = candidate.evidence_revision_ids.clone();
        evidence.extend(neighbor.evidence_revision_ids.iter().cloned());
        evidence.sort();
        evidence.dedup();
        Self {
            tenant_id: candidate.tenant_id,
            project_id: candidate.project_id,
            candidate_claim_id: candidate.claim_id,
            neighbor_claim_id: neighbor.claim_id,
            relationship: result.relationship,
            candidate_evidence: result.candidate_evidence,
            neighbor_evidence: result.neighbor_evidence,
            missing_information: result.missing_information,
            requires_review: result.requires_review,
            recommendation: result.recommendation,
            disposition: "pending".into(),
            proposed_with_evidence: evidence,
        }
    }

    pub fn with_disposition(mut self, disposition: &str) -> Self {
        self.disposition = disposition.to_string();
        self
    }

    /// A rejected candidate may resurface ONLY with materially new evidence
    /// (a revision not seen when it was proposed). Identical-evidence replay
    /// is suppressed.
    pub fn may_resurface_after(&self, rejected: &ReviewCandidate) -> bool {
        if rejected.disposition != "rejected" {
            return true;
        }
        self.proposed_with_evidence
            .iter()
            .any(|rev| !rejected.proposed_with_evidence.contains(rev))
    }
}

/// The full comparison output (internal to `compare_candidates`).
pub struct ComparisonResult {
    pub relationship: Relationship,
    pub candidate_evidence: Vec<String>,
    pub neighbor_evidence: Vec<String>,
    pub missing_information: Vec<String>,
    pub requires_review: bool,
    pub recommendation: String,
    /// Engine never resolves; kept as typed absence for the UI.
    #[allow(dead_code)]
    pub resolution: Option<()>,
}

fn scopes_equal(a: &CandidateClaim, b: &CandidateClaim) -> bool {
    a.scope_component == b.scope_component
        && a.scope_environment == b.scope_environment
        && a.scope_customer_segment == b.scope_customer_segment
}

fn scope_diffs(a: &CandidateClaim, b: &CandidateClaim) -> Vec<String> {
    let mut out = Vec::new();
    for (name, av, bv) in [
        ("component", &a.scope_component, &b.scope_component),
        ("environment", &a.scope_environment, &b.scope_environment),
        (
            "customer_segment",
            &a.scope_customer_segment,
            &b.scope_customer_segment,
        ),
    ] {
        if av != bv {
            out.push(format!(
                "scope differs: {name} candidate={av:?} neighbor={bv:?} — both may be valid"
            ));
        }
    }
    out
}

fn intervals_overlap(a: &CandidateClaim, b: &CandidateClaim) -> Option<bool> {
    // Sound disjointness from known facts: if one side's interval ENDED
    // (effective_to known) before the other side was even recorded
    // (known_at), they cannot overlap — no inference about the unknown
    // start is needed.
    if let Some(a_end) = a.effective_to {
        if b.known_at > a_end {
            return Some(false);
        }
    }
    if let Some(b_end) = b.effective_to {
        if a.known_at > b_end {
            return Some(false);
        }
    }
    // Full-interval comparison requires BOTH starts known; unknown start
    // otherwise means we cannot assert overlap — never guess.
    let (af, at) = (a.effective_from?, a.effective_to);
    let (bf, bt) = (b.effective_from?, b.effective_to);
    let a_end = at.unwrap_or(DateTime::<Utc>::MAX_UTC);
    let b_end = bt.unwrap_or(DateTime::<Utc>::MAX_UTC);
    Some(af <= b_end && bf <= a_end)
}

/// Compare a candidate claim against one neighbor. Returns None when the
/// neighbor is from a DIFFERENT tenant (fail closed; never compared).
pub fn compare_candidates(
    candidate: &CandidateClaim,
    neighbor: &CandidateClaim,
) -> Option<ComparisonResult> {
    if candidate.tenant_id != neighbor.tenant_id {
        return None;
    }

    let mut missing = Vec::new();
    if candidate.effective_from.is_none() || neighbor.effective_from.is_none() {
        missing.push(
            "missing effective time: one or both claims have unknown effective_from; \
             applicability as-of cannot be asserted"
                .into(),
        );
    }
    missing.extend(scope_diffs(candidate, neighbor));

    // Same-revision citation = copy, not corroboration.
    let same_revision = candidate
        .evidence_revision_ids
        .iter()
        .any(|r| neighbor.evidence_revision_ids.contains(r));
    let values_equal = candidate.object_value == neighbor.object_value;

    // Different subjects are simply not comparable.
    if candidate.subject != neighbor.subject || candidate.predicate != neighbor.predicate {
        return Some(ComparisonResult {
            relationship: Relationship::NoConflict,
            candidate_evidence: candidate.evidence_revision_ids.clone(),
            neighbor_evidence: neighbor.evidence_revision_ids.clone(),
            missing_information: missing,
            requires_review: false,
            recommendation: "different subject/predicate — nothing to compare".into(),
            resolution: None,
        });
    }

    // Drift requires POSITIVE conflicting evidence from a code observation;
    // absence in a (partial) code search is never proof.
    let kind_pair = (candidate.kind.as_str(), neighbor.kind.as_str());
    let is_intent_code_pair = matches!(
        kind_pair,
        ("decision" | "requirement" | "proposal", "code_observation")
            | ("code_observation", "decision" | "requirement" | "proposal")
    );

    let relationship = if values_equal {
        if same_revision {
            Relationship::Duplicate
        } else {
            match intervals_overlap(candidate, neighbor) {
                // Same value but the neighbor's era ended: the statement
                // lapsed and was (re-)asserted — a historical transition,
                // not corroboration over time.
                Some(false) => Relationship::HistoricalTransition,
                _ => Relationship::Corroboration,
            }
        }
    } else if !scopes_equal(candidate, neighbor) {
        // Values differ AND scopes differ: scoped variation (both may be
        // valid). NOT a contradiction.
        Relationship::ScopedVariation
    } else if is_intent_code_pair {
        // Positive conflicting code observation against intent: drift.
        Relationship::IntentCodeDrift
    } else {
        match intervals_overlap(candidate, neighbor) {
            Some(false) => Relationship::HistoricalTransition,
            Some(true) => {
                // Live overlapping intervals with different values.
                let candidate_ended = candidate.effective_to.is_some();
                let neighbor_ended = neighbor.effective_to.is_some();
                if candidate_ended || neighbor_ended {
                    // One side's interval ended: possible supersession or
                    // re-introduction — recommend, never resolve.
                    Relationship::Superseded
                } else {
                    Relationship::Contradiction
                }
            }
            None => {
                // Unknown time semantics: cannot assert contradiction OR
                // transition with certainty. Flag as contradiction for
                // review with the missing-time note (fail visible).
                Relationship::Contradiction
            }
        }
    };

    // Review burden follows the classification: live value disagreements
    // (contradiction, drift, scoped variation, supersession) go to review;
    // duplicates, corroboration and closed historical transitions do not.
    let requires_review = matches!(
        relationship,
        Relationship::Contradiction
            | Relationship::IntentCodeDrift
            | Relationship::ScopedVariation
            | Relationship::Superseded
    );

    let recommendation = match relationship {
        Relationship::Contradiction => format!(
            "live contradiction on same scope: candidate='{}' vs neighbor='{}'; \
             human review required; recency and source count NOT used to decide",
            candidate.object_value, neighbor.object_value
        ),
        Relationship::ScopedVariation => format!(
            "values differ across scopes; verify whether both are valid in their scopes \
             (candidate={:?} neighbor={:?})",
            candidate.scope_customer_segment, neighbor.scope_customer_segment
        ),
        Relationship::IntentCodeDrift => format!(
            "intent vs code drift: intent='{}' vs code observation='{}'; \
             check for partial search before concluding",
            candidate.object_value, neighbor.object_value
        ),
        Relationship::HistoricalTransition => {
            "disjoint effective intervals: old and new states coexist in history".into()
        }
        Relationship::Superseded => {
            "one interval ended: possible supersession or re-introduction; review required".into()
        }
        Relationship::Corroboration => "independent sources agree: corroboration, no action".into(),
        Relationship::Duplicate => "same statement citing the same revision (copy)".into(),
        Relationship::StaleDocumentation => {
            "neighbor no longer matches live state (positive evidence only)".into()
        }
        Relationship::NoConflict => "nothing to compare".into(),
    };

    Some(ComparisonResult {
        relationship,
        candidate_evidence: candidate.evidence_revision_ids.clone(),
        neighbor_evidence: neighbor.evidence_revision_ids.clone(),
        missing_information: missing,
        requires_review,
        recommendation,
        resolution: None,
    })
}
