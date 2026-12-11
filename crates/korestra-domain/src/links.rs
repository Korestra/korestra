// SPDX-License-Identifier: Apache-2.0
//! Project links:
//! what a person pastes when setting up a project, recognized as
//! one container of one provider — the unit a source collects.
//!
//! A link is a STARTING POINT:
//! any number of them, of every kind — repositories, a GitHub
//! account or organization to search, spaces, pages, Jira projects and
//! issues, channels and messages.

use serde::{Deserialize, Serialize};

/// A recognized link.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectLink {
    /// The text as given, trimmed.
    pub url: String,
    /// `github` | `jira` | `confluence` | `slack` | `google_drive` |
    /// `google_chat`
    pub provider: String,
    /// `owner/repo`, a Jira project key, a Confluence space key, a Slack
    /// channel id.
    pub container: String,
    /// `repository` | `repository_path` | `github_owner` | `jira_project` |
    /// `jira_issue` | `jira_filter` | `jira_board` | `confluence_space` |
    /// `confluence_page` | `confluence_folder` | `slack_channel` |
    /// `slack_message` | `drive_folder` | `drive_file` | `gchat_space` |
    /// `gchat_thread`
    pub kind: String,
    /// The item inside the container a link points at — its scope: a
    /// Confluence page or folder id, a Jira issue key, a Jira filter's JQL
    /// (`filter = 10001`, or a search's JQL), a Jira board id, a Slack
    /// message (`p…`), a path in a GitHub repository.
    pub page_id: Option<String>,
    /// What to show: "GitHub repository acme/api".
    pub label: String,
}

/// The forms accepted, for an error message.
pub const ACCEPTED_LINK_FORMS: &str = "a GitHub repository (https://github.com/owner/repo or \
owner/repo), a folder or file of one (https://github.com/owner/repo/tree/main/folder) or an \
account/organization (https://github.com/owner), a Confluence space, folder or page \
(https://…/wiki/spaces/KEY/…), a Jira project key (PLAT) or Jira link — an issue, a project, a \
saved filter, a search or a board (https://…/browse/PLAT-12, https://…/jira/…/projects/PLAT/…, \
…?filter=10042, …?jql=…, …/boards/7), a Slack channel or message link or channel id \
(https://…slack.com/archives/C0123ABC[/p…], C0123ABC), or a Google Drive folder or file or a \
Google Chat space or thread. Several may be given at once, separated by spaces, commas or new \
lines";

/// Several links pasted together: split on whitespace, commas and
/// semicolons.
pub fn split_links(raw: &str) -> Vec<String> {
    raw.split(|c: char| c.is_whitespace() || c == ',' || c == ';')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .collect()
}

/// Every link of one entry, where several may be pasted together, each
/// understood. When no part of the entry is a link, the whole entry is
/// quoted ("'not a link at all' is not a link…"), not its first word.
pub fn parse_links(raw: &str) -> Result<Vec<ProjectLink>, String> {
    let parts = split_links(raw);
    let parsed: Vec<Result<ProjectLink, String>> = parts.iter().map(|p| parse_link(p)).collect();
    if parts.len() > 1 && parsed.iter().all(Result::is_err) {
        return Err(format!(
            "'{}' is not a link {product_name} can collect from. Accepted: {ACCEPTED_LINK_FORMS}",
            raw.trim(),
            product_name = crate::PRODUCT
        ));
    }
    parsed.into_iter().collect()
}

fn is_jira_key(s: &str) -> bool {
    let mut chars = s.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_uppercase())
        && s.len() >= 2
        && s.len() <= 20
        && s.chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
}

fn is_slack_id(s: &str) -> bool {
    matches!(s.chars().next(), Some('C' | 'G' | 'D'))
        && s.len() >= 9
        && s.len() <= 12
        && s.chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
}

fn is_repo_part(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 100
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        && s != "."
        && s != ".."
}

/// Split `scheme://host/path?query#frag` into (host, path segments).
fn parts(url: &str) -> Option<(String, Vec<String>)> {
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))?;
    let rest = rest.split(['?', '#']).next().unwrap_or("");
    let mut it = rest.split('/');
    let host = it.next()?.to_ascii_lowercase();
    if host.is_empty() {
        return None;
    }
    let segs = it
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .collect();
    Some((host, segs))
}

