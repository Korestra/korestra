// SPDX-License-Identifier: Apache-2.0
//! Real connector factory for the collection executor.
//!
//! Maps a stored `sources` row to a concrete read-only connector. Logins are
//! resolved at call time (`connections.rs`) and are never written to the
//! ledger, logs or job records. A missing credential is a
//! FATAL executor error (the source is misconfigured), not a silent empty run.

use async_trait::async_trait;
use korestra_connectors::SourceConnector;
use korestra_domain::TenantId;
use korestra_storage::job_driver::JobExecError;

use crate::executor::ConnectorFactory;

/// A user token (`xoxp-…`), for sources configured with
/// `auth: "user"`: set in Korestra
/// (Connectors) or `SLACK_USER_TOKEN`.
pub fn slack_user_token() -> Option<String> {
    crate::connections::from_env()
        .slack_user_token
        .map(|s| s.value)
}

/// `(reads with a user token, includes DMs)` for a Slack source.
/// A bot token never reads DMs, so a source the owner turned DMs on for reads
/// as the owner.
pub fn slack_auth(config: &serde_json::Value) -> (bool, bool) {
    let user = config.get("auth").and_then(|v| v.as_str()) == Some("user");
    let dms = config
        .get("include_dms")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    (user || dms, dms)
}

/// String list out of a stored source config, accepting a single string for
/// convenience. Used for Slack channel ids and Confluence space keys.
fn string_list(config: &serde_json::Value, key: &str) -> Vec<String> {
    match config.get(key) {
        Some(serde_json::Value::Array(a)) => a
            .iter()
            .filter_map(|v| v.as_str().map(String::from))
            .collect(),
        Some(serde_json::Value::String(s)) => vec![s.clone()],
        _ => vec![],
    }
}

/// Extract `repos` (`["owner/name", ...]`) from a stored source config.
fn repos_from_config(
    config: &serde_json::Value,
) -> Result<Vec<korestra_connector_github::RepoRef>, JobExecError> {
    use korestra_connector_github::RepoRef;
    let mut out = Vec::new();
    let entries = match config.get("repos") {
        Some(serde_json::Value::Array(a)) => a.clone(),
        Some(serde_json::Value::String(s)) => {
            vec![serde_json::Value::String(s.clone())]
        }
        None => vec![],
        Some(other) => {
            return Err(JobExecError::Fatal(format!(
                "source config 'repos' has unsupported shape: {other}"
            )))
        }
    };
    for e in entries {
        let full = e
            .as_str()
            .ok_or_else(|| JobExecError::Fatal("repo entries must be strings".into()))?;
        let (owner, name) = full
            .split_once('/')
            .ok_or_else(|| JobExecError::Fatal(format!("repo '{full}' must be 'owner/name'")))?;
        if owner.is_empty() || name.is_empty() {
            return Err(JobExecError::Fatal(format!(
                "repo '{full}' must be 'owner/name'"
            )));
        }
        out.push(RepoRef::new(owner, name));
    }
    Ok(out)
}

fn project_keys_from_config(config: &serde_json::Value) -> Vec<String> {
    match config.get("project_keys") {
        Some(serde_json::Value::Array(a)) => a
            .iter()
            .filter_map(|v| v.as_str().map(String::from))
            .collect(),
        Some(serde_json::Value::String(s)) => vec![s.clone()],
        _ => vec![],
    }
}

/// Production factory: Korestra's own read-only API connectors.
/// Logins come from the
/// install's Connectors page (local mode), or the project's login (shared
/// mode).
pub struct RealConnectorFactory;

fn missing(what: &str) -> JobExecError {
    JobExecError::Fatal(format!(
        "{what} — connect it on Connectors and the next run uses it"
    ))
}

