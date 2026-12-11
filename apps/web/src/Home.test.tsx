// SPDX-License-Identifier: Apache-2.0
import { beforeEach, describe, expect, it, vi } from 'vitest'
import { fireEvent, render, screen, waitFor, within } from '@testing-library/react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import Home, { ago, sections } from './Home'
import Palette from './Palette'
import { FULL_ACCESS } from './ProjectPicker'
import { apiFetch } from './session'
import { PRODUCT } from './product'
// The installation's one project, after the mocks.
import './one-project'

vi.mock('./session', () => ({ apiFetch: vi.fn() }))

const json = (v: unknown, status = 200) => new Response(JSON.stringify(v), { status })

function stub(access: typeof FULL_ACCESS) {
  vi.mocked(apiFetch).mockImplementation(async (url: string) => {
    const path = url.split('?')[0]
    if (path === '/api/v1/project')
      return json({ id: 'p1', name: 'Payments service', slug: 'payments', lifecycle: 'active', access })
    if (path.endsWith('/review/inbox'))
      return json({ conflicts: [{ id: 'c1' }, { id: 'c2' }], added: [{ id: 'a1' }], waiting: [], from_korestra: [{ id: 'f1' }] })
    if (path.endsWith('/agent/feedback'))
      return json({ feedback: [{ id: 'x', kind: 'finding', status: 'open', text: 'Staging URL in production' }] })
    if (path.endsWith('/brief'))
      return json({ since: '2026-10-26T10:00:00Z', since_kind: '24h', generated_at: '2026-10-27T10:00:00Z', errors: [], watched_not_read: [] })
    if (path.endsWith('/memory')) return json({ content: '# Payments\n\n## What it is\nx\n\n## Decisions and why\ny', version: 3 })
    if (path.endsWith('/agent/runs')) return json({ running: false, runs: [], latest_steps: [] })
    return json({}, 404)
  })
}

function renderUi(ui: React.ReactElement) {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } })
  return render(<QueryClientProvider client={client}>{ui}</QueryClientProvider>)
}

describe('Home', () => {
  beforeEach(() => {
    vi.mocked(apiFetch).mockReset()
    sessionStorage.clear()
    sessionStorage.setItem('korestra.review.project', 'p1')
    window.history.replaceState(null, '', '/?project=p1')
  })

  it('puts what waits for a reviewer first, each with where to act', async () => {
    stub({ ...FULL_ACCESS, role: 'project_admin' })
    renderUi(<Home />)
    const needs = await screen.findByTestId('needs-you')
    await waitFor(() => expect(within(needs).getByTestId('need-conflicts').textContent).toContain('2 conflicts to answer'))
    expect(within(needs).getByTestId('need-korestra').textContent).toContain(`${PRODUCT}’s own words`)
    await waitFor(() => expect(within(needs).getByTestId('need-findings').textContent).toContain('1 finding'))
    const decide = within(within(needs).getByTestId('need-conflicts')).getByRole('link', { name: 'Decide' })
    expect(decide.getAttribute('href')).toBe('/inbox?project=p1')
    // The memory's sections come from its headings.
    const memory = await screen.findByTestId('home-memory')
    await waitFor(() => expect(memory.textContent).toContain('Decisions and why'))
  })

  it('starts a reader from a question, not from decisions they may not take', async () => {
    stub({ ...FULL_ACCESS, role: 'reader', review: false, propose: false, manage: false, sources: false, members: false, org_admin: false })
    renderUi(<Home />)
    expect(await screen.findByRole('region', { name: 'Ask' })).toBeTruthy()
    await waitFor(() => expect(screen.getByText(/Ask anything about Payments service/)).toBeTruthy())
    expect(screen.queryByTestId('needs-you')).toBeNull()
    expect(screen.queryByTestId('home-agent')).toBeNull()
    // Nothing a reader may not read is asked for.
    const asked = vi.mocked(apiFetch).mock.calls.map(([u]) => String(u))
    expect(asked.some((u) => u.includes('/review/inbox'))).toBe(false)
    expect(asked.some((u) => u.includes('/agent/runs'))).toBe(false)
  })

  it('reads a memory document\'s sections at either heading level', () => {
    expect(sections('# Overview\nx\n# Decisions\ny')).toEqual(['Overview', 'Decisions'])
    expect(sections('# Payments\n\n## What it is\n## Plans')).toEqual(['What it is', 'Plans'])
    expect(sections('')).toEqual([])
  })

  it('says how long ago in words', () => {
    const now = Date.parse('2026-10-27T12:00:00Z')
    expect(ago('2026-10-27T11:58:00Z', now)).toBe('2 min ago')
    expect(ago('2026-10-27T09:00:00Z', now)).toBe('3 h ago')
    expect(ago('2026-10-26T09:00:00Z', now)).toBe('yesterday')
    expect(ago(null, now)).toBe('never')
  })
})

describe('jump list', () => {
  beforeEach(() => {
    vi.mocked(apiFetch).mockReset()
    sessionStorage.clear()
    window.history.replaceState(null, '', '/ask')
  })

  it('offers only the pages it was given', async () => {
    stub(FULL_ACCESS)
    renderUi(<Palette views={['home', 'memory']} onClose={() => {}} />)
    fireEvent.change(screen.getByRole('combobox'), { target: { value: 'set' } })
    expect(screen.queryByRole('option', { name: /Settings/ })).toBeNull()
    expect(screen.getByText(/Nothing matches/)).toBeTruthy()
  })
})
