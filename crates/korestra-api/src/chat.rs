// SPDX-License-Identifier: Apache-2.0
//! Conversational Ask: a model composes a cited reply; deterministic code
//! decides what it may read and verifies what it says.
//!
//! One turn, in order:
//!
//! 1. **Re-authorize the past.** Every earlier assistant turn's citations are
//!    checked against what this caller may be told NOW. A turn citing a
//!    revoked claim, an out-of-scope revision or anything in a deleted project
//!    is withdrawn — replaced before the model sees it and reported so the page
//!    redacts it too.
//! 2. **Decide what may be read.** Deliverable claims through the same query
//!    as `/answers`, and excerpts of collected revisions filtered by the
//!    caller's source scope inside SQL. Credential-shaped lines are withheld
//!    before anything is offered.
//! 3. **Let the model compose, then verify.** Only ids supplied in this turn
//!    may be cited; citations are rebuilt from our own records.
//! 4. **Never pretend.** No model, a failed call or an unusable reply falls
//!    back to the extractive answer and says why.
//!
//! Nothing here writes to the ledger: a reply is not memory.

use std::collections::{BTreeMap, BTreeSet};

use axum::http::StatusCode;
use axum::Json;
use korestra_domain::{ProjectId, RequestContext};
use korestra_model::{AgentMessage, AgentRequest, AgentStep, ModelService, ToolCall};
use korestra_storage::answer::{content_terms, is_about_the_project, AnswerQuery, AnswerService};
use korestra_storage::policy::SourceScope;
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use uuid::Uuid;

use crate::caller::ApiError;
use crate::distill::{readable_item, revision_text, withhold_secret_lines};
use korestra_storage::chat::ChatStore;

mod actions;
mod compaction;
mod context;
mod files;
mod github;
mod google;
mod http;
pub mod images;
mod live_access;
mod live_tools;
mod mcp_web;
pub mod source_files;
mod tool_registry;

use compaction::truncate_to_tokens;
pub(crate) use compaction::{fit_messages, one_line, COMPACT_AT_PERCENT};
pub use http::*;
use http::{answers_for, is_summary, SUMMARY_WITHDRAWN};

/// Longest question accepted by default, and the bounds of
/// `KORESTRA_CHAT_MESSAGE_CHARS`. The
/// upper bound keeps a question under the 2 MiB JSON body limit.
const DEFAULT_MESSAGE_CHARS: usize = 100_000;
const MESSAGE_CHARS_BOUNDS: (usize, usize) = (1_000, 400_000);
/// Longest transcript accepted, and longest single turn in it (a reply may
/// be longer than a question).
const MAX_HISTORY: usize = 40;
const MIN_HISTORY_TEXT: usize = 200_000;
/// Earlier messages the model sees (the rest are still re-authorized), each
/// whole up to the message limit. The window moves in blocks of
/// `MODEL_HISTORY_STEP` messages, and history that would fill more than
/// `HISTORY_SHARE` % of the model's window is dropped in the same blocks: the
/// beginning of the prompt stays the same from turn to turn, so the
/// provider's prompt cache keeps answering for it.
const MODEL_HISTORY_MAX: usize = 40;
const MODEL_HISTORY_STEP: usize = 20;
const HISTORY_SHARE: usize = 75;

/// Where the history the model sees starts: the last `MODEL_HISTORY_MAX`
/// messages or a few more, the start always a multiple of the step.
fn history_start(len: usize) -> usize {
    len.saturating_sub(MODEL_HISTORY_MAX)
        .div_ceil(MODEL_HISTORY_STEP)
        * MODEL_HISTORY_STEP
}

/// Longest question accepted: `KORESTRA_CHAT_MESSAGE_CHARS`, else 100 000.
pub fn max_message_chars() -> usize {
    crate::settings::var("KORESTRA_CHAT_MESSAGE_CHARS")
        .and_then(|v| v.trim().replace(['_', ','], "").parse::<usize>().ok())
        .map(|n| n.clamp(MESSAGE_CHARS_BOUNDS.0, MESSAGE_CHARS_BOUNDS.1))
        .unwrap_or(DEFAULT_MESSAGE_CHARS)
}
/// Model calls per turn (the last one is told to answer): `KORESTRA_CHAT_MAX_CALLS`,
/// default 20, at most 150 like a custom
/// agent's. Then memory items per search, and the size bounds on what one tool
/// call may return.
const DEFAULT_MAX_MODEL_CALLS: usize = 20;
const MAX_MODEL_CALLS_BOUNDS: (usize, usize) = (1, 150);

fn max_model_calls() -> usize {
    crate::settings::var("KORESTRA_CHAT_MAX_CALLS")
        .and_then(|v| v.trim().parse::<usize>().ok())
        .map(|n| n.clamp(MAX_MODEL_CALLS_BOUNDS.0, MAX_MODEL_CALLS_BOUNDS.1))
        .unwrap_or(DEFAULT_MAX_MODEL_CALLS)
}
/// The project brief sent with every chat call (`KORESTRA_CHAT_BRIEF_TOKENS`).
const DEFAULT_CHAT_BRIEF_TOKENS: usize = 15_000;

/// How much of the project brief (description, links, memory document) is
/// sent with every chat call: the rest is found with search_memory.
pub(crate) fn chat_brief_tokens() -> usize {
    crate::settings::var("KORESTRA_CHAT_BRIEF_TOKENS")
        .and_then(|v| v.trim().parse::<usize>().ok())
        .filter(|n| *n >= 500)
        .unwrap_or(DEFAULT_CHAT_BRIEF_TOKENS)
}
const MEMORY_RESULTS: usize = 10;
const MAX_MEMORY_RESULTS: usize = 100;
const SOURCE_TEXT_CHARS: usize = 8_000;
/// What the model sees of one command's output.
const COMMAND_SHOWN_CHARS: usize = 16_000;
/// How long a chat's command waits for the person to allow it.
const APPROVAL_WAIT: std::time::Duration = std::time::Duration::from_secs(10 * 60);

/// How long a question waits for the person:
/// `KORESTRA_CHAT_QUESTION_WAIT_SECS`, default 30 minutes.
fn question_wait() -> std::time::Duration {
    let secs = korestra_domain::environment::var("KORESTRA_CHAT_QUESTION_WAIT_SECS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|s| *s > 0)
        .unwrap_or(30 * 60);
    std::time::Duration::from_secs(secs)
}

/// Questions one turn may ask.
const MAX_QUESTIONS_PER_TURN: usize = 3;

/// The question tool's line in the guide.
const ASK_QUESTION_TOOL: &str = concat!("- ask_question {\"question\": \"…\", \"options\": [{\"label\": \
\"a short choice\", \"description\": \"what it means (optional)\"}], \"multiple\": false}: ask the \
person when you cannot go on well without their choice — what they mean, which of several things, \
how to proceed. 2–6 options; ", korestra_domain::product!(), " adds \"Something else…\" where they type their own answer, so \
do not add one. The turn waits; you get {\"chose\": [labels], \"other\": \"their words\"} and go on \
in this turn, or {\"no_answer\": …} — then finish by asking in words. Never ask what a tool could \
find or what the question already says; at most 3 a turn.\n");
/// Conversations listed per `slack_list_conversations` call.
pub(crate) const SLACK_CONVERSATIONS_PAGE: usize = 200;
/// How every Slack read tool pages.
/// How the owner lets the project agent read their Slack group DMs — said
/// wherever one is refused, so an agent's feedback names the fix.
const SLACK_DMS_HINT: &str = concat!(
    "the owner can include their direct messages and group DMs \
(Sources → Where ",
    korestra_domain::product!(),
    " looks → the \"Slack DMs\" switch, or \
`korestra source slack-dms --project <project> --on`)"
);
/// Why a person's chat or a custom agent's run reads no Slack DM: the
/// project's Slack account and a bot never read a person's DMs for them.
fn slack_dms_private() -> &'static str {
    crate::texts::text(
        "chat.slack-dms-private",
        "Slack direct messages and group DMs are private: a chat never reads them with the \
         project's Slack account or a bot",
    )
}
/// The conversation list of an account of the person asking read beside a bot-read
/// project: no channel id matches it, so only their DMs are in reach.
const DMS_ONLY: &str = "(direct messages only)";
const SLACK_PAGING: &str = "Every Slack tool reads one page: when its reply has \"more\", \
call the same tool again with each entry of \"more\" as the arguments to read the next page; \
there is nothing further when \"more\" is absent. Read page after page when you need all of a \
conversation, thread, search or list.\n";
const FILE_TEXT_CHARS: usize = 12_000;
const MAX_LISTED_FILES: usize = 400;
/// What one search of the references may offer: entries fetched from the
/// index, excerpts shown, and their size. Unindexed revisions a search
/// indexes first (the worker indexes after every collection; this only
/// catches up).
const REFERENCE_CANDIDATES: usize = 50;
const REFERENCE_CATCH_UP: usize = 500;
const MAX_EXCERPTS: usize = 10;
const MAX_EXCERPTS_LIMIT: usize = 50;
const MAX_EXCERPTS_PER_REVISION: usize = 2;
const EXCERPT_CHARS: usize = 16_000;
/// A snippet shown under a source citation.
const SNIPPET_CHARS: usize = 320;

const WITHDRAWN: &str =
    "[An earlier answer was withdrawn here: evidence it cited is no longer available to you.]";

/// What an earlier assistant turn cited: `claim` (claim id) or `source`
/// (revision id). The same pair is stored with each reply.
pub use korestra_storage::chat::StoredCitation as CitedRef;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HistoryEntry {
    /// `user` | `assistant`
    pub role: String,
    pub text: String,
    #[serde(default)]
    pub citations: Vec<CitedRef>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ChatInput {
    pub message: String,
    /// The conversation so far, oldest first, as the page holds it.
    #[serde(default)]
    pub history: Vec<HistoryEntry>,
    /// Offer collected source excerpts (labelled unreviewed) as well as
    /// approved memory.
    #[serde(default = "default_true")]
    pub include_sources: bool,
    /// Offer pending claims, labelled pending.
    #[serde(default)]
    pub include_pending: bool,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ReplyCitation {
    /// The id the model cited (`C3`, `S1`); empty for extractive replies.
    pub ref_id: String,
    /// `claim` | `source` (collected) | `live` (read from the system now) |
    /// `web` (a web page read now)
    pub kind: String,
    pub claim_id: Option<Uuid>,
    pub revision_id: Option<Uuid>,
    /// The source a live citation was read through; what re-authorizes it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_id: Option<Uuid>,
    pub locator: String,
    /// Verbatim: the approved evidence quote, or lines of the source excerpt.
    pub quote: String,
    /// What kind of support this is, in words.
    pub label: String,
    /// Where the cited revision came from, in words, and a link to the
    /// original: filled when a reply is delivered, so stored replies get them
    /// too. Absent when the revision does not say.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_url: Option<String>,
    /// How fresh it is: a memory statement is
    /// `current`, `withdrawn` or `superseded` — read when the reply is
    /// delivered; a reference that is an item's past is `history`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    /// The date (YYYY-MM-DD) of the source revision it rests on, or of the
    /// update a history entry records.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_date: Option<String>,
}

/// Tool, title and link of each cited revision in this project.
pub(crate) async fn source_facts(
    pool: &PgPool,
    context: RequestContext,
    project: ProjectId,
    revisions: &[Uuid],
) -> Result<BTreeMap<Uuid, (String, Option<String>, Option<String>)>, sqlx::Error> {
    if revisions.is_empty() {
        return Ok(BTreeMap::new());
    }
    type Row = (Uuid, String, Option<String>, Option<String>, String);
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT r.id, s.provider,
                COALESCE(NULLIF(r.metadata->>'title', ''), NULLIF(r.metadata->>'source_label', '')),
                NULLIF(r.metadata->>'evidence_url', ''), r.item_ref
           FROM source_revisions r
           JOIN sources s ON s.tenant_id = r.tenant_id AND s.project_id = r.project_id
                         AND s.id = r.source_id
          WHERE r.tenant_id = $1 AND r.project_id = $2 AND r.id = ANY($3)",
    )
    .bind(context.tenant_id.as_uuid())
    .bind(project.as_uuid())
    .bind(revisions)
    .fetch_all(pool)
    .await?;
    let slack_urls: Vec<String> = if rows.iter().any(|r| r.1 == "slack") {
        sqlx::query_scalar(
            "SELECT url FROM project_links
              WHERE tenant_id = $1 AND project_id = $2 AND provider = 'slack'",
        )
        .bind(context.tenant_id.as_uuid())
        .bind(project.as_uuid())
        .fetch_all(pool)
        .await?
    } else {
        vec![]
    };
    let slack_workspace = slack_urls.iter().find_map(|u| slack_workspace_of(u));
    Ok(rows
        .into_iter()
        .map(|(id, provider, title, url, item_ref)| {
            let url = url
                .or_else(|| derived_url(&provider, &item_ref))
                .or_else(|| {
                    let native = item_ref.rsplit('\u{1f}').next()?;
                    (provider == "slack")
                        .then(|| {
                            live_url_on(
                                &format!("slack:{native}"),
                                None,
                                slack_workspace.as_deref(),
                            )
                        })
                        .flatten()
                });
            // Only web links are offered as links.
            let url = url.filter(|u| u.starts_with("https://") || u.starts_with("http://"));
            (id, (provider, title, url))
        })
        .collect())
}

/// How a Slack message is named to a person: its channel and when it was
/// written, not its id and timestamp (shared-mode e2e).
pub(crate) fn slack_title(label: &str, ts: &str) -> String {
    let id_like = label.len() >= 9
        && label.starts_with(['C', 'G', 'D'])
        && label
            .chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit());
    let when = slack_ts_time(ts)
        .and_then(|t| chrono::DateTime::parse_from_rfc3339(&t).ok())
        .map(|t| t.format("%Y-%m-%d %H:%M UTC").to_string())
        .unwrap_or_else(|| ts.to_string());
    if id_like {
        format!("Slack {label} · {when}")
    } else {
        format!("#{} · {when}", label.trim_start_matches('#'))
    }
}

/// Seconds since the epoch of a Slack `ts` (`1712345678.000200`); 0 when it
/// is not one.
fn slack_ts_secs(ts: &str) -> f64 {
    ts.trim().parse::<f64>().unwrap_or(0.0)
}

