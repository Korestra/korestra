// SPDX-License-Identifier: Apache-2.0
//! Backup, restore, service, jobs, query, and server CLI commands.

use std::path::PathBuf;

use super::*;

pub(super) fn backup(
    data_dir: PathBuf,
    database_url: Option<String>,
    out: Option<PathBuf>,
) -> Result<String, String> {
    let database_url = require_database_url(database_url)?;
    // Default inside the private data dir: an archive holds source-derived
    // content, so it must not land somewhere world-readable.
    let out = out.unwrap_or_else(|| data_dir.join("backups"));
    let evidence_root = evidence_root(&data_dir)?;
    let rt = tokio::runtime::Runtime::new().map_err(|e| e.to_string())?;
    rt.block_on(async move {
        std::fs::create_dir_all(&out).map_err(|e| format!("create {}: {e}", out.display()))?;
        let mut svc = korestra_storage::BackupService::new(database_url, evidence_root);
        if let Ok(key) = korestra_api::connections::secrets_key_in(&data_dir, false) {
            svc = svc.with_seal_key(key);
        }
        let m = svc.backup(&out).await.map_err(|e| e.to_string())?;
        Ok(format!(
            "backup complete\narchive: {}\nschema_version: {}\ntables: {}\nevidence_objects: {} ({} bytes)\nledger_sha256: {}\nrestore with: korestra restore --archive {} (service stopped)",
            m.archive_path.display(),
            m.schema_version,
            m.tables.len(),
            m.evidence_objects,
            m.evidence_bytes,
            m.ledger_sha256,
            m.archive_path.display(),
        ))
    })
}

/// Verify and optionally restore an archive.
pub(super) fn restore(
    data_dir: PathBuf,
    database_url: Option<String>,
    archive: PathBuf,
    verify_only: bool,
    overwrite: bool,
) -> Result<String, String> {
    // Verification needs no database at all, so it runs before anything else
    // and works even when the ledger is unreachable.
    let manifest = korestra_storage::BackupService::verify(&archive).map_err(|e| e.to_string())?;
    let suppression_ok = ["project_lifecycle", "claim_tombstones"]
        .iter()
        .all(|t| manifest.tables.iter().any(|x| x == t));
    let header = format!(
        "archive verified\nschema_version: {}\ntables: {}\nevidence_objects: {}\nsuppression_tables_present: {}",
        manifest.schema_version,
        manifest.tables.len(),
        manifest.evidence_objects,
        suppression_ok,
    );
    if !suppression_ok {
        // Refuse rather than warn: restoring without these resurrects
        // deleted content.
        return Err(format!(
            "{header}\nREFUSING: this archive lacks the lifecycle/tombstone tables, so restoring \
             it would resurrect deleted content"
        ));
    }
    if verify_only {
        return Ok(format!("{header}\n(verify only; nothing was restored)"));
    }

    let database_url = require_database_url(database_url)?;
    let evidence_root = evidence_root(&data_dir)?;
    let mode = if overwrite {
        korestra_storage::RestoreMode::Overwrite
    } else {
        korestra_storage::RestoreMode::IntoEmpty
    };
    let rt = tokio::runtime::Runtime::new().map_err(|e| e.to_string())?;
    rt.block_on(async move {
        let mut svc = korestra_storage::BackupService::new(database_url, evidence_root);
        if let Ok(key) = korestra_api::connections::secrets_key_in(&data_dir, false) {
            svc = svc.with_seal_key(key);
        }
        let report = svc
            .restore(&archive, mode)
            .await
            .map_err(|e| e.to_string())?;
        Ok(format!(
            "{header}\nrestore complete\ntables_restored: {}\nevidence_objects_restored: {}\nschema_version: {}",
            report.tables_restored, report.evidence_objects_restored, report.schema_version
        ))
    })
}

