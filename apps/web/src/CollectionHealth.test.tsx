// SPDX-License-Identifier: Apache-2.0
import { describe, expect, it, vi, beforeEach } from 'vitest'
import { render, screen, waitFor } from '@testing-library/react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { CollectionHealthPanel } from './CollectionHealth'
import { PRODUCT } from './product'
// The installation's one project, after the mocks.
import './one-project'

function renderPanel() {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } })
  return render(
    <QueryClientProvider client={client}>
      <CollectionHealthPanel />
    </QueryClientProvider>,
  )
}

describe('CollectionHealthPanel', () => {
  beforeEach(() => {
    vi.restoreAllMocks()
    sessionStorage.setItem('korestra.session', 's-1')
  })

  it('derives source rows from the API, in words and without internals', async () => {
    vi.stubGlobal(
      'fetch',
      vi.fn(async () =>
        new Response(
          JSON.stringify({
            generated_at: new Date().toISOString(),
            status: 'degraded',
            total_sources: 2,
            ok_sources: 1,
            degraded_sources: 1,
            unknown_sources: 0,
            real_sources: 1,
            fixture_sources: 1,
            jobs_succeeded: 3,
            jobs_failed: 1,
            jobs_active: 0,
            digest: '2 source(s): 1 ok, 1 degraded',
            sources: [
              {
                provider: 'github',
                account: 'rust-lang/rustlings',
                kind: 'real',
                credentials: 'connected',
                status: 'ok',
                last_job_state: 'succeeded',
                last_success_at: new Date().toISOString(),
                last_error: null,
                last_status_change_at: null,
                checkpoint: 'a650509c789da1656f813392b16aa1fa043b7f3e',
                next_run_at: null,
                site: null,
                retention_gap: false,
              },
              {
                provider: 'korestra',
                account: 'korestra',
                kind: 'real',
                credentials: 'built_in',
                status: 'ok',
                last_job_state: null,
                last_success_at: null,
                last_error: null,
                last_status_change_at: null,
                checkpoint: null,
                next_run_at: null,
                site: null,
                retention_gap: false,
              },
              {
                provider: 'jira',
                account: 'jira:PLAT',
                kind: 'real',
                credentials: 'unconnected',
                status: 'degraded',
                last_job_state: 'dead',
                last_success_at: null,
                last_error: '429 rate limited',
                last_status_change_at: null,
                checkpoint: null,
                next_run_at: null,
                site: 'https://x.atlassian.net',
                retention_gap: false,
              },
            ],
          }),
          { status: 200, headers: { 'content-type': 'application/json' } },
        ),
      ),
    )
    renderPanel()
    await waitFor(() => expect(screen.getByTestId('collection-panel')).toBeTruthy())
    expect(screen.getByTestId('collection-status').textContent).toContain('needs attention')
    expect(screen.getByTestId('collection-digest').textContent).toBe('2 sources: 1 working, 1 needs attention.')
    const github = screen.getByTestId('source-github-rust-lang/rustlings').textContent ?? ''
    expect(github).toContain('GitHub · rust-lang/rustlings')
    // No job counters, real/fixture labels or checkpoints: internals.
    expect(github).not.toMatch(/checkpoint|real|fixture/)
    expect(screen.queryByTestId('collection-jobs')).toBeNull()
    expect(screen.getByTestId('source-jira-jira:PLAT').textContent).toContain('429 rate limited')
    // Korestra's own notes need no login and are named in words.
    const notes = screen.getByTestId('source-korestra-korestra').textContent ?? ''
    expect(notes).toContain(`${PRODUCT} notes`)
    expect(notes).not.toContain('korestra ·')
    expect(notes).not.toContain('built in')
  })

  it('shows an honest unconfigured state when no collection DB is set', async () => {
    vi.stubGlobal(
      'fetch',
      vi.fn(async () =>
        new Response(JSON.stringify({ status: 'unconfigured', error: 'no collection database configured' }), {
          status: 503,
          headers: { 'content-type': 'application/json' },
        }),
      ),
    )
    renderPanel()
    await waitFor(() => expect(screen.getByTestId('collection-unconfigured')).toBeTruthy())
    expect(screen.getByTestId('collection-unconfigured').textContent).toContain(
      'no collection database configured',
    )
  })

  it('never fakes healthy counts when the probe fails', async () => {
    vi.stubGlobal('fetch', vi.fn(async () => new Response('oops', { status: 500 })))
    renderPanel()
    await waitFor(() => expect(screen.getByTestId('collection-unreachable')).toBeTruthy())
    expect(screen.queryByTestId('collection-panel')).toBeNull()
  })

  it('degrades gracefully on a 200 body missing the sources array', async () => {
    // regression: a partial/malformed 200 must not crash the panel on
    // `sources.length`; it must render the honest unreachable state.
    vi.stubGlobal(
      'fetch',
      vi.fn(async () =>
        new Response(JSON.stringify({ status: 'ok', application: 'korestra' }), {
          status: 200,
          headers: { 'content-type': 'application/json' },
        }),
      ),
    )
    renderPanel()
    await waitFor(() => expect(screen.getByTestId('collection-unreachable')).toBeTruthy())
    expect(screen.queryByTestId('collection-panel')).toBeNull()
  })
})
