// SPDX-License-Identifier: Apache-2.0
import { useCallback, useEffect, useRef, useState, type ReactNode } from 'react'
import { apiFetch } from './session'
import { selectedProject, useAccess, useSelectedProject } from './ProjectPicker'
import Markdown, { safeHref } from './Markdown'
import { providerName } from './sources'
import { confirmDialog, Tabs } from './ui'
import OpenLoops from './OpenLoops'
import { FreshnessEditor } from './Freshness'
import RepoMap from './RepoMap'
import { setView } from './nav'
import { PRODUCT } from './product'
import { text } from './registry'

/** Connector ids join their parts with control characters (they render as
 *  empty boxes). Show the parts with a visible separator instead. */
function readableLocator(locator: string): string {
  return locator.replace(/[\u0000-\u001f]+/g, ' › ')
}

interface DistillStatus {
  running: boolean
  model_configured: boolean
  /** Items the agent kept as references. */
  references?: number
  agent_scheduled?: boolean
  agent_last?: {
    status: string
    trigger: string
    started_at: string
    finished_at?: string | null
    summary: string
  } | null
  revisions: number
  distilled: number
  skipped: number
  failed: number
  remaining: number
  open_proposals: number
  approved_claims: number
  unread_notifications?: number
  auto_distill?: boolean
  model?: string | null
  provider?: string | null
  effort?: string | null
  context_tokens?: number | null
  context_source?: string | null
  model_error?: string | null
  /** The provider does not offer the configured model. */
  model_warning?: string | null
  last_run: {
    proposals_created: number
    claims_dropped: number
    skipped_secret: number
    failed: number
    auto_published?: number
    notes: string[]
  } | null
}

interface EvidenceRef {
  revision_id: string
  locator: string
  quote: string
  /** Where the quote comes from, and a link to the original. */
  source_provider?: string
  source_title?: string
  source_url?: string
  /** What Korestra wrote that this quote is, when Korestra's own words were copied into
   * the source. */
  own_words?: string
}

interface ClaimSide {
  subject: string
  predicate: string
  object_value: unknown
  statement: string
  kind: string
  modality: string
  evidence: EvidenceRef[]
  claim_id?: string
  /** When it happens, in the source's words, and a date if known. */
  time_words?: string
  resolved_date?: string
  date_basis?: 'stated' | 'inferred' | string
}

/** "When: by the end of the month → 30 Sep 2026 (worked out, not stated)". */
function When({ side }: { side: ClaimSide }) {
  if (!side.time_words && !side.resolved_date) return null
  const date = side.resolved_date
    ? new Date(`${side.resolved_date}T00:00:00`).toLocaleDateString(undefined, {
        day: 'numeric',
        month: 'short',
        year: 'numeric',
      })
    : null
  return (
    <p className="small muted when-line" data-testid="when">
      When: {side.time_words ? `“${side.time_words}”` : null}
      {side.time_words && date ? ' → ' : null}
      {date}
      {date && side.date_basis === 'inferred' ? ' (worked out from when it was said, not stated)' : null}
      {!date && side.time_words ? ' (no date known)' : null}
    </p>
  )
}

interface NotificationItem {
  id: string
  title: string
  body: string
  counts: { conflicts: number; changes: number; new: number; total_open: number; added?: number }
  channels: Record<string, string>
  created_at: string
  read_at: string | null
}

/** One item that still needs the owner (`GET /review/inbox`). */
interface InboxItem {
  id: string
  title: string
  proposal_version: number
  relationship: string
  conflict: boolean
  candidate: ClaimSide
  neighbor: ClaimSide
  neighbor_proposal_id: string | null
  missing_information: string[]
  auto_published_at: string | null
  /** What may be done with it, decided by the server for its section. */
  actions: string[]
  /** The agent answered this conflict: from a source that decides it, or by which source counts. */
  settled_by?: SettledBy | null
  /** The owner left this conflict open: no reminders. */
  left_open_at?: string | null
  /** The owner reopened what a source had settled. */
  reopened_at?: string | null
}

/** What settled a conflict nobody had answered. */
interface SettledBy {
  answer: 'new' | 'recorded' | 'both'
  source: string
  evidence: Array<{ revision_id: string; locator: string; quote: string }>
  why: string
  at: string
}

interface Submission {
  id: string
  status: 'queued' | 'applying' | 'applied' | 'failed'
  items?: number
  results?: Array<{ proposal_id: string; action: string; outcome: string; detail?: string }>
  memory_status?: string
}

interface Inbox {
  conflicts: InboxItem[]
  added: InboxItem[]
  waiting: InboxItem[]
  settled?: InboxItem[]
  /** Published because the model called it compatible. */
  compatible?: InboxItem[]
  /** Resting on Korestra's own words copied into a source: never added
   * automatically. */
  from_korestra?: InboxItem[]
  auto_publish: boolean
  submission: Submission | null
  memory: { version: number; created_at: string; claim_count: number; model: string | null } | null
}

type Action = 'approve' | 'reject' | 'mark_read' | 'both' | 'edit' | 'leave_open' | 'reopen' | 'keep'
interface Staged {
  action: Action
  version: number
  /** The owner's own statement, for `edit`. */
  statement?: string
}

const ACTION_WORDS: Record<Action, string> = {
  approve: 'Will approve',
  reject: 'Will reject',
  mark_read: 'Will mark read',
  both: 'Will keep both',
  edit: 'Will replace both with your statement',
  leave_open: 'Will leave open',
  reopen: 'Will reopen',
  keep: 'Will keep both',
}

const SETTLED_ANSWER: Record<SettledBy['answer'], string> = {
  new: 'The new statement is correct',
  recorded: 'The recorded statement stands',
  both: 'Both hold',
}

/** "Something else…": both are correct, or the owner writes the correct statement. */
function SomethingElse(props: {
  item: InboxItem
  onStage: (item: InboxItem, action: Action, statement?: string) => void
}) {
  const { item } = props
  const [open, setOpen] = useState(false)
  const [choice, setChoice] = useState<'both' | 'edit'>('both')
  const [text, setText] = useState('')
  if (!open)
    return (
      <button type="button" className="btn btn-sm btn-ghost" onClick={() => setOpen(true)}>
        Something else…
      </button>
    )
  const ready = choice === 'both' || text.trim().length > 0
  return (
    <div className="something-else" role="group" aria-label={`Something else: ${item.title}`}>
      <label className="radio-row">
        <input type="radio" name={`else-${item.id}`} checked={choice === 'both'} onChange={() => setChoice('both')} />
        <span>
          <strong>Both are correct</strong> — not a conflict; keep both in project memory.
        </span>
      </label>
      <label className="radio-row">
        <input type="radio" name={`else-${item.id}`} checked={choice === 'edit'} onChange={() => setChoice('edit')} />
        <span>
          <strong>Neither as written</strong> — the correct statement replaces both:
        </span>
      </label>
      {choice === 'edit' && (
        <textarea
          aria-label="The correct statement"
          rows={2}
          maxLength={8192}
          value={text}
          onChange={(e) => setText(e.target.value)}
        />
      )}
      <div className="something-else-actions">
        <button
          type="button"
          className="btn btn-sm btn-primary"
          disabled={!ready}
          onClick={() => {
            props.onStage(item, choice, choice === 'edit' ? text.trim() : undefined)
            setOpen(false)
          }}
        >
          Stage
        </button>
        <button type="button" className="btn btn-sm btn-ghost" onClick={() => setOpen(false)}>
          Cancel
        </button>
      </div>
    </div>
  )
}

/** Staged choices survive a reload until they are submitted or discarded. */
function stagedKey(pid: string) {
  return `korestra.review.staged.${pid}`
}
function loadStaged(pid: string | null): Record<string, Staged> {
  if (!pid) return {}
  try {
    return JSON.parse(localStorage.getItem(stagedKey(pid)) ?? '{}') as Record<string, Staged>
  } catch {
    return {}
  }
}
function saveStaged(pid: string | null, staged: Record<string, Staged>) {
  if (!pid) return
  try {
    if (Object.keys(staged).length === 0) localStorage.removeItem(stagedKey(pid))
    else localStorage.setItem(stagedKey(pid), JSON.stringify(staged))
  } catch {
    /* a private window: staged choices last as long as the page */
  }
}

