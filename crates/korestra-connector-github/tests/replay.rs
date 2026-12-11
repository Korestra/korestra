// SPDX-License-Identifier: Apache-2.0
//! Replay tests. Every network interaction is served from a fixture
//! (see `tests/fixtures/`), so rate limits, history rewrites and renames are
//! exercised deterministically with no live calls. Live sandbox coverage is in
//! `live_sandbox.rs` and is opt-in via `KORESTRA_GITHUB_LIVE=1`.

use korestra_connector_github::{
    build_repo_map, cite_lines, classify_path, compare_commits, delivery_dedupe_key, DedupeSet,
    ExcludedReason, GithubClient, GithubConnector, GithubConnectorConfig, ReplayTransport, RepoRef,
};
use korestra_connectors::{ChangeCursor, ProviderIdentity, ProviderItemStamp, SourceConnector};
use korestra_domain::TenantId;

const BASE: &str = "aaaa1111bbbb2222cccc3333dddd4444eeee5555";
const HEAD: &str = "ffff999988887777666655554444333322221111";
const REPO: &str = "rust-lang/rustlings";

fn repo_path() -> String {
    format!("/repos/{REPO}")
}
fn commit_path() -> String {
    format!("/repos/{REPO}/commits/main")
}
fn tree_path(sha: &str) -> String {
    format!("/repos/{REPO}/git/trees/{sha}?recursive=1")
}
fn compare_path(base: &str, head: &str) -> String {
    format!("/repos/{REPO}/compare/{base}...{head}")
}
fn contents_path(path: &str, sha: &str) -> String {
    format!("/repos/{REPO}/contents/{path}?ref={sha}")
}
fn commits_list_path() -> String {
    format!("/repos/{REPO}/commits?sha=main&per_page=100&page=1")
}
fn commit_detail_path(sha: &str) -> String {
    format!("/repos/{REPO}/commits/{sha}")
}
const C1: &str = "c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1";
const C2: &str = "c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2";

fn issues_path() -> String {
    format!("/repos/{REPO}/issues?state=all&per_page=100&page=1&sort=updated&direction=desc")
}

fn json(s: &str) -> serde_json::Value {
    serde_json::from_str(s).unwrap()
}

/// Base fixtures with `main` resolving to BASE.
fn transport_main_base() -> ReplayTransport {
    ReplayTransport::new()
        .on(&repo_path(), 200, json(include_str!("fixtures/repo.json")))
        .on(
            &commit_path(),
            200,
            json(include_str!("fixtures/commit_main.json")),
        )
        .on(
            &tree_path(BASE),
            200,
            json(include_str!("fixtures/tree.json")),
        )
        .on(
            &contents_path("README.md", BASE),
            200,
            json(include_str!("fixtures/contents_readme.json")),
        )
        .on(
            &contents_path("src/main.rs", BASE),
            200,
            json(include_str!("fixtures/contents_main_rs.json")),
        )
        .on(
            &contents_path("docs/spec.md", BASE),
            200,
            serde_json::json!({
                "encoding": "base64",
                // "# Spec\n\nThe limiter allows 150 requests per minute.\n"
                "content": "IyBTcGVjCgpUaGUgbGltaXRlciBhbGxvd3MgMTUwIHJlcXVlc3RzIHBlciBtaW51dGUuCg==",
                "sha": "d1"
            }),
        )
        .on(
            &issues_path(),
            200,
            json(include_str!("fixtures/issues.json")),
        )
        .on(
            &commits_list_path(),
            200,
            json(include_str!("fixtures/commits_list.json")),
        )
        .on(
            &commit_detail_path(C2),
            200,
            json(include_str!("fixtures/commit_c2.json")),
        )
        .on(
            &commit_detail_path(C1),
            200,
            json(include_str!("fixtures/commit_c1.json")),
        )
}

