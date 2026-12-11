// SPDX-License-Identifier: Apache-2.0
//! Repo map snapshots, path filtering and pinned-commit code citations.
//!
//! Every observation is pinned to a commit SHA: the snapshot records the
//! resolved default-branch commit, and code citations always fetch content at
//! `?ref=<commit_sha>`. Nothing here represents "deployed" state — a commit is
//! an observation, not a deployment.

use base64::Engine as _;
use chrono::{DateTime, Utc};
use korestra_connectors::{ConnectorError, Gap};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::client::{encode_path_segment, GithubClient, GithubError, HttpTransport};

/// Hard caps so a repo map/citation can never run unbounded.
pub const MAX_TREE_ENTRIES: usize = 20_000;
pub const MAX_FILE_BYTES: u64 = 1_500_000;

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct RepoRef {
    pub owner: String,
    pub name: String,
}

impl RepoRef {
    pub fn new(owner: &str, name: &str) -> Self {
        Self {
            owner: owner.to_string(),
            name: name.to_string(),
        }
    }

    pub fn full_name(&self) -> String {
        format!("{}/{}", self.owner, self.name)
    }

    fn api_path(&self) -> String {
        format!(
            "/repos/{}/{}",
            encode_path_segment(&self.owner),
            encode_path_segment(&self.name)
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GithubRepo {
    pub full_name: String,
    pub default_branch: String,
    pub archived: bool,
    pub private: bool,
    pub size_kb: u64,
    pub pushed_at: Option<String>,
    /// What the owner says the repository is (GitHub's "About").
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub topics: Vec<String>,
    #[serde(default)]
    pub language: Option<String>,
    #[serde(default)]
    pub homepage: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TreeEntryKind {
    Blob,
    Tree,
    Submodule,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TreeEntry {
    pub path: String,
    pub sha: String,
    pub size: u64,
    pub kind: TreeEntryKind,
}

/// Why a path was excluded from the repo map. Recorded, never silent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExcludedReason {
    Directory,
    Binary,
    Generated,
    Secret,
    Oversized,
    Submodule,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExcludedPath {
    pub path: String,
    pub reason: ExcludedReason,
}

/// Immutable snapshot of a repository tree at one commit.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RepoMapSnapshot {
    pub repo: String,
    pub default_branch: String,
    /// The commit this snapshot is pinned to (observation point).
    pub commit_sha: String,
    pub committed_at: Option<DateTime<Utc>>,
    pub entries: Vec<TreeEntry>,
    pub excluded: Vec<ExcludedPath>,
    /// True when GitHub truncated the tree response: coverage is incomplete.
    pub truncated: bool,
    pub generated_at: DateTime<Utc>,
    /// The repository as its owner describes it, when it was read.
    #[serde(default)]
    pub about: Option<GithubRepo>,
}

impl RepoMapSnapshot {
    /// Gaps that make this snapshot's incompleteness explicit.
    pub fn gaps(&self) -> Vec<Gap> {
        let mut gaps = Vec::new();
        // A tree past GitHub's own limit (or ours) stays past it on every
        // retry: recorded, never a reason to stop collecting the repository.
        // `reconcile` still refuses
        // to infer deletions from it.
        if self.truncated {
            gaps.push(Gap::Truncated {
                scope: format!("repo_map:{}", self.repo),
                reason: "GitHub returned a truncated tree; files past its limit are not listed"
                    .into(),
            });
        }
        if self.entries.len() >= MAX_TREE_ENTRIES {
            gaps.push(Gap::Truncated {
                scope: format!("repo_map:{}", self.repo),
                reason: format!("entry cap {MAX_TREE_ENTRIES} reached"),
            });
        }
        gaps
    }

    /// The observation identity for this snapshot (pinned to the commit).
    pub fn native_version(&self) -> String {
        self.commit_sha.clone()
    }
}

const IGNORED_DIRS: &[&str] = &[
    ".git",
    "node_modules",
    "target",
    "dist",
    "build",
    "vendor",
    "__pycache__",
    ".venv",
    "venv",
    ".idea",
    ".vscode",
    "coverage",
    ".next",
    ".cache",
];

const BINARY_EXTENSIONS: &[&str] = &[
    "png", "jpg", "jpeg", "gif", "bmp", "ico", "webp", "pdf", "zip", "gz", "tgz", "tar", "bz2",
    "xz", "7z", "jar", "war", "class", "so", "dylib", "dll", "exe", "bin", "o", "a", "lib", "woff",
    "woff2", "ttf", "otf", "eot", "mp3", "mp4", "mov", "avi", "wav", "ogg", "webm", "sqlite", "db",
    "pyc", "wasm",
];

const GENERATED_EXTENSIONS: &[&str] = &["min.js", "min.css", "map", "lock"];

const SECRET_NAMES: &[&str] = &[
    ".env",
    ".env.local",
    ".env.production",
    "id_rsa",
    "id_ed25519",
    "credentials",
    "credentials.json",
    "secrets.yml",
    "secrets.yaml",
    ".npmrc",
    ".pypirc",
    ".netrc",
];

/// Classify a repository path for inclusion in the repo map. Read-only and
/// deterministic; secrets/binaries/generated output are excluded by policy.
pub fn classify_path(path: &str, size: u64) -> Option<ExcludedReason> {
    let lower = path.to_ascii_lowercase();
    let segments: Vec<&str> = lower.split('/').collect();
    // Any ignored directory component excludes the path.
    if segments.iter().any(|seg| IGNORED_DIRS.contains(seg)) {
        return Some(ExcludedReason::Directory);
    }
    let file_name = segments.last().copied().unwrap_or("");
    if SECRET_NAMES.contains(&file_name)
        || SECRET_NAMES.contains(&lower.as_str())
        || file_name.ends_with(".pem")
        || file_name.ends_with(".key")
        || file_name.ends_with(".p12")
        || file_name.ends_with(".keystore")
    {
        return Some(ExcludedReason::Secret);
    }
    let ext = file_name.rsplit('.').next().unwrap_or("");
    if BINARY_EXTENSIONS.contains(&ext) {
        return Some(ExcludedReason::Binary);
    }
    if GENERATED_EXTENSIONS.iter().any(|g| file_name.ends_with(g)) || file_name.ends_with("_pb2.py")
    {
        return Some(ExcludedReason::Generated);
    }
    if size > MAX_FILE_BYTES {
        return Some(ExcludedReason::Oversized);
    }
    None
}

pub(crate) fn map_error(context: &str, e: GithubError) -> ConnectorError {
    map_github_error(context, e)
}

fn map_github_error(context: &str, e: GithubError) -> ConnectorError {
    match e {
        GithubError::NotFound => ConnectorError::AccessDenied(format!("{context}: not found")),
        GithubError::Denied(m) => ConnectorError::AccessDenied(format!("{context}: {m}")),
        GithubError::RateLimited { reset } => ConnectorError::Transport(format!(
            "{context}: rate limited{}",
            reset
                .as_deref()
                .map(crate::client::reset_hint)
                .unwrap_or_default()
        )),
        GithubError::Transport(m) => ConnectorError::Transport(format!("{context}: {m}")),
        GithubError::Unexpected(s) => ConnectorError::Transport(format!("{context}: status {s}")),
        GithubError::MissingField(f) => {
            ConnectorError::Transport(format!("{context}: missing {f}"))
        }
    }
}

fn require_str<'a>(v: &'a Value, field: &str) -> Result<&'a str, GithubError> {
    v.get(field)
        .and_then(|f| f.as_str())
        .ok_or_else(|| GithubError::MissingField(field.to_string()))
}

/// Fetch repo metadata (default branch, archive state, visibility).
pub async fn fetch_repo<T: HttpTransport>(
    client: &GithubClient<T>,
    repo: &RepoRef,
) -> Result<GithubRepo, ConnectorError> {
    let body = client
        .get(&repo.api_path())
        .await
        .map_err(|e| map_github_error("fetch_repo", e))?;
    Ok(GithubRepo {
        full_name: require_str(&body, "full_name")
            .map_err(|e| map_github_error("fetch_repo", e))?
            .to_string(),
        default_branch: require_str(&body, "default_branch")
            .map_err(|e| map_github_error("fetch_repo", e))?
            .to_string(),
        archived: body
            .get("archived")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        private: body
            .get("private")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        size_kb: body.get("size").and_then(|v| v.as_u64()).unwrap_or(0),
        pushed_at: body
            .get("pushed_at")
            .and_then(|v| v.as_str())
            .map(String::from),
        description: body
            .get("description")
            .and_then(|v| v.as_str())
            .map(String::from)
            .filter(|d| !d.trim().is_empty()),
        topics: body
            .get("topics")
            .and_then(|v| v.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|t| t.as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default(),
        language: body
            .get("language")
            .and_then(|v| v.as_str())
            .map(String::from),
        homepage: body
            .get("homepage")
            .and_then(|v| v.as_str())
            .map(String::from)
            .filter(|h| !h.trim().is_empty()),
    })
}

/// Resolve a branch/tag/commit ref to a commit SHA (the pinning step).
pub async fn resolve_commit<T: HttpTransport>(
    client: &GithubClient<T>,
    repo: &RepoRef,
    ref_name: &str,
) -> Result<(String, Option<DateTime<Utc>>), ConnectorError> {
    let path = format!(
        "{}/commits/{}",
        repo.api_path(),
        encode_path_segment(ref_name)
    );
    let body = client.get(&path).await.map_err(|e| match e {
        // A renamed/deleted branch is UNKNOWN coverage, not a deletion.
        GithubError::NotFound => ConnectorError::AccessDenied(format!(
            "ref '{ref_name}' not found (branch may have been renamed or deleted)"
        )),
        other => map_github_error("resolve_commit", other),
    })?;
    let sha = require_str(&body, "sha")
        .map_err(|e| map_github_error("resolve_commit", e))?
        .to_string();
    let committed_at = body
        .get("commit")
        .and_then(|c| c.get("committer"))
        .and_then(|c| c.get("date"))
        .and_then(|d| d.as_str())
        .and_then(|d| DateTime::parse_from_rfc3339(d).ok())
        .map(|d| d.with_timezone(&Utc));
    Ok((sha, committed_at))
}

/// Build a repo map snapshot pinned to `commit_sha`, or to the default branch
/// head when none is given.
pub async fn build_repo_map<T: HttpTransport>(
    client: &GithubClient<T>,
    repo: &RepoRef,
    commit_sha: Option<&str>,
) -> Result<RepoMapSnapshot, ConnectorError> {
    let meta = fetch_repo(client, repo).await?;
    let (commit_sha, committed_at) = match commit_sha {
        Some(sha) => (sha.to_string(), None),
        None => resolve_commit(client, repo, &meta.default_branch).await?,
    };
    let path = format!(
        "{}/git/trees/{}?recursive=1",
        repo.api_path(),
        encode_path_segment(&commit_sha)
    );
    let body = client
        .get(&path)
        .await
        .map_err(|e| map_github_error("build_repo_map:tree", e))?;
    let truncated = body
        .get("truncated")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let arr = body
        .get("tree")
        .and_then(|t| t.as_array())
        .ok_or_else(|| ConnectorError::Transport("build_repo_map: missing tree".into()))?;

    let mut entries = Vec::new();
    let mut excluded = Vec::new();
    let mut hit_cap = false;
    for item in arr {
        if entries.len() >= MAX_TREE_ENTRIES {
            hit_cap = true;
            break;
        }
        let path = item.get("path").and_then(|p| p.as_str()).unwrap_or("");
        let sha = item.get("sha").and_then(|s| s.as_str()).unwrap_or("");
        let kind = match item.get("type").and_then(|t| t.as_str()).unwrap_or("blob") {
            "tree" => TreeEntryKind::Tree,
            "commit" => TreeEntryKind::Submodule,
            _ => TreeEntryKind::Blob,
        };
        let size = item.get("size").and_then(|s| s.as_u64()).unwrap_or(0);
        if kind == TreeEntryKind::Submodule {
            excluded.push(ExcludedPath {
                path: path.to_string(),
                reason: ExcludedReason::Submodule,
            });
            continue;
        }
        if kind == TreeEntryKind::Tree {
            // Directories are represented by their files; ignore the node.
            continue;
        }
        match classify_path(path, size) {
            None => entries.push(TreeEntry {
                path: path.to_string(),
                sha: sha.to_string(),
                size,
                kind,
            }),
            Some(reason) => excluded.push(ExcludedPath {
                path: path.to_string(),
                reason,
            }),
        }
    }
    if hit_cap {
        excluded.push(ExcludedPath {
            path: format!("<{MAX_TREE_ENTRIES}+ more entries>"),
            reason: ExcludedReason::Oversized,
        });
    }
    Ok(RepoMapSnapshot {
        repo: repo.full_name(),
        default_branch: meta.default_branch.clone(),
        commit_sha,
        committed_at,
        entries,
        excluded,
        truncated: truncated || hit_cap,
        generated_at: Utc::now(),
        about: Some(meta),
    })
}

/// A repository's documents collected as TEXT, so they can be read and cited
/// like any other source's: READMEs, top-level and `docs/` prose, ADRs, and the manifests that
/// carry a description. At most this many per repository per run.
pub const MAX_DOCUMENTS: usize = 60;
/// Bytes of one document kept (longer ones are cut, and say so).
pub const MAX_DOCUMENT_BYTES: usize = 64 * 1024;

const MANIFESTS: &[&str] = &[
    "package.json",
    "cargo.toml",
    "pyproject.toml",
    "setup.cfg",
    "go.mod",
    "pom.xml",
    "build.gradle",
    "build.gradle.kts",
    "composer.json",
    "gemfile",
    "mix.exs",
    "pubspec.yaml",
];

/// Which of a repository's documents are collected first when it has more
/// than `MAX_DOCUMENTS`: lower first; `None` means code or data.
pub fn document_rank(path: &str) -> Option<u8> {
    if classify_path(path, 0).is_some() {
        return None;
    }
    let lower = path.to_ascii_lowercase();
    let depth = lower.matches('/').count();
    let name = lower.rsplit('/').next().unwrap_or("");
    let prose = [".md", ".markdown", ".rst", ".txt", ".adoc"]
        .iter()
        .any(|e| name.ends_with(e));
    let readme = name.starts_with("readme");
    let in_docs = lower.starts_with("docs/")
        || lower.starts_with("doc/")
        || lower.starts_with("documentation/")
        || lower.contains("/adr/")
        || lower.starts_with("adr/");
    match () {
        _ if readme && depth == 0 => Some(0),
        _ if prose && depth == 0 => Some(1),
        _ if MANIFESTS.contains(&name) && depth == 0 => Some(2),
        _ if prose && in_docs && depth <= 3 => Some(3),
        _ if readme && depth <= 2 => Some(4),
        _ if MANIFESTS.contains(&name) && depth == 1 => Some(5),
        _ => None,
    }
}

/// The documents of a snapshot to read as text, most telling first.
pub fn select_documents(entries: &[TreeEntry]) -> Vec<&TreeEntry> {
    let mut docs: Vec<(u8, &TreeEntry)> = entries
        .iter()
        .filter(|e| e.kind == TreeEntryKind::Blob)
        .filter_map(|e| document_rank(&e.path).map(|r| (r, e)))
        .collect();
    docs.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.path.cmp(&b.1.path)));
    docs.into_iter()
        .take(MAX_DOCUMENTS)
        .map(|(_, e)| e)
        .collect()
}

/// A document's text as a collected item: identity `doc:<path>`, versioned by
/// its blob, pinned to the commit it was read at.
pub fn document_item(
    repo: &str,
    path: &str,
    blob_sha: &str,
    commit_sha: &str,
    text: &str,
    identity: korestra_connectors::ProviderIdentity,
    observed_time: DateTime<Utc>,
) -> korestra_connectors::NormalizedItem {
    let mut kept = text.to_string();
    let cut = kept.len() > MAX_DOCUMENT_BYTES;
    if cut {
        let mut end = MAX_DOCUMENT_BYTES;
        while !kept.is_char_boundary(end) {
            end -= 1;
        }
        kept.truncate(end);
    }
    let content = serde_json::json!({
        "kind": "repo_document",
        "repo": repo,
        "path": path,
        "blob_sha": blob_sha,
        "commit_sha": commit_sha,
        "text": kept,
        "text_truncated": cut,
    });
    korestra_connectors::NormalizedItem {
        identity,
        native_version: blob_sha.to_string(),
        content_hash: korestra_connectors::NormalizedItem::content_hash_of(&content),
        event_time: None,
        observed_time,
        deleted: false,
        title: Some(path.to_string()),
        acl: korestra_connectors::AclSnapshot {
            visibility: korestra_connectors::AclVisibility::Public,
            allowed: vec![],
            incomplete: false,
        },
        gaps: if cut {
            vec![Gap::Truncated {
                scope: format!("{repo}:{path}"),
                reason: format!(
                    "document longer than {MAX_DOCUMENT_BYTES} bytes; the rest is not kept"
                ),
            }]
        } else {
            vec![]
        },
        evidence_url: Some(format!(
            "https://github.com/{repo}/blob/{commit_sha}/{path}"
        )),
        content,
    }
}

/// A code observation pinned to a commit. Never carries a "deployed" state.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CodeCitation {
    pub repo: String,
    pub path: String,
    /// The commit the content was read at — the observation point.
    pub commit_sha: String,
    pub blob_sha: String,
    pub line_start: usize,
    pub line_end: usize,
    /// SHA-256 of the exact cited text (evidence identity).
    pub content_sha256: String,
    pub lines: Vec<String>,
}

