// SPDX-License-Identifier: Apache-2.0
//! A fixed daily collection time.
//!
//! Collection runs at a fixed time; if the machine was off then, it runs when
//! it is on again: one successful run in 24 hours. Storage could schedule a
//! daily run, but nothing once let a person set the time: every source ran
//! every 60 minutes.

use axum::http::StatusCode;
use chrono::{Duration, Timelike, Utc};
use serde_json::json;
use uuid::Uuid;

#[path = "../../korestra-storage/tests/pg_retrieval_harness.rs"]
mod harness;
#[path = "support/loop_world.rs"]
mod loop_world;
use loop_world::World;

async fn schedules(w: &World) -> Vec<(String, i32, Option<i32>, String, chrono::DateTime<Utc>)> {
    sqlx::query_as(
        "SELECT mode, preferred_minute_utc, interval_minutes, timezone_label, next_run_at
           FROM collection_schedules WHERE tenant_id = $1 AND project_id = $2
          ORDER BY source_id",
    )
    .bind(w.tenant.as_uuid())
    .bind(w.project)
    .fetch_all(&w.pg.pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn a_project_collects_once_a_day_at_the_time_its_owner_sets() {
    let w = World::new("daily").await;
    let id = w.project;
    // A first source, on the default schedule.
    let (status, body) = w
        .call(
            "POST",
            &format!("/api/v1/projects/{id}/links"),
            Some(json!({"url": "https://github.com/acme/api"})),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let (status, got) = w
        .call("GET", &format!("/api/v1/projects/{id}/schedule"), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{got}");
    assert_eq!(got["mode"], "interval");
    assert_eq!(got["every_minutes"], 60);
    // Its first collection has happened; the next is an hour away.
    sqlx::query(
        "UPDATE collection_schedules SET next_run_at = NOW() + INTERVAL '30 minutes'
          WHERE tenant_id = $1 AND project_id = $2",
    )
    .bind(w.tenant.as_uuid())
    .bind(w.project)
    .execute(&w.pg.pool)
    .await
    .unwrap();

    // 09:00 in India (UTC+05:30) is 03:30 UTC.
    let (status, set) = w
        .call(
            "PUT",
            &format!("/api/v1/projects/{id}/schedule"),
            Some(
                json!({"mode": "daily", "at": "09:00", "utc_offset_minutes": 330,
                        "timezone": "Asia/Kolkata"}),
            ),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{set}");
    assert_eq!(set["mode"], "daily");
    assert_eq!(set["at"], "09:00");
    assert_eq!(set["at_minute_utc"], 210);
    let rows = schedules(&w).await;
    assert_eq!(rows.len(), 1);
    let (mode, minute, _, tz, next) = &rows[0];
    assert_eq!(
        (mode.as_str(), *minute, tz.as_str()),
        ("daily", 210, "Asia/Kolkata")
    );
    assert_eq!((next.hour(), next.minute()), (3, 30), "{next}");
    assert!(
        *next > Utc::now() && *next <= Utc::now() + Duration::hours(24),
        "{next}"
    );

    // A source added later runs on the project's time too.
    let (status, _) = w
        .call(
            "POST",
            &format!("/api/v1/projects/{id}/links"),
            Some(json!({"url": "PAY"})),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED);
    let rows = schedules(&w).await;
    assert_eq!(rows.len(), 2);
    assert!(
        rows.iter().all(|r| r.0 == "daily" && r.1 == 210),
        "{rows:?}"
    );
    // Its first collection still happens at once — connecting a source is not
    // a reason to wait until tomorrow.
    assert_eq!(
        rows.iter().filter(|r| r.4 <= Utc::now()).count(),
        1,
        "{rows:?}"
    );
    // Setting the time again keeps that pending first run.
    let (status, _) = w
        .call(
            "PUT",
            &format!("/api/v1/projects/{id}/schedule"),
            Some(
                json!({"mode": "daily", "at": "09:00", "utc_offset_minutes": 330,
                        "timezone": "Asia/Kolkata"}),
            ),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        schedules(&w)
            .await
            .iter()
            .filter(|r| r.4 <= Utc::now())
            .count(),
        1
    );

    // The machine was off at 09:00: the missed run happens as soon as the
    // scheduler ticks, once, and the next one is tomorrow at 09:00.
    sqlx::query(
        "UPDATE collection_schedules SET next_run_at = NOW() - INTERVAL '3 days'
          WHERE tenant_id = $1 AND project_id = $2",
    )
    .bind(w.tenant.as_uuid())
    .bind(w.project)
    .execute(&w.pg.pool)
    .await
    .unwrap();
    let out = korestra_storage::scheduler::enqueue_due_slots(&w.pg.pool, Utc::now(), 7, 5)
        .await
        .unwrap();
    assert_eq!(out.jobs_enqueued, 2, "one catch-up run per source: {out:?}");
    for (_, _, _, _, next) in schedules(&w).await {
        assert_eq!((next.hour(), next.minute()), (3, 30));
        assert!(next > Utc::now());
    }

    // Back to "every 2 hours".
    let (status, set) = w
        .call(
            "PUT",
            &format!("/api/v1/projects/{id}/schedule"),
            Some(json!({"mode": "interval", "every_minutes": 120})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{set}");
    assert!(schedules(&w)
        .await
        .iter()
        .all(|r| r.0 == "interval" && r.2 == Some(120)));

    // Nonsense is refused, and changes nothing.
    for bad in [
        json!({"mode": "daily", "at": "25:00", "utc_offset_minutes": 0}),
        json!({"mode": "daily", "at": "9am"}),
        json!({"mode": "interval", "every_minutes": 2}),
        json!({"mode": "weekly"}),
    ] {
        let (status, body) = w
            .call(
                "PUT",
                &format!("/api/v1/projects/{id}/schedule"),
                Some(bad.clone()),
            )
            .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{bad}: {body}");
    }
    let (status, _) = w
        .call(
            "GET",
            &format!("/api/v1/projects/{}/schedule", Uuid::new_v4()),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    w.finish().await;
}

/// Discovery follows the project's daily time: it is due once after each
/// scheduled time, and a missed one runs when the machine is back.
#[test]
fn discovery_is_due_once_after_each_daily_time() {
    use korestra_api::schedule::due_since;
    let t = |s: &str| {
        chrono::DateTime::parse_from_rfc3339(s)
            .unwrap()
            .with_timezone(&Utc)
    };
    // Daily at 03:30 UTC.
    let now = t("2026-09-24T10:00:00Z");
    assert!(due_since(210, None, now), "never ran");
    assert!(
        due_since(210, Some(t("2026-09-23T04:00:00Z")), now),
        "last ran before today's 03:30"
    );
    assert!(
        !due_since(210, Some(t("2026-09-24T03:31:00Z")), now),
        "already ran after today's 03:30"
    );
    // Before today's time, yesterday's slot is the one that counts.
    let early = t("2026-09-24T02:00:00Z");
    assert!(!due_since(210, Some(t("2026-09-23T03:45:00Z")), early));
    assert!(due_since(210, Some(t("2026-09-22T23:00:00Z")), early));
}

/// Shared-mode e2e: the Schedule card said "Next: now (due)"
/// for good — it showed the legacy per-source collection time, which only
/// local mode's collection loop moves, while the agent runs on the project's
/// own schedule from its last run. And a frequent-questions run counted as
/// that last run, putting the project's agent off.
#[tokio::test]
async fn the_next_run_shown_is_the_agents_and_a_faq_run_does_not_put_it_off() {
    let w = World::new("next-agent-run").await;
    let id = w.project;
    let run = |trigger: &'static str, minutes_ago: i64| {
        let pool = w.pg.pool.clone();
        let tenant = *w.tenant.as_uuid();
        let by = *w.principal.as_uuid();
        async move {
            sqlx::query(
                "INSERT INTO agent_runs (tenant_id, project_id, id, trigger, status, search_mode,
                                         started_by, started_at, finished_at)
                 VALUES ($1, $2, $3, $4, 'done', 'links', $6, NOW() - make_interval(mins => $5),
                         NOW() - make_interval(mins => $5))",
            )
            .bind(tenant)
            .bind(id)
            .bind(Uuid::new_v4())
            .bind(trigger)
            .bind(minutes_ago as i32)
            .bind(by)
            .execute(&pool)
            .await
            .unwrap();
        }
    };
    run("manual", 10).await;
    run("faq", 1).await;
    let (status, got) = w
        .call("GET", &format!("/api/v1/projects/{id}/schedule"), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{got}");
    let next: chrono::DateTime<Utc> = got["next_run_at"].as_str().unwrap().parse().unwrap();
    let expected = Utc::now() + Duration::minutes(50);
    assert!(
        (next - expected).num_seconds().abs() < 90,
        "60 minutes after the last agent run, not after the faq run: {next} vs {expected}"
    );
    let due = korestra_api::agent_worker::due_projects(
        &w.pg.pool,
        *w.tenant.as_uuid(),
        Utc::now() + Duration::minutes(52),
    )
    .await
    .unwrap();
    assert!(
        due.iter().any(|(p, _)| *p == id),
        "a faq run one minute ago must not postpone the agent: {due:?}"
    );
}
