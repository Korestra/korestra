// SPDX-License-Identifier: Apache-2.0
//! Agent, memory, references, web-fetch, models, usage, and brief CLI commands.

use std::path::PathBuf;

use super::*;

pub(super) fn agent_cmd(
    data_dir: PathBuf,
    database_url: Option<String>,
    command: AgentCommand,
) -> Result<String, String> {
    let rt = tokio::runtime::Runtime::new().map_err(|e| e.to_string())?;
    rt.block_on(async move {
        let pool = cli_pool(database_url).await?;
        let ctx = ensure_identity(&pool, &data_dir).await?;
        match command {
            AgentCommand::Sources {
                project,
                remove,
                restore,
            } => {
                let proj = resolve_project(&pool, ctx.tenant_id, &project).await?;
                let (tenant, id) = (*ctx.tenant_id.as_uuid(), *proj.as_uuid());
                for (sid, status) in [(remove, "removed"), (restore, "watching")] {
                    if let Some(sid) = sid {
                        let found = korestra_api::agent_sources::set_status(
                            &pool,
                            tenant,
                            id,
                            sid,
                            status,
                            *ctx.principal_id.as_uuid(),
                        )
                        .await
                        .map_err(|e| e.to_string())?;
                        if !found {
                            return Err(format!("no watched place {sid} in this project"));
                        }
                    }
                }
                let items = korestra_api::agent_sources::list(&pool, tenant, id)
                    .await
                    .map_err(|e| e.to_string())?;
                if items.is_empty() {
                    return Ok("the agent watches no places for this project (it adds them \
                               only when the project searches everywhere)"
                        .into());
                }
                let mut out = String::new();
                for p in &items {
                    let last = p["last_checked_at"]
                        .as_str()
                        .map(|t| t.get(..10).unwrap_or(t).to_string())
                        .unwrap_or_else(|| "never".into());
                    out.push_str(&format!(
                        "{}  {:<8} {}\n    {}\n    why: {}\n    every {} day(s); last read {last}{}\n",
                        p["id"].as_str().unwrap_or(""),
                        p["status"].as_str().unwrap_or(""),
                        p["label"].as_str().unwrap_or(""),
                        p["url"].as_str().unwrap_or(""),
                        p["why"].as_str().unwrap_or(""),
                        p["check_every_days"].as_i64().unwrap_or(0),
                        match p["status_reason"].as_str().unwrap_or("") {
                            "" => String::new(),
                            r => format!("; {r}"),
                        }
                    ));
                }
                Ok(out.trim_end().to_string())
            }
            AgentCommand::Feedback {
                project,
                done,
                dismiss,
                kind,
            } => {
                let kind = kind
                    .as_deref()
                    .map(korestra_api::agent_feedback::normal_kind)
                    .transpose()?;
                let proj = resolve_project(&pool, ctx.tenant_id, &project).await?;
                let (tenant, id) = (*ctx.tenant_id.as_uuid(), *proj.as_uuid());
                for (fid, status) in [(done, "done"), (dismiss, "dismissed")] {
                    if let Some(fid) = fid {
                        let found = korestra_api::agent_feedback::set_status(
                            &pool,
                            tenant,
                            id,
                            fid,
                            status,
                            *ctx.principal_id.as_uuid(),
                        )
                        .await
                        .map_err(|e| e.to_string())?;
                        if !found {
                            return Err(format!("no feedback {fid} in this project"));
                        }
                    }
                }
                // Open findings come first.
                let items: Vec<serde_json::Value> =
                    korestra_api::agent_feedback::list(&pool, tenant, id)
                        .await
                        .map_err(|e| e.to_string())?
                        .into_iter()
                        .filter(|f| kind.as_deref().is_none_or(|k| f["kind"] == k))
                        .collect();
                if items.is_empty() {
                    return Ok(match kind {
                        Some(k) => format!("no {k} feedback"),
                        None => "the agent has asked for nothing".into(),
                    });
                }
                let mut out = String::new();
                for f in &items {
                    let target = f["target"].as_str().unwrap_or("");
                    out.push_str(&format!(
                        "{}  {:<9} {:<12} {}{}{}{}\n",
                        f["id"].as_str().unwrap_or(""),
                        f["status"].as_str().unwrap_or(""),
                        f["kind"].as_str().unwrap_or(""),
                        f["text"].as_str().unwrap_or("").replace('\n', "\n    "),
                        if target.is_empty() {
                            String::new()
                        } else {
                            format!(" [{target}]")
                        },
                        match f["times"].as_i64().unwrap_or(1) {
                            1 => String::new(),
                            n => format!(" ({n}×)"),
                        },
                        if f["origin"] == "chat" {
                            " (from a chat)"
                        } else {
                            ""
                        }
                    ));
                    for item in f["items"].as_array().into_iter().flatten() {
                        out.push_str(&format!(
                            "    · {}{}\n",
                            item["locator"].as_str().unwrap_or(""),
                            item["url"]
                                .as_str()
                                .map(|u| format!(" <{u}>"))
                                .unwrap_or_default()
                        ));
                    }
                }
                Ok(out)
            }
            AgentCommand::Learned {
                project,
                answering,
                collecting,
            } => {
                let proj = resolve_project(&pool, ctx.tenant_id, &project).await?;
                let (tenant, id) = (*ctx.tenant_id.as_uuid(), *proj.as_uuid());
                let max = korestra_api::agent_feedback::MAX_LEARNED_CHARS;
                for text in [&answering, &collecting].into_iter().flatten() {
                    if text.trim().chars().count() > max {
                        return Err(format!("each guide is at most {max} characters"));
                    }
                }
                if answering.is_some() || collecting.is_some() {
                    korestra_api::agent_feedback::learn(
                        &pool,
                        tenant,
                        id,
                        None,
                        answering.as_deref(),
                        collecting.as_deref(),
                    )
                    .await
                    .map_err(|e| e.to_string())?;
                }
                let (a, c, at, run) = korestra_api::agent_feedback::learned(&pool, tenant, id)
                    .await
                    .map_err(|e| e.to_string())?;
                Ok(format!(
                    "how to answer (read by chat):\n{}\n\nwhat to read and keep (read by the agent):\n{}\n{}",
                    if a.is_empty() { "(nothing yet)" } else { &a },
                    if c.is_empty() { "(nothing yet)" } else { &c },
                    match (at, run) {
                        (Some(at), Some(_)) => format!("\nlast changed {at} by the agent"),
                        (Some(at), None) => format!("\nlast changed {at} by the owner"),
                        _ => String::new(),
                    }
                ))
            }
            AgentCommand::NextFile {
                project,
                role,
                file,
                note,
                remove,
            } => {
                let proj = resolve_project(&pool, ctx.tenant_id, &project).await?;
                let (tenant, id) = (*ctx.tenant_id.as_uuid(), *proj.as_uuid());
                if let Some(path) = file {
                    let role = role.ok_or_else(|| {
                        "say --role evidence (the run may quote it) or --role context".to_string()
                    })?;
                    let bytes = std::fs::read(&path).map_err(|e| format!("{}: {e}", path.display()))?;
                    let name = path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("file");
                    let saved = korestra_api::next_files::add_bytes(
                        &pool,
                        tenant,
                        id,
                        *ctx.principal_id.as_uuid(),
                        korestra_api::next_files::Incoming {
                            filename: name,
                            role: &role,
                            note: note.as_deref().unwrap_or(""),
                            bytes: &bytes,
                        },
                    )
                    .await?;
                    return Ok(format!(
                        "waiting for the next run: {} ({}, {})\n",
                        saved["filename"].as_str().unwrap_or(name),
                        saved["role"].as_str().unwrap_or(""),
                        saved["id"].as_str().unwrap_or("")
                    ));
                }
                if let Some(fid) = remove {
                    let gone = sqlx::query(
                        "DELETE FROM agent_next_files
                          WHERE tenant_id = $1 AND project_id = $2 AND id = $3
                            AND removed_at IS NULL",
                    )
                    .bind(tenant)
                    .bind(id)
                    .bind(fid)
                    .execute(&pool)
                    .await
                    .map_err(|e| e.to_string())?;
                    if gone.rows_affected() == 0 {
                        return Err("no such file waiting for a run".into());
                    }
                    return Ok("taken back; the next run will not see it\n".into());
                }
                korestra_api::next_files::summary(&pool, tenant, id)
                    .await
                    .map_err(|e| e.to_string())
            }
            AgentCommand::Instructions {
                project,
                always,
                next,
            } => {
                let proj = resolve_project(&pool, ctx.tenant_id, &project).await?;
                let (tenant, id) = (*ctx.tenant_id.as_uuid(), *proj.as_uuid());
                let max = korestra_api::project_agent::MAX_INSTRUCTION_CHARS;
                for text in [&always, &next].into_iter().flatten() {
                    if text.trim().chars().count() > max {
                        return Err(format!("each instruction is at most {max} characters"));
                    }
                }
                if let Some(a) = &always {
                    sqlx::query(
                        "UPDATE projects SET agent_instructions_always = $3, updated_at = NOW()
                          WHERE tenant_id = $1 AND id = $2",
                    )
                    .bind(tenant)
                    .bind(id)
                    .bind(a.trim())
                    .execute(&pool)
                    .await
                    .map_err(|e| e.to_string())?;
                }
                if let Some(n) = &next {
                    sqlx::query(
                        "UPDATE projects SET agent_instructions_next = $3,
                                agent_instructions_next_at = CASE WHEN $3 = '' THEN NULL ELSE NOW() END,
                                updated_at = NOW()
                          WHERE tenant_id = $1 AND id = $2",
                    )
                    .bind(tenant)
                    .bind(id)
                    .bind(n.trim())
                    .execute(&pool)
                    .await
                    .map_err(|e| e.to_string())?;
                }
                let (a, n): (String, String) = sqlx::query_as(
                    "SELECT agent_instructions_always, agent_instructions_next FROM projects
                      WHERE tenant_id = $1 AND id = $2",
                )
                .bind(tenant)
                .bind(id)
                .fetch_one(&pool)
                .await
                .map_err(|e| e.to_string())?;
                let show = |t: &str| if t.is_empty() { "(none)".to_string() } else { t.to_string() };
                Ok(format!("every run: {}
next run only: {}
", show(&a), show(&n)))
            }
            AgentCommand::Run {
                project,
                steps,
                verify_conflicts,
            } => {
                let proj = resolve_project(&pool, ctx.tenant_id, &project).await?;
                // With what the project set for itself, its model too.
                korestra_api::settings::in_local_project(&pool, *ctx.tenant_id.as_uuid(), *proj.as_uuid(), async {
                let (model, settings) = korestra_api::llm::extraction_model().await?.ok_or(
                    "no model configured: set one on the project's Settings → Model",
                )?;
                let evidence = korestra_storage::EvidenceStore::open(&data_dir.join("evidence"))
                    .map_err(|e| format!("evidence store: {e:?}"))?;
                let live = korestra_api::live::LiveConnectors::fresh(ctx.tenant_id).await;
                let mut opts = if verify_conflicts {
                    korestra_api::project_agent::RunOptions::verify_conflicts()
                } else {
                    korestra_api::project_agent::RunOptions::from_env("manual", false)
                };
                if let Some(n) = steps {
                    opts.max_steps = n.clamp(1, 500);
                }
                opts.notifier = Some(korestra_api::notify::notifier_from_env());
                eprintln!(
                    "running the {project} agent with {} (up to {} model calls; each can take a minute)",
                    settings.describe(),
                    opts.max_steps
                );
                let r = korestra_api::project_agent::run_project_agent(
                    korestra_api::RunCtx {
                        pool: &pool,
                        evidence: &evidence,
                        model: &model,
                        model_name: &settings.model,
                        live: Some(&live),
                        context: ctx,
                        project: *proj.as_uuid(),
                    },
                    opts,
                )
                .await
                .map_err(|e| e.to_string())?;
                let mut out = format!("{}\n", korestra_api::agent_worker::describe_run(&project, &Ok(r.clone())));
                if !r.summary.is_empty() {
                    out.push_str(&format!("summary: {}\n", r.summary));
                }
                if !r.notes.is_empty() {
                    out.push_str(&format!("notes for next run: {}\n", r.notes));
                }
                if let Some(m) = &r.memory {
                    out.push_str(&format!("memory document: {m}\n"));
                }
                out.push_str(&format!("steps: korestra agent runs --project {project}\n"));
                Ok::<String, String>(out)
                })
                .await
            }
            AgentCommand::Runs { project } => {
                let proj = resolve_project(&pool, ctx.tenant_id, &project).await?;
                let (tenant, id) = (*ctx.tenant_id.as_uuid(), *proj.as_uuid());
                let runs = sqlx::query(
                    "SELECT id, trigger, status, model_calls, references_stored, proposals, published,
                            set_aside, compactions, started_at, summary, input_tokens,
                            cache_read_tokens, cache_write_tokens, output_tokens,
                            cost_usd::float8 AS cost_usd
                       FROM agent_runs WHERE tenant_id = $1 AND project_id = $2
                      ORDER BY started_at DESC LIMIT 10",
                )
                .bind(tenant)
                .bind(id)
                .fetch_all(&pool)
                .await
                .map_err(|e| e.to_string())?;
                if runs.is_empty() {
                    return Ok("no agent runs yet — `korestra agent run --project <slug>`\n".into());
                }
                use sqlx::Row;
                let mut out = String::new();
                for r in &runs {
                    let at: chrono::DateTime<chrono::Utc> = r.get("started_at");
                    let usage = korestra_api::model_usage::TokenUsage {
                        calls: r.get::<i32, _>("model_calls") as u64,
                        input: r.get::<i64, _>("input_tokens") as u64,
                        cache_read: r.get::<i64, _>("cache_read_tokens") as u64,
                        cache_write: r.get::<i64, _>("cache_write_tokens") as u64,
                        cache_write_1h: 0,
                        output: r.get::<i64, _>("output_tokens") as u64,
                    };
                    let spent = korestra_api::model_usage::describe(&usage, r.get("cost_usd"));
                    out.push_str(&format!(
                        "{}  {:<8} {:<8} calls {:>3}  kept {:>3}  proposed {:>3}  published {:>3}  set aside {:>3}  compacted {}\n      tokens: {spent}\n",
                        at.format("%Y-%m-%d %H:%M"),
                        r.get::<String, _>("trigger"),
                        r.get::<String, _>("status"),
                        r.get::<i32, _>("model_calls"),
                        r.get::<i32, _>("references_stored"),
                        r.get::<i32, _>("proposals"),
                        r.get::<i32, _>("published"),
                        r.get::<i32, _>("set_aside"),
                        r.get::<i32, _>("compactions"),
                    ));
                }
                let latest: uuid::Uuid = runs[0].get("id");
                let steps = sqlx::query(
                    "SELECT n, kind, tool, detail, outcome FROM agent_steps
                      WHERE tenant_id = $1 AND project_id = $2 AND run_id = $3 ORDER BY n",
                )
                .bind(tenant)
                .bind(id)
                .bind(latest)
                .fetch_all(&pool)
                .await
                .map_err(|e| e.to_string())?;
                out.push_str("\nlatest run, step by step:\n");
                for s in steps {
                    let kind = s.get::<String, _>("kind");
                    // The model's reasoning, or what it wrote instead of a
                    // tool call: shown whole.
                    if kind == "thinking" || kind == "reply" {
                        out.push_str(&format!("{:>3}. {kind}:\n", s.get::<i32, _>("n")));
                        for line in s.get::<String, _>("detail").lines() {
                            out.push_str(&format!("       {line}\n"));
                        }
                        continue;
                    }
                    out.push_str(&format!(
                        "{:>3}. {} {} {} → {}\n",
                        s.get::<i32, _>("n"),
                        kind,
                        s.get::<String, _>("tool"),
                        s.get::<String, _>("detail").chars().take(120).collect::<String>(),
                        s.get::<String, _>("outcome").chars().take(160).collect::<String>()
                    ));
                }
                Ok(out)
            }
        }
    })
}

pub(super) fn memory_cmd(
    data_dir: PathBuf,
    database_url: Option<String>,
    command: MemoryCommand,
) -> Result<String, String> {
    let MemoryCommand::Rebuild { project, yes } = command;
    if !yes {
        return Err(format!(
            "this withdraws {project}'s current memory, closes its open review items, clears its \
             references and runs the agent afresh (history is kept; your rejections stay). Run \
             again with --yes."
        ));
    }
    let rt = tokio::runtime::Runtime::new().map_err(|e| e.to_string())?;
    rt.block_on(async move {
        let pool = cli_pool(database_url).await?;
        let ctx = ensure_identity(&pool, &data_dir).await?;
        let proj = resolve_project(&pool, ctx.tenant_id, &project).await?;
        // With what the project set for itself, its model too.
        let scope =
            korestra_api::settings::local_scope(&pool, *ctx.tenant_id.as_uuid(), *proj.as_uuid())
                .await;
        korestra_api::settings::maybe_scoped(scope, async {
            let (model, settings) = korestra_api::llm::extraction_model().await?.ok_or(
                "no model configured: set one on the project's Settings → Model. Nothing was \
                 withdrawn.",
            )?;
            let evidence = korestra_storage::EvidenceStore::open(&data_dir.join("evidence"))
                .map_err(|e| format!("evidence store: {e:?}"))?;
            let folder = data_dir.join("projects").join(proj.as_uuid().to_string());
            let started = korestra_api::rebuild::begin(&pool, ctx, *proj.as_uuid(), Some(folder))
                .await
                .map_err(|e| format!("not rebuilt: {e}"))?;
            eprintln!(
                "withdrew {} statement(s), closed {} review item(s), cleared {} reference(s); the \
             agent now reads the sources afresh with {} — model calls can take a minute each.",
                started.statements_withdrawn,
                started.proposals_closed,
                started.references_cleared,
                settings.describe()
            );
            let live = korestra_api::live::LiveConnectors::fresh(ctx.tenant_id).await;
            let mut opts = korestra_api::project_agent::RunOptions::from_env("rebuild", false);
            opts.max_steps = opts.max_steps.saturating_mul(2);
            opts.notifier = Some(korestra_api::notify::notifier_from_env());
            let r = korestra_api::rebuild::read_again(
                korestra_api::RunCtx {
                    pool: &pool,
                    evidence: &evidence,
                    model: &model,
                    model_name: &settings.model,
                    live: Some(&live),
                    context: ctx,
                    project: *proj.as_uuid(),
                },
                started,
                opts,
            )
            .await;
            let mut out = format!("memory rebuild {}: {}\n", r.status, r.detail);
            if let Some(m) = &r.memory {
                out.push_str(&format!("memory document: {m}\n"));
            }
            Ok::<String, String>(out)
        })
        .await
    })
}

pub(super) fn references_cmd(
    data_dir: PathBuf,
    database_url: Option<String>,
    command: ReferencesCommand,
) -> Result<String, String> {
    let rt = tokio::runtime::Runtime::new().map_err(|e| e.to_string())?;
    rt.block_on(async move {
        let pool = cli_pool(database_url).await?;
        let ctx = ensure_identity(&pool, &data_dir).await?;
        let tenant = *ctx.tenant_id.as_uuid();
        let evidence = korestra_storage::EvidenceStore::open(&data_dir.join("evidence"))
            .map_err(|e| format!("evidence store: {e:?}"))?;
        match command {
            ReferencesCommand::Index { project } => {
                let proj = resolve_project(&pool, ctx.tenant_id, &project).await?;
                let r = korestra_api::reference_index::index_all(
                    &pool,
                    &evidence,
                    tenant,
                    *proj.as_uuid(),
                )
                .await
                .map_err(|e| e.to_string())?;
                Ok(format!(
                    "indexed {} revision(s): {} entr{} ({} left out as possible credentials)\n",
                    r.revisions,
                    r.entries,
                    if r.entries == 1 { "y" } else { "ies" },
                    r.withheld
                ))
            }
            ReferencesCommand::Search {
                project,
                query,
                limit,
            } => {
                let proj = resolve_project(&pool, ctx.tenant_id, &project).await?;
                korestra_api::reference_index::index_all(&pool, &evidence, tenant, *proj.as_uuid())
                    .await
                    .map_err(|e| e.to_string())?;
                let hits = korestra_api::reference_index::search(
                    &pool,
                    None,
                    tenant,
                    *proj.as_uuid(),
                    &query,
                    limit.clamp(1, 50),
                )
                .await
                .map_err(|e| e.to_string())?;
                if hits.is_empty() {
                    return Ok("no references match\n".into());
                }
                let mut out = String::new();
                for h in hits {
                    out.push_str(&format!(
                        "── {} {} ({})\n{}\n\n",
                        h.provider, h.source_name, h.entry_kind, h.body
                    ));
                }
                Ok(out)
            }
        }
    })
}

/// A schedule request in this machine's local time.
pub(super) fn local_schedule_request(
    daily: Option<&str>,
    every: Option<i32>,
) -> korestra_api::schedule::ScheduleRequest {
    let offset = chrono::Local::now().offset().local_minus_utc() / 60;
    match daily {
        Some(at) => korestra_api::schedule::ScheduleRequest {
            mode: "daily".into(),
            every_minutes: None,
            at: Some(at.to_string()),
            utc_offset_minutes: Some(offset),
            timezone: korestra_domain::environment::var("TZ")
                .ok()
                .filter(|t| !t.trim().is_empty())
                .or_else(|| Some(korestra_api::schedule::offset_label(offset))),
        },
        None => korestra_api::schedule::ScheduleRequest {
            mode: "interval".into(),
            every_minutes: every,
            at: None,
            utc_offset_minutes: None,
            timezone: None,
        },
    }
}

/// A schedule in words, in this machine's local time.
pub(super) fn describe_schedule(v: &serde_json::Value) -> String {
    let next = v["next_run_at"]
        .as_str()
        .and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok())
        .map(|t| {
            t.with_timezone(&chrono::Local)
                .format("%Y-%m-%d %H:%M")
                .to_string()
        })
        .unwrap_or_else(|| "no source yet".into());
    if v["mode"] == "daily" {
        let utc = v["at_minute_utc"].as_i64().unwrap_or(0) as i32;
        let offset = chrono::Local::now().offset().local_minus_utc() / 60;
        let local = (utc + offset).rem_euclid(1440);
        format!(
            "collects once a day at {:02}:{:02} local time (set in {}; a run missed while \
             the machine was off happens as soon as it is on)\nnext collection: {next}\n",
            local / 60,
            local % 60,
            v["timezone"].as_str().unwrap_or("UTC")
        )
    } else {
        format!(
            "collects every {} minutes\nnext collection: {next}\n",
            v["every_minutes"]
        )
    }
}

/// "$0.30 in / $1.20 out / $0.006 cache read / — cache write" per million.
pub(super) fn prices_text(p: &korestra_api::model_usage::ModelPrices) -> String {
    let d = |v: Option<f64>| match v {
        Some(v) if v > 0.0 && v < 0.01 => format!("${v:.4}"),
        Some(v) => format!("${v:.2}"),
        None => "—".into(),
    };
    let hour = p
        .cache_write_1h
        .map(|v| format!(" / {} one-hour cache write", d(Some(v))))
        .unwrap_or_default();
    format!(
        "{} in / {} out / {} cache read / {} cache write{hour}",
        d(p.input),
        d(p.output),
        d(p.cache_read),
        d(p.cache_write)
    )
}

pub(super) fn web_fetch_cmd(
    url: &str,
    query: Option<&str>,
    offset: usize,
) -> Result<String, String> {
    use korestra_api::web_fetch::{find, window, WebFetcher, CALL_CHARS};
    // What `korestra serve --mode local` would allow.
    let fetcher = WebFetcher::from_env(false)
        .ok_or("web_fetch is off (KORESTRA_WEB_FETCH=off); nothing was fetched")?;
    let rt = tokio::runtime::Runtime::new().map_err(|e| e.to_string())?;
    let mut page = rt.block_on(fetcher.fetch(url))?;
    // A file: its text, or what a model would be shown.
    if let Some(m) = korestra_api::web_fetch::read_file(&mut page)? {
        return Ok(format!(
            "url: {}\ncontent type: {}\nname: {}\n\nno text: a {} ({} bytes) a model that takes it \
             is shown{}\n",
            page.url,
            m.media_type,
            m.name,
            m.kind.as_str(),
            m.bytes.len(),
            m.note.map(|n| format!(" ({n})")).unwrap_or_default()
        ));
    }
    let (text, withheld) =
        korestra_api::web_fetch::without_secrets(&page.text).ok_or_else(|| {
            format!(
                "{} was withheld: it looks like it holds a credential",
                page.url
            )
        })?;
    let mut out = format!(
        "url: {}\ncontent type: {}\ntitle: {}\ncharacters: {}{}{}\n",
        page.url,
        page.content_type,
        page.title,
        text.chars().count(),
        if page.truncated {
            " (only the first 5 MiB were read)"
        } else {
            ""
        },
        if withheld > 0 {
            format!("\ncredential lines withheld: {withheld}")
        } else {
            String::new()
        }
    );
    match query.filter(|q| !q.trim().is_empty()) {
        Some(q) => {
            let (parts, matched) = find(&text, q, CALL_CHARS);
            out.push_str(&format!("parts with {q:?}: {matched}\n"));
            for (at, part) in parts {
                out.push_str(&format!("\n--- at offset {at}\n{part}\n"));
            }
        }
        None => {
            let (part, more) = window(&text, offset, CALL_CHARS);
            out.push_str(&format!("\n{part}\n"));
            if let Some(n) = more {
                out.push_str(&format!("\n… more: --offset {n}\n"));
            }
            if offset == 0 && !page.links.is_empty() {
                out.push_str("\nlinks:\n");
                for (t, u) in &page.links {
                    out.push_str(&format!("- {t}: {u}\n"));
                }
            }
        }
    }
    Ok(out)
}

/// `korestra project settings`: change what the project sets for itself, then
/// say what it sets (never a secret's value).
pub(super) async fn project_settings_cmd(
    pool: &sqlx::PgPool,
    tenant: uuid::Uuid,
    project: uuid::Uuid,
    set: &[String],
    unset: &[String],
    secret_stdin: &[String],
) -> Result<String, String> {
    use korestra_api::settings::{def, Scope};
    let setting = |name: &str| {
        def(name)
            .filter(|d| d.scope == Scope::Project)
            .ok_or_else(|| format!("{name} is not a project's setting (docs/configuration.md)"))
    };
    let mut changes = serde_json::Map::new();
    for pair in set {
        let (name, value) = pair
            .split_once('=')
            .ok_or_else(|| format!("--set takes NAME=VALUE, got {pair:?}"))?;
        let name = name.trim();
        if setting(name)?.secret {
            return Err(format!(
                "{name} is a secret: give it on standard input (--secret-stdin {name}), never \
                 in a flag"
            ));
        }
        changes.insert(name.to_string(), serde_json::Value::from(value));
    }
    for name in unset {
        setting(name.trim())?;
        changes.insert(name.trim().to_string(), serde_json::Value::Null);
    }
    for name in secret_stdin {
        let name = name.trim();
        if !setting(name)?.secret {
            return Err(format!("{name} is not a secret: --set {name}=VALUE"));
        }
        let mut line = String::new();
        std::io::stdin()
            .read_line(&mut line)
            .map_err(|e| format!("reading {name} from stdin: {e}"))?;
        let value = line.trim_end_matches(['\r', '\n']);
        if value.is_empty() {
            return Err(format!("no line on standard input for {name}"));
        }
        changes.insert(name.to_string(), serde_json::Value::from(value));
    }
    let mut out = String::new();
    if !changes.is_empty() {
        let changed =
            korestra_api::settings::save_local_project(pool, tenant, project, &changes, None)
                .await?;
        out.push_str(&format!("changed: {}\n", changed.join(", ")));
    }
    let values = korestra_api::settings::load_project(pool, tenant, project).await?;
    let mut names: Vec<&String> = values.keys().collect();
    names.sort();
    if names.is_empty() {
        out.push_str("nothing set: every setting has its default\n");
    }
    for name in names {
        let shown = match def(name) {
            Some(d) if d.secret => "(set)".to_string(),
            _ => values[name].clone(),
        };
        out.push_str(&format!("{name} = {shown}\n"));
    }
    Ok(out)
}

pub(super) fn models_cmd(
    data_dir: PathBuf,
    database_url: Option<String>,
    project: Option<String>,
) -> Result<String, String> {
    let rt = tokio::runtime::Runtime::new().map_err(|e| e.to_string())?;
    rt.block_on(async move {
        // The model is a project's: its own settings answer.
        korestra_api::price_book::use_data_dir(&data_dir);
        let pool = cli_pool(database_url).await?;
        let ctx = ensure_identity(&pool, &data_dir).await?;
        let id = match &project {
            Some(p) => *resolve_project(&pool, ctx.tenant_id, p).await?.as_uuid(),
            None => sqlx::query_scalar::<_, uuid::Uuid>(
                "SELECT id FROM projects WHERE tenant_id = $1 AND NOT archived
                  ORDER BY created_at LIMIT 1",
            )
            .bind(ctx.tenant_id.as_uuid())
            .fetch_optional(&pool)
            .await
            .map_err(|e| e.to_string())?
            .ok_or("no project yet: set one up in the app, then choose its model on Settings")?,
        };
        let scope = korestra_api::settings::local_scope(&pool, *ctx.tenant_id.as_uuid(), id).await;
        korestra_api::settings::maybe_scoped(scope, models_text()).await
    })
}

pub(super) async fn models_text() -> Result<String, String> {
    {
        let mut out = String::new();
        for (label, role) in [
            (
                "extraction (worker, Review, korestra distill)",
                korestra_api::llm::Role::Extraction,
            ),
            ("chat (default)", korestra_api::llm::Role::Chat),
        ] {
            match korestra_api::llm::LlmSettings::from_env(role) {
                Ok(Some(s)) => {
                    let (tokens, source) = s.context_window().await;
                    out.push_str(&format!(
                        "{label}: {} — context {tokens} tokens ({source})\n",
                        s.describe()
                    ));
                    let (p, from) = s.prices().await;
                    out.push_str(&format!(
                        "  price per million tokens: {} ({from})\n",
                        prices_text(&p)
                    ));
                    out.push_str(&format!("  web search: {}\n", s.web_search_note()));
                }
                Ok(None) => out.push_str(&format!("{label}: not configured\n")),
                Err(e) => out.push_str(&format!("{label}: invalid settings — {e}\n")),
            }
        }
        out.push_str(&match korestra_api::price_book::store().status() {
            Some(s) => format!(
                "price list (LiteLLM): {} models, {} ({})\n",
                s.models,
                match &s.origin {
                    korestra_api::price_book::Origin::Downloaded(from) =>
                        format!("downloaded from {from}"),
                    korestra_api::price_book::Origin::Saved => "the saved copy".to_string(),
                },
                s.at.format("%Y-%m-%d %H:%M UTC")
            ),
            None => "price list (LiteLLM): not loaded (KORESTRA_PRICE_LIST=off, or no network and \
                     no saved copy)\n"
                .to_string(),
        });
        let offered = korestra_api::llm::chat_models().await;
        if let Some(note) = &offered.note {
            out.push_str(&format!("\nnote: {note}\n"));
        }
        if !offered.models.is_empty() {
            out.push_str(&format!(
                "\nmodels the chat screen offers ({}):\n",
                offered.provider.unwrap_or("?")
            ));
            for m in &offered.models {
                out.push_str(&format!(
                    "  {:<48} {:<34} {:>9}  {:<22} {}\n",
                    m.id,
                    m.label.clone().unwrap_or_default(),
                    m.context_tokens
                        .map(|t| t.to_string())
                        .unwrap_or_else(|| "?".into()),
                    m.efforts.join("/"),
                    if m.prices.is_empty() {
                        String::new()
                    } else {
                        prices_text(&m.prices)
                    }
                ));
            }
        }
        Ok(out)
    }
}

pub(super) fn usage_cmd(
    data_dir: PathBuf,
    database_url: Option<String>,
    project: Option<String>,
    period: korestra_api::model_usage::Period,
) -> Result<String, String> {
    let rt = tokio::runtime::Runtime::new().map_err(|e| e.to_string())?;
    rt.block_on(async move {
        let pool = cli_pool(database_url).await?;
        let ctx = ensure_identity(&pool, &data_dir).await?;
        let only = match &project {
            Some(p) => Some(*resolve_project(&pool, ctx.tenant_id, p).await?.as_uuid()),
            None => None,
        };
        let projects: std::collections::BTreeMap<uuid::Uuid, String> = sqlx::query_as(
            "SELECT id, name FROM projects WHERE tenant_id = $1 AND ($2::uuid IS NULL OR id = $2)",
        )
        .bind(ctx.tenant_id.as_uuid())
        .bind(only)
        .fetch_all(&pool)
        .await
        .map_err(|e| e.to_string())?
        .into_iter()
        .collect();
        let r = korestra_api::model_usage::report(
            &pool,
            *ctx.tenant_id.as_uuid(),
            *ctx.principal_id.as_uuid(),
            &projects,
            only,
            &period,
            korestra_api::model_usage::Paging::first(50),
        )
        .await
        .map_err(|e| e.to_string())?;
        Ok(usage_text(&r))
    })
}

/// The usage report as text: totals by kind, each day, then each run, chat
/// and rewrite.
pub(super) fn usage_text(r: &serde_json::Value) -> String {
    let n = |v: &serde_json::Value, k: &str| v[k].as_i64().unwrap_or(0);
    let cost = |v: &serde_json::Value| match v["cost_usd"].as_f64() {
        Some(c) if c > 0.0 && c < 0.1 => format!("${c:.4}"),
        Some(c) => format!("${c:.2}"),
        None => "unknown".into(),
    };
    let line = |v: &serde_json::Value| {
        format!(
            "calls {:>4}  in {:>10}  cache read {:>10}  cache write {:>9}  out {:>9}  {:>10}",
            n(v, "model_calls"),
            n(v, "input_tokens"),
            n(v, "cache_read_tokens"),
            n(v, "cache_write_tokens"),
            n(v, "output_tokens"),
            cost(v)
        )
    };
    let zone = r["range"]["time_zone"].as_str().unwrap_or("UTC");
    let at = |k: &str| {
        r["range"][k]
            .as_str()
            .and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok())
            .map(|t| t.format("%Y-%m-%d %H:%M UTC").to_string())
    };
    let period = match (at("from"), at("to")) {
        (None, None) => "all time".to_string(),
        (Some(from), None) => format!("since {from}"),
        (None, Some(to)) => format!("until {to}"),
        (Some(from), Some(to)) => format!("{from} to {to}"),
    };
    let mut out = format!("model usage — {period}, days in {zone}\n\n");
    for (k, label) in [
        ("agent_runs", "agent runs"),
        ("chats", "your chats"),
        ("memory_rewrites", "memory rewrites"),
    ] {
        let t = &r["by_kind"][k];
        out.push_str(&format!(
            "{label:<16} {:>4}  {}
",
            n(t, "count"),
            line(t)
        ));
    }
    let t = &r["totals"];
    out.push_str(&format!(
        "{:<16} {:>4}  {}
",
        "total",
        n(t, "count"),
        line(t)
    ));
    if n(t, "unpriced") > 0 {
        out.push_str(&format!(
            "  {} of them used a model with no known price (not in the total): set              LLM_PRICE_INPUT_PER_MTOK / _OUTPUT_ / _CACHE_READ_ / _CACHE_WRITE_ (and LLM_CHAT_PRICE_*)
",
            n(t, "unpriced")
        ));
    }
    let by_day = r["by_day"].as_array().cloned().unwrap_or_default();
    if !by_day.is_empty() {
        out.push_str(&format!("\nper day ({zone}):\n"));
        for d in &by_day {
            out.push_str(&format!(
                "  {}  runs {:>4}  replies {:>4}  rewrites {:>3}  {}\n",
                d["day"].as_str().unwrap_or(""),
                n(d, "agent_runs"),
                n(d, "chat_replies"),
                n(d, "memory_rewrites"),
                line(d)
            ));
        }
    }
    let when = |v: &serde_json::Value, k: &str| {
        v[k].as_str()
            .and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok())
            .map(|t| t.format("%Y-%m-%d %H:%M").to_string())
            .unwrap_or_default()
    };
    let runs = r["agent_runs"].as_array().cloned().unwrap_or_default();
    if !runs.is_empty() {
        out.push_str(
            "
agent runs:
",
        );
        for v in runs.iter().take(50) {
            out.push_str(&format!(
                "  {}  {:<20} {:<8} {:<8} {:<30} {}
",
                when(v, "started_at"),
                v["project"].as_str().unwrap_or(""),
                v["trigger"].as_str().unwrap_or(""),
                v["status"].as_str().unwrap_or(""),
                v["model"].as_str().unwrap_or(""),
                line(v)
            ));
        }
    }
    let chats = r["chats"].as_array().cloned().unwrap_or_default();
    if !chats.is_empty() {
        out.push_str(
            "
your chats:
",
        );
        for v in chats.iter().take(50) {
            out.push_str(&format!(
                "  {}  {:<20} {:<40} {}
",
                when(v, "last_at"),
                v["project"].as_str().unwrap_or(""),
                v["title"]
                    .as_str()
                    .unwrap_or("")
                    .chars()
                    .take(40)
                    .collect::<String>(),
                line(v)
            ));
        }
    }
    let rewrites = r["memory_rewrites"].as_array().cloned().unwrap_or_default();
    if !rewrites.is_empty() {
        out.push_str(
            "
memory rewrites (after Submit or publication):
",
        );
        for v in rewrites.iter().take(50) {
            out.push_str(&format!(
                "  {}  {:<20} {:<30} {}
",
                when(v, "created_at"),
                v["project"].as_str().unwrap_or(""),
                v["model"].as_str().unwrap_or(""),
                line(v)
            ));
        }
    }
    out.push_str(&format!(
        "
{}
",
        korestra_api::model_usage::COST_NOTE
    ));
    out
}

