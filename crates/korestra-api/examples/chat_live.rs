// SPDX-License-Identifier: Apache-2.0
//! Live conversational-Ask drill: a real multi-turn conversation against a
//! real ledger and the configured model (`LLM_*`), READ-ONLY.
//!
//! It calls the same `chat_turn` the `/chat` route calls, without starting
//! `korestra serve` (which would also start the collection worker). Nothing is
//! written: a chat turn never touches the ledger.
//!
//! ```text
//! set -a; . ../.env; set +a
//! cargo run -p korestra-api --example chat_live -- <project-slug> [data-dir] [question…]
//! ```
//!
//! Prints structure (mode, what was read, citation kinds and labels, timing)
//! and the reply text. Never prints credentials.

use std::time::Instant;

use korestra_api::chat::{chat_turn, ChatInput, CitedRef, HistoryEntry, LiveConnectors, Turn};
use korestra_domain::{PrincipalId, ProjectId, RequestContext, TenantId};

const QUESTIONS: &[&str] = &[
    "Hi",
    "What is this project?",
    "How does login work?",
    "Where is the token checked after that?",
    "What is the Kubernetes deployment strategy?",
];

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let slug = args
        .next()
        .ok_or("usage: chat_live <project-slug> [data-dir]")?;
    let data_dir = args.next().unwrap_or_else(|| ".korestra-data".into());
    // Any further arguments replace the default questions.
    let asked: Vec<String> = args.collect();
    let questions: Vec<&str> = if asked.is_empty() {
        QUESTIONS.to_vec()
    } else {
        asked.iter().map(String::as_str).collect()
    };
    let url = korestra_domain::environment::var("KORESTRA_DATABASE_URL")
        .map_err(|_| "KORESTRA_DATABASE_URL is not set")?;
    let pool = sqlx::PgPool::connect(&url).await?;
    let evidence =
        korestra_storage::EvidenceStore::open(&std::path::Path::new(&data_dir).join("evidence"))
            .map_err(|e| format!("evidence store: {e:?}"))?;

    let (tenant, project): (uuid::Uuid, uuid::Uuid) =
        sqlx::query_as("SELECT tenant_id, id FROM projects WHERE slug = $1")
            .bind(&slug)
            .fetch_one(&pool)
            .await?;
    let principal: uuid::Uuid = sqlx::query_scalar(
        "SELECT id FROM principals WHERE tenant_id = $1 ORDER BY created_at LIMIT 1",
    )
    .bind(tenant)
    .fetch_one(&pool)
    .await?;
    let context = RequestContext::new(
        TenantId::from_uuid(tenant),
        PrincipalId::from_uuid(principal),
    );
    let model = korestra_api::distill::chat_model_from_env();
    println!(
        "project {slug}; model: {}",
        model
            .as_ref()
            .map(|m| m.1.as_str())
            .unwrap_or("NOT CONFIGURED")
    );

    let web = korestra_api::web_fetch::WebFetcher::from_env(false);
    let mut history: Vec<HistoryEntry> = Vec::new();
    for q in questions {
        let started = Instant::now();
        let reply = chat_turn(
            Turn {
                pool: &pool,
                evidence: &evidence,
                model: model.as_ref().map(|(m, n)| (m, n.as_str())),
                live: Some(&LiveConnectors {
                    tenant: TenantId::from_uuid(tenant),
                }),
                context,
                project: ProjectId::from_uuid(project),
                scope: None,
                events: None,
                wide: korestra_api::references::wide_search_enabled(),
                web: web.as_ref(),
                web_search: korestra_api::llm::web_search_allowed(false),
                mcp: None,
                files: None,
                transcripts: &[],
                feedback_chat: None,
                agent: None,
                commands: None,
                approvals: None,
                unattended: false,
                media: korestra_api::chat_attachments::Takes::none(),
                history_scope: None,
                reply_seq: None,
            },
            &ChatInput {
                message: q.to_string(),
                history: history.clone(),
                include_sources: true,
                include_pending: false,
            },
        )
        .await?;
        println!("\n=== Q: {q}");
        println!(
            "mode={} abstained={} read_claims={} read_sources={} withdrawn={:?} {:.1}s",
            reply.mode,
            reply.abstained,
            reply.read_claims,
            reply.read_sources,
            reply.withdrawn_turns,
            started.elapsed().as_secs_f64()
        );
        for s in &reply.sections {
            let cites: Vec<String> = s
                .citations
                .iter()
                .map(|c| format!("{}:{}", c.kind, c.label))
                .collect();
            println!("  - {}  {:?}", s.text, cites);
        }
        for step in &reply.steps {
            println!(
                "  tool: {} {:?} -> {}",
                step.tool, step.detail, step.outcome
            );
        }
        for n in &reply.notes {
            println!("  note: {n}");
        }
        if !reply.followup_questions.is_empty() {
            println!("  follow-ups: {:?}", reply.followup_questions);
        }
        history.push(HistoryEntry {
            role: "user".into(),
            text: q.to_string(),
            citations: vec![],
        });
        let mut cited: Vec<CitedRef> = Vec::new();
        for c in reply.sections.iter().flat_map(|s| s.citations.iter()) {
            let id = match c.kind.as_str() {
                "claim" => c.claim_id,
                "live" => c.source_id,
                _ => c.revision_id,
            };
            if let Some(id) = id {
                cited.push(CitedRef {
                    kind: c.kind.clone(),
                    id,
                });
            }
        }
        history.push(HistoryEntry {
            role: "assistant".into(),
            text: reply
                .sections
                .iter()
                .map(|s| s.text.as_str())
                .collect::<Vec<_>>()
                .join("\n"),
            citations: cited,
        });
    }
    Ok(())
}
