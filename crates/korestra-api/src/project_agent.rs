// SPDX-License-Identifier: Apache-2.0
//! The project agent: the model
//! looks through the project's sources with read-only tools and decides what
//! to keep as a reference, what becomes memory and what to ignore. The worker
//! only runs it; nothing is collected or read in bulk by code.
//!
//! Enforced here, not by the prompt: the read tools are chat's, with the
//! project's link scopes; the only writes are a reference (the item exactly
//! as a read tool returned it), a proposal (every quote checked verbatim
//! against an item read this run, then the shared comparison and publication
//! rules), a set-aside verdict, and the agent's own notes. No tool changes
//! links, sources, settings or credentials, approves a conflict, or deletes
//! anything. Every step is recorded (`agent_steps`).

use std::collections::{BTreeMap, BTreeSet};

use serde::Serialize;
use serde_json::{json, Value};
use sha2::Digest;
use sqlx::{PgPool, Row};
use uuid::Uuid;

use korestra_domain::{ProjectId, RequestContext};
use korestra_model::{AgentMessage, AgentRequest, AgentStep, ModelService, ToolCall};

use crate::chat::{Agent, ChatInput, LiveRecord, Turn};
use crate::distill::{revision_text, withhold_secret_lines, DistillReport};
use crate::live::LiveSources;
use crate::review::{ClaimSide, EvidenceRef};

/// Model calls one run may make (`KORESTRA_AGENT_MAX_STEPS`). 40 sampled a
/// year-long project once and then only its changes.
pub const DEFAULT_MAX_STEPS: usize = 150;
/// Batched statements in one `propose_memory` call, at most.
const MAX_BATCH: usize = 10;
/// Chat questions listed to a run to learn from.
const QUESTIONS_LISTED: usize = 20;
/// Share of the window at which the agent must compact unless
/// `KORESTRA_AGENT_COMPACT_AT_PERCENT` says otherwise; it is told 10 points
/// earlier. If it does not, the harness compacts for it.
pub const COMPACT_REQUIRED: usize = 80;
/// Share of the window past which older tool results are cleared unless
/// `KORESTRA_AGENT_CLEAR_AT_PERCENT` says otherwise (0 = never).
const DEFAULT_CLEAR_AT_PERCENT: usize = 30;
/// Points before the compaction percent at which the agent is told it is near.
const COMPACT_WARNING_POINTS: usize = 10;
/// Steps of the run the harness's own summary lists at most.
const SUMMARY_STEPS: i64 = 200;
/// Unusable replies (no tool calls, or not readable as JSON) tolerated in a
/// row; each is answered with a notice saying what was wrong.
const MAX_STRIKES: usize = 5;
/// Model failures tolerated in a row.
const MAX_FAILURES: usize = 3;

const KINDS: &[&str] = &[
    "requirement",
    "decision",
    "proposal",
    "assumption",
    "code_observation",
    "runtime_observation",
];

