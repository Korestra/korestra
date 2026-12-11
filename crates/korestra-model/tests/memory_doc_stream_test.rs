// SPDX-License-Identifier: Apache-2.0
//! A memory write once took about half an hour. The
//! memory document was asked for in one unstreamed call bounded by the call
//! timeout in all: a document that took longer was cut and asked for again
//! from the start, up to three times a part. It is now streamed, so the call
//! timeout is the longest wait for the next piece and a document that keeps
//! arriving is not cut.

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use korestra_domain::{PrincipalId, RequestContext, TenantId};
use korestra_model::{
    AgentMessage, MemoryClaim, MemoryDocRequest, ModelService, Provider, ProviderFailure,
    ProviderResponse, StreamEvent, StreamSink,
};

const DOC: &str =
    "# Refunds\n\n## What the project is\n- Refunds are reconciled nightly. [C:aaaa1111]\n";

/// Writes the document in pieces over 1.5 s; asked unstreamed, it answers
/// only at the end.
struct SlowWriter {
    calls: Arc<AtomicU32>,
}

#[async_trait]
impl Provider for SlowWriter {
    fn model_id(&self) -> String {
        "slow-writer".into()
    }
    async fn complete(&self, _prompt: String) -> Result<ProviderResponse, ProviderFailure> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(1_500)).await;
        Ok(ProviderResponse {
            text: DOC.into(),
            ..Default::default()
        })
    }
    async fn complete_messages_streaming(
        &self,
        _messages: Vec<AgentMessage>,
        sink: StreamSink,
    ) -> Result<ProviderResponse, ProviderFailure> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        for line in DOC.split_inclusive('\n') {
            tokio::time::sleep(Duration::from_millis(300)).await;
            sink(StreamEvent::Text(line.into()));
        }
        Ok(ProviderResponse {
            text: DOC.into(),
            ..Default::default()
        })
    }
}

#[tokio::test]
async fn a_memory_document_that_keeps_arriving_is_not_cut_at_the_call_timeout() {
    let calls = Arc::new(AtomicU32::new(0));
    let svc = ModelService::new(
        Box::new(SlowWriter {
            calls: calls.clone(),
        }),
        u64::MAX,
    )
    .with_call_timeout(Duration::from_secs(1))
    .with_stream_timeout(Duration::from_secs(30));
    let out = svc
        .run_memory_document(&MemoryDocRequest {
            context: RequestContext::new(TenantId::new(), PrincipalId::new()),
            purpose: "test".into(),
            policy_epoch: "1".into(),
            budget: korestra_model::Budget {
                max_total_cost_micros: 10_000_000,
            },
            project_name: "Refunds".into(),
            description: String::new(),
            previous: None,
            changes: vec![],
            claims: vec![MemoryClaim {
                id: "aaaa1111".into(),
                kind: "requirement".into(),
                statement: "Refunds are reconciled nightly.".into(),
            }],
            part: None,
        })
        .await
        .expect("the document arrives whole");
    assert!(
        out.document.content.contains("[C:aaaa1111]"),
        "{:?}",
        out.document
    );
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "asked once, never again from the start"
    );
}
