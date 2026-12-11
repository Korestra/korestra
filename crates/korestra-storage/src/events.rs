// SPDX-License-Identifier: Apache-2.0
//! Durable source-event (webhook) inbox.
//!
//! Why this exists: providers deliver at-least-once. The pre-existing
//! GitHub helper (`korestra_connector_github::webhook::DedupeSet`) is a
//! process-local `HashSet`, so a restart forgot every delivery and a
//! redelivery appended duplicate work. Durable dedupe belongs in SQL,
//! which is the canonical store.
//!
//! Contract:
//! - The receipt is committed BEFORE the request is acknowledged. A crash
//!   after ack must never lose a delivery we claimed to have taken.
//! - The dedupe key covers (provider, delivery id, body digest). A replay
//!   collides on a unique index and is reported as `Duplicate` — it does
//!   not append work and is not an error.
//! - Signature verification happens on the EXACT raw bytes, upstream of
//!   this module (see `verify_signature`), and its outcome arrives here as
//!   `Verification`. A rejected delivery is RECORDED (an attack must be
//!   visible) but is never processable: the V8 CHECK constraint
//!   `ck_inbox_only_verified_processed` enforces that in the schema, not
//!   just in this code.
//! - The raw body is NEVER persisted. Provider payloads are private source
//!   content; only a SHA-256 digest is stored, which is enough to decide
//!   replay/equality.
//! - Receiving an event does not reconcile inline. Accepted rows are a work
//!   queue that the existing collection job path drains, so provider latency
//!   cannot stall the HTTP handler and reconciliation stays idempotent.

use chrono::Utc;
use hmac::{Hmac, Mac};
use korestra_domain::{ProjectId, SourceId, TenantId};
use sha2::{Digest, Sha256};
use uuid::Uuid;

/// Outcome of a signature check, decided on the exact raw request bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verification {
    /// The signature matched a configured secret.
    Verified,
    /// A signature was present and did NOT match (forged or tampered).
    Rejected(String),
    /// No secret is configured for this source, so authenticity cannot be
    /// established. Deliberately distinct from `Verified`: an unverifiable
    /// delivery is never trusted, and distinct from `Rejected`: it is not
    /// evidence of an attack.
    Unverifiable(String),
}

impl Verification {
    fn as_str(&self) -> &'static str {
        match self {
            Verification::Verified => "verified",
            Verification::Rejected(_) => "rejected",
            Verification::Unverifiable(_) => "unverifiable",
        }
    }

    fn reason(&self) -> Option<&str> {
        match self {
            Verification::Verified => None,
            Verification::Rejected(r) | Verification::Unverifiable(r) => Some(r.as_str()),
        }
    }
}