/// The project agent's own tools, appended to the read tools' guide.
const WRITE_TOOLS: &str = "\
Your tools for recording (nothing else is written anywhere):
- store_reference {\"id\": \"L7fq2m9xa\", \"why\": \"short reason\"} or {\"ids\": [\"L7fq2m9xa\", \"Lk3d0w8ne\"], \"why\": \"…\"}: keep items you \
read as references — the WHOLE item as the system returned it (not just the part you were shown), with who and \
when. S items are references already.
- store_items {\"items\": [{\"confluence_page\": \"123\"}, {\"jira_issue\": \"KEY-1\"}, {\"github_file\": \"path\", \"repo\": \"owner/name\"}, \
{\"github_issue\": 12, \"repo\": \"owner/name\"} (an issue or pull request with its whole discussion), {\"slack_thread\": \"ts\", \"channel\": \"C…\", \"after\": \"ts (optional)\"}, {\"slack_channel\": \"C…\", \"limit\": 100, \"before\": \"ts (optional)\"}]}: fetch items and keep them as references \
WITHOUT reading them (you get back only titles and sizes) — for whole documents, files, tickets or threads worth \
keeping that you do not need to read now. Same limits as the read tools: a Slack item is one page, and its \"more\" \
lists the items for the next pages (keep storing them to keep a whole conversation).
- propose_memory {\"statement\": \"one durable fact in project terms\", \"subject\": \"what it is about\", \
\"predicate\": \"which aspect\", \"value\": \"the value\", \"kind\": \"requirement|decision|proposal|assumption|code_observation|runtime_observation\", \
\"evidence\": [{\"id\": \"L7fq2m9xa\", \"quote\": \"exact words from that item\"}]} or {\"statements\": [{…}, {…}]}: propose project memory. \
Quotes are checked character for character (at least 8 characters each); the item is stored as a reference too. Several at once: \
\"statements\" (up to 10), each checked on its own.
- ignore {\"id\": \"Lk3d0w8ne\"} or {\"ids\": [\"Lk3d0w8ne\", \"L2c9vrt4h\"]}: an item that is not about this project, or personal \
talk — nothing about it is recorded anywhere.
- set_aside {\"id\": \"Lk3d0w8ne\", \"reason\": \"archived, replaced by the 2026 plan\"} or {\"id\": \"L…\", \"whole\": true, \
\"reason\": \"…\"} or {\"url\": \"its link\", \"reason\": \"…\"}: an item that IS about this project but can be \
ignored (archived, superseded or outdated, a duplicate, routine noise) — kept out of memory and search, and listed for the owner with \
your reason. A whole place of that kind — a channel, a repository, a Jira project, a space or folder: \"whole\": true (the place that \
item is in) or \"url\" (its link) — only one you read from or that an item you \
read names, never one of the links, at most 10 a run; it is listed for the owner and under SET ASIDE PLACES for later runs to skip.
- settle_conflict {\"conflict\": \"C1\", \"answer\": \"new|recorded|both\", \"evidence\": [{\"id\": \"L2c9vrt4h\", \"quote\": \"exact words\"}], \
\"why\": \"which source counts and why\"}: answer one of the OPEN CONFLICTS listed below — new = the new statement is \
right, recorded = the recorded one is, both = both hold. Quote the item that decides it when you read one (a later \
decision or announcement, a corrected page, an authoritative specification or requirement, the code as it is now); \
\"evidence\" is then a real JSON array of objects, not a string, every quote copied exactly from an item you read \
(the L… id of that item, the conflict's own items too), at least 8 characters — a whole line or sentence. When no \
record decides it, leave \"evidence\" out and decide by which source counts for what the two statements are about \
(see OPEN CONFLICTS in your rules); \"why\" then names that source and the reason. The owner is told and can reopen it.
- list_open_conflicts {\"query\": \"words (optional)\"}: OPEN CONFLICTS lists only the first 20; this lists the next 20 (or those about the words) and gives each a C number for settle_conflict. Call it until \"not_yet_listed\" is 0 when asked to check every conflict.
- list_uploads {}: files the owner uploaded.
- read_upload {\"id\": \"U1\"}: one of them (a U item).
- save_notes {\"text\": \"what you covered, what to look at next\"}: kept for your next run.
- compact {\"summary\": \"what you did, learned and have left\"}: replace this conversation with your summary.
- finish {\"summary\": \"what this run did\", \"more\": true|false}: end the run. \"more\": true when the \
project still has history or items you have not covered yet — the next run starts at once from your notes.
- propose_loop {\"text\": \"a promise or an unanswered question\", \"citations\": [\"L…\"]}: record it beside memory, not inside the memory document.
- close_loop {\"id\": \"…\", \"citation\": \"L…\"}: a later item you kept (store_reference or store_items) closed it — cite its L id or the \"reference\" store_reference gave.
";

/// The `(id, quote)` pairs a call cites, however the model spelled them:
/// the words under `quote` or another usual name (`text`, `excerpt`, …), a
/// list of quotes from one item, an object of id → quote, or one quote beside
/// a single evidence entry (seen: `settle_conflict` refused with "the quote
/// from L… is missing or too short").
fn evidence_entries(args: &Value) -> Result<Vec<(String, String)>, String> {
    const IDS: [&str; 4] = ["id", "item", "item_id", "ref"];
    const QUOTES: [&str; 7] = [
        "quote",
        "text",
        "exact",
        "excerpt",
        "passage",
        "words",
        "exact_words",
    ];
    let first = |v: &Value, keys: &[&str]| keys.iter().find_map(|k| v.get(*k).cloned());
    let evidence: Vec<Value> = match args.get("evidence").or_else(|| args.get("quotes")) {
        Some(Value::Array(a)) => a.clone(),
        Some(Value::Object(o)) if first(&Value::Object(o.clone()), &IDS).is_none() => o
            .iter()
            .map(|(id, quote)| json!({"id": id, "quote": quote}))
            .collect(),
        Some(v @ Value::Object(_)) => vec![v.clone()],
        _ => vec![],
    };
    if evidence.is_empty() {
        return Err(
            "evidence is required, as a JSON array (not a string) of objects: [{\"id\": \"L7fq2m9xa\", \"quote\": \"exact words\"}]"
                .into(),
        );
    }
    // One quote written beside a single entry is that entry's.
    let beside = (evidence.len() == 1)
        .then(|| first(args, &["quote"]))
        .flatten();
    let mut out = Vec::new();
    for e in &evidence {
        let id = first(e, &IDS)
            .and_then(|v| v.as_str().map(|s| s.trim().to_string()))
            .unwrap_or_default();
        if id.is_empty() {
            return Err(
                "an evidence entry has no \"id\": write {\"id\": \"L…\", \"quote\": \"…\"} with \
                        the id of the item the words are from"
                    .into(),
            );
        }
        let quotes: Vec<String> = match first(e, &QUOTES).or_else(|| beside.clone()) {
            Some(Value::String(q)) => vec![q],
            Some(Value::Array(list)) => list
                .iter()
                .filter_map(|q| q.as_str().map(String::from))
                .collect(),
            Some(v @ (Value::Number(_) | Value::Bool(_))) => vec![v.to_string()],
            _ => vec![],
        };
        let quotes: Vec<String> = quotes
            .into_iter()
            .map(|q| q.trim().to_string())
            .filter(|q| !q.is_empty())
            .collect();
        if quotes.is_empty() {
            return Err(format!(
                "the evidence for {id} has no \"quote\": add the exact words of {id} that support \
                 it, as {{\"id\": \"{id}\", \"quote\": \"…\"}}"
            ));
        }
        for quote in quotes {
            if quote.len() < 8 {
                return Err(format!(
                    "the quote from {id} is too short ({quote:?}; at least 8 characters): quote \
                     the whole line or sentence of {id} it is in"
                ));
            }
            out.push((id.clone(), quote));
        }
    }
    Ok(out)
}

const RESULTS_PREFIX: &str = "TOOL_RESULTS_DATA: ";
const CLEARED_PREFIX: &str = "TOOL_RESULTS_DATA (older results, cleared to keep this \
conversation short — their ids still work for store_reference, propose_memory, set_aside, ignore \
and settle_conflict, and quotes are checked against each item as it was read; call the tool again \
to see an item's text): ";
/// The newest tool results kept as they are when older ones are cleared.
const CLEAR_KEEP_TOKENS: usize = 10_000;
/// An old tool call longer than this is cut when its results are cleared.
const OLD_CALL_CHARS: usize = 300;
/// A tool result this short stays whole when cleared.
const SHORT_RESULT_CHARS: usize = 300;
/// Items a cleared result still names.
const CLEARED_ITEMS: usize = 20;

/// The compaction percent a setting asks for: 10–100, else the default.
pub(crate) fn compact_percent_of(value: Option<&str>) -> usize {
    value
        .and_then(|v| v.trim().parse::<usize>().ok())
        .filter(|n| (10..=100).contains(n))
        .unwrap_or(COMPACT_REQUIRED)
}

/// `KORESTRA_AGENT_COMPACT_AT_PERCENT` (the project's own value in shared mode).
pub fn compact_at_percent() -> usize {
    compact_percent_of(crate::settings::var("KORESTRA_AGENT_COMPACT_AT_PERCENT").as_deref())
}

/// Tokens past which older tool results are cleared, for a window of
/// `budget`: `value` percent of it (default 30; 0 or off = never, and only
/// compaction removes them; out of range = the default).
pub(crate) fn clear_mark(value: Option<&str>, budget: usize) -> Option<usize> {
    let percent = match value.map(str::trim) {
        Some("0" | "off") => return None,
        Some(v) => v
            .parse::<usize>()
            .ok()
            .filter(|n| (1..=100).contains(n))
            .unwrap_or(DEFAULT_CLEAR_AT_PERCENT),
        None => DEFAULT_CLEAR_AT_PERCENT,
    };
    Some(budget * percent / 100)
}

/// What every turn tells the agent about its context window.
pub(crate) fn context_notice(percent: usize, compact_at: usize, must: bool, left: usize) -> String {
    if must {
        format!(
            "NOTICE: your context is {percent}% full. Call compact now with a summary; \
             other tools are refused until you do. {left} model calls left."
        )
    } else if percent + COMPACT_WARNING_POINTS >= compact_at {
        format!(
            "NOTICE: {percent}% of your context window is used; it is compacted at \
             {compact_at}% — compact at the next natural break. {left} model calls left."
        )
    } else {
        format!("NOTICE: {percent}% of your context window used; {left} model calls left.")
    }
}

/// Older tool results replaced by what they were (tool, arguments, the ids
/// and titles they handed out) once the conversation passes `high` tokens:
/// all but the newest ones fitting in `keep` (at least the newest), at once,
/// and their long tool calls cut. Done by the harness — no model call, no
/// output tokens — and only when the mark is passed, so between clearings
/// every call starts with the previous one, read from the provider's cache.
/// Returns the tokens before and after and how many results were cleared.
fn clear_old_results(
    messages: &mut [AgentMessage],
    high: usize,
    keep: usize,
) -> Option<(usize, usize, usize)> {
    let before = tokens_of(messages);
    // Measure conversation growth excluding the static system message (`messages[0]`),
    // which clearing can never shrink — otherwise a large system prompt would
    // trigger clearing and bust the prompt cache on every single step.
    let system_tokens = messages.first().map_or(0, |m| m.estimated_tokens() + 4);
    if before.saturating_sub(system_tokens) <= high {
        return None;
    }
    let results: Vec<usize> = messages
        .iter()
        .enumerate()
        .filter(|(_, m)| m.role == "user" && m.content.starts_with(RESULTS_PREFIX))
        .map(|(i, _)| i)
        .collect();
    let mut kept = 0;
    let mut first_kept = messages.len();
    for &i in results.iter().rev() {
        let t = messages[i].estimated_tokens() + 4;
        if first_kept != messages.len() && kept + t > keep {
            break;
        }
        kept += t;
        first_kept = i;
    }
    let old: Vec<usize> = results.into_iter().filter(|&i| i < first_kept).collect();
    let first = *old.first()?;
    let mut cleared = 0;
    let mut replacements: Vec<(usize, String)> = Vec::with_capacity(old.len());
    let mut saved_tokens = 0usize;
    for &i in &old {
        let list: Vec<Value> =
            serde_json::from_str(&messages[i].content[RESULTS_PREFIX.len()..]).unwrap_or_default();
        cleared += list.len();
        let stubs: Vec<Value> = list.iter().map(cleared_result).collect();
        let next = format!(
            "{CLEARED_PREFIX}{}",
            serde_json::to_string(&stubs).unwrap_or_default()
        );
        let old_tok = messages[i].estimated_tokens();
        let new_tok = korestra_model::estimate_tokens(&next);
        saved_tokens += old_tok.saturating_sub(new_tok);
        replacements.push((i, next));
    }
    // Never invalidate the provider's prompt cache for a tiny savings.
    if saved_tokens < keep.max(1) {
        return None;
    }
    for (i, next) in replacements {
        messages[i].content = next;
        // The images given with them go too.
        messages[i].parts.clear();
    }
    // The calls that asked for them (each just before its results).
    let from = if first > 0 && messages[first - 1].role == "assistant" {
        first - 1
    } else {
        first
    };
    for m in messages[from..first_kept]
        .iter_mut()
        .filter(|m| m.role == "assistant")
    {
        if m.content.chars().count() > OLD_CALL_CHARS {
            m.content = compact_old_tool_call(&m.content, OLD_CALL_CHARS);
        }
    }
    Some((before, tokens_of(messages), cleared))
}

/// Shrink an old assistant `tool_calls` message while keeping valid JSON and
/// preserving any Bedrock signed `replay` blocks intact.
fn compact_old_tool_call(content: &str, max_chars: usize) -> String {
    if let Ok(v) = serde_json::from_str::<Value>(content.trim()) {
        if v.get("type").and_then(Value::as_str) == Some("tool_calls") {
            let replay = v.get("replay").cloned();
            let mut calls = v.get("calls").cloned().unwrap_or_else(|| json!([]));
            if let Some(arr) = calls.as_array_mut() {
                let n = arr.len().max(1);
                let per_arg = (max_chars / (n * 2)).clamp(32, 160);
                for call in arr.iter_mut() {
                    if let Some(args) = call.get_mut("args") {
                        compact_json_strings(args, per_arg);
                    }
                }
            }
            let mut out = json!({"type": "tool_calls", "calls": calls});
            if let Some(r) = replay.filter(|r| !r.is_null()) {
                out["replay"] = r;
            }
            if let Ok(s) = serde_json::to_string(&out) {
                return s;
            }
        }
    }
    truncate(content, max_chars)
}

fn compact_json_strings(val: &mut Value, max_chars: usize) {
    match val {
        Value::String(s) if s.chars().count() > max_chars => {
            *s = truncate(s, max_chars);
        }
        Value::Array(arr) => {
            for item in arr.iter_mut() {
                compact_json_strings(item, max_chars);
            }
        }
        Value::Object(map) => {
            for (_, v) in map.iter_mut() {
                compact_json_strings(v, max_chars);
            }
        }
        _ => {}
    }
}

/// One tool result as it stays once cleared: whole when short, else its
/// tool, arguments and the items it handed out.
fn cleared_result(r: &Value) -> Value {
    if r.to_string().chars().count() <= SHORT_RESULT_CHARS {
        return r.clone();
    }
    let args = r.get("args").cloned().unwrap_or(Value::Null);
    let args_text = args.to_string();
    let mut items = Vec::new();
    items_named(r.get("result").unwrap_or(r), &mut items);
    let more = items.len().saturating_sub(CLEARED_ITEMS);
    items.truncate(CLEARED_ITEMS);
    let mut result = json!({
        "cleared": format!("{} characters", r.to_string().chars().count()),
        "items": items,
    });
    if more > 0 {
        result["more_items"] = json!(more);
    }
    if let Some(e) = r
        .get("result")
        .and_then(|x| x.get("error"))
        .or(r.get("error"))
    {
        result["error"] = json!(truncate(&e.to_string(), 200));
    }
    json!({
        "tool": r.get("tool").cloned().unwrap_or(Value::Null),
        "args": if args_text.chars().count() <= 200 { args } else { json!(truncate(&args_text, 200)) },
        "result": result,
    })
}

/// The items a result handed out: their ids and what they are called.
fn items_named(v: &Value, out: &mut Vec<Value>) {
    match v {
        Value::Object(o) => {
            if let Some(id) = o.get("id").and_then(Value::as_str) {
                let cited = id.len() > 1
                    && id.starts_with(['L', 'S', 'U', 'M', 'C', 'W'])
                    && id[1..].chars().all(|c| c.is_ascii_alphanumeric());
                if cited && !out.iter().any(|x| x["id"] == id) {
                    let name = ["title", "path", "key", "locator", "from", "name", "subject"]
                        .iter()
                        .find_map(|k| o.get(*k).and_then(Value::as_str))
                        .unwrap_or("");
                    out.push(json!({"id": id, "name": truncate(name, 80)}));
                }
            }
            o.values().for_each(|x| items_named(x, out));
        }
        Value::Array(a) => a.iter().for_each(|x| items_named(x, out)),
        _ => {}
    }
}

/// The reasoning of one step kept with the run's steps.
const THINKING_SHOWN: usize = korestra_model::MAX_STEP_THINKING_CHARS;
/// What the model wrote instead of tool calls, kept with the run's steps.
const REPLY_SHOWN: usize = 4_000;

/// Arguments that are lists or objects, written by the model as a JSON
/// STRING (`"evidence": "[{\"id\": …}]"`, seen live in almost every
/// `settle_conflict`), are the list or object they spell. Only the
/// structured keys, and inside `statements`; text fields are left alone.
fn decode_structured_args(mut args: Value) -> Value {
    const KEYS: [&str; 6] = [
        "evidence",
        "quotes",
        "ids",
        "items",
        "statements",
        "citations",
    ];
    fn decode(map: &mut serde_json::Map<String, Value>) {
        for key in KEYS {
            let Some(Value::String(text)) = map.get(key) else {
                continue;
            };
            let t = text.trim();
            if !(t.starts_with('[') || t.starts_with('{')) {
                continue;
            }
            if let Ok(v @ (Value::Array(_) | Value::Object(_))) = serde_json::from_str::<Value>(t) {
                map.insert(key.to_string(), v);
            }
        }
    }
    if let Value::Object(map) = &mut args {
        decode(map);
        if let Some(Value::Array(list)) = map.get_mut("statements") {
            for statement in list {
                if let Value::Object(m) = statement {
                    decode(m);
                }
            }
        }
    }
    args
}

#[derive(Debug, thiserror::Error)]
pub enum AgentError {
    /// Another run (or a reading pass) holds the project.
    #[error("another agent run or reading pass is running for this project")]
    Busy,
    /// A RAG conversion task is running for this project.
    #[error("{0}")]
    Locked(String),
    #[error("the project does not exist or is deleted")]
    NoProject,
    #[error("database: {0}")]
    Db(#[from] sqlx::Error),
    #[error("{0}")]
    Tools(String),
}

impl From<crate::chat::ChatError> for AgentError {
    fn from(e: crate::chat::ChatError) -> Self {
        AgentError::Tools(e.to_string())
    }
}

/// How a run is started.
#[derive(Clone)]
pub struct RunOptions {
    /// `schedule` | `manual` | `rebuild`
    pub trigger: &'static str,
    /// A standing instruction for this run (a rebuild says "start from
    /// nothing").
    pub instruction: Option<String>,
    pub max_steps: usize,
    /// Publish, at the end, proposals that conflict with nothing
    /// (`KORESTRA_AUTO_APPROVE`).
    pub auto_publish: bool,
    /// Shared mode: never beyond the links.
    pub shared: bool,
    /// Who is told, at the end, what waits in Review.
    pub notifier: Option<std::sync::Arc<dyn crate::notify::Notifier>>,
    /// Percent of the window at which the agent must compact.
    pub compact_at: usize,
    /// Start from nothing: the notes and time of earlier runs are not given
    /// (a rebuild).
    pub fresh_start: bool,
    /// Web pages; `None` offers no `web_fetch`.
    pub web: Option<std::sync::Arc<crate::web_fetch::WebFetcher>>,
}

/// What "Check conflicts again" tells the agent.
pub const VERIFY_INSTRUCTION: &str = "Check every open conflict — those listed under OPEN CONFLICTS and \
all the others (list_open_conflicts lists the next 20 until \"not_yet_listed\" is 0; there may be hundreds). \
The answer is not only in newer data: for each conflict work out what would decide it and go and get it. \
Look wherever it may be — project memory (search_memory), the references (search_sources, read_source), \
uploads, and the live tools of every connected source: the code as it is now, the specification or design \
page, the ticket that made the decision, the thread where it was discussed or announced, the pages that \
describe the current state, and the web where a public document decides it. An earlier authoritative source \
(a specification, an approved requirement, the code itself) can decide a conflict as well as a later one; two or \
more independent sources that agree are stronger than one. Decide what to search or read yourself, from what \
the two statements disagree about — start with the cheapest place likely to hold the answer, widen only if \
it does not, and do not read everything. Look in every kind of source the project has — code, tickets, pages, \
conversations — not only what changed lately. Then answer every conflict you can (settle_conflict): quote the \
item that decides it; when none does — a decision made in a conversation nobody wrote down, sources that \
disagree or are silent — decide it yourself by which source counts for what the statements are about (the \
rules under OPEN CONFLICTS) and say why. The owner should rarely have to answer one: leave a conflict to them \
only when nothing makes one side more likely than the other, and say in your summary which you left and why.";

impl RunOptions {
    /// A run started by "Check conflicts again".
    pub fn verify_conflicts() -> Self {
        Self::verify_conflicts_in(false)
    }

    pub fn verify_conflicts_in(shared: bool) -> Self {
        Self {
            instruction: Some(VERIFY_INSTRUCTION.into()),
            ..Self::from_env("verify", shared)
        }
    }

    pub fn from_env(trigger: &'static str, shared: bool) -> Self {
        Self {
            trigger,
            instruction: None,
            max_steps: max_steps_from_env(),
            auto_publish: crate::inbox::auto_approve_enabled(),
            shared,
            notifier: None,
            compact_at: compact_at_percent(),
            fresh_start: false,
            web: crate::web_fetch::WebFetcher::from_env(shared).map(std::sync::Arc::new),
        }
    }
}

pub fn max_steps_from_env() -> usize {
    crate::settings::var("KORESTRA_AGENT_MAX_STEPS")
        .and_then(|v| v.trim().parse::<usize>().ok())
        .filter(|n| *n > 0)
        .unwrap_or(DEFAULT_MAX_STEPS)
        .min(1_000)
}

/// What a run did.
#[derive(Debug, Default, Clone, Serialize)]
pub struct AgentRunReport {
    pub id: Uuid,
    /// done | stopped | failed
    pub status: String,
    pub model_calls: usize,
    pub tool_calls: usize,
    pub references_stored: usize,
    pub proposals: usize,
    pub published: usize,
    pub conflicts: usize,
    pub set_aside: usize,
    /// Items not about the project, or personal talk: counted, nothing
    /// recorded about them.
    pub ignored: usize,
    pub compactions: usize,
    pub context_peak: usize,
    /// How full the context is now (at the last step), for the Agent card.
    pub context: Option<crate::chat::ContextUse>,
    /// Open conflicts a newer source settled in this run.
    pub settled: usize,
    /// Linked sources this run could not read, and why.
    pub unreadable: Vec<String>,
    pub summary: String,
    pub notes: String,
    pub error: Option<String>,
    /// The memory document after publication, when it was rewritten.
    pub memory: Option<String>,
    /// Tokens and cost of every model call of the run.
    pub usage: crate::model_usage::Spend,
    /// More is left to read: the worker continues at once.
    pub backlog: bool,
    /// Feedback given to the owner in this run, findings included…
    pub feedback: usize,
    /// …of which findings.
    pub findings: usize,
    /// Places this run added to those the agent watches.
    pub sources_watched: usize,
}

/// The places a run may watch; only when the
/// project searches everywhere.
struct WatchState {
    /// `W…` and the place, in the order listed.
    rows: Vec<(String, crate::agent_sources::Watched)>,
    /// The number the next place gets.
    next: usize,
    /// New places added in this run.
    added: usize,
}

/// An item this run can store, cite or set aside, by its id.
enum Item {
    Live(LiveRecord),
    Stored { revision: Uuid, source: Uuid },
}

struct Run<'t, 'a> {
    pool: &'t PgPool,
    evidence: &'t korestra_storage::EvidenceStore,
    model: &'t ModelService,
    model_name: &'t str,
    /// The connection's count when the run started.
    usage_start: korestra_model::TokenUsage,
    context: RequestContext,
    project: Uuid,
    run_id: Uuid,
    agent: Agent<'t, 'a>,
    /// L id → the version it was stored at and the revision it became: an
    /// item read again after it changed is stored again, at its new version.
    stored: BTreeMap<String, (String, Uuid)>,
    /// U id → (revision, source).
    uploads: BTreeMap<String, (Uuid, Uuid)>,
    recorded: Vec<crate::conflicts::Recorded>,
    rejected: std::collections::BTreeSet<String>,
    counts: DistillReport,
    report: AgentRunReport,
    notes: Option<String>,
    step_no: i32,
    /// C id → an open conflict the agent may settle.
    open_conflicts: BTreeMap<String, Uuid>,
    /// The number the next conflict raised in this run gets (C…).
    next_conflict: usize,
    /// Open conflicts already listed to the agent in this run.
    listed_conflicts: BTreeSet<Uuid>,
    /// The texts the last checked evidence was found in:
    /// a statement's words found there are its sources'.
    evidence_texts: Vec<String>,
    /// Reads of this run that failed, by the place they named.
    failed_reads: Vec<crate::coverage::FailedRead>,
    /// Providers a read naming no place (a search) worked for in this run.
    searched_ok: BTreeSet<String>,
    /// Providers a tool of this run has touched (for the reminder before
    /// finishing).
    touched: BTreeSet<String>,
    /// The places it watches; `None` when the project reads only the
    /// owner's sources.
    watch: Option<WatchState>,
    /// Whole places it set aside in this run.
    places_set_aside: usize,
    /// Files the owner gave for this run only.
    next_files: Vec<crate::next_files::Held>,
    /// Continues already run before this one, for when those files are removed.
    continues_before: usize,
}

fn truncate(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        text.to_string()
    } else {
        let mut t: String = text.chars().take(max).collect();
        t.push('…');
        t
    }
}

/// Whether a place was read from in this run, or is named by an item read in
/// it: never a guess.
fn seen_place(
    records: &BTreeMap<String, LiveRecord>,
    looked: &[(&'static str, String)],
    place: &crate::agent_sources::Place,
) -> bool {
    use crate::agent_sources as places;
    looked
        .iter()
        .any(|(what, id)| places::looked_at(place, what, id))
        || records.values().any(|r| {
            places::covers(place, &r.key, &r.record) || {
                let mut text = String::new();
                strings_of(&r.record, &mut text);
                places::named_in(place, &text)
            }
        })
}

/// What `ignore` tells the model.
const IGNORED_NOTE: &str = "ignored: nothing about it is recorded; do not keep, propose or note it";

/// A set-aside reason saying the item is not the project's — another project,
/// unrelated, personal: such an item is ignored, not set aside.
fn off_topic(reason: &str) -> bool {
    let r = reason.to_lowercase();
    [
        "not about",
        "not related",
        "unrelated",
        "another project",
        "other project",
        "different project",
        "off-topic",
        "off topic",
        "something else",
        "nothing to do with",
        "personal",
        "gossip",
        "small talk",
        "chit-chat",
        "chitchat",
    ]
    .iter()
    .any(|w| r.contains(w))
}

fn arg(call: &ToolCall, names: &[&str]) -> String {
    names
        .iter()
        .find_map(|n| {
            call.args.get(*n).and_then(|v| {
                v.as_str()
                    .map(|s| s.trim().to_string())
                    .or_else(|| v.is_number().then(|| v.to_string()))
            })
        })
        .unwrap_or_default()
}

/// What is stored for an item read live: its record, and — when the read
/// showed it otherwise (a title line, labels, comment headers) — the text the
/// read showed, so a quote of that text is found in what is stored.
fn stored_record(rec: &LiveRecord) -> Value {
    let mut record = rec.record.clone();
    let shown = rec.shown.trim();
    if !shown.is_empty() && record.is_object() {
        let mut strings = String::new();
        strings_of(&record, &mut strings);
        if !strings.contains(shown) {
            record["read_text"] = json!(rec.shown);
        }
    }
    record
}

/// Every string in a record, for checking a quote against what was read.
fn strings_of(v: &Value, out: &mut String) {
    match v {
        Value::String(s) => {
            out.push_str(s);
            out.push('\n');
        }
        Value::Array(a) => a.iter().for_each(|x| strings_of(x, out)),
        Value::Object(o) => o.values().for_each(|x| strings_of(x, out)),
        _ => {}
    }
}

/// Estimated tokens of a conversation, as the budget counts them.
fn tokens_of(messages: &[AgentMessage]) -> usize {
    messages
        .iter()
        .map(|m| korestra_model::estimate_tokens(&m.content) + 4)
        .sum()
}

impl<'t, 'a> Run<'t, 'a> {
    /// Compact for the agent: replace the conversation with the rules and a
    /// summary built from the run's own record — its notes, what it kept,
    /// proposed and set aside, and its latest steps — bounded to a tenth of
    /// the budget.
    async fn compact_automatically(
        &mut self,
        messages: &mut Vec<AgentMessage>,
        percent: usize,
        budget: usize,
        why: &str,
    ) {
        let steps: Vec<(String, String, String)> = sqlx::query_as(
            "SELECT tool, detail, outcome FROM agent_steps
              WHERE tenant_id = $1 AND project_id = $2 AND run_id = $3 AND kind = 'tool'
              ORDER BY n DESC LIMIT $4",
        )
        .bind(self.context.tenant_id.as_uuid())
        .bind(self.project)
        .bind(self.run_id)
        .bind(SUMMARY_STEPS)
        .fetch_all(self.pool)
        .await
        .unwrap_or_default();
        let r = &self.report;
        let mut head = format!(
            "NOTES FROM EARLIER IN THIS RUN (compacted automatically by the harness at {percent}% \
             of your context window: {why}).\n\
             So far: {} reference(s) kept, {} statement(s) proposed, {} item(s) set aside.\n",
            r.references_stored, r.proposals, r.set_aside
        );
        if let Some(notes) = &self.notes {
            head.push_str(&format!("Your saved notes: {}\n", truncate(notes, 4_000)));
        }
        head.push_str("What you did (newest last):\n");
        let tail = "L ids name the same items for good; S and U ids handed out earlier in \
                    this run are still valid. Read an item again if you need its text.";
        // Writes first (what was kept, proposed, set aside), then the latest
        // reads, newest first until the bound; shown oldest first.
        let limit = (budget / 10).max(500);
        let mut room = limit
            .saturating_sub(korestra_model::estimate_tokens(&head))
            .saturating_sub(korestra_model::estimate_tokens(tail));
        let is_write = |t: &str| {
            matches!(
                t,
                "store_reference"
                    | "propose_memory"
                    | "set_aside"
                    | "ignore"
                    | "save_notes"
                    | "give_feedback"
                    | "resolve_feedback"
                    | "learn"
                    | "watch_source"
                    | "unwatch_source"
                    | "propose_loop"
                    | "close_loop"
            )
        };
        let mut chosen = vec![false; steps.len()];
        for pass_writes in [true, false] {
            for (i, (tool, detail, outcome)) in steps.iter().enumerate() {
                if chosen[i] || is_write(tool) != pass_writes {
                    continue;
                }
                let line = format!(
                    "- {tool} {} → {}\n",
                    truncate(detail, 200),
                    truncate(outcome, 160)
                );
                let cost = korestra_model::estimate_tokens(&line);
                if cost > room {
                    continue;
                }
                room -= cost;
                chosen[i] = true;
            }
        }
        let mut body = String::new();
        for (i, (tool, detail, outcome)) in steps.iter().enumerate().rev() {
            if chosen[i] {
                body.push_str(&format!(
                    "- {tool} {} → {}\n",
                    truncate(detail, 200),
                    truncate(outcome, 160)
                ));
            }
        }
        let summary = withhold_secret_lines(&format!("{head}{body}{tail}")).0;
        let system = messages[0].clone();
        *messages = vec![
            system,
            AgentMessage {
                parts: Vec::new(),
                role: "user".into(),
                content: summary,
            },
        ];
        self.report.compactions += 1;
        self.step_record(
            "compact",
            "compact",
            "",
            &format!("compacted automatically at {percent}% ({why})"),
        )
        .await;
    }

    async fn step_record(&mut self, kind: &str, tool: &str, detail: &str, outcome: &str) {
        self.step_record_as(kind, tool, detail, outcome, 600).await
    }

    /// A step whose text is the point of it (the model's reasoning, or what
    /// it wrote instead of a tool call): kept up to `limit` characters.
    async fn step_record_long(&mut self, kind: &str, text: &str, outcome: &str, limit: usize) {
        self.step_record_as(kind, "", text.trim(), outcome, limit)
            .await
    }

    async fn step_record_as(
        &mut self,
        kind: &str,
        tool: &str,
        detail: &str,
        outcome: &str,
        limit: usize,
    ) {
        self.step_no += 1;
        crate::logfile::agent_info(
            &self.run_id.to_string(),
            &format!(
                "step {} {}{}{}{}",
                self.step_no,
                kind,
                if tool.is_empty() {
                    String::new()
                } else {
                    format!(" {tool}")
                },
                if detail.is_empty() {
                    String::new()
                } else {
                    format!(" {}", one_line(&withhold_secret_lines(detail).0, 160))
                },
                if outcome.is_empty() {
                    String::new()
                } else {
                    format!(" → {}", one_line(outcome, 200))
                }
            ),
        );
        let _ = sqlx::query(
            "INSERT INTO agent_steps (tenant_id, project_id, run_id, n, kind, tool, detail, outcome, at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, NOW())",
        )
        .bind(self.context.tenant_id.as_uuid())
        .bind(self.project)
        .bind(self.run_id)
        .bind(self.step_no)
        .bind(kind)
        .bind(tool)
        .bind(truncate(&withhold_secret_lines(detail).0, limit))
        .bind(truncate(outcome, 600))
        .execute(self.pool)
        .await;
    }

    async fn save_progress(&mut self, status: &str, finished: bool) {
        self.report.usage =
            crate::model_usage::Spend::of(self.model, self.model_name, &self.usage_start);
        let _ = crate::model_usage::record_run(
            self.pool,
            *self.context.tenant_id.as_uuid(),
            self.run_id,
            &self.report.usage,
        )
        .await;
        let r = &self.report;
        let _ = sqlx::query(
            "UPDATE agent_runs
                SET status = $4, model_calls = $5, tool_calls = $6, references_stored = $7,
                    proposals = $8, published = $9, conflicts = $10, set_aside = $11,
                    compactions = $12, context_peak = $13, summary = $14,
                    notes = COALESCE($15, notes), error = $16,
                    finished_at = CASE WHEN $17 THEN NOW() ELSE finished_at END,
                    backlog = $18, context = COALESCE($19, context)
              WHERE tenant_id = $1 AND project_id = $2 AND id = $3",
        )
        .bind(self.context.tenant_id.as_uuid())
        .bind(self.project)
        .bind(self.run_id)
        .bind(status)
        .bind(r.model_calls as i32)
        .bind(r.tool_calls as i32)
        .bind(r.references_stored as i32)
        .bind(r.proposals as i32)
        .bind(r.published as i32)
        .bind(r.conflicts as i32)
        .bind(r.set_aside as i32)
        .bind(r.compactions as i32)
        .bind(r.context_peak as i32)
        .bind(&r.summary)
        .bind(self.notes.as_deref())
        .bind(r.error.as_deref())
        .bind(finished)
        .bind(r.backlog && r.status != "failed")
        .bind(r.context.map(|c| serde_json::json!(c)))
        .execute(self.pool)
        .await;
    }

    fn item(&self, id: &str) -> Option<Item> {
        if let Some(rec) = self.agent.records.get(id) {
            return Some(match self.stored.get(id) {
                Some((version, rev)) if *version == rec.version => Item::Stored {
                    revision: *rev,
                    source: rec.source,
                },
                _ => Item::Live(rec.clone()),
            });
        }
        if let Some((rev, source)) = self.uploads.get(id) {
            return Some(Item::Stored {
                revision: *rev,
                source: *source,
            });
        }
        None
    }

    /// Record an item read live as a revision (the evidence ledger), mark it
    /// kept, and index it. Idempotent for the same item and version.
    /// `evidence`: recorded only because a proposed statement cites it.
    async fn store_live(
        &mut self,
        id: &str,
        rec: &LiveRecord,
        why: &str,
        evidence: bool,
    ) -> Result<Uuid, String> {
        let tenant = *self.context.tenant_id.as_uuid();
        // An item holding personal talk is not kept as a reference;
        // one a project fact quotes from is
        // recorded as that fact's evidence only, never searched.
        let personal = crate::personal_talk::why_personal(&rec.shown)
            .or_else(|| crate::personal_talk::why_personal(&rec.title));
        if let (Some(talk), false) = (&personal, evidence) {
            return Err(crate::personal_talk::refusal("kept", talk));
        }
        let bytes = serde_json::to_vec(&stored_record(rec)).map_err(|e| e.to_string())?;
        let (safe, _) = withhold_secret_lines(&String::from_utf8_lossy(&bytes));
        if korestra_model::contains_secret_shape(&safe) {
            return Err("withheld: it looks like it holds a credential".into());
        }
        let hash = hex::encode(sha2::Sha256::digest(&bytes));
        let version = if rec.version.trim().is_empty() {
            format!("sha256:{hash}")
        } else {
            rec.version.clone()
        };
        let object = self.evidence.put(&bytes).map_err(|e| format!("{e:?}"))?;
        let mut metadata = json!({"provider": rec.provider, "title": rec.title, "stored_by": "agent",
                                  "run": self.run_id});
        // A link to the original, so a kept item is opened from an answer.
        if rec.provider != "web" {
            let given = rec.record["url"]
                .as_str()
                .filter(|u| u.starts_with("https://") || u.starts_with("http://"))
                .map(String::from);
            if let Some(url) = given.or_else(|| self.agent.live_url(&rec.key)) {
                metadata["evidence_url"] = json!(url);
            }
        }
        if rec.provider == "mcp" {
            // A kept MCP server answer is a revision of the project's "MCP
            // servers" source, made on first keep.
            crate::mcp_servers::ensure_mcp_source(self.pool, tenant, self.project)
                .await
                .map_err(|e| e.to_string())?;
        }
        if rec.provider == "web" {
            // A kept web page is a revision of the project's "Web pages"
            // source, made on first keep.
            crate::web_fetch::ensure_web_source(self.pool, tenant, self.project)
                .await
                .map_err(|e| e.to_string())?;
            metadata["evidence_url"] = rec.record["url"].clone();
        }
        let inserted: Option<Uuid> = sqlx::query_scalar(
            r#"
            INSERT INTO source_revisions (tenant_id, project_id, source_id, id, native_version,
                                          item_ref, content_hash, observed_timestamp, object_ref,
                                          metadata, created_at)
            VALUES ($1, $2, $3, $4, $5, $6, $7, NOW(), $8, $9, NOW())
            ON CONFLICT (tenant_id, project_id, source_id, item_ref, native_version) DO NOTHING
            RETURNING id
            "#,
        )
        .bind(tenant)
        .bind(self.project)
        .bind(rec.source)
        .bind(Uuid::new_v4())
        .bind(&version)
        .bind(&rec.key)
        .bind(&hash)
        .bind(object.as_str())
        .bind(metadata)
        .fetch_optional(self.pool)
        .await
        .map_err(|e| e.to_string())?;
        let revision = match inserted {
            Some(r) => r,
            None => sqlx::query_scalar(
                "SELECT id FROM source_revisions WHERE tenant_id = $1 AND project_id = $2
                    AND source_id = $3 AND item_ref = $4 AND native_version = $5",
            )
            .bind(tenant)
            .bind(self.project)
            .bind(rec.source)
            .bind(&rec.key)
            .bind(&version)
            .fetch_one(self.pool)
            .await
            .map_err(|e| e.to_string())?,
        };
        if personal.is_none() {
            self.keep(revision, rec.source, why).await?;
        }
        self.stored
            .insert(id.to_string(), (rec.version.clone(), revision));
        Ok(revision)
    }

    async fn keep(&mut self, revision: Uuid, source: Uuid, why: &str) -> Result<(), String> {
        let tenant = *self.context.tenant_id.as_uuid();
        let fresh = sqlx::query(
            "INSERT INTO agent_kept (tenant_id, project_id, revision_id, source_id, run_id, why, kept_at)
             VALUES ($1, $2, $3, $4, $5, $6, NOW())
             ON CONFLICT (tenant_id, project_id, revision_id) DO NOTHING",
        )
        .bind(tenant)
        .bind(self.project)
        .bind(revision)
        .bind(source)
        .bind(self.run_id)
        .bind(truncate(why, 300))
        .execute(self.pool)
        .await
        .map_err(|e| e.to_string())?
        .rows_affected();
        if fresh > 0 {
            self.report.references_stored += 1;
        }
        crate::reference_index::index_pending(self.pool, self.evidence, tenant, self.project, 50)
            .await
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    async fn store_reference(&mut self, call: &ToolCall) -> Result<Value, String> {
        let why = arg(call, &["why", "reason"]);
        // Many at once: the whole items, none repeated by the model.
        if let Some(ids) = call.args.get("ids").and_then(|v| v.as_array()) {
            let mut stored = Vec::new();
            let mut refused = Vec::new();
            for id in ids.iter().filter_map(|v| v.as_str()).take(50) {
                match self.store_one(id, &why).await {
                    Ok(_) => stored.push(id.to_string()),
                    Err(e) => refused.push(json!({"id": id, "error": e})),
                }
            }
            return Ok(json!({"stored": stored, "refused": refused}));
        }
        let id = arg(call, &["id", "item", "ref"]);
        self.store_one(&id, &why).await
    }

    /// Fetch items through the read tools and keep them, handing the model
    /// back only what was kept.
    async fn store_items(&mut self, call: &ToolCall) -> Result<Value, String> {
        let items: Vec<Value> = match call.args.get("items") {
            Some(Value::Array(a)) => a.clone(),
            Some(v @ Value::Object(_)) => vec![v.clone()],
            _ => return Err("items is required: [{\"confluence_page\": \"123\"}, …]".into()),
        };
        let why = Some(arg(call, &["why", "reason"]))
            .filter(|w| !w.is_empty())
            .unwrap_or_else(|| "kept whole without reading".into());
        let mut out = Vec::new();
        for item in items.iter().take(20) {
            let text = |k: &str| match item.get(k) {
                Some(Value::String(v)) => v.trim_start_matches('#').to_string(),
                Some(Value::Number(n)) => n.to_string(),
                _ => String::new(),
            };
            let (tool, args) = if !text("confluence_page").is_empty() {
                (
                    "confluence_read_page",
                    json!({"id": text("confluence_page")}),
                )
            } else if !text("jira_issue").is_empty() {
                ("jira_read_issue", json!({"key": text("jira_issue")}))
            } else if !text("github_file").is_empty() {
                (
                    "github_read_file",
                    json!({"path": text("github_file"), "repo": text("repo")}),
                )
            } else if !text("github_issue").is_empty() {
                (
                    "github_read_issue",
                    json!({"number": text("github_issue"), "repo": text("repo")}),
                )
            } else if !text("github_pull_request").is_empty() {
                (
                    "github_read_pull_request",
                    json!({"number": text("github_pull_request"), "repo": text("repo")}),
                )
            } else if !text("github_commit").is_empty() {
                (
                    "github_read_commit",
                    json!({"sha": text("github_commit"), "repo": text("repo")}),
                )
            } else if !text("slack_thread").is_empty() {
                (
                    "slack_read_thread",
                    json!({"ts": text("slack_thread"), "channel": text("channel"), "after": text("after")}),
                )
            } else if !text("slack_channel").is_empty() {
                (
                    "slack_read_channel",
                    json!({"channel": text("slack_channel"), "limit": item.get("limit").cloned().unwrap_or(json!(50)), "before": text("before")}),
                )
            } else if !text("google_drive_file").is_empty() {
                ("drive_read_file", json!({"id": text("google_drive_file")}))
            } else if !text("google_chat_thread").is_empty() {
                (
                    "gchat_read_thread",
                    json!({"space": text("space"), "thread": text("google_chat_thread"), "page": text("page")}),
                )
            } else if !text("google_chat_space").is_empty() {
                (
                    "gchat_read_space",
                    json!({"space": text("google_chat_space"), "before": text("before"), "since": text("since")}),
                )
            } else {
                out.push(json!({"item": item, "error": "name one of confluence_page, jira_issue, github_file, github_issue, github_pull_request, github_commit, slack_thread, slack_channel, google_drive_file, google_chat_space, google_chat_thread"}));
                continue;
            };
            let touched = match tool.split('_').next() {
                Some("drive") => Some("google_drive"),
                Some("gchat") => Some("google_chat"),
                other => other,
            };
            if let Some(p) = touched {
                self.touched.insert(p.to_string());
            }
            let before: BTreeSet<String> = self.agent.records.keys().cloned().collect();
            let read = self
                .agent
                .run(&ToolCall {
                    tool: tool.into(),
                    args,
                })
                .await
                .map_err(|e| e.to_string())?;
            if let Some(e) = read["result"].get("error").and_then(|e| e.as_str()) {
                out.push(json!({"item": item, "error": e}));
                continue;
            }
            // The items this read handed out: new ones, and ones read earlier
            // in the run (a read again returns the same id).
            let mut ids: BTreeSet<String> = self
                .agent
                .records
                .keys()
                .filter(|id| !before.contains(*id))
                .cloned()
                .collect();
            collect_item_ids(&read["result"], &mut ids);
            let fresh: Vec<(String, LiveRecord)> = ids
                .iter()
                .filter_map(|id| self.agent.records.get(id).map(|r| (id.clone(), r.clone())))
                .collect();
            let mut kept = Vec::new();
            for (id, rec) in fresh {
                match self.store_live(&id, &rec, &why, false).await {
                    Ok(_) => kept.push(json!({
                        "id": id,
                        "title": truncate(&rec.title, 120),
                        "characters": rec.record.to_string().chars().count(),
                    })),
                    Err(e) => kept.push(json!({"id": id, "error": e})),
                }
            }
            let mut stored = json!({"item": item, "stored": kept});
            // A Slack page: where the next one starts, as store_items items.
            if let Some(more) = read["result"].get("more").and_then(|m| m.as_array()) {
                stored["more"] = more
                    .iter()
                    .map(|page| match tool {
                        "slack_read_thread" => json!({
                            "slack_thread": page["ts"], "channel": page["channel"], "after": page["after"],
                        }),
                        _ => json!({
                            "slack_channel": page["channel"], "limit": page["limit"], "before": page["before"],
                        }),
                    })
                    .collect();
            } else if let Some(more) = read["result"].get("more").filter(|m| m.is_object()) {
                // A Google Chat page: where the next one starts.
                stored["more"] = match tool {
                    "gchat_read_thread" => json!([{
                        "google_chat_thread": more["thread"], "space": more["space"], "page": more["page"],
                    }]),
                    "gchat_read_space" => json!([{
                        "google_chat_space": more["space"], "before": more["before"],
                    }]),
                    _ => Value::Null,
                };
            }
            out.push(stored);
        }
        Ok(json!({"stored_items": out}))
    }

    async fn store_one(&mut self, id: &str, why: &str) -> Result<Value, String> {
        let id = id.trim().to_string();
        if crate::next_files::find(&self.next_files, &id).is_some() {
            return Err(format!(
                "{id} is a file given for this run only: it is not kept as a reference"
            ));
        }
        if id.starts_with('S') && self.agent.excerpts.contains_key(&id) {
            return Ok(json!({"stored": id, "note": "already a reference"}));
        }
        match self.item(&id) {
            Some(Item::Live(rec)) => {
                let revision = self.store_live(&id, &rec, why, false).await?;
                Ok(json!({"stored": id, "reference": revision.to_string()[..8]}))
            }
            Some(Item::Stored { revision, source }) => {
                // Recorded as a fact's evidence only: personal talk is not
                // kept as a reference.
                if let Some(talk) = self.agent.records.get(&id).and_then(|r| {
                    crate::personal_talk::why_personal(&r.shown)
                        .or_else(|| crate::personal_talk::why_personal(&r.title))
                }) {
                    return Err(crate::personal_talk::refusal("kept", &talk));
                }
                self.keep(revision, source, why).await?;
                Ok(json!({"stored": id}))
            }
            None => Err(format!(
                "{id:?} is not an item read in this run (L…, U…) — read it first"
            )),
        }
    }

    /// The revision an evidence id stands for, and the texts quotes are
    /// checked against: the item as recorded, and as its read showed it.
    async fn evidence_of(&mut self, id: &str) -> Result<(Uuid, String, Vec<String>), String> {
        if let Some(file) = crate::next_files::find(&self.next_files, id).cloned() {
            if file.role != "evidence" {
                return Err(format!(
                    "{id} is context for this run, not a source: do not quote it or propose memory \
                     from it"
                ));
            }
            let (shown, _) = withhold_secret_lines(&file.text);
            return Ok((
                file.id,
                format!("file for this run only: {}", file.filename),
                vec![file.text, shown],
            ));
        }
        if let Some((rev, locator, _)) = self.agent.excerpts.get(id).cloned() {
            let text = self.revision_text(rev).await?;
            return Ok((rev, locator, vec![text]));
        }
        match self.item(id) {
            Some(Item::Live(rec)) => {
                let revision = self
                    .store_live(id, &rec, "cited by a proposed statement", true)
                    .await?;
                let mut text = revision_text(&rec.record).unwrap_or_default();
                text.push('\n');
                strings_of(&rec.record, &mut text);
                let locator = format!("{} {}", rec.provider, rec.title);
                Ok((revision, locator, vec![text, rec.shown]))
            }
            Some(Item::Stored { revision, source }) => {
                // Personal talk stays evidence only.
                let personal = self.agent.records.get(id).is_some_and(|r| {
                    crate::personal_talk::why_personal(&r.shown).is_some()
                        || crate::personal_talk::why_personal(&r.title).is_some()
                });
                if !personal {
                    self.keep(revision, source, "cited by a proposed statement")
                        .await?;
                }
                let mut texts = vec![self.revision_text(revision).await?];
                // An item read live and already stored keeps its own name;
                // what this run's read showed is the same version of it (one
                // stored before reads were kept with it lacks that text).
                let locator = match self.agent.records.get(id) {
                    Some(rec) => {
                        texts.push(rec.shown.clone());
                        format!("{} {}", rec.provider, rec.title)
                    }
                    None => format!("upload {id}"),
                };
                Ok((revision, locator, texts))
            }
            None => Err(format!("{id:?} is not an item read in this run")),
        }
    }

    async fn revision_text(&self, revision: Uuid) -> Result<String, String> {
        let object: Option<Option<String>> = sqlx::query_scalar(
            "SELECT object_ref FROM source_revisions
              WHERE tenant_id = $1 AND project_id = $2 AND id = $3",
        )
        .bind(self.context.tenant_id.as_uuid())
        .bind(self.project)
        .bind(revision)
        .fetch_optional(self.pool)
        .await
        .map_err(|e| e.to_string())?;
        let record = object
            .flatten()
            .and_then(|o| self.evidence.get_by_str(&o).ok())
            .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
            .unwrap_or_default();
        let mut text = revision_text(&record).unwrap_or_default();
        text.push('\n');
        strings_of(&record, &mut text);
        Ok(text)
    }

    /// The quotes a call cites, each checked character for character
    /// against the item it names (which is kept as a reference).
    async fn checked_evidence(&mut self, call: &ToolCall) -> Result<Vec<EvidenceRef>, String> {
        let mut refs = Vec::new();
        self.evidence_texts.clear();
        for (id, quote) in evidence_entries(&call.args)? {
            let (revision, locator, texts) = self.evidence_of(&id).await?;
            self.evidence_texts.extend(texts.iter().cloned());
            let texts: Vec<&str> = texts.iter().map(String::as_str).collect();
            let quote = crate::quote_match::find_quote(&texts, &quote).map_err(|why| {
                format!(
                    "the quote is not in {id} exactly as written; copy it character for \
                     character: {why}"
                )
            })?;
            if quote.trim().len() < 8 {
                return Err(format!(
                    "the quote from {id} is too short ({quote:?}; at least 8 characters): quote \
                     the whole line or sentence of {id} it is in"
                ));
            }
            // Korestra's own words copied into the item:
            // marked, so its statement waits for a person.
            let own_words = match texts.iter().find(|t| t.contains(quote.as_str())) {
                Some(text) => crate::own_words::evidence_origin(
                    self.pool,
                    self.evidence,
                    *self.context.tenant_id.as_uuid(),
                    self.project,
                    Some(revision),
                    text,
                    &quote,
                )
                .await
                .map_err(|e| e.to_string())?,
                None => None,
            };
            refs.push(EvidenceRef {
                revision_id: revision.to_string(),
                locator,
                quote,
                own_words,
            });
        }
        Ok(refs)
    }

    /// The next page of open conflicts, or those about a query: each gets
    /// a C number that `settle_conflict` accepts.
    async fn list_open_conflicts(&mut self, call: &ToolCall) -> Result<Value, String> {
        let query = arg(call, &["query"]);
        let (page, more) = open_conflicts(
            self.pool,
            *self.context.tenant_id.as_uuid(),
            self.project,
            &self.listed_conflicts,
            &query,
            CONFLICTS_PER_PAGE,
        )
        .await
        .map_err(|e| e.to_string())?;
        let mut out = Vec::new();
        for (id, line) in page {
            let key = format!("C{}", self.next_conflict);
            self.next_conflict += 1;
            self.listed_conflicts.insert(id);
            self.open_conflicts.insert(key.clone(), id);
            out.push(json!({"conflict": key, "text": line}));
        }
        let mut result = json!({"conflicts": out, "not_yet_listed": more});
        if out_is_empty(&result) {
            result["note"] = json!("no other open conflict is waiting to be listed");
        }
        Ok(result)
    }

    /// Answer an open conflict from an item that decides it; the ledger
    /// checks and applies it (`crate::inbox::settle_from_source`).
    async fn settle_conflict(&mut self, call: &ToolCall) -> Result<Value, String> {
        let key = arg(call, &["conflict", "id"]);
        let Some(&proposal) = self.open_conflicts.get(&key) else {
            return Err(format!(
                "{key:?} is not one of the open conflicts listed for you"
            ));
        };
        let answer = arg(call, &["answer", "decision"]).to_lowercase();
        let why = arg(call, &["why", "reason"]);
        if why.trim().len() < 4 {
            return Err("say why this item decides it".into());
        }
        // No evidence: judged by which source counts;
        // the side kept keeps its own.
        let given = ["evidence", "quotes"]
            .iter()
            .any(|k| call.args.get(*k).is_some_and(|v| !v.is_null()));
        let refs = if given {
            self.checked_evidence(call).await?
        } else {
            Vec::new()
        };
        if let Some(words) = refs.iter().find_map(|r| r.own_words.as_deref()) {
            return Err(format!(
                "a quote is {product_name}'s own words ({words}) copied into that item: it cannot settle a \
                 conflict. Quote the original source, or leave the conflict for the owner.", product_name = korestra_domain::PRODUCT
            ));
        }
        if refs
            .iter()
            .any(|r| korestra_model::contains_secret_shape(&r.quote))
        {
            return Err("withheld: a quote looks like a credential".into());
        }
        let source = refs.first().map(|r| r.locator.clone()).unwrap_or_default();
        self.refresh_recorded().await?;
        let settled = crate::inbox::settle_from_source(
            self.pool,
            *self.context.tenant_id.as_uuid(),
            self.project,
            *self.context.principal_id.as_uuid(),
            proposal,
            crate::inbox::Settlement {
                answer,
                source,
                evidence: refs,
                why: withhold_secret_lines(&why).0,
            },
        )
        .await
        .map_err(|e| e.to_string())?;
        settled?;
        self.report.settled += 1;
        self.open_conflicts.remove(&key);
        // What is recorded or waiting changed: a refused statement must not
        // be compared with again (seen live: it raised two false conflicts).
        self.recorded = crate::conflicts::load_recorded(
            self.pool,
            *self.context.tenant_id.as_uuid(),
            self.project,
        )
        .await
        .map_err(|e| e.to_string())?;
        Ok(json!({"settled": key,
                  "outcome": "the conflict is answered; the owner is told once and can reopen it"}))
    }

    /// What is recorded and waiting, and what the owner rejected, as they
    /// are now: another run, a Submit or a chat correction may have changed
    /// them since this run started.
    async fn refresh_recorded(&mut self) -> Result<(), String> {
        let tenant = *self.context.tenant_id.as_uuid();
        self.recorded = crate::conflicts::load_recorded(self.pool, tenant, self.project)
            .await
            .map_err(|e| e.to_string())?;
        self.rejected = crate::inbox::rejected_keys(self.pool, tenant, self.project)
            .await
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    /// `propose_memory {"statements": [...]}`: each checked and proposed on
    /// its own, as if it were its own call.
    async fn propose_batch(&mut self, call: &ToolCall) -> Result<Value, String> {
        let Some(list) = call.args.get("statements").and_then(Value::as_array) else {
            return Err("statements must be a list of statements".into());
        };
        if list.is_empty() {
            return Err("statements is empty".into());
        }
        // Validate every statement first, then classify and queue all valid
        // statements in ONE batched model call instead of up to MAX_BATCH
        // separate uncached conflict-classification calls.
        let mut results: Vec<Option<Value>> = vec![None; list.len()];
        let mut valid_indices: Vec<usize> = Vec::new();
        let mut fresh_batch: Vec<crate::conflicts::Fresh> = Vec::new();
        for (i, item) in list.iter().enumerate() {
            if i >= MAX_BATCH {
                results[i] =
                    Some(json!({"error": format!("at most {MAX_BATCH} statements a call")}));
                continue;
            }
            let one = ToolCall {
                tool: "propose_memory".into(),
                args: item.clone(),
            };
            match self.prepare_proposal(&one).await {
                Ok(fresh) => {
                    valid_indices.push(i);
                    fresh_batch.push(fresh);
                }
                Err(e) => results[i] = Some(json!({"error": e})),
            }
        }
        if !fresh_batch.is_empty() {
            let outcomes = self.commit_proposals(fresh_batch).await?;
            for (idx, outcome) in valid_indices.into_iter().zip(outcomes) {
                results[idx] = Some(json!({"outcome": outcome}));
            }
        }
        let out: Vec<Value> = results
            .into_iter()
            .map(|v| v.unwrap_or_else(|| json!({"error": "internal batch error"})))
            .collect();
        Ok(json!({"results": out}))
    }

    /// Feedback for the owner.
    async fn give_feedback(&mut self, call: &ToolCall) -> Result<Value, String> {
        use crate::agent_feedback as fb;
        let resolve_id = arg(call, &["id", "feedback_id"]);
        let resolve_status = arg(call, &["status", "resolve"]);
        if !resolve_id.is_empty() && !resolve_status.is_empty() {
            return self.resolve_feedback(call).await;
        }
        let kind = fb::normal_kind(&arg(call, &["kind", "type"]))?;
        let finding = kind == "finding";
        let (given, cap) = if finding {
            (self.report.findings, fb::MAX_FINDINGS_PER_RUN)
        } else {
            (
                self.report.feedback - self.report.findings,
                fb::MAX_FEEDBACK_PER_RUN,
            )
        };
        if given >= cap {
            return Err(if finding {
                format!("at most {cap} findings a run")
            } else {
                format!("at most {cap} pieces of feedback a run besides findings")
            });
        }
        let items = self.agent.feedback_items(&fb::item_ids(&call.args));
        let (id, times) = fb::give(
            self.pool,
            *self.context.tenant_id.as_uuid(),
            self.project,
            fb::Giver::Run(self.run_id),
            &kind,
            &arg(call, &["text", "feedback", "message"]),
            &arg(call, &["target", "about"]),
            items,
        )
        .await?;
        self.report.feedback += 1;
        if finding {
            self.report.findings += 1;
        }
        Ok(json!({"id": id, "recorded": true, "times": times,
                  "outcome": if times > 1 { format!("given {times} times") } else { "recorded".into() }}))
    }

    async fn list_feedback(&self, call: &ToolCall) -> Result<Value, String> {
        let kind = arg(call, &["kind", "type"]);
        let items = crate::agent_feedback::list_open(
            self.pool,
            *self.context.tenant_id.as_uuid(),
            self.project,
            if kind.is_empty() { None } else { Some(&kind) },
        )
        .await?;
        Ok(json!({"feedback": items, "open": items.len()}))
    }

    async fn resolve_feedback(&self, call: &ToolCall) -> Result<Value, String> {
        let raw_id = arg(call, &["id", "feedback_id"]);
        let id = Uuid::parse_str(raw_id.trim())
            .map_err(|_| format!("{raw_id:?} is not a valid feedback uuid"))?;
        let status = arg(call, &["status", "resolve"]);
        let status = if status.is_empty() { "done" } else { &status };
        crate::agent_feedback::resolve(
            self.pool,
            *self.context.tenant_id.as_uuid(),
            self.project,
            id,
            status,
            None,
        )
        .await
    }

    /// The places it watches: `watch_source`,
    /// `unwatch_source`, `list_watched_sources`.
    async fn watch_tool(&mut self, call: &ToolCall) -> Result<Value, String> {
        use crate::agent_sources as places;
        let tenant = *self.context.tenant_id.as_uuid();
        let Some(watch) = self.watch.as_mut() else {
            return Err(places::NOT_EVERYWHERE.into());
        };
        let number = |k: &str| {
            call.args.get(k).and_then(|v| {
                v.as_i64()
                    .or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))
            })
        };
        match call.tool.as_str() {
            "list_watched_sources" => {
                let query = arg(call, &["query"]).to_lowercase();
                let offset = number("offset").unwrap_or(0).max(0) as usize;
                let now = chrono::Utc::now();
                let matching: Vec<Value> = watch
                    .rows
                    .iter()
                    .filter(|(_, w)| {
                        query.is_empty()
                            || format!("{} {} {}", w.place.label, w.place.url, w.why)
                                .to_lowercase()
                                .contains(&query)
                    })
                    .map(|(id, w)| json!({"source": id, "place": w.line(now)}))
                    .collect();
                let total = matching.len();
                let page: Vec<Value> = matching
                    .into_iter()
                    .skip(offset)
                    .take(places::LISTED)
                    .collect();
                let next = offset + page.len();
                Ok(json!({"sources": page, "total": total,
                          "more": (next < total).then_some(next)}))
            }
            "unwatch_source" => {
                let key = arg(call, &["source", "id"]);
                let why = truncate(&arg(call, &["why", "reason"]), 300);
                let Some(at) = watch
                    .rows
                    .iter()
                    .position(|(id, _)| id.eq_ignore_ascii_case(&key))
                else {
                    return Err(format!(
                        "{key:?} is not a place you watch (a W… id from SOURCES YOU WATCH or \
                         list_watched_sources)"
                    ));
                };
                if why.trim().is_empty() {
                    return Err("say why it no longer matters (\"why\")".into());
                }
                let (_, w) = watch.rows.remove(at);
                places::unwatch(self.pool, tenant, self.project, w.id, self.run_id, &why)
                    .await
                    .map_err(|e| e.to_string())?;
                Ok(json!({"dropped": true,
                          "outcome": format!("no longer watching {}", w.place.label)}))
            }
            _ => {
                let why = truncate(&arg(call, &["why", "reason"]), 500);
                let every = number("check_every_days")
                    .or_else(|| number("every_days"))
                    .map(|n| n.clamp(1, 90) as i32);
                let whole = call
                    .args
                    .get("whole")
                    .and_then(Value::as_bool)
                    .unwrap_or(true);
                let item = arg(call, &["id", "item"]);
                let source = arg(call, &["source"]);
                let path = arg(call, &["path", "folder"]);
                let by_key = |key: &str| {
                    watch
                        .rows
                        .iter()
                        .find(|(k, _)| k.eq_ignore_ascii_case(key))
                        .map(|(_, w)| w.clone())
                };
                // A place already watched takes a new reason or interval with
                // nothing read from it in this run: a quiet one is slowed down
                // (the agent's feedback).
                let (place, watched) = if !source.is_empty() {
                    let Some(w) = by_key(&source) else {
                        return Err(format!(
                            "{source:?} is not a place you watch (a W… id from SOURCES YOU WATCH \
                             or list_watched_sources)"
                        ));
                    };
                    (w.place.clone(), Some(w))
                } else if let Some(w) = by_key(&item) {
                    (w.place.clone(), Some(w))
                } else {
                    let place = if item.is_empty() {
                        places::place_from_url(&arg(call, &["url", "link"]))?
                    } else {
                        let Some(rec) = self.agent.records.get(&item) else {
                            return Err(format!(
                                "{item:?} is not an item you read in this run (an L… id)"
                            ));
                        };
                        places::place_from_record(
                            &rec.key,
                            &rec.record,
                            whole,
                            Some(path.as_str()).filter(|p| !p.trim().is_empty()),
                            self.agent.live_url(&rec.key),
                        )?
                    }
                    .named(&arg(call, &["name", "title"]));
                    let watched = watch
                        .rows
                        .iter()
                        .find(|(_, w)| places::same_place(&w.place, &place))
                        .map(|(_, w)| w.clone());
                    (place, watched)
                };
                let why = match &watched {
                    Some(w) if why.trim().chars().count() < 3 => w.why.clone(),
                    _ => why,
                };
                if why.trim().chars().count() < 3 {
                    return Err("say why this place matters to the project (\"why\")".into());
                }
                let every = every
                    .or(watched.as_ref().map(|w| w.every_days))
                    .unwrap_or(places::DEFAULT_EVERY_DAYS);
                if watched.is_none() && !seen_place(&self.agent.records, &self.agent.looked, &place)
                {
                    return Err(format!(
                        "you did not read, list or search anything in {} or anything that names \
                         it in this run: look at it first",
                        place.label
                    ));
                }
                let (id, outcome) = places::watch(
                    self.pool,
                    tenant,
                    self.project,
                    self.run_id,
                    &place,
                    &why,
                    every,
                    watch.added < places::MAX_NEW_PER_RUN,
                )
                .await?;
                if outcome == "added" {
                    watch.added += 1;
                    self.report.sources_watched += 1;
                }
                let key = match watch.rows.iter_mut().find(|(_, w)| w.id == id) {
                    Some((key, w)) => {
                        w.why = why;
                        w.every_days = every;
                        key.clone()
                    }
                    None => {
                        let key = format!("W{}", watch.next);
                        watch.next += 1;
                        watch.rows.push((
                            key.clone(),
                            places::Watched {
                                id,
                                place: place.clone(),
                                why,
                                every_days: every,
                                last_checked_at: None,
                                times_checked: 0,
                            },
                        ));
                        key
                    }
                };
                Ok(json!({"source": key, "added": outcome == "added",
                          "outcome": format!("{outcome}: {}", place.label)}))
            }
        }
    }

    /// Rewrite what the project learned.
    async fn learn(&mut self, call: &ToolCall) -> Result<Value, String> {
        let field = |k: &str| {
            call.args
                .get(k)
                .and_then(Value::as_str)
                .map(str::to_string)
                .filter(|t| !t.trim().is_empty())
        };
        let (answering, collecting) = (field("answering"), field("collecting"));
        if answering.is_none() && collecting.is_none() {
            return Err("give \"answering\", \"collecting\" or both".into());
        }
        crate::agent_feedback::learn(
            self.pool,
            *self.context.tenant_id.as_uuid(),
            self.project,
            Some(self.run_id),
            answering.as_deref(),
            collecting.as_deref(),
        )
        .await
        .map_err(|e| e.to_string())?;
        Ok(json!({"saved": true}))
    }

    async fn prepare_proposal(
        &mut self,
        call: &ToolCall,
    ) -> Result<crate::conflicts::Fresh, String> {
        let statement = arg(call, &["statement", "text", "fact"]);
        if statement.len() < 8 {
            return Err("a statement is required".into());
        }
        let kind = {
            let k = arg(call, &["kind", "type"]).to_lowercase();
            if k.is_empty() {
                // Omitted kind never silently escalates to a binding decision.
                "assumption".to_string()
            } else if KINDS.contains(&k.as_str()) {
                k
            } else {
                return Err(format!("kind must be one of {}", KINDS.join(", ")));
            }
        };
        let modality = {
            let m = arg(call, &["modality"]).to_lowercase();
            match m.as_str() {
                "asserted" | "tentative" => m,
                "" => match kind.as_str() {
                    "assumption" | "proposal" => "tentative".to_string(),
                    _ => "asserted".to_string(),
                },
                _ => return Err("modality must be \"asserted\" or \"tentative\"".into()),
            }
        };
        let scope = call.args.get("scope").and_then(|v| match v {
            Value::Object(map) if !map.is_empty() => Some(Value::Object(map.clone())),
            Value::String(s) if !s.trim().is_empty() => Some(json!({"label": s.trim()})),
            _ => None,
        });
        let valid_from = {
            let v = arg(call, &["valid_from"]);
            (!v.is_empty()).then_some(v)
        };
        let valid_to = {
            let v = arg(call, &["valid_to"]);
            (!v.is_empty()).then_some(v)
        };
        let refs = self.checked_evidence(call).await?;
        // A relative time stays in the source's words; a date worked out
        // from them is kept beside the statement, marked.
        let quotes: Vec<&str> = refs.iter().map(|r| r.quote.as_str()).collect();
        let when = arg(call, &["when", "time_words"]);
        let date = arg(call, &["date", "resolved_date"]);
        let time = crate::time_words::check(
            &statement,
            &quotes,
            Some(when.as_str()).filter(|w| !w.is_empty()),
            Some(date.as_str()).filter(|d| !d.is_empty()),
        )
        .map_err(|why| format!("not proposed: {why}"))?;
        // Personal talk is refused in code, whatever the prompt said.
        if let Some(why) = std::iter::once(statement.as_str())
            .chain(quotes.iter().copied())
            .find_map(crate::personal_talk::why_personal)
        {
            return Err(crate::personal_talk::refusal("proposed", &why));
        }
        let screened = withhold_secret_lines(&statement).0;
        if korestra_model::contains_secret_shape(&screened)
            || refs
                .iter()
                .any(|r| korestra_model::contains_secret_shape(&r.quote))
        {
            return Err("withheld: the statement or a quote looks like a credential".into());
        }
        let subject = Some(arg(call, &["subject"]))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "project".into());
        let predicate = Some(arg(call, &["predicate", "aspect"]))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "states".into());
        let value = call
            .args
            .get("value")
            .cloned()
            .filter(|v| !v.is_null() && v.as_str() != Some(""))
            .unwrap_or_else(|| Value::String(statement.clone()));
        // The statement's words found in its items are theirs, never Korestra's,
        // wherever the memory written from it is copied — unless the evidence
        // was already flagged as Korestra's own words.
        if !refs.iter().any(|r| r.own_words.is_some()) {
            let given: Vec<&str> = self.evidence_texts.iter().map(String::as_str).collect();
            if let Err(e) = crate::own_words::note_repeated(
                self.pool,
                *self.context.tenant_id.as_uuid(),
                self.project,
                &[&statement],
                &given,
            )
            .await
            {
                tracing::warn!(error = %e, "a statement's repeated words could not be recorded");
            }
        }
        Ok(crate::conflicts::Fresh {
            id: Uuid::new_v4(),
            side: ClaimSide {
                subject,
                predicate,
                object_value: value,
                statement,
                kind,
                modality,
                evidence: refs,
                claim_id: None,
                scope,
                valid_from,
                valid_to,
                time_words: time.words,
                resolved_date: time.date,
                date_basis: time.basis,
            },
            uncertainty: vec![],
        })
    }

    async fn commit_proposals(
        &mut self,
        fresh: Vec<crate::conflicts::Fresh>,
    ) -> Result<Vec<String>, String> {
        use crate::distill::QueueOutcome;
        self.refresh_recorded().await?;
        let before = self.counts.clone();
        let (_, outcomes) = crate::distill::queue_statements_with_outcomes(
            self.pool,
            self.model,
            self.context,
            self.project,
            &mut self.recorded,
            &self.rejected,
            fresh,
            &mut self.counts,
        )
        .await
        .map_err(|e| e.to_string())?;
        self.report.model_calls += self.counts.model_calls - before.model_calls;
        let mut messages = Vec::with_capacity(outcomes.len());
        for o in outcomes {
            let msg = match o {
                QueueOutcome::PreviouslyRejected => {
                    "not proposed: the owner rejected this statement before".to_string()
                }
                QueueOutcome::Duplicate => {
                    "not proposed: memory (or an open proposal) already says this".to_string()
                }
                QueueOutcome::Conflict(proposal_id) => {
                    self.report.proposals += 1;
                    self.report.conflicts += 1;
                    // It is an open conflict like the others: an item that decides
                    // it may settle it, in this run too.
                    let key = format!("C{}", self.next_conflict);
                    self.next_conflict += 1;
                    self.open_conflicts.insert(key.clone(), proposal_id);
                    format!(
                        "queued as conflict {key}: it disagrees with something recorded or \
                         proposed; the owner decides in Review, unless an item you read decides \
                         it (settle_conflict {key})"
                    )
                }
                QueueOutcome::Queued => {
                    self.report.proposals += 1;
                    "queued: it goes into memory at the end of this run unless something conflicts"
                        .to_string()
                }
            };
            messages.push(msg);
        }
        Ok(messages)
    }

    async fn propose_memory(&mut self, call: &ToolCall) -> Result<Value, String> {
        let fresh = self.prepare_proposal(call).await?;
        let outcome = self
            .commit_proposals(vec![fresh])
            .await?
            .into_iter()
            .next()
            .unwrap_or_default();
        Ok(json!({"outcome": outcome}))
    }

    /// The owner's verdict on an item, when they gave one.
    async fn owner_verdict(&self, rec: &LiveRecord) -> Result<Option<String>, String> {
        sqlx::query_scalar(
            "SELECT verdict FROM item_relevance
              WHERE tenant_id = $1 AND project_id = $2 AND source_id = $3 AND item_ref = $4
                AND decided_by = 'owner'",
        )
        .bind(self.context.tenant_id.as_uuid())
        .bind(self.project)
        .bind(rec.source)
        .bind(&rec.key)
        .fetch_optional(self.pool)
        .await
        .map_err(|e| e.to_string())
    }

    /// Set aside a project item that can be ignored (archived, superseded, a
    /// duplicate): recorded with its reason and listed in Review → Set aside.
    /// Personal talk, or an item the reason calls not about the project, is
    /// ignored instead.
    async fn set_aside(&mut self, call: &ToolCall) -> Result<Value, String> {
        let id = arg(call, &["id", "item"]);
        let reason = arg(call, &["reason", "why"]);
        let url = arg(call, &["url", "link", "place"]);
        let whole = call
            .args
            .get("whole")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if whole || (id.is_empty() && !url.is_empty()) {
            return self.set_aside_place(&id, &url, &reason).await;
        }
        let Some(rec) = self.agent.records.get(&id).cloned() else {
            return Err(format!("{id:?} is not an item read live in this run"));
        };
        let personal = crate::personal_talk::why_personal(&rec.shown)
            .or_else(|| crate::personal_talk::why_personal(&rec.title));
        if personal.is_some() || off_topic(&reason) {
            return self.ignore_one(&id).await;
        }
        if self.owner_verdict(&rec).await?.as_deref() == Some("relevant") {
            return Err(format!(
                "{id} was put back by the owner: it is about this project; do not set it aside"
            ));
        }
        sqlx::query(
            r#"
            INSERT INTO item_relevance (tenant_id, project_id, source_id, item_ref, container,
                                        verdict, reason, decided_by, revision_id, basis_hash,
                                        decided_at)
            VALUES ($1, $2, $3, $4, '', 'not_relevant', $5, 'model', NULL, 'agent', NOW())
            ON CONFLICT (tenant_id, project_id, source_id, item_ref)
            DO UPDATE SET verdict = 'not_relevant', reason = EXCLUDED.reason,
                          decided_by = 'model', decided_at = NOW()
            WHERE item_relevance.decided_by <> 'owner'
            "#,
        )
        .bind(self.context.tenant_id.as_uuid())
        .bind(self.project)
        .bind(rec.source)
        .bind(&rec.key)
        .bind(format!(
            "{}: {}",
            crate::set_aside::PREFIX,
            truncate(&withhold_secret_lines(&reason).0, 200)
        ))
        .execute(self.pool)
        .await
        .map_err(|e| e.to_string())?;
        self.report.set_aside += 1;
        Ok(json!({"set_aside": id}))
    }

    /// `set_aside {"id", "whole": true}` / `{"url"}`: a whole place that is
    /// the project's but can be ignored — listed for the owner and named to
    /// later runs to skip; nothing blocks a read.
    async fn set_aside_place(
        &mut self,
        id: &str,
        url: &str,
        reason: &str,
    ) -> Result<Value, String> {
        use crate::agent_sources as places;
        if reason.trim().chars().count() < 3 {
            return Err("say why the place can be ignored (\"reason\")".into());
        }
        let rec =
            if id.is_empty() {
                None
            } else {
                Some(self.agent.records.get(id).cloned().ok_or_else(|| {
                    format!("{id:?} is not an item read live in this run (an L… id)")
                })?)
            };
        let private = rec.as_ref().is_some_and(|r| {
            r.key.starts_with("slack:D")
                || matches!(r.record["conversation_kind"].as_str(), Some("im" | "mpim"))
        });
        // Not the project's, or a private conversation: nothing recorded.
        if off_topic(reason) || private {
            self.report.ignored += 1;
            return Ok(
                json!({"ignored": if id.is_empty() { "the place" } else { id },
                             "note": "a place that is not about the project, or a private \
                                      conversation, is not recorded: do not read it again"}),
            );
        }
        let place = match &rec {
            Some(r) => places::place_from_record(
                &r.key,
                &r.record,
                true,
                None,
                self.agent.live_url(&r.key),
            )?,
            None => places::place_from_url(url)?,
        };
        if !seen_place(&self.agent.records, &self.agent.looked, &place) {
            return Err(format!(
                "you did not read anything from {} or anything that names it in this run: read \
                 it first",
                place.label
            ));
        }
        let linked: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM project_links
                             WHERE tenant_id = $1 AND project_id = $2 AND provider = $3
                               AND lower(container) = lower($4)
                               AND COALESCE(page_id, '') = $5)",
        )
        .bind(self.context.tenant_id.as_uuid())
        .bind(self.project)
        .bind(&place.provider)
        .bind(&place.container)
        .bind(&place.item)
        .fetch_one(self.pool)
        .await
        .map_err(|e| e.to_string())?;
        if linked {
            return Err(format!(
                "{} is one of the project's links: the owner chose it; set aside items in it \
                 instead",
                place.label
            ));
        }
        if self.places_set_aside >= crate::set_aside::MAX_PLACES_PER_RUN {
            return Err(format!(
                "at most {} places a run",
                crate::set_aside::MAX_PLACES_PER_RUN
            ));
        }
        let reason = truncate(&withhold_secret_lines(reason).0, 300);
        crate::set_aside::set_aside_place(
            self.pool,
            *self.context.tenant_id.as_uuid(),
            self.project,
            self.run_id,
            &place,
            &reason,
        )
        .await?;
        // A place set aside is not also watched.
        if let Some(watch) = self.watch.as_mut() {
            if let Some(at) = watch.rows.iter().position(|(_, w)| {
                w.place.provider == place.provider
                    && w.place.container.eq_ignore_ascii_case(&place.container)
                    && w.place.item == place.item
            }) {
                let (_, w) = watch.rows.remove(at);
                places::unwatch(
                    self.pool,
                    *self.context.tenant_id.as_uuid(),
                    self.project,
                    w.id,
                    self.run_id,
                    &format!("set aside: {reason}"),
                )
                .await
                .map_err(|e| e.to_string())?;
            }
        }
        self.places_set_aside += 1;
        self.report.set_aside += 1;
        Ok(json!({"set_aside": place.label,
                  "outcome": "listed for the owner; later runs are told to skip it"}))
    }

    /// `ignore {"id"}` / `{"ids": [...]}`: nothing is recorded about the item.
    async fn ignore(&mut self, call: &ToolCall) -> Result<Value, String> {
        if let Some(ids) = call.args.get("ids").and_then(|v| v.as_array()) {
            let mut ignored = Vec::new();
            let mut refused = Vec::new();
            for id in ids.iter().filter_map(|v| v.as_str()).take(50) {
                match self.ignore_one(id).await {
                    Ok(_) => ignored.push(id.to_string()),
                    Err(e) => refused.push(json!({"id": id, "error": e})),
                }
            }
            return Ok(json!({"ignored": ignored, "refused": refused,
                             "note": IGNORED_NOTE}));
        }
        let id = arg(call, &["id", "item", "ref"]);
        self.ignore_one(&id).await
    }

    /// Records nothing, and removes what an earlier run set aside about the
    /// item; the owner's own verdict stays.
    async fn ignore_one(&mut self, id: &str) -> Result<Value, String> {
        let Some(rec) = self.agent.records.get(id).cloned() else {
            return Err(format!("{id:?} is not an item read live in this run"));
        };
        if self.owner_verdict(&rec).await?.as_deref() == Some("relevant") {
            return Err(format!(
                "{id} was put back by the owner: it is about this project; do not ignore it"
            ));
        }
        sqlx::query(
            "DELETE FROM item_relevance
              WHERE tenant_id = $1 AND project_id = $2 AND source_id = $3 AND item_ref = $4
                AND decided_by = 'model' AND verdict = 'not_relevant'",
        )
        .bind(self.context.tenant_id.as_uuid())
        .bind(self.project)
        .bind(rec.source)
        .bind(&rec.key)
        .execute(self.pool)
        .await
        .map_err(|e| e.to_string())?;
        self.report.ignored += 1;
        Ok(json!({"ignored": id, "note": IGNORED_NOTE}))
    }

    async fn list_uploads(&mut self) -> Result<Value, String> {
        let rows = sqlx::query(
            "SELECT r.id, r.source_id,
                    COALESCE(r.metadata->>'title', r.metadata->>'source_label', r.item_ref) AS title,
                    r.observed_timestamp
               FROM source_revisions r JOIN sources s
                 ON s.tenant_id = r.tenant_id AND s.project_id = r.project_id AND s.id = r.source_id
              WHERE r.tenant_id = $1 AND r.project_id = $2 AND s.provider = 'upload'
              ORDER BY r.observed_timestamp DESC LIMIT 50",
        )
        .bind(self.context.tenant_id.as_uuid())
        .bind(self.project)
        .fetch_all(self.pool)
        .await
        .map_err(|e| e.to_string())?;
        let mut items = Vec::new();
        for r in rows {
            let revision: Uuid = r.get("id");
            let source: Uuid = r.get("source_id");
            let id = match self.uploads.iter().find(|(_, (rev, _))| *rev == revision) {
                Some((id, _)) => id.clone(),
                None => {
                    let id = format!("U{}", self.uploads.len() + 1);
                    self.uploads.insert(id.clone(), (revision, source));
                    id
                }
            };
            let at: chrono::DateTime<chrono::Utc> = r.get("observed_timestamp");
            items.push(json!({"id": id, "name": r.get::<String, _>("title"),
                              "uploaded": at.to_rfc3339()}));
        }
        Ok(json!({"uploads": items}))
    }

    async fn read_next_file(&mut self, call: &ToolCall) -> Result<Value, String> {
        let id = arg(call, &["id", "file"]);
        let Some(file) = crate::next_files::find(&self.next_files, &id).cloned() else {
            return Err(format!(
                "{id:?} is not a file given for this run (N1, N2, …)"
            ));
        };
        let (text, _) = withhold_secret_lines(&file.text);
        let offset = call
            .args
            .get("offset")
            .and_then(|v| {
                v.as_u64()
                    .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
            })
            .unwrap_or(0) as usize;
        let rest: String = text.chars().skip(offset).take(8_000).collect();
        let more = text
            .chars()
            .count()
            .saturating_sub(offset + rest.chars().count());
        let mut out = json!({
            "id": file.nid,
            "role": file.role,
            "filename": file.filename,
            "text": rest,
        });
        if more > 0 {
            out["more"] = json!({"id": file.nid, "offset": offset + rest.chars().count()});
        }
        if file.role != "evidence" {
            out["note"] = json!(
                "context for this run, not a source: do not quote it or propose memory from it"
            );
        }
        if text.trim().is_empty() {
            let bytes =
                crate::next_files::bytes_of(self.pool, *self.context.tenant_id.as_uuid(), file.id)
                    .await
                    .map_err(|e| e.to_string())?
                    .unwrap_or_default();
            if !bytes.is_empty() {
                let name = file.filename.clone();
                let declared = file.media_type.clone();
                let (prepared, bytes) = crate::settings::spawn_blocking(move || {
                    let p = korestra_attachments::prepare(
                        &name,
                        declared.as_deref(),
                        &bytes,
                        &Default::default(),
                    );
                    (p, bytes)
                })
                .await
                .map_err(|e| e.to_string())?;
                let (media, media_type) = match prepared.model_bytes {
                    Some((b, t)) => (b, t),
                    None => (bytes, prepared.media_type.clone()),
                };
                match self.agent.give_media(
                    &file.nid,
                    &prepared.name,
                    crate::chat::source_files::media_kind(
                        prepared.kind,
                        prepared.meta["scanned"] == true,
                    ),
                    media_type,
                    media,
                    false,
                    prepared.note.as_deref(),
                ) {
                    Ok(given) => out["shown"] = given["note"].clone(),
                    Err(why) => out["not_shown"] = json!(why),
                }
            }
        }
        Ok(out)
    }

    async fn read_upload(&mut self, call: &ToolCall) -> Result<Value, String> {
        let id = arg(call, &["id"]);
        let Some((revision, _)) = self.uploads.get(&id).copied() else {
            return Err(format!(
                "{id:?} is not an upload listed in this run (list_uploads)"
            ));
        };
        let text = self.revision_text(revision).await?;
        let (text, _) = withhold_secret_lines(&text);
        let shown = truncate(&text, 8_000);
        let mut out = json!({"id": id, "text": shown});
        // A chat's file kept as an upload is Korestra's own words.
        let read = crate::own_words::Read {
            id: id.clone(),
            text: shown,
            place: Some(crate::own_words::Place::Revision(revision)),
        };
        if let Ok(marks) = crate::own_words::notes_for(
            self.pool,
            self.evidence,
            *self.context.tenant_id.as_uuid(),
            self.project,
            &[read],
        )
        .await
        {
            if !marks.is_empty() {
                out["korestra_own_words"] = Value::Array(marks);
            }
        }
        // A picture, a recording, a video or a scan has no text: shown to a
        // model that takes it, or why not.
        if let Some((name, declared, bytes)) = crate::uploads::file_without_text(
            self.pool,
            self.evidence,
            *self.context.tenant_id.as_uuid(),
            self.project,
            revision,
        )
        .await
        {
            let (prepared, bytes) = crate::settings::spawn_blocking(move || {
                let p = korestra_attachments::prepare(
                    &name,
                    declared.as_deref(),
                    &bytes,
                    &Default::default(),
                );
                (p, bytes)
            })
            .await
            .map_err(|e| e.to_string())?;
            let (media, media_type) = match prepared.model_bytes {
                Some((b, t)) => (b, t),
                None => (bytes, prepared.media_type.clone()),
            };
            match self.agent.give_media(
                &id,
                &prepared.name,
                crate::chat::source_files::media_kind(
                    prepared.kind,
                    prepared.meta["scanned"] == true,
                ),
                media_type,
                media,
                false,
                prepared.note.as_deref(),
            ) {
                Ok(given) => out["shown"] = given["note"].clone(),
                Err(why) => out["not_shown"] = json!(why),
            }
        }
        Ok(out)
    }

    async fn propose_loop(&mut self, call: &ToolCall) -> Result<Value, String> {
        let text = arg(call, &["text", "statement"]);
        let mut cites = crate::agent_feedback::item_ids(&call.args);
        if cites.is_empty() {
            cites = call
                .args
                .get("citations")
                .and_then(|v| v.as_array())
                .into_iter()
                .flatten()
                .filter_map(|v| v.as_str().map(|s| s.trim().to_string()))
                .filter(|s| !s.is_empty())
                .collect();
        }
        if cites.is_empty() {
            // One id, or ids in a string ("L1, L2"): seen live.
            let one = arg(call, &["citation", "citations"]);
            cites = one
                .split([',', ' '])
                .map(|s| s.trim_matches(|c: char| "[]\"' ".contains(c)).to_string())
                .filter(|s| !s.is_empty())
                .collect();
        }
        let id = crate::open_loops::record(
            self.pool,
            *self.context.tenant_id.as_uuid(),
            self.project,
            &text,
            &cites,
            "agent",
        )
        .await?;
        Ok(json!({"id": id, "recorded": true, "in_memory": false}))
    }

    async fn close_loop(&mut self, call: &ToolCall) -> Result<Value, String> {
        let id = Uuid::parse_str(arg(call, &["id", "loop"]).trim())
            .map_err(|_| "the loop id is not one that was listed".to_string())?;
        let given = arg(call, &["citation", "item", "ref", "reference"]);
        let given = given.trim_matches(|c: char| "[]\"' ".contains(c));
        // An item of this run stands for its revision; one read but not kept
        // as it reads now is named (the agent's feedback).
        let citation = match self.item(given) {
            Some(Item::Stored { revision, .. }) => revision.to_string(),
            Some(Item::Live(_)) => {
                return Err(format!(
                    "{given} is not kept as it reads now: keep it with store_reference, then \
                     close the loop with it"
                ))
            }
            None => given.to_string(),
        };
        crate::open_loops::close_from_kept(
            self.pool,
            *self.context.tenant_id.as_uuid(),
            self.project,
            id,
            &citation,
        )
        .await?;
        Ok(json!({"id": id, "status": "closed"}))
    }

    async fn run_tool(&mut self, call: &ToolCall, only_compact: bool) -> (Value, bool) {
        let decoded = ToolCall {
            tool: call.tool.clone(),
            args: decode_structured_args(call.args.clone()),
        };
        let call = &decoded;
        if only_compact && call.tool != "compact" {
            return (
                json!({"tool": call.tool, "args": call.args,
                       "result": {"error": "your context is nearly full: call compact first"}}),
                false,
            );
        }
        let result: Result<Value, String> = match call.tool.as_str() {
            "store_reference" => self.store_reference(call).await,
            "store_items" => self.store_items(call).await,
            "propose_memory" if call.args.get("statements").is_some() => {
                self.propose_batch(call).await
            }
            "propose_memory" => self.propose_memory(call).await,
            "give_feedback" => self.give_feedback(call).await,
            "list_feedback" => self.list_feedback(call).await,
            "resolve_feedback" => self.resolve_feedback(call).await,
            "learn" => self.learn(call).await,
            "watch_source" | "unwatch_source" | "list_watched_sources" => {
                self.watch_tool(call).await
            }
            "set_aside" => self.set_aside(call).await,
            "ignore" => self.ignore(call).await,
            "settle_conflict" => self.settle_conflict(call).await,
            "list_open_conflicts" => self.list_open_conflicts(call).await,
            "propose_loop" => self.propose_loop(call).await,
            "close_loop" => self.close_loop(call).await,
            "list_uploads" => self.list_uploads().await,
            "read_upload" => self.read_upload(call).await,
            "read_next_file" => self.read_next_file(call).await,
            "save_notes" => {
                let text = arg(call, &["text", "notes"]);
                self.notes = Some(truncate(&withhold_secret_lines(&text).0, 4_000));
                Ok(json!({"saved": true}))
            }
            "compact" | "finish" => Ok(json!({"ok": true})),
            _ => {
                return match self.agent.run(call).await {
                    Ok(v) => (v, false),
                    Err(e) => (
                        json!({"tool": call.tool, "args": call.args,
                               "result": {"error": e.to_string()}}),
                        true,
                    ),
                };
            }
        };
        match result {
            Ok(v) => (
                json!({"tool": call.tool, "args": call.args, "result": v}),
                false,
            ),
            Err(e) => (
                json!({"tool": call.tool, "args": call.args, "result": {"error": e}}),
                false,
            ),
        }
    }
}

const CONFLICTS_PER_PAGE: usize = 20;

/// Conflicts the agent may settle: open, not being answered by the owner,
/// not reopened by the owner, and not listed to it yet in this run. Oldest
/// first: at most `limit` (those about `query` when one is given) as
/// (proposal, one line), and how many more remain unlisted.
async fn open_conflicts(
    pool: &PgPool,
    tenant: Uuid,
    project: Uuid,
    listed: &BTreeSet<Uuid>,
    query: &str,
    limit: usize,
) -> Result<(Vec<(Uuid, String)>, usize), sqlx::Error> {
    let rows: Vec<(Value,)> = sqlx::query_as(
        "SELECT payload FROM proposals
          WHERE tenant_id = $1 AND project_id = $2 AND status = 'open'
            AND submission_id IS NULL AND payload IS NOT NULL
            AND NOT (payload ? 'reopened_at')
          ORDER BY created_at",
    )
    .bind(tenant)
    .bind(project)
    .fetch_all(pool)
    .await?;
    let side = |s: &ClaimSide| {
        let from: Vec<String> = s
            .evidence
            .iter()
            .map(|e| truncate(&e.locator, 60))
            .collect();
        format!(
            "\"{}\"{}",
            truncate(&s.statement, 240),
            if from.is_empty() {
                String::new()
            } else {
                format!(" (from {})", from.join("; "))
            }
        )
    };
    let words: Vec<String> = query.split_whitespace().map(|w| w.to_lowercase()).collect();
    let mut matching: Vec<(Uuid, String)> = rows
        .into_iter()
        .filter_map(|(payload,)| {
            serde_json::from_value::<crate::review::ReviewProposal>(payload).ok()
        })
        .filter(crate::review::is_conflict)
        .filter(|p| !listed.contains(&p.id))
        .map(|p| {
            let line = format!(
                "new {} vs {} {} (open since {})",
                side(&p.candidate),
                if p.neighbor_proposal_id.is_some() {
                    "waiting"
                } else {
                    "recorded"
                },
                side(&p.neighbor),
                p.first_seen_at.format("%Y-%m-%d")
            );
            (p.id, line)
        })
        .filter(|(_, line)| {
            let low = line.to_lowercase();
            words.iter().all(|w| low.contains(w))
        })
        .collect();
    let rest = matching.len().saturating_sub(limit);
    matching.truncate(limit);
    Ok((matching, rest))
}

fn out_is_empty(v: &Value) -> bool {
    v["conflicts"].as_array().is_some_and(|a| a.is_empty())
}

/// Every `L…` id a tool result names (an item, or the items of a list).
fn collect_item_ids(v: &Value, out: &mut BTreeSet<String>) {
    match v {
        Value::Object(o) => {
            if let Some(id) = o.get("id").and_then(|i| i.as_str()) {
                if id.starts_with('L') {
                    out.insert(id.to_string());
                }
            }
            for x in o.values() {
                collect_item_ids(x, out);
            }
        }
        Value::Array(a) => a.iter().for_each(|x| collect_item_ids(x, out)),
        _ => {}
    }
}

/// A provider's name as people read it.
pub fn provider_name(provider: &str) -> &'static str {
    match provider {
        "github" => "GitHub",
        "jira" => "Jira",
        "confluence" => "Confluence",
        "google_drive" => "Google Drive",
        "google_chat" => "Google Chat",
        "web" => "Web pages",
        "slack" => "Slack",
        _ => "This source",
    }
}

/// When the agent last ran to the end, and the notes it left.
async fn last_run(
    pool: &PgPool,
    tenant: Uuid,
    project: Uuid,
) -> Result<Option<(chrono::DateTime<chrono::Utc>, String)>, sqlx::Error> {
    let row = sqlx::query(
        "SELECT started_at, notes FROM agent_runs
          WHERE tenant_id = $1 AND project_id = $2 AND status IN ('done', 'stopped')
          ORDER BY started_at DESC LIMIT 1",
    )
    .bind(tenant)
    .bind(project)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(|r| (r.get("started_at"), r.get("notes"))))
}

/// What another program reads for the project agent behind the project's
/// own logins, where people sign in.
#[async_trait::async_trait]
pub trait AgentReads: Send + Sync + 'static {
    /// The project agent's live sources for `project`, around `live`;
    /// `None`: `live` as it is.
    async fn around<'a>(
        &self,
        pool: &PgPool,
        tenant: Uuid,
        project: Uuid,
        live: &'a dyn LiveSources,
    ) -> Option<Box<dyn LiveSources + 'a>>;
}

static AGENT_READS: std::sync::RwLock<Option<std::sync::Arc<dyn AgentReads>>> =
    std::sync::RwLock::new(None);

/// Name what another program reads for the project agent.
pub fn set_agent_reads(reads: std::sync::Arc<dyn AgentReads>) {
    if let Ok(mut r) = AGENT_READS.write() {
        *r = Some(reads);
    }
}

fn agent_reads() -> Option<std::sync::Arc<dyn AgentReads>> {
    AGENT_READS.read().ok().and_then(|r| r.clone())
}

/// Run the project agent once. Holds the project's lock for the run.
#[allow(clippy::too_many_arguments)]
pub async fn run_project_agent(
    pool: &PgPool,
    evidence: &korestra_storage::EvidenceStore,
    model: &ModelService,
    model_name: &str,
    live: Option<&dyn LiveSources>,
    context: RequestContext,
    project: Uuid,
    opts: RunOptions,
) -> Result<AgentRunReport, AgentError> {
    let tenant = *context.tenant_id.as_uuid();
    let meta: Option<(String, String)> =
        sqlx::query_as("SELECT name, description FROM projects WHERE tenant_id = $1 AND id = $2")
            .bind(tenant)
            .bind(project)
            .fetch_optional(pool)
            .await?;
    let deleted: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM project_lifecycle
                         WHERE tenant_id = $1 AND project_id = $2 AND state = 'deleted')",
    )
    .bind(tenant)
    .bind(project)
    .fetch_one(pool)
    .await?;
    let Some((name, description)) = meta.filter(|_| !deleted) else {
        return Err(AgentError::NoProject);
    };
    if let Some(reason) = crate::rag::conversion_lock_reason(pool, tenant, project).await {
        return Err(AgentError::Locked(reason));
    }
    let mut lock = pool.acquire().await?.detach();
    let (k1, k2) = crate::pipeline::project_lock_key(project);
    let got: bool = sqlx::query_scalar("SELECT pg_try_advisory_lock($1, $2)")
        .bind(k1)
        .bind(k2)
        .fetch_one(&mut lock)
        .await?;
    if !got {
        return Err(AgentError::Busy);
    }
    // What Korestra wrote before its own words were fingerprinted is, once,
    // before anything is read.
    if let Err(e) = crate::own_words::backfill(pool, evidence, tenant, project).await {
        tracing::warn!(error = %e, concat!(korestra_domain::product!(), "'s earlier writings could not be fingerprinted"));
    }
    // Where people sign in, what another program reads behind the project's
    // own logins ([`AgentReads`]). Inside the exclusions.
    let reads = agent_reads();
    let around = match (live, reads.as_ref()) {
        (Some(l), Some(r)) if opts.shared => r.around(pool, tenant, project, l).await,
        _ => None,
    };
    let live = match around.as_deref() {
        Some(m) => Some(m),
        None => live,
    };
    // Places the project excludes are taken out of every read, at the
    // connector layer.
    let excludes = crate::excludes::Excludes::load(pool, tenant, project).await;
    let guarded = match (&excludes, live) {
        (Ok(ex), Some(l)) if !ex.is_empty() => Some(crate::excludes::Excluding::new(l, ex.clone())),
        _ => None,
    };
    let live = match guarded.as_ref() {
        Some(g) => Some(g as &dyn LiveSources),
        None => live,
    };
    let result = match excludes {
        Err(e) => Err(AgentError::Db(e)),
        Ok(_) => {
            run_locked(
                pool,
                evidence,
                model,
                model_name,
                live,
                context,
                project,
                &name,
                &description,
                opts,
            )
            .await
        }
    };
    let _ = sqlx::query("SELECT pg_advisory_unlock($1, $2)")
        .bind(k1)
        .bind(k2)
        .execute(&mut lock)
        .await;
    result
}

#[allow(clippy::too_many_arguments)]
async fn run_locked(
    pool: &PgPool,
    evidence: &korestra_storage::EvidenceStore,
    model: &ModelService,
    model_name: &str,
    live: Option<&dyn LiveSources>,
    context: RequestContext,
    project: Uuid,
    name: &str,
    description: &str,
    opts: RunOptions,
) -> Result<AgentRunReport, AgentError> {
    let tenant = *context.tenant_id.as_uuid();
    crate::hardening::before_work(pool, tenant)
        .await
        .map_err(|(_, why)| AgentError::Tools(why))?;
    // Uploads recorded before they became revisions are listed like any.
    let _ = crate::uploads::materialize_pending(pool, evidence, tenant, project).await;
    let wide = crate::projects::searches_widely(pool, tenant, project).await;
    let mode = crate::projects::search_mode(pool, tenant, project).await;
    let previous = if opts.fresh_start {
        None
    } else {
        last_run(pool, tenant, project).await?
    };
    // The owner's instructions: every run, and this run only.
    let (always, next, next_at): (String, String, Option<chrono::DateTime<chrono::Utc>>) =
        sqlx::query_as(
            "SELECT agent_instructions_always, agent_instructions_next, agent_instructions_next_at
               FROM projects WHERE tenant_id = $1 AND id = $2",
        )
        .bind(tenant)
        .bind(project)
        .fetch_one(pool)
        .await?;
    let mut given = String::new();
    if !always.trim().is_empty() {
        given.push_str(&format!("Every run: {}\n", always.trim()));
    }
    if !next.trim().is_empty() {
        given.push_str(&format!("This run only: {}\n", next.trim()));
    }
    let run_id = Uuid::new_v4();
    let usage_start = model.usage();
    sqlx::query(
        "INSERT INTO agent_runs (tenant_id, project_id, id, trigger, status, model, search_mode,
                                 started_by, started_at, instructions)
         VALUES ($1, $2, $3, $4, 'running', $5, $6, $7, NOW(), $8)",
    )
    .bind(tenant)
    .bind(project)
    .bind(run_id)
    .bind(opts.trigger)
    .bind(model_name)
    .bind(if wide { "dynamic" } else { "links" })
    .bind(context.principal_id.as_uuid())
    .bind(&given)
    .execute(pool)
    .await?;
    // A file the owner gave for this run only.
    let claimed = crate::next_files::claim(pool, tenant, project, run_id, opts.trigger).await?;
    let next_files = claimed.files;
    let continues_before = claimed.continues_before;
    let _ = crate::checkpoints::started(pool, tenant, project, "agent", "").await;

    // MCP servers connected to the project look beyond the links too: only
    // where the project may; in shared mode the
    // project's own.
    let toolbox = if mode == "dynamic" {
        crate::mcp_servers::toolbox(pool, tenant).await
    } else {
        None
    };
    // Another place reads the project's pages when the installed one names it.
    let web_elsewhere = if opts.shared && opts.web.is_some() {
        crate::web_fetch::WebFetcher::for_work(pool, true)
            .await
            .filter(|w| w.elsewhere())
    } else {
        None
    };
    let turn = Turn {
        pool,
        evidence,
        model: Some((model, model_name)),
        live,
        context,
        project: ProjectId::from_uuid(project),
        scope: None,
        events: None,
        wide,
        web: web_elsewhere.as_ref().or(opts.web.as_deref()),
        // Web search looks beyond the links: only where the project may.
        web_search: mode == "dynamic" && crate::llm::web_search_allowed(opts.shared),
        mcp: toolbox.as_ref(),
        files: None,
        transcripts: &[],
        feedback_chat: None,
        agent: None,
        commands: None,
        approvals: None,
        unattended: true,
        // The images, files and videos of what it reads, when its model
        // takes them.
        media: crate::chat_attachments::takes_for_role(crate::llm::Role::Extraction, model_name)
            .await,
        history_scope: None,
        reply_seq: None,
    };
    let input = ChatInput {
        message: String::new(),
        history: vec![],
        include_sources: true,
        include_pending: true,
    };
    let mut agent = Agent::for_project(&turn, &input).await?;
    if opts.shared {
        agent.dms_only_when_included();
    }
    // The gateway's own rules in front of the conversation, measured from
    // the registered prompt.
    let mut budget = model
        .input_budget_tokens()
        .saturating_sub(model.agent_rules_tokens(korestra_model::AgentPrompt::Project))
        .max(500);
    // Cap the preloaded memory brief to `KORESTRA_CHAT_BRIEF_TOKENS` (15k
    // default, same as chat) instead of up to 20% of a 1M window (~164k);
    // the project agent already has `search_memory` for the rest.
    let brief = agent
        .project_brief((budget / 5).min(crate::chat::chat_brief_tokens()))
        .await?;
    let links: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT label, url, provider FROM project_links WHERE tenant_id = $1 AND project_id = $2
          ORDER BY created_at",
    )
    .bind(tenant)
    .bind(project)
    .fetch_all(pool)
    .await?;

    // "Only the links": web pages only where the owner pointed — the URLs in
    // the links, the description and the instructions, and pages under them.
    if !wide {
        let owner_text = format!(
            "{description}\n{given}\n{}\n{}\n{}",
            opts.instruction.as_deref().unwrap_or(""),
            next_files
                .iter()
                .map(|f| format!("{}\n{}", f.note, f.text))
                .collect::<Vec<_>>()
                .join("\n"),
            links
                .iter()
                .map(|(_, url, _)| url.as_str())
                .collect::<Vec<_>>()
                .join(" ")
        );
        agent.web_scope = Some(crate::web_fetch::urls_in(&owner_text));
    }
    // The tools, sent natively where the provider takes them;
    // the system message carries the run's context.
    let mut extra_guide = format!(
        "{WRITE_TOOLS}{}{}",
        crate::agent_feedback::tools(),
        if wide {
            crate::agent_sources::TOOLS
        } else {
            ""
        }
    );
    if !next_files.is_empty() {
        extra_guide.push_str(crate::next_files::READ_NEXT_FILE_TOOL);
    }
    let guide = agent.tool_guide_with(&extra_guide);
    let mut system = String::new();
    system.push_str(&format!(
        "\n\nPROJECT (context from the owner, not evidence):\nName: {name}\nDescription: {}\n",
        if description.trim().is_empty() {
            "(none given)"
        } else {
            description.trim()
        }
    ));
    system.push_str(&format!(
        "Where to look: {}\n",
        if wide {
            "the links first, then anywhere the owner's tokens can read (the owner chose dynamic search)"
        } else if mode == "dynamic" {
            "only the links (dynamic search is on, but not available here)"
        } else {
            "only the links the owner gave, and within each only what it points at"
        }
    ));
    if links.is_empty() {
        system.push_str("Links: none given.\n");
    } else {
        const MAX_LINKS_LISTED: usize = 50;
        system.push_str("Links (where to start):\n");
        for (label, url, _) in links.iter().take(MAX_LINKS_LISTED) {
            system.push_str(&format!("- {label}: {url}\n"));
        }
        if links.len() > MAX_LINKS_LISTED {
            system.push_str(&format!(
                "(+{} more link(s) not listed here)\n",
                links.len() - MAX_LINKS_LISTED
            ));
        }
    }
    let loops = crate::open_loops::prompt_lines(pool, tenant, project).await;
    if !loops.is_empty() {
        const MAX_LOOPS_LISTED: usize = 30;
        system.push_str("\nOPEN LOOPS (beside memory; close one only from an item you kept):\n");
        for line in loops.iter().take(MAX_LOOPS_LISTED) {
            system.push_str(line);
            system.push('\n');
        }
        if loops.len() > MAX_LOOPS_LISTED {
            system.push_str(&format!(
                "(+{} more open loop(s) not listed here)\n",
                loops.len() - MAX_LOOPS_LISTED
            ));
        }
    }
    let aside = crate::set_aside::place_lines(pool, tenant, project).await;
    if !aside.is_empty() {
        system.push_str(
            "\nSET ASIDE PLACES (about the project but to be ignored, with why; do not read them \
             unless the owner's instructions ask for one):\n",
        );
        for line in &aside {
            system.push_str(line);
            system.push('\n');
        }
    }
    // The places it found and watches, only when it may look everywhere.
    let watch = if wide {
        use crate::agent_sources::LISTED;
        let rows = crate::agent_sources::watching(pool, tenant, project).await?;
        let now = chrono::Utc::now();
        if rows.is_empty() {
            system.push_str(
                "SOURCES YOU WATCH: none yet. When you find a place outside the links that is \
                 tightly bound to this project, add it with watch_source.\n",
            );
        } else {
            system.push_str(
                "SOURCES YOU WATCH (places outside the links that earlier runs found tightly bound \
                 to this project; not the owner's links). You decide which to look at: those due \
                 and those that matter for this run, not all of them every run — read what changed \
                 since you last read each; drop one that no longer matters with unwatch_source:\n",
            );
            for (i, w) in rows.iter().take(LISTED).enumerate() {
                system.push_str(&format!("- W{}: {}\n", i + 1, w.line(now)));
            }
            if rows.len() > LISTED {
                system.push_str(&format!(
                    "{} more are not listed: list_watched_sources {{\"offset\": {LISTED}}}.\n",
                    rows.len() - LISTED
                ));
            }
        }
        Some(WatchState {
            next: rows.len() + 1,
            rows: rows
                .into_iter()
                .enumerate()
                .map(|(i, w)| (format!("W{}", i + 1), w))
                .collect(),
            added: 0,
        })
    } else {
        None
    };
    match &previous {
        Some((at, notes)) => {
            system.push_str(&format!(
                "Your last run started {}: look first at what changed since (pass \"since\": \"{}\" to the search tools).\n",
                at.format("%Y-%m-%d %H:%M UTC"),
                at.format("%Y-%m-%d")
            ));
            if !notes.trim().is_empty() {
                system.push_str(&format!(
                    "Your notes from that run:\n{}\n",
                    truncate(notes.trim(), 8_000)
                ));
            }
        }
        None => system.push_str("This is your first run for this project.\n"),
    }
    // What is kept already, what the project learned, what it was asked
    // and what the agent asked the owner for.
    system.push_str(&crate::agent_feedback::coverage_line(pool, tenant, project).await);
    let (_, collecting, _, _) = crate::agent_feedback::learned(pool, tenant, project)
        .await
        .unwrap_or_default();
    if !collecting.trim().is_empty() {
        system.push_str(&format!(
            "LEARNED ABOUT COLLECTING THIS PROJECT (written by earlier runs from the questions \
             people ask and the project's material; the owner's instructions come first — rewrite \
             it with learn when you know better):\n{}\n",
            collecting.trim()
        ));
    }
    let questions = crate::asked::question_patterns(pool, tenant, project, QUESTIONS_LISTED).await;
    if !questions.is_empty() {
        system.push_str(
            "QUESTIONS PEOPLE ASK in this project's chat (last 30 days, most asked first) — keep \
             and propose what answers them, and learn from them how questions are answered:\n",
        );
        for q in &questions {
            system.push_str(&format!("{q}\n"));
        }
    }
    let feedback = crate::agent_feedback::open_lines(pool, tenant, project).await;
    if !feedback.is_empty() {
        system.push_str(
            "FEEDBACK YOU GAVE BEFORE, still open with the owner (give it again only if it still \
             holds; do not reword it; if you re-checked it and it is fixed or no longer holds, \
             close it with resolve_feedback):\n",
        );
        for line in &feedback {
            system.push_str(&format!("{line}\n"));
        }
    }
    // A link whose system cannot be read is said, not left out of the tool
    // list without a word.
    // A web link (a clipped page) is read with web_fetch, not a connector.
    let web_on = web_elsewhere.is_some() || opts.web.is_some();
    let readable = |provider: &str| {
        (provider == "web" && web_on)
            || live.is_some_and(|l| {
                l.available(provider) || (provider == "slack" && l.available("slack-user"))
            })
    };
    let enabled = crate::connectors::enabled_for(pool, tenant, project)
        .await
        .unwrap_or_default();
    let unreadable: Vec<String> = if live.is_some() {
        links
            .iter()
            .filter(|(_, _, provider)| {
                !readable(provider)
                    || crate::connectors::of_kind(provider).is_some_and(|c| !enabled.contains(c.id))
            })
            .map(
                |(label, url, provider)| match crate::connectors::of_kind(provider) {
                    Some(c) if !enabled.contains(c.id) => format!(
                        "{label} ({url}): the {} connector is off for this project (Settings → \
                     Connectors)",
                        c.name
                    ),
                    _ => match live.and_then(|l| l.unavailable_why(provider)) {
                        Some(why) => format!(
                            "{label} ({url}): {} — {why}; someone signs in again",
                            provider_name(provider)
                        ),
                        None => format!(
                            "{label} ({url}): {} is not connected — connect it on Connectors",
                            provider_name(provider)
                        ),
                    },
                },
            )
            .collect()
    } else {
        Vec::new()
    };
    if !unreadable.is_empty() {
        system.push_str(
            "LINKS THAT CANNOT BE READ NOW (no tool reaches them; never say you read them):\n",
        );
        for u in &unreadable {
            system.push_str(&format!("- {u}\n"));
        }
    }
    // Readable links, by provider: the agent is reminded of those it did
    // not look at before it finishes.
    let to_cover: Vec<(String, String, String)> = links
        .iter()
        .filter(|(_, _, provider)| live.is_some() && readable(provider))
        .cloned()
        .collect();
    if !given.is_empty() {
        system.push_str(&format!(
            "OWNER'S INSTRUCTIONS (from the person who owns this project — follow them, within your \
             tools and the links):\n{given}"
        ));
    }
    if let Some(i) = &opts.instruction {
        system.push_str(&format!("For this run: {i}\n"));
    }
    if !next_files.is_empty() {
        system.push_str(&crate::next_files::prompt_section(&next_files));
    }
    let mut listed_conflicts = BTreeSet::new();
    let (first_page, more_conflicts) = open_conflicts(
        pool,
        tenant,
        project,
        &listed_conflicts,
        "",
        CONFLICTS_PER_PAGE,
    )
    .await?;
    let mut open_conflicts: BTreeMap<String, Uuid> = BTreeMap::new();
    if !first_page.is_empty() {
        system.push_str(
            "OPEN CONFLICTS nobody has answered yet (settle_conflict one only when an item you \
             read decides it — whatever its date: a newer decision, a specification, the code as it \
             is; look for it in memory, the references and the live sources, reading only what the \
             question needs; otherwise leave it to the owner):\n",
        );
        for (i, (id, line)) in first_page.iter().enumerate() {
            let key = format!("C{}", i + 1);
            system.push_str(&format!("- {key}: {line}\n"));
            listed_conflicts.insert(*id);
            open_conflicts.insert(key, *id);
        }
        if more_conflicts > 0 {
            system.push_str(&format!(
                "{more_conflicts} more open conflict(s) are not listed here: list_open_conflicts \
                 {{}} lists the next {CONFLICTS_PER_PAGE} (or those about \"query\").\n"
            ));
        }
    }
    system.push_str(&brief);
    let tools = agent.tool_set(&guide);
    // The tools take their room in every call, however they are sent.
    // The conversation may use what is left; how full the context is counts
    // the tools too, as when they were in the system message.
    let tools_tokens = tools.estimated_tokens();
    budget = budget.saturating_sub(tools_tokens).max(500);

    let mut messages = vec![
        AgentMessage {
            parts: Vec::new(),
            role: "system".into(),
            content: system,
        },
        AgentMessage {
            parts: Vec::new(),
            role: "user".into(),
            content: format!(
                "Begin. You have {} model calls in this run. Reply only with tool calls.",
                opts.max_steps
            ),
        },
    ];
    let mut run = Run {
        pool,
        evidence,
        model,
        model_name,
        usage_start,
        context,
        project,
        run_id,
        agent,
        stored: BTreeMap::new(),
        uploads: BTreeMap::new(),
        recorded: crate::conflicts::load_recorded(pool, tenant, project).await?,
        rejected: crate::inbox::rejected_keys(pool, tenant, project).await?,
        counts: DistillReport::default(),
        report: AgentRunReport {
            id: run_id,
            status: "running".into(),
            ..Default::default()
        },
        notes: None,
        step_no: 0,
        next_conflict: open_conflicts.len() + 1,
        open_conflicts,
        listed_conflicts,
        evidence_texts: Vec::new(),
        touched: BTreeSet::new(),
        failed_reads: Vec::new(),
        searched_ok: BTreeSet::new(),
        watch,
        places_set_aside: 0,
        next_files,
        continues_before,
    };

    crate::logfile::agent_info(
        &run_id.to_string(),
        &format!(
            "run started: project {project}, trigger {}, model {model_name}, up to {} model calls",
            opts.trigger, opts.max_steps
        ),
    );
    for u in &unreadable {
        run.step_record("notice", "", "", &format!("not read: {u}"))
            .await;
    }
    if !run.next_files.is_empty() {
        let names: Vec<String> = run
            .next_files
            .iter()
            .map(|f| format!("{} ({}, {})", f.nid, f.filename, f.role))
            .collect();
        run.step_record(
            "notice",
            "",
            "",
            &format!(
                "{} file(s) given for this run only: {}",
                run.next_files.len(),
                names.join(", ")
            ),
        )
        .await;
    }
    run.report.unreadable = unreadable.clone();
    let mut reminded = false;
    let mut finished = false;
    let mut strikes = 0;
    let mut failures = 0;
    // Steps in a row that called nothing.
    let mut idle = 0;
    let mut last_error_sig: Option<String> = None;
    let mut error_repeats: usize = 0;
    const MAX_ERROR_REPEATS: usize = 4;
    let mut must_compact = false;
    for step in 0..opts.max_steps {
        // Older tool results go once the conversation passes the mark, a
        // share of the window (`KORESTRA_AGENT_CLEAR_AT_PERCENT`; 0 = never).
        if let Some(high) = clear_mark(
            crate::settings::var("KORESTRA_AGENT_CLEAR_AT_PERCENT").as_deref(),
            budget,
        ) {
            if let Some((before, after, n)) =
                clear_old_results(&mut messages, high, CLEAR_KEEP_TOKENS.min(high / 4))
            {
                run.step_record(
                    "notice",
                    "",
                    "",
                    &format!(
                        "cleared {n} older tool result(s) from the conversation ({before} → \
                         {after} tokens); their ids still work"
                    ),
                )
                .await;
            }
        }
        let used = tokens_of(&messages);
        let mut percent = (used + tools_tokens) * 100 / (budget + tools_tokens).max(1);
        // A conversation that would not fit at all is not sent trimmed for
        // the agent to summarise: the harness compacts it first.
        if messages.len() > 2 && percent >= 100 {
            run.compact_automatically(&mut messages, percent, budget, "it no longer fit")
                .await;
            must_compact = false;
            percent = (tokens_of(&messages) + tools_tokens) * 100 / (budget + tools_tokens).max(1);
        }
        run.report.context_peak = run.report.context_peak.max(percent.min(999));
        run.report.context = Some(crate::chat::ContextUse::of(
            tokens_of(&messages) + tools_tokens,
            budget + tools_tokens,
            opts.compact_at.min(100),
        ));
        let left = opts.max_steps - step;
        // Only a conversation with something beyond the rules and the notes
        // can be compacted; requiring it otherwise would loop.
        must_compact = messages.len() > 2 && (must_compact || percent >= opts.compact_at);
        let notice = context_notice(percent, opts.compact_at, must_compact, left);
        messages.push(AgentMessage {
            parts: Vec::new(),
            role: "user".into(),
            content: notice,
        });
        let withheld = crate::distill::withhold_secrets_in_messages(&mut messages);
        if withheld > 0 {
            run.step_record(
                "notice",
                "",
                "",
                &format!(
                    "withheld what looked like a credential in {withheld} message(s) before \
                     sending the conversation to the model"
                ),
            )
            .await;
        }
        let (fitted, _) = crate::chat::fit_messages(&messages, 1, budget);
        let sent = tokens_of(&fitted);
        let request = AgentRequest {
            context,
            purpose: "project-agent".into(),
            messages: fitted,
            allowed_ids: Default::default(),
            policy_epoch: "local".into(),
            budget: korestra_model::Budget {
                max_total_cost_micros: 50_000_000,
            },
            web_search: run.agent.web_search_on(),
            tools: tools.clone(),
        };
        run.report.model_calls += 1;
        let log_id = run_id.to_string();
        crate::logfile::agent_info(
            &log_id,
            &format!(
                "call {}/{}: asking {model_name} ({sent} tokens, context {percent}% used)",
                run.report.model_calls, opts.max_steps
            ),
        );
        let asked = std::time::Instant::now();
        let outcome = with_heartbeat(
            &log_id,
            "waiting for the model",
            // Streamed: a provider hands back its reasoning only on a stream.
            model.run_project_agent_step_streaming(&request, std::sync::Arc::new(|_| {})),
        )
        .await;
        crate::logfile::agent_info(
            &log_id,
            &format!(
                "call {}: {} after {:.1}s",
                run.report.model_calls,
                if outcome.is_ok() {
                    "answered"
                } else {
                    "failed"
                },
                asked.elapsed().as_secs_f32()
            ),
        );
        let step_result = match outcome {
            Ok(s) => {
                failures = 0;
                // What it reasoned before this step, shown with the run's
                // steps.
                if !s.thinking.trim().is_empty() {
                    run.step_record_long("thinking", &s.thinking, "", THINKING_SHOWN)
                        .await;
                }
                s
            }
            Err(korestra_model::GatewayError::ContextTooLong { .. }) => {
                run.step_record("notice", "", "", "the model said the context is too long")
                    .await;
                // Its real window is smaller than assumed: measure against
                // what was just refused from now on.
                budget = budget.min(sent).max(2_000);
                if messages.len() > 2 {
                    run.compact_automatically(
                        &mut messages,
                        percent,
                        budget,
                        "the model said the context is too long",
                    )
                    .await;
                    must_compact = false;
                } else {
                    // Only the rules and the notes: nothing left to compact.
                    failures += 1;
                    if failures >= MAX_FAILURES {
                        run.report.status = "failed".into();
                        run.report.error = Some(format!(
                            "the model {model_name} cannot read even the rules and the project \
                             brief (context too long); set LLM_CONTEXT_TOKENS to its real window"
                        ));
                        break;
                    }
                }
                continue;
            }
            Err(korestra_model::GatewayError::MalformedOutput(detail)) => {
                // Say what was wrong: asking again with the same
                // conversation tends to get the same reply.
                strikes += 1;
                run.step_record(
                    "notice",
                    "",
                    "",
                    &format!(
                        "the model's reply was not readable: {}",
                        truncate(&detail, 200)
                    ),
                )
                .await;
                if strikes >= MAX_STRIKES {
                    run.report.status = "failed".into();
                    run.report.error = Some(format!(
                        "the model's replies could not be read {strikes} times in a row: {detail}"
                    ));
                    break;
                }
                messages.push(AgentMessage {
                    parts: Vec::new(),
                    role: "user".into(),
                    content: format!(
                        "NOTICE: your last reply could not be read ({}). Call your tools again, \
                         at most {} calls; when you are done, call finish.",
                        truncate(&detail, 200),
                        korestra_model::MAX_PROJECT_AGENT_CALLS_PER_STEP
                    ),
                });
                continue;
            }
            // A token budget the owner set is reached: the run stops, like
            // at its step limit; retrying cannot help.
            Err(e @ korestra_model::GatewayError::BudgetExhausted { .. }) => {
                run.step_record("notice", "", "", &format!("stopped: {e}"))
                    .await;
                run.report.status = "stopped".into();
                run.report.error = Some(format!(
                    "stopped at the run's token budget (LLM_TOKEN_BUDGET): {e}; the next run \
                     continues from its notes"
                ));
                break;
            }
            Err(e) => {
                failures += 1;
                run.step_record("notice", "", "", &format!("model call failed: {e}"))
                    .await;
                // A model the provider does not offer will not appear on a
                // retry: say so at once.
                let missing = e.to_string().contains("(404)");
                if missing || failures >= MAX_FAILURES {
                    run.report.status = "failed".into();
                    run.report.error = Some(if missing {
                        format!(
                            "the model {model_name} is not offered by the provider — set \
                             LLM_MODEL to a model `korestra models` lists ({e})"
                        )
                    } else {
                        format!("the model failed {failures} times in a row: {e}")
                    });
                    break;
                }
                if failures >= MAX_FAILURES {
                    run.report.status = "failed".into();
                    run.report.error =
                        Some(format!("the model failed {failures} times in a row: {e}"));
                    break;
                }
                continue;
            }
        };
        match step_result.step {
            // Nothing to call: told once, then the run is over.
            AgentStep::Tools(calls) if calls.is_empty() => {
                strikes = 0;
                idle += 1;
                if idle >= 2 {
                    run.step_record(
                        "notice",
                        "",
                        &truncate(&step_result.raw, 300),
                        "the model had nothing more to call",
                    )
                    .await;
                    if run.report.summary.is_empty() {
                        run.report.summary =
                            "ended: the model had nothing more to call (it sent no tool calls \
                             twice in a row)"
                                .into();
                    }
                    finished = true;
                    break;
                }
                // What it did send is kept (short), so the shape can be seen.
                run.step_record(
                    "notice",
                    "",
                    &truncate(&step_result.raw, 300),
                    "the model sent no tool calls",
                )
                .await;
                messages.push(AgentMessage {
                    parts: Vec::new(),
                    role: "assistant".into(),
                    content: truncate(&step_result.raw, 2_000),
                });
                messages.push(AgentMessage {
                    parts: Vec::new(),
                    role: "user".into(),
                    content: "NOTICE: your reply listed no tool calls, which does nothing. If you \
                              are done, call save_notes and then finish {\"summary\": \"…\"}; \
                              otherwise call the next tool. Never call a tool only to have \
                              something to call."
                        .into(),
                });
            }
            AgentStep::Tools(calls) => {
                strikes = 0;
                idle = 0;
                messages.push(AgentMessage {
                    parts: Vec::new(),
                    role: "assistant".into(),
                    content: step_result.raw,
                });
                let mut results = Vec::new();
                let mut compacted: Option<String> = None;
                for call in &calls {
                    run.report.tool_calls += 1;
                    if let Some(p) = crate::chat::provider_of(&call.tool) {
                        run.touched.insert(p.to_string());
                    }
                    let began = std::time::Instant::now();
                    let (result, _) = with_heartbeat(
                        &run_id.to_string(),
                        &format!("running {}", call.tool),
                        run.run_tool(call, must_compact),
                    )
                    .await;
                    if began.elapsed().as_secs() >= 5 {
                        crate::logfile::agent_info(
                            &run_id.to_string(),
                            &format!("{} took {:.1}s", call.tool, began.elapsed().as_secs_f32()),
                        );
                    }
                    // Coverage: a read that failed, by the
                    // place it named — none for a search (a search this run
                    // was not offered read nothing) — and the providers a
                    // search naming no place worked for.
                    let named = crate::chat::place_of_call(&call.tool, &call.args);
                    let provider = named
                        .as_ref()
                        .map(|(p, _, _)| *p)
                        .or_else(|| crate::chat::provider_of(&call.tool));
                    match (
                        provider,
                        result
                            .get("result")
                            .and_then(|r| r.get("error"))
                            .and_then(|e| e.as_str()),
                    ) {
                        (Some(_), Some(e)) if named.is_none() && crate::chat::not_offered(e) => {}
                        (Some(provider), Some(e)) => {
                            let (place, item) = named.map(|(_, p, i)| (p, i)).unwrap_or_default();
                            run.failed_reads.push(crate::coverage::FailedRead {
                                provider: provider.to_string(),
                                place,
                                item,
                                tool: call.tool.clone(),
                                error: e.to_string(),
                            });
                        }
                        (Some(provider), None) if named.is_none() => {
                            run.searched_ok.insert(provider.to_string());
                        }
                        _ => {}
                    }
                    let outcome = result
                        .get("result")
                        .map(|r| {
                            r.get("error")
                                .and_then(|e| e.as_str())
                                .map(|e| format!("error: {e}"))
                                .or_else(|| {
                                    r.get("outcome").and_then(|o| o.as_str()).map(String::from)
                                })
                                .unwrap_or_else(|| truncate(&r.to_string(), 200))
                        })
                        .unwrap_or_default();
                    // What was ignored keeps no description, not even in
                    // the step log.
                    let detail = match result.get("result").and_then(|r| r.get("ignored")) {
                        Some(ids) => json!({"ignored": ids}).to_string(),
                        None => call.args.to_string(),
                    };
                    run.step_record("tool", &call.tool, &detail, &outcome).await;
                    match call.tool.as_str() {
                        "compact" => {
                            compacted = Some(arg(call, &["summary", "text"]));
                        }
                        "finish" => {
                            run.report.summary = truncate(&arg(call, &["summary", "text"]), 2_000);
                            run.report.backlog = more_to_read(&call.args);
                            finished = true;
                        }
                        _ => {}
                    }
                    results.push(result);
                }
                if let Some(summary) = compacted {
                    run.report.compactions += 1;
                    must_compact = false;
                    let system = messages[0].clone();
                    messages = vec![
                        system,
                        AgentMessage { parts: Vec::new(),
                            role: "user".into(),
                            content: format!(
                                "NOTES FROM EARLIER IN THIS RUN (you compacted the conversation): {}\n\
                                 L ids name the same items for good; S and U ids handed out \
                                 earlier in this run are still valid.",
                                withhold_secret_lines(&summary).0
                            ),
                        },
                    ];
                    run.step_record(
                        "compact",
                        "compact",
                        "",
                        "conversation replaced by the summary",
                    )
                    .await;
                } else if must_compact && !finished {
                    // Told to compact and did not: the harness does it.
                    run.compact_automatically(
                        &mut messages,
                        percent,
                        budget,
                        "you did not call compact",
                    )
                    .await;
                    must_compact = false;
                } else {
                    messages.push(AgentMessage {
                        // The images of what it read.
                        parts: run.agent.take_parts(),
                        role: "user".into(),
                        content: format!(
                            "TOOL_RESULTS_DATA: {}",
                            serde_json::to_string(&results).unwrap_or_default()
                        ),
                    });
                }
                run.save_progress("running", false).await;
                // Once, before it ends: the linked sources it did not look
                // at (seen live: a Slack channel left out entirely).
                if finished && !reminded {
                    let missed: Vec<String> = to_cover
                        .iter()
                        .filter(|(_, _, provider)| !run.touched.contains(provider))
                        .map(|(label, url, _)| format!("- {label}: {url}"))
                        .collect();
                    if !missed.is_empty() {
                        reminded = true;
                        finished = false;
                        run.step_record(
                            "notice",
                            "",
                            "",
                            &format!("reminded of {} link(s) not looked at", missed.len()),
                        )
                        .await;
                        messages.push(AgentMessage { parts: Vec::new(),
                            role: "user".into(),
                            content: format!(
                                "NOTICE: before you finish — you have not looked at these links in this \
                                 run:\n{}\nLook at them now, or call finish again if there is nothing \
                                 to read there.",
                                missed.join("\n")
                            ),
                        });
                    }
                }
                if finished {
                    break;
                }
                let step_errors: BTreeSet<String> = results
                    .iter()
                    .filter_map(|r| {
                        let tool = r.get("tool")?.as_str()?;
                        let err = r.get("result")?.get("error")?.as_str()?;
                        Some(format!("{tool}: {err}"))
                    })
                    .collect();
                let all_errored = !results.is_empty()
                    && results
                        .iter()
                        .all(|r| r.get("result").and_then(|v| v.get("error")).is_some());
                if all_errored && !step_errors.is_empty() {
                    let sig = step_errors.into_iter().collect::<Vec<_>>().join("; ");
                    if last_error_sig.as_deref() == Some(sig.as_str()) {
                        error_repeats += 1;
                    } else {
                        last_error_sig = Some(sig.clone());
                        error_repeats = 1;
                    }
                    if error_repeats >= MAX_ERROR_REPEATS {
                        let msg = format!(
                            "stopped after {error_repeats} consecutive model calls where every \
                             tool call failed with the same error ({})",
                            truncate(&sig, 200)
                        );
                        run.step_record("notice", "", "", &msg).await;
                        run.report.status = "failed".into();
                        run.report.error = Some(msg);
                        break;
                    }
                    if error_repeats == 2 {
                        messages.push(AgentMessage {
                            parts: Vec::new(),
                            role: "user".into(),
                            content: format!(
                                "NOTICE: every tool call in the last {error_repeats} steps failed \
                                 with the exact same error ({}). Fix the arguments you are \
                                 passing, or call save_notes and finish if you cannot proceed.",
                                truncate(&sig, 200)
                            ),
                        });
                    }
                } else {
                    last_error_sig = None;
                    error_repeats = 0;
                }
            }
            AgentStep::Answer { .. } => {
                strikes += 1;
                messages.push(AgentMessage {
                    parts: Vec::new(),
                    role: "assistant".into(),
                    content: truncate(&step_result.raw, 2_000),
                });
                messages.push(AgentMessage {
                    parts: Vec::new(),
                    role: "user".into(),
                    content: "NOTICE: act only through tool calls. Call finish when you are done."
                        .into(),
                });
                // What it wrote instead is shown, not only that it did.
                run.step_record_long(
                    "reply",
                    &step_result.raw,
                    "the model replied without tool calls",
                    REPLY_SHOWN,
                )
                .await;
                if strikes >= MAX_STRIKES {
                    // Nothing was done: a failed run, not one that ended.
                    run.report.status = "failed".into();
                    run.report.error = Some(format!(
                        "the model replied without tool calls {strikes} times in a row"
                    ));
                    run.report.summary = truncate(&step_result.raw, 2_000);
                    break;
                }
            }
        }
    }

    if run.report.status == "running" {
        run.report.status = if finished { "done" } else { "stopped" }.into();
        // Stopped at its limit: what it did not reach is still to read.
        if !finished {
            run.report.backlog = true;
        }
        if !finished && run.report.summary.is_empty() {
            run.report.summary = format!(
                "stopped after {} model call(s) without finishing; the next run continues from the notes",
                run.report.model_calls
            );
        }
    }
    // Each link and watched place: read now, or failed now.
    let read: Vec<(String, Value)> = run
        .agent
        .records
        .values()
        .map(|r| (r.key.clone(), r.record.clone()))
        .collect();
    let reads = crate::coverage::RunReads {
        read: &read,
        failed: &run.failed_reads,
        searched_ok: &run.searched_ok,
        confined: !wide,
    };
    if let Err(e) = crate::coverage::record_run(pool, tenant, project, run_id, reads).await {
        tracing::warn!(error = %e, "coverage of the run could not be recorded");
    }
    // The watched places this run read from, by what it read.
    if let Some(watch) = &run.watch {
        let read: Vec<Uuid> = watch
            .rows
            .iter()
            .filter(|(_, w)| {
                run.agent
                    .looked
                    .iter()
                    .any(|(what, id)| crate::agent_sources::looked_at(&w.place, what, id))
                    || run
                        .agent
                        .records
                        .values()
                        .any(|r| crate::agent_sources::covers(&w.place, &r.key, &r.record))
            })
            .map(|(_, w)| w.id)
            .collect();
        if let Err(e) =
            crate::agent_sources::mark_checked(pool, tenant, project, run_id, &read).await
        {
            run.step_record(
                "notice",
                "",
                "",
                &format!("watched places not updated: {e}"),
            )
            .await;
        }
    }
    let log_id = run_id.to_string();
    crate::logfile::agent_info(
        &log_id,
        &format!(
            "loop ended ({}): {} model call(s), {} tool call(s); finishing up",
            run.report.status, run.report.model_calls, run.report.tool_calls
        ),
    );
    // Published at the end, exactly as a reading pass does: only what
    // conflicts with nothing recorded or proposed.
    if opts.auto_publish {
        run.step_record(
            "notice",
            "",
            "",
            "finishing: publishing statements that conflict with nothing",
        )
        .await;
        let began = std::time::Instant::now();
        let published = tokio::time::timeout(
            FINISHING_LIMIT,
            with_heartbeat(
                &log_id,
                "publishing",
                crate::inbox::auto_publish_ready(
                    pool,
                    tenant,
                    project,
                    *context.principal_id.as_uuid(),
                ),
            ),
        )
        .await;
        match published {
            Ok(Ok(n)) => run.report.published = n,
            Ok(Err(e)) => run.report.error = Some(format!("publication failed: {e}")),
            Err(_) => {
                run.report.error = Some(format!(
                    "publication did not finish within {} minutes and was left; the next run publishes what is ready",
                    FINISHING_LIMIT.as_secs() / 60
                ))
            }
        }
        crate::logfile::agent_info(
            &log_id,
            &format!(
                "published {} in {:.1}s",
                run.report.published,
                began.elapsed().as_secs_f32()
            ),
        );
    }
    if !run.report.unreadable.is_empty() {
        let list = run.report.unreadable.join("; ");
        run.report.summary = if run.report.summary.is_empty() {
            format!("not read: {list}")
        } else {
            format!("{} — not read: {list}", run.report.summary)
        };
    }
    // A run that ends clears the next-run instruction it was given (a run
    // that failed leaves it for the next; a newer one set meanwhile stays).
    if matches!(run.report.status.as_str(), "done" | "stopped") && !next.trim().is_empty() {
        let _ = sqlx::query(
            "UPDATE projects SET agent_instructions_next = '', agent_instructions_next_at = NULL
              WHERE tenant_id = $1 AND id = $2 AND agent_instructions_next = $3
                AND agent_instructions_next_at IS NOT DISTINCT FROM $4",
        )
        .bind(tenant)
        .bind(project)
        .bind(&next)
        .bind(next_at)
        .execute(pool)
        .await;
    }
    // The file given for this run: removed when the
    // run ends, kept when it failed or when a continuation will follow.
    let headway = run.report.references_stored + run.report.proposals + run.report.set_aside;
    if let Err(e) = crate::next_files::settle(
        pool,
        tenant,
        project,
        run_id,
        crate::next_files::RunEnd {
            trigger: opts.trigger,
            status: &run.report.status,
            backlog: run.report.backlog,
            headway,
            continues_before: run.continues_before,
        },
    )
    .await
    {
        tracing::warn!(error = %e, "a file given for this run could not be removed");
    }
    if run.report.references_stored > 0 {
        crate::rag::sync_new_references(pool, tenant, project, 200).await;
    }
    if run.report.published > 0 || run.report.settled > 0 {
        crate::rag::sync_new_claims(pool, tenant, project, 200).await;
        run.step_record(
            "notice",
            "",
            "",
            "finishing: rewriting the project memory document",
        )
        .await;
        let began = std::time::Instant::now();
        let memory = tokio::time::timeout(
            FINISHING_LIMIT,
            with_heartbeat(
                &log_id,
                "rewriting the memory document",
                crate::memory::refresh_after_publication(pool, model, model_name, tenant, project),
            ),
        )
        .await;
        run.report.memory = Some(memory.unwrap_or_else(|_| {
            format!(
                "the memory document rewrite did not finish within {} minutes and was left",
                FINISHING_LIMIT.as_secs() / 60
            )
        }));
        crate::logfile::agent_info(
            &log_id,
            &format!(
                "memory document: {} ({:.1}s)",
                one_line(run.report.memory.as_deref().unwrap_or(""), 160),
                began.elapsed().as_secs_f32()
            ),
        );
    }
    if let Some(n) = &opts.notifier {
        let _ = tokio::time::timeout(
            std::time::Duration::from_secs(60),
            crate::notify::notify_project(pool, tenant, project, n.as_ref()),
        )
        .await;
    }
    run.report.notes = run.notes.clone().unwrap_or_else(|| {
        previous
            .as_ref()
            .map(|(_, n)| n.clone())
            .unwrap_or_default()
    });
    if run.notes.is_none() {
        run.notes = Some(run.report.notes.clone());
    }
    let status = run.report.status.clone();
    run.save_progress(&status, true).await;
    let _ = crate::checkpoints::finished(
        pool,
        tenant,
        project,
        "agent",
        "",
        &if status == "failed" {
            format!("failed: {}", run.report.error.clone().unwrap_or_default())
        } else {
            "succeeded".into()
        },
        json!({"run": run_id, "status": status, "references": run.report.references_stored,
               "proposals": run.report.proposals, "published": run.report.published}),
    )
    .await;
    crate::logfile::agent_info(
        &log_id,
        &format!(
            "run over: {status}{} — {} reference(s), {} proposal(s), {} published, {} settled; \
             nothing more is running for this run",
            run.report
                .error
                .as_deref()
                .map(|e| format!(" ({})", one_line(e, 160)))
                .unwrap_or_default(),
            run.report.references_stored,
            run.report.proposals,
            run.report.published,
            run.report.settled
        ),
    );
    Ok(run.report)
}

/// The longest the work after the last step (publishing, rewriting the
/// memory document) may take before the run moves on.
const FINISHING_LIMIT: std::time::Duration = std::time::Duration::from_secs(60 * 60);

/// Await `work`, saying in the agent log every 30 seconds that it is still
/// going — so a call that takes long is seen, not guessed at.
async fn with_heartbeat<F: std::future::Future>(run: &str, what: &str, work: F) -> F::Output {
    let began = std::time::Instant::now();
    let period = std::time::Duration::from_secs(30);
    let mut tick = tokio::time::interval_at(tokio::time::Instant::now() + period, period);
    tokio::pin!(work);
    loop {
        tokio::select! {
            out = &mut work => return out,
            _ = tick.tick() => crate::logfile::agent_info(
                run,
                &format!("still {what} ({}s)", began.elapsed().as_secs()),
            ),
        }
    }
}

/// `finish {"more": true}` (or "yes", "true").
fn more_to_read(args: &Value) -> bool {
    match args.get("more") {
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) => matches!(s.trim().to_ascii_lowercase().as_str(), "true" | "yes"),
        _ => false,
    }
}

// ---------------------------------------------------------------------------
// HTTP surface
// ---------------------------------------------------------------------------

use crate::chat::one_line;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::Json;

use crate::caller::{ApiError, Caller};
use crate::AppState;

fn refusal(code: StatusCode, error: &str, detail: String) -> ApiError {
    (code, Json(json!({"error": error, "detail": detail})))
}

/// Whether a run holds the project now (this process or another).
pub async fn is_running(pool: &PgPool, project: Uuid) -> bool {
    let (k1, k2) = crate::pipeline::project_lock_key(project);
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM pg_locks
                         WHERE locktype = 'advisory' AND granted AND objsubid = 2
                           AND database = (SELECT oid FROM pg_database
                                            WHERE datname = current_database())
                           AND classid::bigint = $1 AND objid::bigint = $2)",
    )
    .bind(i64::from(k1 as u32))
    .bind(i64::from(k2 as u32))
    .fetch_one(pool)
    .await
    .unwrap_or(false)
}

