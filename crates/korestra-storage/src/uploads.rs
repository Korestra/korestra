// SPDX-License-Identifier: Apache-2.0
//! Upload receipts: durable index of uploaded evidence.
//!
//! Exact raw bytes live in the content-addressed [`EvidenceStore`]; this
//! registry records the provenance receipt (identity, hashes, format,
//! uncertainty labels) referencing the stored object. Carried content can be
//! retrieved byte-exactly through the receipt's `object_ref`.

use chrono::{DateTime, Utc};
use korestra_domain::{ProjectId, TenantId};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::{Arc, RwLock};
use uuid::Uuid;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UploadReceipt {
    pub id: Uuid,
    pub tenant_id: TenantId,
    pub project_id: ProjectId,
    pub source_label: String,
    pub declared_media_type: Option<String>,
    pub detected_format: String,
    /// SHA-256 of the EXACT uploaded bytes.
    pub raw_sha256: String,
    pub raw_len: usize,
    /// Content-addressed locator for the exact bytes (`<name>-obj://sha256/<hex>`).
    pub object_ref: String,
    /// SHA-256 of the normalized (inert) text — derived, never a verbatim quote.
    pub normalized_sha256: String,
    pub normalized_chars: usize,
    pub segment_count: usize,
    pub active_content_stripped: bool,
    pub uncertain: bool,
    pub uncertainty_reason: Option<String>,
    pub decoded_encoding: String,
    pub observed_time: DateTime<Utc>,
    pub event_time: Option<DateTime<Utc>>,
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum UploadStoreError {
    #[error("upload receipt not found")]
    NotFound,
    #[error("invalid upload id")]
    InvalidId,
    #[error("this exact object is already recorded for this project: {0}")]
    DuplicateObject(String),
    #[error("database error: {0}")]
    Database(String),
}

pub type SharedUploadRegistry = Arc<MemoryUploadRegistry>;

/// Storage port for upload receipts. `MemoryUploadRegistry` is used when no
/// ledger database is configured; `PgUploadRegistry` makes receipts durable so
/// provenance survives a restart alongside the content-addressed bytes.
#[async_trait::async_trait]
pub trait UploadRegistry: Send + Sync {
    async fn record(&self, receipt: UploadReceipt) -> Result<(), UploadStoreError>;
    async fn list(
        &self,
        tenant: TenantId,
        project: ProjectId,
    ) -> Result<Vec<UploadReceipt>, UploadStoreError>;
    async fn get(
        &self,
        tenant: TenantId,
        project: ProjectId,
        id: Uuid,
    ) -> Result<UploadReceipt, UploadStoreError>;
    /// An upload read again: what
    /// was read out of the stored bytes replaces the receipt's reading —
    /// format, text hash and size, parts, uncertainty, encoding. The bytes,
    /// their hash, the evidence object and the times stay as uploaded.
    async fn read_again(&self, receipt: &UploadReceipt) -> Result<(), UploadStoreError>;
}

/// `receipt`'s reading on top of `stored`, everything else as uploaded.
fn with_reading(stored: &UploadReceipt, receipt: &UploadReceipt) -> UploadReceipt {
    UploadReceipt {
        detected_format: receipt.detected_format.clone(),
        normalized_sha256: receipt.normalized_sha256.clone(),
        normalized_chars: receipt.normalized_chars,
        segment_count: receipt.segment_count,
        uncertain: receipt.uncertain,
        uncertainty_reason: receipt.uncertainty_reason.clone(),
        decoded_encoding: receipt.decoded_encoding.clone(),
        ..stored.clone()
    }
}

/// In-process receipt registry (local mode). Mirrors `MemoryProjectStore`:
/// durable bytes in the evidence store, index in memory.
#[derive(Debug, Default)]
pub struct MemoryUploadRegistry {
    receipts: RwLock<HashMap<Uuid, UploadReceipt>>,
}

impl MemoryUploadRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn record(&self, receipt: UploadReceipt) {
        self.receipts
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(receipt.id, receipt);
    }

    pub fn list(&self, tenant: TenantId, project: ProjectId) -> Vec<UploadReceipt> {
        let mut out: Vec<UploadReceipt> = self
            .receipts
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .filter(|r| r.tenant_id == tenant && r.project_id == project)
            .cloned()
            .collect();
        out.sort_by_key(|r| std::cmp::Reverse(r.observed_time));
        out
    }

    pub fn get(
        &self,
        tenant: TenantId,
        project: ProjectId,
        id: Uuid,
    ) -> Result<UploadReceipt, UploadStoreError> {
        self.receipts
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(&id)
            .filter(|r| r.tenant_id == tenant && r.project_id == project)
            .cloned()
            .ok_or(UploadStoreError::NotFound)
    }
}

