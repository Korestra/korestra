// SPDX-License-Identifier: Apache-2.0
import { useCallback, useEffect, useRef, useState } from 'react'
import { dollars, tokenLine, tokens, type Spend, priceSource } from './cost'
import { apiFetch } from './session'
import { selectedProject, useSelectedProject } from './ProjectPicker'
import { phrase, Slot, text } from './registry'
import Markdown, { safeHref, slotMark, SLOT_CLOSE, SLOT_OPEN } from './Markdown'
import CopyButton from './Copy'
import { providerName } from './sources'
import { confirmDialog } from './ui'
import { FreshnessBanner } from './Freshness'
import ModelSelect from './ModelSelect'
import { ContextMeter, type ContextUse } from './ContextMeter'
import { modelMeta, modelName } from './models'

/** Connector ids join their parts with control characters (they render as
 *  empty boxes). Show the parts with a visible separator instead. */
function readableLocator(locator: string): string {
  return locator.replace(/[\u0000-\u001f]+/g, ' › ')
}

interface ReplyCitation {
  ref_id: string
  kind: string
  claim_id: string | null
  revision_id: string | null
  locator: string
  quote: string
  label: string
  /** Where the cited item came from, and a link to the original. */
  source_provider?: string
  source_title?: string
  source_url?: string
  /** `current` | `withdrawn` | `superseded` | `history`. */
  status?: string
  /** The date of the source revision it rests on. */
  source_date?: string
}

/** How fresh a citation is, in words. */
function freshness(c: ReplyCitation): string | null {
  const when = c.source_date ? `source of ${c.source_date}` : null
  const state =
    c.status === 'current'
      ? 'in memory now'
      : c.status === 'withdrawn'
        ? 'no longer in memory'
        : c.status === 'superseded'
          ? 'replaced in memory'
          : c.status === 'history'
            ? 'history, not current memory'
            : c.status ?? null
  const parts = [state, when].filter(Boolean)
  return parts.length ? parts.join(' · ') : null
}

/** The locator says again what the label and title already say (a
 *  command's card read "command · this machine", "Command · echo hi" and
 *  "command echo hi"). */
function repeatsTitle(c: ReplyCitation): boolean {
  const where = readableLocator(c.locator).trim().toLowerCase()
  const title = (c.source_title ?? '').trim().toLowerCase()
  return Boolean(title) && (where === title || where.endsWith(` ${title}`) || where.endsWith(title))
}

/** "Confluence · Architecture overview" — what a person recognises. */
function originOf(c: ReplyCitation): string | null {
  if (!c.source_provider && !c.source_title) return null
  const tool = providerName(c.source_provider)
  return [tool, c.source_title].filter(Boolean).join(' · ')
}

interface ReplySection {
  text: string
  citations: ReplyCitation[]
}

interface ToolStep {
  tool: string
  detail: string
  outcome: string
  /** A command's step: the command whole and what it printed.
   * */
  command?: StepCommand | null
  /** Source images this step gave the model, none screened for secrets.
   * */
  images_unscreened?: number | null
}

interface StepCommand {
  command: string
  cwd?: string | null
  place: string
  status: string
  output: string
}

interface ChatReply {
  mode: 'model' | 'extractive' | 'none' | string
  model: string | null
  /** The model's name for people. */
  model_label?: string | null
  /** How full the model's context was on the reply's last call. */
  context?: ContextUse | null
  /** The reasoning effort the model was asked for, when one was set. */
  effort?: string | null
  abstained: boolean
  sections: ReplySection[]
  uncertainty: string[]
  followup_questions: string[]
  notes: string[]
  read_claims: number
  read_sources: number
  /** The tools the agent used (finished replies). */
  steps?: ToolStep[]
  /** Changes this reply proposes; each waits for the person's Apply. */
  actions?: ChatAction[]
  /** Files the chat wrote for the person to download. */
  files?: ChatFile[]
  /** Images the reply shows. */
  images?: ReplyImage[]
  /** Tokens this reply used and what they cost. */
  usage?: Spend | null
  /** What the model wrote while thinking, for the Thinking panel. */
  thinking?: string | null
  /** A stopped reply: what had been written, never checked. */
  partial?: string | null
  /** Questions the reply asked you, with your answers. */
  questions?: AskedQuestion[]
}

/** A question the chat asks you: fixed options, and always "Something else"
 *  for your own words. */
interface ChatQuestion {
  id: string
  question: string
  options: Array<{ label: string; description?: string | null }>
  multiple?: boolean
}

interface QuestionAnswer {
  chose: string[]
  other?: string | null
}

interface AskedQuestion extends ChatQuestion {
  answer: QuestionAnswer | null
}

/** An image a reply shows: one of its saved files, or the chat's attachment. */
interface ReplyImage {
  id: string
  name: string
  media_type: string
  file?: string | null
  attachment?: string | null
}

/** Draws an image a reply holds: fetched with the session (a header), shown
 *  from a `blob:` URL — an SVG drawn as an image runs no script. */
function ChatImage({ image, alt, session }: { image: ReplyImage; alt: string; session: string }) {
  const [src, setSrc] = useState<string | null>(null)
  const [failed, setFailed] = useState(false)
  useEffect(() => {
    const pid = selectedProject()
    const path = image.file
      ? `/api/v1/projects/${pid}/chats/${session}/files/${image.file}`
      : image.attachment
        ? `/api/v1/projects/${pid}/chat-attachments/${image.attachment}`
        : null
    if (!pid || !path) {
      setFailed(true)
      return
    }
    let url: string | null = null
    let gone = false
    void (async () => {
      try {
        const res = await apiFetch(path)
        if (!res.ok) throw new Error(String(res.status))
        const blob = await res.blob()
        const typed = blob.type ? blob : new Blob([blob], { type: image.media_type })
        url = URL.createObjectURL(typed)
        if (!gone) setSrc(url)
      } catch {
        if (!gone) setFailed(true)
      }
    })()
    return () => {
      gone = true
      if (url) URL.revokeObjectURL(url)
    }
  }, [image.file, image.attachment, image.media_type, session])
  if (failed) return <span className="msg-image-missing">[image: {alt || image.name} — not available]</span>
  return (
    <figure className="msg-image" data-testid="reply-image">
      {src ? <img src={src} alt={alt || image.name} /> : <span className="muted small">Loading image…</span>}
      {alt && <figcaption>{alt}</figcaption>}
    </figure>
  )
}

/** A file the chat wrote. */
interface ChatFile {
  id: string
  name: string
  media_type: string
  size: number
}

function fileSize(n: number): string {
  return n < 1024 ? `${n} B` : n < 1048576 ? `${(n / 1024).toFixed(1)} KB` : `${(n / 1048576).toFixed(1)} MB`
}

/** Keeps a chat file as a project upload, read by the agent like any upload.
 * */
function KeepInProject({ name, body }: { name: string; body: Record<string, string> }) {
  const [state, setState] = useState<'idle' | 'busy' | 'kept'>('idle')
  const [error, setError] = useState<string | null>(null)
  async function keep() {
    const pid = selectedProject()
    if (!pid) return
    setState('busy')
    setError(null)
    try {
      const res = await apiFetch(`/api/v1/projects/${pid}/uploads/from-chat`, {
        method: 'POST',
        headers: { 'content-type': 'application/json' },
        body: JSON.stringify(body),
      })
      if (!res.ok) throw new Error(await errorOf(res))
      setState('kept')
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e))
      setState('idle')
    }
  }
  if (state === 'kept') return <span className="chat-faint small">Kept in project uploads</span>
  return (
    <>
      <button
        type="button"
        className="btn btn-ghost btn-sm"
        aria-label={`Keep ${name} in project uploads`}
        title="Keep it as a project upload: the agent reads it like any source, and it stays when this chat is deleted"
        disabled={state === 'busy'}
        onClick={() => void keep()}
      >
        Keep in project
      </button>
      {error && (
        <span className="error small" role="alert">
          {error}
        </span>
      )}
    </>
  )
}

/** Downloads a file the chat wrote: the session travels as a header, so the
 *  file is fetched and handed to the browser as a download. */
function FileCard({ file, session }: { file: ChatFile; session: string }) {
  const [error, setError] = useState<string | null>(null)
  const [busy, setBusy] = useState(false)
  async function download() {
    const pid = selectedProject()
    if (!pid) return
    setBusy(true)
    setError(null)
    try {
      const res = await apiFetch(`/api/v1/projects/${pid}/chats/${session}/files/${file.id}`)
      if (!res.ok) throw new Error(`not downloaded (${res.status})`)
      const url = URL.createObjectURL(await res.blob())
      const a = document.createElement('a')
      a.href = url
      a.download = file.name
      document.body.appendChild(a)
      a.click()
      document.body.removeChild(a)
      window.setTimeout(() => URL.revokeObjectURL(url), 10_000)
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e))
    } finally {
      setBusy(false)
    }
  }
  return (
    <div className="msg-file" data-testid={`chat-file-${file.id}`}>
      <span className="msg-file-name">{file.name}</span>
      <span className="chat-faint small">{fileSize(file.size)}</span>
      <button type="button" className="btn btn-primary btn-sm" disabled={busy} onClick={() => void download()}>
        Download
      </button>
      <KeepInProject name={file.name} body={{ session_id: session, file_id: file.id }} />
      {error && (
        <span className="error small" role="alert">
          {error}
        </span>
      )}
    </div>
  )
}

/** Fetches one of the person's attached files with the session header. */
async function attachmentBlob(id: string): Promise<Blob> {
  const pid = selectedProject()
  if (!pid) throw new Error('no project')
  const res = await apiFetch(`/api/v1/projects/${pid}/chat-attachments/${id}`)
  if (!res.ok) throw new Error(`not downloaded (${res.status})`)
  return res.blob()
}

const KIND_LABEL: Record<string, string> = {
  text: 'Text',
  document: 'Document',
  image: 'Image',
  audio: 'Audio',
  video: 'Video',
  archive: 'Archive',
  binary: 'File',
}

/** A file a sent question carried: an image as a thumbnail, any file
 *  downloadable. */
function SentAttachment({ file }: { file: ChatAttachment }) {
  const [thumb, setThumb] = useState<string | null>(null)
  const [error, setError] = useState<string | null>(null)
  useEffect(() => {
    if (file.kind !== 'image') return
    let url: string | null = null
    let live = true
    attachmentBlob(file.id)
      .then((b) => {
        if (!live) return
        url = URL.createObjectURL(b)
        setThumb(url)
      })
      .catch(() => {})
    return () => {
      live = false
      if (url) URL.revokeObjectURL(url)
    }
  }, [file.id, file.kind])
  async function download() {
    setError(null)
    try {
      const url = URL.createObjectURL(await attachmentBlob(file.id))
      const a = document.createElement('a')
      a.href = url
      a.download = file.name
      document.body.appendChild(a)
      a.click()
      document.body.removeChild(a)
      window.setTimeout(() => URL.revokeObjectURL(url), 10_000)
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e))
    }
  }
  return (
    <span className="msg-attachment-wrap">
    <button
      type="button"
      className="msg-attachment"
      data-testid="sent-attachment"
      title={`Download ${file.name}${file.note ? ` — ${file.note}` : ''}`}
      onClick={() => void download()}
    >
      {thumb ? (
        <img src={thumb} alt="" className="msg-attachment-thumb" />
      ) : (
        <span className="msg-attachment-kind">{KIND_LABEL[file.kind] ?? 'File'}</span>
      )}
      <span className="msg-attachment-name">{file.name}</span>
      <span className="chat-faint small">{fileSize(file.size)}</span>
      {error && (
        <span className="error small" role="alert">
          {error}
        </span>
      )}
    </button>
    <KeepInProject name={file.name} body={{ attachment_id: file.id }} />
    </span>
  )
}

interface AgentPreviewVariable {
  name: string
  secret?: boolean
  optional?: boolean
  file?: boolean
  set?: boolean
  value?: string | null
  remove?: boolean
}

interface AgentPreview {
  name?: string
  agent?: string
  description?: string
  instructions?: string
  commands?: boolean
  allowed_commands?: string[]
  tags?: string[]
  variables?: AgentPreviewVariable[]
}

/** A change the chat proposed. */
interface ChatAction {
  id: string
  kind: string
  summary: string
  status: 'proposed' | 'applied' | 'dismissed' | 'failed' | string
  result?: string
  draft?: Record<string, string>
  preview?: AgentPreview
}

const ACTION_TITLE: Record<string, string> = {
  answer_conflict: 'Answer a conflict',
  correct_memory: 'Correct project memory',
  add_memory: 'Add to project memory',
  withdraw_memory: 'Take out of project memory',
  add_note: 'Add a note to the references',
  create_agent: 'Create a custom agent',
  update_agent: 'Change a custom agent',
  create_jira_issue: 'Create a Jira issue',
  create_google_doc: 'Create a Google Doc',
  send_slack_message: 'Send a Slack message',
}

const DRAFT_FIELDS: Record<string, Array<{ key: string; label: string; long?: boolean }>> = {
  create_jira_issue: [
    { key: 'project_key', label: 'Jira project' },
    { key: 'summary', label: 'Summary' },
    { key: 'description', label: 'Description', long: true },
  ],
  create_google_doc: [
    { key: 'folder', label: 'Drive folder' },
    { key: 'title', label: 'Title' },
    { key: 'body', label: 'Body', long: true },
  ],
  send_slack_message: [
    { key: 'channel', label: 'Channel' },
    { key: 'text', label: 'Message', long: true },
  ],
}

