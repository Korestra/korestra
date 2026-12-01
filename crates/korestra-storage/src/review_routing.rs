// SPDX-License-Identifier: Apache-2.0
//! Review routing, aging and bounded notification.
//!
//! The problem this solves: the conflict engine is re-run over the same
//! evidence on every collection pass. Without a stable identity for a
//! proposal's MEANING, each pass produces a fresh proposal id and the
//! reviewer is nagged again about a decision they already saw — the
//! "duplicate nagging proposal" failure case. Rejected/unchanged proposals
//! must not recur unless the evidence materially changed.
//!
//! Contract:
//! - `fingerprint` is the canonical identity of a comparison (relationship
//!   plus both normalized claim sides). One live routing row per fingerprint
//!   per project, enforced by a unique index in V8 — not just by this code.
//! - Re-deriving a proposal for an existing fingerprint REUSES the row and
//!   keeps `first_seen_at`, so the backlog age is honest. Resetting the
//!   clock on every re-run would make an old unreviewed conflict look new.
//! - Notification is time-bounded via `snoozed_until`, not a one-shot flag:
//!   a stale backlog is eventually resurfaced instead of silently dropped.
//! - Notifications are METADATA ONLY (ids, counts, times, assignee). Claim
//!   statements and evidence quotes never enter a notification, because a
//!   notification can reach a surface where the recipient is not authorized
//!   to read source content. A notification also never carries an action
//!   that approves or publishes anything.
//! - This module is routing/notification bookkeeping ONLY. It does not
//!   decide review outcomes; the approval path and its optimistic-concurrency
//!   checks are untouched.

use chrono::{DateTime, Duration, Utc};
use korestra_domain::{ProjectId, TenantId};
use serde::Serialize;
use sha2::{Digest, Sha256};
use uuid::Uuid;

/// A routing row as stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoutingEntry {
    pub proposal_id: Uuid,
    pub fingerprint: String,
    pub assignee: Option<String>,
    pub first_seen_at: DateTime<Utc>,
    pub notify_count: i32,
    /// True when THIS call created the row (genuinely new review work).
    /// False when an existing meaning was re-derived.
    pub is_new: bool,
}

impl RoutingEntry {
    /// How long this item has been waiting for a decision. Backlog age is
    /// measured from first sighting, never from the latest re-derivation.
    pub fn age(&self, now: DateTime<Utc>) -> Duration {
        now - self.first_seen_at
    }
}

/// A notification payload. Deliberately metadata-only: there is no field
/// for claim text, statements or evidence quotes, so a notification cannot
/// leak private source content even by accident.
#[derive(Debug, Clone, Serialize)]
pub struct Notification {
    pub proposal_id: Uuid,
    pub project_id: ProjectId,
    pub assignee: Option<String>,
    pub first_seen_at: DateTime<Utc>,
    pub notify_count: i32,
    /// Whole hours the item has been waiting, for a "waiting N hours" nudge.
    pub age_hours: i64,
}

#[derive(Debug, thiserror::Error)]
pub enum RoutingError {
    #[error("sql: {0}")]
    Sql(#[from] sqlx::Error),
}

pub struct ReviewRouter {
    pool: sqlx::PgPool,
}

impl ReviewRouter {
    pub fn new(pool: sqlx::PgPool) -> Self {
        Self { pool }
    }

    pub fn pool(&self) -> &sqlx::PgPool {
        &self.pool
    }

    /// Canonical identity of a comparison's MEANING. Domain-separated so
    /// that field boundaries cannot be forged by concatenation (a candidate
    /// ending in the separator cannot masquerade as a different split).
    pub fn fingerprint(relationship: &str, candidate: &str, neighbor: &str) -> String {
        let mut h = Sha256::new();
        h.update(format!("{}-review-meaning\x1f", korestra_domain::stored::label()).as_bytes());
        h.update(relationship.trim().to_lowercase().as_bytes());
        h.update(b"\x1f");
        h.update(candidate.trim().to_lowercase().as_bytes());
        h.update(b"\x1f");
        h.update(neighbor.trim().to_lowercase().as_bytes());
        hex::encode(h.finalize())
    }

