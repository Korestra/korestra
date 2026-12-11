// SPDX-License-Identifier: Apache-2.0
import { useState } from 'react'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { apiFetch } from './session'
import { useSelectedProject } from './ProjectPicker'
import { providerName } from './sources'
import { PRODUCT } from './product'

/**
 * The places the agent found and watches:
 * channels, spaces, pages, Jira projects, repositories and web pages tightly
 * bound to the project, outside the links the owner gave. A page of its own,
 * not the Projects page, since they can be many. Text written
 * by a model — shown as text. Remove = never watched again; Restore undoes it.
 */

export interface AgentSource {
  id: string
  provider: string
  kind: string
  container: string
  item: string
  url: string
  label: string
  why: string
  check_every_days: number
  status: 'watching' | 'dropped' | 'removed'
  status_reason: string
  status_at: string | null
  added_run_id: string | null
  added_at: string
  updated_at: string
  last_checked_at: string | null
  times_checked: number
}

interface SourcesBody {
  sources: AgentSource[]
  watching: number
  dropped: number
  removed: number
  searches_everywhere: boolean
}

const TABS: Array<{ id: AgentSource['status']; label: string }> = [
  { id: 'watching', label: 'Watching' },
  { id: 'dropped', label: 'Dropped by the agent' },
  { id: 'removed', label: 'Removed by you' },
]

function day(at: string): string {
  return new Date(at).toLocaleDateString()
}

function isLink(url: string): boolean {
  return url.startsWith('https://') || url.startsWith('http://')
}

export default function AgentSources() {
  const project = useSelectedProject()
  const queryClient = useQueryClient()
  const [tab, setTab] = useState<AgentSource['status']>('watching')
  const [error, setError] = useState<string | null>(null)
  const q = useQuery({
    queryKey: ['agent-sources', project],
    queryFn: async (): Promise<SourcesBody> => {
      const res = await apiFetch(`/api/v1/projects/${project}/agent/sources`)
      if (!res.ok) throw new Error(`agent sources unavailable (${res.status})`)
      return (await res.json()) as SourcesBody
    },
    enabled: !!project,
    retry: false,
  })
  const decide = useMutation({
    mutationFn: async ({ id, status }: { id: string; status: string }) => {
      const res = await apiFetch(`/api/v1/projects/${project}/agent/sources/${id}`, {
        method: 'POST',
        body: JSON.stringify({ status }),
      })
      const data = await res.json().catch(() => ({}))
      if (!res.ok) throw new Error(data.detail ?? data.error ?? `not saved (${res.status})`)
    },
    onSuccess: () => {
      setError(null)
      queryClient.invalidateQueries({ queryKey: ['agent-sources', project] })
    },
    onError: (e: Error) => setError(e.message),
  })
  const body = q.data
  const shown = (body?.sources ?? []).filter((s) => s.status === tab)
  const count = (s: AgentSource['status']) => (body ? body[s] : 0)
  return (
    <>
      <div className="page-head">
        <h2 className="page-title">Agent sources</h2>
        <p className="page-sub">
          Places outside your links that the agent found tightly bound to the project — channels, spaces,
          pages, Jira projects, repositories, web pages and API documents. It decides when each needs a look.
        </p>
      </div>
      {q.isError && (
        <div role="alert" className="alert">
          {(q.error as Error).message}
        </div>
      )}
      {q.isPending && project && <p className="muted small">Loading…</p>}
      {body && (
        <section className="card" aria-label="Agent sources">
          <div className="card-body">
            <p className="muted small" data-testid="agent-sources-mode">
              {body.searches_everywhere
                ? 'This project searches everywhere: the agent adds places here by itself and looks at them when it decides they need it.'
                : `The agent adds places only when the project is set to search everywhere (Sources → Where ${PRODUCT} looks). Places kept from before are not read now.`}
            </p>
            <div className="row-actions" role="group" aria-label="Which places">
              {TABS.map((t) => (
                <button
                  key={t.id}
                  type="button"
                  className={`btn btn-sm${tab === t.id ? '' : ' btn-ghost'}`}
                  aria-pressed={tab === t.id}
                  onClick={() => setTab(t.id)}
                >
                  {t.label} ({count(t.id)})
                </button>
              ))}
            </div>
            {shown.length === 0 && <div className="empty">Nothing here.</div>}
            <ul className="status-list">
              {shown.map((s) => (
                <li key={s.id} data-testid={`agent-source-${s.id}`} className={`status-item status-${s.status}`}>
                  <p className="small">
                    <span className="msg-tag">{providerName(s.provider)}</span>{' '}
                    {isLink(s.url) ? (
                      <a href={s.url} target="_blank" rel="noreferrer noopener">
                        {s.label}
                      </a>
                    ) : (
                      s.label
                    )}
                  </p>
                  <p className="small">{s.why}</p>
                  <p className="muted small">
                    check every {s.check_every_days} day{s.check_every_days === 1 ? '' : 's'} ·{' '}
                    {s.last_checked_at
                      ? `last read ${day(s.last_checked_at)} (${s.times_checked} run${s.times_checked === 1 ? '' : 's'})`
                      : 'never read'}{' '}
                    · added {day(s.added_at)}
                    {s.status_reason && ` · ${s.status_reason}`}
                  </p>
                  <div className="row-actions">
                    {s.status === 'removed' ? (
                      <button
                        type="button"
                        className="btn btn-ghost btn-sm"
                        disabled={decide.isPending}
                        onClick={() => decide.mutate({ id: s.id, status: 'watching' })}
                      >
                        Restore
                      </button>
                    ) : (
                      <button
                        type="button"
                        className="btn btn-ghost btn-sm"
                        disabled={decide.isPending}
                        title="Stop watching it; the agent will not add it again"
                        onClick={() => decide.mutate({ id: s.id, status: 'removed' })}
                      >
                        Remove
                      </button>
                    )}
                  </div>
                </li>
              ))}
            </ul>
            {error && (
              <p className="error small" role="alert">
                {error}
              </p>
            )}
          </div>
        </section>
      )}
    </>
  )
}
