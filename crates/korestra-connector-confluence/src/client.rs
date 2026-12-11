// SPDX-License-Identifier: Apache-2.0
//! Confluence Cloud REST v2 client: Basic auth (`email:API-token`) over the
//! shared read-only HTTP transport. GET-only.

use serde_json::Value;

pub use korestra_connector_http::{
    encode_path_segment, HttpTransport, ReplayTransport, ReqwestTransport, TransportError,
};

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ConfluenceError {
    #[error("resource not found (or not visible to this credential)")]
    NotFound,
    #[error("access denied: {0}")]
    Denied(String),
    #[error("confluence rate limited{}", .0.as_deref().map(|r| format!(" (retry after {r}s)")).unwrap_or_default())]
    RateLimited(Option<String>),
    #[error("confluence transport failure: {0}")]
    Transport(String),
    #[error("unexpected confluence response status {0}")]
    Unexpected(u16),
    #[error("confluence response missing required field: {0}")]
    MissingField(String),
}

impl From<TransportError> for ConfluenceError {
    fn from(e: TransportError) -> Self {
        ConfluenceError::Transport(e.to_string())
    }
}

pub struct ConfluenceClient<T: HttpTransport> {
    transport: T,
}

impl<T: HttpTransport> ConfluenceClient<T> {
    pub fn new(transport: T) -> Self {
        Self { transport }
    }

    pub fn transport(&self) -> &T {
        &self.transport
    }

    /// GET a `/wiki/...` path and map statuses. Permission failures are
    /// 401/403; throttling is 429 (sometimes with Retry-After). The two must
    /// not be conflated: a denial is not a throttle and a throttle is never
    /// interpreted as missing data.
    pub async fn get(&self, path_and_query: &str) -> Result<Value, ConfluenceError> {
        let resp = self.transport.get(path_and_query).await?;
        match resp.status {
            200..=299 => Ok(resp.body),
            401 => Err(ConfluenceError::Denied("unauthorized".into())),
            403 => Err(ConfluenceError::Denied(confluence_error_message(
                &resp.body,
            ))),
            429 => Err(ConfluenceError::RateLimited(
                resp.header("retry-after").map(String::from),
            )),
            404 => Err(ConfluenceError::NotFound),
            other => Err(ConfluenceError::Unexpected(other)),
        }
    }
}

/// Confluence v2 error envelopes carry `errors` (array of messages) or a
/// plain `message`.
pub fn confluence_error_message(body: &Value) -> String {
    if let Some(errors) = body.get("errors").and_then(|e| e.as_array()) {
        let joined = errors
            .iter()
            .filter_map(|e| e.get("title").and_then(|t| t.as_str()))
            .collect::<Vec<_>>()
            .join("; ");
        if !joined.is_empty() {
            return joined;
        }
    }
    body.get("message")
        .and_then(|m| m.as_str())
        .unwrap_or("forbidden")
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn forbidden_is_access_denied_with_provider_message() {
        let t = ReplayTransport::new().on(
            "/wiki/x",
            403,
            serde_json::json!({"errors": [{"title": "You do not have permission"}]}),
        );
        let c = ConfluenceClient::new(t);
        match c.get("/wiki/x").await.unwrap_err() {
            ConfluenceError::Denied(m) => assert!(m.contains("permission")),
            other => panic!("expected Denied, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn rate_limited_is_distinct_from_denied() {
        let t = ReplayTransport::new().on_with_headers(
            "/wiki/y",
            429,
            &[("retry-after", "7")],
            serde_json::json!({"message": "too many requests"}),
        );
        let c = ConfluenceClient::new(t);
        assert_eq!(
            c.get("/wiki/y").await.unwrap_err(),
            ConfluenceError::RateLimited(Some("7".into()))
        );
    }

    #[tokio::test]
    async fn not_found_maps_cleanly() {
        let t = ReplayTransport::new().on("/wiki/z", 404, serde_json::json!({}));
        let c = ConfluenceClient::new(t);
        assert_eq!(
            c.get("/wiki/z").await.unwrap_err(),
            ConfluenceError::NotFound
        );
    }
}
