// SPDX-License-Identifier: Apache-2.0
//! Hybrid RAG layer: optional semantic embeddings fused with PostgreSQL
//! full-text search via weighted Reciprocal Rank Fusion (RRF), plus
//! background Raw ↔ RAG conversion jobs that lock scheduled agent runs while
//! converting.
//!
//! Invariants:
//! - Canonical truth stays in SQL (`claims`, `claim_history`, `reference_entries`).
//!   Embeddings are a rebuildable projection.
//! - Authorization precedes vector scoring on every query: tenant RLS, project
//!   ownership, `korestra_source_scope` / `korestra_claim_in_scope`, tombstones,
//!   `project_lifecycle`, `superseded`, `item_relevance`, and private Slack DM
//!   rules are enforced inside SQL before any similarity score is computed.
//! - Query embedding cache is strictly keyed by `(tenant_id, project_id, ...)`.
//! - While a Raw → RAG or RAG → Raw conversion is running, scheduled agent runs
//!   (and manual project agent runs / memory rebuilds) for that project are
//!   locked until conversion finishes or fails.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::Json;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use sqlx::{PgPool, Row};
use uuid::Uuid;

use korestra_domain::authz::Action;
use korestra_domain::{ProjectId, RequestContext, ReviewMode, TenantId};
use korestra_model::embeddings::{
    embed_texts, list_embedding_models, EmbedPurpose, EmbeddingEndpoint,
};
use korestra_storage::answer::{AnswerError, AnswerQuery, AnswerSentence, AnswerService};
use korestra_storage::policy::SourceScope;
use korestra_storage::retrieval::{ClaimHit, RetrievalError, RetrievalResult, RetrievalService};
use korestra_storage::vector::{dot_normalized_bytes, encode_vec_le, fuse_rrf_keys};

use crate::caller::{ApiError, Caller, CallerPrincipal};
use crate::llm::{Endpoint, LlmSettings, Role};
use crate::reference_index;
use crate::AppState;

/// Texts sent in a single embedding API batch during background conversion.
const EMBED_BATCH_SIZE: usize = 48;
/// Rows deleted per batch when converting RAG → Raw.
const PURGE_BATCH_SIZE: i64 = 500;
/// Minimum cosine similarity for a semantic hit to participate in RRF fusion.
const MIN_VECTOR_SIMILARITY: f32 = 0.20;
/// RRF weights: balanced hybrid with slight semantic edge to surface
/// paraphrased matches alongside exact lexical identifiers.
const RRF_LEXICAL_WEIGHT: f64 = 1.0;
const RRF_VECTOR_WEIGHT: f64 = 1.15;
/// Timeout for embedding calls.
const EMBED_TIMEOUT: Duration = Duration::from_secs(90);
/// Timeout for listing embedding models.
const LIST_TIMEOUT: Duration = Duration::from_secs(20);

/// Active RAG index metadata for a project whose conversion has completed.
#[derive(Debug, Clone)]
pub struct ActiveRagIndex {
    pub model_id: String,
    pub provider: String,
    pub dim: usize,
}

/// Resolved embedding endpoint (either reused from existing LLM settings or
/// from dedicated RAG embedding credentials).
#[derive(Clone)]
pub struct ResolvedEmbeddingEndpoint {
    pub endpoint: EmbeddingEndpoint,
    /// `"existing"` | `"openai"` | `"bedrock"` | `"local"`
    pub credential_source: &'static str,
    /// `"openai"` | `"bedrock"` | `"local"`
    pub provider_label: &'static str,
}

/// Full resolved embedding configuration (endpoint + selected model + optional dims).
#[derive(Clone)]
pub struct EmbeddingConfig {
    pub resolved: ResolvedEmbeddingEndpoint,
    pub model: String,
    pub dimensions: Option<u32>,
}

fn setting(name: &str) -> Option<String> {
    crate::settings::var(name)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn sha256_hex(text: &str) -> String {
    let mut h = Sha256::new();
    h.update(text.as_bytes());
    hex::encode(h.finalize())
}

/// Resolve the embedding endpoint in the current settings scope.
///
/// When `RAG_EMBEDDING_CREDENTIAL_SOURCE` is unset or `"existing"`, reuses the
/// project's active LLM endpoint (OpenAI-compatible, Amazon Bedrock, or local).
/// Otherwise uses the dedicated RAG embedding credentials.
pub fn resolve_embedding_endpoint() -> Result<Option<ResolvedEmbeddingEndpoint>, String> {
    let source = setting("RAG_EMBEDDING_CREDENTIAL_SOURCE")
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_else(|| "existing".to_string());

    match source.as_str() {
        "existing" => {
            let Some(ep) = LlmSettings::endpoint_from_env(Role::Extraction)? else {
                return Ok(None);
            };
            match ep {
                Endpoint::OpenAi { base_url, api_key } => {
                    let is_local = setting("KORESTRA_LOCAL_MODEL_URL").is_some();
                    Ok(Some(ResolvedEmbeddingEndpoint {
                        endpoint: EmbeddingEndpoint::OpenAi { base_url, api_key },
                        credential_source: "existing",
                        provider_label: if is_local { "local" } else { "openai" },
                    }))
                }
                Endpoint::Bedrock {
                    region,
                    api_key,
                    runtime_endpoint,
                    control_endpoint,
                    ..
                } => Ok(Some(ResolvedEmbeddingEndpoint {
                    endpoint: EmbeddingEndpoint::Bedrock {
                        region,
                        api_key,
                        runtime_endpoint,
                        control_endpoint,
                    },
                    credential_source: "existing",
                    provider_label: "bedrock",
                })),
                Endpoint::Other(other) => Err(format!(
                    "The project's current model provider ({}) does not offer an embedding API; \
                     choose separate OpenAI-compatible, Amazon Bedrock, or local embedding \
                     credentials.",
                    other.provider()
                )),
            }
        }
        "openai" => {
            let (Some(base_url), Some(api_key)) = (
                setting("RAG_EMBEDDING_BASE_URL"),
                setting("RAG_EMBEDDING_API_KEY"),
            ) else {
                return Ok(None);
            };
            Ok(Some(ResolvedEmbeddingEndpoint {
                endpoint: EmbeddingEndpoint::OpenAi { base_url, api_key },
                credential_source: "openai",
                provider_label: "openai",
            }))
        }
        "local" => {
            let Some(base_url) = setting("RAG_EMBEDDING_BASE_URL") else {
                return Ok(None);
            };
            let api_key = setting("RAG_EMBEDDING_API_KEY").unwrap_or_else(|| "local".into());
            Ok(Some(ResolvedEmbeddingEndpoint {
                endpoint: EmbeddingEndpoint::OpenAi { base_url, api_key },
                credential_source: "local",
                provider_label: "local",
            }))
        }
        "bedrock" => {
            let Some(api_key) = setting("RAG_EMBEDDING_BEDROCK_API_KEY") else {
                return Ok(None);
            };
            let region = setting("RAG_EMBEDDING_AWS_REGION").unwrap_or_else(|| "us-east-1".into());
            Ok(Some(ResolvedEmbeddingEndpoint {
                endpoint: EmbeddingEndpoint::Bedrock {
                    region,
                    api_key,
                    runtime_endpoint: setting("RAG_EMBEDDING_BEDROCK_ENDPOINT"),
                    control_endpoint: setting("RAG_EMBEDDING_BEDROCK_CONTROL_ENDPOINT"),
                },
                credential_source: "bedrock",
                provider_label: "bedrock",
            }))
        }
        other => Err(format!(
            "RAG_EMBEDDING_CREDENTIAL_SOURCE={other:?} is not valid; use existing, openai, bedrock, or local"
        )),
    }
}

/// Resolve both endpoint and selected embedding model in the current scope.
pub fn resolve_embedding_config() -> Result<Option<EmbeddingConfig>, String> {
    let Some(resolved) = resolve_embedding_endpoint()? else {
        return Ok(None);
    };
    let Some(model) = setting("RAG_EMBEDDING_MODEL") else {
        return Ok(None);
    };
    let dimensions = match setting("RAG_EMBEDDING_DIMENSIONS") {
        None => None,
        Some(raw) => {
            let n = raw.parse::<u32>().map_err(|_| {
                format!(
                    "RAG_EMBEDDING_DIMENSIONS must be a number between 64 and 4096, got {raw:?}"
                )
            })?;
            if !(64..=4096).contains(&n) {
                return Err(format!(
                    "RAG_EMBEDDING_DIMENSIONS must be between 64 and 4096, got {n}"
                ));
            }
            Some(n)
        }
    };
    Ok(Some(EmbeddingConfig {
        resolved,
        model,
        dimensions,
    }))
}

// ---------------------------------------------------------------------------
// Bounded tenant-scoped query embedding cache
// ---------------------------------------------------------------------------

#[derive(Hash, PartialEq, Eq, Clone)]
struct QueryCacheKey {
    tenant: Uuid,
    project: Uuid,
    model: String,
    dimensions: Option<u32>,
    query_hash: String,
}

struct QueryCache {
    order: VecDeque<QueryCacheKey>,
    entries: HashMap<QueryCacheKey, Vec<f32>>,
}

impl QueryCache {
    const MAX_ENTRIES: usize = 256;

    fn new() -> Self {
        Self {
            order: VecDeque::new(),
            entries: HashMap::new(),
        }
    }

    fn get(&self, key: &QueryCacheKey) -> Option<Vec<f32>> {
        self.entries.get(key).cloned()
    }

    fn insert(&mut self, key: QueryCacheKey, vec: Vec<f32>) {
        if let std::collections::hash_map::Entry::Occupied(mut e) = self.entries.entry(key.clone())
        {
            e.insert(vec);
            return;
        }
        while self.entries.len() >= Self::MAX_ENTRIES {
            if let Some(oldest) = self.order.pop_front() {
                self.entries.remove(&oldest);
            } else {
                break;
            }
        }
        self.order.push_back(key.clone());
        self.entries.insert(key, vec);
    }

    fn invalidate_project(&mut self, tenant: Uuid, project: Uuid) {
        self.entries
            .retain(|k, _| !(k.tenant == tenant && k.project == project));
        self.order
            .retain(|k| !(k.tenant == tenant && k.project == project));
    }
}

fn query_cache() -> &'static Mutex<QueryCache> {
    static CACHE: OnceLock<Mutex<QueryCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(QueryCache::new()))
}

/// Cached per-million-token input prices reported by OpenAI-compatible
/// gateways (`POST /rag/models`) keyed by embedding model id.
fn provider_embed_prices() -> &'static Mutex<HashMap<String, f64>> {
    static PRICES: OnceLock<Mutex<HashMap<String, f64>>> = OnceLock::new();
    PRICES.get_or_init(|| Mutex::new(HashMap::new()))
}

fn embedding_price_hint(config: &EmbeddingConfig) -> crate::price_book::PriceHint {
    match config.resolved.endpoint {
        EmbeddingEndpoint::Bedrock { .. } => crate::price_book::PriceHint::Bedrock,
        EmbeddingEndpoint::OpenAi { .. } => crate::price_book::PriceHint::OpenAiCompatible,
    }
}