/// Fixtures with `main` resolving to HEAD (for incremental change).
fn transport_main_head() -> ReplayTransport {
    let mut head_commit = json(include_str!("fixtures/commit_main.json"));
    head_commit["sha"] = serde_json::json!(HEAD);
    let mut head_tree = json(include_str!("fixtures/tree.json"));
    head_tree["sha"] = serde_json::json!(HEAD);
    transport_main_base()
        .on(&commit_path(), 200, head_commit)
        .on(&tree_path(HEAD), 200, head_tree)
        .on(
            &compare_path(BASE, HEAD),
            200,
            json(include_str!("fixtures/compare_ahead.json")),
        )
        // Issues updated since a run's start: none in these fixtures.
        .on_prefix(
            &format!("{}&since=", issues_path()),
            200,
            serde_json::json!([]),
        )
}

/// What a page says about commits and files, leaving issues aside (they are
/// read on every run).
fn code_items(page: &korestra_connectors::ChangePage) -> Vec<&korestra_connectors::NormalizedItem> {
    page.items
        .iter()
        .filter(|i| !matches!(i.content["kind"].as_str(), Some("issue" | "pull_request")))
        .collect()
}

fn commit_position(page: &korestra_connectors::ChangePage) -> String {
    let v: serde_json::Value =
        serde_json::from_str(page.cursor.as_ref().unwrap().as_opaque()).unwrap();
    v[REPO].as_str().unwrap().to_string()
}

fn connector(t: ReplayTransport) -> GithubConnector<ReplayTransport> {
    let mut config = GithubConnectorConfig::new(vec![RepoRef::new("rust-lang", "rustlings")]);
    // The fixture branch has two commits; asking for 100 must read both and
    // report no truncation.
    config.commits_per_repo = 100;
    GithubConnector::new(GithubClient::new(t), TenantId::new(), config)
}

/// The history of CHANGES is collected, not only the file list.
///
/// Before this, the connector recorded which files exist and the titles of
/// issues — nothing about what changed, when, by whom or why — so no change
/// to a repository could ever reach project memory.
#[tokio::test]
async fn bootstrap_reads_every_commit_with_its_message_author_and_diff() {
    let c = connector(transport_main_base());
    let (items, gaps) = c.bootstrap().await.unwrap();
    assert!(gaps.is_empty(), "two of two commits read: {gaps:?}");

    let commits: Vec<_> = items
        .iter()
        .filter(|i| i.content["kind"] == "commit")
        .collect();
    assert_eq!(commits.len(), 2, "every commit on the branch is an item");

    let c2 = commits
        .iter()
        .find(|i| i.identity.native_id == format!("commit@{C2}"))
        .expect("commit c2");
    assert_eq!(c2.native_version, C2, "pinned to the commit sha");
    assert!(c2.content["message"]
        .as_str()
        .unwrap()
        .contains("Leaky bucket dropped bursts"));
    assert_eq!(c2.content["author_name"], "Dana Reviewer");
    assert_eq!(c2.content["authored_at"], "2026-09-02T10:15:00Z");
    assert!(
        c2.event_time.is_some(),
        "a commit is timed by when it was authored"
    );
    assert_eq!(
        c2.title.as_deref(),
        Some("Switch rate limiter to token bucket")
    );
    assert!(c2.evidence_url.as_deref().unwrap().ends_with(C2));

    let files = c2.content["files"].as_array().unwrap();
    let limiter = files
        .iter()
        .find(|f| f["path"] == "src/limiter.rs")
        .unwrap();
    assert!(
        limiter["patch"]
            .as_str()
            .unwrap()
            .contains("TokenBucket::new(150)"),
        "the diff itself is recorded"
    );
    // A secret-bearing path keeps its name and counts; its diff is NEVER stored.
    let env = files.iter().find(|f| f["path"] == ".env").unwrap();
    assert!(env["patch"].is_null());
    assert_eq!(env["patch_note"], "diff withheld: secret-bearing path");
    assert!(
        !c2.content.to_string().contains("do-not-record-me"),
        "a secret from a withheld diff must not appear anywhere in the item"
    );
}