/// A Slack `ts` as an RFC 3339 time (UTC).
fn slack_ts_time(ts: &str) -> Option<String> {
    let secs = slack_ts_secs(ts);
    (secs > 0.0)
        .then(|| chrono::DateTime::from_timestamp(secs as i64, 0))
        .flatten()
        .map(|t| t.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
}

/// `changed_since` of `slack_read_channel`: a date (`2026-09-01`), a time
/// (RFC 3339) or a Slack `ts`, as seconds since the epoch. Empty is none.
fn parse_slack_since(text: &str) -> Result<Option<f64>, String> {
    let text = text.trim();
    if text.is_empty() {
        return Ok(None);
    }
    if let Ok(secs) = text.parse::<f64>() {
        return Ok(Some(secs));
    }
    if let Ok(t) = chrono::DateTime::parse_from_rfc3339(text) {
        return Ok(Some(t.timestamp() as f64));
    }
    if let Ok(d) = chrono::NaiveDate::parse_from_str(text, "%Y-%m-%d") {
        if let Some(t) = d.and_hms_opt(0, 0, 0) {
            return Ok(Some(t.and_utc().timestamp() as f64));
        }
    }
    Err(format!(
        "changed_since {text:?} is not a date (YYYY-MM-DD), an RFC 3339 time or a Slack ts"
    ))
}

/// How far before `changed_since` a channel is searched for messages edited
/// since: Slack has no feed of edits, so an edit is found by reading the
/// messages that were posted earlier (bounded here, and in pages).
const SLACK_EDIT_LOOKBACK_SECS: f64 = 30.0 * 86_400.0;
const SLACK_CHANGED_MAX_PAGES: usize = 10;

/// One page of a conversation read as the person; when Slack refuses it and
/// `fallback` (looking everywhere, a bot token also set), the bot's own
/// membership may still reach it (a private channel the person is not in).
/// The last value is whether the person's token did the read.
async fn slack_read_either(
    live: &dyn LiveSources,
    channel: &str,
    limit: usize,
    before: Option<&str>,
    since: Option<f64>,
    as_user: bool,
    fallback: bool,
) -> Result<(Vec<crate::live::LiveMessage>, Option<String>, bool), String> {
    let read = |as_user: bool| async move {
        match since {
            None => live.slack_history(channel, limit, before, as_user).await,
            Some(since) => slack_changed_messages(live, channel, before, since, as_user).await,
        }
    };
    match read(as_user).await {
        Ok((m, older)) => Ok((m, older, as_user)),
        Err(e) if as_user && fallback && live.available("slack") => match read(false).await {
            Ok((m, older)) => Ok((m, older, false)),
            Err(_) => Err(e),
        },
        Err(e) => Err(e),
    }
}

/// Messages of a conversation posted, edited, or (for a thread) replied to
/// since `since`, newest first, and where older ones continue when the bound
/// of pages was reached before the look-back ended.
async fn slack_changed_messages(
    live: &dyn LiveSources,
    channel: &str,
    before: Option<&str>,
    since: f64,
    as_user: bool,
) -> Result<(Vec<crate::live::LiveMessage>, Option<String>), String> {
    let floor = since - SLACK_EDIT_LOOKBACK_SECS;
    let mut cursor = before.map(String::from);
    let mut kept = Vec::new();
    for _ in 0..SLACK_CHANGED_MAX_PAGES {
        let (page, older) = live
            .slack_history(channel, 100, cursor.as_deref(), as_user)
            .await?;
        let mut below_floor = false;
        for m in page {
            if slack_ts_secs(&m.ts) < floor {
                below_floor = true;
                continue;
            }
            let later =
                |t: &Option<String>| t.as_deref().is_some_and(|t| slack_ts_secs(t) >= since);
            if slack_ts_secs(&m.ts) >= since || later(&m.edited_at) || later(&m.latest_reply) {
                kept.push(m);
            }
        }
        match older {
            Some(o) if !below_floor => cursor = Some(o),
            _ => return Ok((kept, None)),
        }
    }
    Ok((kept, cursor))
}

/// `https://<team>.slack.com` from any Slack link, when it names one.
fn slack_workspace_of(url: &str) -> Option<String> {
    let u = reqwest::Url::parse(url.trim()).ok()?;
    let host = u.host_str()?;
    (u.scheme() == "https" && host.ends_with(".slack.com") && host != "app.slack.com")
        .then(|| format!("https://{host}"))
}

/// A web link to what a live-read key names (`github:owner/repo:path`,
/// `github-commit:…`, `github-issue:…#12`, `confluence:<id>`, `jira:KEY-1`,
/// `slack:<channel>:<ts>`); `None` when it cannot be built. Confluence and
/// Jira need the site, Slack the workspace, when known (else Slack's own
/// redirect opens the message).
fn live_url_on(key: &str, site: Option<&str>, slack_workspace: Option<&str>) -> Option<String> {
    let (kind, rest) = key.split_once(':')?;
    match kind {
        "github" => {
            let (repo, path) = rest.split_once(':')?;
            Some(format!("https://github.com/{repo}/blob/HEAD/{path}"))
        }
        "github-commit" => {
            let (repo, sha) = rest.split_once(':')?;
            Some(format!("https://github.com/{repo}/commit/{sha}"))
        }
        "github-issue" => {
            let (repo, number) = rest.split_once('#')?;
            Some(format!("https://github.com/{repo}/issues/{number}"))
        }
        // Read whole by the GitHub tools:
        // a finding links to what it rests on.
        "github-pull" => {
            let (repo, number) = rest.split_once('#')?;
            Some(format!("https://github.com/{repo}/pull/{number}"))
        }
        "github-release" => {
            let (repo, tag) = rest.split_once(':')?;
            Some(format!(
                "https://github.com/{repo}/releases/tag/{}",
                korestra_connector_http::encode_path_segment(tag)
            ))
        }
        "github-run" => {
            let (repo, id) = rest.split_once(':')?;
            Some(format!("https://github.com/{repo}/actions/runs/{id}"))
        }
        "github-compare" => {
            let (repo, range) = rest.split_once(':')?;
            Some(format!("https://github.com/{repo}/compare/{range}"))
        }
        "github-repo" => Some(format!("https://github.com/{rest}")),
        "jira-board" => derived_url_on(site?, "jira-board", rest),
        "confluence" => derived_url_on(site?, "confluence", rest.rsplit(':').next()?),
        "jira" => derived_url_on(site?, "jira", rest),
        "google_drive" => Some(format!("https://drive.google.com/open?id={rest}")),
        "google_chat" => {
            let (space, _) = rest.split_once(':')?;
            Some(format!("https://chat.google.com/room/{space}"))
        }
        "slack" => {
            let (channel, ts) = rest.split_once(':')?;
            let p = ts.replace('.', "");
            Some(match slack_workspace {
                Some(w) => format!("{w}/archives/{channel}/p{p}"),
                None => format!("https://slack.com/app_redirect?channel={channel}&message_ts={ts}"),
            })
        }
        _ => None,
    }
}

/// A link for items whose connector recorded none: a Confluence page or a
/// Jira issue on the configured Atlassian site.
fn derived_url(provider: &str, item_ref: &str) -> Option<String> {
    derived_url_on(
        &crate::connections::atlassian_site_hint()?,
        provider,
        item_ref,
    )
}

fn derived_url_on(site: &str, provider: &str, item_ref: &str) -> Option<String> {
    let native = item_ref.rsplit('\u{1f}').next()?.trim();
    let site = site.trim().trim_end_matches('/');
    if site.is_empty() {
        return None;
    }
    let site = if site.starts_with("http") {
        site.to_string()
    } else {
        format!("https://{site}")
    };
    match provider {
        "jira-board" if !native.is_empty() && native.chars().all(|c| c.is_ascii_digit()) => {
            Some(format!("{site}/secure/RapidBoard.jspa?rapidView={native}"))
        }
        "confluence" if !native.is_empty() && native.chars().all(|c| c.is_ascii_digit()) => {
            Some(format!("{site}/wiki/pages/viewpage.action?pageId={native}"))
        }
        "jira" if native.contains('-') && !native.contains(' ') => {
            Some(format!("{site}/browse/{native}"))
        }
        _ => None,
    }
}

/// Name every citation of a reply that points at a collected revision.
async fn describe_citations(
    pool: &PgPool,
    context: RequestContext,
    project: ProjectId,
    reply: &mut ChatResponse,
) -> Result<(), sqlx::Error> {
    let ids: Vec<Uuid> = reply
        .sections
        .iter()
        .flat_map(|s| s.citations.iter().filter_map(|c| c.revision_id))
        .collect();
    let facts = source_facts(pool, context, project, &ids).await?;
    for c in reply
        .sections
        .iter_mut()
        .flat_map(|s| s.citations.iter_mut())
    {
        if let Some((provider, title, url)) = c.revision_id.and_then(|r| facts.get(&r)) {
            c.source_provider = Some(provider.clone());
            c.source_title = title.clone();
            c.source_url = url.clone();
        }
    }
    Ok(())
}

/// The same, for replies stored before these fields existed (JSON).
async fn describe_stored(
    pool: &PgPool,
    context: RequestContext,
    project: ProjectId,
    replies: &mut [&mut serde_json::Value],
) -> Result<(), sqlx::Error> {
    let cites = |r: &serde_json::Value| -> Vec<Uuid> {
        r["sections"]
            .as_array()
            .into_iter()
            .flatten()
            .flat_map(|s| s["citations"].as_array().cloned().unwrap_or_default())
            .filter_map(|c| {
                c["revision_id"]
                    .as_str()
                    .and_then(|v| Uuid::parse_str(v).ok())
            })
            .collect()
    };
    let ids: Vec<Uuid> = replies.iter().flat_map(|r| cites(r)).collect();
    let facts = source_facts(pool, context, project, &ids).await?;
    // How fresh each citation is, read now.
    let dates: BTreeMap<Uuid, chrono::DateTime<chrono::Utc>> = if ids.is_empty() {
        BTreeMap::new()
    } else {
        sqlx::query_as::<_, (Uuid, chrono::DateTime<chrono::Utc>)>(
            "SELECT id, COALESCE(event_timestamp, observed_timestamp) FROM source_revisions
              WHERE tenant_id = $1 AND project_id = $2 AND id = ANY($3)",
        )
        .bind(context.tenant_id.as_uuid())
        .bind(project.as_uuid())
        .bind(&ids)
        .fetch_all(pool)
        .await?
        .into_iter()
        .collect()
    };
    let claims: Vec<Uuid> = replies
        .iter()
        .flat_map(|r| {
            r["sections"]
                .as_array()
                .into_iter()
                .flatten()
                .flat_map(|s| s["citations"].as_array().cloned().unwrap_or_default())
                .filter(|c| c["kind"] == "claim")
                .filter_map(|c| c["claim_id"].as_str().and_then(|v| Uuid::parse_str(v).ok()))
                .collect::<Vec<_>>()
        })
        .collect();
    let states: BTreeMap<Uuid, String> = if claims.is_empty() {
        BTreeMap::new()
    } else {
        sqlx::query_as::<_, (Uuid, String, String)>(
            "SELECT DISTINCT ON (claim_id) claim_id, review_status, lifecycle FROM claim_history
              WHERE tenant_id = $1 AND project_id = $2 AND claim_id = ANY($3)
              ORDER BY claim_id, claim_version DESC",
        )
        .bind(context.tenant_id.as_uuid())
        .bind(project.as_uuid())
        .bind(&claims)
        .fetch_all(pool)
        .await?
        .into_iter()
        .map(|(id, review, lifecycle)| {
            let state = match (review.as_str(), lifecycle.as_str()) {
                ("approved", "current") => "current",
                ("pending", _) => "pending review",
                (_, "superseded") => "superseded",
                _ => "withdrawn",
            };
            (id, state.to_string())
        })
        .collect()
    };
    for r in replies.iter_mut() {
        let Some(sections) = r.get_mut("sections").and_then(|v| v.as_array_mut()) else {
            continue;
        };
        for s in sections {
            let Some(citations) = s.get_mut("citations").and_then(|v| v.as_array_mut()) else {
                continue;
            };
            for c in citations {
                let Some(rev) = c["revision_id"]
                    .as_str()
                    .and_then(|v| Uuid::parse_str(v).ok())
                else {
                    continue;
                };
                if c["status"] != "history" {
                    if let Some(at) = dates.get(&rev) {
                        c["source_date"] = serde_json::json!(at.format("%Y-%m-%d").to_string());
                    }
                }
                if let Some(state) = c["claim_id"]
                    .as_str()
                    .and_then(|v| Uuid::parse_str(v).ok())
                    .and_then(|id| states.get(&id))
                {
                    c["status"] = serde_json::json!(state);
                }
                if let Some((provider, title, url)) = facts.get(&rev) {
                    c["source_provider"] = serde_json::json!(provider);
                    if let Some(t) = title {
                        c["source_title"] = serde_json::json!(t);
                    }
                    if let Some(u) = url {
                        c["source_url"] = serde_json::json!(u);
                    }
                }
            }
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Serialize)]
pub struct ReplySection {
    pub text: String,
    pub citations: Vec<ReplyCitation>,
}

/// How full the model's context is: what a call sent of what the model can
/// read (its window less room for the answer), and the share at which the
/// conversation is compacted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextUse {
    pub used_tokens: usize,
    pub window_tokens: usize,
    pub percent: u32,
    pub compact_at: u32,
}

impl ContextUse {
    pub fn of(used_tokens: usize, window_tokens: usize, compact_at: usize) -> Self {
        Self {
            used_tokens,
            window_tokens,
            percent: (used_tokens * 100 / window_tokens.max(1)).min(999) as u32,
            compact_at: compact_at as u32,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ChatResponse {
    /// `model` (composed and verified), `extractive` (approved memory only)
    /// or `none` (nothing to answer from).
    pub mode: String,
    pub model: Option<String>,
    /// The model's name for people (the provider's, else the id made
    /// readable).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_label: Option<String>,
    /// How full the model's context was on the turn's last call.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context: Option<ContextUse>,
    pub abstained: bool,
    pub sections: Vec<ReplySection>,
    pub uncertainty: Vec<String>,
    pub followup_questions: Vec<String>,
    /// Plain statements about how this reply was produced.
    pub notes: Vec<String>,
    /// Indices into the supplied history of assistant turns withdrawn.
    pub withdrawn_turns: Vec<usize>,
    /// How much the tools surfaced: memory items; source excerpts + files.
    pub read_claims: usize,
    pub read_sources: usize,
    /// The tools the agent used, in order. Never carries result text.
    #[serde(default)]
    pub steps: Vec<ToolStep>,
    /// The reasoning effort the model was asked for, when one was set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    /// Changes this reply proposes; each waits for the person's Apply.
    #[serde(default)]
    pub actions: Vec<crate::chat_actions::ChatAction>,
    /// The tokens this reply used and what they cost;
    /// absent when no model was called.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<crate::model_usage::Spend>,
    /// The input tokens Korestra estimated for its calls of this turn — what it
    /// fitted the prompts to — beside the provider's own count in `usage`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub estimated_input_tokens: Option<usize>,
    /// What the model wrote while it reasoned, as its provider gave it —
    /// for the chat's Thinking panel; never evidence, never cited.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking: Option<String>,
    /// Files this reply wrote for the person to download;
    /// only their descriptions travel in the reply.
    #[serde(default)]
    pub files: Vec<ChatFile>,
    /// Images this reply shows:
    /// each drawn from one of its saved files or the chat's
    /// attachment.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<images::ReplyImage>,
    /// What its files and shown images hold, until the session's turn saves
    /// them: id, name, type, bytes.
    #[serde(skip)]
    pub file_contents: Vec<FileContent>,
    /// What this turn read, for the turns after it (V35; never sent).
    #[serde(skip)]
    pub transcript: Option<serde_json::Value>,
    /// The questions this turn asked the person, with their answers.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub questions: Vec<AskedQuestion>,
}

/// A question the turn asked, and what the person answered (`None`: nobody,
/// in time).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AskedQuestion {
    #[serde(flatten)]
    pub question: crate::turn_feed::Question,
    pub answer: Option<crate::turn_feed::QuestionAnswer>,
}

/// A file the chat wrote, as the reply describes it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ChatFile {
    pub id: Uuid,
    pub name: String,
    pub media_type: String,
    pub size: usize,
}

/// Files one reply may write, and the most one may hold.
pub const MAX_CHAT_FILES: usize = 5;
pub const MAX_CHAT_FILE_CHARS: usize = 1_048_576;

/// The tool by which the chat writes a file.
const CHAT_FILE_TOOL: &str = "\
- create_file {\"name\": \"report.md\", \"content\": \"the text\", \"append\": false}: write a TEXT file (Markdown, CSV, JSON, code, \
plain text…) the person can download under your reply. Use it when they ask for a file, document, export or script \
(at most 5 files a reply, 1 MiB each). A long file goes in parts, each at most about 4 000 words: the first part, then \
the same name with \"append\": true for each next part — one reply too long to finish is cut off and lost; the same name \
with \"append\": false replaces the whole file. Then say in \
your answer what the file holds. It only creates a download: nothing outside this chat changes. A file named *.svg is an image (a diagram or a chart you draw as SVG): the result gives its image_id — show it in your answer with ![caption](<image_id>).
";

/// What the model is told when its reply could not be read — most often cut
/// off at the output limit while writing a long file in one call.
const UNREADABLE_NOTICE: &str = "NOTICE: your last reply could not be read ({why}). It was most likely cut off \
for being too long. Reply again, shorter: a long file goes in parts — create_file with its first part, then \
create_file {\"name\": the same name, \"content\": the next part, \"append\": true} for each further part, \
each at most about 4 000 words. Otherwise call the tools, or write the answer in Markdown.";
/// Unreadable replies a turn explains before it gives up.
const MAX_UNREADABLE: usize = 2;

/// A file's id, name, type and bytes, waiting to be saved with its reply.
pub type FileContent = (Uuid, String, String, Vec<u8>);

fn split_files(files: Vec<(ChatFile, String)>) -> (Vec<ChatFile>, Vec<FileContent>) {
    files
        .into_iter()
        .map(|(f, text)| {
            let content = (
                f.id,
                f.name.clone(),
                f.media_type.clone(),
                text.into_bytes(),
            );
            (f, content)
        })
        .unzip()
}

/// A file name a person can save: no path, no control characters, bounded,
/// with an extension.
pub fn safe_file_name(name: &str) -> String {
    let base = name.rsplit(['/', '\\']).next().unwrap_or("");
    let cleaned: String = base
        .chars()
        .filter(|c| !c.is_control() && !matches!(c, '<' | '>' | ':' | '"' | '|' | '?' | '*'))
        .collect();
    let cleaned = cleaned.trim().trim_matches('.').to_string();
    let cleaned: String = cleaned.chars().take(120).collect();
    if cleaned.is_empty() {
        return "file.txt".into();
    }
    if cleaned.contains('.') {
        cleaned
    } else {
        format!("{cleaned}.txt")
    }
}

/// A command's output as its step shows it: stdout, then stderr when it
/// printed any. `shown` already names secrets and withholds
/// credential-shaped lines.
fn command_output_shown(shown: &crate::commands::CommandOutput) -> String {
    let (out, err) = (shown.stdout.trim_end(), shown.stderr.trim_end());
    match (out.is_empty(), err.is_empty()) {
        (_, true) => out.to_string(),
        (true, false) => format!("--- stderr ---\n{err}"),
        (false, false) => format!("{out}\n--- stderr ---\n{err}"),
    }
}

/// The content type a file is served with: a short allow-list by extension,
/// never HTML. An SVG is an image the reply may show:
/// served as an
/// attachment under a CSP that runs nothing, and drawn by the page as an
/// `<img>`.
pub fn media_type_for(name: &str) -> &'static str {
    match name
        .rsplit('.')
        .next()
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("md") | Some("markdown") => "text/markdown; charset=utf-8",
        Some("csv") => "text/csv; charset=utf-8",
        Some("json") => "application/json",
        Some("svg") => "image/svg+xml",
        _ => "text/plain; charset=utf-8",
    }
}

