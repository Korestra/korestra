// SPDX-License-Identifier: Apache-2.0
//! Distillation: collected source text → PENDING review proposals.
//!
//! The missing step. Collection stored hundreds of revisions and nothing ever
//! read them, so the review queue stayed empty and every question abstained.
//! This module is the bridge, and it is deliberately narrow:
//!
//! * It **proposes**. Every extracted assertion becomes an OPEN proposal in
//!   the review queue. Nothing here writes `claims` or `claim_history`; only
//!   a human decision publishes (see `review::publish_decision`).
//! * It **never sends a credential to a model.** Each revision is screened on
//!   its own, and a secret-shaped one is withheld and recorded as skipped.
//! * It **cites verbatim or not at all.** The model gateway refuses any quote
//!   that is not character-for-character in the revision text supplied, and
//!   any revision id that was not supplied.
//! * It is **idempotent**. `revision_distillations` records every revision it
//!   has handled; a re-run offers only new or previously failed revisions.

use std::collections::{BTreeMap, BTreeSet};

use korestra_domain::{PrincipalId, RequestContext, TenantId};
use korestra_model::{Budget, ExtractionRequest, ModelService};
use serde::Serialize;
use sqlx::{PgPool, Row};
use uuid::Uuid;

use crate::review::{ClaimSide, EvidenceRef, ProposalStatus, ReviewProposal};

/// Bounds on one distillation pass. Every call to a model costs money and
/// time, so a pass is bounded by default rather than by the size of the
/// corpus.
#[derive(Debug, Clone, Copy)]
pub struct DistillLimits {
    /// Revisions read by the model in one pass, shared out evenly across
    /// the project's sources.
    pub max_revisions: usize,
    /// Revisions per model call.
    pub batch_revisions: usize,
    /// Characters per model call (a soft cap; one oversized revision is
    /// truncated rather than skipped, and the quote check still applies).
    pub batch_chars: usize,
    /// A revision whose reading FAILED is offered again only this long after
    /// the failure. 0 for a person asking (retry now); the worker waits, so a
    /// slow or unreachable model is not called again on every tick.
    pub retry_failed_after_secs: i64,
    /// Publish, at the end of the pass, every open proposal that conflicts
    /// with nothing. The
    /// product paths set it from `KORESTRA_AUTO_APPROVE` (on unless turned off);
    /// the default is off so a caller has to ask for publication.
    pub auto_publish: bool,
}

impl DistillLimits {
    /// The collection worker's bounds: failures wait 15 minutes.
    pub fn worker() -> Self {
        Self {
            retry_failed_after_secs: 15 * 60,
            auto_publish: crate::inbox::auto_approve_enabled(),
            ..Self::default()
        }
    }
}

impl Default for DistillLimits {
    fn default() -> Self {
        Self {
            max_revisions: 60,
            batch_revisions: 8,
            batch_chars: 9_000,
            retry_failed_after_secs: 0,
            auto_publish: false,
        }
    }
}