/// OS startup integration.
pub(super) fn service(
    data_dir: PathBuf,
    database_url: Option<String>,
    command: ServiceCommand,
) -> Result<String, String> {
    use korestra_api::osintegration as osi;
    let manager = osi::detect();
    let home = korestra_domain::environment::var("HOME")
        .map(PathBuf::from)
        .map_err(|_| "HOME is not set; cannot locate the per-user unit directory".to_string())?;
    let database_url = resolve_database_url(database_url).ok();
    let exec = std::env::current_exe().map_err(|e| format!("current exe: {e}"))?;

    match command {
        ServiceCommand::Status => {
            let path = osi::unit_path(&manager, &home);
            let installed = path.as_deref().map(|p| p.exists()).unwrap_or(false);
            Ok(format!(
                "manager: {}\ninstalled: {installed}\nunit: {}",
                manager.label(),
                path.map(|p| p.display().to_string())
                    .unwrap_or_else(|| "n/a".into()),
            ))
        }
        ServiceCommand::Preview { port } => {
            let spec = osi::ServiceSpec {
                exec,
                data_dir,
                port,
                database_url,
                web_dist: web_dist(),
            };
            osi::unit_text(&manager, &spec)
                .ok_or_else(|| format!("no supported OS service manager: {}", manager.label()))
        }
        ServiceCommand::Install { port } => {
            let spec = osi::ServiceSpec {
                exec,
                data_dir,
                port,
                database_url,
                web_dist: web_dist(),
            };
            let report = osi::install(&manager, &home, &spec).map_err(|e| e.to_string())?;
            let state = if report.already_installed {
                "already installed (unchanged)"
            } else if report.replaced {
                "replaced existing unit"
            } else {
                "installed"
            };
            Ok(format!(
                "{state}\nmanager: {}\nunit: {}\nenv_file: {}\nactivate with:\n  {}",
                report.manager,
                report.unit_path.display(),
                report
                    .env_path
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|| "none (no database configured)".into()),
                report.activation_commands.join("\n  "),
            ))
        }
        ServiceCommand::Uninstall { purge_data } => {
            let report = osi::uninstall(&manager, &home, &data_dir, purge_data)
                .map_err(|e| e.to_string())?;
            Ok(format!(
                "unit_removed: {}\nenv_removed: {}\ndata_removed: {}\ndata_preserved: {}\n{}",
                report.unit_removed,
                report.env_removed,
                report.data_dir_removed,
                report
                    .data_dir_preserved
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|| "n/a".into()),
                report.notes.join("\n"),
            ))
        }
    }
}

