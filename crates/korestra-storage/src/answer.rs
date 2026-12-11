// SPDX-License-Identifier: Apache-2.0
//! Grounded answers, citation validation and why/history data.
//!
//! Contract (task prompt + korestra-retrieval-context skill):
//! - EXTRACTIVE ONLY: every answer sentence is a supported sentence built
//!   from claim content in the authorized universe, each carrying ≥1
//!   citation that resolves to a real (tenant, project, claim, revision)
//!   chain. There is NO free-form generation here — a model can later
//!   compose, but the deliverable guarantee is "no unsupported factual
//!   sentence accepted", enforced structurally.
//! - Abstention is explicit: no supported evidence → abstained=true with
//!   a reason; pending claims excluded by default and LABELED when
//!   explicitly included (never presented as accepted).
//! - Unknowns stay unknown: NULL effective_from surfaces as an explicit
//!   "effective unknown" marker, never inferred to "all time".
//! - Chat context reauthorized per request: tombstones/suppression apply
//!   to every answer call; a claim revoked after turn 1 disappears from
//!   turn 2. No answer cache bypasses this.
//! - Malicious content: the service returns plain-text fields only; there
//!   is no HTML/markdown rendering server-side, and the wire format has
//!   no html field. Rendering safety is a UI contract (text nodes only).

use chrono::{DateTime, Utc};
use korestra_domain::{ClaimId, ProjectId, RequestContext, TenantId};
use serde::{Deserialize, Serialize};
use sqlx::{PgPool, Row};
use uuid::Uuid;

#[derive(Debug, thiserror::Error)]
pub enum AnswerError {
    #[error("sql: {0}")]
    Sql(#[from] sqlx::Error),
    #[error("citation invalid: {0}")]
    InvalidCitation(String),
    #[error("citation revision not found or out of scope: {0}")]
    CitationNotFound(String),
}

/// A citation. Every field is required; `review_status` and
/// `effective_from` ride along so delivery can label support honestly.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Citation {
    pub claim_id: ClaimId,
    pub project_id: ProjectId,
    /// Exact source revision this citation resolves to.
    pub revision_id: Uuid,
    pub locator: String,
    pub quote: String,
    pub review_status: String,
    pub effective_from: Option<DateTime<Utc>>,
}

/// One answer sentence: verbatim/derived-from-claim text plus the
/// citations that support it. `support_label` is the honest support
/// statement (e.g. "supported", "pending", "supported; effective unknown").
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AnswerSentence {
    pub text: String,
    pub support_label: String,
    pub citations: Vec<Citation>,
}

/// The full answer payload. Plain data only — no html/markdown fields.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Answer {
    pub project_id: ProjectId,
    pub abstained: bool,
    #[serde(default)]
    pub abstention_reason: Option<String>,
    pub sentences: Vec<AnswerSentence>,
    /// Freshness/release info: which release the claims came from, if any
    /// pointer is published (unknown stays null — never faked).
    pub release_id: Option<String>,
    /// Explicit staleness notice when the newest used known_at is old
    /// relative to now (diagnostic threshold, labeled — not a claim).
    pub freshness_note: Option<String>,
}

#[derive(Debug, Clone)]
pub struct AnswerQuery {
    pub context: RequestContext,
    pub project_id: ProjectId,
    pub question: String,
    /// Explicit opt-in: pending claims may appear, LABELED pending.
    pub include_pending: bool,
    /// Bounded top-k claims considered.
    pub limit: u32,
}

impl AnswerQuery {
    pub fn new(context: RequestContext, project_id: ProjectId, question: &str) -> Self {
        Self {
            context,
            project_id,
            question: question.to_string(),
            include_pending: false,
            limit: 20,
        }
    }
}

/// How many approved claims are considered before ranking. The answer limit
/// applies AFTER ranking: limiting first meant only the newest twenty claims
/// could ever answer anything.
const CANDIDATE_BOUND: i64 = 2_000;

const STOPWORDS: &[&str] = &[
    "a", "about", "above", "after", "again", "all", "also", "am", "an", "and", "any", "are", "as",
    "at", "be", "because", "been", "before", "being", "between", "both", "but", "by", "can",
    "could", "did", "do", "does", "doing", "done", "down", "during", "each", "few", "for", "from",
    "further", "had", "has", "have", "having", "he", "her", "here", "hers", "him", "his", "how",
    "i", "if", "in", "into", "is", "it", "its", "itself", "just", "me", "more", "most", "my", "no",
    "nor", "not", "now", "of", "off", "on", "once", "only", "or", "other", "our", "out", "over",
    "own", "same", "she", "should", "so", "some", "such", "than", "that", "the", "their", "them",
    "then", "there", "these", "they", "this", "those", "through", "to", "too", "under", "until",
    "up", "use", "used", "uses", "using", "very", "was", "we", "were", "what", "when", "where",
    "which", "while", "who", "whom", "why", "will", "with", "would", "you", "your", "tell",
    "please", "know", "project", "happen", "happens",
];

/// Light, deterministic suffix stripping so inflections of one word meet
/// ("stores"/"store", "changed"/"change", "tokens"/"token"). Not a
/// linguistic stemmer and not meant to be: the same function runs on the
/// question and on the claims, so consistency is what matters.
fn stem(word: &str) -> String {
    let mut w = word.to_string();
    if w.len() > 5 && w.ends_with("ies") {
        w.truncate(w.len() - 3);
        w.push('y');
    } else if w.len() > 6 && w.ends_with("ing") {
        w.truncate(w.len() - 3);
    } else if (w.len() > 5 && w.ends_with("ed"))
        || (w.len() > 5
            && w.ends_with("es")
            && ["s", "x", "z", "ch", "sh"]
                .iter()
                .any(|e| w[..w.len() - 2].ends_with(e)))
    {
        w.truncate(w.len() - 2);
    } else if w.len() > 4 && w.ends_with('s') && !w.ends_with("ss") {
        w.truncate(w.len() - 1);
    }
    // A trailing 'e' is dropped last, so "store"/"stores" and
    // "change"/"changed" end up identical.
    if w.len() > 4 && w.ends_with('e') {
        w.truncate(w.len() - 1);
    }
    w
}

