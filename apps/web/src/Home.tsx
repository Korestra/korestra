// SPDX-License-Identifier: Apache-2.0
import { useQuery, useQueryClient } from '@tanstack/react-query'
import { useState, type ReactNode } from 'react'
import { apiFetch } from './session'
import Brief, { fetchBrief } from './Brief'
import { useFeedback, type AgentRuns } from './Agent'
import { FULL_ACCESS, tint, useAccess, useSelectedProject, useSelectedProjectRow } from './ProjectPicker'
import { Slot } from './registry'
import { pathOf, setView, type View } from './nav'
import { PRODUCT } from './product'

/**
 * A project's home: what needs the
 * person, what changed, the agent, the memory's sections. It takes over
 * Overview and Brief. Everything here is read from the ledger — no model.
 */

/** "3 minutes ago", "yesterday", or the date. */
export function ago(iso: string | null | undefined, now = Date.now()): string {
  if (!iso) return 'never'
  const t = new Date(iso).getTime()
  if (Number.isNaN(t)) return iso
  const s = Math.round((now - t) / 1000)
  if (s < 0) {
    const m = Math.round(-s / 60)
    return m < 60 ? `in ${Math.max(1, m)} min` : `in ${Math.round(m / 60)} h`
  }
  if (s < 60) return 'just now'
  if (s < 3600) return `${Math.round(s / 60)} min ago`
  if (s < 86400) return `${Math.round(s / 3600)} h ago`
  if (s < 2 * 86400) return 'yesterday'
  return new Date(t).toLocaleDateString()
}

/** A link to another page that keeps the project in the address. */
export function PageLink({ view, className, children }: { view: View; className?: string; children: ReactNode }) {
  return (
    <a
      href={`${pathOf(view)}${window.location.search}`}
      className={className}
      onClick={(e) => {
        if (e.metaKey || e.ctrlKey || e.shiftKey || e.button !== 0) return
        e.preventDefault()
        setView(view)
      }}
    >
      {children}
    </a>
  )
}

function Icon({ d }: { d: string }) {
  return (
    <svg className="icon" viewBox="0 0 24 24" aria-hidden="true">
      <path d={d} />
    </svg>
  )
}

const ICON = {
  conflict: 'M16 3h5v5M4 20 21 3M21 16v5h-5M15 15l6 6M4 4l5 5',
  warn: 'M12 9v4M12 17h.01M10.3 3.9 1.8 18a2 2 0 0 0 1.7 3h17a2 2 0 0 0 1.7-3L13.7 3.9a2 2 0 0 0-3.4 0z',
  quote: 'M3 21c3 0 7-1 7-8V5H3v8h4c0 3-1 5-4 5zM14 21c3 0 7-1 7-8V5h-7v8h4c0 3-1 5-4 5z',
  check: 'M20 6 9 17l-5-5',
  eye: 'M2 12s4-7 10-7 10 7 10 7-4 7-10 7S2 12 2 12zM12 15a3 3 0 1 0 0-6 3 3 0 0 0 0 6z',
  play: 'M7 4v16l13-8z',
  ask: 'M21 12a8 8 0 0 1-11.6 7.1L4 20l1-4.6A8 8 0 1 1 21 12z',
  clock: 'M12 22a10 10 0 1 0 0-20 10 10 0 0 0 0 20zM12 6v6l4 2',
}

interface Need {
  key: string
  tone: 'conflict' | 'warn' | 'korestra' | 'ok'
  icon: string
  title: string
  sub: string
  action: string
  view: View
}

interface InboxCounts {
  conflicts: unknown[]
  added: unknown[]
  waiting: unknown[]
  settled?: unknown[]
  from_korestra?: unknown[]
}

const plural = (n: number, one: string, many = `${one}s`) => `${n} ${n === 1 ? one : many}`

function useInboxCounts(project: string | null, enabled: boolean) {
  return useQuery({
    queryKey: ['inbox-counts', project],
    enabled: !!project && enabled,
    refetchInterval: 60_000,
    queryFn: async (): Promise<InboxCounts | null> => {
      const res = await apiFetch(`/api/v1/projects/${project}/review/inbox`)
      if (!res.ok) return null
      const d = (await res.json()) as Partial<InboxCounts>
      // Every list is optional to the page: an older or partial answer counts as empty.
      return {
        conflicts: d.conflicts ?? [],
        added: d.added ?? [],
        waiting: d.waiting ?? [],
        settled: d.settled ?? [],
        from_korestra: d.from_korestra ?? [],
      }
    },
  })
}

