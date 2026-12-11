// SPDX-License-Identifier: Apache-2.0
import { useState } from 'react'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import ModelSelect from './ModelSelect'
import { SettingRow, type Edits, type ProjectSetting } from './SettingFields'
import { type ModelInfoView } from './models'
import { apiFetch, problemOf } from './session'

interface SettingsBody {
  project_id: string
  source: 'project' | 'local_project'
  editable: boolean
  settings: ProjectSetting[]
}

interface RagJobView {
  id: string
  direction: 'to_rag' | 'to_raw'
  status: 'running' | 'done' | 'failed'
  embedding_model: string | null
  embedding_provider: string | null
  embedding_dim: number | null
  total_items: number
  processed_items: number
  embedded_items: number
  failed_items: number
  detail: string
  error: string | null
  started_at: string
  finished_at: string | null
}

interface RagStatus {
  project_id: string
  mode: 'raw' | 'rag'
  status: 'idle' | 'converting_to_rag' | 'converting_to_raw' | 'failed'
  target_mode: 'raw' | 'rag' | null
  converting: boolean
  scheduled_runs_locked: boolean
  lock_reason: string | null
  embedding_model: string | null
  embedding_provider: string | null
  embedding_dim: number | null
  total_items: number
  processed_items: number
  embedded_items: number
  failed_items: number
  detail: string
  error: string | null
  counts: {
    reference_embeddings: number
    claim_embeddings: number
    total_references: number
    total_claims: number
  }
  config: {
    ready: boolean
    credential_source: string
    provider?: string
    model?: string | null
    dimensions?: number | null
    problem?: string
  }
  needs_reindex: boolean
  jobs: RagJobView[]
}

interface RagModelList {
  ok: boolean
  provider: string
  credential_source: string
  model: string
  model_listed?: boolean
  models: Array<ModelInfoView & { dimensions?: number | null }>
  problem?: string
}

type CredSource = 'existing' | 'openai' | 'bedrock' | 'local'

const CRED_SOURCES: Array<{ id: CredSource; title: string; help: string }> = [
  {
    id: 'existing',
    title: 'Use existing model credentials',
    help: 'Reuse this project’s current OpenAI-compatible, Amazon Bedrock, or local credentials — only pick an embedding model below.',
  },
  {
    id: 'openai',
    title: 'Separate OpenAI-compatible API key',
    help: 'Use a dedicated OpenAI-compatible endpoint (OpenAI, OpenRouter, LiteLLM, Voyage…) for embeddings.',
  },
  {
    id: 'bedrock',
    title: 'Separate Amazon Bedrock API key',
    help: 'Use a dedicated Bedrock API key and AWS region for Titan, Cohere, or Nova embedding models.',
  },
  {
    id: 'local',
    title: 'Separate local embedding endpoint',
    help: 'Ollama, vLLM, or LM Studio (e.g. nomic-embed-text, bge-m3): embeddings stay on your machine.',
  },
]

const CRED_FIELDS: Record<CredSource, string[]> = {
  existing: [],
  openai: ['RAG_EMBEDDING_BASE_URL', 'RAG_EMBEDDING_API_KEY'],
  bedrock: ['RAG_EMBEDDING_BEDROCK_API_KEY', 'RAG_EMBEDDING_AWS_REGION'],
  local: ['RAG_EMBEDDING_BASE_URL', 'RAG_EMBEDDING_API_KEY'],
}

const BEDROCK_ADVANCED = ['RAG_EMBEDDING_BEDROCK_ENDPOINT', 'RAG_EMBEDDING_BEDROCK_CONTROL_ENDPOINT']

function storedOrEdited(byName: Record<string, ProjectSetting>, edits: Edits, name: string): string | null {
  if (name in edits) return edits[name]
  const s = byName[name]
  return s?.set ? (s.value ?? '•') : null
}

/** Settings → Search & RAG: toggle Raw text vs Hybrid RAG, configure embedding
 *  credentials (or reuse existing), pick strictly from embedding models, and
 *  monitor background conversion jobs while scheduled agent runs are locked. */
