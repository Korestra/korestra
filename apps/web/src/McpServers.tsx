// SPDX-License-Identifier: Apache-2.0
import { selectedProject } from './ProjectPicker'
import { type ReactNode, useEffect, useState } from 'react'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { apiFetch } from './session'
import { PRODUCT } from './product'
import { text as words } from './registry'

/**
 * MCP servers the owner connects.
 *
 * The `mcpServers` JSON other MCP hosts use, edited as text. The server keeps
 * each entry sealed and shows secrets (env values, headers, credential-looking
 * arguments) as a placeholder; saving the placeholder keeps the stored value.
 * Every tool of a connected server may be used by chat, and by the project
 * agent when the project looks everywhere. Local mode only.
 */

export interface McpTool {
  name: string
  description: string
  read_only: boolean
}

export interface McpServer {
  name: string
  kind: 'stdio' | 'http' | 'sse'
  disabled: boolean
  status: 'unknown' | 'connected' | 'failed' | 'disabled'
  error: string | null
  tools: McpTool[]
  checked_at: string | null
  always_allow_all?: boolean
  always_allow_tools?: string[]
}

interface McpState {
  config: { mcpServers: Record<string, unknown> }
  servers: McpServer[]
  hidden: string
}

interface TestResult {
  ok: boolean
  error?: string
  tools?: McpTool[]
}

const EXAMPLE = `{
  "mcpServers": {
    "deepwiki": { "url": "https://mcp.deepwiki.com/mcp" },
    "everything": { "command": "npx", "args": ["-y", "@modelcontextprotocol/server-everything"] }
  }
}`

async function fetchServers(endpoint: string): Promise<McpState> {
  const res = await apiFetch(endpoint)
  const body = await res.json().catch(() => ({}))
  if (!res.ok) throw new Error(body.error || `MCP servers: ${res.status}`)
  return {
    config: body.config ?? { mcpServers: {} },
    servers: Array.isArray(body.servers) ? body.servers : [],
    hidden: body.hidden ?? '••••••••',
  }
}

const KIND: Record<McpServer['kind'], string> = {
  stdio: 'command',
  http: 'URL',
  sse: 'URL (SSE)',
}

function statusPill(s: McpServer): { cls: string; text: string } {
  switch (s.status) {
    case 'connected':
      return { cls: 'ok', text: 'connected' }
    case 'failed':
      return { cls: 'degraded', text: 'failed' }
    case 'disabled':
      return { cls: '', text: 'disabled' }
    default:
      return { cls: '', text: 'not started yet' }
  }
}

