// SPDX-License-Identifier: Apache-2.0
import { describe, expect, it, vi, beforeEach } from 'vitest'
import { render, screen, waitFor, fireEvent, within } from '@testing-library/react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { AgentCard, FeedbackCard, FindingsBanner, InstructionsCard, LearnedCard, NextRunFilesCard, SearchModeCard } from './Agent'
// The installation's one project, after the mocks.
import './one-project'

// Where the project looks: only the sources it was given (the default), or
// beyond them too — and the agent does the reading.

function wrap(ui: React.ReactNode) {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } })
  return render(<QueryClientProvider client={client}>{ui}</QueryClientProvider>)
}

function json(body: unknown, status = 200) {
  return new Response(JSON.stringify(body), {
    status,
    headers: { 'content-type': 'application/json' },
  })
}

describe('SearchModeCard', () => {
  beforeEach(() => {
    vi.restoreAllMocks()
    sessionStorage.setItem('korestra.session', 'test-session')
  })

  it('looks only at the given sources until the owner switches to dynamic search', async () => {
    let mode = 'links'
    const put: Array<Record<string, unknown>> = []
    vi.stubGlobal(
      'fetch',
      vi.fn(async (url: string, init?: RequestInit) => {
        if (String(url) === '/api/v1/projects/p-1/search-mode' && init?.method === 'PUT') {
          const body = JSON.parse(init.body as string)
          put.push(body)
          mode = body.mode
          return json({ search_mode: mode })
        }
        if (String(url) === '/api/v1/projects/p-1') return json({ id: 'p-1', search_mode: mode })
        return new Response('Not found', { status: 404 })
      }),
    )
    wrap(<SearchModeCard projectId="p-1" />)
    const links = await screen.findByTestId('search-mode-links')
    await waitFor(() => expect((links as HTMLInputElement).checked).toBe(true))
    expect(screen.getByText(/only the sources I gave/i)).toBeTruthy()
    fireEvent.click(screen.getByTestId('search-mode-dynamic'))
    await waitFor(() => expect(put).toEqual([{ mode: 'dynamic' }]))
    await waitFor(() =>
      expect((screen.getByTestId('search-mode-dynamic') as HTMLInputElement).checked).toBe(true),
    )
  })
})

describe('SearchModeCard — Slack direct messages', () => {
  beforeEach(() => {
    vi.restoreAllMocks()
    sessionStorage.setItem('korestra.session', 'test-session')
  })

  // the agent could not
  // read the owner's DMs; the owner turns them on here.
  it('reads the owner\'s DMs only after the owner turns them on', async () => {
    let include = false
    const put: Array<Record<string, unknown>> = []
    vi.stubGlobal(
      'fetch',
      vi.fn(async (url: string, init?: RequestInit) => {
        if (String(url) === '/api/v1/projects/p-1/slack-dms') {
          if (init?.method === 'PUT') {
            const body = JSON.parse(init.body as string)
            put.push(body)
            include = body.include
          }
          return json({ slack_sources: 1, include, reads_as_you: false, shared: false })
        }
        if (String(url) === '/api/v1/projects/p-1') return json({ id: 'p-1', search_mode: 'links' })
        return new Response('Not found', { status: 404 })
      }),
    )
    wrap(<SearchModeCard projectId="p-1" />)
    const box = (await screen.findByTestId('slack-dms')) as HTMLInputElement
    expect(box.checked).toBe(false)
    fireEvent.click(box)
    await waitFor(() => expect(put).toEqual([{ include: true }]))
    await waitFor(() => expect((screen.getByTestId('slack-dms') as HTMLInputElement).checked).toBe(true))
    expect(screen.getByText(/your own Slack sign-in/i)).toBeTruthy()
  })

  // in shared mode the DMs are the
  // project admin's, read with the project's Slack account.

  // A Slack login of a member reads the channels the project's account
  // cannot — with the group-DM switch off too.

  it('offers nothing when the project has no Slack source', async () => {
    vi.stubGlobal(
      'fetch',
      vi.fn(async (url: string) => {
        if (String(url) === '/api/v1/projects/p-1/slack-dms')
          return json({ slack_sources: 0, include: false, reads_as_you: true, shared: false })
        if (String(url) === '/api/v1/projects/p-1') return json({ id: 'p-1', search_mode: 'links' })
        return new Response('Not found', { status: 404 })
      }),
    )
    wrap(<SearchModeCard projectId="p-1" />)
    await screen.findByTestId('search-mode-links')
    await new Promise((r) => setTimeout(r, 20))
    expect(screen.queryByTestId('slack-dms')).toBeNull()
  })
})

