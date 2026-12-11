// SPDX-License-Identifier: Apache-2.0
//! A database records the label its stored formats carry, and the program
//! then uses it: references, sealed names and the keychain service are made
//! with it. One process serves one label; an empty database takes the
//! process's. This test is a binary of its own
//! because the label belongs to the whole process.

#[allow(dead_code)]
mod pg_retrieval_harness;
use pg_retrieval_harness::TempPostgres;

use korestra_domain::stored;
use korestra_domain::{CredentialRef, EvidenceObjectRef};
use korestra_storage::ledger::{run_embedded_migrations, use_stored_format, LedgerError};

const BASELINE: &str = include_str!("../migrations/V1__baseline.sql");

async fn database(pg: &TempPostgres, name: &str) -> sqlx::PgPool {
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!("CREATE DATABASE {name}")))
        .execute(&pg.pool)
        .await
        .unwrap();
    let base = pg.url().rsplit_once('/').expect("a database").0.to_string();
    sqlx::PgPool::connect(&format!("{base}/{name}"))
        .await
        .unwrap()
}

#[tokio::test]
async fn a_recorded_label_is_used_and_one_process_serves_one_label() {
    let pg = TempPostgres::start().await.expect("postgres");

    // A database whose data was made under the label `earlier`.
    let recorded = database(&pg, "recorded").await;
    sqlx::raw_sql(sqlx::AssertSqlSafe(BASELINE.to_string()))
        .execute(&recorded)
        .await
        .unwrap();
    sqlx::query("INSERT INTO stored_format (label) VALUES ('earlier')")
        .execute(&recorded)
        .await
        .unwrap();
    sqlx::query("INSERT INTO stored_format (label) VALUES ('second')")
        .execute(&recorded)
        .await
        .expect_err("one row");
    sqlx::query("UPDATE stored_format SET label = 'Not one'")
        .execute(&recorded)
        .await
        .expect_err("a label only");

    use_stored_format(&recorded)
        .await
        .expect("its label is used");
    assert_eq!(stored::label(), "earlier");
    let hex = "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08";
    assert_eq!(
        EvidenceObjectRef::new(hex).unwrap().as_str(),
        format!("earlier-obj://sha256/{hex}")
    );
    assert_eq!(CredentialRef::scheme_prefix(), "earlier-keychain://");
    assert_eq!(
        stored::sealed_name("KORESTRA_OBJECT_MASTER_KEY"),
        "EARLIER_OBJECT_MASTER_KEY"
    );
    assert_eq!(stored::sealed_name("token"), "token");
    assert_eq!(
        korestra_storage::keychain_service(),
        "earlier-project-memory"
    );
    use_stored_format(&recorded)
        .await
        .expect("the same label again");

    // Its tables with no tracking table: made by another program, refused.
    let refused = run_embedded_migrations(&recorded)
        .await
        .expect_err("not tracked");
    assert!(matches!(refused, LedgerError::Migration(_)), "{refused}");

    // A new, empty database records the label of the process that makes it.
    let fresh = database(&pg, "fresh").await;
    run_embedded_migrations(&fresh)
        .await
        .expect("an empty database takes this process's label");
    let label: String = sqlx::query_scalar("SELECT label FROM stored_format")
        .fetch_one(&fresh)
        .await
        .unwrap();
    assert_eq!(label, "earlier");

    // One holding data under the default label: not in this process.
    sqlx::raw_sql(
        "DELETE FROM stored_format;
         INSERT INTO tenants (id, name, slug, created_at, updated_at)
         VALUES (gen_random_uuid(), 'Made', 'made', NOW(), NOW());",
    )
    .execute(&fresh)
    .await
    .unwrap();
    let refused = use_stored_format(&fresh).await.expect_err("another label");
    assert!(
        refused.to_string().contains("one process serves one label"),
        "{refused}"
    );
    assert_eq!(stored::label(), "earlier");
}
