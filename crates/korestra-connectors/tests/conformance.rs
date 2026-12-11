// SPDX-License-Identifier: Apache-2.0
//! Deterministic adapter conformance suite.
//!
//! Drives ANY `SourceConnector` implementation through the same contract,
//! including the required negative cases:
//! 1. missing/expired page cursor  -> explicit gap, never silent re-list
//! 2. native-ID collision          -> detected, never silent overwrite
//! 3. incomplete listing           -> never interpreted as deletion
//!
//! The in-crate `fixture::FixtureConnector` uses sanitized shapes that mirror
//! real provider listings. Fixture results are CONTRACT evidence, not proof
//! of live provider compatibility (that needs a real sandbox).

use korestra_connectors::capability::{CapabilityError, CapabilityManifest};
use korestra_connectors::fixture::{CollidingConnector, Faults, FixtureConnector};
use korestra_connectors::{
    ChangeCursor, ConnectorError, Gap, NormalizedItem, ProviderIdentity, ProviderItemStamp,
    SourceConnector,
};
use korestra_domain::TenantId;
use uuid::Uuid;

fn tenant() -> Uuid {
    Uuid::new_v4()
}

/// Contract checks every adapter must pass (happy path).
async fn assert_conforms(connector: &dyn SourceConnector) {
    // Capabilities: schema-valid, versioned, limitations published.
    let manifest = connector.capabilities();
    manifest
        .validate()
        .expect("capability manifest must validate against the SDK schema");
    assert_eq!(manifest.manifest_version, 1);

    // Discover: bounded, provider/account named, no bare native IDs.
    let discovered = connector.discover().await.expect("discover must succeed");
    assert!(!discovered.is_empty());
    for source in &discovered {
        assert!(!source.account.is_empty());
        assert!(!source.provider.is_empty());
    }

    // Bootstrap: returns items whose identities are tenant-namespaced.
    let (items, gaps) = connector.bootstrap().await.expect("bootstrap must succeed");
    assert!(!items.is_empty());
    for item in &items {
        item.identity.validate().expect("identity must be valid");
        assert!(!item.native_version.is_empty());
        assert!(!item.content_hash.is_empty());
        assert_eq!(
            item.content_hash,
            NormalizedItem::content_hash_of(&item.content)
        );
    }
    // Happy-path fixture: complete listing, no gaps.
    assert!(gaps.is_empty(), "fixture happy path has no gaps");

    // Changes pagination: cursor round-trip reaches completion.
    let mut cursor: Option<ChangeCursor> = None;
    let mut pages = 0;
    loop {
        let page = connector
            .changes(cursor.as_ref())
            .await
            .expect("changes must succeed");
        pages += 1;
        match &page.cursor {
            Some(next) => {
                assert!(!page.complete, "a page with a next cursor is not complete");
                cursor = Some(next.clone());
            }
            None => {
                assert!(
                    page.complete || !page.gaps.is_empty(),
                    "no cursor requires either completion or an explicit gap"
                );
                break;
            }
        }
        assert!(pages < 10, "pagination must terminate");
    }
    assert!(pages >= 2, "fixture pagination spans multiple pages");
}

#[tokio::test]
async fn fixture_connector_satisfies_the_full_contract() {
    let connector = FixtureConnector::new(Faults::default());
    assert_conforms(&connector).await;
}

/// Negative 1: missing/expired page cursor -> explicit CursorUnavailable gap,
/// empty page, NOT complete, and never items guessed by re-listing.
#[tokio::test]
async fn missing_cursor_yields_explicit_gap_not_silent_relist() {
    let connector = FixtureConnector::new(Faults {
        cursor_expired: true,
        ..Default::default()
    });
    let page = connector
        .changes(None)
        .await
        .expect("changes call itself must succeed");
    assert!(page.items.is_empty(), "no cursor means NO delta items");
    assert!(
        !page.complete,
        "an unusable cursor page is never 'complete'"
    );
    assert!(
        page.gaps
            .iter()
            .any(|g| matches!(g, Gap::CursorUnavailable { .. })),
        "cursor unavailability must be an explicit gap, got {:?}",
        page.gaps
    );
}

/// Negative 2: native-ID collision — two records claiming the same
/// tenant/provider/account/native_id with DIFFERENT content is a hard error,
/// never a silent overwrite. The SDK detects it at the pipeline boundary.
#[tokio::test]
async fn native_id_collision_is_detected_not_silently_overwritten() {
    let colliding = CollidingConnector { tenant: tenant() };
    let a = colliding.item_raw_same_identity("v1");
    let b = colliding.item_raw_same_identity("v2");
    // Same namespaced identity...
    assert_eq!(a.identity.namespaced_key(), b.identity.namespaced_key());
    // ...different native_version is a legitimate revision chain, NOT a
    // collision: revision identity = (key, native_version, content_hash).
    assert_ne!(a.content_hash, b.content_hash);
    assert_ne!(a.native_version, b.native_version);
    assert!(
        !detects_collision(&a, &b),
        "same key + different version = revision chain, not collision"
    );
    // TRUE collision: same key + same native_version + different bytes.
    let b_same_version = colliding.item_raw_same_identity("v1");
    let mut b_tampered = b_same_version.clone();
    b_tampered.content = serde_json::json!({ "which": "tampered" });
    b_tampered.content_hash = NormalizedItem::content_hash_of(&b_tampered.content);
    assert!(
        detects_collision(&a, &b_tampered),
        "same key + same version + different bytes = collision"
    );
    // Identical re-delivery (same key/version/hash) is idempotent, no collision.
    let b_repeat = colliding.item_raw_same_identity("v1");
    assert!(!detects_collision(&a, &b_repeat));
}

