// SPDX-License-Identifier: Apache-2.0
//! Collection-health tests against real PostgreSQL 18. Every number is
//! derived from stored `sources` / `collection_jobs` / `source_checkpoints`.

use chrono::Utc;
use korestra_domain::*;
use korestra_storage::collection::*;
use korestra_storage::ledger::*;
use korestra_storage::*;
use sqlx::PgPool;
use std::path::PathBuf;
use std::process::{Child, Command};

struct TempPostgres {
    dir: PathBuf,
    child: Child,
    pub pool: PgPool,
}

impl TempPostgres {
    async fn start() -> Result<Self, Box<dyn std::error::Error>> {
        let bin = if std::path::Path::new("/usr/lib/postgresql/18/bin/initdb").exists() {
            "/usr/lib/postgresql/18/bin"
        } else if std::path::Path::new("/usr/lib/postgresql/17/bin/initdb").exists() {
            "/usr/lib/postgresql/17/bin"
        } else {
            return Err("PostgreSQL binaries not found".into());
        };
        static C: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let seq = C.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_nanos();
        let base = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .join("target");
        let dir = base.join(format!("test-pg-health-{ts}-{seq}"));
        std::fs::create_dir_all(&dir)?;
        let st = Command::new(format!("{bin}/initdb"))
            .arg("-D")
            .arg(&dir)
            .arg("--auth-local=trust")
            .arg("--auth-host=trust")
            .arg("-U")
            .arg("korestra")
            .output()?;
        if !st.status.success() {
            return Err(format!("initdb: {}", String::from_utf8_lossy(&st.stderr)).into());
        }
        // Ask the OS for a free port rather than deriving one from the pid.
        // `BASE + (pid % 100) * 10 + counter` collided across concurrently
        // running test BINARIES (pids differing by a multiple of 100 share a
        // base, and this suite shared its base with pg_runner_test), so a
        // second cluster could fail to start — intermittent failures
        // indistinguishable from real bugs.
        let port = {
            let probe = std::net::TcpListener::bind("127.0.0.1:0")?;
            let free = probe.local_addr()?.port();
            drop(probe);
            free
        };
        let log = dir.join("pg.log");
        let lf = std::fs::File::create(&log)?;
        let mut child = Command::new(format!("{bin}/postgres"))
            .arg("-D")
            .arg(&dir)
            .arg("-p")
            .arg(port.to_string())
            .arg("-k")
            .arg("/tmp")
            .arg("-h")
            .arg("127.0.0.1")
            .stdout(lf.try_clone()?)
            .stderr(lf)
            .spawn()?;
        let url = format!("postgres://korestra@127.0.0.1:{port}/postgres");
        let mut pool = None;
        for _ in 0..40 {
            tokio::time::sleep(std::time::Duration::from_millis(150)).await;
            if let Ok(Some(s)) = child.try_wait() {
                let l = std::fs::read_to_string(&log).unwrap_or_default();
                return Err(format!("postgres exited {s}: {l}").into());
            }
            if let Ok(p) = PgPool::connect(&url).await {
                if sqlx::query("SELECT 1").execute(&p).await.is_ok() {
                    pool = Some(p);
                    break;
                }
            }
        }
        let pool = pool.ok_or_else(|| {
            format!(
                "timeout; log: {}",
                std::fs::read_to_string(&log).unwrap_or_default()
            )
        })?;
        Ok(Self { dir, child, pool })
    }
}