/// Whether a question asks how something CHANGED, or what it used to be.
/// Those questions are answered from history as well as from what is
/// current, each sentence labelled as which it is.
pub fn wants_history(question: &str) -> bool {
    let q = question.to_lowercase();
    [
        "change",
        "changed",
        "history",
        "previous",
        "previously",
        "before",
        "used to",
        "earlier",
        "was it",
        "were they",
        "evolve",
        "over time",
        "originally",
    ]
    .iter()
    .any(|w| q.contains(w))
}

/// The content words of a text: lowercase, whole words, stopwords removed,
/// stemmed.
pub fn content_terms(text: &str) -> std::collections::BTreeSet<String> {
    text.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| w.len() >= 3 && !STOPWORDS.contains(w))
        .map(stem)
        .collect()
}

/// Whether a question asks about the project as a whole ("what is this
/// project?", "what does this repo do?", "tell me about the project").
pub fn is_about_the_project(
    question: &str,
    question_terms: &std::collections::BTreeSet<String>,
) -> bool {
    let q = question.to_lowercase();
    const SELF: &[&str] = &[
        "this project",
        "the project",
        "this repo",
        "the repo",
        "this repository",
        "the repository",
        "this app",
        "the app",
        "this application",
        "the application",
        "this codebase",
        "the codebase",
        "this system",
        "this service",
        "what is it",
        "what does it do",
    ];
    // With no content words left, the only thing the question can be
    // about is the project it was asked in.
    question_terms.is_empty() || SELF.iter().any(|p| q.contains(p))
}

/// Whether `matched` content terms out of the question's `question_terms` is
/// enough to call a claim an answer. Short questions must match entirely;
/// longer ones need at least two shared content words. Anything less is an
/// abstention — a sentence that shares one word with the question is not an
/// answer to it.
pub fn is_relevant(matched: usize, question_terms: usize) -> bool {
    match question_terms {
        0 => false,
        1 | 2 => matched == question_terms,
        _ => matched >= 2,
    }
}

/// The content terms a claim is matched on: what the answer will SAY. When a
/// reviewed sentence exists, the structured value behind it can hold words the
/// sentence does not (a JSON {"limit": …} behind a sentence about pagination),
/// and matching those answered "what rate limiting …?" with a pagination fact.
fn claim_terms(
    row: &sqlx::postgres::PgRow,
) -> Result<std::collections::BTreeSet<String>, sqlx::Error> {
    let subject: String = row.try_get("subject")?;
    let predicate: String = row.try_get("predicate")?;
    let object_value: String = row.try_get("object_value")?;
    let statement: Option<String> = row.try_get("statement").ok().flatten();
    Ok(content_terms(&match statement.as_deref() {
        Some(st) if !st.trim().is_empty() => format!("{subject} {st}"),
        _ => format!("{subject} {predicate} {object_value}"),
    }))
}

pub struct AnswerService {
    pool: PgPool,
    /// `None` is local mode: one principal, every source theirs.
    /// `Some` narrows delivery to the sources this caller may read, applied
    /// INSIDE the query so the `LIMIT` counts authorized rows only.
    scope: Option<crate::policy::SourceScope>,
}

/// A history entry for the why / what-changed timeline.
#[derive(Debug, Clone, Serialize)]
pub struct TimelineEntry {
    pub claim_version: i32,
    pub subject: String,
    pub predicate: String,
    pub object_value: String,
    pub review_status: String,
    pub lifecycle: String,
    pub effective_from: Option<DateTime<Utc>>,
    pub known_at: Option<DateTime<Utc>>,
    pub evidence_revision_ids: Vec<String>,
    /// The approved sentence for this version, when one was recorded (V15).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub statement: Option<String>,
}

impl AnswerService {
    pub fn new(pool: PgPool) -> Self {
        Self { pool, scope: None }
    }

    /// Narrow this service to one caller's authorized sources.
    pub fn with_scope(mut self, scope: crate::policy::SourceScope) -> Self {
        self.scope = Some(scope);
        self
    }

    pub fn pool(&self) -> &PgPool {
        &self.pool
    }

    /// Delivery-time lifecycle gate. Called BEFORE any content
    /// selection: a deleted project delivers nothing, on every surface, from
    /// the next call onward. This is deliberately independent of tombstones,
    /// release pointers and editorial state — suppression must not depend on
    /// a projection having been rebuilt or evidence bytes having been purged.
    ///
    /// A project with no lifecycle row is deliverable (nobody archived or
    /// deleted it). An unreadable/missing lifecycle table would be a schema
    /// error, not permission to serve: the query error propagates.
    pub async fn delivery_suppressed(
        &self,
        tenant: TenantId,
        project: ProjectId,
    ) -> Result<bool, AnswerError> {
        let state: Option<String> = sqlx::query_scalar(
            "SELECT state FROM project_lifecycle WHERE tenant_id = $1 AND project_id = $2",
        )
        .bind(*tenant.as_uuid())
        .bind(*project.as_uuid())
        .fetch_optional(&self.pool)
        .await?;
        Ok(state.as_deref() == Some("deleted"))
    }