/// One inbound delivery, as received.
#[derive(Debug, Clone)]
pub struct EventReceipt {
    pub tenant_id: TenantId,
    pub project_id: ProjectId,
    pub source_id: SourceId,
    pub provider: String,
    /// Provider delivery identity (e.g. `X-GitHub-Delivery`).
    pub delivery_id: String,
    pub event_type: String,
    /// Exact raw body. Used for the digest and signature check; NOT stored.
    pub body: Vec<u8>,
    pub verification: Verification,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReceiptOutcome {
    /// Newly recorded and queued as work.
    Accepted,
    /// Already seen (at-least-once redelivery). No new work.
    Duplicate,
    /// Recorded for audit but refused: not verified, never processed.
    Refused,
}

#[derive(Debug, thiserror::Error)]
pub enum EventError {
    #[error("sql: {0}")]
    Sql(#[from] sqlx::Error),
}

/// Stable dedupe key. Includes the body digest so a provider that reuses a
/// delivery id for different content cannot mask a distinct event, and a
/// domain separator so keys cannot collide across providers.
pub fn dedupe_key(provider: &str, delivery_id: &str, body: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(format!("{}-source-event\x1f", korestra_domain::stored::label()).as_bytes());
    h.update(provider.as_bytes());
    h.update(b"\x1f");
    h.update(delivery_id.as_bytes());
    h.update(b"\x1f");
    h.update(payload_digest(body).as_bytes());
    hex::encode(h.finalize())
}

/// SHA-256 of the exact body bytes, hex encoded.
pub fn payload_digest(body: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(body);
    hex::encode(h.finalize())
}

/// Verify an HMAC-SHA256 provider signature over the EXACT raw bytes.
///
/// Two properties matter and both are delegated to vetted crates rather
/// than hand-rolled: the MAC itself (`hmac`) and the comparison, which is
/// constant-time via `Mac::verify_slice` — a byte-by-byte `==` on a MAC
/// leaks position information through timing.
///
/// `header` accepts a bare hex digest or a `sha256=<hex>` prefixed value
/// (the form GitHub sends).
pub fn verify_signature(secret: &[u8], body: &[u8], header: &str) -> Verification {
    if secret.is_empty() {
        return Verification::Unverifiable("no signing secret configured for source".into());
    }
    let hex_part = header.strip_prefix("sha256=").unwrap_or(header).trim();
    let Ok(provided) = hex::decode(hex_part) else {
        return Verification::Rejected("signature header is not valid hex".into());
    };
    let Ok(mut mac) = Hmac::<Sha256>::new_from_slice(secret) else {
        return Verification::Rejected("signing secret rejected by MAC".into());
    };
    mac.update(body);
    match mac.verify_slice(&provided) {
        Ok(()) => Verification::Verified,
        Err(_) => Verification::Rejected("signature mismatch".into()),
    }
}

pub struct EventInbox {
    pool: sqlx::PgPool,
}

impl EventInbox {
    pub fn new(pool: sqlx::PgPool) -> Self {
        Self { pool }
    }

    pub fn pool(&self) -> &sqlx::PgPool {
        &self.pool
    }

    /// Durably record a delivery. Returns whether it became work, was a
    /// replay, or was refused. Call this BEFORE acknowledging the request.
    pub async fn record(&self, r: &EventReceipt) -> Result<ReceiptOutcome, EventError> {
        let now = Utc::now();
        let key = dedupe_key(&r.provider, &r.delivery_id, &r.body);
        let digest = payload_digest(&r.body);
        let verified = r.verification == Verification::Verified;
        // A verified delivery becomes pending work; anything else is
        // terminal-refused. The schema CHECK also forbids processing a
        // non-verified row, so this cannot drift.
        let (process_state, refusal_reason) = if verified {
            ("pending", None)
        } else {
            (
                "refused",
                Some(
                    r.verification
                        .reason()
                        .unwrap_or("delivery not verified")
                        .to_string(),
                ),
            )
        };
        let inserted: Option<(Uuid,)> = sqlx::query_as(
            r#"
            INSERT INTO source_event_inbox
                (tenant_id, project_id, source_id, id, provider, delivery_id, dedupe_key,
                 event_type, payload_digest, verification, process_state, refusal_reason,
                 received_at, verified_at)
            VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14)
            ON CONFLICT (tenant_id, project_id, source_id, dedupe_key) DO NOTHING
            RETURNING id
            "#,
        )
        .bind(*r.tenant_id.as_uuid())
        .bind(*r.project_id.as_uuid())
        .bind(*r.source_id.as_uuid())
        .bind(Uuid::new_v4())
        .bind(&r.provider)
        .bind(&r.delivery_id)
        .bind(&key)
        .bind(&r.event_type)
        .bind(&digest)
        .bind(r.verification.as_str())
        .bind(process_state)
        .bind(refusal_reason)
        .bind(now)
        .bind(verified.then_some(now))
        .fetch_optional(&self.pool)
        .await?;

        match inserted {
            // The unique index absorbed it: this is a redelivery.
            None => Ok(ReceiptOutcome::Duplicate),
            Some(_) if verified => Ok(ReceiptOutcome::Accepted),
            Some(_) => Ok(ReceiptOutcome::Refused),
        }
    }

