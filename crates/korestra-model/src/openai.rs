// SPDX-License-Identifier: Apache-2.0
//! OpenAI-compatible chat-completions provider adapter.
//!
//! The OpenAI-compatible endpoint family configured in the environment
//! (LLM_API_KEY / LLM_BASE_URL / LLM_MODEL).
//! The adapter is transport-only: it sends the bounded prompt and returns
//! raw text + usage. It holds no authorization state and can never write
//! anything — all validation remains in `ModelService`.

use async_trait::async_trait;

use std::sync::atomic::{AtomicBool, Ordering};

use crate::responses::Asked;
use crate::{
    AgentMessage, Provider, ProviderFailure, ProviderOptions, ProviderResponse, StreamEvent,
    StreamSink,
};

#[derive(Debug, Clone)]
pub struct OpenAiCompatConfig {
    pub base_url: String,
    pub api_key: String,
    pub model: String,
    pub timeout: std::time::Duration,
}

pub struct OpenAiCompatProvider {
    http: reqwest::Client,
    config: OpenAiCompatConfig,
    options: ProviderOptions,
    /// Cleared the first time the endpoint refuses `reasoning_effort`, so an
    /// endpoint that does not know the parameter is not asked twice.
    send_effort: AtomicBool,
    /// Cleared the first time the endpoint refuses `stream`.
    send_stream: AtomicBool,
    /// Cleared when the endpoint refuses the cache marks or key.
    send_cache: AtomicBool,
    /// Cleared when the endpoint refuses a cache mark's `ttl`: 5 minutes then.
    send_ttl: AtomicBool,
    /// Cleared when the model refuses `temperature`.
    send_temperature: AtomicBool,
    /// Cleared when the endpoint has no Responses API (GPT only).
    send_responses: AtomicBool,
    /// Cleared once the endpoint refuses a reasoning summary.
    send_summary: AtomicBool,
    /// Cleared once the endpoint refuses web search for this model.
    send_web: AtomicBool,
}

#[derive(serde::Deserialize)]
struct ChatCompletionResponse {
    choices: Vec<Choice>,
    #[serde(default)]
    usage: Option<serde_json::Value>,
}

#[derive(serde::Deserialize)]
struct Choice {
    #[serde(default)]
    message: Option<Message>,
    #[serde(default)]
    finish_reason: Option<String>,
}

#[derive(serde::Deserialize)]
struct Message {
    #[serde(default)]
    content: Option<String>,
    /// Native tool calls.
    #[serde(default)]
    tool_calls: Option<Vec<serde_json::Value>>,
}

/// The reply's tokens: `total_tokens` for the (optional) budget, and the
/// four counts that are priced.
/// `long`: every cache mark asked for an hour.
fn usage_of(usage: Option<&serde_json::Value>, long: bool) -> (Option<u64>, crate::TokenUsage) {
    let Some(u) = usage.filter(|u| u.is_object()) else {
        return (None, crate::TokenUsage::default());
    };
    let counted = crate::TokenUsage::from_openai_asked(u, long);
    let total = u["total_tokens"]
        .as_u64()
        .or_else(|| Some(counted.input + counted.output).filter(|t| *t > 0));
    (total, counted)
}

/// The longest any one HTTP exchange may last, whatever the call's own limits
/// (`ModelService` enforces those): a backstop, not a setting.
pub(crate) const HTTP_CEILING: std::time::Duration = std::time::Duration::from_secs(2 * 60 * 60);

/// An HTTP client whose timeout is for a connection gone **quiet**: it resets
/// with every piece of the answer, so a long reply that keeps arriving is not
/// cut. How long a call may take in
/// all is `ModelService`'s to decide.
pub fn http_client(idle: std::time::Duration) -> reqwest::Client {
    reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(15))
        .read_timeout(idle)
        .timeout(HTTP_CEILING)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .expect("reqwest client with valid config")
}

/// A transport error, named: no answer in time, or no answer at all. A read
/// that timed out while the body was arriving is a timeout too, not a
/// "disconnect".
pub fn transport_failure(e: reqwest::Error) -> ProviderFailure {
    if e.is_timeout() || timed_out_in_chain(&e) {
        ProviderFailure::Timeout
    } else {
        // The URL carries no secret (keys travel in headers), but keep the
        // text short and free of it anyway.
        let text = e.without_url().to_string();
        ProviderFailure::Disconnected(text.chars().take(200).collect())
    }
}