#[derive(Debug, Default, Clone, Serialize)]
pub struct DistillReport {
    pub revisions_examined: usize,
    pub revisions_sent: usize,
    pub skipped_no_text: usize,
    /// New revisions whose text is what was already read (a status or
    /// assignee change, a new changelog entry): kept as references only.
    pub skipped_unchanged: usize,
    pub skipped_secret: usize,
    /// Lines replaced because they looked like credentials; the rest of each
    /// item was still read.
    pub lines_withheld: usize,
    pub failed: usize,
    pub proposals_created: usize,
    /// Of those, proposals that disagree with something recorded and need
    /// the reviewer to say which is correct.
    pub conflicts_found: usize,
    pub duplicates_ignored: usize,
    /// Statements a person already rejected, found again and not proposed.
    pub previously_rejected: usize,
    /// Proposals published at the end of the pass because they conflict
    /// with nothing.
    pub auto_published: usize,
    /// Uploads recorded as revisions at the start of this pass.
    pub uploads_recorded: usize,
    pub claims_dropped: usize,
    /// Items the model found are not about this project, set aside.
    pub not_about_project: usize,
    pub model_calls: usize,
    pub model: Option<String>,
    /// Human-readable notes: why a batch failed, what a dropped claim said.
    pub notes: Vec<String>,
    /// The memory document after this pass published statements on its own
    /// (`rewritten: …` / `failed: …`); `None` when nothing was published.
    pub memory: Option<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum DistillError {
    #[error("no model configured: set one on the project's Settings → Model")]
    NoModel,
    #[error("database: {0}")]
    Db(#[from] sqlx::Error),
    /// Another pass holds this project's lock — in this process or another
    /// (`korestra worker`, `korestra distill`, the Review button).
    #[error("another distillation pass is running for this project")]
    Busy,
}

/// The chat model: `LLM_CHAT_MODEL` when set — a conversation is better
/// served by a fast model than by the careful one extraction wants — and
/// otherwise the extraction model.
pub fn chat_model_from_env() -> Option<(ModelService, String)> {
    crate::llm::LlmSettings::from_env(crate::llm::Role::Chat)
        .ok()
        .flatten()
        .map(|s| (s.build(), s.model.clone()))
}

/// Seconds a model call may wait for the provider: `LLM_TIMEOUT_SECS`, default
/// 300, at least 10. For a call that is not streamed it is the whole call; for a
/// streamed one (chat) it is how long the reply may go quiet, since a piece
/// arriving starts the wait again (`stream_timeout_secs` bounds the whole).
/// Some endpoints routinely take longer than the default; a call cut off early
/// is paid for and wasted.
pub fn model_timeout_secs() -> u64 {
    crate::settings::var("LLM_TIMEOUT_SECS")
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(300)
        .max(10)
}

/// Seconds a **streamed** reply may take in all: `LLM_STREAM_TIMEOUT_SECS`,
/// default 3600, never less than `LLM_TIMEOUT_SECS`.
pub fn stream_timeout_secs() -> u64 {
    crate::settings::var("LLM_STREAM_TIMEOUT_SECS")
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(3_600)
        .max(model_timeout_secs())
}

/// The readable text of one stored revision, or `None` when the record
/// carries no prose worth extracting from (a join notice, a file listing).
///
/// The text is rendered from the EXACT stored record; quotes are then
/// checked against this rendering, so a citation always points at words that
/// were really in the source item.
pub fn revision_text(record: &serde_json::Value) -> Option<String> {
    let s = |k: &str| record.get(k).and_then(|v| v.as_str()).unwrap_or("").trim();
    let text = match s("kind") {
        "slack_message" => {
            // Membership notices and other subtyped system messages carry no
            // assertion by anyone.
            if !s("subtype").is_empty() || s("text").is_empty() {
                return None;
            }
            match s("conversation_kind") {
                "im" => format!(
                    "Slack direct message ({}):\n{}",
                    s("channel_name"),
                    s("text")
                ),
                "mpim" => format!("Slack group DM ({}):\n{}", s("channel_name"), s("text")),
                "private" => format!(
                    "Slack private channel ({}):\n{}",
                    s("channel_name"),
                    s("text")
                ),
                _ => format!("Slack message in #{}:\n{}", s("channel_name"), s("text")),
            }
        }
        "confluence_page" => {
            let mut out = format!("Confluence page \"{}\":\n{}", s("title"), s("body_text"));
            if let Some(comments) = record.get("comments").and_then(|c| c.as_array()) {
                for c in comments {
                    if let Some(body) = c.get("body_text").and_then(|b| b.as_str()) {
                        if !body.trim().is_empty() {
                            out.push_str("\nComment: ");
                            out.push_str(body.trim());
                        }
                    }
                }
            }
            out
        }
        "jira_issue" => {
            let mut out = format!("Jira issue {}: {}", s("key"), s("summary"));
            if !s("description_text").is_empty() {
                out.push('\n');
                out.push_str(s("description_text"));
            }
            if let Some(custom) = record.get("custom_fields").and_then(|c| c.as_object()) {
                for (name, val) in custom {
                    if let Some(v) = val.as_str().map(str::trim).filter(|v| !v.is_empty()) {
                        if v.contains('\n') {
                            out.push_str(&format!("\n{name}:\n{v}"));
                        } else {
                            out.push_str(&format!("\n{name}: {v}"));
                        }
                    }
                }
            }
            if let Some(comments) = record.get("comments").and_then(|c| c.as_array()) {
                for c in comments {
                    let body = c
                        .get("body_text")
                        .or_else(|| c.get("body"))
                        .and_then(|b| b.as_str())
                        .unwrap_or("");
                    if !body.trim().is_empty() {
                        out.push_str("\nComment: ");
                        out.push_str(body.trim());
                    }
                }
            }
            out
        }
        "commit" => {
            // A change, described by the person who made it and shown by
            // the diff. Diffs of secret-bearing paths were never recorded;
            // the note saying so is kept so the model sees the file was
            // touched.
            let sha = s("sha");
            let short = &sha[..sha.len().min(7)];
            let who = record
                .get("author_name")
                .and_then(|v| v.as_str())
                .or_else(|| record.get("author_login").and_then(|v| v.as_str()))
                .unwrap_or("unknown author");
            let when = s("authored_at");
            let mut out = format!(
                "GitHub commit {short} in {} by {who}{}:\n{}\n",
                s("repo"),
                if when.is_empty() {
                    String::new()
                } else {
                    format!(" on {when}")
                },
                s("message")
            );
            if let Some(files) = record.get("files").and_then(|f| f.as_array()) {
                out.push_str("Files changed:\n");
                for f in files {
                    let fs = |k: &str| f.get(k).and_then(|v| v.as_str()).unwrap_or("");
                    let n = |k: &str| f.get(k).and_then(|v| v.as_u64()).unwrap_or(0);
                    out.push_str(&format!(
                        "- {} ({}, +{}/-{})",
                        fs("path"),
                        fs("status"),
                        n("additions"),
                        n("deletions")
                    ));
                    if !fs("patch_note").is_empty() {
                        out.push_str(&format!(" [{}]", fs("patch_note")));
                    }
                    out.push('\n');
                    if !fs("patch").is_empty() {
                        out.push_str(fs("patch"));
                        out.push('\n');
                    }
                }
            }
            out
        }
        "issue" | "pull_request" => {
            // The body is collected too (bounded); older
            // records carry only the title.
            let mut out = format!(
                "GitHub {} #{} ({}): {}",
                s("kind"),
                record.get("number").and_then(|n| n.as_i64()).unwrap_or(0),
                s("state"),
                s("title")
            );
            if !s("body").trim().is_empty() {
                out.push_str("\n\n");
                out.push_str(s("body").trim());
            }
            out
        }
        "reference" => {
            // Found by reference search beyond the links.
            format!(
                "{} {} ({}): {}\n\n{}",
                s("provider"),
                s("id"),
                s("container"),
                s("title"),
                s("text").trim()
            )
        }
        "upload" => {
            // A transcript is read with its speakers and times, so a quote
            // says who said it; any other upload is its normalized text.
            let label = s("source_label");
            let mut out = String::new();
            let segments = record
                .get("segments")
                .and_then(|v| v.as_array())
                .filter(|a| !a.is_empty());
            let uncertain = record
                .get("uncertain")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            match segments {
                Some(segments) => {
                    out.push_str(&format!("Meeting transcript \"{label}\""));
                    if uncertain {
                        out.push_str(" (machine transcript; wording may be inexact)");
                    }
                    out.push_str(":\n");
                    for seg in segments {
                        let text = seg
                            .get("text")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .trim();
                        if text.is_empty() {
                            continue;
                        }
                        if let Some(ms) = seg.get("start_ms").and_then(|v| v.as_u64()) {
                            let secs = ms / 1000;
                            out.push_str(&format!(
                                "[{:02}:{:02}:{:02}] ",
                                secs / 3600,
                                (secs / 60) % 60,
                                secs % 60
                            ));
                        }
                        if let Some(who) = seg.get("speaker").and_then(|v| v.as_str()) {
                            out.push_str(who.trim());
                            out.push_str(": ");
                        }
                        out.push_str(text);
                        out.push('\n');
                    }
                }
                None => {
                    out.push_str(&format!("Uploaded document \"{label}\":\n"));
                    out.push_str(s("text"));
                }
            }
            out
        }
        "web_page" => {
            // A web page the project agent kept.
            let title = if s("title").is_empty() {
                s("url")
            } else {
                s("title")
            };
            format!("Web page \"{title}\" ({}):\n{}", s("url"), s("text"))
        }
        "mcp_result" => {
            // An MCP server's answer the project agent kept.
            format!(
                "Answer of the MCP server {}'s tool {} (asked {}):\n{}",
                s("server"),
                s("tool"),
                record
                    .get("arguments")
                    .map(|a| a.to_string())
                    .unwrap_or_default(),
                s("text")
            )
        }
        // A whiteboard, database or smart link: what the API gives of it.
        "confluence_whiteboard" | "confluence_database" | "confluence_embed" => {
            s("body_text").to_string()
        }
        // A comparison, release, workflow run, job log or repository read
        // whole.
        // A Jira board's definition.
        "github_text" | "jira_board" => s("text").to_string(),
        "repo_document" => {
            // A README, a doc, an ADR or a manifest, in its owners' words.
            format!(
                "Document {} in GitHub repository {}:\n{}",
                s("path"),
                s("repo"),
                s("text")
            )
        }
        "repo_map_snapshot" => {
            // What the owner says the repository is, and its layout. Without
            // a description it is paths only: nothing to extract.
            if s("description").is_empty() {
                return None;
            }
            let list = |k: &str| {
                record
                    .get(k)
                    .and_then(|v| v.as_array())
                    .map(|a| {
                        a.iter()
                            .filter_map(|x| x.as_str())
                            .collect::<Vec<_>>()
                            .join(", ")
                    })
                    .unwrap_or_default()
            };
            let mut out = format!("GitHub repository {}: {}", s("repo"), s("description"));
            if !s("language").is_empty() {
                out.push_str(&format!("\nPrimary language: {}", s("language")));
            }
            if !list("topics").is_empty() {
                out.push_str(&format!("\nTopics: {}", list("topics")));
            }
            if !s("homepage").is_empty() {
                out.push_str(&format!("\nHomepage: {}", s("homepage")));
            }
            if !list("top_level").is_empty() {
                out.push_str(&format!("\nTop-level layout: {}", list("top_level")));
            }
            out
        }
        // Repository maps and changed-file entries are paths and hashes:
        // structure, not assertions. Code is cited on demand instead.
        _ => return None,
    };
    let trimmed = text.trim();
    // A title with nothing after it is not enough to assert anything.
    if trimmed.len() < 24 {
        return None;
    }
    let shown = crate::hardening::withhold_confidential(
        trimmed,
        crate::hardening::confidential_egress_allowed(),
    );
    Some(shown)
}

/// Replace every line that looks like it carries a credential, so the rest
/// of the item can still be read.
///
/// Whole-item withholding threw away too much: one hard-coded password in the
/// context lines of a diff took the commit message and every other file with
/// it. The marker is plain text, so a quote that spans it cites the marker —
/// never the withheld value. PEM blocks are withheld from BEGIN through END,
/// because their body lines do not look like anything on their own.
pub fn withhold_secret_lines(text: &str) -> (String, usize) {
    const MARKER: &str = "[line withheld: possible credential]";
    let mut out = Vec::new();
    let mut withheld = 0;
    let mut in_block = false;
    for line in text.lines() {
        if in_block {
            withheld += 1;
            if line.contains("-----END") {
                in_block = false;
            }
            out.push(MARKER);
            continue;
        }
        if line.contains("-----BEGIN") {
            in_block = !line.contains("-----END");
            withheld += 1;
            out.push(MARKER);
            continue;
        }
        if korestra_model::contains_secret_shape(line) {
            withheld += 1;
            out.push(MARKER);
            continue;
        }
        out.push(line);
    }
    (out.join("\n"), withheld)
}

const WITHHELD_ITEM: &str = "[withheld: possible credential]";

/// Screen an agent's conversation in place before each model call; returns
/// how many messages changed.
///
/// The gateway refuses a call when any non-system message looks like it
/// carries a credential (data-policy C3), and an agent sends its whole
/// conversation every call: one such line in a tool result or in the model's
/// own reply refused every later call until the run failed.
/// A JSON payload is screened string by string so the rest of
/// a result stays readable; anything else line by line; what still looks
/// like one is withheld whole.
pub fn withhold_secrets_in_messages(messages: &mut [korestra_model::AgentMessage]) -> usize {
    let allow_private = crate::hardening::confidential_egress_allowed();
    let mut changed = 0;
    for m in messages.iter_mut().filter(|m| m.role != "system") {
        if !allow_private && crate::hardening::looks_confidential(&m.content) {
            m.content = crate::hardening::CONFIDENTIAL_NOTE.to_string();
            changed += 1;
            continue;
        }
        if korestra_model::contains_secret_shape(&m.content) {
            m.content = screened_message(&m.content);
            changed += 1;
        }
    }
    changed
}

fn screened_message(content: &str) -> String {
    let safe = |s: &str| !korestra_model::contains_secret_shape(s);
    // `TOOL_RESULTS_DATA: [...]`, or a reply that is one JSON object.
    let (head, body) = content.split_at(content.find(['{', '[']).unwrap_or(content.len()));
    if let Ok(mut value) = serde_json::from_str::<serde_json::Value>(body) {
        withhold_in_value(&mut value);
        let out = format!("{head}{value}");
        if safe(&out) {
            return out;
        }
        // A shape spanning fields (a key named `password`): the results
        // that carry it go, the others stay.
        if let serde_json::Value::Array(items) = &mut value {
            for item in items.iter_mut().filter(|i| !safe(&i.to_string())) {
                *item = serde_json::Value::String(WITHHELD_ITEM.into());
            }
            let out = format!("{head}{value}");
            if safe(&out) {
                return out;
            }
        }
    }
    let (lines, _) = withhold_secret_lines(content);
    if safe(&lines) {
        lines
    } else {
        WITHHELD_ITEM.into()
    }
}

fn withhold_in_value(value: &mut serde_json::Value) {
    match value {
        serde_json::Value::String(s) if korestra_model::contains_secret_shape(s) => {
            *s = withhold_secret_lines(s).0;
        }
        serde_json::Value::Array(items) => items.iter_mut().for_each(withhold_in_value),
        serde_json::Value::Object(map) => map.values_mut().for_each(withhold_in_value),
        _ => {}
    }
}

/// Revisions a pass may read, however many path-only items a source holds.
/// Skipping one costs a file read and a row, not a model call.
const MAX_EXAMINED_PER_PASS: usize = 20_000;

/// A revision waiting to be read.
struct Pending {
    revision_id: Uuid,
    source_id: Uuid,
    object_ref: Option<String>,
    provider: String,
    item_ref: String,
}

/// One source's revisions waiting to be read, newest first, fetched a page
/// at a time so a source with thousands of items costs nothing until its
/// turn goes that deep.
struct SourceStream {
    source: Uuid,
    provider: String,
    page: std::collections::VecDeque<(Pending, chrono::DateTime<chrono::Utc>)>,
    after: Option<(chrono::DateTime<chrono::Utc>, Uuid)>,
    exhausted: bool,
}

impl SourceStream {
    const PAGE: i64 = 500;

    /// Every source of the project with something to read; the one with the
    /// newest waiting revision takes the first turn.
    async fn open_all(
        pool: &PgPool,
        tenant: Uuid,
        project: Uuid,
        retry_after: f64,
    ) -> Result<Vec<Self>, sqlx::Error> {
        let sources = sqlx::query(
            "SELECT id, provider FROM sources WHERE tenant_id = $1 AND project_id = $2",
        )
        .bind(tenant)
        .bind(project)
        .fetch_all(pool)
        .await?;
        let mut streams = Vec::new();
        for row in sources {
            let mut stream = Self {
                source: row.get("id"),
                provider: row.get("provider"),
                page: Default::default(),
                after: None,
                exhausted: false,
            };
            stream.fill(pool, tenant, project, retry_after).await?;
            if !stream.page.is_empty() {
                streams.push(stream);
            }
        }
        streams.sort_by(|a, b| b.page[0].1.cmp(&a.page[0].1));
        Ok(streams)
    }

    async fn next(
        &mut self,
        pool: &PgPool,
        tenant: Uuid,
        project: Uuid,
        retry_after: f64,
    ) -> Result<Option<Pending>, sqlx::Error> {
        if self.page.is_empty() && !self.exhausted {
            self.fill(pool, tenant, project, retry_after).await?;
        }
        Ok(self.page.pop_front().map(|(p, _)| p))
    }

    async fn fill(
        &mut self,
        pool: &PgPool,
        tenant: Uuid,
        project: Uuid,
        retry_after: f64,
    ) -> Result<(), sqlx::Error> {
        let rows = sqlx::query(
            r#"
            SELECT r.id, r.object_ref, r.item_ref, r.observed_timestamp
              FROM source_revisions r
              LEFT JOIN revision_distillations d
                     ON d.tenant_id = r.tenant_id AND d.project_id = r.project_id
                    AND d.revision_id = r.id
             WHERE r.tenant_id = $1 AND r.project_id = $2 AND r.source_id = $3
               AND (d.revision_id IS NULL
                    OR (d.status = 'failed'
                        AND d.distilled_at <= NOW() - make_interval(secs => $4::double precision)))
               AND ($5::timestamptz IS NULL OR (r.observed_timestamp, r.id) < ($5, $6))
             ORDER BY r.observed_timestamp DESC, r.id DESC
             LIMIT $7
            "#,
        )
        .bind(tenant)
        .bind(project)
        .bind(self.source)
        .bind(retry_after)
        .bind(self.after.map(|a| a.0))
        .bind(self.after.map(|a| a.1))
        .bind(Self::PAGE)
        .fetch_all(pool)
        .await?;
        self.exhausted = (rows.len() as i64) < Self::PAGE;
        for row in rows {
            let id: Uuid = row.get("id");
            let at: chrono::DateTime<chrono::Utc> = row.get("observed_timestamp");
            self.after = Some((at, id));
            self.page.push_back((
                Pending {
                    revision_id: id,
                    source_id: self.source,
                    object_ref: row.get("object_ref"),
                    provider: self.provider.clone(),
                    item_ref: row.get("item_ref"),
                },
                at,
            ));
        }
        Ok(())
    }
}

/// Read one waiting revision: its text, with credential-looking lines
/// withheld, ready for the model — or `None`, recorded as skipped, when
/// nothing is left to read.
async fn screen(
    pool: &PgPool,
    evidence: &korestra_storage::EvidenceStore,
    scope: crate::ProjectScope,
    batch_chars: usize,
    report: &mut DistillReport,
    judge: &crate::relevance::Judge,
    pending: Pending,
) -> Result<Option<Candidate>, DistillError> {
    let crate::ProjectScope { tenant, project } = scope;
    let Pending {
        revision_id,
        source_id,
        object_ref,
        provider,
        item_ref,
    } = pending;
    let record = object_ref
        .as_deref()
        .and_then(|r| evidence.get_by_str(r).ok())
        .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok());
    let Some(text) = record.as_ref().and_then(revision_text) else {
        report.skipped_no_text += 1;
        mark(
            pool,
            scope,
            revision_id,
            MarkOutcome::skipped("no extractable text"),
        )
        .await?;
        return Ok(None);
    };
    // The item says what it said when it was last read: only its tracking
    // changed (status, assignee, changelog), which the references keep.
    let previous: Option<Option<String>> = sqlx::query_scalar(
        "SELECT p.object_ref
           FROM source_revisions c
           JOIN source_revisions p
             ON p.tenant_id = c.tenant_id AND p.project_id = c.project_id
            AND p.source_id = c.source_id AND p.item_ref = c.item_ref
            AND (p.observed_timestamp, p.id) < (c.observed_timestamp, c.id)
           JOIN revision_distillations d
             ON d.tenant_id = p.tenant_id AND d.project_id = p.project_id
            AND d.revision_id = p.id AND d.status = 'done'
          WHERE c.tenant_id = $1 AND c.project_id = $2 AND c.id = $3
          ORDER BY p.observed_timestamp DESC, p.id DESC
          LIMIT 1",
    )
    .bind(tenant)
    .bind(project)
    .bind(revision_id)
    .fetch_optional(pool)
    .await?;
    let unchanged = previous
        .flatten()
        .and_then(|o| evidence.get_by_str(&o).ok())
        .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
        .as_ref()
        .and_then(revision_text)
        .is_some_and(|before| before == text);
    if unchanged {
        report.skipped_unchanged += 1;
        mark(
            pool,
            scope,
            revision_id,
            MarkOutcome::skipped("same text as the item's previous revision, already read; the change is kept as a reference"),
        )
        .await?;
        return Ok(None);
    }
    let (text, withheld_lines) = withhold_secret_lines(&text);
    if withheld_lines > 0 {
        report.lines_withheld += withheld_lines;
        report.notes.push(format!(
            "{provider} {}: {withheld_lines} line(s) withheld as possible credentials",
            readable_item(&item_ref)
        ));
    }
    // What is left must still say something.
    let prose: usize = text
        .lines()
        .filter(|l| !l.contains("[line withheld"))
        .map(|l| l.trim().len())
        .sum();
    if prose < 24 {
        report.skipped_secret += 1;
        mark(
            pool,
            scope,
            revision_id,
            MarkOutcome::skipped("nothing left after withholding possible credentials"),
        )
        .await?;
        return Ok(None);
    }
    // Belt and braces: a shape spanning lines that the line screen missed.
    if korestra_model::contains_secret_shape(&text) {
        report.skipped_secret += 1;
        report.notes.push(format!(
            "withheld {provider} {item_ref}: looks like it contains a credential"
        ));
        mark(
            pool,
            scope,
            revision_id,
            MarkOutcome::skipped("secret-shaped content withheld from the model"),
        )
        .await?;
        return Ok(None);
    }
    let text = if text.chars().count() > batch_chars {
        report.notes.push(format!(
            "{provider} {}: only the first {batch_chars} characters fit the model's context window",
            readable_item(&item_ref)
        ));
        text.chars().take(batch_chars).collect()
    } else {
        text
    };
    let record = record.unwrap_or_default();
    Ok(Some(Candidate {
        revision_id,
        source_id,
        container: crate::relevance::container_of(&provider, &record),
        owner_item: judge.owner_item(&provider, &record),
        provider,
        item_ref,
        text,
    }))
}

struct Candidate {
    revision_id: Uuid,
    source_id: Uuid,
    provider: String,
    item_ref: String,
    text: String,
    /// Where the item lives (`confluence:ENG`), for the per-link counts.
    container: String,
    /// The owner put it in the project (upload, a directly linked page or
    /// issue): never set aside.
    owner_item: bool,
}

/// A locator a person can read. Connector identities join their parts with
/// the ASCII unit separator, which renders as an empty box; the last part is
/// the item's own id (page id, message ts, issue key), which is what a
/// reviewer wants to see.
pub(crate) fn readable_item(item_ref: &str) -> String {
    item_ref
        .split(|c: char| c.is_control())
        .rfind(|p| !p.is_empty())
        .unwrap_or(item_ref)
        .to_string()
}

/// Run one bounded distillation pass over a project.
///
/// Holds the project's advisory lock for the whole pass, so the worker, the
/// Review button and `korestra distill` never read the same revisions twice at
/// once — in one process or several.
pub async fn distill_project(
    pool: &PgPool,
    evidence: &korestra_storage::EvidenceStore,
    model: &ModelService,
    model_name: &str,
    context: RequestContext,
    project: Uuid,
    limits: DistillLimits,
) -> Result<DistillReport, DistillError> {
    // A dedicated connection: a session lock must be released on the same
    // session, and closing it (even on a panic or an abort) releases it too.
    let mut lock = pool.acquire().await?.detach();
    let (k1, k2) = crate::pipeline::project_lock_key(project);
    let got: bool = sqlx::query_scalar("SELECT pg_try_advisory_lock($1, $2)")
        .bind(k1)
        .bind(k2)
        .fetch_one(&mut lock)
        .await?;
    if !got {
        return Err(DistillError::Busy);
    }
    let tenant = *context.tenant_id.as_uuid();
    crate::checkpoints::started(pool, tenant, project, "propose", "").await?;
    let mut result =
        distill_locked(pool, evidence, model, model_name, context, project, limits).await;
    // Published without a decision: the memory document follows at once
    // ("once approved update existing project memory").
    if let Ok(r) = result.as_mut() {
        if r.auto_published > 0 {
            r.memory = Some(
                crate::memory::refresh_after_publication(pool, model, model_name, tenant, project)
                    .await,
            );
        }
    }
    let (status, detail) = match &result {
        Ok(r) if r.failed == 0 => (
            "succeeded".to_string(),
            serde_json::json!({
                "proposals": r.proposals_created, "auto_published": r.auto_published,
                "conflicts": r.conflicts_found,
            }),
        ),
        Ok(r) => (
            format!("failed: {} item(s) could not be read", r.failed),
            serde_json::json!({
                "proposals": r.proposals_created, "failed": r.failed,
            }),
        ),
        Err(e) => (format!("failed: {e}"), serde_json::json!({})),
    };
    let _ =
        crate::checkpoints::finished(pool, tenant, project, "propose", "", &status, detail).await;
    let _ = sqlx::query("SELECT pg_advisory_unlock($1, $2)")
        .bind(k1)
        .bind(k2)
        .execute(&mut lock)
        .await;
    result
}

async fn distill_locked(
    pool: &PgPool,
    evidence: &korestra_storage::EvidenceStore,
    model: &ModelService,
    model_name: &str,
    context: RequestContext,
    project: Uuid,
    limits: DistillLimits,
) -> Result<DistillReport, DistillError> {
    let mut report = DistillReport {
        model: Some(model_name.to_string()),
        ..Default::default()
    };
    let tenant = *context.tenant_id.as_uuid();
    // What each item is judged against; re-opens what was set aside
    // against an older name or description.
    let judge = crate::relevance::Judge::load(pool, tenant, project).await?;

    // A batch must fit the model: its window, minus the answer reserve and
    // the prompt's own instructions.
    let batch_chars = limits
        .batch_chars
        .min(korestra_model::chars_for_tokens(
            model
                .input_budget_tokens()
                .saturating_sub(EXTRACTION_OVERHEAD_TOKENS),
        ))
        .max(400);

    // Uploads recorded before they became revisions are read like any source.
    match crate::uploads::materialize_pending(pool, evidence, tenant, project).await {
        Ok(n) => report.uploads_recorded = n,
        Err(e) => report
            .notes
            .push(format!("uploads could not be prepared for reading: {e}")),
    }
    // Everything read for memory is also kept as a reference, with who and
    // when; no model needed.
    if let Err(e) = crate::reference_index::index_all(pool, evidence, tenant, project).await {
        report
            .notes
            .push(format!("the reference index could not be updated: {e}"));
    }

    // Revisions never distilled, plus ones whose last attempt failed. A
    // project is whatever its sources say it is — Confluence, Jira, Slack,
    // uploads and repositories alike — so no provider and no kind of
    // document is read first: each source takes its turn, newest first
    // within it, and a turn ends at that source's next revision WITH prose.
    // A large repository adds thousands of path-only items; counting those
    // starved every pass.
    let retry_after = limits.retry_failed_after_secs.max(0) as f64;
    let mut streams = SourceStream::open_all(pool, tenant, project, retry_after).await?;
    let mut candidates = Vec::new();
    'rounds: loop {
        let mut progressed = false;
        for stream in streams.iter_mut() {
            while let Some(pending) = stream.next(pool, tenant, project, retry_after).await? {
                if report.revisions_examined >= MAX_EXAMINED_PER_PASS {
                    break 'rounds;
                }
                report.revisions_examined += 1;
                if let Some(c) = screen(
                    pool,
                    evidence,
                    crate::ProjectScope::new(tenant, project),
                    batch_chars,
                    &mut report,
                    &judge,
                    pending,
                )
                .await?
                {
                    candidates.push(c);
                    progressed = true;
                    break;
                }
            }
            if candidates.len() >= limits.max_revisions {
                break 'rounds;
            }
        }
        if !progressed {
            break;
        }
    }