/** One proposed change: nothing happens until the person applies it. */
function ActionCard({ action }: { action: ChatAction }) {
  const [state, setState] = useState<ChatAction>(action)
  const [draft, setDraft] = useState<Record<string, string>>(action.draft ?? {})
  const [busy, setBusy] = useState(false)
  const [error, setError] = useState<string | null>(null)
  const fields = DRAFT_FIELDS[state.kind]
  // The fields differ from the draft the server keeps.
  const edited = !!fields && fields.some((f) => (draft[f.key] ?? '') !== (state.draft?.[f.key] ?? ''))
  /** Keep the fields as the card's draft; throws when the server refuses them. */
  async function storeDraft(pid: string): Promise<ChatAction> {
    const res = await apiFetch(`/api/v1/projects/${pid}/chat-actions/${state.id}`, {
      method: 'PATCH',
      body: JSON.stringify(draft),
    })
    const data = await res.json().catch(() => ({}))
    if (!res.ok) throw new Error(data.detail ?? 'the draft was not saved')
    const next = { ...state, summary: data.summary ?? state.summary, draft: data.draft ?? draft }
    setState(next)
    return next
  }
  async function saveDraft() {
    const pid = selectedProject()
    if (!pid) return
    setBusy(true)
    setError(null)
    try {
      await storeDraft(pid)
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e))
    } finally {
      setBusy(false)
    }
  }
  async function decide(what: 'apply' | 'dismiss') {
    const pid = selectedProject()
    if (!pid) return
    setBusy(true)
    setError(null)
    try {
      // Apply writes what the card shows: edits not saved yet are saved first.
      const current = what === 'apply' && edited ? await storeDraft(pid) : state
      const res = await apiFetch(`/api/v1/projects/${pid}/chat-actions/${state.id}/${what}`, {
        method: 'POST',
        body: '{}',
      })
      const data = await res.json().catch(() => ({}))
      if (res.ok) setState({ ...current, status: data.status ?? current.status, result: data.result ?? '' })
      else setError(data.detail ?? data.error ?? `not done (${res.status})`)
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e))
    } finally {
      setBusy(false)
    }
  }
  const done = state.status !== 'proposed'
  return (
    <div className={`chat-action status-${state.status}`} data-testid={`chat-action-${state.id}`} role="group"
      aria-label={ACTION_TITLE[state.kind] ?? 'Proposed change'}>
      <p className="small">
        <strong>{ACTION_TITLE[state.kind] ?? 'Proposed change'}</strong>
        {done && (
          <span className="msg-tag">
            {state.status === 'applied' ? 'Applied' : state.status === 'dismissed' ? 'Dismissed' : 'Not applied'}
          </span>
        )}
      </p>
      <p className="small">{state.summary}</p>
      {(state.kind === 'create_agent' || state.kind === 'update_agent') &&
        state.preview &&
        (Boolean(state.preview.instructions) || (state.preview.variables?.length ?? 0) > 0) && (
          <div className="chat-agent-preview" data-testid="chat-agent-preview">
            {state.preview.instructions && (
              <div className="chat-agent-preview-section">
                <p className="label small">Instructions</p>
                <pre
                  className="code-block agent-instructions chat-agent-instructions"
                  role="region"
                  aria-label="Agent instructions"
                  tabIndex={0}
                >
                  <code>{state.preview.instructions}</code>
                </pre>
              </div>
            )}
            {state.preview.variables && state.preview.variables.length > 0 && (
              <div className="chat-agent-preview-section">
                <p className="label small">Variables</p>
                <ul className="chat-agent-vars" data-testid="chat-agent-preview-variables">
                  {state.preview.variables.map((v) => (
                    <li key={v.name} className="small">
                      <code>{v.name}</code>
                      {v.remove ? (
                        <span className="faint"> — remove</span>
                      ) : (
                        <>
                          {v.secret && <span className="pill">secret</span>}
                          {v.file && <span className="pill">file</span>}
                          {v.optional && <span className="pill">optional</span>}
                          {' = '}
                          {v.set && v.value != null ? (
                            <code>{v.value}</code>
                          ) : (
                            <span className="faint">
                              {v.optional ? 'not set (optional)' : 'not set — fill in on Agents page'}
                            </span>
                          )}
                        </>
                      )}
                    </li>
                  ))}
                </ul>
              </div>
            )}
          </div>
        )}
      {!done && fields && (
        <div className="stack">
          {fields.map((field) =>
            field.long ? (
              <label className="field" key={field.key}>
                <span className="label">{field.label}</span>
                <textarea
                  rows={3}
                  value={draft[field.key] ?? ''}
                  onChange={(e) => setDraft({ ...draft, [field.key]: e.target.value })}
                />
              </label>
            ) : (
              <label className="field" key={field.key}>
                <span className="label">{field.label}</span>
                <input
                  value={draft[field.key] ?? ''}
                  onChange={(e) => setDraft({ ...draft, [field.key]: e.target.value })}
                />
              </label>
            ),
          )}
          <button type="button" className="btn btn-ghost btn-sm" disabled={busy} onClick={() => void saveDraft()}>
            Save draft
          </button>
        </div>
      )}
      {!done && <p className="chat-faint small">Nothing changes until you apply it.</p>}
      {state.result && <p className="chat-faint small">{state.result}</p>}
      {error && (
        <p className="error small" role="alert">
          {error}
        </p>
      )}
      {!done && (
        <div className="chat-action-buttons">
          <button type="button" className="btn btn-primary btn-sm" disabled={busy} onClick={() => void decide('apply')}>
            Apply
          </button>
          <button type="button" className="btn btn-ghost btn-sm" disabled={busy} onClick={() => void decide('dismiss')}>
            Dismiss
          </button>
        </div>
      )}
    </div>
  )
}

interface ModelChoice {
  id: string
  label: string | null
  context_tokens: number | null
  efforts: string[]
  prices?: { input: number | null; output: number | null; cache_read: number | null; cache_write: number | null }
  /** Kinds of files it reads besides text: image, audio, video, pdf. */
  inputs?: string[]
}

/** `GET /api/v1/models`: what the chat screen may offer. */
interface ChatModels {
  /** Longest message and largest file the server takes. */
  message_chars?: number
  upload_max_bytes?: number
  configured: boolean
  provider: string | null
  default_model: string | null
  default_effort: string | null
  models: ModelChoice[]
  note: string | null
  /** false: the provider does not list the configured model. */
  default_offered?: boolean | null
  suggestion?: string | null
  /** Whose model: the project's, the organization's, the environment's, none, or another package's. */
  source?: string
  /** What another package adds to the answer. */
  [more: string]: unknown
}

/** Whether the list of chats is shown beside the conversation. */
const RAIL_KEY = 'korestra.chat.rail'
const MODEL_KEY = 'korestra.chat.model'
const EFFORT_KEY = 'korestra.chat.effort'

export function remembered(key: string): string {
  try {
    return localStorage.getItem(key) ?? ''
  } catch {
    return ''
  }
}

export function remember(key: string, value: string) {
  try {
    if (value) localStorage.setItem(key, value)
    else localStorage.removeItem(key)
  } catch {
    /* private window: the choice just is not kept */
  }
}

/**
 * The chat's model picker: type to find one among hundreds (the provider
 * lists ~400), sorted by name, each with its context and price — the shared
 * `ModelSelect`.
 */
function ModelPicker({
  chatModels,
  value,
  onChange,
}: {
  chatModels: ChatModels
  value: string
  onChange: (id: string) => void
}) {
  const fallback = chatModels.models.find((m) => m.id === chatModels.default_model)
  const defaultName = fallback
    ? modelName(fallback.id, fallback.label)
    : chatModels.default_model
      ? modelName(chatModels.default_model)
      : ''
  return (
    <ModelSelect
      upward
      className="composer-select"
      models={chatModels.models.filter((m) => m.id !== chatModels.default_model)}
      value={value}
      onChange={onChange}
      title={chatModels.note ?? 'The model that answers in this chat'}
      empty={{
        name: `Default — ${defaultName || 'none'}${chatModels.default_offered === false ? ' (not offered)' : ''}`,
        meta: fallback ? modelMeta(fallback) : '',
        button: defaultName ? `${defaultName} (default)` : 'Default model',
      }}
    />
  )
}

/** While a reply is being composed, the server stores where it is here. */
type ApprovalScope = 'once' | 'tool' | 'server'

interface McpApproval {
  server: string
  tool: string
}

/** A command or MCP tool call the chat waits to run until you allow it.
 * */
interface CommandApproval {
  id: string
  command: string
  place: string
  /** What the project's chat allow-list check found. */
  check?: string
  /** Present when this approval is for an MCP server tool call. */
  mcp?: McpApproval | null
}

interface Pending {
  approval?: CommandApproval | null
  question?: ChatQuestion | null
  progress?: ToolStep[]
  status?: string
  running?: { tool: string; detail: string } | null
  text?: string
  thinking?: string
  /** A compaction row's reply: what the person asked it to keep.
   * */
  focus?: string | null
  /** How full the model's context is, as the turn goes. */
  context?: ContextUse | null
  /** Tokens and cost of this turn so far, updated after each model call. */
  usage?: Spend | null
}

/** A thinking reply as it streams (`GET …/chats/{id}/events`). */
interface LiveTurn {
  status: string
  steps: ToolStep[]
  running: { tool: string; detail: string } | null
  text: string
  /** What the model wrote while thinking (its provider's summary on most). */
  thinking: string
  approval?: CommandApproval | null
  question?: ChatQuestion | null
  /** How full the model's context is (`context` events). */
  context?: ContextUse | null
  /** Tokens and cost of this turn so far (`usage` events). */
  usage?: Spend | null
}

/**
 * Follows a thinking chat over Server-Sent Events: status, tool steps and the
 * answer's text as they happen. `onDone` fires when the verified reply is
 * stored. When the stream is unavailable, polling carries on as before.
 */
function useTurnStream(url: string | null, onDone: () => void): LiveTurn | null {
  const [live, setLive] = useState<LiveTurn | null>(null)
  const done = useRef(onDone)
  done.current = onDone
  useEffect(() => {
    setLive(null)
    if (!url) return
    const ctrl = new AbortController()
    void (async () => {
      try {
        const res = await apiFetch(url, { signal: ctrl.signal, headers: { accept: 'text/event-stream' } })
        if (!res.ok || !res.body) return
        const reader = res.body.getReader()
        const decoder = new TextDecoder()
        let buf = ''
        let state: LiveTurn = { status: 'Starting…', steps: [], running: null, text: '', thinking: '' }
        for (;;) {
          const { value, done: ended } = await reader.read()
          if (ended) {
            if (!ctrl.signal.aborted) setLive(null)
            return
          }
          buf += decoder.decode(value, { stream: true }).replace(/\r\n/g, '\n')
          let cut: number
          while ((cut = buf.indexOf('\n\n')) >= 0) {
            const block = buf.slice(0, cut)
            buf = buf.slice(cut + 2)
            let event = 'message'
            let data = ''
            for (const line of block.split('\n')) {
              if (line.startsWith('event:')) event = line.slice(6).trim()
              else if (line.startsWith('data:')) data += line.slice(5).trim()
            }
            if (event === 'done') {
              // Keep showing what streamed until the stored reply replaces
              // it (the url goes away when the chat is no longer pending).
              done.current()
              return
            }
            let d: Record<string, unknown> = {}
            try {
              d = data ? (JSON.parse(data) as Record<string, unknown>) : {}
            } catch {
              continue
            }
            if (event === 'snapshot') {
              state = {
                status: String(d.status ?? state.status),
                steps: (d.steps as ToolStep[]) ?? [],
                running: Array.isArray(d.running)
                  ? { tool: String(d.running[0]), detail: String(d.running[1] ?? '') }
                  : null,
                text: String(d.text ?? ''),
                thinking: String(d.thinking ?? ''),
                approval: (d.approval as CommandApproval | null) ?? null,
                question: (d.question as ChatQuestion | null) ?? null,
                context: (d.context as ContextUse | null) ?? null,
                usage: (d.usage as Spend | null) ?? null,
              }
            } else if (event === 'context') {
              state = { ...state, context: d as unknown as ContextUse }
            } else if (event === 'usage') {
              state = { ...state, usage: d as unknown as Spend }
            } else if (event === 'status') {
              state = { ...state, status: String(d.text ?? '') }
            } else if (event === 'tool' && d.phase === 'start') {
              state = { ...state, running: { tool: String(d.tool), detail: String(d.detail ?? '') } }
            } else if (event === 'tool') {
              const step: ToolStep = {
                tool: String(d.tool),
                detail: String(d.detail ?? ''),
                outcome: String(d.outcome ?? ''),
                command: (d.command as StepCommand | null | undefined) ?? null,
                images_unscreened: typeof d.images_unscreened === 'number' ? d.images_unscreened : null,
              }
              state = { ...state, running: null, steps: [...state.steps, step] }
            } else if (event === 'text') {
              state = { ...state, text: state.text + String(d.delta ?? '') }
            } else if (event === 'thinking') {
              state = { ...state, thinking: state.thinking + String(d.delta ?? '') }
            } else if (event === 'reset') {
              state = { ...state, text: '' }
            } else if (event === 'approval' && d.phase === 'ask') {
              state = {
                ...state,
                approval: {
                  id: String(d.id),
                  command: String(d.command ?? ''),
                  place: String(d.place ?? ''),
                  check: d.check ? String(d.check) : undefined,
                  mcp: (d.mcp as McpApproval | null | undefined) ?? null,
                },
              }
            } else if (event === 'approval') {
              state = { ...state, approval: null }
            } else if (event === 'question' && d.phase === 'ask') {
              state = { ...state, question: (d.question as ChatQuestion | null) ?? null }
            } else if (event === 'question') {
              state = { ...state, question: null }
            }
            setLive(state)
          }
        }
      } catch {
        // Aborted, or streaming unavailable: polling carries on.
        if (!ctrl.signal.aborted) setLive(null)
      }
    })()
    return () => ctrl.abort()
  }, [url])
  return live
}

