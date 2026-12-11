// SPDX-License-Identifier: Apache-2.0
//! Connector-backed source executor.
//!
//! Bridges the durable job driver to real [`SourceConnector`] adapters:
//! it loads the stored source, observes the provider, persists exact-evidence
//! revisions through the ledger's blob-before-row protocol, and returns the
//! advanced cursor. The driver (in `korestra-storage`) then commits the cursor and
//! checkpoint in one fencing-checked transaction.
//!
//! Safety rules encoded here:
//! - No cursor advance on any incompleteness. `CursorUnavailable` is terminal
//!   (needs an explicit re-bootstrap); `ListingIncomplete`/`RetentionExpired`
//!   are retryable/terminal respectively and never advance the cursor.
//! - What WAS observed is always kept, even when the listing is incomplete:
//!   the items are real observations and a re-read is an idempotent
//!   duplicate.
//! - `Deferred` (a per-run bound, the cursor continues it) is a successful
//!   run that asks the driver for the next chunk; `Truncated` is recorded and
//!   never blocks.
//! - A `None` cursor means "run bootstrap", never "everything changed".
//! - Duplicate revisions (at-least-once redelivery) are treated as already
//!   recorded — idempotent effects, not errors.

use std::sync::Arc;

use async_trait::async_trait;
use korestra_connectors::{ChangePage, Gap, SourceConnector};
use korestra_domain::{ProjectId, SourceId, TenantId};
use korestra_storage::evidence::EvidenceStore;
use korestra_storage::job_driver::{JobExecError, JobOutcome, SourceExecutor};
use korestra_storage::ledger::PgLedgerStore;
use korestra_storage::JobError;

/// Builds a connector for a stored source. Split from the executor so tests
/// can inject a deterministic connector while the persistence path stays real.
#[async_trait]
pub trait ConnectorFactory: Send + Sync {
    async fn build(
        &self,
        tenant_id: TenantId,
        provider: &str,
        account: &str,
        config: &serde_json::Value,
    ) -> Result<Box<dyn SourceConnector>, JobExecError>;
}

pub struct CollectionExecutor {
    pool: sqlx::PgPool,
    evidence: Arc<EvidenceStore>,
    factory: Arc<dyn ConnectorFactory>,
}

impl CollectionExecutor {
    pub fn new(
        pool: sqlx::PgPool,
        evidence: Arc<EvidenceStore>,
        factory: Arc<dyn ConnectorFactory>,
    ) -> Self {
        Self {
            pool,
            evidence,
            factory,
        }
    }

    /// Classify provider gaps: return an error that PREVENTS cursor advance.
    /// `Ok(None)` means "safe to advance".
    fn blocking_gap(gaps: &[Gap]) -> Option<JobExecError> {
        for gap in gaps {
            match gap {
                Gap::CursorUnavailable { reason, .. } => {
                    return Some(JobExecError::CursorUnavailable(reason.clone()));
                }
                Gap::RetentionExpired { reason, .. } => {
                    return Some(JobExecError::Fatal(format!("retention_expired: {reason}")));
                }
                Gap::ListingIncomplete { reason, .. } => {
                    return Some(JobExecError::Transient(format!(
                        "listing_incomplete: {reason}"
                    )));
                }
                // A partial ACL affects authorization, not collection
                // completeness: recorded, but does not block cursor advance.
                Gap::AclPartial { .. } => {}
                // The item was observed; only part of its CONTENT could not
                // be interpreted. The uncertainty is recorded on the item,
                // and no retry can resolve it, so blocking the cursor would
                // stall the source permanently for no gain.
                Gap::ContentUncertain { .. } => {}
                Gap::Deferred { .. } | Gap::Truncated { .. } => {}
            }
        }
        None
    }