/** How many decisions wait in the Inbox (the menu's count). */
export function useInboxCount(project: string | null, enabled: boolean): number {
  const q = useInboxCounts(project, enabled)
  const d = q.data
  if (!d) return 0
  return d.conflicts.length + d.waiting.length + (d.from_korestra?.length ?? 0)
}

function NeedsYou({ project }: { project: string }) {
  const access = useAccess() ?? FULL_ACCESS
  const inbox = useInboxCounts(project, access.review)
  const feedback = useFeedback(project)
  const brief = useQuery({
    queryKey: ['brief', project],
    queryFn: () => fetchBrief(project),
    enabled: access.manage,
    retry: false,
  })
  const needs: Need[] = []
  const i = inbox.data
  if (access.review && i) {
    if (i.conflicts.length)
      needs.push({
        key: 'conflicts',
        tone: 'conflict',
        icon: ICON.conflict,
        title: `${plural(i.conflicts.length, 'conflict')} to answer`,
        sub: 'Sources disagree; memory keeps the old statement until you choose.',
        action: 'Decide',
        view: 'inbox',
      })
    if (i.waiting.length)
      needs.push({
        key: 'waiting',
        tone: 'warn',
        icon: ICON.eye,
        title: `${plural(i.waiting.length, 'statement')} waiting for approval`,
        sub: 'Nothing is published until you approve it.',
        action: 'Review',
        view: 'inbox',
      })
    if (i.from_korestra?.length)
      needs.push({
        key: 'korestra',
        tone: 'korestra',
        icon: ICON.quote,
        title: `${plural(i.from_korestra.length, 'statement')} from ${PRODUCT}’s own words`,
        sub: `A source repeats an earlier ${PRODUCT} answer. Check it before it counts.`,
        action: 'Review',
        view: 'inbox',
      })
    if (i.settled?.length)
      needs.push({
        key: 'settled',
        tone: 'ok',
        icon: ICON.check,
        title: `The agent settled ${plural(i.settled.length, 'conflict')}`,
        sub: 'A newer source decided it. Reopen it if it is wrong.',
        action: 'See',
        view: 'inbox',
      })
  }
  const findings = (feedback.data ?? []).filter((f) => f.status === 'open' && f.kind === 'finding').length
  if (findings && (access.review || access.manage))
    needs.push({
      key: 'findings',
      tone: 'warn',
      icon: ICON.warn,
      title: `${plural(findings, 'finding')} from the agent`,
      sub: 'Something it read looks wrong or risky.',
      action: 'Look',
      view: 'agents',
    })
  const b = brief.data
  if (access.manage && b && Array.isArray(b.errors) && Array.isArray(b.watched_not_read)) {
    if (b.errors.length)
      needs.push({
        key: 'errors',
        tone: 'warn',
        icon: ICON.warn,
        title: `${plural(b.errors.length, 'problem')} since you last looked`,
        sub: b.errors[0].explained.what,
        action: 'Fix',
        view: 'activity',
      })
    if (b.watched_not_read.length)
      needs.push({
        key: 'watched',
        tone: 'warn',
        icon: ICON.clock,
        title: `${plural(b.watched_not_read.length, 'watched place')} not read`,
        sub: 'The agent meant to look again and has not.',
        action: 'Open',
        view: 'sources',
      })
  }
  if (i?.added.length && access.review)
    needs.push({
      key: 'added',
      tone: 'ok',
      icon: ICON.check,
      title: `${plural(i.added.length, 'statement')} added to memory`,
      sub: 'Nothing conflicted, so they were published. Mark them read or withdraw one.',
      action: 'Read',
      view: 'inbox',
    })
  const loading = (access.review && inbox.isPending) || feedback.isPending
  if (!loading && needs.length === 0)
    return (
      <section className="card needs needs-clear" aria-label="Needs you" data-testid="needs-you">
        <span className="icon-tile ok">
          <Icon d={ICON.check} />
        </span>
        <span className="rows-main">
          <span className="rows-title">Nothing needs you</span>
          <span className="faint small">New conflicts and agent findings show up here first.</span>
        </span>
      </section>
    )
  return (
    <section className="card needs" aria-labelledby="needs-title" data-testid="needs-you">
      <div className="card-header">
        <h3 id="needs-title" className="card-title">
          Needs you {needs.length > 0 && <span className="faint needs-count">{needs.length}</span>}
        </h3>
      </div>
      {loading && needs.length === 0 ? (
        <p className="card-body muted small">Looking…</p>
      ) : (
        <ul className="rows">
          {needs.map((n) => (
            <li key={n.key} data-testid={`need-${n.key}`}>
              <span className={`icon-tile ${n.tone}`}>
                <Icon d={n.icon} />
              </span>
              <span className="rows-main">
                <span className="rows-title">{n.title}</span>
                <span className="faint small">{n.sub}</span>
              </span>
              <PageLink view={n.view} className="btn btn-sm">
                {n.action}
              </PageLink>
            </li>
          ))}
        </ul>
      )}
    </section>
  )
}

