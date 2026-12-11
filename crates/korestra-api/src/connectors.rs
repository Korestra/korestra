// SPDX-License-Identifier: Apache-2.0
//! Connectors: the kinds of systems Korestra reads, and which of them each
//! project uses.
//!
//! A connector is a catalog entry: what it reads, the source kinds and tool
//! groups that belong to it, how one signs in (a token with the access it
//! needs, OAuth, or — Google — a service account), and which of its
//! conversations are private. A project ENABLES connectors
//! (`KORESTRA_CONNECTOR_<ID>`). Only Korestra's own read-only API clients read; there is no
//! provider MCP server behind a connector.
//!
//! The credential names the connector code reads (`GITHUB_TOKEN`,
//! `SLACK_USER_TOKEN`, `GOOGLE_DRIVE_OAUTH`, …) are answered by
//! `settings::var`: in local mode from the owner's install logins, in
//! shared mode from the project's login or the asking person's own, WHOLE
//! from one place per connector — never from the environment.

use std::collections::BTreeSet;

use serde_json::{json, Value};
use sqlx::PgPool;
use uuid::Uuid;

/// One credential a connector reads: the name its code asks for, and the
/// project secret it is kept under in shared mode.
#[derive(Debug, Clone, Copy)]
pub struct CredName {
    pub canonical: &'static str,
    pub project: &'static str,
}

const fn cred(canonical: &'static str, project: &'static str) -> CredName {
    CredName { canonical, project }
}

/// A field of the "use a token instead" form.
#[derive(Debug, Clone, Copy)]
pub struct TokenField {
    /// The canonical credential name it sets.
    pub name: &'static str,
    pub label: &'static str,
    pub help: &'static str,
    pub secret: bool,
    /// Who may hold it: `both`, `project` (an app identity), `person`.
    pub holders: &'static str,
}

const fn field(
    name: &'static str,
    label: &'static str,
    help: &'static str,
    secret: bool,
    holders: &'static str,
) -> TokenField {
    TokenField {
        name,
        label,
        help,
        secret,
        holders,
    }
}

/// How a platform signs a person in (OAuth 2.0 authorization code).
#[derive(Debug, Clone, Copy)]
pub struct OAuthSpec {
    /// Whose app: `github` | `atlassian` | `slack` | `google` — one app per
    /// platform, configured by the operator.
    pub platform: &'static str,
    pub authorize_url: &'static str,
    pub token_url: &'static str,
    pub revoke_url: Option<&'static str>,
    /// Read-only scopes, as the platform writes them;
    /// `KORESTRA_<PLATFORM>_OAUTH_SCOPES` replaces them.
    pub scopes: &'static [&'static str],
    /// How scopes are joined in the request.
    pub scope_separator: &'static str,
    /// Extra authorize parameters.
    pub extra: &'static [(&'static str, &'static str)],
    /// PKCE S256 is sent (every platform here accepts or ignores it).
    pub pkce: bool,
    /// Where the operator registers the app.
    pub register_at: &'static str,
    /// The platform's own documentation of this flow.
    pub docs: &'static str,
}

/// A connector.
#[derive(Debug, Clone, Copy)]
pub struct Connector {
    pub id: &'static str,
    pub name: &'static str,
    /// What it reads, in the words of any organization.
    pub about: &'static str,
    /// The source kinds (`sources.provider`, link kinds) that belong to it.
    pub kinds: &'static [&'static str],
    /// The tool-catalog groups of its tools.
    pub tool_groups: &'static [&'static str],
    pub oauth: Option<OAuthSpec>,
    /// The "use a token instead" form, with the access each needs.
    pub token_fields: &'static [TokenField],
    pub token_help: &'static str,
    /// What is private: read only with the asking person's login.
    pub private: &'static str,
    pub names: &'static [CredName],
}

impl Connector {
    /// `KORESTRA_CONNECTOR_<ID>`: the project uses this connector.
    pub fn enable_setting(&self) -> String {
        format!("KORESTRA_CONNECTOR_{}", self.id.to_ascii_uppercase())
    }

    /// The canonical name of its OAuth tokens, if it signs in with OAuth.
    pub fn oauth_name(&self) -> Option<&'static str> {
        self.names
            .iter()
            .find(|n| n.canonical.ends_with("_OAUTH"))
            .map(|n| n.canonical)
    }
}

/// `public_repo` cannot write. Private repositories need
/// `KORESTRA_GITHUB_OAUTH_SCOPES=repo,read:org` (that scope can write) or a
/// read-only GitHub App.
pub const GITHUB_SCOPES: &[&str] = &["public_repo", "read:org"];

pub const ATLASSIAN_SCOPES: &[&str] = &[
    "read:jira-work",
    "read:jira-user",
    "read:confluence-content.all",
    "read:confluence-content.summary",
    "read:confluence-space.summary",
    "search:confluence",
    "read:confluence-user",
    "readonly:content.attachment:confluence",
    "read:page:confluence",
    "read:folder:confluence",
    "read:space:confluence",
    "read:comment:confluence",
    "read:attachment:confluence",
    "read:whiteboard:confluence",
    "read:database:confluence",
    "read:embed:confluence",
    "read:hierarchical-content:confluence",
    "read:board-scope:jira-software",
    "read:board-scope.admin:jira-software",
    "read:project:jira",
    "offline_access",
];

/// What Korestra asks Slack for: READ scopes only (messages, threads, channel
/// lists, people's names, search), DMs included as the owner chose. Nothing
/// that sends, reacts, uploads or edits.
pub const SLACK_USER_SCOPES: &[&str] = &[
    "channels:history",
    "groups:history",
    "mpim:history",
    "im:history",
    "channels:read",
    "groups:read",
    "mpim:read",
    "im:read",
    "users:read",
    "search:read.public",
    "search:read.private",
    "search:read.mpim",
    "search:read.im",
];

pub const GOOGLE_DRIVE_SCOPES: &[&str] = &[
    "openid",
    "email",
    "https://www.googleapis.com/auth/drive.readonly",
];

pub const GOOGLE_CHAT_SCOPES: &[&str] = &[
    "openid",
    "email",
    "https://www.googleapis.com/auth/chat.spaces.readonly",
    "https://www.googleapis.com/auth/chat.messages.readonly",
];

pub const GOOGLE_AUTHORIZE_URL: &str = "https://accounts.google.com/o/oauth2/v2/auth";
pub const GOOGLE_TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
pub const GOOGLE_REVOKE_URL: &str = "https://oauth2.googleapis.com/revoke";

const GOOGLE_SERVICE_ACCOUNT_HELP: &str =
    "A Google Cloud service account's JSON key (IAM → Service accounts → Keys → Add key → JSON). \
     It is the project's own identity, not a person's.";

