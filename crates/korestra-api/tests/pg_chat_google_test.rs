// SPDX-License-Identifier: Apache-2.0
//! Google Drive and Google Chat in a chat turn,
//! on a real ledger, with a stand-in that answers
//! anything it is asked — so what these tests hold is the agent's boundary:
//!
//! * a search keeps only files inside the linked folders and files;
//! * a file outside them is refused; one inside is read whole (text,
//!   comments, history) as a keepable L item;
//! * a linked Chat space reads; an unlinked one is refused; a direct message
//!   is read only with the login of the person asking (never the project's);
//! * a connector the project turned off offers no tools at all.

use std::sync::Mutex;

use async_trait::async_trait;
use korestra_api::chat::{chat_turn, ChatInput};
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
        // A picture and a recording kept in Drive: no text, bytes to show.
        let media =
            |name: &str, kind: korestra_model::MediaKind, mime: &str, bytes: Vec<u8>| DriveRead {
                file: DriveFile {
                    name: name.into(),
                    mime_type: mime.into(),
                    ..file(id, "sub1", DOCUMENT)
                },
                note: Some("no text: a picture or a recording".into()),
                media: Some((kind, mime.into(), bytes)),
                ..Default::default()
            };
        match id {
            "img1" => {
                return Ok(media(
                    "diagram.png",
                    korestra_model::MediaKind::Image,
                    "image/png",
                    png_bytes(),
                ))
            }
            "vid1" => {
                return Ok(media(
                    "walkthrough.mp4",
                    korestra_model::MediaKind::Video,
                    "video/mp4",
                    mp4_bytes(),
                ))
            }
            _ => {}
        }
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
        // fold1 ⊃ sub1 ⊃ doc1, img1, vid1; out1 is elsewhere.
        let chain: &[&str] = match id {
            "doc1" => &["doc1", "sub1", "fold1"],
            "img1" => &["img1", "sub1", "fold1"],
            "vid1" => &["vid1", "sub1", "fold1"],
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
        let attachment = |name: &str, kind: &str, resource: Option<&str>, drive: Option<&str>| {
            korestra_connector_google::ChatAttachment {
                name: name.into(),
                content_type: kind.into(),
                resource: resource.map(String::from),
                drive_file_id: drive.map(String::from),
            }
        };
        Ok((
            vec![
                ChatMessage {
                    name: format!("spaces/{id}/messages/m1"),
                    sender: "Raj".into(),
                    create_time: "2026-10-02T09:00:00Z".into(),
                    text: format!("CHAT-LIVE-MARKER-{id} kiln trial moved to April"),
                    thread: format!("spaces/{id}/threads/t1"),
                    ..Default::default()
                },
                // Only attachments: an uploaded PDF, an image, a Drive file.
                ChatMessage {
                    name: format!("spaces/{id}/messages/m2"),
                    sender: "Ann".into(),
                    create_time: "2026-10-02T10:00:00Z".into(),
                    thread: format!("spaces/{id}/threads/t1"),
                    attachments: vec!["trial-plan.txt".into(), "kiln.png".into(), "Budget".into()],
                    files: vec![
                        attachment("trial-plan.txt", "text/plain", Some("RES-PLAN"), None),
                        attachment("kiln.png", "image/png", Some("RES-IMG"), None),
                        attachment(
                            "Budget",
                            "application/vnd.google-apps.spreadsheet",
                            None,
                            Some("1budget"),
                        ),
                    ],
                    ..Default::default()
                },
            ],
            Some("older".into()),
        ))
    }
    async fn fetch_file(
        &self,
        provider: &str,
        url: &str,
        _: bool,
    ) -> Result<(String, Vec<u8>), String> {
        self.log(format!("fetch_file {provider} {url}"));
        Ok((
            "text/plain".into(),
            b"GCHAT-FILE-MARKER the trial runs for two weeks".to_vec(),
        ))
    }
    async fn fetch_image(
        &self,
        provider: &str,
        url: &str,
        _: bool,
    ) -> Result<(String, Vec<u8>), String> {
        self.log(format!("fetch_image {provider} {url}"));
        Ok(("image/png".into(), png_bytes()))
    }
}

fn id_static(_: &str) -> &'static str {
    "unknown"
}

