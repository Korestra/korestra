// SPDX-License-Identifier: Apache-2.0
//! Rich-text normalizer for Atlassian Document Format (ADF).
//!
//! Converts Jira rich text to **inert plain text**: it never emits HTML or
//! markdown-execuable content, only text derived from the source. Unknown node
//! types and media are NOT silently dropped — they are counted and labeled so
//! uncertainty stays visible. Text is preserved verbatim; consumers must render
//! it as plain text (never as HTML), because the source may itself contain
//! markup-looking characters.

use serde_json::Value;

pub const MAX_ADF_NODES: usize = 20_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdfText {
    pub text: String,
    /// Node types encountered that have no dedicated rendering.
    pub unknown_nodes: Vec<String>,
    pub media_count: usize,
    /// True when the node budget was exhausted (partial extraction).
    pub truncated: bool,
}

impl AdfText {
    pub fn is_uncertain(&self) -> bool {
        self.truncated || !self.unknown_nodes.is_empty()
    }
}

struct Walker {
    out: String,
    unknown: Vec<String>,
    media: usize,
    visited: usize,
    truncated: bool,
}

impl Walker {
    fn push_text(&mut self, s: &str) {
        if !s.is_empty() {
            self.out.push_str(s);
        }
    }

    fn ensure_newline(&mut self) {
        if !self.out.is_empty() && !self.out.ends_with('\n') {
            self.out.push('\n');
        }
    }

    fn walk_inline(&mut self, nodes: &[Value]) {
        for node in nodes {
            self.walk(node);
        }
    }

    fn walk(&mut self, node: &Value) {
        if self.visited >= MAX_ADF_NODES {
            self.truncated = true;
            return;
        }
        self.visited += 1;
        let Some(kind) = node.get("type").and_then(|t| t.as_str()) else {
            return;
        };
        let children = node.get("content").and_then(|c| c.as_array());
        match kind {
            "doc" => {
                if let Some(c) = children {
                    for (i, child) in c.iter().enumerate() {
                        self.walk(child);
                        if i + 1 < c.len() {
                            self.ensure_newline();
                        }
                    }
                }
            }
            "paragraph" | "heading" | "panel" | "blockquote" | "listItem" | "tableCell"
            | "tableHeader" => {
                if kind == "blockquote" {
                    self.push_text("> ");
                }
                if let Some(c) = children {
                    self.walk_inline(c);
                }
                self.ensure_newline();
            }
            "text" => {
                if let Some(t) = node.get("text").and_then(|t| t.as_str()) {
                    self.push_text(t);
                }
                // Surface link targets as plain text so references are not lost.
                if let Some(marks) = node.get("marks").and_then(|m| m.as_array()) {
                    for mark in marks {
                        if mark.get("type").and_then(|t| t.as_str()) == Some("link") {
                            if let Some(href) = mark
                                .get("attrs")
                                .and_then(|a| a.get("href"))
                                .and_then(|h| h.as_str())
                            {
                                self.push_text(&format!(" ({href})"));
                            }
                        }
                    }
                }
            }
            "hardBreak" => self.push_text("\n"),
            "rule" => {
                self.ensure_newline();
                self.push_text("---");
                self.ensure_newline();
            }
            "codeBlock" => {
                if let Some(c) = children {
                    self.walk_inline(c);
                }
                self.ensure_newline();
            }
            "bulletList" => {
                if let Some(c) = children {
                    for item in c {
                        self.ensure_newline();
                        self.push_text("- ");
                        self.walk(item);
                    }
                }
            }
            "orderedList" => {
                if let Some(c) = children {
                    for (i, item) in c.iter().enumerate() {
                        self.ensure_newline();
                        self.push_text(&format!("{}. ", i + 1));
                        self.walk(item);
                    }
                }
            }
            "table" | "tableRow" => {
                if let Some(c) = children {
                    for (i, cell) in c.iter().enumerate() {
                        if i > 0 {
                            self.push_text(" | ");
                        }
                        self.walk(cell);
                    }
                    self.ensure_newline();
                }
            }
            "mention" => {
                let label = node
                    .get("attrs")
                    .and_then(|a| a.get("text"))
                    .and_then(|t| t.as_str())
                    .map(String::from)
                    .unwrap_or_else(|| "[mention]".to_string());
                self.push_text(&label);
            }
            "emoji" => {
                let label = node
                    .get("attrs")
                    .and_then(|a| a.get("text"))
                    .and_then(|t| t.as_str())
                    .or_else(|| {
                        node.get("attrs")
                            .and_then(|a| a.get("shortName"))
                            .and_then(|t| t.as_str())
                    })
                    .unwrap_or(":emoji:");
                self.push_text(label);
            }
            "inlineCard" | "link" => {
                let url = node
                    .get("attrs")
                    .and_then(|a| a.get("url"))
                    .and_then(|u| u.as_str())
                    .unwrap_or("[link]");
                self.push_text(url);
            }
            "media" | "mediaInline" | "mediaSingle" | "mediaGroup" => {
                self.media += 1;
                self.push_text("[media]");
            }
            other => {
                // Unknown node: record it, and still descend when it has content
                // so text is not lost. Never fabricate a rendering.
                if !self.unknown.contains(&other.to_string()) {
                    self.unknown.push(other.to_string());
                }
                if let Some(c) = children {
                    self.walk_inline(c);
                }
            }
        }
    }
}

