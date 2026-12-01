// SPDX-License-Identifier: Apache-2.0
//! Korestra's own words coming back from a source.
//!
//! What Korestra writes — a chat or custom-agent reply, a file a chat writes, a
//! write-back draft, the memory document — can be copied into Slack,
//! Confluence, Jira, a document or a repository, and read back as a source.
//! Every writing is fingerprinted: the 8-byte SHA-256 prefix of
//! each run of [`WINDOW`] words the model composed, after the words it was
//! given are taken out. No text is kept.
//!
//! A passage of a source is Korestra's own words when an unbroken run of matching
//! windows covers it and at least [`MIN_WORDS`] words: a person
//! who changes a word breaks every window over it, so what they edited is
//! theirs. A passage Korestra had already stored from that same item before the
//! writing is the source's: Korestra repeated it, not the other way round.

use std::collections::{BTreeSet, HashMap, HashSet};

use chrono::{DateTime, Utc};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use sqlx::{PgPool, Row};
use uuid::Uuid;

/// Words in a fingerprint window.
pub const WINDOW: usize = 6;
/// Fewest words a passage needs to be judged Korestra's.
pub const MIN_WORDS: usize = 8;
/// Words of one text looked up at most (a very long page is judged on its
/// first part).
const MAX_WORDS: usize = 60_000;

/// A word of a text: lower-cased letters and digits, and where it is.
struct Word {
    text: String,
    start: usize,
    end: usize,
}

/// `[1]`, `[12, 3]`, `[L7fq2m9xa]`, `[S3]`, `[C:1a2b3c4d]`, `[step 2]`: a
/// citation marker, not words.
fn is_marker(inner: &str) -> bool {
    let inner = inner.trim();
    !inner.is_empty()
        && inner.split(',').all(|part| {
            let p = part.trim();
            let id = p.len() <= 12
                && p.starts_with(|c: char| c.is_ascii_uppercase())
                && p.chars().all(|c| c.is_ascii_alphanumeric())
                && p.chars().any(|c| c.is_ascii_digit());
            let claim_hex = p.strip_prefix("C:").is_some_and(|hex| {
                (6..=16).contains(&hex.len()) && hex.chars().all(|c| c.is_ascii_hexdigit())
            });
            let number = !p.is_empty() && p.len() <= 4 && p.chars().all(|c| c.is_ascii_digit());
            let step = p
                .strip_prefix("step ")
                .is_some_and(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()));
            id || claim_hex || number || step
        })
}

fn words(text: &str) -> Vec<Word> {
    let mut out = Vec::new();
    let mut current = String::new();
    let mut start = 0;
    let mut end = 0;
    let mut chars = text.char_indices().peekable();
    let flush = |out: &mut Vec<Word>, current: &mut String, start: usize, end: usize| {
        if !current.is_empty() {
            out.push(Word {
                text: std::mem::take(current),
                start,
                end,
            });
        }
    };
    while let Some((i, c)) = chars.next() {
        if c == '[' {
            let rest = &text[i + 1..];
            if let Some(close) = rest.find(']').filter(|&n| n <= 24) {
                if is_marker(&rest[..close]) {
                    flush(&mut out, &mut current, start, end);
                    let skip_to = i + 1 + close;
                    while chars.peek().is_some_and(|(j, _)| *j <= skip_to) {
                        chars.next();
                    }
                    continue;
                }
            }
        }
        if c.is_alphanumeric() {
            if current.is_empty() {
                start = i;
            }
            current.extend(c.to_lowercase());
            end = i + c.len_utf8();
        } else {
            flush(&mut out, &mut current, start, end);
        }
    }
    flush(&mut out, &mut current, start, end);
    out
}

fn hash(words: &[Word]) -> i64 {
    let mut h = Sha256::new();
    for (i, w) in words.iter().enumerate() {
        if i > 0 {
            h.update(b" ");
        }
        h.update(w.text.as_bytes());
    }
    let d = h.finalize();
    i64::from_be_bytes(d[..8].try_into().expect("8 bytes"))
}

/// The window starting at each word (none for a text shorter than a window).
fn windows(words: &[Word]) -> Vec<i64> {
    if words.len() < WINDOW {
        return Vec::new();
    }
    (0..=words.len() - WINDOW)
        .map(|i| hash(&words[i..i + WINDOW]))
        .collect()
}

/// What `composed` says that `given` does not: the windows only the model
/// wrote, each once.
pub fn fingerprint(composed: &[&str], given: &[&str]) -> Vec<i64> {
    let given: HashSet<i64> = given.iter().flat_map(|t| windows(&words(t))).collect();
    let out: BTreeSet<i64> = composed
        .iter()
        .flat_map(|t| windows(&words(t)))
        .filter(|h| !given.contains(h))
        .collect();
    out.into_iter().collect()
}