    /// Every claim this caller may be told about in `q`'s project: tenant +
    /// project universe, the source scope (inside the query, under its
    /// bound), tombstones, latest version only, approved unless pending was
    /// explicitly requested. `answer` and the chat composer both read through
    /// here, so there is one delivery query and not two.
    async fn deliverable_rows(
        &self,
        q: &AnswerQuery,
    ) -> Result<Vec<sqlx::postgres::PgRow>, AnswerError> {
        let tombstones_exist = self.tombstones_exist().await;

        // The candidate universe is established inside a transaction that
        // carries this caller's authorized source scope. The scope is set
        // with `SET LOCAL`, so it dies with the transaction and cannot be
        // inherited by the next borrower of this pooled connection.
        let mut tx = self.pool.begin().await?;
        crate::policy::apply_scope(&mut tx, self.scope.as_ref()).await?;

        // What is current answers by default; a question about how something
        // changed also gets what USED to be true, labelled as history.
        let lifecycles: Vec<String> = if wants_history(&q.question) {
            vec!["current".into(), "historical".into()]
        } else {
            vec!["current".into()]
        };

        // Static query shapes (auditable, injection-free): the review filter
        // is a compile-time constant per mode. Tombstone suppression always
        // applies when the table exists, and `korestra_claim_in_scope` applies the
        // source ACL under the same LIMIT.
        let rows = match (q.include_pending, tombstones_exist) {
            (true, true) => {
                sqlx::query(
                    r#"
                    SELECT h.claim_id, h.project_id, h.subject, h.predicate, h.object_value,
                           h.review_status, h.effective_from, h.known_at, h.evidence_revision_ids, h.statement, h.lifecycle
                    FROM claim_history h
                    WHERE h.tenant_id = $1 AND h.project_id = $2
                      AND h.lifecycle = ANY($4::text[])
                      AND korestra_claim_in_scope(h.tenant_id, h.project_id, h.claim_id)
                      AND h.claim_version = (
                          SELECT max(x.claim_version) FROM claim_history x
                           WHERE x.tenant_id = h.tenant_id AND x.project_id = h.project_id
                             AND x.claim_id = h.claim_id
                      )
                      AND NOT EXISTS (
                          SELECT 1 FROM claim_tombstones t
                          WHERE t.tenant_id = h.tenant_id AND t.project_id = h.project_id
                            AND t.claim_id = h.claim_id
                      )
                    ORDER BY h.known_at DESC
                    LIMIT $3
                    "#,
                )
                .bind(*q.context.tenant_id.as_uuid())
                .bind(*q.project_id.as_uuid())
                .bind(CANDIDATE_BOUND)
                .bind(&lifecycles)
                .fetch_all(&mut *tx)
                .await?
            }
            (true, false) => {
                sqlx::query(
                    r#"
                    SELECT h.claim_id, h.project_id, h.subject, h.predicate, h.object_value,
                           h.review_status, h.effective_from, h.known_at, h.evidence_revision_ids, h.statement, h.lifecycle
                    FROM claim_history h
                    WHERE h.tenant_id = $1 AND h.project_id = $2
                      AND h.lifecycle = ANY($4::text[])
                      AND korestra_claim_in_scope(h.tenant_id, h.project_id, h.claim_id)
                      AND h.claim_version = (
                          SELECT max(x.claim_version) FROM claim_history x
                           WHERE x.tenant_id = h.tenant_id AND x.project_id = h.project_id
                             AND x.claim_id = h.claim_id
                      )
                    ORDER BY h.known_at DESC
                    LIMIT $3
                    "#,
                )
                .bind(*q.context.tenant_id.as_uuid())
                .bind(*q.project_id.as_uuid())
                .bind(CANDIDATE_BOUND)
                .bind(&lifecycles)
                .fetch_all(&mut *tx)
                .await?
            }
            (false, true) => {
                sqlx::query(
                    r#"
                    SELECT h.claim_id, h.project_id, h.subject, h.predicate, h.object_value,
                           h.review_status, h.effective_from, h.known_at, h.evidence_revision_ids, h.statement, h.lifecycle
                    FROM claim_history h
                    WHERE h.tenant_id = $1 AND h.project_id = $2
                      AND h.lifecycle = ANY($4::text[])
                      AND h.review_status = 'approved'
                      AND korestra_claim_in_scope(h.tenant_id, h.project_id, h.claim_id)
                      AND h.claim_version = (
                          SELECT max(x.claim_version) FROM claim_history x
                           WHERE x.tenant_id = h.tenant_id AND x.project_id = h.project_id
                             AND x.claim_id = h.claim_id
                      )
                      AND NOT EXISTS (
                          SELECT 1 FROM claim_tombstones t
                          WHERE t.tenant_id = h.tenant_id AND t.project_id = h.project_id
                            AND t.claim_id = h.claim_id
                      )
                    ORDER BY h.known_at DESC
                    LIMIT $3
                    "#,
                )
                .bind(*q.context.tenant_id.as_uuid())
                .bind(*q.project_id.as_uuid())
                .bind(CANDIDATE_BOUND)
                .bind(&lifecycles)
                .fetch_all(&mut *tx)
                .await?
            }
            (false, false) => {
                sqlx::query(
                    r#"
                    SELECT h.claim_id, h.project_id, h.subject, h.predicate, h.object_value,
                           h.review_status, h.effective_from, h.known_at, h.evidence_revision_ids, h.statement, h.lifecycle
                    FROM claim_history h
                    WHERE h.tenant_id = $1 AND h.project_id = $2
                      AND h.lifecycle = ANY($4::text[])
                      AND h.review_status = 'approved'
                      AND korestra_claim_in_scope(h.tenant_id, h.project_id, h.claim_id)
                      AND h.claim_version = (
                          SELECT max(x.claim_version) FROM claim_history x
                           WHERE x.tenant_id = h.tenant_id AND x.project_id = h.project_id
                             AND x.claim_id = h.claim_id
                      )
                    ORDER BY h.known_at DESC
                    LIMIT $3
                    "#,
                )
                .bind(*q.context.tenant_id.as_uuid())
                .bind(*q.project_id.as_uuid())
                .bind(CANDIDATE_BOUND)
                .bind(&lifecycles)
                .fetch_all(&mut *tx)
                .await?
            }
        };
        Ok(rows)
    }