const TOOL_LABELS: Record<string, string> = {
  search_memory: 'Searched memory',
  search_sources: 'Searched references (who, when, what changed)',
  read_source: 'Read collected source',
  project_overview: 'Looked at the project overview',
  github_list_files: 'Listed GitHub files',
  github_read_file: 'Read GitHub file',
  github_search_code: 'Searched GitHub code',
  github_recent_commits: 'Read recent GitHub commits',
  github_list_issues: 'Listed GitHub issues and pull requests',
  github_read_issue: 'Read GitHub issue',
  github_read_pull_request: 'Read GitHub pull request with its changes',
  github_read_commit: 'Read GitHub commit with its changes',
  github_compare: 'Compared GitHub branches',
  github_list_branches: 'Listed GitHub branches',
  github_list_tags: 'Listed GitHub tags',
  github_list_releases: 'Listed GitHub releases',
  github_read_release: 'Read GitHub release',
  github_list_workflow_runs: 'Listed GitHub Actions runs',
  github_read_workflow_run: 'Read GitHub Actions run',
  github_read_job_log: 'Read GitHub Actions log',
  github_repo_info: 'Looked at the GitHub repository',
  github_list_milestones: 'Listed GitHub milestones',
  github_search_issues: 'Searched GitHub issues and pull requests',
  read_attachment: 'Read attached file',
  read_source_file: 'Read a file attached in a source',
  confluence_search: 'Searched Confluence',
  confluence_read_page: 'Read Confluence page',
  confluence_list_children: 'Listed what is under a Confluence page or folder',
  jira_search: 'Searched Jira',
  jira_read_issue: 'Read Jira issue',
  slack_read_channel: 'Read Slack conversation',
  slack_read_thread: 'Read Slack thread',
  slack_search: 'Searched Slack',
  slack_list_conversations: 'Listed Slack conversations',
  run_command: 'Ran a command',
  ask_question: 'Asked you a question',
  propose_agent: 'Proposed a custom agent',
  give_feedback: 'Recorded feedback',
  list_feedback: 'Listed open feedback',
  resolve_feedback: 'Resolved feedback',
}

/** "Searched memory" → "Searching memory", for a step still running. */
function runningLabel(tool: string): string {
  const done = TOOL_LABELS[tool] ?? tool
  return done
    .replace(/^Searched/, 'Searching')
    .replace(/^Read /, 'Reading ')
    .replace(/^Listed/, 'Listing')
    .replace(/^Looked at/, 'Looking at')
    .replace(/^Ran /, 'Running ')
}

/** The text a command step opens to: the command, where and how it ran,
 *  and what it printed. */
function commandText(c: StepCommand): string {
  const head = [`$ ${c.command}`, `${c.place}${c.cwd ? ` · in ${c.cwd}` : ''} · ${c.status}`]
  return c.output ? `${head.join('\n')}\n\n${c.output}` : head.join('\n')
}

/** One step; a command's step opens to the command and its output. */
function Step({ s }: { s: ToolStep }) {
  const [open, setOpen] = useState(false)
  const c = s.command
  return (
    <li className={c ? 'has-command' : undefined}>
      {c && (
        <button
          type="button"
          className="msg-step-open"
          aria-expanded={open}
          aria-label={open ? 'Hide the command and its output' : 'Show the command and its output'}
          title={open ? 'Hide the command and its output' : 'Show the command and its output'}
          onClick={() => setOpen(!open)}
        >
          {open ? '▾' : '▸'}
        </button>
      )}
      <span className="msg-step-tool">{TOOL_LABELS[s.tool] ?? s.tool}</span>
      {s.detail && <span className="msg-step-detail">{s.detail}</span>}
      <span className="msg-step-outcome">{s.outcome}</span>
      {!!s.images_unscreened && (
        <span
          className="badge warn"
          data-testid="images-unscreened"
          title="Images go to the model as they are: a screenshot of a key or a password is sent as it is. A project admin can stop source images on Settings → Agent."
        >
          images not screened
        </span>
      )}
      {c && open && (
        <div className="msg-step-command" data-testid="step-command">
          <div className="msg-step-command-head">
            <span>
              {c.place}
              {c.cwd ? ` · in ${c.cwd}` : ''} · {c.status}
            </span>
            <CopyButton text={() => commandText(c)} />
          </div>
          <pre>
            <code>{`$ ${c.command}`}</code>
            {c.output ? `\n\n${c.output}` : '\n\n(no output)'}
          </pre>
        </div>
      )}
    </li>
  )
}

function StepList({ steps, running }: { steps: ToolStep[]; running?: { tool: string; detail: string } | null }) {
  return (
    <ol className="msg-steps" data-testid="steps">
      {steps.map((s, i) => (
        <Step key={i} s={s} />
      ))}
      {running && (
        <li className="running">
          <span className="spinner" aria-hidden="true" />
          <span className="msg-step-tool">{runningLabel(running.tool)}</span>
          {running.detail && <span className="msg-step-detail">{running.detail}</span>}
        </li>
      )}
    </ol>
  )
}

interface SessionSummary {
  id: string
  title: string
  created_at: string
  updated_at: string
  pending: boolean
  messages: number
  /** An agent's run: how it started, and — when it
   *  is someone else's — whose. */
  agent_id?: string
  trigger?: 'chat' | 'manual' | 'schedule' | string
  /** Whose it is, when it is not yours. */
  owner?: string
  owner_name?: string
  /** Someone else's: `read`, or `continue` (you may ask in it). */
  mode?: 'read' | 'continue' | string
  /** Where a chat search found it. */
  match?: { role: 'title' | 'user' | 'assistant' | string; seq?: number; snippet: string }
}

/** A file a person attached to a question.
 * */
interface ChatAttachment {
  id: string
  name: string
  media_type: string
  kind: 'text' | 'document' | 'image' | 'audio' | 'video' | 'archive' | 'binary' | string
  size: number
  note?: string | null
  chars?: number | null
  meta?: { scanned?: boolean } | null
}

interface Message {
  seq: number
  role: 'user' | 'assistant'
  /** `compact`: the summary that stands in for the messages before it.
   * */
  kind?: 'message' | 'compact' | string
  status: 'complete' | 'pending' | 'failed' | 'interrupted' | 'withdrawn' | string
  text: string
  reply: (ChatReply & Pending) | null
  created_at: string
  attachments?: ChatAttachment[]
  /** Who asked it, when not the chat's owner. */
  asked_by?: string
  asked_by_name?: string
}

/** A file being attached in the composer. */
interface Upload {
  key: string
  name: string
  size: number
  status: 'uploading' | 'ready' | 'failed'
  id?: string
  kind?: string
  note?: string | null
  error?: string
  /** A local preview of an image, before and after it is uploaded. */
  preview?: string
  /** What a model must read to take it: image, audio, video or pdf. */
  needs?: string
}

/** What a model must read to take a file, from its type or name: an image,
 *  a recording, a video — text and documents go to any model. */
function needsOf(file: File): string | undefined {
  const t = file.type.toLowerCase()
  if (t.startsWith('image/') && !t.includes('svg')) return 'image'
  if (t.startsWith('audio/')) return 'audio'
  if (t.startsWith('video/')) return 'video'
  if (t) return undefined
  const ext = file.name.toLowerCase().split('.').pop() ?? ''
  if (['png', 'jpg', 'jpeg', 'gif', 'webp', 'bmp', 'tif', 'tiff'].includes(ext)) return 'image'
  if (['mp3', 'wav', 'm4a', 'ogg', 'flac', 'aac', 'opus', 'aiff'].includes(ext)) return 'audio'
  if (['mp4', 'mov', 'webm', 'mkv', 'avi', 'mpeg', 'mpg', 'wmv', '3gp'].includes(ext)) return 'video'
  return undefined
}

/** What the server read a file as, in the same words. */
function needsOfAttachment(a: ChatAttachment): string | undefined {
  if (['image', 'audio', 'video'].includes(a.kind)) return a.kind
  if (a.kind === 'document' && a.meta?.scanned) return 'pdf'
  return undefined
}

const KIND_WORDS: Record<string, string> = {
  image: 'images',
  audio: 'audio',
  video: 'video',
  pdf: 'scanned PDFs',
}

/** Longest message, unless the server says otherwise (`KORESTRA_CHAT_MESSAGE_CHARS`). */
const DEFAULT_MESSAGE_CHARS = 100_000

interface SessionView {
  id: string
  title: string
  created_at: string
  updated_at: string
  pending: boolean
  messages: Message[]
  agent_id?: string
  trigger?: string
  /** Whose it is, when it is not yours. */
  owner?: string
  owner_name?: string
  /** Someone else's: `read` or `continue`. */
  mode?: 'read' | 'continue' | string
  /** Someone else's that you may only read. */
  read_only?: boolean
  /** You asked the reply being written: you may follow it live. */
  follow_live?: boolean
}

/** The agent whose runs the panel shows. */
export interface AgentOfRuns {
  id: string
  name: string
  description?: string
  /** People sign in: what another package adds for a team applies. */
  team?: boolean
  /** A variable has no value yet: nothing can start. */
  notReady?: string | null
  /** What the place its runs go to must carry; `null`: it starts nothing
   *  that runs anywhere. */
  placeTags?: string[] | null
}


/** A question the chat asks you: pick an option, or
 *  write your own under "Something else". */
function QuestionCard({
  question,
  onAnswer,
  later,
}: {
  question: ChatQuestion
  onAnswer: (answer: QuestionAnswer) => Promise<void>
  /** The reply ended without an answer: answering sends a message. */
  later?: boolean
}) {
  const [picked, setPicked] = useState<string[]>([])
  const [otherOpen, setOtherOpen] = useState(false)
  const [other, setOther] = useState('')
  const [busy, setBusy] = useState(false)
  const answer = (a: QuestionAnswer) => {
    setBusy(true)
    void onAnswer(a).finally(() => setBusy(false))
  }
  const multiple = !!question.multiple
  return (
    <div className="chat-action chat-question" role="group" aria-label="Question" data-testid="chat-question">
      <p className="small">
        <strong>{question.question}</strong>
        {later && <span className="chat-faint"> — answer to continue</span>}
      </p>
      <div className="chat-question-options">
        {question.options.map((o) =>
          multiple ? (
            <label key={o.label} className="row small">
              <input
                type="checkbox"
                checked={picked.includes(o.label)}
                onChange={(e) =>
                  setPicked(e.target.checked ? [...picked, o.label] : picked.filter((x) => x !== o.label))
                }
              />
              {o.label}
              {o.description && <span className="chat-faint"> — {o.description}</span>}
            </label>
          ) : (
            <button
              key={o.label}
              type="button"
              className="btn btn-ghost btn-sm chat-question-option"
              disabled={busy}
              title={o.description ?? undefined}
              onClick={() => answer({ chose: [o.label] })}
            >
              {o.label}
              {o.description && <span className="chat-faint small"> {o.description}</span>}
            </button>
          ),
        )}
        <button
          type="button"
          className="btn btn-ghost btn-sm chat-question-option"
          aria-expanded={otherOpen}
          disabled={busy}
          onClick={() => setOtherOpen(!otherOpen)}
        >
          Something else…
        </button>
      </div>
      {otherOpen && (
        <textarea
          className="chat-question-other"
          aria-label="Your own answer"
          placeholder="Write your own answer"
          rows={2}
          maxLength={4000}
          value={other}
          onChange={(e) => setOther(e.target.value)}
        />
      )}
      {(multiple || otherOpen) && (
        <div className="row">
          <button
            type="button"
            className="btn btn-primary btn-sm"
            disabled={busy || (picked.length === 0 && !other.trim())}
            onClick={() => answer({ chose: picked, other: other.trim() || null })}
          >
            Send answer
          </button>
        </div>
      )}
    </div>
  )
}

/** A question the reply asked and what was answered. */
function AnsweredQuestion({ q }: { q: AskedQuestion }) {
  const said = q.answer ? [...q.answer.chose, ...(q.answer.other ? [`“${q.answer.other}”`] : [])].join(', ') : null
  return (
    <p className="chat-faint small chat-question-done" data-testid="answered-question">
      Asked: {q.question} — {said ? `you answered ${said}` : 'not answered'}
    </p>
  )
}

/** An answer as the words of a next message. */
function answerText(a: QuestionAnswer): string {
  return [...a.chose, ...(a.other ? [a.other] : [])].join(', ')
}

interface TimelineEntry {
  claim_version: number
  subject: string
  predicate: string
  object_value: string
  review_status: string
  lifecycle: string
  effective_from: string | null
  known_at: string | null
  evidence_revision_ids: string[]
  statement?: string
}

const ERRORS: Record<string, string> = {
  message_contains_secret:
    'That message looks like it contains a credential, so it was not sent anywhere. Remove it and try again.',
  empty_message: 'Type a question first.',
  message_too_long: 'That message is too long.',
  attachment_not_found: 'An attached file was already sent or is gone; attach it again.',
  too_many_attachments: 'A message may carry at most 20 files.',
  file_too_large: 'That file is too large to attach.',
  empty_file: 'That file is empty.',
  turn_in_progress: 'This chat is still waiting for its last reply.',
  read_only_chat: 'You may read this chat but not ask in it.',
  no_question_waiting: 'That question is no longer waiting (it was answered, or the reply ended).',
  not_an_option: 'That is not one of the question’s options.',
  one_option_only: 'Pick one option (or write your own).',
  empty_answer: 'Pick an option or write your own answer.',
  no_command_waiting: 'That command is no longer waiting (it was answered, or the reply ended).',
  chat_not_found: 'That chat no longer exists.',
  compaction_needs_model: 'Compacting is written by the chat model, and none is configured.',
  focus_too_long: 'That note on what to keep is too long (at most 2,000 characters).',
  project_not_found: 'That project no longer exists.',
  ledger_unavailable: 'Chat needs the local database, which is not configured.',
}

