// SPDX-License-Identifier: Apache-2.0
//! The worker runs the project agent, nothing else: there is no separate
//! fetcher per source on an interval; the agent reads what it needs.
//!
//! Each tick, every active project whose schedule is due
//!  gets one agent run, one project at a time. Local
//! mode only: in shared mode a person starts a run (Run agent now), so no one
//! person's sources are read for everyone without someone deciding to.

use std::sync::Arc;

use chrono::{DateTime, Duration, Utc};
use korestra_domain::RequestContext;
use sqlx::{PgPool, Row};
use uuid::Uuid;

use crate::project_agent::{run_project_agent, AgentRunReport, RunOptions};

/// What the worker needs to run agents.
#[derive(Clone)]
pub struct AgentWorker {
    pub context: RequestContext,
    pub notifier: Arc<dyn crate::notify::Notifier>,
}

/// Scheduled agent runs are on unless `KORESTRA_AGENT_SCHEDULE` (or the older
/// `KORESTRA_AUTO_DISTILL`) says off.
pub fn scheduled_runs_enabled() -> bool {
    let off = |key: &str| {
        matches!(
            crate::settings::var(key)
                .unwrap_or_default()
                .trim()
                .to_ascii_lowercase()
                .as_str(),
            "0" | "off" | "false" | "no"
        )
    };
    !off("KORESTRA_AGENT_SCHEDULE") && !off("KORESTRA_AUTO_DISTILL")
}

impl AgentWorker {
    /// `None` in shared mode and when scheduled runs are off.
    pub fn from_env(context: RequestContext, shared: bool) -> Option<Self> {
        if shared || !scheduled_runs_enabled() {
            return None;
        }
        Some(Self {
            context,
            notifier: crate::notify::notifier_from_env(),
        })
    }

    /// The startup line saying what the worker does.
    pub fn describe(enabled: bool) -> String {
        if !enabled {
            return format!(
                "agent: runs only when started (Run agent now, `{} agent run`) — scheduled runs \
                 are off (KORESTRA_AGENT_SCHEDULE=off, or shared mode)",
                crate::program()
            );
        }
        match crate::llm::LlmSettings::from_env(crate::llm::Role::Extraction) {
            Ok(Some(settings)) => format!(
                "agent: at each project's scheduled time, {} reads the project's sources with \
                 tools and decides what to keep and what becomes memory (up to {} model calls a \
                 run; KORESTRA_AGENT_SCHEDULE=off stops scheduled runs)",
                settings.describe(),
                crate::project_agent::max_steps_from_env()
            ),
            Ok(None) => "agent: no model configured (LLM_MODEL and a provider) — nothing runs \
                         until one is"
                .into(),
            Err(e) => format!("agent: the model settings are invalid ({e}) — nothing runs"),
        }
    }
}

/// Whether a project's agent is due, given its schedule and when it last ran.
pub fn is_due(
    mode: &str,
    every_minutes: i32,
    at_minute_utc: i32,
    last: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> bool {
    match (mode, last) {
        ("off", _) => false,
        (_, None) => true,
        ("daily", last) => crate::schedule::due_since(at_minute_utc, last, now),
        (_, Some(last)) => now - last >= Duration::minutes(every_minutes.max(1) as i64),
    }
}

/// Active projects whose agent is due now.
pub async fn due_projects(
    pool: &PgPool,
    tenant: Uuid,
    now: DateTime<Utc>,
) -> Result<Vec<(Uuid, String)>, sqlx::Error> {
    let rows = sqlx::query(
        r#"
        SELECT p.id, p.slug, p.collect_mode, p.collect_every_minutes, p.collect_at_minute_utc,
               -- A run of the earlier frequent-questions job (`faq`) was
               -- not the agent's: it does not put the agent off.
               (SELECT max(r.started_at) FROM agent_runs r
                 WHERE r.tenant_id = p.tenant_id AND r.project_id = p.id
                   AND r.trigger <> 'faq') AS last
          FROM projects p
          LEFT JOIN project_lifecycle l ON l.tenant_id = p.tenant_id AND l.project_id = p.id
          LEFT JOIN project_rag_state rag ON rag.tenant_id = p.tenant_id AND rag.project_id = p.id
         WHERE p.tenant_id = $1 AND NOT p.archived AND COALESCE(l.state, 'active') = 'active'
           AND COALESCE(rag.status, 'idle') NOT IN ('converting_to_rag', 'converting_to_raw')
         ORDER BY p.created_at
        "#,
    )
    .bind(tenant)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .filter(|r| {
            is_due(
                r.get::<String, _>("collect_mode").as_str(),
                r.get("collect_every_minutes"),
                r.get("collect_at_minute_utc"),
                r.get("last"),
                now,
            )
        })
        .map(|r| (r.get("id"), r.get("slug")))
        .collect())
}

