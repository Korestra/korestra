// SPDX-License-Identifier: Apache-2.0
//! Capability manifest schema for source connectors.
//!
//! Every adapter publishes what it supports and — explicitly — what it does
//! NOT. Unknowns stay unknown: a feature left `false`/absent is a published
//! limitation, never silently assumed.

use serde::{Deserialize, Serialize};

/// Schema version of the capability manifest itself.
pub const CAPABILITY_MANIFEST_VERSION: u32 = 1;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapabilityManifest {
    #[serde(default = "default_manifest_version")]
    pub manifest_version: u32,
    pub provider: String,
    pub features: ConnectorFeatures,
    pub pagination: PaginationPolicy,
    /// Published limitations (human-readable, machine-listable). "Unknowns
    /// remain unknown": anything not supported must be listed here or by a
    /// `false` feature flag — never assumed.
    #[serde(default)]
    pub limitations: Vec<String>,
}

fn default_manifest_version() -> u32 {
    CAPABILITY_MANIFEST_VERSION
}

/// Which connector obligations this adapter can fulfill.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConnectorFeatures {
    /// Native revision identity available (not timestamp-only).
    pub revisions: bool,
    /// Incremental change/delta stream with resumable cursors.
    pub deltas: bool,
    /// Provider reports deletions (tombstones) — otherwise reconciliation
    /// cannot assert deletions and must publish gaps instead.
    pub deletes: bool,
    /// Per-item ACL/visibility snapshot available.
    pub acls: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaginationPolicy {
    /// "cursor" (opaque, resumable) or "offset" (fragile — limitations apply).
    pub kind: String,
    pub max_page_size: u32,
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum CapabilityError {
    #[error("unsupported capability manifest version: {0}")]
    UnsupportedVersion(u32),
    #[error("provider must not be empty")]
    EmptyProvider,
    #[error("pagination kind '{0}' is not a recognized policy")]
    UnknownPaginationKind(String),
    #[error("max_page_size must be >= 1")]
    InvalidPageSize,
}

impl CapabilityManifest {
    /// Validate a manifest against this SDK's schema version and invariants.
    /// Adapters may be NEWER than the SDK (forward-compatible read) but never
    /// silently load a manifest the SDK cannot interpret.
    pub fn validate(&self) -> Result<(), CapabilityError> {
        if self.manifest_version > CAPABILITY_MANIFEST_VERSION {
            return Err(CapabilityError::UnsupportedVersion(self.manifest_version));
        }
        if self.provider.trim().is_empty() {
            return Err(CapabilityError::EmptyProvider);
        }
        match self.pagination.kind.as_str() {
            "cursor" | "offset" => {}
            other => return Err(CapabilityError::UnknownPaginationKind(other.into())),
        }
        if self.pagination.max_page_size < 1 {
            return Err(CapabilityError::InvalidPageSize);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitized_real_shape_validates() {
        // Representative sanitized GitHub-like shape.
        let manifest: CapabilityManifest = serde_json::from_str(
            r#"{
            "manifest_version": 1,
            "provider": "github",
            "features": { "revisions": true, "deltas": true, "deletes": true, "acls": true },
            "pagination": { "kind": "cursor", "max_page_size": 100 },
            "limitations": ["no historical comment edits"]
        }"#,
        )
        .unwrap();
        manifest.validate().unwrap();
        assert_eq!(manifest.manifest_version, 1);
        assert!(manifest.features.deltas);
    }

    #[test]
    fn future_manifest_version_is_rejected_not_silently_loaded() {
        let manifest: CapabilityManifest = serde_json::from_str(
            r#"{
            "manifest_version": 99,
            "provider": "github",
            "features": { "revisions": true, "deltas": true, "deletes": true, "acls": true },
            "pagination": { "kind": "cursor", "max_page_size": 100 }
        }"#,
        )
        .unwrap();
        assert_eq!(
            manifest.validate().unwrap_err(),
            CapabilityError::UnsupportedVersion(99)
        );
    }

    #[test]
    fn unknown_pagination_kind_and_zero_page_size_rejected() {
        let manifest: CapabilityManifest = serde_json::from_str(
            r#"{
            "manifest_version": 1,
            "provider": "jira",
            "features": { "revisions": true, "deltas": false, "deletes": false, "acls": true },
            "pagination": { "kind": "teleport", "max_page_size": 50 }
        }"#,
        )
        .unwrap();
        assert_eq!(
            manifest.validate().unwrap_err(),
            CapabilityError::UnknownPaginationKind("teleport".into())
        );

        let manifest: CapabilityManifest = serde_json::from_str(
            r#"{
            "manifest_version": 1,
            "provider": "jira",
            "features": { "revisions": true, "deltas": false, "deletes": false, "acls": true },
            "pagination": { "kind": "cursor", "max_page_size": 0 }
        }"#,
        )
        .unwrap();
        assert_eq!(
            manifest.validate().unwrap_err(),
            CapabilityError::InvalidPageSize
        );
    }

    #[test]
    fn empty_provider_rejected() {
        let manifest: CapabilityManifest = serde_json::from_str(
            r#"{
            "manifest_version": 1,
            "provider": "  ",
            "features": { "revisions": true, "deltas": true, "deletes": true, "acls": true },
            "pagination": { "kind": "cursor", "max_page_size": 10 }
        }"#,
        )
        .unwrap();
        assert_eq!(
            manifest.validate().unwrap_err(),
            CapabilityError::EmptyProvider
        );
    }
}
