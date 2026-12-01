// SPDX-License-Identifier: Apache-2.0
use std::path::PathBuf;
use std::process::{Child, Command};
use std::time::Duration;

use chrono::Utc;
use korestra_domain::*;
use korestra_storage::ledger::*;
use korestra_storage::*;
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
        let dir = base_dir.join(format!("test-pg-ledger-{timestamp}-{seq}"));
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

#[tokio::test]
async fn test_fresh_schema_migrations() {
    let pg = TempPostgres::start().await.expect("start postgres");
    let mig_dir = migrations_path();

    // 1. Audit the migrations directory: contiguous versions 1..=SUPPORTED.
    //
    // Pinned against `SUPPORTED_SCHEMA_VERSION` rather than a literal list:
    // the two must move together. A migration added without bumping the
    // supported version produces archives the restore path refuses, which is
    // exactly the failure this assertion should catch.
    let expected: Vec<u32> = (1..=korestra_storage::SUPPORTED_SCHEMA_VERSION).collect();
    let audited = audit_migrations_dir(&mig_dir).expect("audit migrations dir");
    assert_eq!(audited, expected);
    assert_eq!(
        korestra_storage::ledger::KORESTRA_SCHEMA.supported(),
        korestra_storage::SUPPORTED_SCHEMA_VERSION,
        "the embedded schema set and the files on disk must agree"
    );

    // 2. Fresh migration: apply all migrations on a fresh database.
    let applied = apply_migrations(&pg.pool, &mig_dir)
        .await
        .expect("fresh migration");
    assert_eq!(applied, expected);
    assert!(korestra_storage::ledger::schema_current(&pg.pool)
        .await
        .expect("schema versions"));

    // Idempotency: re-running returns an empty vec (already applied).
    let re_applied = apply_migrations(&pg.pool, &mig_dir)
        .await
        .expect("re-run migrations");
    assert!(re_applied.is_empty());
}

