// SPDX-License-Identifier: Apache-2.0
//! Live sandbox validation against an approved Slack workspace
//! (or the approved `SLACK_URL` sandbox-harness proxy).
//! Opt-in: without `KORESTRA_SLACK_LIVE=1` the test returns immediately.
//!
//! Required env: SLACK_BOT_TOKEN (xoxb-... bot token, read-only scopes)
//! Optional env: SLACK_TEAM_ID  (workspace/team namespace pin)
//!               SLACK_URL      (sandbox/proxy base; default https://slack.com)
//!               KORESTRA_SLACK_CHANNEL      (limit observation to one channel id)
//!               KORESTRA_SLACK_MAX_MESSAGES (per-channel cap; default 200)
//!               KORESTRA_SLACK_BASELINE     (path for cross-run edit/revoke detection)
//!
//! Run:
//!   set -a; . ./.env; set +a
//!   KORESTRA_SLACK_LIVE=1 cargo test -p korestra-connector-slack --test live_sandbox -- --nocapture
//!
//! Read-only by construction: the adapter only GETs; nothing is posted,
//! edited or deleted by Korestra. Token/base values are never printed.

use std::collections::BTreeMap;

use korestra_connector_slack::{
    slack_transport, slack_transport_at, SlackClient, SlackConnector, SlackConnectorConfig,
};
use korestra_connectors::{ProviderIdentity, ProviderItemStamp, SourceConnector};
use korestra_domain::TenantId;