    async fn persist_page(
        &self,
        job: &korestra_storage::ClaimedJob,
        page: &ChangePage,
        observed_at: chrono::DateTime<chrono::Utc>,
    ) -> Result<(), JobExecError> {
        let store = PgLedgerStore::new(self.pool.clone());
        for item in &page.items {
            item.identity
                .validate()
                .map_err(|e| JobExecError::Fatal(format!("invalid provider identity: {e}")))?;
            let bytes = serde_json::to_vec(&item.content)
                .map_err(|e| JobExecError::Fatal(format!("serialize content: {e}")))?;
            let metadata = serde_json::json!({
                "provider": item.identity.provider,
                "account": item.identity.account,
                "title": item.title,
                "deleted": item.deleted,
                "acl": item.acl,
                "evidence_url": item.evidence_url,
                "gaps": item.gaps,
            });
            let rev = korestra_domain::SourceRevision::new(
                job.tenant_id,
                job.project_id,
                job.source_id,
                korestra_domain::RevisionId::new(),
                item.native_version.clone(),
                item.identity.namespaced_key(),
                item.content_hash.clone(),
                item.event_time,
                item.observed_time,
                None,
                None,
                metadata,
            )
            .map_err(|e| JobExecError::Fatal(format!("invalid revision: {e}")))?;
            match store
                .record_revision_with_evidence(&self.evidence, &rev, &bytes)
                .await
            {
                Ok(_) => {}
                // At-least-once redelivery: the revision already exists.
                Err(korestra_storage::ledger::LedgerError::DuplicateRevision(_)) => {}
                Err(e) => {
                    return Err(JobExecError::Fatal(format!("record revision: {e}")));
                }
            }
        }
        // Manifest object: one evidence ref describing the whole observation.
        let manifest = serde_json::json!({
            "job_id": job.id,
            "provider": page.items.first().map(|i| i.identity.provider.clone()),
            "items": page.items.len(),
            "gaps": page.gaps,
            "complete": page.complete,
            "observed_at": observed_at,
        });
        self.evidence
            .put(serde_json::to_vec(&manifest).unwrap_or_default().as_slice())
            .map_err(|e| JobExecError::Fatal(format!("manifest evidence: {e:?}")))?;
        Ok(())
    }
}

#[async_trait]
impl SourceExecutor for CollectionExecutor {
    /// One collection run, recorded as the `collect` agent's checkpoint for
    /// this source. What is
    /// read next is still decided by the source's native position; the
    /// checkpoint says when each run started and how it ended.
    async fn execute(
        &self,
        job: &korestra_storage::ClaimedJob,
        cursor_before: Option<&str>,
    ) -> Result<JobOutcome, JobExecError> {
        let (tenant, project) = (*job.tenant_id.as_uuid(), *job.project_id.as_uuid());
        let scope = job.source_id.as_uuid().to_string();
        if let Err(e) =
            crate::checkpoints::started(&self.pool, tenant, project, "collect", &scope).await
        {
            eprintln!("collect checkpoint for source {scope} not recorded: {e}");
        }
        let result = self.observe(job, cursor_before).await;
        let (status, detail) = match &result {
            Ok(o) => (
                "succeeded".to_string(),
                serde_json::json!({
                    "mode": if cursor_before.is_some() { "incremental" } else { "full" },
                    "has_cursor": o.cursor_after.is_some(),
                    "items": o.items,
                    "more": o.more,
                }),
            ),
            Err(e) => (format!("failed: {e:?}"), serde_json::json!({})),
        };
        if let Err(e) = crate::checkpoints::finished(
            &self.pool, tenant, project, "collect", &scope, &status, detail,
        )
        .await
        {
            eprintln!("collect checkpoint for source {scope} not recorded: {e}");
        }
        result
    }
}