/** Where a quote comes from: tool, title, and a link when there is one. */
function Origin({ ev }: { ev: EvidenceRef }) {
  const title = ev.source_title || readableLocator(ev.locator)
  const href = safeHref(ev.source_url)
  return (
    <div className="quote-origin">
      {ev.source_provider && (
        <span className="badge" data-provider={ev.source_provider}>
          {providerName(ev.source_provider)}
        </span>
      )}
      {href ? (
        <a href={href} target="_blank" rel="noreferrer noopener" title={ev.locator}>
          {title} ↗
        </a>
      ) : (
        <span title={ev.locator}>{title}</span>
      )}
    </div>
  )
}

/** Quotes grouped by the item they come from, so a source is named once. */
function Evidence({ side }: { side: ClaimSide }) {
  if (side.evidence.length === 0) return null
  const groups: EvidenceRef[][] = []
  for (const ev of side.evidence) {
    const last = groups[groups.length - 1]
    if (last && last[0].revision_id === ev.revision_id) last.push(ev)
    else groups.push([ev])
  }
  return (
    <ul className="quotes">
      {groups.map((g) => (
        <li key={`${g[0].revision_id}-${g[0].locator}`}>
          <Origin ev={g[0]} />
          {/* The same words quoted twice from one item are shown once. */}
          {g
            .filter((ev, i) => g.findIndex((x) => x.quote.trim() === ev.quote.trim()) === i)
            .map((ev) => (
              <blockquote key={`${ev.locator}-${ev.quote.slice(0, 40)}`}>
                &ldquo;{ev.quote}&rdquo;
                {ev.own_words && (
                  <span className="korestra-words" data-testid="korestra-words" title={`Text ${PRODUCT} wrote, copied into this source`}>
                    {PRODUCT}&rsquo;s own words: {ev.own_words}, copied here
                  </span>
                )}
              </blockquote>
            ))}
        </li>
      ))}
    </ul>
  )
}

/** How a statement relates to what is recorded, in words. */
const RELATIONSHIP: Record<string, string> = {
  scoped_compatible: 'scoped variation',
  scoped_variation: 'scoped variation',
  intent_code_drift: 'decision vs code',
  possible_supersession: 'may replace',
  historical_transition: 'replaced earlier',
  stale_documentation: 'outdated docs',
}

/** A statement shown whole: three lines, then "Show more". */
function Statement({ text }: { text: string }) {
  const [open, setOpen] = useState(false)
  const long = text.length > 260
  return (
    <span className="item-statement">
      <span className={long && !open ? 'clamp-3' : undefined}>{text}</span>
      {long && (
        <button type="button" className="link small" aria-expanded={open} onClick={() => setOpen((o) => !o)}>
          {open ? 'Show less' : 'Show more'}
        </button>
      )}
    </span>
  )
}

/** One sentence ends with one period. */
function sentence(text: string): string {
  return text.trim().replace(/[.\s]+$/, '')
}

interface SectionProps {
  name: string
  label: string
  hint: string
  items: InboxItem[]
  staged: Record<string, Staged>
  selected: Set<string>
  /** `label` on the section's bar (for the selected items), `one` on each item. */
  buttons: Array<{ action: Action; label: string; one: string; primary?: boolean }>
  onToggle: (id: string) => void
  onToggleAll: (ids: string[], on: boolean) => void
  onStage: (items: InboxItem[], action: Action) => void
  onStageOne: (item: InboxItem, action: Action, statement?: string) => void
  onUnstage: (id: string) => void
  /** Something beside the section's own buttons (Check conflicts again). */
  extra?: ReactNode
}

function Section(props: SectionProps) {
  const { items, staged, selected } = props
  if (items.length === 0) return null
  const ids = items.map((i) => i.id)
  const chosen = items.filter((i) => selected.has(i.id))
  const allOn = ids.every((id) => selected.has(id))
  return (
    <section className={`review-section card review-${props.name}`} role="region" aria-label={props.label}>
      <div className="review-section-head">
        <div>
          <h3>
            {props.label} <span className="count">{items.length}</span>
          </h3>
          <p className="muted small">{props.hint}</p>
        </div>
        <div className="review-toolbar">
          <label className="select-all">
            <input
              type="checkbox"
              checked={allOn}
              onChange={() => props.onToggleAll(ids, !allOn)}
              aria-label={`Select all ${props.name}`}
            />
            Select all
          </label>
          {props.extra}
          {props.buttons.map((b) => (
            <button
              key={b.action}
              type="button"
              className={`btn btn-sm ${b.primary ? 'btn-primary' : b.action === 'reject' ? 'btn-danger' : b.action === 'leave_open' ? 'btn-ghost' : ''}`}
              disabled={chosen.length === 0}
              onClick={() => props.onStage(chosen, b.action)}
            >
              {b.label} ({chosen.length})
            </button>
          ))}
        </div>
      </div>
      <div className="review-items">
        {items.map((item) => {
          const s = staged[item.id]
          const twoSides = item.conflict || Boolean(item.neighbor.statement)
          return (
            <article
              key={item.id}
              className={`delta-item${s ? ' staged' : ''}${selected.has(item.id) ? ' focused' : ''}`}
              data-staged={s?.action ?? ''}
              aria-label={`Review item: ${item.title}`}
            >
              <header>
                <input
                  type="checkbox"
                  checked={selected.has(item.id)}
                  onChange={() => props.onToggle(item.id)}
                  aria-label={`Select ${item.title}`}
                />
                {twoSides ? (
                  <strong className="item-title">
                    {item.conflict
                      ? 'Two statements disagree'
                      : item.relationship === 'scoped_compatible'
                        ? 'Published as compatible: both hold, each in its own scope'
                        : item.settled_by
                        ? 'A conflict the agent settled'
                        : item.neighbor_proposal_id
                          ? 'Related to another statement'
                          : 'Related to a recorded statement'}
                  </strong>
                ) : (
                  <strong className="item-title">
                    <Statement text={item.candidate.statement || item.title} />
                  </strong>
                )}
                {item.relationship !== 'new' && (
                  <span className="badge warn">
                    {RELATIONSHIP[item.relationship] ?? item.relationship.replace(/_/g, ' ')}
                  </span>
                )}
                <span className="badge">{item.candidate.kind.replace(/_/g, ' ')}</span>
                {item.left_open_at && !s && (
                  <span className="badge" title="No reminders; the agent keeps looking for the answer">
                    Left open
                  </span>
                )}
                {s && (
                  <span className="staged-badge" data-action={s.action}>
                    {ACTION_WORDS[s.action]}
                    {s.statement ? `: “${s.statement}”` : ''}
                    <button type="button" className="link" onClick={() => props.onUnstage(item.id)}>
                      Undo
                    </button>
                  </span>
                )}
              </header>
              {item.conflict && (
                <p className="conflict-question" role="note">
                  <strong>Which is correct?</strong> The new statement disagrees with{' '}
                  {item.neighbor_proposal_id
                    ? 'another statement that is still waiting for review'
                    : 'what is recorded in project memory'}
                  . Approve to use the new one; reject to keep{' '}
                  {item.neighbor_proposal_id ? 'the other one' : 'the recorded one'}; or something else, if both are
                  correct or neither is right.
                  {item.left_open_at &&
                    ' Left open: no reminders, and the agent keeps looking in your sources for the answer.'}
                  {item.reopened_at && ' You reopened it after a source settled it: only you answer it now.'}
                </p>
              )}
              {item.settled_by && (
                <div className="conflict-note settled-note" role="note">
                  <p>
                    <strong>{SETTLED_ANSWER[item.settled_by.answer]}</strong>,{' '}
                    {item.settled_by.source.startsWith('judged by the agent') ? '' : 'settled by '}
                    <span className="source-name">{item.settled_by.source}</span> on{' '}
                    {new Date(item.settled_by.at).toLocaleDateString()}
                    {item.settled_by.why ? ` — ${sentence(item.settled_by.why)}` : ''}.
                  </p>
                  {item.settled_by.evidence.map((e) => (
                    <blockquote key={`${e.revision_id}-${e.quote}`} className="small">
                      {e.quote}
                    </blockquote>
                  ))}
                  {!item.reopened_at && (
                    <p className="muted small">Reopen it if this is wrong: memory goes back and the question is yours.</p>
                  )}
                </div>
              )}
              {twoSides ? (
                <div className="sides">
                  <div className="side side-new">
                    <h4>{item.conflict ? 'New' : item.auto_published_at ? 'Added' : 'Proposed'}</h4>
                    <p>
                      <Statement text={item.candidate.statement} />
                    </p>
                    <When side={item.candidate} />
                    <Evidence side={item.candidate} />
                  </div>
                  <div className="side side-old">
                    <h4>{item.neighbor_proposal_id ? 'Other statement (waiting)' : 'Recorded now'}</h4>
                    <p>
                      <Statement text={item.neighbor.statement} />
                    </p>
                    <When side={item.neighbor} />
                    <Evidence side={item.neighbor} />
                  </div>
                </div>
              ) : (
                <div className="single">
                  <When side={item.candidate} />
                  <Evidence side={item.candidate} />
                </div>
              )}
              {!s && (
                <div className="item-actions" role="group" aria-label={`Decide: ${item.title}`}>
                  {props.buttons
                    .filter((b) => item.actions.includes(b.action))
                    .map((b) => (
                      <button
                        key={b.action}
                        type="button"
                        className={`btn btn-sm ${b.primary ? 'btn-primary' : b.action === 'reject' ? 'btn-danger' : 'btn-ghost'}`}
                        onClick={() => props.onStageOne(item, b.action)}
                      >
                        {b.one}
                      </button>
                    ))}
                  {item.actions.includes('edit') && <SomethingElse item={item} onStage={props.onStageOne} />}
                </div>
              )}
              {item.missing_information.length > 0 && (
                <ul className="missing" aria-label="Missing information">
                  {item.missing_information.map((m) => (
                    <li key={m}>{m}</li>
                  ))}
                </ul>
              )}
            </article>
          )
        })}
      </div>
    </section>
  )
}

