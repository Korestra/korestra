// SPDX-License-Identifier: Apache-2.0
//! korestra-connector-jira: read-only Jira Cloud integration.
//!
//! Basic-auth (Atlassian API token) over the shared read-only HTTP transport.
//! Observations are deterministic: status is recorded as observed, rich text is
//! normalized to inert plain text, changelog completeness is explicit, and the
//! native version combines `updated` with a content hash to avoid duplicate
//! claims when timestamps collide.

pub mod adapter;
pub mod adf;
pub mod client;
pub mod model;

pub use adapter::{issue_to_item, JiraConnector, JiraConnectorConfig};
pub use adf::{adf_to_text, AdfText};
pub use client::{jira_transport, JiraClient, JiraError, ReplayTransport, ReqwestTransport};
pub use model::{
    comment_removal_gaps, content_hash, diff_comments, native_version, ChangelogItem, CommentDiff,
    JiraChangelogEntry, JiraComment, JiraIssue, JiraProject, PROVIDER,
};