/// Inspect and run durable collection jobs without starting the HTTP server.
pub(super) fn jobs(
    data_dir: PathBuf,
    database_url: Option<String>,
    command: JobsCommand,
) -> Result<String, String> {
    // Same resolution as every other command. `jobs` used to read only
    // KORESTRA_DATABASE_URL, so with a `.env` holding DATABASE_URL, `korestra jobs
    // run-once` refused to start while every other command worked.
    let database_url = resolve_database_url(database_url)?;
    let rt = tokio::runtime::Runtime::new().map_err(|e| e.to_string())?;
    rt.block_on(async move {
        let pool = sqlx::PgPool::connect(&database_url)
            .await
            .map_err(|e| format!("database connect: {e}"))?;
        korestra_storage::ledger::run_embedded_migrations(&pool)
            .await
            .map_err(|e| format!("migrations: {e:?}"))?;
        korestra_api::connections::register_pool(pool.clone());
        let evidence_dir = data_dir.join("evidence");
        std::fs::create_dir_all(&evidence_dir).map_err(|e| e.to_string())?;
        let evidence = std::sync::Arc::new(
            korestra_storage::EvidenceStore::open(&evidence_dir).map_err(|e| format!("{e:?}"))?,
        );
        match command {
            JobsCommand::Reread { project, source } => {
                let tenant = ensure_identity(&pool, &data_dir).await?.tenant_id;
                let proj = resolve_project(&pool, tenant, &project).await?;
                let sources = korestra_storage::sources::list_sources(&pool, tenant, proj)
                    .await
                    .map_err(|e| e.to_string())?;
                let found: Vec<_> = sources
                    .iter()
                    .filter(|s| s.id.to_string() == source || s.provider == source)
                    .collect();
                let [chosen] = found.as_slice() else {
                    return Err(format!(
                        "{} source(s) match '{source}' in {project}; give the source id (korestra source list --project {project})",
                        found.len()
                    ));
                };
                let (t, p, sid) = (*tenant.as_uuid(), *proj.as_uuid(), chosen.id);
                sqlx::query(
                    "DELETE FROM source_checkpoints WHERE tenant_id = $1 AND project_id = $2 AND source_id = $3",
                )
                .bind(t)
                .bind(p)
                .bind(sid)
                .execute(&pool)
                .await
                .map_err(|e| e.to_string())?;
                let now = chrono::Utc::now();
                let queued = korestra_storage::PgJobStore::new(pool.clone())
                    .enqueue_slot(
                        tenant,
                        proj,
                        korestra_domain::SourceId::from_uuid(sid),
                        now,
                        5,
                        now,
                    )
                    .await
                    .map_err(|e| e.to_string())?;
                Ok(format!(
                    "{} ({}): saved position cleared; {}",
                    chosen.name,
                    chosen.provider,
                    if queued.is_some() {
                        "a full read is queued now (items already recorded are not duplicated)"
                    } else {
                        "a run is already queued or running; it will read from the start"
                    }
                ))
            }
            JobsCommand::List { limit } => {
                // Which project and which source a job belongs to is the first
                // thing an operator needs; a bare job id tells them nothing.
                type Row = (String, String, String, i32, Option<String>, String);
                let rows: Vec<Row> = sqlx::query_as(
                        "SELECT p.slug, s.provider, j.state, j.attempt, j.last_error, \
                                to_char(j.updated_at, 'YYYY-MM-DD HH24:MI') \
                           FROM collection_jobs j \
                           JOIN sources s ON s.tenant_id = j.tenant_id AND s.project_id = j.project_id \
                                         AND s.id = j.source_id \
                           JOIN projects p ON p.tenant_id = j.tenant_id AND p.id = j.project_id \
                          ORDER BY j.updated_at DESC LIMIT $1",
                    )
                    .bind(limit)
                    .fetch_all(&pool)
                    .await
                    .map_err(|e| e.to_string())?;
                if rows.is_empty() {
                    return Ok("no jobs recorded".to_string());
                }
                let mut out = format!(
                    "{:<24} {:<11} {:<10} {:<3} {:<16} {}\n",
                    "project", "provider", "state", "try", "updated", "last error"
                );
                for (slug, provider, state, attempt, last_error, updated) in rows {
                    out.push_str(&format!(
                        "{slug:<24} {provider:<11} {state:<10} {attempt:<3} {updated:<16} {}\n",
                        last_error
                            .map(|e| e.chars().take(90).collect::<String>())
                            .unwrap_or_default()
                    ));
                }
                Ok(out)
            }
            JobsCommand::RunOnce {
                max_jobs,
                max_catch_up,
                now: collect_now,
            } => {
                let now = chrono::Utc::now();
                if collect_now {
                    sqlx::query(
                        "UPDATE collection_schedules SET next_run_at = NOW() - INTERVAL '1 second' \
                          WHERE enabled",
                    )
                    .execute(&pool)
                    .await
                    .map_err(|e| e.to_string())?;
                }
                let enq = korestra_storage::enqueue_due_slots(&pool, now, max_catch_up, 5)
                    .await
                    .map_err(|e| e.to_string())?;
                let store = std::sync::Arc::new(korestra_storage::PgJobStore::new(pool.clone()));
                let executor = std::sync::Arc::new(korestra_api::executor::CollectionExecutor::new(
                    pool.clone(),
                    evidence,
                    std::sync::Arc::new(korestra_api::factory::RealConnectorFactory),
                ));
                let jobs =
                    korestra_storage::JobRunner::new(store, executor, "korestra-jobs-cli".into(), 300);
                let report = jobs
                    .run_due(max_jobs, chrono::Utc::now())
                    .await
                    .map_err(|e| e.to_string())?;
                let mut out = format!(
                    "schedules_scanned={} jobs_enqueued={} slots_coalesced={} processed={} succeeded={} failed={} dead={}",
                    enq.schedules_scanned,
                    enq.jobs_enqueued,
                    enq.slots_coalesced,
                    report.processed,
                    report.succeeded,
                    report.failed,
                    report.dead_lettered
                );
                // "processed=0" reads like a failure when it is usually just
                // a schedule that is not due yet. Say which.
                if report.processed == 0 {
                    let next: Option<String> = sqlx::query_scalar(
                        "SELECT to_char(min(next_run_at), 'YYYY-MM-DD HH24:MI TZ') \
                           FROM collection_schedules WHERE enabled",
                    )
                    .fetch_one(&pool)
                    .await
                    .ok()
                    .flatten();
                    out.push_str(&match next {
                        Some(n) => format!(
                            "\nnothing was due; the next scheduled collection is at {n}. \
                             Use `korestra jobs run-once --now` to collect immediately."
                        ),
                        None => "\nno enabled schedules; connect a source with `korestra source add`"
                            .to_string(),
                    });
                }
                if report.failed > 0 || report.dead_lettered > 0 {
                    out.push_str("\nsome jobs failed; `korestra jobs list` shows which source and why");
                }
                Ok(out)
            }
        }
    })
}

