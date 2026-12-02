// SPDX-License-Identifier: Apache-2.0
//! The project memory document:
//! a topic-organized summary of APPROVED claims in which every
//! line that states something cites the claims it rests on. The model writes
//! it; this module decides what of it is kept.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use crate::{
    contains_secret_shape, estimate_tokens, strip_code_fence, Budget, GatewayError,
    InvocationRecord, InvocationStatus, ModelService, SYSTEM_PREAMBLE,
};

pub(crate) const MEMORY_DOCUMENT_PROMPT_ID: &str = "memory-document";
pub(crate) const MEMORY_DOCUMENT_PROMPT_VERSION: u32 = 2;

pub(crate) const MEMORY_DOCUMENT_PROMPT: &str = crate::prompt_text!("memory-document");

pub(crate) const MEMORY_UPDATE_PROMPT_ID: &str = "memory-update";
pub(crate) const MEMORY_UPDATE_PROMPT_VERSION: u32 = 1;

/// An update reads the whole document and edits the sections a change
/// touches.
pub(crate) const MEMORY_UPDATE_PROMPT: &str = crate::prompt_text!("memory-update");

/// One approved claim, as the model is shown it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryClaim {
    /// The short id the document cites (`C:` + this).
    pub id: String,
    pub kind: String,
    pub statement: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryDocRequest {
    pub context: korestra_domain::RequestContext,
    pub purpose: String,
    pub policy_epoch: String,
    pub budget: Budget,
    pub project_name: String,
    pub description: String,
    pub previous: Option<String>,
    pub changes: Vec<String>,
    pub claims: Vec<MemoryClaim>,
    /// `(n, of)` when this call writes one part of a larger document.
    pub part: Option<(usize, usize)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedDocument {
    pub content: String,
    /// Lines left with no valid citation, and so removed.
    pub lines_dropped: usize,
    /// Citations of ids that were not given, removed from their lines.
    pub unknown_citations: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryDocResult {
    pub document: ValidatedDocument,
    pub record: InvocationRecord,
}

/// The prompt a request produces. Public so a caller can size its parts by
/// the same text it will send.
pub fn memory_document_prompt(template: &str, req: &MemoryDocRequest) -> String {
    let mut claims = String::new();
    for c in &req.claims {
        claims.push_str(&claim_line(c));
    }
    let mut out = format!(
        "{SYSTEM_PREAMBLE}\n\n{template}\n\nPROJECT:\nName: {}\nDescription: {}\n",
        req.project_name,
        if req.description.trim().is_empty() {
            "(none given)"
        } else {
            req.description.trim()
        }
    );
    if let Some((n, of)) = req.part {
        out.push_str(&format!("\nPART: {n} of {of}\n"));
    }
    if !req.changes.is_empty() {
        out.push_str("\nCHANGES:\n");
        for c in &req.changes {
            out.push_str(&format!("- {c}\n"));
        }
    }
    if let Some(prev) = req.previous.as_deref().filter(|p| !p.trim().is_empty()) {
        out.push_str(&format!("\nPREVIOUS:\n{prev}\n"));
    }
    out.push_str(&format!("\nCLAIMS:\n{claims}"));
    out
}

fn claim_line(c: &MemoryClaim) -> String {
    format!("[C:{}] ({}) {}\n", c.id, c.kind, c.statement)
}

/// Tokens the prompt takes before any claim is listed.
pub fn memory_document_overhead_tokens(req: &MemoryDocRequest) -> usize {
    let empty = MemoryDocRequest {
        claims: vec![],
        ..req.clone()
    };
    estimate_tokens(&memory_document_prompt(MEMORY_DOCUMENT_PROMPT, &empty))
}

/// The tokens one claim line adds to the prompt.
pub fn memory_claim_tokens(c: &MemoryClaim) -> usize {
    estimate_tokens(&claim_line(c))
}

/// Split `[C:xxxx]` citations out of a line: (line without unknown ones,
/// known cited, unknown count).
fn citations(line: &str, allowed: &BTreeSet<String>) -> (String, usize, usize) {
    let mut out = String::new();
    let mut known = 0;
    let mut unknown = 0;
    let mut rest = line;
    while let Some(start) = rest.find("[C:") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 3..];
        match after.find(']') {
            Some(end) => {
                let id = after[..end].trim();
                if allowed.contains(id) {
                    known += 1;
                    out.push_str(&format!("[C:{id}]"));
                } else {
                    unknown += 1;
                }
                rest = &after[end + 1..];
            }
            None => {
                out.push_str(&rest[start..]);
                rest = "";
            }
        }
    }
    out.push_str(rest);
    (out.trim_end().to_string(), known, unknown)
}