/// Reasoning kept with one reply, at most.
pub const MAX_THINKING_CHARS: usize = 20_000;

/// `POST /chat` body: the turn, plus an optional model and effort picked in
/// the chat screen.
#[derive(Debug, Clone, Deserialize)]
pub struct ChatRequest {
    #[serde(flatten)]
    pub input: ChatInput,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub effort: Option<String>,
    /// Refused: files live in a saved chat.
    #[serde(default)]
    pub attachments: Vec<Uuid>,
}

/// Run `f` as `context`'s person: in shared mode with the model the
/// installed settings give their turn.
/// Local
/// mode: as is.
pub async fn as_person<F: std::future::Future>(
    pool: &PgPool,
    context: RequestContext,
    f: F,
) -> F::Output {
    let mine = crate::settings::with_user(
        pool,
        *context.tenant_id.as_uuid(),
        *context.principal_id.as_uuid(),
    )
    .await;
    crate::settings::maybe_scoped(mine, f).await
}

/// The model for one message, or a 422 saying why the pick was refused.
pub async fn pick_chat_model(
    model: Option<&str>,
    effort: Option<&str>,
) -> Result<Option<(ModelService, String, Option<String>)>, ApiError> {
    match crate::llm::chat_model(model, effort).await {
        Ok(Some((service, settings))) => Ok(Some((
            service,
            settings.model.clone(),
            settings.effort.map(|e| e.as_str().to_string()),
        ))),
        Ok(None) => Ok(None),
        Err(e) => {
            let code = match e {
                crate::llm::ChatModelError::Required { code, .. } => code,
                crate::llm::ChatModelError::NotOffered(_) => "model_not_offered",
                crate::llm::ChatModelError::BadEffort(_) => "invalid_effort",
                crate::llm::ChatModelError::Config(_) => "model_misconfigured",
            };
            Err((
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(serde_json::json!({"error": code, "detail": e.to_string()})),
            ))
        }
    }
}

/// What a pending turn reports as it works.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TurnEvent {
    /// What the turn is doing now ("Asking qwen3.7-flash…", "Thinking…").
    Status { text: String },
    /// A tool step starting: what is being looked up.
    ToolStart { tool: String, detail: String },
    /// That step finished, and how much came back.
    ToolDone { step: ToolStep },
    /// A piece of the answer's text, in order.
    Text { delta: String },
    /// A piece of what the model is thinking, in order.
    Thinking { delta: String },
    /// Text shown so far does not count (a retried call, or tool calls).
    Reset,
    /// A command or MCP tool call waits for the person to allow it.
    Approval {
        id: Uuid,
        command: String,
        place: String,
        /// What the project's chat allow-list check found.
        check: String,
        /// Set when this approval is for an MCP server tool call.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mcp: Option<crate::turn_feed::McpApproval>,
    },
    /// The person answered it (or nobody did in time).
    Approved { id: Uuid, run: bool },
    /// A question waits for the person.
    Question(crate::turn_feed::Question),
    /// They answered it (`None`: nobody did in time).
    Answered {
        id: Uuid,
        answer: Option<crate::turn_feed::QuestionAnswer>,
    },
    /// How full the model's context is, at each model call.
    Context(ContextUse),
    /// Tokens and cost used so far in this turn, after each model call.
    Usage(crate::model_usage::Spend),
}

/// Turns a model's stream into events: text is shown only once it is clearly
/// an answer — a reply that opens like a tool call (`{`, `<`, a code fence)
/// is held back.
fn answer_stream(
    events: tokio::sync::mpsc::UnboundedSender<TurnEvent>,
) -> korestra_model::StreamSink {
    #[derive(Default)]
    struct State {
        raw: String,
        visible: Option<bool>,
        shown: usize,
        thinking: bool,
    }
    let state = std::sync::Mutex::new(State::default());
    std::sync::Arc::new(move |e: korestra_model::StreamEvent| {
        let mut s = state.lock().unwrap_or_else(|e| e.into_inner());
        match e {
            korestra_model::StreamEvent::Thinking => {
                if !s.thinking {
                    s.thinking = true;
                    let _ = events.send(TurnEvent::Status {
                        text: "Thinking…".into(),
                    });
                }
            }
            korestra_model::StreamEvent::Reasoning(delta) => {
                if !s.thinking {
                    s.thinking = true;
                    let _ = events.send(TurnEvent::Status {
                        text: "Thinking…".into(),
                    });
                }
                let _ = events.send(TurnEvent::Thinking { delta });
            }
            korestra_model::StreamEvent::WebSearch => {
                let _ = events.send(TurnEvent::Status {
                    text: "Searching the web…".into(),
                });
            }
            korestra_model::StreamEvent::Reset => {
                if s.shown > 0 {
                    let _ = events.send(TurnEvent::Reset);
                }
                *s = State::default();
            }
            korestra_model::StreamEvent::Text(delta) => {
                s.raw.push_str(&delta);
                if s.visible.is_none() {
                    let t = s.raw.trim_start();
                    if t.is_empty() {
                        return;
                    }
                    s.visible =
                        Some(!(t.starts_with('{') || t.starts_with('<') || t.starts_with("```")));
                    if s.visible == Some(true) {
                        let _ = events.send(TurnEvent::Status {
                            text: "Writing the answer…".into(),
                        });
                    }
                }
                if s.visible == Some(true) {
                    let start = if s.shown == 0 {
                        s.raw.len() - s.raw.trim_start().len()
                    } else {
                        s.shown
                    };
                    let new = s.raw[start..].to_string();
                    s.shown = s.raw.len();
                    if !new.is_empty() {
                        let _ = events.send(TurnEvent::Text { delta: new });
                    }
                }
            }
        }
    })
}

/// One tool call as a person sees it: what was looked up and how much came
/// back — never the content itself.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ToolStep {
    pub tool: String,
    pub detail: String,
    pub outcome: String,
    /// A command's step: the command whole and what it printed, opened from
    /// the step list.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<StepCommand>,
    /// Source images this step gave the model, none of them screened for
    /// secrets.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub images_unscreened: Option<usize>,
}

/// What a `run_command` step shows when opened: the command as run, where,
/// how it ended and its output as the run kept it — secrets by name only,
/// credential-shaped lines withheld.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct StepCommand {
    pub command: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    pub place: String,
    pub status: String,
    #[serde(default)]
    pub output: String,
}

pub use crate::live::{LiveConnectors, LiveSources};

/// A source a turn reads beyond the project's links, which another program
/// adds to it ([`add_turn_sources`]): what is read there is cited under it.
#[derive(Debug, Clone)]
pub struct TurnSource {
    pub id: Uuid,
    pub provider: String,
    pub name: String,
    /// Slack read with a person's token.
    pub slack_user: bool,
}

/// What another program adds to a turn: given the database, the tenant, the
/// project and the connectors the project has on, the sources the turn reads
/// beyond its links.
pub type TurnSources =
    for<'a> fn(
        &'a PgPool,
        Uuid,
        Uuid,
        &'a BTreeSet<String>,
    ) -> futures_util::future::BoxFuture<'a, Result<Vec<TurnSource>, sqlx::Error>>;

static TURN_SOURCES: std::sync::RwLock<Option<TurnSources>> = std::sync::RwLock::new(None);

