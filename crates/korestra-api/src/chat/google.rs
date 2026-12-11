// SPDX-License-Identifier: Apache-2.0
//! Google Drive and Google Chat read tools.
//!
//! Read-only, through `LiveSources`. Inside the links a Drive read is a
//! linked file, or anything in a linked folder or below it (checked by
//! walking the item's parents); a Chat read is a linked space, or only the
//! linked threads of it. A Chat direct message or group chat is private:
//! read only in a turn of the person whose Google login reads it — never with
//! the project's login, a service account, or by the project agent.

use korestra_connector_google::{ChatMessage, ChatQuery, ChatSpace, DriveFile};
use serde_json::{json, Value};
use uuid::Uuid;

use super::{plural, text_window, truncate_chars, Agent, LiveRecord};
use crate::live::{DriveRead, LiveSources, GCHAT_PAGE};

type ToolOut = Result<(String, Value), String>;

/// A date or a time, as Google's filters take it (RFC 3339).
fn rfc3339(since: &str) -> Option<String> {
    let s = since.trim();
    if s.is_empty() {
        return None;
    }
    if chrono::DateTime::parse_from_rfc3339(s).is_ok() {
        return Some(s.to_string());
    }
    chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d")
        .ok()
        .map(|d| format!("{}T00:00:00Z", d.format("%Y-%m-%d")))
}

fn day(t: &str) -> &str {
    t.get(..10).unwrap_or(t)
}

fn file_json(f: &DriveFile) -> Value {
    let mut v = json!({
        "id": f.id, "name": f.name, "kind": f.kind(), "changed": day(&f.modified_time),
    });
    if let Some(by) = &f.last_modified_by {
        v["changed_by"] = json!(by);
    }
    if f.is_folder() {
        v["folder"] = json!(true);
    }
    v
}

/// What a file read shows the model and keeps: its text, then its comments
/// and history.
fn drive_text(read: &DriveRead) -> String {
    let f = &read.file;
    let mut out = format!("{} ({})\n", f.name, f.kind());
    let mut about = Vec::new();
    if !f.owners.is_empty() {
        about.push(format!("owned by {}", f.owners.join(", ")));
    }
    if let Some(by) = &f.last_modified_by {
        about.push(format!("last changed by {by} on {}", day(&f.modified_time)));
    } else if !f.modified_time.is_empty() {
        about.push(format!("last changed on {}", day(&f.modified_time)));
    }
    if !about.is_empty() {
        out.push_str(&about.join("; "));
        out.push('\n');
    }
    if !f.description.is_empty() {
        out.push_str(&format!("Description: {}\n", f.description));
    }
    out.push('\n');
    if read.text.trim().is_empty() {
        out.push_str(&format!(
            "[no text: {}]\n",
            read.note.as_deref().unwrap_or("the file holds none")
        ));
    } else {
        out.push_str(read.text.trim_end());
        out.push('\n');
        if let Some(n) = &read.note {
            out.push_str(&format!("[{n}]\n"));
        }
    }
    if !read.comments.is_empty() {
        out.push_str("\nComments:\n");
        for c in &read.comments {
            let on = c
                .quoted
                .as_deref()
                .map(|q| format!(" on \"{}\"", truncate_chars(q, 200)))
                .unwrap_or_default();
            let resolved = if c.resolved { " (resolved)" } else { "" };
            out.push_str(&format!(
                "- {} on {}{on}{resolved}: {}\n",
                c.author,
                day(&c.created_time),
                c.content
            ));
            for (who, said, at) in &c.replies {
                out.push_str(&format!("  - reply by {who} on {}: {said}\n", day(at)));
            }
        }
    }
    if let Some(last) = read.revisions.last() {
        out.push_str(&format!(
            "\nRevisions: {} (latest on {}{})\n",
            read.revisions.len(),
            day(&last.modified_time),
            last.by
                .as_deref()
                .map(|b| format!(" by {b}"))
                .unwrap_or_default()
        ));
    }
    out
}

