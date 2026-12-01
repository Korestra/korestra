// SPDX-License-Identifier: Apache-2.0
//! Files Korestra lists and reads from what it reads,
//! against the real
//! providers, no model: list a Jira issue's or a Confluence page's
//! attachments, the files of a Slack conversation's messages (`slack-any`:
//! every conversation the person's token sees), or the files a GitHub issue or
//! pull request links, and fetch and read each the way `read_source_file` does
//! (provider hosts only, its credential). READ-ONLY. Prints names, types,
//! sizes, what was read and whether `FILE_MARKER` is in the text — never the
//! content and never credentials.
//!
//! ```text
//! set -a; . ../.env; set +a
//! cargo run -p korestra-api --example live_files -- jira PLAT-12
//! cargo run -p korestra-api --example live_files -- confluence 123456
//! cargo run -p korestra-api --example live_files -- slack-any -
//! cargo run -p korestra-api --example live_files -- github owner/repo#7
//! ```

use korestra_api::live::{LiveConnectors, LiveFile, LiveSources};
use korestra_domain::TenantId;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let usage = "usage: live_files <jira|confluence|slack-any|github> <item>";
    let (provider, item) = (args.next().ok_or(usage)?, args.next().ok_or(usage)?);
    let marker = korestra_domain::environment::var("FILE_MARKER")
        .ok()
        .filter(|m| !m.is_empty());
    let live = LiveConnectors {
        tenant: TenantId::new(),
    };
    let (files, as_user, fetch_as): (Vec<LiveFile>, bool, String) = match provider.as_str() {
        "jira" | "confluence" => (
            live.files_of(&provider, &item).await?,
            false,
            provider.clone(),
        ),
        "slack-any" => {
            let as_user = live.available("slack-user");
            let mut files = Vec::new();
            let conversations = live.slack_conversations(false).await?;
            println!("read {} conversation(s)", conversations.len());
            for c in conversations {
                if let Ok((messages, _)) = live.slack_history(&c.id, 200, None, as_user).await {
                    files.extend(messages.into_iter().flat_map(|m| m.files));
                }
            }
            (files, as_user, "slack".into())
        }
        "github" => {
            let (repo, number) = item.split_once('#').ok_or("owner/repo#number")?;
            let doc = live.github_issue(repo, number.parse()?).await?;
            (
                korestra_api::chat::source_files::github_files_in(&doc.text),
                false,
                provider.clone(),
            )
        }
        other => return Err(format!("unknown provider {other}").into()),
    };
    println!("{provider} {item}: {} file(s)", files.len());
    for file in files {
        let host = reqwest::Url::parse(&file.url)
            .ok()
            .and_then(|u| u.host_str().map(String::from))
            .unwrap_or_default();
        match live.fetch_file(&fetch_as, &file.url, as_user).await {
            Ok((media_type, bytes)) => {
                let declared = file.media_type.clone().unwrap_or(media_type.clone());
                let read = korestra_attachments::prepare(
                    &file.name,
                    Some(declared.as_str()),
                    &bytes,
                    &Default::default(),
                );
                let text = read.text.unwrap_or_default();
                println!(
                    "  {} from {host}: {media_type}, {} bytes, read as {} ({}), {} characters of text{}{}",
                    file.name,
                    bytes.len(),
                    read.kind.as_str(),
                    read.format,
                    text.chars().count(),
                    marker
                        .as_ref()
                        .map(|m| format!(", marker {}", if text.contains(m.as_str()) { "found" } else { "missing" }))
                        .unwrap_or_default(),
                    read.note.map(|n| format!(" — {n}")).unwrap_or_default(),
                );
            }
            Err(e) => println!("  {} from {host}: NOT FETCHED — {e}", file.name),
        }
    }
    Ok(())
}
