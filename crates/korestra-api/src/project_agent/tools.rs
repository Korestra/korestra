// SPDX-License-Identifier: Apache-2.0
//! Project-agent tool implementations and run-state mutations on [`super::Run`].

use korestra_model::{AgentMessage, ToolCall};
use serde_json::{json, Value};
use sqlx::Row;
use uuid::Uuid;

use crate::chat::LiveRecord;
use crate::distill::revision_text;

use super::*;

impl<'t, 'a> Run<'t, 'a> {
    /// Compact for the agent: replace the conversation with the rules and a
    /// summary built from the run's own record — its notes, what it kept,
    /// proposed and set aside, and its latest steps — bounded to a tenth of
    /// the budget.
    pub(super) async fn compact_automatically(
        &mut self,
        messages: &mut Vec<AgentMessage>,
        percent: usize,
        budget: usize,
        why: &str,
    ) {
        let steps: Vec<(String, String, String)> = sqlx::query_as(
            "SELECT tool, detail, outcome FROM agent_steps
              WHERE tenant_id = $1 AND project_id = $2 AND run_id = $3 AND kind = 'tool'
              ORDER BY n DESC LIMIT $4",
        )
        .bind(self.context.tenant_id.as_uuid())
        .bind(self.project)
        .bind(self.run_id)
        .bind(SUMMARY_STEPS)
        .fetch_all(self.pool)
        .await
        .unwrap_or_default();
        let r = &self.report;
        let mut head = format!(
            "NOTES FROM EARLIER IN THIS RUN (compacted automatically by the harness at {percent}% \
             of your context window: {why}).\n\
             So far: {} reference(s) kept, {} statement(s) proposed, {} item(s) set aside.\n",
            r.references_stored, r.proposals, r.set_aside
        );
        if let Some(notes) = &self.notes {
            head.push_str(&format!("Your saved notes: {}\n", truncate(notes, 4_000)));
        }
        head.push_str("What you did (newest last):\n");
        let tail = "L ids name the same items for good; S and U ids handed out earlier in \
                    this run are still valid. Read an item again if you need its text.";
        // Writes first (what was kept, proposed, set aside), then the latest
        // reads, newest first until the bound; shown oldest first.
        let limit = (budget / 10).max(500);
        let mut room = limit
            .saturating_sub(korestra_model::estimate_tokens(&head))
            .saturating_sub(korestra_model::estimate_tokens(tail));
        let is_write = |t: &str| {
            matches!(
                t,
                "store_reference"
                    | "propose_memory"
                    | "set_aside"
                    | "ignore"
                    | "save_notes"
                    | "give_feedback"
                    | "resolve_feedback"
                    | "learn"
                    | "watch_source"
                    | "unwatch_source"
                    | "propose_loop"
                    | "close_loop"
            )
        };
        let mut chosen = vec![false; steps.len()];
        for pass_writes in [true, false] {
            for (i, (tool, detail, outcome)) in steps.iter().enumerate() {
                if chosen[i] || is_write(tool) != pass_writes {
                    continue;
                }
                let line = format!(
                    "- {tool} {} → {}\n",
                    truncate(detail, 200),
                    truncate(outcome, 160)
                );
                let cost = korestra_model::estimate_tokens(&line);
                if cost > room {
                    continue;
                }
                room -= cost;
                chosen[i] = true;
            }
        }
        let mut body = String::new();
        for (i, (tool, detail, outcome)) in steps.iter().enumerate().rev() {
            if chosen[i] {
                body.push_str(&format!(
                    "- {tool} {} → {}\n",
                    truncate(detail, 200),
                    truncate(outcome, 160)
                ));
            }
        }
        let summary = withhold_secret_lines(&format!("{head}{body}{tail}")).0;
        let system = messages[0].clone();
        *messages = vec![
            system,
            AgentMessage {
                parts: Vec::new(),
                role: "user".into(),
                content: summary,
            },
        ];
        self.report.compactions += 1;
        self.step_record(
            "compact",
            "compact",
            "",
            &format!("compacted automatically at {percent}% ({why})"),
        )
        .await;
    }

    pub(super) async fn step_record(
        &mut self,
        kind: &str,
        tool: &str,
        detail: &str,
        outcome: &str,
    ) {
        self.step_record_as(kind, tool, detail, outcome, 600).await
    }

    /// A step whose text is the point of it (the model's reasoning, or what
    /// it wrote instead of a tool call): kept up to `limit` characters.
    pub(super) async fn step_record_long(
        &mut self,
        kind: &str,
        text: &str,
        outcome: &str,
        limit: usize,
    ) {
        self.step_record_as(kind, "", text.trim(), outcome, limit)
            .await
    }

    pub(super) async fn step_record_as(
        &mut self,
        kind: &str,
        tool: &str,
        detail: &str,
        outcome: &str,
        limit: usize,
    ) {
        self.step_no += 1;
        crate::logfile::agent_info(
            &self.run_id.to_string(),
            &format!(
                "step {} {}{}{}{}",
                self.step_no,
                kind,
                if tool.is_empty() {
                    String::new()
                } else {
                    format!(" {tool}")
                },
                if detail.is_empty() {
                    String::new()
                } else {
                    format!(" {}", one_line(&withhold_secret_lines(detail).0, 160))
                },
                if outcome.is_empty() {
                    String::new()
                } else {
                    format!(" → {}", one_line(outcome, 200))
                }
            ),
        );
        let _ = sqlx::query(
            "INSERT INTO agent_steps (tenant_id, project_id, run_id, n, kind, tool, detail, outcome, at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, NOW())",
        )
        .bind(self.context.tenant_id.as_uuid())
        .bind(self.project)
        .bind(self.run_id)
        .bind(self.step_no)
        .bind(kind)
        .bind(tool)
        .bind(truncate(&withhold_secret_lines(detail).0, limit))
        .bind(truncate(outcome, 600))
        .execute(self.pool)
        .await;
    }

    pub(super) async fn save_progress(&mut self, status: &str, finished: bool) {
        self.report.usage =
            crate::model_usage::Spend::of(self.model, self.model_name, &self.usage_start);
        let _ = crate::model_usage::record_run(
            self.pool,
            *self.context.tenant_id.as_uuid(),
            self.run_id,
            &self.report.usage,
        )
        .await;
        let r = &self.report;
        let _ = sqlx::query(
            "UPDATE agent_runs
                SET status = $4, model_calls = $5, tool_calls = $6, references_stored = $7,
                    proposals = $8, published = $9, conflicts = $10, set_aside = $11,
                    compactions = $12, context_peak = $13, summary = $14,
                    notes = COALESCE($15, notes), error = $16,
                    finished_at = CASE WHEN $17 THEN NOW() ELSE finished_at END,
                    backlog = $18, context = COALESCE($19, context)
              WHERE tenant_id = $1 AND project_id = $2 AND id = $3",
        )
        .bind(self.context.tenant_id.as_uuid())
        .bind(self.project)
        .bind(self.run_id)
        .bind(status)
        .bind(r.model_calls as i32)
        .bind(r.tool_calls as i32)
        .bind(r.references_stored as i32)
        .bind(r.proposals as i32)
        .bind(r.published as i32)
        .bind(r.conflicts as i32)
        .bind(r.set_aside as i32)
        .bind(r.compactions as i32)
        .bind(r.context_peak as i32)
        .bind(&r.summary)
        .bind(self.notes.as_deref())
        .bind(r.error.as_deref())
        .bind(finished)
        .bind(r.backlog && r.status != "failed")
        .bind(r.context.map(|c| serde_json::json!(c)))
        .execute(self.pool)
        .await;
    }

    pub(super) fn item(&self, id: &str) -> Option<Item> {
        if let Some(rec) = self.agent.records.get(id) {
            return Some(match self.stored.get(id) {
                Some((version, rev)) if *version == rec.version => Item::Stored {
                    revision: *rev,
                    source: rec.source,
                },
                _ => Item::Live(rec.clone()),
            });
        }
        if let Some((rev, source)) = self.uploads.get(id) {
            return Some(Item::Stored {
                revision: *rev,
                source: *source,
            });
        }
        None
    }

