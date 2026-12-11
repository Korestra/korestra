// SPDX-License-Identifier: Apache-2.0
//! Project, source, worker, cutover, migrate, and membership CLI commands.

use std::path::PathBuf;

use super::*;

pub(super) fn project_cmd(
    data_dir: PathBuf,
    database_url: Option<String>,
    command: ProjectCommand,
) -> Result<String, String> {
    let rt = tokio::runtime::Runtime::new().map_err(|e| e.to_string())?;
    rt.block_on(async move {
        let pool = cli_pool(database_url).await?;
        let ctx = ensure_identity(&pool, &data_dir).await?;
        match command {
            ProjectCommand::Schedule {
                project,
                daily,
                every,
            } => {
                let proj = resolve_project(&pool, ctx.tenant_id, &project).await?;
                let (tenant, id) = (*ctx.tenant_id.as_uuid(), *proj.as_uuid());
                if daily.is_some() || every.is_some() {
                    let req = local_schedule_request(daily.as_deref(), every);
                    let checked = korestra_api::schedule::validate(&req)?;
                    korestra_api::schedule::apply(&pool, tenant, id, &checked)
                        .await
                        .map_err(|e| e.to_string())?;
                }
                let v = korestra_api::schedule::view(&pool, tenant, id)
                    .await
                    .map_err(|e| e.to_string())?
                    .ok_or("project not found")?;
                Ok(describe_schedule(&v))
            }
            ProjectCommand::Settings {
                project,
                set,
                unset,
                secret_stdin,
            } => {
                let proj = resolve_project(&pool, ctx.tenant_id, &project).await?;
                let (tenant, id) = (*ctx.tenant_id.as_uuid(), *proj.as_uuid());
                project_settings_cmd(&pool, tenant, id, &set, &unset, &secret_stdin).await
            }
            ProjectCommand::Excludes {
                project,
                add,
                remove,
            } => {
                let proj = resolve_project(&pool, ctx.tenant_id, &project).await?;
                let (tenant, id) = (*ctx.tenant_id.as_uuid(), *proj.as_uuid());
                let mut current: Vec<String> = korestra_api::excludes::Excludes::load(&pool, tenant, id)
                    .await
                    .map_err(|e| e.to_string())?
                    .entries()
                    .iter()
                    .map(|e| e.url.clone())
                    .collect();
                if !add.is_empty() || !remove.is_empty() {
                    current.retain(|u| !remove.iter().any(|r| r.trim() == u.as_str()));
                    for a in add {
                        if !current.contains(&a) {
                            current.push(a);
                        }
                    }
                    korestra_api::excludes::save(&pool, tenant, id, *ctx.principal_id.as_uuid(), &current)
                        .await?;
                }
                let list = korestra_api::excludes::Excludes::load(&pool, tenant, id)
                    .await
                    .map_err(|e| e.to_string())?;
                // What memory rests only on an excluded place goes, as in the UI.
                let mut withdrawn = Vec::new();
                if !list.is_empty() {
                    let evidence = korestra_storage::EvidenceStore::open(&data_dir.join("evidence"))
                        .map_err(|e| format!("{e:?}"))?;
                    withdrawn = korestra_api::excludes::withdraw_excluded(
                        &pool,
                        &evidence,
                        tenant,
                        id,
                        *ctx.principal_id.as_uuid(),
                        &list,
                    )
                    .await
                    .map_err(|e| e.to_string())?;
                }
                if list.is_empty() {
                    return Ok(format!("{project}: nothing is excluded\n"));
                }
                let mut out = format!("{project}: never read —\n");
                for e in list.entries() {
                    out.push_str(&format!("  {}  ({})\n", e.label, e.url));
                }
                for w in &withdrawn {
                    out.push_str(&format!(
                        "withdrawn from memory (rests only on excluded places): {}\n",
                        w["statement"].as_str().unwrap_or("")
                    ));
                }
                if !withdrawn.is_empty() {
                    out.push_str("the memory document is updated at the next run or Submit\n");
                }
                Ok(out)
            }
            ProjectCommand::SearchMode { project, mode } => {
                let proj = resolve_project(&pool, ctx.tenant_id, &project).await?;
                let (tenant, id) = (*ctx.tenant_id.as_uuid(), *proj.as_uuid());
                if let Some(mode) = mode {
                    let mode = mode.trim().to_ascii_lowercase();
                    if mode != "links" && mode != "dynamic" {
                        return Err("mode must be `links` or `dynamic`".into());
                    }
                    sqlx::query(
                        "UPDATE projects SET search_mode = $3, updated_at = NOW()
                          WHERE tenant_id = $1 AND id = $2",
                    )
                    .bind(tenant)
                    .bind(id)
                    .bind(&mode)
                    .execute(&pool)
                    .await
                    .map_err(|e| e.to_string())?;
                }
                let mode = korestra_api::projects::search_mode(&pool, tenant, id).await;
                Ok(format!(
                    "{project}: {}\n",
                    if mode == "dynamic" {
                        "dynamic — your sources first, then anywhere your tokens can read (local mode)"
                    } else {
                        "links — only the sources you gave, and within each only what it points at"
                    }
                ))
            }

        }
    })
}

