// SPDX-License-Identifier: Apache-2.0
//! Every table that carries a tenant column is protected: row-level security
//! on, a policy, and the application role's grants. A table a later schema
//! file adds without its policy gets the standard one when the migrations
//! run, and the policy holds for the application role.

use std::path::PathBuf;

use korestra_storage::ledger::{apply_migrations, unprotected_tenant_tables, OWN_TENANT_POLICY};
use sqlx::Row;
use uuid::Uuid;

#[path = "pg_retrieval_harness.rs"]
mod harness;
use harness::TempPostgres;

fn migrations_path() -> PathBuf {
    korestra_storage::ledger::migrations_dir()
}

#[tokio::test]
async fn every_tenant_table_is_protected_and_a_new_one_gets_the_standard_policy() {
    let pg = TempPostgres::start().await.expect("postgres");
    let pool = pg.pool.clone();
    apply_migrations(&pool, &migrations_path()).await.unwrap();

    // The schema as built: nothing unprotected, and no exception is needed.
    assert_eq!(unprotected_tenant_tables(&pool).await.unwrap(), vec![]);
    assert!(
        OWN_TENANT_POLICY.is_empty(),
        "each exception names its reason"
    );

    // A table added later without row-level security or a policy.
    sqlx::query("CREATE TABLE later_things (tenant_id uuid NOT NULL, id uuid PRIMARY KEY)")
        .execute(&pool)
        .await
        .unwrap();
    let found = unprotected_tenant_tables(&pool).await.unwrap();
    assert_eq!(
        found,
        vec![("later_things".to_string(), "row-level security is off")]
    );

    // The next migration run gives it the standard policy.
    apply_migrations(&pool, &migrations_path()).await.unwrap();
    assert_eq!(unprotected_tenant_tables(&pool).await.unwrap(), vec![]);

    // The application role sees only the tenant it works in.
    let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
    for t in [a, b] {
        sqlx::query("INSERT INTO later_things (tenant_id, id) VALUES ($1, $2)")
            .bind(t)
            .bind(Uuid::new_v4())
            .execute(&pool)
            .await
            .unwrap();
    }
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("SET LOCAL ROLE korestra_app")
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("SELECT set_config('korestra.tenant_id', $1, true)")
        .bind(a.to_string())
        .execute(&mut *tx)
        .await
        .unwrap();
    let seen: Vec<Uuid> = sqlx::query("SELECT tenant_id FROM later_things")
        .fetch_all(&mut *tx)
        .await
        .unwrap()
        .into_iter()
        .map(|r| r.get("tenant_id"))
        .collect();
    assert_eq!(seen, vec![a]);
    let refused = sqlx::query("INSERT INTO later_things (tenant_id, id) VALUES ($1, $2)")
        .bind(b)
        .bind(Uuid::new_v4())
        .execute(&mut *tx)
        .await;
    assert!(refused.is_err(), "another tenant's row cannot be written");
}
