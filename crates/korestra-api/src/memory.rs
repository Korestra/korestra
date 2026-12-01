// SPDX-License-Identifier: Apache-2.0
//! The memory agent:
//! after a Submit it rewrites the project's memory document — a
//! cited summary of approved claims — and keeps each version.

use std::path::Path as FsPath;

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::Json;
use serde::Serialize;
use serde_json::{json, Value};
use sqlx::{PgPool, Row};
use uuid::Uuid;

use korestra_model::{
    apply_section_edits, memory_claim_tokens, memory_document_overhead_tokens,
    memory_update_overhead_tokens, merge_memory_parts, render_memory_sections,
    split_memory_sections, validate_memory_document, Budget, GatewayError, MemoryClaim,
    MemoryDocRequest, MemorySection, MemoryUpdateRequest, ModelService,
};

use crate::caller::Caller;
use crate::AppState;

/// The most of the project's description each call is shown (context
/// only, sent with every call).
const DESCRIPTION_TOKENS: usize = 2_000;

#[derive(Debug, Clone, Default, Serialize)]
pub struct MemoryReport {
    pub version: i32,
    /// Approved claims the document was written from.
    pub claims: usize,
    pub lines_dropped: usize,
    pub unknown_citations: usize,
    pub model_calls: usize,
    pub notes: Vec<String>,
    /// No approved statement changed since the current document: nothing
    /// was written (`version` is the current one).
    pub unchanged: bool,
}

impl MemoryReport {
    /// The outcome in words, as a submission and the Activity view show it.
    pub fn status(&self) -> String {
        if self.unchanged && self.version == 0 {
            "unchanged: nothing is approved yet".to_string()
        } else if self.unchanged {
            format!(
                "unchanged: version {} (no approved statement changed)",
                self.version
            )
        } else {
            format!(
                "rewritten: version {}, {} claim(s), {} line(s) dropped",
                self.version, self.claims, self.lines_dropped
            )
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum MemoryError {
    #[error("database: {0}")]
    Db(#[from] sqlx::Error),
    #[error("model: {0}")]
    Model(#[from] GatewayError),
    #[error("the project does not exist")]
    NoProject,
}

/// Approved, current claims of a project, newest version of each, in the
/// order they were first published — so what is published later comes last
/// in a whole write's batches.
pub(crate) async fn approved_claims(
    pool: &PgPool,
    tenant: Uuid,
    project: Uuid,
) -> Result<Vec<(Uuid, String, String)>, sqlx::Error> {
    let rows = sqlx::query(
        r#"
        SELECT h.claim_id, h.kind,
               COALESCE(NULLIF(h.statement, ''),
                        h.subject || ' ' || h.predicate || ' ' || h.object_value) AS statement
          FROM claim_history h
         WHERE h.tenant_id = $1 AND h.project_id = $2
           AND h.review_status = 'approved' AND h.lifecycle = 'current'
           AND h.claim_version = (SELECT max(x.claim_version) FROM claim_history x
                                   WHERE x.tenant_id = h.tenant_id AND x.project_id = h.project_id
                                     AND x.claim_id = h.claim_id)
           AND NOT EXISTS (SELECT 1 FROM claim_tombstones t
                            WHERE t.tenant_id = h.tenant_id AND t.project_id = h.project_id
                              AND t.claim_id = h.claim_id)
         ORDER BY (SELECT min(f.known_at) FROM claim_history f
                    WHERE f.tenant_id = h.tenant_id AND f.project_id = h.project_id
                      AND f.claim_id = h.claim_id),
                  h.claim_id
        "#,
    )
    .bind(tenant)
    .bind(project)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|r| (r.get("claim_id"), r.get("kind"), r.get("statement")))
        .collect())
}

/// What the reviewer decided in a submission, in words, for the model's
/// context.
async fn changes_of(
    pool: &PgPool,
    tenant: Uuid,
    project: Uuid,
    submission: Uuid,
) -> Result<Vec<String>, sqlx::Error> {
    let row: Option<(Value,)> = sqlx::query_as(
        "SELECT results FROM review_submissions
          WHERE tenant_id = $1 AND project_id = $2 AND id = $3",
    )
    .bind(tenant)
    .bind(project)
    .bind(submission)
    .fetch_optional(pool)
    .await?;
    let mut out = Vec::new();
    for r in row
        .and_then(|(v,)| v.as_array().cloned())
        .unwrap_or_default()
    {
        if r["outcome"] != "applied" {
            continue;
        }
        let Some(id) = r["proposal_id"]
            .as_str()
            .and_then(|s| Uuid::parse_str(s).ok())
        else {
            continue;
        };
        let title: Option<String> = sqlx::query_scalar(
            "SELECT title FROM proposals WHERE tenant_id = $1 AND project_id = $2 AND id = $3",
        )
        .bind(tenant)
        .bind(project)
        .bind(id)
        .fetch_optional(pool)
        .await?;
        let what = match r["action"].as_str().unwrap_or("") {
            "approve" => "approved",
            "reject" => "rejected",
            // Changes nothing in memory; each title would be repeated in
            // every part's prompt.
            "mark_read" => continue,
            other => other,
        };
        out.push(format!("{what}: {}", title.unwrap_or_default()));
    }
    Ok(out)
}

fn short(id: Uuid) -> String {
    id.simple().to_string()[..8].to_string()
}

/// Writes tried before the latest statements are written as they are.
const MAX_WRITE_ATTEMPTS: usize = 3;

/// How much of the document a write asks the model for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Rewrite {
    /// Nothing when no statement changed; otherwise an update of the current
    /// document: the model reads all of it and edits the sections that change.
    Changed,
    /// The whole document from the statements alone: a person asked for it.
    Whole,
}

/// Which statements memory holds now: each claim's latest version.
async fn claims_fingerprint<'e, E>(
    db: E,
    tenant: Uuid,
    project: Uuid,
) -> Result<String, sqlx::Error>
where
    E: sqlx::Executor<'e, Database = sqlx::Postgres>,
{
    sqlx::query_scalar(
        "SELECT COALESCE(string_agg(h.claim_id::text || ':' || h.claim_version::text, ','
                                    ORDER BY h.claim_id), '')
           FROM claim_history h
          WHERE h.tenant_id = $1 AND h.project_id = $2
            AND h.claim_version = (SELECT max(x.claim_version) FROM claim_history x
                                    WHERE x.tenant_id = h.tenant_id AND x.project_id = h.project_id
                                      AND x.claim_id = h.claim_id)
            AND NOT EXISTS (SELECT 1 FROM claim_tombstones t
                             WHERE t.tenant_id = h.tenant_id AND t.project_id = h.project_id
                               AND t.claim_id = h.claim_id)",
    )
    .bind(tenant)
    .bind(project)
    .fetch_one(db)
    .await
}

/// The current document as it was stored.
struct Written {
    version: i32,
    /// The claim versions it was written from (`claims_fingerprint`).
    fingerprint: Option<String>,
    content: String,
    claims: i32,
}

async fn latest_written(
    pool: &PgPool,
    tenant: Uuid,
    project: Uuid,
) -> Result<Option<Written>, sqlx::Error> {
    let row = sqlx::query(
        "SELECT version, claims_fingerprint, content, claim_count FROM memory_documents
          WHERE tenant_id = $1 AND project_id = $2 ORDER BY version DESC LIMIT 1",
    )
    .bind(tenant)
    .bind(project)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(|r| Written {
        version: r.get("version"),
        fingerprint: r.get("claims_fingerprint"),
        content: r.get("content"),
        claims: r.get("claim_count"),
    }))
}

