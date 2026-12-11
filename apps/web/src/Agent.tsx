// SPDX-License-Identifier: Apache-2.0
import { ContextMeter, type ContextUse } from './ContextMeter'
import { useRef, useState } from 'react'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { apiFetch } from './session'
import { usePaged } from './ui'
import { PRODUCT } from './product'
import SlackDms from './SlackDms'
import { text } from './registry'

// where Korestra looks is the owner's choice,
// and an agent does the reading — these cards show both.

type SearchMode = 'links' | 'dynamic'

/** "Where Korestra looks": only the given sources (default), or dynamic search. */
export function SearchModeCard({ projectId, disabled = false }: { projectId: string; disabled?: boolean }) {
  const queryClient = useQueryClient()
  const query = useQuery({
    queryKey: ['project', projectId, 'search-mode'],
    queryFn: async (): Promise<SearchMode> => {
      const res = await apiFetch(`/api/v1/projects/${projectId}`)
      if (!res.ok) throw new Error(`project unavailable (${res.status})`)
      const data = (await res.json()) as { search_mode?: string }
      return data.search_mode === 'dynamic' ? 'dynamic' : 'links'
    },
  })
  const [error, setError] = useState<string | null>(null)
  const save = useMutation({
    mutationFn: async (mode: SearchMode) => {
      const res = await apiFetch(`/api/v1/projects/${projectId}/search-mode`, {
        method: 'PUT',
        body: JSON.stringify({ mode }),
      })
      const data = await res.json().catch(() => ({}))
      if (!res.ok) throw new Error(data.error ?? `not saved (${res.status})`)
      return mode
    },
    onSuccess: (mode) => {
      setError(null)
      queryClient.setQueryData(['project', projectId, 'search-mode'], mode)
    },
    onError: (e: Error) => setError(e.message),
  })
  const mode = query.data ?? 'links'
  const option = (value: SearchMode, label: string, hint: string) => (
    <label className="radio-row">
      <input
        type="radio"
        name={`search-mode-${projectId}`}
        data-testid={`search-mode-${value}`}
        checked={mode === value}
        disabled={disabled || save.isPending || query.isLoading}
        onChange={() => save.mutate(value)}
      />
      <span>
        <strong>{label}</strong>
        <br />
        <span className="muted small">{hint}</span>
      </span>
    </label>
  )
  return (
    <section className="card" aria-label={`Where ${PRODUCT} looks`}>
      <div className="card-body">
        <h3>Where {PRODUCT} looks</h3>
        {option(
          'links',
          'Only the sources I gave',
          'Within each link, only what it points at: a folder or page and what is under it, a path in a repository, an issue and its children, a message and its thread.',
        )}
        {option(
          'dynamic',
          'My sources first, then search everywhere my tokens can read',
          text('agent.search.dynamic', 'The agent may also search other spaces, projects, repositories and channels for this project, with the project’s logins.'),
        )}
        <SlackDms projectId={projectId} disabled={disabled} />
        {error && (
          <p className="error small" role="alert">
            {error}
          </p>
        )}
      </div>
    </section>
  )
}


export interface AgentRun {
  id: string
  trigger: string
  status: 'running' | 'done' | 'stopped' | 'failed'
  model_calls: number
  /** One model call may ask for several tools at once. */
  tool_calls?: number
  references_stored: number
  proposals: number
  published: number
  conflicts: number
  set_aside: number
  compactions: number
  context_peak: number
  /** How full its context is: now while it runs, at its last step after.
   * */
  context?: ContextUse | null
  summary: string
  notes: string
  error: string | null
  started_at: string
  finished_at: string | null
}

interface AgentStep {
  n: number
  kind: string
  tool: string
  detail: string
  outcome: string
}

export interface AgentRuns {
  running: boolean
  rag_locked?: boolean
  rag_lock_reason?: string | null
  runs: AgentRun[]
  latest_steps: AgentStep[]
}

const plural = (n: number, one: string, many: string) => `${n} ${n === 1 ? one : many}`