    /// Record an item read live as a revision (the evidence ledger), mark it
    /// kept, and index it. Idempotent for the same item and version.
    /// `evidence`: recorded only because a proposed statement cites it.
    pub(super) async fn store_live(
        &mut self,
        id: &str,
        rec: &LiveRecord,
        why: &str,
        evidence: bool,
    ) -> Result<Uuid, String> {
        let tenant = *self.context.tenant_id.as_uuid();
        // An item holding personal talk is not kept as a reference;
        // one a project fact quotes from is
        // recorded as that fact's evidence only, never searched.
        let personal = crate::personal_talk::why_personal(&rec.shown)
            .or_else(|| crate::personal_talk::why_personal(&rec.title));
        if let (Some(talk), false) = (&personal, evidence) {
            return Err(crate::personal_talk::refusal("kept", talk));
        }
        let bytes = serde_json::to_vec(&stored_record(rec)).map_err(|e| e.to_string())?;
        let (safe, _) = withhold_secret_lines(&String::from_utf8_lossy(&bytes));
        if korestra_model::contains_secret_shape(&safe) {
            return Err("withheld: it looks like it holds a credential".into());
        }
        let hash = hex::encode(sha2::Sha256::digest(&bytes));
        let version = if rec.version.trim().is_empty() {
            format!("sha256:{hash}")
        } else {
            rec.version.clone()
        };
        let object = self.evidence.put(&bytes).map_err(|e| format!("{e:?}"))?;
        let mut metadata = json!({"provider": rec.provider, "title": rec.title, "stored_by": "agent",
                                  "run": self.run_id});
        // A link to the original, so a kept item is opened from an answer.
        if rec.provider != "web" {
            let given = rec.record["url"]
                .as_str()
                .filter(|u| u.starts_with("https://") || u.starts_with("http://"))
                .map(String::from);
            if let Some(url) = given.or_else(|| self.agent.live_url(&rec.key)) {
                metadata["evidence_url"] = json!(url);
            }
        }
        if rec.provider == "mcp" {
            // A kept MCP server answer is a revision of the project's "MCP
            // servers" source, made on first keep.
            crate::mcp_servers::ensure_mcp_source(self.pool, tenant, self.project)
                .await
                .map_err(|e| e.to_string())?;
        }
        if rec.provider == "web" {
            // A kept web page is a revision of the project's "Web pages"
            // source, made on first keep.
            crate::web_fetch::ensure_web_source(self.pool, tenant, self.project)
                .await
                .map_err(|e| e.to_string())?;
            metadata["evidence_url"] = rec.record["url"].clone();
        }
        let inserted: Option<Uuid> = sqlx::query_scalar(
            r#"
            INSERT INTO source_revisions (tenant_id, project_id, source_id, id, native_version,
                                          item_ref, content_hash, observed_timestamp, object_ref,
                                          metadata, created_at)
            VALUES ($1, $2, $3, $4, $5, $6, $7, NOW(), $8, $9, NOW())
            ON CONFLICT (tenant_id, project_id, source_id, item_ref, native_version) DO NOTHING
            RETURNING id
            "#,
        )
        .bind(tenant)
        .bind(self.project)
        .bind(rec.source)
        .bind(Uuid::new_v4())
        .bind(&version)
        .bind(&rec.key)
        .bind(&hash)
        .bind(object.as_str())
        .bind(metadata)
        .fetch_optional(self.pool)
        .await
        .map_err(|e| e.to_string())?;
        let revision = match inserted {
            Some(r) => r,
            None => sqlx::query_scalar(
                "SELECT id FROM source_revisions WHERE tenant_id = $1 AND project_id = $2
                    AND source_id = $3 AND item_ref = $4 AND native_version = $5",
            )
            .bind(tenant)
            .bind(self.project)
            .bind(rec.source)
            .bind(&rec.key)
            .bind(&version)
            .fetch_one(self.pool)
            .await
            .map_err(|e| e.to_string())?,
        };
        if personal.is_none() {
            self.keep(revision, rec.source, why).await?;
        }
        self.stored
            .insert(id.to_string(), (rec.version.clone(), revision));
        Ok(revision)
    }