    // Batch by size and count.
    let mut batches: Vec<Vec<Candidate>> = Vec::new();
    let mut current: Vec<Candidate> = Vec::new();
    let mut chars = 0;
    for c in candidates {
        let len = c.text.chars().count();
        if !current.is_empty()
            && (current.len() >= limits.batch_revisions || chars + len > batch_chars)
        {
            batches.push(std::mem::take(&mut current));
            chars = 0;
        }
        chars += len;
        current.push(c);
    }
    if !current.is_empty() {
        batches.push(current);
    }

    // What new claims are compared with: approved memory and open
    // proposals, extended with each batch's proposals as they are queued.
    let mut recorded = crate::conflicts::load_recorded(pool, tenant, project).await?;
    // What a person rejected is not proposed again.
    let rejected = crate::inbox::rejected_keys(pool, tenant, project).await?;

    for whole in batches {
        report.revisions_sent += whole.len();
        for (batch, result) in extract_fitting(model, context, &judge, whole, &mut report).await {
            let by_id: BTreeMap<String, &Candidate> = batch
                .iter()
                .map(|c| (c.revision_id.to_string(), c))
                .collect();

            let outcome = match result {
                Ok(o) => o,
                Err(e) => {
                    report.failed += batch.len();
                    report.notes.push(format!(
                        "model call failed for {} revision(s): {e}",
                        batch.len()
                    ));
                    for c in &batch {
                        let reason = e.to_string();
                        mark(
                            pool,
                            crate::ProjectScope::new(tenant, project),
                            c.revision_id,
                            MarkOutcome {
                                status: "failed",
                                reason: Some(&reason),
                                proposals: 0,
                                dropped: 0,
                                model: None,
                            },
                        )
                        .await?;
                    }
                    continue;
                }
            };
            report.claims_dropped += outcome.dropped.len();
            for d in &outcome.dropped {
                report
                    .notes
                    .push(format!("dropped: {} ({})", d.statement, d.reason));
            }

            // A relative time stays in the source's words:
            // a statement writing a date its quotes do not is not queued.
            let mut timed = Vec::new();
            for claim in &outcome.accepted {
                let quotes: Vec<&str> = claim.evidence.iter().map(|e| e.quote.as_str()).collect();
                match crate::time_words::check(&claim.statement, &quotes, None, None) {
                    Ok(t) => timed.push((claim, t)),
                    Err(why) => {
                        report.claims_dropped += 1;
                        report
                            .notes
                            .push(format!("dropped: {} ({why})", claim.statement));
                    }
                }
            }
            let fresh: Vec<crate::conflicts::Fresh> = timed
                .into_iter()
                .map(|(claim, time)| {
                    let evidence_refs: Vec<EvidenceRef> = claim
                        .evidence
                        .iter()
                        .map(|span| {
                            let source = by_id.get(&span.revision_id);
                            EvidenceRef {
                                revision_id: span.revision_id.clone(),
                                locator: format!(
                                    "{} {} (chars {}-{})",
                                    source.map(|c| c.provider.as_str()).unwrap_or("source"),
                                    source
                                        .map(|c| readable_item(&c.item_ref))
                                        .unwrap_or_default(),
                                    span.start,
                                    span.end
                                ),
                                quote: span.quote.clone(),
                                own_words: None,
                            }
                        })
                        .collect();
                    let scope = serde_json::to_value(&claim.scope).ok().filter(|v| {
                        v.as_object()
                            .is_some_and(|o| o.values().any(|x| !x.is_null()))
                    });
                    crate::conflicts::Fresh {
                        id: Uuid::new_v4(),
                        side: ClaimSide {
                            subject: claim
                                .subject_label
                                .clone()
                                .or(claim.subject_ref.clone())
                                .unwrap_or_else(|| "project".into()),
                            predicate: claim.predicate.clone(),
                            object_value: claim.value.clone(),
                            statement: claim.statement.clone(),
                            kind: claim.kind.clone(),
                            modality: claim.modality.clone(),
                            evidence: evidence_refs,
                            claim_id: None,
                            scope,
                            valid_from: claim.valid_from.clone(),
                            valid_to: claim.valid_to.clone(),
                            time_words: time.words,
                            resolved_date: time.date,
                            date_basis: time.basis,
                        },
                        uncertainty: claim.uncertainty.clone(),
                    }
                })
                .collect();
            // A quote that is Korestra's own words copied into the item holds its
            // statement for review.
            let mut fresh = fresh;
            for f in &mut fresh {
                for e in &mut f.side.evidence {
                    let Some(c) = by_id.get(&e.revision_id) else {
                        continue;
                    };
                    e.own_words = crate::own_words::evidence_origin(
                        pool,
                        evidence,
                        tenant,
                        project,
                        Some(c.revision_id),
                        &c.text,
                        &e.quote,
                    )
                    .await?;
                }
                // Its words found in its items are theirs — but only for
                // evidence that was NOT already flagged as Korestra's own words.
                let given: Vec<&str> = f
                    .side
                    .evidence
                    .iter()
                    .filter(|e| e.own_words.is_none())
                    .filter_map(|e| by_id.get(&e.revision_id).map(|c| c.text.as_str()))
                    .collect();
                if !given.is_empty() {
                    crate::own_words::note_repeated(
                        pool,
                        tenant,
                        project,
                        &[&f.side.statement],
                        &given,
                    )
                    .await?;
                }
            }

            let per_revision = queue_statements(
                pool,
                model,
                (context, project),
                &mut recorded,
                &rejected,
                fresh,
                &mut report,
            )
            .await?;

            let dropped_by_rev = outcome.dropped.len() as i32;
            let set_aside: BTreeSet<String> = outcome
                .not_about_project
                .iter()
                .map(|n| n.revision_id.clone())
                .collect();
            let scope = crate::ProjectScope::new(tenant, project);
            for c in &batch {
                if crate::relevance::Judge::judges(&c.provider) {
                    let aside = set_aside.contains(&c.revision_id.to_string());
                    // Not about the project: the verdict only hides the
                    // revision; the model's description of it is not kept.
                    let (relevant, reason, by) = if aside {
                        (false, crate::relevance::SET_ASIDE, "model")
                    } else if c.owner_item {
                        (true, "put in the project by its owner", "owner_link")
                    } else {
                        (true, "read for this project", "model")
                    };
                    crate::relevance::record(
                        pool,
                        scope,
                        crate::relevance::VerdictInput {
                            source: c.source_id,
                            item_ref: &c.item_ref,
                            container: &c.container,
                            relevant,
                            reason,
                            decided_by: by,
                            revision: c.revision_id,
                            basis: &judge.basis,
                        },
                    )
                    .await?;
                    if aside {
                        report.not_about_project += 1;
                        let reason = crate::relevance::SET_ASIDE.to_string();
                        mark(
                            pool,
                            scope,
                            c.revision_id,
                            MarkOutcome {
                                status: "skipped",
                                reason: Some(&reason),
                                proposals: 0,
                                dropped: 0,
                                model: Some((
                                    &outcome.record.model_id,
                                    &outcome.record.prompt_version,
                                )),
                            },
                        )
                        .await?;
                        continue;
                    }
                }
                mark(
                    pool,
                    scope,
                    c.revision_id,
                    MarkOutcome {
                        status: "done",
                        reason: None,
                        proposals: per_revision.get(&c.revision_id).copied().unwrap_or(0),
                        dropped: dropped_by_rev,
                        model: Some((&outcome.record.model_id, &outcome.record.prompt_version)),
                    },
                )
                .await?;
            }
        }
    }
    // Compared first, published after: two contradicting statements from
    // this pass were compared with each other above, so neither is here.
    if limits.auto_publish {
        report.auto_published = crate::inbox::auto_publish_ready(
            pool,
            tenant,
            project,
            *context.principal_id.as_uuid(),
        )
        .await?;
    }
    Ok(report)
}