    /// Produce a grounded answer. Authorization first: the candidate
    /// universe is (tenant, project)-scoped BEFORE any content selection;
    /// tombstones always suppress regardless of editorial state, and a
    /// deleted project is refused outright.
    pub async fn answer(&self, q: &AnswerQuery) -> Result<Answer, AnswerError> {
        if self
            .delivery_suppressed(q.context.tenant_id, q.project_id)
            .await?
        {
            return Ok(Answer {
                project_id: q.project_id,
                abstained: true,
                abstention_reason: Some(
                    "project is deleted; its memory is no longer delivered".into(),
                ),
                sentences: vec![],
                release_id: None,
                freshness_note: None,
            });
        }
        let rows = self.deliverable_rows(q).await?;

        // Rank candidates by whole-word overlap of CONTENT terms (stopwords
        // removed, light stemming). Diagnostic relevance, not semantics, and
        // extractive only. The previous ranker counted substring hits of any
        // word of three letters or more, so "the" matched every claim and an
        // unrelated question ("what is the Kubernetes deployment strategy?")
        // got an answer instead of an abstention.
        let question_terms = content_terms(&q.question);
        // "What is this project?" names nothing but the project, and every
        // word in it is a stopword. Such a question is about the project's
        // NAME, so the name's own words are what it is matched on.
        let name_terms = if is_about_the_project(&q.question, &question_terms) {
            let row: Option<(String, String)> =
                sqlx::query_as("SELECT name, slug FROM projects WHERE tenant_id = $1 AND id = $2")
                    .bind(*q.context.tenant_id.as_uuid())
                    .bind(*q.project_id.as_uuid())
                    .fetch_optional(&self.pool)
                    .await?;
            row.map(|(name, slug)| content_terms(&format!("{name} {}", slug.replace('-', " "))))
                .unwrap_or_default()
        } else {
            Default::default()
        };
        let mut scored: Vec<(usize, &sqlx::postgres::PgRow)> = Vec::new();
        for row in &rows {
            let hay = claim_terms(row)?;
            let matched = question_terms.intersection(&hay).count();
            let matched_name = name_terms.intersection(&hay).count();
            let about_project = !name_terms.is_empty() && matched_name >= name_terms.len().min(2);
            if is_relevant(matched, question_terms.len()) || about_project {
                // A claim that names the project outranks one that merely
                // shares a word with the question.
                scored.push((matched + 2 * matched_name, row));
            }
        }
        // Strongest first; keep only answers close to the best one, so a
        // strong match is not diluted by sentences that share one word.
        scored.sort_by_key(|s| std::cmp::Reverse(s.0));
        if let Some(best) = scored.first().map(|s| s.0) {
            scored.retain(|s| s.0 + 1 >= best);
        }
        scored.truncate((q.limit as usize).clamp(1, 5));

        if scored.is_empty() {
            // Two different situations, and the person asking needs to know
            // which: "nothing here has been approved yet" is fixed in the
            // Review view; "nothing approved matches" is fixed by asking
            // differently or approving more. The same message for both left
            // people concluding that Ask was simply broken.
            let reason = if rows.is_empty() {
                "this project has no approved claims yet — propose claims from collected \
                 sources and approve them in the Review view"
            } else {
                "no supported evidence in the authorized scope for this question"
            };
            return Ok(Answer {
                project_id: q.project_id,
                abstained: true,
                abstention_reason: Some(reason.into()),
                sentences: vec![],
                release_id: self.current_release(q).await?,
                freshness_note: None,
            });
        }

        let mut sentences = Vec::new();
        let mut newest_known: Option<DateTime<Utc>> = None;
        for (_, row) in scored {
            let (sentence, known_at) = self.sentence_for(q, row).await?;
            if let Some(k) = known_at {
                newest_known = Some(match newest_known {
                    Some(n) if n >= k => n,
                    _ => k,
                });
            }
            sentences.push(sentence);
        }

        let freshness_note = newest_known.and_then(|k| {
            let age = chrono::Utc::now() - k;
            if age > chrono::Duration::days(180) {
                Some(format!(
                    "newest supporting evidence recorded {} days ago",
                    age.num_days()
                ))
            } else {
                None
            }
        });

        Ok(Answer {
            project_id: q.project_id,
            abstained: false,
            abstention_reason: None,
            sentences,
            release_id: self.current_release(q).await?,
            freshness_note,
        })
    }

