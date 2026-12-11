// SPDX-License-Identifier: Apache-2.0
//! Slack scoped conversation connector.
//!
//! Read-only Web API client over the shared HTTP transport.
//! Default (bot token): selected public/private channels the app is a member
//! of; DMs/MPIMs are OFF (never requested). With a user token:
//! every conversation
//! that person is in, and DMs/MPIMs only when the owner set `include_dms`.
//! Native version = `ts` + content hash so timestamp collisions cannot merge
//! revisions (Slack edits keep `ts`).

use std::collections::BTreeMap;

use async_trait::async_trait;
use chrono::Utc;
use korestra_connector_http::{HttpTransport, ReqwestTransport, TransportError};
use korestra_connectors::capability::{CapabilityManifest, ConnectorFeatures, PaginationPolicy};
use korestra_connectors::{
    AclSnapshot, AclVisibility, ChangeCursor, ChangePage, ConnectorError, DiscoveredSource, Gap,
    NormalizedItem, ProviderIdentity, ProviderItemStamp, ReconcileReport, SourceConnector,
};
use korestra_domain::TenantId;
use serde_json::Value;

pub const PROVIDER: &str = "slack";
pub const MAX_MESSAGES_PER_CHANNEL: usize = 2000;
pub const MAX_CONVERSATIONS: usize = 200;
/// Cursor key: the last conversation (by id) a run read when there are more
/// than one run reads. Channel ids never start with `#`.
const CONVERSATIONS_AFTER: &str = "#conversations_after";

#[derive(Debug, Clone)]
pub struct SlackConnectorConfig {
    /// Channel IDs to observe. Empty = observe every public channel the app
    /// is a member of (discovery scope); explicit IDs win when provided.
    pub channels: Vec<String>,
    /// Workspace/team namespace. Required for correct identity when the app
    /// can observe channels from more than one team (org app / shared
    /// channels); `None` means single-workspace install.
    pub team_id: Option<String>,
    pub max_messages_per_channel: usize,
    /// Read with a user token: with no explicit `channels`, every
    /// conversation that person is a member of, re-listed on every run.
    pub user_token: bool,
    /// DMs and group DMs. Only ever true for a user token, and only when the
    /// owner configured it.
    pub include_dms: bool,
    /// Conversations observed per run, at most (the rest is a gap).
    pub max_conversations: usize,
}

impl SlackConnectorConfig {
    pub fn new(channels: Vec<String>, team_id: Option<String>) -> Self {
        Self {
            channels,
            team_id,
            max_messages_per_channel: MAX_MESSAGES_PER_CHANNEL,
            user_token: false,
            include_dms: false,
            max_conversations: MAX_CONVERSATIONS,
        }
    }

    /// Read as the person whose token this is (see the module docs).
    pub fn with_user_token(mut self, include_dms: bool) -> Self {
        self.user_token = true;
        self.include_dms = include_dms;
        self
    }
}

/// Default Slack Web API host.
pub const SLACK_API_BASE: &str = "https://slack.com";

/// Build the read-only Slack Web API transport (Bearer bot token, never logged).
pub fn slack_transport(token: &str) -> Result<ReqwestTransport, TransportError> {
    slack_transport_at(SLACK_API_BASE, token)
}

/// Transport against a custom base (approved sandbox/proxy harness).
/// Bearer token is never logged; base defaults to `https://slack.com` via
/// `slack_transport`.
pub fn slack_transport_at(base: &str, token: &str) -> Result<ReqwestTransport, TransportError> {
    Ok(ReqwestTransport::new()?
        .with_base(base.to_string())
        .with_header("Accept", "application/json")
        .with_bearer(token))
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum SlackError {
    #[error("slack api error: {0}")]
    Api(String),
    #[error("access denied: {0}")]
    Denied(String),
    #[error("slack rate limited{retry}", retry = .0.as_deref().map(|r| format!(" (retry after {r}s)")).unwrap_or_default())]
    RateLimited(Option<String>),
    #[error("slack transport failure: {0}")]
    Transport(String),
    #[error("unexpected slack response status {0}")]
    Unexpected(u16),
}

impl From<TransportError> for SlackError {
    fn from(e: TransportError) -> Self {
        SlackError::Transport(e.to_string())
    }
}

/// Slack Web API client. GET-only; `ok:false` envelopes are errors even on
/// HTTP 200 (Slack reports `not_in_channel`, `ratelimited`, ... that way).
pub struct SlackClient<T: HttpTransport> {
    transport: T,
}

impl<T: HttpTransport> SlackClient<T> {
    pub fn new(transport: T) -> Self {
        Self { transport }
    }

    pub fn transport(&self) -> &T {
        &self.transport
    }

    pub async fn get(&self, path_and_query: &str) -> Result<Value, SlackError> {
        let resp = self.transport.get(path_and_query).await?;
        match resp.status {
            200..=299 => {
                let ok = resp
                    .body
                    .get("ok")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                if !ok {
                    let err = resp
                        .body
                        .get("error")
                        .and_then(|e| e.as_str())
                        .unwrap_or("unknown_error")
                        .to_string();
                    // `ratelimited` arrives as ok:false on HTTP 200 for some
                    // app classes; treat it exactly like an HTTP 429.
                    if err == "ratelimited" {
                        return Err(SlackError::RateLimited(
                            resp.header("retry-after").map(String::from),
                        ));
                    }
                    return Err(SlackError::Api(err));
                }
                Ok(resp.body)
            }
            429 => Err(SlackError::RateLimited(
                resp.header("retry-after").map(String::from),
            )),
            401 | 403 => Err(SlackError::Denied(
                resp.body
                    .get("error")
                    .and_then(|e| e.as_str())
                    .unwrap_or("forbidden")
                    .to_string(),
            )),
            other => Err(SlackError::Unexpected(other)),
        }
    }
}

fn map_slack_error(context: &str, e: SlackError) -> ConnectorError {
    match e {
        SlackError::Denied(m) => ConnectorError::AccessDenied(format!("{context}: {m}")),
        SlackError::RateLimited(r) => ConnectorError::Transport(format!(
            "{context}: rate limited{}",
            r.map(|x| format!(" (retry after {x}s)"))
                .unwrap_or_default()
        )),
        SlackError::Api(m) => {
            if matches!(
                m.as_str(),
                "invalid_auth"
                    | "token_revoked"
                    | "not_authed"
                    | "account_inactive"
                    | "token_expired"
            ) {
                ConnectorError::CredentialRejected(format!("{context}: {m}"))
            } else if matches!(m.as_str(), "missing_scope" | "not_allowed_token_type") {
                ConnectorError::AccessDenied(format!("{context}: {m}"))
            } else {
                ConnectorError::Transport(format!("{context}: {m}"))
            }
        }
        SlackError::Transport(m) => ConnectorError::Transport(format!("{context}: {m}")),
        SlackError::Unexpected(s) => ConnectorError::Transport(format!("{context}: status {s}")),
    }
}

/// One observed Slack message (top-level or thread reply), already normalized.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SlackMessage {
    pub channel: String,
    pub channel_name: Option<String>,
    /// `im` or `mpim` for direct and group-direct messages; `None` for
    /// channels. Not part of the content hash.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conversation_kind: Option<String>,
    pub ts: String,
    /// Parent timestamp when this is a thread reply (`thread_ts` present and
    /// different from `ts`).
    pub thread_ts: Option<String>,
    pub user: Option<String>,
    pub bot_id: Option<String>,
    pub text: String,
    pub edited: bool,
    /// Provider-reported deletion marker in the observed window (Slack only
    /// reports this for events; the poller records it as an observation).
    pub subtype: Option<String>,
    pub event_time: Option<String>,
    pub gaps: Vec<Gap>,
    pub content_hash: String,
    pub native_version: String,
    /// A thread parent with replies (`reply_count > 0`, or `thread_ts ==
    /// ts`). Not part of the content hash.
    #[serde(default)]
    pub has_replies: bool,
    /// When the message was last edited (`edited.ts`), and — for a thread
    /// parent — its newest reply (`latest_reply`). Not part of the content
    /// hash; they tell a reader what changed after the first read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub edited_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_reply: Option<String>,
    /// Files shared in the message (name, type, the authenticated download
    /// link). Metadata only; not part of the content hash. A reader that
    /// gives images to a model fetches them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<SlackFile>,
}