/// The windows of `composed` that `given` holds: words the model repeated
/// from what it read.
fn repeated(composed: &[&str], given: &[&str]) -> Vec<i64> {
    let given: HashSet<i64> = given.iter().flat_map(|t| windows(&words(t))).collect();
    let out: BTreeSet<i64> = composed
        .iter()
        .flat_map(|t| windows(&words(t)))
        .filter(|h| given.contains(h))
        .collect();
    out.into_iter().collect()
}

/// Runs of matching windows, as word ranges, that make a passage.
fn passages(matched: &[bool]) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < matched.len() {
        if !matched[i] {
            i += 1;
            continue;
        }
        let first = i;
        while i < matched.len() && matched[i] {
            i += 1;
        }
        let (from, to) = (first, i - 1 + WINDOW);
        if to - from >= MIN_WORDS {
            out.push((from, to));
        }
    }
    out
}

/// One writing a window was found in.
#[derive(Debug, Clone)]
struct Found {
    kind: String,
    at: DateTime<Utc>,
}

/// What Korestra wrote, in words a note may carry: its kind and date only.
fn describe(f: &Found) -> String {
    let day = f.at.format("%Y-%m-%d");
    match f.kind.as_str() {
        "agent_reply" => format!(
            "a custom agent's reply {product_name} wrote on {day}",
            product_name = korestra_domain::PRODUCT
        ),
        "chat_file" => format!(
            "a file {product_name} wrote in a chat on {day}",
            product_name = korestra_domain::PRODUCT
        ),
        "memory_document" => format!("the project memory document of {day}"),
        _ => format!(
            "a chat reply {product_name} wrote on {day}",
            product_name = korestra_domain::PRODUCT
        ),
    }
}

/// The earliest writing holding each of `hashes`, across the tenant.
async fn lookup(
    pool: &PgPool,
    tenant: Uuid,
    hashes: &[i64],
) -> Result<HashMap<i64, Found>, sqlx::Error> {
    if hashes.is_empty() {
        return Ok(HashMap::new());
    }
    let rows = sqlx::query(
        "SELECT DISTINCT ON (s.hash) s.hash, w.kind, w.created_at
           FROM korestra_writing_shingles s
           JOIN korestra_writings w ON w.tenant_id = s.tenant_id AND w.id = s.writing_id
          WHERE s.tenant_id = $1 AND s.hash = ANY($2)
            AND NOT EXISTS (SELECT 1 FROM korestra_quoted_shingles q
                             WHERE q.tenant_id = s.tenant_id AND q.hash = s.hash)
          ORDER BY s.hash, w.created_at",
    )
    .bind(tenant)
    .bind(hashes)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|r| {
            (
                r.get::<i64, _>("hash"),
                Found {
                    kind: r.get("kind"),
                    at: r.get("created_at"),
                },
            )
        })
        .collect())
}

/// The passages of a text that are Korestra's own words: word ranges, and the
/// earliest writing each comes from.
struct Judged {
    words: Vec<Word>,
    passages: Vec<(usize, usize, Found)>,
}

async fn judge(
    pool: &PgPool,
    tenant: Uuid,
    text: &str,
    range: Option<(usize, usize)>,
) -> Result<Judged, sqlx::Error> {
    let (all, hashes) = prepared(text);
    let (lo, hi) = around(range, hashes.len());
    let found = lookup(pool, tenant, hashes.get(lo..hi).unwrap_or_default()).await?;
    Ok(judged_with(all, &hashes, lo, hi, &found))
}

/// A text's words (at most [`MAX_WORDS`]) and its windows.
fn prepared(text: &str) -> (Vec<Word>, Vec<i64>) {
    let mut all = words(text);
    all.truncate(MAX_WORDS);
    let hashes = windows(&all);
    (all, hashes)
}

/// The windows to look at: around a range when one is asked about.
fn around(range: Option<(usize, usize)>, len: usize) -> (usize, usize) {
    match range {
        Some((a, b)) => (
            a.saturating_sub(MIN_WORDS + WINDOW),
            (b + MIN_WORDS).min(len),
        ),
        None => (0, len),
    }
}

