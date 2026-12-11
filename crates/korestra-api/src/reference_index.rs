// SPDX-License-Identifier: Apache-2.0
//! The reference index (RAG): everything collected, every recorded update,
//! with who, when and what changed.
//!
//! Project memory is the project's final understanding — what it is, how it
//! works, what was decided and why. The work's history — who said, changed or
//! decided what, and when — lives here instead. Only what the project agent
//! chose to keep is indexed. The index is a projection of
//! the evidence ledger: it needs no model, can be rebuilt from the stored
//! records at any time, and is searched by chat's `search_sources` under the
//! caller's source scope.
//!
//! Each revision gives **content** entries (the item as it read then, headed
//! with its people and times, in chunks) and **history** entries (one per
//! update: a page version with the lines it added and removed, a changelog
//! entry with the field it changed). An update carried by several revisions
//! is recorded once (`history_key`); an item's older content is marked
//! superseded by its newer content, while its history stays searchable.

use std::collections::BTreeSet;

use chrono::{DateTime, TimeZone, Utc};
use serde::Serialize;
use serde_json::Value;
use sqlx::{PgPool, Row};
use uuid::Uuid;

use crate::distill::{revision_text, withhold_secret_lines};

/// Bump when what an entry says changes: every revision is indexed again.
pub const INDEX_VERSION: i32 = 1;
/// Characters per content chunk.
pub const CHUNK_CHARS: usize = 1_500;
/// Changed lines shown for one update, and their characters.
const MAX_CHANGE_LINES: usize = 24;
const MAX_CHANGE_CHARS: usize = 1_200;
/// A line of a diff is cut here.
const MAX_LINE_CHARS: usize = 300;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryKind {
    Content,
    History,
}

impl EntryKind {
    fn as_str(self) -> &'static str {
        match self {
            EntryKind::Content => "content",
            EntryKind::History => "history",
        }
    }
}

/// One searchable entry of a revision.
#[derive(Debug, Clone)]
pub struct Entry {
    pub kind: EntryKind,
    /// Identifies one update of the item (`version:7`, `changelog:10023`).
    pub history_key: Option<String>,
    pub actor: Option<String>,
    pub occurred_at: Option<DateTime<Utc>>,
    pub body: String,
}

impl Entry {
    fn content(body: String, actor: Option<String>, occurred_at: Option<DateTime<Utc>>) -> Self {
        Self {
            kind: EntryKind::Content,
            history_key: None,
            actor,
            occurred_at,
            body,
        }
    }
}

// ---------------------------------------------------------------------------
// Times and changes
// ---------------------------------------------------------------------------

/// A source's timestamp: RFC 3339, Jira's `+0000` form, or Slack's
/// seconds-since-the-epoch `ts`.
pub fn parse_time(s: &str) -> Option<DateTime<Utc>> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    if let Ok(t) = DateTime::parse_from_rfc3339(s) {
        return Some(t.with_timezone(&Utc));
    }
    for f in ["%Y-%m-%dT%H:%M:%S%.f%z", "%Y-%m-%dT%H:%M:%S%z"] {
        if let Ok(t) = DateTime::parse_from_str(s, f) {
            return Some(t.with_timezone(&Utc));
        }
    }
    let secs = s.split('.').next().unwrap_or("");
    if secs.len() >= 9 && secs.chars().all(|c| c.is_ascii_digit()) {
        return Utc.timestamp_opt(secs.parse().ok()?, 0).single();
    }
    None
}

fn format_time(t: DateTime<Utc>) -> String {
    t.format("%Y-%m-%d %H:%M UTC").to_string()
}

/// A time as people read it; an unparseable value is shown as it came.
fn when(s: &str) -> String {
    parse_time(s)
        .map(format_time)
        .unwrap_or_else(|| s.trim().to_string())
}

fn clip(line: &str, max: usize) -> String {
    if line.chars().count() <= max {
        line.to_string()
    } else {
        let mut t: String = line.chars().take(max).collect();
        t.push('…');
        t
    }
}

/// The lines removed from `old` ("- …") and added in `new` ("+ …"), in
/// document order, bounded. Blank lines and whitespace-only changes are not
/// changes.
pub fn changed_lines(old: &str, new: &str) -> String {
    let a: Vec<&str> = old
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    let b: Vec<&str> = new
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    let mut ops: Vec<(char, &str)> = Vec::new();
    if a.len().saturating_mul(b.len()) <= 4_000_000 {
        // Longest common subsequence of lines, then walk it in order.
        let (n, m) = (a.len(), b.len());
        let mut lcs = vec![0u16; (n + 1) * (m + 1)];
        let at = |i: usize, j: usize| i * (m + 1) + j;
        for i in (0..n).rev() {
            for j in (0..m).rev() {
                lcs[at(i, j)] = if a[i] == b[j] {
                    lcs[at(i + 1, j + 1)].saturating_add(1)
                } else {
                    lcs[at(i + 1, j)].max(lcs[at(i, j + 1)])
                };
            }
        }
        let (mut i, mut j) = (0, 0);
        while i < n || j < m {
            if i < n && j < m && a[i] == b[j] {
                i += 1;
                j += 1;
            } else if i < n && (j == m || lcs[at(i + 1, j)] >= lcs[at(i, j + 1)]) {
                // What went comes before what replaced it.
                ops.push(('-', a[i]));
                i += 1;
            } else {
                ops.push(('+', b[j]));
                j += 1;
            }
        }
    } else {
        // Too large to align: what is gone and what is new, as sets.
        let old_set: BTreeSet<&str> = a.iter().copied().collect();
        let new_set: BTreeSet<&str> = b.iter().copied().collect();
        ops.extend(
            a.iter()
                .filter(|l| !new_set.contains(*l))
                .map(|l| ('-', *l)),
        );
        ops.extend(
            b.iter()
                .filter(|l| !old_set.contains(*l))
                .map(|l| ('+', *l)),
        );
    }
    if ops.is_empty() {
        return "no change to the text (title, labels or comments only)".into();
    }
    let mut out = String::new();
    let mut shown = 0;
    for (sign, line) in &ops {
        let next = format!("{sign} {}\n", clip(line, MAX_LINE_CHARS));
        if shown >= MAX_CHANGE_LINES
            || out.chars().count() + next.chars().count() > MAX_CHANGE_CHARS
        {
            break;
        }
        out.push_str(&next);
        shown += 1;
    }
    if shown < ops.len() {
        out.push_str(&format!("(… {} more changed line(s))\n", ops.len() - shown));
    }
    out.trim_end().to_string()
}

