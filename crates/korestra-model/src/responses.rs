// SPDX-License-Identifier: Apache-2.0
//! OpenAI's Responses API, spoken to Bedrock (`/openai/v1/responses`) and to
//! OpenAI-compatible endpoints (`/responses`) for OpenAI's GPT models — the
//! API through which they cache.
//! Also where the cache marks go, for every provider
//! that places them. Transport only: builds requests, reads replies.

use serde_json::{json, Value};

use crate::{AgentMessage, ProviderFailure, ProviderResponse, StreamEvent, StreamSink, TokenUsage};

/// An OpenAI GPT model's (major, minor) version, from a plain id
/// (`gpt-6-sol`), a routed one (`openai/gpt-5.5`) or a Bedrock profile
/// (`us.openai.gpt-5.6-sol`). gpt-oss and non-GPT models are `None`.
pub fn gpt_version(model_id: &str) -> Option<(u32, u32)> {
    let id = crate::bedrock::base_model_id(model_id);
    let id = id.strip_prefix("openai.").unwrap_or(&id);
    let rest = id.strip_prefix("gpt-")?;
    let version = rest.split('-').next().unwrap_or("");
    let (major, minor) = version.split_once('.').unwrap_or((version, "0"));
    Some((major.parse().ok()?, minor.parse().ok()?))
}

/// GPT-5 onward answer through the Responses API.
pub fn uses_responses(model_id: &str) -> bool {
    gpt_version(model_id).is_some_and(|v| v >= (5, 0))
}

/// GPT-5.6 onward take explicit cache breakpoints; earlier ones cache on
/// their own (OpenAI, "Prompt caching", 2026-09).
pub fn explicit_breakpoints(model_id: &str) -> bool {
    gpt_version(model_id).is_some_and(|v| v >= (5, 6))
}

pub fn is_claude(model_id: &str) -> bool {
    crate::bedrock::base_model_id(model_id).contains("claude")
}

/// Claude that offers the one-hour cache: Haiku, Sonnet and Opus 4.5 onward,
/// the Claude 5 family, Fable and Mythos (AWS, "Prompt caching for faster
/// model inference", *Supported TTL*). Claude 3.x, Sonnet 4
/// and Opus 4 / 4.1 offer 5 minutes only. Any id spelling: Bedrock's
/// (`anthropic.claude-sonnet-4-5-20250929-v1:0`), Anthropic's
/// (`claude-opus-4-5`) or a gateway's (`anthropic/claude-sonnet-4.5`).
pub fn offers_hour_cache(model_id: &str) -> bool {
    let id = crate::bedrock::base_model_id(model_id).replace('.', "-");
    let Some(at) = id.find("claude-") else {
        return false;
    };
    let rest = &id[at + "claude-".len()..];
    // `claude-3-7-sonnet` and earlier models: 5 minutes only.
    if rest.starts_with("v")
        || rest.starts_with("instant")
        || rest.starts_with("1-")
        || rest.starts_with("2-")
        || rest.starts_with("3-")
    {
        return false;
    }
    let words: Vec<&str> = rest.split('-').collect();
    match words.first().copied() {
        Some("opus" | "sonnet" | "haiku") => {
            let number = |i: usize| {
                words
                    .get(i)
                    .and_then(|w| w.split(':').next())
                    // A date (`20250514`) or `v1` is not a version number.
                    .filter(|w| w.len() <= 2)
                    .and_then(|w| w.parse::<u32>().ok())
            };
            let major = number(1).unwrap_or(0);
            let minor = number(2).unwrap_or(0);
            (major, minor) >= (4, 5)
        }
        // Fable, Mythos, and any newer Claude lineage offer 1h caching
        // (and a Bedrock refusal of `ttl` falls back to 5m automatically).
        Some(first) if !first.is_empty() => true,
        _ => false,
    }
}

/// Which messages end a cached prefix: the last of the leading system
/// messages (the rules), and — only when the conversation already holds an
/// assistant turn, i.e. is being sent again — the last message of each of the
/// last two runs of user messages. The older of those is where the previous
/// call of the same loop wrote, so this call reads it. A one-shot prompt is
/// never sent again, so writing it would cost 1.25× for nothing.
pub fn cache_marks(roles: &[&str]) -> Vec<bool> {
    let mut marks = vec![false; roles.len()];
    let leading = roles.iter().take_while(|r| **r == "system").count();
    if leading > 0 {
        marks[leading - 1] = true;
    }
    if roles.contains(&"assistant") {
        let run_ends = (0..roles.len())
            .filter(|&i| roles[i] == "user" && roles.get(i + 1) != Some(&"user"))
            .collect::<Vec<_>>();
        for &i in run_ends.iter().rev().take(2) {
            marks[i] = true;
        }
    }
    marks
}

