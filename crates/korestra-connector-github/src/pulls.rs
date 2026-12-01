// SPDX-License-Identifier: Apache-2.0
//! Everything about a pull request, a commit range and CI on a commit.
//!
//! GET only. A file whose path is secret-bearing never has its diff read out
//! (path and counts are kept); a long diff is cut and says so.

use korestra_connectors::ConnectorError;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::client::{encode_path_segment, GithubClient, HttpTransport};
use crate::repo::{CommitFile, IssueDiscussion, RepoRef};

/// A diff longer than this, per file, is cut (and says so).
pub const MAX_PATCH_CHARS: usize = 60_000;
/// Pages of 100 changed files read for a pull request (GitHub lists at most
/// 3 000).
pub const PULL_FILE_PAGES: u64 = 10;
/// Pages of 100 commits read for a pull request (GitHub lists at most 250).
pub const PULL_COMMIT_PAGES: u64 = 3;

/// One commit in a pull request or a comparison.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RangeCommit {
    pub sha: String,
    pub author: Option<String>,
    pub date: Option<String>,
    pub message: String,
}

/// A check run or a commit status on a commit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckRun {
    pub name: String,
    /// `queued` | `in_progress` | `completed` (check runs); a status's state.
    pub status: String,
    /// `success` | `failure` | `neutral` | `cancelled` | `skipped` |
    /// `timed_out` | `action_required`, when completed.
    pub conclusion: Option<String>,
    pub details: Option<String>,
    pub url: Option<String>,
}

/// A pull request, read whole.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PullRequestRead {
    /// Title, state, body, author, dates, and the whole discussion.
    pub discussion: IssueDiscussion,
    pub draft: bool,
    pub merged: bool,
    pub merged_by: Option<String>,
    pub closed_at: Option<String>,
    pub mergeable_state: Option<String>,
    pub base_ref: String,
    pub base_sha: String,
    pub head_ref: String,
    pub head_sha: String,
    /// `owner/name` of the head when it is a fork.
    pub head_repo: Option<String>,
    pub labels: Vec<String>,
    pub assignees: Vec<String>,
    pub requested_reviewers: Vec<String>,
    pub milestone: Option<String>,
    pub commit_count: u64,
    pub additions: u64,
    pub deletions: u64,
    pub changed_files: u64,
    pub commits: Vec<RangeCommit>,
    pub files: Vec<CommitFile>,
    /// More files or commits than were read.
    pub files_truncated: bool,
    pub commits_truncated: bool,
    pub checks: Vec<CheckRun>,
    /// Parts this token may not read (`checks: …`).
    pub unreadable: Vec<String>,
}

/// `base...head`, read whole.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Comparison {
    pub repo: String,
    pub base: String,
    pub head: String,
    /// `ahead` | `behind` | `identical` | `diverged`
    pub status: String,
    pub ahead_by: u64,
    pub behind_by: u64,
    pub total_commits: u64,
    pub commits: Vec<RangeCommit>,
    pub files: Vec<CommitFile>,
    pub files_truncated: bool,
    pub url: Option<String>,
}

