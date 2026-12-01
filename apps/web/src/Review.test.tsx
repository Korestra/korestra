// SPDX-License-Identifier: Apache-2.0
import { describe, expect, it, vi, beforeEach } from 'vitest'
import { fireEvent, render as rtlRender, screen, waitFor, within } from '@testing-library/react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import type { ReactElement } from 'react'
import Review from './Review'
// The installation's one project, after the mocks.
import './one-project'

function render(ui: ReactElement) {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } })
  return rtlRender(<QueryClientProvider client={client}>{ui}</QueryClientProvider>)
}
import { apiFetch } from './session'
import { PRODUCT } from './product'

vi.mock('./session', () => ({ apiFetch: vi.fn() }))
const mocked = vi.mocked(apiFetch)

const side = (statement: string) => ({
  subject: 's',
  predicate: 'p',
  object_value: null,
  statement,
  kind: 'decision',
  modality: 'asserted',
  evidence: [],
})

const conflictA = {
  id: 'q-mysql',
  title: 'Orders move to MySQL',
  proposal_version: 1,
  relationship: 'contradiction',
  conflict: true,
  actions: ['approve', 'reject', 'both', 'edit', 'leave_open'],
  neighbor_proposal_id: null,
  candidate: {
    ...side('Orders move to MySQL from next sprint.'),
    evidence: [
      {
        revision_id: 'r-plan-0001',
        locator: 'confluence SCB\u001f123 (chars 1-30)',
        quote: 'Orders move to MySQL next sprint',
        source_provider: 'confluence',
        source_title: 'Data platform plan',
        source_url: 'https://example.atlassian.net/wiki/pages/viewpage.action?pageId=123',
      },
    ],
  },
  neighbor: { ...side('Orders are stored in PostgreSQL.'), claim_id: 'c-old' },
  missing_information: ['Question for you: which database holds orders now?'],
  auto_published_at: null,
}
const conflictB = {
  ...conflictA,
  id: 'q-region',
  title: 'Hosting moves to eu-west-2',
  proposal_version: 3,
  candidate: side('Hosting moves to eu-west-2.'),
  neighbor: { ...side('Hosting is in eu-west-1.'), claim_id: 'c-region' },
  missing_information: [],
}
const added = (id: string, title: string, version = 2) => ({
  id,
  title,
  proposal_version: version,
  relationship: 'new',
  conflict: false,
  actions: ['mark_read', 'reject'],
  neighbor_proposal_id: null,
  candidate: side(`${title}.`),
  neighbor: side(''),
  missing_information: [],
  auto_published_at: '2026-09-22T07:00:00Z',
})

let inbox: Record<string, unknown>

function respond(body: unknown, status = 200) {
  return Promise.resolve(new Response(JSON.stringify(body), { status }))
}

function submitted(): { items: Array<Record<string, unknown>> } | null {
  const call = mocked.mock.calls.find(
    ([u, i]) => String(u).endsWith('/review/submissions') && i?.method === 'POST',
  )
  return call ? JSON.parse(String(call[1]?.body)) : null
}

/** What the server says the person may do (absent: the local owner). */
let projectAccess: Record<string, unknown> | undefined

