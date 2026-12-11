// SPDX-License-Identifier: Apache-2.0
import { selectedProject } from './ProjectPicker'
import { useState } from 'react'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { apiFetch } from './session'
import { PRODUCT } from './product'

/**
 * Every tool chat and the project agent can be given, grouped by connector and
 * MCP server, each with how to use it and an on/off switch.
 * Only tools that are on
 * reach the model. Korestra's own tools that are always on are not listed.
 */

interface ToolParam {
  name: string
  example: string
  required: boolean
  about: string
}

export interface ToolView {
  name: string
  group: string
  summary: string
  how: string
  params: ToolParam[]
  switchable: boolean
  read_only: boolean
  used_by: string[]
  enabled: boolean
}

interface ToolGroup {
  id: string
  label: string
  /** `builtin` | `mcp` | `korestra` */
  kind: string
  connected: boolean
  note: string
  tools: ToolView[]
}

interface ToolsBody {
  groups: ToolGroup[]
  on: number
  total: number
}

const WHO: Record<string, string> = { chat: 'chat', agent: 'project agent' }

function ToolRow({
  tool,
  busy,
  onSwitch,
}: {
  tool: ToolView
  busy: boolean
  onSwitch: (on: boolean) => void
}) {
  const [open, setOpen] = useState(false)
  const hasHelp = tool.how.trim() !== '' || tool.params.some((p) => p.about.trim() !== '')
  return (
    <li className={`tool-row${tool.enabled ? '' : ' off'}`} data-testid={`tool-${tool.name}`}>
      <div className="tool-row-main">
        {tool.switchable ? (
          <label className="switch">
            <input
              type="checkbox"
              role="switch"
              aria-label={`Use ${tool.name}`}
              checked={tool.enabled}
              disabled={busy}
              onChange={(e) => onSwitch(e.target.checked)}
            />
            <span className="switch-track" aria-hidden="true" />
          </label>
        ) : (
          <span className="msg-tag" title={`${PRODUCT} needs this tool to work`}>
            always on
          </span>
        )}
        <div className="tool-row-text">
          <p className="small">
            <code>{tool.name}</code>
            {!tool.read_only && <span className="msg-tag warn"> may change things</span>}
            <span className="muted"> · {tool.used_by.map((u) => WHO[u] ?? u).join(', ')}</span>
          </p>
          <p className="small">{tool.summary}</p>
          {hasHelp && (
            <button
              type="button"
              className="btn btn-ghost btn-sm"
              aria-expanded={open}
              onClick={() => setOpen((o) => !o)}
            >
              How to use
            </button>
          )}
          {open && (
            <div className="tool-help small">
              {tool.how && <p>{tool.how}</p>}
              {tool.params.length > 0 && (
                <table className="tool-params">
                  <tbody>
                    {tool.params.map((p) => (
                      <tr key={p.name}>
                        <td>
                          <code>{p.name}</code>
                          {!p.required && <span className="muted"> (optional)</span>}
                        </td>
                        <td>{p.about}</td>
                        <td>
                          <code>{p.example}</code>
                        </td>
                      </tr>
                    ))}
                  </tbody>
                </table>
              )}
            </div>
          )}
        </div>
      </div>
    </li>
  )
}

function matches(tool: ToolView, group: ToolGroup, filter: string): boolean {
  const f = filter.trim().toLowerCase()
  if (!f) return true
  return [tool.name, tool.summary, tool.how, group.label, group.id].some((t) => t.toLowerCase().includes(f))
}

