// SPDX-License-Identifier: Apache-2.0
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { apiFetch } from './session'
import { useSelectedProject } from './ProjectPicker'
import { providerName } from './sources'
import { text } from './registry'

/**
 * The morning brief: what changed in this
 * project since you last read its brief, or in the last 24 hours. Read from
 * the ledger: no model is used.
 */

interface Explained {
  what: string
  fix: string
}
interface BriefStatement {
  claim_id: string
  statement: string
  kind: string
  at: string
  how?: 'withdrawn' | 'replaced'
}
export interface BriefBody {
  project_id: string
  generated_at: string
  since: string
  since_kind: 'last_brief' | '24h' | 'hours'
  sources: { source_id: string; provider: string; name: string; new_items: number; last_item_at: string | null }[]
  added: BriefStatement[]
  added_total: number
  withdrawn: BriefStatement[]
  conflicts: { proposal_id: string; title: string; raised_at: string; left_open: boolean }[]
  watched_not_read: {
    id: string
    provider: string
    label: string
    url: string
    last_read_at: string | null
    check_every_days: number
    state: 'never_read' | 'overdue'
  }[]
  errors: { what: string; at: string; error: string; explained: Explained }[]
  model_used: boolean
}

function when(t: string | null): string {
  if (!t) return '—'
  const d = new Date(t)
  return Number.isNaN(d.getTime()) ? t : d.toLocaleString()
}

export async function fetchBrief(project: string): Promise<BriefBody> {
  const res = await apiFetch(`/api/v1/projects/${project}/brief`)
  const body = await res.json().catch(() => ({}))
  if (!res.ok) throw new Error(body.detail || body.error || `brief: ${res.status}`)
  // Lists an older or partial answer leaves out count as empty.
  return {
    sources: [],
    added: [],
    added_total: 0,
    withdrawn: [],
    conflicts: [],
    watched_not_read: [],
    errors: [],
    ...body,
  } as BriefBody
}

function sinceText(b: BriefBody): string {
  if (b.since_kind === 'last_brief') return `Since your last brief (${when(b.since)})`
  if (b.since_kind === '24h') return `In the last 24 hours (since ${when(b.since)})`
  return `Since ${when(b.since)}`
}

