// SPDX-License-Identifier: Apache-2.0
//! Files attached in sources:
//! a read lists the files of what it returned, each an `L`
//! item; `read_source_file` downloads one from its provider's own hosts with
//! the credential that read the item and reads it as a chat attachment is
//! read — its text in pages, or the parts about a query; an image, a scan, a
//! recording or a video goes to a model that takes it.

use std::collections::BTreeMap;

use base64::Engine as _;
use korestra_model::{MediaKind, MediaPart};
use serde_json::{json, Value};
use uuid::Uuid;

use super::{truncate_chars, Agent, LiveRecord};
use crate::live::{LiveFile, GOOGLE_CHAT_MEDIA};

pub(super) const READ_SOURCE_FILE_TOOL: &str = "- read_source_file {\"id\": \"L… of a file listed under an item's \\\"files\\\"\", \"offset\": 0, \"query\": \"words (optional)\", \"path\": \"a file inside a zip (optional)\"}: a file attached to what you read (a Slack message, a Jira issue, a Confluence page, a GitHub issue or pull request, a Google Chat message) — its text from \"offset\" (follow \"more\" to the end), or with \"query\" only the parts about those words; PDF, Word, PowerPoint, spreadsheets, text and zip are read; an image, scan, recording or video is shown to you when you can take it. Cite it by its id.\n";

/// A file a read listed, by its `L` id.
#[derive(Debug, Clone)]
pub(crate) struct SourceFile {
    pub provider: &'static str,
    /// The item it is attached to (its `L` id).
    pub of: String,
    pub source: Uuid,
    pub file: LiveFile,
    pub as_user: bool,
}

/// Parameters for handing non-text media to the model.
pub(crate) struct MediaInput<'a> {
    pub(crate) id: &'a str,
    pub(crate) name: &'a str,
    pub(crate) kind: Option<MediaKind>,
    pub(crate) media_type: String,
    pub(crate) bytes: Vec<u8>,
    pub(crate) from_source: bool,
    pub(crate) note: Option<&'a str>,
}

/// A file read this turn: what came out of it, and its bytes when they are
/// needed again (a zip's entries, media for the model).
#[derive(Debug, Clone)]
pub(crate) struct ReadFile {
    pub name: String,
    pub media_type: String,
    pub kind: korestra_attachments::Kind,
    pub text: Option<String>,
    pub note: Option<String>,
    pub bytes: Option<Vec<u8>>,
    pub model_bytes: Option<(Vec<u8>, String)>,
    pub scanned: bool,
}

