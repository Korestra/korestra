// SPDX-License-Identifier: Apache-2.0
//! Live, read-only access to a project's sources for the chat agent.
//!
//! This module only talks to the providers. It decides nothing about who may
//! read what: the agent (`chat.rs`) checks every request against the source's
//! configured boundary and the caller's scope, before the call and again on
//! what comes back. A trait, so tests can stand in for the providers without
//! weakening those checks.

use std::collections::BTreeMap;

use async_trait::async_trait;
use korestra_domain::TenantId;
use serde_json::Value;

/// A repository listing at one commit of the default branch.
#[derive(Debug, Clone)]
pub struct GithubTree {
    pub commit: String,
    pub paths: Vec<String>,
    pub truncated: bool,
}

/// An issue or pull request in a listing: a pointer to read.
#[derive(Debug, Clone)]
pub struct LiveIssue {
    pub number: u64,
    pub title: String,
    pub state: String,
    pub is_pull_request: bool,
    pub updated_at: String,
    pub comments: u64,
    pub author: Option<String>,
}

/// A commit read whole: its files with their diffs, and the checks on it.
#[derive(Debug, Clone)]
pub struct GithubCommitRead {
    pub commit: korestra_connector_github::CommitObservation,
    pub checks: Vec<korestra_connector_github::CheckRun>,
    /// Parts this token may not read (`checks: …`).
    pub unreadable: Vec<String>,
}

/// Issues and pull requests listed per `github_list_issues` call.
pub const GITHUB_ISSUES_PAGE: usize = 30;

/// Paths one page of a code search gives.
pub const GITHUB_CODE_PAGE: usize = 20;

/// One page of a code search: the matching paths, how many match in all
/// when the index says it, and whether a next page has more.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CodePage {
    pub paths: Vec<String>,
    pub total: Option<u64>,
    pub more: bool,
}

#[derive(Debug, Clone)]
pub struct LiveCommit {
    pub sha: String,
    pub message: String,
    pub author: String,
    pub date: String,
}

/// A search hit: a pointer to read, not content.
#[derive(Debug, Clone)]
pub struct LiveHit {
    pub id: String,
    pub title: String,
    /// Space key or project key the hit belongs to, as the provider says.
    pub container: String,
    pub excerpt: String,
}

/// A Google Drive file read whole.
#[derive(Debug, Clone, Default)]
pub struct DriveRead {
    pub file: korestra_connector_google::DriveFile,
    /// The text read out of it; empty when it has none.
    pub text: String,
    /// What to know about the text (cut, scanned, not readable).
    pub note: Option<String>,
    pub comments: Vec<korestra_connector_google::DriveComment>,
    pub revisions: Vec<korestra_connector_google::DriveRevision>,
    /// A spreadsheet's sheets, when the file is one. Empty otherwise.
    pub sheets: Vec<korestra_attachments::SheetGrid>,
    /// A file with no text that a model may look at instead — a picture, a
    /// drawing, a recording, a video, a scan: its kind, media type and the
    /// bytes to show.
    pub media: Option<(korestra_model::MediaKind, String, Vec<u8>)>,
}

/// Google Drive files listed per call.
pub const DRIVE_PAGE: usize = 25;
/// Google Chat messages read per call, at most.
pub const GCHAT_PAGE: usize = 50;

/// One document read live: a page or an issue.
#[derive(Debug, Clone, Default)]
pub struct LiveDoc {
    /// Space key or project key the document belongs to, as the provider says.
    pub container: String,
    pub title: String,
    pub text: String,
    /// The item as the collector records it (`confluence_page`, `jira_issue`),
    /// with its people and times — what is stored when the project agent
    /// keeps it as a reference. `Null` when the
    /// provider gave only text.
    pub record: Value,
}

/// Where a Confluence search may look:
/// whole spaces, and pages or folders with everything under them. Both
/// empty: everywhere the credential reads.
#[derive(Debug, Clone, Default)]
pub struct ConfluenceScope {
    pub spaces: Vec<String>,
    pub roots: Vec<String>,
}

/// A Jira board as its configuration says: never its issues.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct JiraBoard {
    pub id: String,
    pub name: String,
    /// `scrum` | `kanban` | `simple`
    pub kind: String,
    pub project_key: String,
    pub project_name: String,
    pub filter_id: String,
    pub filter_name: String,
    pub filter_owner: String,
    pub jql: String,
    /// A kanban board's sub-filter ("fixVersion in unreleasedVersions()").
    pub sub_query: String,
    /// Each column with the names of the statuses in it.
    pub columns: Vec<(String, Vec<String>)>,
}

/// Where a Jira search may look: whole projects, issues with their child
/// issues, and linked filters (JQL: `filter = 10001`, a search's JQL). All
/// empty: everywhere the credential reads.
#[derive(Debug, Clone, Default)]
pub struct JiraScope {
    pub projects: Vec<String>,
    pub issues: Vec<String>,
    pub filters: Vec<String>,
}

/// The JQL of one Jira search:
/// the scope's places OR-ed, AND the person's or agent's JQL
/// (its `ORDER BY` kept at the end), AND the words, AND the date.
pub fn jira_query(
    scope: &JiraScope,
    query: &str,
    since: Option<&str>,
    jql: Option<&str>,
) -> String {
    let mut place = Vec::new();
    if !scope.projects.is_empty() {
        place.push(format!("project in ({})", in_list(&scope.projects)));
    }
    if !scope.issues.is_empty() {
        let keys = in_list(&scope.issues);
        place.push(format!("key in ({keys})"));
        place.push(format!("parent in ({keys})"));
    }
    // A linked search keeps its ORDER BY; inside parentheses it is not JQL.
    for f in scope.filters.iter().map(|f| without_order(f)) {
        if !f.is_empty() {
            place.push(format!("({f})"));
        }
    }
    let mut clauses = Vec::new();
    if !place.is_empty() {
        clauses.push(format!("({})", place.join(" OR ")));
    }
    let (filter, order) = split_order(jql.unwrap_or(""));
    if !filter.is_empty() {
        clauses.push(format!("({filter})"));
    }
    if !query.trim().is_empty() {
        clauses.push(format!("text ~ \"{}\"", quoted(query)));
    }
    if let Some(day) = since.and_then(cql_day) {
        clauses.push(format!("updated >= \"{day}\""));
    }
    let order = if order.is_empty() {
        "ORDER BY updated DESC".to_string()
    } else {
        // "ORDER BY" as the person wrote it, in upper case.
        format!("ORDER BY {}", order[8..].trim())
    };
    format!("{} {order}", clauses.join(" AND "))
        .trim()
        .to_string()
}

/// A JQL query as a condition, and its own `ORDER BY …` (empty when it has
/// none). Every ORDER BY is taken out, to the parenthesis that closes its
/// group — joined filters `(a ORDER BY x) OR (b)` carry one each — and only
/// one outside all parentheses is the query's order. An ORDER BY inside a
/// quoted value is words: `summary ~ "order by"`.
fn split_order(jql: &str) -> (String, String) {
    let lower = jql.to_ascii_lowercase();
    let mut condition = String::with_capacity(jql.len());
    let mut order = String::new();
    let mut quote: Option<char> = None;
    let mut escaped = false;
    let mut depth = 0usize;
    // The depth of the ORDER BY clause being taken out.
    let mut skipping: Option<usize> = None;
    let mut prev = ' ';
    for (i, c) in jql.char_indices() {
        let starts_order = quote.is_none()
            && skipping.is_none()
            && (prev.is_whitespace() || prev == ')')
            && lower[i..].starts_with("order by");
        if starts_order {
            skipping = Some(depth);
            condition.truncate(condition.trim_end().len());
        }
        match (quote, c) {
            (Some(_), _) if escaped => escaped = false,
            (Some(_), '\\') => escaped = true,
            (Some(q), _) if c == q => quote = None,
            (Some(_), _) => {}
            (None, '"' | '\'') => quote = Some(c),
            (None, '(') => depth += 1,
            (None, ')') => {
                if skipping == Some(depth) {
                    skipping = None;
                }
                depth = depth.saturating_sub(1);
            }
            _ => {}
        }
        match skipping {
            Some(0) => order.push(c),
            Some(_) => {}
            None => condition.push(c),
        }
        prev = c;
    }
    (condition.trim().to_string(), order.trim().to_string())
}

/// Whether one issue is inside linked filters: `key = … AND (filters)`.
fn jira_match_query(key: &str, jql: &str) -> String {
    format!("key = \"{}\" AND ({})", quoted(key), without_order(jql))
}

/// JQL without any ORDER BY, to sit inside a larger query.
fn without_order(jql: &str) -> String {
    split_order(jql).0
}

#[derive(Debug, Clone, Default)]
pub struct LiveMessage {
    pub ts: String,
    pub user: String,
    pub text: String,
    pub thread_ts: Option<String>,
    /// When it was last edited (Slack's `edited.ts`), if it was.
    pub edited_at: Option<String>,
    /// A thread parent's newest reply, if it has replies.
    pub latest_reply: Option<String>,
    /// Images shared in it.
    pub images: Vec<LiveImage>,
    /// Other files shared in it.
    pub files: Vec<LiveFile>,
}

/// An image a source item holds: where its provider serves it (with the
/// credential that read the item), its name and type when known.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct LiveImage {
    pub url: String,
    pub name: String,
    pub media_type: Option<String>,
}

/// Most bytes one source image may be when downloaded.
pub const MAX_IMAGE_DOWNLOAD: usize = 10 * 1024 * 1024;

/// A file a source item holds (not an image): where its provider serves it
/// — a Google Chat upload as `google-chat-media:<resource name>` — its name,
/// type and size when known.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct LiveFile {
    pub url: String,
    pub name: String,
    pub media_type: Option<String>,
    pub size: Option<u64>,
}

/// Most bytes one source file may be when downloaded.
pub const MAX_FILE_DOWNLOAD: usize = 20 * 1024 * 1024;

/// How a Google Chat upload is addressed in a [`LiveFile`] or [`LiveImage`]:
/// Chat serves it by resource name, through its media download.
pub const GOOGLE_CHAT_MEDIA: &str = "google-chat-media:";

/// A Slack conversation a personal token can see.
#[derive(Debug, Clone)]
pub struct LiveConversation {
    pub id: String,
    /// `general`, `DM with Alice`, `group DM with Alice, Bob`.
    pub label: String,
    /// `channel` | `private` | `im` | `mpim`
    pub kind: String,
    pub is_member: bool,
}

/// A `search.messages` hit.
#[derive(Debug, Clone)]
pub struct LiveSlackHit {
    pub channel: String,
    pub label: String,
    /// `channel` | `private` | `im` | `mpim`
    pub kind: String,
    pub ts: String,
    /// Parent thread timestamp when the hit is a reply inside a thread.
    pub thread_ts: Option<String>,
    pub user: String,
    pub text: String,
}

/// One page of `search.messages`: its hits and where it sits.
#[derive(Debug, Clone, Default)]
pub struct LiveSlackSearch {
    pub hits: Vec<LiveSlackHit>,
    /// 1-based.
    pub page: usize,
    pub pages: usize,
    pub total: usize,
}

/// Slack serves search results 20 to a page, and no page past the 100th.
pub const SLACK_SEARCH_PER_PAGE: usize = 20;
pub const SLACK_SEARCH_MAX_PAGE: usize = 100;
/// Replies read per `slack_thread` call.
pub const SLACK_THREAD_PAGE: usize = 200;
/// Pages (200 conversations each) of the workspace's channel list one
/// `slack_list_conversations` reads: a large workspace's whole list takes
/// minutes, and `slack_search` or an id reaches the rest.
pub const SLACK_LIST_PAGES: usize = 15;

/// A Confluence page or folder: what it is, where it is and what is above it.
#[derive(Debug, Clone, Default)]
pub struct ConfluenceNode {
    pub id: String,
    /// `page` | `folder` | `whiteboard` | `database` | `embed` (Confluence's
    /// content type)
    pub kind: String,
    pub title: String,
    /// The space key.
    pub space: String,
    /// The ids above it, the top of the space first.
    pub ancestors: Vec<String>,
}

/// Confluence's content types a v2 path serves by id, tried in this order.
const CONFLUENCE_KINDS: [&str; 5] = ["page", "folder", "whiteboard", "database", "embed"];

/// One page of what is directly under a Confluence page or folder.
#[derive(Debug, Clone, Default)]
pub struct ConfluenceChildren {
    /// Pages, folders and other content, in the tree's order (`id`, `kind`,
    /// `title`).
    pub children: Vec<ConfluenceNode>,
    /// Where the next page starts, when more remain.
    pub next: Option<String>,
}

/// Children listed per `confluence_list_children` call.
pub const CONFLUENCE_CHILDREN_PAGE: usize = 100;

/// Something found by reference search, with its whole text.
#[derive(Debug, Clone)]
pub struct LiveReference {
    /// `github` | `jira` | `confluence` | `slack`
    pub provider: String,
    /// The provider's id: `OPS-9`, a page id, `owner/repo#12`, `C1:1712.3`.
    pub id: String,
    /// Project key, space key, `owner/repo`, channel id.
    pub container: String,
    pub title: String,
    pub text: String,
    pub url: Option<String>,
    /// When it last changed, as the provider says (a version marker).
    pub updated: String,
}

/// Where reference search may look beyond "everything the credential reads".
#[derive(Debug, Clone, Default)]
pub struct ReferenceScope {
    /// GitHub has no "everything I can read" search: the owners of the linked
    /// repositories bound it.
    pub github_owners: Vec<String>,
}