pub(super) fn source_cmd(
    data_dir: PathBuf,
    database_url: Option<String>,
    command: SourceCommand,
) -> Result<String, String> {
    let rt = tokio::runtime::Runtime::new().map_err(|e| e.to_string())?;
    rt.block_on(async move {
        let pool = cli_pool(database_url).await?;
        let ctx = ensure_identity(&pool, &data_dir).await?;
        match command {
            SourceCommand::Add {
                project,
                provider,
                values,
                name,
                every,
            } => {
                let proj = resolve_project(&pool, ctx.tenant_id, &project).await?;
                let config = korestra_storage::sources::build_config(&provider, &values)
                    .map_err(|e| e.to_string())?;
                let new = korestra_storage::sources::NewSource {
                    name: name.unwrap_or_else(|| format!("{provider}: {}", values.join(", "))),
                    account: korestra_storage::sources::default_account(&provider, &values),
                    provider: provider.clone(),
                    config,
                    interval_minutes: every,
                };
                let id = korestra_storage::sources::add_source(&pool, ctx.tenant_id, proj, &new)
                    .await
                    .map_err(|e| e.to_string())?;
                korestra_storage::project_links::backfill_from_sources(&pool, ctx.tenant_id, proj)
                    .await
                    .map_err(|e| e.to_string())?;
                Ok(format!(
                    "connected {provider} to {project}\nsource id: {id}\n\
                     it will collect within one worker tick; run `korestra jobs run-once` to do it now"
                ))
            }
            SourceCommand::Resync { project, provider } => {
                let proj = resolve_project(&pool, ctx.tenant_id, &project).await?;
                let n =
                    korestra_storage::sources::resync(&pool, ctx.tenant_id, proj, provider.as_deref())
                        .await
                        .map_err(|e| e.to_string())?;
                Ok(format!(
                    "{n} source(s) will be read in full on the next pass.\n\
                     Run it now with: korestra jobs run-once --now"
                ))
            }
            SourceCommand::SlackAuth {
                project,
                token,
                dms,
                keep_channels,
            } => {
                let as_user = match token.as_str() {
                    "user" => true,
                    "bot" => false,
                    other => return Err(format!("--token must be bot or user, not '{other}'")),
                };
                if dms && !as_user {
                    return Err("a bot token never reads direct messages; use --token user".into());
                }
                let proj = resolve_project(&pool, ctx.tenant_id, &project).await?;
                let n = korestra_storage::sources::set_slack_auth(
                    &pool,
                    ctx.tenant_id,
                    proj,
                    as_user,
                    dms,
                    !keep_channels,
                )
                .await
                .map_err(|e| e.to_string())?;
                if n == 0 {
                    return Err(format!("{project} has no Slack source to switch"));
                }
                let creds = korestra_api::connections::resolved(ctx.tenant_id).await;
                let (var, set) = if as_user {
                    ("the person's Slack login", creds.slack_person().is_some())
                } else {
                    ("the Slack bot token", creds.slack_bot_token.is_some())
                };
                Ok(format!(
                    "{n} Slack source(s) now read with {var}{}{}; the next pass reads in full.\n\
                     {}Run it now with: korestra jobs run-once --now",
                    if as_user && dms { ", DMs included" } else { "" },
                    if as_user {
                        " (personal: never shared)"
                    } else {
                        ""
                    },
                    if set {
                        String::new()
                    } else {
                        format!(
                            "{var} is not set — add it on Connectors → Slack (or `korestra \
                             connector set slack`) first.\n"
                        )
                    }
                ))
            }
            SourceCommand::SlackDms { project, on, off } => {
                let proj = resolve_project(&pool, ctx.tenant_id, &project).await?;
                if on || off {
                    let n =
                        korestra_storage::sources::set_slack_dms(&pool, ctx.tenant_id, proj, on, true)
                            .await
                            .map_err(|e| e.to_string())?;
                    if n == 0 {
                        return Err(format!(
                            "{project} has no Slack source: add a Slack link first"
                        ));
                    }
                }
                let (sources, with_dms) =
                    korestra_storage::sources::slack_dms(&pool, ctx.tenant_id, proj)
                        .await
                        .map_err(|e| e.to_string())?;
                if sources == 0 {
                    return Ok(format!("{project} has no Slack source\n"));
                }
                let mut out = if with_dms == sources {
                    format!(
                        "{project}: your Slack DMs and group DMs are read, as you, beside the \
                         linked channels\n"
                    )
                } else {
                    format!("{project}: your Slack DMs and group DMs are not read\n")
                };
                if with_dms > 0
                    && korestra_api::connections::slack_person(ctx.tenant_id)
                        .await
                        .is_none()
                {
                    out.push_str(
                        "They need your own Slack sign-in: Connections → Slack (Sign in with \
                         Slack, an xoxp-… token or the browser session), or SLACK_USER_TOKEN.\n",
                    );
                }
                Ok(out)
            }
            SourceCommand::List { project } => {
                let proj = resolve_project(&pool, ctx.tenant_id, &project).await?;
                let rows = korestra_storage::sources::list_sources(&pool, ctx.tenant_id, proj)
                    .await
                    .map_err(|e| e.to_string())?;
                if rows.is_empty() {
                    return Ok("no sources connected — `korestra source add --help`".into());
                }
                let mut out =
                    String::from("provider    visibility  revisions  last success         name\n");
                for r in &rows {
                    out.push_str(&format!(
                        "{:<11} {:<11} {:<10} {:<20} {}\n",
                        r.provider,
                        r.visibility,
                        r.revisions,
                        r.last_success
                            .map(|t| t.format("%Y-%m-%d %H:%M:%S").to_string())
                            .unwrap_or_else(|| "never".into()),
                        r.name
                    ));
                    if let Some(err) = &r.last_error {
                        out.push_str(&format!(
                            "            last error: {}\n",
                            &err[..err.len().min(160)]
                        ));
                    }
                }
                Ok(out)
            }
        }
    })
}

