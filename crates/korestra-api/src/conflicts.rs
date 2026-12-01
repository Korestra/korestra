// SPDX-License-Identifier: Apache-2.0
//! Conflict detection for distillation.
//!
//! Every extracted claim is compared with what is already recorded —
//! approved current claims, open proposals, and the earlier claims of its own
//! extraction batch — before it becomes a proposal:
//!
//! * **Structural match** (same subject and predicate after normalization):
//!   the deterministic domain engine (`korestra_domain::conflict`) labels it.
//! * **Related match** (same subject, or enough shared content words): the
//!   model labels it, one call per batch.
//!
//! Only a label comes back; whether it needs review is decided here, in
//! code, and which statement is correct is decided by a person. A comparison
//! that could not run is reported as a conflict, never as "compatible".

use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Utc};
use korestra_domain::claim_history::ReviewStatus;
use korestra_domain::conflict::{compare_candidates, CandidateClaim, Relationship};
use korestra_domain::{ClaimId, ProjectId, RequestContext, TenantId};
use korestra_model::{Budget, ConflictItem, ConflictRequest, ModelService};
use sqlx::{PgPool, Row};
use uuid::Uuid;

use crate::review::{ClaimSide, EvidenceRef, ReviewProposal};

/// Something already recorded that a new claim is compared with.
#[derive(Debug, Clone)]
pub(crate) struct Recorded {
    /// `claim_id` is the published claim's id, or — for an open proposal —
    /// the proposal's id, which is the id it will publish under.
    pub side: ClaimSide,
    /// Set when this is an open proposal rather than published memory.
    pub pending: Option<Uuid>,
    pub known_at: DateTime<Utc>,
}

/// A claim just extracted, with the proposal id it will be stored under.
#[derive(Debug, Clone)]
pub(crate) struct Fresh {
    pub id: Uuid,
    pub side: ClaimSide,
    pub uncertainty: Vec<String>,
}

/// What a fresh claim is compared against: recorded memory, or an earlier
/// claim of the same batch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Other {
    Recorded(usize),
    Fresh(usize),
}

#[derive(Debug, Clone)]
enum Finding {
    /// Same meaning: nothing new to review.
    Same,
    /// Compatible or about something else.
    Unrelated,
    /// Both hold, each in its own scope (the model's `scoped_variation`):
    /// not a disagreement to ask about.
    Scoped,
    Conflict {
        label: &'static str,
        notes: Vec<String>,
        by_model: bool,
    },
}

/// How a fresh claim should be queued.
#[derive(Debug, Clone)]
pub(crate) enum Verdict {
    /// Already recorded with the same meaning.
    Duplicate,
    New {
        notes: Vec<String>,
        /// `new`, or `scoped_compatible`: it holds beside a recorded
        /// statement, each in its own scope.
        relationship: &'static str,
        /// For `scoped_compatible`: the statement it holds beside.
        beside: Option<Box<ClaimSide>>,
    },
    Conflict {
        relationship: &'static str,
        neighbor: Box<ClaimSide>,
        neighbor_proposal: Option<Uuid>,
        notes: Vec<String>,
    },
}

#[derive(Debug, Default, Clone)]
pub(crate) struct Classification {
    pub verdicts: Vec<Verdict>,
    pub model_calls: usize,
    pub notes: Vec<String>,
}

