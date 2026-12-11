// SPDX-License-Identifier: Apache-2.0
import { describe, expect, it, vi, beforeEach } from 'vitest'
import { render, screen, waitFor } from '@testing-library/react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import Activity from './Activity'
// The installation's one project, after the mocks.
import './one-project'

describe('Activity', () => {
  beforeEach(() => {
    vi.restoreAllMocks()
    sessionStorage.setItem('korestra.session', 's-1')
    sessionStorage.setItem('korestra.review.project', 'p1')
  })

  it('says what state each source is in, explains a failure with its fix, and names the log file', async () => {
    vi.stubGlobal(
      'fetch',
      vi.fn(async (url: string) => {
        if (url === '/api/v1/project')
          return new Response(JSON.stringify({ id: 'p1', name: 'Big', slug: 'big' }))
        return new Response(
          JSON.stringify({
            sources: [
              {
                source_id: 's1',
                provider: 'jira',
                name: 'Jira',
                state: 'stopped',
                summary: 'Stopped: this needs your attention (see the fix below).',
                last_started_at: '2026-09-23T10:00:00Z',
                last_finished_at: null,
                next_attempt_at: null,
                attempts: 5,
                items_last_run: null,
                items_total: 0,
                error: 'fatal: credential_rejected: 401',
                explained: {
                  what: 'The provider did not accept the token, or no token is set.',
                  fix: 'Set a working token in Connections (or `.env`); the next run uses it.',
                },
              },
              {
                source_id: 's2',
                provider: 'github',
                name: 'GitHub',
                state: 'more_to_come',
                summary: 'Large source: read in chunks, the next chunk is queued.',
                last_started_at: '2026-09-23T10:00:00Z',
                last_finished_at: null,
                next_attempt_at: null,
                attempts: 0,
                items_last_run: 500,
                items_total: 1500,
                error: null,
                explained: null,
              },
            ],
            runs: [
              {
                agent: 'collect',
                what: 'Collect',
                scope: 'GitHub',
                provider: 'github',
                started_at: '2026-09-23T10:00:00Z',
                finished_at: '2026-09-23T10:05:00Z',
                status: 'succeeded',
                ok: true,
                explained: null,
              },
            ],
            notification_delivery: 'desktop: shown',
            log_file: '/home/me/.korestra-data/logs/korestra.log',
            log_problems: ['2026-09-23T10:00:00Z collection: another worker took over job 1'],
          }),
        )
      }),
    )
    const client = new QueryClient({ defaultOptions: { queries: { retry: false } } })
    render(
      <QueryClientProvider client={client}>
        <Activity />
      </QueryClientProvider>,
    )
    await waitFor(() => expect(screen.getByTestId('activity-source-jira')).toBeTruthy())
    expect(screen.getByTestId('activity-explained-jira').textContent).toContain('Connections')
    expect(screen.getByTestId('activity-state-github').textContent).toContain('more to come')
    // One row per connector, named by the connector: the count covers every
    // link of it, not the first link that created the source.
    expect(screen.getByTestId('activity-source-github').textContent).toMatch(/^GitHub1500 kept/)
    expect(screen.getByLabelText('Sources').textContent).toContain('every link')
    expect(screen.getByTestId('activity-run').textContent).toContain('Collect · GitHub')
    expect(screen.getByTestId('activity-run').textContent).not.toContain('GitHub GitHub')
    // The log is this machine's (local mode only); its path is not printed.
    expect(screen.getByTestId('activity-log-file').textContent).toContain('korestra logs --errors')
    expect(screen.getByTestId('activity-log-file').textContent).not.toContain('/home/me')
    expect(screen.getByTestId('activity-log-problems').textContent).toContain('took over')
  })
})
