// SPDX-License-Identifier: Apache-2.0
//! Discovery covers Google Drive and Google Chat,
//! with a stand-in Google that answers anything asked:
//!
//! * a project with Drive and Chat turned on gets the same pass as the other
//!   connectors: its name searched, what is found stored for the agent to
//!   judge, hits inside the links counted first;
//! * Chat is searched in named spaces only — never a direct message or a
//!   group chat; a message counts only when it holds the term;
//! * the per-tool status is on the project's discovery view.

use std::sync::Mutex;

use async_trait::async_trait;
use korestra_api::live::{DriveRead, GithubTree, LiveConversation, LiveDoc, LiveHit, LiveMessage};
use korestra_connector_google::{ChatMessage, ChatQuery, ChatSpace, DriveFile, DOCUMENT, FOLDER};
use serde_json::json;

#[path = "support/chat_fixture.rs"]
mod chat_fixture;
#[path = "../../korestra-storage/tests/pg_retrieval_harness.rs"]
mod harness;
use chat_fixture::*;

#[derive(Default)]
struct Google {
    calls: Mutex<Vec<String>>,
}

impl Google {
    fn log(&self, c: String) {
        self.calls.lock().unwrap().push(c);
    }
}

fn file(id: &str, parent: &str, mime: &str) -> DriveFile {
    DriveFile {
        id: id.into(),
        name: format!("{id} name"),
        mime_type: mime.into(),
        modified_time: "2026-10-01T10:00:00Z".into(),
        parents: vec![parent.into()],
        last_modified_by: Some("Raj".into()),
        ..Default::default()
    }
}

fn space(id: &str, kind: &str) -> ChatSpace {
    ChatSpace {
        name: format!("spaces/{id}"),
        display_name: if kind == "SPACE" {
            format!("{id} room")
        } else {
            String::new()
        },
        space_type: kind.into(),
        ..Default::default()
    }
}

#[async_trait]
impl korestra_api::live::LiveSources for Google {
    fn available(&self, provider: &str) -> bool {
        provider.starts_with("google_")
    }
    async fn github_tree(&self, _: &str) -> Result<GithubTree, String> {
        Err("no".into())
    }
    async fn github_file(&self, _: &str, _: &str, _: &str) -> Result<String, String> {
        Err("no".into())
    }
    async fn github_search_code(&self, _: &str, _: &str) -> Result<Vec<String>, String> {
        Err("no".into())
    }
    async fn github_commits(
        &self,
        _: &str,
        _: usize,
    ) -> Result<Vec<korestra_api::live::LiveCommit>, String> {
        Err("no".into())
    }
    async fn confluence_search(&self, _: &[String], _: &str) -> Result<Vec<LiveHit>, String> {
        Err("no".into())
    }
    async fn confluence_page(&self, _: &str) -> Result<LiveDoc, String> {
        Err("no".into())
    }
    async fn jira_search(&self, _: &[String], _: &str) -> Result<Vec<LiveHit>, String> {
        Err("no".into())
    }
    async fn jira_issue(&self, _: &str) -> Result<LiveDoc, String> {
        Err("no".into())
    }
    async fn slack_history(
        &self,
        _: &str,
        _: usize,
        _: Option<&str>,
        _: bool,
    ) -> Result<(Vec<LiveMessage>, Option<String>), String> {
        Err("no".into())
    }
    async fn slack_thread(
        &self,
        _: &str,
        _: &str,
        _: Option<&str>,
        _: bool,
    ) -> Result<(Vec<LiveMessage>, Option<String>), String> {
        Err("no".into())
    }
    async fn slack_kind(&self, _: &str, _: bool) -> Result<String, String> {
        Err("no".into())
    }
    async fn slack_conversations(&self, _: bool) -> Result<Vec<LiveConversation>, String> {
        Err("no".into())
    }
    async fn slack_search(
        &self,
        _: &str,
        _: usize,
    ) -> Result<korestra_api::live::LiveSlackSearch, String> {
        Err("no".into())
    }
    async fn slack_users(
        &self,
        _: bool,
    ) -> Result<std::collections::BTreeMap<String, String>, String> {
        Err("no".into())
    }
    async fn drive_search(
        &self,
        query: &str,
        _: Option<&str>,
        _: Option<&str>,
    ) -> Result<(Vec<DriveFile>, Option<String>), String> {
        self.log(format!("drive_search {query}"));
        Ok((
            vec![
                file("doc1", "sub1", DOCUMENT),
                file("out1", "elsewhere", DOCUMENT),
            ],
            None,
        ))
    }
    async fn drive_children(
        &self,
        folder: &str,
        _: Option<&str>,
    ) -> Result<(Vec<DriveFile>, Option<String>), String> {
        self.log(format!("drive_children {folder}"));
        Ok((vec![file("sub1", folder, FOLDER)], None))
    }
    async fn drive_read(&self, id: &str) -> Result<DriveRead, String> {
        self.log(format!("drive_read {id}"));
        Ok(DriveRead {
            file: file(id, "sub1", DOCUMENT),
            text: "DRIVE-LIVE-MARKER The kiln starts in March.".into(),
            note: None,
            comments: vec![korestra_connector_google::DriveComment {
                author: "Bo".into(),
                content: "Is March firm?".into(),
                created_time: "2026-10-02T09:00:00Z".into(),
                resolved: false,
                quoted: None,
                replies: vec![],
            }],
            revisions: vec![],
            sheets: vec![],
            media: None,
        })
    }
    async fn drive_under(&self, id: &str, roots: &[String]) -> Result<bool, String> {
        // fold1 ⊃ sub1 ⊃ doc1; out1 is elsewhere.
        let chain: &[&str] = match id {
            "doc1" => &["doc1", "sub1", "fold1"],
            "sub1" => &["sub1", "fold1"],
            "fold1" => &["fold1"],
            _ => &[id_static(id)],
        };
        Ok(chain.iter().any(|c| roots.iter().any(|r| r == c)))
    }
    async fn gchat_spaces(&self) -> Result<Vec<ChatSpace>, String> {
        Ok(vec![
            space("S1", "SPACE"),
            space("S2", "SPACE"),
            space("D1", "DIRECT_MESSAGE"),
        ])
    }
    async fn gchat_space(&self, id: &str) -> Result<ChatSpace, String> {
        Ok(space(
            id,
            if id.starts_with('D') {
                "DIRECT_MESSAGE"
            } else {
                "SPACE"
            },
        ))
    }
    async fn gchat_messages(
        &self,
        id: &str,
        _: &ChatQuery,
    ) -> Result<(Vec<ChatMessage>, Option<String>), String> {
        self.log(format!("gchat_messages {id}"));
        Ok((
            vec![ChatMessage {
                name: format!("spaces/{id}/messages/m1"),
                sender: "Raj".into(),
                create_time: "2026-10-02T09:00:00Z".into(),
                text: format!("CHAT-LIVE-MARKER-{id} kiln trial moved to April"),
                thread: format!("spaces/{id}/threads/t1"),
                ..Default::default()
            }],
            Some("older".into()),
        ))
    }
}