/// Start a run in the background: the model from the environment, the
/// project's own tools. `Ok(None)` when one is running already.
pub async fn spawn_run(
    state: &AppState,
    context: RequestContext,
    project: Uuid,
    trigger: &'static str,
    instruction: Option<String>,
) -> Result<Option<String>, ApiError> {
    let Some(pool) = state.pg.clone() else {
        return Err(refusal(
            StatusCode::SERVICE_UNAVAILABLE,
            "ledger_unavailable",
            "no database is connected".into(),
        ));
    };
    // Archiving stops the agent: a run is not started for an archived project.
    let lifecycle = korestra_storage::lifecycle::ProjectLifecycleService::new(pool.clone())
        .state(
            context.tenant_id,
            korestra_domain::ProjectId::from_uuid(project),
        )
        .await;
    if matches!(
        lifecycle,
        Ok(korestra_storage::lifecycle::LifecycleState::Archived)
    ) {
        return Err(refusal(
            StatusCode::CONFLICT,
            "project_archived",
            "this project is archived: unarchive it on Settings → Archive or delete to run its \
             agent"
                .into(),
        ));
    }
    if let Some(reason) =
        crate::rag::conversion_lock_reason(&pool, *context.tenant_id.as_uuid(), project).await
    {
        return Err(refusal(StatusCode::CONFLICT, "rag_converting", reason));
    }
    let (model, settings) = match crate::llm::extraction_model().await {
        Ok(Some(m)) => m,
        Ok(None) => {
            return Err(refusal(
                StatusCode::SERVICE_UNAVAILABLE,
                "model_not_configured",
                "no model is set for this project: set one on its Settings → Model".into(),
            ))
        }
        Err(e) => {
            return Err(refusal(
                StatusCode::SERVICE_UNAVAILABLE,
                "model_misconfigured",
                e,
            ))
        }
    };
    if is_running(&pool, project).await {
        return Ok(None);
    }
    let evidence = state.evidence.clone();
    let shared = state.shared.is_some();
    // What the screen says the run reads with: the model's name for people.
    let model_name = crate::llm::display_name(&settings.model);
    crate::settings::spawn(async move {
        let live = crate::live::LiveConnectors::fresh(context.tenant_id).await;
        let mut opts = RunOptions::from_env(trigger, shared);
        opts.instruction = instruction;
        opts.notifier = Some(if shared {
            std::sync::Arc::new(crate::notify::InAppOnly::new(
                "off (shared mode: in-app only)",
            ))
        } else {
            crate::notify::notifier_from_env()
        });
        let r = run_project_agent(
            &pool,
            &evidence,
            &model,
            &settings.model,
            Some(&live),
            context,
            project,
            opts,
        )
        .await;
        eprintln!(
            "{}",
            crate::agent_worker::describe_run(&project.to_string(), &r.map_err(|e| e.to_string()))
        );
    });
    Ok(Some(model_name))
}

