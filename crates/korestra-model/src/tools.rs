// SPDX-License-Identifier: Apache-2.0
//! Native tool calls.
//!
//! The tools a step offers go in the provider's own `tools` field — Chat
//! Completions `tools`, the Responses API's function tools, Bedrock's
//! `toolConfig` — instead of a list in the system message. Korestra keeps ONE
//! format inside: the model's calls are stored as
//! `{"type":"tool_calls","calls":[{"tool":…,"args":…}]}` (an assistant
//! message) and their results as `TOOL_RESULTS_DATA: [...]` (the next user
//! message). A provider that speaks tools turns that pair into its native
//! tool-call and tool-result messages when it sends them ([`wire`]), and turns
//! the native calls it receives back into that JSON. A model or endpoint that
//! refuses tools is remembered, and asked with the tool list as text, as before.

use std::collections::BTreeSet;

use serde::Serialize;
use serde_json::{json, Value};

use crate::{AgentMessage, AgentStep, MediaPart};

/// The most tool calls one step may make, in every mode: chat, custom agents
/// and the project agent.
pub const MAX_TOOL_CALLS_PER_STEP: usize = 20;

/// One tool as a provider is given it.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ToolDef {
    /// Korestra's name for it (`search_memory`, `mcp__server__tool`); providers
    /// send [`wire_name`] of it.
    pub name: String,
    pub description: String,
    /// A JSON Schema object.
    pub parameters: Value,
}

/// The tools of one step: as text (the guide, for a model without native
/// tool calls) and as definitions, with the guide's other lines.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ToolSet {
    /// The whole guide, sent in the system message when tools are not native.
    pub text: String,
    /// The guide's lines that are not tools (what is connected, what may be
    /// read): sent in the system message beside native tools.
    pub context: String,
    pub defs: Vec<ToolDef>,
}

impl ToolSet {
    /// Split a tool guide — lines `- name {"arg": example}: how to use it`,
    /// with indented lines continuing a tool and any other line being context
    /// — into tool definitions and context. Argument schemas are read from the
    /// examples; [`ToolSet::set_parameters`] gives a tool a better one.
    pub fn from_guide(guide: &str) -> ToolSet {
        let mut context = String::new();
        let mut defs: Vec<ToolDef> = Vec::new();
        let mut current: Option<usize> = None;
        for line in guide.split_inclusive('\n') {
            let bare = line.trim_end_matches('\n');
            if let Some((name, rest)) = tool_line(bare) {
                let (examples, how) = split_examples(rest);
                let mut description = how.trim().to_string();
                let shown: Vec<&str> = examples
                    .iter()
                    .map(|e| e.as_str())
                    .filter(|e| e.trim() != "{}")
                    .collect();
                if !shown.is_empty() {
                    description
                        .push_str(&format!("\nArguments, for example: {}", shown.join(" or ")));
                }
                let parameters = schema_of_examples(&examples);
                match defs.iter().position(|d| d.name == name) {
                    Some(i) => {
                        defs[i].description.push('\n');
                        defs[i].description.push_str(&description);
                        current = Some(i);
                    }
                    None => {
                        defs.push(ToolDef {
                            name: name.to_string(),
                            description,
                            parameters,
                        });
                        current = Some(defs.len() - 1);
                    }
                }
                continue;
            }
            if let Some(i) = current.filter(|_| bare.starts_with("  ") && !bare.trim().is_empty()) {
                defs[i].description.push('\n');
                defs[i].description.push_str(bare.trim());
                continue;
            }
            current = None;
            if bare.trim() == "Tools available now:" {
                continue;
            }
            context.push_str(line);
        }
        for d in &mut defs {
            if d.description.trim().is_empty() {
                d.description = d.name.clone();
            }
        }
        ToolSet {
            text: guide.to_string(),
            context,
            defs,
        }
    }

    /// Give a tool its own schema (a catalog tool's arguments, an MCP
    /// server's input schema). Once a structured schema is attached, the
    /// inline example line appended by [`ToolSet::from_guide`] is redundant
    /// and dropped from the native description (the text guide keeps it).
    pub fn set_parameters(&mut self, name: &str, parameters: Value) {
        if let Some(d) = self.defs.iter_mut().find(|d| d.name == name) {
            d.parameters = object_schema(parameters);
            d.description = d
                .description
                .lines()
                .filter(|line| !line.starts_with("Arguments, for example: "))
                .collect::<Vec<_>>()
                .join("\n");
            if d.description.trim().is_empty() {
                d.description = d.name.clone();
            }
        }
    }

