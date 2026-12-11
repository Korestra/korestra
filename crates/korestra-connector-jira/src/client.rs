// SPDX-License-Identifier: Apache-2.0
//! Jira client: Basic-auth (Atlassian API token `email:token`) over the shared
//! read-only HTTP transport. Read-only: only GET is issued.

use serde_json::Value;

pub use korestra_connector_http::{
    encode_path_segment, HttpTransport, ReplayTransport, ReqwestTransport, TransportError,
};

/// Build a Jira Cloud transport. `site` is the base URL; the API token is used
/// as the Basic-auth password (Atlassian requirement) and is never logged.
pub fn jira_transport(
    site: &str,
    email: &str,
    token: &str,
) -> Result<ReqwestTransport, TransportError> {
    Ok(ReqwestTransport::new()?
        .with_base(site.trim_end_matches('/').to_string())
        .with_header("Accept", "application/json")
        .with_basic(email, token))
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum JiraError {
    #[error("resource not found (or not visible to this credential)")]
    NotFound,
    #[error("access denied: {0}")]
    Denied(String),
    #[error("jira rate limited{}", .retry_after.as_deref().map(|r| format!(" (retry after {r}s)")).unwrap_or_default())]
    RateLimited { retry_after: Option<String> },
    #[error("jira transport failure: {0}")]
    Transport(String),
    #[error("unexpected jira response status {0}")]
    Unexpected(u16),
    /// 400: Jira's own reason (a JQL error names the character).
    #[error("jira refused the request (400): {0}")]
    BadRequest(String),
    #[error("jira response missing required field: {0}")]
    MissingField(String),
}

impl From<TransportError> for JiraError {
    fn from(e: TransportError) -> Self {
        JiraError::Transport(e.to_string())
    }
}

pub struct JiraClient<T: HttpTransport> {
    transport: T,
}

impl<T: HttpTransport> JiraClient<T> {
    pub fn new(transport: T) -> Self {
        Self { transport }
    }

    pub fn transport(&self) -> &T {
        &self.transport
    }

    /// GET a path and map statuses. Jira reports permission failures as 401/403
    /// and throttling as 429; the two must not be conflated.
    pub async fn get(&self, path_and_query: &str) -> Result<Value, JiraError> {
        let resp = self.transport.get(path_and_query).await?;
        match resp.status {
            200..=299 => Ok(resp.body),
            401 => Err(JiraError::Denied("unauthorized".into())),
            403 => Err(JiraError::Denied(jira_error_message(
                &resp.body,
                "forbidden",
            ))),
            429 => Err(JiraError::RateLimited {
                retry_after: resp.header("retry-after").map(String::from),
            }),
            404 => Err(JiraError::NotFound),
            400 => Err(JiraError::BadRequest(jira_error_message(
                &resp.body,
                "no reason given",
            ))),
            other => Err(JiraError::Unexpected(other)),
        }
    }
}

/// Jira error envelopes carry `errorMessages` and/or `errors`.
pub fn jira_error_message(body: &Value, otherwise: &str) -> String {
    if let Some(msgs) = body.get("errorMessages").and_then(|m| m.as_array()) {
        let joined = msgs
            .iter()
            .filter_map(|m| m.as_str())
            .collect::<Vec<_>>()
            .join("; ");
        if !joined.is_empty() {
            return joined;
        }
    }
    body.get("message")
        .and_then(|m| m.as_str())
        .unwrap_or(otherwise)
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A refused query says why ("unexpected jira response status 400" left
    /// the agent retrying blind).
    #[tokio::test]
    async fn a_bad_request_carries_jiras_reason() {
        let t = ReplayTransport::new().on(
            "/rest/api/3/search/jql",
            400,
            serde_json::json!({"errorMessages":
                ["Error in the JQL Query: Expecting ')' but got 'ORDER'. (line 1, character 43)"],
                "errors": {}}),
        );
        let err = JiraClient::new(t)
            .get("/rest/api/3/search/jql")
            .await
            .unwrap_err();
        let text = err.to_string();
        assert!(text.contains("400"), "{text}");
        assert!(text.contains("Expecting ')' but got 'ORDER'"), "{text}");
    }

    #[tokio::test]
    async fn permission_and_rate_limit_are_distinguished() {
        let t = ReplayTransport::new().on(
            "/denied",
            403,
            serde_json::json!({"errorMessages": ["You do not have permission to view this issue"]}),
        );
        let c = JiraClient::new(t);
        match c.get("/denied").await.unwrap_err() {
            JiraError::Denied(m) => assert!(m.contains("permission")),
            other => panic!("expected Denied, got {other:?}"),
        }

        let t = ReplayTransport::new().on_with_headers(
            "/throttled",
            429,
            &[("retry-after", "12")],
            serde_json::json!({"errorMessages": ["Rate limit exceeded"]}),
        );
        let c = JiraClient::new(t);
        assert_eq!(
            c.get("/throttled").await.unwrap_err(),
            JiraError::RateLimited {
                retry_after: Some("12".into())
            }
        );
    }

    #[tokio::test]
    async fn not_found_maps_cleanly() {
        let t =
            ReplayTransport::new().on("/missing", 404, serde_json::json!({"errorMessages": []}));
        let c = JiraClient::new(t);
        assert_eq!(c.get("/missing").await.unwrap_err(), JiraError::NotFound);
    }
}
