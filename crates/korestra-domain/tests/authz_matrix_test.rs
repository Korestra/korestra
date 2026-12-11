// SPDX-License-Identifier: Apache-2.0
//! Behavioral test (written first, RED before the module exists).
//!
//! The acceptance criterion this pins: in shared mode a caller's ability to
//! act is decided by VERIFIED MEMBERSHIP, and a tenant administrator is not
//! by that fact a reader of project content. A review listed "admin assumed
//! content reader" as a negative case; the matrix is where that is decided,
//! so it is decided once, in the domain, with no HTTP or SQL in the way.

use korestra_domain::authz::{authorize, Action, Grants, ProjectRole, TenantRole};

#[test]
fn a_tenant_admin_is_not_automatically_a_reader_of_project_content() {
    // Tenant admin with NO project membership: may administer, may not read.
    let admin = Grants::active(TenantRole::Admin, None);
    assert!(authorize(&admin, Action::ManageMembers).is_allowed());
    assert!(authorize(&admin, Action::ManageSources).is_allowed());
    assert!(
        authorize(&admin, Action::ReadContent).is_denied(),
        "administering a tenant must not grant sight of project content"
    );
    assert!(authorize(&admin, Action::Ask).is_denied());

    // The same admin, once granted a project role, may read.
    let admin_reader = Grants::active(TenantRole::Admin, Some(ProjectRole::Reader));
    assert!(authorize(&admin_reader, Action::ReadContent).is_allowed());

    // A project reader may read but never decide review or manage members.
    let reader = Grants::active(TenantRole::Member, Some(ProjectRole::Reader));
    assert!(authorize(&reader, Action::ReadContent).is_allowed());
    assert!(authorize(&reader, Action::ReviewDecide).is_denied());
    assert!(authorize(&reader, Action::ManageMembers).is_denied());

    // A reviewer decides review; only an owner/project admin releases.
    let reviewer = Grants::active(TenantRole::Member, Some(ProjectRole::Reviewer));
    assert!(authorize(&reviewer, Action::ReviewDecide).is_allowed());
    assert!(authorize(&reviewer, Action::ApproveRelease).is_denied());

    // Suspended/deprovisioned membership can do nothing at all, whatever the
    // role says: deprovision must not leave a usable capability behind.
    let suspended = Grants::suspended(TenantRole::Owner, Some(ProjectRole::ProjectAdmin));
    for action in Action::ALL {
        assert!(
            authorize(&suspended, *action).is_denied(),
            "a suspended principal must be denied {action:?}"
        );
    }
}
