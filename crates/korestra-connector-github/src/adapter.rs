// SPDX-License-Identifier: Apache-2.0
//! GitHub adapter implementing the [`SourceConnector`] contract.
//!
//! Read-only. Every observation is pinned to a commit SHA; nothing here claims
//! deployment. Rewrites (force-push) and vanished refs (branch rename) are
//! surfaced as explicit gaps, never as deletions.

use std::collections::BTreeMap;

use async_trait::async_trait;
use chrono::Utc;
use korestra_connectors::capability::{CapabilityManifest, ConnectorFeatures, PaginationPolicy};
use korestra_connectors::{
    AclSnapshot, AclVisibility, ChangeCursor, ChangePage, ConnectorError, DiscoveredSource, Gap,
    NormalizedItem, ProviderIdentity, ProviderItemStamp, ReconcileReport, SourceConnector,
};
use korestra_domain::TenantId;

use crate::client::{GithubClient, HttpTransport};
use crate::repo::{
    build_repo_map, classify_path, compare_commits, document_item, document_rank, entry_to_item,
    fetch_file_text, fetch_repo, get_commit, list_commits, list_issues, list_issues_since,
    resolve_commit, select_documents, CommitObservation, CompareStatus, ExcludedReason,
    IssueObservation, RepoRef,
};

pub const PROVIDER: &str = "github";

#[derive(Debug, Clone)]
pub struct GithubConnectorConfig {
    /// Repositories selected for this source (bounded, explicit).
    pub repos: Vec<RepoRef>,
    /// Maximum issues/PRs observed per repo during bootstrap (0 disables).
    pub issues_per_repo: u64,
    /// Commits of history read on bootstrap, newest first (0 disables).
    /// Later runs read EVERY new commit since the recorded cursor.
    pub commits_per_repo: u64,
    /// Per-file diff bound, in characters.
    pub max_patch_chars: usize,
}

impl GithubConnectorConfig {
    pub fn new(repos: Vec<RepoRef>) -> Self {
        Self {
            repos,
            issues_per_repo: 100,
            commits_per_repo: 200,
            max_patch_chars: 4_000,
        }
    }
}

pub struct GithubConnector<T: HttpTransport> {
    client: GithubClient<T>,
    tenant_id: TenantId,
    config: GithubConnectorConfig,
    capabilities: CapabilityManifest,
    /// Where older history continues after the last `bootstrap`
    /// (`<repo>#commits_before`), handed to `bootstrap_cursor`.
    pending_cursor: std::sync::Mutex<BTreeMap<String, String>>,
}

impl<T: HttpTransport> GithubConnector<T> {
    pub fn new(
        client: GithubClient<T>,
        tenant_id: TenantId,
        config: GithubConnectorConfig,
    ) -> Self {
        Self {
            client,
            tenant_id,
            config,
            capabilities: CapabilityManifest {
                manifest_version: 1,
                provider: PROVIDER.into(),
                features: ConnectorFeatures {
                    revisions: true,
                    deltas: true,
                    deletes: true,
                    acls: true,
                },
                pagination: PaginationPolicy {
                    kind: "cursor".into(),
                    max_page_size: 100,
                },
                limitations: vec![
                    "read-only: no writes, comments or PR creation".into(),
                    "deletions are only asserted from a complete, non-truncated tree listing".into(),
                    "history rewrite (force-push) invalidates the change cursor and requires re-bootstrap".into(),
                    "binary, generated, secret-bearing and oversized files are excluded by policy".into(),
                    "issue/PR bodies are hashed; comment semantics are not yet interpreted".into(),
                    "history is read newest first in chunks; older commits arrive over the following runs".into(),
                    "documents (READMEs, docs/, ADRs, manifests) are read as text, at most 60 per repository".into(),
                ],
            },
            pending_cursor: std::sync::Mutex::new(BTreeMap::new()),
        }
    }