#[async_trait::async_trait]
impl UploadRegistry for MemoryUploadRegistry {
    async fn record(&self, receipt: UploadReceipt) -> Result<(), UploadStoreError> {
        MemoryUploadRegistry::record(self, receipt);
        Ok(())
    }
    async fn list(
        &self,
        tenant: TenantId,
        project: ProjectId,
    ) -> Result<Vec<UploadReceipt>, UploadStoreError> {
        Ok(MemoryUploadRegistry::list(self, tenant, project))
    }
    async fn get(
        &self,
        tenant: TenantId,
        project: ProjectId,
        id: Uuid,
    ) -> Result<UploadReceipt, UploadStoreError> {
        MemoryUploadRegistry::get(self, tenant, project, id)
    }
    async fn read_again(&self, receipt: &UploadReceipt) -> Result<(), UploadStoreError> {
        let mut all = self.receipts.write().unwrap_or_else(|e| e.into_inner());
        let stored = all
            .get(&receipt.id)
            .filter(|r| r.tenant_id == receipt.tenant_id && r.project_id == receipt.project_id)
            .ok_or(UploadStoreError::NotFound)?;
        let updated = with_reading(stored, receipt);
        all.insert(receipt.id, updated);
        Ok(())
    }
}

/// Durable, tenant/project-scoped upload receipt registry backed by PostgreSQL.
#[derive(Clone)]
pub struct PgUploadRegistry {
    pool: sqlx::PgPool,
}

impl PgUploadRegistry {
    pub fn new(pool: sqlx::PgPool) -> Self {
        Self { pool }
    }
}

/// Row mapping for a durable upload receipt (derived, static SQL).
#[derive(sqlx::FromRow)]
struct PgReceiptRow {
    id: Uuid,
    tenant_id: Uuid,
    project_id: Uuid,
    source_label: String,
    declared_media_type: Option<String>,
    detected_format: String,
    raw_sha256: String,
    raw_len: i64,
    object_ref: String,
    normalized_sha256: String,
    normalized_chars: i64,
    segment_count: i32,
    active_content_stripped: bool,
    uncertain: bool,
    uncertainty_reason: Option<String>,
    decoded_encoding: String,
    observed_time: DateTime<Utc>,
    event_time: Option<DateTime<Utc>>,
}

impl From<PgReceiptRow> for UploadReceipt {
    fn from(r: PgReceiptRow) -> Self {
        UploadReceipt {
            id: r.id,
            tenant_id: TenantId::from_uuid(r.tenant_id),
            project_id: ProjectId::from_uuid(r.project_id),
            source_label: r.source_label,
            declared_media_type: r.declared_media_type,
            detected_format: r.detected_format,
            raw_sha256: r.raw_sha256,
            raw_len: r.raw_len as usize,
            object_ref: r.object_ref,
            normalized_sha256: r.normalized_sha256,
            normalized_chars: r.normalized_chars as usize,
            segment_count: r.segment_count as usize,
            active_content_stripped: r.active_content_stripped,
            uncertain: r.uncertain,
            uncertainty_reason: r.uncertainty_reason,
            decoded_encoding: r.decoded_encoding,
            observed_time: r.observed_time,
            event_time: r.event_time,
        }
    }
}