impl CodeCitation {
    /// Explicit observation framing for downstream consumers.
    pub fn as_observation(&self) -> Value {
        serde_json::json!({
            "kind": "code_observation",
            "repo": self.repo,
            "path": self.path,
            "commit_sha": self.commit_sha,
            "blob_sha": self.blob_sha,
            "line_start": self.line_start,
            "line_end": self.line_end,
            "content_sha256": self.content_sha256,
            "note": "observed at commit; not a claim of deployment",
        })
    }
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum CitationError {
    /// The cited line range no longer exists at the recorded commit (e.g. the
    /// file shrank after a history rewrite). Never return neighbouring lines.
    #[error(
        "moved line locator: file has {actual} lines at {commit}, citation wanted {start}..={end}"
    )]
    MovedLine {
        commit: String,
        start: usize,
        end: usize,
        actual: usize,
    },
    #[error("invalid line range: start {start} > end {end}")]
    InvalidRange { start: usize, end: usize },
    #[error("citation target is not a text file")]
    NotText,
}

/// The text of one file pinned to `commit_sha`, and its blob sha.
///
/// Refuses a path classified secret-bearing before any request is made, and
/// refuses content that is not UTF-8 text. Used for line citations and for
/// the chat agent's `read_file`.
pub async fn fetch_file_text<T: HttpTransport>(
    client: &GithubClient<T>,
    repo: &RepoRef,
    path: &str,
    commit_sha: &str,
) -> Result<(String, String), ConnectorError> {
    if classify_path(path, 0) == Some(ExcludedReason::Secret) {
        return Err(ConnectorError::AccessDenied(
            "refusing to read a path excluded as secret-bearing".into(),
        ));
    }
    let api = format!(
        "{}/contents/{}?ref={}",
        repo.api_path(),
        path.split('/')
            .map(encode_path_segment)
            .collect::<Vec<_>>()
            .join("/"),
        encode_path_segment(commit_sha)
    );
    let body = client
        .get(&api)
        .await
        .map_err(|e| map_github_error("file:content", e))?;
    let encoding = body
        .get("encoding")
        .and_then(|e| e.as_str())
        .unwrap_or("base64");
    if encoding != "base64" {
        return Err(ConnectorError::Transport(format!(
            "{}",
            CitationError::NotText
        )));
    }
    let encoded = body
        .get("content")
        .and_then(|c| c.as_str())
        .ok_or_else(|| ConnectorError::Transport("file: missing content".into()))?;
    let cleaned: String = encoded.chars().filter(|c| !c.is_whitespace()).collect();
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(cleaned.as_bytes())
        .map_err(|_| ConnectorError::Transport("file: invalid base64".into()))?;
    let text = String::from_utf8(bytes)
        .map_err(|_| ConnectorError::Transport(format!("{}", CitationError::NotText)))?;
    let blob_sha = body
        .get("sha")
        .and_then(|s| s.as_str())
        .unwrap_or("")
        .to_string();

    Ok((text, blob_sha))
}

