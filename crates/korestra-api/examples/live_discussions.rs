// SPDX-License-Identifier: Apache-2.0
//! Read one GitHub issue or pull request, or one Confluence page, the way
//! `github_read_issue` / `confluence_read_page` do.
//! READ-ONLY. Prints
//! counts and labels — never content and never credentials.
//!
//! ```text
//! set -a; . ../.env; set +a
//! cargo run -p korestra-api --example live_discussions -- github <owner/repo> <number>
//! cargo run -p korestra-api --example live_discussions -- confluence <page-id>
//! cargo run -p korestra-api --example live_discussions -- github-pr <owner/repo> <number>
//! cargo run -p korestra-api --example live_discussions -- github-commit <owner/repo> <sha>
//! cargo run -p korestra-api --example live_discussions -- github-compare <owner/repo> <base> <head>
//! cargo run -p korestra-api --example live_discussions -- github-get <api path>
//! ```

use korestra_api::live::{LiveConnectors, LiveSources};
use korestra_domain::TenantId;

fn count(record: &serde_json::Value, key: &str) -> usize {
    record
        .get(key)
        .and_then(|v| v.as_array())
        .map_or(0, Vec::len)
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let live = LiveConnectors {
        tenant: TenantId::new(),
    };
    match args
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .as_slice()
    {
        ["github", repo, number] => {
            let doc = live.github_issue(repo, number.parse()?).await?;
            let r = &doc.record;
            println!(
                "{} #{number}: {} comments, {} reviews, {} review comments ({} replies, {} on a file line), truncated {}",
                r["kind"].as_str().unwrap_or("?"),
                count(r, "comments"),
                count(r, "reviews"),
                count(r, "review_comments"),
                r["review_comments"]
                    .as_array()
                    .map_or(0, |a| a.iter().filter(|c| !c["in_reply_to"].is_null()).count()),
                r["review_comments"]
                    .as_array()
                    .map_or(0, |a| a.iter().filter(|c| c["path"].is_string() && c["line"].is_u64()).count()),
                r["truncated"]
            );
            for label in ["Comment by ", "Review by ", "Review comment by "] {
                println!(
                    "text lines starting {label:?}: {}",
                    doc.text.matches(&format!("\n{label}")).count()
                );
            }
        }
        // A pull request read whole.
        ["github-pr", repo, number] => {
            let pr = live.github_pull_request(repo, number.parse()?).await?;
            let with_diff = pr.files.iter().filter(|f| f.patch.is_some()).count();
            println!(
                "pull request #{number}: state {} merged {}, {} → {}, {} commits read of {}, {} files read of {} ({with_diff} with a diff), {} checks, {} comments, {} reviews, {} review comments, unreadable {:?}",
                pr.discussion.state,
                pr.merged,
                pr.head_ref,
                pr.base_ref,
                pr.commits.len(),
                pr.commit_count,
                pr.files.len(),
                pr.changed_files,
                pr.checks.len(),
                pr.discussion.comments.len(),
                pr.discussion.reviews.len(),
                pr.discussion.review_comments.len(),
                pr.unreadable
            );
            let diff_lines: usize = pr
                .files
                .iter()
                .filter_map(|f| f.patch.as_ref())
                .map(|p| {
                    p.lines()
                        .filter(|l| l.starts_with('+') || l.starts_with('-'))
                        .count()
                })
                .sum();
            println!("changed lines in the diffs: {diff_lines}");
        }
        ["github-commit", repo, sha] => {
            let c = live.github_commit(repo, sha).await?;
            println!(
                "commit {}: {} parents, {} files ({} with a diff), +{} -{}, {} checks, unreadable {:?}",
                &c.commit.sha[..c.commit.sha.len().min(7)],
                c.commit.parents.len(),
                c.commit.files.len(),
                c.commit.files.iter().filter(|f| f.patch.is_some()).count(),
                c.commit.additions,
                c.commit.deletions,
                c.checks.len(),
                c.unreadable
            );
        }
        ["github-compare", repo, base, head] => {
            let c = live.github_compare(repo, base, head).await?;
            println!(
                "compare {base}...{head}: {}, ahead {} behind {}, {} commits listed, {} files ({} with a diff)",
                c.status,
                c.ahead_by,
                c.behind_by,
                c.commits.len(),
                c.files.len(),
                c.files.iter().filter(|f| f.patch.is_some()).count()
            );
        }
        ["github-get", path] => {
            let v = live.github_get(path).await?;
            let shape = match &v {
                serde_json::Value::Array(a) => format!("a list of {}", a.len()),
                serde_json::Value::Object(o) => format!(
                    "an object with {}",
                    o.keys().take(6).cloned().collect::<Vec<_>>().join(", ")
                ),
                serde_json::Value::String(t) => format!("text, {} lines", t.lines().count()),
                other => other.to_string(),
            };
            println!("{path}: {shape}");
        }
        ["confluence", id] => {
            let doc = live.confluence_page(id).await?;
            let comments = doc.record["comments"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            let inline = comments.iter().filter(|c| c["inline"] == true).count();
            let passage = comments
                .iter()
                .filter(|c| c["selection"].is_string())
                .count();
            let replies = comments
                .iter()
                .filter(|c| c["parent_id"].is_string())
                .count();
            let states: Vec<String> = comments
                .iter()
                .filter_map(|c| c["resolution"].as_str().map(String::from))
                .collect();
            println!(
                "page {id}: {} comments, {inline} inline, {passage} with their passage, {replies} replies, states {states:?}",
                comments.len()
            );
            for label in ["Comment by ", "Inline comment by ", "  Reply by "] {
                println!(
                    "text lines starting {label:?}: {}",
                    doc.text.matches(&format!("\n{label}")).count()
                );
            }
            // Mentions and dates written in the page's own body.
            println!(
                "mentions written as names: {}, ids left unnamed: {}, dates kept: {}",
                doc.text.matches("| @").count() + doc.text.matches("\n@").count(),
                doc.text.matches("@{user:").count(),
                doc.text.matches("2030-01-15").count()
            );
            println!(
                "passage named in the text: {}",
                doc.text.contains(", on the passage \"")
            );
        }
        // A whiteboard, database or smart link.
        ["confluence-node", id] => {
            let node = live.confluence_node(id).await?;
            println!(
                "node {id}: kind {}, space known {}, {} ancestors",
                node.kind,
                !node.space.is_empty(),
                node.ancestors.len()
            );
            let children = live.confluence_children(&node, None).await?;
            println!("children listed: {}", children.children.len());
            if !matches!(node.kind.as_str(), "page" | "folder") {
                let doc = live.confluence_content(&node).await?;
                let r = &doc.record;
                println!(
                    "content: kind {}, author named {}, version {}, link {}, says the API gives no content {}",
                    r["kind"].as_str().unwrap_or("?"),
                    r["author"].is_string(),
                    r["version_number"],
                    r["url"].as_str().is_some_and(|u| u.starts_with("https://")),
                    doc.text.contains("does not give")
                );
            }
        }
        ["confluence-children", id] => {
            let node = live.confluence_node(id).await?;
            let children = live.confluence_children(&node, None).await?;
            let mut kinds: Vec<String> = children.children.iter().map(|c| c.kind.clone()).collect();
            kinds.sort();
            kinds.dedup();
            println!(
                "under {} {id}: {} items, kinds {kinds:?}",
                node.kind,
                children.children.len()
            );
        }
        _ => {
            return Err(
                "usage: live_discussions github <owner/repo> <number> | confluence <page-id> | \
                 confluence-node <id> | confluence-children <id>"
                    .into(),
            )
        }
    }
    Ok(())
}