/// Keep headings and lines that cite a given claim; remove citations of
/// anything else; drop every other line and any heading left empty.
pub fn validate_memory_document(text: &str, allowed: &BTreeSet<String>) -> ValidatedDocument {
    let text = strip_code_fence(text);
    let mut lines: Vec<String> = Vec::new();
    let mut lines_dropped = 0;
    let mut unknown_citations = 0;
    for raw in text.lines() {
        let line = raw.trim_end();
        if line.trim().is_empty() {
            if lines.last().is_some_and(|l| !l.is_empty()) {
                lines.push(String::new());
            }
            continue;
        }
        if line.trim_start().starts_with('#') {
            lines.push(line.to_string());
            continue;
        }
        let (kept, known, unknown) = citations(line, allowed);
        unknown_citations += unknown;
        if known == 0 {
            lines_dropped += 1;
            continue;
        }
        lines.push(kept);
    }
    // A heading with nothing under it (before the next heading of the same or
    // a higher level) says nothing.
    let level = |l: &str| {
        let t = l.trim_start();
        t.starts_with('#')
            .then(|| t.chars().take_while(|c| *c == '#').count())
    };
    let mut keep = vec![true; lines.len()];
    for i in 0..lines.len() {
        if let Some(lv) = level(&lines[i]) {
            let has_body = lines[i + 1..]
                .iter()
                .filter(|l| !l.is_empty())
                .take_while(|l| level(l).is_none_or(|n| n > lv))
                .any(|l| level(l).is_none());
            keep[i] = has_body;
        }
    }
    let mut content = String::new();
    let mut last_blank = true;
    for (line, k) in lines.iter().zip(keep) {
        if !k {
            continue;
        }
        if line.is_empty() {
            if !last_blank {
                content.push('\n');
            }
            last_blank = true;
            continue;
        }
        // A heading after a statement gets a blank line before it.
        if level(line).is_some() && !last_blank {
            content.push('\n');
        }
        content.push_str(line);
        content.push('\n');
        last_blank = false;
    }
    ValidatedDocument {
        content: content.trim_end().to_string() + "\n",
        lines_dropped,
        unknown_citations,
    }
}

/// A heading, the lines under it, and its sub-headings.
struct Section {
    key: String,
    line: String,
    body: Vec<String>,
    children: Vec<Section>,
}

fn heading_level(line: &str) -> Option<usize> {
    let t = line.trim_start();
    t.starts_with('#')
        .then(|| t.chars().take_while(|c| *c == '#').count())
}

fn sections(items: &[(usize, String, Vec<String>)]) -> Vec<Section> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < items.len() {
        let (level, line, body) = &items[i];
        let end = items[i + 1..]
            .iter()
            .position(|(l, _, _)| l <= level)
            .map_or(items.len(), |n| i + 1 + n);
        out.push(Section {
            key: line
                .trim()
                .trim_start_matches('#')
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .to_lowercase(),
            line: line.trim().to_string(),
            body: body.clone(),
            children: sections(&items[i + 1..end]),
        });
        i = end;
    }
    out
}

fn merge_sections(into: &mut Vec<Section>, from: Vec<Section>) {
    for s in from {
        match into.iter_mut().find(|t| t.key == s.key) {
            Some(t) => {
                t.body.extend(s.body);
                merge_sections(&mut t.children, s.children);
            }
            None => into.push(s),
        }
    }
}

fn render_sections(list: &[Section], out: &mut String) {
    for s in list {
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(&s.line);
        out.push('\n');
        for l in &s.body {
            out.push_str(l);
            out.push('\n');
        }
        render_sections(&s.children, out);
    }
}