/** The brief; `embedded` leaves out the page title (Home shows it under "What changed"). */
export default function Brief({ embedded = false }: { embedded?: boolean }) {
  const project = useSelectedProject()
  const client = useQueryClient()
  const q = useQuery({
    queryKey: ['brief', project],
    queryFn: () => fetchBrief(project as string),
    enabled: !!project,
    retry: false,
  })
  const seen = useMutation({
    mutationFn: async (at: string) => {
      const res = await apiFetch(`/api/v1/projects/${project}/brief/seen`, {
        method: 'POST',
        headers: { 'content-type': 'application/json' },
        body: JSON.stringify({ at }),
      })
      if (!res.ok) throw new Error(`brief: ${res.status}`)
    },
    onSuccess: () => client.invalidateQueries({ queryKey: ['brief', project] }),
  })
  const b = q.data
  const quiet =
    b &&
    !b.sources.length &&
    !b.added.length &&
    !b.withdrawn.length &&
    !b.conflicts.length &&
    !b.watched_not_read.length &&
    !b.errors.length
  return (
    <>
      {!embedded && (
        <div className="page-head">
          <div>
            <h2 className="page-title">Brief</h2>
            <p className="page-sub">What changed in this project, from the ledger. No model was used to write it.</p>
          </div>
        </div>
      )}
      {!project && <p className="empty">{text('no-project', 'Set the project up first.')}</p>}
      {q.isError && (
        <div role="alert" className="alert">
          {(q.error as Error).message}
        </div>
      )}
      {q.isPending && project && <p className="muted small">Loading the brief…</p>}
      {b && (
        <>
          <div className="row" style={{ justifyContent: 'space-between', alignItems: 'center', marginBottom: '1rem' }}>
            <p className="small muted" data-testid="brief-since" style={{ margin: 0 }}>
              {sinceText(b)}
            </p>
            <button
              type="button"
              className="btn btn-sm"
              disabled={seen.isPending}
              onClick={() => seen.mutate(b.generated_at)}
            >
              Mark as read
            </button>
          </div>
          {seen.isError && (
            <div role="alert" className="alert">
              {(seen.error as Error).message}
            </div>
          )}
          {quiet && (
            <p className="empty" data-testid="brief-quiet">
              Nothing changed. Sources, memory, conflicts and the agent were quiet.
            </p>
          )}

          {(b.added.length > 0 || b.withdrawn.length > 0) && (
            <section className="card" aria-label="Memory">
              <div className="card-header">
                <div>
                  <h2 className="card-title">Memory</h2>
                  <p className="card-sub">Statements published and taken out.</p>
                </div>
              </div>
              <div className="card-body tight">
                {b.added.length > 0 && (
                  <div data-testid="brief-added">
                    <p className="small" style={{ fontWeight: 600 }}>
                      Added ({b.added_total})
                    </p>
                    <ul className="small">
                      {b.added.map((s) => (
                        <li key={s.claim_id}>
                          {s.statement} <span className="faint">{when(s.at)}</span>
                        </li>
                      ))}
                    </ul>
                    {b.added_total > b.added.length && (
                      <p className="faint small">and {b.added_total - b.added.length} more on Memory.</p>
                    )}
                  </div>
                )}
                {b.withdrawn.length > 0 && (
                  <div data-testid="brief-withdrawn">
                    <p className="small" style={{ fontWeight: 600 }}>
                      Taken out ({b.withdrawn.length})
                    </p>
                    <ul className="small">
                      {b.withdrawn.map((s) => (
                        <li key={s.claim_id}>
                          <s>{s.statement}</s> <span className="badge">{s.how ?? 'withdrawn'}</span>{' '}
                          <span className="faint">{when(s.at)}</span>
                        </li>
                      ))}
                    </ul>
                  </div>
                )}
              </div>
            </section>
          )}

          {b.conflicts.length > 0 && (
            <section className="card" aria-label="Conflicts" data-testid="brief-conflicts">
              <div className="card-header">
                <div>
                  <h2 className="card-title">Conflicts waiting for you ({b.conflicts.length})</h2>
                  <p className="card-sub">
                    Answer them in the <a href={`/inbox?project=${encodeURIComponent(project ?? '')}`}>Inbox</a>.
                  </p>
                </div>
              </div>
              <div className="card-body tight">
                <ul className="small">
                  {b.conflicts.map((c) => (
                    <li key={c.proposal_id}>
                      {c.title} <span className="faint">raised {when(c.raised_at)}</span>
                      {c.left_open && <span className="badge"> left open</span>}
                    </li>
                  ))}
                </ul>
              </div>
            </section>
          )}

          {b.sources.length > 0 && (
            <section className="card" aria-label="Sources that changed" data-testid="brief-sources">
              <div className="card-header">
                <div>
                  <h2 className="card-title">Sources that changed</h2>
                  <p className="card-sub">Items recorded from each source in this period.</p>
                </div>
              </div>
              <div className="card-body tight">
                <ul className="small">
                  {b.sources.map((s) => (
                    <li key={s.source_id}>
                      {providerName(s.provider)} · {s.name.replace(new RegExp(`^${s.provider}:\\s*`, 'i'), '')} —{' '}
                      {s.new_items} new <span className="faint">latest {when(s.last_item_at)}</span>
                    </li>
                  ))}
                </ul>
              </div>
            </section>
          )}

          {b.watched_not_read.length > 0 && (
            <section className="card" aria-label="Watched places not read" data-testid="brief-watched">
              <div className="card-header">
                <div>
                  <h2 className="card-title">Watched places not read</h2>
                  <p className="card-sub">Places the agent watches that it never read, or has not read for longer than it meant to.</p>
                </div>
              </div>
              <div className="card-body tight">
                <ul className="small">
                  {b.watched_not_read.map((w) => (
                    <li key={w.id}>
                      {providerName(w.provider)} · {w.label}{' '}
                      <span className="faint">
                        {w.state === 'never_read'
                          ? 'never read'
                          : `last read ${when(w.last_read_at)} (every ${w.check_every_days} days)`}
                      </span>
                    </li>
                  ))}
                </ul>
              </div>
            </section>
          )}

          {b.errors.length > 0 && (
            <section className="card" aria-label="Errors" data-testid="brief-errors">
              <div className="card-header">
                <div>
                  <h2 className="card-title">What went wrong ({b.errors.length})</h2>
                  <p className="card-sub">Each with what to do, as on Activity.</p>
                </div>
              </div>
              <div className="card-body tight">
                {b.errors.map((e, i) => (
                  <div key={i} className="notice" style={{ marginBottom: '0.5rem' }}>
                    <strong>{e.what}</strong> <span className="faint">{when(e.at)}</span>
                    <br />
                    {e.explained.what} What to do: {e.explained.fix}
                    <details className="small" style={{ marginTop: '0.35rem' }}>
                      <summary>Exact error</summary>
                      <code className="mono">{e.error}</code>
                    </details>
                  </div>
                ))}
              </div>
            </section>
          )}
        </>
      )}
    </>
  )
}