/** Why a run started, in words. */
const TRIGGER: Record<string, string> = {
  schedule: 'scheduled',
  manual: 'started by you',
  continue: 'continuing the last run',
  rebuild: 'memory rebuild',
  faq: 'frequent questions',
  verify: 'checking conflicts',
}

/** The project agent: run it now, see its last runs and what it did. */
export function AgentCard({ projectId, disabled = false }: { projectId: string; disabled?: boolean }) {
  const queryClient = useQueryClient()
  const [notice, setNotice] = useState<string | null>(null)
  const [showSteps, setShowSteps] = useState(false)
  const query = useQuery({
    queryKey: ['agent-runs', projectId],
    queryFn: async (): Promise<AgentRuns> => {
      const res = await apiFetch(`/api/v1/projects/${projectId}/agent/runs`)
      if (!res.ok) throw new Error(`agent runs unavailable (${res.status})`)
      return (await res.json()) as AgentRuns
    },
    refetchInterval: (q) => (q.state.data?.running ? 5000 : false),
  })
  const run = useMutation({
    mutationFn: async () => {
      const res = await apiFetch(`/api/v1/projects/${projectId}/agent/run`, {
        method: 'POST',
        body: JSON.stringify({}),
      })
      const data = await res.json().catch(() => ({}))
      if (!res.ok) throw new Error(data.detail ?? data.error ?? `not started (${res.status})`)
      return data as { started: boolean; model?: string }
    },
    onSuccess: (data) => {
      setNotice(
        data.started
          ? `The agent is reading the project's sources with ${data.model ?? 'the configured model'}.`
          : 'A run is already going for this project.',
      )
      queryClient.invalidateQueries({ queryKey: ['agent-runs', projectId] })
    },
    onError: (e: Error) => setNotice(`Not started: ${e.message}`),
  })
  const data = query.data
  const latest = data?.runs[0]
  return (
    <section className="card" aria-label="Agent">
      <div className="card-body">
        <h3>Agent</h3>
        <p className="muted small">
          The agent reads the project&apos;s sources with tools and decides what to keep as a reference, what becomes
          project memory and what to ignore. It runs at the project&apos;s scheduled time, or now.
        </p>
        {data?.rag_locked && (
          <p className="callout warn" role="status" data-testid="agent-rag-locked">
            <span>
              <strong>Agent runs are locked:</strong>{' '}
              {data.rag_lock_reason ?? 'RAG conversion is in progress for this project.'}
            </span>
          </p>
        )}
        <button
          type="button"
          className="btn btn-primary btn-sm"
          disabled={disabled || run.isPending || data?.running || data?.rag_locked}
          onClick={() => run.mutate()}
        >
          {data?.rag_locked ? 'Locked during RAG conversion' : data?.running ? 'Agent is running…' : 'Run agent now'}
        </button>
        {notice && <p className="small side-note">{notice}</p>}
        {latest ? (
          <div className="agent-latest" data-testid="agent-latest" data-status={latest.status}>
            <p className="small">
              <strong>
                {latest.status === 'running'
                  ? 'Running'
                  : latest.status === 'done'
                    ? 'Last run finished'
                    : latest.status === 'stopped'
                      ? 'Last run stopped at its limit'
                      : 'Last run failed'}
              </strong>
              {latest.status !== 'running' && latest.finished_at
                ? ` ${new Date(latest.finished_at).toLocaleString()}`
                : ''}{' '}
              ({TRIGGER[latest.trigger] ?? latest.trigger}, started {new Date(latest.started_at).toLocaleString()}):{' '}
              {plural(latest.model_calls, 'model call', 'model calls')}
              {latest.tool_calls !== undefined ? ` (${plural(latest.tool_calls, 'tool call', 'tool calls')})` : ''} ·{' '}
              {latest.references_stored} kept as references · {plural(latest.proposals, 'statement', 'statements')}{' '}
              proposed · {latest.published} published · {plural(latest.conflicts, 'conflict', 'conflicts')} ·{' '}
              {latest.set_aside} set aside
              {latest.compactions > 0 ? ` · compacted ${latest.compactions}×` : ''}
            </p>
            {latest.context && (
              <p className="small" data-testid="agent-context">
                {latest.status === 'running' ? 'Now: ' : 'At its last step: '}
                <ContextMeter use={latest.context} kind="agent" peak={latest.context_peak} />
              </p>
            )}
            {latest.summary && <p className="small">{latest.summary}</p>}
            {latest.notes && (
              <p className="muted small">
                Notes for next time: {latest.notes}
              </p>
            )}
            {latest.error && (
              <p className="error small" role="alert">
                {latest.error}
              </p>
            )}
            {data && data.latest_steps.length > 0 && (
              <>
                <button type="button" className="btn btn-ghost btn-sm" onClick={() => setShowSteps((s) => !s)}>
                  {showSteps ? 'Hide' : 'Show'} {plural(data.latest_steps.length, 'step', 'steps')}
                </button>
                {showSteps && (
                  <ol className="agent-steps small">
                    {data.latest_steps.map((s) =>
                      s.kind === 'thinking' ? (
                        // What the model reasoned before its next calls.
                        <li key={s.n} data-testid="agent-step-thinking">
                          <details className="msg-thinking">
                            <summary>Thinking</summary>
                            <div className="msg-thinking-body agent-step-text">{s.detail}</div>
                          </details>
                        </li>
                      ) : s.kind === 'reply' ? (
                        // What it wrote instead of a tool call.
                        <li key={s.n} data-testid="agent-step-reply">
                          <span className="muted">The model wrote:</span>
                          <div className="agent-step-text">{s.detail}</div>
                          {s.outcome && <span className="muted">→ {s.outcome}</span>}
                        </li>
                      ) : (
                        <li key={s.n}>
                          <code>{s.tool || s.kind}</code> {s.detail && <span className="muted">{s.detail}</span>} →{' '}
                          {s.outcome}
                        </li>
                      ),
                    )}
                  </ol>
                )}
              </>
            )}
          </div>
        ) : (
          query.isSuccess && <p className="muted small">The agent has not run for this project yet.</p>
        )}
      </div>
    </section>
  )
}