const STARTERS = [
  'What is this project?',
  'What changed recently?',
  'What was decided, and why?',
]

const NEW = 'new'
const activeKey = (pid: string) => `korestra.chat.active.${pid}`

function citationKey(c: ReplyCitation): string {
  return `${c.kind}:${c.claim_id ?? c.revision_id ?? c.ref_id}`
}

/** Each distinct citation of one reply, numbered in order of first use. */
function numbered(reply: ChatReply): ReplyCitation[] {
  const seen = new Map<string, ReplyCitation>()
  for (const s of reply.sections)
    for (const c of s.citations) if (!seen.has(citationKey(c))) seen.set(citationKey(c), c)
  return [...seen.values()]
}

function relativeTime(iso: string): string {
  const then = new Date(iso).getTime()
  const s = Math.max(0, Math.round((Date.now() - then) / 1000))
  if (s < 60) return 'just now'
  if (s < 3600) return `${Math.round(s / 60)}m ago`
  if (s < 86400) return `${Math.round(s / 3600)}h ago`
  if (s < 172800) return 'yesterday'
  return new Date(iso).toLocaleDateString()
}

/** `/compact` or `/compact <what to keep>`: the whole message is the command. */
function compactCommand(text: string): { focus: string } | null {
  const m = text.trim().match(/^\/compact(?:\s+([\s\S]*))?$/i)
  return m ? { focus: (m[1] ?? '').trim() } : null
}

export async function errorOf(res: Response): Promise<string> {
  const body = await res.json().catch(() => ({}))
  if (body.error === 'own_model_required') return text('chat.own-model-required', body.detail ?? body.error)
  const known = body.error && ERRORS[body.error]
  return (known ? text(`error.${body.error}`, known) : undefined) ?? body.detail ?? body.error ?? `request failed: ${res.status}`
}

/**
 * Ask: conversations with the project's assistant, stored per person.
 *
 * Safety contract:
 * - ALL server text renders as TEXT NODES — no dangerouslySetInnerHTML, no
 *   markdown interpretation. Replies are built from untrusted source text.
 * - Labels (approved memory / pending / unreviewed source) are the server's;
 *   the UI never upgrades one. An uncited sentence says so.
 * - The server re-authorizes every stored reply on every read; a withdrawn one
 *   arrives without text and is shown as withdrawn.
 * - A reply is composed in the background: leaving a chat, opening another or
 *   reloading does not stop it, and several chats can be waiting at once.
 */