/// Name what another program adds to each turn.
pub fn add_turn_sources(more: TurnSources) {
    if let Ok(mut t) = TURN_SOURCES.write() {
        *t = Some(more);
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ChatError {
    #[error("database: {0}")]
    Db(#[from] sqlx::Error),
    #[error("answer: {0}")]
    Answer(#[from] korestra_storage::answer::AnswerError),
    #[error("policy: {0}")]
    Policy(#[from] korestra_storage::policy::PolicyError),
    #[error("no such chat session")]
    NotFound,
    #[error("this session is already waiting for a reply")]
    TurnInProgress,
    /// A file named with a question is not one of the caller's unsent files.
    #[error("an attached file was not found, or was already sent")]
    AttachmentNotFound,
    /// Nothing was said since the last compaction (or at all).
    #[error("there is nothing to compact yet")]
    NothingToCompact,
    /// Compaction is written by the chat model; none is configured.
    #[error("compacting needs a configured chat model")]
    CompactionNeedsModel,
    /// A custom agent's run cannot take a turn: a variable has no value, or
    /// its seal does not open.
    #[error("{0}")]
    AgentNotReady(String),
    /// A check made before model work refused it
    /// ([`crate::hardening::before_work`]).
    #[error("{why}")]
    Held { code: &'static str, why: String },
}

/// Term weights for one search: every word of the query counts, and a query
/// about the project itself is matched on the project's name too.
fn query_weights(query: &str, project_name: &str) -> BTreeMap<String, usize> {
    let mut w = BTreeMap::new();
    let terms = content_terms(query);
    if is_about_the_project(query, &terms) {
        for t in content_terms(project_name) {
            w.insert(t, 2);
        }
    }
    for t in terms {
        w.insert(t, 2);
    }
    w
}

fn score(text: &str, weights: &BTreeMap<String, usize>) -> usize {
    let hay = content_terms(text);
    weights
        .iter()
        .filter(|(t, _)| hay.contains(*t))
        .map(|(_, w)| *w)
        .sum()
}

/// `text` cut to at most `max` characters.
pub fn truncate_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        text.to_string()
    } else {
        let mut t: String = text.chars().take(max).collect();
        t.push('…');
        t
    }
}

fn claim_label(review_status: &str, support_label: &str) -> String {
    let kind = if review_status == "pending" {
        "pending review"
    } else {
        "approved memory"
    };
    let detail = support_label
        .trim_start_matches("supported")
        .trim_start_matches("pending")
        .trim_start_matches("; ");
    if detail.is_empty() {
        kind.to_string()
    } else {
        format!("{kind}; {detail}")
    }
}

fn claim_citation(ref_id: &str, s: &korestra_storage::answer::AnswerSentence) -> ReplyCitation {
    let c = &s.citations[0];
    ReplyCitation {
        ref_id: ref_id.to_string(),
        kind: "claim".into(),
        claim_id: Some(*c.claim_id.as_uuid()),
        revision_id: (!c.revision_id.is_nil()).then_some(c.revision_id),
        source_id: None,
        locator: readable_item(&c.locator),
        quote: c.quote.clone(),
        label: claim_label(&c.review_status, &s.support_label),
        ..Default::default()
    }
}

/// Verbatim lines of an excerpt that match the conversation, for display.
fn snippet(excerpt: &str, weights: &BTreeMap<String, usize>) -> String {
    let matching: Vec<&str> = excerpt
        .lines()
        .skip(1)
        .filter(|l| score(l, weights) > 0 && !l.contains("[line withheld"))
        .collect();
    let body = if matching.is_empty() {
        excerpt.lines().skip(1).collect::<Vec<_>>().join(" ")
    } else {
        matching.join(" … ")
    };
    truncate_chars(body.trim(), SNIPPET_CHARS)
}

/// Indices of assistant turns whose citations are no longer deliverable.
async fn withdrawn_turns(
    pool: &PgPool,
    answers: &AnswerService,
    context: RequestContext,
    project: ProjectId,
    scope: Option<&SourceScope>,
    history: &[HistoryEntry],
) -> Result<Vec<usize>, ChatError> {
    let cited = |kind: &str| -> Vec<Uuid> {
        history
            .iter()
            .filter(|h| h.role == "assistant")
            .flat_map(|h| h.citations.iter())
            .filter(|c| c.kind == kind)
            .map(|c| c.id)
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect()
    };
    let claims = cited("claim");
    // A file citation rests on the repository-map revision of that path.
    let mut revisions = cited("source");
    revisions.extend(cited("code"));
    let live_sources = cited("live");
    // A web page is public content with no source to re-authorize: it is
    // delivered while the project is.
    let ok_web = !(cited("web").is_empty() && cited("mcp").is_empty())
        && !answers
            .delivery_suppressed(context.tenant_id, project)
            .await?;
    // A file someone attached: still in the chat.
    let ok_files = ChatStore::new(pool.clone())
        .attachments_present(context, project, &cited("file"))
        .await?;
    let ok_claims = answers
        .deliverable_claims(&context, project, &claims)
        .await?;
    let ok_live: BTreeSet<Uuid> = if live_sources.is_empty()
        || answers
            .delivery_suppressed(context.tenant_id, project)
            .await?
    {
        BTreeSet::new()
    } else {
        let mut tx = pool.begin().await?;
        korestra_storage::policy::apply_scope(&mut tx, scope).await?;
        let ids: Vec<Uuid> = sqlx::query_scalar(
            "SELECT s.id FROM sources s
              WHERE s.tenant_id = $1 AND s.project_id = $2 AND s.id = ANY ($3)
                AND (NOT korestra_scope_enforced() OR s.id = ANY (korestra_source_scope()))",
        )
        .bind(context.tenant_id.as_uuid())
        .bind(project.as_uuid())
        .bind(&live_sources)
        .fetch_all(&mut *tx)
        .await?;
        ids.into_iter().collect()
    };
    let ok_revisions: BTreeSet<Uuid> = if revisions.is_empty()
        || answers
            .delivery_suppressed(context.tenant_id, project)
            .await?
    {
        BTreeSet::new()
    } else {
        let mut tx = pool.begin().await?;
        korestra_storage::policy::apply_scope(&mut tx, scope).await?;
        let ids: Vec<Uuid> = sqlx::query_scalar(
            "SELECT r.id FROM source_revisions r
              WHERE r.tenant_id = $1 AND r.project_id = $2 AND r.id = ANY ($3)
                AND (NOT korestra_scope_enforced() OR r.source_id = ANY (korestra_source_scope()))",
        )
        .bind(context.tenant_id.as_uuid())
        .bind(project.as_uuid())
        .bind(&revisions)
        .fetch_all(&mut *tx)
        .await?;
        ids.into_iter().collect()
    };
    Ok(history
        .iter()
        .enumerate()
        .filter(|(_, h)| h.role == "assistant")
        .filter(|(_, h)| {
            h.citations.iter().any(|c| match c.kind.as_str() {
                "claim" => !ok_claims.contains(&c.id),
                "source" | "code" => !ok_revisions.contains(&c.id),
                "live" => !ok_live.contains(&c.id),
                // An MCP server's answer too: no project source to recheck.
                "web" | "mcp" => !ok_web,
                "file" => !ok_files.contains(&c.id),
                // A kind we did not issue cannot be vouched for.
                _ => true,
            })
        })
        .map(|(i, _)| i)
        .collect())
}

/// The extractive answer, as a chat reply: approved memory only.
async fn extractive(
    answers: &AnswerService,
    context: RequestContext,
    project: ProjectId,
    input: &ChatInput,
) -> Result<(bool, Vec<ReplySection>), ChatError> {
    let mut q = AnswerQuery::new(context, project, &input.message);
    q.include_pending = input.include_pending;
    let answer = answers.answer(&q).await?;
    if answer.abstained {
        let reason = answer
            .abstention_reason
            .unwrap_or_else(|| "no supported evidence".into());
        return Ok((
            true,
            vec![ReplySection {
                text: format!("No answer from approved memory: {reason}."),
                citations: vec![],
            }],
        ));
    }
    Ok((
        false,
        answer
            .sentences
            .iter()
            .map(|s| ReplySection {
                text: s.text.clone(),
                citations: vec![claim_citation("", s)],
            })
            .collect(),
    ))
}

/// Everything one turn needs besides the question.
pub struct Turn<'a> {
    pub pool: &'a PgPool,
    pub evidence: &'a korestra_storage::EvidenceStore,
    pub model: Option<(&'a ModelService, &'a str)>,
    /// The project's systems, read live; `None` offers no live tools.
    pub live: Option<&'a dyn LiveSources>,
    pub context: RequestContext,
    pub project: ProjectId,
    pub scope: Option<SourceScope>,
    /// What the turn is doing, as it happens (status, tool steps, answer
    /// text), for a page following it live.
    pub events: Option<tokio::sync::mpsc::UnboundedSender<TurnEvent>>,
    /// Live tools may read beyond the project's links — anything the owner's
    /// own tokens reach.
    /// Direct messages and secret-bearing paths stay out.
    pub wide: bool,
    /// Web pages, read with `web_fetch`; `None` offers no
    /// such tool.
    pub web: Option<&'a crate::web_fetch::WebFetcher>,
    /// The model may use its provider's built-in web search.
    pub web_search: bool,
    /// Tools of the MCP servers the owner connected;
    /// `None` offers none.
    pub mcp: Option<&'a crate::mcp_servers::Toolbox>,
    /// The files of the chat and how to give them to the model;
    /// `None`: none.
    pub files: Option<&'a crate::chat_attachments::TurnFiles>,
    /// What each earlier turn read, by its place in the history.
    /// Empty: none.
    pub transcripts: &'a [Option<serde_json::Value>],
    /// The chat this turn belongs to, when it may give the owner feedback.
    pub feedback_chat: Option<Uuid>,
    /// The custom agent this turn is a run of, and where its commands go;
    /// `None` for a plain chat.
    pub agent: Option<&'a crate::custom_agents::AgentTurn>,
    /// A plain chat's commands: the project's variables and where they may
    /// run; `None`: no `run_command`.
    pub commands: Option<&'a crate::custom_agents::ChatCommands>,
    /// Where the person allows or refuses a chat's command; without it, a
    /// chat runs none.
    pub approvals: Option<std::sync::Arc<crate::turn_feed::Feed>>,
    /// A schedule. It cannot run a command or a write-capable MCP tool.
    pub unattended: bool,
    /// What the turn's model reads besides text — images, recordings,
    /// videos, scans. The files, images and videos a read finds go to it
    /// whatever started the turn.
    pub media: crate::chat_attachments::Takes,
    /// What the conversation's earlier replies are rechecked against when
    /// that is not `scope`: a chat others may ask in (`chat_scope`).
    pub history_scope: Option<SourceScope>,
    /// The pending assistant message's `seq`, when this turn persists progress
    /// and per-call model usage as it runs.
    pub reply_seq: Option<i32>,
}

/// One conversational turn: an agent loop.
///
/// The model sees the tool list, the conversation and the question — nothing
/// retrieved in advance. It either answers or asks for tools; our code runs
/// each tool under the caller's authority and hands back bounded, withheld
/// data; after at most `KORESTRA_CHAT_MAX_CALLS` calls the model must answer. The
/// answer may cite only ids the tools handed out this turn.
pub async fn chat_turn(turn: Turn<'_>, input: &ChatInput) -> Result<ChatResponse, ChatError> {
    let (pool, context, project) = (turn.pool, turn.context, turn.project);
    // What Korestra wrote before its own words were fingerprinted is, once.
    crate::own_words::spawn_backfill(
        pool.clone(),
        turn.evidence.clone(),
        *context.tenant_id.as_uuid(),
        *project.as_uuid(),
    );
    let model = turn.model;
    let start = model.map(|(m, _)| m.usage());
    let mut reply = compose_turn(turn, input).await?;
    if let (Some((m, name)), Some(start)) = (model, start) {
        let spend = crate::model_usage::Spend::of(m, name, &start);
        if spend.usage.calls > 0 {
            reply.usage = Some(spend);
        }
    }
    describe_citations(pool, context, project, &mut reply).await?;
    Ok(reply)
}

async fn compose_turn(turn: Turn<'_>, input: &ChatInput) -> Result<ChatResponse, ChatError> {
    // The project's excluded places are taken out of every live read, at the
    // connector layer.
    let excludes = crate::excludes::Excludes::load(
        turn.pool,
        *turn.context.tenant_id.as_uuid(),
        *turn.project.as_uuid(),
    )
    .await?;
    let guarded = turn
        .live
        .filter(|_| !excludes.is_empty())
        .map(|l| crate::excludes::Excluding::new(l, excludes.clone()));
    let mut turn = turn;
    if let Some(g) = guarded.as_ref() {
        turn.live = Some(g as &dyn LiveSources);
    }
    let answers = answers_for(turn.pool, turn.scope.as_ref());
    let history_scope = turn.history_scope.as_ref().or(turn.scope.as_ref());
    let mut reply = ChatResponse {
        mode: "none".into(),
        model: None,
        model_label: None,
        context: None,
        abstained: true,
        sections: vec![],
        uncertainty: vec![],
        followup_questions: vec![],
        notes: vec![],
        withdrawn_turns: withdrawn_turns(
            turn.pool,
            &answers_for(turn.pool, history_scope),
            turn.context,
            turn.project,
            history_scope,
            &input.history,
        )
        .await?,
        estimated_input_tokens: None,
        read_claims: 0,
        read_sources: 0,
        steps: vec![],
        effort: None,
        actions: vec![],
        usage: None,
        thinking: None,
        files: vec![],
        images: vec![],
        file_contents: vec![],
        transcript: None,
        questions: vec![],
    };
    if answers
        .delivery_suppressed(turn.context.tenant_id, turn.project)
        .await?
    {
        reply.sections.push(ReplySection {
            text: "This project is deleted; its memory is no longer delivered.".into(),
            citations: vec![],
        });
        return Ok(reply);
    }

    let Some((model, model_name)) = turn.model else {
        let (abstained, sections) = extractive(&answers, turn.context, turn.project, input).await?;
        reply.mode = "extractive".into();
        reply.abstained = abstained;
        reply.sections = sections;
        reply.notes.push(no_model_note(
            turn.scope.is_some() || !crate::settings::from_environment(),
        ));
        return Ok(reply);
    };

    let project_name: String =
        sqlx::query_scalar("SELECT name FROM projects WHERE tenant_id = $1 AND id = $2")
            .bind(turn.context.tenant_id.as_uuid())
            .bind(turn.project.as_uuid())
            .fetch_optional(turn.pool)
            .await?
            .unwrap_or_default();
    let mut agent = Agent {
        turn: &turn,
        input,
        answers,
        project_name,
        cite: BTreeMap::new(),
        claims: BTreeMap::new(),
        excerpts: BTreeMap::new(),
        live_ids: BTreeMap::new(),
        live_keys: BTreeMap::new(),
        trees: BTreeMap::new(),
        slack_users: None,
        slack_kinds: BTreeMap::new(),
        slack_labels: BTreeMap::new(),
        // The DMs of the person asking and group DMs, with their Slack account
        // only.
        slack_dms: crate::settings::slack_is_own(),
        dms_switch: false,
        sources: vec![],
        connectors_on: BTreeSet::new(),
        steps: vec![],
        scopes: Default::default(),
        records: BTreeMap::new(),
        looked: vec![],
        proposer: Some(crate::chat_actions::Proposer::default()),
        feedback_given: 0,
        questions: vec![],
        off: crate::tool_switches::off(turn.pool, *turn.context.tenant_id.as_uuid()).await,
        files: vec![],
        web_pages: BTreeMap::new(),
        web_media: BTreeMap::new(),
        web_scope: None,
        slack_workspace: None,
        file_ids: BTreeMap::new(),
        pending_parts: vec![],
        step_command: None,
        excludes,
        found_images: vec![],
        reads_now: vec![],
        images: BTreeMap::new(),
        images_given: 0,
        images_unscreened: 0,
        image_bytes: 0,
        source_files: BTreeMap::new(),
        source_reads: BTreeMap::new(),
        mcp_always_allow: BTreeMap::new(),
    };
    agent.sources = agent.scoped_sources().await?;
    agent.connectors_on = agent.enabled_connectors().await?;
    agent.add_turn_sources().await?;
    agent.slack_workspace = agent.slack_workspace_now().await;
    agent.scopes = crate::link_scope::LinkScopes::load(
        turn.pool,
        *turn.context.tenant_id.as_uuid(),
        *turn.project.as_uuid(),
    )
    .await?;
    // The turn starts from what the project is and what is already known:
    // its description, its links and the memory document — sent with every
    // call, so only its beginning (`KORESTRA_CHAT_BRIEF_TOKENS`, at most a quarter
    // of what the model can read); search_memory finds the rest.
    // What the gateway's rules take in front of every call, measured from
    // the prompt itself.
    let base_rules_tokens = model.agent_rules_tokens(if turn.agent.is_some() {
        korestra_model::AgentPrompt::Custom
    } else {
        korestra_model::AgentPrompt::Chat
    });
    // A custom agent is focused on its own instructions and calls search_memory
    // when it needs project memory, so do not preload the full memory document,
    // review-due items or chat-answering feedback on every call.
    let (brief, learned) = if turn.agent.is_some() {
        (agent.project_summary().await?, String::new())
    } else {
        let mut brief = agent
            .project_brief(
                (model
                    .input_budget_tokens()
                    .saturating_sub(base_rules_tokens)
                    / 4)
                .min(chat_brief_tokens()),
            )
            .await?;
        let due = crate::freshness::due_lines(
            turn.pool,
            *turn.context.tenant_id.as_uuid(),
            *turn.project.as_uuid(),
        )
        .await;
        if !due.is_empty() {
            const MAX_DUE_LINES: usize = 20;
            let mut due_text = String::from("\n\nREVIEW DUE:\n");
            due_text.push_str(
                &due.iter()
                    .take(MAX_DUE_LINES)
                    .cloned()
                    .collect::<Vec<_>>()
                    .join("\n"),
            );
            if due.len() > MAX_DUE_LINES {
                due_text.push_str(&format!("\n(+{} more overdue)", due.len() - MAX_DUE_LINES));
            }
            brief.push_str(&truncate_to_tokens(&due_text, 1_000));
        }
        // What the project learned about answering its questions.
        let learned = crate::agent_feedback::answering_brief(
            turn.pool,
            *turn.context.tenant_id.as_uuid(),
            *turn.project.as_uuid(),
        )
        .await;
        (brief, learned)
    };
    // Every file of the chat is an `L` item.
    agent.register_files();
    let guide = agent.tool_guide();
    // The tools go in the provider's own field where it takes them;
    // they take their room in every call either way, and stay static across
    // calls so provider prompt caches are never invalidated.
    let tools = agent.tool_set(&guide);
    let rules_tokens = base_rules_tokens + tools.estimated_tokens();
    let mcp_defs_tokens: usize = tools
        .defs
        .iter()
        .filter(|d| {
            d.name.starts_with("mcp__")
                || matches!(d.name.as_str(), "mcp_search_tools" | "mcp_call_tool")
        })
        .map(|d| korestra_model::estimate_tokens(&serde_json::to_string(d).unwrap_or_default()))
        .sum();
    // What every call of this turn starts with, for the log.
    let mcp_connected: Vec<String> = turn
        .mcp
        .map(|tb| {
            tb.servers
                .iter()
                .map(|(n, l)| {
                    let on = l
                        .tools
                        .iter()
                        .filter(|t| !agent.is_off(&format!("mcp__{n}__{}", t.name)))
                        .count();
                    format!("{n}({on}/{})", l.tools.len())
                })
                .collect()
        })
        .unwrap_or_default();
    let mcp_unavailable: Vec<String> = turn
        .mcp
        .map(|tb| {
            tb.unavailable
                .iter()
                .map(|(n, e)| format!("{n}: {}", truncate_chars(e, 120)))
                .collect()
        })
        .unwrap_or_default();
    eprintln!(
        "chat: project {} on {model_name}: every call starts with ~{} rules, ~{} native tools \
         ({} defs, ~{} MCP{}, deferred={}{}{}), ~{} brief, ~{} learned",
        &turn.project.as_uuid().to_string()[..8],
        base_rules_tokens,
        tools.native_tokens(),
        tools.defs.len(),
        mcp_defs_tokens,
        if agent.mcp_deferred() {
            format!(" across {} total", agent.mcp_enabled_count())
        } else {
            String::new()
        },
        agent.mcp_deferred(),
        if mcp_connected.is_empty() {
            String::new()
        } else {
            format!(", servers=[{}]", mcp_connected.join(", "))
        },
        if mcp_unavailable.is_empty() {
            String::new()
        } else {
            format!(", unavailable=[{}]", mcp_unavailable.join("; "))
        },
        korestra_model::estimate_tokens(&brief),
        korestra_model::estimate_tokens(&learned),
    );
    // A custom agent's run: its instructions from the project admin, its
    // variables by name, where its commands run.
    let agent_brief = turn
        .agent
        .map(|a| a.spec.brief(&a.place))
        .unwrap_or_default();
    let mut messages = vec![AgentMessage {
        parts: Vec::new(),
        role: "system".into(),
        content: format!("{agent_brief}{brief}{learned}"),
    }];
    // A compaction's summary is always sent; the window moves over what
    // follows it.
    let summary_at = input.history.first().filter(|h| is_summary(h)).map(|_| 0);
    let base = usize::from(summary_at.is_some());
    let mut start = base + history_start(input.history.len() - base);
    // What earlier turns read comes back in place, citable again.
    let mut earlier = agent
        .earlier_turns(
            &input.history,
            turn.transcripts,
            start,
            &reply.withdrawn_turns,
        )
        .await?;
    // More history than fits comfortably: drop it in whole blocks, so the
    // next turns begin the same way again.
    let room = model.input_budget_tokens().saturating_sub(rules_tokens) * HISTORY_SHARE / 100;
    let size = |from: usize, earlier: &BTreeMap<usize, context::Earlier>| -> usize {
        (from..input.history.len())
            .map(|i| match earlier.get(&i) {
                Some(e) => e.tokens(),
                None => korestra_model::estimate_tokens(&input.history[i].text) + 4,
            })
            .sum()
    };
    while start + MODEL_HISTORY_STEP < input.history.len() && size(start, &earlier) > room {
        start += MODEL_HISTORY_STEP;
    }
    earlier.retain(|i, _| *i >= start);
    for at in summary_at.into_iter().chain(start..input.history.len()) {
        let h = &input.history[at];
        let kept = earlier.remove(&at);
        // A question comes back exactly as it was sent (with its files' text).
        let asked = earlier.get(&(at + 1)).and_then(|e| e.question.clone());
        let content = if reply.withdrawn_turns.contains(&at) {
            if is_summary(h) {
                SUMMARY_WITHDRAWN.into()
            } else {
                WITHDRAWN.into()
            }
        } else if let Some(asked) = asked.filter(|_| h.role != "assistant") {
            asked
        } else if let Some(kept) = kept {
            messages.extend(kept.messages);
            withhold_secret_lines(&truncate_chars(&kept.answer, max_message_chars())).0
        } else {
            let mut text = withhold_secret_lines(&truncate_chars(&h.text, max_message_chars())).0;
            if h.role != "assistant" {
                text.push_str(&agent.earlier_files_note(at));
            }
            text
        };
        messages.push(AgentMessage {
            parts: Vec::new(),
            // A summary is context the conversation continues from, not
            // something the model said.
            role: if h.role == "assistant" && !is_summary(h) {
                "assistant".into()
            } else {
                "user".into()
            },
            content,
        });
    }
    let (attached, parts) = agent.question_files(&mut reply.notes).await;
    messages.push(AgentMessage {
        parts,
        role: "user".into(),
        content: format!("{}{attached}", input.message),
    });
    let question_at = messages.len() - 1;
    let mut media_dropped = false;
    // What the model can read this turn: its window, minus the answer
    // reserve and the agent rules the gateway puts in front.
    let mut budget = model.input_budget_tokens().saturating_sub(rules_tokens);
    let mut shortened_noted = false;
    let policy_epoch = turn
        .scope
        .as_ref()
        .map(|s| s.policy_epoch.to_string())
        .unwrap_or_else(|| "local".into());

    let mut why_not = String::from("the model kept asking for tools");
    let mut unreadable = 0;
    // A custom agent works through more steps than a chat question.
    let max_calls = turn
        .agent
        .map_or_else(max_model_calls, |a| a.spec.max_calls.max(1));
    let turn_start = model.usage();
    for call in 0..max_calls {
        let last = call + 1 == max_calls;
        if last && call > 0 {
            messages.push(AgentMessage {
                parts: Vec::new(),
                role: "user".into(),
                content: "NOTICE: the tool budget for this question is used up. Answer now \
                          with what the tools returned, in Markdown with ids in brackets."
                    .into(),
            });
        }
        if let Some(tx) = &turn.events {
            let _ = tx.send(TurnEvent::Status {
                text: if call == 0 {
                    format!("Asking {}…", crate::llm::display_name(model_name))
                } else {
                    format!(
                        "Asking {} with what the tools found…",
                        crate::llm::display_name(model_name)
                    )
                },
            });
        }
        // The model's real window may be smaller than assumed (the default
        // is 256k when nothing says, 1M on Bedrock): on "too long", send half
        // and ask again.
        let mut shrinks = 0;
        let mut prev_fitted: Option<Vec<AgentMessage>> = None;
        let mut last_too_long: Option<korestra_model::GatewayError> = None;
        // One credential-shaped line in a tool result or a reply would make
        // the gateway refuse every later call of this turn.
        crate::distill::withhold_secrets_in_messages(&mut messages);
        let call_start = model.usage();
        let outcome = loop {
            let (fitted, shortened) =
                fit_messages(&messages, question_at, budget * COMPACT_AT_PERCENT / 100);
            if shrinks > 0 && prev_fitted.as_ref() == Some(&fitted) {
                break Err(last_too_long.unwrap_or(korestra_model::GatewayError::ContextTooLong {
                    estimated: fitted.iter().map(|m| m.estimated_tokens() + 4).sum(),
                    budget,
                    detail: "the prompt could not be shortened further to fit the model's context window".into(),
                }));
            }
            prev_fitted = Some(fitted.clone());
            if shortened && !shortened_noted {
                shortened_noted = true;
                reply.notes.push(format!(
                    "Earlier parts of this conversation were compacted to fit {}'s context \
                     window (at {COMPACT_AT_PERCENT}% of about {budget} tokens).",
                    crate::llm::display_name(model_name)
                ));
            }
            let sent: usize = fitted.iter().map(|m| m.estimated_tokens() + 4).sum();
            // What this call sends in all: the rules in front, then the messages.
            reply.estimated_input_tokens =
                Some(reply.estimated_input_tokens.unwrap_or(0) + sent + rules_tokens);
            // How full the context is, for the person.
            let context_use = ContextUse::of(
                sent + rules_tokens,
                model.input_budget_tokens(),
                COMPACT_AT_PERCENT,
            );
            reply.context = Some(context_use);
            if let Some(tx) = &turn.events {
                let _ = tx.send(TurnEvent::Context(context_use));
            }
            let (head, tail) = fitted.split_at(question_at.min(fitted.len()));
            eprintln!(
                "chat: call {} to {model_name}: ~{sent} tokens (~{} system, ~{} earlier \
                 messages, ~{} this question and its reads)",
                call + 1,
                head.first().map_or(0, |m| m.estimated_tokens()),
                head.iter()
                    .skip(1)
                    .map(|m| m.estimated_tokens() + 4)
                    .sum::<usize>(),
                tail.iter().map(|m| m.estimated_tokens() + 4).sum::<usize>(),
            );
            // On the final step of a multi-step turn, withhold tool definitions so
            // the model writes an answer instead of spending the last call on a tool.
            let step_tools = if last && max_calls > 1 {
                korestra_model::ToolSet::default()
            } else {
                tools.clone()
            };
            let request = AgentRequest {
                context: turn.context,
                purpose: if turn.agent.is_some() {
                    "custom-agent".into()
                } else {
                    "chat-agent".into()
                },
                messages: fitted,
                // An image the turn holds may be shown.
                allowed_ids: agent
                    .cite
                    .keys()
                    .chain(agent.images.keys())
                    .cloned()
                    .collect(),
                policy_epoch: policy_epoch.clone(),
                budget: korestra_model::Budget {
                    max_total_cost_micros: 10_000_000,
                },
                web_search: agent.web_search_on(),
                tools: step_tools,
            };
            let result = match (&turn.events, turn.agent.is_some()) {
                (events, true) => {
                    model
                        .run_custom_agent_step(
                            &request,
                            events.as_ref().map(|tx| answer_stream(tx.clone())),
                        )
                        .await
                }
                (Some(tx), false) => {
                    model
                        .run_agent_step_streaming(&request, answer_stream(tx.clone()))
                        .await
                }
                (None, false) => model.run_agent_step(&request).await,
            };
            match result {
                Err(e @ korestra_model::GatewayError::ContextTooLong { .. })
                    if shrinks < 4 && budget > 1_000 =>
                {
                    last_too_long = Some(e);
                    shrinks += 1;
                    budget = (sent / 2).min(budget / 2).max(1_000);
                }
                // A model that will not take a file is asked again without
                // it, once, and not sent that kind again in this process.
                Err(e)
                    if !media_dropped
                        && messages.iter().any(|m| !m.parts.is_empty())
                        && crate::chat_attachments::is_media_refusal(&e.to_string()) =>
                {
                    media_dropped = true;
                    let mut kinds: Vec<&'static str> = Vec::new();
                    for m in messages.iter_mut() {
                        for p in std::mem::take(&mut m.parts) {
                            crate::chat_attachments::remember_refusal(model_name, p.kind);
                            if !kinds.contains(&p.kind.as_str()) {
                                kinds.push(p.kind.as_str());
                            }
                            m.content.push_str(&format!(
                                "\n[{} could not be given to you: this model did not take it.]",
                                p.name
                            ));
                        }
                    }
                    reply.notes.push(format!(
                        "{model_name} did not take the {} sent with this message; it was asked \
                         again without {}.",
                        kinds.join(" and "),
                        if kinds.len() == 1 { "it" } else { "them" }
                    ));
                }
                other => break other,
            }
        };
        // Update context from the provider's real input token count when reported,
        // and persist / broadcast spend after every model call (from the 1st response).
        let call_usage = model.usage().since(&call_start);
        if call_usage.input > 0 {
            let actual = ContextUse::of(
                call_usage.input as usize,
                model.input_budget_tokens(),
                COMPACT_AT_PERCENT,
            );
            reply.context = Some(actual);
            if let Some(tx) = &turn.events {
                let _ = tx.send(TurnEvent::Context(actual));
            }
        }
        let spend = crate::model_usage::Spend::of(model, model_name, &turn_start);
        if spend.usage.calls > 0 {
            if let (Some(session), Some(seq)) = (turn.feedback_chat, turn.reply_seq) {
                let _ = crate::model_usage::record_chat_reply(
                    turn.pool,
                    *turn.context.tenant_id.as_uuid(),
                    *turn.project.as_uuid(),
                    session,
                    seq,
                    &spend,
                )
                .await;
            }
            if let Some(tx) = &turn.events {
                let _ = tx.send(TurnEvent::Usage(spend));
            }
        }
        let step = match outcome {
            Ok(step) => step,
            // Explained, and asked again (bounded): a cut-off reply is not
            // the end of the turn.
            Err(korestra_model::GatewayError::MalformedOutput(why))
                if unreadable < MAX_UNREADABLE && !last =>
            {
                unreadable += 1;
                why_not = format!("unreadable model output: {why}");
                messages.push(AgentMessage {
                    parts: Vec::new(),
                    role: "user".into(),
                    content: UNREADABLE_NOTICE.replace("{why}", &truncate_chars(&why, 300)),
                });
                continue;
            }
            Err(e) => {
                why_not = e.to_string();
                break;
            }
        };
        match step.step {
            AgentStep::Answer { output, removed } if !output.sections.is_empty() => {
                reply.mode = "model".into();
                reply.model = Some(model_name.to_string());
                reply.model_label = Some(crate::llm::display_name(model_name));
                reply.abstained = output.abstained;
                reply.sections = output
                    .sections
                    .into_iter()
                    .map(|s| ReplySection {
                        citations: s
                            .citation_ids
                            .iter()
                            .filter_map(|id| agent.cite.get(id).cloned())
                            .collect(),
                        text: s.text,
                    })
                    .collect();
                reply.uncertainty = output.uncertainty;
                reply.followup_questions = output.followup_questions;
                reply.notes.extend(removed);
                reply.read_claims = agent.claims.len();
                reply.read_sources = agent.excerpts.len() + agent.live_ids.len();
                reply.transcript = Some(agent.transcript(&messages, question_at, &reply.sections));
                // Images the reply shows: listed, and a source image's bytes
                // saved with it.
                let (shown, save) = agent.shown_images(&reply.sections);
                reply.images = shown;
                reply.steps = agent.steps;
                reply.questions = agent.questions;
                reply.actions = agent.proposer.map(|p| p.actions).unwrap_or_default();
                (reply.files, reply.file_contents) = split_files(agent.files);
                // What the model wrote, less what it was given, is Korestra's own
                // words wherever it is pasted.
                record_own_words(&turn, &messages, &guide, &reply).await;
                reply.file_contents.extend(save);
                return Ok(reply);
            }
            AgentStep::Answer { .. } => {
                why_not = "the reply had no verifiable sentences".into();
                break;
            }
            AgentStep::Tools(_) if last => break,
            AgentStep::Tools(calls) => {
                if let Some(tx) = &turn.events {
                    // Anything shown while the model wrote was not an answer.
                    let _ = tx.send(TurnEvent::Reset);
                }
                messages.push(AgentMessage {
                    parts: Vec::new(),
                    role: "assistant".into(),
                    content: step.raw,
                });
                if calls.is_empty() {
                    // Nothing to call.
                    messages.push(AgentMessage {
                        parts: Vec::new(),
                        role: "user".into(),
                        content: "NOTICE: your reply listed no tool calls. Answer now from what \
                                  you have read."
                            .into(),
                    });
                    continue;
                }
                let mut results = Vec::new();
                for call in &calls {
                    results.push(agent.run(call).await?);
                }
                messages.push(AgentMessage {
                    // A file a tool asked to show (`read_attachment`).
                    parts: std::mem::take(&mut agent.pending_parts),
                    role: "user".into(),
                    content: format!(
                        "TOOL_RESULTS_DATA: {}",
                        serde_json::to_string(&results).unwrap_or_default()
                    ),
                });
            }
        }
    }

    // A model the provider does not offer is a setting to fix, not an outage.
    let missing = if why_not.contains("(404)") {
        crate::llm::chat_model_missing(model_name).await
    } else {
        None
    };
    // Written to the log: the
    // project, the model and why — never the question.
    tracing::warn!(
        project = %turn.project,
        model = %model_name,
        custom_agent = turn.agent.is_some(),
        "chat: the model could not compose a reply: {}",
        missing.as_deref().unwrap_or(&why_not)
    );
    if turn.agent.is_some() {
        // A custom agent's step does not fall back to memory: memory lines
        // matched to a task are not its answer. What the run
        // did is in its transcript; "continue" picks it up.
        reply.mode = "none".into();
        reply.abstained = true;
        reply.sections = vec![ReplySection {
            text: format!(
                "The model could not finish this step: {}. What this run has done so far is \
                 kept — send \"continue\" to pick up from there.",
                missing.as_deref().unwrap_or(&why_not)
            ),
            citations: vec![],
        }];
    } else {
        let (abstained, sections) =
            extractive(&agent.answers, turn.context, turn.project, input).await?;
        reply.mode = "extractive".into();
        reply.abstained = abstained;
        reply.sections = sections;
        reply.notes.push(match &missing {
            Some(why) => {
                format!("The model could not compose a reply: {why}. This is approved memory only.")
            }
            None => format!(
                "The model could not compose a reply ({why_not}); this is approved memory only."
            ),
        });
    }
    // What was read before the model failed still counts for the next turn.
    reply.transcript = Some(agent.transcript(&messages, question_at, &reply.sections));
    reply.steps = agent.steps;
    reply.questions = agent.questions;
    reply.actions = agent.proposer.map(|p| p.actions).unwrap_or_default();
    (reply.files, reply.file_contents) = split_files(agent.files);
    Ok(reply)
}

/// Record what a turn's model composed — its reply and the text files it
/// wrote — less everything it was given.
async fn record_own_words(
    turn: &Turn<'_>,
    messages: &[AgentMessage],
    guide: &str,
    reply: &ChatResponse,
) {
    let mut given: Vec<String> = messages
        .iter()
        .filter(|m| m.role != "assistant")
        .map(|m| crate::own_words::given_text(&m.content))
        .collect();
    // The tool descriptions were given too, outside the messages.
    given.push(guide.to_string());
    let files: Vec<(&str, &str)> = reply
        .file_contents
        .iter()
        .filter_map(|(_, name, _, bytes)| Some((name.as_str(), std::str::from_utf8(bytes).ok()?)))
        .collect();
    crate::own_words::record_turn(
        turn.pool,
        *turn.context.tenant_id.as_uuid(),
        *turn.project.as_uuid(),
        crate::own_words::TurnWriting {
            session: turn.feedback_chat,
            agent: turn.agent.is_some(),
            sections: reply.sections.iter().map(|s| s.text.as_str()).collect(),
            files,
            given: given.iter().map(String::as_str).collect(),
        },
    )
    .await;
}

/// The tools of one turn and what they have handed out so far. Shared with
/// the project agent (`project_agent.rs`), which adds its write tools.
pub(crate) struct Agent<'t, 'a> {
    turn: &'t Turn<'a>,
    input: &'t ChatInput,
    answers: AnswerService,
    pub(crate) project_name: String,
    /// Every citable id handed out this turn, and how it will be cited.
    cite: BTreeMap<String, ReplyCitation>,
    /// claim id → `M…`
    claims: BTreeMap<Uuid, String>,
    /// `S…` → (revision, locator, provider); keyed for `read_source`.
    pub(crate) excerpts: BTreeMap<String, (Uuid, String, String)>,
    /// what was read live → `L…` (`stable_live_id`)
    live_ids: BTreeMap<String, String>,
    /// `L…` → what it names, so two items never share one in a turn or run.
    live_keys: BTreeMap<String, String>,
    /// repository → its listing now, fetched once per turn.
    trees: BTreeMap<String, crate::live::GithubTree>,
    /// Slack user id → display name, fetched once per turn.
    slack_users: Option<BTreeMap<String, String>>,
    /// Conversation id → its kind (`channel` | `private` | `im` | `mpim`),
    /// decided once per turn.
    slack_kinds: BTreeMap<String, String>,
    /// Channel names read once per turn: items read by id are named by them.
    slack_labels: BTreeMap<String, String>,
    /// Slack direct messages and group DMs may be read: the project agent
    /// (in shared mode when the project turned them on), and a person's chat
    /// or custom agent's run only with a Slack account of that person —
    /// never the project's.
    slack_dms: bool,
    /// The project agent: a DM it may not read is one the project has not
    /// turned on (said with how), never one private to a person's turn.
    dms_switch: bool,
    /// The project's sources this caller may read, with what each is
    /// configured to collect — the only things a live tool may touch.
    sources: Vec<ProjectSource>,
    /// The connectors the project turned on.
    connectors_on: BTreeSet<String>,
    pub(crate) steps: Vec<ToolStep>,
    /// What each link points at:
    /// inside the links, a folder is its subtree, a path its files, an issue
    /// itself and its children, a message its thread.
    pub(crate) scopes: crate::link_scope::LinkScopes,
    /// Every item read live, as it would be recorded: what the project agent
    /// stores when it keeps one as a reference.
    pub(crate) records: BTreeMap<String, LiveRecord>,
    /// Places a listing or search looked at, beside the items read: a Jira
    /// query run (`jira_jql`), a board (`jira_board`), what is under a
    /// Confluence page or folder (`confluence_tree`), a Drive folder
    /// (`drive_folder`), a Chat space (`gchat_space`).
    pub(crate) looked: Vec<(&'static str, String)>,
    /// Chat only: the tools that propose changes, and what they proposed.
    proposer: Option<crate::chat_actions::Proposer>,
    /// Feedback this chat turn gave the owner.
    feedback_given: usize,
    /// Questions this turn asked the person.
    questions: Vec<AskedQuestion>,
    /// Tools the owner turned off: never offered, refused when called.
    pub(crate) off: BTreeSet<String>,
    /// Files the chat wrote this turn, with their text.
    files: Vec<(ChatFile, String)>,
    /// Web pages read this turn, by the URL asked for.
    web_pages: BTreeMap<String, crate::web_fetch::WebPage>,
    /// URLs that are a file with no text (a picture, a recording, a video, a
    /// scan), for a model that takes it.
    web_media: BTreeMap<String, crate::web_fetch::WebMedia>,
    /// The URLs `web_fetch` may read, and pages under them; `None`, any.
    /// The project agent in "only the links" mode gets the owner's own.
    pub(crate) web_scope: Option<Vec<reqwest::Url>>,
    /// `https://<team>.slack.com`, from the project's Slack links: what a
    /// live Slack message's link is built on.
    slack_workspace: Option<String>,
    /// `L…` → the chat file it names.
    file_ids: BTreeMap<String, Uuid>,
    /// Files a tool asked to show the model: sent with the tool results.
    pending_parts: Vec<korestra_model::MediaPart>,
    /// The command the running `run_command` call is about, for its step.
    step_command: Option<StepCommand>,
    /// Places the project excludes: what was kept from them is not searched.
    excludes: crate::excludes::Excludes,
    /// Images the running read noted, given to the model once it is done.
    found_images: Vec<images::FoundImage>,
    /// What the running call showed the model, judged for Korestra's own words
    /// once it is done.
    reads_now: Vec<crate::own_words::Read>,
    /// Images this turn holds, by `L` id.
    images: BTreeMap<String, images::TurnImage>,
    /// Source images given to the model this turn, and their bytes.
    images_given: usize,
    /// Of them, given unscreened (all are: pixels are never screened).
    images_unscreened: usize,
    image_bytes: usize,
    /// Files attached in sources that reads listed, by `L` id, and those
    /// read.
    source_files: BTreeMap<String, source_files::SourceFile>,
    source_reads: source_files::SourceReads,
    /// MCP server always-allow grants approved during this turn.
    mcp_always_allow: BTreeMap<String, crate::mcp_servers::AlwaysAllow>,
}

/// One item read live, ready to be stored as a reference.
#[derive(Debug, Clone)]
pub(crate) struct LiveRecord {
    pub provider: String,
    pub source: Uuid,
    /// Stable identity of the item (`confluence:78`, `github:acme/api:README.md`).
    pub key: String,
    /// Changes when the item changes (page version, commit, updated time).
    pub version: String,
    pub title: String,
    pub record: serde_json::Value,
    /// The whole text the read showed the model, before it was cut into
    /// parts: quotes are checked against it as well as against the record.
    pub shown: String,
}

/// What to tell the model when it reads an item it read before: only that it
/// changed when its version AND the text it reads both differ. A commit that
/// left a file alone, or a full read of what was only listed before (a
/// commit's message, then the commit), is not a change — the agent was told
/// "this item changed" for commits it had only seen in a list.
fn changed_note(before: &LiveRecord, now: &LiveRecord) -> Option<String> {
    if before.version == now.version || before.shown.trim() == now.shown.trim() {
        return None;
    }
    // A listing shows part of an item; reading it whole adds to it.
    if !before.shown.trim().is_empty() && now.shown.contains(before.shown.trim()) {
        return None;
    }
    Some(format!(
        "this item changed since you read it earlier (version {} → {}): what you see \
         now is current, and keeping or quoting it uses this version",
        short_version(&before.version),
        short_version(&now.version)
    ))
}

/// A source of the project, in the caller's scope, and the containers its
/// configuration names (repositories, space keys, project keys, channels).
struct ProjectSource {
    id: Uuid,
    provider: String,
    name: String,
    containers: Vec<String>,
    /// Slack read with a user token.
    slack_user: bool,
    /// DMs and group DMs, which only a personal-token source can include.
    include_dms: bool,
    /// The person's login reads here beyond the links; what it reads is
    /// theirs alone.
    own: bool,
}

/// Whether a personal-token source reaches a Slack conversation: a DM or
/// group DM when the owner included them, any other conversation when it is
/// one of the source's (an empty list is everything the token sees).
///
/// Looking everywhere (`wide`, local mode), the person's token reaches all of
/// it — every channel, DM and group DM Slack itself lets that token read.
fn slack_in_reach(only: &[String], include_dms: bool, wide: bool, id: &str, kind: &str) -> bool {
    if wide {
        return true;
    }
    if matches!(kind, "im" | "mpim") {
        include_dms
    } else {
        only.is_empty() || only.iter().any(|c| c.eq_ignore_ascii_case(id))
    }
}

/// What a source is configured to collect. A Slack direct message is never a
/// container of a bot-token source, even when configured: only the owner's
/// own token with `include_dms` may read DMs.
fn containers(provider: &str, config: &serde_json::Value) -> Vec<String> {
    let (_, dms) = crate::factory::slack_auth(config);
    let key = match provider {
        "github" => "repos",
        "confluence" => "space_keys",
        "jira" => "project_keys",
        "slack" => "channels",
        "google_drive" => "items",
        "google_chat" => "spaces",
        _ => return vec![],
    };
    let list: Vec<String> = match config.get(key) {
        Some(serde_json::Value::Array(a)) => a
            .iter()
            .filter_map(|v| v.as_str().map(|s| s.trim().to_string()))
            .collect(),
        Some(serde_json::Value::String(s)) => vec![s.trim().to_string()],
        _ => vec![],
    };
    list.into_iter()
        .filter(|c| !c.is_empty() && !(provider == "slack" && c.starts_with('D') && !dms))
        .collect()
}

/// What a call to a tool this turn does not offer answers.
const NOT_OFFERED: &str = "is not an available tool";

/// Whether `error` says the tool called is not offered here (nothing was
/// read; no request was made).
pub(crate) fn not_offered(error: &str) -> bool {
    error.ends_with(NOT_OFFERED)
}

/// The source kind a live tool reads (`github_…`, `drive_…` → `google_drive`).
pub(crate) fn provider_of(tool: &str) -> Option<&'static str> {
    if tool.starts_with("drive_") {
        return Some("google_drive");
    }
    if tool.starts_with("gchat_") {
        return Some("google_chat");
    }
    ["github", "confluence", "jira", "slack"]
        .into_iter()
        .find(|p| tool.starts_with(&format!("{p}_")))
}

type ToolResult = Result<Result<(String, serde_json::Value), String>, ChatError>;

/// The place a live tool call names — provider, container, and a thread or
/// path inside it — for the excluded-places check.
/// The place a read tool call names, from its raw arguments.
pub(crate) fn place_of_call(
    tool: &str,
    args: &serde_json::Value,
) -> Option<(&'static str, String, Option<String>)> {
    named_place(tool, &Args(args))
}

fn named_place(tool: &str, args: &Args) -> Option<(&'static str, String, Option<String>)> {
    let provider = provider_of(tool)?;
    let some = |v: String| Some(v).filter(|v| !v.is_empty());
    let (place, item) = match provider {
        "slack" => (args.get("channel"), some(args.get("ts"))),
        "github" => (args.get("repo"), some(args.get("path"))),
        "jira" if tool == "jira_read_issue" => (args.get("key"), None),
        "confluence" if tool != "confluence_search" => (args.get("id"), None),
        "google_drive" if tool != "drive_search" => (args.get("id"), None),
        "google_chat" if tool != "gchat_list_spaces" => {
            (args.get("space"), some(args.get("thread")))
        }
        _ => return None,
    };
    some(place).map(|p| (provider, p, item))
}

/// A tool call's arguments, read the way models actually write them.
struct Args<'c>(&'c serde_json::Value);

/// Parameter names the tools use, and names models use for them instead.
const ARG_NAMES: &[(&str, &[&str])] = &[
    (
        "query",
        &[
            "q", "keywords", "keyword", "search", "text", "term", "terms",
        ],
    ),
    ("path", &["file", "file_path", "filepath", "filename"]),
    ("id", &["page_id", "pageId", "page"]),
    ("key", &["issue", "issue_key", "issueKey"]),
    ("channel", &["channel_id", "channelId"]),
    ("space", &["space_id", "spaceId", "room"]),
    ("thread", &["thread_id", "threadId"]),
    ("repo", &["repository", "repo_name"]),
    ("filter", &["prefix", "pattern", "dir", "directory"]),
    (
        "since",
        &["changed_since", "after", "updated_since", "from"],
    ),
    // Named so a JQL sent alone is not taken for the search words.
    ("jql", &["filter_jql"]),
];

impl Args<'_> {
    /// A whole number sent as a number or as text.
    fn number(&self, k: &str) -> Option<usize> {
        let v = self.0.get(k)?;
        v.as_u64()
            .or_else(|| v.as_str()?.trim().parse().ok())
            .map(|n| n as usize)
    }

    /// A yes/no sent as a boolean or as text; absent is no.
    fn flag(&self, k: &str) -> bool {
        self.0
            .get(k)
            .and_then(|v| v.as_bool().or_else(|| v.as_str()?.trim().parse().ok()))
            .unwrap_or(false)
    }

    fn string(&self, k: &str) -> Option<String> {
        let v = self.0.get(k)?;
        v.as_str()
            .map(|s| s.trim().to_string())
            .or_else(|| v.as_i64().map(|n| n.to_string()))
    }

    /// The named argument, or one of its known synonyms.
    fn get(&self, k: &str) -> String {
        let synonyms = ARG_NAMES
            .iter()
            .find(|(name, _)| *name == k)
            .map(|(_, s)| *s)
            .unwrap_or(&[]);
        std::iter::once(&k)
            .chain(synonyms)
            .find_map(|name| self.string(name))
            .unwrap_or_default()
    }

    /// `get`, for a tool's main argument: a single argument sent under a name
    /// no tool uses is taken to be the one meant.
    fn main(&self, k: &str) -> String {
        let named = self.get(k);
        if !named.is_empty() {
            return named;
        }
        let known = |name: &str| {
            // Paging arguments are never a tool's main argument.
            matches!(name, "limit" | "before" | "offset" | "page")
                || ARG_NAMES
                    .iter()
                    .any(|(n, s)| *n == name || s.contains(&name))
        };
        match self.0.as_object() {
            Some(o) if o.len() == 1 => o
                .keys()
                .find(|name| !known(name))
                .and_then(|name| self.string(name))
                .unwrap_or_default(),
            _ => String::new(),
        }
    }
}

impl<'t, 'a> Agent<'t, 'a> {
    /// The tools of a project agent run: the
    /// read tools chat has, with the project's sources and link scopes.
    pub(crate) async fn for_project(
        turn: &'t Turn<'a>,
        input: &'t ChatInput,
    ) -> Result<Agent<'t, 'a>, ChatError> {
        let project_name: String =
            sqlx::query_scalar("SELECT name FROM projects WHERE tenant_id = $1 AND id = $2")
                .bind(turn.context.tenant_id.as_uuid())
                .bind(turn.project.as_uuid())
                .fetch_optional(turn.pool)
                .await?
                .unwrap_or_default();
        let mut agent = Agent {
            turn,
            input,
            answers: answers_for(turn.pool, turn.scope.as_ref()),
            project_name,
            cite: BTreeMap::new(),
            claims: BTreeMap::new(),
            excerpts: BTreeMap::new(),
            live_ids: BTreeMap::new(),
            live_keys: BTreeMap::new(),
            trees: BTreeMap::new(),
            slack_users: None,
            slack_kinds: BTreeMap::new(),
            slack_labels: BTreeMap::new(),
            slack_dms: true,
            dms_switch: true,
            sources: vec![],
            connectors_on: BTreeSet::new(),
            steps: vec![],
            scopes: Default::default(),
            records: BTreeMap::new(),
            looked: vec![],
            proposer: None,
            feedback_given: 0,
            questions: vec![],
            off: crate::tool_switches::off(turn.pool, *turn.context.tenant_id.as_uuid()).await,
            files: vec![],
            web_pages: BTreeMap::new(),
            web_media: BTreeMap::new(),
            web_scope: None,
            slack_workspace: None,
            file_ids: BTreeMap::new(),
            pending_parts: vec![],
            step_command: None,
            excludes: crate::excludes::Excludes::load(
                turn.pool,
                *turn.context.tenant_id.as_uuid(),
                *turn.project.as_uuid(),
            )
            .await?,
            found_images: vec![],
            reads_now: vec![],
            images: BTreeMap::new(),
            images_given: 0,
            images_unscreened: 0,
            image_bytes: 0,
            source_files: BTreeMap::new(),
            source_reads: BTreeMap::new(),
            mcp_always_allow: BTreeMap::new(),
        };
        agent.sources = agent.scoped_sources().await?;
        agent.connectors_on = agent.enabled_connectors().await?;
        agent.slack_workspace = agent.slack_workspace_now().await;
        agent.scopes = crate::link_scope::LinkScopes::load(
            turn.pool,
            *turn.context.tenant_id.as_uuid(),
            *turn.project.as_uuid(),
        )
        .await?;
        Ok(agent)
    }
}

impl<'a> Agent<'_, 'a> {
    fn sources_on(&self) -> bool {
        self.input.include_sources
    }

    /// The model's own web search is asked for: allowed here and not
    /// turned off.
    pub(crate) fn web_search_on(&self) -> bool {
        self.turn.web_search && !self.off.contains("web_search")
    }

    /// The owner turned this tool off (any of its names).
    fn is_off(&self, tool: &str) -> bool {
        self.off.contains(crate::tool_catalog::canonical(tool))
    }

    /// Live reads may go beyond the configured containers (local mode).
    fn wide(&self) -> bool {
        self.turn.wide
    }

    /// Reads of `provider` may go beyond the links: looking everywhere, or
    /// with the login of the person asking in their own turn.
    fn wide_for(&self, provider: &str) -> bool {
        self.wide() || self.sources.iter().any(|s| s.own && s.provider == provider)
    }

    /// What a whole read (`"whole": true`) shows at once: a quarter of the
    /// model's context window, never less than one ordinary window.
    fn whole_chars(&self) -> usize {
        let window = self
            .turn
            .model
            .map(|(m, _)| m.context_window())
            .unwrap_or(korestra_model::DEFAULT_CONTEXT_TOKENS) as usize;
        korestra_model::chars_for_tokens(window / 4).max(SOURCE_TEXT_CHARS)
    }

    /// Compact project context (description and links only, without preloading
    /// the full memory document) for focused custom agents that call
    /// `search_memory` when they need project memory.
    pub(crate) async fn project_summary(&self) -> Result<String, ChatError> {
        let tenant = self.turn.context.tenant_id.as_uuid();
        let project = self.turn.project.as_uuid();
        let description: String =
            sqlx::query_scalar("SELECT description FROM projects WHERE tenant_id = $1 AND id = $2")
                .bind(tenant)
                .bind(project)
                .fetch_optional(self.turn.pool)
                .await?
                .unwrap_or_default();
        let links: Vec<String> = sqlx::query_scalar(
            "SELECT label FROM project_links WHERE tenant_id = $1 AND project_id = $2
              ORDER BY created_at",
        )
        .bind(tenant)
        .bind(project)
        .fetch_all(self.turn.pool)
        .await?;
        if description.trim().is_empty() && links.is_empty() {
            return Ok(String::new());
        }
        let mut out = String::from(
            "\n\nPROJECT BRIEF (context to start from, not evidence: cite only what tools return; \
             call search_memory when you need approved project memory)\n",
        );
        if !description.trim().is_empty() {
            out.push_str(&format!("Description: {}\n", description.trim()));
        }
        if !links.is_empty() {
            out.push_str(&format!("Where it lives: {}\n", links.join("; ")));
        }
        let out = withhold_secret_lines(&out).0;
        const MAX_SUMMARY_TOKENS: usize = 1_500;
        if korestra_model::estimate_tokens(&out) <= MAX_SUMMARY_TOKENS {
            Ok(out)
        } else {
            Ok(truncate_to_tokens(&out, MAX_SUMMARY_TOKENS))
        }
    }

    /// The project's description, links and memory document, for the system
    /// message: context the model starts from, never evidence to cite.
    pub(crate) async fn project_brief(&self, max_tokens: usize) -> Result<String, ChatError> {
        let tenant = self.turn.context.tenant_id.as_uuid();
        let project = self.turn.project.as_uuid();
        let description: String =
            sqlx::query_scalar("SELECT description FROM projects WHERE tenant_id = $1 AND id = $2")
                .bind(tenant)
                .bind(project)
                .fetch_optional(self.turn.pool)
                .await?
                .unwrap_or_default();
        let links: Vec<String> = sqlx::query_scalar(
            "SELECT label FROM project_links WHERE tenant_id = $1 AND project_id = $2
              ORDER BY created_at",
        )
        .bind(tenant)
        .bind(project)
        .fetch_all(self.turn.pool)
        .await?;
        // Only what this caller's sources support (shared mode).
        let memory = crate::memory::content_in_scope(
            self.turn.pool,
            *tenant,
            *project,
            self.turn.scope.as_ref(),
        )
        .await?;
        if description.trim().is_empty() && links.is_empty() && memory.is_none() {
            return Ok(String::new());
        }
        let mut out = String::from(
            "\n\nPROJECT BRIEF (context to start from, not evidence: cite only what tools return)\n",
        );
        if !description.trim().is_empty() {
            out.push_str(&format!("Description: {}\n", description.trim()));
        }
        if !links.is_empty() {
            out.push_str(&format!("Where it lives: {}\n", links.join("; ")));
        }
        if let Some(doc) = memory {
            out.push_str(
                "Project memory document (a summary of approved knowledge; to cite a line, \
                 find it with search_memory):\n",
            );
            out.push_str(&doc);
        }
        let out = withhold_secret_lines(&out).0;
        let max = max_tokens.max(200);
        if korestra_model::estimate_tokens(&out) <= max {
            return Ok(out);
        }
        Ok(format!(
            "{}\n[The memory document goes on: search_memory finds any of its approved \
             statements.]\n",
            truncate_to_tokens(&out, max.saturating_sub(40))
        ))
    }

    /// The tools of a guide as native definitions:
    /// catalog tools with their documented arguments, an MCP server's tools
    /// with the server's own compacted input schema.
    pub(crate) fn tool_set(&self, guide: &str) -> korestra_model::ToolSet {
        let mut set = korestra_model::ToolSet::from_guide(guide);
        let names: Vec<String> = set.defs.iter().map(|d| d.name.clone()).collect();
        for name in names {
            // A catalog entry without documented arguments (the agent's own
            // write tools are listed there for the Tools page) keeps the
            // schema read from the guide: replacing it with an empty one
            // makes models send `{}`.
            if let Some(spec) =
                crate::tool_catalog::spec(&name).filter(|s| s.name == name && !s.params.is_empty())
            {
                set.set_parameters(&name, crate::tool_catalog::parameters(spec));
                set.strip_inline_arguments(&name);
            } else if name == "mcp_search_tools" {
                set.set_parameters(
                    &name,
                    serde_json::json!({
                        "type": "object",
                        "properties": {
                            "query": {
                                "type": "string",
                                "description": "Keywords matching the tool's name or purpose (leave empty with server to list its tools)"
                            },
                            "server": {
                                "type": "string",
                                "description": "Optional MCP server name to narrow the search"
                            }
                        }
                    }),
                );
                if let Some(summary) = self.mcp_servers_summary() {
                    if let Some(d) = set.defs.iter_mut().find(|d| d.name == "mcp_search_tools") {
                        d.description =
                            format!("Connected MCP servers: {summary}. {}", d.description);
                    }
                }
            } else if name == "mcp_call_tool" {
                set.set_parameters(
                    &name,
                    serde_json::json!({
                        "type": "object",
                        "properties": {
                            "tool": {
                                "type": "string",
                                "description": "Exact MCP tool name returned by mcp_search_tools (e.g. mcp__server__name)"
                            },
                            "arguments": {
                                "type": "object",
                                "description": "Arguments object matching the tool's input_schema"
                            }
                        },
                        "required": ["tool"]
                    }),
                );
                if let Some(summary) = self.mcp_servers_summary() {
                    if let Some(d) = set.defs.iter_mut().find(|d| d.name == "mcp_call_tool") {
                        d.description =
                            format!("Connected MCP servers: {summary}. {}", d.description);
                    }
                }
            } else if let Some((_, _, info)) = self.turn.mcp.and_then(|t| t.find(&name)) {
                set.set_parameters(
                    &name,
                    crate::mcp_servers::compact_schema(&info.input_schema),
                );
            }
        }
        set
    }

    /// The tool list for this turn.
    fn tool_guide(&self) -> String {
        self.tool_guide_with("")
    }

    /// The tool list with `extra` tools (the project agent's) before the
    /// closing line.
    pub(crate) fn tool_guide_with(&self, extra: &str) -> String {
        let mut out = self.connectors_guide();
        out.push_str("Tools available now:\n");
        out.push_str(
            "- search_memory {\"query\": \"keywords\", \"limit\": 10}: reviewed, approved project memory — \
             what the project is, how it works, decisions and why, requirements, plans. \
             Returns M items (limit optional, 1–100, default 10).\n",
        );
        if self.input.include_pending {
            out.push_str(
                "  It also returns pending items nobody has approved yet, marked pending.\n",
            );
        }
        if self.sources_on() {
            out.push_str(
                "- search_sources {\"query\": \"keywords\", \"limit\": 10}: the references — everything \
                 collected from every source, with every recorded update: who said, did or \
                 changed what, and when (documents and pages with their versions and comments, \
                 work items with their comments and changes, messages, uploaded files, code \
                 changes). Nobody has reviewed it. \
                 Returns S excerpts (limit optional, 1–50, default 10).\n\
                 - read_source {\"id\": \"S1\"}: the whole text of an S item you already found.\n",
            );
        }
        out.push_str(&self.live_guide());
        out.push_str(&self.web_guide());
        out.push_str(&self.mcp_guide());
        out.push_str(
            "- project_overview {}: the project's name, its connected sources and how much \
             has been collected and approved.\n",
        );
        if self.turn.files.is_some_and(|f| !f.files.is_empty()) {
            out.push_str(files::READ_ATTACHMENT_TOOL);
        }
        if self.files_on() {
            out.push_str(source_files::READ_SOURCE_FILE_TOOL);
        }
        if self.proposals_on() {
            out.push_str(crate::chat_actions::CHAT_WRITE_TOOLS);
            out.push_str(&crate::custom_agents::propose_agent_tool());
        }
        if self.proposer.is_some() {
            out.push_str(CHAT_FILE_TOOL);
        }
        if let Some(a) = self.turn.agent {
            out.push_str(&a.spec.tool_line());
        } else if self.chat_commands_on() {
            if let Some(c) = self.turn.commands {
                out.push_str(&c.guide());
            }
        }
        if self.feedback_on() {
            out.push_str(&crate::agent_feedback::chat_tool());
        }
        if self.questions_on() {
            out.push_str(ASK_QUESTION_TOOL);
        }
        out.push_str(extra);
        out.push_str(&format!(
            "\nThe project is {:?}. Only these tools exist.",
            self.project_name
        ));
        out
    }

    pub(crate) async fn run(&mut self, call: &ToolCall) -> Result<serde_json::Value, ChatError> {
        let args = Args(&call.args);
        if let Some(tx) = &self.turn.events {
            let detail = if call.tool == "web_fetch" {
                crate::web_fetch::urls_of(&call.args).join(", ")
            } else if call.tool == "mcp_call_tool" {
                args.get("tool")
            } else {
                [
                    "query", "path", "key", "id", "filter", "channel", "repo", "ts", "command",
                ]
                .iter()
                .map(|k| args.main(k))
                .find(|v| !v.is_empty())
                .unwrap_or_default()
            };
            let _ = tx.send(TurnEvent::ToolStart {
                tool: call.tool.clone(),
                detail: truncate_chars(&detail, 120),
            });
        }
        // A place the project excludes is refused before anything runs;
        // the connector layer refuses it too.
        let excluded = named_place(&call.tool, &args)
            .and_then(|(p, place, item)| self.live_for(p)?.excluded(p, &place, item.as_deref()));
        let (detail, result) = if self.is_off(&call.tool) {
            (
                String::new(),
                Err(crate::tool_switches::refusal(&call.tool)),
            )
        } else if let Some(reason) = excluded {
            (String::new(), Err(reason))
        } else {
            tool_registry::ToolRegistry::default_chat()
                .dispatch(self, call, &args)
                .await?
        };
        // The images what was read holds go to the model with it.
        let unscreened_before = self.images_unscreened;
        let reads = std::mem::take(&mut self.reads_now);
        let result = match result {
            Ok((mut outcome, mut body)) => {
                if let Some(images) = self.give_found_images().await {
                    if body.is_object() {
                        body["images"] = images;
                    }
                }
                // The passages that match Korestra's earlier words say so, and
                // only they.
                let marks = self.own_words_marks(&reads).await;
                if !marks.is_empty() && body.is_object() {
                    outcome.push_str(concat!(
                        " · a passage matches ",
                        korestra_domain::product!(),
                        "'s earlier words"
                    ));
                    body["korestra_own_words"] = serde_json::Value::Array(marks);
                }
                Ok((outcome, body))
            }
            Err(e) => {
                self.found_images.clear();
                Err(e)
            }
        };
        let (mut outcome, body) = match result {
            Ok((outcome, body)) => (outcome, body),
            Err(e) => (e.clone(), serde_json::json!({ "error": e })),
        };
        let unscreened = self.images_unscreened - unscreened_before;
        if unscreened > 0 {
            outcome.push_str(&format!(
                " · {unscreened} image{} given to the model, not screened for secrets",
                plural(unscreened)
            ));
        }
        let step = ToolStep {
            images_unscreened: (unscreened > 0).then_some(unscreened),
            tool: call.tool.clone(),
            detail: truncate_chars(&detail, 120),
            command: self.step_command.take().map(|mut c| {
                if c.status.is_empty() {
                    c.status = format!("not run: {outcome}");
                }
                c
            }),
            outcome,
        };
        if let Some(tx) = &self.turn.events {
            let _ = tx.send(TurnEvent::ToolDone { step: step.clone() });
        }
        self.steps.push(step);
        Ok(serde_json::json!({ "tool": call.tool, "args": call.args, "result": body }))
    }
}