/** `GET /memory/rebuild`. */
interface RebuildStatus {
  running: boolean
  last: {
    status: 'reading' | 'done' | 'failed'
    statements_withdrawn: number
    read_items: number
    published: number
    conflicts: number
    detail: string
    finished_at?: string | null
  } | null
}

const plural = (n: number, one: string, many = `${one}s`) => `${n} ${n === 1 ? one : many}`

/** A memory step's outcome, as the server records it, in words. */
function memoryWords(status: string | undefined): string | null {
  if (!status) return null
  if (status.startsWith('waiting')) return 'waiting for the agent’s memory write to finish'
  if (status === 'rewriting') return 'updating the project memory'
  if (status.startsWith('unchanged: nothing')) return 'nothing is approved yet, so no memory was written'
  let m = /^unchanged: version (\d+)/.exec(status)
  if (m) return `memory unchanged (version ${m[1]}): no line moved`
  m = /^rewritten: version (\d+)/.exec(status)
  if (m) return `memory updated (version ${m[1]})`
  if (status.startsWith('failed')) return `memory not updated — ${status.replace(/^failed:\s*/, '')}`
  if (status.startsWith('skipped')) return `memory not updated — ${status.replace(/^skipped:\s*/, '')}`
  return status
}

/** What a submission did, in one line. */
function submissionWords(sub: Submission): string {
  const applied = (sub.results ?? []).filter((r) => r.outcome === 'applied').length
  const again = (sub.results ?? []).length - applied
  const parts: string[] = []
  if ((sub.results ?? []).length > 0) {
    parts.push(`${plural(applied, 'decision')} applied`)
    if (again > 0) parts.push(`${again} shown again (changed meanwhile)`)
  }
  const memory = memoryWords(sub.memory_status)
  if (memory) parts.push(memory)
  return parts.join(' · ')
}

interface SetAsideItem {
  source_id: string
  item_ref: string
  title: string
  url: string | null
  provider: string
  source: string
  reason: string
  decided_by: 'model' | 'owner' | string
  decided_at: string
}

interface SetAsidePlace {
  id: string
  provider: string
  kind: string
  container: string
  url: string
  label: string
  reason: string
  decided_by: 'model' | 'owner' | string
  decided_at: string
}

/** Project items the agent set aside as ones to ignore — archived, superseded, duplicates.
 * */
function SetAside({ pid }: { pid: string }) {
  const [items, setItems] = useState<SetAsideItem[] | null>(null)
  const [places, setPlaces] = useState<SetAsidePlace[]>([])
  const [problem, setProblem] = useState<string | null>(null)
  const load = useCallback(async () => {
    const res = await apiFetch(`/api/v1/projects/${pid}/set-aside`)
    const body = await res.json().catch(() => ({}))
    if (!res.ok) {
      setProblem(body.error || `set aside: ${res.status}`)
      return
    }
    setItems((body.items ?? []) as SetAsideItem[])
    setPlaces((body.places ?? []) as SetAsidePlace[])
  }, [pid])
  useEffect(() => {
    void load()
  }, [load])
  async function decide(
    target: { source_id: string; item_ref: string } | { place_id: string },
    action: 'put_back' | 'keep_excluded',
  ) {
    const res = await apiFetch(`/api/v1/projects/${pid}/set-aside/decide`, {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ ...target, action }),
    })
    if (!res.ok) {
      const body = await res.json().catch(() => ({}))
      setProblem(body.error || `decide: ${res.status}`)
      return
    }
    await load()
  }
  return (
    <div className="card" role="region" aria-label="Set aside">
      <div className="card-body">
        <p className="muted small">
          Items about this project that the agent set aside as ones to ignore — archived, superseded or duplicates. They
          feed no memory and chat leaves them out of its source search. Put one back to use it again; keep one set aside to
          stop it being judged again. What is not about the project, and personal talk, is not recorded at all.
        </p>
        {problem && (
          <div role="alert" className="alert">
            {problem}
          </div>
        )}
        {items === null && !problem && <p className="muted small">Loading…</p>}
        {items?.length === 0 && places.length === 0 && <p className="empty">Nothing is set aside.</p>}
        {places.length > 0 && (
          <>
            <h4 className="small">Places</h4>
            <p className="muted small">
              Whole channels, repositories, projects or spaces the agent skips in its runs. Chat can still read them.
            </p>
            <ul className="set-aside-list" aria-label="Set-aside places">
              {places.map((p) => (
                <li key={p.id} className="receipt">
                  <div className="receipt-head">
                    <div className="receipt-title">
                      {safeHref(p.url) ? (
                        <a href={safeHref(p.url)!} target="_blank" rel="noreferrer noopener">
                          {p.label}
                        </a>
                      ) : (
                        <span>{p.label}</span>
                      )}
                      <span className="badge">{p.provider}</span>
                      {p.decided_by === 'owner' && <span className="badge">kept set aside by you</span>}
                    </div>
                    <div className="row" style={{ gap: '0.4rem' }}>
                      <button
                        type="button"
                        className="btn btn-sm btn-primary"
                        onClick={() => void decide({ place_id: p.id }, 'put_back')}
                      >
                        Put back
                      </button>
                      {p.decided_by !== 'owner' && (
                        <button
                          type="button"
                          className="btn btn-sm btn-ghost"
                          onClick={() => void decide({ place_id: p.id }, 'keep_excluded')}
                        >
                          Keep set aside
                        </button>
                      )}
                    </div>
                  </div>
                  <p className="small muted" style={{ margin: '0.25rem 0 0' }}>
                    {p.reason} · {new Date(p.decided_at).toLocaleDateString()}
                  </p>
                </li>
              ))}
            </ul>
            {items && items.length > 0 && <h4 className="small">Items</h4>}
          </>
        )}
        <ul className="set-aside-list">
          {items?.map((i) => (
            <li key={`${i.source_id}/${i.item_ref}`} className="receipt">
              <div className="receipt-head">
                <div className="receipt-title">
                  {safeHref(i.url) ? (
                    <a href={safeHref(i.url)!} target="_blank" rel="noreferrer noopener">
                      {i.title}
                    </a>
                  ) : (
                    <span>{i.title}</span>
                  )}
                  <span className="badge">{i.provider}</span>
                  {i.decided_by === 'owner' && <span className="badge">kept set aside by you</span>}
                </div>
                <div className="row" style={{ gap: '0.4rem' }}>
                  <button type="button" className="btn btn-sm btn-primary" onClick={() => void decide({ source_id: i.source_id, item_ref: i.item_ref }, 'put_back')}>
                    Put back
                  </button>
                  {i.decided_by !== 'owner' && (
                    <button type="button" className="btn btn-sm btn-ghost" onClick={() => void decide({ source_id: i.source_id, item_ref: i.item_ref }, 'keep_excluded')}>
                      Keep set aside
                    </button>
                  )}
                </div>
              </div>
              <p className="small muted" style={{ margin: '0.25rem 0 0' }}>
                {i.reason.replace(/^(not about this project|set aside):\s*/, '')} ·{' '}
                {new Date(i.decided_at).toLocaleDateString()}
              </p>
            </li>
          ))}
        </ul>
      </div>
    </div>
  )
}