export default function AskPanel({
  pollMs = 1500,
  agent,
  team = false,
  withScope = false,
}: {
  pollMs?: number
  agent?: AgentOfRuns
  /** People sign in: what another package adds for a team applies. */
  team?: boolean
  /** Without sign-in: what another package adds beside "New chat". */
  withScope?: boolean
}) {
  const project = useSelectedProject()
  const [sharing, setSharing] = useState(false)
  // The list of chats beside the conversation: hidden on a narrow window to
  // give the conversation the room; the person's choice is remembered.
  // An agent's runs sit inside the Agents page, so their list starts hidden
  // unless the window is very wide.
  const railKey = agent ? `${RAIL_KEY}.agent` : RAIL_KEY
  const [railOpen, setRailOpen] = useState<boolean>(() => {
    try {
      const saved = localStorage.getItem(railKey)
      if (saved !== null) return saved === '1'
    } catch {
      // No storage: the default below.
    }
    return typeof window === 'undefined' || window.innerWidth >= (agent ? 1600 : 1200)
  })
  const toggleRail = () =>
    setRailOpen((open) => {
      try {
        localStorage.setItem(railKey, open ? '0' : '1')
      } catch {
        // Not remembered: still toggled for this page.
      }
      return !open
    })
  const [sessions, setSessions] = useState<SessionSummary[] | null>(null)
  const [hasMore, setHasMore] = useState(false)
  const [loadingMore, setLoadingMore] = useState(false)
  const [query, setQuery] = useState('')
  const [results, setResults] = useState<SessionSummary[] | null>(null)
  const [renaming, setRenaming] = useState<{ id: string; text: string } | null>(null)
  const [active, setActive] = useState<string>(NEW)
  const [view, setView] = useState<SessionView | null>(null)
  const [drafts, setDrafts] = useState<Record<string, string>>({})
  const [uploads, setUploads] = useState<Record<string, Upload[]>>({})
  const uploadsRef = useRef(uploads)
  uploadsRef.current = uploads
  useEffect(
    () => () => {
      for (const list of Object.values(uploadsRef.current)) {
        for (const u of list) if (u.preview) URL.revokeObjectURL(u.preview)
      }
    },
    [],
  )
  const [dragging, setDragging] = useState(false)
  const picker = useRef<HTMLInputElement | null>(null)
  const [chatModels, setChatModels] = useState<ChatModels | null>(null)
  const [modelProblem, setModelProblem] = useState<string | null>(null)
  const [modelChoice, setModelChoice] = useState<string>(() => remembered(MODEL_KEY))
  const [effortChoice, setEffortChoice] = useState<string>(() => remembered(EFFORT_KEY))
  // Where this message's commands go, when another package offers a choice.
  const [placeChoice, setPlaceChoice] = useState('')
  const [includeSources, setIncludeSources] = useState(true)
  const [includePending, setIncludePending] = useState(false)
  const [sending, setSending] = useState(false)
  const [error, setError] = useState<string | null>(null)
  const [unread, setUnread] = useState<Set<string>>(new Set())
  const [timelineFor, setTimelineFor] = useState<string | null>(null)
  const [timeline, setTimeline] = useState<TimelineEntry[] | null>(null)
  const [timelineError, setTimelineError] = useState<string | null>(null)
  const [, tick] = useState(0)
  const end = useRef<HTMLDivElement | null>(null)
  const pendingBefore = useRef<Set<string>>(new Set())
  const activeRef = useRef(active)
  activeRef.current = active

  // The models this deployment offers for the selected project; without the
  // list, no picker (the configured model answers).
  useEffect(() => {
    let live = true
    setModelProblem(null)
    setChatModels(null)
    apiFetch('/api/v1/models')
      .then(async (res) => {
        if (!res.ok) return
        const data = (await res.json()) as ChatModels
        if (!live) return
        // Whose model it would be, when there is none to use.
        if (!data.configured) {
          if (data.note && data.source && data.source !== 'project' && data.source !== 'environment')
            setModelProblem(data.note)
          return
        }
        setModelProblem(null)
        setChatModels(data)
        // A remembered model that is no longer offered is forgotten.
        setModelChoice((m) => (m && !data.models.some((x) => x.id === m) ? '' : m))
      })
      .catch(() => {})
    return () => {
      live = false
    }
  }, [project])
  const pickedModel =
    chatModels?.models.find((m) => m.id === (modelChoice || chatModels.default_model)) ?? null

  const efforts = pickedModel?.efforts ?? []
  useEffect(() => {
    // An effort the chosen model does not take is dropped, not sent.
    if (effortChoice && chatModels && !efforts.includes(effortChoice)) setEffortChoice('')
  }, [effortChoice, efforts, chatModels])
  useEffect(() => remember(MODEL_KEY, modelChoice), [modelChoice])
  useEffect(() => remember(EFFORT_KEY, effortChoice), [effortChoice])

  // An agent's runs go only where its tags allow.
  const placeTags = agent ? (agent.placeTags ?? null) : []
  useEffect(() => setPlaceChoice(''), [project, agent?.id])

  const base = project ? `/api/v1/projects/${project}/chats` : null
  // An agent's runs are listed and started under it; each run is a chat.
  const runsUrl = project && agent ? `/api/v1/projects/${project}/agents/${agent.id}/runs` : null
  const listUrl = runsUrl ?? base
  const rememberKey = project ? activeKey(project) + (agent ? `.${agent.id}` : '') : null
  const draft = drafts[active] ?? ''
  const setDraft = (text: string) => setDrafts((d) => ({ ...d, [active]: text }))
  const attached = uploads[active] ?? []
  const limit = chatModels?.message_chars ?? DEFAULT_MESSAGE_CHARS
  const tooLong = draft.length > limit
  const stillUploading = attached.some((u) => u.status === 'uploading')
  const readyFiles = attached.filter((u) => u.status === 'ready' && u.id)
  // What the picked model reads besides text (`GET /api/v1/models`); null
  // when the list is not known — then the server decides.
  const pickedName = pickedModel?.label ?? pickedModel?.id ?? 'This model'
  const readable: string[] | null = chatModels ? (pickedModel?.inputs ?? ['image']) : null
  const blocked = readyFiles.filter((u) => u.needs && readable && !readable.includes(u.needs))

  const patchUpload = (chat: string, key: string, patch: Partial<Upload>) =>
    setUploads((all) => ({
      ...all,
      [chat]: (all[chat] ?? []).map((u) => (u.key === key ? { ...u, ...patch } : u)),
    }))

  /** Each file is uploaded at once (raw bytes); the question later names
   *  the ready ones. */
  function addFiles(list: FileList | File[] | null | undefined) {
    const files = Array.from(list ?? [])
    if (!files.length || !project) return
    const chat = active
    for (const file of files) {
      const key = `${Date.now()}-${Math.random().toString(36).slice(2)}`
      const name = file.name || 'pasted-file'
      const needs = needsOf(file)
      // Only what the picked model can read.
      if (needs && readable && !readable.includes(needs)) {
        setUploads((all) => ({
          ...all,
          [chat]: [
            ...(all[chat] ?? []),
            {
              key,
              name,
              size: file.size,
              status: 'failed',
              needs,
              error: `${pickedName} cannot read ${KIND_WORDS[needs]} — pick a model that can`,
            },
          ],
        }))
        continue
      }
      const preview = file.type.startsWith('image/') ? URL.createObjectURL(file) : undefined
      setUploads((all) => ({
        ...all,
        [chat]: [...(all[chat] ?? []), { key, name, size: file.size, status: 'uploading', preview, needs }],
      }))
      const max = chatModels?.upload_max_bytes
      if (max && file.size > max) {
        patchUpload(chat, key, { status: 'failed', error: `too large (at most ${fileSize(max)})` })
        continue
      }
      void apiFetch(`/api/v1/projects/${project}/chat-attachments?name=${encodeURIComponent(name)}`, {
        method: 'POST',
        body: file,
        headers: { 'content-type': file.type || 'application/octet-stream' },
      })
        .then(async (res) => {
          if (!res.ok) {
            const msg = await errorOf(res)
            patchUpload(chat, key, { status: 'failed', error: res.status === 413 ? 'too large to attach' : msg })
            return
          }
          const { attachment } = (await res.json()) as { attachment: ChatAttachment }
          patchUpload(chat, key, {
            status: 'ready',
            id: attachment.id,
            kind: attachment.kind,
            note: attachment.note ?? null,
            name: attachment.name,
            needs: needsOfAttachment(attachment),
          })
        })
        .catch((e) => patchUpload(chat, key, { status: 'failed', error: e instanceof Error ? e.message : String(e) }))
    }
  }

  function removeUpload(key: string) {
    const chat = active
    const u = (uploads[chat] ?? []).find((x) => x.key === key)
    if (u?.preview) URL.revokeObjectURL(u.preview)
    if (u?.id && project) {
      void apiFetch(`/api/v1/projects/${project}/chat-attachments/${u.id}`, { method: 'DELETE' }).catch(() => {})
    }
    setUploads((all) => ({ ...all, [chat]: (all[chat] ?? []).filter((x) => x.key !== key) }))
  }

  const loadSessions = useCallback(async () => {
    if (!listUrl) return
    try {
      const res = await apiFetch(listUrl)
      if (!res.ok) throw new Error(await errorOf(res))
      const body = (await res.json()) as { sessions: SessionSummary[]; has_more?: boolean }
      // A chat that finished while you were elsewhere is marked unread.
      const nowPending = new Set(body.sessions.filter((s) => s.pending).map((s) => s.id))
      const finished = [...pendingBefore.current].filter(
        (id) => !nowPending.has(id) && id !== activeRef.current,
      )
      if (finished.length) setUnread((u) => new Set([...u, ...finished]))
      pendingBefore.current = nowPending
      setHasMore(Boolean(body.has_more))
      setSessions((prev) => {
        if (!prev || prev.length <= body.sessions.length) return body.sessions
        // Keep older pages already loaded while refreshing the newest page.
        const fresh = new Set(body.sessions.map((s) => s.id))
        return [...body.sessions, ...prev.filter((s) => !fresh.has(s.id))]
      })
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e))
      setSessions((s) => s ?? [])
    }
  }, [listUrl])

  const loadMoreSessions = useCallback(async () => {
    if (!listUrl || !sessions || loadingMore || !hasMore) return
    setLoadingMore(true)
    try {
      const sep = listUrl.includes('?') ? '&' : '?'
      const res = await apiFetch(`${listUrl}${sep}limit=50&offset=${sessions.length}`)
      if (!res.ok) throw new Error(await errorOf(res))
      const body = (await res.json()) as { sessions: SessionSummary[]; has_more?: boolean }
      setHasMore(Boolean(body.has_more))
      setSessions((prev) => {
        const seen = new Set((prev ?? []).map((s) => s.id))
        return [...(prev ?? []), ...body.sessions.filter((s) => !seen.has(s.id))]
      })
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e))
    } finally {
      setLoadingMore(false)
    }
  }, [listUrl, sessions, loadingMore, hasMore])

  // Search my chats by title and by what was said (plain chats only).
  useEffect(() => {
    const q = query.trim()
    if (!base || agent || !q) {
      setResults(null)
      return
    }
    let live = true
    const timer = setTimeout(() => {
      apiFetch(`${base}?q=${encodeURIComponent(q)}`)
        .then(async (res) => {
          if (!res.ok) throw new Error(await errorOf(res))
          const body = (await res.json()) as { sessions: SessionSummary[] }
          if (live) setResults(body.sessions)
        })
        .catch((e) => live && setError(e instanceof Error ? e.message : String(e)))
    }, 250)
    return () => {
      live = false
      clearTimeout(timer)
    }
  }, [query, base, agent])

  async function rename(id: string, text: string) {
    setRenaming(null)
    const title = text.trim()
    const before = sessions?.find((x) => x.id === id)?.title
    if (!base || !title || title === before) return
    const res = await apiFetch(`${base}/${id}`, {
      method: 'PUT',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ title }),
    })
    if (!res.ok) {
      setError(await errorOf(res))
      return
    }
    const { session } = (await res.json()) as { session: SessionSummary }
    const retitle = (list: SessionSummary[] | null) =>
      list && list.map((x) => (x.id === id ? { ...x, title: session.title } : x))
    setSessions(retitle)
    setResults(retitle)
    if (view?.id === id) setView({ ...view, title: session.title })
  }

  const loadView = useCallback(
    async (id: string) => {
      if (!base || id === NEW) return
      const res = await apiFetch(`${base}/${id}`)
      if (res.status === 404) {
        // Deleted, or remembered from another project: start fresh.
        if (activeRef.current === id) setActive(NEW)
        return
      }
      if (!res.ok) throw new Error(await errorOf(res))
      const v = (await res.json()) as SessionView
      if (activeRef.current === id) setView(v)
    },
    [base],
  )

  // A project has its own chats; load only the list until a chat is clicked.
  useEffect(() => {
    setSessions(null)
    setHasMore(false)
    setView(null)
    setError(null)
    setTimelineFor(null)
    pendingBefore.current = new Set()
    const remembered = rememberKey ? sessionStorage.getItem(rememberKey) : null
    const nextActive = remembered ?? NEW
    activeRef.current = nextActive
    setActive(nextActive)
    setSharing(false)
    void loadSessions()
  }, [project, loadSessions, rememberKey])

  useEffect(() => {
    if (!timelineFor) return
    const onKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape') setTimelineFor(null)
    }
    window.addEventListener('keydown', onKey)
    return () => window.removeEventListener('keydown', onKey)
  }, [timelineFor])

  useEffect(() => {
    setSharing(false)
    setView(null)
    setUnread((u) => {
      if (!u.has(active)) return u
      const next = new Set(u)
      next.delete(active)
      return next
    })
    if (active !== NEW && activeRef.current === active) void loadView(active).catch((e) => setError(String(e)))
  }, [active, project, loadView])

  // Follow the open chat's thinking reply live; polling stays as the fallback.
  // Only the person who asked it follows a reply live; anyone else who may
  // read the chat reads it once it is stored.
  const streamUrl =
    base && view?.pending && (view.follow_live ?? !view.read_only) ? `${base}/${view.id}/events` : null
  const live = useTurnStream(streamUrl, () => {
    void loadView(activeRef.current).catch(() => undefined)
    void loadSessions()
  })

  // Poll only while something is being composed and not already streamed live.
  const anyOtherPending = !!sessions?.some((s) => s.pending && s.id !== active)
  const viewPending = !!view?.pending
  const sseLive = !!streamUrl && live !== null
  useEffect(() => {
    if (!anyOtherPending && (!viewPending || sseLive)) return
    const t = setInterval(() => {
      if (anyOtherPending || !sseLive) void loadSessions()
      if (viewPending && !sseLive) void loadView(activeRef.current).catch(() => undefined)
      tick((n) => n + 1)
    }, pollMs)
    return () => clearInterval(t)
  }, [anyOtherPending, viewPending, sseLive, pollMs, loadSessions, loadView])

  useEffect(() => {
    end.current?.scrollIntoView?.({ block: 'end' })
  }, [view?.messages.length, view?.pending, active])

  /** `/compact`: the conversation so far becomes one summary and the older
   *  messages are no longer sent. */
  async function compact(focus: string) {
    if (!base) {
      setError('Choose a project first.')
      return
    }
    const from = active
    if (from === NEW) {
      setError('Nothing to compact yet — ask something first.')
      setDrafts((d) => ({ ...d, [from]: '' }))
      return
    }
    if (sending) return
    setSending(true)
    setError(null)
    const typed = draft
    setDrafts((d) => ({ ...d, [from]: '' }))
    try {
      const choice: Record<string, string> = {}
      if (chatModels && modelChoice) choice.model = modelChoice
      if (chatModels && effortChoice) choice.effort = effortChoice
      const res = await apiFetch(`${base}/${from}/compact`, {
        method: 'POST',
        body: JSON.stringify({ ...(focus ? { focus } : {}), ...choice }),
      })
      if (!res.ok) throw new Error(await errorOf(res))
      pendingBefore.current.add(from)
      await loadView(from)
      await loadSessions()
    } catch (e) {
      // Nothing is invented: the command goes back into the box.
      setDrafts((d) => ({ ...d, [from]: typed }))
      setError(e instanceof Error ? e.message : String(e))
    } finally {
      setSending(false)
    }
  }

  async function send(text: string, withFiles = false) {
    const command = compactCommand(text)
    if (command) {
      await compact(command.focus)
      return
    }
    const question = text.trim()
    if (!base) {
      setError('Choose a project first.')
      return
    }
    const from = active
    const files = withFiles ? (uploads[from] ?? []).filter((u) => u.status === 'ready' && u.id) : []
    if ((!question && files.length === 0) || sending) return
    if (files.some((u) => u.needs && readable && !readable.includes(u.needs))) {
      setError(`${pickedName} cannot read every attached file — pick a model that can, or remove it.`)
      return
    }
    if (withFiles && (uploads[from] ?? []).some((u) => u.status === 'uploading')) {
      setError('Wait for the files to finish uploading.')
      return
    }
    if (question.length > limit) {
      setError(`That message is too long: at most ${limit.toLocaleString('en-US')} characters.`)
      return
    }
    setSending(true)
    setError(null)
    setDrafts((d) => ({ ...d, [from]: '' }))
    try {
      const choice: Record<string, string> = {}
      if (chatModels && modelChoice) choice.model = modelChoice
      if (chatModels && effortChoice) choice.effort = effortChoice
      if (placeChoice) choice.place = placeChoice
      const body = JSON.stringify({
        message: question,
        // An agent's run reads its sources as it started.
        include_sources: agent ? true : includeSources,
        include_pending: agent ? false : includePending,
        ...choice,
        ...(files.length ? { attachments: files.map((f) => f.id) } : {}),
      })
      if (from === NEW) {
        const res = await apiFetch(runsUrl ?? base, { method: 'POST', body })
        if (!res.ok) throw new Error(await errorOf(res))
        if (withFiles) clearSent(from, files)
        const created = (await res.json()) as { session: SessionSummary }
        setSessions((s) => [created.session, ...(s ?? [])])
        pendingBefore.current.add(created.session.id)
        setActive(created.session.id)
      } else {
        const res = await apiFetch(`${base}/${from}/messages`, { method: 'POST', body })
        if (!res.ok) throw new Error(await errorOf(res))
        if (withFiles) clearSent(from, files)
        pendingBefore.current.add(from)
        await loadView(from)
      }
      await loadSessions()
    } catch (e) {
      // Nothing is invented: the question goes back into the box.
      setDrafts((d) => ({ ...d, [from]: question }))
      setError(e instanceof Error ? e.message : String(e))
    } finally {
      setSending(false)
    }
  }

  /** Files that went with a question leave the composer. */
  function clearSent(chat: string, sent: Upload[]) {
    for (const u of sent) if (u.preview) URL.revokeObjectURL(u.preview)
    const keys = new Set(sent.map((u) => u.key))
    setUploads((all) => ({ ...all, [chat]: (all[chat] ?? []).filter((u) => !keys.has(u.key)) }))
  }

  /** Allow or refuse the command or MCP tool call a reply waits on. */
  async function answerApproval(id: string, run: boolean, alwaysAllow?: ApprovalScope) {
    if (!base || active === NEW) return
    const payload = alwaysAllow && alwaysAllow !== 'once' ? { run, always_allow: alwaysAllow } : { run }
    const res = await apiFetch(`${base}/${active}/approvals/${id}`, {
      method: 'POST',
      body: JSON.stringify(payload),
    })
    if (!res.ok && res.status !== 404) setError(await errorOf(res))
    await loadView(active).catch(() => undefined)
  }

  /** Answer the question a reply waits on. */
  async function answerQuestion(id: string, answer: QuestionAnswer) {
    if (!base || active === NEW) return
    const res = await apiFetch(`${base}/${active}/questions/${id}`, {
      method: 'POST',
      body: JSON.stringify(answer),
    })
    if (!res.ok && res.status !== 404) setError(await errorOf(res))
    await loadView(active).catch(() => undefined)
  }

  async function stop() {
    if (!base || active === NEW) return
    const res = await apiFetch(`${base}/${active}/stop`, { method: 'POST' })
    if (!res.ok && res.status !== 409) setError(await errorOf(res))
    await loadView(active).catch(() => undefined)
    await loadSessions()
  }

  async function remove(id: string) {
    if (!base) return
    const yes = await confirmDialog({
      title: agent ? 'Delete this run?' : 'Delete this chat?',
      body: 'This cannot be undone.',
      confirm: 'Delete',
      danger: true,
    })
    if (!yes) return
    const res = await apiFetch(`${base}/${id}`, { method: 'DELETE' })
    if (!res.ok && res.status !== 404) {
      setError(await errorOf(res))
      return
    }
    setSessions((s) => (s ?? []).filter((x) => x.id !== id))
    setResults((r) => r && r.filter((x) => x.id !== id))
    if (active === id) setActive(NEW)
  }

  async function openTimeline(claimId: string) {
    const pid = selectedProject()
    if (!pid) return
    setTimelineFor(claimId)
    setTimeline(null)
    setTimelineError(null)
    try {
      const res = await apiFetch(`/api/v1/projects/${pid}/claims/${claimId}/history`)
      if (!res.ok) throw new Error(`history failed: ${res.status}`)
      setTimeline((await res.json()) as TimelineEntry[])
    } catch (e) {
      setTimelineError(String(e))
    }
  }

  const messages = active === NEW ? [] : (view?.messages ?? [])
  const lastAssistant = [...messages]
    .reverse()
    .find((m) => m.role === 'assistant' && m.kind !== 'compact')
  // Messages before the last finished compaction are no longer sent.
  const compactedAt = Math.max(
    0,
    ...messages.filter((m) => m.kind === 'compact' && m.status === 'complete').map((m) => m.seq),
  )
  // How full the model's context is: live while a reply is
  // written, else the last reply since the last compaction; a compaction
  // after it means the next message starts small.
  const lastContextRow = [...messages]
    .reverse()
    .find((m) => m.role === 'assistant' && m.kind !== 'compact' && m.reply?.context)
  const pendingContext = messages.find((m) => m.status === 'pending' && m.role === 'assistant')?.reply?.context
  const liveContext = live?.context ?? pendingContext ?? null
  const compactedSinceReply = !liveContext && compactedAt > 0 && compactedAt > (lastContextRow?.seq ?? 0)
  const contextNow = liveContext ?? (lastContextRow && lastContextRow.seq > compactedAt ? lastContextRow.reply?.context : null)
  const waiting = active !== NEW && viewPending
  // Read-only as soon as the list says so: the chat's own answer comes later,
  // and a box offered meanwhile would take a question that cannot be sent.
  const readOnly =
    active !== NEW && (!!view?.read_only || sessions?.find((s) => s.id === active)?.mode === 'read')
  const title =
    active === NEW
      ? agent
        ? `New run of ${agent.name}`
        : 'New chat'
      : (view?.title ?? sessions?.find((s) => s.id === active)?.title ?? '')
  // The chat's total: every reply's tokens and cost (including in-progress turns).
  const chatCost = messages.reduce(
    (t, m) => {
      const u = m.status === 'pending' ? (live?.usage ?? m.reply?.usage) : m.reply?.usage
      if (!u || u.usage.calls === 0) return t
      return {
        calls: t.calls + u.usage.calls,
        input: t.input + u.usage.input,
        output: t.output + u.usage.output,
        cost: t.cost + (u.cost_usd ?? 0),
        priced: t.priced && u.cost_usd !== null,
      }
    },
    { calls: 0, input: 0, output: 0, cost: 0, priced: true },
  )

  function railItem(s: SessionSummary) {
    const editing = renaming?.id === s.id
    return (
      <div
        key={s.id}
        className={`chat-rail-item${s.id === active ? ' active' : ''}`}
        data-testid="chat-session"
        data-pending={s.pending ? 'true' : undefined}
      >
        {editing ? (
          <input
            className="chat-rail-rename-field"
            aria-label="Chat title"
            autoFocus
            maxLength={200}
            value={renaming.text}
            onChange={(e) => setRenaming({ id: s.id, text: e.target.value })}
            onKeyDown={(e) => {
              if (e.key === 'Enter') void rename(s.id, renaming.text)
              if (e.key === 'Escape') setRenaming(null)
            }}
            onBlur={() => void rename(s.id, renaming.text)}
          />
        ) : (
          <button
            type="button"
            className="chat-rail-open"
            onClick={() => setActive(s.id)}
            aria-current={s.id === active ? 'page' : undefined}
            title={s.title}
          >
            <span className="chat-rail-title">{s.title || 'Untitled chat'}</span>
            {s.match && s.match.role !== 'title' && (
              <span className="chat-rail-snippet">
                {s.match.role === 'assistant' ? 'Reply: ' : 'You: '}
                {s.match.snippet}
              </span>
            )}
            <span className="chat-rail-meta">
              {s.owner && (
                <span className="msg-tag" data-testid="owner">
                  {phrase('chat.owner-tag', s.owner_name ?? 'a member', (name) => name)}
                </span>
              )}
              {s.trigger === 'schedule' && <span className="msg-tag">scheduled</span>}
              {s.pending ? (
                <>
                  <span className="pulse" aria-hidden="true" /> thinking
                </>
              ) : unread.has(s.id) ? (
                <>
                  <span className="unread" aria-hidden="true" /> new reply
                </>
              ) : (
                relativeTime(s.updated_at)
              )}
            </span>
          </button>
        )}
        {!s.owner && !editing && (
          <>
            {!agent && (
              <button
                type="button"
                className="chat-rail-delete chat-rail-rename"
                aria-label={`Rename chat ${s.title}`}
                onClick={() => setRenaming({ id: s.id, text: s.title })}
              >
                <PencilIcon />
              </button>
            )}
            <button
              type="button"
              className="chat-rail-delete"
              aria-label={`Delete chat ${s.title}`}
              onClick={() => void remove(s.id)}
            >
              <TrashIcon />
            </button>
          </>
        )}
      </div>
    )
  }

  return (
    <section
      className={`chat${railOpen ? '' : ' chat--rail-hidden'}`}
      aria-label={agent ? `Runs of ${agent.name}` : 'Ask project memory'}
      data-testid={agent ? 'agent-runs' : 'ask-panel'}
    >
      <aside className="chat-rail" aria-label={agent ? 'Runs' : 'Chats'} hidden={!railOpen}>
        <div className="chat-rail-head">
          <button
            type="button"
            className="chat-new"
            onClick={() => setActive(NEW)}
            aria-current={active === NEW ? 'page' : undefined}
          >
            <PlusIcon /> {agent ? 'New run' : 'New chat'}
          </button>
          {withScope && !agent && <Slot name="ask.scope" current="ask" />}
        </div>
        {!agent && (
          <div className="chat-rail-search">
            <input
              type="search"
              aria-label="Search chats"
              placeholder="Search chats"
              value={query}
              onChange={(e) => setQuery(e.target.value)}
            />
          </div>
        )}
        <div className="chat-rail-list">
          {results !== null ? (
            <div data-testid="chat-search-results">
              <p className="chat-rail-label">Results</p>
              {results.length === 0 && <p className="chat-rail-empty">No chat holds those words.</p>}
              {results.map((s) => railItem(s))}
            </div>
          ) : (
            <>
              {sessions === null && <p className="chat-rail-empty">Loading…</p>}
              {sessions?.length === 0 && (
                <p className="chat-rail-empty">
                  {agent
                    ? text('agent-runs.empty', 'Runs you start and scheduled runs you own appear here.')
                    : 'Your chats will appear here.'}
                </p>
              )}
              {sessions && sessions.length > 0 && <p className="chat-rail-label">Recent</p>}
              {sessions?.map((s) => railItem(s))}
              {hasMore && (
                <button
                  type="button"
                  className="btn btn-ghost btn-sm"
                  style={{ width: '100%', marginTop: '0.5rem' }}
                  disabled={loadingMore}
                  data-testid="chat-load-more"
                  onClick={() => void loadMoreSessions()}
                >
                  {loadingMore ? 'Loading…' : agent ? 'Load older runs' : 'Load older chats'}
                </button>
              )}
            </>
          )}
        </div>
      </aside>

      <div className="chat-main">
        {/* Inside the conversation, not a column of the chat's row. */}
        {project && <FreshnessBanner projectId={project} />}
        <header className="chat-topbar">
          <button
            type="button"
            className="btn btn-ghost btn-sm chat-rail-toggle"
            aria-expanded={railOpen}
            data-testid="chat-rail-toggle"
            title={railOpen ? `Hide the list of ${agent ? 'runs' : 'chats'}` : `Show the list of ${agent ? 'runs' : 'chats'}`}
            onClick={toggleRail}
          >
            <RailIcon /> {agent ? 'Runs' : 'Chats'}
          </button>
          <h3 className="chat-topbar-title">{title}</h3>
          {(agent?.team || team) && active !== NEW && view && !view.owner && project && (
            <Slot name="chat.share-button" agent={!!agent} onToggle={() => setSharing((x) => !x)} />
          )}
          {active !== NEW && <ContextMeter use={contextNow} kind="chat" compacted={compactedSinceReply} />}
          {chatCost.calls > 0 && (
            <span className="chat-topbar-cost" data-testid="chat-cost" title="Every reply in this chat">
              This chat: {chatCost.calls} model call{chatCost.calls === 1 ? '' : 's'} · {tokens(chatCost.input)} in ·{' '}
              {tokens(chatCost.output)} out ·{' '}
              {chatCost.priced ? dollars(chatCost.cost) : `${dollars(chatCost.cost)} + unpriced replies`}
            </span>
          )}
        </header>

        {project && !agent && (
          <Slot
            name="chat.arrive"
            project={project}
            onOpen={(session: string) => {
              setActive(session)
              void loadSessions()
            }}
            onError={setError}
          />
        )}
        {sharing && project && active !== NEW && (
          <Slot
            name="chat.share-panel"
            project={project}
            session={active}
            what={agent || view?.agent_id ? 'run' : 'chat'}
            onClose={() => setSharing(false)}
          />
        )}
        <div className="chat-scroll" role="log">
          <div className="chat-thread">
            {active === NEW && agent && (
              <div className="chat-hello" data-testid="agent-hello">
                <h2>What should {agent.name} do?</h2>
                {agent.description && <p>{agent.description}</p>}
                <p>
                  Each run starts fresh from what you write here, follows the agent&apos;s instructions, and keeps its
                  history. You can follow up in the same run.
                </p>
                {agent.notReady && (
                  <p className="notice" role="status">
                    {agent.notReady}
                  </p>
                )}
              </div>
            )}
            {active === NEW && !agent && (
              <div className="chat-hello">
                <h2>What do you want to know?</h2>
                <p>
                  Answers come from approved project memory and, if you allow it, from collected
                  sources nobody has reviewed yet. Every sentence shows what supports it.
                </p>
                <div className="chat-starters">
                  {STARTERS.map((s) => (
                    <button key={s} type="button" onClick={() => void send(s)} disabled={sending}>
                      {s}
                    </button>
                  ))}
                </div>
              </div>
            )}
            {active !== NEW && view === null && <p className="chat-faint">Loading conversation…</p>}
            {messages.map((m) =>
              m.kind === 'compact' ? (
                <CompactNotice key={m.seq} message={m} live={m.status === 'pending' ? live : null} />
              ) : m.role === 'user' ? (
                <div
                  key={m.seq}
                  className="msg-user"
                  data-testid="user-message"
                  data-compacted={m.seq < compactedAt ? 'true' : undefined}
                >
                  {(m.asked_by_name || (view?.owner && !m.asked_by)) && (
                    <span className="msg-asker chat-faint small" data-testid="asked-by">
                      {m.asked_by_name ?? view?.owner_name ?? 'a member'}
                    </span>
                  )}
                  {(m.attachments ?? []).length > 0 && (
                    <div className="msg-attachments">
                      {(m.attachments ?? []).map((f) => (
                        <SentAttachment key={f.id} file={f} />
                      ))}
                    </div>
                  )}
                  {m.text && <div className="msg-user-bubble">{m.text}</div>}
                </div>
              ) : (
                <div key={m.seq} data-compacted={m.seq < compactedAt ? 'true' : undefined}>
                  <AssistantMessage
                    session={active}
                    message={m}
                    live={m.status === 'pending' ? live : null}
                    onHistory={openTimeline}
                    onFollowup={m === lastAssistant && !waiting && !readOnly ? send : undefined}
                    onApprove={readOnly ? undefined : answerApproval}
                    onQuestion={readOnly ? undefined : answerQuestion}
                    onRetry={() => {
                      const q = [...messages].reverse().find((x) => x.role === 'user' && x.seq < m.seq)
                      if (q) void send(q.text)
                    }}
                  />
                </div>
              ),
            )}
            <div ref={end} />
          </div>
        </div>

        <footer className="chat-dock">
          {readOnly && (
            <p className="notice small" data-testid="read-only-run">
              {phrase(
                'chat.others-read',
                {
                  name: view?.owner_name ?? sessions?.find((s) => s.id === active)?.owner_name ?? 'a member',
                  kind: agent || view?.agent_id ? 'run' : 'chat',
                },
                ({ name, kind }) => `${name}’s ${kind}: you can read it, not write in it.`,
              )}
            </p>
          )}
          {!readOnly && active !== NEW && view?.mode === 'continue' && (
            <p className="chat-faint small" data-testid="others-continue">
              {phrase('chat.others-continue', view.owner_name ?? 'a member', (name) => `${name}’s chat — you can ask here.`)}
            </p>
          )}
          {error && (
            <p role="alert" className="chat-error" data-testid="ask-error">
              {error}
              <button type="button" aria-label="Dismiss" onClick={() => setError(null)}>
                ×
              </button>
            </p>
          )}
          <form
            hidden={readOnly}
            className={`composer${dragging ? ' dragging' : ''}`}
            onSubmit={(e) => {
              e.preventDefault()
              void send(draft, true)
            }}
            onDragOver={(e) => {
              if (Array.from(e.dataTransfer?.types ?? []).includes('Files')) {
                e.preventDefault()
                setDragging(true)
              }
            }}
            onDragLeave={() => setDragging(false)}
            onDrop={(e) => {
              if (e.dataTransfer?.files?.length) {
                e.preventDefault()
                addFiles(e.dataTransfer.files)
              }
              setDragging(false)
            }}
          >
            {attached.length > 0 && (
              <div className="composer-files" aria-label="Attached files">
                {attached.map((u) => (
                  <div
                    key={u.key}
                    className={`composer-file ${u.status}`}
                    data-testid="attachment-chip"
                    data-status={u.status}
                    title={u.error ?? u.note ?? undefined}
                  >
                    {u.preview ? (
                      <img src={u.preview} alt="" className="composer-file-thumb" />
                    ) : (
                      <span className="composer-file-kind">{KIND_LABEL[u.kind ?? ''] ?? 'File'}</span>
                    )}
                    <span className="composer-file-name">{u.name}</span>
                    <span className="chat-faint small">
                      {u.status === 'uploading'
                        ? 'uploading…'
                        : u.status === 'failed'
                          ? (u.error ?? 'failed')
                          : fileSize(u.size)}
                    </span>
                    <button
                      type="button"
                      className="composer-file-remove"
                      aria-label={`Remove ${u.name}`}
                      onClick={() => removeUpload(u.key)}
                    >
                      ×
                    </button>
                  </div>
                ))}
              </div>
            )}
            <input
              ref={picker}
              type="file"
              multiple
              hidden
              aria-label="Choose files to attach"
              onChange={(e) => {
                addFiles(e.target.files)
                e.target.value = ''
              }}
            />
            <textarea
              rows={1}
              value={draft}
              onChange={(e) => {
                setDraft(e.target.value)
                e.target.style.height = 'auto'
                e.target.style.height = `${Math.min(e.target.scrollHeight, 200)}px`
              }}
              onKeyDown={(e) => {
                if (e.key === 'Enter' && !e.shiftKey && !e.nativeEvent.isComposing) {
                  e.preventDefault()
                  if (!waiting) void send(draft, true)
                }
              }}
              onPaste={(e) => {
                const pasted = e.clipboardData?.files
                if (pasted && pasted.length) {
                  // A screenshot or copied file is attached, not typed.
                  if (!e.clipboardData.getData?.('text')) e.preventDefault()
                  addFiles(pasted)
                }
              }}
              placeholder={
                waiting
                  ? 'Waiting for the reply — you can open another chat meanwhile…'
                  : agent
                    ? active === NEW
                      ? `Tell ${agent.name} what to do…`
                      : 'Follow up, or give it another task…'
                    : active === NEW
                      ? 'Ask about this project…'
                      : 'Reply…'
              }
              aria-label="Message"
            />
            {draft.startsWith('/') && 'compact'.startsWith(draft.slice(1).split(/\s/)[0].toLowerCase()) && (
              <p className="composer-hint" data-testid="command-hint">
                <code>/compact</code> [what to keep] — summarise this chat; older messages are no longer
                sent
              </p>
            )}
            <div className="composer-bar">
              <button
                type="button"
                className="composer-attach"
                aria-label="Attach files"
                title="Attach files — any kind: documents, code, spreadsheets, images, audio, video, zip. You can also drop or paste them here."
                onClick={() => picker.current?.click()}
              >
                <ClipIcon />
              </button>
              {draft.length > limit * 0.8 && (
                <span className={`composer-count${tooLong ? ' over' : ''}`} data-testid="char-count">
                  {draft.length.toLocaleString('en-US')} / {limit.toLocaleString('en-US')}
                </span>
              )}
              {!agent && (
              <>
              <button
                type="button"
                className={`composer-toggle${includeSources ? ' on' : ''}`}
                aria-pressed={includeSources}
                onClick={() => setIncludeSources((v) => !v)}
                title="Also read collected material, and GitHub, Confluence, Jira and Slack directly as they are now"
              >
                {includeSources ? 'Memory + sources (live)' : 'Approved memory only'}
              </button>
              <button
                type="button"
                className={`composer-toggle${includePending ? ' on' : ''}`}
                aria-pressed={includePending}
                aria-label="Include pending claims (labeled)"
                onClick={() => setIncludePending((v) => !v)}
              >
                {includePending ? 'Including pending' : 'Pending excluded'}
              </button>
              </>
              )}
              {project && (
                <Slot
                  name="composer.place"
                  project={project}
                  agent={agent?.id}
                  tags={placeTags}
                  value={placeChoice}
                  onPick={setPlaceChoice}
                />
              )}
              {chatModels && (
                <>
                  <ModelPicker chatModels={chatModels} value={modelChoice} onChange={setModelChoice} />
                  {efforts.length > 0 && (
                    <select
                      className="composer-select"
                      aria-label="Reasoning effort"
                      value={effortChoice}
                      onChange={(e) => setEffortChoice(e.target.value)}
                      title="How hard the model thinks before answering: higher is slower and costs more"
                    >
                      <option value="">
                        {chatModels.default_effort && !modelChoice
                          ? `Effort: default (${chatModels.default_effort})`
                          : 'Effort: model default'}
                      </option>
                      {efforts.map((e) => (
                        <option key={e} value={e}>
                          Effort: {e}
                        </option>
                      ))}
                    </select>
                  )}
                </>
              )}
              {waiting ? (
                <button
                  type="button"
                  className="composer-send composer-stop"
                  aria-label="Stop"
                  title="Stop this reply — then send a follow-up"
                  onClick={() => void stop()}
                  data-testid="chat-stop"
                >
                  <StopIcon />
                </button>
              ) : (
                <button
                  type="submit"
                  className="composer-send"
                  aria-label="Send"
                  disabled={
                    sending ||
                    tooLong ||
                    stillUploading ||
                    blocked.length > 0 ||
                    (!draft.trim() && readyFiles.length === 0)
                  }
                >
                  <SendIcon />
                </button>
              )}
            </div>
          </form>
          {blocked.length > 0 && (
            <p className="composer-warning" role="alert" data-testid="attachments-blocked">
              {pickedName} cannot read {blocked.map((u) => u.name).join(', ')} — pick a model that can,
              or remove {blocked.length === 1 ? 'it' : 'them'}.
            </p>
          )}
          <Slot name="chat.model-note" provider={chatModels?.provider} models={chatModels} />
          {modelProblem && (
            <p className="composer-warning" role="alert" data-testid="model-problem">
              {modelProblem}
            </p>
          )}
          {chatModels?.default_offered === false && !modelChoice && (
            <p className="composer-warning" role="alert" data-testid="model-warning">
              {chatModels.note}{' '}
              {(() => {
                const s = chatModels.models.find((m) => m.id === chatModels.suggestion)
                return s ? (
                  <button type="button" className="link" onClick={() => setModelChoice(s.id)}>
                    Use {s.label ?? s.id}
                  </button>
                ) : null
              })()}
            </p>
          )}
          <p className="chat-disclaimer">
            {agent
              ? `${agent.name} follows its instructions; every command and what it read is shown with its reply.`
              : 'Answers cite project memory and sources. The chat changes memory only when you apply a change it proposes.'}
          </p>
        </footer>
      </div>

      {timelineFor && (
        <div
          className="chat-modal"
          role="dialog"
          aria-modal="true"
          aria-labelledby="claim-history-title"
          onClick={() => setTimelineFor(null)}
        >
          <div className="chat-modal-card" data-testid="timeline" onClick={(e) => e.stopPropagation()}>
            <div className="chat-modal-head">
              <h4 id="claim-history-title">Claim history</h4>
              <button type="button" aria-label="Close" autoFocus onClick={() => setTimelineFor(null)}>
                ×
              </button>
            </div>
            {timelineError && <p role="alert">{timelineError}</p>}
            {timeline === null && !timelineError && <p className="chat-faint">Loading history…</p>}
            {timeline && (
              <table>
                <thead>
                  <tr>
                    <th>v</th>
                    <th>claim</th>
                    <th>review</th>
                    <th>lifecycle</th>
                    <th>effective</th>
                    <th>known at</th>
                  </tr>
                </thead>
                <tbody>
                  {timeline.map((t) => (
                    <tr key={t.claim_version}>
                      <td>{t.claim_version}</td>
                      <td>{t.statement ?? `${t.subject} ${t.predicate} ${t.object_value}`}</td>
                      <td>{t.review_status}</td>
                      <td>{t.lifecycle}</td>
                      <td>{t.effective_from ?? 'unknown'}</td>
                      <td>{t.known_at ?? 'unknown'}</td>
                    </tr>
                  ))}
                </tbody>
              </table>
            )}
          </div>
        </div>
      )}
    </section>
  )
}

