// SPDX-License-Identifier: Apache-2.0
import { modelName } from './models'
import { useState } from 'react'
import { useQuery } from '@tanstack/react-query'
import { Slot, text } from './registry'
import { apiFetch } from './session'
import { useSelectedProject, useSelectedProjectRow } from './ProjectPicker'
import { dollars, tokens, priceSource } from './cost'

/**
 * "there should a page or something that will show total cost on each agent
 * run. And cost should be also shown for each chat too".
 * Agent runs, the
 * viewer's own chats and memory rewrites, each with input, cache-read,
 * cache-write and output tokens and what they cost; totals on top.
 *
 * "Usage should be shown based on user per day … a filter that can be
 * selected in hours or in minutes, basically in a time range of timestamp.
 * Also, it should be based on user's timezone.":
 * a period is whole days of
 * the viewer's time zone (Today starts at their midnight), Custom is any
 * range to the minute, and each day is a row of its own.
 */

interface Counted {
  model_calls: number
  input_tokens: number
  cache_read_tokens: number
  cache_write_tokens: number
  output_tokens: number
  cost_usd: number | null
}

interface Totals extends Counted {
  count: number
  cost_usd: number
  unpriced: number
}

interface RunRow extends Counted {
  id: string
  project: string
  trigger: string
  status: string
  model: string | null
  /** The model's name for people. */
  model_label?: string | null
  started_at: string
  price_source: string
}

interface ChatRow extends Counted {
  id: string
  project: string
  title: string
  replies: number
  models: string[]
  model_labels?: string[]
  unpriced_replies: number
  last_at: string | null
}

interface RewriteRow extends Counted {
  id: string
  project: string
  model: string | null
  model_label?: string | null
  decisions: number
  created_at: string
  price_source: string
}

interface EmbeddingRow extends Counted {
  id: string
  project: string
  operation: 'store' | 'retrieve'
  source: string
  model: string
  model_label?: string | null
  provider: string
  created_at: string
  price_source: string
}

interface EmbeddingTotals extends Totals {
  store_calls?: number
  store_tokens?: number
  store_cost_usd?: number
  retrieve_calls?: number
  retrieve_tokens?: number
  retrieve_cost_usd?: number
}

interface Page {
  page: number
  page_size: number
  total: number
}

interface DayRow extends Counted {
  /** `YYYY-MM-DD` in `range.time_zone`. */
  day: string
  agent_runs: number
  chat_replies: number
  memory_rewrites: number
  rag_embeddings?: number
  cost_usd: number
  unpriced: number
}

type ListKey = 'agent_runs' | 'chats' | 'memory_rewrites' | 'rag_embeddings' | 'by_day'

export interface UsageBody {
  days: number
  /** What was counted: `[from, to)`, open when null. */
  range?: { from: string | null; to: string | null; time_zone: string }
  by_day?: DayRow[]
  pages?: Partial<Record<ListKey, Page>>
  agent_runs: RunRow[]
  chats: ChatRow[]
  memory_rewrites: RewriteRow[]
  rag_embeddings?: EmbeddingRow[]
  by_kind: {
    agent_runs: Totals
    chats: Totals
    memory_rewrites: Totals
    rag_embeddings?: EmbeddingTotals
  }
  totals: Totals
  note: string
  /** Whether the caller administers a project here: only then are its agent
   *  runs and memory rewrites theirs to see. */
  project_costs?: boolean
}

/** Whole days of the viewer's zone: "7 days" is today and the six before. */
const PERIODS: Array<{ days: number; label: string }> = [
  { days: 1, label: 'Today' },
  { days: 7, label: '7 days' },
  { days: 30, label: '30 days' },
  { days: 0, label: 'All time' },
]

/** The viewer's time zone, as the browser knows it. */
function viewerZone(): string {
  try {
    return Intl.DateTimeFormat().resolvedOptions().timeZone || 'UTC'
  } catch {
    return 'UTC'
  }
}

/** Days, or a range of `datetime-local` values (the viewer's wall time). */
type Period = { kind: 'days'; days: number } | { kind: 'range'; from: string; to: string }