fn drive_record(read: &DriveRead) -> Value {
    let f = &read.file;
    json!({
        "kind": "google_drive_file",
        "id": f.id,
        "name": f.name,
        "title": f.name,
        "mime_type": f.mime_type,
        "file_kind": f.kind(),
        "web_view_link": f.web_view_link,
        "owners": f.owners,
        "last_modified_by": f.last_modified_by,
        "modified_time": f.modified_time,
        "created_time": f.created_time,
        "parents": f.parents,
        "text": read.text,
        "note": read.note,
        "comments": read.comments,
        "revisions": read.revisions,
    })
}

/// A Drive id from what a read is given — an id, or a Drive or Docs link —
/// and what to pass to Drive: `id`, or `id/resourceKey` when the link
/// carries one (an older shared link needs it).
pub(crate) fn drive_target(raw: &str) -> (String, String) {
    let raw = raw.trim();
    let plain = || (raw.to_string(), raw.to_string());
    let Ok(url) = reqwest::Url::parse(raw) else {
        return plain();
    };
    let host = url.host_str().unwrap_or("").to_ascii_lowercase();
    if !(host == "drive.google.com" || host == "docs.google.com") {
        return plain();
    }
    let segs: Vec<String> = url
        .path_segments()
        .map(|s| s.map(String::from).collect())
        .unwrap_or_default();
    let id = segs
        .iter()
        .position(|s| s == "d" || s == "folders")
        .and_then(|i| segs.get(i + 1).cloned())
        .or_else(|| {
            url.query_pairs()
                .find(|(k, _)| k == "id")
                .map(|(_, v)| v.to_string())
        })
        .filter(|id| !id.is_empty());
    let Some(id) = id else {
        return plain();
    };
    match url
        .query_pairs()
        .find(|(k, _)| k == "resourcekey")
        .map(|(_, v)| v.to_string())
    {
        Some(key) => (id.clone(), format!("{id}/{key}")),
        None => (id.clone(), id),
    }
}