/// Join documents written in parts: every part uses the same headings, and a
/// heading several parts wrote appears once, holding their lines in part
/// order (sub-headings likewise).
pub fn merge_memory_parts(parts: &[String]) -> String {
    let mut preamble: Vec<String> = Vec::new();
    let mut merged: Vec<Section> = Vec::new();
    for part in parts {
        let mut items: Vec<(usize, String, Vec<String>)> = Vec::new();
        for line in part
            .lines()
            .map(str::trim_end)
            .filter(|l| !l.trim().is_empty())
        {
            match heading_level(line) {
                Some(level) => items.push((level, line.to_string(), Vec::new())),
                None => match items.last_mut() {
                    Some((_, _, body)) => body.push(line.to_string()),
                    None => preamble.push(line.to_string()),
                },
            }
        }
        merge_sections(&mut merged, sections(&items));
    }
    let mut out = String::new();
    for l in &preamble {
        out.push_str(l);
        out.push('\n');
    }
    render_sections(&merged, &mut out);
    out.trim_end().to_string() + "\n"
}

/// One section of the memory document: a heading (empty for lines before
/// the first heading) and the lines under it, up to the next heading of any
/// level.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemorySection {
    pub heading: String,
    pub body: Vec<String>,
}

impl MemorySection {
    fn text(&self) -> String {
        let mut out = String::new();
        if !self.heading.is_empty() {
            out.push_str(&self.heading);
            out.push('\n');
        }
        for l in &self.body {
            out.push_str(l);
            out.push('\n');
        }
        out
    }

    /// The claim ids its lines cite.
    pub fn cites(&self, id: &str) -> bool {
        let mark = format!("[C:{id}]");
        self.body.iter().any(|l| l.contains(&mark))
    }

    pub fn tokens(&self) -> usize {
        estimate_tokens(&self.text())
    }
}

/// A document's sections, in order (blank lines are not kept).
pub fn split_memory_sections(doc: &str) -> Vec<MemorySection> {
    let mut out: Vec<MemorySection> = Vec::new();
    for line in strip_code_fence(doc).lines().map(str::trim_end) {
        if line.trim().is_empty() {
            continue;
        }
        if heading_level(line).is_some() {
            out.push(MemorySection {
                heading: line.trim().to_string(),
                body: Vec::new(),
            });
        } else {
            match out.last_mut() {
                Some(s) => s.body.push(line.to_string()),
                None => out.push(MemorySection {
                    heading: String::new(),
                    body: vec![line.to_string()],
                }),
            }
        }
    }
    out
}

/// Sections back into a document, a blank line between them.
pub fn render_memory_sections(sections: &[MemorySection]) -> String {
    let parts: Vec<String> = sections
        .iter()
        .map(MemorySection::text)
        .filter(|t| !t.is_empty())
        .collect();
    parts.join("\n")
}

/// One change an update answers, by the section numbers it was shown (1-based).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SectionEdit {
    Replace { section: usize, text: String },
    Append { section: usize, text: String },
    Insert { after: Option<usize>, text: String },
    Delete { section: usize },
}

/// Read an update's answer: blocks introduced by `@@ S<n>`, `@@ S<n> append`,
/// `@@ S<n> delete`, `@@ new after S<n>` or `@@ new`. Anything before the
/// first block, and any block it cannot read, is ignored.
pub fn parse_section_edits(answer: &str) -> Vec<SectionEdit> {
    fn number(word: &str) -> Option<usize> {
        let w = word.trim().trim_end_matches(':');
        w.strip_prefix('S')
            .or_else(|| w.strip_prefix('s'))
            .and_then(|n| n.parse().ok())
    }
    enum Head {
        Replace(usize),
        Append(usize),
        Insert(Option<usize>),
        Delete(usize),
        Unknown,
    }
    let head = |line: &str| -> Head {
        let words: Vec<String> = line
            .trim()
            .trim_start_matches('@')
            .split_whitespace()
            .map(|w| w.to_lowercase())
            .collect();
        match words
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>()
            .as_slice()
        {
            ["new"] => Head::Insert(None),
            ["new", "after", n] => Head::Insert(number(n)),
            [n] => number(n).map_or(Head::Unknown, Head::Replace),
            [n, "append"] => number(n).map_or(Head::Unknown, Head::Append),
            [n, "delete"] => number(n).map_or(Head::Unknown, Head::Delete),
            _ => Head::Unknown,
        }
    };
    let mut out = Vec::new();
    let mut current: Option<(Head, Vec<String>)> = None;
    let finish = |block: Option<(Head, Vec<String>)>, out: &mut Vec<SectionEdit>| {
        let Some((h, lines)) = block else { return };
        let text = lines.join("\n").trim().to_string();
        match h {
            Head::Replace(section) => out.push(SectionEdit::Replace { section, text }),
            Head::Append(section) => out.push(SectionEdit::Append { section, text }),
            Head::Insert(after) => out.push(SectionEdit::Insert { after, text }),
            Head::Delete(section) => out.push(SectionEdit::Delete { section }),
            Head::Unknown => {}
        }
    };
    for line in strip_code_fence(answer).lines() {
        if line.trim_start().starts_with("@@") {
            finish(current.take(), &mut out);
            current = Some((head(line), Vec::new()));
        } else if let Some((_, lines)) = current.as_mut() {
            lines.push(line.to_string());
        }
    }
    finish(current.take(), &mut out);
    out
}