/// Fetch a file pinned to `commit_sha` and cite an exact line range.
/// A stale line locator is an explicit [`CitationError::MovedLine`], never a
/// silently shifted quote.
pub async fn cite_lines<T: HttpTransport>(
    client: &GithubClient<T>,
    repo: &RepoRef,
    path: &str,
    commit_sha: &str,
    line_start: usize,
    line_end: usize,
) -> Result<CodeCitation, ConnectorError> {
    if line_start == 0 || line_start > line_end {
        return Err(ConnectorError::Transport(format!(
            "{}",
            CitationError::InvalidRange {
                start: line_start,
                end: line_end
            }
        )));
    }
    let (text, blob_sha) = fetch_file_text(client, repo, path, commit_sha).await?;

    let all: Vec<&str> = text.lines().collect();
    if line_end > all.len() {
        return Err(ConnectorError::Transport(format!(
            "{}",
            CitationError::MovedLine {
                commit: commit_sha.to_string(),
                start: line_start,
                end: line_end,
                actual: all.len(),
            }
        )));
    }
    let lines: Vec<String> = all[line_start - 1..line_end]
        .iter()
        .map(|l| l.to_string())
        .collect();
    let cited = lines.join("\n");
    let mut hasher = Sha256::new();
    hasher.update(cited.as_bytes());
    Ok(CodeCitation {
        repo: repo.full_name(),
        path: path.to_string(),
        commit_sha: commit_sha.to_string(),
        blob_sha,
        line_start,
        line_end,
        content_sha256: hex::encode(hasher.finalize()),
        lines,
    })
}