#[async_trait]
pub trait LiveSources: Send + Sync {
    /// Whether credentials for `provider` are configured.
    fn available(&self, provider: &str) -> bool;
    /// Why `provider` cannot be read now when it has a login that no longer
    /// works (a sign-in the platform refused to renew). `None`: nothing to
    /// say beyond "not connected".
    fn unavailable_why(&self, provider: &str) -> Option<String> {
        let _ = provider;
        None
    }
    /// Why a place may not be read at all — the project excludes it
    ///  — decided
    /// without any call: a Slack channel (`item`: a thread), a GitHub
    /// repository (`item`: a path), a Jira issue or project, a Confluence page
    /// id or space key. `None`: nothing here says no.
    fn excluded(&self, provider: &str, place: &str, item: Option<&str>) -> Option<String> {
        let _ = (provider, place, item);
        None
    }
    async fn github_tree(&self, repo: &str) -> Result<GithubTree, String>;
    async fn github_file(&self, repo: &str, commit: &str, path: &str) -> Result<String, String>;
    async fn github_search_code(&self, repo: &str, query: &str) -> Result<Vec<String>, String>;
    /// Page `page` (1-based, [`GITHUB_CODE_PAGE`] paths) of the files of
    /// `repo` whose text has `query`. Without paging of its own a source
    /// gives its first page and nothing after it.
    async fn github_search_code_page(
        &self,
        repo: &str,
        query: &str,
        page: usize,
    ) -> Result<CodePage, String> {
        if page > 1 {
            return Ok(CodePage::default());
        }
        Ok(CodePage {
            paths: self.github_search_code(repo, query).await?,
            total: None,
            more: false,
        })
    }
    async fn github_commits(&self, repo: &str, limit: usize) -> Result<Vec<LiveCommit>, String>;
    /// One page (1-based, [`GITHUB_ISSUES_PAGE`]) of a repository's issues
    /// and pull requests, newest update first; `state` is `open|closed|all`,
    /// `since` a date.
    async fn github_issues(
        &self,
        _repo: &str,
        _state: &str,
        _since: Option<&str>,
        _page: usize,
    ) -> Result<Vec<LiveIssue>, String> {
        Err("GitHub issues cannot be read here".into())
    }
    /// One issue or pull request with its whole discussion.
    async fn github_issue(&self, _repo: &str, _number: u64) -> Result<LiveDoc, String> {
        Err("GitHub issues cannot be read here".into())
    }
    /// The repository's files at a branch, tag or commit; the default
    /// branch when `reference` is `None`.
    async fn github_tree_at(
        &self,
        repo: &str,
        reference: Option<&str>,
    ) -> Result<GithubTree, String> {
        match reference {
            None => self.github_tree(repo).await,
            Some(_) => Err("reading at a branch, tag or commit is not supported here".into()),
        }
    }
    /// A pull request read whole: head, discussion, commits, every changed
    /// file with its diff, checks.
    async fn github_pull_request(
        &self,
        _repo: &str,
        _number: u64,
    ) -> Result<korestra_connector_github::PullRequestRead, String> {
        Err("GitHub pull requests cannot be read here".into())
    }
    /// One commit with its files' diffs and the checks on it.
    async fn github_commit(&self, _repo: &str, _sha: &str) -> Result<GithubCommitRead, String> {
        Err("GitHub commits cannot be read here".into())
    }
    /// `base...head` with its commits and files' diffs.
    async fn github_compare(
        &self,
        _repo: &str,
        _base: &str,
        _head: &str,
    ) -> Result<korestra_connector_github::Comparison, String> {
        Err("GitHub comparisons cannot be read here".into())
    }
    /// A REST GET as GitHub answers it (a log or other text comes back as a
    /// JSON string). The caller builds only read paths it has checked.
    async fn github_get(&self, _path: &str) -> Result<Value, String> {
        Err("GitHub cannot be read here".into())
    }
    async fn confluence_search(
        &self,
        spaces: &[String],
        query: &str,
    ) -> Result<Vec<LiveHit>, String>;
    async fn confluence_page(&self, id: &str) -> Result<LiveDoc, String>;
    async fn jira_search(&self, projects: &[String], query: &str) -> Result<Vec<LiveHit>, String>;
    async fn jira_issue(&self, key: &str) -> Result<LiveDoc, String>;
    /// Up to `limit` messages, newest first — the most recent, or those
    /// older than `before` — and the `ts` older messages continue before when
    /// some remain. `as_user` reads with the user token
    /// (`SLACK_USER_TOKEN`), else the bot token.
    async fn slack_history(
        &self,
        channel: &str,
        limit: usize,
        before: Option<&str>,
        as_user: bool,
    ) -> Result<(Vec<LiveMessage>, Option<String>), String>;
    /// A thread, oldest first: the parent and its replies, or only the
    /// replies after `after` — [`SLACK_THREAD_PAGE`] at a time — and the `ts`
    /// later replies continue after when some remain.
    async fn slack_thread(
        &self,
        channel: &str,
        ts: &str,
        after: Option<&str>,
        as_user: bool,
    ) -> Result<(Vec<LiveMessage>, Option<String>), String>;
    /// What kind of conversation an id is: `channel` | `private` | `im` | `mpim`.
    async fn slack_kind(&self, channel: &str, as_user: bool) -> Result<String, String>;
    /// A channel's name (`general`), when the reader can describe it.
    async fn slack_channel_name(
        &self,
        channel: &str,
        as_user: bool,
    ) -> Result<Option<String>, String> {
        let _ = (channel, as_user);
        Ok(None)
    }
    /// Every conversation the personal token can see.
    async fn slack_conversations(&self, include_dms: bool)
        -> Result<Vec<LiveConversation>, String>;
    /// Everything the token can see, not only what it is a member of: the
    /// person's conversations (DMs and group DMs included) and the
    /// workspace's channels, read a bounded number of pages deep. The second
    /// value says what was left out, when something was.
    async fn slack_all_conversations(
        &self,
        as_user: bool,
    ) -> Result<(Vec<LiveConversation>, Option<String>), String> {
        let _ = as_user;
        Ok((self.slack_conversations(true).await?, None))
    }
    /// One page (1-based) of Slack's own search, newest first, with the
    /// personal token (bot tokens cannot search).
    async fn slack_search(&self, query: &str, page: usize) -> Result<LiveSlackSearch, String>;
    /// Workspace members' display names by user id.
    async fn slack_users(&self, as_user: bool) -> Result<BTreeMap<String, String>, String>;
    /// The GitHub token's own login and its organizations: what bounds
    /// reference search when no repository is linked.
    async fn github_account_owners(&self) -> Result<Vec<String>, String> {
        Ok(vec![])
    }
    /// Pages in `scope` matching `query` (any page when empty), changed on or
    /// after `since` (a date), newest first.
    async fn confluence_find(
        &self,
        scope: &ConfluenceScope,
        query: &str,
        since: Option<&str>,
    ) -> Result<Vec<LiveHit>, String> {
        if scope.roots.is_empty() && since.is_none() && !query.trim().is_empty() {
            return self.confluence_search(&scope.spaces, query).await;
        }
        Err("scoped Confluence search is not supported here".into())
    }
    /// A page, folder, whiteboard, database or smart link by id, with its
    /// space and the ids above it.
    async fn confluence_node(&self, id: &str) -> Result<ConfluenceNode, String> {
        let _ = id;
        Err("listing Confluence folders is not supported here".into())
    }
    /// What Confluence's API gives of content that is not a page — a
    /// whiteboard, database or smart link: its title, who made it, when, where
    /// and its link (an embed also its URL), and the words saying what the API
    /// does not give.
    async fn confluence_content(&self, node: &ConfluenceNode) -> Result<LiveDoc, String> {
        Err(format!(
            "reading a Confluence {} is not supported here",
            node.kind
        ))
    }
    /// One page of what is directly under `node`, from `cursor`.
    async fn confluence_children(
        &self,
        node: &ConfluenceNode,
        cursor: Option<&str>,
    ) -> Result<ConfluenceChildren, String> {
        let _ = (node, cursor);
        Err("listing Confluence folders is not supported here".into())
    }
    /// Whether page `id` is one of `roots` or under one of them.
    async fn confluence_under(&self, id: &str, roots: &[String]) -> Result<bool, String> {
        let _ = (id, roots);
        Err("Confluence scope checks are not supported here".into())
    }
    /// Issues in `scope` matching `query` (any issue when empty), updated on
    /// or after `since` (a date), newest first.
    async fn jira_find(
        &self,
        scope: &JiraScope,
        query: &str,
        since: Option<&str>,
    ) -> Result<Vec<LiveHit>, String> {
        if scope.issues.is_empty() && since.is_none() && !query.trim().is_empty() {
            return self.jira_search(&scope.projects, query).await;
        }
        Err("scoped Jira search is not supported here".into())
    }
    /// Whether issue `key` is one of `issues` or a child of one.
    async fn jira_under(&self, key: &str, issues: &[String]) -> Result<bool, String> {
        let _ = (key, issues);
        Err("Jira scope checks are not supported here".into())
    }
    /// Issues matching a whole JQL, as given.
    async fn jira_jql_search(&self, jql: &str, limit: usize) -> Result<Vec<LiveHit>, String> {
        let _ = (jql, limit);
        Err("JQL search is not supported here".into())
    }
    /// Whether issue `key` matches `jql` (a linked filter's scope).
    async fn jira_matches(&self, key: &str, jql: &str) -> Result<bool, String> {
        let _ = (key, jql);
        Err("Jira filter checks are not supported here".into())
    }
    /// A board's filter, as JQL (`filter = 10001`).
    async fn jira_board_filter(&self, board: &str) -> Result<String, String> {
        let _ = board;
        Err("Jira boards are not supported here".into())
    }
    /// A board's definition: where it lives, its saved filter and its
    /// columns.
    async fn jira_board(&self, board: &str) -> Result<JiraBoard, String> {
        let _ = board;
        Err("Jira boards are not supported here".into())
    }
    /// Recent commits, optionally only those touching `path`, and only after
    /// `since` (RFC 3339).
    async fn github_commits_in(
        &self,
        repo: &str,
        path: Option<&str>,
        since: Option<&str>,
        limit: usize,
    ) -> Result<Vec<LiveCommit>, String> {
        if path.is_none() && since.is_none() {
            return self.github_commits(repo, limit).await;
        }
        Err("path- or date-limited commits are not supported here".into())
    }
    /// The images of a Jira issue (`item`: its key) or a Confluence page
    /// (its id): their attachments with an image type — one listing call,
    /// made only for a model that reads images.
    async fn images_of(&self, provider: &str, item: &str) -> Result<Vec<LiveImage>, String> {
        let _ = (provider, item);
        Ok(vec![])
    }
    /// One image's type and bytes, fetched from `provider`'s own hosts with
    /// its credential (`as_user`: Slack's person token) — never from a host
    /// the provider does not serve. At most [`MAX_IMAGE_DOWNLOAD`] bytes.
    async fn fetch_image(
        &self,
        provider: &str,
        url: &str,
        as_user: bool,
    ) -> Result<(String, Vec<u8>), String> {
        let _ = (url, as_user);
        Err(format!("images cannot be read from {provider} here"))
    }
    /// The files (other than images) of a Jira issue (`item`: its key) or a
    /// Confluence page (its id): one listing call.
    async fn files_of(&self, provider: &str, item: &str) -> Result<Vec<LiveFile>, String> {
        let _ = (provider, item);
        Ok(vec![])
    }
    /// One file's type and bytes, from `provider`'s own hosts with its
    /// credential, as [`LiveSources::fetch_image`]. At most
    /// [`MAX_FILE_DOWNLOAD`] bytes.
    async fn fetch_file(
        &self,
        provider: &str,
        url: &str,
        as_user: bool,
    ) -> Result<(String, Vec<u8>), String> {
        let _ = (url, as_user);
        Err(format!("files cannot be read from {provider} here"))
    }
    /// Items mentioning `query` anywhere the credential reads, changed at or
    /// after `since` (RFC 3339), newest first, with their whole text. Direct
    /// messages are never returned.
    async fn find_references(
        &self,
        provider: &str,
        query: &str,
        since: Option<&str>,
        scope: &ReferenceScope,
        limit: usize,
    ) -> Result<Vec<LiveReference>, String> {
        let _ = (query, since, scope, limit);
        Err(format!("reference search is not supported for {provider}"))
    }
    /// Google Drive files whose name or text holds `query` (any when
    /// empty), changed after `since`, one page.
    async fn drive_search(
        &self,
        query: &str,
        since: Option<&str>,
        page: Option<&str>,
    ) -> Result<(Vec<korestra_connector_google::DriveFile>, Option<String>), String> {
        let _ = (query, since, page);
        Err("Google Drive cannot be read here".into())
    }
    /// What is directly in a Drive folder, one page.
    async fn drive_children(
        &self,
        folder: &str,
        page: Option<&str>,
    ) -> Result<(Vec<korestra_connector_google::DriveFile>, Option<String>), String> {
        let _ = (folder, page);
        Err("Google Drive cannot be read here".into())
    }
    /// One Drive file's metadata.
    async fn drive_file(&self, id: &str) -> Result<korestra_connector_google::DriveFile, String> {
        let _ = id;
        Err("Google Drive cannot be read here".into())
    }
    /// One Drive file read whole: its text, comments and revisions.
    async fn drive_read(&self, id: &str) -> Result<DriveRead, String> {
        let _ = id;
        Err("Google Drive cannot be read here".into())
    }
    /// Whether a Drive file or folder is one of `roots` or under one.
    async fn drive_under(&self, id: &str, roots: &[String]) -> Result<bool, String> {
        let _ = (id, roots);
        Err("Google Drive cannot be read here".into())
    }
    /// The Google Chat spaces the login is in (bounded).
    async fn gchat_spaces(&self) -> Result<Vec<korestra_connector_google::ChatSpace>, String> {
        Err("Google Chat cannot be read here".into())
    }
    /// One Google Chat space.
    async fn gchat_space(
        &self,
        space: &str,
    ) -> Result<korestra_connector_google::ChatSpace, String> {
        let _ = space;
        Err("Google Chat cannot be read here".into())
    }
    /// One page of a space's messages.
    async fn gchat_messages(
        &self,
        space: &str,
        query: &korestra_connector_google::ChatQuery,
    ) -> Result<(Vec<korestra_connector_google::ChatMessage>, Option<String>), String> {
        let _ = (space, query);
        Err("Google Chat cannot be read here".into())
    }
}

/// GitHub issue-search queries for a phrase within some owners: one for
/// issues, one for pull requests (the API refuses a query naming neither).
pub fn github_reference_queries(
    phrase: &str,
    owners: &[String],
    since: Option<&str>,
) -> Vec<String> {
    ["is:issue", "is:pull-request"]
        .iter()
        .map(|kind| {
            let mut q = format!("\"{phrase}\" {kind}");
            for owner in owners {
                q.push_str(&format!(" user:{owner}"));
            }
            if let Some(since) = since {
                q.push_str(&format!(" updated:>={since}"));
            }
            q
        })
        .collect()
}

/// A GitHub repository-search query for a phrase within some owners: the
/// phrase in the name, description or README, changed since `since`.
pub fn github_repository_query(phrase: &str, owners: &[String], since: Option<&str>) -> String {
    let mut q = format!("\"{phrase}\" in:name,description,readme");
    for owner in owners {
        q.push_str(&format!(" user:{owner}"));
    }
    if let Some(day) = since.and_then(search_day) {
        q.push_str(&format!(" pushed:>={day}"));
    }
    q
}