pub static CONNECTORS: &[Connector] = &[
    Connector {
        id: "github",
        name: "GitHub",
        about: "Repositories: files and documents, issues and pull requests with their \
                discussions, commits, releases and workflow runs.",
        kinds: &["github"],
        tool_groups: &["github"],
        oauth: Some(OAuthSpec {
            platform: "github",
            authorize_url: "https://github.com/login/oauth/authorize",
            token_url: "https://github.com/login/oauth/access_token",
            revoke_url: None,
            scopes: GITHUB_SCOPES,
            scope_separator: " ",
            extra: &[],
            pkce: true,
            register_at: "github.com → Settings → Developer settings → GitHub Apps (recommended: \
                          read-only Contents, Issues, Pull requests, Actions, Metadata) or OAuth Apps",
            docs: "https://docs.github.com/en/apps/creating-github-apps/authenticating-with-a-github-app/generating-a-user-access-token-for-a-github-app",
        }),
        token_fields: &[field(
            "GITHUB_TOKEN",
            "GitHub token",
            "A fine-grained personal access token with READ access to Contents, Issues, Pull \
             requests, Actions and Metadata of the repositories to read (classic: repo, or \
             public_repo, and read:org).",
            true,
            "both",
        )],
        token_help: concat!("The token's account must be able to read the repositories; ", korestra_domain::product!(), " only reads."),
        private: "",
        names: &[
            cred("GITHUB_TOKEN", "GITHUB_TOKEN"),
            cred("GITHUB_OAUTH", "GITHUB_OAUTH"),
        ],
    },
    Connector {
        id: "atlassian",
        name: "Atlassian (Jira and Confluence)",
        about: "Jira work items with comments and history, boards and filters; Confluence \
                pages, folders, whiteboards and databases with comments and versions. One site, \
                one login, both products.",
        kinds: &["jira", "confluence"],
        tool_groups: &["jira", "confluence"],
        oauth: Some(OAuthSpec {
            platform: "atlassian",
            authorize_url: "https://auth.atlassian.com/authorize",
            token_url: "https://auth.atlassian.com/oauth/token",
            revoke_url: None,
            scopes: ATLASSIAN_SCOPES,
            scope_separator: " ",
            extra: &[("audience", "api.atlassian.com"), ("prompt", "consent")],
            pkce: false,
            register_at: "developer.atlassian.com → Developer console → Create → OAuth 2.0 \
                          integration (add the Jira and Confluence read scopes and the callback URL)",
            docs: "https://developer.atlassian.com/cloud/confluence/oauth-2-3lo-apps/",
        }),
        token_fields: &[
            field(
                "ATLASSIAN_SITE",
                "Site",
                "Your Jira/Confluence site, e.g. acme.atlassian.net.",
                false,
                "both",
            ),
            field(
                "ATLASSIAN_EMAIL",
                "Account email",
                "The email of the Atlassian account the API token belongs to.",
                false,
                "both",
            ),
            field(
                "ATLASSIAN_TOKEN",
                "API token",
                "An API token from id.atlassian.com → Security → API tokens. The account's own \
                 read permissions apply.",
                true,
                "both",
            ),
        ],
        token_help: concat!(korestra_domain::product!(), " reads what this account may read; it never writes."),
        private: "",
        names: &[
            cred("ATLASSIAN_SITE", "ATLASSIAN_SITE"),
            cred("ATLASSIAN_EMAIL", "ATLASSIAN_EMAIL"),
            cred("ATLASSIAN_TOKEN", "ATLASSIAN_TOKEN"),
            cred("ATLASSIAN_OAUTH", "ATLASSIAN_OAUTH"),
        ],
    },
    Connector {
        id: "slack",
        name: "Slack",
        about: "Channels, threads and — with a user token — that user's direct messages and \
                group DMs; Slack's own search.",
        kinds: &["slack"],
        tool_groups: &["slack"],
        oauth: Some(OAuthSpec {
            platform: "slack",
            authorize_url: "https://slack.com/oauth/v2_user/authorize",
            token_url: "https://slack.com/api/oauth.v2.user.access",
            revoke_url: None,
            scopes: SLACK_USER_SCOPES,
            scope_separator: ",",
            extra: &[],
            pkce: true,
            register_at: "api.slack.com/apps → Create New App → OAuth & Permissions (user token \
                          scopes, redirect URL)",
            docs: "https://docs.slack.dev/authentication/installing-with-oauth",
        }),
        token_fields: &[
            field(
                "SLACK_BOT_TOKEN",
                "Bot token",
                "A bot token (xoxb-…) of a Slack app invited to the channels to read: \
                 channels:history, channels:read, groups:history, groups:read, users:read. The \
                 project's app, not a person: members read the channels it was invited to.",
                true,
                "project",
            ),
            field(
                "SLACK_TEAM_ID",
                "Team id",
                "The workspace id (T0123456789), optional.",
                false,
                "project",
            ),
            field(
                "SLACK_USER_TOKEN",
                "User token",
                "A user's token (xoxp-…) with the read scopes of Sign in with Slack: reads \
                 everything that user can see, their DMs included.",
                true,
                "both",
            ),
        ],
        token_help: "A person's token or sign-in reads as that person; a bot reads only the \
                     channels it was invited to and never a DM.",
        private: "direct messages and group DMs",
        names: &[
            cred("SLACK_BOT_TOKEN", "SLACK_BOT_TOKEN"),
            cred("SLACK_TEAM_ID", "SLACK_TEAM_ID"),
            cred("SLACK_USER_TOKEN", "SLACK_PROJECT_USER_TOKEN"),
            cred("SLACK_OAUTH", "SLACK_PROJECT_OAUTH"),
        ],
    },
    Connector {
        id: "google_drive",
        name: "Google Drive",
        about: "Folders and files: Google Docs, Sheets and Slides, PDFs, Office documents and \
                text files, with their comments and revision history.",
        kinds: &["google_drive"],
        tool_groups: &["google_drive"],
        oauth: Some(OAuthSpec {
            platform: "google",
            authorize_url: GOOGLE_AUTHORIZE_URL,
            token_url: GOOGLE_TOKEN_URL,
            revoke_url: Some(GOOGLE_REVOKE_URL),
            scopes: GOOGLE_DRIVE_SCOPES,
            scope_separator: " ",
            extra: &[("access_type", "offline"), ("prompt", "consent")],
            pkce: true,
            register_at: "console.cloud.google.com → APIs & Services → enable the Google Drive \
                          API → Credentials → OAuth client ID (Web application)",
            docs: "https://developers.google.com/workspace/drive/api/guides/api-specific-auth",
        }),
        token_fields: &[
            field(
                "GOOGLE_DRIVE_SERVICE_ACCOUNT",
                "Service account key (JSON)",
                GOOGLE_SERVICE_ACCOUNT_HELP,
                true,
                "project",
            ),
            field(
                "GOOGLE_DRIVE_SUBJECT",
                "Act as (optional)",
                "A Workspace user's email the service account acts as (domain-wide delegation \
                 with the drive.readonly scope). Empty: the files and folders shared with the \
                 service account's own address.",
                false,
                "project",
            ),
        ],
        token_help: "Google has no personal access tokens: sign in with Google, or give a \
                     service account key. Scope: drive.readonly.",
        private: "",
        names: &[
            cred("GOOGLE_DRIVE_OAUTH", "GOOGLE_DRIVE_OAUTH"),
            cred("GOOGLE_DRIVE_SERVICE_ACCOUNT", "GOOGLE_DRIVE_SERVICE_ACCOUNT"),
            cred("GOOGLE_DRIVE_SUBJECT", "GOOGLE_DRIVE_SUBJECT"),
        ],
    },
    Connector {
        id: "google_chat",
        name: "Google Chat",
        about: "Spaces and their threads; with a user's sign-in, that user's direct messages and \
                group chats.",
        kinds: &["google_chat"],
        tool_groups: &["google_chat"],
        oauth: Some(OAuthSpec {
            platform: "google",
            authorize_url: GOOGLE_AUTHORIZE_URL,
            token_url: GOOGLE_TOKEN_URL,
            revoke_url: Some(GOOGLE_REVOKE_URL),
            scopes: GOOGLE_CHAT_SCOPES,
            scope_separator: " ",
            extra: &[("access_type", "offline"), ("prompt", "consent")],
            pkce: true,
            register_at: "console.cloud.google.com → enable the Google Chat API and configure \
                          its Chat app (name, avatar) → Credentials → OAuth client ID (Web \
                          application)",
            docs: "https://developers.google.com/workspace/chat/authenticate-authorize",
        }),
        token_fields: &[
            field(
                "GOOGLE_CHAT_SERVICE_ACCOUNT",
                "Service account key (JSON)",
                GOOGLE_SERVICE_ACCOUNT_HELP,
                true,
                "project",
            ),
            field(
                "GOOGLE_CHAT_SUBJECT",
                "Act as",
                "The Workspace user's email the service account acts as (domain-wide delegation \
                 with chat.spaces.readonly and chat.messages.readonly). Required: a Chat app \
                 alone cannot list a space's messages.",
                false,
                "project",
            ),
        ],
        token_help: "Google has no personal access tokens: sign in with Google, or give a \
                     service account key that acts as a Workspace user.",
        private: "direct messages and group chats",
        names: &[
            cred("GOOGLE_CHAT_OAUTH", "GOOGLE_CHAT_OAUTH"),
            cred("GOOGLE_CHAT_SERVICE_ACCOUNT", "GOOGLE_CHAT_SERVICE_ACCOUNT"),
            cred("GOOGLE_CHAT_SUBJECT", "GOOGLE_CHAT_SUBJECT"),
        ],
    },
];

