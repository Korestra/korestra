// SPDX-License-Identifier: Apache-2.0
//! GitHub read tools beyond files and issues: a pull request with its code
//! changes, commits, comparisons, branches, tags, releases, Actions, the
//! repository itself, milestones and issue search.
//!
//! GET only, through `LiveSources`. Every path built here names a repository
//! the caller may read (`container`, `whole_repo`) and a read-only endpoint.

use korestra_connector_github::{CheckRun, CommitFile, RangeCommit};
use korestra_connector_http::encode_path_segment;
use serde_json::{json, Value};
use uuid::Uuid;

use super::{plural, sha_of, text_window_of, truncate_chars, Agent, LiveRecord, SOURCE_TEXT_CHARS};

/// Releases and workflow runs listed per call; branches and tags per call.
const RELEASES_PAGE: usize = 20;
const RUNS_PAGE: usize = 20;
const REFS_PAGE: usize = 100;
const SEARCH_PAGE: usize = 20;
/// The longest query GitHub's search takes.
const GITHUB_QUERY_CHARS: usize = 256;

struct GitHubTextItem<'a> {
    source: Uuid,
    key: String,
    locator: String,
    title: String,
    text: &'a str,
    record: Value,
    offset: usize,
    whole: bool,
    more: Value,
}

/// `query` bounded to `owners` (`user:` each, which GitHub ORs), never all of
/// GitHub: refused when there is no owner. Owners that would make the query
/// longer than GitHub takes are left out and returned, to search on their own.
fn within_owners(query: &str, owners: &[String]) -> Result<(String, Vec<String>), String> {
    if owners.is_empty() {
        return Err(
            "this would search all of GitHub: name where to search — repo:owner/name or \
             org:name in the query — or link a repository to the project"
                .into(),
        );
    }
    let mut q = query.to_string();
    let mut left_out = Vec::new();
    for o in owners {
        let more = format!(" user:{o}");
        if q.len() + more.len() <= GITHUB_QUERY_CHARS {
            q.push_str(&more);
        } else {
            left_out.push(o.clone());
        }
    }
    if q == query {
        return Err(
            "the query is too long to add where to search: shorten it, or name \
             repo:owner/name or org:name in it"
                .into(),
        );
    }
    Ok((q, left_out))
}

/// Whether a search has a page after `page` that gave `got` of `total`
/// results; GitHub gives the first 1000 of a search.
fn has_next_page(page: usize, got: usize, total: u64) -> bool {
    got > 0 && ((page * SEARCH_PAGE) as u64) < total.min(1000)
}
/// Release notes shown in a listing (the whole notes: `github_read_release`).
const NOTES_IN_LIST: usize = 1_500;

type ToolOut = Result<(String, Value), String>;

fn path_of(repo: &str) -> String {
    let (owner, name) = repo.split_once('/').unwrap_or((repo, ""));
    format!(
        "/repos/{}/{}",
        encode_path_segment(owner),
        encode_path_segment(name)
    )
}

fn short(sha: &str) -> &str {
    &sha[..sha.len().min(7)]
}

fn s(v: &Value, k: &str) -> String {
    v.get(k).and_then(|x| x.as_str()).unwrap_or("").to_string()
}

fn headline(message: &str) -> &str {
    message.lines().next().unwrap_or("").trim()
}

/// `name: status, conclusion — details`, one line a check.
fn checks_text(checks: &[CheckRun]) -> String {
    checks
        .iter()
        .map(|c| {
            let mut line = format!("- {}: {}", c.name, c.status);
            if let Some(k) = &c.conclusion {
                line.push_str(&format!(", {k}"));
            }
            if let Some(d) = c.details.as_deref().filter(|d| !d.trim().is_empty()) {
                line.push_str(&format!(" — {}", d.trim()));
            }
            line.push('\n');
            line
        })
        .collect()
}

fn commits_text(commits: &[RangeCommit]) -> String {
    commits
        .iter()
        .map(|c| {
            format!(
                "- {} {} {}: {}\n",
                short(&c.sha),
                c.date.as_deref().unwrap_or(""),
                c.author.as_deref().unwrap_or("unknown"),
                headline(&c.message)
            )
        })
        .collect()
}

/// Every file with its unified diff, or why there is none.
pub(super) fn files_text(files: &[CommitFile]) -> String {
    let mut out = String::new();
    for f in files {
        let renamed = f
            .previous_path
            .as_deref()
            .map(|p| format!(" from {p}"))
            .unwrap_or_default();
        out.push_str(&format!(
            "\n### {} ({}{renamed}, +{} −{})\n",
            f.path, f.status, f.additions, f.deletions
        ));
        if let Some(note) = &f.patch_note {
            out.push_str(&format!("[{note}]\n"));
        }
        if let Some(p) = &f.patch {
            out.push_str("```diff\n");
            out.push_str(p);
            if !p.ends_with('\n') {
                out.push('\n');
            }
            out.push_str("```\n");
        }
    }
    out
}