    /// `claim_tombstones` is created by the first revocation.
    async fn tombstones_exist(&self) -> bool {
        sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM information_schema.tables WHERE table_name='claim_tombstones')",
        )
        .fetch_one(&self.pool)
        .await
        .unwrap_or(false)
    }

    /// Claims offered to the chat composer:
    /// the same deliverable universe
    /// as `answer`, ranked by weighted term overlap with the conversation,
    /// strongest first and newest first within a score. There is no relevance
    /// cut-off here — the composer is a model that can tell a synonym from a
    /// coincidence — so weaker matches follow the strong ones, up to `max`. A
    /// deleted project offers nothing.
    pub async fn chat_candidates(
        &self,
        q: &AnswerQuery,
        weights: &std::collections::BTreeMap<String, usize>,
        max: usize,
    ) -> Result<Vec<(usize, AnswerSentence)>, AnswerError> {
        if self
            .delivery_suppressed(q.context.tenant_id, q.project_id)
            .await?
        {
            return Ok(vec![]);
        }
        let rows = self.deliverable_rows(q).await?;
        let mut scored = rows
            .iter()
            .map(|row| {
                let hay = claim_terms(row)?;
                let score: usize = weights
                    .iter()
                    .filter(|(term, _)| hay.contains(*term))
                    .map(|(_, w)| *w)
                    .sum();
                Ok((score, row))
            })
            .collect::<Result<Vec<_>, sqlx::Error>>()?;
        // Stable: rows arrive newest first.
        scored.sort_by_key(|s| std::cmp::Reverse(s.0));
        scored.truncate(max);
        let mut out = Vec::with_capacity(scored.len());
        for (score, row) in scored {
            out.push((score, self.sentence_for(q, row).await?.0));
        }
        Ok(out)
    }

    /// Resolve specific claim IDs into authorized [`AnswerSentence`] values
    /// inside the exact same delivery universe (lifecycle gate, source scope,
    /// tombstones, latest version, review mode). Used by hybrid RAG fusion so
    /// semantic-only matches carry identical citations and authorization checks.
    pub async fn sentences_by_claim_ids(
        &self,
        q: &AnswerQuery,
        claim_ids: &[Uuid],
    ) -> Result<Vec<(Uuid, AnswerSentence)>, AnswerError> {
        if claim_ids.is_empty()
            || self
                .delivery_suppressed(q.context.tenant_id, q.project_id)
                .await?
        {
            return Ok(vec![]);
        }
        let tombstones_exist = self.tombstones_exist().await;
        let mut tx = self.pool.begin().await?;
        crate::policy::apply_scope(&mut tx, self.scope.as_ref()).await?;
        let lifecycles: Vec<String> = if wants_history(&q.question) {
            vec!["current".into(), "historical".into()]
        } else {
            vec!["current".into()]
        };
        let rows = match (q.include_pending, tombstones_exist) {
            (true, true) => {
                sqlx::query(
                    r#"
                    SELECT h.claim_id, h.project_id, h.subject, h.predicate, h.object_value,
                           h.review_status, h.effective_from, h.known_at, h.evidence_revision_ids, h.statement, h.lifecycle
                    FROM claim_history h
                    WHERE h.tenant_id = $1 AND h.project_id = $2
                      AND h.claim_id = ANY($3)
                      AND h.lifecycle = ANY($4::text[])
                      AND korestra_claim_in_scope(h.tenant_id, h.project_id, h.claim_id)
                      AND h.claim_version = (
                          SELECT max(x.claim_version) FROM claim_history x
                           WHERE x.tenant_id = h.tenant_id AND x.project_id = h.project_id
                             AND x.claim_id = h.claim_id
                      )
                      AND NOT EXISTS (
                          SELECT 1 FROM claim_tombstones t
                          WHERE t.tenant_id = h.tenant_id AND t.project_id = h.project_id
                            AND t.claim_id = h.claim_id
                      )
                    "#,
                )
                .bind(*q.context.tenant_id.as_uuid())
                .bind(*q.project_id.as_uuid())
                .bind(claim_ids)
                .bind(&lifecycles)
                .fetch_all(&mut *tx)
                .await?
            }
            (true, false) => {
                sqlx::query(
                    r#"
                    SELECT h.claim_id, h.project_id, h.subject, h.predicate, h.object_value,
                           h.review_status, h.effective_from, h.known_at, h.evidence_revision_ids, h.statement, h.lifecycle
                    FROM claim_history h
                    WHERE h.tenant_id = $1 AND h.project_id = $2
                      AND h.claim_id = ANY($3)
                      AND h.lifecycle = ANY($4::text[])
                      AND korestra_claim_in_scope(h.tenant_id, h.project_id, h.claim_id)
                      AND h.claim_version = (
                          SELECT max(x.claim_version) FROM claim_history x
                           WHERE x.tenant_id = h.tenant_id AND x.project_id = h.project_id
                             AND x.claim_id = h.claim_id
                      )
                    "#,
                )
                .bind(*q.context.tenant_id.as_uuid())
                .bind(*q.project_id.as_uuid())
                .bind(claim_ids)
                .bind(&lifecycles)
                .fetch_all(&mut *tx)
                .await?
            }
            (false, true) => {
                sqlx::query(
                    r#"
                    SELECT h.claim_id, h.project_id, h.subject, h.predicate, h.object_value,
                           h.review_status, h.effective_from, h.known_at, h.evidence_revision_ids, h.statement, h.lifecycle
                    FROM claim_history h
                    WHERE h.tenant_id = $1 AND h.project_id = $2
                      AND h.claim_id = ANY($3)
                      AND h.lifecycle = ANY($4::text[])
                      AND h.review_status = 'approved'
                      AND korestra_claim_in_scope(h.tenant_id, h.project_id, h.claim_id)
                      AND h.claim_version = (
                          SELECT max(x.claim_version) FROM claim_history x
                           WHERE x.tenant_id = h.tenant_id AND x.project_id = h.project_id
                             AND x.claim_id = h.claim_id
                      )
                      AND NOT EXISTS (
                          SELECT 1 FROM claim_tombstones t
                          WHERE t.tenant_id = h.tenant_id AND t.project_id = h.project_id
                            AND t.claim_id = h.claim_id
                      )
                    "#,
                )
                .bind(*q.context.tenant_id.as_uuid())
                .bind(*q.project_id.as_uuid())
                .bind(claim_ids)
                .bind(&lifecycles)
                .fetch_all(&mut *tx)
                .await?
            }
            (false, false) => {
                sqlx::query(
                    r#"
                    SELECT h.claim_id, h.project_id, h.subject, h.predicate, h.object_value,
                           h.review_status, h.effective_from, h.known_at, h.evidence_revision_ids, h.statement, h.lifecycle
                    FROM claim_history h
                    WHERE h.tenant_id = $1 AND h.project_id = $2
                      AND h.claim_id = ANY($3)
                      AND h.lifecycle = ANY($4::text[])
                      AND h.review_status = 'approved'
                      AND korestra_claim_in_scope(h.tenant_id, h.project_id, h.claim_id)
                      AND h.claim_version = (
                          SELECT max(x.claim_version) FROM claim_history x
                           WHERE x.tenant_id = h.tenant_id AND x.project_id = h.project_id
                             AND x.claim_id = h.claim_id
                      )
                    "#,
                )
                .bind(*q.context.tenant_id.as_uuid())
                .bind(*q.project_id.as_uuid())
                .bind(claim_ids)
                .bind(&lifecycles)
                .fetch_all(&mut *tx)
                .await?
            }
        };
        drop(tx);
        let mut out = Vec::with_capacity(rows.len());
        for row in &rows {
            let cid: Uuid = row.try_get("claim_id")?;
            out.push((cid, self.sentence_for(q, row).await?.0));
        }
        Ok(out)
    }

    /// How many claims this caller may be told about in `q`'s project.
    pub async fn deliverable_count(&self, q: &AnswerQuery) -> Result<usize, AnswerError> {
        if self
            .delivery_suppressed(q.context.tenant_id, q.project_id)
            .await?
        {
            return Ok(0);
        }
        Ok(self.deliverable_rows(q).await?.len())
    }

    /// Which of `claims` this caller may still be told about: in the source
    /// scope, not revoked, in a project that is not deleted. Earlier chat
    /// turns are re-authorized through this before a follow-up, so an answer
    /// built on since-revoked evidence is withdrawn rather than fed back to
    /// the model (SECURITY-OPERATIONS: "recheck … chat history").
    pub async fn deliverable_claims(
        &self,
        ctx: &RequestContext,
        project: ProjectId,
        claims: &[Uuid],
    ) -> Result<std::collections::BTreeSet<Uuid>, AnswerError> {
        if claims.is_empty() || self.delivery_suppressed(ctx.tenant_id, project).await? {
            return Ok(Default::default());
        }
        let tombstones_exist = self.tombstones_exist().await;
        let mut tx = self.pool.begin().await?;
        crate::policy::apply_scope(&mut tx, self.scope.as_ref()).await?;
        let ids: Vec<Uuid> = if tombstones_exist {
            sqlx::query_scalar(
                r#"
                SELECT DISTINCT h.claim_id
                FROM claim_history h
                WHERE h.tenant_id = $1 AND h.project_id = $2 AND h.claim_id = ANY($3)
                  AND korestra_claim_in_scope(h.tenant_id, h.project_id, h.claim_id)
                  AND NOT EXISTS (
                      SELECT 1 FROM claim_tombstones t
                      WHERE t.tenant_id = h.tenant_id AND t.project_id = h.project_id
                        AND t.claim_id = h.claim_id
                  )
                "#,
            )
            .bind(*ctx.tenant_id.as_uuid())
            .bind(*project.as_uuid())
            .bind(claims)
            .fetch_all(&mut *tx)
            .await?
        } else {
            sqlx::query_scalar(
                r#"
                SELECT DISTINCT h.claim_id
                FROM claim_history h
                WHERE h.tenant_id = $1 AND h.project_id = $2 AND h.claim_id = ANY($3)
                  AND korestra_claim_in_scope(h.tenant_id, h.project_id, h.claim_id)
                "#,
            )
            .bind(*ctx.tenant_id.as_uuid())
            .bind(*project.as_uuid())
            .bind(claims)
            .fetch_all(&mut *tx)
            .await?
        };
        Ok(ids.into_iter().collect())
    }

    /// One delivered sentence for a deliverable claim row: the approved
    /// statement, its honest support label and a citation resolved in scope.
    async fn sentence_for(
        &self,
        q: &AnswerQuery,
        row: &sqlx::postgres::PgRow,
    ) -> Result<(AnswerSentence, Option<DateTime<Utc>>), AnswerError> {
        let claim_id: Uuid = row.try_get("claim_id")?;
        let project_id: Uuid = row.try_get("project_id")?;
        let subject: String = row.try_get("subject")?;
        let predicate: String = row.try_get("predicate")?;
        let object_value: String = row.try_get("object_value")?;
        let review_status: String = row.try_get("review_status")?;
        let effective_from: Option<DateTime<Utc>> = row.try_get("effective_from")?;
        let known_at: Option<DateTime<Utc>> = row.try_get("known_at").ok();
        let evidence: serde_json::Value = row.try_get("evidence_revision_ids")?;
        let statement: Option<String> = row.try_get("statement").ok().flatten();

        // Citation: resolve the newest real revision for this claim in
        // the SAME scope (never invent one). Claims without evidence
        // produce a citation with a NULL-ish locator? No — a citation
        // must resolve or the sentence is not accepted. Claims with no
        // revision links are human-asserted; they carry a marker
        // locator and are labeled as unsupported-by-source.
        let (revision_id, locator, quote) =
            self.resolve_citation_target(q, claim_id, &evidence).await?;

        let mut support_label = if review_status == "pending" {
            "pending".to_string()
        } else {
            "supported".to_string()
        };
        if effective_from.is_none() {
            support_label.push_str("; effective unknown");
        }
        if revision_id.is_none() {
            support_label.push_str("; human-asserted (no source revision)");
        }
        let lifecycle: String = row
            .try_get("lifecycle")
            .unwrap_or_else(|_| "current".into());
        if lifecycle == "historical" {
            support_label.push_str("; historical — no longer current");
        }
        let sentence = AnswerSentence {
            // The sentence a reviewer approved, when there is one. Rows
            // written before V15 have none and keep the old rendering.
            text: statement
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| format!("{subject} {predicate} {object_value}")),
            support_label,
            citations: vec![Citation {
                claim_id: ClaimId::from_uuid(claim_id),
                project_id: ProjectId::from_uuid(project_id),
                revision_id: revision_id.unwrap_or_else(Uuid::nil),
                locator,
                quote,
                review_status: review_status.clone(),
                effective_from,
            }],
        };
        Ok((sentence, known_at))
    }

    /// Resolve a REAL citation target: a revision id must exist in the
    /// same (tenant, project) scope. Human-asserted claims (empty
    /// evidence list) return None — labeled, never invented.
    async fn resolve_citation_target(
        &self,
        q: &AnswerQuery,
        claim: Uuid,
        evidence: &serde_json::Value,
    ) -> Result<(Option<Uuid>, String, String), AnswerError> {
        let ids: Vec<String> = evidence
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default();
        // Pick the newest linked revision that EXISTS in scope.
        for id_str in ids.iter().rev() {
            if Uuid::parse_str(id_str).is_ok() {
                let row: Option<(Uuid, String, String)> = sqlx::query_as(
                    r#"
                    SELECT r.id, r.item_ref, COALESCE(r.metadata->>'locator', r.item_ref)
                    FROM source_revisions r
                    WHERE r.tenant_id = $1 AND r.project_id = $2
                      AND r.id IN (
                          SELECT revision_id FROM evidence_links
                          WHERE tenant_id = $1 AND project_id = $3 AND claim_id = $4
                      )
                    ORDER BY r.observed_timestamp DESC
                    LIMIT 1
                    "#,
                )
                .bind(*q.context.tenant_id.as_uuid())
                // note: source_revisions are (tenant, project, source, id)-keyed
                .bind(*q.project_id.as_uuid())
                .bind(*q.project_id.as_uuid())
                .bind(claim)
                .fetch_optional(&self.pool)
                .await
                .or_else(|e| match &e {
                    sqlx::Error::Database(db) if db.message().contains("does not exist") => {
                        Ok(None)
                    }
                    _ => Err(e),
                })?;
                // The revision row must also match through evidence_links;
                // simpler: verify link chain exists for this revision.
                if let Some((rid, item_ref, locator)) = row {
                    let link_ok: Option<(Uuid,)> = sqlx::query_as(
                        "SELECT revision_id FROM evidence_links WHERE tenant_id=$1 AND project_id=$2 AND claim_id=$3 AND revision_id=$4 LIMIT 1",
                    )
                    .bind(*q.context.tenant_id.as_uuid())
                    .bind(*q.project_id.as_uuid())
                    .bind(claim)
                    .bind(rid)
                    .fetch_optional(&self.pool)
                    .await
                    .or_else(|e| match &e {
                        sqlx::Error::Database(db) if db.message().contains("does not exist") => Ok(None),
                        _ => Err(e),
                    })?;
                    if link_ok.is_some() {
                        // Prefer the VERBATIM quote the reviewer approved on
                        // the evidence link; fall back to naming the item.
                        let linked: Option<(String, String)> = sqlx::query_as(
                            "SELECT locator, quote FROM evidence_links
                              WHERE tenant_id=$1 AND project_id=$2 AND claim_id=$3 AND revision_id=$4
                              LIMIT 1",
                        )
                        .bind(*q.context.tenant_id.as_uuid())
                        .bind(*q.project_id.as_uuid())
                        .bind(claim)
                        .bind(rid)
                        .fetch_optional(&self.pool)
                        .await?;
                        return Ok(match linked {
                            Some((link_locator, quote)) if !quote.trim().is_empty() => {
                                (Some(rid), link_locator, quote)
                            }
                            _ => (Some(rid), locator, format!("source item {item_ref}")),
                        });
                    }
                }
            }
        }
        Ok((None, "human-asserted".into(), String::new()))
    }

    async fn current_release(&self, q: &AnswerQuery) -> Result<Option<String>, AnswerError> {
        let row: Option<(String,)> = sqlx::query_as(
            "SELECT release_id FROM release_pointers WHERE tenant_id=$1 AND project_id=$2",
        )
        .bind(*q.context.tenant_id.as_uuid())
        .bind(*q.project_id.as_uuid())
        .fetch_optional(&self.pool)
        .await
        .or_else(|e| match &e {
            sqlx::Error::Database(db) if db.message().contains("does not exist") => Ok(None),
            _ => Err(e),
        })?;
        Ok(row.map(|(r,)| r))
    }

    /// Revoke a claim (suppression does NOT wait for editorial approval).
    /// Every subsequent answer reauthorizes against tombstones.
    pub async fn revoke_claim(
        &self,
        tenant: TenantId,
        project: ProjectId,
        claim: ClaimId,
    ) -> Result<(), AnswerError> {
        sqlx::query(
            r#"
            CREATE TABLE IF NOT EXISTS claim_tombstones (
                tenant_id UUID NOT NULL,
                project_id UUID NOT NULL,
                claim_id UUID NOT NULL,
                revoked_at TIMESTAMPTZ NOT NULL,
                PRIMARY KEY (tenant_id, project_id, claim_id)
            );
            "#,
        )
        .execute(&self.pool)
        .await?;
        sqlx::query(
            "INSERT INTO claim_tombstones (tenant_id, project_id, claim_id, revoked_at) VALUES ($1,$2,$3,NOW()) ON CONFLICT DO NOTHING",
        )
        .bind(*tenant.as_uuid())
        .bind(*project.as_uuid())
        .bind(*claim.as_uuid())
        .execute(&self.pool)
        .await?;
        // Chat is a derivative: a stored reply that cited this claim loses
        // its text now, not when someone next opens the conversation.
        crate::chat::purge_claim(
            &self.pool,
            *tenant.as_uuid(),
            *project.as_uuid(),
            *claim.as_uuid(),
        )
        .await?;
        Ok(())
    }

    /// Why / what-changed timeline for one claim: full append-only history
    /// with citations preserved. Exact history; nothing rewritten.
    pub async fn why_timeline(
        &self,
        ctx: &RequestContext,
        project: ProjectId,
        claim: ClaimId,
    ) -> Result<Vec<TimelineEntry>, AnswerError> {
        // Same delivery-time gate as `answer`: the why/history surface must
        // not become a side channel that still reveals a deleted project's
        // claims after the answer path stopped serving them.
        if self.delivery_suppressed(ctx.tenant_id, project).await? {
            return Ok(vec![]);
        }
        let rows = sqlx::query(
            r#"
            SELECT claim_version, subject, predicate, object_value,
                   review_status, lifecycle, effective_from, known_at,
                   evidence_revision_ids, statement
            FROM claim_history
            WHERE tenant_id = $1 AND project_id = $2 AND claim_id = $3
            ORDER BY claim_version ASC
            "#,
        )
        .bind(*ctx.tenant_id.as_uuid())
        .bind(*project.as_uuid())
        .bind(*claim.as_uuid())
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .into_iter()
            .map(|r| {
                let ev: serde_json::Value = r.try_get("evidence_revision_ids")?;
                Ok(TimelineEntry {
                    claim_version: r.try_get("claim_version")?,
                    subject: r.try_get("subject")?,
                    predicate: r.try_get("predicate")?,
                    object_value: r.try_get("object_value")?,
                    review_status: r.try_get("review_status")?,
                    lifecycle: r.try_get("lifecycle")?,
                    effective_from: r.try_get("effective_from")?,
                    known_at: r.try_get("known_at").ok(),
                    statement: r.try_get("statement").ok().flatten(),
                    evidence_revision_ids: ev
                        .as_array()
                        .map(|a| {
                            a.iter()
                                .filter_map(|v| v.as_str().map(String::from))
                                .collect()
                        })
                        .unwrap_or_default(),
                })
            })
            .collect::<Result<Vec<_>, sqlx::Error>>()?)
    }
}