describe('Review', () => {
  beforeEach(() => {
    projectAccess = undefined
    vi.resetAllMocks()
    sessionStorage.clear()
    localStorage.clear()
    sessionStorage.setItem('korestra.review.project', 'p-1')
    inbox = {
      conflicts: [conflictA, conflictB],
      added: [added('a-stripe', 'Card payments go through Stripe'), added('a-friday', 'Deploys happen on Fridays')],
      waiting: [],
      auto_publish: true,
      submission: null,
      memory: { version: 4, created_at: '2026-09-22T06:00:00Z', claim_count: 12, model: 'glm' },
    }
    mocked.mockImplementation((url: string, init?: RequestInit) => {
      if (url.split('?')[0] === '/api/v1/project')
        return respond({ id: 'p-1', name: 'Invoicing', slug: 'inv', lifecycle: 'active', access: projectAccess })
      if (url.endsWith('/review/inbox')) return respond(inbox)
      if (url.endsWith('/review/submissions') && init?.method === 'POST') {
        // Submitted items leave the inbox at once.
        inbox = { ...inbox, conflicts: [], added: [], submission: { id: 's-1', status: 'queued', items: 4 } }
        return respond({ submission_id: 's-1', items: 4, status: 'queued' }, 202)
      }
      if (url.endsWith('/review/submissions/s-1'))
        return respond({ id: 's-1', status: 'applied', memory_status: 'rewritten: version 5' })
      if (url.endsWith('/memory'))
        return respond({
          version: 4,
          content: '# Overview\n- Orders are stored in PostgreSQL. [C:c0ffee12]\n',
          statements: { c0ffee12: 'Orders are stored in PostgreSQL.' },
        })
      if (url.endsWith('/distill'))
        return respond({
          running: false,
          model_configured: true,
          auto_distill: true,
          revisions: 3,
          distilled: 3,
          skipped: 0,
          failed: 0,
          remaining: 0,
          open_proposals: 2,
          approved_claims: 1,
          unread_notifications: 1,
          model: 'glm-5.3-flash',
          provider: 'openai',
          effort: 'high',
          context_tokens: 1000000,
          context_source: 'model list',
          last_run: null,
        })
      if (url.endsWith('/notifications/read') && init?.method === 'POST') return respond({ marked: 1 })
      if (url.endsWith('/notifications'))
        return respond({
          unread: 1,
          items: [
            {
              id: 'n-1',
              title: `${PRODUCT} · Invoicing: 4 items to review`,
              body: `2 conflicts — say which statement is correct · 2 added automatically — mark read or reject. Open the Inbox in ${PRODUCT}.`,
              counts: { conflicts: 2, changes: 0, new: 0, total_open: 2, added: 2 },
              channels: { desktop: 'delivered' },
              created_at: '2026-09-22T08:00:00Z',
              read_at: null,
            },
          ],
        })
      return respond({})
    })
  })

  it('shows each item once, in its section, with only that section’s actions', async () => {
    render(<Review />)
    const conflicts = await screen.findByRole('region', { name: /Conflicts/ })
    expect(within(conflicts).getAllByRole('article')).toHaveLength(2)
    expect(within(conflicts).getAllByText(/Which is correct\?/)).toHaveLength(2)
    expect(within(conflicts).getByRole('button', { name: /^Approve selected/ })).toBeTruthy()
    expect(within(conflicts).getByRole('button', { name: /^Reject selected/ })).toBeTruthy()
    expect(within(conflicts).queryByRole('button', { name: /Mark read/ })).toBeNull()
    // Each item can be decided on its own, without ticking it first.
    const mysql = within(conflicts).getByRole('article', { name: /Orders move to MySQL/ })
    expect(within(mysql).getByRole('button', { name: 'Approve' })).toBeTruthy()
    expect(within(mysql).getByRole('button', { name: 'Reject' })).toBeTruthy()
    const auto = screen.getByRole('region', { name: /Added automatically/ })
    expect(within(auto).getAllByRole('article')).toHaveLength(2)
    expect(within(auto).getByRole('button', { name: /^Mark read \(/ })).toBeTruthy()
    expect(within(auto).queryByRole('button', { name: /^Approve/ })).toBeNull()
    // Nothing selected: the bulk buttons are disabled.
    expect((within(auto).getByRole('button', { name: /^Mark read \(0\)/ }) as HTMLButtonElement).disabled).toBe(true)
  })

  it('decides one item with its own button', async () => {
    render(<Review />)
    const conflicts = await screen.findByRole('region', { name: /Conflicts/ })
    const mysql = within(conflicts).getByRole('article', { name: /Orders move to MySQL/ })
    fireEvent.click(within(mysql).getByRole('button', { name: 'Reject' }))
    expect(mysql.textContent).toContain('Will reject')
    const bar = screen.getByRole('region', { name: /Staged changes/ })
    expect(bar.textContent).toContain('1 change staged')
  })

  it('stages choices without saving, then submits them together', async () => {
    render(<Review />)
    const conflicts = await screen.findByRole('region', { name: /Conflicts/ })
    fireEvent.click(within(conflicts).getByRole('checkbox', { name: /Select all conflicts/ }))
    fireEvent.click(within(conflicts).getByRole('button', { name: /^Approve selected/ }))
    const auto = screen.getByRole('region', { name: /Added automatically/ })
    fireEvent.click(within(auto).getByRole('checkbox', { name: /Select Card payments go through Stripe/ }))
    fireEvent.click(within(auto).getByRole('button', { name: /^Mark read \(/ }))
    fireEvent.click(within(auto).getByRole('checkbox', { name: /Select Deploys happen on Fridays/ }))
    fireEvent.click(within(auto).getByRole('button', { name: /^Reject selected/ }))

    expect(submitted(), 'nothing is sent before Submit').toBeNull()
    const bar = screen.getByRole('region', { name: /Staged changes/ })
    expect(bar.textContent).toContain('4 changes staged')

    fireEvent.click(within(bar).getByRole('button', { name: /^Submit/ }))
    await waitFor(() => expect(submitted()).not.toBeNull())
    const items = submitted()!.items
    expect(items).toEqual(
      expect.arrayContaining([
        { proposal_id: 'q-mysql', proposal_version: 1, action: 'approve' },
        { proposal_id: 'q-region', proposal_version: 3, action: 'approve' },
        { proposal_id: 'a-stripe', proposal_version: 2, action: 'mark_read' },
        { proposal_id: 'a-friday', proposal_version: 2, action: 'reject' },
      ]),
    )
    expect(items).toHaveLength(4)
    await waitFor(() => expect(screen.queryAllByRole('article')).toHaveLength(0))
    // The submit's own progress, followed until it is done.
    expect((await screen.findByTestId('submission-progress')).textContent).toMatch(/Applying 4 decisions/)
  })

  it('answers a conflict with something else: both are correct, or the owner’s own statement', async () => {
    render(<Review />)
    const conflicts = await screen.findByRole('region', { name: /Conflicts/ })
    const mysql = within(conflicts).getByRole('article', { name: /Orders move to MySQL/ })
    fireEvent.click(within(mysql).getByRole('button', { name: /Something else/ }))
    fireEvent.click(within(mysql).getByRole('radio', { name: /Neither as written/ }))
    const stageMine = within(mysql).getByRole('button', { name: /^Stage/ }) as HTMLButtonElement
    expect(stageMine.disabled, 'a statement is required').toBe(true)
    fireEvent.change(within(mysql).getByRole('textbox', { name: /correct statement/i }), {
      target: { value: 'Live orders stay in PostgreSQL; only archives move to MySQL.' },
    })
    fireEvent.click(stageMine)
    expect(mysql.textContent).toContain('only archives move to MySQL')

    const region = within(conflicts).getByRole('article', { name: /Hosting moves to eu-west-2/ })
    fireEvent.click(within(region).getByRole('button', { name: /Something else/ }))
    fireEvent.click(within(region).getByRole('radio', { name: /Both are correct/ }))
    fireEvent.click(within(region).getByRole('button', { name: /^Stage/ }))
    expect(region.textContent).toContain('Will keep both')

    const bar = screen.getByRole('region', { name: /Staged changes/ })
    expect(bar.textContent).toContain('2 changes staged')
    fireEvent.click(within(bar).getByRole('button', { name: /^Submit/ }))
    await waitFor(() => expect(submitted()).not.toBeNull())
    expect(submitted()!.items).toEqual(
      expect.arrayContaining([
        {
          proposal_id: 'q-mysql',
          proposal_version: 1,
          action: 'edit',
          statement: 'Live orders stay in PostgreSQL; only archives move to MySQL.',
        },
        { proposal_id: 'q-region', proposal_version: 3, action: 'both' },
      ]),
    )
  })

  it('lets a conflict stay open without an answer', async () => {
    inbox = {
      ...inbox,
      conflicts: [conflictA, { ...conflictB, left_open_at: '2026-09-24T09:00:00Z' }],
    }
    render(<Review />)
    const conflicts = await screen.findByRole('region', { name: /Conflicts/ })
    expect(within(conflicts).getByText(/leave it open \(no reminders\)/)).toBeTruthy()
    const region = within(conflicts).getByRole('article', { name: /Hosting moves to eu-west-2/ })
    expect(region.textContent).toContain('Left open')
    fireEvent.click(within(conflicts).getByRole('checkbox', { name: /Select Orders move to MySQL/ }))
    fireEvent.click(within(conflicts).getByRole('button', { name: /^Leave open selected/ }))
    const bar = screen.getByRole('region', { name: /Staged changes/ })
    fireEvent.click(within(bar).getByRole('button', { name: /^Submit/ }))
    await waitFor(() => expect(submitted()).not.toBeNull())
    expect(submitted()!.items).toEqual([{ proposal_id: 'q-mysql', proposal_version: 1, action: 'leave_open' }])
  })

  it('shows once a conflict the agent settled, to mark read or reopen', async () => {
    inbox = {
      ...inbox,
      conflicts: [],
      added: [],
      settled: [
        {
          ...conflictA,
          id: 's-mysql',
          proposal_version: 2,
          conflict: false,
          actions: ['mark_read', 'reopen'],
          settled_by: {
            answer: 'new',
            source: 'slack #platform',
            evidence: [{ revision_id: 'r-9', locator: 'slack #platform', quote: 'Final: orders move to MySQL' }],
            why: 'a later decision',
            at: '2026-09-24T10:00:00Z',
          },
        },
      ],
    }
    render(<Review />)
    const settled = await screen.findByRole('region', { name: /Settled by the agent/ })
    const item = within(settled).getByRole('article')
    expect(item.textContent).toContain('The new statement is correct')
    expect(item.textContent).toContain('slack #platform')
    expect(item.textContent).toContain('Final: orders move to MySQL')
    expect(within(settled).getByRole('button', { name: /^Mark read \(/ })).toBeTruthy()
    fireEvent.click(within(settled).getByRole('checkbox', { name: /Select all settled/ }))
    fireEvent.click(within(settled).getByRole('button', { name: /^Reopen selected/ }))
    const bar = screen.getByRole('region', { name: /Staged changes/ })
    fireEvent.click(within(bar).getByRole('button', { name: /^Submit/ }))
    await waitFor(() => expect(submitted()).not.toBeNull())
    expect(submitted()!.items).toEqual([{ proposal_id: 's-mysql', proposal_version: 2, action: 'reopen' }])
  })

  // A judged settlement read "settled by judged by the agent from …".
  it('says a judged settlement in plain words', async () => {
    inbox = {
      ...inbox,
      conflicts: [],
      added: [],
      settled: [
        {
          ...conflictA,
          id: 's-judged',
          proposal_version: 2,
          conflict: false,
          actions: ['mark_read', 'reopen'],
          settled_by: {
            answer: 'both',
            source: 'judged by the agent from confluence Overview',
            evidence: [],
            why: 'they are separate requirements',
            at: '2026-09-24T10:00:00Z',
          },
        },
      ],
    }
    render(<Review />)
    const settled = await screen.findByRole('region', { name: /Settled by the agent/ })
    const item = within(settled).getByRole('article')
    expect(item.textContent).not.toContain('settled by judged')
    expect(item.textContent).toContain('judged by the agent from confluence Overview')
  })

  it('checks conflicts again on request', async () => {
    const base = mocked.getMockImplementation()!
    let started = 0
    mocked.mockImplementation((url: string, init?: RequestInit) => {
      if (url.endsWith('/conflicts/verify') && init?.method === 'POST') {
        started += 1
        return respond({ started: true, running: true, model: 'glm' }, 202)
      }
      return base(url, init)
    })
    render(<Review />)
    const conflicts = await screen.findByRole('region', { name: /Conflicts/ })
    fireEvent.click(within(conflicts).getByRole('button', { name: /Check conflicts again/ }))
    await waitFor(() => expect(started).toBe(1))
    expect((await screen.findAllByText(/looking for the answer to each open conflict/)).length).toBeGreaterThan(0)
  })

  it('discards staged choices', async () => {
    render(<Review />)
    const conflicts = await screen.findByRole('region', { name: /Conflicts/ })
    fireEvent.click(within(conflicts).getByRole('checkbox', { name: /Select Orders move to MySQL/ }))
    fireEvent.click(within(conflicts).getByRole('button', { name: /^Reject selected/ }))
    const bar = screen.getByRole('region', { name: /Staged changes/ })
    expect(bar.textContent).toContain('1 change staged')
    fireEvent.click(within(bar).getByRole('button', { name: /Discard/ }))
    expect(screen.queryByRole('region', { name: /Staged changes/ })).toBeNull()
    expect(submitted()).toBeNull()
  })

  it('shows the project memory document as a page, with its headings and citations', async () => {
    render(<Review view="memory" />)
    const line = await screen.findByTestId('memory-status')
    expect(line.textContent).toMatch(/version 4/i)
    expect(screen.getByRole('heading', { name: 'Memory' })).toBeTruthy()
    const doc = await screen.findByRole('region', { name: 'Project memory document' })
    expect(within(doc).getByRole('heading', { name: 'Overview' })).toBeTruthy()
    expect(within(doc).getByText(/Orders are stored in PostgreSQL\./)).toBeTruthy()
    // A citation is a number with its statement, not a hash.
    const cite = within(doc).getByTestId('memory-cite')
    expect(cite.textContent).toBe('1')
    expect(cite.getAttribute('title')).toContain('Orders are stored in PostgreSQL.')
    expect(doc.textContent).not.toContain('c0ffee12')
    expect(doc.textContent).not.toContain('# Overview')
  })

  it('compares two memory versions line by line, with what each line cites', async () => {
    const base = mocked.getMockImplementation()!
    mocked.mockImplementation((url: string, init?: RequestInit) => {
      if (url.endsWith('/memory/versions'))
        return respond({
          versions: [
            { version: 4, created_at: '2026-09-22T06:00:00Z', claim_count: 12, model: 'glm', after_submit: true },
            { version: 3, created_at: '2026-09-21T06:00:00Z', claim_count: 11, model: 'glm', after_submit: false },
          ],
        })
      if (url.includes('/memory/diff?from=3&to=4'))
        return respond({
          from: { version: 3, created_at: '2026-09-21T06:00:00Z', claim_count: 11 },
          to: { version: 4, created_at: '2026-09-22T06:00:00Z', claim_count: 12 },
          unchanged: false,
          added: 1,
          removed: 1,
          lines: [
            { op: 'same', text: '# Overview', cites: [] },
            { op: 'removed', text: '- Orders are stored in MySQL. [C:0ddba11a]', cites: ['0ddba11a'] },
            { op: 'added', text: '- Orders are stored in PostgreSQL. [C:c0ffee12]', cites: ['c0ffee12'] },
          ],
          statements: { c0ffee12: 'Orders are stored in PostgreSQL.', '0ddba11a': 'Orders are stored in MySQL.' },
          no_longer_in_memory: ['0ddba11a'],
        })
      if (url.includes('/memory/diff?from=4&to=4'))
        return respond({
          from: { version: 4, created_at: '2026-09-22T06:00:00Z', claim_count: 12 },
          to: { version: 4, created_at: '2026-09-22T06:00:00Z', claim_count: 12 },
          unchanged: true,
          added: 0,
          removed: 0,
          lines: [{ op: 'same', text: '# Overview', cites: [] }],
          statements: {},
          no_longer_in_memory: [],
        })
      return base(url, init)
    })
    render(<Review view="memory" />)
    await screen.findByTestId('memory-status')
    fireEvent.click(await screen.findByRole('button', { name: 'What changed' }))
    const diff = await screen.findByRole('region', { name: 'Memory changes' })
    await waitFor(() => expect(within(diff).getByTestId('diff-added').textContent).toContain('PostgreSQL'))
    expect(within(diff).getByTestId('diff-removed').textContent).toContain('MySQL')
    expect(within(diff).getByTestId('diff-removed').textContent).toContain('no longer in memory')
    // The statement a line cites is named, not its hash.
    expect(within(diff).getByTestId('diff-added').textContent).toContain('Orders are stored in PostgreSQL.')
    expect(diff.textContent).not.toContain('c0ffee12')
    expect(within(diff).getByText(/1 line added · 1 removed/)).toBeTruthy()

    fireEvent.change(within(diff).getByLabelText('From version'), { target: { value: '4' } })
    await waitFor(() => expect(within(diff).getByText('No change between these versions.')).toBeTruthy())
  })

  it('lists a statement published as compatible beside the one it holds with, to keep or reject', async () => {
    inbox = {
      ...inbox,
      conflicts: [],
      added: [],
      compatible: [
        {
          ...added('k-branch', 'The test branch pipeline runs only the smoke tests'),
          relationship: 'scoped_compatible',
          actions: ['keep', 'reject'],
          candidate: {
            ...side('The test branch pipeline runs only the smoke tests.'),
            evidence: [{ revision_id: 'r-2', locator: 'slack eng', quote: 'test branch runs only smoke tests', source_provider: 'slack' }],
          },
          neighbor: {
            ...side('The default branch pipeline runs the full suite.'),
            evidence: [{ revision_id: 'r-1', locator: 'slack eng', quote: 'default branch runs the full suite', source_provider: 'slack' }],
          },
        },
      ],
    }
    render(<Review />)
    const section = await screen.findByRole('region', { name: 'Published as compatible' })
    expect(within(section).getByText('The test branch pipeline runs only the smoke tests.')).toBeTruthy()
    expect(within(section).getByText('The default branch pipeline runs the full suite.')).toBeTruthy()
    expect(within(section).getByText(/test branch runs only smoke tests/)).toBeTruthy()
    expect(within(section).getByText(/default branch runs the full suite/)).toBeTruthy()
    fireEvent.click(within(section).getByRole('button', { name: 'Keep both' }))
    fireEvent.click(screen.getByRole('button', { name: 'Submit' }))
    await waitFor(() => expect(submitted()).not.toBeNull())
    expect(submitted()!.items).toEqual([{ proposal_id: 'k-branch', proposal_version: 2, action: 'keep' }])
  })

  it(`holds a statement resting on ${PRODUCT}’s own words for approval, its quote marked`, async () => {
    inbox = {
      ...inbox,
      conflicts: [],
      added: [],
      waiting: [],
      from_korestra: [
        {
          ...added('p-kiln', 'The kiln restarts every Sunday at 2 am', 1),
          auto_published_at: null,
          actions: ['approve', 'reject'],
          candidate: {
            ...side('The kiln restarts every Sunday at 2 am.'),
            evidence: [
              {
                revision_id: 'r-9',
                locator: 'slack ops',
                quote: 'restarts every Sunday at two in the morning',
                source_provider: 'slack',
                own_words: `a chat reply ${PRODUCT} wrote on 2026-10-20`,
              },
            ],
          },
        },
      ],
    }
    render(<Review />)
    const section = await screen.findByRole('region', { name: `From ${PRODUCT}’s own words` })
    expect(within(section).getByText('The kiln restarts every Sunday at 2 am.')).toBeTruthy()
    expect(within(section).getByTestId('korestra-words').textContent).toContain(`a chat reply ${PRODUCT} wrote on 2026-10-20`)
    expect(within(section).queryByRole('button', { name: 'Mark read' })).toBeNull()
    fireEvent.click(within(section).getByRole('button', { name: 'Approve' }))
    fireEvent.click(screen.getByRole('button', { name: 'Submit' }))
    await waitFor(() => expect(submitted()).not.toBeNull())
    expect(submitted()!.items).toEqual([{ proposal_id: 'p-kiln', proposal_version: 1, action: 'approve' }])
  })

  it('lists project items the agent set aside, to put back or keep set aside', async () => {
    const base = mocked.getMockImplementation()!
    let items = [
      {
        source_id: 'src-1',
        item_ref: 'slack:C1:1.2',
        title: 'Landing page copy',
        url: null,
        container: 'C1',
        provider: 'slack',
        source: 'eng',
        reason: 'set aside: archived campaign copy',
        decided_by: 'model',
        decided_at: '2026-10-13T08:00:00Z',
      },
    ]
    mocked.mockImplementation((url: string, init?: RequestInit) => {
      if (url.endsWith('/set-aside/decide') && init?.method === 'POST') {
        items = []
        return respond({ verdict: 'relevant', decided_by: 'owner' })
      }
      if (url.endsWith('/set-aside')) return respond({ items })
      return base(url, init)
    })
    render(<Review />)
    await screen.findByTestId('memory-status')
    fireEvent.click(screen.getByRole('tab', { name: /Set aside/ }))
    const list = await screen.findByRole('region', { name: 'Set aside' })
    await waitFor(() => expect(within(list).getByText('Landing page copy')).toBeTruthy())
    expect(within(list).getByText(/^archived campaign copy/)).toBeTruthy()
    expect(within(list).getByRole('button', { name: 'Keep set aside' })).toBeTruthy()
    expect(list.textContent).toContain('personal talk, is not recorded at all')
    fireEvent.click(within(list).getByRole('button', { name: 'Put back' }))
    await waitFor(() => expect(within(list).queryByText('Landing page copy')).toBeNull())
    const call = mocked.mock.calls.find(([u]) => String(u).endsWith('/set-aside/decide'))!
    expect(JSON.parse(String(call[1]?.body))).toEqual({ source_id: 'src-1', item_ref: 'slack:C1:1.2', action: 'put_back' })
  })

  it('lists whole places the agent set aside, to put back', async () => {
    const base = mocked.getMockImplementation()!
    let places = [
      {
        id: 'p-1',
        provider: 'slack',
        kind: 'slack_channel',
        container: 'C9',
        url: 'https://acme.slack.com/archives/C9',
        label: '#old-launch',
        reason: 'archived release channel, replaced by #launch',
        decided_by: 'model',
        decided_at: '2026-10-26T08:00:00Z',
      },
    ]
    mocked.mockImplementation((url: string, init?: RequestInit) => {
      if (url.endsWith('/set-aside/decide') && init?.method === 'POST') {
        places = []
        return respond({ verdict: 'put_back', decided_by: 'owner' })
      }
      if (url.endsWith('/set-aside')) return respond({ items: [], places })
      return base(url, init)
    })
    render(<Review />)
    await screen.findByTestId('memory-status')
    fireEvent.click(screen.getByRole('tab', { name: /Set aside/ }))
    const list = await screen.findByRole('list', { name: 'Set-aside places' })
    expect(within(list).getByText('#old-launch')).toBeTruthy()
    expect(within(list).getByText(/archived release channel/)).toBeTruthy()
    fireEvent.click(within(list).getByRole('button', { name: 'Put back' }))
    await waitFor(() => expect(screen.queryByText('#old-launch')).toBeNull())
    const call = mocked.mock.calls.find(([u]) => String(u).endsWith('/set-aside/decide'))!
    expect(JSON.parse(String(call[1]?.body))).toEqual({ place_id: 'p-1', action: 'put_back' })
  })

  it('shows when a statement happens in the source\'s words, and a worked-out date as worked out', async () => {
    inbox = {
      ...inbox,
      conflicts: [],
      added: [
        {
          ...added('a-kiln', 'The kiln upgrade ships by the end of the month'),
          candidate: {
            ...side('The kiln upgrade ships by the end of the month.'),
            time_words: 'by the end of the month',
            resolved_date: '2026-09-30',
            date_basis: 'inferred',
          },
        },
      ],
    }
    render(<Review />)
    const when = await screen.findByTestId('when')
    expect(when.textContent).toContain('“by the end of the month”')
    expect(when.textContent).toContain('2026')
    expect(when.textContent).toContain('worked out from when it was said, not stated')
  })

  it('a reader sees the project memory, and no inbox or action they may not take', async () => {
    projectAccess = {
      role: 'reader',
      read: true,
      review: false,
      propose: false,
      manage: false,
      sources: false,
      members: false,
      org_admin: false,
    }
    render(<Review view="memory" />)
    expect(await screen.findByText(/Orders are stored in PostgreSQL/)).toBeTruthy()
    expect(screen.queryByRole('tab', { name: /Inbox/ })).toBeNull()
    expect(screen.queryByRole('tab', { name: /Set aside/ })).toBeNull()
    for (const action of ['Rewrite now', 'Rebuild…', 'Run the agent now'])
      expect(screen.queryByRole('button', { name: action })).toBeNull()
    expect(mocked.mock.calls.some(([url]) => String(url).includes('/notifications'))).toBe(false)
  })

  it('an empty inbox says what to do next', async () => {
    inbox = { ...inbox, conflicts: [], added: [], waiting: [], settled: [], compatible: [] }
    render(<Review />)
    const empty = await screen.findByTestId('review-empty')
    expect(empty.textContent).toContain('Nothing needs you right now')
    expect(empty.textContent).toContain('Run agent now on Agents')
  })

  it('says how much needs you, and names and links where each quote comes from', async () => {
    render(<Review />)
    expect((await screen.findByRole('tab', { name: /Inbox/ })).textContent).toContain('4')
    const item = await screen.findByRole('article', { name: /Orders move to MySQL/ })
    const link = within(item).getByRole('link', { name: /Data platform plan/ })
    expect(link.getAttribute('href')).toBe(
      'https://example.atlassian.net/wiki/pages/viewpage.action?pageId=123',
    )
    expect(within(item).getByText('Confluence')).toBeTruthy()
    expect(within(item).getByText(/Orders move to MySQL next sprint/)).toBeTruthy()
    // Actions are real buttons in the app's style, not bare browser buttons.
    const conflicts = screen.getByRole('region', { name: /Conflicts/ })
    expect(within(conflicts).getByRole('button', { name: /^Approve selected/ }).className).toContain('btn')
  })

  it('keeps the agent card to what a person acts on: no model ids or context sizes', async () => {
    render(<Review />)
    const card = await screen.findByTestId('distill-panel')
    await waitFor(() => expect(card.textContent).toContain('Run the agent now'))
    expect(card.textContent).not.toContain('glm-5.3-flash')
    expect(card.textContent).not.toMatch(/context|tokens/)
  })

  it(`shows what ${PRODUCT} notified, and marks it read`, async () => {
    render(<Review />)
    const note = await screen.findByTestId('review-notification')
    expect(note.textContent).toContain('2 conflicts')
    fireEvent.click(within(note).getByRole('button', { name: /Mark as read/ }))
    await waitFor(() =>
      expect(
        mocked.mock.calls.some(
          ([u, i]) => String(u).endsWith('/notifications/read') && i?.method === 'POST',
        ),
      ).toBe(true),
    )
  })

  it('warns when the extraction model is not offered, and writes the memory document on request', async () => {
    const base = mocked.getMockImplementation()!
    let posted = false
    mocked.mockImplementation((url: string, init?: RequestInit) => {
      if (url.endsWith('/distill') && !init?.method)
        return respond({
          running: false,
          model_configured: true,
          revisions: 1,
          distilled: 1,
          skipped: 0,
          failed: 0,
          remaining: 0,
          open_proposals: 0,
          approved_claims: 1,
          model: 'qwen-3.7-flash',
          provider: 'openai',
          model_warning: "'qwen-3.7-flash' is not offered by the endpoint — did you mean 'qwen3.7-flash'?",
          last_run: null,
        })
      if (url.endsWith('/memory') && init?.method === 'POST') {
        posted = true
        return respond({ submission_id: 's-9', items: 0, status: 'queued' }, 202)
      }
      return base(url, init)
    })
    inbox = { ...inbox, conflicts: [], added: [], memory: null }
    render(<Review />)
    const warn = await screen.findByTestId('model-warning')
    expect(warn.textContent).toContain('did you mean')
    await screen.findByTestId('memory-status')
    fireEvent.click(screen.getByRole('button', { name: /Write it now/ }))
    await waitFor(() => expect(posted).toBe(true))
  })

  // A button withdraws memory and writes it again from the start.
  it('rebuilds memory only after the person confirms, and shows how it goes', async () => {
    const base = mocked.getMockImplementation()!
    let posted = 0
    let status: Record<string, unknown> = { running: false, last: null }
    mocked.mockImplementation((url: string, init?: RequestInit) => {
      if (url.endsWith('/memory/rebuild') && init?.method === 'POST') {
        posted += 1
        status = {
          running: true,
          last: { status: 'reading', statements_withdrawn: 12, read_items: 5, published: 3, conflicts: 1, detail: '' },
        }
        return respond(
          { started: true, rebuild: { statements_withdrawn: 12, proposals_closed: 2, revisions_reset: 40 } },
          202,
        )
      }
      if (url.endsWith('/memory/rebuild')) return respond(status)
      return base(url, init)
    })
    render(<Review />)
    await screen.findByTestId('memory-status')
    const button = screen.getByRole('button', { name: /^Rebuild/ })
    fireEvent.click(button)
    // Korestra's own dialog says what happens; Cancel changes nothing.
    let dialog = await screen.findByTestId('confirm-dialog')
    expect(dialog.textContent).toContain('withdrawn')
    expect(dialog.textContent).toContain('rejections stay')
    fireEvent.click(within(dialog).getByRole('button', { name: 'Cancel' }))
    expect(posted).toBe(0)
    fireEvent.click(button)
    dialog = await screen.findByTestId('confirm-dialog')
    fireEvent.click(within(dialog).getByRole('button', { name: 'Rebuild memory' }))
    await waitFor(() => expect(posted).toBe(1))
    expect(await screen.findByText(/Withdrew 12 statements/)).toBeTruthy()
    const progress = await screen.findByTestId('rebuild-status')
    expect(progress.textContent).toContain('Rebuilding memory')
    expect(progress.textContent).toContain('3 published')
  })

  it('says where who-did-what lives', async () => {
    render(<Review />)
    const card = await screen.findByTestId('memory-status')
    expect(card.closest('.card')?.textContent).toMatch(/who said or did what, and when/i)
  })

  // Waiting must not look like working: a Submit queued behind
  // the agent's own memory write said "Applying…" for minutes.
  it('says when a submit waits for the agent’s memory write, and drops the banner when done', async () => {
    inbox = {
      ...inbox,
      submission: { id: 's-1', status: 'applying', items: 1, memory_status: 'waiting: another memory write (the agent’s) is going on' },
    }
    render(<Review />)
    const status = await screen.findByTestId('submission-status')
    expect(status.textContent).toMatch(/Waiting for the agent’s memory write/)
    expect(status.textContent).not.toMatch(/Applying/)
  })

  it('fetches claim history using the full claim UUID from claim_ids', async () => {
    const base = mocked.getMockImplementation()!
    const fullId = 'af3bcea0-1111-2222-3333-444455556666'
    const historyUrls: string[] = []
    mocked.mockImplementation((url: string, init?: RequestInit) => {
      if (url.endsWith('/memory')) {
        return respond({
          content: '## Overview\n- Uses MongoDB [C:af3bcea0]\n',
          statements: { af3bcea0: 'Uses MongoDB' },
          claim_ids: { af3bcea0: fullId },
          version: 1,
        })
      }
      if (url.includes('/claims/') && url.endsWith('/history')) {
        historyUrls.push(url)
        return respond([])
      }
      return base(url, init)
    })
    render(<Review view="memory" />)
    await screen.findByTestId('memory-status')
    const cite = await screen.findByTestId('memory-cite')
    fireEvent.click(cite)
    await waitFor(() => expect(historyUrls).toEqual([`/api/v1/projects/p-1/claims/${fullId}/history`]))
  })
})