/** `YYYY-MM-DDTHH:MM` of `d` in the viewer's zone, for a `datetime-local`. */
function localInput(d: Date): string {
  const p = (n: number) => String(n).padStart(2, '0')
  return `${d.getFullYear()}-${p(d.getMonth() + 1)}-${p(d.getDate())}T${p(d.getHours())}:${p(d.getMinutes())}`
}

/** The instant a `datetime-local` value means here; null when not one. */
function instant(value: string): Date | null {
  if (!value) return null
  const d = new Date(value)
  return Number.isNaN(d.getTime()) ? null : d
}

/** "Mon, 27 Oct 2026" for a `YYYY-MM-DD` — the day itself, not shifted. */
function dayLabel(day: string): string {
  const d = new Date(`${day}T00:00:00Z`)
  return Number.isNaN(d.getTime())
    ? day
    : d.toLocaleDateString(undefined, { weekday: 'short', day: 'numeric', month: 'short', year: 'numeric', timeZone: 'UTC' })
}

function when(t: string | null): string {
  if (!t) return '—'
  const d = new Date(t)
  return Number.isNaN(d.getTime()) ? t : d.toLocaleString()
}

const PAGE_PARAM: Record<ListKey, string> = {
  agent_runs: 'runs_page',
  chats: 'chats_page',
  memory_rewrites: 'rewrites_page',
  rag_embeddings: 'embeddings_page',
  by_day: 'days_page',
}

async function fetchUsage(
  project: string | null,
  period: Period,
  zone: string,
  pages: Record<ListKey, number>,
): Promise<UsageBody> {
  const q = new URLSearchParams()
  if (period.kind === 'days') q.set('days', String(period.days))
  else {
    const from = instant(period.from)
    const to = instant(period.to)
    if (from) q.set('from', from.toISOString())
    if (to) q.set('to', to.toISOString())
  }
  q.set('tz', zone)
  if (project) q.set('project', project)
  for (const key of Object.keys(PAGE_PARAM) as ListKey[]) {
    if (pages[key] > 0) q.set(PAGE_PARAM[key], String(pages[key]))
  }
  const res = await apiFetch(`/api/v1/usage?${q}`)
  const body = await res.json().catch(() => ({}))
  if (!res.ok) throw new Error(body.detail || body.error || `usage: ${res.status}`)
  return body as UsageBody
}

function Cells({ row }: { row: Counted }) {
  return (
    <>
      <td className="num">{row.model_calls}</td>
      <td className="num">{tokens(row.input_tokens)}</td>
      <td className="num">{tokens(row.cache_read_tokens)}</td>
      <td className="num">{tokens(row.cache_write_tokens)}</td>
      <td className="num">{tokens(row.output_tokens)}</td>
      <td className="num strong">{dollars(row.cost_usd)}</td>
    </>
  )
}

/** "1–25 of 26" with previous/next, for a table longer than one page. */
function Pager({
  page,
  label,
  testId,
  onPage,
}: {
  page: Page | undefined
  label: string
  testId: string
  onPage: (page: number) => void
}) {
  if (!page || page.total <= page.page_size) return null
  const first = page.page * page.page_size + 1
  const last = Math.min(page.total, (page.page + 1) * page.page_size)
  const pages = Math.ceil(page.total / page.page_size)
  return (
    <div className="pager" data-testid={testId}>
      <button
        type="button"
        className="btn btn-ghost btn-sm"
        aria-label={`Previous page of ${label}`}
        disabled={page.page === 0}
        onClick={() => onPage(page.page - 1)}
      >
        ‹ Previous
      </button>
      <span className="muted small">
        {first > page.total ? `0 of ${page.total}` : `${first}–${last} of ${page.total}`}
      </span>
      <button
        type="button"
        className="btn btn-ghost btn-sm"
        aria-label={`Next page of ${label}`}
        disabled={page.page + 1 >= pages}
        onClick={() => onPage(page.page + 1)}
      >
        Next ›
      </button>
    </div>
  )
}

