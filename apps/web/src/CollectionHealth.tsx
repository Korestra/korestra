// SPDX-License-Identifier: Apache-2.0
import { useQuery } from '@tanstack/react-query'
import { apiFetch } from './session'
import { providerName } from './sources'

type Status = 'ok' | 'degraded' | 'unknown'

interface SourceHealthRow {
  provider: string
  account: string
  kind: string
  credentials: string
  status: Status
  last_job_state: string | null
  last_success_at: string | null
  last_error: string | null
  last_status_change_at: string | null
  checkpoint: string | null
  next_run_at: string | null
  site: string | null
  retention_gap: boolean
}

interface CollectionHealth {
  generated_at: string
  status: Status
  total_sources: number
  ok_sources: number
  degraded_sources: number
  unknown_sources: number
  real_sources: number
  fixture_sources: number
  jobs_succeeded: number
  jobs_failed: number
  jobs_active: number
  digest: string
  sources: SourceHealthRow[]
}

type Probe =
  | { kind: 'ok'; data: CollectionHealth }
  | { kind: 'unconfigured'; message: string }
  | { kind: 'unreachable' }

async function fetchCollectionHealth(): Promise<Probe> {
  try {
    const res = await apiFetch('/api/v1/collection/health')
    if (res.status === 503) {
      const body = await res.json().catch(() => ({}))
      return { kind: 'unconfigured', message: body.error || 'no collection database configured' }
    }
    if (!res.ok) return { kind: 'unreachable' }
    const body = await res.json()
    // Guard against a malformed/partial body: without the required aggregate
    // fields we cannot honestly render health, so report unreachable rather
    // than crashing on `sources.length`.
    if (!body || !Array.isArray(body.sources) || typeof body.digest !== 'string') {
      return { kind: 'unreachable' }
    }
    return { kind: 'ok', data: body as CollectionHealth }
  } catch {
    return { kind: 'unreachable' }
  }
}

export function CollectionHealthPanel() {
  const q = useQuery({
    queryKey: ['collection-health'],
    queryFn: fetchCollectionHealth,
    retry: false,
  })

  if (q.isPending)
    return (
      <section className="card">
        <div className="card-body tight">
          <p className="muted small" aria-busy="true">
            Checking collection health…
          </p>
        </div>
      </section>
    )

  if (q.isError || !q.data)
    return (
      <section className="card">
        <div className="card-body tight">
          <p role="status" className="muted small" data-testid="collection-unreachable">
            Collection health unreachable — the local service may still be starting.
          </p>
        </div>
      </section>
    )

  if (q.data.kind === 'unconfigured')
    return (
      <section className="card">
        <div className="card-body tight">
          <div className="notice" data-testid="collection-unconfigured">
            <strong>Collection ledger not configured.</strong> {q.data.message}
          </div>
        </div>
      </section>
    )

  if (q.data.kind === 'unreachable')
    return (
      <section className="card">
        <div className="card-body tight">
          <p role="status" className="muted small" data-testid="collection-unreachable">
            Collection health unreachable — the local service may still be starting.
          </p>
        </div>
      </section>
    )

  const h = q.data.data
  const plural = (n: number, one: string) => `${n} ${one}${n === 1 ? '' : 's'}`
  return (
    <section className="card" aria-label="Sources" data-testid="collection-panel">
      <div className="card-header">
        <div>
          <h2 className="card-title">Sources</h2>
          <p className="card-sub" data-testid="collection-digest">
            {h.total_sources === 0
              ? 'No sources yet.'
              : `${plural(h.total_sources, 'source')}: ${h.ok_sources} working${
                  h.degraded_sources > 0 ? `, ${h.degraded_sources} ${h.degraded_sources === 1 ? "needs" : "need"} attention` : ''
                }${h.unknown_sources > 0 ? `, ${h.unknown_sources} not read yet` : ''}.`}
          </p>
        </div>
        <span className={`pill ${h.status}`} data-testid="collection-status">
          <span className="dot" />
          {STATUS_WORDS[h.status] ?? h.status}
        </span>
      </div>
      <div className="card-body tight">
        {h.sources.length === 0 && (
          <div className="empty" data-testid="collection-empty">
            No sources yet. Add links to a project on Sources.
          </div>
        )}
        {h.sources.map((s) => (
          <div
            key={`${s.provider}-${s.account}`}
            className="receipt"
            data-testid={`source-${s.provider}-${s.account}`}
          >
            <div className="receipt-head">
              <div className="receipt-title">
                <span>
                  {providerName(s.provider)}
                  {s.account && s.account !== s.provider ? ` · ${s.account}` : ''}
                </span>
                {!['connected', 'environment', 'built_in'].includes(s.credentials) && (
                  <span className="badge warn" title="Connect it on Connectors">
                    {s.credentials.replace(/_/g, ' ')}
                  </span>
                )}
                {s.retention_gap && (
                  <span
                    className="badge danger"
                    data-testid={`retention-${s.provider}`}
                    title="Some of its history could no longer be read"
                  >
                    history gap
                  </span>
                )}
              </div>
              <span className={`pill ${s.status}`}>
                <span className="dot" />
                {STATUS_WORDS[s.status] ?? s.status}
              </span>
            </div>
            {s.last_error && (
              <p className="small" style={{ marginBottom: 0, color: 'var(--danger)' }}>
                {s.last_error}{' '}
                <span className="faint">— the Activity page explains it and says what to do.</span>
              </p>
            )}
          </div>
        ))}
      </div>
    </section>
  )
}

const STATUS_WORDS: Record<string, string> = {
  ok: 'working',
  degraded: 'needs attention',
  unknown: 'not read yet',
}
