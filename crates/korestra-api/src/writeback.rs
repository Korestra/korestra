// SPDX-License-Identifier: Apache-2.0
//! Approved write-back.
//! The model drafts. The person edits the card and presses Apply. One write,
//! then a read of what was written. A failure is not tried again.

use serde_json::{json, Value};
use sqlx::PgPool;
use uuid::Uuid;

pub const KINDS: &[&str] = &[
    "create_jira_issue",
    "create_google_doc",
    "send_slack_message",
];

pub fn is_write(kind: &str) -> bool {
    KINDS.contains(&kind)
}

fn field(payload: &Value, key: &str) -> String {
    payload
        .get(key)
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string()
}

fn need(payload: &Value, key: &str) -> Result<String, String> {
    let v = field(payload, key);
    if v.is_empty() {
        Err(format!("{key} is required"))
    } else {
        Ok(v)
    }
}

pub fn summary(kind: &str, payload: &Value) -> String {
    match kind {
        "create_jira_issue" => format!(
            "Create Jira issue {}: {}",
            field(payload, "project_key"),
            field(payload, "summary")
        ),
        "create_google_doc" => format!("Create a Google Doc: {}", field(payload, "title")),
        "send_slack_message" => format!("Send a Slack message to {}", field(payload, "channel")),
        other => other.to_string(),
    }
}

/// The draft the model proposed, or why it is not one of the three writes.
pub fn draft(kind: &str, args: &Value) -> Result<Value, String> {
    let take = |k: &str| {
        args.get(k)
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string()
    };
    let payload = match kind {
        "create_jira_issue" => json!({
            "project_key": take("project_key"),
            "summary": take("summary"),
            "description": take("description"),
        }),
        "create_google_doc" => json!({
            "folder": take("folder"),
            "title": take("title"),
            "body": take("body"),
        }),
        "send_slack_message" => json!({
            "channel": take("channel"),
            "text": take("text"),
        }),
        other => {
            return Err(format!(
                "{other} is not a write {product_name} will draft",
                product_name = korestra_domain::PRODUCT
            ))
        }
    };
    match kind {
        "create_jira_issue" => {
            need(&payload, "project_key")?;
            need(&payload, "summary")?;
        }
        "create_google_doc" => {
            need(&payload, "folder")?;
            need(&payload, "title")?;
        }
        "send_slack_message" => {
            need(&payload, "channel")?;
            need(&payload, "text")?;
        }
        _ => {}
    }
    Ok(payload)
}

/// Merge the person's edits into a proposed draft. Only the known text fields.
pub fn merge_edit(kind: &str, payload: &Value, edit: &Value) -> Result<Value, String> {
    let mut next = payload.clone();
    let keys: &[&str] = match kind {
        "create_jira_issue" => &["project_key", "summary", "description"],
        "create_google_doc" => &["folder", "title", "body"],
        "send_slack_message" => &["channel", "text"],
        other => return Err(format!("{other} has no draft to edit")),
    };
    if let Some(obj) = edit.as_object() {
        for (k, v) in obj {
            if keys.contains(&k.as_str()) {
                let text = v.as_str().unwrap_or("").trim();
                next[k] = json!(text);
            }
        }
    }
    draft_ok(kind, &next)?;
    Ok(next)
}

fn draft_ok(kind: &str, payload: &Value) -> Result<(), String> {
    match kind {
        "create_jira_issue" => {
            need(payload, "project_key")?;
            need(payload, "summary")?;
        }
        "create_google_doc" => {
            need(payload, "folder")?;
            need(payload, "title")?;
        }
        "send_slack_message" => {
            need(payload, "channel")?;
            need(payload, "text")?;
        }
        _ => return Err("not a write".into()),
    }
    Ok(())
}

async fn linked(
    pool: &PgPool,
    tenant: Uuid,
    project: Uuid,
    provider: &str,
    container: &str,
) -> Result<bool, String> {
    sqlx::query_scalar(
        "SELECT EXISTS (
            SELECT 1 FROM project_links
             WHERE tenant_id = $1 AND project_id = $2 AND provider = $3 AND container = $4
         )",
    )
    .bind(tenant)
    .bind(project)
    .bind(provider)
    .bind(container)
    .fetch_one(pool)
    .await
    .map_err(|e| e.to_string())
}