describe('AgentCard', () => {
  beforeEach(() => {
    vi.restoreAllMocks()
    sessionStorage.setItem('korestra.session', 'test-session')
  })

  it('runs the agent on request and shows what it did, step by step', async () => {
    let started = 0
    vi.stubGlobal(
      'fetch',
      vi.fn(async (url: string, init?: RequestInit) => {
        if (String(url) === '/api/v1/projects/p-1/agent/run' && init?.method === 'POST') {
          started += 1
          return json({ started: true, running: true, model: 'glm (openai)' }, 202)
        }
        if (String(url) === '/api/v1/projects/p-1/agent/runs')
          return json({
            running: false,
            runs: [
              {
                id: 'r-1',
                trigger: 'schedule',
                status: 'done',
                model_calls: 12,
                references_stored: 4,
                proposals: 3,
                published: 2,
                conflicts: 1,
                set_aside: 1,
                compactions: 1,
                context_peak: 74,
                context: { used_tokens: 120000, window_tokens: 240000, percent: 50, compact_at: 80 },
                summary: 'Read the refund runbook and the PAY-9 discussion.',
                notes: 'Next: the Slack thread about SFTP.',
                error: null,
                started_at: '2026-09-24T09:00:00Z',
                finished_at: '2026-09-24T09:20:00Z',
              },
            ],
            latest_steps: [
              { n: 1, kind: 'tool', tool: 'confluence_search', detail: '{"query":"refunds"}', outcome: '2 pages' },
              { n: 2, kind: 'tool', tool: 'store_reference', detail: '{"id":"L1"}', outcome: '{"stored":"L1"}' },
              { n: 3, kind: 'compact', tool: 'compact', detail: '', outcome: 'conversation replaced by the summary' },
            ],
          })
        return new Response('Not found', { status: 404 })
      }),
    )
    wrap(<AgentCard projectId="p-1" />)
    const latest = await screen.findByTestId('agent-latest')
    // When it finished is the finish time, not the start.
    expect(latest.textContent).toContain(`finished ${new Date('2026-09-24T09:20:00Z').toLocaleString()}`)
    expect(latest.textContent).toContain(`started ${new Date('2026-09-24T09:00:00Z').toLocaleString()}`)
    expect(latest.textContent).toContain('4 kept as references')
    expect(latest.textContent).toContain('2 published')
    expect(latest.textContent).toContain('1 conflict')
    expect(latest.textContent).toContain('Read the refund runbook')
    expect(latest.textContent).toContain('Next: the Slack thread about SFTP.')
    // How full its context was, its peak and where it compacts.
    const context = screen.getByTestId('agent-context')
    expect(context.textContent).toContain('At its last step')
    expect(context.textContent).toContain('Context 50% · peak 74% · compacts at 80%')
    fireEvent.click(screen.getByText(/3 steps/))
    expect(await screen.findByText(/confluence_search/)).toBeTruthy()
    expect(screen.getByText(/conversation replaced by the summary/)).toBeTruthy()
    fireEvent.click(screen.getByRole('button', { name: /Run agent now/ }))
    await waitFor(() => expect(started).toBe(1))
  })
})