/// Compare fresh statements with what is recorded and proposed, then queue
/// each one that is new (or conflicts) as a proposal — the rules every path
/// into memory shares: the reading pass and the project agent's
/// `propose_memory`. Returns how many
/// proposals cite each revision.
/// Per-statement result of [`queue_statements_with_outcomes`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum QueueOutcome {
    PreviouslyRejected,
    Duplicate,
    Queued,
    Conflict(Uuid),
}

/// Compare `fresh` statements against `recorded` and persist each non-duplicate
/// proposal, returning per-revision counts.
pub(crate) async fn queue_statements(
    pool: &PgPool,
    model: &ModelService,
    (context, project): (RequestContext, Uuid),
    recorded: &mut Vec<crate::conflicts::Recorded>,
    rejected: &std::collections::BTreeSet<String>,
    fresh: Vec<crate::conflicts::Fresh>,
    report: &mut DistillReport,
) -> Result<BTreeMap<Uuid, i32>, DistillError> {
    Ok(queue_statements_with_outcomes(
        pool,
        model,
        (context, project),
        recorded,
        rejected,
        fresh,
        report,
    )
    .await?
    .0)
}

/// Same as [`queue_statements`], also returning the per-statement outcome in
/// the same order as `fresh`. Previously rejected statements are filtered out
/// before calling `conflicts::classify` so they never spend model calls.
pub(crate) async fn queue_statements_with_outcomes(
    pool: &PgPool,
    model: &ModelService,
    (context, project): (RequestContext, Uuid),
    recorded: &mut Vec<crate::conflicts::Recorded>,
    rejected: &std::collections::BTreeSet<String>,
    fresh: Vec<crate::conflicts::Fresh>,
    report: &mut DistillReport,
) -> Result<(BTreeMap<Uuid, i32>, Vec<QueueOutcome>), DistillError> {
    let tenant = *context.tenant_id.as_uuid();
    let mut outcomes = vec![QueueOutcome::PreviouslyRejected; fresh.len()];
    let mut to_classify: Vec<(usize, crate::conflicts::Fresh)> = Vec::new();
    for (idx, f) in fresh.into_iter().enumerate() {
        if rejected.contains(&crate::inbox::rejected_key(&f.side))
            || crate::inbox::rejected_reworded(&f.side, rejected)
        {
            report.previously_rejected += 1;
            outcomes[idx] = QueueOutcome::PreviouslyRejected;
        } else {
            to_classify.push((idx, f));
        }
    }
    let mut per_revision: BTreeMap<Uuid, i32> = BTreeMap::new();
    if to_classify.is_empty() {
        return Ok((per_revision, outcomes));
    }
    let fresh_items: Vec<crate::conflicts::Fresh> =
        to_classify.iter().map(|(_, f)| f.clone()).collect();
    let classification =
        crate::conflicts::classify(model, context, project, recorded, &fresh_items).await;
    report.model_calls += classification.model_calls;
    report.notes.extend(classification.notes);

    for ((idx, f), verdict) in to_classify.into_iter().zip(classification.verdicts) {
        let (relationship, mut neighbor, neighbor_proposal, missing, mut beside) = match verdict {
            crate::conflicts::Verdict::Duplicate => {
                report.duplicates_ignored += 1;
                outcomes[idx] = QueueOutcome::Duplicate;
                continue;
            }
            crate::conflicts::Verdict::New {
                notes,
                relationship,
                beside,
            } => (
                relationship,
                ClaimSide::none(),
                None,
                notes,
                beside.map(|b| *b),
            ),
            crate::conflicts::Verdict::Conflict {
                relationship,
                neighbor,
                neighbor_proposal,
                notes,
            } => (relationship, *neighbor, neighbor_proposal, notes, None),
        };
        // What a compatible statement holds beside is shown with its quotes.
        if let Some(side) = beside.as_mut() {
            if side.evidence.is_empty() {
                if let Some(claim) = side.claim_id {
                    side.evidence =
                        crate::conflicts::claim_evidence(pool, tenant, project, claim).await?;
                }
            }
        }
        // A published neighbor is shown with its own quotes, so the
        // reviewer sees both evidence sets side by side.
        if neighbor_proposal.is_none() && neighbor.evidence.is_empty() {
            if let Some(claim) = neighbor.claim_id {
                neighbor.evidence =
                    crate::conflicts::claim_evidence(pool, tenant, project, claim).await?;
            }
        }

        let cand_key = crate::review::side_key(&f.side);
        let neigh_key = crate::review::side_key(&neighbor);
        let (fingerprint, legacy_fps) = if neigh_key.is_empty() {
            (
                korestra_storage::ReviewRouter::fingerprint(relationship, &cand_key, &neigh_key),
                Vec::new(),
            )
        } else {
            // Canonical symmetric ordering so (A, B) and (B, A) produce the
            // same fingerprint and never queue duplicate reversed conflicts.
            let (first, second) = if cand_key <= neigh_key {
                (&cand_key, &neigh_key)
            } else {
                (&neigh_key, &cand_key)
            };
            let canonical =
                korestra_storage::ReviewRouter::fingerprint(relationship, first, second);
            let rev = korestra_storage::ReviewRouter::fingerprint(relationship, second, first);
            (canonical, vec![rev])
        };
        // Idempotent across runs: the same meaning (in either order) is not queued twice.
        let already: Option<Uuid> = sqlx::query_scalar(
            "SELECT id FROM proposals
          WHERE tenant_id = $1 AND project_id = $2 AND status = 'open'
            AND (payload->>'fingerprint' = $3 OR payload->>'fingerprint' = ANY($4))
          LIMIT 1",
        )
        .bind(tenant)
        .bind(project)
        .bind(&fingerprint)
        .bind(&legacy_fps)
        .fetch_optional(pool)
        .await?;
        if already.is_some() {
            report.duplicates_ignored += 1;
            outcomes[idx] = QueueOutcome::Duplicate;
            continue;
        }

        let title: String = f.side.statement.chars().take(140).collect();
        let proposal = ReviewProposal {
            id: f.id,
            project_id: project,
            title,
            relationship: relationship.to_string(),
            candidate: f.side.clone(),
            neighbor,
            neighbor_proposal_id: neighbor_proposal,
            missing_information: missing,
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
            beside,
        };
        crate::review::persist_proposal(pool, tenant, *context.principal_id.as_uuid(), &proposal)
            .await?;
        report.proposals_created += 1;
        if crate::review::is_conflict(&proposal) {
            report.conflicts_found += 1;
            outcomes[idx] = QueueOutcome::Conflict(proposal.id);
        } else {
            outcomes[idx] = QueueOutcome::Queued;
        }
        for ev in &proposal.candidate.evidence {
            if let Ok(id) = Uuid::parse_str(&ev.revision_id) {
                *per_revision.entry(id).or_default() += 1;
            }
        }
        let mut side = proposal.candidate.clone();
        side.claim_id = Some(proposal.id);
        recorded.push(crate::conflicts::Recorded {
            side,
            pending: Some(proposal.id),
            known_at: proposal.first_seen_at,
        });
    }
    Ok((per_revision, outcomes))
}