/// The first lines of a new text, for an update that created the item.
fn opening_lines(text: &str) -> String {
    changed_lines("", text)
}

// ---------------------------------------------------------------------------
// What each kind of record says
// ---------------------------------------------------------------------------

fn text_of(v: &Value, k: &str) -> String {
    v.get(k)
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .trim()
        .to_string()
}

fn opt(v: &Value, k: &str) -> Option<String> {
    Some(text_of(v, k)).filter(|s| !s.is_empty())
}

/// Comments as dated lines: `Comment by Carol on 2026-03-03 08:00 UTC: …`.
fn comment_lines(record: &Value) -> String {
    comment_lines_of(
        record
            .get("comments")
            .and_then(|c| c.as_array())
            .map(Vec::as_slice)
            .unwrap_or_default(),
    )
}

/// A page's comments as text: each with who and when, an inline comment
/// with the passage it is on and its state, and its replies after it.
pub(crate) fn comment_lines_of(comments: &[Value]) -> String {
    let line = |c: &Value, reply: bool| -> Option<String> {
        let body = opt(c, "body_text").or_else(|| opt(c, "body"))?;
        let who = opt(c, "author").unwrap_or_else(|| "unknown".into());
        let at = opt(c, "created")
            .map(|t| format!(" on {}", when(&t)))
            .unwrap_or_default();
        if reply {
            return Some(format!("\n  Reply by {who}{at}: {body}"));
        }
        let inline = c.get("inline").and_then(|v| v.as_bool()) == Some(true);
        let label = if inline { "Inline comment" } else { "Comment" };
        let passage = opt(c, "selection")
            .map(|p| format!(", on the passage \"{p}\""))
            .unwrap_or_default();
        let state = opt(c, "resolution")
            .filter(|r| r != "open")
            .map(|r| format!(" ({r})"))
            .unwrap_or_default();
        Some(format!("\n{label} by {who}{at}{passage}{state}: {body}"))
    };
    let id = |c: &Value| text_of(c, "id");
    let has_parent =
        |c: &Value| opt(c, "parent_id").is_some_and(|p| comments.iter().any(|x| id(x) == p));
    let mut out = String::new();
    for c in comments.iter().filter(|c| !has_parent(c)) {
        out.push_str(&line(c, false).unwrap_or_default());
        let me = id(c);
        for r in comments
            .iter()
            .filter(|r| !me.is_empty() && opt(r, "parent_id").as_deref() == Some(me.as_str()))
        {
            out.push_str(&line(r, true).unwrap_or_default());
        }
    }
    out
}

/// How an entry from a Slack DM or group DM begins: what a person's search
/// leaves out.
const SLACK_DM_HEAD: &str = "Slack direct message (";
const SLACK_GROUP_DM_HEAD: &str = "Slack group DM (";

fn slack(record: &Value) -> Vec<Entry> {
    // Join notices and other system messages assert nothing.
    if opt(record, "subtype").is_some() {
        return vec![];
    }
    let Some(text) = opt(record, "text") else {
        return vec![];
    };
    let who = opt(record, "user_name")
        .or_else(|| opt(record, "user"))
        .or_else(|| opt(record, "bot_id"));
    let at = parse_time(&text_of(record, "ts"));
    let name = text_of(record, "channel_name");
    let place = match text_of(record, "conversation_kind").as_str() {
        "im" => format!("{SLACK_DM_HEAD}{name})"),
        "mpim" => format!("{SLACK_GROUP_DM_HEAD}{name})"),
        _ => format!("Slack message in #{name}"),
    };
    let mut head = place;
    if let Some(w) = &who {
        head.push_str(&format!(" by {w}"));
    }
    if let Some(t) = at {
        head.push_str(&format!(" on {}", format_time(t)));
    }
    if record.get("edited").and_then(|v| v.as_bool()) == Some(true) {
        head.push_str(" (edited)");
    }
    if record.get("is_thread_reply").and_then(|v| v.as_bool()) == Some(true) {
        head.push_str(" (reply in a thread)");
    }
    vec![Entry::content(format!("{head}:\n{text}"), who, at)]
}