    /// The repository's READMEs, docs and manifests as text, in its owners'
    /// words. A document that cannot be read is
    /// recorded and skipped.
    async fn read_documents(
        &self,
        repo: &RepoRef,
        entries: &[&crate::repo::TreeEntry],
        commit_sha: &str,
        observed: chrono::DateTime<Utc>,
        items: &mut Vec<NormalizedItem>,
        gaps: &mut Vec<Gap>,
    ) {
        for entry in entries {
            match fetch_file_text(&self.client, repo, &entry.path, commit_sha).await {
                Ok((text, blob)) => items.push(document_item(
                    &repo.full_name(),
                    &entry.path,
                    if blob.is_empty() { &entry.sha } else { &blob },
                    commit_sha,
                    &text,
                    self.identity(repo, &format!("doc:{}", entry.path)),
                    observed,
                )),
                Err(e) => gaps.push(Gap::Truncated {
                    scope: format!("{}:{}", repo.full_name(), entry.path),
                    reason: format!("document not read: {e}"),
                }),
            }
        }
    }

    /// The next chunk of older history below `before` (exclusive). Returns
    /// where the following chunk starts, or `None` when the first commit was
    /// reached.
    async fn backfill_commits(
        &self,
        repo: &RepoRef,
        before: &str,
        observed: chrono::DateTime<Utc>,
        items: &mut Vec<NormalizedItem>,
        gaps: &mut Vec<Gap>,
    ) -> Result<Option<String>, ConnectorError> {
        let chunk = self.config.commits_per_repo.max(1);
        // `before` itself comes first; one more than a chunk says whether
        // anything is left after this one.
        let mut shas = list_commits(&self.client, repo, before, chunk + 2).await?;
        if shas.first().map(String::as_str) == Some(before) {
            shas.remove(0);
        }
        let more = shas.len() as u64 > chunk;
        shas.truncate(chunk as usize);
        self.read_commits(repo, &shas, observed, items, gaps).await;
        Ok(if more { shas.last().cloned() } else { None })
    }

    pub fn config(&self) -> &GithubConnectorConfig {
        &self.config
    }

    /// Access the underlying client (read-only calls; used by citation
    /// helpers and tests).
    pub fn client(&self) -> &GithubClient<T> {
        &self.client
    }

    fn identity(&self, repo: &RepoRef, native_id: &str) -> ProviderIdentity {
        ProviderIdentity::new(self.tenant_id, PROVIDER, &repo.full_name(), native_id)
    }

