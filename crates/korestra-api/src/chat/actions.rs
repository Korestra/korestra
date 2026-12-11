// SPDX-License-Identifier: Apache-2.0
//! Proposals, commands, questions, feedback, file creation, and stored-memory/source tools.

use std::collections::BTreeMap;

use korestra_model::ToolCall;
use korestra_storage::answer::AnswerQuery;
use uuid::Uuid;

use super::*;

impl<'a> Agent<'_, 'a> {
    /// The marks of the items of `reads` with passages matching Korestra's own
    /// words. A failed lookup marks nothing.
    pub(super) async fn own_words_marks(
        &self,
        reads: &[crate::own_words::Read],
    ) -> Vec<serde_json::Value> {
        if reads.is_empty() {
            return Vec::new();
        }
        crate::own_words::notes_for(
            self.turn.pool,
            self.turn.evidence,
            *self.turn.context.tenant_id.as_uuid(),
            *self.turn.project.as_uuid(),
            reads,
        )
        .await
        .unwrap_or_else(|e| {
            tracing::warn!(error = %e, concat!("reads could not be checked for ", korestra_domain::product!(), "'s own words"));
            Vec::new()
        })
    }

    /// The proposing tools (memory corrections, conflict answers, a new
    /// agent): a person's chat, not an agent's run.
    pub(super) fn proposals_on(&self) -> bool {
        self.proposer.is_some() && self.turn.agent.is_none()
    }

    /// A write tool is
    /// offered in a person's chat, under its connector — readable here — and
    /// only where the project links a place of that kind to write to.
    pub(super) fn write_offered(&self, tool: &str) -> bool {
        let provider = match tool {
            "propose_jira_issue" => "jira",
            "propose_google_doc" => "google_drive",
            "propose_slack_message" => "slack",
            _ => return false,
        };
        self.proposals_on()
            && self.live_for(provider).is_some()
            && !self.all_containers(provider).is_empty()
    }

    /// `propose_agent`: a card the person applies.
    pub(super) async fn propose_agent(
        &mut self,
        args: &serde_json::Value,
    ) -> Result<(String, serde_json::Value), String> {
        let body = crate::custom_agents::body_from_proposal(args, true)?;
        let proposer = self.proposer.as_mut().ok_or("not available here")?;
        let action = proposer
            .propose_agent(
                self.turn.pool,
                crate::ActorScope::from_context(self.turn.context, *self.turn.project.as_uuid()),
                self.turn.feedback_chat,
                args,
                &body,
            )
            .await?;
        Ok((
            "proposed: the person applies it".into(),
            serde_json::json!({
                "proposed": action.summary,
                "note": "nothing is created until the person presses Apply; variables without a \
                         value are typed in afterwards on the Agents page",
            }),
        ))
    }

    /// `list_agents`: definitions, never
    /// a value.
    pub(super) async fn list_agents(
        &mut self,
        name: &str,
    ) -> Result<(String, serde_json::Value), String> {
        let rows = crate::custom_agents::load_all(
            self.turn.pool,
            *self.turn.context.tenant_id.as_uuid(),
            *self.turn.project.as_uuid(),
        )
        .await
        .map_err(|e| e.to_string())?;
        let out =
            crate::custom_agents::agents_for_chat(&rows, Some(name).filter(|n| !n.is_empty()))?;
        let n = out["agents"].as_array().map_or(0, Vec::len);
        Ok((format!("{n} agent(s)"), out))
    }

    /// `propose_agent_change`: an `update_agent` card.
    pub(super) async fn propose_agent_change(
        &mut self,
        args: &serde_json::Value,
    ) -> Result<(String, serde_json::Value), String> {
        let proposer = self.proposer.as_mut().ok_or("not available here")?;
        let action = proposer
            .propose_agent_change(
                self.turn.pool,
                *self.turn.context.tenant_id.as_uuid(),
                *self.turn.project.as_uuid(),
                *self.turn.context.principal_id.as_uuid(),
                args,
            )
            .await?;
        Ok((
            "proposed: a project admin applies it".into(),
            serde_json::json!({
                "proposed": action.summary,
                "note": "nothing changes until a person who may edit agents presses Apply",
            }),
        ))
    }

    /// `run_command`: its output comes back
    /// as an L item, secret values replaced by their names.
    pub(super) async fn run_command(
        &mut self,
        args: &serde_json::Value,
    ) -> Result<(String, serde_json::Value), String> {
        let text_of = |k: &str| {
            args.get(k)
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string()
        };
        let command = text_of("command");
        if command.trim().is_empty() {
            return Err("give the command: {\"command\": \"…\"}".into());
        }
        let cwd = text_of("cwd");
        // Shown when the step is opened, run or not.
        self.step_command = Some(StepCommand {
            command: withhold_secret_lines(&command).0,
            cwd: Some(cwd.clone()).filter(|c| !c.trim().is_empty()),
            place: String::new(),
            status: String::new(),
            output: String::new(),
        });
        let timeout = args
            .get("timeout_secs")
            .and_then(|v| v.as_u64().or_else(|| v.as_str()?.trim().parse().ok()));
        // An agent's commands go where its tags say; a chat's where the model
        // chose, once the person allows it.
        let chat_place;
        let (spec, place) = match (self.turn.agent, self.turn.commands) {
            (Some(a), _) => {
                if self.turn.unattended {
                    return Err(
                        "a scheduled run cannot run a command. Start the agent yourself and \
                         allow each command."
                            .into(),
                    );
                }
                (&a.spec, &a.place)
            }
            (None, Some(c)) => {
                let (named, tags) = c.picked(args);
                chat_place = c
                    .place(
                        self.turn.pool,
                        *self.turn.context.tenant_id.as_uuid(),
                        *self.turn.project.as_uuid(),
                        named.as_deref(),
                        &tags,
                    )
                    .await?;
                if let Some(s) = self.step_command.as_mut() {
                    s.place = chat_place.label();
                }
                // The project's chat allow-list: outside it, a command never
                // starts and nobody is asked.
                let list = chat_allow_list();
                if let Err(why) = crate::commands::allowed(&command, &list) {
                    return Err(format!(
                        "not run: not on this project's chat allow-list — {} (Settings → Agent \
                         → Commands a chat may run)",
                        why.replace(" for this agent", "")
                    ));
                }
                let check = if list.is_empty() {
                    "No allow-list is set for this project's chats: any command may run once \
                     you allow it."
                        .to_string()
                } else {
                    format!(
                        "On this project's chat allow-list: every part begins with one of {}.",
                        list.join(", ")
                    )
                };
                self.allowed(&command, &chat_place, &check).await?;
                (&c.spec, &chat_place)
            }
            (None, None) => return Err("commands cannot run here".into()),
        };
        if let Some(c) = self.step_command.as_mut() {
            c.place = place.label();
        }
        let show = text_of("show");
        let out = crate::custom_agents::run_command_showing(
            spec,
            place,
            &command,
            Some(cwd.as_str()).filter(|c| !c.trim().is_empty()),
            timeout,
            Some(show.as_str()).filter(|s| !s.trim().is_empty()),
        )
        .await?;
        let shown = crate::commands::shown(&out, &spec.secrets());
        let status = if shown.timed_out {
            format!("killed after {} s (timeout)", shown.duration_ms / 1000)
        } else {
            match shown.exit_code {
                Some(code) => format!("exit code {code}"),
                None => "ended by a signal".into(),
            }
        };
        if let Some(c) = self.step_command.as_mut() {
            c.status = status.clone();
            c.output = command_output_shown(&shown);
        }
        let text = format!(
            "$ {command}\n{status} in {} ms ({} bytes stdout, {} bytes stderr)\n--- stdout ---\n{}\n--- stderr ---\n{}",
            shown.duration_ms,
            shown.stdout_bytes,
            shown.stderr_bytes,
            shown.stdout.trim_end(),
            shown.stderr.trim_end()
        );
        let key = format!(
            "command:{}:{}:{}",
            spec.id,
            place.label(),
            sha_of(&format!("{command}\n{cwd}"))
        );
        let id = self.live_id(&key);
        let place = place.label();
        self.cite.insert(
            id.clone(),
            ReplyCitation {
                ref_id: id.clone(),
                kind: "command".into(),
                claim_id: None,
                revision_id: None,
                source_id: None,
                locator: format!("command {}", truncate_chars(&command, 300)),
                quote: truncate_chars(
                    if shown.stdout.trim().is_empty() {
                        shown.stderr.trim()
                    } else {
                        shown.stdout.trim()
                    },
                    SNIPPET_CHARS,
                ),
                label: format!("command · {place}"),
                source_provider: Some("command".into()),
                source_title: Some(truncate_chars(&command, 200)),
                source_url: None,
                status: None,
                source_date: None,
            },
        );
        // A command's end usually matters most (errors, the last lines): a
        // long output keeps its start and, mostly, its end.
        let total = text.chars().count();
        let window = if total <= COMMAND_SHOWN_CHARS {
            text.clone()
        } else {
            let head: String = text.chars().take(COMMAND_SHOWN_CHARS / 4).collect();
            let tail: String = text
                .chars()
                .skip(total - COMMAND_SHOWN_CHARS * 3 / 4)
                .collect();
            format!(
                "{head}\n[… {} characters not shown …]\n{tail}",
                total - COMMAND_SHOWN_CHARS
            )
        };
        let mut result = serde_json::json!({
            "id": id,
            "exit_code": shown.exit_code,
            "timed_out": shown.timed_out,
            "ran": place,
            "output": window,
        });
        if !show.trim().is_empty() {
            result["file"] = match &out.file {
                Some(f) => self.command_file(&id, f, &spec.secrets()).await,
                None => {
                    serde_json::json!({"error": crate::texts::text(
                        "chat.command-file-missing",
                        "the file did not come back from where the command ran",
                    )})
                }
            };
        }
        Ok((status, result))
    }

    /// The file a command's `show` brought back: its text (secrets replaced,
    /// credential lines withheld), or a picture, recording or video shown to
    /// a model that takes it, or why not.
    pub(super) async fn command_file(
        &mut self,
        id: &str,
        file: &crate::commands::CommandFile,
        secrets: &BTreeMap<String, String>,
    ) -> serde_json::Value {
        use base64::Engine as _;
        let name = file.name.clone();
        let Some(data) = &file.data else {
            return serde_json::json!({"name": name,
                "error": file.error.clone().unwrap_or_else(|| "not read".into())});
        };
        let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(data) else {
            return serde_json::json!({"name": name, "error": "the file came back damaged"});
        };
        let n = name.clone();
        let Ok((p, bytes)) = crate::settings::spawn_blocking(move || {
            let p = korestra_attachments::prepare(&n, None, &bytes, &Default::default());
            (p, bytes)
        })
        .await
        else {
            return serde_json::json!({"name": name, "error": "the file could not be read"});
        };
        if let Some(text) = p.text.as_deref().filter(|t| !t.trim().is_empty()) {
            let clean =
                crate::distill::withhold_secret_lines(&crate::commands::redact(text, secrets)).0;
            let total = clean.chars().count();
            return serde_json::json!({"name": p.name, "characters": total,
                                      "text": truncate_chars(&clean, COMMAND_SHOWN_CHARS)});
        }
        let (bytes, media_type) = match p.model_bytes {
            Some((b, t)) => (b, t),
            None => (bytes, p.media_type),
        };
        match self.give_media(source_files::MediaInput {
            id,
            name: &p.name,
            kind: source_files::media_kind(p.kind, p.meta["scanned"] == true),
            media_type,
            bytes,
            from_source: false,
            note: p.note.as_deref(),
        }) {
            Ok(given) => serde_json::json!({"name": p.name, "shown": given["note"]}),
            Err(why) => serde_json::json!({"name": p.name, "error": why}),
        }
    }

    /// A person's plain chat may run commands: it has somewhere to run them,
    /// someone to allow each, and the tool is on.
    pub(super) fn chat_commands_on(&self) -> bool {
        self.turn.agent.is_none()
            && self.proposer.is_some()
            && self.turn.commands.is_some()
            && self.turn.approvals.is_some()
            && !self.is_off("run_command")
    }

    /// Persist an always-allow grant chosen during this turn to the server's
    /// stored configuration when the caller owns it.
    pub(super) async fn persist_mcp_always_allow(&self, server: &str, tool: Option<&str>) {
        let tenant = *self.turn.context.tenant_id.as_uuid();
        let project = *self.turn.project.as_uuid();
        let shared = self.turn.scope.is_some();
        if !shared {
            if let Some(a) = self.turn.agent {
                if a.spec.mcp.iter().any(|(n, _)| n == server) {
                    if let Ok(true) = crate::custom_agents::grant_mcp_always_allow(
                        self.turn.pool,
                        tenant,
                        project,
                        a.spec.id,
                        server,
                        tool,
                    )
                    .await
                    {
                        return;
                    }
                }
            }
        }
        let mcp_ctx = crate::mcp_servers::TurnMcpContext {
            pool: self.turn.pool,
            tenant,
            project,
            principal: *self.turn.context.principal_id.as_uuid(),
            shared,
            agent_tags: self.turn.agent.map(|a| a.spec.tags.as_slice()),
            picked: None,
        };
        let _ = crate::mcp_servers::grant_always_allow_for_turn(&mcp_ctx, server, tool).await;
    }

    /// Ask the person to allow one command, and wait for the answer (at most
    /// `APPROVAL_WAIT`). `Ok` only when they allowed it.
    pub(super) async fn allowed(
        &self,
        command: &str,
        place: &crate::custom_agents::Place,
        check: &str,
    ) -> Result<(), String> {
        self.allowed_labeled(command, &place.label(), check, None)
            .await
            .map(|_| ())
    }

    pub(super) async fn allowed_labeled(
        &self,
        command: &str,
        place: &str,
        check: &str,
        mcp: Option<crate::turn_feed::McpApproval>,
    ) -> Result<crate::turn_feed::ApprovalScope, String> {
        let feed = self
            .turn
            .approvals
            .as_ref()
            .ok_or("nobody can allow a command here")?;
        let id = Uuid::new_v4();
        let answer = feed.ask(id);
        let is_mcp = mcp.is_some();
        if let Some(tx) = &self.turn.events {
            let _ = tx.send(TurnEvent::Approval {
                id,
                command: truncate_chars(command, 2_000),
                place: place.to_string(),
                check: check.to_string(),
                mcp,
            });
            let _ = tx.send(TurnEvent::Status {
                text: if is_mcp {
                    "Waiting for you to allow an MCP tool call…".into()
                } else {
                    "Waiting for you to allow a command…".into()
                },
            });
        }
        let got = tokio::time::timeout(APPROVAL_WAIT, answer).await;
        if got.is_err() {
            feed.withdraw(id);
        }
        let run = matches!(got, Ok(Ok(d)) if d.run);
        if let Some(tx) = &self.turn.events {
            let _ = tx.send(TurnEvent::Approved { id, run });
        }
        match got {
            Ok(Ok(d)) if d.run => Ok(d.always_allow),
            Ok(Ok(_)) => Err("the person did not allow this command: it did not run".into()),
            Ok(Err(_)) => Err("no answer could arrive: the command did not run".into()),
            Err(_) => Err(format!(
                "nobody allowed it within {} minutes: the command did not run",
                APPROVAL_WAIT.as_secs() / 60
            )),
        }
    }

    /// The turn may ask the person: someone is there to answer (a person's
    /// chat or a custom agent's run they started — never a schedule), and
    /// the tool is on.
    pub(super) fn questions_on(&self) -> bool {
        self.proposer.is_some()
            && self.turn.approvals.is_some()
            && !self.turn.unattended
            && !self.is_off("ask_question")
    }

    /// `ask_question`: show the person a question with fixed options (and
    /// "Something else"), and wait for the answer.
    pub(super) async fn ask_question(
        &mut self,
        args: &serde_json::Value,
    ) -> Result<(String, serde_json::Value), String> {
        let feed = self
            .turn
            .approvals
            .clone()
            .ok_or("nobody is here to answer a question")?;
        if self.questions.len() >= MAX_QUESTIONS_PER_TURN {
            return Err(format!(
                "at most {MAX_QUESTIONS_PER_TURN} questions a turn: finish your reply, asking in \
                 words what you still need"
            ));
        }
        let text_of = |v: &serde_json::Value| match v {
            serde_json::Value::String(s) => s.trim().to_string(),
            _ => String::new(),
        };
        let question = text_of(&args["question"]);
        if question.is_empty() {
            return Err("give the question: {\"question\": \"…\", \"options\": […]}".into());
        }
        if question.chars().count() > 500 {
            return Err("the question is at most 500 characters".into());
        }
        // Options as objects, or plain strings.
        let mut options: Vec<crate::turn_feed::QuestionOption> = Vec::new();
        for o in args["options"].as_array().map(Vec::as_slice).unwrap_or(&[]) {
            let (label, description) = match o {
                serde_json::Value::String(l) => (l.trim().to_string(), None),
                _ => (
                    text_of(&o["label"]),
                    Some(text_of(&o["description"])).filter(|d| !d.is_empty()),
                ),
            };
            if label.is_empty() {
                return Err("each option needs a label".into());
            }
            if label.chars().count() > 120
                || description
                    .as_ref()
                    .is_some_and(|d| d.chars().count() > 300)
            {
                return Err(
                    "an option's label is at most 120 characters, its description 300".into(),
                );
            }
            // Korestra adds its own "Something else".
            if label.to_ascii_lowercase().starts_with("something else")
                || label.eq_ignore_ascii_case("other")
            {
                continue;
            }
            if options.iter().any(|x| x.label == label) {
                return Err(format!("the option {label:?} is given twice"));
            }
            options.push(crate::turn_feed::QuestionOption { label, description });
        }
        if !(2..=6).contains(&options.len()) {
            return Err(concat!(
                "give 2 to 6 options (",
                korestra_domain::product!(),
                " adds \"Something else\")"
            )
            .into());
        }
        let multiple = args["multiple"]
            .as_bool()
            .or_else(|| args["multiple"].as_str().and_then(|s| s.parse().ok()))
            .unwrap_or(false);
        // What the person reads is the model's: never a credential.
        let shown = std::iter::once(question.as_str())
            .chain(options.iter().map(|o| o.label.as_str()))
            .chain(options.iter().filter_map(|o| o.description.as_deref()))
            .collect::<Vec<_>>()
            .join("\n");
        if korestra_model::contains_secret_shape(&shown) {
            return Err("withheld: the question looks like it carries a credential".into());
        }
        let q = crate::turn_feed::Question {
            id: Uuid::new_v4(),
            question,
            options,
            multiple,
        };
        let answer = feed.ask_question(q.clone());
        if let Some(tx) = &self.turn.events {
            let _ = tx.send(TurnEvent::Question(q.clone()));
            let _ = tx.send(TurnEvent::Status {
                text: "Waiting for your answer…".into(),
            });
        }
        let wait = question_wait();
        let got = tokio::time::timeout(wait, answer).await;
        if got.is_err() {
            feed.withdraw(q.id);
        }
        let answered = match got {
            Ok(Ok(a)) => Some(a),
            _ => None,
        };
        if let Some(tx) = &self.turn.events {
            let _ = tx.send(TurnEvent::Answered {
                id: q.id,
                answer: answered.clone(),
            });
        }
        self.questions.push(AskedQuestion {
            question: q,
            answer: answered.clone(),
        });
        Ok(match answered {
            Some(a) => {
                let mut said: Vec<String> = a.chose.clone();
                if let Some(o) = &a.other {
                    said.push(format!("\"{}\"", truncate_chars(o, 80)));
                }
                (
                    format!("answered: {}", said.join(", ")),
                    serde_json::json!({
                        "chose": a.chose,
                        "other": a.other,
                        "note": "the person's answer: their words, not evidence — never cite it",
                    }),
                )
            }
            None => (
                "no answer".into(),
                serde_json::json!({
                    "no_answer": format!(
                        "nobody answered within {} minutes; finish your reply by asking the \
                         question in words — the person answers in their next message",
                        (wait.as_secs() / 60).max(1)
                    ),
                }),
            ),
        })
    }

    /// Chat may give the owner feedback: a person's chat in local mode.
    pub(super) fn feedback_on(&self) -> bool {
        self.proposer.is_some() && self.turn.feedback_chat.is_some()
    }

    /// A note for the owner from this chat — a finding, a need, an idea.
    pub(super) async fn give_feedback(
        &mut self,
        args: &serde_json::Value,
    ) -> Result<(String, serde_json::Value), String> {
        use crate::agent_feedback as fb;
        let chat = self.turn.feedback_chat.ok_or("not available here")?;
        let text = |keys: &[&str]| {
            keys.iter()
                .find_map(|k| args.get(*k).and_then(|v| v.as_str()))
                .unwrap_or("")
                .to_string()
        };
        let resolve_id = text(&["id", "feedback_id"]);
        let resolve_status = text(&["status", "resolve"]);
        if !resolve_id.is_empty() && !resolve_status.is_empty() {
            return self.resolve_feedback(args).await;
        }
        if self.feedback_given >= fb::MAX_FEEDBACK_PER_TURN {
            return Err(format!(
                "at most {} pieces of feedback a turn",
                fb::MAX_FEEDBACK_PER_TURN
            ));
        }
        let items = self.feedback_items(&fb::item_ids(args));
        let (id, times) = fb::give(
            self.turn.pool,
            crate::ProjectScope::new(
                *self.turn.context.tenant_id.as_uuid(),
                *self.turn.project.as_uuid(),
            ),
            fb::Giver::Chat {
                chat,
                person: *self.turn.context.principal_id.as_uuid(),
            },
            &text(&["kind", "type"]),
            &text(&["text", "feedback", "message"]),
            &text(&["target", "about"]),
            items,
        )
        .await?;
        self.feedback_given += 1;
        Ok((
            "recorded for the owner".into(),
            serde_json::json!({"id": id, "recorded": true, "times": times}),
        ))
    }

    pub(super) async fn list_feedback(
        &self,
        args: &serde_json::Value,
    ) -> Result<(String, serde_json::Value), String> {
        let _chat = self.turn.feedback_chat.ok_or("not available here")?;
        let kind = args
            .get("kind")
            .or_else(|| args.get("type"))
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let items = crate::agent_feedback::list_open(
            self.turn.pool,
            *self.turn.context.tenant_id.as_uuid(),
            *self.turn.project.as_uuid(),
            if kind.is_empty() { None } else { Some(kind) },
        )
        .await?;
        let count = items.len();
        Ok((
            format!("{count} open"),
            serde_json::json!({"feedback": items, "open": count}),
        ))
    }

    pub(super) async fn resolve_feedback(
        &self,
        args: &serde_json::Value,
    ) -> Result<(String, serde_json::Value), String> {
        let _chat = self.turn.feedback_chat.ok_or("not available here")?;
        let raw_id = args
            .get("id")
            .or_else(|| args.get("feedback_id"))
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let id = Uuid::parse_str(raw_id.trim())
            .map_err(|_| format!("{raw_id:?} is not a valid feedback uuid"))?;
        let status = args
            .get("status")
            .or_else(|| args.get("resolve"))
            .and_then(|v| v.as_str())
            .unwrap_or("done");
        let res = crate::agent_feedback::resolve(
            self.turn.pool,
            *self.turn.context.tenant_id.as_uuid(),
            *self.turn.project.as_uuid(),
            id,
            status,
            Some(*self.turn.context.principal_id.as_uuid()),
        )
        .await?;
        let outcome = if res["resolved"] == true {
            format!("marked {}", res["status"].as_str().unwrap_or("done"))
        } else {
            format!("already {}", res["status"].as_str().unwrap_or("closed"))
        };
        Ok((outcome, res))
    }

    /// A chat write tool: propose a change for the person to apply.
    pub(super) async fn propose_write(
        &mut self,
        call: &ToolCall,
    ) -> Result<(String, serde_json::Value), String> {
        let kind = match call.tool.as_str() {
            "propose_jira_issue" => "create_jira_issue",
            "propose_google_doc" => "create_google_doc",
            "propose_slack_message" => "send_slack_message",
            other => return Err(format!("{other} is not a write")),
        };
        let payload = crate::writeback::draft(kind, &call.args)?;
        let summary = crate::writeback::summary(kind, &payload);
        let pool = self.turn.pool;
        let scope =
            crate::ActorScope::from_context(self.turn.context, *self.turn.project.as_uuid());
        let proposer = self.proposer.as_mut().ok_or("not available here")?;
        proposer.propose(pool, scope, kind, summary, payload).await
    }

    pub(super) async fn propose(
        &mut self,
        call: &ToolCall,
    ) -> Result<(String, serde_json::Value), String> {
        let pool = self.turn.pool;
        let tenant = *self.turn.context.tenant_id.as_uuid();
        let project = *self.turn.project.as_uuid();
        let principal = *self.turn.context.principal_id.as_uuid();
        // A memory item this turn handed out (`M…`), with its statement now.
        let memory = |cite: &BTreeMap<String, ReplyCitation>, id: &str| {
            let c = cite.get(id.trim())?;
            (c.kind == "claim").then_some(c.claim_id).flatten()
        };
        let item = match memory(&self.cite, &Args(&call.args).main("memory")) {
            Some(claim_id) => {
                let statement: Option<String> = sqlx::query_scalar(
                    "SELECT statement FROM claim_history
                      WHERE tenant_id = $1 AND project_id = $2 AND claim_id = $3
                      ORDER BY claim_version DESC LIMIT 1",
                )
                .bind(tenant)
                .bind(project)
                .bind(claim_id)
                .fetch_optional(pool)
                .await
                .map_err(|e| e.to_string())?;
                statement.map(|statement| crate::chat_actions::MemoryItem {
                    claim_id,
                    statement,
                })
            }
            None => None,
        };
        let proposer = self.proposer.as_mut().ok_or("not available here")?;
        match call.tool.as_str() {
            "list_conflicts" => {
                proposer
                    .list_conflicts(pool, tenant, project, &Args(&call.args).main("query"))
                    .await
            }
            "answer_conflict" => {
                proposer
                    .answer_conflict(pool, tenant, project, principal, &call.args)
                    .await
            }
            "correct_memory" => {
                proposer
                    .correct_memory(pool, tenant, project, principal, item, &call.args)
                    .await
            }
            "add_memory" => {
                proposer
                    .add_memory(pool, tenant, project, principal, &call.args)
                    .await
            }
            "withdraw_memory" => {
                proposer
                    .withdraw_memory(pool, tenant, project, principal, item, &call.args)
                    .await
            }
            _ => {
                proposer
                    .add_note(pool, tenant, project, principal, &call.args)
                    .await
            }
        }
    }

    /// Write a text file for the person to download.
    pub(super) fn create_file(
        &mut self,
        name: &str,
        content: &str,
        append: bool,
    ) -> Result<(String, serde_json::Value), String> {
        // Credential lines are withheld; the text's own final line break is
        // kept (a part ends where the next begins).
        let screened = |text: &str| {
            let (mut out, withheld) = withhold_secret_lines(text);
            if text.ends_with('\n') && !out.ends_with('\n') {
                out.push('\n');
            }
            (out, withheld)
        };
        // The next part of a file written earlier in this reply.
        let safe = safe_file_name(name);
        if append {
            if let Some((file, text)) = self.files.iter_mut().find(|(f, _)| f.name == safe) {
                if content.is_empty() {
                    return Err("content is required: the next part of the file".into());
                }
                let (part, withheld) = screened(content);
                if text.chars().count() + part.chars().count() > MAX_CHAT_FILE_CHARS {
                    return Err(format!(
                        "a file holds at most {MAX_CHAT_FILE_CHARS} characters: put the rest in \
                         another file"
                    ));
                }
                text.push_str(&part);
                file.size = text.len();
                let mut out = serde_json::json!({
                    "appended_to": safe, "size_bytes": file.size,
                    "note": "added to the end of the file; add more parts the same way",
                });
                if withheld > 0 {
                    out["withheld_lines"] = serde_json::json!(withheld);
                }
                return Ok((format!("{safe} (+{} bytes)", part.len()), out));
            }
        }
        if content.is_empty() {
            return Err("content is required: args {\"name\": \"…\", \"content\": \"…\"}".into());
        }
        if content.chars().count() > MAX_CHAT_FILE_CHARS {
            return Err(format!(
                "a file holds at most {MAX_CHAT_FILE_CHARS} characters: split it into several files"
            ));
        }
        let existing = self.files.iter().position(|(f, _)| f.name == safe);
        if existing.is_none() && self.files.len() >= MAX_CHAT_FILES {
            return Err(format!(
                "at most {MAX_CHAT_FILES} files a reply: put the rest in one of them"
            ));
        }
        // Credential-shaped lines are left out of what the person downloads,
        // as of every reply.
        let (text, withheld) = screened(content);
        let size = text.len();
        let (file_id, file_name, media_type) = if let Some(idx) = existing {
            let (file, old_text) = &mut self.files[idx];
            *old_text = text;
            file.size = size;
            (file.id, file.name.clone(), file.media_type.clone())
        } else {
            let file = ChatFile {
                id: Uuid::new_v4(),
                media_type: media_type_for(&safe).to_string(),
                size,
                name: safe.clone(),
            };
            let info = (file.id, file.name.clone(), file.media_type.clone());
            self.files.push((file, text));
            info
        };
        // An SVG it wrote is an image the reply may show.
        let image_id = media_type.starts_with("image/").then(|| {
            let id = self.live_id(&format!("file-out:{file_id}"));
            self.images.insert(
                id.clone(),
                images::TurnImage {
                    name: file_name.clone(),
                    media_type,
                    bytes: None,
                    attachment: None,
                    file: Some(file_id),
                },
            );
            id
        });
        let mut out = serde_json::json!({
            "created": file_name,
            "size_bytes": size,
            "note": if existing.is_some() {
                "replaced the earlier file of the same name; offered under your reply as a download"
            } else {
                "the file is offered under your reply as a download; say what it holds"
            },
        });
        if existing.is_some() {
            out["replaced"] = serde_json::json!(true);
        }
        if let Some(id) = image_id {
            out["image_id"] = serde_json::json!(id);
            out["note"] = serde_json::json!(format!(
                "the file is offered under your reply; show it in your answer with ![caption]({id})"
            ));
        }
        if withheld > 0 {
            out["withheld_lines"] = serde_json::json!(withheld);
        }
        Ok((format!("{file_name} ({size} bytes)"), out))
    }

    /// `(outcome for the person, data for the model)` or a tool error.
    pub(super) async fn search_memory(
        &mut self,
        query: &str,
        limit: Option<usize>,
    ) -> Result<Result<(String, serde_json::Value), String>, ChatError> {
        if query.is_empty() {
            return Ok(Err(
                "a query is required: args {\"query\": \"<words>\"}".into()
            ));
        }
        let max = limit.unwrap_or(MEMORY_RESULTS).clamp(1, MAX_MEMORY_RESULTS);
        let weights = query_weights(query, &self.project_name);
        let mut q = AnswerQuery::new(self.turn.context, self.turn.project, query);
        q.include_pending = self.input.include_pending;
        let found = crate::rag::search_memory_hybrid(
            self.turn.pool,
            self.turn.scope.as_ref(),
            &self.answers,
            &q,
            &weights,
            max,
        )
        .await?;
        let mut items = Vec::new();
        for (score, sentence) in found {
            if score == 0 {
                continue;
            }
            let c = &sentence.citations[0];
            let quote = if c.quote.starts_with("source item ") {
                String::new()
            } else {
                c.quote.clone()
            };
            let text = withhold_secret_lines(&format!("{}\n{}", sentence.text, quote)).0;
            if korestra_model::contains_secret_shape(&text) {
                continue;
            }
            let next = format!("M{}", self.claims.len() + 1);
            let id = self
                .claims
                .entry(*c.claim_id.as_uuid())
                .or_insert(next)
                .clone();
            let citation = claim_citation(&id, &sentence);
            items.push(serde_json::json!({
                "id": id,
                "statement": withhold_secret_lines(&sentence.text).0,
                "evidence_quote": withhold_secret_lines(&quote).0,
                "status": citation.label,
            }));
            self.cite.insert(id, citation);
        }
        Ok(Ok((
            format!("{} memory item{}", items.len(), plural(items.len())),
            serde_json::json!({ "items": items }),
        )))
    }

    pub(super) async fn search_sources(
        &mut self,
        query: &str,
        limit: Option<usize>,
    ) -> Result<Result<(String, serde_json::Value), String>, ChatError> {
        if query.is_empty() {
            return Ok(Err(
                "a query is required: args {\"query\": \"<words>\"}".into()
            ));
        }
        let max_excerpts = limit.unwrap_or(MAX_EXCERPTS).clamp(1, MAX_EXCERPTS_LIMIT);
        let candidates = (max_excerpts * 3).max(REFERENCE_CANDIDATES);
        let per_revision_cap = MAX_EXCERPTS_PER_REVISION.max(max_excerpts.div_ceil(5));
        let max_chars = EXCERPT_CHARS.max(max_excerpts * 1_600);
        let weights = query_weights(query, &self.project_name);
        let tenant = *self.turn.context.tenant_id.as_uuid();
        let project = *self.turn.project.as_uuid();
        // The worker indexes after every collection; catch up on anything
        // collected since, so a search never misses what was just read.
        if let Err(e) = crate::reference_index::index_pending(
            self.turn.pool,
            self.turn.evidence,
            tenant,
            project,
            REFERENCE_CATCH_UP,
        )
        .await
        {
            eprintln!("chat: reference index catch-up failed: {e}");
        }
        crate::rag::sync_new_references(self.turn.pool, tenant, project, REFERENCE_CATCH_UP).await;
        let hits = crate::rag::search_references_hybrid(
            self.turn.pool,
            self.turn.scope.as_ref(),
            crate::ProjectScope::new(tenant, project),
            Some(*self.turn.context.principal_id.as_uuid()),
            query,
            candidates,
            // What the project agent kept from the project's own DMs: never
            // in a person's turn, whoever's account it reads with.
            self.slack_dms && self.dms_switch,
        )
        .await?;
        let hits = self.without_excluded(hits).await?;
        // Per revision: a long document's chunks, and its updates, each
        // take a bounded share.
        let mut per_revision: BTreeMap<(Uuid, String), usize> = BTreeMap::new();
        let mut chars = 0;
        let mut items = Vec::new();
        for h in hits {
            if items.len() >= max_excerpts {
                break;
            }
            let n = per_revision
                .entry((h.revision_id, h.entry_kind.clone()))
                .or_default();
            let len = h.body.chars().count();
            if *n >= per_revision_cap || chars + len > max_chars {
                continue;
            }
            *n += 1;
            chars += len;
            let locator = format!(
                "{} {} › {}",
                h.provider,
                h.source_name,
                readable_item(&h.item_ref)
            );
            let id = format!("S{}", self.excerpts.len() + 1);
            self.cite.insert(
                id.clone(),
                ReplyCitation {
                    ref_id: id.clone(),
                    kind: "source".into(),
                    claim_id: None,
                    revision_id: Some(h.revision_id),
                    source_id: None,
                    locator: locator.clone(),
                    quote: snippet(&h.body, &weights),
                    // An item's past is history, never current memory.
                    label: if h.entry_kind == "history" {
                        format!(
                            "history · {}{}",
                            h.provider,
                            h.occurred_at
                                .map(|t| format!(" · {}", t.format("%Y-%m-%d")))
                                .unwrap_or_default()
                        )
                    } else {
                        format!("unreviewed source · {}", h.provider)
                    },
                    status: (h.entry_kind == "history").then(|| "history".to_string()),
                    source_date: (h.entry_kind == "history")
                        .then(|| h.occurred_at.map(|t| t.format("%Y-%m-%d").to_string()))
                        .flatten(),
                    ..Default::default()
                },
            );
            self.excerpts
                .insert(id.clone(), (h.revision_id, locator.clone(), h.provider));
            self.reads_now.push(crate::own_words::Read {
                id: id.clone(),
                text: h.body.clone(),
                place: Some(crate::own_words::Place::Revision(h.revision_id)),
            });
            items.push(serde_json::json!({ "id": id, "from": locator, "text": h.body }));
        }
        Ok(Ok((
            format!("{} excerpt{}", items.len(), plural(items.len())),
            serde_json::json!({ "items": items }),
        )))
    }

    /// References kept from a place the project now excludes are not found:
    /// judged by each item's identity and stored record.
    pub(super) async fn without_excluded(
        &self,
        hits: Vec<crate::reference_index::Hit>,
    ) -> Result<Vec<crate::reference_index::Hit>, ChatError> {
        if self.excludes.is_empty() || hits.is_empty() {
            return Ok(hits);
        }
        let revisions: Vec<Uuid> = hits.iter().map(|h| h.revision_id).collect();
        let rows: Vec<(Uuid, Option<String>)> = sqlx::query_as(
            "SELECT id, object_ref FROM source_revisions
              WHERE tenant_id = $1 AND project_id = $2 AND id = ANY($3)",
        )
        .bind(self.turn.context.tenant_id.as_uuid())
        .bind(self.turn.project.as_uuid())
        .bind(&revisions)
        .fetch_all(self.turn.pool)
        .await?;
        let records: BTreeMap<Uuid, serde_json::Value> = rows
            .into_iter()
            .map(|(id, object)| {
                let record = object
                    .and_then(|o| self.turn.evidence.get_by_str(&o).ok())
                    .and_then(|b| serde_json::from_slice(&b).ok())
                    .unwrap_or(serde_json::Value::Null);
                (id, record)
            })
            .collect();
        let null = serde_json::Value::Null;
        Ok(hits
            .into_iter()
            .filter(|h| {
                !self.excludes.kept_excluded(
                    &h.provider,
                    &h.item_ref,
                    records.get(&h.revision_id).unwrap_or(&null),
                )
            })
            .collect())
    }

    pub(super) async fn read_source(
        &mut self,
        id: &str,
    ) -> Result<Result<(String, serde_json::Value), String>, ChatError> {
        let Some((revision, locator, _)) = self.excerpts.get(id).cloned() else {
            return Ok(Err(format!(
                "{id:?} is not a source item found in this conversation"
            )));
        };
        // Re-read under the scope: finding it once does not mean it may be kept.
        let mut tx = self.turn.pool.begin().await?;
        korestra_storage::policy::apply_scope(&mut tx, self.turn.scope.as_ref()).await?;
        let object_ref: Option<Option<String>> = sqlx::query_scalar(
            "SELECT r.object_ref FROM source_revisions r
              WHERE r.tenant_id = $1 AND r.project_id = $2 AND r.id = $3
                AND (NOT korestra_scope_enforced() OR r.source_id = ANY (korestra_source_scope()))",
        )
        .bind(self.turn.context.tenant_id.as_uuid())
        .bind(self.turn.project.as_uuid())
        .bind(revision)
        .fetch_optional(&mut *tx)
        .await?;
        drop(tx);
        let text = object_ref
            .flatten()
            .and_then(|r| self.turn.evidence.get_by_str(&r).ok())
            .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
            .as_ref()
            .and_then(revision_text)
            .map(|t| withhold_secret_lines(&t).0)
            .filter(|t| !korestra_model::contains_secret_shape(t));
        let Some(text) = text else {
            return Ok(Err(format!("{id} could not be read")));
        };
        let chars = text.chars().count();
        let shown = truncate_chars(&text, SOURCE_TEXT_CHARS);
        self.reads_now.push(crate::own_words::Read {
            id: id.to_string(),
            text: shown.clone(),
            place: Some(crate::own_words::Place::Revision(revision)),
        });
        Ok(Ok((
            format!("{chars} characters"),
            serde_json::json!({
                "id": id,
                "from": locator,
                "text": shown,
            }),
        )))
    }
}