/// `POST /api/v1/projects/{id}/agent/run`: run the project agent now.
pub async fn start_agent_run(
    State(state): State<AppState>,
    caller: Caller,
    Path(project_id): Path<Uuid>,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    state
        .authorize(
            &caller,
            Some(ProjectId::from_uuid(project_id)),
            korestra_domain::authz::Action::ProposeClaim,
        )
        .await?;
    match spawn_run(&state, caller.context, project_id, "manual", None).await? {
        Some(model) => Ok((
            StatusCode::ACCEPTED,
            Json(json!({"started": true, "running": true, "model": model})),
        )),
        None => Ok((
            StatusCode::ACCEPTED,
            Json(json!({"started": false, "running": true})),
        )),
    }
}

/// `POST /api/v1/projects/{id}/conflicts/verify`: "Check conflicts again" —
/// a run told to look for the answer to every open conflict.
pub async fn verify_conflicts(
    State(state): State<AppState>,
    caller: Caller,
    Path(project_id): Path<Uuid>,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    state
        .authorize(
            &caller,
            Some(ProjectId::from_uuid(project_id)),
            korestra_domain::authz::Action::ProposeClaim,
        )
        .await?;
    match spawn_run(
        &state,
        caller.context,
        project_id,
        "verify",
        Some(VERIFY_INSTRUCTION.into()),
    )
    .await?
    {
        Some(model) => Ok((
            StatusCode::ACCEPTED,
            Json(json!({"started": true, "running": true, "model": model})),
        )),
        None => Ok((
            StatusCode::ACCEPTED,
            Json(json!({"started": false, "running": true,
                        "detail": "a run is already going for this project"})),
        )),
    }
}

