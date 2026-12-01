// SPDX-License-Identifier: Apache-2.0
//! Backup / restore drill against real PostgreSQL.
//!
//! Why these specific assertions:
//!
//! - "upgrade preserves history" and "uninstall does not silently erase data"
//!   are only meaningful if a restore actually returns the canonical ledger.
//!   A backup job that reports success is NOT a restore test, so every test
//!   here restores into a SECOND, independent PostgreSQL cluster and reads
//!   the data back.
//!
//! - The critical recovery risk of lifecycle tables: a restore that loses
//!   `project_lifecycle` / `claim_tombstones` would RESURRECT content the
//!   owner deleted. That is a disclosure bug, not a convenience bug, so it
//!   gets a dedicated test that deletes a project, backs up, restores
//!   elsewhere, and asserts the deletion is still in force after restore.
//!
//! - Negative cases: a truncated/corrupt archive must be REFUSED before it
//!   can overwrite a live database, and the manifest must detect tampering.

use korestra_domain::*;
use korestra_storage::backup::{BackupError, BackupService, RestoreMode};
use korestra_storage::ledger::*;
use korestra_storage::lifecycle::{LifecycleState, ProjectLifecycleService};
use korestra_storage::*;
use sqlx::{PgPool, Row};
use std::path::PathBuf;

#[path = "pg_retrieval_harness.rs"]
mod harness;
use harness::TempPostgres;

fn migrations_path() -> PathBuf {
    korestra_storage::ledger::migrations_dir()
}

fn tmp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "korestra-backup-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Seed a tenant + project + one claim so a restore has something to prove.
async fn seed(pool: &PgPool) -> (TenantId, ProjectId, ClaimId) {
    let store = PgLedgerStore::new(pool.clone());
    let proj_store = PgProjectStore::new(pool.clone());
    let tenant_id = TenantId::new();
    store
        .create_tenant(
            &Tenant::new(
                tenant_id,
                "Backup Tenant".into(),
                Slug::parse(&format!("bk-{}", &tenant_id.to_string()[..8])).unwrap(),
                None,
                None,
            )
            .unwrap(),
        )
        .await
        .unwrap();
    let project = Project::new(
        tenant_id,
        "Backup Project".into(),
        Slug::parse(&format!("bk-proj-{}", &ProjectId::new().to_string()[..8])).unwrap(),
        "/srv/backup",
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
                "github".into(),
                "src-backup".into(),
                "".into(),
                None,
                serde_json::json!({}),
            )
            .unwrap(),
        )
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
                "gateway".into(),
                "uses".into(),
                "token bucket".into(),
                Some("decision".into()),
                Some("asserted".into()),
                Some("project".into()),
                Some("draft".into()),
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
async fn backup_then_restore_into_a_clean_cluster_preserves_history() {
    let src = TempPostgres::start().await.expect("source postgres");
    apply_migrations(&src.pool, &migrations_path())
        .await
        .expect("migrations");
    let (tenant, project, claim) = seed(&src.pool).await;

    // Evidence bytes are part of the backup: the ledger references them by
    // digest, so a restore without them yields dangling citations.
    let evidence_dir = tmp_dir("evidence-src");
    let evidence = EvidenceStore::open(&evidence_dir).unwrap();
    let obj = evidence
        .put(b"exact evidence bytes for backup drill")
        .unwrap();

    let out = tmp_dir("archive");
    let svc = BackupService::new(src.url().to_string(), evidence_dir.clone());
    let manifest = svc
        .backup(&out)
        .await
        .expect("backup must produce an archive");

    // The manifest must name every lifecycle/tombstone table explicitly.
    // This is the recovery risk: a silent omission resurrects data.
    for required in [
        "project_lifecycle",
        "project_lifecycle_events",
        "claim_tombstones",
        "source_event_inbox",
        "review_routing",
        "export_previews",
    ] {
        assert!(
            manifest.tables.iter().any(|t| t == required),
            "backup manifest must cover {required}: {:?}",
            manifest.tables
        );
    }
    assert_eq!(
        manifest.schema_version,
        korestra_storage::SUPPORTED_SCHEMA_VERSION,
        "records the schema version"
    );
    assert_eq!(
        manifest.schema_sets.get("korestra"),
        Some(&korestra_storage::SUPPORTED_SCHEMA_VERSION),
        "records each schema set: {:?}",
        manifest.schema_sets
    );
    assert!(manifest.evidence_objects >= 1, "evidence bytes included");

    // Restore into a SECOND cluster: this is the actual restore test.
    let dest = TempPostgres::start().await.expect("dest postgres");
    let restored_evidence = tmp_dir("evidence-dest");
    let dest_svc = BackupService::new(dest.url().to_string(), restored_evidence.clone());
    let report = dest_svc
        .restore(&manifest.archive_path, RestoreMode::IntoEmpty)
        .await
        .expect("restore must succeed into a clean cluster");
    assert!(report.tables_restored >= 6);

    // History is genuinely readable after restore.
    let restored = PgLedgerStore::new(dest.pool.clone())
        .get_claim(tenant, project, claim)
        .await
        .unwrap();
    assert!(
        restored.is_some(),
        "the claim must exist after restore, not just the schema"
    );

    // Evidence bytes came back byte-exact.
    let restored_store = EvidenceStore::open(&restored_evidence).unwrap();
    assert_eq!(
        restored_store.get(&obj).unwrap(),
        b"exact evidence bytes for backup drill",
        "restored evidence must be byte-identical"
    );
}

