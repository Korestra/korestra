// SPDX-License-Identifier: Apache-2.0
import { useQuery } from '@tanstack/react-query'
import { apiFetch } from './session'
import { useSelectedProject } from './ProjectPicker'
import { usePaged } from './ui'
import { PRODUCT } from './product'
import { text } from './registry'

/**
 * "Where can I see what went wrong?".
 * Per source: what state it is in, in words; for a failure,
 * what happened and what to do. Every agent run, the last notification's
 * delivery, and the problems in the log file with where that file is.
 */

interface Explained {
  what: string
  fix: string
}

export interface SourceActivity {
  source_id: string
  provider: string
  name: string
  state:
    | 'not_read_yet'
    | 'kept'
    | 'reading'
    | 'more_to_come'
    | 'up_to_date'
    | 'retrying'
    | 'stopped'
    | 'no_login'
    | 'connector_off'
  summary: string
  last_started_at: string | null
  last_finished_at: string | null
  next_attempt_at: string | null
  attempts: number
  items_last_run: number | null
  items_total: number
  error: string | null
  explained: Explained | null
}

interface AgentRun {
  agent: string
  what: string
  scope: string
  provider: string | null
  started_at: string
  finished_at: string | null
  status: string
  ok: boolean
  explained: Explained | null
}

export interface ActivityBody {
  sources: SourceActivity[]
  runs: AgentRun[]
  notification_delivery: string | null
  log_file: string | null
  /** The program's name as it is run. */
  program?: string
  log_problems: string[]
  agent_log_file?: string | null
  agent_log?: string[]
}

const STATE_PILL: Record<SourceActivity['state'], string> = {
  not_read_yet: '',
  kept: 'ok',
  reading: 'ok',
  more_to_come: 'ok',
  up_to_date: 'ok',
  retrying: 'degraded',
  stopped: 'unavailable',
  // Cannot be read now.
  no_login: 'degraded',
  connector_off: 'degraded',
}

function when(t: string | null): string {
  if (!t) return '—'
  const d = new Date(t)
  return Number.isNaN(d.getTime()) ? t : d.toLocaleString()
}

async function fetchActivity(project: string): Promise<ActivityBody> {
  const res = await apiFetch(`/api/v1/projects/${project}/activity`)
  const body = await res.json().catch(() => ({}))
  if (!res.ok) throw new Error(body.error || `activity: ${res.status}`)
  return body as ActivityBody
}