describe('AgentCard cost', () => {
  beforeEach(() => {
    vi.restoreAllMocks()
    sessionStorage.setItem('korestra.session', 'test-session')
  })

  // Costs belong to the Usage page, not to the Projects screen.
  it('shows no tokens or cost on the Projects screen', async () => {
    const run = (id: string, cost: number | null, source: string) => ({
      id,
      trigger: 'schedule',
      status: 'done',
      model_calls: 40,
      references_stored: 0,
      proposals: 0,
      published: 0,
      conflicts: 0,
      set_aside: 0,
      compactions: 0,
      context_peak: 10,
      summary: 'Read the design pages',
      notes: '',
      error: null,
      started_at: '2026-09-25T09:00:00Z',
      finished_at: '2026-09-25T09:20:00Z',
      input_tokens: 1_250_000,
      cache_read_tokens: 600_000,
      cache_write_tokens: 300_000,
      output_tokens: 20_000,
      cost_usd: cost,
      price_source: source,
    })
    vi.stubGlobal(
      'fetch',
      vi.fn(async (url: string) =>
        String(url) === '/api/v1/projects/p-1/agent/runs'
          ? json({ running: false, runs: [run('r-2', 4.52, 'provider'), run('r-1', null, 'unknown')], latest_steps: [] })
          : new Response('Not found', { status: 404 }),
      ),
    )
    wrap(<AgentCard projectId="p-1" />)
    const latest = await screen.findByTestId('agent-latest')
    expect(latest.textContent).toContain('Read the design pages')
    expect(screen.queryByTestId('agent-latest-cost')).toBeNull()
    expect(screen.queryByText('Cost of recent runs')).toBeNull()
    expect(screen.queryByTestId('agent-run-costs')).toBeNull()
    expect(latest.textContent).not.toContain('$4.52')
    expect(latest.textContent).not.toContain('cache read')
  })
})

describe('InstructionsCard', () => {
  beforeEach(() => {
    vi.restoreAllMocks()
    sessionStorage.setItem('korestra.session', 'test-session')
  })

  it('saves what the agent is told on every run and on the next run only', async () => {
    let stored = { always: '', next: '' }
    const put: Array<Record<string, unknown>> = []
    vi.stubGlobal(
      'fetch',
      vi.fn(async (url: string, init?: RequestInit) => {
        if (String(url) === '/api/v1/projects/p-1/agent/instructions') {
          if (init?.method === 'PUT') {
            const body = JSON.parse(init.body as string)
            put.push(body)
            stored = { ...stored, ...body }
          }
          return json({ ...stored, max_chars: 4000, next_set_at: null })
        }
        return new Response('Not found', { status: 404 })
      }),
    )
    wrap(<InstructionsCard projectId="p-1" />)
    const always = (await screen.findByLabelText(/Every run/)) as HTMLTextAreaElement
    const next = screen.getByLabelText(/Next run only/) as HTMLTextAreaElement
    fireEvent.change(always, { target: { value: 'Refunds matter most.' } })
    fireEvent.change(next, { target: { value: 'Read the PAY board again.' } })
    fireEvent.click(screen.getByRole('button', { name: /Save instructions/ }))
    await waitFor(() =>
      expect(put).toEqual([{ always: 'Refunds matter most.', next: 'Read the PAY board again.' }]),
    )
    expect(await screen.findByText(/Saved/)).toBeTruthy()
  })
})

describe('NextRunFilesCard', () => {
  beforeEach(() => {
    vi.restoreAllMocks()
    sessionStorage.setItem('korestra.session', 'test-session')
  })

  it('gives a file to the next run as evidence and can take it back', async () => {
    const sent: Array<Record<string, unknown>> = []
    let files: Array<Record<string, unknown>> = []
    vi.stubGlobal(
      'fetch',
      vi.fn(async (url: string, init?: RequestInit) => {
        const path = String(url)
        if (path.endsWith('/agent/next-files') && init?.method === 'POST') {
          const body = JSON.parse(init.body as string)
          sent.push(body)
          files = [
            ...files,
            {
              id: 'file-1',
              filename: body.filename,
              role: body.role,
              note: body.note,
              bytes: 12,
              status: 'waiting',
              removed_at: null,
            },
          ]
          return json(files[0], 201)
        }
        if (path.endsWith('/agent/next-files/file-1') && init?.method === 'DELETE') {
          files = []
          return json({ removed: true })
        }
        if (path.endsWith('/agent/next-files')) return json({ files, max_files: 10, max_note_chars: 500 })
        return new Response('Not found', { status: 404 })
      }),
    )
    wrap(<NextRunFilesCard projectId="p-1" />)
    fireEvent.change(await screen.findByLabelText(/How the run should use the file/), {
      target: { value: 'context' },
    })
    fireEvent.change(screen.getByLabelText(/Note for the next run file/), {
      target: { value: 'Read this first.' },
    })
    const input = screen.getByLabelText('Choose the file for the next run') as HTMLInputElement
    const file = new File(['hello'], 'brief.txt', { type: 'text/plain' })
    fireEvent.change(input, { target: { files: [file] } })
    await waitFor(() => expect(sent).toHaveLength(1))
    expect(sent[0].role).toBe('context')
    expect(sent[0].note).toBe('Read this first.')
    expect(sent[0].filename).toBe('brief.txt')
    expect(await screen.findByText('brief.txt')).toBeTruthy()
    fireEvent.click(screen.getByRole('button', { name: 'Take back' }))
    await waitFor(() => expect(screen.queryByText('brief.txt')).toBeNull())
    expect(await screen.findByText(/Taken back/)).toBeTruthy()
  })
})

