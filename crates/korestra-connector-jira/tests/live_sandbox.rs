// SPDX-License-Identifier: Apache-2.0
//! Live sandbox validation against the real Jira Cloud site.
//! Opt-in: without `KORESTRA_JIRA_LIVE=1` the test returns immediately.
//!
//! Run:
//!   set -a; . ./.env; set +a
//!   KORESTRA_JIRA_LIVE=1 cargo test -p korestra-connector-jira --test live_sandbox -- --nocapture

use korestra_connector_jira::{jira_transport, JiraClient, JiraConnector, JiraConnectorConfig};
use korestra_connectors::SourceConnector;
use korestra_domain::TenantId;

fn live_env() -> Option<(String, String, String)> {
    if korestra_domain::environment::var("KORESTRA_JIRA_LIVE").as_deref() != Ok("1") {
        eprintln!("live jira sandbox skipped (set KORESTRA_JIRA_LIVE=1 to enable)");
        return None;
    }
    let site = korestra_domain::environment::var("ATLASSIAN_SITE").ok()?;
    let email = korestra_domain::environment::var("ATLASSIAN_EMAIL").ok()?;
    let token = korestra_domain::environment::var("ATLASSIAN_TOKEN").ok()?;
    Some((site, email, token))
}

#[tokio::test]
async fn live_jira_read_only_observation_is_deterministic() {
    let Some((site, email, token)) = live_env() else {
        return;
    };
    let project_key = korestra_domain::environment::var("KORESTRA_JIRA_PROJECT")
        .unwrap_or_else(|_| "PLAT".into());

    let transport = jira_transport(&site, &email, &token).expect("transport");
    let client = JiraClient::new(transport);

    // Project discovery.
    let connector = JiraConnector::new(
        JiraClient::new(jira_transport(&site, &email, &token).unwrap()),
        TenantId::new(),
        JiraConnectorConfig::new(vec![project_key.clone()]),
    );
    let projects = connector.list_projects().await.expect("list_projects");
    println!(
        "LIVE jira projects: {} -> {:?}",
        projects.len(),
        projects
            .iter()
            .map(|p| format!("{} ({})", p.key, p.name))
            .collect::<Vec<_>>()
    );
    assert!(!projects.is_empty());

    // Bounded issue search; a new project may legitimately have zero issues.
    let (issues, gaps) = connector
        .search_issues(&project_key, None, 10)
        .await
        .expect("search_issues");
    println!(
        "LIVE jira issues in {}: {} observations, {} gaps",
        project_key,
        issues.len(),
        gaps.len()
    );
    let _ = client;

    for issue in &issues {
        println!(
            "LIVE issue {} status={} type={:?} updated={} custom_fields={:?} comments={}/{} changelog={} complete={} uncertain={} native_version={}",
            issue.key,
            issue.status_name,
            issue.issue_type,
            issue.updated,
            issue.custom_fields,
            issue.comments.len(),
            issue.comment_total,
            issue.changelog.len(),
            issue.changelog_complete,
            issue.description_uncertain,
            issue.native_version,
        );
        // Deterministic observation invariants on real data.
        assert!(!issue.native_version.is_empty());
        assert!(
            issue.native_version.contains('#'),
            "native version = updated + hash"
        );
        assert_eq!(issue.content_hash.len(), 64);
        if !issue.changelog_complete {
            assert!(
                issue
                    .gaps
                    .iter()
                    .any(|g| format!("{g:?}").contains("changelog")),
                "incomplete changelog must be an explicit gap"
            );
        }
    }

    // Bootstrap through the contract.
    let (items, boot_gaps) = connector.bootstrap().await.expect("bootstrap");
    println!(
        "LIVE jira adapter bootstrap: items={} gaps={} provider={:?}",
        items.len(),
        boot_gaps.len(),
        connector.capabilities().provider
    );
    assert!(connector.capabilities().validate().is_ok());
}
