// SPDX-License-Identifier: Apache-2.0
//! A reply the model is still writing is not cut at the call timeout: a long
//! reply, or one that takes long to prepare, was sometimes stopped.
//!
//! The timeout is for a call that has gone quiet; a stream whose pieces keep
//! arriving may run until the (much longer) stream limit.

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use korestra_domain::{PrincipalId, RequestContext, TenantId};
use korestra_model::openai::{OpenAiCompatConfig, OpenAiCompatProvider};
use korestra_model::{
    AgentMessage, AgentRequest, AgentStep, GatewayError, ModelService, StreamEvent, StreamSink,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

/// A Chat Completions endpoint that streams `pieces`, `gap` apart, then
/// `stall` more silence (a model that stopped writing) before it ends.
async fn slow_stream(pieces: usize, gap: Duration, stall: Duration) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            tokio::spawn(async move {
                let mut raw = Vec::new();
                let mut buf = [0u8; 16384];
                loop {
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    raw.extend_from_slice(&buf[..n]);
                    if let Some(i) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&raw[..i]).to_lowercase();
                        let length: usize = head
                            .lines()
                            .find_map(|l| l.strip_prefix("content-length:"))
                            .and_then(|v| v.trim().parse().ok())
                            .unwrap_or(0);
                        if raw.len() >= i + 4 + length {
                            break;
                        }
                    }
                }
                let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\
                            Transfer-Encoding: chunked\r\nConnection: close\r\n\r\n";
                if stream.write_all(head.as_bytes()).await.is_err() {
                    return;
                }
                async fn chunk(stream: &mut tokio::net::TcpStream, data: &str) -> bool {
                    let framed = format!("{:x}\r\n{data}\r\n", data.len());
                    stream.write_all(framed.as_bytes()).await.is_ok()
                }
                for i in 0..pieces {
                    let data = format!(
                        "data: {}\n\n",
                        serde_json::json!({"choices": [{"delta": {"content": format!("word{i} ")}}]})
                    );
                    if !chunk(&mut stream, &data).await {
                        return;
                    }
                    tokio::time::sleep(gap).await;
                }
                tokio::time::sleep(stall).await;
                if !chunk(&mut stream, "data: [DONE]\n\n").await {
                    return;
                }
                let _ = stream.write_all(b"0\r\n\r\n").await;
                let _ = stream.shutdown().await;
            });
        }
    });
    base
}

fn service(base: &str, call_timeout: Duration) -> ModelService {
    let provider = OpenAiCompatProvider::new(OpenAiCompatConfig {
        base_url: format!("{base}/v1"),
        api_key: "k".into(),
        model: "some-model".into(),
        timeout: call_timeout,
    });
    ModelService::new(Box::new(provider), u64::MAX)
        .with_call_timeout(call_timeout)
        .with_max_attempts(1)
}

fn request() -> AgentRequest {
    AgentRequest {
        context: RequestContext::new(TenantId::new(), PrincipalId::new()),
        purpose: "chat".into(),
        messages: vec![
            AgentMessage {
                parts: Vec::new(),
                role: "system".into(),
                content: "tools".into(),
            },
            AgentMessage {
                parts: Vec::new(),
                role: "user".into(),
                content: "Write a long answer.".into(),
            },
        ],
        allowed_ids: BTreeSet::new(),
        policy_epoch: "1".into(),
        budget: korestra_model::Budget {
            max_total_cost_micros: 10_000_000,
        },
        web_search: false,
        tools: Default::default(),
    }
}

fn sink() -> (StreamSink, Arc<Mutex<String>>) {
    let text = Arc::new(Mutex::new(String::new()));
    let seen = text.clone();
    let sink: StreamSink = Arc::new(move |e: StreamEvent| {
        if let StreamEvent::Text(t) = e {
            seen.lock().unwrap().push_str(&t);
        }
    });
    (sink, text)
}

#[tokio::test]
async fn a_reply_that_keeps_arriving_is_not_cut_at_the_call_timeout() {
    // 12 pieces, 200 ms apart: 2.4 s in all, over the 1 s call timeout — but
    // never quiet for more than 200 ms.
    let base = slow_stream(12, Duration::from_millis(200), Duration::ZERO).await;
    let (sink, text) = sink();
    let step = service(&base, Duration::from_secs(1))
        .run_agent_step_streaming(&request(), sink)
        .await
        .expect("a stream that is still writing runs to its end");
    assert!(
        matches!(step.step, AgentStep::Answer { .. }),
        "{:?}",
        step.step
    );
    assert!(
        text.lock().unwrap().contains("word11"),
        "the whole reply arrived: {}",
        text.lock().unwrap()
    );
}

#[tokio::test]
async fn a_stream_that_goes_quiet_still_times_out() {
    // One piece, then three seconds of silence against a one-second timeout.
    let base = slow_stream(1, Duration::ZERO, Duration::from_secs(3)).await;
    let (sink, _) = sink();
    let started = std::time::Instant::now();
    let err = service(&base, Duration::from_secs(1))
        .run_agent_step_streaming(&request(), sink)
        .await
        .expect_err("a model that stopped writing is a timeout");
    assert!(
        matches!(&err, GatewayError::Provider(m) if m.contains("timeout")),
        "{err:?}"
    );
    assert!(
        started.elapsed() < Duration::from_millis(2_500),
        "the quiet is noticed after the call timeout, not after the stall: {:?}",
        started.elapsed()
    );
}