/// A stable `prompt_cache_key` for GPT models before 5.6: `korestra-` and a 64-bit
/// FNV-1a hash of the rules (never the text itself), so requests that share
/// the rules are routed to the same cache.
pub fn cache_key(messages: &[AgentMessage]) -> Option<String> {
    let rules: Vec<&str> = messages
        .iter()
        .take_while(|m| m.role == "system")
        .map(|m| m.content.as_str())
        .collect();
    if rules.is_empty() {
        return None;
    }
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in rules.join("\n\n").bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    Some(format!("korestra-{hash:016x}"))
}

/// What a Responses request carries besides the conversation.
#[derive(Debug, Clone, Default)]
pub struct Ask {
    /// The `reasoning` object (`{"effort": E}`), when an effort is set.
    pub reasoning: Option<Value>,
    pub max_output_tokens: Option<u32>,
    /// Explicit breakpoints (GPT-5.6 onward).
    pub breakpoints: bool,
    pub cache_key: Option<String>,
    pub stream: bool,
    /// Ask for a summary of the reasoning.
    pub summary: bool,
    /// The built-in tools this call carries (web search).
    pub tools: Option<Value>,
    /// Korestra's tools as function tools: stored
    /// call/result pairs then go as `function_call` and
    /// `function_call_output` items.
    pub functions: Option<Vec<crate::ToolDef>>,
}

/// The request body. System messages become one `developer` message;
/// consecutive same-role messages are merged, as for Bedrock's Converse, so
/// the prefix a call writes is byte-identical to the one the next reads.
/// `store: false` always: nothing is kept for 30 days on Bedrock or OpenAI.
pub fn body(model: &str, messages: &[AgentMessage], ask: &Ask) -> Value {
    use crate::tools::Wire;
    enum Turn<'a> {
        Message(&'a str, String, Vec<&'a crate::MediaPart>),
        Calls(Vec<crate::tools::WireCall>),
        Results(Vec<(String, String)>, &'a [crate::MediaPart]),
    }
    let wired: Vec<Wire> = match &ask.functions {
        Some(_) => crate::tools::wire(messages),
        None => messages.iter().map(Wire::Message).collect(),
    };
    let mut turns: Vec<Turn> = Vec::new();
    for w in wired {
        let m = match w {
            Wire::Message(m) => m,
            Wire::Calls { calls, .. } => {
                turns.push(Turn::Calls(calls));
                continue;
            }
            Wire::Results { outputs, parts } => {
                turns.push(Turn::Results(outputs, parts));
                continue;
            }
        };
        let role = match m.role.as_str() {
            "system" => "developer",
            "assistant" => "assistant",
            _ => "user",
        };
        let parts: Vec<&crate::MediaPart> = if role == "user" {
            m.parts.iter().collect()
        } else {
            vec![]
        };
        match turns.last_mut() {
            Some(Turn::Message(r, text, files)) if *r == role => {
                text.push_str("\n\n");
                text.push_str(&m.content);
                files.extend(parts);
            }
            _ => turns.push(Turn::Message(role, m.content.clone(), parts)),
        }
    }
    let roles: Vec<&str> = turns
        .iter()
        .map(|t| match t {
            Turn::Message("developer", ..) => "system",
            Turn::Message(r, ..) => r,
            Turn::Calls(_) => "assistant",
            Turn::Results(..) => "user",
        })
        .collect();
    let marks = cache_marks(&roles);
    let file_blocks = |files: &[&crate::MediaPart]| -> Vec<Value> {
        // Images and PDFs ride along; the Responses API takes no audio or
        // video, so those are said instead.
        files
            .iter()
            .map(|p| match p.kind {
                crate::MediaKind::Image => {
                    json!({"type": "input_image", "image_url": p.data_url()})
                }
                crate::MediaKind::Pdf => json!({"type": "input_file",
                    "filename": p.name, "file_data": p.data_url()}),
                crate::MediaKind::Audio | crate::MediaKind::Video => json!({
                    "type": "input_text",
                    "text": p.not_sent("this API takes no audio or video"),
                }),
            })
            .collect()
    };
    let mut input: Vec<Value> = Vec::new();
    for (turn, marked) in turns.into_iter().zip(marks) {
        match turn {
            Turn::Message(role, text, files) => {
                let kind = if role == "assistant" {
                    "output_text"
                } else {
                    "input_text"
                };
                let mut block = json!({"type": kind, "text": text});
                if marked && ask.breakpoints && role != "assistant" {
                    block["prompt_cache_breakpoint"] = json!({"mode": "explicit"});
                }
                let mut content = vec![block];
                content.extend(file_blocks(&files));
                input.push(json!({"type": "message", "role": role, "content": content}));
            }
            Turn::Calls(calls) => {
                for c in calls {
                    input.push(json!({"type": "function_call", "call_id": c.id,
                        "name": c.name, "arguments": c.args.to_string()}));
                }
            }
            Turn::Results(outputs, parts) => {
                let last = outputs.len().saturating_sub(1);
                for (k, (id, output)) in outputs.into_iter().enumerate() {
                    // The last result of a marked step ends a cached prefix.
                    let output = if marked && ask.breakpoints && k == last && parts.is_empty() {
                        json!([{"type": "input_text", "text": output,
                            "prompt_cache_breakpoint": {"mode": "explicit"}}])
                    } else {
                        json!(output)
                    };
                    input.push(json!({"type": "function_call_output", "call_id": id,
                        "output": output}));
                }
                if !parts.is_empty() {
                    let files: Vec<&crate::MediaPart> = parts.iter().collect();
                    let mut block = json!({"type": "input_text",
                        "text": "The files the tool results above gave you:"});
                    if marked && ask.breakpoints {
                        block["prompt_cache_breakpoint"] = json!({"mode": "explicit"});
                    }
                    let mut content = vec![block];
                    content.extend(file_blocks(&files));
                    input.push(json!({"type": "message", "role": "user", "content": content}));
                }
            }
        }
    }
    let mut body = json!({"model": model, "input": input, "store": false});
    if ask.breakpoints {
        // Explicit only: no automatic breakpoint writes the changing tail.
        // No ttl: `30m`, the default, is the only lifetime offered.
        body["prompt_cache_options"] = json!({"mode": "explicit"});
    }
    if let Some(key) = &ask.cache_key {
        body["prompt_cache_key"] = json!(key);
    }
    if let Some(reasoning) = &ask.reasoning {
        body["reasoning"] = reasoning.clone();
    }
    if ask.summary {
        if !body["reasoning"].is_object() {
            body["reasoning"] = json!({});
        }
        body["reasoning"]["summary"] = json!("auto");
    }
    if let Some(max) = ask.max_output_tokens {
        body["max_output_tokens"] = json!(max);
    }
    if ask.stream {
        body["stream"] = json!(true);
    }
    let mut tools: Vec<Value> = ask
        .functions
        .iter()
        .flatten()
        .map(|d| {
            json!({"type": "function", "name": crate::wire_name(&d.name),
                "description": d.description, "parameters": d.parameters})
        })
        .collect();
    if let Some(built_in) = ask.tools.as_ref().and_then(Value::as_array) {
        tools.extend(built_in.iter().cloned());
    }
    if !tools.is_empty() {
        body["tools"] = json!(tools);
    }
    body
}