/// A short, stable content fingerprint, for items the provider gives no
/// version.
/// Crockford's base32 alphabet (no i, l, o, u).
const ID_ALPHABET: &[u8; 32] = b"0123456789abcdefghjkmnpqrstvwxyz";
/// Characters of hash in an `L` id: 40 bits.
const LIVE_ID_CHARS: usize = 8;

/// An item read live, named for good: `L` + [`LIVE_ID_CHARS`] base32
/// characters of the SHA-256 of its identity (`jira:PAY-1`,
/// `slack:C1:1771922807.558889`, `web:<url>`), so the same item has the same
/// id in every chat turn and agent run, before and after any compaction. In
/// one turn or run, an id `taken` by another item is lengthened.
pub(crate) fn stable_live_id(key: &str, taken: impl Fn(&str) -> bool) -> String {
    use sha2::Digest;
    let hash = sha2::Sha256::digest(key.as_bytes());
    let mut chars = String::with_capacity(52);
    let (mut acc, mut bits) = (0u32, 0u32);
    for byte in hash {
        acc = ((acc << 8) | u32::from(byte)) & 0xffff;
        bits += 8;
        while bits >= 5 {
            bits -= 5;
            chars.push(ID_ALPHABET[((acc >> bits) & 31) as usize] as char);
        }
    }
    for n in LIVE_ID_CHARS..=chars.len() {
        let id = format!("L{}", &chars[..n]);
        if !taken(&id) {
            return id;
        }
    }
    format!("L{chars}")
}

