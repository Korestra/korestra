// SPDX-License-Identifier: Apache-2.0
//! What the owner's Slack token can reach when Korestra looks everywhere:
//! the whole conversation list (member or not,
//! DMs and group DMs), a history read of a channel the person is NOT in, of a
//! DM and of a group DM, and Slack's own search. READ-ONLY. Prints counts and
//! kinds — never message text, names or credentials.
//!
//! ```text
//! set -a; . ../.env; set +a
//! cargo run -p korestra-api --example live_slack_reach
//! ```

use std::collections::BTreeMap;

use korestra_api::live::{LiveConnectors, LiveSources};
use korestra_domain::TenantId;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let live = LiveConnectors {
        tenant: TenantId::new(),
    };
    println!(
        "credentials: person {}, bot {}",
        live.available("slack-user"),
        live.available("slack")
    );
    let (all, left_out) = live.slack_all_conversations(true).await?;
    let mut kinds: BTreeMap<String, (usize, usize)> = BTreeMap::new();
    for c in &all {
        let e = kinds.entry(c.kind.clone()).or_default();
        e.0 += 1;
        e.1 += usize::from(c.is_member);
    }
    println!("conversations: {} in all", all.len());
    for (kind, (n, member)) in &kinds {
        println!("  {kind}: {n} listed, {member} the person is a member of");
    }
    println!("left out: {left_out:?}");
    let members = live.slack_conversations(true).await?.len();
    println!("member-only list (the old reach): {members}");

    // One of each kind that has anything to read.
    for (label, pick) in [
        (
            "a channel the person is not in",
            all.iter().find(|c| c.kind == "channel" && !c.is_member),
        ),
        (
            "a channel the person is in",
            all.iter().find(|c| c.kind == "channel" && c.is_member),
        ),
        ("a DM", all.iter().find(|c| c.kind == "im")),
        ("a group DM", all.iter().find(|c| c.kind == "mpim")),
    ] {
        match pick {
            None => println!("{label}: none in this workspace"),
            Some(c) => match live.slack_history(&c.id, 5, None, true).await {
                Ok((m, _)) => println!("{label}: read {} message(s)", m.len()),
                Err(e) => println!(
                    "{label}: refused — {}",
                    e.chars().take(120).collect::<String>()
                ),
            },
        }
    }
    match live.slack_search("the", 1).await {
        Ok(s) => {
            let dms = s
                .hits
                .iter()
                .filter(|h| matches!(h.kind.as_str(), "im" | "mpim"))
                .count();
            println!(
                "search: {} hit(s) on page 1 of {} ({dms} in DMs or group DMs)",
                s.hits.len(),
                s.pages
            );
        }
        Err(e) => println!(
            "search: refused — {}",
            e.chars().take(120).collect::<String>()
        ),
    }
    Ok(())
}