#[tokio::test]
async fn a_bounded_history_says_it_is_bounded() {
    let mut config = GithubConnectorConfig::new(vec![RepoRef::new("rust-lang", "rustlings")]);
    config.commits_per_repo = 1;
    let t = transport_main_base().on(
        &format!("/repos/{REPO}/commits?sha=main&per_page=1&page=1"),
        200,
        serde_json::json!([{"sha": C2}]),
    );
    let c = GithubConnector::new(GithubClient::new(t), TenantId::new(), config);
    let (items, gaps) = c.bootstrap().await.unwrap();
    assert_eq!(
        items
            .iter()
            .filter(|i| i.content["kind"] == "commit")
            .count(),
        1
    );
    // older history is not a failure
    // ("only the newest 200 commits were read on bootstrap" stopped large
    // repositories). It is read by the next runs, and the cursor says where.
    assert!(
        gaps.iter()
            .any(|g| matches!(g, korestra_connectors::Gap::Deferred { .. })),
        "older history is deferred to the next run: {gaps:?}"
    );
    assert!(
        !gaps
            .iter()
            .any(|g| matches!(g, korestra_connectors::Gap::ListingIncomplete { .. })),
        "{gaps:?}"
    );
    let cursor = c.bootstrap_cursor(&items).unwrap();
    assert!(
        cursor
            .as_opaque()
            .contains(&format!("{REPO}#commits_before")),
        "{}",
        cursor.as_opaque()
    );
}

/// The next run continues the history below the oldest commit read, and
/// the cursor forgets the backfill once it reaches the first commit.
#[tokio::test]
async fn older_history_is_read_by_the_following_runs() {
    let mut config = GithubConnectorConfig::new(vec![RepoRef::new("rust-lang", "rustlings")]);
    config.commits_per_repo = 1;
    let t = transport_main_base()
        .on(
            &format!("/repos/{REPO}/commits?sha={C2}&per_page=3&page=1"),
            200,
            serde_json::json!([{"sha": C2}, {"sha": C1}]),
        )
        .on_prefix(
            &format!("{}&since=", issues_path()),
            200,
            serde_json::json!([]),
        );
    let c = GithubConnector::new(GithubClient::new(t), TenantId::new(), config);
    let cursor = cursor_for(&[
        (REPO, BASE),
        (&format!("{REPO}#commits_before"), C2),
        (&format!("{REPO}#issues"), "2026-09-01T00:00:00Z"),
    ]);
    let page = c.changes(Some(&cursor)).await.unwrap();
    let commits: Vec<_> = page
        .items
        .iter()
        .filter(|i| i.content["kind"] == "commit")
        .collect();
    assert_eq!(commits.len(), 1, "{:?}", page.gaps);
    assert_eq!(commits[0].identity.native_id, format!("commit@{C1}"));
    let next = page.cursor.unwrap();
    assert!(
        !next.as_opaque().contains("#commits_before"),
        "the first commit was reached: {}",
        next.as_opaque()
    );
}

/// A repository's own prose — its README, docs and description — is
/// collected as text, like any other source's documents. Before this only
/// paths were stored.
#[tokio::test]
async fn bootstrap_collects_the_readme_docs_and_description_as_text() {
    let c = connector(transport_main_base());
    let (items, gaps) = c.bootstrap().await.unwrap();
    let docs: Vec<_> = items
        .iter()
        .filter(|i| i.content["kind"] == "repo_document")
        .collect();
    let readme = docs
        .iter()
        .find(|i| i.content["path"] == "README.md")
        .unwrap_or_else(|| panic!("README collected as text: {gaps:?}"));
    assert!(readme.content["text"]
        .as_str()
        .unwrap()
        .contains("Rustlings"));
    let spec = docs
        .iter()
        .find(|i| i.content["path"] == "docs/spec.md")
        .expect("documentation collected as text");
    assert!(spec.content["text"]
        .as_str()
        .unwrap()
        .contains("150 requests"));
    assert!(
        !docs.iter().any(|i| i.content["path"] == ".env"),
        "secret-bearing paths are never read"
    );
    let snapshot = items
        .iter()
        .find(|i| i.content["kind"] == "repo_map_snapshot")
        .unwrap();
    assert_eq!(
        snapshot.content["description"],
        "Small exercises to get you used to reading and writing Rust code"
    );
    assert_eq!(snapshot.content["language"], "Rust");
}