/// Compare two commits: used to detect force-pushes/history rewrites, which
/// are uncertainty (gaps), never deletions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompareStatus {
    Ahead,
    Behind,
    Identical,
    Diverged,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CompareResult {
    pub status: CompareStatus,
    pub ahead_by: u64,
    pub behind_by: u64,
    pub files: Vec<ChangedFile>,
    /// The commits between base and head, oldest first, as GitHub lists them.
    #[serde(default)]
    pub commit_shas: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChangedFile {
    pub path: String,
    pub status: String,
    pub sha: String,
    pub additions: u64,
    pub deletions: u64,
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum HistoryError {
    /// The recorded base commit is no longer reachable (force-push / GC):
    /// a full re-bootstrap is required before any deletion can be asserted.
    #[error("recorded commit {0} is no longer reachable (history rewrite)")]
    BaseGone(String),
}

/// Compare `base...head` to compute incremental change and detect rewrites.
pub async fn compare_commits<T: HttpTransport>(
    client: &GithubClient<T>,
    repo: &RepoRef,
    base_sha: &str,
    head_sha: &str,
) -> Result<CompareResult, ConnectorError> {
    let path = format!(
        "{}/compare/{}...{}",
        repo.api_path(),
        encode_path_segment(base_sha),
        encode_path_segment(head_sha)
    );
    let body = client.get(&path).await.map_err(|e| match e {
        GithubError::NotFound => ConnectorError::CursorUnavailable(format!(
            "{}",
            HistoryError::BaseGone(base_sha.into())
        )),
        other => map_github_error("compare_commits", other),
    })?;
    let status = match body.get("status").and_then(|s| s.as_str()).unwrap_or("") {
        "ahead" => CompareStatus::Ahead,
        "behind" => CompareStatus::Behind,
        "identical" => CompareStatus::Identical,
        "diverged" => CompareStatus::Diverged,
        other => {
            return Err(ConnectorError::Transport(format!(
                "compare_commits: unknown status '{other}'"
            )))
        }
    };
    let files = body
        .get("files")
        .and_then(|f| f.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|f| {
                    Some(ChangedFile {
                        path: f.get("filename")?.as_str()?.to_string(),
                        status: f
                            .get("status")
                            .and_then(|s| s.as_str())
                            .unwrap_or("modified")
                            .to_string(),
                        sha: f
                            .get("sha")
                            .and_then(|s| s.as_str())
                            .unwrap_or("")
                            .to_string(),
                        additions: f.get("additions").and_then(|a| a.as_u64()).unwrap_or(0),
                        deletions: f.get("deletions").and_then(|d| d.as_u64()).unwrap_or(0),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    let commit_shas = body
        .get("commits")
        .and_then(|c| c.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|c| c.get("sha").and_then(|x| x.as_str()).map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    Ok(CompareResult {
        status,
        ahead_by: body.get("ahead_by").and_then(|a| a.as_u64()).unwrap_or(0),
        behind_by: body.get("behind_by").and_then(|b| b.as_u64()).unwrap_or(0),
        files,
        commit_shas,
    })
}

/// A bounded issue/PR observation (issues endpoint returns PRs too).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IssueObservation {
    pub repo: String,
    pub number: u64,
    pub title: String,
    pub state: String,
    pub is_pull_request: bool,
    /// Native version = last update; a revision identity, not a timestamp guess.
    pub updated_at: String,
    pub comments: u64,
    pub body_sha256: String,
    /// The body text, bounded to `ISSUE_BODY_CHARS` characters (the hash is
    /// of the whole body).
    #[serde(default)]
    pub body: String,
    /// Whether the body was written by a maintainer whose comment could be
    /// authoritative — never assumed, always recorded as unknown here.
    pub author: Option<String>,
}

/// Characters of an issue or pull request body kept with its observation.
pub const ISSUE_BODY_CHARS: usize = 8_000;

/// List issues/PRs (bounded page). `state` is `open|closed|all`.
pub async fn list_issues<T: HttpTransport>(
    client: &GithubClient<T>,
    repo: &RepoRef,
    state: &str,
    page: u64,
    per_page: u64,
) -> Result<Vec<IssueObservation>, ConnectorError> {
    list_issues_since(client, repo, state, page, per_page, None).await
}

/// List issues/PRs updated at or after `since` (RFC 3339), newest first.
pub async fn list_issues_since<T: HttpTransport>(
    client: &GithubClient<T>,
    repo: &RepoRef,
    state: &str,
    page: u64,
    per_page: u64,
    since: Option<&str>,
) -> Result<Vec<IssueObservation>, ConnectorError> {
    let per_page = per_page.clamp(1, 100);
    let mut path = format!(
        "{}/issues?state={}&per_page={}&page={}&sort=updated&direction=desc",
        repo.api_path(),
        encode_path_segment(state),
        per_page,
        page
    );
    if let Some(since) = since {
        path.push_str(&format!("&since={}", encode_path_segment(since)));
    }
    let body = client
        .get(&path)
        .await
        .map_err(|e| map_github_error("list_issues", e))?;
    let arr = body
        .as_array()
        .ok_or_else(|| ConnectorError::Transport("list_issues: expected an array".into()))?;
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let body_text = item.get("body").and_then(|b| b.as_str()).unwrap_or("");
        let mut hasher = Sha256::new();
        hasher.update(body_text.as_bytes());
        out.push(IssueObservation {
            repo: repo.full_name(),
            number: item.get("number").and_then(|n| n.as_u64()).unwrap_or(0),
            title: item
                .get("title")
                .and_then(|t| t.as_str())
                .unwrap_or("")
                .to_string(),
            state: item
                .get("state")
                .and_then(|s| s.as_str())
                .unwrap_or("unknown")
                .to_string(),
            is_pull_request: item.get("pull_request").is_some(),
            updated_at: item
                .get("updated_at")
                .and_then(|u| u.as_str())
                .unwrap_or("")
                .to_string(),
            comments: item.get("comments").and_then(|c| c.as_u64()).unwrap_or(0),
            body_sha256: hex::encode(hasher.finalize()),
            body: body_text.chars().take(ISSUE_BODY_CHARS).collect(),
            author: item
                .get("user")
                .and_then(|u| u.get("login"))
                .and_then(|l| l.as_str())
                .map(String::from),
        });
    }
    Ok(out)
}

/// One comment in an issue's or pull request's conversation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DiscussionComment {
    pub author: Option<String>,
    pub created_at: Option<String>,
    pub body: String,
}

/// One review of a pull request: its verdict and text.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PullReview {
    pub author: Option<String>,
    pub submitted_at: Option<String>,
    /// `APPROVED`, `CHANGES_REQUESTED`, `COMMENTED`, `DISMISSED`.
    pub state: Option<String>,
    pub body: String,
}

/// One review comment on a pull request's code.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReviewComment {
    pub id: u64,
    pub author: Option<String>,
    pub created_at: Option<String>,
    pub path: Option<String>,
    pub line: Option<u64>,
    /// The review comment this one answers.
    pub in_reply_to: Option<u64>,
    pub body: String,
}

/// An issue or pull request with its whole discussion.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IssueDiscussion {
    pub repo: String,
    pub number: u64,
    pub title: String,
    pub state: String,
    pub is_pull_request: bool,
    pub author: Option<String>,
    pub created_at: Option<String>,
    pub updated_at: String,
    pub merged_at: Option<String>,
    pub url: Option<String>,
    pub body: String,
    pub comments: Vec<DiscussionComment>,
    pub reviews: Vec<PullReview>,
    pub review_comments: Vec<ReviewComment>,
    /// Some kind of comment ran past what is read (`DISCUSSION_PAGES` pages).
    pub truncated: bool,
    /// Parts GitHub refused to this token (`reviews: …`): the rest is read.
    #[serde(default)]
    pub unreadable: Vec<String>,
}

/// Pages of 100 read of each kind of comment.
pub const DISCUSSION_PAGES: u64 = 3;

fn login(v: &Value) -> Option<String> {
    v.get("user")
        .and_then(|u| u.get("login"))
        .and_then(|l| l.as_str())
        .map(String::from)
}

fn text_at(v: &Value, k: &str) -> Option<String> {
    v.get(k).and_then(|x| x.as_str()).map(String::from)
}

/// Up to `DISCUSSION_PAGES` pages of a list; whether more remained.
async fn pages_of<T: HttpTransport>(
    client: &GithubClient<T>,
    path: &str,
    what: &str,
) -> Result<(Vec<Value>, bool), ConnectorError> {
    let mut all = Vec::new();
    for page in 1..=DISCUSSION_PAGES {
        let body = client
            .get(&format!("{path}?per_page=100&page={page}"))
            .await
            .map_err(|e| map_github_error(what, e))?;
        let list = body.as_array().cloned().unwrap_or_default();
        let full = list.len() == 100;
        all.extend(list);
        if !full {
            return Ok((all, false));
        }
    }
    Ok((all, true))
}

/// Read one issue or pull request with its conversation, and for a pull
/// request its reviews and review comments on the code.
pub async fn read_issue_discussion<T: HttpTransport>(
    client: &GithubClient<T>,
    repo: &RepoRef,
    number: u64,
) -> Result<IssueDiscussion, ConnectorError> {
    let base = format!("{}/issues/{number}", repo.api_path());
    let head = client
        .get(&base)
        .await
        .map_err(|e| map_github_error("read_issue", e))?;
    let is_pull_request = head.get("pull_request").is_some_and(|p| !p.is_null());
    // A part the token may not read (a fine-grained token without pull
    // request access answers 403) leaves the rest readable.
    let mut unreadable = Vec::new();
    let mut part = |got: Result<(Vec<Value>, bool), ConnectorError>, what: &str| match got {
        Ok(v) => Ok(v),
        Err(ConnectorError::AccessDenied(m)) => {
            unreadable.push(format!("{what}: {m}"));
            Ok((vec![], false))
        }
        Err(e) => Err(e),
    };
    let (comments, more_comments) = part(
        pages_of(client, &format!("{base}/comments"), "issue_comments").await,
        "comments",
    )?;
    let (mut reviews, mut review_comments, mut more_reviews) = (vec![], vec![], false);
    if is_pull_request {
        let pull = format!("{}/pulls/{number}", repo.api_path());
        let (r, more_r) = part(
            pages_of(client, &format!("{pull}/reviews"), "pull_reviews").await,
            "reviews",
        )?;
        let (c, more_c) = part(
            pages_of(client, &format!("{pull}/comments"), "review_comments").await,
            "review comments",
        )?;
        reviews = r
            .iter()
            .map(|r| PullReview {
                author: login(r),
                submitted_at: text_at(r, "submitted_at"),
                state: text_at(r, "state"),
                body: text_at(r, "body").unwrap_or_default(),
            })
            .collect();
        review_comments = c
            .iter()
            .map(|c| ReviewComment {
                id: c.get("id").and_then(|i| i.as_u64()).unwrap_or(0),
                author: login(c),
                created_at: text_at(c, "created_at"),
                path: text_at(c, "path"),
                // `line` is null on an outdated diff; `original_line` is
                // where it was written.
                line: c
                    .get("line")
                    .and_then(|l| l.as_u64())
                    .or_else(|| c.get("original_line").and_then(|l| l.as_u64())),
                in_reply_to: c.get("in_reply_to_id").and_then(|i| i.as_u64()),
                body: text_at(c, "body").unwrap_or_default(),
            })
            .collect();
        more_reviews = more_r || more_c;
    }
    Ok(IssueDiscussion {
        repo: repo.full_name(),
        number,
        title: text_at(&head, "title").unwrap_or_default(),
        state: text_at(&head, "state").unwrap_or_else(|| "unknown".into()),
        is_pull_request,
        author: login(&head),
        created_at: text_at(&head, "created_at"),
        updated_at: text_at(&head, "updated_at").unwrap_or_default(),
        merged_at: head
            .get("pull_request")
            .and_then(|p| p.get("merged_at"))
            .and_then(|m| m.as_str())
            .map(String::from),
        url: text_at(&head, "html_url"),
        body: text_at(&head, "body").unwrap_or_default(),
        comments: comments
            .iter()
            .map(|c| DiscussionComment {
                author: login(c),
                created_at: text_at(c, "created_at"),
                body: text_at(c, "body").unwrap_or_default(),
            })
            .collect(),
        reviews,
        review_comments,
        truncated: more_comments || more_reviews,
        unreadable,
    })
}

/// Normalize a snapshot entry into a connector item with a pinned version.
pub fn entry_to_item(
    snapshot: &RepoMapSnapshot,
    entry: &TreeEntry,
    identity: korestra_connectors::ProviderIdentity,
    observed_time: DateTime<Utc>,
) -> korestra_connectors::NormalizedItem {
    let content = serde_json::json!({
        "kind": "repo_map_entry",
        "repo": snapshot.repo,
        "path": entry.path,
        "blob_sha": entry.sha,
        "size": entry.size,
        "commit_sha": snapshot.commit_sha,
    });
    korestra_connectors::NormalizedItem {
        identity,
        // Version is the pinned commit + blob sha: identical content at the
        // same commit is idempotent; a different blob is a new revision.
        native_version: format!("{}:{}", snapshot.commit_sha, entry.sha),
        content_hash: korestra_connectors::NormalizedItem::content_hash_of(&content),
        event_time: snapshot.committed_at,
        observed_time,
        deleted: false,
        title: Some(entry.path.clone()),
        acl: korestra_connectors::AclSnapshot {
            visibility: korestra_connectors::AclVisibility::Public,
            allowed: vec![],
            incomplete: false,
        },
        gaps: vec![],
        evidence_url: Some(format!(
            "https://github.com/{}/blob/{}/{}",
            snapshot.repo, snapshot.commit_sha, entry.path
        )),
        content,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secrets_binaries_and_generated_are_excluded() {
        assert_eq!(classify_path("src/main.rs", 100), None);
        assert_eq!(classify_path("README.md", 10), None);
        assert_eq!(classify_path(".env", 10), Some(ExcludedReason::Secret));
        assert_eq!(
            classify_path("config/secrets.yml", 10),
            Some(ExcludedReason::Secret)
        );
        assert_eq!(
            classify_path("certs/server.pem", 10),
            Some(ExcludedReason::Secret)
        );
        assert_eq!(
            classify_path("assets/logo.png", 10),
            Some(ExcludedReason::Binary)
        );
        assert_eq!(
            classify_path("target/debug/app", 10),
            Some(ExcludedReason::Directory)
        );
        assert_eq!(
            classify_path("node_modules/x/index.js", 10),
            Some(ExcludedReason::Directory)
        );
        assert_eq!(
            classify_path("Cargo.lock", 10),
            Some(ExcludedReason::Generated)
        );
        assert_eq!(
            classify_path("big.rs", MAX_FILE_BYTES + 1),
            Some(ExcludedReason::Oversized)
        );
    }

    #[test]
    fn excluded_reasons_are_reported_not_silent() {
        // Private key material must never enter a snapshot.
        assert_eq!(
            classify_path("deploy/id_ed25519", 5),
            Some(ExcludedReason::Secret)
        );
        assert_eq!(
            classify_path("a/b/credentials.json", 5),
            Some(ExcludedReason::Secret)
        );
    }
}

// ---------------------------------------------------------------------------
// Commits: the history of CHANGES, which is what a project's memory is about.
// ---------------------------------------------------------------------------
//
// The repository map says which files exist. It says nothing about what
// changed, when, by whom, or why — and "why was this changed?" is the question
// people bring to a project memory. Each commit is therefore observed as its
// own item: message, author, time, and the per-file diff.
//
// Nothing is cloned. Every byte comes from two read-only API calls per
// commit: the commit list for the branch, and the commit itself.

/// One file touched by a commit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitFile {
    pub path: String,
    /// Where a renamed file was before.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_path: Option<String>,
    pub status: String,
    pub additions: u64,
    pub deletions: u64,
    /// The unified diff for this file, bounded. `None` when GitHub sent none
    /// (binary, too large) or when it was withheld by policy.
    pub patch: Option<String>,
    /// Why the patch is absent or shortened, when it is. Recorded, never
    /// silent: a reader must be able to tell "no diff" from "diff withheld".
    pub patch_note: Option<String>,
}

/// A single commit as observed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitObservation {
    pub repo: String,
    pub sha: String,
    pub message: String,
    pub author_name: Option<String>,
    pub author_login: Option<String>,
    pub authored_at: Option<String>,
    pub committed_at: Option<String>,
    pub parents: Vec<String>,
    pub additions: u64,
    pub deletions: u64,
    pub files: Vec<CommitFile>,
    /// GitHub caps the file list of a very large commit; recorded when hit.
    pub files_truncated: bool,
}

