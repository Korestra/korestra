// SPDX-License-Identifier: Apache-2.0
//! Places a project's agents never read.
//!
//! A project admin lists places — a GitHub repository, a path in one or an
//! account; a Slack channel, direct message, group DM or thread; a Jira
//! project or issue; a Confluence space, page or folder — and every live read
//! a run of that project makes goes through [`Excluding`], which sits between
//! the run and the connectors: a read of an excluded place is refused before
//! its API call, the places a search is given lose the excluded ones, and
//! every listing and search result loses excluded items before anyone sees
//! it. What the project agent kept from a place before it was excluded is left
//! out of the references search ([`Excludes::kept_excluded`]).

use std::collections::{BTreeMap, BTreeSet};

use async_trait::async_trait;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::Json;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sqlx::PgPool;
use uuid::Uuid;

use korestra_domain::authz::Action;
use korestra_domain::{ProjectId, ProjectLink};

use crate::caller::{ApiError, Caller};
use crate::live::{
    ConfluenceChildren, ConfluenceNode, ConfluenceScope, GithubCommitRead, GithubTree, JiraBoard,
    JiraScope, LiveCommit, LiveConversation, LiveDoc, LiveFile, LiveHit, LiveImage, LiveIssue,
    LiveMessage, LiveReference, LiveSlackSearch, LiveSources, ReferenceScope,
};
use crate::AppState;

/// Most places one project may exclude.
pub const MAX_EXCLUDES: usize = 500;

/// One excluded place, as listed.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Exclude {
    pub url: String,
    pub provider: String,
    pub container: String,
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub page_id: Option<String>,
    pub label: String,
}

impl From<ProjectLink> for Exclude {
    fn from(l: ProjectLink) -> Self {
        Self {
            url: l.url,
            provider: l.provider,
            container: l.container,
            kind: l.kind,
            page_id: l.page_id,
            label: l.label,
        }
    }
}

fn is_issue_key(s: &str) -> bool {
    s.split_once('-').is_some_and(|(k, n)| {
        k.len() >= 2
            && k.chars().next().is_some_and(|c| c.is_ascii_uppercase())
            && k.chars()
                .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
            && !n.is_empty()
            && n.chars().all(|c| c.is_ascii_digit())
    })
}

fn is_repo_owner(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 100
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

fn is_plain_id(s: &str) -> bool {
    !s.is_empty() && s.len() <= 64 && s.chars().all(|c| c.is_ascii_alphanumeric())
}

/// A connected MCP server's name, as `mcpServers` names it.
fn is_server_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

/// A web address and everything under it: `https://host[:port]/path`, or a
/// bare host (`web:intranet.example.org`) for the whole site.
fn web_entry(text: &str, raw: &str) -> Result<Exclude, String> {
    let raw = raw.trim();
    let with_scheme = if raw.contains("://") {
        raw.to_string()
    } else {
        format!("https://{raw}")
    };
    let url =
        reqwest::Url::parse(&with_scheme).map_err(|_| format!("'{text}' is not a web address"))?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(format!("'{text}' is not an http(s) address"));
    }
    let Some(host) = url.host_str() else {
        return Err(format!("'{text}' names no host"));
    };
    let host = match url.port() {
        Some(p) => format!("{}:{p}", host.to_ascii_lowercase()),
        None => host.to_ascii_lowercase(),
    };
    let prefix = url.path().trim_end_matches('/').to_string();
    Ok(Exclude {
        url: text.to_string(),
        provider: "web".into(),
        label: if prefix.is_empty() {
            format!("Web site {host}")
        } else {
            format!("Web pages under {host}{prefix}")
        },
        container: host,
        kind: "web_page".into(),
        page_id: (!prefix.is_empty()).then_some(prefix),
    })
}

/// Recognise one entry: a link or id the link parser knows, an issue key
/// (`PAY-7`), or `provider:id` when an id alone is ambiguous (`slack:C0123`,
/// `jira:PAY`, `confluence:123456`, `confluence:ENG`, `github:acme/api`).
pub fn parse_entry(raw: &str) -> Result<Exclude, String> {
    let text = raw.trim();
    if text.is_empty() {
        return Err("an empty entry".into());
    }
    let made = |provider: &str, container: String, kind: &str, page: Option<String>| {
        let label = match kind {
            "slack_channel" => format!("Slack conversation {container}"),
            "github_owner" => format!("GitHub account {container}"),
            "jira_issue" => format!("Jira issue {}", page.clone().unwrap_or_default()),
            "jira_project" => format!("Jira project {container}"),
            "confluence_page" => format!("Confluence page {}", page.clone().unwrap_or_default()),
            "confluence_space" => format!("Confluence space {container}"),
            _ => container.clone(),
        };
        Exclude {
            url: text.to_string(),
            provider: provider.into(),
            container,
            kind: kind.into(),
            page_id: page,
            label,
        }
    };
    if let Some((prefix, rest)) = text.split_once(':') {
        let rest = rest.trim();
        match prefix.trim().to_ascii_lowercase().as_str() {
            "mcp" if is_server_name(rest) => {
                return Ok(Exclude {
                    url: text.to_string(),
                    provider: "mcp".into(),
                    container: rest.to_string(),
                    kind: "mcp_server".into(),
                    page_id: None,
                    label: format!("MCP server {rest}"),
                })
            }
            "mcp" => return Err(format!("'{text}' does not name an MCP server")),
            "web" => return web_entry(text, rest),
            "slack" if is_plain_id(rest) => {
                return Ok(made("slack", rest.to_uppercase(), "slack_channel", None))
            }
            "jira" if is_issue_key(&rest.to_uppercase()) => {
                let key = rest.to_uppercase();
                let project = key.split('-').next().unwrap_or_default().to_string();
                return Ok(made("jira", project, "jira_issue", Some(key)));
            }
            "jira" if is_plain_id(rest) => {
                return Ok(made("jira", rest.to_uppercase(), "jira_project", None))
            }
            "confluence" if !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit()) => {
                return Ok(made(
                    "confluence",
                    String::new(),
                    "confluence_page",
                    Some(rest.to_string()),
                ))
            }
            "confluence" if is_plain_id(rest) => {
                return Ok(made(
                    "confluence",
                    rest.to_uppercase(),
                    "confluence_space",
                    None,
                ))
            }
            "github" if !rest.contains('/') && is_repo_owner(rest) => {
                return Ok(made("github", rest.to_lowercase(), "github_owner", None));
            }
            "github" => {
                let link = korestra_domain::parse_link(rest)?;
                if link.provider != "github" {
                    return Err(format!("'{rest}' is not a GitHub repository or account"));
                }
                return Ok(link.into());
            }
            "slack" | "jira" | "confluence" => {
                return Err(format!("'{text}' does not name a {prefix} place"));
            }
            _ => {}
        }
    }
    if is_issue_key(&text.to_uppercase()) && !text.contains('/') {
        let key = text.to_uppercase();
        let project = key.split('-').next().unwrap_or_default().to_string();
        return Ok(made("jira", project, "jira_issue", Some(key)));
    }
    let link = match korestra_domain::parse_link(text) {
        Ok(link) => link,
        // Any other web address: that page and everything under it.
        Err(_) if text.starts_with("https://") || text.starts_with("http://") => {
            return web_entry(text, text)
        }
        Err(e) => return Err(e),
    };
    if matches!(link.kind.as_str(), "jira_filter" | "jira_board") {
        return Err(format!(
            "'{text}' is a Jira filter or board — a search, not a place: exclude its project or \
             issues instead"
        ));
    }
    Ok(link.into())
}

/// A project's excluded places, ready to match.
#[derive(Debug, Clone, Default)]
pub struct Excludes {
    entries: Vec<Exclude>,
    github_owners: BTreeSet<String>,
    github_repos: BTreeSet<String>,
    github_paths: BTreeMap<String, Vec<String>>,
    slack: BTreeSet<String>,
    slack_threads: BTreeSet<(String, String)>,
    jira_projects: BTreeSet<String>,
    jira_issues: BTreeSet<String>,
    confluence_spaces: BTreeSet<String>,
    confluence_roots: BTreeSet<String>,
    /// Google Drive folders (with everything under them) and files.
    drive_roots: BTreeSet<String>,
    /// Google Chat spaces, and threads inside one.
    gchat_spaces: BTreeSet<String>,
    gchat_threads: BTreeSet<(String, String)>,
    /// Web addresses: (host with port, path prefix — empty for the site).
    web: Vec<(String, String)>,
    /// Connected MCP servers, by name (lower case).
    mcp_servers: BTreeSet<String>,
}

