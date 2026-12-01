// SPDX-License-Identifier: Apache-2.0
//! `/compact` in chat: the model
//! writes one summary of a conversation, which replaces the older messages in
//! what later turns send. The summary is a derivative of the conversation —
//! it carries no evidence of its own and no ids.

use crate::{
    contains_secret_shape, split_think, strip_code_fence, Budget, GatewayError, InvocationRecord,
    InvocationStatus, ModelService, SYSTEM_PREAMBLE,
};

pub(crate) const CHAT_COMPACT_PROMPT_ID: &str = "chat-compact";
pub(crate) const CHAT_COMPACT_PROMPT_VERSION: u32 = 1;

pub(crate) const CHAT_COMPACT_PROMPT: &str = crate::prompt_text!("chat-compact");

#[derive(Debug, Clone)]
pub struct CompactRequest {
    pub context: korestra_domain::RequestContext,
    pub purpose: String,
    pub policy_epoch: String,
    pub budget: Budget,
    pub project_name: String,
    /// What the person asked to keep (`/compact <focus>`).
    pub focus: Option<String>,
    /// The turns to summarise, already fitted to the model's window and
    /// stripped of secret-shaped lines.
    pub conversation: String,
}

#[derive(Debug, Clone)]
pub struct CompactResult {
    /// The summary, trimmed of any reasoning and code fence; never empty.
    pub summary: String,
    pub record: InvocationRecord,
}

/// The prompt a request produces, so a caller can size the conversation it
/// hands over by the text that goes with it.
pub fn compact_prompt(template: &str, req: &CompactRequest) -> String {
    let mut out = format!(
        "{SYSTEM_PREAMBLE}\n\n{template}\n\nPROJECT:\nName: {}\n",
        req.project_name
    );
    if let Some(focus) = req.focus.as_deref().filter(|f| !f.trim().is_empty()) {
        out.push_str(&format!("\nFOCUS:\n{}\n", focus.trim()));
    }
    out.push_str(&format!("\nCONVERSATION:\n{}\n", req.conversation));
    out
}

/// Tokens the prompt takes before any of the conversation is added.
pub fn compact_overhead_tokens(req: &CompactRequest) -> usize {
    let empty = CompactRequest {
        conversation: String::new(),
        ..req.clone()
    };
    crate::estimate_tokens(&compact_prompt(CHAT_COMPACT_PROMPT, &empty))
}

impl ModelService {
    /// Summarise a conversation. Enforced here, as for every model call:
    /// nothing secret-shaped is sent, the budget is checked first, the
    /// prompt must fit the model's window; an empty reply is an error, never
    /// a summary.
    pub async fn run_chat_compaction(
        &self,
        request: &CompactRequest,
    ) -> Result<CompactResult, GatewayError> {
        let (prompt_version, template) = self
            .registry
            .get(CHAT_COMPACT_PROMPT_ID, CHAT_COMPACT_PROMPT_VERSION)?;
        if contains_secret_shape(&request.conversation)
            || request.focus.as_deref().is_some_and(contains_secret_shape)
        {
            return Err(GatewayError::SecretInEvidence);
        }
        self.check_budget(request.budget).await?;
        let prompt_text = compact_prompt(&template, request);
        let started = std::time::Instant::now();
        let (response, attempts) = self.call_bounded(&prompt_text).await?;
        {
            let mut remaining = self.remaining_budget_micros.lock().await;
            *remaining = remaining.saturating_sub(response.cost_micros);
        }
        let reply = split_think(&response.text).1;
        let summary = strip_code_fence(&reply).trim().to_string();
        if summary.is_empty() {
            return Err(GatewayError::MalformedOutput(
                "the model wrote no summary".into(),
            ));
        }
        Ok(CompactResult {
            summary,
            record: InvocationRecord {
                tenant_id: request.context.tenant_id,
                principal_id: request.context.principal_id,
                purpose: request.purpose.clone(),
                prompt_id: CHAT_COMPACT_PROMPT_ID.to_string(),
                prompt_version,
                model_id: self.provider.model_id(),
                schema_version: "chat-compact-v1".into(),
                policy_epoch: request.policy_epoch.clone(),
                status: InvocationStatus::Succeeded,
                cost_micros: response.cost_micros,
                latency_ms: started.elapsed().as_millis() as u64,
                attempts,
            },
        })
    }
}
