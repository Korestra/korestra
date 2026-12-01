// SPDX-License-Identifier: Apache-2.0
//! A project's collection schedule:
//! every N minutes, or once a day at a set time — and when the machine was
//! off at that time, as soon as it is back.
//!
//! `GET /api/v1/projects/{id}/schedule`, `PUT` the same path.

use std::str::FromStr;

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::Json;
use chrono::{DateTime, Duration, Utc};
use serde::Deserialize;
use serde_json::{json, Value};
use sqlx::PgPool;
use uuid::Uuid;

use korestra_domain::ProjectId;
use korestra_storage::jobs::{next_run_after, ScheduleMode};

use crate::caller::Caller;
use crate::AppState;

type Refusal = (StatusCode, Json<Value>);

fn refuse(code: StatusCode, error: &str, detail: impl Into<String>) -> Refusal {
    (code, Json(json!({"error": error, "detail": detail.into()})))
}

/// Shortest interval a person may choose.
pub const MIN_EVERY_MINUTES: i32 = 5;
/// Longest interval: a week.
pub const MAX_EVERY_MINUTES: i32 = 10_080;

/// The start of the most recent daily slot at `minute_utc`, at or before `now`.
pub fn last_slot(minute_utc: i32, now: DateTime<Utc>) -> DateTime<Utc> {
    let midnight = now
        .date_naive()
        .and_hms_opt(0, 0, 0)
        .expect("midnight exists")
        .and_utc();
    let today = midnight + Duration::minutes(minute_utc as i64);
    if today <= now {
        today
    } else {
        today - Duration::days(1)
    }
}

/// Whether a daily job at `minute_utc` is due, given when it last started:
/// once after each daily time, and a missed one as soon as it is asked.
pub fn due_since(minute_utc: i32, last: Option<DateTime<Utc>>, now: DateTime<Utc>) -> bool {
    match last {
        None => true,
        Some(last) => last < last_slot(minute_utc, now),
    }
}

/// When the project's agent last started a run that counts for its
/// schedule: a run of the earlier frequent-questions job (`faq`) does not.
pub async fn last_agent_run(
    pool: &PgPool,
    tenant: Uuid,
    project: Uuid,
) -> Result<Option<DateTime<Utc>>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT max(started_at) FROM agent_runs
          WHERE tenant_id = $1 AND project_id = $2 AND trigger <> 'faq'",
    )
    .bind(tenant)
    .bind(project)
    .fetch_one(pool)
    .await
}