/// Resolve input price (US dollars per million tokens) and price source for
/// an embedding model: owner setting (`RAG_EMBEDDING_PRICE_INPUT_PER_MTOK`),
/// else provider catalog, else LiteLLM's price list, else `unknown`.
pub async fn resolve_embedding_input_price(
    config: &EmbeddingConfig,
) -> (Option<f64>, &'static str) {
    if let Some(raw) = setting("RAG_EMBEDDING_PRICE_INPUT_PER_MTOK") {
        if let Ok(n) = raw.parse::<f64>() {
            if n.is_finite() && n >= 0.0 {
                return (Some(n), "settings");
            }
        }
    }
    if let Ok(map) = provider_embed_prices().lock() {
        if let Some(&price) = map.get(&config.model) {
            return (Some(price), "provider");
        }
    }
    crate::price_book::ensure_loaded().await;
    if let Some(hit) =
        crate::price_book::lookup_embedding(&config.model, embedding_price_hint(config))
    {
        if let Some(price) = hit.prices.input {
            return (Some(price), "litellm");
        }
    }
    (None, "unknown")
}

async fn record_usage(
    pool: &PgPool,
    scope: crate::ProjectScope,
    (operation, source): (&str, &str),
    principal: Option<Uuid>,
    config: &EmbeddingConfig,
    (model_calls, input_tokens): (u64, u64),
) {
    let crate::ProjectScope { tenant, project } = scope;
    if model_calls == 0 && input_tokens == 0 {
        return;
    }
    let (price_per_mtok, price_source) = resolve_embedding_input_price(config).await;
    let cost_usd = price_per_mtok.map(|p| (input_tokens as f64 / 1_000_000.0) * p);
    let rec = crate::model_usage::EmbeddingUsageRecord {
        tenant,
        project,
        operation,
        source,
        principal,
        model: &config.model,
        provider: config.resolved.provider_label,
        model_calls,
        input_tokens,
        cost_usd,
        price_source,
    };
    if let Err(e) = crate::model_usage::record_embedding_usage(pool, &rec).await {
        tracing::warn!(error = %e, "rag: failed to record embedding usage");
    }
}

/// Embed a query string, returning `(vector, Some(input_tokens))` when an API
/// call was made and `(vector, None)` when served from the tenant-scoped cache.
async fn embed_query_cached(
    tenant: Uuid,
    project: Uuid,
    config: &EmbeddingConfig,
    query: &str,
) -> Result<(Vec<f32>, Option<u64>), String> {
    let key = QueryCacheKey {
        tenant,
        project,
        model: config.model.clone(),
        dimensions: config.dimensions,
        query_hash: sha256_hex(query.trim()),
    };
    if let Ok(cache) = query_cache().lock() {
        if let Some(hit) = cache.get(&key) {
            return Ok((hit, None));
        }
    }
    let res = embed_texts(
        &config.resolved.endpoint,
        &config.model,
        &[query.trim().to_string()],
        EmbedPurpose::Query,
        config.dimensions,
        EMBED_TIMEOUT,
    )
    .await?;
    let tokens = res.input_tokens;
    let vec = res
        .vectors
        .into_iter()
        .next()
        .ok_or_else(|| "embedding provider returned no query vector".to_string())?;
    if let Ok(mut cache) = query_cache().lock() {
        cache.insert(key, vec.clone());
    }
    Ok((vec, Some(tokens)))
}

// ---------------------------------------------------------------------------
// State queries & lock checks (used by worker, project agent, custom agents)
// ---------------------------------------------------------------------------

/// True while this project is converting Raw → RAG or RAG → Raw.
/// Scheduled agent runs, manual project agent runs, scheduled custom agents,
/// and memory rebuilds check this to stay locked during conversion.
pub async fn is_converting(pool: &PgPool, tenant: Uuid, project: Uuid) -> bool {
    sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS (
             SELECT 1 FROM project_rag_state
              WHERE tenant_id = $1 AND project_id = $2
                AND status IN ('converting_to_rag', 'converting_to_raw')
         )",
    )
    .bind(tenant)
    .bind(project)
    .fetch_one(pool)
    .await
    .unwrap_or(false)
}

/// Human-readable lock reason when a project is currently converting Raw ↔ RAG.
pub async fn conversion_lock_reason(pool: &PgPool, tenant: Uuid, project: Uuid) -> Option<String> {
    let status: Option<String> = sqlx::query_scalar(
        "SELECT status FROM project_rag_state
          WHERE tenant_id = $1 AND project_id = $2
            AND status IN ('converting_to_rag', 'converting_to_raw')",
    )
    .bind(tenant)
    .bind(project)
    .fetch_optional(pool)
    .await
    .ok()
    .flatten();
    match status.as_deref() {
        Some("converting_to_rag") => Some(
            "Converting this project from raw text to Hybrid RAG — scheduled and manual agent runs are locked until conversion finishes.".into(),
        ),
        Some("converting_to_raw") => Some(
            "Converting this project from Hybrid RAG back to raw text — scheduled and manual agent runs are locked until conversion finishes.".into(),
        ),
        _ => None,
    }
}

/// Returns the active RAG index descriptor when Hybrid RAG is enabled and idle.
pub async fn active_index(pool: &PgPool, tenant: Uuid, project: Uuid) -> Option<ActiveRagIndex> {
    let row = sqlx::query(
        "SELECT status, embedding_model, embedding_provider, embedding_dim
           FROM project_rag_state
          WHERE tenant_id = $1 AND project_id = $2 AND mode = 'rag'",
    )
    .bind(tenant)
    .bind(project)
    .fetch_optional(pool)
    .await
    .ok()
    .flatten()?;
    let status: String = row.get("status");
    let model: Option<String> = row.get("embedding_model");
    let provider: Option<String> = row.get("embedding_provider");
    let dim: Option<i32> = row.get("embedding_dim");
    if status != "idle" {
        return None;
    }
    let model_id = model.filter(|m| !m.is_empty())?;
    let dim = dim.filter(|d| *d > 0)? as usize;
    Some(ActiveRagIndex {
        model_id,
        provider: provider.unwrap_or_else(|| "openai".into()),
        dim,
    })
}

/// On server startup, mark any conversion job left in `converting_*` by a
/// previous crash/restart as `failed` so scheduled runs never remain locked.
pub async fn recover_interrupted_conversions(pool: &PgPool) -> Result<u64, sqlx::Error> {
    let msg = "Conversion was interrupted by a server restart; start it again to finish.";
    let mut tx = pool.begin().await?;
    let updated = sqlx::query(
        "UPDATE project_rag_state
            SET status = 'failed', error = $1, detail = $1,
                finished_at = NOW(), updated_at = NOW()
          WHERE status IN ('converting_to_rag', 'converting_to_raw')",
    )
    .bind(msg)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if updated > 0 {
        sqlx::query(
            "UPDATE rag_conversion_jobs
                SET status = 'failed', error = $1, detail = $1, finished_at = NOW()
              WHERE status = 'running'",
        )
        .bind(msg)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(updated)
}

// ---------------------------------------------------------------------------
// Text rendering & incremental embedding sync
// ---------------------------------------------------------------------------

fn claim_embed_text(
    subject: &str,
    predicate: &str,
    object_value: &str,
    statement: Option<&str>,
) -> String {
    match statement.map(str::trim).filter(|s| !s.is_empty()) {
        Some(st) => format!("{subject}: {st}"),
        None => format!("{subject} {predicate} {object_value}"),
    }
}

/// Embed any newly indexed `reference_entries` that do not yet have an
/// embedding for the active RAG model. Best-effort: never fails callers.
pub async fn sync_new_references(pool: &PgPool, tenant: Uuid, project: Uuid, max: usize) {
    let Some(active) = active_index(pool, tenant, project).await else {
        return;
    };
    let Ok(Some(config)) = resolve_embedding_config() else {
        return;
    };
    if config.model != active.model_id {
        return;
    }
    let rows: Vec<(Uuid, i32, String)> = match sqlx::query_as(
        r#"
        SELECT e.revision_id, e.entry_no, e.body
          FROM reference_entries e
          LEFT JOIN rag_reference_embeddings emb
                 ON emb.tenant_id = e.tenant_id AND emb.project_id = e.project_id
                AND emb.revision_id = e.revision_id AND emb.entry_no = e.entry_no
                AND emb.model_id = $3
         WHERE e.tenant_id = $1 AND e.project_id = $2
           AND NOT e.superseded
           AND emb.revision_id IS NULL
         ORDER BY e.indexed_at DESC
         LIMIT $4
        "#,
    )
    .bind(tenant)
    .bind(project)
    .bind(&active.model_id)
    .bind(max as i64)
    .fetch_all(pool)
    .await
    {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!(error = %e, "rag: could not list pending reference entries to embed");
            return;
        }
    };
    let mut calls = 0u64;
    let mut tokens = 0u64;
    for batch in rows.chunks(EMBED_BATCH_SIZE) {
        let texts: Vec<String> = batch.iter().map(|(_, _, b)| b.clone()).collect();
        let embedded = match embed_texts(
            &config.resolved.endpoint,
            &config.model,
            &texts,
            EmbedPurpose::Document,
            config.dimensions,
            EMBED_TIMEOUT,
        )
        .await
        {
            Ok(res) if res.dimension == active.dim => {
                calls += 1;
                tokens += res.input_tokens;
                res
            }
            Ok(res) => {
                tracing::warn!(
                    expected = active.dim,
                    actual = res.dimension,
                    "rag: skipping incremental reference batch due to dimension mismatch"
                );
                break;
            }
            Err(e) => {
                tracing::warn!(error = %e, "rag: incremental reference embedding failed");
                break;
            }
        };
        let Ok(mut tx) = pool.begin().await else {
            break;
        };
        for ((rev_id, entry_no, body), vec) in batch.iter().zip(embedded.vectors.iter()) {
            let hash = sha256_hex(body);
            let bytes = encode_vec_le(vec);
            let _ = sqlx::query(
                r#"
                INSERT INTO rag_reference_embeddings
                    (tenant_id, project_id, revision_id, entry_no, model_id, content_hash, dim, vector, embedded_at)
                VALUES ($1, $2, $3, $4, $5, $6, $7, $8, NOW())
                ON CONFLICT (tenant_id, project_id, revision_id, entry_no, model_id)
                DO UPDATE SET content_hash = EXCLUDED.content_hash, dim = EXCLUDED.dim,
                              vector = EXCLUDED.vector, embedded_at = NOW()
                "#,
            )
            .bind(tenant)
            .bind(project)
            .bind(*rev_id)
            .bind(*entry_no)
            .bind(&active.model_id)
            .bind(&hash)
            .bind(active.dim as i32)
            .bind(&bytes)
            .execute(&mut *tx)
            .await;
        }
        let _ = tx.commit().await;
    }
    record_usage(
        pool,
        crate::ProjectScope::new(tenant, project),
        ("store", "sync_references"),
        None,
        &config,
        (calls, tokens),
    )
    .await;
}

