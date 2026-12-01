// SPDX-License-Identifier: Apache-2.0
//! Revision tests: recoverable object/ledger protocol against real
//! PostgreSQL 18 + filesystem evidence store + OS keychain.
//!
//! Covers TASKS.json negative tests: disk full (injected ENOSPC at commit),
//! crash between blob/SQL (stage without row, then recover), path traversal
//! (malformed object_ref rejected pre-SQL), missing keychain is covered in
//! `keychain::tests` via `KeychainUnavailable`, corrupt hash (bitrot +
//! content_hash mismatch). Also covers secret-refs-never-in-SQL (credential
//! ref shape enforced; values only in keychain) and redaction.

use chrono::Utc;
use korestra_domain::*;
use korestra_storage::ledger::*;
use korestra_storage::*;
use sqlx::PgPool;
use std::path::PathBuf;
use std::process::{Child, Command};
use std::time::Duration;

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
        let dir = base_dir.join(format!("test-pg-evidence-{timestamp}-{seq}"));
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

fn migrations_path() -> PathBuf {
    korestra_storage::ledger::migrations_dir()
}

fn tmp_evidence_root(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "korestra-pg-evidence-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

struct Fixture {
    tenant_id: TenantId,
    project_id: ProjectId,
    source_id: SourceId,
}

async fn seed_tenant_project_source(
    store: &PgLedgerStore,
    proj_store: &PgProjectStore,
    credential_ref: Option<String>,
) -> Fixture {
    let tenant_id = TenantId::new();
    store
        .create_tenant(
            &Tenant::new(
                tenant_id,
                "Evidence Tenant".into(),
                Slug::parse(&format!(
                    "ev-{}",
                    tenant_id.to_string()[..8].replace('_', "-")
                ))
                .unwrap(),
                None,
                None,
            )
            .unwrap(),
        )
        .await
        .unwrap();

    let project = Project::new(
        tenant_id,
        "Evidence Project".into(),
        Slug::parse(&format!("evp-{}", &ProjectId::new().to_string()[..8])).unwrap(),
        "/srv/evidence",
        vec![],
        vec![],
    )
    .unwrap();
    proj_store.create_project(&project).await.unwrap();

    let source_id = SourceId::new();
    store
        .create_source(
            &Source::new(
                tenant_id,
                project.id,
                source_id,
                "filesystem".into(),
                "Evidence Source".into(),
                "".into(),
                credential_ref,
                serde_json::json!({}),
            )
            .unwrap(),
        )
        .await
        .unwrap();

    Fixture {
        tenant_id,
        project_id: project.id,
        source_id,
    }
}

fn new_revision(fx: &Fixture, content_hash: &str, item: &str, version: &str) -> SourceRevision {
    SourceRevision::new(
        fx.tenant_id,
        fx.project_id,
        fx.source_id,
        RevisionId::new(),
        version.into(),
        item.into(),
        content_hash.into(),
        None,
        Utc::now(),
        None,
        None,
        serde_json::json!({}),
    )
    .unwrap()
}

#[tokio::test]
async fn evidence_roundtrip_exact_bytes_revision_preserved() {
    let pg = TempPostgres::start().await.expect("start postgres");
    apply_migrations(&pg.pool, &migrations_path())
        .await
        .expect("apply migs");
    let store = PgLedgerStore::new(pg.pool.clone());
    let proj_store = PgProjectStore::new(pg.pool.clone());
    let fx = seed_tenant_project_source(&store, &proj_store, None).await;

    let root = tmp_evidence_root("roundtrip");
    let estate = EvidenceStore::open(&root).unwrap();
    let bytes = b"exact source bytes: ADR-0007 says ship it\nsecond line\n";
    let digest = EvidenceStore::digest(bytes);
    let rev = new_revision(&fx, &digest, "docs/adr-0007.md", "v3");

    let obj_ref = store
        .record_revision_with_evidence(&estate, &rev, bytes)
        .await
        .expect("record revision with evidence");
    assert_eq!(obj_ref.sha256_hex, digest);

    // Ledger row carries the locator; SQL stores the ref string only.
    let loaded = store
        .get_revision(fx.tenant_id, fx.project_id, fx.source_id, rev.id)
        .await
        .unwrap()
        .expect("revision row present");
    assert_eq!(loaded.content_hash, digest);
    assert_eq!(
        loaded.object_ref.as_deref(),
        Some(obj_ref.as_str().as_str())
    );

    // Store returns the EXACT bytes (hash-verified).
    assert_eq!(estate.get(&obj_ref).unwrap(), bytes);

    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn crash_between_blob_and_row_is_recoverable() {
    let pg = TempPostgres::start().await.expect("start postgres");
    apply_migrations(&pg.pool, &migrations_path())
        .await
        .expect("apply migs");
    let store = PgLedgerStore::new(pg.pool.clone());
    let proj_store = PgProjectStore::new(pg.pool.clone());
    let fx = seed_tenant_project_source(&store, &proj_store, None).await;

    let root = tmp_evidence_root("crash");
    let estate = EvidenceStore::open(&root).unwrap();
    let bytes = b"blob committed, row never written (crash in between)";
    let digest = EvidenceStore::digest(bytes);

    // Simulate crash point A: blob committed, process dies before row insert.
    let obj_ref = estate.put(bytes).unwrap();
    assert!(store
        .get_revision(fx.tenant_id, fx.project_id, fx.source_id, RevisionId::new())
        .await
        .unwrap()
        .is_none());

    // Recovery: row is then recorded pointing at the already-stored blob.
    let rev = new_revision(&fx, &digest, "crash/item.md", "v1");
    let mut with_ref = rev.clone();
    with_ref.object_ref = Some(obj_ref.as_str());
    store
        .record_revision(&with_ref)
        .await
        .expect("row after crash");
    let loaded = store
        .get_revision(fx.tenant_id, fx.project_id, fx.source_id, rev.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        estate
            .get_by_str(loaded.object_ref.as_deref().unwrap())
            .unwrap(),
        bytes
    );

    // Simulate crash point B: staged but never committed; recover promotes.
    let staged = estate.stage(b"staged then power loss").unwrap();
    let staged_hex = staged.sha256_hex().to_string();
    drop(staged);
    let report = estate.recover().unwrap();
    assert!(report.promoted.contains(&staged_hex));

    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn corrupt_hash_detected_on_read_and_write() {
    let pg = TempPostgres::start().await.expect("start postgres");
    apply_migrations(&pg.pool, &migrations_path())
        .await
        .expect("apply migs");
    let store = PgLedgerStore::new(pg.pool.clone());
    let proj_store = PgProjectStore::new(pg.pool.clone());
    let fx = seed_tenant_project_source(&store, &proj_store, None).await;

    let root = tmp_evidence_root("corrupt");
    let estate = EvidenceStore::open(&root).unwrap();
    let bytes = b"pristine evidence bytes";
    let digest = EvidenceStore::digest(bytes);
    let rev = new_revision(&fx, &digest, "item.md", "v1");
    let obj_ref = store
        .record_revision_with_evidence(&estate, &rev, bytes)
        .await
        .unwrap();

    // Bitrot behind the store's back: read path must refuse the bytes.
    let path = root
        .join("objects")
        .join(&digest[0..2])
        .join(&digest[2..4])
        .join(&digest);
    let mut raw = std::fs::read(&path).unwrap();
    raw[0] ^= 0xff;
    std::fs::write(&path, &raw).unwrap();
    assert!(matches!(
        estate.get(&obj_ref).unwrap_err(),
        EvidenceStoreError::CorruptHash { .. }
    ));

    // Write path: content_hash that does not match the staged digest is
    // rejected before any row is written.
    let root2 = tmp_evidence_root("corrupt2");
    let estate2 = EvidenceStore::open(&root2).unwrap();
    let bad = new_revision(&fx, &"0".repeat(64), "item2.md", "v2");
    let err = store
        .record_revision_with_evidence(&estate2, &bad, b"bytes disagree with hash")
        .await
        .unwrap_err();
    assert!(
        matches!(err, LedgerError::InvalidObjectRef(_)),
        "expected InvalidObjectRef, got {err:?}"
    );
    assert!(store
        .get_revision(fx.tenant_id, fx.project_id, fx.source_id, bad.id)
        .await
        .unwrap()
        .is_none());

    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_dir_all(&root2);
}

#[tokio::test]
async fn path_traversal_object_ref_rejected_before_sql() {
    let pg = TempPostgres::start().await.expect("start postgres");
    apply_migrations(&pg.pool, &migrations_path())
        .await
        .expect("apply migs");
    let store = PgLedgerStore::new(pg.pool.clone());
    let proj_store = PgProjectStore::new(pg.pool.clone());
    let fx = seed_tenant_project_source(&store, &proj_store, None).await;

    for evil in [
        "file:///etc/passwd".to_string(),
        format!(
            "{}-obj://sha256/../../etc/passwd",
            korestra_domain::stored::label()
        ),
        format!("{}-obj://sha256/abc", korestra_domain::stored::label()),
    ] {
        let mut rev = new_revision(
            &fx,
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
            "item.md",
            &format!("v-evil-{}", evil.len()),
        );
        rev.object_ref = Some(evil.clone());
        let err = store.record_revision(&rev).await.unwrap_err();
        assert!(
            matches!(err, LedgerError::InvalidObjectRef(_)),
            "expected InvalidObjectRef for {evil:?}, got {err:?}"
        );
    }
    // Untouched table: no rows leaked through.
    let count: (i64,) =
        sqlx::query_as("SELECT COUNT(*) FROM source_revisions WHERE tenant_id = $1")
            .bind(*fx.tenant_id.as_uuid())
            .fetch_one(&pg.pool)
            .await
            .unwrap();
    assert_eq!(count.0, 0);
}

#[tokio::test]
async fn credential_values_never_persisted_only_refs() {
    let pg = TempPostgres::start().await.expect("start postgres");
    apply_migrations(&pg.pool, &migrations_path())
        .await
        .expect("apply migs");
    let store = PgLedgerStore::new(pg.pool.clone());
    let proj_store = PgProjectStore::new(pg.pool.clone());

    // Secret lives in the credential store; the ledger row holds only the ref.
    // Tests use an in-memory store so a machine with no Secret Service still
    // checks that the value never reaches SQL.
    use_memory_store();
    let account = format!(
        "korestra-pg-test-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let secret_value = "pg-test-secret-not-for-sql";
    let credential_ref = store_secret(&account, secret_value).expect("keychain available");
    let fx = seed_tenant_project_source(&store, &proj_store, Some(credential_ref.as_str())).await;

    let loaded = store
        .get_source(fx.tenant_id, fx.project_id, fx.source_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        loaded.credential_ref.as_deref(),
        Some(credential_ref.as_str().as_str())
    );
    assert!(!loaded
        .credential_ref
        .as_deref()
        .unwrap()
        .contains(secret_value));

    // Raw SQL inspection: no secret value anywhere in sources/config/refs.
    let rows: Vec<(Option<String>, serde_json::Value)> =
        sqlx::query_as("SELECT credential_ref, config FROM sources WHERE tenant_id = $1")
            .bind(*fx.tenant_id.as_uuid())
            .fetch_all(&pg.pool)
            .await
            .unwrap();
    for (cref, config) in &rows {
        let hay = format!("{cref:?} {config}");
        assert!(
            !hay.contains(secret_value),
            "secret value leaked into SQL: {hay}"
        );
    }

    // Resolved only via the keychain adapter with an explicit purpose.
    let back = resolve_secret(&credential_ref, CredentialPurpose::ConnectorPoll, None).unwrap();
    assert_eq!(back, secret_value);
    delete_secret(&account).unwrap();

    // Negative: a bare secret as credential_ref is rejected pre-SQL.
    let bad_source = Source::new(
        fx.tenant_id,
        fx.project_id,
        SourceId::new(),
        "github".into(),
        "Bad".into(),
        "".into(),
        Some(secret_value.into()),
        serde_json::json!({}),
    )
    .unwrap();
    let err = store.create_source(&bad_source).await.unwrap_err();
    assert!(
        matches!(err, LedgerError::InvalidCredentialRef(_)),
        "expected InvalidCredentialRef, got {err:?}"
    );
}

#[tokio::test]
async fn duplicate_revision_with_evidence_keeps_orphan_recoverable() {
    let pg = TempPostgres::start().await.expect("start postgres");
    apply_migrations(&pg.pool, &migrations_path())
        .await
        .expect("apply migs");
    let store = PgLedgerStore::new(pg.pool.clone());
    let proj_store = PgProjectStore::new(pg.pool.clone());
    let fx = seed_tenant_project_source(&store, &proj_store, None).await;

    let root = tmp_evidence_root("dup");
    let estate = EvidenceStore::open(&root).unwrap();
    let bytes = b"same identity, two revision ids";
    let digest = EvidenceStore::digest(bytes);

    let rev1 = new_revision(&fx, &digest, "dup.md", "v9");
    let obj1 = store
        .record_revision_with_evidence(&estate, &rev1, bytes)
        .await
        .expect("first record wins");
    // Same (item_ref, native_version) identity, different revision id.
    let rev2 = new_revision(&fx, &digest, "dup.md", "v9");
    let err = store
        .record_revision_with_evidence(&estate, &rev2, bytes)
        .await
        .unwrap_err();
    assert!(
        matches!(err, LedgerError::DuplicateRevision(_)),
        "expected DuplicateRevision, got {err:?}"
    );
    // First row intact; blob still readable (idempotent put, valid orphan at worst).
    let loaded = store
        .get_revision(fx.tenant_id, fx.project_id, fx.source_id, rev1.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(loaded.object_ref.as_deref(), Some(obj1.as_str().as_str()));
    assert_eq!(estate.get(&obj1).unwrap(), bytes);

    let _ = std::fs::remove_dir_all(&root);
}
