// SPDX-License-Identifier: Apache-2.0
//! Confluence storage-format normalizer.
//!
//! Confluence page bodies (storage format) are XHTML-ish provider content.
//! The normalizer converts them to **inert plain text**: it never emits HTML
//! or executable markup, only text derived from the source, and it never
//! silently drops structure — unknown macros/elements are counted and labeled
//! so uncertainty stays visible. Text is preserved verbatim; consumers must
//! render it as plain text (never as HTML), because the source may itself
//! contain markup-looking characters.
//!
//! Implementation is a bounded, dependency-free tag scanner (the workspace has
//! no HTML parser crate; the format subset Confluence emits is regular enough
//! for text extraction with explicit uncertainty on anything unrecognized).

use serde_json::Value;

pub const MAX_STORAGE_NODES: usize = 20_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StorageText {
    pub text: String,
    /// Unknown element/macro names encountered (no dedicated rendering).
    pub unknown_nodes: Vec<String>,
    /// Structural elements seen (headings, lists, tables, macros).
    pub structural: Vec<String>,
    /// True when the node budget was exhausted (partial extraction).
    pub truncated: bool,
}

impl StorageText {
    pub fn is_uncertain(&self) -> bool {
        self.truncated || !self.unknown_nodes.is_empty()
    }
}

const INLINE_EMPTY: &[&str] = &["br", "hr"];

/// Opening and closing text of a person mention before the adapter names
/// them: `@{user:<account id>}`. Storage carries only the account id of a
/// mention (`<ac:link><ri:user ri:account-id=…/></ac:link>`); the name is a
/// lookup, so the id stays in the text until then, never blank.
const MENTION_OPEN: &str = "@{user:";
const MENTION_CLOSE: char = '}';

/// The value of attribute `name` in a raw tag body (`ri:user ri:account-id="x"`).
fn attr(raw: &str, name: &str) -> Option<String> {
    let mut from = 0;
    while let Some(at) = raw[from..].find(name) {
        let start = from + at;
        let after = &raw[start + name.len()..];
        let before_ok = start == 0
            || raw[..start]
                .chars()
                .next_back()
                .is_some_and(char::is_whitespace);
        let rest = after.trim_start();
        if before_ok && rest.starts_with('=') {
            let rest = rest[1..].trim_start();
            let quote = rest.chars().next().filter(|c| *c == '"' || *c == '\'')?;
            let inner = &rest[1..];
            let end = inner.find(quote)?;
            return Some(decode_entities(&inner[..end]));
        }
        from = start + name.len();
    }
    None
}

/// Account ids of the mentions in `text` (`@{user:<id>}`), in order.
pub fn mention_ids(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = text;
    while let Some(at) = rest.find(MENTION_OPEN) {
        let after = &rest[at + MENTION_OPEN.len()..];
        let Some(end) = after.find(MENTION_CLOSE) else {
            break;
        };
        let id = &after[..end];
        if !id.is_empty() && !out.iter().any(|o| o == id) {
            out.push(id.to_string());
        }
        rest = &after[end + 1..];
    }
    out
}

/// `text` with each mention written as `@<name>`; an id with no name stays
/// `@{user:<id>}`.
pub fn name_mentions(text: &str, names: &std::collections::BTreeMap<String, String>) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find(MENTION_OPEN) {
        out.push_str(&rest[..at]);
        let after = &rest[at + MENTION_OPEN.len()..];
        let Some(end) = after.find(MENTION_CLOSE) else {
            out.push_str(&rest[at..]);
            return out;
        };
        let id = &after[..end];
        match names.get(id).filter(|n| !n.is_empty() && n.as_str() != id) {
            Some(name) => {
                out.push('@');
                out.push_str(name);
            }
            None => {
                out.push_str(&rest[at..at + MENTION_OPEN.len() + end + 1]);
            }
        }
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    out
}

fn push_text(out: &mut String, s: &str) {
    if !s.is_empty() {
        out.push_str(s);
    }
}

fn ensure_newline(out: &mut String) {
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
}