/// Embed any newly created or updated claims that do not yet have an up-to-date
/// embedding for the active RAG model. Best-effort: never fails callers.
pub async fn sync_new_claims(pool: &PgPool, tenant: Uuid, project: Uuid, max: usize) {
    let Some(active) = active_index(pool, tenant, project).await else {
        return;
    };
    let Ok(Some(config)) = resolve_embedding_config() else {
        return;
    };
    if config.model != active.model_id {
        return;
    }
    let rows: Vec<(Uuid, i32, String, String, String, Option<String>)> = match sqlx::query_as(
        r#"
        SELECT h.claim_id, h.claim_version, h.subject, h.predicate, h.object_value, h.statement
          FROM claim_history h
          LEFT JOIN rag_claim_embeddings emb
                 ON emb.tenant_id = h.tenant_id AND emb.project_id = h.project_id
                AND emb.claim_id = h.claim_id AND emb.model_id = $3
         WHERE h.tenant_id = $1 AND h.project_id = $2
           AND h.lifecycle IN ('current', 'historical')
           AND h.review_status IN ('approved', 'pending')
           AND h.claim_version = (
               SELECT max(x.claim_version) FROM claim_history x
                WHERE x.tenant_id = h.tenant_id AND x.project_id = h.project_id
                  AND x.claim_id = h.claim_id
           )
           AND NOT EXISTS (
               SELECT 1 FROM claim_tombstones t
                WHERE t.tenant_id = h.tenant_id AND t.project_id = h.project_id
                  AND t.claim_id = h.claim_id
           )
           AND (emb.claim_id IS NULL OR emb.claim_version <> h.claim_version)
         ORDER BY h.known_at DESC
         LIMIT $4
        "#,
    )
    .bind(tenant)
    .bind(project)
    .bind(&active.model_id)
    .bind(max as i64)
    .fetch_all(pool)
    .await
    {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!(error = %e, "rag: could not list pending claims to embed");
            return;
        }
    };
    let mut embed_calls: u64 = 0;
    let mut embed_tokens: u64 = 0;
    for batch in rows.chunks(EMBED_BATCH_SIZE) {
        let texts: Vec<String> = batch
            .iter()
            .map(|(_, _, s, p, o, st)| claim_embed_text(s, p, o, st.as_deref()))
            .collect();
        let embedded = match embed_texts(
            &config.resolved.endpoint,
            &config.model,
            &texts,
            EmbedPurpose::Document,
            config.dimensions,
            EMBED_TIMEOUT,
        )
        .await
        {
            Ok(res) if res.dimension == active.dim => res,
            Ok(res) => {
                embed_calls += 1;
                embed_tokens += res.input_tokens;
                tracing::warn!(
                    expected = active.dim,
                    actual = res.dimension,
                    "rag: skipping incremental claim batch due to dimension mismatch"
                );
                break;
            }
            Err(e) => {
                tracing::warn!(error = %e, "rag: incremental claim embedding failed");
                break;
            }
        };
        embed_calls += 1;
        embed_tokens += embedded.input_tokens;
        let Ok(mut tx) = pool.begin().await else {
            break;
        };
        for (((claim_id, claim_version, _, _, _, _), text), vec) in
            batch.iter().zip(texts.iter()).zip(embedded.vectors.iter())
        {
            let hash = sha256_hex(text);
            let bytes = encode_vec_le(vec);
            let _ = sqlx::query(
                r#"
                INSERT INTO rag_claim_embeddings
                    (tenant_id, project_id, claim_id, model_id, claim_version, content_hash, dim, vector, embedded_at)
                VALUES ($1, $2, $3, $4, $5, $6, $7, $8, NOW())
                ON CONFLICT (tenant_id, project_id, claim_id, model_id)
                DO UPDATE SET claim_version = EXCLUDED.claim_version,
                              content_hash = EXCLUDED.content_hash, dim = EXCLUDED.dim,
                              vector = EXCLUDED.vector, embedded_at = NOW()
                "#,
            )
            .bind(tenant)
            .bind(project)
            .bind(*claim_id)
            .bind(&active.model_id)
            .bind(*claim_version)
            .bind(&hash)
            .bind(active.dim as i32)
            .bind(&bytes)
            .execute(&mut *tx)
            .await;
        }
        let _ = tx.commit().await;
    }
    record_usage(
        pool,
        crate::ProjectScope::new(tenant, project),
        ("store", "sync_claims"),
        None,
        &config,
        (embed_calls, embed_tokens),
    )
    .await;
}

// ---------------------------------------------------------------------------
// Hybrid Search: References, Chat Memory, and Claims API/MCP
// ---------------------------------------------------------------------------

/// Hybrid search over the project's reference archive (`search_sources`).
///
/// - When RAG is OFF (or converting), returns pure PostgreSQL FTS lexical hits.
/// - When RAG is ON, runs BOTH PostgreSQL FTS AND pre-filtered exact cosine
///   vector search inside the exact same caller authorization scope, fusing
///   them with weighted Reciprocal Rank Fusion (RRF) so both exact-ID hits and
///   paraphrased semantic hits surface together.
pub async fn search_references_hybrid(
    pool: &PgPool,
    scope: Option<&SourceScope>,
    project_scope: crate::ProjectScope,
    principal: Option<Uuid>,
    query: &str,
    limit: usize,
    private_slack: bool,
) -> Result<Vec<reference_index::Hit>, sqlx::Error> {
    let crate::ProjectScope { tenant, project } = project_scope;
    let candidate_cap = limit.max(30);
    // 1. Lexical leg (always available, preserves exact IDs / codes / names).
    let lexical = reference_index::search_in(
        pool,
        scope,
        tenant,
        project,
        query,
        candidate_cap,
        private_slack,
    )
    .await?;

    // 2. Semantic leg only when Hybrid RAG is active & idle.
    let Some(active) = active_index(pool, tenant, project).await else {
        let mut out = lexical;
        out.truncate(limit);
        return Ok(out);
    };
    let config = match resolve_embedding_config() {
        Ok(Some(c)) if c.model == active.model_id => c,
        _ => {
            let mut out = lexical;
            out.truncate(limit);
            return Ok(out);
        }
    };
    let (query_vec, billed_tokens) = match embed_query_cached(tenant, project, &config, query).await
    {
        Ok((v, toks)) if v.len() == active.dim => (v, toks),
        Ok((v, toks)) => {
            if let Some(t) = toks {
                record_usage(
                    pool,
                    project_scope,
                    ("retrieve", "search_references"),
                    principal,
                    &config,
                    (1, t),
                )
                .await;
            }
            tracing::warn!(
                expected = active.dim,
                actual = v.len(),
                "rag: query embedding dimension mismatch; falling back to lexical search"
            );
            let mut out = lexical;
            out.truncate(limit);
            return Ok(out);
        }
        Err(e) => {
            tracing::warn!(error = %e, "rag: query embedding failed; falling back to lexical search");
            let mut out = lexical;
            out.truncate(limit);
            return Ok(out);
        }
    };
    if let Some(t) = billed_tokens {
        record_usage(
            pool,
            project_scope,
            ("retrieve", "search_references"),
            principal,
            &config,
            (1, t),
        )
        .await;
    }

    // Pre-filtered SQL scan: ALL authorization, lifecycle, scope, relevance,
    // and private-DM predicates execute inside PostgreSQL BEFORE scoring.
    let mut tx = pool.begin().await?;
    korestra_storage::policy::apply_scope(&mut tx, scope).await?;
    let rows = sqlx::query(
        r#"
        SELECT e.revision_id, e.entry_no, e.source_id, e.item_ref, e.entry_kind,
               e.actor, e.occurred_at, e.body, s.provider, s.name, emb.vector
          FROM rag_reference_embeddings emb
          JOIN reference_entries e
            ON e.tenant_id = emb.tenant_id AND e.project_id = emb.project_id
           AND e.revision_id = emb.revision_id AND e.entry_no = emb.entry_no
          JOIN sources s
            ON s.tenant_id = e.tenant_id AND s.project_id = e.project_id
           AND s.id = e.source_id
         WHERE emb.tenant_id = $1 AND emb.project_id = $2
           AND emb.model_id = $3 AND emb.dim = $4
           AND NOT e.superseded
           AND NOT EXISTS (
               SELECT 1 FROM project_lifecycle pl
                WHERE pl.tenant_id = e.tenant_id AND pl.project_id = e.project_id
                  AND pl.state = 'deleted'
           )
           AND (NOT korestra_scope_enforced() OR e.source_id = ANY (korestra_source_scope()))
           AND NOT EXISTS (
               SELECT 1 FROM item_relevance v
                WHERE v.tenant_id = e.tenant_id AND v.project_id = e.project_id
                  AND v.source_id = e.source_id AND v.item_ref = e.item_ref
                  AND v.verdict = 'not_relevant'
           )
           AND ($5 OR NOT (s.provider = 'slack'
                           AND (e.item_ref LIKE 'slack:D%'
                                OR starts_with(e.body, 'Slack direct message (')
                                OR starts_with(e.body, 'Slack group DM ('))))
        "#,
    )
    .bind(tenant)
    .bind(project)
    .bind(&active.model_id)
    .bind(active.dim as i32)
    .bind(private_slack)
    .fetch_all(&mut *tx)
    .await?;
    drop(tx);

    type RefKey = (Uuid, String); // (revision_id, sha256(body)) — matches Hit uniquely
    let mut hit_by_key: HashMap<RefKey, reference_index::Hit> = HashMap::new();
    let mut lexical_keys: Vec<RefKey> = Vec::with_capacity(lexical.len());
    for h in lexical {
        let key = (h.revision_id, sha256_hex(&h.body));
        lexical_keys.push(key.clone());
        hit_by_key.entry(key).or_insert(h);
    }

    let mut vector_scored: Vec<(RefKey, f32)> = Vec::new();
    for r in rows {
        let bytes: Vec<u8> = r.get("vector");
        let Some(sim) = dot_normalized_bytes(&query_vec, &bytes) else {
            continue;
        };
        if sim < MIN_VECTOR_SIMILARITY {
            continue;
        }
        let rev_id: Uuid = r.get("revision_id");
        let body: String = r.get("body");
        let key = (rev_id, sha256_hex(&body));
        hit_by_key
            .entry(key.clone())
            .or_insert_with(|| reference_index::Hit {
                revision_id: rev_id,
                source_id: r.get("source_id"),
                item_ref: r.get("item_ref"),
                provider: r.get("provider"),
                source_name: r.get("name"),
                entry_kind: r.get("entry_kind"),
                actor: r.get("actor"),
                occurred_at: r.get("occurred_at"),
                body,
            });
        vector_scored.push((key, sim));
    }
    vector_scored.sort_by(|a, b| b.1.total_cmp(&a.1));
    vector_scored.truncate(candidate_cap);

    let fused = fuse_rrf_keys(
        &lexical_keys,
        &vector_scored,
        RRF_LEXICAL_WEIGHT,
        RRF_VECTOR_WEIGHT,
        limit,
    );
    Ok(fused
        .into_iter()
        .filter_map(|(k, _)| hit_by_key.remove(&k))
        .collect())
}