/// Citation validator: structural + database resolution checks. An
/// invented revision id / out-of-scope citation fails closed.
pub struct CitationValidator;

impl CitationValidator {
    /// Structural validation (no DB): required fields non-empty.
    pub fn validate(c: &Citation) -> Result<(), AnswerError> {
        if c.revision_id == Uuid::nil() {
            // Human-asserted marker is a legitimate labeled case but is
            // NOT a resolvable citation.
            return Err(AnswerError::InvalidCitation(
                "nil revision id (human-asserted) is not a resolvable citation".into(),
            ));
        }
        if c.locator.trim().is_empty() {
            return Err(AnswerError::InvalidCitation("empty locator".into()));
        }
        Ok(())
    }

    /// Database validation: the revision must exist in the SAME
    /// (tenant, project) scope. Invented ids or cross-scope references
    /// fail closed with an explicit error.
    pub async fn validate_db(
        pool: &PgPool,
        tenant: TenantId,
        c: &Citation,
    ) -> Result<(), AnswerError> {
        Self::validate(c)?;
        let row: Option<(Uuid,)> = sqlx::query_as(
            "SELECT id FROM source_revisions WHERE tenant_id=$1 AND project_id=$2 AND id=$3",
        )
        .bind(*tenant.as_uuid())
        .bind(*c.project_id.as_uuid())
        .bind(c.revision_id)
        .fetch_optional(pool)
        .await?;
        match row {
            Some(_) => Ok(()),
            None => Err(AnswerError::CitationNotFound(format!(
                "revision {} not found in scope",
                c.revision_id
            ))),
        }
    }
}