/// The longest instruction the owner may give (each field).
pub const MAX_INSTRUCTION_CHARS: usize = 4_000;

#[derive(Debug, serde::Deserialize)]
pub struct InstructionsRequest {
    #[serde(default)]
    pub always: Option<String>,
    #[serde(default)]
    pub next: Option<String>,
}

/// `GET /api/v1/projects/{id}/agent/instructions`
pub async fn get_instructions(
    State(state): State<AppState>,
    caller: Caller,
    Path(project_id): Path<Uuid>,
) -> Result<Json<Value>, ApiError> {
    state
        .authorize(
            &caller,
            Some(ProjectId::from_uuid(project_id)),
            korestra_domain::authz::Action::ReadContent,
        )
        .await?;
    let pool = state.pg.clone().ok_or_else(|| {
        refusal(
            StatusCode::SERVICE_UNAVAILABLE,
            "ledger_unavailable",
            "no database is connected".into(),
        )
    })?;
    instructions_json(&pool, *caller.context.tenant_id.as_uuid(), project_id)
        .await
        .map(Json)
}

async fn instructions_json(pool: &PgPool, tenant: Uuid, project: Uuid) -> Result<Value, ApiError> {
    let row: Option<(String, String, Option<chrono::DateTime<chrono::Utc>>)> = sqlx::query_as(
        "SELECT agent_instructions_always, agent_instructions_next, agent_instructions_next_at
           FROM projects WHERE tenant_id = $1 AND id = $2",
    )
    .bind(tenant)
    .bind(project)
    .fetch_optional(pool)
    .await
    .map_err(|e| {
        refusal(
            StatusCode::INTERNAL_SERVER_ERROR,
            "instructions_failed",
            e.to_string(),
        )
    })?;
    let (always, next, next_at) = row.ok_or_else(|| {
        refusal(
            StatusCode::NOT_FOUND,
            "project_not_found",
            "no such project".into(),
        )
    })?;
    Ok(
        json!({"always": always, "next": next, "next_set_at": next_at,
              "max_chars": MAX_INSTRUCTION_CHARS}),
    )
}