/// Pre-filtered exact vector scan over `rag_claim_embeddings`, returning
/// `(claim_id, cosine_similarity)` ordered descending. All authorization,
/// lifecycle, review-mode, source-scope, and tombstone predicates execute in SQL.
async fn vector_scan_claims(
    pool: &PgPool,
    scope: Option<&SourceScope>,
    project_scope: crate::ProjectScope,
    active: &ActiveRagIndex,
    query_vec: &[f32],
    (include_pending, include_historical): (bool, bool),
    limit: usize,
) -> Result<Vec<(Uuid, f32)>, sqlx::Error> {
    let crate::ProjectScope { tenant, project } = project_scope;
    let lifecycles: Vec<String> = if include_historical {
        vec!["current".into(), "historical".into()]
    } else {
        vec!["current".into()]
    };
    let mut tx = pool.begin().await?;
    korestra_storage::policy::apply_scope(&mut tx, scope).await?;
    let rows: Vec<(Uuid, Vec<u8>)> = if include_pending {
        sqlx::query_as(
            r#"
            SELECT emb.claim_id, emb.vector
              FROM rag_claim_embeddings emb
              JOIN claim_history h
                ON h.tenant_id = emb.tenant_id AND h.project_id = emb.project_id
               AND h.claim_id = emb.claim_id AND h.claim_version = emb.claim_version
             WHERE emb.tenant_id = $1 AND emb.project_id = $2
               AND emb.model_id = $3 AND emb.dim = $4
               AND h.lifecycle = ANY($5::text[])
               AND NOT EXISTS (
                   SELECT 1 FROM project_lifecycle pl
                    WHERE pl.tenant_id = h.tenant_id AND pl.project_id = h.project_id
                      AND pl.state = 'deleted'
               )
               AND korestra_claim_in_scope(h.tenant_id, h.project_id, h.claim_id)
               AND h.claim_version = (
                   SELECT max(x.claim_version) FROM claim_history x
                    WHERE x.tenant_id = h.tenant_id AND x.project_id = h.project_id
                      AND x.claim_id = h.claim_id
               )
               AND NOT EXISTS (
                   SELECT 1 FROM claim_tombstones t
                    WHERE t.tenant_id = h.tenant_id AND t.project_id = h.project_id
                      AND t.claim_id = h.claim_id
               )
            "#,
        )
        .bind(tenant)
        .bind(project)
        .bind(&active.model_id)
        .bind(active.dim as i32)
        .bind(&lifecycles)
        .fetch_all(&mut *tx)
        .await?
    } else {
        sqlx::query_as(
            r#"
            SELECT emb.claim_id, emb.vector
              FROM rag_claim_embeddings emb
              JOIN claim_history h
                ON h.tenant_id = emb.tenant_id AND h.project_id = emb.project_id
               AND h.claim_id = emb.claim_id AND h.claim_version = emb.claim_version
             WHERE emb.tenant_id = $1 AND emb.project_id = $2
               AND emb.model_id = $3 AND emb.dim = $4
               AND h.lifecycle = ANY($5::text[])
               AND h.review_status = 'approved'
               AND NOT EXISTS (
                   SELECT 1 FROM project_lifecycle pl
                    WHERE pl.tenant_id = h.tenant_id AND pl.project_id = h.project_id
                      AND pl.state = 'deleted'
               )
               AND korestra_claim_in_scope(h.tenant_id, h.project_id, h.claim_id)
               AND h.claim_version = (
                   SELECT max(x.claim_version) FROM claim_history x
                    WHERE x.tenant_id = h.tenant_id AND x.project_id = h.project_id
                      AND x.claim_id = h.claim_id
               )
               AND NOT EXISTS (
                   SELECT 1 FROM claim_tombstones t
                    WHERE t.tenant_id = h.tenant_id AND t.project_id = h.project_id
                      AND t.claim_id = h.claim_id
               )
            "#,
        )
        .bind(tenant)
        .bind(project)
        .bind(&active.model_id)
        .bind(active.dim as i32)
        .bind(&lifecycles)
        .fetch_all(&mut *tx)
        .await?
    };
    drop(tx);

    let mut scored: Vec<(Uuid, f32)> = rows
        .into_iter()
        .filter_map(|(cid, bytes)| {
            let sim = dot_normalized_bytes(query_vec, &bytes)?;
            (sim >= MIN_VECTOR_SIMILARITY).then_some((cid, sim))
        })
        .collect();
    scored.sort_by(|a, b| b.1.total_cmp(&a.1));
    scored.truncate(limit);
    Ok(scored)
}

/// Hybrid memory search for chat's `search_memory` tool.
pub async fn search_memory_hybrid(
    pool: &PgPool,
    scope: Option<&SourceScope>,
    answers: &AnswerService,
    q: &AnswerQuery,
    weights: &std::collections::BTreeMap<String, usize>,
    max: usize,
) -> Result<Vec<(usize, AnswerSentence)>, AnswerError> {
    let tenant = *q.context.tenant_id.as_uuid();
    let project = *q.project_id.as_uuid();
    let lexical = answers
        .chat_candidates(q, weights, max.saturating_mul(2))
        .await?;

    let Some(active) = active_index(pool, tenant, project).await else {
        let mut out = lexical;
        out.truncate(max);
        return Ok(out);
    };
    // Best-effort catch-up for any recently published claims.
    sync_new_claims(pool, tenant, project, 50).await;

    let config = match resolve_embedding_config() {
        Ok(Some(c)) if c.model == active.model_id => c,
        _ => {
            let mut out = lexical;
            out.truncate(max);
            return Ok(out);
        }
    };
    let (query_vec, billed_tokens) =
        match embed_query_cached(tenant, project, &config, &q.question).await {
            Ok((v, toks)) if v.len() == active.dim => (v, toks),
            Err(e) => {
                tracing::warn!(error = %e, "rag: memory query embedding failed; using lexical");
                let mut out = lexical;
                out.truncate(max);
                return Ok(out);
            }
            Ok((_, toks)) => {
                if let Some(t) = toks {
                    record_usage(
                        pool,
                        crate::ProjectScope::new(tenant, project),
                        ("retrieve", "search_memory"),
                        Some(*q.context.principal_id.as_uuid()),
                        &config,
                        (1, t),
                    )
                    .await;
                }
                let mut out = lexical;
                out.truncate(max);
                return Ok(out);
            }
        };
    if let Some(t) = billed_tokens {
        record_usage(
            pool,
            crate::ProjectScope::new(tenant, project),
            ("retrieve", "search_memory"),
            Some(*q.context.principal_id.as_uuid()),
            &config,
            (1, t),
        )
        .await;
    }

    let include_historical = korestra_storage::answer::wants_history(&q.question);
    let vec_hits = vector_scan_claims(
        pool,
        scope,
        crate::ProjectScope::new(tenant, project),
        &active,
        &query_vec,
        (q.include_pending, include_historical),
        max.saturating_mul(2).max(20),
    )
    .await?;

    let mut lexical_ids: Vec<Uuid> = Vec::new();
    let mut sentences: HashMap<Uuid, AnswerSentence> = HashMap::new();
    for (score, sentence) in lexical {
        if score == 0 {
            continue;
        }
        if let Some(c) = sentence.citations.first() {
            let cid = *c.claim_id.as_uuid();
            lexical_ids.push(cid);
            sentences.insert(cid, sentence);
        }
    }

    let fused = fuse_rrf_keys(
        &lexical_ids,
        &vec_hits,
        RRF_LEXICAL_WEIGHT,
        RRF_VECTOR_WEIGHT,
        max,
    );
    let missing_ids: Vec<Uuid> = fused
        .iter()
        .map(|(id, _)| *id)
        .filter(|id| !sentences.contains_key(id))
        .collect();
    if !missing_ids.is_empty() {
        for (cid, sentence) in answers.sentences_by_claim_ids(q, &missing_ids).await? {
            sentences.insert(cid, sentence);
        }
    }

    let out = fused
        .into_iter()
        .filter_map(|(cid, score)| {
            let sentence = sentences.remove(&cid)?;
            // Map RRF score into a positive integer so callers checking `score > 0` keep it.
            let scaled = ((score * 100_000.0).round() as usize).max(1);
            Some((scaled, sentence))
        })
        .collect();
    Ok(out)
}

/// Hybrid claim search for `POST /api/v1/projects/{id}/search` (and MCP
/// `korestra_search`). Preserves lexical hits and adds vector-only semantic
/// hits via RRF with full authorized metadata.
pub async fn search_claims_hybrid(
    pool: &PgPool,
    scope: Option<&SourceScope>,
    retrieval: &RetrievalService,
    (ctx, project): (&RequestContext, ProjectId),
    query: &str,
    review_mode: ReviewMode,
    limit: u32,
) -> Result<RetrievalResult, RetrievalError> {
    let lexical = retrieval
        .lexical_search(ctx, project, query, review_mode)
        .await?;
    let tenant = *ctx.tenant_id.as_uuid();
    let project_uuid = *project.as_uuid();

    let Some(active) = active_index(pool, tenant, project_uuid).await else {
        return Ok(lexical);
    };
    sync_new_claims(pool, tenant, project_uuid, 50).await;

    let config = match resolve_embedding_config() {
        Ok(Some(c)) if c.model == active.model_id => c,
        _ => return Ok(lexical),
    };
    let (query_vec, billed_tokens) =
        match embed_query_cached(tenant, project_uuid, &config, query).await {
            Ok((v, toks)) if v.len() == active.dim => (v, toks),
            Err(e) => {
                tracing::warn!(error = %e, "rag: search query embedding failed; using lexical");
                return Ok(lexical);
            }
            Ok((_, toks)) => {
                if let Some(t) = toks {
                    record_usage(
                        pool,
                        crate::ProjectScope::new(tenant, project_uuid),
                        ("retrieve", "search_claims"),
                        Some(*ctx.principal_id.as_uuid()),
                        &config,
                        (1, t),
                    )
                    .await;
                }
                return Ok(lexical);
            }
        };
    if let Some(t) = billed_tokens {
        record_usage(
            pool,
            crate::ProjectScope::new(tenant, project_uuid),
            ("retrieve", "search_claims"),
            Some(*ctx.principal_id.as_uuid()),
            &config,
            (1, t),
        )
        .await;
    }

    let include_pending = matches!(review_mode, ReviewMode::PendingExplicit);
    let vec_hits = vector_scan_claims(
        pool,
        scope,
        crate::ProjectScope::new(tenant, project_uuid),
        &active,
        &query_vec,
        (include_pending, false),
        (limit as usize).max(30),
    )
    .await?;

    let mut by_id: HashMap<Uuid, ClaimHit> = HashMap::new();
    let mut lex_ids: Vec<Uuid> = Vec::with_capacity(lexical.items.len());
    for hit in lexical.items {
        let cid = *hit.claim_id.as_uuid();
        lex_ids.push(cid);
        by_id.insert(cid, hit);
    }

    let fused = fuse_rrf_keys(
        &lex_ids,
        &vec_hits,
        RRF_LEXICAL_WEIGHT,
        RRF_VECTOR_WEIGHT,
        (limit as usize).saturating_add(1),
    );
    let missing: Vec<Uuid> = fused
        .iter()
        .map(|(id, _)| *id)
        .filter(|id| !by_id.contains_key(id))
        .collect();
    if !missing.is_empty() {
        for hit in retrieval
            .claim_hits_by_ids(ctx, project, &missing, review_mode)
            .await?
        {
            by_id.insert(*hit.claim_id.as_uuid(), hit);
        }
    }

    let mut items: Vec<ClaimHit> = fused
        .into_iter()
        .filter_map(|(id, _)| by_id.remove(&id))
        .collect();
    let partial = items.len() > limit as usize;
    items.truncate(limit as usize);
    let total = items.len() as i64;
    Ok(RetrievalResult {
        items,
        total_in_scope: total,
        partial,
    })
}

// ---------------------------------------------------------------------------
// Background Conversion Jobs (Raw ↔ RAG)
// ---------------------------------------------------------------------------

struct ProgressCounts {
    total: i32,
    processed: i32,
    embedded: i32,
    failed: i32,
}

