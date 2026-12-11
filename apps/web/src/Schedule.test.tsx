// SPDX-License-Identifier: Apache-2.0
import { describe, expect, it, vi, beforeEach } from 'vitest'
import { render, screen, waitFor, fireEvent } from '@testing-library/react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { ScheduleCard, browserOffset, localTime } from './Schedule'
// The installation's one project, after the mocks.
import './one-project'

// Collection runs at a fixed daily time, and a successful run happens once
// in 24 hours.

function renderCard() {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } })
  return render(
    <QueryClientProvider client={client}>
      <ScheduleCard projectId="p-1" />
    </QueryClientProvider>,
  )
}

describe('ScheduleCard', () => {
  beforeEach(() => {
    vi.restoreAllMocks()
    sessionStorage.setItem('korestra.session', 'test-session')
  })

  it('sets a daily collection time in local time', async () => {
    let current: Record<string, unknown> = {
      mode: 'interval',
      every_minutes: 60,
      at_minute_utc: 0,
      timezone: 'UTC',
      next_run_at: '2026-09-24T11:00:00Z',
    }
    const put: Array<Record<string, unknown>> = []
    vi.stubGlobal(
      'fetch',
      vi.fn(async (url: string, init?: RequestInit) => {
        if (String(url) === '/api/v1/projects/p-1/schedule') {
          if (init?.method === 'PUT') {
            const body = JSON.parse(init.body as string)
            put.push(body)
            current = { ...current, mode: 'daily', at_minute_utc: 210, timezone: body.timezone }
          }
          return new Response(JSON.stringify(current), {
            status: 200,
            headers: { 'content-type': 'application/json' },
          })
        }
        return new Response('Not found', { status: 404 })
      }),
    )
    renderCard()
    await waitFor(() =>
      expect(screen.getByTestId('schedule-summary').textContent).toContain('every 60 minutes'),
    )
    fireEvent.click(screen.getByTestId('schedule-daily'))
    fireEvent.change(screen.getByTestId('schedule-at'), { target: { value: '09:00' } })
    fireEvent.click(screen.getByTestId('schedule-save'))
    await waitFor(() => expect(put.length).toBe(1))
    expect(put[0]).toMatchObject({
      mode: 'daily',
      at: '09:00',
      utc_offset_minutes: browserOffset(),
    })
    await waitFor(() =>
      expect(screen.getByTestId('schedule-summary').textContent).toContain('once a day at'),
    )
  })

  it('shows a UTC minute as the viewer’s local time', () => {
    expect(localTime(210, 330)).toBe('09:00')
    expect(localTime(1170, 330)).toBe('01:00')
    expect(localTime(240, -300)).toBe('23:00')
  })
})
