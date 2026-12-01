// SPDX-License-Identifier: Apache-2.0
//! What earlier turns read, kept and given back:
//! a
//! follow-up continues the conversation's agent loop instead of reading
//! everything again.
//!
//! A turn's transcript (V35 `chat_messages.transcript`) holds its tool calls
//! and results as the model saw them, its answer with the citation ids, the
//! items it handed out and what it read. Before a later turn uses one,
//! everything it read is re-authorized for this caller, exactly as a reply's
//! citations are.

use std::collections::{BTreeMap, BTreeSet};

use korestra_model::AgentMessage;
use serde_json::{json, Value};
use uuid::Uuid;

use super::{
    truncate_chars, withdrawn_turns, Agent, ChatError, CitedRef, HistoryEntry, ReplyCitation,
    ReplySection,
};

/// Version of the stored shape.
const TRANSCRIPT_VERSION: u64 = 1;
/// One stored tool-result message is at most this long; the model's own
/// messages (a file it wrote with `create_file` among them) are kept whole.
const STORED_MESSAGE_CHARS: usize = 100_000;

/// An earlier turn given back: the messages between its question and its
/// answer, and its answer with the citation ids in place.
pub(super) struct Earlier {
    pub messages: Vec<AgentMessage>,
    pub answer: String,
    /// The question exactly as it was sent (its files' text included), so
    /// the prompt begins the same as before and stays cached.
    pub question: Option<String>,
}

impl Earlier {
    /// About how many input tokens the turn takes, question included.
    pub fn tokens(&self) -> usize {
        self.messages
            .iter()
            .map(|m| m.estimated_tokens() + 4)
            .sum::<usize>()
            + korestra_model::estimate_tokens(&self.answer)
            + self
                .question
                .as_deref()
                .map(korestra_model::estimate_tokens)
                .unwrap_or(0)
            + 8
    }
}

/// What a citation rests on, as a reply's citations are stored.
fn rests_on(c: &ReplyCitation) -> Option<CitedRef> {
    let id = match c.kind.as_str() {
        "claim" => c.claim_id,
        "live" | "web" | "mcp" | "file" => c.source_id,
        _ => c.revision_id,
    }?;
    Some(CitedRef {
        kind: c.kind.clone(),
        id,
    })
}

