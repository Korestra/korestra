// SPDX-License-Identifier: Apache-2.0
import { useEffect, useState } from 'react'
import { useQuery, useQueryClient } from '@tanstack/react-query'
import AskPanel from './Ask'
import { useSelectedProject } from './ProjectPicker'
import { apiFetch, problemOf } from './session'
import ModelSelect from './ModelSelect'
import type { ModelInfoView } from './models'
import { confirmDialog, secretField } from './ui'
import { PRODUCT } from './product'
import { Slot, phrase, tabsOf, text } from './registry'

/**
 * Custom agents: a project's own focused
 * agents. Project admins define them — instructions, commands
 * and an optional allow-list, variables (secret ones never shown back), their
 * own MCP servers, schedules. Members run them: each run is a chat with the
 * agent, kept as its history, private to who started it unless shared.
 */

export interface AgentVariable {
  name: string
  secret: boolean
  set: boolean
  /** Members use the admin's value unless they give their own; off: each gives their own. */
  inherit?: boolean
  /** A file variable: its text kept exactly; commands get `$NAME` as a file's path. */
  file?: boolean
  /** An optional variable: a run may start without a value for it. */
  optional?: boolean
  /** The caller gave their own value. */
  mine?: boolean
  /** Only to who may edit: a plain value, or the hidden marker for a secret. */
  value?: string
}

export interface AgentRow {
  id: string
  name: string
  description: string
  instructions: string
  tags: string[]
  commands: boolean
  allowed_commands: string[]
  max_calls: number
  model: string | null
  effort: string | null
  variables: AgentVariable[]
  servers: Array<{ name: string; kind: string; disabled?: boolean }>
  mcp_servers?: { mcpServers: Record<string, unknown> }
  missing: string[]
  ready: boolean
  origin_chat: string | null
  runs?: number
  last_run_at?: string | null
  schedules?: number
  /** Why it cannot run on this installation, when it cannot. */
  place_problem?: string | null
}

/** What a tab of an agent is shown with (`registerTab('agent', …)`). */
export interface AgentTabContext {
  project: string
  agent: AgentRow
  hidden: string
  canManage: boolean
  onSaved: () => void
}

interface AgentsBody {
  agents: AgentRow[]
  can_manage: boolean
  mode: 'local' | 'shared'
  hidden: string
}

interface Schedule {
  id: string
  mode: 'daily' | 'interval'
  at: string
  every_minutes: number
  message: string
  enabled: boolean
  owner_name: string | null
  last_run_at: string | null
  last_chat_id: string | null
  last_skipped: string | null
}

const PICKED = (pid: string) => `korestra.agents.picked.${pid}`

/** The longest file variable (the server's `MAX_FILE_CHARS`). */
const MAX_FILE_CHARS = 65_536

/** The admin's value of one variable, a secret's too — only to who manages the agent. */
export async function revealValue(project: string, agent: string, name: string): Promise<string> {
  const res = await apiFetch(`/api/v1/projects/${project}/agents/${agent}/reveal`, {
    method: 'POST',
    body: JSON.stringify({ name }),
  })
  if (!res.ok) throw new Error(await problemOf(res))
  return ((await res.json()) as { value: string }).value
}

/** A file variable's value: a text box kept exactly as pasted, or loaded from a file. */
export function FileValue({
  label,
  value,
  placeholder,
  onChange,
  onFocus,
  onBlur,
}: {
  label: string
  value: string
  placeholder?: string
  onChange: (value: string) => void
  onFocus?: () => void
  onBlur?: () => void
}) {
  const [error, setError] = useState<string | null>(null)
  return (
    <div className="agent-var-file">
      <textarea
        className="input mono"
        aria-label={label}
        rows={6}
        spellCheck={false}
        autoComplete="off"
        wrap="off"
        value={value}
        placeholder={placeholder ?? 'Paste the file here'}
        onFocus={onFocus}
        onBlur={onBlur}
        onChange={(e) => onChange(e.target.value)}
      />
      <div className="row">
        <label className="btn btn-ghost btn-sm">
          Load from a file…
          <input
            type="file"
            hidden
            onChange={async (e) => {
              const f = e.target.files?.[0]
              e.target.value = ''
              if (!f) return
              const text = await f.text()
              if (text.length > MAX_FILE_CHARS) {
                setError(`${f.name} is longer than ${MAX_FILE_CHARS.toLocaleString()} characters.`)
                return
              }
              setError(null)
              onChange(text)
            }}
          />
        </label>
        <span className="hint small">Kept exactly as given. Each command gets $NAME as the path of a file holding it.</span>
      </div>
      {error && (
        <p className="alert small" role="alert">
          {error}
        </p>
      )}
    </div>
  )
}