    pub(super) async fn keep(
        &mut self,
        revision: Uuid,
        source: Uuid,
        why: &str,
    ) -> Result<(), String> {
        let tenant = *self.context.tenant_id.as_uuid();
        let fresh = sqlx::query(
            "INSERT INTO agent_kept (tenant_id, project_id, revision_id, source_id, run_id, why, kept_at)
             VALUES ($1, $2, $3, $4, $5, $6, NOW())
             ON CONFLICT (tenant_id, project_id, revision_id) DO NOTHING",
        )
        .bind(tenant)
        .bind(self.project)
        .bind(revision)
        .bind(source)
        .bind(self.run_id)
        .bind(truncate(why, 300))
        .execute(self.pool)
        .await
        .map_err(|e| e.to_string())?
        .rows_affected();
        if fresh > 0 {
            self.report.references_stored += 1;
        }
        crate::reference_index::index_pending(self.pool, self.evidence, tenant, self.project, 50)
            .await
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    pub(super) async fn store_reference(&mut self, call: &ToolCall) -> Result<Value, String> {
        let why = arg(call, &["why", "reason"]);
        // Many at once: the whole items, none repeated by the model.
        if let Some(ids) = call.args.get("ids").and_then(|v| v.as_array()) {
            let mut stored = Vec::new();
            let mut refused = Vec::new();
            for id in ids.iter().filter_map(|v| v.as_str()).take(50) {
                match self.store_one(id, &why).await {
                    Ok(_) => stored.push(id.to_string()),
                    Err(e) => refused.push(json!({"id": id, "error": e})),
                }
            }
            return Ok(json!({"stored": stored, "refused": refused}));
        }
        let id = arg(call, &["id", "item", "ref"]);
        self.store_one(&id, &why).await
    }

    /// Fetch items through the read tools and keep them, handing the model
    /// back only what was kept.
    pub(super) async fn store_items(&mut self, call: &ToolCall) -> Result<Value, String> {
        let items: Vec<Value> = match call.args.get("items") {
            Some(Value::Array(a)) => a.clone(),
            Some(v @ Value::Object(_)) => vec![v.clone()],
            _ => return Err("items is required: [{\"confluence_page\": \"123\"}, …]".into()),
        };
        let why = Some(arg(call, &["why", "reason"]))
            .filter(|w| !w.is_empty())
            .unwrap_or_else(|| "kept whole without reading".into());
        let mut out = Vec::new();
        for item in items.iter().take(20) {
            let text = |k: &str| match item.get(k) {
                Some(Value::String(v)) => v.trim_start_matches('#').to_string(),
                Some(Value::Number(n)) => n.to_string(),
                _ => String::new(),
            };
            let (tool, args) = if !text("confluence_page").is_empty() {
                (
                    "confluence_read_page",
                    json!({"id": text("confluence_page")}),
                )
            } else if !text("jira_issue").is_empty() {
                ("jira_read_issue", json!({"key": text("jira_issue")}))
            } else if !text("github_file").is_empty() {
                (
                    "github_read_file",
                    json!({"path": text("github_file"), "repo": text("repo")}),
                )
            } else if !text("github_issue").is_empty() {
                (
                    "github_read_issue",
                    json!({"number": text("github_issue"), "repo": text("repo")}),
                )
            } else if !text("github_pull_request").is_empty() {
                (
                    "github_read_pull_request",
                    json!({"number": text("github_pull_request"), "repo": text("repo")}),
                )
            } else if !text("github_commit").is_empty() {
                (
                    "github_read_commit",
                    json!({"sha": text("github_commit"), "repo": text("repo")}),
                )
            } else if !text("slack_thread").is_empty() {
                (
                    "slack_read_thread",
                    json!({"ts": text("slack_thread"), "channel": text("channel"), "after": text("after")}),
                )
            } else if !text("slack_channel").is_empty() {
                (
                    "slack_read_channel",
                    json!({"channel": text("slack_channel"), "limit": item.get("limit").cloned().unwrap_or(json!(50)), "before": text("before")}),
                )
            } else if !text("google_drive_file").is_empty() {
                ("drive_read_file", json!({"id": text("google_drive_file")}))
            } else if !text("google_chat_thread").is_empty() {
                (
                    "gchat_read_thread",
                    json!({"space": text("space"), "thread": text("google_chat_thread"), "page": text("page")}),
                )
            } else if !text("google_chat_space").is_empty() {
                (
                    "gchat_read_space",
                    json!({"space": text("google_chat_space"), "before": text("before"), "since": text("since")}),
                )
            } else {
                out.push(json!({"item": item, "error": "name one of confluence_page, jira_issue, github_file, github_issue, github_pull_request, github_commit, slack_thread, slack_channel, google_drive_file, google_chat_space, google_chat_thread"}));
                continue;
            };
            let touched = match tool.split('_').next() {
                Some("drive") => Some("google_drive"),
                Some("gchat") => Some("google_chat"),
                other => other,
            };
            if let Some(p) = touched {
                self.touched.insert(p.to_string());
            }
            let before: BTreeSet<String> = self.agent.records.keys().cloned().collect();
            let read = self
                .agent
                .run(&ToolCall {
                    tool: tool.into(),
                    args,
                })
                .await
                .map_err(|e| e.to_string())?;
            if let Some(e) = read["result"].get("error").and_then(|e| e.as_str()) {
                out.push(json!({"item": item, "error": e}));
                continue;
            }
            // The items this read handed out: new ones, and ones read earlier
            // in the run (a read again returns the same id).
            let mut ids: BTreeSet<String> = self
                .agent
                .records
                .keys()
                .filter(|id| !before.contains(*id))
                .cloned()
                .collect();
            collect_item_ids(&read["result"], &mut ids);
            let fresh: Vec<(String, LiveRecord)> = ids
                .iter()
                .filter_map(|id| self.agent.records.get(id).map(|r| (id.clone(), r.clone())))
                .collect();
            let mut kept = Vec::new();
            for (id, rec) in fresh {
                match self.store_live(&id, &rec, &why, false).await {
                    Ok(_) => kept.push(json!({
                        "id": id,
                        "title": truncate(&rec.title, 120),
                        "characters": rec.record.to_string().chars().count(),
                    })),
                    Err(e) => kept.push(json!({"id": id, "error": e})),
                }
            }
            let mut stored = json!({"item": item, "stored": kept});
            // A Slack page: where the next one starts, as store_items items.
            if let Some(more) = read["result"].get("more").and_then(|m| m.as_array()) {
                stored["more"] = more
                    .iter()
                    .map(|page| match tool {
                        "slack_read_thread" => json!({
                            "slack_thread": page["ts"], "channel": page["channel"], "after": page["after"],
                        }),
                        _ => json!({
                            "slack_channel": page["channel"], "limit": page["limit"], "before": page["before"],
                        }),
                    })
                    .collect();
            } else if let Some(more) = read["result"].get("more").filter(|m| m.is_object()) {
                // A Google Chat page: where the next one starts.
                stored["more"] = match tool {
                    "gchat_read_thread" => json!([{
                        "google_chat_thread": more["thread"], "space": more["space"], "page": more["page"],
                    }]),
                    "gchat_read_space" => json!([{
                        "google_chat_space": more["space"], "before": more["before"],
                    }]),
                    _ => Value::Null,
                };
            }
            out.push(stored);
        }
        Ok(json!({"stored_items": out}))
    }

    pub(super) async fn store_one(&mut self, id: &str, why: &str) -> Result<Value, String> {
        let id = id.trim().to_string();
        if crate::next_files::find(&self.next_files, &id).is_some() {
            return Err(format!(
                "{id} is a file given for this run only: it is not kept as a reference"
            ));
        }
        if id.starts_with('S') && self.agent.excerpts.contains_key(&id) {
            return Ok(json!({"stored": id, "note": "already a reference"}));
        }
        match self.item(&id) {
            Some(Item::Live(rec)) => {
                let revision = self.store_live(&id, &rec, why, false).await?;
                Ok(json!({"stored": id, "reference": revision.to_string()[..8]}))
            }
            Some(Item::Stored { revision, source }) => {
                // Recorded as a fact's evidence only: personal talk is not
                // kept as a reference.
                if let Some(talk) = self.agent.records.get(&id).and_then(|r| {
                    crate::personal_talk::why_personal(&r.shown)
                        .or_else(|| crate::personal_talk::why_personal(&r.title))
                }) {
                    return Err(crate::personal_talk::refusal("kept", &talk));
                }
                self.keep(revision, source, why).await?;
                Ok(json!({"stored": id}))
            }
            None => Err(format!(
                "{id:?} is not an item read in this run (L…, U…) — read it first"
            )),
        }
    }

    /// The revision an evidence id stands for, and the texts quotes are
    /// checked against: the item as recorded, and as its read showed it.
    pub(super) async fn evidence_of(
        &mut self,
        id: &str,
    ) -> Result<(Uuid, String, Vec<String>), String> {
        if let Some(file) = crate::next_files::find(&self.next_files, id).cloned() {
            if file.role != "evidence" {
                return Err(format!(
                    "{id} is context for this run, not a source: do not quote it or propose memory \
                     from it"
                ));
            }
            let (shown, _) = withhold_secret_lines(&file.text);
            return Ok((
                file.id,
                format!("file for this run only: {}", file.filename),
                vec![file.text, shown],
            ));
        }
        if let Some((rev, locator, _)) = self.agent.excerpts.get(id).cloned() {
            let text = self.revision_text(rev).await?;
            return Ok((rev, locator, vec![text]));
        }
        match self.item(id) {
            Some(Item::Live(rec)) => {
                let revision = self
                    .store_live(id, &rec, "cited by a proposed statement", true)
                    .await?;
                let mut text = revision_text(&rec.record).unwrap_or_default();
                text.push('\n');
                strings_of(&rec.record, &mut text);
                let locator = format!("{} {}", rec.provider, rec.title);
                Ok((revision, locator, vec![text, rec.shown]))
            }
            Some(Item::Stored { revision, source }) => {
                // Personal talk stays evidence only.
                let personal = self.agent.records.get(id).is_some_and(|r| {
                    crate::personal_talk::why_personal(&r.shown).is_some()
                        || crate::personal_talk::why_personal(&r.title).is_some()
                });
                if !personal {
                    self.keep(revision, source, "cited by a proposed statement")
                        .await?;
                }
                let mut texts = vec![self.revision_text(revision).await?];
                // An item read live and already stored keeps its own name;
                // what this run's read showed is the same version of it (one
                // stored before reads were kept with it lacks that text).
                let locator = match self.agent.records.get(id) {
                    Some(rec) => {
                        texts.push(rec.shown.clone());
                        format!("{} {}", rec.provider, rec.title)
                    }
                    None => format!("upload {id}"),
                };
                Ok((revision, locator, texts))
            }
            None => Err(format!("{id:?} is not an item read in this run")),
        }
    }

    pub(super) async fn revision_text(&self, revision: Uuid) -> Result<String, String> {
        let object: Option<Option<String>> = sqlx::query_scalar(
            "SELECT object_ref FROM source_revisions
              WHERE tenant_id = $1 AND project_id = $2 AND id = $3",
        )
        .bind(self.context.tenant_id.as_uuid())
        .bind(self.project)
        .bind(revision)
        .fetch_optional(self.pool)
        .await
        .map_err(|e| e.to_string())?;
        let record = object
            .flatten()
            .and_then(|o| self.evidence.get_by_str(&o).ok())
            .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
            .unwrap_or_default();
        let mut text = revision_text(&record).unwrap_or_default();
        text.push('\n');
        strings_of(&record, &mut text);
        Ok(text)
    }

    /// The quotes a call cites, each checked character for character
    /// against the item it names (which is kept as a reference).
    pub(super) async fn checked_evidence(
        &mut self,
        call: &ToolCall,
    ) -> Result<Vec<EvidenceRef>, String> {
        let mut refs = Vec::new();
        self.evidence_texts.clear();
        for (id, quote) in evidence_entries(&call.args)? {
            let (revision, locator, texts) = self.evidence_of(&id).await?;
            self.evidence_texts.extend(texts.iter().cloned());
            let texts: Vec<&str> = texts.iter().map(String::as_str).collect();
            let quote = crate::quote_match::find_quote(&texts, &quote).map_err(|why| {
                format!(
                    "the quote is not in {id} exactly as written; copy it character for \
                     character: {why}"
                )
            })?;
            if quote.trim().len() < 8 {
                return Err(format!(
                    "the quote from {id} is too short ({quote:?}; at least 8 characters): quote \
                     the whole line or sentence of {id} it is in"
                ));
            }
            // Korestra's own words copied into the item:
            // marked, so its statement waits for a person.
            let own_words = match texts.iter().find(|t| t.contains(quote.as_str())) {
                Some(text) => crate::own_words::evidence_origin(
                    self.pool,
                    self.evidence,
                    *self.context.tenant_id.as_uuid(),
                    self.project,
                    Some(revision),
                    text,
                    &quote,
                )
                .await
                .map_err(|e| e.to_string())?,
                None => None,
            };
            refs.push(EvidenceRef {
                revision_id: revision.to_string(),
                locator,
                quote,
                own_words,
            });
        }
        Ok(refs)
    }

    /// The next page of open conflicts, or those about a query: each gets
    /// a C number that `settle_conflict` accepts.
    pub(super) async fn list_open_conflicts(&mut self, call: &ToolCall) -> Result<Value, String> {
        let query = arg(call, &["query"]);
        let (page, more) = open_conflicts(
            self.pool,
            *self.context.tenant_id.as_uuid(),
            self.project,
            &self.listed_conflicts,
            &query,
            CONFLICTS_PER_PAGE,
        )
        .await
        .map_err(|e| e.to_string())?;
        let mut out = Vec::new();
        for (id, line) in page {
            let key = format!("C{}", self.next_conflict);
            self.next_conflict += 1;
            self.listed_conflicts.insert(id);
            self.open_conflicts.insert(key.clone(), id);
            out.push(json!({"conflict": key, "text": line}));
        }
        let mut result = json!({"conflicts": out, "not_yet_listed": more});
        if out_is_empty(&result) {
            result["note"] = json!("no other open conflict is waiting to be listed");
        }
        Ok(result)
    }

    /// Answer an open conflict from an item that decides it; the ledger
    /// checks and applies it (`crate::inbox::settle_from_source`).
    pub(super) async fn settle_conflict(&mut self, call: &ToolCall) -> Result<Value, String> {
        let key = arg(call, &["conflict", "id"]);
        let Some(&proposal) = self.open_conflicts.get(&key) else {
            return Err(format!(
                "{key:?} is not one of the open conflicts listed for you"
            ));
        };
        let answer = arg(call, &["answer", "decision"]).to_lowercase();
        let why = arg(call, &["why", "reason"]);
        if why.trim().len() < 4 {
            return Err("say why this item decides it".into());
        }
        // No evidence: judged by which source counts;
        // the side kept keeps its own.
        let given = ["evidence", "quotes"]
            .iter()
            .any(|k| call.args.get(*k).is_some_and(|v| !v.is_null()));
        let refs = if given {
            self.checked_evidence(call).await?
        } else {
            Vec::new()
        };
        if let Some(words) = refs.iter().find_map(|r| r.own_words.as_deref()) {
            return Err(format!(
                "a quote is {product_name}'s own words ({words}) copied into that item: it cannot settle a \
                 conflict. Quote the original source, or leave the conflict for the owner.", product_name = korestra_domain::PRODUCT
            ));
        }
        if refs
            .iter()
            .any(|r| korestra_model::contains_secret_shape(&r.quote))
        {
            return Err("withheld: a quote looks like a credential".into());
        }
        let source = refs.first().map(|r| r.locator.clone()).unwrap_or_default();
        self.refresh_recorded().await?;
        let settled = crate::inbox::settle_from_source(
            self.pool,
            *self.context.tenant_id.as_uuid(),
            self.project,
            *self.context.principal_id.as_uuid(),
            proposal,
            crate::inbox::Settlement {
                answer,
                source,
                evidence: refs,
                why: withhold_secret_lines(&why).0,
            },
        )
        .await
        .map_err(|e| e.to_string())?;
        settled?;
        self.report.settled += 1;
        self.open_conflicts.remove(&key);
        // What is recorded or waiting changed: a refused statement must not
        // be compared with again (seen live: it raised two false conflicts).
        self.recorded = crate::conflicts::load_recorded(
            self.pool,
            *self.context.tenant_id.as_uuid(),
            self.project,
        )
        .await
        .map_err(|e| e.to_string())?;
        Ok(json!({"settled": key,
                  "outcome": "the conflict is answered; the owner is told once and can reopen it"}))
    }

    /// What is recorded and waiting, and what the owner rejected, as they
    /// are now: another run, a Submit or a chat correction may have changed
    /// them since this run started.
    pub(super) async fn refresh_recorded(&mut self) -> Result<(), String> {
        let tenant = *self.context.tenant_id.as_uuid();
        self.recorded = crate::conflicts::load_recorded(self.pool, tenant, self.project)
            .await
            .map_err(|e| e.to_string())?;
        self.rejected = crate::inbox::rejected_keys(self.pool, tenant, self.project)
            .await
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    /// `propose_memory {"statements": [...]}`: each checked and proposed on
    /// its own, as if it were its own call.
    pub(super) async fn propose_batch(&mut self, call: &ToolCall) -> Result<Value, String> {
        let Some(list) = call.args.get("statements").and_then(Value::as_array) else {
            return Err("statements must be a list of statements".into());
        };
        if list.is_empty() {
            return Err("statements is empty".into());
        }
        // Validate every statement first, then classify and queue all valid
        // statements in ONE batched model call instead of up to MAX_BATCH
        // separate uncached conflict-classification calls.
        let mut results: Vec<Option<Value>> = vec![None; list.len()];
        let mut valid_indices: Vec<usize> = Vec::new();
        let mut fresh_batch: Vec<crate::conflicts::Fresh> = Vec::new();
        for (i, item) in list.iter().enumerate() {
            if i >= MAX_BATCH {
                results[i] =
                    Some(json!({"error": format!("at most {MAX_BATCH} statements a call")}));
                continue;
            }
            let one = ToolCall {
                tool: "propose_memory".into(),
                args: item.clone(),
            };
            match self.prepare_proposal(&one).await {
                Ok(fresh) => {
                    valid_indices.push(i);
                    fresh_batch.push(fresh);
                }
                Err(e) => results[i] = Some(json!({"error": e})),
            }
        }
        if !fresh_batch.is_empty() {
            let outcomes = self.commit_proposals(fresh_batch).await?;
            for (idx, outcome) in valid_indices.into_iter().zip(outcomes) {
                results[idx] = Some(json!({"outcome": outcome}));
            }
        }
        let out: Vec<Value> = results
            .into_iter()
            .map(|v| v.unwrap_or_else(|| json!({"error": "internal batch error"})))
            .collect();
        Ok(json!({"results": out}))
    }

    /// Feedback for the owner.
    pub(super) async fn give_feedback(&mut self, call: &ToolCall) -> Result<Value, String> {
        use crate::agent_feedback as fb;
        let resolve_id = arg(call, &["id", "feedback_id"]);
        let resolve_status = arg(call, &["status", "resolve"]);
        if !resolve_id.is_empty() && !resolve_status.is_empty() {
            return self.resolve_feedback(call).await;
        }
        let kind = fb::normal_kind(&arg(call, &["kind", "type"]))?;
        let finding = kind == "finding";
        let (given, cap) = if finding {
            (self.report.findings, fb::MAX_FINDINGS_PER_RUN)
        } else {
            (
                self.report.feedback - self.report.findings,
                fb::MAX_FEEDBACK_PER_RUN,
            )
        };
        if given >= cap {
            return Err(if finding {
                format!("at most {cap} findings a run")
            } else {
                format!("at most {cap} pieces of feedback a run besides findings")
            });
        }
        let items = self.agent.feedback_items(&fb::item_ids(&call.args));
        let (id, times) = fb::give(
            self.pool,
            crate::ProjectScope::new(*self.context.tenant_id.as_uuid(), self.project),
            fb::Giver::Run(self.run_id),
            &kind,
            &arg(call, &["text", "feedback", "message"]),
            &arg(call, &["target", "about"]),
            items,
        )
        .await?;
        self.report.feedback += 1;
        if finding {
            self.report.findings += 1;
        }
        Ok(json!({"id": id, "recorded": true, "times": times,
                  "outcome": if times > 1 { format!("given {times} times") } else { "recorded".into() }}))
    }

    pub(super) async fn list_feedback(&self, call: &ToolCall) -> Result<Value, String> {
        let kind = arg(call, &["kind", "type"]);
        let items = crate::agent_feedback::list_open(
            self.pool,
            *self.context.tenant_id.as_uuid(),
            self.project,
            if kind.is_empty() { None } else { Some(&kind) },
        )
        .await?;
        Ok(json!({"feedback": items, "open": items.len()}))
    }

    pub(super) async fn resolve_feedback(&self, call: &ToolCall) -> Result<Value, String> {
        let raw_id = arg(call, &["id", "feedback_id"]);
        let id = Uuid::parse_str(raw_id.trim())
            .map_err(|_| format!("{raw_id:?} is not a valid feedback uuid"))?;
        let status = arg(call, &["status", "resolve"]);
        let status = if status.is_empty() { "done" } else { &status };
        crate::agent_feedback::resolve(
            self.pool,
            *self.context.tenant_id.as_uuid(),
            self.project,
            id,
            status,
            None,
        )
        .await
    }

    /// The places it watches: `watch_source`,
    /// `unwatch_source`, `list_watched_sources`.
    pub(super) async fn watch_tool(&mut self, call: &ToolCall) -> Result<Value, String> {
        use crate::agent_sources as places;
        let tenant = *self.context.tenant_id.as_uuid();
        let Some(watch) = self.watch.as_mut() else {
            return Err(places::NOT_EVERYWHERE.into());
        };
        let number = |k: &str| {
            call.args.get(k).and_then(|v| {
                v.as_i64()
                    .or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))
            })
        };
        match call.tool.as_str() {
            "list_watched_sources" => {
                let query = arg(call, &["query"]).to_lowercase();
                let offset = number("offset").unwrap_or(0).max(0) as usize;
                let now = chrono::Utc::now();
                let matching: Vec<Value> = watch
                    .rows
                    .iter()
                    .filter(|(_, w)| {
                        query.is_empty()
                            || format!("{} {} {}", w.place.label, w.place.url, w.why)
                                .to_lowercase()
                                .contains(&query)
                    })
                    .map(|(id, w)| json!({"source": id, "place": w.line(now)}))
                    .collect();
                let total = matching.len();
                let page: Vec<Value> = matching
                    .into_iter()
                    .skip(offset)
                    .take(places::LISTED)
                    .collect();
                let next = offset + page.len();
                Ok(json!({"sources": page, "total": total,
                          "more": (next < total).then_some(next)}))
            }
            "unwatch_source" => {
                let key = arg(call, &["source", "id"]);
                let why = truncate(&arg(call, &["why", "reason"]), 300);
                let Some(at) = watch
                    .rows
                    .iter()
                    .position(|(id, _)| id.eq_ignore_ascii_case(&key))
                else {
                    return Err(format!(
                        "{key:?} is not a place you watch (a W… id from SOURCES YOU WATCH or \
                         list_watched_sources)"
                    ));
                };
                if why.trim().is_empty() {
                    return Err("say why it no longer matters (\"why\")".into());
                }
                let (_, w) = watch.rows.remove(at);
                places::unwatch(self.pool, tenant, self.project, w.id, self.run_id, &why)
                    .await
                    .map_err(|e| e.to_string())?;
                Ok(json!({"dropped": true,
                          "outcome": format!("no longer watching {}", w.place.label)}))
            }
            _ => {
                let why = truncate(&arg(call, &["why", "reason"]), 500);
                let every = number("check_every_days")
                    .or_else(|| number("every_days"))
                    .map(|n| n.clamp(1, 90) as i32);
                let whole = call
                    .args
                    .get("whole")
                    .and_then(Value::as_bool)
                    .unwrap_or(true);
                let item = arg(call, &["id", "item"]);
                let source = arg(call, &["source"]);
                let path = arg(call, &["path", "folder"]);
                let by_key = |key: &str| {
                    watch
                        .rows
                        .iter()
                        .find(|(k, _)| k.eq_ignore_ascii_case(key))
                        .map(|(_, w)| w.clone())
                };
                // A place already watched takes a new reason or interval with
                // nothing read from it in this run: a quiet one is slowed down
                // (the agent's feedback).
                let (place, watched) = if !source.is_empty() {
                    let Some(w) = by_key(&source) else {
                        return Err(format!(
                            "{source:?} is not a place you watch (a W… id from SOURCES YOU WATCH \
                             or list_watched_sources)"
                        ));
                    };
                    (w.place.clone(), Some(w))
                } else if let Some(w) = by_key(&item) {
                    (w.place.clone(), Some(w))
                } else {
                    let place = if item.is_empty() {
                        places::place_from_url(&arg(call, &["url", "link"]))?
                    } else {
                        let Some(rec) = self.agent.records.get(&item) else {
                            return Err(format!(
                                "{item:?} is not an item you read in this run (an L… id)"
                            ));
                        };
                        places::place_from_record(
                            &rec.key,
                            &rec.record,
                            whole,
                            Some(path.as_str()).filter(|p| !p.trim().is_empty()),
                            self.agent.live_url(&rec.key),
                        )?
                    }
                    .named(&arg(call, &["name", "title"]));
                    let watched = watch
                        .rows
                        .iter()
                        .find(|(_, w)| places::same_place(&w.place, &place))
                        .map(|(_, w)| w.clone());
                    (place, watched)
                };
                let why = match &watched {
                    Some(w) if why.trim().chars().count() < 3 => w.why.clone(),
                    _ => why,
                };
                if why.trim().chars().count() < 3 {
                    return Err("say why this place matters to the project (\"why\")".into());
                }
                let every = every
                    .or(watched.as_ref().map(|w| w.every_days))
                    .unwrap_or(places::DEFAULT_EVERY_DAYS);
                if watched.is_none() && !seen_place(&self.agent.records, &self.agent.looked, &place)
                {
                    return Err(format!(
                        "you did not read, list or search anything in {} or anything that names \
                         it in this run: look at it first",
                        place.label
                    ));
                }
                let (id, outcome) = places::watch(
                    self.pool,
                    crate::ProjectScope::new(tenant, self.project),
                    self.run_id,
                    &place,
                    &why,
                    every,
                    watch.added < places::MAX_NEW_PER_RUN,
                )
                .await?;
                if outcome == "added" {
                    watch.added += 1;
                    self.report.sources_watched += 1;
                }
                let key = match watch.rows.iter_mut().find(|(_, w)| w.id == id) {
                    Some((key, w)) => {
                        w.why = why;
                        w.every_days = every;
                        key.clone()
                    }
                    None => {
                        let key = format!("W{}", watch.next);
                        watch.next += 1;
                        watch.rows.push((
                            key.clone(),
                            places::Watched {
                                id,
                                place: place.clone(),
                                why,
                                every_days: every,
                                last_checked_at: None,
                                times_checked: 0,
                            },
                        ));
                        key
                    }
                };
                Ok(json!({"source": key, "added": outcome == "added",
                          "outcome": format!("{outcome}: {}", place.label)}))
            }
        }
    }

