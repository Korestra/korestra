// SPDX-License-Identifier: Apache-2.0
import { describe, expect, it, vi, beforeEach } from 'vitest'
import { fireEvent, render, screen, waitFor } from '@testing-library/react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import AgentSources from './AgentSources'
// The installation's one project, after the mocks.
import './one-project'

const place = (over: Record<string, unknown>) => ({
  id: 's1',
  provider: 'slack',
  kind: 'slack_channel',
  container: 'C0ALERT424',
  item: '',
  url: 'https://acme.slack.com/archives/C0ALERT424',
  label: '#payments-alerts (Slack channel C0ALERT424)',
  why: 'alerts about the payments the project makes',
  check_every_days: 3,
  status: 'watching',
  status_reason: '',
  status_at: null,
  added_run_id: 'r1',
  added_at: '2026-10-01T08:00:00Z',
  updated_at: '2026-10-01T08:00:00Z',
  last_checked_at: '2026-10-01T09:00:00Z',
  times_checked: 2,
  ...over,
})

describe('Agent sources', () => {
  beforeEach(() => {
    vi.restoreAllMocks()
    sessionStorage.setItem('korestra.session', 's-1')
    sessionStorage.setItem('korestra.review.project', 'p1')
  })

  it('lists the places the agent watches with why and when, and the owner removes one', async () => {
    const posted: Array<{ url: string; body: string }> = []
    vi.stubGlobal(
      'fetch',
      vi.fn(async (url: string, init?: RequestInit) => {
        if (url === '/api/v1/project')
          return new Response(JSON.stringify({ id: 'p1', name: 'Payments', slug: 'pay' }))
        if (init?.method === 'POST') {
          posted.push({ url, body: String(init.body) })
          return new Response(JSON.stringify({ id: 's1', status: 'removed' }))
        }
        return new Response(
          JSON.stringify({
            sources: [
              place({}),
              place({
                id: 's2',
                provider: 'web',
                kind: 'web_page',
                container: 'docs.example.com',
                url: 'https://docs.example.com/payments/openapi.json',
                label: 'Web page https://docs.example.com/payments/openapi.json',
                why: 'the payments API the project calls',
                check_every_days: 14,
                last_checked_at: null,
                times_checked: 0,
              }),
              place({
                id: 's3',
                label: 'Slack channel C0OLD00001',
                status: 'dropped',
                status_reason: 'alerts of another team',
              }),
            ],
            watching: 2,
            dropped: 1,
            removed: 0,
            searches_everywhere: true,
          }),
        )
      }),
    )
    const client = new QueryClient({ defaultOptions: { queries: { retry: false } } })
    render(
      <QueryClientProvider client={client}>
        <AgentSources />
      </QueryClientProvider>,
    )
    await waitFor(() => expect(screen.getByTestId('agent-source-s1')).toBeTruthy())
    const alerts = screen.getByTestId('agent-source-s1').textContent ?? ''
    expect(alerts).toContain('#payments-alerts')
    expect(alerts).toContain('alerts about the payments')
    expect(alerts).toContain('every 3 days')
    expect(screen.getByTestId('agent-source-s2').textContent).toContain('never read')
    expect(screen.queryByTestId('agent-source-s3')).toBeNull()
    fireEvent.click(screen.getByRole('button', { name: /Dropped by the agent/ }))
    expect(screen.getByTestId('agent-source-s3').textContent).toContain('alerts of another team')
    fireEvent.click(screen.getByRole('button', { name: /Watching/ }))
    fireEvent.click(screen.getAllByRole('button', { name: 'Remove' })[0])
    await waitFor(() => expect(posted.length).toBe(1))
    expect(posted[0].url).toBe('/api/v1/projects/p1/agent/sources/s1')
    expect(JSON.parse(posted[0].body)).toEqual({ status: 'removed' })
  })

  it('says the agent adds places only when the project searches everywhere', async () => {
    vi.stubGlobal(
      'fetch',
      vi.fn(async (url: string) => {
        if (url === '/api/v1/project')
          return new Response(JSON.stringify({ id: 'p1', name: 'Payments', slug: 'pay' }))
        return new Response(
          JSON.stringify({ sources: [], watching: 0, dropped: 0, removed: 0, searches_everywhere: false }),
        )
      }),
    )
    const client = new QueryClient({ defaultOptions: { queries: { retry: false } } })
    render(
      <QueryClientProvider client={client}>
        <AgentSources />
      </QueryClientProvider>,
    )
    await waitFor(() => expect(screen.getByTestId('agent-sources-mode').textContent).toContain('search everywhere'))
  })
})