/// The function calls of a whole answer, as (name, arguments).
/// Returns `Err(())` if any function call is incomplete or has truncated JSON arguments.
fn function_calls_strict(response: &Value) -> Result<Vec<(String, Value)>, &'static str> {
    let mut out = Vec::new();
    for item in response["output"].as_array().into_iter().flatten() {
        if let Some(call) = function_call_strict(item) {
            out.push(call?);
        }
    }
    Ok(out)
}

fn function_call_strict(item: &Value) -> Option<Result<(String, Value), &'static str>> {
    if item["type"] != "function_call" {
        return None;
    }
    let name = item["name"].as_str().filter(|n| !n.is_empty())?;
    if item["status"] == "incomplete" {
        return Some(Err("incomplete function call"));
    }
    Some(crate::tools::parse_args_strict(&item["arguments"]).map(|a| (name.to_string(), a)))
}

/// Whether a message is Korestra's tool request (`{"type":"tool_calls", …}`),
/// possibly fenced.
pub fn is_tool_request(text: &str) -> bool {
    let t = text.trim();
    let t = t
        .strip_prefix("```json")
        .or_else(|| t.strip_prefix("```"))
        .map(|r| r.trim_end().trim_end_matches("```").trim())
        .unwrap_or(t);
    serde_json::from_str::<Value>(t).is_ok_and(|v| v["type"] == "tool_calls")
}

fn message_text(item: &Value) -> String {
    item["content"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|c| c["type"] == "output_text")
        .filter_map(|c| c["text"].as_str())
        .collect::<Vec<_>>()
        .join("")
}

fn output_text(response: &Value) -> String {
    let Some(items) = response["output"].as_array() else {
        return String::new();
    };
    let messages: Vec<&Value> = items.iter().filter(|i| i["type"] == "message").collect();
    // Newer GPT models label a message `commentary` (what they say while
    // working) or `final_answer`: the reply is the final one, else all.
    let finals: Vec<&Value> = messages
        .iter()
        .copied()
        .filter(|i| i["phase"] == "final_answer")
        .collect();
    let chosen = if finals.is_empty() {
        messages.clone()
    } else {
        finals
    };
    let reply: String = chosen.into_iter().map(message_text).collect();
    // A tool request said as commentary is what the model asked for: an
    // answer written in the same breath had none of its results.
    if !is_tool_request(&reply) {
        if let Some(request) = messages
            .iter()
            .filter(|i| i["phase"] == "commentary")
            .map(|i| message_text(i))
            .rfind(|t| is_tool_request(t))
        {
            return request;
        }
    }
    reply
}

/// The reasoning summary (or reasoning text) of a whole answer, when it
/// carries one.
pub fn reasoning_of(response: &Value) -> String {
    response["output"]
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter(|i| i["type"] == "reasoning")
                .flat_map(|i| {
                    ["summary", "content"]
                        .iter()
                        .filter_map(|k| i[*k].as_array().cloned())
                        .flatten()
                        .collect::<Vec<_>>()
                })
                .filter_map(|c| c["text"].as_str().map(String::from))
                .collect::<Vec<_>>()
                .join("\n\n")
        })
        .unwrap_or_default()
}