/// Approved statements as the model is shown them; one that looks like a
/// credential is withheld (and said so).
fn memory_claims(rows: Vec<(Uuid, String, String)>, notes: &mut Vec<String>) -> Vec<MemoryClaim> {
    let mut out = Vec::new();
    for (id, kind, statement) in rows {
        if korestra_model::contains_secret_shape(&statement) {
            notes.push(format!(
                "claim {} withheld: looks like a credential",
                short(id)
            ));
            continue;
        }
        out.push(MemoryClaim {
            id: short(id),
            kind,
            statement,
        });
    }
    out
}

/// The approved statements a document was written from, read back through
/// the claim versions its fingerprint names.
async fn claims_written_from(
    pool: &PgPool,
    tenant: Uuid,
    project: Uuid,
    fingerprint: &str,
) -> Result<Vec<MemoryClaim>, sqlx::Error> {
    let (ids, versions): (Vec<Uuid>, Vec<i32>) = fingerprint
        .split(',')
        .filter_map(|pair| {
            let (id, version) = pair.rsplit_once(':')?;
            Some((Uuid::parse_str(id).ok()?, version.parse::<i32>().ok()?))
        })
        .unzip();
    let rows = sqlx::query(
        r#"
        SELECT h.claim_id, h.kind,
               COALESCE(NULLIF(h.statement, ''),
                        h.subject || ' ' || h.predicate || ' ' || h.object_value) AS statement
          FROM claim_history h
          JOIN unnest($3::uuid[], $4::int[]) AS f(claim_id, claim_version)
            ON f.claim_id = h.claim_id AND f.claim_version = h.claim_version
         WHERE h.tenant_id = $1 AND h.project_id = $2
           AND h.review_status = 'approved' AND h.lifecycle = 'current'
        "#,
    )
    .bind(tenant)
    .bind(project)
    .bind(&ids)
    .bind(&versions)
    .fetch_all(pool)
    .await?;
    let rows = rows
        .into_iter()
        .map(|r| (r.get("claim_id"), r.get("kind"), r.get("statement")))
        .collect();
    Ok(memory_claims(rows, &mut Vec::new()))
}

/// What changed between the statements a document was written from and now.
#[derive(Debug, Default)]
struct Delta {
    added: Vec<MemoryClaim>,
    /// (as written from, as it is now)
    changed: Vec<(MemoryClaim, MemoryClaim)>,
    withdrawn: Vec<MemoryClaim>,
}

impl Delta {
    fn between(before: &[MemoryClaim], now: &[MemoryClaim]) -> Self {
        let was: std::collections::HashMap<&str, &MemoryClaim> =
            before.iter().map(|c| (c.id.as_str(), c)).collect();
        let is: std::collections::HashSet<&str> = now.iter().map(|c| c.id.as_str()).collect();
        let mut delta = Delta::default();
        for c in now {
            match was.get(c.id.as_str()) {
                None => delta.added.push(c.clone()),
                Some(w) if w.kind != c.kind || w.statement != c.statement => {
                    delta.changed.push(((*w).clone(), c.clone()))
                }
                Some(_) => {}
            }
        }
        delta.withdrawn = before
            .iter()
            .filter(|c| !is.contains(c.id.as_str()))
            .cloned()
            .collect();
        delta
    }

    fn is_empty(&self) -> bool {
        self.added.is_empty() && self.changed.is_empty() && self.withdrawn.is_empty()
    }
}

/// Statements cited before an update, still current, and cited nowhere
/// after it — the update left them out (a live model deleted approved
/// statements a newer one contradicted) — go back under the heading they
/// were under: their earlier lines, or the new wording of one reworded.
/// Returns how many were put back.
fn put_back(
    before: &[MemorySection],
    after: &mut Vec<MemorySection>,
    current: &std::collections::BTreeSet<String>,
    reworded: &std::collections::HashMap<String, String>,
) -> usize {
    let still = cited_ids(&render_memory_sections(after));
    let missing: Vec<String> = cited_ids(&render_memory_sections(before))
        .into_iter()
        .filter(|id| current.contains(id) && !still.contains(id))
        .collect();
    for id in &missing {
        let Some(at) = before.iter().position(|s| s.cites(id)) else {
            continue;
        };
        let section = &before[at];
        let mark = format!("[C:{id}]");
        let lines: Vec<String> = match reworded.get(id) {
            Some(statement) => vec![format!("- {statement} {mark}")],
            None => section
                .body
                .iter()
                .filter(|l| l.contains(&mark))
                .cloned()
                .collect(),
        };
        match after.iter_mut().find(|s| s.heading == section.heading) {
            Some(s) => {
                for l in lines {
                    if !s.body.contains(&l) {
                        s.body.push(l);
                    }
                }
            }
            None => {
                // After the nearest section before it that is still there.
                let place = before[..at]
                    .iter()
                    .rev()
                    .find_map(|b| after.iter().position(|s| s.heading == b.heading))
                    .map_or(0, |i| i + 1);
                after.insert(
                    place,
                    MemorySection {
                        heading: section.heading.clone(),
                        body: lines,
                    },
                );
            }
        }
    }
    missing.len()
}

/// Statements in order, in batches of at most `room` tokens (a statement
/// larger than that goes alone).
fn batches(claims: &[MemoryClaim], room: usize) -> Vec<Vec<MemoryClaim>> {
    let mut out: Vec<Vec<MemoryClaim>> = Vec::new();
    let mut used = 0;
    for c in claims {
        let t = memory_claim_tokens(c);
        match out.last_mut() {
            Some(batch) if used + t <= room => batch.push(c.clone()),
            _ => {
                out.push(vec![c.clone()]);
                used = 0;
            }
        }
        used += t;
    }
    out
}

/// Writes and updates one project's document with one model.
struct Writer<'a> {
    model: &'a ModelService,
    /// Project, description and the reviewer's decisions; no claims.
    base: MemoryDocRequest,
    budget: usize,
    /// What one answer can restate: a third of the output limit (thinking
    /// shares it on some models), so it is written within one call.
    answer_room: usize,
}

impl<'a> Writer<'a> {
    fn new(
        model: &'a ModelService,
        tenant: Uuid,
        name: &str,
        description: &str,
        decisions: Vec<String>,
    ) -> Self {
        let budget = model.input_budget_tokens();
        // The description is context; a long one is cut, since every call
        // carries it.
        let description: String = description
            .chars()
            .take(korestra_model::chars_for_tokens(
                (budget / 8).min(DESCRIPTION_TOKENS),
            ))
            .collect();
        Writer {
            model,
            base: MemoryDocRequest {
                context: korestra_domain::RequestContext::new(
                    korestra_domain::TenantId::from_uuid(tenant),
                    korestra_domain::PrincipalId::from_uuid(Uuid::nil()),
                ),
                purpose: "memory_document".into(),
                policy_epoch: "local".into(),
                budget: Budget {
                    max_total_cost_micros: u64::MAX,
                },
                project_name: name.to_string(),
                description,
                previous: None,
                changes: decisions,
                claims: vec![],
                part: None,
            },
            budget,
            answer_room: (model.output_reserve_tokens() as usize / 3).max(1),
        }
    }