/// Runs in a row the worker continues a backlog (`KORESTRA_AGENT_CONTINUE_RUNS`,
/// default 10; 0 turns continuation off).
pub fn continue_limit() -> usize {
    crate::settings::var("KORESTRA_AGENT_CONTINUE_RUNS")
        .and_then(|v| v.trim().parse::<usize>().ok())
        .unwrap_or(10)
        .min(100)
}

/// Active projects whose last run ended with more to read after making
/// headway (it kept, proposed or set aside something), and that have been
/// continued fewer than `limit` times in a row.
pub async fn continuing_projects(
    pool: &PgPool,
    tenant: Uuid,
    limit: usize,
) -> Result<Vec<(Uuid, String)>, sqlx::Error> {
    if limit == 0 {
        return Ok(vec![]);
    }
    let candidates: Vec<(Uuid, String)> = sqlx::query_as(
        r#"
        SELECT p.id, p.slug
          FROM projects p
          LEFT JOIN project_lifecycle l ON l.tenant_id = p.tenant_id AND l.project_id = p.id
          LEFT JOIN project_rag_state rag ON rag.tenant_id = p.tenant_id AND rag.project_id = p.id
         WHERE p.tenant_id = $1 AND NOT p.archived AND COALESCE(l.state, 'active') = 'active'
           AND COALESCE(rag.status, 'idle') NOT IN ('converting_to_rag', 'converting_to_raw')
           AND p.collect_mode <> 'off'
           AND EXISTS (
               SELECT 1 FROM (SELECT backlog, status, trigger, references_stored, proposals,
                                     set_aside
                                FROM agent_runs r
                               WHERE r.tenant_id = p.tenant_id AND r.project_id = p.id
                               ORDER BY r.started_at DESC LIMIT 1) last
                WHERE last.backlog AND last.status IN ('done', 'stopped')
                  AND last.trigger IN ('schedule', 'manual', 'rebuild', 'continue')
                  -- A run that kept, proposed and set aside nothing made no
                  -- headway: running it again at once reads the same nothing
                  -- (an empty project ran four times in two minutes).
                  AND last.references_stored + last.proposals + last.set_aside > 0)
         ORDER BY p.created_at
        "#,
    )
    .bind(tenant)
    .fetch_all(pool)
    .await?;
    let mut out = Vec::new();
    for (project, slug) in candidates {
        let triggers: Vec<String> = sqlx::query_scalar(
            "SELECT trigger FROM agent_runs WHERE tenant_id = $1 AND project_id = $2
              ORDER BY started_at DESC LIMIT $3",
        )
        .bind(tenant)
        .bind(project)
        .bind(limit as i64 + 1)
        .fetch_all(pool)
        .await?;
        let in_a_row = triggers.iter().take_while(|t| *t == "continue").count();
        if in_a_row < limit {
            out.push((project, slug));
        }
    }
    Ok(out)
}