/// The answer as the model wrote it: each section with its ids.
fn answer_with_ids(sections: &[ReplySection]) -> String {
    sections
        .iter()
        .map(|s| {
            let ids: String = s
                .citations
                .iter()
                .filter(|c| !c.ref_id.is_empty())
                .map(|c| format!("[{}]", c.ref_id))
                .collect();
            if ids.is_empty() {
                s.text.trim_end().to_string()
            } else {
                format!("{} {ids}", s.text.trim_end())
            }
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}

impl<'a> Agent<'_, 'a> {
    /// The earlier turns whose transcript this turn continues, by the
    /// history index of their answer — the most recent run of turns that
    /// each kept one, within the window the model sees, every one of them
    /// still readable by this caller. Their items are citable again.
    pub(super) async fn earlier_turns(
        &mut self,
        history: &[HistoryEntry],
        transcripts: &[Option<Value>],
        start: usize,
        withdrawn: &[usize],
    ) -> Result<BTreeMap<usize, Earlier>, ChatError> {
        // The newest answers first, until one has no transcript.
        let mut run: Vec<(usize, &Value)> = Vec::new();
        for i in (start..history.len()).rev() {
            if history[i].role != "assistant" {
                continue;
            }
            match transcripts.get(i).and_then(|t| t.as_ref()) {
                Some(t)
                    if !withdrawn.contains(&i)
                        && t["version"].as_u64() == Some(TRANSCRIPT_VERSION) =>
                {
                    run.push((i, t))
                }
                _ => break,
            }
        }
        if run.is_empty() {
            return Ok(BTreeMap::new());
        }
        // Everything each read, checked now — as a reply's citations are.
        let read: Vec<HistoryEntry> = run
            .iter()
            .map(|(_, t)| HistoryEntry {
                role: "assistant".into(),
                text: String::new(),
                citations: serde_json::from_value(t["read"].clone()).unwrap_or_default(),
            })
            .collect();
        let refused = withdrawn_turns(
            self.turn.pool,
            &self.answers,
            self.turn.context,
            self.turn.project,
            self.turn.scope.as_ref(),
            &read,
        )
        .await?;
        // A refused one ends the run: what came after it numbered from it.
        let usable = refused.iter().min().copied().unwrap_or(run.len());
        let mut out = BTreeMap::new();
        for (i, t) in run.into_iter().take(usable).rev() {
            self.restore(t);
            let messages = t["messages"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|m| AgentMessage {
                    role: m["role"].as_str().unwrap_or("user").to_string(),
                    content: m["content"].as_str().unwrap_or("").to_string(),
                    parts: Vec::new(),
                })
                .collect();
            out.insert(
                i,
                Earlier {
                    messages,
                    answer: t["answer"].as_str().unwrap_or("").to_string(),
                    question: t["question"].as_str().map(str::to_string),
                },
            );
        }
        Ok(out)
    }

    /// Make an earlier turn's items citable again, its numbering continued.
    fn restore(&mut self, t: &Value) {
        if let Ok(items) =
            serde_json::from_value::<BTreeMap<String, ReplyCitation>>(t["items"].clone())
        {
            self.cite.extend(items);
        }
        for (claim, id) in t["claims"].as_object().into_iter().flatten() {
            if let (Ok(claim), Some(id)) = (claim.parse::<Uuid>(), id.as_str()) {
                self.claims.insert(claim, id.to_string());
            }
        }
        for (id, e) in t["excerpts"].as_object().into_iter().flatten() {
            if let Ok(e) = serde_json::from_value::<(Uuid, String, String)>(e.clone()) {
                self.excerpts.insert(id.clone(), e);
            }
        }
        for (key, id) in t["live"].as_object().into_iter().flatten() {
            if let Some(id) = id.as_str() {
                self.live_ids.insert(key.clone(), id.to_string());
                self.live_keys.insert(id.to_string(), key.clone());
            }
        }
    }

    /// This turn's transcript: the messages after the question, the answer
    /// with its ids, every item handed out (earlier turns' included, so the
    /// next turn continues the numbering) and what was read.
    pub(super) fn transcript(
        &self,
        messages: &[AgentMessage],
        question_at: usize,
        sections: &[ReplySection],
    ) -> Value {
        let stored: Vec<Value> = messages
            .iter()
            .skip(question_at + 1)
            .map(|m| {
                let mut content = if m.role == "assistant" {
                    m.content.clone()
                } else {
                    truncate_chars(&m.content, STORED_MESSAGE_CHARS)
                };
                for p in &m.parts {
                    content.push_str(&format!("\n[{} shown: {}]", p.kind.as_str(), p.name));
                }
                json!({"role": m.role, "content": content})
            })
            .collect();
        let mut read: Vec<CitedRef> = Vec::new();
        let mut seen = BTreeSet::new();
        for r in self.cite.values().filter_map(rests_on) {
            if seen.insert((r.kind.clone(), r.id)) {
                read.push(r);
            }
        }
        let question = messages.get(question_at).map(|m| {
            let mut q = m.content.clone();
            for p in &m.parts {
                q.push_str(&format!("\n[{} shown: {}]", p.kind.as_str(), p.name));
            }
            q
        });
        json!({
            "version": TRANSCRIPT_VERSION,
            "question": question,
            "messages": stored,
            "answer": answer_with_ids(sections),
            "items": self.cite,
            "claims": self.claims.iter().map(|(k, v)| (k.to_string(), json!(v))).collect::<serde_json::Map<_, _>>(),
            "excerpts": self.excerpts,
            "live": self.live_ids,
            "read": read,
        })
    }
}
