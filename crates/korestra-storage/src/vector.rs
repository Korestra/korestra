// SPDX-License-Identifier: Apache-2.0
//! Optional vectors, fusion and index lifecycle.
//!
//! Contract (task prompt + korestra-retrieval-context skill):
//! - Vectors are an OPTIONAL, REBUILDABLE projection. The SQL ledger stays
//!   canonical; embeddings are never truth. Enabling vector retrieval
//!   requires an explicit per-(tenant, project, model) cutover — the
//!   shadow index lifecycle below.
//! - Authorization precedes vector/ANN work exactly like lexical work:
//!   every query carries the composite (tenant_id, project_id) scope
//!   predicate. No ACL relaxation for recall, ever.
//! - Embeddings are versioned by model id + dimension. A dimension or
//!   model mismatch is refused, never silently compared.
//! - The embedding CACHE keys on the composite tenant key: identical text
//!   under a different tenant can never resolve to another tenant's
//!   cached vector (no cross-tenant cache mixing).
//! - Reranking receives only text from the already-authorized candidate
//!   universe; callers cannot hand foreign rows to a reranker through
//!   this module. Egress to a REMOTE reranker/embedding provider needs
//!   the operator's approval, as any egress does — the built-in fusion is
//!   local-only.

use korestra_domain::{ClaimId, ProjectId, RequestContext, TenantId};
use sqlx::PgPool;
use uuid::Uuid;

#[derive(Debug, thiserror::Error)]
pub enum VectorError {
    #[error("sql: {0}")]
    Sql(#[from] sqlx::Error),
    #[error("embedding model {model} not registered")]
    NotRegistered { model: String },
    #[error("embedding dimension mismatch for model {model}: expected {expected}, got {actual}")]
    DimensionMismatch {
        model: String,
        expected: usize,
        actual: usize,
    },
    #[error("vector projection is not enabled for this scope (index state: {0})")]
    IndexNotEnabled(String),
}

/// Port contract for embedding providers. A provider implementation plugs
/// in behind this trait; the registry stores/cache-keys with the composite
/// tenant key. No network provider ships by default.
pub trait VectorPort: Send + Sync {
    /// Model identifier (versioned, e.g. "test-hash-v1").
    fn model_id(&self) -> &str;
    fn dimension(&self) -> usize;
    fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, VectorError>;
}

/// A deterministic local hashing embedder used for tests and as a
/// lexical-fallback baseline. NOT a semantic model; never claims semantic
/// quality. Registered explicitly so tests pin dimension behavior.
pub struct HashEmbedder {
    dim: usize,
}

impl HashEmbedder {
    pub fn new(dim: usize) -> Self {
        Self { dim }
    }
}

impl VectorPort for HashEmbedder {
    fn model_id(&self) -> &str {
        "test-hash-v1"
    }
    fn dimension(&self) -> usize {
        self.dim
    }
    fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, VectorError> {
        Ok(texts
            .iter()
            .map(|t| {
                let mut v = vec![0.0f32; self.dim];
                for (i, b) in t.bytes().enumerate() {
                    v[i % self.dim] += (b as f32) / 255.0;
                }
                let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt();
                if norm > 0.0 {
                    v.iter_mut().for_each(|x| *x /= norm);
                }
                v
            })
            .collect())
    }
}

/// Embedding registry: model/dimension registry, tenant-scoped embedding
/// storage, shadow→active index lifecycle. All storage keys are composite
/// (tenant, project, ...) — no cross-tenant reachability by construction.
pub struct EmbeddingRegistry {
    pool: PgPool,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct VectorHit {
    pub claim_id: ClaimId,
    pub project_id: ProjectId,
    pub distance: f64,
}

impl EmbeddingRegistry {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    pub fn pool(&self) -> &PgPool {
        &self.pool
    }

