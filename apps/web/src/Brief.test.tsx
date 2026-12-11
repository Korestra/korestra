// SPDX-License-Identifier: Apache-2.0
import { describe, expect, it, vi, beforeEach } from 'vitest'
import { fireEvent, render, screen, waitFor } from '@testing-library/react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import Brief from './Brief'
// The installation's one project, after the mocks.
import './one-project'

const BRIEF = {
  project_id: 'p1',
  generated_at: '2026-10-14T07:00:00Z',
  since: '2026-10-13T07:00:00Z',
  since_kind: '24h',
  sources: [
    { source_id: 's1', provider: 'slack', name: 'slack: #eng', new_items: 3, last_item_at: '2026-10-14T06:00:00Z' },
  ],
  added: [{ claim_id: 'c1', statement: 'Releases ship on Thursdays.', kind: 'decision', at: '2026-10-14T05:00:00Z' }],
  added_total: 1,
  withdrawn: [
    { claim_id: 'c2', statement: 'Releases ship on Mondays.', kind: 'decision', at: '2026-10-14T05:00:00Z', how: 'replaced' },
  ],
  conflicts: [{ proposal_id: 'x1', title: 'release day', raised_at: '2026-10-12T05:00:00Z', left_open: false }],
  watched_not_read: [
    { id: 'w1', provider: 'web', label: 'The spec page', url: 'https://example.org/spec', last_read_at: null, check_every_days: 7, state: 'never_read' },
  ],
  errors: [
    {
      what: 'Agent run (schedule)',
      at: '2026-10-14T04:00:00Z',
      error: 'github: 401 Bad credentials',
      explained: { what: 'The provider did not accept the token, or no token is set.', fix: 'Connect it on Connectors.' },
    },
  ],
  model_used: false,
}

describe('Brief', () => {
  beforeEach(() => {
    vi.restoreAllMocks()
    sessionStorage.setItem('korestra.session', 's-1')
    sessionStorage.setItem('korestra.review.project', 'p1')
  })

  it('lists what changed with the fix for each error, and marks the brief read', async () => {
    const calls: { url: string; method: string; body: string | null }[] = []
    vi.stubGlobal(
      'fetch',
      vi.fn(async (url: string, init?: RequestInit) => {
        calls.push({ url, method: init?.method ?? 'GET', body: (init?.body as string) ?? null })
        if (url === '/api/v1/project') return new Response(JSON.stringify({ id: 'p1', name: 'Big', slug: 'big' }))
        if (url.endsWith('/brief/seen')) return new Response(JSON.stringify({ seen_at: BRIEF.generated_at }))
        return new Response(JSON.stringify(BRIEF))
      }),
    )
    const client = new QueryClient({ defaultOptions: { queries: { retry: false } } })
    render(
      <QueryClientProvider client={client}>
        <Brief />
      </QueryClientProvider>,
    )
    await waitFor(() => expect(screen.getByText('Releases ship on Thursdays.')).toBeTruthy())
    expect(screen.getByTestId('brief-since').textContent).toContain('last 24 hours')
    expect(screen.getByTestId('brief-withdrawn').textContent).toContain('replaced')
    expect(screen.getByTestId('brief-sources').textContent).toContain('3 new')
    expect(screen.getByTestId('brief-conflicts').textContent).toContain('release day')
    expect(screen.getByTestId('brief-watched').textContent).toContain('never read')
    expect(screen.getByTestId('brief-errors').textContent).toContain('Connect it on Connectors.')
    expect(screen.getByText(/No model was used/)).toBeTruthy()

    fireEvent.click(screen.getByRole('button', { name: 'Mark as read' }))
    await waitFor(() => expect(calls.some((c) => c.url === '/api/v1/projects/p1/brief/seen')).toBe(true))
    const seen = calls.find((c) => c.url === '/api/v1/projects/p1/brief/seen')!
    expect(seen.method).toBe('POST')
    expect(JSON.parse(seen.body!)).toEqual({ at: BRIEF.generated_at })
  })

  it('says plainly when nothing changed', async () => {
    vi.stubGlobal(
      'fetch',
      vi.fn(async (url: string) =>
        url === '/api/v1/project'
          ? new Response(JSON.stringify({ id: 'p1', name: 'Big', slug: 'big' }))
          : new Response(
              JSON.stringify({
                ...BRIEF,
                since_kind: 'last_brief',
                sources: [],
                added: [],
                added_total: 0,
                withdrawn: [],
                conflicts: [],
                watched_not_read: [],
                errors: [],
              }),
            ),
      ),
    )
    const client = new QueryClient({ defaultOptions: { queries: { retry: false } } })
    render(
      <QueryClientProvider client={client}>
        <Brief />
      </QueryClientProvider>,
    )
    await waitFor(() => expect(screen.getByTestId('brief-quiet')).toBeTruthy())
    expect(screen.getByTestId('brief-since').textContent).toContain('your last brief')
  })
})