/// Approved current claims and open proposals of one project.
pub(crate) async fn load_recorded(
    pool: &PgPool,
    tenant: Uuid,
    project: Uuid,
) -> Result<Vec<Recorded>, sqlx::Error> {
    let mut out = Vec::new();
    let rows = sqlx::query(
        r#"
        SELECT h.claim_id, h.subject, h.predicate, h.object_value, h.kind, h.modality,
               h.known_at, h.effective_from, h.effective_to,
               COALESCE(h.statement, h.subject || ' ' || h.predicate || ' ' || h.object_value) AS statement,
               (SELECT p.payload->'candidate' FROM proposals p
                 WHERE p.tenant_id = h.tenant_id AND p.project_id = h.project_id
                   AND p.id = h.claim_id) AS published_side
          FROM claim_history h
         WHERE h.tenant_id = $1 AND h.project_id = $2
           AND h.review_status = 'approved' AND h.lifecycle = 'current'
           AND h.claim_version = (SELECT max(x.claim_version) FROM claim_history x
                                   WHERE x.tenant_id = h.tenant_id AND x.project_id = h.project_id
                                     AND x.claim_id = h.claim_id)
           AND NOT EXISTS (SELECT 1 FROM claim_tombstones t
                            WHERE t.tenant_id = h.tenant_id AND t.project_id = h.project_id
                              AND t.claim_id = h.claim_id)
         ORDER BY h.known_at DESC
         LIMIT 5000
        "#,
    )
    .bind(tenant)
    .bind(project)
    .fetch_all(pool)
    .await?;
    for r in rows {
        let from: Option<DateTime<Utc>> = r.get("effective_from");
        let to: Option<DateTime<Utc>> = r.get("effective_to");
        // When it happens, as published.
        let published: Option<serde_json::Value> = r.get("published_side");
        let time = |k: &str| {
            published
                .as_ref()
                .and_then(|p| p.get(k))
                .and_then(|v| v.as_str())
                .map(String::from)
        };
        out.push(Recorded {
            side: ClaimSide {
                subject: r.get("subject"),
                predicate: r.get("predicate"),
                object_value: serde_json::Value::String(r.get("object_value")),
                statement: r.get("statement"),
                kind: r.get("kind"),
                modality: r.get("modality"),
                evidence: vec![],
                claim_id: Some(r.get("claim_id")),
                scope: None,
                valid_from: from.map(|t| t.to_rfc3339()),
                valid_to: to.map(|t| t.to_rfc3339()),
                time_words: time("time_words"),
                resolved_date: time("resolved_date"),
                date_basis: time("date_basis"),
            },
            pending: None,
            known_at: r.get("known_at"),
        });
    }
    let rows: Vec<(serde_json::Value,)> = sqlx::query_as(
        "SELECT payload FROM proposals
          WHERE tenant_id = $1 AND project_id = $2 AND status = 'open' AND payload IS NOT NULL
          ORDER BY created_at",
    )
    .bind(tenant)
    .bind(project)
    .fetch_all(pool)
    .await?;
    for (payload,) in rows {
        let Ok(p) = serde_json::from_value::<ReviewProposal>(payload) else {
            continue;
        };
        let mut side = p.candidate.clone();
        side.claim_id = Some(p.id);
        out.push(Recorded {
            side,
            pending: Some(p.id),
            known_at: p.first_seen_at,
        });
    }
    Ok(out)
}

/// The quotes a reviewer should see beside a published claim.
pub(crate) async fn claim_evidence(
    pool: &PgPool,
    tenant: Uuid,
    project: Uuid,
    claim: Uuid,
) -> Result<Vec<EvidenceRef>, sqlx::Error> {
    let rows = sqlx::query(
        "SELECT revision_id, locator, quote FROM evidence_links
          WHERE tenant_id = $1 AND project_id = $2 AND claim_id = $3
          ORDER BY created_at LIMIT 3",
    )
    .bind(tenant)
    .bind(project)
    .bind(claim)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|r| EvidenceRef {
            revision_id: r.get::<Uuid, _>("revision_id").to_string(),
            locator: r.get("locator"),
            quote: r.get("quote"),
            own_words: None,
        })
        .collect())
}

/// Case, punctuation and article-insensitive form of a label.
pub(crate) fn norm(s: &str) -> String {
    let lowered = s.to_lowercase();
    let mapped: String = lowered
        .chars()
        .map(|c| if c.is_alphanumeric() { c } else { ' ' })
        .collect();
    mapped
        .split_whitespace()
        .filter(|w| !matches!(*w, "the" | "a" | "an"))
        .collect::<Vec<_>>()
        .join(" ")
}

fn value_text(v: &serde_json::Value) -> String {
    match v {
        serde_json::Value::String(s) => s.clone(),
        serde_json::Value::Null => String::new(),
        other => other.to_string(),
    }
}

const STOPWORDS: &[&str] = &[
    "the", "a", "an", "is", "are", "was", "were", "be", "been", "being", "to", "of", "in", "on",
    "for", "and", "or", "with", "by", "as", "at", "from", "that", "this", "these", "those", "it",
    "its", "will", "would", "shall", "must", "should", "can", "could", "may", "might", "not", "no",
    "we", "our", "they", "their", "has", "have", "had", "do", "does", "did", "than", "then", "so",
    "if", "but", "into", "about", "per", "via", "all", "any", "each", "also", "there", "which",
    "who", "what", "when", "where", "how", "use", "uses", "used", "using",
];

fn stem(w: &str) -> String {
    if w.chars().count() > 4 && w.ends_with('s') && !w.ends_with("ss") {
        w[..w.len() - 1].to_string()
    } else {
        w.to_string()
    }
}