/// A search date one day before `since`, for providers whose search is
/// day-granular or in the account's own timezone: a repeat is recognised
/// when it is stored, a miss is not.
fn search_day(since: &str) -> Option<String> {
    let t = chrono::DateTime::parse_from_rfc3339(since).ok()?;
    Some(
        (t - chrono::Duration::days(1))
            .format("%Y-%m-%d")
            .to_string(),
    )
}

fn env(key: &str) -> Option<String> {
    crate::settings::var(key)
}

/// A search phrase safe inside a quoted CQL/JQL string.
/// Text of a base64 `content` field (GitHub wraps it in newlines).
fn decode_base64_text(content: &str) -> String {
    use base64::Engine;
    let compact: String = content.chars().filter(|c| !c.is_whitespace()).collect();
    base64::engine::general_purpose::STANDARD
        .decode(compact)
        .ok()
        .and_then(|b| String::from_utf8(b).ok())
        .unwrap_or_default()
}

fn quoted(query: &str) -> String {
    query
        .chars()
        .map(|c| if c == '"' || c == '\\' { ' ' } else { c })
        .collect::<String>()
        .trim()
        .to_string()
}

fn in_list(values: &[String]) -> String {
    values
        .iter()
        .map(|v| format!("\"{}\"", quoted(v)))
        .collect::<Vec<_>>()
        .join(",")
}

/// Search excerpts arrive with highlight markup; keep the words.
fn strip_markup(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut in_tag = false;
    for c in text.chars() {
        match c {
            '<' => in_tag = true,
            '>' => in_tag = false,
            _ if !in_tag => out.push(c),
            _ => {}
        }
    }
    out.replace("@@@hl@@@", "")
        .replace("@@@endhl@@@", "")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Files a code search falls back to reading, at most.
const GREP_FILES: usize = 80;

/// Source and text files worth searching; not images, archives or locks.
fn is_text_path(path: &str) -> bool {
    const TEXT: &[&str] = &[
        "js",
        "jsx",
        "ts",
        "tsx",
        "mjs",
        "cjs",
        "py",
        "rb",
        "rs",
        "go",
        "java",
        "kt",
        "cs",
        "php",
        "c",
        "h",
        "cpp",
        "hpp",
        "swift",
        "scala",
        "sql",
        "sh",
        "json",
        "yml",
        "yaml",
        "toml",
        "ini",
        "xml",
        "html",
        "css",
        "scss",
        "pug",
        "ejs",
        "hbs",
        "vue",
        "svelte",
        "md",
        "txt",
        "gradle",
        "properties",
        "dockerfile",
        "tf",
    ];
    let name = path.rsplit('/').next().unwrap_or(path).to_lowercase();
    if name.ends_with(".lock") || name.ends_with("-lock.json") || name.ends_with(".min.js") {
        return false;
    }
    name == "dockerfile"
        || name == "makefile"
        || name
            .rsplit_once('.')
            .is_some_and(|(_, ext)| TEXT.contains(&ext))
}

fn str_at<'a>(v: &'a Value, path: &[&str]) -> &'a str {
    path.iter()
        .try_fold(v, |v, k| v.get(*k))
        .and_then(|v| v.as_str())
        .unwrap_or("")
}

/// The providers, with the credentials `korestra serve` collects with.
pub struct LiveConnectors {
    pub tenant: TenantId,
}