/// A Google Drive file kept by the agent: its
/// text with owners and the last change, its comments, and one history
/// entry per revision (who, when — Drive gives no text per revision).
fn google_drive(record: &Value) -> Vec<Entry> {
    let name = text_of(record, "name");
    let kind = opt(record, "file_kind")
        .map(|k| format!(" ({k})"))
        .unwrap_or_default();
    let by = opt(record, "last_modified_by");
    let at = opt(record, "modified_time");
    let mut head = format!("Google Drive file \"{name}\"{kind}");
    let owners: Vec<String> = record
        .get("owners")
        .and_then(|o| o.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default();
    if !owners.is_empty() {
        head.push_str(&format!(", owned by {}", owners.join(", ")));
    }
    if let Some(b) = &by {
        head.push_str(&format!(", last changed by {b}"));
    }
    if let Some(t) = &at {
        head.push_str(&format!(" on {}", when(t)));
    }
    let mut body = format!("{head}:\n{}", text_of(record, "text"));
    for c in record
        .get("comments")
        .and_then(|c| c.as_array())
        .into_iter()
        .flatten()
    {
        let on = opt(c, "quoted")
            .map(|q| format!(" on \"{q}\""))
            .unwrap_or_default();
        let resolved = if c.get("resolved").and_then(|r| r.as_bool()) == Some(true) {
            " (resolved)"
        } else {
            ""
        };
        body.push_str(&format!(
            "\nComment by {} on {}{on}{resolved}: {}",
            opt(c, "author").unwrap_or_else(|| "someone".into()),
            when(&text_of(c, "created_time")),
            text_of(c, "content")
        ));
        for r in c
            .get("replies")
            .and_then(|r| r.as_array())
            .into_iter()
            .flatten()
        {
            if let Some([who, said, at]) = r.as_array().map(|a| {
                [0, 1, 2].map(|i| a.get(i).and_then(|v| v.as_str()).unwrap_or("").to_string())
            }) {
                body.push_str(&format!("\n  Reply by {who} on {}: {said}", when(&at)));
            }
        }
    }
    let mut out = vec![Entry::content(
        body,
        by.clone(),
        at.as_deref().and_then(parse_time),
    )];
    for r in record
        .get("revisions")
        .and_then(|r| r.as_array())
        .into_iter()
        .flatten()
    {
        let id = text_of(r, "id");
        let who = opt(r, "by");
        let t = text_of(r, "modified_time");
        out.push(Entry {
            kind: EntryKind::History,
            history_key: Some(format!("revision:{id}")),
            actor: who.clone(),
            occurred_at: parse_time(&t),
            body: format!(
                "Google Drive file \"{name}\" — revision {id} by {} on {}",
                who.unwrap_or_else(|| "unknown".into()),
                when(&t)
            ),
        });
    }
    out
}

/// A Google Chat message kept by the agent.
fn google_chat(record: &Value) -> Vec<Entry> {
    let Some(text) = opt(record, "text") else {
        return vec![];
    };
    let who = opt(record, "sender");
    let at = parse_time(&text_of(record, "create_time"));
    let name = text_of(record, "space_name");
    let mut head = match text_of(record, "space_type").as_str() {
        "DIRECT_MESSAGE" => "Google Chat direct message".to_string(),
        "GROUP_CHAT" => format!("Google Chat group chat ({name})"),
        _ => format!("Google Chat message in {name}"),
    };
    if let Some(w) = &who {
        head.push_str(&format!(" by {w}"));
    }
    if let Some(t) = at {
        head.push_str(&format!(" on {}", format_time(t)));
    }
    if record.get("thread_reply").and_then(|v| v.as_bool()) == Some(true) {
        head.push_str(" (reply in a thread)");
    }
    vec![Entry::content(format!("{head}:\n{text}"), who, at)]
}

fn confluence(record: &Value, previous_text: Option<&str>) -> Vec<Entry> {
    let title = text_of(record, "title");
    let space = opt(record, "space_key")
        .map(|k| format!(" (space {k})"))
        .unwrap_or_default();
    let number = record
        .get("version_number")
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let author = opt(record, "version_author");
    let at = opt(record, "version_created_at");
    let body = text_of(record, "body_text");

    let mut head = format!("Confluence page \"{title}\"{space}");
    if number > 0 {
        head.push_str(&format!(" — version {number}"));
        if let Some(a) = &author {
            head.push_str(&format!(", last edited by {a}"));
        }
        if let Some(t) = &at {
            head.push_str(&format!(" on {}", when(t)));
        }
    }
    let mut out = Vec::new();
    let content = format!("{head}:\n{body}{}", comment_lines(record));
    if content.trim().len() > head.len() + 2 {
        out.push(Entry::content(
            content,
            author.clone(),
            at.as_deref().and_then(parse_time),
        ));
    }

    // Every recorded update: who, when, why, and what changed.
    let mut versions: Vec<Value> = record
        .get("versions")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    versions.sort_by_key(|v| v.get("number").and_then(|n| n.as_u64()).unwrap_or(0));
    if versions.is_empty() && number > 0 {
        // Recorded before versions were collected: the observed one.
        versions.push(serde_json::json!({
            "number": number, "author": author, "created_at": at, "body_text": body,
        }));
    }
    let mut before: Option<String> = previous_text.map(String::from);
    for v in &versions {
        let n = v.get("number").and_then(|n| n.as_u64()).unwrap_or(0);
        let text = opt(v, "body_text").or_else(|| (n == number).then(|| body.clone()));
        let who = opt(v, "author");
        let at = opt(v, "created_at");
        let change = match (&before, &text) {
            (Some(b), Some(t)) => changed_lines(b, t),
            (None, Some(t)) if n == 1 => format!("created the page:\n{}", opening_lines(t)),
            (None, Some(_)) => "(the earlier text was not recorded)".into(),
            (_, None) => "(this version's text was not recorded)".into(),
        };
        let mut h = format!("Confluence page \"{title}\"{space} — version {n}");
        h.push_str(&format!(
            " by {}",
            who.clone().unwrap_or_else(|| "unknown".into())
        ));
        if let Some(t) = &at {
            h.push_str(&format!(" on {}", when(t)));
        }
        if let Some(m) = opt(v, "message") {
            h.push_str(&format!(" (message: {m})"));
        }
        if v.get("minor_edit").and_then(|m| m.as_bool()) == Some(true) {
            h.push_str(" (minor edit)");
        }
        out.push(Entry {
            kind: EntryKind::History,
            history_key: Some(format!("version:{n}")),
            actor: who,
            occurred_at: at.as_deref().and_then(parse_time),
            body: format!("{h}\nWhat changed:\n{change}"),
        });
        if text.is_some() {
            before = text;
        }
    }
    out
}

fn jira(record: &Value) -> Vec<Entry> {
    let key = text_of(record, "key");
    let summary = text_of(record, "summary");
    let kind = opt(record, "issue_type")
        .map(|t| format!(" ({t})"))
        .unwrap_or_default();
    let status = record
        .get("status")
        .and_then(|s| s.get("name").and_then(|n| n.as_str()).or(s.as_str()))
        .unwrap_or("")
        .to_string();
    let mut facts = Vec::new();
    if !status.is_empty() {
        facts.push(format!("status {status}"));
    }
    if let Some(r) = opt(record, "reporter") {
        facts.push(format!("reported by {r}"));
    }
    if let Some(a) = opt(record, "assignee") {
        facts.push(format!("assigned to {a}"));
    } else if record.get("assignee").is_some() {
        facts.push("unassigned".into());
    }
    if let Some(t) = opt(record, "created") {
        facts.push(format!("created {}", when(&t)));
    }
    if let Some(t) = opt(record, "updated") {
        facts.push(format!("updated {}", when(&t)));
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
    let mut content = format!("Jira issue {key}{kind}: {summary}");
    if !facts.is_empty() {
        content.push_str(&format!("\n{}", facts.join(" · ")));
    }
    for (label, k) in [("Labels", "labels"), ("Components", "components")] {
        let l = list(k);
        if !l.is_empty() {
            content.push_str(&format!("\n{label}: {l}"));
        }
    }
    if let Some(d) = opt(record, "description_text") {
        content.push_str(&format!("\n{d}"));
    }
    content.push_str(&comment_lines(record));
    let mut out = vec![Entry::content(
        content,
        opt(record, "assignee"),
        opt(record, "updated").as_deref().and_then(parse_time),
    )];

    for e in record
        .get("changelog")
        .and_then(|c| c.as_array())
        .into_iter()
        .flatten()
    {
        let items: Vec<String> = e
            .get("items")
            .and_then(|i| i.as_array())
            .into_iter()
            .flatten()
            .map(|i| {
                let side = |k: &str| opt(i, k).unwrap_or_else(|| "(none)".into());
                format!("{}: {} → {}", text_of(i, "field"), side("from"), side("to"))
            })
            .collect();
        if items.is_empty() {
            continue;
        }
        let who = opt(e, "author");
        let at = opt(e, "created");
        let id = opt(e, "id")
            .unwrap_or_else(|| format!("{}|{}", at.clone().unwrap_or_default(), items.join(";")));
        let mut h = format!(
            "Jira issue {key} \"{summary}\" — changed by {}",
            who.clone().unwrap_or_else(|| "unknown".into())
        );
        if let Some(t) = &at {
            h.push_str(&format!(" on {}", when(t)));
        }
        out.push(Entry {
            kind: EntryKind::History,
            history_key: Some(format!("changelog:{id}")),
            actor: who,
            occurred_at: at.as_deref().and_then(parse_time),
            body: format!("{h}: {}", items.join("; ")),
        });
    }
    out
}

fn github_issue(record: &Value) -> Vec<Entry> {
    let kind = if text_of(record, "kind") == "pull_request" {
        "pull request"
    } else {
        "issue"
    };
    let number = record.get("number").and_then(|n| n.as_i64()).unwrap_or(0);
    let mut head = format!(
        "GitHub {kind} #{number} in {} ({})",
        text_of(record, "repo"),
        text_of(record, "state")
    );
    let author = opt(record, "author");
    if let Some(a) = &author {
        head.push_str(&format!(" by {a}"));
    }
    let updated = opt(record, "updated_at");
    if let Some(t) = &updated {
        head.push_str(&format!(", updated {}", when(t)));
    }
    let mut body = format!("{head}: {}", text_of(record, "title"));
    if let Some(b) = opt(record, "body") {
        body.push_str(&format!("\n\n{b}"));
    }
    body.push_str(&github_discussion(record));
    body.push_str(&github_pull_changes(record));
    vec![Entry::content(
        body,
        author,
        updated.as_deref().and_then(parse_time),
    )]
}

/// A pull request read whole:
/// its branches, commits and every changed file with its diff.
fn github_pull_changes(record: &Value) -> String {
    let list = |k: &str| {
        record
            .get(k)
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default()
    };
    let mut out = String::new();
    if let (Some(h), Some(b)) = (opt(record, "head_ref"), opt(record, "base_ref")) {
        out.push_str(&format!("\nBranches: {h} into {b}"));
        if let Some(m) = opt(record, "merged_by") {
            out.push_str(&format!(", merged by {m}"));
        }
    }
    for c in list("commits_read") {
        let sha = text_of(&c, "sha");
        out.push_str(&format!(
            "\nCommit {} by {}: {}",
            &sha[..sha.len().min(7)],
            opt(&c, "author").unwrap_or_else(|| "unknown".into()),
            text_of(&c, "message").lines().next().unwrap_or("")
        ));
    }
    for f in list("files") {
        out.push_str(&format!(
            "\nFile {} ({}, +{}/-{})",
            text_of(&f, "path"),
            text_of(&f, "status"),
            f.get("additions").and_then(|n| n.as_u64()).unwrap_or(0),
            f.get("deletions").and_then(|n| n.as_u64()).unwrap_or(0)
        ));
        if let Some(n) = opt(&f, "patch_note") {
            out.push_str(&format!(" [{n}]"));
        }
        if let Some(p) = opt(&f, "patch") {
            out.push_str(&format!("\n{p}"));
        }
    }
    out
}

/// An issue's or pull request's discussion: comments, reviews and review
/// comments on the code, each with who and when.
pub(crate) fn github_discussion(record: &Value) -> String {
    let list = |k: &str| {
        record
            .get(k)
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default()
    };
    let by = |c: &Value, at: &str| {
        let who = opt(c, "author").unwrap_or_else(|| "unknown".into());
        let at = opt(c, at)
            .map(|t| format!(" on {}", when(&t)))
            .unwrap_or_default();
        format!("{who}{at}")
    };
    let mut out = String::new();
    for c in list("comments") {
        if let Some(b) = opt(&c, "body") {
            out.push_str(&format!("\nComment by {}: {b}", by(&c, "created_at")));
        }
    }
    for r in list("reviews") {
        let verdict = opt(&r, "state")
            .map(|s| format!(" ({})", s.to_lowercase().replace('_', " ")))
            .unwrap_or_default();
        let body = opt(&r, "body")
            .map(|b| format!(": {b}"))
            .unwrap_or_default();
        out.push_str(&format!(
            "\nReview by {}{verdict}{body}",
            by(&r, "submitted_at")
        ));
    }
    for c in list("review_comments") {
        let Some(b) = opt(&c, "body") else { continue };
        let place = match (opt(&c, "path"), c.get("line").and_then(|l| l.as_u64())) {
            (Some(p), Some(l)) => format!(" on {p} line {l}"),
            (Some(p), None) => format!(" on {p}"),
            _ => String::new(),
        };
        let reply = if c.get("in_reply_to").is_some_and(|v| !v.is_null()) {
            " (a reply)"
        } else {
            ""
        };
        out.push_str(&format!(
            "\nReview comment by {}{place}{reply}: {b}",
            by(&c, "created_at")
        ));
    }
    if record.get("truncated").and_then(|t| t.as_bool()) == Some(true) {
        out.push_str("\n(The discussion is longer than what was read.)");
    }
    for part in list("unreadable") {
        if let Some(p) = part.as_str() {
            out.push_str(&format!("\n(Not readable with this token — {p})"));
        }
    }
    out
}

/// Everything one stored record says, as index entries. `previous_text` is
/// the item's text in its previous revision, when there was one: the first
/// update this record carries is compared with it.
pub fn entries(record: &Value, previous_text: Option<&str>) -> Vec<Entry> {
    match text_of(record, "kind").as_str() {
        "slack_message" => slack(record),
        "confluence_page" => confluence(record, previous_text),
        "jira_issue" => jira(record),
        "google_drive_file" => google_drive(record),
        "google_chat_message" => google_chat(record),
        "issue" | "pull_request" => github_issue(record),
        // A comparison, release, workflow run, job log or repository read
        // whole.
        // …and a Jira board's definition.
        "github_text" | "jira_board" => opt(record, "text")
            .map(|t| vec![Entry::content(t, None, None)])
            .unwrap_or_default(),
        // A file attached to an item.
        "source_file" => opt(record, "text")
            .map(|t| {
                let place = match text_of(record, "provider").as_str() {
                    "slack" => "a Slack message",
                    "jira" => "a Jira issue",
                    "confluence" => "a Confluence page",
                    "github" => "a GitHub issue or pull request",
                    "google_chat" => "a Google Chat message",
                    _ => "a source item",
                };
                vec![Entry::content(
                    format!("File {} attached to {place}:\n{t}", text_of(record, "name")),
                    None,
                    None,
                )]
            })
            .unwrap_or_default(),
        // A note a person wrote in Korestra.
        "owner_note" => opt(record, "text")
            .map(|t| {
                let who = opt(record, "author");
                let at = opt(record, "created_at").as_deref().and_then(parse_time);
                let mut head = concat!("Note in ", korestra_domain::product!()).to_string();
                if let Some(w) = &who {
                    head.push_str(&format!(" by {w}"));
                }
                if let Some(t) = at {
                    head.push_str(&format!(" on {}", format_time(t)));
                }
                vec![Entry::content(format!("{head}: {t}"), who, at)]
            })
            .unwrap_or_default(),
        "commit" => revision_text(record)
            .map(|t| {
                vec![Entry::content(
                    t,
                    opt(record, "author_name").or_else(|| opt(record, "author_login")),
                    opt(record, "authored_at").as_deref().and_then(parse_time),
                )]
            })
            .unwrap_or_default(),
        _ => revision_text(record)
            .map(|t| vec![Entry::content(t, None, None)])
            .unwrap_or_default(),
    }
}

/// Split a rendered text into chunks at line boundaries. Every chunk after
/// the first repeats the first line, so a reader always knows what it is.
pub(crate) fn chunks(text: &str) -> Vec<String> {
    let header = text.lines().next().unwrap_or("").to_string();
    let mut out = Vec::new();
    let mut current = String::new();
    for line in text.lines() {
        let line: String = line.chars().take(CHUNK_CHARS).collect();
        if !current.is_empty() && current.chars().count() + line.chars().count() > CHUNK_CHARS {
            out.push(std::mem::take(&mut current));
            current = format!("{header} (continued)\n");
        }
        current.push_str(&line);
        current.push('\n');
    }
    if !current.trim().is_empty() {
        out.push(current);
    }
    out.into_iter().map(|c| c.trim_end().to_string()).collect()
}

// ---------------------------------------------------------------------------
// Indexing
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Clone, Serialize)]
pub struct IndexReport {
    /// Revisions indexed this call.
    pub revisions: usize,
    /// Entries written.
    pub entries: usize,
    /// Entries left out because they still looked like a credential.
    pub withheld: usize,
    /// More revisions wait than this call was allowed to index.
    pub more: bool,
}