fn site_url(site: &str) -> String {
    let site = site.trim().trim_end_matches('/');
    if site.starts_with("http://") || site.starts_with("https://") {
        site.to_string()
    } else {
        format!("https://{site}")
    }
}

fn loopback(url: &str) -> bool {
    let Ok(u) = reqwest::Url::parse(url) else {
        return false;
    };
    matches!(u.scheme(), "http" | "https")
        && matches!(
            u.host_str(),
            Some("127.0.0.1") | Some("localhost") | Some("[::1]") | Some("::1")
        )
}

/// A loopback stand-in a test stored on the project. The settings page does
/// not offer these names, and anything that is not loopback is ignored.
async fn loopback_base(pool: &PgPool, tenant: Uuid, project: Uuid, name: &str) -> Option<String> {
    let value: Option<String> = sqlx::query_scalar(
        "SELECT value FROM project_settings
          WHERE tenant_id = $1 AND project_id = $2 AND name = $3",
    )
    .bind(tenant)
    .bind(project)
    .bind(name)
    .fetch_optional(pool)
    .await
    .ok()
    .flatten();
    value
        .filter(|v| loopback(v))
        .map(|v| v.trim_end_matches('/').to_string())
}

fn writeback_http(allow_private: bool) -> Result<reqwest::Client, String> {
    let mut builder = reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(10))
        .timeout(std::time::Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::none())
        .dns_resolver(std::sync::Arc::new(korestra_exec::web::GuardedResolver {
            allow_private,
        }));
    if !allow_private {
        builder = builder.no_proxy();
    }
    builder.build().map_err(|e| e.to_string())
}

async fn exchange(
    post_url: &str,
    get_url: &str,
    auth: &str,
    body: &Value,
    content_type: Option<&str>,
    allow_private: bool,
) -> Result<String, String> {
    let client = writeback_http(allow_private)?;
    let mut req = client
        .post(post_url)
        .header("Authorization", auth)
        .header("Accept", "application/json");
    req = if let Some(ct) = content_type {
        req.header("Content-Type", ct).body(body.to_string())
    } else {
        req.json(body)
    };
    let sent = req
        .send()
        .await
        .map_err(|e| format!("the write did not connect: {e}"))?;
    let status = sent.status();
    let text = sent.text().await.unwrap_or_default();
    if !status.is_success() {
        return Err(format!(
            "the write was refused ({status}): {}",
            text.chars().take(500).collect::<String>()
        ));
    }
    let created: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
    let read = client
        .get(
            get_url.replace(
                "{created}",
                created["key"]
                    .as_str()
                    .or(created["id"].as_str())
                    .unwrap_or(""),
            ),
        )
        .header("Authorization", auth)
        .header("Accept", "application/json")
        .send()
        .await
        .map_err(|e| format!("written, but the read-back did not connect: {e}"))?;
    let read_status = read.status();
    let read_text = read.text().await.unwrap_or_default();
    if !read_status.is_success() {
        return Err(format!(
            "written, but the read-back was refused ({read_status}): {}",
            read_text.chars().take(300).collect::<String>()
        ));
    }
    Ok(read_back_line("created", &read_text))
}

/// Apply one draft. One POST, then one read. The caller has already claimed
/// the card, so a failure here is not tried again.
pub async fn perform(
    pool: &PgPool,
    tenant: Uuid,
    project: Uuid,
    kind: &str,
    payload: &Value,
) -> Result<String, String> {
    draft_ok(kind, payload)?;
    match kind {
        "create_jira_issue" => jira(pool, tenant, project, payload).await,
        "create_google_doc" => doc(pool, tenant, project, payload).await,
        "send_slack_message" => slack(pool, tenant, project, payload).await,
        other => Err(format!(
            "{other} is not a write {product_name} applies",
            product_name = korestra_domain::PRODUCT
        )),
    }
}

async fn project_setting(pool: &PgPool, tenant: Uuid, project: Uuid, name: &str) -> Option<String> {
    sqlx::query_scalar(
        "SELECT value FROM project_settings
          WHERE tenant_id = $1 AND project_id = $2 AND name = $3 AND value <> ''",
    )
    .bind(tenant)
    .bind(project)
    .bind(name)
    .fetch_optional(pool)
    .await
    .ok()
    .flatten()
}