interface Instructions {
  always: string
  next: string
  max_chars: number
  next_set_at: string | null
}

/**
 * What the agent is told:
 * on every run, and on the next run only (cleared once a run has used it).
 */
export function InstructionsCard({ projectId, disabled = false }: { projectId: string; disabled?: boolean }) {
  const queryClient = useQueryClient()
  const query = useQuery({
    queryKey: ['agent-instructions', projectId],
    queryFn: async (): Promise<Instructions> => {
      const res = await apiFetch(`/api/v1/projects/${projectId}/agent/instructions`)
      if (!res.ok) throw new Error(`instructions unavailable (${res.status})`)
      return (await res.json()) as Instructions
    },
  })
  const [always, setAlways] = useState<string | null>(null)
  const [next, setNext] = useState<string | null>(null)
  const [notice, setNotice] = useState<string | null>(null)
  const save = useMutation({
    mutationFn: async () => {
      const res = await apiFetch(`/api/v1/projects/${projectId}/agent/instructions`, {
        method: 'PUT',
        body: JSON.stringify({ always: always ?? query.data?.always ?? '', next: next ?? query.data?.next ?? '' }),
      })
      const data = await res.json().catch(() => ({}))
      if (!res.ok) throw new Error(data.detail ?? data.error ?? `not saved (${res.status})`)
      return data as Instructions
    },
    onSuccess: (data) => {
      queryClient.setQueryData(['agent-instructions', projectId], data)
      setAlways(null)
      setNext(null)
      setNotice('Saved. The agent reads them at its next run.')
    },
    onError: (e: Error) => setNotice(`Not saved: ${e.message}`),
  })
  const max = query.data?.max_chars ?? 4000
  const alwaysValue = always ?? query.data?.always ?? ''
  const nextValue = next ?? query.data?.next ?? ''
  const dirty = always !== null || next !== null
  return (
    <section className="card" aria-label="Instructions for the agent">
      <div className="card-body">
        <h3>Instructions for the agent</h3>
        <p className="muted small">
          What you want the agent to do or keep in mind — for example a Jira filter or component to search with, a
          folder that matters most, or something to leave alone.
        </p>
        <label className="field">
          <span className="small">
            <strong>Every run</strong> — kept until you change it
          </span>
          <textarea
            className="input"
            aria-label="Every run"
            rows={3}
            maxLength={max}
            value={alwaysValue}
            disabled={disabled || query.isLoading}
            onChange={(e) => setAlways(e.target.value)}
          />
        </label>
        <label className="field">
          <span className="small">
            <strong>Next run only</strong> — used once, then cleared
          </span>
          <textarea
            className="input"
            aria-label="Next run only"
            rows={2}
            maxLength={max}
            value={nextValue}
            disabled={disabled || query.isLoading}
            onChange={(e) => setNext(e.target.value)}
          />
        </label>
        <button
          type="button"
          className="btn btn-primary btn-sm"
          disabled={disabled || !dirty || save.isPending}
          onClick={() => save.mutate()}
        >
          Save instructions
        </button>
        {notice && <p className="small side-note">{notice}</p>}
      </div>
    </section>
  )
}

