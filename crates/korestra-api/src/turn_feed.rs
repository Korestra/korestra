// SPDX-License-Identifier: Apache-2.0
//! What a thinking chat is doing, for pages following it live.
//!
//! One feed per chat session with a pending turn, in this process: the turn
//! publishes its events, the Server-Sent Events route replays the state so
//! far and then forwards what comes next. A finished feed is kept briefly so
//! a page that connects just after the end still gets `done`.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde::Serialize;
use tokio::sync::broadcast;
use uuid::Uuid;

use crate::chat::{ToolStep, TurnEvent};

/// Everything a page needs to draw the turn as it stands.
#[derive(Debug, Clone, Default, Serialize)]
pub struct FeedState {
    pub status: String,
    /// Finished tool steps, in order.
    pub steps: Vec<ToolStep>,
    /// The step running now, if any: `(tool, detail)`.
    pub running: Option<(String, String)>,
    /// The answer text streamed so far.
    pub text: String,
    /// What the model has written while thinking, over the whole turn
    /// (at most `MAX_THINKING_CHARS`).
    pub thinking: String,
    #[serde(skip)]
    thinking_chars: usize,
    /// A command waiting for the person to allow it.
    pub approval: Option<Approval>,
    /// A question waiting for the person's answer.
    pub question: Option<Question>,
    /// How full the model's context is.
    pub context: Option<crate::chat::ContextUse>,
    /// Tokens and cost of this turn so far, updated after each model call.
    pub usage: Option<crate::model_usage::Spend>,
    pub done: bool,
}

/// Identifies an MCP server tool call awaiting approval.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize)]
pub struct McpApproval {
    pub server: String,
    pub tool: String,
}

/// Scope of an approval decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalScope {
    /// Allow this single call only.
    #[default]
    Once,
    /// Always allow this specific MCP tool on its server.
    Tool,
    /// Always allow all operations from this MCP server.
    Server,
}

/// The person's answer to an approval prompt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ApprovalDecision {
    pub run: bool,
    pub always_allow: ApprovalScope,
}

/// A command the chat wants to run, waiting for the person.
#[derive(Debug, Clone, Serialize)]
pub struct Approval {
    pub id: Uuid,
    pub command: String,
    /// Where it would run ("this machine", or another place's name).
    pub place: String,
    /// What the project's chat allow-list check found, for the card.
    #[serde(default)]
    pub check: String,
    /// Present when this approval is for an MCP server tool call.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mcp: Option<McpApproval>,
}

/// A question the chat asks the person: fixed options,
/// and always "Something else" for their own words.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize)]
pub struct Question {
    pub id: Uuid,
    pub question: String,
    pub options: Vec<QuestionOption>,
    /// Several options may be picked.
    #[serde(default)]
    pub multiple: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize)]
pub struct QuestionOption {
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

/// What the person answered: labels of the question's own options, and/or
/// their own words ("Something else").
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, serde::Deserialize)]
pub struct QuestionAnswer {
    #[serde(default)]
    pub chose: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub other: Option<String>,
}

impl Question {
    /// The answer as the question allows it, or why not.
    pub fn check(&self, answer: &QuestionAnswer) -> Result<QuestionAnswer, &'static str> {
        let other = answer
            .other
            .as_deref()
            .map(str::trim)
            .filter(|o| !o.is_empty())
            .map(String::from);
        let mut chose: Vec<String> = Vec::new();
        for label in &answer.chose {
            if !self.options.iter().any(|o| &o.label == label) {
                return Err("not_an_option");
            }
            if !chose.contains(label) {
                chose.push(label.clone());
            }
        }
        if chose.is_empty() && other.is_none() {
            return Err("empty_answer");
        }
        if chose.len() > 1 && !self.multiple {
            return Err("one_option_only");
        }
        Ok(QuestionAnswer { chose, other })
    }
}

#[derive(Debug, Clone)]
pub enum FeedMsg {
    Event(Box<TurnEvent>),
    Done,
}

pub struct Feed {
    state: Mutex<FeedState>,
    tx: broadcast::Sender<FeedMsg>,
    finished_at: Mutex<Option<Instant>>,
    /// The person asked the turn to stop.
    stop: tokio::sync::Notify,
    /// Commands waiting for the person's answer, by approval id.
    waiting: Mutex<HashMap<Uuid, tokio::sync::oneshot::Sender<ApprovalDecision>>>,
    /// Questions waiting for the person's answer, by question id.
    questions: Mutex<HashMap<Uuid, (Question, tokio::sync::oneshot::Sender<QuestionAnswer>)>>,
    /// Whose turn this is: who follows it live and answers its approvals
    /// and questions.
    asker: Uuid,
}

impl Feed {
    /// Ask the turn to stop; `false` when it has already finished.
    pub fn request_stop(&self) -> bool {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if s.done {
            return false;
        }
        s.status = "Stopping…".into();
        drop(s);
        // A permit is kept if the turn is not waiting yet.
        self.stop.notify_one();
        true
    }

    /// Resolves when the person asks the turn to stop.
    pub async fn stopped(&self) {
        self.stop.notified().await
    }