    /// Remove a redundant `" Arguments: …"` tail from a native tool's
    /// description when its structured schema already documents every argument.
    pub fn strip_inline_arguments(&mut self, name: &str) {
        if let Some(d) = self.defs.iter_mut().find(|d| d.name == name) {
            if let Some((head, _)) = d.description.split_once(" Arguments: ") {
                if !head.trim().is_empty() {
                    d.description = head.trim_end().to_string();
                }
            }
        }
    }

    pub fn is_empty(&self) -> bool {
        self.defs.is_empty()
    }

    /// The tokens the native definitions take.
    pub fn native_tokens(&self) -> usize {
        crate::estimate_tokens(&serde_json::to_string(&self.defs).unwrap_or_default())
            + crate::estimate_tokens(&self.context)
    }

    /// What the tools add to every call, however they are sent: the larger
    /// of the text guide and the native definitions.
    pub fn estimated_tokens(&self) -> usize {
        if self.defs.is_empty() {
            return crate::estimate_tokens(&self.text);
        }
        crate::estimate_tokens(&self.text).max(self.native_tokens())
    }

    /// Korestra's name for a name a provider sent back.
    pub fn original_name(&self, wire: &str) -> Option<&str> {
        self.defs
            .iter()
            .find(|d| wire_name(&d.name) == wire)
            .map(|d| d.name.as_str())
    }
}

/// What a model without native tool calls is told, in front of the tools.
pub const TEXT_CALL_FORMAT: &str =
    "To use tools here, reply with ONLY this JSON and nothing else: \
{\"type\":\"tool_calls\",\"calls\":[{\"tool\":\"<name>\",\"args\":{}}]} (at most 20 calls).\n";

/// `- name {…}…` → (name, the rest after the name). A name starts with a
/// lowercase letter and holds letters, digits, `_`, `-` and `.`; examples
/// follow at once.
fn tool_line(line: &str) -> Option<(&str, &str)> {
    let rest = line.strip_prefix("- ")?;
    let end = rest.find(' ')?;
    let name = &rest[..end];
    let after = &rest[end + 1..];
    let ok = name.chars().next().is_some_and(|c| c.is_ascii_lowercase())
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
        && after.starts_with('{');
    ok.then_some((name, after))
}

/// Where a balanced `{…}` starting at 0 ends (just past its `}`), reading
/// JSON strings as strings.
fn balanced(text: &str) -> Option<usize> {
    let mut depth = 0i32;
    let mut in_string = false;
    let mut escaped = false;
    for (i, c) in text.char_indices() {
        if in_string {
            match c {
                _ if escaped => escaped = false,
                '\\' => escaped = true,
                '"' => in_string = false,
                _ => {}
            }
            continue;
        }
        match c {
            '"' => in_string = true,
            '{' | '[' => depth += 1,
            '}' | ']' => {
                depth -= 1;
                if depth == 0 {
                    return Some(i + c.len_utf8());
                }
            }
            _ => {}
        }
    }
    None
}

/// The examples (`{…}`, `{…} or {…}`) at the start of `rest`, and how to use
/// the tool: what follows the first `": "` after them, with any words
/// between (`(may change things)`) in front.
fn split_examples(rest: &str) -> (Vec<String>, String) {
    let mut examples = Vec::new();
    let mut at = rest;
    loop {
        let t = at.trim_start();
        if !t.starts_with('{') {
            break;
        }
        let Some(end) = balanced(t) else {
            break;
        };
        examples.push(t[..end].to_string());
        at = &t[end..];
        match at.strip_prefix(" or ") {
            Some(next) if next.trim_start().starts_with('{') => at = next,
            _ => break,
        }
    }
    let how = match at.find(": ") {
        Some(i) => {
            let between = at[..i].trim();
            let after = at[i + 2..].trim();
            if between.is_empty() {
                after.to_string()
            } else {
                format!("{between} {after}")
            }
        }
        None => at.trim().trim_start_matches(':').trim().to_string(),
    };
    (examples, how)
}

