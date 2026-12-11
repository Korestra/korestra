// SPDX-License-Identifier: Apache-2.0
//! The installation's own principal once never reached the
//! canonical ledger.
//!
//! `projects` gets its parent tenant lazily (PgProjectStore inserts a default
//! tenant row to satisfy the FK), so project creation happened to work on a
//! clean install. `principals` had no such path: a fresh install ran with
//! `principals` EMPTY while every request carried that principal id. Any row
//! that references a principal — `review_decisions.actor_id`,
//! `claim_history.recorded_by` — could therefore not be written at all, and
//! "non-null tenant + principal from local mode onward" held only in memory.
//!
//! Acceptance under test: after a launch with a ledger configured, the
//! installation's tenant AND principal exist in SQL, match the context every
//! request carries, and a second launch does not duplicate or rewrite them.

use std::path::PathBuf;

use korestra_api::launch::{launch, LauncherConfig};

#[path = "../../korestra-storage/tests/pg_retrieval_harness.rs"]
mod harness;
use harness::TempPostgres;

fn tmp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "korestra-install-identity-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[tokio::test]
async fn a_launch_with_a_ledger_records_its_own_tenant_and_principal() {
    let pg = TempPostgres::start().await.expect("throwaway postgres");
    let dir = tmp_dir("launch");

    let launched = launch(LauncherConfig::local(
        dir.clone(),
        0,
        Some(pg.url().to_string()),
    ))
    .await
    .expect("launch");
    let tenant = *launched.context.tenant_id.as_uuid();
    let principal = *launched.context.principal_id.as_uuid();
    drop(launched.listener);

    let tenant_rows: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM tenants WHERE id = $1 AND mode = 'local'")
            .bind(tenant)
            .fetch_one(&pg.pool)
            .await
            .unwrap();
    assert_eq!(
        tenant_rows, 1,
        "the installation's tenant is in the canonical ledger"
    );

    let principal_row: Option<(String, String)> =
        sqlx::query_as("SELECT role, status FROM principals WHERE tenant_id = $1 AND id = $2")
            .bind(tenant)
            .bind(principal)
            .fetch_optional(&pg.pool)
            .await
            .unwrap();
    let (role, status) = principal_row.expect(
        "the principal every request carries must exist in the ledger, or nothing can reference it",
    );
    assert_eq!(role, "owner", "the local operator is the owner");
    assert_eq!(status, "active");

    // A restart re-runs this path: it must be idempotent, not a second row
    // and not a rewritten identity.
    let again = launch(LauncherConfig::local(
        dir.clone(),
        0,
        Some(pg.url().to_string()),
    ))
    .await
    .expect("relaunch");
    assert_eq!(
        *again.context.principal_id.as_uuid(),
        principal,
        "identity is stable across restarts"
    );
    drop(again.listener);

    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM principals WHERE tenant_id = $1")
        .bind(tenant)
        .fetch_one(&pg.pool)
        .await
        .unwrap();
    assert_eq!(count, 1, "a restart does not duplicate the principal");

    std::fs::remove_dir_all(&dir).unwrap();
}