pub(super) fn worker_cmd(
    data_dir: PathBuf,
    database_url: Option<String>,
    interval: u64,
    once: bool,
) -> Result<String, String> {
    let rt = tokio::runtime::Runtime::new().map_err(|e| e.to_string())?;
    rt.block_on(async move {
        let pool = cli_pool(database_url).await?;
        let evidence = std::sync::Arc::new(
            korestra_storage::EvidenceStore::open(&data_dir.join("evidence"))
                .map_err(|e| format!("evidence store: {e:?}"))?,
        );
        let ctx = ensure_identity(&pool, &data_dir).await?;
        // The worker only runs the project agent.
        let worker = korestra_api::agent_worker::AgentWorker {
            context: ctx,
            notifier: korestra_api::notify::notifier_from_env(),
        };
        if once {
            let runs = korestra_api::agent_worker::run_due(&pool, &evidence, &worker).await;
            // Custom agents' schedules.
            for (what, r) in korestra_api::custom_agents::run_due(
                &pool,
                evidence.clone(),
                *ctx.tenant_id.as_uuid(),
            )
            .await
            {
                match r {
                    Ok(chat) => eprintln!("custom agent: {what} ran as chat {chat}"),
                    Err(e) => eprintln!("custom agent: {what}: {e}"),
                }
            }
            if runs.is_empty() {
                return Ok(
                    "no project's agent is due (korestra project schedule --project <slug>; \
                           korestra agent run --project <slug> runs one now)\n"
                        .into(),
                );
            }
            return Ok(runs
                .iter()
                .map(|(slug, r)| format!("{}\n", korestra_api::agent_worker::describe_run(slug, r)))
                .collect());
        }
        let prices = korestra_api::price_book::start(&data_dir);
        eprintln!("korestra worker: every {interval}s (Ctrl-C to stop)");
        eprintln!(
            "{}",
            korestra_api::agent_worker::AgentWorker::describe(true)
        );
        std::env::set_var("KORESTRA_WORKER_INTERVAL_SECS", interval.to_string());
        let schedules = korestra_api::custom_agents::spawn_schedule_loop(
            pool.clone(),
            evidence.clone(),
            *ctx.tenant_id.as_uuid(),
        );
        let handle = korestra_api::agent_worker::spawn_agent_loop(pool.clone(), evidence, worker);
        tokio::signal::ctrl_c().await.map_err(|e| e.to_string())?;
        handle.abort();
        schedules.abort();
        prices.abort();
        Ok("worker stopped".to_string())
    })
}