/// When the agent runs next on this schedule (`None` when it is off); a
/// time in the past means it is due now.
pub fn next_agent_run(
    mode: &str,
    every_minutes: i32,
    at_minute_utc: i32,
    last: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> Option<DateTime<Utc>> {
    match (mode, last) {
        ("off", _) => None,
        (_, None) => Some(now),
        ("daily", last) if due_since(at_minute_utc, last, now) => Some(now),
        ("daily", _) => Some(last_slot(at_minute_utc, now) + Duration::days(1)),
        (_, Some(last)) => Some(last + Duration::minutes(every_minutes.max(1) as i64)),
    }
}

/// `HH:MM` → minutes past midnight.
pub fn parse_hhmm(at: &str) -> Option<i32> {
    let (h, m) = at.trim().split_once(':')?;
    if h.is_empty() || h.len() > 2 || m.len() != 2 {
        return None;
    }
    let h: i32 = h.parse().ok()?;
    let m: i32 = m.parse().ok()?;
    ((0..24).contains(&h) && (0..60).contains(&m)).then_some(h * 60 + m)
}

/// Local minutes past midnight at `utc_offset_minutes` east of UTC → the
/// same moment as a UTC minute.
pub fn to_utc_minute(local_minute: i32, utc_offset_minutes: i32) -> i32 {
    (local_minute - utc_offset_minutes).rem_euclid(1440)
}

#[derive(Debug, Clone, Deserialize)]
pub struct ScheduleRequest {
    /// `interval` | `daily`
    pub mode: String,
    #[serde(default)]
    pub every_minutes: Option<i32>,
    /// Local time, `HH:MM`.
    #[serde(default)]
    pub at: Option<String>,
    /// The setter's offset east of UTC, in minutes (India: 330).
    #[serde(default)]
    pub utc_offset_minutes: Option<i32>,
    /// A label for the setter's timezone (`Asia/Kolkata`).
    #[serde(default)]
    pub timezone: Option<String>,
}

/// What a schedule request means once checked: `(mode, every, at_minute_utc,
/// timezone, local HH:MM)`.
pub fn validate(req: &ScheduleRequest) -> Result<(String, i32, i32, String), String> {
    match req.mode.as_str() {
        "interval" => {
            let every = req.every_minutes.unwrap_or(60);
            if !(MIN_EVERY_MINUTES..=MAX_EVERY_MINUTES).contains(&every) {
                return Err(format!(
                    "every_minutes must be between {MIN_EVERY_MINUTES} and {MAX_EVERY_MINUTES}"
                ));
            }
            Ok(("interval".into(), every, 0, "UTC".into()))
        }
        "daily" => {
            let at = req.at.as_deref().unwrap_or("");
            let local = parse_hhmm(at)
                .ok_or_else(|| format!("'{at}' is not a time of day (HH:MM, 24-hour)"))?;
            let offset = req
                .utc_offset_minutes
                .ok_or("utc_offset_minutes is required with a daily time")?;
            if !(-14 * 60..=14 * 60).contains(&offset) {
                return Err("utc_offset_minutes must be between -840 and 840".into());
            }
            let tz = req
                .timezone
                .as_deref()
                .map(str::trim)
                .filter(|t| !t.is_empty() && t.len() <= 64)
                .map(String::from)
                .unwrap_or_else(|| offset_label(offset));
            Ok(("daily".into(), 60, to_utc_minute(local, offset), tz))
        }
        "off" => Ok(("off".into(), 60, 0, "UTC".into())),
        other => Err(format!(
            "mode must be interval, daily or off, not '{other}'"
        )),
    }
}

/// `UTC+05:30`.
pub fn offset_label(offset: i32) -> String {
    let sign = if offset < 0 { '-' } else { '+' };
    let a = offset.abs();
    format!("UTC{sign}{:02}:{:02}", a / 60, a % 60)
}

/// The project's schedule as the page shows it.
pub async fn view(
    pool: &PgPool,
    tenant: Uuid,
    project: Uuid,
) -> Result<Option<Value>, sqlx::Error> {
    let row: Option<(String, i32, i32, String)> = sqlx::query_as(
        "SELECT collect_mode, collect_every_minutes, collect_at_minute_utc, collect_timezone
           FROM projects WHERE tenant_id = $1 AND id = $2",
    )
    .bind(tenant)
    .bind(project)
    .fetch_optional(pool)
    .await?;
    let Some((mode, every, at_utc, tz)) = row else {
        return Ok(None);
    };
    // The project agent is what runs on this schedule (agent-driven
    // harness): when it runs next follows from its last run, as the worker
    // decides it (`agent_worker::is_due`) — not the per-source collection
    // rows, which only local mode's collection loop moves.
    let last = last_agent_run(pool, tenant, project).await?;
    let next = next_agent_run(&mode, every, at_utc, last, Utc::now());
    let lock_reason = crate::rag::conversion_lock_reason(pool, tenant, project).await;
    Ok(Some(json!({
        "mode": mode,
        "every_minutes": every,
        "at_minute_utc": at_utc,
        "timezone": tz,
        "next_run_at": next,
        "rag_locked": lock_reason.is_some(),
        "rag_lock_reason": lock_reason,
    })))
}

/// Apply a checked schedule to the project and every one of its collection
/// schedules. A source whose run is already due keeps it (connecting a
/// source is not a reason to wait until tomorrow); the others move to the
/// next slot of the new schedule.
pub async fn apply(
    pool: &PgPool,
    tenant: Uuid,
    project: Uuid,
    (mode, every, at_minute, tz): &(String, i32, i32, String),
) -> Result<(), sqlx::Error> {
    if mode == "off" {
        // Only the switch: the interval / daily time is kept for turning it on.
        sqlx::query(
            "UPDATE projects SET collect_mode = 'off', updated_at = NOW()
              WHERE tenant_id = $1 AND id = $2",
        )
        .bind(tenant)
        .bind(project)
        .execute(pool)
        .await?;
        return Ok(());
    }
    let now = Utc::now();
    let daily = mode == "daily";
    let next = if daily {
        next_run_after(ScheduleMode::Daily, *at_minute, None, now)
    } else {
        next_run_after(ScheduleMode::Interval, 0, Some(*every), now)
    }
    .map_err(|e| sqlx::Error::Protocol(e.to_string()))?;
    let mut tx = pool.begin().await?;
    sqlx::query(
        "UPDATE projects SET collect_mode = $3, collect_every_minutes = $4,
                collect_at_minute_utc = $5, collect_timezone = $6, updated_at = NOW()
          WHERE tenant_id = $1 AND id = $2",
    )
    .bind(tenant)
    .bind(project)
    .bind(mode)
    .bind(every)
    .bind(at_minute)
    .bind(tz)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "UPDATE collection_schedules
            SET mode = $3, preferred_minute_utc = $4, interval_minutes = $5,
                timezone_label = $6,
                next_run_at = CASE WHEN next_run_at <= $8 THEN next_run_at ELSE $7 END,
                updated_at = NOW()
          WHERE tenant_id = $1 AND project_id = $2",
    )
    .bind(tenant)
    .bind(project)
    .bind(mode)
    .bind(if daily { *at_minute } else { 0 })
    .bind(if daily { None } else { Some(*every) })
    .bind(tz)
    .bind(next)
    .bind(now)
    .execute(&mut *tx)
    .await?;
    tx.commit().await
}

