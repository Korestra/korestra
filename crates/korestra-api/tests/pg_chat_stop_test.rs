// SPDX-License-Identifier: Apache-2.0
//! Stopping a chat reply: "Give a stop button
//! in chat. So, when model response or thinking process can be stopped in
//! between and a follow-up message can be provided when user see that chat
//! going in wrong direction."

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::json;

use korestra_api::chat::{create_session, load_session, start_turn, stop_turn, TurnOptions};

#[path = "support/chat_fixture.rs"]
mod chat_fixture;
#[path = "../../korestra-storage/tests/pg_retrieval_harness.rs"]
mod harness;
use chat_fixture::*;

const OPTS: TurnOptions = TurnOptions {
    include_sources: true,
    include_pending: false,
};

/// First call: search memory. Second call: starts writing an answer, then
/// never finishes — a reply going the wrong way.
struct Wanders {
    calls: AtomicUsize,
    prompts: Arc<Mutex<Vec<String>>>,
}

fn flat(messages: &[korestra_model::AgentMessage]) -> String {
    messages
        .iter()
        .map(|m| format!("{}:\n{}", m.role.to_uppercase(), m.content))
        .collect::<Vec<_>>()
        .join("\n\n")
}

#[async_trait::async_trait]
impl korestra_model::Provider for Wanders {
    fn model_id(&self) -> String {
        "wanders".into()
    }
    async fn complete(
        &self,
        prompt: String,
    ) -> Result<korestra_model::ProviderResponse, korestra_model::ProviderFailure> {
        self.prompts.lock().unwrap().push(prompt);
        Ok(korestra_model::ProviderResponse {
            text: tools(json!([{"tool": "search_memory", "args": {"query": "tokens"}}])),
            cost_micros: 1,
            total_tokens: None,
            usage: Default::default(),
        })
    }
    async fn complete_messages_with(
        &self,
        messages: Vec<korestra_model::AgentMessage>,
        sink: Option<korestra_model::StreamSink>,
        _call: korestra_model::CallOptions,
    ) -> Result<korestra_model::ProviderResponse, korestra_model::ProviderFailure> {
        self.prompts.lock().unwrap().push(flat(&messages));
        if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
            return self.complete(String::new()).await;
        }
        if let Some(sink) = sink {
            sink(korestra_model::StreamEvent::Reasoning(
                "WANDER-THOUGHT maybe the billing system".into(),
            ));
            sink(korestra_model::StreamEvent::Text(
                "Tokens are about the billing system, WANDER-MARKER and ".into(),
            ));
        }
        std::future::pending::<()>().await;
        unreachable!()
    }
}