/// Commit SHAs on `branch`, newest first, at most `max`.
pub async fn list_commits<T: HttpTransport>(
    client: &GithubClient<T>,
    repo: &RepoRef,
    branch: &str,
    max: u64,
) -> Result<Vec<String>, ConnectorError> {
    let mut out = Vec::new();
    let mut page = 1u64;
    while (out.len() as u64) < max {
        let per_page = (max - out.len() as u64).clamp(1, 100);
        let path = format!(
            "{}/commits?sha={}&per_page={}&page={}",
            repo.api_path(),
            encode_path_segment(branch),
            per_page,
            page
        );
        let body = client
            .get(&path)
            .await
            .map_err(|e| map_github_error("list_commits", e))?;
        let arr = body
            .as_array()
            .ok_or_else(|| ConnectorError::Transport("list_commits: expected an array".into()))?;
        if arr.is_empty() {
            break;
        }
        for c in arr {
            if let Some(sha) = c.get("sha").and_then(|s| s.as_str()) {
                out.push(sha.to_string());
            }
        }
        if (arr.len() as u64) < per_page {
            break;
        }
        page += 1;
    }
    out.truncate(max as usize);
    Ok(out)
}

/// One entry of GitHub's `files` list (a commit, a comparison, a pull
/// request) as observed: a secret-bearing path never has its diff kept, a
/// diff longer than `max_patch_chars` is cut, and both say so.
pub(crate) fn file_change(f: &Value, max_patch_chars: usize) -> Option<CommitFile> {
    let path = f.get("filename").and_then(|p| p.as_str())?;
    let secret = matches!(classify_path(path, 0), Some(ExcludedReason::Secret));
    let raw_patch = f.get("patch").and_then(|p| p.as_str());
    let (patch, patch_note) = match (secret, raw_patch) {
        (true, _) => (None, Some("diff withheld: secret-bearing path".to_string())),
        (false, None) => (
            None,
            Some("no diff provided (binary or too large)".to_string()),
        ),
        (false, Some(p)) if p.chars().count() > max_patch_chars => (
            Some(p.chars().take(max_patch_chars).collect()),
            Some(format!(
                "diff cut at {max_patch_chars} of {} characters",
                p.chars().count()
            )),
        ),
        (false, Some(p)) => (Some(p.to_string()), None),
    };
    Some(CommitFile {
        path: path.to_string(),
        previous_path: f
            .get("previous_filename")
            .and_then(|x| x.as_str())
            .map(str::to_string),
        status: f
            .get("status")
            .and_then(|x| x.as_str())
            .unwrap_or("modified")
            .to_string(),
        additions: f.get("additions").and_then(|x| x.as_u64()).unwrap_or(0),
        deletions: f.get("deletions").and_then(|x| x.as_u64()).unwrap_or(0),
        patch,
        patch_note,
    })
}

