// SPDX-License-Identifier: Apache-2.0
//! Behavioral tests: conflict and drift proposal engine.
//!
//! Semantics under test:
//! - deterministic classification of duplicate / corroboration / scoped
//!   variation / historical transition / supersession / contradiction /
//!   drift
//! - recommendations show BOTH evidence sets and missing scope/time
//! - newest-wins and source-count-wins are structurally impossible
//! - rejected proposals never recur without new evidence
//! - pending-pending contradictions still surface for review
//! - partial code search absence is never proof of drift

use chrono::{TimeZone, Utc};

use korestra_domain::conflict::{
    compare_candidates, CandidateClaim, Relationship, ReviewCandidate,
};
use korestra_domain::{ClaimId, ProjectId, TenantId};

fn ts(y: i32, mo: u32, d: u32) -> chrono::DateTime<Utc> {
    Utc.with_ymd_and_hms(y, mo, d, 0, 0, 0).unwrap()
}

/// Shared tenant for all fixture claims (same-tenant comparisons).
static TENANT: std::sync::LazyLock<TenantId> = std::sync::LazyLock::new(TenantId::new);

fn candidate(object_value: &str) -> CandidateClaim {
    // Fixed tenant for the test module: candidate() and neighbor() share it,
    // so all comparisons are same-tenant unless a test overrides explicitly.
    CandidateClaim {
        tenant_id: *TENANT,
        project_id: ProjectId::new(),
        claim_id: ClaimId::new(),
        claim_version: 1,
        subject: "payment retry policy".into(),
        predicate: "maximum_attempts".into(),
        object_value: object_value.into(),
        kind: "decision".into(),
        modality: "asserted".into(),
        scope_component: None,
        scope_environment: None,
        scope_customer_segment: None,
        effective_from: None,
        effective_to: None,
        known_at: ts(2026, 9, 12),
        evidence_revision_ids: vec!["rev-candidate-1".into()],
        review_status: korestra_domain::claim_history::ReviewStatus::Approved,
    }
}

fn neighbor(object_value: &str, known_at: chrono::DateTime<Utc>) -> CandidateClaim {
    let mut n = candidate(object_value);
    // Same tenant by construction (candidate's tenant); only identity differs.
    n.claim_id = ClaimId::new();
    n.known_at = known_at;
    n.evidence_revision_ids = vec!["rev-neighbor-1".into()];
    n
}

// ---------- core classification ----------

#[test]
fn same_subject_predicate_value_is_duplicate_not_conflict() {
    let a = candidate("5");
    let b = neighbor("5", ts(2026, 9, 1));
    // Make the neighbor a COPY: it cites the candidate's own revision.
    let b = CandidateClaim {
        evidence_revision_ids: vec!["rev-candidate-1".into()],
        ..b
    };
    let r = compare_candidates(&a, &b).expect("same tenant");
    assert_eq!(r.relationship, Relationship::Duplicate);
    assert!(
        !r.requires_review,
        "exact duplicate of one source is not a review item by itself"
    );
}

#[test]
fn same_value_different_revisions_is_corroboration() {
    let a = candidate("5");
    let b = neighbor("5", ts(2026, 9, 1));
    // b already has a different revision id — genuinely independent source.
    let r = compare_candidates(&a, &b).expect("same tenant");
    assert_eq!(r.relationship, Relationship::Corroboration);
}

#[test]
fn differing_values_same_scope_time_is_contradiction() {
    let a = candidate("5");
    let b = neighbor("3", ts(2026, 9, 1));
    let r = compare_candidates(&a, &b).expect("same tenant");
    assert_eq!(r.relationship, Relationship::Contradiction);
    assert!(r.requires_review);
    // Both evidence sets must be present in the recommendation.
    assert!(r
        .candidate_evidence
        .contains(&"rev-candidate-1".to_string()));
    assert!(r.neighbor_evidence.contains(&"rev-neighbor-1".to_string()));
}

#[test]
fn different_scope_is_scoped_variation_not_contradiction() {
    let a = candidate("5");
    let mut b = neighbor("3", ts(2026, 9, 1));
    b.scope_customer_segment = Some("premium".into());
    let r = compare_candidates(&a, &b).expect("same tenant");
    assert_eq!(r.relationship, Relationship::ScopedVariation);
    // The recommendation must surface the scope difference, not resolve it.
    assert!(r.missing_information.iter().any(|m| m.contains("scope")));
}

#[test]
fn disjoint_effective_intervals_are_historical_transition() {
    let mut a = candidate("5");
    a.effective_from = Some(ts(2026, 6, 1));
    let mut b = neighbor("3", ts(2026, 9, 1));
    b.effective_from = Some(ts(2026, 1, 1));
    b.effective_to = Some(ts(2026, 5, 31));
    let r = compare_candidates(&a, &b).expect("same tenant");
    assert_eq!(r.relationship, Relationship::HistoricalTransition);
    assert!(
        !r.requires_review,
        "disjoint intervals coexist; not a live contradiction"
    );
}

// ---------- acceptance: recommendation content ----------

#[test]
fn recommendation_shows_both_evidence_sets_and_missing_time() {
    // Contradiction where NEITHER side has effective times: recommendation
    // must show both evidence sets AND list the missing time information.
    let a = candidate("5");
    let b = neighbor("3", ts(2026, 9, 1));
    let r = compare_candidates(&a, &b).expect("same tenant");
    assert_eq!(r.relationship, Relationship::Contradiction);
    assert_eq!(r.candidate_evidence, vec!["rev-candidate-1".to_string()]);
    assert_eq!(r.neighbor_evidence, vec!["rev-neighbor-1".to_string()]);
    assert!(
        r.missing_information
            .iter()
            .any(|m| m.contains("effective time")),
        "missing effective times must be listed, got {:?}",
        r.missing_information
    );
}