impl CollectionExecutor {
    async fn observe(
        &self,
        job: &korestra_storage::ClaimedJob,
        cursor_before: Option<&str>,
    ) -> Result<JobOutcome, JobExecError> {
        let store = PgLedgerStore::new(self.pool.clone());
        let source = store
            .get_source(job.tenant_id, job.project_id, job.source_id)
            .await
            .map_err(|e| JobExecError::Fatal(format!("load source: {e}")))?
            .ok_or_else(|| JobExecError::Fatal("source not found for job".into()))?;

        let connector = self
            .factory
            .build(
                job.tenant_id,
                &source.provider,
                &source.account,
                &source.config,
            )
            .await?;

        let observed_at = chrono::Utc::now();
        let page = match cursor_before {
            // No cursor: bootstrap is the honest first observation.
            None => {
                let (items, gaps) = connector
                    .bootstrap()
                    .await
                    .map_err(|e| classify_connector_error(&e))?;
                // Ask the ADAPTER for its native resume cursor. Never fabricate
                // a foreign token that `changes` would reject (that would loop
                // on InvalidCursor); `None` means the next run re-bootstraps,
                // which is at-least-once and idempotent, not a fake delta.
                let cursor = connector.bootstrap_cursor(&items);
                ChangePage {
                    items,
                    cursor,
                    complete: gaps.is_empty(),
                    gaps,
                }
            }
            Some(cursor) => {
                let cursor = korestra_connectors::ChangeCursor::from_opaque(cursor)
                    .map_err(|_| JobExecError::CursorUnavailable("empty stored cursor".into()))?;
                connector
                    .changes(Some(&cursor))
                    .await
                    .map_err(|e| classify_connector_error(&e))?
            }
        };

        // A cursor that cannot be used says nothing trustworthy about what
        // was listed; only then is nothing kept.
        let blocking = Self::blocking_gap(&page.gaps);
        if let Some(err @ JobExecError::CursorUnavailable(_)) = blocking {
            return Err(err);
        }
        self.persist_page(job, &page, observed_at).await?;
        if let Some(err) = blocking {
            return Err(err);
        }
        let more =
            page.gaps.iter().any(|g| matches!(g, Gap::Deferred { .. })) && page.cursor.is_some();

        let evidence_ref = self
            .evidence
            .put(
                serde_json::to_vec(&serde_json::json!({
                    "job_id": job.id,
                    "items": page.items.len(),
                    "cursor": page.cursor.as_ref().map(|c| c.as_opaque()),
                    "observed_at": observed_at,
                }))
                .unwrap_or_default()
                .as_slice(),
            )
            .map_err(|e| JobExecError::Fatal(format!("evidence ref: {e:?}")))?;

        Ok(JobOutcome {
            evidence_ref: evidence_ref.as_str(),
            cursor_after: page.cursor.as_ref().map(|c| c.as_opaque().to_string()),
            more,
            items: page.items.len(),
        })
    }
}

/// Map a connector error into the driver's recoverable/terminal taxonomy.
fn classify_connector_error(err: &korestra_connectors::ConnectorError) -> JobExecError {
    use korestra_connectors::ConnectorError as E;
    match err {
        E::CursorUnavailable(reason) => JobExecError::CursorUnavailable(reason.clone()),
        E::AccessDenied(reason) => JobExecError::Fatal(format!("access_denied: {reason}")),
        E::CredentialRejected(reason) => {
            JobExecError::Fatal(format!("credential_rejected: {reason}"))
        }
        E::Transport(reason) => JobExecError::Transient(format!("transport: {reason}")),
        E::ListingIncomplete(reason) => {
            JobExecError::Transient(format!("listing_incomplete: {reason}"))
        }
        // A cursor the adapter cannot decode will NOT decode on retry: treat it
        // exactly like an expired cursor (terminal, explicit re-bootstrap) so a
        // corrupt/foreign checkpoint cannot spin forever.
        E::InvalidCursor => {
            JobExecError::CursorUnavailable("stored cursor rejected by adapter".into())
        }
        E::NativeIdCollision(reason) => {
            JobExecError::Fatal(format!("native_id_collision: {reason}"))
        }
    }
}

/// Convenience: build a `PgJobStore`-compatible executor state holder.
pub struct ExecutorParts {
    pub pool: sqlx::PgPool,
    pub evidence: Arc<EvidenceStore>,
}

impl ExecutorParts {
    /// Load the current persisted cursor for a job's source.
    pub async fn checkpoint(
        &self,
        tenant_id: TenantId,
        project_id: ProjectId,
        source_id: SourceId,
    ) -> Result<Option<String>, JobError> {
        korestra_storage::PgJobStore::new(self.pool.clone())
            .checkpoint(tenant_id, project_id, source_id)
            .await
    }
}