    /// Rewrite what the project learned.
    pub(super) async fn learn(&mut self, call: &ToolCall) -> Result<Value, String> {
        let field = |k: &str| {
            call.args
                .get(k)
                .and_then(Value::as_str)
                .map(str::to_string)
                .filter(|t| !t.trim().is_empty())
        };
        let (answering, collecting) = (field("answering"), field("collecting"));
        if answering.is_none() && collecting.is_none() {
            return Err("give \"answering\", \"collecting\" or both".into());
        }
        crate::agent_feedback::learn(
            self.pool,
            *self.context.tenant_id.as_uuid(),
            self.project,
            Some(self.run_id),
            answering.as_deref(),
            collecting.as_deref(),
        )
        .await
        .map_err(|e| e.to_string())?;
        Ok(json!({"saved": true}))
    }

    pub(super) async fn prepare_proposal(
        &mut self,
        call: &ToolCall,
    ) -> Result<crate::conflicts::Fresh, String> {
        let statement = arg(call, &["statement", "text", "fact"]);
        if statement.len() < 8 {
            return Err("a statement is required".into());
        }
        let kind = {
            let k = arg(call, &["kind", "type"]).to_lowercase();
            if k.is_empty() {
                // Omitted kind never silently escalates to a binding decision.
                "assumption".to_string()
            } else if KINDS.contains(&k.as_str()) {
                k
            } else {
                return Err(format!("kind must be one of {}", KINDS.join(", ")));
            }
        };
        let modality = {
            let m = arg(call, &["modality"]).to_lowercase();
            match m.as_str() {
                "asserted" | "tentative" => m,
                "" => match kind.as_str() {
                    "assumption" | "proposal" => "tentative".to_string(),
                    _ => "asserted".to_string(),
                },
                _ => return Err("modality must be \"asserted\" or \"tentative\"".into()),
            }
        };
        let scope = call.args.get("scope").and_then(|v| match v {
            Value::Object(map) if !map.is_empty() => Some(Value::Object(map.clone())),
            Value::String(s) if !s.trim().is_empty() => Some(json!({"label": s.trim()})),
            _ => None,
        });
        let valid_from = {
            let v = arg(call, &["valid_from"]);
            (!v.is_empty()).then_some(v)
        };
        let valid_to = {
            let v = arg(call, &["valid_to"]);
            (!v.is_empty()).then_some(v)
        };
        let refs = self.checked_evidence(call).await?;
        // A relative time stays in the source's words; a date worked out
        // from them is kept beside the statement, marked.
        let quotes: Vec<&str> = refs.iter().map(|r| r.quote.as_str()).collect();
        let when = arg(call, &["when", "time_words"]);
        let date = arg(call, &["date", "resolved_date"]);
        let time = crate::time_words::check(
            &statement,
            &quotes,
            Some(when.as_str()).filter(|w| !w.is_empty()),
            Some(date.as_str()).filter(|d| !d.is_empty()),
        )
        .map_err(|why| format!("not proposed: {why}"))?;
        // Personal talk is refused in code, whatever the prompt said.
        if let Some(why) = std::iter::once(statement.as_str())
            .chain(quotes.iter().copied())
            .find_map(crate::personal_talk::why_personal)
        {
            return Err(crate::personal_talk::refusal("proposed", &why));
        }
        let screened = withhold_secret_lines(&statement).0;
        if korestra_model::contains_secret_shape(&screened)
            || refs
                .iter()
                .any(|r| korestra_model::contains_secret_shape(&r.quote))
        {
            return Err("withheld: the statement or a quote looks like a credential".into());
        }
        let subject = Some(arg(call, &["subject"]))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "project".into());
        let predicate = Some(arg(call, &["predicate", "aspect"]))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "states".into());
        let value = call
            .args
            .get("value")
            .cloned()
            .filter(|v| !v.is_null() && v.as_str() != Some(""))
            .unwrap_or_else(|| Value::String(statement.clone()));
        // The statement's words found in its items are theirs, never Korestra's,
        // wherever the memory written from it is copied — unless the evidence
        // was already flagged as Korestra's own words.
        if !refs.iter().any(|r| r.own_words.is_some()) {
            let given: Vec<&str> = self.evidence_texts.iter().map(String::as_str).collect();
            if let Err(e) = crate::own_words::note_repeated(
                self.pool,
                *self.context.tenant_id.as_uuid(),
                self.project,
                &[&statement],
                &given,
            )
            .await
            {
                tracing::warn!(error = %e, "a statement's repeated words could not be recorded");
            }
        }
        Ok(crate::conflicts::Fresh {
            id: Uuid::new_v4(),
            side: ClaimSide {
                subject,
                predicate,
                object_value: value,
                statement,
                kind,
                modality,
                evidence: refs,
                claim_id: None,
                scope,
                valid_from,
                valid_to,
                time_words: time.words,
                resolved_date: time.date,
                date_basis: time.basis,
            },
            uncertainty: vec![],
        })
    }

    pub(super) async fn commit_proposals(
        &mut self,
        fresh: Vec<crate::conflicts::Fresh>,
    ) -> Result<Vec<String>, String> {
        use crate::distill::QueueOutcome;
        self.refresh_recorded().await?;
        let before = self.counts.clone();
        let (_, outcomes) = crate::distill::queue_statements_with_outcomes(
            self.pool,
            self.model,
            (self.context, self.project),
            &mut self.recorded,
            &self.rejected,
            fresh,
            &mut self.counts,
        )
        .await
        .map_err(|e| e.to_string())?;
        self.report.model_calls += self.counts.model_calls - before.model_calls;
        let mut messages = Vec::with_capacity(outcomes.len());
        for o in outcomes {
            let msg = match o {
                QueueOutcome::PreviouslyRejected => {
                    "not proposed: the owner rejected this statement before".to_string()
                }
                QueueOutcome::Duplicate => {
                    "not proposed: memory (or an open proposal) already says this".to_string()
                }
                QueueOutcome::Conflict(proposal_id) => {
                    self.report.proposals += 1;
                    self.report.conflicts += 1;
                    // It is an open conflict like the others: an item that decides
                    // it may settle it, in this run too.
                    let key = format!("C{}", self.next_conflict);
                    self.next_conflict += 1;
                    self.open_conflicts.insert(key.clone(), proposal_id);
                    format!(
                        "queued as conflict {key}: it disagrees with something recorded or \
                         proposed; the owner decides in Review, unless an item you read decides \
                         it (settle_conflict {key})"
                    )
                }
                QueueOutcome::Queued => {
                    self.report.proposals += 1;
                    "queued: it goes into memory at the end of this run unless something conflicts"
                        .to_string()
                }
            };
            messages.push(msg);
        }
        Ok(messages)
    }

    pub(super) async fn propose_memory(&mut self, call: &ToolCall) -> Result<Value, String> {
        let fresh = self.prepare_proposal(call).await?;
        let outcome = self
            .commit_proposals(vec![fresh])
            .await?
            .into_iter()
            .next()
            .unwrap_or_default();
        Ok(json!({"outcome": outcome}))
    }

    /// The owner's verdict on an item, when they gave one.
    pub(super) async fn owner_verdict(&self, rec: &LiveRecord) -> Result<Option<String>, String> {
        sqlx::query_scalar(
            "SELECT verdict FROM item_relevance
              WHERE tenant_id = $1 AND project_id = $2 AND source_id = $3 AND item_ref = $4
                AND decided_by = 'owner'",
        )
        .bind(self.context.tenant_id.as_uuid())
        .bind(self.project)
        .bind(rec.source)
        .bind(&rec.key)
        .fetch_optional(self.pool)
        .await
        .map_err(|e| e.to_string())
    }

    /// Set aside a project item that can be ignored (archived, superseded, a
    /// duplicate): recorded with its reason and listed in Review → Set aside.
    /// Personal talk, or an item the reason calls not about the project, is
    /// ignored instead.
    pub(super) async fn set_aside(&mut self, call: &ToolCall) -> Result<Value, String> {
        let id = arg(call, &["id", "item"]);
        let reason = arg(call, &["reason", "why"]);
        let url = arg(call, &["url", "link", "place"]);
        let whole = call
            .args
            .get("whole")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if whole || (id.is_empty() && !url.is_empty()) {
            return self.set_aside_place(&id, &url, &reason).await;
        }
        let Some(rec) = self.agent.records.get(&id).cloned() else {
            return Err(format!("{id:?} is not an item read live in this run"));
        };
        let personal = crate::personal_talk::why_personal(&rec.shown)
            .or_else(|| crate::personal_talk::why_personal(&rec.title));
        if personal.is_some() || off_topic(&reason) {
            return self.ignore_one(&id).await;
        }
        if self.owner_verdict(&rec).await?.as_deref() == Some("relevant") {
            return Err(format!(
                "{id} was put back by the owner: it is about this project; do not set it aside"
            ));
        }
        sqlx::query(
            r#"
            INSERT INTO item_relevance (tenant_id, project_id, source_id, item_ref, container,
                                        verdict, reason, decided_by, revision_id, basis_hash,
                                        decided_at)
            VALUES ($1, $2, $3, $4, '', 'not_relevant', $5, 'model', NULL, 'agent', NOW())
            ON CONFLICT (tenant_id, project_id, source_id, item_ref)
            DO UPDATE SET verdict = 'not_relevant', reason = EXCLUDED.reason,
                          decided_by = 'model', decided_at = NOW()
            WHERE item_relevance.decided_by <> 'owner'
            "#,
        )
        .bind(self.context.tenant_id.as_uuid())
        .bind(self.project)
        .bind(rec.source)
        .bind(&rec.key)
        .bind(format!(
            "{}: {}",
            crate::set_aside::PREFIX,
            truncate(&withhold_secret_lines(&reason).0, 200)
        ))
        .execute(self.pool)
        .await
        .map_err(|e| e.to_string())?;
        self.report.set_aside += 1;
        Ok(json!({"set_aside": id}))
    }

    /// `set_aside {"id", "whole": true}` / `{"url"}`: a whole place that is
    /// the project's but can be ignored — listed for the owner and named to
    /// later runs to skip; nothing blocks a read.
    pub(super) async fn set_aside_place(
        &mut self,
        id: &str,
        url: &str,
        reason: &str,
    ) -> Result<Value, String> {
        use crate::agent_sources as places;
        if reason.trim().chars().count() < 3 {
            return Err("say why the place can be ignored (\"reason\")".into());
        }
        let rec =
            if id.is_empty() {
                None
            } else {
                Some(self.agent.records.get(id).cloned().ok_or_else(|| {
                    format!("{id:?} is not an item read live in this run (an L… id)")
                })?)
            };
        let private = rec.as_ref().is_some_and(|r| {
            r.key.starts_with("slack:D")
                || matches!(r.record["conversation_kind"].as_str(), Some("im" | "mpim"))
        });
        // Not the project's, or a private conversation: nothing recorded.
        if off_topic(reason) || private {
            self.report.ignored += 1;
            return Ok(
                json!({"ignored": if id.is_empty() { "the place" } else { id },
                             "note": "a place that is not about the project, or a private \
                                      conversation, is not recorded: do not read it again"}),
            );
        }
        let place = match &rec {
            Some(r) => places::place_from_record(
                &r.key,
                &r.record,
                true,
                None,
                self.agent.live_url(&r.key),
            )?,
            None => places::place_from_url(url)?,
        };
        if !seen_place(&self.agent.records, &self.agent.looked, &place) {
            return Err(format!(
                "you did not read anything from {} or anything that names it in this run: read \
                 it first",
                place.label
            ));
        }
        let linked: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM project_links
                             WHERE tenant_id = $1 AND project_id = $2 AND provider = $3
                               AND lower(container) = lower($4)
                               AND COALESCE(page_id, '') = $5)",
        )
        .bind(self.context.tenant_id.as_uuid())
        .bind(self.project)
        .bind(&place.provider)
        .bind(&place.container)
        .bind(&place.item)
        .fetch_one(self.pool)
        .await
        .map_err(|e| e.to_string())?;
        if linked {
            return Err(format!(
                "{} is one of the project's links: the owner chose it; set aside items in it \
                 instead",
                place.label
            ));
        }
        if self.places_set_aside >= crate::set_aside::MAX_PLACES_PER_RUN {
            return Err(format!(
                "at most {} places a run",
                crate::set_aside::MAX_PLACES_PER_RUN
            ));
        }
        let reason = truncate(&withhold_secret_lines(reason).0, 300);
        crate::set_aside::set_aside_place(
            self.pool,
            *self.context.tenant_id.as_uuid(),
            self.project,
            self.run_id,
            &place,
            &reason,
        )
        .await?;
        // A place set aside is not also watched.
        if let Some(watch) = self.watch.as_mut() {
            if let Some(at) = watch.rows.iter().position(|(_, w)| {
                w.place.provider == place.provider
                    && w.place.container.eq_ignore_ascii_case(&place.container)
                    && w.place.item == place.item
            }) {
                let (_, w) = watch.rows.remove(at);
                places::unwatch(
                    self.pool,
                    *self.context.tenant_id.as_uuid(),
                    self.project,
                    w.id,
                    self.run_id,
                    &format!("set aside: {reason}"),
                )
                .await
                .map_err(|e| e.to_string())?;
            }
        }
        self.places_set_aside += 1;
        self.report.set_aside += 1;
        Ok(json!({"set_aside": place.label,
                  "outcome": "listed for the owner; later runs are told to skip it"}))
    }

    /// `ignore {"id"}` / `{"ids": [...]}`: nothing is recorded about the item.
    pub(super) async fn ignore(&mut self, call: &ToolCall) -> Result<Value, String> {
        if let Some(ids) = call.args.get("ids").and_then(|v| v.as_array()) {
            let mut ignored = Vec::new();
            let mut refused = Vec::new();
            for id in ids.iter().filter_map(|v| v.as_str()).take(50) {
                match self.ignore_one(id).await {
                    Ok(_) => ignored.push(id.to_string()),
                    Err(e) => refused.push(json!({"id": id, "error": e})),
                }
            }
            return Ok(json!({"ignored": ignored, "refused": refused,
                             "note": IGNORED_NOTE}));
        }
        let id = arg(call, &["id", "item", "ref"]);
        self.ignore_one(&id).await
    }

    /// Records nothing, and removes what an earlier run set aside about the
    /// item; the owner's own verdict stays.
    pub(super) async fn ignore_one(&mut self, id: &str) -> Result<Value, String> {
        let Some(rec) = self.agent.records.get(id).cloned() else {
            return Err(format!("{id:?} is not an item read live in this run"));
        };
        if self.owner_verdict(&rec).await?.as_deref() == Some("relevant") {
            return Err(format!(
                "{id} was put back by the owner: it is about this project; do not ignore it"
            ));
        }
        sqlx::query(
            "DELETE FROM item_relevance
              WHERE tenant_id = $1 AND project_id = $2 AND source_id = $3 AND item_ref = $4
                AND decided_by = 'model' AND verdict = 'not_relevant'",
        )
        .bind(self.context.tenant_id.as_uuid())
        .bind(self.project)
        .bind(rec.source)
        .bind(&rec.key)
        .execute(self.pool)
        .await
        .map_err(|e| e.to_string())?;
        self.report.ignored += 1;
        Ok(json!({"ignored": id, "note": IGNORED_NOTE}))
    }

    pub(super) async fn list_uploads(&mut self) -> Result<Value, String> {
        let rows = sqlx::query(
            "SELECT r.id, r.source_id,
                    COALESCE(r.metadata->>'title', r.metadata->>'source_label', r.item_ref) AS title,
                    r.observed_timestamp
               FROM source_revisions r JOIN sources s
                 ON s.tenant_id = r.tenant_id AND s.project_id = r.project_id AND s.id = r.source_id
              WHERE r.tenant_id = $1 AND r.project_id = $2 AND s.provider = 'upload'
              ORDER BY r.observed_timestamp DESC LIMIT 50",
        )
        .bind(self.context.tenant_id.as_uuid())
        .bind(self.project)
        .fetch_all(self.pool)
        .await
        .map_err(|e| e.to_string())?;
        let mut items = Vec::new();
        for r in rows {
            let revision: Uuid = r.get("id");
            let source: Uuid = r.get("source_id");
            let id = match self.uploads.iter().find(|(_, (rev, _))| *rev == revision) {
                Some((id, _)) => id.clone(),
                None => {
                    let id = format!("U{}", self.uploads.len() + 1);
                    self.uploads.insert(id.clone(), (revision, source));
                    id
                }
            };
            let at: chrono::DateTime<chrono::Utc> = r.get("observed_timestamp");
            items.push(json!({"id": id, "name": r.get::<String, _>("title"),
                              "uploaded": at.to_rfc3339()}));
        }
        Ok(json!({"uploads": items}))
    }

    pub(super) async fn read_next_file(&mut self, call: &ToolCall) -> Result<Value, String> {
        let id = arg(call, &["id", "file"]);
        let Some(file) = crate::next_files::find(&self.next_files, &id).cloned() else {
            return Err(format!(
                "{id:?} is not a file given for this run (N1, N2, …)"
            ));
        };
        let (text, _) = withhold_secret_lines(&file.text);
        let offset = call
            .args
            .get("offset")
            .and_then(|v| {
                v.as_u64()
                    .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
            })
            .unwrap_or(0) as usize;
        let rest: String = text.chars().skip(offset).take(8_000).collect();
        let more = text
            .chars()
            .count()
            .saturating_sub(offset + rest.chars().count());
        let mut out = json!({
            "id": file.nid,
            "role": file.role,
            "filename": file.filename,
            "text": rest,
        });
        if more > 0 {
            out["more"] = json!({"id": file.nid, "offset": offset + rest.chars().count()});
        }
        if file.role != "evidence" {
            out["note"] = json!(
                "context for this run, not a source: do not quote it or propose memory from it"
            );
        }
        if text.trim().is_empty() {
            let bytes =
                crate::next_files::bytes_of(self.pool, *self.context.tenant_id.as_uuid(), file.id)
                    .await
                    .map_err(|e| e.to_string())?
                    .unwrap_or_default();
            if !bytes.is_empty() {
                let name = file.filename.clone();
                let declared = file.media_type.clone();
                let (prepared, bytes) = crate::settings::spawn_blocking(move || {
                    let p = korestra_attachments::prepare(
                        &name,
                        declared.as_deref(),
                        &bytes,
                        &Default::default(),
                    );
                    (p, bytes)
                })
                .await
                .map_err(|e| e.to_string())?;
                let (media, media_type) = match prepared.model_bytes {
                    Some((b, t)) => (b, t),
                    None => (bytes, prepared.media_type.clone()),
                };
                match self
                    .agent
                    .give_media(crate::chat::source_files::MediaInput {
                        id: &file.nid,
                        name: &prepared.name,
                        kind: crate::chat::source_files::media_kind(
                            prepared.kind,
                            prepared.meta["scanned"] == true,
                        ),
                        media_type,
                        bytes: media,
                        from_source: false,
                        note: prepared.note.as_deref(),
                    }) {
                    Ok(given) => out["shown"] = given["note"].clone(),
                    Err(why) => out["not_shown"] = json!(why),
                }
            }
        }
        Ok(out)
    }

    pub(super) async fn read_upload(&mut self, call: &ToolCall) -> Result<Value, String> {
        let id = arg(call, &["id"]);
        let Some((revision, _)) = self.uploads.get(&id).copied() else {
            return Err(format!(
                "{id:?} is not an upload listed in this run (list_uploads)"
            ));
        };
        let text = self.revision_text(revision).await?;
        let (text, _) = withhold_secret_lines(&text);
        let shown = truncate(&text, 8_000);
        let mut out = json!({"id": id, "text": shown});
        // A chat's file kept as an upload is Korestra's own words.
        let read = crate::own_words::Read {
            id: id.clone(),
            text: shown,
            place: Some(crate::own_words::Place::Revision(revision)),
        };
        if let Ok(marks) = crate::own_words::notes_for(
            self.pool,
            self.evidence,
            *self.context.tenant_id.as_uuid(),
            self.project,
            &[read],
        )
        .await
        {
            if !marks.is_empty() {
                out["korestra_own_words"] = Value::Array(marks);
            }
        }
        // A picture, a recording, a video or a scan has no text: shown to a
        // model that takes it, or why not.
        if let Some((name, declared, bytes)) = crate::uploads::file_without_text(
            self.pool,
            self.evidence,
            *self.context.tenant_id.as_uuid(),
            self.project,
            revision,
        )
        .await
        {
            let (prepared, bytes) = crate::settings::spawn_blocking(move || {
                let p = korestra_attachments::prepare(
                    &name,
                    declared.as_deref(),
                    &bytes,
                    &Default::default(),
                );
                (p, bytes)
            })
            .await
            .map_err(|e| e.to_string())?;
            let (media, media_type) = match prepared.model_bytes {
                Some((b, t)) => (b, t),
                None => (bytes, prepared.media_type.clone()),
            };
            match self
                .agent
                .give_media(crate::chat::source_files::MediaInput {
                    id: &id,
                    name: &prepared.name,
                    kind: crate::chat::source_files::media_kind(
                        prepared.kind,
                        prepared.meta["scanned"] == true,
                    ),
                    media_type,
                    bytes: media,
                    from_source: false,
                    note: prepared.note.as_deref(),
                }) {
                Ok(given) => out["shown"] = given["note"].clone(),
                Err(why) => out["not_shown"] = json!(why),
            }
        }
        Ok(out)
    }

    pub(super) async fn propose_loop(&mut self, call: &ToolCall) -> Result<Value, String> {
        let text = arg(call, &["text", "statement"]);
        let mut cites = crate::agent_feedback::item_ids(&call.args);
        if cites.is_empty() {
            cites = call
                .args
                .get("citations")
                .and_then(|v| v.as_array())
                .into_iter()
                .flatten()
                .filter_map(|v| v.as_str().map(|s| s.trim().to_string()))
                .filter(|s| !s.is_empty())
                .collect();
        }
        if cites.is_empty() {
            // One id, or ids in a string ("L1, L2"): seen live.
            let one = arg(call, &["citation", "citations"]);
            cites = one
                .split([',', ' '])
                .map(|s| s.trim_matches(|c: char| "[]\"' ".contains(c)).to_string())
                .filter(|s| !s.is_empty())
                .collect();
        }
        let id = crate::open_loops::record(
            self.pool,
            *self.context.tenant_id.as_uuid(),
            self.project,
            &text,
            &cites,
            "agent",
        )
        .await?;
        Ok(json!({"id": id, "recorded": true, "in_memory": false}))
    }

    pub(super) async fn close_loop(&mut self, call: &ToolCall) -> Result<Value, String> {
        let id = Uuid::parse_str(arg(call, &["id", "loop"]).trim())
            .map_err(|_| "the loop id is not one that was listed".to_string())?;
        let given = arg(call, &["citation", "item", "ref", "reference"]);
        let given = given.trim_matches(|c: char| "[]\"' ".contains(c));
        // An item of this run stands for its revision; one read but not kept
        // as it reads now is named (the agent's feedback).
        let citation = match self.item(given) {
            Some(Item::Stored { revision, .. }) => revision.to_string(),
            Some(Item::Live(_)) => {
                return Err(format!(
                    "{given} is not kept as it reads now: keep it with store_reference, then \
                     close the loop with it"
                ))
            }
            None => given.to_string(),
        };
        crate::open_loops::close_from_kept(
            self.pool,
            *self.context.tenant_id.as_uuid(),
            self.project,
            id,
            &citation,
        )
        .await?;
        Ok(json!({"id": id, "status": "closed"}))
    }

    pub(super) async fn list_open_loops(&mut self, call: &ToolCall) -> Result<Value, String> {
        let query = arg(call, &["query"]);
        let words: Vec<String> = query.split_whitespace().map(|w| w.to_lowercase()).collect();
        let offset = call
            .args
            .get("offset")
            .and_then(|v| {
                v.as_i64()
                    .or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))
            })
            .unwrap_or(0)
            .max(0) as usize;
        let rows = crate::open_loops::list_open(
            self.pool,
            *self.context.tenant_id.as_uuid(),
            self.project,
        )
        .await?;
        let matching: Vec<Value> = rows
            .into_iter()
            .filter(|v| {
                if words.is_empty() {
                    return true;
                }
                let hay = format!("{} {}", v["text"].as_str().unwrap_or(""), v["citations"])
                    .to_lowercase();
                words.iter().all(|w| hay.contains(w))
            })
            .collect();
        let total = matching.len();
        let page: Vec<Value> = matching
            .into_iter()
            .skip(offset)
            .take(crate::open_loops::LISTED)
            .collect();
        let next = offset + page.len();
        Ok(json!({
            "loops": page,
            "total": total,
            "more": (next < total).then_some(next),
        }))
    }

    pub(super) async fn run_tool(&mut self, call: &ToolCall, only_compact: bool) -> (Value, bool) {
        let decoded = ToolCall {
            tool: call.tool.clone(),
            args: decode_structured_args(call.args.clone()),
        };
        let call = &decoded;
        if only_compact && call.tool != "compact" {
            return (
                json!({"tool": call.tool, "args": call.args,
                       "result": {"error": "your context is nearly full: call compact first"}}),
                false,
            );
        }
        let result: Result<Value, String> = match call.tool.as_str() {
            "store_reference" => self.store_reference(call).await,
            "store_items" => self.store_items(call).await,
            "propose_memory" if call.args.get("statements").is_some() => {
                self.propose_batch(call).await
            }
            "propose_memory" => self.propose_memory(call).await,
            "give_feedback" => self.give_feedback(call).await,
            "list_feedback" => self.list_feedback(call).await,
            "resolve_feedback" => self.resolve_feedback(call).await,
            "learn" => self.learn(call).await,
            "watch_source" | "unwatch_source" | "list_watched_sources" => {
                self.watch_tool(call).await
            }
            "set_aside" => self.set_aside(call).await,
            "ignore" => self.ignore(call).await,
            "settle_conflict" => self.settle_conflict(call).await,
            "list_open_conflicts" => self.list_open_conflicts(call).await,
            "propose_loop" => self.propose_loop(call).await,
            "close_loop" => self.close_loop(call).await,
            "list_open_loops" => self.list_open_loops(call).await,
            "list_uploads" => self.list_uploads().await,
            "read_upload" => self.read_upload(call).await,
            "read_next_file" => self.read_next_file(call).await,
            "save_notes" => {
                let text = arg(call, &["text", "notes"]);
                self.notes = Some(truncate(&withhold_secret_lines(&text).0, 4_000));
                Ok(json!({"saved": true}))
            }
            "compact" | "finish" => Ok(json!({"ok": true})),
            _ => {
                return match self.agent.run(call).await {
                    Ok(v) => (v, false),
                    Err(e) => (
                        json!({"tool": call.tool, "args": call.args,
                               "result": {"error": e.to_string()}}),
                        true,
                    ),
                };
            }
        };
        match result {
            Ok(v) => (
                json!({"tool": call.tool, "args": call.args, "result": v}),
                false,
            ),
            Err(e) => (
                json!({"tool": call.tool, "args": call.args, "result": {"error": e}}),
                false,
            ),
        }
    }
}

