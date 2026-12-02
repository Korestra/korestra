// SPDX-License-Identifier: Apache-2.0
//! Context-window fitting and tool-result compaction for chat and agent loops.

use super::http::COMPACT_HEAD;
use korestra_model::AgentMessage;

pub(super) const OMITTED_RESULTS: &str =
    "TOOL_RESULTS_DATA: [earlier tool results compacted to fit the \
                               model's context window; their ids can still be cited; call the \
                               tool again if you need the text]";

/// A conversation is compacted when it would pass this share of what the
/// model can read.
pub(crate) const COMPACT_AT_PERCENT: usize = 90;

/// Heads the list of earlier turns that were compacted away.
pub(super) const EARLIER_TURNS: &str =
    "EARLIER IN THIS CONVERSATION (compacted to fit the context window; one line per turn):";

/// The first `max` characters of `text` on one line.
pub(crate) fn one_line(text: &str, max: usize) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= max {
        flat
    } else {
        format!("{}…", flat.chars().take(max).collect::<String>())
    }
}

/// The longest prefix of `text` whose estimate stays within `tokens`.
pub(super) fn truncate_to_tokens(text: &str, tokens: usize) -> String {
    let (mut ascii, mut other) = (0usize, 0usize);
    let mut end = 0;
    for (i, c) in text.char_indices() {
        if c.is_ascii() {
            ascii += 1;
        } else {
            other += 1;
        }
        if ascii.div_ceil(3) + other > tokens {
            break;
        }
        end = i + c.len_utf8();
    }
    text[..end].to_string()
}

/// Fit one agent conversation into `budget` tokens, least valuable first:
/// the oldest history turns (listed one line each in their place, as many
/// lines as fit), then older tool results (replaced by a marker), then the
/// newest tool results (shortened). The system message and the person's
/// question are never cut. Returns whether anything was compacted.
pub(crate) fn fit_messages(
    messages: &[AgentMessage],
    question_at: usize,
    budget: usize,
) -> (Vec<AgentMessage>, bool) {
    let cost = |m: &AgentMessage| m.estimated_tokens() + 4;
    let total = |v: &[AgentMessage]| v.iter().map(cost).sum::<usize>();
    let mut v = messages.to_vec();
    if total(&v) <= budget {
        return (v, false);
    }
    // Room kept for the list of the turns that go.
    let reserve = budget / 10;
    let mut q = question_at;
    let mut earlier = Vec::new();
    // A compaction's summary is never one of the turns that go: it is
    // bounded to a tenth of the window, so what is left always fits.
    let keep = usize::from(
        v.get(1)
            .is_some_and(|m| m.content.starts_with(COMPACT_HEAD)),
    );
    while total(&v) + reserve > budget && q > 1 + keep {
        earlier.push(v.remove(1 + keep));
        q -= 1;
    }
    let mut lines: Vec<String> = earlier
        .iter()
        .map(|m| {
            let who = if m.role == "assistant" {
                "answer"
            } else {
                "asked"
            };
            format!("- {who}: {}", one_line(&m.content, 120))
        })
        .collect();
    while !lines.is_empty() {
        let digest = AgentMessage {
            parts: Vec::new(),
            role: "user".into(),
            content: format!("{EARLIER_TURNS}\n{}", lines.join("\n")),
        };
        if cost(&digest) <= reserve {
            v.insert(1 + keep, digest);
            q += 1;
            break;
        }
        lines.remove(0);
    }
    let results: Vec<usize> = (q + 1..v.len())
        .filter(|i| v[*i].content.starts_with("TOOL_RESULTS_DATA"))
        .collect();
    for i in results.iter().take(results.len().saturating_sub(1)) {
        if total(&v) <= budget {
            break;
        }
        v[*i].content = omit_tool_results(&v[*i].content);
        v[*i].parts.clear();
    }
    if total(&v) > budget {
        if let Some(&i) = results.last() {
            let over = total(&v) - budget;
            let keep = cost(&v[i]).saturating_sub(over + 32);
            v[i].content = shrink_tool_results(&v[i].content, keep);
        }
    }
    (v, true)
}

fn parse_tool_results_array(content: &str) -> Option<Vec<serde_json::Value>> {
    let body = content
        .strip_prefix("TOOL_RESULTS_DATA")?
        .trim_start()
        .strip_prefix(':')?
        .trim_start();
    match serde_json::from_str::<serde_json::Value>(body).ok()? {
        serde_json::Value::Array(items) => Some(items),
        _ => None,
    }
}

fn omit_tool_results(content: &str) -> String {
    if let Some(items) = parse_tool_results_array(content) {
        let stubs: Vec<serde_json::Value> = items
            .iter()
            .map(|item| {
                let mut stub = serde_json::json!({
                    "omitted": "earlier tool result compacted to fit the model's context window; its id can still be cited; call the tool again if you need the text"
                });
                if let Some(tool) = item.get("tool") {
                    stub["tool"] = tool.clone();
                }
                stub
            })
            .collect();
        if let Ok(json) = serde_json::to_string(&stubs) {
            return format!("TOOL_RESULTS_DATA: {json}");
        }
    }
    OMITTED_RESULTS.into()
}

fn shrink_json_strings(val: &mut serde_json::Value, max_chars: usize) {
    match val {
        serde_json::Value::String(s) if s.chars().count() > max_chars => {
            let kept: String = s.chars().take(max_chars).collect();
            *s = format!("{kept}… [shortened to fit context window]");
        }
        serde_json::Value::Array(arr) => {
            for item in arr.iter_mut() {
                shrink_json_strings(item, max_chars);
            }
        }
        serde_json::Value::Object(map) => {
            for (_, v) in map.iter_mut() {
                shrink_json_strings(v, max_chars);
            }
        }
        _ => {}
    }
}

fn shrink_tool_results(content: &str, keep_tokens: usize) -> String {
    if let Some(items) = parse_tool_results_array(content) {
        // Shrink string payloads inside the JSON array so the message stays valid
        // JSON with the exact same item count for native tool-result pairing.
        let mut limit = (keep_tokens.saturating_mul(3) / items.len().max(1)).clamp(32, 4_000);
        for _ in 0..8 {
            let mut candidate = items.clone();
            for item in &mut candidate {
                shrink_json_strings(item, limit);
            }
            if let Ok(json) = serde_json::to_string(&candidate) {
                let text = format!("TOOL_RESULTS_DATA: {json}");
                if korestra_model::estimate_tokens(&text) <= keep_tokens || limit <= 32 {
                    return text;
                }
            }
            limit = (limit / 2).max(32);
        }
        let stubs: Vec<serde_json::Value> = items
            .iter()
            .map(|item| {
                let mut stub =
                    serde_json::json!({"shortened": "compacted to fit the model's context window"});
                if let Some(tool) = item.get("tool") {
                    stub["tool"] = tool.clone();
                }
                stub
            })
            .collect();
        if let Ok(json) = serde_json::to_string(&stubs) {
            return format!("TOOL_RESULTS_DATA: {json}");
        }
    }
    format!(
        "{}\n[…shortened to fit the model's context window]",
        truncate_to_tokens(content, keep_tokens)
    )
}