/// The connector with this id.
pub fn connector(id: &str) -> Option<&'static Connector> {
    CONNECTORS.iter().find(|c| c.id == id)
}

/// The connector a source kind (`jira`, `confluence`, `slack`, …) belongs to.
pub fn of_kind(kind: &str) -> Option<&'static Connector> {
    let kind = kind.to_ascii_lowercase();
    CONNECTORS.iter().find(|c| c.kinds.contains(&kind.as_str()))
}

/// The connector a tool-catalog group belongs to.
pub fn of_tool_group(group: &str) -> Option<&'static Connector> {
    CONNECTORS.iter().find(|c| c.tool_groups.contains(&group))
}

/// The connector and credential a canonical name belongs to.
pub fn credential(name: &str) -> Option<(&'static Connector, &'static CredName)> {
    CONNECTORS
        .iter()
        .find_map(|c| c.names.iter().find(|n| n.canonical == name).map(|n| (c, n)))
        .or_else(|| {
            more_logins().into_iter().find_map(|m| {
                let n = m.names.iter().find(|n| n.canonical == name)?;
                Some((connector(m.connector)?, n))
            })
        })
}

/// The values of [`MoreLogin`] fields a form sends, `(name, value)`, checked
/// together.
pub type CheckTogether = fn(&[(String, Option<String>)]) -> Result<(), String>;

/// Slack read as a person with the values of [`MoreLogin`] fields.
pub type ReadsAsPerson =
    fn(&crate::connections::Resolved) -> Option<crate::connections::SlackPerson>;

/// Login fields another program adds to one of the connectors ([`add_login`]).
#[derive(Clone, Copy)]
pub struct MoreLogin {
    /// The connector they belong to.
    pub connector: &'static str,
    /// The token form's fields.
    pub fields: &'static [TokenField],
    /// Their names, as each holder keeps them.
    pub names: &'static [CredName],
    /// Where an installation keeps each: `(canonical, field, sealed)`.
    pub install: &'static [(&'static str, &'static str, bool)],
    /// One value checked as the platform issues it; `Ok` is what is kept.
    pub check: fn(&str, &str) -> Result<String, String>,
    /// The form's values of these fields together, `(name, value)`.
    pub check_together: CheckTogether,
    /// Read Slack as a person with these values when no app token does.
    pub slack_person: Option<ReadsAsPerson>,
    /// How the login page names a login made of these values.
    pub how: &'static str,
    /// The flags of `connector set` that read these values from standard
    /// input, in the order the lines come.
    pub flags: &'static [StdinFlag],
}

/// A flag of `connector set` that reads one value from standard input.
#[derive(Clone, Copy, Debug)]
pub struct StdinFlag {
    /// The flag, without its dashes.
    pub long: &'static str,
    pub help: &'static str,
    /// The canonical name the value is kept under.
    pub name: &'static str,
    /// What the line is, for the error when it is missing.
    pub what: &'static str,
}

static MORE_LOGINS: std::sync::RwLock<Vec<MoreLogin>> = std::sync::RwLock::new(Vec::new());

/// Add login fields to a connector, for this process.
pub fn add_login(more: MoreLogin) {
    if let Ok(mut m) = MORE_LOGINS.write() {
        if !m.iter().any(|x| std::ptr::eq(x.fields, more.fields)) {
            m.push(more);
        }
    }
}

/// The login fields other programs added.
pub fn more_logins() -> Vec<MoreLogin> {
    MORE_LOGINS.read().map(|m| m.clone()).unwrap_or_default()
}

/// A connector's credential names: its own, then those added to it.
pub fn cred_names(c: &Connector) -> Vec<&'static CredName> {
    c.names
        .iter()
        .chain(
            more_logins()
                .into_iter()
                .filter(|m| m.connector == c.id)
                .flat_map(|m| m.names.iter()),
        )
        .collect()
}

/// A connector's token fields: its own, then those added to it.
pub fn token_fields(c: &Connector) -> Vec<&'static TokenField> {
    c.token_fields
        .iter()
        .chain(
            more_logins()
                .into_iter()
                .filter(|m| m.connector == c.id)
                .flat_map(|m| m.fields.iter()),
        )
        .collect()
}

/// The ids of the connectors a project enabled (its `KORESTRA_CONNECTOR_<ID>`
/// rows), in either mode.
pub async fn enabled_for(
    pool: &PgPool,
    tenant: Uuid,
    project: Uuid,
) -> Result<BTreeSet<String>, sqlx::Error> {
    let on: Vec<String> = sqlx::query_scalar(
        "SELECT name FROM project_settings
          WHERE tenant_id = $1 AND project_id = $2
            AND name LIKE 'KORESTRA\\_CONNECTOR\\_%' AND value = 'on'",
    )
    .bind(tenant)
    .bind(project)
    .fetch_all(pool)
    .await?;
    Ok(CONNECTORS
        .iter()
        .filter(|c| on.contains(&c.enable_setting()))
        .map(|c| c.id.to_string())
        .collect())
}

