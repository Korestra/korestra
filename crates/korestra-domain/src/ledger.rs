// SPDX-License-Identifier: Apache-2.0
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{
    ClaimId, DecisionId, PrincipalId, ProjectId, ProposalId, RevisionId, Slug, SourceId, TenantId,
};

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum LedgerModelError {
    #[error("field '{0}' cannot be empty")]
    EmptyField(&'static str),
    #[error("invalid timestamp: {0}")]
    InvalidTimestamp(&'static str),
    #[error("invalid version: expected >= 1, got {0}")]
    InvalidVersion(u32),
    #[error("invalid action '{0}': must be 'approve', 'reject', or 'request_changes'")]
    InvalidAction(String),
}

/// A tenant root.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tenant {
    pub id: TenantId,
    pub name: String,
    pub slug: Slug,
    pub mode: String,
    pub region: String,
    pub policy_version: u32,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl Tenant {
    pub fn new(
        id: TenantId,
        name: String,
        slug: Slug,
        mode: Option<String>,
        region: Option<String>,
    ) -> Result<Self, LedgerModelError> {
        if name.trim().is_empty() {
            return Err(LedgerModelError::EmptyField("name"));
        }
        let now = Utc::now();
        Ok(Self {
            id,
            name,
            slug,
            mode: mode.unwrap_or_else(|| "local".into()),
            region: region.unwrap_or_else(|| "local".into()),
            policy_version: 1,
            created_at: now,
            updated_at: now,
        })
    }
}

/// A principal belonging to a tenant.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Principal {
    pub tenant_id: TenantId,
    pub id: PrincipalId,
    pub identity_ref: String,
    pub role: String,
    pub status: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl Principal {
    pub fn new(
        tenant_id: TenantId,
        id: PrincipalId,
        identity_ref: String,
        role: Option<String>,
        status: Option<String>,
    ) -> Result<Self, LedgerModelError> {
        if identity_ref.trim().is_empty() {
            return Err(LedgerModelError::EmptyField("identity_ref"));
        }
        let now = Utc::now();
        Ok(Self {
            tenant_id,
            id,
            identity_ref,
            role: role.unwrap_or_else(|| "owner".into()),
            status: status.unwrap_or_else(|| "active".into()),
            created_at: now,
            updated_at: now,
        })
    }
}

/// A connected or local source belonging to a project.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Source {
    pub tenant_id: TenantId,
    pub project_id: ProjectId,
    pub id: SourceId,
    pub provider: String,
    pub name: String,
    pub account: String,
    pub credential_ref: Option<String>,
    pub config: serde_json::Value,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl Source {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        tenant_id: TenantId,
        project_id: ProjectId,
        id: SourceId,
        provider: String,
        name: String,
        account: String,
        credential_ref: Option<String>,
        config: serde_json::Value,
    ) -> Result<Self, LedgerModelError> {
        if provider.trim().is_empty() {
            return Err(LedgerModelError::EmptyField("provider"));
        }
        if name.trim().is_empty() {
            return Err(LedgerModelError::EmptyField("name"));
        }
        let now = Utc::now();
        Ok(Self {
            tenant_id,
            project_id,
            id,
            provider,
            name,
            account,
            credential_ref,
            config,
            created_at: now,
            updated_at: now,
        })
    }
}

/// An observed source item revision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceRevision {
    pub tenant_id: TenantId,
    pub project_id: ProjectId,
    pub source_id: SourceId,
    pub id: RevisionId,
    pub native_version: String,
    pub item_ref: String,
    pub content_hash: String,
    pub event_timestamp: Option<DateTime<Utc>>,
    pub observed_timestamp: DateTime<Utc>,
    pub parent_revision_id: Option<RevisionId>,
    pub object_ref: Option<String>,
    pub metadata: serde_json::Value,
    pub created_at: DateTime<Utc>,
}

impl SourceRevision {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        tenant_id: TenantId,
        project_id: ProjectId,
        source_id: SourceId,
        id: RevisionId,
        native_version: String,
        item_ref: String,
        content_hash: String,
        event_timestamp: Option<DateTime<Utc>>,
        observed_timestamp: DateTime<Utc>,
        parent_revision_id: Option<RevisionId>,
        object_ref: Option<String>,
        metadata: serde_json::Value,
    ) -> Result<Self, LedgerModelError> {
        if native_version.trim().is_empty() {
            return Err(LedgerModelError::EmptyField("native_version"));
        }
        if item_ref.trim().is_empty() {
            return Err(LedgerModelError::EmptyField("item_ref"));
        }
        if content_hash.trim().is_empty() {
            return Err(LedgerModelError::EmptyField("content_hash"));
        }
        let now = Utc::now();
        Ok(Self {
            tenant_id,
            project_id,
            source_id,
            id,
            native_version,
            item_ref,
            content_hash,
            event_timestamp,
            observed_timestamp,
            parent_revision_id,
            object_ref,
            metadata,
            created_at: now,
        })
    }
}

