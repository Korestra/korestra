// SPDX-License-Identifier: Apache-2.0
//! Google Drive (v3) and Google Chat (v1), read-only.
//!
//! A client reads with an OAuth access token (a person's sign-in) or a
//! service account's JSON key, signed into an access token with the JWT
//! bearer grant (RS256), optionally acting as a Workspace user
//! (domain-wide delegation). Only GET is issued to Drive and Chat; the one
//! POST is to Google's token endpoint. Credentials never appear in an error
//! or a `Debug` rendering. This crate reads no environment: the caller
//! passes the addresses (tests point them at a stand-in).

use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::Mutex;

pub const DRIVE_API: &str = "https://www.googleapis.com/drive/v3";
pub const CHAT_API: &str = "https://chat.googleapis.com/v1";
pub const TOKEN_URL: &str = "https://oauth2.googleapis.com/token";

pub const DRIVE_READONLY: &str = "https://www.googleapis.com/auth/drive.readonly";
pub const CHAT_SPACES_READONLY: &str = "https://www.googleapis.com/auth/chat.spaces.readonly";
pub const CHAT_MESSAGES_READONLY: &str = "https://www.googleapis.com/auth/chat.messages.readonly";

/// Google Workspace types (`mimeType`).
pub const FOLDER: &str = "application/vnd.google-apps.folder";
pub const DOCUMENT: &str = "application/vnd.google-apps.document";
pub const SPREADSHEET: &str = "application/vnd.google-apps.spreadsheet";
pub const PRESENTATION: &str = "application/vnd.google-apps.presentation";
pub const DRAWING: &str = "application/vnd.google-apps.drawing";
pub const SHORTCUT: &str = "application/vnd.google-apps.shortcut";

/// What Korestra reads of a file, at most.
pub const MAX_DOWNLOAD: usize = 20 * 1024 * 1024;

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum GoogleError {
    #[error("not found (or not visible to this login)")]
    NotFound,
    #[error("Google refused: {0}")]
    Denied(String),
    #[error("Google rate limited the read")]
    RateLimited,
    #[error("Google could not be reached: {0}")]
    Transport(String),
    #[error("Google answered {status}: {said}")]
    Unexpected { status: u16, said: String },
    #[error("the service account key cannot be used: {0}")]
    Key(String),
    #[error("{0}")]
    Unsupported(String),
}

/// A service account's JSON key (the fields Korestra uses).
#[derive(Clone, Deserialize)]
pub struct ServiceAccountKey {
    pub client_email: String,
    pub private_key: String,
    #[serde(default)]
    pub token_uri: Option<String>,
}

impl std::fmt::Debug for ServiceAccountKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "ServiceAccountKey({})", self.client_email)
    }
}

impl ServiceAccountKey {
    pub fn parse(json: &str) -> Result<Self, GoogleError> {
        let key: ServiceAccountKey = serde_json::from_str(json)
            .map_err(|_| GoogleError::Key("not a service account JSON key".into()))?;
        if !key.private_key.contains("PRIVATE KEY") {
            return Err(GoogleError::Key("the key has no private key".into()));
        }
        Ok(key)
    }
}

enum Auth {
    Token(String),
    ServiceAccount {
        key: ServiceAccountKey,
        subject: Option<String>,
        scopes: Vec<String>,
        token_url: String,
    },
}

/// Where the client sends its reads.
#[derive(Debug, Clone)]
pub struct Endpoints {
    pub drive: String,
    pub chat: String,
    pub token: String,
}

impl Default for Endpoints {
    fn default() -> Self {
        Self {
            drive: DRIVE_API.into(),
            chat: CHAT_API.into(),
            token: TOKEN_URL.into(),
        }
    }
}

impl Endpoints {
    /// A stand-in serving both APIs and the token endpoint under one base
    /// (`<base>/drive/v3`, `<base>/chat/v1`, `<base>/token`).
    pub fn at(base: &str) -> Self {
        let b = base.trim_end_matches('/');
        Self {
            drive: format!("{b}/drive/v3"),
            chat: format!("{b}/chat/v1"),
            token: format!("{b}/token"),
        }
    }
}

pub struct GoogleClient {
    http: reqwest::Client,
    auth: Auth,
    endpoints: Endpoints,
    minted: Mutex<Option<(String, Instant)>>,
    /// `fileId/resourceKey` of files shared by an older link, sent with
    /// every request (Drive's `X-Goog-Drive-Resource-Keys`).
    resource_keys: Vec<String>,
}