fn load(evidence: &korestra_storage::EvidenceStore, object_ref: Option<&str>) -> Option<Value> {
    object_ref
        .and_then(|r| evidence.get_by_str(r).ok())
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
}

/// Index up to `max` revisions of the project that are not indexed yet (or
/// were indexed by an older renderer), oldest first so an item's history is
/// built in order. Needs no model; safe to run from anywhere, any number of
/// times.
pub async fn index_pending(
    pool: &PgPool,
    evidence: &korestra_storage::EvidenceStore,
    tenant: Uuid,
    project: Uuid,
    max: usize,
) -> Result<IndexReport, sqlx::Error> {
    // A deleted project's references were dropped with it; never rebuild them.
    let deleted: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM project_lifecycle
                         WHERE tenant_id = $1 AND project_id = $2 AND state = 'deleted')",
    )
    .bind(tenant)
    .bind(project)
    .fetch_one(pool)
    .await?;
    if deleted {
        return Ok(IndexReport::default());
    }
    let rows = sqlx::query(
        r#"
        SELECT r.id, r.source_id, r.item_ref, r.object_ref, r.observed_timestamp
          FROM source_revisions r
          -- Only what the agent kept is a reference.
          JOIN agent_kept k
            ON k.tenant_id = r.tenant_id AND k.project_id = r.project_id
           AND k.revision_id = r.id
          LEFT JOIN reference_index_state x
                 ON x.tenant_id = r.tenant_id AND x.project_id = r.project_id
                AND x.revision_id = r.id
         WHERE r.tenant_id = $1 AND r.project_id = $2
           AND (x.revision_id IS NULL OR x.index_version <> $3)
         ORDER BY r.observed_timestamp, r.id
         LIMIT $4
        "#,
    )
    .bind(tenant)
    .bind(project)
    .bind(INDEX_VERSION)
    .bind(max as i64)
    .fetch_all(pool)
    .await?;
    let mut report = IndexReport {
        more: rows.len() >= max,
        ..Default::default()
    };
    for row in rows {
        let revision: Uuid = row.get("id");
        let source: Uuid = row.get("source_id");
        let item_ref: String = row.get("item_ref");
        let object_ref: Option<String> = row.get("object_ref");
        let observed: DateTime<Utc> = row.get("observed_timestamp");
        let record = load(evidence, object_ref.as_deref());
        let previous_text = match &record {
            Some(r) if text_of(r, "kind") == "confluence_page" => {
                let prev: Option<Option<String>> = sqlx::query_scalar(
                    "SELECT object_ref FROM source_revisions
                      WHERE tenant_id = $1 AND project_id = $2 AND source_id = $3
                        AND item_ref = $4 AND (observed_timestamp, id) < ($5, $6)
                      ORDER BY observed_timestamp DESC, id DESC LIMIT 1",
                )
                .bind(tenant)
                .bind(project)
                .bind(source)
                .bind(&item_ref)
                .bind(observed)
                .bind(revision)
                .fetch_optional(pool)
                .await?;
                prev.flatten()
                    .and_then(|o| load(evidence, Some(&o)))
                    .map(|p| text_of(&p, "body_text"))
            }
            _ => None,
        };
        let mut rows_out: Vec<Entry> = Vec::new();
        for e in record
            .as_ref()
            .map(|r| entries(r, previous_text.as_deref()))
            .unwrap_or_default()
        {
            let parts = match e.kind {
                EntryKind::Content => chunks(&e.body),
                EntryKind::History => vec![e.body.clone()],
            };
            for part in parts {
                let (safe, _) = withhold_secret_lines(&part);
                if korestra_model::contains_secret_shape(&safe) {
                    report.withheld += 1;
                    continue;
                }
                rows_out.push(Entry {
                    body: safe,
                    ..e.clone()
                });
            }
        }

        let mut tx = pool.begin().await?;
        sqlx::query(
            "DELETE FROM reference_entries
              WHERE tenant_id = $1 AND project_id = $2 AND revision_id = $3",
        )
        .bind(tenant)
        .bind(project)
        .bind(revision)
        .execute(&mut *tx)
        .await?;
        let mut written = 0usize;
        let mut has_content = false;
        for (n, e) in rows_out.iter().enumerate() {
            let done = sqlx::query(
                r#"
                INSERT INTO reference_entries
                  (tenant_id, project_id, source_id, revision_id, entry_no, item_ref,
                   entry_kind, history_key, actor, occurred_at, observed_at, body, indexed_at)
                VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,NOW())
                ON CONFLICT DO NOTHING
                "#,
            )
            .bind(tenant)
            .bind(project)
            .bind(source)
            .bind(revision)
            .bind(n as i32)
            .bind(&item_ref)
            .bind(e.kind.as_str())
            .bind(&e.history_key)
            .bind(&e.actor)
            .bind(e.occurred_at)
            .bind(observed)
            .bind(&e.body)
            .execute(&mut *tx)
            .await?
            .rows_affected();
            written += done as usize;
            has_content |= done > 0 && e.kind == EntryKind::Content;
        }
        if has_content {
            // The item's newest content is what it says now; older content
            // stays, superseded, and its history stays searchable.
            sqlx::query(
                "UPDATE reference_entries SET superseded = (observed_at, revision_id) < ($5, $6)
                  WHERE tenant_id = $1 AND project_id = $2 AND source_id = $3
                    AND item_ref = $4 AND entry_kind = 'content'
                    AND (revision_id = $6 OR observed_at <= $5)",
            )
            .bind(tenant)
            .bind(project)
            .bind(source)
            .bind(&item_ref)
            .bind(observed)
            .bind(revision)
            .execute(&mut *tx)
            .await?;
            let newer: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM reference_entries
                                 WHERE tenant_id = $1 AND project_id = $2 AND source_id = $3
                                   AND item_ref = $4 AND entry_kind = 'content'
                                   AND (observed_at, revision_id) > ($5, $6))",
            )
            .bind(tenant)
            .bind(project)
            .bind(source)
            .bind(&item_ref)
            .bind(observed)
            .bind(revision)
            .fetch_one(&mut *tx)
            .await?;
            if newer {
                sqlx::query(
                    "UPDATE reference_entries SET superseded = TRUE
                      WHERE tenant_id = $1 AND project_id = $2 AND revision_id = $3
                        AND entry_kind = 'content'",
                )
                .bind(tenant)
                .bind(project)
                .bind(revision)
                .execute(&mut *tx)
                .await?;
            }
        }
        sqlx::query(
            r#"
            INSERT INTO reference_index_state
              (tenant_id, project_id, source_id, revision_id, entries, index_version, indexed_at)
            VALUES ($1,$2,$3,$4,$5,$6,NOW())
            ON CONFLICT (tenant_id, project_id, revision_id)
            DO UPDATE SET entries = EXCLUDED.entries, index_version = EXCLUDED.index_version,
                          indexed_at = EXCLUDED.indexed_at
            "#,
        )
        .bind(tenant)
        .bind(project)
        .bind(source)
        .bind(revision)
        .bind(written as i32)
        .bind(INDEX_VERSION)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        report.revisions += 1;
        report.entries += written;
    }
    Ok(report)
}