/// Turn connectors on for a project (adding a link of a kind turns its
/// connector on; a new project turns on what it was created with).
pub async fn enable(
    pool: &PgPool,
    tenant: Uuid,
    project: Uuid,
    ids: &[&str],
    actor: Option<Uuid>,
) -> Result<(), sqlx::Error> {
    for id in ids {
        let Some(c) = connector(id) else { continue };
        sqlx::query(
            "INSERT INTO project_settings
               (tenant_id, project_id, name, value, updated_by, updated_at)
             VALUES ($1,$2,$3,'on',$4,NOW())
             ON CONFLICT (tenant_id, project_id, name)
             DO UPDATE SET value = 'on', updated_by = EXCLUDED.updated_by, updated_at = NOW()",
        )
        .bind(tenant)
        .bind(project)
        .bind(c.enable_setting())
        .bind(actor)
        .execute(pool)
        .await?;
    }
    crate::settings::forget_project(tenant, project);
    Ok(())
}

/// Local mode: a new project starts with every connector the install is
/// signed in to turned on.
pub async fn enable_connected(pool: &PgPool, tenant: Uuid, project: Uuid) -> Result<(), String> {
    let install = crate::connections::load(pool, tenant).await?;
    let ids: Vec<&str> = CONNECTORS
        .iter()
        .filter(|c| install.connected(c.id))
        .map(|c| c.id)
        .collect();
    enable(pool, tenant, project, &ids, None)
        .await
        .map_err(|e| e.to_string())
}

/// The catalog as screens show it (no secret, no state).
pub fn catalog_json() -> Value {
    Value::Array(
        CONNECTORS
            .iter()
            .map(|c| {
                json!({
                    "id": c.id,
                    "name": c.name,
                    "about": c.about,
                    "kinds": c.kinds,
                    "private": c.private,
                    "token_help": c.token_help,
                    "token_fields": token_fields(c).into_iter().map(|f| json!({
                        "name": f.name, "label": f.label, "help": f.help,
                        "secret": f.secret, "holders": f.holders,
                    })).collect::<Vec<_>>(),
                    "oauth": c.oauth.map(|o| json!({
                        "platform": o.platform,
                        "scopes": o.scopes,
                        "register_at": o.register_at,
                        "docs": o.docs,
                    })),
                })
            })
            .collect(),
    )
}

// ---------------------------------------------------------------------------
// Checking what a person types
// ---------------------------------------------------------------------------

/// Check a login's values (by canonical name) for `holder` (`install`,
/// `project`, `person`): each must be one of the connector's token fields,
/// allowed for that holder, and look like what the platform issues. An
/// empty value removes it. A Slack browser session is a pair.
pub fn check_values(
    connector: &str,
    values: &serde_json::Map<String, Value>,
    holder: &str,
) -> Result<Vec<(String, Option<String>)>, String> {
    let c = self::connector(connector).ok_or_else(|| format!("unknown connector '{connector}'"))?;
    let mut out = Vec::new();
    let more: Vec<MoreLogin> = more_logins()
        .into_iter()
        .filter(|m| m.connector == c.id)
        .collect();
    let fields = token_fields(c);
    for (name, value) in values {
        let f = fields
            .iter()
            .find(|f| f.name == name)
            .ok_or_else(|| format!("{name} is not a field of {}", c.name))?;
        if holder == "person" && f.holders == "project" {
            return Err(format!(
                "{} is the project's own (an app, not a person): its project admin sets it",
                f.label
            ));
        }
        let text = match value {
            Value::Null => None,
            Value::String(s) if s.trim().is_empty() => None,
            Value::String(s) if s == crate::settings::MASK => continue,
            Value::String(s) => Some(s.trim().to_string()),
            _ => return Err(format!("{name}: a text value")),
        };
        let added = more
            .iter()
            .find(|m| m.fields.iter().any(|f| f.name == name));
        let text = match (text, added) {
            (Some(v), Some(m)) => Some((m.check)(name, &v)?),
            (Some(v), None) => {
                check_value(name, &v)?;
                Some(v)
            }
            (None, _) => None,
        };
        out.push((name.clone(), text));
    }
    for m in &more {
        (m.check_together)(&out)?;
    }
    Ok(out)
}

/// Where people sign in, a login's site must not point the server at its own
/// network unless its operator allows it: its address, and every address its
/// name resolves to now, as for a URL setting.
pub async fn check_site(site: &str) -> Result<(), String> {
    if crate::settings::from_environment() || crate::settings::private_addresses_allowed() {
        return Ok(());
    }
    let url = reqwest::Url::parse(&crate::connections::site_url(site))
        .map_err(|_| "the site looks like acme.atlassian.net".to_string())?;
    crate::web_fetch::check_public_url(&url)
        .await
        .map_err(|e| format!("the site: {e}"))
}

/// The address checks of a login's values ([`check_site`]), after
/// [`check_values`].
pub async fn check_addresses(values: &[(String, Option<String>)]) -> Result<(), String> {
    for (name, value) in values {
        if let ("ATLASSIAN_SITE", Some(site)) = (name.as_str(), value) {
            check_site(site).await?;
        }
    }
    Ok(())
}

/// One value, checked as the platform issues it.
pub fn check_value(name: &str, v: &str) -> Result<(), String> {
    let no_space = || {
        if v.contains(char::is_whitespace) {
            Err("a token has no spaces or line breaks".to_string())
        } else {
            Ok(())
        }
    };
    match name {
        "GITHUB_TOKEN" | "ATLASSIAN_TOKEN" => no_space(),
        "ATLASSIAN_SITE" => {
            let trimmed = v.trim();
            if trimmed.starts_with("http://") {
                return Err(
                    "the Atlassian site must use https:// (or just acme.atlassian.net)".into(),
                );
            }
            let host_part = trimmed
                .strip_prefix("https://")
                .unwrap_or(trimmed)
                .trim_end_matches('/');
            if host_part.contains('.')
                && !host_part.contains(char::is_whitespace)
                && !host_part.contains(['/', '@', '?', '#', '\\'])
            {
                Ok(())
            } else {
                Err("the site looks like acme.atlassian.net".into())
            }
        }
        "ATLASSIAN_EMAIL" => {
            if v.contains('@') {
                Ok(())
            } else {
                Err("the email is the Atlassian account's address".into())
            }
        }
        "SLACK_BOT_TOKEN" if !v.starts_with("xoxb-") => {
            Err("a Slack bot token starts with xoxb-".into())
        }
        "SLACK_USER_TOKEN" if !v.starts_with("xoxp-") => {
            Err("a Slack person's token starts with xoxp-".into())
        }
        "SLACK_TEAM_ID" if !v.starts_with('T') => Err("a Slack team id starts with T".into()),
        "GOOGLE_DRIVE_SERVICE_ACCOUNT" | "GOOGLE_CHAT_SERVICE_ACCOUNT" => {
            let key: Value = serde_json::from_str(v)
                .map_err(|_| "a service account key is the JSON file Google gives".to_string())?;
            if key["type"] != "service_account"
                || key["client_email"].as_str().is_none()
                || key["private_key"].as_str().is_none()
            {
                return Err(
                    "this JSON is not a service account key (type service_account, client_email, \
                     private_key)"
                        .into(),
                );
            }
            if let Some(uri) = key["token_uri"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                if !korestra_connector_google::is_allowed_google_token_uri(uri) {
                    return Err(
                        "service account token_uri must be https://oauth2.googleapis.com/token"
                            .into(),
                    );
                }
            }
            Ok(())
        }
        "GOOGLE_DRIVE_SUBJECT" | "GOOGLE_CHAT_SUBJECT" if !v.contains('@') => {
            Err("act as a Workspace user: their email address".into())
        }
        _ => Ok(()),
    }
}