fn live_env() -> Option<(
    SlackClient<korestra_connector_http::ReqwestTransport>,
    bool,
    usize,
)> {
    if korestra_domain::environment::var("KORESTRA_SLACK_LIVE").as_deref() != Ok("1") {
        eprintln!("live slack sandbox skipped (set KORESTRA_SLACK_LIVE=1 to enable)");
        return None;
    }
    let token = match korestra_domain::environment::var("SLACK_BOT_TOKEN") {
        Ok(t) if !t.is_empty() => t,
        _ => {
            eprintln!("KORESTRA_SLACK_LIVE=1 but SLACK_BOT_TOKEN missing; live gate stays BLOCKED");
            return None;
        }
    };
    let custom = korestra_domain::environment::var("SLACK_URL")
        .ok()
        .filter(|u| !u.is_empty());
    // Bounded live observation: a sandbox probe is a compatibility gate, not
    // a full-workspace import.
    let cap: usize = korestra_domain::environment::var("KORESTRA_SLACK_MAX_MESSAGES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(200);
    let transport = if let Some(b) = &custom {
        println!("LIVE slack base: custom sandbox harness (value withheld)");
        slack_transport_at(b, &token)
    } else {
        slack_transport(&token)
    }
    .expect("slack transport");
    Some((SlackClient::new(transport), custom.is_some(), cap))
}

#[tokio::test]
async fn live_slack_read_only_observation_is_deterministic() {
    let Some((client, custom_base, cap)) = live_env() else {
        return;
    };

    // 1) auth.test: token liveness + team identity (token never printed).
    //    A custom sandbox harness may not implement auth.test; on the default
    //    host it is required proof the token is live.
    let auth = client.get("/api/auth.test").await;
    let auth_team: Option<String> = match auth {
        Ok(body) => {
            let team = team_id_of(&body, "team_id");
            println!("LIVE slack auth: ok, team_id={team:?} (token withheld)");
            team
        }
        Err(e) => {
            assert!(
                custom_base,
                "auth.test failed against https://slack.com: {e}"
            );
            eprintln!("LIVE slack auth.test unavailable on custom harness; continuing");
            None
        }
    };
    let env_team = korestra_domain::environment::var("SLACK_TEAM_ID")
        .ok()
        .filter(|s| !s.is_empty());
    if let (Some(expected), Some(observed)) = (&env_team, &auth_team) {
        assert_eq!(
            expected, observed,
            "token team {observed:?} does not match SLACK_TEAM_ID {expected:?}; refusing cross-team observation"
        );
    }

    // 2) Team-pinned connector config. Empty channel list = every channel the
    //    app is a member of (discovery scope); DMs/MPIMs are off by
    //    construction in the connector's own request paths.
    let mut config = SlackConnectorConfig::new(vec![], auth_team.clone());
    if let Some(ch) = korestra_domain::environment::var("KORESTRA_SLACK_CHANNEL")
        .ok()
        .filter(|s| !s.is_empty())
    {
        config.channels = vec![ch];
    }
    config.max_messages_per_channel = cap;
    let explicit_channels = !config.channels.is_empty();
    let connector = SlackConnector::new(client, TenantId::new(), config);

    // 3) Channel discovery (public/private only — never im/mpim, path-pinned).
    let (channels, list_gaps) = connector.list_channels().await.expect("list_channels");
    println!(
        "LIVE slack channels visible: {} (member: {}), gaps={}",
        channels.len(),
        channels.iter().filter(|c| c.is_member).count(),
        list_gaps.len()
    );
    for ch in &channels {
        println!(
            "LIVE channel {} #{} private={} member={}",
            ch.id, ch.name, ch.is_private, ch.is_member
        );
    }
    assert!(
        !channels.is_empty(),
        "sandbox bot must see at least one channel (invite the app to a test channel)"
    );
    let member_channels: Vec<&korestra_connector_slack::SlackChannel> =
        channels.iter().filter(|c| c.is_member).collect();
    if member_channels.is_empty() && !explicit_channels {
        panic!(
            "LIVE GATE BLOCKED ON MEMBERSHIP: the app is visible in the workspace but is not a \
             member of any channel, so no history is observable. Invite the Slack app/bot to a \
             test channel (e.g. via /invite in the sandbox) or provide a token already in a \
             channel, then re-run. This is an owner-side sandbox action; {product_name} stays read-only \
             and never self-joins.", product_name = korestra_domain::PRODUCT
        );
    }

    // 4) Bounded bootstrap through the SourceConnector contract.
    let (items, boot_gaps) = connector.bootstrap().await.expect("bootstrap");
    println!(
        "LIVE slack adapter bootstrap: items={} gaps={} provider={}",
        items.len(),
        boot_gaps.len(),
        connector.capabilities().provider
    );
    assert!(connector.capabilities().validate().is_ok());
    assert!(
        !connector.capabilities().features.deletes,
        "live manifest must keep deletes=false (no polling tombstones)"
    );

    // Deterministic observation invariants on real data.
    for item in &items {
        assert!(
            item.native_version.contains('#'),
            "native version = ts + content hash"
        );
        assert_eq!(item.content_hash.len(), 64);
        assert!(
            item.content.get("user").is_some() || item.content.get("bot_id").is_some(),
            "every message keeps its author (no anonymous synthesis)"
        );
        assert!(
            item.event_time.is_none(),
            "slack ts is not RFC3339; effective time stays unknown"
        );
        assert!(item.acl.incomplete, "channel ACL snapshots stay incomplete");
        assert!(!item.deleted, "polling never asserts deletions");
    }

    let thread_replies = items
        .iter()
        .filter(|i| i.content["is_thread_reply"] == true)
        .count();
    println!("LIVE slack thread replies observed: {thread_replies}");

    // 5) Incremental pass immediately after bootstrap: bootstrap_cursor must
    //    yield a cursor and the next changes() pass must be complete.
    if items.is_empty() {
        // Zero items on a member channel must be explainable. History read
        // denial (e.g. `missing_scope`) is recorded by the adapter as an
        // explicit membership gap — the gate stays honestly BLOCKED, never a
        // vacuous pass.
        let joined = format!("{:?}", boot_gaps);
        let blocked_on_history = member_channels
            .iter()
            .any(|ch| joined.contains(&format!("membership:{}", ch.id)));
        if blocked_on_history {
            panic!(
                "LIVE GATE BLOCKED ON HISTORY SCOPE: the app is a member of a channel but \
                 conversations.history is scope-denied, so no message history is observable \
                 (adapter correctly recorded an explicit gap, 0 items, no tombstones). \
                 Owner action: add history scopes to the app token (groups:history for private, \
                 channels:history for public channels) and reinstall, then re-run with \
                 KORESTRA_SLACK_BASELINE to cover edits/replies/revocation."
            );
        }
        panic!(
            "LIVE slack bootstrap observed 0 items with no explainable membership gap; \
             refusing to treat this as a completed observation"
        );
    }
    let cursor = connector
        .bootstrap_cursor(&items)
        .expect("bootstrap produced a cursor");
    let page = connector.changes(Some(&cursor)).await.expect("changes");
    println!(
        "LIVE slack incremental: items={} complete={} gaps={}",
        page.items.len(),
        page.complete,
        page.gaps.len()
    );
    assert!(page.complete, "incremental page must be complete");

    // 6) Cross-run edit/revoke detection (owner edits/deletes in the sandbox
    //    between runs; Korestra stays read-only). Baseline maps
    //    "<account>|<native_id>" -> native_version.
    let baseline_path = korestra_domain::environment::var("KORESTRA_SLACK_BASELINE")
        .ok()
        .filter(|s| !s.is_empty());
    if let Some(path) = baseline_path {
        // key -> (native_version, native_id)
        let current: BTreeMap<String, (String, String)> = items
            .iter()
            .map(|i| {
                (
                    format!("{}|{}", i.identity.account, i.identity.native_id),
                    (i.native_version.clone(), i.identity.native_id.clone()),
                )
            })
            .collect();
        if std::path::Path::new(&path).exists() {
            let known_raw = std::fs::read_to_string(&path).expect("read baseline file");
            let known: BTreeMap<String, String> =
                serde_json::from_str(&known_raw).expect("baseline JSON map");
            let mut edits = 0usize;
            let mut vanished: Vec<(String, String, String)> = Vec::new();
            for (key, prev_version) in &known {
                match current.get(key) {
                    Some((now, _)) if now != prev_version => {
                        edits += 1;
                        println!("LIVE slack edit detected: {key} native_version changed");
                        assert!(
                            !now.is_empty(),
                            "edits must be distinct revisions, not loss"
                        );
                    }
                    Some(_) => {}
                    None => {
                        let native_id = key
                            .split_once('|')
                            .map(|x| x.1)
                            .expect("key shape")
                            .to_string();
                        vanished.push((key.clone(), native_id, prev_version.clone()));
                    }
                }
            }
            let new_items = current.keys().filter(|k| !known.contains_key(*k)).count();
            println!(
                "LIVE slack baseline diff: edits={edits} vanished={} new={new_items}",
                vanished.len()
            );
            // Revoke/deletion honesty against the LIVE source: a stamp that no
            // longer appears must be an explicit gap, never a tombstone.
            if !vanished.is_empty() {
                let stamps: Vec<ProviderItemStamp> = vanished
                    .iter()
                    .map(|(key, native_id, native_version)| {
                        let account = key.split('|').next().unwrap_or("slack:workspace");
                        ProviderItemStamp {
                            identity: ProviderIdentity::new(
                                TenantId::new(),
                                "slack",
                                account,
                                native_id,
                            ),
                            native_version: native_version.clone(),
                        }
                    })
                    .collect();
                let report = connector.reconcile(&stamps).await.expect("reconcile");
                assert!(
                    report.items_deleted.is_empty(),
                    "live polling must never assert provider tombstones"
                );
                let joined = format!("{:?}", report.gaps);
                assert!(
                    joined.contains("no longer present"),
                    "vanished messages must be explicit gaps, got {joined}"
                );
                println!(
                    "LIVE slack revoke/deletion honesty: items_deleted=0, explicit gaps recorded"
                );
            }
            // Refresh baseline for the next run.
            let map: BTreeMap<String, String> = current
                .iter()
                .map(|(k, (v, _))| (k.clone(), v.clone()))
                .collect();
            std::fs::write(&path, serde_json::to_string_pretty(&map).unwrap())
                .expect("rewrite baseline");
        } else {
            let map: BTreeMap<String, String> = current
                .iter()
                .map(|(k, (v, _))| (k.clone(), v.clone()))
                .collect();
            std::fs::write(&path, serde_json::to_string_pretty(&map).unwrap())
                .expect("write baseline");
            println!(
                "LIVE slack baseline written to {path} ({} items); edit or delete a sandbox message, then re-run to verify revision/gap honesty",
                map.len()
            );
        }
    }
}

fn team_id_of(body: &serde_json::Value, key: &str) -> Option<String> {
    body.get(key).and_then(|v| v.as_str()).map(String::from)
}