interface NextRunFile {
  id: string
  filename: string
  role: 'evidence' | 'context' | string
  note: string
  bytes: number
  status: 'waiting' | 'held' | 'removed' | string
  removed_at: string | null
}

interface NextRunList {
  files: NextRunFile[]
  max_files: number
}

function readFileAsBase64(file: File): Promise<string> {
  return new Promise((resolve, reject) => {
    const reader = new FileReader()
    reader.onerror = () => reject(new Error('could not read the selected file'))
    reader.onload = () => {
      const result = String(reader.result ?? '')
      const comma = result.indexOf(',')
      resolve(comma >= 0 ? result.slice(comma + 1) : result)
    }
    reader.readAsDataURL(file)
  })
}

const FILE_STATUS: Record<string, string> = {
  waiting: 'Waiting for the next run',
  held: 'With the current run',
  removed: 'Removed after the run',
}

/**
 * A file for the next scheduled run or Run now:
 * evidence the run may quote, or context for how to do that run. Removed
 * when the run ends.
 */
export function NextRunFilesCard({ projectId, disabled = false }: { projectId: string; disabled?: boolean }) {
  const queryClient = useQueryClient()
  const inputRef = useRef<HTMLInputElement>(null)
  const [role, setRole] = useState<'evidence' | 'context'>('evidence')
  const [note, setNote] = useState('')
  const [notice, setNotice] = useState<string | null>(null)
  const query = useQuery({
    queryKey: ['agent-next-files', projectId],
    queryFn: async (): Promise<NextRunList> => {
      const res = await apiFetch(`/api/v1/projects/${projectId}/agent/next-files`)
      if (!res.ok) throw new Error(`files unavailable (${res.status})`)
      return (await res.json()) as NextRunList
    },
  })
  const upload = useMutation({
    mutationFn: async (file: File) => {
      const content_base64 = await readFileAsBase64(file)
      const res = await apiFetch(`/api/v1/projects/${projectId}/agent/next-files`, {
        method: 'POST',
        body: JSON.stringify({
          filename: file.name,
          media_type: file.type || null,
          content_base64,
          role,
          note,
        }),
      })
      const data = await res.json().catch(() => ({}))
      if (!res.ok) throw new Error(data.detail ?? data.error ?? `not saved (${res.status})`)
      return data as NextRunFile
    },
    onSuccess: (file) => {
      setNote('')
      setNotice(`${file.filename} will be given to the next run, then removed.`)
      queryClient.invalidateQueries({ queryKey: ['agent-next-files', projectId] })
    },
    onError: (e: Error) => setNotice(e.message),
  })
  const takeBack = useMutation({
    mutationFn: async (id: string) => {
      const res = await apiFetch(`/api/v1/projects/${projectId}/agent/next-files/${id}`, { method: 'DELETE' })
      const data = await res.json().catch(() => ({}))
      if (!res.ok) throw new Error(data.detail ?? data.error ?? `not removed (${res.status})`)
    },
    onSuccess: () => {
      setNotice('Taken back. The next run will not see it.')
      queryClient.invalidateQueries({ queryKey: ['agent-next-files', projectId] })
    },
    onError: (e: Error) => setNotice(e.message),
  })
  const files = query.data?.files ?? []
  return (
    <section className="card" aria-label="File for the next run">
      <div className="card-body">
        <h3>File for the next run</h3>
        <p className="muted small">
          A file the project agent reads on its next scheduled run, or when you run it now, and then deletes.
          Evidence may be quoted into memory. Context tells the agent how to do that run and is not a source.
        </p>
        <label className="field">
          <span className="small">How the run should use it</span>
          <select
            className="input"
            aria-label="How the run should use the file"
            value={role}
            disabled={disabled}
            onChange={(e) => setRole(e.target.value === 'context' ? 'context' : 'evidence')}
          >
            <option value="evidence">Evidence — the run may quote it</option>
            <option value="context">Context — for this run only, not a source</option>
          </select>
        </label>
        <label className="field">
          <span className="small">Note (optional)</span>
          <input
            className="input"
            aria-label="Note for the next run file"
            value={note}
            maxLength={500}
            disabled={disabled}
            onChange={(e) => setNote(e.target.value)}
          />
        </label>
        <button
          type="button"
          className="btn btn-primary btn-sm"
          disabled={disabled || upload.isPending}
          onClick={() => inputRef.current?.click()}
        >
          {upload.isPending ? 'Saving…' : 'Choose a file'}
        </button>
        <input
          ref={inputRef}
          type="file"
          className="sr-only"
          aria-label="Choose the file for the next run"
          onChange={(e) => {
            const file = e.target.files?.[0]
            if (file) upload.mutate(file)
            e.target.value = ''
          }}
        />
        {query.isError && <p className="small side-note">Could not load the files for the next run.</p>}
        {files.length > 0 && (
          <ul style={{ marginTop: '0.75rem' }}>
            {files.map((file) => (
              <li key={file.id}>
                <strong>{file.filename}</strong>
                <span className="muted small">
                  {' '}
                  — {file.role === 'context' ? 'context' : 'evidence'} — {FILE_STATUS[file.status] ?? file.status}
                </span>
                {file.note && <div className="small">{file.note}</div>}
                {file.status !== 'removed' && (
                  <button
                    type="button"
                    className="btn btn-sm"
                    disabled={disabled || takeBack.isPending}
                    onClick={() => takeBack.mutate(file.id)}
                  >
                    Take back
                  </button>
                )}
              </li>
            ))}
          </ul>
        )}
        {notice && <p className="small side-note">{notice}</p>}
      </div>
    </section>
  )
}