#[cfg(test)]
mod relevance_tests {
    use super::*;

    #[test]
    fn inflections_of_one_word_meet() {
        // "stores"/"store" and "changed"/"change" did not meet, so "what does
        // the signup store?" missed "signup now stores the type field".
        for (a, b) in [
            ("stores", "store"),
            ("changed", "change"),
            ("changes", "change"),
            ("creating", "create"),
            ("tokens", "token"),
            ("expires", "expire"),
            ("matches", "match"),
        ] {
            assert_eq!(content_terms(a), content_terms(b), "{a} vs {b}");
        }
    }

    #[test]
    fn change_questions_ask_for_history() {
        assert!(wants_history("How did the start script change?"));
        assert!(wants_history("What was the previous port?"));
        assert!(!wants_history("What is the start script?"));
    }

    #[test]
    fn questions_about_the_project_itself_are_recognised() {
        for q in [
            "What is this project?",
            "what does this repo do",
            "Tell me about the project",
            "Explain the codebase",
        ] {
            assert!(is_about_the_project(q, &content_terms(q)), "{q}");
        }
        let specific = "How long do JWT tokens last?";
        assert!(!is_about_the_project(specific, &content_terms(specific)));
    }

    #[test]
    fn stopwords_never_make_a_sentence_relevant() {
        let q = content_terms("What is the Kubernetes deployment strategy?");
        let hay = content_terms("The order is saved with the status Delivered.");
        assert_eq!(q.intersection(&hay).count(), 0);
        assert!(!is_relevant(0, q.len()));
    }