impl<'a> Agent<'_, 'a> {
    /// A repository read as a whole — linked whole, or any in *everywhere*
    /// mode. A repository linked by paths only keeps its code tools; `what`
    /// it has is not in reach.
    pub(super) fn whole_repo(&self, repo: &str, what: &str) -> Result<(Uuid, String), String> {
        let (source, repo) = self.container("github", repo)?;
        if !self.wide_for("github") {
            if let Some(paths) = self.scopes.github_paths(&repo) {
                return Err(format!(
                    "only the linked path(s) of {repo} may be read ({}): its {what} are not in \
                     reach",
                    paths.join(", ")
                ));
            }
        }
        Ok((source, repo))
    }

    fn github_live(&self) -> Result<&'a dyn crate::live::LiveSources, String> {
        self.live_for("github")
            .ok_or_else(|| "GitHub is not available".to_string())
    }

    /// Files a path-linked repository shows of a change: those under the
    /// linked paths, and how many were left out.
    fn files_in_reach(&self, repo: &str, files: Vec<CommitFile>) -> (Vec<CommitFile>, usize) {
        if self.wide_for("github") || self.scopes.github_paths(repo).is_none() {
            return (files, 0);
        }
        let total = files.len();
        let kept: Vec<CommitFile> = files
            .into_iter()
            .filter(|f| {
                self.scopes.github_allows(repo, &f.path)
                    || f.previous_path
                        .as_deref()
                        .is_some_and(|p| self.scopes.github_allows(repo, p))
            })
            .collect();
        let left = total - kept.len();
        (kept, left)
    }

    /// Hand out an `L` item for a GitHub read rendered as text, windowed;
    /// `whole`, in one window of `whole_chars`.
    fn github_text_item(&mut self, item: GitHubTextItem<'_>) -> ToolOut {
        let GitHubTextItem {
            source,
            key,
            locator,
            title,
            text,
            record,
            offset,
            whole,
            more,
        } = item;
        let text = Self::safe(text)
            .ok_or_else(|| format!("{title} was withheld: it looks like it holds a credential"))?;
        let id = self.live_item(key.clone(), source, locator, &text, "github");
        let changed = self.keep_record(
            &id,
            LiveRecord {
                provider: "github".into(),
                source,
                key,
                version: sha_of(&record.to_string()),
                title: title.clone(),
                record,
                shown: text.clone(),
            },
        );
        let chars = text.chars().count();
        let size = if whole {
            self.whole_chars()
        } else {
            SOURCE_TEXT_CHARS
        };
        let (shown, part, next) = text_window_of(&text, offset, size);
        let mut out = json!({"id": id, "title": title, "part": part, "text": shown});
        if let Some(next) = next {
            let mut m = more;
            m["offset"] = json!(next);
            if whole {
                m["whole"] = json!(true);
            }
            out["more"] = m;
        }
        if let Some(c) = changed {
            out["changed_since_earlier_read"] = json!(c);
        }
        // Images in it (a pull request's description, a release's notes),
        // with its first part.
        if offset == 0 {
            let found = super::images::github_images_in(&text);
            self.note_images("github", &id, &found, false);
            // …and the files it links.
            let files = super::source_files::github_files_in(&text);
            if let Some(listed) = self.note_files("github", &id, source, &files, false) {
                out["files"] = listed;
            }
        }
        Ok((format!("{chars} characters"), out))
    }

    pub(super) async fn github_read_pull_request(
        &mut self,
        repo: &str,
        number: Option<usize>,
        offset: usize,
        whole: bool,
        path: &str,
    ) -> ToolOut {
        let number = number.ok_or("number is required: the pull request number")?;
        let (source, repo) = self.whole_repo(repo, "pull requests")?;
        let mut pr = self
            .github_live()?
            .github_pull_request(&repo, number as u64)
            .await?;
        let d = &pr.discussion;
        let filter = path.trim().trim_start_matches('/').to_lowercase();
        let all_files = pr.files.len();
        if !filter.is_empty() {
            pr.files.retain(|f| f.path.to_lowercase().contains(&filter));
        }
        let state = if pr.merged {
            format!(
                "merged {}{}",
                d.merged_at.as_deref().unwrap_or(""),
                pr.merged_by
                    .as_deref()
                    .map(|b| format!(" by {b}"))
                    .unwrap_or_default()
            )
        } else if d.state == "closed" {
            format!(
                "closed without merging {}",
                pr.closed_at.as_deref().unwrap_or("")
            )
        } else if pr.draft {
            "open (draft)".into()
        } else {
            "open".into()
        };
        let mut text = format!(
            "Pull request #{number} in {repo}: {}\nState: {state}\nAuthor: {} · created {} · \
             updated {}\nBranches: {} ({}) → {} ({}){}\n",
            d.title,
            d.author.as_deref().unwrap_or("unknown"),
            d.created_at.as_deref().unwrap_or("unknown"),
            d.updated_at,
            pr.head_ref,
            short(&pr.head_sha),
            pr.base_ref,
            short(&pr.base_sha),
            pr.head_repo
                .as_deref()
                .map(|r| format!(" — from the fork {r}"))
                .unwrap_or_default(),
        );
        let list = |label: &str, v: &[String]| {
            if v.is_empty() {
                String::new()
            } else {
                format!("{label}: {}\n", v.join(", "))
            }
        };
        text.push_str(&list("Labels", &pr.labels));
        text.push_str(&list("Assignees", &pr.assignees));
        text.push_str(&list("Review requested from", &pr.requested_reviewers));
        if let Some(m) = &pr.milestone {
            text.push_str(&format!("Milestone: {m}\n"));
        }
        if let Some(m) = &pr.mergeable_state {
            text.push_str(&format!("Mergeable: {m}\n"));
        }
        text.push_str(&format!(
            "Size: {} commit{}, {} file{} changed, +{} −{}\n",
            pr.commit_count,
            plural(pr.commit_count as usize),
            pr.changed_files,
            plural(pr.changed_files as usize),
            pr.additions,
            pr.deletions
        ));
        if let Some(u) = &d.url {
            text.push_str(&format!("URL: {u}\n"));
        }
        if !d.body.trim().is_empty() {
            text.push_str(&format!("\n## Description\n{}\n", d.body.trim()));
        }
        if !pr.checks.is_empty() {
            text.push_str(&format!(
                "\n## Checks on {}\n{}",
                short(&pr.head_sha),
                checks_text(&pr.checks)
            ));
        }
        text.push_str(&format!(
            "\n## Commits ({})\n{}",
            pr.commits.len(),
            commits_text(&pr.commits)
        ));
        if pr.commits_truncated {
            text.push_str("(more commits than were read)\n");
        }
        if filter.is_empty() {
            text.push_str(&format!("\n## Files changed ({})\n", pr.files.len()));
        } else {
            text.push_str(&format!(
                "\n## Files changed whose path contains \"{filter}\" ({} of {all_files})\n",
                pr.files.len()
            ));
        }
        text.push_str(&files_text(&pr.files));
        if pr.files_truncated {
            text.push_str("\n(more changed files than were read)\n");
        }
        let discussion = crate::reference_index::github_discussion(&json!({
            "comments": d.comments, "reviews": d.reviews,
            "review_comments": d.review_comments.iter().map(|c| json!({
                "id": c.id, "author": c.author, "created_at": c.created_at, "path": c.path,
                "line": c.line, "in_reply_to": c.in_reply_to, "body": c.body,
            })).collect::<Vec<_>>(),
            "truncated": d.truncated,
        }));
        if !discussion.trim().is_empty() {
            text.push_str(&format!("\n## Discussion{discussion}\n"));
        }
        for u in &pr.unreadable {
            text.push_str(&format!("\n(Not readable with this token — {u})"));
        }
        let mut record = serde_json::to_value(&pr.discussion).unwrap_or_default();
        record["kind"] = json!("pull_request");
        for (k, v) in [
            ("draft", json!(pr.draft)),
            ("merged_by", json!(pr.merged_by)),
            ("base_ref", json!(pr.base_ref)),
            ("head_ref", json!(pr.head_ref)),
            ("head_sha", json!(pr.head_sha)),
            ("labels", json!(pr.labels)),
            ("milestone", json!(pr.milestone)),
            ("commits_read", json!(pr.commits)),
            ("files", json!(pr.files)),
            ("checks", json!(pr.checks)),
        ] {
            record[k] = v;
        }
        let mut more = json!({"repo": repo, "number": number});
        if !filter.is_empty() {
            more["path"] = json!(filter);
        }
        self.github_text_item(GitHubTextItem {
            source,
            key: format!("github-pull:{repo}#{number}"),
            locator: format!("github {repo} › pull request #{number}"),
            title: format!("{repo} #{number} {}", d.title),
            text: &text,
            record,
            offset,
            whole,
            more,
        })
    }

    pub(super) async fn github_read_commit(
        &mut self,
        repo: &str,
        sha: &str,
        offset: usize,
        whole: bool,
    ) -> ToolOut {
        let sha = sha.trim();
        if sha.is_empty() {
            return Err("sha is required: a commit SHA (or a branch or tag)".into());
        }
        let (source, repo) = self.container("github", repo)?;
        let read = self.github_live()?.github_commit(&repo, sha).await?;
        let c = read.commit;
        let (files, left) = self.files_in_reach(&repo, c.files.clone());
        if left > 0 && files.is_empty() {
            return Err(format!(
                "commit {} touches nothing under the linked path(s) of {repo}",
                short(&c.sha)
            ));
        }
        // GitHub's official MCP server leaves the parents out: then no line.
        let parents = if c.parents.is_empty() {
            String::new()
        } else {
            format!(
                "Parents: {}\n",
                c.parents
                    .iter()
                    .map(|p| short(p))
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        };
        let mut text = format!(
            "Commit {} in {repo}\nAuthor: {} · {}\nCommitted: {}\n{parents}Changed: +{} −{} in {} file{}\n\n{}\n",
            c.sha,
            c.author_name
                .as_deref()
                .or(c.author_login.as_deref())
                .unwrap_or("unknown"),
            c.authored_at.as_deref().unwrap_or("unknown"),
            c.committed_at.as_deref().unwrap_or("unknown"),
            c.additions,
            c.deletions,
            c.files.len(),
            plural(c.files.len()),
            c.message.trim(),
        );
        if !read.checks.is_empty() {
            text.push_str(&format!("\n## Checks\n{}", checks_text(&read.checks)));
        }
        text.push_str("\n## Files changed\n");
        text.push_str(&files_text(&files));
        if left > 0 {
            text.push_str(&format!(
                "\n({left} file{} outside the linked path(s) left out)\n",
                plural(left)
            ));
        }
        if c.files_truncated {
            text.push_str("\n(GitHub lists at most 300 files of a commit)\n");
        }
        for u in &read.unreadable {
            text.push_str(&format!("\n(Not readable with this token — {u})"));
        }
        let mut record = serde_json::to_value(&c).unwrap_or_default();
        record["kind"] = json!("commit");
        record["files"] = json!(files);
        self.github_text_item(GitHubTextItem {
            source,
            key: format!("github-commit:{repo}:{}", c.sha),
            locator: format!("github {repo} › commit {}", short(&c.sha)),
            title: format!("{repo} commit {}", short(&c.sha)),
            text: &text,
            record,
            offset,
            whole,
            more: json!({"repo": repo, "sha": c.sha}),
        })
    }

    pub(super) async fn github_compare(
        &mut self,
        repo: &str,
        base: &str,
        head: &str,
        offset: usize,
        whole: bool,
    ) -> ToolOut {
        let (base, head) = (base.trim(), head.trim());
        if base.is_empty() || head.is_empty() {
            return Err("base and head are required: branches, tags or SHAs".into());
        }
        let (source, repo) = self.container("github", repo)?;
        let cmp = self
            .github_live()?
            .github_compare(&repo, base, head)
            .await?;
        let path_only = !self.wide_for("github") && self.scopes.github_paths(&repo).is_some();
        let (files, left) = self.files_in_reach(&repo, cmp.files.clone());
        let mut text = format!(
            "Comparison {base}...{head} in {repo}: {}, ahead by {}, behind by {}, {} commit{}\n",
            cmp.status,
            cmp.ahead_by,
            cmp.behind_by,
            cmp.total_commits,
            plural(cmp.total_commits as usize)
        );
        if path_only {
            text.push_str(
                "(commit messages are not listed: only the linked path(s) may be read)\n",
            );
        } else {
            text.push_str(&format!(
                "\n## Commits ({})\n{}",
                cmp.commits.len(),
                commits_text(&cmp.commits)
            ));
        }
        text.push_str(&format!("\n## Files changed ({})\n", files.len()));
        text.push_str(&files_text(&files));
        if left > 0 {
            text.push_str(&format!(
                "\n({left} file{} outside the linked path(s) left out)\n",
                plural(left)
            ));
        }
        if cmp.files_truncated {
            text.push_str("\n(GitHub lists at most 300 files of a comparison)\n");
        }
        let record = json!({
            "kind": "github_text", "repo": repo, "what": "comparison",
            "title": format!("{base}...{head}"), "text": text,
        });
        self.github_text_item(GitHubTextItem {
            source,
            key: format!("github-compare:{repo}:{base}...{head}"),
            locator: format!("github {repo} › {base}...{head}"),
            title: format!("{repo} {base}...{head}"),
            text: &text,
            record,
            offset,
            whole,
            more: json!({"repo": repo, "base": base, "head": head}),
        })
    }

    async fn get(&self, path: &str) -> Result<Value, String> {
        self.github_live()?.github_get(path).await
    }

    /// Branches or tags: names and where they point.
    pub(super) async fn github_list_refs(
        &mut self,
        repo: &str,
        tags: bool,
        page: usize,
    ) -> ToolOut {
        let what = if tags { "tags" } else { "branches" };
        let (_, repo) = self.whole_repo(repo, what)?;
        let page = page.max(1);
        let body = self
            .get(&format!(
                "{}/{what}?per_page={REFS_PAGE}&page={page}",
                path_of(&repo)
            ))
            .await?;
        let list = body.as_array().cloned().unwrap_or_default();
        let items: Vec<Value> = list
            .iter()
            .map(|b| {
                let mut item = json!({"name": s(b, "name"), "sha": short(&s(&b["commit"], "sha"))});
                if let Some(p) = b["protected"].as_bool() {
                    item["protected"] = json!(p);
                }
                item
            })
            .collect();
        let mut out = json!({"repository": repo, "items": items});
        if list.len() >= REFS_PAGE {
            out["more"] = json!({"repo": repo, "page": page + 1});
        }
        Ok((format!("{} {what}", list.len()), out))
    }

    pub(super) async fn github_list_releases(&mut self, repo: &str, page: usize) -> ToolOut {
        let (_, repo) = self.whole_repo(repo, "releases")?;
        let page = page.max(1);
        let body = self
            .get(&format!(
                "{}/releases?per_page={RELEASES_PAGE}&page={page}",
                path_of(&repo)
            ))
            .await?;
        let list = body.as_array().cloned().unwrap_or_default();
        let items: Vec<Value> = list
            .iter()
            .map(|r| {
                let notes = Self::safe(&s(r, "body")).unwrap_or_default();
                json!({
                    "tag": s(r, "tag_name"), "name": s(r, "name"),
                    "published": s(r, "published_at"), "author": s(&r["author"], "login"),
                    "draft": r["draft"].as_bool().unwrap_or(false),
                    "prerelease": r["prerelease"].as_bool().unwrap_or(false),
                    "notes": truncate_chars(notes.trim(), NOTES_IN_LIST),
                })
            })
            .collect();
        let mut out = json!({"repository": repo, "items": items});
        if list.len() >= RELEASES_PAGE {
            out["more"] = json!({"repo": repo, "page": page + 1});
        }
        Ok((format!("{} release{}", list.len(), plural(list.len())), out))
    }

    pub(super) async fn github_read_release(
        &mut self,
        repo: &str,
        tag: &str,
        offset: usize,
    ) -> ToolOut {
        let (source, repo) = self.whole_repo(repo, "releases")?;
        let tag = tag.trim();
        let path = if tag.is_empty() || tag == "latest" {
            format!("{}/releases/latest", path_of(&repo))
        } else {
            format!(
                "{}/releases/tags/{}",
                path_of(&repo),
                encode_path_segment(tag)
            )
        };
        let r = self.get(&path).await?;
        let mut text = format!(
            "Release {} \"{}\" in {repo}\nPublished: {} by {}{}{}\n\n{}\n",
            s(&r, "tag_name"),
            s(&r, "name"),
            s(&r, "published_at"),
            s(&r["author"], "login"),
            if r["draft"].as_bool() == Some(true) {
                " (draft)"
            } else {
                ""
            },
            if r["prerelease"].as_bool() == Some(true) {
                " (pre-release)"
            } else {
                ""
            },
            s(&r, "body").trim(),
        );
        let assets: Vec<String> = r["assets"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|a| {
                format!(
                    "- {} ({} bytes, {} downloads)",
                    s(a, "name"),
                    a["size"].as_u64().unwrap_or(0),
                    a["download_count"].as_u64().unwrap_or(0)
                )
            })
            .collect();
        if !assets.is_empty() {
            text.push_str(&format!("\nAssets:\n{}\n", assets.join("\n")));
        }
        let tag_name = s(&r, "tag_name");
        let record = json!({
            "kind": "github_text", "repo": repo, "what": "release",
            "title": tag_name, "text": text, "url": s(&r, "html_url"),
        });
        self.github_text_item(GitHubTextItem {
            source,
            key: format!("github-release:{repo}:{tag_name}"),
            locator: format!("github {repo} › release {tag_name}"),
            title: format!("{repo} release {tag_name}"),
            text: &text,
            record,
            offset,
            whole: false,
            more: json!({"repo": repo, "tag": tag_name}),
        })
    }

    pub(super) async fn github_list_workflow_runs(
        &mut self,
        repo: &str,
        branch: &str,
        status: &str,
        page: usize,
    ) -> ToolOut {
        let (_, repo) = self.whole_repo(repo, "Actions runs")?;
        let page = page.max(1);
        let mut path = format!(
            "{}/actions/runs?per_page={RUNS_PAGE}&page={page}",
            path_of(&repo)
        );
        for (k, v) in [("branch", branch.trim()), ("status", status.trim())] {
            if !v.is_empty() {
                path.push_str(&format!("&{k}={}", encode_path_segment(v)));
            }
        }
        let body = self.get(&path).await?;
        let list = body["workflow_runs"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let items: Vec<Value> = list
            .iter()
            .map(|r| {
                json!({
                    "id": r["id"], "workflow": s(r, "name"), "title": s(r, "display_title"),
                    "run": r["run_number"], "status": s(r, "status"),
                    "conclusion": r["conclusion"], "branch": s(r, "head_branch"),
                    "sha": short(&s(r, "head_sha")), "event": s(r, "event"),
                    "by": s(&r["actor"], "login"), "started": s(r, "created_at"),
                })
            })
            .collect();
        let mut out = json!({"repository": repo, "total": body["total_count"], "items": items});
        if list.len() >= RUNS_PAGE {
            let mut more = json!({"repo": repo, "page": page + 1});
            if !branch.trim().is_empty() {
                more["branch"] = json!(branch.trim());
            }
            if !status.trim().is_empty() {
                more["status"] = json!(status.trim());
            }
            out["more"] = more;
        }
        Ok((format!("{} run{}", list.len(), plural(list.len())), out))
    }

    pub(super) async fn github_read_workflow_run(
        &mut self,
        repo: &str,
        id: &str,
        offset: usize,
    ) -> ToolOut {
        let (source, repo) = self.whole_repo(repo, "Actions runs")?;
        let id = id.trim();
        if id.is_empty() || !id.chars().all(|c| c.is_ascii_digit()) {
            return Err("id is required: a workflow run id (github_list_workflow_runs)".into());
        }
        let base = format!("{}/actions/runs/{id}", path_of(&repo));
        let r = self.get(&base).await?;
        let jobs = self.get(&format!("{base}/jobs?per_page=100")).await?;
        let mut text = format!(
            "Workflow run {id} of \"{}\" in {repo}: {}\nStatus: {}, {}\nBranch: {} ({}) · event {} \
             · by {}\nStarted {} · updated {}\nURL: {}\n\n## Jobs\n",
            s(&r, "name"),
            s(&r, "display_title"),
            s(&r, "status"),
            r["conclusion"].as_str().unwrap_or("not finished"),
            s(&r, "head_branch"),
            short(&s(&r, "head_sha")),
            s(&r, "event"),
            s(&r["actor"], "login"),
            s(&r, "run_started_at"),
            s(&r, "updated_at"),
            s(&r, "html_url"),
        );
        for j in jobs["jobs"].as_array().into_iter().flatten() {
            text.push_str(&format!(
                "- job {} \"{}\": {}, {} ({} → {})\n",
                j["id"],
                s(j, "name"),
                s(j, "status"),
                j["conclusion"].as_str().unwrap_or("not finished"),
                s(j, "started_at"),
                s(j, "completed_at"),
            ));
            for st in j["steps"].as_array().into_iter().flatten() {
                text.push_str(&format!(
                    "  - step {} \"{}\": {}, {}\n",
                    st["number"],
                    s(st, "name"),
                    s(st, "status"),
                    st["conclusion"].as_str().unwrap_or("not finished"),
                ));
            }
        }
        text.push_str("\n(A job's log: github_read_job_log with its job id.)\n");
        let record = json!({
            "kind": "github_text", "repo": repo, "what": "workflow run",
            "title": format!("run {id}"), "text": text,
        });
        self.github_text_item(GitHubTextItem {
            source,
            key: format!("github-run:{repo}:{id}"),
            locator: format!("github {repo} › workflow run {id}"),
            title: format!("{repo} workflow run {id}"),
            text: &text,
            record,
            offset,
            whole: false,
            more: json!({"repo": repo, "id": id}),
        })
    }

    pub(super) async fn github_read_job_log(
        &mut self,
        repo: &str,
        job: &str,
        offset: usize,
        query: &str,
    ) -> ToolOut {
        let (source, repo) = self.whole_repo(repo, "Actions runs")?;
        let job = job.trim();
        if job.is_empty() || !job.chars().all(|c| c.is_ascii_digit()) {
            return Err("job_id is required: a job id (github_read_workflow_run)".into());
        }
        let body = self
            .get(&format!("{}/actions/jobs/{job}/logs", path_of(&repo)))
            .await?;
        let log = match body {
            Value::String(t) => t,
            Value::Null => String::new(),
            other => other.to_string(),
        };
        if log.trim().is_empty() {
            return Err(format!(
                "job {job} has no log (it has not run, or its logs expired)"
            ));
        }
        let log = Self::safe(&log).ok_or_else(|| {
            format!("job {job}'s log was withheld: it looks like it holds a credential")
        })?;
        let text = format!("Log of job {job} in {repo}\n{log}");
        if !query.trim().is_empty() {
            let id = self.live_item(
                format!("github-job-log:{repo}:{job}"),
                source,
                format!("github {repo} › job {job} log"),
                &text,
                "github",
            );
            let (parts, matched) = crate::web_fetch::find(&text, query, 16_000);
            return Ok((
                format!("{matched} matching part{}", plural(matched)),
                json!({"id": id, "query": query, "matches": matched,
                       "parts": parts.iter().map(|(o, t)| json!({"offset": o, "text": t})).collect::<Vec<_>>()}),
            ));
        }
        let record = json!({
            "kind": "github_text", "repo": repo, "what": "job log",
            "title": format!("job {job}"), "text": text,
        });
        self.github_text_item(GitHubTextItem {
            source,
            key: format!("github-job-log:{repo}:{job}"),
            locator: format!("github {repo} › job {job} log"),
            title: format!("{repo} job {job} log"),
            text: &text,
            record,
            offset,
            whole: false,
            more: json!({"repo": repo, "job_id": job}),
        })
    }

    pub(super) async fn github_repo_info(&mut self, repo: &str, offset: usize) -> ToolOut {
        let (source, repo) = self.whole_repo(repo, "repository details")?;
        let base = path_of(&repo);
        let r = self.get(&base).await?;
        let languages = self
            .get(&format!("{base}/languages"))
            .await
            .unwrap_or(Value::Null);
        let contributors = self
            .get(&format!("{base}/contributors?per_page=10"))
            .await
            .unwrap_or(Value::Null);
        let total: f64 = languages
            .as_object()
            .map(|o| o.values().filter_map(|v| v.as_f64()).sum())
            .unwrap_or(0.0);
        let langs: Vec<String> = languages
            .as_object()
            .map(|o| {
                o.iter()
                    .map(|(k, v)| {
                        format!(
                            "{k} {:.0}%",
                            v.as_f64().unwrap_or(0.0) * 100.0 / total.max(1.0)
                        )
                    })
                    .collect()
            })
            .unwrap_or_default();
        let topics: Vec<String> = r["topics"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|t| t.as_str().map(str::to_string))
            .collect();
        let people: Vec<String> = contributors
            .as_array()
            .into_iter()
            .flatten()
            .map(|c| format!("{} ({})", s(c, "login"), c["contributions"]))
            .collect();
        let text = format!(
            "Repository {repo}: {}\nHomepage: {}\nTopics: {}\nDefault branch: {}\nLanguages: {}\n\
             License: {}\nVisibility: {}{}\nStars {}, forks {}, watchers {}, open issues and PRs {}\n\
             Created {} · last push {}\nTop contributors: {}\nURL: {}\n",
            s(&r, "description"),
            s(&r, "homepage"),
            topics.join(", "),
            s(&r, "default_branch"),
            langs.join(", "),
            r["license"]["spdx_id"].as_str().unwrap_or("none stated"),
            s(&r, "visibility"),
            if r["archived"].as_bool() == Some(true) { " (archived)" } else { "" },
            r["stargazers_count"],
            r["forks_count"],
            r["subscribers_count"],
            r["open_issues_count"],
            s(&r, "created_at"),
            s(&r, "pushed_at"),
            people.join(", "),
            s(&r, "html_url"),
        );
        let record = json!({
            "kind": "github_text", "repo": repo, "what": "repository",
            "title": repo, "text": text,
        });
        self.github_text_item(GitHubTextItem {
            source,
            key: format!("github-repo:{repo}"),
            locator: format!("github {repo}"),
            title: format!("{repo} repository"),
            text: &text,
            record,
            offset,
            whole: false,
            more: json!({"repo": repo}),
        })
    }

    pub(super) async fn github_list_milestones(&mut self, repo: &str, state: &str) -> ToolOut {
        let (_, repo) = self.whole_repo(repo, "milestones")?;
        let state = match state.trim() {
            "open" | "closed" => state.trim(),
            _ => "all",
        };
        let body = self
            .get(&format!(
                "{}/milestones?state={state}&sort=due_on&per_page=100",
                path_of(&repo)
            ))
            .await?;
        let list = body.as_array().cloned().unwrap_or_default();
        let items: Vec<Value> = list
            .iter()
            .map(|m| {
                json!({
                    "number": m["number"], "title": s(m, "title"), "state": s(m, "state"),
                    "due": m["due_on"], "open_issues": m["open_issues"],
                    "closed_issues": m["closed_issues"],
                    "description": truncate_chars(&Self::safe(&s(m, "description")).unwrap_or_default(), 600),
                })
            })
            .collect();
        Ok((
            format!("{} milestone{}", list.len(), plural(list.len())),
            json!({"repository": repo, "items": items}),
        ))
    }

    /// GitHub's issue and pull request search, bounded to what is in reach:
    /// the linked repositories (inside the links), else the account's own
    /// owners when the query names none.
    pub(super) async fn github_search_issues(&mut self, query: &str, page: usize) -> ToolOut {
        let query = query.trim();
        if query.is_empty() {
            return Err("a query is required: words and GitHub qualifiers (is:pr, label:…)".into());
        }
        let named: Vec<String> = query
            .split_whitespace()
            .filter_map(|w| w.strip_prefix("repo:").map(|r| r.to_lowercase()))
            .collect();
        let bounded = query
            .split_whitespace()
            .any(|w| w.starts_with("repo:") || w.starts_with("org:") || w.starts_with("user:"));
        let mut q = query.to_string();
        let mut not_searched: Vec<String> = Vec::new();
        if !self.wide_for("github") {
            let whole: Vec<String> = self
                .all_containers("github")
                .into_iter()
                .filter(|r| self.scopes.github_paths(r).is_none())
                .map(|r| r.to_lowercase())
                .collect();
            if whole.is_empty() {
                return Err(
                    "no repository of this project is linked whole: its issues and pull \
                            requests are not in reach"
                        .into(),
                );
            }
            if let Some(out) = named.iter().find(|r| !whole.contains(r)) {
                return Err(format!(
                    "{out} is not one of this project's repositories ({})",
                    whole.join(", ")
                ));
            }
            if query
                .split_whitespace()
                .any(|w| w.starts_with("org:") || w.starts_with("user:"))
            {
                return Err(
                    "inside the links, search names repositories (repo:…), not owners".into(),
                );
            }
            if named.is_empty() {
                for r in &whole {
                    q.push_str(&format!(" repo:{r}"));
                }
            }
        } else if !bounded {
            // Never all of GitHub: the owners of the project's repositories
            // first, then the accounts its login belongs to.
            let mut owners: Vec<String> = Vec::new();
            for o in self
                .all_containers("github")
                .iter()
                .filter_map(|r| r.split_once('/').map(|(o, _)| o.to_lowercase()))
            {
                if !owners.contains(&o) {
                    owners.push(o);
                }
            }
            if let Ok(mine) = self.github_live()?.github_account_owners().await {
                for o in mine.into_iter().map(|o| o.to_lowercase()) {
                    if !owners.contains(&o) {
                        owners.push(o);
                    }
                }
            }
            let (bounded_q, left_out) = within_owners(query, &owners)?;
            q = bounded_q;
            not_searched = left_out;
        }
        let page = page.max(1);
        let body = self
            .get(&format!(
                "/search/issues?q={}&per_page={SEARCH_PAGE}&page={page}",
                encode_path_segment(&q)
            ))
            .await?;
        let list = body["items"].as_array().cloned().unwrap_or_default();
        let items: Vec<Value> = list
            .iter()
            .map(|i| {
                let repo = s(i, "repository_url")
                    .rsplitn(3, '/')
                    .take(2)
                    .collect::<Vec<_>>()
                    .into_iter()
                    .rev()
                    .collect::<Vec<_>>()
                    .join("/");
                json!({
                    "repo": repo, "number": i["number"],
                    "kind": if i.get("pull_request").is_some() { "pull request" } else { "issue" },
                    "title": truncate_chars(&s(i, "title"), 200), "state": s(i, "state"),
                    "updated": s(i, "updated_at"), "author": s(&i["user"], "login"),
                })
            })
            .collect();
        let total = body["total_count"].as_u64().unwrap_or(list.len() as u64);
        let mut out = json!({"query": q, "page": page, "total": total, "items": items});
        let more = has_next_page(page, list.len(), total);
        if more {
            out["more"] = json!({"query": query, "page": page + 1});
        }
        if !not_searched.is_empty() {
            out["not_searched"] = json!({
                "owners": not_searched,
                "how": "search them with org:<name> in the query",
            });
        }
        Ok((
            format!(
                "{} of {total} on page {page}{}",
                list.len(),
                if more { "; more on the next page" } else { "" }
            ),
            out,
        ))
    }

    /// Commits filtered the way the API allows: a branch, a path, an author,
    /// a period. Inside a path-only link, only commits touching it.
    pub(super) async fn github_commits_filtered(
        &mut self,
        repo: &str,
        limit: usize,
        filters: &[(&str, String)],
        path: &str,
    ) -> ToolOut {
        let (source, repo) = self.container("github", repo)?;
        let path = path.trim().trim_matches('/');
        let paths: Vec<Option<String>> =
            match (self.wide_for("github"), self.scopes.github_paths(&repo)) {
                (false, Some(linked)) => {
                    if path.is_empty() {
                        linked.iter().cloned().map(Some).collect()
                    } else if self.scopes.github_allows(&repo, path) {
                        vec![Some(path.to_string())]
                    } else {
                        return Err(format!(
                            "{path} is outside the linked path(s) of {repo}: {}",
                            linked.join(", ")
                        ));
                    }
                }
                _ => vec![(!path.is_empty()).then(|| path.to_string())],
            };
        let mut seen: Vec<String> = Vec::new();
        let mut items = Vec::new();
        for p in paths {
            let mut q = format!("{}/commits?per_page={limit}", path_of(&repo));
            for (k, v) in filters {
                let v = v.trim();
                if !v.is_empty() {
                    q.push_str(&format!("&{k}={}", encode_path_segment(v)));
                }
            }
            if let Some(p) = &p {
                q.push_str(&format!("&path={}", encode_path_segment(p)));
            }
            let body = self.get(&q).await?;
            for c in body.as_array().into_iter().flatten() {
                let sha = s(c, "sha");
                if sha.is_empty() || seen.contains(&sha) || items.len() >= limit {
                    continue;
                }
                seen.push(sha.clone());
                let message = s(&c["commit"], "message");
                let Some(message) = Self::safe(&message) else {
                    continue;
                };
                let author = c["commit"]["author"]["name"]
                    .as_str()
                    .unwrap_or("unknown")
                    .to_string();
                let date = s(&c["commit"]["author"], "date");
                let id = self.live_item(
                    format!("github-commit:{repo}:{sha}"),
                    source,
                    format!("github {repo} › commit {}", short(&sha)),
                    &message,
                    "github",
                );
                self.records
                    .entry(id.clone())
                    .or_insert_with(|| LiveRecord {
                        provider: "github".into(),
                        source,
                        key: format!("github-commit:{repo}:{sha}"),
                        version: sha.clone(),
                        title: format!("{repo} commit {}", short(&sha)),
                        record: json!({
                            "kind": "commit", "repo": repo, "sha": sha, "message": message,
                            "author_name": author, "authored_at": date,
                        }),
                        shown: message.clone(),
                    });
                items.push(json!({
                    "id": id, "sha": short(&sha), "author": author, "date": date,
                    "message": truncate_chars(&message, 600),
                }));
            }
        }
        Ok((
            format!("{} commit{}", items.len(), plural(items.len())),
            json!({"repository": repo, "items": items}),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Seen live: a search with no owner in it searched all of GitHub.
    #[test]
    fn a_search_is_bounded_to_owners_and_never_all_of_github() {
        let owners = vec!["acme".to_string(), "acme-labs".to_string()];
        let (q, left) = within_owners("deploy freeze is:pr", &owners).unwrap();
        assert_eq!(q, "deploy freeze is:pr user:acme user:acme-labs");
        assert!(left.is_empty());
        assert!(within_owners("deploy", &[])
            .unwrap_err()
            .contains("all of GitHub"));
        // Too many to fit: the rest are named, not dropped silently.
        let many: Vec<String> = (0..40).map(|i| format!("owner-number-{i}")).collect();
        let (q, left) = within_owners("x", &many).unwrap();
        assert!(q.len() <= GITHUB_QUERY_CHARS, "{q}");
        assert!(!left.is_empty() && left.len() < many.len());
        assert!(within_owners(&"y".repeat(250), &many).is_err());
    }

    /// Seen live: the second page was never read.
    #[test]
    fn a_next_page_is_offered_while_results_remain() {
        assert!(has_next_page(1, SEARCH_PAGE, 45));
        assert!(has_next_page(2, SEARCH_PAGE, 45));
        assert!(!has_next_page(3, 5, 45));
        assert!(!has_next_page(1, 3, 3));
        assert!(
            !has_next_page(50, SEARCH_PAGE, 5000),
            "GitHub stops at 1000"
        );
        assert!(!has_next_page(1, 0, 10));
    }
}