interface FeedbackItem {
  id: string
  locator: string
  url?: string
}

interface Feedback {
  id: string
  kind: string
  text: string
  target: string
  status: 'open' | 'done' | 'dismissed' | string
  times: number
  first_seen_at: string
  last_seen_at: string
  /** `agent` or `chat`. */
  origin?: string
  chat_id?: string | null
  /** What it rests on, resolved by Korestra: its own links, never model text. */
  items?: FeedbackItem[]
}

const FEEDBACK_KIND: Record<string, string> = {
  finding: 'Finding',
  access: 'Access',
  tool: 'Tool',
  source: 'Source',
  instructions: 'Instructions',
  other: 'Other',
  feature: 'Feature idea',
  connector: 'Connector',
  prompt: 'Prompt',
}

/** The three groups of the card, in order. */
const FEEDBACK_GROUPS: Array<{ id: string; title: string; hint: string; kinds: string[] }> = [
  {
    id: 'findings',
    title: 'Found in the project — check these',
    hint: `Something the agent or a chat read looks wrong or risky. ${PRODUCT} changed nothing: check it, then mark it done.`,
    kinds: ['finding'],
  },
  {
    id: 'needs',
    title: 'What the agent needed',
    hint: 'Access to a repository, project, space or channel, a tool, a source to add. Give it, then mark it done.',
    kinds: ['access', 'tool', 'source', 'instructions', 'other'],
  },
  {
    id: 'ideas',
    title: `Ideas for ${PRODUCT}`,
    hint: `Features, systems to connect, and changes to ${PRODUCT}’s prompts or tool descriptions the agent suggests.`,
    kinds: ['feature', 'connector', 'prompt'],
  },
]