function notReady(a: AgentRow): string | null {
  return a.missing.length
    ? `${a.name} cannot run yet: give your value for ${a.missing.join(', ')} under Your values.`
    : null
}

export default function Agents() {
  const project = useSelectedProject()
  const client = useQueryClient()
  const q = useQuery({
    queryKey: ['agents', project],
    enabled: !!project,
    queryFn: async (): Promise<AgentsBody> => {
      const res = await apiFetch(`/api/v1/projects/${project}/agents`)
      if (!res.ok) throw new Error(await problemOf(res))
      return res.json()
    },
    retry: false,
  })
  const [picked, setPicked] = useState<string | null>(null)
  const [creating, setCreating] = useState(false)
  useEffect(() => {
    setCreating(false)
    setPicked(project ? sessionStorage.getItem(PICKED(project)) : null)
  }, [project])
  const pick = (id: string | null) => {
    setPicked(id)
    setCreating(false)
    if (project) {
      if (id) sessionStorage.setItem(PICKED(project), id)
      else sessionStorage.removeItem(PICKED(project))
    }
  }
  const refresh = () => client.invalidateQueries({ queryKey: ['agents', project] })
  const body = q.data
  const agent = body?.agents.find((a) => a.id === picked) ?? null

  return (
    <>
      <div className="page-head">
        <h2 className="page-title">Agents</h2>
        <p className="page-sub">
          Focused agents of this project: each does one kind of job — check a deployment, debug a failure, write a
          report — with the project&apos;s knowledge, its own commands and credentials{text('agents.place', '')}.
        </p>
      </div>
      {!project && (
        <p className="empty" style={{ marginTop: '1rem' }}>
          {text('no-project', 'Set the project up first.')}
        </p>
      )}
      {project && q.isPending && <p className="muted small">Loading agents…</p>}
      {project && q.isError && (
        <p className="alert" role="alert">
          {String(q.error.message)}
        </p>
      )}
      {project && body && (
        <div className="agents-layout" style={{ marginTop: '1rem' }}>
          <aside className="agents-list" aria-label="Agents" data-testid="agents-list">
            {body.can_manage && (
              <button
                type="button"
                className="btn btn-primary"
                data-testid="new-agent"
                onClick={() => {
                  setCreating(true)
                  setPicked(null)
                }}
              >
                New agent
              </button>
            )}
            {body.agents.length === 0 && (
              <p className="empty small">
                No agent yet.{' '}
                {body.can_manage
                  ? 'Create one here, or ask in a chat to turn what you discussed into one.'
                  : 'A project admin creates them; you can ask for one in a chat.'}
              </p>
            )}
            {body.agents.map((a) => (
              <button
                key={a.id}
                type="button"
                className={`agent-item${a.id === picked ? ' active' : ''}`}
                aria-current={a.id === picked ? 'page' : undefined}
                data-testid={`agent-${a.name}`}
                onClick={() => pick(a.id)}
              >
                <span className="agent-item-name">{a.name}</span>
                {a.description && <span className="agent-item-desc small">{a.description}</span>}
                <span className="agent-item-meta small">
                  <Slot name="agent-list.tags" tags={a.tags} />
                  {a.place_problem && <span className="pill warn">{a.place_problem}</span>}
                  {!a.ready && <span className="pill warn">needs values</span>}
                  {(a.schedules ?? 0) > 0 && <span className="pill">scheduled</span>}
                  {(a.runs ?? 0) > 0 && (
                    <span className="faint">
                      {a.runs} run{a.runs === 1 ? '' : 's'}
                    </span>
                  )}
                </span>
              </button>
            ))}
          </aside>
          <div className="agents-main">
            {creating && body.can_manage && (
              <AgentEditor
                project={project}
                hidden={body.hidden}
                onSaved={(id) => {
                  void refresh()
                  pick(id)
                }}
                onCancel={() => setCreating(false)}
              />
            )}
            {!creating && agent && (
              <AgentDetail
                key={agent.id}
                project={project}
                agent={agent}
                canManage={body.can_manage}
                shared={body.mode === 'shared'}
                hidden={body.hidden}
                onChanged={() => void refresh()}
                onDeleted={() => {
                  pick(null)
                  void refresh()
                }}
              />
            )}
            {!creating && !agent && body.agents.length > 0 && (
              <p className="empty">Pick an agent to run it or see its runs.</p>
            )}
          </div>
        </div>
      )}
    </>
  )
}

