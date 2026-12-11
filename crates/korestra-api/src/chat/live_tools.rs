// SPDX-License-Identifier: Apache-2.0
//! Live connector tool implementations (GitHub core, Confluence, Jira, Slack, project overview).

use std::collections::BTreeMap;

use korestra_model::ToolCall;
use sqlx::Row;
use uuid::Uuid;

use super::*;

impl<'a> Agent<'_, 'a> {
    pub(super) async fn run_live(&mut self, call: &ToolCall, args: &Args<'_>) -> ToolResult {
        let limit = |default: usize, max: usize| {
            call.args
                .get("limit")
                .and_then(|v| v.as_u64().or_else(|| v.as_str()?.parse().ok()))
                .map(|n| (n as usize).clamp(1, max))
                .unwrap_or(default)
        };
        let result = match call.tool.as_str() {
            "github_list_files" => {
                self.github_list_files(
                    &args.get("repo"),
                    &args.main("filter"),
                    &args.string("ref").unwrap_or_default(),
                )
                .await
            }
            "github_read_file" => {
                // `offset` counts lines already read; `line` is a 1-based start.
                let offset = args
                    .number("offset")
                    .or_else(|| args.number("line").map(|l| l.saturating_sub(1)))
                    .unwrap_or(0);
                self.github_read_file(
                    &args.get("repo"),
                    &args.main("path"),
                    offset,
                    &args.string("ref").unwrap_or_default(),
                )
                .await
            }
            "github_search_code" => {
                self.github_search_code(
                    &args.get("repo"),
                    &args.main("query"),
                    args.number("page").unwrap_or(1),
                )
                .await
            }
            "github_recent_commits" => {
                let filters: Vec<(&str, String)> = ["branch", "author", "until"]
                    .iter()
                    .map(|k| (*k, args.string(k).unwrap_or_default()))
                    .collect();
                let path = args.string("path").unwrap_or_default();
                if filters.iter().any(|(_, v)| !v.trim().is_empty()) || !path.trim().is_empty() {
                    let mut query: Vec<(&str, String)> = filters
                        .into_iter()
                        .map(|(k, v)| (if k == "branch" { "sha" } else { k }, v))
                        .collect();
                    query.push(("since", args.get("since")));
                    self.github_commits_filtered(&args.main("repo"), limit(10, 50), &query, &path)
                        .await
                } else {
                    self.github_recent_commits(
                        &args.main("repo"),
                        limit(10, 20),
                        &args.get("since"),
                    )
                    .await
                }
            }
            "github_list_issues" => {
                let pulls = call
                    .args
                    .get("pulls")
                    .and_then(|v| v.as_bool().or_else(|| v.as_str()?.parse().ok()));
                self.github_list_issues(
                    &args.get("repo"),
                    pulls,
                    &args.get("state"),
                    &args.get("since"),
                    args.number("page").unwrap_or(1),
                )
                .await
            }
            "github_read_issue" => {
                self.github_read_issue(
                    &args.get("repo"),
                    args.number("number")
                        .or_else(|| args.main("number").trim_start_matches('#').parse().ok()),
                    args.number("offset").unwrap_or(0),
                )
                .await
            }
            "github_read_pull_request" | "github_read_pr" => {
                self.github_read_pull_request(
                    &args.get("repo"),
                    args.number("number")
                        .or_else(|| args.main("number").trim_start_matches('#').parse().ok()),
                    args.number("offset").unwrap_or(0),
                    args.flag("whole"),
                    &args.string("path").unwrap_or_default(),
                )
                .await
            }
            "github_read_commit" => {
                self.github_read_commit(
                    &args.get("repo"),
                    &args.main("sha"),
                    args.number("offset").unwrap_or(0),
                    args.flag("whole"),
                )
                .await
            }
            "github_compare" => {
                self.github_compare(
                    &args.get("repo"),
                    &args.string("base").unwrap_or_default(),
                    &args.string("head").unwrap_or_default(),
                    args.number("offset").unwrap_or(0),
                    args.flag("whole"),
                )
                .await
            }
            "github_list_branches" => {
                self.github_list_refs(&args.main("repo"), false, args.number("page").unwrap_or(1))
                    .await
            }
            "github_list_tags" => {
                self.github_list_refs(&args.main("repo"), true, args.number("page").unwrap_or(1))
                    .await
            }
            "github_list_releases" => {
                self.github_list_releases(&args.main("repo"), args.number("page").unwrap_or(1))
                    .await
            }
            "github_read_release" => {
                self.github_read_release(
                    &args.get("repo"),
                    &args.main("tag"),
                    args.number("offset").unwrap_or(0),
                )
                .await
            }
            "github_list_workflow_runs" => {
                self.github_list_workflow_runs(
                    &args.get("repo"),
                    &args.string("branch").unwrap_or_default(),
                    &args.string("status").unwrap_or_default(),
                    args.number("page").unwrap_or(1),
                )
                .await
            }
            "github_read_workflow_run" => {
                let id = args
                    .number("id")
                    .map(|n| n.to_string())
                    .unwrap_or_else(|| args.main("id"));
                self.github_read_workflow_run(
                    &args.get("repo"),
                    &id,
                    args.number("offset").unwrap_or(0),
                )
                .await
            }
            "github_read_job_log" => {
                let job = args
                    .number("job_id")
                    .or_else(|| args.number("id"))
                    .map(|n| n.to_string())
                    .unwrap_or_else(|| args.main("job_id"));
                self.github_read_job_log(
                    &args.get("repo"),
                    &job,
                    args.number("offset").unwrap_or(0),
                    &args.string("query").unwrap_or_default(),
                )
                .await
            }
            "github_repo_info" => {
                self.github_repo_info(&args.main("repo"), args.number("offset").unwrap_or(0))
                    .await
            }
            "github_list_milestones" => {
                self.github_list_milestones(&args.main("repo"), &args.get("state"))
                    .await
            }
            "github_search_issues" => {
                self.github_search_issues(&args.main("query"), args.number("page").unwrap_or(1))
                    .await
            }
            "confluence_search" => {
                self.confluence_search(&args.main("query"), &args.get("since"))
                    .await
            }
            "confluence_read_page" => {
                self.confluence_read_page(&args.main("id"), args.number("offset").unwrap_or(0))
                    .await
            }
            "confluence_list_children" => {
                self.confluence_list_children(
                    &args.main("id"),
                    &args.string("cursor").unwrap_or_default(),
                )
                .await
            }
            "jira_search" => {
                self.jira_search(&args.main("query"), &args.get("since"), &args.get("jql"))
                    .await
            }
            "jira_read_issue" => {
                self.jira_read_issue(&args.main("key"), args.number("offset").unwrap_or(0))
                    .await
            }
            "jira_read_board" => {
                let id = args
                    .number("id")
                    .or_else(|| args.number("board"))
                    .map(|n| n.to_string())
                    .unwrap_or_else(|| args.main("id"));
                self.jira_read_board(&id).await
            }
            "slack_read_channel" => {
                self.slack_read_channel(
                    &args.get("channel"),
                    &args.get("query"),
                    limit(50, 100),
                    &args.string("before").unwrap_or_default(),
                    &args.string("changed_since").unwrap_or_default(),
                )
                .await
            }
            "slack_read_thread" => {
                // `after` is also a word for `since`; here it is a reply's ts.
                self.slack_read_thread(
                    &args.get("channel"),
                    &args.main("ts"),
                    &args.string("after").unwrap_or_default(),
                )
                .await
            }
            "slack_search" if self.user_slack().is_some() => {
                self.slack_search(&args.main("query"), args.number("page").unwrap_or(1))
                    .await
            }
            "slack_list_conversations" if self.user_slack().is_some() || self.wide_for("slack") => {
                self.slack_list_conversations(
                    &args.main("filter"),
                    args.number("offset").unwrap_or(0),
                )
                .await
            }
            "drive_search" => {
                self.drive_search(
                    &args.main("query"),
                    &args.get("since"),
                    &args.string("page").unwrap_or_default(),
                )
                .await
            }
            "drive_list_folder" => {
                self.drive_list_folder(&args.main("id"), &args.string("page").unwrap_or_default())
                    .await
            }
            "drive_read_file" => {
                self.drive_read_file(
                    &args.main("id"),
                    args.number("offset").unwrap_or(0),
                    &args.main("sheet"),
                    args.number("row"),
                    &args.main("query"),
                )
                .await
            }
            "gchat_list_spaces" => self.gchat_list_spaces(&args.get("filter")).await,
            "gchat_read_space" => {
                self.gchat_read_space(
                    &args.main("space"),
                    &args.get("query"),
                    &args.get("since"),
                    &args.string("before").unwrap_or_default(),
                    limit(50, crate::live::GCHAT_PAGE),
                )
                .await
            }
            "gchat_read_thread" => {
                self.gchat_read_thread(
                    &args.get("space"),
                    &args.main("thread"),
                    &args.string("page").unwrap_or_default(),
                )
                .await
            }
            other => Err(format!("{other:?} {NOT_OFFERED}")),
        };
        Ok(result)
    }

    pub(super) async fn github_list_files(
        &mut self,
        repo: &str,
        filter: &str,
        reference: &str,
    ) -> Result<(String, serde_json::Value), String> {
        let (_, repo) = self.container("github", repo)?;
        let tree = self.tree_at(&repo, reference).await?;
        let filter = filter.trim_matches('/').to_lowercase();
        let wide = self.wide_for("github");
        let mut paths: Vec<&String> = tree
            .paths
            .iter()
            .filter(|p| p.to_lowercase().contains(&filter))
            .filter(|p| wide || self.scopes.github_allows(&repo, p))
            .collect();
        paths.sort_unstable();
        let total = paths.len();
        paths.truncate(MAX_LISTED_FILES);
        Ok((
            format!("{total} file{}", plural(total)),
            serde_json::json!({
                "repository": repo,
                "commit": &tree.commit[..tree.commit.len().min(7)],
                "files": paths,
                "truncated": total > MAX_LISTED_FILES || tree.truncated,
            }),
        ))
    }

    pub(super) async fn github_read_file(
        &mut self,
        repo: &str,
        path: &str,
        offset: usize,
        reference: &str,
    ) -> Result<(String, serde_json::Value), String> {
        let path = path.trim_start_matches('/');
        if korestra_connector_github::classify_path(path, 0)
            == Some(korestra_connector_github::ExcludedReason::Secret)
        {
            return Err(format!("{path} is a secret-bearing path and is never read"));
        }
        let (source, repo) = self.container("github", repo)?;
        let source = self
            .linked_source("github", &repo)
            .filter(|_| self.scopes.github_allows(&repo, path))
            .unwrap_or(source);
        if !self.wide_for("github") && !self.scopes.github_allows(&repo, path) {
            return Err(format!(
                "{path} is outside the linked path(s) of {repo}: {}",
                self.scopes
                    .github_paths(&repo)
                    .map(|p| p.join(", "))
                    .unwrap_or_default()
            ));
        }
        let tree = self.tree_at(&repo, reference).await?;
        if !tree.paths.iter().any(|p| p == path) {
            return Err(format!("{path} is not in {repo} (use github_list_files)"));
        }
        // An image file is looked at, not read as text.
        if images::is_image_path(path) {
            return Ok(self.github_image_file(source, &repo, &tree.commit, path));
        }
        let live = self.live_for("github").ok_or("GitHub is not available")?;
        let text = live.github_file(&repo, &tree.commit, path).await?;
        let text = Self::safe(&text)
            .ok_or_else(|| format!("{path} was withheld: it looks like it holds a credential"))?;
        let lines = text.lines().count();
        let all: Vec<&str> = text.lines().collect();
        let start = offset.min(all.len());
        let mut window = String::new();
        let mut shown_lines = 0;
        for (i, l) in all.iter().enumerate().skip(start) {
            let row = format!("{:>4}| {l}\n", i + 1);
            let row_chars = row.chars().count();
            if shown_lines > 0 && window.chars().count() + row_chars > FILE_TEXT_CHARS {
                break;
            }
            // One enormous line (a minified file) is cut, and says so.
            if row_chars > FILE_TEXT_CHARS {
                window.push_str(&truncate_chars(&row, FILE_TEXT_CHARS));
                window.push_str(&format!(
                    " [line {} is {row_chars} characters long: cut]\n",
                    i + 1
                ));
            } else {
                window.push_str(&row);
            }
            shown_lines += 1;
        }
        let next_line = start + shown_lines;
        let short = tree.commit[..tree.commit.len().min(7)].to_string();
        let id = self.live_item(
            format!("github:{repo}:{path}"),
            source,
            format!("github {repo} › {path} @ {short}"),
            &text,
            "github",
        );
        let changed = self.keep_record(
            &id,
            LiveRecord {
                provider: "github".into(),
                source,
                key: format!("github:{repo}:{path}"),
                version: tree.commit.clone(),
                title: format!("{repo} {path}"),
                record: serde_json::json!({
                    "kind": "repo_document", "repo": repo, "path": path,
                    "commit_sha": tree.commit, "text": text,
                }),
                shown: text.clone(),
            },
        );
        let mut out = serde_json::json!({
            "id": id, "repository": repo, "path": path, "commit": short,
            "part": {"from_line": start + 1, "to_line": next_line, "lines": lines},
            "text": window,
        });
        if next_line < lines {
            out["more"] = serde_json::json!({"repo": repo, "path": path, "offset": next_line});
            if !reference.trim().is_empty() {
                out["more"]["ref"] = serde_json::json!(reference.trim());
            }
        }
        if !reference.trim().is_empty() {
            out["ref"] = serde_json::json!(reference.trim());
        } else if start >= lines && lines > 0 {
            out["part"]["note"] =
                serde_json::json!(format!("offset {start} is past the end ({lines} lines)"));
        }
        if let Some(c) = changed {
            out["changed_since_earlier_read"] = serde_json::json!(c);
        }
        Ok((format!("{lines} line{}", plural(lines)), out))
    }

    /// An image file of a repository: an `L` item naming it, its image given
    /// to the model when it reads images.
    pub(super) fn github_image_file(
        &mut self,
        source: Uuid,
        repo: &str,
        commit: &str,
        path: &str,
    ) -> (String, serde_json::Value) {
        let short = commit[..commit.len().min(7)].to_string();
        let text = format!("[image file {path} in {repo} @ {short}]");
        let id = self.live_item(
            format!("github:{repo}:{path}"),
            source,
            format!("github {repo} › {path} @ {short}"),
            &text,
            "github",
        );
        let encoded: Vec<String> = path
            .split('/')
            .map(korestra_connector_http::encode_path_segment)
            .collect();
        let image = crate::live::LiveImage {
            url: format!(
                "https://raw.githubusercontent.com/{repo}/{commit}/{}",
                encoded.join("/")
            ),
            name: path.rsplit('/').next().unwrap_or(path).to_string(),
            media_type: None,
        };
        self.note_images("github", &id, std::slice::from_ref(&image), false);
        (
            "an image file".into(),
            serde_json::json!({"id": id, "repository": repo, "path": path, "commit": short,
                               "image": true}),
        )
    }

    /// The files whose text has `query`, a page at a time, in the named
    /// repository or in each of the project's — never all of GitHub.
    pub(super) async fn github_search_code(
        &mut self,
        repo: &str,
        query: &str,
        page: usize,
    ) -> Result<(String, serde_json::Value), String> {
        if query.is_empty() {
            return Err("a query is required: args {\"query\": \"<words>\"}".into());
        }
        let page = page.max(1);
        let repos = if repo.is_empty() {
            self.all_containers("github")
        } else {
            vec![self.container("github", repo)?.1]
        };
        if repos.is_empty() {
            return Err(
                "no repository to search: name one (\"repo\": \"owner/name\") or link one to \
                 the project"
                    .into(),
            );
        }
        let live = self.live_for("github").ok_or("GitHub is not available")?;
        let mut results = Vec::new();
        let mut total = 0;
        let mut more = false;
        let wide = self.wide_for("github");
        for r in repos {
            let found = live.github_search_code_page(&r, query, page).await?;
            more |= found.more;
            let paths: Vec<String> = found
                .paths
                .into_iter()
                .filter(|p| wide || self.scopes.github_allows(&r, p))
                .collect();
            total += paths.len();
            let mut one = serde_json::json!({ "repository": r, "paths": paths });
            if let Some(t) = found.total {
                one["total"] = serde_json::json!(t);
            }
            if found.more {
                one["more"] = serde_json::json!({"page": page + 1});
            }
            results.push(one);
        }
        let mut out = serde_json::json!({ "page": page, "results": results });
        if more {
            out["more"] = serde_json::json!({"query": query, "page": page + 1});
        }
        Ok((
            format!(
                "{total} file{} on page {page}{}",
                plural(total),
                if more { "; more on the next page" } else { "" }
            ),
            out,
        ))
    }

    pub(super) async fn github_recent_commits(
        &mut self,
        repo: &str,
        limit: usize,
        since: &str,
    ) -> Result<(String, serde_json::Value), String> {
        let (source, repo) = self.container("github", repo)?;
        let live = self.live_for("github").ok_or("GitHub is not available")?;
        let since = Some(since.trim()).filter(|s| !s.is_empty());
        let commits = match (
            self.wide_for("github"),
            self.scopes.github_paths(&repo).cloned(),
        ) {
            // Inside a linked path: the commits that touched it.
            (false, Some(paths)) => {
                let mut all = Vec::new();
                for p in &paths {
                    for c in live.github_commits_in(&repo, Some(p), since, limit).await? {
                        if !all.iter().any(|x: &crate::live::LiveCommit| x.sha == c.sha) {
                            all.push(c);
                        }
                    }
                }
                all.truncate(limit);
                all
            }
            _ if since.is_some() => live.github_commits_in(&repo, None, since, limit).await?,
            _ => live.github_commits(&repo, limit).await?,
        };
        let mut items = Vec::new();
        for c in commits {
            let Some(message) = Self::safe(&c.message) else {
                continue;
            };
            let short = c.sha[..c.sha.len().min(7)].to_string();
            let id = self.live_item(
                format!("github-commit:{repo}:{}", c.sha),
                source,
                format!("github {repo} › commit {short}"),
                &message,
                "github",
            );
            // A commit read whole (its diff) stays what it was read as: a
            // listing never replaces it with the message alone.
            self.records
                .entry(id.clone())
                .or_insert_with(|| LiveRecord {
                    provider: "github".into(),
                    source,
                    key: format!("github-commit:{repo}:{}", c.sha),
                    version: c.sha.clone(),
                    title: format!("{repo} commit {short}"),
                    record: serde_json::json!({
                        "kind": "commit", "repo": repo, "sha": c.sha, "message": message,
                        "author_name": c.author, "authored_at": c.date,
                    }),
                    shown: message.clone(),
                });
            items.push(serde_json::json!({
                "id": id, "sha": short, "author": c.author, "date": c.date,
                "message": truncate_chars(&message, 600),
            }));
        }
        Ok((
            format!("{} commit{}", items.len(), plural(items.len())),
            serde_json::json!({ "repository": repo, "items": items }),
        ))
    }

    /// A repository whose issues and pull requests are in reach: linked
    /// whole, or any in dynamic mode — a repository linked only by paths has
    /// none.
    pub(super) fn github_issue_repo(&self, repo: &str) -> Result<(Uuid, String), String> {
        self.whole_repo(repo, "issues and pull requests")
    }

    pub(super) async fn github_list_issues(
        &mut self,
        repo: &str,
        pulls: Option<bool>,
        state: &str,
        since: &str,
        page: usize,
    ) -> Result<(String, serde_json::Value), String> {
        let (_, repo) = self.github_issue_repo(repo)?;
        let live = self.live_for("github").ok_or("GitHub is not available")?;
        let state = match state.trim() {
            "open" | "closed" => state.trim(),
            _ => "all",
        };
        let since = Some(since.trim()).filter(|s| !s.is_empty());
        let page = page.max(1);
        let found = live.github_issues(&repo, state, since, page).await?;
        let full = found.len() >= crate::live::GITHUB_ISSUES_PAGE;
        let items: Vec<serde_json::Value> = found
            .into_iter()
            .filter(|i| pulls.is_none_or(|p| p == i.is_pull_request))
            .map(|i| {
                serde_json::json!({
                    "number": i.number,
                    "kind": if i.is_pull_request { "pull request" } else { "issue" },
                    "title": truncate_chars(&i.title, 200),
                    "state": i.state, "updated": i.updated_at, "comments": i.comments,
                    "author": i.author,
                })
            })
            .collect();
        let mut out = serde_json::json!({ "repository": repo, "items": items });
        if full {
            let mut next = serde_json::json!({"repo": repo, "page": page + 1, "state": state});
            if let Some(p) = pulls {
                next["pulls"] = serde_json::Value::Bool(p);
            }
            if let Some(s) = since {
                next["since"] = serde_json::Value::String(s.into());
            }
            out["more"] = next;
        }
        Ok((
            format!(
                "{} issue(s)/pull request(s){}",
                items.len(),
                if full { "; more remain" } else { "" }
            ),
            out,
        ))
    }

    pub(super) async fn github_read_issue(
        &mut self,
        repo: &str,
        number: Option<usize>,
        offset: usize,
    ) -> Result<(String, serde_json::Value), String> {
        let number = number.ok_or("number is required: the issue or pull request number")?;
        let (source, repo) = self.github_issue_repo(repo)?;
        let live = self.live_for("github").ok_or("GitHub is not available")?;
        let doc = live.github_issue(&repo, number as u64).await?;
        let text = Self::safe(&format!("{}\n{}", doc.title, doc.text)).ok_or_else(|| {
            format!("#{number} was withheld: it looks like it holds a credential")
        })?;
        let key = format!("github-issue:{repo}#{number}");
        let item = self.live_item(
            key.clone(),
            source,
            format!("github {repo} › #{number}"),
            &doc.text,
            "github",
        );
        let changed = self.keep_record(
            &item,
            LiveRecord {
                provider: "github".into(),
                source,
                key,
                // A new comment or review is a new revision.
                version: sha_of(&doc.record.to_string()),
                title: format!("{repo} {}", doc.title),
                record: doc.record.clone(),
                shown: text.clone(),
            },
        );
        let chars = text.chars().count();
        let (shown, part, next) = text_window(&text, offset);
        let mut out = serde_json::json!({
            "id": item, "repository": repo, "number": number, "title": doc.title,
            "part": part, "text": shown,
        });
        if let Some(next) = next {
            out["more"] = serde_json::json!({"repo": repo, "number": number, "offset": next});
        }
        if let Some(c) = changed {
            out["changed_since_earlier_read"] = serde_json::json!(c);
        }
        // Images in its body, comments and reviews, with its first part.
        if offset == 0 {
            let found = images::github_images_in(&doc.text);
            self.note_images("github", &item, &found, false);
            // …and the files it links.
            let files = source_files::github_files_in(&doc.text);
            if let Some(listed) = self.note_files("github", &item, source, &files, false) {
                out["files"] = listed;
            }
        }
        Ok((format!("{chars} characters"), out))
    }

    pub(super) async fn confluence_search(
        &mut self,
        query: &str,
        since: &str,
    ) -> Result<(String, serde_json::Value), String> {
        let since = Some(since.trim()).filter(|s| !s.is_empty());
        let live = self
            .live_for("confluence")
            .ok_or("Confluence is not available")?;
        let wide = self.wide_for("confluence");
        let spaces = self.all_containers("confluence");
        // Beyond the links (local mode, dynamic): every space the credentials
        // read. Inside them: the linked spaces, and under a linked page or
        // folder only.
        let scope = if wide {
            crate::live::ConfluenceScope::default()
        } else {
            self.scopes.confluence_scope(&spaces)
        };
        // With no words: what is under the linked pages and folders.
        if query.is_empty() && since.is_none() && scope.roots.is_empty() {
            return Err(
                "a query (or a since date) is required; an empty query lists what is under a \
                 linked page or folder"
                    .into(),
            );
        }
        let hits = if scope.roots.is_empty() && since.is_none() {
            live.confluence_search(&scope.spaces, query).await?
        } else if query.is_empty() && since.is_none() {
            // Only what is under the linked pages and folders.
            let under = crate::live::ConfluenceScope {
                spaces: vec![],
                roots: scope.roots.clone(),
            };
            live.confluence_find(&under, "", None).await?
        } else {
            live.confluence_find(&scope, query, since).await?
        };
        let pages: Vec<serde_json::Value> = hits
            .into_iter()
            .filter(|h| {
                wide || h.container.is_empty()
                    || scope
                        .spaces
                        .iter()
                        .any(|s| s.eq_ignore_ascii_case(&h.container))
                    || (!scope.roots.is_empty()
                        && self.scopes.confluence_roots(&h.container).is_some())
            })
            .filter_map(|h| {
                Some(serde_json::json!({
                    "page_id": h.id, "title": Self::safe(&h.title)?,
                    "space": h.container, "excerpt": Self::safe(&h.excerpt)?,
                }))
            })
            .collect();
        Ok((
            format!("{} page{}", pages.len(), plural(pages.len())),
            serde_json::json!({ "pages": pages }),
        ))
    }

    pub(super) async fn confluence_read_page(
        &mut self,
        id: &str,
        offset: usize,
    ) -> Result<(String, serde_json::Value), String> {
        if id.is_empty() {
            return Err("a page id is required".into());
        }
        let live = self
            .live_for("confluence")
            .ok_or("Confluence is not available")?;
        // A linked folder is not a page: say how to see inside it.
        let linked_root = !self.wide_for("confluence")
            && self
                .sources
                .iter()
                .filter(|s| s.provider == "confluence")
                .flat_map(|s| s.containers.iter())
                .filter_map(|c| self.scopes.confluence_roots(c))
                .any(|roots| roots.contains(id));
        let doc = match live.confluence_page(id).await {
            Ok(doc) => doc,
            // Not a page: a whiteboard, database or smart link reads as what
            // it is.
            Err(e) => match live.confluence_node(id).await {
                Ok(node) if !matches!(node.kind.as_str(), "page" | "folder") => {
                    return self.confluence_read_other(node).await;
                }
                _ => return Err(Self::not_a_page(id, linked_root, e)),
            },
        };
        // Checked on what came back: a page id can belong to any space the
        // credentials reach.
        let Some(mut source) = self.source_of("confluence", &doc.container) else {
            return Err(format!(
                "page {id} is outside this project's Confluence spaces"
            ));
        };
        // Inside a space linked only by a page or folder: that subtree. Past
        // it with the login of the person asking: theirs, and a failed check keeps
        // it so.
        if let Some(roots) = self.scopes.confluence_roots(&doc.container) {
            let roots: Vec<String> = roots.iter().cloned().collect();
            if !self.wide_for("confluence") {
                if !live.confluence_under(id, &roots).await? {
                    return Err(format!(
                        "page {id} is outside the linked page/folder {} of space {}",
                        roots.join(", "),
                        doc.container
                    ));
                }
            } else {
                if self.own_login("confluence")
                    && !live.confluence_under(id, &roots).await.unwrap_or(false)
                {
                    source = self.past_the_links("confluence", source);
                }
            }
        }
        let text = Self::safe(&format!("{}\n\n{}", doc.title, doc.text)).ok_or_else(|| {
            format!("page {id} was withheld: it looks like it holds a credential")
        })?;
        let chars = text.chars().count();
        let item = self.live_item(
            format!("confluence:{id}"),
            source,
            format!("confluence {} › {}", doc.container, doc.title),
            &doc.text,
            "confluence",
        );
        let record = if doc.record.is_object() {
            doc.record.clone()
        } else {
            serde_json::json!({"kind": "confluence_page", "id": id, "space_key": doc.container,
                               "title": doc.title, "body_text": doc.text})
        };
        let changed = self.keep_record(
            &item,
            LiveRecord {
                provider: "confluence".into(),
                source,
                key: format!("confluence:{}:{id}", doc.container),
                version: record
                    .get("native_version")
                    .and_then(|v| v.as_str())
                    .map(String::from)
                    .unwrap_or_else(|| sha_of(&doc.text)),
                title: doc.title.clone(),
                record,
                shown: text.clone(),
            },
        );
        let (shown, part, next) = text_window(&text, offset);
        let mut out = serde_json::json!({
            "id": item, "space": doc.container, "title": doc.title, "part": part,
            "text": shown,
        });
        if let Some(next) = next {
            out["more"] = serde_json::json!({"id": id, "offset": next});
        }
        if let Some(c) = changed {
            out["changed_since_earlier_read"] = serde_json::json!(c);
        }
        // Its image attachments, with its first part, to a model that reads
        // images.
        if offset == 0 && self.reads_images() {
            if let Ok(images) = live.images_of("confluence", id).await {
                self.note_images("confluence", &item, &images, false);
            }
        }
        // Its other attachments, listed to read with read_source_file.
        if offset == 0 && self.files_on() {
            if let Ok(files) = live.files_of("confluence", id).await {
                if let Some(listed) = self.note_files("confluence", &item, source, &files, false) {
                    out["files"] = listed;
                }
            }
        }
        Ok((format!("{chars} characters"), out))
    }

    /// Why `id` could not be read as a page, and what to do instead.
    pub(super) fn not_a_page(id: &str, linked_root: bool, e: String) -> String {
        if linked_root {
            format!(
                "{id} is a linked folder (or a page that cannot be read as one): list what is \
                 under it with confluence_list_children ({e})"
            )
        } else {
            format!(
                "{e} (a folder is not a page: list what is under it with \
                 confluence_list_children)"
            )
        }
    }

    /// A whiteboard, database or smart link: what Confluence's API gives of
    /// it, as an `L` item that can be kept — and, in words, what it does not
    /// give.
    pub(super) async fn confluence_read_other(
        &mut self,
        node: crate::live::ConfluenceNode,
    ) -> Result<(String, serde_json::Value), String> {
        let id = node.id.clone();
        let kind = node.kind.clone();
        let Some(mut source) = self.source_of("confluence", &node.space) else {
            return Err(format!(
                "{kind} {id} is outside this project's Confluence spaces (it is in {})",
                node.space
            ));
        };
        if let Some(roots) = self.scopes.confluence_roots(&node.space) {
            if !roots.contains(&id) && !node.ancestors.iter().any(|a| roots.contains(a)) {
                if !self.wide_for("confluence") {
                    return Err(format!(
                        "{kind} {id} is outside the linked page/folder {} of space {}",
                        roots.iter().cloned().collect::<Vec<_>>().join(", "),
                        node.space
                    ));
                }
                source = self.past_the_links("confluence", source);
            }
        }
        let live = self
            .live_for("confluence")
            .ok_or("Confluence is not available")?;
        let doc = live.confluence_content(&node).await?;
        let text = Self::safe(&doc.text).ok_or_else(|| {
            format!("{kind} {id} was withheld: it looks like it holds a credential")
        })?;
        let title = if doc.title.is_empty() {
            node.title.clone()
        } else {
            doc.title.clone()
        };
        let item = self.live_item(
            format!("confluence:{id}"),
            source,
            format!("confluence {} › {kind} {title}", node.space),
            &text,
            "confluence",
        );
        let record = if doc.record.is_object() {
            doc.record.clone()
        } else {
            serde_json::json!({"kind": format!("confluence_{kind}"), "id": id,
                               "space_key": node.space, "title": title, "body_text": text})
        };
        let changed = self.keep_record(
            &item,
            LiveRecord {
                provider: "confluence".into(),
                source,
                key: format!("confluence:{}:{id}", node.space),
                version: record
                    .get("native_version")
                    .and_then(|v| v.as_str())
                    .map(String::from)
                    .unwrap_or_else(|| sha_of(&text)),
                title: title.clone(),
                record,
                shown: text.clone(),
            },
        );
        let note = match kind.as_str() {
            "embed" => "a smart link: Confluence's API gives its title, who made it, when and \
                        the URL it shows — read that URL with web_fetch when it is public"
                .to_string(),
            _ => format!(
                "Confluence's API does not give a {kind}'s content (its drawing, notes or \
                 rows) — only its title, who made it, when, where it is and its link. Keep it \
                 as a reference if it matters; the owner can export it and upload the file."
            ),
        };
        let mut out = serde_json::json!({
            "id": item, "type": kind, "space": node.space, "title": title,
            "text": truncate_chars(&text, SOURCE_TEXT_CHARS), "note": note,
        });
        if let Some(c) = changed {
            out["changed_since_earlier_read"] = serde_json::json!(c);
        }
        Ok((format!("a {kind}"), out))
    }

    /// What is directly under a page or folder, one page of results at a
    /// time — how an agent walks a linked folder to the last page.
    /// Scope is checked on the
    /// node itself before anything under it is listed.
    pub(super) async fn confluence_list_children(
        &mut self,
        id: &str,
        cursor: &str,
    ) -> Result<(String, serde_json::Value), String> {
        let id = id.trim();
        if id.is_empty() {
            return Err("a page or folder id is required".into());
        }
        let live = self
            .live_for("confluence")
            .ok_or("Confluence is not available")?;
        let node = live.confluence_node(id).await?;
        if self.source_of("confluence", &node.space).is_none() {
            return Err(format!(
                "{id} is outside this project's Confluence spaces (it is in {})",
                node.space
            ));
        }
        if !self.wide_for("confluence") {
            if let Some(roots) = self.scopes.confluence_roots(&node.space) {
                if !roots.contains(id) && !node.ancestors.iter().any(|a| roots.contains(a)) {
                    return Err(format!(
                        "{id} is outside the linked page/folder {} of space {}",
                        roots.iter().cloned().collect::<Vec<_>>().join(", "),
                        node.space
                    ));
                }
            }
        }
        self.looked.push(("confluence_tree", id.to_string()));
        let cursor = Some(cursor.trim()).filter(|c| !c.is_empty());
        let found = live.confluence_children(&node, cursor).await?;
        let children: Vec<serde_json::Value> = found
            .children
            .iter()
            .filter_map(|c| {
                Some(serde_json::json!({
                    "id": c.id, "type": c.kind, "title": Self::safe(&c.title)?,
                }))
            })
            .collect();
        let n = children.len();
        let mut out = serde_json::json!({
            "id": id, "type": node.kind, "title": Self::safe(&node.title),
            "space": node.space, "children": children,
        });
        if let Some(next) = found.next {
            out["more"] = serde_json::json!([{ "id": id, "cursor": next }]);
        }
        Ok((
            format!(
                "{n} item{} under {} {id}{}",
                plural(n),
                node.kind,
                if out.get("more").is_some() {
                    ", more"
                } else {
                    ""
                }
            ),
            out,
        ))
    }

    pub(super) async fn jira_search(
        &mut self,
        query: &str,
        since: &str,
        jql: &str,
    ) -> Result<(String, serde_json::Value), String> {
        let since = Some(since.trim()).filter(|s| !s.is_empty());
        let jql = Some(jql.trim()).filter(|j| !j.is_empty());
        let live = self.live_for("jira").ok_or("Jira is not available")?;
        let wide = self.wide_for("jira");
        // Beyond the links: every project the credentials read. Inside them:
        // the linked projects, a linked issue with its child issues, and the
        // linked filters.
        let scope = self.jira_scope_now(live).await?;
        if query.is_empty() && since.is_none() && jql.is_none() && scope.filters.is_empty() {
            return Err("a query, a jql or a since date is required".into());
        }
        // Any JQL (filters, components, versions, sprints…) is AND-ed with
        // the scope; the JQL then holds the scope itself.
        let by_jql = jql.is_some() || !scope.filters.is_empty();
        if let Some(j) = jql {
            self.looked.push(("jira_jql", j.to_string()));
        }
        let hits = if by_jql {
            let full = crate::live::jira_query(&scope, query, since, jql);
            live.jira_jql_search(&full, 20).await?
        } else if scope.issues.is_empty() && since.is_none() {
            live.jira_search(&scope.projects, query).await?
        } else {
            live.jira_find(&scope, query, since).await?
        };
        let issues: Vec<serde_json::Value> = hits
            .into_iter()
            .filter(|h| {
                wide || by_jql
                    || scope
                        .projects
                        .iter()
                        .any(|p| p.eq_ignore_ascii_case(&h.container))
                    || (!scope.issues.is_empty() && self.scopes.jira_issues(&h.container).is_some())
            })
            .filter_map(|h| {
                Some(serde_json::json!({
                    "key": h.id, "summary": Self::safe(&h.title)?, "status": h.excerpt,
                }))
            })
            .collect();
        Ok((
            format!("{} issue{}", issues.len(), plural(issues.len())),
            serde_json::json!({ "issues": issues }),
        ))
    }

    /// A Jira board's definition — where it lives, its saved filter's JQL,
    /// its sub-query and columns — never its issues.
    /// Local mode: any
    /// board the owner's token reads; shared mode: a linked board or one in
    /// a linked project.
    pub(super) async fn jira_read_board(
        &mut self,
        id: &str,
    ) -> Result<(String, serde_json::Value), String> {
        let id = id.trim().trim_start_matches('#');
        if id.is_empty() || !id.chars().all(|c| c.is_ascii_digit()) {
            return Err(format!(
                "{id:?} is not a board id: the number in a board's link (…/boards/236)"
            ));
        }
        let live = self.live_for("jira").ok_or("Jira is not available")?;
        let board = live.jira_board(id).await?;
        self.looked.push(("jira_board", id.to_string()));
        let local = self.turn.scope.is_none();
        let linked = self
            .scopes
            .jira_scope(&self.all_containers("jira"))
            .filters
            .iter()
            .any(|f| f.strip_prefix("board:") == Some(id));
        let project_source = self
            .sources
            .iter()
            .find(|s| s.provider == "jira" && !s.own)
            .map(|s| s.id);
        let source = linked
            .then_some(project_source)
            .flatten()
            .or_else(|| {
                self.source_of("jira", &board.project_key).map(|s| {
                    if self.scopes.jira_issues(&board.project_key).is_some() {
                        self.past_the_links("jira", s)
                    } else {
                        s
                    }
                })
            })
            .or_else(|| {
                (local || linked)
                    .then(|| self.sources.iter().find(|s| s.provider == "jira"))
                    .flatten()
                    .map(|s| s.id)
            })
            .ok_or_else(|| {
                format!(
                    "board {id} is in Jira project {} — not one of the project's linked Jira \
                     projects or boards",
                    board.project_key
                )
            })?;
        let mut text = format!(
            "Jira board {} \"{}\" ({})\nProject: {}{}\n",
            board.id,
            board.name,
            board.kind,
            board.project_key,
            if board.project_name.is_empty() {
                String::new()
            } else {
                format!(" ({})", board.project_name)
            }
        );
        if board.filter_id.is_empty() {
            text.push_str("Saved filter: not given by Jira\n");
        } else {
            text.push_str(&format!(
                "Saved filter {} \"{}\"{}\nJQL: {}\n",
                board.filter_id,
                board.filter_name,
                if board.filter_owner.is_empty() {
                    String::new()
                } else {
                    format!(" (owner {})", board.filter_owner)
                },
                if board.jql.is_empty() {
                    "not readable with these credentials"
                } else {
                    &board.jql
                }
            ));
        }
        if !board.sub_query.is_empty() {
            text.push_str(&format!("Sub-query: {}\n", board.sub_query));
        }
        if !board.columns.is_empty() {
            text.push_str("Columns:\n");
            for (name, statuses) in &board.columns {
                text.push_str(&format!("- {name}: {}\n", statuses.join(", ")));
            }
        }
        if !board.filter_id.is_empty() {
            text.push_str(&format!(
                "(Its issues: jira_search {{\"jql\": \"filter = {}\"}} — inside the project's \
                 links when {product_name} looks only there.)\n",
                board.filter_id,
                product_name = korestra_domain::PRODUCT
            ));
        }
        let key = format!("jira-board:{id}");
        let locator = format!("jira › board {id} {}", board.name);
        let record = serde_json::json!({
            "kind": "jira_board", "id": board.id, "title": board.name, "project": board.project_key,
            "filter_id": board.filter_id, "jql": board.jql, "text": text,
        });
        let live_id = self.live_item(key.clone(), source, locator, &text, "jira");
        let changed = self.keep_record(
            &live_id,
            LiveRecord {
                provider: "jira".into(),
                source,
                key,
                version: sha_of(&record.to_string()),
                title: format!("Jira board {}", board.name),
                record,
                shown: text.clone(),
            },
        );
        let mut out = serde_json::json!({"id": live_id, "title": board.name, "text": text});
        if let Some(c) = changed {
            out["changed_since_earlier_read"] = serde_json::json!(c);
        }
        Ok(("1 board".into(), out))
    }

    pub(super) async fn jira_read_issue(
        &mut self,
        key: &str,
        offset: usize,
    ) -> Result<(String, serde_json::Value), String> {
        let key = key.trim().to_uppercase();
        let project = key.split('-').next().unwrap_or("");
        // Refused before the request when the key names another project…
        if self.source_of("jira", project).is_none() {
            return Err(format!("{key} is outside this project's Jira projects"));
        }
        let live = self.live_for("jira").ok_or("Jira is not available")?;
        // …or, inside linked filters, an issue none of them matches…
        if !self.wide_for("jira")
            && self.scopes.has_jira_filters()
            && !self.scopes.jira_project_whole(project)
            && self.scopes.jira_issues(project).is_none()
        {
            let scope = self.jira_scope_now(live).await?;
            let filters = scope
                .filters
                .iter()
                .map(|f| format!("({f})"))
                .collect::<Vec<_>>()
                .join(" OR ");
            if !live.jira_matches(&key, &filters).await? {
                return Err(format!(
                    "{key} is outside the linked Jira filter(s) {}",
                    scope.filters.join("; ")
                ));
            }
        }
        // …or, in a project linked only by issues, another issue.
        if !self.wide_for("jira") {
            if let Some(issues) = self.scopes.jira_issues(project) {
                let issues: Vec<String> = issues.iter().cloned().collect();
                if !issues.contains(&key) && !live.jira_under(&key, &issues).await? {
                    return Err(format!(
                        "{key} is outside the linked issue(s) {} and their child issues",
                        issues.join(", ")
                    ));
                }
            }
        }
        let doc = live.jira_issue(&key).await?;
        // …and again on what came back (moved issues keep old keys).
        let Some(source) = self.source_of("jira", &doc.container) else {
            return Err(format!("{key} is outside this project's Jira projects"));
        };
        let source = self.jira_source_for(live, &key, source).await;
        let text = Self::safe(&format!("{}\n{}", doc.title, doc.text))
            .ok_or_else(|| format!("{key} was withheld: it looks like it holds a credential"))?;
        let chars = text.chars().count();
        let item = self.live_item(
            format!("jira:{key}"),
            source,
            format!("jira {}", doc.title),
            &doc.text,
            "jira",
        );
        let record = if doc.record.is_object() {
            doc.record.clone()
        } else {
            serde_json::json!({"kind": "jira_issue", "key": key, "project": doc.container,
                               "summary": doc.title, "description_text": doc.text})
        };
        let changed = self.keep_record(
            &item,
            LiveRecord {
                provider: "jira".into(),
                source,
                key: format!("jira:{key}"),
                version: record
                    .get("native_version")
                    .and_then(|v| v.as_str())
                    .map(String::from)
                    .unwrap_or_else(|| sha_of(&doc.text)),
                title: doc.title.clone(),
                record,
                shown: text.clone(),
            },
        );
        let (shown, part, next) = text_window(&text, offset);
        let mut out = serde_json::json!({
            "id": item, "key": key, "title": doc.title, "part": part, "text": shown,
        });
        if let Some(next) = next {
            out["more"] = serde_json::json!({"key": key, "offset": next});
        }
        if let Some(c) = changed {
            out["changed_since_earlier_read"] = serde_json::json!(c);
        }
        // Its image attachments, with its first part, to a model that reads
        // images.
        if offset == 0 && self.reads_images() {
            if let Ok(images) = live.images_of("jira", &key).await {
                self.note_images("jira", &item, &images, false);
            }
        }
        // Its other attachments, listed to read with read_source_file.
        if offset == 0 && self.files_on() {
            if let Ok(files) = live.files_of("jira", &key).await {
                if let Some(listed) = self.note_files("jira", &item, source, &files, false) {
                    out["files"] = listed;
                }
            }
        }
        Ok((format!("{chars} characters"), out))
    }

    pub(super) async fn slack_read_channel(
        &mut self,
        channel: &str,
        query: &str,
        limit: usize,
        before: &str,
        changed_since: &str,
    ) -> Result<(String, serde_json::Value), String> {
        let channel = channel.trim().trim_start_matches('#');
        let changed_since = parse_slack_since(changed_since)?;
        let targets: Vec<(Uuid, String, bool)> = if channel.is_empty() {
            let live = self.live_for("slack").ok_or("Slack is not available")?;
            let named: Vec<(Uuid, String, bool)> = self
                .sources
                .iter()
                .filter(|s| s.provider == "slack" && Self::usable(s, live))
                .flat_map(|s| {
                    s.containers
                        .iter()
                        .map(move |c| (s.id, c.clone(), s.slack_user))
                })
                .collect();
            if named.is_empty() {
                return Err(
                    "name a conversation (find it with slack_list_conversations or slack_search)"
                        .into(),
                );
            }
            named
                .into_iter()
                .map(|(s, c, as_user)| {
                    let s = if self.scopes.slack_threads(&c).is_some() {
                        self.past_the_links("slack", s)
                    } else {
                        s
                    };
                    (s, c, as_user)
                })
                .collect()
        } else {
            let (source, as_user) = self.slack_access(channel).await?;
            vec![(source, channel.to_string(), as_user)]
        };
        // A channel linked only by a message is that message's thread.
        if !self.wide_for("slack") {
            if let Some((_, ch, _)) = targets
                .iter()
                .find(|(_, ch, _)| self.scopes.slack_threads(ch).is_some())
            {
                let threads = self.scopes.slack_threads(ch).cloned().unwrap_or_default();
                return Err(format!(
                    "only the linked thread(s) of {ch} may be read: use slack_read_thread with ts {}",
                    threads.into_iter().collect::<Vec<_>>().join(" or ")
                ));
            }
        }
        let before = Some(before.trim()).filter(|b| !b.is_empty());
        if before.is_some() && targets.len() != 1 {
            return Err("\"before\" continues one conversation: name its channel too".into());
        }
        let live = self.live_for("slack").ok_or("Slack is not available")?;
        let weights = query_weights(query, &self.project_name);
        let mut items = Vec::new();
        let mut more = Vec::new();
        let mut chars = 0;
        let mut full = false;
        for (source, ch, as_user) in targets {
            if full {
                // Not read at all: the next page is its newest messages.
                more.push(serde_json::json!({ "channel": ch, "limit": limit }));
                continue;
            }
            // A person's turn reads no DM a personal source names (one asked
            // for by id was refused already; its kind is known).
            if !self.slack_dms
                && (ch.starts_with('D')
                    || (as_user
                        && matches!(
                            self.slack_kind(&ch, true).await.as_deref(),
                            Ok("im" | "mpim") | Err(_)
                        )))
            {
                continue;
            }
            self.note_slack_kind(&ch, as_user).await;
            let (messages, older, as_user) = slack_read_either(
                live,
                &ch,
                limit,
                before,
                changed_since,
                as_user,
                self.wide_for("slack"),
            )
            .await?;
            let names = self.slack_names(as_user).await;
            let label = self.slack_label(&ch, as_user).await;
            // The oldest message handled: the next page starts below it.
            let mut handled: Option<String> = None;
            for m in messages {
                if !query.is_empty() && score(&m.text, &weights) == 0 {
                    handled = Some(m.ts.clone());
                    continue;
                }
                match self.slack_item(source, (&ch, &label), &m, &names, &mut chars, as_user) {
                    Some(item) => items.push(item),
                    // This one did not fit: the next page starts with it —
                    // unless nothing fit at all, which would never move on.
                    None if chars > SOURCE_TEXT_CHARS && !items.is_empty() => {
                        full = true;
                        break;
                    }
                    None => {}
                }
                handled = Some(m.ts.clone());
            }
            let next = if full {
                handled.or_else(|| before.map(String::from))
            } else {
                older
            };
            if full || next.is_some() {
                let mut page = serde_json::json!({ "channel": ch, "limit": limit });
                if let Some(b) = next {
                    page["before"] = serde_json::Value::String(b);
                }
                if !query.is_empty() {
                    page["query"] = serde_json::Value::String(query.to_string());
                }
                if let Some(since) = changed_since {
                    page["changed_since"] = serde_json::json!(format!("{since:.6}"));
                }
                more.push(page);
            }
        }
        let mut out = serde_json::json!({ "messages": items });
        if !more.is_empty() {
            out["more"] = serde_json::Value::Array(more);
        }
        Ok((
            format!(
                "{} message{}{}",
                items.len(),
                plural(items.len()),
                if out.get("more").is_some() {
                    "; older ones remain"
                } else {
                    ""
                }
            ),
            out,
        ))
    }

    /// One Slack message handed to the model as an L item, or `None` when
    /// nothing readable is left after withholding.
    pub(super) fn slack_item(
        &mut self,
        source: Uuid,
        (channel, label): (&str, &str),
        m: &crate::live::LiveMessage,
        names: &BTreeMap<String, String>,
        chars: &mut usize,
        as_user: bool,
    ) -> Option<serde_json::Value> {
        // A shared image is part of what the message says.
        let mut said = m.text.clone();
        for image in &m.images {
            if !said.is_empty() {
                said.push('\n');
            }
            said.push_str(&format!("[image: {}]", image.name));
        }
        // So are its files.
        for file in &m.files {
            if !said.is_empty() {
                said.push('\n');
            }
            said.push_str(&format!("[file: {}]", file.name));
        }
        let text = Self::safe(&said)?;
        if text
            .lines()
            .all(|l| l.trim().is_empty() || l.contains("[line withheld"))
        {
            return None;
        }
        *chars += text.chars().count();
        if *chars > SOURCE_TEXT_CHARS {
            return None;
        }
        let who = names
            .get(&m.user)
            .cloned()
            .unwrap_or_else(|| m.user.clone());
        let source_name = self
            .sources
            .iter()
            .find(|s| s.id == source)
            .map(|s| s.name.clone())
            .unwrap_or_default();
        let id = self.live_item(
            format!("slack:{channel}:{}", m.ts),
            source,
            // Named for a person: the channel and when, not ids.
            if source_name.is_empty() || source_name.contains(channel) {
                format!("slack › {}", slack_title(label, &m.ts))
            } else {
                format!("slack {source_name} › {}", slack_title(label, &m.ts))
            },
            &text,
            "slack",
        );
        let kind = self.slack_kinds.get(channel).cloned();
        let changed = self.keep_record(
            &id,
            LiveRecord {
                provider: "slack".into(),
                source,
                key: format!("slack:{channel}:{}", m.ts),
                version: sha_of(&text),
                title: slack_title(label, &m.ts),
                record: serde_json::json!({
                    "kind": "slack_message", "channel": channel, "channel_name": label,
                    "ts": m.ts, "thread_ts": m.thread_ts, "user": m.user, "user_name": who,
                    "text": text,
                    "is_thread_reply": m.thread_ts.as_deref().is_some_and(|t| t != m.ts),
                    "edited_at": m.edited_at.as_deref().and_then(slack_ts_time),
                    "conversation_kind": kind,
                }),
                shown: text.clone(),
            },
        );
        let mut item = serde_json::json!({
            "id": id, "channel": channel, "conversation": label, "ts": m.ts,
            "user": who, "thread_ts": m.thread_ts, "text": text,
        });
        // A message people changed after posting says so: what it says now
        // replaces what an earlier read of it said.
        if let Some(t) = m.edited_at.as_deref().and_then(slack_ts_time) {
            item["edited_at"] = serde_json::json!(t);
        }
        if let Some(t) = m.latest_reply.as_deref().and_then(slack_ts_time) {
            item["latest_reply_at"] = serde_json::json!(t);
        }
        if let Some(c) = changed {
            item["changed_since_earlier_read"] = serde_json::json!(c);
        }
        self.note_images("slack", &id, &m.images, as_user);
        if let Some(files) = self.note_files("slack", &id, source, &m.files, as_user) {
            item["files"] = files;
        }
        Some(item)
    }

    pub(super) async fn slack_read_thread(
        &mut self,
        channel: &str,
        ts: &str,
        after: &str,
    ) -> Result<(String, serde_json::Value), String> {
        let channel = channel.trim().trim_start_matches('#');
        if channel.is_empty() || ts.is_empty() {
            return Err("a conversation id and a thread ts are required".into());
        }
        let (source, as_user) = self.slack_access(channel).await?;
        let source = self.slack_source_for(source, channel, ts.trim());
        if !self.wide_for("slack") {
            if let Some(threads) = self.scopes.slack_threads(channel) {
                if !threads.contains(ts.trim()) {
                    return Err(format!(
                        "thread {ts} is outside the linked thread(s) of {channel}: {}",
                        threads.iter().cloned().collect::<Vec<_>>().join(", ")
                    ));
                }
            }
        }
        let after = Some(after.trim()).filter(|a| !a.is_empty());
        self.note_slack_kind(channel, as_user).await;
        let live = self.live_for("slack").ok_or("Slack is not available")?;
        let (messages, later, as_user) = match live.slack_thread(channel, ts, after, as_user).await
        {
            Ok((m, l)) => (m, l, as_user),
            Err(e) if as_user && self.wide_for("slack") && live.available("slack") => {
                match live.slack_thread(channel, ts, after, false).await {
                    Ok((m, l)) => (m, l, false),
                    Err(_) => return Err(e),
                }
            }
            Err(e) => return Err(e),
        };
        let names = self.slack_names(as_user).await;
        let label = self.slack_label(channel, as_user).await;
        let mut chars = 0;
        let mut items = Vec::new();
        // The newest message handled: the next page starts after it.
        let mut handled: Option<String> = None;
        let mut full = false;
        for m in &messages {
            match self.slack_item(source, (channel, &label), m, &names, &mut chars, as_user) {
                Some(item) => items.push(item),
                None if chars > SOURCE_TEXT_CHARS && !items.is_empty() => {
                    full = true;
                    break;
                }
                None => {}
            }
            handled = Some(m.ts.clone());
        }
        let next = if full {
            handled.or_else(|| after.map(String::from))
        } else {
            later
        };
        let mut out = serde_json::json!({ "messages": items });
        if full || next.is_some() {
            let mut page = serde_json::json!({ "channel": channel, "ts": ts });
            if let Some(a) = next {
                page["after"] = serde_json::Value::String(a);
            }
            out["more"] = serde_json::json!([page]);
        }
        Ok((
            format!(
                "{} message{}{}",
                items.len(),
                plural(items.len()),
                if out.get("more").is_some() {
                    "; later replies remain"
                } else {
                    ""
                }
            ),
            out,
        ))
    }

    pub(super) async fn slack_search(
        &mut self,
        query: &str,
        page: usize,
    ) -> Result<(String, serde_json::Value), String> {
        if query.is_empty() {
            return Err("a query is required: args {\"query\": \"<words>\"}".into());
        }
        if page > crate::live::SLACK_SEARCH_MAX_PAGE {
            return Err(format!(
                "Slack serves no search page past {}: narrow the query instead",
                crate::live::SLACK_SEARCH_MAX_PAGE
            ));
        }
        let (source, include_dms, only) = self
            .user_slack()
            .ok_or("Slack search needs a personal token")?;
        let live = self.live_for("slack").ok_or("Slack is not available")?;
        let found = live.slack_search(query, page.max(1)).await?;
        let (page, pages, total) = (found.page, found.pages, found.total);
        let on_page = found.hits.len();
        let mut items = Vec::new();
        let mut chars = 0;
        let mut not_shown = 0;
        for h in found.hits {
            if !slack_in_reach(
                &only,
                include_dms,
                self.wide_for("slack"),
                &h.channel,
                &h.kind,
            ) || (!self.slack_dms && matches!(h.kind.as_str(), "im" | "mpim"))
            {
                continue;
            }
            // What a kept message is recorded as (a DM is known as one).
            self.slack_kinds
                .entry(h.channel.clone())
                .or_insert_with(|| h.kind.clone());
            if chars > SOURCE_TEXT_CHARS {
                not_shown += 1;
                continue;
            }
            let m = crate::live::LiveMessage {
                ts: h.ts.clone(),
                user: h.user.clone(),
                text: h.text.clone(),
                ..Default::default()
            };
            if let Some(mut item) = self.slack_item(
                self.slack_source_for(source, &h.channel, &h.ts),
                (&h.channel, &h.label),
                &m,
                &BTreeMap::new(),
                &mut chars,
                true,
            ) {
                item["kind"] = serde_json::Value::String(h.kind.clone());
                items.push(item);
            } else if chars > SOURCE_TEXT_CHARS {
                not_shown += 1;
            }
        }
        let mut out = serde_json::json!({
            "messages": items, "page": page, "pages": pages, "total": total,
        });
        if not_shown > 0 {
            // Slack's pages are fixed; what did not fit is said, not hidden.
            out["not_shown"] = serde_json::json!(format!(
                "{not_shown} of this page's {on_page} hits did not fit; search with narrower words"
            ));
        }
        if page < pages {
            out["more"] = serde_json::json!([{ "query": query, "page": page + 1 }]);
        }
        Ok((
            format!(
                "{} message{} (page {page} of {pages})",
                items.len(),
                plural(items.len())
            ),
            out,
        ))
    }

    pub(super) async fn slack_list_conversations(
        &mut self,
        filter: &str,
        offset: usize,
    ) -> Result<(String, serde_json::Value), String> {
        let wide = self.wide_for("slack");
        let personal = self.user_slack();
        if personal.is_none() && !wide {
            return Err("listing conversations needs a personal token".into());
        }
        let (include_dms, only) = personal
            .map(|(_, dms, only)| (dms, only))
            .unwrap_or((false, Vec::new()));
        let live = self.live_for("slack").ok_or("Slack is not available")?;
        let filter = filter.to_lowercase();
        // Looking everywhere: every conversation the token can see, not only
        // those it is a member of.
        let (conversations, left_out) = if wide {
            live.slack_all_conversations(include_dms || self.user_slack().is_some())
                .await?
        } else {
            (live.slack_conversations(include_dms).await?, None)
        };
        for c in &conversations {
            self.slack_kinds
                .entry(c.id.clone())
                .or_insert_with(|| c.kind.clone());
        }
        let list: Vec<serde_json::Value> = conversations
            .into_iter()
            .filter(|c| slack_in_reach(&only, include_dms, wide, &c.id, &c.kind))
            .filter(|c| self.slack_dms || !matches!(c.kind.as_str(), "im" | "mpim"))
            .filter(|c| c.label.to_lowercase().contains(&filter))
            .map(|c| {
                serde_json::json!({
                    "id": c.id, "name": c.label, "kind": c.kind, "member": c.is_member,
                })
            })
            .collect();
        let total = list.len();
        let page: Vec<serde_json::Value> = list
            .into_iter()
            .skip(offset)
            .take(SLACK_CONVERSATIONS_PAGE)
            .collect();
        let shown = page.len();
        let mut out = serde_json::json!({
            "conversations": page, "total": total, "offset": offset,
        });
        if let Some(note) = left_out {
            out["not_listed"] = serde_json::json!(format!(
                "{note}; a channel not listed can still be read by its id, and slack_search finds messages in all of them"
            ));
        }
        if offset + shown < total {
            let mut next = serde_json::json!({ "offset": offset + shown });
            if !filter.is_empty() {
                next["filter"] = serde_json::Value::String(filter.clone());
            }
            out["more"] = serde_json::json!([next]);
        }
        Ok((
            format!("{shown} of {total} conversation{}", plural(total)),
            out,
        ))
    }

    pub(super) async fn project_overview(
        &mut self,
    ) -> Result<Result<(String, serde_json::Value), String>, ChatError> {
        let mut tx = self.turn.pool.begin().await?;
        korestra_storage::policy::apply_scope(&mut tx, self.turn.scope.as_ref()).await?;
        let rows = sqlx::query(
            r#"
            SELECT s.provider, s.name, count(r.id) AS items
              FROM sources s
              LEFT JOIN source_revisions r ON r.tenant_id = s.tenant_id
                   AND r.project_id = s.project_id AND r.source_id = s.id
             WHERE s.tenant_id = $1 AND s.project_id = $2
               AND (NOT korestra_scope_enforced() OR s.id = ANY (korestra_source_scope()))
             GROUP BY s.provider, s.name
             ORDER BY s.provider, s.name
            "#,
        )
        .bind(self.turn.context.tenant_id.as_uuid())
        .bind(self.turn.project.as_uuid())
        .fetch_all(&mut *tx)
        .await?;
        drop(tx);
        let sources: Vec<serde_json::Value> = rows
            .iter()
            .map(|r| {
                serde_json::json!({
                    "provider": r.get::<String, _>("provider"),
                    "name": r.get::<String, _>("name"),
                    "collected_items": r.get::<i64, _>("items"),
                })
            })
            .collect();
        let mut q = AnswerQuery::new(self.turn.context, self.turn.project, "");
        q.include_pending = false;
        let approved = self.answers.deliverable_count(&q).await?;
        Ok(Ok((
            "overview".into(),
            serde_json::json!({
                "project": self.project_name,
                "sources": sources,
                "approved_memory_items": approved,
            }),
        )))
    }
}