pub(super) fn brief_cmd(
    data_dir: PathBuf,
    database_url: Option<String>,
    project: String,
    hours: Option<i64>,
    mark_read: bool,
) -> Result<String, String> {
    let rt = tokio::runtime::Runtime::new().map_err(|e| e.to_string())?;
    rt.block_on(async move {
        let pool = cli_pool(database_url).await?;
        let ctx = ensure_identity(&pool, &data_dir).await?;
        let proj = resolve_project(&pool, ctx.tenant_id, &project).await?;
        let b = korestra_api::brief::build(&pool, ctx, proj, None, hours)
            .await
            .map_err(|e| e.to_string())?;
        let mut out = match b.since_kind.as_str() {
            "last_brief" => format!("since your last brief ({})\n", b.since.to_rfc3339()),
            "24h" => format!("in the last 24 hours (since {})\n", b.since.to_rfc3339()),
            _ => format!("since {}\n", b.since.to_rfc3339()),
        };
        let quiet = b.sources.is_empty()
            && b.added.is_empty()
            && b.withdrawn.is_empty()
            && b.conflicts.is_empty()
            && b.watched_not_read.is_empty()
            && b.errors.is_empty();
        if quiet {
            out.push_str("nothing changed\n");
        }
        if !b.added.is_empty() {
            out.push_str(&format!("added to memory ({}):\n", b.added_total));
            for s in &b.added {
                out.push_str(&format!("  + {}\n", s.statement));
            }
        }
        if !b.withdrawn.is_empty() {
            out.push_str(&format!("taken out of memory ({}):\n", b.withdrawn.len()));
            for s in &b.withdrawn {
                out.push_str(&format!(
                    "  - {} [{}]\n",
                    s.statement,
                    s.how.as_deref().unwrap_or("withdrawn")
                ));
            }
        }
        if !b.conflicts.is_empty() {
            out.push_str(&format!(
                "conflicts waiting for you ({}) — answer them in the Inbox:\n",
                b.conflicts.len()
            ));
            for c in &b.conflicts {
                out.push_str(&format!("  ? {}\n", c["title"].as_str().unwrap_or("")));
            }
        }
        if !b.sources.is_empty() {
            out.push_str("sources that changed:\n");
            for s in &b.sources {
                out.push_str(&format!("  {} — {} new\n", s.name, s.new_items));
            }
        }
        if !b.watched_not_read.is_empty() {
            out.push_str("watched places not read:\n");
            for w in &b.watched_not_read {
                out.push_str(&format!(
                    "  {} ({})\n",
                    w["label"].as_str().unwrap_or(""),
                    w["state"].as_str().unwrap_or("").replace('_', " ")
                ));
            }
        }
        if !b.errors.is_empty() {
            out.push_str("what went wrong:\n");
            for e in &b.errors {
                out.push_str(&format!(
                    "  {} — {}\n    what to do: {}\n",
                    e.what, e.explained.what, e.explained.fix
                ));
            }
        }
        if mark_read {
            korestra_api::brief::mark_seen(&pool, ctx, proj, b.generated_at)
                .await
                .map_err(|e| e.to_string())?;
            out.push_str("marked read: the next brief starts here\n");
        }
        Ok(out.trim_end().to_string())
    })
}