function AgentDetail({
  project,
  agent,
  canManage,
  shared,
  hidden,
  onChanged,
  onDeleted,
}: {
  project: string
  agent: AgentRow
  canManage: boolean
  shared: boolean
  hidden: string
  onChanged: () => void
  onDeleted: () => void
}) {
  const tabContext: AgentTabContext = { project, agent, hidden, canManage, onSaved: () => onChanged() }
  const extraTabs = tabsOf('agent', tabContext)
  // An agent that is not ready opens where its values are given, when a tab is for that.
  const [tab, setTab] = useState<string>(agent.ready ? 'runs' : (extraTabs[0]?.id ?? 'runs'))
  const [error, setError] = useState<string | null>(null)
  async function remove() {
    const runs = agent.runs ?? 0
    const yes = await confirmDialog({
      title: `Delete ${agent.name}?`,
      body: `Its schedules and every run of it are deleted too${runs ? ` (${runs} you can see)` : ''}. This cannot be undone.`,
      confirm: 'Delete agent',
      danger: true,
    })
    if (!yes) return
    const res = await apiFetch(`/api/v1/projects/${project}/agents/${agent.id}`, { method: 'DELETE' })
    if (!res.ok) setError(await problemOf(res))
    else onDeleted()
  }
  return (
    <section className="card" data-testid="agent-detail">
      <div className="card-body">
        <div className="row between">
          <h3 className="card-title">{agent.name}</h3>
          {canManage && (
            <button type="button" className="btn btn-ghost btn-sm" onClick={() => void remove()}>
              Delete agent
            </button>
          )}
        </div>
        {agent.description && <p className="muted small">{agent.description}</p>}
        <p className="small faint">
          {agent.commands
            ? `Runs commands ${phrase('agent.commands-place', { agent, shared }, ({ shared: team }) => (team ? 'nowhere: not on a server people sign in to' : 'on this machine'))}${agent.allowed_commands.includes('*') ? ' — any command' : agent.allowed_commands.length ? ` — only ${agent.allowed_commands.map((c) => `“${c}”`).join(', ')}` : ' — none allowed until prefixes or “*” are added'}.`
            : 'Runs no commands.'}
        </p>
        {error && (
          <p className="alert" role="alert">
            {error}
          </p>
        )}
        <div className="tabs" role="tablist" style={{ marginTop: '0.75rem' }}>
          {[
            { id: 'runs', label: 'Runs', order: 0 },
            { id: 'definition', label: 'Definition', order: 20 },
            { id: 'schedules', label: 'Schedules', order: 30 },
            ...extraTabs,
          ]
            .sort((a, b) => a.order - b.order)
            .map(({ id, label }) => (
            <button
              key={id}
              type="button"
              role="tab"
              className="tab"
              aria-selected={tab === id}
              onClick={() => setTab(id)}
              data-testid={`agent-tab-${id}`}
            >
              {label}
            </button>
          ))}
        </div>
        {tab === 'runs' && (
          <div className="agent-runs-frame">
            <AskPanel
              agent={{
                id: agent.id,
                name: agent.name,
                description: agent.description,
                team: shared,
                notReady: notReady(agent),
                placeTags: agent.commands || agent.servers.length > 0 ? agent.tags : null,
              }}
            />
          </div>
        )}
        {tab === 'definition' &&
          (canManage ? (
            <AgentEditor project={project} hidden={hidden} agent={agent} onSaved={() => onChanged()} />
          ) : (
            <AgentReadOnly agent={agent} />
          ))}
        {extraTabs.find((t) => t.id === tab)?.render(tabContext)}
        {tab === 'schedules' && <Schedules project={project} agent={agent} canManage={canManage} />}
      </div>
    </section>
  )
}