impl std::fmt::Debug for GoogleClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let how = match &self.auth {
            Auth::Token(_) => "sign-in".to_string(),
            Auth::ServiceAccount { key, subject, .. } => format!(
                "service account {}{}",
                key.client_email,
                subject
                    .as_ref()
                    .map(|s| format!(" as {s}"))
                    .unwrap_or_default()
            ),
        };
        write!(f, "GoogleClient({how})")
    }
}

fn http() -> Result<reqwest::Client, GoogleError> {
    reqwest::Client::builder()
        .user_agent("korestra (korestra)")
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(60))
        .build()
        .map_err(|e| GoogleError::Transport(e.to_string()))
}

/// Allowed production token endpoints for Google service-account JWT exchange.
pub fn is_allowed_google_token_uri(uri: &str) -> bool {
    matches!(
        uri.trim(),
        "https://oauth2.googleapis.com/token" | "https://accounts.google.com/o/oauth2/token"
    )
}

#[derive(Serialize)]
struct Claims<'a> {
    iss: &'a str,
    scope: String,
    aud: &'a str,
    iat: i64,
    exp: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    sub: Option<&'a str>,
}

impl GoogleClient {
    /// Read with a signed-in person's access token.
    pub fn with_token(token: impl Into<String>, endpoints: Endpoints) -> Result<Self, GoogleError> {
        Ok(Self {
            http: http()?,
            auth: Auth::Token(token.into()),
            endpoints,
            minted: Mutex::new(None),
            resource_keys: Vec::new(),
        })
    }