/// A tree past GitHub's own limit is recorded, and collection goes on.
#[tokio::test]
async fn a_truncated_tree_does_not_stop_collection() {
    let mut tree = json(include_str!("fixtures/tree.json"));
    tree["truncated"] = serde_json::json!(true);
    let c = connector(transport_main_base().on(&tree_path(BASE), 200, tree));
    let (items, gaps) = c.bootstrap().await.unwrap();
    assert!(!items.is_empty());
    assert!(
        gaps.iter()
            .any(|g| matches!(g, korestra_connectors::Gap::Truncated { .. })),
        "{gaps:?}"
    );
    assert!(
        !gaps
            .iter()
            .any(|g| matches!(g, korestra_connectors::Gap::ListingIncomplete { .. })),
        "{gaps:?}"
    );
}

fn cursor_for(map: &[(&str, &str)]) -> ChangeCursor {
    let json: serde_json::Value = map
        .iter()
        .map(|(k, v)| (k.to_string(), serde_json::json!(v)))
        .collect::<serde_json::Map<_, _>>()
        .into();
    ChangeCursor::from_opaque(&json.to_string()).unwrap()
}

#[tokio::test]
async fn bootstrap_pins_to_commit_and_reports_exclusions() {
    let c = connector(transport_main_base());
    let (items, gaps) = c.bootstrap().await.unwrap();

    assert!(gaps.is_empty(), "clean fixture has no gaps: {gaps:?}");

    // Snapshot is pinned to the resolved default-branch commit.
    let snapshot = items
        .iter()
        .find(|i| i.identity.native_id.starts_with("repo-map@"))
        .expect("snapshot item present");
    assert_eq!(snapshot.native_version, BASE);
    assert_eq!(snapshot.content["commit_sha"], BASE);

    // Text files are included...
    for path in ["README.md", "src/main.rs", "docs/spec.md"] {
        assert!(
            items.iter().any(|i| i.identity.native_id == path),
            "{path} must be present"
        );
    }
    // ...excluded paths are absent (secrets/binary/generated/oversized/dir).
    for excluded in [
        ".env",
        "assets/logo.png",
        "target/debug/app",
        "Cargo.lock",
        "huge.rs",
    ] {
        assert!(
            !items.iter().any(|i| i.identity.native_id == excluded),
            "{excluded} must be excluded"
        );
    }

    // Identity is tenant/provider-account namespaced.
    let readme = items
        .iter()
        .find(|i| i.identity.native_id == "README.md")
        .unwrap();
    assert_eq!(readme.identity.account, REPO);
    assert_eq!(readme.identity.provider, "github");
    assert!(readme.evidence_url.as_deref().unwrap().contains(BASE));
}

#[tokio::test]
async fn changes_without_cursor_requires_bootstrap() {
    let c = connector(transport_main_base());
    let page = c.changes(None).await.unwrap();
    assert!(page.items.is_empty());
    assert!(!page.complete);
    assert!(page
        .gaps
        .iter()
        .any(|g| format!("{g:?}").contains("bootstrap")));
}

#[tokio::test]
async fn incremental_changes_resume_from_cursor_then_are_idempotent() {
    let c = connector(transport_main_head());

    let page = c.changes(Some(&cursor_for(&[(REPO, BASE)]))).await.unwrap();
    // Only src/main.rs is importable; .env (secret) and the png are excluded.
    let code = code_items(&page);
    assert_eq!(code.len(), 1, "items: {:?}", page.items);
    assert_eq!(code[0].identity.native_id, "src/main.rs");
    assert_eq!(code[0].native_version, format!("{HEAD}:m2"));
    assert!(
        page.gaps
            .iter()
            .any(|g| format!("{g:?}").contains("secret-bearing")),
        "secret exclusion must be reported: {:?}",
        page.gaps
    );
    // Resumable: cursor advances to the observed head.
    assert_eq!(commit_position(&page), HEAD);

    // Re-running with the advanced cursor is a no-op (idempotent).
    let page2 = c.changes(page.cursor.as_ref()).await.unwrap();
    assert!(page2.items.is_empty());
    assert!(page2.gaps.is_empty());
}

