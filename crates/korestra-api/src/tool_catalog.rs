// SPDX-License-Identifier: Apache-2.0
//! Every tool Korestra gives a model, with how to use it.
//!
//! The model's guide for the connector tools is generated from these entries,
//! one tool a line, and the Tools page shows the same words — one place where
//! a tool's description changes. `{NAME}` in a text is a page size filled in
//! when it is shown.

use std::sync::RwLock;

use serde_json::{json, Value};

/// Words a program that embeds the crate puts on a tool's card: a summary in
/// place of the catalog's, when it gives one, and more about how it works,
/// after the catalog's words.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ToolWords {
    pub tool: &'static str,
    pub summary: Option<&'static str>,
    pub how: &'static str,
}

static WORDS: RwLock<Vec<ToolWords>> = RwLock::new(Vec::new());

/// Put `words` on their tools' cards. Done once at start.
pub fn add_words(words: &[ToolWords]) {
    if let Ok(mut all) = WORDS.write() {
        for w in words {
            if !all.contains(w) {
                all.push(*w);
            }
        }
    }
}

fn words_for(tool: &str) -> Vec<ToolWords> {
    WORDS
        .read()
        .map(|all| all.iter().filter(|w| w.tool == tool).copied().collect())
        .unwrap_or_default()
}

/// A tool's one line for lists, as its card shows it.
pub fn summary_of(t: &ToolSpec) -> String {
    words_for(t.name)
        .iter()
        .rev()
        .find_map(|w| w.summary)
        .unwrap_or(t.summary)
        .to_string()
}

/// How a tool is used, as its card and the guide show it, on one line.
pub fn how_of(t: &ToolSpec) -> String {
    let mut how = t.how.to_string();
    for w in words_for(t.name) {
        how.push(' ');
        how.push_str(w.how);
    }
    how.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// One argument of a tool.
#[derive(Debug, Clone, Copy)]
pub struct Param {
    pub name: &'static str,
    /// How it is written in the guide's example: `"owner/name"`, `0`, `true`.
    pub shape: &'static str,
    pub required: bool,
    pub about: &'static str,
}

/// One tool.
#[derive(Debug, Clone, Copy)]
pub struct ToolSpec {
    pub name: &'static str,
    /// `github` | `confluence` | `jira` | `slack` | `google_drive` |
    /// `google_chat` | `web` | `korestra` | `agent` — a connector's tools carry
    /// its tool group.
    pub group: &'static str,
    /// One line for lists.
    pub summary: &'static str,
    /// How to use it: what it is for, when to choose it, what it returns,
    /// how it pages, its limits.
    pub how: &'static str,
    pub params: &'static [Param],
    /// The owner can turn it off (connector tools); Korestra's own tools are
    /// always on.
    pub switchable: bool,
    /// Who is offered it: `chat`, `agent` or both.
    pub used_by: &'static [&'static str],
}

const fn p(name: &'static str, shape: &'static str, required: bool, about: &'static str) -> Param {
    Param {
        name,
        shape,
        required,
        about,
    }
}

const BOTH: &[&str] = &["chat", "agent"];
const CHAT: &[&str] = &["chat"];
const AGENT: &[&str] = &["agent"];

/// The groups, in the order they are listed, with their names.
pub const GROUPS: &[(&str, &str)] = &[
    ("github", "GitHub"),
    ("confluence", "Confluence"),
    ("jira", "Jira"),
    ("slack", "Slack"),
    ("google_drive", "Google Drive"),
    ("google_chat", "Google Chat"),
    ("web", "Web"),
    (
        "korestra",
        concat!(korestra_domain::product!(), "’s own tools"),
    ),
    (
        "agent",
        concat!(korestra_domain::product!(), " project agent"),
    ),
];

const REPO: Param = p(
    "repo",
    "\"owner/name\"",
    false,
    "the repository; may be left out when the project links only one",
);
const OFFSET_TEXT: Param = p(
    "offset",
    "0",
    false,
    "where to continue a long item: copy it from the reply's \"more\"",
);
/// A code change read in one reply.
const WHOLE: Param = p(
    "whole",
    "true",
    false,
    "true: the whole text in one reply (up to a quarter of your context window) instead of \
     8 000-character parts",
);

