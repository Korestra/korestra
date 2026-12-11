// SPDX-License-Identifier: Apache-2.0
import { describe, expect, it, vi, beforeEach } from 'vitest'
import { render, screen, waitFor } from '@testing-library/react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import Coverage from './Coverage'
// The installation's one project, after the mocks.
import './one-project'

const BODY = {
  links: [
    { id: 'l1', provider: 'jira', label: 'Jira issue PAY-7', url: 'https://x/browse/PAY-7', state: 'ok', last_ok_at: '2026-10-14T06:00:00Z', last_error: null, last_error_at: null, reads_ok: 3, reads_failed: 0 },
    { id: 'l2', provider: 'slack', label: 'Slack #eng', url: 'https://x/archives/C9', state: 'failing', last_ok_at: null, last_error: 'Slack cannot be read: not connected', last_error_at: '2026-10-14T06:00:00Z', reads_ok: 0, reads_failed: 2 },
    { id: 'l3', provider: 'github', label: 'GitHub acme/api', url: 'https://github.com/acme/api', state: 'never_read', last_ok_at: null, last_error: null, last_error_at: null, reads_ok: 0, reads_failed: 0 },
  ],
  watched: [
    { id: 'w1', provider: 'web', label: 'The spec page', url: 'https://example.org/spec', state: 'never_read', last_ok_at: null, last_error: null, last_error_at: null, reads_ok: 0, reads_failed: 0, check_every_days: 7 },
  ],
  unplaced: [
    { id: 'u1', provider: 'jira', state: 'failing', last_ok_at: null, last_error: 'jira_search: jira api error: 503', last_error_at: '2026-10-14T06:00:00Z', reads_ok: 0, reads_failed: 1 },
    { id: 'u2', provider: 'confluence', state: 'ok', last_ok_at: '2026-10-14T07:00:00Z', last_error: 'confluence_search: old', last_error_at: '2026-10-14T06:00:00Z', reads_ok: 1, reads_failed: 1 },
  ],
  memory_updates: { days: 30, count: 2, input_tokens: 120000, output_tokens: 8000, cost_usd: 0.42, last_at: '2026-10-13T06:00:00Z', note: 'Memory rewrites after a Submit…' },
}

describe('Coverage', () => {
  beforeEach(() => {
    vi.restoreAllMocks()
    sessionStorage.setItem('korestra.session', 's-1')
  })

  it('lists each link and watched place with its last read, its error, or never read, and memory cost', async () => {
    vi.stubGlobal('fetch', vi.fn(async () => new Response(JSON.stringify(BODY))))
    const client = new QueryClient({ defaultOptions: { queries: { retry: false } } })
    render(
      <QueryClientProvider client={client}>
        <Coverage projectId="p1" />
      </QueryClientProvider>,
    )
    await waitFor(() => expect(screen.getByTestId('coverage-l1')).toBeTruthy())
    expect(screen.getByTestId('coverage-l1').textContent).toContain('last read')
    expect(screen.getByTestId('coverage-l2').textContent).toContain('Slack cannot be read')
    expect(screen.getByTestId('coverage-l3').textContent).toContain('never read')
    expect(screen.getByTestId('coverage-w1').textContent).toContain('never read')
    // A failed search not tied to a place is listed; one that works again is not.
    expect(screen.getByTestId('coverage-unplaced-u1').textContent).toContain('jira api error: 503')
    expect(screen.queryByTestId('coverage-unplaced-u2')).toBeNull()
    const cost = screen.getByTestId('coverage-memory-cost').textContent!
    expect(cost).toContain('2 memory updates')
    expect(cost).toContain('$0.42')
  })

  it('shows no section for searches when none failed', async () => {
    vi.stubGlobal('fetch', vi.fn(async () => new Response(JSON.stringify({ ...BODY, unplaced: [] }))))
    const client = new QueryClient({ defaultOptions: { queries: { retry: false } } })
    render(
      <QueryClientProvider client={client}>
        <Coverage projectId="p1" />
      </QueryClientProvider>,
    )
    await waitFor(() => expect(screen.getByTestId('coverage-l1')).toBeTruthy())
    expect(screen.queryByLabelText('Searches not tied to a place')).toBeNull()
  })
})