/// One pass: run the agent for every due project, one after another.
pub async fn run_due(
    pool: &PgPool,
    evidence: &korestra_storage::EvidenceStore,
    worker: &AgentWorker,
) -> Vec<(String, Result<AgentRunReport, String>)> {
    let tenant = *worker.context.tenant_id.as_uuid();
    let due = match due_projects(pool, tenant, Utc::now()).await {
        Ok(d) => d,
        Err(e) => return vec![("(all)".into(), Err(format!("cannot list projects: {e}")))],
    };
    // A backlog is continued at once, unless its schedule is due anyway.
    let due: Vec<(Uuid, String, &'static str)> = {
        let mut all: Vec<(Uuid, String, &'static str)> = due
            .into_iter()
            .map(|(p, slug)| (p, slug, "schedule"))
            .collect();
        for (p, slug) in continuing_projects(pool, tenant, continue_limit())
            .await
            .unwrap_or_default()
        {
            if !all.iter().any(|(q, _, _)| *q == p) {
                all.push((p, slug, "continue"));
            }
        }
        all
    };
    if due.is_empty() {
        return vec![];
    }
    let live = crate::live::LiveConnectors::fresh(worker.context.tenant_id).await;
    let mut out = Vec::new();
    for (project, slug, trigger) in due {
        // Each run with what its project set for itself — its
        // own model too.
        let result = crate::settings::in_local_project(pool, tenant, project, async {
            if let Some(reason) = crate::rag::conversion_lock_reason(pool, tenant, project).await {
                return Some(Err(reason));
            }
            if let Err(e) = crate::intent::maybe_check(pool, tenant, project).await {
                eprintln!("intent check: {e}");
            }
            if !scheduled_runs_enabled() {
                return None;
            }
            let mut opts = RunOptions::from_env(trigger, false);
            opts.notifier = Some(worker.notifier.clone());
            // A connection per run: a token budget (`LLM_TOKEN_BUDGET`) is
            // per run, not shared by every project of the pass.
            let model = match crate::llm::extraction_model().await {
                Ok(Some(m)) => m,
                Ok(None) => return Some(Err("no model configured".to_string())),
                Err(e) => return Some(Err(format!("model settings invalid: {e}"))),
            };
            Some(
                run_project_agent(
                    crate::RunCtx {
                        pool,
                        evidence,
                        model: &model.0,
                        model_name: &model.1.model,
                        live: Some(&live),
                        context: worker.context,
                        project,
                    },
                    opts,
                )
                .await
                .map_err(|e| e.to_string()),
            )
        })
        .await;
        if let Some(result) = result {
            out.push((slug, result));
        }
    }
    out
}

/// One line per run, for the log.
pub fn describe_run(slug: &str, r: &Result<AgentRunReport, String>) -> String {
    match r {
        Ok(r) => format!(
            "agent [{slug}]: {} — {} model call(s) ({}), {} reference(s) kept, {} proposal(s) ({} \
             conflict(s)), {} published, {} set aside, {} ignored{}{}",
            r.status,
            r.model_calls,
            crate::model_usage::describe(&r.usage.usage, r.usage.cost_usd),
            r.references_stored,
            r.proposals,
            r.conflicts,
            r.published,
            r.set_aside,
            r.ignored,
            if r.settled > 0 {
                format!(", {} open conflict(s) settled by a newer source", r.settled)
            } else {
                String::new()
            },
            r.error
                .as_deref()
                .map(|e| format!(" — {e}"))
                .unwrap_or_default()
        ),
        Err(e) => format!("agent [{slug}]: not run — {e}"),
    }
}

/// Tick every `KORESTRA_WORKER_INTERVAL_SECS` (30): start a pass when the last one
/// has finished. A slow model never stacks passes.
pub fn spawn_agent_loop(
    pool: PgPool,
    evidence: Arc<korestra_storage::EvidenceStore>,
    worker: AgentWorker,
) -> tokio::task::JoinHandle<()> {
    crate::settings::spawn(async move {
        let interval_secs: u64 = korestra_domain::environment::var("KORESTRA_WORKER_INTERVAL_SECS")
            .ok()
            .and_then(|v| v.parse().ok())
            .filter(|v| *v > 0)
            .unwrap_or(30);
        let mut pass: Option<tokio::task::JoinHandle<()>> = None;
        loop {
            if pass.as_ref().is_none_or(|t| t.is_finished()) {
                let (pool, evidence, worker) = (pool.clone(), evidence.clone(), worker.clone());
                pass = Some(crate::settings::spawn(async move {
                    for (slug, r) in run_due(&pool, &evidence, &worker).await {
                        eprintln!("{}", describe_run(&slug, &r));
                    }
                }));
            }
            tokio::time::sleep(std::time::Duration::from_secs(interval_secs)).await;
        }
    })
}

// ---------------------------------------------------------------------------
// Shared mode: every organization, each project with its own settings
// ---------------------------------------------------------------------------

/// The principal scheduled runs act as in an organization: one row per
/// organization, created on first use. Runs a person starts act as them.
pub async fn ensure_agent_principal(pool: &PgPool, org: Uuid) -> Result<Uuid, sqlx::Error> {
    sqlx::query(concat!(
        "INSERT INTO principals (tenant_id, id, identity_ref, role, status, display_name,
                                 created_at, updated_at)
         VALUES ($1, $2, 'agent:korestra', 'member', 'active', '",
        korestra_domain::product!(),
        " agent', NOW(), NOW())
         ON CONFLICT (tenant_id, identity_ref) DO NOTHING"
    ))
    .bind(org)
    .bind(Uuid::new_v4())
    .execute(pool)
    .await?;
    sqlx::query_scalar(
        "SELECT id FROM principals WHERE tenant_id = $1 AND identity_ref = 'agent:korestra'",
    )
    .bind(org)
    .fetch_one(pool)
    .await
}

/// One project the worker looked at in one pass.
#[derive(Debug, Clone)]
pub struct Planned {
    pub org: Uuid,
    pub project: Uuid,
    pub slug: String,
    /// `schedule` | `continue`
    pub trigger: &'static str,
    /// Why it does not run, when it does not.
    pub skipped: Option<String>,
}

/// What a pass over the platform would run: each organization's due
/// projects, each judged with ITS settings (schedule switch, model).
pub async fn plan_platform(platform: &crate::platform::Platform) -> Vec<Planned> {
    let mut out = Vec::new();
    let orgs = match platform.tenants().list(platform).await {
        Ok(o) => o,
        Err(e) => {
            eprintln!("worker: cannot list organizations: {e}");
            return out;
        }
    };
    let now = Utc::now();
    for org in orgs {
        let pool = match platform.pool(org).await {
            Ok(p) => p,
            Err(e) => {
                eprintln!("worker: organization {org}: {e}");
                continue;
            }
        };
        let due: Vec<(Uuid, String)> = due_projects(&pool, org, now).await.unwrap_or_default();
        let all: Vec<(Uuid, String)> = sqlx::query_as(
            "SELECT p.id, p.slug FROM projects p
               LEFT JOIN project_lifecycle l ON l.tenant_id = p.tenant_id AND l.project_id = p.id
              WHERE NOT p.archived AND COALESCE(l.state, 'active') = 'active'
              ORDER BY p.created_at",
        )
        .fetch_all(&pool)
        .await
        .unwrap_or_default();
        for (project, slug) in all {
            let scope = match crate::settings::project_scope(&pool, org, project, None).await {
                Ok(s) => s,
                Err(e) => {
                    out.push(Planned {
                        org,
                        project,
                        slug,
                        trigger: "schedule",
                        skipped: Some(format!("settings unreadable: {e}")),
                    });
                    continue;
                }
            };
            let planned = crate::settings::scoped(scope, async {
                let trigger = if due.iter().any(|(p, _)| *p == project) {
                    Some("schedule")
                } else if continuing_projects(&pool, org, continue_limit())
                    .await
                    .unwrap_or_default()
                    .iter()
                    .any(|(p, _)| *p == project)
                {
                    Some("continue")
                } else {
                    None
                };
                let skipped = if let Some(reason) =
                    crate::rag::conversion_lock_reason(&pool, org, project).await
                {
                    Some(reason)
                } else if !scheduled_runs_enabled() {
                    Some("scheduled runs are off for this project (KORESTRA_AGENT_SCHEDULE)".to_string())
                } else {
                    match crate::llm::LlmSettings::from_env(crate::llm::Role::Extraction) {
                        Ok(Some(_)) => None,
                        Ok(None) => Some(
                            "no model configured: its project admin sets one in the project's                              settings"
                                .to_string(),
                        ),
                        Err(e) => Some(format!("the project's model settings are invalid: {e}")),
                    }
                };
                trigger.map(|t| Planned {
                    org,
                    project,
                    slug: slug.clone(),
                    trigger: t,
                    skipped,
                })
            })
            .await;
            out.extend(planned);
        }
    }
    out
}

/// One pass over the platform: run what [`plan_platform`] says, one project
/// at a time, each inside its own scope.
pub async fn run_due_platform(
    platform: &crate::platform::Platform,
) -> Vec<(String, Result<AgentRunReport, String>)> {
    let mut out = Vec::new();
    for plan in plan_platform(platform).await {
        let label = plan.slug.clone();
        if let Some(why) = plan.skipped {
            out.push((label, Err(why)));
            continue;
        }
        let rt = match platform.runtime(plan.org).await {
            Ok(rt) => rt,
            Err(e) => {
                out.push((label, Err(e)));
                continue;
            }
        };
        let pool = rt.pool.clone();
        let scope = match crate::settings::project_scope(&pool, plan.org, plan.project, None).await
        {
            Ok(s) => s,
            Err(e) => {
                out.push((label, Err(e)));
                continue;
            }
        };
        let result = crate::settings::scoped(scope, async {
            if let Err(e) = crate::intent::maybe_check(&pool, plan.org, plan.project).await {
                eprintln!("intent check: {e}");
            }
            let agent = ensure_agent_principal(&pool, plan.org)
                .await
                .map_err(|e| e.to_string())?;
            let context = RequestContext::new(
                korestra_domain::TenantId::from_uuid(plan.org),
                korestra_domain::PrincipalId::from_uuid(agent),
            );
            let (model, settings) = crate::llm::extraction_model()
                .await?
                .ok_or_else(|| "no model configured".to_string())?;
            let live = crate::live::LiveConnectors::fresh(context.tenant_id).await;
            let mut opts = RunOptions::from_env(plan.trigger, true);
            opts.notifier = Some(Arc::new(crate::notify::InAppOnly::new(
                "off (shared mode: in-app only)",
            )));
            run_project_agent(
                crate::RunCtx {
                    pool: &pool,
                    evidence: &rt.state.evidence,
                    model: &model,
                    model_name: &settings.model,
                    live: Some(&live),
                    context,
                    project: plan.project,
                },
                opts,
            )
            .await
            .map_err(|e| e.to_string())
        })
        .await;
        out.push((label, result));
    }
    out
}

/// Shared mode's loop: a pass every `KORESTRA_WORKER_INTERVAL_SECS` (30) when the
/// last one has finished.
pub fn spawn_platform_loop(
    platform: Arc<crate::platform::Platform>,
) -> tokio::task::JoinHandle<()> {
    crate::settings::spawn(async move {
        let interval_secs: u64 = korestra_domain::environment::var("KORESTRA_WORKER_INTERVAL_SECS")
            .ok()
            .and_then(|v| v.parse().ok())
            .filter(|v| *v > 0)
            .unwrap_or(30);
        let mut pass: Option<tokio::task::JoinHandle<()>> = None;
        // A skipped project is said once an hour, not every tick.
        let said: Arc<std::sync::Mutex<std::collections::HashMap<String, std::time::Instant>>> =
            Default::default();
        loop {
            if pass.as_ref().is_none_or(|t| t.is_finished()) {
                let (platform, said) = (platform.clone(), said.clone());
                pass = Some(crate::settings::spawn(async move {
                    for (slug, r) in run_due_platform(&platform).await {
                        let line = describe_run(&slug, &r);
                        if r.is_err() {
                            let mut said = said.lock().unwrap_or_else(|e| e.into_inner());
                            let quiet = said.get(&line).is_some_and(|at| {
                                at.elapsed() < std::time::Duration::from_secs(3_600)
                            });
                            if quiet {
                                continue;
                            }
                            said.insert(line.clone(), std::time::Instant::now());
                        }
                        eprintln!("{line}");
                    }
                    // Custom agents' schedules.
                    for (what, r) in crate::custom_agents::run_due_platform(&platform).await {
                        match r {
                            Ok(chat) => eprintln!("custom agent: {what} started run {chat}"),
                            Err(e) if e == "taken by another worker" => {}
                            Err(e) => eprintln!("custom agent: {what}: {e}"),
                        }
                    }
                }));
            }
            tokio::time::sleep(std::time::Duration::from_secs(interval_secs)).await;
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
    }

    #[test]
    fn a_project_is_due_on_its_schedule_and_never_ran_is_due_at_once() {
        let now = at("2026-09-24T10:00:00Z");
        assert!(is_due("interval", 60, 0, None, now));
        assert!(is_due(
            "interval",
            60,
            0,
            Some(at("2026-09-24T08:59:00Z")),
            now
        ));
        assert!(!is_due(
            "interval",
            60,
            0,
            Some(at("2026-09-24T09:30:00Z")),
            now
        ));
        // Daily at 09:00 UTC: ran yesterday → due; ran at 09:05 today → not.
        assert!(is_due(
            "daily",
            60,
            540,
            Some(at("2026-09-23T09:05:00Z")),
            now
        ));
        assert!(!is_due(
            "daily",
            60,
            540,
            Some(at("2026-09-24T09:05:00Z")),
            now
        ));
    }
}
