// SPDX-License-Identifier: Apache-2.0
import { useState } from 'react'
import { useQuery, useQueryClient } from '@tanstack/react-query'
import { apiFetch, problemOf } from './session'
import { PRODUCT } from './product'

/**
 * Places a project's agents never read:
 * a
 * GitHub repository, path or account; a Slack channel, DM, group DM or
 * thread; a Jira project or issue; a Confluence space, page or folder; a
 * Google Drive folder or file; a Google Chat space or thread. Every
 * live read of the project — chat, custom agents, the project agent,
 * reference search — refuses them, and searches and listings leave them out.
 */

interface ExcludeRow {
  url: string
  provider: string
  container: string
  kind: string
  page_id?: string | null
  label: string
}

interface ExcludesBody {
  excludes: ExcludeRow[]
  can_manage: boolean
  /** Statements taken out of memory by the save. */
  withdrawn?: Array<{ claim_id: string; statement: string }>
}

export default function Excludes({ project }: { project: string }) {
  const client = useQueryClient()
  const q = useQuery({
    queryKey: ['excludes', project],
    queryFn: async (): Promise<ExcludesBody> => {
      const res = await apiFetch(`/api/v1/projects/${project}/excludes`)
      if (!res.ok) throw new Error(await problemOf(res))
      return res.json()
    },
    retry: false,
  })
  // The list being edited: what each entry was typed as (links or ids).
  const [list, setList] = useState<Array<{ url: string; label: string }> | null>(null)
  const [adding, setAdding] = useState('')
  const [error, setError] = useState<string | null>(null)
  const [saved, setSaved] = useState(false)
  const [busy, setBusy] = useState(false)
  const [withdrawn, setWithdrawn] = useState<Array<{ claim_id: string; statement: string }>>([])
  if (q.isPending) return <p className="muted small">Loading excluded places…</p>
  if (q.isError)
    return (
      <p className="alert" role="alert">
        {String(q.error.message)}
      </p>
    )
  const body = q.data
  const shown = list ?? body.excludes.map((e) => ({ url: e.url, label: e.label }))

  function add() {
    const more = adding
      .split(/[\s,;]+/)
      .map((s) => s.trim())
      .filter(Boolean)
      .filter((u) => !shown.some((s) => s.url === u))
    if (more.length === 0) return
    setSaved(false)
    setList([...shown, ...more.map((url) => ({ url, label: url }))])
    setAdding('')
  }

  async function save() {
    setError(null)
    setSaved(false)
    setBusy(true)
    try {
      const res = await apiFetch(`/api/v1/projects/${project}/excludes`, {
        method: 'PUT',
        body: JSON.stringify({ excludes: shown.map((s) => s.url) }),
      })
      if (!res.ok) {
        setError(await problemOf(res))
        return
      }
      const out = (await res.json()) as ExcludesBody
      setWithdrawn(out.withdrawn ?? [])
      client.setQueryData(['excludes', project], out)
      setList(null)
      setSaved(true)
    } finally {
      setBusy(false)
    }
  }

  return (
    <section className="card" style={{ marginTop: '1rem' }} data-testid="excludes">
      <div className="card-body">
        <h3 className="card-title">Excluded places</h3>
        <p className="muted small">
          {PRODUCT} never reads these for this project — not in a chat, a custom agent&apos;s run, the project agent or a
          reference search — and leaves them out of every search and listing. Anything inside one is excluded too
          (a page under an excluded folder, a sub-task of an excluded issue, a path in an excluded repository).
          Saving also reaches what was already kept: references from an excluded place are no longer searched, and
          a statement in memory whose every source is excluded is withdrawn from memory (its history is kept, as a
          reject does; one with a source elsewhere too stays). A web address excludes that page and everything
          under it from <code>web_fetch</code>; <code>mcp:&lt;server&gt;</code> stops every call to that connected
          MCP server. The models&apos; own web search runs at the model provider and is not covered — turn it off
          on Tools.
        </p>
        {error && (
          <p className="alert" role="alert">
            {error}
          </p>
        )}
        {withdrawn.length > 0 && (
          <div className="notice small" data-testid="excludes-withdrawn">
            {withdrawn.length} statement{withdrawn.length === 1 ? '' : 's'} withdrawn from memory — every source
            {withdrawn.length === 1 ? ' it rests' : ' they rest'} on is now excluded:
            <ul>
              {withdrawn.map((w) => (
                <li key={w.claim_id}>{w.statement}</li>
              ))}
            </ul>
          </div>
        )}
        {shown.length === 0 ? (
          <p className="empty small">Nothing is excluded.</p>
        ) : (
          <ul className="exclude-list">
            {shown.map((s) => (
              <li key={s.url} data-testid="exclude-row">
                <span>{s.label}</span>
                {s.label !== s.url && <code className="muted small">{s.url}</code>}
                {body.can_manage && (
                  <button
                    type="button"
                    className="btn btn-ghost btn-sm"
                    aria-label={`Remove ${s.label}`}
                    onClick={() => {
                      setSaved(false)
                      setList(shown.filter((x) => x.url !== s.url))
                    }}
                  >
                    Remove
                  </button>
                )}
              </li>
            ))}
          </ul>
        )}
        {!body.can_manage ? (
          <p className="hint">Only a project admin changes this list.</p>
        ) : (
          <>
            <label className="field">
              <span className="small">
                Add links or ids — a repository (<code>acme/api</code>, <code>github:acme</code> for a whole account),
                a Slack channel, DM or group DM (its link, or <code>slack:C0123ABCD</code>), a Jira project or issue
                (<code>SEC</code>, <code>PAY-7</code>), a Confluence space, page or folder (its link, or{' '}
                <code>confluence:123456</code>), a Google Drive folder or file, a Google Chat space or thread
                (their links), a web address (<code>https://intranet.example.org/hr/</code>, or{' '}
                <code>web:intranet.example.org</code> for a whole site) or a connected MCP server (
                <code>mcp:wiki</code>).
              </span>
              <textarea
                className="input"
                aria-label="Links or ids to exclude"
                rows={2}
                value={adding}
                onChange={(e) => setAdding(e.target.value)}
              />
            </label>
            <div className="row-actions">
              <button type="button" className="btn btn-ghost" onClick={add} disabled={!adding.trim()}>
                Add
              </button>
              <button type="button" className="btn btn-primary" onClick={() => void save()} disabled={busy}>
                Save
              </button>
              {list !== null && <span className="muted small">Not saved yet.</span>}
              {saved && <span className="muted small">Saved.</span>}
            </div>
          </>
        )}
      </div>
    </section>
  )
}
