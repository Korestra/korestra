// SPDX-License-Identifier: Apache-2.0
import { describe, expect, it, vi, beforeEach } from 'vitest'
import { render, screen, waitFor, fireEvent } from '@testing-library/react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import Usage from './Usage'
// The installation's one project, after the mocks.
import './one-project'

// The cost of each agent run and each chat — input, cache read, cache write
// and output, each priced.

function wrap(ui: React.ReactNode) {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } })
  return render(<QueryClientProvider client={client}>{ui}</QueryClientProvider>)
}

// The viewer's zone goes with every request: days are counted in it.
const tz = encodeURIComponent(Intl.DateTimeFormat().resolvedOptions().timeZone)

const counted = (calls: number, cost: number | null) => ({
  model_calls: calls,
  input_tokens: 1_000_000 * calls,
  cache_read_tokens: 400_000 * calls,
  cache_write_tokens: 100_000 * calls,
  output_tokens: 50_000 * calls,
  cost_usd: cost,
})

const totals = (count: number, calls: number, cost: number, unpriced = 0) => ({
  count,
  ...counted(calls, cost),
  unpriced,
})

const body = {
  days: 30,
  agent_runs: [
    {
      id: 'r1',
      project: 'Payments',
      trigger: 'schedule',
      status: 'done',
      model: 'deepseek/deepseek-v4.1-flash',
      started_at: '2026-09-25T09:00:00Z',
      price_source: 'provider',
      ...counted(3, 1.2),
    },
    {
      id: 'r2',
      project: 'Payments',
      trigger: 'manual',
      status: 'done',
      model: 'local-model',
      started_at: '2026-09-24T09:00:00Z',
      price_source: 'unknown',
      ...counted(1, null),
    },
  ],
  chats: [
    {
      id: 's1',
      project: 'Payments',
      title: 'How are refunds reconciled?',
      replies: 2,
      models: ['deepseek/deepseek-v4.1-flash'],
      unpriced_replies: 0,
      last_at: '2026-09-25T10:00:00Z',
      ...counted(4, 0.0042),
    },
  ],
  memory_rewrites: [
    {
      id: 'm1',
      project: 'Payments',
      model: 'deepseek/deepseek-v4.1-flash',
      decisions: 3,
      created_at: '2026-09-25T11:00:00Z',
      price_source: 'settings',
      ...counted(1, 0.3),
    },
  ],
  by_kind: {
    agent_runs: totals(2, 4, 1.2, 1),
    chats: totals(1, 4, 0.0042),
    memory_rewrites: totals(1, 1, 0.3),
  },
  totals: totals(4, 9, 1.5042, 1),
  note: 'Costs are computed from list prices.',
}