// ---------------------------------------------------------------------------
// What screens show
// ---------------------------------------------------------------------------

/// What a login is, in a word, and whose account: never a secret.
pub fn login_json(r: &crate::connections::Resolved, connector: &str) -> Value {
    let oauth = r.oauth(connector);
    let (connected, how) = match connector {
        "github" => (
            r.github().is_some(),
            if oauth.is_some() { "oauth" } else { "token" },
        ),
        "atlassian" => (
            r.atlassian().is_some(),
            if oauth.is_some() { "oauth" } else { "token" },
        ),
        "slack" => {
            let how = if oauth.is_some() {
                "oauth"
            } else if r.slack_user_token.is_some() {
                "token"
            } else {
                r.more_slack_person().map_or("bot", |(how, _)| how)
            };
            (r.connected("slack"), how)
        }
        _ => {
            let g = r.google(connector).cloned().unwrap_or_default();
            (
                g.is_set(),
                if g.oauth.is_some() {
                    "oauth"
                } else {
                    "service_account"
                },
            )
        }
    };
    let account = oauth
        .and_then(|o| o.account().map(String::from))
        .or_else(|| match connector {
            "atlassian" => r.atlassian_email.as_ref().map(|(e, _)| e.clone()),
            "google_drive" | "google_chat" => r.google(connector).and_then(|g| {
                g.service_account.as_ref().and_then(|k| {
                    serde_json::from_str::<Value>(&k.value)
                        .ok()
                        .and_then(|j| j["client_email"].as_str().map(String::from))
                })
            }),
            _ => None,
        });
    json!({
        "connected": connected,
        "how": connected.then_some(how),
        // A sign-in the platform no longer renews: sign in again.
        "expired": (!connected).then(|| r.expired.get(connector)).flatten(),
        "account": account,
        "site": (connector == "atlassian").then(|| r.atlassian_site_url()).flatten(),
        "bot": (connector == "slack" && r.slack_bot_token.is_some()),
        "expires_at": oauth.and_then(|o| o.expires_at),
    })
}

/// The token form's fields with what is set: plain values shown, secrets
/// as the mask.
pub fn fields_json(c: &Connector, set: &dyn Fn(&str) -> Option<String>, holder: &str) -> Value {
    Value::Array(
        token_fields(c)
            .into_iter()
            .filter(|f| holder != "person" || f.holders != "project")
            .map(|f| {
                let v = set(f.name);
                json!({
                    "name": f.name, "label": f.label, "help": f.help, "secret": f.secret,
                    "holders": f.holders,
                    "set": v.is_some(),
                    "value": match v {
                        Some(_) if f.secret => json!(crate::settings::MASK),
                        Some(v) => json!(v),
                        None => Value::Null,
                    },
                })
            })
            .collect(),
    )
}

/// Whether a platform's sign-in can start here, and whose app it uses.
pub fn sign_in_json(c: &Connector, install: Option<&crate::connections::Resolved>) -> Value {
    match c.oauth {
        Some(o) => {
            let app = crate::connector_oauth::app(o.platform, install);
            json!({
                "platform": o.platform,
                "available": app.is_some(),
                "app_from": app.as_ref().map(|a| a.from),
                "scopes": crate::connector_oauth::scopes(&o),
                "register_at": o.register_at,
                "docs": o.docs,
                "callback_path": crate::connector_oauth::callback_path(o.platform),
            })
        }
        None => Value::Null,
    }
}

/// A connector's name, kind and what it reads, as the screens show it.
pub fn base_json(c: &Connector) -> Value {
    json!({
        "id": c.id,
        "name": c.name,
        "about": c.about,
        "kinds": c.kinds,
        "private": c.private,
        "token_help": c.token_help,
    })
}

// ---------------------------------------------------------------------------
// Testing a login
// ---------------------------------------------------------------------------

/// Read once, as the connector reads: who the login is, in the platform's
/// words, or why it failed and what to do.
pub async fn test_login(r: &crate::connections::Resolved, connector: &str) -> Value {
    use korestra_connector_http::HttpTransport;
    // A sign-in the platform no longer renews is said as such: it is no
    // login now, but not "none is set".
    let expired = r
        .expired
        .get(connector)
        .filter(|_| !r.connected(connector))
        .cloned();
    let outcome: Result<String, String> = match connector {
        _ if expired.is_some() => Err(expired.unwrap_or_default()),
        "github" => match korestra_connector_github::github_transport(r.github()) {
            Ok(t) => match t.get("/user").await {
                Ok(resp) if resp.status == 200 => Ok(format!(
                    "GitHub answered as {}",
                    resp.body["login"].as_str().unwrap_or("this account")
                )),
                Ok(resp) if r.github().is_none() => Err(format!(
                    "no GitHub login is set (GitHub answered HTTP {} without one)",
                    resp.status
                )),
                Ok(resp) => Err(format!("GitHub answered HTTP {}", resp.status)),
                Err(e) => Err(e.to_string()),
            },
            Err(e) => Err(e.to_string()),
        },
        "atlassian" => {
            // A site this server may not reach is said as such, before
            // anything is sent to it.
            let refused = match (&r.atlassian_site, &r.atlassian_oauth) {
                (Some((site, _)), None) => check_site(site).await.err(),
                _ => None,
            };
            match (refused, r.atlassian()) {
                (Some(why), _) => Err(why),
                (None, Some(access)) => match access.jira_transport() {
                    Ok(t) => match t.get("/rest/api/3/myself").await {
                        Ok(resp) if resp.status == 200 => Ok(format!(
                            "Atlassian ({}) answered as {}",
                            access.site(),
                            resp.body["displayName"].as_str().unwrap_or("this account")
                        )),
                        Ok(resp) => Err(format!("Atlassian answered HTTP {}", resp.status)),
                        Err(e) => Err(e.to_string()),
                    },
                    Err(e) => Err(e.to_string()),
                },
                (None, None) => {
                    Err("no Atlassian login is set (sign in, or site, email and API token)".into())
                }
            }
        }
        "slack" => {
            let transport = match r.slack_person() {
                Some(p) => Some(p.transport()),
                None => r.slack_bot_token.as_ref().map(|t| {
                    let base = korestra_domain::environment::var("SLACK_URL")
                        .ok()
                        .filter(|b| !b.trim().is_empty())
                        .unwrap_or_else(|| korestra_connector_slack::SLACK_API_BASE.to_string());
                    korestra_connector_slack::slack_transport_at(&base, &t.value)
                }),
            };
            // Tested the way it is read: at the place the execution place
            // names for it.
            let own = r.slack_person().is_some() && crate::settings::slack_is_own();
            let routed = match &transport {
                Some(Ok(t)) => match crate::exec_place::installed()
                    .connector_http("slack", own)
                    .await
                {
                    Ok(Some(elsewhere)) => Ok(Some((elsewhere.transport(t), elsewhere.via()))),
                    Ok(None) => Ok(None),
                    Err(e) => Err(e),
                },
                _ => Ok(None),
            };
            let via = match &routed {
                Ok(Some((_, via))) => format!(" (through {via})"),
                _ => String::new(),
            };
            let transport = match (routed, transport) {
                (Err(e), _) => Some(Err(e)),
                (Ok(Some((t, _))), _) => Some(Ok(t)),
                (Ok(None), Some(Ok(t))) => Some(Ok(korestra_connector_http::DynTransport(
                    std::sync::Arc::new(t),
                ))),
                (Ok(None), Some(Err(e))) => Some(Err(e.to_string())),
                (Ok(None), None) => None,
            };
            match transport {
                None => Err("no Slack login is set".into()),
                Some(Err(e)) => Err(e),
                Some(Ok(t)) => match t.get("/api/auth.test").await {
                    Ok(resp) if resp.body["ok"] == true => Ok(format!(
                        "Slack answered for {} in {}{via}",
                        resp.body["user"].as_str().unwrap_or("?"),
                        resp.body["team"].as_str().unwrap_or("?")
                    )),
                    Ok(resp) => Err(format!(
                        "Slack said {}",
                        resp.body["error"].as_str().unwrap_or("not ok")
                    )),
                    Err(e) => Err(e.to_string()),
                },
            }
        }
        "google_drive" | "google_chat" => match r.google(connector) {
            Some(g) if g.is_set() => crate::google::test_login(connector, g).await,
            _ => {
                Err("no Google login is set (sign in with Google, or a service account key)".into())
            }
        },
        _ => Err("unknown connector".into()),
    };
    match outcome {
        Ok(said) => json!({"ok": true, "said": said}),
        Err(said) => {
            // What went wrong is in the log too, where the advice sends people.
            tracing::warn!("{connector}: the login's test failed: {said}");
            let low = said.to_ascii_lowercase();
            let fix = if low.contains("could not be renewed") {
                "Sign in again: the platform no longer renews this sign-in (it expired, was \
                 revoked, or its app allows short-lived sign-ins only)."
                    .to_string()
            } else if low.contains("no ") && low.contains("is set") {
                "Connect it: sign in, or use a token.".to_string()
            } else if low.contains("private or loopback") || low.contains("never reaches") {
                "Use the site's public address, or ask the server's operator to allow its own \
                 network."
                    .to_string()
            } else if low.contains("401")
                || low.contains("invalid_auth")
                || low.contains("unauthor")
            {
                "The login was refused: it may have expired or been revoked. Sign in again or set a new token.".to_string()
            } else if low.contains("403")
                || low.contains("missing_scope")
                || low.contains("permission")
            {
                "The login lacks read access: give it the access listed beside the token field, or sign in again.".to_string()
            } else {
                format!("See the log (`{} logs --errors`).", crate::program())
            };
            json!({"ok": false, "said": said, "fix": fix})
        }
    }
}