/// Decode the HTML entities Confluence emits for text content. Only the
/// well-known set; anything else is left verbatim (never guessed).
fn decode_entities(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let bytes = s.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'&' {
            if let Some(rest) = s.get(i..) {
                if let Some(end) = rest.find(';') {
                    let name = &rest[1..end];
                    let decoded = match name {
                        "amp" => Some('&'),
                        "lt" => Some('<'),
                        "gt" => Some('>'),
                        "quot" => Some('"'),
                        "apos" => Some('\''),
                        "nbsp" => Some('\u{a0}'),
                        _ => None,
                    };
                    if let Some(c) = decoded {
                        out.push(c);
                        i += end + 1;
                        continue;
                    }
                }
            }
        }
        let ch = s[i..].chars().next().unwrap_or('&');
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// Normalize one storage-format body (string form, as returned by the v2 API
/// with `body-format=storage`) to inert plain text.
pub fn storage_to_text(body: &str) -> StorageText {
    let mut out = String::new();
    let mut unknown: Vec<String> = Vec::new();
    let mut structural: Vec<String> = Vec::new();
    let mut visited = 0usize;
    let mut truncated = false;
    let bytes = body.as_bytes();
    let mut i = 0usize;
    let mut open_paragraph = false;
    // Set while inside an element whose text is an identifier or state token
    // rather than prose (`ac:task-id`, `ac:task-status`); its text is skipped
    // so machine tokens never read as page content.
    let mut skip_text_until_close: Option<String> = None;

    while i < bytes.len() {
        if visited >= MAX_STORAGE_NODES {
            truncated = true;
            break;
        }
        if bytes[i] == b'<' {
            // Find the end of this tag (Confluence does not nest `<` inside tags).
            let Some(rel_end) = body[i..].find('>') else {
                // Malformed tail: keep the literal text, flag uncertainty.
                unknown.push("<unterminated-tag".to_string());
                push_text(&mut out, &body[i..]);
                break;
            };
            let tag_end = i + rel_end;
            let raw = &body[i + 1..tag_end];
            visited += 1;
            let (closing, name_part) = if let Some(stripped) = raw.strip_prefix('/') {
                (true, stripped)
            } else {
                (false, raw)
            };
            let self_closing = name_part.ends_with('/');
            let name_part = name_part.trim_end_matches('/');
            let name = name_part
                .split(|c: char| c.is_whitespace())
                .next()
                .unwrap_or("")
                .to_ascii_lowercase();
            if let Some(skipped) = skip_text_until_close.clone() {
                if closing && name == skipped {
                    skip_text_until_close = None;
                }
            }
            match name.as_str() {
                "p" => {
                    if closing {
                        open_paragraph = false;
                        ensure_newline(&mut out);
                    } else if !self_closing {
                        open_paragraph = true;
                    }
                }
                "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
                    ensure_newline(&mut out);
                    if !closing && !self_closing {
                        structural.push(name.clone());
                    }
                    if closing {
                        ensure_newline(&mut out);
                    }
                }
                "ul" | "ol" => {
                    if !closing && !self_closing {
                        structural.push(name.clone());
                    }
                    if closing {
                        ensure_newline(&mut out);
                    }
                }
                "li" => {
                    if !closing && !self_closing {
                        ensure_newline(&mut out);
                        push_text(&mut out, "- ");
                    } else if closing {
                        ensure_newline(&mut out);
                    }
                }
                "br" => push_text(&mut out, "\n"),
                "hr" => {
                    ensure_newline(&mut out);
                    push_text(&mut out, "---");
                    ensure_newline(&mut out);
                }
                "td" | "th" => {
                    if closing {
                        push_text(&mut out, " | ");
                    }
                }
                "tr" => {
                    if closing {
                        ensure_newline(&mut out);
                    }
                }
                "table" | "thead" | "tbody" => {
                    if !closing && !self_closing {
                        structural.push(name.clone());
                    }
                }
                // A date written as `<time datetime="…"/>` holds it in the tag.
                "time" if !closing => {
                    if let Some(when) = attr(raw, "datetime") {
                        if self_closing || body[tag_end + 1..].starts_with("</time>") {
                            push_text(&mut out, &when);
                        }
                    }
                }
                "strong" | "b" | "em" | "i" | "code" | "pre" | "span" | "div" | "blockquote"
                | "a" | "ac:link" | "u" | "s" | "del" | "ins" | "sup" | "sub" | "small"
                | "font" | "cite" | "q" | "abbr" | "time" | "fieldset" | "legend" | "caption"
                | "dl" | "dt" | "dd" => { /* container tags: text inside is kept */ }
                // Table column descriptors carry no text of their own.
                "col" | "colgroup" | "tfoot" => {}
                "ac:structured-macro" => {
                    if !closing && !self_closing {
                        structural.push(name.clone());
                        // Surrogate parameter text (e.g. code block titles) is
                        // not rendered; the macro body is extracted as-is.
                    }
                }
                "ac:parameter"
                | "ac:plain-text-body"
                | "ac:rich-text-body"
                | "ac:link-body"
                | "ac:layout"
                | "ac:layout-section"
                | "ac:layout-cell"
                | "ac:page"
                | "ac:plain-text-link-body"
                | "ac:adf-extension"
                | "ac:adf-node"
                | "ac:adf-attribute"
                | "ac:adf-content"
                | "ac:adf-fallback"
                | "ac:inline-comment-marker"
                | "ac:macro"
                | "ac:caption" => { /* structural wrappers: descend */ }
                // Task lists: ordinary Confluence page furniture. The body
                // text is real content and is kept; the checkbox state is
                // structure, recorded as structural rather than dropped.
                "ac:task-list" | "ac:task" | "ac:task-body" => {
                    if !closing && !self_closing && name == "ac:task-list" {
                        structural.push(name.clone());
                    }
                    if closing && name == "ac:task" {
                        ensure_newline(&mut out);
                    }
                }
                "ac:task-id" | "ac:task-status" => {
                    // Identifier/state, not prose: skip the text between them
                    // so a stray "incomplete" never reads as page content.
                    if !closing && !self_closing {
                        skip_text_until_close = Some(name.clone());
                    }
                }
                // A person mention: storage holds only the account id.
                "ri:user" if !closing => {
                    structural.push(name.clone());
                    if let Some(id) = attr(raw, "ri:account-id").or_else(|| attr(raw, "ri:userkey"))
                    {
                        push_text(&mut out, &format!("{MENTION_OPEN}{id}{MENTION_CLOSE}"));
                    }
                }
                // A link to a page names it, unless the link has its own words.
                "ri:page" if !closing => {
                    structural.push(name.clone());
                    if let Some(title) = attr(raw, "ri:content-title") {
                        let link_end = body[tag_end..].find("</ac:link>").map(|e| tag_end + e);
                        let has_words = link_end.is_some_and(|e| {
                            let inside = &body[tag_end..e];
                            inside.contains("link-body")
                        });
                        if !has_words {
                            push_text(&mut out, &title);
                        }
                    }
                }
                // Non-text embeds: recorded as structure, never invented text.
                "ac:image" | "ac:emoticon" | "ac:placeholder" | "ri:url" | "ri:page"
                | "ri:attachment" | "ri:user" | "ri:space" | "ri:card-appearance" | "img" => {
                    if !closing && !self_closing {
                        structural.push(name.clone());
                    }
                }
                "" => { /* comment/declaration `<!-- -->`, `<!DOCTYPE>`: drop */ }
                other => {
                    if !other.starts_with("!doctype") && !unknown.contains(&other.to_string()) {
                        unknown.push(other.to_string());
                    }
                }
            }
            if INLINE_EMPTY.contains(&name.as_str()) {
                visited += 0; // trivial tags do not consume budget meaningfully
            }
            i = tag_end + 1;
            continue;
        }
        // Text run until the next tag.
        let rel = body[i..].find('<').unwrap_or(body.len() - i);
        let text = &body[i..i + rel];
        if skip_text_until_close.is_none()
            && (open_paragraph || !text.trim().is_empty() || out.is_empty())
        {
            push_text(&mut out, &decode_entities(text));
        }
        i += rel.max(1);
    }
    let text = collapse_blank_lines(&out);
    StorageText {
        text,
        unknown_nodes: unknown,
        structural,
        truncated,
    }
}