    /// A commit as a collected item: identity `commit@<sha>`, pinned to the
    /// sha, timed by when it was authored.
    fn commit_item(
        &self,
        repo: &RepoRef,
        c: &CommitObservation,
        observed: chrono::DateTime<Utc>,
    ) -> NormalizedItem {
        let content = serde_json::json!({
            "kind": "commit",
            "repo": c.repo,
            "sha": c.sha,
            "message": c.message,
            "author_name": c.author_name,
            "author_login": c.author_login,
            "authored_at": c.authored_at,
            "committed_at": c.committed_at,
            "parents": c.parents,
            "additions": c.additions,
            "deletions": c.deletions,
            "files": c.files,
            "files_truncated": c.files_truncated,
        });
        let event_time = c
            .authored_at
            .as_deref()
            .and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok())
            .map(|t| t.with_timezone(&Utc));
        let first_line = c.message.lines().next().unwrap_or("").to_string();
        NormalizedItem {
            identity: self.identity(repo, &format!("commit@{}", c.sha)),
            native_version: c.sha.clone(),
            content_hash: NormalizedItem::content_hash_of(&content),
            event_time,
            observed_time: observed,
            deleted: false,
            title: Some(first_line),
            acl: self.acl(),
            gaps: if c.files_truncated {
                vec![Gap::ListingIncomplete {
                    scope: format!("{}@{}", c.repo, c.sha),
                    reason: "commit touches more files than the API lists".into(),
                }]
            } else {
                vec![]
            },
            evidence_url: Some(format!("https://github.com/{}/commit/{}", c.repo, c.sha)),
            content,
        }
    }

    /// Read each listed commit in full. One failed commit is a gap, not a
    /// failed run: the others are still real observations.
    async fn read_commits(
        &self,
        repo: &RepoRef,
        shas: &[String],
        observed: chrono::DateTime<Utc>,
        items: &mut Vec<NormalizedItem>,
        gaps: &mut Vec<Gap>,
    ) {
        for sha in shas {
            match get_commit(&self.client, repo, sha, self.config.max_patch_chars).await {
                Ok(c) => items.push(self.commit_item(repo, &c, observed)),
                Err(e) => gaps.push(Gap::ListingIncomplete {
                    scope: format!("{}@{sha}", repo.full_name()),
                    reason: format!("commit could not be read: {e}"),
                }),
            }
        }
    }

    fn acl(&self) -> AclSnapshot {
        AclSnapshot {
            visibility: AclVisibility::Public,
            allowed: vec![],
            incomplete: false,
        }
    }

    /// One issue or pull request as an item: its title, state and body text.
    fn issue_item(
        &self,
        repo: &RepoRef,
        issue: &IssueObservation,
        observed: chrono::DateTime<Utc>,
    ) -> NormalizedItem {
        let content = serde_json::json!({
            "kind": if issue.is_pull_request { "pull_request" } else { "issue" },
            "repo": issue.repo,
            "number": issue.number,
            "title": issue.title,
            "state": issue.state,
            "updated_at": issue.updated_at,
            "comments": issue.comments,
            "body_sha256": issue.body_sha256,
            "body": issue.body,
            "author": issue.author,
        });
        NormalizedItem {
            identity: self.identity(
                repo,
                &format!(
                    "{}#{}",
                    if issue.is_pull_request { "pr" } else { "issue" },
                    issue.number
                ),
            ),
            native_version: format!("{}:{}", issue.updated_at, issue.body_sha256),
            content_hash: NormalizedItem::content_hash_of(&content),
            event_time: chrono::DateTime::parse_from_rfc3339(&issue.updated_at)
                .ok()
                .map(|t| t.with_timezone(&Utc)),
            observed_time: observed,
            deleted: false,
            title: Some(issue.title.clone()),
            acl: self.acl(),
            gaps: vec![],
            evidence_url: Some(format!(
                "https://github.com/{}/{}",
                issue.repo,
                if issue.is_pull_request {
                    format!("pull/{}", issue.number)
                } else {
                    format!("issues/{}", issue.number)
                }
            )),
            content,
        }
    }

    /// The cursor key holding when issues were last read for a repository.
    fn issues_key(repo: &RepoRef) -> String {
        format!("{}#issues", repo.full_name())
    }

    fn encode_cursor(&self, map: &BTreeMap<String, String>) -> Option<ChangeCursor> {
        let json = serde_json::to_string(map).ok()?;
        ChangeCursor::from_opaque(&json).ok()
    }

    fn decode_cursor(
        &self,
        cursor: Option<&ChangeCursor>,
    ) -> Result<BTreeMap<String, String>, ConnectorError> {
        match cursor {
            None => Ok(BTreeMap::new()),
            Some(c) => {
                serde_json::from_str(c.as_opaque()).map_err(|_| ConnectorError::InvalidCursor)
            }
        }
    }
}