async fn update_progress(
    pool: &PgPool,
    scope: crate::ProjectScope,
    job_id: Uuid,
    counts: ProgressCounts,
    detail: &str,
) {
    let crate::ProjectScope { tenant, project } = scope;
    let ProgressCounts {
        total,
        processed,
        embedded,
        failed,
    } = counts;
    let _ = sqlx::query(
        "UPDATE project_rag_state
            SET total_items = $3, processed_items = $4, embedded_items = $5,
                failed_items = $6, detail = $7, updated_at = NOW()
          WHERE tenant_id = $1 AND project_id = $2",
    )
    .bind(tenant)
    .bind(project)
    .bind(total)
    .bind(processed)
    .bind(embedded)
    .bind(failed)
    .bind(detail)
    .execute(pool)
    .await;
    let _ = sqlx::query(
        "UPDATE rag_conversion_jobs
            SET total_items = $4, processed_items = $5, embedded_items = $6,
                failed_items = $7, detail = $8
          WHERE tenant_id = $1 AND project_id = $2 AND id = $3",
    )
    .bind(tenant)
    .bind(project)
    .bind(job_id)
    .bind(total)
    .bind(processed)
    .bind(embedded)
    .bind(failed)
    .bind(detail)
    .execute(pool)
    .await;
}

async fn fail_conversion(pool: &PgPool, tenant: Uuid, project: Uuid, job_id: Uuid, error: &str) {
    let _ = sqlx::query(
        "UPDATE project_rag_state
            SET status = 'failed', error = $3, detail = $3,
                finished_at = NOW(), updated_at = NOW()
          WHERE tenant_id = $1 AND project_id = $2",
    )
    .bind(tenant)
    .bind(project)
    .bind(error)
    .execute(pool)
    .await;
    let _ = sqlx::query(
        "UPDATE rag_conversion_jobs
            SET status = 'failed', error = $4, detail = $4, finished_at = NOW()
          WHERE tenant_id = $1 AND project_id = $2 AND id = $3",
    )
    .bind(tenant)
    .bind(project)
    .bind(job_id)
    .bind(error)
    .execute(pool)
    .await;
}

/// Background worker: converts a project from raw-text search to Hybrid RAG
/// (or re-indexes when switching embedding models).
pub async fn run_convert_to_rag(
    pool: PgPool,
    evidence: Arc<korestra_storage::EvidenceStore>,
    tenant: Uuid,
    project: Uuid,
    job_id: Uuid,
    requested_by: Option<Uuid>,
    config: EmbeddingConfig,
) {
    let scope = crate::ProjectScope::new(tenant, project);
    let mut totals = (0u64, 0u64);
    let res = convert_to_rag_inner(&pool, &evidence, scope, job_id, &config, &mut totals).await;
    record_usage(
        &pool,
        scope,
        ("store", "conversion"),
        requested_by,
        &config,
        totals,
    )
    .await;
    if let Err(err) = res {
        tracing::warn!(tenant = %tenant, project = %project, error = %err, "RAG conversion failed");
        fail_conversion(&pool, tenant, project, job_id, &err).await;
    }
    if let Ok(mut cache) = query_cache().lock() {
        cache.invalidate_project(tenant, project);
    }
}

async fn convert_to_rag_inner(
    pool: &PgPool,
    evidence: &korestra_storage::EvidenceStore,
    scope: crate::ProjectScope,
    job_id: Uuid,
    config: &EmbeddingConfig,
    (embed_calls, embed_tokens): &mut (u64, u64),
) -> Result<(), String> {
    let crate::ProjectScope { tenant, project } = scope;
    // 1. Catch up any unindexed kept revisions first.
    update_progress(
        pool,
        scope,
        job_id,
        ProgressCounts {
            total: 0,
            processed: 0,
            embedded: 0,
            failed: 0,
        },
        "Preparing reference archive entries…",
    )
    .await;
    reference_index::index_all(pool, evidence, tenant, project)
        .await
        .map_err(|e| format!("failed to prepare reference archive: {e}"))?;

    // 2. Gather all current reference entries and latest non-tombstoned claims.
    let ref_rows: Vec<(Uuid, i32, String)> = sqlx::query_as(
        "SELECT revision_id, entry_no, body
           FROM reference_entries
          WHERE tenant_id = $1 AND project_id = $2 AND NOT superseded
          ORDER BY observed_at, revision_id, entry_no",
    )
    .bind(tenant)
    .bind(project)
    .fetch_all(pool)
    .await
    .map_err(|e| format!("failed reading references: {e}"))?;

    let claim_rows: Vec<(Uuid, i32, String, String, String, Option<String>)> = sqlx::query_as(
        r#"
        SELECT h.claim_id, h.claim_version, h.subject, h.predicate, h.object_value, h.statement
          FROM claim_history h
         WHERE h.tenant_id = $1 AND h.project_id = $2
           AND h.lifecycle IN ('current', 'historical')
           AND h.review_status IN ('approved', 'pending')
           AND h.claim_version = (
               SELECT max(x.claim_version) FROM claim_history x
                WHERE x.tenant_id = h.tenant_id AND x.project_id = h.project_id
                  AND x.claim_id = h.claim_id
           )
           AND NOT EXISTS (
               SELECT 1 FROM claim_tombstones t
                WHERE t.tenant_id = h.tenant_id AND t.project_id = h.project_id
                  AND t.claim_id = h.claim_id
           )
         ORDER BY h.known_at, h.claim_id
        "#,
    )
    .bind(tenant)
    .bind(project)
    .fetch_all(pool)
    .await
    .map_err(|e| format!("failed reading project memory claims: {e}"))?;

    let total = (ref_rows.len() + claim_rows.len()) as i32;
    update_progress(
        pool,
        scope,
        job_id,
        ProgressCounts {
            total,
            processed: 0,
            embedded: 0,
            failed: 0,
        },
        &format!(
            "Verifying embedding model {} ({} references, {} memory statements)…",
            config.model,
            ref_rows.len(),
            claim_rows.len()
        ),
    )
    .await;

    // 3. Probe the embedding model first to validate credentials and discover
    //    exact vector dimension (also works cleanly when a project has 0 items).
    let probe = embed_texts(
        &config.resolved.endpoint,
        &config.model,
        &["embedding readiness probe".to_string()],
        EmbedPurpose::Document,
        config.dimensions,
        EMBED_TIMEOUT,
    )
    .await
    .map_err(|e| {
        format!(
            "embedding model '{}' could not be called: {e}",
            config.model
        )
    })?;
    *embed_calls += 1;
    *embed_tokens += probe.input_tokens;
    let dim = probe.dimension;
    if dim == 0 {
        return Err("embedding model returned zero-length vectors".into());
    }

    // 4. Remove stale embeddings from other models or mismatched dimensions.
    sqlx::query(
        "DELETE FROM rag_reference_embeddings
          WHERE tenant_id = $1 AND project_id = $2
            AND (model_id <> $3 OR dim <> $4)",
    )
    .bind(tenant)
    .bind(project)
    .bind(&config.model)
    .bind(dim as i32)
    .execute(pool)
    .await
    .map_err(|e| format!("failed clearing stale reference embeddings: {e}"))?;

    sqlx::query(
        "DELETE FROM rag_claim_embeddings
          WHERE tenant_id = $1 AND project_id = $2
            AND (model_id <> $3 OR dim <> $4)",
    )
    .bind(tenant)
    .bind(project)
    .bind(&config.model)
    .bind(dim as i32)
    .execute(pool)
    .await
    .map_err(|e| format!("failed clearing stale claim embeddings: {e}"))?;

    // Load already-valid content hashes so re-running or resuming skips unchanged items.
    let existing_refs: HashMap<(Uuid, i32), String> = sqlx::query_as::<_, (Uuid, i32, String)>(
        "SELECT revision_id, entry_no, content_hash
           FROM rag_reference_embeddings
          WHERE tenant_id = $1 AND project_id = $2 AND model_id = $3 AND dim = $4",
    )
    .bind(tenant)
    .bind(project)
    .bind(&config.model)
    .bind(dim as i32)
    .fetch_all(pool)
    .await
    .map_err(|e| format!("failed checking existing reference embeddings: {e}"))?
    .into_iter()
    .map(|(r, n, h)| ((r, n), h))
    .collect();

    let existing_claims: HashMap<Uuid, (i32, String)> = sqlx::query_as::<_, (Uuid, i32, String)>(
        "SELECT claim_id, claim_version, content_hash
           FROM rag_claim_embeddings
          WHERE tenant_id = $1 AND project_id = $2 AND model_id = $3 AND dim = $4",
    )
    .bind(tenant)
    .bind(project)
    .bind(&config.model)
    .bind(dim as i32)
    .fetch_all(pool)
    .await
    .map_err(|e| format!("failed checking existing claim embeddings: {e}"))?
    .into_iter()
    .map(|(c, v, h)| (c, (v, h)))
    .collect();

    let mut processed = 0i32;
    let mut embedded = 0i32;

    // 5. Embed reference entries in batches.
    let mut pending_refs: Vec<(Uuid, i32, String, String)> = Vec::new();
    for (rev_id, entry_no, body) in &ref_rows {
        let hash = sha256_hex(body);
        if existing_refs.get(&(*rev_id, *entry_no)).map(String::as_str) == Some(hash.as_str()) {
            processed += 1;
            embedded += 1;
        } else {
            pending_refs.push((*rev_id, *entry_no, body.clone(), hash));
        }
    }
    for batch in pending_refs.chunks(EMBED_BATCH_SIZE) {
        let texts: Vec<String> = batch.iter().map(|(_, _, b, _)| b.clone()).collect();
        let res = embed_texts(
            &config.resolved.endpoint,
            &config.model,
            &texts,
            EmbedPurpose::Document,
            config.dimensions,
            EMBED_TIMEOUT,
        )
        .await
        .map_err(|e| format!("embedding reference batch failed: {e}"))?;
        *embed_calls += 1;
        *embed_tokens += res.input_tokens;
        if res.dimension != dim {
            return Err(format!(
                "embedding model changed dimension mid-conversion: expected {dim}, got {}",
                res.dimension
            ));
        }
        let mut tx = pool
            .begin()
            .await
            .map_err(|e| format!("db transaction failed: {e}"))?;
        for ((rev_id, entry_no, _, hash), vec) in batch.iter().zip(res.vectors.iter()) {
            let bytes = encode_vec_le(vec);
            sqlx::query(
                r#"
                INSERT INTO rag_reference_embeddings
                    (tenant_id, project_id, revision_id, entry_no, model_id, content_hash, dim, vector, embedded_at)
                VALUES ($1, $2, $3, $4, $5, $6, $7, $8, NOW())
                ON CONFLICT (tenant_id, project_id, revision_id, entry_no, model_id)
                DO UPDATE SET content_hash = EXCLUDED.content_hash, dim = EXCLUDED.dim,
                              vector = EXCLUDED.vector, embedded_at = NOW()
                "#,
            )
            .bind(tenant)
            .bind(project)
            .bind(*rev_id)
            .bind(*entry_no)
            .bind(&config.model)
            .bind(hash)
            .bind(dim as i32)
            .bind(&bytes)
            .execute(&mut *tx)
            .await
            .map_err(|e| format!("storing reference embedding failed: {e}"))?;
        }
        tx.commit()
            .await
            .map_err(|e| format!("committing reference embeddings failed: {e}"))?;
        processed += batch.len() as i32;
        embedded += batch.len() as i32;
        update_progress(
            pool,
            scope,
            job_id,
            ProgressCounts {
                total,
                processed,
                embedded,
                failed: 0,
            },
            &format!("Embedding references ({processed}/{total})…"),
        )
        .await;
    }

    // 6. Embed project memory claims in batches.
    let mut pending_claims: Vec<(Uuid, i32, String, String)> = Vec::new();
    for (claim_id, version, subject, predicate, object_value, statement) in &claim_rows {
        let text = claim_embed_text(subject, predicate, object_value, statement.as_deref());
        let hash = sha256_hex(&text);
        if existing_claims.get(claim_id).map(|(v, h)| (*v, h.as_str()))
            == Some((*version, hash.as_str()))
        {
            processed += 1;
            embedded += 1;
        } else {
            pending_claims.push((*claim_id, *version, text, hash));
        }
    }
    for batch in pending_claims.chunks(EMBED_BATCH_SIZE) {
        let texts: Vec<String> = batch.iter().map(|(_, _, t, _)| t.clone()).collect();
        let res = embed_texts(
            &config.resolved.endpoint,
            &config.model,
            &texts,
            EmbedPurpose::Document,
            config.dimensions,
            EMBED_TIMEOUT,
        )
        .await
        .map_err(|e| format!("embedding memory claims batch failed: {e}"))?;
        *embed_calls += 1;
        *embed_tokens += res.input_tokens;
        if res.dimension != dim {
            return Err(format!(
                "embedding model changed dimension mid-conversion: expected {dim}, got {}",
                res.dimension
            ));
        }
        let mut tx = pool
            .begin()
            .await
            .map_err(|e| format!("db transaction failed: {e}"))?;
        for ((claim_id, version, _, hash), vec) in batch.iter().zip(res.vectors.iter()) {
            let bytes = encode_vec_le(vec);
            sqlx::query(
                r#"
                INSERT INTO rag_claim_embeddings
                    (tenant_id, project_id, claim_id, model_id, claim_version, content_hash, dim, vector, embedded_at)
                VALUES ($1, $2, $3, $4, $5, $6, $7, $8, NOW())
                ON CONFLICT (tenant_id, project_id, claim_id, model_id)
                DO UPDATE SET claim_version = EXCLUDED.claim_version,
                              content_hash = EXCLUDED.content_hash, dim = EXCLUDED.dim,
                              vector = EXCLUDED.vector, embedded_at = NOW()
                "#,
            )
            .bind(tenant)
            .bind(project)
            .bind(*claim_id)
            .bind(&config.model)
            .bind(*version)
            .bind(hash)
            .bind(dim as i32)
            .bind(&bytes)
            .execute(&mut *tx)
            .await
            .map_err(|e| format!("storing claim embedding failed: {e}"))?;
        }
        tx.commit()
            .await
            .map_err(|e| format!("committing claim embeddings failed: {e}"))?;
        processed += batch.len() as i32;
        embedded += batch.len() as i32;
        update_progress(
            pool,
            scope,
            job_id,
            ProgressCounts {
                total,
                processed,
                embedded,
                failed: 0,
            },
            &format!("Embedding memory statements ({processed}/{total})…"),
        )
        .await;
    }

    // 7. Activate Hybrid RAG atomically & unlock scheduled agent runs.
    let detail = format!(
        "Hybrid RAG active with {} ({}d): {} reference(s) and {} memory statement(s) indexed.",
        config.model,
        dim,
        ref_rows.len(),
        claim_rows.len()
    );
    let mut tx = pool
        .begin()
        .await
        .map_err(|e| format!("db commit failed: {e}"))?;
    sqlx::query(
        "UPDATE project_rag_state
            SET mode = 'rag', status = 'idle', target_mode = 'rag',
                embedding_model = $3, embedding_provider = $4, embedding_dim = $5,
                total_items = $6, processed_items = $7, embedded_items = $8, failed_items = 0,
                detail = $9, error = NULL, finished_at = NOW(), updated_at = NOW()
          WHERE tenant_id = $1 AND project_id = $2",
    )
    .bind(tenant)
    .bind(project)
    .bind(&config.model)
    .bind(config.resolved.provider_label)
    .bind(dim as i32)
    .bind(total)
    .bind(processed)
    .bind(embedded)
    .bind(&detail)
    .execute(&mut *tx)
    .await
    .map_err(|e| format!("activating RAG state failed: {e}"))?;

    sqlx::query(
        "UPDATE rag_conversion_jobs
            SET status = 'done', embedding_dim = $4, total_items = $5,
                processed_items = $6, embedded_items = $7, failed_items = 0,
                detail = $8, error = NULL, finished_at = NOW()
          WHERE tenant_id = $1 AND project_id = $2 AND id = $3",
    )
    .bind(tenant)
    .bind(project)
    .bind(job_id)
    .bind(dim as i32)
    .bind(total)
    .bind(processed)
    .bind(embedded)
    .bind(&detail)
    .execute(&mut *tx)
    .await
    .map_err(|e| format!("completing conversion job failed: {e}"))?;
    tx.commit()
        .await
        .map_err(|e| format!("finalizing RAG conversion failed: {e}"))?;
    Ok(())
}