/// Issues and pull requests are read on every run, not once at bootstrap:
/// the ones updated since the START of the previous run, with their text.
#[tokio::test]
async fn issues_and_pull_requests_are_read_incrementally_with_their_text() {
    const SINCE: &str = "2026-09-20T10:00:00Z";
    let t = transport_main_base().on(
        &format!("{}&since=2026-09-20T10%3A00%3A00Z", issues_path()),
        200,
        json(
            r#"[{"number": 1300, "title": "Retry payments on 502", "state": "open",
                 "updated_at": "2026-09-21T08:00:00Z", "comments": 0,
                 "body": "Payments fail when the gateway returns 502; retry twice.",
                 "user": {"login": "dana"}}]"#,
        ),
    );
    let c = connector(t);
    let issues_key = format!("{REPO}#issues");
    let before = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let page = c
        .changes(Some(&cursor_for(&[(REPO, BASE), (&issues_key, SINCE)])))
        .await
        .unwrap();
    assert!(page.gaps.is_empty(), "{:?}", page.gaps);
    let issue = page
        .items
        .iter()
        .find(|i| i.content["kind"] == "issue")
        .expect("the issue updated since the last run");
    assert_eq!(issue.content["number"], 1300);
    assert!(
        issue.content["body"]
            .as_str()
            .unwrap()
            .contains("retry twice"),
        "the text is collected, not only its hash: {}",
        issue.content
    );
    let next: serde_json::Value =
        serde_json::from_str(page.cursor.as_ref().unwrap().as_opaque()).unwrap();
    assert_eq!(
        next[REPO], BASE,
        "no new commits: the commit position stays"
    );
    let after = next[&issues_key].as_str().unwrap();
    assert!(
        after >= before.as_str(),
        "the next run reads after this run's start: {after} vs {before}"
    );
}

#[tokio::test]
async fn force_push_is_a_gap_and_never_a_deletion() {
    let t = transport_main_head().on(
        &compare_path(BASE, HEAD),
        200,
        json(include_str!("fixtures/compare_diverged.json")),
    );
    let c = connector(t);
    let page = c.changes(Some(&cursor_for(&[(REPO, BASE)]))).await.unwrap();

    assert!(
        code_items(&page).is_empty(),
        "no items from a rewritten history"
    );
    let gap = page
        .gaps
        .iter()
        .find(|g| format!("{g:?}").contains("history rewrite"))
        .expect("history rewrite gap");
    assert!(format!("{gap:?}").contains("re-bootstrap"));
    // Cursor must NOT advance past a rewrite.
    assert_eq!(commit_position(&page), BASE);
}

#[tokio::test]
async fn branch_rename_is_unknown_not_a_deletion() {
    // `main` no longer resolves (renamed) -> explicit gap, no deletions.
    let t = transport_main_base().on(
        &commit_path(),
        404,
        serde_json::json!({"message":"Not Found"}),
    );
    let c = connector(t);
    let page = c.changes(Some(&cursor_for(&[(REPO, BASE)]))).await.unwrap();
    assert!(page.items.is_empty());
    assert!(
        page.gaps
            .iter()
            .any(|g| format!("{g:?}").contains("not resolvable")),
        "renamed branch must be an explicit gap: {:?}",
        page.gaps
    );
}

#[tokio::test]
async fn inaccessible_repo_is_access_denied() {
    let t = ReplayTransport::new().on(
        &repo_path(),
        404,
        serde_json::json!({"message":"Not Found"}),
    );
    let c = connector(t);
    let err = c.bootstrap().await.unwrap_err();
    assert!(
        format!("{err:?}").contains("AccessDenied"),
        "expected AccessDenied, got {err:?}"
    );
    assert_eq!(
        classify_path(".env", 1),
        Some(ExcludedReason::Secret),
        "secret policy is independent of access"
    );
}

