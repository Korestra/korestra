// SPDX-License-Identifier: Apache-2.0
//! What each of a project's links points at, as the read tools enforce it:
//! a Confluence page or
//! folder is that page or folder and everything under it, not its space; a
//! GitHub path is that path, not the repository; a Jira issue is that issue
//! and its children; a Slack message is that thread.
//!
//! A container is limited only when every link to it points inside it: a
//! link to the whole space (or a source configured without links, from
//! before links existed) makes the whole container readable.

use std::collections::{BTreeMap, BTreeSet};

use sqlx::PgPool;
use uuid::Uuid;

use crate::live::{ConfluenceScope, JiraScope};

/// Normalize a repository path (collapsing `//` and `.` segments). Returns
/// `None` if the path contains a `..` traversal segment or backslash.
pub fn normalize_repo_path(path: &str) -> Option<String> {
    if path.contains('\\') {
        return None;
    }
    let mut parts = Vec::new();
    for seg in path.trim().split('/') {
        match seg {
            "" | "." => continue,
            ".." => return None,
            other => parts.push(other),
        }
    }
    Some(parts.join("/"))
}

fn gchat_space_key(space: &str) -> String {
    let s = space.trim();
    s.strip_prefix("spaces/").unwrap_or(s).to_ascii_lowercase()
}

#[derive(Debug, Clone, Default)]
pub struct LinkScopes {
    /// Confluence space (upper case) → page/folder ids, for spaces linked
    /// only by pages or folders.
    confluence: BTreeMap<String, BTreeSet<String>>,
    /// Repository (lower case) → path prefixes, for repositories linked only
    /// by paths.
    github: BTreeMap<String, Vec<String>>,
    /// Jira project (upper case) → issue keys, for projects linked only by
    /// issues.
    jira: BTreeMap<String, BTreeSet<String>>,
    /// Slack channel → thread timestamps, for channels linked only by
    /// messages.
    slack: BTreeMap<String, BTreeSet<String>>,
    /// Linked Jira filters and searches, as JQL; a board as `board:<id>`
    /// until its filter is read.
    jira_filters: Vec<String>,
    /// Jira projects linked whole.
    jira_whole: BTreeSet<String>,
    /// Google Chat space → thread ids, for spaces linked only by threads.
    gchat: BTreeMap<String, BTreeSet<String>>,
}

/// How `LinkScopes::describe` starts a line about a source kind.
pub fn limit_label(provider: &str) -> &str {
    match provider {
        "github" => "GitHub ",
        "confluence" => "Confluence ",
        "jira" => "Jira",
        "slack" => "Slack ",
        "google_chat" => "Google Chat ",
        other => other,
    }
}

/// A Slack message link's `p1712345678123456` as the API's `1712345678.123456`.
pub fn slack_ts(p: &str) -> Option<String> {
    let digits = p.strip_prefix('p').unwrap_or(p);
    if digits.contains('.') {
        return Some(digits.to_string());
    }
    (digits.len() > 6 && digits.chars().all(|c| c.is_ascii_digit())).then(|| {
        format!(
            "{}.{}",
            &digits[..digits.len() - 6],
            &digits[digits.len() - 6..]
        )
    })
}

