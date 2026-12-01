// SPDX-License-Identifier: Apache-2.0
//! Tokens and cost of every agent run, chat reply and memory rewrite.
//!
//! A model connection counts its calls' input, cache-read, cache-write and
//! output tokens and knows its prices (the owner's settings, else the
//! provider's model list). What one run, reply or rewrite used is the
//! difference between two readings of that count; its cost is priced when it
//! is recorded and not recomputed later.

use std::collections::BTreeMap;

use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::Json;
use korestra_model::ModelService;
pub use korestra_model::{ModelPrices, TokenUsage};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sqlx::{PgPool, Row};
use uuid::Uuid;

use crate::caller::{ApiError, Caller};
use crate::AppState;

/// What one run, reply or rewrite used and cost.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Spend {
    pub model: String,
    pub usage: TokenUsage,
    /// US dollars; `None` when the model's price is unknown.
    pub cost_usd: Option<f64>,
    /// `settings` | `provider` | `litellm` | `unknown`
    pub price_source: String,
}

impl Spend {
    /// What `model` used since `start` was read from it.
    pub fn of(model: &ModelService, name: &str, start: &TokenUsage) -> Spend {
        let usage = model.usage().since(start);
        let (_, source) = model.prices();
        Spend {
            model: name.to_string(),
            usage,
            cost_usd: model.cost_of(&usage),
            price_source: source.to_string(),
        }
    }
}

/// "1 250 000 input (600 000 cache read, 300 000 cache write), 200 000
/// output — $4.52" — for log lines and the CLI.
pub fn describe(usage: &TokenUsage, cost: Option<f64>) -> String {
    let mut cached = Vec::new();
    if usage.cache_read > 0 {
        cached.push(format!("{} cache read", usage.cache_read));
    }
    if usage.cache_write > 0 {
        cached.push(format!("{} cache write", usage.cache_write));
    }
    format!(
        "{} input{}, {} output — {}",
        usage.input,
        if cached.is_empty() {
            String::new()
        } else {
            format!(" ({})", cached.join(", "))
        },
        usage.output,
        dollars(cost)
    )
}

/// "$0.0185"; "cost unknown" without a price.
pub fn dollars(cost: Option<f64>) -> String {
    match cost {
        None => {
            "cost unknown (no price: set LLM_PRICE_* or use a provider that lists prices)".into()
        }
        Some(c) if c > 0.0 && c < 0.1 => format!("${c:.4}"),
        Some(c) => format!("${c:.2}"),
    }
}

fn int(n: u64) -> i64 {
    n.min(i64::MAX as u64) as i64
}

/// The spend of a chat reply, on its row.
pub async fn record_chat_reply(
    pool: &PgPool,
    tenant: Uuid,
    project: Uuid,
    session: Uuid,
    seq: i32,
    spend: &Spend,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE chat_messages
            SET model = $5, model_calls = $6, input_tokens = $7, cache_read_tokens = $8,
                cache_write_tokens = $9, output_tokens = $10, cost_usd = $11::float8::numeric,
                price_source = $12
          WHERE tenant_id = $1 AND project_id = $2 AND session_id = $3 AND seq = $4",
    )
    .bind(tenant)
    .bind(project)
    .bind(session)
    .bind(seq)
    .bind(&spend.model)
    .bind(spend.usage.calls.min(i32::MAX as u64) as i32)
    .bind(int(spend.usage.input))
    .bind(int(spend.usage.cache_read))
    .bind(int(spend.usage.cache_write))
    .bind(int(spend.usage.output))
    .bind(spend.cost_usd)
    .bind(&spend.price_source)
    .execute(pool)
    .await?;
    Ok(())
}

/// The spend of a memory rewrite after a Submit, on its submission.
pub async fn record_submission(
    pool: &PgPool,
    tenant: Uuid,
    project: Uuid,
    submission: Uuid,
    spend: &Spend,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE review_submissions
            SET model = $4, model_calls = $5, input_tokens = $6, cache_read_tokens = $7,
                cache_write_tokens = $8, output_tokens = $9, cost_usd = $10::float8::numeric,
                price_source = $11
          WHERE tenant_id = $1 AND project_id = $2 AND id = $3",
    )
    .bind(tenant)
    .bind(project)
    .bind(submission)
    .bind(&spend.model)
    .bind(spend.usage.calls.min(i32::MAX as u64) as i32)
    .bind(int(spend.usage.input))
    .bind(int(spend.usage.cache_read))
    .bind(int(spend.usage.cache_write))
    .bind(int(spend.usage.output))
    .bind(spend.cost_usd)
    .bind(&spend.price_source)
    .execute(pool)
    .await?;
    Ok(())
}

/// One recorded batch or query of RAG embedding usage (storing vectors or
/// retrieving query embeddings).
#[derive(Debug, Clone)]
pub struct EmbeddingUsageRecord<'a> {
    pub tenant: Uuid,
    pub project: Uuid,
    /// `"store"` | `"retrieve"`
    pub operation: &'a str,
    /// `"conversion"` | `"sync_references"` | `"sync_claims"` |
    /// `"search_references"` | `"search_memory"` | `"search_claims"`
    pub source: &'a str,
    pub principal: Option<Uuid>,
    pub model: &'a str,
    pub provider: &'a str,
    pub model_calls: u64,
    pub input_tokens: u64,
    pub cost_usd: Option<f64>,
    pub price_source: &'a str,
}