#[tokio::test]
async fn a_restore_cannot_resurrect_a_deleted_project() {
    // The specific risk of lifecycle tables. Delete a project, THEN back up,
    // then restore into a clean cluster: the deletion must still be in force.
    let src = TempPostgres::start().await.expect("source postgres");
    apply_migrations(&src.pool, &migrations_path())
        .await
        .expect("migrations");
    let (tenant, project, claim) = seed(&src.pool).await;

    let lifecycle = ProjectLifecycleService::new(src.pool.clone());
    lifecycle
        .delete(tenant, project, "owner", "backup drill")
        .await
        .expect("delete");

    let evidence_dir = tmp_dir("evidence-del");
    EvidenceStore::open(&evidence_dir).unwrap();
    let out = tmp_dir("archive-del");
    let manifest = BackupService::new(src.url().to_string(), evidence_dir)
        .backup(&out)
        .await
        .expect("backup");

    let dest = TempPostgres::start().await.expect("dest postgres");
    let dest_evidence = tmp_dir("evidence-del-dest");
    BackupService::new(dest.url().to_string(), dest_evidence)
        .restore(&manifest.archive_path, RestoreMode::IntoEmpty)
        .await
        .expect("restore");

    // Lifecycle state survived.
    let state = ProjectLifecycleService::new(dest.pool.clone())
        .state(tenant, project)
        .await
        .expect("state readable after restore");
    assert_eq!(
        state,
        LifecycleState::Deleted,
        "a restore must NOT resurrect a deleted project"
    );

    // And the tombstone survived, so delivery stays suppressed.
    let tombstoned: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM claim_tombstones WHERE tenant_id=$1 AND project_id=$2 AND claim_id=$3",
    )
    .bind(*tenant.as_uuid())
    .bind(*project.as_uuid())
    .bind(*claim.as_uuid())
    .fetch_one(&dest.pool)
    .await
    .unwrap();
    assert_eq!(
        tombstoned, 1,
        "the deletion tombstone must be part of the restored set"
    );
}

#[tokio::test]
async fn a_corrupt_archive_is_refused_before_touching_the_database() {
    // Negative case: "live DB copy corruption" / "disk full" produce a
    // truncated archive. A restore must refuse it rather than partially
    // overwrite a working database.
    let dest = TempPostgres::start().await.expect("dest postgres");
    apply_migrations(&dest.pool, &migrations_path())
        .await
        .expect("migrations");
    let (tenant, project, claim) = seed(&dest.pool).await;

    let evidence_dir = tmp_dir("evidence-corrupt");
    EvidenceStore::open(&evidence_dir).unwrap();
    let out = tmp_dir("archive-corrupt");
    let manifest = BackupService::new(dest.url().to_string(), evidence_dir.clone())
        .backup(&out)
        .await
        .expect("backup");

    // Truncate the dump: simulate disk-full / interrupted copy.
    let dump = manifest.archive_path.join("ledger.sql");
    let bytes = std::fs::read(&dump).unwrap();
    std::fs::write(&dump, &bytes[..bytes.len() / 2]).unwrap();

    let err = BackupService::new(dest.url().to_string(), evidence_dir)
        .restore(&manifest.archive_path, RestoreMode::IntoEmpty)
        .await
        .expect_err("a corrupt archive must be refused");
    assert!(
        matches!(err, BackupError::ManifestMismatch { .. }),
        "refusal must name the integrity failure, got {err:?}"
    );

    // The live database is untouched: the refusal happened first.
    let still_there = PgLedgerStore::new(dest.pool.clone())
        .get_claim(tenant, project, claim)
        .await
        .unwrap();
    assert!(
        still_there.is_some(),
        "a refused restore must not have destroyed existing data"
    );
}

#[tokio::test]
async fn restoring_over_a_non_empty_database_is_refused_unless_explicit() {
    // Negative case: an operator restores into the wrong, populated cluster.
    // Blind overwrite would silently erase live data, so IntoEmpty refuses.
    let src = TempPostgres::start().await.expect("source postgres");
    apply_migrations(&src.pool, &migrations_path())
        .await
        .expect("migrations");
    seed(&src.pool).await;
    let evidence_dir = tmp_dir("evidence-nonempty");
    EvidenceStore::open(&evidence_dir).unwrap();
    let out = tmp_dir("archive-nonempty");
    let manifest = BackupService::new(src.url().to_string(), evidence_dir.clone())
        .backup(&out)
        .await
        .expect("backup");

    // Destination already holds a DIFFERENT tenant's data.
    let dest = TempPostgres::start().await.expect("dest postgres");
    apply_migrations(&dest.pool, &migrations_path())
        .await
        .expect("migrations");
    let (other_tenant, _, _) = seed(&dest.pool).await;

    let svc = BackupService::new(dest.url().to_string(), evidence_dir);
    let err = svc
        .restore(&manifest.archive_path, RestoreMode::IntoEmpty)
        .await
        .expect_err("must refuse to overwrite a populated database");
    assert!(
        matches!(err, BackupError::DestinationNotEmpty { .. }),
        "refusal must say the destination is populated, got {err:?}"
    );

    // The pre-existing tenant is still there: nothing was clobbered.
    let rows: i64 = sqlx::query("SELECT COUNT(*) AS c FROM tenants WHERE id = $1")
        .bind(*other_tenant.as_uuid())
        .fetch_one(&dest.pool)
        .await
        .unwrap()
        .get("c");
    assert_eq!(rows, 1, "existing data survived the refused restore");
}