/// Index everything that waits, in bounded rounds.
pub async fn index_all(
    pool: &PgPool,
    evidence: &korestra_storage::EvidenceStore,
    tenant: Uuid,
    project: Uuid,
) -> Result<IndexReport, sqlx::Error> {
    let mut total = IndexReport::default();
    loop {
        let r = index_pending(pool, evidence, tenant, project, 1_000).await?;
        total.revisions += r.revisions;
        total.entries += r.entries;
        total.withheld += r.withheld;
        if !r.more || r.revisions == 0 {
            return Ok(total);
        }
    }
}

// ---------------------------------------------------------------------------
// Search
// ---------------------------------------------------------------------------

/// One entry found.
#[derive(Debug, Clone)]
pub struct Hit {
    pub revision_id: Uuid,
    pub source_id: Uuid,
    pub item_ref: String,
    pub provider: String,
    pub source_name: String,
    pub entry_kind: String,
    pub actor: Option<String>,
    pub occurred_at: Option<DateTime<Utc>>,
    pub body: String,
}

/// A full-text query matching ANY of the words of `query` (a model's short
/// keyword query). Only letters and digits reach the query syntax.
pub fn tsquery_of(query: &str) -> Option<String> {
    let mut seen = BTreeSet::new();
    let mut words = Vec::new();
    for w in query.split(|c: char| !c.is_alphanumeric()) {
        let w = w.to_lowercase();
        if w.chars().count() < 2 || !seen.insert(w.clone()) {
            continue;
        }
        words.push(w);
        if words.len() >= 16 {
            break;
        }
    }
    (!words.is_empty()).then(|| words.join(" | "))
}

