// SPDX-License-Identifier: Apache-2.0
//! Images Korestra gives a model from what it reads,
//! against the real
//! providers, no model: list a Jira issue's or a Confluence page's image
//! attachments, a Slack conversation's message images, or a GitHub issue's
//! body images, and fetch each the way a turn does (provider hosts only, its
//! credential). READ-ONLY. Prints names, types and sizes — never content and
//! never credentials.
//!
//! ```text
//! set -a; . ../.env; set +a
//! cargo run -p korestra-api --example live_images -- jira PLAT-12
//! cargo run -p korestra-api --example live_images -- confluence 123456
//! cargo run -p korestra-api --example live_images -- slack C0123ABCD
//! cargo run -p korestra-api --example live_images -- github owner/repo#7
//! ```

use korestra_api::live::{LiveConnectors, LiveImage, LiveSources};
use korestra_domain::TenantId;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let (provider, item) = (
        args.next()
            .ok_or("usage: live_images <jira|confluence|slack|github> <item>")?,
        args.next()
            .ok_or("usage: live_images <jira|confluence|slack|github> <item>")?,
    );
    let live = LiveConnectors {
        tenant: TenantId::new(),
    };
    let (images, as_user): (Vec<LiveImage>, bool) = match provider.as_str() {
        "jira" | "confluence" => (live.images_of(&provider, &item).await?, false),
        "slack" => {
            let as_user = live.available("slack-user");
            let (messages, _) = live.slack_history(&item, 20, None, as_user).await?;
            println!("read {} message(s)", messages.len());
            (
                messages.into_iter().flat_map(|m| m.images).collect(),
                as_user,
            )
        }
        "github" => {
            let (repo, number) = item.split_once('#').ok_or("owner/repo#number")?;
            let doc = live.github_issue(repo, number.parse()?).await?;
            (
                korestra_api::chat::images::github_images_in(&doc.text),
                false,
            )
        }
        other => return Err(format!("unknown provider {other}").into()),
    };
    println!("{provider} {item}: {} image(s)", images.len());
    for image in images {
        let host = reqwest::Url::parse(&image.url)
            .ok()
            .and_then(|u| u.host_str().map(String::from))
            .unwrap_or_default();
        match live.fetch_image(&provider, &image.url, as_user).await {
            Ok((media_type, bytes)) => {
                let read = korestra_attachments::prepare(
                    &image.name,
                    Some(media_type.as_str()),
                    &bytes,
                    &Default::default(),
                );
                println!(
                    "  {} from {host}: {media_type}, {} bytes, read as {}{}",
                    image.name,
                    bytes.len(),
                    read.kind.as_str(),
                    read.model_bytes
                        .map(|(b, t)| format!(" (fitted: {t}, {} bytes)", b.len()))
                        .unwrap_or_default()
                );
            }
            Err(e) => println!("  {} from {host}: NOT FETCHED — {e}", image.name),
        }
    }
    Ok(())
}