    /// The whole document from the statements alone: the first batch is
    /// written, and every next one is applied as an update that reads what
    /// the batches before it wrote.
    async fn whole(
        &self,
        claims: &[MemoryClaim],
        report: &mut MemoryReport,
    ) -> Result<String, MemoryError> {
        let room = self
            .budget
            .saturating_sub(memory_document_overhead_tokens(&self.base))
            .min(self.answer_room)
            .max(1);
        let mut all = batches(claims, room).into_iter();
        let first = all.next().unwrap_or_default();
        let result = self
            .model
            .run_memory_document(&MemoryDocRequest {
                claims: first,
                ..self.base.clone()
            })
            .await?;
        report.model_calls += 1;
        report.lines_dropped += result.document.lines_dropped;
        report.unknown_citations += result.document.unknown_citations;
        let later: Vec<MemoryClaim> = all.flatten().collect();
        if later.is_empty() {
            return Ok(result.document.content);
        }
        let delta = Delta {
            added: later,
            ..Default::default()
        };
        self.update(result.document.content, delta, claims, report)
            .await
    }

    /// Bring `doc` up to date with `delta`. The model reads the whole
    /// document — or, when it does not fit, every heading and as many
    /// sections as fit — and edits every section that changes; new
    /// statements too many for one answer go in batches, each reading what
    /// the one before left. Checked here: only current claims may be cited,
    /// a line left citing nothing goes, sections with one heading merge.
    async fn update(
        &self,
        mut doc: String,
        delta: Delta,
        now: &[MemoryClaim],
        report: &mut MemoryReport,
    ) -> Result<String, MemoryError> {
        let allowed: std::collections::BTreeSet<String> =
            now.iter().map(|c| c.id.clone()).collect();
        let room = (self.answer_room / 2).min(self.budget / 4).max(1);
        let mut added = batches(&delta.added, room);
        if added.is_empty() {
            added.push(Vec::new());
        }
        if added.len() > 1 {
            report.notes.push(format!(
                "{} new statement(s) applied in {} batches, each reading what the one before wrote",
                delta.added.len(),
                added.len()
            ));
        }
        let (mut changed, mut withdrawn) = (delta.changed, delta.withdrawn);
        for batch in added {
            let sections = split_memory_sections(&doc);
            let mut req = MemoryUpdateRequest {
                context: self.base.context,
                purpose: self.base.purpose.clone(),
                policy_epoch: self.base.policy_epoch.clone(),
                budget: self.base.budget,
                project_name: self.base.project_name.clone(),
                description: self.base.description.clone(),
                decisions: self.base.changes.clone(),
                shown: vec![true; sections.len()],
                sections,
                added: batch,
                changed: std::mem::take(&mut changed),
                withdrawn: std::mem::take(&mut withdrawn),
            };
            req.shown = self.shown(&req);
            let hidden = req.shown.iter().filter(|s| !**s).count();
            if hidden > 0 {
                report.notes.push(format!(
                    "the memory is larger than the model's input: {hidden} of {} section(s) shown \
                     by heading only (they could only be added to)",
                    req.sections.len()
                ));
            }
            let result = self.model.run_memory_update(&req).await?;
            report.model_calls += 1;
            let before = req.sections.clone();
            let (mut sections, done) = apply_section_edits(req.sections, &result.edits, &req.shown);
            let reworded: std::collections::HashMap<String, String> = req
                .changed
                .iter()
                .map(|(_, now)| (now.id.clone(), now.statement.clone()))
                .collect();
            let restored = put_back(&before, &mut sections, &allowed, &reworded);
            if restored > 0 {
                report.notes.push(format!(
                    "{restored} statement(s) the update left out put back where they were"
                ));
            }
            report.notes.push(format!(
                "updated: {} section(s) rewritten, {} added to, {} new, {} removed",
                done.replaced, done.appended, done.added, done.deleted
            ));
            if done.ignored > 0 {
                report.notes.push(format!(
                    "{} edit(s) ignored: no such section, or one not shown replaced",
                    done.ignored
                ));
            }
            let checked = validate_memory_document(&render_memory_sections(&sections), &allowed);
            report.lines_dropped += checked.lines_dropped;
            report.unknown_citations += checked.unknown_citations;
            doc = merge_memory_parts(&[checked.content]);
        }
        Ok(doc)
    }

    /// Which sections an update shows in full: all when they fit; otherwise
    /// first those citing a changed or withdrawn statement, then the others
    /// in order, while they fit.
    fn shown(&self, req: &MemoryUpdateRequest) -> Vec<bool> {
        let sizes: Vec<usize> = req.sections.iter().map(MemorySection::tokens).collect();
        let mut left = self
            .budget
            .saturating_sub(memory_update_overhead_tokens(req));
        if sizes.iter().sum::<usize>() <= left {
            return vec![true; sizes.len()];
        }
        let touched = |s: &MemorySection| {
            req.changed
                .iter()
                .map(|(_, c)| c)
                .chain(&req.withdrawn)
                .any(|c| s.cites(&c.id))
        };
        let (first, then): (Vec<usize>, Vec<usize>) =
            (0..sizes.len()).partition(|i| touched(&req.sections[*i]));
        let mut shown = vec![false; sizes.len()];
        for i in first.into_iter().chain(then) {
            if sizes[i] <= left {
                left -= sizes[i];
                shown[i] = true;
            }
        }
        shown
    }
}

/// Rewrite the whole project memory document and store it as the next
/// version — what a person asks for with "Rewrite memory now". `folder` is
/// the project's own folder; the document is mirrored there as `MEMORY.md`.
pub async fn rewrite_memory(
    pool: &PgPool,
    model: &ModelService,
    model_name: &str,
    tenant: Uuid,
    project: Uuid,
    submission: Option<Uuid>,
    folder: Option<&FsPath>,
) -> Result<MemoryReport, MemoryError> {
    write_memory(
        pool,
        model,
        model_name,
        (tenant, project),
        submission,
        folder,
        Rewrite::Whole,
    )
    .await
}

/// Bring the memory document up to date after statements were decided or
/// published: nothing is written when no approved statement changed;
/// otherwise the model reads the whole current document with what changed
/// and edits every section that changes.
pub async fn update_memory(
    pool: &PgPool,
    model: &ModelService,
    model_name: &str,
    tenant: Uuid,
    project: Uuid,
    submission: Option<Uuid>,
    folder: Option<&FsPath>,
) -> Result<MemoryReport, MemoryError> {
    write_memory(
        pool,
        model,
        model_name,
        (tenant, project),
        submission,
        folder,
        Rewrite::Changed,
    )
    .await
}

/// One memory writer per project at a time, in every process: a write that
/// waited sees what the one before it wrote (a Submit made while a run's
/// write was running wrote the whole document a second time). The lock is
/// held by a connection of its own, so it ends with it however the write
/// ends (a timeout drops it).
///
/// A Submit that has to wait says so on its row (`memory_status` =
/// `waiting: …`) until its turn comes: "Applying…" for minutes read as work
/// being done.
pub async fn writer_lock(
    pool: &PgPool,
    (tenant, project): (Uuid, Uuid),
    submission: Option<Uuid>,
) -> Result<sqlx::PgConnection, sqlx::Error> {
    let mut lock = pool.acquire().await?.detach();
    if try_writer_lock_for(&mut lock, project).await? {
        return Ok(lock);
    }
    let status = |text: &'static str| {
        sqlx::query(
            "UPDATE review_submissions SET memory_status = $4
              WHERE tenant_id = $1 AND project_id = $2 AND id = $3",
        )
        .bind(tenant)
        .bind(project)
        .bind(submission)
        .bind(text)
    };
    if submission.is_some() {
        status(WAITING).execute(pool).await?;
    }
    // Asked again every half second rather than one statement that waits:
    // a wait for the other writer is expected, and a long statement is
    // logged as a server problem (shared-mode e2e).
    while !try_writer_lock_for(&mut lock, project).await? {
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    }
    if submission.is_some() {
        status("rewriting").execute(pool).await?;
    }
    Ok(lock)
}