function AgentReadOnly({ agent }: { agent: AgentRow }) {
  return (
    <div className="stack" data-testid="agent-readonly">
      <p className="label">Instructions</p>
      <pre className="code-block agent-instructions">{agent.instructions}</pre>
      {agent.variables.length > 0 && (
        <p className="small">
          Variables:{' '}
          {agent.variables
            .map(
              (v) =>
                `${v.name}${v.secret ? ' (secret)' : ''}${v.file ? ' (file)' : ''}${v.optional ? ' (optional)' : ''}${phrase('agent.variable-who', v, (x) => (x.set || x.optional ? '' : ' — not set yet'))}`,
            )
            .join(', ')}
        </p>
      )}
      {agent.servers.length > 0 && (
        <p className="small">Its MCP servers: {agent.servers.map((s) => s.name).join(', ')}</p>
      )}
      <p className="hint">Only a project admin changes an agent.</p>
    </div>
  )
}

interface VarRow {
  key: string
  name: string
  secret: boolean
  /** Members use this value unless they give their own. */
  inherit: boolean
  /** A file variable: a text box, kept exactly. */
  file: boolean
  /** A run may start without a value for this variable. */
  optional: boolean
  value: string
  /** It held the hidden marker (a stored secret) when focused. */
  wasHidden?: boolean
  /** A stored secret shown on purpose (Hide puts the marker back). */
  revealed?: boolean
}

const EXAMPLE_SERVERS = `{
  "mcpServers": {}
}`