    /// Read as a service account (acting as `subject` when given).
    pub fn with_service_account(
        key: ServiceAccountKey,
        subject: Option<String>,
        scopes: &[&str],
        endpoints: Endpoints,
    ) -> Result<Self, GoogleError> {
        let token_url = if endpoints.token == TOKEN_URL {
            match key
                .token_uri
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                Some(u) if is_allowed_google_token_uri(u) => u.to_string(),
                Some(_) => {
                    return Err(GoogleError::Key(
                        "service account token_uri must be https://oauth2.googleapis.com/token"
                            .into(),
                    ))
                }
                None => TOKEN_URL.into(),
            }
        } else {
            endpoints.token.clone()
        };
        Ok(Self {
            http: http()?,
            auth: Auth::ServiceAccount {
                key,
                subject: subject.filter(|s| !s.trim().is_empty()),
                scopes: scopes.iter().map(|s| s.to_string()).collect(),
                token_url,
            },
            endpoints,
            minted: Mutex::new(None),
            resource_keys: Vec::new(),
        })
    }

    /// The access token to send: the sign-in's, or one minted from the
    /// service account (kept until a minute before it expires).
    async fn token(&self) -> Result<String, GoogleError> {
        let (key, subject, scopes, token_url) = match &self.auth {
            Auth::Token(t) => return Ok(t.clone()),
            Auth::ServiceAccount {
                key,
                subject,
                scopes,
                token_url,
            } => (key, subject, scopes, token_url),
        };
        let mut minted = self.minted.lock().await;
        if let Some((t, until)) = minted.as_ref() {
            if Instant::now() < *until {
                return Ok(t.clone());
            }
        }
        let now = chrono::Utc::now().timestamp();
        let claims = Claims {
            iss: &key.client_email,
            scope: scopes.join(" "),
            aud: token_url,
            iat: now,
            exp: now + 3600,
            sub: subject.as_deref(),
        };
        let signing = jsonwebtoken::EncodingKey::from_rsa_pem(key.private_key.as_bytes())
            .map_err(|e| GoogleError::Key(e.to_string()))?;
        let assertion = jsonwebtoken::encode(
            &jsonwebtoken::Header::new(jsonwebtoken::Algorithm::RS256),
            &claims,
            &signing,
        )
        .map_err(|e| GoogleError::Key(e.to_string()))?;
        let answer: Value = self
            .http
            .post(token_url)
            .form(&[
                ("grant_type", "urn:ietf:params:oauth:grant-type:jwt-bearer"),
                ("assertion", assertion.as_str()),
            ])
            .send()
            .await
            .map_err(|e| GoogleError::Transport(e.without_url().to_string()))?
            .json()
            .await
            .map_err(|e| GoogleError::Transport(e.to_string()))?;
        let Some(token) = answer["access_token"].as_str() else {
            return Err(GoogleError::Denied(
                answer["error_description"]
                    .as_str()
                    .or(answer["error"].as_str())
                    .unwrap_or("no token was issued for the service account")
                    .to_string(),
            ));
        };
        let lasts = answer["expires_in"].as_u64().unwrap_or(3600).max(120);
        *minted = Some((
            token.to_string(),
            Instant::now() + Duration::from_secs(lasts - 60),
        ));
        Ok(token.to_string())
    }

    /// Read a file shared by a link that carries a resource key
    /// (`…?resourcekey=…`): Drive needs it to find the file.
    pub fn with_resource_key(mut self, file: &str, key: &str) -> Self {
        self.resource_keys.push(format!("{file}/{key}"));
        self
    }

    async fn send(&self, url: &str) -> Result<reqwest::Response, GoogleError> {
        let token = self.token().await?;
        let mut req = self.http.get(url).bearer_auth(token);
        if !self.resource_keys.is_empty() {
            req = req.header("X-Goog-Drive-Resource-Keys", self.resource_keys.join(","));
        }
        let resp = req
            .send()
            .await
            .map_err(|e| GoogleError::Transport(e.without_url().to_string()))?;
        let status = resp.status().as_u16();
        if (200..300).contains(&status) {
            return Ok(resp);
        }
        let body: Value = resp.json().await.unwrap_or(Value::Null);
        let said = body["error"]["message"]
            .as_str()
            .or(body["error_description"].as_str())
            .or(body["error"].as_str())
            .unwrap_or("")
            .to_string();
        Err(match status {
            404 => GoogleError::NotFound,
            401 | 403 => GoogleError::Denied(if said.is_empty() {
                format!("HTTP {status}")
            } else {
                said
            }),
            429 => GoogleError::RateLimited,
            _ => GoogleError::Unexpected { status, said },
        })
    }

    async fn get_json(&self, url: &str) -> Result<Value, GoogleError> {
        self.send(url)
            .await?
            .json()
            .await
            .map_err(|e| GoogleError::Transport(e.to_string()))
    }

    async fn get_bytes(&self, url: &str) -> Result<(String, Vec<u8>), GoogleError> {
        let resp = self.send(url).await?;
        let kind = resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("application/octet-stream")
            .to_string();
        let mut out = Vec::new();
        let mut resp = resp;
        while let Some(chunk) = resp
            .chunk()
            .await
            .map_err(|e| GoogleError::Transport(e.to_string()))?
        {
            if out.len() + chunk.len() > MAX_DOWNLOAD {
                return Err(GoogleError::Unsupported(format!(
                    "the file is larger than {} MiB",
                    MAX_DOWNLOAD / 1024 / 1024
                )));
            }
            out.extend_from_slice(&chunk);
        }
        Ok((kind, out))
    }

    // -----------------------------------------------------------------------
    // Drive
    // -----------------------------------------------------------------------

    /// Who the login is on Drive (`about.user`).
    pub async fn drive_about(&self) -> Result<String, GoogleError> {
        let me = self
            .get_json(&format!(
                "{}/about?fields=user(displayName,emailAddress)",
                self.endpoints.drive
            ))
            .await?;
        Ok(me["user"]["emailAddress"]
            .as_str()
            .or(me["user"]["displayName"].as_str())
            .unwrap_or("this account")
            .to_string())
    }

    fn files_url(&self, q: &str, order: bool, page_size: usize, page: Option<&str>) -> String {
        let mut url = format!(
            "{}/files?q={}&pageSize={page_size}&supportsAllDrives=true&includeItemsFromAllDrives=true&corpora=allDrives&fields={}",
            self.endpoints.drive,
            encode(q),
            encode(&format!("nextPageToken,files({FILE_FIELDS})"))
        );
        if order {
            url.push_str("&orderBy=modifiedTime%20desc");
        }
        if let Some(p) = page.filter(|p| !p.is_empty()) {
            url.push_str(&format!("&pageToken={}", encode(p)));
        }
        url
    }

    /// Files whose name or text holds `query` (any file when empty),
    /// changed after `since` (RFC 3339), newest first when no words are
    /// searched (Drive ranks full-text hits itself). Never trashed files.
    pub async fn drive_search(
        &self,
        query: &str,
        since: Option<&str>,
        page_size: usize,
        page: Option<&str>,
    ) -> Result<(Vec<DriveFile>, Option<String>), GoogleError> {
        let mut terms = vec!["trashed = false".to_string()];
        let words = query.trim();
        if !words.is_empty() {
            let w = quote(words);
            terms.push(format!("(name contains {w} or fullText contains {w})"));
        }
        if let Some(s) = since.filter(|s| !s.trim().is_empty()) {
            terms.push(format!("modifiedTime > {}", quote(s.trim())));
        }
        let body = self
            .get_json(&self.files_url(&terms.join(" and "), words.is_empty(), page_size, page))
            .await?;
        Ok(files_of(&body))
    }

    /// What is directly in a folder (or a shared drive's root), folders
    /// first then newest.
    pub async fn drive_children(
        &self,
        folder: &str,
        page_size: usize,
        page: Option<&str>,
    ) -> Result<(Vec<DriveFile>, Option<String>), GoogleError> {
        let q = format!("{} in parents and trashed = false", quote(folder));
        let mut url = self.files_url(&q, false, page_size, page);
        url.push_str("&orderBy=folder%2CmodifiedTime%20desc");
        let body = self.get_json(&url).await?;
        Ok(files_of(&body))
    }

    /// One file's metadata.
    pub async fn drive_file(&self, id: &str) -> Result<DriveFile, GoogleError> {
        let body = self
            .get_json(&format!(
                "{}/files/{}?supportsAllDrives=true&fields={}",
                self.endpoints.drive,
                encode(id),
                encode(FILE_FIELDS)
            ))
            .await?;
        Ok(DriveFile::from_json(&body))
    }

    /// A file's content as bytes Korestra can read, and its type: Google Docs as
    /// Markdown, Sheets as xlsx (every sheet), Slides as text; any other file
    /// as stored. A shortcut is followed once.
    pub async fn drive_content(&self, file: &DriveFile) -> Result<(String, Vec<u8>), GoogleError> {
        self.drive_content_inner(file, 0).await
    }

    async fn drive_content_inner(
        &self,
        file: &DriveFile,
        shortcut_depth: u8,
    ) -> Result<(String, Vec<u8>), GoogleError> {
        let export = |mime: &str| {
            format!(
                "{}/files/{}/export?mimeType={}",
                self.endpoints.drive,
                encode(&file.id),
                encode(mime)
            )
        };
        match file.mime_type.as_str() {
            DOCUMENT => self.get_bytes(&export("text/markdown")).await,
            SPREADSHEET => {
                self.get_bytes(&export(
                    "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
                ))
                .await
            }
            PRESENTATION => self.get_bytes(&export("text/plain")).await,
            DRAWING => self.get_bytes(&export("image/png")).await,
            FOLDER => Err(GoogleError::Unsupported(
                "a folder has no content: list it instead".into(),
            )),
            SHORTCUT => {
                if shortcut_depth >= 1 {
                    return Err(GoogleError::Unsupported(
                        "a shortcut pointing to another shortcut is not followed".into(),
                    ));
                }
                match &file.shortcut_target {
                    Some(target) => {
                        let target = Box::pin(self.drive_file(target)).await?;
                        Box::pin(self.drive_content_inner(&target, shortcut_depth + 1)).await
                    }
                    None => Err(GoogleError::Unsupported("a shortcut to nothing".into())),
                }
            }
            m if m.starts_with("application/vnd.google-apps.") => {
                Err(GoogleError::Unsupported(format!(
                    "Drive offers no text of a {}",
                    m.trim_start_matches("application/vnd.google-apps.")
                )))
            }
            _ => {
                if file.size.is_some_and(|s| s as usize > MAX_DOWNLOAD) {
                    return Err(GoogleError::Unsupported(format!(
                        "the file is larger than {} MiB",
                        MAX_DOWNLOAD / 1024 / 1024
                    )));
                }
                self.get_bytes(&format!(
                    "{}/files/{}?alt=media&supportsAllDrives=true",
                    self.endpoints.drive,
                    encode(&file.id)
                ))
                .await
            }
        }
    }

    /// A file's comments with their replies and the passages they are on
    /// (up to `limit`).
    pub async fn drive_comments(
        &self,
        id: &str,
        limit: usize,
    ) -> Result<Vec<DriveComment>, GoogleError> {
        const MAX_COMMENT_PAGES: usize = 50;
        let mut out = Vec::new();
        let mut page: Option<String> = None;
        let mut seen_pages = std::collections::HashSet::new();
        for _ in 0..MAX_COMMENT_PAGES {
            let mut url = format!(
                "{}/files/{}/comments?pageSize=100&includeDeleted=false&fields={}",
                self.endpoints.drive,
                encode(id),
                encode("nextPageToken,comments(id,author(displayName),content,createdTime,modifiedTime,resolved,quotedFileContent(value),replies(author(displayName),content,createdTime,action))")
            );
            if let Some(p) = &page {
                url.push_str(&format!("&pageToken={}", encode(p)));
            }
            let body = self.get_json(&url).await?;
            for c in body["comments"].as_array().into_iter().flatten() {
                out.push(DriveComment::from_json(c));
            }
            page = body["nextPageToken"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(String::from);
            let Some(ref next) = page else {
                break;
            };
            if out.len() >= limit || !seen_pages.insert(next.clone()) {
                break;
            }
        }
        out.truncate(limit);
        Ok(out)
    }

    /// A file's revisions: who changed it, when (up to `limit`, newest last).
    pub async fn drive_revisions(
        &self,
        id: &str,
        limit: usize,
    ) -> Result<Vec<DriveRevision>, GoogleError> {
        let body = self
            .get_json(&format!(
                "{}/files/{}/revisions?pageSize={}&fields={}",
                self.endpoints.drive,
                encode(id),
                limit.clamp(1, 1000),
                encode("revisions(id,modifiedTime,lastModifyingUser(displayName))")
            ))
            .await?;
        Ok(body["revisions"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|r| DriveRevision {
                id: s(r, "id"),
                modified_time: s(r, "modifiedTime"),
                by: r["lastModifyingUser"]["displayName"]
                    .as_str()
                    .map(String::from),
            })
            .collect())
    }

    /// Whether `id` is one of `roots` or somewhere under one, by walking its
    /// parents (at most `depth` levels).
    pub async fn drive_under(
        &self,
        id: &str,
        roots: &[String],
        depth: usize,
    ) -> Result<bool, GoogleError> {
        let mut level = vec![id.to_string()];
        let mut seen = std::collections::BTreeSet::new();
        for _ in 0..=depth {
            if level.iter().any(|i| roots.iter().any(|r| r == i)) {
                return Ok(true);
            }
            let mut next = Vec::new();
            for i in level {
                if !seen.insert(i.clone()) {
                    continue;
                }
                match self.drive_file(&i).await {
                    Ok(f) => {
                        if f.drive_id.as_ref().is_some_and(|d| roots.contains(d)) {
                            return Ok(true);
                        }
                        next.extend(f.parents);
                    }
                    Err(GoogleError::NotFound) => {}
                    Err(e) => return Err(e),
                }
            }
            if next.is_empty() {
                return Ok(false);
            }
            level = next;
        }
        Ok(false)
    }

    // -----------------------------------------------------------------------
    // Chat
    // -----------------------------------------------------------------------

    /// The spaces the login is in (one page).
    pub async fn chat_spaces(
        &self,
        page: Option<&str>,
    ) -> Result<(Vec<ChatSpace>, Option<String>), GoogleError> {
        let mut url = format!("{}/spaces?pageSize=200", self.endpoints.chat);
        if let Some(p) = page.filter(|p| !p.is_empty()) {
            url.push_str(&format!("&pageToken={}", encode(p)));
        }
        let body = self.get_json(&url).await?;
        Ok((
            body["spaces"]
                .as_array()
                .into_iter()
                .flatten()
                .map(ChatSpace::from_json)
                .collect(),
            body["nextPageToken"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(String::from),
        ))
    }

    /// An uploaded attachment's bytes and type, by its
    /// `attachmentDataRef.resourceName` (Chat's media download; at most
    /// [`MAX_DOWNLOAD`] bytes).
    pub async fn chat_media(&self, resource: &str) -> Result<(String, Vec<u8>), GoogleError> {
        let path = resource
            .split('/')
            .map(encode)
            .collect::<Vec<_>>()
            .join("/");
        self.get_bytes(&format!("{}/media/{path}?alt=media", self.endpoints.chat))
            .await
    }

    /// One space (`spaces/AAAA` or `AAAA`).
    pub async fn chat_space(&self, space: &str) -> Result<ChatSpace, GoogleError> {
        let body = self
            .get_json(&format!("{}/{}", self.endpoints.chat, space_name(space)))
            .await?;
        Ok(ChatSpace::from_json(&body))
    }

    /// One page of a space's messages: newest first (or oldest first for a
    /// thread), optionally only after/before a time and in one thread.
    pub async fn chat_messages(
        &self,
        space: &str,
        query: &ChatQuery,
    ) -> Result<(Vec<ChatMessage>, Option<String>), GoogleError> {
        let mut filter = Vec::new();
        let esc = |v: &str| v.replace('\\', "\\\\").replace('"', "\\\"");
        if let Some(t) = query.after.as_deref().filter(|t| !t.is_empty()) {
            filter.push(format!("createTime > \"{}\"", esc(t)));
        }
        if let Some(t) = query.before.as_deref().filter(|t| !t.is_empty()) {
            filter.push(format!("createTime < \"{}\"", esc(t)));
        }
        if let Some(thread) = query.thread.as_deref().filter(|t| !t.is_empty()) {
            let safe_thread: String = thread_name(&space_name(space), thread)
                .chars()
                .filter(|c| !c.is_whitespace() && *c != '"' && *c != '\\' && !c.is_control())
                .collect();
            filter.push(format!("thread.name = {safe_thread}"));
        }
        let mut url = format!(
            "{}/{}/messages?pageSize={}&orderBy={}",
            self.endpoints.chat,
            space_name(space),
            query.page_size.clamp(1, 1000),
            encode(if query.oldest_first {
                "createTime asc"
            } else {
                "createTime desc"
            })
        );
        if !filter.is_empty() {
            url.push_str(&format!("&filter={}", encode(&filter.join(" AND "))));
        }
        if let Some(p) = query.page.as_deref().filter(|p| !p.is_empty()) {
            url.push_str(&format!("&pageToken={}", encode(p)));
        }
        let body = self.get_json(&url).await?;
        Ok((
            body["messages"]
                .as_array()
                .into_iter()
                .flatten()
                .map(ChatMessage::from_json)
                .collect(),
            body["nextPageToken"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(String::from),
        ))
    }
}

/// What a page of Chat messages is asked for.
#[derive(Debug, Clone, Default)]
pub struct ChatQuery {
    pub page_size: usize,
    pub page: Option<String>,
    /// RFC 3339.
    pub after: Option<String>,
    pub before: Option<String>,
    /// A thread id or `spaces/X/threads/Y`.
    pub thread: Option<String>,
    pub oldest_first: bool,
}

/// `spaces/AAAA` from `AAAA` or `spaces/AAAA`.
pub fn space_name(space: &str) -> String {
    let s = space.trim().trim_matches('/');
    if s.starts_with("spaces/") {
        s.split('/').take(2).collect::<Vec<_>>().join("/")
    } else {
        format!("spaces/{s}")
    }
}

/// `spaces/AAAA/threads/BBBB` from a thread id or its full name.
pub fn thread_name(space: &str, thread: &str) -> String {
    let t = thread.trim().trim_matches('/');
    if t.starts_with("spaces/") {
        t.to_string()
    } else {
        format!("{}/threads/{t}", space_name(space))
    }
}

const FILE_FIELDS: &str = "id,name,mimeType,modifiedTime,createdTime,webViewLink,parents,owners(displayName),lastModifyingUser(displayName),size,driveId,description,shortcutDetails(targetId)";

fn encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// A Drive query string literal: single quotes, `\` and `'` escaped.
pub fn quote(s: &str) -> String {
    format!("'{}'", s.replace('\\', "\\\\").replace('\'', "\\'"))
}

fn s(v: &Value, k: &str) -> String {
    v[k].as_str().unwrap_or("").to_string()
}

fn files_of(body: &Value) -> (Vec<DriveFile>, Option<String>) {
    (
        body["files"]
            .as_array()
            .into_iter()
            .flatten()
            .map(DriveFile::from_json)
            .collect(),
        body["nextPageToken"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(String::from),
    )
}

/// A Drive file or folder.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct DriveFile {
    pub id: String,
    pub name: String,
    pub mime_type: String,
    pub modified_time: String,
    pub created_time: String,
    pub web_view_link: String,
    pub parents: Vec<String>,
    pub owners: Vec<String>,
    pub last_modified_by: Option<String>,
    pub size: Option<u64>,
    pub drive_id: Option<String>,
    pub description: String,
    pub shortcut_target: Option<String>,
}

impl DriveFile {
    pub fn from_json(v: &Value) -> Self {
        Self {
            id: s(v, "id"),
            name: s(v, "name"),
            mime_type: s(v, "mimeType"),
            modified_time: s(v, "modifiedTime"),
            created_time: s(v, "createdTime"),
            web_view_link: s(v, "webViewLink"),
            parents: v["parents"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|p| p.as_str().map(String::from))
                .collect(),
            owners: v["owners"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|o| o["displayName"].as_str().map(String::from))
                .collect(),
            last_modified_by: v["lastModifyingUser"]["displayName"]
                .as_str()
                .map(String::from),
            size: v["size"]
                .as_str()
                .and_then(|n| n.parse().ok())
                .or(v["size"].as_u64()),
            drive_id: v["driveId"].as_str().map(String::from),
            description: s(v, "description"),
            shortcut_target: v["shortcutDetails"]["targetId"].as_str().map(String::from),
        }
    }

    pub fn is_folder(&self) -> bool {
        self.mime_type == FOLDER
    }

    /// The kind in words: "Google Doc", "folder", "PDF", …
    pub fn kind(&self) -> String {
        match self.mime_type.as_str() {
            FOLDER => "folder".into(),
            DOCUMENT => "Google Doc".into(),
            SPREADSHEET => "Google Sheet".into(),
            PRESENTATION => "Google Slides".into(),
            DRAWING => "Google Drawing".into(),
            SHORTCUT => "shortcut".into(),
            "application/pdf" => "PDF".into(),
            m => m.rsplit('/').next().unwrap_or(m).to_string(),
        }
    }
}

/// A comment on a Drive file.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct DriveComment {
    pub author: String,
    pub content: String,
    pub created_time: String,
    pub resolved: bool,
    /// The passage it is on.
    pub quoted: Option<String>,
    pub replies: Vec<(String, String, String)>,
}

impl DriveComment {
    fn from_json(c: &Value) -> Self {
        Self {
            author: c["author"]["displayName"]
                .as_str()
                .unwrap_or("someone")
                .to_string(),
            content: s(c, "content"),
            created_time: s(c, "createdTime"),
            resolved: c["resolved"].as_bool().unwrap_or(false),
            quoted: c["quotedFileContent"]["value"]
                .as_str()
                .filter(|q| !q.is_empty())
                .map(String::from),
            replies: c["replies"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|r| {
                    let action = r["action"].as_str().unwrap_or("");
                    let content = match (s(r, "content"), action) {
                        (c, "resolve") if c.is_empty() => "(resolved)".to_string(),
                        (c, "reopen") if c.is_empty() => "(reopened)".to_string(),
                        (c, _) => c,
                    };
                    (
                        r["author"]["displayName"]
                            .as_str()
                            .unwrap_or("someone")
                            .to_string(),
                        content,
                        s(r, "createdTime"),
                    )
                })
                .collect(),
        }
    }
}

/// A revision of a Drive file.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct DriveRevision {
    pub id: String,
    pub modified_time: String,
    pub by: Option<String>,
}

