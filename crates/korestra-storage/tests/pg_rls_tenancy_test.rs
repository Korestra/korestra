// SPDX-License-Identifier: Apache-2.0
//! Behavioural test, written before the RLS policies exist.
//!
//! The property: with row-level security in force and the application
//! connected as a NON-OWNER role, a query with no tenant context returns
//! NOTHING, and a query with a tenant context returns only that tenant's
//! rows — including on a CONNECTION THAT PREVIOUSLY SERVED ANOTHER TENANT.
//! Pooled-connection residue is the failure this is written to catch: a
//! `SET` that outlives its transaction hands the next request the last
//! request's tenant.

use korestra_domain::TenantId;
use korestra_storage::ledger::apply_migrations;
use korestra_storage::tenancy::{app_role_is_safe, TenantPool};
use sqlx::Row;
use std::path::PathBuf;
use uuid::Uuid;

#[path = "pg_retrieval_harness.rs"]
mod harness;
use harness::TempPostgres;

fn migrations_path() -> PathBuf {
    korestra_storage::ledger::migrations_dir()
}

async fn seed_tenant(pool: &sqlx::PgPool, name: &str) -> (TenantId, Uuid) {
    let tenant = TenantId::new();
    sqlx::query(
        "INSERT INTO tenants (id, name, slug, mode, region, policy_version, created_at, updated_at)
         VALUES ($1,$2,$3,'shared','local',1,NOW(),NOW())",
    )
    .bind(tenant.as_uuid())
    .bind(name)
    .bind(format!("slug-{}", &tenant.to_string()[..8]))
    .execute(pool)
    .await
    .unwrap();
    let project = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO projects (tenant_id, id, name, slug, local_path, created_at, updated_at)
         VALUES ($1,$2,$3,'p','/tmp/p',NOW(),NOW())",
    )
    .bind(tenant.as_uuid())
    .bind(project)
    .bind(name)
    .execute(pool)
    .await
    .unwrap();
    (tenant, project)
}

#[tokio::test]
async fn rls_denies_without_context_and_never_leaks_across_a_pooled_connection() {
    let pg = TempPostgres::start().await.expect("postgres");
    apply_migrations(&pg.pool, &migrations_path())
        .await
        .expect("migrations");

    let (tenant_a, project_a) = seed_tenant(&pg.pool, "alpha").await;
    let (tenant_b, project_b) = seed_tenant(&pg.pool, "beta").await;

    // The application connects as the non-owner app role, with a pool of
    // exactly ONE connection so every transaction below provably reuses the
    // same backend — that is what makes the residue check meaningful.
    let app_url = korestra_storage::tenancy::app_role_url(pg.url(), "korestra_app", "app-password");
    sqlx::query("ALTER ROLE korestra_app WITH LOGIN PASSWORD 'app-password'")
        .execute(&pg.pool)
        .await
        .expect("give the app role a login for this test");
    let app_pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect(&app_url)
        .await
        .expect("connect as the app role");

    // The app role must be incapable of bypassing the policies it is under.
    assert!(
        app_role_is_safe(&app_pool).await.unwrap(),
        "the application role must be neither superuser nor BYPASSRLS nor the table owner"
    );

    // Identity tables are not an organization's to read (V55).
    let denied = sqlx::query("SELECT id FROM accounts")
        .fetch_all(&app_pool)
        .await;
    assert!(
        denied.is_err(),
        "korestra_app must not read accounts, got {denied:?}"
    );
    sqlx::query("ALTER ROLE korestra_platform WITH LOGIN PASSWORD 'platform-password'")
        .execute(&pg.pool)
        .await
        .expect("give the platform role a login");
    let platform_url =
        korestra_storage::tenancy::app_role_url(pg.url(), "korestra_platform", "platform-password");
    let platform_pool = sqlx::PgPool::connect(&platform_url)
        .await
        .expect("connect as korestra_platform");
    sqlx::query("SELECT id FROM accounts")
        .fetch_all(&platform_pool)
        .await
        .expect("korestra_platform reads the identity tables");
    platform_pool.close().await;

    // 1. NO CONTEXT -> no rows. Not an error, not a partial view: nothing.
    let rows = sqlx::query("SELECT id FROM projects")
        .fetch_all(&app_pool)
        .await
        .expect("query without context must succeed and return nothing");
    assert!(
        rows.is_empty(),
        "with no tenant context the policy must deny every row, got {}",
        rows.len()
    );

    // 2. Tenant A's context -> exactly A's rows.
    let tenants = TenantPool::new(app_pool.clone());
    let seen = tenants
        .with_tenant(tenant_a, |tx| {
            Box::pin(async move {
                let rows = sqlx::query("SELECT id FROM projects")
                    .fetch_all(&mut **tx)
                    .await?;
                Ok(rows
                    .iter()
                    .map(|r| r.get::<Uuid, _>("id"))
                    .collect::<Vec<_>>())
            })
        })
        .await
        .expect("scoped read");
    assert_eq!(seen, vec![project_a]);

    // 3. The SAME pooled connection, now for tenant B -> exactly B's rows.
    let seen = tenants
        .with_tenant(tenant_b, |tx| {
            Box::pin(async move {
                let rows = sqlx::query("SELECT id FROM projects")
                    .fetch_all(&mut **tx)
                    .await?;
                Ok(rows
                    .iter()
                    .map(|r| r.get::<Uuid, _>("id"))
                    .collect::<Vec<_>>())
            })
        })
        .await
        .expect("scoped read");
    assert_eq!(
        seen,
        vec![project_b],
        "tenant B must not see tenant A's rows"
    );

    // 4. RESIDUE: a plain query after those transactions must be blind again.
    // `SET LOCAL` ends with its transaction; a plain `SET` would not, and the
    // next borrower of this connection would inherit tenant B.
    let rows = sqlx::query("SELECT id FROM projects")
        .fetch_all(&app_pool)
        .await
        .unwrap();
    assert!(
        rows.is_empty(),
        "tenant context must not survive its transaction: {} rows leaked",
        rows.len()
    );

    // 5. A write under tenant A cannot be attributed to tenant B.
    let refused = tenants
        .with_tenant(tenant_a, |tx| {
            let other = *tenant_b.as_uuid();
            Box::pin(async move {
                sqlx::query(
                    "INSERT INTO projects (tenant_id, id, name, slug, local_path, created_at, updated_at)
                     VALUES ($1,$2,'smuggled','smuggled','/tmp/x',NOW(),NOW())",
                )
                .bind(other)
                .bind(Uuid::new_v4())
                .execute(&mut **tx)
                .await?;
                Ok(())
            })
        })
        .await;
    assert!(
        refused.is_err(),
        "a row written under tenant A's context must not carry tenant B's id"
    );

    pg.pool.close().await;
}
