// SPDX-License-Identifier: Apache-2.0
//! Images in what a turn reads, given to a model that reads images, and the
//! images a reply shows.
//!
//! A read tool notes the images of what it returned ([`Agent::note_images`]);
//! once the tool is done they are fetched from the provider (its own hosts,
//! its credential — `LiveSources::fetch_image`), fitted like an upload,
//! attached to the tool-results message and named in the result with a
//! stable `L` id. A reply shows one with `![caption](<id>)`; the images it
//! shows are saved with it.

use std::collections::BTreeMap;

use base64::Engine as _;
use korestra_model::{MediaKind, MediaPart};
use serde::{Deserialize, Serialize};
use serde_json::json;
use uuid::Uuid;

use super::Agent;
use crate::live::LiveImage;

/// Images given to the model from one read, and from one turn.
pub const MAX_IMAGES_PER_READ: usize = 4;
pub const MAX_IMAGES_PER_TURN: usize = 16;

/// `KORESTRA_SOURCE_IMAGES`. On unless the project sets it off:
/// an image is
/// pixels, and a screenshot of a secret is not screened.
pub fn source_images_enabled() -> bool {
    crate::hardening::source_images_enabled()
}

/// An image file by its name.
pub fn is_image_path(path: &str) -> bool {
    matches!(
        path.rsplit('.')
            .next()
            .map(str::to_ascii_lowercase)
            .as_deref(),
        Some("png" | "jpg" | "jpeg" | "gif" | "webp")
    ) && path.contains('.')
}

/// Image links in GitHub text — Markdown `![…](url)` and HTML
/// `<img … src="url">` — on GitHub's own hosts only.
pub fn github_images_in(text: &str) -> Vec<LiveImage> {
    let mut urls: Vec<String> = Vec::new();
    let mut rest = text;
    while let Some(at) = rest.find("](") {
        let before = &rest[..at];
        let after = &rest[at + 2..];
        if before
            .rfind("![")
            .is_some_and(|o| !before[o..].contains('\n'))
        {
            if let Some(end) = after.find([')', ' ', '\n']) {
                urls.push(after[..end].trim_matches(['<', '>']).to_string());
            }
        }
        rest = after;
    }
    let lower = text.to_ascii_lowercase();
    let mut from = 0;
    while let Some(i) = lower[from..].find("<img") {
        let tag_start = from + i;
        let tag_end = lower[tag_start..]
            .find('>')
            .map_or(lower.len(), |e| tag_start + e);
        let tag = &text[tag_start..tag_end];
        if let Some(s) = tag.to_ascii_lowercase().find("src=") {
            let v = &tag[s + 4..];
            let quote = v.chars().next().filter(|c| *c == '"' || *c == '\'');
            let v = quote.map_or(v, |q| &v[q.len_utf8()..]);
            let end = v
                .find(|c: char| Some(c) == quote || c.is_whitespace() || c == '>')
                .unwrap_or(v.len());
            urls.push(v[..end].to_string());
        }
        from = tag_end;
    }
    let mut out: Vec<LiveImage> = Vec::new();
    for url in urls {
        if crate::live::image_host("github", &url, &[]).is_none()
            || out.iter().any(|i| i.url == url)
        {
            continue;
        }
        let name = url
            .split(['?', '#'])
            .next()
            .unwrap_or(&url)
            .rsplit('/')
            .next()
            .unwrap_or("image")
            .to_string();
        out.push(LiveImage {
            url,
            name,
            media_type: None,
        });
    }
    out
}

/// What the model and the person are told about images given as they are.
pub const UNSCREENED_NOTE: &str = "images go to the model as they are: they are not screened \
     for secrets (a screenshot of a key or a password is sent as it is); KORESTRA_SOURCE_IMAGES=off \
     stops source images";

/// An image this turn holds, by its `L` id: a source image's bytes (fitted),
/// or where an attachment or a file the chat wrote keeps it.
#[derive(Debug, Clone)]
pub(crate) struct TurnImage {
    pub name: String,
    pub media_type: String,
    pub bytes: Option<Vec<u8>>,
    pub attachment: Option<Uuid>,
    /// A file this reply wrote (its id in `files`).
    pub file: Option<Uuid>,
}

