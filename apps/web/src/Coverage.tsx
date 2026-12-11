// SPDX-License-Identifier: Apache-2.0
import { useQuery } from '@tanstack/react-query'
import { apiFetch } from './session'
import { providerName } from './sources'

/**
 * Coverage: each link and watched place with
 * when the agent last read something in it, its last failed read, or
 * "never read"; and what memory updates cost, from the usage figures.
 */

interface PlaceRead {
  id: string
  provider: string
  label: string
  url: string
  state: 'ok' | 'failing' | 'never_read'
  last_ok_at: string | null
  last_error: string | null
  last_error_at: string | null
  reads_ok: number
  reads_failed: number
  check_every_days?: number
}

/** Searches that named no place and could not be put in one link. */
interface UnplacedRead {
  id: string
  provider: string | null
  state: PlaceRead['state']
  last_ok_at: string | null
  last_error: string | null
  last_error_at: string | null
  reads_ok: number
  reads_failed: number
}

interface CoverageBody {
  links: PlaceRead[]
  watched: PlaceRead[]
  unplaced?: UnplacedRead[]
  memory_updates: {
    days: number
    count: number
    input_tokens: number
    output_tokens: number
    cost_usd: number | null
    last_at: string | null
    note: string
  }
}

function when(t: string | null): string {
  if (!t) return '—'
  const d = new Date(t)
  return Number.isNaN(d.getTime()) ? t : d.toLocaleString()
}

const PILL: Record<PlaceRead['state'], string> = { ok: 'ok', failing: 'unavailable', never_read: 'degraded' }

/** A place's name with its system, said once: "GitHub repository acme/api",
 *  not "GitHub · GitHub repository acme/api". */
export function placeTitle(provider: string, label: string): string {
  const name = providerName(provider)
  return label.toLowerCase().startsWith(name.toLowerCase()) ? label : `${name} · ${label}`
}

function Row({ p }: { p: PlaceRead }) {
  return (
    <li className="receipt" data-testid={`coverage-${p.id}`}>
      <div className="receipt-head">
        <div className="receipt-title">
          <span>{placeTitle(p.provider, p.label)}</span>
        </div>
        <span className={`pill ${PILL[p.state]}`}>
          <span className="dot" />
          {p.state === 'never_read' ? 'never read' : p.state === 'failing' ? 'failing' : 'read'}
        </span>
      </div>
      <p className="small muted" style={{ margin: '0.25rem 0 0' }}>
        {p.state === 'never_read'
          ? 'never read by the agent yet'
          : `last read ${when(p.last_ok_at)}${p.reads_ok ? ` · ${p.reads_ok} run${p.reads_ok === 1 ? '' : 's'} read it` : ''}`}
        {p.check_every_days ? ` · looked at every ${p.check_every_days} days` : ''}
      </p>
      {p.last_error && (
        <p className="small" style={{ margin: '0.25rem 0 0' }}>
          Last failed {when(p.last_error_at)}: <code className="mono">{p.last_error}</code>
        </p>
      )}
    </li>
  )
}

export default function Coverage({ projectId }: { projectId: string }) {
  const q = useQuery({
    queryKey: ['coverage', projectId],
    queryFn: async (): Promise<CoverageBody> => {
      const res = await apiFetch(`/api/v1/projects/${projectId}/coverage`)
      const body = await res.json().catch(() => ({}))
      if (!res.ok) throw new Error(body.detail || body.error || `coverage: ${res.status}`)
      return body as CoverageBody
    },
    retry: false,
  })
  if (q.isPending) return <p className="muted small">Loading coverage…</p>
  if (q.isError)
    return (
      <div role="alert" className="alert">
        {(q.error as Error).message}
      </div>
    )
  const c = q.data
  const m = c.memory_updates
  // Only the failing ones: a later search that worked cleared the rest.
  const unplaced = (c.unplaced ?? []).filter((u) => u.state === 'failing')
  return (
    <div className="stack">
      <section className="card" aria-label="Links">
        <div className="card-header">
          <div>
            <h3 className="card-title">Links</h3>
            <p className="card-sub">What you linked, and how the agent's runs read it.</p>
          </div>
        </div>
        <div className="card-body tight">
          {c.links.length === 0 && <p className="empty">No links yet.</p>}
          <ul style={{ listStyle: 'none', padding: 0, margin: 0 }}>
            {c.links.map((p) => (
              <Row key={p.id} p={p} />
            ))}
          </ul>
        </div>
      </section>
      <section className="card" aria-label="Watched places">
        <div className="card-header">
          <div>
            <h3 className="card-title">Places the agent watches</h3>
            <p className="card-sub">Found by the agent outside your links (Found and watched).</p>
          </div>
        </div>
        <div className="card-body tight">
          {c.watched.length === 0 && <p className="empty">The agent watches no place of its own.</p>}
          <ul style={{ listStyle: 'none', padding: 0, margin: 0 }}>
            {c.watched.map((p) => (
              <Row key={p.id} p={p} />
            ))}
          </ul>
        </div>
      </section>
      {unplaced.length > 0 && (
        <section className="card" aria-label="Searches not tied to a place">
          <div className="card-header">
            <div>
              <h3 className="card-title">Searches not tied to a place</h3>
              <p className="card-sub">
                Searches the agent ran that failed and could have been in more than one place.
              </p>
            </div>
          </div>
          <div className="card-body tight">
            <ul style={{ listStyle: 'none', padding: 0, margin: 0 }}>
              {unplaced.map((u) => (
                <li key={u.id} className="receipt" data-testid={`coverage-unplaced-${u.id}`}>
                  <div className="receipt-head">
                    <div className="receipt-title">
                      <span>{u.provider ? providerName(u.provider) : 'A source'} search</span>
                    </div>
                    <span className="pill unavailable">
                      <span className="dot" />
                      failing
                    </span>
                  </div>
                  <p className="small" style={{ margin: '0.25rem 0 0' }}>
                    Last failed {when(u.last_error_at)}: <code className="mono">{u.last_error}</code>
                  </p>
                </li>
              ))}
            </ul>
          </div>
        </section>
      )}
      <section className="card" aria-label="Memory updates">
        <div className="card-header">
          <h3 className="card-title">Memory updates</h3>
        </div>
        <div className="card-body">
          <p className="small" data-testid="coverage-memory-cost">
            {m.count} memory update{m.count === 1 ? '' : 's'} after a Submit in the last {m.days} days ·{' '}
            {(m.input_tokens + m.output_tokens).toLocaleString()} tokens ·{' '}
            {m.cost_usd === null ? 'cost unknown' : `$${m.cost_usd.toFixed(2)}`}
            {m.last_at ? ` · last ${when(m.last_at)}` : ''}
          </p>
          <p className="faint small">{m.note}</p>
        </div>
      </section>
    </div>
  )
}