/// `korestra worker --mode shared`: every organization's scheduled agent runs,
/// without serving HTTP.
pub(super) fn shared_worker_cmd(
    data_dir: PathBuf,
    database_url: Option<String>,
    interval: u64,
    once: bool,
) -> Result<String, String> {
    let rt = tokio::runtime::Runtime::new().map_err(|e| e.to_string())?;
    rt.block_on(async move {
        let config = LauncherConfig {
            data_dir: data_dir.clone(),
            mode: "shared".into(),
            port: 0,
            database_url: resolve_database_url(database_url).ok(),
            bind: None,
            public_url: korestra_domain::environment::var("KORESTRA_PUBLIC_URL").ok(),
            object_master_key: korestra_domain::environment::var("KORESTRA_OBJECT_MASTER_KEY").ok(),
            session_ttl_hours: 12,
        };
        let platform = korestra_api::launch::open_shared(&config).await?;
        if once {
            let runs = korestra_api::agent_worker::run_due_platform(&platform).await;
            for (what, r) in korestra_api::custom_agents::run_due_platform(&platform).await {
                match r {
                    Ok(chat) => eprintln!("custom agent: {what} ran as chat {chat}"),
                    Err(e) => eprintln!("custom agent: {what}: {e}"),
                }
            }
            platform.close().await;
            if runs.is_empty() {
                return Ok("no project's agent is due in any organization\n".into());
            }
            return Ok(runs
                .iter()
                .map(|(slug, r)| format!("{}\n", korestra_api::agent_worker::describe_run(slug, r)))
                .collect());
        }
        let prices = korestra_api::price_book::start(&data_dir);
        eprintln!(
            "korestra worker (shared): every {interval}s, every organization (Ctrl-C to stop)"
        );
        std::env::set_var("KORESTRA_WORKER_INTERVAL_SECS", interval.to_string());
        let handle = korestra_api::agent_worker::spawn_platform_loop(platform.clone());
        tokio::signal::ctrl_c().await.map_err(|e| e.to_string())?;
        handle.abort();
        prices.abort();
        platform.close().await;
        Ok("worker stopped".to_string())
    })
}

pub(super) fn cutover_cmd(
    data_dir: PathBuf,
    database_url: Option<String>,
    command: CutoverCommand,
) -> Result<String, String> {
    let rt = tokio::runtime::Runtime::new().map_err(|e| e.to_string())?;
    let url = require_database_url(database_url.clone())?;
    rt.block_on(async move {
        let pool = cli_pool(Some(url.clone())).await?;
        let ctx = ensure_identity(&pool, &data_dir).await?;
        // The key the install sealed its values with lives beside the data.
        korestra_api::connections::register_data_dir(&data_dir);
        let cutover = korestra_api::cutover::Cutover::new(pool.clone(), data_dir.clone(), url)
            .program(PROGRAM.get().copied().unwrap_or("korestra"));
        // Only the machine's own variables: a project's or a person's settings
        // are stored, and move with the install.
        let env: std::collections::BTreeMap<String, String> = korestra_domain::environment::vars()
            .into_iter()
            .filter(|(name, _)| {
                korestra_api::settings::def(name)
                    .is_some_and(|d| d.scope == korestra_api::settings::Scope::Platform)
            })
            .collect();
        match command {
            CutoverCommand::Plan { no_carry } => {
                Ok(cutover.plan(ctx.tenant_id, &env, !no_carry).await?.report())
            }
            CutoverCommand::Run {
                owner_email,
                password_stdin,
                org_name,
                share,
                share_all,
                no_carry,
            } => {
                let password = if password_stdin {
                    let mut line = String::new();
                    std::io::stdin()
                        .read_line(&mut line)
                        .map_err(|e| format!("reading the password from stdin: {e}"))?;
                    Some(line.trim_end_matches(['\r', '\n']).to_string()).filter(|p| !p.is_empty())
                } else {
                    None
                };
                let report = cutover
                    .run(
                        ctx.tenant_id,
                        ctx.principal_id,
                        korestra_api::cutover::RunRequest {
                            owner: korestra_api::cutover::Owner {
                                email: owner_email,
                                password,
                                signs_in: None,
                            },
                            org_name,
                            share,
                            share_all,
                            carry: !no_carry,
                            env,
                        },
                    )
                    .await?;
                Ok(report.next_steps())
            }
            CutoverCommand::Rollback { run } => cutover.rollback(ctx.tenant_id, run).await,
        }
    })
}

