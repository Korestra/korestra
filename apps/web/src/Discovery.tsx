// SPDX-License-Identifier: Apache-2.0
import { useState } from 'react'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { apiFetch } from './session'
import { providerName } from './sources'
import type { DiscoveryView } from './types'
import { PRODUCT } from './product'

/** The discovery view of a project, shared by the Sources and Found cards. */
export function useDiscovery(projectId: string, enabled = true) {
  return useQuery({
    queryKey: ['discovery', projectId],
    enabled,
    queryFn: async (): Promise<DiscoveryView> => {
      const res = await apiFetch(`/api/v1/projects/${projectId}/discovery`)
      if (!res.ok) throw new Error(`discovery unavailable (${res.status})`)
      const data: unknown = await res.json()
      // A server without discovery (or a stub) answers something else:
      // show "not available", never crash the page.
      const v = data as Partial<DiscoveryView> | null
      if (!v || !Array.isArray(v.tools) || !Array.isArray(v.links) || !Array.isArray(v.found)) {
        throw new Error('discovery payload was not recognized')
      }
      return v as DiscoveryView
    },
    refetchInterval: 30_000,
  })
}

function when(at: string | null): string {
  if (!at) return 'not yet'
  const d = new Date(at)
  return Number.isNaN(d.getTime()) ? at : d.toLocaleString()
}

/**
 * Found by Korestra: what the agents searched for (from the project's name and
 * description), each tool's last search, and what they found by themselves —
 * with or without links.
 */
export function DiscoveryCard({ projectId, disabled = false }: { projectId: string; disabled?: boolean }) {
  const queryClient = useQueryClient()
  const query = useDiscovery(projectId)
  const [runStatus, setRunStatus] = useState<string | null>(null)
  const run = useMutation({
    mutationFn: async () => {
      const res = await apiFetch(`/api/v1/projects/${projectId}/discovery/run`, { method: 'POST' })
      const data = await res.json().catch(() => ({}))
      if (!res.ok) throw new Error(data.detail || data.error || `Error ${res.status}`)
    },
    onMutate: () => setRunStatus(null),
    onSuccess: () => {
      setRunStatus('Searching every connected tool… results appear here as they arrive.')
      for (const ms of [5_000, 20_000, 60_000]) {
        setTimeout(() => queryClient.invalidateQueries({ queryKey: ['discovery', projectId] }), ms)
      }
    },
    onError: (e: Error) => setRunStatus(e.message),
  })

  const v = query.data
  return (
    <section className="card" aria-label={`Found by ${PRODUCT}`}>
      <div className="card-header">
        <div>
          <h3 className="card-title">Found by {PRODUCT}</h3>
          <p className="card-sub">
            {PRODUCT} looks for this project by itself, from its name and description — inside your links
            first, then everywhere your connected tools can read. Nobody has to say which documents
            matter: each item is read and judged against the description.
          </p>
        </div>
        {!disabled && v && !v.shared_mode && v.wide && (
          <button
            type="button"
            className="btn btn-sm"
            disabled={run.isPending}
            onClick={() => run.mutate()}
            data-testid="discovery-run"
          >
            {run.isPending ? 'Starting…' : 'Search now'}
          </button>
        )}
      </div>
      <div className="card-body">
        {runStatus && (
          <p className="hint" data-testid="discovery-run-status">
            {runStatus}
          </p>
        )}
        {query.isLoading && <p className="muted small">Loading…</p>}
        {query.isError && <p className="muted small">Discovery is not available here.</p>}
        {v && (
          <>
            {v.shared_mode && (
              <p className="hint">Shared mode: {PRODUCT} searches only inside the project's links.</p>
            )}
            {!v.shared_mode && !v.wide && (
              <p className="hint">KORESTRA_WIDE_SEARCH is off: {PRODUCT} searches only inside the links.</p>
            )}
            <dl className="kv" data-testid="discovery-terms">
              <dt>Searching for</dt>
              <dd>
                {v.profile?.names.length
                  ? v.profile.names.map((n) => (
                      <span key={n} className="badge accent" style={{ marginRight: 4 }}>
                        {n}
                      </span>
                    ))
                  : 'nothing yet — the first search runs after the next collection'}
              </dd>
              {!!v.profile?.topics.length && (
                <>
                  <dt>Topics</dt>
                  <dd>
                    {v.profile.topics.map((t) => (
                      <span key={t} className="badge" style={{ marginRight: 4 }}>
                        {t}
                      </span>
                    ))}
                  </dd>
                </>
              )}
              {v.profile?.note && (
                <>
                  <dt>Note</dt>
                  <dd className="muted small">{v.profile.note}</dd>
                </>
              )}
            </dl>
            <ul className="project-list" data-testid="discovery-tools">
              {v.tools
                .filter((t) => t.at)
                .map((t) => (
                  <li key={t.provider} className="project-item">
                    <strong>{providerName(t.provider)}</strong>{' '}
                    <span className="small">
                      {t.skipped
                        ? `not searched — ${t.skipped}`
                        : t.error
                          ? `failed — ${t.error}`
                          : `${t.found} found (${t.in_links} inside your links), ${t.stored} new`}
                    </span>{' '}
                    <span className="faint small">· {when(t.at)}</span>
                  </li>
                ))}
            </ul>
            <div data-testid="discovery-found">
              {v.found.length === 0 ? (
                <p className="muted small">Nothing found by search yet.</p>
              ) : (
                <>
                  <p className="small muted">
                    {v.found_total} item(s) found by search{v.found_total > v.found.length ? `, newest ${v.found.length} shown` : ''}.
                  </p>
                  <ul className="project-list">
                    {v.found.map((f) => (
                      <li key={`${f.provider}-${f.id}`} className="project-item">
                        <div className="project-name">
                          <span className="badge" style={{ marginRight: 6 }}>
                            {providerName(f.provider)}
                          </span>
                          {f.url ? (
                            <a href={f.url} target="_blank" rel="noreferrer">
                              {f.title}
                            </a>
                          ) : (
                            <span>{f.title}</span>
                          )}
                        </div>
                        <div className="project-meta small">
                          {f.term && <span>found by “{f.term}”</span>}
                          {f.in_link ? ' · inside your links' : ' · beyond your links'}
                          {f.verdict === 'not_relevant' && (
                            <span className="badge warn" style={{ marginLeft: 6 }}>
                              set aside: {f.reason || 'not about this project'}
                            </span>
                          )}
                          {f.verdict === null && <span className="faint"> · not read yet</span>}
                        </div>
                      </li>
                    ))}
                  </ul>
                </>
              )}
            </div>
          </>
        )}
      </div>
    </section>
  )
}