// ---------------------------------------------------------------------------
// HTTP: the caller's own connectors (local: the install's; shared: theirs)
// ---------------------------------------------------------------------------

use axum::extract::{Path, State};
use axum::Json;
use korestra_domain::authz::Action;
use korestra_domain::ProjectId;

use crate::caller::{ApiError, Caller, CallerPrincipal};
use crate::connections::{bad_request, internal};
use crate::AppState;
/// A project's own login as the connector code reads it, whether or not the
/// project has the connector on.
/// The project's own login (shared mode), for screens that say whether a
/// source can be read now.
pub async fn project_login(
    pool: &PgPool,
    tenant: Uuid,
    project: Uuid,
) -> Result<crate::connections::Resolved, String> {
    project_resolved(pool, tenant, project).await
}

async fn project_resolved(
    pool: &PgPool,
    tenant: Uuid,
    project: Uuid,
) -> Result<crate::connections::Resolved, String> {
    let mut values = crate::settings::load_project(pool, tenant, project).await?;
    for c in CONNECTORS {
        values.insert(c.enable_setting(), "on".into());
    }
    let scope = crate::settings::login_scope(tenant, project, values, pool.clone());
    // As the project's work would read: a sign-in that expired is renewed, or
    // said to be expired, not shown as connected.
    let tid = korestra_domain::TenantId::from_uuid(tenant);
    Ok(crate::settings::scoped(scope, async {
        crate::connections::freshen(crate::connections::from_env(), tid).await
    })
    .await)
}

/// `GET /api/v1/connectors` — every connector with the installation's login.
pub async fn list_install(
    State(state): State<AppState>,
    caller: Caller,
) -> Result<Json<Value>, ApiError> {
    let pool = crate::connections::pool(&state)?;
    let tenant = *caller.context.tenant_id.as_uuid();
    crate::connections::require_owner(&state, &caller).await?;
    install_view(pool, tenant).await.map(Json).map_err(internal)
}

/// Local mode: every connector with the install's login, and the owner's
/// own OAuth apps (the Connectors page, `korestra connector list`).
pub async fn install_view(pool: &PgPool, tenant: Uuid) -> Result<Value, String> {
    crate::connections::invalidate(tenant);
    let r = crate::connections::load(pool, tenant).await?;
    let connectors: Vec<Value> = CONNECTORS
        .iter()
        .map(|c| {
            let mut v = base_json(c);
            v["login"] = login_json(&r, c.id);
            v["fields"] = fields_json(c, &|name| install_value(&r, name), "install");
            v["sign_in"] = sign_in_json(c, Some(&r));
            v["missing"] = json!(r
                .missing
                .keys()
                .filter(|(p, _)| p == c.id)
                .map(|(_, f)| f)
                .collect::<Vec<_>>());
            v
        })
        .collect();
    let apps: Vec<Value> = crate::connector_oauth::PLATFORMS
        .iter()
        .map(|(id, name)| {
            let own = r.apps.get(*id);
            let app = crate::connector_oauth::app(id, Some(&r));
            json!({
                "platform": id, "name": name,
                "client_id": own.map(|(c, _)| c.clone()),
                "secret_set": own.is_some_and(|(_, s)| s.is_some()),
                "in_use_from": app.map(|a| a.from),
                "callback_path": crate::connector_oauth::callback_path(id),
            })
        })
        .collect();
    Ok(json!({
        "mode": "local",
        "connectors": connectors,
        "apps": apps,
        "secret_store": "database-sealed",
    }))
}

/// Local mode: one read with the install's login (`korestra connector test`).
pub async fn test_install(tenant: Uuid, connector: &str) -> Value {
    crate::connections::invalidate(tenant);
    let r = crate::connections::resolved_fresh(korestra_domain::TenantId::from_uuid(tenant)).await;
    test_login(&r, connector).await
}

/// Turn one connector on or off for a project (`korestra connector enable`).
pub async fn set_enabled(
    pool: &PgPool,
    tenant: Uuid,
    project: Uuid,
    id: &str,
    on: bool,
) -> Result<(), String> {
    let c = connector(id).ok_or_else(|| format!("unknown connector '{id}'"))?;
    let mut change = serde_json::Map::new();
    change.insert(c.enable_setting(), json!(if on { "on" } else { "off" }));
    if !crate::settings::from_environment() {
        crate::settings::save_project(pool, tenant, project, &change, None).await?;
    } else {
        crate::settings::save_local_project(pool, tenant, project, &change, None).await?;
    }
    Ok(())
}