/// A structured claim asserted about a project.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Claim {
    pub tenant_id: TenantId,
    pub project_id: ProjectId,
    pub id: ClaimId,
    pub claim_version: u32,
    pub subject: String,
    pub predicate: String,
    pub object_value: String,
    pub kind: String,
    pub modality: String,
    pub scope: String,
    pub status: String,
    pub effective_from: Option<DateTime<Utc>>,
    pub effective_to: Option<DateTime<Utc>>,
    pub recorded_at: DateTime<Utc>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl Claim {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        tenant_id: TenantId,
        project_id: ProjectId,
        id: ClaimId,
        claim_version: u32,
        subject: String,
        predicate: String,
        object_value: String,
        kind: Option<String>,
        modality: Option<String>,
        scope: Option<String>,
        status: Option<String>,
        effective_from: Option<DateTime<Utc>>,
        effective_to: Option<DateTime<Utc>>,
        recorded_at: DateTime<Utc>,
    ) -> Result<Self, LedgerModelError> {
        if subject.trim().is_empty() {
            return Err(LedgerModelError::EmptyField("subject"));
        }
        if predicate.trim().is_empty() {
            return Err(LedgerModelError::EmptyField("predicate"));
        }
        if object_value.trim().is_empty() {
            return Err(LedgerModelError::EmptyField("object_value"));
        }
        if claim_version == 0 {
            return Err(LedgerModelError::InvalidVersion(claim_version));
        }
        let now = Utc::now();
        Ok(Self {
            tenant_id,
            project_id,
            id,
            claim_version,
            subject,
            predicate,
            object_value,
            kind: kind.unwrap_or_else(|| "assertion".into()),
            modality: modality.unwrap_or_else(|| "asserted".into()),
            scope: scope.unwrap_or_else(|| "project".into()),
            status: status.unwrap_or_else(|| "draft".into()),
            effective_from,
            effective_to,
            recorded_at,
            created_at: now,
            updated_at: now,
        })
    }
}

/// A citation linking a claim to a source revision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvidenceLink {
    pub tenant_id: TenantId,
    pub project_id: ProjectId,
    pub claim_id: ClaimId,
    pub source_id: SourceId,
    pub revision_id: RevisionId,
    pub id: Uuid,
    pub locator: String,
    pub quote: String,
    pub support_relation: String,
    pub created_at: DateTime<Utc>,
}

impl EvidenceLink {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        tenant_id: TenantId,
        project_id: ProjectId,
        claim_id: ClaimId,
        source_id: SourceId,
        revision_id: RevisionId,
        locator: String,
        quote: String,
        support_relation: Option<String>,
    ) -> Result<Self, LedgerModelError> {
        if locator.trim().is_empty() {
            return Err(LedgerModelError::EmptyField("locator"));
        }
        if quote.trim().is_empty() {
            return Err(LedgerModelError::EmptyField("quote"));
        }
        Ok(Self {
            tenant_id,
            project_id,
            claim_id,
            source_id,
            revision_id,
            id: Uuid::new_v4(),
            locator,
            quote,
            support_relation: support_relation.unwrap_or_else(|| "supports".into()),
            created_at: Utc::now(),
        })
    }
}

/// A proposal for changes to the ledger requiring human review.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Proposal {
    pub tenant_id: TenantId,
    pub project_id: ProjectId,
    pub id: ProposalId,
    pub proposal_version: u32,
    pub title: String,
    pub description: String,
    pub status: String,
    pub owner_id: PrincipalId,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl Proposal {
    pub fn new(
        tenant_id: TenantId,
        project_id: ProjectId,
        id: ProposalId,
        title: String,
        description: String,
        owner_id: PrincipalId,
    ) -> Result<Self, LedgerModelError> {
        if title.trim().is_empty() {
            return Err(LedgerModelError::EmptyField("title"));
        }
        let now = Utc::now();
        Ok(Self {
            tenant_id,
            project_id,
            id,
            proposal_version: 1,
            title,
            description,
            status: "open".into(),
            owner_id,
            created_at: now,
            updated_at: now,
        })
    }
}