pub(super) fn migrate_cmd(
    data_dir: PathBuf,
    database_url: Option<String>,
) -> Result<String, String> {
    let rt = tokio::runtime::Runtime::new().map_err(|e| e.to_string())?;
    rt.block_on(async move {
        // `cli_pool` applies migrations; this command exists to make that an
        // explicit, named operator action rather than a side effect.
        let pool = cli_pool(database_url).await?;
        let _ = ensure_identity(&pool, &data_dir).await;
        let versions = korestra_storage::ledger::schema_versions(&pool)
            .await
            .map_err(|e| e.to_string())?;
        Ok(format!(
            "schema: {}",
            korestra_storage::ledger::describe_versions(&versions)
        ))
    })
}

pub(super) fn members_cmd(
    data_dir: PathBuf,
    database_url: Option<String>,
    command: MembersCommand,
) -> Result<String, String> {
    let rt = tokio::runtime::Runtime::new().map_err(|e| e.to_string())?;
    rt.block_on(async move {
        let pool = cli_pool(database_url).await?;
        let ctx = ensure_identity(&pool, &data_dir).await?;
        let members = korestra_storage::PgMembershipStore::new(pool.clone());
        // Shared-mode commands need the shared tenant, which is the one the
        // cutover marked. Falling back to the local tenant would quietly
        // administer the wrong organization.
        let tenant = members.shared_tenant().await.unwrap_or(ctx.tenant_id);
        match command {
            MembersCommand::List => {
                let rows = sqlx::query_as::<_, (uuid::Uuid, String, String, Option<String>)>(
                    "SELECT m.principal_id, m.role, m.status, p.email
                       FROM memberships m
                       JOIN principals p ON p.tenant_id = m.tenant_id AND p.id = m.principal_id
                      WHERE m.tenant_id = $1 ORDER BY m.role, p.email",
                )
                .bind(tenant.as_uuid())
                .fetch_all(&pool)
                .await
                .map_err(|e| e.to_string())?;
                if rows.is_empty() {
                    return Ok("no members yet — `korestra members invite --email …`".into());
                }
                let mut out =
                    String::from("role     status          email                     principal\n");
                for (id, role, status, email) in rows {
                    out.push_str(&format!(
                        "{role:<8} {status:<15} {:<25} {id}\n",
                        email.unwrap_or_default()
                    ));
                }
                Ok(out)
            }
            MembersCommand::Grant {
                project,
                principal,
                role,
            } => {
                let proj = resolve_project(&pool, tenant, &project).await?;
                let role = korestra_domain::authz::ProjectRole::parse(&role)
                    .ok_or("role must be project_admin, reviewer, contributor or reader")?;
                members
                    .grant_project_role(
                        tenant,
                        proj,
                        korestra_domain::PrincipalId::from_uuid(principal),
                        role,
                        Some(ctx.principal_id),
                    )
                    .await
                    .map_err(|e| e.to_string())?;
                Ok(format!("granted {} on {project}", role.as_str()))
            }
            MembersCommand::Deprovision { principal } => {
                let killed = members
                    .deprovision(tenant, korestra_domain::PrincipalId::from_uuid(principal))
                    .await
                    .map_err(|e| e.to_string())?;
                Ok(format!(
                    "deprovisioned {principal}; {killed} live session(s) revoked"
                ))
            }
            MembersCommand::ServiceIdentity {
                name,
                purpose,
                source_kind,
            } => {
                let purpose = korestra_domain::authz::ServicePurpose::parse(&purpose)
                    .ok_or("purpose must be collect or worker")?;
                if purpose == korestra_domain::authz::ServicePurpose::Collect
                    && source_kind.as_deref().unwrap_or("").is_empty()
                {
                    return Err("a collector identity must name --source-kind".into());
                }
                let (token, id) = members
                    .create_service_identity(
                        tenant,
                        &name,
                        purpose,
                        source_kind.as_deref().unwrap_or(""),
                        Some(ctx.principal_id),
                    )
                    .await
                    .map_err(|e| e.to_string())?;
                Ok(format!(
                    "created service identity {name}\nid:    {id}\ntoken: {token}\n\n\
                     This token is shown ONCE; the ledger stores only its hash. \
                     Put it in your secret manager now."
                ))
            }
        }
    })
}

/// The built web UI, wherever it is (`korestra_api::launch::locate_web_dist`).
pub(super) fn web_dist() -> Option<PathBuf> {
    if let Some(dir) = WEB_ASSETS.get() {
        return Some(dir.clone());
    }
    korestra_api::launch::locate_web_app(
        korestra_domain::environment::var_os("KORESTRA_WEB_DIST").map(PathBuf::from),
        &std::env::current_dir().unwrap_or_default(),
        std::env::current_exe().ok().as_deref(),
        PROGRAM.get().copied().unwrap_or("korestra"),
    )
}