async fn allowed(
    state: &AppState,
    caller: &Caller,
    id: &str,
    action: korestra_domain::authz::Action,
) -> Result<(PgPool, Uuid, Uuid), Refusal> {
    let project = ProjectId::from_str(id)
        .map_err(|_| refuse(StatusCode::NOT_FOUND, "not_found", "project not found"))?;
    crate::projects::gate(state, caller, Some(project), action)
        .await
        .map_err(|(code, body)| {
            (
                code,
                Json(serde_json::to_value(&body.0).unwrap_or_default()),
            )
        })?;
    let pool = state.pg.clone().ok_or_else(|| {
        refuse(
            StatusCode::SERVICE_UNAVAILABLE,
            "ledger_unavailable",
            "schedules need the ledger database",
        )
    })?;
    Ok((
        pool,
        *caller.context.tenant_id.as_uuid(),
        *project.as_uuid(),
    ))
}

fn with_local(mut v: Value, offset: Option<i32>) -> Value {
    if v["mode"] == "daily" {
        let utc = v["at_minute_utc"].as_i64().unwrap_or(0) as i32;
        let local = (utc + offset.unwrap_or(0)).rem_euclid(1440);
        v["at"] = json!(format!("{:02}:{:02}", local / 60, local % 60));
    }
    v
}

pub async fn get_schedule(
    State(state): State<AppState>,
    caller: Caller,
    Path(id): Path<String>,
) -> Result<Json<Value>, Refusal> {
    let (pool, tenant, project) = allowed(
        &state,
        &caller,
        &id,
        korestra_domain::authz::Action::ReadContent,
    )
    .await?;
    let v = view(&pool, tenant, project)
        .await
        .map_err(|e| refuse(StatusCode::INTERNAL_SERVER_ERROR, "internal", e.to_string()))?
        .ok_or_else(|| refuse(StatusCode::NOT_FOUND, "not_found", "project not found"))?;
    Ok(Json(v))
}

pub async fn put_schedule(
    State(state): State<AppState>,
    caller: Caller,
    Path(id): Path<String>,
    Json(req): Json<ScheduleRequest>,
) -> Result<Json<Value>, Refusal> {
    let (pool, tenant, project) = allowed(
        &state,
        &caller,
        &id,
        korestra_domain::authz::Action::ManageSources,
    )
    .await?;
    let checked = validate(&req)
        .map_err(|e| refuse(StatusCode::UNPROCESSABLE_ENTITY, "invalid_schedule", e))?;
    let internal =
        |e: sqlx::Error| refuse(StatusCode::INTERNAL_SERVER_ERROR, "internal", e.to_string());
    if view(&pool, tenant, project)
        .await
        .map_err(internal)?
        .is_none()
    {
        return Err(refuse(
            StatusCode::NOT_FOUND,
            "not_found",
            "project not found",
        ));
    }
    apply(&pool, tenant, project, &checked)
        .await
        .map_err(internal)?;
    let v = view(&pool, tenant, project)
        .await
        .map_err(internal)?
        .unwrap_or_default();
    Ok(Json(with_local(v, req.utc_offset_minutes)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_local_time_is_stored_as_the_same_moment_in_utc() {
        assert_eq!(parse_hhmm("09:00"), Some(540));
        assert_eq!(parse_hhmm("9:05"), Some(545));
        for bad in ["24:00", "9am", "09:60", "", "0900", "09:0"] {
            assert_eq!(parse_hhmm(bad), None, "{bad}");
        }
        assert_eq!(to_utc_minute(540, 330), 210);
        assert_eq!(
            to_utc_minute(60, 330),
            1170,
            "01:00 IST is 19:30 UTC the day before"
        );
        assert_eq!(to_utc_minute(1380, -300), 240);
        assert_eq!(offset_label(330), "UTC+05:30");
        assert_eq!(offset_label(-300), "UTC-05:00");
    }
}
