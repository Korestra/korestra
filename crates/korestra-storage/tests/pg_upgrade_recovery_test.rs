// SPDX-License-Identifier: Apache-2.0
//! Upgrade / power-loss recovery against real PostgreSQL.
//!
//! Acceptance under test: **"upgrade preserves history"**, plus the negative
//! case **"power loss update"**.
//!
//! What makes this more than a restatement of the migration code's own
//! logic: each test seeds data through the schema as installed, then runs a
//! later file over it and reads the original rows back. Migration code that
//! re-applied, skipped or half-applied a file would pass a fresh-install
//! test and fail here. The later file is written by the test, since the
//! schema set has one file today.

use korestra_domain::*;
use korestra_storage::ledger::*;
use korestra_storage::lifecycle::{LifecycleState, ProjectLifecycleService};
use sqlx::PgPool;
use std::path::{Path, PathBuf};

#[path = "pg_retrieval_harness.rs"]
mod harness;
use harness::TempPostgres;

fn migrations_path() -> PathBuf {
    korestra_storage::ledger::migrations_dir()
}

/// A later schema file, as an upgrade would bring: a column on an existing
/// table and a table of its own.
const LATER: &str = "ALTER TABLE claims ADD COLUMN upgrade_probe TEXT;
CREATE TABLE upgrade_probe (id INT PRIMARY KEY);
INSERT INTO upgrade_probe VALUES (1);
";

/// The same file, failing after its first statements: what a process that
/// dies inside it leaves behind.
const LATER_CRASHING: &str = "ALTER TABLE claims ADD COLUMN upgrade_probe TEXT;
CREATE TABLE upgrade_probe (id INT PRIMARY KEY);
SELECT 1 / 0;
";

/// A directory holding this build's schema files and, when given, a second
/// file after them.
fn staged(later: Option<&str>) -> PathBuf {
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let staging = std::env::temp_dir().join(format!(
        "korestra-upgrade-mig-{}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos(),
        COUNTER.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
    ));
    std::fs::create_dir_all(&staging).unwrap();
    let mut last = 0;
    for entry in std::fs::read_dir(migrations_path()).unwrap().flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if korestra_storage::valid_migration_name(&name) {
            let v: u32 = name[1..name.find("__").unwrap()].parse().unwrap();
            last = last.max(v);
            std::fs::copy(entry.path(), staging.join(&name)).unwrap();
        }
    }
    if let Some(sql) = later {
        std::fs::write(
            staging.join(format!("V{}__upgrade_probe.sql", last + 1)),
            sql,
        )
        .unwrap();
    }
    staging
}

async fn apply_staged(pool: &PgPool, dir: &Path) -> Result<Vec<u32>, LedgerError> {
    let applied = apply_migrations(pool, dir).await;
    std::fs::remove_dir_all(dir).ok();
    applied
}

async fn applied_versions(pool: &PgPool) -> Vec<i32> {
    sqlx::query_scalar("SELECT version FROM korestra_schema ORDER BY version")
        .fetch_all(pool)
        .await
        .unwrap()
}

async fn probe_table_exists(pool: &PgPool) -> bool {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM information_schema.tables
                          WHERE table_name = 'upgrade_probe')",
    )
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn seed_claim(pool: &PgPool) -> (TenantId, ProjectId, ClaimId) {
    let store = PgLedgerStore::new(pool.clone());
    let tenant_id = TenantId::new();
    store
        .create_tenant(
            &Tenant::new(
                tenant_id,
                "Upgrade Tenant".into(),
                Slug::parse(&format!("up-{}", &tenant_id.to_string()[..8])).unwrap(),
                None,
                None,
            )
            .unwrap(),
        )
        .await
        .unwrap();
    let project = Project::new(
        tenant_id,
        "Upgrade Project".into(),
        Slug::parse(&format!("up-proj-{}", &ProjectId::new().to_string()[..8])).unwrap(),
        "/srv/upgrade",
        vec![],
        vec![],
    )
    .unwrap();
    // Only the columns every version of the schema has.
    sqlx::query(
        "INSERT INTO projects (tenant_id, id, name, slug, local_path, inclusion_patterns,
                               exclusion_patterns, archived, settings_version, created_at,
                               updated_at)
         VALUES ($1, $2, $3, $4, $5, '[]'::jsonb, '[]'::jsonb, FALSE, 1, NOW(), NOW())",
    )
    .bind(project.tenant_id.as_uuid())
    .bind(project.id.as_uuid())
    .bind(&project.name)
    .bind(project.slug.as_str())
    .bind(&project.local_path)
    .execute(pool)
    .await
    .unwrap();
    let claim_id = ClaimId::new();
    store
        .record_claim(
            &Claim::new(
                tenant_id,
                project.id,
                claim_id,
                1,
                "auth".into(),
                "uses".into(),
                "argon2id".into(),
                Some("decision".into()),
                Some("asserted".into()),
                Some("project".into()),
                Some("approved".into()),
                None,
                None,
                chrono::Utc::now(),
            )
            .unwrap(),
        )
        .await
        .unwrap();
    (tenant_id, project.id, claim_id)
}