fn id_static(_: &str) -> &'static str {
    "unknown"
}

async fn google_sources(f: &Fixture) {
    for (provider, config) in [
        ("google_drive", json!({"items": ["fold1"]})),
        ("google_chat", json!({"spaces": ["S1"]})),
    ] {
        sqlx::query(
            "INSERT INTO sources (tenant_id,project_id,id,provider,name,account,config,created_at,updated_at)
             VALUES ($1,$2,$3,$4,$4,'acct',$5,NOW(),NOW())",
        )
        .bind(f.ctx.tenant_id.as_uuid())
        .bind(f.project.as_uuid())
        .bind(uuid::Uuid::new_v4())
        .bind(provider)
        .bind(config)
        .execute(&f.pg.pool)
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn discovery_searches_drive_and_chat_inside_the_links_first() {
    let f = fixture().await;
    google_sources(&f).await;
    sqlx::query("UPDATE projects SET name = 'Kiln' WHERE id = $1")
        .bind(f.project.as_uuid())
        .execute(&f.pg.pool)
        .await
        .unwrap();
    let google = Google::default();
    let reports = korestra_api::references::search_references(
        &f.pg.pool,
        &f.state.evidence,
        &google,
        None,
        f.ctx,
        *f.project.as_uuid(),
        korestra_api::references::ReferenceSettings {
            every: chrono::Duration::minutes(60),
            per_provider: 10,
        },
    )
    .await
    .unwrap();
    let by = |p: &str| {
        reports
            .iter()
            .find(|r| r.provider == p)
            .unwrap_or_else(|| panic!("{p} in {reports:?}"))
            .clone()
    };
    let drive = by("google_drive");
    assert!(
        drive.error.is_none() && drive.skipped.is_none(),
        "{drive:?}"
    );
    assert_eq!(drive.terms, vec!["Kiln".to_string()]);
    assert_eq!((drive.found, drive.in_links), (2, 1), "{drive:?}");
    let chat = by("google_chat");
    assert!(chat.error.is_none() && chat.skipped.is_none(), "{chat:?}");
    assert_eq!(
        (chat.found, chat.in_links),
        (2, 1),
        "S1 and S2, S1 linked: {chat:?}"
    );
    let calls = google.calls.lock().unwrap().clone();
    assert!(
        calls.contains(&"drive_search Kiln".to_string()),
        "{calls:?}"
    );
    assert!(
        !calls.iter().any(|c| c == "gchat_messages D1"),
        "a direct message is never searched: {calls:?}"
    );

    // Stored for the agent to judge, like any other find.
    let stored: Vec<String> = sqlx::query_scalar(
        "SELECT metadata->>'provider' FROM source_revisions
          WHERE tenant_id = $1 AND project_id = $2 AND metadata->>'found_by' = 'reference_search'
          ORDER BY 1",
    )
    .bind(f.ctx.tenant_id.as_uuid())
    .bind(f.project.as_uuid())
    .fetch_all(&f.pg.pool)
    .await
    .unwrap();
    assert_eq!(
        stored,
        vec!["google_chat", "google_chat", "google_drive", "google_drive"],
        "{stored:?}"
    );

    // The project page shows each tool's status.
    let (status, view) = call(
        &f.state,
        "GET",
        &format!("/api/v1/projects/{}/discovery", f.project.as_uuid()),
        None,
    )
    .await;
    assert_eq!(status.as_u16(), 200, "{view}");
    let tools: Vec<&str> = view["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["provider"].as_str().unwrap())
        .collect();
    assert!(
        tools.contains(&"google_drive") && tools.contains(&"google_chat"),
        "{tools:?}"
    );

    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}