fn judged_with(
    words: Vec<Word>,
    hashes: &[i64],
    lo: usize,
    hi: usize,
    found: &HashMap<i64, Found>,
) -> Judged {
    let wanted = hashes.get(lo..hi).unwrap_or_default();
    let matched: Vec<bool> = wanted.iter().map(|h| found.contains_key(h)).collect();
    let passages = passages(&matched)
        .into_iter()
        .map(|(from, to)| {
            let earliest = (from..=to - WINDOW)
                .filter_map(|i| found.get(&wanted[i]))
                .min_by_key(|f| f.at)
                .cloned()
                .expect("a passage has a window");
            (from + lo, to + lo, earliest)
        })
        .collect();
    Judged { words, passages }
}

/// The words of `text` that `quote` covers, if it is in `text`.
fn quote_words(words: &[Word], text: &str, quote: &str) -> Option<(usize, usize)> {
    let at = text.find(quote)?;
    let end = at + quote.len();
    let a = words.iter().position(|w| w.end > at)?;
    let b = words.iter().rposition(|w| w.start < end)? + 1;
    (a < b).then_some((a, b))
}

/// What Korestra wrote that `quote`, a passage of `text`, is — `None` when it is
/// not Korestra's own words (or not in `text`).
pub async fn quote_origin(
    pool: &PgPool,
    tenant: Uuid,
    _project: Uuid,
    text: &str,
    quote: &str,
) -> Result<Option<String>, sqlx::Error> {
    Ok(quote_found(pool, tenant, text, quote)
        .await?
        .map(|f| describe(&f)))
}

async fn quote_found(
    pool: &PgPool,
    tenant: Uuid,
    text: &str,
    quote: &str,
) -> Result<Option<Found>, sqlx::Error> {
    let all = words(text);
    let Some((a, b)) = quote_words(&all, text, quote) else {
        return Ok(None);
    };
    let judged = judge(pool, tenant, text, Some((a, b))).await?;
    let quote_len = b.saturating_sub(a);
    Ok(judged
        .passages
        .into_iter()
        .find(|(from, to, _)| {
            let overlap = (*to).min(b).saturating_sub((*from).max(a));
            (*from <= a && b <= *to)
                || overlap >= MIN_WORDS
                || (quote_len > 0 && overlap >= WINDOW && overlap * 4 >= quote_len * 3)
        })
        .map(|(_, _, f)| f))
}

/// Where an item read is, to look for what Korestra stored of it before.
#[derive(Debug, Clone)]
pub enum Place {
    /// A stored revision: the item it is a revision of.
    Revision(Uuid),
    /// An item read live: its source and identity (`LiveRecord.key`).
    Item(Uuid, String),
}

/// `quote_origin` for evidence: also not Korestra's when an earlier copy of the
/// same item, stored by Korestra before that writing, already said it.
pub async fn evidence_origin(
    pool: &PgPool,
    evidence: &korestra_storage::EvidenceStore,
    tenant: Uuid,
    project: Uuid,
    revision: Option<Uuid>,
    text: &str,
    quote: &str,
) -> Result<Option<String>, sqlx::Error> {
    let Some(found) = quote_found(pool, tenant, text, quote).await? else {
        return Ok(None);
    };
    if let Some(revision) = revision {
        let place = Place::Revision(revision);
        if said_before(pool, evidence, tenant, project, &place, quote, found.at).await? {
            return Ok(None);
        }
    }
    Ok(Some(describe(&found)))
}

/// A copy of the item at `place`, stored by Korestra before `when`, holds
/// `passage`: Korestra repeated the source, not the other way round.
async fn said_before(
    pool: &PgPool,
    evidence: &korestra_storage::EvidenceStore,
    tenant: Uuid,
    project: Uuid,
    place: &Place,
    passage: &str,
    when: DateTime<Utc>,
) -> Result<bool, sqlx::Error> {
    let objects: Vec<Option<String>> = match place {
        Place::Revision(revision) => {
            sqlx::query_scalar(
                "SELECT r2.object_ref FROM source_revisions r
                   JOIN source_revisions r2
                     ON r2.tenant_id = r.tenant_id AND r2.project_id = r.project_id
                    AND r2.source_id = r.source_id AND r2.item_ref = r.item_ref
                  WHERE r.tenant_id = $1 AND r.project_id = $2 AND r.id = $3
                    AND r2.observed_timestamp < $4
                  ORDER BY r2.observed_timestamp DESC
                  LIMIT 5",
            )
            .bind(tenant)
            .bind(project)
            .bind(revision)
            .bind(when)
            .fetch_all(pool)
            .await?
        }
        Place::Item(source, item) => {
            sqlx::query_scalar(
                "SELECT object_ref FROM source_revisions
                  WHERE tenant_id = $1 AND project_id = $2 AND source_id = $3 AND item_ref = $4
                    AND observed_timestamp < $5
                  ORDER BY observed_timestamp DESC
                  LIMIT 5",
            )
            .bind(tenant)
            .bind(project)
            .bind(source)
            .bind(item)
            .bind(when)
            .fetch_all(pool)
            .await?
        }
    };
    Ok(objects.into_iter().flatten().any(|o| {
        let Some(record) = evidence
            .get_by_str(&o)
            .ok()
            .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
        else {
            return false;
        };
        let text = crate::distill::revision_text(&record).unwrap_or_else(|| record.to_string());
        crate::quote_match::find_quote(&[&text], passage).is_ok()
    }))
}