// An agent gives feedback such as `Need access to ABC repo`.
describe('FeedbackCard', () => {
  beforeEach(() => {
    vi.restoreAllMocks()
    sessionStorage.setItem('korestra.session', 'test-session')
  })

  it('lists what the agent asked for, and the owner marks it done or dismisses it', async () => {
    const posted: Array<{ url: string; body: string }> = []
    let items = [
      {
        id: 'f1',
        kind: 'access',
        text: 'Need access to the acme/billing repository.',
        target: 'acme/billing',
        status: 'open',
        times: 3,
        first_seen_at: '2026-09-24T09:00:00Z',
        last_seen_at: '2026-09-26T09:00:00Z',
      },
      {
        id: 'f2',
        kind: 'tool',
        text: 'A tool for Confluence attachments.',
        target: '',
        status: 'done',
        times: 1,
        first_seen_at: '2026-09-20T09:00:00Z',
        last_seen_at: '2026-09-20T09:00:00Z',
      },
    ]
    vi.stubGlobal(
      'fetch',
      vi.fn(async (url: string, init?: RequestInit) => {
        if (init?.method === 'POST') {
          posted.push({ url: String(url), body: String(init.body) })
          items = items.map((i) => (String(url).endsWith(i.id) ? { ...i, status: 'done' } : i))
          return json({ ok: true })
        }
        if (String(url) === '/api/v1/projects/p-1/agent/feedback')
          return json({ feedback: items, open: items.filter((i) => i.status === 'open').length })
        return new Response('Not found', { status: 404 })
      }),
    )
    wrap(<FeedbackCard projectId="p-1" />)
    const open = await screen.findByTestId('feedback-f1')
    expect(open.textContent).toContain('Need access to the acme/billing repository.')
    expect(open.textContent).toContain('acme/billing')
    expect(open.textContent).toContain('3×')
    expect(open.textContent).toContain('Access')
    // Handled feedback is kept out of the way.
    expect(screen.queryByTestId('feedback-f2')).toBeNull()
    fireEvent.click(screen.getByRole('button', { name: /Mark done/ }))
    await waitFor(() => expect(posted).toHaveLength(1))
    expect(posted[0].url).toBe('/api/v1/projects/p-1/agent/feedback/f1')
    expect(JSON.parse(posted[0].body)).toEqual({ status: 'done' })
    await waitFor(() => expect(screen.queryByTestId('feedback-f1')).toBeNull())
  })

  // The full text is stored; the page shows only 4-5 lines with a button to
  // show more.
  it('shows a long piece of feedback in a few lines, with a button for all of it', async () => {
    const long = `Need access to the whole acme/billing repository.\n\nWhy:\n- refunds\n- ledger\n\n${'Detail: the reconciliation job reads a table. '.repeat(30)}END-OF-FEEDBACK`
    const items = [
      { id: 'f1', kind: 'access', text: long, target: '', status: 'open', times: 1, first_seen_at: '2026-10-01T09:00:00Z', last_seen_at: '2026-10-01T09:00:00Z' },
      { id: 'f2', kind: 'tool', text: 'A short one.', target: '', status: 'open', times: 1, first_seen_at: '2026-10-01T09:00:00Z', last_seen_at: '2026-10-01T09:00:00Z' },
    ]
    vi.stubGlobal(
      'fetch',
      vi.fn(async (url: string) =>
        String(url) === '/api/v1/projects/p-1/agent/feedback' ? json({ feedback: items, open: 2 }) : new Response('Not found', { status: 404 }),
      ),
    )
    wrap(<FeedbackCard projectId="p-1" />)
    const long1 = await screen.findByTestId('feedback-f1')
    const text = within(long1).getByTestId('feedback-text-f1')
    expect(text.className).toContain('clamped')
    // The whole text is in the page (the clamp hides lines, not words) …
    expect(text.textContent).toContain('END-OF-FEEDBACK')
    // … and one click shows it all, another goes back.
    fireEvent.click(within(long1).getByRole('button', { name: 'Show more' }))
    expect(text.className).not.toContain('clamped')
    fireEvent.click(within(long1).getByRole('button', { name: 'Show less' }))
    expect(text.className).toContain('clamped')
    // A short one has nothing to expand.
    const short = screen.getByTestId('feedback-f2')
    expect(within(short).queryByRole('button', { name: 'Show more' })).toBeNull()
    expect(within(short).getByTestId('feedback-text-f2').className).not.toContain('clamped')
  })
})