/// Entries matching `query`, best first: the caller's source scope is
/// applied inside the query, items found to be about another project are
/// left out, and an item's superseded content is not returned (its history
/// is).
pub async fn search(
    pool: &PgPool,
    scope: Option<&korestra_storage::policy::SourceScope>,
    tenant: Uuid,
    project: Uuid,
    query: &str,
    limit: usize,
) -> Result<Vec<Hit>, sqlx::Error> {
    search_in(pool, scope, tenant, project, query, limit, true).await
}

/// `search`, leaving out what was kept from Slack DMs and group DMs unless
/// `private_slack`.
pub async fn search_in(
    pool: &PgPool,
    scope: Option<&korestra_storage::policy::SourceScope>,
    tenant: Uuid,
    project: Uuid,
    query: &str,
    limit: usize,
    private_slack: bool,
) -> Result<Vec<Hit>, sqlx::Error> {
    let Some(q) = tsquery_of(query) else {
        return Ok(vec![]);
    };
    let mut tx = pool.begin().await?;
    korestra_storage::policy::apply_scope(&mut tx, scope).await?;
    let rows = sqlx::query(
        r#"
        SELECT e.revision_id, e.source_id, e.item_ref, e.entry_kind, e.actor, e.occurred_at,
               e.body, s.provider, s.name
          FROM reference_entries e
          JOIN sources s ON s.tenant_id = e.tenant_id AND s.project_id = e.project_id
                        AND s.id = e.source_id,
               to_tsquery('english', $3) q
         WHERE e.tenant_id = $1 AND e.project_id = $2
           AND e.fts @@ q
           AND NOT e.superseded
           AND (NOT korestra_scope_enforced() OR e.source_id = ANY (korestra_source_scope()))
           -- Items read and found to be about another project are not this
           -- project's.
           AND NOT EXISTS (
               SELECT 1 FROM item_relevance v
                WHERE v.tenant_id = e.tenant_id AND v.project_id = e.project_id
                  AND v.source_id = e.source_id AND v.item_ref = e.item_ref
                  AND v.verdict = 'not_relevant')
           -- A DM's id starts with D; a kept DM or group DM says what it is.
           AND ($5 OR NOT (s.provider = 'slack'
                           AND (e.item_ref LIKE 'slack:D%'
                                OR starts_with(e.body, $6) OR starts_with(e.body, $7))))
         ORDER BY ts_rank_cd(e.fts, q) DESC, COALESCE(e.occurred_at, e.observed_at) DESC
         LIMIT $4
        "#,
    )
    .bind(tenant)
    .bind(project)
    .bind(&q)
    .bind(limit as i64)
    .bind(private_slack)
    .bind(SLACK_DM_HEAD)
    .bind(SLACK_GROUP_DM_HEAD)
    .fetch_all(&mut *tx)
    .await?;
    drop(tx);
    Ok(rows
        .into_iter()
        .map(|r| Hit {
            revision_id: r.get("revision_id"),
            source_id: r.get("source_id"),
            item_ref: r.get("item_ref"),
            provider: r.get("provider"),
            source_name: r.get("name"),
            entry_kind: r.get("entry_kind"),
            actor: r.get("actor"),
            occurred_at: r.get("occurred_at"),
            body: r.get("body"),
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_long_revision_is_chunked_with_its_header_on_every_chunk() {
        let body: String = (0..400)
            .map(|i| format!("line {i} of the patch\n"))
            .collect();
        let text = format!("GitHub commit abc in acme/api by Dev:\n{body}");
        let parts = chunks(&text);
        assert!(parts.len() > 1);
        assert!(parts.iter().all(|p| p.starts_with("GitHub commit abc")));
        assert!(parts.iter().all(|p| p.chars().count() <= CHUNK_CHARS + 60));
    }

    #[test]
    fn a_change_is_the_lines_removed_and_added_in_order() {
        let old = "# Storage\nOrders are stored in MongoDB.\nInvoices join orders.\n";
        let new = "# Storage\nOrders are stored in PostgreSQL.\nInvoices join orders.\nRefunds are nightly.";
        assert_eq!(
            changed_lines(old, new),
            "- Orders are stored in MongoDB.\n+ Orders are stored in PostgreSQL.\n+ Refunds are nightly."
        );
        assert_eq!(
            changed_lines("a\n\nb", "a\nb  "),
            "no change to the text (title, labels or comments only)"
        );
        let many: String = (0..100).map(|i| format!("new line {i}\n")).collect();
        let shown = changed_lines("", &many);
        assert!(shown.contains("more changed line(s)"), "{shown}");
        assert!(shown.chars().count() <= MAX_CHANGE_CHARS + 60);
    }

    #[test]
    fn times_from_every_source_read_the_same_way() {
        let t = |s: &str| parse_time(s).map(format_time);
        assert_eq!(
            t("2026-03-02T10:00:00Z").as_deref(),
            Some("2026-03-02 10:00 UTC")
        );
        assert_eq!(
            t("2026-03-02T10:00:00.000+0000").as_deref(),
            Some("2026-03-02 10:00 UTC"),
            "Jira"
        );
        assert_eq!(
            t("1789723273.253499").as_deref(),
            Some("2026-09-18 09:21 UTC"),
            "Slack"
        );
        assert_eq!(t("soon"), None);
    }

    #[test]
    fn a_page_without_recorded_versions_still_says_who_changed_it() {
        let page = json!({"kind": "confluence_page", "title": "Plant", "body_text": "Line 2 runs nights.",
                          "version_number": 4, "version_author": "Ann", "version_created_at": "2026-05-01T08:00:00Z"});
        let e = entries(&page, Some("Line 2 runs days."));
        let history: Vec<&Entry> = e.iter().filter(|e| e.kind == EntryKind::History).collect();
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].history_key.as_deref(), Some("version:4"));
        assert!(history[0]
            .body
            .contains("version 4 by Ann on 2026-05-01 08:00 UTC"));
        assert!(history[0]
            .body
            .contains("- Line 2 runs days.\n+ Line 2 runs nights."));
    }

    /// an
    /// inline comment names its passage and state; a reply follows the
    /// comment it answers.
    #[test]
    fn a_comment_names_its_passage_and_its_replies_follow_it() {
        let comments = json!([
            {"id": "1", "author": "Ann", "created": "2026-09-17T10:00:00Z",
             "body_text": "Why not a larger pool?", "inline": true,
             "selection": "a larger pool", "resolution": "resolved"},
            {"id": "2", "author": "Bo", "body_text": "Ship Tuesday?"},
            {"id": "3", "author": "Cy", "body_text": "Decision: backoff.", "inline": true,
             "parent_id": "1"},
        ]);
        let text = comment_lines_of(comments.as_array().unwrap());
        assert_eq!(
            text,
            "\nInline comment by Ann on 2026-09-17 10:00 UTC, on the passage \"a larger pool\" (resolved): Why not a larger pool?\
             \n  Reply by Cy: Decision: backoff.\
             \nComment by Bo: Ship Tuesday?"
        );
    }

    /// a
    /// kept pull request carries its whole discussion with who and when.
    #[test]
    fn a_pull_request_is_indexed_with_its_discussion() {
        let pr = json!({"kind": "pull_request", "repo": "acme/api", "number": 12, "state": "closed",
            "title": "Retry with backoff", "author": "ann", "updated_at": "2026-09-20T10:00:00Z",
            "body": "Replaces the larger pool.",
            "comments": [{"author": "bo", "created_at": "2026-09-19T09:00:00Z", "body": "Why not both?"}],
            "reviews": [{"author": "cy", "submitted_at": "2026-09-19T11:00:00Z", "state": "CHANGES_REQUESTED",
                         "body": "Cap the backoff at 30 s."}],
            "review_comments": [{"author": "cy", "created_at": "2026-09-19T11:01:00Z", "path": "src/retry.rs",
                                 "line": 40, "body": "Jitter here."}]});
        let e = entries(&pr, None);
        let all: String = e
            .iter()
            .map(|e| e.body.clone())
            .collect::<Vec<_>>()
            .join("\n");
        for said in [
            "GitHub pull request #12 in acme/api (closed) by ann",
            "Replaces the larger pool.",
            "Comment by bo on 2026-09-19 09:00 UTC: Why not both?",
            "Review by cy on 2026-09-19 11:00 UTC (changes requested): Cap the backoff at 30 s.",
            "Review comment by cy on 2026-09-19 11:01 UTC on src/retry.rs line 40: Jitter here.",
        ] {
            assert!(all.contains(said), "{said} in {all}");
        }
    }

    #[test]
    fn only_letters_and_digits_reach_the_query_syntax() {
        assert_eq!(
            tsquery_of("PAY-9 status: 'Done' & (x) | !y").as_deref(),
            Some("pay | status | done")
        );
        assert_eq!(tsquery_of("a ! ' &"), None);
    }
}
