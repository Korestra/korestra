// SPDX-License-Identifier: Apache-2.0
//! Storage ports and PostgreSQL adapters.
//!
//! Scope: migration-file contract only. Ledger schema, unit-of-work
//! and repositories against a real PostgreSQL instance.

#![cfg_attr(not(test), deny(clippy::unwrap_used))]

/// The provider value of the notes the product writes itself, as stored.
pub const NOTES_PROVIDER: &str = "korestra";

pub mod accounts;
pub mod answer;
pub mod backup;
pub mod chat;
pub mod collection;
pub mod context;
pub mod cutover;
pub mod events;
pub mod evidence;
pub mod job_driver;
pub mod jobs;
pub mod keychain;
pub mod ledger;
pub mod lifecycle;
pub mod membership;
pub mod objects;
pub mod policy;
pub mod project_links;
pub mod projects;
pub mod release;
pub mod retrieval;
pub mod review_routing;
pub mod scheduler;
pub mod sources;
pub mod tenancy;
pub mod uploads;
pub mod vector;

pub use answer::{
    Answer, AnswerError, AnswerQuery, AnswerSentence, AnswerService, Citation, CitationValidator,
    TimelineEntry,
};
pub use backup::{
    BackupError, BackupManifest, BackupService, RestoreMode, RestoreReport,
    SUPPORTED_SCHEMA_VERSION,
};
pub use collection::{
    collection_health, site_url, CollectionHealth, SourceHealthRow, SourceStatus,
};
pub use context::{
    CodeParserPort, CompileRequest, CompiledContext, ContextCompiler, ContextError, Language,
    Readiness, RepoRef, TopologyEntry,
};
pub use events::{
    dedupe_key, payload_digest, verify_signature, EventError, EventInbox, EventReceipt,
    ReceiptOutcome, Verification,
};
pub use evidence::{EvidenceStore, EvidenceStoreError, RecoveryReport, StagedObject};
pub use job_driver::{JobExecError, JobOutcome, JobRunner, RunReport, SourceExecutor};
pub use jobs::{
    backoff_delay, due_slots, next_run_after, ClaimedJob, Clock, CollectionSchedule, JobError,
    JobStatus, PgJobStore, ScheduleMode, SystemClock, TestClock,
};
pub use keychain::{
    delete_secret, keychain_service, redact_credential_ref, resolve_secret, store_secret,
    use_memory_store, CredentialAuditSink, CredentialPurpose, KeychainError,
};
pub use scheduler::{enqueue_due_slots, EnqueueOutcome};
pub use uploads::{
    MemoryUploadRegistry, PgUploadRegistry, SharedUploadRegistry, UploadReceipt, UploadRegistry,
    UploadStoreError,
};

pub use ledger::{apply_migrations, LedgerError, PgLedgerStore};
pub use lifecycle::{DeletionReport, LifecycleError, LifecycleState, ProjectLifecycleService};
pub use membership::{
    MembershipError, PgMembershipStore, ResolvedPrincipal, ServiceIdentity, SessionPrincipal,
};
pub use objects::{FsObjectStore, ObjectError, ObjectGrant, ObjectStore};
pub use projects::{MemoryProjectStore, PgProjectStore, ProjectStore, ProjectStoreError};
pub use release::{
    ReleaseError, ReleaseManifest, ReleasePointer, ReleaseService, RolledBack, StagingArea,
};
pub use retrieval::{ClaimHit, RetrievalError, RetrievalResult, RetrievalService};
pub use review_routing::{Notification, ReviewRouter, RoutingEntry, RoutingError};
pub use tenancy::{
    app_role_is_safe, assert_rls_enforced, connect_as_tenant, TenancyError, TenantPool,
};
pub use vector::{EmbeddingRegistry, HashEmbedder, VectorError, VectorPort};

use std::path::Path;

/// Migration files must be named `V{n}__{description}.sql`: n is ascii digits,
/// at least 1, without leading zeros (sqlx-compatible naming).
pub fn valid_migration_name(file_name: &str) -> bool {
    let Some(rest) = file_name.strip_prefix('V') else {
        return false;
    };
    let Some(idx) = rest.find("__") else {
        return false;
    };
    let (num, desc) = (&rest[..idx], &rest[idx + 2..]);
    let num_ok =
        !num.is_empty() && num.chars().all(|c| c.is_ascii_digit()) && !num.starts_with('0');
    num_ok && desc.len() >= 2 && desc.ends_with(".sql")
}

/// Read and validate all migration file names in a directory, returning the
/// sorted version numbers. Real filesystem behavior; errors list offenders.
/// Versions must be contiguous starting at 1 (gaps are a hard error).
pub fn audit_migrations_dir(dir: &Path) -> Result<Vec<u32>, Vec<String>> {
    let mut versions = Vec::new();
    let mut errors = Vec::new();
    let entries = std::fs::read_dir(dir).map_err(|e| vec![e.to_string()])?;
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if name == "README.md" || name.starts_with('.') {
            continue;
        }
        if valid_migration_name(&name) {
            if let Some(sep) = name.find("__") {
                if let Ok(num) = name[1..sep].parse::<u32>() {
                    versions.push(num);
                } else {
                    errors.push(format!("invalid migration file: {name}"));
                }
            } else {
                errors.push(format!("invalid migration file: {name}"));
            }
        } else {
            errors.push(format!("invalid migration file: {name}"));
        }
    }
    versions.sort_unstable();
    if versions
        .iter()
        .zip(versions.iter().skip(1))
        .any(|(a, b)| a == b)
    {
        errors.push(format!("duplicate migration versions: {versions:?}"));
    }
    let expected: Vec<u32> = (1..=versions.len() as u32).collect();
    if versions != expected {
        errors.push(format!(
            "migration versions not contiguous from 1: {versions:?}"
        ));
    }
    if !errors.is_empty() {
        return Err(errors);
    }
    Ok(versions)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_bad_migration_names() {
        for bad in [
            "V01_no_double_underscore.sql",
            "1__missing_v.sql",
            "V__empty_num.sql",
            "Vabc__desc.sql",
            "V0__zero_indexed.sql",
            "V1__desc.txt",
            "notes.sql",
        ] {
            assert!(!valid_migration_name(bad), "{bad} must be rejected");
        }
    }

    #[test]
    fn accepts_good_migration_names() {
        for ok in [
            "V1__init_ledger.sql",
            "V2__add_projects.sql",
            "V17__rename_column.sql",
        ] {
            assert!(valid_migration_name(ok), "{ok} must be accepted");
        }
    }

    #[test]
    fn audit_dir_detects_gaps_and_invalid_names() {
        let dir = std::env::temp_dir().join(format!("korestra-mig-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for f in ["V1__a.sql", "V3__c.sql", "bad-name.sql"] {
            std::fs::write(dir.join(f), b"-- x").unwrap();
        }
        let err = audit_migrations_dir(&dir).unwrap_err();
        assert!(err.iter().any(|e| e.contains("bad-name.sql")));
        assert!(err.iter().any(|e| e.contains("not contiguous")));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn audit_dir_accepts_contiguous_set() {
        let dir = std::env::temp_dir().join(format!("korestra-mig-ok-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for f in ["V1__a.sql", "V2__b.sql"] {
            std::fs::write(dir.join(f), b"-- x").unwrap();
        }
        assert_eq!(audit_migrations_dir(&dir).unwrap(), vec![1, 2]);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