/// A version as the model is shown it: short, never a whole hash.
fn short_version(version: &str) -> String {
    let v = version.trim_start_matches("sha256:");
    if v.len() > 12 && v.chars().all(|c| c.is_ascii_hexdigit()) {
        v[..12].to_string()
    } else {
        truncate_chars(v, 40)
    }
}

/// One window of an item's text from `offset`: what is shown, where it
/// starts and how much of how much it is (`part`), and where the next read
/// starts when more remains.
fn text_window(text: &str, offset: usize) -> (String, serde_json::Value, Option<usize>) {
    text_window_of(text, offset, SOURCE_TEXT_CHARS)
}

/// `text_window` with windows of `size` characters.
fn text_window_of(
    text: &str,
    offset: usize,
    size: usize,
) -> (String, serde_json::Value, Option<usize>) {
    let total = text.chars().count();
    let shown: String = text.chars().skip(offset).take(size).collect();
    let count = shown.chars().count();
    let mut part = serde_json::json!({"offset": offset, "shown": count, "characters": total});
    if offset >= total && total > 0 {
        part["note"] = serde_json::json!(format!(
            "offset {offset} is past the end ({total} characters)"
        ));
    }
    let next = (offset + count < total).then_some(offset + count);
    (shown, part, next)
}

fn sha_of(text: &str) -> String {
    use sha2::Digest;
    hex::encode(&sha2::Sha256::digest(text.as_bytes())[..8])
}

