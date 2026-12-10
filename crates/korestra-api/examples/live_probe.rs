// SPDX-License-Identifier: Apache-2.0
//! Probe each live source integration the chat agent uses, directly (no model),
//! against a project's configured sources. READ-ONLY. Prints counts, titles
//! and ids — never content and never credentials.
//!
//! ```text
//! set -a; . ../.env; set +a
//! cargo run -p korestra-api --example live_probe -- <project-slug>
//! ```

use korestra_api::live::{LiveConnectors, LiveSources};
use korestra_domain::TenantId;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let slug = std::env::args()
        .nth(1)
        .ok_or("usage: live_probe <project-slug>")?;
    let url = korestra_domain::environment::var("KORESTRA_DATABASE_URL")
        .map_err(|_| "KORESTRA_DATABASE_URL is not set")?;
    let pool = sqlx::PgPool::connect(&url).await?;
    let (tenant, project): (uuid::Uuid, uuid::Uuid) =
        sqlx::query_as("SELECT tenant_id, id FROM projects WHERE slug = $1")
            .bind(&slug)
            .fetch_one(&pool)
            .await?;
    let sources: Vec<(String, serde_json::Value)> = sqlx::query_as(
        "SELECT provider, config FROM sources WHERE tenant_id = $1 AND project_id = $2",
    )
    .bind(tenant)
    .bind(project)
    .fetch_all(&pool)
    .await?;
    let live = LiveConnectors {
        tenant: TenantId::from_uuid(tenant),
    };
    let list = |c: &serde_json::Value, k: &str| -> Vec<String> {
        c[k].as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default()
    };
    for (provider, config) in &sources {
        println!(
            "== {provider} (credentials available: {})",
            live.available(provider)
        );
        match provider.as_str() {
            "github" => {
                for repo in list(config, "repos") {
                    match live.github_tree(&repo).await {
                        Ok(t) => {
                            println!("tree {repo}: {} files at {}", t.paths.len(), &t.commit[..7]);
                            if let Some(p) = t.paths.iter().find(|p| p.ends_with(".js")) {
                                match live.github_file(&repo, &t.commit, p).await {
                                    Ok(text) => {
                                        println!("file {p}: {} lines", text.lines().count())
                                    }
                                    Err(e) => println!("file {p}: ERROR {e}"),
                                }
                            }
                        }
                        Err(e) => println!("tree {repo}: ERROR {e}"),
                    }
                    match live.github_commits(&repo, 3).await {
                        Ok(c) => println!(
                            "commits {repo}: {} ({})",
                            c.len(),
                            c.iter().map(|c| &c.sha[..7]).collect::<Vec<_>>().join(", ")
                        ),
                        Err(e) => println!("commits {repo}: ERROR {e}"),
                    }
                    match live.github_search_code(&repo, "token").await {
                        Ok(p) => println!("code search 'token' {repo}: {} files", p.len()),
                        Err(e) => println!("code search {repo}: ERROR {e}"),
                    }
                }
            }
            "confluence" => {
                let spaces = list(config, "space_keys");
                match live.confluence_search(&spaces, "token").await {
                    Ok(hits) => {
                        println!(
                            "search 'token' in {spaces:?}: {} pages ({})",
                            hits.len(),
                            hits.iter()
                                .map(|h| format!("{} [{}]", h.id, h.container))
                                .collect::<Vec<_>>()
                                .join(", ")
                        );
                        if let Some(h) = hits.first() {
                            match live.confluence_page(&h.id).await {
                                Ok(d) => println!(
                                    "page {}: space {}, {:?}, {} chars",
                                    h.id,
                                    d.container,
                                    d.title,
                                    d.text.len()
                                ),
                                Err(e) => println!("page {}: ERROR {e}", h.id),
                            }
                        }
                    }
                    Err(e) => println!("search: ERROR {e}"),
                }
            }
            "jira" => {
                let projects = list(config, "project_keys");
                match live.jira_search(&projects, "token").await {
                    Ok(hits) => println!("search 'token' in {projects:?}: {} issues", hits.len()),
                    Err(e) => println!("search: ERROR {e}"),
                }
            }
            "slack" => {
                let (as_user, dms) = korestra_api::factory::slack_auth(config);
                if as_user {
                    // Counts only: a personal token reads private conversations.
                    match live.slack_conversations(dms).await {
                        Ok(c) => println!("conversations (dms={dms}): {}", c.len()),
                        Err(e) => println!("conversations: ERROR {e}"),
                    }
                    match live.slack_search("the", 1).await {
                        Ok(h) => println!(
                            "search 'the': {} hits on page 1 of {} ({} in all)",
                            h.hits.len(),
                            h.pages,
                            h.total
                        ),
                        Err(e) => println!("search: ERROR {e}"),
                    }
                }
                for ch in list(config, "channels") {
                    match live.slack_history(&ch, 20, None, as_user).await {
                        Ok((m, older)) => println!(
                            "history {ch}: {} messages{}",
                            m.len(),
                            if older.is_some() {
                                ", older ones remain"
                            } else {
                                ""
                            }
                        ),
                        Err(e) => println!("history {ch}: ERROR {e}"),
                    }
                }
            }
            _ => {}
        }
    }
    Ok(())
}