/// The files GitHub text links: `github.com/user-attachments/files/…` and
/// a repository's `…/files/<n>/<name>` (images are found by
/// [`super::images::github_images_in`]).
pub fn github_files_in(text: &str) -> Vec<LiveFile> {
    let mut out: Vec<LiveFile> = Vec::new();
    for (at, _) in text.match_indices("https://github.com/") {
        let rest = &text[at..];
        let end = rest
            .find(|c: char| c.is_whitespace() || matches!(c, ')' | ']' | '"' | '\'' | '<' | '>'))
            .unwrap_or(rest.len());
        let url = rest[..end].trim_end_matches(['.', ',', ';', ':']);
        let segs: Vec<&str> = url["https://github.com/".len()..].split('/').collect();
        let is_file = matches!(segs.as_slice(), ["user-attachments", "files", id, name, ..] if !id.is_empty() && !name.is_empty())
            || matches!(segs.as_slice(), [_, _, "files", id, name, ..] if id.chars().all(|c| c.is_ascii_digit()) && !name.is_empty());
        if !is_file || out.iter().any(|f| f.url == url) {
            continue;
        }
        let name = segs.last().copied().unwrap_or("file");
        out.push(LiveFile {
            url: url.to_string(),
            name: percent_decode(name),
            media_type: None,
            size: None,
        });
    }
    out
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(b) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
                out.push(b);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// A Google Chat message's attachments: uploaded ones as files to read and
/// images, a Drive one named with its Drive id.
pub(crate) fn google_chat_files(
    files: &[korestra_connector_google::ChatAttachment],
) -> (Vec<LiveFile>, Vec<crate::live::LiveImage>, Vec<Value>) {
    let mut out = Vec::new();
    let mut images = Vec::new();
    let mut drive = Vec::new();
    for f in files {
        if let Some(id) = &f.drive_file_id {
            drive.push(json!({"name": f.name, "drive_file_id": id,
                              "note": "a Drive file: read it with drive_read_file"}));
            continue;
        }
        let Some(resource) = &f.resource else {
            continue;
        };
        let url = format!("{GOOGLE_CHAT_MEDIA}{resource}");
        let kind = f.content_type.to_ascii_lowercase();
        if kind.starts_with("image/") && !kind.starts_with("image/svg") {
            images.push(crate::live::LiveImage {
                url,
                name: f.name.clone(),
                media_type: Some(f.content_type.clone()),
            });
        } else {
            out.push(LiveFile {
                url,
                name: f.name.clone(),
                media_type: Some(f.content_type.clone()).filter(|t| !t.is_empty()),
                size: None,
            });
        }
    }
    (out, images, drive)
}

fn size_text(bytes: u64) -> String {
    let b = bytes as f64;
    if b >= 1024.0 * 1024.0 {
        format!("{:.1} MB", b / (1024.0 * 1024.0))
    } else if b >= 1024.0 {
        format!("{:.0} KB", b / 1024.0)
    } else {
        format!("{bytes} bytes")
    }
}

impl Agent<'_, '_> {
    /// Files attached in sources are listed and read this turn.
    pub(super) fn files_on(&self) -> bool {
        crate::hardening::source_files_enabled()
            && self.sources_on()
            && self.turn.live.is_some()
            && !self.is_off("read_source_file")
    }

    /// The files of an item a read returned, listed for the model with their
    /// ids (`None`: none, or files are not read here).
    pub(super) fn note_files(
        &mut self,
        provider: &'static str,
        of: &str,
        source: Uuid,
        files: &[LiveFile],
        as_user: bool,
    ) -> Option<Value> {
        if files.is_empty() || !self.files_on() {
            return None;
        }
        let mut listed = Vec::new();
        for f in files {
            let key = file_key(provider, &f.url);
            let id = self.live_id(&key);
            let name = if f.name.trim().is_empty() {
                "file".to_string()
            } else {
                korestra_attachments::safe_name(&f.name)
            };
            let mut entry = json!({"id": id, "name": name});
            if let Some(t) = f.media_type.as_deref().filter(|t| !t.is_empty()) {
                entry["type"] = json!(t);
            }
            if let Some(size) = f.size {
                entry["size"] = json!(size_text(size));
                if size as usize > crate::live::MAX_FILE_DOWNLOAD {
                    entry["note"] = json!(format!(
                        "larger than {} MiB: it cannot be read here",
                        crate::live::MAX_FILE_DOWNLOAD / 1024 / 1024
                    ));
                }
            }
            self.source_files.insert(
                id,
                SourceFile {
                    provider,
                    of: of.to_string(),
                    source,
                    file: f.clone(),
                    as_user,
                },
            );
            listed.push(entry);
        }
        Some(json!(listed))
    }

    /// `read_source_file`: a file a read listed, by its `L` id.
    pub(super) async fn read_source_file(
        &mut self,
        id: &str,
        offset: usize,
        query: &str,
        path: &str,
    ) -> Result<(String, Value), String> {
        let id = id.trim().to_string();
        let found = self.source_files.get(&id).cloned().ok_or_else(|| {
            let known: Vec<String> = self
                .source_files
                .iter()
                .map(|(k, f)| format!("{k} {}", f.file.name))
                .collect();
            if known.is_empty() {
                format!(
                    "{id} is not a file listed this turn: read the item it is attached to, and use \
                     an id from its \"files\""
                )
            } else {
                format!(
                    "{id} is not a file listed this turn; listed: {}",
                    known.join(", ")
                )
            }
        })?;
        if self.excludes.image_url(&found.file.url) {
            return Err(crate::excludes::Excludes::refusal("its place"));
        }
        let read = match self.source_reads.get(&id) {
            Some(r) => r.clone(),
            None => {
                let live = self.turn.live.ok_or("sources cannot be read here")?;
                let (declared, bytes) = live
                    .fetch_file(found.provider, &found.file.url, found.as_user)
                    .await?;
                let declared = found
                    .file
                    .media_type
                    .clone()
                    .filter(|t| !t.is_empty())
                    .unwrap_or(declared);
                let name = found.file.name.clone();
                let read = crate::settings::spawn_blocking(move || {
                    let p = korestra_attachments::prepare(
                        &name,
                        Some(&declared)
                            .filter(|d| !d.is_empty())
                            .map(|d| d.as_str()),
                        &bytes,
                        &Default::default(),
                    );
                    let keep_bytes = matches!(
                        p.kind,
                        korestra_attachments::Kind::Archive
                            | korestra_attachments::Kind::Image
                            | korestra_attachments::Kind::Audio
                            | korestra_attachments::Kind::Video
                    ) || p.meta["scanned"] == true;
                    ReadFile {
                        name: p.name,
                        media_type: p.media_type,
                        kind: p.kind,
                        scanned: p.meta["scanned"] == true,
                        text: p.text,
                        note: p.note,
                        model_bytes: p.model_bytes,
                        bytes: keep_bytes.then_some(bytes),
                    }
                })
                .await
                .map_err(|e| e.to_string())?;
                self.source_reads.insert(id.clone(), read.clone());
                read
            }
        };
        let path = path.trim();
        let (text, entry) = if !path.is_empty() {
            if read.kind != korestra_attachments::Kind::Archive {
                return Err(format!("{} is not a zip archive", read.name));
            }
            let content = read.bytes.clone().unwrap_or_default();
            let p = path.to_string();
            let t = crate::settings::spawn_blocking(move || {
                korestra_attachments::zip_entry_text(&content, &p, &Default::default())
            })
            .await
            .map_err(|e| e.to_string())??;
            (t, Some(path.to_string()))
        } else if let Some(t) = read.text.clone().filter(|t| !t.trim().is_empty()) {
            (t, None)
        } else {
            return self.give_source_media(&id, &found, &read);
        };
        let text = Self::safe(&text).ok_or_else(|| {
            format!(
                "{} was withheld: it looks like it holds a credential",
                read.name
            )
        })?;
        self.cite_source_file(&id, &found, &read.name, &text);
        let mut out =
            super::files::text_page(&id, &read.name, &text, offset, query, entry.as_deref());
        out.1["of"] = json!(found.of);
        if let Some(note) = &read.note {
            out.1["file_note"] = json!(note);
        }
        Ok(out)
    }

    /// A file with no text: given to a model that takes its kind, or why not.
    fn give_source_media(
        &mut self,
        id: &str,
        found: &SourceFile,
        read: &ReadFile,
    ) -> Result<(String, Value), String> {
        let (bytes, media_type) = match &read.model_bytes {
            Some((b, t)) => (b.clone(), t.clone()),
            None => (
                read.bytes.clone().unwrap_or_default(),
                read.media_type.clone(),
            ),
        };
        let mut out = self.give_media(MediaInput {
            id,
            name: &read.name,
            kind: media_kind(read.kind, read.scanned),
            media_type,
            bytes,
            from_source: true,
            note: read.note.as_deref(),
        })?;
        self.cite_source_file(id, found, &read.name, "");
        out["of"] = json!(found.of);
        Ok(("attached for you".into(), out))
    }

    /// Show a file with no text to the model — an image, a recording, a
    /// video, a scan — on the message carrying the tool's results, when the
    /// turn's model takes its kind; else say why not. Every kind of turn
    /// (chat, a custom agent's run, the project agent) gives them alike.
    /// `from_source`: an image found in what was read
    /// follows the project's image switch; a file a person gave does not.
    pub(crate) fn give_media(&mut self, input: MediaInput<'_>) -> Result<Value, String> {
        let MediaInput {
            id,
            name,
            kind,
            media_type,
            bytes,
            from_source,
            note,
        } = input;
        let why_not = note.unwrap_or("no text could be read from it");
        let Some(kind) = kind else {
            return Err(format!("{name}: {why_not}"));
        };
        let takes = match kind {
            MediaKind::Image if from_source => self.reads_images(),
            _ => self.turn.media.of(kind),
        };
        if !takes {
            return Err(format!(
                "{name}: {why_not}; this model is not given a file of that kind here{}",
                if kind == MediaKind::Image && from_source {
                    " (images from sources are off for this project, or the model reads none)"
                } else {
                    ""
                }
            ));
        }
        let inline_max = crate::chat_attachments::inline_media_bytes();
        if bytes.is_empty() || self.image_bytes + bytes.len() > inline_max {
            return Err(format!("{name} is too large to show in one request"));
        }
        self.image_bytes += bytes.len();
        if kind == MediaKind::Image {
            self.images.insert(
                id.to_string(),
                super::images::TurnImage {
                    name: name.to_string(),
                    media_type: media_type.clone(),
                    bytes: Some(bytes.clone()),
                    attachment: None,
                    file: None,
                },
            );
        }
        self.pending_parts.push(MediaPart {
            kind,
            media_type,
            name: name.to_string(),
            data: base64::engine::general_purpose::STANDARD.encode(&bytes),
        });
        let mut out = json!({"id": id, "name": name,
                             "note": "attached to this message for you to look at"});
        if kind == MediaKind::Image {
            out["screened"] = json!(false);
        }
        Ok(out)
    }

    /// The file as an `L` item: cited under the item it is attached to, and
    /// kept like any read (the project agent may store it).
    fn cite_source_file(&mut self, id: &str, found: &SourceFile, name: &str, text: &str) {
        let key = file_key(found.provider, &found.file.url);
        let parent_url = self.cite.get(&found.of).and_then(|c| c.source_url.clone());
        let parent_locator = self
            .cite
            .get(&found.of)
            .map(|c| c.locator.clone())
            .unwrap_or_default();
        let locator = if parent_locator.is_empty() {
            format!("{} file › {name}", found.provider)
        } else {
            format!("{parent_locator} › {name}")
        };
        let lid = self.live_item(key.clone(), found.source, locator, text, found.provider);
        debug_assert_eq!(lid, id);
        if let Some(c) = self.cite.get_mut(id) {
            c.label = format!("file · {name}");
            if c.source_url.is_none() {
                c.source_url = parent_url;
            }
        }
        if !text.is_empty() {
            self.keep_record(
                id,
                LiveRecord {
                    provider: found.provider.into(),
                    source: found.source,
                    key,
                    version: super::sha_of(text),
                    title: name.to_string(),
                    record: json!({
                        "kind": "source_file", "provider": found.provider, "name": name,
                        "attached_to": found.of, "text": truncate_chars(text, 200_000),
                    }),
                    shown: text.to_string(),
                },
            );
        }
    }
}

/// What a model must take to read a file that has no text: an image, a
/// recording, a video, a PDF with no text layer.
pub fn media_kind(kind: korestra_attachments::Kind, scanned: bool) -> Option<MediaKind> {
    match kind {
        korestra_attachments::Kind::Image => Some(MediaKind::Image),
        korestra_attachments::Kind::Audio => Some(MediaKind::Audio),
        korestra_attachments::Kind::Video => Some(MediaKind::Video),
        korestra_attachments::Kind::Document if scanned => Some(MediaKind::Pdf),
        _ => None,
    }
}

/// One file's stable identity: its provider and address, without the
/// signature a link may carry.
fn file_key(provider: &str, url: &str) -> String {
    format!("file:{provider}:{}", url.split('?').next().unwrap_or(url))
}

/// Reads this turn, by file id.
pub(crate) type SourceReads = BTreeMap<String, ReadFile>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn github_text_names_the_files_it_links() {
        let text = "Logs: https://github.com/user-attachments/files/17/build%20log.txt and \
                    [spec](https://github.com/acme/api/files/9912/spec.pdf). \
                    Not files: https://github.com/acme/api/pull/3 and \
                    ![s](https://github.com/user-attachments/assets/1a2b)";
        let found: Vec<(String, String)> = github_files_in(text)
            .into_iter()
            .map(|f| (f.url, f.name))
            .collect();
        assert_eq!(
            found,
            [
                (
                    "https://github.com/user-attachments/files/17/build%20log.txt".to_string(),
                    "build log.txt".to_string()
                ),
                (
                    "https://github.com/acme/api/files/9912/spec.pdf".to_string(),
                    "spec.pdf".to_string()
                ),
            ]
        );
    }

    #[test]
    fn a_google_chat_message_gives_files_images_and_drive_names() {
        let att = |name: &str, kind: &str, resource: Option<&str>, drive: Option<&str>| {
            korestra_connector_google::ChatAttachment {
                name: name.into(),
                content_type: kind.into(),
                resource: resource.map(String::from),
                drive_file_id: drive.map(String::from),
            }
        };
        let (files, images, drive) = google_chat_files(&[
            att("plan.pdf", "application/pdf", Some("R1"), None),
            att("shot.png", "image/png", Some("R2"), None),
            att(
                "Budget",
                "application/vnd.google-apps.spreadsheet",
                None,
                Some("1d"),
            ),
        ]);
        assert_eq!(files[0].url, "google-chat-media:R1");
        assert_eq!(images[0].url, "google-chat-media:R2");
        assert_eq!(drive[0]["drive_file_id"], "1d");
        assert_eq!(
            file_key("slack", "https://f.slack.com/x.pdf?t=1"),
            "file:slack:https://f.slack.com/x.pdf"
        );
    }
}