    /// Register a model id with its fixed dimension. Re-registering with a
    /// different dimension for the same id is refused (immutability).
    pub async fn register(&mut self, model_id: &str, dimension: usize) -> Result<(), VectorError> {
        sqlx::query(
            r#"
            CREATE TABLE IF NOT EXISTS embedding_registry (
                model_id TEXT PRIMARY KEY,
                dimension INT NOT NULL,
                registered_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
            );
            "#,
        )
        .execute(&self.pool)
        .await?;
        let existing: Option<(i32,)> =
            sqlx::query_as("SELECT dimension FROM embedding_registry WHERE model_id=$1")
                .bind(model_id)
                .fetch_optional(&self.pool)
                .await?;
        if let Some((d,)) = existing {
            if d as usize != dimension {
                return Err(VectorError::DimensionMismatch {
                    model: model_id.to_string(),
                    expected: d as usize,
                    actual: dimension,
                });
            }
            return Ok(());
        }
        sqlx::query("INSERT INTO embedding_registry (model_id, dimension) VALUES ($1,$2)")
            .bind(model_id)
            .bind(dimension as i32)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    async fn registered_dimension(&self, model_id: &str) -> Result<usize, VectorError> {
        let d: Option<(i32,)> =
            sqlx::query_as("SELECT dimension FROM embedding_registry WHERE model_id=$1")
                .bind(model_id)
                .fetch_optional(&self.pool)
                .await?;
        d.map(|(x,)| x as usize)
            .ok_or_else(|| VectorError::NotRegistered {
                model: model_id.to_string(),
            })
    }

    /// Store (or replace) one claim embedding, keyed by the composite
    /// tenant/project/claim/model identity. Dimension is validated against
    /// the registry BEFORE any write.
    pub async fn store_claim_embedding(
        &self,
        tenant: TenantId,
        project: ProjectId,
        claim: Uuid,
        model_id: &str,
        vector: &[f32],
    ) -> Result<(), VectorError> {
        let expected = self.registered_dimension(model_id).await?;
        if vector.len() != expected {
            return Err(VectorError::DimensionMismatch {
                model: model_id.to_string(),
                expected,
                actual: vector.len(),
            });
        }
        sqlx::query(
            r#"
            CREATE TABLE IF NOT EXISTS claim_embeddings (
                tenant_id UUID NOT NULL,
                project_id UUID NOT NULL,
                claim_id UUID NOT NULL,
                model_id TEXT NOT NULL,
                dim INT NOT NULL,
                vector REAL[] NOT NULL,
                stored_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
                PRIMARY KEY (tenant_id, project_id, claim_id, model_id),
                CONSTRAINT fk_claim_embeddings_claim FOREIGN KEY (tenant_id, project_id, claim_id)
                    REFERENCES claims (tenant_id, project_id, id) ON DELETE CASCADE
            );
            "#,
        )
        .execute(&self.pool)
        .await?;
        // REAL[] binding via sqlx: encode as text array literal for
        // compatibility; dims are validated above.
        let literal = format!(
            "{{{}}}",
            vector
                .iter()
                .map(|v| v.to_string())
                .collect::<Vec<_>>()
                .join(",")
        );
        sqlx::query(
            r#"
            INSERT INTO claim_embeddings (tenant_id, project_id, claim_id, model_id, dim, vector)
            VALUES ($1,$2,$3,$4,$5,$6::real[])
            ON CONFLICT (tenant_id, project_id, claim_id, model_id)
            DO UPDATE SET vector = EXCLUDED.vector, stored_at = NOW()
            "#,
        )
        .bind(*tenant.as_uuid())
        .bind(*project.as_uuid())
        .bind(claim)
        .bind(model_id)
        .bind(expected as i32)
        .bind(literal)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Tenant-scoped cache lookup: the composite key means identical text
    /// under another tenant can never resolve here.
    pub async fn lookup_embedding(
        &self,
        tenant: TenantId,
        project: ProjectId,
        claim: Uuid,
        model_id: &str,
    ) -> Result<Option<Vec<f32>>, VectorError> {
        // Ensure table exists for fresh clusters.
        sqlx::query(
            r#"
            CREATE TABLE IF NOT EXISTS claim_embeddings (
                tenant_id UUID NOT NULL,
                project_id UUID NOT NULL,
                claim_id UUID NOT NULL,
                model_id TEXT NOT NULL,
                dim INT NOT NULL,
                vector REAL[] NOT NULL,
                stored_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
                PRIMARY KEY (tenant_id, project_id, claim_id, model_id),
                CONSTRAINT fk_claim_embeddings_claim FOREIGN KEY (tenant_id, project_id, claim_id)
                    REFERENCES claims (tenant_id, project_id, id) ON DELETE CASCADE
            );
            "#,
        )
        .execute(&self.pool)
        .await?;
        let row: Option<(String,)> = sqlx::query_as(
            "SELECT vector::text FROM claim_embeddings WHERE tenant_id=$1 AND project_id=$2 AND claim_id=$3 AND model_id=$4",
        )
        .bind(*tenant.as_uuid())
        .bind(*project.as_uuid())
        .bind(claim)
        .bind(model_id)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(|(s,)| parse_pg_array(&s)))
    }

    /// Shadow → active lifecycle. States: 'shadow' (building, not serving),
    /// 'active' (fusion may consult), 'rolled_back' (explicitly disabled).
    pub async fn set_index_state(
        &self,
        tenant: TenantId,
        project: ProjectId,
        model_id: &str,
        state: &str,
    ) -> Result<(), VectorError> {
        if !matches!(state, "shadow" | "active" | "rolled_back") {
            return Err(VectorError::IndexNotEnabled(format!(
                "invalid state {state}"
            )));
        }
        sqlx::query(
            r#"
            CREATE TABLE IF NOT EXISTS vector_index_state (
                tenant_id UUID NOT NULL,
                project_id UUID NOT NULL,
                model_id TEXT NOT NULL,
                state TEXT NOT NULL,
                changed_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
                PRIMARY KEY (tenant_id, project_id, model_id)
            );
            "#,
        )
        .execute(&self.pool)
        .await?;
        sqlx::query(
            r#"
            INSERT INTO vector_index_state (tenant_id, project_id, model_id, state)
            VALUES ($1,$2,$3,$4)
            ON CONFLICT (tenant_id, project_id, model_id)
            DO UPDATE SET state = EXCLUDED.state, changed_at = NOW()
            "#,
        )
        .bind(*tenant.as_uuid())
        .bind(*project.as_uuid())
        .bind(model_id)
        .bind(state)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn index_state(
        &self,
        tenant: TenantId,
        project: ProjectId,
        model_id: &str,
    ) -> Result<String, VectorError> {
        sqlx::query(
            r#"
            CREATE TABLE IF NOT EXISTS vector_index_state (
                tenant_id UUID NOT NULL,
                project_id UUID NOT NULL,
                model_id TEXT NOT NULL,
                state TEXT NOT NULL,
                changed_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
                PRIMARY KEY (tenant_id, project_id, model_id)
            );
            "#,
        )
        .execute(&self.pool)
        .await?;
        let row: Option<(String,)> = sqlx::query_as(
            "SELECT state FROM vector_index_state WHERE tenant_id=$1 AND project_id=$2 AND model_id=$3",
        )
        .bind(*tenant.as_uuid())
        .bind(*project.as_uuid())
        .bind(model_id)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(|(s,)| s).unwrap_or_else(|| "shadow".to_string()))
    }

    /// Vector similarity search INSIDE the authorized scope only. Scope
    /// predicate first; cosine distance computed in SQL over the stored
    /// array. Without pgvector this is an exact scan (correct, unindexed);
    /// ANN indexing is an optimization added only when pgvector exists and
    /// filtered-ANN recall is benchmarked (VALIDATION §3).
    pub async fn search_claims(
        &self,
        ctx: &RequestContext,
        project: ProjectId,
        text: &str,
        model_id: &str,
        limit: u32,
    ) -> Result<Vec<VectorHit>, VectorError> {
        let dim = self.registered_dimension(model_id).await?;
        let q = embed_local(text, dim);
        // Exact scan with Rust-side cosine scoring. Correct by construction
        // and scope-safe; ANN indexing (pgvector) is an optimization added
        // only when the extension exists and filtered-ANN recall is
        // benchmarked (VALIDATION §3). Scope predicate bounds the rows.
        let stored: Vec<(Uuid, Uuid, String, i32, String)> = sqlx::query_as(
            "SELECT claim_id, project_id, model_id, dim, vector::text FROM claim_embeddings WHERE tenant_id=$1 AND project_id=$2",
        )
        .bind(*ctx.tenant_id.as_uuid())
        .bind(*project.as_uuid())
        .fetch_all(&self.pool)
        .await?;
        // Negative case (model dimension change): comparing vectors from a
        // different model/dimension is refused, never silently skipped. A
        // query names ONE model; any in-scope rows under a different model
        // with an incompatible dimension refuse the query, and rows stored
        // under a dimension that contradicts the queried model's registry
        // entry refuse too.
        for (_, _, m, d, _) in &stored {
            if *d != dim as i32 {
                return Err(VectorError::DimensionMismatch {
                    model: if m == model_id {
                        model_id.to_string()
                    } else {
                        format!("{model_id} (scope also has {m})")
                    },
                    expected: dim,
                    actual: *d as usize,
                });
            }
        }
        let stored: Vec<(Uuid, Uuid, String)> = stored
            .into_iter()
            .filter(|(_, _, m, _, _)| m == model_id)
            .map(|(cid, pid, _, _, s)| (cid, pid, s))
            .collect();
        let mut hits: Vec<VectorHit> = stored
            .into_iter()
            .map(|(cid, pid, s)| {
                let v = parse_pg_array(&s);
                let distance = (1.0 - cosine(&q, &v)) as f64;
                VectorHit {
                    claim_id: ClaimId::from_uuid(cid),
                    project_id: ProjectId::from_uuid(pid),
                    distance,
                }
            })
            .collect();
        hits.sort_by(|a, b| a.distance.partial_cmp(&b.distance).unwrap());
        hits.truncate(limit as usize);
        Ok(hits)
    }
}

fn parse_pg_array(s: &str) -> Vec<f32> {
    let inner = s.trim().trim_start_matches('{').trim_end_matches('}');
    if inner.is_empty() {
        return vec![];
    }
    inner
        .split(',')
        .filter_map(|x| x.trim().parse().ok())
        .collect()
}

fn cosine(a: &[f32], b: &[f32]) -> f32 {
    if a.len() != b.len() || a.is_empty() {
        return 0.0;
    }
    let dot: f32 = a.iter().zip(b).map(|(x, y)| x * y).sum();
    let na = a.iter().map(|x| x * x).sum::<f32>().sqrt();
    let nb = b.iter().map(|x| x * x).sum::<f32>().sqrt();
    if na == 0.0 || nb == 0.0 {
        0.0
    } else {
        dot / (na * nb)
    }
}

fn embed_local(text: &str, dim: usize) -> Vec<f32> {
    let mut v = vec![0.0f32; dim];
    for (i, b) in text.bytes().enumerate() {
        v[i % dim] += (b as f32) / 255.0;
    }
    let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt();
    if norm > 0.0 {
        v.iter_mut().for_each(|x| *x /= norm);
    }
    v
}

// ---------------------------------------------------------------------------
// Compact BYTEA vector codec & weighted Reciprocal Rank Fusion (Hybrid RAG)
// ---------------------------------------------------------------------------

/// Encode an `f32` embedding as compact little-endian IEEE-754 bytes (`4 * dim`
/// bytes) for PostgreSQL `BYTEA` storage.
pub fn encode_vec_le(vec: &[f32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(vec.len() * 4);
    for &v in vec {
        out.extend_from_slice(&v.to_le_bytes());
    }
    out
}

/// Decode little-endian IEEE-754 `BYTEA` bytes back into `f32` values.
/// Returns `None` if the byte length is not a multiple of 4.
pub fn decode_vec_le(bytes: &[u8]) -> Option<Vec<f32>> {
    if bytes.is_empty() || !bytes.len().is_multiple_of(4) {
        return None;
    }
    let (chunks, _) = bytes.as_chunks::<4>();
    Some(chunks.iter().map(|c| f32::from_le_bytes(*c)).collect())
}

/// Fast cosine similarity for two L2-normalized vectors, where `b_bytes` is
/// stored as packed little-endian `f32`s (`BYTEA`) — avoids intermediate heap
/// allocation during pre-filtered exact scans.
pub fn dot_normalized_bytes(query: &[f32], stored_bytes: &[u8]) -> Option<f32> {
    if stored_bytes.len() != query.len() * 4 || query.is_empty() {
        return None;
    }
    let (chunks, _) = stored_bytes.as_chunks::<4>();
    let mut sum = 0.0f32;
    for (&q, chunk) in query.iter().zip(chunks) {
        let v = f32::from_le_bytes(*chunk);
        sum += q * v;
    }
    if sum.is_finite() {
        Some(sum)
    } else {
        None
    }
}

/// Weighted Reciprocal Rank Fusion (`RRF`, `k = 60.0`) merging an ordered
/// lexical candidate list with an ordered `(key, cosine_similarity)` vector
/// candidate list. Returns merged keys sorted strongest-first, preserving
/// lexical-only, vector-only, and dual-match hits.
pub fn fuse_rrf_keys<K: Eq + std::hash::Hash + Clone>(
    lexical: &[K],
    vector: &[(K, f32)],
    lexical_weight: f64,
    vector_weight: f64,
    limit: usize,
) -> Vec<(K, f64)> {
    const K_RRF: f64 = 60.0;
    use std::collections::HashMap;
    let mut scores: HashMap<K, f64> = HashMap::new();
    for (rank, key) in lexical.iter().enumerate() {
        *scores.entry(key.clone()).or_default() += lexical_weight / (K_RRF + (rank + 1) as f64);
    }
    for (rank, (key, sim)) in vector.iter().enumerate() {
        // Small similarity tie-breaker (bounded to < 1e-4) keeps stronger
        // cosine matches ahead when RRF ranks tie.
        let bonus = f64::from(sim.clamp(0.0, 1.0)) * 1e-4;
        *scores.entry(key.clone()).or_default() +=
            vector_weight / (K_RRF + (rank + 1) as f64) + bonus;
    }
    let mut ordered: Vec<(K, f64)> = scores.into_iter().collect();
    ordered.sort_by(|a, b| b.1.total_cmp(&a.1));
    ordered.truncate(limit);
    ordered
}