pub const CATALOG: &[ToolSpec] = &[
    // ---------------------------------------------------------- Google Drive
    ToolSpec {
        name: "drive_search",
        group: "google_drive",
        summary: "Find Google Drive files by name or by the words in them.",
        how: "Searches file names and full text (Docs, Sheets, Slides, PDFs, Office files) and \
              returns pointers — id, name, kind, when changed and by whom — {DRIVE_PAGE} at a \
              time, never contents; inside the links only files in the linked folders (and \
              below) and the linked files. Use short exact words; leave query empty with since \
              to list what changed. When the reply has \"more\", call again with it as page. \
              Read a file with drive_read_file.",
        params: &[
            p("query", "\"words\"", false, "words in the file's name or text; empty lists recent files"),
            p("since", "\"2026-01-31\"", false, "only files changed on or after this date or time"),
            p("page", "\"…\"", false, "where to continue: copy it from the reply's \"more\""),
        ],
        switchable: true,
        used_by: BOTH,
    },
    ToolSpec {
        name: "drive_list_folder",
        group: "google_drive",
        summary: "List what is directly in a Google Drive folder.",
        how: "Lists the folders and files directly inside a folder (a linked folder, or one \
              under it): id, name, kind, when changed and by whom, folders first, {DRIVE_PAGE} \
              at a time. Walk down by listing a sub-folder; read a file with drive_read_file. \
              When the reply has \"more\", call again with it as page.",
        params: &[
            p("id", "\"folder id or link\"", true, "the folder's id from an earlier listing, or its Drive link"),
            p("page", "\"…\"", false, "where to continue: copy it from the reply's \"more\""),
        ],
        switchable: true,
        used_by: BOTH,
    },
    ToolSpec {
        name: "drive_read_file",
        group: "google_drive",
        summary: "Read a Google Drive file whole: its text, comments and history.",
        how: "Reads one file as an L item: a Google Doc as Markdown, a Sheet as one sheet's \
              headers and rows (name the sheet, or a row, or a query — other sheets' cells are \
              not included; the citation names the sheet and the row), \
              Slides as text, a PDF or Office file as its text, with its owners, who changed it \
              last and when, its comments (with the passage each is on, replies and whether \
              resolved) and its revision history. A long file comes in parts: when the reply \
              has \"more\", call again with it as offset. A folder is listed, not read.",
        params: &[
            p("id", "\"file id or link\"", true, "the file's id from a search or a listing, or its Drive/Docs link as the person gave it"),
            p("sheet", "\"Plants\"", false, "a spreadsheet: the sheet to return (default: the first)"),
            p("row", "2", false, "a spreadsheet: only this row (1 is the header)"),
            p("query", "\"Dahej\"", false, "a spreadsheet: only rows whose cells contain these words"),
            OFFSET_TEXT,
        ],
        switchable: true,
        used_by: BOTH,
    },
    ToolSpec {
        name: "propose_google_doc",
        group: "google_drive",
        summary: "Draft a Google Doc in a linked Drive folder (created when the person applies it).",
        how: "Drafts a card under your reply and creates nothing: the person edits the draft and \
              presses Apply, which writes once and reads the result back; a failure stays \
              on the card and is not tried again. Only when the person asks you to create or \
              send something, in a Drive folder linked to this project.",
        params: &[
            p("folder", "\"folder id\"", true, "a Drive folder linked to this project"),
            p("title", "\"…\"", true, "the document's title"),
            p("body", "\"…\"", false, "the document's text"),
        ],
        switchable: true,
        used_by: CHAT,
    },
    // ----------------------------------------------------------- Google Chat
    ToolSpec {
        name: "gchat_list_spaces",
        group: "google_chat",
        summary: "List the Google Chat spaces that may be read.",
        how: "Lists spaces with their id, name, kind (space, group chat, direct message) and \
              when they were last active: inside the links the linked spaces; looking \
              everywhere every space the login is in. Direct messages and group chats are \
              listed only in a turn of the person whose Google login reads them. Then read one \
              with gchat_read_space.",
        params: &[p("filter", "\"text in the name\"", false, "keep only spaces whose name contains this")],
        switchable: true,
        used_by: BOTH,
    },
    ToolSpec {
        name: "gchat_read_space",
        group: "google_chat",
        summary: "Read a Google Chat space's messages, newest first.",
        how: concat!("Reads up to {GCHAT_PAGE} messages of a space, newest first, each an L item with \
              its sender, time and thread. Narrow with since (only newer) and query (only \
              messages containing the words — Google Chat has no search of its own, so ", korestra_domain::product!(), " \
              filters the pages it reads). When the reply has \"more\", call again with it as \
              before to read older ones. Read a whole thread with gchat_read_thread."),
        params: &[
            p("space", "\"AAAA…\"", true, "the space's id, from a link or gchat_list_spaces"),
            p("query", "\"words\"", false, "keep only messages containing these words"),
            p("since", "\"2026-01-31\"", false, "only messages on or after this date or time"),
            p("before", "\"…\"", false, "read older messages: copy it from the reply's \"more\""),
            p("limit", "50", false, "how many messages, at most {GCHAT_PAGE}"),
        ],
        switchable: true,
        used_by: BOTH,
    },
    ToolSpec {
        name: "gchat_read_thread",
        group: "google_chat",
        summary: "Read one Google Chat thread, oldest first.",
        how: "Reads the messages of one thread of a space, oldest first, each an L item, \
              {GCHAT_PAGE} at a time; when the reply has \"more\", call again with it as page. \
              The thread id is in every message gchat_read_space returns.",
        params: &[
            p("space", "\"AAAA…\"", true, "the space's id"),
            p("thread", "\"thread id\"", true, "the thread's id, from a message"),
            p("page", "\"…\"", false, "where to continue: copy it from the reply's \"more\""),
        ],
        switchable: true,
        used_by: BOTH,
    },
    // ---------------------------------------------------------------- GitHub
    ToolSpec {
        name: "github_list_files",
        group: "github",
        summary: "List the files of a repository, optionally only paths containing some text.",
        how: "Use it first to see what a repository holds or to find a file's exact path before \
              reading it. Returns paths (not contents) at the branch, tag or commit you name — the \
              default branch otherwise. Inside a link to a folder only that folder is listed. Then \
              read a file with github_read_file.",
        params: &[
            REPO,
            p("filter", "\"text in the path\"", false, "keep only paths containing this text, e.g. \"docs/\" or \".go\""),
            p("ref", "\"main\"", false, "a branch, tag or commit SHA; the default branch when left out"),
        ],
        switchable: true,
        used_by: BOTH,
    },
    ToolSpec {
        name: "github_read_file",
        group: "github",
        summary: "Read one file's lines, numbered, in windows.",
        how: "Reads a text file as it is at the branch, tag or commit you name. Returns an L item \
              with numbered lines; a long file comes in windows — when the reply has \"more\", call \
              again with it (it names the next line) until it is gone, so no line is missed. \
              \"part\" says which lines you got. Secret-bearing paths (.env, keys) are never read.",
        params: &[
            REPO,
            p("path", "\"path/in/repo\"", true, "the file's path exactly as github_list_files gives it"),
            p("offset", "0", false, "lines already read: copy it from \"more\" (or use \"line\", 1-based)"),
            p("ref", "\"main\"", false, "a branch, tag or commit SHA"),
        ],
        switchable: true,
        used_by: BOTH,
    },
    ToolSpec {
        name: "github_search_code",
        group: "github",
        summary: "Find the files whose text contains some words.",
        how: concat!("Searches the code of the project's repositories for words — a function, a setting, \
              an error message, a field name — and returns the PATHS of matching files per \
              repository (not the lines), only in the project's repositories. Use short, \
              exact words; then read the files with github_read_file. A page holds 20 paths: when \
              the reply has \"more\", call again with its page until it is gone. GitHub's index \
              can miss quiet repositories; ", korestra_domain::product!(), " then searches the files itself, bounded."),
        params: &[
            p("query", "\"words\"", true, "words that appear in the file, e.g. \"enroll_url\""),
            REPO,
            p("page", "1", false, "the page; copy it from \"more\""),
        ],
        switchable: true,
        used_by: BOTH,
    },
    ToolSpec {
        name: "github_recent_commits",
        group: "github",
        summary: "Commit messages, newest first, filtered by date, branch, path or author.",
        how: "What changed and when: commit messages with author and date, newest first, as L \
              items. Narrow with since/until, a branch, a path (only commits touching it) or an \
              author. To see a commit's code changes read it with github_read_commit.",
        params: &[
            REPO,
            p("limit", "10", false, "how many commits, at most 50"),
            p("since", "\"YYYY-MM-DD\"", false, "only commits after this date"),
            p("until", "\"YYYY-MM-DD\"", false, "only commits before this date"),
            p("branch", "\"main\"", false, "a branch other than the default"),
            p("path", "\"src/app\"", false, "only commits touching this file or folder"),
            p("author", "\"login or email\"", false, "only this person's commits"),
        ],
        switchable: true,
        used_by: BOTH,
    },
    ToolSpec {
        name: "github_read_commit",
        group: "github",
        summary: "One commit: message, author, every changed file's diff and CI checks.",
        how: "Reads one commit whole — message, author, date, each changed file with its diff, and \
              the CI checks on it — as an L item; a large commit comes in parts: follow \"more\", \
              or pass \"whole\": true to get every diff in one reply. Use it to see exactly what a \
              change did.",
        params: &[
            REPO,
            p("sha", "\"commit SHA, branch or tag\"", true, "the commit; a branch or tag means its latest commit"),
            OFFSET_TEXT,
            WHOLE,
        ],
        switchable: true,
        used_by: BOTH,
    },
    ToolSpec {
        name: "github_compare",
        group: "github",
        summary: "What changed between two branches, tags or commits.",
        how: "Compares base with head: the commits in between and every file's diff, as an L item \
              (parts: follow \"more\", or \"whole\": true for all of it in one reply). Use it for \"what is in this release / branch that is not \
              in main\".",
        params: &[
            REPO,
            p("base", "\"main\"", true, "the earlier point: a branch, tag or SHA"),
            p("head", "\"feature-x\"", true, "the later point: a branch, tag or SHA"),
            OFFSET_TEXT,
            WHOLE,
        ],
        switchable: true,
        used_by: BOTH,
    },
    ToolSpec {
        name: "github_list_issues",
        group: "github",
        summary: "Issues and pull requests, newest update first, {GITHUB_ISSUES_PAGE} a page.",
        how: "Lists issues and pull requests with their title, state, author and last update, \
              newest first, as L items. \"pulls\": true for only pull requests, false for only \
              issues, left out for both. Follow \"more\" for the next page. Read one whole with \
              github_read_issue or github_read_pull_request.",
        params: &[
            REPO,
            p("pulls", "true", false, "true: only pull requests; false: only issues; left out: both"),
            p("state", "\"all\"", false, "all, open or closed"),
            p("since", "\"YYYY-MM-DD\"", false, "only those updated since"),
            p("page", "1", false, "the page; copy it from \"more\""),
        ],
        switchable: true,
        used_by: BOTH,
    },
    ToolSpec {
        name: "github_read_issue",
        group: "github",
        summary: "One issue or pull request with its whole discussion.",
        how: "Reads an issue or pull request with its body, every comment, and for a pull request \
              its reviews (verdict and text) and review comments on the code (file, line) — each \
              with who and when — as an L item; long ones come in parts: follow \"more\". For a \
              pull request's code changes use github_read_pull_request.",
        params: &[
            REPO,
            p("number", "12", true, "the issue or pull request number"),
            OFFSET_TEXT,
        ],
        switchable: true,
        used_by: BOTH,
    },
    ToolSpec {
        name: "github_read_pull_request",
        group: "github",
        summary: "Everything about a pull request, including every file's code diff.",
        how: "Reads a pull request whole: state, branches, author, labels, reviewers, milestone, \
              size, description, CI checks, its commits, every changed file with its diff, and the \
              discussion — as an L item. A big one comes in 8 000-character parts: follow \
              \"more\" until it is gone — or pass \"whole\": true to get it all in one reply \
              (do that to review every change). \"path\" keeps only files whose path contains \
              that text (e.g. one overlay).",
        params: &[
            REPO,
            p("number", "12", true, "the pull request number"),
            OFFSET_TEXT,
            WHOLE,
            p("path", "\"text in a file path\"", false, "only the changed files whose path contains it"),
        ],
        switchable: true,
        used_by: BOTH,
    },
    ToolSpec {
        name: "github_search_issues",
        group: "github",
        summary: "Search issues and pull requests with words and GitHub qualifiers.",
        how: "Searches issues and pull requests across the project's repositories with words and \
              GitHub's qualifiers (is:pr, is:open, label:x, author:y, merged:>2026-01-01) — never \
              all of GitHub: without repo:/org: it searches the owners of the project's \
              repositories and of its login. Returns matches, {SEARCH_PAGE} a page with the total: \
              when the reply has \"more\", call again with its page until what you need is found.",
        params: &[
            p("query", "\"words is:pr is:open\"", true, "words and qualifiers"),
            p("page", "1", false, "the page; copy it from \"more\""),
        ],
        switchable: true,
        used_by: BOTH,
    },
    ToolSpec {
        name: "github_list_branches",
        group: "github",
        summary: "Branch names and the commit each points at.",
        how: "Lists branches with their latest commit and whether they are protected, \
              {REFS_PAGE} a page (follow \"more\").",
        params: &[REPO, p("page", "1", false, "the page; copy it from \"more\"")],
        switchable: true,
        used_by: BOTH,
    },
    ToolSpec {
        name: "github_list_tags",
        group: "github",
        summary: "Tag names and the commit each points at.",
        how: "Lists tags with the commit each points at, {REFS_PAGE} a page (follow \"more\"). \
              Releases with notes: github_list_releases.",
        params: &[REPO, p("page", "1", false, "the page; copy it from \"more\"")],
        switchable: true,
        used_by: BOTH,
    },
    ToolSpec {
        name: "github_list_releases",
        group: "github",
        summary: "Releases with the start of their notes, {RELEASES_PAGE} a page.",
        how: "Lists releases — tag, name, date, author, draft or pre-release, and the start of the \
              notes. Read one release's whole notes with github_read_release.",
        params: &[REPO, p("page", "1", false, "the page; copy it from \"more\"")],
        switchable: true,
        used_by: BOTH,
    },
    ToolSpec {
        name: "github_read_release",
        group: "github",
        summary: "One release with its whole notes and assets.",
        how: "Reads one release — tag, name, date, author, the whole notes and the assets — as an \
              L item. Long notes come in parts: call again with the reply's \"more\" (it names \
              the repository, the tag and the next offset) until it is gone. \"latest\" reads the \
              newest release.",
        params: &[
            REPO,
            p("tag", "\"v1.2\"", true, "the release's tag, or \"latest\""),
            OFFSET_TEXT,
        ],
        switchable: true,
        used_by: BOTH,
    },
    ToolSpec {
        name: "github_list_workflow_runs",
        group: "github",
        summary: "GitHub Actions (CI) runs, newest first.",
        how: "Lists CI runs with their workflow, branch, commit, event, status and conclusion, \
              {RUNS_PAGE} a page. Filter by branch or status (failure, success, in_progress…). \
              Read one with github_read_workflow_run.",
        params: &[
            REPO,
            p("branch", "\"main\"", false, "only runs on this branch"),
            p("status", "\"failure\"", false, "failure, success, in_progress, queued…"),
            p("page", "1", false, "the page; copy it from \"more\""),
        ],
        switchable: true,
        used_by: BOTH,
    },
    ToolSpec {
        name: "github_read_workflow_run",
        group: "github",
        summary: "One CI run with its jobs and their steps.",
        how: "Reads a run with each job and each job's steps (status, conclusion, times) as an L \
              item; a big run comes in parts: follow \"more\". A failing job's log: \
              github_read_job_log with its job id.",
        params: &[
            REPO,
            p("id", "123", true, "the run id from github_list_workflow_runs"),
            OFFSET_TEXT,
        ],
        switchable: true,
        used_by: BOTH,
    },
    ToolSpec {
        name: "github_read_job_log",
        group: "github",
        summary: "A CI job's log, in parts, or only the parts matching words.",
        how: "Reads a job's log as an L item (credential lines withheld); follow \"more\" for the \
              rest, or give \"query\" (e.g. \"error\", a test name) to get only the matching \
              parts.",
        params: &[
            REPO,
            p("job_id", "456", true, "the job id from github_read_workflow_run"),
            OFFSET_TEXT,
            p("query", "\"error\"", false, "only the parts of the log containing these words"),
        ],
        switchable: true,
        used_by: BOTH,
    },
    ToolSpec {
        name: "github_repo_info",
        group: "github",
        summary: "A repository's description, topics, languages, license and top contributors.",
        how: "Reads what the repository says about itself — description, homepage, topics, \
              default branch, languages, license, visibility, counts, top contributors — as an L \
              item (follow \"more\" if it is long). Good first read for an unknown repository.",
        params: &[REPO, OFFSET_TEXT],
        switchable: true,
        used_by: BOTH,
    },
    ToolSpec {
        name: "github_list_milestones",
        group: "github",
        summary: "Milestones with due dates and open/closed counts.",
        how: "Lists milestones — title, state, due date, description, open and closed issues — \
              to see planned work.",
        params: &[REPO, p("state", "\"all\"", false, "all, open or closed")],
        switchable: true,
        used_by: BOTH,
    },
    // ------------------------------------------------------------ Confluence
    ToolSpec {
        name: "confluence_search",
        group: "confluence",
        summary: "Search pages by words, newest relevant first (the best 20).",
        how: "Searches the project's spaces (inside a linked folder or page: only under it) for \
              pages containing the words and returns the best 20 with title, space and an excerpt. \
              An empty query lists the latest pages under a linked page or folder. Then read a \
              page with confluence_read_page; walk a folder with confluence_list_children.",
        params: &[
            p("query", "\"words\"", false, "words on the page; empty: the latest pages"),
            p("since", "\"YYYY-MM-DD\"", false, "only pages changed since"),
        ],
        switchable: true,
        used_by: BOTH,
    },
    ToolSpec {
        name: "confluence_read_page",
        group: "confluence",
        summary: "One page with its comments and replies, in parts.",
        how: "Reads a page as an L item: its text (tables kept, mentions as @Name, dates kept), its \
              footer and inline comments (an inline comment names the passage it is on and \
              whether it was resolved) and their replies. A long page has \"more\": call again \
              with it. A whiteboard, database or smart link reads as what it is — title, who made \
              it, when, its link (Confluence gives no whiteboard or database content).",
        params: &[
            p("id", "\"123456\"", true, "the page id (the number in the page's link)"),
            OFFSET_TEXT,
        ],
        switchable: true,
        used_by: BOTH,
    },
    ToolSpec {
        name: "confluence_list_children",
        group: "confluence",
        summary: "Everything directly under a page or folder, {CONFLUENCE_CHILDREN_PAGE} at a time.",
        how: "Lists the pages, sub-folders, whiteboards, databases and smart links directly under a \
              page or folder. Follow \"more\" for the rest, and list each sub-folder or page the \
              same way to walk a whole tree (every page under a linked folder).",
        params: &[
            p("id", "\"123456\"", true, "the page, folder or whiteboard id"),
            p("cursor", "\"…\"", false, "where to continue: copy it from \"more\""),
        ],
        switchable: true,
        used_by: BOTH,
    },
    // ------------------------------------------------------------------ Jira
    ToolSpec {
        name: "jira_search",
        group: "jira",
        summary: "Search issues by words and/or any JQL, inside the project's links.",
        how: "Finds issues by words and/or JQL (filter = 10001, component = Refunds, fixVersion, \
              sprint, labels, status, assignee…), combined with the project's links so it stays \
              inside them; newest update first, 20 at a time, as L items with key, title and \
              status. When the owner names a filter, component, version or board, search with it. \
              Read one issue whole with jira_read_issue.",
        params: &[
            p("query", "\"words\"", false, "words in the issue"),
            p("jql", "\"component = Refunds AND status != Done\"", false, "any JQL; ORDER BY kept"),
            p("since", "\"YYYY-MM-DD\"", false, "only issues updated since"),
        ],
        switchable: true,
        used_by: BOTH,
    },
    ToolSpec {
        name: "jira_read_issue",
        group: "jira",
        summary: "One issue with its fields, comments and change history, in parts.",
        how: "Reads an issue as an L item: summary, description, type, status, priority, people, \
              versions, components, links, comments and its change history. A long one has \
              \"more\": call again with it.",
        params: &[
            p("key", "\"KEY-1\"", true, "the issue key"),
            OFFSET_TEXT,
        ],
        switchable: true,
        used_by: BOTH,
    },
    ToolSpec {
        name: "jira_read_board",
        group: "jira",
        summary: "A board's definition: project, saved filter JQL, sub-query, columns.",
        how: "Reads what a board covers — name, type, project, saved filter (id, name, owner, \
              JQL), sub-query and columns with their statuses — as an L item. Use it to check \
              whether a JQL you were given covers a board; then search its issues with \
              jira_search {\"jql\": \"filter = <its filter id>\"}. It never lists the board's \
              issues itself.",
        params: &[p("id", "236", true, "the board id (the number in …/boards/236)")],
        switchable: true,
        used_by: BOTH,
    },
    ToolSpec {
        name: "propose_jira_issue",
        group: "jira",
        summary: "Draft a Jira issue in a linked Jira project (created when the person applies it).",
        how: "Drafts a card under your reply and creates nothing: the person edits the draft and \
              presses Apply, which writes once and reads the result back; a failure stays \
              on the card and is not tried again. Only when the person asks you to create or \
              send something, in a Jira project linked to this project.",
        params: &[
            p("project_key", "\"KEY\"", true, "a Jira project linked to this project"),
            p("summary", "\"…\"", true, "the issue's title"),
            p("description", "\"…\"", false, "the issue's text"),
        ],
        switchable: true,
        used_by: CHAT,
    },
    // ----------------------------------------------------------------- Slack
    ToolSpec {
        name: "slack_search",
        group: "slack",
        summary: "Slack's own search across everything the owner's account sees.",
        how: "Only when Slack is read with the owner's own token: Slack's search over every \
              conversation the account sees, newest first, {SLACK_SEARCH_PER_PAGE} hits a page, \
              as L items with \"pages\"; follow \"more\". Use Slack's search words (in:#channel, \
              from:@name, before:/after: dates).",
        params: &[
            p("query", "\"words\"", true, "words and Slack search modifiers"),
            p("page", "1", false, "the page; copy it from \"more\""),
        ],
        switchable: true,
        used_by: BOTH,
    },
    ToolSpec {
        name: "slack_list_conversations",
        group: "slack",
        summary: "Channels (and DMs when allowed) with their ids, {SLACK_CONVERSATIONS_PAGE} at a time.",
        how: concat!("Lists the conversations ", korestra_domain::product!(), " may read, with the ids the read tools need; \"filter\" \
              keeps names containing the text. Follow \"more\" for the next part."),
        params: &[
            p("filter", "\"text in the name\"", false, "only conversations whose name contains it"),
            p("offset", "0", false, "where to continue: copy it from \"more\""),
        ],
        switchable: true,
        used_by: BOTH,
    },
    ToolSpec {
        name: "slack_read_channel",
        group: "slack",
        summary: "A conversation's messages, newest first, up to 100 a call.",
        how: "Reads messages newest first as L items — the latest, or those older than \"before\" \
              (copy it from \"more\" to page back). \"query\" keeps messages with those words. \
              People edit messages: an edited one says \"edited_at\" and replaces what you read \
              before. \"changed_since\" (the date of your last run) gives what was posted, edited \
              or replied to since then; an item with a newer \"latest_reply_at\" is a thread with \
              new replies — read it with slack_read_thread.",
        params: &[
            p("channel", "\"C0123ABC\"", false, "the conversation id; may be left out when the project links one channel"),
            p("query", "\"words\"", false, "only messages containing these words"),
            p("limit", "50", false, "how many, at most 100"),
            p("before", "\"1712345678.000100\"", false, "older than this message: copy it from \"more\""),
            p("changed_since", "\"YYYY-MM-DD\"", false, "only what was posted, edited or replied to since"),
        ],
        switchable: true,
        used_by: BOTH,
    },
    ToolSpec {
        name: "slack_read_thread",
        group: "slack",
        summary: "A thread oldest first, {SLACK_THREAD_PAGE} replies a call.",
        how: "Reads a thread's replies oldest first as L items — from the start, or the replies \
              after \"after\" (copy it from \"more\").",
        params: &[
            p("channel", "\"C0123ABC\"", true, "the conversation id"),
            p("ts", "\"1712345678.000100\"", true, "the thread's first message timestamp"),
            p("after", "\"1712345699.000200\"", false, "only replies after this one"),
        ],
        switchable: true,
        used_by: BOTH,
    },
    ToolSpec {
        name: "propose_slack_message",
        group: "slack",
        summary: "Draft a Slack message to a linked channel (sent when the person applies it).",
        how: "Drafts a card under your reply and creates nothing: the person edits the draft and \
              presses Apply, which writes once and reads the result back; a failure stays \
              on the card and is not tried again. Only when the person asks you to create or \
              send something, to a Slack channel linked to this project.",
        params: &[
            p("channel", "\"C…\"", true, "a Slack channel linked to this project"),
            p("text", "\"…\"", true, "the message"),
        ],
        switchable: true,
        used_by: CHAT,
    },
    // ------------------------------------------------------------------- Web
    ToolSpec {
        name: "web_fetch",
        group: "web",
        summary: "Read web pages or API text answers now (up to {WEB_MAX_URLS} URLs a call).",
        how: "Reads a public web page or an API's text answer (HTML, OpenAPI/JSON, Markdown, YAML, \
              plain text) with one HTTP GET — no login, no JavaScript — as an L item per URL with \
              its text (and a page's links). A long page has \"more\" (the next call's args); \
              \"query\" returns only the parts with those words. Private addresses are refused.",
        params: &[
            p("url", "\"https://…\"", false, "one URL"),
            p("urls", "[\"https://…\"]", false, "several URLs"),
            p("offset", "0", false, "where to continue: copy it from \"more\""),
            p("query", "\"words\"", false, "only the parts containing these words"),
        ],
        switchable: true,
        used_by: BOTH,
    },
    ToolSpec {
        name: "web_search",
        group: "web",
        summary: "The model's own web search, where its provider offers one.",
        how: "Built into the model, not called by name: for public facts the project's sources do \
              not hold. What it finds is read with web_fetch to be cited. Off: the model is not \
              asked to search.",
        params: &[],
        switchable: true,
        used_by: BOTH,
    },
    // ------------------------------------------------------------------- Korestra
    ToolSpec {
        name: "search_memory",
        group: "korestra",
        summary: "Reviewed, approved project memory (M items).",
        how: "The project's final understanding — what it is, how it works, decisions and why, \
              requirements, plans.",
        params: &[
            p("query", "\"keywords\"", true, ""),
            p(
                "limit",
                "10",
                false,
                "at most this many items (1–100, default 10)",
            ),
        ],
        switchable: false,
        used_by: BOTH,
    },
    ToolSpec {
        name: "search_sources",
        group: "korestra",
        summary: "The references: everything kept, with who and when (S items).",
        how: "Everything collected with every recorded update.",
        params: &[
            p("query", "\"keywords\"", true, ""),
            p(
                "limit",
                "10",
                false,
                "at most this many excerpts (1–50, default 10)",
            ),
        ],
        switchable: false,
        used_by: BOTH,
    },
    ToolSpec {
        name: "read_source",
        group: "korestra",
        summary: "The whole text of an S item already found.",
        how: "",
        params: &[p("id", "\"S1\"", true, "")],
        switchable: false,
        used_by: BOTH,
    },
    ToolSpec {
        name: "project_overview",
        group: "korestra",
        summary: "The project's name, sources and how much is collected and approved.",
        how: "",
        params: &[],
        switchable: false,
        used_by: BOTH,
    },
    ToolSpec {
        name: "read_attachment",
        group: "korestra",
        summary: "A file the person attached to the chat.",
        how: "",
        params: &[],
        switchable: false,
        used_by: CHAT,
    },
    ToolSpec {
        name: "read_source_file",
        group: "korestra",
        summary: "A file attached to what was read: a Slack message, a Jira issue, a Confluence \
                  page, a GitHub issue or pull request, a Google Chat message.",
        how: "Reads list their files under \"files\" with ids. This downloads one from its \
              system with the login that read it (at most 20 MiB) and shows its text in pages, \
              or with \"query\" only the parts about those words: PDF, Word, PowerPoint, \
              spreadsheets, text and zip (a file inside with \"path\"). An image, scan, \
              recording or video goes to a model that takes it. KORESTRA_SOURCE_FILES=off stops it.",
        params: &[],
        switchable: true,
        used_by: BOTH,
    },
    ToolSpec {
        name: "create_file",
        group: "korestra",
        summary: "Write a text file the person downloads under the reply (an .svg is an image the reply shows).",
        how: "",
        params: &[],
        switchable: false,
        used_by: CHAT,
    },
    ToolSpec {
        name: "list_conflicts",
        group: "korestra",
        summary: "Open conflicts, to answer one on the person's request.",
        how: "",
        params: &[],
        switchable: false,
        used_by: CHAT,
    },
    ToolSpec {
        name: "answer_conflict",
        group: "korestra",
        summary: "Propose an answer to a conflict (applied by the person).",
        how: "",
        params: &[],
        switchable: false,
        used_by: CHAT,
    },
    ToolSpec {
        name: "correct_memory",
        group: "korestra",
        summary: "Propose a correction to memory (applied by the person).",
        how: "",
        params: &[],
        switchable: false,
        used_by: CHAT,
    },
    ToolSpec {
        name: "add_memory",
        group: "korestra",
        summary: "Propose a new memory statement (applied by the person).",
        how: "",
        params: &[],
        switchable: false,
        used_by: CHAT,
    },
    ToolSpec {
        name: "withdraw_memory",
        group: "korestra",
        summary: "Propose withdrawing a memory statement (applied by the person).",
        how: "",
        params: &[],
        switchable: false,
        used_by: CHAT,
    },
    ToolSpec {
        name: "add_note",
        group: "korestra",
        summary: "Propose a note for the references (applied by the person).",
        how: "",
        params: &[],
        switchable: false,
        used_by: CHAT,
    },
    ToolSpec {
        name: "propose_agent",
        group: "korestra",
        summary: "Propose a custom agent built from the conversation, with any variable values \
                  the person gave (created by the person).",
        how: "",
        params: &[],
        switchable: false,
        used_by: CHAT,
    },
    ToolSpec {
        name: "list_agents",
        group: "korestra",
        summary: "The project's custom agents as defined (never a variable's value).",
        how: "",
        params: &[],
        switchable: false,
        used_by: CHAT,
    },
    ToolSpec {
        name: "propose_agent_change",
        group: "korestra",
        summary: "Propose a change to a custom agent — only what changes (applied by a project \
                  admin).",
        how: "",
        params: &[],
        switchable: false,
        used_by: CHAT,
    },
    ToolSpec {
        name: "ask_question",
        group: "korestra",
        summary: "Ask the person a question with fixed options and \"Something else\" (their \
                  own words), and wait for the answer.",
        how: "Shows the question and 2–6 options in the chat, with Something else… for the \
              person's own answer, and waits up to 30 minutes; the model goes on with the \
              answer in the same turn. Offered when someone is there to answer — never in a \
              scheduled run. Off: the chat and agents never ask; they guess or ask in words.",
        params: &[],
        switchable: true,
        used_by: CHAT,
    },
    ToolSpec {
        name: "run_command",
        group: "korestra",
        summary: "A shell command: a custom agent's (its allow-list applies) or a chat's (the \
                  person allows each one).",
        how: "Runs one command line with sh -c, with the project's variables (an agent's own \
              winning), and returns its exit code and output, secrets replaced by their names; \
              \"show\" brings back a file the command wrote in its folder — its text, or a \
              picture, recording or video for a model that takes it. A chat waits for the person \
              to press Run. Off: neither the chat nor any agent runs a command.",
        params: &[],
        switchable: true,
        used_by: CHAT,
    },
    ToolSpec {
        name: "give_feedback",
        group: "korestra",
        summary: "Tell the owner a finding, a need, an idea or a prompt suggestion.",
        how: "",
        params: &[],
        switchable: false,
        used_by: BOTH,
    },
    ToolSpec {
        name: "list_feedback",
        group: "korestra",
        summary: "List open findings and feedback for this project with their ids.",
        how: "",
        params: &[],
        switchable: false,
        used_by: BOTH,
    },
    ToolSpec {
        name: "resolve_feedback",
        group: "korestra",
        summary: "Close an open finding or feedback item once re-checked as done or dismissed.",
        how: "",
        params: &[],
        switchable: false,
        used_by: BOTH,
    },
    // ----------------------------------------------------------- the agent
    ToolSpec {
        name: "store_reference",
        group: "agent",
        summary: "Keep items read as references.",
        how: "",
        params: &[],
        switchable: false,
        used_by: AGENT,
    },
    ToolSpec {
        name: "store_items",
        group: "agent",
        summary: "Keep whole documents, issues, files or threads without reading them.",
        how: "",
        params: &[],
        switchable: false,
        used_by: AGENT,
    },
    ToolSpec {
        name: "propose_memory",
        group: "agent",
        summary: "Propose memory statements quoting what was read.",
        how: "",
        params: &[],
        switchable: false,
        used_by: AGENT,
    },
    ToolSpec {
        name: "set_aside",
        group: "agent",
        summary: "Set aside a project item or whole place that can be ignored (archived, superseded, a duplicate).",
        how: "",
        params: &[],
        switchable: false,
        used_by: AGENT,
    },
    ToolSpec {
        name: "ignore",
        group: "agent",
        summary: "Ignore an item not about the project, or personal talk: nothing is recorded.",
        how: "",
        params: &[],
        switchable: false,
        used_by: AGENT,
    },
    ToolSpec {
        name: "settle_conflict",
        group: "agent",
        summary: "Settle an open conflict from a newer item that decides it.",
        how: "",
        params: &[],
        switchable: false,
        used_by: AGENT,
    },
    ToolSpec {
        name: "list_open_conflicts",
        group: "agent",
        summary: "The open conflicts.",
        how: "",
        params: &[],
        switchable: false,
        used_by: AGENT,
    },
    ToolSpec {
        name: "list_open_loops",
        group: "agent",
        summary: "Open loops beyond those listed in the prompt.",
        how: "",
        params: &[],
        switchable: false,
        used_by: AGENT,
    },
    ToolSpec {
        name: "list_uploads",
        group: "agent",
        summary: "Files uploaded to the project.",
        how: "",
        params: &[],
        switchable: false,
        used_by: AGENT,
    },
    ToolSpec {
        name: "save_notes",
        group: "agent",
        summary: "Notes the next run starts from.",
        how: "",
        params: &[],
        switchable: false,
        used_by: AGENT,
    },
    ToolSpec {
        name: "compact",
        group: "agent",
        summary: "Replace the run's conversation with a summary.",
        how: "",
        params: &[],
        switchable: false,
        used_by: AGENT,
    },
    ToolSpec {
        name: "finish",
        group: "agent",
        summary: "End the run.",
        how: "",
        params: &[],
        switchable: false,
        used_by: AGENT,
    },
    ToolSpec {
        name: "learn",
        group: "agent",
        summary: "Rewrite what the project learned about answering and collecting.",
        how: "",
        params: &[],
        switchable: false,
        used_by: AGENT,
    },
    ToolSpec {
        name: "watch_source",
        group: "agent",
        summary: "Watch a place outside the links (search-everywhere projects).",
        how: "",
        params: &[],
        switchable: false,
        used_by: AGENT,
    },
    ToolSpec {
        name: "unwatch_source",
        group: "agent",
        summary: "Stop watching a place.",
        how: "",
        params: &[],
        switchable: false,
        used_by: AGENT,
    },
    ToolSpec {
        name: "list_watched_sources",
        group: "agent",
        summary: "The places the agent watches.",
        how: "",
        params: &[],
        switchable: false,
        used_by: AGENT,
    },
];