/// A whole answer handed to a sink: its reasoning first, then its text.
pub fn replay_whole(text: &str, sink: &StreamSink) {
    if let Ok(v) = serde_json::from_str::<Value>(text) {
        let reasoning = reasoning_of(&v);
        if !reasoning.trim().is_empty() {
            sink(StreamEvent::Reasoning(reasoning));
        }
    }
}

/// Incremental byte-buffered SSE parser: keeps multi-byte UTF-8 sequences
/// intact across TCP chunk boundaries and flushes trailing lines without `\n`.
struct SseBuffer {
    raw: Vec<u8>,
    plain: Vec<u8>,
    is_sse: Option<bool>,
}

impl SseBuffer {
    fn new() -> Self {
        Self {
            raw: Vec::new(),
            plain: Vec::new(),
            is_sse: None,
        }
    }

    fn classify(&mut self, eof: bool) {
        if self.is_sse.is_some() {
            return;
        }
        let first_non_ws = self.raw.iter().position(|b| !b.is_ascii_whitespace());
        let Some(pos) = first_non_ws else {
            return;
        };
        let rest = &self.raw[pos..];
        if rest.starts_with(b"data:") || rest.starts_with(b"event:") || rest.starts_with(b":") {
            self.is_sse = Some(true);
            return;
        }
        if rest.starts_with(b"{") || rest.starts_with(b"[") {
            self.is_sse = Some(false);
            self.plain.extend_from_slice(&self.raw);
            self.raw.clear();
            return;
        }
        // Wait until we have enough bytes to distinguish `"data:"` / `"event:"`
        // unless a newline or EOF arrived.
        if rest.len() >= 6 || rest.contains(&b'\n') || eof {
            self.is_sse = Some(false);
            self.plain.extend_from_slice(&self.raw);
            self.raw.clear();
        }
    }

    fn emit_line(
        line_bytes: &[u8],
        on_data: &mut impl FnMut(&Value) -> Result<(), ProviderFailure>,
    ) -> Result<(), ProviderFailure> {
        let line = String::from_utf8_lossy(line_bytes);
        let Some(data) = line.trim_end().strip_prefix("data:") else {
            return Ok(());
        };
        let data = data.trim();
        if data.is_empty() || data == "[DONE]" {
            return Ok(());
        }
        let Ok(v) = serde_json::from_str::<Value>(data) else {
            return Ok(());
        };
        on_data(&v)
    }

    fn push(
        &mut self,
        chunk: &[u8],
        on_data: &mut impl FnMut(&Value) -> Result<(), ProviderFailure>,
    ) -> Result<(), ProviderFailure> {
        if self.is_sse == Some(false) {
            self.plain.extend_from_slice(chunk);
            return Ok(());
        }
        self.raw.extend_from_slice(chunk);
        self.classify(false);
        if self.is_sse != Some(true) {
            return Ok(());
        }
        while let Some(nl) = self.raw.iter().position(|&b| b == b'\n') {
            let line_bytes: Vec<u8> = self.raw.drain(..=nl).collect();
            Self::emit_line(&line_bytes, on_data)?;
        }
        Ok(())
    }

    fn finish(
        mut self,
        on_data: &mut impl FnMut(&Value) -> Result<(), ProviderFailure>,
    ) -> Result<Option<String>, ProviderFailure> {
        self.classify(true);
        if self.is_sse == Some(false) {
            return Ok(Some(String::from_utf8_lossy(&self.plain).into_owned()));
        }
        if !self.raw.is_empty() {
            let tail = std::mem::take(&mut self.raw);
            Self::emit_line(&tail, on_data)?;
        }
        Ok(None)
    }
}

/// Read a streamed reply's Server-Sent Events, each `data:` payload to
/// `on_data`. An endpoint that ignores `stream` and answers with plain JSON
/// returns that JSON instead.
pub async fn read_sse(
    mut response: reqwest::Response,
    mut on_data: impl FnMut(&Value) -> Result<(), ProviderFailure> + Send,
) -> Result<Option<String>, ProviderFailure> {
    let mut parser = SseBuffer::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(crate::openai::transport_failure)?
    {
        parser.push(&chunk, &mut on_data)?;
    }
    parser.finish(&mut on_data)
}

fn response_of(text: String, usage: &Value) -> ProviderResponse {
    let counted = TokenUsage::from_openai(usage);
    let total = usage["total_tokens"]
        .as_u64()
        .or_else(|| Some(counted.input + counted.output).filter(|t| *t > 0));
    ProviderResponse {
        text,
        // Counted against the optional token budget.
        cost_micros: total.unwrap_or(0).saturating_mul(100),
        total_tokens: total,
        usage: counted,
    }
}

/// A successful status whose body is not a Responses answer: the endpoint
/// does not speak the API (the caller falls back).
fn not_responses() -> ProviderFailure {
    ProviderFailure::Rejected(404, "the endpoint gave no Responses API answer".into())
}