/// The project's chat allow-list (`KORESTRA_CHAT_COMMAND_ALLOW`): prefixes, one
/// per line or comma separated; empty when unset.
pub(crate) fn chat_allow_list() -> Vec<String> {
    crate::settings::var("KORESTRA_CHAT_COMMAND_ALLOW")
        .unwrap_or_default()
        .split(['\n', ','])
        .map(|p| p.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|p| !p.is_empty())
        .collect()
}

fn plural(n: usize) -> &'static str {
    if n == 1 {
        ""
    } else {
        "s"
    }
}

#[cfg(test)]
mod source_link_tests {

    use super::{live_url_on, parse_slack_since, slack_workspace_of};

    /// A live-read item is cited with a link to the original:
    /// the web address is built from the key it was read under.
    #[test]
    fn live_keys_become_links_to_the_original() {
        let site = Some("acme.atlassian.net");
        let ws = Some("https://acme.slack.com");
        let url = |key: &str| live_url_on(key, site, ws);
        assert_eq!(
            url("github:o/r:docs/a b.md").as_deref(),
            Some("https://github.com/o/r/blob/HEAD/docs/a b.md")
        );
        assert_eq!(
            url("github-commit:o/r:abc123").as_deref(),
            Some("https://github.com/o/r/commit/abc123")
        );
        assert_eq!(
            url("github-issue:o/r#12").as_deref(),
            Some("https://github.com/o/r/issues/12")
        );
        assert_eq!(
            url("confluence:SP:4242").as_deref(),
            Some("https://acme.atlassian.net/wiki/pages/viewpage.action?pageId=4242")
        );
        assert_eq!(
            url("jira:OPS-9").as_deref(),
            Some("https://acme.atlassian.net/browse/OPS-9")
        );
        assert_eq!(
            url("slack:C1:1712345678.000200").as_deref(),
            Some("https://acme.slack.com/archives/C1/p1712345678000200")
        );
        // No workspace known: Slack's own redirect opens the message.
        assert!(live_url_on("slack:C1:1.2", None, None)
            .unwrap()
            .starts_with("https://slack.com/app_redirect?channel=C1"));
        // No site known, or not a web thing: no link.
        assert_eq!(live_url_on("jira:OPS-9", None, None), None);
        assert_eq!(url("mcp:server:tool:abc"), None);
        assert_eq!(
            slack_workspace_of("https://acme.slack.com/archives/C1/p1").as_deref(),
            Some("https://acme.slack.com")
        );
        assert_eq!(slack_workspace_of("https://example.com/x"), None);
    }