export default function Tools() {
  const queryClient = useQueryClient()
  const [filter, setFilter] = useState('')
  const [error, setError] = useState<string | null>(null)
  const [saved, setSaved] = useState(false)
  const q = useQuery({
    queryKey: ['tools', selectedProject()],
    queryFn: async (): Promise<ToolsBody> => {
      const res = await apiFetch('/api/v1/tools')
      if (!res.ok) throw new Error(`tools unavailable (${res.status})`)
      return (await res.json()) as ToolsBody
    },
  })
  const save = useMutation({
    mutationFn: async (switches: Record<string, boolean>) => {
      const res = await apiFetch('/api/v1/tools', { method: 'PUT', body: JSON.stringify({ switches }) })
      const data = await res.json().catch(() => ({}))
      if (!res.ok) throw new Error(data.detail ?? data.error ?? `not saved (${res.status})`)
      return data as ToolsBody
    },
    onSuccess: (data) => {
      setError(null)
      setSaved(true)
      queryClient.setQueryData(['tools', selectedProject()], data)
    },
    onError: (e: Error) => setError(e.message),
  })
  const body = q.data
  // Tools Korestra always needs are not listed: there is nothing to decide about
  // them.
  const groups = (body?.groups ?? [])
    .map((g) => ({ ...g, tools: g.tools.filter((t) => t.switchable && matches(t, g, filter)) }))
    .filter((g) => g.tools.length > 0)
  return (
    <>
      <div className="page-head">
        <h2 className="page-title">Tools</h2>
        <p className="page-sub">
          The tools chat and the project agent may use, by connector and MCP server. Only tools that are on are
          offered to the model; turn off what you do not need. {PRODUCT}&apos;s tools for memory and references are
          always on and not listed; its other own tools (files attached to what was read, questions to you,
          commands) are listed under {PRODUCT}&apos;s own tools.
        </p>
      </div>
      {q.isError && (
        <div role="alert" className="alert">
          {(q.error as Error).message}
        </div>
      )}
      {error && (
        <div role="alert" className="alert">
          {error}
        </div>
      )}
      {q.isPending && <p className="muted small">Loading…</p>}
      {body && (
        <div className="tools-toolbar">
          <input
            type="search"
            className="input"
            aria-label="Filter tools"
            placeholder="Filter by name or words"
            value={filter}
            onChange={(e) => setFilter(e.target.value)}
          />
          <span className="muted small" data-testid="tools-count">
            {body.on} of {body.total} on{saved ? ' · saved' : ''}
          </span>
        </div>
      )}
      {groups.map((g) => {
        const switchable = g.tools.filter((t) => t.switchable)
        const all = (on: boolean) => Object.fromEntries(switchable.map((t) => [t.name, on]))
        return (
          <details
            className="card tools-group"
            key={g.id}
            aria-label={g.label}
            data-testid={`tools-group-${g.id}`}
            open={filter.trim() !== '' || undefined}
          >
            {/* Folded per connector. */}
            <summary className="card-body tight tools-group-summary">
              <span className="card-title">
                {g.label}
                {g.kind === 'mcp' && <span className="muted small"> · MCP server</span>}
              </span>
              <span className="muted small">
                {g.tools.filter((t) => t.enabled).length} of {g.tools.length} on
              </span>
            </summary>
            <div className="card-body">
              <div className="card-title-row">
                <span />
                {switchable.length > 0 && (
                  <div className="row-actions">
                    <button
                      type="button"
                      className="btn btn-ghost btn-sm"
                      disabled={save.isPending}
                      onClick={() => save.mutate(all(true))}
                    >
                      Turn all on
                    </button>
                    <button
                      type="button"
                      className="btn btn-ghost btn-sm"
                      disabled={save.isPending}
                      onClick={() => save.mutate(all(false))}
                    >
                      Turn all off
                    </button>
                  </div>
                )}
              </div>
              {g.kind !== 'korestra' && (!g.connected || g.note) && (
                <p className="muted small">{g.note || 'Not connected: these tools are not offered until it is.'}</p>
              )}
              <ul className="tool-list">
                {g.tools.map((t) => (
                  <ToolRow
                    key={t.name}
                    tool={t}
                    busy={save.isPending}
                    onSwitch={(on) => save.mutate({ [t.name]: on })}
                  />
                ))}
              </ul>
            </div>
          </details>
        )
      })}
    </>
  )
}