/// Whether any error behind `e` says it timed out (reqwest wraps a body
/// read's timeout in a decode error whose own text is "error decoding
/// response body").
fn timed_out_in_chain(e: &(dyn std::error::Error + 'static)) -> bool {
    let mut source = e.source();
    while let Some(err) = source {
        if err
            .downcast_ref::<std::io::Error>()
            .is_some_and(|io| io.kind() == std::io::ErrorKind::TimedOut)
            || err.to_string().contains("timed out")
        {
            return true;
        }
        source = err.source();
    }
    false
}

impl OpenAiCompatProvider {
    pub fn new(config: OpenAiCompatConfig) -> Self {
        let http = http_client(config.timeout);
        Self {
            http,
            config,
            options: ProviderOptions::default(),
            send_effort: AtomicBool::new(true),
            send_stream: AtomicBool::new(true),
            send_cache: AtomicBool::new(true),
            send_ttl: AtomicBool::new(true),
            send_temperature: AtomicBool::new(true),
            send_responses: AtomicBool::new(true),
            send_summary: AtomicBool::new(true),
            send_web: AtomicBool::new(true),
        }
    }

    /// Reasoning effort and output bound for every request.
    pub fn with_options(mut self, options: ProviderOptions) -> Self {
        self.options = options;
        self
    }

    fn url(&self, path: &str) -> String {
        format!("{}/{path}", self.config.base_url.trim_end_matches('/'))
    }

    /// What this model can be asked to cache: Claude takes `cache_control`
    /// marks on Chat Completions; GPT takes breakpoints (5.6 onward) or a
    /// cache key (earlier) on Responses, and a cache key on Chat Completions
    /// before 5.6. Others cache on their own.
    fn caches(&self, responses: bool) -> bool {
        let model = &self.config.model;
        if crate::responses::is_claude(model) {
            return !responses;
        }
        match crate::responses::gpt_version(model) {
            Some(_) if responses => true,
            Some(v) => v < (5, 6),
            None => false,
        }
    }

    /// Everything this connection still sends, for a first attempt.
    fn first_asked(&self, responses: bool, sink: bool, web: bool) -> Asked {
        let gpt5 = crate::responses::gpt_version(&self.config.model).is_some_and(|v| v >= (5, 0));
        Asked {
            web: web
                && self.options.web_search.is_some()
                && self.send_web.load(Ordering::Relaxed)
                && !crate::responses::web_refused(&self.config.base_url, &self.config.model),
            effort: self.options.effort.is_some() && self.send_effort.load(Ordering::Relaxed),
            cache: self.caches(responses) && self.send_cache.load(Ordering::Relaxed),
            // Claude's one-hour marks;
            // every other model has no lifetime to ask for.
            hour: self.options.cache_ttl == crate::CacheTtl::OneHour
                && crate::responses::offers_hour_cache(&self.config.model)
                && self.send_ttl.load(Ordering::Relaxed),
            // GPT-5 onward refuse it; Responses never gets it.
            temperature: !responses && !gpt5 && self.send_temperature.load(Ordering::Relaxed),
            stream: sink && self.send_stream.load(Ordering::Relaxed),
            // Chat (a sink) shows the reasoning; the Responses API gives it
            // only as a summary asked for.
            summary: responses && sink && self.send_summary.load(Ordering::Relaxed),
            file_media: files_as_file(&self.config.base_url),
        }
    }

    /// Stops sending what a retry answered without.
    fn remember(&self, first: Asked, answered: Asked) {
        for (was, now, flag) in [
            (first.effort, answered.effort, &self.send_effort),
            (first.cache, answered.cache, &self.send_cache),
            (first.hour, answered.hour, &self.send_ttl),
            (
                first.temperature,
                answered.temperature,
                &self.send_temperature,
            ),
            (first.stream, answered.stream, &self.send_stream),
            (first.summary, answered.summary, &self.send_summary),
            (first.web, answered.web, &self.send_web),
        ] {
            if was && !now {
                flag.store(false, Ordering::Relaxed);
            }
        }
        if first.web && !answered.web {
            crate::responses::remember_web_refusal(&self.config.base_url, &self.config.model);
            tracing::warn!(
                model = %self.config.model,
                "the endpoint refused web search for this model; answering without it"
            );
        }
    }

    /// The Chat Completions search tool: the one the owner named, else the
    /// one found on this endpoint, else OpenAI's own name.
    fn search_tool(&self) -> &'static str {
        self.options
            .web_search
            .and_then(|w| w.tool)
            .or_else(|| crate::responses::found_search_tool(&self.config.base_url))
            .unwrap_or(crate::responses::WEB_SEARCH_TOOL)
    }

    /// A Chat Completions body. Claude's marked messages carry their text as
    /// a part with `cache_control` — for an hour where offered, else the
    /// 5-minute cache (no ttl).
    fn chat_body(
        &self,
        messages: &[AgentMessage],
        asked: Asked,
        search_tool: &str,
        tools: Option<&[crate::ToolDef]>,
    ) -> serde_json::Value {
        use crate::tools::Wire;
        let model = &self.config.model;
        // With native tools, each stored call/result pair is sent as the
        // assistant's `tool_calls` and one `tool` message per call.
        let turns: Vec<Wire> = match tools {
            Some(_) => crate::tools::wire(messages),
            None => messages.iter().map(Wire::Message).collect(),
        };
        let roles: Vec<&str> = turns
            .iter()
            .map(|t| match t {
                Wire::Message(m) => m.role.as_str(),
                Wire::Calls { .. } => "assistant",
                Wire::Results { .. } => "user",
            })
            .collect();
        let claude_marks = asked.cache && crate::responses::is_claude(model);
        let marks = crate::responses::cache_marks(&roles);
        let mark = || {
            if asked.hour {
                serde_json::json!({"type": "ephemeral", "ttl": "1h"})
            } else {
                serde_json::json!({"type": "ephemeral"})
            }
        };
        let mut messages_json: Vec<serde_json::Value> = Vec::new();
        for (turn, marked) in turns.iter().zip(marks) {
            match turn {
                Wire::Message(m) => {
                    let mut text = serde_json::json!({"type": "text", "text": m.content});
                    if claude_marks && marked {
                        text["cache_control"] = mark();
                    }
                    // Files a person's message carries.
                    let parts: Vec<serde_json::Value> = if m.role == "user" {
                        m.parts
                            .iter()
                            .map(|p| chat_part(p, asked.file_media))
                            .collect()
                    } else {
                        vec![]
                    };
                    messages_json.push(if parts.is_empty() && !(claude_marks && marked) {
                        serde_json::json!({"role": m.role, "content": m.content})
                    } else {
                        let mut content = vec![text];
                        content.extend(parts);
                        serde_json::json!({"role": m.role, "content": content})
                    });
                }
                Wire::Calls { calls, .. } => messages_json.push(serde_json::json!({
                    "role": "assistant",
                    "content": null,
                    "tool_calls": calls.iter().map(|c| serde_json::json!({
                        "id": c.id,
                        "type": "function",
                        "function": {"name": c.name, "arguments": c.args.to_string()},
                    })).collect::<Vec<_>>(),
                })),
                Wire::Results { outputs, parts } => {
                    let last = outputs.len().saturating_sub(1);
                    for (k, (id, output)) in outputs.iter().enumerate() {
                        let content = if claude_marks && marked && k == last && parts.is_empty() {
                            serde_json::json!([{"type": "text", "text": output, "cache_control": mark()}])
                        } else {
                            serde_json::json!(output)
                        };
                        messages_json.push(serde_json::json!({
                            "role": "tool", "tool_call_id": id, "content": content,
                        }));
                    }
                    // Files the results gave (a tool message carries text only).
                    if !parts.is_empty() {
                        let mut text = serde_json::json!({"type": "text",
                            "text": "The files the tool results above gave you:"});
                        if claude_marks && marked {
                            text["cache_control"] = mark();
                        }
                        let mut content = vec![text];
                        content.extend(parts.iter().map(|p| chat_part(p, asked.file_media)));
                        messages_json.push(serde_json::json!({"role": "user", "content": content}));
                    }
                }
            }
        }
        let mut body = serde_json::json!({"model": model, "messages": messages_json});
        if asked.temperature {
            body["temperature"] = serde_json::json!(0.0);
        }
        if asked.effort {
            if let Some(effort) = self.options.effort {
                body["reasoning_effort"] = serde_json::json!(effort.as_str());
            }
        }
        if let Some(max) = self.options.max_output_tokens {
            body["max_tokens"] = serde_json::json!(max);
        }
        if asked.cache && crate::responses::gpt_version(model).is_some() {
            if let Some(key) = crate::responses::cache_key(messages) {
                body["prompt_cache_key"] = serde_json::json!(key);
            }
        }
        let mut listed: Vec<serde_json::Value> = tools
            .unwrap_or_default()
            .iter()
            .map(|d| {
                serde_json::json!({"type": "function", "function": {
                    "name": crate::wire_name(&d.name),
                    "description": d.description,
                    "parameters": d.parameters,
                }})
            })
            .collect();
        if asked.web {
            listed.push(serde_json::json!({ "type": search_tool }));
        }
        if !listed.is_empty() {
            body["tools"] = serde_json::json!(listed);
        }
        body
    }

    /// POST `body` and read its Server-Sent Events, each `data:` payload to
    /// `on_data`. An endpoint that ignores `stream` and answers with plain
    /// JSON returns that JSON instead.
    async fn read_events(
        &self,
        url: &str,
        body: &serde_json::Value,
        mut on_data: impl FnMut(&serde_json::Value) -> Result<(), ProviderFailure> + Send,
    ) -> Result<Option<String>, ProviderFailure> {
        let response = self
            .http
            .post(url)
            .header("Authorization", format!("Bearer {}", self.config.api_key))
            .json(body)
            .send()
            .await
            .map_err(transport_failure)?;
        let status = response.status();
        if !status.is_success() {
            let text = response.text().await.unwrap_or_default();
            return Err(ProviderFailure::from_http(status.as_u16(), &text));
        }
        crate::responses::read_sse(response, |v| on_data(v)).await
    }

    async fn post(
        &self,
        body: &serde_json::Value,
        long: bool,
    ) -> Result<ProviderResponse, ProviderFailure> {
        let response = self
            .http
            .post(self.url("chat/completions"))
            .header("Authorization", format!("Bearer {}", self.config.api_key))
            .json(body)
            .send()
            .await
            .map_err(transport_failure)?;
        let status = response.status();
        if !status.is_success() {
            let text = response.text().await.unwrap_or_default();
            return Err(ProviderFailure::from_http(status.as_u16(), &text));
        }
        let text = response.text().await.map_err(transport_failure)?;
        chat_reply(&text, long)
    }

    /// One streamed Chat Completions request: each text delta goes to `sink`
    /// as it arrives.
    async fn post_stream(
        &self,
        body: &serde_json::Value,
        sink: &StreamSink,
        long: bool,
    ) -> Result<ProviderResponse, ProviderFailure> {
        let mut body = body.clone();
        body["stream"] = serde_json::json!(true);
        // OpenAI reports a stream's tokens only when asked to.
        body["stream_options"] = serde_json::json!({"include_usage": true});
        let started = std::time::Instant::now();
        let mut text = String::new();
        let mut thinking = false;
        let mut usage_seen: Option<serde_json::Value> = None;
        let mut finish: Option<String> = None;
        // Native tool calls, by index: name and arguments as they arrive.
        let mut calls: std::collections::BTreeMap<u64, (String, String)> = Default::default();
        let plain = self
            .read_events(&self.url("chat/completions"), &body, |v| {
                if v.get("error").is_some() {
                    return Err(ProviderFailure::from_http(502, &v.to_string()));
                }
                let delta = &v["choices"][0]["delta"];
                // The reasoning's own words, passed on for the Thinking panel.
                for k in ["reasoning_content", "reasoning"] {
                    if let Some(r) = delta[k].as_str().filter(|r| !r.is_empty()) {
                        thinking = true;
                        sink(StreamEvent::Reasoning(r.to_string()));
                    }
                }
                if let Some(c) = delta["content"].as_str().filter(|c| !c.is_empty()) {
                    text.push_str(c);
                    sink(StreamEvent::Text(c.to_string()));
                }
                for (k, call) in delta["tool_calls"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .enumerate()
                {
                    let index = call["index"].as_u64().unwrap_or(k as u64);
                    let entry = calls.entry(index).or_default();
                    if let Some(n) = call["function"]["name"].as_str().filter(|n| !n.is_empty()) {
                        if entry.0.is_empty() {
                            entry.0 = n.to_string();
                        } else if entry.0 != n {
                            entry.0.push_str(n);
                        }
                    }
                    if let Some(a) = call["function"]["arguments"].as_str() {
                        entry.1.push_str(a);
                    }
                }
                if v["usage"].is_object() {
                    usage_seen = Some(v["usage"].clone());
                }
                if let Some(f) = v["choices"][0]["finish_reason"]
                    .as_str()
                    .filter(|f| !f.is_empty())
                {
                    finish = Some(f.to_string());
                }
                Ok(())
            })
            .await?;
        if let Some(plain) = plain {
            let reply = chat_reply(&plain, long)?;
            replay_chat_reasoning(&plain, sink);
            sink(StreamEvent::Text(reply.text.clone()));
            return Ok(reply);
        }
        let _ = thinking;
        let (total_tokens, usage) = usage_of(usage_seen.as_ref(), long);
        let raw_calls: Vec<(String, String)> = calls
            .into_values()
            .filter(|(name, _)| !name.is_empty())
            .collect();
        if !raw_calls.is_empty() {
            if matches!(finish.as_deref(), Some("length" | "max_tokens")) {
                return Err(ProviderFailure::OutputLimit {
                    allowed: None,
                    model_max: None,
                    usage,
                }
                .with_allowance(
                    self.options.max_output_tokens,
                    self.options.model_max_output,
                ));
            }
            let mut parsed_calls = Vec::with_capacity(raw_calls.len());
            for (name, args) in raw_calls {
                let Ok(val) = crate::tools::parse_args_strict(&serde_json::json!(args)) else {
                    return Err(ProviderFailure::OutputLimit {
                        allowed: None,
                        model_max: None,
                        usage,
                    }
                    .with_allowance(
                        self.options.max_output_tokens,
                        self.options.model_max_output,
                    ));
                };
                parsed_calls.push((name, val));
            }
            return Ok(ProviderResponse {
                text: crate::tools::calls_text(&parsed_calls, serde_json::Value::Null),
                cost_micros: total_tokens.unwrap_or(0).saturating_mul(100),
                total_tokens,
                usage,
            });
        }
        // Why a stream with no answer ended; gateways differ in sending the
        // last chunk, so text without one is still the answer.
        if let Some(failure) =
            crate::unfinished(finish.as_deref(), !text.is_empty(), false, usage, started)
        {
            return Err(failure.with_allowance(
                self.options.max_output_tokens,
                self.options.model_max_output,
            ));
        }
        Ok(ProviderResponse {
            text,
            cost_micros: total_tokens.unwrap_or(0).saturating_mul(100),
            total_tokens,
            usage,
        })
    }

    /// Chat Completions, dropping one refused feature at a time (a 400 that
    /// names temperature, the cache marks, the effort; else the effort, the
    /// marks, streaming) until the endpoint answers.
    async fn chat(
        &self,
        messages: &[AgentMessage],
        sink: Option<&StreamSink>,
        web: bool,
        tools: Option<&[crate::ToolDef]>,
    ) -> Result<ProviderResponse, ProviderFailure> {
        let first = self.first_asked(false, sink.is_some(), web);
        let mut asked = first;
        let named = self.options.web_search.and_then(|w| w.tool).is_some();
        let mut tool = self.search_tool();
        let mut looked = false;
        loop {
            let body = self.chat_body(messages, asked, tool, tools);
            // Writes are one-hour only when a one-hour mark was placed.
            let long = body["messages"].as_array().is_some_and(|ms| {
                ms.iter().any(|m| {
                    m["content"].as_array().is_some_and(|parts| {
                        parts
                            .iter()
                            .any(|p| p["cache_control"]["ttl"].as_str() == Some("1h"))
                    })
                })
            });
            let result = match sink {
                Some(sink) if asked.stream => self.post_stream(&body, sink, long).await,
                Some(sink) => match self.post_raw(&self.url("chat/completions"), &body).await {
                    Ok(text) => chat_reply(&text, long).inspect(|reply| {
                        replay_chat_reasoning(&text, sink);
                        sink(StreamEvent::Text(reply.text.clone()));
                    }),
                    Err(e) => Err(e),
                },
                None => self.post(&body, long).await,
            }
            .map_err(|f| {
                f.with_allowance(
                    self.options.max_output_tokens,
                    self.options.model_max_output,
                )
            });
            match result {
                // An endpoint that refuses `input_audio` / `video_url` may take
                // the same files as `file` parts (some gateways do).
                Err(ProviderFailure::Rejected(400, _))
                    if !asked.file_media && carries_audio_or_video(messages) =>
                {
                    asked.file_media = true;
                }
                Err(ProviderFailure::Rejected(400, detail)) => {
                    // A gateway that names its own search tools: use one.
                    if asked.web && !named && !looked {
                        looked = true;
                        if let Some(found) =
                            crate::responses::search_tool_named(&detail).filter(|t| *t != tool)
                        {
                            crate::responses::remember_search_tool(&self.config.base_url, found);
                            tracing::warn!(
                                "the endpoint offers web search as {found}; using it (set \
                                 KORESTRA_WEB_SEARCH to one of its search tools to choose)"
                            );
                            tool = found;
                            continue;
                        }
                    }
                    // Drop optional features before permanently refusing native tools:
                    // an unrelated 400 that happens to mention "tool"/"function"
                    // (e.g. temperature or reasoning effort incompatible with tools)
                    // should not blacklist native tools for the process.
                    if !asked.drop_for(&detail) {
                        if tools.is_some() && !asked.web && crate::tools::names_tools(&detail) {
                            crate::tools::remember_refusal(
                                &self.config.base_url,
                                &self.config.model,
                                &detail,
                            );
                            return Err(crate::tools::refusal(&detail));
                        }
                        return Err(ProviderFailure::Rejected(400, detail));
                    }
                }
                Ok(reply) => {
                    self.remember(first, asked);
                    if asked.file_media && !first.file_media {
                        remember_files_as_file(&self.config.base_url);
                        tracing::warn!(
                            "the endpoint refused audio/video parts and took them as files; \
                             sending them as files from now on"
                        );
                    }
                    return Ok(reply);
                }
                Err(e) => return Err(e),
            }
        }
    }

    /// GPT-5 onward through the Responses API (`{base}/responses`), with the
    /// same dropping of refused features; nothing is stored.
    async fn respond(
        &self,
        messages: &[AgentMessage],
        sink: Option<&StreamSink>,
        web: bool,
        tools: Option<&[crate::ToolDef]>,
    ) -> Result<ProviderResponse, ProviderFailure> {
        let model = &self.config.model;
        let explicit = crate::responses::explicit_breakpoints(model);
        let first = self.first_asked(true, sink.is_some(), web);
        let mut asked = first;
        loop {
            let ask = crate::responses::Ask {
                reasoning: self
                    .options
                    .effort
                    .filter(|_| asked.effort)
                    .map(|e| serde_json::json!({"effort": e.as_str()})),
                max_output_tokens: self.options.max_output_tokens,
                breakpoints: asked.cache && explicit,
                cache_key: (asked.cache && !explicit)
                    .then(|| crate::responses::cache_key(messages))
                    .flatten(),
                stream: asked.stream,
                summary: asked.summary,
                tools: asked
                    .web
                    .then(|| serde_json::json!([{ "type": crate::responses::WEB_SEARCH_TOOL }])),
                functions: tools.map(|t| t.to_vec()),
            };
            let body = crate::responses::body(model, messages, &ask);
            let url = self.url("responses");
            let result = match sink {
                Some(sink) if asked.stream => {
                    let mut stream = crate::responses::Stream::default();
                    match self
                        .read_events(&url, &body, |v| stream.event(v, sink))
                        .await
                    {
                        Ok(Some(plain)) => crate::responses::reply(&plain).inspect(|reply| {
                            crate::responses::replay_whole(&plain, sink);
                            sink(StreamEvent::Text(reply.text.clone()));
                        }),
                        Ok(None) => stream.finish(sink),
                        Err(e) => Err(e),
                    }
                }
                _ => match self.post_raw(&url, &body).await {
                    Ok(text) => crate::responses::reply(&text).inspect(|reply| {
                        if let Some(sink) = sink {
                            crate::responses::replay_whole(&text, sink);
                            sink(StreamEvent::Text(reply.text.clone()));
                        }
                    }),
                    Err(e) => Err(e),
                },
            };
            match result {
                Err(ProviderFailure::Rejected(400, detail)) => {
                    if !asked.drop_named(&detail) {
                        if tools.is_some() && crate::tools::names_tools(&detail) {
                            crate::tools::remember_refusal(
                                &self.config.base_url,
                                &self.config.model,
                                &detail,
                            );
                            return Err(crate::tools::refusal(&detail));
                        }
                        return Err(ProviderFailure::Rejected(400, detail));
                    }
                }
                Ok(reply) => {
                    self.remember(first, asked);
                    return Ok(reply);
                }
                Err(e) => return Err(e),
            }
        }
    }

    async fn post_raw(
        &self,
        url: &str,
        body: &serde_json::Value,
    ) -> Result<String, ProviderFailure> {
        let response = self
            .http
            .post(url)
            .header("Authorization", format!("Bearer {}", self.config.api_key))
            .json(body)
            .send()
            .await
            .map_err(transport_failure)?;
        let status = response.status();
        let text = response.text().await.unwrap_or_default();
        if !status.is_success() {
            return Err(ProviderFailure::from_http(status.as_u16(), &text));
        }
        Ok(text)
    }

    /// GPT-5 onward try the Responses API first; an endpoint without it is
    /// asked through Chat Completions from then on.
    async fn send(
        &self,
        messages: &[AgentMessage],
        sink: Option<&StreamSink>,
        web: bool,
        tools: Option<&[crate::ToolDef]>,
    ) -> Result<ProviderResponse, ProviderFailure> {
        let (base, model) = (&self.config.base_url, &self.config.model);
        if !crate::responses::uses_responses(model)
            || !self.send_responses.load(Ordering::Relaxed)
            || crate::responses::refused(base, model)
        {
            return self.chat(messages, sink, web, tools).await;
        }
        match self.respond(messages, sink, web, tools).await {
            Err(refused)
                if crate::responses::unavailable(&refused)
                    && !crate::tools::is_refusal(&refused) =>
            {
                let reply = self.chat(messages, sink, web, tools).await?;
                self.send_responses.store(false, Ordering::Relaxed);
                crate::responses::remember_refusal(base, model);
                tracing::warn!(
                    model = %self.config.model,
                    "the endpoint refused the Responses API ({refused}); answering through \
                     Chat Completions"
                );
                Ok(reply)
            }
            other => other,
        }
    }
}

/// A whole Chat Completions answer's reasoning, handed to a sink.
fn replay_chat_reasoning(text: &str, sink: &StreamSink) {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(text) else {
        return;
    };
    let message = &v["choices"][0]["message"];
    for k in ["reasoning_content", "reasoning"] {
        if let Some(r) = message[k].as_str().filter(|r| !r.trim().is_empty()) {
            sink(StreamEvent::Reasoning(r.to_string()));
            return;
        }
    }
}

/// Chat Completions `tool_calls` as (name, arguments).
fn native_calls_strict(
    list: &[serde_json::Value],
) -> Result<Vec<(String, serde_json::Value)>, &'static str> {
    let mut out = Vec::new();
    for c in list {
        let f = &c["function"];
        let Some(name) = f["name"].as_str().filter(|n| !n.is_empty()) else {
            continue;
        };
        let args = crate::tools::parse_args_strict(&f["arguments"])?;
        out.push((name.to_string(), args));
    }
    Ok(out)
}