/** Create (no `agent`) or edit an agent. */
function AgentEditor({
  project,
  hidden,
  agent,
  onSaved,
  onCancel,
}: {
  project: string
  hidden: string
  agent?: AgentRow
  onSaved: (id: string) => void
  onCancel?: () => void
}) {
  const [name, setName] = useState(agent?.name ?? '')
  const [description, setDescription] = useState(agent?.description ?? '')
  const [instructions, setInstructions] = useState(agent?.instructions ?? '')
  const [tags, setTags] = useState((agent?.tags ?? []).filter((t) => t !== 'default').join(', '))
  // A new agent runs no command until it is told to.
  const [commands, setCommands] = useState(agent?.commands ?? false)
  const [allowed, setAllowed] = useState((agent?.allowed_commands ?? []).join('\n'))
  const [maxCalls, setMaxCalls] = useState(String(agent?.max_calls ?? 40))
  const [model, setModel] = useState(agent?.model ?? '')
  const [effort, setEffort] = useState(agent?.effort ?? '')
  // The chat's models, to pick the agent's by name.
  const chatModels = useQuery({
    queryKey: ['agent-model-list', project],
    queryFn: async (): Promise<{ models: ModelInfoView[] } | null> => {
      const res = await apiFetch('/api/v1/models')
      return res.ok ? res.json() : null
    },
    retry: false,
  })
  const [vars, setVars] = useState<VarRow[]>(
    (agent?.variables ?? []).map((v, i) => ({
      key: `v${i}`,
      name: v.name,
      secret: v.secret,
      inherit: v.inherit !== false,
      file: v.file === true,
      optional: v.optional === true,
      value: v.value ?? '',
    })),
  )
  const change = (key: string, patch: Partial<VarRow>) =>
    setVars((all) => all.map((x) => (x.key === key ? { ...x, ...patch } : x)))
  async function reveal(v: VarRow) {
    if (!agent) return
    setError(null)
    try {
      change(v.key, { value: await revealValue(project, agent.id, v.name), revealed: true, wasHidden: false })
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e))
    }
  }
  const [servers, setServers] = useState(
    agent?.mcp_servers ? JSON.stringify(agent.mcp_servers, null, 2) : EXAMPLE_SERVERS,
  )
  const [error, setError] = useState<string | null>(null)
  const [saved, setSaved] = useState(false)
  const [busy, setBusy] = useState(false)

  async function save() {
    setError(null)
    setSaved(false)
    let mcp: unknown
    try {
      mcp = servers.trim() ? JSON.parse(servers) : { mcpServers: {} }
    } catch (e) {
      setError(`MCP servers: not JSON (${e instanceof Error ? e.message : String(e)})`)
      return
    }
    const body = {
      name,
      description,
      instructions,
      tags: tags
        .split(',')
        .map((t) => t.trim())
        .filter(Boolean),
      commands,
      allowed_commands: allowed
        .split('\n')
        .map((a) => a.trim())
        .filter(Boolean),
      max_calls: Number(maxCalls) || 40,
      model: model.trim() || null,
      effort: effort.trim() || null,
      variables: vars
        .filter((v) => v.name.trim())
        .map((v) => ({
          name: v.name.trim(),
          secret: v.secret,
          inherit: v.inherit,
          file: v.file,
          optional: v.optional,
          value: v.value,
        })),
      mcp_servers: mcp,
    }
    setBusy(true)
    try {
      const res = await apiFetch(
        agent ? `/api/v1/projects/${project}/agents/${agent.id}` : `/api/v1/projects/${project}/agents`,
        { method: agent ? 'PUT' : 'POST', body: JSON.stringify(body) },
      )
      if (!res.ok) {
        setError(await problemOf(res))
        return
      }
      const out = (await res.json()) as AgentRow
      setSaved(true)
      if (out.mcp_servers) setServers(JSON.stringify(out.mcp_servers, null, 2))
      setVars(
        out.variables.map((v, i) => ({
          key: `v${i}`,
          name: v.name,
          secret: v.secret,
          inherit: v.inherit !== false,
          file: v.file === true,
          optional: v.optional === true,
          value: v.value ?? '',
        })),
      )
      onSaved(out.id)
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e))
    } finally {
      setBusy(false)
    }
  }

  return (
    <form
      className="agent-editor"
      data-testid="agent-editor"
      onSubmit={(e) => {
        e.preventDefault()
        void save()
      }}
    >
      {!agent && <h3 className="card-title">New agent</h3>}
      <div className="field">
        <label className="label" htmlFor="agent-name">
          Name
        </label>
        <input
          id="agent-name"
          className="input"
          required
          value={name}
          onChange={(e) => setName(e.target.value)}
          placeholder="Deploy checker"
        />
      </div>
      <div className="field">
        <label className="label" htmlFor="agent-description">
          Description
        </label>
        <input
          id="agent-description"
          className="input"
          value={description}
          onChange={(e) => setDescription(e.target.value)}
          placeholder="Says whether staging and production are healthy, and why not"
        />
      </div>
      <div className="field">
        <label className="label" htmlFor="agent-instructions">
          Instructions
        </label>
        <textarea
          id="agent-instructions"
          className="input"
          rows={10}
          required
          value={instructions}
          onChange={(e) => setInstructions(e.target.value)}
          placeholder="Its job, where to look and how (hosts, namespaces, dashboards, log commands), what it may change, and what its answer must contain."
        />
      </div>
      <Slot name="agent-editor.tags" value={tags} onChange={setTags} />
      <label className="checkbox">
        <input type="checkbox" checked={commands} onChange={(e) => setCommands(e.target.checked)} /> Runs commands
      </label>
      {commands && (
        <div className="field">
          <label className="label" htmlFor="agent-allowed">
            Allowed commands (optional, one prefix a line)
          </label>
          <textarea
            id="agent-allowed"
            className="input"
            rows={3}
            value={allowed}
            onChange={(e) => setAllowed(e.target.value)}
            placeholder={'kubectl get\nkubectl logs\ncurl'}
          />
          <p className="hint">
            Empty: any command the agent decides on. With entries, every part of a command line must begin with one of
            them; <code>$(…)</code>, backticks and redirection are refused.
          </p>
        </div>
      )}
      <fieldset className="field">
        <legend className="label">Variables</legend>
        <p className="hint">
          Set in every command&apos;s environment (<code>$NAME</code>). The agent is told the names, never a secret&apos;s
          value; a stored secret stays hidden until you press Show — leave it as it is to keep it. A{' '}
          <strong>file</strong> variable is a text box kept exactly as pasted (a kubeconfig, a key, a JSON credential):
          each command gets <code>$NAME</code> as the path of a file holding it. With <strong>members use it</strong>{' '}
          on, the value you give is everyone&apos;s unless they give their own under Your values; leave the value empty, or
          turn it off, and each member gives their own before their run starts.
        </p>
        {vars.map((v) => {
          const label = `Value of ${v.name || 'variable'}`
          const stored = !!agent && v.secret && v.value === hidden && !v.wasHidden
          const focus = () => {
            if (v.value === hidden) change(v.key, { value: '', wasHidden: true })
          }
          // Left empty: the stored secret is kept.
          const blur = () => {
            if (v.wasHidden && v.value === '') change(v.key, { value: hidden, wasHidden: false })
          }
          return (
            <div className="agent-var" key={v.key} data-testid="agent-variable">
              <div className="agent-var-row">
                <input
                  className="input agent-var-name"
                  aria-label="Variable name"
                  value={v.name}
                  placeholder={v.file ? 'KUBECONFIG' : 'DEPLOY_HOST'}
                  onChange={(e) => change(v.key, { name: e.target.value })}
                />
                {!v.file && (
                  <input
                    className="input agent-var-value"
                    aria-label={label}
                    type={v.secret && !v.revealed ? 'password' : 'text'}
                    {...secretField(v.secret && !v.revealed)}
                    value={v.value}
                    placeholder={v.value === '' ? (v.optional ? 'optional (no value)' : 'no value yet') : undefined}
                    onFocus={focus}
                    onBlur={blur}
                    onChange={(e) => change(v.key, { value: e.target.value })}
                  />
                )}
                <label className="checkbox small">
                  <input
                    type="checkbox"
                    checked={v.secret}
                    onChange={(e) => change(v.key, { secret: e.target.checked })}
                  />{' '}
                  secret
                </label>
                <label className="checkbox small" title="A text box kept exactly; commands get $NAME as a file's path">
                  <input
                    type="checkbox"
                    aria-label={`${v.name || 'variable'} is a file`}
                    checked={v.file}
                    onChange={(e) => change(v.key, { file: e.target.checked })}
                  />{' '}
                  file
                </label>
                <label className="checkbox small" title="Runs may start without a value for this variable">
                  <input
                    type="checkbox"
                    aria-label={`${v.name || 'variable'} is optional`}
                    checked={v.optional}
                    onChange={(e) => change(v.key, { optional: e.target.checked })}
                  />{' '}
                  optional
                </label>
                <Slot name="agent-editor.variable" v={v} change={change} />
                {stored && (
                  <button
                    type="button"
                    className="btn btn-ghost btn-sm"
                    aria-label={`Show ${v.name}`}
                    onClick={() => void reveal(v)}
                  >
                    Show
                  </button>
                )}
                {v.revealed && (
                  <button
                    type="button"
                    className="btn btn-ghost btn-sm"
                    aria-label={`Hide ${v.name}`}
                    onClick={() => change(v.key, { value: hidden, revealed: false })}
                  >
                    Hide
                  </button>
                )}
                <button
                  type="button"
                  className="btn btn-ghost btn-sm"
                  aria-label={`Remove ${v.name || 'variable'}`}
                  onClick={() => setVars(vars.filter((x) => x.key !== v.key))}
                >
                  Remove
                </button>
              </div>
              {v.file && (
                <FileValue
                  label={label}
                  value={v.value}
                  placeholder={
                    v.value === ''
                      ? v.optional
                        ? 'Paste the file here (optional)'
                        : 'Paste the file here (no value yet)'
                      : undefined
                  }
                  onFocus={focus}
                  onBlur={blur}
                  onChange={(x) => change(v.key, { value: x })}
                />
              )}
            </div>
          )
        })}
        <button
          type="button"
          className="btn btn-ghost btn-sm"
          onClick={() =>
            setVars([
              ...vars,
              { key: `n${Date.now()}`, name: '', secret: true, inherit: true, file: false, optional: false, value: '' },
            ])
          }
        >
          Add variable
        </button>
      </fieldset>
      <div className="field">
        <label className="label" htmlFor="agent-servers">
          Its own MCP servers
        </label>
        <textarea
          id="agent-servers"
          className="input mono"
          rows={5}
          value={servers}
          onChange={(e) => setServers(e.target.value)}
        />
        <p className="hint">
          The <code>mcpServers</code> JSON (as on MCP servers). A command server runs where the agent&apos;s commands run;
          one with a <code>url</code> is called from {PRODUCT}. Secrets show as <code>{hidden}</code> and are kept when saved
          back.
        </p>
      </div>
      <div className="row">
        <div className="field">
          <label className="label" htmlFor="agent-calls">
            Model calls per message
          </label>
          <input
            id="agent-calls"
            className="input"
            type="number"
            min={1}
            max={150}
            value={maxCalls}
            onChange={(e) => setMaxCalls(e.target.value)}
          />
        </div>
        <div className="field">
          <span className="label">Model (optional)</span>
          <ModelSelect
            models={chatModels.data?.models ?? []}
            value={model}
            allowCustom
            label="Model (optional)"
            empty={{ name: 'The chat’s model' }}
            onChange={setModel}
          />
        </div>
        <div className="field">
          <label className="label" htmlFor="agent-effort">
            Effort (optional)
          </label>
          <input
            id="agent-effort"
            className="input"
            value={effort}
            onChange={(e) => setEffort(e.target.value)}
            placeholder="low, medium, high"
          />
        </div>
      </div>
      {agent && agent.missing.length > 0 && (
        <p className="notice small" data-testid="agent-missing">
          Each member (you too) gives a value for {agent.missing.join(', ')} under Your values before their run starts.
        </p>
      )}
      {error && (
        <p className="alert" role="alert">
          {error}
        </p>
      )}
      <div className="row">
        <button type="submit" className="btn btn-primary" disabled={busy} data-testid="save-agent">
          {agent ? 'Save' : 'Create agent'}
        </button>
        {onCancel && (
          <button type="button" className="btn btn-ghost" onClick={onCancel}>
            Cancel
          </button>
        )}
        {saved && <span className="small faint">Saved.</span>}
      </div>
    </form>
  )
}