/// Shared CLI database setup: connect, migrate, return the pool. The CLI
/// uses the SAME domain services as the API/UI — there is no separate
/// CLI authorization path.
pub(crate) async fn cli_pool(database_url: Option<String>) -> Result<sqlx::PgPool, String> {
    let database_url = resolve_database_url(database_url)?;
    let pool = sqlx::PgPool::connect(&database_url)
        .await
        .map_err(|e| format!("database connect: {e}"))?;
    korestra_storage::ledger::run_embedded_migrations(&pool)
        .await
        .map_err(|e| format!("migrations: {e:?}"))?;
    // Connections set in Korestra (sealed in the database) reach every command's
    // connectors.
    korestra_api::connections::register_pool(pool.clone());
    Ok(pool)
}

/// Resolve a project selector (UUID or slug) to (tenant, project) within
/// the local tenant. Unknown/unauthorized selectors fail closed.
pub(super) async fn resolve_project(
    pool: &sqlx::PgPool,
    tenant: korestra_domain::TenantId,
    selector: &str,
) -> Result<korestra_domain::ProjectId, String> {
    if let Ok(id) = uuid::Uuid::parse_str(selector) {
        let row: Option<(uuid::Uuid,)> =
            sqlx::query_as("SELECT id FROM projects WHERE tenant_id=$1 AND id=$2")
                .bind(*tenant.as_uuid())
                .bind(id)
                .fetch_optional(pool)
                .await
                .map_err(|e| e.to_string())?;
        return row
            .map(|(id,)| korestra_domain::ProjectId::from_uuid(id))
            .ok_or_else(|| format!("project not found in this tenant: {selector}"));
    }
    let row: Option<(uuid::Uuid,)> =
        sqlx::query_as("SELECT id FROM projects WHERE tenant_id=$1 AND slug=$2")
            .bind(*tenant.as_uuid())
            .bind(selector)
            .fetch_optional(pool)
            .await
            .map_err(|e| e.to_string())?;
    row.map(|(id,)| korestra_domain::ProjectId::from_uuid(id))
        .ok_or_else(|| format!("project not found in this tenant: {selector}"))
}

/// Local identity (tenant) for CLI queries.
pub(super) fn cli_tenant(data_dir: &std::path::Path) -> Result<korestra_domain::TenantId, String> {
    let identity = korestra_api::install::load_or_create(data_dir).map_err(|e| e.to_string())?;
    Ok(identity.tenant_id)
}

