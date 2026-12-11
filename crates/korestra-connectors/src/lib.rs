// SPDX-License-Identifier: Apache-2.0
//! korestra-connectors: source connector SDK.
//!
//! Ports and types only — no provider SDKs, no HTTP handlers, no database.
//! Provider-specific payloads stop at adapter boundaries; the ledger pipeline
//! consumes exclusively [`record::NormalizedItem`] plus explicit gaps.

pub mod capability;
pub mod connector;
pub mod identity;
pub mod record;
pub mod upload;

pub use capability::{CapabilityError, CapabilityManifest, ConnectorFeatures, PaginationPolicy};
pub use connector::{
    ConnectorError, DiscoveredSource, ProviderItemStamp, ReconcileReport, SourceConnector,
};
pub use identity::{IdentityError, ProviderIdentity};
pub use record::{AclSnapshot, AclVisibility, ChangeCursor, ChangePage, Gap, NormalizedItem};
pub use upload::{
    parse_upload, sanitize_source_label, TranscriptSegment, UploadError, UploadFormat,
    UploadLimits, UploadOutcome,
};

pub mod fixture;