fn failed(response: &Value) -> ProviderFailure {
    let message = response["error"]["message"]
        .as_str()
        .unwrap_or("the response failed");
    // The error's code too: some are decided by it (`chatgpt.rs`).
    let detail = match response["error"]["code"].as_str().filter(|c| !c.is_empty()) {
        Some(code) => format!("{code}: {message}"),
        None => message.to_string(),
    };
    ProviderFailure::from_http(502, &json!({"error": {"message": detail}}).to_string())
}

/// A whole (not streamed) Responses answer.
pub fn reply(text: &str) -> Result<ProviderResponse, ProviderFailure> {
    let v: Value = serde_json::from_str(text).map_err(|_| not_responses())?;
    if v["status"] == "failed" {
        return Err(failed(&v));
    }
    if !v["output"].is_array() {
        return Err(not_responses());
    }
    let calls = match function_calls_strict(&v) {
        Ok(c) => c,
        Err(_) => {
            return Err(ProviderFailure::OutputLimit {
                allowed: None,
                model_max: None,
                usage: TokenUsage::from_openai(&v["usage"]),
            });
        }
    };
    if !calls.is_empty() {
        if v["status"] == "incomplete" {
            return Err(no_answer(&v, true));
        }
        return Ok(response_of(
            crate::tools::calls_text(&calls, Value::Null),
            &v["usage"],
        ));
    }
    let content = output_text(&v);
    if content.trim().is_empty() {
        return Err(no_answer(&v, true));
    }
    Ok(response_of(content, &v["usage"]))
}

/// Why a finished (or abandoned) response carried no answer text:
/// `ended` is false when the
/// stream never sent its last event.
fn no_answer(done: &Value, ended: bool) -> ProviderFailure {
    let stop = if !ended {
        None
    } else if done["status"] == "incomplete" {
        done["incomplete_details"]["reason"]
            .as_str()
            .or(Some("incomplete"))
    } else {
        Some("completed")
    };
    crate::unfinished(
        stop,
        false,
        false,
        TokenUsage::from_openai(&done["usage"]),
        std::time::Instant::now(),
    )
    .unwrap_or(ProviderFailure::Empty)
}

/// A streamed Responses answer, read event by event.
#[derive(Default)]
pub struct Stream {
    text: String,
    thinking: bool,
    done: Option<Value>,
    /// Web searches already said, by item id.
    searches: std::collections::BTreeSet<String>,
    /// Messages the model labelled `commentary`, by item id: what it says
    /// while working, not the reply — with what each said, and whether it is
    /// a tool request (never shown as thinking).
    commentary: Vec<(String, Commentary)>,
    /// Native function calls, as each item finishes.
    calls: Vec<(String, Value)>,
    /// True if any function call arrived incomplete or with truncated arguments.
    truncated_call: bool,
}

#[derive(Default)]
struct Commentary {
    text: String,
    /// Known once its first character arrives: `{` or a fence is a request.
    request: Option<bool>,
}