async fn jira(
    pool: &PgPool,
    tenant: Uuid,
    project: Uuid,
    payload: &Value,
) -> Result<String, String> {
    let key = need(payload, "project_key")?;
    if !linked(pool, tenant, project, "jira", &key).await? {
        return Err(format!("{key} is not a Jira project this project links"));
    }
    let (base, auth) = if let (Some(site), Some(email), Some(token)) = (
        project_setting(pool, tenant, project, "ATLASSIAN_SITE").await,
        project_setting(pool, tenant, project, "ATLASSIAN_EMAIL").await,
        project_setting(pool, tenant, project, "ATLASSIAN_TOKEN").await,
    ) {
        (
            site_url(&site),
            format!(
                "Basic {}",
                base64::Engine::encode(
                    &base64::engine::general_purpose::STANDARD,
                    format!("{email}:{token}"),
                )
            ),
        )
    } else {
        let resolved = crate::connections::load(pool, tenant).await?;
        match resolved.atlassian() {
            Some(crate::connections::AtlassianAccess::Basic { site, email, token }) => (
                site,
                format!(
                    "Basic {}",
                    base64::Engine::encode(
                        &base64::engine::general_purpose::STANDARD,
                        format!("{email}:{token}"),
                    )
                ),
            ),
            Some(crate::connections::AtlassianAccess::Bearer {
                cloud_id, token, ..
            }) => (
                format!("https://api.atlassian.com/ex/jira/{cloud_id}"),
                format!("Bearer {token}"),
            ),
            None => return Err("no Atlassian site is connected".into()),
        }
    };
    let description = field(payload, "description");
    let body = json!({
        "fields": {
            "project": {"key": key},
            "summary": need(payload, "summary")?,
            "issuetype": {"name": "Task"},
            "description": {
                "type": "doc", "version": 1,
                "content": [{"type": "paragraph", "content": [{"type": "text", "text": description}]}]
            }
        }
    });
    let allow_private = loopback(&base) || crate::settings::private_addresses_allowed();
    let post = format!("{base}/rest/api/3/issue");
    let get = format!("{base}/rest/api/3/issue/{{created}}?fields=summary,description");
    exchange(&post, &get, &auth, &body, None, allow_private).await
}

async fn doc(
    pool: &PgPool,
    tenant: Uuid,
    project: Uuid,
    payload: &Value,
) -> Result<String, String> {
    let folder = need(payload, "folder")?;
    if !linked(pool, tenant, project, "google_drive", &folder).await? {
        return Err(format!("{folder} is not a Drive folder this project links"));
    }
    let token = google_token()?;
    let loopback_override = loopback_base(pool, tenant, project, "KORESTRA_GOOGLE_API_BASE").await;
    let allow_private = loopback_override.is_some();
    let base = loopback_override.unwrap_or_else(|| "https://www.googleapis.com".into());
    let body = json!({
        "name": need(payload, "title")?,
        "mimeType": "application/vnd.google-apps.document",
        "parents": [folder],
        "description": field(payload, "body"),
    });
    let auth = format!("Bearer {token}");
    let post = format!("{base}/drive/v3/files?supportsAllDrives=true");
    let get =
        format!("{base}/drive/v3/files/{{created}}?fields=id,name,parents&supportsAllDrives=true");
    exchange(&post, &get, &auth, &body, None, allow_private).await
}

fn google_token() -> Result<String, String> {
    let raw = crate::settings::var("GOOGLE_DRIVE_OAUTH")
        .ok_or_else(|| "no Google Drive login is connected".to_string())?;
    if let Ok(v) = serde_json::from_str::<Value>(&raw) {
        if let Some(t) = v.get("access_token").and_then(|t| t.as_str()) {
            if !t.is_empty() {
                return Ok(t.to_string());
            }
        }
    }
    if !raw.trim().is_empty() && !raw.trim().starts_with('{') {
        return Ok(raw);
    }
    Err("the Google login has no access token to create a Doc with".into())
}