/// Tokens the extraction prompt's own instructions take (preamble, template,
/// per-item wrapping), set aside before sizing a batch.
const EXTRACTION_OVERHEAD_TOKENS: usize = 1_200;

/// Extract from one batch. When it does not fit the model's context window
/// — by our estimate or by the provider's own answer — it is split in half
/// and each half tried, down to a single item, whose text is then shortened
/// (at most three times). What still does not fit is returned as the error.
async fn extract_fitting(
    model: &ModelService,
    context: RequestContext,
    judge: &crate::relevance::Judge,
    batch: Vec<Candidate>,
    report: &mut DistillReport,
) -> Vec<(
    Vec<Candidate>,
    Result<korestra_model::LenientExtraction, korestra_model::GatewayError>,
)> {
    let mut out = Vec::new();
    let mut queue: std::collections::VecDeque<(Vec<Candidate>, u8)> =
        std::collections::VecDeque::from([(batch, 0u8)]);
    while let Some((mut piece, shortened)) = queue.pop_front() {
        let request = ExtractionRequest {
            context,
            purpose: "distill-proposals".into(),
            evidence: piece
                .iter()
                .map(|c| (c.revision_id.to_string(), c.text.clone()))
                .collect(),
            policy_epoch: "1".into(),
            budget: Budget {
                max_total_cost_micros: 500_000_000,
            },
            project: Some(korestra_model::ProjectContext {
                name: judge.name.clone(),
                description: judge.description.clone(),
                owner_items: piece
                    .iter()
                    .filter(|c| c.owner_item)
                    .map(|c| c.revision_id.to_string())
                    .collect(),
            }),
        };
        let calls_before = model.provider_call_count().await;
        let result = model.run_extraction_lenient(&request).await;
        if model.provider_call_count().await > calls_before {
            report.model_calls += 1;
        }
        match result {
            Err(korestra_model::GatewayError::ContextTooLong { .. }) if piece.len() > 1 => {
                report.notes.push(format!(
                    "{} items did not fit the model's context window together; read in two halves",
                    piece.len()
                ));
                let right = piece.split_off(piece.len() / 2);
                queue.push_front((right, 0));
                queue.push_front((piece, 0));
            }
            // A provider that drops long calls (some gateways cut them after
            // a few minutes): smaller pieces finish where the whole batch
            // did not, instead of the same batch failing on every retry.
            // Likewise an answer with no text: a smaller batch needs a
            // smaller answer (a reasoning model can spend its whole output
            // budget before writing one).
            Err(korestra_model::GatewayError::Provider(ref m))
                if (m.starts_with("timeout") || m.contains("answered with no text"))
                    && piece.len() > 1 =>
            {
                report.notes.push(format!(
                    "{} items together {} at the model; read in two halves",
                    piece.len(),
                    if m.starts_with("timeout") {
                        "timed out"
                    } else {
                        "got no answer"
                    }
                ));
                let right = piece.split_off(piece.len() / 2);
                queue.push_front((right, 0));
                queue.push_front((piece, 0));
            }
            // An answer that stops mid-JSON, marked complete (seen live): a
            // smaller batch needs a shorter answer.
            Err(korestra_model::GatewayError::MalformedOutput(ref m))
                if m.contains("EOF while parsing") && piece.len() > 1 =>
            {
                report.notes.push(format!(
                    "{} items together got an answer that was cut off; read in two halves",
                    piece.len()
                ));
                let right = piece.split_off(piece.len() / 2);
                queue.push_front((right, 0));
                queue.push_front((piece, 0));
            }
            Err(korestra_model::GatewayError::ContextTooLong { .. }) if shortened < 3 => {
                let c = &mut piece[0];
                let keep = c.text.chars().count() / 2;
                c.text = c.text.chars().take(keep).collect();
                report.notes.push(format!(
                    "{} {} did not fit the model's context window; reading its first {keep} characters",
                    c.provider,
                    readable_item(&c.item_ref)
                ));
                queue.push_front((piece, shortened + 1));
            }
            other => out.push((piece, other)),
        }
    }
    out
}