/// The `cursor` of a Confluence v2 `_links.next`
/// (`/wiki/api/v2/folders/1/direct-children?limit=2&cursor=…`), decoded.
fn next_cursor(next: &str) -> Option<String> {
    let query = next.split_once('?')?.1;
    query
        .split('&')
        .find_map(|kv| kv.strip_prefix("cursor="))
        .map(percent_decode)
        .filter(|c| !c.is_empty())
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match (bytes[i], bytes.get(i + 1..i + 3)) {
            (b'%', Some(hex)) => match u8::from_str_radix(&String::from_utf8_lossy(hex), 16) {
                Ok(b) => {
                    out.push(b);
                    i += 3;
                    continue;
                }
                Err(_) => out.push(b'%'),
            },
            (b, _) => out.push(b),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// A CQL/JQL date (`yyyy-mm-dd`) from an RFC 3339 time or a date.
fn cql_day(since: &str) -> Option<String> {
    let since = since.trim();
    if let Ok(t) = chrono::DateTime::parse_from_rfc3339(since) {
        return Some(t.format("%Y-%m-%d").to_string());
    }
    chrono::NaiveDate::parse_from_str(since, "%Y-%m-%d")
        .ok()
        .map(|d| d.format("%Y-%m-%d").to_string())
}

impl LiveConnectors {
    /// Pages a CQL query finds (`/wiki/rest/api/search`).
    async fn confluence_cql(&self, cql: &str, limit: usize) -> Result<Vec<LiveHit>, String> {
        let body = self
            .confluence()
            .await?
            .client()
            .get(&format!(
                "/wiki/rest/api/search?cql={}&limit={limit}",
                korestra_connector_http::encode_path_segment(cql)
            ))
            .await
            .map_err(|e| e.to_string())?;
        Ok(body["results"]
            .as_array()
            .map(|results| {
                results
                    .iter()
                    .map(|r| LiveHit {
                        id: str_at(r, &["content", "id"]).to_string(),
                        title: strip_markup(str_at(r, &["content", "title"])),
                        container: str_at(r, &["resultGlobalContainer", "displayUrl"])
                            .rsplit('/')
                            .next()
                            .unwrap_or("")
                            .to_string(),
                        excerpt: format!(
                            "{} (changed {})",
                            strip_markup(str_at(r, &["excerpt"])),
                            str_at(r, &["lastModified"])
                        ),
                    })
                    .filter(|h| !h.id.is_empty())
                    .collect()
            })
            .unwrap_or_default())
    }

    /// Issues a JQL query finds (`/rest/api/3/search/jql`).
    async fn jira_jql(&self, jql: &str, limit: usize) -> Result<Vec<LiveHit>, String> {
        let body = self
            .jira()
            .await?
            .client()
            .get(&format!(
                "/rest/api/3/search/jql?jql={}&maxResults={limit}&fields=summary,status,updated",
                korestra_connector_http::encode_path_segment(jql)
            ))
            .await
            .map_err(|e| e.to_string())?;
        Ok(body["issues"]
            .as_array()
            .map(|issues| {
                issues
                    .iter()
                    .map(|i| {
                        let key = str_at(i, &["key"]).to_string();
                        LiveHit {
                            container: key.split('-').next().unwrap_or("").to_string(),
                            id: key,
                            title: str_at(i, &["fields", "summary"]).to_string(),
                            excerpt: format!(
                                "status {}, updated {}",
                                str_at(i, &["fields", "status", "name"]),
                                str_at(i, &["fields", "updated"])
                            ),
                        }
                    })
                    .collect()
            })
            .unwrap_or_default())
    }

    /// For a tenant, with its logins read fresh (a token set a moment ago on
    /// the Connectors page is used by the next chat turn, and a sign-in's
    /// short-lived token is refreshed before the turn reads with it).
    pub async fn fresh(tenant: TenantId) -> Self {
        let _ = crate::connections::resolved_fresh(tenant).await;
        Self { tenant }
    }

    /// The logins as last read (for "is it connected?" checks).
    fn creds_now(&self) -> crate::connections::Resolved {
        crate::connections::resolved_now(self.tenant)
    }

    /// The logins with every sign-in's access token fresh — a long run
    /// outlives a one-hour Google token.
    async fn creds(&self) -> crate::connections::Resolved {
        crate::connections::resolved_fresh(self.tenant).await
    }

    /// GitHub's REST API with the login (a sign-in or a token; public
    /// repositories need none).
    async fn github(
        &self,
    ) -> Result<
        korestra_connector_github::GithubClient<korestra_connector_http::ReqwestTransport>,
        String,
    > {
        let transport = korestra_connector_github::github_transport(self.creds().await.github())
            .map_err(|e| e.to_string())?;
        Ok(korestra_connector_github::GithubClient::new(transport))
    }

    /// A Google client for `connector` with its login, fresh.
    async fn google(
        &self,
        connector: &str,
    ) -> Result<korestra_connector_google::GoogleClient, String> {
        let creds = self.creds().await;
        let name = if connector == "google_chat" {
            "Google Chat"
        } else {
            "Google Drive"
        };
        let login = creds
            .google(connector)
            .filter(|g| g.is_set())
            .ok_or_else(|| match creds.expired.get(connector) {
                // Not "not connected": its sign-in can no longer be renewed.
                Some(why) => format!("{name}: {why} — someone signs in with Google again"),
                None => format!(
                    "{name} is not connected (sign in with Google, or a service account key)"
                ),
            })?;
        crate::google::client(connector, login)
    }

    fn repo(repo: &str) -> Result<korestra_connector_github::RepoRef, String> {
        let (owner, name) = repo
            .split_once('/')
            .ok_or_else(|| format!("not an owner/name repository: {repo}"))?;
        Ok(korestra_connector_github::RepoRef::new(owner, name))
    }

    async fn confluence(
        &self,
    ) -> Result<
        korestra_connector_confluence::ConfluenceConnector<
            korestra_connector_http::ReqwestTransport,
        >,
        String,
    > {
        let transport = self
            .creds()
            .await
            .atlassian()
            .ok_or("Atlassian is not connected")?
            .confluence_transport()
            .map_err(|e| e.to_string())?;
        Ok(korestra_connector_confluence::ConfluenceConnector::new(
            korestra_connector_confluence::ConfluenceClient::new(transport),
            self.tenant,
            korestra_connector_confluence::ConfluenceConnectorConfig::new(vec![]),
        ))
    }

    async fn jira(
        &self,
    ) -> Result<
        korestra_connector_jira::JiraConnector<korestra_connector_http::ReqwestTransport>,
        String,
    > {
        let transport = self
            .creds()
            .await
            .atlassian()
            .ok_or("Atlassian is not connected")?
            .jira_transport()
            .map_err(|e| e.to_string())?;
        Ok(korestra_connector_jira::JiraConnector::new(
            korestra_connector_jira::JiraClient::new(transport),
            self.tenant,
            korestra_connector_jira::JiraConnectorConfig::new(vec![]),
        ))
    }

    /// Slack's Web API with the login in force — read from this server, or
    /// at the place the execution place names for Slack's reads.
    async fn slack(
        &self,
        as_user: bool,
    ) -> Result<
        korestra_connector_slack::SlackConnector<korestra_connector_http::DynTransport>,
        String,
    > {
        let creds = self.creds().await;
        let transport = if as_user {
            creds
                .slack_person()
                .ok_or(
                    "no way to read Slack as a person is connected — Sign in with Slack, an xoxp-… token, or the browser web token + d cookie (Connectors)",
                )?
                .transport()
        } else {
            let token = creds
                .slack_bot_token
                .ok_or("a Slack bot token (xoxb-…) is not set — Connectors → Slack")?
                .value;
            // The approved sandbox harness stands in for slack.com when set,
            // as it does for collection.
            match env("SLACK_URL") {
                Some(base) => korestra_connector_slack::slack_transport_at(&base, &token),
                None => korestra_connector_slack::slack_transport(&token),
            }
        }
        .map_err(|e| e.to_string())?;
        // Whether the login is the asker's own decides where the execution
        // place reads it.
        let own = as_user && crate::settings::slack_is_own();
        let transport = match crate::exec_place::installed()
            .connector_http("slack", own)
            .await?
        {
            Some(elsewhere) => elsewhere.transport(&transport),
            None => korestra_connector_http::DynTransport(std::sync::Arc::new(transport)),
        };
        let mut config = korestra_connector_slack::SlackConnectorConfig::new(vec![], None);
        if as_user {
            config = config.with_user_token(true);
        }
        Ok(korestra_connector_slack::SlackConnector::new(
            korestra_connector_slack::SlackClient::new(transport),
            self.tenant,
            config,
        ))
    }
}

/// A bounded Slack read as a live tool answers it: what was read, or — when
/// Slack refused and nothing was read — Slack's reason. The connector keeps
/// a refusal as a coverage gap (right for collection); a live read that
/// dropped it told the model "0 messages".
fn slack_read_or_refusal(
    channel: &str,
    messages: Vec<LiveMessage>,
    gaps: &[korestra_connectors::Gap],
    more: Option<String>,
) -> Result<(Vec<LiveMessage>, Option<String>), String> {
    if messages.is_empty() {
        let refused = gaps.iter().find_map(|g| match g {
            korestra_connectors::Gap::Truncated { reason, .. }
            | korestra_connectors::Gap::ListingIncomplete { reason, .. } => Some(reason.clone()),
            _ => None,
        });
        if let Some(reason) = refused {
            return Err(format!("Slack refused to read {channel}: {reason}"));
        }
    }
    Ok((messages, more))
}

fn to_live(messages: Vec<korestra_connector_slack::SlackMessage>) -> Vec<LiveMessage> {
    messages
        .into_iter()
        // Joins, leaves and other system notices are nobody's words; a
        // shared image is.
        .filter(|m| {
            matches!(
                m.subtype.as_deref(),
                None | Some("file_share" | "thread_broadcast")
            ) && (!m.text.trim().is_empty() || !m.files.is_empty())
        })
        .map(|m| LiveMessage {
            images: m
                .files
                .iter()
                .filter(|f| is_image_file(f))
                .map(|f| LiveImage {
                    url: f.url.clone(),
                    name: f.name.clone(),
                    media_type: Some(f.mimetype.clone()),
                })
                .collect(),
            files: m
                .files
                .iter()
                .filter(|f| !is_image_file(f))
                .map(|f| LiveFile {
                    url: f.url.clone(),
                    name: f.name.clone(),
                    media_type: Some(f.mimetype.clone()).filter(|t| !t.is_empty()),
                    size: f.size,
                })
                .collect(),
            ts: m.ts,
            user: m.user.or(m.bot_id).unwrap_or_else(|| "unknown".into()),
            text: m.text,
            thread_ts: m.thread_ts,
            edited_at: m.edited_at,
            latest_reply: m.latest_reply,
        })
        .collect()
}

fn is_image_file(f: &korestra_connector_slack::SlackFile) -> bool {
    f.mimetype.starts_with("image/") && f.mimetype != "image/svg+xml"
}

fn channel_kind(ch: &Value) -> &'static str {
    if ch["is_im"].as_bool().unwrap_or(false) {
        "im"
    } else if ch["is_mpim"].as_bool().unwrap_or(false) {
        "mpim"
    } else if ch["is_private"].as_bool().unwrap_or(false) {
        "private"
    } else {
        "channel"
    }
}

/// The origin (`scheme://host[:port]`) of a URL, lower case.
fn origin_of(url: &str) -> Option<String> {
    let u = reqwest::Url::parse(url.trim()).ok()?;
    Some(u.origin().ascii_serialization().to_lowercase())
}

/// Whether `url` is one of `provider`'s own image hosts, and whether its
/// credential goes with it.
/// `configured`: the origins this install talks to for that provider (the
/// Atlassian site, `SLACK_URL`) — the only places plain HTTP is accepted.
pub fn image_host(provider: &str, url: &str, configured: &[String]) -> Option<bool> {
    let u = reqwest::Url::parse(url.trim()).ok()?;
    let origin = u.origin().ascii_serialization().to_lowercase();
    let host = u.host_str()?.to_lowercase();
    if configured.contains(&origin) {
        return Some(true);
    }
    if u.scheme() != "https" {
        return None;
    }
    match provider {
        "slack" => (host == "slack.com"
            || host.ends_with(".slack.com")
            || host.ends_with(".slack-edge.com"))
        .then_some(true),
        "github" => match host.as_str() {
            "github.com" | "api.github.com" | "raw.githubusercontent.com" => Some(true),
            h if h.ends_with(".githubusercontent.com") => Some(false),
            _ => None,
        },
        _ => None,
    }
}

/// GET an image or a file with at most `max` bytes: its type and bytes.
/// Redirects stay on HTTPS (a provider's signed media link); a credential is
/// never carried to another host (reqwest drops it). `what`: "image" or
/// "file", for what is said when it fails.
async fn fetch_bounded(
    url: &str,
    headers: Vec<(&'static str, String)>,
    max: usize,
    what: &str,
    allow_private: bool,
) -> Result<(String, Vec<u8>), String> {
    let mut builder = reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(10))
        .timeout(std::time::Duration::from_secs(60))
        .dns_resolver(std::sync::Arc::new(korestra_exec::web::GuardedResolver {
            allow_private,
        }))
        .redirect(reqwest::redirect::Policy::custom(move |attempt| {
            if attempt.previous().len() >= 5 {
                attempt.error("too many redirects")
            } else if korestra_exec::web::check_address(attempt.url(), allow_private).is_err() {
                attempt.error("redirect to blocked address")
            } else if attempt.url().scheme() != "https"
                && attempt.previous().last().map(|u| u.origin()) != Some(attempt.url().origin())
            {
                attempt.stop()
            } else {
                attempt.follow()
            }
        }));
    if !allow_private {
        builder = builder.no_proxy();
    }
    let client = builder.build().map_err(|e| e.to_string())?;
    let mut req = client.get(url);
    for (k, v) in headers {
        req = req.header(k, v);
    }
    let mut resp = req.send().await.map_err(|e| format!("{what}: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("{what}: HTTP {}", resp.status().as_u16()));
    }
    let media_type = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(|v| v.split(';').next().unwrap_or("").trim().to_lowercase())
        .unwrap_or_default();
    if media_type.starts_with("text/html") {
        return Err(format!(
            "{what}: the link answered with a web page (sign-in?), not the {what}"
        ));
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(|e| format!("{what}: {e}"))? {
        if bytes.len() + chunk.len() > max {
            return Err(format!("{what}: larger than {} MiB", max / 1024 / 1024));
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok((media_type, bytes))
}

/// A Slack file read at another place: the same answer [`fetch_bounded`]
/// gives.
async fn slack_file_elsewhere(
    elsewhere: &dyn crate::exec_place::RemoteHttp,
    url: &str,
    headers: Vec<(&'static str, String)>,
    max: usize,
    what: &str,
) -> Result<(String, Vec<u8>), String> {
    let answer = elsewhere
        .get(
            url,
            headers
                .into_iter()
                .map(|(k, v)| (k.to_string(), v))
                .collect(),
            Some(max),
        )
        .await
        .map_err(|e| format!("{what}: Slack is read through {}: {e}", elsewhere.via()))?;
    if !(200..300).contains(&answer.status) {
        return Err(format!("{what}: HTTP {}", answer.status));
    }
    let media_type = answer
        .headers
        .get("content-type")
        .map(|v| v.split(';').next().unwrap_or("").trim().to_lowercase())
        .unwrap_or_default();
    if media_type.starts_with("text/html") {
        return Err(format!(
            "{what}: the link answered with a web page (sign-in?), not the {what}"
        ));
    }
    Ok((media_type, answer.body))
}

fn is_image_type(t: &str) -> bool {
    let t = t.trim().to_lowercase();
    t.starts_with("image/") && !t.starts_with("image/svg")
}

impl LiveConnectors {
    /// The Drive client for an id as a read passes it — `fileId`, or
    /// `fileId/resourceKey` for a file shared by an older link — and the id.
    async fn drive_client(
        &self,
        id: &str,
    ) -> Result<(korestra_connector_google::GoogleClient, String), String> {
        let google = self.google("google_drive").await?;
        Ok(match id.split_once('/') {
            Some((file, key)) => (google.with_resource_key(file, key), file.to_string()),
            None => (google, id.to_string()),
        })
    }

    /// An image's or a file's type and bytes from `provider`'s own hosts,
    /// with the credential that read the item; a Google Chat upload through
    /// Chat's media download.
    async fn fetch_source(
        &self,
        provider: &str,
        url: &str,
        as_user: bool,
        max: usize,
        what: &str,
    ) -> Result<(String, Vec<u8>), String> {
        if let Some(resource) = url.strip_prefix(GOOGLE_CHAT_MEDIA) {
            if provider != "google_chat" {
                return Err(format!("not one of {provider}'s own addresses"));
            }
            let (kind, bytes) = self
                .google("google_chat")
                .await?
                .chat_media(resource)
                .await
                .map_err(|e| format!("{what}: {e}"))?;
            if bytes.len() > max {
                return Err(format!("{what}: larger than {} MiB", max / 1024 / 1024));
            }
            return Ok((
                kind.split(';').next().unwrap_or("").trim().to_lowercase(),
                bytes,
            ));
        }
        let creds = self.creds().await;
        let mut configured = Vec::new();
        let mut headers: Vec<(&'static str, String)> = Vec::new();
        // Whether a Slack file is read with the login of the person asking.
        let mut own_slack = false;
        match provider {
            "slack" => {
                if let Some(base) = env("SLACK_URL").and_then(|b| origin_of(&b)) {
                    configured.push(base);
                }
                match (
                    as_user,
                    creds.slack_person(),
                    creds.slack_bot_token.as_ref(),
                ) {
                    (true, Some(p), _) => {
                        own_slack = crate::settings::slack_is_own();
                        headers.push(("Authorization", format!("Bearer {}", p.token)));
                        headers.extend(p.headers);
                    }
                    (_, _, Some(bot)) => {
                        headers.push(("Authorization", format!("Bearer {}", bot.value)))
                    }
                    (_, Some(p), None) => {
                        own_slack = crate::settings::slack_is_own();
                        headers.push(("Authorization", format!("Bearer {}", p.token)));
                        headers.extend(p.headers);
                    }
                    _ => return Err("no Slack token is set".into()),
                }
            }
            "jira" | "confluence" => {
                let access = creds.atlassian().ok_or("Atlassian is not connected")?;
                configured.extend(origin_of(access.site()));
                match &access {
                    crate::connections::AtlassianAccess::Basic { email, token, .. } => {
                        use base64::Engine as _;
                        headers.push((
                            "Authorization",
                            format!(
                                "Basic {}",
                                base64::engine::general_purpose::STANDARD
                                    .encode(format!("{email}:{token}"))
                            ),
                        ));
                    }
                    crate::connections::AtlassianAccess::Bearer { token, .. } => {
                        // A sign-in reaches attachments through the gateway.
                        configured.extend(origin_of(crate::connections::ATLASSIAN_GATEWAY));
                        headers.push(("Authorization", format!("Bearer {token}")));
                    }
                }
            }
            "github" => {
                if let Some(t) = creds.github() {
                    headers.push(("Authorization", format!("Bearer {t}")));
                }
            }
            other => return Err(format!("{what}s cannot be read from {other}")),
        }
        let credentialed = image_host(provider, url, &configured).ok_or_else(|| {
            format!("not one of {provider}'s own addresses: {what}s are read only from there")
        })?;
        if !credentialed {
            // Not the platform's own host: no credential goes with the read.
            headers.clear();
        }
        if provider == "slack" {
            if let Some(elsewhere) = crate::exec_place::installed()
                .connector_http("slack", own_slack)
                .await?
            {
                return slack_file_elsewhere(elsewhere.as_ref(), url, headers, max, what).await;
            }
        }
        let allow_private = origin_of(url).is_some_and(|o| {
            configured.contains(&o)
                && reqwest::Url::parse(&o)
                    .ok()
                    .and_then(|u| u.host_str().map(str::to_string))
                    .is_some_and(|h| {
                        h.eq_ignore_ascii_case("localhost")
                            || h.trim_matches(['[', ']'])
                                .parse::<std::net::IpAddr>()
                                .is_ok_and(|ip| ip.is_loopback())
                    })
        });
        fetch_bounded(url, headers, max, what, allow_private).await
    }

    /// A Jira issue's or a Confluence page's attachments: each, and whether
    /// it is an image.
    async fn attachments_of(
        &self,
        provider: &str,
        item: &str,
    ) -> Result<Vec<(LiveFile, bool)>, String> {
        let item = item.trim();
        match provider {
            "jira" => {
                let body = self
                    .jira()
                    .await?
                    .client()
                    .get(&format!(
                        "/rest/api/3/issue/{}?fields=attachment",
                        korestra_connector_http::encode_path_segment(item)
                    ))
                    .await
                    .map_err(|e| e.to_string())?;
                Ok(body["fields"]["attachment"]
                    .as_array()
                    .map(|list| {
                        list.iter()
                            .map(|a| {
                                let kind = str_at(a, &["mimeType"]).to_string();
                                (
                                    LiveFile {
                                        url: str_at(a, &["content"]).to_string(),
                                        name: str_at(a, &["filename"]).to_string(),
                                        size: a["size"].as_u64(),
                                        media_type: Some(kind.clone()).filter(|k| !k.is_empty()),
                                    },
                                    is_image_type(&kind),
                                )
                            })
                            .filter(|(f, _)| !f.url.is_empty())
                            .collect()
                    })
                    .unwrap_or_default())
            }
            "confluence" => {
                let site = self
                    .creds_now()
                    .atlassian_site_url()
                    .ok_or("Atlassian credentials are not configured")?;
                let body = self
                    .confluence()
                    .await?
                    .client()
                    .get(&format!(
                        "/wiki/api/v2/pages/{}/attachments?limit=50",
                        korestra_connector_http::encode_path_segment(item)
                    ))
                    .await
                    .map_err(|e| e.to_string())?;
                Ok(body["results"]
                    .as_array()
                    .map(|list| {
                        list.iter()
                            .filter_map(|a| {
                                let link = str_at(a, &["downloadLink"]);
                                let kind = str_at(a, &["mediaType"]).to_string();
                                (!link.is_empty()).then(|| {
                                    (
                                        LiveFile {
                                            url: if link.starts_with("http") {
                                                link.to_string()
                                            } else {
                                                format!("{site}/wiki{link}")
                                            },
                                            name: str_at(a, &["title"]).to_string(),
                                            size: a["fileSize"].as_u64(),
                                            media_type: Some(kind.clone())
                                                .filter(|k| !k.is_empty()),
                                        },
                                        is_image_type(&kind),
                                    )
                                })
                            })
                            .collect()
                    })
                    .unwrap_or_default())
            }
            _ => Ok(vec![]),
        }
    }
}

#[async_trait]
impl LiveSources for LiveConnectors {
    fn available(&self, provider: &str) -> bool {
        match provider {
            // Public repositories need no token.
            "github" => true,
            "jira" | "confluence" => self.creds_now().atlassian().is_some(),
            "slack" => self.creds_now().slack_bot_token.is_some(),
            "slack-user" => self.creds_now().slack_person().is_some(),
            "google_drive" | "google_chat" => {
                let creds = self.creds_now();
                creds.google(provider).is_some_and(|g| {
                    // A sign-in the platform refused to renew does not read,
                    // unless a service account is there too.
                    g.service_account.is_some()
                        || g.oauth.as_ref().is_some_and(|t| {
                            crate::connector_oauth::refused_lately(self.tenant, provider, t)
                                .is_none()
                        })
                })
            }
            _ => false,
        }
    }

    fn unavailable_why(&self, provider: &str) -> Option<String> {
        let connector = match provider {
            "jira" | "confluence" => "atlassian",
            "slack" | "slack-user" => "slack",
            other => other,
        };
        let creds = self.creds_now();
        let tokens = creds.oauth(connector)?;
        crate::connector_oauth::refused_lately(self.tenant, connector, tokens)
    }

    async fn github_tree(&self, repo: &str) -> Result<GithubTree, String> {
        let snapshot = korestra_connector_github::build_repo_map(
            &self.github().await?,
            &Self::repo(repo)?,
            None,
        )
        .await
        .map_err(|e| e.to_string())?;
        Ok(GithubTree {
            commit: snapshot.commit_sha,
            paths: snapshot
                .entries
                .into_iter()
                .filter(|e| e.kind == korestra_connector_github::TreeEntryKind::Blob)
                .map(|e| e.path)
                .collect(),
            truncated: snapshot.truncated,
        })
    }

    async fn github_file(&self, repo: &str, commit: &str, path: &str) -> Result<String, String> {
        korestra_connector_github::fetch_file_text(
            &self.github().await?,
            &Self::repo(repo)?,
            path,
            commit,
        )
        .await
        .map(|(text, _)| text)
        .map_err(|e| e.to_string())
    }

    async fn github_search_code(&self, repo: &str, query: &str) -> Result<Vec<String>, String> {
        Ok(self.github_search_code_page(repo, query, 1).await?.paths)
    }

    async fn github_search_code_page(
        &self,
        repo: &str,
        query: &str,
        page: usize,
    ) -> Result<CodePage, String> {
        let page = page.max(1);
        // GitHub's index, always inside the one repository; it gives at most
        // 1000 results.
        if self.creds_now().github().is_some() {
            let q = format!("{} repo:{repo}", quoted(query));
            let body = self
                .github()
                .await?
                .get(&format!(
                    "/search/code?q={}&per_page={GITHUB_CODE_PAGE}&page={page}",
                    korestra_connector_http::encode_path_segment(&q)
                ))
                .await
                .map_err(|e| e.to_string())?;
            let total = body["total_count"].as_u64().unwrap_or(0);
            if total > 0 {
                let paths: Vec<String> = body["items"]
                    .as_array()
                    .map(|items| {
                        items
                            .iter()
                            .filter_map(|i| i["path"].as_str().map(String::from))
                            .collect()
                    })
                    .unwrap_or_default();
                let reach = total.min(1000);
                return Ok(CodePage {
                    more: !paths.is_empty() && ((page * GITHUB_CODE_PAGE) as u64) < reach,
                    paths,
                    total: Some(total),
                });
            }
        }
        // GitHub only indexes repositories with recent activity (and needs a
        // token); otherwise search the text files of the repository itself,
        // bounded, a page of matches at a time.
        let tree = self.github_tree(repo).await?;
        let words: Vec<String> = query.split_whitespace().map(|w| w.to_lowercase()).collect();
        let skip = (page - 1) * GITHUB_CODE_PAGE;
        let mut matched = 0;
        let mut found = Vec::new();
        let mut more = false;
        for path in tree
            .paths
            .iter()
            .filter(|p| is_text_path(p))
            .take(GREP_FILES * page)
        {
            let Ok(text) = self.github_file(repo, &tree.commit, path).await else {
                continue;
            };
            let lower = text.to_lowercase();
            if !words.is_empty() && words.iter().all(|w| lower.contains(w)) {
                matched += 1;
                if matched <= skip {
                    continue;
                }
                if found.len() >= GITHUB_CODE_PAGE {
                    more = true;
                    break;
                }
                found.push(path.clone());
            }
        }
        Ok(CodePage {
            paths: found,
            total: None,
            more,
        })
    }

    async fn github_commits(&self, repo: &str, limit: usize) -> Result<Vec<LiveCommit>, String> {
        let r = Self::repo(repo)?;
        let body = self
            .github()
            .await?
            .get(&format!(
                "/repos/{}/{}/commits?per_page={limit}",
                korestra_connector_http::encode_path_segment(&r.owner),
                korestra_connector_http::encode_path_segment(&r.name)
            ))
            .await
            .map_err(|e| e.to_string())?;
        Ok(body
            .as_array()
            .map(|list| {
                list.iter()
                    .map(|c| LiveCommit {
                        sha: str_at(c, &["sha"]).to_string(),
                        message: str_at(c, &["commit", "message"]).to_string(),
                        author: str_at(c, &["commit", "author", "name"]).to_string(),
                        date: str_at(c, &["commit", "author", "date"]).to_string(),
                    })
                    .collect()
            })
            .unwrap_or_default())
    }

    async fn github_issues(
        &self,
        repo: &str,
        state: &str,
        since: Option<&str>,
        page: usize,
    ) -> Result<Vec<LiveIssue>, String> {
        let r = Self::repo(repo)?;
        // A date is enough for the model; GitHub wants a timestamp.
        let since = since.map(|d| {
            if d.len() == 10 {
                format!("{d}T00:00:00Z")
            } else {
                d.to_string()
            }
        });
        let found = korestra_connector_github::list_issues_since(
            &self.github().await?,
            &r,
            state,
            page.max(1) as u64,
            GITHUB_ISSUES_PAGE as u64,
            since.as_deref(),
        )
        .await
        .map_err(|e| e.to_string())?;
        Ok(found
            .into_iter()
            .map(|i| LiveIssue {
                number: i.number,
                title: i.title,
                state: i.state,
                is_pull_request: i.is_pull_request,
                updated_at: i.updated_at,
                comments: i.comments,
                author: i.author,
            })
            .collect())
    }

    async fn github_issue(&self, repo: &str, number: u64) -> Result<LiveDoc, String> {
        let r = Self::repo(repo)?;
        let d = korestra_connector_github::read_issue_discussion(&self.github().await?, &r, number)
            .await
            .map_err(|e| e.to_string())?;
        let record = serde_json::json!({
            "kind": if d.is_pull_request { "pull_request" } else { "issue" },
            "repo": d.repo,
            "number": d.number,
            "title": d.title,
            "state": d.state,
            "author": d.author,
            "created_at": d.created_at,
            "updated_at": d.updated_at,
            "merged_at": d.merged_at,
            "url": d.url,
            "body": d.body,
            "comments": d.comments,
            "reviews": d.reviews,
            "review_comments": d.review_comments.iter().map(|c| serde_json::json!({
                "id": c.id, "author": c.author, "created_at": c.created_at, "path": c.path,
                "line": c.line, "in_reply_to": c.in_reply_to, "body": c.body,
            })).collect::<Vec<_>>(),
            "truncated": d.truncated,
            "unreadable": d.unreadable,
        });
        let mut text = format!(
            "{} #{} ({}{}) by {}, updated {}\n\n{}",
            if d.is_pull_request {
                "Pull request"
            } else {
                "Issue"
            },
            d.number,
            d.state,
            d.merged_at
                .as_deref()
                .map(|m| format!(", merged {m}"))
                .unwrap_or_default(),
            d.author.as_deref().unwrap_or("unknown"),
            d.updated_at,
            d.body
        );
        text.push_str(&crate::reference_index::github_discussion(&record));
        Ok(LiveDoc {
            container: d.repo.clone(),
            title: format!("#{} {}", d.number, d.title),
            text,
            record,
        })
    }

    async fn github_tree_at(
        &self,
        repo: &str,
        reference: Option<&str>,
    ) -> Result<GithubTree, String> {
        let Some(reference) = reference.map(str::trim).filter(|r| !r.is_empty()) else {
            return self.github_tree(repo).await;
        };
        let client = self.github().await?;
        let r = Self::repo(repo)?;
        let (sha, _) = korestra_connector_github::resolve_commit(&client, &r, reference)
            .await
            .map_err(|e| e.to_string())?;
        let snapshot = korestra_connector_github::build_repo_map(&client, &r, Some(&sha))
            .await
            .map_err(|e| e.to_string())?;
        Ok(GithubTree {
            commit: snapshot.commit_sha,
            paths: snapshot
                .entries
                .into_iter()
                .filter(|e| e.kind == korestra_connector_github::TreeEntryKind::Blob)
                .map(|e| e.path)
                .collect(),
            truncated: snapshot.truncated,
        })
    }

    async fn github_pull_request(
        &self,
        repo: &str,
        number: u64,
    ) -> Result<korestra_connector_github::PullRequestRead, String> {
        korestra_connector_github::read_pull_request(
            &self.github().await?,
            &Self::repo(repo)?,
            number,
            korestra_connector_github::MAX_PATCH_CHARS,
        )
        .await
        .map_err(|e| e.to_string())
    }

    async fn github_commit(&self, repo: &str, sha: &str) -> Result<GithubCommitRead, String> {
        let client = self.github().await?;
        let r = Self::repo(repo)?;
        let commit = korestra_connector_github::get_commit(
            &client,
            &r,
            sha,
            korestra_connector_github::MAX_PATCH_CHARS,
        )
        .await
        .map_err(|e| e.to_string())?;
        let (checks, unreadable) =
            korestra_connector_github::commit_checks(&client, &r, &commit.sha)
                .await
                .unwrap_or_else(|e| (vec![], vec![format!("checks: {e}")]));
        Ok(GithubCommitRead {
            commit,
            checks,
            unreadable,
        })
    }

    async fn github_compare(
        &self,
        repo: &str,
        base: &str,
        head: &str,
    ) -> Result<korestra_connector_github::Comparison, String> {
        korestra_connector_github::compare_range(
            &self.github().await?,
            &Self::repo(repo)?,
            base,
            head,
            korestra_connector_github::MAX_PATCH_CHARS,
        )
        .await
        .map_err(|e| e.to_string())
    }

    async fn github_get(&self, path: &str) -> Result<Value, String> {
        self.github().await?.get(path).await.map_err(|e| match e {
            korestra_connector_github::GithubError::NotFound => {
                format!("not found on GitHub: {path}")
            }
            other => other.to_string(),
        })
    }

    async fn confluence_find(
        &self,
        scope: &ConfluenceScope,
        query: &str,
        since: Option<&str>,
    ) -> Result<Vec<LiveHit>, String> {
        let mut clauses = vec!["type = page".to_string()];
        let mut place = Vec::new();
        if !scope.spaces.is_empty() {
            place.push(format!("space in ({})", in_list(&scope.spaces)));
        }
        if !scope.roots.is_empty() {
            let ids = in_list(&scope.roots);
            place.push(format!("ancestor in ({ids})"));
            place.push(format!("id in ({ids})"));
        }
        if !place.is_empty() {
            clauses.push(format!("({})", place.join(" OR ")));
        }
        if !query.trim().is_empty() {
            clauses.push(format!("text ~ \"{}\"", quoted(query)));
        }
        if let Some(day) = since.and_then(cql_day) {
            clauses.push(format!("lastmodified >= \"{day}\""));
        }
        let cql = format!("{} ORDER BY lastmodified DESC", clauses.join(" AND "));
        self.confluence_cql(&cql, 20).await
    }

    async fn confluence_node(&self, id: &str) -> Result<ConfluenceNode, String> {
        let connector = self.confluence().await?;
        let client = connector.client();
        let enc = korestra_connector_http::encode_path_segment(id);
        // Content ids are unique across types: a page, else a folder, a
        // whiteboard, a database or a smart link.
        let mut found = None;
        let mut first_err = None;
        for kind in CONFLUENCE_KINDS {
            match client.get(&format!("/wiki/api/v2/{kind}s/{enc}")).await {
                Ok(body) => {
                    found = Some((kind, body));
                    break;
                }
                Err(e) => {
                    first_err.get_or_insert(e.to_string());
                }
            }
        }
        let Some((kind, body)) = found else {
            return Err(format!(
                "no page, folder, whiteboard, database or smart link {id}: {}",
                first_err.unwrap_or_default()
            ));
        };
        // `/spaces/<KEY>/…`, else the space by id.
        let webui = str_at(&body, &["_links", "webui"]);
        let mut space = webui
            .strip_prefix("/spaces/")
            .and_then(|rest| rest.split('/').next())
            .unwrap_or("")
            .to_string();
        if space.is_empty() {
            let s = client
                .get(&format!(
                    "/wiki/api/v2/spaces/{}",
                    korestra_connector_http::encode_path_segment(str_at(&body, &["spaceId"]))
                ))
                .await
                .map_err(|e| e.to_string())?;
            space = str_at(&s, &["key"]).to_string();
        }
        let above = client
            .get(&format!("/wiki/api/v2/{kind}s/{enc}/ancestors?limit=250"))
            .await
            .map_err(|e| e.to_string())?;
        Ok(ConfluenceNode {
            id: id.to_string(),
            kind: kind.to_string(),
            title: str_at(&body, &["title"]).to_string(),
            space,
            ancestors: above["results"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .map(|r| str_at(r, &["id"]).to_string())
                        .filter(|i| !i.is_empty())
                        .collect()
                })
                .unwrap_or_default(),
        })
    }

    async fn confluence_content(&self, node: &ConfluenceNode) -> Result<LiveDoc, String> {
        let kind = match node.kind.as_str() {
            k @ ("whiteboard" | "database" | "embed") => k,
            other => return Err(format!("a {other} is read with confluence_read_page")),
        };
        let connector = self.confluence().await?;
        let body = connector
            .client()
            .get(&format!(
                "/wiki/api/v2/{kind}s/{}",
                korestra_connector_http::encode_path_segment(&node.id)
            ))
            .await
            .map_err(|e| e.to_string())?;
        let person = |v: &Value| {
            let v = v.clone();
            let connector = &connector;
            async move { connector.person(&v).await }
        };
        let author = person(&body["authorId"]).await;
        let owner = person(&body["ownerId"]).await;
        let changed_by = person(&body["version"]["authorId"]).await;
        let site = self.creds_now().atlassian_site_url().unwrap_or_default();
        let webui = str_at(&body, &["_links", "webui"]);
        let link = if webui.is_empty() {
            String::new()
        } else if webui.starts_with("http") {
            webui.to_string()
        } else {
            format!("{site}/wiki{webui}")
        };
        let what = match kind {
            "whiteboard" => "whiteboard",
            "database" => "database",
            _ => "smart link",
        };
        let title = str_at(&body, &["title"]).to_string();
        let mut text = format!("Confluence {what} \"{title}\" in space {}.\n", node.space);
        if let Some(a) = &author {
            text.push_str(&format!(
                "Made by {a} on {}.\n",
                str_at(&body, &["createdAt"])
            ));
        }
        if let Some(o) = owner.as_ref().filter(|o| Some(*o) != author.as_ref()) {
            text.push_str(&format!("Owned by {o}.\n"));
        }
        if let Some(n) = body["version"]["number"].as_u64() {
            text.push_str(&format!(
                "Version {n}, changed {}{}.\n",
                str_at(&body, &["version", "createdAt"]),
                changed_by
                    .as_ref()
                    .map(|c| format!(" by {c}"))
                    .unwrap_or_default()
            ));
        }
        let parent = str_at(&body, &["parentId"]);
        if !parent.is_empty() {
            text.push_str(&format!(
                "Under {} {parent}.\n",
                str_at(&body, &["parentType"])
            ));
        }
        let embed_url = str_at(&body, &["embedUrl"]).to_string();
        if !embed_url.is_empty() {
            text.push_str(&format!("It shows {embed_url}\n"));
        }
        if !link.is_empty() {
            text.push_str(&format!("Open it: {link}\n"));
        }
        if kind != "embed" {
            text.push_str(&format!(
                "Confluence's API does not give this {what}'s content.\n"
            ));
        }
        let record = serde_json::json!({
            "kind": format!("confluence_{kind}"),
            "id": node.id,
            "space_key": node.space,
            "title": title,
            "author": author,
            "owner": owner,
            "created_at": body["createdAt"],
            "version_number": body["version"]["number"],
            "version_created_at": body["version"]["createdAt"],
            "version_author": changed_by,
            "parent_id": body["parentId"],
            "parent_type": body["parentType"],
            "embed_url": (!embed_url.is_empty()).then_some(embed_url),
            "url": link,
            "native_version": body["version"]["number"].as_u64().map(|n| n.to_string()),
            "body_text": text,
        });
        Ok(LiveDoc {
            container: node.space.clone(),
            title,
            text,
            record,
        })
    }

    async fn confluence_children(
        &self,
        node: &ConfluenceNode,
        cursor: Option<&str>,
    ) -> Result<ConfluenceChildren, String> {
        let kind = match node.kind.as_str() {
            k @ ("page" | "folder" | "whiteboard" | "database" | "embed") => k,
            other => return Err(format!("a {other} has no children to list")),
        };
        let mut path = format!(
            "/wiki/api/v2/{kind}s/{}/direct-children?limit={CONFLUENCE_CHILDREN_PAGE}",
            korestra_connector_http::encode_path_segment(&node.id)
        );
        if let Some(c) = cursor {
            path.push_str(&format!(
                "&cursor={}",
                korestra_connector_http::encode_path_segment(c)
            ));
        }
        let body = self
            .confluence()
            .await?
            .client()
            .get(&path)
            .await
            .map_err(|e| e.to_string())?;
        Ok(ConfluenceChildren {
            children: body["results"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .map(|r| ConfluenceNode {
                            id: str_at(r, &["id"]).to_string(),
                            kind: str_at(r, &["type"]).to_string(),
                            title: str_at(r, &["title"]).to_string(),
                            ..Default::default()
                        })
                        .filter(|c| !c.id.is_empty())
                        .collect()
                })
                .unwrap_or_default(),
            next: next_cursor(str_at(&body, &["_links", "next"])),
        })
    }

    async fn confluence_under(&self, id: &str, roots: &[String]) -> Result<bool, String> {
        if roots.is_empty() {
            return Ok(false);
        }
        let ids = in_list(roots);
        let cql = format!(
            "id = \"{}\" AND (ancestor in ({ids}) OR id in ({ids}))",
            quoted(id)
        );
        Ok(!self.confluence_cql(&cql, 1).await?.is_empty())
    }

    async fn jira_find(
        &self,
        scope: &JiraScope,
        query: &str,
        since: Option<&str>,
    ) -> Result<Vec<LiveHit>, String> {
        let jql = jira_query(scope, query, since, None);
        self.jira_jql(&jql, 20).await
    }

    async fn jira_jql_search(&self, jql: &str, limit: usize) -> Result<Vec<LiveHit>, String> {
        self.jira_jql(jql, limit).await
    }

    async fn jira_matches(&self, key: &str, jql: &str) -> Result<bool, String> {
        Ok(!self
            .jira_jql(&jira_match_query(key, jql), 1)
            .await?
            .is_empty())
    }

    async fn jira_board_filter(&self, board: &str) -> Result<String, String> {
        let board = board.trim();
        if board.is_empty() || !board.chars().all(|c| c.is_ascii_digit()) {
            return Err(format!("{board:?} is not a board id"));
        }
        let body = self
            .jira()
            .await?
            .client()
            .get(&format!("/rest/agile/1.0/board/{board}/configuration"))
            .await
            .map_err(|e| format!("board {board}: {e}"))?;
        let id = body["filter"]["id"]
            .as_str()
            .map(String::from)
            .or_else(|| body["filter"]["id"].as_i64().map(|n| n.to_string()))
            .ok_or_else(|| format!("board {board} names no filter"))?;
        Ok(format!("filter = {id}"))
    }

    async fn jira_board(&self, board: &str) -> Result<JiraBoard, String> {
        let board = board.trim();
        if board.is_empty() || !board.chars().all(|c| c.is_ascii_digit()) {
            return Err(format!("{board:?} is not a board id"));
        }
        let jira = self.jira().await?;
        let client = jira.client();
        let about = client
            .get(&format!("/rest/agile/1.0/board/{board}"))
            .await
            .map_err(|e| format!("board {board}: {e}"))?;
        let config = client
            .get(&format!("/rest/agile/1.0/board/{board}/configuration"))
            .await
            .map_err(|e| format!("board {board}: {e}"))?;
        let id_of = |v: &Value| {
            v.as_str()
                .map(String::from)
                .or_else(|| v.as_i64().map(|n| n.to_string()))
                .unwrap_or_default()
        };
        let filter_id = id_of(&config["filter"]["id"]);
        // The filter's JQL: refused when the filter is not shared with the
        // credentials — said, never guessed.
        let filter = if filter_id.is_empty() {
            Value::Null
        } else {
            client
                .get(&format!("/rest/api/3/filter/{filter_id}"))
                .await
                .unwrap_or(Value::Null)
        };
        // Columns list status ids; their names come from Jira's status list.
        let names: std::collections::BTreeMap<String, String> = client
            .get("/rest/api/3/status")
            .await
            .ok()
            .and_then(|v| v.as_array().cloned())
            .unwrap_or_default()
            .iter()
            .map(|st| (id_of(&st["id"]), str_at(st, &["name"]).to_string()))
            .collect();
        let columns = config["columnConfig"]["columns"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|c| {
                let statuses = c["statuses"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|st| {
                        let id = id_of(&st["id"]);
                        names.get(&id).cloned().unwrap_or(id)
                    })
                    .collect();
                (str_at(c, &["name"]).to_string(), statuses)
            })
            .collect();
        let location = if about["location"].is_object() {
            &about["location"]
        } else {
            &config["location"]
        };
        Ok(JiraBoard {
            id: board.to_string(),
            name: str_at(&about, &["name"]).to_string(),
            kind: str_at(&about, &["type"]).to_string(),
            project_key: str_at(location, &["projectKey"]).to_string(),
            project_name: str_at(location, &["projectName"]).to_string(),
            filter_id,
            filter_name: str_at(&filter, &["name"]).to_string(),
            filter_owner: str_at(&filter, &["owner", "displayName"]).to_string(),
            jql: str_at(&filter, &["jql"]).to_string(),
            sub_query: str_at(&config, &["subQuery", "query"]).to_string(),
            columns,
        })
    }

    async fn jira_under(&self, key: &str, issues: &[String]) -> Result<bool, String> {
        if issues.is_empty() {
            return Ok(false);
        }
        let keys = in_list(issues);
        let jql = format!(
            "key = \"{}\" AND (key in ({keys}) OR parent in ({keys}))",
            quoted(key)
        );
        Ok(!self.jira_jql(&jql, 1).await?.is_empty())
    }

    async fn github_commits_in(
        &self,
        repo: &str,
        path: Option<&str>,
        since: Option<&str>,
        limit: usize,
    ) -> Result<Vec<LiveCommit>, String> {
        let r = Self::repo(repo)?;
        let mut url = format!(
            "/repos/{}/{}/commits?per_page={limit}",
            korestra_connector_http::encode_path_segment(&r.owner),
            korestra_connector_http::encode_path_segment(&r.name)
        );
        if let Some(p) = path.filter(|p| !p.trim().is_empty()) {
            url.push_str(&format!(
                "&path={}",
                korestra_connector_http::encode_path_segment(p.trim_matches('/'))
            ));
        }
        if let Some(since) = since {
            url.push_str(&format!(
                "&since={}",
                korestra_connector_http::encode_path_segment(since)
            ));
        }
        let body = self
            .github()
            .await?
            .get(&url)
            .await
            .map_err(|e| e.to_string())?;
        Ok(body
            .as_array()
            .map(|list| {
                list.iter()
                    .map(|c| LiveCommit {
                        sha: str_at(c, &["sha"]).to_string(),
                        message: str_at(c, &["commit", "message"]).to_string(),
                        author: str_at(c, &["commit", "author", "name"]).to_string(),
                        date: str_at(c, &["commit", "author", "date"]).to_string(),
                    })
                    .collect()
            })
            .unwrap_or_default())
    }

    async fn confluence_search(
        &self,
        spaces: &[String],
        query: &str,
    ) -> Result<Vec<LiveHit>, String> {
        // No spaces named: every space the credential reads (local mode).
        let cql = if spaces.is_empty() {
            format!("type = page AND text ~ \"{}\"", quoted(query))
        } else {
            format!(
                "type = page AND space in ({}) AND text ~ \"{}\"",
                in_list(spaces),
                quoted(query)
            )
        };
        let body = self
            .confluence()
            .await?
            .client()
            .get(&format!(
                "/wiki/rest/api/search?cql={}&limit=10",
                korestra_connector_http::encode_path_segment(&cql)
            ))
            .await
            .map_err(|e| e.to_string())?;
        Ok(body["results"]
            .as_array()
            .map(|results| {
                results
                    .iter()
                    .map(|r| LiveHit {
                        id: str_at(r, &["content", "id"]).to_string(),
                        title: strip_markup(str_at(r, &["content", "title"])),
                        container: str_at(r, &["resultGlobalContainer", "displayUrl"])
                            .rsplit('/')
                            .next()
                            .unwrap_or("")
                            .to_string(),
                        excerpt: strip_markup(str_at(r, &["excerpt"])),
                    })
                    .filter(|h| !h.id.is_empty())
                    .collect()
            })
            .unwrap_or_default())
    }

    async fn confluence_page(&self, id: &str) -> Result<LiveDoc, String> {
        let connector = self.confluence().await?;
        // With its updates: who changed it, when, and the text each left
        //  — what a reference keeps.
        let page = connector
            .observe_page_with_history(id, None, None, None)
            .await
            .map_err(|e| e.to_string())?;
        // The page names its space by id; the key is what sources configure.
        let space = connector
            .client()
            .get(&format!(
                "/wiki/api/v2/spaces/{}",
                korestra_connector_http::encode_path_segment(&page.space_id)
            ))
            .await
            .map_err(|e| e.to_string())?;
        // Comments with their passages and replies.
        let comments: Vec<Value> = page
            .comments
            .iter()
            .filter(|c| !c.body_text.trim().is_empty())
            .filter_map(|c| serde_json::to_value(c).ok())
            .collect();
        let text = format!(
            "{}{}",
            page.body_text,
            crate::reference_index::comment_lines_of(&comments)
        );
        let space_key = str_at(&space, &["key"]).to_string();
        let record = serde_json::json!({
            "kind": "confluence_page",
            "id": page.id,
            "space_id": page.space_id,
            "space_key": space_key,
            "title": page.title,
            "body_text": page.body_text,
            "status": page.status,
            "version_number": page.version_number,
            "version_created_at": page.version_created_at,
            "version_author": page.version_author,
            "parent_id": page.parent_id,
            "ancestor_ids": page.ancestor_ids,
            "comments": page.comments,
            "labels": page.labels,
            "content_hash": page.content_hash,
            "native_version": page.native_version,
            "versions": page.versions,
        });
        Ok(LiveDoc {
            container: space_key,
            title: page.title,
            text,
            record,
        })
    }

    async fn jira_search(&self, projects: &[String], query: &str) -> Result<Vec<LiveHit>, String> {
        // No projects named: every project the credential reads (local mode).
        let jql = if projects.is_empty() {
            format!("text ~ \"{}\" ORDER BY updated DESC", quoted(query))
        } else {
            format!(
                "project in ({}) AND text ~ \"{}\" ORDER BY updated DESC",
                in_list(projects),
                quoted(query)
            )
        };
        let body = self
            .jira()
            .await?
            .client()
            .get(&format!(
                "/rest/api/3/search/jql?jql={}&maxResults=10&fields=summary,status,updated",
                korestra_connector_http::encode_path_segment(&jql)
            ))
            .await
            .map_err(|e| e.to_string())?;
        Ok(body["issues"]
            .as_array()
            .map(|issues| {
                issues
                    .iter()
                    .map(|i| {
                        let key = str_at(i, &["key"]).to_string();
                        LiveHit {
                            container: key.split('-').next().unwrap_or("").to_string(),
                            id: key,
                            title: str_at(i, &["fields", "summary"]).to_string(),
                            excerpt: format!(
                                "status {}, updated {}",
                                str_at(i, &["fields", "status", "name"]),
                                str_at(i, &["fields", "updated"])
                            ),
                        }
                    })
                    .collect()
            })
            .unwrap_or_default())
    }

    async fn jira_issue(&self, key: &str) -> Result<LiveDoc, String> {
        let issue = self
            .jira()
            .await?
            .observe_issue(key, None)
            .await
            .map_err(|e| e.to_string())?;
        let mut text = format!(
            "Status: {}\nType: {}\nAssignee: {}\nReporter: {}\nLabels: {}\nUpdated: {}\n\n{}",
            issue.status_name,
            issue.issue_type.as_deref().unwrap_or("unknown"),
            issue.assignee.as_deref().unwrap_or("unassigned"),
            issue.reporter.as_deref().unwrap_or("unknown"),
            issue.labels.join(", "),
            issue.updated,
            issue.description_text
        );
        if !issue.custom_fields.is_empty() {
            text.push('\n');
            for (name, val) in &issue.custom_fields {
                if val.contains('\n') {
                    text.push_str(&format!("\n{name}:\n{val}"));
                } else {
                    text.push_str(&format!("\n{name}: {val}"));
                }
            }
        }
        for c in &issue.comments {
            if !c.body_text.trim().is_empty() {
                text.push_str(&format!(
                    "\nComment by {}: {}",
                    c.author.as_deref().unwrap_or("unknown"),
                    c.body_text.trim()
                ));
            }
        }
        let record = serde_json::json!({
            "kind": "jira_issue",
            "key": issue.key,
            "project": issue.project_key,
            "summary": issue.summary,
            "description_text": issue.description_text,
            "status": { "name": issue.status_name, "category": issue.status_category },
            "issue_type": issue.issue_type,
            "created": issue.created,
            "updated": issue.updated,
            "reporter": issue.reporter,
            "assignee": issue.assignee,
            "labels": issue.labels,
            "components": issue.components,
            "custom_fields": issue.custom_fields,
            "comments": issue.comments,
            "changelog": issue.changelog,
            "changelog_complete": issue.changelog_complete,
            "native_version": issue.native_version,
        });
        Ok(LiveDoc {
            container: issue.project_key.clone(),
            title: format!("{}: {}", issue.key, issue.summary),
            text,
            record,
        })
    }

    async fn slack_history(
        &self,
        channel: &str,
        limit: usize,
        before: Option<&str>,
        as_user: bool,
    ) -> Result<(Vec<LiveMessage>, Option<String>), String> {
        let chunk = self
            .slack(as_user)
            .await?
            .history_range(channel, None, None, before, limit)
            .await
            .map_err(|e| e.to_string())?;
        slack_read_or_refusal(
            channel,
            to_live(chunk.messages),
            &chunk.gaps,
            chunk.continue_before,
        )
    }

    async fn slack_thread(
        &self,
        channel: &str,
        ts: &str,
        after: Option<&str>,
        as_user: bool,
    ) -> Result<(Vec<LiveMessage>, Option<String>), String> {
        let chunk = self
            .slack(as_user)
            .await?
            .thread_range(channel, None, ts, after, SLACK_THREAD_PAGE)
            .await
            .map_err(|e| e.to_string())?;
        slack_read_or_refusal(
            channel,
            to_live(chunk.messages),
            &chunk.gaps,
            chunk.continue_after,
        )
    }

    async fn slack_kind(&self, channel: &str, as_user: bool) -> Result<String, String> {
        let body = self
            .slack(as_user)
            .await?
            .client()
            .get(&format!(
                "/api/conversations.info?channel={}",
                korestra_connector_http::encode_path_segment(channel)
            ))
            .await
            .map_err(|e| e.to_string())?;
        Ok(channel_kind(&body["channel"]).to_string())
    }

    async fn slack_channel_name(
        &self,
        channel: &str,
        as_user: bool,
    ) -> Result<Option<String>, String> {
        let body = self
            .slack(as_user)
            .await?
            .client()
            .get(&format!(
                "/api/conversations.info?channel={}",
                korestra_connector_http::encode_path_segment(channel)
            ))
            .await
            .map_err(|e| e.to_string())?;
        Ok(body["channel"]["name"].as_str().map(str::to_string))
    }

    async fn slack_conversations(
        &self,
        include_dms: bool,
    ) -> Result<Vec<LiveConversation>, String> {
        let slack = self.slack(true).await?;
        // The user's own conversations only: listing a large workspace's
        // every channel takes minutes.
        let (channels, _gaps) = slack
            .member_conversations()
            .await
            .map_err(|e| e.to_string())?;
        let users = slack.users_list().await.unwrap_or_default();
        Ok(channels
            .into_iter()
            .filter(|c| include_dms || (c.kind != "im" && c.kind != "mpim"))
            .map(|c| {
                LiveConversation {
                    label: korestra_connector_slack::SlackConnector::<
                        korestra_connector_http::ReqwestTransport,
                    >::conversation_label(&c, &users),
                    id: c.id,
                    kind: c.kind,
                    // `users.conversations` lists only what the person is in;
                    // its answer often gives no `is_member`.
                    is_member: true,
                }
            })
            .collect())
    }

    async fn slack_all_conversations(
        &self,
        as_user: bool,
    ) -> Result<(Vec<LiveConversation>, Option<String>), String> {
        let slack = self.slack(as_user).await?;
        let users = slack.users_list().await.unwrap_or_default();
        let mut seen = std::collections::BTreeSet::new();
        let mut out = Vec::new();
        let mut take = |channels: Vec<korestra_connector_slack::SlackChannel>| {
            for c in channels {
                if seen.insert(c.id.clone()) {
                    out.push(LiveConversation {
                        label: korestra_connector_slack::SlackConnector::<
                            korestra_connector_http::ReqwestTransport,
                        >::conversation_label(&c, &users),
                        id: c.id,
                        kind: c.kind,
                        is_member: c.is_member,
                    });
                }
            }
        };
        // The user's own conversations first (DMs, group DMs, private
        // channels): a bot has none of its own to list beyond the workspace's.
        if as_user {
            let (mine, _) = slack
                .member_conversations()
                .await
                .map_err(|e| e.to_string())?;
            // `users.conversations` lists only what the person is in.
            take(
                mine.into_iter()
                    .map(|mut c| {
                        c.is_member = true;
                        c
                    })
                    .collect(),
            );
        }
        let note = match slack.list_channels_bounded(SLACK_LIST_PAGES).await {
            Ok((all, gaps)) => {
                take(all);
                gaps.iter().find_map(|g| match g {
                    korestra_connectors::Gap::Truncated { reason, .. } => Some(reason.clone()),
                    _ => None,
                })
            }
            // What the person is in is still listed.
            Err(e) if !out.is_empty() => Some(format!(
                "the workspace's channel list could not be read: {e}"
            )),
            Err(e) => return Err(e.to_string()),
        };
        Ok((out, note))
    }

    async fn slack_search(&self, query: &str, page: usize) -> Result<LiveSlackSearch, String> {
        let page = page.clamp(1, SLACK_SEARCH_MAX_PAGE);
        let mut path = format!(
            "/api/search.messages?query={}&count={SLACK_SEARCH_PER_PAGE}&sort=timestamp",
            korestra_connector_http::encode_path_segment(query)
        );
        if page > 1 {
            path.push_str(&format!("&page={page}"));
        }
        let body = self
            .slack(true)
            .await?
            .client()
            .get(&path)
            .await
            .map_err(|e| e.to_string())?;
        let found = &body["messages"];
        let number = |v: &Value| v.as_u64().map(|n| n as usize);
        let hits: Vec<LiveSlackHit> = found["matches"]
            .as_array()
            .map(|matches| {
                matches
                    .iter()
                    .map(|m| {
                        let ch = &m["channel"];
                        let kind = channel_kind(ch).to_string();
                        let name = str_at(ch, &["name"]).to_string();
                        let ts = str_at(m, &["ts"]).to_string();
                        let thread_ts = {
                            let direct = str_at(m, &["thread_ts"]);
                            if !direct.is_empty() {
                                Some(direct.to_string())
                            } else {
                                reqwest::Url::parse(str_at(m, &["permalink"]))
                                    .ok()
                                    .and_then(|u| {
                                        u.query_pairs()
                                            .find(|(k, _)| k == "thread_ts")
                                            .map(|(_, v)| v.into_owned())
                                    })
                                    .filter(|t| !t.is_empty())
                            }
                        };
                        LiveSlackHit {
                            channel: str_at(ch, &["id"]).to_string(),
                            label: match kind.as_str() {
                                "im" => format!("DM with {}", str_at(m, &["username"])),
                                "mpim" => "group DM".to_string(),
                                _ => name,
                            },
                            kind,
                            ts,
                            thread_ts,
                            user: [str_at(m, &["username"]), str_at(m, &["user"])]
                                .into_iter()
                                .find(|u| !u.is_empty())
                                .unwrap_or("unknown")
                                .to_string(),
                            text: str_at(m, &["text"]).to_string(),
                        }
                    })
                    .collect()
            })
            .unwrap_or_default();
        // `paging` on the classic shape, `pagination` on the newer one.
        let total = number(&found["paging"]["total"])
            .or_else(|| number(&found["pagination"]["total_count"]))
            .or_else(|| number(&found["total"]))
            .unwrap_or(hits.len());
        let pages = number(&found["paging"]["pages"])
            .or_else(|| number(&found["pagination"]["page_count"]))
            .unwrap_or_else(|| total.div_ceil(SLACK_SEARCH_PER_PAGE))
            .clamp(1, SLACK_SEARCH_MAX_PAGE);
        Ok(LiveSlackSearch {
            hits,
            page,
            pages,
            total,
        })
    }

    async fn slack_users(&self, as_user: bool) -> Result<BTreeMap<String, String>, String> {
        Ok(self
            .slack(as_user)
            .await?
            .users_list()
            .await
            .map_err(|e| e.to_string())?
            .into_iter()
            .map(|(id, (_, display))| (id, display))
            .collect())
    }

    async fn github_account_owners(&self) -> Result<Vec<String>, String> {
        let gh = self.github().await?;
        let me = gh.get("/user").await.map_err(|e| e.to_string())?;
        let mut out: Vec<String> = me["login"].as_str().map(String::from).into_iter().collect();
        // Organizations are a bonus: a token without `read:org` still has
        // its own account.
        if let Ok(orgs) = gh.get("/user/orgs?per_page=100").await {
            for o in orgs.as_array().cloned().unwrap_or_default() {
                if let Some(login) = o["login"].as_str() {
                    out.push(login.to_string());
                }
            }
        }
        Ok(out)
    }

    async fn images_of(&self, provider: &str, item: &str) -> Result<Vec<LiveImage>, String> {
        Ok(self
            .attachments_of(provider, item)
            .await?
            .into_iter()
            .filter(|(_, image)| *image)
            .map(|(f, _)| LiveImage {
                url: f.url,
                name: f.name,
                media_type: f.media_type,
            })
            .collect())
    }

    async fn fetch_image(
        &self,
        provider: &str,
        url: &str,
        as_user: bool,
    ) -> Result<(String, Vec<u8>), String> {
        self.fetch_source(provider, url, as_user, MAX_IMAGE_DOWNLOAD, "image")
            .await
    }

    async fn files_of(&self, provider: &str, item: &str) -> Result<Vec<LiveFile>, String> {
        Ok(self
            .attachments_of(provider, item)
            .await?
            .into_iter()
            .filter(|(_, image)| !image)
            .map(|(f, _)| f)
            .collect())
    }

    async fn fetch_file(
        &self,
        provider: &str,
        url: &str,
        as_user: bool,
    ) -> Result<(String, Vec<u8>), String> {
        self.fetch_source(provider, url, as_user, MAX_FILE_DOWNLOAD, "file")
            .await
    }

    async fn drive_search(
        &self,
        query: &str,
        since: Option<&str>,
        page: Option<&str>,
    ) -> Result<(Vec<korestra_connector_google::DriveFile>, Option<String>), String> {
        self.google("google_drive")
            .await?
            .drive_search(query, since, DRIVE_PAGE, page)
            .await
            .map_err(|e| e.to_string())
    }

    async fn drive_children(
        &self,
        folder: &str,
        page: Option<&str>,
    ) -> Result<(Vec<korestra_connector_google::DriveFile>, Option<String>), String> {
        let (google, folder) = self.drive_client(folder).await?;
        google
            .drive_children(&folder, DRIVE_PAGE, page)
            .await
            .map_err(|e| e.to_string())
    }

    async fn drive_file(&self, id: &str) -> Result<korestra_connector_google::DriveFile, String> {
        let (google, id) = self.drive_client(id).await?;
        google.drive_file(&id).await.map_err(|e| e.to_string())
    }

    async fn drive_read(&self, id: &str) -> Result<DriveRead, String> {
        let (google, id) = self.drive_client(id).await?;
        let id = id.as_str();
        let file = google.drive_file(id).await.map_err(|e| e.to_string())?;
        if file.is_folder() {
            return Err(format!("{id} is a folder: list it with drive_list_folder"));
        }
        let (text, note, sheets, media) = match google.drive_content(&file).await {
            Ok((kind, bytes)) => {
                // Exports carry no extension in their name: give the reader
                // the one the export has.
                let name = match file.mime_type.as_str() {
                    korestra_connector_google::DOCUMENT => format!("{}.md", file.name),
                    korestra_connector_google::SPREADSHEET => format!("{}.xlsx", file.name),
                    korestra_connector_google::PRESENTATION => format!("{}.txt", file.name),
                    korestra_connector_google::DRAWING => format!("{}.png", file.name),
                    _ => file.name.clone(),
                };
                let read = korestra_attachments::prepare(
                    &name,
                    Some(&kind),
                    &bytes,
                    &korestra_attachments::Limits::default(),
                );
                let sheets = if file.mime_type == korestra_connector_google::SPREADSHEET
                    || name.ends_with(".xlsx")
                    || name.ends_with(".xls")
                    || name.ends_with(".ods")
                {
                    korestra_attachments::spreadsheet_grids(&bytes)
                } else {
                    Vec::new()
                };
                let text = read.text.unwrap_or_default();
                let media = if text.trim().is_empty() {
                    crate::chat::source_files::media_kind(read.kind, read.meta["scanned"] == true)
                        .map(|kind| match read.model_bytes {
                            Some((b, t)) => (kind, t, b),
                            None => (kind, read.media_type.clone(), bytes.clone()),
                        })
                } else {
                    None
                };
                (text, read.note, sheets, media)
            }
            Err(e) => (String::new(), Some(e.to_string()), Vec::new(), None),
        };
        let comments = google.drive_comments(id, 200).await.unwrap_or_default();
        let revisions = google.drive_revisions(id, 100).await.unwrap_or_default();
        Ok(DriveRead {
            file,
            text,
            note,
            comments,
            revisions,
            sheets,
            media,
        })
    }

    async fn drive_under(&self, id: &str, roots: &[String]) -> Result<bool, String> {
        self.google("google_drive")
            .await?
            .drive_under(id, roots, 30)
            .await
            .map_err(|e| e.to_string())
    }

    async fn gchat_spaces(&self) -> Result<Vec<korestra_connector_google::ChatSpace>, String> {
        let google = self.google("google_chat").await?;
        let mut out = Vec::new();
        let mut page: Option<String> = None;
        for _ in 0..10 {
            let (spaces, next) = google
                .chat_spaces(page.as_deref())
                .await
                .map_err(|e| e.to_string())?;
            out.extend(spaces);
            match next {
                Some(n) => page = Some(n),
                None => break,
            }
        }
        Ok(out)
    }

    async fn gchat_space(
        &self,
        space: &str,
    ) -> Result<korestra_connector_google::ChatSpace, String> {
        self.google("google_chat")
            .await?
            .chat_space(space)
            .await
            .map_err(|e| e.to_string())
    }

    async fn gchat_messages(
        &self,
        space: &str,
        query: &korestra_connector_google::ChatQuery,
    ) -> Result<(Vec<korestra_connector_google::ChatMessage>, Option<String>), String> {
        self.google("google_chat")
            .await?
            .chat_messages(space, query)
            .await
            .map_err(|e| e.to_string())
    }

    async fn find_references(
        &self,
        provider: &str,
        query: &str,
        since: Option<&str>,
        scope: &ReferenceScope,
        limit: usize,
    ) -> Result<Vec<LiveReference>, String> {
        let limit = limit.clamp(1, 50);
        let phrase = quoted(query);
        let day = since.and_then(search_day);
        let site = self.creds_now().atlassian_site_url().unwrap_or_default();
        match provider {
            "jira" => {
                let jql = match &day {
                    Some(d) => format!(
                        "text ~ \"\\\"{phrase}\\\"\" AND updated >= \"{d}\" ORDER BY updated DESC"
                    ),
                    None => format!("text ~ \"\\\"{phrase}\\\"\" ORDER BY updated DESC"),
                };
                let body = self
                    .jira()
                    .await?
                    .client()
                    .get(&format!(
                        "/rest/api/3/search/jql?jql={}&maxResults={limit}&fields=summary,updated",
                        korestra_connector_http::encode_path_segment(&jql)
                    ))
                    .await
                    .map_err(|e| e.to_string())?;
                let mut out = Vec::new();
                for i in body["issues"].as_array().cloned().unwrap_or_default() {
                    let key = str_at(&i, &["key"]).to_string();
                    let updated = str_at(&i, &["fields", "updated"]).to_string();
                    let Ok(doc) = self.jira_issue(&key).await else {
                        continue;
                    };
                    out.push(LiveReference {
                        provider: "jira".into(),
                        url: Some(format!("{site}/browse/{key}")),
                        id: key,
                        container: doc.container,
                        title: doc.title,
                        text: doc.text,
                        updated,
                    });
                }
                Ok(out)
            }
            "confluence" => {
                let cql = match &day {
                    Some(d) => format!(
                        "type = page AND text ~ \"\\\"{phrase}\\\"\" AND lastmodified >= \"{d}\""
                    ),
                    None => format!("type = page AND text ~ \"\\\"{phrase}\\\"\""),
                };
                let body = self
                    .confluence()
                    .await?
                    .client()
                    .get(&format!(
                        "/wiki/rest/api/search?cql={}&limit={limit}",
                        korestra_connector_http::encode_path_segment(&cql)
                    ))
                    .await
                    .map_err(|e| e.to_string())?;
                let mut out = Vec::new();
                for r in body["results"].as_array().cloned().unwrap_or_default() {
                    let id = str_at(&r, &["content", "id"]).to_string();
                    if id.is_empty() {
                        continue;
                    }
                    let updated = str_at(&r, &["lastModified"]).to_string();
                    let Ok(doc) = self.confluence_page(&id).await else {
                        continue;
                    };
                    out.push(LiveReference {
                        provider: "confluence".into(),
                        url: Some(format!("{site}/wiki/pages/viewpage.action?pageId={id}")),
                        id,
                        container: doc.container,
                        title: doc.title,
                        text: doc.text,
                        updated,
                    });
                }
                Ok(out)
            }
            "github" => {
                if scope.github_owners.is_empty() {
                    return Ok(vec![]);
                }
                let mut out = Vec::new();
                // Repositories whose name, description or README say it:
                // stored as their description and README.
                let gh = self.github().await?;
                let body = gh
                    .get(&format!(
                        "/search/repositories?q={}&per_page={limit}&sort=updated&order=desc",
                        korestra_connector_http::encode_path_segment(&github_repository_query(
                            &phrase,
                            &scope.github_owners,
                            since
                        ))
                    ))
                    .await
                    .map_err(|e| e.to_string())?;
                for r in body["items"].as_array().cloned().unwrap_or_default() {
                    let full = str_at(&r, &["full_name"]).to_string();
                    if full.is_empty() {
                        continue;
                    }
                    let readme = match gh.get(&format!("/repos/{full}/readme")).await {
                        Ok(v) => decode_base64_text(str_at(&v, &["content"])),
                        Err(_) => String::new(),
                    };
                    let topics = r["topics"]
                        .as_array()
                        .map(|t| {
                            t.iter()
                                .filter_map(|x| x.as_str())
                                .collect::<Vec<_>>()
                                .join(", ")
                        })
                        .unwrap_or_default();
                    let mut text = format!("GitHub repository {full}\n");
                    if !str_at(&r, &["description"]).is_empty() {
                        text.push_str(&format!("Description: {}\n", str_at(&r, &["description"])));
                    }
                    if !topics.is_empty() {
                        text.push_str(&format!("Topics: {topics}\n"));
                    }
                    if !readme.trim().is_empty() {
                        text.push_str("\nREADME:\n");
                        text.push_str(&readme.chars().take(20_000).collect::<String>());
                    }
                    let updated = [str_at(&r, &["pushed_at"]), str_at(&r, &["updated_at"])]
                        .into_iter()
                        .max()
                        .unwrap_or("")
                        .to_string();
                    out.push(LiveReference {
                        provider: "github".into(),
                        id: full.clone(),
                        title: format!("repository {full}"),
                        text,
                        url: Some(str_at(&r, &["html_url"]).to_string()),
                        updated,
                        container: full,
                    });
                }
                // GitHub requires `is:issue` or `is:pull-request` (422 otherwise).
                for q in github_reference_queries(&phrase, &scope.github_owners, since) {
                    let body = gh
                        .get(&format!(
                            "/search/issues?q={}&per_page={limit}&sort=updated&order=desc",
                            korestra_connector_http::encode_path_segment(&q)
                        ))
                        .await
                        .map_err(|e| e.to_string())?;
                    for i in body["items"].as_array().cloned().unwrap_or_default() {
                        let repo = str_at(&i, &["repository_url"])
                            .split("/repos/")
                            .nth(1)
                            .unwrap_or("")
                            .to_string();
                        let number = i["number"].as_u64().unwrap_or(0);
                        let kind = if i.get("pull_request").is_some() {
                            "pull request"
                        } else {
                            "issue"
                        };
                        out.push(LiveReference {
                            provider: "github".into(),
                            id: format!("{repo}#{number}"),
                            title: format!("{kind} #{number}: {}", str_at(&i, &["title"])),
                            text: str_at(&i, &["body"]).chars().take(8_000).collect(),
                            url: Some(str_at(&i, &["html_url"]).to_string()),
                            updated: str_at(&i, &["updated_at"]).to_string(),
                            container: repo,
                        });
                    }
                }
                out.truncate(limit * 2);
                Ok(out)
            }
            "slack" => {
                let mut q = format!("\"{phrase}\"");
                if let Some(d) = &day {
                    q.push_str(&format!(" after:{d}"));
                }
                // Page through the results until `limit` channel hits.
                let mut hits = Vec::new();
                for page in 1..=SLACK_SEARCH_MAX_PAGE {
                    let got = self.slack_search(&q, page).await?;
                    let last = got.hits.is_empty() || page >= got.pages;
                    // Group DMs included: looking everywhere reads all the
                    // person's Slack — but never a
                    // one-to-one DM, one person's talk with another.
                    hits.extend(got.hits.into_iter().filter(|h| h.kind != "im"));
                    if last || hits.len() >= limit {
                        break;
                    }
                }
                Ok(hits
                    .into_iter()
                    .take(limit)
                    .map(|h| LiveReference {
                        provider: "slack".into(),
                        id: format!("{}:{}", h.channel, h.ts),
                        title: format!("#{} message by {}", h.label, h.user),
                        text: h.text,
                        url: None,
                        updated: h.ts,
                        container: h.channel,
                    })
                    .collect())
            }
            other => Err(format!("reference search is not supported for {other}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A read Slack refused (`not_in_channel`, `channel_not_found`, …) was a
    /// coverage gap the live tool dropped: the agent was told "0 messages".
    #[test]
    fn images_are_fetched_only_from_the_providers_own_hosts() {
        let none: Vec<String> = vec![];
        assert_eq!(
            image_host(
                "slack",
                "https://files.slack.com/files-pri/T1-F1/a.png",
                &none
            ),
            Some(true)
        );
        assert_eq!(
            image_host("slack", "https://evil.example/a.png", &none),
            None
        );
        assert_eq!(
            image_host("slack", "http://files.slack.com/a.png", &none),
            None
        );
        assert_eq!(
            image_host(
                "github",
                "https://github.com/user-attachments/assets/1",
                &none
            ),
            Some(true)
        );
        assert_eq!(
            image_host(
                "github",
                "https://private-user-images.githubusercontent.com/1/a.png?jwt=x",
                &none
            ),
            Some(false),
            "a signed media host gets no token"
        );
        assert_eq!(
            image_host("github", "https://github.com.evil.example/a.png", &none),
            None
        );
        let site = vec!["https://acme.atlassian.net".to_string()];
        assert_eq!(
            image_host(
                "jira",
                "https://acme.atlassian.net/rest/api/3/attachment/content/1",
                &site
            ),
            Some(true)
        );
        assert_eq!(
            image_host("jira", "https://other.atlassian.net/x.png", &site),
            None
        );
        // A test stand-in on plain HTTP is only the configured one.
        let local = vec!["http://127.0.0.1:9999".to_string()];
        assert_eq!(
            image_host("slack", "http://127.0.0.1:9999/f.png", &local),
            Some(true)
        );
        assert_eq!(
            image_host("slack", "http://127.0.0.1:8888/f.png", &local),
            None
        );
    }

    #[test]
    fn a_refused_slack_read_is_an_error_naming_slacks_reason() {
        let refused = korestra_connectors::Gap::Truncated {
            scope: "membership:C0C29".into(),
            reason: "slack api error: channel_not_found".into(),
        };
        let err = slack_read_or_refusal("C0C29", vec![], std::slice::from_ref(&refused), None)
            .unwrap_err();
        assert!(
            err.contains("C0C29") && err.contains("channel_not_found"),
            "{err}"
        );
        // Messages read before a refusal are still what was read.
        let one = LiveMessage {
            ts: "1.1".into(),
            user: "U1".into(),
            text: "hello".into(),
            thread_ts: None,
            edited_at: None,
            latest_reply: None,
            images: vec![],
            files: vec![],
        };
        let (read, more) =
            slack_read_or_refusal("C0C29", vec![one], &[refused], Some("1.1".into())).unwrap();
        assert_eq!((read.len(), more.as_deref()), (1, Some("1.1")));
        // Nothing refused, nothing there: an empty channel.
        assert!(slack_read_or_refusal("C1", vec![], &[], None)
            .unwrap()
            .0
            .is_empty());
    }

    /// Confluence's v2 `_links.next`, as the owner's site returned it: the
    /// cursor is what continues the listing, decoded once.
    #[test]
    fn the_next_page_cursor_is_read_from_links_next() {
        assert_eq!(
            next_cursor(
                "/wiki/api/v2/pages/491635/direct-children?limit=2&cursor=eyJpZCI6IjM0NzM0MTAifQ=="
            ),
            Some("eyJpZCI6IjM0NzM0MTAifQ==".into())
        );
        assert_eq!(
            next_cursor("/wiki/api/v2/folders/1/direct-children?cursor=a%3D%3D&limit=100"),
            Some("a==".into())
        );
        assert_eq!(next_cursor(""), None);
        assert_eq!(
            next_cursor("/wiki/api/v2/folders/1/direct-children?limit=100"),
            None
        );
    }

    /// Every `jira_search` once answered 400. A linked Jira
    /// search (`/issues/?jql=… ORDER BY created DESC`) became a scope filter
    /// with its ORDER BY, and `(… ORDER BY …)` is not JQL — Jira: "Expecting
    /// ')' but got 'ORDER'". A filter's order is dropped; the search's own
    /// order (or the default) ends the query, once.
    #[test]
    fn a_linked_search_with_an_order_is_still_valid_jql() {
        let scope = JiraScope {
            filters: vec!["project = SNA AND component = NPO ORDER BY created DESC".into()],
            ..Default::default()
        };
        assert_eq!(
            jira_query(&scope, "", Some("2026-09-25"), None),
            "((project = SNA AND component = NPO)) AND updated >= \"2026-09-25\" \
             ORDER BY updated DESC"
        );
        assert_eq!(
            jira_query(
                &scope,
                "",
                Some("2026-09-25"),
                Some("project = SNA AND component = NPO order by created DESC")
            ),
            "((project = SNA AND component = NPO)) AND (project = SNA AND component = NPO) \
             AND updated >= \"2026-09-25\" ORDER BY created DESC"
        );
        // Words that merely look like an order inside a quoted value stay.
        assert_eq!(
            without_order("summary ~ \"order by date\" ORDER BY Rank ASC"),
            "summary ~ \"order by date\""
        );
        assert_eq!(
            without_order("summary ~ \"order by date\""),
            "summary ~ \"order by date\""
        );
    }

    /// `jira_read_issue` once answered "Error in the JQL Query:
    /// Expecting ')' before the end of the query". Reading an issue inside
    /// linked filters joins them as `(f1) OR (f2)`; stripping the order from
    /// the joined text cut from the first filter's ORDER BY to the end,
    /// closing parentheses included. Every ORDER BY goes, wherever it is.
    #[test]
    fn an_issue_read_inside_linked_searches_is_still_valid_jql() {
        let joined = "(project = SNA AND component = NPO ORDER BY created DESC) OR (filter = 5)";
        assert_eq!(
            jira_match_query("SNA-41148", joined),
            "key = \"SNA-41148\" AND ((project = SNA AND component = NPO) OR (filter = 5))"
        );
        assert_eq!(
            without_order("(a = 1 ORDER BY b) OR (c = 2 order by d ASC) ORDER BY e DESC"),
            "(a = 1) OR (c = 2)"
        );
        let (filter, order) =
            split_order("(a = 1 ORDER BY b) AND summary ~ \"x) order by\" ORDER BY e DESC");
        assert_eq!(filter, "(a = 1) AND summary ~ \"x) order by\"");
        assert_eq!(order, "ORDER BY e DESC");
    }

    #[test]
    fn github_reference_search_names_issues_and_pull_requests() {
        let q = github_reference_queries("Shreenathji Chemicals", &["pribhupatel".into()], None);
        assert_eq!(
            q,
            vec![
                "\"Shreenathji Chemicals\" is:issue user:pribhupatel".to_string(),
                "\"Shreenathji Chemicals\" is:pull-request user:pribhupatel".to_string(),
            ]
        );
    }

    #[test]
    fn github_repository_search_looks_in_names_descriptions_and_readmes() {
        assert_eq!(
            github_repository_query(
                "SCB backend",
                &["pribhupatel".into(), "acme".into()],
                Some("2026-09-20T10:00:00Z")
            ),
            "\"SCB backend\" in:name,description,readme user:pribhupatel user:acme pushed:>=2026-09-19"
        );
        assert_eq!(decode_base64_text("SGVs\nbG8="), "Hello");
    }

    #[test]
    fn a_query_cannot_break_out_of_its_quotes() {
        assert_eq!(quoted(r#"auth" OR space = "HR"#), "auth  OR space =  HR");
        assert_eq!(in_list(&["SCB".into(), "X\"Y".into()]), "\"SCB\",\"X Y\"");
    }

    #[test]
    fn code_search_reads_source_files_not_assets_or_locks() {
        assert!(is_text_path("app/controllers/auth/login.js"));
        assert!(is_text_path("Dockerfile"));
        assert!(!is_text_path("public/logo.png"));
        assert!(!is_text_path("package-lock.json"));
        assert!(!is_text_path("yarn.lock"));
    }

    #[test]
    fn highlight_markup_is_removed_from_excerpts() {
        assert_eq!(
            strip_markup("the @@@hl@@@token@@@endhl@@@ <b>header</b>"),
            "the token header"
        );
    }
}
