// SPDX-License-Identifier: Apache-2.0
//! Deterministic in-memory connector used by the conformance suite.
//! Sanitized shapes mirror sanitized real provider listings (GitHub/Jira-like).
//! It is NOT a provider integration and proves nothing about live APIs —
//! it exists so the CONTRACT (including failure cases) is testable
//! deterministically with fault injection.

use async_trait::async_trait;
use chrono::Utc;
use serde_json::json;
use uuid::Uuid;

use crate::capability::{CapabilityManifest, ConnectorFeatures, PaginationPolicy};
use crate::connector::{
    ConnectorError, DiscoveredSource, ProviderItemStamp, ReconcileReport, SourceConnector,
};
use crate::identity::ProviderIdentity;
use crate::record::{AclSnapshot, AclVisibility, ChangeCursor, ChangePage, Gap, NormalizedItem};

/// Scriptable fault points for the negative cases.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Faults {
    /// changes(): provider recycled the cursor -> Gap::CursorUnavailable.
    pub cursor_expired: bool,
    /// bootstrap/reconcile listing denied partway -> Gap::ListingIncomplete.
    pub listing_incomplete: bool,
    /// bootstrap stops at a per-run bound -> Gap::Deferred + a cursor.
    pub deferred: bool,
}

pub struct FixtureConnector {
    pub tenant: Uuid,
    pub faults: Faults,
    pub capabilities: CapabilityManifest,
}

impl FixtureConnector {
    pub fn new(faults: Faults) -> Self {
        Self {
            tenant: Uuid::new_v4(),
            faults,
            capabilities: CapabilityManifest {
                manifest_version: 1,
                provider: "fixture".into(),
                features: ConnectorFeatures {
                    revisions: true,
                    deltas: true,
                    deletes: true,
                    acls: true,
                },
                pagination: PaginationPolicy {
                    kind: "cursor".into(),
                    max_page_size: 2, // tiny to force multi-page flows
                },
                limitations: vec!["fixture: no real network".into()],
            },
        }
    }

    fn item(
        &self,
        account: &str,
        native_id: &str,
        native_version: &str,
        deleted: bool,
    ) -> NormalizedItem {
        let content = json!({
            "native_id": native_id,
            "version": native_version,
            "deleted": deleted,
            "body": format!("sanitized content for {account}#{native_id}"),
        });
        NormalizedItem {
            identity: ProviderIdentity::new(
                korestra_domain::TenantId::from_uuid(self.tenant),
                "fixture",
                account,
                native_id,
            ),
            native_version: native_version.into(),
            content_hash: NormalizedItem::content_hash_of(&content),
            event_time: Some(Utc::now()),
            observed_time: Utc::now(),
            deleted,
            title: Some(format!("{account}#{native_id}")),
            acl: AclSnapshot {
                visibility: AclVisibility::Restricted,
                allowed: vec!["team:core".into()],
                incomplete: false,
            },
            gaps: vec![],
            evidence_url: Some(format!(
                "https://fixture.internal/{account}/items/{native_id}"
            )),
            content,
        }
    }

    fn full_listing(&self) -> Vec<NormalizedItem> {
        vec![
            self.item("acct-a", "101", "v1", false),
            self.item("acct-a", "102", "v1", false),
            self.item("acct-b", "201", "v3", false),
        ]
    }
}

#[async_trait]
impl SourceConnector for FixtureConnector {
    fn capabilities(&self) -> &CapabilityManifest {
        &self.capabilities
    }

    async fn discover(&self) -> Result<Vec<DiscoveredSource>, ConnectorError> {
        Ok(vec![
            DiscoveredSource {
                provider: "fixture".into(),
                account: "acct-a".into(),
                name: "Account A".into(),
                enumeration_uncertain: false,
            },
            DiscoveredSource {
                provider: "fixture".into(),
                account: "acct-b".into(),
                name: "Account B".into(),
                enumeration_uncertain: false,
            },
        ])
    }