/// A Chat space.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct ChatSpace {
    /// `spaces/AAAA`.
    pub name: String,
    pub display_name: String,
    /// `SPACE` | `GROUP_CHAT` | `DIRECT_MESSAGE`
    pub space_type: String,
    pub uri: String,
    pub last_active: String,
}

impl ChatSpace {
    fn from_json(v: &Value) -> Self {
        let kind = v["spaceType"]
            .as_str()
            .map(String::from)
            .unwrap_or_else(|| {
                // Older answers: `type` ROOM / DM, `singleUserBotDm`.
                match v["type"].as_str() {
                    Some("DM") => "DIRECT_MESSAGE".into(),
                    _ => "SPACE".into(),
                }
            });
        Self {
            name: s(v, "name"),
            display_name: s(v, "displayName"),
            space_type: kind,
            uri: s(v, "spaceUri"),
            last_active: s(v, "lastActiveTime"),
        }
    }

    /// A direct message or a group chat: a conversation of that person.
    pub fn is_private(&self) -> bool {
        matches!(self.space_type.as_str(), "DIRECT_MESSAGE" | "GROUP_CHAT")
    }

    /// The id after `spaces/`.
    pub fn id(&self) -> &str {
        self.name.trim_start_matches("spaces/")
    }
}

/// A Chat message.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct ChatMessage {
    /// `spaces/AAAA/messages/MMMM`.
    pub name: String,
    pub sender: String,
    pub sender_id: String,
    pub sender_is_bot: bool,
    pub create_time: String,
    pub last_update_time: String,
    pub text: String,
    /// `spaces/AAAA/threads/TTTT`.
    pub thread: String,
    pub thread_reply: bool,
    /// The attachments' names.
    pub attachments: Vec<String>,
    /// The attachments, with where each is kept.
    pub files: Vec<ChatAttachment>,
}