/// Something a tool showed the model, to judge.
#[derive(Debug, Clone)]
pub struct Read {
    /// The id the model knows it by (`L…`, `S…`, `U…`).
    pub id: String,
    pub text: String,
    pub place: Option<Place>,
}

/// Longest passage quoted back in a mark.
const PASSAGE_CHARS: usize = 300;

/// For each item read with passages that match what Korestra wrote, its mark:
/// `{item, passages, words, of, note}` — the passages themselves, so only
/// they are taken as Korestra's; the rest of the item counts as usual.
pub async fn notes_for(
    pool: &PgPool,
    evidence: &korestra_storage::EvidenceStore,
    tenant: Uuid,
    project: Uuid,
    items: &[Read],
) -> Result<Vec<Value>, sqlx::Error> {
    // One lookup for everything the call showed.
    let prepared: Vec<(Vec<Word>, Vec<i64>)> = items.iter().map(|i| prepared(&i.text)).collect();
    let all: Vec<i64> = prepared
        .iter()
        .flat_map(|(_, h)| h.iter().copied())
        .collect::<BTreeSet<i64>>()
        .into_iter()
        .collect();
    let found = lookup(pool, tenant, &all).await?;
    let mut out = Vec::new();
    for (item, (words, hashes)) in items.iter().zip(prepared) {
        if hashes.is_empty() {
            continue;
        }
        let len = hashes.len();
        let judged = judged_with(words, &hashes, 0, len, &found);
        let mut kept = Vec::new();
        for (a, b, found) in judged.passages {
            let passage = &item.text[judged.words[a].start..judged.words[b - 1].end];
            let before = match &item.place {
                Some(place) => {
                    said_before(pool, evidence, tenant, project, place, passage, found.at).await?
                }
                None => false,
            };
            if !before {
                kept.push((a, b, found));
            }
        }
        let Some(first) = kept.iter().min_by_key(|(_, _, f)| f.at) else {
            continue;
        };
        let copied: usize = kept.iter().map(|(a, b, _)| b - a).sum();
        let of = judged.words.len().max(1);
        let what = describe(&first.2);
        let note = if copied * 10 >= of * 9 {
            format!(
                "nearly all of it matches {what}: it may have been copied from {product_name}, so it does \
                 not confirm what {product_name} said", product_name = korestra_domain::PRODUCT
            )
        } else {
            format!(
                "only the passages listed ({copied} of its {of} words) match {what}: they may \
                 have been copied from {product_name}, so they do not confirm what {product_name} said. The rest of \
                 this item is the source's own words and counts as usual", product_name = korestra_domain::PRODUCT
            )
        };
        let passages: Vec<String> = kept
            .iter()
            .map(|(a, b, _)| {
                let text = &item.text[judged.words[*a].start..judged.words[*b - 1].end];
                match text.char_indices().nth(PASSAGE_CHARS) {
                    Some((cut, _)) => format!("{}…", &text[..cut]),
                    None => text.to_string(),
                }
            })
            .collect();
        out.push(json!({
            "item": item.id,
            "passages": passages,
            "words": copied,
            "of": of,
            "note": note,
        }));
    }
    Ok(out)
}

/// The kind a writing is recorded as.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    ChatReply,
    AgentReply,
    ChatFile,
    MemoryDocument,
}

impl Kind {
    fn as_str(self) -> &'static str {
        match self {
            Kind::ChatReply => "chat_reply",
            Kind::AgentReply => "agent_reply",
            Kind::ChatFile => "chat_file",
            Kind::MemoryDocument => "memory_document",
        }
    }
}