#[tokio::test]
async fn test_ledger_entity_creation_and_retrieval() {
    let pg = TempPostgres::start().await.expect("start postgres");
    let mig_dir = migrations_path();
    apply_migrations(&pg.pool, &mig_dir)
        .await
        .expect("apply migs");

    let store = PgLedgerStore::new(pg.pool.clone());
    let proj_store = PgProjectStore::new(pg.pool.clone());

    let tenant_id = TenantId::new();
    let tenant = Tenant::new(
        tenant_id,
        "Acme Corp".into(),
        Slug::parse("acme-corp").unwrap(),
        Some("local".into()),
        Some("local".into()),
    )
    .unwrap();
    store.create_tenant(&tenant).await.expect("create tenant");

    let loaded_tenant = store
        .get_tenant(tenant_id)
        .await
        .unwrap()
        .expect("get tenant");
    assert_eq!(loaded_tenant.name, "Acme Corp");
    assert_eq!(loaded_tenant.slug.as_str(), "acme-corp");

    let principal_id = PrincipalId::new();
    let principal = Principal::new(
        tenant_id,
        principal_id,
        "local:pri".into(),
        Some("owner".into()),
        Some("active".into()),
    )
    .unwrap();
    store
        .create_principal(&principal)
        .await
        .expect("create principal");

    let loaded_principal = store
        .get_principal(tenant_id, principal_id)
        .await
        .unwrap()
        .expect("get principal");
    assert_eq!(loaded_principal.identity_ref, "local:pri");

    let project = Project::new(
        tenant_id,
        "Alpha Service".into(),
        Slug::parse("alpha-service").unwrap(),
        "/home/user/projects/alpha",
        vec![],
        vec![],
    )
    .unwrap();
    proj_store
        .create_project(&project)
        .await
        .expect("create project");

    let source_id = SourceId::new();
    let source = Source::new(
        tenant_id,
        project.id,
        source_id,
        "filesystem".into(),
        "Repo Code".into(),
        "".into(),
        None,
        serde_json::json!({ "root": "/home/user/projects/alpha" }),
    )
    .unwrap();
    store.create_source(&source).await.expect("create source");

    let loaded_source = store
        .get_source(tenant_id, project.id, source_id)
        .await
        .unwrap()
        .expect("get source");
    assert_eq!(loaded_source.name, "Repo Code");

    let rev_id = RevisionId::new();
    let observed = Utc::now();
    // Object_ref is a content-addressed locator; content_hash MUST
    // equal the object digest. Use the canonical empty-bytes digest here
    // (no evidence store in this legacy-path test).
    let empty_digest = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
    let revision = SourceRevision::new(
        tenant_id,
        project.id,
        source_id,
        rev_id,
        "git:9f3a12".into(),
        "src/main.rs".into(),
        empty_digest.into(),
        Some(observed),
        observed,
        None,
        Some(format!(
            "{label}-obj://sha256/{empty_digest}",
            label = korestra_domain::stored::label()
        )),
        serde_json::json!({ "lines": 42 }),
    )
    .unwrap();
    store
        .record_revision(&revision)
        .await
        .expect("record revision");

    let loaded_rev = store
        .get_revision(tenant_id, project.id, source_id, rev_id)
        .await
        .unwrap()
        .expect("get revision");
    assert_eq!(loaded_rev.native_version, "git:9f3a12");
    assert_eq!(loaded_rev.item_ref, "src/main.rs");

    let claim_id = ClaimId::new();
    let claim = Claim::new(
        tenant_id,
        project.id,
        claim_id,
        1,
        "AuthModule".into(),
        "uses".into(),
        "argon2id".into(),
        Some("assertion".into()),
        Some("asserted".into()),
        Some("project".into()),
        Some("draft".into()),
        None,
        None,
        observed,
    )
    .unwrap();
    store.record_claim(&claim).await.expect("record claim");

    let loaded_claim = store
        .get_claim(tenant_id, project.id, claim_id)
        .await
        .unwrap()
        .expect("get claim");
    assert_eq!(loaded_claim.subject, "AuthModule");

    let evidence = EvidenceLink::new(
        tenant_id,
        project.id,
        claim_id,
        source_id,
        rev_id,
        "src/main.rs:12-25".into(),
        "use argon2::Argon2;".into(),
        Some("supports".into()),
    )
    .unwrap();
    store
        .create_evidence_link(&evidence)
        .await
        .expect("create evidence link");

    let prop_id = ProposalId::new();
    let proposal = Proposal::new(
        tenant_id,
        project.id,
        prop_id,
        "Adopt Argon2id".into(),
        "Evidence from src/main.rs confirms argon2".into(),
        principal_id,
    )
    .unwrap();
    store
        .submit_proposal(&proposal)
        .await
        .expect("submit proposal");

    let loaded_prop = store
        .get_proposal(tenant_id, project.id, prop_id)
        .await
        .unwrap()
        .expect("get proposal");
    assert_eq!(loaded_prop.title, "Adopt Argon2id");
    assert_eq!(loaded_prop.status, "open");
    assert_eq!(loaded_prop.proposal_version, 1);
}

#[tokio::test]
async fn test_negative_cross_tenant_foreign_key() {
    let pg = TempPostgres::start().await.expect("start postgres");
    let mig_dir = migrations_path();
    apply_migrations(&pg.pool, &mig_dir)
        .await
        .expect("apply migs");

    let store = PgLedgerStore::new(pg.pool.clone());
    let proj_store = PgProjectStore::new(pg.pool.clone());

    let tenant_a = TenantId::new();
    let tenant_b = TenantId::new();

    store
        .create_tenant(
            &Tenant::new(
                tenant_a,
                "Tenant A".into(),
                Slug::parse("tenant-a").unwrap(),
                None,
                None,
            )
            .unwrap(),
        )
        .await
        .unwrap();
    store
        .create_tenant(
            &Tenant::new(
                tenant_b,
                "Tenant B".into(),
                Slug::parse("tenant-b").unwrap(),
                None,
                None,
            )
            .unwrap(),
        )
        .await
        .unwrap();

    let project_a = Project::new(
        tenant_a,
        "Project A".into(),
        Slug::parse("project-a").unwrap(),
        "/srv/a",
        vec![],
        vec![],
    )
    .unwrap();
    proj_store.create_project(&project_a).await.unwrap();

    // Negative Test 1: Try to insert Source referencing tenant B and project A (cross-tenant FK)
    let source_bad = Source::new(
        tenant_b, // mismatched tenant!
        project_a.id,
        SourceId::new(),
        "filesystem".into(),
        "Cross Source".into(),
        "".into(),
        None,
        serde_json::json!({}),
    )
    .unwrap();
    let err = store.create_source(&source_bad).await.unwrap_err();
    assert!(
        matches!(err, LedgerError::ForeignKeyViolation(_)),
        "Expected ForeignKeyViolation, got: {err:?}"
    );

    // Negative Test 2: Try to insert Claim referencing tenant B and project A
    let claim_bad = Claim::new(
        tenant_b, // mismatched tenant!
        project_a.id,
        ClaimId::new(),
        1,
        "CrossClaim".into(),
        "violates".into(),
        "isolation".into(),
        None,
        None,
        None,
        None,
        None,
        None,
        Utc::now(),
    )
    .unwrap();
    let err = store.record_claim(&claim_bad).await.unwrap_err();
    assert!(
        matches!(err, LedgerError::ForeignKeyViolation(_)),
        "Expected ForeignKeyViolation, got: {err:?}"
    );
}

