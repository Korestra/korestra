// SPDX-License-Identifier: Apache-2.0
//! Live smoke for the lenient extraction path against the configured
//! OpenAI-compatible provider (LLM_API_KEY / LLM_BASE_URL / LLM_MODEL).
//! Prints counts and statements only — never the key, never raw output.
//!
//! Usage: set -a; . ../.env; set +a; cargo run -p korestra-model --example live_lenient

use korestra_domain::{PrincipalId, RequestContext, TenantId};
use korestra_model::{
    Budget, ExtractionRequest, ModelService, OpenAiCompatConfig, OpenAiCompatProvider,
};

#[tokio::main]
async fn main() {
    let cfg = OpenAiCompatConfig {
        base_url: korestra_domain::environment::var("LLM_BASE_URL").expect("LLM_BASE_URL"),
        api_key: korestra_domain::environment::var("LLM_API_KEY").expect("LLM_API_KEY"),
        model: korestra_domain::environment::var("LLM_MODEL").expect("LLM_MODEL"),
        timeout: std::time::Duration::from_secs(120),
    };
    let svc = ModelService::new(Box::new(OpenAiCompatProvider::new(cfg)), 50_000_000);
    let req = ExtractionRequest {
        context: RequestContext::new(TenantId::new(), PrincipalId::new()),
        purpose: "live-smoke".into(),
        evidence: vec![
            (
                "rev-slack-1".into(),
                "Decision: API clients must send the JWT in a `token` request header, not \
                 Authorization. Tokens expire after one hour."
                    .into(),
            ),
            (
                "rev-conf-1".into(),
                "The backend stores orders, payments, customers and products in MongoDB \
                 (database shreenathji). Passwords are hashed with bcryptjs using 13 salt rounds."
                    .into(),
            ),
        ],
        policy_epoch: "1".into(),
        budget: Budget {
            max_total_cost_micros: 50_000_000,
        },
        project: None,
    };
    match svc.run_extraction_lenient(&req).await {
        Ok(r) => {
            println!(
                "accepted={} dropped={} model={} attempts={}",
                r.accepted.len(),
                r.dropped.len(),
                r.record.model_id,
                r.record.attempts
            );
            for c in &r.accepted {
                println!(
                    "  + [{}|{}] {} :: {} = {}",
                    c.kind,
                    c.modality,
                    c.subject_label.clone().unwrap_or_default(),
                    c.predicate,
                    c.statement
                );
            }
            for d in &r.dropped {
                println!("  - {} ({})", d.statement, d.reason);
            }
        }
        Err(e) => println!("ERROR: {e}"),
    }
}