/// A file attached to a Chat message: uploaded to Chat (read with
/// [`GoogleClient::chat_media`]) or a Drive file (read through Drive).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct ChatAttachment {
    pub name: String,
    pub content_type: String,
    /// `attachmentDataRef.resourceName` of an uploaded file.
    pub resource: Option<String>,
    /// `driveDataRef.driveFileId` of a Drive file.
    pub drive_file_id: Option<String>,
}

impl ChatMessage {
    fn from_json(v: &Value) -> Self {
        Self {
            name: s(v, "name"),
            sender: v["sender"]["displayName"]
                .as_str()
                .filter(|n| !n.is_empty())
                .unwrap_or_else(|| v["sender"]["name"].as_str().unwrap_or("someone"))
                .to_string(),
            sender_id: v["sender"]["name"].as_str().unwrap_or("").to_string(),
            sender_is_bot: v["sender"]["type"] == "BOT",
            create_time: s(v, "createTime"),
            last_update_time: s(v, "lastUpdateTime"),
            text: v["text"]
                .as_str()
                .or(v["argumentText"].as_str())
                .unwrap_or("")
                .to_string(),
            thread: v["thread"]["name"].as_str().unwrap_or("").to_string(),
            thread_reply: v["threadReply"].as_bool().unwrap_or(false),
            attachments: v["attachment"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|a| a["contentName"].as_str().map(String::from))
                .collect(),
            files: v["attachment"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|a| {
                    let text = |p: &str| {
                        a.pointer(p)
                            .and_then(|v| v.as_str())
                            .filter(|v| !v.is_empty())
                            .map(String::from)
                    };
                    ChatAttachment {
                        name: text("/contentName").unwrap_or_else(|| "attachment".into()),
                        content_type: text("/contentType").unwrap_or_default(),
                        resource: text("/attachmentDataRef/resourceName"),
                        drive_file_id: text("/driveDataRef/driveFileId"),
                    }
                })
                .collect(),
        }
    }