/// Read one pull request: its head, the discussion, every commit, every
/// changed file with its diff, and the checks on its head commit.
pub async fn read_pull_request<T: HttpTransport>(
    client: &GithubClient<T>,
    repo: &RepoRef,
    number: u64,
    max_patch_chars: usize,
) -> Result<PullRequestRead, ConnectorError> {
    let base = format!("{}/pulls/{number}", api_path(repo));
    let head = client
        .get(&base)
        .await
        .map_err(|e| crate::repo::map_error("read_pull_request", e))?;
    let discussion = crate::repo::read_issue_discussion(client, repo, number).await?;
    let mut unreadable = discussion.unreadable.clone();
    let (commits, commits_truncated) = match paged(
        client,
        &format!("{base}/commits"),
        PULL_COMMIT_PAGES,
        "pull_commits",
    )
    .await
    {
        Ok((list, more)) => (list.iter().map(range_commit).collect(), more),
        Err(ConnectorError::AccessDenied(m)) => {
            unreadable.push(format!("commits: {m}"));
            (vec![], false)
        }
        Err(e) => return Err(e),
    };
    let (files, files_truncated) = match paged(
        client,
        &format!("{base}/files"),
        PULL_FILE_PAGES,
        "pull_files",
    )
    .await
    {
        Ok((list, more)) => (
            list.iter()
                .filter_map(|f| crate::repo::file_change(f, max_patch_chars))
                .collect(),
            more,
        ),
        Err(ConnectorError::AccessDenied(m)) => {
            unreadable.push(format!("files: {m}"));
            (vec![], false)
        }
        Err(e) => return Err(e),
    };
    let head_sha = text(&head["head"], "sha").unwrap_or_default();
    let mut checks = Vec::new();
    if !head_sha.is_empty() {
        let (found, refused) = commit_checks(client, repo, &head_sha).await?;
        checks = found;
        unreadable.extend(refused);
    }
    let base_repo = repo.full_name();
    let head_repo = head["head"]["repo"]["full_name"]
        .as_str()
        .filter(|r| !r.eq_ignore_ascii_case(&base_repo))
        .map(str::to_string);
    let mut requested_reviewers = logins(&head["requested_reviewers"]);
    requested_reviewers.extend(
        head["requested_teams"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|t| t["name"].as_str().map(|n| format!("team {n}"))),
    );
    Ok(PullRequestRead {
        discussion,
        draft: head["draft"].as_bool().unwrap_or(false),
        merged: head["merged"].as_bool().unwrap_or(false),
        merged_by: head["merged_by"]["login"].as_str().map(str::to_string),
        closed_at: text(&head, "closed_at"),
        mergeable_state: text(&head, "mergeable_state"),
        base_ref: text(&head["base"], "ref").unwrap_or_default(),
        base_sha: text(&head["base"], "sha").unwrap_or_default(),
        head_ref: text(&head["head"], "ref").unwrap_or_default(),
        head_sha,
        head_repo,
        labels: head["labels"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|l| l["name"].as_str().map(str::to_string))
            .collect(),
        assignees: logins(&head["assignees"]),
        requested_reviewers,
        milestone: head["milestone"]["title"].as_str().map(str::to_string),
        commit_count: head["commits"].as_u64().unwrap_or(0),
        additions: head["additions"].as_u64().unwrap_or(0),
        deletions: head["deletions"].as_u64().unwrap_or(0),
        changed_files: head["changed_files"].as_u64().unwrap_or(0),
        commits,
        files,
        files_truncated,
        commits_truncated,
        checks,
        unreadable,
    })
}

/// `base...head` (branches, tags or SHAs): the commits between and every
/// changed file with its diff. GitHub lists at most 250 commits and 300
/// files here.
pub async fn compare_range<T: HttpTransport>(
    client: &GithubClient<T>,
    repo: &RepoRef,
    base: &str,
    head: &str,
    max_patch_chars: usize,
) -> Result<Comparison, ConnectorError> {
    let body = client
        .get(&format!(
            "{}/compare/{}...{}",
            api_path(repo),
            encode_path_segment(base),
            encode_path_segment(head)
        ))
        .await
        .map_err(|e| crate::repo::map_error("compare", e))?;
    let files_json = body["files"].as_array().cloned().unwrap_or_default();
    Ok(Comparison {
        repo: repo.full_name(),
        base: base.to_string(),
        head: head.to_string(),
        status: text(&body, "status").unwrap_or_else(|| "unknown".into()),
        ahead_by: body["ahead_by"].as_u64().unwrap_or(0),
        behind_by: body["behind_by"].as_u64().unwrap_or(0),
        total_commits: body["total_commits"].as_u64().unwrap_or(0),
        commits: body["commits"]
            .as_array()
            .into_iter()
            .flatten()
            .map(range_commit)
            .collect(),
        files_truncated: files_json.len() >= 300,
        files: files_json
            .iter()
            .filter_map(|f| crate::repo::file_change(f, max_patch_chars))
            .collect(),
        url: text(&body, "html_url"),
    })
}

/// Check runs and commit statuses on one commit; the parts this token may
/// not read are named instead (`checks: …`, `statuses: …`).
pub async fn commit_checks<T: HttpTransport>(
    client: &GithubClient<T>,
    repo: &RepoRef,
    sha: &str,
) -> Result<(Vec<CheckRun>, Vec<String>), ConnectorError> {
    let at = format!("{}/commits/{}", api_path(repo), encode_path_segment(sha));
    let mut out = Vec::new();
    let mut refused = Vec::new();
    match client.get(&format!("{at}/check-runs?per_page=100")).await {
        Ok(body) => out.extend(
            body["check_runs"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|c| CheckRun {
                    name: text(c, "name").unwrap_or_default(),
                    status: text(c, "status").unwrap_or_default(),
                    conclusion: text(c, "conclusion"),
                    details: c["output"]["title"]
                        .as_str()
                        .filter(|t| !t.trim().is_empty())
                        .map(str::to_string),
                    url: text(c, "html_url"),
                }),
        ),
        Err(e) => match crate::repo::map_error("checks", e) {
            ConnectorError::AccessDenied(m) => refused.push(format!("checks: {m}")),
            other => return Err(other),
        },
    }
    match client.get(&format!("{at}/status")).await {
        Ok(body) => {
            out.extend(
                body["statuses"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|s| CheckRun {
                        name: text(s, "context").unwrap_or_default(),
                        status: text(s, "state").unwrap_or_default(),
                        conclusion: None,
                        details: text(s, "description"),
                        url: text(s, "target_url"),
                    }),
            )
        }
        Err(e) => match crate::repo::map_error("statuses", e) {
            ConnectorError::AccessDenied(m) => refused.push(format!("statuses: {m}")),
            other => return Err(other),
        },
    }
    Ok((out, refused))
}