fn install_value(r: &crate::connections::Resolved, name: &str) -> Option<String> {
    let s = |x: &Option<crate::connections::Secret>| {
        x.as_ref()
            .filter(|s| s.origin == crate::connections::Origin::Korestra)
            .map(|s| s.value.clone())
    };
    let p = |x: &Option<(String, crate::connections::Origin)>| {
        x.as_ref()
            .filter(|(_, o)| *o == crate::connections::Origin::Korestra)
            .map(|(v, _)| v.clone())
    };
    match name {
        "GITHUB_TOKEN" => s(&r.github_token),
        "ATLASSIAN_SITE" => p(&r.atlassian_site),
        "ATLASSIAN_EMAIL" => p(&r.atlassian_email),
        "ATLASSIAN_TOKEN" => s(&r.atlassian_token),
        "SLACK_BOT_TOKEN" => s(&r.slack_bot_token),
        "SLACK_USER_TOKEN" => s(&r.slack_user_token),
        "GOOGLE_DRIVE_SERVICE_ACCOUNT" => s(&r.google_drive.service_account),
        "GOOGLE_CHAT_SERVICE_ACCOUNT" => s(&r.google_chat.service_account),
        "GOOGLE_DRIVE_SUBJECT" => r.google_drive.subject.clone(),
        "GOOGLE_CHAT_SUBJECT" => r.google_chat.subject.clone(),
        other => r
            .more
            .get(other)
            .filter(|v| v.origin == crate::connections::Origin::Korestra)
            .map(|v| v.value.clone()),
    }
}

/// Every value of an install's login set in Korestra (Connectors page, a
/// sign-in), by connector and canonical name; OAuth tokens as their sealed
/// JSON. For the local→shared cutover.
pub fn install_values(
    r: &crate::connections::Resolved,
) -> Vec<(&'static str, &'static str, String)> {
    let mut out = Vec::new();
    for c in CONNECTORS {
        for f in token_fields(c) {
            if let Some(v) = install_value(r, f.name) {
                out.push((c.id, f.name, v));
            }
        }
        if let (Some(name), Some(tokens)) = (c.oauth_name(), r.oauth(c.id)) {
            if let Ok(json) = serde_json::to_string(tokens) {
                out.push((c.id, name, json));
            }
        }
    }
    out
}

#[derive(Debug, Default, serde::Deserialize)]
pub struct LoginUpdate {
    /// Values by canonical name; an empty string removes one.
    #[serde(default)]
    pub values: serde_json::Map<String, Value>,
}

/// `PUT /api/v1/connectors/{id}` — the installation's login.
/// `{"values": {"GITHUB_TOKEN": "…"}}`.
pub async fn put_own(
    State(state): State<AppState>,
    caller: Caller,
    Path(id): Path<String>,
    Json(body): Json<LoginUpdate>,
) -> Result<Json<Value>, ApiError> {
    let pool = crate::connections::pool(&state)?;
    let tenant = *caller.context.tenant_id.as_uuid();
    crate::connections::require_owner(&state, &caller).await?;
    let changed = crate::connections::apply_values(pool, tenant, &id, &body.values)
        .await
        .map_err(|e| bad_request(&e))?;
    Ok(Json(json!({"changed": changed})))
}

/// `DELETE /api/v1/connectors/{id}` — disconnect the installation's login
/// (a sign-in is revoked where the platform offers it).
pub async fn delete_own(
    State(state): State<AppState>,
    caller: Caller,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let c = connector(&id).ok_or_else(|| bad_request("unknown connector"))?;
    let pool = crate::connections::pool(&state)?;
    let tenant = *caller.context.tenant_id.as_uuid();
    crate::connections::require_owner(&state, &caller).await?;
    crate::connections::invalidate(tenant);
    let r = crate::connections::load(pool, tenant)
        .await
        .map_err(internal)?;
    if let Some(t) = r.oauth(c.id) {
        crate::connector_oauth::revoke(c, t).await;
    }
    crate::connections::remove(pool, tenant, c.id)
        .await
        .map_err(internal)?;
    crate::connector_oauth::forget(&crate::connector_oauth::For::Install { tenant }, c.id);
    Ok(Json(json!({"disconnected": c.id})))
}

/// `POST /api/v1/connectors/{id}/test` — one read with the installation's
/// login.
pub async fn test_own(
    State(state): State<AppState>,
    caller: Caller,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    connector(&id).ok_or_else(|| bad_request("unknown connector"))?;
    let tenant = *caller.context.tenant_id.as_uuid();
    crate::connections::require_owner(&state, &caller).await?;
    crate::connections::invalidate(tenant);
    let r = crate::connections::resolved_fresh(korestra_domain::TenantId::from_uuid(tenant)).await;
    Ok(Json(test_login(&r, &id).await))
}

#[derive(Debug, Default, serde::Deserialize)]
pub struct AppUpdate {
    pub client_id: Option<String>,
    pub client_secret: Option<String>,
}

/// `PUT /api/v1/connectors/apps/{platform}` — local mode: the owner's own
/// OAuth app for a platform.
pub async fn put_app(
    State(state): State<AppState>,
    caller: Caller,
    Path(platform): Path<String>,
    Json(body): Json<AppUpdate>,
) -> Result<Json<Value>, ApiError> {
    let tenant = crate::connections::require_owner(&state, &caller).await?;
    let pool = crate::connections::pool(&state)?;
    crate::connections::set_app(
        pool,
        tenant,
        &platform,
        body.client_id.as_deref(),
        body.client_secret.as_deref(),
    )
    .await
    .map_err(|e| bad_request(&e))?;
    Ok(Json(json!({"platform": platform})))
}

// ---------------------------------------------------------------------------
// HTTP: a project's connectors
// ---------------------------------------------------------------------------

/// `GET /api/v1/projects/{id}/connectors` — which connectors the project
/// uses, and (shared) the project's login.
pub async fn get_project(
    State(state): State<AppState>,
    caller: Caller,
    Path(id): Path<Uuid>,
) -> Result<Json<Value>, ApiError> {
    let project = ProjectId::from_uuid(id);
    // The project admin's.
    state
        .authorize(&caller, Some(project), Action::ManageProjectSettings)
        .await?;
    let editable = true;
    let pool = crate::connections::pool(&state)?;
    let tenant = *caller.context.tenant_id.as_uuid();
    // What is stored now: another process (the CLI, a worker) may have
    // changed it a moment ago.
    crate::settings::forget_project(tenant, id);
    let values = crate::settings::load_project(pool, tenant, id)
        .await
        .map_err(internal)?;
    let shared = state.shared.is_some();
    let login_of = if shared {
        project_resolved(pool, tenant, id).await.map_err(internal)?
    } else {
        crate::connections::invalidate(tenant);
        crate::connections::load(pool, tenant)
            .await
            .map_err(internal)?
    };
    let on = |name: String| values.get(&name).is_some_and(|v| v.trim() == "on");
    let connectors: Vec<Value> = CONNECTORS
        .iter()
        .map(|c| {
            let mut v = base_json(c);
            v["enabled"] = json!(on(c.enable_setting()));
            v["login"] = login_json(&login_of, c.id);
            v["login_holder"] = json!(if shared { "project" } else { "install" });
            if shared && editable {
                v["fields"] = fields_json(
                    c,
                    &|name| {
                        credential(name).and_then(|(_, n)| {
                            values
                                .get(n.project)
                                .filter(|v| !v.trim().is_empty())
                                .cloned()
                        })
                    },
                    "project",
                );
                v["sign_in"] = sign_in_json(c, None);
            }
            v
        })
        .collect();
    Ok(Json(json!({
        "project_id": id,
        "mode": if shared { "shared" } else { "local" },
        "editable": editable,
        "connectors": connectors,
    })))
}