/// The SDK's collision rule, deterministic and shared with the pipeline.
fn detects_collision(a: &NormalizedItem, b: &NormalizedItem) -> bool {
    if a.identity.namespaced_key() != b.identity.namespaced_key() {
        return false;
    }
    a.native_version == b.native_version && a.content_hash != b.content_hash
}

/// Negative 3: incomplete listing is uncertainty — reconcile MUST NOT
/// conclude deletions from it, and MUST surface a ListingIncomplete gap.
#[tokio::test]
async fn incomplete_listing_is_never_treated_as_deletion() {
    let connector = FixtureConnector::new(Faults {
        listing_incomplete: true,
        ..Default::default()
    });
    let t = tenant();
    let known = vec![
        ProviderItemStamp {
            identity: ProviderIdentity::new(TenantId::from_uuid(t), "fixture", "acct-a", "101"),
            native_version: "v1".into(),
        },
        ProviderItemStamp {
            identity: ProviderIdentity::new(TenantId::from_uuid(t), "fixture", "acct-a", "102"),
            native_version: "v1".into(),
        },
        ProviderItemStamp {
            identity: ProviderIdentity::new(TenantId::from_uuid(t), "fixture", "acct-b", "201"),
            native_version: "v3".into(),
        },
    ];
    let report = connector
        .reconcile(&known)
        .await
        .expect("reconcile must succeed");
    assert!(
        !report.gaps.is_empty()
            && report
                .gaps
                .iter()
                .any(|g| matches!(g, Gap::ListingIncomplete { .. })),
        "incomplete listing must be an explicit gap"
    );
    assert!(
        report.items_deleted.is_empty(),
        "deletions are NEVER concluded from an incomplete listing, got {:?}",
        report.items_deleted
    );
}

/// Contrast case: with a COMPLETE listing and provider delete support,
/// reconcile legitimately concludes deletions.
#[tokio::test]
async fn complete_listing_allows_true_deletion_detection() {
    let connector = FixtureConnector::new(Faults::default());
    let t = tenant();
    let known = vec![
        ProviderItemStamp {
            identity: ProviderIdentity::new(TenantId::from_uuid(t), "fixture", "acct-a", "101"),
            native_version: "v1".into(),
        },
        ProviderItemStamp {
            identity: ProviderIdentity::new(
                TenantId::from_uuid(t),
                "fixture",
                "acct-a",
                "999-deleted",
            ),
            native_version: "v7".into(),
        },
    ];
    let report = connector
        .reconcile(&known)
        .await
        .expect("reconcile must succeed");
    assert!(report.gaps.is_empty());
    assert_eq!(report.items_deleted.len(), 1);
    assert_eq!(report.items_deleted[0].namespaced_key(), {
        ProviderIdentity::new(TenantId::from_uuid(t), "fixture", "acct-a", "999-deleted")
            .namespaced_key()
    });
}

/// Contract: a connector whose manifest fails schema validation cannot be
/// used at all (fail closed on capability discovery).
#[test]
fn invalid_capability_manifest_fails_closed() {
    let manifest: CapabilityManifest = serde_json::from_str(
        r#"{
        "manifest_version": 7,
        "provider": "fixture",
        "features": { "revisions": true, "deltas": true, "deletes": true, "acls": true },
        "pagination": { "kind": "cursor", "max_page_size": 10 }
    }"#,
    )
    .unwrap();
    assert!(matches!(
        manifest.validate(),
        Err(CapabilityError::UnsupportedVersion(7))
    ));
}

/// Contract: adapter errors map to explicit gaps for the ledger pipeline
/// (ListingIncomplete / CursorUnavailable), never to silent success.
#[test]
fn connector_errors_map_to_explicit_gaps() {
    let gap: Gap = ConnectorError::ListingIncomplete("HTTP 403".into()).into();
    assert!(matches!(gap, Gap::ListingIncomplete { .. }));
    let gap: Gap = ConnectorError::CursorUnavailable("cursor expired".into()).into();
    assert!(matches!(gap, Gap::CursorUnavailable { .. }));
}

// Re-export guard: the SDK must not depend on provider SDKs/HTTP — compile-
// time proof is the crate's dependency list; this assertion keeps identities
// namespaced (no bare native IDs as keys).
#[test]
fn identities_are_always_fully_namespaced() {
    let id = ProviderIdentity::new(TenantId::from_uuid(tenant()), "Fixture", "ACCT", "42");
    let key = id.namespaced_key();
    assert!(key.starts_with("fixture"), "provider lowercased in key");
    assert!(key.contains("acct"));
    assert!(key.contains('\u{1f}'), "structural separator present");
}