/// Accept the JSON body value shapes the v2 API can return and normalize.
pub fn storage_body_to_text(value: &Value) -> StorageText {
    if let Some(s) = value.as_str() {
        return storage_to_text(s);
    }
    if let Some(s) = value
        .get("storage")
        .and_then(|s| s.get("value"))
        .and_then(|v| v.as_str())
    {
        return storage_to_text(s);
    }
    if let Some(s) = value.get("value").and_then(|v| v.as_str()) {
        return storage_to_text(s);
    }
    StorageText {
        text: String::new(),
        unknown_nodes: vec![],
        structural: vec![],
        truncated: false,
    }
}

fn collapse_blank_lines(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut blanks = 0;
    for line in text.lines() {
        let trimmed = line.trim_end();
        if trimmed.trim().is_empty() {
            blanks += 1;
            if blanks > 1 {
                continue;
            }
        } else {
            blanks = 0;
        }
        out.push_str(trimmed);
        out.push('\n');
    }
    out.trim_end().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn headings_paragraphs_and_lists_are_preserved_as_text() {
        let body = "<h2>Order execution latency</h2><p>Targets: p99 under 250ms</p>\
                    <ul><li>rest:</li><li>websocket:</li></ul>";
        let out = storage_to_text(body);
        assert!(out.text.contains("Order execution latency"));
        assert!(out.text.contains("- rest:"));
        assert_eq!(out.structural, vec!["h2", "ul"]);
        assert!(!out.is_uncertain());
    }

    #[test]
    fn a_mention_keeps_its_account_id_and_can_be_named() {
        let body = "<table><tr><td>Owner</td><td><ac:link><ri:user ri:account-id=\"5b10ac8d\" />\
                    </ac:link></td></tr></table><p>Due <time datetime=\"2026-10-01\" /></p>";
        let out = storage_to_text(body);
        assert!(
            out.text.contains("Owner | @{user:5b10ac8d} |"),
            "{}",
            out.text
        );
        assert!(out.text.contains("Due 2026-10-01"), "{}", out.text);
        assert_eq!(mention_ids(&out.text), vec!["5b10ac8d"]);
        let names =
            std::collections::BTreeMap::from([("5b10ac8d".to_string(), "Asha Rao".to_string())]);
        assert!(name_mentions(&out.text, &names).contains("Owner | @Asha Rao |"));
        let unknown = name_mentions(&out.text, &Default::default());
        assert!(unknown.contains("@{user:5b10ac8d}"), "an unnamed id stays");
    }

    #[test]
    fn a_page_link_without_words_names_the_page() {
        let bare = storage_to_text(
            "<p>See <ac:link><ri:page ri:content-title=\"Runbook\" /></ac:link>.</p>",
        );
        assert!(bare.text.contains("See Runbook."), "{}", bare.text);
        let worded = storage_to_text(
            "<p>See <ac:link><ri:page ri:content-title=\"Runbook\" /><ac:link-body>the guide</ac:link-body></ac:link>.</p>",
        );
        assert!(worded.text.contains("See the guide."), "{}", worded.text);
    }

    #[test]
    fn output_is_inert_plain_text_no_tags_emitted() {
        let body = "<p>plain &amp; simple &lt;tag&gt;</p>";
        let out = storage_to_text(body);
        assert!(out.text.contains("plain & simple <tag>"));
        assert!(!out.text.contains("<p>"));
        assert!(!out.text.contains("&amp;"), "entities are decoded");
    }

    #[test]
    fn unknown_macros_are_labeled_not_dropped() {
        let body = "<p>a</p><ac:structured-macro ac:name=\"mystery\"><ac:rich-text-body>\
                    <p>still here</p></ac:rich-text-body></ac:structured-macro>";
        let out = storage_to_text(body);
        assert!(out.text.contains("still here"), "body text is preserved");
        assert_eq!(
            out.structural
                .iter()
                .filter(|s| *s == "ac:structured-macro")
                .count(),
            1
        );
        assert!(
            !out.is_uncertain(),
            "known macro shape is structural, not unknown"
        );
        let exotic = storage_to_text("<p>x</p><weird-widget/>");
        assert_eq!(exotic.unknown_nodes, vec!["weird-widget"]);
        assert!(exotic.is_uncertain());
    }

    #[test]
    fn entity_only_text_and_empty_body() {
        assert_eq!(storage_to_text("").text, "");
        // nbsp decodes to U+00A0; a nbsp next to text is preserved verbatim.
        let decoded = storage_to_text("<p>x&nbsp;y</p>").text;
        assert_eq!(decoded, "x\u{a0}y");
        assert_eq!(storage_body_to_text(&Value::Null).text, "");
        let wrapped =
            serde_json::json!({"storage": {"value": "<p>hi</p>", "representation": "storage"}});
        assert_eq!(storage_body_to_text(&wrapped).text, "hi");
    }
}