function ServerRow({
  s,
  endpoint,
  queryKey,
  onStateUpdated,
}: {
  s: McpServer
  endpoint: string
  queryKey: readonly unknown[]
  onStateUpdated: (state: McpState) => void
}) {
  const queryClient = useQueryClient()
  const [result, setResult] = useState<TestResult | null>(null)
  const [allowError, setAllowError] = useState<string | null>(null)
  const test = useMutation({
    mutationFn: async () => {
      const res = await apiFetch(`${endpoint}/${encodeURIComponent(s.name)}/test`, { method: 'POST' })
      const out = await res.json().catch(() => ({}))
      if (!res.ok) throw new Error(out.error || `test failed: ${res.status}`)
      return out as TestResult
    },
    onSuccess: (r) => {
      setResult(r)
      void queryClient.invalidateQueries({ queryKey })
    },
    onError: (e: Error) => setResult({ ok: false, error: e.message }),
  })
  const updateAllow = useMutation({
    mutationFn: async (body: { all: boolean; tools: string[] }) => {
      const res = await apiFetch(`${endpoint}/${encodeURIComponent(s.name)}/always-allow`, {
        method: 'PUT',
        body: JSON.stringify(body),
      })
      const out = await res.json().catch(() => ({}))
      if (!res.ok) throw new Error(out.error || `update failed: ${res.status}`)
      return out as McpState
    },
    onSuccess: (state) => {
      setAllowError(null)
      onStateUpdated(state)
    },
    onError: (e: Error) => setAllowError(e.message),
  })
  const pill = statusPill(s)
  const tools = result?.tools ?? s.tools
  const error = result && !result.ok ? result.error : s.error
  const writes = tools.filter((t) => !t.read_only).length
  const alwaysAll = Boolean(s.always_allow_all)
  const alwaysTools = s.always_allow_tools ?? []
  const extraTools = alwaysAll ? [] : alwaysTools.filter((n) => !tools.some((t) => t.name === n))
  return (
    <li className="mcp-server" data-testid={`mcp-server-${s.name}`}>
      <div className="row" style={{ justifyContent: 'space-between' }}>
        <div className="row">
          <strong>{s.name}</strong> <span className="faint small">({KIND[s.kind]})</span>
          {alwaysAll && (
            <span className="badge warn" data-testid={`mcp-always-allow-badge-${s.name}`}>
              always allow all
            </span>
          )}
          {!alwaysAll && alwaysTools.length > 0 && (
            <span className="badge" data-testid={`mcp-always-allow-badge-${s.name}`}>
              {alwaysTools.length} always allowed
            </span>
          )}
        </div>
        <div className="row">
          <span className={`pill ${pill.cls}`} data-testid={`mcp-status-${s.name}`}>
            <span className="dot" />
            {pill.text}
          </span>
          {!s.disabled && (
            <button
              type="button"
              className="btn btn-sm"
              onClick={() => test.mutate()}
              disabled={test.isPending}
              data-testid={`mcp-test-${s.name}`}
            >
              {test.isPending ? 'Connecting…' : 'Test'}
            </button>
          )}
        </div>
      </div>
      {!s.disabled && (
        <label className="mcp-allow-all small">
          <input
            type="checkbox"
            checked={alwaysAll}
            disabled={updateAllow.isPending}
            onChange={(e) =>
              updateAllow.mutate({
                all: e.target.checked,
                tools: [],
              })
            }
            data-testid={`mcp-always-allow-all-${s.name}`}
          />
          <span>Always allow all operations from this server</span>
        </label>
      )}
      {allowError && (
        <p className="small alert" role="alert" data-testid={`mcp-allow-error-${s.name}`}>
          {allowError}
        </p>
      )}
      {error && (
        <p className="small alert" role="alert" data-testid={`mcp-error-${s.name}`}>
          {error}
        </p>
      )}
      {!s.disabled && extraTools.length > 0 && (
        <div className="mcp-allow-extra small">
          <span className="faint">Always allowed tools: </span>
          {extraTools.map((toolName) => (
            <label key={toolName} className="mcp-tool-allow">
              <input
                type="checkbox"
                checked
                disabled={updateAllow.isPending}
                onChange={() =>
                  updateAllow.mutate({
                    all: false,
                    tools: alwaysTools.filter((n) => n !== toolName),
                  })
                }
                aria-label={`Always allow ${toolName} on ${s.name}`}
                data-testid={`mcp-always-allow-tool-${s.name}-${toolName}`}
              />
              <code>{toolName}</code>
            </label>
          ))}
        </div>
      )}
      {tools.length > 0 && (
        <details className="small">
          <summary data-testid={`mcp-tools-${s.name}`}>
            {tools.length} tool{tools.length === 1 ? '' : 's'}
            {writes > 0 && ` — ${writes} may change things`}
          </summary>
          <ul className="mcp-tools">
            {tools.map((t) => (
              <li key={t.name}>
                <code>{t.name}</code>{' '}
                {!t.read_only && <span className="badge warn">may change things</span>}{' '}
                {!s.disabled && !t.read_only && (
                  <label className="mcp-tool-allow">
                    <input
                      type="checkbox"
                      checked={alwaysAll || alwaysTools.includes(t.name)}
                      disabled={alwaysAll || updateAllow.isPending}
                      onChange={(e) => {
                        const next = e.target.checked
                          ? Array.from(new Set([...alwaysTools, t.name])).sort()
                          : alwaysTools.filter((n) => n !== t.name)
                        updateAllow.mutate({ all: false, tools: next })
                      }}
                      aria-label={`Always allow ${t.name} on ${s.name}`}
                      data-testid={`mcp-always-allow-tool-${s.name}-${t.name}`}
                    />
                    <span>Always allow</span>
                  </label>
                )}{' '}
                <span className="faint">{t.description}</span>
              </li>
            ))}
          </ul>
        </details>
      )}
    </li>
  )
}

export interface McpServersProps {
  shared?: boolean
  endpoint?: string
  queryKey?: readonly unknown[]
  title?: string
  subtitle?: ReactNode
  warning?: ReactNode
  testId?: string
  inputId?: string
}