/// Take the project's memory-writer lock on `conn` if it is free.
pub async fn try_writer_lock_for(
    conn: &mut sqlx::PgConnection,
    project: Uuid,
) -> Result<bool, sqlx::Error> {
    let (k1, k2) = crate::pipeline::project_lock_key(project);
    sqlx::query_scalar("SELECT pg_try_advisory_lock($1, $2)")
        .bind(k1 ^ WRITER_LOCK)
        .bind(k2)
        .fetch_one(conn)
        .await
}

/// What a Submit's memory step says while another write holds the project.
pub const WAITING: &str =
    "waiting: another memory write (the agent's) is going on; this one starts when it ends";

/// Kept apart from the reading lock and the commit lock (`0x6d656d`).
const WRITER_LOCK: i32 = 0x6d65_6d77;

async fn write_memory(
    pool: &PgPool,
    model: &ModelService,
    model_name: &str,
    (tenant, project): (Uuid, Uuid),
    submission: Option<Uuid>,
    folder: Option<&FsPath>,
    mode: Rewrite,
) -> Result<MemoryReport, MemoryError> {
    use sqlx::Connection;
    let mut lock = writer_lock(pool, (tenant, project), submission).await?;
    let written = write_locked(
        pool,
        model,
        model_name,
        (tenant, project),
        submission,
        folder,
        mode,
    )
    .await;
    let (k1, k2) = crate::pipeline::project_lock_key(project);
    let _ = sqlx::query("SELECT pg_advisory_unlock($1, $2)")
        .bind(k1 ^ WRITER_LOCK)
        .bind(k2)
        .execute(&mut lock)
        .await;
    let _ = lock.close().await;
    written
}

async fn write_locked(
    pool: &PgPool,
    model: &ModelService,
    model_name: &str,
    (tenant, project): (Uuid, Uuid),
    submission: Option<Uuid>,
    folder: Option<&FsPath>,
    mode: Rewrite,
) -> Result<MemoryReport, MemoryError> {
    let meta: Option<(String, String)> =
        sqlx::query_as("SELECT name, description FROM projects WHERE tenant_id = $1 AND id = $2")
            .bind(tenant)
            .bind(project)
            .fetch_optional(pool)
            .await?;
    let (name, description) = meta.ok_or(MemoryError::NoProject)?;
    let mut report_notes_carry: Vec<String> = Vec::new();
    let mut earlier_calls = 0;
    // What an attempt wrote before memory changed under it, and the
    // statements it was written from: the next attempt updates it.
    let mut carried: Option<(String, Vec<MemoryClaim>)> = None;
    for attempt in 1..=MAX_WRITE_ATTEMPTS {
        let mut report = MemoryReport {
            notes: report_notes_carry.clone(),
            ..Default::default()
        };
        let fingerprint = claims_fingerprint(pool, tenant, project).await?;
        let current = latest_written(pool, tenant, project).await?;
        let unchanged = |report: &mut MemoryReport, w: &Written| {
            report.version = w.version;
            report.claims = w.claims as usize;
            report.unchanged = true;
            report.model_calls = earlier_calls;
        };
        if mode == Rewrite::Changed && carried.is_none() {
            if let Some(w) = current
                .as_ref()
                .filter(|w| w.fingerprint.as_deref() == Some(fingerprint.as_str()))
            {
                // The document already says what memory holds.
                unchanged(&mut report, w);
                return Ok(report);
            }
        }
        let claims = memory_claims(
            approved_claims(pool, tenant, project).await?,
            &mut report.notes,
        );
        report.claims = claims.len();
        // Nothing approved, and nothing (or an empty document) written
        // before: there is nothing to write — "Write it now" made a new empty
        // version at every click.
        if claims.is_empty() && current.as_ref().is_none_or(|c| c.claims == 0) {
            report.version = current.as_ref().map(|c| c.version).unwrap_or(0);
            report.unchanged = true;
            report.model_calls = earlier_calls;
            return Ok(report);
        }
        let changes = match submission {
            Some(s) => changes_of(pool, tenant, project, s).await?,
            None => Vec::new(),
        };

        let content = if claims.is_empty() {
            format!("# {name}\n\nNothing has been approved for this project yet.\n")
        } else {
            let writer = Writer::new(model, tenant, &name, &description, changes);
            // What an update starts from: what an earlier attempt wrote, else
            // the current document — unless a whole write was asked for, or
            // it cites nothing (nothing approved then, or a rebuild's
            // placeholder).
            let (base, from_stored) = match carried.take() {
                Some(b) => (Some(b), false),
                None => match &current {
                    Some(Written {
                        fingerprint: Some(fp),
                        content,
                        ..
                    }) if mode == Rewrite::Changed && content.contains("[C:") => (
                        Some((
                            content.clone(),
                            claims_written_from(pool, tenant, project, fp).await?,
                        )),
                        true,
                    ),
                    _ => (None, false),
                },
            };
            match base {
                Some((doc, before)) => {
                    let delta = Delta::between(&before, &claims);
                    if delta.is_empty() && from_stored {
                        // Claim versions moved but no approved statement's
                        // words did: the document stands.
                        if let Some(w) = &current {
                            unchanged(&mut report, w);
                            return Ok(report);
                        }
                    }
                    report.notes.push(format!(
                        "updated {}: {} statement(s) added, {} changed, {} withdrawn",
                        match (&current, from_stored) {
                            (Some(w), true) => format!("version {}", w.version),
                            _ => "what was just written".to_string(),
                        },
                        delta.added.len(),
                        delta.changed.len(),
                        delta.withdrawn.len()
                    ));
                    if delta.is_empty() {
                        doc
                    } else {
                        writer.update(doc, delta, &claims, &mut report).await?
                    }
                }
                None => writer.whole(&claims, &mut report).await?,
            }
        };
        if report.lines_dropped > 0 || report.unknown_citations > 0 {
            report.notes.push(format!(
                "{} line(s) without a citation dropped, {} unknown citation(s) removed",
                report.lines_dropped, report.unknown_citations
            ));
        }

        // Written on the latest memory only:
        // if the statements changed while the model wrote, what
        // was written is brought up to date with them.
        let mut tx = pool.begin().await?;
        let (k1, k2) = crate::pipeline::project_lock_key(project);
        sqlx::query("SELECT pg_advisory_xact_lock($1, $2)")
            .bind(k1 ^ 0x6d656d)
            .bind(k2)
            .execute(&mut *tx)
            .await?;
        let now = claims_fingerprint(&mut *tx, tenant, project).await?;
        if now != fingerprint && attempt < MAX_WRITE_ATTEMPTS {
            tx.rollback().await?;
            earlier_calls += report.model_calls;
            report_notes_carry.push(
                "memory changed while the document was being written; it was updated with the latest"
                    .to_string(),
            );
            carried = (!claims.is_empty()).then_some((content, claims));
            continue;
        }
        let version: i32 = sqlx::query_scalar(
            "INSERT INTO memory_documents (tenant_id, project_id, version, content, claim_count,
                                           model, submission_id, notes, created_at, claims_fingerprint,
                                           parts)
             SELECT $1, $2, COALESCE(max(version), 0) + 1, $3, $4, $5, $6, $7, NOW(), $8, '[]'::jsonb
               FROM memory_documents WHERE tenant_id = $1 AND project_id = $2
          RETURNING version",
        )
        .bind(tenant)
        .bind(project)
        .bind(&content)
        .bind(report.claims as i32)
        .bind(model_name)
        .bind(submission)
        .bind(json!(report.notes))
        .bind(&fingerprint)
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        // Copied into a source, it is Korestra's own words.
        if let Err(e) =
            crate::own_words::record_memory_document(pool, tenant, project, version, &content).await
        {
            tracing::warn!(error = %e, "the memory document's words could not be recorded");
        }
        report.model_calls += earlier_calls;
        report.version = version;
        if let Some(folder) = folder {
            // From the ledger, as every reader sees it: a revocation that
            // landed while this was written is already out of it.
            let _one = FILE_WRITES.lock().await;
            if let Err(e) = write_current(pool, tenant, project, folder).await {
                report
                    .notes
                    .push(format!("MEMORY.md could not be written: {e}"));
            }
        }
        return Ok(report);
    }
    unreachable!("the last attempt always writes")
}

