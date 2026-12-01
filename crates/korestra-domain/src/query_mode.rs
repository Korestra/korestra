// SPDX-License-Identifier: Apache-2.0
//! Query-mode contracts for authorized retrieval.
//!
//! A retrieval request pins ALL of: tenant/project (from the non-null
//! RequestContext), review status mode (default accepted-current; pending
//! only on explicit request), release pin, and temporal interpretation
//! (Current | EffectiveAsOf | KnownAsOf). The three temporal modes are
//! distinct questions and must never be conflated (VALIDATION §4).
//!
//! Authorization is NOT part of the request: the caller (API layer) supplies
//! a RequestContext established by the server. There is no way to construct
//! a query without one.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::{ProjectId, RequestContext};

/// Which review-status universe the query sees.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ReviewMode {
    /// Approved + Current lifecycle only. THE default.
    #[default]
    AcceptedCurrent,
    /// Explicit opt-in; a pending-universe query must say so. Pending
    /// results are always labeled `pending` in responses and never
    /// rendered as accepted facts.
    PendingExplicit,
}

/// Temporal interpretation. Distinct questions (see claim_history module).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "kebab-case")]
pub enum TemporalMode {
    /// The approved current position.
    #[default]
    Current,
    /// "What was in force at instant T?" (effective interval).
    EffectiveAsOf { at: DateTime<Utc> },
    /// "What did we know at instant T?" (known_at).
    KnownAsOf { at: DateTime<Utc> },
}

/// A fully-pinned retrieval request. Server-established context is
/// non-null by construction; the project must belong to the tenant
/// (checked at execution, not assumed).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RetrievalQuery {
    pub context: RequestContext,
    pub project_id: ProjectId,
    pub review_mode: ReviewMode,
    pub temporal: TemporalMode,
    /// Pin to one published release. None = current released set.
    #[serde(default)]
    pub release_id: Option<String>,
    /// Bounded top-k; hard-capped server-side.
    #[serde(default = "default_limit")]
    pub limit: u32,
}

fn default_limit() -> u32 {
    20
}

/// Hard cap. Requests above this are rejected, not clamped silently.
pub const MAX_LIMIT: u32 = 100;

impl RetrievalQuery {
    /// Construct with server-established context. Non-null by type.
    pub fn new(context: RequestContext, project_id: ProjectId) -> Self {
        Self {
            context,
            project_id,
            review_mode: ReviewMode::default(),
            temporal: TemporalMode::default(),
            release_id: None,
            limit: default_limit(),
        }
    }

    pub fn validate(&self) -> Result<(), QueryModeError> {
        if self.limit == 0 || self.limit > MAX_LIMIT {
            return Err(QueryModeError::LimitOutOfRange(self.limit));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum QueryModeError {
    #[error("limit {0} out of range 1..={MAX_LIMIT}")]
    LimitOutOfRange(u32),
    /// A pending-universe query without the explicit flag can never be
    /// constructed; this error exists for wire-level reconstruction where
    /// the flag must match.
    #[error("pending review mode requires explicit opt-in (kebab 'pending-explicit')")]
    PendingNotExplicit,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{PrincipalId, TenantId};

    fn ctx() -> RequestContext {
        RequestContext::new(TenantId::new(), PrincipalId::new())
    }

    #[test]
    fn default_modes_are_accepted_current_with_bounded_limit() {
        let q = RetrievalQuery::new(ctx(), ProjectId::new());
        assert_eq!(q.review_mode, ReviewMode::AcceptedCurrent);
        assert_eq!(q.temporal, TemporalMode::Current);
        assert!(q.validate().is_ok());
    }

    #[test]
    fn zero_and_over_limit_are_rejected_not_clamped() {
        let tenant = TenantId::new();
        let principal = PrincipalId::new();
        let ctx = RequestContext::new(tenant, principal);
        let mut q = RetrievalQuery::new(ctx, ProjectId::new());
        q.limit = 0;
        assert!(matches!(
            q.validate(),
            Err(QueryModeError::LimitOutOfRange(0))
        ));
        q.limit = MAX_LIMIT + 1;
        assert!(q.validate().is_err());
    }

    #[test]
    fn temporal_modes_serialize_distinctly() {
        let a = serde_json::to_string(&TemporalMode::Current).unwrap();
        let t = chrono::DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let b = serde_json::to_string(&TemporalMode::EffectiveAsOf { at: t }).unwrap();
        let c = serde_json::to_string(&TemporalMode::KnownAsOf { at: t }).unwrap();
        assert_ne!(a, b);
        assert_ne!(b, c);
        // Round-trip preserves the exact instant.
        let back: TemporalMode = serde_json::from_str(&b).unwrap();
        assert_eq!(back, TemporalMode::EffectiveAsOf { at: t });
    }
}