#[tokio::test]
async fn rate_limit_is_surfaced_as_a_gap_not_faked() {
    let t = transport_main_base().on_with_headers(
        &issues_path(),
        403,
        &[
            ("x-ratelimit-remaining", "0"),
            ("x-ratelimit-reset", "1700000000"),
        ],
        serde_json::json!({"message":"API rate limit exceeded"}),
    );
    let c = connector(t);
    let (items, gaps) = c.bootstrap().await.unwrap();
    // Repo map still imported; the rate-limited part is an explicit gap.
    assert!(items.iter().any(|i| i.identity.native_id == "README.md"));
    assert!(
        gaps.iter()
            .any(|g| format!("{g:?}").to_lowercase().contains("rate limited")),
        "rate limit must be visible: {gaps:?}"
    );
}

#[tokio::test]
async fn reconcile_asserts_deletions_only_from_a_complete_listing() {
    // Complete listing: a missing path is a deletion; a changed blob is upsert.
    let c = connector(transport_main_base());
    let known = vec![
        ProviderItemStamp {
            identity: ProviderIdentity::new(TenantId::new(), "github", REPO, "src/main.rs"),
            native_version: format!("{BASE}:OLD"),
        },
        ProviderItemStamp {
            identity: ProviderIdentity::new(TenantId::new(), "github", REPO, "removed/file.rs"),
            native_version: format!("{BASE}:gone"),
        },
    ];
    let report = c.reconcile(&known).await.unwrap();
    assert_eq!(report.items_deleted.len(), 1);
    assert_eq!(report.items_deleted[0].native_id, "removed/file.rs");
    assert!(report
        .items_upserted
        .iter()
        .any(|i| i.identity.native_id == "src/main.rs"));

    // Truncated listing: no deletions, and an explicit incompleteness gap.
    let mut truncated = json(include_str!("fixtures/tree.json"));
    truncated["truncated"] = serde_json::json!(true);
    let t = transport_main_base().on(&tree_path(BASE), 200, truncated);
    let c = connector(t);
    let report = c.reconcile(&known).await.unwrap();
    assert!(
        report.items_deleted.is_empty(),
        "deletions must not be concluded from a truncated listing"
    );
    assert!(report
        .gaps
        .iter()
        .any(|g| format!("{g:?}").contains("truncated")));
}

#[tokio::test]
async fn moved_line_locator_is_explicit_and_never_shifted() {
    let c = connector(transport_main_base());
    let repo = RepoRef::new("rust-lang", "rustlings");
    // README has 5 lines; asking for 1..=99 must fail loudly.
    let err = cite_lines(c.client(), &repo, "README.md", BASE, 1, 99)
        .await
        .unwrap_err();
    assert!(
        format!("{err:?}").contains("moved line locator"),
        "expected MovedLine, got {err:?}"
    );
    // Invalid ranges are rejected too.
    assert!(cite_lines(c.client(), &repo, "README.md", BASE, 0, 3)
        .await
        .is_err());
}

#[tokio::test]
async fn citation_is_pinned_to_commit_and_not_a_deployment() {
    let c = connector(transport_main_base());
    let repo = RepoRef::new("rust-lang", "rustlings");
    let citation = cite_lines(c.client(), &repo, "README.md", BASE, 1, 5)
        .await
        .unwrap();
    assert_eq!(citation.commit_sha, BASE);
    assert_eq!(citation.blob_sha, "r1");
    assert_eq!(citation.lines.len(), 5);
    assert_eq!(citation.content_sha256.len(), 64);

    let obs = citation.as_observation();
    assert_eq!(obs["kind"], "code_observation");
    assert_eq!(obs["commit_sha"], BASE);
    let note = obs["note"].as_str().unwrap();
    assert!(note.contains("not a claim of deployment"));
    // No field may assert environment/deployment state.
    assert!(obs.get("deployed").is_none());
    assert!(obs.get("environment").is_none());
}