/// A JSON Schema object whose properties are the keys of every example.
fn schema_of_examples(examples: &[String]) -> Value {
    let mut properties = serde_json::Map::new();
    for e in examples {
        for (key, raw) in example_fields(e) {
            properties
                .entry(key)
                .or_insert_with(|| schema_of_example(&raw));
        }
    }
    let mut schema = json!({"type": "object", "properties": properties});
    // One example shows one way to call the tool: its first argument, unless
    // marked optional, is needed. Without it some models send `{}`.
    if let [only] = examples {
        if let Some((key, raw)) = example_fields(only).into_iter().next() {
            if !raw.contains("optional") && !raw.contains("either") {
                schema["required"] = json!([key]);
            }
        }
    }
    schema
}

/// A schema for one example value as written in a guide: `"owner/name"`,
/// `0`, `true`, `[…]`, `{…}`, `true|false`.
pub fn schema_of_example(raw: &str) -> Value {
    let t = raw.trim();
    let about = |s: &str| {
        let s = s.trim();
        let s = s
            .strip_prefix('"')
            .and_then(|r| r.split_once('"').map(|(a, b)| format!("{a}{b}")))
            .unwrap_or_else(|| s.to_string());
        s.trim().to_string()
    };
    let mut schema = match t.chars().next() {
        Some('"') => json!({"type": "string"}),
        Some('[') => {
            let inner = t[1..].trim_start();
            match inner.chars().next() {
                Some('"') => json!({"type": "array", "items": {"type": "string"}}),
                Some('{') => json!({"type": "array", "items": {"type": "object"}}),
                Some(c) if c.is_ascii_digit() => {
                    json!({"type": "array", "items": {"type": "number"}})
                }
                _ => json!({"type": "array"}),
            }
        }
        Some('{') => json!({"type": "object"}),
        Some('t' | 'f') if t.starts_with("true") || t.starts_with("false") => {
            json!({"type": "boolean"})
        }
        Some(c) if c.is_ascii_digit() || c == '-' => {
            let number: String = t
                .chars()
                .take_while(|c| c.is_ascii_digit() || matches!(c, '-' | '.'))
                .collect();
            if number.contains('.') {
                json!({"type": "number"})
            } else {
                json!({"type": "integer"})
            }
        }
        _ => json!({}),
    };
    let text = about(t);
    if !text.is_empty() && text != "…" {
        schema["description"] = json!(format!("e.g. {text}"));
    }
    schema
}

/// The top-level `"key": value` pairs of an example object, the value as
/// written (an example need not be valid JSON: `true|false`, `["L…"] (optional)`).
fn example_fields(example: &str) -> Vec<(String, String)> {
    let inner = example
        .trim()
        .strip_prefix('{')
        .and_then(|s| s.strip_suffix('}'))
        .unwrap_or("");
    let mut out = Vec::new();
    let mut rest = inner;
    loop {
        let t = rest.trim_start_matches(|c: char| c.is_whitespace() || c == ',');
        let Some(after_quote) = t.strip_prefix('"') else {
            break;
        };
        let Some(close) = after_quote.find('"') else {
            break;
        };
        let key = after_quote[..close].to_string();
        let after = after_quote[close + 1..].trim_start();
        let Some(value) = after.strip_prefix(':') else {
            break;
        };
        let value = value.trim_start();
        // The value runs to the next top-level comma.
        let end = value_end(value);
        out.push((key, value[..end].trim().to_string()));
        rest = &value[end..];
        if rest.is_empty() {
            break;
        }
    }
    out
}

fn value_end(value: &str) -> usize {
    let mut depth = 0i32;
    let mut in_string = false;
    let mut escaped = false;
    for (i, c) in value.char_indices() {
        if in_string {
            match c {
                _ if escaped => escaped = false,
                '\\' => escaped = true,
                '"' => in_string = false,
                _ => {}
            }
            continue;
        }
        match c {
            '"' => in_string = true,
            '{' | '[' | '(' => depth += 1,
            '}' | ']' | ')' => depth -= 1,
            ',' if depth == 0 => return i,
            _ => {}
        }
    }
    value.len()
}

/// A schema that is an object, as providers require of tool parameters.
fn object_schema(mut schema: Value) -> Value {
    if !schema.is_object() {
        return json!({"type": "object", "properties": {}});
    }
    if schema.get("type").is_none() {
        schema["type"] = json!("object");
    }
    if schema["type"] == "object" && schema.get("properties").is_none() {
        schema["properties"] = json!({});
    }
    schema
}