export function Schedules({ project, agent, canManage }: { project: string; agent: AgentRow; canManage: boolean }) {
  const base = `/api/v1/projects/${project}/agents/${agent.id}/schedules`
  const client = useQueryClient()
  const q = useQuery({
    queryKey: ['agent-schedules', agent.id],
    queryFn: async (): Promise<{ schedules: Schedule[] }> => {
      const res = await apiFetch(base)
      if (!res.ok) throw new Error(await problemOf(res))
      return res.json()
    },
    retry: false,
  })
  const [mode, setMode] = useState<'daily' | 'interval'>('daily')
  const [at, setAt] = useState('09:00')
  const [every, setEvery] = useState('60')
  const [message, setMessage] = useState('')
  const [error, setError] = useState<string | null>(null)
  const refresh = () => client.invalidateQueries({ queryKey: ['agent-schedules', agent.id] })

  async function add() {
    setError(null)
    const res = await apiFetch(base, {
      method: 'POST',
      body: JSON.stringify({ mode, at, every_minutes: Number(every), message }),
    })
    if (!res.ok) setError(await problemOf(res))
    else {
      setMessage('')
      void refresh()
    }
  }
  async function toggle(s: Schedule) {
    setError(null)
    const res = await apiFetch(`${base}/${s.id}`, {
      method: 'PUT',
      body: JSON.stringify({ mode: s.mode, at: s.at, every_minutes: s.every_minutes, message: s.message, enabled: !s.enabled }),
    })
    if (!res.ok) setError(await problemOf(res))
    void refresh()
  }
  async function remove(s: Schedule) {
    const yes = await confirmDialog({
      title: 'Delete this schedule?',
      body: 'Its past runs stay.',
      confirm: 'Delete schedule',
      danger: true,
    })
    if (!yes) return
    const res = await apiFetch(`${base}/${s.id}`, { method: 'DELETE' })
    if (!res.ok) setError(await problemOf(res))
    void refresh()
  }

  return (
    <div className="stack" data-testid="agent-schedules">
      <p className="hint">
        A scheduled run starts from its message at the time set (UTC), belongs to whoever set the schedule and reads
        with their access; a run missed while {PRODUCT} was off runs once when it is back.
      </p>
      {error && (
        <p className="alert" role="alert">
          {error}
        </p>
      )}
      {q.isPending && <p className="muted small">Loading…</p>}
      {q.data && q.data.schedules.length === 0 && <p className="empty small">No schedule.</p>}
      {q.data && q.data.schedules.length > 0 && (
        <div className="usage-table-wrap">
          <table className="usage-table">
          <thead>
            <tr>
              <th>When</th>
              <th>Message</th>
              <th>Owner</th>
              <th>Last run</th>
              {canManage && <th />}
            </tr>
          </thead>
          <tbody>
            {q.data.schedules.map((s) => (
              <tr key={s.id} data-testid="agent-schedule">
                <td>
                  {s.mode === 'daily' ? `daily at ${s.at} UTC` : `every ${s.every_minutes} min`}
                  {!s.enabled && <span className="pill warn">off</span>}
                </td>
                <td className="small">{s.message}</td>
                <td className="small">{s.owner_name ?? '—'}</td>
                <td className="small">
                  {/* A new schedule starts its clock at creation: it has run only once it made a run. */}
                  {s.last_run_at && s.last_chat_id ? new Date(s.last_run_at).toLocaleString() : 'not yet'}
                  {s.last_skipped && <div className="faint">{s.last_skipped}</div>}
                </td>
                {canManage && (
                  <td>
                    <button type="button" className="btn btn-ghost btn-sm" onClick={() => void toggle(s)}>
                      {s.enabled ? 'Turn off' : 'Turn on'}
                    </button>
                    <button type="button" className="btn btn-ghost btn-sm" onClick={() => void remove(s)}>
                      Delete
                    </button>
                  </td>
                )}
              </tr>
            ))}
          </tbody>
        </table>
        </div>
      )}
      {canManage ? (
        <form
          className="stack"
          onSubmit={(e) => {
            e.preventDefault()
            void add()
          }}
        >
          <div className="row">
            <select className="input" value={mode} onChange={(e) => setMode(e.target.value as 'daily' | 'interval')}>
              <option value="daily">Daily at</option>
              <option value="interval">Every N minutes</option>
            </select>
            {mode === 'daily' ? (
              <input className="input" type="time" value={at} onChange={(e) => setAt(e.target.value)} aria-label="Time (UTC)" />
            ) : (
              <input
                className="input"
                type="number"
                min={15}
                value={every}
                onChange={(e) => setEvery(e.target.value)}
                aria-label="Every how many minutes"
              />
            )}
          </div>
          <textarea
            className="input"
            rows={2}
            required
            value={message}
            onChange={(e) => setMessage(e.target.value)}
            placeholder="What each scheduled run is asked, e.g. Check staging and production health and report."
            aria-label="Message"
          />
          <button type="submit" className="btn btn-primary btn-sm" data-testid="add-schedule">
            Add schedule
          </button>
        </form>
      ) : (
        <p className="hint">Only a project admin sets schedules.</p>
      )}
    </div>
  )
}