    #[test]
    fn changed_since_takes_a_date_a_time_or_a_slack_ts() {
        assert_eq!(parse_slack_since("").unwrap(), None);
        assert_eq!(parse_slack_since("2026-09-01").unwrap(), Some(1788220800.0));
        assert_eq!(
            parse_slack_since("2026-09-01T00:00:00Z").unwrap(),
            Some(1788220800.0)
        );
        assert_eq!(
            parse_slack_since("1788220800.000100").unwrap(),
            Some(1788220800.0001)
        );
        assert!(parse_slack_since("last week").is_err());
    }
    use super::derived_url_on;

    #[test]
    fn confluence_pages_and_jira_issues_get_a_link_to_the_original() {
        assert_eq!(
            derived_url_on(
                "acme.atlassian.net",
                "confluence",
                "confluence\u{1f}confluence:scb\u{1f}1572865"
            )
            .as_deref(),
            Some("https://acme.atlassian.net/wiki/pages/viewpage.action?pageId=1572865")
        );
        assert_eq!(
            derived_url_on(
                "https://acme.atlassian.net/",
                "jira",
                "jira\u{1f}jira:plat\u{1f}PLAT-7"
            )
            .as_deref(),
            Some("https://acme.atlassian.net/browse/PLAT-7")
        );
        assert_eq!(
            derived_url_on(
                "acme.atlassian.net",
                "slack",
                "slack\u{1f}slack:t1\u{1f}C1:1.2"
            ),
            None
        );
        assert_eq!(
            derived_url_on("", "confluence", "confluence\u{1f}x\u{1f}1"),
            None
        );
    }
}

/// What to do when no model answers: shared mode never reads the
/// environment, so it points at the project's and organization's settings
/// (shared-mode e2e).
fn no_model_note(shared: bool) -> String {
    if shared {
        crate::texts::text(
            "chat.no-model.team",
            "No model is configured for this project, so this is approved memory only, not a \
             composed reply. A project admin sets one on Settings → Model (or an organization \
             admin on Organization → Model).",
        )
        .into()
    } else {
        "No model is configured, so this is approved memory only, not a composed reply. \
         Set one on the project's Settings → Model."
            .into()
    }
}

#[cfg(test)]
mod tests {
    /// Shared-mode e2e: Review cited Slack items as
    /// "C0000000002 1792071616.769299".
    #[test]
    fn a_slack_item_is_titled_by_its_channel_and_time() {
        assert_eq!(
            super::slack_title("korestra-e2e-orion", "1792071615.272389"),
            "#korestra-e2e-orion · 2026-10-15 13:40 UTC"
        );
        assert_eq!(
            super::slack_title("C0000000002", "1792071615.272389"),
            "Slack C0000000002 · 2026-10-15 13:40 UTC"
        );
        assert_eq!(super::slack_title("general", "x"), "#general · x");
    }

    #[test]
    fn shared_mode_points_at_settings_not_the_environment() {
        let shared = super::no_model_note(true);
        assert!(
            shared.contains("Settings → Model") && !shared.contains("LLM_API_KEY"),
            "{shared}"
        );
        let local = super::no_model_note(false);
        assert!(
            local.contains("Settings → Model") && !local.contains("LLM_API_KEY"),
            "{local}"
        );
    }

    fn rec(version: &str, shown: &str) -> LiveRecord {
        LiveRecord {
            provider: "github".into(),
            source: Uuid::nil(),
            key: "github-commit:o/r:abc".into(),
            version: version.into(),
            title: String::new(),
            record: serde_json::Value::Null,
            shown: shown.into(),
        }
    }

    /// Seen live: every first read of a commit the agent had
    /// only listed said "this item changed since you read it earlier".
    #[test]
    fn only_a_real_change_is_called_a_change() {
        // Listed (its message), then read whole: not a change.
        assert!(changed_note(
            &rec("7fd1a60b01f9", "Merge pull request #6"),
            &rec(
                "0ecb03ba0b6",
                "o/r commit 7fd1a60\nMerge pull request #6\n## Files changed"
            )
        )
        .is_none());
        // A new commit that left the file's text alone: not a change.
        assert!(changed_note(&rec("c1", "Hello World!"), &rec("c2", "Hello World!")).is_none());
        // The same version: not a change.
        assert!(changed_note(&rec("v1", "a"), &rec("v1", "b")).is_none());
        // Other text at another version: a change, said.
        let said = changed_note(&rec("v7", "Refunds weekly."), &rec("v8", "Refunds daily."));
        assert!(said.is_some_and(|s| s.contains("changed since you read it")));
    }

    /// A compaction's summary is never one of the turns the 90 % fit drops:
    /// older turns are listed, the summary
    /// stays whole.
    #[test]
    fn the_summary_of_a_compaction_survives_the_fit() {
        let m = |role: &str, content: String| korestra_model::AgentMessage {
            parts: Vec::new(),
            role: role.into(),
            content,
        };
        let mut messages = vec![
            m("system", "tools".into()),
            m(
                "user",
                format!(
                    "{}\nSUMMARY-KEPT-WHOLE {}",
                    super::COMPACT_HEAD,
                    "s".repeat(600)
                ),
            ),
        ];
        for i in 0..6 {
            messages.push(m(
                "user",
                format!("later question {i} {}", "x".repeat(3_000)),
            ));
            messages.push(m(
                "assistant",
                format!("later answer {i} {}", "y".repeat(3_000)),
            ));
        }
        messages.push(m("user", "And now?".into()));
        let question_at = messages.len() - 1;
        let (fitted, cut) = super::fit_messages(&messages, question_at, 5_000);
        assert!(cut);
        assert!(
            fitted[1].content.contains("SUMMARY-KEPT-WHOLE") && fitted[1].content.len() > 600,
            "the summary stays first and whole"
        );
        assert!(
            fitted[2]
                .content
                .starts_with(super::compaction::EARLIER_TURNS),
            "the turns that went are listed after it"
        );
        assert_eq!(fitted.last().unwrap().content, "And now?");
    }

    /// What is handed to the summariser: whole while it fits; otherwise the
    /// oldest turns shrink to a line and then go, the newest staying whole.
    #[test]
    fn the_conversation_to_summarise_is_fitted_oldest_first() {
        let turns: Vec<(String, String)> = (0..6)
            .map(|i| {
                (
                    if i % 2 == 0 { "person" } else { "assistant" }.to_string(),
                    format!("turn {i} {}", "word ".repeat(400)),
                )
            })
            .collect();
        let whole = super::fit_conversation(&turns, 100_000);
        assert!(whole.contains("[person]\nturn 0 ") && whole.contains("turn 5 "));
        assert!(!whole.contains("not shown"));

        let tight = super::fit_conversation(&turns, 800);
        assert!(tight.contains(&turns[5].1), "newest whole");
        assert!(!tight.contains(&turns[0].1), "the oldest is not whole");
        assert!(
            korestra_model::estimate_tokens(&tight) <= 900,
            "{}",
            korestra_model::estimate_tokens(&tight)
        );
        assert!(
            tight.contains("earlier message"),
            "what was left out is said"
        );

        // One message longer than the room is cut, never sent whole.
        let one = super::fit_conversation(&turns[..1], 200);
        assert!(korestra_model::estimate_tokens(&one) <= 210);
    }

    /// The history window moves in blocks: consecutive turns (two messages
    /// apart) start at the same place, except once every ten turns.
    #[test]
    fn the_history_window_moves_in_blocks() {
        assert_eq!(super::history_start(0), 0);
        assert_eq!(super::history_start(40), 0);
        assert_eq!(super::history_start(42), 20);
        assert_eq!(super::history_start(60), 20);
        assert_eq!(super::history_start(62), 40);
        let moves = (0..200)
            .step_by(2)
            .filter(|&n| super::history_start(n) != super::history_start(n + 2))
            .count();
        assert_eq!(moves, 8, "once every ten turns over 100 turns");
    }

    #[test]
    fn a_long_conversation_is_fitted_least_valuable_first() {
        use korestra_model::estimate_tokens;
        let m = |role: &str, content: String| korestra_model::AgentMessage {
            parts: Vec::new(),
            role: role.into(),
            content,
        };
        let mut messages = vec![m("system", "tools: search_memory".into())];
        for i in 0..6 {
            messages.push(m("user", format!("old question {i} {}", "x".repeat(3_000))));
            messages.push(m(
                "assistant",
                format!("old answer {i} {}", "y".repeat(3_000)),
            ));
        }
        messages.push(m("user", "What changed in billing?".into()));
        let question_at = messages.len() - 1;
        messages.push(m("assistant", "{\"type\":\"tool_calls\"}".into()));
        messages.push(m(
            "user",
            format!("TOOL_RESULTS_DATA: {}", "a".repeat(9_000)),
        ));
        messages.push(m("assistant", "{\"type\":\"tool_calls\"}".into()));
        messages.push(m(
            "user",
            format!("TOOL_RESULTS_DATA: {}", "b".repeat(9_000)),
        ));

        let cost = |v: &[korestra_model::AgentMessage]| {
            v.iter()
                .map(|m| estimate_tokens(&m.content) + 4)
                .sum::<usize>()
        };
        // Plenty of room: untouched.
        let (same, cut) = super::fit_messages(&messages, question_at, 1_000_000);
        assert!(!cut && same.len() == messages.len());

        // Room for the question and one round of results: history goes first.
        let (fitted, cut) = super::fit_messages(&messages, question_at, 6_000);
        assert!(cut);
        assert!(cost(&fitted) <= 6_000, "{}", cost(&fitted));
        assert_eq!(fitted[0].content, "tools: search_memory", "system is kept");
        assert!(fitted
            .iter()
            .any(|m| m.content == "What changed in billing?"));
        assert!(!fitted
            .iter()
            .any(|m| m.content.starts_with("old question 0")));
        // …listed in their place, one line each.
        let digest = fitted
            .iter()
            .find(|m| m.content.starts_with(super::compaction::EARLIER_TURNS))
            .expect("the earlier turns are listed");
        assert!(
            digest.content.contains("- answer: old answer 5"),
            "{}",
            digest.content
        );
        assert!(digest.content.lines().all(|l| l.chars().count() < 200));
        assert!(
            fitted.last().unwrap().content.contains("bbbb"),
            "newest results kept"
        );

        // Tighter: older results are replaced, the newest shortened.
        let (fitted, _) = super::fit_messages(&messages, question_at, 2_500);
        assert!(cost(&fitted) <= 2_500, "{}", cost(&fitted));
        assert!(fitted
            .iter()
            .any(|m| m.content == super::compaction::OMITTED_RESULTS));
        assert!(fitted.last().unwrap().content.ends_with("context window]"));
        assert!(fitted
            .iter()
            .any(|m| m.content == "What changed in billing?"));
    }

    #[test]
    fn truncation_by_tokens_respects_multibyte_text() {
        let t = super::truncate_to_tokens("चालान invoice", 3);
        assert!(korestra_model::estimate_tokens(&t) <= 3);
        assert!("चालान invoice".starts_with(&t));
    }
    use super::*;

    #[test]
    fn a_question_about_the_project_is_matched_on_its_name() {
        let term = |word: &str| content_terms(word).into_iter().next().unwrap();
        let w = query_weights("what is this project?", "Chemicals Backend");
        assert_eq!(w.get(&term("chemicals")), Some(&2));
        let w = query_weights("login hashing", "Chemicals Backend");
        assert_eq!(w.get(&term("login")), Some(&2));
        assert!(!w.contains_key(&term("chemicals")));
    }

    #[test]
    fn a_snippet_is_verbatim_lines_of_the_excerpt() {
        let mut w = BTreeMap::new();
        w.insert("expir".to_string(), 2);
        let excerpt = "GitHub commit abc:\nRefactor\n+ expiresIn: '1h' // tokens expire hourly";
        let s = snippet(excerpt, &w);
        assert!(excerpt.contains(&s), "{s}");
    }
}