/// Record RAG embedding usage (store or retrieve) so it is counted in the
/// Usage tab, daily rollups, and organization token budgets.
pub async fn record_embedding_usage(
    pool: &PgPool,
    rec: &EmbeddingUsageRecord<'_>,
) -> Result<(), sqlx::Error> {
    if rec.model_calls == 0 && rec.input_tokens == 0 {
        return Ok(());
    }
    sqlx::query(
        r#"
        INSERT INTO rag_embedding_usage
            (tenant_id, project_id, id, operation, source, principal_id, model, provider,
             model_calls, input_tokens, cost_usd, price_source, created_at)
        VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11::float8::numeric, $12, NOW())
        "#,
    )
    .bind(rec.tenant)
    .bind(rec.project)
    .bind(Uuid::new_v4())
    .bind(rec.operation)
    .bind(rec.source)
    .bind(rec.principal)
    .bind(rec.model)
    .bind(rec.provider)
    .bind(rec.model_calls.min(i32::MAX as u64) as i32)
    .bind(int(rec.input_tokens))
    .bind(rec.cost_usd)
    .bind(rec.price_source)
    .execute(pool)
    .await?;
    Ok(())
}

/// The spend of an agent run so far, on its row (the run updates it as it
/// goes).
pub async fn record_run(
    pool: &PgPool,
    tenant: Uuid,
    run: Uuid,
    spend: &Spend,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE agent_runs
            SET input_tokens = $3, cache_read_tokens = $4, cache_write_tokens = $5,
                output_tokens = $6, cost_usd = $7::float8::numeric, price_source = $8
          WHERE tenant_id = $1 AND id = $2",
    )
    .bind(tenant)
    .bind(run)
    .bind(int(spend.usage.input))
    .bind(int(spend.usage.cache_read))
    .bind(int(spend.usage.cache_write))
    .bind(int(spend.usage.output))
    .bind(spend.cost_usd)
    .bind(&spend.price_source)
    .execute(pool)
    .await?;
    Ok(())
}

/// The columns every usage row carries, as selected below.
macro_rules! usage_columns {
    () => {
        "model_calls, input_tokens, cache_read_tokens, cache_write_tokens, output_tokens,
         cost_usd::float8 AS cost_usd, price_source"
    };
}

fn usage_json(r: &sqlx::postgres::PgRow) -> serde_json::Map<String, Value> {
    let mut m = serde_json::Map::new();
    m.insert("model_calls".into(), json!(r.get::<i32, _>("model_calls")));
    for c in [
        "input_tokens",
        "cache_read_tokens",
        "cache_write_tokens",
        "output_tokens",
    ] {
        m.insert(c.into(), json!(r.get::<i64, _>(c)));
    }
    m.insert(
        "cost_usd".into(),
        json!(r.get::<Option<f64>, _>("cost_usd")),
    );
    m.insert(
        "price_source".into(),
        json!(r.get::<String, _>("price_source")),
    );
    m
}

/// Sums of rows; a row that used tokens at an unknown price is `unpriced`.
#[derive(Debug, Default, Clone, Serialize)]
pub struct Totals {
    pub count: usize,
    pub model_calls: i64,
    pub input_tokens: i64,
    pub cache_read_tokens: i64,
    pub cache_write_tokens: i64,
    pub output_tokens: i64,
    pub cost_usd: f64,
    pub unpriced: usize,
}

impl Totals {
    fn merge(&mut self, other: &Totals) {
        self.count += other.count;
        self.model_calls += other.model_calls;
        self.input_tokens += other.input_tokens;
        self.cache_read_tokens += other.cache_read_tokens;
        self.cache_write_tokens += other.cache_write_tokens;
        self.output_tokens += other.output_tokens;
        self.cost_usd += other.cost_usd;
        self.unpriced += other.unpriced;
    }
}

#[derive(Debug, Deserialize)]
pub struct UsageQuery {
    /// One project; all the caller may read when absent.
    pub project: Option<Uuid>,
    /// Today and the N − 1 days before it in `tz` (default 30); 0 for all
    /// time. Ignored when `from` or `to` is given.
    pub days: Option<i64>,
    /// A range of timestamps (RFC 3339, any offset): `from` included, `to`
    /// not.
    pub from: Option<chrono::DateTime<chrono::Utc>>,
    pub to: Option<chrono::DateTime<chrono::Utc>>,
    /// The caller's time zone (IANA name, e.g. `Asia/Kolkata`; default UTC):
    /// where a day starts and ends.
    pub tz: Option<String>,
    /// 0-based page of the per-day list.
    pub days_page: Option<i64>,
    /// Rows per list (default 25, at most 200).
    pub page_size: Option<i64>,
    /// 0-based page of each list.
    pub runs_page: Option<i64>,
    pub chats_page: Option<i64>,
    pub rewrites_page: Option<i64>,
    pub embeddings_page: Option<i64>,
}

/// Which page of each list to return.
#[derive(Debug, Clone, Copy)]
pub struct Paging {
    pub page_size: i64,
    pub runs_page: i64,
    pub chats_page: i64,
    pub rewrites_page: i64,
    pub embeddings_page: i64,
    pub days_page: i64,
}

pub const DEFAULT_PAGE_SIZE: i64 = 25;
pub const MAX_PAGE_SIZE: i64 = 200;

impl Default for Paging {
    fn default() -> Self {
        Self {
            page_size: DEFAULT_PAGE_SIZE,
            runs_page: 0,
            chats_page: 0,
            rewrites_page: 0,
            embeddings_page: 0,
            days_page: 0,
        }
    }
}

impl Paging {
    /// Every row, for a caller that prints them all (`korestra usage`).
    pub fn first(rows: i64) -> Self {
        Self {
            page_size: rows.max(1),
            ..Self::default()
        }
    }