/** A trailing "Follow-up:" list, split off streamed text as the server does. */
function splitFollowups(text: string): { body: string; followups: string[] } {
  const lines = text.split('\n')
  let at = -1
  lines.forEach((l, i) => {
    if (/^(?:follow[- ]?ups?|follow-up questions):?$/i.test(l.trim().replace(/[*#_]/g, '').trim())) at = i
  })
  if (at < 0) return { body: text, followups: [] }
  const followups = lines
    .slice(at + 1)
    .map((l) => l.trim().replace(/^(?:[-*•]|\d+[.)])\s*/, '').trim())
    .filter(Boolean)
  return { body: lines.slice(0, at).join('\n').trimEnd(), followups }
}

/** Slot characters never come from a reply's own text. */
const noSlots = (t: string) => t.split(SLOT_OPEN).join('').split(SLOT_CLOSE).join('')

const ITEM_LINE = /^\s*(?:[-*•+]|\d+[.)])\s/

/**
 * A stored reply's sections as one Markdown document — consecutive list items
 * form one list — with a slot where each section's citations go.
 */
/** The reply as plain Markdown, for the clipboard: no citation slots. */
export function replyMarkdown(sections: ReplySection[]): string {
  return replyDocument(sections)
    .split(SLOT_OPEN)
    .map((part, i) => (i === 0 ? part : part.slice(part.indexOf(SLOT_CLOSE) + 1)))
    .join('')
    .replace(/[ \t]+$/gm, '')
    .trim()
}

function replyDocument(sections: ReplySection[]): string {
  let doc = ''
  sections.forEach((s, i) => {
    const text = noSlots(s.text).trimEnd()
    const prevLast = i > 0 ? (noSlots(sections[i - 1].text).trimEnd().split('\n').pop() ?? '') : ''
    const lastLine = text.split('\n').pop() ?? ''
    // An item right after an item continues the same list.
    if (i > 0) doc += ITEM_LINE.test(text) && ITEM_LINE.test(prevLast) ? '\n' : '\n\n'
    // After a code block or a table row the citations go on a line of their own.
    const own = /^\s*```/.test(lastLine) || lastLine.includes('|')
    doc += text + (own ? '\n' : ' ') + slotMark(i)
  })
  return doc
}

/**
 * What the model thought:
 * open while it thinks, folded once the answer is being written; the person
 * can open or close it at any time.
 */
function ThinkingPanel({ text, thinking = false }: { text: string; thinking?: boolean }) {
  const [chosen, setChosen] = useState<boolean | null>(null)
  const open = chosen ?? thinking
  return (
    <details
      className="msg-thinking"
      data-testid="thinking-panel"
      open={open}
      onToggle={(e) => {
        const now = (e.currentTarget as HTMLDetailsElement).open
        if (now !== open) setChosen(now)
      }}
    >
      <summary>{thinking ? 'Thinking…' : 'Thinking'}</summary>
      <div className="msg-thinking-body">
        <Markdown text={text} />
      </div>
    </details>
  )
}

/** What `/compact` left in the chat: a pending note while the model writes
 *  the summary, then a divider holding it; the messages above are still
 *  shown, no longer sent. */
function CompactNotice({ message, live }: { message: Message; live?: LiveTurn | null }) {
  if (message.status === 'pending') {
    const secs = Math.max(0, Math.round((Date.now() - new Date(message.created_at).getTime()) / 1000))
    return (
      <p className="thinking compact-note" data-testid="compacting">
        <span className="spinner" aria-hidden="true" />
        <span className="shimmer">{live?.status || 'Compacting the conversation…'}</span>
        <span className="chat-faint"> {secs}s</span>
      </p>
    )
  }
  if (message.status === 'complete') {
    return (
      <details className="compact-note done" data-testid="compacted">
        <summary>
          Conversation compacted — the messages above are no longer sent
          {message.reply?.focus ? <span className="chat-faint"> · kept: {message.reply.focus}</span> : null}
        </summary>
        <div className="compact-summary">
          <Markdown text={message.text} />
        </div>
      </details>
    )
  }
  const note =
    message.status === 'withdrawn'
      ? 'The summary of the earlier conversation was withdrawn: evidence it rested on is no longer available.'
      : message.status === 'stopped'
        ? 'Compaction stopped. The chat is unchanged.'
        : message.text || 'Compaction did not finish. The chat is unchanged.'
  return (
    <p className="compact-note failed chat-faint" data-testid="compact-failed">
      {note}
    </p>
  )
}

/** "Run this command?" / "Allow this MCP tool?" — nothing runs until you allow it. */
function ApprovalCard({
  approval,
  onAnswer,
}: {
  approval: CommandApproval
  onAnswer: (id: string, run: boolean, alwaysAllow?: ApprovalScope) => Promise<void>
}) {
  const [busy, setBusy] = useState(false)
  const mcp = approval.mcp ?? null
  const reply = (run: boolean, scope?: ApprovalScope) => {
    setBusy(true)
    void onAnswer(approval.id, run, scope).finally(() => setBusy(false))
  }
  return (
    <div
      className="chat-action"
      role="group"
      aria-label={mcp ? 'Allow an MCP tool call' : 'Allow a command'}
      data-testid="command-approval"
    >
      <p className="small">
        <strong>{mcp ? 'Allow this MCP tool?' : 'Run this command?'}</strong>{' '}
        <span className="msg-tag">{approval.place}</span>
      </p>
      <pre className="code-block">{approval.command}</pre>
      {approval.check && (
        <p className="small" data-testid="approval-check">
          {approval.check}
        </p>
      )}
      {!mcp && (
        <p className="chat-faint small">It runs only if you allow it, with the project&apos;s variables.</p>
      )}
      <div className="chat-action-buttons">
        <button
          type="button"
          className="btn btn-primary btn-sm"
          disabled={busy}
          data-testid="approve-command"
          onClick={() => reply(true, 'once')}
        >
          {mcp ? 'Allow once' : 'Run'}
        </button>
        {mcp && (
          <>
            <button
              type="button"
              className="btn btn-sm"
              disabled={busy}
              data-testid="approve-mcp-tool"
              onClick={() => reply(true, 'tool')}
            >
              Always allow {mcp.tool}
            </button>
            <button
              type="button"
              className="btn btn-sm"
              disabled={busy}
              data-testid="approve-mcp-server"
              onClick={() => reply(true, 'server')}
            >
              Always allow all from {mcp.server}
            </button>
          </>
        )}
        <button
          type="button"
          className="btn btn-ghost btn-sm"
          disabled={busy}
          data-testid="deny-command"
          onClick={() => reply(false)}
        >
          Deny
        </button>
      </div>
    </div>
  )
}

function AssistantMessage({
  message,
  live,
  onHistory,
  onFollowup,
  onRetry,
  onApprove,
  onQuestion,
  session,
}: {
  session: string
  message: Message
  /** The streamed state of this reply, while it is being written. */
  live?: LiveTurn | null
  onHistory: (claimId: string) => void
  onFollowup?: (q: string) => void
  onRetry: () => void
  /** Allow or refuse a command or MCP tool call the reply waits on; absent when read-only. */
  onApprove?: (id: string, run: boolean, alwaysAllow?: ApprovalScope) => Promise<void>
  /** Answer a question the reply waits on; absent when read-only. */
  onQuestion?: (id: string, answer: QuestionAnswer) => Promise<void>
}) {
  const [open, setOpen] = useState(false)
  const [showSteps, setShowSteps] = useState(false)
  // The source a footnote was clicked for: shown and marked in the list.
  const [focused, setFocused] = useState<string | null>(null)
  const sourcesList = useRef<HTMLOListElement>(null)
  useEffect(() => {
    if (!open || !focused) return
    const item = Array.from(sourcesList.current?.children ?? []).find(
      (li) => (li as HTMLElement).dataset.cite === focused,
    )
    item?.scrollIntoView?.({ block: 'nearest', behavior: 'smooth' })
  }, [open, focused])
  if (message.status === 'pending') {
    const secs = Math.max(0, Math.round((Date.now() - new Date(message.created_at).getTime()) / 1000))
    const stored = message.reply
    const now: LiveTurn = live ?? {
      status: stored?.status ?? ((stored?.progress ?? []).length ? 'Working…' : 'Thinking…'),
      steps: stored?.progress ?? [],
      running: stored?.running ?? null,
      text: stored?.text ?? '',
      thinking: stored?.thinking ?? '',
      approval: stored?.approval ?? null,
      question: stored?.question ?? null,
    }
    const { body, followups } = splitFollowups(now.text)
    // Citation marks as the numbers the stored reply will show: in the order
    // they are first mentioned.
    const order: string[] = []
    const number = (id: string) => {
      if (!order.includes(id)) order.push(id)
      return order.indexOf(id) + 1
    }
    return (
      <div className="msg-assistant" data-testid="thinking">
        {(now.steps.length > 0 || now.running) && <StepList steps={now.steps} running={now.running} />}
        {now.thinking && <ThinkingPanel text={now.thinking} thinking={!now.text} />}
        {body && (
          <div className="msg-section msg-body msg-live" data-testid="live-text">
            <Markdown
              text={body}
              tail={<span className="caret" aria-hidden="true" />}
              image={(_, alt) => <span className="msg-image-missing">[image: {alt}]</span>}
              cite={(id) => (
                <span className={`cite${id.startsWith('M') ? '' : id.startsWith('S') ? ' unreviewed' : ' code'}`}>
                  {number(id)}
                </span>
              )}
            />
          </div>
        )}
        {followups.length > 0 && (
          <div className="msg-followups">
            {followups.map((q) => (
              <button key={q} type="button" disabled>
                <span aria-hidden="true">↳</span> {q}
              </button>
            ))}
          </div>
        )}
        {now.approval && onApprove && <ApprovalCard approval={now.approval} onAnswer={onApprove} />}
        {now.approval && !onApprove && (
          <p className="chat-faint small">Waiting for its owner to allow a command: {now.approval.command}</p>
        )}
        {now.question && onQuestion && (
          <QuestionCard
            key={now.question.id}
            question={now.question}
            onAnswer={(a) => onQuestion(now.question!.id, a)}
          />
        )}
        <p className="thinking" data-testid="live-status">
          <span className="spinner" aria-hidden="true" />
          <span className="shimmer">{now.status}</span>
          <span className="chat-faint"> {secs}s</span>
        </p>
        {secs > 15 && (
          <p className="chat-faint small">You can open another chat meanwhile — this one keeps going.</p>
        )}
      </div>
    )
  }
  if (message.status === 'stopped') {
    const r = message.reply
    return (
      <div className="msg-assistant" data-testid="stopped-message">
        {(r?.steps ?? []).length > 0 && <StepList steps={r?.steps ?? []} />}
        {r?.thinking && <ThinkingPanel text={r.thinking} />}
        {r?.partial && (
          <div className="msg-section msg-body msg-stopped">
            <Markdown text={r.partial} />
          </div>
        )}
        <p className="chat-faint small">Stopped by you — not finished, not checked. Send a follow-up to redirect it.</p>
      </div>
    )
  }
  if (message.status === 'withdrawn') {
    return (
      <div className="msg-assistant" data-testid="assistant-message">
        <p className="chat-faint" data-testid="withdrawn">
          This answer was withdrawn: evidence it relied on is no longer available to you.
        </p>
      </div>
    )
  }
  if (message.status === 'failed' || message.status === 'interrupted' || !message.reply) {
    return (
      <div className="msg-assistant" data-testid="assistant-message">
        <p className="msg-failed">
          {message.status === 'interrupted'
            ? 'This reply was interrupted before it finished.'
            : message.text || 'This reply could not be produced.'}{' '}
          <button type="button" className="text-button" onClick={onRetry}>
            Try again
          </button>
        </p>
      </div>
    )
  }
  const reply = message.reply
  const cites = numbered(reply)
  const number = (c: ReplyCitation) => cites.findIndex((x) => citationKey(x) === citationKey(c)) + 1
  // Material nobody reviewed: collected or live-read sources and web pages —
  // not a command's own output or a file the person attached.
  const usesSources = cites.some((c) => c.kind === 'source' || c.kind === 'live' || c.kind === 'web')
  const steps = reply.steps ?? []
  // A reply that looked nothing up (a greeting) is conversation, not a claim
  // about the project: say so once instead of marking every sentence.
  const conversational = reply.mode === 'model' && steps.length === 0 && cites.length === 0
  return (
    <div className="msg-assistant" data-testid="assistant-message">
      {steps.length > 0 && (
        <button
          type="button"
          className="msg-steps-toggle"
          aria-expanded={showSteps}
          onClick={() => setShowSteps(!showSteps)}
        >
          {showSteps ? '▾' : '▸'} Used {steps.length} tool{steps.length === 1 ? '' : 's'}
        </button>
      )}
      {showSteps && <StepList steps={steps} />}
      {reply.thinking && <ThinkingPanel text={reply.thinking} />}
      <div className="msg-section msg-body">
        {/* Markdown as React text nodes — no HTML interpretation of reply text */}
        <Markdown
          text={replyDocument(reply.sections)}
          image={(id, alt) => {
            const img = (reply.images ?? []).find((i) => i.id === id)
            return img ? (
              <ChatImage image={img} alt={alt} session={session} />
            ) : (
              <span className="msg-image-missing">[image: {alt}]</span>
            )
          }}
          slot={(n) => {
            const s = reply.sections[n]
            if (!s) return null
            const seen = new Set<string>()
            const unique = s.citations.filter((c) => {
              const k = citationKey(c)
              if (seen.has(k)) return false
              seen.add(k)
              return true
            })
            return (
              <>
                {unique.map((c) => (
                  <button
                    key={citationKey(c)}
                    type="button"
                    className={`cite${c.kind === 'source' ? ' unreviewed' : c.kind === 'code' || c.kind === 'live' || c.kind === 'web' ? ' code' : ''}`}
                    aria-label={`Source ${number(c)}`}
                    title={`${c.label} — ${readableLocator(c.locator)}`}
                    onClick={() => {
                      setFocused(citationKey(c))
                      setOpen(true)
                    }}
                  >
                    {number(c)}
                  </button>
                ))}
              </>
            )
          }}
        />
      </div>
      {(reply.questions ?? []).map((q) =>
        !q.answer && onFollowup ? (
          // Nobody answered in time: answering now is the next message.
          <QuestionCard key={q.id} question={q} later onAnswer={async (a) => onFollowup(answerText(a))} />
        ) : (
          <AnsweredQuestion key={q.id} q={q} />
        ),
      )}
      {(reply.actions ?? []).map((a) => (
        <ActionCard key={a.id} action={a} />
      ))}
      {(reply.files ?? []).length > 0 && (
        <div className="msg-files" data-testid="chat-files">
          {(reply.files ?? []).map((f) => (
            <FileCard key={f.id} file={f} session={session} />
          ))}
        </div>
      )}
      {reply.uncertainty.length > 0 && (
        <ul className="msg-caveats">
          {reply.uncertainty.map((u, i) => (
            <li key={i}>{u}</li>
          ))}
        </ul>
      )}
      {reply.notes.map((n, i) => (
        <p key={i} className="msg-note">
          {n}
        </p>
      ))}
      <div className="msg-meta">
        <CopyButton
          className="msg-meta-button"
          label="Copy"
          title="Copy the whole reply as Markdown"
          text={() => replyMarkdown(reply.sections)}
        />
        {cites.length > 0 && (
          <button type="button" className="msg-meta-button" aria-expanded={open} onClick={() => setOpen(!open)}>
            {open ? 'Hide sources' : `${cites.length} source${cites.length === 1 ? '' : 's'}`}
          </button>
        )}
        {reply.mode === 'extractive' && <span className="msg-tag">approved memory only</span>}
        {usesSources && <span className="msg-tag warn">uses unreviewed sources</span>}
        {conversational && <span className="chat-faint small">answered without looking anything up</span>}
        {reply.abstained && <span className="msg-tag">not known from project material</span>}
        {((reply.mode === 'model' && reply.model) || (reply.usage && reply.usage.usage.calls > 0)) && (
          // The model, what it read and what it cost, on request.
          <details className="msg-details" data-testid="reply-details">
            <summary>Details</summary>
            {reply.mode === 'model' && reply.model && (
              <span className="chat-faint small" title={reply.model}>
                {modelName(reply.model, reply.model_label)}
                {reply.effort && ` · effort ${reply.effort}`}
                {steps.length > 0 &&
                  ` · found ${reply.read_claims} memory item${reply.read_claims === 1 ? '' : 's'}, ${reply.read_sources} source${reply.read_sources === 1 ? '' : 's'}`}
              </span>
            )}
            {reply.usage && reply.usage.usage.calls > 0 && (
              <span
                className="chat-faint small"
                data-testid="reply-cost"
                title={`${reply.usage.usage.calls} model call(s), ${priceSource(reply.usage.price_source) ?? ''}`}
              >
                {tokenLine(reply.usage.usage)} ·{' '}
                {reply.usage.cost_usd === null ? 'cost unknown' : dollars(reply.usage.cost_usd)}
              </span>
            )}
          </details>
        )}
      </div>
      {open && (
        <ol className="msg-sources" data-testid="sources" ref={sourcesList}>
          {cites.map((c) => (
            <li
              key={citationKey(c)}
              data-cite={citationKey(c)}
              className={focused === citationKey(c) ? 'focused' : undefined}
              aria-current={focused === citationKey(c) ? 'true' : undefined}
            >
              <span className={`msg-source-num${c.kind === 'source' ? ' unreviewed' : c.kind === 'code' || c.kind === 'live' || c.kind === 'web' ? ' code' : ''}`}>
                {number(c)}
              </span>
              <div className="msg-source-body">
                <div className="msg-source-head">
                  <span
                    className={`msg-source-label${c.kind === 'source' ? ' unreviewed' : c.kind === 'code' || c.kind === 'live' || c.kind === 'web' ? ' code' : ''}`}
                  >
                    {c.label}
                  </span>
                  {freshness(c) && (
                    <span
                      className={`msg-tag${c.status === 'withdrawn' || c.status === 'superseded' ? ' warn' : ''}`}
                      data-testid="citation-freshness"
                    >
                      {freshness(c)}
                    </span>
                  )}
                  {(() => {
                    const origin = originOf(c)
                    const href = safeHref(c.source_url)
                    if (!origin && !href) return null
                    return href ? (
                      <a
                        className="msg-source-origin"
                        href={href}
                        target="_blank"
                        rel="noopener noreferrer"
                        title={`Open the original: ${href}`}
                      >
                        {c.source_title || !origin ? origin || 'Open original' : `Open in ${origin}`} ↗
                      </a>
                    ) : (
                      <span className="msg-source-origin">{origin}</span>
                    )
                  })()}
                  {!repeatsTitle(c) && (
                    <span className="msg-source-where" title={readableLocator(c.locator)}>
                      {readableLocator(c.locator)}
                    </span>
                  )}
                  {c.kind === 'claim' && c.claim_id && (
                    <button
                      type="button"
                      className="text-button"
                      onClick={() => onHistory(c.claim_id as string)}
                      aria-label={`Show history for ${c.claim_id}`}
                    >
                      history
                    </button>
                  )}
                </div>
                {c.quote && <blockquote>{c.quote}</blockquote>}
              </div>
            </li>
          ))}
        </ol>
      )}
      {onFollowup && reply.followup_questions.length > 0 && (
        <div className="msg-followups">
          {reply.followup_questions.map((q) => (
            <button key={q} type="button" onClick={() => onFollowup(q)}>
              <span aria-hidden="true">↳</span> {q}
            </button>
          ))}
        </div>
      )}
    </div>
  )
}

function ClipIcon() {
  return (
    <svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2" aria-hidden="true">
      <path d="M21.44 11.05l-9.19 9.19a6 6 0 0 1-8.49-8.49l9.19-9.19a4 4 0 0 1 5.66 5.66l-9.2 9.19a2 2 0 0 1-2.83-2.83l8.49-8.48" />
    </svg>
  )
}

function RailIcon() {
  return (
    <svg width="16" height="16" viewBox="0 0 16 16" aria-hidden="true">
      <rect x="2" y="3" width="12" height="10" rx="2" fill="none" stroke="currentColor" strokeWidth="1.5" />
      <path d="M6 3v10" stroke="currentColor" strokeWidth="1.5" />
    </svg>
  )
}

function PlusIcon() {
  return (
    <svg width="16" height="16" viewBox="0 0 16 16" aria-hidden="true">
      <path d="M8 3v10M3 8h10" stroke="currentColor" strokeWidth="1.8" strokeLinecap="round" />
    </svg>
  )
}

function PencilIcon() {
  return (
    <svg width="14" height="14" viewBox="0 0 16 16" aria-hidden="true">
      <path
        d="M10.5 2.5l3 3L6 13H3v-3l7.5-7.5z"
        stroke="currentColor"
        strokeWidth="1.4"
        fill="none"
        strokeLinejoin="round"
      />
    </svg>
  )
}

function TrashIcon() {
  return (
    <svg width="14" height="14" viewBox="0 0 16 16" aria-hidden="true">
      <path
        d="M3 4.5h10M6.5 4.5V3h3v1.5M4.5 4.5l.6 8.5h5.8l.6-8.5"
        stroke="currentColor"
        strokeWidth="1.4"
        fill="none"
        strokeLinecap="round"
        strokeLinejoin="round"
      />
    </svg>
  )
}

function StopIcon() {
  return (
    <svg width="14" height="14" viewBox="0 0 14 14" aria-hidden="true">
      <rect x="2" y="2" width="10" height="10" rx="2" fill="currentColor" />
    </svg>
  )
}

function SendIcon() {
  return (
    <svg width="16" height="16" viewBox="0 0 16 16" aria-hidden="true">
      <path
        d="M8 13V3M3.5 7.5 8 3l4.5 4.5"
        stroke="currentColor"
        strokeWidth="1.9"
        fill="none"
        strokeLinecap="round"
        strokeLinejoin="round"
      />
    </svg>
  )
}