function groupOf(kind: string): string {
  return FEEDBACK_GROUPS.find((g) => g.kinds.includes(kind))?.id ?? 'needs'
}

/** Only links Korestra itself made: http(s), nothing else. */
function safeHref(url?: string): string | undefined {
  return url && /^https?:\/\//i.test(url) ? url : undefined
}

export function useFeedback(projectId: string) {
  return useQuery({
    queryKey: ['agent-feedback', projectId],
    queryFn: async (): Promise<Feedback[]> => {
      const res = await apiFetch(`/api/v1/projects/${projectId}/agent/feedback`)
      if (!res.ok) throw new Error(`feedback unavailable (${res.status})`)
      return ((await res.json()) as { feedback: Feedback[] }).feedback
    },
  })
}

/**
 * At the top of a project while a finding is open:
 * it must not wait unseen in a
 * list of requests.
 */
export function FindingsBanner({ projectId, onOpen }: { projectId: string; onOpen?: () => void }) {
  const query = useFeedback(projectId)
  const open = (query.data ?? []).filter((f) => f.status === 'open' && f.kind === 'finding').length
  if (open === 0) return null
  return (
    <div className="callout warn" role="status" data-testid="findings-banner">
      <div className="callout-body">
        <strong>
          {open} {open === 1 ? 'finding' : 'findings'} to check
        </strong>
        <span className="small">
          The agent read something in this project that looks wrong or risky.{' '}
          {onOpen ? (
            <button type="button" className="link" onClick={onOpen}>
              See Agent feedback
            </button>
          ) : (
            <a href="#agent-feedback">See Agent feedback</a>
          )}
        </span>
      </div>
    </div>
  )
}

/** More than this many characters, or lines, and the text is folded. */
const FOLD_CHARS = 400
const FOLD_LINES = 5

/**
 * A model's text kept whole by the server, shown in four or five lines with a
 * button for the rest. Paragraphs and lists keep their
 * line breaks.
 */
function FoldedText({ id, text }: { id: string; text: string }) {
  const [open, setOpen] = useState(false)
  const long = text.length > FOLD_CHARS || text.split('\n').length > FOLD_LINES
  return (
    <>
      <div
        className={`folded-text${long && !open ? ' clamped' : ''}`}
        data-testid={`feedback-text-${id}`}
      >
        {text}
      </div>
      {long && (
        <button type="button" className="btn btn-ghost btn-sm" onClick={() => setOpen((o) => !o)} aria-expanded={open}>
          {open ? 'Show less' : 'Show more'}
        </button>
      )}
    </>
  )
}

/**
 * What the agent asked the owner for:
 * access it lacked, tools it wished for, sources to add. Text written by a
 * model — shown as text; it changes nothing until the owner acts on it.
 */