/// The current memory document's text, if one was written.
pub async fn latest_content(
    pool: &PgPool,
    tenant: Uuid,
    project: Uuid,
) -> Result<Option<String>, sqlx::Error> {
    let content: Option<String> = sqlx::query_scalar(
        "SELECT content FROM memory_documents WHERE tenant_id = $1 AND project_id = $2
          ORDER BY version DESC LIMIT 1",
    )
    .bind(tenant)
    .bind(project)
    .fetch_optional(pool)
    .await?;
    let Some(content) = content else {
        return Ok(None);
    };
    // A revoked statement leaves every reader at once, not at the next
    // rewrite.
    let revoked = revoked_shorts(pool, tenant, project).await?;
    Ok(Some(without_lines_citing(&content, &revoked)))
}

/// The file a project's memory document is projected to.
const MEMORY_FILE: &str = "MEMORY.md";

/// One `MEMORY.md` write at a time in this process: a revocation's rewrite
/// and a memory write never interleave, so the last one written is the
/// ledger as it was then.
static FILE_WRITES: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// `MEMORY.md` in `folder` from the current document as every reader sees it
/// (`latest_content`: no line citing a revoked statement). Nothing is
/// written when the project has no document yet.
async fn write_current(
    pool: &PgPool,
    tenant: Uuid,
    project: Uuid,
    folder: &FsPath,
) -> Result<(), String> {
    let Some(content) = latest_content(pool, tenant, project)
        .await
        .map_err(|e| e.to_string())?
    else {
        return Ok(());
    };
    std::fs::create_dir_all(folder).map_err(|e| e.to_string())?;
    let partial = folder.join(format!(".{MEMORY_FILE}.partial"));
    std::fs::write(&partial, content)
        .and_then(|_| std::fs::rename(&partial, folder.join(MEMORY_FILE)))
        .map_err(|e| e.to_string())
}

/// The folders a project's `MEMORY.md` is written to: Korestra's own folder for
/// it (`own`, when known) and the folder recorded on the project.
async fn memory_folders(
    pool: &PgPool,
    tenant: Uuid,
    project: Uuid,
    own: Option<&FsPath>,
) -> Vec<std::path::PathBuf> {
    let recorded: Option<String> =
        sqlx::query_scalar("SELECT local_path FROM projects WHERE tenant_id = $1 AND id = $2")
            .bind(tenant)
            .bind(project)
            .fetch_optional(pool)
            .await
            .ok()
            .flatten()
            .filter(|p: &String| !p.trim().is_empty());
    let mut folders: Vec<std::path::PathBuf> = own.map(FsPath::to_path_buf).into_iter().collect();
    if let Some(r) = recorded.map(std::path::PathBuf::from) {
        if !folders.contains(&r) {
            folders.push(r);
        }
    }
    folders
}

/// After a revocation: each `MEMORY.md` of the project that exists is
/// rewritten from the current document at once — no model call, no waiting
/// for the next memory write. It is
/// a projection; the ledger is canonical. Returns what could not be written.
pub async fn refresh_files(
    pool: &PgPool,
    tenant: Uuid,
    project: Uuid,
    own: Option<&FsPath>,
) -> Vec<String> {
    let _one = FILE_WRITES.lock().await;
    let mut failed = Vec::new();
    for folder in memory_folders(pool, tenant, project, own).await {
        if !folder.join(MEMORY_FILE).exists() {
            continue;
        }
        if let Err(e) = write_current(pool, tenant, project, &folder).await {
            failed.push(format!("{}: {e}", folder.join(MEMORY_FILE).display()));
        }
    }
    failed
}

/// When the project is deleted: `MEMORY.md` leaves Korestra's own folder for it.
/// A folder recorded on the project elsewhere (older projects named their
/// own) is not Korestra's to delete from: its `MEMORY.md` is rewritten from the
/// current document, where every statement is now revoked. Returns what
/// could not be done.
pub async fn remove_files(
    pool: &PgPool,
    tenant: Uuid,
    project: Uuid,
    own: Option<&FsPath>,
) -> Vec<String> {
    let _one = FILE_WRITES.lock().await;
    let mut failed = Vec::new();
    for folder in memory_folders(pool, tenant, project, own).await {
        let file = folder.join(MEMORY_FILE);
        if !file.exists() {
            continue;
        }
        let done = if Some(folder.as_path()) == own {
            std::fs::remove_file(&file).map_err(|e| e.to_string())
        } else {
            write_current(pool, tenant, project, &folder).await
        };
        if let Err(e) = done {
            failed.push(format!("{}: {e}", file.display()));
        }
    }
    failed
}

/// The short ids (`[C:…]`) of a project's revoked statements.
pub(crate) async fn revoked_shorts(
    pool: &PgPool,
    tenant: Uuid,
    project: Uuid,
) -> Result<std::collections::BTreeSet<String>, sqlx::Error> {
    let ids: Vec<Uuid> = sqlx::query_scalar(
        "SELECT claim_id FROM claim_tombstones WHERE tenant_id = $1 AND project_id = $2",
    )
    .bind(tenant)
    .bind(project)
    .fetch_all(pool)
    .await?;
    Ok(ids.into_iter().map(short).collect())
}

/// The ids a line cites (`[C:…]`).
fn line_citations(line: &str) -> Vec<&str> {
    let mut ids = Vec::new();
    let mut rest = line;
    while let Some(i) = rest.find("[C:") {
        let after = &rest[i + 3..];
        match after.find(']') {
            Some(end) => {
                ids.push(after[..end].trim());
                rest = &after[end + 1..];
            }
            None => break,
        }
    }
    ids
}