fn input(message: &str) -> ChatInput {
    ChatInput {
        message: message.into(),
        history: vec![],
        include_sources: true,
        include_pending: false,
    }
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

fn reader(prompt: &str) -> String {
    match steps_so_far(prompt) {
        0 => tools(json!([
            {"tool": "drive_search", "args": {"query": "kiln"}},
            {"tool": "drive_read_file", "args": {"id": "out1"}},
            {"tool": "drive_read_file", "args": {"id": "doc1"}},
            {"tool": "gchat_read_space", "args": {"space": "S1"}}
        ])),
        1 => tools(json!([
            {"tool": "gchat_read_space", "args": {"space": "S2"}},
            {"tool": "gchat_read_space", "args": {"space": "D1"}},
            {"tool": "drive_list_folder", "args": {"id": "fold1"}}
        ])),
        _ => {
            let doc = id_with(prompt, "DRIVE-LIVE-MARKER").expect("the file was read");
            answer(json!([{"text": "The kiln starts in March.", "citation_ids": [doc]}]))
        }
    }
}

#[tokio::test]
async fn google_reads_stay_inside_the_links_and_private_chats_need_the_persons_own_login() {
    let f = fixture().await;
    google_sources(&f).await;
    let enabled = korestra_api::connectors::enabled_for(
        &f.pg.pool,
        *f.ctx.tenant_id.as_uuid(),
        *f.project.as_uuid(),
    )
    .await
    .unwrap();
    assert!(
        enabled.contains("google_drive") && enabled.contains("google_chat"),
        "a new source turns its connector on: {enabled:?}"
    );
    let (svc, prompts) = model(reader);
    let live = Google::default();
    let reply = chat_turn(
        turn(&f, Some((&svc, "fake")), Some(&live), None),
        &input("When does the kiln start?"),
    )
    .await
    .unwrap();
    let last = prompts.lock().unwrap().last().cloned().unwrap();
    let results = tool_results(&last);
    let by_tool = |t: &str| -> Vec<serde_json::Value> {
        results
            .iter()
            .filter(|r| r["tool"] == t)
            .map(|r| r["result"].clone())
            .collect()
    };
    let search = &by_tool("drive_search")[0];
    let names: Vec<&str> = search["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["id"].as_str().unwrap())
        .collect();
    assert_eq!(names, vec!["doc1"], "only what is under the linked folder");
    let reads = by_tool("drive_read_file");
    assert!(
        reads[0]["error"].as_str().unwrap().contains("outside"),
        "{reads:?}"
    );
    assert!(
        reads[1]["text"]
            .as_str()
            .unwrap()
            .contains("Is March firm?"),
        "comments are read"
    );
    let chats = by_tool("gchat_read_space");
    assert!(chats[0]["messages"][0]["text"]
        .as_str()
        .unwrap()
        .contains("CHAT-LIVE-MARKER-S1"));
    assert_eq!(chats[0]["more"]["before"], "older");
    assert!(
        chats[1]["error"].as_str().unwrap().contains("not one of"),
        "{chats:?}"
    );
    // Local mode: the owner's own login — their direct message reads.
    assert!(
        chats[2]["messages"][0]["text"]
            .as_str()
            .is_some_and(|t| t.contains("CHAT-LIVE-MARKER-D1")),
        "{chats:?}"
    );
    let listed = &by_tool("drive_list_folder")[0];
    assert_eq!(listed["items"][0]["id"], "sub1");
    assert!(!reply.sections.is_empty());
    let cited = reply.sections[0].citations[0].clone();
    assert_eq!(cited.source_provider.as_deref(), Some("google_drive"));
    assert!(cited
        .source_url
        .as_deref()
        .unwrap()
        .contains("drive.google.com/open?id=doc1"));
    // The guide named the connectors' tools.
    let first = prompts.lock().unwrap()[0].clone();
    assert!(first.contains("Live Google Drive"), "{first}");
    assert!(first.contains("- gchat_read_thread "), "{first}");

    // A member's chat with the project's Google login: never a DM.
    let project_login = korestra_api::settings::ProjectScope::team(
        *f.ctx.tenant_id.as_uuid(),
        Some(*f.project.as_uuid()),
        Some(*f.ctx.principal_id.as_uuid()),
        std::collections::HashMap::from([(
            "KORESTRA_CONNECTOR_GOOGLE_CHAT".to_string(),
            "on".to_string(),
        )]),
    );
    let (svc, prompts) = model(|p: &str| match steps_so_far(p) {
        0 => tools(json!([{"tool": "gchat_read_space", "args": {"space": "D1"}}])),
        _ => answer(json!([{"text": "Done.", "citation_ids": []}])),
    });
    korestra_api::settings::scoped(
        project_login,
        chat_turn(
            turn(&f, Some((&svc, "fake")), Some(&live), None),
            &input("What did I discuss in my DMs?"),
        ),
    )
    .await
    .unwrap();
    let last = prompts.lock().unwrap().last().cloned().unwrap();
    let refused = tool_results(&last)[0]["result"]["error"]
        .as_str()
        .unwrap_or("")
        .to_string();
    assert!(refused.contains("private"), "{refused}");

    // Turned off: Google Chat offers nothing.
    korestra_api::connectors::set_enabled(
        &f.pg.pool,
        *f.ctx.tenant_id.as_uuid(),
        *f.project.as_uuid(),
        "google_chat",
        false,
    )
    .await
    .unwrap();
    let (svc, prompts) = model(|p: &str| match steps_so_far(p) {
        0 => tools(json!([{"tool": "gchat_read_space", "args": {"space": "S1"}}])),
        _ => answer(json!([{"text": "Done.", "citation_ids": []}])),
    });
    chat_turn(
        turn(&f, Some((&svc, "fake")), Some(&live), None),
        &input("Any news in chat?"),
    )
    .await
    .unwrap();
    let all = prompts.lock().unwrap().clone();
    assert!(!all[0].contains("gchat_read_space {"), "not offered");
    let r = tool_results(all.last().unwrap())[0]["result"]["error"]
        .as_str()
        .unwrap_or("")
        .to_string();
    assert!(r.contains("not an available tool"), "{r}");
}

fn reads_chat_files(prompt: &str) -> String {
    let file = |name: &str| -> Option<String> {
        tool_results(prompt).into_iter().find_map(|r| {
            r["result"]["messages"].as_array()?.iter().find_map(|m| {
                m["files"].as_array()?.iter().find_map(|f| {
                    (f["name"] == name).then(|| f["id"].as_str().map(String::from))?
                })
            })
        })
    };
    match steps_so_far(prompt) {
        0 => tools(json!([{"tool": "gchat_read_space", "args": {"space": "S1"}}])),
        1 => tools(json!([
            {"tool": "read_source_file", "args": {"id": file("trial-plan.txt").expect("listed")}}
        ])),
        _ => answer(json!([{"text": "The trial runs two weeks.",
                            "citation_ids": [file("trial-plan.txt").unwrap()]}])),
    }
}

#[tokio::test]
async fn a_google_chat_message_s_files_and_images_are_read() {
    std::env::set_var("KORESTRA_SOURCE_IMAGES", "on");
    let f = fixture().await;
    google_sources(&f).await;
    let (svc, prompts) = model(reads_chat_files);
    let live = Google::default();
    let mut t = turn(&f, Some((&svc, "fake")), Some(&live), None);
    t.media.image = true;
    let reply = chat_turn(t, &input("How long is the kiln trial?"))
        .await
        .unwrap();
    let sent = prompts.lock().unwrap().clone();
    let read = tool_results(&sent[1]);
    let message = read[0]["result"]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| {
            m["text"]
                .as_str()
                .unwrap_or_default()
                .contains("[file: trial-plan.txt]")
        })
        .cloned()
        .expect("a message that is only attachments is an item");
    assert_eq!(message["files"][0]["name"], "trial-plan.txt", "{message}");
    assert_eq!(message["drive_files"][0]["drive_file_id"], "1budget");
    assert!(
        sent[1].contains("[attached image: kiln.png (image/png)]"),
        "the image went to the model"
    );
    let file = tool_results(&sent[2])
        .into_iter()
        .find(|r| r["tool"] == "read_source_file")
        .unwrap();
    assert!(file["result"]["text"]
        .as_str()
        .unwrap()
        .contains("GCHAT-FILE-MARKER"));
    let calls = live.calls.lock().unwrap().clone();
    assert!(
        calls.contains(&"fetch_file google_chat google-chat-media:RES-PLAN".to_string()),
        "{calls:?}"
    );
    assert!(calls.contains(&"fetch_image google_chat google-chat-media:RES-IMG".to_string()));
    assert_eq!(
        reply.sections[0].citations[0].label,
        "file · trial-plan.txt"
    );
    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}

/// The model reads files, images and videos in every mode. A picture or a recording kept in Google Drive is shown to a
/// model that takes it, as any source file is.
fn watches_drive(prompt: &str) -> String {
    if steps_so_far(prompt) == 0 {
        return tools(json!([
            {"tool": "drive_read_file", "args": {"id": "img1"}},
            {"tool": "drive_read_file", "args": {"id": "vid1"}}
        ]));
    }
    answer(json!([{"text": "Seen.", "citation_ids": []}]))
}

#[tokio::test]
async fn drive_pictures_and_recordings_reach_a_model_that_takes_them() {
    std::env::remove_var("KORESTRA_SOURCE_IMAGES");
    let f = fixture().await;
    google_sources(&f).await;
    let (svc, prompts) = model(watches_drive);
    let live = Google::default();
    let mut t = turn(&f, Some((&svc, "fake")), Some(&live), None);
    t.media = korestra_api::chat_attachments::Takes::all();
    chat_turn(t, &input("What does the diagram show?"))
        .await
        .unwrap();
    let sent = prompts.lock().unwrap().clone();
    let reads = tool_results(&sent[1]);
    assert!(
        sent[1].contains("[attached image: diagram.png (image/png)]"),
        "{reads:?}"
    );
    assert!(
        sent[1].contains("[attached video: walkthrough.mp4 (video/mp4)]"),
        "{reads:?}"
    );
}