pub(super) fn notifications_cmd(
    data_dir: PathBuf,
    database_url: Option<String>,
    project: String,
    mark_read: bool,
) -> Result<String, String> {
    let rt = tokio::runtime::Runtime::new().map_err(|e| e.to_string())?;
    rt.block_on(async move {
        let pool = cli_pool(database_url).await?;
        let ctx = ensure_identity(&pool, &data_dir).await?;
        let proj = resolve_project(&pool, ctx.tenant_id, &project).await?;
        let (unread, items) =
            korestra_api::notify::recent(&pool, *ctx.tenant_id.as_uuid(), *proj.as_uuid(), 20)
                .await
                .map_err(|e| e.to_string())?;
        let mut out = format!("{unread} unread\n");
        if items.is_empty() {
            out.push_str(
                "no notifications yet — they are recorded when a pass leaves work to review\n",
            );
        }
        for n in &items {
            out.push_str(&format!(
                "{} {} {}\n    {}\n    delivery: {}\n",
                n["created_at"].as_str().unwrap_or(""),
                if n["read_at"].is_null() {
                    "[unread]"
                } else {
                    "[read]  "
                },
                n["title"].as_str().unwrap_or(""),
                n["body"].as_str().unwrap_or(""),
                n["channels"]
                    .as_object()
                    .map(korestra_api::notify::describe_channels)
                    .unwrap_or_default()
            ));
        }
        if mark_read {
            let marked = sqlx::query(
                "UPDATE notifications SET read_at = NOW()
                  WHERE tenant_id = $1 AND project_id = $2 AND read_at IS NULL",
            )
            .bind(ctx.tenant_id.as_uuid())
            .bind(proj.as_uuid())
            .execute(&pool)
            .await
            .map_err(|e| e.to_string())?
            .rows_affected();
            out.push_str(&format!("marked {marked} as read\n"));
        }
        Ok(out)
    })
}