/// The same tool under another name models use.
pub fn canonical(tool: &str) -> &str {
    match tool {
        "github_read_pr" => "github_read_pull_request",
        other => other,
    }
}

pub fn spec(tool: &str) -> Option<&'static ToolSpec> {
    let tool = canonical(tool);
    CATALOG.iter().find(|t| t.name == tool)
}

/// A text with its page sizes filled in.
pub fn fill(text: &str) -> String {
    let mut out = text.to_string();
    for (k, v) in [
        ("{GITHUB_ISSUES_PAGE}", crate::live::GITHUB_ISSUES_PAGE),
        (
            "{CONFLUENCE_CHILDREN_PAGE}",
            crate::live::CONFLUENCE_CHILDREN_PAGE,
        ),
        (
            "{SLACK_SEARCH_PER_PAGE}",
            crate::live::SLACK_SEARCH_PER_PAGE,
        ),
        ("{SLACK_THREAD_PAGE}", crate::live::SLACK_THREAD_PAGE),
        (
            "{SLACK_CONVERSATIONS_PAGE}",
            crate::chat::SLACK_CONVERSATIONS_PAGE,
        ),
        ("{WEB_MAX_URLS}", crate::web_fetch::MAX_URLS),
        ("{SEARCH_PAGE}", 20),
        ("{DRIVE_PAGE}", crate::live::DRIVE_PAGE),
        ("{GCHAT_PAGE}", crate::live::GCHAT_PAGE),
        ("{REFS_PAGE}", 100),
        ("{RELEASES_PAGE}", 20),
        ("{RUNS_PAGE}", 20),
    ] {
        out = out.replace(k, &v.to_string());
    }
    out
}