/// An image a reply shows, as the reply lists it: drawn from the reply's own
/// file, or the chat's attachment.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ReplyImage {
    pub id: String,
    pub name: String,
    pub media_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attachment: Option<Uuid>,
}

/// An image a read noted, waiting to be given to the model.
#[derive(Debug, Clone)]
pub(crate) struct FoundImage {
    pub provider: &'static str,
    /// The item it belongs to (its `L` id).
    pub of: String,
    pub image: LiveImage,
    pub as_user: bool,
}

/// The `L` ids written as images in a reply's text: `![caption](L…)`.
pub fn image_ids_in(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = text;
    while let Some(at) = rest.find("](") {
        let before = &rest[..at];
        let after = &rest[at + 2..];
        if before
            .rfind("![")
            .is_some_and(|o| !before[o..].contains('\n'))
        {
            if let Some(end) = after.find(')') {
                let id = after[..end].trim();
                if korestra_model::is_stable_live_id(id) && !out.iter().any(|x| x == id) {
                    out.push(id.to_string());
                }
            }
        }
        rest = after;
    }
    out
}

impl Agent<'_, '_> {
    /// Whether this turn gives source images to its model.
    pub(super) fn reads_images(&self) -> bool {
        self.turn.media.image && source_images_enabled()
    }

    /// The files and images the last tools asked to show the model, for the
    /// message carrying their results.
    pub(crate) fn take_parts(&mut self) -> Vec<MediaPart> {
        std::mem::take(&mut self.pending_parts)
    }

    /// Note the images of an item a read returned.
    pub(super) fn note_images(
        &mut self,
        provider: &'static str,
        of: &str,
        images: &[LiveImage],
        as_user: bool,
    ) {
        for image in images {
            self.found_images.push(FoundImage {
                provider,
                of: of.to_string(),
                image: image.clone(),
                as_user,
            });
        }
    }

    /// Give the images the last read noted to the model: fetched, fitted and
    /// attached to the tool results, each named with its id. `None` when the
    /// read noted none.
    pub(super) async fn give_found_images(&mut self) -> Option<serde_json::Value> {
        let found = std::mem::take(&mut self.found_images);
        if found.is_empty() {
            return None;
        }
        if !self.reads_images() {
            return Some(json!({
                "not_shown": found.len(),
                "note": "these items hold images this model cannot look at",
            }));
        }
        let live = self.turn.live?;
        let inline_max = crate::chat_attachments::inline_media_bytes();
        let mut given = Vec::new();
        let mut skipped = Vec::new();
        for f in found {
            let label = if f.image.name.trim().is_empty() {
                "image".to_string()
            } else {
                korestra_attachments::safe_name(&f.image.name)
            };
            // An image from a place the project excludes is never fetched.
            if self.excludes.image_url(&f.image.url) {
                skipped.push(json!({"name": label, "of": f.of,
                                    "not_shown": crate::excludes::Excludes::refusal("its place")}));
                continue;
            }
            if given.len() >= MAX_IMAGES_PER_READ || self.images_given >= MAX_IMAGES_PER_TURN {
                skipped.push(json!({"name": label, "of": f.of, "not_shown": "too many images at once: read the item again for it"}));
                continue;
            }
            // The same image twice in one turn is given once.
            let key = format!(
                "image:{}:{}",
                f.provider,
                f.image.url.split('?').next().unwrap_or(&f.image.url)
            );
            let id = self.live_id(&key);
            if self.images.contains_key(&id) {
                given.push(json!({"id": id, "name": label, "of": f.of, "note": "given earlier in this turn"}));
                continue;
            }
            let fetched = live
                .fetch_image(f.provider, &f.image.url, f.as_user)
                .await
                .and_then(|(declared, bytes)| fit(&label, &declared, &bytes));
            match fetched {
                Ok((media_type, bytes)) => {
                    if self.image_bytes + bytes.len() > inline_max {
                        skipped.push(json!({"name": label, "of": f.of,
                                            "not_shown": "this turn has sent as many images as one request takes"}));
                        continue;
                    }
                    self.image_bytes += bytes.len();
                    self.images_given += 1;
                    self.pending_parts.push(MediaPart {
                        kind: MediaKind::Image,
                        media_type: media_type.clone(),
                        name: label.clone(),
                        data: base64::engine::general_purpose::STANDARD.encode(&bytes),
                    });
                    self.images.insert(
                        id.clone(),
                        TurnImage {
                            name: label.clone(),
                            media_type,
                            bytes: Some(bytes),
                            attachment: None,
                            file: None,
                        },
                    );
                    given.push(json!({"id": id, "name": label, "of": f.of,
                                      "note": "attached to this message for you to look at"}));
                }
                Err(why) => skipped.push(json!({"name": label, "of": f.of,
                                                "not_shown": crate::chat::truncate_chars(&why, 200)})),
            }
        }
        let fresh = given
            .iter()
            .filter(|g| g["note"] != "given earlier in this turn")
            .count();
        let mut out = json!({ "given": given });
        if fresh > 0 {
            // What is in a picture is never screened: said, not claimed away.
            out["screened"] = json!(false);
            out["note"] = json!(UNSCREENED_NOTE);
            self.images_unscreened += fresh;
        }
        if !skipped.is_empty() {
            out["not_given"] = json!(skipped);
        }
        Some(out)
    }