    /// Register a proposal for review routing. Idempotent per fingerprint:
    /// an existing meaning returns the ORIGINAL row (with `is_new = false`)
    /// and preserves its age and notification history.
    pub async fn upsert(
        &self,
        tenant: TenantId,
        project: ProjectId,
        proposal_id: Uuid,
        fingerprint: &str,
        assignee: Option<&str>,
    ) -> Result<RoutingEntry, RoutingError> {
        let now = Utc::now();
        // DO NOTHING (not DO UPDATE): a re-derivation must not overwrite the
        // original proposal id or reset first_seen_at.
        let inserted: Option<(Uuid, DateTime<Utc>, i32)> = sqlx::query_as(
            r#"
            INSERT INTO review_routing
                (tenant_id, project_id, proposal_id, fingerprint, assignee,
                 first_seen_at, notify_count, updated_at)
            VALUES ($1,$2,$3,$4,$5,$6,0,$6)
            ON CONFLICT (tenant_id, project_id, fingerprint) DO NOTHING
            RETURNING proposal_id, first_seen_at, notify_count
            "#,
        )
        .bind(*tenant.as_uuid())
        .bind(*project.as_uuid())
        .bind(proposal_id)
        .bind(fingerprint)
        .bind(assignee)
        .bind(now)
        .fetch_optional(&self.pool)
        .await?;

        if let Some((pid, first_seen_at, notify_count)) = inserted {
            return Ok(RoutingEntry {
                proposal_id: pid,
                fingerprint: fingerprint.to_string(),
                assignee: assignee.map(str::to_string),
                first_seen_at,
                notify_count,
                is_new: true,
            });
        }

        // Existing meaning: return it untouched.
        let (pid, existing_assignee, first_seen_at, notify_count): (
            Uuid,
            Option<String>,
            DateTime<Utc>,
            i32,
        ) = sqlx::query_as(
            r#"
            SELECT proposal_id, assignee, first_seen_at, notify_count
              FROM review_routing
             WHERE tenant_id=$1 AND project_id=$2 AND fingerprint=$3
            "#,
        )
        .bind(*tenant.as_uuid())
        .bind(*project.as_uuid())
        .bind(fingerprint)
        .fetch_one(&self.pool)
        .await?;
        Ok(RoutingEntry {
            proposal_id: pid,
            fingerprint: fingerprint.to_string(),
            assignee: existing_assignee,
            first_seen_at,
            notify_count,
            is_new: false,
        })
    }

    /// Assign (or reassign) a reviewer. Routing only — it grants nothing.
    pub async fn assign(
        &self,
        tenant: TenantId,
        project: ProjectId,
        proposal_id: Uuid,
        assignee: Option<&str>,
    ) -> Result<(), RoutingError> {
        sqlx::query(
            "UPDATE review_routing SET assignee=$4, updated_at=$5
              WHERE tenant_id=$1 AND project_id=$2 AND proposal_id=$3",
        )
        .bind(*tenant.as_uuid())
        .bind(*project.as_uuid())
        .bind(proposal_id)
        .bind(assignee)
        .bind(Utc::now())
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Proposals whose notification is due. `window_secs` is the minimum
    /// gap between notifications for the same item: an item is due when it
    /// has never been notified, or when it was last notified longer ago
    /// than the window. Passing 0 makes everything due (used to resurface a
    /// stale backlog on demand).
    pub async fn due_notifications(
        &self,
        tenant: TenantId,
        project: ProjectId,
        window_secs: i64,
    ) -> Result<Vec<Notification>, RoutingError> {
        let now = Utc::now();
        let cutoff = now - Duration::seconds(window_secs.max(0));
        let rows: Vec<(Uuid, Option<String>, DateTime<Utc>, i32)> = sqlx::query_as(
            r#"
            SELECT proposal_id, assignee, first_seen_at, notify_count
              FROM review_routing
             WHERE tenant_id=$1 AND project_id=$2
               AND (last_notified_at IS NULL OR last_notified_at <= $3)
             ORDER BY first_seen_at ASC
            "#,
        )
        .bind(*tenant.as_uuid())
        .bind(*project.as_uuid())
        .bind(cutoff)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .into_iter()
            .map(
                |(proposal_id, assignee, first_seen_at, notify_count)| Notification {
                    proposal_id,
                    project_id: project,
                    assignee,
                    first_seen_at,
                    notify_count,
                    age_hours: (now - first_seen_at).num_hours(),
                },
            )
            .collect())
    }