function AgentMini({ project }: { project: string }) {
  const client = useQueryClient()
  const [notice, setNotice] = useState<string | null>(null)
  const runs = useQuery({
    queryKey: ['agent-runs', project],
    queryFn: async (): Promise<AgentRuns | null> => {
      const res = await apiFetch(`/api/v1/projects/${project}/agent/runs`)
      if (!res.ok) return null
      return (await res.json()) as AgentRuns
    },
    refetchInterval: (q) => (q.state.data?.running ? 5000 : false),
  })
  const last = runs.data?.runs[0]
  const running = runs.data?.running ?? false
  const percent = last?.context?.percent
  return (
    <section className="card" aria-labelledby="agent-mini-title" data-testid="home-agent">
      <div className="card-header">
        <h3 id="agent-mini-title" className="card-title">
          Project agent
        </h3>
        <span className={`status-text${running ? ' busy' : ''}`}>
          <span className="dot" aria-hidden="true" />
          {running ? 'Reading' : last?.status === 'failed' ? 'Last run failed' : 'Idle'}
        </span>
      </div>
      <div className="card-body stack-sm">
        {last ? (
          <p className="small">
            Last run {ago(last.finished_at ?? last.started_at)}: kept {last.references_stored}, proposed{' '}
            {last.proposals}
            {last.conflicts ? `, ${plural(last.conflicts, 'conflict')}` : ''}.
          </p>
        ) : (
          <p className="small muted">It has not run for this project yet.</p>
        )}
        {typeof percent === 'number' && (
          <div>
            <div className="meter-row small">
              <span className="faint">Context used</span>
              <span>{Math.round(percent)}%</span>
            </div>
            <div className="progress" role="img" aria-label={`Context ${Math.round(percent)} percent`}>
              <span style={{ width: `${Math.min(100, percent)}%` }} />
            </div>
          </div>
        )}
        {notice && (
          <p className="small muted" role="status">
            {notice}
          </p>
        )}
        <div className="row">
          <button
            type="button"
            className="btn btn-sm"
            disabled={running}
            onClick={async () => {
              const res = await apiFetch(`/api/v1/projects/${project}/agent/run`, { method: 'POST', body: '{}' })
              const data = await res.json().catch(() => ({}))
              setNotice(
                res.ok
                  ? data.started
                    ? 'The agent is reading the sources.'
                    : 'A run is already going.'
                  : `Not started: ${data.detail ?? data.error ?? res.status}`,
              )
              void client.invalidateQueries({ queryKey: ['agent-runs', project] })
            }}
          >
            <Icon d={ICON.play} />
            Run now
          </button>
          <PageLink view="agents" className="btn btn-sm btn-ghost">
            Runs and instructions
          </PageLink>
        </div>
      </div>
    </section>
  )
}