    fn from_query(q: &UsageQuery) -> Self {
        let page = |p: Option<i64>| p.unwrap_or(0).max(0);
        Self {
            page_size: q
                .page_size
                .unwrap_or(DEFAULT_PAGE_SIZE)
                .clamp(1, MAX_PAGE_SIZE),
            runs_page: page(q.runs_page),
            chats_page: page(q.chats_page),
            rewrites_page: page(q.rewrites_page),
            embeddings_page: page(q.embeddings_page),
            days_page: page(q.days_page),
        }
    }

    fn offset(&self, page: i64) -> i64 {
        page.saturating_mul(self.page_size)
    }
}

/// What period a report covers: whole days of `time_zone`, or a range of
/// timestamps.
#[derive(Debug, Clone)]
pub struct Period {
    /// Today and the `days − 1` days before it; 0 for all time. Used only
    /// when neither `from` nor `to` is set.
    pub days: i64,
    pub from: Option<chrono::DateTime<chrono::Utc>>,
    pub to: Option<chrono::DateTime<chrono::Utc>>,
    /// An IANA zone name PostgreSQL knows; where each day starts.
    pub time_zone: String,
}

impl Period {
    /// The last `days` days of UTC.
    pub fn days(days: i64) -> Self {
        Self {
            days,
            from: None,
            to: None,
            time_zone: "UTC".into(),
        }
    }

    fn from_query(q: &UsageQuery) -> Self {
        Self {
            days: q.days.unwrap_or(30),
            from: q.from,
            to: q.to,
            time_zone: q
                .tz
                .as_deref()
                .map(str::trim)
                .filter(|z| !z.is_empty())
                .unwrap_or("UTC")
                .to_string(),
        }
    }
}

/// Why a period cannot be reported.
#[derive(Debug)]
pub enum PeriodError {
    /// PostgreSQL does not know the zone.
    TimeZone(String),
    /// `to` is not after `from`.
    Range,
    Db(sqlx::Error),
}

impl std::fmt::Display for PeriodError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PeriodError::TimeZone(z) => write!(
                f,
                "unknown time zone {z:?} (use an IANA name such as Europe/Berlin)"
            ),
            PeriodError::Range => write!(f, "the end of the range must be after its start"),
            PeriodError::Db(e) => write!(f, "{e}"),
        }
    }
}

impl From<sqlx::Error> for PeriodError {
    fn from(e: sqlx::Error) -> Self {
        PeriodError::Db(e)
    }
}

/// The instants a period covers, `[since, until)` (`None` is open), and the
/// zone its days are counted in. `days` starts at midnight of the zone,
/// `days − 1` days before today.
async fn bounds(pool: &PgPool, period: &Period) -> Result<(Bounds, String), PeriodError> {
    // A former name a browser still reports (`Asia/Calcutta`) is its zone now.
    let zone = crate::time_zone_links::canonical(&period.time_zone).to_string();
    // A name, not an offset expression: PostgreSQL reads "UTC+5" as five
    // hours WEST, which no browser means.
    let named = !zone.is_empty()
        && zone.len() <= 64
        && zone
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '_' | '-' | '+'))
        && !zone.starts_with(['+', '-']);
    let known = named
        && sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS (SELECT 1 FROM pg_timezone_names WHERE name = $1)",
        )
        .bind(&zone)
        .fetch_one(pool)
        .await?;
    if !known {
        return Err(PeriodError::TimeZone(period.time_zone.clone()));
    }
    if period.from.is_some() || period.to.is_some() {
        if let (Some(a), Some(b)) = (period.from, period.to) {
            if b <= a {
                return Err(PeriodError::Range);
            }
        }
        return Ok(((period.from, period.to), zone));
    }
    if period.days <= 0 {
        return Ok(((None, None), zone));
    }
    let since: chrono::DateTime<chrono::Utc> = sqlx::query_scalar(
        "SELECT (date_trunc('day', now() AT TIME ZONE $1) - make_interval(days => $2::int - 1))
                AT TIME ZONE $1",
    )
    .bind(&zone)
    .bind(period.days.min(100_000) as i32)
    .fetch_one(pool)
    .await?;
    Ok(((Some(since), None), zone))
}

pub const COST_NOTE: &str = "Costs are computed from list prices (the prices set with the \
model on Settings → Model → Advanced, else the provider's model list) \
and the token counts the provider reported. They are not the \
provider's invoice: discounts, per-request fees and tool charges are not included.";

/// What the caller may see: projects of this tenant, each authorized.
/// The projects `caller` holds `action` in (`only`: just that one).
async fn visible_projects(
    state: &AppState,
    caller: &Caller,
    pool: &PgPool,
    only: Option<Uuid>,
    action: korestra_domain::authz::Action,
) -> Result<BTreeMap<Uuid, String>, ApiError> {
    let tenant = *caller.context.tenant_id.as_uuid();
    let rows: Vec<(Uuid, String)> = sqlx::query_as(
        "SELECT id, name FROM projects WHERE tenant_id = $1 AND ($2::uuid IS NULL OR id = $2)",
    )
    .bind(tenant)
    .bind(only)
    .fetch_all(pool)
    .await
    .map_err(failed)?;
    let mut out = BTreeMap::new();
    for (id, name) in rows {
        let allowed = state
            .authorize(
                caller,
                Some(korestra_domain::ProjectId::from_uuid(id)),
                action,
            )
            .await
            .is_ok();
        if allowed {
            out.insert(id, name);
        }
    }
    Ok(out)
}

fn failed(e: sqlx::Error) -> ApiError {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(json!({"error": "usage_failed", "detail": e.to_string()})),
    )
}

fn period_failed(e: PeriodError) -> ApiError {
    let code = match &e {
        PeriodError::TimeZone(_) => "bad_time_zone",
        PeriodError::Range => "bad_range",
        PeriodError::Db(_) => "usage_failed",
    };
    let status = match &e {
        PeriodError::Db(_) => StatusCode::INTERNAL_SERVER_ERROR,
        _ => StatusCode::BAD_REQUEST,
    };
    (
        status,
        Json(json!({"error": code, "detail": e.to_string()})),
    )
}