export function FeedbackCard({ projectId, disabled = false }: { projectId: string; disabled?: boolean }) {
  const queryClient = useQueryClient()
  const [showHandled, setShowHandled] = useState(false)
  const [error, setError] = useState<string | null>(null)
  const query = useFeedback(projectId)
  const decide = useMutation({
    mutationFn: async ({ id, status }: { id: string; status: string }) => {
      const res = await apiFetch(`/api/v1/projects/${projectId}/agent/feedback/${id}`, {
        method: 'POST',
        body: JSON.stringify({ status }),
      })
      const data = await res.json().catch(() => ({}))
      if (!res.ok) throw new Error(data.detail ?? data.error ?? `not saved (${res.status})`)
    },
    onSuccess: () => {
      setError(null)
      queryClient.invalidateQueries({ queryKey: ['agent-feedback', projectId] })
    },
    onError: (e: Error) => setError(e.message),
  })
  const items = query.data ?? []
  const open = items.filter((f) => f.status === 'open')
  const handled = items.filter((f) => f.status !== 'open')
  const findings = open.filter((f) => f.kind === 'finding').length
  const row = (f: Feedback) => (
    <li
      key={f.id}
      data-testid={`feedback-${f.id}`}
      className={`status-item status-${f.status}${f.kind === 'finding' ? ' finding' : ''}`}
    >
      <p className="small">
        <span className={`msg-tag${f.kind === 'finding' ? ' warn' : ''}`}>
          {FEEDBACK_KIND[f.kind] ?? f.kind}
        </span>
        {f.origin === 'chat' && <span className="muted"> · from a chat</span>}
      </p>
      <div className="small">
        <FoldedText id={f.id} text={f.text} />
      </div>
      {(f.items ?? []).length > 0 && (
        <ul className="feedback-items small">
          {(f.items ?? []).map((item) => {
            const href = safeHref(item.url)
            return (
              <li key={item.id}>
                {href ? (
                  <a href={href} target="_blank" rel="noopener noreferrer">
                    {item.locator}
                  </a>
                ) : (
                  item.locator
                )}
              </li>
            )
          })}
        </ul>
      )}
      <p className="muted small">
        {f.target && <>{f.target} · </>}
        {f.times > 1 ? `asked ${f.times}× · ` : ''}last {new Date(f.last_seen_at).toLocaleString()}
        {f.status !== 'open' && ` · ${f.status}`}
      </p>
      {f.status === 'open' ? (
        <div className="row-actions">
          <button
            type="button"
            className="btn btn-sm"
            disabled={disabled || decide.isPending}
            onClick={() => decide.mutate({ id: f.id, status: 'done' })}
          >
            Mark done
          </button>
          <button
            type="button"
            className="btn btn-ghost btn-sm"
            disabled={disabled || decide.isPending}
            onClick={() => decide.mutate({ id: f.id, status: 'dismissed' })}
          >
            Dismiss
          </button>
        </div>
      ) : (
        <button
          type="button"
          className="btn btn-ghost btn-sm"
          disabled={disabled || decide.isPending}
          onClick={() => decide.mutate({ id: f.id, status: 'open' })}
        >
          Reopen
        </button>
      )}
    </li>
  )
  return (
    <section className="card" aria-label="Agent feedback" id="agent-feedback">
      <div className="card-body">
        <div className="card-title-row">
          <h3>Agent feedback</h3>
          {findings > 0 && <span className="pill degraded">{findings} to check</span>}
        </div>
        <p className="muted small">
          What the agent and chats told you: problems found in the project&apos;s material, what they needed and
          did not have, and ideas for {PRODUCT}. Nothing here changes anything by itself.
        </p>
        {query.isSuccess && open.length === 0 && <p className="muted small">Nothing open.</p>}
        {FEEDBACK_GROUPS.map((g) => {
          const rows = open.filter((f) => groupOf(f.kind) === g.id)
          if (rows.length === 0) return null
          return (
            <div
              key={g.id}
              data-testid={`feedback-${g.id}`}
              className={`feedback-group${g.id === 'findings' ? ' findings' : ''}`}
            >
              <h4>{g.title}</h4>
              <p className="muted small">{g.hint}</p>
              <PagedList items={rows} render={row} />
            </div>
          )
        })}
        {handled.length > 0 && (
          <>
            <button type="button" className="btn btn-ghost btn-sm" onClick={() => setShowHandled((s) => !s)}>
              {showHandled ? 'Hide' : 'Show'} {handled.length} handled
            </button>
            {showHandled && <PagedList items={handled} render={row} />}
          </>
        )}
        {error && (
          <p className="error small" role="alert">
            {error}
          </p>
        )}
      </div>
    </section>
  )
}