#[async_trait::async_trait]
impl UploadRegistry for PgUploadRegistry {
    async fn record(&self, receipt: UploadReceipt) -> Result<(), UploadStoreError> {
        let res = sqlx::query(
            r#"
            INSERT INTO upload_receipts (
                id, tenant_id, project_id, source_label, declared_media_type,
                detected_format, raw_sha256, raw_len, object_ref, normalized_sha256,
                normalized_chars, segment_count, active_content_stripped, uncertain,
                uncertainty_reason, decoded_encoding, observed_time, event_time, created_at
            ) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16,$17,$18,NOW())
            ON CONFLICT (tenant_id, project_id, id) DO NOTHING
            "#,
        )
        .bind(receipt.id)
        .bind(*receipt.tenant_id.as_uuid())
        .bind(*receipt.project_id.as_uuid())
        .bind(&receipt.source_label)
        .bind(receipt.declared_media_type.as_deref())
        .bind(&receipt.detected_format)
        .bind(&receipt.raw_sha256)
        .bind(receipt.raw_len as i64)
        .bind(&receipt.object_ref)
        .bind(&receipt.normalized_sha256)
        .bind(receipt.normalized_chars as i64)
        .bind(receipt.segment_count as i32)
        .bind(receipt.active_content_stripped)
        .bind(receipt.uncertain)
        .bind(receipt.uncertainty_reason.as_deref())
        .bind(&receipt.decoded_encoding)
        .bind(receipt.observed_time)
        .bind(receipt.event_time)
        .execute(&self.pool)
        .await;
        match res {
            Ok(_) => Ok(()),
            Err(e) if is_unique_violation(&e) => {
                Err(UploadStoreError::DuplicateObject(receipt.object_ref))
            }
            Err(e) => Err(UploadStoreError::Database(e.to_string())),
        }
    }

    async fn list(
        &self,
        tenant: TenantId,
        project: ProjectId,
    ) -> Result<Vec<UploadReceipt>, UploadStoreError> {
        let rows: Vec<PgReceiptRow> = sqlx::query_as(
            r#"
            SELECT id, tenant_id, project_id, source_label, declared_media_type,
                   detected_format, raw_sha256, raw_len, object_ref, normalized_sha256,
                   normalized_chars, segment_count, active_content_stripped, uncertain,
                   uncertainty_reason, decoded_encoding, observed_time, event_time
              FROM upload_receipts
             WHERE tenant_id = $1 AND project_id = $2
             ORDER BY observed_time DESC
            "#,
        )
        .bind(*tenant.as_uuid())
        .bind(*project.as_uuid())
        .fetch_all(&self.pool)
        .await
        .map_err(|e| UploadStoreError::Database(e.to_string()))?;
        Ok(rows.into_iter().map(UploadReceipt::from).collect())
    }

    async fn get(
        &self,
        tenant: TenantId,
        project: ProjectId,
        id: Uuid,
    ) -> Result<UploadReceipt, UploadStoreError> {
        let row: Option<PgReceiptRow> = sqlx::query_as(
            r#"
            SELECT id, tenant_id, project_id, source_label, declared_media_type,
                   detected_format, raw_sha256, raw_len, object_ref, normalized_sha256,
                   normalized_chars, segment_count, active_content_stripped, uncertain,
                   uncertainty_reason, decoded_encoding, observed_time, event_time
              FROM upload_receipts
             WHERE tenant_id = $1 AND project_id = $2 AND id = $3
            "#,
        )
        .bind(*tenant.as_uuid())
        .bind(*project.as_uuid())
        .bind(id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| UploadStoreError::Database(e.to_string()))?;
        row.map(UploadReceipt::from)
            .ok_or(UploadStoreError::NotFound)
    }

    async fn read_again(&self, receipt: &UploadReceipt) -> Result<(), UploadStoreError> {
        let done = sqlx::query(
            r#"
            UPDATE upload_receipts
               SET detected_format = $4, normalized_sha256 = $5, normalized_chars = $6,
                   segment_count = $7, uncertain = $8, uncertainty_reason = $9,
                   decoded_encoding = $10
             WHERE tenant_id = $1 AND project_id = $2 AND id = $3
            "#,
        )
        .bind(*receipt.tenant_id.as_uuid())
        .bind(*receipt.project_id.as_uuid())
        .bind(receipt.id)
        .bind(&receipt.detected_format)
        .bind(&receipt.normalized_sha256)
        .bind(receipt.normalized_chars as i64)
        .bind(receipt.segment_count as i32)
        .bind(receipt.uncertain)
        .bind(receipt.uncertainty_reason.as_deref())
        .bind(&receipt.decoded_encoding)
        .execute(&self.pool)
        .await
        .map_err(|e| UploadStoreError::Database(e.to_string()))?;
        if done.rows_affected() == 0 {
            return Err(UploadStoreError::NotFound);
        }
        Ok(())
    }
}

fn is_unique_violation(e: &sqlx::Error) -> bool {
    matches!(e, sqlx::Error::Database(d) if d.is_unique_violation())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn receipt(tenant: TenantId, project: ProjectId) -> UploadReceipt {
        UploadReceipt {
            id: Uuid::new_v4(),
            tenant_id: tenant,
            project_id: project,
            source_label: "notes.md".into(),
            declared_media_type: None,
            detected_format: "markdown".into(),
            raw_sha256: "a".repeat(64),
            raw_len: 10,
            object_ref: format!(
                "{label}-obj://sha256/{}",
                "a".repeat(64),
                label = korestra_domain::stored::label()
            ),
            normalized_sha256: "b".repeat(64),
            normalized_chars: 5,
            segment_count: 0,
            active_content_stripped: false,
            uncertain: false,
            uncertainty_reason: None,
            decoded_encoding: "utf-8".into(),
            observed_time: Utc::now(),
            event_time: None,
        }
    }

    #[test]
    fn receipts_are_tenant_and_project_scoped() {
        let tenant = TenantId::new();
        let other_tenant = TenantId::new();
        let project = ProjectId::new();
        let other_project = ProjectId::new();
        let store = MemoryUploadRegistry::new();
        let mine = receipt(tenant, project);
        store.record(mine.clone());
        store.record(receipt(other_tenant, project));
        store.record(receipt(tenant, other_project));

        assert_eq!(store.list(tenant, project).len(), 1);
        assert!(store.get(tenant, project, mine.id).is_ok());
        // Cross-tenant / cross-project lookups must NOT find it.
        assert_eq!(
            store.get(other_tenant, project, mine.id).unwrap_err(),
            UploadStoreError::NotFound
        );
        assert_eq!(
            store.get(tenant, other_project, mine.id).unwrap_err(),
            UploadStoreError::NotFound
        );
    }
}