pub(super) fn ask(
    data_dir: PathBuf,
    database_url: Option<String>,
    project: String,
    question: String,
    include_pending: bool,
) -> Result<String, String> {
    let tenant = cli_tenant(&data_dir)?;
    let rt = tokio::runtime::Runtime::new().map_err(|e| e.to_string())?;
    rt.block_on(async move {
        let pool = cli_pool(database_url).await?;
        let proj = resolve_project(&pool, tenant, &project).await?;
        let principal = korestra_domain::PrincipalId::new(); // local implicit principal identity for service calls
        let ctx = korestra_domain::RequestContext::new(tenant, principal);
        let service = korestra_storage::answer::AnswerService::new(pool);
        let mut q = korestra_storage::answer::AnswerQuery::new(ctx, proj, &question);
        q.include_pending = include_pending;
        let answer = service
            .answer(&q)
            .await
            .map_err(|e| format!("answer failed: {e}"))?;
        let mut out = String::new();
        if answer.abstained {
            out.push_str(&format!(
                "No answer: {}\n",
                answer
                    .abstention_reason
                    .as_deref()
                    .unwrap_or("no supported evidence")
            ));
        }
        for s in &answer.sentences {
            out.push_str(&format!("- {} [{}]\n", s.text, s.support_label));
            for c in &s.citations {
                // Connector ids join their parts with control characters;
                // print them with a visible separator rather than as escapes.
                let locator: String = c
                    .locator
                    .split(|ch: char| ch.is_control())
                    .filter(|p| !p.is_empty())
                    .collect::<Vec<_>>()
                    .join(" > ");
                out.push_str(&format!(
                    "    source: {locator}  ({}, claim {}, revision {})\n",
                    c.review_status, c.claim_id, c.revision_id
                ));
                if !c.quote.trim().is_empty() {
                    out.push_str(&format!("    quote:  \"{}\"\n", c.quote.trim()));
                }
            }
        }
        if let Some(r) = &answer.release_id {
            out.push_str(&format!("release: {r}\n"));
        }
        if let Some(f) = &answer.freshness_note {
            out.push_str(&format!("freshness: {f}\n"));
        }
        Ok(out)
    })
}

pub(super) fn search(
    data_dir: PathBuf,
    database_url: Option<String>,
    project: String,
    query: String,
    limit: u32,
) -> Result<String, String> {
    let tenant = cli_tenant(&data_dir)?;
    let rt = tokio::runtime::Runtime::new().map_err(|e| e.to_string())?;
    rt.block_on(async move {
        let pool = cli_pool(database_url).await?;
        let proj = resolve_project(&pool, tenant, &project).await?;
        let ctx = korestra_domain::RequestContext::new(tenant, korestra_domain::PrincipalId::new());
        let service = korestra_storage::retrieval::RetrievalService::new(pool);
        service
            .rebuild_fts(tenant, proj)
            .await
            .map_err(|e| e.to_string())?;
        let res = service
            .lexical_search(
                &ctx,
                proj,
                &query,
                korestra_domain::ReviewMode::AcceptedCurrent,
            )
            .await
            .map_err(|e| format!("search failed: {e}"))?;
        let shown = res
            .items
            .iter()
            .take(limit.max(1) as usize)
            .collect::<Vec<_>>();
        if shown.is_empty() {
            return Ok("no matching approved claims (complete result — nothing hidden)".into());
        }
        let mut out = format!("{} hit(s):\n", shown.len());
        for i in &shown {
            out.push_str(&format!(
                "- {} {} {} [review={} lifecycle={}]\n",
                i.subject, i.predicate, i.object_value, i.review_status, i.lifecycle
            ));
        }
        Ok(out)
    })
}

