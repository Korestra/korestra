// SPDX-License-Identifier: Apache-2.0
//! Walk everything under a Confluence page or folder with the calls
//! `confluence_list_children` makes,
//! following every cursor and sub-folder. READ-ONLY. Prints counts and ids —
//! never content and never credentials.
//!
//! ```text
//! set -a; . ../.env; set +a
//! cargo run -p korestra-api --example confluence_tree -- <page-or-folder-id>
//! ```

use korestra_api::live::{LiveConnectors, LiveSources};
use korestra_domain::TenantId;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let root = std::env::args()
        .nth(1)
        .ok_or("usage: confluence_tree <page-or-folder-id>")?;
    let live = LiveConnectors {
        tenant: TenantId::new(),
    };
    let top = live.confluence_node(&root).await?;
    println!(
        "root {} is a {} in space {} ({} above it)",
        top.id,
        top.kind,
        top.space,
        top.ancestors.len()
    );
    let (mut pages, mut folders, mut calls, mut most_calls) = (0, 0, 0, 0);
    let mut queue = vec![top];
    while let Some(node) = queue.pop() {
        let mut cursor: Option<String> = None;
        let mut these = 0;
        loop {
            let found = live.confluence_children(&node, cursor.as_deref()).await?;
            calls += 1;
            these += 1;
            for c in found.children {
                match c.kind.as_str() {
                    "page" => pages += 1,
                    "folder" => folders += 1,
                    _ => {}
                }
                // A child is walked from its own record: its space and
                // ancestors, as the chat tool checks them.
                let child = live.confluence_node(&c.id).await?;
                if !child.ancestors.contains(&node.id) {
                    println!("ANCESTORS MISSING: {} does not list {}", child.id, node.id);
                }
                queue.push(child);
            }
            match found.next {
                Some(next) => cursor = Some(next),
                None => break,
            }
        }
        most_calls = most_calls.max(these);
    }
    println!(
        "under {root}: {pages} pages, {folders} folders, {calls} listing calls, \
         at most {most_calls} for one node"
    );
    Ok(())
}