/// The guide line of a connector tool: its arguments as an example, how to
/// use it, and each argument's meaning.
pub fn guide_line(t: &ToolSpec) -> String {
    let args = t
        .params
        .iter()
        .map(|a| format!("\"{}\": {}", a.name, a.shape))
        .collect::<Vec<_>>()
        .join(", ");
    let notes = t
        .params
        .iter()
        .filter(|a| !a.about.is_empty())
        .map(|a| {
            format!(
                "{}{} — {}",
                a.name,
                if a.required { "" } else { " (optional)" },
                a.about
            )
        })
        .collect::<Vec<_>>()
        .join("; ");
    let how = how_of(t);
    let mut line = format!("- {} {{{args}}}: {}", t.name, fill(&how));
    if !notes.is_empty() {
        line.push_str(&format!(" Arguments: {notes}."));
    }
    line.push('\n');
    line
}

/// A catalog tool's arguments as a JSON Schema, for native tool calls:
/// each argument's type from its example, what it
/// means, and which are required.
pub fn parameters(t: &ToolSpec) -> Value {
    let mut properties = serde_json::Map::new();
    for a in t.params {
        let mut schema = korestra_model::schema_of_example(a.shape);
        let example = schema["description"].as_str().map(String::from);
        let about = fill(a.about);
        schema["description"] = json!(match example {
            Some(e) if !about.is_empty() => format!("{about} ({e})"),
            Some(e) => e,
            None => about,
        });
        if schema["description"] == "" {
            schema.as_object_mut().map(|o| o.remove("description"));
        }
        properties.insert(a.name.to_string(), schema);
    }
    let required: Vec<&str> = t
        .params
        .iter()
        .filter(|a| a.required)
        .map(|a| a.name)
        .collect();
    let mut schema = json!({"type": "object", "properties": properties});
    if !required.is_empty() {
        schema["required"] = json!(required);
    }
    schema
}