#[async_trait]
impl<T: HttpTransport + 'static> SourceConnector for GithubConnector<T> {
    fn capabilities(&self) -> &CapabilityManifest {
        &self.capabilities
    }

    async fn discover(&self) -> Result<Vec<DiscoveredSource>, ConnectorError> {
        let mut out = Vec::new();
        for repo in &self.config.repos {
            let meta = fetch_repo(&self.client, repo).await?;
            out.push(DiscoveredSource {
                provider: PROVIDER.into(),
                account: meta.full_name,
                name: repo.name.clone(),
                // An archived repo is frozen: enumeration is not uncertain, but
                // no new revisions are expected. Truncation is reported later.
                enumeration_uncertain: meta.archived,
            });
        }
        Ok(out)
    }

    async fn bootstrap(&self) -> Result<(Vec<NormalizedItem>, Vec<Gap>), ConnectorError> {
        let observed = Utc::now();
        let mut items = Vec::new();
        let mut gaps = Vec::new();

        for repo in &self.config.repos {
            let snapshot = build_repo_map(&self.client, repo, None).await?;
            gaps.extend(snapshot.gaps());

            // The snapshot itself is an observation item pinned to the commit.
            let about = snapshot.about.as_ref();
            // The top of the layout, so "what is in this repository" has an
            // answer even before any document is read.
            let mut top: Vec<String> = snapshot
                .entries
                .iter()
                .map(|e| match e.path.split_once('/') {
                    Some((dir, _)) => format!("{dir}/"),
                    None => e.path.clone(),
                })
                .collect();
            top.sort();
            top.dedup();
            top.truncate(80);
            let snapshot_content = serde_json::json!({
                "kind": "repo_map_snapshot",
                "repo": snapshot.repo,
                "default_branch": snapshot.default_branch,
                "commit_sha": snapshot.commit_sha,
                "entry_count": snapshot.entries.len(),
                "excluded_count": snapshot.excluded.len(),
                "truncated": snapshot.truncated,
                "description": about.and_then(|a| a.description.clone()),
                "topics": about.map(|a| a.topics.clone()).unwrap_or_default(),
                "language": about.and_then(|a| a.language.clone()),
                "homepage": about.and_then(|a| a.homepage.clone()),
                "top_level": top,
            });
            items.push(NormalizedItem {
                identity: self.identity(repo, &format!("repo-map@{}", snapshot.commit_sha)),
                native_version: snapshot.native_version(),
                content_hash: NormalizedItem::content_hash_of(&snapshot_content),
                event_time: snapshot.committed_at,
                observed_time: observed,
                deleted: false,
                title: Some(format!("repo map {}", snapshot.repo)),
                acl: self.acl(),
                gaps: snapshot.gaps(),
                evidence_url: Some(format!(
                    "https://github.com/{}/tree/{}",
                    snapshot.repo, snapshot.commit_sha
                )),
                content: snapshot_content,
            });

            for entry in &snapshot.entries {
                items.push(entry_to_item(
                    &snapshot,
                    entry,
                    self.identity(repo, &entry.path),
                    observed,
                ));
            }
            let docs = select_documents(&snapshot.entries);
            self.read_documents(
                repo,
                &docs,
                &snapshot.commit_sha,
                observed,
                &mut items,
                &mut gaps,
            )
            .await;

            // The history of changes on the default branch, newest first.
            if self.config.commits_per_repo > 0 {
                match list_commits(
                    &self.client,
                    repo,
                    &snapshot.default_branch,
                    self.config.commits_per_repo,
                )
                .await
                {
                    Ok(shas) => {
                        if shas.len() as u64 >= self.config.commits_per_repo {
                            // Older history exists: the next runs read it,
                            // one chunk each, from below the oldest read.
                            if let (Some(oldest), Ok(mut pending)) =
                                (shas.last(), self.pending_cursor.lock())
                            {
                                pending.insert(
                                    format!("{}#commits_before", repo.full_name()),
                                    oldest.clone(),
                                );
                            }
                            gaps.push(Gap::Deferred {
                                scope: format!("{}:commits", repo.full_name()),
                                reason: format!(
                                    "read the newest {} commits; older history continues next run",
                                    self.config.commits_per_repo
                                ),
                            });
                        }
                        self.read_commits(repo, &shas, observed, &mut items, &mut gaps)
                            .await;
                    }
                    Err(e) => gaps.push(Gap::from(e)),
                }
            }

            // Bounded issue/PR observations.
            if self.config.issues_per_repo > 0 {
                match list_issues(&self.client, repo, "all", 1, self.config.issues_per_repo).await {
                    Ok(issues) => {
                        for issue in &issues {
                            items.push(self.issue_item(repo, issue, observed));
                        }
                    }
                    Err(e) => gaps.push(Gap::from(e)),
                }
            }
        }
        Ok((items, gaps))
    }

    /// Derive the native repo-head cursor from the bootstrap's repo-map
    /// snapshots (identity `repo-map@<sha>`, native_version = commit sha).
    /// Repos with no snapshot are omitted, so the next `changes` run reports
    /// an explicit `CursorUnavailable` gap for them rather than a fake delta.
    fn bootstrap_cursor(&self, items: &[NormalizedItem]) -> Option<ChangeCursor> {
        let mut map = self
            .pending_cursor
            .lock()
            .map(|p| p.clone())
            .unwrap_or_default();
        for item in items {
            if let Some(sha) = item.identity.native_id.strip_prefix("repo-map@") {
                map.insert(item.identity.account.clone(), sha.to_string());
                // Issues are read again from when this bootstrap started.
                map.insert(
                    format!("{}#issues", item.identity.account),
                    item.observed_time
                        .to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
                );
            }
        }
        self.encode_cursor(&map)
    }

    async fn changes(&self, cursor: Option<&ChangeCursor>) -> Result<ChangePage, ConnectorError> {
        let previous = self.decode_cursor(cursor)?;
        if cursor.is_none() {
            // No cursor is NOT "everything changed": require a bootstrap.
            return Ok(ChangePage {
                items: vec![],
                cursor: None,
                gaps: vec![Gap::CursorUnavailable {
                    scope: "github:changes".into(),
                    reason: "no change cursor recorded; run bootstrap before incremental import"
                        .into(),
                }],
                complete: false,
            });
        }
        let observed = Utc::now();
        let mut items = Vec::new();
        let mut gaps = Vec::new();
        let mut next = previous.clone();

        for repo in &self.config.repos {
            let key = repo.full_name();
            let Some(base_sha) = previous.get(&key) else {
                gaps.push(Gap::CursorUnavailable {
                    scope: key.clone(),
                    reason: "no recorded cursor for this repo".into(),
                });
                continue;
            };
            // Resolve the current default-branch head; a vanished branch is
            // uncertainty, not deletion.
            let meta = match fetch_repo(&self.client, repo).await {
                Ok(m) => m,
                Err(_) => {
                    gaps.push(Gap::ListingIncomplete {
                        scope: key.clone(),
                        reason: "repository no longer accessible".into(),
                    });
                    continue;
                }
            };
            let (head_sha, _) = match resolve_commit(&self.client, repo, &meta.default_branch).await
            {
                Ok(v) => v,
                Err(_) => {
                    gaps.push(Gap::ListingIncomplete {
                        scope: key.clone(),
                        reason: format!("default branch '{}' not resolvable", meta.default_branch),
                    });
                    continue;
                }
            };
            // Issues and pull requests updated since the last run started
            // (the newest page when this source has never recorded that).
            if self.config.issues_per_repo > 0 {
                let ikey = Self::issues_key(repo);
                let since = previous.get(&ikey).cloned();
                match list_issues_since(
                    &self.client,
                    repo,
                    "all",
                    1,
                    self.config.issues_per_repo,
                    since.as_deref(),
                )
                .await
                {
                    Ok(issues) => {
                        if since.is_none() && issues.len() as u64 >= self.config.issues_per_repo {
                            gaps.push(Gap::ListingIncomplete {
                                scope: format!("{key}:issues"),
                                reason: format!(
                                    "only the {} most recently updated issues and pull requests were read",
                                    self.config.issues_per_repo
                                ),
                            });
                        }
                        for issue in &issues {
                            items.push(self.issue_item(repo, issue, observed));
                        }
                        next.insert(
                            ikey,
                            observed.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
                        );
                    }
                    // Keep the old position: the same period is read next time.
                    Err(e) => gaps.push(Gap::from(e)),
                }
            }
            // Older history still being read, one chunk per run.
            let before_key = format!("{key}#commits_before");
            if let Some(before) = previous.get(&before_key) {
                match self
                    .backfill_commits(repo, before, observed, &mut items, &mut gaps)
                    .await
                {
                    Ok(Some(next_before)) => {
                        next.insert(before_key.clone(), next_before);
                    }
                    Ok(None) => {
                        next.remove(&before_key);
                    }
                    // Kept: the same chunk is tried again next run.
                    Err(e) => gaps.push(Gap::from(e)),
                }
                if next.contains_key(&before_key) {
                    gaps.push(Gap::Deferred {
                        scope: format!("{key}:commits"),
                        reason: format!(
                            "older history continues; {} commits per run",
                            self.config.commits_per_repo
                        ),
                    });
                }
            }
            if &head_sha == base_sha {
                continue; // no new commits
            }
            match compare_commits(&self.client, repo, base_sha, &head_sha).await {
                Ok(cmp) => match cmp.status {
                    CompareStatus::Diverged | CompareStatus::Behind => {
                        // History rewrite: the recorded base is no longer an
                        // ancestor. Never emit deletions from this.
                        gaps.push(Gap::CursorUnavailable {
                            scope: key.clone(),
                            reason: format!(
                                "history rewrite: {base_sha} is not an ancestor of {head_sha}; full re-bootstrap required"
                            ),
                        });
                        // Keep the old cursor so the rewrite stays visible.
                    }
                    CompareStatus::Identical => {}
                    CompareStatus::Ahead => {
                        // Every commit since the cursor, in full.
                        self.read_commits(repo, &cmp.commit_shas, observed, &mut items, &mut gaps)
                            .await;
                        for file in &cmp.files {
                            if let Some(reason) = classify_path(&file.path, 0) {
                                if matches!(reason, ExcludedReason::Secret) {
                                    // Exclusions are recorded, never silent.
                                    gaps.push(Gap::ListingIncomplete {
                                        scope: format!("{key}:{}", file.path),
                                        reason: "excluded as secret-bearing".into(),
                                    });
                                }
                                continue;
                            }
                            if document_rank(&file.path).is_some() && file.status != "removed" {
                                let entry = crate::repo::TreeEntry {
                                    path: file.path.clone(),
                                    sha: file.sha.clone(),
                                    size: 0,
                                    kind: crate::repo::TreeEntryKind::Blob,
                                };
                                self.read_documents(
                                    repo,
                                    &[&entry],
                                    &head_sha,
                                    observed,
                                    &mut items,
                                    &mut gaps,
                                )
                                .await;
                            }
                            let content = serde_json::json!({
                                "kind": "changed_file",
                                "repo": key,
                                "path": file.path,
                                "status": file.status,
                                "additions": file.additions,
                                "deletions": file.deletions,
                                "commit_sha": head_sha,
                            });
                            items.push(NormalizedItem {
                                identity: self.identity(repo, &file.path),
                                native_version: format!("{head_sha}:{}", file.sha),
                                content_hash: NormalizedItem::content_hash_of(&content),
                                event_time: None,
                                observed_time: observed,
                                deleted: false,
                                title: Some(file.path.clone()),
                                acl: self.acl(),
                                gaps: vec![],
                                evidence_url: Some(format!(
                                    "https://github.com/{key}/blob/{head_sha}/{}",
                                    file.path
                                )),
                                content,
                            });
                        }
                        next.insert(key, head_sha);
                    }
                },
                Err(e) => gaps.push(Gap::from(e)),
            }
        }

        let complete = !gaps.iter().any(|g| matches!(g, Gap::Deferred { .. }));
        Ok(ChangePage {
            items,
            cursor: self.encode_cursor(&next),
            gaps,
            complete,
        })
    }

    async fn reconcile(
        &self,
        known: &[ProviderItemStamp],
    ) -> Result<ReconcileReport, ConnectorError> {
        let mut report = ReconcileReport::default();
        for repo in &self.config.repos {
            let snapshot = build_repo_map(&self.client, repo, None).await?;
            let repo_name = repo.full_name();
            let current: BTreeMap<&str, &str> = snapshot
                .entries
                .iter()
                .map(|e| (e.path.as_str(), e.sha.as_str()))
                .collect();
            let complete = !snapshot.truncated;
            if !complete {
                report.gaps.push(Gap::ListingIncomplete {
                    scope: format!("reconcile:{repo_name}"),
                    reason: "tree listing truncated; deletions not asserted".into(),
                });
            }
            for stamp in known {
                if stamp.identity.provider != PROVIDER || stamp.identity.account != repo_name {
                    continue;
                }
                // Only path-shaped native ids are repo-map entries.
                if stamp.identity.native_id.starts_with("issue#")
                    || stamp.identity.native_id.starts_with("pr#")
                    || stamp.identity.native_id.starts_with("repo-map@")
                    || stamp.identity.native_id.starts_with("commit@")
                {
                    continue;
                }
                match current.get(stamp.identity.native_id.as_str()) {
                    Some(blob) => {
                        let expected = format!("{}:{}", snapshot.commit_sha, blob);
                        if stamp.native_version != expected {
                            if let Some(entry) = snapshot
                                .entries
                                .iter()
                                .find(|e| e.path == stamp.identity.native_id)
                            {
                                report.items_upserted.push(entry_to_item(
                                    &snapshot,
                                    entry,
                                    stamp.identity.clone(),
                                    Utc::now(),
                                ));
                            }
                        }
                    }
                    None => {
                        // A path absent from a COMPLETE listing is a deletion.
                        // From an incomplete listing it is uncertainty only.
                        if complete && self.capabilities.features.deletes {
                            report.items_deleted.push(stamp.identity.clone());
                        }
                    }
                }
            }
            report.gaps.extend(snapshot.gaps());
        }
        Ok(report)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::ReplayTransport;

    #[test]
    fn capability_manifest_declares_a_limitation_for_every_gap() {
        let connector = GithubConnector::new(
            GithubClient::new(ReplayTransport::new()),
            TenantId::new(),
            GithubConnectorConfig::new(vec![RepoRef::new("rust-lang", "rustlings")]),
        );
        let caps = connector.capabilities();
        caps.validate().expect("manifest validates");
        assert_eq!(caps.provider, "github");
        assert!(caps.features.revisions);
        assert!(caps.limitations.iter().any(|l| l.contains("read-only")));
    }
}