/// Record one writing: the windows of `composed` not in `given`, those this
/// project has not recorded before. Returns how many windows were new (none:
/// nothing is recorded).
#[allow(clippy::too_many_arguments)]
pub async fn record(
    pool: &PgPool,
    tenant: Uuid,
    project: Uuid,
    kind: Kind,
    origin: Value,
    at: DateTime<Utc>,
    composed: &[&str],
    given: &[&str],
) -> Result<usize, sqlx::Error> {
    // What it repeated is recorded first: never its own, here or later.
    note_hashes(pool, tenant, project, &repeated(composed, given)).await?;
    let hashes = fingerprint(composed, given);
    if hashes.is_empty() {
        return Ok(0);
    }
    let id = Uuid::new_v4();
    let mut tx = pool.begin().await?;
    sqlx::query(
        "INSERT INTO korestra_writings (tenant_id, project_id, id, kind, origin, created_at)
         VALUES ($1, $2, $3, $4, $5, $6)",
    )
    .bind(tenant)
    .bind(project)
    .bind(id)
    .bind(kind.as_str())
    .bind(&origin)
    .bind(at)
    .execute(&mut *tx)
    .await?;
    let new = sqlx::query(
        "INSERT INTO korestra_writing_shingles (tenant_id, hash, writing_id)
         SELECT $1, h, $2 FROM unnest($3::bigint[]) AS h
          WHERE NOT EXISTS (
                SELECT 1 FROM korestra_writing_shingles s
                  JOIN korestra_writings w ON w.tenant_id = s.tenant_id AND w.id = s.writing_id
                 WHERE s.tenant_id = $1 AND s.hash = h AND w.project_id = $4)
            AND NOT EXISTS (
                SELECT 1 FROM korestra_quoted_shingles q WHERE q.tenant_id = $1 AND q.hash = h)
         ON CONFLICT DO NOTHING",
    )
    .bind(tenant)
    .bind(id)
    .bind(&hashes)
    .bind(project)
    .execute(&mut *tx)
    .await?
    .rows_affected() as usize;
    if new == 0 {
        tx.rollback().await?;
        return Ok(0);
    }
    sqlx::query("UPDATE korestra_writings SET shingles = $3 WHERE tenant_id = $1 AND id = $2")
        .bind(tenant)
        .bind(id)
        .bind(new as i32)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(new)
}

/// What a message the model was given says, as text: a tool-results
/// message is its results' strings, decoded — never the calls' own
/// arguments it echoes (a file's content is the model's, not given).
pub fn given_text(content: &str) -> String {
    let Some(data) = content.strip_prefix("TOOL_RESULTS_DATA:") else {
        return content.to_string();
    };
    let Ok(value) = serde_json::from_str::<Value>(data.trim()) else {
        // Never fall back to raw JSON, which may contain tool call arguments
        // (such as create_file content the model itself wrote).
        return String::new();
    };
    let mut out = String::new();
    leaves(&value, &mut out);
    out
}

fn leaves(v: &Value, out: &mut String) {
    match v {
        Value::String(s) => {
            out.push_str(s);
            out.push('\n');
        }
        Value::Array(a) => a.iter().for_each(|x| leaves(x, out)),
        Value::Object(o) => o
            .iter()
            .filter(|(k, _)| !matches!(k.as_str(), "args" | "tool"))
            .for_each(|(_, x)| leaves(x, out)),
        _ => {}
    }
}

/// What a finished chat or custom-agent turn wrote.
pub struct TurnWriting<'a> {
    pub session: Option<Uuid>,
    pub agent: bool,
    pub sections: Vec<&'a str>,
    /// Text files the turn wrote: (name, content). A write-back draft is
    /// not one: the person edits and applies it.
    pub files: Vec<(&'a str, &'a str)>,
    /// Everything the model was given: the rules, the brief, the question,
    /// attached files, tool results.
    pub given: Vec<&'a str>,
}

/// Record a turn's reply and files as writings. Failures are
/// logged, never the turn's.
pub async fn record_turn(pool: &PgPool, tenant: Uuid, project: Uuid, w: TurnWriting<'_>) {
    let at = Utc::now();
    let origin = json!({"session": w.session});
    let kind = if w.agent {
        Kind::AgentReply
    } else {
        Kind::ChatReply
    };
    let mut results = vec![
        record(
            pool,
            tenant,
            project,
            kind,
            origin,
            at,
            &w.sections,
            &w.given,
        )
        .await,
    ];
    for (name, content) in &w.files {
        results.push(
            record(
                pool,
                tenant,
                project,
                Kind::ChatFile,
                json!({"session": w.session, "file": name}),
                at,
                &[content],
                &w.given,
            )
            .await,
        );
    }
    for r in results {
        if let Err(e) = r {
            tracing::warn!(error = %e, concat!(korestra_domain::product!(), "'s own words could not be recorded"));
        }
    }
}