#[derive(Debug, Default, serde::Deserialize)]
pub struct ProjectConnectorUpdate {
    pub enabled: Option<bool>,
    /// Shared mode: the project's login, by canonical name.
    #[serde(default)]
    pub values: serde_json::Map<String, Value>,
}

/// `PUT /api/v1/projects/{id}/connectors/{connector}` — turn it on or off,
/// and (shared) set the project's login.
pub async fn put_project(
    State(state): State<AppState>,
    caller: Caller,
    Path((id, cid)): Path<(Uuid, String)>,
    Json(body): Json<ProjectConnectorUpdate>,
) -> Result<Json<Value>, ApiError> {
    let project = ProjectId::from_uuid(id);
    state
        .authorize(&caller, Some(project), Action::ManageProjectSettings)
        .await?;
    let c = connector(&cid).ok_or_else(|| bad_request("unknown connector"))?;
    let pool = crate::connections::pool(&state)?;
    let tenant = *caller.context.tenant_id.as_uuid();
    let actor = match &caller.principal {
        CallerPrincipal::Human(p) => Some(*p.principal_id.as_uuid()),
        _ => None,
    };
    let mut switches = serde_json::Map::new();
    if let Some(on) = body.enabled {
        switches.insert(c.enable_setting(), json!(if on { "on" } else { "off" }));
    }
    if !switches.is_empty() {
        if state.shared.is_some() {
            crate::settings::save_project(pool, tenant, id, &switches, actor).await
        } else {
            crate::settings::save_local_project(pool, tenant, id, &switches, actor).await
        }
        .map_err(|e| bad_request(&e))?;
    }
    let mut changed: Vec<String> = switches.keys().cloned().collect();
    if !body.values.is_empty() {
        if state.shared.is_none() {
            return Err(bad_request(
                "local mode: the install's login is set on Connectors, for every project",
            ));
        }
        let checked = check_values(c.id, &body.values, "project").map_err(|e| bad_request(&e))?;
        check_addresses(&checked)
            .await
            .map_err(|e| bad_request(&e))?;
        for (name, value) in checked {
            let stored = credential(&name)
                .map(|(_, n)| n.project)
                .ok_or_else(|| bad_request("unknown field"))?;
            crate::settings::put_project_secret_or_value(
                pool,
                tenant,
                id,
                stored,
                value.as_deref(),
                actor,
            )
            .await
            .map_err(internal)?;
            changed.push(name);
        }
        crate::connector_oauth::forget(
            &crate::connector_oauth::For::Project {
                tenant,
                project: id,
            },
            c.id,
        );
        // Signing the project in means using it.
        if body.enabled.is_none() {
            enable(pool, tenant, id, &[c.id], actor)
                .await
                .map_err(|e| internal(e.to_string()))?;
        }
    }
    Ok(Json(json!({"changed": changed})))
}

/// `DELETE /api/v1/projects/{id}/connectors/{connector}/login` — shared
/// mode: forget the project's login (the connector stays on or off).
pub async fn delete_project_login(
    State(state): State<AppState>,
    caller: Caller,
    Path((id, cid)): Path<(Uuid, String)>,
) -> Result<Json<Value>, ApiError> {
    let project = ProjectId::from_uuid(id);
    state
        .authorize(&caller, Some(project), Action::ManageProjectSettings)
        .await?;
    if state.shared.is_none() {
        return Err(bad_request(
            "local mode: disconnect the install's login on Connectors",
        ));
    }
    let c = connector(&cid).ok_or_else(|| bad_request("unknown connector"))?;
    let pool = crate::connections::pool(&state)?;
    let tenant = *caller.context.tenant_id.as_uuid();
    let r = project_resolved(pool, tenant, id).await.map_err(internal)?;
    if let Some(t) = r.oauth(c.id) {
        crate::connector_oauth::revoke(c, t).await;
    }
    for n in cred_names(c) {
        crate::settings::put_project_secret_or_value(pool, tenant, id, n.project, None, None)
            .await
            .map_err(internal)?;
    }
    crate::connector_oauth::forget(
        &crate::connector_oauth::For::Project {
            tenant,
            project: id,
        },
        c.id,
    );
    Ok(Json(json!({"disconnected": c.id})))
}

/// `POST /api/v1/projects/{id}/connectors/{connector}/test` — one read with
/// the login the project's own runs use.
pub async fn test_project(
    State(state): State<AppState>,
    caller: Caller,
    Path((id, cid)): Path<(Uuid, String)>,
) -> Result<Json<Value>, ApiError> {
    let project = ProjectId::from_uuid(id);
    state
        .authorize(&caller, Some(project), Action::ManageProjectSettings)
        .await?;
    connector(&cid).ok_or_else(|| bad_request("unknown connector"))?;
    let pool = crate::connections::pool(&state)?;
    let tenant = *caller.context.tenant_id.as_uuid();
    let tid = korestra_domain::TenantId::from_uuid(tenant);
    let r = if state.shared.is_none() {
        crate::connections::invalidate(tenant);
        crate::connections::resolved_fresh(tid).await
    } else {
        let mut values = crate::settings::load_project(pool, tenant, id)
            .await
            .map_err(internal)?;
        for c in CONNECTORS {
            values.insert(c.enable_setting(), "on".into());
        }
        let scope = crate::settings::login_scope(tenant, id, values, pool.clone());
        crate::settings::scoped(scope, async {
            crate::connections::resolved_fresh(tid).await
        })
        .await
    };
    Ok(Json(test_login(&r, &cid).await))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_connector_names_its_kinds_tools_and_logins_once() {
        let mut ids = BTreeSet::new();
        let mut names = BTreeSet::new();
        for c in CONNECTORS {
            assert!(ids.insert(c.id), "{} twice", c.id);
            assert!(!c.kinds.is_empty() && !c.tool_groups.is_empty(), "{}", c.id);
            for n in c.names {
                assert!(names.insert(n.canonical), "{} twice", n.canonical);
            }
            for f in c.token_fields {
                assert!(
                    c.names.iter().any(|n| n.canonical == f.name),
                    "{}: field {} is one of its credentials",
                    c.id,
                    f.name
                );
            }
            for g in c.tool_groups {
                assert!(
                    crate::tool_catalog::GROUPS.iter().any(|(id, _)| id == g),
                    "{}: tool group {g}",
                    c.id
                );
            }
        }
        assert_eq!(of_kind("Confluence").unwrap().id, "atlassian");
        assert_eq!(
            credential("SLACK_USER_TOKEN").unwrap().1.project,
            "SLACK_PROJECT_USER_TOKEN"
        );
    }
}