impl Excludes {
    pub fn from_entries(entries: Vec<Exclude>) -> Self {
        let mut out = Self::default();
        for e in &entries {
            let page = e.page_id.as_deref().map(str::trim).unwrap_or("");
            match (e.provider.as_str(), e.kind.as_str()) {
                ("github", "github_owner") => {
                    out.github_owners.insert(e.container.to_lowercase());
                }
                ("github", "repository_path") if !page.is_empty() => out
                    .github_paths
                    .entry(e.container.to_lowercase())
                    .or_default()
                    .push(page.trim_matches('/').to_string()),
                ("github", _) => {
                    out.github_repos.insert(e.container.to_lowercase());
                }
                ("slack", "slack_message") => {
                    if let Some(ts) = crate::link_scope::slack_ts(page) {
                        out.slack_threads.insert((e.container.to_uppercase(), ts));
                    }
                }
                ("slack", _) => {
                    out.slack.insert(e.container.to_uppercase());
                }
                ("jira", "jira_issue") if !page.is_empty() => {
                    out.jira_issues.insert(page.to_uppercase());
                }
                ("jira", _) => {
                    out.jira_projects.insert(e.container.to_uppercase());
                }
                ("confluence", "confluence_page" | "confluence_folder") if !page.is_empty() => {
                    out.confluence_roots.insert(page.to_string());
                }
                ("confluence", _) => {
                    out.confluence_spaces.insert(e.container.to_uppercase());
                }
                ("google_drive", _) => {
                    out.drive_roots.insert(e.container.trim().to_string());
                }
                ("google_chat", "gchat_thread") if !page.is_empty() => {
                    out.gchat_threads
                        .insert((gchat_id(&e.container), gchat_id(page)));
                }
                ("google_chat", _) => {
                    out.gchat_spaces.insert(gchat_id(&e.container));
                }
                ("web", _) => out.web.push((
                    e.container.to_ascii_lowercase(),
                    page.trim_end_matches('/').to_string(),
                )),
                ("mcp", _) => {
                    out.mcp_servers
                        .insert(e.container.trim().to_ascii_lowercase());
                }
                _ => {}
            }
        }
        out.entries = entries;
        out
    }