const FIRST_PAGES: Record<ListKey, number> = {
  agent_runs: 0,
  chats: 0,
  memory_rewrites: 0,
  rag_embeddings: 0,
  by_day: 0,
}

const EMBED_SOURCE_LABEL: Record<string, string> = {
  conversion: 'conversion',
  sync_references: 'sync references',
  sync_claims: 'sync memory',
  search_references: 'search sources',
  search_memory: 'search memory',
  search_claims: 'search API/MCP',
}

/** "27 Oct 2026, 00:00 → now" in the viewer's zone. */
function rangeText(range: UsageBody['range']): string {
  if (!range) return ''
  const at = (t: string | null) => {
    if (!t) return null
    const d = new Date(t)
    return Number.isNaN(d.getTime())
      ? t
      : d.toLocaleString(undefined, { dateStyle: 'medium', timeStyle: 'short' })
  }
  const from = at(range.from)
  const to = at(range.to)
  if (!from && !to) return 'All time'
  return `${from ?? 'the beginning'} → ${to ?? 'now'}`
}

const HEAD = (
  <>
    <th className="num">Calls</th>
    <th className="num">Input</th>
    <th className="num">Cache read</th>
    <th className="num">Cache write</th>
    <th className="num">Output</th>
    <th className="num">Cost</th>
  </>
)

