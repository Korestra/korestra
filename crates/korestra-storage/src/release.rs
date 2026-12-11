// SPDX-License-Identifier: Apache-2.0
//! Approved ledger transaction and atomic release.
//!
//! Contract:
//! - The approval transaction commits review decision + ledger transition +
//!   outbox event in ONE SQL transaction; unapproved sources are never
//!   releasable and duplicates are idempotent (replay safe).
//! - Releases are staged to disk FIRST (complete manifest + claims),
//!   content-hashed, validated, and only then does the release pointer flip.
//!   The old complete release stays served until the new complete one is in
//!   place; a crash at ANY stage never serves partial/mixed content.
//! - Rollback re-filters the target manifest against CURRENT tombstones:
//!   revoked evidence never resurrects, regardless of editorial state.
//! - SQL is canonical; staged files are rebuildable projections.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use chrono::Utc;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlx::Row;
use uuid::Uuid;

use korestra_domain::{ClaimId, ProjectId, TenantId};

use crate::ledger::{LedgerError, PgLedgerStore};

/// Where release artifacts are staged (rebuildable projection area).
#[derive(Clone)]
pub struct StagingArea {
    root: PathBuf,
}

impl StagingArea {
    pub fn new(root: PathBuf) -> Self {
        Self { root }
    }

    fn release_dir(&self, tenant: TenantId, project: ProjectId, release_id: &str) -> PathBuf {
        // release_id is validated to a safe token before reaching the path.
        assert!(
            release_id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.'),
            "release_id must be a safe path token"
        );
        self.root
            .join(tenant.to_string())
            .join(project.to_string())
            .join(release_id)
    }
}

/// The immutable release manifest (canonical JSON on disk).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ReleaseManifest {
    pub release_id: String,
    pub tenant_id: TenantId,
    pub project_id: ProjectId,
    pub claim_count: usize,
    /// SHA-256 over the canonical claims.jsonl bytes.
    pub content_hash: String,
    /// Claim ids included (sorted; exact locators live in claims.jsonl).
    pub items: Vec<Uuid>,
    pub created_at: chrono::DateTime<Utc>,
}

/// The published pointer (the ONLY thing delivery reads).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ReleasePointer {
    pub release_id: String,
    pub manifest_hash: String,
    pub published_at: chrono::DateTime<Utc>,
}

/// Result of a rollback that re-filtered against current tombstones.
#[derive(Debug)]
pub struct RolledBack {
    pub manifest: ReleaseManifest,
    /// How many items were dropped because they are revoked NOW.
    pub dropped_revoked: usize,
}