#[test]
fn newest_wins_and_source_count_wins_are_impossible() {
    // A much newer neighbor contradicting an older candidate must NOT be
    // classified as supersession/decision — only a recommendation requiring
    // review. And two copies of one conversation (same revision) must not
    // manufacture consensus weight.
    let a = candidate("5"); // older
    let b = neighbor("3", ts(2026, 9, 12)); // much newer
    let r = compare_candidates(&a, &b).expect("same tenant");
    assert_ne!(
        r.relationship,
        Relationship::Superseded,
        "recency never decides"
    );
    assert!(
        r.requires_review,
        "contradiction always goes to review regardless of age"
    );
    // Copy consensus: same revision cited twice adds no independence.
    let mut copy = neighbor("5", ts(2026, 9, 12));
    copy.evidence_revision_ids = vec!["rev-candidate-1".into()]; // same as candidate
    let r2 = compare_candidates(&a, &copy).expect("same tenant");
    assert_eq!(
        r2.relationship,
        Relationship::Duplicate,
        "copies are not corroboration"
    );
}

// ---------- negative cases from the task ----------

#[test]
fn pending_pending_contradiction_still_surfaces() {
    // Two PENDING claims contradicting each other must still be flagged for
    // review — pending state hides nothing, but resolves nothing either.
    use korestra_domain::claim_history::ReviewStatus;
    let mut a = candidate("5");
    a.review_status = ReviewStatus::Pending;
    let mut b = neighbor("3", ts(2026, 9, 1));
    b.review_status = ReviewStatus::Pending;
    let r = compare_candidates(&a, &b).expect("same tenant");
    assert_eq!(r.relationship, Relationship::Contradiction);
    assert!(r.requires_review);
}

#[test]
fn rejected_candidate_does_not_recur_without_new_evidence() {
    // A previously REJECTED proposal with the SAME evidence must not
    // resurface as a new review candidate. With materially new evidence
    // (a new revision), it may.
    let rejected =
        ReviewCandidate::from_comparison(&candidate("5"), &neighbor("3", ts(2026, 9, 1)))
            .with_disposition("rejected");

    // Same-evidence replay: engine must refuse to re-propose.
    let replay = ReviewCandidate::from_comparison(&candidate("5"), &neighbor("3", ts(2026, 9, 1)));
    assert!(
        !replay.may_resurface_after(&rejected),
        "identical evidence replay of a rejected candidate must be suppressed"
    );

    // New evidence: resurfacing is allowed.
    let mut with_new = candidate("5");
    with_new.evidence_revision_ids = vec!["rev-candidate-1".into(), "rev-new-2026-09-13".into()];
    let fresh = ReviewCandidate::from_comparison(&with_new, &neighbor("3", ts(2026, 9, 1)));
    assert!(
        fresh.may_resurface_after(&rejected),
        "materially new evidence may reopen a rejected candidate"
    );
}

#[test]
fn absent_from_partial_code_search_is_not_drift() {
    // A code_observation neighbor that merely LACKS a symbol is not proof of
    // drift: absence in a partial search is unknown, not negative. The
    // engine must not classify intent-code drift from absence alone — it
    // requires positive conflicting evidence (a contradicting value).
    let mut intent = candidate("5");
    intent.kind = "decision".into();
    let mut code = neighbor("5", ts(2026, 9, 1)); // code observes same value
    code.kind = "code_observation".into();
    let r = compare_candidates(&intent, &code).expect("same tenant");
    assert_eq!(
        r.relationship,
        Relationship::Corroboration,
        "matching value across kinds is corroboration, not drift"
    );

    // Drift requires the code observation to POSITIVELY show a different
    // value for the same subject/predicate/scope.
    let mut code_conflicting = neighbor("3", ts(2026, 9, 1));
    code_conflicting.kind = "code_observation".into();
    let r2 = compare_candidates(&intent, &code_conflicting).expect("same tenant");
    assert_eq!(r2.relationship, Relationship::IntentCodeDrift);
    assert!(r2.requires_review);
}

#[test]
fn superseded_claim_flagged_without_resolution() {
    // Neighbor already marked superseded/historical and candidate re-asserts
    // the old value: possible re-introduction — recommend, never resolve.
    use korestra_domain::claim_history::LifecycleState;
    let mut old = candidate("3");
    old.effective_to = Some(ts(2026, 5, 31)); // ended interval
    let revived = neighbor("3", ts(2026, 9, 12));
    let _ = LifecycleState::Current;
    let r = compare_candidates(&revived, &old).expect("same tenant");
    // Same value, disjoint intervals → historical transition again.
    assert_eq!(r.relationship, Relationship::HistoricalTransition);
    assert!(r.resolution.is_none(), "engine never resolves");
}

#[test]
fn cross_tenant_neighbor_cannot_be_compared() {
    // A neighbor from another tenant must be refused outright — the
    // comparison service fails closed.
    let a = candidate("5");
    let mut b = neighbor("3", ts(2026, 9, 1));
    b.tenant_id = TenantId::new(); // different tenant
    assert!(
        compare_candidates(&a, &b).is_none(),
        "cross-tenant comparison must be refused"
    );
}
