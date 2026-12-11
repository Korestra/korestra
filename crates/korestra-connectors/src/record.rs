// SPDX-License-Identifier: Apache-2.0
//! Common typed records and explicit gaps.
//!
//! Adapters return THESE shapes — source-specific payloads stop at the
//! adapter boundary. Gaps are explicit values, so "we could not see
//! everything" is never silently interpreted as "everything was deleted".

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::identity::ProviderIdentity;

/// Who can see an item AT OBSERVATION TIME (snapshot semantics, not a delta).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AclSnapshot {
    /// Visibility class the provider reports.
    pub visibility: AclVisibility,
    /// Normalized principal refs allowed (provider-account scoped); empty for
    /// public items. Raw ACL payloads stay in `raw` on the item metadata.
    #[serde(default)]
    pub allowed: Vec<String>,
    /// True when the adapter could NOT fully read the ACL (partial ACLs are
    /// uncertainty, never broadened silently).
    pub incomplete: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AclVisibility {
    Public,
    Restricted,
    Private,
}

/// An explicit information gap. Never inferred-away; surfaced to the ledger.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Gap {
    /// A listing ended early / was denied — the adapter does NOT know what
    /// else exists. Reconciliation must not treat this as deletions.
    ListingIncomplete { scope: String, reason: String },
    /// The provider expired/recycled the delta cursor; a full re-bootstrap is
    /// required before any deletion assertions.
    CursorUnavailable { scope: String, reason: String },
    /// ACLs could not be fully resolved for these items.
    AclPartial { scope: String, reason: String },
    /// Content retained by the provider is already gone (retention window);
    /// the historical gap is permanent.
    RetentionExpired { scope: String, reason: String },
    /// The item WAS observed, but part of its content could not be
    /// interpreted (unrecognized markup, an unsupported embed). This says
    /// nothing about what else exists, so it must not be confused with
    /// `ListingIncomplete`: retrying cannot change it, and treating it as an
    /// incomplete listing stalls collection forever while the uncertainty
    /// itself is already recorded on the item.
    ContentUncertain { scope: String, reason: String },
    /// This run stopped ON PURPOSE at a per-run bound (issues, pages,
    /// messages, commits) and the returned cursor records exactly where the
    /// next run continues. Nothing is unknown: the rest is simply read by the
    /// next chunk, so it never blocks the cursor.
    Deferred { scope: String, reason: String },
    /// The provider or a policy bound hides part of this and no retry
    /// changes that (a tree past GitHub's own limit, a changelog past its
    /// page bound). Recorded; never blocks collection; never a deletion.
    Truncated { scope: String, reason: String },
}

impl Gap {
    pub fn scope(&self) -> &str {
        match self {
            Gap::ListingIncomplete { scope, .. }
            | Gap::CursorUnavailable { scope, .. }
            | Gap::AclPartial { scope, .. }
            | Gap::RetentionExpired { scope, .. }
            | Gap::ContentUncertain { scope, .. }
            | Gap::Deferred { scope, .. }
            | Gap::Truncated { scope, .. } => scope,
        }
    }
}

/// A normalized source item revision — the ONLY shape that crosses from an
/// adapter into the ledger pipeline.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NormalizedItem {
    /// Full tenant/provider/account/native_id identity.
    pub identity: ProviderIdentity,
    /// Provider's revision token for THIS content (never a timestamp alone).
    pub native_version: String,
    /// SHA-256 hex of the normalized content bytes.
    pub content_hash: String,
    /// When the change happened AT the provider. `None` = genuinely unknown
    /// (unknowns remain unknown; observers must not guess clock values).
    pub event_time: Option<DateTime<Utc>>,
    /// When OUR collector observed it (always known).
    pub observed_time: DateTime<Utc>,
    /// Item is a deletion tombstone (only trustworthy when the provider
    /// reports deletes AND the listing was complete).
    pub deleted: bool,
    /// Human-facing title/summary for listings (normalized, not evidence).
    pub title: Option<String>,
    /// ACL snapshot at observation time.
    pub acl: AclSnapshot,
    /// Gaps attached to this specific item (empty = fully observed).
    #[serde(default)]
    pub gaps: Vec<Gap>,
    /// Exact provider URL to view this revision (evidence provenance).
    pub evidence_url: Option<String>,
    /// Normalized content payload (serde). Exact raw bytes go to the evidence
    /// object store via the revision pipeline, not through this struct.
    pub content: serde_json::Value,
}