/// A whole Chat Completions answer.
fn chat_reply(text: &str, long: bool) -> Result<ProviderResponse, ProviderFailure> {
    let parsed: ChatCompletionResponse = serde_json::from_str(text)
        .map_err(|e| ProviderFailure::Disconnected(format!("unreadable reply: {e}")))?;
    let (total_tokens, usage) = usage_of(parsed.usage.as_ref(), long);
    let first = parsed.choices.first();
    let finish = first.and_then(|c| c.finish_reason.as_deref());
    // Native tool calls are the reply, in Korestra's own call format.
    if let Some(raw_calls) = first
        .and_then(|c| c.message.as_ref())
        .and_then(|m| m.tool_calls.as_deref())
        .filter(|l| !l.is_empty())
    {
        if matches!(finish, Some("length" | "max_tokens")) {
            return Err(ProviderFailure::OutputLimit {
                allowed: None,
                model_max: None,
                usage,
            });
        }
        let Ok(calls) = native_calls_strict(raw_calls) else {
            return Err(ProviderFailure::OutputLimit {
                allowed: None,
                model_max: None,
                usage,
            });
        };
        if !calls.is_empty() {
            return Ok(ProviderResponse {
                text: crate::tools::calls_text(&calls, serde_json::Value::Null),
                cost_micros: total_tokens.unwrap_or(0).saturating_mul(100),
                total_tokens,
                usage,
            });
        }
    }
    let content = first
        .and_then(|c| c.message.as_ref())
        .and_then(|m| m.content.clone())
        .filter(|c| !c.is_empty())
        .ok_or_else(|| {
            // Why it ended with no answer.
            let stop = first
                .and_then(|c| c.finish_reason.as_deref())
                .unwrap_or("stop");
            crate::unfinished(Some(stop), false, false, usage, std::time::Instant::now())
                .unwrap_or(ProviderFailure::Empty)
        })?;
    Ok(ProviderResponse {
        text: content,
        // Counted against the optional token budget.
        cost_micros: total_tokens.unwrap_or(0).saturating_mul(100),
        total_tokens,
        usage,
    })
}