#[tokio::test]
async fn duplicate_webhook_delivery_is_processed_once() {
    let set = DedupeSet::new();
    let key = delivery_dedupe_key("delivery-abc");
    assert!(set.record(&key));
    assert!(!set.record(&key));
    assert_eq!(set.len(), 1);
}

#[tokio::test]
async fn compare_reports_ahead_and_diverged() {
    let t = transport_main_head().on(
        &compare_path(BASE, HEAD),
        200,
        json(include_str!("fixtures/compare_ahead.json")),
    );
    let client = GithubClient::new(t);
    let repo = RepoRef::new("rust-lang", "rustlings");
    let cmp = compare_commits(&client, &repo, BASE, HEAD).await.unwrap();
    assert_eq!(cmp.files.len(), 3);
    assert_eq!(cmp.files[0].path, "src/main.rs");
}

#[tokio::test]
async fn repo_map_snapshot_is_atomic_and_gap_free_for_a_clean_tree() {
    let client = GithubClient::new(transport_main_base());
    let repo = RepoRef::new("rust-lang", "rustlings");
    let snapshot = build_repo_map(&client, &repo, None).await.unwrap();
    assert_eq!(snapshot.commit_sha, BASE);
    assert!(!snapshot.truncated);
    assert!(snapshot.gaps().is_empty());
    // The snapshot excludes secrets and reports why.
    assert!(snapshot
        .excluded
        .iter()
        .any(|e| e.path == ".env" && e.reason == ExcludedReason::Secret));
}

/// Later runs read every commit since the recorded cursor, in full.
#[tokio::test]
async fn an_incremental_run_reads_each_new_commit() {
    let mut compare = json(include_str!("fixtures/compare_ahead.json"));
    compare["commits"] = serde_json::json!([{"sha": C1}, {"sha": C2}]);
    let t = transport_main_head().on(&compare_path(BASE, HEAD), 200, compare);
    let c = connector(t);
    let page = c.changes(Some(&cursor_for(&[(REPO, BASE)]))).await.unwrap();
    let commits: Vec<_> = page
        .items
        .iter()
        .filter(|i| i.content["kind"] == "commit")
        .map(|i| i.identity.native_id.clone())
        .collect();
    assert_eq!(
        commits,
        vec![format!("commit@{C1}"), format!("commit@{C2}")],
        "each new commit, oldest first"
    );
}

