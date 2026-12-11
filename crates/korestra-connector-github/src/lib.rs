// SPDX-License-Identifier: Apache-2.0
//! GitHub read-only connector.
//!
//! Implements the [`korestra_connectors::SourceConnector`] contract against
//! the GitHub REST API using only a bounded HTTP transport. No provider SDK is
//! embedded; the transport is swappable so rate-limit and history-rewrite
//! responses can be replayed deterministically in tests.
//!
//! Invariants honored here:
//! - Read-only: only GET requests are issued.
//! - Every observation is pinned to a commit SHA (never presented as deployed).
//! - Rewrites/renames/inaccessible repos are explicit gaps, never deletions.
//! - Secret-bearing, binary, generated and oversized paths are excluded and the
//!   exclusion is reported.

pub mod adapter;
pub mod client;
pub mod pulls;
pub mod repo;
pub mod webhook;

pub use adapter::{GithubConnector, GithubConnectorConfig, PROVIDER};
pub use client::{
    encode_path_segment, github_transport, GithubClient, GithubError, HttpResponse, HttpTransport,
    ReplayTransport, ReqwestTransport, TransportError,
};
pub use pulls::{
    commit_checks, compare_range, read_pull_request, CheckRun, Comparison, PullRequestRead,
    RangeCommit, MAX_PATCH_CHARS,
};
pub use repo::{
    build_repo_map, cite_lines, classify_path, compare_commits, entry_to_item, fetch_file_text,
    fetch_repo, get_commit, list_commits, list_issues, list_issues_since, read_issue_discussion,
    resolve_commit, ChangedFile, CitationError, CodeCitation, CommitFile, CommitObservation,
    CompareResult, CompareStatus, DiscussionComment, ExcludedPath, ExcludedReason, GithubRepo,
    IssueDiscussion, IssueObservation, PullReview, RepoMapSnapshot, RepoRef, ReviewComment,
    TreeEntry, TreeEntryKind, DISCUSSION_PAGES, MAX_FILE_BYTES, MAX_TREE_ENTRIES,
};
pub use webhook::{delivery_dedupe_key, DedupeSet};