#[tokio::test]
async fn test_negative_duplicate_revision() {
    let pg = TempPostgres::start().await.expect("start postgres");
    let mig_dir = migrations_path();
    apply_migrations(&pg.pool, &mig_dir)
        .await
        .expect("apply migs");

    let store = PgLedgerStore::new(pg.pool.clone());
    let proj_store = PgProjectStore::new(pg.pool.clone());

    let tenant_id = TenantId::new();
    store
        .create_tenant(
            &Tenant::new(
                tenant_id,
                "Tenant".into(),
                Slug::parse("tenant-dup").unwrap(),
                None,
                None,
            )
            .unwrap(),
        )
        .await
        .unwrap();

    let project = Project::new(
        tenant_id,
        "Project Dup".into(),
        Slug::parse("project-dup").unwrap(),
        "/srv/dup",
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
                "git".into(),
                "Git Repo".into(),
                "".into(),
                None,
                serde_json::json!({}),
            )
            .unwrap(),
        )
        .await
        .unwrap();

    let observed = Utc::now();
    let rev1 = SourceRevision::new(
        tenant_id,
        project.id,
        source_id,
        RevisionId::new(),
        "commit-123".into(),
        "src/lib.rs".into(),
        "hash-abc".into(),
        Some(observed),
        observed,
        None,
        None,
        serde_json::json!({}),
    )
    .unwrap();
    store.record_revision(&rev1).await.expect("record rev1");

    // Negative Test: Insert revision with IDENTICAL (tenant_id, project_id, source_id, item_ref, native_version)
    let rev2_dup = SourceRevision::new(
        tenant_id,
        project.id,
        source_id,
        RevisionId::new(), // different revision UUID, but same identity tuple
        "commit-123".into(),
        "src/lib.rs".into(),
        "hash-xyz".into(),
        Some(observed),
        observed,
        None,
        None,
        serde_json::json!({}),
    )
    .unwrap();

    let err = store.record_revision(&rev2_dup).await.unwrap_err();
    assert!(
        matches!(err, LedgerError::DuplicateRevision(_)),
        "Expected DuplicateRevision, got: {err:?}"
    );
}