#[allow(clippy::too_many_arguments)]
pub(super) fn context(
    data_dir: PathBuf,
    database_url: Option<String>,
    project: String,
    task: String,
    branch: String,
    commit: String,
    component: Option<String>,
    budget_chars: u32,
) -> Result<String, String> {
    let tenant = cli_tenant(&data_dir)?;
    let rt = tokio::runtime::Runtime::new().map_err(|e| e.to_string())?;
    rt.block_on(async move {
        let pool = cli_pool(database_url).await?;
        let proj = resolve_project(&pool, tenant, &project).await?;
        let repo = korestra_storage::context::RepoRef {
            checkout_root: std::env::current_dir().map_err(|e| e.to_string())?,
            branch,
            commit,
        };
        let compiler = korestra_storage::context::ContextCompiler::new(repo);
        let req = korestra_storage::context::CompileRequest {
            context: korestra_domain::RequestContext::new(
                tenant,
                korestra_domain::PrincipalId::new(),
            ),
            project_id: proj,
            task,
            branch: compiler_repo_branch(&compiler),
            commit: compiler_repo_commit(&compiler),
            component,
            budget_chars,
        };
        let compiled = compiler
            .compile(&req)
            .map_err(|e| format!("context failed: {e}"))?;
        serde_json::to_string_pretty(&compiled).map_err(|e| e.to_string())
    })
}

