// SPDX-License-Identifier: Apache-2.0
//! Built-in accounts above organizations,
//! written before the store exists.
//!
//! The properties, with organization pools on the NON-OWNER app role and
//! sign-in on `korestra_platform` (V55), both under row-level security:
//!
//! * an organization pool with no tenant context sees no organization's rows;
//! * `korestra_platform` cannot read that table, yet accounts, sessions,
//!   invitations and the narrow definer lookups work;
//! * one account can be a member of two organizations, and each
//!   organization's pool resolves only its own membership;
//! * a session records the organization it works in, and switching it is a
//!   stored change, not something a request carries;
//! * invitation and reset tokens are one-use and stored only as hashes;
//! * repeated failed sign-ins lock the account.

use korestra_domain::authz::{MembershipStatus, TenantRole};
use korestra_domain::TenantId;
use korestra_storage::accounts::{self, NewAccount, NewInvite, PlatformStore};
use korestra_storage::ledger::apply_migrations;
use korestra_storage::tenancy::{app_role_url, connect_as_tenant};
use std::path::PathBuf;

#[path = "pg_retrieval_harness.rs"]
mod harness;
use harness::TempPostgres;

fn migrations_path() -> PathBuf {
    korestra_storage::ledger::migrations_dir()
}

#[tokio::test]
async fn accounts_span_organizations_without_any_pool_seeing_another_org() {
    let pg = TempPostgres::start().await.expect("postgres");
    apply_migrations(&pg.pool, &migrations_path())
        .await
        .expect("migrations");
    sqlx::query("ALTER ROLE korestra_app WITH LOGIN PASSWORD 'app-password'")
        .execute(&pg.pool)
        .await
        .unwrap();
    sqlx::query("ALTER ROLE korestra_platform WITH LOGIN PASSWORD 'platform-password'")
        .execute(&pg.pool)
        .await
        .unwrap();
    let app_url = app_role_url(pg.url(), "korestra_app", "app-password");
    let platform_url = app_role_url(pg.url(), "korestra_platform", "platform-password");
    let app_pool = sqlx::PgPool::connect(&app_url).await.unwrap();
    let platform_pool = sqlx::PgPool::connect(&platform_url).await.unwrap();
    let platform = PlatformStore::new(platform_pool.clone());

    // Two organizations, each created through its OWN pool: under row-level
    // security a tenants row can only be written by a connection carrying
    // that tenant.
    let org_a = TenantId::new();
    let org_b = TenantId::new();
    let pool_a = connect_as_tenant(&app_url, org_a).await.unwrap();
    let pool_b = connect_as_tenant(&app_url, org_b).await.unwrap();
    accounts::create_org(&pool_a, org_a, "Alpha Corp", "alpha", None)
        .await
        .expect("create org A");
    accounts::create_org(&pool_b, org_b, "Beta Ltd", "beta", None)
        .await
        .expect("create org B");

    // An organization pool with no tenant context sees no organization row.
    let visible: i64 = sqlx::query_scalar("SELECT count(*) FROM tenants")
        .fetch_one(&app_pool)
        .await
        .unwrap();
    assert_eq!(
        visible, 0,
        "an app pool with no tenant must see no tenant rows"
    );
    let denied = sqlx::query_scalar::<_, i64>("SELECT count(*) FROM tenants")
        .fetch_one(&platform_pool)
        .await;
    assert!(
        denied.is_err(),
        "korestra_platform does not read the tenant table, got {denied:?}"
    );
    // ...but the definer lookups answer the narrow questions sign-in needs.
    let a = platform
        .org_by_slug("ALPHA")
        .await
        .unwrap()
        .expect("org A by slug");
    assert_eq!(a.id, *org_a.as_uuid());
    assert_eq!(a.name, "Alpha Corp");
    assert!(!a.suspended);
    assert_eq!(platform.list_orgs().await.unwrap().len(), 2);
    assert_eq!(platform.active_orgs().await.unwrap().len(), 2);

    // One account, a member of both organizations with different roles.
    let ana = platform
        .create_account(&NewAccount {
            email: "Ana@Example.com".into(),
            display_name: Some("Ana".into()),
            password_hash: Some("$argon2id$fake".into()),
            platform_admin: false,
        })
        .await
        .expect("account");
    assert_eq!(
        ana.email, "ana@example.com",
        "emails are stored lower-cased"
    );
    assert!(
        platform
            .create_account(&NewAccount {
                email: "ANA@example.com".into(),
                display_name: None,
                password_hash: None,
                platform_admin: false,
            })
            .await
            .is_err(),
        "an address is one account, whatever its case"
    );
    let in_a = accounts::add_member(&pool_a, org_a, &ana, TenantRole::Owner)
        .await
        .unwrap();
    let in_b = accounts::add_member(&pool_b, org_b, &ana, TenantRole::Member)
        .await
        .unwrap();
    assert_ne!(in_a, in_b, "one principal per organization");

    let mut orgs = platform.memberships(ana.id).await.unwrap();
    orgs.sort_by(|x, y| x.org_name.cmp(&y.org_name));
    assert_eq!(orgs.len(), 2);
    assert_eq!(orgs[0].org_slug, "alpha");
    assert_eq!(orgs[0].role, TenantRole::Owner);
    assert_eq!(orgs[1].role, TenantRole::Member);

    // Each organization's pool resolves only its own membership.
    let ra = accounts::resolve_member(&pool_a, ana.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(ra.tenant_id, org_a);
    assert_eq!(ra.tenant_role, TenantRole::Owner);
    assert_eq!(ra.status, MembershipStatus::Active);
    let rb = accounts::resolve_member(&pool_b, ana.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(rb.tenant_id, org_b);
    let stranger = platform
        .create_account(&NewAccount {
            email: "sam@example.com".into(),
            display_name: None,
            password_hash: None,
            platform_admin: false,
        })
        .await
        .unwrap();
    assert!(accounts::resolve_member(&pool_a, stranger.id)
        .await
        .unwrap()
        .is_none());

    // Sessions record their organization; switching is a stored change.
    let token = platform
        .create_session(ana.id, Some(*org_a.as_uuid()), 12)
        .await
        .unwrap();
    let live = platform
        .validate_session(&token)
        .await
        .unwrap()
        .expect("session");
    assert_eq!(live.account.id, ana.id);
    assert_eq!(live.current_org, Some(*org_a.as_uuid()));
    platform
        .set_session_org(live.session_id, *org_b.as_uuid())
        .await
        .unwrap();
    let live = platform.validate_session(&token).await.unwrap().unwrap();
    assert_eq!(live.current_org, Some(*org_b.as_uuid()));
    let stored: i64 =
        sqlx::query_scalar("SELECT count(*) FROM account_sessions WHERE token_sha256 = $1")
            .bind(&token)
            .fetch_one(&pg.pool)
            .await
            .unwrap();
    assert_eq!(stored, 0, "the capability itself is never stored");
    assert!(platform.revoke_session(&token).await.unwrap());
    assert!(platform.validate_session(&token).await.unwrap().is_none());

    // Invitations are one-use.
    let invite = platform
        .create_invite(&NewInvite {
            org_id: *org_a.as_uuid(),
            email: Some("sam@example.com".into()),
            org_role: TenantRole::Admin,
            project: None,
            invited_by: Some(ana.id),
            ttl_hours: 24,
        })
        .await
        .unwrap();
    let found = platform
        .invite(&invite)
        .await
        .unwrap()
        .expect("open invite");
    assert_eq!(found.org_id, *org_a.as_uuid());
    assert_eq!(found.org_role, TenantRole::Admin);
    assert_eq!(found.email.as_deref(), Some("sam@example.com"));
    assert!(platform
        .mark_invite_used(found.id, stranger.id)
        .await
        .unwrap());
    assert!(!platform
        .mark_invite_used(found.id, stranger.id)
        .await
        .unwrap());
    assert!(platform.invite(&invite).await.unwrap().is_none());

    // Password resets are one-use too.
    let reset = platform
        .create_password_reset(ana.id, None, 24)
        .await
        .unwrap();
    assert_eq!(
        platform.consume_password_reset(&reset).await.unwrap(),
        Some(ana.id)
    );
    assert_eq!(platform.consume_password_reset(&reset).await.unwrap(), None);

    // Ten failed sign-ins lock the account; a success clears the counter.
    for _ in 0..10 {
        platform.record_login(ana.id, false).await.unwrap();
    }
    let locked = platform.account(ana.id).await.unwrap().unwrap();
    assert!(locked.is_locked(), "ten failures lock the account");
    platform.record_login(stranger.id, true).await.unwrap();
    assert_eq!(
        platform
            .account(stranger.id)
            .await
            .unwrap()
            .unwrap()
            .failed_logins,
        0
    );

    // A suspended organization stops being active for the worker.
    accounts::set_org_suspended(&pool_b, org_b, true)
        .await
        .unwrap();
    assert_eq!(
        platform.active_orgs().await.unwrap(),
        vec![*org_a.as_uuid()]
    );
    assert!(
        platform
            .org_by_id(*org_b.as_uuid())
            .await
            .unwrap()
            .unwrap()
            .suspended
    );
}
