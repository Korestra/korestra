// SPDX-License-Identifier: Apache-2.0
//! Project memory is the project's final understanding; who said, did or
//! changed what — and when — stays in the references.
//!
//! The prompts are the mechanism here, so their exact rules are asserted on
//! the text that leaves for the model.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use korestra_domain::{PrincipalId, RequestContext, TenantId};
use korestra_model::{
    AgentMessage, AgentRequest, ExtractionRequest, MemoryClaim, MemoryDocRequest, ModelService,
    ProjectContext, Provider, ProviderFailure, ProviderResponse,
};

struct Capturing {
    prompts: Arc<Mutex<Vec<String>>>,
    reply: String,
}

#[async_trait]
impl Provider for Capturing {
    fn model_id(&self) -> String {
        "capturing".into()
    }
    async fn complete(&self, prompt: String) -> Result<ProviderResponse, ProviderFailure> {
        self.prompts.lock().unwrap().push(prompt);
        Ok(ProviderResponse {
            text: self.reply.clone(),
            cost_micros: 1,
            total_tokens: None,
            usage: Default::default(),
        })
    }
}

fn service(reply: &str) -> (ModelService, Arc<Mutex<Vec<String>>>) {
    let prompts = Arc::new(Mutex::new(Vec::new()));
    let svc = ModelService::new(
        Box::new(Capturing {
            prompts: prompts.clone(),
            reply: reply.to_string(),
        }),
        u64::MAX,
    );
    (svc, prompts)
}

fn ctx() -> RequestContext {
    RequestContext::new(TenantId::new(), PrincipalId::new())
}

fn budget() -> korestra_model::Budget {
    korestra_model::Budget {
        max_total_cost_micros: 10_000_000,
    }
}

#[tokio::test]
async fn extraction_keeps_understanding_and_leaves_activity_to_the_references() {
    let (svc, prompts) = service(
        r#"{"schema_version":"claim-extraction-v1","claims":[],"relationships":[],"needs_context":[]}"#,
    );
    let out = svc
        .run_extraction_lenient(&ExtractionRequest {
            context: ctx(),
            purpose: "test".into(),
            evidence: vec![(
                "rev-1".into(),
                "Slack message in #eng by Eve on 2026-09-18: We picked SFTP for refunds because \
                 the bank throttles its API. @Dana can you take PAY-9?"
                    .into(),
            )],
            policy_epoch: "1".into(),
            budget: budget(),
            project: Some(ProjectContext {
                name: "Refunds".into(),
                description: "Nightly refund reconciliation.".into(),
                owner_items: vec![],
            }),
        })
        .await
        .unwrap();
    let prompt = prompts.lock().unwrap()[0].clone();
    assert_eq!(out.record.prompt_version, "v4");
    for rule in [
        // What memory is: the final understanding, from every kind of source.
        "PROJECT MEMORY",
        "what the project is",
        "architecture",
        "what is actually implemented",
        "the reasons for them",
        "plans and pending work",
        "a decision and its reason stated in a message, comment or ticket IS project knowledge",
        // What it is not: activity tracking, kept as references.
        "Do NOT extract activity tracking",
        "who said, asked, did, reviewed, changed or commented what",
        "who is assigned to or worked on an item",
        "the status or progress of an individual ticket",
        "kept separately as searchable references",
        // Stated in project terms, not as someone's words.
        "without naming who said it",
    ] {
        assert!(prompt.contains(rule), "missing {rule:?} in:\n{prompt}");
    }
}

#[tokio::test]
async fn the_memory_document_is_the_projects_understanding_not_its_activity_log() {
    let (svc, prompts) =
        service("# What the project is\n- Refunds reconcile nightly. [C:aaaa1111]");
    let out = svc
        .run_memory_document(&MemoryDocRequest {
            context: ctx(),
            purpose: "test".into(),
            policy_epoch: "1".into(),
            budget: budget(),
            project_name: "Refunds".into(),
            description: String::new(),
            previous: None,
            changes: vec![],
            claims: vec![MemoryClaim {
                id: "aaaa1111".into(),
                kind: "requirement".into(),
                statement: "Refunds are reconciled nightly against the bank file.".into(),
            }],
            part: None,
        })
        .await
        .unwrap();
    let prompt = prompts.lock().unwrap()[0].clone();
    assert_eq!(out.record.prompt_version, "v2");
    assert!(
        !prompt.contains("People and ownership"),
        "no people heading: {prompt}"
    );
    for rule in [
        "What the project is",
        "Architecture and parts",
        "What is implemented and how it works",
        "Decisions and why",
        "Plans and pending work",
        "not its activity log",
        "leave it out",
    ] {
        assert!(prompt.contains(rule), "missing {rule:?} in:\n{prompt}");
    }
}

#[tokio::test]
async fn chat_asks_the_references_for_who_when_and_what_changed() {
    let (svc, prompts) = service("Hello!");
    svc.run_agent_step(&AgentRequest {
        context: ctx(),
        purpose: "test".into(),
        messages: vec![
            AgentMessage {
                parts: Vec::new(),
                role: "system".into(),
                content: "Tools available now: search_memory, search_sources".into(),
            },
            AgentMessage {
                parts: Vec::new(),
                role: "user".into(),
                content: "hi".into(),
            },
        ],
        allowed_ids: Default::default(),
        policy_epoch: "1".into(),
        budget: budget(),
        web_search: false,
        tools: Default::default(),
    })
    .await
    .unwrap();
    let prompt = prompts.lock().unwrap()[0].clone();
    for rule in [
        "Project memory (M items) is the project's final understanding",
        "who said, did or changed what, and when",
        "When the references search is offered",
        "every recorded update",
    ] {
        assert!(prompt.contains(rule), "missing {rule:?} in:\n{prompt}");
    }
}