/// `content` without the lines that cite any of `banned`.
pub(crate) fn without_lines_citing(
    content: &str,
    banned: &std::collections::BTreeSet<String>,
) -> String {
    if banned.is_empty() {
        return content.to_string();
    }
    let kept: Vec<&str> = content
        .lines()
        .filter(|l| !line_citations(l).iter().any(|id| banned.contains(*id)))
        .collect();
    let mut out = kept.join("\n");
    if content.ends_with('\n') {
        out.push('\n');
    }
    out
}

/// Rewrite the project's memory document
/// after the worker published statements on its own: "once approved update
/// existing project memory" — nobody has to press Submit for memory that
/// needed no decision.
pub async fn refresh_after_publication(
    pool: &PgPool,
    model: &ModelService,
    model_name: &str,
    tenant: Uuid,
    project: Uuid,
) -> String {
    let folder: Option<String> =
        sqlx::query_scalar("SELECT local_path FROM projects WHERE tenant_id = $1 AND id = $2")
            .bind(tenant)
            .bind(project)
            .fetch_optional(pool)
            .await
            .ok()
            .flatten()
            .filter(|p: &String| !p.trim().is_empty());
    let _ = crate::checkpoints::started(pool, tenant, project, "memory", "").await;
    let outcome = update_memory(
        pool,
        model,
        model_name,
        tenant,
        project,
        None,
        folder.as_deref().map(std::path::Path::new),
    )
    .await;
    let (status, said) = match outcome {
        Ok(r) => ("succeeded".to_string(), r.status()),
        Err(e) => (format!("failed: {e}"), format!("failed: {e}")),
    };
    let _ = crate::checkpoints::finished(
        pool,
        tenant,
        project,
        "memory",
        "",
        &status,
        serde_json::json!({"after": "automatic publication"}),
    )
    .await;
    said
}

/// Bring the memory document up to date in the background after statements
/// were taken out outside a Review Submit (excluded places); nothing when no
/// model is configured.
pub fn spawn_update_after_withdrawal(pool: Option<PgPool>, tenant: Uuid, project: Uuid) {
    let Some(pool) = pool else { return };
    crate::settings::spawn(async move {
        match crate::llm::extraction_model().await {
            Ok(Some((model, settings))) => {
                let said =
                    refresh_after_publication(&pool, &model, &settings.model, tenant, project)
                        .await;
                tracing::info!(%project, "memory after an exclusion: {said}");
            }
            Ok(None) => {}
            Err(e) => tracing::warn!(error = %e, "memory after an exclusion: model settings"),
        }
    });
}

/// The current document as a caller may read it. With a source scope
/// (shared mode), only lines whose every cited claim is readable — all of a
/// claim's evidence in sources the caller may read, the rule search applies
/// (`korestra_claim_in_scope`) — are kept; a line citing any other claim is
/// dropped whole, since its words may carry that claim's content. Headings
/// left with nothing under them go too.
pub async fn content_in_scope(
    pool: &PgPool,
    tenant: Uuid,
    project: Uuid,
    scope: Option<&korestra_storage::policy::SourceScope>,
) -> Result<Option<String>, sqlx::Error> {
    let Some(content) = latest_content(pool, tenant, project).await? else {
        return Ok(None);
    };
    let Some(scope) = scope else {
        return Ok(Some(content));
    };
    let readable: Vec<Uuid> = sqlx::query_scalar(READABLE_CLAIMS)
        .bind(tenant)
        .bind(project)
        .bind(&scope.sources)
        .fetch_all(pool)
        .await?;
    let allowed: std::collections::BTreeSet<String> = readable.into_iter().map(short).collect();
    Ok(Some(lines_in_scope(&content, &allowed)))
}

/// The claims a reader with these sources may see: every evidence link in
/// their scope, or — with no evidence at all — written by a person in Review.
const READABLE_CLAIMS: &str = "SELECT claim_id FROM evidence_links
      WHERE tenant_id = $1 AND project_id = $2
      GROUP BY claim_id
     HAVING bool_and(source_id = ANY($3))
     UNION
     SELECT d.proposal_id FROM review_decisions d
      WHERE d.tenant_id = $1 AND d.project_id = $2 AND d.action = 'edit'
        AND NOT EXISTS (SELECT 1 FROM evidence_links e
                         WHERE e.tenant_id = d.tenant_id AND e.project_id = d.project_id
                           AND e.claim_id = d.proposal_id)";

/// The claim ids a document cites (`[C:1a2b3c4d]`).
fn cited_ids(content: &str) -> std::collections::BTreeSet<String> {
    let mut ids = std::collections::BTreeSet::new();
    let mut rest = content;
    while let Some(i) = rest.find("[C:") {
        let after = &rest[i + 3..];
        match after.find(']') {
            Some(end) => {
                ids.insert(after[..end].trim().to_string());
                rest = &after[end + 1..];
            }
            None => break,
        }
    }
    ids
}

/// Keep headings, blank lines and lines every citation of which is allowed.
fn lines_in_scope(content: &str, allowed: &std::collections::BTreeSet<String>) -> String {
    let mut kept = Vec::new();
    for line in content.lines() {
        let t = line.trim_start();
        if t.is_empty() || t.starts_with('#') {
            kept.push(line);
            continue;
        }
        let mut ids = Vec::new();
        let mut rest = line;
        while let Some(i) = rest.find("[C:") {
            let after = &rest[i + 3..];
            match after.find(']') {
                Some(end) => {
                    ids.push(after[..end].trim());
                    rest = &after[end + 1..];
                }
                None => break,
            }
        }
        if !ids.is_empty() && ids.iter().all(|id| allowed.contains(*id)) {
            kept.push(line);
        }
    }
    korestra_model::validate_memory_document(&kept.join("\n"), allowed).content
}

/// Version, time and size of the current document, for status lines.
pub async fn latest_summary(
    pool: &PgPool,
    tenant: Uuid,
    project: Uuid,
) -> Result<Option<Value>, sqlx::Error> {
    let row = sqlx::query(
        "SELECT version, created_at, claim_count, model FROM memory_documents
          WHERE tenant_id = $1 AND project_id = $2 ORDER BY version DESC LIMIT 1",
    )
    .bind(tenant)
    .bind(project)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(|r| {
        json!({
            "version": r.get::<i32, _>("version"),
            "created_at": r.get::<chrono::DateTime<chrono::Utc>, _>("created_at"),
            "claim_count": r.get::<i32, _>("claim_count"),
            "model": r.get::<Option<String>, _>("model"),
        })
    }))
}