    pub async fn load(pool: &PgPool, tenant: Uuid, project: Uuid) -> Result<Self, sqlx::Error> {
        let rows: Vec<(String, String, String, String, Option<String>, String)> = sqlx::query_as(
            "SELECT url, provider, container, kind, page_id, label FROM project_excludes
              WHERE tenant_id = $1 AND project_id = $2 ORDER BY created_at, id",
        )
        .bind(tenant)
        .bind(project)
        .fetch_all(pool)
        .await?;
        Ok(Self::from_entries(
            rows.into_iter()
                .map(|(url, provider, container, kind, page_id, label)| Exclude {
                    url,
                    provider,
                    container,
                    kind,
                    page_id,
                    label,
                })
                .collect(),
        ))
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn entries(&self) -> &[Exclude] {
        &self.entries
    }

    pub fn github_repo(&self, repo: &str) -> bool {
        let repo = repo.trim().trim_end_matches(".git").to_lowercase();
        let owner = repo.split('/').next().unwrap_or_default();
        self.github_repos.contains(&repo) || self.github_owners.contains(owner)
    }

    pub fn github_owner(&self, owner: &str) -> bool {
        self.github_owners.contains(&owner.trim().to_lowercase())
    }

    pub fn github_path(&self, repo: &str, path: &str) -> bool {
        if self.github_repo(repo) {
            return true;
        }
        let Some(prefixes) = self.github_paths.get(&repo.trim().to_lowercase()) else {
            return false;
        };
        // Fail closed on path traversal (`..` or `\`) when path exclusions
        // are configured for this repository.
        let Some(norm) = crate::link_scope::normalize_repo_path(path) else {
            return true;
        };
        prefixes.iter().any(|p| {
            let p = crate::link_scope::normalize_repo_path(p).unwrap_or_default();
            p.is_empty() || norm == p || norm.starts_with(&format!("{p}/"))
        })
    }

    pub fn slack_channel(&self, channel: &str) -> bool {
        self.slack.contains(&channel.trim().to_uppercase())
    }

    pub fn slack_thread(&self, channel: &str, ts: &str) -> bool {
        self.slack_channel(channel)
            || self
                .slack_threads
                .contains(&(channel.trim().to_uppercase(), ts.trim().to_string()))
    }

    /// An issue (or a project) named directly: its key, or its project.
    pub fn jira_key(&self, key: &str) -> bool {
        let key = key.trim().to_uppercase();
        let project = key.split('-').next().unwrap_or_default();
        self.jira_projects.contains(project) || self.jira_issues.contains(&key)
    }

    pub fn confluence_space(&self, space: &str) -> bool {
        self.confluence_spaces
            .contains(&space.trim().to_uppercase())
    }

    pub fn confluence_root(&self, id: &str) -> bool {
        self.confluence_roots.contains(id.trim())
    }

    /// A Drive file or folder named directly (not what is above it).
    pub fn drive_id(&self, id: &str) -> bool {
        self.drive_roots.contains(id.trim())
    }

    fn drive_root_list(&self) -> Vec<String> {
        self.drive_roots.iter().cloned().collect()
    }

    pub fn gchat_space(&self, space: &str) -> bool {
        self.gchat_spaces.contains(&gchat_id(space))
    }

    pub fn gchat_thread(&self, space: &str, thread: &str) -> bool {
        self.gchat_space(space)
            || self
                .gchat_threads
                .contains(&(gchat_id(space), gchat_id(thread)))
    }

    /// Whether a web address is excluded: its host (and port), and its path
    /// under an excluded prefix.
    pub fn web_url(&self, url: &str) -> bool {
        if self.web.is_empty() {
            return false;
        }
        let Ok(u) = reqwest::Url::parse(url.trim()) else {
            return false;
        };
        let Some(host) = u.host_str() else {
            return false;
        };
        let host = match u.port() {
            Some(p) => format!("{}:{p}", host.to_ascii_lowercase()),
            None => host.to_ascii_lowercase(),
        };
        let path = u.path();
        self.web.iter().any(|(h, prefix)| {
            *h == host
                && (prefix.is_empty() || path == prefix || path.starts_with(&format!("{prefix}/")))
        })
    }

    /// Whether an image's address points into an excluded place:
    /// under an excluded web address, an
    /// attachment of an excluded page or issue, a file of an excluded
    /// repository, an excluded Drive file.
    pub fn image_url(&self, url: &str) -> bool {
        if self.is_empty() {
            return false;
        }
        if self.web_url(url) {
            return true;
        }
        let Ok(u) = reqwest::Url::parse(url.trim()) else {
            return false;
        };
        let host = u.host_str().unwrap_or("").to_ascii_lowercase();
        let segs: Vec<&str> = u.path_segments().map(|s| s.collect()).unwrap_or_default();
        // `/…/attachments/<page or issue>/<file>`.
        if let Some(i) = segs.iter().position(|s| *s == "attachments") {
            if let Some(owner) = segs.get(i + 1) {
                if owner.chars().all(|c| c.is_ascii_digit()) && self.confluence_root(owner) {
                    return true;
                }
                if is_issue_key(&owner.to_uppercase()) && self.jira_key(owner) {
                    return true;
                }
            }
        }
        if host == "github.com" || host == "raw.githubusercontent.com" {
            if let (Some(o), Some(r)) = (segs.first(), segs.get(1)) {
                if self.github_repo(&format!("{o}/{r}")) {
                    return true;
                }
            }
        }
        if host.ends_with("google.com") || host.ends_with("googleusercontent.com") {
            let id = segs
                .iter()
                .position(|s| *s == "d")
                .and_then(|i| segs.get(i + 1).map(|s| s.to_string()))
                .or_else(|| {
                    u.query_pairs()
                        .find(|(k, _)| k == "id")
                        .map(|(_, v)| v.into_owned())
                });
            if id.is_some_and(|id| self.drive_id(&id)) {
                return true;
            }
        }
        false
    }

    /// Whether a connected MCP server is excluded.
    pub fn mcp_server(&self, name: &str) -> bool {
        self.mcp_servers.contains(&name.trim().to_ascii_lowercase())
    }

    fn jira_issue_list(&self) -> Vec<String> {
        self.jira_issues.iter().cloned().collect()
    }

    fn confluence_root_list(&self) -> Vec<String> {
        self.confluence_roots.iter().cloned().collect()
    }

    /// A Confluence page known with its space and the ids above it.
    fn confluence_node_excluded(&self, id: &str, space: &str, ancestors: &[String]) -> bool {
        self.confluence_root(id)
            || (!space.is_empty() && self.confluence_space(space))
            || ancestors.iter().any(|a| self.confluence_root(a))
    }

    /// Whether a place — named as a tool names it — is excluded, without any
    /// call: Slack channel (and thread), GitHub repository (and path), Jira
    /// issue or project, Confluence page id or space key.
    pub fn place(&self, provider: &str, place: &str, item: Option<&str>) -> bool {
        let place = place.trim();
        if place.is_empty() {
            return false;
        }
        match provider {
            "slack" => match item {
                Some(ts) if !ts.trim().is_empty() => self.slack_thread(place, ts),
                _ => self.slack_channel(place),
            },
            "github" => match item {
                Some(path) if !path.trim().is_empty() => self.github_path(place, path),
                _ => self.github_repo(place),
            },
            "jira" => self.jira_key(place),
            "confluence" => {
                if place.chars().all(|c| c.is_ascii_digit()) {
                    self.confluence_root(place)
                } else {
                    self.confluence_space(place)
                }
            }
            "google_drive" => self.drive_id(place),
            "google_chat" => match item {
                Some(t) if !t.trim().is_empty() => self.gchat_thread(place, t),
                _ => self.gchat_space(place),
            },
            _ => false,
        }
    }

    /// Whether a place named by provider, container and an item inside it
    /// (a watched place, a link) is excluded or inside an excluded one.
    pub fn container_item(&self, provider: &str, kind: &str, container: &str, item: &str) -> bool {
        let item = item.trim();
        match provider {
            "slack" => {
                self.slack_channel(container)
                    || crate::link_scope::slack_ts(item)
                        .is_some_and(|ts| self.slack_thread(container, &ts))
            }
            "github" if kind == "github_owner" => self.github_owner(container),
            "github" => self.github_path(container, item),
            "jira" => {
                self.jira_projects
                    .contains(&container.trim().to_uppercase())
                    || (!item.is_empty() && self.jira_key(item))
            }
            "confluence" => {
                self.confluence_space(container) || (!item.is_empty() && self.confluence_root(item))
            }
            "google_drive" => self.drive_id(container) || (!item.is_empty() && self.drive_id(item)),
            "google_chat" => {
                if item.is_empty() {
                    self.gchat_space(container)
                } else {
                    self.gchat_thread(container, item)
                }
            }
            "web" if item.is_empty() => self.web_url(&format!("https://{container}/")),
            "web" => self.web_url(item),
            "mcp" => self.mcp_server(container),
            _ => false,
        }
    }

    /// Whether something the project agent kept came from an excluded place,
    /// from its stored identity (`item_ref`) and record.
    pub fn kept_excluded(&self, provider: &str, item_ref: &str, record: &Value) -> bool {
        if self.is_empty() {
            return false;
        }
        let s = |k: &str| record.get(k).and_then(Value::as_str).unwrap_or("");
        // Reference-search finds keep their place in the record.
        let provider = match provider {
            "reference" => s("provider"),
            p => p,
        };
        match provider {
            "slack" => {
                let (channel, ts) = match item_ref.strip_prefix("slack:") {
                    Some(rest) => {
                        let (c, t) = rest.split_once(':').unwrap_or((rest, ""));
                        (c.to_string(), t.to_string())
                    }
                    None => {
                        let channel = [s("channel"), s("container")]
                            .into_iter()
                            .find(|c| !c.is_empty())
                            .unwrap_or_default()
                            .to_string();
                        let ts = record
                            .get("id")
                            .and_then(Value::as_str)
                            .and_then(|id| id.split_once(':').map(|(_, t)| t.to_string()))
                            .unwrap_or_else(|| s("ts").to_string());
                        (channel, ts)
                    }
                };
                let thread = [s("thread_ts"), ts.as_str()]
                    .into_iter()
                    .find(|t| !t.is_empty())
                    .unwrap_or_default()
                    .to_string();
                self.slack_channel(&channel) || self.slack_thread(&channel, &thread)
            }
            "github" => {
                let (repo, path) = github_place_of(item_ref, record);
                !repo.is_empty() && self.github_path(&repo, &path)
            }
            "jira" => {
                let key = [s("key"), s("id")]
                    .into_iter()
                    .find(|k| !k.is_empty())
                    .map(String::from)
                    .or_else(|| item_ref.strip_prefix("jira:").map(String::from))
                    .unwrap_or_default();
                let project = [s("project"), s("container")]
                    .into_iter()
                    .find(|p| !p.is_empty())
                    .unwrap_or_default();
                (!key.is_empty() && self.jira_key(&key))
                    || (!project.is_empty() && self.jira_projects.contains(&project.to_uppercase()))
            }
            "confluence" => {
                let id = [s("id")]
                    .into_iter()
                    .find(|i| !i.is_empty())
                    .map(String::from)
                    .or_else(|| {
                        item_ref
                            .strip_prefix("confluence:")
                            .and_then(|r| r.rsplit(':').next().map(String::from))
                    })
                    .unwrap_or_default();
                let space = [s("space_key"), s("container")]
                    .into_iter()
                    .find(|k| !k.is_empty())
                    .map(String::from)
                    .or_else(|| {
                        item_ref
                            .strip_prefix("confluence:")
                            .and_then(|r| r.split_once(':').map(|(k, _)| k.to_string()))
                    })
                    .unwrap_or_default();
                let ancestors: Vec<String> = record
                    .get("ancestor_ids")
                    .and_then(Value::as_array)
                    .map(|a| {
                        a.iter()
                            .filter_map(|v| {
                                v.as_str()
                                    .map(String::from)
                                    .or_else(|| v.as_u64().map(|n| n.to_string()))
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                self.confluence_node_excluded(&id, &space, &ancestors)
            }
            "google_drive" => {
                let id = [s("id")]
                    .into_iter()
                    .find(|i| !i.is_empty())
                    .map(String::from)
                    .or_else(|| item_ref.strip_prefix("google_drive:").map(String::from))
                    .unwrap_or_default();
                let parents: Vec<String> = record
                    .get("parents")
                    .and_then(Value::as_array)
                    .map(|a| {
                        a.iter()
                            .filter_map(|v| v.as_str().map(String::from))
                            .collect()
                    })
                    .unwrap_or_default();
                self.drive_id(&id) || parents.iter().any(|p| self.drive_id(p))
            }
            "google_chat" => {
                let space = s("space");
                let thread = s("thread");
                self.gchat_space(space) || (!thread.is_empty() && self.gchat_thread(space, thread))
            }
            "web" => {
                let url = [s("url")]
                    .into_iter()
                    .find(|u| !u.is_empty())
                    .map(String::from)
                    .or_else(|| item_ref.strip_prefix("web:").map(String::from))
                    .unwrap_or_default();
                self.web_url(&url)
            }
            "mcp" => {
                let server = [s("server")]
                    .into_iter()
                    .find(|v| !v.is_empty())
                    .map(String::from)
                    .or_else(|| {
                        item_ref
                            .strip_prefix("mcp:")
                            .and_then(|r| r.split(':').next().map(String::from))
                    })
                    .unwrap_or_default();
                !server.is_empty() && self.mcp_server(&server)
            }
            _ => false,
        }
    }

    /// Why a place is not read: the same words in every mode.
    pub fn refusal(what: &str) -> String {
        format!(
            "{what} is excluded by this project: {product_name} never reads it (a project admin manages \
             the list on Sources → Never read)", product_name = korestra_domain::PRODUCT
        )
    }
}

/// A Chat space or thread id without its `spaces/…/threads/` prefix.
fn gchat_id(s: &str) -> String {
    s.trim()
        .trim_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or("")
        .to_string()
}

/// `owner/repo` and a path from a kept GitHub item's identity or record.
fn github_place_of(item_ref: &str, record: &Value) -> (String, String) {
    let s = |k: &str| record.get(k).and_then(Value::as_str).unwrap_or("");
    let repo = s("repo");
    if !repo.is_empty() {
        return (repo.to_string(), s("path").to_string());
    }
    // `github:acme/api:path`, `github-commit:acme/api:sha`, `github-issue:acme/api#7`.
    if let Some((kind, rest)) = item_ref.split_once(':') {
        if kind.starts_with("github") {
            let (repo, tail) = rest.split_once(':').unwrap_or((rest, ""));
            let repo = repo.split('#').next().unwrap_or(repo);
            let path = if kind == "github" { tail } else { "" };
            return (repo.to_string(), path.to_string());
        }
    }
    // Collected: `github\u{1f}acme/api\u{1f}path`, `acme/api/commit/sha`.
    let mut parts = item_ref.split('\u{1f}');
    if let (Some("github"), Some(repo)) = (parts.next(), parts.next()) {
        return (repo.to_string(), parts.next().unwrap_or("").to_string());
    }
    let segs: Vec<&str> = item_ref.split('/').collect();
    if segs.len() >= 2 {
        return (format!("{}/{}", segs[0], segs[1]), String::new());
    }
    (String::new(), String::new())
}

/// The live sources of one project's run, with its excluded places taken out.
/// Wrap only when the project excludes something.
pub struct Excluding<'a> {
    inner: &'a dyn LiveSources,
    ex: Excludes,
}

impl<'a> Excluding<'a> {
    pub fn new(inner: &'a dyn LiveSources, ex: Excludes) -> Self {
        Self { inner, ex }
    }

    fn repo(&self, repo: &str) -> Result<(), String> {
        if self.ex.github_repo(repo) {
            return Err(Excludes::refusal(&format!("GitHub repository {repo}")));
        }
        Ok(())
    }

    fn path(&self, repo: &str, path: &str) -> Result<(), String> {
        if self.ex.github_path(repo, path) {
            return Err(Excludes::refusal(&format!("{repo}/{path}")));
        }
        Ok(())
    }

    fn channel(&self, channel: &str) -> Result<(), String> {
        if self.ex.slack_channel(channel) {
            return Err(Excludes::refusal(&format!("Slack conversation {channel}")));
        }
        Ok(())
    }

    fn tree(&self, repo: &str, mut tree: GithubTree) -> GithubTree {
        tree.paths.retain(|p| !self.ex.github_path(repo, p));
        tree
    }

    /// Refuse a Confluence page or folder that is excluded or under an
    /// excluded one, before reading it.
    async fn confluence_check(&self, id: &str) -> Result<(), String> {
        let what = || Excludes::refusal(&format!("Confluence page {id}"));
        if self.ex.confluence_root(id) {
            return Err(what());
        }
        if self.ex.confluence_spaces.is_empty() && self.ex.confluence_roots.is_empty() {
            return Ok(());
        }
        match self.inner.confluence_node(id).await {
            Ok(node) => {
                if self
                    .ex
                    .confluence_node_excluded(&node.id, &node.space, &node.ancestors)
                {
                    return Err(what());
                }
                Ok(())
            }
            // Not described: the ancestry check links use decides; a page
            // that cannot be checked is not read.
            Err(_) if !self.ex.confluence_roots.is_empty() => {
                match self
                    .inner
                    .confluence_under(id, &self.ex.confluence_root_list())
                    .await
                {
                    Ok(false) => Ok(()),
                    _ => Err(what()),
                }
            }
            Err(_) => Ok(()),
        }
    }

    /// A Drive file or folder: refused when it, or a folder above it, is
    /// excluded (fails closed if the ancestry check errors).
    async fn drive_check(&self, id: &str) -> Result<(), String> {
        if self.ex.drive_roots.is_empty() {
            return Ok(());
        }
        if self.ex.drive_id(id) {
            return Err(Excludes::refusal(&format!("Google Drive item {id}")));
        }
        match self.inner.drive_under(id, &self.ex.drive_root_list()).await {
            Ok(false) => Ok(()),
            _ => Err(Excludes::refusal(&format!("Google Drive item {id}"))),
        }
    }

    async fn drive_files(
        &self,
        files: Vec<korestra_connector_google::DriveFile>,
    ) -> Vec<korestra_connector_google::DriveFile> {
        if self.ex.drive_roots.is_empty() {
            return files;
        }
        let roots = self.ex.drive_root_list();
        let mut out = Vec::with_capacity(files.len());
        for f in files {
            if self.ex.drive_id(&f.id) || f.parents.iter().any(|p| self.ex.drive_id(p)) {
                continue;
            }
            if matches!(self.inner.drive_under(&f.id, &roots).await, Ok(false)) {
                out.push(f);
            }
        }
        out
    }

    async fn jira_check(&self, key: &str) -> Result<(), String> {
        let what = || Excludes::refusal(&format!("Jira issue {key}"));
        if self.ex.jira_key(key) {
            return Err(what());
        }
        if !self.ex.jira_issues.is_empty() {
            match self.inner.jira_under(key, &self.ex.jira_issue_list()).await {
                Ok(false) => {}
                _ => return Err(what()),
            }
        }
        Ok(())
    }

    async fn confluence_hits(&self, hits: Vec<LiveHit>) -> Vec<LiveHit> {
        let mut out = Vec::new();
        for h in hits {
            if self.ex.confluence_root(&h.id) || self.ex.confluence_space(&h.container) {
                continue;
            }
            if !self.ex.confluence_roots.is_empty()
                && !matches!(
                    self.inner
                        .confluence_under(&h.id, &self.ex.confluence_root_list())
                        .await,
                    Ok(false)
                )
            {
                continue;
            }
            out.push(h);
        }
        out
    }

    async fn jira_hits(&self, hits: Vec<LiveHit>) -> Vec<LiveHit> {
        let mut out = Vec::new();
        for h in hits {
            if self.ex.jira_key(&h.id)
                || (!h.container.is_empty()
                    && self.ex.jira_projects.contains(&h.container.to_uppercase()))
            {
                continue;
            }
            if !self.ex.jira_issues.is_empty()
                && !matches!(
                    self.inner
                        .jira_under(&h.id, &self.ex.jira_issue_list())
                        .await,
                    Ok(false)
                )
            {
                continue;
            }
            out.push(h);
        }
        out
    }

    fn messages(&self, channel: &str, mut messages: Vec<LiveMessage>) -> Vec<LiveMessage> {
        messages.retain(|m| {
            !self.ex.slack_thread(channel, &m.ts)
                && !m
                    .thread_ts
                    .as_deref()
                    .is_some_and(|t| self.ex.slack_thread(channel, t))
        });
        messages
    }

    fn conversations(&self, mut list: Vec<LiveConversation>) -> Vec<LiveConversation> {
        list.retain(|c| !self.ex.slack_channel(&c.id));
        list
    }

    /// A GitHub REST answer without what lies in an excluded repository.
    fn github_value(&self, mut v: Value) -> Value {
        let excluded = |item: &Value| {
            let full = item
                .get("full_name")
                .and_then(Value::as_str)
                .map(String::from)
                .or_else(|| {
                    item.get("repository_url")
                        .and_then(Value::as_str)
                        .and_then(|u| u.split("/repos/").nth(1).map(String::from))
                })
                .or_else(|| {
                    item.get("repository")
                        .and_then(|r| r.get("full_name"))
                        .and_then(Value::as_str)
                        .map(String::from)
                });
            full.is_some_and(|r| self.ex.github_repo(&r))
        };
        if let Some(items) = v.get_mut("items").and_then(Value::as_array_mut) {
            items.retain(|i| !excluded(i));
        } else if let Some(items) = v.as_array_mut() {
            items.retain(|i| !excluded(i));
        }
        v
    }
}

#[async_trait]
impl LiveSources for Excluding<'_> {
    fn available(&self, provider: &str) -> bool {
        self.inner.available(provider)
    }
    fn unavailable_why(&self, provider: &str) -> Option<String> {
        self.inner.unavailable_why(provider)
    }
    fn excluded(&self, provider: &str, place: &str, item: Option<&str>) -> Option<String> {
        self.ex.place(provider, place, item).then(|| {
            let what = match provider {
                "slack" => format!("Slack conversation {place}"),
                "github" => match item.filter(|i| !i.trim().is_empty()) {
                    Some(path) if !self.ex.github_repo(place) => format!("{place}/{path}"),
                    _ => format!("GitHub repository {place}"),
                },
                "jira" => format!("Jira {place}"),
                "confluence" => format!("Confluence {place}"),
                _ => place.to_string(),
            };
            Excludes::refusal(&what)
        })
    }
    async fn github_tree(&self, repo: &str) -> Result<GithubTree, String> {
        self.repo(repo)?;
        Ok(self.tree(repo, self.inner.github_tree(repo).await?))
    }
    async fn github_file(&self, repo: &str, commit: &str, path: &str) -> Result<String, String> {
        self.path(repo, path)?;
        self.inner.github_file(repo, commit, path).await
    }
    async fn github_search_code(&self, repo: &str, query: &str) -> Result<Vec<String>, String> {
        self.repo(repo)?;
        let mut paths = self.inner.github_search_code(repo, query).await?;
        paths.retain(|p| !self.ex.github_path(repo, p));
        Ok(paths)
    }
    async fn github_search_code_page(
        &self,
        repo: &str,
        query: &str,
        page: usize,
    ) -> Result<crate::live::CodePage, String> {
        self.repo(repo)?;
        let mut found = self
            .inner
            .github_search_code_page(repo, query, page)
            .await?;
        found.paths.retain(|p| !self.ex.github_path(repo, p));
        Ok(found)
    }
    async fn github_commits(&self, repo: &str, limit: usize) -> Result<Vec<LiveCommit>, String> {
        self.repo(repo)?;
        self.inner.github_commits(repo, limit).await
    }
    async fn github_issues(
        &self,
        repo: &str,
        state: &str,
        since: Option<&str>,
        page: usize,
    ) -> Result<Vec<LiveIssue>, String> {
        self.repo(repo)?;
        self.inner.github_issues(repo, state, since, page).await
    }
    async fn github_issue(&self, repo: &str, number: u64) -> Result<LiveDoc, String> {
        self.repo(repo)?;
        self.inner.github_issue(repo, number).await
    }
    async fn github_tree_at(
        &self,
        repo: &str,
        reference: Option<&str>,
    ) -> Result<GithubTree, String> {
        self.repo(repo)?;
        Ok(self.tree(repo, self.inner.github_tree_at(repo, reference).await?))
    }
    async fn github_pull_request(
        &self,
        repo: &str,
        number: u64,
    ) -> Result<korestra_connector_github::PullRequestRead, String> {
        self.repo(repo)?;
        let mut pr = self.inner.github_pull_request(repo, number).await?;
        pr.files.retain(|f| !self.ex.github_path(repo, &f.path));
        Ok(pr)
    }
    async fn github_commit(&self, repo: &str, sha: &str) -> Result<GithubCommitRead, String> {
        self.repo(repo)?;
        let mut c = self.inner.github_commit(repo, sha).await?;
        c.commit
            .files
            .retain(|f| !self.ex.github_path(repo, &f.path));
        Ok(c)
    }
    async fn github_compare(
        &self,
        repo: &str,
        base: &str,
        head: &str,
    ) -> Result<korestra_connector_github::Comparison, String> {
        self.repo(repo)?;
        let mut cmp = self.inner.github_compare(repo, base, head).await?;
        cmp.files.retain(|f| !self.ex.github_path(repo, &f.path));
        Ok(cmp)
    }
    async fn github_get(&self, path: &str) -> Result<Value, String> {
        if let Some(rest) = path.strip_prefix("/repos/") {
            let clean = rest.split(['?', '#']).next().unwrap_or(rest);
            let mut segs = clean.split('/');
            if let (Some(owner), Some(name)) = (segs.next(), segs.next()) {
                let repo = format!("{owner}/{name}");
                self.repo(&repo)?;
                if let Some("contents") = segs.next() {
                    let file_path = segs.collect::<Vec<_>>().join("/");
                    if self.ex.github_path(&repo, &file_path) {
                        return Err(Excludes::refusal(&format!("{repo}/{file_path}")));
                    }
                }
            }
        }
        Ok(self.github_value(self.inner.github_get(path).await?))
    }
    async fn confluence_search(
        &self,
        spaces: &[String],
        query: &str,
    ) -> Result<Vec<LiveHit>, String> {
        let kept: Vec<String> = spaces
            .iter()
            .filter(|s| !self.ex.confluence_space(s))
            .cloned()
            .collect();
        if !spaces.is_empty() && kept.is_empty() {
            return Ok(vec![]);
        }
        let hits = self.inner.confluence_search(&kept, query).await?;
        Ok(self.confluence_hits(hits).await)
    }
    async fn confluence_page(&self, id: &str) -> Result<LiveDoc, String> {
        self.confluence_check(id).await?;
        let doc = self.inner.confluence_page(id).await?;
        if self.ex.confluence_space(&doc.container) {
            return Err(Excludes::refusal(&format!(
                "Confluence space {}",
                doc.container
            )));
        }
        Ok(doc)
    }
    async fn jira_search(&self, projects: &[String], query: &str) -> Result<Vec<LiveHit>, String> {
        let kept: Vec<String> = projects
            .iter()
            .filter(|p| !self.ex.jira_projects.contains(&p.to_uppercase()))
            .cloned()
            .collect();
        if !projects.is_empty() && kept.is_empty() {
            return Ok(vec![]);
        }
        let hits = self.inner.jira_search(&kept, query).await?;
        Ok(self.jira_hits(hits).await)
    }
    async fn jira_issue(&self, key: &str) -> Result<LiveDoc, String> {
        self.jira_check(key).await?;
        self.inner.jira_issue(key).await
    }
    async fn slack_history(
        &self,
        channel: &str,
        limit: usize,
        before: Option<&str>,
        as_user: bool,
    ) -> Result<(Vec<LiveMessage>, Option<String>), String> {
        self.channel(channel)?;
        let (messages, more) = self
            .inner
            .slack_history(channel, limit, before, as_user)
            .await?;
        Ok((self.messages(channel, messages), more))
    }
    async fn slack_thread(
        &self,
        channel: &str,
        ts: &str,
        after: Option<&str>,
        as_user: bool,
    ) -> Result<(Vec<LiveMessage>, Option<String>), String> {
        self.channel(channel)?;
        if self.ex.slack_thread(channel, ts) {
            return Err(Excludes::refusal(&format!("Slack thread {channel} {ts}")));
        }
        self.inner.slack_thread(channel, ts, after, as_user).await
    }
    async fn slack_kind(&self, channel: &str, as_user: bool) -> Result<String, String> {
        self.channel(channel)?;
        self.inner.slack_kind(channel, as_user).await
    }
    async fn slack_channel_name(
        &self,
        channel: &str,
        as_user: bool,
    ) -> Result<Option<String>, String> {
        self.channel(channel)?;
        self.inner.slack_channel_name(channel, as_user).await
    }
    async fn slack_conversations(
        &self,
        include_dms: bool,
    ) -> Result<Vec<LiveConversation>, String> {
        Ok(self.conversations(self.inner.slack_conversations(include_dms).await?))
    }
    async fn slack_all_conversations(
        &self,
        as_user: bool,
    ) -> Result<(Vec<LiveConversation>, Option<String>), String> {
        let (list, note) = self.inner.slack_all_conversations(as_user).await?;
        Ok((self.conversations(list), note))
    }
    async fn slack_search(&self, query: &str, page: usize) -> Result<LiveSlackSearch, String> {
        let mut found = self.inner.slack_search(query, page).await?;
        found.hits.retain(|h| {
            !self.ex.slack_thread(&h.channel, &h.ts)
                && !h
                    .thread_ts
                    .as_deref()
                    .is_some_and(|t| self.ex.slack_thread(&h.channel, t))
        });
        Ok(found)
    }
    async fn slack_users(&self, as_user: bool) -> Result<BTreeMap<String, String>, String> {
        self.inner.slack_users(as_user).await
    }
    async fn github_account_owners(&self) -> Result<Vec<String>, String> {
        let mut owners = self.inner.github_account_owners().await?;
        owners.retain(|o| !self.ex.github_owner(o));
        Ok(owners)
    }
    async fn confluence_find(
        &self,
        scope: &ConfluenceScope,
        query: &str,
        since: Option<&str>,
    ) -> Result<Vec<LiveHit>, String> {
        let narrowed = ConfluenceScope {
            spaces: scope
                .spaces
                .iter()
                .filter(|s| !self.ex.confluence_space(s))
                .cloned()
                .collect(),
            roots: scope
                .roots
                .iter()
                .filter(|r| !self.ex.confluence_root(r))
                .cloned()
                .collect(),
        };
        let given = !scope.spaces.is_empty() || !scope.roots.is_empty();
        if given && narrowed.spaces.is_empty() && narrowed.roots.is_empty() {
            return Ok(vec![]);
        }
        let hits = self.inner.confluence_find(&narrowed, query, since).await?;
        Ok(self.confluence_hits(hits).await)
    }
    async fn confluence_node(&self, id: &str) -> Result<ConfluenceNode, String> {
        if self.ex.confluence_root(id) {
            return Err(Excludes::refusal(&format!("Confluence page {id}")));
        }
        let node = self.inner.confluence_node(id).await?;
        if self
            .ex
            .confluence_node_excluded(&node.id, &node.space, &node.ancestors)
        {
            return Err(Excludes::refusal(&format!("Confluence {} {id}", node.kind)));
        }
        Ok(node)
    }
    async fn confluence_content(&self, node: &ConfluenceNode) -> Result<LiveDoc, String> {
        if self
            .ex
            .confluence_node_excluded(&node.id, &node.space, &node.ancestors)
        {
            return Err(Excludes::refusal(&format!(
                "Confluence {} {}",
                node.kind, node.id
            )));
        }
        self.inner.confluence_content(node).await
    }
    async fn confluence_children(
        &self,
        node: &ConfluenceNode,
        cursor: Option<&str>,
    ) -> Result<ConfluenceChildren, String> {
        if self
            .ex
            .confluence_node_excluded(&node.id, &node.space, &node.ancestors)
        {
            return Err(Excludes::refusal(&format!(
                "Confluence {} {}",
                node.kind, node.id
            )));
        }
        let mut out = self.inner.confluence_children(node, cursor).await?;
        out.children.retain(|c| !self.ex.confluence_root(&c.id));
        Ok(out)
    }
    async fn confluence_under(&self, id: &str, roots: &[String]) -> Result<bool, String> {
        self.inner.confluence_under(id, roots).await
    }
    async fn jira_find(
        &self,
        scope: &JiraScope,
        query: &str,
        since: Option<&str>,
    ) -> Result<Vec<LiveHit>, String> {
        let narrowed = JiraScope {
            projects: scope
                .projects
                .iter()
                .filter(|p| !self.ex.jira_projects.contains(&p.to_uppercase()))
                .cloned()
                .collect(),
            issues: scope
                .issues
                .iter()
                .filter(|k| !self.ex.jira_key(k))
                .cloned()
                .collect(),
            filters: scope.filters.clone(),
        };
        let given = !scope.projects.is_empty() || !scope.issues.is_empty();
        if given
            && narrowed.projects.is_empty()
            && narrowed.issues.is_empty()
            && narrowed.filters.is_empty()
        {
            return Ok(vec![]);
        }
        let hits = self.inner.jira_find(&narrowed, query, since).await?;
        Ok(self.jira_hits(hits).await)
    }
    async fn jira_under(&self, key: &str, issues: &[String]) -> Result<bool, String> {
        self.inner.jira_under(key, issues).await
    }
    async fn jira_jql_search(&self, jql: &str, limit: usize) -> Result<Vec<LiveHit>, String> {
        let hits = self.inner.jira_jql_search(jql, limit).await?;
        Ok(self.jira_hits(hits).await)
    }
    async fn jira_matches(&self, key: &str, jql: &str) -> Result<bool, String> {
        self.inner.jira_matches(key, jql).await
    }
    async fn jira_board_filter(&self, board: &str) -> Result<String, String> {
        self.inner.jira_board_filter(board).await
    }
    async fn jira_board(&self, board: &str) -> Result<JiraBoard, String> {
        let b = self.inner.jira_board(board).await?;
        if !b.project_key.is_empty()
            && self
                .ex
                .jira_projects
                .contains(&b.project_key.to_uppercase())
        {
            return Err(Excludes::refusal(&format!(
                "Jira project {}",
                b.project_key
            )));
        }
        Ok(b)
    }
    async fn github_commits_in(
        &self,
        repo: &str,
        path: Option<&str>,
        since: Option<&str>,
        limit: usize,
    ) -> Result<Vec<LiveCommit>, String> {
        self.repo(repo)?;
        if let Some(p) = path {
            self.path(repo, p)?;
        }
        self.inner.github_commits_in(repo, path, since, limit).await
    }
    async fn images_of(&self, provider: &str, item: &str) -> Result<Vec<LiveImage>, String> {
        match provider {
            "jira" => self.jira_check(item).await?,
            "confluence" => self.confluence_check(item).await?,
            _ => {}
        }
        self.inner.images_of(provider, item).await
    }
    async fn fetch_image(
        &self,
        provider: &str,
        url: &str,
        as_user: bool,
    ) -> Result<(String, Vec<u8>), String> {
        // Only images of items this wrapper let through, and never one whose
        // address points into an excluded place.
        if self.ex.image_url(url) {
            return Err(Excludes::refusal("its place"));
        }
        self.inner.fetch_image(provider, url, as_user).await
    }
    async fn files_of(&self, provider: &str, item: &str) -> Result<Vec<LiveFile>, String> {
        match provider {
            "jira" => self.jira_check(item).await?,
            "confluence" => self.confluence_check(item).await?,
            _ => {}
        }
        self.inner.files_of(provider, item).await
    }
    async fn fetch_file(
        &self,
        provider: &str,
        url: &str,
        as_user: bool,
    ) -> Result<(String, Vec<u8>), String> {
        // Files of items this wrapper let through, and never one whose
        // address is an excluded place.
        if self.ex.image_url(url) {
            return Err(Excludes::refusal("its place"));
        }
        self.inner.fetch_file(provider, url, as_user).await
    }
    async fn drive_search(
        &self,
        query: &str,
        since: Option<&str>,
        page: Option<&str>,
    ) -> Result<(Vec<korestra_connector_google::DriveFile>, Option<String>), String> {
        let (files, next) = self.inner.drive_search(query, since, page).await?;
        Ok((self.drive_files(files).await, next))
    }
    async fn drive_children(
        &self,
        folder: &str,
        page: Option<&str>,
    ) -> Result<(Vec<korestra_connector_google::DriveFile>, Option<String>), String> {
        self.drive_check(folder).await?;
        let (files, next) = self.inner.drive_children(folder, page).await?;
        Ok((self.drive_files(files).await, next))
    }
    async fn drive_file(&self, id: &str) -> Result<korestra_connector_google::DriveFile, String> {
        self.drive_check(id).await?;
        self.inner.drive_file(id).await
    }
    async fn drive_read(&self, id: &str) -> Result<crate::live::DriveRead, String> {
        self.drive_check(id).await?;
        self.inner.drive_read(id).await
    }
    async fn drive_under(&self, id: &str, roots: &[String]) -> Result<bool, String> {
        self.inner.drive_under(id, roots).await
    }
    async fn gchat_spaces(&self) -> Result<Vec<korestra_connector_google::ChatSpace>, String> {
        let mut spaces = self.inner.gchat_spaces().await?;
        spaces.retain(|s| !self.ex.gchat_space(&s.name));
        Ok(spaces)
    }
    async fn gchat_space(
        &self,
        space: &str,
    ) -> Result<korestra_connector_google::ChatSpace, String> {
        if self.ex.gchat_space(space) {
            return Err(Excludes::refusal(&format!("Google Chat space {space}")));
        }
        self.inner.gchat_space(space).await
    }
    async fn gchat_messages(
        &self,
        space: &str,
        query: &korestra_connector_google::ChatQuery,
    ) -> Result<(Vec<korestra_connector_google::ChatMessage>, Option<String>), String> {
        if self.ex.gchat_space(space) {
            return Err(Excludes::refusal(&format!("Google Chat space {space}")));
        }
        if let Some(t) = query
            .thread
            .as_deref()
            .filter(|t| self.ex.gchat_thread(space, t))
        {
            return Err(Excludes::refusal(&format!("Google Chat thread {t}")));
        }
        let (mut messages, next) = self.inner.gchat_messages(space, query).await?;
        messages.retain(|m| !self.ex.gchat_thread(space, &m.thread));
        Ok((messages, next))
    }
    async fn find_references(
        &self,
        provider: &str,
        query: &str,
        since: Option<&str>,
        scope: &ReferenceScope,
        limit: usize,
    ) -> Result<Vec<LiveReference>, String> {
        let narrowed = ReferenceScope {
            github_owners: scope
                .github_owners
                .iter()
                .filter(|o| !self.ex.github_owner(o))
                .cloned()
                .collect(),
        };
        let found = self
            .inner
            .find_references(provider, query, since, &narrowed, limit)
            .await?;
        let mut out = Vec::new();
        for r in found {
            let gone = match r.provider.as_str() {
                "slack" => {
                    let ts = r.id.split_once(':').map(|(_, t)| t).unwrap_or("");
                    self.ex.slack_thread(&r.container, ts)
                }
                "github" => {
                    self.ex.github_repo(&r.container)
                        || r.url.as_deref().is_some_and(|u| self.ex.image_url(u))
                        || r.id
                            .split_once(':')
                            .is_some_and(|(_, path)| self.ex.github_path(&r.container, path))
                }
                "jira" => self
                    .jira_hits(vec![LiveHit {
                        id: r.id.clone(),
                        title: String::new(),
                        container: r.container.clone(),
                        excerpt: String::new(),
                    }])
                    .await
                    .is_empty(),
                "confluence" => self
                    .confluence_hits(vec![LiveHit {
                        id: r.id.clone(),
                        title: String::new(),
                        container: r.container.clone(),
                        excerpt: String::new(),
                    }])
                    .await
                    .is_empty(),
                _ => false,
            };
            if !gone {
                out.push(r);
            }
        }
        Ok(out)
    }
}

// --- API ---------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct ExcludesBody {
    pub excludes: Vec<String>,
}

fn invalid(detail: impl Into<String>) -> ApiError {
    (
        StatusCode::UNPROCESSABLE_ENTITY,
        Json(json!({"error": "invalid_excludes", "detail": detail.into()})),
    )
}

fn internal(e: impl std::fmt::Display) -> ApiError {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(json!({"error": "internal", "detail": e.to_string()})),
    )
}

async fn shown(
    pool: &PgPool,
    tenant: Uuid,
    project: Uuid,
    manage: bool,
) -> Result<Value, ApiError> {
    let ex = Excludes::load(pool, tenant, project)
        .await
        .map_err(internal)?;
    Ok(json!({"excludes": ex.entries(), "can_manage": manage}))
}

/// Replace a project's list with `entries` (each a link or an id).
pub async fn save(
    pool: &PgPool,
    tenant: Uuid,
    project: Uuid,
    by: Uuid,
    entries: &[String],
) -> Result<Vec<Exclude>, String> {
    let mut parsed: Vec<Exclude> = Vec::new();
    let mut wrong = Vec::new();
    for raw in entries.iter().filter(|e| !e.trim().is_empty()) {
        match parse_entry(raw) {
            Ok(e) => {
                let same = |x: &Exclude| {
                    x.provider == e.provider
                        && x.container.eq_ignore_ascii_case(&e.container)
                        && x.page_id == e.page_id
                };
                if !parsed.iter().any(same) {
                    parsed.push(e);
                }
            }
            Err(why) => wrong.push(why),
        }
    }
    if !wrong.is_empty() {
        return Err(wrong.join("; "));
    }
    if parsed.len() > MAX_EXCLUDES {
        return Err(format!("at most {MAX_EXCLUDES} excluded places a project"));
    }
    let mut tx = pool.begin().await.map_err(|e| e.to_string())?;
    sqlx::query("DELETE FROM project_excludes WHERE tenant_id = $1 AND project_id = $2")
        .bind(tenant)
        .bind(project)
        .execute(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;
    let now = chrono::Utc::now();
    for (i, e) in parsed.iter().enumerate() {
        sqlx::query(
            "INSERT INTO project_excludes (tenant_id, project_id, id, url, provider, container,
                                           kind, page_id, label, created_by, created_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)",
        )
        .bind(tenant)
        .bind(project)
        .bind(Uuid::new_v4())
        .bind(&e.url)
        .bind(&e.provider)
        .bind(&e.container)
        .bind(&e.kind)
        .bind(&e.page_id)
        .bind(&e.label)
        .bind(by)
        // Kept in the order given.
        .bind(now + chrono::Duration::microseconds(i as i64))
        .execute(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;
    }
    tx.commit().await.map_err(|e| e.to_string())?;
    Ok(parsed)
}

/// Statements in memory whose every piece of evidence is from a place `ex`
/// excludes are taken out, as a reject does (history kept); a statement with
/// evidence from anywhere else too stays. Returns what was withdrawn.
pub async fn withdraw_excluded(
    pool: &PgPool,
    evidence: &korestra_storage::EvidenceStore,
    tenant: Uuid,
    project: Uuid,
    actor: Uuid,
    ex: &Excludes,
) -> Result<Vec<Value>, sqlx::Error> {
    if ex.is_empty() {
        return Ok(vec![]);
    }
    let rows: Vec<(Uuid, String, Uuid, String, String, Option<String>)> = sqlx::query_as(
        r#"
        SELECT h.claim_id,
               COALESCE(NULLIF(h.statement, ''),
                        h.subject || ' ' || h.predicate || ' ' || h.object_value),
               r.id, s.provider, r.item_ref, r.object_ref
          FROM claim_history h
          JOIN evidence_links l ON l.tenant_id = h.tenant_id AND l.project_id = h.project_id
                               AND l.claim_id = h.claim_id
          JOIN source_revisions r ON r.tenant_id = l.tenant_id AND r.project_id = l.project_id
                                 AND r.id = l.revision_id
          JOIN sources s ON s.tenant_id = r.tenant_id AND s.project_id = r.project_id
                        AND s.id = r.source_id
         WHERE h.tenant_id = $1 AND h.project_id = $2
           AND h.review_status = 'approved' AND h.lifecycle = 'current'
           AND h.claim_version = (SELECT max(x.claim_version) FROM claim_history x
                                   WHERE x.tenant_id = h.tenant_id AND x.project_id = h.project_id
                                     AND x.claim_id = h.claim_id)
           AND NOT EXISTS (SELECT 1 FROM claim_tombstones t
                            WHERE t.tenant_id = h.tenant_id AND t.project_id = h.project_id
                              AND t.claim_id = h.claim_id)
        "#,
    )
    .bind(tenant)
    .bind(project)
    .fetch_all(pool)
    .await?;
    // claim → (statement, every piece of evidence excluded?)
    let mut claims: BTreeMap<Uuid, (String, bool)> = BTreeMap::new();
    let mut records: BTreeMap<Uuid, Value> = BTreeMap::new();
    for (claim, statement, revision, provider, item_ref, object) in rows {
        let record = records
            .entry(revision)
            .or_insert_with(|| {
                object
                    .and_then(|o| evidence.get_by_str(&o).ok())
                    .and_then(|b| serde_json::from_slice(&b).ok())
                    .unwrap_or(Value::Null)
            })
            .clone();
        let excluded = ex.kept_excluded(&provider, &item_ref, &record);
        let entry = claims.entry(claim).or_insert((statement, true));
        entry.1 &= excluded;
    }
    let mut out = Vec::new();
    for (claim, (statement, only_excluded)) in claims {
        if !only_excluded {
            continue;
        }
        crate::inbox::withdraw_statement(
            pool,
            tenant,
            project,
            actor,
            claim,
            "withdrawn: every source it rests on is now excluded by this project",
        )
        .await?;
        out.push(json!({"claim_id": claim, "statement": statement}));
    }
    Ok(out)
}

/// `GET /api/v1/projects/{id}/excludes` — anyone who may see the project.
pub async fn get_excludes(
    State(state): State<AppState>,
    caller: Caller,
    Path(project): Path<Uuid>,
) -> Result<Json<Value>, ApiError> {
    let pool = crate::chat::guard_project(&state, &caller, ProjectId::from_uuid(project)).await?;
    let manage = state
        .authorize(
            &caller,
            Some(ProjectId::from_uuid(project)),
            Action::ManageProjectSettings,
        )
        .await
        .is_ok();
    Ok(Json(
        shown(&pool, *caller.context.tenant_id.as_uuid(), project, manage).await?,
    ))
}

/// `PUT /api/v1/projects/{id}/excludes` — `{"excludes": ["<link or id>", …]}`,
/// the whole list; a project admin and above (shared), the owner (local).
pub async fn put_excludes(
    State(state): State<AppState>,
    caller: Caller,
    Path(project): Path<Uuid>,
    Json(body): Json<ExcludesBody>,
) -> Result<Json<Value>, ApiError> {
    let pool = crate::chat::guard_project(&state, &caller, ProjectId::from_uuid(project)).await?;
    state
        .authorize(
            &caller,
            Some(ProjectId::from_uuid(project)),
            Action::ManageProjectSettings,
        )
        .await?;
    let tenant = *caller.context.tenant_id.as_uuid();
    let actor = *caller.context.principal_id.as_uuid();
    save(&pool, tenant, project, actor, &body.excludes)
        .await
        .map_err(invalid)?;
    // What memory rests only on an excluded place goes, as a reject does.
    let ex = Excludes::load(&pool, tenant, project)
        .await
        .map_err(internal)?;
    let withdrawn = withdraw_excluded(&pool, &state.evidence, tenant, project, actor, &ex)
        .await
        .map_err(internal)?;
    if !withdrawn.is_empty() {
        crate::memory::spawn_update_after_withdrawal(state.pg.clone(), tenant, project);
    }
    let mut out = shown(&pool, tenant, project, true).await?;
    out["withdrawn"] = Value::Array(withdrawn);
    Ok(Json(out))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn web_addresses_and_mcp_servers_are_excluded_by_prefix_and_name() {
        let ex = Excludes::from_entries(
            [
                "https://intranet.example.org/hr/",
                "web:wiki.example.org",
                "http://127.0.0.1:8080/private",
                "mcp:Wiki",
            ]
            .iter()
            .map(|r| parse_entry(r).unwrap_or_else(|e| panic!("{r}: {e}")))
            .collect(),
        );
        assert!(ex.web_url("https://intranet.example.org/hr"));
        assert!(ex.web_url("https://intranet.example.org/hr/policy?x=1#y"));
        assert!(!ex.web_url("https://intranet.example.org/hrx"));
        assert!(!ex.web_url("https://intranet.example.org/"));
        assert!(ex.web_url("https://wiki.example.org/anything"));
        assert!(ex.web_url("http://127.0.0.1:8080/private/doc"));
        assert!(!ex.web_url("http://127.0.0.1:8081/private/doc"));
        assert!(ex.mcp_server("wiki") && !ex.mcp_server("jira"));
        assert!(ex.kept_excluded(
            "web",
            "web:https://intranet.example.org/hr/policy",
            &json!({})
        ));
        assert!(ex.kept_excluded("mcp", "mcp:wiki:search:abc", &json!({})));
        assert!(!ex.kept_excluded("mcp", "mcp:other:search:abc", &json!({"server": "other"})));
        assert!(parse_entry("mcp:").is_err());
        assert!(parse_entry("ftp://x.example.org/").is_err());
        // A provider's own link is still that provider's.
        assert_eq!(
            parse_entry("https://github.com/acme/api").unwrap().provider,
            "github"
        );
    }

    fn kind(raw: &str) -> (String, String, String, Option<String>) {
        let e = parse_entry(raw).unwrap_or_else(|e| panic!("{raw}: {e}"));
        (e.provider, e.container, e.kind, e.page_id)
    }

    #[test]
    fn entries_are_links_ids_or_provider_prefixed_ids() {
        assert_eq!(
            kind("slack:C777"),
            ("slack".into(), "C777".into(), "slack_channel".into(), None)
        );
        assert_eq!(
            kind("https://acme.slack.com/archives/D0123ABCD9"),
            (
                "slack".into(),
                "D0123ABCD9".into(),
                "slack_channel".into(),
                None
            )
        );
        assert_eq!(
            kind("PAY-7"),
            (
                "jira".into(),
                "PAY".into(),
                "jira_issue".into(),
                Some("PAY-7".into())
            )
        );
        assert_eq!(
            kind("confluence:123"),
            (
                "confluence".into(),
                "".into(),
                "confluence_page".into(),
                Some("123".into())
            )
        );
        assert_eq!(
            kind("github:acme"),
            ("github".into(), "acme".into(), "github_owner".into(), None)
        );
        assert!(parse_entry("https://acme.atlassian.net/issues/?filter=10001").is_err());
        assert!(parse_entry("slack:").is_err());
    }

    #[test]
    fn a_place_is_matched_with_what_is_under_it() {
        let ex = Excludes::from_entries(
            [
                "acme/secret",
                "https://github.com/acme/api/tree/main/infra/prod",
                "github:other-org",
                "slack:C777",
                "https://acme.slack.com/archives/C0123ABCD9/p1712345678123456",
                "SEC",
                "PAY-7",
                "confluence:ENG",
                "https://acme.atlassian.net/wiki/spaces/OPS/folder/77",
            ]
            .iter()
            .map(|r| parse_entry(r).unwrap())
            .collect(),
        );
        assert!(ex.github_repo("Acme/Secret"));
        assert!(ex.github_repo("other-org/anything"));
        assert!(!ex.github_repo("acme/api"));
        assert!(ex.github_path("acme/api", "infra/prod/values.yaml"));
        assert!(ex.github_path("acme/api", "/infra/prod"));
        assert!(!ex.github_path("acme/api", "infra/production.md"));
        assert!(ex.slack_channel("c777"));
        assert!(ex.slack_thread("C0123ABCD9", "1712345678.123456"));
        assert!(!ex.slack_channel("C0123ABCD9"));
        assert!(ex.jira_key("SEC-12") && ex.jira_key("pay-7"));
        assert!(!ex.jira_key("PAY-8"));
        assert!(ex.confluence_space("eng") && ex.confluence_root("77"));
        assert!(ex.confluence_node_excluded("80", "OPS", &["1".into(), "77".into()]));
        assert!(!ex.confluence_node_excluded("81", "OPS", &["1".into()]));
        // A watched place.
        assert!(ex.container_item("slack", "slack_channel", "C777", ""));
        assert!(ex.container_item("github", "repository_path", "acme/api", "infra/prod/x"));
        assert!(ex.container_item("github", "github_owner", "other-org", ""));
        assert!(ex.container_item("confluence", "confluence_page", "OPS", "77"));
        assert!(!ex.container_item("confluence", "confluence_page", "OPS", "78"));
        // What the project agent kept, by its identity and record.
        assert!(ex.kept_excluded("slack", "slack:C777:1.1", &json!({})));
        assert!(ex.kept_excluded("github", "github:acme/api:infra/prod/a.yaml", &json!({})));
        assert!(ex.kept_excluded("jira", "jira:SEC-3", &json!({})));
        assert!(ex.kept_excluded(
            "confluence",
            "confluence:OPS:80",
            &json!({"ancestor_ids": ["1", "77"]})
        ));
        assert!(!ex.kept_excluded("confluence", "confluence:OPS:81", &json!({})));
        assert!(!ex.web_url("https://intranet.example.org/hr/policy"));
        assert!(!ex.mcp_server("wiki"));
        assert!(ex.kept_excluded(
            "reference",
            "reference\u{1f}jira\u{1f}PAY-7\u{1f}t",
            &json!({"provider": "jira", "id": "PAY-7", "container": "PAY"})
        ));
    }
}
