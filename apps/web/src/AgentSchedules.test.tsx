// SPDX-License-Identifier: Apache-2.0
import { describe, expect, it, vi } from 'vitest'
import { render, screen } from '@testing-library/react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { Schedules } from './Agents'
import { apiFetch } from './session'
// The installation's one project, after the mocks.
import './one-project'

vi.mock('./session', () => ({ apiFetch: vi.fn() }))

// Shared-mode e2e: a schedule made a minute ago said it last
// ran then — its clock starts at creation, but it had made no run.
describe('agent schedules', () => {
  it('a schedule that has made no run yet says so', async () => {
    vi.mocked(apiFetch).mockResolvedValue(
      new Response(
        JSON.stringify({
          schedules: [
            {
              id: 's1', mode: 'interval', at: '', every_minutes: 15, message: 'Report', enabled: true,
              owner_name: 'Admin', last_run_at: '2026-10-15T14:19:20Z', last_chat_id: null, last_skipped: null,
            },
          ],
        }),
        { status: 200 },
      ),
    )
    const client = new QueryClient({ defaultOptions: { queries: { retry: false } } })
    render(
      <QueryClientProvider client={client}>
        <Schedules project="p1" agent={{ id: 'a1' } as never} canManage={false} />
      </QueryClientProvider>,
    )
    const row = await screen.findByTestId('agent-schedule')
    expect(row.textContent).toContain('not yet')
  })
})