/** A list shown five at a time inside its card. */
function PagedList<T>({ items, render }: { items: T[]; render: (item: T) => React.ReactNode }) {
  const { shown, pager } = usePaged(items, 5)
  return (
    <>
      <ul className="status-list">{shown.map(render)}</ul>
      {pager}
    </>
  )
}

interface Learned {
  answering: string
  collecting: string
  learned_at: string | null
  run: string | null
  max_chars: number
}

/**
 * What the project learned by itself:
 * how its questions are answered (read by chat) and what to read and keep
 * (read by the agent). Written by the agent; the owner edits or clears it.
 */
export function LearnedCard({ projectId, disabled = false }: { projectId: string; disabled?: boolean }) {
  const queryClient = useQueryClient()
  const query = useQuery({
    queryKey: ['agent-learned', projectId],
    queryFn: async (): Promise<Learned> => {
      const res = await apiFetch(`/api/v1/projects/${projectId}/agent/learned`)
      if (!res.ok) throw new Error(`learned guidance unavailable (${res.status})`)
      return (await res.json()) as Learned
    },
  })
  const [answering, setAnswering] = useState<string | null>(null)
  const [collecting, setCollecting] = useState<string | null>(null)
  const [notice, setNotice] = useState<string | null>(null)
  const save = useMutation({
    mutationFn: async () => {
      const res = await apiFetch(`/api/v1/projects/${projectId}/agent/learned`, {
        method: 'PUT',
        body: JSON.stringify({
          answering: answering ?? query.data?.answering ?? '',
          collecting: collecting ?? query.data?.collecting ?? '',
        }),
      })
      const data = await res.json().catch(() => ({}))
      if (!res.ok) throw new Error(data.detail ?? data.error ?? `not saved (${res.status})`)
      return data as Learned
    },
    onSuccess: (data) => {
      queryClient.setQueryData(['agent-learned', projectId], data)
      setAnswering(null)
      setCollecting(null)
      setNotice('Saved.')
    },
    onError: (e: Error) => setNotice(`Not saved: ${e.message}`),
  })
  const max = query.data?.max_chars ?? 6000
  const dirty = answering !== null || collecting !== null
  return (
    <section className="card" aria-label="What the project learned">
      <div className="card-body">
        <h3>What the project learned</h3>
        <p className="muted small">
          Written by the agent from the questions people ask and the project&apos;s material, and rewritten as it
          learns. Your instructions for the agent come first; edit or clear this if it is wrong.
          {query.data?.learned_at && (
            <>
              {' '}
              Last changed {new Date(query.data.learned_at).toLocaleString()}
              {query.data.run ? ' by the agent' : ' by you'}.
            </>
          )}
        </p>
        <label className="field">
          <span className="small">
            <strong>How to answer</strong> — read by chat
          </span>
          <textarea
            className="input"
            aria-label="How to answer"
            rows={4}
            maxLength={max}
            value={answering ?? query.data?.answering ?? ''}
            disabled={disabled || query.isLoading}
            onChange={(e) => setAnswering(e.target.value)}
          />
        </label>
        <label className="field">
          <span className="small">
            <strong>What to read and keep</strong> — read by the agent
          </span>
          <textarea
            className="input"
            aria-label="What to read and keep"
            rows={4}
            maxLength={max}
            value={collecting ?? query.data?.collecting ?? ''}
            disabled={disabled || query.isLoading}
            onChange={(e) => setCollecting(e.target.value)}
          />
        </label>
        <button
          type="button"
          className="btn btn-primary btn-sm"
          disabled={disabled || !dirty || save.isPending}
          onClick={() => save.mutate()}
        >
          Save
        </button>
        {notice && <p className="small side-note">{notice}</p>}
      </div>
    </section>
  )
}
