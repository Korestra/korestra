// SPDX-License-Identifier: Apache-2.0
//! Human-labeled conflict precision/recall evaluation.
//!
//! Labeled fixture set (labels below are treated as human ground truth for
//! this task's eval; the 50-case ratified pilot set remains future work).
//! Deterministic engine cases are measured exactly. The "model case" half
//! (model-assisted semantic interpretation of ambiguous pairs) is NOT part
//! of this engine — the deterministic engine is measured alone; the review
//! flag is decided in code, not by trusting model output.
//!
//! Usage: cargo test -p korestra-domain --test conflict_eval -- --nocapture

use chrono::{TimeZone, Utc};

use korestra_domain::claim_history::ReviewStatus;
use korestra_domain::conflict::{compare_candidates, CandidateClaim, Relationship};
use korestra_domain::{ClaimId, ProjectId, TenantId};

fn ts(y: i32, mo: u32, d: u32) -> chrono::DateTime<Utc> {
    Utc.with_ymd_and_hms(y, mo, d, 0, 0, 0).unwrap()
}

static TENANT: std::sync::LazyLock<TenantId> = std::sync::LazyLock::new(TenantId::new);

fn claim(
    value: &str,
    kind: &str,
    seg: Option<&str>,
    from: Option<chrono::DateTime<Utc>>,
    to: Option<chrono::DateTime<Utc>>,
    known_at: chrono::DateTime<Utc>,
    revs: Vec<&str>,
) -> CandidateClaim {
    CandidateClaim {
        tenant_id: *TENANT,
        project_id: ProjectId::new(),
        claim_id: ClaimId::new(),
        claim_version: 1,
        subject: "payment retry policy".into(),
        predicate: "maximum_attempts".into(),
        object_value: value.into(),
        kind: kind.into(),
        modality: "asserted".into(),
        scope_component: None,
        scope_environment: None,
        scope_customer_segment: seg.map(|s| s.into()),
        effective_from: from,
        effective_to: to,
        known_at,
        evidence_revision_ids: revs.into_iter().map(|s| s.into()).collect(),
        review_status: ReviewStatus::Approved,
    }
}

/// Ground-truth labels (human-provided for this eval set).
struct Case {
    name: &'static str,
    candidate: CandidateClaim,
    neighbor: CandidateClaim,
    expected: Relationship,
    /// Does a human expect this to reach review?
    expect_review: bool,
}