#[async_trait]
impl Provider for OpenAiCompatProvider {
    fn model_id(&self) -> String {
        self.config.model.clone()
    }

    async fn complete(&self, prompt_text: String) -> Result<ProviderResponse, ProviderFailure> {
        self.send(
            &[AgentMessage {
                parts: Vec::new(),
                role: "user".into(),
                content: prompt_text,
            }],
            None,
            false,
            None,
        )
        .await
    }

    async fn complete_messages(
        &self,
        messages: Vec<AgentMessage>,
    ) -> Result<ProviderResponse, ProviderFailure> {
        self.send(&messages, None, false, None).await
    }

    async fn complete_messages_streaming(
        &self,
        messages: Vec<AgentMessage>,
        sink: StreamSink,
    ) -> Result<ProviderResponse, ProviderFailure> {
        self.send(&messages, Some(&sink), false, None).await
    }

    async fn complete_messages_with(
        &self,
        messages: Vec<AgentMessage>,
        sink: Option<StreamSink>,
        call: crate::CallOptions,
    ) -> Result<ProviderResponse, ProviderFailure> {
        self.send(
            &messages,
            sink.as_ref(),
            call.web_search,
            call.tools.as_deref().map(|t| t.as_slice()),
        )
        .await
    }

    fn native_tools(&self) -> bool {
        !crate::tools::refused(&self.config.base_url, &self.config.model)
    }
}

