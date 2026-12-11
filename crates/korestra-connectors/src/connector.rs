// SPDX-License-Identifier: Apache-2.0
//! Connector interfaces: the full
//! discover / bootstrap / changes / normalize / ACL / reconcile contract.
//!
//! Domain crates depend on THIS port set, never on provider SDKs or HTTP
//! handlers (architecture §3). Adapters implement the trait; the deterministic
//! conformance suite (tests/conformance.rs) drives any implementation through
//! the same contract, including the failure cases.

use async_trait::async_trait;

use crate::capability::CapabilityManifest;
use crate::record::{ChangeCursor, ChangePage, Gap, NormalizedItem};

#[derive(Debug, thiserror::Error)]
pub enum ConnectorError {
    #[error("invalid or empty change cursor")]
    InvalidCursor,
    #[error("credential reference rejected by keychain or provider: {0}")]
    CredentialRejected(String),
    #[error("provider denied access (HTTP 401/403): {0}")]
    AccessDenied(String),
    #[error("native-ID collision: {0}")]
    NativeIdCollision(String),
    #[error("listing incomplete: {0}")]
    ListingIncomplete(String),
    #[error("cursor unavailable: {0}")]
    CursorUnavailable(String),
    #[error("provider transport/rate failure: {0}")]
    Transport(String),
}

impl From<ConnectorError> for Gap {
    fn from(err: ConnectorError) -> Self {
        match err {
            ConnectorError::ListingIncomplete(reason) => Gap::ListingIncomplete {
                scope: "listing".into(),
                reason,
            },
            ConnectorError::CursorUnavailable(reason) => Gap::CursorUnavailable {
                scope: "changes".into(),
                reason,
            },
            other => Gap::ListingIncomplete {
                scope: "listing".into(),
                reason: other.to_string(),
            },
        }
    }
}

/// Discovered source candidate (from `discover`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredSource {
    pub provider: String,
    pub account: String,
    pub name: String,
    /// True when the adapter could see the source but NOT fully enumerate it.
    pub enumeration_uncertain: bool,
}

/// What one reconcile pass concluded. Deletions are asserted ONLY when the
/// provider reports deletes AND the listing was complete — otherwise gaps.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ReconcileReport {
    pub items_upserted: Vec<NormalizedItem>,
    /// Native IDs concluded deleted (complete listing + provider tombstones).
    pub items_deleted: Vec<crate::identity::ProviderIdentity>,
    pub gaps: Vec<Gap>,
}

/// The connector contract. All methods are tenant-scoped by construction:
/// every record carries the tenant/provider/account namespace.
#[async_trait]
pub trait SourceConnector: Send + Sync {
    /// Published capability manifest (schema-validated).
    fn capabilities(&self) -> &CapabilityManifest;

    /// Discover connectable sources for the authorized scope.
    async fn discover(&self) -> Result<Vec<DiscoveredSource>, ConnectorError>;

    /// Full initial listing (bootstrap). Bounded pages internally; returns
    /// every observed item plus explicit gaps. `complete == true` in the
    /// report's implied page semantics only when nothing was denied/truncated.
    async fn bootstrap(&self) -> Result<(Vec<NormalizedItem>, Vec<Gap>), ConnectorError>;

    /// Derive a resumable change cursor from a bootstrap result, in THIS
    /// adapter's native wire format. Returns `None` when the adapter cannot
    /// express a cursor for the observed set (the caller must then re-bootstrap
    /// rather than store a foreign token that `changes` would reject).
    ///
    /// Default `None` keeps the contract backward-compatible and conservative:
    /// an adapter that does not override this is simply observed in full each
    /// run (at-least-once, idempotent), never handed a fabricated cursor.
    fn bootstrap_cursor(&self, _items: &[NormalizedItem]) -> Option<ChangeCursor> {
        None
    }

    /// Incremental changes since `cursor`. Missing/expired cursors produce
    /// explicit `Gap::CursorUnavailable` (and an empty page), never a silent
    /// full re-list masquerading as a delta — and never deletions from an
    /// incomplete view.
    async fn changes(&self, cursor: Option<&ChangeCursor>) -> Result<ChangePage, ConnectorError>;

    /// Reconcile stored items against the provider's current full listing.
    ///
    /// Contract: deletions require (a) `features.deletes == true` AND
    /// (b) a COMPLETE listing. An incomplete listing yields gaps and an
    /// empty `items_deleted` — uncertainty is never deletion.
    async fn reconcile(
        &self,
        known: &[ProviderItemStamp],
    ) -> Result<ReconcileReport, ConnectorError>;
}

/// The minimal state the reconciler knows about each stored item: its
/// identity and the last native_version seen. (The full ledger lives in
/// korestra-storage; adapters only need this comparison surface.)
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderItemStamp {
    pub identity: crate::identity::ProviderIdentity,
    pub native_version: String,
}