#[async_trait]
impl ConnectorFactory for RealConnectorFactory {
    async fn build(
        &self,
        tenant_id: TenantId,
        provider: &str,
        _account: &str,
        config: &serde_json::Value,
    ) -> Result<Box<dyn SourceConnector>, JobExecError> {
        let creds = crate::connections::resolved_fresh(tenant_id).await;
        match provider.to_ascii_lowercase().as_str() {
            "github" => {
                use korestra_connector_github::{
                    github_transport, GithubClient, GithubConnector, GithubConnectorConfig,
                };
                let repos = repos_from_config(config)?;
                if repos.is_empty() {
                    return Err(JobExecError::Fatal(
                        "github source config has no 'repos'".into(),
                    ));
                }
                let transport = github_transport(creds.github())
                    .map_err(|e| JobExecError::Fatal(format!("github transport: {e}")))?;
                Ok(Box::new(GithubConnector::new(
                    GithubClient::new(transport),
                    tenant_id,
                    GithubConnectorConfig::new(repos),
                )))
            }
            "jira" => {
                use korestra_connector_jira::{JiraClient, JiraConnector, JiraConnectorConfig};
                let access = creds.atlassian().ok_or_else(|| {
                    missing(
                        "Atlassian login missing (sign in with Atlassian, or its site, email and API token)",
                    )
                })?;
                let transport = access
                    .jira_transport()
                    .map_err(|e| JobExecError::Fatal(format!("jira transport: {e}")))?;
                Ok(Box::new(JiraConnector::new(
                    JiraClient::new(transport),
                    tenant_id,
                    JiraConnectorConfig::new(project_keys_from_config(config)),
                )))
            }
            "slack" => {
                use korestra_connector_slack::{
                    slack_transport, SlackClient, SlackConnector, SlackConnectorConfig,
                };
                let (mut as_user, include_dms) = slack_auth(config);
                // Reading as a person: Sign in with Slack (refreshed), a
                // pasted xoxp-…, SLACK_USER_TOKEN — or the browser session
                // pair (xoxc-… + the d cookie). A source that names channels
                // (one made from links) is read that way too when no bot
                // token is set.
                if !as_user
                    && creds.slack_bot_token.is_none()
                    && !string_list(config, "channels").is_empty()
                    && creds.slack_person().is_some()
                {
                    as_user = true;
                }
                let person = if as_user {
                    Some(creds.slack_person().ok_or_else(|| {
                        missing("this Slack source reads as a person (Sign in with Slack, an xoxp-… token, or the browser web token + d cookie)")
                    })?)
                } else {
                    None
                };
                let transport = match &person {
                    Some(p) => p.transport(),
                    None => {
                        let token = creds
                            .slack_bot_token
                            .as_ref()
                            .ok_or_else(|| missing("Slack login missing (a bot token xoxb-…)"))?
                            .value
                            .clone();
                        // An approved sandbox/proxy harness can stand in for
                        // slack.com; live runs used one. Absent
                        // the override the real Web API host is used.
                        match korestra_domain::environment::var("SLACK_URL")
                            .ok()
                            .filter(|b| !b.trim().is_empty())
                        {
                            Some(base) => {
                                korestra_connector_slack::slack_transport_at(&base, &token)
                            }
                            None => slack_transport(&token),
                        }
                    }
                }
                .map_err(|e| JobExecError::Fatal(format!("slack transport: {e}")))?;
                let team_id = config
                    .get("team_id")
                    .and_then(|v| v.as_str())
                    .map(String::from);
                let mut slack_config =
                    SlackConnectorConfig::new(string_list(config, "channels"), team_id);
                if as_user {
                    slack_config = slack_config.with_user_token(include_dms);
                }
                Ok(Box::new(SlackConnector::new(
                    SlackClient::new(transport),
                    tenant_id,
                    slack_config,
                )))
            }
            "confluence" => {
                use korestra_connector_confluence::{
                    ConfluenceClient, ConfluenceConnector, ConfluenceConnectorConfig,
                };
                let access = creds.atlassian().ok_or_else(|| {
                    missing(
                        "Atlassian login missing (sign in with Atlassian, or its site, email and API token)",
                    )
                })?;
                let transport = access
                    .confluence_transport()
                    .map_err(|e| JobExecError::Fatal(format!("confluence transport: {e}")))?;
                Ok(Box::new(ConfluenceConnector::new(
                    ConfluenceClient::new(transport),
                    tenant_id,
                    ConfluenceConnectorConfig::new(string_list(config, "space_keys")),
                )))
            }
            other => Err(JobExecError::Fatal(format!(
                "no connector available for provider '{other}'"
            ))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// the source chooses its token; DMs
    /// only with the owner's `include_dms`, and then always as the owner.
    #[test]
    fn a_slack_source_chooses_its_token_and_dms_are_read_as_the_owner() {
        assert_eq!(slack_auth(&serde_json::json!({})), (false, false));
        for config in [
            serde_json::json!({"include_dms": true}),
            serde_json::json!({"auth": "bot", "include_dms": true}),
        ] {
            assert_eq!(
                slack_auth(&config),
                (true, true),
                "a bot token never reads DMs"
            );
        }
        assert_eq!(
            slack_auth(&serde_json::json!({"auth": "user"})),
            (true, false)
        );
        assert_eq!(
            slack_auth(&serde_json::json!({"auth": "user", "include_dms": true})),
            (true, true)
        );
    }

    #[test]
    fn repos_config_parses_array_and_string() {
        let a = repos_from_config(&serde_json::json!({"repos": ["o/a", "o/b"]})).unwrap();
        assert_eq!(a.len(), 2);
        let b = repos_from_config(&serde_json::json!({"repos": "o/a"})).unwrap();
        assert_eq!(b.len(), 1);
    }

    #[test]
    fn malformed_repo_is_fatal_not_silent() {
        assert!(repos_from_config(&serde_json::json!({"repos": ["noslash"]})).is_err());
        assert!(repos_from_config(&serde_json::json!({"repos": [42]})).is_err());
    }

    #[test]
    fn missing_repos_is_empty_not_invented() {
        assert!(repos_from_config(&serde_json::json!({}))
            .unwrap()
            .is_empty());
    }

    /// The Slack and Confluence connectors were once built
    /// and tested but never reachable from the executor —
    /// `build` fell through to "no connector available", so a configured
    /// Slack or Confluence source could never collect. A provider that the
    /// product claims to support must resolve to its connector, and a
    /// MISSING CREDENTIAL must be fatal and named, never a silent empty run.
    #[tokio::test]
    async fn every_supported_provider_resolves_and_names_a_missing_credential() {
        let tenant = TenantId::new();
        let factory = RealConnectorFactory;

        // Whatever the ambient environment holds, these providers must not
        // be answered with "no connector available".
        for (provider, config, credential_hint) in [
            (
                "slack",
                serde_json::json!({"channels": ["C123"]}),
                "bot token",
            ),
            (
                "confluence",
                serde_json::json!({"space_keys": ["ENG"]}),
                "site, email and API token",
            ),
        ] {
            let result = factory.build(tenant, provider, "acct", &config).await;
            match result {
                Ok(_) => { /* credentials present in this environment */ }
                Err(JobExecError::Fatal(msg)) => {
                    assert!(
                        !msg.contains("no connector available"),
                        "{provider} must resolve to its connector, got: {msg}"
                    );
                    assert!(
                        msg.contains(credential_hint),
                        "a missing {provider} credential must name what to set, got: {msg}"
                    );
                }
                Err(other) => panic!("{provider}: misconfiguration must be FATAL, got {other:?}"),
            }
        }

        // Negative case unchanged: an unsupported provider is still refused
        // rather than guessed at.
        match factory
            .build(tenant, "myspace", "acct", &serde_json::json!({}))
            .await
        {
            Err(JobExecError::Fatal(m)) => {
                assert!(m.contains("no connector available"), "got: {m}")
            }
            Err(other) => panic!("unknown provider must be FATAL, got {other:?}"),
            Ok(_) => panic!("an unknown provider must never resolve to a connector"),
        }
    }
}
