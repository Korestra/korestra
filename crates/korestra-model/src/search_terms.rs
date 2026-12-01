// SPDX-License-Identifier: Apache-2.0
//! The search profile:
//! what to look for, from the project's name and description.
//! The model proposes; [`validate_search_terms`] decides what is used.

use crate::{
    contains_secret_shape, strip_code_fence, Budget, GatewayError, InvocationRecord,
    InvocationStatus, ModelService, SYSTEM_PREAMBLE,
};

pub(crate) const SEARCH_TERMS_PROMPT_ID: &str = "search-terms";
pub(crate) const SEARCH_TERMS_PROMPT_VERSION: u32 = 1;

pub(crate) const SEARCH_TERMS_PROMPT: &str = crate::prompt_text!("search-terms");

const MAX_NAMES: usize = 4;
const MAX_TOPICS: usize = 4;
const MIN_CHARS: usize = 4;
const MAX_CHARS: usize = 60;
const MAX_WORDS: usize = 6;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchTermsRequest {
    pub context: korestra_domain::RequestContext,
    pub purpose: String,
    pub policy_epoch: String,
    pub budget: Budget,
    pub project_name: String,
    pub description: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchTermsResult {
    pub names: Vec<String>,
    pub topics: Vec<String>,
    pub record: InvocationRecord,
}

/// One term as it may be used, or `None`: whitespace collapsed, 4–60
/// characters, at most six words, nothing credential-shaped, no quotes.
fn clean(term: &str) -> Option<String> {
    let t = term
        .replace(['"', '\u{201c}', '\u{201d}'], " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let chars = t.chars().count();
    if !(MIN_CHARS..=MAX_CHARS).contains(&chars)
        || t.split(' ').count() > MAX_WORDS
        || contains_secret_shape(&t)
        || !t.chars().any(|c| c.is_alphanumeric())
    {
        return None;
    }
    Some(t)
}

/// The names and topics to search for: the project's name first (when it is
/// long enough to search for), then what the model proposed that passes
/// [`clean`], without repeats (ignoring case), at most four of each.
pub fn validate_search_terms(name: &str, raw: &str) -> (Vec<String>, Vec<String>) {
    let mut seen: Vec<String> = Vec::new();
    let mut take = |term: &str, into: &mut Vec<String>, max: usize| {
        if into.len() >= max {
            return;
        }
        if let Some(t) = clean(term) {
            let key = t.to_lowercase();
            if !seen.contains(&key) {
                seen.push(key);
                into.push(t);
            }
        }
    };
    let mut names = Vec::new();
    let mut topics = Vec::new();
    take(name, &mut names, MAX_NAMES);
    let parsed: serde_json::Value =
        serde_json::from_str(strip_code_fence(raw)).unwrap_or(serde_json::Value::Null);
    for (key, into, max) in [
        ("names", &mut names, MAX_NAMES),
        ("topics", &mut topics, MAX_TOPICS),
    ] {
        for v in parsed[key].as_array().cloned().unwrap_or_default() {
            if let Some(s) = v.as_str() {
                take(s, into, max);
            }
        }
    }
    (names, topics)
}

impl ModelService {
    /// Ask for the project's search terms. Never writes anything; the caller
    /// stores the validated result.
    pub async fn run_search_terms(
        &self,
        request: &SearchTermsRequest,
    ) -> Result<SearchTermsResult, GatewayError> {
        let (prompt_version, template) = self
            .registry
            .get(SEARCH_TERMS_PROMPT_ID, SEARCH_TERMS_PROMPT_VERSION)?;
        if contains_secret_shape(&request.project_name)
            || contains_secret_shape(&request.description)
        {
            return Err(GatewayError::SecretInEvidence);
        }
        self.check_budget(request.budget).await?;
        let project = serde_json::json!({
            "name": request.project_name.trim(),
            "description": request.description.trim(),
        });
        let prompt_text = format!("{SYSTEM_PREAMBLE}\n\n{template}\n\nPROJECT_DATA:{project}");
        let started = std::time::Instant::now();
        let (response, attempts) = self.call_bounded(&prompt_text).await?;
        let (names, topics) = validate_search_terms(&request.project_name, &response.text);
        {
            let mut remaining = self.remaining_budget_micros.lock().await;
            *remaining = remaining.saturating_sub(response.cost_micros);
        }
        Ok(SearchTermsResult {
            names,
            topics,
            record: InvocationRecord {
                tenant_id: request.context.tenant_id,
                principal_id: request.context.principal_id,
                purpose: request.purpose.clone(),
                prompt_id: SEARCH_TERMS_PROMPT_ID.to_string(),
                prompt_version,
                model_id: self.provider.model_id(),
                schema_version: "search-terms-v1".into(),
                policy_epoch: request.policy_epoch.clone(),
                status: InvocationStatus::Succeeded,
                cost_micros: response.cost_micros,
                latency_ms: started.elapsed().as_millis() as u64,
                attempts,
            },
        })
    }
}
