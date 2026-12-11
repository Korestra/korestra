// SPDX-License-Identifier: Apache-2.0
//! Reference search:
//! after collecting, local-mode Korestra looks for the project everywhere the
//! owner's tokens reach, stores what it finds — inside the links too, so it
//! is read before the rest of a large linked container — as revisions the
//! proposal pass reads, and asks only for what changed since the start of
//! its last successful run.

use korestra_api::references::{search_references, ReferenceSettings};

#[path = "support/chat_fixture.rs"]
mod chat_fixture;
#[path = "../../korestra-storage/tests/pg_retrieval_harness.rs"]
mod harness;
use chat_fixture::*;

async fn stored(f: &Fixture) -> Vec<(String, String)> {
    sqlx::query_as(
        "SELECT r.item_ref, s.provider FROM source_revisions r
           JOIN sources s ON s.tenant_id = r.tenant_id AND s.project_id = r.project_id
                         AND s.id = r.source_id
          WHERE r.tenant_id = $1 AND r.project_id = $2 AND s.provider = 'reference'
          ORDER BY r.item_ref",
    )
    .bind(f.ctx.tenant_id.as_uuid())
    .bind(f.project.as_uuid())
    .fetch_all(&f.pg.pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn references_beyond_the_links_are_collected_once_and_then_only_what_changed() {
    let f = fixture().await;
    let live = FakeLive::default();
    let settings = ReferenceSettings {
        every: chrono::Duration::zero(),
        per_provider: 10,
    };
    let tenant = *f.ctx.tenant_id.as_uuid();
    let project = *f.project.as_uuid();

    let first = search_references(
        &f.pg.pool,
        &f.state.evidence,
        &live,
        None,
        f.ctx,
        project,
        settings,
    )
    .await
    .unwrap();
    let jira = first.iter().find(|r| r.provider == "jira").unwrap();
    assert_eq!(jira.since, None, "a first run has nothing to read after");
    assert_eq!(jira.found, 2, "{first:?}");
    assert_eq!(
        jira.in_links, 1,
        "PAY is linked: found there, and kept so it is read first"
    );
    assert_eq!(jira.stored, 2, "{first:?}");
    let refs = stored(&f).await;
    assert!(
        refs.iter().any(|(item, _)| item.contains("SEC-1")),
        "{refs:?}"
    );
    assert!(
        refs.iter().any(|(item, _)| item.contains("PAY-7")),
        "{refs:?}"
    );
    assert!(
        live.called()
            .contains(&"find_references jira \"Chemicals API\" since=none".to_string()),
        "{:?}",
        live.called()
    );

    // What a later proposal pass reads: the found item's own text.
    let (object,): (String,) = sqlx::query_as(
        "SELECT r.object_ref FROM source_revisions r WHERE r.tenant_id = $1
            AND r.project_id = $2 AND r.item_ref LIKE '%SEC-1%'",
    )
    .bind(tenant)
    .bind(project)
    .fetch_one(&f.pg.pool)
    .await
    .unwrap();
    let record: serde_json::Value =
        serde_json::from_slice(&f.state.evidence.get_by_str(&object).unwrap()).unwrap();
    let text = korestra_api::distill::revision_text(&record).unwrap();
    assert!(text.contains("SEC-REFERENCE-MARKER"), "{text}");

    let (start, started): (chrono::DateTime<chrono::Utc>, chrono::DateTime<chrono::Utc>) =
        sqlx::query_as(
            "SELECT last_success_started_at, last_started_at FROM agent_checkpoints
              WHERE tenant_id = $1 AND project_id = $2 AND agent = 'references'
                AND scope = 'jira'",
        )
        .bind(tenant)
        .bind(project)
        .fetch_one(&f.pg.pool)
        .await
        .unwrap();
    assert_eq!(
        start, started,
        "the checkpoint is when the successful run STARTED, not when it ended"
    );

    // The next run asks only for what changed since that run STARTED, and
    // stores nothing twice.
    let second = search_references(
        &f.pg.pool,
        &f.state.evidence,
        &live,
        None,
        f.ctx,
        project,
        settings,
    )
    .await
    .unwrap();
    let jira = second.iter().find(|r| r.provider == "jira").unwrap();
    assert_eq!(jira.since, Some(start));
    assert_eq!(jira.stored, 0, "{second:?}");
    assert_eq!(stored(&f).await.len(), refs.len());

    // Not due yet: nothing is asked.
    let calls = live.called().len();
    let third = search_references(
        &f.pg.pool,
        &f.state.evidence,
        &live,
        None,
        f.ctx,
        project,
        ReferenceSettings {
            every: chrono::Duration::minutes(60),
            per_provider: 10,
        },
    )
    .await
    .unwrap();
    assert!(third.iter().all(|r| r.skipped.is_some()), "{third:?}");
    assert_eq!(live.called().len(), calls);

    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}
