// SPDX-License-Identifier: Apache-2.0
//! A long conversation never overflows the chat model's context window:
//! it is
//! compacted when it would pass 90 % of it, and the earlier turns are listed
//! rather than dropped.

use korestra_api::chat::{chat_turn, ChatInput, HistoryEntry};
use korestra_model::estimate_tokens;

#[path = "support/chat_fixture.rs"]
mod chat_fixture;
#[path = "../../korestra-storage/tests/pg_retrieval_harness.rs"]
mod harness;
use chat_fixture::*;

fn greet(_prompt: &str) -> String {
    answer(serde_json::json!([{"text": "Hello again.", "citation_ids": []}]))
}

#[tokio::test]
async fn a_long_conversation_is_shortened_to_fit_the_model_and_says_so() {
    let f = fixture().await;
    let (svc, prompts) = model(greet);
    // Small enough that ten long turns must be compacted, large enough for
    // the chat's own rules.
    let svc = svc.with_context_window(12_000);
    let budget = svc.input_budget_tokens();
    let rules = svc.agent_rules_tokens(korestra_model::AgentPrompt::Chat);
    let history: Vec<HistoryEntry> = (0..10)
        .map(|i| HistoryEntry {
            role: if i % 2 == 0 { "user" } else { "assistant" }.into(),
            text: format!("turn {i}: {}", "long discussion of invoices ".repeat(100)),
            citations: vec![],
        })
        .collect();
    let reply = chat_turn(
        turn(&f, Some((&svc, "small-model")), None, None),
        &ChatInput {
            message: "So which provider did we pick in the end?".into(),
            history,
            include_sources: true,
            include_pending: false,
        },
    )
    .await
    .unwrap();
    assert_eq!(reply.mode, "model", "{reply:?}");
    let sent = prompts.lock().unwrap().clone();
    assert_eq!(sent.len(), 1);
    assert!(
        estimate_tokens(&sent[0]) <= budget + 2_000,
        "the conversation sent fits the window (rules included): {} vs {budget}",
        estimate_tokens(&sent[0])
    );
    // Compacted at 90 % of what the model can read after the gateway's rules,
    // which come on top (500 tokens for the messages' framing).
    let conversation = estimate_tokens(&sent[0]).saturating_sub(rules + 500);
    assert!(
        conversation <= (budget - rules) * 9 / 10,
        "compacted at 90 %: {conversation} vs {budget} less {rules} of rules"
    );
    assert!(sent[0].contains("So which provider did we pick in the end?"));
    let full_turn = format!("turn 0: {}", "long discussion of invoices ".repeat(100));
    assert!(!sent[0].contains(&full_turn), "the oldest turns go first");
    // …but they are listed, not dropped without a trace — the newest of
    // them first when the list itself must be short.
    assert!(
        sent[0].contains("EARLIER IN THIS CONVERSATION")
            && (sent[0].contains("- asked: turn") || sent[0].contains("- answer: turn")),
        "the earlier turns are listed"
    );
    assert!(
        reply
            .notes
            .iter()
            .any(|n| n.contains("compacted to fit Small Model's context window")),
        "{:?}",
        reply.notes
    );

    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}

/// With the 256k default, a smaller model that nobody described answers "too
/// long" — the turn shrinks the conversation and asks again instead of
/// giving up.
struct SmallWindow {
    limit_tokens: usize,
    prompts: std::sync::Arc<std::sync::Mutex<Vec<usize>>>,
}

#[async_trait::async_trait]
impl korestra_model::Provider for SmallWindow {
    fn model_id(&self) -> String {
        "small-window".into()
    }
    async fn complete(
        &self,
        prompt: String,
    ) -> Result<korestra_model::ProviderResponse, korestra_model::ProviderFailure> {
        let size = estimate_tokens(&prompt);
        self.prompts.lock().unwrap().push(size);
        if size > self.limit_tokens {
            return Err(korestra_model::ProviderFailure::ContextTooLong(
                "This model's maximum context length is exceeded.".into(),
            ));
        }
        Ok(korestra_model::ProviderResponse {
            text: greet(""),
            cost_micros: 1,
            total_tokens: None,
            usage: Default::default(),
        })
    }
}

#[tokio::test]
async fn a_model_smaller_than_assumed_gets_a_shorter_conversation_not_a_failure() {
    let f = fixture().await;
    let prompts = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let svc = korestra_model::ModelService::new(
        Box::new(SmallWindow {
            limit_tokens: 6_000,
            prompts: prompts.clone(),
        }),
        u64::MAX,
    );
    assert_eq!(svc.context_window(), 256_000, "the default window");
    let history: Vec<HistoryEntry> = (0..10)
        .map(|i| HistoryEntry {
            role: if i % 2 == 0 { "user" } else { "assistant" }.into(),
            text: format!("turn {i}: {}", "long discussion of invoices ".repeat(100)),
            citations: vec![],
        })
        .collect();
    let reply = chat_turn(
        turn(&f, Some((&svc, "undescribed")), None, None),
        &ChatInput {
            message: "So which provider did we pick in the end?".into(),
            history,
            include_sources: true,
            include_pending: false,
        },
    )
    .await
    .unwrap();
    assert_eq!(reply.mode, "model", "{reply:?}");
    let sizes = prompts.lock().unwrap().clone();
    assert!(
        sizes.len() >= 2 && *sizes.last().unwrap() <= 6_000,
        "{sizes:?}"
    );
    assert!(
        reply.notes.iter().any(|n| n.contains("compacted")),
        "{:?}",
        reply.notes
    );
    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}