/// What applying an update's edits did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EditsApplied {
    pub replaced: usize,
    pub appended: usize,
    pub added: usize,
    pub deleted: usize,
    /// Edits naming no section, or replacing/deleting one that was not shown.
    pub ignored: usize,
}

/// Apply edits to the sections they were written against. A section not
/// shown in full (`shown[i]` false) may only be appended to.
pub fn apply_section_edits(
    sections: Vec<MemorySection>,
    edits: &[SectionEdit],
    shown: &[bool],
) -> (Vec<MemorySection>, EditsApplied) {
    struct Slot {
        content: Vec<MemorySection>,
        after: Vec<MemorySection>,
    }
    let mut slots: Vec<Slot> = sections
        .into_iter()
        .map(|s| Slot {
            content: vec![s],
            after: Vec::new(),
        })
        .collect();
    let mut tail: Vec<MemorySection> = Vec::new();
    let mut done = EditsApplied::default();
    let index = |n: usize, len: usize| (1..=len).contains(&n).then(|| n - 1);
    for edit in edits {
        match edit {
            SectionEdit::Replace { section, .. } | SectionEdit::Delete { section }
                if !index(*section, slots.len()).is_some_and(|i| shown.get(i) == Some(&true)) =>
            {
                done.ignored += 1;
            }
            SectionEdit::Replace { section, text } => {
                slots[section - 1].content = split_memory_sections(text);
                done.replaced += 1;
            }
            SectionEdit::Delete { section } => {
                slots[section - 1].content.clear();
                done.deleted += 1;
            }
            SectionEdit::Append { section, text } => {
                let Some(i) = index(*section, slots.len()) else {
                    done.ignored += 1;
                    continue;
                };
                for part in split_memory_sections(text) {
                    if part.heading.is_empty() {
                        match slots[i].content.last_mut() {
                            Some(last) => last.body.extend(part.body),
                            None => slots[i].content.push(part),
                        }
                    } else {
                        slots[i].after.push(part);
                    }
                }
                done.appended += 1;
            }
            SectionEdit::Insert { after, text } => {
                let new = split_memory_sections(text);
                match after.and_then(|n| index(n, slots.len())) {
                    Some(i) => slots[i].after.extend(new),
                    None => tail.extend(new),
                }
                done.added += 1;
            }
        }
    }
    let mut out: Vec<MemorySection> = Vec::new();
    for slot in slots {
        out.extend(slot.content);
        out.extend(slot.after);
    }
    out.extend(tail);
    (out, done)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryUpdateRequest {
    pub context: korestra_domain::RequestContext,
    pub purpose: String,
    pub policy_epoch: String,
    pub budget: Budget,
    pub project_name: String,
    pub description: String,
    /// What the reviewer decided, in words (context only).
    pub decisions: Vec<String>,
    /// The current document's sections, and which are shown in full.
    pub sections: Vec<MemorySection>,
    pub shown: Vec<bool>,
    pub added: Vec<MemoryClaim>,
    /// (as the document was written from it, as it is now)
    pub changed: Vec<(MemoryClaim, MemoryClaim)>,
    pub withdrawn: Vec<MemoryClaim>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryUpdateResult {
    pub edits: Vec<SectionEdit>,
    pub record: InvocationRecord,
}

/// The prompt an update request produces.
pub fn memory_update_prompt(template: &str, req: &MemoryUpdateRequest) -> String {
    let mut out = format!(
        "{SYSTEM_PREAMBLE}\n\n{template}\n\nPROJECT:\nName: {}\nDescription: {}\n",
        req.project_name,
        if req.description.trim().is_empty() {
            "(none given)"
        } else {
            req.description.trim()
        }
    );
    if !req.decisions.is_empty() {
        out.push_str("\nDECISIONS:\n");
        for d in &req.decisions {
            out.push_str(&format!("- {d}\n"));
        }
    }
    out.push_str("\nMEMORY:\n");
    for (i, s) in req.sections.iter().enumerate() {
        if req.shown.get(i).copied().unwrap_or(true) {
            out.push_str(&format!("@@ S{}\n{}", i + 1, s.text()));
        } else {
            out.push_str(&format!(
                "@@ S{} (not shown: append only)\n{}\n",
                i + 1,
                if s.heading.is_empty() {
                    "(lines before the first heading)"
                } else {
                    &s.heading
                }
            ));
        }
    }
    let list = |out: &mut String, title: &str, lines: Vec<String>| {
        out.push_str(&format!("\n{title}:\n"));
        if lines.is_empty() {
            out.push_str("(none)\n");
        }
        for l in lines {
            out.push_str(&l);
        }
    };
    list(
        &mut out,
        "ADDED",
        req.added.iter().map(claim_line).collect(),
    );
    list(
        &mut out,
        "CHANGED",
        req.changed
            .iter()
            .map(|(was, now)| {
                format!(
                    "[C:{}] ({}) {} (was: {})\n",
                    now.id, now.kind, now.statement, was.statement
                )
            })
            .collect(),
    );
    list(
        &mut out,
        "WITHDRAWN",
        req.withdrawn
            .iter()
            .map(|c| format!("[C:{}] {}\n", c.id, c.statement))
            .collect(),
    );
    out
}

/// Tokens an update's prompt takes with no section shown in full (each
/// listed by its heading) — what is left of the budget is for section text.
pub fn memory_update_overhead_tokens(req: &MemoryUpdateRequest) -> usize {
    let outline = MemoryUpdateRequest {
        shown: vec![false; req.sections.len()],
        ..req.clone()
    };
    estimate_tokens(&memory_update_prompt(MEMORY_UPDATE_PROMPT, &outline))
}

impl ModelService {
    /// Write (a part of) the memory document. Enforced here: nothing
    /// secret-shaped is sent, the budget is checked first, the prompt must
    /// fit the model's window, and what comes back keeps only lines citing
    /// the claims given.
    pub async fn run_memory_document(
        &self,
        request: &MemoryDocRequest,
    ) -> Result<MemoryDocResult, GatewayError> {
        let (prompt_version, template) = self
            .registry
            .get(MEMORY_DOCUMENT_PROMPT_ID, MEMORY_DOCUMENT_PROMPT_VERSION)?;
        if contains_secret_shape(&request.project_name)
            || contains_secret_shape(&request.description)
            || request
                .previous
                .as_deref()
                .is_some_and(contains_secret_shape)
            || request.changes.iter().any(|c| contains_secret_shape(c))
            || request
                .claims
                .iter()
                .any(|c| contains_secret_shape(&c.statement) || contains_secret_shape(&c.kind))
        {
            return Err(GatewayError::SecretInEvidence);
        }
        self.check_budget(request.budget).await?;
        let prompt_text = memory_document_prompt(&template, request);
        let started = std::time::Instant::now();
        let (response, attempts) = self.call_streamed(prompt_text).await?;
        let allowed: BTreeSet<String> = request.claims.iter().map(|c| c.id.clone()).collect();
        let document = validate_memory_document(&response.text, &allowed);
        {
            let mut remaining = self.remaining_budget_micros.lock().await;
            *remaining = remaining.saturating_sub(response.cost_micros);
        }
        Ok(MemoryDocResult {
            document,
            record: InvocationRecord {
                tenant_id: request.context.tenant_id,
                principal_id: request.context.principal_id,
                purpose: request.purpose.clone(),
                prompt_id: MEMORY_DOCUMENT_PROMPT_ID.to_string(),
                prompt_version,
                model_id: self.provider.model_id(),
                schema_version: "memory-document-v1".into(),
                policy_epoch: request.policy_epoch.clone(),
                status: InvocationStatus::Succeeded,
                cost_micros: response.cost_micros,
                latency_ms: started.elapsed().as_millis() as u64,
                attempts,
            },
        })
    }
}

impl ModelService {
    /// Update the memory document: the model reads it (each section by its
    /// number) with what changed, and answers edits to the sections that
    /// change. Nothing secret-shaped is sent; the prompt must fit.
    pub async fn run_memory_update(
        &self,
        request: &MemoryUpdateRequest,
    ) -> Result<MemoryUpdateResult, GatewayError> {
        let (prompt_version, template) = self
            .registry
            .get(MEMORY_UPDATE_PROMPT_ID, MEMORY_UPDATE_PROMPT_VERSION)?;
        let section_secret = request
            .sections
            .iter()
            .zip(request.shown.iter().chain(std::iter::repeat(&true)))
            .any(|(s, shown)| {
                contains_secret_shape(&s.heading) || (*shown && contains_secret_shape(&s.text()))
            });
        if section_secret
            || contains_secret_shape(&request.project_name)
            || contains_secret_shape(&request.description)
            || request.decisions.iter().any(|d| contains_secret_shape(d))
            || request
                .added
                .iter()
                .chain(request.changed.iter().flat_map(|(old, now)| [old, now]))
                .chain(request.withdrawn.iter())
                .any(|c| contains_secret_shape(&c.statement) || contains_secret_shape(&c.kind))
        {
            return Err(GatewayError::SecretInEvidence);
        }
        self.check_budget(request.budget).await?;
        let prompt_text = memory_update_prompt(&template, request);
        let started = std::time::Instant::now();
        let (response, attempts) = self.call_streamed(prompt_text).await?;
        {
            let mut remaining = self.remaining_budget_micros.lock().await;
            *remaining = remaining.saturating_sub(response.cost_micros);
        }
        Ok(MemoryUpdateResult {
            edits: parse_section_edits(&response.text),
            record: InvocationRecord {
                tenant_id: request.context.tenant_id,
                principal_id: request.context.principal_id,
                purpose: request.purpose.clone(),
                prompt_id: MEMORY_UPDATE_PROMPT_ID.to_string(),
                prompt_version,
                model_id: self.provider.model_id(),
                schema_version: "memory-update-v1".into(),
                policy_epoch: request.policy_epoch.clone(),
                status: InvocationStatus::Succeeded,
                cost_micros: response.cost_micros,
                latency_ms: started.elapsed().as_millis() as u64,
                attempts,
            },
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(list: &[&str]) -> BTreeSet<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn only_cited_lines_survive_and_unknown_citations_are_removed() {
        let doc = "```markdown\n# Overview\n\nThis project is great.\n- Uses PostgreSQL. [C:aaaa1111]\n\
                   - Mixed [C:aaaa1111][C:ffffffff]\n\n## Empty\n\n## Decisions\n- Friday deploys [C:ffffffff]\n```";
        let v = validate_memory_document(doc, &ids(&["aaaa1111"]));
        assert_eq!(
            v.content,
            "# Overview\n\n- Uses PostgreSQL. [C:aaaa1111]\n- Mixed [C:aaaa1111]\n"
        );
        assert_eq!(
            v.lines_dropped, 2,
            "the uncited sentence and the unknown-only line"
        );
        assert_eq!(v.unknown_citations, 2);
    }

    #[test]
    fn parts_are_merged_under_the_headings_they_share() {
        let a = "# Demo\n\n## Decisions and why\n- A [C:1]\n\n### Storage\n- S1 [C:2]\n";
        let b = "# Demo\n## What the project is\n- W [C:3]\n## Decisions  and why\n- B [C:4]\n### Storage\n- S2 [C:5]\n";
        assert_eq!(
            merge_memory_parts(&[a.to_string(), b.to_string()]),
            "# Demo\n\n## Decisions and why\n- A [C:1]\n- B [C:4]\n\n### Storage\n- S1 [C:2]\n- S2 [C:5]\n\n## What the project is\n- W [C:3]\n"
        );
    }

    #[test]
    fn an_update_answer_edits_several_sections_and_leaves_the_others_as_they_were() {
        let doc = "# Shop\n\n## Architecture and parts\n- Orders live in MySQL. [C:a]\n- The API is Rust. [C:b]\n\n## Plans and pending work\n- Reporting moves to MySQL replicas. [C:c]\n\n## Open questions\n- Who hosts it? [C:d]\n";
        let sections = split_memory_sections(doc);
        assert_eq!(sections.len(), 4);
        assert_eq!(sections[1].heading, "## Architecture and parts");
        let answer = "Here you go.\n@@ S2\n## Architecture and parts\n- Orders live in PostgreSQL. [C:e]\n- The API is Rust. [C:b]\n@@ S3\n## Plans and pending work\n- Reporting reads PostgreSQL replicas. [C:c][C:e]\n@@ s4 append\n- Backups run nightly. [C:f]\n@@ new after S2\n### Storage\n- Two replicas. [C:e]\n@@ S9 delete\n@@ S1 bogus\n";
        let edits = parse_section_edits(answer);
        assert_eq!(edits.len(), 5, "{edits:?}");
        let (out, done) = apply_section_edits(sections, &edits, &[true; 4]);
        assert_eq!(
            render_memory_sections(&out),
            "# Shop\n\n## Architecture and parts\n- Orders live in PostgreSQL. [C:e]\n- The API is Rust. [C:b]\n\n### Storage\n- Two replicas. [C:e]\n\n## Plans and pending work\n- Reporting reads PostgreSQL replicas. [C:c][C:e]\n\n## Open questions\n- Who hosts it? [C:d]\n- Backups run nightly. [C:f]\n"
        );
        assert_eq!(
            done,
            EditsApplied {
                replaced: 2,
                appended: 1,
                added: 1,
                deleted: 0,
                ignored: 1
            }
        );
    }

    #[test]
    fn a_section_not_shown_can_only_be_appended_to() {
        let sections = split_memory_sections("## A\n- a [C:a]\n## B\n- b [C:b]\n");
        let edits = parse_section_edits(
            "@@ S2\n## B\n- replaced [C:b]\n@@ S2 delete\n@@ S2 append\n- more [C:c]\n@@ S1 delete\n",
        );
        let (out, done) = apply_section_edits(sections, &edits, &[true, false]);
        assert_eq!(
            render_memory_sections(&out),
            "## B\n- b [C:b]\n- more [C:c]\n"
        );
        assert_eq!((done.ignored, done.appended, done.deleted), (2, 1, 1));
    }

    #[test]
    fn an_update_prompt_shows_every_section_by_number_and_what_changed() {
        let c = |id: &str, s: &str| MemoryClaim {
            id: id.into(),
            kind: "fact".into(),
            statement: s.into(),
        };
        let req = MemoryUpdateRequest {
            context: korestra_domain::RequestContext::new(
                korestra_domain::TenantId::new(),
                korestra_domain::PrincipalId::new(),
            ),
            purpose: "memory_document".into(),
            policy_epoch: "local".into(),
            budget: Budget {
                max_total_cost_micros: u64::MAX,
            },
            project_name: "Shop".into(),
            description: String::new(),
            decisions: vec!["approved: PostgreSQL".into()],
            sections: split_memory_sections("## A\n- a [C:a]\n## B\n- b [C:b]\n"),
            shown: vec![true, false],
            added: vec![c("e", "Orders live in PostgreSQL.")],
            changed: vec![(c("b", "old b"), c("b", "new b"))],
            withdrawn: vec![c("a", "Orders live in MySQL.")],
        };
        let p = memory_update_prompt(MEMORY_UPDATE_PROMPT, &req);
        assert!(p.contains("\nMEMORY:\n@@ S1\n## A\n- a [C:a]\n@@ S2 (not shown: append only)\n## B\n\nADDED:\n[C:e] (fact) Orders live in PostgreSQL.\n\nCHANGED:\n[C:b] (fact) new b (was: old b)\n\nWITHDRAWN:\n[C:a] Orders live in MySQL.\n"), "{p}");
        assert!(!p.contains("- b [C:b]"), "not shown: {p}");
        assert!(p.contains("DECISIONS:\n- approved: PostgreSQL\n"), "{p}");
    }

    #[test]
    fn a_heading_keeps_its_subsections() {
        let doc = "# A\n## B\n- x [C:1]\n# C\n";
        let v = validate_memory_document(doc, &ids(&["1"]));
        assert_eq!(v.content, "# A\n\n## B\n- x [C:1]\n");
    }
}
