// SPDX-License-Identifier: Apache-2.0
//! Google Drive and Google Chat for Korestra:
//! a client from a connector's login, and what a test says.

use korestra_connector_google::{Endpoints, GoogleClient, ServiceAccountKey};

use crate::connections::GoogleLogin;

/// Where Google is: the real APIs, or a stand-in (`KORESTRA_GOOGLE_API`, tests).
pub fn endpoints() -> Endpoints {
    match korestra_domain::environment::var("KORESTRA_GOOGLE_API")
        .ok()
        .filter(|b| !b.trim().is_empty())
    {
        Some(base) => Endpoints::at(&base),
        None => Endpoints::default(),
    }
}

/// The read-only scopes a service account asks for, per connector.
pub fn scopes(connector: &str) -> &'static [&'static str] {
    match connector {
        "google_chat" => &[
            korestra_connector_google::CHAT_SPACES_READONLY,
            korestra_connector_google::CHAT_MESSAGES_READONLY,
        ],
        _ => &[korestra_connector_google::DRIVE_READONLY],
    }
}

/// A client for `connector` with its login: a sign-in's access token (fresh
/// — the caller refreshed it), else the service account's key.
pub fn client(connector: &str, login: &GoogleLogin) -> Result<GoogleClient, String> {
    if let Some(o) = &login.oauth {
        return GoogleClient::with_token(o.access_token.clone(), endpoints())
            .map_err(|e| e.to_string());
    }
    let key = login
        .service_account
        .as_ref()
        .ok_or("Google is not connected (sign in with Google, or a service account key)")?;
    let text = key.value.trim();
    // A path to the key file is accepted too (`korestra connector set`).
    let json = if text.starts_with('{') {
        text.to_string()
    } else {
        std::fs::read_to_string(text).map_err(|e| format!("the service account key file: {e}"))?
    };
    let key = ServiceAccountKey::parse(&json).map_err(|e| e.to_string())?;
    if connector == "google_chat" && login.subject.is_none() {
        return Err(
            "Google Chat with a service account needs a Workspace user to act as (domain-wide \
             delegation): a Chat app alone cannot list a space's messages"
                .into(),
        );
    }
    GoogleClient::with_service_account(key, login.subject.clone(), scopes(connector), endpoints())
        .map_err(|e| e.to_string())
}

/// One read, as the connector reads: who the login is.
pub async fn test_login(connector: &str, login: &GoogleLogin) -> Result<String, String> {
    let google = client(connector, login)?;
    match connector {
        "google_chat" => {
            let (spaces, more) = google.chat_spaces(None).await.map_err(|e| e.to_string())?;
            Ok(format!(
                "Google Chat answered: {}{} space{} visible",
                spaces.len(),
                if more.is_some() { "+" } else { "" },
                if spaces.len() == 1 { "" } else { "s" }
            ))
        }
        _ => {
            let who = google.drive_about().await.map_err(|e| e.to_string())?;
            Ok(format!("Google Drive answered as {who}"))
        }
    }
}