fn api_path(repo: &RepoRef) -> String {
    format!(
        "/repos/{}/{}",
        encode_path_segment(&repo.owner),
        encode_path_segment(&repo.name)
    )
}

fn text(v: &Value, k: &str) -> Option<String> {
    v.get(k)
        .and_then(|x| x.as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn logins(v: &Value) -> Vec<String> {
    v.as_array()
        .into_iter()
        .flatten()
        .filter_map(|u| u["login"].as_str().map(str::to_string))
        .collect()
}

fn range_commit(c: &Value) -> RangeCommit {
    RangeCommit {
        sha: text(c, "sha").unwrap_or_default(),
        author: c["commit"]["author"]["name"]
            .as_str()
            .or_else(|| c["author"]["login"].as_str())
            .map(str::to_string),
        date: c["commit"]["author"]["date"].as_str().map(str::to_string),
        message: c["commit"]["message"].as_str().unwrap_or("").to_string(),
    }
}

/// Up to `pages` pages of 100; whether more remained.
async fn paged<T: HttpTransport>(
    client: &GithubClient<T>,
    path: &str,
    pages: u64,
    what: &str,
) -> Result<(Vec<Value>, bool), ConnectorError> {
    let mut all = Vec::new();
    for page in 1..=pages {
        let body = client
            .get(&format!("{path}?per_page=100&page={page}"))
            .await
            .map_err(|e| crate::repo::map_error(what, e))?;
        let list = body.as_array().cloned().unwrap_or_default();
        let full = list.len() == 100;
        all.extend(list);
        if !full {
            return Ok((all, false));
        }
    }
    Ok((all, true))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::ReplayTransport;
    use serde_json::json;

    fn pr_world() -> ReplayTransport {
        let long_patch = format!("@@ -1 +1 @@\n{}", "+x\n".repeat(40));
        ReplayTransport::new()
            .on(
                "/repos/acme/api/pulls/7",
                200,
                json!({
                    "number": 7, "title": "Route bulk enquiries", "state": "closed",
                    "draft": false, "merged": true, "merged_at": "2026-09-02T10:00:00Z",
                    "merged_by": {"login": "lead"}, "closed_at": "2026-09-02T10:00:00Z",
                    "mergeable_state": "clean", "user": {"login": "alice"},
                    "body": "Sends bulk enquiries to the regional desk.",
                    "html_url": "https://github.com/acme/api/pull/7",
                    "created_at": "2026-09-01T09:00:00Z", "updated_at": "2026-09-02T10:00:00Z",
                    "base": {"ref": "main", "sha": "base000"},
                    "head": {"ref": "bulk-desk", "sha": "head111",
                             "repo": {"full_name": "alice/api"}},
                    "labels": [{"name": "orders"}], "assignees": [{"login": "alice"}],
                    "requested_reviewers": [{"login": "bob"}],
                    "requested_teams": [{"name": "desk"}],
                    "milestone": {"title": "March"},
                    "commits": 2, "additions": 41, "deletions": 1, "changed_files": 3
                }),
            )
            .on(
                "/repos/acme/api/issues/7",
                200,
                json!({"title": "Route bulk enquiries", "state": "closed",
                       "pull_request": {"merged_at": "2026-09-02T10:00:00Z"},
                       "user": {"login": "alice"}, "body": "Sends bulk enquiries to the regional desk.",
                       "updated_at": "2026-09-02T10:00:00Z"}),
            )
            .on(
                "/repos/acme/api/issues/7/comments?per_page=100&page=1",
                200,
                json!([{"user": {"login": "bob"}, "created_at": "2026-09-01T12:00:00Z",
                        "body": "Why not the national desk?"}]),
            )
            .on(
                "/repos/acme/api/pulls/7/reviews?per_page=100&page=1",
                200,
                json!([{"user": {"login": "bob"}, "state": "APPROVED", "body": "Regional is right."}]),
            )
            .on(
                "/repos/acme/api/pulls/7/comments?per_page=100&page=1",
                200,
                json!([]),
            )
            .on(
                "/repos/acme/api/pulls/7/commits?per_page=100&page=1",
                200,
                json!([
                    {"sha": "c1", "commit": {"message": "Add desk routing\n\nbody",
                     "author": {"name": "Alice", "date": "2026-09-01T09:00:00Z"}}},
                    {"sha": "c2", "commit": {"message": "Tests",
                     "author": {"name": "Alice", "date": "2026-09-01T10:00:00Z"}}}
                ]),
            )
            .on(
                "/repos/acme/api/pulls/7/files?per_page=100&page=1",
                200,
                json!([
                    {"filename": "src/desk.rs", "status": "modified", "additions": 1,
                     "deletions": 1, "patch": "@@ -1 +1 @@\n-national\n+regional"},
                    {"filename": "config/.env", "status": "modified", "additions": 1,
                     "deletions": 0, "patch": "+TOKEN=abc"},
                    {"filename": "src/new_name.rs", "previous_filename": "src/old_name.rs",
                     "status": "renamed", "additions": 40, "deletions": 0, "patch": long_patch}
                ]),
            )
            .on(
                "/repos/acme/api/commits/head111/check-runs?per_page=100",
                200,
                json!({"check_runs": [{"name": "build", "status": "completed",
                       "conclusion": "failure", "output": {"title": "2 tests failed"},
                       "html_url": "https://github.com/acme/api/runs/1"}]}),
            )
            .on(
                "/repos/acme/api/commits/head111/status",
                200,
                json!({"statuses": [{"context": "deploy/preview", "state": "success",
                       "description": "Preview ready", "target_url": "https://preview"}]}),
            )
    }

    #[tokio::test]
    async fn a_pull_request_is_read_whole_with_its_diff_checks_and_discussion() {
        let client = GithubClient::new(pr_world());
        let pr = read_pull_request(&client, &RepoRef::new("acme", "api"), 7, 50)
            .await
            .expect("read");
        assert!(pr.merged);
        assert_eq!(pr.merged_by.as_deref(), Some("lead"));
        assert_eq!(
            (pr.base_ref.as_str(), pr.head_ref.as_str()),
            ("main", "bulk-desk")
        );
        assert_eq!(pr.head_sha, "head111");
        assert_eq!(pr.head_repo.as_deref(), Some("alice/api"));
        assert_eq!(pr.labels, vec!["orders"]);
        assert_eq!(pr.requested_reviewers, vec!["bob", "team desk"]);
        assert_eq!(pr.milestone.as_deref(), Some("March"));
        assert_eq!(pr.commits.len(), 2);
        assert_eq!(pr.commits[0].message, "Add desk routing\n\nbody");
        // Every changed file with its diff…
        assert_eq!(pr.files.len(), 3);
        assert_eq!(
            pr.files[0].patch.as_deref(),
            Some("@@ -1 +1 @@\n-national\n+regional")
        );
        // …never a secret-bearing path's…
        assert_eq!(pr.files[1].patch, None);
        assert!(pr.files[1]
            .patch_note
            .as_deref()
            .unwrap()
            .contains("secret-bearing"));
        // …a rename says from where, and a long diff is cut and says so.
        assert_eq!(
            pr.files[2].previous_path.as_deref(),
            Some("src/old_name.rs")
        );
        assert_eq!(pr.files[2].patch.as_ref().unwrap().chars().count(), 50);
        assert!(pr.files[2].patch_note.as_deref().unwrap().contains("cut"));
        // Checks and statuses on the head; the discussion.
        assert_eq!(pr.checks.len(), 2);
        assert_eq!(pr.checks[0].conclusion.as_deref(), Some("failure"));
        assert_eq!(pr.checks[0].details.as_deref(), Some("2 tests failed"));
        assert_eq!(pr.checks[1].name, "deploy/preview");
        assert_eq!(pr.discussion.comments.len(), 1);
        assert_eq!(pr.discussion.reviews[0].state.as_deref(), Some("APPROVED"));
        assert!(pr.unreadable.is_empty());
    }

    #[tokio::test]
    async fn checks_a_token_may_not_read_leave_the_rest_readable() {
        let world = pr_world().on(
            "/repos/acme/api/commits/head111/check-runs?per_page=100",
            403,
            json!({"message": "Resource not accessible by personal access token"}),
        );
        let client = GithubClient::new(world);
        let pr = read_pull_request(&client, &RepoRef::new("acme", "api"), 7, 50)
            .await
            .expect("read");
        assert_eq!(pr.files.len(), 3);
        assert_eq!(pr.checks.len(), 1, "statuses still read");
        assert!(pr.unreadable.iter().any(|u| u.starts_with("checks")));
    }
}