impl Stream {
    /// One `data:` payload. Text deltas go to `sink` as they arrive.
    pub fn event(&mut self, v: &Value, sink: &StreamSink) -> Result<(), ProviderFailure> {
        let kind = v["type"].as_str().unwrap_or("");
        match kind {
            "response.output_item.added" => {
                if v["item"]["phase"] == "commentary" {
                    if let Some(id) = v["item"]["id"].as_str() {
                        self.commentary
                            .push((id.to_string(), Commentary::default()));
                    }
                }
            }
            "response.output_text.delta" => {
                if let Some(d) = v["delta"].as_str().filter(|d| !d.is_empty()) {
                    let said = v["item_id"].as_str().and_then(|id| {
                        self.commentary
                            .iter_mut()
                            .find(|(c, _)| c == id)
                            .map(|(_, c)| c)
                    });
                    if let Some(c) = said {
                        c.text.push_str(d);
                        if c.request.is_none() {
                            let start = c.text.trim_start();
                            if start.is_empty() {
                                return Ok(());
                            }
                            c.request = Some(start.starts_with('{') || start.starts_with("```"));
                            if c.request == Some(false) {
                                self.thinking = true;
                                sink(StreamEvent::Reasoning(c.text.clone()));
                            }
                        } else if c.request == Some(false) {
                            self.thinking = true;
                            sink(StreamEvent::Reasoning(d.to_string()));
                        }
                    } else {
                        self.text.push_str(d);
                        sink(StreamEvent::Text(d.to_string()));
                    }
                }
            }
            "response.output_item.done" => match function_call_strict(&v["item"]) {
                Some(Ok(call)) => self.calls.push(call),
                Some(Err(_)) => self.truncated_call = true,
                None => {}
            },
            "response.completed" | "response.incomplete" => self.done = Some(v["response"].clone()),
            "response.failed" => return Err(failed(&v["response"])),
            "error" => {
                return Err(ProviderFailure::from_http(
                    502,
                    &json!({"error": {"message": v["message"]}}).to_string(),
                ))
            }
            // The reasoning's own words, when the provider gives them.
            "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
                if let Some(d) = v["delta"].as_str().filter(|d| !d.is_empty()) {
                    self.thinking = true;
                    sink(StreamEvent::Reasoning(d.to_string()));
                }
            }
            // The model searching the web: said once per search.
            k if k.starts_with("response.web_search_call.") => {
                let item = v["item_id"].as_str().unwrap_or("").to_string();
                if self.searches.insert(item) {
                    sink(StreamEvent::WebSearch);
                }
            }
            // A new part of a summary starts on a new paragraph.
            "response.reasoning_summary_part.added" if self.thinking => {
                sink(StreamEvent::Reasoning("\n\n".into()));
            }
            k if k.starts_with("response.reasoning") && k.ends_with(".delta") && !self.thinking => {
                self.thinking = true;
                sink(StreamEvent::Thinking);
            }
            _ => {}
        }
        Ok(())
    }

    pub fn finish(self, sink: &StreamSink) -> Result<ProviderResponse, ProviderFailure> {
        let ended = self.done.is_some();
        let done = self.done.unwrap_or(Value::Null);
        if self.truncated_call {
            return Err(ProviderFailure::OutputLimit {
                allowed: None,
                model_max: None,
                usage: TokenUsage::from_openai(&done["usage"]),
            });
        }
        // Native function calls are the reply.
        let calls = if self.calls.is_empty() {
            match function_calls_strict(&done) {
                Ok(c) => c,
                Err(_) => {
                    return Err(ProviderFailure::OutputLimit {
                        allowed: None,
                        model_max: None,
                        usage: TokenUsage::from_openai(&done["usage"]),
                    });
                }
            }
        } else {
            self.calls
        };
        if !calls.is_empty() {
            if done["status"] == "incomplete" {
                return Err(no_answer(&done, ended));
            }
            return Ok(response_of(
                crate::tools::calls_text(&calls, Value::Null),
                &done["usage"],
            ));
        }
        let mut text = self.text;
        // A tool request said as commentary is the reply (see output_text).
        if !is_tool_request(&text) {
            if let Some(request) = self
                .commentary
                .iter()
                .map(|(_, c)| c)
                .filter(|c| c.request == Some(true))
                .map(|c| c.text.trim().to_string())
                .rfind(|t| is_tool_request(t))
            {
                text = request;
            }
        }
        if text.is_empty() {
            // Nothing arrived as deltas: the final answer still carries it.
            if !self.thinking {
                let reasoning = reasoning_of(&done);
                if !reasoning.trim().is_empty() {
                    sink(StreamEvent::Reasoning(reasoning));
                }
            }
            text = output_text(&done);
            if !text.is_empty() {
                sink(StreamEvent::Text(text.clone()));
            }
        }
        if text.trim().is_empty() {
            return Err(no_answer(&done, ended));
        }
        Ok(response_of(text, &done["usage"]))
    }
}

/// Whether a failure of the Responses API means the endpoint (or the key's
/// permissions) does not offer it, so the other API should be used.
pub fn unavailable(failure: &ProviderFailure) -> bool {
    matches!(
        failure,
        ProviderFailure::Rejected(400 | 404 | 405 | 415 | 422, _)
            | ProviderFailure::Auth(401 | 403, _)
            | ProviderFailure::Server(501, _)
    )
}

/// Endpoints (base URL and model) that refused the Responses API in this
/// process. A provider is built per agent run and chat turn; without this
/// each would ask again first.
fn refused_endpoints() -> &'static std::sync::Mutex<std::collections::HashSet<String>> {
    static REFUSED: std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<String>>> =
        std::sync::OnceLock::new();
    REFUSED.get_or_init(Default::default)
}

pub fn refused(endpoint: &str, model: &str) -> bool {
    refused_endpoints()
        .lock()
        .map(|set| set.contains(&format!("{endpoint} {model}")))
        .unwrap_or(false)
}

pub fn remember_refusal(endpoint: &str, model: &str) {
    if let Ok(mut set) = refused_endpoints().lock() {
        set.insert(format!("{endpoint} {model}"));
    }
}

/// Endpoints and models that refused web search in this process.
pub fn web_refused(endpoint: &str, model: &str) -> bool {
    refused(&format!("web {endpoint}"), model)
}

pub fn remember_web_refusal(endpoint: &str, model: &str) {
    remember_refusal(&format!("web {endpoint}"), model);
}

/// The Chat Completions search tool found on each endpoint in this process.
fn found_tools() -> &'static std::sync::Mutex<std::collections::HashMap<String, &'static str>> {
    static FOUND: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<String, &'static str>>,
    > = std::sync::OnceLock::new();
    FOUND.get_or_init(Default::default)
}

pub fn found_search_tool(endpoint: &str) -> Option<&'static str> {
    found_tools()
        .lock()
        .ok()
        .and_then(|m| m.get(endpoint).copied())
}