/// `GET /api/v1/usage[?project=…&days=…|from=…&to=…&tz=…]` — agent runs,
/// the caller's own chats and memory rewrites with their tokens and cost,
/// each day of the caller's zone, and the totals.
pub async fn get_usage(
    State(state): State<AppState>,
    caller: Caller,
    Query(query): Query<UsageQuery>,
) -> Result<Json<Value>, ApiError> {
    let Some(pool) = state.pg.clone() else {
        return Err((
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error": "ledger_unavailable", "detail": "no database is connected"})),
        ));
    };
    if let Some(p) = query.project {
        state
            .authorize(
                &caller,
                Some(korestra_domain::ProjectId::from_uuid(p)),
                korestra_domain::authz::Action::ReadProjectMetadata,
            )
            .await?;
    }
    let report = usage_report(
        &state,
        &caller,
        &pool,
        query.project,
        &Period::from_query(&query),
        Paging::from_query(&query),
    )
    .await?;
    Ok(Json(report))
}

pub async fn usage_report(
    state: &AppState,
    caller: &Caller,
    pool: &PgPool,
    project: Option<Uuid>,
    period: &Period,
    paging: Paging,
) -> Result<Value, ApiError> {
    use korestra_domain::authz::Action;
    // Their own chats in the projects they hold a role in; a project's agent
    // runs and memory rewrites only where they administer it.
    let projects = visible_projects(state, caller, pool, project, Action::ReadContent).await?;
    let managed: Vec<Uuid> =
        visible_projects(state, caller, pool, project, Action::ManageProjectSettings)
            .await?
            .into_keys()
            .collect();
    report_for(
        pool,
        *caller.context.tenant_id.as_uuid(),
        *caller.context.principal_id.as_uuid(),
        &projects,
        &managed,
        project,
        period,
        paging,
    )
    .await
    .map_err(period_failed)
}

/// The caller's replies with a model call in the period, one row per chat —
/// replies they asked, in their own chats or in others' chats they may ask
/// in (binds:
/// tenant, projects, principal, since, until).
macro_rules! chats_grouped {
    () => {
        "SELECT s.id, s.project_id, s.title, MAX(m.updated_at) AS last_at,
        COUNT(*) FILTER (WHERE m.role = 'assistant' AND m.model_calls > 0)::int AS replies,
        COALESCE(SUM(m.model_calls), 0)::int AS model_calls,
        COALESCE(SUM(m.input_tokens), 0)::int8 AS input_tokens,
        COALESCE(SUM(m.cache_read_tokens), 0)::int8 AS cache_read_tokens,
        COALESCE(SUM(m.cache_write_tokens), 0)::int8 AS cache_write_tokens,
        COALESCE(SUM(m.output_tokens), 0)::int8 AS output_tokens,
        SUM(m.cost_usd)::float8 AS cost_usd,
        COUNT(*) FILTER (WHERE m.model_calls > 0 AND m.cost_usd IS NULL)::int AS unpriced,
        COALESCE(array_agg(DISTINCT m.model) FILTER (WHERE m.model IS NOT NULL), '{}') AS models,
        COALESCE(array_agg(DISTINCT m.price_source) FILTER (WHERE m.model_calls > 0), '{}') AS sources
   FROM chat_sessions s
   JOIN chat_messages m
     ON m.tenant_id = s.tenant_id AND m.project_id = s.project_id AND m.session_id = s.id
  WHERE s.tenant_id = $1 AND s.project_id = ANY($2)
    AND COALESCE(m.asked_by, s.principal_id) = $3
    AND m.role = 'assistant'
    AND ($4::timestamptz IS NULL OR m.created_at >= $4)
    AND ($5::timestamptz IS NULL OR m.created_at < $5)
  GROUP BY s.id, s.project_id, s.title
 HAVING SUM(m.model_calls) > 0"
    };
}

/// One kind's totals over the whole period, whatever page is shown. `sql`
/// binds tenant, projects, then the principal when given, then since and
/// until.
async fn totals_of(
    pool: &PgPool,
    sql: &'static str,
    tenant: Uuid,
    ids: &[Uuid],
    principal: Option<Uuid>,
    (since, until): Bounds,
) -> Result<Totals, sqlx::Error> {
    let mut q = sqlx::query(sql).bind(tenant).bind(ids);
    if let Some(p) = principal {
        q = q.bind(p);
    }
    let r = q.bind(since).bind(until).fetch_one(pool).await?;
    Ok(Totals {
        count: r.get::<i64, _>("count") as usize,
        model_calls: r.get("model_calls"),
        input_tokens: r.get("input_tokens"),
        cache_read_tokens: r.get("cache_read_tokens"),
        cache_write_tokens: r.get("cache_write_tokens"),
        output_tokens: r.get("output_tokens"),
        cost_usd: r.get("cost_usd"),
        unpriced: r.get::<i64, _>("unpriced") as usize,
    })
}

type Bounds = (
    Option<chrono::DateTime<chrono::Utc>>,
    Option<chrono::DateTime<chrono::Utc>>,
);

/// The usage of `projects` (already authorized) over `period`; chats are
/// `principal`'s own. Each list is one page of `paging`; the totals count
/// the whole period.
pub async fn report(
    pool: &PgPool,
    tenant: Uuid,
    principal: Uuid,
    projects: &BTreeMap<Uuid, String>,
    project: Option<Uuid>,
    period: &Period,
    paging: Paging,
) -> Result<Value, PeriodError> {
    let all: Vec<Uuid> = projects.keys().copied().collect();
    report_for(
        pool, tenant, principal, projects, &all, project, period, paging,
    )
    .await
}