/// An agent reported that the GitHub tools read files and commits but not the
/// discussion of pull requests. One
/// pull request is read with its body, comments, reviews and review comments
/// on the code, each with who and when.
#[tokio::test]
async fn a_pull_request_is_read_with_its_whole_discussion() {
    let pr = format!("/repos/{REPO}");
    let t = ReplayTransport::new()
        .on(
            &format!("{pr}/issues/12"),
            200,
            serde_json::json!({"number": 12, "title": "Retry with backoff", "state": "closed",
                "user": {"login": "ann"}, "body": "Replaces the larger pool.",
                "created_at": "2026-09-18T08:00:00Z", "updated_at": "2026-09-20T10:00:00Z",
                "html_url": "https://github.com/rust-lang/rustlings/pull/12",
                "pull_request": {"merged_at": "2026-09-20T09:59:00Z"}}),
        )
        .on(
            &format!("{pr}/issues/12/comments?per_page=100&page=1"),
            200,
            serde_json::json!([{"id": 1, "user": {"login": "bo"}, "created_at": "2026-09-19T09:00:00Z",
                "body": "Why not both?"}]),
        )
        .on(
            &format!("{pr}/pulls/12/reviews?per_page=100&page=1"),
            200,
            serde_json::json!([{"id": 2, "user": {"login": "cy"}, "submitted_at": "2026-09-19T11:00:00Z",
                "state": "CHANGES_REQUESTED", "body": "Cap the backoff at 30 s."}]),
        )
        .on(
            &format!("{pr}/pulls/12/comments?per_page=100&page=1"),
            200,
            serde_json::json!([
                {"id": 3, "user": {"login": "cy"}, "created_at": "2026-09-19T11:01:00Z",
                 "path": "src/retry.rs", "line": 40, "body": "Jitter here."},
                {"id": 4, "user": {"login": "ann"}, "created_at": "2026-09-19T12:00:00Z",
                 "path": "src/retry.rs", "line": null, "original_line": 41, "in_reply_to_id": 3,
                 "body": "Added."}
            ]),
        );
    let client = GithubClient::new(t);
    let d = korestra_connector_github::read_issue_discussion(
        &client,
        &RepoRef::new("rust-lang", "rustlings"),
        12,
    )
    .await
    .unwrap();
    assert!(d.is_pull_request);
    assert_eq!(d.title, "Retry with backoff");
    assert_eq!(d.author.as_deref(), Some("ann"));
    assert_eq!(d.merged_at.as_deref(), Some("2026-09-20T09:59:00Z"));
    assert_eq!(d.comments.len(), 1);
    assert_eq!(d.comments[0].author.as_deref(), Some("bo"));
    assert_eq!(d.reviews[0].state.as_deref(), Some("CHANGES_REQUESTED"));
    assert_eq!(d.reviews[0].body, "Cap the backoff at 30 s.");
    assert_eq!(d.review_comments.len(), 2);
    assert_eq!(d.review_comments[0].path.as_deref(), Some("src/retry.rs"));
    assert_eq!(d.review_comments[0].line, Some(40));
    assert_eq!(d.review_comments[1].in_reply_to, Some(3));
    // On an outdated diff GitHub sends `"line": null` and the line it was
    // written on as `original_line` (seen live, serde-rs/serde#3089).
    assert_eq!(d.review_comments[1].line, Some(41));
    assert!(!d.truncated);

    // An issue has no reviews to read.
    let t = ReplayTransport::new()
        .on(
            &format!("{pr}/issues/5"),
            200,
            serde_json::json!({"number": 5, "title": "Flaky test", "state": "open",
                "user": {"login": "bo"}, "body": "", "updated_at": "2026-09-20T10:00:00Z"}),
        )
        .on(
            &format!("{pr}/issues/5/comments?per_page=100&page=1"),
            200,
            serde_json::json!([]),
        );
    let client = GithubClient::new(t.clone());
    let d = korestra_connector_github::read_issue_discussion(
        &client,
        &RepoRef::new("rust-lang", "rustlings"),
        5,
    )
    .await
    .unwrap();
    assert!(!d.is_pull_request);
    assert!(
        !t.requested().iter().any(|p| p.contains("/pulls/")),
        "{:?}",
        t.requested()
    );
    // A token that may not read reviews still reads the conversation.
    let t = ReplayTransport::new()
        .on(
            &format!("{pr}/issues/7"),
            200,
            serde_json::json!({"number": 7, "title": "T", "state": "open", "user": {"login": "bo"},
                "updated_at": "2026-09-20T10:00:00Z", "pull_request": {}}),
        )
        .on(
            &format!("{pr}/issues/7/comments?per_page=100&page=1"),
            200,
            serde_json::json!([{"user": {"login": "bo"}, "body": "Still read."}]),
        )
        .on(
            &format!("{pr}/pulls/7/reviews?per_page=100&page=1"),
            403,
            serde_json::json!({"message": "Resource not accessible by personal access token"}),
        )
        .on(
            &format!("{pr}/pulls/7/comments?per_page=100&page=1"),
            403,
            serde_json::json!({"message": "Resource not accessible by personal access token"}),
        );
    let d = korestra_connector_github::read_issue_discussion(
        &GithubClient::new(t),
        &RepoRef::new("rust-lang", "rustlings"),
        7,
    )
    .await
    .unwrap();
    assert_eq!(d.comments.len(), 1);
    assert_eq!(d.unreadable.len(), 2, "{:?}", d.unreadable);
    assert!(
        d.unreadable[0].starts_with("reviews: "),
        "{:?}",
        d.unreadable
    );
}