/// A name every provider takes: `[A-Za-z0-9_-]`, 1 to 64 characters (others
/// become `_`; a longer one keeps its start and a hash of the whole).
pub fn wire_name(name: &str) -> String {
    let valid = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-';
    if !name.is_empty() && name.len() <= 64 && name.chars().all(valid) {
        return name.to_string();
    }
    let clean: String = name
        .chars()
        .map(|c| if valid(c) { c } else { '_' })
        .collect();
    if !clean.is_empty() && clean.len() <= 64 {
        return clean;
    }
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for b in name.bytes() {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    format!("{}_{:08x}", &clean[..55.min(clean.len())], hash as u32)
}

/// One call as a provider sends it back in a conversation.
#[derive(Debug, Clone, PartialEq)]
pub struct WireCall {
    pub id: String,
    pub name: String,
    pub args: Value,
}

/// A conversation turn as sent to a provider with native tools.
#[derive(Debug)]
pub enum Wire<'a> {
    Message(&'a AgentMessage),
    /// The model's calls, and what its provider asked to be given back with
    /// them (`"replay"`: Bedrock's signed reasoning blocks).
    Calls {
        calls: Vec<WireCall>,
        replay: Value,
    },
    /// Each call's result, by id, and the files the results gave.
    Results {
        outputs: Vec<(String, String)>,
        parts: &'a [MediaPart],
    },
}

const RESULTS: &str = "TOOL_RESULTS_DATA";

/// The conversation with each stored call/result pair as native turns: an
/// assistant message that is tool calls, followed by the user message of
/// their results. Anything else — a pair broken by compaction, calls with no
/// results — is sent as it is.
pub fn wire(messages: &[AgentMessage]) -> Vec<Wire<'_>> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < messages.len() {
        let m = &messages[i];
        if m.role == "assistant" {
            if let Some(next) = messages
                .get(i + 1)
                .filter(|n| n.role == "user" && n.content.starts_with(RESULTS))
            {
                let calls = calls_in(&m.content);
                if !calls.is_empty() {
                    let ids: Vec<String> = (0..calls.len())
                        .map(|k| format!("korestra_{i}_{k}"))
                        .collect();
                    let outputs = split_results(&next.content, calls.len());
                    out.push(Wire::Calls {
                        calls: calls
                            .into_iter()
                            .zip(&ids)
                            .map(|(c, id)| WireCall {
                                id: id.clone(),
                                name: wire_name(&c.tool),
                                args: if c.args.is_object() {
                                    c.args
                                } else {
                                    json!({})
                                },
                            })
                            .collect(),
                        replay: replay_of(&m.content),
                    });
                    out.push(Wire::Results {
                        outputs: ids.into_iter().zip(outputs).collect(),
                        parts: &next.parts,
                    });
                    i += 2;
                    continue;
                }
            }
        }
        out.push(Wire::Message(m));
        i += 1;
    }
    out
}

/// The calls a stored assistant message makes, however it was written.
fn calls_in(text: &str) -> Vec<crate::ToolCall> {
    match crate::parse_agent_step_with(text, &BTreeSet::new(), usize::MAX) {
        Ok(AgentStep::Tools(calls)) => calls,
        _ => Vec::new(),
    }
}

fn replay_of(text: &str) -> Value {
    serde_json::from_str::<Value>(text.trim())
        .ok()
        .map(|v| v["replay"].clone())
        .unwrap_or(Value::Null)
}

/// Each call's share of a results message: the list's items when there is
/// one per call, else all of it on the first call.
fn split_results(content: &str, n: usize) -> Vec<String> {
    let body = content
        .strip_prefix(RESULTS)
        .map(|r| r.strip_prefix(':').unwrap_or(r).trim_start())
        .unwrap_or(content);
    let json_body = if body.starts_with('(') {
        body.find("):")
            .map(|idx| body[idx + 2..].trim_start())
            .unwrap_or(body)
    } else {
        body
    };
    if let Some(Ok(Value::Array(items))) = serde_json::Deserializer::from_str(json_body)
        .into_iter::<Value>()
        .next()
    {
        if items.len() == n {
            return items
                .iter()
                .map(|v| serde_json::to_string(v).unwrap_or_default())
                .collect();
        }
    }
    let mut out = vec![if body.trim().is_empty() {
        "(no result)".to_string()
    } else {
        body.to_string()
    }];
    out.extend((1..n).map(|_| "(given together with the first result of this step)".to_string()));
    out
}