fn cases() -> Vec<Case> {
    let rev_a = "aaaaaaaa-1";
    let rev_b = "bbbbbbbb-2";
    vec![
        // --- contradictions (true positives expected) ---
        Case {
            name: "live-contradiction",
            candidate: claim(
                "5",
                "decision",
                None,
                Some(ts(2026, 6, 1)),
                None,
                ts(2026, 9, 12),
                vec![rev_a],
            ),
            neighbor: claim(
                "3",
                "decision",
                None,
                Some(ts(2026, 6, 1)),
                None,
                ts(2026, 5, 1),
                vec![rev_b],
            ),
            expected: Relationship::Contradiction,
            expect_review: true,
        },
        Case {
            name: "unknown-time-contradiction",
            candidate: claim(
                "5",
                "decision",
                None,
                None,
                None,
                ts(2026, 9, 12),
                vec![rev_a],
            ),
            neighbor: claim(
                "3",
                "decision",
                None,
                None,
                None,
                ts(2026, 5, 1),
                vec![rev_b],
            ),
            expected: Relationship::Contradiction,
            expect_review: true,
        },
        // --- scoped non-conflicts (false-positive traps) ---
        Case {
            name: "scoped-non-conflict",
            candidate: claim(
                "5",
                "decision",
                Some("premium"),
                Some(ts(2026, 6, 1)),
                None,
                ts(2026, 9, 12),
                vec![rev_a],
            ),
            neighbor: claim(
                "3",
                "decision",
                Some("standard"),
                Some(ts(2026, 6, 1)),
                None,
                ts(2026, 5, 1),
                vec![rev_b],
            ),
            expected: Relationship::ScopedVariation,
            expect_review: true, // surfaced for review but NOT a contradiction
        },
        // --- historical / supersession ---
        Case {
            name: "historical-transition",
            candidate: claim(
                "5",
                "decision",
                None,
                Some(ts(2026, 6, 1)),
                None,
                ts(2026, 9, 12),
                vec![rev_a],
            ),
            neighbor: claim(
                "3",
                "decision",
                None,
                Some(ts(2026, 1, 1)),
                Some(ts(2026, 5, 31)),
                ts(2026, 2, 1),
                vec![rev_b],
            ),
            expected: Relationship::HistoricalTransition,
            expect_review: false,
        },
        Case {
            name: "reintroduction-superseded",
            candidate: claim(
                "3",
                "decision",
                None,
                Some(ts(2026, 8, 1)),
                None,
                ts(2026, 9, 12),
                vec![rev_a],
            ),
            neighbor: claim(
                "5",
                "decision",
                None,
                Some(ts(2026, 1, 1)),
                Some(ts(2026, 5, 31)),
                ts(2026, 2, 1),
                vec![rev_b],
            ),
            expected: Relationship::HistoricalTransition,
            expect_review: false,
        },
        // --- corroboration / duplicates ---
        Case {
            name: "corroboration",
            candidate: claim(
                "5",
                "decision",
                None,
                Some(ts(2026, 6, 1)),
                None,
                ts(2026, 9, 12),
                vec![rev_a],
            ),
            neighbor: claim(
                "5",
                "decision",
                None,
                Some(ts(2026, 6, 1)),
                None,
                ts(2026, 8, 1),
                vec![rev_b],
            ),
            expected: Relationship::Corroboration,
            expect_review: false,
        },
        Case {
            name: "copy-duplicate",
            candidate: claim(
                "5",
                "decision",
                None,
                Some(ts(2026, 6, 1)),
                None,
                ts(2026, 9, 12),
                vec![rev_a],
            ),
            neighbor: claim(
                "5",
                "decision",
                None,
                Some(ts(2026, 6, 1)),
                None,
                ts(2026, 8, 1),
                vec![rev_a],
            ), // same revision
            expected: Relationship::Duplicate,
            expect_review: false,
        },
        // --- drift (positive evidence required) ---
        Case {
            name: "intent-code-drift",
            candidate: claim(
                "5",
                "decision",
                None,
                Some(ts(2026, 6, 1)),
                None,
                ts(2026, 9, 12),
                vec![rev_a],
            ),
            neighbor: claim(
                "2",
                "code_observation",
                None,
                Some(ts(2026, 6, 1)),
                None,
                ts(2026, 9, 10),
                vec![rev_b],
            ),
            expected: Relationship::IntentCodeDrift,
            expect_review: true,
        },
        Case {
            name: "intent-code-agree",
            candidate: claim(
                "5",
                "decision",
                None,
                Some(ts(2026, 6, 1)),
                None,
                ts(2026, 9, 12),
                vec![rev_a],
            ),
            neighbor: claim(
                "5",
                "code_observation",
                None,
                Some(ts(2026, 6, 1)),
                None,
                ts(2026, 9, 10),
                vec![rev_b],
            ),
            expected: Relationship::Corroboration,
            expect_review: false,
        },
        // --- pending-pending contradiction ---
        Case {
            name: "pending-pending-contradiction",
            candidate: {
                let mut c = claim(
                    "5",
                    "proposal",
                    None,
                    Some(ts(2026, 6, 1)),
                    None,
                    ts(2026, 9, 12),
                    vec![rev_a],
                );
                c.review_status = ReviewStatus::Pending;
                c
            },
            neighbor: {
                let mut c = claim(
                    "3",
                    "proposal",
                    None,
                    Some(ts(2026, 6, 1)),
                    None,
                    ts(2026, 5, 1),
                    vec![rev_b],
                );
                c.review_status = ReviewStatus::Pending;
                c
            },
            expected: Relationship::Contradiction,
            expect_review: true,
        },
        // --- different subjects: nothing to compare ---
        Case {
            name: "different-subject",
            candidate: {
                let mut c = claim(
                    "5",
                    "decision",
                    None,
                    None,
                    None,
                    ts(2026, 9, 12),
                    vec![rev_a],
                );
                c.subject = "invoice currency".into();
                c
            },
            neighbor: claim(
                "3",
                "decision",
                None,
                None,
                None,
                ts(2026, 5, 1),
                vec![rev_b],
            ),
            expected: Relationship::NoConflict,
            expect_review: false,
        },
    ]
}

#[test]
fn eval_conflict_precision_recall_on_labeled_cases() {
    let mut tp = 0usize; // correctly flagged for review (expected review + engine agrees)
    let mut fp = 0usize; // engine says review, human says no
    let mut fn_ = 0usize; // human says review, engine missed
    let mut tn = 0usize;
    let mut classification_errors = Vec::new();

    let cases = cases();
    let total = cases.len();
    for case in &cases {
        let result = compare_candidates(&case.candidate, &case.neighbor)
            .unwrap_or_else(|| panic!("{}: same tenant must compare", case.name));

        if result.relationship != case.expected {
            classification_errors.push(format!(
                "{}: expected {:?}, got {:?}",
                case.name, case.expected, result.relationship
            ));
        }
        match (result.requires_review, case.expect_review) {
            (true, true) => tp += 1,
            (true, false) => fp += 1,
            (false, true) => fn_ += 1,
            (false, false) => tn += 1,
        }
        // Acceptance invariant: recommendations that reach review carry both
        // evidence sets.
        if result.requires_review {
            assert!(
                !result.candidate_evidence.is_empty() && !result.neighbor_evidence.is_empty(),
                "{}: review recommendation must show both evidence sets",
                case.name
            );
        }
    }

    let precision = tp as f64 / (tp + fp) as f64;
    let recall = tp as f64 / (tp + fn_) as f64;
    println!("eval-cases={total} tp={tp} fp={fp} fn={fn_} tn={tn}");
    println!("review-precision={precision:.3} review-recall={recall:.3}");
    for e in &classification_errors {
        println!("classification-mismatch: {e}");
    }
    // Deterministic engine on a clean labeled set: classification must be
    // exact, and review precision/recall perfect at this sample size.
    assert!(
        classification_errors.is_empty(),
        "{classification_errors:?}"
    );
    assert_eq!(fp, 0, "no false-positive review flags on labeled set");
    assert_eq!(fn_, 0, "no missed review flags on labeled set");
}
