// SPDX-License-Identifier: Apache-2.0
//! An installation opens its own kind of data: the one project's directory
//! refuses a database that holds more than one project, and says so in
//! neutral words; a project that was deleted counts for nothing.

use korestra_api::parts::{check_projects, OneProject, OTHER_INSTALLATION};
use korestra_storage::ledger::{apply_migrations, migrations_dir};
use uuid::Uuid;

#[path = "../../korestra-storage/tests/pg_retrieval_harness.rs"]
mod harness;
use harness::TempPostgres;

async fn project(pool: &sqlx::PgPool, tenant: Uuid, slug: &str) -> Uuid {
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO projects (tenant_id, id, name, slug, local_path, created_at, updated_at)
         VALUES ($1, $2, $3, $3, '/tmp/korestra-test', NOW(), NOW())",
    )
    .bind(tenant)
    .bind(id)
    .bind(slug)
    .execute(pool)
    .await
    .expect("a project");
    id
}

#[tokio::test]
async fn data_with_more_than_one_project_belongs_to_another_installation_type() {
    let pg = TempPostgres::start().await.expect("postgres");
    apply_migrations(&pg.pool, &migrations_dir())
        .await
        .expect("migrations");
    let tenant = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO tenants (id, name, slug, mode, region, policy_version, created_at, updated_at)
         VALUES ($1, 'T', 't', 'local', 'local', 1, NOW(), NOW())",
    )
    .bind(tenant)
    .execute(&pg.pool)
    .await
    .expect("a tenant");

    // Before set-up and with its one project, the data is this installation's.
    check_projects(&pg.pool, &OneProject).await.expect("empty");
    let first = project(&pg.pool, tenant, "one").await;
    check_projects(&pg.pool, &OneProject)
        .await
        .expect("one project");

    // A second one: another installation type made this data.
    let second = project(&pg.pool, tenant, "two").await;
    let refused = check_projects(&pg.pool, &OneProject)
        .await
        .expect_err("two projects");
    assert!(refused.starts_with(OTHER_INSTALLATION), "{refused}");
    assert!(refused.contains("2 projects"), "{refused}");

    // A deleted project counts for nothing.
    sqlx::query(
        "INSERT INTO project_lifecycle (tenant_id, project_id, state, changed_by, deleted_at,
                                        updated_at)
         VALUES ($1, $2, 'deleted', 'test', NOW(), NOW())",
    )
    .bind(tenant)
    .bind(second)
    .execute(&pg.pool)
    .await
    .expect("deleted");
    check_projects(&pg.pool, &OneProject)
        .await
        .expect("one left");
    let _ = first;
}