/// Content words of a statement with its subject and predicate.
fn content_words(side: &ClaimSide) -> BTreeSet<String> {
    norm(&format!(
        "{} {} {}",
        side.subject, side.predicate, side.statement
    ))
    .split(' ')
    .filter(|w| w.chars().count() >= 2 && !STOPWORDS.contains(w))
    .map(stem)
    .collect()
}

/// Predicates that name a KIND of statement, not one attribute with one
/// value: many requirements of a service are all true at once. A pair under
/// one of these is compared by the model, never read as one value changed
/// (shared-mode e2e).
const CATEGORY_PREDICATES: &[&str] = &[
    "requirement",
    "decision",
    "proposal",
    "assumption",
    "observation",
    "code observation",
    "runtime observation",
    "fact",
    "note",
    "rule",
    "constraint",
    "plan",
    "feature",
    "detail",
    "information",
    "info",
    "statement",
    "state",
    "has",
    "is",
    "about",
    "overview",
    "policy",
    "process",
    "goal",
    "risk",
    "property",
    "aspect",
];

fn is_category(predicate: &str) -> bool {
    let p = norm(predicate);
    let singular = stem(&p);
    CATEGORY_PREDICATES
        .iter()
        .any(|c| *c == p || *c == singular)
}

fn same_structure(a: &ClaimSide, b: &ClaimSide) -> bool {
    let (sa, sb) = (norm(&a.subject), norm(&b.subject));
    !sa.is_empty()
        && sa == sb
        && norm(&a.predicate) == norm(&b.predicate)
        && !is_category(&a.predicate)
}

/// How strongly two statements look like they are about the same thing, or
/// `None` when they do not.
fn relatedness(a: &ClaimSide, a_words: &BTreeSet<String>, b: &ClaimSide) -> Option<f32> {
    let (sa, sb) = (norm(&a.subject), norm(&b.subject));
    if !sa.is_empty() && sa == sb {
        return Some(1.0);
    }
    let b_words = content_words(b);
    let shared = a_words.intersection(&b_words).count();
    if shared < 2 {
        return None;
    }
    let union = a_words.union(&b_words).count().max(1);
    let score = shared as f32 / union as f32;
    (score >= 0.2).then_some(score)
}

fn parse_time(s: &Option<String>) -> Option<DateTime<Utc>> {
    let s = s.as_deref()?.trim();
    if let Ok(t) = DateTime::parse_from_rfc3339(s) {
        return Some(t.with_timezone(&Utc));
    }
    chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d")
        .ok()
        .and_then(|d| d.and_hms_opt(0, 0, 0))
        .map(|t| t.and_utc())
}

fn scope_field(side: &ClaimSide, key: &str) -> Option<String> {
    side.scope
        .as_ref()
        .and_then(|s| s.get(key))
        .and_then(|v| v.as_str())
        .map(norm)
        .filter(|v| !v.is_empty())
}

fn engine_view(
    tenant: Uuid,
    project: Uuid,
    side: &ClaimSide,
    known_at: DateTime<Utc>,
    approved: bool,
) -> CandidateClaim {
    CandidateClaim {
        tenant_id: TenantId::from_uuid(tenant),
        project_id: ProjectId::from_uuid(project),
        claim_id: ClaimId::from_uuid(side.claim_id.unwrap_or_else(Uuid::new_v4)),
        claim_version: 1,
        subject: norm(&side.subject),
        predicate: norm(&side.predicate),
        object_value: norm(&value_text(&side.object_value)),
        kind: side.kind.clone(),
        modality: side.modality.clone(),
        scope_component: scope_field(side, "component"),
        scope_environment: scope_field(side, "environment"),
        scope_customer_segment: scope_field(side, "customer_segment"),
        effective_from: parse_time(&side.valid_from),
        effective_to: parse_time(&side.valid_to),
        known_at,
        evidence_revision_ids: side
            .evidence
            .iter()
            .map(|e| e.revision_id.clone())
            .collect(),
        review_status: if approved {
            ReviewStatus::Approved
        } else {
            ReviewStatus::Pending
        },
    }
}