export default function McpServers({
  shared = false,
  endpoint = '/api/v1/mcp-servers',
  queryKey,
  title = 'MCP servers',
  subtitle,
  warning,
  testId = 'mcp-servers',
  inputId = 'mcp-config',
}: McpServersProps) {
  const resolvedKey = queryKey ?? ['mcp-servers', selectedProject()]
  const queryClient = useQueryClient()
  const q = useQuery({ queryKey: resolvedKey, queryFn: () => fetchServers(endpoint), retry: false })
  const [text, setText] = useState('')
  const [dirty, setDirty] = useState(false)
  const [error, setError] = useState<string | null>(null)
  const [saved, setSaved] = useState(false)

  useEffect(() => {
    if (q.data && !dirty) setText(JSON.stringify(q.data.config, null, 2))
  }, [q.data, dirty])

  const save = useMutation({
    mutationFn: async (raw: string) => {
      let parsed: unknown
      try {
        parsed = JSON.parse(raw)
      } catch (e) {
        throw new Error(`Not valid JSON: ${(e as Error).message}`)
      }
      const res = await apiFetch(endpoint, { method: 'PUT', body: JSON.stringify(parsed) })
      const out = await res.json().catch(() => ({}))
      if (!res.ok) throw new Error(out.error || `save failed: ${res.status}`)
      return out as McpState
    },
    onSuccess: (state) => {
      setError(null)
      setSaved(true)
      setDirty(false)
      queryClient.setQueryData(resolvedKey, state)
      setText(JSON.stringify(state.config, null, 2))
      // Servers start in the background: look again shortly.
      window.setTimeout(() => void queryClient.invalidateQueries({ queryKey: resolvedKey }), 4000)
    },
    onError: (e: Error) => {
      setSaved(false)
      setError(e.message)
    },
  })

  return (
    <section className="card" data-testid={testId} aria-label={title}>
      <div className="card-header">
        <div>
          <h2 className="card-title">{title}</h2>
          <p className="card-sub">
            {subtitle ?? (
              <>
                Other tools for the models: paste the <code>mcpServers</code> configuration other MCP hosts use —
                remote servers (<code>url</code>, <code>headers</code>) or programs{' '}
                {shared ? words('mcp.programs-team', 'on the server, where its operator allows it') : 'on this machine'}{' '}
                (<code>command</code>, <code>args</code>, <code>env</code>).{' '}
                {shared
                  ? words(
                      'mcp.scope-team',
                      'Chat can use every tool they offer; the project agent can when the project looks everywhere.',
                    )
                  : 'Chat can use every tool they offer; the project agent can when the project looks everywhere.'}
              </>
            )}
          </p>
        </div>
      </div>
      <div className="card-body">
        <div className="notice small" style={{ marginBottom: '1rem' }} data-testid="mcp-warning">
          {warning ?? (
            <>
              <strong>They act for real.</strong> A tool marked “may change things” changes the other system when a
              model calls it, and the model decides while reading pages, tickets and messages nobody has checked. A{' '}
              <code>command</code> server{' '}
              {shared
                ? words('mcp.command-team', "runs on the server as its user, only where the server's operator allows commands on it")
                : 'runs on this machine as you'}{' '}
              ({PRODUCT} passes it no credentials of its own). Set{' '}
              <code>"disabled": true</code> or remove a server to stop it. Set{' '}
              <code>"alwaysAllow": ["tool"]</code> or <code>"alwaysAllow": true</code> (or use the checkboxes below) to
              run non-read-only tools without asking each time. Secrets (env values, headers) are kept sealed and shown
              as <code>{q.data?.hidden ?? '••••••••'}</code>; leave that as it is to keep them.
            </>
          )}
        </div>
        {q.isError && (
          <div role="alert" className="alert" data-testid="mcp-load-error">
            {(q.error as Error).message}
          </div>
        )}
        {error && (
          <div role="alert" className="alert" data-testid="mcp-save-error">
            {error}
          </div>
        )}
        <div className="field">
          <label className="label" htmlFor={inputId}>
            Configuration (JSON)
          </label>
          <textarea
            id={inputId}
            className="input mono"
            rows={12}
            spellCheck={false}
            value={text}
            placeholder={EXAMPLE}
            onChange={(e) => {
              setText(e.target.value)
              setDirty(true)
              setSaved(false)
            }}
            data-testid="mcp-config"
          />
        </div>
        <div className="row">
          <button
            type="button"
            className="btn btn-primary"
            onClick={() => save.mutate(text.trim() ? text : '{"mcpServers": {}}')}
            disabled={save.isPending}
            data-testid="mcp-save"
          >
            {save.isPending ? 'Saving…' : 'Save and connect'}
          </button>
          {saved && <span className="small">Saved — connecting in the background.</span>}
        </div>
        {q.data && q.data.servers.length > 0 && (
          <ul className="mcp-servers" data-testid="mcp-server-list">
            {q.data.servers.map((s) => (
              <ServerRow
                key={s.name}
                s={s}
                endpoint={endpoint}
                queryKey={resolvedKey}
                onStateUpdated={(state) => {
                  queryClient.setQueryData(resolvedKey, state)
                  if (!dirty) setText(JSON.stringify(state.config, null, 2))
                }}
              />
            ))}
          </ul>
        )}
      </div>
    </section>
  )
}