/// Record the windows of `composed` found in `given`: words Korestra repeated
/// from what it read, never its own.
pub async fn note_repeated(
    pool: &PgPool,
    tenant: Uuid,
    project: Uuid,
    composed: &[&str],
    given: &[&str],
) -> Result<usize, sqlx::Error> {
    note_hashes(pool, tenant, project, &repeated(composed, given)).await
}

async fn note_hashes(
    pool: &PgPool,
    tenant: Uuid,
    project: Uuid,
    hashes: &[i64],
) -> Result<usize, sqlx::Error> {
    if hashes.is_empty() {
        return Ok(0);
    }
    Ok(sqlx::query(
        "INSERT INTO korestra_quoted_shingles (tenant_id, project_id, hash)
         SELECT $1, $2, h FROM unnest($3::bigint[]) AS h
          WHERE NOT EXISTS (
                SELECT 1 FROM korestra_writing_shingles s
                 WHERE s.tenant_id = $1 AND s.hash = h
          )
         ON CONFLICT DO NOTHING",
    )
    .bind(tenant)
    .bind(project)
    .bind(hashes)
    .execute(pool)
    .await?
    .rows_affected() as usize)
}

/// Record a memory document version: its text and the statements it is
/// written from, less the project description and the statements' quotes.
pub async fn record_memory_document(
    pool: &PgPool,
    tenant: Uuid,
    project: Uuid,
    version: i32,
    content: &str,
) -> Result<usize, sqlx::Error> {
    let (statements, given) = memory_inputs(pool, tenant, project).await?;
    let mut composed: Vec<&str> = vec![content];
    composed.extend(statements.iter().map(String::as_str));
    let given: Vec<&str> = given.iter().map(String::as_str).collect();
    record(
        pool,
        tenant,
        project,
        Kind::MemoryDocument,
        json!({"version": version}),
        Utc::now(),
        &composed,
        &given,
    )
    .await
}

/// The approved statements, and what they were not composed from: the
/// project's description and their quotes.
async fn memory_inputs(
    pool: &PgPool,
    tenant: Uuid,
    project: Uuid,
) -> Result<(Vec<String>, Vec<String>), sqlx::Error> {
    let statements: Vec<String> = crate::memory::approved_claims(pool, tenant, project)
        .await?
        .into_iter()
        .map(|(_, _, statement)| statement)
        .collect();
    let mut given: Vec<String> = sqlx::query_scalar(
        "SELECT COALESCE(description, '') FROM projects WHERE tenant_id = $1 AND id = $2",
    )
    .bind(tenant)
    .bind(project)
    .fetch_all(pool)
    .await?;
    given.extend(
        sqlx::query_scalar::<_, String>(
            "SELECT quote FROM evidence_links WHERE tenant_id = $1 AND project_id = $2",
        )
        .bind(tenant)
        .bind(project)
        .fetch_all(pool)
        .await?,
    );
    Ok((statements, given))
}

/// Record, for every approved statement, its windows found in the items it
/// cites: the memory document written from it repeats them.
async fn note_statements(
    pool: &PgPool,
    evidence: &korestra_storage::EvidenceStore,
    tenant: Uuid,
    project: Uuid,
) -> Result<(), sqlx::Error> {
    let claims = crate::memory::approved_claims(pool, tenant, project).await?;
    if claims.is_empty() {
        return Ok(());
    }
    let ids: Vec<Uuid> = claims.iter().map(|(id, _, _)| *id).collect();
    let cited: Vec<(Uuid, Option<String>)> = sqlx::query_as(
        "SELECT DISTINCT l.claim_id, r.object_ref FROM evidence_links l
           JOIN source_revisions r ON r.tenant_id = l.tenant_id AND r.project_id = l.project_id
                                  AND r.source_id = l.source_id AND r.id = l.revision_id
          WHERE l.tenant_id = $1 AND l.project_id = $2 AND l.claim_id = ANY($3)",
    )
    .bind(tenant)
    .bind(project)
    .bind(&ids)
    .fetch_all(pool)
    .await?;
    let mut texts: HashMap<String, String> = HashMap::new();
    let mut by_claim: HashMap<Uuid, Vec<String>> = HashMap::new();
    for (claim, object) in cited {
        let Some(object) = object else { continue };
        if !texts.contains_key(&object) {
            let text = evidence
                .get_by_str(&object)
                .ok()
                .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
                .map(|r| crate::distill::revision_text(&r).unwrap_or_else(|| r.to_string()))
                .unwrap_or_default();
            texts.insert(object.clone(), text);
        }
        by_claim.entry(claim).or_default().push(object);
    }
    for (claim, _, statement) in &claims {
        let Some(objects) = by_claim.get(claim) else {
            continue;
        };
        let given: Vec<&str> = objects
            .iter()
            .filter_map(|o| texts.get(o).map(String::as_str))
            .collect();
        note_repeated(pool, tenant, project, &[statement], &given).await?;
    }
    Ok(())
}

