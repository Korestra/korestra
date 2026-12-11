// SPDX-License-Identifier: Apache-2.0
//! Shared read-only HTTP transport for source connectors.
//!
//! Provider-agnostic by design: a connector configures its base URL and
//! headers; this crate owns the request mechanics and the replay seam used by
//! deterministic tests (rate limits, history rewrite). Only GET is provided —
//! connectors in this phase are read-only by construction.

use std::collections::BTreeMap;

use serde_json::Value;

pub const DEFAULT_USER_AGENT: &str = "korestra-connector/0.1 (read-only)";

#[derive(Debug, thiserror::Error)]
pub enum TransportError {
    #[error("network/transport failure: {0}")]
    Network(String),
}

/// A minimal HTTP response: status, selected headers, JSON body.
#[derive(Debug, Clone)]
pub struct HttpResponse {
    pub status: u16,
    pub headers: BTreeMap<String, String>,
    pub body: Value,
}

impl HttpResponse {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .get(&name.to_ascii_lowercase())
            .map(|s| s.as_str())
    }
}

#[async_trait::async_trait]
pub trait HttpTransport: Send + Sync {
    /// GET `path_and_query` (e.g. `/rest/api/3/myself`) on the configured host.
    async fn get(&self, path_and_query: &str) -> Result<HttpResponse, TransportError>;
}

/// Any transport behind one type (the official-server transports and the
/// direct API one are interchangeable to a connector).
#[derive(Clone)]
pub struct DynTransport(pub std::sync::Arc<dyn HttpTransport>);

#[async_trait::async_trait]
impl HttpTransport for DynTransport {
    async fn get(&self, path_and_query: &str) -> Result<HttpResponse, TransportError> {
        self.0.get(path_and_query).await
    }
}

/// Real transport. Credentials are injected by the caller (resolved from
/// OS-user-private storage); this crate never reads env and never logs them.
pub struct ReqwestTransport {
    client: reqwest::Client,
    base: String,
    headers: Vec<(String, String)>,
    bearer: Option<String>,
    basic: Option<(String, String)>,
}

const MAX_RESPONSE_BYTES: usize = 25 * 1024 * 1024;

struct DynResolver(std::sync::Arc<dyn reqwest::dns::Resolve>);

impl reqwest::dns::Resolve for DynResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        self.0.resolve(name)
    }
}

impl ReqwestTransport {
    pub fn new() -> Result<Self, TransportError> {
        Self::with_builder(reqwest::Client::builder())
    }

    /// Build a transport with a custom DNS resolver (e.g. private-address SSRF
    /// guard) and ambient proxies disabled.
    pub fn with_dns_resolver(
        resolver: std::sync::Arc<dyn reqwest::dns::Resolve>,
    ) -> Result<Self, TransportError> {
        Self::with_builder(
            reqwest::Client::builder()
                .no_proxy()
                .dns_resolver(std::sync::Arc::new(DynResolver(resolver))),
        )
    }

    fn with_builder(builder: reqwest::ClientBuilder) -> Result<Self, TransportError> {
        let client = builder
            .user_agent(DEFAULT_USER_AGENT)
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(std::time::Duration::from_secs(10))
            .timeout(std::time::Duration::from_secs(60))
            .build()
            .map_err(|e| TransportError::Network(e.to_string()))?;
        Ok(Self {
            client,
            base: String::new(),
            headers: Vec::new(),
            bearer: None,
            basic: None,
        })
    }

    pub fn with_base(mut self, base: impl Into<String>) -> Self {
        self.base = base.into();
        self
    }

    pub fn with_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.push((name.into(), value.into()));
        self
    }

    /// Bearer token auth (OAuth-style). Never logged.
    pub fn with_bearer(mut self, token: impl Into<String>) -> Self {
        self.bearer = Some(token.into());
        self
    }

    /// HTTP Basic auth (used by Atlassian API tokens: `email:token`).
    pub fn with_basic(mut self, username: impl Into<String>, password: impl Into<String>) -> Self {
        self.basic = Some((username.into(), password.into()));
        self
    }

    /// The configured host, e.g. `https://slack.com`.
    pub fn base(&self) -> &str {
        &self.base
    }

    /// Every header a request carries, its credential as `Authorization`
    /// included: for a request another machine makes on this one's behalf.
    /// Never logged.
    pub fn request_headers(&self) -> Vec<(String, String)> {
        let mut out = self.headers.clone();
        if let Some(token) = &self.bearer {
            out.push(("Authorization".into(), format!("Bearer {token}")));
        }
        if let Some((user, pass)) = &self.basic {
            use base64::Engine as _;
            out.push((
                "Authorization".into(),
                format!(
                    "Basic {}",
                    base64::engine::general_purpose::STANDARD.encode(format!("{user}:{pass}"))
                ),
            ));
        }
        out
    }
}