/// `GET /api/v1/projects/{id}/memory` — the current memory document.
pub async fn get_memory(
    State(state): State<AppState>,
    caller: Caller,
    Path(project_id): Path<Uuid>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    state
        .authorize(
            &caller,
            Some(korestra_domain::ProjectId::from_uuid(project_id)),
            korestra_domain::authz::Action::ReadContent,
        )
        .await?;
    let Some(pool) = state.pg.clone() else {
        return Err((
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error": "ledger_unavailable"})),
        ));
    };
    let db = |e: sqlx::Error| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": "memory_failed", "detail": e.to_string()})),
        )
    };
    // Shared mode: only what this reader's sources support (see
    // `content_in_scope`).
    let scope = state
        .source_scope(&caller, korestra_domain::ProjectId::from_uuid(project_id))
        .await?;
    let row = sqlx::query(
        "SELECT version, content, created_at, claim_count, model, notes FROM memory_documents
          WHERE tenant_id = $1 AND project_id = $2 ORDER BY version DESC LIMIT 1",
    )
    .bind(*caller.context.tenant_id.as_uuid())
    .bind(project_id)
    .fetch_optional(&pool)
    .await
    .map_err(db)?;
    match row {
        Some(r) => {
            let content = match &scope {
                None => without_lines_citing(
                    &r.get::<String, _>("content"),
                    &revoked_shorts(&pool, *caller.context.tenant_id.as_uuid(), project_id)
                        .await
                        .map_err(db)?,
                ),
                Some(_) => content_in_scope(
                    &pool,
                    *caller.context.tenant_id.as_uuid(),
                    project_id,
                    scope.as_ref(),
                )
                .await
                .map_err(db)?
                .unwrap_or_default(),
            };
            // What each citation stands for, so the page shows the statement
            // instead of a hash (only those the document cites).
            let cited = cited_ids(&content);
            let mut statements = serde_json::Map::new();
            let mut claim_ids = serde_json::Map::new();
            for (id, _, statement) in
                approved_claims(&pool, *caller.context.tenant_id.as_uuid(), project_id)
                    .await
                    .map_err(db)?
            {
                let key = short(id);
                if cited.contains(&key) {
                    statements.insert(key.clone(), json!(statement));
                    claim_ids.insert(key, json!(id.to_string()));
                }
            }
            Ok(Json(json!({
            "version": r.get::<i32, _>("version"),
            "content": content,
            "statements": statements,
            "claim_ids": claim_ids,
            "scoped": scope.is_some(),
            "created_at": r.get::<chrono::DateTime<chrono::Utc>, _>("created_at"),
            "claim_count": r.get::<i32, _>("claim_count"),
            "model": r.get::<Option<String>, _>("model"),
            "notes": r.get::<Value, _>("notes"),
            })))
        }
        None => Err((
            StatusCode::NOT_FOUND,
            Json(json!({"error": "no_memory_document"})),
        )),
    }
}

/// One line of a comparison between two memory versions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DiffLine {
    /// `added` | `removed` | `same`
    pub op: &'static str,
    pub text: String,
    /// The statements (short ids) the line cites.
    pub cites: Vec<String>,
}

/// Line diff of `a` → `b`: the longest common subsequence of lines kept as
/// `same`. Common head and tail are matched first; a middle too large to
/// compare (more than 4 million line pairs) is shown as removed then added.
pub fn line_diff(a: &str, b: &str) -> Vec<DiffLine> {
    let a: Vec<&str> = a.lines().collect();
    let b: Vec<&str> = b.lines().collect();
    let line = |op: &'static str, t: &str| DiffLine {
        op,
        text: t.to_string(),
        cites: line_citations(t).into_iter().map(str::to_string).collect(),
    };
    let head = a.iter().zip(&b).take_while(|(x, y)| x == y).count();
    let tail = a[head..]
        .iter()
        .rev()
        .zip(b[head..].iter().rev())
        .take_while(|(x, y)| x == y)
        .count();
    let (am, bm) = (&a[head..a.len() - tail], &b[head..b.len() - tail]);
    let mut out: Vec<DiffLine> = a[..head].iter().map(|t| line("same", t)).collect();
    if am.len().saturating_mul(bm.len()) > 4_000_000 {
        out.extend(am.iter().map(|t| line("removed", t)));
        out.extend(bm.iter().map(|t| line("added", t)));
    } else {
        // lcs[i][j] = longest common subsequence of am[i..] and bm[j..].
        let (n, m) = (am.len(), bm.len());
        let mut lcs = vec![0u32; (n + 1) * (m + 1)];
        for i in (0..n).rev() {
            for j in (0..m).rev() {
                lcs[i * (m + 1) + j] = if am[i] == bm[j] {
                    lcs[(i + 1) * (m + 1) + j + 1] + 1
                } else {
                    lcs[(i + 1) * (m + 1) + j].max(lcs[i * (m + 1) + j + 1])
                };
            }
        }
        let (mut i, mut j) = (0, 0);
        while i < n || j < m {
            if i < n && j < m && am[i] == bm[j] {
                out.push(line("same", am[i]));
                i += 1;
                j += 1;
            } else if j < m && (i == n || lcs[i * (m + 1) + j + 1] >= lcs[(i + 1) * (m + 1) + j]) {
                out.push(line("added", bm[j]));
                j += 1;
            } else {
                out.push(line("removed", am[i]));
                i += 1;
            }
        }
    }
    out.extend(a[a.len() - tail..].iter().map(|t| line("same", t)));
    out
}

fn memory_error(e: sqlx::Error) -> (StatusCode, Json<Value>) {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(json!({"error": "memory_failed", "detail": e.to_string()})),
    )
}

async fn memory_guard(
    state: &AppState,
    caller: &Caller,
    project_id: Uuid,
) -> Result<PgPool, (StatusCode, Json<Value>)> {
    state
        .authorize(
            caller,
            Some(korestra_domain::ProjectId::from_uuid(project_id)),
            korestra_domain::authz::Action::ReadContent,
        )
        .await?;
    state.pg.clone().ok_or_else(|| {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error": "ledger_unavailable"})),
        )
    })
}

/// `GET /api/v1/projects/{id}/memory/versions` — every version of the
/// memory document, newest first (no text).
pub async fn get_versions(
    State(state): State<AppState>,
    caller: Caller,
    Path(project_id): Path<Uuid>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let pool = memory_guard(&state, &caller, project_id).await?;
    let rows = sqlx::query(
        "SELECT version, created_at, claim_count, model, submission_id FROM memory_documents
          WHERE tenant_id = $1 AND project_id = $2 ORDER BY version DESC LIMIT 500",
    )
    .bind(*caller.context.tenant_id.as_uuid())
    .bind(project_id)
    .fetch_all(&pool)
    .await
    .map_err(memory_error)?;
    let versions: Vec<Value> = rows
        .into_iter()
        .map(|r| {
            json!({
                "version": r.get::<i32, _>("version"),
                "created_at": r.get::<chrono::DateTime<chrono::Utc>, _>("created_at"),
                "claim_count": r.get::<i32, _>("claim_count"),
                "model": r.get::<Option<String>, _>("model"),
                "after_submit": r.get::<Option<Uuid>, _>("submission_id").is_some(),
            })
        })
        .collect();
    Ok(Json(json!({ "versions": versions })))
}

#[derive(Debug, serde::Deserialize)]
pub struct DiffQuery {
    #[serde(default)]
    pub from: Option<i32>,
    #[serde(default)]
    pub to: Option<i32>,
}