export default function SearchRagSettings({ project }: { project: string }) {
  const client = useQueryClient()
  const [edits, setEdits] = useState<Edits>({})
  const [message, setMessage] = useState<string | null>(null)
  const [convertError, setConvertError] = useState<string | null>(null)
  const [busy, setBusy] = useState(false)

  const settingsQ = useQuery({
    queryKey: ['project-settings', project],
    queryFn: async (): Promise<SettingsBody> => {
      const res = await apiFetch(`/api/v1/projects/${project}/settings`)
      if (!res.ok) throw new Error(await problemOf(res))
      return res.json()
    },
    retry: false,
  })

  const ragQ = useQuery({
    queryKey: ['project-rag', project],
    queryFn: async (): Promise<RagStatus> => {
      const res = await apiFetch(`/api/v1/projects/${project}/rag`)
      if (!res.ok) throw new Error(await problemOf(res))
      return res.json()
    },
    refetchInterval: (q) => (q.state.data?.converting ? 2000 : false),
    retry: false,
  })

  const modelsQ = useQuery({
    queryKey: ['rag-model-list', project],
    queryFn: async (): Promise<RagModelList> => {
      const res = await apiFetch(`/api/v1/projects/${project}/rag/models`, {
        method: 'POST',
        body: '{}',
      })
      if (!res.ok) throw new Error(await problemOf(res))
      return res.json()
    },
    enabled: !!ragQ.data && (!!ragQ.data.config.provider || ragQ.data.config.ready),
    retry: false,
    staleTime: 5 * 60_000,
  })

  const convert = useMutation({
    mutationFn: async (req: { target_mode: 'rag' | 'raw'; rebuild?: boolean }) => {
      setConvertError(null)
      const res = await apiFetch(`/api/v1/projects/${project}/rag/convert`, {
        method: 'POST',
        body: JSON.stringify(req),
      })
      if (!res.ok) throw new Error(await problemOf(res))
      return res.json()
    },
    onSuccess: async () => {
      await client.invalidateQueries({ queryKey: ['project-rag', project] })
      await client.invalidateQueries({ queryKey: ['schedule', project] })
      await client.invalidateQueries({ queryKey: ['agent-runs', project] })
    },
    onError: (e: Error) => setConvertError(e.message),
  })

  if (settingsQ.isPending || ragQ.isPending) return <p className="muted small">Loading search &amp; RAG settings…</p>
  if (settingsQ.isError)
    return (
      <p className="alert" role="alert">
        {String(settingsQ.error.message)}
      </p>
    )
  if (ragQ.isError)
    return (
      <p className="alert" role="alert">
        {String(ragQ.error.message)}
      </p>
    )

  const settingsBody = settingsQ.data
  const rag = ragQ.data
  const local = settingsBody.source === 'local_project'
  const editable = settingsBody.editable && !rag.converting
  const byName = Object.fromEntries(settingsBody.settings.map((s) => [s.name, s])) as Record<string, ProjectSetting>
  const changed = Object.keys(edits).length

  const credRaw = storedOrEdited(byName, edits, 'RAG_EMBEDDING_CREDENTIAL_SOURCE') ?? 'existing'
  const credSource: CredSource =
    credRaw === 'openai' || credRaw === 'bedrock' || credRaw === 'local' ? credRaw : 'existing'

  const modelSetting = byName.RAG_EMBEDDING_MODEL
  const storedModel = modelSetting?.set ? (modelSetting.value ?? '') : ''
  const selectedModel = modelSetting && modelSetting.name in edits ? (edits[modelSetting.name] ?? '') : storedModel
  const embeddingModels = modelsQ.data?.ok ? modelsQ.data.models : []

  const selectCredSource = (nextSource: CredSource) => {
    const next: Edits = { ...edits }
    const s = byName.RAG_EMBEDDING_CREDENTIAL_SOURCE
    if (s) {
      if (nextSource === 'existing') {
        if (s.set) next[s.name] = null
        else delete next[s.name]
      } else if (s.set && s.value === nextSource) {
        delete next[s.name]
      } else {
        next[s.name] = nextSource
      }
    }
    setEdits(next)
  }

  async function saveSettings() {
    setBusy(true)
    setMessage(null)
    try {
      const res = await apiFetch(`/api/v1/projects/${project}/settings`, {
        method: 'PUT',
        body: JSON.stringify({ settings: edits }),
      })
      if (!res.ok) {
        setMessage(await problemOf(res))
        return
      }
      setEdits({})
      setMessage('Embedding settings saved.')
      await client.invalidateQueries({ queryKey: ['project-settings', project] })
      await client.invalidateQueries({ queryKey: ['project-rag', project] })
      await client.invalidateQueries({ queryKey: ['rag-model-list', project] })
    } catch (e) {
      setMessage(e instanceof Error ? e.message : String(e))
    } finally {
      setBusy(false)
    }
  }

  const pct =
    rag.total_items > 0 ? Math.min(100, Math.round((rag.processed_items / rag.total_items) * 100)) : rag.converting ? 0 : 100

  const advancedNames = [
    'RAG_EMBEDDING_DIMENSIONS',
    'RAG_EMBEDDING_PRICE_INPUT_PER_MTOK',
    ...(credSource === 'bedrock' ? BEDROCK_ADVANCED : []),
  ].filter((n) => byName[n])

  return (
    <div className="stack" data-testid="search-rag-settings">
      <p className="hint">
        Choose between <strong>Raw text search</strong> (PostgreSQL full-text search) and{' '}
        <strong>Hybrid RAG</strong> (full-text search fused with semantic vector embeddings via Reciprocal Rank
        Fusion). Canonical truth always stays in the SQL ledger; embeddings are a rebuildable projection.
      </p>

      {/* Current search mode & Raw <-> RAG conversion card */}
      <section className="card" aria-label="Search and RAG mode">
        <div className="card-body stack">
          <div className="row" style={{ justifyContent: 'space-between', alignItems: 'center', flexWrap: 'wrap' }}>
            <div>
              <h3 className="card-title">Search layer</h3>
              <p className="hint" style={{ marginTop: '0.2rem' }}>
                {rag.mode === 'rag'
                  ? 'Hybrid RAG combines exact keyword matching with semantic embedding similarity.'
                  : 'Raw text search uses PostgreSQL full-text search with zero embedding API calls.'}
              </p>
            </div>
            <span
              className={`pill ${rag.converting ? 'warn' : rag.mode === 'rag' ? 'ok' : ''}`}
              data-testid="rag-mode-badge"
            >
              {rag.status === 'converting_to_rag'
                ? 'Converting to Hybrid RAG…'
                : rag.status === 'converting_to_raw'
                  ? 'Converting to Raw text…'
                  : rag.mode === 'rag'
                    ? 'Hybrid RAG active'
                    : 'Raw text'}
            </span>
          </div>

          {rag.scheduled_runs_locked && (
            <p className="callout warn" role="status" data-testid="rag-lock-banner">
              <span>
                <strong>Scheduled agent runs are locked</strong> while conversion runs so references and memory do not
                change mid-index.
                {rag.lock_reason ? ` ${rag.lock_reason}` : ''}
              </span>
            </p>
          )}

          {rag.converting && (
            <div className="stack" data-testid="rag-conversion-progress">
              <div
                style={{
                  height: '8px',
                  borderRadius: '999px',
                  background: 'var(--border, #e5e7eb)',
                  overflow: 'hidden',
                }}
              >
                <div
                  style={{
                    width: `${pct}%`,
                    height: '100%',
                    background: 'var(--accent, #2563eb)',
                    transition: 'width 0.3s ease',
                  }}
                />
              </div>
              <span className="hint small">
                {rag.detail || 'Working…'}
                {rag.total_items > 0 ? ` (${rag.processed_items}/${rag.total_items}, ${pct}%)` : ''}
              </span>
            </div>
          )}

          {rag.status === 'failed' && rag.error && (
            <p className="alert" role="alert" data-testid="rag-conversion-error">
              Last conversion failed: {rag.error}
            </p>
          )}

          {convertError && (
            <p className="alert" role="alert">
              {convertError}
            </p>
          )}

          <div className="row" style={{ gap: '1.25rem', flexWrap: 'wrap' }}>
            <span className="small muted">
              References indexed: <strong>{rag.counts.reference_embeddings}</strong> / {rag.counts.total_references}
            </span>
            <span className="small muted">
              Memory statements indexed: <strong>{rag.counts.claim_embeddings}</strong> / {rag.counts.total_claims}
            </span>
            {rag.embedding_model && (
              <span className="small muted">
                Active index: <strong>{rag.embedding_model}</strong>
                {rag.embedding_dim ? ` (${rag.embedding_dim}d)` : ''}
              </span>
            )}
          </div>

          {rag.needs_reindex && !rag.converting && (
            <p className="callout info" role="status">
              <span>
                Your selected embedding model (<strong>{rag.config.model}</strong>) differs from the currently indexed
                model (<strong>{rag.embedding_model}</strong>). Re-index to rebuild embeddings with the new model.
              </span>
            </p>
          )}

          {settingsBody.editable && (
            <div className="row" style={{ gap: '0.6rem', flexWrap: 'wrap' }}>
              {rag.mode === 'raw' ? (
                <button
                  type="button"
                  className="btn btn-primary"
                  data-testid="convert-to-rag"
                  disabled={rag.converting || convert.isPending || !rag.config.ready || changed > 0}
                  title={
                    changed > 0
                      ? 'Save your embedding settings first'
                      : !rag.config.ready
                        ? (rag.config.problem ?? 'Configure an embedding model first')
                        : 'Start background conversion from raw text to Hybrid RAG'
                  }
                  onClick={() => convert.mutate({ target_mode: 'rag' })}
                >
                  Convert to Hybrid RAG
                </button>
              ) : (
                <>
                  <button
                    type="button"
                    className="btn"
                    data-testid="convert-to-raw"
                    disabled={rag.converting || convert.isPending}
                    onClick={() => convert.mutate({ target_mode: 'raw' })}
                  >
                    Convert back to Raw text
                  </button>
                  <button
                    type="button"
                    className="btn btn-ghost"
                    data-testid="reindex-rag"
                    disabled={rag.converting || convert.isPending || !rag.config.ready || changed > 0}
                    title={changed > 0 ? 'Save your embedding settings first' : 'Rebuild RAG embeddings'}
                    onClick={() => convert.mutate({ target_mode: 'rag', rebuild: true })}
                  >
                    {rag.needs_reindex ? 'Re-index with new model' : 'Re-index RAG'}
                  </button>
                </>
              )}
              {rag.mode === 'raw' && !rag.config.ready && rag.config.problem && (
                <span className="hint small">{rag.config.problem}</span>
              )}
              {changed > 0 && <span className="hint small">Save your embedding settings before converting.</span>}
            </div>
          )}
        </div>
      </section>

      {/* Embedding credentials & strictly-filtered embedding model selector */}
      <section className="card" aria-label="Embedding model configuration">
        <div className="card-body stack">
          <h3 className="card-title">Embedding model &amp; credentials</h3>
          <fieldset className="field model-source" data-testid="rag-credential-source" disabled={!editable}>
            <legend className="label">Where embedding credentials come from</legend>
            <div className="choice-cards">
              {CRED_SOURCES.map((o) => (
                <label key={o.id} className={`choice-card${credSource === o.id ? ' selected' : ''}`}>
                  <input
                    type="radio"
                    name={`rag-cred-source-${project}`}
                    checked={credSource === o.id}
                    onChange={() => selectCredSource(o.id)}
                  />
                  <span>
                    <span className="choice-title">{o.title}</span>
                    <span className="hint">{o.help}</span>
                  </span>
                </label>
              ))}
            </div>
          </fieldset>

          {CRED_FIELDS[credSource]
            .filter((n) => byName[n])
            .map((n) => (
              <SettingRow
                key={n}
                s={byName[n]}
                edits={edits}
                setEdits={setEdits}
                editable={editable}
                local={local}
              />
            ))}

          {modelSetting && (
            <div className="field" data-testid="setting-RAG_EMBEDDING_MODEL">
              <span className="label">
                {modelSetting.label}
                {modelSetting.set && edits[modelSetting.name] !== null && local && (
                  <span className="pill ok">this project</span>
                )}
              </span>
              <ModelSelect
                models={embeddingModels}
                loading={modelsQ.isLoading}
                value={selectedModel}
                allowCustom
                disabled={!editable}
                label="Embedding model"
                empty={{ name: 'Choose an embedding model' }}
                onChange={(id) => {
                  const next = { ...edits }
                  if (id === storedModel) delete next[modelSetting.name]
                  else if (id === '') {
                    if (modelSetting.set) next[modelSetting.name] = null
                    else delete next[modelSetting.name]
                  } else next[modelSetting.name] = id
                  setEdits(next)
                }}
              />
              <span className="hint">
                Only embedding models from the selected provider are listed (chat and text-generation models are
                filtered out).
              </span>
            </div>
          )}

          <div className="row model-list-status">
            {modelsQ.isFetching && <span className="hint small">Reading embedding models from the provider…</span>}
            {!modelsQ.isFetching && modelsQ.data?.ok && (
              <span className="hint small" data-testid="rag-model-test-result">
                {modelsQ.data.models.length} embedding{' '}
                {modelsQ.data.models.length === 1 ? 'model' : 'models'} from {modelsQ.data.provider}
                {modelsQ.data.model_listed === false && modelsQ.data.model
                  ? ` — “${modelsQ.data.model}” is not on the provider’s embedding list.`
                  : '.'}
                {changed > 0 ? ' Save to list embedding models for your updated credentials.' : ''}
              </span>
            )}
            {!modelsQ.isFetching && modelsQ.data && !modelsQ.data.ok && (
              <span className="alert small" role="alert">
                {modelsQ.data.problem}
              </span>
            )}
            {!modelsQ.isFetching && modelsQ.isError && (
              <span className="alert small" role="alert">
                {(modelsQ.error as Error).message}
              </span>
            )}
            <button
              type="button"
              className="btn btn-ghost btn-sm"
              data-testid="rag-model-test"
              disabled={changed > 0 || modelsQ.isFetching}
              title={changed > 0 ? 'Save first: checks saved credentials' : 'Fetch embedding models from the provider'}
              onClick={() => void modelsQ.refetch()}
            >
              Load embedding models
            </button>
          </div>

          {advancedNames.length > 0 && (
            <details className="settings-advanced">
              <summary>
                Advanced embedding options <span className="faint small">({advancedNames.length})</span>
              </summary>
              <div className="stack">
                {advancedNames.map((n) => (
                  <SettingRow
                    key={n}
                    s={byName[n]}
                    edits={edits}
                    setEdits={setEdits}
                    editable={editable}
                    local={local}
                  />
                ))}
              </div>
            </details>
          )}

          {settingsBody.editable && (
            <div className={`row settings-save${changed > 0 ? ' dirty' : ''}`}>
              {changed > 0 && (
                <span className="settings-save-what">
                  {changed} unsaved {changed === 1 ? 'change' : 'changes'}
                </span>
              )}
              <button
                type="button"
                className="btn btn-primary"
                disabled={changed === 0 || busy || rag.converting}
                onClick={saveSettings}
                data-testid="save-rag-settings"
              >
                Save {changed > 0 ? `(${changed})` : ''}
              </button>
              {changed > 0 && (
                <button type="button" className="btn btn-ghost" onClick={() => setEdits({})}>
                  Discard
                </button>
              )}
              {message && (
                <span className="hint" role="status">
                  {message}
                </span>
              )}
            </div>
          )}
        </div>
      </section>

      {rag.jobs.length > 0 && (
        <section className="card" aria-label="RAG conversion history">
          <div className="card-body stack">
            <h3 className="card-title">Recent conversions</h3>
            <ul className="stack" style={{ listStyle: 'none', padding: 0, margin: 0 }}>
              {rag.jobs.map((j) => (
                <li
                  key={j.id}
                  className="row"
                  style={{
                    justifyContent: 'space-between',
                    alignItems: 'baseline',
                    borderTop: '1px solid var(--border, #e5e7eb)',
                    paddingTop: '0.5rem',
                    flexWrap: 'wrap',
                  }}
                >
                  <span className="small">
                    <strong>{j.direction === 'to_rag' ? 'Raw → Hybrid RAG' : 'Hybrid RAG → Raw'}</strong>
                    {j.embedding_model ? ` · ${j.embedding_model}` : ''}
                    {j.embedding_dim ? ` (${j.embedding_dim}d)` : ''}
                    {j.detail ? ` — ${j.detail}` : ''}
                  </span>
                  <span className={`pill ${j.status === 'done' ? 'ok' : j.status === 'failed' ? 'warn' : ''}`}>
                    {j.status}
                  </span>
                </li>
              ))}
            </ul>
          </div>
        </section>
      )}
    </div>
  )
}