/// One tool as the Tools page shows it.
pub fn view(t: &ToolSpec, enabled: bool) -> Value {
    json!({
        "name": t.name,
        "group": t.group,
        "summary": fill(&summary_of(t)),
        "how": fill(&how_of(t)),
        "params": t.params.iter().map(|a| json!({
            "name": a.name, "example": a.shape, "required": a.required, "about": a.about,
        })).collect::<Vec<_>>(),
        "switchable": t.switchable,
        "read_only": true,
        "used_by": t.used_by,
        "enabled": enabled || !t.switchable,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_entry_has_a_known_group_a_summary_and_a_unique_name() {
        let mut seen = std::collections::BTreeSet::new();
        for t in CATALOG {
            assert!(GROUPS.iter().any(|(g, _)| *g == t.group), "{}", t.name);
            assert!(!t.summary.trim().is_empty(), "{}", t.name);
            assert!(seen.insert(t.name), "{} twice", t.name);
            if t.switchable {
                assert!(
                    t.how.split_whitespace().count() >= 15,
                    "{} says how to use it",
                    t.name
                );
            }
        }
    }

    #[test]
    fn a_guide_line_shows_the_arguments_and_what_each_means() {
        let line = guide_line(spec("github_read_release").unwrap());
        assert!(line.starts_with(
            "- github_read_release {\"repo\": \"owner/name\", \"tag\": \"v1.2\", \"offset\": 0}: "
        ));
        assert!(line.contains("tag — the release's tag"));
        assert!(line.contains("repo (optional) — "));
        assert!(!line.contains('{') || !line.contains("{GITHUB"), "{line}");
        let issues = guide_line(spec("github_list_issues").unwrap());
        assert!(!issues.contains("{GITHUB_ISSUES_PAGE}"));
        assert_eq!(
            spec("github_read_pr").unwrap().name,
            "github_read_pull_request"
        );
    }
}