/// Fetch one commit with its per-file diff.
///
/// A file whose PATH is secret-bearing by policy (`.env`, key files …) never
/// has its diff recorded: the path and counts are kept, the patch is not.
/// Content-level screening of the remaining diffs happens again before any
/// text is offered to a model.
pub async fn get_commit<T: HttpTransport>(
    client: &GithubClient<T>,
    repo: &RepoRef,
    sha: &str,
    max_patch_chars: usize,
) -> Result<CommitObservation, ConnectorError> {
    let path = format!("{}/commits/{}", repo.api_path(), encode_path_segment(sha));
    let body = client
        .get(&path)
        .await
        .map_err(|e| map_github_error("get_commit", e))?;
    let s = |v: Option<&Value>| v.and_then(|x| x.as_str()).map(str::to_string);
    let commit = body.get("commit");
    let files_json = body.get("files").and_then(|f| f.as_array());
    let files: Vec<CommitFile> = files_json
        .into_iter()
        .flatten()
        .filter_map(|f| file_change(f, max_patch_chars))
        .collect();
    Ok(CommitObservation {
        repo: repo.full_name(),
        sha: s(body.get("sha")).unwrap_or_else(|| sha.to_string()),
        message: s(commit.and_then(|c| c.get("message"))).unwrap_or_default(),
        author_name: s(commit
            .and_then(|c| c.get("author"))
            .and_then(|a| a.get("name"))),
        author_login: s(body.get("author").and_then(|a| a.get("login"))),
        authored_at: s(commit
            .and_then(|c| c.get("author"))
            .and_then(|a| a.get("date"))),
        committed_at: s(commit
            .and_then(|c| c.get("committer"))
            .and_then(|a| a.get("date"))),
        parents: body
            .get("parents")
            .and_then(|p| p.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|p| p.get("sha").and_then(|x| x.as_str()).map(str::to_string))
                    .collect()
            })
            .unwrap_or_default(),
        additions: body
            .get("stats")
            .and_then(|st| st.get("additions"))
            .and_then(|x| x.as_u64())
            .unwrap_or(0),
        deletions: body
            .get("stats")
            .and_then(|st| st.get("deletions"))
            .and_then(|x| x.as_u64())
            .unwrap_or(0),
        // GitHub returns at most 300 files per commit on this endpoint.
        files_truncated: files_json.map(|f| f.len() >= 300).unwrap_or(false),
        files,
    })
}