/// Background worker: converts a project from Hybrid RAG back to raw-text
/// lexical search, removing its vector embeddings in bounded batches and
/// refreshing `claim_fts`.
pub async fn run_convert_to_raw(pool: PgPool, tenant: Uuid, project: Uuid, job_id: Uuid) {
    if let Err(err) = convert_to_raw_inner(&pool, tenant, project, job_id).await {
        tracing::warn!(tenant = %tenant, project = %project, error = %err, "RAG->Raw conversion failed");
        fail_conversion(&pool, tenant, project, job_id, &err).await;
    }
    if let Ok(mut cache) = query_cache().lock() {
        cache.invalidate_project(tenant, project);
    }
}

async fn convert_to_raw_inner(
    pool: &PgPool,
    tenant: Uuid,
    project: Uuid,
    job_id: Uuid,
) -> Result<(), String> {
    let ref_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM rag_reference_embeddings WHERE tenant_id = $1 AND project_id = $2",
    )
    .bind(tenant)
    .bind(project)
    .fetch_one(pool)
    .await
    .map_err(|e| format!("counting reference embeddings failed: {e}"))?;

    let claim_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM rag_claim_embeddings WHERE tenant_id = $1 AND project_id = $2",
    )
    .bind(tenant)
    .bind(project)
    .fetch_one(pool)
    .await
    .map_err(|e| format!("counting claim embeddings failed: {e}"))?;

    let total = (ref_count + claim_count) as i32;
    let mut removed = 0i32;
    let scope = crate::ProjectScope::new(tenant, project);
    update_progress(
        pool,
        scope,
        job_id,
        ProgressCounts {
            total,
            processed: 0,
            embedded: 0,
            failed: 0,
        },
        &format!("Removing {total} stored RAG embedding(s)…"),
    )
    .await;

    // Delete reference embeddings in bounded batches.
    loop {
        let deleted = sqlx::query(
            r#"
            DELETE FROM rag_reference_embeddings
             WHERE (tenant_id, project_id, revision_id, entry_no, model_id) IN (
                 SELECT tenant_id, project_id, revision_id, entry_no, model_id
                   FROM rag_reference_embeddings
                  WHERE tenant_id = $1 AND project_id = $2
                  LIMIT $3
             )
            "#,
        )
        .bind(tenant)
        .bind(project)
        .bind(PURGE_BATCH_SIZE)
        .execute(pool)
        .await
        .map_err(|e| format!("removing reference embeddings failed: {e}"))?
        .rows_affected();
        if deleted == 0 {
            break;
        }
        removed += deleted as i32;
        update_progress(
            pool,
            scope,
            job_id,
            ProgressCounts {
                total,
                processed: removed,
                embedded: 0,
                failed: 0,
            },
            &format!("Removed {removed}/{total} RAG embeddings…"),
        )
        .await;
    }

    // Delete claim embeddings in bounded batches.
    loop {
        let deleted = sqlx::query(
            r#"
            DELETE FROM rag_claim_embeddings
             WHERE (tenant_id, project_id, claim_id, model_id) IN (
                 SELECT tenant_id, project_id, claim_id, model_id
                   FROM rag_claim_embeddings
                  WHERE tenant_id = $1 AND project_id = $2
                  LIMIT $3
             )
            "#,
        )
        .bind(tenant)
        .bind(project)
        .bind(PURGE_BATCH_SIZE)
        .execute(pool)
        .await
        .map_err(|e| format!("removing claim embeddings failed: {e}"))?
        .rows_affected();
        if deleted == 0 {
            break;
        }
        removed += deleted as i32;
        update_progress(
            pool,
            scope,
            job_id,
            ProgressCounts {
                total,
                processed: removed,
                embedded: 0,
                failed: 0,
            },
            &format!("Removed {removed}/{total} RAG embeddings…"),
        )
        .await;
    }

    // Refresh raw-text FTS projection cleanly.
    let retrieval = RetrievalService::new(pool.clone());
    retrieval
        .rebuild_fts(TenantId::from_uuid(tenant), ProjectId::from_uuid(project))
        .await
        .map_err(|e| format!("rebuilding full-text search index failed: {e}"))?;

    let detail =
        format!("Raw-text lexical search active; removed {removed} stored RAG embedding(s).");
    let mut tx = pool
        .begin()
        .await
        .map_err(|e| format!("db commit failed: {e}"))?;
    sqlx::query(
        "UPDATE project_rag_state
            SET mode = 'raw', status = 'idle', target_mode = 'raw',
                embedding_model = NULL, embedding_provider = NULL, embedding_dim = NULL,
                total_items = $3, processed_items = $4, embedded_items = 0, failed_items = 0,
                detail = $5, error = NULL, finished_at = NOW(), updated_at = NOW()
          WHERE tenant_id = $1 AND project_id = $2",
    )
    .bind(tenant)
    .bind(project)
    .bind(total)
    .bind(removed)
    .bind(&detail)
    .execute(&mut *tx)
    .await
    .map_err(|e| format!("updating RAG state to raw failed: {e}"))?;

    sqlx::query(
        "UPDATE rag_conversion_jobs
            SET status = 'done', total_items = $4, processed_items = $5,
                embedded_items = 0, failed_items = 0, detail = $6, error = NULL,
                finished_at = NOW()
          WHERE tenant_id = $1 AND project_id = $2 AND id = $3",
    )
    .bind(tenant)
    .bind(project)
    .bind(job_id)
    .bind(total)
    .bind(removed)
    .bind(&detail)
    .execute(&mut *tx)
    .await
    .map_err(|e| format!("completing conversion job failed: {e}"))?;
    tx.commit()
        .await
        .map_err(|e| format!("finalizing Raw conversion failed: {e}"))?;
    Ok(())
}

// ---------------------------------------------------------------------------
// HTTP Surface
// ---------------------------------------------------------------------------

fn api_err(code: StatusCode, error: &str, detail: impl Into<String>) -> ApiError {
    (code, Json(json!({"error": error, "detail": detail.into()})))
}

#[derive(Debug, Serialize)]
pub struct RagJobView {
    pub id: Uuid,
    pub direction: String,
    pub status: String,
    pub embedding_model: Option<String>,
    pub embedding_provider: Option<String>,
    pub embedding_dim: Option<i32>,
    pub total_items: i32,
    pub processed_items: i32,
    pub embedded_items: i32,
    pub failed_items: i32,
    pub detail: String,
    pub error: Option<String>,
    pub started_at: DateTime<Utc>,
    pub finished_at: Option<DateTime<Utc>>,
}