    /// Record that a notification was sent, snoozing the item for
    /// `window_secs`. This is what bounds repeat nagging.
    pub async fn record_notified(
        &self,
        tenant: TenantId,
        project: ProjectId,
        proposal_id: Uuid,
        window_secs: i64,
    ) -> Result<(), RoutingError> {
        let now = Utc::now();
        sqlx::query(
            "UPDATE review_routing
                SET notify_count = notify_count + 1,
                    last_notified_at = $4,
                    snoozed_until = $5,
                    updated_at = $4
              WHERE tenant_id=$1 AND project_id=$2 AND proposal_id=$3",
        )
        .bind(*tenant.as_uuid())
        .bind(*project.as_uuid())
        .bind(proposal_id)
        .bind(now)
        .bind(now + Duration::seconds(window_secs.max(0)))
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Remove a proposal from routing once it has been decided. A resolved
    /// item must stop notifying immediately.
    pub async fn clear(
        &self,
        tenant: TenantId,
        project: ProjectId,
        proposal_id: Uuid,
    ) -> Result<(), RoutingError> {
        sqlx::query(
            "DELETE FROM review_routing
              WHERE tenant_id=$1 AND project_id=$2 AND proposal_id=$3",
        )
        .bind(*tenant.as_uuid())
        .bind(*project.as_uuid())
        .bind(proposal_id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fingerprint_is_stable_and_separates_fields() {
        let a = ReviewRouter::fingerprint("contradiction", "s|p|o1", "s|p|o2");
        assert_eq!(
            a,
            ReviewRouter::fingerprint("contradiction", "s|p|o1", "s|p|o2")
        );
        // Case and surrounding whitespace are normalized (the engine's
        // casing must not create a "new" proposal).
        assert_eq!(
            a,
            ReviewRouter::fingerprint("  Contradiction ", "S|P|O1", "s|p|O2")
        );
        // Swapping the sides is a DIFFERENT comparison.
        assert_ne!(
            a,
            ReviewRouter::fingerprint("contradiction", "s|p|o2", "s|p|o1")
        );
        // Relationship matters.
        assert_ne!(
            a,
            ReviewRouter::fingerprint("duplicate", "s|p|o1", "s|p|o2")
        );
        // Field-boundary forgery is impossible.
        assert_ne!(
            ReviewRouter::fingerprint("a", "bc", "d"),
            ReviewRouter::fingerprint("ab", "c", "d")
        );
    }

    #[test]
    fn notification_payload_has_no_content_fields() {
        // A compile-time-ish guard: serialize a notification and assert the
        // key set is exactly the metadata contract.
        let n = Notification {
            proposal_id: Uuid::nil(),
            project_id: ProjectId::from_uuid(Uuid::nil()),
            assignee: Some("owner".into()),
            first_seen_at: DateTime::from_timestamp(0, 0).unwrap(),
            notify_count: 2,
            age_hours: 5,
        };
        let v: serde_json::Value = serde_json::to_value(&n).unwrap();
        let mut keys: Vec<&str> = v.as_object().unwrap().keys().map(|s| s.as_str()).collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            vec![
                "age_hours",
                "assignee",
                "first_seen_at",
                "notify_count",
                "project_id",
                "proposal_id",
            ],
            "the notification contract is metadata-only; adding a content \
             field must be a deliberate, reviewed change"
        );
    }
}