/// An immutable recorded review decision by a principal on a proposal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewDecision {
    pub tenant_id: TenantId,
    pub project_id: ProjectId,
    pub proposal_id: ProposalId,
    pub id: DecisionId,
    pub proposal_version: u32,
    pub actor_id: PrincipalId,
    pub action: String,
    pub rationale: String,
    pub decided_at: DateTime<Utc>,
}

impl ReviewDecision {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        tenant_id: TenantId,
        project_id: ProjectId,
        proposal_id: ProposalId,
        id: DecisionId,
        proposal_version: u32,
        actor_id: PrincipalId,
        action: String,
        rationale: String,
        decided_at: DateTime<Utc>,
    ) -> Result<Self, LedgerModelError> {
        if !["approve", "reject", "request_changes"].contains(&action.as_str()) {
            return Err(LedgerModelError::InvalidAction(action));
        }
        if rationale.trim().is_empty() {
            return Err(LedgerModelError::EmptyField("rationale"));
        }
        if proposal_version == 0 {
            return Err(LedgerModelError::InvalidVersion(proposal_version));
        }
        Ok(Self {
            tenant_id,
            project_id,
            proposal_id,
            id,
            proposal_version,
            actor_id,
            action,
            rationale,
            decided_at,
        })
    }
}

/// An outbox entry created atomically during ledger state transitions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LedgerOutboxEntry {
    pub tenant_id: TenantId,
    pub project_id: ProjectId,
    pub id: Uuid,
    pub event_type: String,
    pub payload: serde_json::Value,
    pub published: bool,
    pub created_at: DateTime<Utc>,
}

impl LedgerOutboxEntry {
    pub fn new(
        tenant_id: TenantId,
        project_id: ProjectId,
        event_type: String,
        payload: serde_json::Value,
    ) -> Result<Self, LedgerModelError> {
        if event_type.trim().is_empty() {
            return Err(LedgerModelError::EmptyField("event_type"));
        }
        Ok(Self {
            tenant_id,
            project_id,
            id: Uuid::new_v4(),
            event_type,
            payload,
            published: false,
            created_at: Utc::now(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn revision_rejects_empty_fields() {
        let err = SourceRevision::new(
            TenantId::new(),
            ProjectId::new(),
            SourceId::new(),
            RevisionId::new(),
            "".into(),
            "item".into(),
            "hash".into(),
            None,
            Utc::now(),
            None,
            None,
            serde_json::json!({}),
        )
        .unwrap_err();
        assert_eq!(err, LedgerModelError::EmptyField("native_version"));

        let err = SourceRevision::new(
            TenantId::new(),
            ProjectId::new(),
            SourceId::new(),
            RevisionId::new(),
            "v1".into(),
            "  ".into(),
            "hash".into(),
            None,
            Utc::now(),
            None,
            None,
            serde_json::json!({}),
        )
        .unwrap_err();
        assert_eq!(err, LedgerModelError::EmptyField("item_ref"));
    }

    #[test]
    fn claim_rejects_empty_fields_and_version_zero() {
        let err = Claim::new(
            TenantId::new(),
            ProjectId::new(),
            ClaimId::new(),
            0,
            "sub".into(),
            "pred".into(),
            "val".into(),
            None,
            None,
            None,
            None,
            None,
            None,
            Utc::now(),
        )
        .unwrap_err();
        assert_eq!(err, LedgerModelError::InvalidVersion(0));

        let err = Claim::new(
            TenantId::new(),
            ProjectId::new(),
            ClaimId::new(),
            1,
            "".into(),
            "pred".into(),
            "val".into(),
            None,
            None,
            None,
            None,
            None,
            None,
            Utc::now(),
        )
        .unwrap_err();
        assert_eq!(err, LedgerModelError::EmptyField("subject"));
    }

    #[test]
    fn review_decision_rejects_invalid_action() {
        let err = ReviewDecision::new(
            TenantId::new(),
            ProjectId::new(),
            ProposalId::new(),
            DecisionId::new(),
            1,
            PrincipalId::new(),
            "invalid_action".into(),
            "looks good".into(),
            Utc::now(),
        )
        .unwrap_err();
        assert_eq!(
            err,
            LedgerModelError::InvalidAction("invalid_action".into())
        );
    }
}