/// The deterministic engine's view of a structural match.
fn structural(
    tenant: Uuid,
    project: Uuid,
    fresh: &ClaimSide,
    other: &ClaimSide,
    other_known: DateTime<Utc>,
    other_approved: bool,
) -> Finding {
    let a = engine_view(tenant, project, fresh, Utc::now(), false);
    let b = engine_view(tenant, project, other, other_known, other_approved);
    let Some(result) = compare_candidates(&a, &b) else {
        return Finding::Unrelated;
    };
    let label = match result.relationship {
        Relationship::Duplicate | Relationship::Corroboration => return Finding::Same,
        Relationship::NoConflict => return Finding::Unrelated,
        Relationship::ScopedVariation => "scoped_variation",
        Relationship::HistoricalTransition => "historical_transition",
        Relationship::Superseded | Relationship::StaleDocumentation => "possible_supersession",
        Relationship::Contradiction => "contradiction",
        Relationship::IntentCodeDrift => "intent_code_drift",
    };
    let mut notes = vec![format!(
        "Same subject and predicate, different value: \"{}\" now, \"{}\" recorded. {}",
        value_text(&fresh.object_value),
        value_text(&other.object_value),
        result.recommendation
    )];
    notes.extend(result.missing_information);
    Finding::Conflict {
        label,
        notes,
        by_model: false,
    }
}

/// The comparison's own ids (`K1`, `N2`) in words a person reads: they mean
/// nothing outside the call that used them.
fn readable(text: &str, related_pending: bool) -> String {
    let chars: Vec<char> = text.trim().chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        let starts_word = i == 0 || !chars[i - 1].is_alphanumeric();
        if (c == 'K' || c == 'N') && starts_word {
            let mut j = i + 1;
            while j < chars.len() && chars[j].is_ascii_digit() {
                j += 1;
            }
            let ends_word = j == chars.len() || !chars[j].is_alphanumeric();
            if j > i + 1 && ends_word {
                // "K1's" reads "the new statement's".
                out.push_str(match (c, related_pending) {
                    ('K', _) => "the new statement",
                    (_, true) => "the other statement",
                    (_, false) => "the recorded statement",
                });
                i = j;
                continue;
            }
        }
        out.push(c);
        i += 1;
    }
    out
}

/// Unknowns shown with a conflict: the few that would decide it (a conflict
/// came with five, in nine bullets).
const MAX_UNKNOWNS: usize = 2;

fn model_finding(c: &korestra_model::ConflictComparison, related_pending: bool) -> Finding {
    let label = match c.relationship.as_str() {
        "duplicate" | "corroboration" => return Finding::Same,
        "unrelated" | "elaboration" => return Finding::Unrelated,
        // Both hold, each in its own scope — by the model's own definition
        // not a disagreement.
        "scoped_variation" => return Finding::Scoped,
        "historical_transition" => "historical_transition",
        "possible_supersession" => "possible_supersession",
        "contradiction" => "contradiction",
        "intent_implementation_drift" => "intent_code_drift",
        // `insufficient_evidence`, or anything else: related, and nobody can
        // tell how. Shown, never assumed compatible.
        _ => "possible_supersession",
    };
    let words = |t: &str| readable(t, related_pending);
    let mut notes = Vec::new();
    if !c.reason.trim().is_empty() {
        notes.push(format!("Why this is flagged: {}", words(&c.reason)));
    }
    // Scope and time only when they say something beyond the reason.
    let mut context: Vec<String> = Vec::new();
    for (label, text) in [("scope", &c.scope_comparison), ("time", &c.time_comparison)] {
        let t = text.trim();
        if !t.is_empty() && !c.reason.contains(t) {
            context.push(format!("{label}: {}", words(t)));
        }
    }
    if !context.is_empty() {
        let joined = context.join("; ");
        let mut first = joined.chars();
        let joined = match first.next() {
            Some(f) => f.to_uppercase().chain(first).collect::<String>(),
            None => joined,
        };
        notes.push(joined);
    }
    notes.extend(
        c.missing_information
            .iter()
            .filter(|m| !m.trim().is_empty())
            .take(MAX_UNKNOWNS)
            .map(|m| format!("Unknown: {}", words(m))),
    );
    if !c.reviewer_question.trim().is_empty() {
        notes.push(format!("Question for you: {}", words(&c.reviewer_question)));
    }
    Finding::Conflict {
        label,
        notes,
        by_model: true,
    }
}

fn severity(label: &str) -> u8 {
    match label {
        "contradiction" => 5,
        "intent_code_drift" => 4,
        "possible_supersession" => 3,
        "scoped_variation" => 2,
        _ => 1,
    }
}

const MAX_RELATED_PER_CLAIM: usize = 3;

/// Tokens the comparison prompt's own instructions take.
const CONFLICT_OVERHEAD_TOKENS: usize = 1_200;