struct MarkOutcome<'a> {
    status: &'a str,
    reason: Option<&'a str>,
    proposals: i32,
    dropped: i32,
    model: Option<(&'a str, &'a str)>,
}

impl<'a> MarkOutcome<'a> {
    fn skipped(reason: &'a str) -> Self {
        Self {
            status: "skipped",
            reason: Some(reason),
            proposals: 0,
            dropped: 0,
            model: None,
        }
    }
}

async fn mark(
    pool: &PgPool,
    scope: crate::ProjectScope,
    revision: Uuid,
    outcome: MarkOutcome<'_>,
) -> Result<(), sqlx::Error> {
    let crate::ProjectScope { tenant, project } = scope;
    let MarkOutcome {
        status,
        reason,
        proposals,
        dropped,
        model,
    } = outcome;
    sqlx::query(
        r#"
        INSERT INTO revision_distillations
            (tenant_id, project_id, revision_id, status, reason, proposals_created,
             claims_dropped, model_id, prompt_version, distilled_at)
        VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,NOW())
        ON CONFLICT (tenant_id, project_id, revision_id) DO UPDATE SET
            status = EXCLUDED.status, reason = EXCLUDED.reason,
            proposals_created = EXCLUDED.proposals_created,
            claims_dropped = EXCLUDED.claims_dropped,
            model_id = EXCLUDED.model_id, prompt_version = EXCLUDED.prompt_version,
            distilled_at = NOW()
        "#,
    )
    .bind(tenant)
    .bind(project)
    .bind(revision)
    .bind(status)
    .bind(reason)
    .bind(proposals)
    .bind(dropped)
    .bind(model.map(|m| m.0.to_string()))
    .bind(model.map(|m| m.1.to_string()))
    .execute(pool)
    .await?;
    Ok(())
}

