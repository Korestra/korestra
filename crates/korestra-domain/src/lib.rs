// SPDX-License-Identifier: Apache-2.0
//! Korestra domain core: identity, request context and validation rules.
//!
//! Domain crate depends on NO HTTP framework, NO database driver and NO
//! provider SDK (pack invariant: domain modules depend on ports only).

pub mod authz;
pub mod claim_history;
pub mod conflict;
pub mod environment;
pub mod evidence;
mod ids;
pub mod ledger;
pub mod links;
mod manifest;
pub mod project;
pub mod query_mode;
mod slug;
pub mod stored;

pub use evidence::{
    parse_credential_ref, parse_object_ref, CredentialRef, CredentialRefError, EvidenceObjectRef,
    ObjectRefError,
};
pub use ids::{
    ClaimId, ComponentId, DecisionId, OrganizationId, PrincipalId, ProjectId, ProposalId,
    RevisionId, SourceId, TenantId,
};
pub use ledger::{
    Claim, EvidenceLink, LedgerModelError, LedgerOutboxEntry, Principal, Proposal, ReviewDecision,
    Source, SourceRevision, Tenant,
};
pub use links::{link_for, parse_link, parse_links, split_links, ProjectLink, ACCEPTED_LINK_FORMS};
pub use manifest::ProjectManifest;
pub use project::{
    validate_component_relative_path, validate_local_path, Component, Project, ProjectError,
    ProjectSettingsUpdate,
};
pub use query_mode::{QueryModeError, RetrievalQuery, ReviewMode, TemporalMode, MAX_LIMIT};
pub use slug::{Slug, SlugError, SLUG_MAX_LEN};

use serde::{Deserialize, Serialize};

/// The product's display name as a literal, for `concat!` in constant text.
/// This is the one place the name is written; everything a person reads takes
/// it from here or from [`PRODUCT`].
#[macro_export]
macro_rules! product {
    () => {
        "Korestra"
    };
}

/// The product's display name.
pub const PRODUCT: &str = product!();

/// Non-null tenant + principal context carried by every request and job.
/// The type system enforces presence: there is no Optional/nullable variant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequestContext {
    pub tenant_id: TenantId,
    pub principal_id: PrincipalId,
}

impl RequestContext {
    pub fn new(tenant_id: TenantId, principal_id: PrincipalId) -> Self {
        Self {
            tenant_id,
            principal_id,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn context_is_non_null_by_construction_and_roundtrips() {
        let ctx = RequestContext::new(TenantId::new(), PrincipalId::new());
        let json = serde_json::to_string(&ctx).unwrap();
        let back: RequestContext = serde_json::from_str(&json).unwrap();
        assert_eq!(ctx, back);
    }

    #[test]
    fn context_deserialization_fails_when_tenant_missing() {
        // negative case: a payload without tenant_id must NOT deserialize
        let json = r#"{"principal_id":"00000000-0000-0000-0000-000000000001"}"#;
        let err = serde_json::from_str::<RequestContext>(json).unwrap_err();
        assert!(err.to_string().contains("tenant_id"));
    }

    #[test]
    fn slug_accepts_normal_names() {
        for ok in ["payments", "core-api", "a", "proj-123", "x9"] {
            assert!(Slug::parse(ok).is_ok(), "{ok} should be valid");
        }
    }

    #[test]
    fn slug_rejects_unsafe_and_malformed_names() {
        // negative cases incl. traversal-like and collision-prone values
        for bad in [
            "",
            "-",
            "-abc",
            "abc-",
            "a--b",
            "../evil",
            "..",
            ".",
            "AB",
            "a b",
            "a_b",
            "ünïcode",
            "a".repeat(65).as_str(),
        ] {
            assert!(Slug::parse(bad).is_err(), "{bad:?} should be rejected");
        }
    }
}