pub(super) const CONFLICTS_PER_PAGE: usize = 20;

/// Conflicts the agent may settle: open, not being answered by the owner,
/// not reopened by the owner, and not listed to it yet in this run. Oldest
/// first: at most `limit` (those about `query` when one is given) as
/// (proposal, one line), and how many more remain unlisted.
pub(super) async fn open_conflicts(
    pool: &PgPool,
    tenant: Uuid,
    project: Uuid,
    listed: &BTreeSet<Uuid>,
    query: &str,
    limit: usize,
) -> Result<(Vec<(Uuid, String)>, usize), sqlx::Error> {
    let rows: Vec<(Value,)> = sqlx::query_as(
        "SELECT payload FROM proposals
          WHERE tenant_id = $1 AND project_id = $2 AND status = 'open'
            AND submission_id IS NULL AND payload IS NOT NULL
            AND NOT (payload ? 'reopened_at')
          ORDER BY created_at",
    )
    .bind(tenant)
    .bind(project)
    .fetch_all(pool)
    .await?;
    let side = |s: &ClaimSide| {
        let from: Vec<String> = s
            .evidence
            .iter()
            .map(|e| truncate(&e.locator, 60))
            .collect();
        format!(
            "\"{}\"{}",
            truncate(&s.statement, 240),
            if from.is_empty() {
                String::new()
            } else {
                format!(" (from {})", from.join("; "))
            }
        )
    };
    let words: Vec<String> = query.split_whitespace().map(|w| w.to_lowercase()).collect();
    let mut matching: Vec<(Uuid, String)> = rows
        .into_iter()
        .filter_map(|(payload,)| {
            serde_json::from_value::<crate::review::ReviewProposal>(payload).ok()
        })
        .filter(crate::review::is_conflict)
        .filter(|p| !listed.contains(&p.id))
        .map(|p| {
            let line = format!(
                "new {} vs {} {} (open since {})",
                side(&p.candidate),
                if p.neighbor_proposal_id.is_some() {
                    "waiting"
                } else {
                    "recorded"
                },
                side(&p.neighbor),
                p.first_seen_at.format("%Y-%m-%d")
            );
            (p.id, line)
        })
        .filter(|(_, line)| {
            let low = line.to_lowercase();
            words.iter().all(|w| low.contains(w))
        })
        .collect();
    let rest = matching.len().saturating_sub(limit);
    matching.truncate(limit);
    Ok((matching, rest))
}