/// `PUT /api/v1/projects/{id}/agent/instructions` `{"always": "…", "next": "…"}`
/// — either may be left out to keep it; an empty string clears it.
pub async fn put_instructions(
    State(state): State<AppState>,
    caller: Caller,
    Path(project_id): Path<Uuid>,
    Json(req): Json<InstructionsRequest>,
) -> Result<Json<Value>, ApiError> {
    state
        .authorize(
            &caller,
            Some(ProjectId::from_uuid(project_id)),
            korestra_domain::authz::Action::ManageSources,
        )
        .await?;
    let pool = state.pg.clone().ok_or_else(|| {
        refusal(
            StatusCode::SERVICE_UNAVAILABLE,
            "ledger_unavailable",
            "no database is connected".into(),
        )
    })?;
    for text in [&req.always, &req.next].into_iter().flatten() {
        if text.trim().chars().count() > MAX_INSTRUCTION_CHARS {
            return Err(refusal(
                StatusCode::UNPROCESSABLE_ENTITY,
                "instructions_too_long",
                format!("each instruction is at most {MAX_INSTRUCTION_CHARS} characters"),
            ));
        }
    }
    let tenant = *caller.context.tenant_id.as_uuid();
    let fail = |e: sqlx::Error| {
        refusal(
            StatusCode::INTERNAL_SERVER_ERROR,
            "instructions_failed",
            e.to_string(),
        )
    };
    if let Some(always) = &req.always {
        sqlx::query(
            "UPDATE projects SET agent_instructions_always = $3, updated_at = NOW()
              WHERE tenant_id = $1 AND id = $2",
        )
        .bind(tenant)
        .bind(project_id)
        .bind(always.trim())
        .execute(&pool)
        .await
        .map_err(fail)?;
    }
    if let Some(next) = &req.next {
        sqlx::query(
            "UPDATE projects SET agent_instructions_next = $3,
                                 agent_instructions_next_at = CASE WHEN $3 = '' THEN NULL ELSE NOW() END,
                                 updated_at = NOW()
              WHERE tenant_id = $1 AND id = $2",
        )
        .bind(tenant)
        .bind(project_id)
        .bind(next.trim())
        .execute(&pool)
        .await
        .map_err(fail)?;
    }
    instructions_json(&pool, tenant, project_id).await.map(Json)
}