type Endpoints = std::sync::Mutex<std::collections::BTreeSet<String>>;

fn file_media_endpoints() -> &'static Endpoints {
    static E: std::sync::OnceLock<Endpoints> = std::sync::OnceLock::new();
    E.get_or_init(Default::default)
}

/// Whether this endpoint was seen to take audio and video only as `file`
/// parts (this process).
fn files_as_file(base_url: &str) -> bool {
    file_media_endpoints()
        .lock()
        .is_ok_and(|e| e.contains(base_url))
}

fn remember_files_as_file(base_url: &str) {
    if let Ok(mut e) = file_media_endpoints().lock() {
        e.insert(base_url.to_string());
    }
}

fn carries_audio_or_video(messages: &[AgentMessage]) -> bool {
    messages
        .iter()
        .flat_map(|m| m.parts.iter())
        .any(|p| matches!(p.kind, crate::MediaKind::Audio | crate::MediaKind::Video))
}

/// A file as a Chat Completions content part: `image_url`, `input_audio`,
/// `video_url` (as OpenRouter-style gateways take them) or `file` (a PDF —
/// and audio and video too for an endpoint that takes them only so).
fn chat_part(p: &crate::MediaPart, file_media: bool) -> serde_json::Value {
    let as_file = || {
        serde_json::json!({"type": "file",
            "file": {"filename": p.name, "file_data": p.data_url()}})
    };
    match p.kind {
        crate::MediaKind::Image => {
            serde_json::json!({"type": "image_url", "image_url": {"url": p.data_url()}})
        }
        crate::MediaKind::Audio | crate::MediaKind::Video if file_media => as_file(),
        crate::MediaKind::Audio => serde_json::json!({"type": "input_audio",
            "input_audio": {"data": p.data, "format": p.audio_format()}}),
        crate::MediaKind::Video => {
            serde_json::json!({"type": "video_url", "video_url": {"url": p.data_url()}})
        }
        crate::MediaKind::Pdf => serde_json::json!({"type": "file",
            "file": {"filename": p.name, "file_data": p.data_url()}}),
    }
}