interface DiffLine {
  op: 'added' | 'removed' | 'same'
  text: string
  cites: string[]
}
interface MemoryDiff {
  from: { version: number; created_at: string } | null
  to: { version: number; created_at: string }
  unchanged: boolean
  added: number
  removed: number
  lines: DiffLine[]
  statements: Record<string, string>
  no_longer_in_memory: string[]
}
interface MemoryVersion {
  version: number
  created_at: string
  claim_count: number
  after_submit: boolean
}

/** A line as text, its `[C:…]` marks taken out (the statements are listed under it). */
function plainLine(text: string): string {
  return text.replace(/\s*\[C:[^\]]*\]/g, '').replace(/^#+\s*/, '')
}

/** What moved between two versions of the memory document. */
function MemoryChanges({ pid }: { pid: string }) {
  const [versions, setVersions] = useState<MemoryVersion[] | null>(null)
  const [from, setFrom] = useState<number | null>(null)
  const [to, setTo] = useState<number | null>(null)
  const [diff, setDiff] = useState<MemoryDiff | null>(null)
  const [problem, setProblem] = useState<string | null>(null)
  const [showSame, setShowSame] = useState(false)

  useEffect(() => {
    let live = true
    apiFetch(`/api/v1/projects/${pid}/memory/versions`)
      .then(async (res) => {
        const body = await res.json().catch(() => ({}))
        if (!res.ok) throw new Error(body.error || `versions: ${res.status}`)
        if (!live) return
        const list = (body.versions ?? []) as MemoryVersion[]
        setVersions(list)
        if (list.length) {
          setTo(list[0].version)
          setFrom(list.length > 1 ? list[1].version : list[0].version)
        }
      })
      .catch((e) => live && setProblem(e instanceof Error ? e.message : String(e)))
    return () => {
      live = false
    }
  }, [pid])

  useEffect(() => {
    if (from === null || to === null) return
    let live = true
    setDiff(null)
    apiFetch(`/api/v1/projects/${pid}/memory/diff?from=${from}&to=${to}`)
      .then(async (res) => {
        const body = await res.json().catch(() => ({}))
        if (!res.ok) throw new Error(body.error || `diff: ${res.status}`)
        if (live) setDiff(body as MemoryDiff)
      })
      .catch((e) => live && setProblem(e instanceof Error ? e.message : String(e)))
    return () => {
      live = false
    }
  }, [pid, from, to])

  const pick = (label: string, value: number | null, set: (v: number) => void) => (
    <label className="small">
      {label}{' '}
      <select aria-label={label} value={value ?? ''} onChange={(e) => set(Number(e.target.value))}>
        {(versions ?? []).map((v) => (
          <option key={v.version} value={v.version}>
            {v.version} · {new Date(v.created_at).toLocaleString()}
          </option>
        ))}
      </select>
    </label>
  )
  const statementsOf = (l: DiffLine) =>
    l.cites
      .map((c) => ({ id: c, text: diff?.statements[c], gone: diff?.no_longer_in_memory.includes(c) }))
      .filter((c) => c.text)
  return (
    <div className="card" role="region" aria-label="Memory changes">
      <div className="card-body">
        {problem && (
          <div role="alert" className="alert">
            {problem}
          </div>
        )}
        {versions && versions.length === 0 && <p className="muted small">No memory document yet.</p>}
        {versions && versions.length > 0 && (
          <div className="row" style={{ gap: '1rem', flexWrap: 'wrap', marginBottom: '0.75rem' }}>
            {pick('From version', from, setFrom)}
            {pick('To version', to, setTo)}
            <label className="small">
              <input type="checkbox" checked={showSame} onChange={(e) => setShowSame(e.target.checked)} /> Show unchanged
              lines
            </label>
          </div>
        )}
        {diff === null && versions && versions.length > 0 && !problem && <p className="muted small">Comparing…</p>}
        {diff && diff.unchanged && <p className="muted">No change between these versions.</p>}
        {diff && !diff.unchanged && (
          <>
            <p className="small muted">
              {diff.added} line{diff.added === 1 ? '' : 's'} added · {diff.removed} removed
            </p>
            <ul className="memory-diff">
              {diff.lines.map((l, i) =>
                l.op === 'same' && !showSame ? null : (
                  <li
                    key={i}
                    className={`diff-${l.op}`}
                    data-testid={l.op === 'same' ? undefined : `diff-${l.op}`}
                  >
                    <span className="diff-mark" aria-hidden="true">
                      {l.op === 'added' ? '+' : l.op === 'removed' ? '−' : ' '}
                    </span>
                    <span className="sr-only">{l.op === 'added' ? 'Added: ' : l.op === 'removed' ? 'Removed: ' : ''}</span>
                    <span className="diff-text">{plainLine(l.text) || '\u00a0'}</span>
                    {statementsOf(l).length > 0 && (
                      <ul className="diff-cites small">
                        {statementsOf(l).map((c) => (
                          <li key={c.id}>
                            cites: {c.text}
                            {c.gone && <span className="badge"> no longer in memory</span>}
                          </li>
                        ))}
                      </ul>
                    )}
                  </li>
                ),
              )}
            </ul>
          </>
        )}
      </div>
    </div>
  )
}

/**
 * The Inbox (decisions) or the Memory (the document and what sits beside it)
 * — one component, two pages.
 */