#[async_trait::async_trait]
impl HttpTransport for ReqwestTransport {
    async fn get(&self, path_and_query: &str) -> Result<HttpResponse, TransportError> {
        let url = format!("{}{}", self.base, path_and_query);
        let mut req = self.client.get(&url);
        for (k, v) in &self.headers {
            req = req.header(k, v);
        }
        if let Some(token) = &self.bearer {
            req = req.bearer_auth(token);
        }
        if let Some((user, pass)) = &self.basic {
            req = req.basic_auth(user, Some(pass));
        }
        let mut resp = req
            .send()
            .await
            .map_err(|e| TransportError::Network(e.to_string()))?;
        let status = resp.status().as_u16();
        let mut headers = BTreeMap::new();
        for (k, v) in resp.headers().iter() {
            if let Ok(s) = v.to_str() {
                headers.insert(k.as_str().to_ascii_lowercase(), s.to_string());
            }
        }
        let mut raw = Vec::new();
        while let Some(chunk) = resp
            .chunk()
            .await
            .map_err(|e| TransportError::Network(e.to_string()))?
        {
            if raw.len().saturating_add(chunk.len()) > MAX_RESPONSE_BYTES {
                return Err(TransportError::Network(format!(
                    "response exceeded {MAX_RESPONSE_BYTES} bytes"
                )));
            }
            raw.extend_from_slice(&chunk);
        }
        let text = String::from_utf8_lossy(&raw).into_owned();
        let body = serde_json::from_str(&text).unwrap_or(Value::String(text));
        Ok(HttpResponse {
            status,
            headers,
            body,
        })
    }
}

/// Replay transport: answers from a fixed map of path -> response. Test-only;
/// this is how rate-limit and rewrite responses are replayed deterministically.
#[derive(Default, Clone)]
pub struct ReplayTransport {
    responses: BTreeMap<String, HttpResponse>,
    /// Answers for any request starting with a prefix, for queries that carry
    /// a time only known when the request is made. Exact routes win.
    prefixes: Vec<(String, HttpResponse)>,
    /// Every path requested, in order; shared by clones so a test can keep
    /// one and hand the other to a connector.
    requested: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
}

impl ReplayTransport {
    pub fn new() -> Self {
        Self::default()
    }

    /// The paths requested so far, in order.
    pub fn requested(&self) -> Vec<String> {
        self.requested.lock().map(|r| r.clone()).unwrap_or_default()
    }

    pub fn on(mut self, path_and_query: &str, status: u16, body: Value) -> Self {
        self.responses.insert(
            path_and_query.to_string(),
            HttpResponse {
                status,
                headers: BTreeMap::new(),
                body,
            },
        );
        self
    }

    /// Answer every request whose path and query start with `prefix`.
    pub fn on_prefix(mut self, prefix: &str, status: u16, body: Value) -> Self {
        self.prefixes.push((
            prefix.to_string(),
            HttpResponse {
                status,
                headers: BTreeMap::new(),
                body,
            },
        ));
        self
    }

    pub fn on_with_headers(
        mut self,
        path_and_query: &str,
        status: u16,
        headers: &[(&str, &str)],
        body: Value,
    ) -> Self {
        let mut map = BTreeMap::new();
        for (k, v) in headers {
            map.insert(k.to_ascii_lowercase(), (*v).to_string());
        }
        self.responses.insert(
            path_and_query.to_string(),
            HttpResponse {
                status,
                headers: map,
                body,
            },
        );
        self
    }
}

#[async_trait::async_trait]
impl HttpTransport for ReplayTransport {
    async fn get(&self, path_and_query: &str) -> Result<HttpResponse, TransportError> {
        if let Ok(mut r) = self.requested.lock() {
            r.push(path_and_query.to_string());
        }
        Ok(self
            .responses
            .get(path_and_query)
            .or_else(|| {
                self.prefixes
                    .iter()
                    .find(|(p, _)| path_and_query.starts_with(p.as_str()))
                    .map(|(_, r)| r)
            })
            .cloned()
            .unwrap_or(HttpResponse {
                status: 404,
                headers: BTreeMap::new(),
                body: serde_json::json!({"message": "Not Found (no replay fixture)"}),
            }))
    }
}

/// Percent-encode a single path segment (unreserved characters pass through).
pub fn encode_path_segment(segment: &str) -> String {
    let mut out = String::with_capacity(segment.len());
    for b in segment.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn replay_returns_registered_response_and_404_otherwise() {
        let t = ReplayTransport::new().on("/ok", 200, serde_json::json!({"a": 1}));
        let r = t.get("/ok").await.unwrap();
        assert_eq!(r.status, 200);
        assert_eq!(r.body["a"], 1);
        assert_eq!(t.get("/missing").await.unwrap().status, 404);
    }

    #[test]
    fn segments_are_encoded() {
        assert_eq!(encode_path_segment("a b/c"), "a%20b%2Fc");
        assert_eq!(encode_path_segment("simple-1_2.3~"), "simple-1_2.3~");
    }
}