/// Each day of the zone with any usage: the runs, the caller's chat
/// replies and the memory rewrites that day, their tokens and cost (binds:
/// tenant, managed, projects, principal, since, until, zone).
macro_rules! days_grouped {
    () => {
        "SELECT day,
                COUNT(*) FILTER (WHERE kind = 'run')::int8 AS runs,
                COUNT(*) FILTER (WHERE kind = 'chat')::int8 AS replies,
                COUNT(*) FILTER (WHERE kind = 'rewrite')::int8 AS rewrites,
                COUNT(*) FILTER (WHERE kind = 'embedding')::int8 AS embeddings,
                COALESCE(SUM(model_calls), 0)::int8 AS model_calls,
                COALESCE(SUM(input_tokens), 0)::int8 AS input_tokens,
                COALESCE(SUM(cache_read_tokens), 0)::int8 AS cache_read_tokens,
                COALESCE(SUM(cache_write_tokens), 0)::int8 AS cache_write_tokens,
                COALESCE(SUM(output_tokens), 0)::int8 AS output_tokens,
                COALESCE(SUM(cost_usd), 0)::float8 AS cost_usd,
                COALESCE(SUM(cost_usd) FILTER (WHERE kind = 'run'), 0)::float8 AS runs_cost,
                COALESCE(SUM(cost_usd) FILTER (WHERE kind = 'chat'), 0)::float8 AS chats_cost,
                COALESCE(SUM(cost_usd) FILTER (WHERE kind = 'rewrite'), 0)::float8 AS rewrites_cost,
                COALESCE(SUM(cost_usd) FILTER (WHERE kind = 'embedding'), 0)::float8 AS embeddings_cost,
                COUNT(*) FILTER (WHERE unpriced)::int8 AS unpriced
           FROM (SELECT (started_at AT TIME ZONE $7)::date AS day, 'run' AS kind, model_calls,
                        input_tokens, cache_read_tokens, cache_write_tokens, output_tokens,
                        cost_usd, cost_usd IS NULL AND input_tokens + output_tokens > 0 AS unpriced
                   FROM agent_runs
                  WHERE tenant_id = $1 AND project_id = ANY($2)
                    AND ($5::timestamptz IS NULL OR started_at >= $5)
                    AND ($6::timestamptz IS NULL OR started_at < $6)
                 UNION ALL
                 SELECT (m.created_at AT TIME ZONE $7)::date, 'chat', m.model_calls,
                        m.input_tokens, m.cache_read_tokens, m.cache_write_tokens, m.output_tokens,
                        m.cost_usd, m.cost_usd IS NULL
                   FROM chat_sessions s
                   JOIN chat_messages m
                     ON m.tenant_id = s.tenant_id AND m.project_id = s.project_id
                    AND m.session_id = s.id
                  WHERE s.tenant_id = $1 AND s.project_id = ANY($3)
                    AND COALESCE(m.asked_by, s.principal_id) = $4
                    AND m.role = 'assistant' AND m.model_calls > 0
                    AND ($5::timestamptz IS NULL OR m.created_at >= $5)
                    AND ($6::timestamptz IS NULL OR m.created_at < $6)
                 UNION ALL
                 SELECT (created_at AT TIME ZONE $7)::date, 'rewrite', model_calls,
                        input_tokens, cache_read_tokens, cache_write_tokens, output_tokens,
                        cost_usd, cost_usd IS NULL AND input_tokens + output_tokens > 0
                   FROM review_submissions
                  WHERE tenant_id = $1 AND project_id = ANY($2) AND model_calls > 0
                    AND ($5::timestamptz IS NULL OR created_at >= $5)
                    AND ($6::timestamptz IS NULL OR created_at < $6)
                 UNION ALL
                 SELECT (created_at AT TIME ZONE $7)::date, 'embedding', model_calls,
                        input_tokens, 0::int8, 0::int8, 0::int8,
                        cost_usd, cost_usd IS NULL AND input_tokens > 0
                   FROM rag_embedding_usage
                  WHERE tenant_id = $1
                    AND (project_id = ANY($2)
                         OR (project_id = ANY($3) AND operation = 'retrieve' AND principal_id = $4))
                    AND ($5::timestamptz IS NULL OR created_at >= $5)
                    AND ($6::timestamptz IS NULL OR created_at < $6)) u
          GROUP BY day"
    };
}