    /// Wait for the person to allow or refuse a command or MCP tool call; the
    /// receiver errs when the feed goes away first.
    pub fn ask(&self, id: Uuid) -> tokio::sync::oneshot::Receiver<ApprovalDecision> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.waiting
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id, tx);
        rx
    }

    /// The person's answer; `false` when nothing waits under `id`.
    pub fn answer(&self, id: Uuid, run: bool) -> bool {
        self.answer_with(
            id,
            ApprovalDecision {
                run,
                always_allow: ApprovalScope::Once,
            },
        )
    }

    /// The person's answer with an optional always-allow scope; `false` when
    /// nothing waits under `id`.
    pub fn answer_with(&self, id: Uuid, decision: ApprovalDecision) -> bool {
        match self
            .waiting
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&id)
        {
            Some(tx) => tx.send(decision).is_ok(),
            None => false,
        }
    }

    /// Forget a question nobody answered (timed out).
    pub fn withdraw(&self, id: Uuid) {
        self.waiting
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&id);
        self.questions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&id);
    }

    /// Who asked this turn.
    pub fn asker(&self) -> Uuid {
        self.asker
    }

    /// Wait for the person's answer to `question`; the receiver errs when
    /// the feed goes away first.
    pub fn ask_question(
        &self,
        question: Question,
    ) -> tokio::sync::oneshot::Receiver<QuestionAnswer> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.questions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(question.id, (question, tx));
        rx
    }

    /// The person's answer to a waiting question: `Ok(None)` when nothing
    /// waits under `id`, `Err` when the answer does not fit the question.
    pub fn answer_question(
        &self,
        id: Uuid,
        answer: &QuestionAnswer,
    ) -> Result<Option<QuestionAnswer>, &'static str> {
        let mut waiting = self.questions.lock().unwrap_or_else(|e| e.into_inner());
        let Some((question, _)) = waiting.get(&id) else {
            return Ok(None);
        };
        let checked = question.check(answer)?;
        let Some((_, tx)) = waiting.remove(&id) else {
            return Ok(None);
        };
        Ok(tx.send(checked.clone()).is_ok().then_some(checked))
    }

    pub fn publish(&self, e: TurnEvent) {
        {
            let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
            match &e {
                TurnEvent::Status { text } => s.status = text.clone(),
                TurnEvent::ToolStart { tool, detail } => {
                    s.running = Some((tool.clone(), detail.clone()));
                }
                TurnEvent::ToolDone { step } => {
                    s.running = None;
                    s.steps.push(step.clone());
                }
                TurnEvent::Text { delta } => s.text.push_str(delta),
                TurnEvent::Thinking { delta } => {
                    let room = crate::chat::MAX_THINKING_CHARS.saturating_sub(s.thinking_chars);
                    let mut added = 0usize;
                    for ch in delta.chars().take(room) {
                        s.thinking.push(ch);
                        added += 1;
                    }
                    s.thinking_chars += added;
                }
                TurnEvent::Reset => s.text.clear(),
                TurnEvent::Approval {
                    id,
                    command,
                    place,
                    check,
                    mcp,
                } => {
                    s.approval = Some(Approval {
                        id: *id,
                        command: command.clone(),
                        place: place.clone(),
                        check: check.clone(),
                        mcp: mcp.clone(),
                    })
                }
                TurnEvent::Approved { id, .. } => {
                    if s.approval.as_ref().is_some_and(|a| a.id == *id) {
                        s.approval = None;
                    }
                }
                TurnEvent::Question(q) => s.question = Some(q.clone()),
                TurnEvent::Answered { id, .. } => {
                    if s.question.as_ref().is_some_and(|q| q.id == *id) {
                        s.question = None;
                    }
                }
                TurnEvent::Context(used) => s.context = Some(*used),
                TurnEvent::Usage(spend) => s.usage = Some(spend.clone()),
            }
        }
        let _ = self.tx.send(FeedMsg::Event(Box::new(e)));
    }

    pub fn finish(&self) {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if s.done {
            return;
        }
        s.done = true;
        drop(s);
        *self.finished_at.lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
        let _ = self.tx.send(FeedMsg::Done);
    }

    /// Subscribe first, then read the state: nothing published in between
    /// is lost (it may arrive twice, which a page tolerates).
    pub fn follow(&self) -> (FeedState, broadcast::Receiver<FeedMsg>) {
        let rx = self.tx.subscribe();
        (
            self.state.lock().unwrap_or_else(|e| e.into_inner()).clone(),
            rx,
        )
    }

    pub fn state(&self) -> FeedState {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

/// Ensures a feed is marked finished even if the spawned turn panics or returns early.
pub struct FinishGuard(Arc<Feed>);

impl FinishGuard {
    pub fn new(feed: Arc<Feed>) -> Self {
        Self(feed)
    }
}

impl Drop for FinishGuard {
    fn drop(&mut self) {
        self.0.finish();
    }
}

const KEEP_FINISHED: Duration = Duration::from_secs(120);

fn hub() -> &'static Mutex<HashMap<Uuid, Arc<Feed>>> {
    static HUB: OnceLock<Mutex<HashMap<Uuid, Arc<Feed>>>> = OnceLock::new();
    HUB.get_or_init(|| Mutex::new(HashMap::new()))
}

/// A fresh feed for a session's new turn (replacing any earlier one), asked
/// by `asker`.
pub fn open(session: Uuid, asker: Uuid) -> Arc<Feed> {
    let (tx, _) = broadcast::channel(1024);
    let feed = Arc::new(Feed {
        state: Mutex::new(FeedState {
            status: "Starting…".into(),
            ..Default::default()
        }),
        tx,
        finished_at: Mutex::new(None),
        stop: tokio::sync::Notify::new(),
        waiting: Mutex::new(HashMap::new()),
        questions: Mutex::new(HashMap::new()),
        asker,
    });
    let replaced = {
        let mut map = hub().lock().unwrap_or_else(|e| e.into_inner());
        map.retain(|_, f| {
            f.finished_at
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_none_or(|t| t.elapsed() < KEEP_FINISHED)
        });
        map.insert(session, feed.clone())
    };
    if let Some(old) = replaced {
        old.finish();
    }
    feed
}

pub fn get(session: Uuid) -> Option<Arc<Feed>> {
    hub()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&session)
        .cloned()
}