    async fn bootstrap(&self) -> Result<(Vec<NormalizedItem>, Vec<Gap>), ConnectorError> {
        if self.faults.listing_incomplete {
            return Ok((
                self.full_listing()[..1].to_vec(),
                vec![Gap::ListingIncomplete {
                    scope: "bootstrap".into(),
                    reason: "HTTP 403 after page 1".into(),
                }],
            ));
        }
        if self.faults.deferred {
            return Ok((
                self.full_listing()[..2].to_vec(),
                vec![Gap::Deferred {
                    scope: "bootstrap".into(),
                    reason: "per-run bound of 2 items reached; the cursor continues".into(),
                }],
            ));
        }
        Ok((self.full_listing(), vec![]))
    }

    /// Native fixture cursor: a stable marker the fixture's `changes` accepts.
    /// Deterministic so bootstrap -> changes round-trips without a foreign token.
    fn bootstrap_cursor(&self, _items: &[NormalizedItem]) -> Option<ChangeCursor> {
        if self.faults.cursor_expired {
            return None;
        }
        ChangeCursor::from_opaque("page-1").ok()
    }

    async fn changes(&self, cursor: Option<&ChangeCursor>) -> Result<ChangePage, ConnectorError> {
        if self.faults.cursor_expired {
            return Ok(ChangePage {
                items: vec![],
                cursor: None,
                gaps: vec![Gap::CursorUnavailable {
                    scope: "changes".into(),
                    reason: "provider recycled cursor".into(),
                }],
                complete: false,
            });
        }
        if let Some(c) = cursor {
            match c.as_opaque() {
                "page-2" => {
                    return Ok(ChangePage {
                        items: self.full_listing(),
                        cursor: None,
                        gaps: vec![],
                        complete: true,
                    });
                }
                "page-1" => {}
                // A cursor this adapter never issued cannot be decoded: reject
                // it explicitly (mirrors real adapters), never guess a delta.
                _ => return Err(ConnectorError::InvalidCursor),
            }
        }
        Ok(ChangePage {
            items: self.full_listing()[..2].to_vec(),
            cursor: Some(ChangeCursor::from_opaque("page-2").unwrap()),
            gaps: vec![],
            complete: false,
        })
    }

    async fn reconcile(
        &self,
        known: &[ProviderItemStamp],
    ) -> Result<ReconcileReport, ConnectorError> {
        let (current, gaps, listing_complete) = if self.faults.listing_incomplete {
            let all = self.full_listing();
            (
                all[..1].to_vec(),
                vec![Gap::ListingIncomplete {
                    scope: "reconcile".into(),
                    reason: "HTTP 403 partway".into(),
                }],
                false,
            )
        } else {
            (self.full_listing(), vec![], true)
        };

        let mut report = ReconcileReport {
            gaps,
            ..Default::default()
        };
        let current_keys: std::collections::HashSet<String> = current
            .iter()
            .map(|i| i.identity.namespaced_key())
            .collect();

        for item in &current {
            let known_stamp = known
                .iter()
                .find(|k| k.identity.namespaced_key() == item.identity.namespaced_key());
            match known_stamp {
                None => report.items_upserted.push(item.clone()),
                Some(stamp) => {
                    if stamp.native_version != item.native_version {
                        report.items_upserted.push(item.clone());
                    }
                }
            }
        }

        // Deletions REQUIRE complete listing AND provider delete support.
        if listing_complete && self.capabilities.features.deletes {
            for stamp in known {
                if !current_keys.contains(&stamp.identity.namespaced_key()) {
                    report.items_deleted.push(stamp.identity.clone());
                }
            }
        }
        Ok(report)
    }
}

/// Colliding adapter: two accounts both expose native_id "42" and the
/// adapter (buggy or misconfigured) hands both back WITHOUT distinct
/// accounts — used to prove the SDK detects native-ID collisions.
pub struct CollidingConnector {
    pub tenant: Uuid,
}

impl CollidingConnector {
    pub fn item_raw_same_identity(&self, version: &str) -> NormalizedItem {
        let content = json!({ "which": version });
        NormalizedItem {
            identity: ProviderIdentity::new(
                korestra_domain::TenantId::from_uuid(self.tenant),
                "fixture",
                "acct-a",
                "42",
            ),
            native_version: version.into(),
            content_hash: NormalizedItem::content_hash_of(&content),
            event_time: None,
            observed_time: Utc::now(),
            deleted: false,
            title: None,
            acl: AclSnapshot {
                visibility: AclVisibility::Private,
                allowed: vec![],
                incomplete: false,
            },
            gaps: vec![],
            evidence_url: None,
            content,
        }
    }
}