export default function Review({ view = 'inbox' }: { view?: 'inbox' | 'memory' }) {
  const [inbox, setInbox] = useState<Inbox | null>(null)
  /** What arrived while the agent runs, shown when asked: items do not move under the cursor. */
  const [arrived, setArrived] = useState<Inbox | null>(null)
  const [error, setError] = useState<string | null>(null)
  /** A one-off result (dismissible); long work shows its own live status. */
  const [notice, setNotice] = useState<string | null>(null)
  /** The submission this page started, followed until it is done. */
  const [tracked, setTracked] = useState<string | null>(null)
  const [busy, setBusy] = useState(false)
  const [selected, setSelected] = useState<Set<string>>(new Set())
  const [staged, setStaged] = useState<Record<string, Staged>>(() => loadStaged(selectedProject()))
  const [distill, setDistill] = useState<DistillStatus | null>(null)
  const [notifications, setNotifications] = useState<NotificationItem[]>([])
  // A notice of items to review is read once nothing waits any more: a
  // Submit took the last of them.
  const submitting = inbox?.submission?.status === 'queued' || inbox?.submission?.status === 'applying'
  const nothingWaits =
    !!inbox &&
    !submitting &&
    inbox.conflicts.length + inbox.added.length + inbox.waiting.length === 0
  useEffect(() => {
    if (nothingWaits && notifications.length > 0 && !tracked) void markNotificationsRead()
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [nothingWaits, notifications.length, tracked])
  const [memoryDoc, setMemoryDoc] = useState<{
    content: string
    statements: Record<string, string>
    claim_ids?: Record<string, string>
  } | null>(null)
  const [tab, setTab] = useState<'inbox' | 'memory' | 'aside'>(view === 'memory' ? 'memory' : 'inbox')
  const [showChanges, setShowChanges] = useState(false)
  /** The memory citation opened: its statement and history are shown. */
  const [cited, setCited] = useState<{ key: string; n: number } | null>(null)
  const [rebuild, setRebuild] = useState<RebuildStatus | null>(null)
  const project = useSelectedProject()
  // What this person may do here: everyone with
  // a role reads the memory; the inbox is the reviewers'.
  const access = useAccess()
  const canReview = access?.review ?? false
  const canReviewRef = useRef(canReview)
  canReviewRef.current = canReview
  const inboxRef = useRef<Inbox | null>(null)
  inboxRef.current = inbox

  const idsOf = (i: Inbox | null) =>
    i
      ? [...i.conflicts, ...i.added, ...i.waiting, ...(i.settled ?? []), ...(i.compatible ?? []), ...(i.from_korestra ?? [])]
          .map((x) => `${x.id}:${x.proposal_version}`)
          .sort()
          .join(',')
      : ''

  async function load(opts: { background?: boolean } = {}) {
    try {
      const pid = selectedProject()
      if (!pid) {
        setInbox(null)
        setError(null)
        return
      }
      const res = await apiFetch(`/api/v1/projects/${pid}/review/inbox`)
      if (selectedProject() !== pid) return
      const data = (await res.json()) as Inbox & { error?: string; detail?: string }
      if (selectedProject() !== pid) return
      if (!res.ok) {
        setError(`${data.error ?? res.status}${data.detail ? `: ${data.detail}` : ''}`)
        return
      }
      const current = inboxRef.current
      if (opts.background && current && idsOf(current) !== idsOf(data)) {
        // The agent is adding items: keep the list still, refresh only the
        // status, and offer the new list.
        setInbox({ ...current, submission: data.submission, memory: data.memory, auto_publish: data.auto_publish })
        setArrived(data)
      } else {
        setInbox(data)
        setArrived(null)
      }
      setError(null)
      // Choices about items that left the inbox (decided elsewhere) go too.
      const present = new Set(
        [
          ...data.conflicts,
          ...data.added,
          ...data.waiting,
          ...(data.settled ?? []),
          ...(data.compatible ?? []),
          ...(data.from_korestra ?? []),
        ].map((i) => i.id),
      )
      setStaged((prev) => {
        const next = Object.fromEntries(Object.entries(prev).filter(([id]) => present.has(id)))
        saveStaged(pid, next)
        return next
      })
      const st = await apiFetch(`/api/v1/projects/${pid}/distill`)
      if (selectedProject() !== pid) return
      if (st.ok) setDistill((await st.json()) as DistillStatus)
      try {
        const rb = await apiFetch(`/api/v1/projects/${pid}/memory/rebuild`)
        if (selectedProject() !== pid) return
        if (rb?.ok) setRebuild((await rb.json()) as RebuildStatus)
      } catch {
        // An older service without rebuilds: nothing to show.
      }
      const nt = canReviewRef.current ? await apiFetch(`/api/v1/projects/${pid}/notifications`) : null
      if (selectedProject() !== pid) return
      if (nt?.ok) {
        const n = (await nt.json()) as { items?: NotificationItem[] }
        if (selectedProject() !== pid) return
        setNotifications((n.items ?? []).filter((x) => !x.read_at))
      }
    } catch (e) {
      setError(String(e))
    }
  }

  useEffect(() => {
    setStaged(loadStaged(selectedProject()))
    setSelected(new Set())
    setMemoryDoc(null)
    setTab(view === 'memory' ? 'memory' : 'inbox')
    if (view === 'memory') void openMemory()
    setNotice(null)
    setTracked(null)
    setArrived(null)
    load()
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [project, view])

  // While the agent, a rebuild or a submission runs, refresh as it goes.
  const agentRunning = Boolean(distill?.running || rebuild?.running)
  const working = agentRunning || submitting
  useEffect(() => {
    if (!working) return
    const t = setInterval(() => {
      // A submission's own items leave as they are applied; the agent's new
      // ones wait for "Show".
      load({ background: agentRunning && !submitting })
    }, 3000)
    return () => clearInterval(t)
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [working, agentRunning, submitting])
  // The run ended: show what it found.
  useEffect(() => {
    if (!agentRunning && arrived) {
      setInbox(arrived)
      setArrived(null)
    }
  }, [agentRunning, arrived])

  function updateStaged(next: Record<string, Staged>) {
    setStaged(next)
    saveStaged(selectedProject(), next)
  }

  function toggle(id: string) {
    setSelected((prev) => {
      const next = new Set(prev)
      if (next.has(id)) next.delete(id)
      else next.add(id)
      return next
    })
  }

  function toggleAll(ids: string[], on: boolean) {
    setSelected((prev) => {
      const next = new Set(prev)
      for (const id of ids) {
        if (on) next.add(id)
        else next.delete(id)
      }
      return next
    })
  }

  function stage(items: InboxItem[], action: Action) {
    const next = { ...staged }
    for (const it of items) {
      if (it.actions.includes(action)) next[it.id] = { action, version: it.proposal_version }
    }
    updateStaged(next)
    setSelected((prev) => {
      const s = new Set(prev)
      for (const it of items) s.delete(it.id)
      return s
    })
  }

  /** "Check conflicts again". */
  async function verifyConflicts() {
    const pid = selectedProject()
    if (!pid) return
    try {
      const res = await apiFetch(`/api/v1/projects/${pid}/conflicts/verify`, { method: 'POST', body: '{}' })
      const data = await res.json().catch(() => ({}))
      setNotice(
        res.ok
          ? data.started
            ? 'The agent is looking for the answer to each open conflict. What it settles appears under “Settled by the agent”.'
            : 'An agent run is already going for this project; it looks at the open conflicts too.'
          : `Not started: ${data.detail ?? data.error ?? res.status}`,
      )
      await load()
    } catch (e) {
      setNotice(`Not started: ${e instanceof Error ? e.message : String(e)}`)
    }
  }

  function stageOne(item: InboxItem, action: Action, statement?: string) {
    if (!item.actions.includes(action)) return
    updateStaged({ ...staged, [item.id]: { action, version: item.proposal_version, statement } })
  }

  function unstage(id: string) {
    const next = { ...staged }
    delete next[id]
    updateStaged(next)
  }

  async function submit() {
    const pid = selectedProject()
    if (!pid) return
    const items = Object.entries(staged).map(([id, s]) => ({
      proposal_id: id,
      proposal_version: s.version,
      action: s.action,
      ...(s.statement ? { statement: s.statement } : {}),
    }))
    setBusy(true)
    setNotice(null)
    try {
      const res = await apiFetch(`/api/v1/projects/${pid}/review/submissions`, {
        method: 'POST',
        body: JSON.stringify({ items }),
      })
      const data = await res.json().catch(() => ({}))
      if (res.status === 202) {
        updateStaged({})
        setTracked(data.submission_id ?? null)
      } else {
        setNotice(
          `Not submitted: ${data.error ?? res.status}${data.detail ? ` — ${data.detail}` : ''}. The list was refreshed; check your choices and submit again.`,
        )
      }
      await load()
    } catch (e) {
      setNotice(`Not submitted: ${e instanceof Error ? e.message : String(e)}`)
    } finally {
      setBusy(false)
    }
  }

  async function startDistill() {
    const pid = selectedProject()
    if (!pid) return
    setNotice(null)
    const res = await apiFetch(`/api/v1/projects/${pid}/distill`, {
      method: 'POST',
      body: JSON.stringify({ max_revisions: 60 }),
    })
    const data = await res.json().catch(() => ({}))
    if (!res.ok) {
      setNotice(`Could not start: ${data.detail ?? data.error ?? res.status}`)
      return
    }
    await load()
  }

  async function markNotificationsRead() {
    const pid = selectedProject()
    if (!pid) return
    await apiFetch(`/api/v1/projects/${pid}/notifications/read`, {
      method: 'POST',
      body: JSON.stringify({}),
    })
    setNotifications([])
  }

  async function writeMemoryNow() {
    const pid = selectedProject()
    if (!pid) return
    setNotice(null)
    const res = await apiFetch(`/api/v1/projects/${pid}/memory`, {
      method: 'POST',
      body: JSON.stringify({}),
    })
    const data = await res.json().catch(() => ({}))
    if (res.status === 202) setTracked(data.submission_id ?? null)
    else setNotice(`Could not start: ${data.detail ?? data.error ?? res.status}`)
    await load()
  }

  async function rebuildMemory() {
    const pid = selectedProject()
    if (!pid) return
    const yes = await confirmDialog({
      title: 'Rebuild the project memory from scratch?',
      body: (
        <>
          <p>
            Every statement in memory now is withdrawn (it stays in history), open review items are closed,
            every source is read again from the start, and new memory is written from what is read. Your
            earlier rejections stay in force.
          </p>
          <p>On a large project this calls the model for every item and can take hours.</p>
        </>
      ),
      confirm: 'Rebuild memory',
      danger: true,
    })
    if (!yes) return
    setNotice(null)
    const res = await apiFetch(`/api/v1/projects/${pid}/memory/rebuild`, {
      method: 'POST',
      body: JSON.stringify({}),
    })
    const data = await res.json().catch(() => ({}))
    if (res.status === 202) {
      const r = data.rebuild ?? {}
      setNotice(
        `Withdrew ${plural(r.statements_withdrawn ?? 0, 'statement')} and closed ${plural(r.proposals_closed ?? 0, 'review item')}. ` +
          `${PRODUCT} is reading every source again; new memory appears as it is written.`,
      )
    } else {
      setNotice(`Not rebuilt: ${data.detail ?? data.error ?? res.status}`)
    }
    await load()
  }

  // Someone who cannot review starts on the memory; a reviewer's
  // notifications are read once the role is known.
  useEffect(() => {
    if (access && !access.review && tab !== 'memory') void openMemory()
    if (access?.review) void load({ background: true })
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [access?.review, project])

  async function openMemory() {
    setTab('memory')
    const pid = selectedProject()
    if (!pid) return
    const res = await apiFetch(`/api/v1/projects/${pid}/memory`)
    if (selectedProject() !== pid) return
    const data = await res.json().catch(() => ({}))
    if (selectedProject() !== pid) return
    setMemoryDoc(
      res.ok
        ? {
            content: String(data.content ?? ''),
            statements: (data.statements ?? {}) as Record<string, string>,
            claim_ids: (data.claim_ids ?? {}) as Record<string, string>,
          }
        : { content: '', statements: {}, claim_ids: {} },
    )
  }

  // A rewrite that finished while the document is open replaces it.
  const memoryVersion = inbox?.memory?.version
  useEffect(() => {
    if (tab === 'memory') openMemory()
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [memoryVersion])

  const stagedCount = Object.keys(staged).length
  const sub = inbox?.submission
  const mine = sub && tracked && sub.id === tracked ? sub : null
  const total = inbox
    ? inbox.conflicts.length +
      inbox.added.length +
      inbox.waiting.length +
      (inbox.settled?.length ?? 0) +
      (inbox.compatible?.length ?? 0) +
      (inbox.from_korestra?.length ?? 0)
    : 0
  const arrivedCount = arrived
    ? arrived.conflicts.length +
      arrived.added.length +
      arrived.waiting.length +
      (arrived.settled?.length ?? 0) +
      (arrived.compatible?.length ?? 0) +
      (arrived.from_korestra?.length ?? 0)
    : 0
  const nothingApproved = (distill?.approved_claims ?? 0) === 0

  const alerts = (
    <>
      {distill?.model_warning && (
        <div role="alert" className="callout warn" data-testid="model-warning">
          <strong>The configured model cannot be used.</strong> {distill.model_warning}
        </div>
      )}
      {distill?.model_error && (
        <div role="alert" className="callout danger">
          <strong>The model settings are invalid.</strong> {distill.model_error}
        </div>
      )}
      {distill && !distill.model_configured && !distill.model_error && access?.manage && (
        <div role="alert" className="callout warn">
          <strong>No model is configured.</strong> A project admin chooses one on Settings → Model.
        </div>
      )}
      {notifications.length > 0 && (
        <div className="callout info notification" role="status" data-testid="review-notification">
          <div className="callout-body">
            <strong>{notifications[0].title}</strong>
            <span className="small">{notifications[0].body}</span>
            <span className="muted small">
              {new Date(notifications[0].created_at).toLocaleString()}
              {notifications.length > 1 && ` · ${notifications.length - 1} earlier unread`}
            </span>
          </div>
          <button type="button" className="btn btn-sm btn-ghost" onClick={markNotificationsRead}>
            Mark as read
          </button>
        </div>
      )}
      {mine && (
        <div
          className={`callout${mine.status === 'failed' ? ' danger' : mine.status === 'applied' ? ' ok' : ''}`}
          role="status"
          aria-live="polite"
          data-testid="submission-progress"
          data-status={mine.status}
        >
          {mine.status === 'queued' || mine.status === 'applying' ? (
            <span>
              <span className="spinner" aria-hidden="true" />
              {mine.memory_status?.startsWith('waiting')
                ? 'Your decisions are applied. Waiting for the agent’s memory write to finish — then the project memory is updated.'
                : mine.memory_status === 'rewriting'
                  ? 'Updating the project memory…'
                  : (mine.items ?? 0) > 0
                    ? `Applying ${plural(mine.items ?? 0, 'decision')}…`
                    : 'Writing the project memory…'}
            </span>
          ) : (
            <span>
              {mine.status === 'failed' ? 'Not finished: ' : 'Done: '}
              {submissionWords(mine) || 'nothing to change'}.
            </span>
          )}
          {!(mine.status === 'queued' || mine.status === 'applying') && (
            <button type="button" className="callout-close" aria-label="Dismiss" onClick={() => setTracked(null)}>
              ×
            </button>
          )}
        </div>
      )}
      {notice && (
        <div className="callout" role="status" aria-live="polite">
          <span>{notice}</span>
          <button type="button" className="callout-close" aria-label="Dismiss" onClick={() => setNotice(null)}>
            ×
          </button>
        </div>
      )}
      {error && (
        <div className="callout danger" role="alert">
          {error}
        </div>
      )}
    </>
  )

  const last = distill?.agent_last
  const agentCard = (
    <div className="card review-side-card" data-testid="distill-panel">
      <div className="card-body">
        <h3 className="side-title">Agent</h3>
        {distill ? (
          <dl className="stat-list" data-testid="distill-status">
            <div>
              <dt>Kept as references</dt>
              <dd>{distill.references ?? 0}</dd>
            </div>
            <div>
              <dt>In memory</dt>
              <dd>{distill.approved_claims}</dd>
            </div>
          </dl>
        ) : (
          <p className="muted small">Loading…</p>
        )}
        <button
          type="button"
          className="btn btn-primary btn-block"
          data-testid="distill-button"
          disabled={!selectedProject() || !distill?.model_configured || distill?.running}
          onClick={startDistill}
        >
          {distill?.running && <span className="spinner" aria-hidden="true" />}
          {distill?.running ? 'The agent is reading…' : 'Run the agent now'}
        </button>
        {last && !distill?.running && (
          <p className="muted small side-note" data-testid="agent-last">
            Last run {last.status === 'done' ? 'finished' : last.status === 'stopped' ? 'stopped at its limit' : last.status}
            {' '}
            {new Date(last.finished_at ?? last.started_at).toLocaleString()}
            {last.status === 'failed' && ' — see Agents for why.'}
          </p>
        )}
      </div>
    </div>
  )

  const memoryCard = inbox && (
    <div className="card review-side-card">
      <div className="card-body">
        <h3 className="side-title">Project memory</h3>
        <p className="small" data-testid="memory-status">
          {inbox.memory ? (
            <>
              <span
                title="The document is written from the approved statements in its own words; one line can rest on several statements, so it may have fewer lines than statements."
              >
                Version {inbox.memory.version} · written from {plural(inbox.memory.claim_count, 'approved statement')}
              </span>
              <br />
              <span className="muted">updated {new Date(inbox.memory.created_at).toLocaleString()}</span>
            </>
          ) : (
            <span className="muted">
              {nothingApproved ? 'Nothing is approved yet.' : 'Not written yet — it is written after every Submit.'}
            </span>
          )}
        </p>
        <div className="side-actions">
          {inbox.memory && (
            <button
              type="button"
              className="btn btn-sm btn-ghost"
              onClick={() => (view === 'inbox' ? setView('memory') : void openMemory())}
            >
              View
            </button>
          )}
          {canReview && (
            <button
              type="button"
              className="btn btn-sm"
              disabled={busy || working || (nothingApproved && !inbox.memory)}
              title={nothingApproved && !inbox.memory ? 'Nothing is approved yet' : undefined}
              onClick={writeMemoryNow}
            >
              {inbox.memory ? 'Rewrite now' : 'Write it now'}
            </button>
          )}
          {access?.manage && (
            <button
              type="button"
              className="btn btn-sm btn-ghost btn-danger"
              disabled={busy || working}
              onClick={rebuildMemory}
              title="Withdraw the current memory and rebuild it from every source"
            >
              Rebuild…
            </button>
          )}
        </div>
        <p className="muted small side-note">
          Memory holds what the project is, how it works and why. Who said or did what, and when, is kept in the
          references — ask about it in chat.
        </p>
        {rebuild?.last && (
          <p className="small side-note" data-testid="rebuild-status" data-status={rebuild.last.status}>
            {rebuild.last.status === 'reading' ? (
              <>
                <span className="spinner" aria-hidden="true" />
                Rebuilding memory: {rebuild.last.read_items} read · {rebuild.last.published} published ·{' '}
                {plural(rebuild.last.conflicts, 'conflict')} so far…
              </>
            ) : rebuild.last.status === 'done' ? (
              `Last rebuild: ${rebuild.last.detail}.`
            ) : (
              `Last rebuild stopped: ${rebuild.last.detail}`
            )}
          </p>
        )}
        {sub && !mine && (
          <p className="small side-note muted" data-testid="submission-status" data-status={sub.status}>
            {sub.status === 'queued' || sub.status === 'applying' ? (
              <>
                <span className="spinner" aria-hidden="true" />
                {sub.memory_status?.startsWith('waiting')
                  ? 'Waiting for the agent’s memory write to finish…'
                  : 'Updating the project memory…'}
              </>
            ) : (
              `Last update: ${submissionWords(sub) || 'nothing to change'}.`
            )}
          </p>
        )}
      </div>
    </div>
  )

  const sectionProps = {
    staged,
    selected,
    onToggle: toggle,
    onToggleAll: toggleAll,
    onStage: stage,
    onStageOne: stageOne,
    onUnstage: unstage,
  }

  const inboxPanel = inbox && (
    <>
      {arrived && (
        <div className="callout info" role="status" data-testid="inbox-arrived">
          <span>
            The agent changed the inbox while you were looking ({plural(arrivedCount, 'item')} now).
          </span>
          <button
            type="button"
            className="btn btn-sm"
            onClick={() => {
              setInbox(arrived)
              setArrived(null)
            }}
          >
            Show
          </button>
        </div>
      )}
      {total === 0 && (
        <div className="card empty-state" role="status" data-testid="review-empty">
          <div className="empty-mark" aria-hidden="true">
            ✓
          </div>
          <h3>Nothing needs you right now</h3>
          <p className="muted small">
            {distill?.running
              ? 'The agent is reading the sources now; what it proposes appears here.'
              : 'New conflicts and new memory appear here after the agent’s next run. To read the sources now, press Run agent now on Agents.'}
          </p>
        </div>
      )}
      <Section
        {...sectionProps}
        name="conflicts"
        label="Conflicts — which is correct?"
        hint="Approve: the new statement replaces the recorded one. Reject: keep what is recorded. Something else: both are correct, or write the correct statement. Or leave it open (no reminders): the agent keeps looking in your sources."
        items={inbox.conflicts}
        buttons={[
          { action: 'approve', label: 'Approve selected', one: 'Approve', primary: true },
          { action: 'reject', label: 'Reject selected', one: 'Reject' },
          { action: 'leave_open', label: 'Leave open selected', one: 'Leave open' },
        ]}
        extra={
          <button
            type="button"
            className="btn btn-sm btn-ghost"
            title="The agent looks for each answer in project memory, the references and the linked sources"
            onClick={() => void verifyConflicts()}
          >
            Check conflicts again
          </button>
        }
      />
      <Section
        {...sectionProps}
        name="settled"
        label="Settled by the agent"
        hint="The agent answered these conflicts — from a source that decides them, or by which source counts (its reason is shown). Mark read, or reopen one to answer it yourself."
        items={inbox.settled ?? []}
        buttons={[
          { action: 'mark_read', label: 'Mark read', one: 'Mark read', primary: true },
          { action: 'reopen', label: 'Reopen selected', one: 'Reopen' },
        ]}
      />
      <Section
        {...sectionProps}
        name="compatible"
        label="Published as compatible"
        hint={`${PRODUCT} judged each of these to hold beside a recorded statement (a different scope), so it published it without asking. Keep both if that is right; reject to take the new statement out.`}
        items={inbox.compatible ?? []}
        buttons={[
          { action: 'keep', label: 'Keep both', one: 'Keep both', primary: true },
          { action: 'reject', label: 'Reject selected', one: 'Reject' },
        ]}
      />
      <Section
        {...sectionProps}
        name="from_korestra"
        label={`From ${PRODUCT}’s own words`}
        hint={`Each of these quotes text ${PRODUCT} wrote itself — a chat or agent reply, a file, the memory document — that someone copied into a source. They are never added to memory automatically: approve one if the copy is now what the project decided, reject it if not.`}
        items={inbox.from_korestra ?? []}
        buttons={[
          { action: 'approve', label: 'Approve selected', one: 'Approve', primary: true },
          { action: 'reject', label: 'Reject selected', one: 'Reject' },
        ]}
      />
      <Section
        {...sectionProps}
        name="waiting"
        label="Waiting for approval"
        hint={
          inbox.auto_publish === false
            ? 'Nothing conflicts with these; approve to add them to project memory.'
            : 'Nothing conflicts with these. They go into memory when the agent’s run ends — approve or reject them now if you want to decide first.'
        }
        items={inbox.waiting}
        buttons={[
          { action: 'approve', label: 'Approve selected', one: 'Approve', primary: true },
          { action: 'reject', label: 'Reject selected', one: 'Reject' },
        ]}
      />
      <Section
        {...sectionProps}
        name="added"
        label="Added automatically"
        hint="In project memory because nothing conflicts with them. Mark read to stop seeing them; reject to take them out."
        items={inbox.added}
        buttons={[
          { action: 'mark_read', label: 'Mark read', one: 'Mark read', primary: true },
          { action: 'reject', label: 'Reject selected', one: 'Reject' },
        ]}
      />
    </>
  )

  // Citations as numbers, in the order the document first cites them; the
  // statement each stands for on hover.
  const citeOrder: string[] = []
  const memoryPanel = (
    <>
    {memoryDoc !== null && memoryDoc.content.trim() !== '' && (
      <div className="row" style={{ justifyContent: 'flex-end', marginBottom: '0.5rem' }}>
        <button
          type="button"
          className="btn btn-sm btn-ghost"
          aria-pressed={showChanges}
          onClick={() => setShowChanges((x) => !x)}
        >
          {showChanges ? 'Hide changes' : 'What changed'}
        </button>
      </div>
    )}
    {showChanges && selectedProject() && <MemoryChanges pid={selectedProject() as string} />}
    <div className="card memory-page" role="region" aria-label="Project memory document">
      <div className="card-body">
        {memoryDoc === null ? (
          <p className="muted small">Loading…</p>
        ) : memoryDoc.content.trim() === '' ? (
          <div className="empty-state">
            <h3>No memory document yet</h3>
            <p className="muted small">
              {nothingApproved
                ? 'Nothing is approved yet. Memory is written from approved statements.'
                : 'It is written from approved statements after every Submit, or now.'}
            </p>
            <button type="button" className="btn btn-primary" disabled={nothingApproved} onClick={writeMemoryNow}>
              Write it now
            </button>
          </div>
        ) : (
          <div className="markdown">
            <Markdown
              text={memoryDoc.content}
              cite={(id) => {
                const key = id.replace(/^C:/, '')
                if (!citeOrder.includes(key)) citeOrder.push(key)
                const statement = memoryDoc.statements[key]
                const n = citeOrder.indexOf(key) + 1
                return (
                  <button
                    type="button"
                    className="cite"
                    title={statement ? `Approved statement: ${statement}` : 'An approved statement'}
                    aria-label={`Statement ${n}`}
                    aria-expanded={cited?.key === key}
                    onClick={() => setCited(cited?.key === key ? null : { key, n })}
                    data-testid="memory-cite"
                  >
                    {n}
                  </button>
                )
              }}
            />
            {cited && project && (
              <CitedStatement
                pid={project}
                claimId={memoryDoc.claim_ids?.[cited.key] ?? cited.key}
                n={cited.n}
                statement={memoryDoc.statements[cited.key]}
                onClose={() => setCited(null)}
              />
            )}
          </div>
        )}
      </div>
    </div>
    </>
  )

  return (
    <section aria-label={view === 'memory' ? 'Memory' : 'Inbox'} role="region" className="review">
      <div className="page-head review-head">
        <div>
          <h2 className="page-title">{view === 'memory' ? 'Memory' : 'Inbox'}</h2>
          <p className="page-sub">
            {view === 'memory'
              ? 'What the project is, how it works and why — written from approved statements.'
              : canReview
                ? 'Your choices wait here until you submit them together.'
                : 'Only reviewers decide here. The approved memory is on Memory.'}
          </p>
        </div>
      </div>
      {alerts}
      {!inbox && !error && selectedProject() && <p className="muted">Loading…</p>}
      {!selectedProject() && <p className="empty">{text('no-project', 'Set the project up first.')}</p>}
      {inbox && (
        <div className="review-layout">
          <div className="review-main">
            {view === 'inbox' && canReview && (
            <Tabs
              label="Inbox views"
              current={tab}
              onChange={(t) => (t === 'memory' ? void openMemory() : setTab(t))}
              tabs={[
                ...(canReview
                  ? [
                      {
                        id: 'inbox' as const,
                        label: (
                          <>
                            Inbox <span className={`count${total > 0 ? ' hot' : ''}`}>{total}</span>
                          </>
                        ),
                      },
                    ]
                  : []),
                ...(canReview ? [{ id: 'aside' as const, label: 'Set aside' }] : []),
              ]}
            />
            )}
            {tab === 'inbox' && canReview ? (
              inboxPanel
            ) : tab === 'memory' || !canReview ? (
              memoryPanel
            ) : (
              selectedProject() && <SetAside pid={selectedProject() as string} />
            )}
          </div>
          <aside className="review-aside">
            {view === 'inbox' && access?.propose && agentCard}
            {memoryCard}
            {(tab === 'memory' || !canReview) && selectedProject() && (
              <>
                <OpenLoops projectId={selectedProject() as string} canDismiss={canReview} />
                {canReview && <FreshnessEditor projectId={selectedProject() as string} />}
                {access?.manage && <RepoMap projectId={selectedProject() as string} />}
              </>
            )}
          </aside>
        </div>
      )}
      {stagedCount > 0 && (
        <div className="staged-bar" role="region" aria-label="Staged changes">
          <span>
            <strong>
              {stagedCount} change{stagedCount === 1 ? '' : 's'} staged
            </strong>{' '}
            — nothing is saved until you submit.
          </span>
          <button type="button" className="btn btn-ghost" disabled={busy} onClick={() => updateStaged({})}>
            Discard
          </button>
          <button type="button" className="btn btn-primary" disabled={busy} onClick={submit}>
            Submit
          </button>
        </div>
      )}
    </section>
  )
}

/** A version of a statement, as its history lists it. */
interface StatementVersion {
  claim_version: number
  review_status: string
  lifecycle: string
  effective_from: string | null
  known_at: string | null
  evidence_revision_ids: string[]
  statement?: string
}

/** A memory citation opened: the statement it stands for, and its history —
 *  each version, whether it was approved, since when it is known, and how
 *  many pieces of evidence it rests on. */
function CitedStatement({
  pid,
  claimId,
  n,
  statement,
  onClose,
}: {
  pid: string
  claimId: string
  n: number
  statement?: string
  onClose: () => void
}) {
  const [history, setHistory] = useState<StatementVersion[] | null>(null)
  const [failed, setFailed] = useState<string | null>(null)
  useEffect(() => {
    let live = true
    setHistory(null)
    setFailed(null)
    apiFetch(`/api/v1/projects/${pid}/claims/${encodeURIComponent(claimId)}/history`)
      .then(async (res) => {
        if (!res.ok) throw new Error(`its history could not be read (${res.status})`)
        return (await res.json()) as StatementVersion[]
      })
      .then((h) => {
        if (live) setHistory(h)
      })
      .catch((e: Error) => {
        if (live) setFailed(e.message)
      })
    return () => {
      live = false
    }
  }, [pid, claimId])
  return (
    <aside className="memory-cited" role="region" aria-label={`Statement ${n}`} data-testid="memory-cited">
      <div className="row" style={{ justifyContent: 'space-between' }}>
        <strong>Statement {n}</strong>
        <button type="button" className="btn btn-ghost btn-sm" onClick={onClose} aria-label="Close">
          ×
        </button>
      </div>
      <p>{statement ?? 'An approved statement.'}</p>
      {failed && (
        <p role="alert" className="alert small">
          {failed}
        </p>
      )}
      {!history && !failed && <p className="muted small">Reading its history…</p>}
      {history && history.length > 0 && (
        <div className="usage-table-wrap">
          <table className="usage-table small">
          <thead>
            <tr>
              <th>Version</th>
              <th>Review</th>
              <th>Known since</th>
              <th>Evidence</th>
            </tr>
          </thead>
          <tbody>
            {history.map((v) => (
              <tr key={v.claim_version}>
                <td>{v.claim_version}</td>
                <td>
                  {v.review_status}
                  {v.lifecycle !== 'active' ? ` · ${v.lifecycle}` : ''}
                </td>
                <td>{v.known_at ? new Date(v.known_at).toLocaleString() : 'unknown'}</td>
                <td>
                  {v.evidence_revision_ids.length} source item{v.evidence_revision_ids.length === 1 ? '' : 's'}
                </td>
              </tr>
            ))}
          </tbody>
        </table>
        </div>
      )}
      <p className="hint small">Ask about it in chat to see the sources it rests on, with their exact words.</p>
    </aside>
  )
}