/// `GET /api/v1/projects/{id}/rag` — current search mode (`raw` | `rag`),
/// background conversion progress, scheduled-agent lock status, indexed counts,
/// and recent conversion jobs.
pub async fn get_rag_status(
    State(state): State<AppState>,
    caller: Caller,
    Path(id): Path<Uuid>,
) -> Result<Json<Value>, ApiError> {
    let project = ProjectId::from_uuid(id);
    state
        .authorize(&caller, Some(project), Action::ReadProjectMetadata)
        .await?;
    let pool = state.pg.as_ref().ok_or_else(|| {
        api_err(
            StatusCode::SERVICE_UNAVAILABLE,
            "no_database",
            "no ledger database",
        )
    })?;
    let tenant = *caller.context.tenant_id.as_uuid();
    let project_exists: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM projects WHERE tenant_id = $1 AND id = $2)",
    )
    .bind(tenant)
    .bind(id)
    .fetch_one(pool)
    .await
    .map_err(|e| crate::caller::internal_error("internal", e))?;
    if !project_exists {
        return Err(api_err(
            StatusCode::NOT_FOUND,
            "project_not_found",
            "project not found",
        ));
    }

    let state_row = sqlx::query(
        "SELECT mode, status, target_mode, embedding_model, embedding_provider, embedding_dim,
                active_job_id, total_items, processed_items, embedded_items, failed_items,
                detail, error, started_at, finished_at, updated_at
           FROM project_rag_state
          WHERE tenant_id = $1 AND project_id = $2",
    )
    .bind(tenant)
    .bind(id)
    .fetch_optional(pool)
    .await
    .map_err(|e| crate::caller::internal_error("internal", e))?;

    let (
        mode,
        status,
        target_mode,
        embedding_model,
        embedding_provider,
        embedding_dim,
        active_job_id,
        total_items,
        processed_items,
        embedded_items,
        failed_items,
        detail,
        error,
        started_at,
        finished_at,
    ) = match state_row {
        Some(r) => (
            r.get::<String, _>("mode"),
            r.get::<String, _>("status"),
            r.get::<Option<String>, _>("target_mode"),
            r.get::<Option<String>, _>("embedding_model"),
            r.get::<Option<String>, _>("embedding_provider"),
            r.get::<Option<i32>, _>("embedding_dim"),
            r.get::<Option<Uuid>, _>("active_job_id"),
            r.get::<i32, _>("total_items"),
            r.get::<i32, _>("processed_items"),
            r.get::<i32, _>("embedded_items"),
            r.get::<i32, _>("failed_items"),
            r.get::<String, _>("detail"),
            r.get::<Option<String>, _>("error"),
            r.get::<Option<DateTime<Utc>>, _>("started_at"),
            r.get::<Option<DateTime<Utc>>, _>("finished_at"),
        ),
        None => (
            "raw".to_string(),
            "idle".to_string(),
            None,
            None,
            None,
            None,
            None,
            0,
            0,
            0,
            0,
            String::new(),
            None,
            None,
            None,
        ),
    };

    let converting = matches!(status.as_str(), "converting_to_rag" | "converting_to_raw");
    let ref_embeddings: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM rag_reference_embeddings emb
          JOIN reference_entries e
            ON e.tenant_id = emb.tenant_id AND e.project_id = emb.project_id
           AND e.revision_id = emb.revision_id AND e.entry_no = emb.entry_no
          WHERE emb.tenant_id = $1 AND emb.project_id = $2 AND NOT e.superseded
            AND ($3::text IS NULL OR emb.model_id = $3)",
    )
    .bind(tenant)
    .bind(id)
    .bind(embedding_model.as_deref())
    .fetch_one(pool)
    .await
    .unwrap_or(0);
    let claim_embeddings: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM rag_claim_embeddings WHERE tenant_id = $1 AND project_id = $2",
    )
    .bind(tenant)
    .bind(id)
    .fetch_one(pool)
    .await
    .unwrap_or(0);
    let total_references: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM reference_entries
          WHERE tenant_id = $1 AND project_id = $2 AND NOT superseded",
    )
    .bind(tenant)
    .bind(id)
    .fetch_one(pool)
    .await
    .unwrap_or(0);
    let total_claims: i64 = sqlx::query_scalar(
        "SELECT COUNT(DISTINCT claim_id) FROM claim_history h
          WHERE h.tenant_id = $1 AND h.project_id = $2
            AND h.lifecycle IN ('current', 'historical')
            AND h.review_status IN ('approved', 'pending')
            AND NOT EXISTS (
                SELECT 1 FROM claim_tombstones t
                 WHERE t.tenant_id = h.tenant_id AND t.project_id = h.project_id
                   AND t.claim_id = h.claim_id
            )",
    )
    .bind(tenant)
    .bind(id)
    .fetch_one(pool)
    .await
    .unwrap_or(0);

    let job_rows = sqlx::query(
        "SELECT id, direction, status, embedding_model, embedding_provider, embedding_dim,
                total_items, processed_items, embedded_items, failed_items, detail, error,
                started_at, finished_at
           FROM rag_conversion_jobs
          WHERE tenant_id = $1 AND project_id = $2
          ORDER BY started_at DESC
          LIMIT 10",
    )
    .bind(tenant)
    .bind(id)
    .fetch_all(pool)
    .await
    .unwrap_or_default();
    let jobs: Vec<RagJobView> = job_rows
        .into_iter()
        .map(|r| RagJobView {
            id: r.get("id"),
            direction: r.get("direction"),
            status: r.get("status"),
            embedding_model: r.get("embedding_model"),
            embedding_provider: r.get("embedding_provider"),
            embedding_dim: r.get("embedding_dim"),
            total_items: r.get("total_items"),
            processed_items: r.get("processed_items"),
            embedded_items: r.get("embedded_items"),
            failed_items: r.get("failed_items"),
            detail: r.get("detail"),
            error: r.get("error"),
            started_at: r.get("started_at"),
            finished_at: r.get("finished_at"),
        })
        .collect();

    // Check configured embedding settings in project scope (without leaking secrets).
    let scope = crate::settings::project_model_scope(pool, tenant, id, state.shared.is_some())
        .await
        .ok()
        .flatten();
    let config_info = crate::settings::maybe_scoped(scope, async {
        let ep = resolve_embedding_endpoint();
        let cfg = resolve_embedding_config();
        let configured_model = setting("RAG_EMBEDDING_MODEL");
        let cred_source = setting("RAG_EMBEDDING_CREDENTIAL_SOURCE")
            .unwrap_or_else(|| "existing".to_string());
        match (ep, cfg) {
            (Ok(Some(resolved)), Ok(Some(c))) => json!({
                "ready": true,
                "credential_source": resolved.credential_source,
                "provider": resolved.provider_label,
                "model": c.model,
                "dimensions": c.dimensions,
            }),
            (Ok(Some(resolved)), Ok(None)) => json!({
                "ready": false,
                "credential_source": resolved.credential_source,
                "provider": resolved.provider_label,
                "model": configured_model,
                "problem": "Select an embedding model before converting to Hybrid RAG.",
            }),
            (Ok(None), _) => json!({
                "ready": false,
                "credential_source": cred_source,
                "model": configured_model,
                "problem": "Configure model credentials (or separate RAG embedding credentials) first.",
            }),
            (Err(e), _) | (_, Err(e)) => json!({
                "ready": false,
                "credential_source": cred_source,
                "model": configured_model,
                "problem": e,
            }),
        }
    })
    .await;

    let needs_reindex = mode == "rag"
        && status == "idle"
        && config_info["ready"].as_bool() == Some(true)
        && config_info["model"].as_str() != embedding_model.as_deref();

    Ok(Json(json!({
        "project_id": id,
        "mode": mode,
        "status": status,
        "target_mode": target_mode,
        "converting": converting,
        "scheduled_runs_locked": converting,
        "lock_reason": if converting {
            Some(if status == "converting_to_rag" {
                "Converting from raw text to Hybrid RAG — scheduled agent runs are locked until conversion finishes."
            } else {
                "Converting from Hybrid RAG back to raw text — scheduled agent runs are locked until conversion finishes."
            })
        } else {
            None
        },
        "embedding_model": embedding_model,
        "embedding_provider": embedding_provider,
        "embedding_dim": embedding_dim,
        "active_job_id": active_job_id,
        "total_items": total_items,
        "processed_items": processed_items,
        "embedded_items": embedded_items,
        "failed_items": failed_items,
        "detail": detail,
        "error": error,
        "started_at": started_at,
        "finished_at": finished_at,
        "counts": {
            "reference_embeddings": ref_embeddings,
            "claim_embeddings": claim_embeddings,
            "total_references": total_references,
            "total_claims": total_claims,
        },
        "config": config_info,
        "needs_reindex": needs_reindex,
        "jobs": jobs,
    })))
}

#[derive(Debug, Deserialize)]
pub struct ConvertRequest {
    /// `"rag"` or `"raw"`
    pub target_mode: String,
    /// Allow re-indexing when already in `"rag"` mode (e.g. after switching models).
    #[serde(default)]
    pub rebuild: bool,
}