    /// The id after `messages/`.
    pub fn id(&self) -> &str {
        self.name.rsplit('/').next().unwrap_or(&self.name)
    }

    /// The thread's id after `threads/`.
    pub fn thread_id(&self) -> &str {
        self.thread.rsplit('/').next().unwrap_or(&self.thread)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drive_queries_are_quoted_and_names_built() {
        assert_eq!(quote("Bob's \\ plan"), r"'Bob\'s \\ plan'");
        assert_eq!(space_name("AAAA"), "spaces/AAAA");
        assert_eq!(space_name("spaces/AAAA/messages/x"), "spaces/AAAA");
        assert_eq!(thread_name("AAAA", "TT"), "spaces/AAAA/threads/TT");
        assert_eq!(
            thread_name("AAAA", "spaces/AAAA/threads/TT"),
            "spaces/AAAA/threads/TT"
        );
    }

    #[test]
    fn a_message_keeps_where_its_attachments_are() {
        let m = ChatMessage::from_json(&serde_json::json!({
            "name": "spaces/S/messages/M", "text": "",
            "attachment": [
                {"contentName": "kiln-plan.pdf", "contentType": "application/pdf",
                 "attachmentDataRef": {"resourceName": "ABC/def=="}, "source": "UPLOADED_CONTENT"},
                {"contentName": "Budget", "contentType": "application/vnd.google-apps.spreadsheet",
                 "driveDataRef": {"driveFileId": "1drive"}, "source": "DRIVE_FILE"}
            ]
        }));
        assert_eq!(m.attachments, ["kiln-plan.pdf", "Budget"]);
        assert_eq!(m.files[0].resource.as_deref(), Some("ABC/def=="));
        assert_eq!(m.files[0].content_type, "application/pdf");
        assert_eq!(m.files[1].drive_file_id.as_deref(), Some("1drive"));
        assert!(m.files[1].resource.is_none());
    }

    #[test]
    fn a_direct_message_and_a_group_chat_are_private() {
        let dm = ChatSpace::from_json(
            &serde_json::json!({"name": "spaces/D", "spaceType": "DIRECT_MESSAGE"}),
        );
        let group = ChatSpace::from_json(
            &serde_json::json!({"name": "spaces/G", "spaceType": "GROUP_CHAT"}),
        );
        let space = ChatSpace::from_json(
            &serde_json::json!({"name": "spaces/S", "spaceType": "SPACE", "displayName": "Plant 2"}),
        );
        assert!(dm.is_private() && group.is_private() && !space.is_private());
        assert_eq!(space.id(), "S");
    }

    #[test]
    fn a_file_reads_its_people_and_kind() {
        let f = DriveFile::from_json(&serde_json::json!({
            "id": "1x", "name": "Plan", "mimeType": DOCUMENT, "parents": ["p1"],
            "owners": [{"displayName": "Ann"}], "lastModifyingUser": {"displayName": "Raj"},
            "size": "120"
        }));
        assert_eq!(f.kind(), "Google Doc");
        assert_eq!(f.owners, vec!["Ann"]);
        assert_eq!(f.last_modified_by.as_deref(), Some("Raj"));
        assert_eq!(f.size, Some(120));
    }

    #[test]
    fn service_account_token_uri_rejects_non_google_hosts() {
        assert!(is_allowed_google_token_uri(
            "https://oauth2.googleapis.com/token"
        ));
        assert!(!is_allowed_google_token_uri("https://evil.example/token"));
        assert!(!is_allowed_google_token_uri(
            "http://169.254.169.254/latest/meta-data/"
        ));
    }
}