#[tokio::test]
async fn test_transactional_unit_of_work_and_partial_rollback() {
    let pg = TempPostgres::start().await.expect("start postgres");
    let mig_dir = migrations_path();
    apply_migrations(&pg.pool, &mig_dir)
        .await
        .expect("apply migs");

    let store = PgLedgerStore::new(pg.pool.clone());
    let proj_store = PgProjectStore::new(pg.pool.clone());

    let tenant_id = TenantId::new();
    store
        .create_tenant(
            &Tenant::new(
                tenant_id,
                "Tenant Tx".into(),
                Slug::parse("tenant-tx").unwrap(),
                None,
                None,
            )
            .unwrap(),
        )
        .await
        .unwrap();

    let principal_id = PrincipalId::new();
    store
        .create_principal(
            &Principal::new(tenant_id, principal_id, "local:reviewer".into(), None, None).unwrap(),
        )
        .await
        .unwrap();

    let project = Project::new(
        tenant_id,
        "Project Tx".into(),
        Slug::parse("project-tx").unwrap(),
        "/srv/tx",
        vec![],
        vec![],
    )
    .unwrap();
    proj_store.create_project(&project).await.unwrap();

    let prop_id = ProposalId::new();
    let proposal = Proposal::new(
        tenant_id,
        project.id,
        prop_id,
        "Proposal 1".into(),
        "Initial description".into(),
        principal_id,
    )
    .unwrap();
    store.submit_proposal(&proposal).await.unwrap();

    // Positive Transactional Unit-of-Work
    let decision = ReviewDecision::new(
        tenant_id,
        project.id,
        prop_id,
        DecisionId::new(),
        1, // matches current proposal_version
        principal_id,
        "approve".into(),
        "Approved after architecture review".into(),
        Utc::now(),
    )
    .unwrap();

    let outbox_entry = LedgerOutboxEntry::new(
        tenant_id,
        project.id,
        "proposal.approved".into(),
        serde_json::json!({ "proposal_id": prop_id.to_string() }),
    )
    .unwrap();

    store
        .execute_review_transaction(&decision, "approved", Some(&outbox_entry))
        .await
        .expect("execute review transaction");

    // Verify atomic state changes
    let updated_prop = store
        .get_proposal(tenant_id, project.id, prop_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(updated_prop.status, "approved");
    assert_eq!(updated_prop.proposal_version, 2);

    // Verify outbox record exists
    let outbox_row = sqlx::query(
        "SELECT event_type, published FROM ledger_outbox WHERE tenant_id = $1 AND id = $2",
    )
    .bind(*tenant_id.as_uuid())
    .bind(outbox_entry.id)
    .fetch_one(&pg.pool)
    .await
    .expect("fetch outbox");
    let evt: String = sqlx::Row::try_get(&outbox_row, "event_type").unwrap();
    let publ: bool = sqlx::Row::try_get(&outbox_row, "published").unwrap();
    assert_eq!(evt, "proposal.approved");
    assert!(!publ);

    // Negative Test: Stale proposal version rejection
    let stale_decision = ReviewDecision::new(
        tenant_id,
        project.id,
        prop_id,
        DecisionId::new(),
        1, // stale! Version is now 2
        principal_id,
        "reject".into(),
        "Late rejection".into(),
        Utc::now(),
    )
    .unwrap();

    let stale_err = store
        .execute_review_transaction(&stale_decision, "rejected", None)
        .await
        .unwrap_err();
    assert_eq!(
        stale_err,
        LedgerError::StaleProposalVersion {
            expected: 1,
            actual: 2
        }
    );

    // Negative Test: Partial transaction rollback
    // Begin transaction, insert proposal, fail with duplicate id or rollback, confirm nothing persisted
    let doomed_prop_id = ProposalId::new();
    let mut tx = pg.pool.begin().await.unwrap();
    sqlx::query(
        "INSERT INTO proposals (tenant_id, project_id, id, proposal_version, title, description, status, owner_id, created_at, updated_at) VALUES ($1, $2, $3, 1, 'Doomed', 'desc', 'open', $4, NOW(), NOW())"
    )
    .bind(*tenant_id.as_uuid())
    .bind(*project.id.as_uuid())
    .bind(*doomed_prop_id.as_uuid())
    .bind(*principal_id.as_uuid())
    .execute(&mut *tx)
    .await
    .unwrap();

    // Explicit rollback
    tx.rollback().await.unwrap();

    // Verify doomed proposal does not exist
    let lookup = store
        .get_proposal(tenant_id, project.id, doomed_prop_id)
        .await
        .unwrap();
    assert!(lookup.is_none(), "Rolled back proposal must not persist!");
}

#[tokio::test]
async fn test_negative_unknown_timestamp_and_model_invariants() {
    // 1. Revision rejects empty / whitespace fields
    let empty_ver = SourceRevision::new(
        TenantId::new(),
        ProjectId::new(),
        SourceId::new(),
        RevisionId::new(),
        "   ".into(),
        "item".into(),
        "hash".into(),
        None,
        Utc::now(),
        None,
        None,
        serde_json::json!({}),
    );
    assert!(empty_ver.is_err());

    // 2. Proposal rejects empty title
    let empty_prop = Proposal::new(
        TenantId::new(),
        ProjectId::new(),
        ProposalId::new(),
        "".into(),
        "desc".into(),
        PrincipalId::new(),
    );
    assert_eq!(
        empty_prop.unwrap_err(),
        LedgerModelError::EmptyField("title")
    );

    // 3. Review decision rejects unknown action
    let bad_action = ReviewDecision::new(
        TenantId::new(),
        ProjectId::new(),
        ProposalId::new(),
        DecisionId::new(),
        1,
        PrincipalId::new(),
        "teleport".into(),
        "rationale".into(),
        Utc::now(),
    );
    assert!(matches!(
        bad_action.unwrap_err(),
        LedgerModelError::InvalidAction(_)
    ));
}

#[tokio::test]
async fn test_negative_concurrency_and_database_lock() {
    let pg = TempPostgres::start().await.expect("start postgres");
    let mig_dir = migrations_path();
    apply_migrations(&pg.pool, &mig_dir)
        .await
        .expect("apply migs");

    let store = std::sync::Arc::new(PgLedgerStore::new(pg.pool.clone()));
    let proj_store = PgProjectStore::new(pg.pool.clone());

    let tenant_id = TenantId::new();
    store
        .create_tenant(
            &Tenant::new(
                tenant_id,
                "Tenant Lock".into(),
                Slug::parse("tenant-lock").unwrap(),
                None,
                None,
            )
            .unwrap(),
        )
        .await
        .unwrap();

    let principal_id = PrincipalId::new();
    store
        .create_principal(
            &Principal::new(
                tenant_id,
                principal_id,
                "local:lock-test".into(),
                None,
                None,
            )
            .unwrap(),
        )
        .await
        .unwrap();

    let project = Project::new(
        tenant_id,
        "Project Lock".into(),
        Slug::parse("project-lock").unwrap(),
        "/srv/lock",
        vec![],
        vec![],
    )
    .unwrap();
    proj_store.create_project(&project).await.unwrap();

    let prop_id = ProposalId::new();
    let proposal = Proposal::new(
        tenant_id,
        project.id,
        prop_id,
        "Concurrent Proposal".into(),
        "Testing row locking".into(),
        principal_id,
    )
    .unwrap();
    store.submit_proposal(&proposal).await.unwrap();

    // Spawn two concurrent review transactions competing for proposal version 1
    let store1 = store.clone();
    let store2 = store.clone();

    let dec1 = ReviewDecision::new(
        tenant_id,
        project.id,
        prop_id,
        DecisionId::new(),
        1,
        principal_id,
        "approve".into(),
        "Reviewer 1 approval".into(),
        Utc::now(),
    )
    .unwrap();

    let dec2 = ReviewDecision::new(
        tenant_id,
        project.id,
        prop_id,
        DecisionId::new(),
        1,
        principal_id,
        "reject".into(),
        "Reviewer 2 rejection".into(),
        Utc::now(),
    )
    .unwrap();

    let h1 = tokio::spawn(async move {
        store1
            .execute_review_transaction(&dec1, "approved", None)
            .await
    });
    let h2 = tokio::spawn(async move {
        store2
            .execute_review_transaction(&dec2, "rejected", None)
            .await
    });

    let (r1, r2) = tokio::join!(h1, h2);
    let res1 = r1.unwrap();
    let res2 = r2.unwrap();

    // Exactly one transaction must succeed, and the other must be rejected with StaleProposalVersion
    let (successes, stale_errors) = match (res1, res2) {
        (
            Ok(()),
            Err(LedgerError::StaleProposalVersion {
                expected: 1,
                actual: 2,
            }),
        ) => (1, 1),
        (
            Err(LedgerError::StaleProposalVersion {
                expected: 1,
                actual: 2,
            }),
            Ok(()),
        ) => (1, 1),
        other => panic!("Unexpected concurrent outcomes: {other:?}"),
    };
    assert_eq!(successes, 1);
    assert_eq!(stale_errors, 1);

    // Final version must be 2
    let final_prop = store
        .get_proposal(tenant_id, project.id, prop_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(final_prop.proposal_version, 2);
}