pub fn remember_search_tool(endpoint: &str, tool: &'static str) {
    if let Ok(mut m) = found_tools().lock() {
        m.insert(endpoint.to_string(), tool);
    }
}

/// OpenAI's own web search tool type (Responses API; the Chat Completions
/// first try).
pub const WEB_SEARCH_TOOL: &str = "web_search";

/// The search tool a gateway's refusal names when it lists the tool types it
/// takes ("Expected 'function' | 'custom' | 'vercel:parallel_search' | …"):
/// `*:web_search`, then `*parallel_search`, `*perplexity_search`,
/// `*exa_search`, then any other search that is not a fetch.
pub fn search_tool_named(detail: &str) -> Option<&'static str> {
    let named: Vec<&str> = detail
        .split(['\'', '"', '`'])
        .skip(1)
        .step_by(2)
        .map(str::trim)
        .filter(|t| {
            !t.is_empty()
                && !t.contains(char::is_whitespace)
                && t.contains(':')
                && t.to_ascii_lowercase().contains("search")
                && !t.to_ascii_lowercase().contains("fetch")
        })
        .collect();
    let pick = |pred: &dyn Fn(&str) -> bool| named.iter().copied().find(|t| pred(t));
    pick(&|t| t.ends_with(":web_search"))
        .or_else(|| pick(&|t| t.ends_with("parallel_search")))
        .or_else(|| pick(&|t| t.ends_with("perplexity_search")))
        .or_else(|| pick(&|t| t.ends_with("exa_search")))
        .or_else(|| named.first().copied())
        .map(crate::intern)
}

/// The request features a 400 may be about, dropped one at a time:
/// `temperature` or the cache marks when its message names them, else the
/// effort (as before), the cache marks, then streaming.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Asked {
    pub effort: bool,
    pub cache: bool,
    /// The cache marks ask for an hour (Claude).
    pub hour: bool,
    pub temperature: bool,
    pub stream: bool,
    /// A reasoning summary (Responses API, chat only).
    pub summary: bool,
    /// The provider's built-in web search.
    pub web: bool,
    /// Audio and video sent as `file` parts, not `input_audio`/`video_url`.
    pub file_media: bool,
}

/// Words a refusal of the web search tool uses.
fn names_web(d: &str) -> bool {
    ["web_search", "web search", "tool", "search"]
        .iter()
        .any(|w| d.contains(w))
}

impl Asked {
    /// Drops what `detail` most likely refused; `false` when nothing is left.
    pub fn drop_for(&mut self, detail: &str) -> bool {
        let d = detail.to_ascii_lowercase();
        let named = |words: &[&str]| words.iter().any(|w| d.contains(w));
        if self.summary && named(&["summar"]) {
            self.summary = false;
        } else if self.temperature && named(&["temperature"]) {
            self.temperature = false;
        } else if self.cache && self.hour && named(&["ttl"]) {
            // A refused lifetime: the 5-minute marks may still be taken.
            self.hour = false;
        } else if self.cache && named(&["cache", "content"]) {
            self.cache = false;
        } else if self.effort && named(&["reasoning", "effort"]) {
            self.effort = false;
        } else if self.web {
            // Named or not, before the older guesses: the newest thing asked
            // for is the likeliest refused.
            self.web = false;
        } else if self.effort {
            self.effort = false;
        } else if self.cache {
            self.cache = false;
        } else if self.stream {
            self.stream = false;
        } else {
            return false;
        }
        true
    }