impl NormalizedItem {
    pub fn content_hash_of(content: &serde_json::Value) -> String {
        use sha2::{Digest, Sha256};
        let bytes = serde_json::to_vec(content).unwrap_or_default();
        let mut hasher = Sha256::new();
        hasher.update(&bytes);
        hex::encode(hasher.finalize())
    }
}

/// Opaque, resumable change cursor. Adapters define their own wire format;
/// the SDK only requires round-trip fidelity and honest expiry reporting.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChangeCursor {
    opaque: String,
}

impl ChangeCursor {
    pub fn from_opaque(value: &str) -> Result<Self, crate::ConnectorError> {
        if value.trim().is_empty() {
            return Err(crate::ConnectorError::InvalidCursor);
        }
        Ok(Self {
            opaque: value.to_string(),
        })
    }

    pub fn as_opaque(&self) -> &str {
        &self.opaque
    }
}

/// One bounded page of changes.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChangePage {
    pub items: Vec<NormalizedItem>,
    /// Cursor to resume from. `None` + `complete == false` = the provider
    /// gave no way to continue: a [`Gap::CursorUnavailable`] MUST accompany it.
    pub cursor: Option<ChangeCursor>,
    /// Explicit gaps observed while producing this page.
    pub gaps: Vec<Gap>,
    /// True ONLY when the adapter knows the listing is complete (no denial,
    /// no truncation, no partial ACL masking). Never defaulted to true.
    pub complete: bool,
}

#[cfg(test)]
mod tests {
    use super::*;
    use korestra_domain::TenantId;
    use uuid::Uuid;

    fn item_identity() -> ProviderIdentity {
        ProviderIdentity::new(TenantId::from_uuid(Uuid::new_v4()), "github", "org", "42")
    }

    #[test]
    fn gap_serialization_roundtrips_with_kind_tag() {
        let gap = Gap::ListingIncomplete {
            scope: "issues".into(),
            reason: "HTTP 403 on page 3".into(),
        };
        let json = serde_json::to_string(&gap).unwrap();
        assert!(json.contains("\"kind\":\"listing_incomplete\""));
        let back: Gap = serde_json::from_str(&json).unwrap();
        assert_eq!(back, gap);
        assert_eq!(back.scope(), "issues");
    }

    #[test]
    fn normalized_item_serializes_normalized_shape() {
        let item = NormalizedItem {
            identity: item_identity(),
            native_version: "git:9f3a12".into(),
            content_hash: NormalizedItem::content_hash_of(&serde_json::json!({"k": "v"})),
            event_time: None, // unknown stays unknown
            observed_time: Utc::now(),
            deleted: false,
            title: Some("Issue #42".into()),
            acl: AclSnapshot {
                visibility: AclVisibility::Restricted,
                allowed: vec!["team:core".into()],
                incomplete: false,
            },
            gaps: vec![],
            evidence_url: Some("https://github.com/org/repo/issues/42".into()),
            content: serde_json::json!({"k": "v"}),
        };
        let json = serde_json::to_string(&item).unwrap();
        let back: NormalizedItem = serde_json::from_str(&json).unwrap();
        assert_eq!(back, item);
        assert!(back.event_time.is_none());
    }

    #[test]
    fn empty_cursor_string_rejected() {
        assert!(matches!(
            ChangeCursor::from_opaque("  "),
            Err(crate::ConnectorError::InvalidCursor)
        ));
        assert!(ChangeCursor::from_opaque("opaque-token").is_ok());
    }
}