/// The JSON a provider hands back for native calls: Korestra's own call format,
/// with what must be sent back with them.
pub fn calls_text(calls: &[(String, Value)], replay: Value) -> String {
    let mut v = json!({
        "type": "tool_calls",
        "calls": calls
            .iter()
            .map(|(tool, args)| json!({"tool": tool, "args": args}))
            .collect::<Vec<_>>(),
    });
    if !replay.is_null() {
        v["replay"] = replay;
    }
    v.to_string()
}

/// Parse a call's arguments strictly: returns `Err` if non-empty arguments
/// are truncated or not a JSON object.
pub fn parse_args_strict(raw: &Value) -> Result<Value, &'static str> {
    match raw {
        Value::Null => Ok(json!({})),
        Value::String(s) if s.trim().is_empty() => Ok(json!({})),
        Value::String(s) => serde_json::from_str::<Value>(s)
            .ok()
            .filter(Value::is_object)
            .ok_or("truncated or invalid JSON tool arguments"),
        Value::Object(_) => Ok(raw.clone()),
        _ => Err("tool arguments must be a JSON object"),
    }
}

/// A call's arguments as a provider sent them (a JSON string, usually).
pub fn parse_args(raw: &Value) -> Value {
    parse_args_strict(raw).unwrap_or_else(|_| json!({}))
}

/// Whether a provider's refusal is about tools.
pub fn names_tools(detail: &str) -> bool {
    let d = detail.to_ascii_lowercase();
    ["tool", "function"].iter().any(|w| d.contains(w))
}

/// How a refusal of native tools is said to the gateway, which asks again
/// with the tools as text.
pub const TOOLS_REFUSED: &str = "native tool calls refused";

pub fn refusal(detail: &str) -> crate::ProviderFailure {
    crate::ProviderFailure::Rejected(400, format!("{TOOLS_REFUSED}: {detail}"))
}

pub fn is_refusal(failure: &crate::ProviderFailure) -> bool {
    matches!(failure, crate::ProviderFailure::Rejected(_, d) if d.starts_with(TOOLS_REFUSED))
}

type Refused = std::sync::Mutex<BTreeSet<String>>;

fn refused_set() -> &'static Refused {
    static R: std::sync::OnceLock<Refused> = std::sync::OnceLock::new();
    R.get_or_init(Default::default)
}

/// Whether this endpoint and model refused native tools in this process.
pub fn refused(endpoint: &str, model: &str) -> bool {
    refused_set()
        .lock()
        .is_ok_and(|s| s.contains(&format!("{endpoint} {model}")))
}