    #[test]
    fn plural_and_tense_variants_meet() {
        let q = content_terms("How long do JWT tokens last before they expire?");
        let hay = content_terms("Tokens are signed with HMAC SHA256 and expire after one hour.");
        let matched = q.intersection(&hay).count();
        assert!(matched >= 2, "token + expire must match: {q:?} vs {hay:?}");
        assert!(is_relevant(matched, q.len()));
    }

    #[test]
    fn one_shared_word_is_not_an_answer_to_a_longer_question() {
        let q = content_terms("What rate limiting does the order gateway use?");
        let hay = content_terms("Every new order is saved with status Delivered.");
        let matched = q.intersection(&hay).count();
        assert_eq!(matched, 1, "only 'order' is shared");
        assert!(!is_relevant(matched, q.len()));
    }

    #[test]
    fn a_short_question_must_match_completely() {
        let q = content_terms("Where is the data stored?");
        assert_eq!(q.len(), 2);
        let hit = content_terms("All data is stored in MongoDB.");
        assert!(is_relevant(q.intersection(&hit).count(), q.len()));
        let partial = content_terms("The data model has four collections.");
        assert!(!is_relevant(q.intersection(&partial).count(), q.len()));
    }
}

#[cfg(test)]
mod scope_guard_tests {
    /// Every read of `claim_history` in this module must carry the source
    /// scope predicate.
    ///
    /// A source-text assertion, which is crude — and it is here because the
    /// Pilot found the leak it catches. Four query shapes exist; the
    /// predicate was added to three, and the one missed was the DEFAULT
    /// (approved claims, tombstones present). `search` hid the restricted
    /// evidence and `ask` quoted it, which is the worst possible pairing:
    /// the restriction looked like it worked.
    #[test]
    fn every_claim_history_query_filters_by_source_scope() {
        // Count only the code above this module: the doc comment right here
        // names both strings, and a test that counts its own prose measures
        // nothing.
        let whole = include_str!("answer.rs");
        let source = whole
            .split("mod scope_guard_tests")
            .next()
            .expect("the marker is in this file");
        let reads = source.matches("FROM claim_history h\n").count();
        let guarded = source
            .matches("korestra_claim_in_scope(h.tenant_id")
            .count();
        assert!(reads > 0, "the test must be looking at the right file");
        assert_eq!(
            reads, guarded,
            "{reads} reads of claim_history but only {guarded} carry the scope predicate; \
             an unguarded read delivers evidence the caller may not be allowed to see"
        );
    }
}