async fn slack(
    pool: &PgPool,
    tenant: Uuid,
    project: Uuid,
    payload: &Value,
) -> Result<String, String> {
    let channel = need(payload, "channel")?;
    if !linked(pool, tenant, project, "slack", &channel).await? {
        return Err(format!(
            "{channel} is not a Slack channel this project links"
        ));
    }
    let token = crate::settings::var("SLACK_USER_TOKEN")
        .or_else(|| crate::settings::var("SLACK_BOT_TOKEN"))
        .ok_or_else(|| "no Slack token is connected".to_string())?;
    let loopback_override = loopback_base(pool, tenant, project, "KORESTRA_SLACK_API_BASE").await;
    let allow_private = loopback_override.is_some() || crate::settings::private_addresses_allowed();
    let base = loopback_override
        .or_else(|| crate::settings::var("SLACK_URL"))
        .unwrap_or_else(|| "https://slack.com".into());
    let base = base.trim_end_matches('/').to_string();
    let body = json!({"channel": channel, "text": need(payload, "text")?});
    let auth = format!("Bearer {token}");
    let post = format!("{base}/api/chat.postMessage");
    let get = format!("{base}/api/conversations.history?channel={channel}&limit=1");
    let client = writeback_http(allow_private)?;
    let sent = client
        .post(&post)
        .header("Authorization", &auth)
        .json(&body)
        .send()
        .await
        .map_err(|e| format!("the write did not connect: {e}"))?;
    let status = sent.status();
    let text = sent.text().await.unwrap_or_default();
    if !status.is_success() {
        return Err(format!(
            "the write was refused ({status}): {}",
            text.chars().take(500).collect::<String>()
        ));
    }
    let created: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
    if created.get("ok").and_then(|v| v.as_bool()) == Some(false) {
        return Err(format!(
            "Slack refused the message: {}",
            created
                .get("error")
                .and_then(|v| v.as_str())
                .unwrap_or("unknown")
        ));
    }
    let read = client
        .get(&get)
        .header("Authorization", &auth)
        .send()
        .await
        .map_err(|e| format!("sent, but the read-back did not connect: {e}"))?;
    let read_text = read.text().await.unwrap_or_default();
    Ok(read_back_line("sent", &read_text))
}

/// What the read after a write found, in words: the Jira key and summary,
/// the document's name, the message's text — not the system's whole answer.
fn read_back_line(done: &str, read_text: &str) -> String {
    let Ok(v) = serde_json::from_str::<Value>(read_text) else {
        return format!(
            "{done}; read back: {}",
            read_text.chars().take(300).collect::<String>()
        );
    };
    let text = v["fields"]["summary"]
        .as_str()
        .or(v["messages"][0]["text"].as_str())
        .or(v["name"].as_str())
        .or(v["title"].as_str());
    let key = v["key"]
        .as_str()
        .map(|k| format!(" {k}"))
        .unwrap_or_default();
    match text {
        Some(t) => format!(
            "{done}{key}; read back: “{}”",
            t.chars().take(300).collect::<String>()
        ),
        None => format!(
            "{done}{key}; read back: {}",
            read_text.chars().take(300).collect::<String>()
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::read_back_line;

    /// Shared-mode e2e: the card showed Slack's whole JSON
    /// answer (bot profile, icons…) as "read back".
    #[test]
    fn what_was_read_back_is_said_in_words() {
        let slack = r#"{"ok":true,"messages":[{"user":"U1","type":"message","ts":"1.2","text":"Pilot amendment needed","bot_profile":{"icons":{"image_36":"x"}}}]}"#;
        assert_eq!(
            read_back_line("sent", slack),
            "sent; read back: “Pilot amendment needed”"
        );
        let jira = r#"{"id":"10023","key":"PLAT-27","fields":{"summary":"Confirm the amendment"}}"#;
        assert_eq!(
            read_back_line("created", jira),
            "created PLAT-27; read back: “Confirm the amendment”"
        );
        let doc = r#"{"id":"1abc","name":"Pilot notes","parents":["f1"]}"#;
        assert_eq!(
            read_back_line("created", doc),
            "created; read back: “Pilot notes”"
        );
        assert_eq!(
            read_back_line("sent", "not json"),
            "sent; read back: not json"
        );
    }
}