/// The CLI validates against its OWN detected checkout: the branch/commit
/// arguments must match the working tree (never silently accepted).
pub(super) fn compiler_repo_branch(_c: &korestra_storage::context::ContextCompiler) -> String {
    std::process::Command::new("git")
        .args(["rev-parse", "--abbrev-ref", "HEAD"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default()
}

pub(super) fn compiler_repo_commit(_c: &korestra_storage::context::ContextCompiler) -> String {
    std::process::Command::new("git")
        .args(["rev-parse", "HEAD"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default()
}

/// `--mode`, else `KORESTRA_MODE`, else local.
pub(super) fn resolve_mode(flag: Option<String>) -> String {
    if let Some(m) = flag {
        return m.trim().to_ascii_lowercase();
    }
    korestra_domain::environment::var("KORESTRA_MODE")
        .ok()
        .map(|m| m.trim().to_ascii_lowercase())
        .filter(|m| m == "shared" || m == "local")
        .unwrap_or_else(|| "local".to_string())
}

/// Starts the real server and runs until Ctrl-C. Returns after shutdown.
///
/// Shared-mode inputs that are secrets (`KORESTRA_OBJECT_MASTER_KEY`) come from
/// the environment, never from a flag: a flag is visible in `ps` output and in
/// the shell history of everyone on the host.
#[allow(clippy::too_many_arguments)]
pub(super) fn serve(
    data_dir: PathBuf,
    port: u16,
    mode: Option<String>,
    database_url: Option<String>,
    bind: Option<String>,
    public_url: Option<String>,
    session_ttl_hours: i64,
) -> Result<String, String> {
    let rt = tokio::runtime::Runtime::new().map_err(|e| e.to_string())?;
    rt.block_on(async move {
        // Same resolution as every other command, but absence is not fatal
        // here: local mode still serves and reports the ledger as
        // unconfigured rather than refusing to start.
        let database_url = resolve_database_url(database_url).ok();
        let mode = resolve_mode(mode);
        let shared = mode == "shared";
        let config = LauncherConfig {
            data_dir,
            mode,
            port,
            database_url,
            bind: bind.or_else(|| korestra_domain::environment::var("KORESTRA_BIND").ok()),
            public_url: public_url
                .or_else(|| korestra_domain::environment::var("KORESTRA_PUBLIC_URL").ok()),
            object_master_key: korestra_domain::environment::var("KORESTRA_OBJECT_MASTER_KEY").ok(),
            session_ttl_hours,
        };
        let web_dist = web_dist();
        if shared {
            korestra_api::launch::serve_shared(config, web_dist.as_deref()).await?;
            return Ok("shutdown complete".to_string());
        }
        let launched = launch(config).await.map_err(|e| e.to_string())?;
        korestra_api::launch::serve(launched, web_dist.as_deref())
            .await
            .map_err(|e| e.to_string())?;
        Ok("shutdown complete".to_string())
    })
}

// ---------------------------------------------------------------------------
// Operator commands
// ---------------------------------------------------------------------------

/// Resolve or create the project the operator asked for.
///
/// Asking twice must not create a second project with a suffixed
/// slug — that is how an operator ends up with `my-project` and
/// `my-project-2` and no idea which one the sources hang off.
pub(crate) async fn ensure_project(
    pool: &sqlx::PgPool,
    tenant: korestra_domain::TenantId,
    slug: &str,
    name: Option<&str>,
    description: Option<&str>,
    data_dir: &std::path::Path,
) -> Result<(korestra_domain::ProjectId, bool), String> {
    if let Ok(existing) = resolve_project(pool, tenant, slug).await {
        return Ok((existing, false));
    }
    let parsed = korestra_domain::Slug::parse(slug).map_err(|e| format!("invalid slug: {e}"))?;
    let mut project = korestra_domain::Project::new(
        tenant,
        name.unwrap_or(slug).to_string(),
        parsed,
        &std::env::temp_dir().to_string_lossy(),
        vec![],
        vec![],
    )
    .map_err(|e| format!("invalid project: {e}"))?;
    // Korestra's own folder for the project.
    let folder = data_dir.join("projects").join(project.id.to_string());
    std::fs::create_dir_all(&folder).map_err(|e| format!("{}: {e}", folder.display()))?;
    project.local_path = folder.display().to_string();
    project.description = description.unwrap_or_default().trim().to_string();
    let id = project.id;
    korestra_storage::PgProjectStore::new(pool.clone())
        .create_project(&project)
        .await
        .map_err(|e| format!("create project: {e}"))?;
    // It starts with every connector the install is signed in to.
    korestra_api::connectors::enable_connected(pool, *tenant.as_uuid(), *id.as_uuid()).await?;
    Ok((id, true))
}

/// Record the install identity so foreign keys that reference a principal can
/// be written. `korestra serve` does this too; a CLI-first workflow must not have
/// to start a server before it can create anything.
pub(crate) async fn ensure_identity(
    pool: &sqlx::PgPool,
    data_dir: &std::path::Path,
) -> Result<korestra_domain::RequestContext, String> {
    // The secrets key that seals connection tokens lives beside the data.
    korestra_api::connections::register_data_dir(data_dir);
    let identity = korestra_api::install::load_or_create(data_dir).map_err(|e| e.to_string())?;
    let ctx = identity.context();
    sqlx::query(
        "INSERT INTO tenants (id, name, slug, mode, region, policy_version, created_at, updated_at)
         VALUES ($1, 'Default Tenant', $2, 'local', 'local', 1, NOW(), NOW())
         ON CONFLICT (id) DO NOTHING",
    )
    .bind(ctx.tenant_id.as_uuid())
    .bind(format!("tenant-{}", &ctx.tenant_id.to_string()[..8]))
    .execute(pool)
    .await
    .map_err(|e| e.to_string())?;
    sqlx::query(
        "INSERT INTO principals (tenant_id, id, identity_ref, role, status, created_at, updated_at)
         VALUES ($1, $2, $3, 'owner', 'active', NOW(), NOW())
         ON CONFLICT DO NOTHING",
    )
    .bind(ctx.tenant_id.as_uuid())
    .bind(ctx.principal_id.as_uuid())
    .bind(format!("local:{}", ctx.principal_id))
    .execute(pool)
    .await
    .map_err(|e| e.to_string())?;
    // The person this installation serves, for the settings layers.
    korestra_api::settings::layers().local_owner(
        pool,
        *ctx.tenant_id.as_uuid(),
        *ctx.principal_id.as_uuid(),
    );
    Ok(ctx)
}