/// A request-scoped helper for callers holding the pieces separately.
pub fn context(tenant: TenantId, principal: PrincipalId) -> RequestContext {
    RequestContext::new(tenant, principal)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Only what looks like a credential leaves a tool result; the other
    /// results and fields stay readable, and nothing left trips the gateway.
    #[test]
    fn a_tool_result_keeps_everything_but_the_credential() {
        let msg = |role: &str, content: String| korestra_model::AgentMessage {
            parts: Vec::new(),
            role: role.into(),
            content,
        };
        let results = serde_json::json!([
            {"tool": "confluence_read_page", "result": {"title": "Auth design",
             "text": "Clients log in with a password.\nAuthorization: Bearer eyJhbGciOi\nTokens expire hourly."}},
            {"tool": "jira_read_issue", "result": {"key": "PAY-7",
             "summary": "AKIAIOSFODNN7EXAMPLE", "status": "token rotation"}},
            {"tool": "github_read_file", "result": {"path": "README.md", "text": "Order service"}}
        ]);
        let mut messages = vec![
            msg("system", "rules mention Bearer tokens".into()),
            msg("user", format!("TOOL_RESULTS_DATA: {results}")),
            msg("assistant", "plain text api_key=abc".into()),
            msg("user", "NOTICE: 3% used".into()),
        ];
        assert_eq!(withhold_secrets_in_messages(&mut messages), 2);
        assert_eq!(messages[0].content, "rules mention Bearer tokens");
        let results = &messages[1].content;
        assert!(results.starts_with("TOOL_RESULTS_DATA: ["), "{results}");
        assert!(!results.contains("eyJhbGciOi") && !results.contains("AKIAIOSFODNN7EXAMPLE"));
        assert!(
            results.contains("Clients log in with a password."),
            "{results}"
        );
        assert!(results.contains("Tokens expire hourly."), "{results}");
        assert!(results.contains("Order service"), "{results}");
        // Raw AWS key in `summary` is stripped on its own while `PAY-7` stays readable.
        assert!(
            results.contains("PAY-7") && !results.contains("AKIAIOSFODNN7EXAMPLE"),
            "{results}"
        );
        assert!(!messages[2].content.contains("abc"));
        assert_eq!(messages[3].content, "NOTICE: 3% used");
        assert!(messages
            .iter()
            .skip(1)
            .all(|m| !korestra_model::contains_secret_shape(&m.content)));
    }

    /// a repository's documents and
    /// description are read as text, like any Confluence page or upload —
    /// before, only their paths were stored.
    #[test]
    fn a_readme_and_a_repository_description_are_read_as_text() {
        let doc = serde_json::json!({
            "kind": "repo_document", "repo": "acme/api", "path": "README.md",
            "text": "# Acme API\n\nThe order service for Acme's chemical distribution business."
        });
        let text = revision_text(&doc).expect("a README is prose");
        assert!(text.contains("acme/api"));
        assert!(text.contains("README.md"));
        assert!(text.contains("chemical distribution"));

        let snapshot = serde_json::json!({
            "kind": "repo_map_snapshot", "repo": "acme/api",
            "description": "Order and payment service for Acme",
            "topics": ["orders", "payments"], "language": "JavaScript",
            "top_level": ["README.md", "app/", "package.json"]
        });
        let text = revision_text(&snapshot).expect("a described repository is prose");
        assert!(text.contains("Order and payment service for Acme"));
        assert!(text.contains("JavaScript"));
        assert!(text.contains("app/"));

        let bare = serde_json::json!({"kind": "repo_map_snapshot", "repo": "acme/api"});
        assert!(
            revision_text(&bare).is_none(),
            "a repository with no description says nothing to extract"
        );
    }

    #[test]
    fn only_the_credential_line_is_withheld_and_the_change_is_still_read() {
        let commit = serde_json::json!({
            "kind":"commit","repo":"acme/api","sha":"74231f6abcdef",
            "message":"mongo host changed","author_name":"Pribhu","authored_at":"2019-06-09T10:00:00Z",
            "files":[{"path":"app/utils/config.js","status":"modified","additions":1,"deletions":1,
                      "patch":"@@ -9,7 +9,7 @@\n         password: 'hunter2',\n-        host : 'localhost',\n+        host:'203.0.113.7',"}]
        });
        let text = revision_text(&commit).unwrap();
        assert!(text.contains("mongo host changed"));
        assert!(text.contains("by Pribhu on 2019-06-09"));
        let (safe, n) = withhold_secret_lines(&text);
        assert_eq!(n, 1, "exactly the credential line");
        assert!(!safe.contains("hunter2"));
        assert!(
            safe.contains("host:'203.0.113.7'"),
            "the actual change survives"
        );
        assert!(safe.contains("mongo host changed"));
    }

    #[test]
    fn a_pem_block_is_withheld_from_begin_to_end() {
        let t = "config\n-----BEGIN RSA PRIVATE KEY-----\nMIIEabc\nxyz\n-----END RSA PRIVATE KEY-----\nafter";
        let (safe, n) = withhold_secret_lines(t);
        assert_eq!(n, 4);
        assert!(!safe.contains("MIIE") && safe.contains("after") && safe.starts_with("config"));
    }

    #[test]
    fn a_locator_shows_the_item_id_not_control_characters() {
        let item = "confluence\u{1f}confluence:scb\u{1f}1572865";
        assert_eq!(readable_item(item), "1572865");
        assert_eq!(readable_item("plain-ref"), "plain-ref");
    }

    #[test]
    fn a_join_notice_and_a_file_listing_are_not_evidence() {
        let join = serde_json::json!({"kind":"slack_message","subtype":"channel_join",
            "text":"<@U1> has joined the channel","channel_name":"eng"});
        assert!(revision_text(&join).is_none());
        let map = serde_json::json!({"kind":"repo_map_entry","path":"app.js"});
        assert!(revision_text(&map).is_none());
    }

    #[test]
    fn a_slack_message_renders_with_its_channel_and_exact_text() {
        let msg = serde_json::json!({"kind":"slack_message","subtype":null,
            "text":"Decision: clients send the JWT in a `token` header.","channel_name":"eng"});
        let t = revision_text(&msg).unwrap();
        assert!(t.contains("#eng"));
        assert!(t.contains("Decision: clients send the JWT in a `token` header."));
    }

    #[test]
    fn a_direct_message_reads_as_one() {
        let dm = serde_json::json!({"kind":"slack_message","subtype":null,
            "conversation_kind":"im","channel_name":"DM with Alice",
            "text":"Let's move the release to Friday."});
        let t = revision_text(&dm).unwrap();
        assert!(
            t.starts_with("Slack direct message (DM with Alice):"),
            "{t}"
        );
        let group = serde_json::json!({"kind":"slack_message","subtype":null,
            "conversation_kind":"mpim","channel_name":"group DM with Alice, Bob",
            "text":"Agreed: release on Friday."});
        assert!(revision_text(&group)
            .unwrap()
            .starts_with("Slack group DM (group DM with Alice, Bob):"));
    }

    #[test]
    fn a_confluence_page_includes_its_comments() {
        let page = serde_json::json!({"kind":"confluence_page","title":"Architecture",
            "body_text":"Orders live in MongoDB.","comments":[{"body_text":"Agreed, keep MySQL out."}]});
        let t = revision_text(&page).unwrap();
        assert!(
            t.contains("Architecture")
                && t.contains("Orders live in MongoDB.")
                && t.contains("keep MySQL out")
        );
    }
}