async fn wait_for_text(_f: &Fixture, session: uuid::Uuid) {
    for _ in 0..300 {
        let text = korestra_api::turn_feed::get(session)
            .map(|feed| feed.state().text)
            .unwrap_or_default();
        if text.contains("WANDER-MARKER") {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    panic!("the reply never started writing");
}

#[tokio::test]
async fn a_reply_is_stopped_mid_answer_kept_as_stopped_and_the_follow_up_knows() {
    let f = fixture().await;
    let pool = f.pg.pool.clone();
    let s = create_session(&pool, f.ctx, f.project, "How are tokens sent?")
        .await
        .unwrap();
    let prompts = Arc::new(Mutex::new(Vec::new()));
    let svc = korestra_model::ModelService::new(
        Box::new(Wanders {
            calls: AtomicUsize::new(0),
            prompts: prompts.clone(),
        }),
        u64::MAX,
    );
    let handle = start_turn(
        korestra_api::OwnedRunCtx {
            pool: pool.clone(),
            evidence: f.state.evidence.clone(),
            model: (Some((svc, "wanders".into()))).map(|(m, n)| (m, n, None)),
            live: None,
            context: f.ctx,
            project: f.project,
            scope: None,
        },
        s.id,
        "How are tokens sent?".into(),
        OPTS,
    )
    .await
    .unwrap();
    wait_for_text(&f, s.id).await;

    assert!(
        stop_turn(&pool, f.ctx, f.project, s.id).await.unwrap(),
        "a reply was being written"
    );
    tokio::time::timeout(std::time::Duration::from_secs(5), handle)
        .await
        .expect("the turn ends at once")
        .unwrap();
    let view = load_session(&pool, f.ctx, f.project, None, s.id)
        .await
        .unwrap()
        .unwrap();
    let m = &view.messages[1];
    assert_eq!(m.status, "stopped", "{m:?}");
    let reply = m.reply.as_ref().unwrap();
    assert_eq!(reply["mode"], "stopped");
    assert_eq!(reply["steps"][0]["tool"], "search_memory", "{reply}");
    assert!(
        reply["partial"]
            .as_str()
            .unwrap_or("")
            .contains("WANDER-MARKER"),
        "what was written is kept: {reply}"
    );
    assert!(reply["thinking"]
        .as_str()
        .unwrap_or("")
        .contains("WANDER-THOUGHT"));
    assert!(
        reply["sections"].as_array().is_none_or(|s| s.is_empty()),
        "never cited or verified: {reply}"
    );
    assert!(
        !stop_turn(&pool, f.ctx, f.project, s.id).await.unwrap(),
        "nothing left to stop"
    );

    // The follow-up turn is told what was stopped.
    let (next, next_prompts) =
        model(|_| answer(json!([{"text": "Tokens travel in a header.", "citation_ids": []}])));
    start_turn(
        korestra_api::OwnedRunCtx {
            pool: pool.clone(),
            evidence: f.state.evidence.clone(),
            model: (Some((next, "fake".into()))).map(|(m, n)| (m, n, None)),
            live: None,
            context: f.ctx,
            project: f.project,
            scope: None,
        },
        s.id,
        "No — I mean the API token header.".into(),
        OPTS,
    )
    .await
    .expect("a follow-up can be sent after a stop")
    .await
    .unwrap();
    let first = next_prompts.lock().unwrap()[0].clone();
    assert!(
        first.contains("stopped this answer before it was finished")
            && first.contains("WANDER-MARKER"),
        "the model knows what was stopped"
    );
    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}

#[tokio::test]
async fn nobody_else_can_stop_my_chat() {
    let f = fixture().await;
    let pool = f.pg.pool.clone();
    let s = create_session(&pool, f.ctx, f.project, "How are tokens sent?")
        .await
        .unwrap();
    let other =
        korestra_domain::RequestContext::new(f.ctx.tenant_id, korestra_domain::PrincipalId::new());
    assert!(matches!(
        stop_turn(&pool, other, f.project, s.id).await,
        Err(korestra_api::chat::ChatError::NotFound)
    ));
    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}

async fn post_stop(f: &Fixture, session: uuid::Uuid) -> u16 {
    use tower::ServiceExt;
    let req = axum::http::Request::builder()
        .method("POST")
        .uri(format!(
            "/api/v1/projects/{}/chats/{session}/stop",
            f.project.as_uuid()
        ))
        .body(axum::body::Body::empty())
        .unwrap();
    korestra_api::router(f.state.clone())
        .oneshot(req)
        .await
        .unwrap()
        .status()
        .as_u16()
}

#[tokio::test]
async fn the_stop_route_stops_a_waiting_reply_and_then_has_nothing_to_stop() {
    let f = fixture().await;
    let pool = f.pg.pool.clone();
    let s = create_session(&pool, f.ctx, f.project, "How are tokens sent?")
        .await
        .unwrap();
    // The model never answers: the reply waits on it.
    let gate = Arc::new(tokio::sync::Semaphore::new(0));
    let (m, _) = gated_model(|_| answer(json!([])), Some(gate));
    let handle = start_turn(
        korestra_api::OwnedRunCtx {
            pool: pool.clone(),
            evidence: f.state.evidence.clone(),
            model: (Some((m, "fake".into()))).map(|(m, n)| (m, n, None)),
            live: None,
            context: f.ctx,
            project: f.project,
            scope: None,
        },
        s.id,
        "How are tokens sent?".into(),
        OPTS,
    )
    .await
    .unwrap();
    assert_eq!(post_stop(&f, s.id).await, 202);
    tokio::time::timeout(std::time::Duration::from_secs(5), handle)
        .await
        .expect("stopped at once")
        .unwrap();
    let view = load_session(&pool, f.ctx, f.project, None, s.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(view.messages[1].status, "stopped");
    assert_eq!(post_stop(&f, s.id).await, 409);
    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}