/// Normalize an ADF document (or `null`) to inert plain text.
pub fn adf_to_text(value: &Value) -> AdfText {
    let mut w = Walker {
        out: String::new(),
        unknown: Vec::new(),
        media: 0,
        visited: 0,
        truncated: false,
    };
    if value.is_null() {
        return AdfText {
            text: String::new(),
            unknown_nodes: vec![],
            media_count: 0,
            truncated: false,
        };
    }
    // A bare string is valid in some fields; treat it as text.
    if let Some(s) = value.as_str() {
        return AdfText {
            text: s.to_string(),
            unknown_nodes: vec![],
            media_count: 0,
            truncated: false,
        };
    }
    // wiki-rendered or plain "body" objects: accept a `text` field.
    if let Some(s) = value.get("text").and_then(|t| t.as_str()) {
        if value.get("type").is_none() {
            return AdfText {
                text: s.to_string(),
                unknown_nodes: vec![],
                media_count: 0,
                truncated: false,
            };
        }
    }
    w.walk(value);
    AdfText {
        text: collapse_blank_lines(&w.out),
        unknown_nodes: w.unknown,
        media_count: w.media,
        truncated: w.truncated,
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
    use serde_json::json;

    #[test]
    fn paragraphs_lists_and_links_are_preserved_as_text() {
        let doc = json!({
            "type": "doc",
            "content": [
                {"type": "paragraph", "content": [
                    {"type": "text", "text": "See "},
                    {"type": "text", "text": "the spec", "marks": [{"type": "link", "attrs": {"href": "https://example.test/spec"}}]}
                ]},
                {"type": "bulletList", "content": [
                    {"type": "listItem", "content": [{"type": "paragraph", "content": [{"type": "text", "text": "First"}]}]},
                    {"type": "listItem", "content": [{"type": "paragraph", "content": [{"type": "text", "text": "Second"}]}]}
                ]}
            ]
        });
        let out = adf_to_text(&doc);
        assert!(out
            .text
            .contains("See the spec (https://example.test/spec)"));
        assert!(out.text.contains("- First"));
        assert!(out.text.contains("- Second"));
        assert!(!out.is_uncertain());
    }

    #[test]
    fn media_and_unknown_nodes_stay_visible_not_dropped() {
        let doc = json!({
            "type": "doc",
            "content": [
                {"type": "mediaSingle", "content": [{"type": "media", "attrs": {"id": "x"}}]},
                {"type": "mysteryNode", "content": [{"type": "text", "text": "still here"}]}
            ]
        });
        let out = adf_to_text(&doc);
        assert_eq!(out.media_count, 1);
        assert!(out.text.contains("[media]"));
        assert!(out.text.contains("still here"));
        assert_eq!(out.unknown_nodes, vec!["mysteryNode".to_string()]);
        assert!(out.is_uncertain());
    }

    #[test]
    fn null_and_plain_strings_are_handled() {
        assert_eq!(adf_to_text(&Value::Null).text, "");
        assert_eq!(adf_to_text(&json!("plain body")).text, "plain body");
    }

    #[test]
    fn output_never_contains_generated_markup() {
        let doc = json!({
            "type": "doc",
            "content": [{"type": "paragraph", "content": [{"type": "text", "text": "plain"}]}]
        });
        let out = adf_to_text(&doc);
        // The normalizer itself never emits tags; only source text can look like markup.
        assert!(!out.text.contains("<p>"));
        assert!(!out.text.contains("&nbsp;"));
    }
}