describe('Usage', () => {
  beforeEach(() => {
    vi.restoreAllMocks()
    sessionStorage.setItem('korestra.session', 's-1')
    sessionStorage.setItem('korestra.review.project', 'p1')
  })

  it('totals runs, chats and memory rewrites, each with its tokens and cost', async () => {
    const seen: string[] = []
    vi.stubGlobal(
      'fetch',
      vi.fn(async (url: string) => {
        if (url.split('?')[0] === '/api/v1/project')
          return new Response(JSON.stringify({ id: 'p1', name: 'Payments', slug: 'pay' }))
        seen.push(String(url))
        return new Response(JSON.stringify(body))
      }),
    )
    wrap(<Usage />)
    expect((await screen.findByTestId('usage-total-cost')).textContent).toBe('$1.50')
    const runs = screen.getByTestId('usage-runs').querySelectorAll('tbody tr')
    expect(runs).toHaveLength(2)
    expect(runs[0].textContent).toContain('3.00M')
    expect(runs[0].textContent).toContain('1.20M') // cache read
    expect(runs[0].textContent).toContain('300.0k') // cache write
    expect(runs[0].textContent).toContain('$1.20')
    expect(runs[1].textContent).toContain('—')
    expect(screen.getByTestId('usage-chats').textContent).toContain('How are refunds reconciled?')
    expect(screen.getByTestId('usage-chats').textContent).toContain('$0.0042')
    expect(screen.getByTestId('usage-rewrites').textContent).toContain('$0.30')
    expect(screen.getByTestId('usage-unpriced').textContent).toContain('Settings → Model → Advanced')
    expect(seen).toContain(`/api/v1/usage?days=30&tz=${tz}`)

    // The project is named, not "Selected project".
    fireEvent.click(await screen.findByRole('button', { name: 'Payments' }))
    fireEvent.click(screen.getByRole('button', { name: '7 days' }))
    await waitFor(() => expect(seen).toContain(`/api/v1/usage?days=7&tz=${tz}&project=p1`))
  })

  // Each table of the Usage screen pages on its own.
  it('pages each table on its own', async () => {
    const seen: string[] = []
    vi.stubGlobal(
      'fetch',
      vi.fn(async (url: string) => {
        seen.push(String(url))
        const runsPage = Number(new URL(String(url), 'http://x').searchParams.get('runs_page') ?? 0)
        return new Response(
          JSON.stringify({
            ...body,
            agent_runs: runsPage === 0 ? body.agent_runs : [{ ...body.agent_runs[0], id: 'r26', trigger: 'continue' }],
            pages: {
              agent_runs: { page: runsPage, page_size: 25, total: 26 },
              chats: { page: 0, page_size: 25, total: 1 },
              memory_rewrites: { page: 0, page_size: 25, total: 1 },
            },
          }),
        )
      }),
    )
    wrap(<Usage />)
    const pager = await screen.findByTestId('usage-runs-pager')
    expect(pager.textContent).toContain('1–25 of 26')
    // A table that fits on one page has no pager.
    expect(screen.queryByTestId('usage-chats-pager')).toBeNull()
    fireEvent.click(screen.getByRole('button', { name: 'Next page of agent runs' }))
    await waitFor(() => expect(seen).toContain(`/api/v1/usage?days=30&tz=${tz}&runs_page=1`))
    await waitFor(() => expect(screen.getByTestId('usage-runs-pager').textContent).toContain('26–26 of 26'))
    expect(screen.getByTestId('usage-runs').textContent).toContain('continue')
    expect((screen.getByRole('button', { name: 'Next page of agent runs' }) as HTMLButtonElement).disabled).toBe(true)
  })

  // Usage is shown per person and per day, for a range chosen to the hour or
  // the minute, in the viewer's time zone.
  it('shows each day of the viewer\'s zone and asks for any range to the minute', async () => {
    const seen: string[] = []
    vi.stubGlobal(
      'fetch',
      vi.fn(async (url: string) => {
        seen.push(String(url))
        return new Response(
          JSON.stringify({
            ...body,
            range: { from: '2026-10-21T00:00:00Z', to: null, time_zone: 'Asia/Kolkata' },
            by_day: [
              { day: '2026-10-27', agent_runs: 2, chat_replies: 3, memory_rewrites: 1, ...counted(6, 1.25), unpriced: 0 },
              { day: '2026-10-25', agent_runs: 0, chat_replies: 1, memory_rewrites: 0, ...counted(1, 0.5), unpriced: 0 },
            ],
          }),
        )
      }),
    )
    wrap(<Usage />)
    const days = (await screen.findByTestId('usage-days')).querySelectorAll('tbody tr')
    expect(days).toHaveLength(2)
    expect(days[0].textContent).toContain('27')
    expect(days[0].textContent).toContain('$1.25')
    expect(screen.getByTestId('usage-period').textContent).toContain('Asia/Kolkata')

    fireEvent.click(screen.getByRole('button', { name: 'Custom' }))
    const from = screen.getByLabelText('From') as HTMLInputElement
    const to = screen.getByLabelText('To') as HTMLInputElement
    fireEvent.change(from, { target: { value: '2026-10-27T09:30' } })
    fireEvent.change(to, { target: { value: '2026-10-27T11:45' } })
    const want = new URLSearchParams({
      from: new Date('2026-10-27T09:30').toISOString(),
      to: new Date('2026-10-27T11:45').toISOString(),
      tz: Intl.DateTimeFormat().resolvedOptions().timeZone,
    })
    await waitFor(() => expect(seen).toContain(`/api/v1/usage?${want}`))

    // An end before the start is not asked for.
    const before = seen.length
    fireEvent.change(to, { target: { value: '2026-10-27T08:00' } })
    expect(await screen.findByTestId('usage-range-error')).toBeTruthy()
    await new Promise((r) => setTimeout(r, 50))
    expect(seen.length).toBe(before)
  })

  it('shows RAG embedding store and retrieve usage and costs', async () => {
    vi.stubGlobal(
      'fetch',
      vi.fn(async (url: string) => {
        if (url.split('?')[0] === '/api/v1/project')
          return new Response(JSON.stringify({ id: 'p1', name: 'Payments', slug: 'pay' }))
        return new Response(
          JSON.stringify({
            ...body,
            rag_embeddings: [
              {
                id: 'e1',
                project: 'Payments',
                operation: 'store',
                source: 'conversion',
                model: 'text-embedding-3-small',
                provider: 'openai',
                created_at: '2026-09-25T12:00:00Z',
                price_source: 'litellm',
                model_calls: 4,
                input_tokens: 500_000,
                cost_usd: 0.01,
              },
              {
                id: 'e2',
                project: 'Payments',
                operation: 'retrieve',
                source: 'search_references',
                model: 'text-embedding-3-small',
                provider: 'openai',
                created_at: '2026-09-25T12:05:00Z',
                price_source: 'litellm',
                model_calls: 1,
                input_tokens: 1_000,
                cost_usd: 0.002,
              },
            ],
            by_kind: {
              ...body.by_kind,
              rag_embeddings: {
                count: 2,
                model_calls: 5,
                input_tokens: 501_000,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
                output_tokens: 0,
                cost_usd: 0.012,
                unpriced: 0,
                store_calls: 4,
                store_tokens: 500_000,
                store_cost_usd: 0.01,
                retrieve_calls: 1,
                retrieve_tokens: 1_000,
                retrieve_cost_usd: 0.002,
              },
            },
            totals: totals(6, 14, 1.5162, 1),
          }),
        )
      }),
    )
    wrap(<Usage />)
    const tile = await screen.findByTestId('usage-rag-cost')
    expect(tile.textContent).toContain('$0.0120')
    expect(tile.textContent).toContain('store $0.0100')
    expect(tile.textContent).toContain('retrieve $0.0020')
    const table = screen.getByTestId('usage-embeddings')
    expect(table.textContent).toContain('Store · conversion')
    expect(table.textContent).toContain('Retrieve · search sources')
    expect(table.textContent).toContain('500.0k')
    expect(table.textContent).toContain('1.0k')
    expect(table.textContent).toContain('Text Embedding 3 Small')
  })
})