/// `GET /api/v1/projects/{id}/memory/diff[?from=N&to=M]` — what moved
/// between two versions (default: the one before the current one, and the
/// current one), line by line, with the statements the lines cite.
pub async fn get_diff(
    State(state): State<AppState>,
    caller: Caller,
    Path(project_id): Path<Uuid>,
    axum::extract::Query(q): axum::extract::Query<DiffQuery>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let pool = memory_guard(&state, &caller, project_id).await?;
    let tenant = *caller.context.tenant_id.as_uuid();
    let scope = state
        .source_scope(&caller, korestra_domain::ProjectId::from_uuid(project_id))
        .await?;
    let not_found = || {
        (
            StatusCode::NOT_FOUND,
            Json(json!({"error": "version_not_found"})),
        )
    };
    let load = |v: i32| {
        let pool = pool.clone();
        async move {
            sqlx::query(
                "SELECT version, content, created_at, claim_count FROM memory_documents
                  WHERE tenant_id = $1 AND project_id = $2 AND version = $3",
            )
            .bind(tenant)
            .bind(project_id)
            .bind(v)
            .fetch_optional(&pool)
            .await
        }
    };
    let to = match q.to {
        Some(v) => v,
        None => sqlx::query_scalar::<_, Option<i32>>(
            "SELECT max(version) FROM memory_documents WHERE tenant_id = $1 AND project_id = $2",
        )
        .bind(tenant)
        .bind(project_id)
        .fetch_one(&pool)
        .await
        .map_err(memory_error)?
        .ok_or_else(|| {
            (
                StatusCode::NOT_FOUND,
                Json(json!({"error": "no_memory_document"})),
            )
        })?,
    };
    let to_row = load(to)
        .await
        .map_err(memory_error)?
        .ok_or_else(not_found)?;
    let from = match q.from {
        Some(v) => Some(v),
        None => sqlx::query_scalar::<_, Option<i32>>(
            "SELECT max(version) FROM memory_documents
              WHERE tenant_id = $1 AND project_id = $2 AND version < $3",
        )
        .bind(tenant)
        .bind(project_id)
        .bind(to)
        .fetch_one(&pool)
        .await
        .map_err(memory_error)?,
    };
    let from_row = match from {
        Some(v) => Some(load(v).await.map_err(memory_error)?.ok_or_else(not_found)?),
        None => None,
    };
    // What this reader may see of each version: never a revoked
    // statement's line; in shared mode only lines whose every citation
    // rests on sources they may read.
    let revoked = revoked_shorts(&pool, tenant, project_id)
        .await
        .map_err(memory_error)?;
    let allowed: Option<std::collections::BTreeSet<String>> = match &scope {
        None => None,
        Some(scope) => {
            let readable: Vec<Uuid> = sqlx::query_scalar(READABLE_CLAIMS)
                .bind(tenant)
                .bind(project_id)
                .bind(&scope.sources)
                .fetch_all(&pool)
                .await
                .map_err(memory_error)?;
            Some(
                readable
                    .into_iter()
                    .map(short)
                    .filter(|s| !revoked.contains(s))
                    .collect(),
            )
        }
    };
    let readable = |content: String| -> String {
        let content = without_lines_citing(&content, &revoked);
        match &allowed {
            None => content,
            Some(allowed) => lines_in_scope(&content, allowed),
        }
    };
    let new_text = readable(to_row.get::<String, _>("content"));
    let old_text = from_row
        .as_ref()
        .map(|r| readable(r.get::<String, _>("content")))
        .unwrap_or_default();
    let lines = line_diff(&old_text, &new_text);
    let unchanged = old_text == new_text;
    // What the cited statements say (and whether each is still in memory).
    let cited: std::collections::BTreeSet<String> =
        lines.iter().flat_map(|l| l.cites.iter().cloned()).collect();
    let rows = sqlx::query(
        r#"
        SELECT DISTINCT ON (h.claim_id) h.claim_id,
               COALESCE(NULLIF(h.statement, ''),
                        h.subject || ' ' || h.predicate || ' ' || h.object_value) AS statement,
               (h.review_status = 'approved' AND h.lifecycle = 'current') AS current
          FROM claim_history h
         WHERE h.tenant_id = $1 AND h.project_id = $2
           AND NOT EXISTS (SELECT 1 FROM claim_tombstones t
                            WHERE t.tenant_id = h.tenant_id AND t.project_id = h.project_id
                              AND t.claim_id = h.claim_id)
         ORDER BY h.claim_id, h.claim_version DESC
        "#,
    )
    .bind(tenant)
    .bind(project_id)
    .fetch_all(&pool)
    .await
    .map_err(memory_error)?;
    let mut statements = serde_json::Map::new();
    let mut no_longer: Vec<String> = Vec::new();
    for r in rows {
        let id = short(r.get::<Uuid, _>("claim_id"));
        if cited.contains(&id) {
            if !r.get::<bool, _>("current") {
                no_longer.push(id.clone());
            }
            statements.insert(id, json!(r.get::<String, _>("statement")));
        }
    }
    let head = |r: &sqlx::postgres::PgRow| {
        json!({
            "version": r.get::<i32, _>("version"),
            "created_at": r.get::<chrono::DateTime<chrono::Utc>, _>("created_at"),
            "claim_count": r.get::<i32, _>("claim_count"),
        })
    };
    Ok(Json(json!({
        "from": from_row.as_ref().map(head),
        "to": head(&to_row),
        "unchanged": unchanged,
        "added": lines.iter().filter(|l| l.op == "added").count(),
        "removed": lines.iter().filter(|l| l.op == "removed").count(),
        "lines": lines,
        "statements": statements,
        "no_longer_in_memory": no_longer,
        "scoped": scope.is_some(),
    })))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn claim(id: &str, statement: &str) -> MemoryClaim {
        MemoryClaim {
            id: id.into(),
            kind: "decision".into(),
            statement: statement.into(),
        }
    }

    #[test]
    fn what_changed_since_a_document_is_added_changed_and_withdrawn_statements() {
        let before = vec![
            claim("a", "MySQL"),
            claim("b", "Rust"),
            claim("c", "7 years"),
        ];
        let now = vec![
            claim("b", "Rust 2024"),
            claim("c", "7 years"),
            claim("d", "PostgreSQL"),
        ];
        let d = Delta::between(&before, &now);
        assert_eq!(d.added, vec![claim("d", "PostgreSQL")]);
        assert_eq!(
            d.changed,
            vec![(claim("b", "Rust"), claim("b", "Rust 2024"))]
        );
        assert_eq!(d.withdrawn, vec![claim("a", "MySQL")]);
        assert!(Delta::between(&now, &now).is_empty());
    }

    #[test]
    fn a_line_diff_keeps_common_lines_and_names_what_moved() {
        let a = "# M\n## A\n- one [C:aaaaaaaa]\n- two\n## B\n- three";
        let b = "# M\n## A\n- two\n- four [C:bbbbbbbb]\n## B\n- three";
        let d = line_diff(a, b);
        let ops: Vec<(&str, &str)> = d.iter().map(|l| (l.op, l.text.as_str())).collect();
        assert_eq!(
            ops,
            vec![
                ("same", "# M"),
                ("same", "## A"),
                ("removed", "- one [C:aaaaaaaa]"),
                ("same", "- two"),
                ("added", "- four [C:bbbbbbbb]"),
                ("same", "## B"),
                ("same", "- three"),
            ]
        );
        assert_eq!(d[2].cites, vec!["aaaaaaaa"]);
        assert!(line_diff(a, a).iter().all(|l| l.op == "same"));
        assert!(line_diff("", b).iter().all(|l| l.op == "added"));
    }

    #[test]
    fn batches_keep_the_order_and_fit_the_room() {
        let claims: Vec<MemoryClaim> = (0..30)
            .map(|i| claim(&format!("{i:08}"), &"word ".repeat(40)))
            .collect();
        let room = memory_claim_tokens(&claims[0]) * 4;
        let got = batches(&claims, room);
        assert_eq!(got.len(), 8);
        assert!(got.iter().all(|b| b.len() <= 4));
        assert_eq!(got.concat(), claims);
        assert!(batches(&[], room).is_empty());
    }
}
