// SPDX-License-Identifier: Apache-2.0
use std::path::PathBuf;
use std::process::{Child, Command};
use std::time::Duration;

use korestra_domain::{Component, Project, Slug, TenantId};
use korestra_storage::{PgProjectStore, ProjectStoreError};
use sqlx::PgPool;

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
            return Err("PostgreSQL binaries not found in /usr/lib/postgresql/{18,17}/bin".into());
        };

        let timestamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_nanos();
        let base_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .join("target");
        let dir = base_dir.join(format!("test-pg-{timestamp}"));
        std::fs::create_dir_all(&dir)?;

        // 1. initdb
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

        // 2. Ask the OS for a free port rather than deriving one from the pid:
        //    `54400 + pid % 500` gave one fixed port per process, so two
        //    clusters in the same test binary could not coexist and pids
        //    500 apart collided across binaries.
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

        // Wait for ready
        let mut pool = None;
        for _ in 0..40 {
            tokio::time::sleep(Duration::from_millis(150)).await;
            if let Ok(Some(status)) = child.try_wait() {
                let log = std::fs::read_to_string(&log_path).unwrap_or_default();
                return Err(format!("Postgres exited prematurely with {status}: {log}").into());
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
                return Err(format!("Timeout waiting for postgres on port {port}: {log}").into());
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

#[tokio::test]
async fn pg_project_store_enforces_scoping_uniqueness_and_optimistic_locking() {
    let pg = TempPostgres::start().await.expect("start postgres cluster");

    let store = PgProjectStore::new(pg.pool.clone());
    store.init_schema().await.expect("init schema");

    let tenant_a = TenantId::new();
    let tenant_b = TenantId::new();

    let mut proj1 = Project::new(
        tenant_a,
        "Alpha Service".into(),
        Slug::parse("alpha-service").unwrap(),
        "/home/user/projects/alpha",
        vec!["src/**".into()],
        vec!["target/**".into()],
    )
    .unwrap();

    // 1. Create project
    store.create_project(&proj1).await.expect("create proj1");

    // 2. Duplicate slug in same tenant must fail
    let dup = Project::new(
        tenant_a,
        "Alpha Duplicate".into(),
        Slug::parse("alpha-service").unwrap(),
        "/home/user/projects/alpha-2",
        vec![],
        vec![],
    )
    .unwrap();
    let err = store.create_project(&dup).await.unwrap_err();
    assert_eq!(
        err,
        ProjectStoreError::DuplicateSlug("alpha-service".into())
    );

    // 3. Same slug in DIFFERENT tenant must succeed
    let other_tenant_proj = Project::new(
        tenant_b,
        "Alpha in B".into(),
        Slug::parse("alpha-service").unwrap(),
        "/home/user/projects/alpha-b",
        vec![],
        vec![],
    )
    .unwrap();
    store
        .create_project(&other_tenant_proj)
        .await
        .expect("tenant B alpha");

    // 4. Stable ID survives rename
    let orig_id = proj1.id;
    proj1
        .update_settings(
            1,
            korestra_domain::ProjectSettingsUpdate {
                name: Some("Alpha Renamed".into()),
                slug: Some(Slug::parse("alpha-renamed").unwrap()),
                ..Default::default()
            },
        )
        .unwrap();
    store
        .update_project(&proj1, 1)
        .await
        .expect("update project");

    let fetched = store
        .get_project(tenant_a, orig_id)
        .await
        .unwrap()
        .expect("must exist");
    assert_eq!(fetched.id, orig_id, "Stable ID must survive rename");
    assert_eq!(fetched.name, "Alpha Renamed");
    assert_eq!(fetched.slug.as_str(), "alpha-renamed");
    assert_eq!(fetched.settings_version, 2);

    // 5. Stale settings update rejected
    let stale_err = store.update_project(&proj1, 1).await.unwrap_err();
    assert_eq!(
        stale_err,
        ProjectStoreError::StaleSettingsVersion {
            expected: 1,
            actual: 2
        }
    );

    // 6. Cross-tenant access isolation
    assert!(store
        .get_project(tenant_b, orig_id)
        .await
        .unwrap()
        .is_none());

    // 7. Component creation and listing
    let comp = Component::new(
        tenant_a,
        &proj1,
        "Worker".into(),
        Slug::parse("worker").unwrap(),
        Some("crates/worker"),
    )
    .unwrap();
    store
        .create_component(&comp)
        .await
        .expect("create component");

    // Duplicate component slug in same project fails
    let comp_dup = Component::new(
        tenant_a,
        &proj1,
        "Worker 2".into(),
        Slug::parse("worker").unwrap(),
        Some("crates/worker-2"),
    )
    .unwrap();
    let comp_err = store.create_component(&comp_dup).await.unwrap_err();
    assert_eq!(comp_err, ProjectStoreError::DuplicateSlug("worker".into()));

    let comps = store.list_components(tenant_a, proj1.id).await.unwrap();
    assert_eq!(comps.len(), 1);
    assert_eq!(comps[0].slug.as_str(), "worker");
}