impl<'a> Agent<'_, 'a> {
    /// The source a read of `provider` is cited under: the project's inside
    /// its links, the person's beyond them.
    fn google_source(&self, provider: &str, inside: bool) -> Option<Uuid> {
        let project = self
            .sources
            .iter()
            .find(|s| s.provider == provider && !s.own)
            .map(|s| s.id);
        let own = self
            .sources
            .iter()
            .find(|s| s.provider == provider && s.own)
            .map(|s| s.id);
        if inside {
            project.or(own)
        } else {
            own.or(project)
        }
    }

    /// Whether a Drive file or folder may be read: anything looking
    /// everywhere or with the login of the person asking; inside the links a linked
    /// item, or anything under a linked folder.
    async fn drive_allowed(&self, live: &dyn LiveSources, id: &str) -> Result<Uuid, String> {
        let roots = self.all_containers("google_drive");
        let inside = roots.iter().any(|r| r == id)
            || (!roots.is_empty() && live.drive_under(id, &roots).await?);
        if inside || self.wide_for("google_drive") {
            return self
                .google_source("google_drive", inside)
                .ok_or_else(|| "Google Drive is not one of this project's sources".to_string());
        }
        Err(format!(
            "{id} is outside this project's linked Google Drive folders and files ({})",
            roots.join(", ")
        ))
    }

    pub(super) async fn drive_search(&mut self, query: &str, since: &str, page: &str) -> ToolOut {
        let live = self
            .live_for("google_drive")
            .ok_or("Google Drive is not available")?;
        let since = rfc3339(since);
        let (files, next) = live
            .drive_search(
                query,
                since.as_deref(),
                Some(page).filter(|p| !p.is_empty()),
            )
            .await?;
        let roots = self.all_containers("google_drive");
        let mut found = Vec::new();
        for f in files {
            let inside = self.wide_for("google_drive")
                || roots.contains(&f.id)
                || f.parents.iter().any(|p| roots.contains(p))
                || live.drive_under(&f.id, &roots).await.unwrap_or(false);
            if inside {
                found.push(file_json(&f));
            }
        }
        let n = found.len();
        let mut out = json!({"files": found});
        if let Some(next) = next {
            out["more"] = json!({"query": query, "page": next});
        }
        Ok((format!("{n} file{}", plural(n)), out))
    }

    pub(super) async fn drive_list_folder(&mut self, id: &str, page: &str) -> ToolOut {
        if id.is_empty() {
            return Err("a folder id is required".into());
        }
        let live = self
            .live_for("google_drive")
            .ok_or("Google Drive is not available")?;
        let (folder, passed) = drive_target(id);
        let id = folder.as_str();
        self.drive_allowed(live, id).await?;
        self.looked.push(("drive_folder", id.to_string()));
        let (files, next) = live
            .drive_children(&passed, Some(page).filter(|p| !p.is_empty()))
            .await?;
        let n = files.len();
        let mut out =
            json!({"folder": id, "items": files.iter().map(file_json).collect::<Vec<_>>()});
        if let Some(next) = next {
            out["more"] = json!({"id": id, "page": next});
        }
        Ok((format!("{n} item{}", plural(n)), out))
    }

    pub(super) async fn drive_read_file(
        &mut self,
        id: &str,
        offset: usize,
        sheet: &str,
        row: Option<usize>,
        query: &str,
    ) -> ToolOut {
        if id.is_empty() {
            return Err("a file id is required".into());
        }
        let live = self
            .live_for("google_drive")
            .ok_or("Google Drive is not available")?;
        let (file, passed) = drive_target(id);
        let id = file.as_str();
        let source = self.drive_allowed(live, id).await?;
        let read = live.drive_read(&passed).await?;
        let text = Self::safe(&drive_text(&read))
            .ok_or_else(|| format!("{id} was withheld: it looks like it holds a credential"))?;
        let chars = text.chars().count();
        let item = self.live_item(
            format!("google_drive:{id}"),
            source,
            format!("drive › {}", read.file.name),
            &read.text,
            "google_drive",
        );
        let changed = self.keep_record(
            &item,
            LiveRecord {
                provider: "google_drive".into(),
                source,
                key: format!("google_drive:{id}"),
                version: if read.file.modified_time.is_empty() {
                    super::sha_of(&text)
                } else {
                    read.file.modified_time.clone()
                },
                title: read.file.name.clone(),
                record: drive_record(&read),
                shown: text.clone(),
            },
        );
        if !read.sheets.is_empty() {
            let sliced = crate::sheets::slice(&read.sheets, sheet, row, query)?;
            let citation = sliced["citation"].as_str().unwrap_or("").to_string();
            let mut out = json!({
                "id": item, "name": read.file.name, "kind": read.file.kind(),
                "spreadsheet": sliced,
            });
            if let Some(c) = changed {
                out["changed_since_earlier_read"] = json!(c);
            }
            return Ok((citation, out));
        }
        let (shown, part, next) = text_window(&text, offset);
        let mut out = json!({
            "id": item, "name": read.file.name, "kind": read.file.kind(),
            "part": part, "text": shown,
        });
        // A picture, a recording, a video or a scan: shown to a model that
        // takes it, or why not.
        if let Some((kind, media_type, bytes)) = read.media.clone() {
            match self.give_media(super::source_files::MediaInput {
                id: &item,
                name: &read.file.name,
                kind: Some(kind),
                media_type,
                bytes,
                from_source: true,
                note: read.note.as_deref(),
            }) {
                Ok(given) => out["shown"] = given["note"].clone(),
                Err(why) => out["not_shown"] = json!(why),
            }
        }
        if let Some(next) = next {
            out["more"] = json!({"id": id, "offset": next});
        }
        if let Some(c) = changed {
            out["changed_since_earlier_read"] = json!(c);
        }
        Ok((format!("{chars} characters"), out))
    }

    /// Chat direct messages and group chats are read only in a person's
    /// turn with their Google login.
    fn gchat_private_ok(&self) -> bool {
        !self.dms_switch && crate::settings::connector_is_own("google_chat")
    }

    /// Who may read a space: a linked one (or any, looking everywhere), and
    /// a private one only as above. Returns the source it is cited under.
    async fn gchat_access(
        &mut self,
        live: &dyn LiveSources,
        space: &str,
    ) -> Result<(Uuid, ChatSpace), String> {
        let id = space
            .trim()
            .trim_start_matches("spaces/")
            .split('/')
            .next()
            .unwrap_or("")
            .to_string();
        if id.is_empty() {
            return Err("a space id is required".into());
        }
        let found = live.gchat_space(&id).await?;
        let linked_space = self
            .all_containers("google_chat")
            .iter()
            .any(|c| c.eq_ignore_ascii_case(&id));
        // A space linked only by threads is not linked past them.
        let whole = linked_space && self.scopes.gchat_threads(&id).is_none();
        let source = self
            .google_source("google_chat", whole && !found.is_private())
            .ok_or("Google Chat is not one of this project's sources")?;
        if found.is_private() {
            if !self.gchat_private_ok() {
                return Err(
                    "Google Chat direct messages and group chats are private: they are read only \
                     in a chat of the person whose Google login reads them"
                        .into(),
                );
            }
            return Ok((source, found));
        }
        let linked = self
            .all_containers("google_chat")
            .iter()
            .any(|c| c.eq_ignore_ascii_case(&id));
        if !linked && !self.wide_for("google_chat") {
            return Err(format!(
                "space {id} is not one of this project's Google Chat spaces ({})",
                self.all_containers("google_chat").join(", ")
            ));
        }
        Ok((source, found))
    }

    pub(super) async fn gchat_list_spaces(&mut self, filter: &str) -> ToolOut {
        let live = self
            .live_for("google_chat")
            .ok_or("Google Chat is not available")?;
        let linked = self.all_containers("google_chat");
        let private_ok = self.gchat_private_ok();
        let wide = self.wide_for("google_chat");
        let filter = filter.trim().to_lowercase();
        let spaces: Vec<Value> = live
            .gchat_spaces()
            .await?
            .into_iter()
            .filter(|s| {
                if s.is_private() {
                    private_ok
                } else {
                    wide || linked.iter().any(|c| c.eq_ignore_ascii_case(s.id()))
                }
            })
            .filter(|s| filter.is_empty() || s.display_name.to_lowercase().contains(&filter))
            .map(|s| {
                json!({
                    "space": s.id(),
                    "name": if s.display_name.is_empty() { "(direct message)".to_string() } else { s.display_name.clone() },
                    "kind": match s.space_type.as_str() {
                        "DIRECT_MESSAGE" => "direct message",
                        "GROUP_CHAT" => "group chat",
                        _ => "space",
                    },
                    "last_active": day(&s.last_active),
                })
            })
            .collect();
        let n = spaces.len();
        Ok((format!("{n} space{}", plural(n)), json!({"spaces": spaces})))
    }

    /// One message as an L item, kept as the agent would keep it.
    fn gchat_item(&mut self, source: Uuid, space: &ChatSpace, m: &ChatMessage) -> Option<Value> {
        // A message that is only a file or an image still says something.
        let mut said = m.text.clone();
        for name in &m.attachments {
            if !said.is_empty() {
                said.push('\n');
            }
            said.push_str(&format!("[file: {name}]"));
        }
        let text = Self::safe(&said)?;
        if text.trim().is_empty() {
            return None;
        }
        let space_id = space.id().to_string();
        let name = if space.display_name.is_empty() {
            space_id.clone()
        } else {
            space.display_name.clone()
        };
        let key = format!("google_chat:{space_id}:{}", m.id());
        let id = self.live_item(
            key.clone(),
            source,
            format!("chat › {name} › {}", day(&m.create_time)),
            &text,
            "google_chat",
        );
        let changed = self.keep_record(
            &id,
            LiveRecord {
                provider: "google_chat".into(),
                source,
                key,
                version: if m.last_update_time.is_empty() {
                    m.create_time.clone()
                } else {
                    m.last_update_time.clone()
                },
                title: format!("{name} {}", m.create_time),
                record: json!({
                    "kind": "google_chat_message",
                    "space": space_id, "space_name": name, "space_type": space.space_type,
                    "id": m.id(), "name": m.name, "sender": m.sender, "sender_id": m.sender_id,
                    "create_time": m.create_time, "last_update_time": m.last_update_time,
                    "thread": m.thread_id(), "thread_reply": m.thread_reply,
                    "attachments": m.attachments, "text": text,
                }),
                shown: text.clone(),
            },
        );
        let mut item = json!({
            "id": id, "sender": m.sender, "time": m.create_time,
            "thread": m.thread_id(), "text": text,
        });
        if !m.attachments.is_empty() {
            item["attachments"] = json!(m.attachments);
        }
        let (files, images, drive) = super::source_files::google_chat_files(&m.files);
        self.note_images("google_chat", &id, &images, false);
        if let Some(listed) = self.note_files("google_chat", &id, source, &files, false) {
            item["files"] = listed;
        }
        if !drive.is_empty() {
            item["drive_files"] = json!(drive);
        }
        if let Some(c) = changed {
            item["changed_since_earlier_read"] = json!(c);
        }
        Some(item)
    }

    pub(super) async fn gchat_read_space(
        &mut self,
        space: &str,
        query: &str,
        since: &str,
        before: &str,
        limit: usize,
    ) -> ToolOut {
        let live = self
            .live_for("google_chat")
            .ok_or("Google Chat is not available")?;
        let (source, found) = self.gchat_access(live, space).await?;
        self.looked.push(("gchat_space", found.id().to_string()));
        let threads = (!self.wide_for("google_chat"))
            .then(|| self.scopes.gchat_threads(found.id()).cloned())
            .flatten();
        let words: Vec<String> = query.split_whitespace().map(|w| w.to_lowercase()).collect();
        let limit = limit.clamp(1, GCHAT_PAGE);
        let mut page = Some(before.to_string()).filter(|b| !b.is_empty());
        let mut items = Vec::new();
        let mut next = None;
        // Chat has no search: a query reads up to five pages for matches.
        let pages = if words.is_empty() { 1 } else { 5 };
        for _ in 0..pages {
            let (messages, more) = live
                .gchat_messages(
                    found.id(),
                    &ChatQuery {
                        page_size: limit,
                        page: page.clone(),
                        after: rfc3339(since),
                        ..Default::default()
                    },
                )
                .await?;
            for m in &messages {
                if threads.as_ref().is_some_and(|t| !t.contains(m.thread_id())) {
                    continue;
                }
                let lower = m.text.to_lowercase();
                if !words.iter().all(|w| lower.contains(w)) {
                    continue;
                }
                if let Some(item) = self.gchat_item(source, &found, m) {
                    items.push(item);
                }
            }
            next = more;
            if items.len() >= limit || next.is_none() {
                break;
            }
            page = next.clone();
        }
        let n = items.len();
        let mut out = json!({
            "space": found.id(), "name": found.display_name, "messages": items,
        });
        if let Some(threads) = threads {
            out["only_threads"] = json!(threads);
        }
        if let Some(next) = next {
            out["more"] = json!({"space": found.id(), "before": next});
        }
        Ok((format!("{n} message{}", plural(n)), out))
    }

    pub(super) async fn gchat_read_thread(
        &mut self,
        space: &str,
        thread: &str,
        page: &str,
    ) -> ToolOut {
        let thread = thread.trim().rsplit('/').next().unwrap_or("").to_string();
        if thread.is_empty() {
            return Err("a thread id is required".into());
        }
        let live = self
            .live_for("google_chat")
            .ok_or("Google Chat is not available")?;
        let (source, found) = self.gchat_access(live, space).await?;
        let linked_thread = !found.is_private()
            && self
                .scopes
                .gchat_threads(found.id())
                .is_some_and(|t| t.contains(&thread));
        let source = linked_thread
            .then(|| self.google_source("google_chat", true))
            .flatten()
            .unwrap_or(source);
        if !self.wide_for("google_chat") {
            if let Some(threads) = self.scopes.gchat_threads(found.id()) {
                if !threads.contains(&thread) {
                    return Err(format!(
                        "thread {thread} is outside the linked thread(s) of space {}",
                        found.id()
                    ));
                }
            }
        }
        let (messages, next) = live
            .gchat_messages(
                found.id(),
                &ChatQuery {
                    page_size: GCHAT_PAGE,
                    page: Some(page.to_string()).filter(|p| !p.is_empty()),
                    thread: Some(thread.clone()),
                    oldest_first: true,
                    ..Default::default()
                },
            )
            .await?;
        let items: Vec<Value> = messages
            .iter()
            .filter_map(|m| self.gchat_item(source, &found, m))
            .collect();
        let n = items.len();
        let mut out = json!({
            "space": found.id(), "name": found.display_name, "thread": thread, "messages": items,
        });
        if let Some(next) = next {
            out["more"] = json!({"space": found.id(), "thread": thread, "page": next});
        }
        Ok((format!("{n} message{}", plural(n)), out))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_drive_link_names_its_file_and_resource_key() {
        assert_eq!(
            drive_target(
                "https://drive.google.com/file/d/0BwctY/view?usp=drive_link&resourcekey=0-vHN"
            ),
            ("0BwctY".to_string(), "0BwctY/0-vHN".to_string())
        );
        assert_eq!(
            drive_target("https://docs.google.com/document/d/1abc/edit"),
            ("1abc".to_string(), "1abc".to_string())
        );
        assert_eq!(
            drive_target("https://drive.google.com/drive/folders/9fold"),
            ("9fold".to_string(), "9fold".to_string())
        );
        assert_eq!(
            drive_target(" 1plain "),
            ("1plain".to_string(), "1plain".to_string())
        );
    }

    #[test]
    fn a_date_becomes_a_time_google_filters_take() {
        assert_eq!(
            rfc3339("2026-01-31").as_deref(),
            Some("2026-01-31T00:00:00Z")
        );
        assert_eq!(
            rfc3339("2026-01-31T10:00:00+02:00").as_deref(),
            Some("2026-01-31T10:00:00+02:00")
        );
        assert_eq!(rfc3339("last week"), None);
    }

    #[test]
    fn a_file_read_shows_its_text_comments_and_history() {
        let read = DriveRead {
            file: DriveFile {
                id: "1".into(),
                name: "Kiln plan".into(),
                mime_type: korestra_connector_google::DOCUMENT.into(),
                modified_time: "2026-10-01T10:00:00Z".into(),
                owners: vec!["Ann".into()],
                last_modified_by: Some("Raj".into()),
                ..Default::default()
            },
            text: "The kiln starts in March.".into(),
            note: None,
            comments: vec![korestra_connector_google::DriveComment {
                author: "Bo".into(),
                content: "Is March firm?".into(),
                created_time: "2026-10-02T09:00:00Z".into(),
                resolved: true,
                quoted: Some("starts in March".into()),
                replies: vec![("Ann".into(), "Yes".into(), "2026-10-02T10:00:00Z".into())],
            }],
            revisions: vec![korestra_connector_google::DriveRevision {
                id: "9".into(),
                modified_time: "2026-10-01T10:00:00Z".into(),
                by: Some("Raj".into()),
            }],
            sheets: vec![],
            media: None,
        };
        let t = drive_text(&read);
        assert!(t.starts_with(
            "Kiln plan (Google Doc)\nowned by Ann; last changed by Raj on 2026-10-01"
        ));
        assert!(t.contains("The kiln starts in March."));
        assert!(t.contains("- Bo on 2026-10-02 on \"starts in March\" (resolved): Is March firm?"));
        assert!(t.contains("  - reply by Ann on 2026-10-02: Yes"));
        assert!(t.contains("Revisions: 1 (latest on 2026-10-01 by Raj)"));
        assert_eq!(drive_record(&read)["kind"], "google_drive_file");
    }
}