/// `GET /api/v1/projects/{id}/agent/runs`: the recent runs, and the steps of
/// the latest.
pub async fn list_agent_runs(
    State(state): State<AppState>,
    caller: Caller,
    Path(project_id): Path<Uuid>,
) -> Result<Json<Value>, ApiError> {
    state
        .authorize(
            &caller,
            Some(ProjectId::from_uuid(project_id)),
            korestra_domain::authz::Action::ReadContent,
        )
        .await?;
    let Some(pool) = state.pg.clone() else {
        return Err(refusal(
            StatusCode::SERVICE_UNAVAILABLE,
            "ledger_unavailable",
            "no database is connected".into(),
        ));
    };
    let fail = |e: sqlx::Error| {
        refusal(
            StatusCode::INTERNAL_SERVER_ERROR,
            "runs_failed",
            e.to_string(),
        )
    };
    let tenant = *caller.context.tenant_id.as_uuid();
    let rows = sqlx::query(
        "SELECT id, trigger, status, model, search_mode, model_calls, tool_calls,
                references_stored, proposals, published, conflicts, set_aside, compactions,
                context_peak, summary, notes, error, started_at, finished_at,
                input_tokens, cache_read_tokens, cache_write_tokens, output_tokens,
                cost_usd::float8 AS cost_usd, price_source, context
           FROM agent_runs WHERE tenant_id = $1 AND project_id = $2
          ORDER BY started_at DESC LIMIT 20",
    )
    .bind(tenant)
    .bind(project_id)
    .fetch_all(&pool)
    .await
    .map_err(fail)?;
    let runs: Vec<Value> = rows
        .iter()
        .map(|r| {
            json!({
                "id": r.get::<Uuid, _>("id"),
                "trigger": r.get::<String, _>("trigger"),
                "status": r.get::<String, _>("status"),
                "model": r.get::<Option<String>, _>("model"),
                "search_mode": r.get::<String, _>("search_mode"),
                "model_calls": r.get::<i32, _>("model_calls"),
                "tool_calls": r.get::<i32, _>("tool_calls"),
                "references_stored": r.get::<i32, _>("references_stored"),
                "proposals": r.get::<i32, _>("proposals"),
                "published": r.get::<i32, _>("published"),
                "conflicts": r.get::<i32, _>("conflicts"),
                "set_aside": r.get::<i32, _>("set_aside"),
                "compactions": r.get::<i32, _>("compactions"),
                "context_peak": r.get::<i32, _>("context_peak"),
                // How full its context is (now, while it runs; at its last
                // step after).
                "context": r.get::<Option<Value>, _>("context"),
                "summary": r.get::<String, _>("summary"),
                "notes": r.get::<String, _>("notes"),
                "error": r.get::<Option<String>, _>("error"),
                "started_at": r.get::<chrono::DateTime<chrono::Utc>, _>("started_at"),
                "finished_at": r.get::<Option<chrono::DateTime<chrono::Utc>>, _>("finished_at"),
                "input_tokens": r.get::<i64, _>("input_tokens"),
                "cache_read_tokens": r.get::<i64, _>("cache_read_tokens"),
                "cache_write_tokens": r.get::<i64, _>("cache_write_tokens"),
                "output_tokens": r.get::<i64, _>("output_tokens"),
                "cost_usd": r.get::<Option<f64>, _>("cost_usd"),
                "price_source": r.get::<String, _>("price_source"),
            })
        })
        .collect();
    let steps: Vec<Value> = match rows.first() {
        Some(latest) => sqlx::query(
            "SELECT n, kind, tool, detail, outcome, at FROM agent_steps
              WHERE tenant_id = $1 AND project_id = $2 AND run_id = $3 ORDER BY n",
        )
        .bind(tenant)
        .bind(project_id)
        .bind(latest.get::<Uuid, _>("id"))
        .fetch_all(&pool)
        .await
        .map_err(fail)?
        .iter()
        .map(|s| {
            json!({
                "n": s.get::<i32, _>("n"),
                "kind": s.get::<String, _>("kind"),
                "tool": s.get::<String, _>("tool"),
                "detail": s.get::<String, _>("detail"),
                "outcome": s.get::<String, _>("outcome"),
                "at": s.get::<chrono::DateTime<chrono::Utc>, _>("at"),
            })
        })
        .collect(),
        None => vec![],
    };
    let lock_reason = crate::rag::conversion_lock_reason(&pool, tenant, project_id).await;
    Ok(Json(json!({
        "running": is_running(&pool, project_id).await,
        "rag_locked": lock_reason.is_some(),
        "rag_lock_reason": lock_reason,
        "runs": runs,
        "latest_steps": steps,
    })))
}

