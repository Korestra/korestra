// SPDX-License-Identifier: Apache-2.0
//! Remediation R4: durable project/component and upload receipt registries
//! against real PostgreSQL 18.
//!
//! Before this change, projects/components/upload receipts lived only in
//! process memory: a restart lost the registry even though content-addressed
//! evidence bytes were durable. These tests construct a FRESH store over the
//! SAME pool (simulating a restart) and assert the records survive and remain
//! tenant/project scoped.

use std::path::PathBuf;
use std::process::{Child, Command};

use chrono::Utc;
use korestra_domain::*;
use korestra_storage::ledger::apply_migrations;
use korestra_storage::uploads::{PgUploadRegistry, UploadReceipt, UploadRegistry};
use korestra_storage::PgProjectStore;
use sqlx::PgPool;
use uuid::Uuid;

struct TempPostgres {
    dir: PathBuf,
    child: Child,
    pub pool: PgPool,
}

impl TempPostgres {
    async fn start() -> Result<Self, Box<dyn std::error::Error>> {
        let pg_bin_dir = if std::path::Path::new("/usr/lib/postgresql/18/bin/initdb").exists() {
            "/usr/lib/postgresql/18/bin"
        } else if std::path::Path::new("/usr/lib/postgresql/17/bin/initdb").exists() {
            "/usr/lib/postgresql/17/bin"
        } else {
            return Err("PostgreSQL binaries not found".into());
        };
        static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let seq = COUNTER.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let timestamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_nanos();
        let base_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .join("target");
        let dir = base_dir.join(format!("test-pg-registry-{timestamp}-{seq}"));
        std::fs::create_dir_all(&dir)?;
        let status = Command::new(format!("{pg_bin_dir}/initdb"))
            .arg("-D")
            .arg(&dir)
            .arg("--auth-local=trust")
            .arg("--auth-host=trust")
            .arg("-U")
            .arg("korestra")
            .output()?;
        if !status.status.success() {
            return Err(
                format!("initdb failed: {}", String::from_utf8_lossy(&status.stderr)).into(),
            );
        }
        // Ask the OS for a free port rather than deriving one from the pid:
        // `BASE + (pid % 100) * 10` collides whenever two concurrent test
        // binaries have pids differing by a multiple of 100.
        let port = {
            let probe = std::net::TcpListener::bind("127.0.0.1:0")?;
            let free = probe.local_addr()?.port();
            drop(probe);
            free
        };
        let log_path = dir.join("pg.log");
        let log_file = std::fs::File::create(&log_path)?;
        let mut child = Command::new(format!("{pg_bin_dir}/postgres"))
            .arg("-D")
            .arg(&dir)
            .arg("-p")
            .arg(port.to_string())
            .arg("-k")
            .arg("/tmp")
            .arg("-h")
            .arg("127.0.0.1")
            .stdout(log_file.try_clone()?)
            .stderr(log_file)
            .spawn()?;
        let url = format!("postgres://korestra@127.0.0.1:{port}/postgres");
        let mut pool = None;
        for _ in 0..40 {
            tokio::time::sleep(std::time::Duration::from_millis(150)).await;
            if let Ok(Some(status)) = child.try_wait() {
                let log = std::fs::read_to_string(&log_path).unwrap_or_default();
                return Err(format!("Postgres exited with {status}: {log}").into());
            }
            if let Ok(p) = PgPool::connect(&url).await {
                if sqlx::query("SELECT 1").execute(&p).await.is_ok() {
                    pool = Some(p);
                    break;
                }
            }
        }
        let pool = match pool {
            Some(p) => p,
            None => {
                let log = std::fs::read_to_string(&log_path).unwrap_or_default();
                return Err(format!("Timeout waiting for postgres: {log}").into());
            }
        };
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

async fn setup() -> (TempPostgres, TenantId) {
    let pg = TempPostgres::start().await.expect("start postgres");
    apply_migrations(&pg.pool, &migrations_path())
        .await
        .expect("migrations");
    let tenant_id = TenantId::new();
    // Projects require a parent tenant row (composite FK).
    sqlx::query(
        "INSERT INTO tenants (id,name,slug,mode,region,policy_version,created_at,updated_at)
         VALUES ($1,'Registry Tenant',$2,'local','local',1,NOW(),NOW())",
    )
    .bind(*tenant_id.as_uuid())
    .bind(format!("reg-{}", &tenant_id.to_string()[..8]))
    .execute(&pg.pool)
    .await
    .unwrap();
    (pg, tenant_id)
}

fn receipt(tenant_id: TenantId, project_id: ProjectId, object_ref: String) -> UploadReceipt {
    UploadReceipt {
        id: Uuid::new_v4(),
        tenant_id,
        project_id,
        source_label: "notes.md".into(),
        declared_media_type: Some("text/markdown".into()),
        detected_format: "markdown".into(),
        raw_sha256: "a".repeat(64),
        raw_len: 128,
        object_ref,
        normalized_sha256: "b".repeat(64),
        normalized_chars: 64,
        segment_count: 2,
        active_content_stripped: false,
        uncertain: true,
        uncertainty_reason: Some("unknown event time".into()),
        decoded_encoding: "utf-8".into(),
        observed_time: Utc::now(),
        event_time: None,
    }
}

#[tokio::test]
async fn projects_and_components_survive_a_restart() {
    let (pg, tenant_id) = setup().await;
    let project = Project::new(
        tenant_id,
        "Durable".into(),
        Slug::parse("durable").unwrap(),
        "/srv/durable",
        vec![],
        vec![],
    )
    .unwrap();
    let project_id = project.id;
    {
        let store = PgProjectStore::new(pg.pool.clone());
        store.create_project(&project).await.unwrap();
        let comp = Component::new(
            tenant_id,
            &project,
            "API".into(),
            Slug::parse("api").unwrap(),
            Some("crates/api"),
        )
        .unwrap();
        store.create_component(&comp).await.unwrap();
    }
    // Fresh store over the same pool = restart.
    let reopened = PgProjectStore::new(pg.pool.clone());
    let fetched = reopened
        .get_project(tenant_id, project_id)
        .await
        .unwrap()
        .expect("project must survive restart");
    assert_eq!(fetched.slug.as_str(), "durable");
    let comps = reopened
        .list_components(tenant_id, project_id)
        .await
        .unwrap();
    assert_eq!(comps.len(), 1);
    // Cross-tenant read must not see it.
    assert!(reopened
        .get_project(TenantId::new(), project_id)
        .await
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn upload_receipts_survive_a_restart_and_are_scoped() {
    let (pg, tenant_id) = setup().await;
    // Parent project (composite FK).
    let project = Project::new(
        tenant_id,
        "Receipts".into(),
        Slug::parse("receipts").unwrap(),
        "/srv/receipts",
        vec![],
        vec![],
    )
    .unwrap();
    let project_id = project.id;
    PgProjectStore::new(pg.pool.clone())
        .create_project(&project)
        .await
        .unwrap();

    let object_ref = format!(
        "{label}-obj://sha256/{}",
        "c".repeat(64),
        label = korestra_domain::stored::label()
    );
    let r = receipt(tenant_id, project_id, object_ref.clone());
    let r_id = r.id;
    {
        let reg = PgUploadRegistry::new(pg.pool.clone());
        reg.record(r).await.unwrap();
    }
    let reopened = PgUploadRegistry::new(pg.pool.clone());
    let got = reopened
        .get(tenant_id, project_id, r_id)
        .await
        .expect("receipt must survive restart");
    assert_eq!(got.object_ref, object_ref);
    assert!(got.uncertain);
    assert_eq!(
        got.uncertainty_reason.as_deref(),
        Some("unknown event time")
    );

    // Cross-tenant/project lookups fail closed.
    assert!(matches!(
        reopened.get(TenantId::new(), project_id, r_id).await,
        Err(korestra_storage::UploadStoreError::NotFound)
    ));
    assert!(reopened
        .list(TenantId::new(), project_id)
        .await
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn duplicate_object_for_same_project_is_refused() {
    let (pg, tenant_id) = setup().await;
    let project = Project::new(
        tenant_id,
        "Dup".into(),
        Slug::parse("dup").unwrap(),
        "/srv/dup",
        vec![],
        vec![],
    )
    .unwrap();
    let project_id = project.id;
    PgProjectStore::new(pg.pool.clone())
        .create_project(&project)
        .await
        .unwrap();
    let reg = PgUploadRegistry::new(pg.pool.clone());
    let obj = format!(
        "{label}-obj://sha256/{}",
        "d".repeat(64),
        label = korestra_domain::stored::label()
    );
    reg.record(receipt(tenant_id, project_id, obj.clone()))
        .await
        .unwrap();
    let err = reg
        .record(receipt(tenant_id, project_id, obj))
        .await
        .unwrap_err();
    assert!(matches!(
        err,
        korestra_storage::UploadStoreError::DuplicateObject(_)
    ));
}

/// An upload read again: the new
/// reading replaces the old one; the bytes, their hash and the evidence
/// object stay as uploaded; another tenant cannot touch it.
#[tokio::test]
async fn an_upload_read_again_keeps_its_bytes_and_takes_the_new_reading() {
    let (pg, tenant_id) = setup().await;
    let project = Project::new(
        tenant_id,
        "Reread".into(),
        Slug::parse("reread").unwrap(),
        "/srv/reread",
        vec![],
        vec![],
    )
    .unwrap();
    let project_id = project.id;
    PgProjectStore::new(pg.pool.clone())
        .create_project(&project)
        .await
        .unwrap();
    let reg = PgUploadRegistry::new(pg.pool.clone());
    let obj = format!(
        "{label}-obj://sha256/{}",
        "e".repeat(64),
        label = korestra_domain::stored::label()
    );
    let mut r = receipt(tenant_id, project_id, obj.clone());
    r.normalized_chars = 0;
    r.uncertainty_reason = Some("no text extracted: no reader is configured".into());
    reg.record(r.clone()).await.unwrap();

    let mut read = r.clone();
    read.normalized_sha256 = "f".repeat(64);
    read.normalized_chars = 120;
    read.uncertainty_reason = Some("OCR text made by the configured reader".into());
    read.raw_sha256 = "0".repeat(64);
    read.object_ref = format!(
        "{}-obj://sha256/elsewhere",
        korestra_domain::stored::label()
    );
    reg.read_again(&read).await.unwrap();
    let got = reg.get(tenant_id, project_id, r.id).await.unwrap();
    assert_eq!(got.normalized_chars, 120);
    assert_eq!(got.normalized_sha256, "f".repeat(64));
    assert_eq!(
        got.uncertainty_reason.as_deref(),
        Some("OCR text made by the configured reader")
    );
    assert_eq!(got.raw_sha256, r.raw_sha256, "bytes' hash unchanged");
    assert_eq!(got.object_ref, obj, "evidence object unchanged");

    let mut other = read.clone();
    other.tenant_id = TenantId::new();
    assert!(matches!(
        reg.read_again(&other).await,
        Err(korestra_storage::UploadStoreError::NotFound)
    ));
}