/// Fingerprint, once, what Korestra wrote in this project before V61 (decision
/// 5). Returns how many writings were recorded; 0 when it was done before.
pub async fn backfill(
    pool: &PgPool,
    evidence: &korestra_storage::EvidenceStore,
    tenant: Uuid,
    project: Uuid,
) -> Result<usize, sqlx::Error> {
    let mut tx = pool.begin().await?;
    let queued: Option<DateTime<Utc>> = sqlx::query_scalar(
        "SELECT queued_at FROM korestra_writings_backfill
          WHERE tenant_id = $1 AND project_id = $2
          FOR UPDATE SKIP LOCKED",
    )
    .bind(tenant)
    .bind(project)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(queued) = queued else {
        return Ok(0);
    };
    let mut recorded = 0;
    let replies = sqlx::query(
        "SELECT m.session_id, m.seq, m.text, m.reply, m.transcript, m.created_at,
                s.agent_id IS NOT NULL AS agent,
                (SELECT q.text FROM chat_messages q
                  WHERE q.tenant_id = m.tenant_id AND q.project_id = m.project_id
                    AND q.session_id = m.session_id AND q.seq = m.seq - 1) AS question
           FROM chat_messages m
           JOIN chat_sessions s ON s.tenant_id = m.tenant_id AND s.project_id = m.project_id
                               AND s.id = m.session_id
          WHERE m.tenant_id = $1 AND m.project_id = $2 AND m.role = 'assistant'
            AND m.status = 'complete' AND m.kind = 'message'
            AND m.reply->>'mode' = 'model' AND m.created_at < $3
          ORDER BY m.created_at",
    )
    .bind(tenant)
    .bind(project)
    .bind(queued)
    .fetch_all(pool)
    .await?;
    for r in replies {
        let session: Uuid = r.get("session_id");
        let seq: i32 = r.get("seq");
        let at: DateTime<Utc> = r.get("created_at");
        let text: String = r.get("text");
        let reply: Value = r.get::<Option<Value>, _>("reply").unwrap_or_default();
        let transcript: Value = r.get::<Option<Value>, _>("transcript").unwrap_or_default();
        let question: Option<String> = r.get("question");
        let mut given: Vec<String> = question.into_iter().collect();
        if let Some(q) = transcript["question"].as_str() {
            given.push(q.to_string());
        }
        for m in transcript["messages"].as_array().into_iter().flatten() {
            if m["role"].as_str() != Some("assistant") {
                given.extend(m["content"].as_str().map(given_text));
            }
        }
        for s in reply["sections"].as_array().into_iter().flatten() {
            for c in s["citations"].as_array().into_iter().flatten() {
                given.extend(c["quote"].as_str().map(String::from));
            }
        }
        let given: Vec<&str> = given.iter().map(String::as_str).collect();
        let kind = if r.get::<bool, _>("agent") {
            Kind::AgentReply
        } else {
            Kind::ChatReply
        };
        let origin = json!({"session": session, "seq": seq});
        if record(pool, tenant, project, kind, origin, at, &[&text], &given).await? > 0 {
            recorded += 1;
        }
        let files: Vec<(String, Vec<u8>)> = sqlx::query_as(
            "SELECT name, content FROM chat_files
              WHERE tenant_id = $1 AND project_id = $2 AND session_id = $3 AND seq = $4",
        )
        .bind(tenant)
        .bind(project)
        .bind(session)
        .bind(seq)
        .fetch_all(pool)
        .await?;
        for (name, content) in files {
            let Ok(content) = String::from_utf8(content) else {
                continue;
            };
            let origin = json!({"session": session, "seq": seq, "file": name});
            if record(
                pool,
                tenant,
                project,
                Kind::ChatFile,
                origin,
                at,
                &[&content],
                &given,
            )
            .await?
                > 0
            {
                recorded += 1;
            }
        }
    }
    // Approved statements: their words found in their evidence are the
    // sources', not Korestra's.
    note_statements(pool, evidence, tenant, project).await?;
    let memory: Option<(i32, String)> = sqlx::query_as(
        "SELECT version, content FROM memory_documents
          WHERE tenant_id = $1 AND project_id = $2 AND created_at < $3
          ORDER BY version DESC LIMIT 1",
    )
    .bind(tenant)
    .bind(project)
    .bind(queued)
    .fetch_optional(pool)
    .await?;
    if let Some((version, content)) = memory {
        if record_memory_document(pool, tenant, project, version, &content).await? > 0 {
            recorded += 1;
        }
    }
    sqlx::query("DELETE FROM korestra_writings_backfill WHERE tenant_id = $1 AND project_id = $2")
        .bind(tenant)
        .bind(project)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(recorded)
}