/// A file shared in a Slack message.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SlackFile {
    pub id: String,
    pub name: String,
    /// `image/png`, …
    pub mimetype: String,
    /// `url_private`: downloads with the token that read the message.
    pub url: String,
    /// Bytes, when Slack says.
    pub size: Option<u64>,
}

/// The files of a `conversations.history` / `replies` message.
fn files_of(msg: &Value) -> Vec<SlackFile> {
    msg.get("files")
        .and_then(|f| f.as_array())
        .map(|files| {
            files
                .iter()
                .filter_map(|f| {
                    let s = |k: &str| f.get(k).and_then(|v| v.as_str()).unwrap_or("").to_string();
                    let url = s("url_private");
                    (!url.is_empty()).then(|| SlackFile {
                        id: s("id"),
                        name: Some(s("name"))
                            .filter(|n| !n.is_empty())
                            .unwrap_or_else(|| s("title")),
                        mimetype: s("mimetype"),
                        url,
                        size: f.get("size").and_then(|v| v.as_u64()),
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

/// SHA-256 over the canonical observation content.
pub fn message_content_hash(m: &SlackMessage) -> String {
    use sha2::{Digest, Sha256};
    let canonical = serde_json::json!({
        "channel": m.channel,
        "ts": m.ts,
        "thread_ts": m.thread_ts,
        "user": m.user,
        "bot_id": m.bot_id,
        "text": m.text,
        "edited": m.edited,
        "subtype": m.subtype,
    });
    let mut hasher = Sha256::new();
    hasher.update(canonical.to_string().as_bytes());
    hex::encode(hasher.finalize())
}

/// Native version = ts + short content hash: same-timestamp edits stay
/// distinct revisions, identical content stays idempotent.
pub fn native_version(ts: &str, content_hash: &str) -> String {
    format!("{ts}#{}", &content_hash[..content_hash.len().min(16)])
}

/// Observed membership/retention limitations for one channel (explicit gaps).
pub fn membership_gaps(channel_id: &str, reason: &str) -> Vec<Gap> {
    vec![Gap::ListingIncomplete {
        scope: format!("membership:{channel_id}"),
        reason: reason.to_string(),
    }]
}

pub struct SlackConnector<T: HttpTransport> {
    client: SlackClient<T>,
    tenant_id: TenantId,
    config: SlackConnectorConfig,
    capabilities: CapabilityManifest,
    /// The cursor the last `bootstrap` built, including where older history
    /// continues — handed to `bootstrap_cursor`, which only sees items.
    pending_cursor: std::sync::Mutex<Option<BTreeMap<String, String>>>,
    /// Display names by user id, looked up once (`users.list`); empty when
    /// the token may not list people.
    people: std::sync::Mutex<Option<BTreeMap<String, String>>>,
}

/// One chunk of history.
#[derive(Debug, Default)]
pub struct HistoryChunk {
    pub messages: Vec<SlackMessage>,
    pub gaps: Vec<Gap>,
    /// Older messages remain in the range: the next chunk reads below this
    /// `ts` (the oldest message read in this one).
    pub continue_before: Option<String>,
}

impl HistoryChunk {
    fn deferred(mut self, channel_id: &str, max_messages: usize) -> Self {
        self.continue_before = self.messages.last().map(|m| m.ts.clone());
        self.gaps.push(Gap::Deferred {
            scope: format!("history:{channel_id}"),
            reason: format!("read {max_messages} messages this run; older ones next run"),
        });
        self
    }
}

/// One chunk of a thread.
#[derive(Debug, Default)]
pub struct ThreadChunk {
    pub messages: Vec<SlackMessage>,
    pub gaps: Vec<Gap>,
    /// Later replies remain: the next chunk reads after this `ts` (the
    /// newest reply read in this one).
    pub continue_after: Option<String>,
}

/// What one bounded read of a conversation produced.
#[derive(Debug, Default)]
pub struct ObservedRange {
    pub items: Vec<NormalizedItem>,
    pub gaps: Vec<Gap>,
    pub continue_before: Option<String>,
}

impl<T: HttpTransport> SlackConnector<T> {
    pub fn new(client: SlackClient<T>, tenant_id: TenantId, config: SlackConnectorConfig) -> Self {
        Self {
            client,
            tenant_id,
            config,
            capabilities: CapabilityManifest {
                manifest_version: 1,
                provider: PROVIDER.into(),
                features: ConnectorFeatures {
                    revisions: true,
                    deltas: true,
                    // Polling the Web API has no deletion tombstones: a missing
                    // message is uncertainty (gap), never an asserted deletion.
                    deletes: false,
                    acls: true,
                },
                pagination: PaginationPolicy {
                    kind: "cursor".into(),
                    max_page_size: 200,
                },
                limitations: vec![
                    concat!("read-only: no messages posted, edited or deleted by ", korestra_domain::product!()).into(),
                    "DMs and multi-party DMs are OFF: conversations.list never requests im/mpim types — unless a user token is configured with include_dms".into(),
                    "no inferred consensus: messages are attributed individually; nothing aggregates intent".into(),
                    "deleted messages have no polling tombstone; disappearance is an explicit gap, prior revisions retained".into(),
                    "provider retention windows bound what polling can see; already-expired content is permanently unavailable (retention gap)".into(),
                    "membership is observed at collection time; channels the app is removed from surface membership gaps".into(),
                    "internal-workspace-app assumption: single-team install unless team_id is set; org-app/shared-channel cross-team observations are refused with gaps".into(),
                    "message text is inert plain text; attachments/files are metadata-only (no binary fetch)".into(),
                    "long histories are read newest first in chunks; older messages arrive over the following runs".into(),
                ],
            },
            pending_cursor: std::sync::Mutex::new(None),
            people: std::sync::Mutex::new(None),
        }
    }

    pub fn client(&self) -> &SlackClient<T> {
        &self.client
    }

    pub fn config(&self) -> &SlackConnectorConfig {
        &self.config
    }

    /// Identity namespace: `slack:<team>` account, native id `<channel>:<ts>`.
    pub fn identity(&self, channel_id: &str, ts: &str) -> ProviderIdentity {
        let account = format!(
            "slack:{}",
            self.config
                .team_id
                .clone()
                .unwrap_or_else(|| "workspace".into())
        );
        ProviderIdentity::new(
            self.tenant_id,
            PROVIDER,
            &account,
            &format!("{channel_id}:{ts}"),
        )
    }

    /// Part of the published DMs-off behaviour: im/mpim are requested only
    /// for a user token the owner configured with `include_dms`.
    fn channels_list_path(&self) -> String {
        if self.config.user_token && self.config.include_dms {
            "/api/conversations.list?limit=200&types=public_channel,private_channel,mpim,im".into()
        } else {
            "/api/conversations.list?limit=200&types=public_channel,private_channel".into()
        }
    }

    /// Workspace members by id: (handle, display name). Used to name DMs and
    /// authors. Read to the last page: a large workspace has thousands of
    /// people, and a name missing from a late page left messages unnamed.
    pub async fn users_list(&self) -> Result<BTreeMap<String, (String, String)>, ConnectorError> {
        let mut out = BTreeMap::new();
        let mut cursor: Option<String> = None;
        let mut asked = std::collections::BTreeSet::new();
        loop {
            let mut path = "/api/users.list?limit=200".to_string();
            if let Some(c) = &cursor {
                path.push_str(&format!(
                    "&cursor={}",
                    korestra_connector_http::encode_path_segment(c)
                ));
            }
            let body = self
                .client
                .get(&path)
                .await
                .map_err(|e| map_slack_error("users_list", e))?;
            for m in body["members"].as_array().into_iter().flatten() {
                let s = |v: &Value| v.as_str().unwrap_or("").trim().to_string();
                let handle = s(&m["name"]);
                let display = [&m["profile"]["display_name"], &m["real_name"], &m["name"]]
                    .into_iter()
                    .map(s)
                    .find(|n| !n.is_empty())
                    .unwrap_or_default();
                out.insert(s(&m["id"]), (handle, display));
            }
            cursor = body["response_metadata"]["next_cursor"]
                .as_str()
                .filter(|c| !c.is_empty())
                .map(String::from);
            // A cursor handed back twice would page forever.
            match &cursor {
                Some(c) if asked.insert(c.clone()) => {}
                _ => break,
            }
        }
        Ok(out)
    }

    /// What a person calls a conversation: `general`, `DM with Alice`,
    /// `group DM with Alice, Bob`.
    pub fn conversation_label(
        channel: &SlackChannel,
        users: &BTreeMap<String, (String, String)>,
    ) -> String {
        match channel.kind.as_str() {
            "im" => {
                let who = channel
                    .dm_user
                    .as_ref()
                    .and_then(|u| users.get(u))
                    .map(|(_, d)| d.clone())
                    .or_else(|| channel.dm_user.clone())
                    .unwrap_or_else(|| "someone".into());
                format!("DM with {who}")
            }
            "mpim" => {
                // `mpdm-sam--alice--bob-1`: handles, in order.
                let names: Vec<String> = channel
                    .name
                    .trim_start_matches("mpdm-")
                    .rsplit_once('-')
                    .map(|(people, _)| people)
                    .unwrap_or(&channel.name)
                    .split("--")
                    .map(|h| {
                        users
                            .values()
                            .find(|(handle, _)| handle == h)
                            .map(|(_, d)| d.clone())
                            .unwrap_or_else(|| h.to_string())
                    })
                    .collect();
                format!("group DM with {}", names.join(", "))
            }
            _ => channel.name.clone(),
        }
    }

    /// The conversations a user-token run reads: every one the person is in.
    fn user_targets(&self, channels: &[SlackChannel]) -> Vec<SlackChannel> {
        channels
            .iter()
            .filter(|c| c.is_member || c.kind == "im" || c.kind == "mpim")
            .filter(|c| self.config.include_dms || (c.kind != "im" && c.kind != "mpim"))
            .cloned()
            .collect()
    }

    /// This run's share of more conversations than one run reads: the next
    /// `max_conversations` by id after the last one the previous run read
    /// (`previous[CONVERSATIONS_AFTER]`). While some are left the run is
    /// deferred, so the next chunk is queued at once; the chunk that reaches
    /// the last one ends the pass, and the next scheduled run starts over.
    fn this_runs_share(
        &self,
        mut targets: Vec<SlackChannel>,
        previous: &BTreeMap<String, String>,
        next: &mut BTreeMap<String, String>,
        gaps: &mut Vec<Gap>,
    ) -> Vec<SlackChannel> {
        let max = self.config.max_conversations.max(1);
        if targets.len() <= max {
            next.remove(CONVERSATIONS_AFTER);
            return targets;
        }
        targets.sort_by(|a, b| a.id.cmp(&b.id));
        let start = previous
            .get(CONVERSATIONS_AFTER)
            .and_then(|after| targets.iter().position(|c| c.id > *after))
            .unwrap_or(0);
        let total = targets.len();
        let share: Vec<SlackChannel> = targets.into_iter().skip(start).take(max).collect();
        let end = start + share.len();
        match share.last() {
            Some(last) if end < total => {
                next.insert(CONVERSATIONS_AFTER.into(), last.id.clone());
                gaps.push(Gap::Deferred {
                    scope: "conversations".into(),
                    reason: format!(
                        "{total} conversations; {}–{end} read this run, the rest on the next runs",
                        start + 1
                    ),
                });
            }
            _ => {
                next.remove(CONVERSATIONS_AFTER);
            }
        }
        share
    }

    fn parse_channel(ch: &Value) -> SlackChannel {
        let s = |k: &str| ch.get(k).and_then(|v| v.as_str()).unwrap_or("").to_string();
        let flag = |k: &str| ch.get(k).and_then(|v| v.as_bool()).unwrap_or(false);
        SlackChannel {
            id: s("id"),
            name: s("name"),
            is_private: flag("is_private"),
            // `users.conversations` lists only conversations the caller is
            // in, and does not always say so.
            is_member: flag("is_member") || flag("is_im"),
            team: ch
                .get("context_team_id")
                .or_else(|| ch.get("team_id"))
                .and_then(|v| v.as_str())
                .map(String::from),
            kind: if flag("is_im") {
                "im"
            } else if flag("is_mpim") {
                "mpim"
            } else if flag("is_private") {
                "private"
            } else {
                "channel"
            }
            .into(),
            dm_user: ch["user"].as_str().map(String::from),
        }
    }

    /// Page through a conversation listing (`conversations.list` or
    /// `users.conversations`). Listing is metadata only, so it is read to the
    /// end; past `max_pages` the rest is recorded as truncated.
    async fn list_conversations_at(
        &self,
        base_path: &str,
        context: &str,
        max_pages: usize,
    ) -> Result<(Vec<SlackChannel>, Vec<Gap>), ConnectorError> {
        let mut out = Vec::new();
        let mut gaps = Vec::new();
        let mut cursor: Option<String> = None;
        for page in 1.. {
            if page > max_pages {
                gaps.push(Gap::Truncated {
                    scope: "channels".into(),
                    reason: format!(
                        "{context} has more than {max_pages} pages; the first {} conversations are used",
                        out.len()
                    ),
                });
                break;
            }
            let mut path = base_path.to_string();
            if let Some(c) = &cursor {
                path.push_str(&format!(
                    "&cursor={}",
                    korestra_connector_http::encode_path_segment(c)
                ));
            }
            let body = self
                .client
                .get(&path)
                .await
                .map_err(|e| map_slack_error(context, e))?;
            let Some(channels) = body.get("channels").and_then(|c| c.as_array()) else {
                gaps.push(Gap::ListingIncomplete {
                    scope: "channels".into(),
                    reason: format!("{context} response had no channels array"),
                });
                break;
            };
            out.extend(channels.iter().map(Self::parse_channel));
            cursor = body
                .get("response_metadata")
                .and_then(|m| m.get("next_cursor"))
                .and_then(|c| c.as_str())
                .filter(|c| !c.is_empty())
                .map(String::from);
            if cursor.is_none() {
                break;
            }
        }
        Ok((out, gaps))
    }

    /// Every channel the token can see in the workspace. Used to DISCOVER
    /// channels, never to collect them: a large workspace has thousands.
    pub async fn list_channels(&self) -> Result<(Vec<SlackChannel>, Vec<Gap>), ConnectorError> {
        self.list_channels_bounded(200).await
    }

    /// [`Self::list_channels`] read at most `max_pages` pages deep; what is
    /// left is a `Truncated` gap.
    pub async fn list_channels_bounded(
        &self,
        max_pages: usize,
    ) -> Result<(Vec<SlackChannel>, Vec<Gap>), ConnectorError> {
        self.list_conversations_at(&self.channels_list_path(), "list_channels", max_pages)
            .await
    }

    /// The conversations the token's own user (or bot) is in —
    /// `users.conversations`. What an unconfigured source reads.
    pub async fn member_conversations(
        &self,
    ) -> Result<(Vec<SlackChannel>, Vec<Gap>), ConnectorError> {
        let path = if self.config.user_token && self.config.include_dms {
            "/api/users.conversations?limit=200&types=public_channel,private_channel,mpim,im"
        } else {
            "/api/users.conversations?limit=200&types=public_channel,private_channel"
        };
        self.list_conversations_at(path, "member_conversations", 200)
            .await
    }

    /// One configured channel, looked up by id (`conversations.info`).
    /// `Ok(None)` with a gap when Slack does not show it to this token.
    pub async fn channel_info(
        &self,
        channel_id: &str,
    ) -> Result<(Option<SlackChannel>, Vec<Gap>), ConnectorError> {
        let path = format!(
            "/api/conversations.info?channel={}",
            korestra_connector_http::encode_path_segment(channel_id)
        );
        match self.client.get(&path).await {
            Ok(body) => match body.get("channel") {
                Some(ch) => Ok((Some(Self::parse_channel(ch)), vec![])),
                None => Ok((
                    None,
                    vec![Gap::Truncated {
                        scope: format!("membership:{channel_id}"),
                        reason: "conversations.info returned no channel".into(),
                    }],
                )),
            },
            Err(e @ SlackError::RateLimited(_)) | Err(e @ SlackError::Transport(_)) => {
                Err(map_slack_error("channel_info", e))
            }
            Err(e) => Ok((
                None,
                vec![Gap::Truncated {
                    scope: format!("membership:{channel_id}"),
                    reason: format!("channel {channel_id} is not visible to this token: {e}"),
                }],
            )),
        }
    }

    /// Fetch one bounded history page set for a channel up to `oldest`
    /// (inclusive lower bound semantics of the Web API: messages strictly
    /// newer than `oldest`). Returns messages + explicit gaps. Kept for the
    /// chat agent's live reads; collection uses [`Self::history_range`].
    pub async fn channel_history(
        &self,
        channel_id: &str,
        channel_name: Option<&str>,
        oldest: Option<&str>,
        max_messages: usize,
    ) -> Result<(Vec<SlackMessage>, Vec<Gap>), ConnectorError> {
        let chunk = self
            .history_range(channel_id, channel_name, oldest, None, max_messages)
            .await?;
        Ok((chunk.messages, chunk.gaps))
    }

    /// One chunk of a conversation's history between `oldest` and `latest`
    /// (both exclusive, either open), newest first, at most `max_messages`.
    /// When older messages remain in the range, `continue_before` says
    /// where the next chunk starts and a `Deferred` gap is recorded.
    pub async fn history_range(
        &self,
        channel_id: &str,
        channel_name: Option<&str>,
        oldest: Option<&str>,
        latest: Option<&str>,
        max_messages: usize,
    ) -> Result<HistoryChunk, ConnectorError> {
        let mut chunk = HistoryChunk::default();
        let mut cursor: Option<String> = None;
        loop {
            let mut path = format!(
                "/api/conversations.history?channel={}&limit=200",
                korestra_connector_http::encode_path_segment(channel_id)
            );
            if let Some(o) = oldest {
                path.push_str(&format!(
                    "&oldest={}",
                    korestra_connector_http::encode_path_segment(o)
                ));
            }
            if let Some(l) = latest {
                path.push_str(&format!(
                    "&latest={}",
                    korestra_connector_http::encode_path_segment(l)
                ));
            }
            if let Some(c) = &cursor {
                path.push_str(&format!(
                    "&cursor={}",
                    korestra_connector_http::encode_path_segment(c)
                ));
            }
            let body = match self.client.get(&path).await {
                Ok(b) => b,
                // A throttle or a broken connection is retried as a whole
                // run; never swallowed into a gap (that would under-report
                // coverage) and never conflated with access denial.
                Err(e @ SlackError::RateLimited(_)) | Err(e @ SlackError::Transport(_)) => {
                    return Err(map_slack_error(&format!("history:{channel_id}"), e));
                }
                Err(e) => {
                    // A denied/unreadable channel is uncertainty about the
                    // window, never a deletion — and not something a retry
                    // fixes, so it does not hold the other channels back.
                    let reason = match &e {
                        SlackError::Denied(m) => format!("membership denied: {m}"),
                        other => other.to_string(),
                    };
                    chunk.gaps.push(Gap::Truncated {
                        scope: format!("membership:{channel_id}"),
                        reason,
                    });
                    return Ok(chunk);
                }
            };
            let Some(messages) = body.get("messages").and_then(|m| m.as_array()) else {
                chunk.gaps.push(Gap::ListingIncomplete {
                    scope: format!("history:{channel_id}"),
                    reason: "conversations.history response had no messages array".into(),
                });
                return Ok(chunk);
            };
            for msg in messages {
                if chunk.messages.len() >= max_messages {
                    return Ok(chunk.deferred(channel_id, max_messages));
                }
                chunk
                    .messages
                    .push(self.parse_message(msg, channel_id, channel_name));
            }
            let has_more = body
                .get("has_more")
                .and_then(|h| h.as_bool())
                .unwrap_or(false);
            cursor = body
                .get("response_metadata")
                .and_then(|m| m.get("next_cursor"))
                .and_then(|c| c.as_str())
                .filter(|c| !c.is_empty())
                .map(String::from);
            if !has_more || cursor.is_none() {
                return Ok(chunk);
            }
            if chunk.messages.len() >= max_messages {
                return Ok(chunk.deferred(channel_id, max_messages));
            }
        }
    }

    /// Fetch all replies of one thread (bounded). Old threads with new replies
    /// are fully re-read, which is the documented old-thread guarantee.
    pub async fn thread_replies(
        &self,
        channel_id: &str,
        channel_name: Option<&str>,
        thread_ts: &str,
        max_messages: usize,
    ) -> Result<(Vec<SlackMessage>, Vec<Gap>), ConnectorError> {
        let chunk = self
            .thread_range(channel_id, channel_name, thread_ts, None, max_messages)
            .await?;
        let mut gaps = chunk.gaps;
        if chunk.continue_after.is_some() {
            gaps.push(Gap::Truncated {
                scope: format!("thread:{channel_id}:{thread_ts}"),
                reason: format!("thread longer than {max_messages} replies; the rest is not read"),
            });
        }
        Ok((chunk.messages, gaps))
    }

    /// One chunk of a thread, oldest first: the parent and its replies, or —
    /// with `after` — only the replies newer than that `ts`. At most
    /// `max_messages`; when later replies remain, `continue_after` says where
    /// the next chunk starts.
    pub async fn thread_range(
        &self,
        channel_id: &str,
        channel_name: Option<&str>,
        thread_ts: &str,
        after: Option<&str>,
        max_messages: usize,
    ) -> Result<ThreadChunk, ConnectorError> {
        let mut chunk = ThreadChunk::default();
        let mut cursor: Option<String> = None;
        let mut collected = 0usize;
        loop {
            let mut path = format!(
                "/api/conversations.replies?channel={}&ts={}&limit=200",
                korestra_connector_http::encode_path_segment(channel_id),
                korestra_connector_http::encode_path_segment(thread_ts)
            );
            if let Some(a) = after {
                path.push_str(&format!(
                    "&oldest={}",
                    korestra_connector_http::encode_path_segment(a)
                ));
            }
            if let Some(c) = &cursor {
                path.push_str(&format!(
                    "&cursor={}",
                    korestra_connector_http::encode_path_segment(c)
                ));
            }
            let body = match self.client.get(&path).await {
                Ok(b) => b,
                Err(e @ SlackError::RateLimited(_)) | Err(e @ SlackError::Transport(_)) => {
                    return Err(map_slack_error(
                        &format!("thread:{channel_id}:{thread_ts}"),
                        e,
                    ));
                }
                Err(e) => {
                    chunk.gaps.push(Gap::Truncated {
                        scope: format!("thread:{channel_id}:{thread_ts}"),
                        reason: format!("thread replies unreadable: {e}"),
                    });
                    return Ok(chunk);
                }
            };
            let Some(messages) = body.get("messages").and_then(|m| m.as_array()) else {
                chunk.gaps.push(Gap::ListingIncomplete {
                    scope: format!("thread:{channel_id}:{thread_ts}"),
                    reason: "conversations.replies response had no messages array".into(),
                });
                return Ok(chunk);
            };
            for msg in messages {
                // Slack repeats the parent at the top of every page; it is
                // read once, and not at all when continuing after a reply.
                if msg.get("ts").and_then(|t| t.as_str()) == Some(thread_ts)
                    && (collected > 0 || after.is_some())
                {
                    continue;
                }
                if collected >= max_messages {
                    chunk.continue_after = chunk.messages.last().map(|m| m.ts.clone());
                    return Ok(chunk);
                }
                collected += 1;
                chunk
                    .messages
                    .push(self.parse_message(msg, channel_id, channel_name));
            }
            let has_more = body
                .get("has_more")
                .and_then(|h| h.as_bool())
                .unwrap_or(false);
            cursor = body
                .get("response_metadata")
                .and_then(|m| m.get("next_cursor"))
                .and_then(|c| c.as_str())
                .filter(|c| !c.is_empty())
                .map(String::from);
            if !has_more || cursor.is_none() {
                return Ok(chunk);
            }
            if collected >= max_messages {
                chunk.continue_after = chunk.messages.last().map(|m| m.ts.clone());
                return Ok(chunk);
            }
        }
    }

    fn parse_message(
        &self,
        msg: &Value,
        channel_id: &str,
        channel_name: Option<&str>,
    ) -> SlackMessage {
        let ts = msg
            .get("ts")
            .and_then(|t| t.as_str())
            .unwrap_or("")
            .to_string();
        let raw_thread = msg.get("thread_ts").and_then(|t| t.as_str());
        let has_replies = msg
            .get("reply_count")
            .and_then(|n| n.as_u64())
            .is_some_and(|n| n > 0)
            || raw_thread == Some(ts.as_str());
        let thread_ts = raw_thread.filter(|t| *t != ts).map(String::from);
        let m = SlackMessage {
            channel: channel_id.to_string(),
            channel_name: channel_name.map(String::from),
            conversation_kind: None,
            ts,
            thread_ts,
            user: msg.get("user").and_then(|u| u.as_str()).map(String::from),
            bot_id: msg.get("bot_id").and_then(|b| b.as_str()).map(String::from),
            text: msg
                .get("text")
                .and_then(|t| t.as_str())
                .unwrap_or("")
                .to_string(),
            edited: msg.get("edited").is_some(),
            subtype: msg
                .get("subtype")
                .and_then(|s| s.as_str())
                .map(String::from),
            event_time: None,
            gaps: vec![],
            content_hash: String::new(),
            native_version: String::new(),
            has_replies,
            edited_at: msg
                .get("edited")
                .and_then(|e| e.get("ts"))
                .and_then(|t| t.as_str())
                .map(String::from),
            latest_reply: msg
                .get("latest_reply")
                .and_then(|t| t.as_str())
                .map(String::from),
            files: files_of(msg),
        };
        let hash = message_content_hash(&m);
        SlackMessage {
            content_hash: hash.clone(),
            native_version: native_version(&m.ts, &hash),
            ..m
        }
    }

    /// Look people up once, before messages are recorded; a token that may
    /// not list people leaves every message with its user id only.
    async fn load_people(&self) {
        if self.people.lock().map(|p| p.is_some()).unwrap_or(true) {
            return;
        }
        let names: BTreeMap<String, String> = self
            .users_list()
            .await
            .unwrap_or_default()
            .into_iter()
            .filter(|(_, (_, display))| !display.is_empty())
            .map(|(id, (_, display))| (id, display))
            .collect();
        if let Ok(mut p) = self.people.lock() {
            *p = Some(names);
        }
    }

    fn person_name(&self, user: &str) -> Option<String> {
        self.people
            .lock()
            .ok()
            .and_then(|p| p.as_ref().and_then(|m| m.get(user).cloned()))
    }

    fn message_to_item(&self, m: &SlackMessage, observed: chrono::DateTime<Utc>) -> NormalizedItem {
        let is_reply = m.thread_ts.is_some();
        let mut content = serde_json::json!({
            "kind": "slack_message",
            "channel": m.channel,
            "channel_name": m.channel_name,
            "ts": m.ts,
            "thread_ts": m.thread_ts,
            "is_thread_reply": is_reply,
            "user": m.user,
            "bot_id": m.bot_id,
            "text": m.text,
            "edited": m.edited,
            "subtype": m.subtype,
            "content_hash": m.content_hash,
        });
        // Added only for DMs, so channel messages keep their recorded shape.
        if let Some(kind) = &m.conversation_kind {
            content["conversation_kind"] = Value::String(kind.clone());
        }
        // Who wrote it, by name, when the directory says (additive: not part
        // of the message's identity).
        if let Some(name) = m.user.as_deref().and_then(|u| self.person_name(u)) {
            content["user_name"] = Value::String(name);
        }
        NormalizedItem {
            identity: self.identity(&m.channel, &m.ts),
            native_version: m.native_version.clone(),
            content_hash: NormalizedItem::content_hash_of(&content),
            event_time: None, // Slack ts is not RFC3339; effective time stays unknown
            observed_time: observed,
            deleted: false,
            title: Some(format!(
                "#{} {}",
                m.channel_name.as_deref().unwrap_or(&m.channel),
                m.text.chars().take(80).collect::<String>()
            )),
            acl: AclSnapshot {
                // Channel membership ACLs are observed; per-message ACLs do not
                // exist in Slack, and channel history visibility is what the
                // app could see — recorded as an incomplete snapshot.
                visibility: AclVisibility::Restricted,
                allowed: vec![],
                incomplete: true,
            },
            gaps: m.gaps.clone(),
            evidence_url: None,
            content,
        }
    }

    /// Observe one channel fully: history + every thread's replies.
    pub async fn observe_channel(
        &self,
        channel_id: &str,
        channel_name: Option<&str>,
        oldest: Option<&str>,
    ) -> Result<(Vec<NormalizedItem>, Vec<Gap>), ConnectorError> {
        let got = self
            .observe_range(channel_id, channel_name, None, oldest, None)
            .await?;
        Ok((got.items, got.gaps))
    }

    /// One chunk of a conversation between `oldest` and `latest`, with the
    /// replies of every message in it that has replies, recording what kind
    /// of conversation it is (`im`, `mpim`) when it is not a channel.
    pub async fn observe_range(
        &self,
        channel_id: &str,
        channel_name: Option<&str>,
        kind: Option<&str>,
        oldest: Option<&str>,
        latest: Option<&str>,
    ) -> Result<ObservedRange, ConnectorError> {
        self.load_people().await;
        let observed = Utc::now();
        let chunk = self
            .history_range(
                channel_id,
                channel_name,
                oldest,
                latest,
                self.config.max_messages_per_channel,
            )
            .await?;
        let mut gaps = chunk.gaps;
        let mut messages = chunk.messages;
        for m in &mut messages {
            m.conversation_kind = kind.map(String::from);
        }
        let mut items = Vec::new();
        for m in &messages {
            items.push(self.message_to_item(m, observed));
        }
        // Thread reconciliation: every top-level message that HAS replies
        // gets its full thread re-read, and so does the thread of a reply
        // that surfaced in history under an older parent (the old-thread
        // guarantee: all replies, not just the newest). Asking for the
        // replies of every message cost one request per message.
        let mut threads: Vec<&str> = messages
            .iter()
            .filter(|m| m.thread_ts.is_none() && m.has_replies)
            .map(|m| m.ts.as_str())
            .collect();
        for m in &messages {
            if let Some(parent) = m.thread_ts.as_deref() {
                if !threads.contains(&parent) {
                    threads.push(parent);
                }
            }
        }
        let mut seen: std::collections::BTreeSet<String> =
            messages.iter().map(|m| m.ts.clone()).collect();
        for parent in threads {
            let (replies, thread_gaps) = self
                .thread_replies(
                    channel_id,
                    channel_name,
                    parent,
                    self.config.max_messages_per_channel,
                )
                .await?;
            gaps.extend(thread_gaps);
            let parent_in_chunk = messages.iter().any(|m| m.ts == parent);
            for mut r in replies {
                if (r.ts == parent && parent_in_chunk) || !seen.insert(r.ts.clone()) {
                    continue;
                }
                r.conversation_kind = kind.map(String::from);
                items.push(self.message_to_item(&r, observed));
            }
        }
        Ok(ObservedRange {
            items,
            gaps,
            continue_before: chunk.continue_before,
        })
    }

    /// `observe_channel`, recording what kind of conversation it is (`im`,
    /// `mpim`) on every message when it is not a channel.
    pub async fn observe_conversation(
        &self,
        channel_id: &str,
        channel_name: Option<&str>,
        kind: Option<&str>,
        oldest: Option<&str>,
    ) -> Result<(Vec<NormalizedItem>, Vec<Gap>), ConnectorError> {
        let got = self
            .observe_range(channel_id, channel_name, kind, oldest, None)
            .await?;
        Ok((got.items, got.gaps))
    }

    /// What one conversation contributes to a run: its new messages since
    /// `watermark[channel]`, then the next chunk of any older history still
    /// being read (`watermark["<channel>#before"]`, bounded below by
    /// `#floor`). Updates `next` (the cursor being built) in place.
    async fn read_conversation(
        &self,
        channel_id: &str,
        channel_name: Option<&str>,
        kind: Option<&str>,
        previous: &BTreeMap<String, String>,
        next: &mut BTreeMap<String, String>,
    ) -> Result<(Vec<NormalizedItem>, Vec<Gap>), ConnectorError> {
        let before_key = format!("{channel_id}#before");
        let floor_key = format!("{channel_id}#floor");
        let mut items = Vec::new();
        let mut gaps = Vec::new();

        // 1. Older history still being read, one chunk per run.
        if let Some(before) = previous.get(&before_key) {
            let floor = previous.get(&floor_key).cloned();
            let got = self
                .observe_range(
                    channel_id,
                    channel_name,
                    kind,
                    floor.as_deref(),
                    Some(before),
                )
                .await?;
            items.extend(got.items);
            gaps.extend(
                got.gaps
                    .into_iter()
                    .filter(|g| !matches!(g, Gap::Deferred { .. })),
            );
            match got.continue_before {
                Some(b) => {
                    next.insert(before_key.clone(), b);
                }
                None => {
                    next.remove(&before_key);
                    next.remove(&floor_key);
                }
            }
        }

        // 2. What is new since the newest message read so far.
        let since = previous.get(channel_id).cloned();
        let got = self
            .observe_range(channel_id, channel_name, kind, since.as_deref(), None)
            .await?;
        for item in &got.items {
            if let Some(ts) = item.content["ts"].as_str() {
                let entry = next.entry(channel_id.to_string()).or_default();
                if ts > entry.as_str() {
                    *entry = ts.to_string();
                }
            }
        }
        items.extend(got.items);
        gaps.extend(
            got.gaps
                .into_iter()
                .filter(|g| !matches!(g, Gap::Deferred { .. })),
        );
        if let Some(b) = got.continue_before {
            // More new messages than one chunk: the unread middle joins the
            // range still being read (re-reading its overlap is idempotent).
            next.insert(before_key.clone(), b);
            match (previous.get(&floor_key), since) {
                (Some(floor), _) if previous.contains_key(&before_key) => {
                    next.insert(floor_key.clone(), floor.clone());
                }
                (_, Some(since)) => {
                    next.insert(floor_key.clone(), since);
                }
                (_, None) => {
                    next.remove(&floor_key);
                }
            }
        }
        if next.contains_key(&before_key) {
            gaps.push(Gap::Deferred {
                scope: format!("history:{channel_id}"),
                reason: format!(
                    "older messages remain; read {} per conversation per run, the next run continues",
                    self.config.max_messages_per_channel
                ),
            });
        }
        Ok((items, gaps))
    }
}

impl<T: HttpTransport> SlackConnector<T> {
    /// The conversations this run reads, with their names and kinds:
    /// the configured channels (looked up one by one, checked against the
    /// team and membership), or — with none configured — every conversation
    /// the token's user or bot is in.
    async fn targets(
        &self,
        previous: &BTreeMap<String, String>,
        next: &mut BTreeMap<String, String>,
        gaps: &mut Vec<Gap>,
    ) -> Result<Vec<(String, String, Option<&'static str>)>, ConnectorError> {
        if self.config.channels.is_empty() {
            let (channels, list_gaps) = self.member_conversations().await?;
            gaps.extend(list_gaps);
            if self.config.user_token {
                let users = self.users_list().await.unwrap_or_default();
                let all = self.user_targets(&channels);
                return Ok(self
                    .this_runs_share(all, previous, next, gaps)
                    .into_iter()
                    .map(|c| {
                        let kind = match c.kind.as_str() {
                            "im" => Some("im"),
                            "mpim" => Some("mpim"),
                            _ => None,
                        };
                        (c.id.clone(), Self::conversation_label(&c, &users), kind)
                    })
                    .collect());
            }
            let mut out = Vec::new();
            for c in channels
                .into_iter()
                .filter(|c| c.is_member && c.kind != "im" && c.kind != "mpim")
            {
                if !self.same_team(&c, gaps) {
                    continue;
                }
                out.push((c.id, c.name, None));
            }
            return Ok(out);
        }
        let mut out = Vec::new();
        for channel_id in &self.config.channels {
            let (channel, info_gaps) = self.channel_info(channel_id).await?;
            gaps.extend(info_gaps);
            let Some(c) = channel else { continue };
            if !self.same_team(&c, gaps) {
                continue;
            }
            // A configured DM is read only by a person's token with
            // include_dms, whichever token reads the rest.
            if (c.kind == "im" || c.kind == "mpim") && !self.config.include_dms {
                gaps.push(Gap::Truncated {
                    scope: format!("dm:{channel_id}"),
                    reason: format!(
                        "{channel_id} is a direct message; only a source reading as you with include_dms reads it"
                    ),
                });
                continue;
            }
            if !c.is_member && !self.config.user_token {
                gaps.push(Gap::Truncated {
                    scope: format!("membership:{channel_id}"),
                    reason: format!(
                        "app is not a member of {} (private: {}); history not observable — invite the app to the channel",
                        channel_id, c.is_private
                    ),
                });
                continue;
            }
            out.push((channel_id.clone(), c.name.clone(), None));
        }
        Ok(out)
    }

    /// Team boundary (internal-to-distributed app assumption): a channel
    /// observed under a different context_team_id than the configured
    /// workspace is never attributed to it.
    fn same_team(&self, c: &SlackChannel, gaps: &mut Vec<Gap>) -> bool {
        if let (Some(expected), Some(observed_team)) = (&self.config.team_id, &c.team) {
            if observed_team != expected {
                gaps.push(Gap::Truncated {
                    scope: format!("team:{}", c.id),
                    reason: format!(
                        "channel observed under team {observed_team}, not configured team {expected}; skipped"
                    ),
                });
                return false;
            }
        }
        true
    }

    /// Read every target against `previous`, building the next cursor.
    async fn read_all(
        &self,
        previous: &BTreeMap<String, String>,
    ) -> Result<(Vec<NormalizedItem>, Vec<Gap>, BTreeMap<String, String>), ConnectorError> {
        let mut items = Vec::new();
        let mut gaps = Vec::new();
        let mut next = previous.clone();
        for (id, name, kind) in self.targets(previous, &mut next, &mut gaps).await? {
            let name = (!name.is_empty()).then_some(name);
            match self
                .read_conversation(&id, name.as_deref(), kind, previous, &mut next)
                .await
            {
                Ok((mut got, mut conv_gaps)) => {
                    items.append(&mut got);
                    gaps.append(&mut conv_gaps);
                }
                // With a person's token some conversation is always
                // unreadable (a scope not granted, archived meanwhile); that
                // must not stop the rest. A bot's configured channel failing
                // is still the run's failure (retried).
                Err(e) if self.config.user_token => gaps.push(Gap::Truncated {
                    scope: format!("conversation:{id}"),
                    reason: format!("not readable with this token: {e}"),
                }),
                Err(e) => return Err(e),
            }
        }
        Ok((items, gaps, next))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlackChannel {
    pub id: String,
    pub name: String,
    pub is_private: bool,
    pub is_member: bool,
    pub team: Option<String>,
    /// `channel` | `private` | `im` | `mpim`
    pub kind: String,
    /// The other person in a DM.
    pub dm_user: Option<String>,
}

#[async_trait]
impl<T: HttpTransport + 'static> SourceConnector for SlackConnector<T> {
    fn capabilities(&self) -> &CapabilityManifest {
        &self.capabilities
    }

    async fn discover(&self) -> Result<Vec<DiscoveredSource>, ConnectorError> {
        let (channels, _gaps) = self.list_channels().await?;
        let team = self.config.team_id.clone();
        Ok(channels
            .into_iter()
            .filter(|c| c.is_member)
            .map(|c| DiscoveredSource {
                provider: PROVIDER.into(),
                account: format!(
                    "slack:{}",
                    c.team
                        .clone()
                        .or_else(|| team.clone())
                        .unwrap_or_else(|| "workspace".into())
                ),
                name: format!("#{}", c.name),
                enumeration_uncertain: false,
            })
            .collect())
    }

    async fn bootstrap(&self) -> Result<(Vec<NormalizedItem>, Vec<Gap>), ConnectorError> {
        let (items, gaps, next) = self.read_all(&BTreeMap::new()).await?;
        if let Ok(mut pending) = self.pending_cursor.lock() {
            *pending = Some(next);
        }
        Ok((items, gaps))
    }

    /// The native `{channel: newest_ts, "<channel>#before": ts, …}` cursor.
    /// After a bootstrap in this process it is exactly what that run built
    /// (including where older history continues); otherwise it is derived
    /// from the observations.
    fn bootstrap_cursor(&self, items: &[NormalizedItem]) -> Option<ChangeCursor> {
        let pending = self.pending_cursor.lock().ok().and_then(|p| p.clone());
        let watermark = match pending {
            Some(map) => map,
            None => {
                let mut watermark: BTreeMap<String, String> = BTreeMap::new();
                for item in items {
                    let (Some(channel), Some(ts)) = (
                        item.content.get("channel").and_then(|v| v.as_str()),
                        item.content.get("ts").and_then(|v| v.as_str()),
                    ) else {
                        continue;
                    };
                    let entry = watermark.entry(channel.to_string()).or_default();
                    if ts > entry.as_str() {
                        *entry = ts.to_string();
                    }
                }
                watermark
            }
        };
        if watermark.is_empty() {
            return None;
        }
        ChangeCursor::from_opaque(&serde_json::to_string(&watermark).ok()?).ok()
    }

    async fn changes(&self, cursor: Option<&ChangeCursor>) -> Result<ChangePage, ConnectorError> {
        let Some(cursor) = cursor else {
            return Ok(ChangePage {
                items: vec![],
                cursor: None,
                gaps: vec![Gap::CursorUnavailable {
                    scope: "slack:changes".into(),
                    reason: "no change cursor recorded; run bootstrap before incremental import"
                        .into(),
                }],
                complete: false,
            });
        };
        let previous: BTreeMap<String, String> =
            serde_json::from_str(cursor.as_opaque()).map_err(|_| ConnectorError::InvalidCursor)?;
        let (items, gaps, next) = self.read_all(&previous).await?;
        let complete = !gaps.iter().any(|g| matches!(g, Gap::Deferred { .. }));
        Ok(ChangePage {
            items,
            cursor: ChangeCursor::from_opaque(&serde_json::to_string(&next).unwrap_or_default())
                .ok(),
            gaps,
            complete,
        })
    }

    /// Reconcile stored stamps against the current full observation.
    /// Polling has no deletion tombstones: a stamp missing from a COMPLETE
    /// current view is still only an explicit gap (history retained).
    async fn reconcile(
        &self,
        known: &[ProviderItemStamp],
    ) -> Result<ReconcileReport, ConnectorError> {
        let mut report = ReconcileReport::default();
        let (current_items, mut gaps) = self.bootstrap().await?;
        report.gaps.append(&mut gaps);
        let current_by_key: BTreeMap<String, &NormalizedItem> = current_items
            .iter()
            .map(|i| {
                (
                    format!("{}:{}", i.identity.native_id, i.identity.account),
                    i,
                )
            })
            .collect();
        for stamp in known {
            if stamp.identity.provider != PROVIDER {
                continue;
            }
            let key = format!("{}:{}", stamp.identity.native_id, stamp.identity.account);
            match current_by_key.get(&key) {
                Some(item) => {
                    if item.native_version != stamp.native_version {
                        report.items_upserted.push((*item).clone());
                    }
                }
                None => {
                    // NEVER a deletion: polling cannot distinguish deletion
                    // from retention expiry or membership loss.
                    let channel_ts = stamp.identity.native_id.split(':').next().unwrap_or("");
                    let channel = stamp
                        .identity
                        .native_id
                        .strip_suffix(&format!(":{channel_ts}"))
                        .unwrap_or(&stamp.identity.native_id);
                    let ts = stamp.identity.native_id.rsplit(':').next().unwrap_or("");
                    report.gaps.push(Gap::ListingIncomplete {
                        scope: format!("history:{channel}"),
                        reason: format!(
                            "previously observed message {channel}:{ts} no longer present at source; prior revisions retained"
                        ),
                    });
                }
            }
        }
        Ok(report)
    }
}