pub fn remember_refusal(endpoint: &str, model: &str, detail: &str) {
    if let Ok(mut s) = refused_set().lock() {
        s.insert(format!("{endpoint} {model}"));
    }
    tracing::warn!(
        model = %model,
        "the endpoint refused native tool calls ({}); the tools go in the prompt as text from now on",
        detail.chars().take(200).collect::<String>()
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    const GUIDE: &str = "CONNECTORS — the systems this project uses:\n- GitHub (connected).\nTools available now:\n- search_memory {\"query\": \"keywords\"}: reviewed memory. Returns M items.\n  It also returns pending items.\n- project_overview {}: the project's name.\nLive GitHub (repositories: a/b):\n- finish {\"summary\": \"what this run did\", \"more\": true|false}: end the run.\n- store_reference {\"id\": \"L7fq2m9xa\", \"why\": \"short reason\"} or {\"ids\": [\"L7fq2m9xa\"], \"why\": \"…\"}: keep items.\n- learn {\"answering\": \"…\"} (either or both): rewrite what was learned.\n- give_feedback {\"kind\": \"finding|access\", \"items\": [\"L…\", \"S…\"] (optional)}: a message. Kinds:\n  finding — something wrong.\n- mcp__deep.wiki__ask {\"question\": \"string, required\"} (may change things): asks.\n\nThe project is \"x\". Only these tools exist.";

    #[test]
    fn a_guide_splits_into_tools_and_context() {
        let set = ToolSet::from_guide(GUIDE);
        let names: Vec<&str> = set.defs.iter().map(|d| d.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "search_memory",
                "project_overview",
                "finish",
                "store_reference",
                "learn",
                "give_feedback",
                "mcp__deep.wiki__ask"
            ]
        );
        assert!(set.context.contains("- GitHub (connected)."));
        assert!(set.context.contains("Live GitHub (repositories: a/b):"));
        assert!(set.context.contains("Only these tools exist."));
        assert!(!set.context.contains("search_memory"));
        assert!(!set.context.contains("Tools available now"));
        let memory = &set.defs[0];
        assert!(memory.description.starts_with("reviewed memory."));
        assert!(memory
            .description
            .contains("It also returns pending items."));
        assert_eq!(memory.parameters["properties"]["query"]["type"], "string");
        assert_eq!(
            set.defs[1].parameters,
            json!({"type": "object", "properties": {}})
        );
        let finish = &set.defs[2].parameters["properties"];
        assert_eq!(finish["more"]["type"], "boolean");
        let keep = &set.defs[3].parameters["properties"];
        assert_eq!(keep["id"]["type"], "string");
        assert_eq!(keep["ids"]["items"]["type"], "string");
        assert!(set.defs[4]
            .description
            .starts_with("(either or both) rewrite"));
        let feedback = &set.defs[5];
        assert_eq!(feedback.parameters["properties"]["items"]["type"], "array");
        assert!(feedback.description.contains("finding — something wrong."));
        assert!(set.defs[6]
            .description
            .starts_with("(may change things) asks."));
        assert_eq!(set.text, GUIDE);

        let mut native = set.clone();
        native.set_parameters(
            "search_memory",
            json!({"type": "object", "properties": {"query": {"type": "string", "description": "keywords"}}}),
        );
        assert!(
            !native.defs[0]
                .description
                .contains("Arguments, for example:"),
            "redundant example line is stripped once structured parameters are set"
        );
        assert_eq!(native.text, GUIDE, "text guide stays intact");
    }

    #[test]
    fn wire_names_are_what_every_provider_takes() {
        assert_eq!(wire_name("search_memory"), "search_memory");
        assert_eq!(wire_name("mcp__deep.wiki__ask"), "mcp__deep_wiki__ask");
        let long = format!("mcp__{}__tool", "s".repeat(80));
        let w = wire_name(&long);
        assert!(w.len() <= 64 && w.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'));
        let set = ToolSet::from_guide("- mcp__deep.wiki__ask {}: asks.\n");
        assert_eq!(
            set.original_name("mcp__deep_wiki__ask"),
            Some("mcp__deep.wiki__ask")
        );
    }

    fn msg(role: &str, content: &str) -> AgentMessage {
        AgentMessage {
            role: role.into(),
            content: content.into(),
            parts: vec![],
        }
    }

    #[test]
    fn stored_calls_and_results_become_native_turns() {
        let calls = r#"{"type":"tool_calls","calls":[{"tool":"search_memory","args":{"query":"a"}},{"tool":"mcp__x.y__z","args":{}}],"replay":{"bedrock":[1]}}"#;
        let messages = vec![
            msg("system", "rules"),
            msg("user", "question"),
            msg("assistant", calls),
            msg("user", r#"TOOL_RESULTS_DATA: [{"r":1},{"r":2}]"#),
            msg("user", "NOTICE: hurry"),
            // A pair broken by compaction stays as it was.
            msg("assistant", calls),
            msg("user", "not results"),
        ];
        let w = wire(&messages);
        assert_eq!(w.len(), 7);
        match &w[2] {
            Wire::Calls { calls, replay } => {
                assert_eq!(calls[0].id, "korestra_2_0");
                assert_eq!(calls[0].name, "search_memory");
                assert_eq!(calls[0].args, json!({"query": "a"}));
                assert_eq!(calls[1].name, "mcp__x_y__z");
                assert_eq!(replay, &json!({"bedrock": [1]}));
            }
            other => panic!("{other:?}"),
        }
        match &w[3] {
            Wire::Results { outputs, .. } => {
                assert_eq!(outputs[0], ("korestra_2_0".into(), r#"{"r":1}"#.into()));
                assert_eq!(outputs[1], ("korestra_2_1".into(), r#"{"r":2}"#.into()));
            }
            other => panic!("{other:?}"),
        }
        assert!(matches!(w[4], Wire::Message(m) if m.content == "NOTICE: hurry"));
        assert!(matches!(w[5], Wire::Message(m) if m.role == "assistant"));
        // Results that cannot be split go on the first call.
        let cleared = split_results("TOOL_RESULTS_DATA (older, cleared): [x]", 2);
        assert_eq!(cleared[0], "(older, cleared): [x]");
        assert!(cleared[1].contains("together"));
    }
}