/// Start the backfill without waiting for it (a chat turn), when the project
/// still has one queued.
pub fn spawn_backfill(
    pool: PgPool,
    evidence: korestra_storage::EvidenceStore,
    tenant: Uuid,
    project: Uuid,
) {
    crate::settings::spawn(async move {
        if let Err(e) = backfill(&pool, &evidence, tenant, project).await {
            tracing::warn!(error = %e, concat!(korestra_domain::product!(), "'s earlier writings could not be fingerprinted"));
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn texts(t: &str) -> Vec<String> {
        words(t).into_iter().map(|w| w.text).collect()
    }

    #[test]
    fn markdown_punctuation_and_citation_markers_are_not_words() {
        assert_eq!(
            texts("**The kiln** restarts [1] at 2 am [L7fq2m9xa], see [step 2] and [S3, M12]."),
            ["the", "kiln", "restarts", "at", "2", "am", "see", "and"]
        );
        // A bracket that is not a marker keeps its words.
        assert_eq!(texts("[x] done [see below]"), ["x", "done", "see", "below"]);
        assert_eq!(texts("Größe änderung"), ["größe", "änderung"]);
    }

    fn matched_against(composed: &str, given: &str, text: &str) -> Vec<(usize, usize)> {
        let fp: HashSet<i64> = fingerprint(&[composed], &[given]).into_iter().collect();
        let m: Vec<bool> = windows(&words(text))
            .iter()
            .map(|h| fp.contains(h))
            .collect();
        passages(&m)
    }

    const REPLY: &str =
        "The kiln restarts every Sunday at two in the morning, right after the nightly backup.";

    #[test]
    fn a_paste_is_korestra_and_a_persons_edit_breaks_it() {
        let pasted = "FYI: **The kiln** restarts every Sunday at two in the morning, right after \
                      the nightly backup [1]";
        assert_eq!(matched_against(REPLY, "", pasted), vec![(1, 16)]);
        // One word changed: the 9 words before it are still Korestra's, the 5
        // after it too few; a quote of the whole sentence is the person's.
        let edited = "The kiln restarts every Sunday at two in the evening, right after the \
                      nightly backup.";
        assert_eq!(matched_against(REPLY, "", edited), vec![(0, 9)]);
        let edited = "The kiln restarts every Sunday at two, right after the nightly backup.";
        assert_eq!(matched_against(REPLY, "", edited), vec![]);
    }

    #[test]
    fn what_the_model_was_given_is_not_its_own() {
        let source = "Decision: API clients must send the JWT in a token request header.";
        let reply =
            format!("As decided: API clients must send the JWT in a token request header. {REPLY}");
        assert_eq!(matched_against(&reply, source, source), vec![]);
        assert!(!matched_against(&reply, source, REPLY).is_empty());
    }

    #[test]
    fn short_passages_are_not_judged() {
        assert_eq!(
            matched_against("ship it on Friday", "", "ship it on Friday"),
            vec![]
        );
        // Seven words: one window over, still under MIN_WORDS.
        assert_eq!(
            matched_against(
                "we ship the kiln on friday morning",
                "",
                "we ship the kiln on friday morning"
            ),
            vec![]
        );
        assert_eq!(
            matched_against(
                "we ship the kiln on friday morning early",
                "",
                "we ship the kiln on friday morning early"
            ),
            vec![(0, 8)]
        );
    }

    #[test]
    fn a_quote_maps_to_its_words() {
        let text = "PASTE **The kiln** restarts every Sunday";
        let w = words(text);
        assert_eq!(quote_words(&w, text, "kiln** restarts"), Some((2, 4)));
        assert_eq!(quote_words(&w, text, "absent"), None);
    }

    #[test]
    fn tool_results_are_their_results_not_the_calls_args() {
        let msg = format!(
            "TOOL_RESULTS_DATA: {}",
            json!([{"tool": "create_file", "args": {"content": "MODEL-WROTE this"},
                    "result": {"items": [{"text": "line one\nline two"}]}}])
        );
        let given = given_text(&msg);
        assert!(!given.contains("MODEL-WROTE"), "{given}");
        assert_eq!(texts(&given), ["line", "one", "line", "two"]);
        assert_eq!(given_text("plain"), "plain");
    }
}
