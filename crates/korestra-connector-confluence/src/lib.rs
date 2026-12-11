// SPDX-License-Identifier: Apache-2.0
//! korestra-connector-confluence: read-only Confluence Cloud integration.
//!
//! Basic-auth (Atlassian API token) over the shared read-only HTTP transport.
//! Observations are deterministic: storage format is normalized to inert plain
//! text, page hierarchy and versions are recorded as observed, and the native
//! version combines the page `version.number` with a content hash so edits
//! stay distinct revisions. Unavailable pages are explicit gaps, never
//! deletions; pagination truncation is explicit; 403 is AccessDenied and is
//! never conflated with 429.

pub mod adapter;
pub mod client;
pub mod model;
pub mod storage;

pub use adapter::{page_to_item, ConfluenceConnector, ConfluenceConnectorConfig};
pub use client::{ConfluenceClient, ConfluenceError};
pub use model::{native_version, page_content_hash, ConfluencePage, ConfluenceSpace, PROVIDER};
pub use storage::{mention_ids, name_mentions, storage_to_text, StorageText};

/// Build the Confluence Cloud transport. `site` is the site base URL
/// (`https://<tenant>.atlassian.net`); the API token is the Basic-auth
/// password and is never logged. The client prefixes `/wiki` per request.
pub fn confluence_transport(
    site: &str,
    email: &str,
    token: &str,
) -> Result<korestra_connector_http::ReqwestTransport, korestra_connector_http::TransportError> {
    Ok(korestra_connector_http::ReqwestTransport::new()?
        .with_base(site.trim_end_matches('/').to_string())
        .with_header("Accept", "application/json")
        .with_basic(email, token))
}
