// SPDX-License-Identifier: Apache-2.0
//! Token estimates beside what the provider counted,
//! on a real ledger: one chat turn
//! records the estimate Korestra budgeted with and the provider's own input count
//! side by side, and the estimate is neither wildly low (a prompt fitted to
//! it would be refused) nor wildly high (it would cut the brief for nothing).

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use korestra_model::{ModelService, Provider, ProviderFailure, ProviderResponse, TokenUsage};
use serde_json::json;

use korestra_api::chat::{create_session, load_session, start_turn, TurnOptions};

#[path = "support/chat_fixture.rs"]
mod chat_fixture;
#[path = "../../korestra-storage/tests/pg_retrieval_harness.rs"]
mod harness;
use chat_fixture::*;

/// A provider that counts input like a typical tokenizer: about four
/// characters of English a token.
struct Counting {
    calls: Arc<Mutex<usize>>,
}

#[async_trait]
impl Provider for Counting {
    fn model_id(&self) -> String {
        "counting".into()
    }
    async fn complete(&self, prompt: String) -> Result<ProviderResponse, ProviderFailure> {
        let n = {
            let mut c = self.calls.lock().unwrap();
            *c += 1;
            *c
        };
        let text = if n == 1 {
            tools(json!([{"tool": "search_memory", "args": {"query": "JWT token header"}}]))
        } else {
            let found = id_with(&prompt, "`token` request header");
            json!({"type": "answer", "abstained": false,
                   "sections": [{"text": "A token header.", "citation_ids": found.into_iter().collect::<Vec<_>>()}],
                   "uncertainty": [], "followup_questions": []})
            .to_string()
        };
        Ok(ProviderResponse {
            text,
            cost_micros: 1,
            total_tokens: None,
            usage: TokenUsage {
                calls: 1,
                input: (prompt.chars().count() / 4) as u64,
                cache_read: 0,
                cache_write: 0,
                cache_write_1h: 0,
                output: 20,
            },
        })
    }
}

#[tokio::test]
async fn one_turn_records_the_estimate_beside_the_providers_count() {
    let f = fixture().await;
    let pool = f.pg.pool.clone();
    let s = create_session(&pool, f.ctx, f.project, "tokens")
        .await
        .unwrap();
    let model = ModelService::new(
        Box::new(Counting {
            calls: Arc::new(Mutex::new(0)),
        }),
        u64::MAX,
    );
    start_turn(
        korestra_api::OwnedRunCtx {
            pool: pool.clone(),
            evidence: f.state.evidence.clone(),
            model: (Some((model, "counting".into()))).map(|(m, n)| (m, n, None)),
            live: None,
            context: f.ctx,
            project: f.project,
            scope: None,
        },
        s.id,
        "How are JWT tokens sent?".into(),
        TurnOptions {
            include_sources: true,
            include_pending: false,
        },
    )
    .await
    .unwrap()
    .await
    .unwrap();
    let view = load_session(&pool, f.ctx, f.project, None, s.id)
        .await
        .unwrap()
        .unwrap();
    let reply = view.messages[1].reply.clone().unwrap();
    let estimated = reply["estimated_input_tokens"]
        .as_u64()
        .unwrap_or_else(|| panic!("the estimate is recorded: {reply}"));
    let counted = reply["usage"]["usage"]["input"]
        .as_u64()
        .expect("provider count");
    assert!(counted > 0);
    // Side by side, and in a sane band: never under the provider's count,
    // never more than double it.
    assert!(
        estimated >= counted,
        "estimate {estimated} under the provider's {counted}"
    );
    assert!(
        estimated <= counted * 2,
        "estimate {estimated} far over {counted}"
    );

    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}