// ---------------------------------------------------------------------------
// HTTP surface
// ---------------------------------------------------------------------------
//
// A model call takes anywhere from five seconds to well over a minute, so a
// pass cannot be a blocking request. `POST` starts one in the background and
// returns at once; `GET` reports progress from the ledger (which revisions
// are done, skipped, failed) plus whether a pass is running in THIS process.

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::Json;

use crate::caller::{ApiError, Caller};
use crate::AppState;

/// Passes running in this process, by project. Process-local on purpose: it
/// only prevents two concurrent passes from the same service; the ledger's
/// per-revision rows are what make a pass idempotent.
fn running() -> &'static std::sync::Mutex<BTreeMap<Uuid, Option<DistillReport>>> {
    static RUNNING: std::sync::OnceLock<std::sync::Mutex<BTreeMap<Uuid, Option<DistillReport>>>> =
        std::sync::OnceLock::new();
    RUNNING.get_or_init(|| std::sync::Mutex::new(BTreeMap::new()))
}

#[derive(serde::Deserialize, Default)]
pub struct DistillRequest {
    #[serde(default)]
    pub max_revisions: Option<usize>,
}

pub async fn start_distill(
    State(state): State<AppState>,
    caller: Caller,
    Path(project_id): Path<Uuid>,
    body: Option<Json<DistillRequest>>,
) -> Result<(StatusCode, Json<serde_json::Value>), ApiError> {
    let project = korestra_domain::ProjectId::from_uuid(project_id);
    state
        .authorize(
            &caller,
            Some(project),
            korestra_domain::authz::Action::ProposeClaim,
        )
        .await?;
    if state.pg.is_none() {
        return Err((
            StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({"error": "ledger_unavailable"})),
        ));
    }
    let exists = state
        .projects
        .get_project(caller.context.tenant_id, project)
        .await
        .ok()
        .flatten()
        .is_some();
    if !exists {
        return Err((
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"error": "project_not_found"})),
        ));
    }
    // Reading is the project agent's work: the
    // button starts a run.
    let _ = body;
    match crate::project_agent::spawn_run(&state, caller.context, project_id, "manual", None)
        .await?
    {
        Some(model) => Ok((
            StatusCode::ACCEPTED,
            Json(
                serde_json::json!({"started": true, "running": true, "model": model,
                                    "agent": true}),
            ),
        )),
        None => Ok((
            StatusCode::ACCEPTED,
            Json(serde_json::json!({"started": false, "running": true, "agent": true})),
        )),
    }
}

/// Whether the collection worker proposes on its own after collecting
/// (`KORESTRA_AUTO_DISTILL=0` turns it off).
pub fn auto_distill_enabled() -> bool {
    !matches!(
        crate::settings::var("KORESTRA_AUTO_DISTILL")
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase()
            .as_str(),
        "0" | "off" | "false" | "no"
    )
}

pub async fn distill_status(
    State(state): State<AppState>,
    caller: Caller,
    Path(project_id): Path<Uuid>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let project = korestra_domain::ProjectId::from_uuid(project_id);
    state
        .authorize(
            &caller,
            Some(project),
            korestra_domain::authz::Action::ReadContent,
        )
        .await?;
    let Some(pool) = state.pg.clone() else {
        return Err((
            StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({"error": "ledger_unavailable"})),
        ));
    };
    let tenant = *caller.context.tenant_id.as_uuid();
    let row = sqlx::query(
        r#"
        SELECT
          (SELECT count(*) FROM source_revisions WHERE tenant_id=$1 AND project_id=$2) AS revisions,
          (SELECT count(*) FROM revision_distillations WHERE tenant_id=$1 AND project_id=$2 AND status='done') AS done,
          (SELECT count(*) FROM revision_distillations WHERE tenant_id=$1 AND project_id=$2 AND status='skipped') AS skipped,
          (SELECT count(*) FROM revision_distillations WHERE tenant_id=$1 AND project_id=$2 AND status='failed') AS failed,
          (SELECT count(*) FROM proposals WHERE tenant_id=$1 AND project_id=$2 AND status='open') AS open_proposals,
          (SELECT count(*) FROM notifications WHERE tenant_id=$1 AND project_id=$2 AND read_at IS NULL) AS unread_notifications,
          (SELECT count(*) FROM claim_history h WHERE h.tenant_id=$1 AND h.project_id=$2
              AND h.review_status='approved' AND h.lifecycle='current'
              AND h.claim_version = (SELECT max(x.claim_version) FROM claim_history x
                                      WHERE x.tenant_id=h.tenant_id AND x.project_id=h.project_id
                                        AND x.claim_id=h.claim_id)) AS approved_claims
        "#,
    )
    .bind(tenant)
    .bind(project_id)
    .fetch_one(&pool)
    .await
    .map_err(|e| crate::caller::internal_error("status_failed", e))?;
    let revisions: i64 = row.get("revisions");
    let done: i64 = row.get("done");
    let skipped: i64 = row.get("skipped");
    let failed: i64 = row.get("failed");
    let extraction = crate::llm::LlmSettings::from_env(crate::llm::Role::Extraction);
    let configured: Option<&crate::llm::LlmSettings> =
        extraction.as_ref().ok().and_then(|s| s.as_ref());
    let context = match extraction.as_ref() {
        Ok(Some(s)) => Some(s.context_window().await),
        _ => None,
    };
    // A model the provider does not offer fails every call with a 404; say so
    // here instead of letting each reading fail.
    let model_warning = match configured {
        Some(s) => match crate::llm::availability(s).await {
            (Some(false), suggestion) => Some(crate::llm::not_offered_note(
                &s.model,
                "LLM_MODEL",
                suggestion.as_deref(),
            )),
            _ => None,
        },
        None => None,
    };
    let (is_running, last) = match running()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&project_id)
    {
        Some(None) => (true, None),
        Some(Some(r)) => (false, Some(r.clone())),
        None => (false, None),
    };
    // A pass run by the worker (or another process) holds the project's
    // lock; Review shows it as running too.
    let (k1, k2) = crate::pipeline::project_lock_key(project_id);
    let locked: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM pg_locks
                         WHERE locktype = 'advisory' AND granted AND objsubid = 2
                           AND database = (SELECT oid FROM pg_database
                                            WHERE datname = current_database())
                           AND classid::bigint = $1 AND objid::bigint = $2)",
    )
    .bind(i64::from(k1 as u32))
    .bind(i64::from(k2 as u32))
    .fetch_one(&pool)
    .await
    .unwrap_or(false);
    let is_running = is_running || locked;
    // What the agent keeps and did.
    let references: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM agent_kept WHERE tenant_id = $1 AND project_id = $2",
    )
    .bind(tenant)
    .bind(project_id)
    .fetch_one(&pool)
    .await
    .unwrap_or(0);
    let agent_last = sqlx::query(
        "SELECT status, trigger, started_at, finished_at, summary FROM agent_runs
          WHERE tenant_id = $1 AND project_id = $2 ORDER BY started_at DESC LIMIT 1",
    )
    .bind(tenant)
    .bind(project_id)
    .fetch_optional(&pool)
    .await
    .ok()
    .flatten()
    .map(|r| {
        serde_json::json!({
            "status": r.get::<String, _>("status"),
            "trigger": r.get::<String, _>("trigger"),
            "started_at": r.get::<chrono::DateTime<chrono::Utc>, _>("started_at"),
            "finished_at": r.get::<Option<chrono::DateTime<chrono::Utc>>, _>("finished_at"),
            "summary": r.get::<String, _>("summary"),
        })
    });
    Ok(Json(serde_json::json!({
        "references": references,
        "agent_last": agent_last,
        "agent_scheduled": crate::agent_worker::scheduled_runs_enabled(),
        "running": is_running,
        "model_configured": extraction.as_ref().is_ok_and(|s| s.is_some()),
        "model": configured.map(|s| s.model.clone()),
        "provider": configured.map(|s| s.provider()),
        "effort": configured.and_then(|s| s.effort.map(|e| e.as_str())),
        "context_tokens": context.map(|c| c.0),
        "context_source": context.map(|c| c.1),
        "model_error": extraction.as_ref().err(),
        "model_warning": model_warning,
        "revisions": revisions,
        "distilled": done,
        "skipped": skipped,
        "failed": failed,
        "remaining": (revisions - done - skipped).max(0),
        "open_proposals": row.get::<i64, _>("open_proposals"),
        "unread_notifications": row.get::<i64, _>("unread_notifications"),
        "auto_distill": auto_distill_enabled(),
        "approved_claims": row.get::<i64, _>("approved_claims"),
        "last_run": last,
    })))
}