    /// The images a reply shows (its sections' `![…](L…)`), and the bytes of
    /// those to save with it: (listed, (file id, bytes) to save).
    pub(super) fn shown_images(
        &self,
        sections: &[super::ReplySection],
    ) -> (Vec<ReplyImage>, Vec<super::FileContent>) {
        let mut listed = Vec::new();
        let mut save = Vec::new();
        let mut seen: BTreeMap<String, ()> = BTreeMap::new();
        for s in sections {
            for id in image_ids_in(&s.text) {
                if seen.insert(id.clone(), ()).is_some() {
                    continue;
                }
                let Some(img) = self.images.get(&id) else {
                    continue;
                };
                let mut shown = ReplyImage {
                    id: id.clone(),
                    name: img.name.clone(),
                    media_type: img.media_type.clone(),
                    file: img.file,
                    attachment: img.attachment,
                };
                if let Some(bytes) = &img.bytes {
                    let file = Uuid::new_v4();
                    shown.file = Some(file);
                    save.push((
                        file,
                        img.name.clone(),
                        img.media_type.clone(),
                        bytes.clone(),
                    ));
                }
                listed.push(shown);
            }
        }
        (listed, save)
    }
}

/// An image made fit for a model: its type and bytes, or why not.
fn fit(name: &str, declared: &str, bytes: &[u8]) -> Result<(String, Vec<u8>), String> {
    let read = korestra_attachments::prepare(
        name,
        Some(declared).filter(|d| !d.is_empty()),
        bytes,
        &Default::default(),
    );
    if read.kind != korestra_attachments::Kind::Image {
        return Err(read.note.unwrap_or_else(|| {
            concat!(
                "not an image ",
                korestra_domain::product!(),
                " can give a model"
            )
            .into()
        }));
    }
    Ok(match read.model_bytes {
        Some((b, t)) => (t, b),
        None => (read.media_type, bytes.to_vec()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn github_text_names_its_images_on_githubs_hosts_only() {
        let text = "Before:\n![screen shot](https://github.com/user-attachments/assets/1a2b) \
                    and <img width=\"300\" src=\"https://private-user-images.githubusercontent.com/9/x.png?jwt=t\" />\n\
                    ![tracker](https://evil.example/p.png?d=secret) [link](https://github.com/acme/api)";
        let found: Vec<String> = github_images_in(text).into_iter().map(|i| i.url).collect();
        assert_eq!(
            found,
            [
                "https://github.com/user-attachments/assets/1a2b",
                "https://private-user-images.githubusercontent.com/9/x.png?jwt=t"
            ]
        );
    }

    #[test]
    fn a_reply_shows_images_by_their_ids() {
        assert_eq!(
            image_ids_in("See below.\n\n![The flow](Labcdefgh2) and ![x](https://e.x/p.png)"),
            ["Labcdefgh2"]
        );
        assert!(is_image_path("docs/arch.PNG") && !is_image_path("png"));
    }
}