// What an agent finds is shown by kind and stands out: findings, ideas for
// features and for sources to connect, from the project agent and from chat.
describe('FeedbackCard groups', () => {
  beforeEach(() => {
    vi.restoreAllMocks()
    sessionStorage.setItem('korestra.session', 'test-session')
  })

  const at = { first_seen_at: '2026-10-06T09:00:00Z', last_seen_at: '2026-10-06T09:00:00Z', times: 1 }
  const items = [
    {
      id: 'n1', kind: 'access', text: 'Need access to acme/billing.', target: 'acme/billing', status: 'open',
      origin: 'agent', chat_id: null, items: [], ...at,
    },
    {
      id: 'f1', kind: 'finding', status: 'open', origin: 'agent', chat_id: null, target: 'PR #1634',
      text: 'workspace.enroll_url is a staging URL in all three production overlays.',
      items: [{ id: 'L7fq2m9xa', locator: 'github acme/api › pull request #1634', url: 'https://github.com/acme/api/pull/1634' }],
      ...at,
    },
    {
      id: 'i1', kind: 'connector', text: 'Connect PagerDuty.', target: 'PagerDuty', status: 'open',
      origin: 'chat', chat_id: 'c-9', items: [], ...at,
    },
    {
      id: 'i2', kind: 'prompt', text: 'Read review comments before the diff.', target: 'project-agent', status: 'open',
      origin: 'agent', chat_id: null, items: [], ...at,
    },
  ]

  function serve() {
    vi.stubGlobal(
      'fetch',
      vi.fn(async (url: string) =>
        String(url) === '/api/v1/projects/p-1/agent/feedback'
          ? json({ feedback: items, open: 4, findings: 1 })
          : new Response('Not found', { status: 404 }),
      ),
    )
  }

  it('puts findings first, drawn as warnings with links to what they rest on', async () => {
    serve()
    wrap(<FeedbackCard projectId="p-1" />)
    const findings = await screen.findByTestId('feedback-findings')
    expect(findings.textContent).toMatch(/Found in the project/)
    const finding = within(findings).getByTestId('feedback-f1')
    expect(finding.className).toContain('finding')
    const link = within(finding).getByRole('link', { name: /pull request #1634/ })
    expect(link.getAttribute('href')).toBe('https://github.com/acme/api/pull/1634')
    expect(link.getAttribute('rel')).toContain('noopener')
    // Needs and ideas are their own groups, below.
    expect(within(screen.getByTestId('feedback-needs')).getByTestId('feedback-n1')).toBeTruthy()
    const ideas = screen.getByTestId('feedback-ideas')
    expect(within(ideas).getByTestId('feedback-i1').textContent).toContain('Connector')
    expect(within(ideas).getByTestId('feedback-i1').textContent).toContain('from a chat')
    expect(within(ideas).getByTestId('feedback-i2').textContent).toContain('Prompt')
    // The heading counts the findings.
    expect(screen.getByRole('heading', { name: /Agent feedback/ }).parentElement?.textContent).toContain('1 to check')
    const order = [...document.querySelectorAll('[data-testid^="feedback-"][data-testid$="s"]')].map((e) =>
      e.getAttribute('data-testid'),
    )
    expect(order.indexOf('feedback-findings')).toBeLessThan(order.indexOf('feedback-needs'))
  })

  it('shows a banner at the top of the project while a finding is open', async () => {
    serve()
    wrap(<FindingsBanner projectId="p-1" />)
    const banner = await screen.findByTestId('findings-banner')
    expect(banner.textContent).toContain('1 finding to check')
    expect(banner.querySelector('a')?.getAttribute('href')).toBe('#agent-feedback')
  })
})

// What the agent learned about how to answer and what to keep.
describe('LearnedCard', () => {
  beforeEach(() => {
    vi.restoreAllMocks()
    sessionStorage.setItem('korestra.session', 'test-session')
  })

  it('shows what the project learned and lets the owner edit it', async () => {
    const put: Array<Record<string, unknown>> = []
    let stored = {
      answering: 'Deployment questions: the runbook page.',
      collecting: 'Keep every runbook page.',
      learned_at: '2026-09-26T08:00:00Z',
      run: 'r-1',
      max_chars: 6000,
    }
    vi.stubGlobal(
      'fetch',
      vi.fn(async (url: string, init?: RequestInit) => {
        if (String(url) !== '/api/v1/projects/p-1/agent/learned') return new Response('Not found', { status: 404 })
        if (init?.method === 'PUT') {
          const body = JSON.parse(String(init.body))
          put.push(body)
          stored = { ...stored, ...body, run: null }
        }
        return json(stored)
      }),
    )
    wrap(<LearnedCard projectId="p-1" />)
    const answering = (await screen.findByLabelText('How to answer')) as HTMLTextAreaElement
    await waitFor(() => expect(answering.value).toBe('Deployment questions: the runbook page.'))
    const collecting = screen.getByLabelText('What to read and keep') as HTMLTextAreaElement
    expect(collecting.value).toBe('Keep every runbook page.')
    fireEvent.change(collecting, { target: { value: 'Keep release notes too.' } })
    fireEvent.click(screen.getByRole('button', { name: 'Save' }))
    await waitFor(() => expect(put).toHaveLength(1))
    expect(put[0]).toEqual({ answering: 'Deployment questions: the runbook page.', collecting: 'Keep release notes too.' })
  })
})


describe('AgentCard thinking', () => {
  beforeEach(() => {
    vi.restoreAllMocks()
    sessionStorage.setItem('korestra.session', 'test-session')
  })

  // An agent's run shows its thinking and the model's output.
  it("shows the model's reasoning and what it wrote instead of a tool call", async () => {
    vi.stubGlobal(
      'fetch',
      vi.fn(async (url: RequestInfo | URL) => {
        if (String(url) === '/api/v1/projects/p-1/agent/runs')
          return json({
            running: false,
            runs: [
              {
                id: 'r-1',
                trigger: 'manual',
                status: 'done',
                model_calls: 3,
                references_stored: 0,
                proposals: 0,
                published: 0,
                conflicts: 0,
                set_aside: 0,
                compactions: 0,
                context_peak: 5,
                summary: 'Read the runbook.',
                notes: '',
                error: null,
                started_at: '2026-10-06T09:00:00Z',
                finished_at: '2026-10-06T09:05:00Z',
              },
            ],
            latest_steps: [
              { n: 1, kind: 'thinking', tool: '', detail: 'The refund rule is on page 78.\nRead it first.', outcome: '' },
              { n: 2, kind: 'tool', tool: 'confluence_read_page', detail: '{"id":"78"}', outcome: '1 page' },
              { n: 3, kind: 'reply', tool: '', detail: 'Nothing else to do.', outcome: 'the model replied without tool calls' },
            ],
          })
        return new Response('Not found', { status: 404 })
      }),
    )
    wrap(<AgentCard projectId="p-1" />)
    await screen.findByTestId('agent-latest')
    fireEvent.click(screen.getByText(/3 steps/))
    const thought = await screen.findByTestId('agent-step-thinking')
    expect(thought.textContent).toContain('Thinking')
    expect(thought.textContent).toContain('The refund rule is on page 78.')
    expect(thought.textContent).toContain('Read it first.')
    const reply = screen.getByTestId('agent-step-reply')
    expect(reply.textContent).toContain('The model wrote')
    expect(reply.textContent).toContain('Nothing else to do.')
  })
})