/// The report: the caller's chats in `projects`; agent runs and memory
/// rewrites in `managed` only.
#[allow(clippy::too_many_arguments)]
async fn report_for(
    pool: &PgPool,
    tenant: Uuid,
    principal: Uuid,
    projects: &BTreeMap<Uuid, String>,
    managed: &[Uuid],
    project: Option<Uuid>,
    period: &Period,
    paging: Paging,
) -> Result<Value, PeriodError> {
    let ids: Vec<Uuid> = projects.keys().copied().collect();
    let ((since, until), zone) = bounds(pool, period).await?;
    let name = |id: Uuid| projects.get(&id).cloned().unwrap_or_default();

    let runs = sqlx::query(concat!(
        "SELECT id, project_id, trigger, status, model, started_at, finished_at, ",
        usage_columns!(),
        " FROM agent_runs
          WHERE tenant_id = $1 AND project_id = ANY($2) AND ($3::timestamptz IS NULL OR started_at >= $3)
            AND ($4::timestamptz IS NULL OR started_at < $4)
          ORDER BY started_at DESC, id LIMIT $5 OFFSET $6"
    ))
    .bind(tenant)
    .bind(managed)
    .bind(since)
    .bind(until)
    .bind(paging.page_size)
    .bind(paging.offset(paging.runs_page))
    .fetch_all(pool)
    .await?;
    let run_totals = totals_of(
        pool,
        "SELECT COUNT(*)::int8 AS count,
                COALESCE(SUM(model_calls), 0)::int8 AS model_calls,
                COALESCE(SUM(input_tokens), 0)::int8 AS input_tokens,
                COALESCE(SUM(cache_read_tokens), 0)::int8 AS cache_read_tokens,
                COALESCE(SUM(cache_write_tokens), 0)::int8 AS cache_write_tokens,
                COALESCE(SUM(output_tokens), 0)::int8 AS output_tokens,
                COALESCE(SUM(cost_usd), 0)::float8 AS cost_usd,
                COUNT(*) FILTER (WHERE cost_usd IS NULL AND input_tokens + output_tokens > 0)::int8
                  AS unpriced
           FROM agent_runs
          WHERE tenant_id = $1 AND project_id = ANY($2) AND ($3::timestamptz IS NULL OR started_at >= $3)
            AND ($4::timestamptz IS NULL OR started_at < $4)",
        tenant,
        managed,
        None,
        (since, until),
    )
    .await?;
    let runs: Vec<Value> = runs
        .iter()
        .map(|r| {
            let mut m = usage_json(r);
            let project: Uuid = r.get("project_id");
            m.insert("id".into(), json!(r.get::<Uuid, _>("id")));
            m.insert("project_id".into(), json!(project));
            m.insert("project".into(), json!(name(project)));
            m.insert("trigger".into(), json!(r.get::<String, _>("trigger")));
            m.insert("status".into(), json!(r.get::<String, _>("status")));
            let model: Option<String> = r.get("model");
            // A name for people beside the id.
            m.insert(
                "model_label".into(),
                json!(model.as_deref().map(crate::llm::display_name)),
            );
            m.insert("model".into(), json!(model));
            m.insert(
                "started_at".into(),
                json!(r.get::<chrono::DateTime<chrono::Utc>, _>("started_at")),
            );
            m.insert(
                "finished_at".into(),
                json!(r.get::<Option<chrono::DateTime<chrono::Utc>>, _>("finished_at")),
            );
            Value::Object(m)
        })
        .collect();

    // Chats are per person: the caller's own only.
    let chats = sqlx::query(concat!(
        chats_grouped!(),
        " ORDER BY MAX(m.updated_at) DESC, s.id LIMIT $6 OFFSET $7"
    ))
    .bind(tenant)
    .bind(&ids)
    .bind(principal)
    .bind(since)
    .bind(until)
    .bind(paging.page_size)
    .bind(paging.offset(paging.chats_page))
    .fetch_all(pool)
    .await?;
    let chat_totals = totals_of(
        pool,
        concat!(
            "SELECT COUNT(*)::int8 AS count,
                    COALESCE(SUM(model_calls), 0)::int8 AS model_calls,
                    COALESCE(SUM(input_tokens), 0)::int8 AS input_tokens,
                    COALESCE(SUM(cache_read_tokens), 0)::int8 AS cache_read_tokens,
                    COALESCE(SUM(cache_write_tokens), 0)::int8 AS cache_write_tokens,
                    COALESCE(SUM(output_tokens), 0)::int8 AS output_tokens,
                    COALESCE(SUM(cost_usd), 0)::float8 AS cost_usd,
                    COALESCE(SUM(unpriced), 0)::int8 AS unpriced
               FROM (",
            chats_grouped!(),
            ") g"
        ),
        tenant,
        &ids,
        Some(principal),
        (since, until),
    )
    .await?;
    let chats: Vec<Value> = chats
        .iter()
        .map(|r| {
            let mut m = serde_json::Map::new();
            m.insert("model_calls".into(), json!(r.get::<i32, _>("model_calls")));
            for c in [
                "input_tokens",
                "cache_read_tokens",
                "cache_write_tokens",
                "output_tokens",
            ] {
                m.insert(c.into(), json!(r.get::<i64, _>(c)));
            }
            // Replies of unknown price add nothing; they are counted apart.
            let unpriced = r.get::<i32, _>("unpriced");
            let cost = r.get::<Option<f64>, _>("cost_usd");
            m.insert("cost_usd".into(), json!(cost));
            let project: Uuid = r.get("project_id");
            m.insert("unpriced_replies".into(), json!(unpriced));
            m.insert("id".into(), json!(r.get::<Uuid, _>("id")));
            m.insert("project_id".into(), json!(project));
            m.insert("project".into(), json!(name(project)));
            m.insert("title".into(), json!(r.get::<String, _>("title")));
            m.insert("replies".into(), json!(r.get::<i32, _>("replies")));
            let models: Vec<String> = r.get("models");
            m.insert(
                "model_labels".into(),
                json!(models
                    .iter()
                    .map(|id| crate::llm::display_name(id))
                    .collect::<Vec<_>>()),
            );
            m.insert("models".into(), json!(models));
            m.insert(
                "price_sources".into(),
                json!(r.get::<Vec<String>, _>("sources")),
            );
            m.insert(
                "last_at".into(),
                json!(r.get::<Option<chrono::DateTime<chrono::Utc>>, _>("last_at")),
            );
            Value::Object(m)
        })
        .collect();

    let rewrites = sqlx::query(concat!(
        "SELECT id, project_id, model, jsonb_array_length(items) AS items, memory_status,
                created_at, ",
        usage_columns!(),
        " FROM review_submissions
          WHERE tenant_id = $1 AND project_id = ANY($2) AND model_calls > 0
            AND ($3::timestamptz IS NULL OR created_at >= $3)
            AND ($4::timestamptz IS NULL OR created_at < $4)
          ORDER BY created_at DESC, id LIMIT $5 OFFSET $6"
    ))
    .bind(tenant)
    .bind(managed)
    .bind(since)
    .bind(until)
    .bind(paging.page_size)
    .bind(paging.offset(paging.rewrites_page))
    .fetch_all(pool)
    .await?;
    let rewrite_totals = totals_of(
        pool,
        "SELECT COUNT(*)::int8 AS count,
                COALESCE(SUM(model_calls), 0)::int8 AS model_calls,
                COALESCE(SUM(input_tokens), 0)::int8 AS input_tokens,
                COALESCE(SUM(cache_read_tokens), 0)::int8 AS cache_read_tokens,
                COALESCE(SUM(cache_write_tokens), 0)::int8 AS cache_write_tokens,
                COALESCE(SUM(output_tokens), 0)::int8 AS output_tokens,
                COALESCE(SUM(cost_usd), 0)::float8 AS cost_usd,
                COUNT(*) FILTER (WHERE cost_usd IS NULL AND input_tokens + output_tokens > 0)::int8
                  AS unpriced
           FROM review_submissions
          WHERE tenant_id = $1 AND project_id = ANY($2) AND model_calls > 0
            AND ($3::timestamptz IS NULL OR created_at >= $3)
            AND ($4::timestamptz IS NULL OR created_at < $4)",
        tenant,
        managed,
        None,
        (since, until),
    )
    .await?;
    let rewrites: Vec<Value> = rewrites
        .iter()
        .map(|r| {
            let mut m = usage_json(r);
            let project: Uuid = r.get("project_id");
            m.insert("id".into(), json!(r.get::<Uuid, _>("id")));
            m.insert("project_id".into(), json!(project));
            m.insert("project".into(), json!(name(project)));
            let model: Option<String> = r.get("model");
            // A name for people beside the id.
            m.insert(
                "model_label".into(),
                json!(model.as_deref().map(crate::llm::display_name)),
            );
            m.insert("model".into(), json!(model));
            m.insert("decisions".into(), json!(r.get::<i32, _>("items")));
            m.insert(
                "memory_status".into(),
                json!(r.get::<String, _>("memory_status")),
            );
            m.insert(
                "created_at".into(),
                json!(r.get::<chrono::DateTime<chrono::Utc>, _>("created_at")),
            );
            Value::Object(m)
        })
        .collect();

    // RAG embedding usage (storing vectors and retrieving query embeddings):
    // project admins see all store & retrieve usage for managed projects;
    // members see their own retrieval queries.
    let embedding_rows = sqlx::query(
        "SELECT id, project_id, operation, source, model, provider, model_calls, input_tokens,
                cost_usd::float8 AS cost_usd, price_source, created_at
           FROM rag_embedding_usage
          WHERE tenant_id = $1
            AND (project_id = ANY($2)
                 OR (project_id = ANY($3) AND operation = 'retrieve' AND principal_id = $4))
            AND ($5::timestamptz IS NULL OR created_at >= $5)
            AND ($6::timestamptz IS NULL OR created_at < $6)
          ORDER BY created_at DESC, id LIMIT $7 OFFSET $8",
    )
    .bind(tenant)
    .bind(managed)
    .bind(&ids)
    .bind(principal)
    .bind(since)
    .bind(until)
    .bind(paging.page_size)
    .bind(paging.offset(paging.embeddings_page))
    .fetch_all(pool)
    .await?;

    let emb_tot_row = sqlx::query(
        "SELECT COUNT(*)::int8 AS count,
                COALESCE(SUM(model_calls), 0)::int8 AS model_calls,
                COALESCE(SUM(input_tokens), 0)::int8 AS input_tokens,
                COALESCE(SUM(cost_usd), 0)::float8 AS cost_usd,
                COUNT(*) FILTER (WHERE cost_usd IS NULL AND input_tokens > 0)::int8 AS unpriced,
                COALESCE(SUM(model_calls) FILTER (WHERE operation = 'store'), 0)::int8 AS store_calls,
                COALESCE(SUM(input_tokens) FILTER (WHERE operation = 'store'), 0)::int8 AS store_tokens,
                COALESCE(SUM(cost_usd) FILTER (WHERE operation = 'store'), 0)::float8 AS store_cost_usd,
                COALESCE(SUM(model_calls) FILTER (WHERE operation = 'retrieve'), 0)::int8 AS retrieve_calls,
                COALESCE(SUM(input_tokens) FILTER (WHERE operation = 'retrieve'), 0)::int8 AS retrieve_tokens,
                COALESCE(SUM(cost_usd) FILTER (WHERE operation = 'retrieve'), 0)::float8 AS retrieve_cost_usd
           FROM rag_embedding_usage
          WHERE tenant_id = $1
            AND (project_id = ANY($2)
                 OR (project_id = ANY($3) AND operation = 'retrieve' AND principal_id = $4))
            AND ($5::timestamptz IS NULL OR created_at >= $5)
            AND ($6::timestamptz IS NULL OR created_at < $6)",
    )
    .bind(tenant)
    .bind(managed)
    .bind(&ids)
    .bind(principal)
    .bind(since)
    .bind(until)
    .fetch_one(pool)
    .await?;

    let embedding_totals = Totals {
        count: emb_tot_row.get::<i64, _>("count") as usize,
        model_calls: emb_tot_row.get("model_calls"),
        input_tokens: emb_tot_row.get("input_tokens"),
        cache_read_tokens: 0,
        cache_write_tokens: 0,
        output_tokens: 0,
        cost_usd: emb_tot_row.get("cost_usd"),
        unpriced: emb_tot_row.get::<i64, _>("unpriced") as usize,
    };
    let rag_embeddings: Vec<Value> = embedding_rows
        .iter()
        .map(|r| {
            let project: Uuid = r.get("project_id");
            let model: String = r.get("model");
            json!({
                "id": r.get::<Uuid, _>("id"),
                "project_id": project,
                "project": name(project),
                "operation": r.get::<String, _>("operation"),
                "source": r.get::<String, _>("source"),
                "model": model,
                "model_label": crate::llm::display_name(&model),
                "provider": r.get::<String, _>("provider"),
                "model_calls": r.get::<i32, _>("model_calls"),
                "input_tokens": r.get::<i64, _>("input_tokens"),
                "cache_read_tokens": 0,
                "cache_write_tokens": 0,
                "output_tokens": 0,
                "cost_usd": r.get::<Option<f64>, _>("cost_usd"),
                "price_source": r.get::<String, _>("price_source"),
                "created_at": r.get::<chrono::DateTime<chrono::Utc>, _>("created_at"),
            })
        })
        .collect();

    let day_rows = sqlx::query(concat!(
        "SELECT * FROM (",
        days_grouped!(),
        ") d ORDER BY day DESC LIMIT $8 OFFSET $9"
    ))
    .bind(tenant)
    .bind(managed)
    .bind(&ids)
    .bind(principal)
    .bind(since)
    .bind(until)
    .bind(&zone)
    .bind(paging.page_size)
    .bind(paging.offset(paging.days_page))
    .fetch_all(pool)
    .await?;
    let day_count: i64 =
        sqlx::query_scalar(concat!("SELECT COUNT(*) FROM (", days_grouped!(), ") d"))
            .bind(tenant)
            .bind(managed)
            .bind(&ids)
            .bind(principal)
            .bind(since)
            .bind(until)
            .bind(&zone)
            .fetch_one(pool)
            .await?;
    let by_day: Vec<Value> = day_rows
        .iter()
        .map(|r| {
            json!({
                "day": r.get::<chrono::NaiveDate, _>("day"),
                "agent_runs": r.get::<i64, _>("runs"),
                "chat_replies": r.get::<i64, _>("replies"),
                "memory_rewrites": r.get::<i64, _>("rewrites"),
                "rag_embeddings": r.get::<i64, _>("embeddings"),
                "model_calls": r.get::<i64, _>("model_calls"),
                "input_tokens": r.get::<i64, _>("input_tokens"),
                "cache_read_tokens": r.get::<i64, _>("cache_read_tokens"),
                "cache_write_tokens": r.get::<i64, _>("cache_write_tokens"),
                "output_tokens": r.get::<i64, _>("output_tokens"),
                "cost_usd": r.get::<f64, _>("cost_usd"),
                "agent_runs_cost_usd": r.get::<f64, _>("runs_cost"),
                "chats_cost_usd": r.get::<f64, _>("chats_cost"),
                "memory_rewrites_cost_usd": r.get::<f64, _>("rewrites_cost"),
                "rag_embeddings_cost_usd": r.get::<f64, _>("embeddings_cost"),
                "unpriced": r.get::<i64, _>("unpriced"),
            })
        })
        .collect();

    let mut totals = Totals::default();
    totals.merge(&run_totals);
    totals.merge(&chat_totals);
    totals.merge(&rewrite_totals);
    totals.merge(&embedding_totals);
    Ok(json!({
        "project": project,
        "days": period.days,
        "since": since,
        // What was counted: `[from, to)` (open when null), days of `time_zone`.
        "range": {"from": since, "to": until, "time_zone": zone},
        "by_day": by_day,
        "projects": projects.iter().map(|(id, n)| json!({"id": id, "name": n})).collect::<Vec<_>>(),
        // Whether the caller administers any of them: only then are agent
        // runs and memory rewrites theirs to see.
        "project_costs": !managed.is_empty(),
        "agent_runs": runs,
        "chats": chats,
        "memory_rewrites": rewrites,
        "rag_embeddings": rag_embeddings,
        "pages": {
            "agent_runs": {"page": paging.runs_page, "page_size": paging.page_size, "total": run_totals.count},
            "chats": {"page": paging.chats_page, "page_size": paging.page_size, "total": chat_totals.count},
            "memory_rewrites": {"page": paging.rewrites_page, "page_size": paging.page_size, "total": rewrite_totals.count},
            "rag_embeddings": {"page": paging.embeddings_page, "page_size": paging.page_size, "total": embedding_totals.count},
            "by_day": {"page": paging.days_page, "page_size": paging.page_size, "total": day_count},
        },
        "by_kind": {
            "agent_runs": run_totals,
            "chats": chat_totals,
            "memory_rewrites": rewrite_totals,
            "rag_embeddings": {
                "count": embedding_totals.count,
                "model_calls": embedding_totals.model_calls,
                "input_tokens": embedding_totals.input_tokens,
                "cache_read_tokens": 0,
                "cache_write_tokens": 0,
                "output_tokens": 0,
                "cost_usd": embedding_totals.cost_usd,
                "unpriced": embedding_totals.unpriced,
                "store_calls": emb_tot_row.get::<i64, _>("store_calls"),
                "store_tokens": emb_tot_row.get::<i64, _>("store_tokens"),
                "store_cost_usd": emb_tot_row.get::<f64, _>("store_cost_usd"),
                "retrieve_calls": emb_tot_row.get::<i64, _>("retrieve_calls"),
                "retrieve_tokens": emb_tot_row.get::<i64, _>("retrieve_tokens"),
                "retrieve_cost_usd": emb_tot_row.get::<f64, _>("retrieve_cost_usd"),
            },
        },
        "totals": totals,
        "note": COST_NOTE,
    }))
}