impl Drop for TempPostgres {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn migrations_path() -> PathBuf {
    korestra_storage::ledger::migrations_dir()
}

async fn project(pool: &PgPool) -> (TenantId, ProjectId) {
    let store = PgLedgerStore::new(pool.clone());
    let proj_store = PgProjectStore::new(pool.clone());
    let tenant_id = TenantId::new();
    store
        .create_tenant(
            &Tenant::new(
                tenant_id,
                "Health Tenant".into(),
                Slug::parse(&format!("h-{}", &tenant_id.to_string()[..8])).unwrap(),
                None,
                None,
            )
            .unwrap(),
        )
        .await
        .unwrap();
    let p = Project::new(
        tenant_id,
        "Health".into(),
        Slug::parse(&format!("hp-{}", &ProjectId::new().to_string()[..8])).unwrap(),
        "/srv/health",
        vec![],
        vec![],
    )
    .unwrap();
    proj_store.create_project(&p).await.unwrap();
    (tenant_id, p.id)
}

async fn add_source(
    pool: &PgPool,
    t: TenantId,
    p: ProjectId,
    provider: &str,
    account: &str,
    credential: Option<&str>,
) -> SourceId {
    let id = SourceId::new();
    sqlx::query(
        r#"INSERT INTO sources
            (tenant_id, project_id, id, provider, name, account, credential_ref, config, created_at, updated_at)
           VALUES ($1,$2,$3,$4,$5,$6,$7,'{}'::jsonb,$8,$8)"#,
    )
    .bind(*t.as_uuid()).bind(*p.as_uuid()).bind(*id.as_uuid())
    .bind(provider).bind(account).bind(account).bind(credential).bind(Utc::now())
    .execute(pool).await.unwrap();
    id
}

async fn add_job(
    pool: &PgPool,
    t: TenantId,
    p: ProjectId,
    s: SourceId,
    state: &str,
    last_error: Option<&str>,
) {
    let now = Utc::now();
    sqlx::query(
        r#"INSERT INTO collection_jobs
            (tenant_id, project_id, source_id, id, scheduled_for, state, attempt, max_attempts,
             evidence_ref, cursor_after, last_error, created_at, updated_at)
           VALUES ($1,$2,$3,$4,$5,$6,1,3,$7,$8,$9,$5,$5)"#,
    )
    .bind(*t.as_uuid())
    .bind(*p.as_uuid())
    .bind(*s.as_uuid())
    .bind(uuid::Uuid::new_v4())
    .bind(now)
    .bind(state)
    .bind(if state == "succeeded" {
        Some(format!(
            "{}-obj://sha256/x",
            korestra_domain::stored::label()
        ))
    } else {
        None
    })
    .bind(if state == "succeeded" {
        Some("cursor-1")
    } else {
        None
    })
    .bind(last_error)
    .execute(pool)
    .await
    .unwrap();
}

async fn setup() -> (TempPostgres, TenantId, ProjectId) {
    let pg = TempPostgres::start().await.expect("start pg");
    apply_migrations(&pg.pool, &migrations_path())
        .await
        .expect("migrations");
    let (t, p) = project(&pg.pool).await;
    (pg, t, p)
}

#[tokio::test]
async fn real_and_fixture_sources_are_labelled_from_stored_records() {
    let (pg, t, p) = setup().await;
    add_source(
        &pg.pool,
        t,
        p,
        "github",
        "rust-lang/rustlings",
        Some(format!("{}-keychain://github", korestra_domain::stored::label()).as_str()),
    )
    .await;
    add_source(&pg.pool, t, p, "fixture", "fixture:acct", None).await;

    let health = collection_health(&pg.pool).await.unwrap();
    assert_eq!(health.total_sources, 2);
    let gh = health
        .sources
        .iter()
        .find(|s| s.provider == "github")
        .unwrap();
    let fx = health
        .sources
        .iter()
        .find(|s| s.provider == "fixture")
        .unwrap();
    assert_eq!(gh.kind, "real");
    assert_eq!(fx.kind, "fixture");
}

#[tokio::test]
async fn one_source_failing_while_another_succeeds_degrades_the_collection() {
    let (pg, t, p) = setup().await;
    let gh = add_source(
        &pg.pool,
        t,
        p,
        "github",
        "rust-lang/rustlings",
        Some(format!("{}-keychain://github", korestra_domain::stored::label()).as_str()),
    )
    .await;
    let jira = add_source(
        &pg.pool,
        t,
        p,
        "jira",
        "jira:PLAT",
        Some(format!("{}-keychain://jira", korestra_domain::stored::label()).as_str()),
    )
    .await;
    add_job(&pg.pool, t, p, gh, "succeeded", None).await;
    add_job(&pg.pool, t, p, jira, "dead", Some("429 rate limited")).await;

    let health = collection_health(&pg.pool).await.unwrap();
    let gh = health
        .sources
        .iter()
        .find(|s| s.provider == "github")
        .unwrap();
    let jira = health
        .sources
        .iter()
        .find(|s| s.provider == "jira")
        .unwrap();
    assert_eq!(gh.status, SourceStatus::Ok);
    assert_eq!(jira.status, SourceStatus::Degraded);
    assert_eq!(health.status, SourceStatus::Degraded);
    assert_eq!(health.degraded_sources, 1);
    assert_eq!(health.jobs_succeeded, 1);
    assert_eq!(health.jobs_failed, 1);
}

#[tokio::test]
async fn unconnected_credentials_are_visibly_degraded() {
    let (pg, t, p) = setup().await;
    add_source(&pg.pool, t, p, "github", "owner/repo", None).await;
    let health = collection_health(&pg.pool).await.unwrap();
    assert_eq!(health.sources[0].credentials, "unconnected");
    assert_eq!(health.sources[0].status, SourceStatus::Degraded);
    assert_eq!(health.status, SourceStatus::Degraded);
}

/// Shared-mode e2e: the Overview said "2 need attention" for the
/// project's own Korestra notes and Uploads — places Korestra writes itself, which no
/// login reaches. They need none, so they are not degraded for want of one.
#[tokio::test]
async fn korestras_own_sources_need_no_login() {
    let (pg, t, p) = setup().await;
    for provider in [korestra_storage::NOTES_PROVIDER, "upload", "web", "mcp"] {
        add_source(&pg.pool, t, p, provider, provider, None).await;
    }
    let health = collection_health(&pg.pool).await.unwrap();
    for s in &health.sources {
        assert_eq!(s.credentials, "built_in", "{}", s.provider);
        assert_eq!(s.status, SourceStatus::Ok, "{}", s.provider);
    }
    assert_eq!(health.status, SourceStatus::Ok);
}

#[tokio::test]
async fn upstream_retention_gap_is_surfaced_from_stored_error() {
    let (pg, t, p) = setup().await;
    let jira = add_source(
        &pg.pool,
        t,
        p,
        "jira",
        "jira:PLAT",
        Some(format!("{}-keychain://jira", korestra_domain::stored::label()).as_str()),
    )
    .await;
    add_job(
        &pg.pool,
        t,
        p,
        jira,
        "failed",
        Some("retention expired: history beyond provider window"),
    )
    .await;
    let health = collection_health(&pg.pool).await.unwrap();
    assert!(
        health.sources[0].retention_gap,
        "retention gap must be surfaced"
    );
    assert_eq!(health.sources[0].status, SourceStatus::Degraded);
}

/// The project agent reads now; nothing collects in bulk.
/// A source the agent kept items from has no
/// collection job and was shown "not read yet" on Overview while being read.
#[tokio::test]
async fn a_source_the_agent_kept_items_from_is_working_without_a_job() {
    let (pg, t, p) = setup().await;
    let kept = add_source(
        &pg.pool,
        t,
        p,
        "github",
        "octocat",
        Some("env:GITHUB_TOKEN"),
    )
    .await;
    add_source(&pg.pool, t, p, "jira", "PLAT", Some("env:ATLASSIAN_TOKEN")).await;
    sqlx::query(
        "INSERT INTO source_revisions (tenant_id,project_id,source_id,id,native_version,item_ref,
                                       content_hash,observed_timestamp,created_at)
         VALUES ($1,$2,$3,$4,'1','README','h',NOW(),NOW())",
    )
    .bind(*t.as_uuid())
    .bind(*p.as_uuid())
    .bind(*kept.as_uuid())
    .bind(uuid::Uuid::new_v4())
    .execute(&pg.pool)
    .await
    .unwrap();
    let health = collection_health(&pg.pool).await.unwrap();
    let github = health
        .sources
        .iter()
        .find(|s| s.provider == "github")
        .unwrap();
    assert_eq!(github.status, SourceStatus::Ok, "{github:?}");
    assert!(
        github.last_success_at.is_some(),
        "when it last kept: {github:?}"
    );
    let jira = health
        .sources
        .iter()
        .find(|s| s.provider == "jira")
        .unwrap();
    assert_eq!(
        jira.status,
        SourceStatus::Unknown,
        "nothing kept yet: {jira:?}"
    );
}