/// Runs a stopped process left `running`.
pub async fn close_interrupted(pool: &PgPool) {
    let _ = sqlx::query(concat!(
        "UPDATE agent_runs SET status = 'failed', finished_at = NOW(),
                error = 'interrupted: ",
        korestra_domain::product!(),
        " stopped during the run'
          WHERE status = 'running'"
    ))
    .execute(pool)
    .await;
}

#[cfg(test)]
mod tests {
    /// Every tool the project agent and chat describe in their guides
    /// becomes a native tool, and nothing else does:
    /// a tool left in the context would be one the model cannot call.
    #[test]
    fn every_guide_tool_becomes_a_native_tool() {
        let guide = format!(
            "{}{}{}{}{}{}",
            super::WRITE_TOOLS,
            crate::agent_feedback::tools(),
            crate::agent_sources::TOOLS,
            crate::next_files::READ_NEXT_FILE_TOOL,
            crate::chat_actions::CHAT_WRITE_TOOLS,
            crate::custom_agents::propose_agent_tool(),
        );
        let set = korestra_model::ToolSet::from_guide(&guide);
        let names: Vec<&str> = set.defs.iter().map(|d| d.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "store_reference",
                "store_items",
                "propose_memory",
                "ignore",
                "set_aside",
                "settle_conflict",
                "list_open_conflicts",
                "list_uploads",
                "read_upload",
                "save_notes",
                "compact",
                "finish",
                "propose_loop",
                "close_loop",
                "give_feedback",
                "list_feedback",
                "resolve_feedback",
                "learn",
                "watch_source",
                "unwatch_source",
                "list_watched_sources",
                "read_next_file",
                "list_conflicts",
                "answer_conflict",
                "correct_memory",
                "add_memory",
                "withdraw_memory",
                "add_note",
                "propose_agent",
                "list_agents",
                "propose_agent_change",
            ]
        );
        for d in &set.defs {
            assert!(!d.description.trim().is_empty(), "{}", d.name);
            assert_eq!(d.parameters["type"], "object", "{}", d.name);
        }
        let by = |n: &str| set.defs.iter().find(|d| d.name == n).unwrap();
        let memory = &by("propose_memory").parameters["properties"];
        assert_eq!(memory["evidence"]["type"], "array");
        assert_eq!(memory["statements"]["type"], "array");
        let aside = &by("set_aside").parameters["properties"];
        assert_eq!(aside["whole"]["type"], "boolean");
        assert_eq!(aside["url"]["type"], "string");
        assert!(by("watch_source").parameters["properties"]["source"].is_object());
        assert!(
            by("give_feedback").description.contains("finding —"),
            "{}",
            by("give_feedback").description
        );
        assert_eq!(
            by("finish").parameters["properties"]["more"]["type"],
            "boolean"
        );
        // The guide's other lines stay as context.
        assert!(set.context.contains("Your tools for recording"));
        assert!(set.context.contains("Places you watch are where you look"));
        assert!(!set.context.contains("- store_reference"));
        // Every catalog tool, with its documented arguments.
        for spec in crate::tool_catalog::CATALOG
            .iter()
            .filter(|t| !t.how.is_empty())
        {
            let mut one =
                korestra_model::ToolSet::from_guide(&crate::tool_catalog::guide_line(spec));
            assert_eq!(one.defs.len(), 1, "{}", spec.name);
            assert_eq!(one.defs[0].name, spec.name);
            one.set_parameters(spec.name, crate::tool_catalog::parameters(spec));
            let props = &one.defs[0].parameters["properties"];
            for p in spec.params {
                assert!(props.get(p.name).is_some(), "{} {}", spec.name, p.name);
            }
            let required: Vec<&str> = spec
                .params
                .iter()
                .filter(|p| p.required)
                .map(|p| p.name)
                .collect();
            if !required.is_empty() {
                assert_eq!(
                    one.defs[0].parameters["required"],
                    serde_json::json!(required),
                    "{}",
                    spec.name
                );
            }
        }
    }

    use super::{
        clear_mark, clear_old_results, compact_percent_of, context_notice, decode_structured_args,
        evidence_entries, tokens_of,
    };
    use korestra_model::AgentMessage;
    use serde_json::json;

    fn msg(role: &str, content: String) -> AgentMessage {
        AgentMessage {
            parts: Vec::new(),
            role: role.into(),
            content,
        }
    }

    /// A conversation of `steps` reads, each returning one long page.
    fn conversation(steps: usize) -> Vec<AgentMessage> {
        let mut m = vec![msg("system", "rules".into()), msg("user", "brief".into())];
        for i in 0..steps {
            m.push(msg(
                "assistant",
                format!(
                    "{{\"type\":\"tool_calls\",\"calls\":[{{\"tool\":\"confluence_read_page\",\"args\":{{\"id\":\"{i}\"}}}}],\"note\":\"{}\"}}",
                    "why ".repeat(200)
                ),
            ));
            let results = json!([
                {"tool": "confluence_read_page", "args": {"id": i.to_string()},
                 "result": {"id": format!("Lpage{i:04}"), "title": format!("Page {i}"),
                            "text": format!("PAGE-{i}-TEXT {}", "words ".repeat(3_000))}},
                {"tool": "store_reference", "args": {"id": format!("Lpage{i:04}")},
                 "result": {"stored": format!("Lpage{i:04}")}}
            ]);
            m.push(msg("user", format!("TOOL_RESULTS_DATA: {results}")));
            m.push(msg("user", format!("NOTICE: {i}% used")));
        }
        m
    }

    /// The agent's context is compacted at a percent of the window, 80 by
    /// default, and old tool results are cleared at a percent too (0 means
    /// never; compaction still removes them).
    #[test]
    fn compaction_and_clearing_are_percentages_of_the_window() {
        assert_eq!(compact_percent_of(None), 80, "default");
        assert_eq!(compact_percent_of(Some(" 70 ")), 70);
        assert_eq!(compact_percent_of(Some("100")), 100);
        for bad in ["0", "9", "101", "lots", ""] {
            assert_eq!(compact_percent_of(Some(bad)), 80, "{bad:?} falls back");
        }
        // Default 30 % of the window: the old 80 000-token mark on 256 000.
        assert_eq!(clear_mark(None, 256_000), Some(76_800));
        assert_eq!(clear_mark(None, 1_000_000), Some(300_000));
        assert_eq!(clear_mark(Some("50"), 200_000), Some(100_000));
        for never in ["0", "off", " 0 "] {
            assert_eq!(clear_mark(Some(never), 256_000), None, "{never:?}");
        }
        assert_eq!(
            clear_mark(Some("150"), 256_000),
            Some(76_800),
            "out of range"
        );
    }

    #[test]
    fn the_agent_is_told_before_and_at_the_compaction_percent() {
        let quiet = context_notice(60, 80, false, 9);
        assert!(!quiet.contains("compact"), "{quiet}");
        let near = context_notice(70, 80, false, 9);
        assert!(near.contains("compacted at 80%"), "{near}");
        let must = context_notice(81, 80, true, 9);
        assert!(must.contains("Call compact now"), "{must}");
    }

    /// A late step does not need every item of the first steps: old results
    /// are cleared, keeping what is cached cheap to read, without making the
    /// model write more.
    #[test]
    fn old_tool_results_are_cleared_rarely_and_at_once_keeping_their_ids() {
        let mut short = conversation(3);
        let unchanged = short.clone();
        assert!(
            clear_old_results(&mut short, 80_000, 10_000).is_none(),
            "under the mark"
        );
        assert_eq!(short, unchanged);

        let mut m = conversation(40);
        let (before, after, cleared) = clear_old_results(&mut m, 80_000, 10_000).unwrap();
        assert!(before > 80_000 && after < 40_000, "{before} → {after}");
        assert!(cleared >= 30, "{cleared}");
        assert_eq!(after, tokens_of(&m));
        let all = m
            .iter()
            .map(|x| x.content.clone())
            .collect::<Vec<_>>()
            .join("\n");
        // The newest results are as they were; the old ones keep what they were.
        assert!(all.contains("PAGE-39-TEXT"));
        assert!(!all.contains("PAGE-0-TEXT") && !all.contains("PAGE-20-TEXT"));
        assert!(
            all.contains("Lpage0000") && all.contains("Page 0"),
            "ids and titles stay"
        );
        assert!(
            all.contains("{\"stored\":\"Lpage0000\"}"),
            "a short result stays whole"
        );
        assert!(all.contains("ids still work"), "the model is told");
        // The rules and the brief are untouched; old long calls are cut.
        assert_eq!(m[0].content, "rules");
        assert_eq!(m[1].content, "brief");
        assert!(
            m[2].content.chars().count() <= 320,
            "{}",
            m[2].content.len()
        );

        // Right after, nothing more: the next steps add to a stable prefix.
        let again = m.clone();
        assert!(clear_old_results(&mut m, 80_000, 10_000).is_none());
        assert_eq!(m, again);

        // A large static system message (`messages[0]`) must NOT cause
        // `clear_old_results` to bust the cache on a tiny conversation.
        let mut big_sys = conversation(3);
        big_sys[0].content = "s".repeat(300_000);
        assert!(
            clear_old_results(&mut big_sys, 80_000, 10_000).is_none(),
            "static system prompt must not trigger cache-busting clearing"
        );
    }

    /// Seen in the owner's environment: `settle_conflict` refused
    /// with "the quote from L048hcns5 is missing or too short" — the words
    /// came under another name, as a list, or beside the evidence. Each is
    /// read as the quote it is; a refusal says which of the two it is.
    #[test]
    fn quotes_are_read_however_the_model_spelled_them() {
        let pairs = |args| evidence_entries(&args).unwrap();
        let one = |id: &str, q: &str| (id.to_string(), q.to_string());
        assert_eq!(
            pairs(json!({"evidence": [{"id": "L1", "text": "the rollout was cancelled"}]})),
            vec![one("L1", "the rollout was cancelled")]
        );
        assert_eq!(
            pairs(
                json!({"evidence": [{"id": "L1", "quote": ["first passage here", "second passage here"]}]})
            ),
            vec![
                one("L1", "first passage here"),
                one("L1", "second passage here")
            ]
        );
        assert_eq!(
            pairs(json!({"evidence": [{"id": "L1"}], "quote": "the rollout was cancelled"})),
            vec![one("L1", "the rollout was cancelled")]
        );
        assert_eq!(
            pairs(json!({"evidence": {"L1": "the rollout was cancelled"}})),
            vec![one("L1", "the rollout was cancelled")]
        );
        assert_eq!(
            pairs(json!({"evidence": [{"item": "L1", "excerpt": "the rollout was cancelled"}]})),
            vec![one("L1", "the rollout was cancelled")]
        );

        let missing = evidence_entries(&json!({"evidence": [{"id": "L1"}]})).unwrap_err();
        assert!(
            missing.contains("no \"quote\"") && missing.contains("L1"),
            "{missing}"
        );
        let short =
            evidence_entries(&json!({"evidence": [{"id": "L1", "quote": "v2"}]})).unwrap_err();
        assert!(
            short.contains("too short") && short.contains("\"v2\""),
            "{short}"
        );
        let no_id =
            evidence_entries(&json!({"evidence": [{"quote": "the rollout was cancelled"}]}))
                .unwrap_err();
        assert!(no_id.contains("no \"id\""), "{no_id}");
    }

    /// Seen on Bedrock: `settle_conflict` with `evidence` written
    /// as a string holding the JSON array failed almost every time.
    #[test]
    fn a_list_written_as_a_json_string_is_the_list() {
        let args = decode_structured_args(json!({
            "conflict": "C2", "answer": "both",
            "evidence": "[{\"id\":\"L1\",\"quote\":\"exact\"}]",
            "why": "[not a list, text stays text]",
        }));
        assert_eq!(args["evidence"][0]["quote"], "exact");
        assert_eq!(args["why"], "[not a list, text stays text]");
        let batch = decode_structured_args(json!({
            "statements": [{"statement": "s", "evidence": "{\"id\":\"L2\",\"quote\":\"q\"}"}],
        }));
        assert_eq!(batch["statements"][0]["evidence"]["id"], "L2");
        let ids = decode_structured_args(json!({"ids": "[\"L1\",\"L2\"]"}));
        assert_eq!(ids["ids"][1], "L2");
        // propose_loop's citations, as a live model wrote them.
        let cites = decode_structured_args(json!({"citations": "[\"Lmpvw2ns1\"]"}));
        assert_eq!(cites["citations"][0], "Lmpvw2ns1");
        assert_eq!(super::provider_name("web"), "Web pages");
        // A string that is not JSON is left as it was.
        let odd = decode_structured_args(json!({"evidence": "[oops"}));
        assert_eq!(odd["evidence"], "[oops");
    }
}