fn conflict_item(id: String, status: &str, side: &ClaimSide) -> ConflictItem {
    ConflictItem {
        id,
        status: status.into(),
        subject: side.subject.clone(),
        predicate: side.predicate.clone(),
        value: side.object_value.clone(),
        statement: side.statement.clone(),
        kind: side.kind.clone(),
        modality: side.modality.clone(),
        scope: side.scope.clone(),
        valid_from: side.valid_from.clone(),
        valid_to: side.valid_to.clone(),
    }
}

/// Classify one extraction batch against what is recorded.
pub(crate) async fn classify(
    model: &ModelService,
    context: RequestContext,
    project: Uuid,
    recorded: &[Recorded],
    fresh: &[Fresh],
) -> Classification {
    let tenant = *context.tenant_id.as_uuid();
    let mut out = Classification::default();
    let mut findings: Vec<Vec<(Other, Finding)>> = vec![Vec::new(); fresh.len()];
    // Pairs the model is asked about: (fresh index, other).
    let mut asked: Vec<(usize, Other)> = Vec::new();

    for (i, f) in fresh.iter().enumerate() {
        let words = content_words(&f.side);
        let mut related: Vec<(f32, Other)> = Vec::new();
        let mut consider =
            |other: Other, side: &ClaimSide, known: DateTime<Utc>, approved: bool| {
                if same_structure(&f.side, side) {
                    findings[i].push((
                        other,
                        structural(tenant, project, &f.side, side, known, approved),
                    ));
                } else if let Some(score) = relatedness(&f.side, &words, side) {
                    related.push((score, other));
                }
            };
        for (r, rec) in recorded.iter().enumerate() {
            consider(
                Other::Recorded(r),
                &rec.side,
                rec.known_at,
                rec.pending.is_none(),
            );
        }
        for (j, earlier) in fresh.iter().enumerate().take(i) {
            consider(Other::Fresh(j), &earlier.side, Utc::now(), false);
        }
        related.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
        for (_, other) in related.into_iter().take(MAX_RELATED_PER_CLAIM) {
            asked.push((i, other));
        }
    }

    // As many calls as the model's context window needs: pairs are grouped
    // so that the statements each call carries fit the budget.
    let budget_chars = korestra_model::chars_for_tokens(
        model
            .input_budget_tokens()
            .saturating_sub(CONFLICT_OVERHEAD_TOKENS),
    )
    .max(2_000);
    let side_of = |o: &Other| match o {
        Other::Recorded(r) => &recorded[*r].side,
        Other::Fresh(j) => &fresh[*j].side,
    };
    let cost = |side: &ClaimSide| {
        side.statement.len()
            + side.subject.len()
            + side.predicate.len()
            + value_text(&side.object_value).len()
            + 160
    };
    let mut chunks: Vec<Vec<(usize, Other)>> = Vec::new();
    {
        let mut current: Vec<(usize, Other)> = Vec::new();
        let mut seen_c: BTreeSet<usize> = BTreeSet::new();
        let mut seen_r: BTreeSet<Other> = BTreeSet::new();
        let mut used = 0usize;
        for (i, other) in &asked {
            let mut add = 0;
            if !seen_c.contains(i) {
                add += cost(&fresh[*i].side);
            }
            if !seen_r.contains(other) {
                add += cost(side_of(other));
            }
            if !current.is_empty() && used + add > budget_chars {
                chunks.push(std::mem::take(&mut current));
                seen_c.clear();
                seen_r.clear();
                used = 0;
                add = cost(&fresh[*i].side) + cost(side_of(other));
            }
            seen_c.insert(*i);
            seen_r.insert(*other);
            used += add;
            current.push((*i, *other));
        }
        if !current.is_empty() {
            chunks.push(current);
        }
    }
    // A chunk the provider still calls too long (its real window is smaller
    // than assumed) is split in half and asked again, down to one pair.
    let mut queue: std::collections::VecDeque<Vec<(usize, Other)>> = chunks.into();
    while let Some(asked) = queue.pop_front() {
        let mut candidates = Vec::new();
        let mut cand_ids: BTreeMap<usize, String> = BTreeMap::new();
        let mut related = Vec::new();
        let mut rel_ids: BTreeMap<Other, String> = BTreeMap::new();
        let mut pairs = Vec::new();
        for (i, other) in &asked {
            let cid = cand_ids
                .entry(*i)
                .or_insert_with(|| {
                    let id = format!("K{}", candidates.len() + 1);
                    candidates.push(conflict_item(id.clone(), "candidate", &fresh[*i].side));
                    id
                })
                .clone();
            let rid = rel_ids
                .entry(*other)
                .or_insert_with(|| {
                    let id = format!("N{}", related.len() + 1);
                    let (status, side) = match other {
                        Other::Recorded(r) => (
                            if recorded[*r].pending.is_some() {
                                "pending"
                            } else {
                                "approved"
                            },
                            &recorded[*r].side,
                        ),
                        Other::Fresh(j) => ("pending", &fresh[*j].side),
                    };
                    related.push(conflict_item(id.clone(), status, side));
                    id
                })
                .clone();
            pairs.push((cid, rid));
        }
        let request = ConflictRequest {
            context,
            purpose: "distill-conflicts".into(),
            candidates,
            related,
            pairs: pairs.clone(),
            policy_epoch: "1".into(),
            budget: Budget {
                max_total_cost_micros: 500_000_000,
            },
        };
        out.model_calls += 1;
        let result = model.run_conflict_classification(&request).await;
        if matches!(
            result,
            Err(korestra_model::GatewayError::ContextTooLong { .. })
        ) && asked.len() > 1
        {
            out.notes.push(format!(
                "{} comparisons did not fit the model's context window together; asked in two halves",
                asked.len()
            ));
            let mut left = asked;
            let right = left.split_off(left.len() / 2);
            queue.push_front(right);
            queue.push_front(left);
            continue;
        }
        let answered: Result<
            BTreeMap<(String, String), korestra_model::ConflictComparison>,
            String,
        > = result
            .map(|r| {
                r.comparisons
                    .into_iter()
                    .map(|c| ((c.candidate_id.clone(), c.related_id.clone()), c))
                    .collect()
            })
            .map_err(|e| e.to_string());
        if let Err(e) = &answered {
            out.notes.push(format!(
                "conflict comparison failed for {} pair(s): {e}",
                asked.len()
            ));
        }
        for ((i, other), key) in asked.iter().zip(pairs) {
            let finding = match &answered {
                Ok(map) => match map.get(&key) {
                    Some(c) => model_finding(
                        c,
                        match other {
                            Other::Recorded(r) => recorded[*r].pending.is_some(),
                            Other::Fresh(_) => true,
                        },
                    ),
                    None => Finding::Conflict {
                        label: "possible_supersession",
                        notes: vec![
                            "Automatic comparison failed: the model did not answer for this pair. Compare the two statements yourself.".into(),
                        ],
                        by_model: true,
                    },
                },
                Err(e) => Finding::Conflict {
                    label: "possible_supersession",
                    notes: vec![format!(
                        "Automatic comparison failed ({e}). Compare the two statements yourself."
                    )],
                    by_model: true,
                },
            };
            findings[*i].push((*other, finding));
        }
    }

    // The same words meaning another day are not the same statement: "by
    // the end of the month" read in November is not September's.
    // Asked about, never silently dropped or applied.
    for (i, f) in fresh.iter().enumerate() {
        for (o, finding) in findings[i].iter_mut() {
            if !matches!(finding, Finding::Same) {
                continue;
            }
            let other = match o {
                Other::Recorded(r) => &recorded[*r].side,
                Other::Fresh(j) => &fresh[*j].side,
            };
            if let (Some(now), Some(before)) = (&f.side.resolved_date, &other.resolved_date) {
                if now != before {
                    *finding = Finding::Conflict {
                        label: "possible_supersession",
                        notes: vec![format!(
                            "The same words now point to another date: the recorded statement \
                             was worked out to {before}, this one to {now}. Which date holds?"
                        )],
                        by_model: false,
                    };
                }
            }
        }
    }

    // Decide in order, so a claim is never queued against an earlier claim
    // of the batch that was itself dropped as a duplicate.
    let mut kept = vec![false; fresh.len()];
    for (i, f) in fresh.iter().enumerate() {
        let usable: Vec<&(Other, Finding)> = findings[i]
            .iter()
            .filter(|(o, _)| match o {
                Other::Fresh(j) => kept[*j],
                Other::Recorded(_) => true,
            })
            .collect();
        if usable.iter().any(|(_, f)| matches!(f, Finding::Same)) {
            out.verdicts.push(Verdict::Duplicate);
            continue;
        }
        kept[i] = true;
        let mut conflicts: Vec<(Other, &'static str, Vec<String>, bool)> = usable
            .iter()
            .filter_map(|(o, f)| match f {
                Finding::Conflict {
                    label,
                    notes,
                    by_model,
                } => Some((*o, *label, notes.clone(), *by_model)),
                _ => None,
            })
            .collect();
        if conflicts.is_empty() {
            let mut notes: Vec<String> = f
                .uncertainty
                .iter()
                .map(|u| format!("uncertain: {u}"))
                .collect();
            // Holds beside a recorded statement, each in its own scope: added,
            // and marked so — it is not asked about.
            let beside = usable.iter().find_map(|(o, f)| match f {
                Finding::Scoped => Some(match o {
                    Other::Recorded(r) => &recorded[*r].side,
                    Other::Fresh(j) => &fresh[*j].side,
                }),
                _ => None,
            });
            let beside_side = beside.map(|side| Box::new(side.clone()));
            let relationship = match beside {
                Some(side) => {
                    notes.insert(
                        0,
                        format!(
                            "Holds beside \"{}\" — each in its own scope.",
                            side.statement.trim()
                        ),
                    );
                    "scoped_compatible"
                }
                None => "new",
            };
            out.verdicts.push(Verdict::New {
                notes,
                relationship,
                beside: beside_side,
            });
            continue;
        }
        // The most serious disagreement is the one asked about; approved
        // memory before pending proposals, the engine before the model.
        let pending_of = |o: &Other| match o {
            Other::Recorded(r) => recorded[*r].pending.is_some(),
            Other::Fresh(_) => true,
        };
        conflicts.sort_by_key(|(o, label, _, by_model)| {
            (
                std::cmp::Reverse(severity(label)),
                pending_of(o),
                *by_model,
                *o,
            )
        });
        let (primary, relationship, mut notes, _) = conflicts[0].clone();
        for (o, label, _, _) in conflicts.iter().skip(1) {
            let side = match o {
                Other::Recorded(r) => &recorded[*r].side,
                Other::Fresh(j) => &fresh[*j].side,
            };
            notes.push(format!(
                "Also related ({label}): \"{}\"",
                side.statement.trim()
            ));
        }
        let (neighbor, neighbor_proposal) = match primary {
            Other::Recorded(r) => (recorded[r].side.clone(), recorded[r].pending),
            Other::Fresh(j) => {
                let mut side = fresh[j].side.clone();
                side.claim_id = Some(fresh[j].id);
                (side, Some(fresh[j].id))
            }
        };
        out.verdicts.push(Verdict::Conflict {
            relationship,
            neighbor: Box::new(neighbor),
            neighbor_proposal,
            notes,
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn side(subject: &str, predicate: &str, statement: &str) -> ClaimSide {
        ClaimSide {
            subject: subject.into(),
            predicate: predicate.into(),
            object_value: serde_json::Value::Null,
            statement: statement.into(),
            ..ClaimSide::none()
        }
    }

    #[test]
    fn labels_match_across_case_punctuation_and_articles() {
        assert_eq!(norm("The Orders-Database"), norm("orders database"));
        assert!(same_structure(
            &side("Orders database", "Engine", ""),
            &side("orders  database", "engine", "")
        ));
        assert!(!same_structure(
            &side("", "engine", ""),
            &side("", "engine", "")
        ));
    }

    /// Shared-mode e2e: the agent proposed several requirements
    /// of one service under the predicate "requirement"; read as one value,
    /// "invoices are GST compliant" contradicted "invoices are in INR and
    /// USD". A category is not an attribute: such pairs go to the model.
    #[test]
    fn a_category_predicate_is_not_one_value() {
        for predicate in [
            "requirement",
            "Requirements",
            "decision",
            "states",
            "fact",
            "rule",
        ] {
            assert!(
                !same_structure(
                    &side(
                        "Orion Ledger",
                        predicate,
                        "Every invoice must be GST compliant."
                    ),
                    &side(
                        "Orion Ledger",
                        predicate,
                        "Invoices can be issued in INR and USD."
                    )
                ),
                "{predicate}"
            );
        }
        let fresh = side(
            "Orion Ledger",
            "requirement",
            "Every invoice must be GST compliant.",
        );
        assert!(
            relatedness(
                &fresh,
                &content_words(&fresh),
                &side(
                    "Orion Ledger",
                    "requirement",
                    "Invoices can be issued in INR and USD."
                )
            )
            .is_some(),
            "still compared — by the model"
        );
        assert!(same_structure(
            &side("Orion Ledger", "invoice currencies", "INR and USD."),
            &side("Orion Ledger", "invoice currencies", "INR only.")
        ));
    }

    #[test]
    fn a_reworded_statement_about_the_same_thing_is_related_and_an_unrelated_one_is_not() {
        let fresh = side(
            "v2 launch",
            "release date",
            "The v2 launch slips to Monday.",
        );
        let words = content_words(&fresh);
        assert!(relatedness(
            &fresh,
            &words,
            &side("v2 release", "ships on", "The v2 release ships on Friday.")
        )
        .is_some());
        assert!(relatedness(
            &fresh,
            &words,
            &side(
                "invoice PDFs",
                "rendered with",
                "Invoice PDFs are rendered with wkhtmltopdf."
            )
        )
        .is_none());
        // One shared word is not enough.
        assert!(relatedness(
            &fresh,
            &words,
            &side("billing", "runs on", "Billing runs on Monday nights.")
        )
        .is_none());
    }
    fn recorded(statement: &str) -> Recorded {
        Recorded {
            side: side("default branch", "pipeline", statement),
            pending: None,
            known_at: Utc::now(),
        }
    }

    fn fresh(statement: &str) -> Fresh {
        Fresh {
            id: Uuid::new_v4(),
            side: side("test branch", "pipeline", statement),
            uncertainty: vec![],
        }
    }

    async fn classify_with(answer: serde_json::Value) -> Verdict {
        let model = ModelService::with_fixture_output(answer.to_string());
        let ctx = korestra_domain::RequestContext::new(
            korestra_domain::TenantId::new(),
            korestra_domain::PrincipalId::new(),
        );
        let out = classify(
            &model,
            ctx,
            Uuid::new_v4(),
            &[recorded(
                "The default branch pipeline runs the full test suite on every push.",
            )],
            &[fresh(
                "The test branch pipeline runs only the smoke tests on every push.",
            )],
        )
        .await;
        out.verdicts.into_iter().next().unwrap()
    }

    /// A "conflict" once reached Review whose own explanation
    /// said the two statements "are compatible and do not contradict". Two
    /// values that each hold in their own scope are not a disagreement: the
    /// statement is added, marked as a scoped variation.
    #[tokio::test]
    async fn a_scoped_variation_the_model_finds_is_added_not_asked_about() {
        let verdict = classify_with(serde_json::json!({
            "schema_version": "conflict-classification-v1",
            "comparisons": [{"candidate_id": "K1", "related_id": "N1",
                "relationship": "scoped_variation",
                "scope_comparison": "K1 is the test branch, N1 the default branch",
                "time_comparison": "both current",
                "reason": "They are compatible and do not contradict: K1 and N1 are about different branches.",
                "missing_information": [], "reviewer_question": ""}]
        }))
        .await;
        match verdict {
            Verdict::New {
                relationship,
                notes,
                beside,
            } => {
                assert_eq!(
                    beside.map(|b| b.statement),
                    Some(
                        "The default branch pipeline runs the full test suite on every push."
                            .to_string()
                    ),
                    "the statement it holds beside travels with it"
                );
                assert_eq!(relationship, "scoped_compatible");
                assert!(
                    notes.iter().any(|n| n.contains("default branch pipeline")),
                    "names what it holds beside: {notes:?}"
                );
            }
            other => panic!("not a conflict: {other:?}"),
        }
    }

    /// The comparison's own ids (K1, N1) meant nothing to the owner, and a
    /// conflict came with nine bullets.
    #[tokio::test]
    async fn a_conflicts_explanation_names_the_statements_and_stays_short() {
        let verdict = classify_with(serde_json::json!({
            "schema_version": "conflict-classification-v1",
            "comparisons": [{"candidate_id": "K1", "related_id": "N1",
                "relationship": "contradiction",
                "scope_comparison": "K1 and N1 name the same pipeline",
                "time_comparison": "both current",
                "reason": "N1 runs the full suite while K1 runs smoke tests only.",
                "missing_information": ["which branch", "when it changed", "who decided", "the CI file", "a ticket"],
                "reviewer_question": "Does K1 replace N1?"}]
        }))
        .await;
        match verdict {
            Verdict::Conflict { notes, .. } => {
                let all = notes.join(" | ");
                assert!(!all.contains("K1") && !all.contains("N1"), "{all}");
                assert!(all.contains("the new statement"), "{all}");
                assert!(all.contains("the recorded statement"), "{all}");
                assert!(notes.len() <= 5, "{} notes: {all}", notes.len());
            }
            other => panic!("a conflict: {other:?}"),
        }
    }
}