export default function Usage() {
  const selected = useSelectedProject()
  const selectedRow = useSelectedProjectRow()
  const [scope, setScope] = useState<'project' | 'all'>('all')
  const [period, setPeriodState] = useState<Period>({ kind: 'days', days: 30 })
  const [pages, setPages] = useState<Record<ListKey, number>>(FIRST_PAGES)
  const zone = viewerZone()
  const project = scope === 'project' ? selected : null
  const rangeFrom = period.kind === 'range' ? instant(period.from) : null
  const rangeTo = period.kind === 'range' ? instant(period.to) : null
  const badRange = period.kind === 'range' && (!rangeFrom || !rangeTo || rangeTo <= rangeFrom)
  const q = useQuery({
    queryKey: ['usage', project, period, zone, pages],
    queryFn: () => fetchUsage(project, period, zone, pages),
    enabled: !badRange,
    refetchInterval: 30_000,
    retry: false,
    placeholderData: (previous) => previous,
  })
  // Another period or project starts every table at its first page.
  const setPeriod = (p: Period) => {
    setPeriodState(p)
    setPages(FIRST_PAGES)
  }
  // Custom starts as the period shown, to the minute: today from midnight.
  const custom = () => {
    if (period.kind === 'range') return
    const now = new Date()
    const midnight = new Date(now)
    midnight.setHours(0, 0, 0, 0)
    setPeriod({ kind: 'range', from: localInput(midnight), to: localInput(now) })
  }
  const pageOf = (key: ListKey) => (page: number) => setPages((p) => ({ ...p, [key]: Math.max(0, page) }))
  const u = q.data
  const projectCosts = u?.project_costs !== false
  return (
    <>
      <div className="page-head">
        <h2 className="page-title">Usage</h2>
        <p className="page-sub">
          {projectCosts
            ? 'Tokens and cost of every agent run, your chats, memory rewrites and RAG embeddings'
            : 'Tokens and cost of your chats and RAG searches'}{' '}
          — input, cache read, cache write and output, each at its own price.
        </p>
        <Slot name="usage.head" />
        <div className="usage-controls">
          <div className="tabs usage-toggle" role="group" aria-label="Which projects">
            <button
              type="button"
              className="tab"
              aria-pressed={scope === 'all'}
              onClick={() => {
                setScope('all')
                setPages(FIRST_PAGES)
              }}
            >
              {text('usage.everything', 'Everything')}
            </button>
            <button
              type="button"
              className="tab"
              aria-pressed={scope === 'project'}
              disabled={!selected}
              onClick={() => {
                setScope('project')
                setPages(FIRST_PAGES)
              }}
            >
              {selectedRow ? selectedRow.name : 'This project'}
            </button>
          </div>
          <div className="tabs usage-toggle" role="group" aria-label="Period">
            {PERIODS.map((p) => (
              <button
                key={p.days}
                type="button"
                className="tab"
                aria-pressed={period.kind === 'days' && period.days === p.days}
                onClick={() => setPeriod({ kind: 'days', days: p.days })}
              >
                {p.label}
              </button>
            ))}
            <button type="button" className="tab" aria-pressed={period.kind === 'range'} onClick={custom}>
              Custom
            </button>
          </div>
        </div>
        {period.kind === 'range' && (
          <div className="usage-range" data-testid="usage-range">
            <label className="small">
              From{' '}
              <input
                className="input"
                type="datetime-local"
                step={60}
                value={period.from}
                max={period.to || undefined}
                onChange={(e) => setPeriod({ ...period, from: e.target.value })}
                aria-label="From"
              />
            </label>
            <label className="small">
              To{' '}
              <input
                className="input"
                type="datetime-local"
                step={60}
                value={period.to}
                min={period.from || undefined}
                onChange={(e) => setPeriod({ ...period, to: e.target.value })}
                aria-label="To"
              />
            </label>
            {badRange && (
              <span className="small" role="alert" data-testid="usage-range-error">
                Choose a start and an end after it.
              </span>
            )}
          </div>
        )}
        <p className="faint small" data-testid="usage-period">
          {u?.range ? rangeText(u.range) : ''}
          {u?.range ? ' · ' : ''}days in {u?.range?.time_zone ?? zone}
        </p>
      </div>
      {q.isError && (
        <div role="alert" className="alert">
          {(q.error as Error).message}
        </div>
      )}
      {q.isPending && <p className="muted small">Loading usage…</p>}
      {u && (
        <>
          <section className="card" aria-label="Totals">
            <div className="card-body">
              <dl className="stat-list usage-totals">
                <div>
                  <dt>Total cost</dt>
                  <dd data-testid="usage-total-cost">{dollars(u.totals.cost_usd)}</dd>
                </div>
                {projectCosts && (
                  <div>
                    <dt>Agent runs</dt>
                    <dd>{dollars(u.by_kind.agent_runs.cost_usd)}</dd>
                  </div>
                )}
                <div>
                  <dt>Your chats</dt>
                  <dd>{dollars(u.by_kind.chats.cost_usd)}</dd>
                </div>
                {projectCosts && (
                  <div>
                    <dt>Memory rewrites</dt>
                    <dd>{dollars(u.by_kind.memory_rewrites.cost_usd)}</dd>
                  </div>
                )}
                {u.by_kind.rag_embeddings && (
                  <div>
                    <dt>RAG embeddings</dt>
                    <dd data-testid="usage-rag-cost">
                      {dollars(u.by_kind.rag_embeddings.cost_usd)}
                      {(u.by_kind.rag_embeddings.store_calls || u.by_kind.rag_embeddings.retrieve_calls) ? (
                        <span className="faint small" style={{ display: 'block', fontWeight: 400 }}>
                          store {dollars(u.by_kind.rag_embeddings.store_cost_usd ?? 0)} · retrieve{' '}
                          {dollars(u.by_kind.rag_embeddings.retrieve_cost_usd ?? 0)}
                        </span>
                      ) : null}
                    </dd>
                  </div>
                )}
                <div>
                  <dt>Model calls</dt>
                  <dd>{u.totals.model_calls.toLocaleString()}</dd>
                </div>
                <div>
                  <dt>Input tokens</dt>
                  <dd>{tokens(u.totals.input_tokens)}</dd>
                </div>
                <div>
                  <dt>Cache read / write</dt>
                  <dd>
                    {tokens(u.totals.cache_read_tokens)} / {tokens(u.totals.cache_write_tokens)}
                  </dd>
                </div>
                <div>
                  <dt>Output tokens</dt>
                  <dd>{tokens(u.totals.output_tokens)}</dd>
                </div>
              </dl>
              {u.totals.unpriced > 0 && (
                <div className="notice" data-testid="usage-unpriced">
                  {u.totals.unpriced} run(s) or repl(ies) used a model with no known price; their
                  tokens are counted, their cost is not in the total. A project admin sets the model&apos;s prices
                  (US dollars per million tokens) on Settings → Model → Advanced.
                </div>
              )}
              <p className="faint small" style={{ marginBottom: 0 }}>
                {u.note}
              </p>
            </div>
          </section>

          <section className="card" aria-label="Per day">
            <div className="card-header">
              <div>
                <h2 className="card-title">Per day</h2>
                <p className="card-sub">
                  Each day from midnight to midnight in {u.range?.time_zone ?? zone}, newest first.
                </p>
              </div>
            </div>
            <div className="card-body tight usage-table-wrap">
              {!u.by_day || u.by_day.length === 0 ? (
                <div className="empty">Nothing used a model in this period.</div>
              ) : (
                <table className="usage-table" data-testid="usage-days">
                  <thead>
                    <tr>
                      <th>Day</th>
                      {projectCosts && <th className="num">Runs</th>}
                      <th className="num">Replies</th>
                      {projectCosts && <th className="num">Rewrites</th>}
                      <th className="num">Embeddings</th>
                      {HEAD}
                    </tr>
                  </thead>
                  <tbody>
                    {u.by_day.map((d) => (
                      <tr key={d.day} title={d.unpriced > 0 ? `${d.unpriced} unpriced` : undefined}>
                        <td>{dayLabel(d.day)}</td>
                        {projectCosts && <td className="num">{d.agent_runs}</td>}
                        <td className="num">{d.chat_replies}</td>
                        {projectCosts && <td className="num">{d.memory_rewrites}</td>}
                        <td className="num">{d.rag_embeddings ?? 0}</td>
                        <Cells row={d} />
                      </tr>
                    ))}
                  </tbody>
                </table>
              )}
              <Pager page={u.pages?.by_day} label="days" testId="usage-days-pager" onPage={pageOf('by_day')} />
            </div>
          </section>

          {projectCosts && (
            <section className="card" aria-label="Agent runs">
              <div className="card-header">
                <div>
                  <h2 className="card-title">Agent runs</h2>
                  <p className="card-sub">Every model call of a run, its memory rewrite included.</p>
                </div>
              </div>
              <div className="card-body tight usage-table-wrap">
                {u.agent_runs.length === 0 ? (
                  <div className="empty">No agent run in this period.</div>
                ) : (
                  <table className="usage-table" data-testid="usage-runs">
                    <thead>
                      <tr>
                        <th>Started</th>
                        <th>Project</th>
                        <th>Run</th>
                        <th>Model</th>
                        {HEAD}
                      </tr>
                    </thead>
                    <tbody>
                      {u.agent_runs.map((r) => (
                        <tr key={r.id} title={priceSource(r.price_source) ?? r.price_source}>
                          <td>{when(r.started_at)}</td>
                          <td>{r.project}</td>
                          <td>
                            {r.trigger} · {r.status}
                          </td>
                          <td title={r.model ?? undefined}>{r.model ? modelName(r.model, r.model_label) : '—'}</td>
                          <Cells row={r} />
                        </tr>
                      ))}
                    </tbody>
                  </table>
                )}
                <Pager page={u.pages?.agent_runs} label="agent runs" testId="usage-runs-pager" onPage={pageOf('agent_runs')} />
              </div>
            </section>
          )}

          <section className="card" aria-label="Your chats">
            <div className="card-header">
              <div>
                <h2 className="card-title">Your chats</h2>
                <p className="card-sub">Chats are yours alone: other people’s are not listed.</p>
              </div>
            </div>
            <div className="card-body tight usage-table-wrap">
              {u.chats.length === 0 ? (
                <div className="empty">No chat reply used a model in this period.</div>
              ) : (
                <table className="usage-table" data-testid="usage-chats">
                  <thead>
                    <tr>
                      <th>Last reply</th>
                      <th>Project</th>
                      <th>Chat</th>
                      <th className="num">Replies</th>
                      {HEAD}
                    </tr>
                  </thead>
                  <tbody>
                    {u.chats.map((c) => (
                      <tr key={c.id} title={(c.model_labels ?? c.models.map((m) => modelName(m))).join(', ')}>
                        <td>{when(c.last_at)}</td>
                        <td>{c.project}</td>
                        <td>
                          {c.title}
                          {c.unpriced_replies > 0 && (
                            <span className="faint"> · {c.unpriced_replies} unpriced</span>
                          )}
                        </td>
                        <td className="num">{c.replies}</td>
                        <Cells row={c} />
                      </tr>
                    ))}
                  </tbody>
                </table>
              )}
              <Pager page={u.pages?.chats} label="chats" testId="usage-chats-pager" onPage={pageOf('chats')} />
            </div>
          </section>

          {projectCosts && (
            <section className="card" aria-label="Memory rewrites">
              <div className="card-header">
                <div>
                  <h2 className="card-title">Memory rewrites</h2>
                  <p className="card-sub">
                    The project memory document rewritten after a Submit in the Inbox or after
                    statements were published.
                  </p>
                </div>
              </div>
              <div className="card-body tight usage-table-wrap">
                {u.memory_rewrites.length === 0 ? (
                  <div className="empty">No memory rewrite in this period.</div>
                ) : (
                  <table className="usage-table" data-testid="usage-rewrites">
                    <thead>
                      <tr>
                        <th>When</th>
                        <th>Project</th>
                        <th className="num">Decisions</th>
                        <th>Model</th>
                        {HEAD}
                      </tr>
                    </thead>
                    <tbody>
                      {u.memory_rewrites.map((r) => (
                        <tr key={r.id} title={priceSource(r.price_source) ?? r.price_source}>
                          <td>{when(r.created_at)}</td>
                          <td>{r.project}</td>
                          <td className="num">{r.decisions}</td>
                          <td title={r.model ?? undefined}>{r.model ? modelName(r.model, r.model_label) : '—'}</td>
                          <Cells row={r} />
                        </tr>
                      ))}
                    </tbody>
                  </table>
                )}
                <Pager
                  page={u.pages?.memory_rewrites}
                  label="memory rewrites"
                  testId="usage-rewrites-pager"
                  onPage={pageOf('memory_rewrites')}
                />
              </div>
            </section>
          )}

          {u.rag_embeddings && (
            <section className="card" aria-label="RAG embeddings">
              <div className="card-header">
                <div>
                  <h2 className="card-title">RAG embeddings</h2>
                  <p className="card-sub">
                    Embedding calls for storing vectors (Raw → RAG conversion &amp; incremental sync) and retrieving
                    query embeddings during Hybrid RAG search.
                  </p>
                </div>
              </div>
              <div className="card-body tight usage-table-wrap">
                {u.rag_embeddings.length === 0 ? (
                  <div className="empty">No RAG embedding calls in this period.</div>
                ) : (
                  <table className="usage-table" data-testid="usage-embeddings">
                    <thead>
                      <tr>
                        <th>When</th>
                        <th>Project</th>
                        <th>Activity</th>
                        <th>Model</th>
                        <th className="num">Calls</th>
                        <th className="num">Input</th>
                        <th className="num">Cost</th>
                      </tr>
                    </thead>
                    <tbody>
                      {u.rag_embeddings.map((e) => (
                        <tr key={e.id} title={priceSource(e.price_source) ?? e.price_source}>
                          <td>{when(e.created_at)}</td>
                          <td>{e.project}</td>
                          <td>
                            {e.operation === 'store' ? 'Store' : 'Retrieve'} ·{' '}
                            {EMBED_SOURCE_LABEL[e.source] ?? e.source}
                          </td>
                          <td title={e.model}>{modelName(e.model, e.model_label)}</td>
                          <td className="num">{e.model_calls}</td>
                          <td className="num">{tokens(e.input_tokens)}</td>
                          <td className="num strong">{dollars(e.cost_usd)}</td>
                        </tr>
                      ))}
                    </tbody>
                  </table>
                )}
                <Pager
                  page={u.pages?.rag_embeddings}
                  label="RAG embeddings"
                  testId="usage-embeddings-pager"
                  onPage={pageOf('rag_embeddings')}
                />
              </div>
            </section>
          )}
        </>
      )}
    </>
  )
}