export default function Activity() {
  const project = useSelectedProject()
  const q = useQuery({
    queryKey: ['activity', project],
    queryFn: () => fetchActivity(project as string),
    enabled: !!project,
    refetchInterval: 15_000,
    retry: false,
  })
  const a = q.data
  const runs = usePaged(a?.runs ?? [], 10)
  return (
    <>
      <div className="page-head">
        <h2 className="page-title">Activity</h2>
        <p className="page-sub">
          What ran, what is still reading, and what went wrong — with what to do about it.
        </p>
      </div>
      {!project && <p className="empty">{text('no-project', 'Set the project up first.')}</p>}
      {q.isError && (
        <div role="alert" className="alert">
          {(q.error as Error).message}
        </div>
      )}
      {q.isPending && project && <p className="muted small">Loading activity…</p>}
      {a && (
        <>
          <section className="card" aria-label="Sources">
            <div className="card-header">
              <div>
                <h2 className="card-title">Sources</h2>
                <p className="card-sub">
                  What the agent has kept from each connector — every link of it, and what it found
                  beyond them when looking everywhere — and from files, web pages and notes.
                </p>
              </div>
            </div>
            <div className="card-body tight">
              {a.sources.length === 0 && <div className="empty">No sources linked yet.</div>}
              {a.sources.map((s) => (
                <div key={s.source_id} className="receipt" data-testid={`activity-source-${s.provider}`}>
                  <div className="receipt-head">
                    <div className="receipt-title">
                      {/* The server names a connector's row by the connector: it
                          covers every link of it, not the first link. */}
                      <span>{s.name}</span>
                      {s.items_total > 0 && (
                        <span className="badge">
                          {s.items_total} kept
                        </span>
                      )}
                    </div>
                    <span className={`pill ${STATE_PILL[s.state]}`} data-testid={`activity-state-${s.provider}`}>
                      <span className="dot" />
                      {s.state.replace(/_/g, ' ')}
                    </span>
                  </div>
                  <p className="small" style={{ margin: '0.25rem 0' }}>
                    {s.summary}
                    {s.items_last_run !== null &&
                      s.state !== 'no_login' &&
                      s.state !== 'connector_off' &&
                      ` Last run read ${s.items_last_run} item${s.items_last_run === 1 ? '' : 's'}.`}
                  </p>
                  {(s.last_started_at || s.last_finished_at || s.next_attempt_at) && (
                    <div className="faint small">
                      {s.state === 'kept'
                        ? `last kept ${when(s.last_finished_at)}`
                        : `last read ${when(s.last_started_at ?? s.last_finished_at)}`}
                      {s.next_attempt_at ? ` · next attempt ${when(s.next_attempt_at)}` : ''}
                      {s.attempts > 1 ? ` · ${s.attempts} attempts` : ''}
                    </div>
                  )}
                  {s.explained && (
                    <div className="notice" style={{ marginTop: '0.5rem' }} data-testid={`activity-explained-${s.provider}`}>
                      <strong>{s.explained.what}</strong>
                      <br />
                      What to do: {s.explained.fix}
                      {s.error && (
                        <details className="small" style={{ marginTop: '0.35rem' }}>
                          <summary>Exact error</summary>
                          <code className="mono">{s.error}</code>
                        </details>
                      )}
                    </div>
                  )}
                </div>
              ))}
            </div>
          </section>

          <section className="card" aria-label="Agent runs">
            <div className="card-header">
              <div>
                <h2 className="card-title">Agent runs</h2>
                <p className="card-sub">
                  Collecting, searching for the project, proposing statements, rewriting the memory
                  document.
                </p>
              </div>
            </div>
            <div className="card-body tight">
              {a.runs.length === 0 && <div className="empty">Nothing has run yet.</div>}
              {a.notification_delivery && (
                <p className="small muted">Last notification: {a.notification_delivery}</p>
              )}
              <ul className="small" style={{ listStyle: 'none', padding: 0, margin: 0 }}>
                {runs.shown.map((r, i) => (
                  <li key={i} style={{ marginBottom: '0.4rem' }} data-testid="activity-run">
                    <span className={`badge ${r.ok ? 'ok' : 'danger'}`}>{r.ok ? 'ok' : 'failed'}</span>{' '}
                    <strong>{r.what}</strong>
                    {r.scope ? ` · ${r.scope}` : ''}{' '}
                    <span className="faint">{when(r.started_at)}</span>
                    {r.explained && (
                      <div className="faint">
                        {r.explained.what} What to do: {r.explained.fix}
                      </div>
                    )}
                  </li>
                ))}
              </ul>
              {runs.pager}
            </div>
          </section>

          {/* The log file is this machine's: local mode only. */}
          {a.log_file && (
          <section className="card" aria-label="Log">
            <div className="card-header">
              <div>
                <h2 className="card-title">Log</h2>
                <p className="card-sub" data-testid="activity-log-file">
                  The latest problems {PRODUCT} printed on this machine — all of it with{' '}
                  <code>{a.program ?? 'korestra'} logs --errors</code>.
                </p>
              </div>
            </div>
            <div className="card-body tight">
              {a.log_problems.length === 0 ? (
                <div className="empty">No problems in the log.</div>
              ) : (
                <pre className="mono small log-tail" data-testid="activity-log-problems">
                  {a.log_problems.join('\n')}
                </pre>
              )}
              {a.agent_log_file && (
                <>
                  <p className="small" data-testid="activity-agent-log-file">
                    What the agent is doing, step by step (follow it with <code>{a.program ?? 'korestra'} logs --agent -f</code>). A
                    run that has printed “run over” is finished.
                  </p>
                  {a.agent_log && a.agent_log.length > 0 && (
                    <pre className="mono small log-tail" data-testid="activity-agent-log">
                      {a.agent_log.join('\n')}
                    </pre>
                  )}
                </>
              )}
            </div>
          </section>
          )}
        </>
      )}
    </>
  )
}