    /// Drops only what `detail` names. For the Responses API, where a 400
    /// that names nothing more likely means the endpoint lacks the API.
    pub fn drop_named(&mut self, detail: &str) -> bool {
        let d = detail.to_ascii_lowercase();
        let named = |words: &[&str]| words.iter().any(|w| d.contains(w));
        // "…verified to generate reasoning summaries": the summary, not the
        // effort.
        if self.summary && named(&["summar"]) {
            self.summary = false;
        } else if self.temperature && named(&["temperature"]) {
            self.temperature = false;
        } else if self.cache && named(&["cache", "content"]) {
            self.cache = false;
        } else if self.web && names_web(&d) {
            self.web = false;
        } else if self.effort && named(&["reasoning", "effort"]) {
            self.effort = false;
        } else if self.stream && named(&["stream"]) {
            self.stream = false;
        } else {
            return false;
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gpt_versions_are_read_through_prefixes() {
        assert_eq!(gpt_version("us.openai.gpt-6-sol"), Some((6, 0)));
        assert_eq!(gpt_version("global.openai.gpt-5.6-luna"), Some((5, 6)));
        assert_eq!(gpt_version("openai/gpt-5.5"), Some((5, 5)));
        assert_eq!(gpt_version("gpt-4.1"), Some((4, 1)));
        assert_eq!(gpt_version("openai.gpt-oss-120b-1:0"), None);
        assert_eq!(gpt_version("deepseek/deepseek-v4.1-flash"), None);
        assert!(explicit_breakpoints("gpt-6-luna") && !explicit_breakpoints("gpt-5.5"));
        assert!(uses_responses("openai.gpt-5-mini") && !uses_responses("gpt-4.1"));
    }

    #[test]
    fn marks_end_the_rules_and_the_last_two_user_runs_once_sent_again() {
        let r = ["system", "user", "assistant", "user", "user"];
        assert_eq!(cache_marks(&r), [true, true, false, false, true]);
        assert_eq!(cache_marks(&["system", "user"]), [true, false]);
        assert_eq!(cache_marks(&["user"]), [false]);
    }
    /// GPT-5.6 wrote its tool request as `commentary` and a guess as its
    /// `final_answer` (seen in a chat): the tools are what it asked
    /// for, and nothing it guessed in the same breath is the answer.
    #[test]
    fn a_tool_request_said_as_commentary_wins_over_a_guessed_answer() {
        let calls = r#"{"type":"tool_calls","calls":[{"tool":"project_overview","args":{}}]}"#;
        let guessed = r#"{"type":"answer","sections":[{"text":"No Drive file is linked."}]}"#;
        let answer = json!({"status":"completed","output":[
            {"type":"message","phase":"commentary","content":[{"type":"output_text","text":calls}]},
            {"type":"message","phase":"final_answer","content":[{"type":"output_text","text":guessed}]}]});
        assert_eq!(reply(&answer.to_string()).unwrap().text, calls);
        // Streamed: the request is not shown as thinking, and it is the reply.
        let mut stream = Stream::default();
        let said = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let seen = said.clone();
        let sink: StreamSink = std::sync::Arc::new(move |e| {
            if let StreamEvent::Reasoning(r) = e {
                seen.lock().unwrap().push(r);
            }
        });
        for v in [
            json!({"type":"response.output_item.added","item":{"id":"c1","type":"message","phase":"commentary"}}),
            json!({"type":"response.output_text.delta","item_id":"c1","delta":"Checking the project. "}),
            json!({"type":"response.output_item.added","item":{"id":"c2","type":"message","phase":"commentary"}}),
            json!({"type":"response.output_text.delta","item_id":"c2","delta":"  {\"type\":\"tool_calls\","}),
            json!({"type":"response.output_text.delta","item_id":"c2","delta":"\"calls\":[{\"tool\":\"project_overview\",\"args\":{}}]}"}),
            json!({"type":"response.output_item.added","item":{"id":"f1","type":"message","phase":"final_answer"}}),
            json!({"type":"response.output_text.delta","item_id":"f1","delta":guessed}),
            json!({"type":"response.completed","response":{"status":"completed","output":[]}}),
        ] {
            stream.event(&v, &sink).unwrap();
        }
        let out = stream.finish(&sink).unwrap();
        assert_eq!(out.text.trim(), calls);
        let thought = said.lock().unwrap().join("");
        assert_eq!(thought, "Checking the project. ", "no JSON under Thinking");
    }

    #[test]
    fn commentary_messages_are_not_the_reply() {
        let answer = json!({"status":"completed","output":[
            {"type":"reasoning","summary":[]},
            {"type":"message","phase":"commentary","content":[{"type":"output_text","text":"Reading {it}. "}]},
            {"type":"message","phase":"final_answer","content":[{"type":"output_text","text":"{\"type\":\"tool_calls\",\"calls\":[]}"}]}]});
        assert_eq!(
            reply(&answer.to_string()).unwrap().text,
            "{\"type\":\"tool_calls\",\"calls\":[]}"
        );
        let plain = json!({"output":[{"type":"message","content":[{"type":"output_text","text":"a"}]},
            {"type":"message","content":[{"type":"output_text","text":"b"}]}]});
        assert_eq!(reply(&plain.to_string()).unwrap().text, "ab");
    }

    #[test]
    fn sse_buffer_preserves_multibyte_utf8_and_trailing_event_without_newline() {
        let payload = "data: {\"text\":\"hello — 🚀\"}\n\ndata: {\"tail\":true}";
        let mut parser = SseBuffer::new();
        let mut events = Vec::new();
        for b in payload.as_bytes() {
            parser
                .push(std::slice::from_ref(b), &mut |v| {
                    events.push(v.clone());
                    Ok(())
                })
                .unwrap();
        }
        let plain = parser
            .finish(&mut |v| {
                events.push(v.clone());
                Ok(())
            })
            .unwrap();
        assert!(plain.is_none());
        assert_eq!(events.len(), 2, "{events:?}");
        assert_eq!(events[0]["text"], "hello — 🚀");
        assert_eq!(events[1]["tail"], true);
    }

    #[test]
    fn truncated_function_call_fails_with_output_limit() {
        let incomplete = json!({
            "status": "incomplete",
            "incomplete_details": {"reason": "max_output_tokens"},
            "output": [{
                "type": "function_call",
                "name": "jira_read_issue",
                "arguments": "{\"key\": \"PAY-",
                "status": "incomplete"
            }]
        });
        assert!(matches!(
            reply(&incomplete.to_string()),
            Err(ProviderFailure::OutputLimit { .. })
        ));
    }
}