/// A query parameter of a URL, percent-decoded (`+` is a space).
fn query_param(url: &str, key: &str) -> Option<String> {
    let query = url.split_once('?')?.1.split('#').next().unwrap_or("");
    query.split('&').find_map(|pair| {
        let (k, v) = pair.split_once('=')?;
        (k == key).then(|| percent_decode(&v.replace('+', " ")))
    })
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(b) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
                out.push(b);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The one project a JQL names (`project = PAY`, `project in (PAY)`), if it
/// names exactly one.
fn jql_project(jql: &str) -> Option<String> {
    let lower = jql.to_ascii_lowercase();
    let at = lower.find("project")?;
    let rest = jql[at + "project".len()..].trim_start();
    let rest = rest
        .strip_prefix('=')
        .or_else(|| {
            rest.get(..2)
                .filter(|p| p.eq_ignore_ascii_case("in"))
                .map(|_| rest[2..].trim_start().trim_start_matches('('))
        })?
        .trim_start()
        .trim_start_matches('"');
    let key: String = rest
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
        .collect::<String>()
        .to_uppercase();
    let after = rest[key.len()..]
        .trim_start()
        .trim_start_matches('"')
        .trim_start();
    (is_jira_key(&key) && !after.starts_with(',')).then_some(key)
}

/// A link of a known provider and kind, labelled as the Projects page labels
/// it.
pub fn link(
    url: &str,
    provider: &str,
    container: String,
    kind: &str,
    page: Option<String>,
) -> ProjectLink {
    let label = match kind {
        "repository" => format!("GitHub repository {container}"),
        "github_owner" => format!("GitHub account {container}"),
        "jira_project" => format!("Jira project {container}"),
        "jira_filter" => format!("Jira filter {}", page.as_deref().unwrap_or("")),
        "jira_board" => format!(
            "Jira board {} in project {container}",
            page.as_deref().unwrap_or("")
        ),
        "jira_issue" => format!(
            "Jira issue {} in project {container}",
            page.as_deref().unwrap_or("")
        ),
        "slack_message" => format!("Slack message in channel {container}"),
        "confluence_space" => format!("Confluence space {container}"),
        "confluence_page" => format!(
            "Confluence page {} in space {container}",
            page.as_deref().unwrap_or("")
        ),
        "confluence_folder" => format!(
            "Confluence folder {} in space {container}",
            page.as_deref().unwrap_or("")
        ),
        "repository_path" => format!(
            "{} in GitHub repository {container}",
            page.as_deref().unwrap_or("")
        ),
        "drive_folder" => format!("Google Drive folder {container}"),
        "drive_file" => format!("Google Drive file {container}"),
        "gchat_space" => format!("Google Chat space {container}"),
        "gchat_thread" => format!(
            "Google Chat thread {} in space {container}",
            page.as_deref().unwrap_or("")
        ),
        _ => format!("Slack channel {container}"),
    };
    ProjectLink {
        url: url.to_string(),
        provider: provider.into(),
        container,
        kind: kind.into(),
        page_id: page,
        label,
    }
}

/// The link for a container named directly (a CLI flag, an existing
/// source), when the provider is already known.
pub fn link_for(provider: &str, container: &str) -> Option<ProjectLink> {
    let container = container.trim();
    if container.is_empty() {
        return None;
    }
    let (container, kind) = match provider {
        "github" => (container.to_string(), "repository"),
        "jira" => (container.to_uppercase(), "jira_project"),
        "confluence" => (container.to_uppercase(), "confluence_space"),
        "slack" => (container.to_string(), "slack_channel"),
        "google_drive" => (container.to_string(), "drive_folder"),
        "google_chat" => (
            container.trim_start_matches("spaces/").to_string(),
            "gchat_space",
        ),
        _ => return None,
    };
    Some(link(
        container.as_str(),
        provider,
        container.clone(),
        kind,
        None,
    ))
}

fn is_google_id(s: &str) -> bool {
    s.len() >= 10
        && s.len() <= 100
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// A Google Drive or Google Chat link: a
/// folder (its subtree), a file (that file), a Chat space or a thread in one.
fn google_link(url: &str, host: &str, segs: &[String]) -> Option<Result<ProjectLink, String>> {
    let after = |marker: &str| {
        segs.iter()
            .position(|s| s == marker)
            .and_then(|i| segs.get(i + 1))
            .filter(|id| is_google_id(id))
            .cloned()
    };
    if host == "drive.google.com" {
        if let Some(id) = after("folders") {
            return Some(Ok(link(url, "google_drive", id, "drive_folder", None)));
        }
        if let Some(id) = after("d") {
            return Some(Ok(link(url, "google_drive", id, "drive_file", None)));
        }
        if let Some(id) = query_param(url, "id").filter(|id| is_google_id(id)) {
            return Some(Ok(link(url, "google_drive", id, "drive_file", None)));
        }
        return Some(Err(format!(
            "'{url}' is a Google Drive link but names no folder or file \
             (drive.google.com/drive/folders/…, drive.google.com/file/d/…)"
        )));
    }
    if host == "docs.google.com" {
        return Some(match after("d") {
            Some(id) => Ok(link(url, "google_drive", id, "drive_file", None)),
            None => Err(format!(
                "'{url}' is a Google Docs link but names no document (…/document/d/<id>/…)"
            )),
        });
    }
    let chat = host == "chat.google.com"
        || (host == "mail.google.com" && segs.first().map(String::as_str) == Some("chat"));
    if !chat {
        return None;
    }
    // mail.google.com/chat/u/0/#chat/space/AAAA[/THREAD]: the place is in
    // the fragment.
    let fragment: Vec<String> = url
        .split_once('#')
        .map(|(_, f)| {
            f.split('/')
                .filter(|s| !s.is_empty())
                .map(String::from)
                .collect()
        })
        .unwrap_or_default();
    let all: Vec<String> = segs.iter().cloned().chain(fragment).collect();
    for marker in ["room", "space", "dm"] {
        if let Some(i) = all.iter().position(|s| s == marker) {
            if let Some(space) = all.get(i + 1).filter(|s| is_google_id(s)) {
                return Some(Ok(match all.get(i + 2).filter(|t| is_google_id(t)) {
                    Some(thread) => link(
                        url,
                        "google_chat",
                        space.clone(),
                        "gchat_thread",
                        Some(thread.clone()),
                    ),
                    None => link(url, "google_chat", space.clone(), "gchat_space", None),
                }));
            }
        }
    }
    Some(Err(format!(
        "'{url}' is a Google Chat link but names no space (chat.google.com/room/<space>)"
    )))
}

/// Recognize one link. The error says what was not understood and what is.
pub fn parse_link(raw: &str) -> Result<ProjectLink, String> {
    let url = raw.trim();
    if url.is_empty() {
        return Err("empty link".into());
    }
    if let Some((host, segs)) = parts(url) {
        if host == "github.com" || host == "www.github.com" {
            return match segs.as_slice() {
                // An organization page: where to search.
                [orgs, owner, ..] if orgs == "orgs" && is_repo_part(owner) => {
                    Ok(link(url, "github", owner.to_string(), "github_owner", None))
                }
                // A place inside a repository (`tree/<branch>/<path>`,
                // `blob/<branch>/<path>`) is that place.
                [owner, repo, view, _branch, rest @ ..]
                    if is_repo_part(owner)
                        && is_repo_part(repo)
                        && (view == "tree" || view == "blob")
                        && !rest.is_empty() =>
                {
                    let repo = repo.trim_end_matches(".git");
                    Ok(link(
                        url,
                        "github",
                        format!("{owner}/{repo}"),
                        "repository_path",
                        Some(rest.join("/")),
                    ))
                }
                [owner, repo, ..] if is_repo_part(owner) && is_repo_part(repo) => {
                    let repo = repo.trim_end_matches(".git");
                    Ok(link(
                        url,
                        "github",
                        format!("{owner}/{repo}"),
                        "repository",
                        None,
                    ))
                }
                // An account or organization: where to search.
                [owner] if is_repo_part(owner) => {
                    Ok(link(url, "github", owner.to_string(), "github_owner", None))
                }
                _ => Err(format!(
                    "'{url}' is a GitHub link but not to a repository or an account \
                     (github.com/owner/repo, github.com/owner)"
                )),
            };
        }
        if let Some(found) = google_link(url, &host, &segs) {
            return found;
        }
        if host.ends_with("slack.com") {
            if let Some(i) = segs.iter().position(|s| s == "archives") {
                if let Some(id) = segs.get(i + 1).filter(|s| is_slack_id(s)) {
                    // A message link: the message, in its channel.
                    if let Some(ts) = segs.get(i + 2).filter(|p| {
                        p.len() > 1
                            && p.starts_with('p')
                            && p[1..].chars().all(|c| c.is_ascii_digit())
                    }) {
                        return Ok(link(
                            url,
                            "slack",
                            id.clone(),
                            "slack_message",
                            Some(ts.clone()),
                        ));
                    }
                    return Ok(link(url, "slack", id.clone(), "slack_channel", None));
                }
            }
            // app.slack.com/client/TEAM/CHANNEL
            if let Some(i) = segs.iter().position(|s| s == "client") {
                if let Some(id) = segs.get(i + 2).filter(|s| is_slack_id(s)) {
                    return Ok(link(url, "slack", id.clone(), "slack_channel", None));
                }
            }
            return Err(format!(
                "'{url}' is a Slack link but names no channel (…slack.com/archives/C0123ABC)"
            ));
        }
        // Atlassian: Confluence under /wiki, Jira under /browse or /jira.
        if let Some(i) = segs.iter().position(|s| s == "spaces") {
            if segs.first().map(String::as_str) == Some("wiki") {
                if let Some(key) = segs.get(i + 1).filter(|s| !s.is_empty()) {
                    let key = key.to_uppercase();
                    let item = |marker: &str| {
                        segs.iter()
                            .position(|s| s == marker)
                            .and_then(|p| segs.get(p + 1))
                            .filter(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()))
                            .cloned()
                    };
                    // A folder or a page is that folder or page and what is
                    // under it, not the space.
                    let (kind, page) = match (item("folder"), item("pages")) {
                        (Some(f), _) => ("confluence_folder", Some(f)),
                        (None, Some(p)) => ("confluence_page", Some(p)),
                        (None, None) => ("confluence_space", None),
                    };
                    return Ok(link(url, "confluence", key, kind, page));
                }
            }
        }
        // Jira: a saved filter, a search, or a board is its own scope.
        let in_project = segs
            .iter()
            .position(|s| s == "projects")
            .and_then(|i| segs.get(i + 1))
            .filter(|k| is_jira_key(k))
            .cloned();
        if segs.first().map(String::as_str) != Some("wiki") {
            if let Some(id) = query_param(url, "filter")
                .map(|f| f.trim().to_string())
                .filter(|f| {
                    !f.is_empty()
                        && f.trim_start_matches('-')
                            .chars()
                            .all(|c| c.is_ascii_digit())
                })
            {
                return Ok(link(
                    url,
                    "jira",
                    in_project.unwrap_or_default(),
                    "jira_filter",
                    Some(format!("filter = {id}")),
                ));
            }
            if let Some(jql) = query_param(url, "jql")
                .map(|j| j.trim().to_string())
                .filter(|j| !j.is_empty())
            {
                let project = in_project.clone().or_else(|| jql_project(&jql));
                return Ok(link(
                    url,
                    "jira",
                    project.unwrap_or_default(),
                    "jira_filter",
                    Some(jql),
                ));
            }
            if let Some(board) = segs
                .iter()
                .position(|s| s == "boards")
                .and_then(|i| segs.get(i + 1))
                .filter(|b| !b.is_empty() && b.chars().all(|c| c.is_ascii_digit()))
            {
                return Ok(link(
                    url,
                    "jira",
                    in_project.unwrap_or_default(),
                    "jira_board",
                    Some(board.clone()),
                ));
            }
        }
        if let Some(i) = segs.iter().position(|s| s == "browse") {
            if let Some(issue) = segs.get(i + 1) {
                let issue = issue.to_uppercase();
                if let Some((key, number)) = issue.split_once('-') {
                    if is_jira_key(key)
                        && !number.is_empty()
                        && number.chars().all(|c| c.is_ascii_digit())
                    {
                        return Ok(link(
                            url,
                            "jira",
                            key.to_string(),
                            "jira_issue",
                            Some(issue.clone()),
                        ));
                    }
                }
                if is_jira_key(&issue) {
                    return Ok(link(url, "jira", issue, "jira_project", None));
                }
            }
        }
        if segs.first().map(String::as_str) == Some("jira") {
            if let Some(i) = segs.iter().position(|s| s == "projects") {
                if let Some(key) = segs.get(i + 1).filter(|k| is_jira_key(k)) {
                    return Ok(link(url, "jira", key.clone(), "jira_project", None));
                }
            }
        }
        return Err(format!(
            "'{url}' is not a link {product_name} can collect from. Accepted: {ACCEPTED_LINK_FORMS}", product_name = crate::PRODUCT
        ));
    }
    // Not a URL: owner/repo, a Jira key, a Slack channel id.
    if let Some((owner, repo)) = url.split_once('/') {
        if is_repo_part(owner) && is_repo_part(repo) {
            return Ok(link(
                url,
                "github",
                format!("{owner}/{repo}"),
                "repository",
                None,
            ));
        }
    }
    if is_slack_id(url) {
        return Ok(link(url, "slack", url.to_string(), "slack_channel", None));
    }
    if is_jira_key(url) {
        return Ok(link(url, "jira", url.to_string(), "jira_project", None));
    }
    Err(format!(
        "'{url}' is not a link {product_name} can collect from. Accepted: {ACCEPTED_LINK_FORMS}",
        product_name = crate::PRODUCT
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_entry_that_is_no_link_is_quoted_whole() {
        let e = parse_links("not a link at all").unwrap_err();
        assert!(e.starts_with("'not a link at all' is not a link"), "{e}");
        // One bad part among links names that part.
        let e = parse_links("acme/api nope").unwrap_err();
        assert!(e.starts_with("'nope' is not a link"), "{e}");
        assert_eq!(parse_links("acme/api, PLAT").unwrap().len(), 2);
    }

    fn got(raw: &str) -> (String, String, String, Option<String>) {
        let l = parse_link(raw).unwrap_or_else(|e| panic!("{raw}: {e}"));
        (l.provider, l.container, l.kind, l.page_id)
    }

    #[test]
    fn jira_filters_searches_and_boards_are_their_own_scope() {
        assert_eq!(
            got("https://acme.atlassian.net/issues/?filter=10001"),
            (
                "jira".into(),
                "".into(),
                "jira_filter".into(),
                Some("filter = 10001".into())
            )
        );
        assert_eq!(
            got("https://acme.atlassian.net/issues/?jql=project%20%3D%20PAY%20AND%20component%20%3D%20%22Refunds%22"),
            (
                "jira".into(),
                "PAY".into(),
                "jira_filter".into(),
                Some("project = PAY AND component = \"Refunds\"".into())
            )
        );
        assert_eq!(
            got("https://acme.atlassian.net/jira/software/c/projects/PAY/issues/?jql=labels%3Dkorestra+AND+status%21%3DDone"),
            ("jira".into(), "PAY".into(), "jira_filter".into(), Some("labels=korestra AND status!=Done".into()))
        );
        assert_eq!(
            got("https://acme.atlassian.net/jira/software/projects/PAY/boards/5"),
            (
                "jira".into(),
                "PAY".into(),
                "jira_board".into(),
                Some("5".into())
            )
        );
        // A project page with neither stays the project.
        assert_eq!(
            got("https://acme.atlassian.net/jira/software/projects/PAY/list"),
            ("jira".into(), "PAY".into(), "jira_project".into(), None)
        );
    }

    #[test]
    fn google_drive_and_chat_links_are_their_folder_file_space_or_thread() {
        assert_eq!(
            got("https://drive.google.com/drive/u/0/folders/1AbCdEfGhIjKlMnOp?usp=sharing"),
            (
                "google_drive".into(),
                "1AbCdEfGhIjKlMnOp".into(),
                "drive_folder".into(),
                None
            )
        );
        assert_eq!(
            got("https://docs.google.com/spreadsheets/d/1xYz_0123456789abc/edit#gid=0"),
            (
                "google_drive".into(),
                "1xYz_0123456789abc".into(),
                "drive_file".into(),
                None
            )
        );
        assert_eq!(
            got("https://drive.google.com/file/d/0B9876543210zyx/view"),
            (
                "google_drive".into(),
                "0B9876543210zyx".into(),
                "drive_file".into(),
                None
            )
        );
        assert_eq!(
            got("https://chat.google.com/room/AAAAbCdEfGh?cls=7"),
            (
                "google_chat".into(),
                "AAAAbCdEfGh".into(),
                "gchat_space".into(),
                None
            )
        );
        assert_eq!(
            got("https://mail.google.com/chat/u/0/#chat/space/AAAAbCdEfGh/Thr3adId99x"),
            (
                "google_chat".into(),
                "AAAAbCdEfGh".into(),
                "gchat_thread".into(),
                Some("Thr3adId99x".into())
            )
        );
        assert!(parse_link("https://docs.google.com/").is_err());
    }

    #[test]
    fn github_repositories_in_every_usual_form() {
        for raw in [
            "https://github.com/acme/payments-api",
            "https://github.com/acme/payments-api.git",
            "https://github.com/acme/payments-api/pull/12",
            "acme/payments-api",
        ] {
            assert_eq!(
                got(raw),
                (
                    "github".into(),
                    "acme/payments-api".into(),
                    "repository".into(),
                    None
                ),
                "{raw}"
            );
        }
        // An account or organization is a place to search.
        for raw in [
            "https://github.com/acme",
            "https://github.com/orgs/acme/repositories",
        ] {
            assert_eq!(
                got(raw),
                ("github".into(), "acme".into(), "github_owner".into(), None),
                "{raw}"
            );
        }
        assert!(parse_link("https://github.com/").is_err());
    }

    /// a link to a place inside a
    /// repository is that place, not the whole repository.
    #[test]
    fn a_github_path_link_is_that_path() {
        for (raw, path) in [
            ("https://github.com/acme/payments-api/tree/main/src", "src"),
            (
                "https://github.com/acme/payments-api/tree/main/docs/adr",
                "docs/adr",
            ),
            (
                "https://github.com/acme/payments-api/blob/main/docs/architecture.md",
                "docs/architecture.md",
            ),
        ] {
            assert_eq!(
                got(raw),
                (
                    "github".into(),
                    "acme/payments-api".into(),
                    "repository_path".into(),
                    Some(path.into())
                ),
                "{raw}"
            );
        }
        // The branch alone is the repository.
        assert_eq!(
            got("https://github.com/acme/payments-api/tree/main").2,
            "repository"
        );
    }

    /// The owner linked a Confluence folder and Korestra read the whole space.
    #[test]
    fn a_confluence_folder_link_is_that_folder() {
        assert_eq!(
            got("https://acme.atlassian.net/wiki/spaces/SCB/folder/1638401?atlOrigin=abc"),
            (
                "confluence".into(),
                "SCB".into(),
                "confluence_folder".into(),
                Some("1638401".into())
            )
        );
        let l = parse_link("https://acme.atlassian.net/wiki/spaces/SCB/folder/1638401").unwrap();
        assert!(l.label.contains("folder 1638401"), "{}", l.label);
    }

    #[test]
    fn several_links_pasted_together_are_split() {
        assert_eq!(
            split_links(" https://github.com/a/b\nacme/c, PLAT;C0123ABCD  "),
            vec!["https://github.com/a/b", "acme/c", "PLAT", "C0123ABCD"]
        );
    }

    #[test]
    fn confluence_spaces_and_pages() {
        assert_eq!(
            got("https://acme.atlassian.net/wiki/spaces/SCB/overview"),
            (
                "confluence".into(),
                "SCB".into(),
                "confluence_space".into(),
                None
            )
        );
        assert_eq!(
            got("https://acme.atlassian.net/wiki/spaces/scb/pages/98307/Design+notes"),
            (
                "confluence".into(),
                "SCB".into(),
                "confluence_page".into(),
                Some("98307".into())
            )
        );
    }

    #[test]
    fn jira_keys_and_links() {
        // A board is its own scope (its filter —
        // `jira_filters_searches_and_boards_are_their_own_scope`).
        for raw in [
            "PLAT",
            "https://acme.atlassian.net/jira/software/projects/PLAT/list",
        ] {
            assert_eq!(
                got(raw),
                ("jira".into(), "PLAT".into(), "jira_project".into(), None),
                "{raw}"
            );
        }
        // An issue link is the issue, in its project: two
        // issues of one project are two starting points.
        assert_eq!(
            got("https://acme.atlassian.net/browse/plat-12"),
            (
                "jira".into(),
                "PLAT".into(),
                "jira_issue".into(),
                Some("PLAT-12".into())
            )
        );
    }

    #[test]
    fn slack_channels() {
        for raw in [
            "https://acme.slack.com/archives/C0123ABCD",
            "https://app.slack.com/client/T0001/C0123ABCD",
            "C0123ABCD",
        ] {
            assert_eq!(
                got(raw),
                (
                    "slack".into(),
                    "C0123ABCD".into(),
                    "slack_channel".into(),
                    None
                ),
                "{raw}"
            );
        }
    }

    #[test]
    fn a_slack_message_link_is_the_message_in_its_channel() {
        assert_eq!(
            got("https://acme.slack.com/archives/C0123ABCD/p1712345678123456"),
            (
                "slack".into(),
                "C0123ABCD".into(),
                "slack_message".into(),
                Some("p1712345678123456".into())
            )
        );
    }

    #[test]
    fn anything_else_is_refused_with_the_accepted_forms() {
        for raw in [
            "https://example.com/docs",
            "just some words",
            "#general",
            "",
        ] {
            let e = parse_link(raw).unwrap_err();
            assert!(raw.is_empty() || e.contains("Accepted:"), "{raw}: {e}");
        }
    }
}