fn out_is_empty(v: &Value) -> bool {
    v["conflicts"].as_array().is_some_and(|a| a.is_empty())
}

/// Every `L…` id a tool result names (an item, or the items of a list).
fn collect_item_ids(v: &Value, out: &mut BTreeSet<String>) {
    match v {
        Value::Object(o) => {
            if let Some(id) = o.get("id").and_then(|i| i.as_str()) {
                if id.starts_with('L') {
                    out.insert(id.to_string());
                }
            }
            for x in o.values() {
                collect_item_ids(x, out);
            }
        }
        Value::Array(a) => a.iter().for_each(|x| collect_item_ids(x, out)),
        _ => {}
    }
}

/// A provider's name as people read it.
pub fn provider_name(provider: &str) -> &'static str {
    match provider {
        "github" => "GitHub",
        "jira" => "Jira",
        "confluence" => "Confluence",
        "google_drive" => "Google Drive",
        "google_chat" => "Google Chat",
        "web" => "Web pages",
        "slack" => "Slack",
        _ => "This source",
    }
}

/// When the agent last ran to the end, and the notes it left.
pub(super) async fn last_run(
    pool: &PgPool,
    tenant: Uuid,
    project: Uuid,
) -> Result<Option<(chrono::DateTime<chrono::Utc>, String)>, sqlx::Error> {
    let row = sqlx::query(
        "SELECT started_at, notes FROM agent_runs
          WHERE tenant_id = $1 AND project_id = $2 AND status IN ('done', 'stopped')
          ORDER BY started_at DESC LIMIT 1",
    )
    .bind(tenant)
    .bind(project)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(|r| (r.get("started_at"), r.get("notes"))))
}