    /// Drain up to `limit` pending (verified) deliveries for one source.
    /// Refused/processed rows are never returned.
    pub async fn claim_pending(
        &self,
        tenant: TenantId,
        project: ProjectId,
        source: SourceId,
        limit: i64,
    ) -> Result<Vec<Uuid>, EventError> {
        let rows: Vec<(Uuid,)> = sqlx::query_as(
            r#"
            SELECT id FROM source_event_inbox
             WHERE tenant_id=$1 AND project_id=$2 AND source_id=$3
               AND process_state='pending' AND verification='verified'
             ORDER BY received_at ASC
             LIMIT $4
            "#,
        )
        .bind(*tenant.as_uuid())
        .bind(*project.as_uuid())
        .bind(*source.as_uuid())
        .bind(limit)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.into_iter().map(|(id,)| id).collect())
    }

    /// Mark a delivery processed. Idempotent: re-marking is a no-op.
    pub async fn mark_processed(
        &self,
        tenant: TenantId,
        project: ProjectId,
        source: SourceId,
        id: Uuid,
    ) -> Result<(), EventError> {
        sqlx::query(
            "UPDATE source_event_inbox
                SET process_state='processed', processed_at=$5
              WHERE tenant_id=$1 AND project_id=$2 AND source_id=$3 AND id=$4
                AND process_state='pending' AND verification='verified'",
        )
        .bind(*tenant.as_uuid())
        .bind(*project.as_uuid())
        .bind(*source.as_uuid())
        .bind(id)
        .bind(Utc::now())
        .execute(&self.pool)
        .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signature_verification_accepts_valid_and_rejects_forged() {
        let secret = b"local-test-secret";
        let body = br#"{"ref":"refs/heads/main"}"#;
        let mut mac = Hmac::<Sha256>::new_from_slice(secret).unwrap();
        mac.update(body);
        let good = hex::encode(mac.finalize().into_bytes());

        assert_eq!(
            verify_signature(secret, body, &good),
            Verification::Verified
        );
        // GitHub's prefixed form is accepted too.
        assert_eq!(
            verify_signature(secret, body, &format!("sha256={good}")),
            Verification::Verified
        );

        // FORGED: right shape, wrong MAC.
        let forged = "0".repeat(64);
        assert!(matches!(
            verify_signature(secret, body, &forged),
            Verification::Rejected(_)
        ));
        // TAMPERED body under a previously-valid signature.
        assert!(matches!(
            verify_signature(secret, b"{\"ref\":\"refs/heads/evil\"}", &good),
            Verification::Rejected(_)
        ));
        // Wrong secret.
        assert!(matches!(
            verify_signature(b"other-secret", body, &good),
            Verification::Rejected(_)
        ));
        // Malformed header is refused, not treated as unverifiable.
        assert!(matches!(
            verify_signature(secret, body, "not-hex!!"),
            Verification::Rejected(_)
        ));
        // No secret: honestly unverifiable, never "verified".
        assert!(matches!(
            verify_signature(b"", body, &good),
            Verification::Unverifiable(_)
        ));
    }

    #[test]
    fn dedupe_key_separates_providers_ids_and_bodies() {
        let a = dedupe_key("github", "d1", b"body");
        // Same inputs -> same key (a replay is recognisable).
        assert_eq!(a, dedupe_key("github", "d1", b"body"));
        // Any component changing yields a different key.
        assert_ne!(a, dedupe_key("slack", "d1", b"body"));
        assert_ne!(a, dedupe_key("github", "d2", b"body"));
        assert_ne!(a, dedupe_key("github", "d1", b"other"));
        // Domain separation: concatenation ambiguity cannot collide.
        assert_ne!(
            dedupe_key("git", "hubd1", b"body"),
            dedupe_key("github", "d1", b"body")
        );
    }
}
