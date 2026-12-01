// SPDX-License-Identifier: Apache-2.0
import { describe, expect, it, vi, beforeEach } from 'vitest'
import { render, screen, waitFor, fireEvent } from '@testing-library/react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { DiscoveryCard } from './Discovery'
import { guessLink } from './Projects'
import type { DiscoveryView } from './types'
import { PRODUCT } from './product'
// The installation's one project, after the mocks.
import './one-project'

// The agent finds the project by itself from its name and
// description; links are only where it starts.

const view: DiscoveryView = {
  profile: {
    names: ['Shreenathji Chemicals', 'SCB backend'],
    topics: ['Dahej plant'],
    decided_by: 'model',
    note: '',
    updated_at: '2026-09-24T10:00:00Z',
  },
  wide: true,
  shared_mode: false,
  tools: [
    { provider: 'jira', at: '2026-09-24T10:01:00Z', skipped: null, error: null, found: 3, stored: 2, in_links: 1 },
    {
      provider: 'slack',
      at: '2026-09-24T10:01:00Z',
      skipped: 'Slack search needs your own Slack token (Sign in with Slack, or a user token): a bot token cannot search',
      error: null,
      found: 0,
      stored: 0,
      in_links: 0,
    },
  ],
  links: [],
  found: [
    {
      provider: 'jira',
      container: 'SEC',
      id: 'SEC-1',
      title: 'SEC-1: Dahej plant access review',
      url: 'https://acme.atlassian.net/browse/SEC-1',
      term: 'Dahej plant',
      in_link: false,
      found_at: '2026-09-24T10:01:00Z',
      verdict: 'relevant',
      reason: 'read for this project',
    },
    {
      provider: 'confluence',
      container: 'ENG',
      id: '200',
      title: '200: Kandla depot',
      url: null,
      term: 'SCB backend',
      in_link: true,
      found_at: '2026-09-24T10:01:00Z',
      verdict: 'not_relevant',
      reason: 'about the Kandla depot',
    },
  ],
  found_total: 2,
}

function renderCard() {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } })
  return render(
    <QueryClientProvider client={client}>
      <DiscoveryCard projectId="p-1" />
    </QueryClientProvider>,
  )
}

describe('DiscoveryCard', () => {
  beforeEach(() => {
    vi.restoreAllMocks()
    sessionStorage.setItem('korestra.session', 'test-session')
  })

  it(`shows what ${PRODUCT} searches for, each tool, and what it found by itself`, async () => {
    const posted: string[] = []
    vi.stubGlobal(
      'fetch',
      vi.fn(async (url: string, init?: RequestInit) => {
        const u = String(url)
        if (u === '/api/v1/projects/p-1/discovery/run' && init?.method === 'POST') {
          posted.push(u)
          return new Response(JSON.stringify({ started: true }), { status: 202 })
        }
        if (u === '/api/v1/projects/p-1/discovery') {
          return new Response(JSON.stringify(view), {
            status: 200,
            headers: { 'content-type': 'application/json' },
          })
        }
        return new Response('Not found', { status: 404 })
      }),
    )
    renderCard()
    await waitFor(() => expect(screen.getByTestId('discovery-terms')).toBeTruthy())
    const terms = screen.getByTestId('discovery-terms').textContent ?? ''
    expect(terms).toContain('Shreenathji Chemicals')
    expect(terms).toContain('SCB backend')
    expect(terms).toContain('Dahej plant')

    const tools = screen.getByTestId('discovery-tools').textContent ?? ''
    expect(tools).toContain('Jira')
    expect(tools).toContain('3 found')
    expect(tools).toContain('a bot token cannot search')

    const found = screen.getByTestId('discovery-found').textContent ?? ''
    expect(found).toContain('SEC-1: Dahej plant access review')
    expect(found).toContain('“Dahej plant”')
    expect(found).toContain('inside your links')
    expect(found).toContain('set aside: about the Kandla depot')

    fireEvent.click(screen.getByTestId('discovery-run'))
    await waitFor(() => expect(posted).toEqual(['/api/v1/projects/p-1/discovery/run']))
    await waitFor(() =>
      expect(screen.getByTestId('discovery-run-status').textContent).toContain('Searching'),
    )
  })

  it('recognizes every kind of starting point, and several at once', () => {
    expect(guessLink('https://github.com/acme')).toBe('GitHub account acme')
    expect(guessLink('https://acme.atlassian.net/browse/PAY-12')).toBe(
      'Atlassian · Jira issue PAY-12',
    )
    expect(guessLink('https://acme.slack.com/archives/C0123ABCD/p1712345678123456')).toBe(
      'Slack message in C0123ABCD',
    )
    expect(guessLink('acme/a, acme/b\nhttps://acme.atlassian.net/wiki/spaces/OPS')).toBe(
      '3 links: GitHub repository acme/a; GitHub repository acme/b; Atlassian · Confluence space OPS',
    )
  })
})
