// SPDX-License-Identifier: Apache-2.0
//! GitHub client: provider-specific error mapping over the shared read-only
//! HTTP transport. Read-only: only GET is issued.

use serde_json::Value;

pub use korestra_connector_http::{
    encode_path_segment, HttpResponse, HttpTransport, ReplayTransport, ReqwestTransport,
    TransportError,
};

pub const GITHUB_API_BASE: &str = "https://api.github.com";
pub const API_VERSION: &str = "2022-11-28";

/// Build a GitHub-configured read-only transport. The token, when present, is
/// used as a bearer credential and is never logged.
pub fn github_transport(token: Option<String>) -> Result<ReqwestTransport, TransportError> {
    let transport = ReqwestTransport::new()?
        .with_base(GITHUB_API_BASE)
        .with_header("Accept", "application/vnd.github+json")
        .with_header("X-GitHub-Api-Version", API_VERSION);
    Ok(match token {
        Some(t) if !t.trim().is_empty() => transport.with_bearer(t),
        _ => transport,
    })
}

/// GitHub's reset hint (seconds since the epoch) said as a time: until when
/// every read is refused, so that a reader stops asking until then.
pub fn reset_hint(reset: &str) -> String {
    match reset
        .trim()
        .parse::<i64>()
        .ok()
        .and_then(|s| chrono::DateTime::from_timestamp(s, 0))
    {
        Some(at) => {
            let minutes = (at - chrono::Utc::now()).num_minutes().max(0);
            format!(
                " until {} UTC (in {minutes} min): every read before then is refused too, so do \
                 not retry (reads without a GitHub login have a low limit)",
                at.format("%H:%M")
            )
        }
        None => format!(" (reset {reset})"),
    }
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum GithubError {
    #[error("resource not found (or not visible to this credential)")]
    NotFound,
    #[error("access denied: {0}")]
    Denied(String),
    /// Rate limit / abuse detection. Carries the reset hint when provided.
    #[error("github rate limited{}", .reset.as_deref().map(reset_hint).unwrap_or_default())]
    RateLimited { reset: Option<String> },
    #[error("github transport failure: {0}")]
    Transport(String),
    #[error("unexpected github response status {0}")]
    Unexpected(u16),
    #[error("github response missing required field: {0}")]
    MissingField(String),
}

impl From<TransportError> for GithubError {
    fn from(e: TransportError) -> Self {
        GithubError::Transport(e.to_string())
    }
}

/// Thin typed client over any [`HttpTransport`].
pub struct GithubClient<T: HttpTransport> {
    transport: T,
}

impl<T: HttpTransport> GithubClient<T> {
    pub fn new(transport: T) -> Self {
        Self { transport }
    }

    pub fn transport(&self) -> &T {
        &self.transport
    }

    /// GET a path and map transport-level statuses into [`GithubError`].
    pub async fn get(&self, path_and_query: &str) -> Result<Value, GithubError> {
        let resp = self.transport.get(path_and_query).await?;
        match resp.status {
            200..=299 => Ok(resp.body),
            304 => Ok(Value::Null),
            401 => Err(GithubError::Denied("unauthorized".into())),
            403 | 429 => {
                let remaining = resp.header("x-ratelimit-remaining");
                let is_rate_limited = resp.status == 429
                    || remaining == Some("0")
                    || resp
                        .body
                        .get("message")
                        .and_then(|m| m.as_str())
                        .is_some_and(|m| m.to_ascii_lowercase().contains("rate limit"));
                if is_rate_limited {
                    Err(GithubError::RateLimited {
                        reset: resp.header("x-ratelimit-reset").map(String::from),
                    })
                } else {
                    let msg = resp
                        .body
                        .get("message")
                        .and_then(|m| m.as_str())
                        .unwrap_or("forbidden")
                        .to_string();
                    Err(GithubError::Denied(msg))
                }
            }
            404 => Err(GithubError::NotFound),
            other => Err(GithubError::Unexpected(other)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn rate_limit_is_distinguished_from_permission_denial() {
        let t = ReplayTransport::new().on_with_headers(
            "/x",
            403,
            &[("x-ratelimit-remaining", "0"), ("x-ratelimit-reset", "123")],
            serde_json::json!({"message": "API rate limit exceeded"}),
        );
        let client = GithubClient::new(t);
        assert_eq!(
            client.get("/x").await.unwrap_err(),
            GithubError::RateLimited {
                reset: Some("123".into())
            }
        );
        // The reset is said as a time, not as seconds since the epoch.
        let said = GithubError::RateLimited {
            reset: Some("1795069412".into()),
        }
        .to_string();
        assert!(
            said.contains("UTC") && !said.contains("1795069412"),
            "{said}"
        );

        let t = ReplayTransport::new().on(
            "/y",
            403,
            serde_json::json!({"message": "Resource not accessible by token"}),
        );
        let client = GithubClient::new(t);
        assert!(matches!(
            client.get("/y").await.unwrap_err(),
            GithubError::Denied(_)
        ));
    }

    #[tokio::test]
    async fn not_found_and_unauthorized_map_to_distinct_errors() {
        let t = ReplayTransport::new()
            .on("/missing", 404, serde_json::json!({"message": "Not Found"}))
            .on(
                "/private",
                401,
                serde_json::json!({"message": "Bad credentials"}),
            );
        let client = GithubClient::new(t);
        assert_eq!(
            client.get("/missing").await.unwrap_err(),
            GithubError::NotFound
        );
        assert!(matches!(
            client.get("/private").await.unwrap_err(),
            GithubError::Denied(_)
        ));
    }
}