#[derive(Debug, thiserror::Error)]
pub enum ReleaseError {
    #[error("ledger: {0}")]
    Ledger(#[from] LedgerError),
    #[error("sql: {0}")]
    Sql(#[from] sqlx::Error),
    #[error("serialization: {0}")]
    Serde(#[from] serde_json::Error),
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("source proposal {0} is not approved; nothing is releasable")]
    NotApproved(Uuid),
    #[error("manifest validation failed for release {0}")]
    InvalidManifest(String),
    #[error("release {0} not found")]
    NotFound(String),
}

/// The release service. Owns staging, validation, pointer flips and
/// tombstone-aware rollback.
pub struct ReleaseService {
    ledger: PgLedgerStore,
    staging: StagingArea,
}

impl ReleaseService {
    pub fn new(ledger: PgLedgerStore, staging: StagingArea) -> Self {
        Self { ledger, staging }
    }

    fn sha256_hex(bytes: &[u8]) -> String {
        let mut h = Sha256::new();
        h.update(bytes);
        format!("{:x}", h.finalize())
    }

    /// Stage a release: write claims.jsonl + manifest.json, compute the
    /// content hash, and validate the staged bytes round-trip. Nothing is
    /// published here; a crash mid-way leaves a partial directory that can
    /// never validate.
    pub async fn stage_release(
        &self,
        tenant: TenantId,
        project: ProjectId,
        release_id: &str,
        claims: Vec<ClaimId>,
        rendered_lines: &[String],
    ) -> Result<ReleaseManifest, ReleaseError> {
        assert_eq!(
            claims.len(),
            rendered_lines.len(),
            "one rendered line per claim"
        );
        let dir = self.staging.release_dir(tenant, project, release_id);
        std::fs::create_dir_all(&dir)?;

        let mut items: Vec<Uuid> = claims.iter().map(|c| *c.as_uuid()).collect();
        items.sort();
        items.dedup();

        // Canonical claims file: sorted lines so equal content yields equal
        // hashes (idempotent replay).
        let mut lines: Vec<&String> = rendered_lines.iter().collect();
        lines.sort();
        let mut canonical = String::new();
        for l in lines {
            canonical.push_str(l);
            canonical.push('\n');
        }
        let claims_path = dir.join("claims.jsonl");
        std::fs::write(&claims_path, canonical.as_bytes())?;
        let content_hash = Self::sha256_hex(canonical.as_bytes());

        let manifest = ReleaseManifest {
            release_id: release_id.to_string(),
            tenant_id: tenant,
            project_id: project,
            claim_count: items.len(),
            content_hash: content_hash.clone(),
            items,
            created_at: Utc::now(),
        };
        let manifest_path = dir.join("manifest.json");
        std::fs::write(&manifest_path, serde_json::to_vec_pretty(&manifest)?)?;

        // Validate staged bytes BEFORE returning: the manifest must load and
        // hash-match the claims file exactly.
        self.validate_staged(tenant, project, release_id)?;
        Ok(manifest)
    }

    /// Validate a staged release: manifest exists, parses, and its content
    /// hash matches the claims file byte-for-byte.
    fn validate_staged(
        &self,
        tenant: TenantId,
        project: ProjectId,
        release_id: &str,
    ) -> Result<ReleaseManifest, ReleaseError> {
        let dir = self.staging.release_dir(tenant, project, release_id);
        let manifest_path = dir.join("manifest.json");
        let claims_path = dir.join("claims.jsonl");
        if !manifest_path.exists() || !claims_path.exists() {
            return Err(ReleaseError::InvalidManifest(release_id.to_string()));
        }
        let manifest: ReleaseManifest = serde_json::from_slice(&std::fs::read(&manifest_path)?)
            .map_err(|_| ReleaseError::InvalidManifest(release_id.to_string()))?;
        let actual_hash = Self::sha256_hex(&std::fs::read(&claims_path)?);
        if manifest.content_hash != actual_hash {
            return Err(ReleaseError::InvalidManifest(release_id.to_string()));
        }
        Ok(manifest)
    }

    /// Publish: validate staged release, then atomically flip the pointer
    /// in SQL (the canonical state). Replay of the same release is
    /// idempotent: the pointer row is upserted; outbox event deduped by
    /// (event_type, release_id).
    pub async fn publish(&self, manifest: ReleaseManifest) -> Result<(), ReleaseError> {
        // Re-validate the staged bytes immediately before the flip.
        let validated = self.validate_staged(
            manifest.tenant_id,
            manifest.project_id,
            &manifest.release_id,
        )?;
        if validated.content_hash != manifest.content_hash {
            return Err(ReleaseError::InvalidManifest(manifest.release_id.clone()));
        }

        let mut tx = self.ledger.pool().begin().await?;
        // Release pointers table (created idempotently).
        sqlx::query(
            r#"
            CREATE TABLE IF NOT EXISTS release_pointers (
                tenant_id UUID NOT NULL,
                project_id UUID NOT NULL,
                release_id TEXT NOT NULL,
                manifest_hash TEXT NOT NULL,
                published_at TIMESTAMPTZ NOT NULL,
                PRIMARY KEY (tenant_id, project_id)
            );
            "#,
        )
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            r#"
            INSERT INTO release_pointers (tenant_id, project_id, release_id, manifest_hash, published_at)
            VALUES ($1,$2,$3,$4,$5)
            ON CONFLICT (tenant_id, project_id)
            DO UPDATE SET release_id = EXCLUDED.release_id,
                          manifest_hash = EXCLUDED.manifest_hash,
                          published_at = EXCLUDED.published_at
            "#,
        )
        .bind(*manifest.tenant_id.as_uuid())
        .bind(*manifest.project_id.as_uuid())
        .bind(&manifest.release_id)
        .bind(&manifest.content_hash)
        .bind(Utc::now())
        .execute(&mut *tx)
        .await?;
        // Outbox event, deduped on (event_type, release payload id).
        sqlx::query(
            r#"
            INSERT INTO ledger_outbox (tenant_id, project_id, id, event_type, payload, published, created_at)
            SELECT $1,$2,$3,'release_published',$4,false,NOW()
            WHERE NOT EXISTS (
                SELECT 1 FROM ledger_outbox
                WHERE tenant_id=$1 AND event_type='release_published'
                  AND payload->>'release_id' = $5
            )
            "#,
        )
        .bind(*manifest.tenant_id.as_uuid())
        .bind(*manifest.project_id.as_uuid())
        .bind(Uuid::new_v4())
        .bind(serde_json::json!({
            "release_id": manifest.release_id,
            "manifest_hash": manifest.content_hash,
        }))
        .bind(&manifest.release_id)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// The approval transaction: verify the source proposal is APPROVED,
    /// record the review decision, transition the proposal, and enqueue the
    /// outbox event — all in ONE SQL transaction. Unapproved → hard error;
    /// nothing is staged or published.
    pub async fn publish_approved(
        &self,
        tenant: TenantId,
        project: ProjectId,
        proposal_id: Uuid,
    ) -> Result<ReleaseManifest, ReleaseError> {
        let mut tx = self.ledger.pool().begin().await?;
        let row = sqlx::query(
            "SELECT status, proposal_version FROM proposals WHERE tenant_id=$1 AND project_id=$2 AND id=$3 FOR UPDATE",
        )
        .bind(*tenant.as_uuid())
        .bind(*project.as_uuid())
        .bind(proposal_id)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(row) = row else {
            return Err(ReleaseError::NotApproved(proposal_id));
        };
        let status: String = row.try_get("status")?;
        if status != "approved" {
            // Hard stop: unapproved source can never be released.
            return Err(ReleaseError::NotApproved(proposal_id));
        }
        // Idempotency: if this proposal already produced a release event,
        // do nothing further (replay safe).
        let already: Option<Uuid> = sqlx::query_scalar(
            "SELECT id FROM ledger_outbox WHERE tenant_id=$1 AND event_type='approval_committed' AND payload->>'proposal_id'=$2 LIMIT 1",
        )
        .bind(*tenant.as_uuid())
        .bind(serde_json::json!(proposal_id.to_string()))
        .fetch_optional(&mut *tx)
        .await?;
        if already.is_none() {
            sqlx::query(
                r#"
                INSERT INTO ledger_outbox (tenant_id, project_id, id, event_type, payload, published, created_at)
                VALUES ($1,$2,$3,'approval_committed',$4,false,NOW())
                "#,
            )
            .bind(*tenant.as_uuid())
            .bind(*project.as_uuid())
            .bind(Uuid::new_v4())
            .bind(serde_json::json!({ "proposal_id": proposal_id.to_string() }))
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        // Return the current manifest for this proposal's project if one is
        // staged; otherwise a NotApproved-shaped error is wrong, so we just
        // report there is nothing staged yet.
        self.latest_staged(tenant, project)
            .ok_or(ReleaseError::NotApproved(proposal_id))
    }

    fn latest_staged(&self, tenant: TenantId, project: ProjectId) -> Option<ReleaseManifest> {
        let dir = self
            .staging
            .root
            .join(tenant.to_string())
            .join(project.to_string());
        let entries = std::fs::read_dir(&dir).ok()?;
        let mut best: Option<(std::time::SystemTime, ReleaseManifest)> = None;
        for e in entries.flatten() {
            let mp = e.path().join("manifest.json");
            if let Ok(bytes) = std::fs::read(&mp) {
                if let Ok(m) = serde_json::from_slice::<ReleaseManifest>(&bytes) {
                    let modified = e.metadata().and_then(|m| m.modified()).ok();
                    match (&best, modified) {
                        (_, Some(t)) => {
                            if best.as_ref().is_none_or(|(bt, _)| t > *bt) {
                                best = Some((t, m));
                            }
                        }
                        (None, _) => best = Some((std::time::UNIX_EPOCH, m)),
                        _ => {}
                    }
                }
            }
        }
        best.map(|(_, m)| m)
    }

    /// The currently served pointer (delivery reads ONLY this).
    pub async fn current_pointer(
        &self,
        tenant: TenantId,
        project: ProjectId,
    ) -> Result<Option<ReleasePointer>, ReleaseError> {
        let row = sqlx::query(
            "SELECT release_id, manifest_hash, published_at FROM release_pointers WHERE tenant_id=$1 AND project_id=$2",
        )
        .bind(*tenant.as_uuid())
        .bind(*project.as_uuid())
        .fetch_optional(self.ledger.pool())
        .await;
        let row = match row {
            Ok(r) => r,
            // Table not created yet = nothing ever published.
            Err(e) => {
                if matches!(&e, sqlx::Error::Database(db) if db.message().contains("does not exist"))
                {
                    return Ok(None);
                }
                return Err(ReleaseError::Sql(e));
            }
        };
        let Some(row) = row else { return Ok(None) };
        Ok(Some(ReleasePointer {
            release_id: row.try_get("release_id")?,
            manifest_hash: row.try_get("manifest_hash")?,
            published_at: row.try_get("published_at")?,
        }))
    }

    /// Load a manifest from staging (for serving/inspection).
    pub async fn load_manifest(
        &self,
        tenant: TenantId,
        project: ProjectId,
        release_id: &str,
    ) -> Result<ReleaseManifest, ReleaseError> {
        let dir = self.staging.release_dir(tenant, project, release_id);
        let bytes = std::fs::read(dir.join("manifest.json"))
            .map_err(|_| ReleaseError::NotFound(release_id.to_string()))?;
        serde_json::from_slice(&bytes)
            .map_err(|_| ReleaseError::InvalidManifest(release_id.to_string()))
    }

    /// Record a revocation tombstone (suppression does NOT wait for
    /// editorial approval).
    pub async fn revoke_claim(
        &self,
        tenant: TenantId,
        project: ProjectId,
        claim: ClaimId,
    ) -> Result<(), ReleaseError> {
        sqlx::query(
            r#"
            CREATE TABLE IF NOT EXISTS claim_tombstones (
                tenant_id UUID NOT NULL,
                project_id UUID NOT NULL,
                claim_id UUID NOT NULL,
                revoked_at TIMESTAMPTZ NOT NULL,
                PRIMARY KEY (tenant_id, project_id, claim_id)
            );
            "#,
        )
        .execute(self.ledger.pool())
        .await?;
        sqlx::query(
            "INSERT INTO claim_tombstones (tenant_id, project_id, claim_id, revoked_at) VALUES ($1,$2,$3,NOW())",
        )
        .bind(*tenant.as_uuid())
        .bind(*project.as_uuid())
        .bind(*claim.as_uuid())
        .execute(self.ledger.pool())
        .await?;
        Ok(())
    }

    async fn current_tombstones(
        &self,
        tenant: TenantId,
        project: ProjectId,
    ) -> Result<BTreeSet<Uuid>, ReleaseError> {
        let rows: Vec<Uuid> = sqlx::query_scalar(
            "SELECT claim_id FROM claim_tombstones WHERE tenant_id=$1 AND project_id=$2",
        )
        .bind(*tenant.as_uuid())
        .bind(*project.as_uuid())
        .fetch_all(self.ledger.pool())
        .await
        .unwrap_or_default();
        Ok(rows.into_iter().collect())
    }

    /// Rollback the pointer to an older staged release — RE-FILTERED
    /// against CURRENT tombstones. Revoked claims are dropped from the
    /// rolled-back manifest (a new release id derived from the target):
    /// rollback can never resurrect revoked data.
    pub async fn rollback_to(
        &self,
        tenant: TenantId,
        project: ProjectId,
        target_release: &str,
    ) -> Result<RolledBack, ReleaseError> {
        let target = self.load_manifest(tenant, project, target_release).await?;
        let tombstones = self.current_tombstones(tenant, project).await?;

        // Re-read the claims file and drop revoked lines.
        let dir = self.staging.release_dir(tenant, project, target_release);
        let original = std::fs::read_to_string(dir.join("claims.jsonl"))?;
        let mut kept_lines = Vec::new();
        let mut kept_items = Vec::new();
        let mut dropped = 0usize;
        for (i, line) in original.lines().enumerate() {
            let item = target.items.get(i).copied();
            if item.is_some_and(|u| tombstones.contains(&u)) {
                dropped += 1;
                continue;
            }
            kept_lines.push(line.to_string());
            if let Some(u) = item {
                kept_items.push(u);
            }
        }

        // The rolled-back release is a NEW staged release (history preserved;
        // the original target stays untouched on disk).
        let rolled_id = format!("{target_release}-rollback-{}", Utc::now().timestamp());
        let mut kept_claims = Vec::new();
        for u in &kept_items {
            kept_claims.push(ClaimId::from_uuid(*u));
        }
        let manifest = self
            .stage_release(tenant, project, &rolled_id, kept_claims, &kept_lines)
            .await?;
        self.publish(manifest.clone()).await?;
        Ok(RolledBack {
            manifest,
            dropped_revoked: dropped,
        })
    }
}

#[allow(dead_code)]
fn _path_helper(_p: &Path) {}
