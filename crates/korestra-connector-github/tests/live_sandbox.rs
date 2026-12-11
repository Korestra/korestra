// SPDX-License-Identifier: Apache-2.0
//! Live sandbox validation against a real public GitHub repository.
//!
//! Opt-in only: without `KORESTRA_GITHUB_LIVE=1` the test returns immediately, so CI
//! and offline runs stay deterministic. With it, the test performs read-only
//! calls against the chosen sandbox (default `rust-lang/rustlings`) using
//! `GITHUB_TOKEN` from the environment. The token is never printed.
//!
//! Run:
//!   KORESTRA_GITHUB_LIVE=1 GITHUB_TOKEN=… cargo test -p korestra-connector-github \
//!     --test live_sandbox -- --nocapture

use korestra_connector_github::{
    build_repo_map, cite_lines, classify_path, compare_commits, github_transport, list_issues,
    resolve_commit, CompareStatus, GithubClient, GithubConnector, GithubConnectorConfig, RepoRef,
};
use korestra_connectors::SourceConnector;
use korestra_domain::TenantId;

fn sandbox_repo() -> RepoRef {
    let full = korestra_domain::environment::var("KORESTRA_GITHUB_SANDBOX")
        .unwrap_or_else(|_| "rust-lang/rustlings".into());
    let (owner, name) = full.split_once('/').expect("owner/name");
    RepoRef::new(owner, name)
}

fn live_enabled() -> Option<String> {
    if korestra_domain::environment::var("KORESTRA_GITHUB_LIVE").as_deref() != Ok("1") {
        eprintln!("live sandbox skipped (set KORESTRA_GITHUB_LIVE=1 to enable)");
        return None;
    }
    match korestra_domain::environment::var("GITHUB_TOKEN") {
        Ok(t) if !t.trim().is_empty() => Some(t),
        _ => {
            eprintln!("live sandbox skipped: GITHUB_TOKEN not set");
            None
        }
    }
}

#[tokio::test]
async fn live_repo_map_citation_and_incremental_are_consistent() {
    let Some(token) = live_enabled() else {
        return;
    };
    let repo = sandbox_repo();
    let transport = github_transport(Some(token)).expect("transport");
    let client = GithubClient::new(transport);

    // 1. Repo map pinned to the default-branch commit.
    let snapshot = build_repo_map(&client, &repo, None)
        .await
        .expect("repo map");
    println!(
        "LIVE repo={} default_branch={} commit={} entries={} excluded={} truncated={} committed_at={:?}",
        snapshot.repo,
        snapshot.default_branch,
        snapshot.commit_sha,
        snapshot.entries.len(),
        snapshot.excluded.len(),
        snapshot.truncated,
        snapshot.committed_at
    );
    assert_eq!(snapshot.repo, repo.full_name());
    assert!(!snapshot.commit_sha.is_empty());
    assert!(!snapshot.entries.is_empty());

    // Policy exclusions observed on a real tree.
    let secret_excluded = snapshot
        .excluded
        .iter()
        .filter(|e| e.reason == korestra_connector_github::ExcludedReason::Secret)
        .count();
    let binary_excluded = snapshot
        .excluded
        .iter()
        .filter(|e| e.reason == korestra_connector_github::ExcludedReason::Binary)
        .count();
    println!("LIVE excluded: secret={secret_excluded} binary={binary_excluded}");

    // 2. Citation pinned to the commit, on a real text file.
    let target = snapshot
        .entries
        .iter()
        .find(|e| e.path.ends_with(".md") || e.path.ends_with(".rs"))
        .expect("a text file in the tree");
    let citation = cite_lines(&client, &repo, &target.path, &snapshot.commit_sha, 1, 3)
        .await
        .expect("citation");
    println!(
        "LIVE citation path={} commit={} blob={} sha256={} lines={}",
        citation.path,
        citation.commit_sha,
        citation.blob_sha,
        citation.content_sha256,
        citation.lines.len()
    );
    assert_eq!(citation.commit_sha, snapshot.commit_sha);
    assert_eq!(citation.content_sha256.len(), 64);
    let obs = citation.as_observation();
    assert_eq!(obs["kind"], "code_observation");
    assert!(obs["note"]
        .as_str()
        .unwrap()
        .contains("not a claim of deployment"));

    // 3. Incremental: head compared with itself is "identical" (no phantom change).
    let (head, _) = resolve_commit(&client, &repo, &snapshot.default_branch)
        .await
        .expect("resolve head");
    assert_eq!(head, snapshot.commit_sha, "snapshot should be at head");
    let cmp = compare_commits(&client, &repo, &head, &head)
        .await
        .expect("compare");
    assert_eq!(cmp.status, CompareStatus::Identical);
    assert!(cmp.files.is_empty());
    println!(
        "LIVE incremental: status={:?} files={}",
        cmp.status,
        cmp.files.len()
    );

    // 4. Bounded issues/PRs.
    let issues = list_issues(&client, &repo, "all", 1, 5)
        .await
        .expect("issues");
    let prs = issues.iter().filter(|i| i.is_pull_request).count();
    println!(
        "LIVE issues page1 (limit 5): total={} pull_requests={}",
        issues.len(),
        prs
    );
    assert!(issues.len() <= 5);

    // 5. Adapter contract over the real repo (bootstrap produces items + gaps).
    let t2 = github_transport(korestra_domain::environment::var("GITHUB_TOKEN").ok())
        .expect("transport");
    let mut config = GithubConnectorConfig::new(vec![repo.clone()]);
    config.issues_per_repo = 5;
    let connector = GithubConnector::new(GithubClient::new(t2), TenantId::new(), config);
    let (items, gaps) = connector.bootstrap().await.expect("bootstrap");
    println!(
        "LIVE adapter bootstrap: items={} gaps={} capabilities={:?}",
        items.len(),
        gaps.len(),
        connector.capabilities().provider
    );
    assert!(!items.is_empty());
    assert!(connector.capabilities().validate().is_ok());

    // Policy is applied to real paths.
    assert!(classify_path("Cargo.lock", 10).is_some());
}