/// `POST /api/v1/projects/{id}/rag/convert` — starts a background conversion
/// task (Raw → RAG or RAG → Raw) and locks scheduled agent runs until done.
pub async fn start_rag_conversion(
    State(state): State<AppState>,
    caller: Caller,
    Path(id): Path<Uuid>,
    Json(req): Json<ConvertRequest>,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    let project = ProjectId::from_uuid(id);
    state
        .authorize(&caller, Some(project), Action::ManageProjectSettings)
        .await?;
    let pool = state
        .pg
        .as_ref()
        .ok_or_else(|| {
            api_err(
                StatusCode::SERVICE_UNAVAILABLE,
                "no_database",
                "no ledger database",
            )
        })?
        .clone();
    let tenant = *caller.context.tenant_id.as_uuid();
    let target = req.target_mode.trim().to_ascii_lowercase();
    if target != "rag" && target != "raw" {
        return Err(api_err(
            StatusCode::BAD_REQUEST,
            "invalid_target_mode",
            "target_mode must be 'rag' or 'raw'",
        ));
    }

    // Refuse if project does not exist or is deleted.
    let exists: bool = sqlx::query_scalar(
        "SELECT EXISTS (
             SELECT 1 FROM projects p
             LEFT JOIN project_lifecycle l ON l.tenant_id = p.tenant_id AND l.project_id = p.id
             WHERE p.tenant_id = $1 AND p.id = $2
               AND COALESCE(l.state, 'active') <> 'deleted'
         )",
    )
    .bind(tenant)
    .bind(id)
    .fetch_one(&pool)
    .await
    .map_err(|e| crate::caller::internal_error("internal", e))?;
    if !exists {
        return Err(api_err(
            StatusCode::NOT_FOUND,
            "project_not_found",
            "project not found",
        ));
    }

    // Refuse if an agent run or memory rebuild is currently active.
    if crate::project_agent::is_running(&pool, id).await {
        return Err(api_err(
            StatusCode::CONFLICT,
            "agent_running",
            "An agent run is currently in progress for this project; wait for it to finish before converting search mode.",
        ));
    }
    let rebuilding: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM memory_rebuilds
                         WHERE tenant_id = $1 AND project_id = $2 AND status = 'reading')",
    )
    .bind(tenant)
    .bind(id)
    .fetch_one(&pool)
    .await
    .unwrap_or(false);
    if rebuilding {
        return Err(api_err(
            StatusCode::CONFLICT,
            "rebuild_running",
            "A memory rebuild is currently running for this project; wait for it to finish first.",
        ));
    }

    // Check current RAG state.
    let current: Option<(String, String, Option<String>)> = sqlx::query_as(
        "SELECT mode, status, embedding_model FROM project_rag_state
          WHERE tenant_id = $1 AND project_id = $2",
    )
    .bind(tenant)
    .bind(id)
    .fetch_optional(&pool)
    .await
    .map_err(|e| crate::caller::internal_error("internal", e))?;
    if let Some((_, ref st, _)) = current {
        if st == "converting_to_rag" || st == "converting_to_raw" {
            return Err(api_err(
                StatusCode::CONFLICT,
                "conversion_in_progress",
                "A RAG conversion task is already running for this project.",
            ));
        }
    }

    let actor = match &caller.principal {
        CallerPrincipal::Human(p) => Some(*p.principal_id.as_uuid()),
        _ => None,
    };
    let scope = crate::settings::project_model_scope(&pool, tenant, id, state.shared.is_some())
        .await
        .map_err(|e| crate::caller::internal_error("internal", e))?;

    let job_id = Uuid::new_v4();

    if target == "rag" {
        let config = crate::settings::maybe_scoped(scope.clone(), async {
            resolve_embedding_config()
        })
        .await
        .map_err(|e| api_err(StatusCode::UNPROCESSABLE_ENTITY, "invalid_embedding_config", e))?
        .ok_or_else(|| {
            api_err(
                StatusCode::UNPROCESSABLE_ENTITY,
                "embedding_not_configured",
                "Configure embedding credentials (or use existing model credentials) and select an embedding model before converting to Hybrid RAG.",
            )
        })?;

        if let Some((ref mode, ref st, ref active_model)) = current {
            if mode == "rag"
                && st == "idle"
                && !req.rebuild
                && active_model.as_deref() == Some(config.model.as_str())
            {
                return Ok((
                    StatusCode::OK,
                    Json(json!({
                        "status": "already_rag",
                        "mode": "rag",
                        "detail": "Hybrid RAG is already active with the selected embedding model.",
                    })),
                ));
            }
        }

        let mut tx = pool
            .begin()
            .await
            .map_err(|e| crate::caller::internal_error("internal", e))?;
        sqlx::query(
            r#"
            INSERT INTO project_rag_state
                (tenant_id, project_id, mode, status, target_mode, active_job_id,
                 total_items, processed_items, embedded_items, failed_items,
                 detail, error, started_at, finished_at, updated_at)
            VALUES ($1, $2, 'raw', 'converting_to_rag', 'rag', $3,
                    0, 0, 0, 0, 'Starting conversion to Hybrid RAG…', NULL, NOW(), NULL, NOW())
            ON CONFLICT (tenant_id, project_id)
            DO UPDATE SET status = 'converting_to_rag', target_mode = 'rag',
                          active_job_id = EXCLUDED.active_job_id,
                          total_items = 0, processed_items = 0, embedded_items = 0, failed_items = 0,
                          detail = EXCLUDED.detail, error = NULL,
                          started_at = NOW(), finished_at = NULL, updated_at = NOW()
            "#,
        )
        .bind(tenant)
        .bind(id)
        .bind(job_id)
        .execute(&mut *tx)
        .await
        .map_err(|e| crate::caller::internal_error("internal", e))?;

        sqlx::query(
            r#"
            INSERT INTO rag_conversion_jobs
                (tenant_id, project_id, id, direction, status, requested_by,
                 embedding_model, embedding_provider, detail, started_at)
            VALUES ($1, $2, $3, 'to_rag', 'running', $4, $5, $6, 'Starting conversion to Hybrid RAG…', NOW())
            "#,
        )
        .bind(tenant)
        .bind(id)
        .bind(job_id)
        .bind(actor)
        .bind(&config.model)
        .bind(config.resolved.provider_label)
        .execute(&mut *tx)
        .await
        .map_err(|e| crate::caller::internal_error("internal", e))?;
        tx.commit()
            .await
            .map_err(|e| crate::caller::internal_error("internal", e))?;

        let evidence = state.evidence.clone();
        crate::settings::spawn(async move {
            crate::settings::maybe_scoped(
                scope,
                run_convert_to_rag(pool, evidence, tenant, id, job_id, actor, config),
            )
            .await;
        });

        Ok((
            StatusCode::ACCEPTED,
            Json(json!({
                "job_id": job_id,
                "status": "converting_to_rag",
                "target_mode": "rag",
                "scheduled_runs_locked": true,
            })),
        ))
    } else {
        if let Some((ref mode, ref st, _)) = current {
            if mode == "raw" && st == "idle" && !req.rebuild {
                return Ok((
                    StatusCode::OK,
                    Json(json!({
                        "status": "already_raw",
                        "mode": "raw",
                        "detail": "Raw-text search is already active.",
                    })),
                ));
            }
        }

        let mut tx = pool
            .begin()
            .await
            .map_err(|e| crate::caller::internal_error("internal", e))?;
        sqlx::query(
            r#"
            INSERT INTO project_rag_state
                (tenant_id, project_id, mode, status, target_mode, active_job_id,
                 total_items, processed_items, embedded_items, failed_items,
                 detail, error, started_at, finished_at, updated_at)
            VALUES ($1, $2, 'rag', 'converting_to_raw', 'raw', $3,
                    0, 0, 0, 0, 'Starting conversion back to raw-text search…', NULL, NOW(), NULL, NOW())
            ON CONFLICT (tenant_id, project_id)
            DO UPDATE SET status = 'converting_to_raw', target_mode = 'raw',
                          active_job_id = EXCLUDED.active_job_id,
                          total_items = 0, processed_items = 0, embedded_items = 0, failed_items = 0,
                          detail = EXCLUDED.detail, error = NULL,
                          started_at = NOW(), finished_at = NULL, updated_at = NOW()
            "#,
        )
        .bind(tenant)
        .bind(id)
        .bind(job_id)
        .execute(&mut *tx)
        .await
        .map_err(|e| crate::caller::internal_error("internal", e))?;

        sqlx::query(
            r#"
            INSERT INTO rag_conversion_jobs
                (tenant_id, project_id, id, direction, status, requested_by,
                 detail, started_at)
            VALUES ($1, $2, $3, 'to_raw', 'running', $4, 'Starting conversion back to raw-text search…', NOW())
            "#,
        )
        .bind(tenant)
        .bind(id)
        .bind(job_id)
        .bind(actor)
        .execute(&mut *tx)
        .await
        .map_err(|e| crate::caller::internal_error("internal", e))?;
        tx.commit()
            .await
            .map_err(|e| crate::caller::internal_error("internal", e))?;

        crate::settings::spawn(async move {
            crate::settings::maybe_scoped(scope, run_convert_to_raw(pool, tenant, id, job_id))
                .await;
        });

        Ok((
            StatusCode::ACCEPTED,
            Json(json!({
                "job_id": job_id,
                "status": "converting_to_raw",
                "target_mode": "raw",
                "scheduled_runs_locked": true,
            })),
        ))
    }
}

/// `POST /api/v1/projects/{id}/rag/models` — lists ONLY embedding models from
/// the project's resolved RAG embedding endpoint (existing credentials or
/// separate OpenAI-compatible / Amazon Bedrock / local credentials).
pub async fn list_rag_embedding_models(
    State(state): State<AppState>,
    caller: Caller,
    Path(id): Path<Uuid>,
) -> Result<Json<Value>, ApiError> {
    let project = ProjectId::from_uuid(id);
    state
        .authorize(&caller, Some(project), Action::ManageProjectSettings)
        .await?;
    let pool = state.pg.as_ref().ok_or_else(|| {
        api_err(
            StatusCode::SERVICE_UNAVAILABLE,
            "no_database",
            "no ledger database",
        )
    })?;
    let tenant = *caller.context.tenant_id.as_uuid();
    let scope = crate::settings::project_model_scope(pool, tenant, id, state.shared.is_some())
        .await
        .map_err(|e| crate::caller::internal_error("internal", e))?;

    let result = crate::settings::maybe_scoped(scope, async {
        let resolved = match resolve_embedding_endpoint() {
            Ok(Some(r)) => r,
            Ok(None) => {
                return Err(api_err(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "no_embedding_credentials",
                    "No embedding credentials are set yet: configure a project model or enter separate OpenAI-compatible, Amazon Bedrock, or local embedding credentials first.",
                ));
            }
            Err(e) => {
                return Err(api_err(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "invalid_embedding_credentials",
                    e,
                ));
            }
        };
        let selected = setting("RAG_EMBEDDING_MODEL").unwrap_or_default();
        let mut out = json!({
            "provider": resolved.provider_label,
            "credential_source": resolved.credential_source,
            "model": selected,
        });
        match list_embedding_models(&resolved.endpoint, LIST_TIMEOUT).await {
            Ok(models) => {
                crate::price_book::ensure_loaded().await;
                let hint = match resolved.endpoint {
                    EmbeddingEndpoint::Bedrock { .. } => crate::price_book::PriceHint::Bedrock,
                    EmbeddingEndpoint::OpenAi { .. } => {
                        crate::price_book::PriceHint::OpenAiCompatible
                    }
                };
                if let Ok(mut price_map) = provider_embed_prices().lock() {
                    for m in &models {
                        if let Some(p) = m.prices.input {
                            price_map.insert(m.id.clone(), p);
                        }
                    }
                }
                let model_listed = selected.is_empty() || models.iter().any(|m| m.id == selected);
                out["ok"] = json!(true);
                out["model_listed"] = json!(model_listed);
                let choices: Vec<Value> = models
                    .into_iter()
                    .map(|m| {
                        let prices = m.prices.or(
                            crate::price_book::lookup_embedding(&m.id, hint)
                                .map(|l| l.prices)
                                .unwrap_or_default(),
                        );
                        json!({
                            "id": m.id,
                            "label": m.label,
                            "context_tokens": m.context_tokens,
                            "prices": prices,
                            "dimensions": m.dimensions,
                            "efforts": [],
                        })
                    })
                    .collect();
                out["models"] = json!(choices);
            }
            Err(e) => {
                out["ok"] = json!(false);
                out["models"] = json!([]);
                out["problem"] = json!(format!(
                    "The provider did not answer with its embedding model list: {e}"
                ));
            }
        }
        Ok(out)
    })
    .await?;

    Ok(Json(result))
}

/// Remove any cached query embeddings for a project (called on project delete
/// or settings update).
pub fn invalidate_cache(tenant: Uuid, project: Uuid) {
    if let Ok(mut cache) = query_cache().lock() {
        cache.invalidate_project(tenant, project);
    }
}

/// Used by tests and internal callers to verify no stale active jobs remain
/// for a project set.
#[allow(dead_code)]
pub async fn converting_projects(pool: &PgPool, tenant: Uuid) -> HashSet<Uuid> {
    sqlx::query_scalar::<_, Uuid>(
        "SELECT project_id FROM project_rag_state
          WHERE tenant_id = $1 AND status IN ('converting_to_rag', 'converting_to_raw')",
    )
    .bind(tenant)
    .fetch_all(pool)
    .await
    .unwrap_or_default()
    .into_iter()
    .collect()
}