#[tokio::test]
async fn upgrading_from_a_prior_schema_preserves_existing_history() {
    let pg = TempPostgres::start().await.expect("postgres");
    let installed = korestra_storage::SUPPORTED_SCHEMA_VERSION;

    // An install at this build's schema, with history and an archived project.
    let first = apply_staged(&pg.pool, &staged(None))
        .await
        .expect("install");
    assert_eq!(first, (1..=installed).collect::<Vec<u32>>());
    let (tenant, project, claim) = seed_claim(&pg.pool).await;
    ProjectLifecycleService::new(pg.pool.clone())
        .archive(tenant, project, "owner", "paused")
        .await
        .unwrap();

    // The upgrade brings one later file.
    let applied = apply_staged(&pg.pool, &staged(Some(LATER)))
        .await
        .expect("upgrade");
    assert_eq!(
        applied,
        vec![installed + 1],
        "exactly the file newer than the installed schema should apply"
    );
    assert!(probe_table_exists(&pg.pool).await);

    // History survived.
    let after = PgLedgerStore::new(pg.pool.clone())
        .get_claim(tenant, project, claim)
        .await
        .unwrap();
    assert!(after.is_some(), "the claim must survive an upgrade");
    assert_eq!(after.unwrap().object_value, "argon2id");

    // The project stays as the owner left it.
    let state = ProjectLifecycleService::new(pg.pool.clone())
        .state(tenant, project)
        .await
        .unwrap();
    assert_eq!(
        state,
        LifecycleState::Archived,
        "an upgrade must not silently reactivate an archived project"
    );
}

#[tokio::test]
async fn an_interrupted_upgrade_resumes_without_losing_or_double_applying() {
    // Negative case "power loss update": the process dies mid-upgrade.
    // Because each file is one transaction, the ledger is either at N or
    // N+1 — never halfway. Re-running must finish the job and must not
    // re-apply anything already recorded.
    let pg = TempPostgres::start().await.expect("postgres");
    let installed = korestra_storage::SUPPORTED_SCHEMA_VERSION;
    apply_staged(&pg.pool, &staged(None))
        .await
        .expect("install");
    let (tenant, project, claim) = seed_claim(&pg.pool).await;

    // The later file dies after its first statements.
    let err = apply_staged(&pg.pool, &staged(Some(LATER_CRASHING)))
        .await
        .expect_err("a failing file must not be recorded");
    assert!(format!("{err:?}").contains("failed executing"), "{err:?}");
    assert_eq!(
        applied_versions(&pg.pool).await.last(),
        Some(&(installed as i32)),
        "the failed file is not recorded"
    );
    assert!(
        !probe_table_exists(&pg.pool).await,
        "a crashed file must leave no half-created table"
    );

    // Restart with the file intact: the migrations resume.
    let first = apply_staged(&pg.pool, &staged(Some(LATER)))
        .await
        .expect("resume");
    assert_eq!(first, vec![installed + 1]);

    // Another restart right afterwards: no double-apply.
    let second = apply_staged(&pg.pool, &staged(Some(LATER)))
        .await
        .expect("idempotent");
    assert!(
        second.is_empty(),
        "a completed file must not re-apply: {second:?}"
    );
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM upgrade_probe")
        .fetch_one(&pg.pool)
        .await
        .unwrap();
    assert_eq!(rows, 1, "the file's rows were written once");

    let after = PgLedgerStore::new(pg.pool.clone())
        .get_claim(tenant, project, claim)
        .await
        .unwrap();
    assert!(after.is_some(), "history survived the interrupted upgrade");
}

#[tokio::test]
async fn a_tampered_migration_file_is_refused_rather_than_applied() {
    // Negative case: an upgrade package whose migration content differs from
    // what was applied here. Accepting it would let the ledger and the
    // recorded schema history diverge silently.
    let pg = TempPostgres::start().await.expect("postgres");
    apply_migrations(&pg.pool, &migrations_path())
        .await
        .expect("baseline");

    sqlx::query("UPDATE korestra_schema SET checksum = $1 WHERE version = 1")
        .bind("0".repeat(64))
        .execute(&pg.pool)
        .await
        .unwrap();

    let err = apply_migrations(&pg.pool, &migrations_path())
        .await
        .expect_err("a checksum mismatch must refuse");
    let msg = format!("{err:?}");
    assert!(
        msg.contains("checksum mismatch"),
        "refusal must name the integrity failure: {msg}"
    );
}