/** A document's sections: its top-level headings, or the second level under a single title. */
export function sections(content: string): string[] {
  const at = (level: number) =>
    content
      .split('\n')
      .filter((l) => new RegExp(`^#{${level}}\\s+`).test(l))
      .map((l) => l.replace(/^#+\s+/, '').trim())
  const top = at(1)
  return top.length > 1 ? top : at(2)
}

/** The memory document's sections. */
function MemoryOutline({ project }: { project: string }) {
  const q = useQuery({
    queryKey: ['memory-outline', project],
    queryFn: async (): Promise<{ headings: string[]; version: number | null }> => {
      const res = await apiFetch(`/api/v1/projects/${project}/memory`)
      if (!res.ok) return { headings: [], version: null }
      const data = (await res.json()) as { content?: string; version?: number; claim_count?: number }
      return {
        headings: sections(String(data.content ?? '')),
        version: data.claim_count ? (data.version ?? null) : null,
      }
    },
  })
  const h = q.data?.headings ?? []
  return (
    <section className="card" aria-labelledby="outline-title" data-testid="home-memory">
      <div className="card-header">
        <h3 id="outline-title" className="card-title">
          Memory
        </h3>
        {q.data?.version != null && <span className="faint small">version {q.data.version}</span>}
      </div>
      {h.length === 0 ? (
        <p className="card-body small muted">{q.isPending ? 'Loading…' : 'Nothing is approved yet.'}</p>
      ) : (
        <ul className="link-list">
          {h.slice(0, 8).map((x) => (
            <li key={x}>
              <PageLink view="memory" className="nav-item">
                <span className="nav-label">{x}</span>
              </PageLink>
            </li>
          ))}
        </ul>
      )}
    </section>
  )
}

/** Someone who reads (and does not decide) starts from a question. */
function AskHero({ name }: { name: string }) {
  return (
    <section className="ask-hero" aria-label="Ask">
      <PageLink view="ask" className="ask-hero-box">
        <Icon d={ICON.ask} />
        <span className="grow">Ask anything about {name}…</span>
        <span className="btn btn-primary btn-sm">Ask</span>
      </PageLink>
      <p className="faint small">Every answer cites the memory and sources it rests on.</p>
    </section>
  )
}

export default function Home({ canCreate = true }: { canCreate?: boolean }) {
  const project = useSelectedProject()
  const row = useSelectedProjectRow()
  const known = useAccess()
  const access = known ?? FULL_ACCESS
  if (!project) {
    return (
      <div className="home-empty" data-testid="home-empty">
        <h2 className="page-title">Start with a project</h2>
        <p className="muted">
          A project is a name, a description and the places its knowledge lives — repositories, pages, tickets,
          channels, files.
        </p>
        {canCreate && (
          <Slot
            name="home.start"
            fallback={
              <a
                className="btn btn-primary"
                href="/projects"
                onClick={(e) => {
                  e.preventDefault()
                  setView('projects')
                }}
              >
                Set up the project
              </a>
            }
          />
        )}
      </div>
    )
  }
  // Nothing is asked for until the person's role in the project is known.
  if (!known) return <p className="muted">Loading…</p>
  const name = row?.name ?? 'this project'
  const decides = access.review || access.manage
  return (
    <div className="home" data-testid="home">
      <div className="page-head home-head">
        <div className="home-title">
          <span className="avatar square lg" style={tint(row?.name ?? '')} aria-hidden="true">
            {(row?.name ?? '?').trim().charAt(0).toUpperCase()}
          </span>
          <div>
            <h2 className="page-title">{row?.name ?? 'Home'}</h2>
            {row?.lifecycle === 'archived' && <p className="page-sub">Archived — the agent does not run.</p>}
          </div>
        </div>
        {decides && (
          <div className="row">
            <PageLink view="ask" className="btn btn-primary">
              <Icon d={ICON.ask} />
              Ask
            </PageLink>
          </div>
        )}
      </div>
      {decides ? <NeedsYou project={project} /> : <AskHero name={name} />}
      <div className="home-grid">
        <section className="home-main" aria-labelledby="changed-title">
          <h3 id="changed-title" className="section-title">
            What changed
          </h3>
          <Brief embedded />
        </section>
        <aside className="home-aside">
          {access.manage && <AgentMini project={project} />}
          <MemoryOutline project={project} />
        </aside>
      </div>
    </div>
  )
}