impl LinkScopes {
    /// From `(provider, kind, container, page_id)` rows.
    pub fn from_links<'a>(
        links: impl IntoIterator<Item = (&'a str, &'a str, &'a str, Option<&'a str>)>,
    ) -> Self {
        let mut whole: BTreeSet<(String, String)> = BTreeSet::new();
        let mut out = Self::default();
        for (provider, kind, container, page) in links {
            let page = page.map(str::trim).filter(|p| !p.is_empty());
            match (provider, kind, page) {
                ("confluence", "confluence_page" | "confluence_folder", Some(id)) => {
                    out.confluence
                        .entry(container.to_uppercase())
                        .or_default()
                        .insert(id.to_string());
                }
                ("github", "repository_path", Some(path)) => {
                    out.github
                        .entry(container.to_lowercase())
                        .or_default()
                        .push(path.trim_matches('/').to_string());
                }
                ("jira", "jira_filter", Some(jql)) => out.jira_filters.push(jql.to_string()),
                ("jira", "jira_board", Some(board)) => {
                    out.jira_filters.push(format!("board:{board}"))
                }
                ("jira", "jira_filter" | "jira_board", None) => {}
                ("jira", "jira_issue", Some(key)) => {
                    out.jira
                        .entry(container.to_uppercase())
                        .or_default()
                        .insert(key.to_uppercase());
                }
                ("slack", "slack_message", Some(p)) => {
                    if let Some(ts) = slack_ts(p) {
                        out.slack
                            .entry(container.to_string())
                            .or_default()
                            .insert(ts);
                    }
                }
                ("google_chat", "gchat_thread", Some(t)) => {
                    out.gchat
                        .entry(gchat_space_key(container))
                        .or_default()
                        .insert(t.to_string());
                }
                ("github", "github_owner", _) => {}
                (provider, _, _) => {
                    let c = match provider {
                        "github" => container.to_lowercase(),
                        "slack" => container.to_string(),
                        "google_chat" => gchat_space_key(container),
                        _ => container.to_uppercase(),
                    };
                    if provider == "jira" {
                        out.jira_whole.insert(c.clone());
                    }
                    whole.insert((provider.to_string(), c));
                }
            }
        }
        out.confluence
            .retain(|c, _| !whole.contains(&("confluence".into(), c.clone())));
        out.github
            .retain(|c, _| !whole.contains(&("github".into(), c.clone())));
        out.jira
            .retain(|c, _| !whole.contains(&("jira".into(), c.clone())));
        out.slack
            .retain(|c, _| !whole.contains(&("slack".into(), c.clone())));
        out.gchat
            .retain(|c, _| !whole.contains(&("google_chat".into(), c.clone())));
        out
    }

    pub async fn load(pool: &PgPool, tenant: Uuid, project: Uuid) -> Result<Self, sqlx::Error> {
        let rows: Vec<(String, String, String, Option<String>)> = sqlx::query_as(
            "SELECT provider, kind, container, page_id FROM project_links
              WHERE tenant_id = $1 AND project_id = $2",
        )
        .bind(tenant)
        .bind(project)
        .fetch_all(pool)
        .await?;
        Ok(Self::from_links(rows.iter().map(|(p, k, c, id)| {
            (p.as_str(), k.as_str(), c.as_str(), id.as_deref())
        })))
    }

    /// The pages/folders a limited Confluence space may be read under.
    pub fn confluence_roots(&self, space: &str) -> Option<&BTreeSet<String>> {
        self.confluence.get(&space.to_uppercase())
    }

    /// Where a Confluence search may look, given the spaces the sources name.
    pub fn confluence_scope(&self, spaces: &[String]) -> ConfluenceScope {
        ConfluenceScope {
            spaces: spaces
                .iter()
                .filter(|s| !self.confluence.contains_key(&s.to_uppercase()))
                .cloned()
                .collect(),
            roots: self
                .confluence
                .values()
                .flat_map(|ids| ids.iter().cloned())
                .collect(),
        }
    }

    /// The paths a limited repository may be read under.
    pub fn github_paths(&self, repo: &str) -> Option<&Vec<String>> {
        self.github.get(&repo.to_lowercase())
    }

    /// Whether `path` is readable in `repo`.
    pub fn github_allows(&self, repo: &str, path: &str) -> bool {
        let Some(norm) = normalize_repo_path(path) else {
            return false;
        };
        match self.github_paths(repo) {
            None => true,
            Some(prefixes) => prefixes.iter().any(|p| {
                let p = normalize_repo_path(p).unwrap_or_default();
                p.is_empty() || norm == p || norm.starts_with(&format!("{p}/"))
            }),
        }
    }

    /// The issues a limited Jira project may be read at.
    pub fn jira_issues(&self, project: &str) -> Option<&BTreeSet<String>> {
        self.jira.get(&project.to_uppercase())
    }

    /// Where a Jira search may look, given the projects the sources name.
    pub fn jira_scope(&self, projects: &[String]) -> JiraScope {
        JiraScope {
            projects: projects
                .iter()
                .filter(|p| !self.jira.contains_key(&p.to_uppercase()))
                // With linked filters, a project is searched whole only when
                // it was linked whole: a filter's project is the filter.
                .filter(|p| {
                    self.jira_filters.is_empty() || self.jira_whole.contains(&p.to_uppercase())
                })
                .cloned()
                .collect(),
            issues: self.jira.values().flat_map(|k| k.iter().cloned()).collect(),
            filters: self.jira_filters.clone(),
        }
    }

    /// Whether a Jira filter, search or board was linked.
    pub fn has_jira_filters(&self) -> bool {
        !self.jira_filters.is_empty()
    }

    /// Whether a Jira project was linked whole.
    pub fn jira_project_whole(&self, project: &str) -> bool {
        self.jira_whole.contains(&project.to_uppercase())
    }

    /// The threads a limited Google Chat space may be read at.
    pub fn gchat_threads(&self, space: &str) -> Option<&BTreeSet<String>> {
        self.gchat.get(&gchat_space_key(space))
    }

    /// The threads a limited Slack channel may be read at.
    pub fn slack_threads(&self, channel: &str) -> Option<&BTreeSet<String>> {
        self.slack.get(channel)
    }

    /// A line for the agent: what each limited link allows.
    pub fn describe(&self) -> String {
        let mut out = Vec::new();
        for (space, ids) in &self.confluence {
            out.push(format!(
                "Confluence space {space}: only under page/folder {}",
                ids.iter().cloned().collect::<Vec<_>>().join(", ")
            ));
        }
        for (repo, paths) in &self.github {
            out.push(format!("GitHub {repo}: only under {}", paths.join(", ")));
        }
        for (project, keys) in &self.jira {
            out.push(format!(
                "Jira {project}: only issues {} and their child issues",
                keys.iter().cloned().collect::<Vec<_>>().join(", ")
            ));
        }
        if !self.jira_filters.is_empty() {
            out.push(format!(
                "Jira: only issues matching the linked filter(s) {} — search with them (jira_search \
                 adds them itself); reading another issue is refused",
                self.jira_filters.join("; ")
            ));
        }
        for (channel, ts) in &self.slack {
            out.push(format!(
                "Slack {channel}: only the thread(s) {}",
                ts.iter().cloned().collect::<Vec<_>>().join(", ")
            ));
        }
        for (space, threads) in &self.gchat {
            out.push(format!(
                "Google Chat space {space}: only the thread(s) {}",
                threads.iter().cloned().collect::<Vec<_>>().join(", ")
            ));
        }
        out.join("\n")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_folder_link_limits_its_space_and_a_space_link_does_not() {
        let s = LinkScopes::from_links([
            ("confluence", "confluence_folder", "SCB", Some("1638401")),
            ("confluence", "confluence_page", "ENG", Some("77")),
            ("confluence", "confluence_space", "ENG", None),
        ]);
        assert_eq!(
            s.confluence_roots("scb")
                .map(|r| r.iter().cloned().collect::<Vec<_>>()),
            Some(vec!["1638401".to_string()])
        );
        assert!(
            s.confluence_roots("ENG").is_none(),
            "the whole space was linked too"
        );
        let scope = s.confluence_scope(&["SCB".into(), "ENG".into()]);
        assert_eq!(scope.spaces, vec!["ENG".to_string()]);
        assert_eq!(scope.roots, vec!["1638401".to_string()]);
    }

    #[test]
    fn a_path_link_limits_its_repository() {
        let s = LinkScopes::from_links([
            ("github", "repository_path", "Acme/API", Some("docs/")),
            ("github", "repository", "acme/web", None),
        ]);
        assert!(s.github_allows("acme/api", "docs/adr/one.md"));
        assert!(s.github_allows("acme/api", "docs"));
        assert!(!s.github_allows("acme/api", "docsx/secret.md"));
        assert!(!s.github_allows("acme/api", "docs/../secrets/key.txt"));
        assert!(!s.github_allows("acme/api", "src/main.rs"));
        assert!(s.github_allows("acme/web", "src/main.rs"));
    }

    #[test]
    fn issue_and_message_links_limit_their_project_and_channel() {
        let s = LinkScopes::from_links([
            ("jira", "jira_issue", "PAY", Some("PAY-12")),
            ("jira", "jira_project", "OPS", None),
            (
                "slack",
                "slack_message",
                "C0123ABCD",
                Some("p1712345678123456"),
            ),
        ]);
        let scope = s.jira_scope(&["PAY".into(), "OPS".into()]);
        assert_eq!(scope.projects, vec!["OPS".to_string()]);
        assert_eq!(scope.issues, vec!["PAY-12".to_string()]);
        assert_eq!(
            s.slack_threads("C0123ABCD")
                .map(|t| t.iter().cloned().collect::<Vec<_>>()),
            Some(vec!["1712345678.123456".to_string()])
        );
        assert!(
            s.describe().contains("only under page/folder") || s.describe().contains("only issues")
        );
    }
}
